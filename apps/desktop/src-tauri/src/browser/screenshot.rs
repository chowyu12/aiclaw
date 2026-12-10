use std::time::Duration;

use aiclaw_app_server::browser::web_address;
use tauri::webview::PlatformWebview;
use tokio::sync::oneshot;

use super::Page;

const MAX_BYTES: usize = 16 * 1024 * 1024;
type Sender = oneshot::Sender<Result<Vec<u8>, String>>;

pub(super) async fn capture(page: &Page) -> Result<Vec<u8>, String> {
    let size = page.window.inner_size().map_err(|_| "浏览器窗口不可用")?;
    if size.width == 0
        || size.height == 0
        || size.width.max(size.height) > 8192
        || u64::from(size.width) * u64::from(size.height) > 24_000_000
    {
        return Err("请将浏览器窗口调整到可截图的大小".into());
    }
    let load = *page.load.borrow();
    let url = page.window.url().map_err(|_| "无法读取当前页面地址")?;
    if !web_address(&url) || load.finished == 0 || load.finished < load.started {
        return Err("请等待网页加载完成再截图".into());
    }
    let (send, receive) = oneshot::channel();
    page.window
        .with_webview(move |view| start(view, send))
        .map_err(|_| "浏览器窗口不可用")?;
    let bytes = tokio::time::timeout(Duration::from_secs(8), receive)
        .await
        .map_err(|_| "浏览器截图超时")?
        .map_err(|_| "浏览器窗口已关闭")??;
    if page.load.borrow().started != load.started || page.window.url().ok().as_ref() != Some(&url) {
        return Err("截图时网页已跳转，请重新截图".into());
    }
    if bytes.is_empty() || bytes.len() > MAX_BYTES {
        return Err("浏览器返回的截图大小无效".into());
    }
    Ok(bytes)
}

#[cfg(target_os = "macos")]
fn start(view: PlatformWebview, send: Sender) {
    use block2::RcBlock;
    use objc2_app_kit::{NSBitmapImageFileType, NSBitmapImageRep, NSImage};
    use objc2_foundation::{NSDictionary, NSError};
    use objc2_web_kit::WKWebView;
    use std::cell::RefCell;

    let send = RefCell::new(Some(send));
    let handler = RcBlock::new(move |image: *mut NSImage, error: *mut NSError| {
        let output = (|| {
            if !error.is_null() {
                return Err("WebKit 无法获取网页截图".into());
            }
            // WKWebView keeps the returned image alive for the main-thread completion callback.
            let image = unsafe { image.as_ref() }.ok_or("WebKit 没有返回网页截图")?;
            let data = image.TIFFRepresentation().ok_or("无法读取网页截图")?;
            let bitmap = NSBitmapImageRep::imageRepWithData(&data).ok_or("无法转换网页截图")?;
            // Empty encoder properties have the expected dictionary type.
            let png = unsafe {
                bitmap.representationUsingType_properties(
                    NSBitmapImageFileType::PNG,
                    &NSDictionary::new(),
                )
            }
            .ok_or("无法编码网页截图")?;
            if png.length() > MAX_BYTES {
                return Err("网页截图超过 16 MiB".into());
            }
            Ok(png.to_vec())
        })();
        if let Some(send) = send.borrow_mut().take() {
            let _ = send.send(output);
        }
    });
    // Tauri hands us this window's WKWebView and calls with_webview on the UI thread.
    let webview = unsafe { &*view.inner().cast::<WKWebView>() };
    unsafe {
        webview.takeSnapshotWithConfiguration_completionHandler(None, &handler);
    }
}

#[cfg(target_os = "linux")]
fn start(view: PlatformWebview, send: Sender) {
    use webkit2gtk::{SnapshotOptions, SnapshotRegion, WebViewExt};

    view.inner().snapshot(
        SnapshotRegion::Visible,
        SnapshotOptions::empty(),
        None::<&webkit2gtk::gio::Cancellable>,
        move |surface| {
            let result = surface
                .map_err(|_| "WebKitGTK 无法获取网页截图".to_owned())
                .and_then(|surface| {
                    let mut png = Vec::new();
                    surface
                        .write_to_png(&mut png)
                        .map_err(|_| "无法编码网页截图".to_owned())?;
                    Ok(png)
                });
            let _ = send.send(result);
        },
    );
}

#[cfg(windows)]
fn start(view: PlatformWebview, send: Sender) {
    use std::{cell::RefCell, rc::Rc};
    use webview2_com::{
        CapturePreviewCompletedHandler,
        Microsoft::Web::WebView2::Win32::COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
    };
    use windows::Win32::{
        System::Com::{STREAM_SEEK_END, STREAM_SEEK_SET},
        UI::Shell::SHCreateMemStream,
    };

    let pending = Rc::new(RefCell::new(Some(send)));
    let callback = pending.clone();
    // Tauri calls with_webview on this WebView2 controller's COM apartment thread.
    let result = (|| unsafe {
        let webview = view
            .controller()
            .CoreWebView2()
            .map_err(|_| "WebView2 控制器不可用")?;
        let stream = SHCreateMemStream(None).ok_or("无法分配截图缓存")?;
        let output_stream = stream.clone();
        let handler = CapturePreviewCompletedHandler::create(Box::new(move |result| {
            let output = (|| {
                result.map_err(|_| "WebView2 无法获取网页截图")?;
                let mut length = 0;
                output_stream
                    .Seek(0, STREAM_SEEK_END, Some(&mut length))
                    .map_err(|_| "无法读取网页截图大小")?;
                if length == 0 || length > MAX_BYTES as u64 {
                    return Err("网页截图大小无效".into());
                }
                output_stream
                    .Seek(0, STREAM_SEEK_SET, None)
                    .map_err(|_| "无法定位网页截图")?;
                let mut bytes = vec![0; length as usize];
                let mut read = 0;
                output_stream
                    .Read(bytes.as_mut_ptr().cast(), length as u32, Some(&mut read))
                    .ok()
                    .map_err(|_| "无法读取网页截图")?;
                if read as u64 != length {
                    return Err("网页截图数据不完整".into());
                }
                Ok(bytes)
            })();
            if let Some(send) = callback.borrow_mut().take() {
                let _ = send.send(output);
            }
            Ok(())
        }));
        webview
            .CapturePreview(
                COREWEBVIEW2_CAPTURE_PREVIEW_IMAGE_FORMAT_PNG,
                &stream,
                &handler,
            )
            .map_err(|_| "无法启动 WebView2 网页截图")
    })();
    if let Err(error) = result
        && let Some(send) = pending.borrow_mut().take()
    {
        let _ = send.send(Err(error.into()));
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
fn start(_view: PlatformWebview, send: Sender) {
    let _ = send.send(Err("当前平台不支持浏览器截图".into()));
}
