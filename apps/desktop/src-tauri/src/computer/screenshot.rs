use std::{
    ptr::{self, NonNull},
    sync::{Arc, Mutex},
    time::Duration,
};

use block2::RcBlock;
use objc2::{AnyThread, rc::autoreleasepool, runtime::AnyClass, sel};
use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize};
use objc2_core_graphics::{
    CGBitmapContextCreate, CGBitmapContextCreateImage, CGColorSpace, CGContext, CGImage,
    CGImageAlphaInfo, CGPreflightScreenCaptureAccess, CGRectNull, CGWindowImageOption,
    CGWindowListOption,
};
use objc2_foundation::{NSDictionary, NSError, NSObjectProtocol};
use objc2_screen_capture_kit::{
    SCContentFilter, SCScreenshotManager, SCShareableContent, SCStreamConfiguration, SCWindow,
};
use tokio::{sync::oneshot, time};

use super::accessibility::{Window, quartz_window};

type CaptureResult = Result<Vec<u8>, String>;
type Pending = Arc<Mutex<Option<oneshot::Sender<CaptureResult>>>>;

pub(super) fn available() -> bool {
    screen_capture_kit() || quartz_capture().is_some()
}

fn screen_capture_kit() -> bool {
    AnyClass::get(c"SCScreenshotManager").is_some_and(|class| {
        class
            .class_method(sel!(captureImageWithFilter:configuration:completionHandler:))
            .is_some()
    })
}

pub(super) async fn capture(pid: u32, id: u32, max: usize) -> CaptureResult {
    let target = quartz_window(pid, id)?;
    if !CGPreflightScreenCaptureAccess() {
        return Err("未授予 AIClaw 屏幕录制权限，请在系统设置中授权后重试".into());
    }
    if target.sharing == Some(0) {
        return Err("macOS 禁止共享此窗口".into());
    }
    if screen_capture_kit() {
        let (sender, receiver) = oneshot::channel();
        start(
            pid,
            id,
            max,
            target.clone(),
            Arc::new(Mutex::new(Some(sender))),
        );
        // Some window servers do not deliver a frame via ScreenCaptureKit. Only
        // retry a timeout, using the same exact window and the same native grant.
        if let Ok(result) = time::timeout(Duration::from_secs(4), receiver).await {
            return result.map_err(|_| "系统没有返回目标窗口截图".to_owned())?;
        }
    }
    let capture = quartz_capture().ok_or("系统无法截取目标窗口或截图已超时")?;
    time::timeout(
        Duration::from_secs(4),
        tokio::task::spawn_blocking(move || {
            autoreleasepool(|_| capture_quartz(capture, pid, id, max, &target))
        }),
    )
    .await
    .map_err(|_| "窗口截图超时".to_owned())?
    .map_err(|_| "系统未能完成目标窗口截图".to_owned())?
}

type QuartzCapture =
    unsafe extern "C" fn(CGRect, CGWindowListOption, u32, CGWindowImageOption) -> *mut CGImage;

fn quartz_capture() -> Option<QuartzCapture> {
    // The old scalar API remains available on macOS 13 and on some newer releases.
    // Resolve it at runtime because recent SDKs hide the declaration.
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, c"CGWindowListCreateImage".as_ptr()) };
    NonNull::new(symbol).map(|symbol| unsafe { std::mem::transmute(symbol.as_ptr()) })
}

fn capture_quartz(
    capture: QuartzCapture,
    pid: u32,
    id: u32,
    max: usize,
    target: &Window,
) -> CaptureResult {
    if !CGPreflightScreenCaptureAccess()
        || quartz_window(pid, id)? != *target
        || target.sharing == Some(0)
    {
        return Err("窗口或屏幕录制权限已变化，请重新截图".into());
    }
    // Null bounds derive the image rectangle from the selected window. The
    // including-window option specifies that window alone.
    let image = unsafe {
        capture(
            CGRectNull,
            CGWindowListOption::OptionIncludingWindow,
            id,
            CGWindowImageOption::BoundsIgnoreFraming | CGWindowImageOption::NominalResolution,
        )
    };
    let image = NonNull::new(image)
        .map(|image| unsafe { CFRetained::from_raw(image) })
        .ok_or("macOS 无法截取指定窗口")?;
    if !CGPreflightScreenCaptureAccess() || quartz_window(pid, id)? != *target {
        return Err("窗口或屏幕录制权限已变化，请重新截图".into());
    }
    let width = CGImage::width(Some(&image));
    let height = CGImage::height(Some(&image));
    let (scaled_width, scaled_height) =
        output_size(width as f64, height as f64, max).ok_or("系统返回了异常的窗口截图尺寸")?;
    if (scaled_width, scaled_height) == (width, height) {
        return encode(&image);
    }
    let colors = CGColorSpace::new_device_rgb().ok_or("无法准备截图颜色空间")?;
    let surface = unsafe {
        CGBitmapContextCreate(
            ptr::null_mut(),
            scaled_width,
            scaled_height,
            8,
            0,
            Some(&colors),
            CGImageAlphaInfo::PremultipliedLast.0,
        )
    }
    .ok_or("无法调整截图尺寸")?;
    let bounds = CGRect::new(
        CGPoint::new(0.0, 0.0),
        CGSize::new(scaled_width as f64, scaled_height as f64),
    );
    CGContext::draw_image(Some(&surface), bounds, Some(&image));
    let resized = CGBitmapContextCreateImage(Some(&surface)).ok_or("无法读取调整后的截图")?;
    encode(&resized)
}

fn start(pid: u32, id: u32, max: usize, target: Window, pending: Pending) {
    let handler = RcBlock::new(
        move |content: *mut SCShareableContent, error: *mut NSError| {
            autoreleasepool(|_| {
                if !waiting(&pending) {
                    return;
                }
                let result = (|| {
                    if !error.is_null() {
                        return Err("macOS 未返回可截图的窗口列表".into());
                    }
                    // ScreenCaptureKit owns the contents during the completion callback.
                    let content =
                        unsafe { content.as_ref() }.ok_or("macOS 没有返回可截图的窗口")?;
                    let windows = unsafe { content.windows() };
                    let mut matches = windows.iter().filter(|window| unsafe {
                        window.windowID() == id
                            && window.windowLayer() == 0
                            && window
                                .owningApplication()
                                .is_some_and(|app| app.processID() == pid as i32)
                    });
                    let window = matches.next().ok_or("目标窗口不可截图，请重新列出窗口")?;
                    if matches.next().is_some() || quartz_window(pid, id)? != target {
                        return Err("目标窗口已变化，请重新截图".into());
                    }
                    let frame = unsafe { window.frame() };
                    let size = output_size(frame.size.width, frame.size.height, max)
                        .ok_or("窗口尺寸无效，无法截图")?;
                    if !CGPreflightScreenCaptureAccess() {
                        return Err("屏幕录制权限已变更".into());
                    }
                    if waiting(&pending) {
                        start_image(&window, size, pid, id, target.clone(), Arc::clone(&pending));
                    }
                    Ok(())
                })();
                if let Err(error) = result {
                    finish(&pending, Err(error));
                }
            });
        },
    );
    // The system copies the block before returning and invokes it on its completion queue.
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, false, &handler,
        );
    }
}

fn start_image(
    window: &SCWindow,
    (width, height): (usize, usize),
    pid: u32,
    id: u32,
    target: Window,
    pending: Pending,
) {
    // The independent filter includes one exact SCWindow. No display-wide capture is used.
    let (filter, configuration) = unsafe {
        let filter =
            SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), window);
        let configuration = SCStreamConfiguration::new();
        configuration.setWidth(width);
        configuration.setHeight(height);
        configuration.setShowsCursor(false);
        configuration.setIgnoreShadowsSingleWindow(true);
        if configuration.respondsToSelector(sel!(setIncludeChildWindows:)) {
            configuration.setIncludeChildWindows(false);
        }
        (filter, configuration)
    };
    let callback = RcBlock::new(move |image: *mut CGImage, error: *mut NSError| {
        autoreleasepool(|_| {
            if !waiting(&pending) {
                return;
            }
            let result = (|| {
                if !error.is_null() {
                    return Err("macOS 无法截取指定窗口".into());
                }
                if !CGPreflightScreenCaptureAccess() || quartz_window(pid, id)? != target {
                    return Err("窗口或屏幕录制权限已变化，请重新截图".into());
                }
                // ScreenCaptureKit keeps the CGImage valid for this callback.
                let image = unsafe { image.as_ref() }.ok_or("macOS 没有返回窗口图像")?;
                let actual_width = CGImage::width(Some(image));
                let actual_height = CGImage::height(Some(image));
                if (actual_width, actual_height) != (width, height) {
                    return Err("系统返回了异常的窗口截图尺寸".into());
                }
                encode(image)
            })();
            finish(&pending, result);
        });
    });
    unsafe {
        SCScreenshotManager::captureImageWithFilter_configuration_completionHandler(
            &filter,
            &configuration,
            Some(&callback),
        );
    }
}

fn encode(image: &CGImage) -> CaptureResult {
    let bitmap = NSBitmapImageRep::initWithCGImage(NSBitmapImageRep::alloc(), image);
    // PNG encoding accepts an empty properties dictionary.
    let bytes = unsafe {
        bitmap.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }
    .ok_or("窗口截图无法编码")?;
    if bytes.length() == 0 || bytes.length() > 16 * 1024 * 1024 {
        return Err("窗口截图大小超出限制".into());
    }
    Ok(bytes.to_vec())
}

fn waiting(pending: &Pending) -> bool {
    pending
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|sender| !sender.is_closed())
}

fn finish(pending: &Pending, result: CaptureResult) {
    if let Some(sender) = pending.lock().unwrap().take() {
        let _ = sender.send(result);
    }
}

fn output_size(width: f64, height: f64, max: usize) -> Option<(usize, usize)> {
    if !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
        || !(1..=2048).contains(&max)
    {
        return None;
    }
    let factor = (max as f64 / width.max(height)).min(1.0);
    let pixels = |dimension: f64| (dimension * factor).round().max(1.0) as usize;
    Some((pixels(width), pixels(height)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires a controlled macOS window"]
    async fn captures_window_fixture_or_reports_system_permission() {
        let pid: u32 = std::env::var("AICLAW_COMPUTER_FIXTURE_PID")
            .unwrap()
            .parse()
            .unwrap();
        let id: u32 = std::env::var("AICLAW_COMPUTER_FIXTURE_WINDOW")
            .unwrap()
            .parse()
            .unwrap();
        assert!(
            capture(pid + 1, id, 320)
                .await
                .unwrap_err()
                .contains("重新列出")
        );
        if std::env::var_os("AICLAW_COMPUTER_EXPECT_SCREENSHOT").is_none()
            && !CGPreflightScreenCaptureAccess()
        {
            let error = capture(pid, id, 320).await.unwrap_err();
            assert!(error.contains("未授予"));
            println!("Confirmed system screen recording permission refusal.");
            return;
        }
        let bytes = capture(pid, id, 320).await.unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));
        let width = u32::from_be_bytes(bytes[16..20].try_into().unwrap());
        let height = u32::from_be_bytes(bytes[20..24].try_into().unwrap());
        assert_eq!(width.max(height), 320);
        assert!(bytes.len() > 400);
        println!("Captured only the controlled window as a bounded PNG.");
    }

    #[test]
    fn caps_window_capture_while_preserving_aspect_ratio() {
        assert_eq!(output_size(1024.0, 768.0, 1280), Some((1024, 768)));
        assert_eq!(output_size(2000.0, 4000.0, 1200), Some((600, 1200)));
        assert_eq!(output_size(500.0, 2000.0, 1), Some((1, 1)));
        assert_eq!(output_size(f64::NAN, 100.0, 1280), None);
        assert_eq!(output_size(100.0, 0.0, 1280), None);
    }
}
