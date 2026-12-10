use std::io::Read;

use base64::{Engine, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

use crate::{agent_tools::Tools, audio::Audio, chat_model::image_mime};

const MAX_BYTES: usize = 8 * 1024 * 1024;
pub(super) const MAX_ARGUMENT_BYTES: usize = MAX_BYTES.div_ceil(3) * 4 + 16 * 1024;
pub(crate) const MAX_OBSERVATION_BYTES: usize = 16 * 1024 * 1024;
pub(super) const MAX_ITEMS: usize = 16;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Kind {
    Image,
    GeneratedImage,
    Audio,
}

impl Kind {
    pub(crate) fn artifact(self) -> Option<&'static str> {
        match self {
            Self::Image => None,
            Self::GeneratedImage => Some("image"),
            Self::Audio => Some("audio"),
        }
    }

    pub(crate) fn is_audio(self) -> bool {
        matches!(self, Self::Audio)
    }
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Argument {
    Url(String),
    Fields(Fields),
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Fields {
    image_url: Option<String>,
    audio_url: Option<String>,
    data: Option<String>,
    #[serde(rename = "mimeType")]
    mime: String,
    path: Option<String>,
    #[serde(rename = "file_id")]
    provider_file: Option<serde_json::Value>,
    output_hint: String,
}

pub(crate) struct Media {
    pub(crate) kind: Kind,
    pub(crate) hint: String,
    source: Source,
}

enum Source {
    Data(Data),
    File {
        path: String,
        extension: &'static str,
    },
}

pub(crate) struct Data {
    pub(crate) bytes: Vec<u8>,
    mime: &'static str,
    pub(crate) extension: &'static str,
}

impl Data {
    pub(crate) fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, STANDARD.encode(&self.bytes))
    }

    pub(crate) fn encoded_bytes(&self) -> usize {
        self.bytes.len().div_ceil(3) * 4 + self.mime.len() + "data:;base64,".len()
    }
}

impl Media {
    pub(super) fn parse(kind: Kind, raw: &str) -> Result<Self, String> {
        if raw.len() > MAX_ARGUMENT_BYTES {
            return Err("Code Mode 媒体超过 8 MiB".into());
        }
        let argument: Argument =
            serde_json::from_str(raw).map_err(|_| "需要媒体数据或本地音频路径")?;
        let (source, hint) = match argument {
            Argument::Url(url) => (Source::Data(decode_url(kind, &url)?), String::new()),
            Argument::Fields(fields) => {
                if fields.provider_file.is_some() {
                    return Err("请先通过对应供应商下载文件，再使用本地音频路径".into());
                }
                let source = if let Some(path) = fields.path {
                    if !kind.is_audio()
                        || path.trim().is_empty()
                        || path.len() > 4096
                        || path.contains(['\0', '\n', '\r'])
                    {
                        return Err("本地媒体需要有效的音频路径".into());
                    }
                    Source::File {
                        path,
                        extension: audio_extension(&fields.mime)?,
                    }
                } else if let Some(url) = if kind.is_audio() {
                    fields.audio_url
                } else {
                    fields.image_url
                } {
                    Source::Data(decode_url(kind, &url)?)
                } else if let Some(data) = fields.data {
                    Source::Data(decode(kind, &fields.mime, &data)?)
                } else {
                    return Err("缺少媒体数据".into());
                };
                let hint = super::limit_text(&fields.output_hint, 1024).to_owned();
                (source, hint)
            }
        };
        Ok(Self { kind, hint, source })
    }

    pub(super) fn pending_bytes(&self) -> usize {
        match &self.source {
            Source::Data(data) => data.encoded_bytes(),
            Source::File { path, .. } => path.len(),
        }
    }

    pub(crate) fn resolve(self, tools: &Tools) -> Result<(Kind, Data, String), String> {
        let data = match self.source {
            Source::Data(data) => data,
            Source::File { path, extension } => {
                let mut bytes = Vec::new();
                tools
                    .workspace()?
                    .open_binary_file(&path)?
                    .take((MAX_BYTES + 1) as u64)
                    .read_to_end(&mut bytes)
                    .map_err(|_| "无法读取工作区音频")?;
                audio_data(bytes, extension)?
            }
        };
        Ok((self.kind, data, self.hint))
    }
}

fn decode_url(kind: Kind, url: &str) -> Result<Data, String> {
    let (media, data) = url.split_once(',').ok_or("媒体需要使用 Base64 data URL")?;
    let mime = media
        .strip_prefix("data:")
        .and_then(|value| value.strip_suffix(";base64"))
        .ok_or("媒体需要使用 Base64 data URL")?;
    decode(kind, mime, data)
}

fn decode(kind: Kind, mime: &str, data: &str) -> Result<Data, String> {
    if data.len() > MAX_BYTES.div_ceil(3) * 4 {
        return Err("Code Mode 媒体超过 8 MiB".into());
    }
    let bytes = STANDARD.decode(data).map_err(|_| "媒体 Base64 编码无效")?;
    if bytes.len() > MAX_BYTES {
        return Err("Code Mode 媒体超过 8 MiB".into());
    }
    if kind.is_audio() {
        return audio_data(bytes, audio_extension(mime)?);
    }
    let detected = image_mime(&bytes)
        .filter(|value| *value == mime || (*value == "image/jpeg" && mime == "image/jpg"))
        .ok_or("图片内容与声明的格式不一致")?;
    let extension = match detected {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => return Err("不支持的图片格式".into()),
    };
    Ok(Data {
        bytes,
        mime: detected,
        extension,
    })
}

fn audio_extension(mime: &str) -> Result<&'static str, String> {
    match mime
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
        .as_str()
    {
        "audio/wav" | "audio/x-wav" | "audio/wave" => Ok("wav"),
        "audio/mpeg" | "audio/mp3" => Ok("mp3"),
        "audio/mp4" | "audio/m4a" | "audio/x-m4a" => Ok("m4a"),
        "audio/ogg" | "audio/opus" => Ok("ogg"),
        "audio/webm" => Ok("webm"),
        "audio/flac" | "audio/x-flac" => Ok("flac"),
        "audio/aac" => Ok("aac"),
        _ => Err("不支持的 Code Mode 音频格式".into()),
    }
}

fn audio_data(bytes: Vec<u8>, extension: &'static str) -> Result<Data, String> {
    if bytes.len() > MAX_BYTES {
        return Err("Code Mode 音频超过 8 MiB".into());
    }
    let audio = Audio::validated(bytes, extension)?;
    Ok(Data {
        bytes: audio.bytes,
        mime: audio.mime,
        extension: audio.extension,
    })
}
