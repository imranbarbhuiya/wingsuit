//! WKWebView for html boxes, inserted into the content view just below the top layer.
//! AppKit routes mouse events to an interactive web view itself (see `BoardView::hitTest`).

use std::{cell::RefCell, collections::HashMap};

use objc2::{DefinedClass, MainThreadMarker, MainThreadOnly, define_class, msg_send, rc::Retained, runtime::ProtocolObject};
use objc2_app_kit::NSWindowOrderingMode;
use objc2_foundation::{NSError, NSNumber, NSObject, NSObjectNSKeyValueCoding, NSObjectProtocol, NSPoint, NSRect, NSSize, NSString, NSURL, NSURLRequest};
use objc2_web_kit::{WKNavigation, WKNavigationDelegate, WKWebView, WKWebViewConfiguration};

use super::{Gfx, Window, wake_web};
use crate::shared::{MouseKind, Rect, contains, wrap_html};

/// What the board hears about its web views.
pub enum WebEvent {
    Ready(String, Web),
    Failed(String, String),
    /// A box's page finished its navigation, so it has something to show.
    Loaded(String),
}

thread_local! {
    static EVENTS: RefCell<Vec<WebEvent>> = const { RefCell::new(Vec::new()) };
    /// Board-space rectangles of visible, interactive web views, for hit testing.
    static INTERACTIVE: RefCell<HashMap<String, Rect>> = RefCell::new(HashMap::new());
}

fn push(ev: WebEvent) {
    EVENTS.with_borrow_mut(|e| e.push(ev));
    wake_web();
}

pub fn interactive_at(x: f32, y: f32) -> bool {
    INTERACTIVE.with_borrow(|m| m.values().any(|r| contains(r, x, y)))
}

define_class!(
    #[unsafe(super(NSObject))]
    #[thread_kind = MainThreadOnly]
    #[name = "WingsuitNavigationDelegate"]
    #[ivars = String]
    struct NavDelegate;

    unsafe impl NSObjectProtocol for NavDelegate {}

    unsafe impl WKNavigationDelegate for NavDelegate {
        #[unsafe(method(webView:didFinishNavigation:))]
        fn did_finish(&self, _view: &WKWebView, _nav: Option<&WKNavigation>) {
            push(WebEvent::Loaded(self.ivars().clone()));
        }

        // A failed page still shows (its error or a blank box) rather than staying hidden.
        #[unsafe(method(webView:didFailNavigation:withError:))]
        fn did_fail(&self, _view: &WKWebView, _nav: Option<&WKNavigation>, _err: &NSError) {
            push(WebEvent::Loaded(self.ivars().clone()));
        }

        #[unsafe(method(webView:didFailProvisionalNavigation:withError:))]
        fn did_fail_provisional(&self, _view: &WKWebView, _nav: Option<&WKNavigation>, _err: &NSError) {
            push(WebEvent::Loaded(self.ivars().clone()));
        }
    }
);

impl NavDelegate {
    fn new(mtm: MainThreadMarker, id: String) -> Retained<Self> {
        let this = Self::alloc(mtm).set_ivars(id);
        unsafe { msg_send![super(this), init] }
    }
}

/// Web views are created synchronously; events are queued so the board handles them in one place.
pub struct WebHost;

impl WebHost {
    pub const NAME: &str = "WebKit";

    pub fn new() -> Self {
        Self
    }

    pub fn request(&mut self, id: &str, _window: &Window, gfx: &Gfx) {
        let ev = match Web::create(id, gfx) {
            Some(w) => WebEvent::Ready(id.to_string(), w),
            None => WebEvent::Failed(id.to_string(), "not on the main thread".into()),
        };
        push(ev);
    }

    pub fn poll(&mut self, _window: &Window, _gfx: &Gfx) -> Vec<WebEvent> {
        EVENTS.with_borrow_mut(std::mem::take)
    }
}

pub struct Web {
    id: String,
    view: Retained<WKWebView>,
    _delegate: Retained<NavDelegate>,
    frame: Rect,
    opacity: f32,
}

impl Web {
    fn create(id: &str, gfx: &Gfx) -> Option<Self> {
        let mtm = MainThreadMarker::new()?;
        let config = unsafe { WKWebViewConfiguration::new(mtm) };
        let frame = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(10.0, 10.0));
        let view = unsafe { WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), frame, &config) };
        // Transparent page background, so the box's own panel shows through.
        unsafe { view.setValue_forKey(Some(&NSNumber::new_bool(false)), &NSString::from_str("drawsBackground")) };
        let delegate = NavDelegate::new(mtm, id.to_string());
        unsafe { view.setNavigationDelegate(Some(ProtocolObject::from_ref(&*delegate))) };
        view.setHidden(true);
        view.setAlphaValue(0.0);
        gfx.content.addSubview_positioned_relativeTo(&view, NSWindowOrderingMode::Below, Some(&gfx.top));
        Some(Self { id: id.to_string(), view, _delegate: delegate, frame: [0.0; 4], opacity: 0.0 })
    }

    pub fn load(&self, content: &str) -> Result<(), String> {
        let c = content.trim();
        unsafe {
            if c.starts_with("http://") || c.starts_with("https://") {
                let url = NSURL::URLWithString(&NSString::from_str(c)).ok_or_else(|| format!("invalid url: {c}"))?;
                self.view.loadRequest(&NSURLRequest::requestWithURL(&url));
            } else {
                self.view.loadHTMLString_baseURL(&NSString::from_str(&wrap_html(c)), None);
            }
        }
        Ok(())
    }

    pub fn place(&mut self, _gfx: &Gfx, r: Rect, opacity: f32, interactive: bool) -> Result<(), String> {
        if self.frame != r {
            let frame = NSRect::new(
                NSPoint::new(r[0] as f64, r[1] as f64),
                NSSize::new((r[2] - r[0]) as f64, (r[3] - r[1]) as f64),
            );
            self.view.setFrame(frame);
            self.frame = r;
        }
        if self.opacity != opacity {
            self.view.setAlphaValue(opacity as f64);
            self.view.setHidden(opacity <= 0.0);
            self.opacity = opacity;
        }
        INTERACTIVE.with_borrow_mut(|m| {
            if interactive && opacity > 0.0 {
                m.insert(self.id.clone(), r);
            } else {
                m.remove(&self.id);
            }
        });
        Ok(())
    }

    /// AppKit delivers input to the web view directly.
    pub fn mouse(&self, _kind: MouseKind, _keys: u32, _x: f32, _y: f32) {}

    pub fn close(self, _gfx: &Gfx) {
        INTERACTIVE.with_borrow_mut(|m| m.remove(&self.id));
        unsafe { self.view.setNavigationDelegate(None) };
        self.view.removeFromSuperview();
    }
}
