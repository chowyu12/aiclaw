use base64::prelude::*;

use crate::agent_tools::view_image;

pub(super) const MAX_ITEMS: usize = 4;
const MAX_PREVIEW_BYTES: usize = 2 * 1024 * 1024;

pub(super) async fn image_preview(data: Vec<u8>) -> Result<String, String> {
    let (preview, _) = tokio::task::spawn_blocking(move || view_image::preview(&data))
        .await
        .map_err(|_| "图片处理失败")??;
    if preview.len() > MAX_PREVIEW_BYTES {
        return Err("图片预览超过大小限制".into());
    }
    Ok(BASE64_STANDARD.encode(preview))
}
