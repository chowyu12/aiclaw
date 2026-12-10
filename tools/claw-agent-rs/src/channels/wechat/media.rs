use std::time::Duration;

use aes::{
    Aes128,
    cipher::{Array, BlockCipherDecrypt, KeyInit},
};
use base64::prelude::*;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::{agent_tools::view_image, attachments::MAX_BYTES, channels::InboundMedia};

pub(super) const CDN: &str = "https://novac2c.cdn.weixin.qq.com/c2c";
pub(super) const MAX_ITEMS: usize = 4;
const MAX_PREVIEW: usize = 2 * 1024 * 1024;

#[derive(Deserialize)]
struct Resource {
    full_url: Option<String>,
    encrypt_query_param: Option<String>,
    aes_key: Option<String>,
}

#[derive(Deserialize)]
struct Item {
    url: Option<String>,
    media: Option<Resource>,
    #[serde(rename = "aeskey")]
    image_key: Option<String>,
    file_name: Option<String>,
}

pub(super) struct MediaItem {
    kind: Kind,
    item: Item,
}

enum Kind {
    Image,
    File(String),
}

impl MediaItem {
    pub(super) fn parse(item: &Value, kind: u64) -> Option<Self> {
        match kind {
            2 => Some(Self {
                kind: Kind::Image,
                item: serde_json::from_value(item["image_item"].clone()).ok()?,
            }),
            4 => {
                let item: Item = serde_json::from_value(item["file_item"].clone()).ok()?;
                let name = item
                    .file_name
                    .as_deref()?
                    .rsplit(['/', '\\'])
                    .next()?
                    .trim();
                if name.is_empty() || name.len() > 512 || name.chars().any(char::is_control) {
                    return None;
                }
                Some(Self {
                    kind: Kind::File(name.into()),
                    item,
                })
            }
            _ => None,
        }
    }

    fn address(&self, cdn: &str) -> Result<(Url, Option<[u8; 16]>), &'static str> {
        if let Some(resource) = &self.item.media {
            let url = if let Some(url) = present(&resource.full_url) {
                media_url(url)?
            } else {
                let query = present(&resource.encrypt_query_param).ok_or("附件缺少下载地址")?;
                let mut url = Url::parse(&format!("{cdn}/download")).map_err(|_| "附件地址无效")?;
                url.query_pairs_mut()
                    .append_pair("encrypted_query_param", query);
                url
            };
            let key = if matches!(self.kind, Kind::Image)
                && let Some(key) = present(&self.item.image_key)
            {
                Some(hex_key(key.as_bytes()).ok_or("图片密钥无效")?)
            } else {
                present(&resource.aes_key).map(decode_key).transpose()?
            };
            if matches!(self.kind, Kind::File(_)) && key.is_none() {
                return Err("微信文件缺少解密密钥");
            }
            return Ok((url, key));
        }
        let url = present(&self.item.url)
            .filter(|_| matches!(self.kind, Kind::Image))
            .ok_or("附件缺少下载地址")?;
        Ok((media_url(url)?, None))
    }

    async fn receive(
        &self,
        client: &Client,
        cdn: &str,
        media: &mut InboundMedia,
    ) -> Result<(), String> {
        let (url, key) = self.address(cdn)?;
        // CDN requests do not use the relay bot token, context token or any model credentials.
        let mut response = client
            .get(url)
            .timeout(Duration::from_secs(25))
            .send()
            .await
            .map_err(|_| "微信附件下载失败")?;
        if response.status() != reqwest::StatusCode::OK {
            return Err(format!(
                "微信附件下载返回 HTTP {}",
                response.status().as_u16()
            ));
        }
        let limit = MAX_BYTES + 16 * usize::from(key.is_some());
        if response
            .content_length()
            .is_some_and(|size| size > limit as u64)
        {
            return Err("微信附件超过 25 MiB".into());
        }
        let mut data = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|_| "读取微信附件失败")? {
            if data.len() + chunk.len() > limit {
                return Err("微信附件超过 25 MiB".into());
            }
            data.extend_from_slice(&chunk);
        }
        if let Some(key) = key {
            decrypt(&mut data, key)?;
        }
        if data.is_empty() || data.len() > MAX_BYTES {
            return Err("微信附件大小无效".into());
        }
        match &self.kind {
            Kind::Image => {
                let (preview, _) = tokio::task::spawn_blocking(move || view_image::preview(&data))
                    .await
                    .map_err(|_| "微信图片处理失败")??;
                if preview.len() > MAX_PREVIEW {
                    return Err("微信图片预览超过大小限制".into());
                }
                media.images.push(BASE64_STANDARD.encode(preview));
            }
            Kind::File(name) => media.files.push((name.clone(), data)),
        }
        Ok(())
    }
}

pub(super) async fn receive(
    client: &Client,
    cdn: &str,
    items: &[MediaItem],
    stop: &CancellationToken,
    text: &mut String,
) -> InboundMedia {
    let mut media = InboundMedia::default();
    for item in items {
        let result = tokio::select! {
            biased;
            _ = stop.cancelled() => break,
            result = item.receive(client, cdn, &mut media) => result,
        };
        if let Err(error) = result {
            let label = match &item.kind {
                Kind::Image => "图片",
                Kind::File(_) => "文件",
            };
            text.push_str(&format!("\n[无法接收微信{label}：{error}]"));
        }
    }
    media
}

fn present(value: &Option<String>) -> Option<&str> {
    value
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
}

fn media_url(raw: &str) -> Result<Url, &'static str> {
    let url = Url::parse(raw).map_err(|_| "附件地址无效")?;
    if url.scheme() != "https"
        || url
            .host_str()
            .is_none_or(|host| !host.ends_with(".weixin.qq.com"))
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("附件地址不属于微信 HTTPS 服务");
    }
    Ok(url)
}

fn decode_key(raw: &str) -> Result<[u8; 16], &'static str> {
    let data = BASE64_STANDARD
        .decode(raw)
        .or_else(|_| BASE64_STANDARD_NO_PAD.decode(raw))
        .map_err(|_| "微信附件密钥无效")?;
    if data.len() == 16 {
        data.try_into().map_err(|_| "微信附件密钥无效")
    } else {
        hex_key(&data).ok_or("微信附件密钥无效")
    }
}

fn hex_key(value: &[u8]) -> Option<[u8; 16]> {
    let mut key = [0; 16];
    if value.len() != 32 {
        return None;
    }
    let hex = |byte: u8| char::from(byte).to_digit(16).map(|n| n as u8);
    for (pair, byte) in value.chunks_exact(2).zip(&mut key) {
        *byte = hex(pair[0])? * 16 + hex(pair[1])?;
    }
    Some(key)
}

fn decrypt(data: &mut Vec<u8>, key: [u8; 16]) -> Result<(), &'static str> {
    if data.is_empty() || !data.len().is_multiple_of(16) {
        return Err("微信附件密文长度无效");
    }
    let cipher = Aes128::new(&Array::from(key));
    for block in data.chunks_exact_mut(16) {
        let mut array = Array::try_from(&*block).map_err(|_| "微信附件密文长度无效")?;
        cipher.decrypt_block(&mut array);
        block.copy_from_slice(&array);
    }
    let byte = data[data.len() - 1];
    let padding = usize::from(byte);
    if !(1..=16).contains(&padding) || !data[data.len() - padding..].iter().all(|end| *end == byte)
    {
        return Err("微信附件解密失败");
    }
    data.truncate(data.len() - padding);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockCipherEncrypt;
    use serde_json::json;

    #[test]
    fn media_addresses_use_wechat_https_and_validate_keys_and_padding() {
        assert!(media_url("https://novac2c.cdn.weixin.qq.com/download?token=abc").is_ok());
        for address in [
            "http://novac2c.cdn.weixin.qq.com/download",
            "https://novac2c.cdn.weixin.qq.com.example.org/download",
            "https://user@novac2c.cdn.weixin.qq.com/download",
            "https://127.0.0.1/download",
        ] {
            assert!(media_url(address).is_err(), "{address}");
        }
        let key = [7; 16];
        assert_eq!(
            decode_key(&BASE64_STANDARD_NO_PAD.encode(key)).unwrap(),
            key
        );
        let hex = "07".repeat(16);
        assert_eq!(decode_key(&BASE64_STANDARD.encode(hex)).unwrap(), key);
        let image = MediaItem::parse(
            &json!({"image_item":{
                "aeskey":"08".repeat(16),
                "media":{"aes_key":BASE64_STANDARD.encode(key),"encrypt_query_param":"A + &"}
            }}),
            2,
        )
        .unwrap();
        let (url, preferred) = image.address(CDN).unwrap();
        assert_eq!(preferred, Some([8; 16]));
        assert_eq!(url.query(), Some("encrypted_query_param=A+%2B+%26"));

        let mut invalid = Array::from([3; 16]);
        invalid[14] = 4;
        Aes128::new(&Array::from(key)).encrypt_block(&mut invalid);
        assert!(decrypt(&mut invalid.to_vec(), key).is_err());
    }
}
