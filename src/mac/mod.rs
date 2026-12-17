//! macOS: a borderless, non-activating panel over the main display, drawn with AppKit into two
//! layer views, with WKWebView for html boxes between them. Click-through is the window's
//! `ignoresMouseEvents`, switched off only while the cursor is over something that takes the mouse.

mod capture;
mod gfx;
mod hotkey;
mod web;

use std::{
    cell::{Cell, RefCell},
    fs::File,
    ptr::NonNull,
    sync::mpsc,
    thread,
};

use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::{
    AnyThread, DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send,
    rc::Retained,
    runtime::ProtocolObject,
};
use objc2_app_kit::{
    NSApplication, NSApplicationActivationPolicy, NSApplicationDidChangeScreenParametersNotification,
    NSBackingStoreType, NSColor, NSEvent, NSPanel, NSScreen, NSStatusWindowLevel, NSTrackingArea,
    NSTrackingAreaOptions, NSView, NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
};
use objc2_foundation::{NSNotification, NSNotificationCenter, NSObjectProtocol, NSPoint, NSRect, NSSize, NSTimer};

pub use gfx::{Bitmap, Font, Gfx, Text};
pub use web::{Web, WebEvent, WebHost};

use crate::{
    board::Board,
    mcp,
    shared::{Layer, Mouse, MouseKind, Rect, ShotDone, Timer, contains},
    util::{self, data_dir, log},
};

/// How the MCP instructions describe the desktop and its coordinate space.
pub const DESKTOP: &str = "Mac desktop (main display)";
pub const COORDS: &str = "screen points with the origin at the top-left of the main display, the same space as \
macOS accessibility element frames; board_screenshot reports the scale from image pixels to points";

thread_local! {
    static BOARD: RefCell<Option<Board>> = const { RefCell::new(None) };
    /// Screen-space rectangles that should receive the mouse instead of passing it through.
    static HIT: RefCell<Vec<Rect>> = const { RefCell::new(Vec::new()) };
    /// Hit rectangles drawn above web views (asks), which must win over an interactive page.
    static ABOVE_WEB: RefCell<Vec<Rect>> = const { RefCell::new(Vec::new()) };
    /// While dragging a box the window must keep the mouse.
    static PINNED: Cell<bool> = const { Cell::new(false) };
    static TIMERS: RefCell<[Option<Retained<NSTimer>>; 2]> = const { RefCell::new([None, None]) };
}

fn with_board(f: impl FnOnce(&mut Board)) {
    BOARD.with(|cell| match cell.try_borrow_mut() {
        Ok(mut b) => {
            if let Some(b) = b.as_mut() {
                f(b);
            }
        }
        Err(_) => log("board busy, re-entrant call skipped"),
    });
}

/// Runs `f` on the main thread with the board, from any thread.
fn on_main(f: impl FnOnce(&mut Board) + Send + 'static) {
    DispatchQueue::main().exec_async(move || with_board(f));
}

fn wake() {
    on_main(|b| b.drain_commands());
}

fn wake_web() {
    on_main(|b| b.drain_web());
}

/// The board's handle on its window.
pub struct Window {
    panel: Retained<NSPanel>,
}

impl Window {
    /// Board units are points on macOS; AppKit takes care of Retina.
    pub fn scale(&self) -> f32 {
        1.0
    }

    pub fn show(&self, on: bool) {
        if on {
            self.panel.orderFrontRegardless();
        } else {
            self.panel.orderOut(None);
        }
    }

    pub fn raise(&self) {
        if self.panel.isVisible() {
            self.panel.orderFrontRegardless();
        }
    }

    pub fn exclude_from_capture(&self, hide: bool) {
        self.panel.setSharingType(if hide { NSWindowSharingType::None } else { NSWindowSharingType::ReadOnly });
    }

    pub fn grab_mouse(&self, on: bool) {
        PINNED.set(on);
        if on {
            self.panel.setIgnoresMouseEvents(false);
        }
    }

    pub fn timer(&self, t: Timer, on: bool) {
        let (slot, secs) = match t {
            Timer::Anim => (0, 1.0 / 60.0),
            Timer::House => (1, 0.5),
        };
        TIMERS.with_borrow_mut(|timers| {
            if let Some(old) = timers[slot].take() {
                old.invalidate();
            }
            if on {
                let block = RcBlock::new(move |_: NonNull<NSTimer>| with_board(|b| b.on_timer(t)));
                timers[slot] = Some(unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(secs, true, &block) });
            }
        });
    }

    pub fn set_hit(&self, rects: Vec<Rect>, above_web: Vec<Rect>) {
        HIT.with_borrow_mut(|h| *h = rects);
        ABOVE_WEB.with_borrow_mut(|h| *h = above_web);
        update_clickthrough(&self.panel);
    }

    /// Height of the menu bar, so stacked boxes and the pill start below it.
    pub fn top_inset(&self) -> f32 {
        MainThreadMarker::new().map(|mtm| main_screen(mtm).1).unwrap_or(0.0)
    }

    /// Captures on a background thread: a window with sharing turned off is left out of captures, and
    /// turning sharing on only reaches the window server once the main thread is free again.
    pub fn screenshot(&self, _gfx: &Gfx, include_board: bool, hidden: bool, max_w: u32, done: ShotDone) {
        let flip = include_board && hidden;
        if flip {
            self.exclude_from_capture(false);
        }
        let window = self.panel.windowNumber() as u32;
        thread::spawn(move || {
            if flip {
                thread::sleep(std::time::Duration::from_millis(150));
            }
            let shot = capture::capture(window, include_board, max_w);
            if flip {
                on_main(|b| b.restore_capture());
            }
            done(shot);
        });
    }
}

/// The main display's frame (Cocoa coordinates) and its menu bar height.
fn main_screen(mtm: MainThreadMarker) -> (NSRect, f32) {
    let screens = NSScreen::screens(mtm);
    let Some(screen) = screens.firstObject() else {
        return (NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(1440.0, 900.0)), 0.0);
    };
    let frame = screen.frame();
    let visible = screen.visibleFrame();
    let inset = (frame.origin.y + frame.size.height) - (visible.origin.y + visible.size.height);
    (frame, inset.max(0.0) as f32)
}

/// Cursor position in board coordinates (top-left of the main display, y down).
fn cursor(mtm: MainThreadMarker) -> (f32, f32) {
    let p = NSEvent::mouseLocation();
    let (frame, _) = main_screen(mtm);
    ((p.x - frame.origin.x) as f32, (frame.origin.y + frame.size.height - p.y) as f32)
}

fn update_clickthrough(panel: &NSPanel) {
    if PINNED.get() {
        return;
    }
    let Some(mtm) = MainThreadMarker::new() else { return };
    let (x, y) = cursor(mtm);
    let over = HIT.with_borrow(|h| h.iter().any(|r| contains(r, x, y)));
    if panel.ignoresMouseEvents() == over {
        panel.setIgnoresMouseEvents(!over);
    }
}

// ---------- views ----------

pub struct LayerIvars {
    layer: Layer,
}

define_class!(
    /// One drawing layer. It never takes the mouse: `BoardView` handles events for the whole board.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "WingsuitLayerView"]
    #[ivars = LayerIvars]
    pub struct LayerView;

    impl LayerView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(hitTest:))]
        fn hit_test(&self, _point: NSPoint) -> *mut NSView {
            std::ptr::null_mut()
        }

        #[unsafe(method(drawRect:))]
        fn draw_rect(&self, _dirty: NSRect) {
            let layer = self.ivars().layer;
            let painted = BOARD.with(|cell| match cell.try_borrow() {
                Ok(b) => {
                    if let Some(b) = b.as_ref() {
                        if let Err(e) = b.paint(layer) {
                            log(format!("draw failed: {e}"));
                        }
                    }
                    true
                }
                Err(_) => false,
            });
            if !painted {
                // The board was busy; draw again on the next turn of the run loop.
                on_main(|b| b.render());
            }
        }
    }
);

impl LayerView {
    fn new(mtm: MainThreadMarker, frame: NSRect, layer: Layer) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(LayerIvars { layer });
        let v: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        v.setAutoresizingMask(objc2_app_kit::NSAutoresizingMaskOptions::ViewWidthSizable
            | objc2_app_kit::NSAutoresizingMaskOptions::ViewHeightSizable);
        v
    }
}

define_class!(
    /// The window's content view: hosts the layers and web views and turns mouse events into board events.
    #[unsafe(super(NSView))]
    #[thread_kind = MainThreadOnly]
    #[name = "WingsuitBoardView"]
    pub struct BoardView;

    impl BoardView {
        #[unsafe(method(isFlipped))]
        fn is_flipped(&self) -> bool {
            true
        }

        #[unsafe(method(acceptsFirstMouse:))]
        fn accepts_first_mouse(&self, _event: Option<&NSEvent>) -> bool {
            true
        }

        /// Interactive web views get their own events unless an ask is drawn over them.
        #[unsafe(method(hitTest:))]
        fn hit_test(&self, point: NSPoint) -> *mut NSView {
            let me = self as *const Self as *mut NSView;
            let p = self.convertPoint_fromView(point, unsafe { self.superview() }.as_deref());
            let (x, y) = (p.x as f32, p.y as f32);
            if ABOVE_WEB.with_borrow(|r| r.iter().any(|r| contains(r, x, y))) {
                return me;
            }
            if web::interactive_at(x, y) {
                let hit: *mut NSView = unsafe { msg_send![super(self), hitTest: point] };
                if !hit.is_null() {
                    return hit;
                }
            }
            me
        }

        #[unsafe(method(mouseDown:))]
        fn mouse_down(&self, e: &NSEvent) {
            self.send(e, MouseKind::Down);
        }

        #[unsafe(method(mouseUp:))]
        fn mouse_up(&self, e: &NSEvent) {
            self.send(e, MouseKind::Up);
        }

        #[unsafe(method(mouseDragged:))]
        fn mouse_dragged(&self, e: &NSEvent) {
            self.send(e, MouseKind::Move);
        }

        #[unsafe(method(mouseMoved:))]
        fn mouse_moved(&self, e: &NSEvent) {
            self.send(e, MouseKind::Move);
        }

        #[unsafe(method(mouseExited:))]
        fn mouse_exited(&self, e: &NSEvent) {
            self.send(e, MouseKind::Leave);
        }

        #[unsafe(method(scrollWheel:))]
        fn scroll_wheel(&self, e: &NSEvent) {
            // Trackpads report points; treat 48 points as one wheel notch, like the board's step.
            let notches = if e.hasPreciseScrollingDeltas() { e.scrollingDeltaY() / 48.0 } else { e.scrollingDeltaY() };
            self.send(e, MouseKind::Wheel(notches as f32));
        }
    }
);

impl BoardView {
    fn new(mtm: MainThreadMarker, frame: NSRect) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(());
        let v: Retained<Self> = unsafe { msg_send![super(this), initWithFrame: frame] };
        let opts = NSTrackingAreaOptions::MouseMoved
            | NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::ActiveAlways
            | NSTrackingAreaOptions::InVisibleRect;
        let area = unsafe {
            NSTrackingArea::initWithRect_options_owner_userInfo(NSTrackingArea::alloc(), frame, opts, Some(&v), None)
        };
        v.addTrackingArea(&area);
        v
    }

    fn send(&self, e: &NSEvent, kind: MouseKind) {
        let p = self.convertPoint_fromView(e.locationInWindow(), None);
        let m = Mouse { kind, x: p.x as f32, y: p.y as f32, keys: 0 };
        with_board(|b| b.on_mouse(m));
    }
}

// ---------- app ----------

fn lock_single_instance() -> Option<File> {
    let f = File::create(data_dir().join("wingsuit.lock")).ok()?;
    f.try_lock().ok()?;
    Some(f)
}

pub fn run(port: u16) {
    let Some(_lock) = lock_single_instance() else {
        log("another instance is running, exiting");
        eprintln!("wingsuit is already running");
        return;
    };
    let mtm = MainThreadMarker::new().expect("main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);

    let (frame, _) = main_screen(mtm);
    let style = NSWindowStyleMask::Borderless | NSWindowStyleMask::NonactivatingPanel;
    let panel = NSPanel::initWithContentRect_styleMask_backing_defer(
        NSPanel::alloc(mtm),
        frame,
        style,
        NSBackingStoreType::Buffered,
        false,
    );
    unsafe { panel.setReleasedWhenClosed(false) };
    panel.setOpaque(false);
    panel.setBackgroundColor(Some(&NSColor::clearColor()));
    panel.setHasShadow(false);
    panel.setLevel(NSStatusWindowLevel);
    panel.setIgnoresMouseEvents(true);
    panel.setAcceptsMouseMovedEvents(true);
    panel.setHidesOnDeactivate(false);
    panel.setFloatingPanel(true);
    panel.setBecomesKeyOnlyIfNeeded(true);
    panel.setCollectionBehavior(
        NSWindowCollectionBehavior::CanJoinAllSpaces
            | NSWindowCollectionBehavior::Stationary
            | NSWindowCollectionBehavior::FullScreenAuxiliary
            | NSWindowCollectionBehavior::IgnoresCycle,
    );
    panel.setFrame_display(frame, false);

    let bounds = NSRect::new(NSPoint::new(0.0, 0.0), frame.size);
    let content = BoardView::new(mtm, bounds);
    content.setAutoresizingMask(
        objc2_app_kit::NSAutoresizingMaskOptions::ViewWidthSizable
            | objc2_app_kit::NSAutoresizingMaskOptions::ViewHeightSizable,
    );
    let base = LayerView::new(mtm, bounds, Layer::Base);
    let top = LayerView::new(mtm, bounds, Layer::Top);
    content.addSubview(&base);
    content.addSubview(&top);
    panel.setContentView(Some(&content));

    let window = Window { panel: panel.clone() };
    window.exclude_from_capture(true);
    let gfx = Gfx::new(content.clone().into_super(), base.into_super(), top.into_super(), frame.size);

    let (tx, rx) = mpsc::channel();
    match Board::new(window, gfx, rx, (0, 0)) {
        Ok(b) => BOARD.with_borrow_mut(|slot| *slot = Some(b)),
        Err(e) => {
            log(format!("fatal: {e}"));
            return;
        }
    }
    panel.orderFrontRegardless();
    with_board(|b| b.render());

    // Click-through follows the cursor: poll it, since a window ignoring the mouse gets no events.
    let poll_panel = panel.clone();
    let poll = RcBlock::new(move |_: NonNull<NSTimer>| update_clickthrough(&poll_panel));
    let _poll = unsafe { NSTimer::scheduledTimerWithTimeInterval_repeats_block(1.0 / 30.0, true, &poll) };

    let screen_panel = panel.clone();
    let on_screens = RcBlock::new(move |_: NonNull<NSNotification>| {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let (frame, _) = main_screen(mtm);
        screen_panel.setFrame_display(frame, true);
        with_board(|b| b.on_display_change((0, 0), (frame.size.width as f32, frame.size.height as f32)));
    });
    let _observer: Retained<ProtocolObject<dyn NSObjectProtocol>> = unsafe {
        NSNotificationCenter::defaultCenter().addObserverForName_object_queue_usingBlock(
            Some(NSApplicationDidChangeScreenParametersNotification),
            None,
            None,
            &on_screens,
        )
    };

    hotkey::register(|| with_board(|b| b.toggle_visible()));

    let token = util::load_token();
    thread::spawn(move || mcp::serve(port, token, tx, wake));
    log(format!("started, screen {}x{} pt", frame.size.width, frame.size.height));
    app.run();
}
