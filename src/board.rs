//! Board state, MCP tool handling, layout and drawing. Lives on the UI thread only.

use std::{
    collections::VecDeque,
    sync::mpsc,
    time::{Duration, Instant},
};

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use webview2_com::Microsoft::Web::WebView2::Win32::*;
use windows::{
    Win32::{
        Foundation::*,
        Graphics::{
            Direct2D::{Common::D2D1_COLOR_F, ID2D1Bitmap1},
            DirectWrite::*,
        },
        UI::{
            HiDpi::GetDpiForWindow,
            Input::KeyboardAndMouse::{ReleaseCapture, SetCapture},
            WindowsAndMessaging::*,
        },
    },
    core::{Interface, Result},
};

use crate::{
    capture,
    gfx::*,
    md::{self, BlockKind},
    mcp::{Cmd, ToolResult},
    set_hit, set_pinned,
    util::{data_dir, log},
    web::{self, EnvState, Web, WebEvent},
};

const ANIM_TIMER: usize = 1;
const HOUSE_TIMER: usize = 2;
const FADE: Duration = Duration::from_millis(160);
/// An html box that is still loading shows a "Loading…" placeholder only after this long.
const SHOW_LOADING_AFTER: Duration = Duration::from_millis(1500);
const GLIDE: Duration = Duration::from_millis(260);

fn bg() -> D2D1_COLOR_F { rgba(22, 24, 30, 0.94) }
fn border() -> D2D1_COLOR_F { rgba(255, 255, 255, 0.11) }
fn text() -> D2D1_COLOR_F { rgba(236, 238, 242, 1.0) }
fn muted() -> D2D1_COLOR_F { rgba(236, 238, 242, 0.62) }
fn amber() -> D2D1_COLOR_F { rgba(255, 184, 0, 1.0) }
fn blue() -> D2D1_COLOR_F { rgba(64, 156, 255, 1.0) }
fn dark() -> D2D1_COLOR_F { rgba(20, 20, 24, 1.0) }

fn state_color(state: &str) -> D2D1_COLOR_F {
    match state {
        "listening" => blue(),
        "thinking" => rgba(168, 120, 255, 1.0),
        "working" | "done" => rgba(52, 199, 89, 1.0),
        "waiting" => amber(),
        "error" => rgba(255, 69, 58, 1.0),
        _ => rgba(150, 150, 160, 1.0),
    }
}

fn pulsing(state: &str) -> bool {
    matches!(state, "listening" | "thinking" | "working")
}

fn fade(born: Instant) -> f32 {
    (born.elapsed().as_secs_f32() / FADE.as_secs_f32()).min(1.0)
}

fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    1.0 - (1.0 - t).powi(3)
}

// ---------- argument helpers ----------

fn num(a: &Value, k: &str) -> Option<f32> {
    a.get(k).and_then(Value::as_f64).map(|v| v as f32)
}
fn string(a: &Value, k: &str) -> Option<String> {
    a.get(k).and_then(Value::as_str).map(str::to_string)
}
fn boolean(a: &Value, k: &str) -> Option<bool> {
    a.get(k).and_then(Value::as_bool)
}
fn text_result(v: Value) -> ToolResult {
    Ok(vec![json!({"type": "text", "text": v.to_string()})])
}

// ---------- items ----------

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    Markdown,
    Image,
    Html,
}

impl Kind {
    fn parse(s: &str) -> std::result::Result<Self, String> {
        match s {
            "markdown" => Ok(Self::Markdown),
            "image" => Ok(Self::Image),
            "html" => Ok(Self::Html),
            k => Err(format!("unknown kind: {k}")),
        }
    }
    fn name(self) -> &'static str {
        match self {
            Self::Markdown => "markdown",
            Self::Image => "image",
            Self::Html => "html",
        }
    }
}

struct Laid {
    kind: BlockKind,
    layout: Option<IDWriteTextLayout>,
    label: Option<IDWriteTextLayout>,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
}

struct Item {
    id: String,
    kind: Kind,
    title: Option<String>,
    content: String,
    pos: Option<(f32, f32)>,
    req_w: Option<f32>,
    req_h: Option<f32>,
    interactive: bool,
    expires: Option<Instant>,
    accent: Option<D2D1_COLOR_F>,
    born: Instant,
    // computed
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    laid: Option<(f32, Vec<Laid>, f32)>, // width, blocks, content height
    title_layout: Option<IDWriteTextLayout>,
    scroll: f32,
    bitmap: Option<(ID2D1Bitmap1, u32, u32)>,
    err: Option<String>,
    web: Option<Web>,
    web_pending: bool,
    /// Html boxes stay hidden until their page has loaded (or SHOW_LOADING_AFTER passes).
    loaded: bool,
    created: Instant,
}

impl Item {
    fn new(id: String, kind: Kind) -> Self {
        Self {
            id,
            kind,
            title: None,
            content: String::new(),
            pos: None,
            req_w: None,
            req_h: None,
            interactive: false,
            expires: None,
            accent: None,
            born: Instant::now(),
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
            laid: None,
            title_layout: None,
            scroll: 0.0,
            bitmap: None,
            err: None,
            web: None,
            web_pending: false,
            loaded: kind != Kind::Html,
            created: Instant::now(),
        }
    }

    fn shown(&self) -> bool {
        self.loaded || self.err.is_some() || self.created.elapsed() >= SHOW_LOADING_AFTER
    }

    fn rect(&self) -> Rect {
        [self.x, self.y, self.x + self.w, self.y + self.h]
    }

    fn bar(&self, s: f32) -> f32 {
        if self.title.is_some() { 30.0 * s } else { 20.0 * s }
    }

    fn bar_rect(&self, s: f32) -> Rect {
        [self.x, self.y, self.x + self.w, self.y + self.bar(s)]
    }

    fn close_rect(&self, s: f32) -> Rect {
        let b = self.bar(s);
        let size = (b - 8.0 * s).min(20.0 * s);
        let right = self.x + self.w - 6.0 * s;
        let top = self.y + (b - size) / 2.0;
        [right - size, top, right, top + size]
    }

    fn body_rect(&self, s: f32) -> Rect {
        [self.x, self.y + self.bar(s), self.x + self.w, self.y + self.h]
    }

    fn web_rect(&self, s: f32) -> Rect {
        let b = self.body_rect(s);
        [b[0] + 8.0 * s, b[1], b[2] - 8.0 * s, b[3] - 8.0 * s]
    }

    fn reset_content(&mut self) {
        self.laid = None;
        self.bitmap = None;
        self.err = None;
        self.scroll = 0.0;
    }
}

enum Shape {
    Rect([f32; 4]),
    Arrow([f32; 4]),
}

struct Mark {
    id: String,
    shape: Shape,
    label: Option<String>,
    color: D2D1_COLOR_F,
    expires: Option<Instant>,
    born: Instant,
}

struct Pointer {
    from: (f32, f32),
    to: (f32, f32),
    start: Instant,
    label: Option<String>,
}

impl Pointer {
    fn pos(&self) -> (f32, f32) {
        let t = ease(self.start.elapsed().as_secs_f32() / GLIDE.as_secs_f32());
        (self.from.0 + (self.to.0 - self.from.0) * t, self.from.1 + (self.to.1 - self.from.1) * t)
    }
}

struct Status {
    text: String,
    state: String,
    born: Instant,
    /// Client-space centre x and top y; None keeps the default top-centre spot.
    pos: (Option<f32>, Option<f32>),
}

struct Ask {
    title: Option<String>,
    question: String,
    options: Vec<String>,
    reply: mpsc::Sender<ToolResult>,
    deadline: Instant,
    born: Instant,
    hover: Option<usize>,
    rect: Rect,
    buttons: Vec<Rect>,
    /// Client-space top-left; None centres it near the top.
    pos: Option<(f32, f32)>,
}

struct Formats {
    scale: f32,
    body: IDWriteTextFormat,
    h1: IDWriteTextFormat,
    h2: IDWriteTextFormat,
    h3: IDWriteTextFormat,
    code: IDWriteTextFormat,
    title: IDWriteTextFormat,
    pill: IDWriteTextFormat,
    button: IDWriteTextFormat,
    question: IDWriteTextFormat,
    caption: IDWriteTextFormat,
}

impl Formats {
    fn new(g: &Gfx, s: f32) -> Result<Self> {
        let ui = "Segoe UI";
        let semi = DWRITE_FONT_WEIGHT_SEMI_BOLD;
        let normal = DWRITE_FONT_WEIGHT_NORMAL;
        let code = g.text_format("Consolas", 13.0 * s, normal)?;
        unsafe { code.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP)? };
        Ok(Self {
            scale: s,
            body: g.text_format(ui, 14.0 * s, normal)?,
            h1: g.text_format(ui, 20.0 * s, semi)?,
            h2: g.text_format(ui, 17.0 * s, semi)?,
            h3: g.text_format(ui, 15.0 * s, semi)?,
            code,
            title: g.text_format(ui, 12.5 * s, semi)?,
            pill: g.text_format(ui, 13.0 * s, semi)?,
            button: g.text_format(ui, 13.5 * s, semi)?,
            question: g.text_format(ui, 15.5 * s, semi)?,
            caption: g.text_format(ui, 13.0 * s, DWRITE_FONT_WEIGHT_MEDIUM)?,
        })
    }
}

fn metrics(l: &IDWriteTextLayout) -> (f32, f32) {
    let mut m = DWRITE_TEXT_METRICS::default();
    unsafe {
        let _ = l.GetMetrics(&mut m);
    }
    (m.widthIncludingTrailingWhitespace, m.height)
}

fn apply_inline(l: &IDWriteTextLayout, b: &md::Block) {
    unsafe {
        for &(start, len) in &b.bold {
            let _ = l.SetFontWeight(DWRITE_FONT_WEIGHT_BOLD, DWRITE_TEXT_RANGE { startPosition: start, length: len });
        }
        for &(start, len) in &b.code {
            let _ = l.SetFontFamilyName(
                windows::core::w!("Consolas"),
                DWRITE_TEXT_RANGE { startPosition: start, length: len },
            );
        }
    }
}

fn layout_markdown(g: &Gfx, f: &Formats, content: &str, cw: f32) -> Result<(Vec<Laid>, f32)> {
    let s = f.scale;
    let mut out = Vec::new();
    let mut y = 0.0f32;
    let mut last_gap = 0.0f32;
    for (i, b) in md::parse(content).iter().enumerate() {
        let (fmt, indent, gap_before, gap_after) = match &b.kind {
            BlockKind::Heading(1) => (&f.h1, 0.0, 6.0, 6.0),
            BlockKind::Heading(2) => (&f.h2, 0.0, 6.0, 5.0),
            BlockKind::Heading(_) => (&f.h3, 0.0, 4.0, 4.0),
            BlockKind::Para => (&f.body, 0.0, 0.0, 8.0),
            BlockKind::Bullet(level) => (&f.body, 16.0 + *level as f32 * 16.0, 0.0, 4.0),
            BlockKind::Numbered(_) => (&f.body, 22.0, 0.0, 4.0),
            BlockKind::Quote => (&f.body, 12.0, 0.0, 8.0),
            BlockKind::Code | BlockKind::Table => (&f.code, 10.0, 2.0, 10.0),
            BlockKind::Rule => (&f.body, 0.0, 4.0, 4.0),
        };
        if i > 0 {
            y += gap_before * s;
        }
        let indent = indent * s;
        if b.kind == BlockKind::Rule {
            out.push(Laid { kind: b.kind.clone(), layout: None, label: None, x: 0.0, y: y + 6.0 * s, w: cw, h: 1.0 });
            y += 13.0 * s;
            last_gap = gap_after * s;
            y += last_gap;
            continue;
        }
        let pad_v = if matches!(b.kind, BlockKind::Code | BlockKind::Table) { 8.0 * s } else { 0.0 };
        let width = cw - indent - if pad_v > 0.0 { 10.0 * s } else { 0.0 };
        let layout = g.layout(&b.text, fmt, width)?;
        if b.kind == BlockKind::Table {
            unsafe { layout.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)? };
        }
        apply_inline(&layout, b);
        let (_, h) = metrics(&layout);
        let label = match &b.kind {
            BlockKind::Bullet(level) => Some(g.layout(if *level == 0 { "•" } else { "◦" }, &f.body, 20.0 * s)?),
            BlockKind::Numbered(n) => Some(g.layout(n, &f.body, 22.0 * s)?),
            _ => None,
        };
        out.push(Laid { kind: b.kind.clone(), layout: Some(layout), label, x: indent, y: y + pad_v, w: width, h });
        y += h + pad_v * 2.0;
        last_gap = gap_after * s;
        y += last_gap;
    }
    Ok((out, (y - last_gap).max(0.0)))
}

/// Image bytes from base64, a data: URL or a file path.
fn image_bytes(content: &str) -> std::result::Result<Vec<u8>, String> {
    let c = content.trim();
    if let Some(idx) = c.find("base64,").filter(|_| c.starts_with("data:")) {
        return decode_b64(&c[idx + 7..]);
    }
    let looks_like_path = c.len() < 1024
        && (c.as_bytes().get(1) == Some(&b':') || c.starts_with("\\\\") || c.starts_with('/'));
    if looks_like_path {
        return std::fs::read(c).map_err(|e| format!("cannot read {c}: {e}"));
    }
    decode_b64(c)
}

fn decode_b64(s: &str) -> std::result::Result<Vec<u8>, String> {
    let clean: String = s.chars().filter(|c| !c.is_whitespace()).collect();
    STANDARD.decode(clean).map_err(|e| format!("invalid base64 image: {e}"))
}

// ---------- board ----------

pub struct Board {
    hwnd: HWND,
    gfx: Gfx,
    fmt: Formats,
    origin: (i32, i32),
    items: Vec<Item>,
    marks: Vec<Mark>,
    pointer: Option<Pointer>,
    status: Option<Status>,
    ask: Option<Ask>,
    rx: mpsc::Receiver<Cmd>,
    seq: u64,
    dismissed: VecDeque<String>,
    drag: Option<(String, f32, f32)>,
    hover_close: Option<String>,
    web_hover: Option<String>,
    web_env: EnvState,
    web_waiting: Vec<String>,
    anim_timer: bool,
    house_timer: bool,
    hide_from_capture: bool,
    visible: bool,
}

impl Board {
    pub fn new(hwnd: HWND, rx: mpsc::Receiver<Cmd>, origin: (i32, i32), size: (i32, i32)) -> Result<Self> {
        let gfx = Gfx::new(hwnd, size.0 as u32, size.1 as u32)?;
        let scale = unsafe { GetDpiForWindow(hwnd) } as f32 / 96.0;
        let fmt = Formats::new(&gfx, scale.max(1.0))?;
        Ok(Self {
            hwnd,
            gfx,
            fmt,
            origin,
            items: Vec::new(),
            marks: Vec::new(),
            pointer: None,
            status: None,
            ask: None,
            rx,
            seq: 0,
            dismissed: VecDeque::new(),
            drag: None,
            hover_close: None,
            web_hover: None,
            web_env: EnvState::None,
            web_waiting: Vec::new(),
            anim_timer: false,
            house_timer: false,
            hide_from_capture: true,
            visible: true,
        })
    }

    fn s(&self) -> f32 {
        self.fmt.scale
    }

    fn screen_w(&self) -> f32 {
        self.gfx.width as f32
    }

    fn screen_h(&self) -> f32 {
        self.gfx.height as f32
    }

    /// Screen coordinates to client coordinates.
    fn to_client(&self, x: f32, y: f32) -> (f32, f32) {
        (x - self.origin.0 as f32, y - self.origin.1 as f32)
    }

    fn to_screen_rect(&self, r: &Rect) -> Value {
        json!({
            "x": (r[0] + self.origin.0 as f32).round(),
            "y": (r[1] + self.origin.1 as f32).round(),
            "width": (r[2] - r[0]).round(),
            "height": (r[3] - r[1]).round(),
        })
    }

    pub fn on_display_change(&mut self, origin: (i32, i32), size: (i32, i32)) {
        self.origin = origin;
        if let Err(e) = self.gfx.resize(size.0 as u32, size.1 as u32) {
            log(format!("resize failed: {e}"));
        }
        for it in &mut self.items {
            it.laid = None;
        }
        self.render();
    }

    pub fn toggle_visible(&mut self) {
        self.set_visible(!self.visible);
    }

    fn set_visible(&mut self, on: bool) {
        self.visible = on;
        unsafe {
            let _ = ShowWindow(self.hwnd, if on { SW_SHOWNOACTIVATE } else { SW_HIDE });
        }
        if on {
            self.render();
        }
    }

    fn raise(&self) {
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }

    // ---------- commands ----------

    pub fn drain_commands(&mut self) {
        let mut changed = false;
        while let Ok(cmd) = self.rx.try_recv() {
            changed = true;
            let reply = cmd.reply.clone();
            if let Some(result) = self.handle(&cmd.tool, &cmd.args, cmd.reply) {
                let _ = reply.send(result);
            }
        }
        if changed {
            self.raise();
            self.render();
        }
    }

    /// `None` means the reply is sent later (board_ask).
    fn handle(&mut self, tool: &str, a: &Value, reply: mpsc::Sender<ToolResult>) -> Option<ToolResult> {
        Some(match tool {
            "board_show" => self.upsert(a, false),
            "board_update" => self.upsert(a, true),
            "board_remove" => self.remove(a),
            "board_clear" => {
                self.clear();
                text_result(json!({"ok": true}))
            }
            "board_status" => self.status(a),
            "board_point" => self.point(a),
            "board_annotate" => self.annotate(a),
            "board_ask" => return self.ask(a, reply),
            "board_screenshot" => self.screenshot(a),
            "board_info" => text_result(self.info()),
            "board_config" => self.config(a),
            other => Err(format!("unknown tool: {other}")),
        })
    }

    fn upsert(&mut self, a: &Value, is_update: bool) -> ToolResult {
        let id = match (string(a, "id"), is_update) {
            (Some(id), _) => id,
            (None, true) => return Err("id is required".into()),
            (None, false) => {
                self.seq += 1;
                format!("box-{}", self.seq)
            }
        };
        let kind = match string(a, "kind") {
            Some(k) => Some(Kind::parse(&k)?),
            None => None,
        };
        let existing = self.items.iter().position(|i| i.id == id);
        let idx = match (existing, is_update) {
            (None, true) => return Err(format!("no box with id {id}")),
            (Some(i), true) => i,
            (Some(i), false) => {
                // board_show with a known id replaces the box in place.
                self.close_web(i);
                self.items[i] = Item::new(id.clone(), kind.unwrap_or(Kind::Markdown));
                i
            }
            (None, false) => {
                self.items.push(Item::new(id.clone(), kind.unwrap_or(Kind::Markdown)));
                self.items.len() - 1
            }
        };

        if let Some(k) = kind.filter(|k| *k != self.items[idx].kind) {
            self.close_web(idx);
            self.items[idx].kind = k;
            self.items[idx].reset_content();
        }
        let s = self.s();
        let origin = self.origin;
        let it = &mut self.items[idx];
        if let Some(c) = string(a, "content") {
            if c != it.content {
                it.content = c;
                it.reset_content();
                if let Some(w) = &it.web {
                    if let Err(e) = w.load(&it.content) {
                        it.err = Some(e.message().to_string());
                    }
                }
            }
        } else if !is_update {
            self.items.remove(idx);
            return Err("content is required".into());
        }
        if let Some(t) = string(a, "title") {
            it.title = if t.trim().is_empty() { None } else { Some(t) };
            it.title_layout = None;
        }
        match (num(a, "x"), num(a, "y")) {
            (None, None) => {}
            (x, y) => {
                let cur = it.pos.unwrap_or((it.x, it.y));
                let x = x.map(|v| v - origin.0 as f32).unwrap_or(cur.0);
                let y = y.map(|v| v - origin.1 as f32).unwrap_or(cur.1);
                it.pos = Some((x, y));
            }
        }
        if let Some(w) = num(a, "width") {
            it.req_w = Some(w.max(120.0 * s));
            it.laid = None;
        }
        if let Some(h) = num(a, "height") {
            it.req_h = Some(h.max(60.0 * s));
        }
        if let Some(v) = boolean(a, "interactive") {
            it.interactive = v;
        }
        if let Some(t) = num(a, "ttl_seconds") {
            it.expires = (t > 0.0).then(|| Instant::now() + Duration::from_secs_f32(t));
        }
        if let Some(c) = string(a, "accent") {
            it.accent = parse_hex(&c);
        }

        self.prepare();
        let it = &self.items[idx];
        let mut out = self.to_screen_rect(&it.rect());
        out["id"] = json!(it.id);
        if let Some(e) = &it.err {
            out["warning"] = json!(e);
        }
        text_result(out)
    }

    fn close_web(&mut self, idx: usize) {
        if let Some(w) = self.items[idx].web.take() {
            w.close(&self.gfx.root);
        }
    }

    fn remove_item(&mut self, idx: usize) -> String {
        self.close_web(idx);
        self.items.remove(idx).id
    }

    fn remove(&mut self, a: &Value) -> ToolResult {
        let id = string(a, "id").ok_or("id is required")?;
        if let Some(i) = self.items.iter().position(|i| i.id == id) {
            self.remove_item(i);
        } else if let Some(i) = self.marks.iter().position(|m| m.id == id) {
            self.marks.remove(i);
        } else {
            return Err(format!("nothing with id {id}"));
        }
        text_result(json!({"ok": true}))
    }

    fn clear(&mut self) {
        while !self.items.is_empty() {
            self.remove_item(0);
        }
        self.marks.clear();
        self.pointer = None;
        self.status = None;
        if let Some(ask) = self.ask.take() {
            let _ = ask.reply.send(text_result(json!({"answer": null, "reason": "cleared"})));
        }
    }

    fn status(&mut self, a: &Value) -> ToolResult {
        let text = string(a, "text").unwrap_or_default();
        if text.trim().is_empty() {
            self.status = None;
        } else {
            let state = string(a, "state").unwrap_or_else(|| "working".into());
            let (born, prev) = match &self.status {
                Some(s) => (s.born, s.pos),
                None => (Instant::now(), (None, None)),
            };
            let pos = (
                num(a, "x").map(|x| x - self.origin.0 as f32).or(prev.0),
                num(a, "y").map(|y| y - self.origin.1 as f32).or(prev.1),
            );
            self.status = Some(Status { text, state, born, pos });
        }
        text_result(json!({"ok": true}))
    }

    fn point(&mut self, a: &Value) -> ToolResult {
        if boolean(a, "hide") == Some(true) {
            self.pointer = None;
            return text_result(json!({"ok": true}));
        }
        let (Some(x), Some(y)) = (num(a, "x"), num(a, "y")) else {
            return Err("x and y are required".into());
        };
        let to = self.to_client(x, y);
        let from = self.pointer.as_ref().map(Pointer::pos).unwrap_or(to);
        self.pointer = Some(Pointer { from, to, start: Instant::now(), label: string(a, "label") });
        text_result(json!({"ok": true}))
    }

    fn annotate(&mut self, a: &Value) -> ToolResult {
        let (Some(x), Some(y)) = (num(a, "x"), num(a, "y")) else {
            return Err("x and y are required".into());
        };
        let (x, y) = self.to_client(x, y);
        let shape = match string(a, "shape").as_deref().unwrap_or("rect") {
            "rect" => {
                let w = num(a, "width").ok_or("width is required for rect")?;
                let h = num(a, "height").ok_or("height is required for rect")?;
                Shape::Rect([x, y, x + w, y + h])
            }
            "arrow" => {
                let tx = num(a, "to_x").ok_or("to_x is required for arrow")?;
                let ty = num(a, "to_y").ok_or("to_y is required for arrow")?;
                let (tx, ty) = self.to_client(tx, ty);
                Shape::Arrow([x, y, tx, ty])
            }
            other => return Err(format!("unknown shape: {other}")),
        };
        let id = string(a, "id").unwrap_or_else(|| {
            self.seq += 1;
            format!("mark-{}", self.seq)
        });
        self.marks.retain(|m| m.id != id);
        let expires = num(a, "ttl_seconds")
            .filter(|t| *t > 0.0)
            .map(|t| Instant::now() + Duration::from_secs_f32(t));
        let color = string(a, "color").and_then(|c| parse_hex(&c)).unwrap_or_else(amber);
        self.marks.push(Mark { id: id.clone(), shape, label: string(a, "label"), color, expires, born: Instant::now() });
        text_result(json!({"id": id}))
    }

    fn ask(&mut self, a: &Value, reply: mpsc::Sender<ToolResult>) -> Option<ToolResult> {
        let question = match string(a, "question") {
            Some(q) if !q.trim().is_empty() => q,
            _ => return Some(Err("question is required".into())),
        };
        let options: Vec<String> = a
            .get("options")
            .and_then(Value::as_array)
            .map(|v| v.iter().filter_map(|o| o.as_str().map(str::to_string)).take(6).collect())
            .unwrap_or_default();
        if options.is_empty() {
            return Some(Err("at least one option is required".into()));
        }
        if let Some(prev) = self.ask.take() {
            let _ = prev.reply.send(text_result(json!({"answer": null, "reason": "superseded"})));
        }
        let timeout = num(a, "timeout_seconds").unwrap_or(120.0).clamp(1.0, 3600.0);
        self.ask = Some(Ask {
            title: string(a, "title"),
            question,
            options,
            reply,
            deadline: Instant::now() + Duration::from_secs_f32(timeout),
            born: Instant::now(),
            hover: None,
            rect: [0.0; 4],
            buttons: Vec::new(),
            pos: match (num(a, "x"), num(a, "y")) {
                (Some(x), Some(y)) => Some(self.to_client(x, y)),
                _ => None,
            },
        });
        None
    }

    fn screenshot(&mut self, a: &Value) -> ToolResult {
        let include = boolean(a, "include_board").unwrap_or(true);
        let max_w = num(a, "max_width").unwrap_or(1600.0).clamp(200.0, 8000.0) as u32;
        let flip = include == self.hide_from_capture;
        if flip {
            self.apply_affinity(!self.hide_from_capture);
            std::thread::sleep(Duration::from_millis(120));
        }
        let shot = capture::capture(&self.gfx.wic, max_w);
        if flip {
            self.apply_affinity(self.hide_from_capture);
        }
        let shot = shot.map_err(|e| format!("capture failed: {e}"))?;
        let scale = shot.screen_width as f64 / shot.width as f64;
        Ok(vec![
            json!({"type": "image", "data": STANDARD.encode(&shot.png), "mimeType": "image/png"}),
            json!({"type": "text", "text": json!({
                "width": shot.width, "height": shot.height,
                "screen": {"x": shot.origin.0, "y": shot.origin.1, "width": shot.screen_width, "height": shot.screen_height},
                "scale": scale,
                "note": "screen_x = origin_x + image_x * scale",
            }).to_string()}),
        ])
    }

    fn apply_affinity(&self, hide: bool) {
        unsafe {
            let _ = SetWindowDisplayAffinity(self.hwnd, if hide { WDA_EXCLUDEFROMCAPTURE } else { WDA_NONE });
        }
    }

    fn info(&self) -> Value {
        let items: Vec<Value> = self
            .items
            .iter()
            .map(|i| {
                let mut v = self.to_screen_rect(&i.rect());
                v["id"] = json!(i.id);
                v["kind"] = json!(i.kind.name());
                v["title"] = json!(i.title);
                v["interactive"] = json!(i.interactive);
                if let Some(e) = &i.err {
                    v["error"] = json!(e);
                }
                v
            })
            .collect();
        json!({
            "screen": {"x": self.origin.0, "y": self.origin.1, "width": self.gfx.width, "height": self.gfx.height},
            "scale": self.s(),
            "items": items,
            "annotations": self.marks.iter().map(|m| m.id.clone()).collect::<Vec<_>>(),
            "status": self.status.as_ref().map(|s| json!({"text": s.text, "state": s.state})),
            "asking": self.ask.as_ref().map(|a| json!({
                "question": a.question,
                "options": a.options,
                "buttons": a.buttons.iter().map(|b| self.to_screen_rect(b)).collect::<Vec<_>>(),
            })),
            "dismissed_by_user": self.dismissed,
            "visible": self.visible,
            "hide_from_capture": self.hide_from_capture,
        })
    }

    fn config(&mut self, a: &Value) -> ToolResult {
        if let Some(h) = boolean(a, "hide_from_capture") {
            self.hide_from_capture = h;
            self.apply_affinity(h);
        }
        if let Some(v) = boolean(a, "visible") {
            self.set_visible(v);
        }
        text_result(json!({"visible": self.visible, "hide_from_capture": self.hide_from_capture}))
    }

    // ---------- webview events ----------

    pub fn drain_web(&mut self) {
        for ev in web::take_events() {
            match ev {
                WebEvent::Env(Ok(env)) => {
                    for id in std::mem::take(&mut self.web_waiting) {
                        if let Err(e) = web::start_controller(&env, self.hwnd, id.clone()) {
                            self.web_failed(&id, e.message().to_string());
                        }
                    }
                    self.web_env = EnvState::Ready(env);
                }
                WebEvent::Env(Err(e)) => {
                    log(format!("webview2 environment failed: {e}"));
                    for id in std::mem::take(&mut self.web_waiting) {
                        self.web_failed(&id, e.clone());
                    }
                    self.web_env = EnvState::Failed(e);
                }
                WebEvent::Controller(id, Ok(comp)) => {
                    let Some(idx) = self.items.iter().position(|i| i.id == id && i.kind == Kind::Html) else {
                        if let Ok(c) = comp.cast::<ICoreWebView2Controller>() {
                            unsafe {
                                let _ = c.Close();
                            }
                        }
                        continue;
                    };
                    match Web::attach(id.clone(), comp, &self.gfx.dcomp, &self.gfx.root, &self.gfx.top) {
                        Ok(w) => {
                            let it = &mut self.items[idx];
                            if let Err(e) = w.load(&it.content) {
                                it.err = Some(e.message().to_string());
                            }
                            it.web = Some(w);
                            it.web_pending = false;
                        }
                        Err(e) => self.web_failed(&id, e.message().to_string()),
                    }
                }
                WebEvent::Controller(id, Err(e)) => self.web_failed(&id, e),
                WebEvent::Loaded(id) => {
                    if let Some(it) = self.items.iter_mut().find(|i| i.id == id && !i.loaded) {
                        if !it.shown() {
                            it.born = Instant::now(); // fade in from here, not from creation
                        }
                        it.loaded = true;
                    }
                }
            }
        }
        self.render();
    }

    fn web_failed(&mut self, id: &str, e: String) {
        if let Some(it) = self.items.iter_mut().find(|i| i.id == id) {
            it.web_pending = false;
            it.err = Some(format!("WebView2: {e}"));
        }
    }

    fn request_web(&mut self, idx: usize) {
        let id = self.items[idx].id.clone();
        self.items[idx].web_pending = true;
        match &self.web_env {
            EnvState::Ready(env) => {
                if let Err(e) = web::start_controller(env, self.hwnd, id.clone()) {
                    self.web_failed(&id, e.message().to_string());
                }
            }
            EnvState::Pending => self.web_waiting.push(id),
            EnvState::None => {
                let dir = data_dir().join("webview2");
                match web::start_environment(&dir.to_string_lossy()) {
                    Ok(()) => {
                        self.web_env = EnvState::Pending;
                        self.web_waiting.push(id);
                    }
                    Err(e) => {
                        let msg = e.message().to_string();
                        self.web_env = EnvState::Failed(msg.clone());
                        self.web_failed(&id, msg);
                    }
                }
            }
            EnvState::Failed(e) => {
                let e = e.clone();
                self.web_failed(&id, e);
            }
        }
    }

    // ---------- timers ----------

    pub fn on_timer(&mut self, id: usize) {
        if id == HOUSE_TIMER {
            self.expire();
            self.raise();
        }
        self.render();
    }

    fn expire(&mut self) {
        let now = Instant::now();
        let mut i = 0;
        while i < self.items.len() {
            if self.items[i].expires.is_some_and(|t| t <= now) {
                self.remove_item(i);
            } else {
                i += 1;
            }
        }
        self.marks.retain(|m| m.expires.is_none_or(|t| t > now));
        if self.ask.as_ref().is_some_and(|a| a.deadline <= now) {
            let ask = self.ask.take().expect("ask");
            let _ = ask.reply.send(text_result(json!({"answer": null, "reason": "timeout"})));
        }
    }

    fn animating(&self) -> bool {
        let fresh = |b: Instant| b.elapsed() < FADE;
        self.items.iter().any(|i| fresh(i.born) || !i.shown())
            || self.marks.iter().any(|m| fresh(m.born))
            || self.ask.as_ref().is_some_and(|a| fresh(a.born))
            || self.pointer.as_ref().is_some_and(|p| p.start.elapsed() < GLIDE)
            || self.status.as_ref().is_some_and(|s| fresh(s.born) || pulsing(&s.state))
    }

    fn schedule(&mut self) {
        let anim = self.visible && self.animating();
        if anim != self.anim_timer {
            unsafe {
                if anim {
                    SetTimer(Some(self.hwnd), ANIM_TIMER, 16, None);
                } else {
                    let _ = KillTimer(Some(self.hwnd), ANIM_TIMER);
                }
            }
            self.anim_timer = anim;
        }
        let house = self.ask.is_some()
            || self.items.iter().any(|i| i.expires.is_some())
            || self.marks.iter().any(|m| m.expires.is_some())
            || !self.items.is_empty();
        if house != self.house_timer {
            unsafe {
                if house {
                    SetTimer(Some(self.hwnd), HOUSE_TIMER, 500, None);
                } else {
                    let _ = KillTimer(Some(self.hwnd), HOUSE_TIMER);
                }
            }
            self.house_timer = house;
        }
    }

    // ---------- mouse ----------

    pub fn on_mouse(&mut self, msg: u32, wp: WPARAM, lp: LPARAM) {
        let s = self.s();
        let (mut x, mut y) = ((lp.0 & 0xffff) as i16 as f32, ((lp.0 >> 16) & 0xffff) as i16 as f32);
        if msg == WM_MOUSEWHEEL {
            // Wheel coordinates are in screen space.
            (x, y) = self.to_client(x, y);
        }
        let keys = (wp.0 & 0xffff) as u32;
        let mut dirty = false;

        match msg {
            WM_MOUSEMOVE => {
                if let Some((id, dx, dy)) = self.drag.clone() {
                    if let Some(it) = self.items.iter_mut().find(|i| i.id == id) {
                        it.pos = Some((x - dx, y - dy));
                        dirty = true;
                    }
                } else {
                    let close = self.top_item_at(x, y).and_then(|i| {
                        contains(&self.items[i].close_rect(s), x, y).then(|| self.items[i].id.clone())
                    });
                    if close != self.hover_close {
                        self.hover_close = close;
                        dirty = true;
                    }
                    if let Some(ask) = &mut self.ask {
                        let hover = ask.buttons.iter().position(|b| contains(b, x, y));
                        if hover != ask.hover {
                            ask.hover = hover;
                            dirty = true;
                        }
                    }
                    let web_target = self.web_target(x, y);
                    if self.web_hover != web_target.as_ref().map(|(i, ..)| self.items[*i].id.clone()) {
                        if let Some(prev) = self.web_hover.take() {
                            if let Some(w) = self.items.iter().find(|i| i.id == prev).and_then(|i| i.web.as_ref()) {
                                w.mouse(COREWEBVIEW2_MOUSE_EVENT_KIND_LEAVE, 0, 0, 0, 0);
                            }
                        }
                        self.web_hover = web_target.as_ref().map(|(i, ..)| self.items[*i].id.clone());
                    }
                    if let Some((i, wx, wy)) = web_target {
                        if let Some(w) = &self.items[i].web {
                            w.mouse(COREWEBVIEW2_MOUSE_EVENT_KIND_MOVE, keys, 0, wx, wy);
                        }
                    }
                }
            }
            WM_LBUTTONDOWN => {
                if let Some(ask) = &self.ask {
                    if let Some(choice) = ask.buttons.iter().position(|b| contains(b, x, y)) {
                        let ask = self.ask.take().expect("ask");
                        let _ = ask
                            .reply
                            .send(text_result(json!({"answer": ask.options[choice], "index": choice})));
                        self.render();
                        return;
                    }
                }
                if let Some(i) = self.top_item_at(x, y) {
                    let it = &self.items[i];
                    if contains(&it.close_rect(s), x, y) {
                        let id = self.remove_item(i);
                        self.dismissed.push_back(id);
                        if self.dismissed.len() > 20 {
                            self.dismissed.pop_front();
                        }
                        self.hover_close = None;
                        dirty = true;
                    } else if contains(&it.bar_rect(s), x, y) {
                        self.drag = Some((it.id.clone(), x - it.x, y - it.y));
                        set_pinned(true);
                        unsafe {
                            SetCapture(self.hwnd);
                        }
                    } else if let Some((i, wx, wy)) = self.web_target(x, y) {
                        if let Some(w) = &self.items[i].web {
                            w.mouse(COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_DOWN, keys, 0, wx, wy);
                        }
                    }
                }
            }
            WM_LBUTTONUP => {
                if self.drag.take().is_some() {
                    set_pinned(false);
                    unsafe {
                        let _ = ReleaseCapture();
                    }
                } else if let Some((i, wx, wy)) = self.web_target(x, y) {
                    if let Some(w) = &self.items[i].web {
                        w.mouse(COREWEBVIEW2_MOUSE_EVENT_KIND_LEFT_BUTTON_UP, keys, 0, wx, wy);
                    }
                }
            }
            WM_MOUSEWHEEL => {
                let delta = ((wp.0 >> 16) & 0xffff) as i16;
                if let Some((i, wx, wy)) = self.web_target(x, y) {
                    if let Some(w) = &self.items[i].web {
                        w.mouse(COREWEBVIEW2_MOUSE_EVENT_KIND_WHEEL, keys, delta as i32 as u32, wx, wy);
                    }
                } else if let Some(i) = self.top_item_at(x, y).filter(|&i| self.items[i].interactive) {
                    let it = &mut self.items[i];
                    if let Some((_, _, content_h)) = &it.laid {
                        let view = it.h - it.bar(s) - 18.0 * s;
                        let max = (content_h - view).max(0.0);
                        it.scroll = (it.scroll - delta as f32 / 120.0 * 48.0 * s).clamp(0.0, max);
                        dirty = true;
                    }
                }
            }
            _ => {}
        }
        if dirty {
            self.render();
        }
    }

    fn top_item_at(&self, x: f32, y: f32) -> Option<usize> {
        self.items.iter().rposition(|i| contains(&i.rect(), x, y))
    }

    /// Interactive html box under the point, with the point relative to its webview.
    fn web_target(&self, x: f32, y: f32) -> Option<(usize, i32, i32)> {
        let s = self.s();
        let i = self.top_item_at(x, y)?;
        let it = &self.items[i];
        if !it.interactive || it.web.is_none() {
            return None;
        }
        let r = it.web_rect(s);
        contains(&r, x, y).then(|| (i, (x - r[0]) as i32, (y - r[1]) as i32))
    }

    // ---------- layout ----------

    fn prepare(&mut self) {
        let scale = (unsafe { GetDpiForWindow(self.hwnd) } as f32 / 96.0).max(1.0);
        if (scale - self.fmt.scale).abs() > 0.01 {
            match Formats::new(&self.gfx, scale) {
                Ok(f) => {
                    self.fmt = f;
                    for it in &mut self.items {
                        it.laid = None;
                        it.title_layout = None;
                    }
                }
                Err(e) => log(format!("fonts: {e}")),
            }
        }
        let s = self.s();
        let (sw, sh) = (self.screen_w(), self.screen_h());
        let max_h = sh * 0.75;

        for idx in 0..self.items.len() {
            let needs_web = {
                let it = &mut self.items[idx];
                it.w = it.req_w.unwrap_or(match it.kind {
                    Kind::Markdown => 400.0,
                    Kind::Image => 440.0,
                    Kind::Html => 540.0,
                } * s);
                if it.title_layout.is_none() {
                    if let Some(t) = &it.title {
                        it.title_layout = self.gfx.layout(t, &self.fmt.title, it.w - 48.0 * s).ok();
                        if let Some(l) = &it.title_layout {
                            unsafe {
                                let _ = l.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
                            }
                        }
                    }
                }
                let bar = it.bar(s);
                let pad = 14.0 * s;
                match it.kind {
                    Kind::Markdown => {
                        let cw = it.w - 2.0 * pad;
                        if it.laid.as_ref().is_none_or(|(w, ..)| (*w - cw).abs() > 0.5) {
                            match layout_markdown(&self.gfx, &self.fmt, &it.content, cw) {
                                Ok((blocks, h)) => it.laid = Some((cw, blocks, h)),
                                Err(e) => it.err = Some(format!("layout: {e}")),
                            }
                        }
                        let content_h = it.laid.as_ref().map(|l| l.2).unwrap_or(20.0 * s);
                        it.h = it.req_h.unwrap_or((bar + 4.0 * s + content_h + pad).min(max_h));
                    }
                    Kind::Image => {
                        if it.bitmap.is_none() && it.err.is_none() {
                            match image_bytes(&it.content).and_then(|b| {
                                self.gfx.decode_image(&b).map_err(|e| format!("cannot decode image: {e}"))
                            }) {
                                Ok(b) => it.bitmap = Some(b),
                                Err(e) => it.err = Some(e),
                            }
                        }
                        let inner = it.w - 2.0 * pad;
                        let img_h = match &it.bitmap {
                            Some((_, w, h)) => inner * *h as f32 / (*w).max(1) as f32,
                            None => 40.0 * s,
                        };
                        it.h = it.req_h.unwrap_or((bar + img_h + pad).min(max_h));
                    }
                    Kind::Html => {
                        it.h = it.req_h.unwrap_or(360.0 * s);
                    }
                }
                it.kind == Kind::Html && it.web.is_none() && !it.web_pending && it.err.is_none()
            };
            if needs_web {
                self.request_web(idx);
            }
        }

        // Stack boxes without a position in columns from the top right.
        let margin = 16.0 * s;
        let gap = 12.0 * s;
        let top = margin;
        let mut right = sw - margin;
        let mut y = top;
        let mut col_w = 0.0f32;
        for it in self.items.iter_mut() {
            if let Some((x, py)) = it.pos {
                it.x = x.clamp(-it.w + 60.0 * s, sw - 60.0 * s);
                it.y = py.clamp(0.0, sh - 30.0 * s);
                continue;
            }
            if y > top && y + it.h > sh - margin {
                right -= col_w + gap;
                y = top;
                col_w = 0.0;
            }
            it.x = right - it.w;
            it.y = y;
            y += it.h + gap;
            col_w = col_w.max(it.w);
        }

        for it in self.items.iter_mut() {
            let r = it.web_rect(s);
            let opacity = if it.shown() { fade(it.born) } else { 0.0 };
            if let Some(w) = &mut it.web {
                if let Err(e) = w.place(r[0], r[1], (r[2] - r[0]) as i32, (r[3] - r[1]) as i32, opacity) {
                    log(format!("webview place: {e}"));
                }
            }
        }
    }

    fn hit_regions(&self) -> Vec<Rect> {
        let s = self.s();
        let (ox, oy) = (self.origin.0 as f32, self.origin.1 as f32);
        let shift = |r: Rect| [r[0] + ox, r[1] + oy, r[2] + ox, r[3] + oy];
        let mut out: Vec<Rect> = self
            .items
            .iter()
            .filter(|i| i.shown())
            .map(|i| shift(if i.interactive { i.rect() } else { i.bar_rect(s) }))
            .collect();
        if let Some(a) = &self.ask {
            out.push(shift(a.rect));
        }
        out
    }

    // ---------- drawing ----------

    pub fn render(&mut self) {
        if !self.visible {
            self.schedule();
            return;
        }
        self.prepare();
        if let Err(e) = self.draw() {
            log(format!("draw failed: {e}"));
        }
        set_hit(self.hit_regions());
        self.schedule();
    }

    fn draw(&mut self) -> Result<()> {
        self.gfx.begin(Layer::Base)?;
        for i in 0..self.items.len() {
            self.draw_item(i)?;
        }
        self.gfx.end(Layer::Base)?;
        self.gfx.begin(Layer::Top)?;
        for m in &self.marks {
            self.draw_mark(m)?;
        }
        self.draw_ask()?;
        self.draw_pointer()?;
        self.draw_status()?;
        self.gfx.end(Layer::Top)?;
        self.gfx.commit()
    }

    fn panel(&self, r: &Rect, radius: f32, a: f32) {
        let s = self.s();
        let g = &self.gfx;
        g.fill_rr(&[r[0] - 1.0 * s, r[1] + 2.0 * s, r[2] + 1.0 * s, r[3] + 6.0 * s], radius + 2.0 * s, rgba(0, 0, 0, 0.16 * a));
        g.fill_rr(&[r[0], r[1] + 1.0 * s, r[2], r[3] + 3.0 * s], radius, rgba(0, 0, 0, 0.18 * a));
        g.fill_rr(r, radius, with_alpha(bg(), a));
        g.stroke_rr(r, radius, with_alpha(border(), a), 1.0);
    }

    fn draw_item(&self, idx: usize) -> Result<()> {
        let s = self.s();
        let g = &self.gfx;
        let it = &self.items[idx];
        if !it.shown() {
            return Ok(());
        }
        let a = fade(it.born);
        let r = it.rect();
        self.panel(&r, 12.0 * s, a);
        if let Some(c) = it.accent {
            g.fill_rr(&[r[0] + 1.0, r[1] + 10.0 * s, r[0] + 4.0 * s, r[3] - 10.0 * s], 2.0 * s, with_alpha(c, a));
        }
        let bar = it.bar(s);
        if let Some(l) = &it.title_layout {
            let (_, th) = metrics(l);
            g.push_clip(&[r[0], r[1], r[2] - 30.0 * s, r[1] + bar]);
            g.draw_layout(l, r[0] + 14.0 * s, r[1] + (bar - th) / 2.0 + 1.0 * s, with_alpha(muted(), a));
            g.pop_clip();
        }
        let c = it.close_rect(s);
        let hovered = self.hover_close.as_deref() == Some(it.id.as_str());
        if hovered {
            g.fill_rr(&c, 5.0 * s, rgba(255, 255, 255, 0.14 * a));
        }
        let (cx, cy, k) = ((c[0] + c[2]) / 2.0, (c[1] + c[3]) / 2.0, 3.5 * s);
        let xc = with_alpha(if hovered { text() } else { muted() }, a * 0.8);
        g.line(cx - k, cy - k, cx + k, cy + k, xc, 1.4 * s);
        g.line(cx - k, cy + k, cx + k, cy - k, xc, 1.4 * s);

        let body = it.body_rect(s);
        let pad = 14.0 * s;
        if let Some(e) = &it.err {
            let l = g.layout(e, &self.fmt.body, it.w - 2.0 * pad)?;
            g.draw_layout(&l, body[0] + pad, body[1] + 4.0 * s, with_alpha(rgba(255, 120, 110, 1.0), a));
            return Ok(());
        }
        match it.kind {
            Kind::Markdown => {
                let clip = [body[0], body[1], body[2], body[3] - 4.0 * s];
                g.push_clip(&clip);
                if let Some((_, blocks, _)) = &it.laid {
                    let ox = body[0] + pad;
                    let oy = body[1] + 4.0 * s - it.scroll;
                    for b in blocks {
                        self.draw_block(b, ox, oy, a);
                    }
                }
                g.pop_clip();
            }
            Kind::Image => {
                if let Some((bmp, w, h)) = &it.bitmap {
                    let inner_w = it.w - 2.0 * pad;
                    let avail_h = body[3] - body[1] - pad;
                    let k = (inner_w / *w as f32).min(avail_h / *h as f32);
                    let (dw, dh) = (*w as f32 * k, *h as f32 * k);
                    let dx = body[0] + pad + (inner_w - dw) / 2.0;
                    g.draw_bitmap(bmp, &[dx, body[1], dx + dw, body[1] + dh], a);
                }
            }
            Kind::Html => {
                if it.web.is_none() {
                    let l = g.layout("Loading…", &self.fmt.body, 200.0 * s)?;
                    g.draw_layout(&l, body[0] + pad, body[1] + 4.0 * s, with_alpha(muted(), a));
                }
            }
        }
        Ok(())
    }

    fn draw_block(&self, b: &Laid, ox: f32, oy: f32, a: f32) {
        let s = self.s();
        let g = &self.gfx;
        let (x, y) = (ox + b.x, oy + b.y);
        match &b.kind {
            BlockKind::Rule => g.fill_rect(&[ox, y, ox + b.w, y + 1.0], with_alpha(border(), a)),
            BlockKind::Code | BlockKind::Table => {
                let pad = 8.0 * s;
                g.fill_rr(
                    &[ox, y - pad, ox + b.w + b.x + 10.0 * s, y + b.h + pad],
                    6.0 * s,
                    rgba(255, 255, 255, 0.07 * a),
                );
                g.push_clip(&[ox, y - pad, ox + b.w + b.x + 6.0 * s, y + b.h + pad]);
                if let Some(l) = &b.layout {
                    g.draw_layout(l, x, y, with_alpha(text(), a));
                }
                g.pop_clip();
            }
            BlockKind::Quote => {
                g.fill_rr(&[ox, y + 2.0 * s, ox + 3.0 * s, y + b.h - 2.0 * s], 1.5 * s, with_alpha(border(), a * 2.0));
                if let Some(l) = &b.layout {
                    g.draw_layout(l, x, y, with_alpha(muted(), a));
                }
            }
            kind => {
                if let Some(label) = &b.label {
                    let lx = match kind {
                        BlockKind::Numbered(_) => x - 22.0 * s,
                        _ => x - 13.0 * s,
                    };
                    g.draw_layout(label, lx, y, with_alpha(muted(), a));
                }
                if let Some(l) = &b.layout {
                    g.draw_layout(l, x, y, with_alpha(text(), a));
                }
            }
        }
    }

    fn tag(&self, text_s: &str, x: f32, bottom: f32, color: D2D1_COLOR_F, a: f32) -> Result<()> {
        let s = self.s();
        let l = self.gfx.layout(text_s, &self.fmt.caption, 360.0 * s)?;
        let (tw, th) = metrics(&l);
        let r = [x, bottom - th - 8.0 * s, x + tw + 14.0 * s, bottom];
        self.gfx.fill_rr(&r, 6.0 * s, with_alpha(color, a));
        self.gfx.draw_layout(&l, x + 7.0 * s, r[1] + 4.0 * s, with_alpha(dark(), a));
        Ok(())
    }

    fn draw_mark(&self, m: &Mark) -> Result<()> {
        let s = self.s();
        let g = &self.gfx;
        let a = fade(m.born);
        match m.shape {
            Shape::Rect(r) => {
                g.fill_rr(&r, 6.0 * s, with_alpha(m.color, 0.12 * a));
                g.stroke_rr(&r, 6.0 * s, with_alpha(m.color, a), 2.5 * s);
                if let Some(label) = &m.label {
                    self.tag(label, r[0], r[1] - 4.0 * s, m.color, a)?;
                }
            }
            Shape::Arrow([x1, y1, x2, y2]) => {
                let (dx, dy) = (x2 - x1, y2 - y1);
                let len = (dx * dx + dy * dy).sqrt().max(1.0);
                let (ux, uy) = (dx / len, dy / len);
                let head = 16.0 * s;
                let (bx, by) = (x2 - ux * head, y2 - uy * head);
                g.line(x1, y1, bx, by, with_alpha(m.color, a), 3.0 * s);
                g.polygon(
                    &[(x2, y2), (bx - uy * head * 0.5, by + ux * head * 0.5), (bx + uy * head * 0.5, by - ux * head * 0.5)],
                    with_alpha(m.color, a),
                    None,
                )?;
                if let Some(label) = &m.label {
                    self.tag(label, x1 - 6.0 * s, y1 - 6.0 * s, m.color, a)?;
                }
            }
        }
        Ok(())
    }

    fn draw_pointer(&self) -> Result<()> {
        let Some(p) = &self.pointer else { return Ok(()) };
        let s = self.s();
        let g = &self.gfx;
        let (x, y) = p.pos();
        let k = 1.35 * s;
        let shape = [(0.0, 0.0), (0.0, 17.0), (4.6, 13.2), (7.6, 20.0), (10.2, 18.9), (7.3, 12.4), (13.0, 12.4)];
        let shadow: Vec<(f32, f32)> = shape.iter().map(|(px, py)| (x + px * k + 1.5 * s, y + py * k + 2.0 * s)).collect();
        g.polygon(&shadow, rgba(0, 0, 0, 0.25), None)?;
        let pts: Vec<(f32, f32)> = shape.iter().map(|(px, py)| (x + px * k, y + py * k)).collect();
        g.polygon(&pts, dark(), Some((rgba(255, 255, 255, 1.0), 1.6 * s)))?;
        if let Some(label) = &p.label {
            let l = g.layout(label, &self.fmt.caption, 340.0 * s)?;
            let (tw, th) = metrics(&l);
            let bx = x + 18.0 * k;
            let by = y + 18.0 * k;
            let r = [bx, by, bx + tw + 20.0 * s, by + th + 12.0 * s];
            g.fill_rr(&[r[0], r[1] + 2.0 * s, r[2], r[3] + 3.0 * s], 9.0 * s, rgba(0, 0, 0, 0.20));
            g.fill_rr(&r, 9.0 * s, rgba(255, 255, 255, 0.97));
            g.draw_layout(&l, bx + 10.0 * s, by + 6.0 * s, dark());
        }
        Ok(())
    }

    fn draw_status(&self) -> Result<()> {
        let Some(st) = &self.status else { return Ok(()) };
        let s = self.s();
        let g = &self.gfx;
        let a = fade(st.born);
        let l = g.layout(&st.text, &self.fmt.pill, self.screen_w() * 0.5)?;
        unsafe { l.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP)? };
        let (tw, th) = metrics(&l);
        let h = 34.0 * s;
        let w = tw + 46.0 * s;
        let cx = st.pos.0.unwrap_or(self.screen_w() / 2.0);
        let x = (cx - w / 2.0).clamp(0.0, (self.screen_w() - w).max(0.0));
        let y = st.pos.1.unwrap_or(10.0 * s).clamp(0.0, (self.screen_h() - h).max(0.0));
        let r = [x, y, x + w, y + h];
        self.panel(&r, h / 2.0, a);
        let color = state_color(&st.state);
        let (cx, cy) = (x + 19.0 * s, y + h / 2.0);
        if pulsing(&st.state) {
            let t = (st.born.elapsed().as_secs_f32() % 1.4) / 1.4;
            g.stroke_ellipse(cx, cy, 4.5 * s + t * 7.0 * s, with_alpha(color, (1.0 - t) * 0.7 * a), 1.6 * s);
        }
        g.fill_ellipse(cx, cy, 4.5 * s, 4.5 * s, with_alpha(color, a));
        g.draw_layout(&l, x + 32.0 * s, y + (h - th) / 2.0, with_alpha(text(), a));
        Ok(())
    }

    fn draw_ask(&mut self) -> Result<()> {
        let s = self.s();
        let sw = self.screen_w();
        let sh = self.screen_h();
        let Some(ask) = &self.ask else { return Ok(()) };
        let g = &self.gfx;
        let a = fade(ask.born);
        let w = 460.0 * s;
        let pad = 18.0 * s;
        let (x, y) = match ask.pos {
            Some((x, y)) => (x.clamp(0.0, (sw - w).max(0.0)), y.clamp(0.0, sh * 0.85)),
            None => ((sw - w) / 2.0, sh * 0.18),
        };
        let inner = w - 2.0 * pad;

        let title = ask.title.as_deref().map(|t| g.layout(t, &self.fmt.title, inner)).transpose()?;
        let q = g.layout(&ask.question, &self.fmt.question, inner)?;
        let (_, qh) = metrics(&q);
        let th = title.as_ref().map(|t| metrics(t).1 + 6.0 * s).unwrap_or(0.0);

        // Lay buttons out in rows.
        let bh = 36.0 * s;
        let gap = 8.0 * s;
        let mut labels = Vec::new();
        let mut rows: Vec<Vec<(usize, f32)>> = vec![Vec::new()];
        let mut row_w = 0.0;
        for (i, o) in ask.options.iter().enumerate() {
            let l = g.layout(o, &self.fmt.button, inner - 28.0 * s)?;
            let bw = (metrics(&l).0 + 28.0 * s).min(inner);
            if row_w > 0.0 && row_w + gap + bw > inner {
                rows.push(Vec::new());
                row_w = 0.0;
            }
            row_w += if row_w > 0.0 { gap } else { 0.0 } + bw;
            rows.last_mut().expect("row").push((i, bw));
            labels.push(l);
        }
        let buttons_h = rows.len() as f32 * bh + (rows.len() as f32 - 1.0) * gap;
        let h = pad + th + qh + 16.0 * s + buttons_h + pad;
        let rect = [x, y, x + w, y + h];
        self.panel(&rect, 14.0 * s, a);
        // A question must stay readable over anything, so it is fully opaque unlike boxes.
        g.fill_rr(&rect, 14.0 * s, with_alpha(D2D1_COLOR_F { a: 1.0, ..bg() }, a));
        g.stroke_rr(&rect, 14.0 * s, with_alpha(blue(), 0.55 * a), 1.5 * s);
        let mut cy = y + pad;
        if let Some(t) = &title {
            g.draw_layout(t, x + pad, cy, with_alpha(muted(), a));
            cy += th;
        }
        g.draw_layout(&q, x + pad, cy, with_alpha(text(), a));
        cy += qh + 16.0 * s;

        let mut rects = vec![[0.0; 4]; ask.options.len()];
        for row in &rows {
            let mut bx = x + pad;
            for &(i, bw) in row {
                let r = [bx, cy, bx + bw, cy + bh];
                let hover = ask.hover == Some(i);
                if i == 0 {
                    g.fill_rr(&r, 9.0 * s, with_alpha(blue(), if hover { 1.0 } else { 0.88 } * a));
                } else {
                    g.fill_rr(&r, 9.0 * s, rgba(255, 255, 255, if hover { 0.16 } else { 0.08 } * a));
                    g.stroke_rr(&r, 9.0 * s, with_alpha(border(), a * 1.5), 1.0);
                }
                let (lw, lh) = metrics(&labels[i]);
                g.draw_layout(&labels[i], bx + (bw - lw) / 2.0, cy + (bh - lh) / 2.0, with_alpha(text(), a));
                rects[i] = r;
                bx += bw + gap;
            }
            cy += bh + gap;
        }
        if let Some(ask) = &mut self.ask {
            ask.rect = rect;
            ask.buttons = rects;
        }
        Ok(())
    }
}
