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
        Foundation::{HWND, LPARAM, POINT, RECT, WPARAM},
        Graphics::DirectComposition::{IDCompositionDevice, IDCompositionEffectGroup, IDCompositionVisual},
        UI::WindowsAndMessaging::PostMessageW,
    },
    core::{HSTRING, Interface, PCWSTR, Result},
};

use crate::{WM_APP_WEB, hwnd};

pub enum EnvState {
    None,
    Pending,
    Ready(ICoreWebView2Environment),
    Failed(String),
}

pub enum WebEvent {
    Env(std::result::Result<ICoreWebView2Environment, String>),
    Controller(String, std::result::Result<ICoreWebView2CompositionController, String>),
    /// A box's page finished its navigation, so it has something to show.
    Loaded(String),
}

thread_local! {
    static EVENTS: RefCell<Vec<WebEvent>> = const { RefCell::new(Vec::new()) };
}

fn push(ev: WebEvent) {
    EVENTS.with_borrow_mut(|e| e.push(ev));
    unsafe {
        let _ = PostMessageW(Some(hwnd()), WM_APP_WEB, WPARAM(0), LPARAM(0));
    }
}

pub fn take_events() -> Vec<WebEvent> {
    EVENTS.with_borrow_mut(std::mem::take)
}

fn describe(r: Result<()>, missing: &str) -> String {
    match r {
        Err(e) => e.message().to_string(),
        Ok(()) => missing.to_string(),
    }
}

pub fn start_environment(user_data_dir: &str) -> Result<()> {
    let handler = CreateCoreWebView2EnvironmentCompletedHandler::create(Box::new(|result, env| {
        push(WebEvent::Env(match (result.is_ok(), env) {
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

pub fn start_controller(env: &ICoreWebView2Environment, window: HWND, id: String) -> Result<()> {
    let env3: ICoreWebView2Environment3 = env.cast()?;
    let handler = CreateCoreWebView2CompositionControllerCompletedHandler::create(Box::new(move |result, ctrl| {
        push(WebEvent::Controller(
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
    pub comp: ICoreWebView2CompositionController,
    pub ctrl: ICoreWebView2Controller,
    pub view: ICoreWebView2,
    pub visual: IDCompositionVisual,
    pub size: (i32, i32),
    pub offset: (f32, f32),
    effect: IDCompositionEffectGroup,
    opacity: f32,
}

impl Web {
    pub fn attach(
        id: String,
        comp: ICoreWebView2CompositionController,
        dcomp: &IDCompositionDevice,
        root: &IDCompositionVisual,
        top: &IDCompositionVisual,
    ) -> Result<Self> {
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
                push(WebEvent::Loaded(id.clone()));
                Ok(())
            }));
            let mut token = 0i64;
            view.add_NavigationCompleted(&loaded, &mut token)?;
            Ok(Self { comp, ctrl, view, visual, size: (0, 0), offset: (f32::NAN, f32::NAN), effect, opacity: 0.0 })
        }
    }

    pub fn load(&self, content: &str) -> Result<()> {
        let c = content.trim();
        unsafe {
            if c.starts_with("http://") || c.starts_with("https://") {
                self.view.Navigate(&HSTRING::from(c))
            } else {
                self.view.NavigateToString(&HSTRING::from(wrap_html(c)))
            }
        }
    }

    pub fn place(&mut self, x: f32, y: f32, w: i32, h: i32, opacity: f32) -> Result<()> {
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

    pub fn mouse(&self, kind: COREWEBVIEW2_MOUSE_EVENT_KIND, keys: u32, data: u32, x: i32, y: i32) {
        unsafe {
            let _ = self.comp.SendMouseInput(
                kind,
                COREWEBVIEW2_MOUSE_EVENT_VIRTUAL_KEYS(keys as i32),
                data,
                POINT { x, y },
            );
        }
    }

    pub fn close(&self, root: &IDCompositionVisual) {
        unsafe {
            let _ = self.ctrl.Close();
            let _ = root.RemoveVisual(&self.visual);
        }
    }
}

fn wrap_html(content: &str) -> String {
    let lower: String = content.chars().take(20).collect::<String>().to_ascii_lowercase();
    if lower.starts_with("<!doctype") || lower.starts_with("<html") {
        return content.to_string();
    }
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><style>
html,body{{background:transparent;margin:0;color:#ECEEF2;font:14px/1.45 "Segoe UI",system-ui,sans-serif}}
body{{padding:2px 4px}}a{{color:#8AB4FF}}h1,h2,h3{{margin:.4em 0 .3em}}
table{{border-collapse:collapse;width:100%}}td,th{{border-bottom:1px solid #ffffff1f;padding:4px 8px;text-align:left}}
code,pre{{font-family:Consolas,monospace;background:#ffffff12;border-radius:4px}}pre{{padding:8px;overflow:auto}}
::-webkit-scrollbar{{width:8px;height:8px}}::-webkit-scrollbar-thumb{{background:#ffffff30;border-radius:4px}}
</style></head><body>{content}</body></html>"#
    )
}
