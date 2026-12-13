use std::collections::HashMap;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

use super::Protocol;

const MAX_IMAGE_BYTES: usize = 4 * 1024 * 1024;
const MAX_TOTAL_BYTES: usize = 8 * 1024 * 1024;
const MAX_IMAGES: usize = 4;
pub(crate) const MAX_TOOL_PREVIEW_BYTES: usize = 8 * 1024 * 1024;
pub(crate) const TOOL_PREVIEW_TEXT: &str = "Image output from the previous tool calls.";

#[derive(Clone)]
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

pub(crate) fn is_legacy_tool_preview(message: &Value) -> bool {
    message["Role"] == "user"
        && (message["Content"] == "（上一步截屏的画面）"
            || message["Shown"]["Hidden"] == true
                && message["Content"] == "(Screenshot from the previous step)")
}

pub(crate) fn replay_tool_previews<'a>(
    history: &'a [Value],
    model: &Value,
    direct_images: bool,
) -> HashMap<usize, Vec<Image<'a>>> {
    let mut previews = HashMap::<_, Vec<_>>::new();
    if !direct_images {
        return previews;
    }
    let mut position = history.len();
    let mut legacy_preview = false;
    let mut count = 0;
    let mut encoded_bytes = 0;
    // Prioritize recent images without changing the order of the tool results.
    for (index, message) in history.iter().enumerate().rev() {
        if message["contextPreviewsArchived"] == true
            && (message["Role"] == "tool" || is_legacy_tool_preview(message)) {
            continue;
        }
        let candidates = if message["Role"] == "tool" {
            if legacy_preview {
                continue;
            }
            message["outputContent"]
                .as_array()
                .into_iter()
                .flatten()
                .chain(
                    message["sampling"]["codeChildren"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .flat_map(|child| child["content"].as_array().into_iter().flatten()),
                )
                .filter_map(tool_image_data)
                .collect::<Vec<_>>()
        } else {
            position = index;
            legacy_preview = is_legacy_tool_preview(message);
            if !legacy_preview {
                continue;
            }
            let images = message["Images"]
                .as_array()
                .filter(|images| !images.is_empty())
                .or_else(|| message["Shown"]["Images"].as_array());
            images
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect()
        };
        for data in candidates.into_iter().rev() {
            if encoded_bytes + data.len() > MAX_TOOL_PREVIEW_BYTES {
                continue;
            }
            let Ok(mut images) = read_images(std::iter::once(data)) else {
                continue;
            };
            let image = images.pop().expect("one validated image");
            if model["apiProtocol"] == "gemini" && image.mime == "image/gif" {
                continue;
            }
            previews.entry(position).or_default().push(image);
            encoded_bytes += data.len();
            count += 1;
            if count == MAX_IMAGES {
                break;
            }
        }
        if count == MAX_IMAGES {
            break;
        }
    }
    for images in previews.values_mut() {
        images.reverse();
    }
    previews
}

fn tool_image_data(item: &Value) -> Option<&str> {
    if !matches!(item["type"].as_str(), Some("image" | "generatedImage")) {
        return None;
    }
    let (header, data) = item["url"].as_str()?.split_once(',')?;
    matches!(
        header,
        "data:image/png;base64"
            | "data:image/jpeg;base64"
            | "data:image/jpg;base64"
            | "data:image/gif;base64"
            | "data:image/webp;base64"
    )
    .then_some(data)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn historical_tool_previews_follow_results_and_respect_model_capabilities() {
        let png = STANDARD.encode(b"\x89PNG\r\n\x1a\nfixture");
        let gif = STANDARD.encode(b"GIF89afixture");
        let picture = json!({"type":"image","url":format!("data:image/png;base64,{png}")});
        let animation =
            json!({"type":"generatedImage","url":format!("data:image/gif;base64,{gif}")});
        let history = vec![
            json!({"Role":"assistant"}),
            json!({"Role":"tool","outputContent":[picture]}),
            json!({"Role":"user","Content":"(Screenshot from the previous step)","Images":[png],"Shown":{"Hidden":true}}),
            json!({"Role":"assistant"}),
            json!({"Role":"tool","outputContent":[animation,{"type":"image","url":"data:image/png;base64,invalid!"}]}),
            json!({"Role":"tool","outputContent":[picture,{"type":"audio","url":"data:audio/wav;base64,AA=="},{"type":"image","url":"https://example.invalid/image.png"}]}),
        ];
        let supported = json!({"capabilities":{"vision":"supported"}});
        let previews = replay_tool_previews(&history, &supported, true);
        assert_eq!(
            previews[&2]
                .iter()
                .map(|image| image.mime)
                .collect::<Vec<_>>(),
            ["image/png"]
        );
        assert_eq!(
            previews[&6]
                .iter()
                .map(|image| image.mime)
                .collect::<Vec<_>>(),
            ["image/gif", "image/png"]
        );
        let gemini = json!({"apiProtocol":"gemini","capabilities":{"vision":"supported"}});
        let previews = replay_tool_previews(&history, &gemini, true);
        assert_eq!(
            previews[&6]
                .iter()
                .map(|image| image.mime)
                .collect::<Vec<_>>(),
            ["image/png"]
        );
        assert!(
            replay_tool_previews(
                &history,
                &json!({"capabilities":{"vision":"unsupported"}}),
                false
            )
            .is_empty()
        );
    }
}
