use std::time::Duration;

use aes::{
    Aes256,
    cipher::{Array, BlockCipherDecrypt, KeyInit},
};
use base64::prelude::*;
use mail_parser::{MessageParser, MimeHeaders};
use reqwest::{Client, Url, header};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{
    attachments::MAX_BYTES,
    channels::{InboundMedia, media::image_preview},
};

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_PADDING: usize = 32;

pub(super) struct Media {
    url: Url,
    key: Option<[u8; 32]>,
    image: bool,
}

impl Media {
    pub(super) fn read(item: &Value, image: bool) -> Result<Self, &'static str> {
        let url = item["url"].as_str().ok_or("缺少附件下载地址")?;
        let url = trusted_url(url)?;
        let key = item["aeskey"]
            .as_str()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(decode_key)
            .transpose()?;
        Ok(Self { url, key, image })
    }

    async fn download(
        &self,
        client: &Client,
        fixture: Option<&str>,
        result: &mut InboundMedia,
    ) -> Result<(), String> {
        let mut url = self.url.clone();
        if let Some(base) = fixture {
            let mut local = Url::parse(base).map_err(|_| "测试地址无效")?;
            local.set_path(url.path());
            local.set_query(url.query());
            url = local;
        }
        // Media carries its own signed URL. Never attach bot credentials to the request.
        let mut response = client
            .get(url)
            .timeout(DOWNLOAD_TIMEOUT)
            .send()
            .await
            .map_err(|_| "无法下载企业微信附件")?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(format!(
                "企业微信附件下载返回 HTTP {}",
                response.status().as_u16()
            ));
        }
        let name = if self.image {
            None
        } else {
            response
                .headers()
                .get(header::CONTENT_DISPOSITION)
                .and_then(|value| value.to_str().ok())
                .and_then(filename)
        };
        let limit = MAX_BYTES + MAX_PADDING * usize::from(self.key.is_some());
        if response
            .content_length()
            .is_some_and(|size| size > limit as u64)
        {
            return Err("文件超过 25 MiB".into());
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| "无法读取企业微信附件")?
        {
            if chunk.len() > limit - bytes.len() {
                return Err("文件超过 25 MiB".into());
            }
            bytes.extend_from_slice(&chunk);
        }
        if let Some(key) = self.key {
            decrypt(&mut bytes, key)?;
        }
        if bytes.is_empty() || bytes.len() > MAX_BYTES {
            return Err("企业微信附件大小无效".into());
        }
        if self.image {
            result.images.push(image_preview(bytes).await?);
        } else {
            result
                .files
                .push((name.unwrap_or_else(|| "企业微信附件".into()), bytes));
        }
        Ok(())
    }
}

pub(super) async fn receive(
    client: &Client,
    items: &[Media],
    fixture: Option<&str>,
    stop: &CancellationToken,
    notes: &mut String,
) -> InboundMedia {
    let mut result = InboundMedia::default();
    for item in items {
        let download = tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            result = item.download(client,fixture,&mut result) => result,
        };
        if let Err(error) = download {
            let kind = if item.image { "图片" } else { "文件" };
            notes.push_str(&format!("\n[企业微信{kind}未能读取：{error}]"));
        }
    }
    result
}

fn trusted_url(raw: &str) -> Result<Url, &'static str> {
    let url = Url::parse(raw).map_err(|_| "企业微信附件地址无效")?;
    let trusted = url.host_str().is_some_and(|host| {
        host.ends_with(".weixin.qq.com")
            || host.split_once(".cos.").is_some_and(|(bucket, region)| {
                bucket.starts_with("ww-aibot-")
                    && bucket.ends_with("-1258476243")
                    && region.ends_with(".myqcloud.com")
                    && region.strip_suffix(".myqcloud.com").is_some_and(|region| {
                        !region.is_empty()
                            && region
                                .bytes()
                                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
                    })
            })
    });
    if url.scheme() != "https"
        || !trusted
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("企业微信附件地址不在受信任的 HTTPS 服务内");
    }
    Ok(url)
}

fn decode_key(encoding: &str) -> Result<[u8; 32], &'static str> {
    let data = BASE64_STANDARD
        .decode(encoding)
        .or_else(|_| BASE64_STANDARD_NO_PAD.decode(encoding))
        .map_err(|_| "企业微信附件密钥无效")?;
    data.try_into().map_err(|_| "企业微信附件密钥无效")
}

fn decrypt(bytes: &mut Vec<u8>, key: [u8; 32]) -> Result<(), &'static str> {
    if bytes.is_empty() || !bytes.len().is_multiple_of(16) {
        return Err("企业微信附件密文长度无效");
    }
    let cipher = Aes256::new(&Array::from(key));
    let mut previous = [0; 16];
    previous.copy_from_slice(&key[..16]);
    for chunk in bytes.chunks_exact_mut(16) {
        let mut block = Array::try_from(&*chunk).map_err(|_| "企业微信附件密文长度无效")?;
        cipher.decrypt_block(&mut block);
        for (index, output) in chunk.iter_mut().enumerate() {
            let encrypted = *output;
            *output = block[index] ^ previous[index];
            previous[index] = encrypted;
        }
    }
    let padding = usize::from(bytes[bytes.len() - 1]);
    if !(1..=MAX_PADDING).contains(&padding)
        || padding > bytes.len()
        || !bytes[bytes.len() - padding..]
            .iter()
            .all(|byte| usize::from(*byte) == padding)
    {
        return Err("企业微信附件解密失败");
    }
    bytes.truncate(bytes.len() - padding);
    Ok(())
}

fn filename(disposition: &str) -> Option<String> {
    if disposition.len() > 4096 || disposition.contains(['\r', '\n']) {
        return None;
    }
    // RFC 5987 filename* uses the same extended parameter encoding as MIME.
    let header = format!(
        "Content-Disposition: {disposition}\r\nContent-Type: application/octet-stream\r\n\r\n"
    );
    let message = MessageParser::default().parse(header.as_bytes())?;
    let name = message
        .root_part()
        .attachment_name()?
        .rsplit(['/', '\\'])
        .next()?
        .trim();
    (!name.is_empty()
        && name.len() <= 512
        && !name.chars().any(char::is_control)
        && !matches!(name, "." | ".."))
    .then(|| name.to_owned())
}

#[cfg(test)]
mod tests;
