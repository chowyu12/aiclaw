use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use super::Protocol;

const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGES: usize = 4;

pub(crate) struct Image<'a> {
    data: &'a str,
    mime: &'static str,
}

pub(crate) fn read_images<'a>(
    data: impl ExactSizeIterator<Item = &'a str>,
) -> Result<Vec<Image<'a>>, &'static str> {
    if data.len() > MAX_IMAGES {
        return Err("每条消息最多附加 4 张图片");
    }
    let mut total = 0;
    data.map(|data| {
        if data.len() > MAX_IMAGE_BYTES.div_ceil(3) * 4 {
            return Err("单张图片最大为 4 MiB");
        }
        let bytes = STANDARD.decode(data).map_err(|_| "图片 Base64 编码无效")?;
        if bytes.len() > MAX_IMAGE_BYTES {
            return Err("单张图片最大为 4 MiB");
        }
        total += bytes.len();
        if total > MAX_TOTAL_BYTES {
            return Err("每条消息的图片合计最大为 8 MiB");
        }
        let mime = image_mime(&bytes).ok_or("图片格式需为 PNG、JPEG、GIF 或 WebP")?;
        Ok(Image { data, mime })
    })
    .collect()
}

impl Image<'_> {
    pub(super) fn validate_for(&self, protocol: Protocol) -> Result<(), String> {
        if protocol == Protocol::Gemini && self.mime == "image/gif" {
            return Err("Gemini 图片输入需要 PNG、JPEG 或 WebP，当前会话含有 GIF 图片".into());
        }
        Ok(())
    }

    pub(super) fn wire(self, protocol: Protocol) -> Value {
        let Self { data, mime } = self;
        match protocol {
            Protocol::ChatCompletions => json!({"type":"image_url","image_url":{
                "url":format!("data:{mime};base64,{data}")
            }}),
            Protocol::Responses => {
                json!({"type":"input_image","image_url":format!("data:{mime};base64,{data}")})
            }
            Protocol::Anthropic => {
                json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}})
            }
            Protocol::Gemini => json!({"inlineData":{"mimeType":mime,"data":data}}),
        }
    }
}

pub(crate) fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    Some(match bytes {
        [0x89, b'P', b'N', b'G', 13, 10, 26, 10, ..] => "image/png",
        [0xff, 0xd8, 0xff, ..] => "image/jpeg",
        [b'G', b'I', b'F', b'8', b'7' | b'9', b'a', ..] => "image/gif",
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => "image/webp",
        _ => return None,
    })
}
