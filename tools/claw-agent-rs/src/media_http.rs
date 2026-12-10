use std::{
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use reqwest::{Client, RequestBuilder};
use url::Url;

pub(crate) async fn download(
    client: &Client,
    endpoint: &Url,
    raw: &str,
    limit: usize,
) -> Result<Vec<u8>, String> {
    let url = parse_url(raw)?;
    if endpoint.origin() == url.origin() {
        return receive(client.get(url), limit).await;
    }
    if url.scheme() != "https" {
        return Err("跨站媒体地址必须使用 HTTPS".into());
    }
    let host = url.host().ok_or("无效的媒体地址")?;
    let mut builder = http_client().no_proxy();
    match host {
        url::Host::Domain(domain) => {
            let port = url.port_or_known_default().ok_or("无效的媒体地址")?;
            let addresses = tokio::net::lookup_host((domain, port))
                .await
                .map_err(|_| "无法解析媒体服务域名")?
                .filter(|address| public_address(address.ip()))
                .collect::<Vec<SocketAddr>>();
            if addresses.is_empty() {
                return Err("媒体服务域名未解析到公网地址".into());
            }
            builder = builder.resolve_to_addrs(domain, &addresses);
        }
        url::Host::Ipv4(address) if public_address(address.into()) => {}
        url::Host::Ipv6(address) if public_address(address.into()) => {}
        _ => return Err("跨站媒体地址必须指向公网".into()),
    }
    let client = builder.build().map_err(|_| "无法初始化媒体下载连接")?;
    receive(client.get(url), limit).await
}

pub(crate) fn http_client() -> reqwest::ClientBuilder {
    crate::http_client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(15))
}

pub(crate) fn parse_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| "媒体服务地址无效")?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("媒体地址必须是无凭据和片段的 HTTP(S) 地址".into());
    }
    Ok(url)
}

pub(crate) fn is_dashscope(host: &str) -> bool {
    matches!(
        host,
        "dashscope.aliyuncs.com" | "dashscope-intl.aliyuncs.com"
    ) || host.ends_with(".maas.aliyuncs.com")
}

fn public_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(ip) => {
            let [a, b, _, _] = ip.octets();
            a != 0
                && a < 224
                && !ip.is_private()
                && !ip.is_loopback()
                && !ip.is_link_local()
                && !ip.is_documentation()
                && !(a == 100 && (64..=127).contains(&b))
                && !(a == 198 && matches!(b, 18 | 19))
        }
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return public_address(mapped.into());
            }
            let first = ip.segments()[0];
            first & 0xe000 == 0x2000
                && first != 0x2002
                && !(first == 0x2001 && (ip.segments()[1] <= 0x01ff || ip.segments()[1] == 0x0db8))
        }
    }
}

pub(crate) async fn receive(request: RequestBuilder, limit: usize) -> Result<Vec<u8>, String> {
    let mut response = request.send().await.map_err(|_| "无法连接媒体服务")?;
    if !response.status().is_success() {
        return Err(format!("媒体服务返回 HTTP {}", response.status().as_u16()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "无法读取媒体服务响应")? {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err("媒体服务响应超过大小限制".into());
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}
