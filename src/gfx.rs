//! Direct3D 11 + Direct2D drawing into a composition swap chain hosted by DirectComposition.

use std::mem::ManuallyDrop;

use windows::{
    Win32::{
        Foundation::HWND,
        Graphics::{
            Direct2D::{Common::*, *},
            Direct3D::D3D_DRIVER_TYPE_HARDWARE,
            Direct3D11::*,
            DirectComposition::*,
            DirectWrite::*,
            Dxgi::{Common::*, *},
            Imaging::*,
        },
        System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance},
    },
    core::{Interface, PCWSTR, Result},
};

use windows_numerics::Vector2;

use crate::util::wide;

pub type Rect = [f32; 4]; // left, top, right, bottom

pub fn rgba(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a }
}

pub fn with_alpha(c: D2D1_COLOR_F, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { a: c.a * a, ..c }
}

pub fn parse_hex(s: &str) -> Option<D2D1_COLOR_F> {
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

fn d2r(r: &Rect) -> D2D_RECT_F {
    D2D_RECT_F { left: r[0], top: r[1], right: r[2], bottom: r[3] }
}

/// Two drawing layers. Web views are composited between them, so anything drawn on `Top`
/// (asks, pointer, annotations, status) stays above html boxes.
#[derive(Clone, Copy)]
pub enum Layer {
    Base,
    Top,
}

pub struct Gfx {
    pub d2d: ID2D1Factory1,
    pub dc: ID2D1DeviceContext,
    swap: IDXGISwapChain1,
    top_swap: IDXGISwapChain1,
    pub dcomp: IDCompositionDevice,
    _target: IDCompositionTarget,
    pub root: IDCompositionVisual,
    /// The visual hosting the top layer; web views are inserted just below it.
    pub top: IDCompositionVisual,
    pub dwrite: IDWriteFactory,
    pub wic: IWICImagingFactory,
    brush: ID2D1SolidColorBrush,
    pub width: u32,
    pub height: u32,
}

impl Gfx {
    pub fn new(hwnd: HWND, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let mut d3d: Option<ID3D11Device> = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                Default::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d),
                None,
                None,
            )?;
            let d3d = d3d.expect("d3d device");
            let dxgi_device: IDXGIDevice = d3d.cast()?;

            let d2d: ID2D1Factory1 =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, Some(&D2D1_FACTORY_OPTIONS::default()))?;
            let device = d2d.CreateDevice(&dxgi_device)?;
            let dc = device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);

            let factory: IDXGIFactory2 = CreateDXGIFactory2(DXGI_CREATE_FACTORY_FLAGS(0))?;
            let swap = factory.CreateSwapChainForComposition(&d3d, &swap_desc(width, height), None)?;
            let top_swap = factory.CreateSwapChainForComposition(&d3d, &swap_desc(width, height), None)?;

            let dcomp: IDCompositionDevice = DCompositionCreateDevice(&dxgi_device)?;
            let target = dcomp.CreateTargetForHwnd(hwnd, true)?;
            let root = dcomp.CreateVisual()?;
            let content = dcomp.CreateVisual()?;
            content.SetContent(&swap)?;
            root.AddVisual(&content, false, None::<&IDCompositionVisual>)?;
            let top = dcomp.CreateVisual()?;
            top.SetContent(&top_swap)?;
            // insertAbove=false with no reference puts it above all siblings.
            root.AddVisual(&top, false, None::<&IDCompositionVisual>)?;
            target.SetRoot(&root)?;
            dcomp.Commit()?;

            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)?;
            let brush = dc.CreateSolidColorBrush(&rgba(255, 255, 255, 1.0), None)?;

            Ok(Self { d2d, dc, swap, top_swap, dcomp, _target: target, root, top, dwrite, wic, brush, width, height })
        }
    }

    pub fn resize(&mut self, width: u32, height: u32) -> Result<()> {
        if width == self.width && height == self.height {
            return Ok(());
        }
        unsafe {
            self.dc.SetTarget(None);
            self.swap.ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
            self.top_swap.ResizeBuffers(0, width, height, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))?;
        }
        self.width = width;
        self.height = height;
        Ok(())
    }

    fn chain(&self, layer: Layer) -> &IDXGISwapChain1 {
        match layer {
            Layer::Base => &self.swap,
            Layer::Top => &self.top_swap,
        }
    }

    pub fn begin(&self, layer: Layer) -> Result<()> {
        unsafe {
            let surface: IDXGISurface = self.chain(layer).GetBuffer(0)?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: 96.0,
                dpiY: 96.0,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                colorContext: ManuallyDrop::new(None),
            };
            let bitmap = self.dc.CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
            self.dc.SetTarget(&bitmap);
            self.dc.BeginDraw();
            self.dc.Clear(Some(&rgba(0, 0, 0, 0.0)));
        }
        Ok(())
    }

    pub fn end(&self, layer: Layer) -> Result<()> {
        unsafe {
            self.dc.EndDraw(None, None)?;
            self.dc.SetTarget(None);
            self.chain(layer).Present(1, DXGI_PRESENT(0)).ok()?;
        }
        Ok(())
    }

    pub fn commit(&self) -> Result<()> {
        unsafe { self.dcomp.Commit() }
    }

    pub fn fill_rr(&self, r: &Rect, radius: f32, color: D2D1_COLOR_F) {
        unsafe {
            self.brush.SetColor(&color);
            let rr = D2D1_ROUNDED_RECT { rect: d2r(r), radiusX: radius, radiusY: radius };
            self.dc.FillRoundedRectangle(&rr, &self.brush);
        }
    }

    pub fn stroke_rr(&self, r: &Rect, radius: f32, color: D2D1_COLOR_F, width: f32) {
        unsafe {
            self.brush.SetColor(&color);
            let rr = D2D1_ROUNDED_RECT { rect: d2r(r), radiusX: radius, radiusY: radius };
            self.dc.DrawRoundedRectangle(&rr, &self.brush, width, None);
        }
    }

    pub fn fill_rect(&self, r: &Rect, color: D2D1_COLOR_F) {
        unsafe {
            self.brush.SetColor(&color);
            self.dc.FillRectangle(&d2r(r), &self.brush);
        }
    }

    pub fn fill_ellipse(&self, cx: f32, cy: f32, rx: f32, ry: f32, color: D2D1_COLOR_F) {
        unsafe {
            self.brush.SetColor(&color);
            let e = D2D1_ELLIPSE { point: Vector2 { X: cx, Y: cy }, radiusX: rx, radiusY: ry };
            self.dc.FillEllipse(&e, &self.brush);
        }
    }

    pub fn stroke_ellipse(&self, cx: f32, cy: f32, r: f32, color: D2D1_COLOR_F, width: f32) {
        unsafe {
            self.brush.SetColor(&color);
            let e = D2D1_ELLIPSE { point: Vector2 { X: cx, Y: cy }, radiusX: r, radiusY: r };
            self.dc.DrawEllipse(&e, &self.brush, width, None);
        }
    }

    pub fn line(&self, x1: f32, y1: f32, x2: f32, y2: f32, color: D2D1_COLOR_F, width: f32) {
        unsafe {
            self.brush.SetColor(&color);
            self.dc.DrawLine(
                Vector2 { X: x1, Y: y1 },
                Vector2 { X: x2, Y: y2 },
                &self.brush,
                width,
                None,
            );
        }
    }

    /// Closed polygon, filled and optionally outlined.
    pub fn polygon(&self, pts: &[(f32, f32)], fill: D2D1_COLOR_F, outline: Option<(D2D1_COLOR_F, f32)>) -> Result<()> {
        unsafe {
            let geo = self.d2d.CreatePathGeometry()?;
            let sink = geo.Open()?;
            sink.BeginFigure(Vector2 { X: pts[0].0, Y: pts[0].1 }, D2D1_FIGURE_BEGIN_FILLED);
            for p in &pts[1..] {
                sink.AddLine(Vector2 { X: p.0, Y: p.1 });
            }
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()?;
            self.brush.SetColor(&fill);
            self.dc.FillGeometry(&geo, &self.brush, None);
            if let Some((c, w)) = outline {
                self.brush.SetColor(&c);
                self.dc.DrawGeometry(&geo, &self.brush, w, None);
            }
        }
        Ok(())
    }

    pub fn text_format(&self, family: &str, size: f32, weight: DWRITE_FONT_WEIGHT) -> Result<IDWriteTextFormat> {
        let family = wide(&format!("{family}\0"));
        unsafe {
            self.dwrite.CreateTextFormat(
                PCWSTR(family.as_ptr()),
                None,
                weight,
                DWRITE_FONT_STYLE_NORMAL,
                DWRITE_FONT_STRETCH_NORMAL,
                size,
                windows::core::w!("en-us"),
            )
        }
    }

    pub fn layout(&self, text: &str, fmt: &IDWriteTextFormat, max_w: f32) -> Result<IDWriteTextLayout> {
        let w = wide(text);
        unsafe { self.dwrite.CreateTextLayout(&w, fmt, max_w.max(1.0), 100_000.0) }
    }

    pub fn draw_layout(&self, layout: &IDWriteTextLayout, x: f32, y: f32, color: D2D1_COLOR_F) {
        unsafe {
            self.brush.SetColor(&color);
            self.dc.DrawTextLayout(
                Vector2 { X: x, Y: y },
                layout,
                &self.brush,
                D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
            );
        }
    }

    pub fn push_clip(&self, r: &Rect) {
        unsafe { self.dc.PushAxisAlignedClip(&d2r(r), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE) }
    }

    pub fn pop_clip(&self) {
        unsafe { self.dc.PopAxisAlignedClip() }
    }

    pub fn draw_bitmap(&self, bmp: &ID2D1Bitmap1, dest: &Rect, opacity: f32) {
        unsafe {
            self.dc.DrawBitmap(
                bmp,
                Some(&d2r(dest)),
                opacity,
                D2D1_INTERPOLATION_MODE_HIGH_QUALITY_CUBIC,
                None,
                None,
            );
        }
    }

    /// Decodes PNG/JPEG/GIF/BMP bytes into a premultiplied bitmap on this device.
    pub fn decode_image(&self, bytes: &[u8]) -> Result<(ID2D1Bitmap1, u32, u32)> {
        unsafe {
            let stream = self.wic.CreateStream()?;
            stream.InitializeFromMemory(bytes)?;
            let decoder = self.wic.CreateDecoderFromStream(&stream, std::ptr::null(), WICDecodeMetadataCacheOnLoad)?;
            let frame = decoder.GetFrame(0)?;
            let conv = self.wic.CreateFormatConverter()?;
            conv.Initialize(
                &frame,
                &GUID_WICPixelFormat32bppPBGRA,
                WICBitmapDitherTypeNone,
                None,
                0.0,
                WICBitmapPaletteTypeMedianCut,
            )?;
            let (mut w, mut h) = (0u32, 0u32);
            conv.GetSize(&mut w, &mut h)?;
            let bmp = self.dc.CreateBitmapFromWicBitmap(&conv, None)?;
            Ok((bmp, w, h))
        }
    }
}

fn swap_desc(width: u32, height: u32) -> DXGI_SWAP_CHAIN_DESC1 {
    DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        ..Default::default()
    }
}
