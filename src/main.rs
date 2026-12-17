#![windows_subsystem = "windows"]
//! deskboard: a transparent, click-through, always-on-top board that agents drive over MCP.

mod board;
mod capture;
mod gfx;
mod mcp;
mod md;
mod stdio;
mod util;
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
        System::{
            Com::{COINIT_APARTMENTTHREADED, CoInitializeEx},
            LibraryLoader::GetModuleHandleW,
            Threading::CreateMutexW,
        },
        UI::{
            HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext},
            Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, RegisterHotKey},
            WindowsAndMessaging::*,
        },
    },
    core::{Result, w},
};

use crate::util::log;

pub const WM_APP_CMD: u32 = WM_APP + 1;
pub const WM_APP_WEB: u32 = WM_APP + 2;
const HOTKEY_TOGGLE: i32 = 1;

static HWND_RAW: AtomicIsize = AtomicIsize::new(0);

pub fn hwnd() -> HWND {
    HWND(HWND_RAW.load(Ordering::Relaxed) as *mut _)
}

thread_local! {
    static BOARD: RefCell<Option<board::Board>> = const { RefCell::new(None) };
    /// Screen-space rectangles that should receive the mouse instead of passing it through.
    static HIT: RefCell<Vec<gfx::Rect>> = const { RefCell::new(Vec::new()) };
    static CLICKTHROUGH: Cell<bool> = const { Cell::new(true) };
    /// While dragging a box the window must keep the mouse.
    static PINNED: Cell<bool> = const { Cell::new(false) };
}

pub fn set_hit(rects: Vec<gfx::Rect>) {
    HIT.with_borrow_mut(|h| *h = rects);
}

pub fn set_pinned(on: bool) {
    PINNED.set(on);
    if on {
        set_clickthrough(false);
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

fn with_board(f: impl FnOnce(&mut board::Board)) {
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
        let over = HIT.with_borrow(|h| h.iter().any(|r| gfx::contains(r, x, y)));
        set_clickthrough(!over);
    }
    unsafe { CallNextHookEx(None, code, wp, lp) }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        WM_APP_CMD => with_board(|b| b.drain_commands()),
        WM_APP_WEB => with_board(|b| b.drain_web()),
        WM_TIMER => with_board(|b| b.on_timer(wp.0)),
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_MOUSEWHEEL => {
            with_board(|b| b.on_mouse(msg, wp, lp))
        }
        WM_HOTKEY if wp.0 as i32 == HOTKEY_TOGGLE => with_board(|b| b.toggle_visible()),
        WM_DISPLAYCHANGE | WM_DPICHANGED => {
            let (x, y, w, h) = capture::virtual_screen();
            unsafe {
                let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), x, y, w, h, SWP_NOACTIVATE);
            }
            with_board(|b| b.on_display_change((x, y), (w, h)));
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

fn port_from_args() -> u16 {
    let args: Vec<String> = std::env::args().collect();
    args.iter()
        .position(|a| a == "--port")
        .and_then(|i| args.get(i + 1))
        .and_then(|p| p.parse().ok())
        .or_else(|| std::env::var("DESKBOARD_PORT").ok().and_then(|p| p.parse().ok()))
        .unwrap_or(8765)
}

fn run(port: u16) -> Result<()> {
    unsafe {
        let hinst = GetModuleHandleW(None)?;
        let class = w!("DeskboardOverlay");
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
        let hwnd = CreateWindowExW(ex, class, w!("deskboard"), WS_POPUP, vx, vy, vw, vh, None, None, Some(hinst.into()), None)?;
        HWND_RAW.store(hwnd.0 as isize, Ordering::Relaxed);
        SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA)?;
        if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
            log(format!("display affinity: {e}"));
        }

        let (tx, rx) = mpsc::channel();
        let b = board::Board::new(hwnd, rx, (vx, vy), (vw, vh))?;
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

fn main() {
    std::panic::set_hook(Box::new(|p| log(format!("panic: {p}"))));
    let port = port_from_args();
    if std::env::args().any(|a| a == "--stdio") {
        stdio::run(port, util::load_token());
        return;
    }
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        if let Err(e) = CoInitializeEx(None, COINIT_APARTMENTTHREADED).ok() {
            log(format!("CoInitializeEx: {e}"));
            return;
        }
        let _mutex = CreateMutexW(None, true, w!("Local\\deskboard-single-instance"));
        if GetLastError() == ERROR_ALREADY_EXISTS {
            log("another instance is running, exiting");
            return;
        }
    }
    if let Err(e) = run(port) {
        log(format!("fatal: {e}"));
    }
}
