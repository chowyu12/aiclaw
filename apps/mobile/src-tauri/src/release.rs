use std::time::Duration;

use reqwest::{header, redirect, Client, StatusCode};
use serde_json::Value;

const MIRROR: &str = "https://zhouyimo.cn/downloads";
const GITHUB: &str = "https://github.com/chowyu12/aiclaw/releases";
const MAX_MANIFEST: usize = 64 * 1024;

pub(crate) struct Releases {
    client: Client,
    mirror: String,
    github: String,
}

impl Releases {
    pub(crate) fn new() -> Result<Self, String> {
        Self::with_sources(MIRROR, GITHUB)
    }

    fn with_sources(mirror: &str, github: &str) -> Result<Self, String> {
        // The update endpoints are fixed public HTTPS services. These roots
        // also work on Android before a JVM certificate verifier is initialized.
        let roots = webpki_root_certs::TLS_SERVER_ROOT_CERTS
            .iter()
            .map(|root| reqwest::Certificate::from_der(root.as_ref()))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| "无法加载更新服务的 CA 证书")?;
        let client = Client::builder()
            .tls_certs_only(roots)
            .redirect(redirect::Policy::none())
            .timeout(Duration::from_secs(6))
            .build()
            .map_err(|_| "无法初始化更新检查")?;
        Ok(Self {
            client,
            mirror: mirror.into(),
            github: github.into(),
        })
    }

    pub(crate) async fn latest(&self) -> Result<String, String> {
        let (mirror, github) = tokio::join!(self.mirror_tag(), self.github_tag());
        mirror
            .into_iter()
            .chain(github)
            .filter_map(|tag| version(&tag).map(|number| (number, tag)))
            .max_by_key(|(number, _)| *number)
            .map(|(_, tag)| tag)
            .ok_or_else(|| "无法从官网或 GitHub 获取稳定版本".into())
    }

    async fn mirror_tag(&self) -> Option<String> {
        let mut reply = self
            .client
            .get(format!("{}/latest.json", self.mirror))
            .send()
            .await
            .ok()?;
        if reply.status() != StatusCode::OK {
            return None;
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = reply.chunk().await.ok()? {
            if bytes.len() + chunk.len() > MAX_MANIFEST {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        let manifest: Value = serde_json::from_slice(&bytes).ok()?;
        manifest["tag_name"].as_str().map(str::to_owned)
    }

    async fn github_tag(&self) -> Option<String> {
        let reply = self
            .client
            .head(format!("{}/latest", self.github))
            .send()
            .await
            .ok()?;
        if !reply.status().is_redirection() {
            return None;
        }
        let location = reply.headers().get(header::LOCATION)?.to_str().ok()?;
        let url = reply.url().join(location).ok()?;
        let prefix = format!("{}/tag/", self.github);
        let tag = url.as_str().strip_prefix(&prefix)?;
        version(tag)?;
        Some(tag.into())
    }

    pub(crate) async fn download(
        &self,
        tag: &str,
        platform: &str,
        backup: bool,
    ) -> Result<String, String> {
        version(tag).ok_or("无效发布版本")?;
        let asset = match platform {
            "android" => "AIClaw-android-arm64.apk",
            "ios" => "AIClaw-ios-arm64-unsigned.ipa",
            _ => return Err("未知移动平台".into()),
        };
        let suffix = format!("{tag}/{asset}");
        if !backup {
            let url = format!("{}/{suffix}", self.mirror);
            if let Ok(reply) = self.client.head(&url).send().await {
                let size = reply
                    .headers()
                    .get(header::CONTENT_LENGTH)
                    .and_then(|length| length.to_str().ok())
                    .and_then(|length| length.parse::<u64>().ok());
                if reply.status() == StatusCode::OK && size.is_some_and(|size| size > 0) {
                    return Ok(url);
                }
            }
        }
        Ok(format!("{}/download/{suffix}", self.github))
    }
}

fn version(tag: &str) -> Option<[u64; 3]> {
    let mut parts = tag.strip_prefix('v')?.split('.');
    let mut number = [0; 3];
    for value in &mut number {
        let part = parts.next()?;
        if part.is_empty()
            || (part.len() > 1 && part.starts_with('0'))
            || !part.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        *value = part.parse().ok()?;
    }
    parts.next().is_none().then_some(number)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        thread,
    };

    fn fixture(responses: &[(&str, &str)]) -> (Releases, String, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let responses: std::collections::HashMap<_, _> = responses
            .iter()
            .map(|(request, response)| (request.to_string(), response.to_string()))
            .collect();
        let server = thread::spawn(move || {
            for _ in 0..responses.len() {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut reader = BufReader::new(&stream);
                let mut request = String::new();
                reader.read_line(&mut request).unwrap();
                loop {
                    let mut header = String::new();
                    assert_ne!(reader.read_line(&mut header).unwrap(), 0);
                    if header == "\r\n" {
                        break;
                    }
                }
                let request = request.trim_end().strip_suffix(" HTTP/1.1").unwrap();
                let response = &responses[request];
                write!(stream, "HTTP/1.1 {response}").unwrap();
                stream.flush().unwrap();
            }
        });
        (
            Releases::with_sources(&format!("{base}/mirror"), &format!("{base}/github")).unwrap(),
            base,
            server,
        )
    }

    #[tokio::test]
    async fn chooses_latest_stable_tag_and_validates_the_release_redirect() {
        let manifest = r#"{"tag_name":"v4.0.2"}"#;
        let mirror = format!(
            "200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{manifest}",
            manifest.len()
        );
        for (location, expected) in [
            ("/github/tag/v4.0.10", "v4.0.10"),
            ("/github/tag/v4.0.10-beta", "v4.0.2"),
            ("/github/tag/v4.0.10?extra", "v4.0.2"),
            ("https://other.example/github/tag/v4.0.10", "v4.0.2"),
        ] {
            let redirect = format!("302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let (releases, _, server) = fixture(&[
                ("GET /mirror/latest.json", &mirror),
                ("HEAD /github/latest", &redirect),
            ]);
            assert_eq!(releases.latest().await.unwrap(), expected);
            server.join().unwrap();
        }
    }

    #[tokio::test]
    async fn download_uses_only_the_correct_asset_and_can_fall_back() {
        let (releases, base, server) = fixture(&[
            (
                "HEAD /mirror/v4.0.2/AIClaw-android-arm64.apk",
                "200 OK\r\nContent-Length: 65\r\nConnection: close\r\n\r\n",
            ),
            (
                "HEAD /mirror/v4.0.2/AIClaw-ios-arm64-unsigned.ipa",
                "200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            ),
        ]);
        assert_eq!(
            releases.download("v4.0.2", "android", false).await.unwrap(),
            format!("{base}/mirror/v4.0.2/AIClaw-android-arm64.apk")
        );
        assert_eq!(
            releases.download("v4.0.2", "ios", false).await.unwrap(),
            format!("{base}/github/download/v4.0.2/AIClaw-ios-arm64-unsigned.ipa")
        );
        assert_eq!(
            releases.download("v4.0.2", "android", true).await.unwrap(),
            format!("{base}/github/download/v4.0.2/AIClaw-android-arm64.apk")
        );
        assert!(releases
            .download("../other", "android", false)
            .await
            .is_err());
        server.join().unwrap();
    }

    #[test]
    fn accepts_only_numeric_stable_versions_and_orders_components() {
        assert!(version("v4.0.10") > version("v4.0.2"));
        for invalid in [
            "../v4.0.1",
            "v4.0.1-beta",
            "v4.0.1.0",
            "v4.00.1",
            "v4.+1.1",
            "v4.0.1?x",
        ] {
            assert_eq!(version(invalid), None);
        }
    }
}
