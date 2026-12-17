//! Full virtual-screen capture with GDI, downscaled and PNG-encoded with WIC.

use windows::{
    Win32::{
        Graphics::{Gdi::*, Imaging::*},
        System::Com::{IStream, STREAM_SEEK_END, STREAM_SEEK_SET, StructuredStorage::CreateStreamOnHGlobal},
        UI::WindowsAndMessaging::*,
    },
    core::Result,
};

pub struct Shot {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub screen_width: u32,
    pub screen_height: u32,
    pub origin: (i32, i32),
}

pub fn virtual_screen() -> (i32, i32, i32, i32) {
    unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    }
}

pub fn capture(wic: &IWICImagingFactory, max_width: u32) -> Result<Shot> {
    let (x, y, w, h) = virtual_screen();
    let pixels = grab(x, y, w, h)?;
    unsafe {
        let src = wic.CreateBitmapFromMemory(
            w as u32,
            h as u32,
            &GUID_WICPixelFormat32bppBGR,
            (w * 4) as u32,
            &pixels,
        )?;
        let (ow, oh) = if (w as u32) > max_width {
            (max_width, ((h as f64) * max_width as f64 / w as f64).round() as u32)
        } else {
            (w as u32, h as u32)
        };
        let scaler = wic.CreateBitmapScaler()?;
        scaler.Initialize(&src, ow, oh, WICBitmapInterpolationModeFant)?;

        let istream: IStream = CreateStreamOnHGlobal(Default::default(), true)?;
        let encoder = wic.CreateEncoder(&GUID_ContainerFormatPng, std::ptr::null())?;
        encoder.Initialize(&istream, WICBitmapEncoderNoCache)?;
        let mut frame = None;
        let mut bag = None;
        encoder.CreateNewFrame(&mut frame, &mut bag)?;
        let frame = frame.expect("png frame");
        frame.Initialize(bag.as_ref())?;
        frame.SetSize(ow, oh)?;
        let mut fmt = GUID_WICPixelFormat24bppBGR;
        frame.SetPixelFormat(&mut fmt)?;
        frame.WriteSource(&scaler, std::ptr::null())?;
        frame.Commit()?;
        encoder.Commit()?;

        let mut size = 0u64;
        istream.Seek(0, STREAM_SEEK_END, Some(&mut size))?;
        istream.Seek(0, STREAM_SEEK_SET, None)?;
        let mut png = vec![0u8; size as usize];
        let mut read = 0u32;
        istream.Read(png.as_mut_ptr().cast(), size as u32, Some(&mut read)).ok()?;
        png.truncate(read as usize);

        Ok(Shot { png, width: ow, height: oh, screen_width: w as u32, screen_height: h as u32, origin: (x, y) })
    }
}

fn grab(x: i32, y: i32, w: i32, h: i32) -> Result<Vec<u8>> {
    unsafe {
        let screen = GetDC(None);
        let mem = CreateCompatibleDC(Some(screen));
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp.into());
        let blit = BitBlt(mem, 0, 0, w, h, Some(screen), x, y, SRCCOPY | CAPTUREBLT);

        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; (w * h * 4) as usize];
        if blit.is_ok() {
            GetDIBits(mem, bmp, 0, h as u32, Some(buf.as_mut_ptr().cast()), &mut info, DIB_RGB_COLORS);
        }
        SelectObject(mem, old);
        let _ = DeleteObject(bmp.into());
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        blit?;
        Ok(buf)
    }
}
