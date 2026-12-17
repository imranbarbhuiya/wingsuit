//! Platform-neutral types shared by the board and each platform's window, drawing and web code.

pub type Rect = [f32; 4]; // left, top, right, bottom

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Color {
    pub r: f32,
    pub g: f32,
    pub b: f32,
    pub a: f32,
}

pub fn rgba(r: u8, g: u8, b: u8, a: f32) -> Color {
    Color { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a }
}

pub fn with_alpha(c: Color, a: f32) -> Color {
    Color { a: c.a * a, ..c }
}

pub fn parse_hex(s: &str) -> Option<Color> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some(rgba((v >> 16) as u8, (v >> 8) as u8, v as u8, 1.0))
}

pub fn contains(r: &Rect, x: f32, y: f32) -> bool {
    x >= r[0] && x < r[2] && y >= r[1] && y < r[3]
}

/// Two drawing layers. Web views sit between them, so anything drawn on `Top`
/// (asks, pointer, annotations, status) stays above html boxes.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Layer {
    Base,
    Top,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Weight {
    Normal,
    Medium,
    Semibold,
}

/// A font role: the platform picks the UI or monospace family.
#[derive(Clone, Copy, Debug)]
pub struct FontSpec {
    pub size: f32,
    pub weight: Weight,
    pub mono: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Timer {
    /// Redraws every frame while something animates.
    Anim,
    /// Expiry checks and keeping the window on top, twice a second.
    House,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum MouseKind {
    Move,
    Down,
    Up,
    /// Wheel notches; positive scrolls content up (towards the start).
    Wheel(f32),
    Leave,
}

/// A mouse event in board (client) coordinates. `keys` carries platform modifier/button bits
/// that are passed through to web views.
#[derive(Clone, Copy, Debug)]
pub struct Mouse {
    pub kind: MouseKind,
    pub x: f32,
    pub y: f32,
    pub keys: u32,
}

pub struct Shot {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub screen_width: u32,
    pub screen_height: u32,
    pub origin: (i32, i32),
}

/// Receives a screenshot once it is taken, on whatever thread took it.
pub type ShotDone = Box<dyn FnOnce(Result<Shot, String>) + Send>;

/// Wraps an html fragment in a page with the board's dark, transparent styling.
pub fn wrap_html(content: &str) -> String {
    let lower: String = content.chars().take(20).collect::<String>().to_ascii_lowercase();
    if lower.starts_with("<!doctype") || lower.starts_with("<html") {
        return content.to_string();
    }
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><style>
html,body{{background:transparent;margin:0;color:#ECEEF2;font:14px/1.45 "Segoe UI",-apple-system,system-ui,sans-serif}}
body{{padding:2px 4px}}a{{color:#8AB4FF}}h1,h2,h3{{margin:.4em 0 .3em}}
table{{border-collapse:collapse;width:100%}}td,th{{border-bottom:1px solid #ffffff1f;padding:4px 8px;text-align:left}}
code,pre{{font-family:Consolas,ui-monospace,Menlo,monospace;background:#ffffff12;border-radius:4px}}pre{{padding:8px;overflow:auto}}
::-webkit-scrollbar{{width:8px;height:8px}}::-webkit-scrollbar-thumb{{background:#ffffff30;border-radius:4px}}
</style></head><body>{content}</body></html>"#
    )
}
