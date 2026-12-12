use std::io::{Cursor, Read};

use base64::{Engine, engine::general_purpose::STANDARD};
use image::{ImageDecoder, ImageReader, Limits, codecs::jpeg::JpegEncoder};
use serde::Deserialize;
use serde_json::{Value, json};

use super::{Workspace, definition};

const MAX_FILE_BYTES: usize = 12 * 1024 * 1024;
const MAX_EDGE: u32 = 1568;
const MAX_INPUT_EDGE: u32 = 8192;
const MAX_PIXELS: u64 = 24_000_000;
const MAX_DECODE_BYTES: u64 = 96 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Input {
    path: String,
}

pub(crate) struct ViewedImage {
    pub(crate) path: String,
    pub(crate) base64: String,
    pub(crate) description: String,
}

pub(super) fn declaration() -> Value {
    definition(
        "view_image",
        "Inspect a PNG, JPEG, GIF or WebP picture in the current workspace. The tool sends a bounded image preview to a vision-capable model or uses the configured vision channel. Use the workspace path of the image.",
        json!({"path":{"type":"string"}}),
        &["path"],
    )
}

pub(super) fn path(arguments: &str) -> Result<String, String> {
    let Input { path } = serde_json::from_str(arguments).map_err(|_| "无效的看图参数")?;
    if path.trim().is_empty() || path.len() > 4096 || path.contains(['\0', '\r', '\n']) {
        return Err("图片路径无效".into());
    }
    Ok(path)
}

pub(super) fn read(workspace: &Workspace, path: &str) -> Result<ViewedImage, String> {
    let file = workspace.open_binary_file(path)?;
    if file.metadata().map_err(|_| "无法读取图片大小")?.len() > MAX_FILE_BYTES as u64 {
        return Err("图片文件超过 12 MiB".into());
    }
    let mut bytes = Vec::new();
    file.take((MAX_FILE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "无法读取图片文件")?;
    if bytes.len() > MAX_FILE_BYTES {
        return Err("图片文件超过 12 MiB".into());
    }
    let (jpeg, description) = preview(&bytes)?;
    Ok(ViewedImage {
        path: path.to_owned(),
        base64: STANDARD.encode(jpeg),
        description,
    })
}

pub(crate) fn preview(bytes: &[u8]) -> Result<(Vec<u8>, String), String> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|_| "无法识别图片格式")?;
    let format = match reader.format() {
        Some(image::ImageFormat::Png) => "PNG",
        Some(image::ImageFormat::Jpeg) => "JPEG",
        Some(image::ImageFormat::Gif) => "GIF",
        Some(image::ImageFormat::WebP) => "WebP",
        _ => return Err("图片格式需为 PNG、JPEG、GIF 或 WebP".into()),
    };
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_INPUT_EDGE);
    limits.max_image_height = Some(MAX_INPUT_EDGE);
    limits.max_alloc = Some(MAX_DECODE_BYTES);
    reader.limits(limits);
    let mut decoder = reader
        .into_decoder()
        .map_err(|error| format!("无法打开 {format} 图片：{error}"))?;
    let (width, height) = decoder.dimensions();
    if width > MAX_INPUT_EDGE
        || height > MAX_INPUT_EDGE
        || u64::from(width) * u64::from(height) > MAX_PIXELS
        || decoder.total_bytes() > MAX_DECODE_BYTES
    {
        return Err("图片像素尺寸超过看图工具上限".into());
    }
    let orientation = decoder
        .orientation()
        .unwrap_or(image::metadata::Orientation::NoTransforms);
    let mut source = image::DynamicImage::from_decoder(decoder)
        .map_err(|_| format!("无法解码 {format} 图片"))?;
    if source.color().has_alpha() {
        let mut rgba = source.into_rgba8();
        for pixel in rgba.pixels_mut() {
            let alpha = u16::from(pixel.0[3]);
            for channel in &mut pixel.0[..3] {
                *channel = ((u16::from(*channel) * alpha + 255 * (255 - alpha)) / 255) as u8;
            }
            pixel.0[3] = 255;
        }
        source = image::DynamicImage::ImageRgba8(rgba);
    }
    let mut resized = if width.max(height) > MAX_EDGE {
        source.thumbnail(MAX_EDGE, MAX_EDGE)
    } else {
        source
    };
    resized.apply_orientation(orientation);
    let (preview_width, preview_height) = (resized.width(), resized.height());
    let mut jpeg = Vec::new();
    JpegEncoder::new_with_quality(&mut jpeg, 82)
        .encode_image(&resized.into_rgb8())
        .map_err(|_| "无法生成图片预览")?;
    Ok((
        jpeg,
        format!("{format}，原图 {width}×{height}，预览 {preview_width}×{preview_height}"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageEncoder, codecs::png::PngEncoder};

    #[test]
    fn preview_preserves_small_dimensions_and_composites_transparency() {
        let pixels = [255, 0, 0, 0].repeat(5 * 3);
        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(&pixels, 5, 3, image::ExtendedColorType::Rgba8)
            .unwrap();
        let (jpeg, _) = preview(&png).unwrap();
        let image = image::load_from_memory(&jpeg).unwrap().into_rgb8();
        assert_eq!(image.dimensions(), (5, 3));
        assert!(
            image
                .pixels()
                .all(|pixel| pixel.0.iter().all(|channel| *channel >= 250))
        );

        let mut oversized = jpeg;
        let header = oversized
            .windows(2)
            .position(|chunk| chunk == [0xff, 0xc0])
            .unwrap();
        oversized[header + 5..header + 7].copy_from_slice(&8192_u16.to_be_bytes());
        oversized[header + 7..header + 9].copy_from_slice(&8192_u16.to_be_bytes());
        assert!(preview(&oversized).is_err());
    }
}
