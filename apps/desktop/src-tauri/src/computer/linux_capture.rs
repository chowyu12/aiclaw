use std::{ffi::OsString, path::Path, thread, time::Duration};

use image::{ExtendedColorType, ImageEncoder, RgbImage, codecs::png::PngEncoder};
use x11rb::{
    connection::Connection,
    protocol::{
        composite::{self, Redirect},
        xproto::{
            ConnectionExt, Format, ImageFormat, ImageOrder, MapState, VisualClass, Window,
            WindowClass,
        },
    },
    rust_connection::RustConnection,
};

use super::{Atoms, app_name, candidates, connect, current_uid, owner_pid, worker};

pub(super) const WORKER: &str = "--aiclaw-x11-capture-worker";
const MAX_PIXELS: u32 = 16 * 1024 * 1024;
const MAX_OUTPUT: u64 = 15 * 1024 * 1024;

pub(super) async fn run(
    program: &Path,
    pid: u32,
    id: u32,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let data = worker::exchange(
        program,
        &[
            WORKER.into(),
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
    if !data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Err("X11 截图进程返回了无效的图像".into());
    }
    Ok(data)
}

pub(super) fn worker_command(mut args: impl Iterator<Item = OsString>) -> i32 {
    let values = args
        .by_ref()
        .take(4)
        .map(|arg| arg.to_str()?.parse::<u32>().ok())
        .collect::<Option<Vec<_>>>();
    let result = match values.as_deref() {
        Some([parent, pid, window, limit]) if args.next().is_none() => {
            render(*parent, *pid, *window, *limit)
        }
        _ => Err("X11 截图参数无效"),
    };
    worker::reply(result)
}

#[derive(PartialEq, Eq)]
struct Identity {
    visual: u32,
    depth: u8,
    width: u16,
    height: u16,
    border: u16,
}

fn identity(
    connection: &RustConnection,
    root: Window,
    window: Window,
    pid: u32,
) -> Option<Identity> {
    if window == root || owner_pid(connection, window) != Some(pid) {
        return None;
    }
    let attrs = connection
        .get_window_attributes(window)
        .ok()?
        .reply()
        .ok()?;
    if attrs.class != WindowClass::INPUT_OUTPUT
        || attrs.override_redirect
        || attrs.map_state != MapState::VIEWABLE
    {
        return None;
    }
    let geometry = connection.get_geometry(window).ok()?.reply().ok()?;
    (geometry.root == root).then_some(Identity {
        visual: attrs.visual,
        depth: geometry.depth,
        width: geometry.width,
        height: geometry.height,
        border: geometry.border_width,
    })
}

fn render(parent: u32, pid: u32, window: Window, limit: u32) -> Result<Vec<u8>, &'static str> {
    if parent == 0
        || pid == 0
        || pid == parent
        || pid == std::process::id()
        || window == 0
        || !(1..=2048).contains(&limit)
    {
        return Err("X11 截图参数无效");
    }
    let (connection, root) = connect()?;
    let uid = current_uid()?;
    let app = app_name(pid, uid).ok_or("该 X11 进程不属于当前用户或不可读取")?;
    let unavailable = "目标窗口已变化或不可见，请重新列出 X11 窗口";
    let atoms = Atoms::load(&connection).ok_or("X11 窗口属性不可读取")?;
    if !candidates(&connection, root, &atoms)?.0.contains(&window) {
        return Err(unavailable);
    }
    let target = identity(&connection, root, window, pid).ok_or(unavailable)?;
    let backing_unavailable = "X11 未提供指定窗口的离屏图像";
    let version = composite::query_version(&connection, 0, 4)
        .map_err(|_| backing_unavailable)?
        .reply()
        .map_err(|_| backing_unavailable)?;
    if (version.major_version, version.minor_version) < (0, 2) {
        return Err(backing_unavailable);
    }
    let pixmap = connection.generate_id().map_err(|_| backing_unavailable)?;
    let name_pixmap = || {
        composite::name_window_pixmap(&connection, window, pixmap)
            .map_err(|_| backing_unavailable)?
            .check()
            .map_err(|_| backing_unavailable)
    };
    if name_pixmap().is_err() {
        composite::redirect_window(&connection, window, Redirect::AUTOMATIC)
            .map_err(|_| backing_unavailable)?
            .check()
            .map_err(|_| backing_unavailable)?;
        // Allow the application to repaint when the server first creates backing storage.
        thread::sleep(Duration::from_millis(60));
        name_pixmap()?;
    }
    if identity(&connection, root, window, pid).as_ref() != Some(&target) {
        return Err(unavailable);
    }
    let bounds = connection
        .get_geometry(pixmap)
        .map_err(|_| backing_unavailable)?
        .reply()
        .map_err(|_| backing_unavailable)?;
    let border = u32::from(target.border) * 2;
    let (width, height) = (u32::from(bounds.width), u32::from(bounds.height));
    let (inner_width, inner_height) = (u32::from(target.width), u32::from(target.height));
    if bounds.depth != target.depth
        || bounds.root != root
        || width == 0
        || height == 0
        || width.saturating_mul(height) > MAX_PIXELS
        || !((width, height) == (inner_width, inner_height)
            || (width, height) == (inner_width + border, inner_height + border))
    {
        return Err("X11 窗口截图尺寸无效或超出上限");
    }
    let setup = connection.setup();
    let format = setup
        .pixmap_formats
        .iter()
        .find(|format| format.depth == target.depth)
        .ok_or("X11 窗口像素格式不可读取")?;
    let visual = setup
        .roots
        .iter()
        .filter(|screen| screen.root == root)
        .flat_map(|screen| {
            screen
                .allowed_depths
                .iter()
                .filter(|entry| entry.depth == target.depth)
        })
        .flat_map(|entry| &entry.visuals)
        .find(|visual| visual.visual_id == target.visual && visual.class == VisualClass::TRUE_COLOR)
        .ok_or("X11 窗口色彩格式不受支持")?;
    let masks = [visual.red_mask, visual.green_mask, visual.blue_mask];
    let order = setup.image_byte_order;
    let layout = Layout::new(width, height, format, masks, order)?;
    // Read the named pixmap only, even when another application overlaps the window.
    let frame = connection
        .get_image(
            ImageFormat::Z_PIXMAP,
            pixmap,
            0,
            0,
            bounds.width,
            bounds.height,
            u32::MAX,
        )
        .map_err(|_| backing_unavailable)?
        .reply()
        .map_err(|_| backing_unavailable)?;
    if frame.depth != target.depth
        || identity(&connection, root, window, pid).as_ref() != Some(&target)
        || app_name(pid, uid).as_ref() != Some(&app)
    {
        return Err(unavailable);
    }
    // Disconnect before encoding to release the pixmap and any redirection we added.
    drop(connection);
    let mut image = layout.decode(width, height, &frame.data)?;
    let longest = width.max(height);
    if longest > limit {
        image = image::imageops::thumbnail(
            &image,
            (width * limit / longest).max(1),
            (height * limit / longest).max(1),
        );
    }
    let mut encoded = Vec::new();
    PngEncoder::new(&mut encoded)
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            ExtendedColorType::Rgb8,
        )
        .map_err(|_| "无法编码 X11 窗口截图")?;
    Ok(encoded)
}

struct Layout {
    stride: usize,
    bytes_per_pixel: usize,
    order: ImageOrder,
    masks: [u32; 3],
}

impl Layout {
    fn new(
        width: u32,
        height: u32,
        format: &Format,
        masks: [u32; 3],
        order: ImageOrder,
    ) -> Result<Self, &'static str> {
        let bits = u32::from(format.bits_per_pixel);
        let alignment = u32::from(format.scanline_pad);
        if !matches!(bits, 16 | 24 | 32)
            || !matches!(alignment, 8 | 16 | 32)
            || !matches!(order, ImageOrder::LSB_FIRST | ImageOrder::MSB_FIRST)
            || width == 0
            || height == 0
            || width.saturating_mul(height) > MAX_PIXELS
            || masks.contains(&0)
            || masks[0] & masks[1] != 0
            || masks[1] & masks[2] != 0
            || masks[0] & masks[2] != 0
            || masks.iter().any(|mask| mask.ilog2() >= bits)
        {
            return Err("X11 窗口像素格式不受支持");
        }
        Ok(Self {
            stride: ((width * bits).div_ceil(alignment) * (alignment / 8)) as usize,
            bytes_per_pixel: (bits / 8) as usize,
            order,
            masks,
        })
    }

    fn decode(&self, width: u32, height: u32, bytes: &[u8]) -> Result<RgbImage, &'static str> {
        let expected = self.stride * height as usize;
        if bytes.len() != expected.next_multiple_of(4) {
            return Err("X11 截图数据尺寸不正确");
        }
        let mut rgb = Vec::with_capacity(width as usize * height as usize * 3);
        let channels = self.masks.map(|mask| {
            (
                mask,
                mask.trailing_zeros(),
                u64::from(mask >> mask.trailing_zeros()),
            )
        });
        for row in bytes[..expected].chunks_exact(self.stride) {
            for pixel in
                row[..width as usize * self.bytes_per_pixel].chunks_exact(self.bytes_per_pixel)
            {
                let mut raw = [0; 4];
                let word = if self.order == ImageOrder::LSB_FIRST {
                    raw[..self.bytes_per_pixel].copy_from_slice(pixel);
                    u32::from_le_bytes(raw)
                } else {
                    raw[4 - self.bytes_per_pixel..].copy_from_slice(pixel);
                    u32::from_be_bytes(raw)
                };
                for (mask, shift, max) in channels {
                    let channel = u64::from((word & mask) >> shift);
                    rgb.push(((channel * 255 + max / 2) / max) as u8);
                }
            }
        }
        RgbImage::from_raw(width, height, rgb).ok_or("无法解析 X11 截图像素")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_byte_order_and_scanline_padding() {
        let rgb565 = Layout::new(
            1,
            2,
            &Format {
                depth: 16,
                bits_per_pixel: 16,
                scanline_pad: 32,
            },
            [0xf800, 0x07e0, 0x001f],
            ImageOrder::MSB_FIRST,
        )
        .unwrap();
        assert_eq!(
            rgb565
                .decode(1, 2, &[0xf8, 0, 99, 99, 0, 31, 99, 99])
                .unwrap()
                .into_raw(),
            [255, 0, 0, 0, 0, 255]
        );
        let rgb888 = Layout::new(
            1,
            1,
            &Format {
                depth: 24,
                bits_per_pixel: 32,
                scanline_pad: 32,
            },
            [0xff0000, 0xff00, 0xff],
            ImageOrder::LSB_FIRST,
        )
        .unwrap();
        assert_eq!(
            rgb888.decode(1, 1, &[7, 21, 45, 0]).unwrap().into_raw(),
            [45, 21, 7]
        );
        assert!(rgb888.decode(1, 1, &[7, 21, 45]).is_err());
    }
}
