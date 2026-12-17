//! Windows: a layered, click-through, topmost popup over the virtual screen, drawn with
//! DirectComposition + Direct2D, with WebView2 for html boxes.

mod capture;
mod gfx;
mod web;

use std::{
    cell::{Cell, RefCell},
    sync::{
        atomic::{AtomicIsize, Ordering},
        mpsc,
    },
    thread,
};

use windows::{
    Win32::{
        Foundation::*,
        Graphics::Gdi::ScreenToClient,
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
            LibraryLoader::GetModuleHandleW,
            Threading::CreateMutexW,
        },
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForWindow, SetProcessDpiAwarenessContext},
            Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey, ReleaseCapture, SetCapture},
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

pub use gfx::{Bitmap, Font, Gfx, Text};
pub use web::{Web, WebEvent, WebHost};

use crate::{
    board::Board,
    mcp,
    shared::{Mouse, MouseKind, Rect, ShotDone, Timer, contains},
    util::{self, log},
};

/// How the MCP instructions describe the desktop and its coordinate space.
pub const DESKTOP: &str = "Windows desktop";
pub const COORDS: &str = "physical screen pixels, the same space as board_screenshot at scale 1 and as desktop \
automation tools such as cua-driver";

const WM_APP_CMD: u32 = WM_APP + 1;
const WM_APP_WEB: u32 = WM_APP + 2;
const HOTKEY_TOGGLE: i32 = 1;
const ANIM_TIMER: usize = 1;
const HOUSE_TIMER: usize = 2;

static HWND_RAW: AtomicIsize = AtomicIsize::new(0);

fn hwnd() -> HWND {
    HWND(HWND_RAW.load(Ordering::Relaxed) as *mut _)
}

thread_local! {
    static BOARD: RefCell<Option<Board>> = const { RefCell::new(None) };
    /// Screen-space rectangles that should receive the mouse instead of passing it through.
    static HIT: RefCell<Vec<Rect>> = const { RefCell::new(Vec::new()) };
    static CLICKTHROUGH: Cell<bool> = const { Cell::new(true) };
    /// While dragging a box the window must keep the mouse.
    static PINNED: Cell<bool> = const { Cell::new(false) };
}

/// The board's handle on its window.
#[derive(Clone, Copy)]
pub struct Window {
    hwnd: HWND,
}

impl Window {
    pub fn scale(&self) -> f32 {
        (unsafe { GetDpiForWindow(self.hwnd) } as f32 / 96.0).max(1.0)
    }

    pub fn show(&self, on: bool) {
        unsafe {
            let _ = ShowWindow(self.hwnd, if on { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
    }

    pub fn raise(&self) {
        unsafe {
            let _ = SetWindowPos(self.hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        }
    }

    pub fn exclude_from_capture(&self, hide: bool) {
        unsafe {
            let _ = SetWindowDisplayAffinity(self.hwnd, if hide { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE });
        }
    }

    /// Keeps the mouse on the board while a box is dragged.
    pub fn grab_mouse(&self, on: bool) {
        PINNED.set(on);
        unsafe {
            if on {
                set_clickthrough(false);
                SetCapture(self.hwnd);
            } else {
                let _ = ReleaseCapture();
            }
        }
    }

    pub fn timer(&self, t: Timer, on: bool) {
        let (id, ms) = match t {
            Timer::Anim => (ANIM_TIMER, 16),
            Timer::House => (HOUSE_TIMER, 500),
        };
        unsafe {
            if on {
                SetTimer(Some(self.hwnd), id, ms, None);
            } else {
                let _ = KillTimer(Some(self.hwnd), id);
            }
        }
    }

    /// Screen-space rectangles that take the mouse; everywhere else clicks pass through.
    /// The board routes clicks itself, so rectangles drawn above web views need nothing extra.
    pub fn set_hit(&self, rects: Vec<Rect>, _above_web: Vec<Rect>) {
        HIT.with_borrow_mut(|h| *h = rects);
    }

    /// Space reserved at the top of the screen (none on Windows).
    pub fn top_inset(&self) -> f32 {
        0.0
    }

    pub fn screenshot(&self, gfx: &Gfx, include_board: bool, hidden: bool, max_w: u32, done: ShotDone) {
        let flip = include_board == hidden;
        if flip {
            self.exclude_from_capture(!hidden);
            thread::sleep(std::time::Duration::from_millis(120));
        }
        let shot = capture::capture(&gfx.wic, max_w);
        if flip {
            self.exclude_from_capture(hidden);
        }
        done(shot.map_err(|e| e.message().to_string()));
    }
}

fn set_clickthrough(on: bool) {
    if CLICKTHROUGH.get() == on {
        return;
    }
    CLICKTHROUGH.set(on);
    unsafe {
        let h = hwnd();
        let ex = GetWindowLongPtrW(h, GWL_EXSTYLE);
        let t = WS_EX_TRANSPARENT.0 as isize;
        SetWindowLongPtrW(h, GWL_EXSTYLE, if on { ex | t } else { ex & !t });
    }
}

fn with_board(f: impl FnOnce(&mut Board)) {
    BOARD.with(|cell| match cell.try_borrow_mut() {
        Ok(mut b) => {
            if let Some(b) = b.as_mut() {
                f(b);
            }
        }
        Err(_) => log("board busy, re-entrant message skipped"),
    });
}

unsafe extern "system" fn mouse_hook(code: i32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    if code >= 0 && !PINNED.get() {
        let info = unsafe { &*(lp.0 as *const MSLLHOOKSTRUCT) };
        let (x, y) = (info.pt.x as f32, info.pt.y as f32);
        let over = HIT.with_borrow(|h| h.iter().any(|r| contains(r, x, y)));
        set_clickthrough(!over);
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

fn mouse_event(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> Mouse {
    let mut pt = POINT { x: (lp.0 & 0xffff) as i16 as i32, y: ((lp.0 >> 16) & 0xffff) as i16 as i32 };
    let kind = match msg {
        WM_LBUTTONDOWN => MouseKind::Down,
        WM_LBUTTONUP => MouseKind::Up,
        WM_MOUSEWHEEL => {
            // Wheel coordinates are in screen space.
            unsafe {
                let _ = ScreenToClient(hwnd, &mut pt);
            }
            MouseKind::Wheel(((wp.0 >> 16) & 0xffff) as i16 as f32 / WHEEL_DELTA as f32)
        }
        _ => MouseKind::Move,
    };
    Mouse { kind, x: pt.x as f32, y: pt.y as f32, keys: (wp.0 & 0xffff) as u32 }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_APP_CMD => with_board(|b| b.drain_commands()),
        WM_APP_WEB => with_board(|b| b.drain_web()),
        WM_TIMER => with_board(|b| b.on_timer(if wp.0 == HOUSE_TIMER { Timer::House } else { Timer::Anim })),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEWHEEL => {
            let m = mouse_event(hwnd, msg, wp, lp);
            with_board(|b| b.on_mouse(m))
        }
        WM_HOTKEY if wp.0 as i32 == HOTKEY_TOGGLE => with_board(|b| b.toggle_visible()),
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            let (x, y, w, h) = capture::virtual_screen();
            unsafe {
                let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
            }
            with_board(|b| b.on_display_change((x, y), (w as f32, h as f32)));
        }
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        _ => return unsafe { DefWindowProcW(hwnd, msg, wp, lp) },
    }
    LRESULT(0)
}

fn wake() {
    unsafe {
        let _ = PostMessageW(Some(hwnd()), WM_APP_CMD, WPARAM(0), LPARAM(0));
    }
}

fn wake_web() {
    unsafe {
        let _ = PostMessageW(Some(hwnd()), WM_APP_WEB, WPARAM(0), LPARAM(0));
    }
}

fn create(port: u16) -> windows::core::Result<()> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let class = w!("WingsuitOverlay");
        let wc = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(wndproc),
            hInstance: hinst.into(),
            lpszClassName: class,
            hCursor: LoadCursorW(None, IDC_ARROW)?,
            ..Default::default()
        };
        RegisterClassExW(&wc);

        let (vx, vy, vw, vh) = capture::virtual_screen();
        let ex = WS_EX_TOPMOST
            | WS_EX_TOOLWINDOW
            | WS_EX_NOACTIVATE
            | WS_EX_LAYERED
            | WS_EX_TRANSPARENT
            | WS_EX_NOREDIRECTIONBITMAP;
        let hwnd = CreateWindowExW(ex, class, w!("wingsuit"), WS_POPUP, vx, vy, vw, vh, None, None, Some(hinst.into()), None)?;
        HWND_RAW.store(hwnd.0 as isize, Ordering::Relaxed);
        SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)?;
        let window = Window { hwnd };
        window.exclude_from_capture(true);

        let (tx, rx) = mpsc::channel();
        let gfx = Gfx::new(hwnd, vw as u32, vh as u32)?;
        let b = Board::new(window, gfx, rx, (vx, vy)).map_err(|e| windows::core::Error::new(E_FAIL, e))?;
        BOARD.with_borrow_mut(|slot| *slot = Some(b));
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        with_board(|b| b.render());

        SetWindowsHookExW(WH_MOUSE_LL, Some(mouse_hook), Some(hinst.into()), 0)?;
        if let Err(e) = RegisterHotKey(Some(hwnd), HOTKEY_TOGGLE, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, 'B' as u32) {
            log(format!("hotkey Ctrl+Alt+B unavailable: {e}"));
        }

        let token = util::load_token();
        thread::spawn(move || mcp::serve(port, token, tx, wake));
        log(format!("started, screen {vw}x{vh} at {vx},{vy}"));

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    Ok(())
}

pub fn run(port: u16) {
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if let Err(e) = CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() {
            log(format!("CoInitializeEx: {e}"));
            return;
        }
        let _mutex = CreateMutexW(None, true, w!("Local\\wingsuit-single-instance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            log("another instance is running, exiting");
            return;
        }
    }
    if let Err(e) = create(port) {
        log(format!("fatal: {e}"));
    }
}
