use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::{Client, RequestBuilder, multipart};
use serde_json::{Value, json};
use url::Url;
use uuid::Uuid;

use crate::{
    agent_tools::Workspace,
    media_http::{download, http_client, is_dashscope, parse_url, receive},
    providers::RoleModel,
};

pub const MAX_AUDIO_BYTES: usize = 25 * 1024 * 1024;
const MAX_SPEECH_BYTES: usize = 24 * 1024 * 1024;
const MAX_JSON: usize = MAX_AUDIO_BYTES.div_ceil(3) * 4 + 128 * 1024;
const TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, PartialEq)]
enum Protocol {
    OpenAi,
    Gemini,
    DashScope,
}

pub(crate) struct Service {
    client: Client,
    endpoint: Url,
    protocol: Protocol,
    model: String,
    key: Option<String>,
}

pub(crate) struct Audio {
    pub(crate) bytes: Vec<u8>,
    pub(crate) extension: &'static str,
    pub(crate) mime: &'static str,
}

impl Audio {
    pub(crate) fn validated(bytes: Vec<u8>, extension: &str) -> Result<Self, String> {
        let (extension, mime) = match extension.to_ascii_lowercase().as_str() {
            "wav" => ("wav", "audio/wav"),
            "mp3" => ("mp3", "audio/mpeg"),
            "m4a" | "mp4" => ("m4a", "audio/mp4"),
            "ogg" | "opus" => ("ogg", "audio/ogg"),
            "webm" => ("webm", "audio/webm"),
            "flac" => ("flac", "audio/flac"),
            "aac" => ("aac", "audio/aac"),
            _ => return Err("不支持的音频格式".into()),
        };
        if bytes.len() > MAX_AUDIO_BYTES {
            return Err("音频超过 25 MiB".into());
        }
        if !crate::agent_tools::files::valid_media(extension, &bytes) {
            return Err("音频内容与文件格式不一致".into());
        }
        Ok(Self {
            bytes,
            extension,
            mime,
        })
    }
}

impl Service {
    pub(crate) fn for_role(role: &RoleModel, database: &Path) -> Result<Self, String> {
        let resolved = role.resolve(database)?;
        let mut endpoint = parse_url(
            resolved.config["baseUrl"]
                .as_str()
                .ok_or("语音服务地址未配置")?,
        )?;
        if endpoint.query().is_some() {
            return Err("语音服务地址不能包含查询参数".into());
        }
        let protocol = match resolved.config["apiProtocol"].as_str() {
            Some("gemini") => Protocol::Gemini,
            Some("chat-completions" | "responses")
                if endpoint.host_str().is_some_and(is_dashscope) =>
            {
                Protocol::DashScope
            }
            Some("chat-completions" | "responses") => Protocol::OpenAi,
            _ => return Err("当前渠道协议不支持语音".into()),
        };
        match protocol {
            Protocol::Gemini => {
                let name = role.model.strip_prefix("models/").unwrap_or(&role.model);
                if name.is_empty() || name.contains(['/', '?', '#', '\\']) {
                    return Err("无效的 Gemini 语音模型 ID".into());
                }
                endpoint
                    .path_segments_mut()
                    .map_err(|_| "Gemini 地址无效")?
                    .pop_if_empty()
                    .extend(["models", &format!("{name}:generateContent")]);
            }
            Protocol::DashScope => {
                let path = endpoint.path().trim_end_matches('/');
                let root = path
                    .strip_suffix("/compatible-mode/v1")
                    .or_else(|| path.strip_suffix("/api/v1"))
                    .unwrap_or(path);
                endpoint.set_path(&format!(
                    "{root}/api/v1/services/aigc/multimodal-generation/generation"
                ));
            }
            Protocol::OpenAi => {}
        }
        Ok(Self {
            client: http_client().build().map_err(|_| "无法初始化语音连接")?,
            endpoint,
            protocol,
            model: role.model.clone(),
            key: resolved.credential,
        })
    }

    fn request(&self, action: &str) -> Result<RequestBuilder, String> {
        let mut target = self.endpoint.clone();
        if self.protocol == Protocol::OpenAi {
            let path = target.path().trim_end_matches('/');
            let root = [
                "/chat/completions",
                "/responses",
                "/audio/speech",
                "/audio/transcriptions",
            ]
            .iter()
            .find_map(|suffix| path.strip_suffix(suffix))
            .unwrap_or(path);
            target.set_path(&format!("{root}/audio/{action}"));
        }
        let mut request = self.client.post(target);
        if let Some(key) = &self.key {
            if self.protocol == Protocol::Gemini {
                let mut value =
                    reqwest::header::HeaderValue::from_str(key).map_err(|_| "语音服务 Key 无效")?;
                value.set_sensitive(true);
                request = request.header("x-goog-api-key", value);
            } else {
                request = request.bearer_auth(key);
            }
        }
        Ok(request)
    }

    pub(crate) async fn transcribe(&self, audio: Audio) -> Result<String, String> {
        tokio::time::timeout(TIMEOUT, self.transcript(audio))
            .await
            .map_err(|_| "语音转写超时".to_owned())?
    }

    async fn transcript(&self, audio: Audio) -> Result<String, String> {
        let request = self.request("transcriptions")?;
        let text = match self.protocol {
            Protocol::OpenAi => {
                let part = multipart::Part::bytes(audio.bytes)
                    .file_name(format!("voice.{}", audio.extension))
                    .mime_str(audio.mime)
                    .map_err(|_| "录音格式无效")?;
                let form = multipart::Form::new()
                    .part("file", part)
                    .text("model", self.model.clone());
                let bytes = receive(request.multipart(form), 512 * 1024).await?;
                match serde_json::from_slice::<Value>(&bytes) {
                    Ok(value) => value["text"].as_str().ok_or("转写响应缺少正文")?.to_owned(),
                    Err(_) => String::from_utf8(bytes).map_err(|_| "转写结果不是 UTF-8 文本")?,
                }
            }
            Protocol::Gemini => {
                let reply =
                    json_response(request.json(&json!({"contents":[{"role":"user","parts":[
                        {"text":"Transcribe this audio verbatim. Return only the transcription."},
                        {"inlineData":{"mimeType":audio.mime,"data":STANDARD.encode(audio.bytes)}}
                    ]}]})))
                    .await?;
                gemini_parts(&reply)?
                    .iter()
                    .filter_map(|part| part["text"].as_str())
                    .collect()
            }
            Protocol::DashScope => {
                let reply = json_response(request.json(&json!({"model":self.model,
                    "input":{"messages":[{"role":"system","content":[{"text":""}]},
                        {"role":"user","content":[{"audio":format!("data:{};base64,{}", audio.mime, STANDARD.encode(audio.bytes))}]}]},
                    "parameters":{"asr_options":{"enable_itn":true}}
                })))
                .await?;
                reply["output"]["choices"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|choice| {
                        choice["message"]["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                    })
                    .filter_map(|part| part["text"].as_str())
                    .collect()
            }
        };
        let text = text.trim();
        if text.len() > 256 * 1024 {
            return Err("转写结果超过大小限制".into());
        }
        Ok(text.to_owned())
    }

    pub(crate) async fn speak(&self, text: &str, voice: Option<&str>) -> Result<Audio, String> {
        let output = tokio::time::timeout(TIMEOUT, self.speech(text, voice))
            .await
            .map_err(|_| "语音合成超时".to_owned())??;
        if output.bytes.len() > MAX_SPEECH_BYTES {
            return Err("合成音频超过 24 MiB".into());
        }
        Ok(output)
    }

    async fn speech(&self, text: &str, voice: Option<&str>) -> Result<Audio, String> {
        if text.trim().is_empty() || text.len() > 24 * 1024 {
            return Err("朗读文本为空或超出大小限制".into());
        }
        let voice = voice.map(str::trim).filter(|voice| !voice.is_empty());
        if voice.is_some_and(|name| name.len() > 120 || name.chars().any(char::is_control)) {
            return Err("音色名称无效".into());
        }
        let request = self.request("speech")?;
        match self.protocol {
            Protocol::OpenAi => {
                let bytes = receive(
                    request.json(&json!({"model":self.model,"input":text,
                    "voice":voice.unwrap_or("alloy"),"response_format":"mp3"})),
                    MAX_SPEECH_BYTES,
                )
                .await?;
                Audio::validated(bytes, "mp3")
            }
            Protocol::Gemini => {
                let reply = json_response(request.json(&json!({
                    "contents":[{"role":"user","parts":[{"text":text}]}],
                    "generationConfig":{"responseModalities":["AUDIO"],"speechConfig":{"voiceConfig":{
                        "prebuiltVoiceConfig":{"voiceName":voice.unwrap_or("Kore")}
                    }}}
                }))).await?;
                let data = gemini_parts(&reply)?
                    .iter()
                    .map(|part| &part["inlineData"])
                    .find(|data| {
                        data["mimeType"]
                            .as_str()
                            .is_some_and(|mime| mime.starts_with("audio/"))
                    })
                    .ok_or("语音模型未返回音频")?;
                let bytes = decode(data["data"].as_str().ok_or("语音模型未返回音频")?)?;
                let mime = data["mimeType"].as_str().unwrap_or_default();
                if mime.starts_with("audio/wav") || mime.starts_with("audio/x-wav") {
                    return Audio::validated(bytes, "wav");
                }
                let mut fields = mime.split(';');
                let format = fields
                    .next()
                    .unwrap_or_default()
                    .trim()
                    .to_ascii_lowercase();
                if !matches!(format.as_str(), "audio/l16" | "audio/pcm") {
                    return Err("Gemini 返回了不支持的语音格式".into());
                }
                let rate = fields
                    .find_map(|field| {
                        let (key, value) = field.trim().split_once('=')?;
                        (key.trim() == "rate")
                            .then(|| value.trim().parse::<u32>().ok())
                            .flatten()
                    })
                    .filter(|rate| (1..=192_000).contains(rate))
                    .ok_or("语音采样率无效")?;
                Audio::validated(pcm_wav(&bytes, rate)?, "wav")
            }
            Protocol::DashScope => {
                let reply = json_response(request.json(&json!({"model":self.model,"input":{
                    "text":text,"voice":voice.filter(|voice| !voice.eq_ignore_ascii_case("alloy")).unwrap_or("Cherry")
                }}))).await?;
                let audio = &reply["output"]["audio"];
                if let Some(data) = audio["data"].as_str().filter(|data| !data.is_empty()) {
                    return Audio::validated(decode(data)?, "wav");
                }
                let url = audio["url"].as_str().ok_or("百炼未返回合成音频")?;
                let mut url = parse_url(url)?;
                // DashScope can return a signed OSS URL with an HTTP scheme.
                if url.scheme() == "http" {
                    url.set_scheme("https")
                        .map_err(|_| "百炼音频地址无法使用 HTTPS")?;
                }
                let bytes =
                    download(&self.client, &self.endpoint, url.as_str(), MAX_SPEECH_BYTES).await?;
                let extension = ["wav", "mp3", "m4a", "ogg", "flac", "aac", "webm"]
                    .into_iter()
                    .find(|ext| crate::agent_tools::files::valid_media(ext, &bytes))
                    .ok_or("合成音频格式无法识别")?;
                Audio::validated(bytes, extension)
            }
        }
    }
}

async fn json_response(request: RequestBuilder) -> Result<Value, String> {
    let response = receive(request, MAX_JSON).await?;
    let body: Value = serde_json::from_slice(&response).map_err(|_| "语音服务响应格式无效")?;
    if body["code"].as_str().is_some_and(|code| !code.is_empty()) || body["error"].is_object() {
        return Err("语音服务拒绝了请求".into());
    }
    Ok(body)
}

fn gemini_parts(response: &Value) -> Result<&[Value], String> {
    let candidate = &response["candidates"][0];
    if candidate["finishReason"] != "STOP" {
        return Err("Gemini 未完成语音处理".into());
    }
    candidate["content"]["parts"]
        .as_array()
        .map(Vec::as_slice)
        .ok_or_else(|| "Gemini 没有返回语音处理结果".into())
}

fn pcm_wav(bytes: &[u8], rate: u32) -> Result<Vec<u8>, String> {
    if bytes.len() > MAX_SPEECH_BYTES - 44 || bytes.len() % 2 != 0 || bytes.is_empty() {
        return Err("PCM 音频数据无效".into());
    }
    let mut wav = Vec::with_capacity(44 + bytes.len());
    let length = bytes.len() as u32;
    wav.extend(b"RIFF");
    wav.extend((length + 36).to_le_bytes());
    wav.extend(b"WAVEfmt ");
    wav.extend(16_u32.to_le_bytes());
    wav.extend([1, 0, 1, 0]);
    wav.extend(rate.to_le_bytes());
    wav.extend((rate * 2).to_le_bytes());
    wav.extend([2, 0, 16, 0]);
    wav.extend(b"data");
    wav.extend(length.to_le_bytes());
    wav.extend(bytes);
    Ok(wav)
}

pub(crate) fn decode(raw: &str) -> Result<Vec<u8>, String> {
    if raw.len() > MAX_AUDIO_BYTES.div_ceil(3) * 4 {
        return Err("音频超过 25 MiB".into());
    }
    STANDARD
        .decode(raw)
        .map_err(|_| "音频 Base64 编码无效".into())
}

pub(crate) fn stage(home: &Path, name: &str, bytes: Vec<u8>) -> Result<String, String> {
    let kind = Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .ok_or("音频文件缺少类型")?;
    let audio = Audio::validated(bytes, kind)?;
    let root = home.join("audio");
    fs::create_dir_all(&root).map_err(|_| "无法创建音频附件目录")?;
    let mut stage = tempfile::NamedTempFile::new_in(&root).map_err(|_| "无法创建音频附件")?;
    stage
        .write_all(&audio.bytes)
        .and_then(|_| stage.as_file().sync_all())
        .map_err(|_| "无法写入音频附件")?;
    let token = format!("{}.{}", Uuid::new_v4().simple(), audio.extension);
    stage
        .persist_noclobber(root.join(&token))
        .map_err(|_| "无法保存音频附件")?;
    Ok(token)
}

pub(crate) fn staged_extension(token: &str) -> Result<&str, String> {
    let (id, extension) = token.split_once('.').ok_or("音频附件标识无效")?;
    if id.len() != 32
        || !id.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !matches!(
            extension,
            "wav" | "mp3" | "m4a" | "ogg" | "webm" | "flac" | "aac"
        )
    {
        return Err("音频附件标识无效".into());
    }
    Ok(extension)
}

pub(crate) fn load_staged(home: &Path, token: &str) -> Result<Audio, String> {
    let extension = staged_extension(token)?;
    let root = fs::canonicalize(home.join("audio")).map_err(|_| "音频附件不存在")?;
    let directory = Workspace::open_memory_directory(&root)?;
    let mut bytes = Vec::new();
    directory
        .open_binary_file(token)?
        .take((MAX_AUDIO_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "无法读取音频附件")?;
    Audio::validated(bytes, extension)
}

pub(crate) fn read_workspace(workspace: &Workspace, path: &str) -> Result<Audio, String> {
    let ext = PathBuf::from(path);
    let ext = ext
        .extension()
        .and_then(|ext| ext.to_str())
        .ok_or("音频文件缺少类型")?;
    let mut bytes = Vec::new();
    workspace
        .open_binary_file(path)?
        .take((MAX_AUDIO_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| "无法读取工作区音频")?;
    Audio::validated(bytes, ext)
}
