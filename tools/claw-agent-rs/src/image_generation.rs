use std::{path::Path, time::Duration};

use base64::{Engine, engine::general_purpose::STANDARD};
use reqwest::Client;
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use crate::{
    media_http::{download, http_client, is_dashscope, parse_url, receive},
    providers::RoleModel,
};

const MAX_IMAGE_BYTES: usize = 24 * 1024 * 1024;
const MAX_REPLY_BYTES: usize = MAX_IMAGE_BYTES.div_ceil(3) * 4 + 128 * 1024;
const DEADLINE: Duration = Duration::from_secs(300);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Input {
    pub(crate) prompt: String,
    size: Option<String>,
}

pub(crate) struct Generated {
    pub(crate) bytes: Vec<u8>,
    pub(crate) extension: &'static str,
}

pub(crate) struct Generator {
    client: Client,
    endpoint: Url,
    model: String,
    key: Option<String>,
    protocol: Protocol,
}

#[derive(Clone, Copy, PartialEq)]
enum Protocol {
    OpenAi,
    DashScope,
    Gemini,
}

impl Generator {
    pub(crate) fn for_role(role: &RoleModel, path: &Path) -> Result<Self, String> {
        let model = role.resolve(path)?;
        let base = model.config["baseUrl"]
            .as_str()
            .ok_or("画图模型地址未配置")?;
        let mut endpoint = parse_url(base)?;
        if endpoint.query().is_some() {
            return Err("画图模型地址不能包含查询参数".into());
        }
        let protocol = match model.config["apiProtocol"].as_str() {
            Some("gemini") => Protocol::Gemini,
            Some("chat-completions" | "responses") => {
                if endpoint.host_str().is_some_and(is_dashscope) {
                    Protocol::DashScope
                } else {
                    Protocol::OpenAi
                }
            }
            _ => return Err("当前画图渠道协议不支持生成图片".into()),
        };
        match protocol {
            Protocol::DashScope => {
                let path = endpoint.path().trim_end_matches('/');
                let path = path
                    .strip_suffix("/compatible-mode/v1")
                    .or_else(|| path.strip_suffix("/api/v1"))
                    .unwrap_or(path);
                endpoint.set_path(&format!(
                    "{path}/api/v1/services/aigc/multimodal-generation/generation"
                ));
            }
            Protocol::Gemini => {
                let name = role.model.strip_prefix("models/").unwrap_or(&role.model);
                if name.is_empty() || name.contains(['/', '?', '#', '\\']) {
                    return Err("无效的 Gemini 画图模型 ID".into());
                }
                endpoint
                    .path_segments_mut()
                    .map_err(|_| "无效的 Gemini 端点")?
                    .pop_if_empty()
                    .extend(["models", &format!("{name}:generateContent")]);
            }
            Protocol::OpenAi => {
                let path = endpoint.path().trim_end_matches('/');
                if path.ends_with("/images/generations") {
                    endpoint.set_path(&path.to_owned());
                } else {
                    let root = path
                        .strip_suffix("/chat/completions")
                        .or_else(|| path.strip_suffix("/responses"))
                        .unwrap_or(path);
                    endpoint.set_path(&format!("{root}/images/generations"));
                }
            }
        }
        Ok(Generator {
            client: http_client().build().map_err(|_| "无法初始化画图连接")?,
            endpoint,
            model: role.model.clone(),
            key: model.credential,
            protocol,
        })
    }
}

impl Input {
    pub(crate) fn parse(raw: &str) -> Result<Self, String> {
        let mut input: Self = serde_json::from_str(raw).map_err(|_| "画图参数无效")?;
        input.prompt = input.prompt.trim().to_owned();
        input.size = input
            .size
            .take()
            .map(|size| size.trim().to_owned())
            .filter(|size| !size.is_empty());
        if input.prompt.is_empty() || input.prompt.len() > 64 * 1024 {
            return Err("画图描述不能为空或超过 64 KiB".into());
        }
        if input
            .size
            .as_ref()
            .is_some_and(|size| size.len() > 40 || size.chars().any(char::is_control))
        {
            return Err("画图尺寸无效".into());
        }
        Ok(input)
    }
}

impl Generator {
    pub(crate) fn validate(&self, input: &Input) -> Result<(), String> {
        if self.protocol == Protocol::Gemini && input.size.is_some() {
            return Err("Gemini 画图使用默认尺寸，请省略 size".into());
        }
        Ok(())
    }

    pub(crate) async fn generate(&self, input: Input) -> Result<Generated, String> {
        tokio::time::timeout(DEADLINE, self.request(input))
            .await
            .map_err(|_| "生成图片超时".to_owned())?
    }

    async fn request(&self, input: Input) -> Result<Generated, String> {
        let mut request = self.client.post(self.endpoint.clone());
        if let Some(key) = &self.key {
            if self.protocol == Protocol::Gemini {
                let mut key =
                    reqwest::header::HeaderValue::from_str(key).map_err(|_| "画图 Key 无效")?;
                key.set_sensitive(true);
                request = request.header("x-goog-api-key", key);
            } else {
                request = request.bearer_auth(key);
            }
        }
        let body = match self.protocol {
            Protocol::OpenAi => {
                let mut body = json!({"model":self.model,"prompt":input.prompt,"n":1});
                if let Some(size) = input.size {
                    body["size"] = json!(size);
                }
                body
            }
            Protocol::Gemini => {
                json!({"contents":[{"role":"user","parts":[{"text":input.prompt}]}],
                "generationConfig":{"responseModalities":["TEXT","IMAGE"]}})
            }
            Protocol::DashScope => {
                let mut body = json!({"model":self.model,"input":{"messages":[{"role":"user","content":[{"text":input.prompt}]}]},
                    "parameters":{"n":1,"watermark":false,"prompt_extend":true}});
                if let Some(size) = input.size {
                    body["parameters"]["size"] = json!(size.to_ascii_lowercase().replace('x', "*"));
                }
                body
            }
        };
        let reply = receive(request.json(&body), MAX_REPLY_BYTES).await?;
        let reply: Value = serde_json::from_slice(&reply).map_err(|_| "画图服务响应格式无效")?;
        let bytes = match self.protocol {
            Protocol::OpenAi => {
                let first = &reply["data"][0];
                if let Some(encoded) = first["b64_json"].as_str().filter(|text| !text.is_empty()) {
                    decode(encoded)?
                } else {
                    download(
                        &self.client,
                        &self.endpoint,
                        first["url"].as_str().ok_or("图片服务没有返回图片")?,
                        MAX_IMAGE_BYTES,
                    )
                    .await?
                }
            }
            Protocol::Gemini => {
                let candidate = &reply["candidates"][0];
                if candidate["finishReason"] != "STOP" {
                    return Err("Gemini 未完成图片生成".into());
                }
                let encoded = candidate["content"]["parts"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|part| &part["inlineData"])
                    .find(|data| {
                        data["mimeType"]
                            .as_str()
                            .is_some_and(|mime| mime.starts_with("image/"))
                    })
                    .and_then(|data| data["data"].as_str())
                    .ok_or("Gemini 没有返回图片")?;
                decode(encoded)?
            }
            Protocol::DashScope => {
                let link = reply["output"]["choices"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .flat_map(|choice| {
                        choice["message"]["content"]
                            .as_array()
                            .into_iter()
                            .flatten()
                    })
                    .find_map(|part| part["image"].as_str().filter(|url| !url.is_empty()))
                    .ok_or("百炼没有返回图片")?;
                download(&self.client, &self.endpoint, link, MAX_IMAGE_BYTES).await?
            }
        };
        let extension = match crate::chat_model::image_mime(&bytes) {
            Some("image/png") => "png",
            Some("image/jpeg") => "jpg",
            Some("image/webp") => "webp",
            _ => return Err("生成图片必须为 PNG、JPEG 或 WebP".into()),
        };
        Ok(Generated { bytes, extension })
    }
}

fn decode(raw: &str) -> Result<Vec<u8>, String> {
    let bytes = STANDARD.decode(raw).map_err(|_| "图片 Base64 数据无效")?;
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err("生成图片超过 24 MiB".into());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader, Read, Write};

    #[tokio::test]
    async fn native_image_adapters_parse_gemini_and_dashscope_results() {
        for protocol in [Protocol::Gemini, Protocol::DashScope] {
            let requests = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let endpoint = Url::parse(&format!(
                "http://{}/generate",
                requests.local_addr().unwrap()
            ))
            .unwrap();
            let cdn = endpoint.join("/picture.png?signature=fixture").unwrap();
            let fixture = std::thread::spawn(move || {
                let png = b"\x89PNG\r\n\x1a\nfixture";
                let (mut stream, _) = requests.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut head = String::new();
                while !head.ends_with("\r\n\r\n") {
                    assert_ne!(reader.read_line(&mut head).unwrap(), 0);
                }
                let length = head
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length:")
                            .map(|length| length.trim().parse::<usize>().unwrap())
                    })
                    .unwrap();
                let mut bytes = vec![0; length];
                reader.read_exact(&mut bytes).unwrap();
                let payload: Value = serde_json::from_slice(&bytes).unwrap();
                let reply = match protocol {
                    Protocol::Gemini => {
                        assert!(head.contains("x-goog-api-key: fixture-key"));
                        assert_eq!(payload["generationConfig"]["responseModalities"], json!(["TEXT","IMAGE"]));
                        assert_eq!(payload["contents"][0]["parts"][0]["text"], "An image");
                        json!({"candidates":[{"finishReason":"STOP","content":{"parts":[
                            {"inlineData":{"mimeType":"image/png","data":STANDARD.encode(png)}}
                        ]}}]})
                    }
                    Protocol::DashScope => {
                        assert!(head.contains("authorization: Bearer fixture-key"));
                        assert_eq!(payload["input"]["messages"][0]["content"][0]["text"], "An image");
                        assert_eq!(payload["parameters"]["size"], "1024*1024");
                        json!({"output":{"choices":[{"message":{"content":[{"image":cdn.as_str()}]}}]}})
                    }
                    Protocol::OpenAi => unreachable!(),
                }.to_string();
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                    reply.len()
                )
                .unwrap();
                if protocol == Protocol::DashScope {
                    let (mut stream, _) = requests.accept().unwrap();
                    stream
                        .set_read_timeout(Some(Duration::from_secs(3)))
                        .unwrap();
                    let mut reader = BufReader::new(&stream);
                    let mut head = String::new();
                    while !head.ends_with("\r\n\r\n") {
                        assert_ne!(reader.read_line(&mut head).unwrap(), 0);
                    }
                    assert!(head.starts_with("GET /picture.png?signature=fixture HTTP"));
                    assert!(!head.contains("fixture-key"));
                    write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        png.len()
                    )
                    .unwrap();
                    stream.write_all(png).unwrap();
                }
            });
            let generator = Generator {
                client: http_client().build().unwrap(),
                endpoint,
                model: "fixture".into(),
                key: Some("fixture-key".into()),
                protocol,
            };
            let input = Input {
                prompt: "An image".into(),
                size: (protocol == Protocol::DashScope).then(|| "1024x1024".into()),
            };
            let image = tokio::time::timeout(Duration::from_secs(5), generator.generate(input))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(image.extension, "png");
            fixture.join().unwrap();
        }
    }
}
