use std::{sync::OnceLock, time::Duration};

use reqwest::{
    Client,
    header::{ACCEPT, AUTHORIZATION, HeaderValue},
};
use serde::Deserialize;
use serde_json::{Value, json};
use url::Url;

use super::Engine;

static CLIENT: OnceLock<Result<Client, reqwest::Error>> = OnceLock::new();
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;

pub(super) enum Provider {
    Tavily,
    SerpApi,
    AliyunIqs,
}

impl Provider {
    pub(super) fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "tavily" => Ok(Self::Tavily),
            "serpapi" => Ok(Self::SerpApi),
            "aliyun-iqs" => Ok(Self::AliyunIqs),
            _ => Err("不支持的搜索引擎类型".into()),
        }
    }

    pub(super) fn label(&self) -> &'static str {
        match self {
            Self::Tavily => "Tavily",
            Self::SerpApi => "SerpAPI",
            Self::AliyunIqs => "阿里云 IQS",
        }
    }

    pub(super) fn endpoint(&self, base: &str) -> Result<Url, String> {
        let (default, path) = match self {
            Self::Tavily => ("https://api.tavily.com/search", Some("search")),
            Self::SerpApi => ("https://serpapi.com/search.json", Some("search.json")),
            Self::AliyunIqs => ("https://cloud-iqs.aliyuncs.com/search/unified", None),
        };
        let mut url = Url::parse(if base.is_empty() { default } else { base })
            .map_err(|_| "搜索引擎地址无效")?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err("搜索引擎地址需使用 HTTP(S) 且无凭据或片段".into());
        }
        if let Some(suffix) = path {
            let path = url.path().trim_end_matches('/');
            let path = if path.ends_with(suffix) {
                path.to_owned()
            } else {
                format!("{path}/{suffix}")
            };
            url.set_path(&path);
        }
        Ok(url)
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Hit {
    title: Option<String>,
    url: Option<String>,
    link: Option<String>,
    content: Option<String>,
    snippet: Option<String>,
    summary: Option<String>,
    main_text: Option<String>,
    markdown_text: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Response {
    results: Option<Vec<Hit>>,
    organic_results: Option<Vec<Hit>>,
    #[serde(rename = "pageItems")]
    page_items: Option<Vec<Hit>>,
    error: Option<Value>,
}

pub(super) async fn search(
    engine: &Engine,
    key: &str,
    query: &str,
    limit: i64,
) -> Result<Value, String> {
    let query = query.trim();
    if query.is_empty() || query.chars().count() > 2048 {
        return Err("请填写不超过 2048 个字符的搜索关键词".into());
    }
    if key.is_empty() {
        return Err("这个引擎还没配 Key".into());
    }
    let provider = Provider::parse(&engine.provider)?;
    let mut endpoint = provider.endpoint(&engine.base_url)?;
    let limit = if limit <= 0 {
        5
    } else {
        limit.min(10) as usize
    };
    let http = CLIENT
        .get_or_init(|| {
            crate::http_client::builder()
                .timeout(Duration::from_secs(20))
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .build()
        })
        .as_ref()
        .map_err(|_| "无法初始化搜索网络连接")?;
    let mut secret = key;
    let request = match provider {
        Provider::Tavily => http.post(endpoint).json(&json!({
            "api_key":key,"query":query,"max_results":limit,"search_depth":"basic","include_answer":false
        })),
        Provider::SerpApi => {
            let retained = endpoint.query_pairs()
                .filter(|(name, _)| !matches!(name.as_ref(), "q" | "api_key" | "num"))
                .map(|(name, value)| (name.into_owned(), value.into_owned())).collect::<Vec<_>>();
            let default_engine = !retained.iter().any(|(name, value)| name == "engine" && !value.is_empty());
            {
                let mut pairs = endpoint.query_pairs_mut();
                pairs.clear().extend_pairs(retained.iter().filter(|(name, _)| !default_engine || name != "engine"));
                if default_engine {
                    pairs.append_pair("engine", "google");
                }
                pairs.append_pair("q", query).append_pair("api_key", key).append_pair("num", &limit.to_string());
            }
            http.get(endpoint)
        }
        Provider::AliyunIqs => {
            if let Some((kind, token)) = key.split_once(' ')
                && kind.eq_ignore_ascii_case("Bearer")
            {
                secret = token.trim();
            }
            let mut auth = HeaderValue::from_str(&format!("Bearer {secret}")).map_err(|_| "阿里云 IQS Key 无效")?;
            auth.set_sensitive(true);
            http.post(endpoint).header(AUTHORIZATION, auth).json(&json!({
                "query":query,"engineType":"LiteAdvanced",
                "contents":{"mainText":true,"markdownText":false,"summary":false,"rerankScore":true},
                "advancedParams":{"numResults":limit}
            }))
        }
    };
    let mut response = request
        .header(ACCEPT, "application/json")
        .send()
        .await
        .map_err(|error| {
            if error.is_timeout() {
                "搜索引擎请求超时"
            } else {
                "无法连接搜索引擎"
            }
        })?;
    if !response.status().is_success() {
        return Err(format!("搜索引擎返回 HTTP {}", response.status().as_u16()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "读取搜索引擎响应失败")? {
        if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err("搜索引擎响应超过大小限制".into());
        }
        body.extend_from_slice(&chunk);
    }
    let response: Response = serde_json::from_slice(&body).map_err(|_| "搜索引擎响应格式无效")?;
    if response.error.is_some() {
        return Err("搜索引擎未能完成请求，请检查配置及服务额度".into());
    }
    let hits = match provider {
        Provider::Tavily => response.results,
        Provider::SerpApi => response.organic_results,
        Provider::AliyunIqs => response.page_items,
    };
    let filter = |value: &str| value.trim().replace(secret, "[已隐藏]");
    let results: Vec<_> = hits.into_iter().flatten().filter_map(|item| {
        let raw = item.url.or(item.link)?;
        let raw = raw.trim();
        if raw.contains(secret) {
            return None;
        }
        let url = Url::parse(raw).ok()?;
        if !matches!(url.scheme(), "http" | "https") || !url.has_host()
            || !url.username().is_empty() || url.password().is_some()
            || url.query_pairs().any(|(_, value)| value.contains(secret))
        {
            return None;
        }
        let snippet = [item.snippet, item.summary, item.content, item.main_text, item.markdown_text]
            .into_iter().flatten().find(|text| !text.trim().is_empty());
        let snippet = filter(snippet.as_deref().unwrap_or(""));
        let mut chars = snippet.chars();
        let mut shortened: String = chars.by_ref().take(4000).collect();
        if chars.next().is_some() {
            shortened.push_str("...[truncated]");
        }
        Some(json!({"title":filter(item.title.as_deref().unwrap_or("")),"url":raw,"snippet":shortened}))
    }).take(limit).collect();
    Ok(json!({"provider":engine.provider,"query":query,"results":results}))
}
