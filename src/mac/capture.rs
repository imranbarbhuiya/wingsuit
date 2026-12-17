//! Main-display capture with ScreenCaptureKit, optionally leaving the board's own window out.

use std::{sync::mpsc, time::Duration};

use block2::RcBlock;
use objc2::{AnyThread, rc::Retained};
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep};
use objc2_core_graphics::{CGImage, CGMainDisplayID, CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_foundation::{NSArray, NSDictionary, NSError};
use objc2_screen_capture_kit::{
    SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration, SCWindow,
};

use crate::shared::Shot;

const PERMISSION: &str = "Screen Recording permission is needed: allow wingsuit in System Settings > Privacy & \
Security > Screen & System Audio Recording, then restart wingsuit";

fn describe(err: *mut NSError, fallback: &str) -> String {
    unsafe { err.as_ref() }.map(|e| e.localizedDescription().to_string()).unwrap_or_else(|| fallback.to_string())
}

/// `board_window` is the board's window number, left out unless `include_board`.
pub fn capture(board_window: u32, include_board: bool, max_width: u32) -> Result<Shot, String> {
    if !CGPreflightScreenCaptureAccess() {
        CGRequestScreenCaptureAccess();
        return Err(PERMISSION.into());
    }
    let (tx, rx) = mpsc::channel::<Result<Shot, String>>();
    let on_content = RcBlock::new(move |content: *mut SCShareableContent, err: *mut NSError| {
        let tx = tx.clone();
        let Some(content) = (unsafe { content.as_ref() }) else {
            let _ = tx.send(Err(describe(err, "no shareable content")));
            return;
        };
        let main = CGMainDisplayID();
        let displays = unsafe { content.displays() };
        let Some(display) = displays.iter().find(|d| unsafe { d.displayID() } == main) else {
            let _ = tx.send(Err("main display not found".into()));
            return;
        };
        let excluded: Vec<Retained<SCWindow>> = if include_board {
            Vec::new()
        } else {
            unsafe { content.windows() }.iter().filter(|w| unsafe { w.windowID() } == board_window).collect()
        };
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(
                SCContentFilter::alloc(),
                &display,
                &NSArray::from_retained_slice(&excluded),
            )
        };
        let (pw, ph) = unsafe { (display.width() as f64, display.height() as f64) };
        let scale = unsafe { filter.pointPixelScale() } as f64;
        let full_w = (pw * scale).round();
        let out_w = full_w.min(max_width as f64).max(1.0);
        let out_h = (ph * out_w / pw).round().max(1.0);
        let config = unsafe { SCStreamConfiguration::new() };
        unsafe {
            config.setWidth(out_w as usize);
            config.setHeight(out_h as usize);
            config.setShowsCursor(false);
        }
        let (sw, sh) = (pw as u32, ph as u32);
        let on_image = RcBlock::new(move |image: *mut CGImage, err: *mut NSError| {
            let shot = match unsafe { image.as_ref() } {
                None => Err(describe(err, "capture failed")),
                Some(img) => encode(img).map(|(png, width, height)| Shot {
                    png,
                    width,
                    height,
                    screen_width: sw,
                    screen_height: sh,
                    origin: (0, 0),
                }),
            };
            let _ = tx.send(shot);
        });
        unsafe { SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(&filter, &config, Some(&on_image)) };
    });
    unsafe { SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(false, true, &on_content) };
    rx.recv_timeout(Duration::from_secs(10)).map_err(|_| "capture timed out".to_string())?
}

fn encode(img: &CGImage) -> Result<(Vec<u8>, u32, u32), String> {
    let rep = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), img);
    let data = unsafe { rep.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new()) }
        .ok_or("png encoding failed")?;
    Ok((data.to_vec(), rep.pixelsWide() as u32, rep.pixelsHigh() as u32))
}
