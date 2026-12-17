//! AppKit drawing for the board. The layer views call `Board::paint` from `drawRect:`, and these
//! methods draw into the current graphics context (flipped, in points).

use std::cell::Cell;

use objc2::{AnyThread, rc::Retained};
use objc2_app_kit::{
    NSAttributedStringNSExtendedStringDrawing, NSBezierPath, NSColor, NSCompositingOperation, NSFont,
    NSFontAttributeName, NSFontWeight, NSFontWeightBold, NSFontWeightMedium, NSFontWeightRegular,
    NSFontWeightSemibold, NSForegroundColorAttributeName, NSGraphicsContext, NSImage, NSLineBreakMode,
    NSMutableParagraphStyle, NSParagraphStyleAttributeName, NSStringDrawingOptions, NSView,
};
use objc2_foundation::{NSData, NSMutableAttributedString, NSPoint, NSRange, NSRect, NSSize, NSString};

use crate::shared::{Color, FontSpec, Layer, Rect, Weight};

type Res<T> = Result<T, String>;

fn ns_rect(r: &Rect) -> NSRect {
    NSRect::new(NSPoint::new(r[0] as f64, r[1] as f64), NSSize::new((r[2] - r[0]) as f64, (r[3] - r[1]) as f64))
}

fn ns_color(c: Color) -> Retained<NSColor> {
    NSColor::colorWithSRGBRed_green_blue_alpha(c.r as f64, c.g as f64, c.b as f64, c.a as f64)
}

fn weight(w: Weight) -> NSFontWeight {
    unsafe {
        match w {
            Weight::Normal => NSFontWeightRegular,
            Weight::Medium => NSFontWeightMedium,
            Weight::Semibold => NSFontWeightSemibold,
        }
    }
}

fn system_font(size: f64, w: NSFontWeight, mono: bool) -> Retained<NSFont> {
    if mono {
        NSFont::monospacedSystemFontOfSize_weight(size, w)
    } else {
        NSFont::systemFontOfSize_weight(size, w)
    }
}

pub struct Font {
    spec: FontSpec,
    font: Retained<NSFont>,
}

/// A laid-out run of text with a maximum width.
pub struct Text {
    s: Retained<NSMutableAttributedString>,
    spec: FontSpec,
    max_w: f64,
    wrap: bool,
    size: Cell<Option<(f32, f32)>>,
}

const DRAW_OPTS: NSStringDrawingOptions =
    NSStringDrawingOptions::UsesLineFragmentOrigin.union(NSStringDrawingOptions::UsesFontLeading);

impl Text {
    fn all(&self) -> NSRange {
        NSRange::new(0, self.s.length())
    }

    fn set_paragraph(&self) {
        let p = NSMutableParagraphStyle::new();
        p.setLineBreakMode(if self.wrap { NSLineBreakMode::ByWordWrapping } else { NSLineBreakMode::ByClipping });
        unsafe { self.s.addAttribute_value_range(NSParagraphStyleAttributeName, &p, self.all()) };
    }

    pub fn size(&self) -> (f32, f32) {
        if let Some(s) = self.size.get() {
            return s;
        }
        let w = if self.wrap { self.max_w } else { 1.0e7 };
        let r = self.s.boundingRectWithSize_options_context(NSSize::new(w, 1.0e7), DRAW_OPTS, None);
        let s = (r.size.width.ceil() as f32, r.size.height.ceil() as f32);
        self.size.set(Some(s));
        s
    }

    pub fn no_wrap(&mut self) {
        self.wrap = false;
        self.set_paragraph();
        self.size.set(None);
    }

    /// `start`/`len` are UTF-16 code units.
    pub fn bold(&mut self, start: u32, len: u32) {
        let f = system_font(self.spec.size as f64, unsafe { NSFontWeightBold }, self.spec.mono);
        unsafe { self.s.addAttribute_value_range(NSFontAttributeName, &f, NSRange::new(start as usize, len as usize)) };
        self.size.set(None);
    }

    pub fn mono(&mut self, start: u32, len: u32) {
        let f = system_font(self.spec.size as f64 * 0.92, weight(self.spec.weight), true);
        unsafe { self.s.addAttribute_value_range(NSFontAttributeName, &f, NSRange::new(start as usize, len as usize)) };
        self.size.set(None);
    }
}

pub struct Bitmap(Retained<NSImage>);

pub struct Gfx {
    /// The content view that hosts the layers and the web views between them.
    pub(super) content: Retained<NSView>,
    base: Retained<NSView>,
    pub(super) top: Retained<NSView>,
    size: NSSize,
}

impl Gfx {
    pub fn new(content: Retained<NSView>, base: Retained<NSView>, top: Retained<NSView>, size: NSSize) -> Self {
        Self { content, base, top, size }
    }

    pub fn width(&self) -> f32 {
        self.size.width as f32
    }

    pub fn height(&self) -> f32 {
        self.size.height as f32
    }

    pub fn resize(&mut self, width: f32, height: f32) -> Res<()> {
        self.size = NSSize::new(width as f64, height as f64);
        Ok(())
    }

    /// AppKit asks each layer view to draw itself, so frames are requested, not drawn here.
    pub fn immediate(&self) -> bool {
        false
    }

    pub fn invalidate(&self) {
        self.base.setNeedsDisplay(true);
        self.top.setNeedsDisplay(true);
    }

    pub fn invalidate_rect(&self, layer: Layer, r: Rect) {
        let view = if layer == Layer::Top { &self.top } else { &self.base };
        view.setNeedsDisplayInRect(ns_rect(&r));
    }

    pub fn begin(&self, _layer: Layer) -> Res<()> {
        Ok(())
    }

    pub fn end(&self, _layer: Layer) -> Res<()> {
        Ok(())
    }

    pub fn commit(&self) -> Res<()> {
        Ok(())
    }

    pub fn fill_rr(&self, r: &Rect, radius: f32, color: Color) {
        let p = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(ns_rect(r), radius as f64, radius as f64);
        ns_color(color).setFill();
        p.fill();
    }

    pub fn stroke_rr(&self, r: &Rect, radius: f32, color: Color, width: f32) {
        let p = NSBezierPath::bezierPathWithRoundedRect_xRadius_yRadius(ns_rect(r), radius as f64, radius as f64);
        p.setLineWidth(width as f64);
        ns_color(color).setStroke();
        p.stroke();
    }

    pub fn fill_rect(&self, r: &Rect, color: Color) {
        ns_color(color).setFill();
        NSBezierPath::fillRect(ns_rect(r));
    }

    pub fn fill_ellipse(&self, cx: f32, cy: f32, rx: f32, ry: f32, color: Color) {
        let p = NSBezierPath::bezierPathWithOvalInRect(ns_rect(&[cx - rx, cy - ry, cx + rx, cy + ry]));
        ns_color(color).setFill();
        p.fill();
    }

    pub fn stroke_ellipse(&self, cx: f32, cy: f32, r: f32, color: Color, width: f32) {
        let p = NSBezierPath::bezierPathWithOvalInRect(ns_rect(&[cx - r, cy - r, cx + r, cy + r]));
        p.setLineWidth(width as f64);
        ns_color(color).setStroke();
        p.stroke();
    }

    pub fn line(&self, x1: f32, y1: f32, x2: f32, y2: f32, color: Color, width: f32) {
        let p = NSBezierPath::new();
        p.moveToPoint(NSPoint::new(x1 as f64, y1 as f64));
        p.lineToPoint(NSPoint::new(x2 as f64, y2 as f64));
        p.setLineWidth(width as f64);
        ns_color(color).setStroke();
        p.stroke();
    }

    /// Closed polygon, filled and optionally outlined.
    pub fn polygon(&self, pts: &[(f32, f32)], fill: Color, outline: Option<(Color, f32)>) -> Res<()> {
        let Some(first) = pts.first() else { return Ok(()) };
        let p = NSBezierPath::new();
        p.moveToPoint(NSPoint::new(first.0 as f64, first.1 as f64));
        for q in &pts[1..] {
            p.lineToPoint(NSPoint::new(q.0 as f64, q.1 as f64));
        }
        p.closePath();
        ns_color(fill).setFill();
        p.fill();
        if let Some((c, w)) = outline {
            p.setLineWidth(w as f64);
            ns_color(c).setStroke();
            p.stroke();
        }
        Ok(())
    }

    pub fn font(&self, spec: FontSpec) -> Res<Font> {
        Ok(Font { spec, font: system_font(spec.size as f64, weight(spec.weight), spec.mono) })
    }

    pub fn text(&self, text: &str, font: &Font, max_w: f32) -> Res<Text> {
        let s = NSMutableAttributedString::initWithString(NSMutableAttributedString::alloc(), &NSString::from_str(text));
        let t = Text { s, spec: font.spec, max_w: max_w.max(1.0) as f64, wrap: true, size: Cell::new(None) };
        unsafe { t.s.addAttribute_value_range(NSFontAttributeName, &font.font, t.all()) };
        t.set_paragraph();
        Ok(t)
    }

    pub fn draw_text(&self, text: &Text, x: f32, y: f32, color: Color) {
        let (w, h) = text.size();
        unsafe { text.s.addAttribute_value_range(NSForegroundColorAttributeName, &ns_color(color), text.all()) };
        let w = if text.wrap { text.max_w } else { w as f64 + 2.0 };
        let rect = NSRect::new(NSPoint::new(x as f64, y as f64), NSSize::new(w, h as f64 + 2.0));
        text.s.drawWithRect_options_context(rect, DRAW_OPTS, None);
    }

    pub fn push_clip(&self, r: &Rect) {
        NSGraphicsContext::saveGraphicsState_class();
        NSBezierPath::clipRect(ns_rect(r));
    }

    pub fn pop_clip(&self) {
        NSGraphicsContext::restoreGraphicsState_class();
    }

    pub fn draw_bitmap(&self, bmp: &Bitmap, dest: &Rect, opacity: f32) {
        unsafe {
            bmp.0.drawInRect_fromRect_operation_fraction_respectFlipped_hints(
                ns_rect(dest),
                NSRect::ZERO,
                NSCompositingOperation::SourceOver,
                opacity as f64,
                true,
                None,
            )
        };
    }

    /// Decodes PNG/JPEG/GIF/BMP/HEIC bytes.
    pub fn decode_image(&self, bytes: &[u8]) -> Res<(Bitmap, u32, u32)> {
        let data = NSData::with_bytes(bytes);
        let img = NSImage::initWithData(NSImage::alloc(), &data).ok_or("unsupported image data")?;
        let reps = img.representations();
        let (w, h) = match reps.firstObject() {
            Some(r) if r.pixelsWide() > 0 => (r.pixelsWide() as u32, r.pixelsHigh() as u32),
            _ => {
                let s = img.size();
                (s.width as u32, s.height as u32)
            }
        };
        if w == 0 || h == 0 {
            return Err("empty image".into());
        }
        Ok((Bitmap(img), w, h))
    }
}
