//! WebView2 in visual-hosting (composition) mode, created only for html boxes.
//! Completion callbacks don't touch board state directly: they queue an event and post a
//! message, so the board handles them from its own window procedure.

use std::cell::RefCell;

use webview2_com::{
    CreateCoreWebView2CompositionControllerCompletedHandler, CreateCoreWebView2EnvironmentCompletedHandler,
    Microsoft::Web::WebView2::Win32::*, NavigationCompletedEventHandler,
};
use windows::{
    Win32::{
        Foundation::{HWND, POINT, RECT},
        Graphics::DirectComposition::{IDCompositionDevice, IDCompositionEffectGroup, IDCompositionVisual},
    },
    core::{HSTRING, Interface, PCWSTR, Result},
};

use super::{Gfx, Window, wake_web};
use crate::{
    shared::{MouseKind, Rect, wrap_html},
    util::data_dir,
};

enum EnvState {
    None,
    Pending,
    Ready(ICoreWebView2Environment),
    Failed(String),
}

/// What the board hears about its web views.
pub enum WebEvent {
    Ready(String, Web),
    Failed(String, String),
    /// A box's page finished its navigation, so it has something to show.
    Loaded(String),
}

enum Raw {
    Env(std::result::Result<ICoreWebView2Environment, String>),
    Controller(String, std::result::Result<ICoreWebView2CompositionController, String>),
    Loaded(String),
}

thread_local! {
    static EVENTS: RefCell<Vec<Raw>> = const { RefCell::new(Vec::new()) };
}

fn push(ev: Raw) {
    EVENTS.with_borrow_mut(|e| e.push(ev));
    wake_web();
}

/// Creates the shared WebView2 environment on first use and a controller per html box.
pub struct WebHost {
    env: EnvState,
    waiting: Vec<String>,
    out: Vec<WebEvent>,
}

impl WebHost {
    pub const NAME: &str = "WebView2";

    pub fn new() -> Self {
        Self { env: EnvState::None, waiting: Vec::new(), out: Vec::new() }
    }

    pub fn request(&mut self, id: &str, window: &Window, _gfx: &Gfx) {
        let id = id.to_string();
        match &self.env {
            EnvState::Ready(env) => {
                if let Err(e) = start_controller(env, window.hwnd, id.clone()) {
                    self.failed(id, e.message().to_string());
                }
            }
            EnvState::Pending => self.waiting.push(id),
            EnvState::None => match start_environment(&data_dir().join("webview2").to_string_lossy()) {
                Ok(()) => {
                    self.env = EnvState::Pending;
                    self.waiting.push(id);
                }
                Err(e) => {
                    let msg = e.message().to_string();
                    self.env = EnvState::Failed(msg.clone());
                    self.failed(id, msg);
                }
            },
            EnvState::Failed(e) => {
                let e = e.clone();
                self.failed(id, e);
            }
        }
    }

    fn failed(&mut self, id: String, e: String) {
        self.out.push(WebEvent::Failed(id, e));
        wake_web();
    }

    pub fn poll(&mut self, window: &Window, gfx: &Gfx) -> Vec<WebEvent> {
        for ev in EVENTS.with_borrow_mut(std::mem::take) {
            match ev {
                Raw::Env(Ok(env)) => {
                    for id in std::mem::take(&mut self.waiting) {
                        if let Err(e) = start_controller(&env, window.hwnd, id.clone()) {
                            self.out.push(WebEvent::Failed(id, e.message().to_string()));
                        }
                    }
                    self.env = EnvState::Ready(env);
                }
                Raw::Env(Err(e)) => {
                    crate::util::log(format!("webview2 environment failed: {e}"));
                    for id in std::mem::take(&mut self.waiting) {
                        self.out.push(WebEvent::Failed(id, e.clone()));
                    }
                    self.env = EnvState::Failed(e);
                }
                Raw::Controller(id, Ok(comp)) => match Web::attach(id.clone(), comp, gfx) {
                    Ok(w) => self.out.push(WebEvent::Ready(id, w)),
                    Err(e) => self.out.push(WebEvent::Failed(id, e.message().to_string())),
                },
                Raw::Controller(id, Err(e)) => self.out.push(WebEvent::Failed(id, e)),
                Raw::Loaded(id) => self.out.push(WebEvent::Loaded(id)),
            }
        }
        std::mem::take(&mut self.out)
    }
}

fn describe(r: Result<()>, missing: &str) -> String {
    match r {
        Err(e) => e.message().to_string(),
        Ok(()) => missing.to_string(),
    }
}

fn start_environment(user_data_dir: &str) -> Result<()> {
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(|result, env| {
        push(Raw::Env(match (result.is_ok(), env) {
            (true, Some(env)) => Ok(env),
            (_, _) => Err(describe(result, "no environment")),
        }));
        Ok(())
    }));
    unsafe {
        CreateCoreWebView2EnvironmentWithOptions(
            PCWSTR::null(),
            &HSTRING::from(user_data_dir),
            None::<&ICoreWebView2EnvironmentOptions>,
            &handler,
        )
    }
}

fn start_controller(env: &ICoreWebView2Environment, window: HWND, id: String) -> Result<()> {
    let env3: ICoreWebView2Environment3 = env.cast()?;
    let handler = CreateCoreWebView2CompositionControllerCompletedHandler::create(Box::new(move |result, ctrl| {
        push(Raw::Controller(
            id,
            match (result.is_ok(), ctrl) {
                (true, Some(c)) => Ok(c),
                (_, _) => Err(describe(result, "no controller")),
            },
        ));
        Ok(())
    }));
    unsafe { env3.CreateCoreWebView2CompositionController(window, &handler) }
}

pub struct Web {
    comp: ICoreWebView2CompositionController,
    ctrl: ICoreWebView2Controller,
    view: ICoreWebView2,
    visual: IDCompositionVisual,
    size: (i32, i32),
    offset: (f32, f32),
    effect: IDCompositionEffectGroup,
    opacity: f32,
}

impl Web {
    fn attach(id: String, comp: ICoreWebView2CompositionController, gfx: &Gfx) -> Result<Self> {
        let (dcomp, root, top): (&IDCompositionDevice, &IDCompositionVisual, &IDCompositionVisual) =
            (&gfx.dcomp, &gfx.root, &gfx.top);
        unsafe {
            let visual = dcomp.CreateVisual()?;
            // Hidden until the box fades in, so a half-loaded page never shows without its box.
            let effect = dcomp.CreateEffectGroup()?;
            effect.SetOpacity2(0.0)?;
            visual.SetEffect(&effect)?;
            // Just below the board's top layer: above box backgrounds, under asks and the pointer.
            root.AddVisual(&visual, false, top)?;
            comp.SetRootVisualTarget(&visual)?;
            let ctrl: ICoreWebView2Controller = comp.cast()?;
            if let Ok(c2) = ctrl.cast::<ICoreWebView2Controller2>() {
                c2.SetDefaultBackgroundColor(COREWEBVIEW2_COLOR { A: 0, R: 0, G: 0, B: 0 })?;
            }
            ctrl.SetIsVisible(true)?;
            let view = ctrl.CoreWebView2()?;
            let settings = view.Settings()?;
            settings.SetAreDefaultContextMenusEnabled(false)?;
            settings.SetIsStatusBarEnabled(false)?;
            settings.SetAreDevToolsEnabled(false)?;
            settings.SetIsZoomControlEnabled(false)?;
            let loaded = NavigationCompletedEventHandler::create(Box::new(move |_, _| {
                push(Raw::Loaded(id.clone()));
                Ok(())
            }));
            let mut token = 0i64;
            view.add_NavigationCompleted(&loaded, &mut token)?;
            Ok(Self { comp, ctrl, view, visual, size: (0, 0), offset: (f32::NAN, f32::NAN), effect, opacity: 0.0 })
        }
    }

    pub fn load(&self, content: &str) -> std::result::Result<(), String> {
        let c = content.trim();
        unsafe {
            if c.starts_with("http://") || c.starts_with("https://") {
                self.view.Navigate(&HSTRING::from(c))
            } else {
                self.view.NavigateToString(&HSTRING::from(wrap_html(c)))
            }
        }
        .map_err(|e| e.message().to_string())
    }

    /// Mouse input reaches the web view through `mouse`, so `interactive` needs no work here.
    pub fn place(&mut self, _gfx: &Gfx, r: Rect, opacity: f32, _interactive: bool) -> std::result::Result<(), String> {
        let (x, y, w, h) = (r[0], r[1], (r[2] - r[0]) as i32, (r[3] - r[1]) as i32);
        self.place_inner(x, y, w, h, opacity).map_err(|e| e.message().to_string())
    }

    fn place_inner(&mut self, x: f32, y: f32, w: i32, h: i32, opacity: f32) -> Result<()> {
        unsafe {
            if self.opacity != opacity {
                self.effect.SetOpacity2(opacity)?;
                self.opacity = opacity;
            }
            if self.offset != (x, y) {
                self.visual.SetOffsetX2(x)?;
                self.visual.SetOffsetY2(y)?;
                self.offset = (x, y);
            }
            if self.size != (w, h) {
                self.ctrl.SetBounds(RECT { left: 0, top: 0, right: w, bottom: h })?;
                self.size = (w, h);
            }
        }
        Ok(())
    }

    pub fn mouse(&self, kind: MouseKind, keys: u32, x: f32, y: f32) {
        let (kind, data) = match kind {
            MouseKind::Move => (COREWEBVIEW2_MOUSE_EVENT_KIND_MOVE, 0),
            MouseKind::Down => (COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOWN, 0),
            MouseKind::Up => (COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_UP, 0),
            MouseKind::Wheel(n) => (COREWEBVIEW2_MOUSE_EVENT_KIND_WHEEL, (n * 120.0) as i32 as u32),
            MouseKind::Leave => (COREWEBVIEW2_MOUSE_EVENT_KIND_LEAVE, 0),
        };
        unsafe {
            let _ = self.comp.SendMouseInput(
                kind,
                COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS(keys as i32),
                data,
                POINT { x: x as i32, y: y as i32 },
            );
        }
    }

    pub fn close(self, gfx: &Gfx) {
        unsafe {
            let _ = self.ctrl.Close();
            let _ = gfx.root.RemoveVisual(&self.visual);
        }
    }
}
