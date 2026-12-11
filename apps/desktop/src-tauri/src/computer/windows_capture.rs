use std::{ffi::OsStr, path::Path, time::Duration};

use image::{ExtendedColorType, ImageEncoder, RgbImage, codecs::png::PngEncoder};
use windows::Win32::{
    Foundation::{HWND, RECT},
    Graphics::{
        Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        Gdi::{
            BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection,
            DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, HBITMAP, HDC, HGDIOBJ, SelectObject,
        },
    },
    Storage::Xps::{PRINT_WINDOW_FLAGS, PrintWindow},
    UI::{
        HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext},
        WindowsAndMessaging::{
            GWL_EXSTYLE, GetWindowDisplayAffinity, GetWindowLongW, GetWindowRect, IsIconic,
            WDA_NONE, WS_EX_LAYERED,
        },
    },
};

use super::{target_thread, target_window, worker};

const WORKER: &str = "--aiclaw-windows-capture-worker";
const MAX_OUTPUT: u64 = 15 * 1024 * 1024;
const MAX_PIXELS: u32 = 16 * 1024 * 1024;
const PW_RENDERFULLCONTENT: PRINT_WINDOW_FLAGS = PRINT_WINDOW_FLAGS(2);

pub(super) async fn run(
    program: &Path,
    pid: u32,
    id: u32,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let output = worker::exchange(
        program,
        &[
            WORKER.to_owned(),
            std::process::id().to_string(),
            pid.to_string(),
            id.to_string(),
            limit.to_string(),
        ],
        None,
        MAX_OUTPUT,
        Duration::from_secs(8),
    )
    .await?;
    if !output.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("Windows 截图进程返回了无效的图像".into());
    }
    Ok(output)
}

pub(crate) fn capture_worker_command() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(WORKER)) {
        return None;
    }
    let values = args
        .by_ref()
        .take(4)
        .map(|arg| arg.to_str()?.parse::<u32>().ok())
        .collect::<Option<Vec<_>>>();
    let result = match values.as_deref() {
        Some([parent, pid, id, limit]) if args.next().is_none() => {
            render(*parent, *pid, *id, *limit)
        }
        _ => Err("Windows 截图参数无效"),
    };
    Some(worker::reply(result))
}

#[derive(PartialEq, Eq)]
struct Identity {
    thread: u32,
    bounds: [i32; 4],
}

fn window_identity(window: HWND, pid: u32) -> Option<Identity> {
    let thread = target_thread(window, pid)?;
    if unsafe { IsIconic(window) }.as_bool() {
        return None;
    }
    let mut cloaked = 0_u32;
    unsafe {
        DwmGetWindowAttribute(
            window,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast(),
            size_of::<u32>() as u32,
        )
    }
    .ok()?;
    if cloaked != 0 {
        return None;
    }
    let mut affinity = 0;
    match unsafe { GetWindowDisplayAffinity(window, &mut affinity) } {
        Ok(()) if affinity != WDA_NONE.0 => return None,
        Err(_) if unsafe { GetWindowLongW(window, GWL_EXSTYLE) } as u32 & WS_EX_LAYERED.0 != 0 => {
            return None;
        }
        _ => {}
    }
    let mut rect = RECT::default();
    unsafe { GetWindowRect(window, &mut rect) }.ok()?;
    Some(Identity {
        thread,
        bounds: [rect.left, rect.top, rect.right, rect.bottom],
    })
}

fn render(parent: u32, pid: u32, id: u32, limit: u32) -> Result<Vec<u8>, &'static str> {
    if !(1..=2048).contains(&limit) {
        return Err("Windows 截图尺寸参数无效");
    }
    let (window, thread) = target_window(parent, pid, id)?;
    unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let unavailable = "Windows 窗口已变化、不可见或禁止截图，请重新列出窗口";
    let target = window_identity(window, pid)
        .filter(|identity| identity.thread == thread)
        .ok_or(unavailable)?;
    let [left, top, right, bottom] = target.bounds;
    let width = right.saturating_sub(left);
    let height = bottom.saturating_sub(top);
    if width <= 0 || height <= 0 || (width as u32).saturating_mul(height as u32) > MAX_PIXELS {
        return Err("Windows 窗口截图尺寸超出上限");
    }
    let bitmap = Bitmap::new(width, height)?;
    if window_identity(window, pid).as_ref() != Some(&target) {
        return Err(unavailable);
    }
    // Render the selected HWND only. A blocked Win32 call is confined to the worker.
    if !unsafe { PrintWindow(window, bitmap.dc, PW_RENDERFULLCONTENT) }.as_bool() {
        return Err("Windows 应用未提供窗口截图");
    }
    if !unsafe { GdiFlush() }.as_bool() {
        return Err("Windows 未能完成窗口截图");
    }
    if window_identity(window, pid).as_ref() != Some(&target) {
        return Err(unavailable);
    }
    let mut pixels = Vec::with_capacity(width as usize * height as usize * 3);
    for pixel in bitmap.pixels().chunks_exact(4) {
        pixels.extend_from_slice(&[pixel[2], pixel[1], pixel[0]]);
    }
    if pixels.iter().all(|channel| *channel == 0) {
        return Err("Windows 应用返回了空白截图");
    }
    let mut image = RgbImage::from_raw(width as u32, height as u32, pixels)
        .ok_or("无法解析 Windows 窗口截图")?;
    let longest = image.width().max(image.height());
    if longest > limit {
        image = image::imageops::thumbnail(
            &image,
            (image.width() * limit / longest).max(1),
            (image.height() * limit / longest).max(1),
        );
    }
    let mut png = Vec::new();
    PngEncoder::new(&mut png)
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|_| "无法编码 Windows 窗口截图")?;
    Ok(png)
}

struct Bitmap {
    dc: HDC,
    object: HBITMAP,
    previous: Option<HGDIOBJ>,
    bits: *mut u8,
    length: usize,
}

impl Bitmap {
    fn new(width: i32, height: i32) -> Result<Self, &'static str> {
        let mut bitmap = Self {
            dc: unsafe { CreateCompatibleDC(None) },
            object: HBITMAP::default(),
            previous: None,
            bits: std::ptr::null_mut(),
            length: width as usize * height as usize * 4,
        };
        if bitmap.dc.is_invalid() {
            return Err("无法创建 Windows 截图缓冲区");
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        bitmap.object =
            unsafe { CreateDIBSection(Some(bitmap.dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) }
                .map_err(|_| "无法分配 Windows 截图缓冲区")?;
        bitmap.bits = bits.cast();
        if bitmap.bits.is_null() {
            return Err("Windows 截图缓冲区无效");
        }
        // DIB sections are writable for exactly the specified 32-bit pixel rectangle.
        unsafe { bitmap.bits.write_bytes(0, bitmap.length) };
        let previous = unsafe { SelectObject(bitmap.dc, HGDIOBJ(bitmap.object.0)) };
        if previous.is_invalid() {
            return Err("无法初始化 Windows 截图缓冲区");
        }
        bitmap.previous = Some(previous);
        Ok(bitmap)
    }

    fn pixels(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.bits, self.length) }
    }
}

impl Drop for Bitmap {
    fn drop(&mut self) {
        unsafe {
            if let Some(previous) = self.previous {
                SelectObject(self.dc, previous);
            }
            if !self.object.is_invalid() {
                let _ = DeleteObject(HGDIOBJ(self.object.0));
            }
            if !self.dc.is_invalid() {
                let _ = DeleteDC(self.dc);
            }
        }
    }
}
