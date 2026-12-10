use std::{collections::HashMap, net::IpAddr, time::Duration};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Method, Response, StatusCode, header::CONTENT_TYPE};
use ring::rand::{SecureRandom, SystemRandom};
use serde::Deserialize;
use serde_json::json;
use sha2::{Digest, Sha256};
use url::Url;

use super::{Login, Record, now};

const MAX_RESPONSE: usize = 1024 * 1024;
const NETWORK_TIMEOUT: Duration = Duration::from_secs(15);

pub(super) fn http_client() -> Result<Client, String> {
    crate::http_client::builder()
        .timeout(NETWORK_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .build()
        .map_err(|_| "无法初始化 OAuth HTTP 客户端".into())
}

fn safe_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw.trim()).map_err(|_| "OAuth 地址无效")?;
    let loopback = url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    });
    if !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || !(url.scheme() == "https" || url.scheme() == "http" && loopback)
    {
        return Err("OAuth 需要 HTTPS 地址，本机回环地址可用 HTTP".into());
    }
    Ok(url)
}

pub(in crate::mcp) fn resource_key(raw: &str) -> Result<String, String> {
    let url = safe_url(raw)?;
    if url.query().is_some() {
        return Err("OAuth 服务地址不能包含查询参数".into());
    }
    if url.path() == "/" {
        Ok(url.as_str().trim_end_matches('/').to_owned())
    } else {
        Ok(url.into())
    }
}

fn issuer_key(raw: &str) -> Result<String, String> {
    Ok(resource_key(raw)?.trim_end_matches('/').to_owned())
}

fn well_known(url: &Url, name: &str, append_suffix: bool) -> Url {
    let path = url.path().trim_end_matches('/');
    let route = if append_suffix {
        format!("{path}/.well-known/{name}")
    } else {
        format!("/.well-known/{name}{path}")
    };
    let mut output = url.clone();
    output.set_path(&route);
    output.set_query(None);
    output
}

#[derive(Deserialize)]
struct ProtectedResource {
    resource: String,
    authorization_servers: Vec<String>,
    #[serde(default)]
    scopes_supported: Vec<String>,
}

#[derive(Deserialize)]
struct AuthorizationServer {
    issuer: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    #[serde(default)]
    code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    token_endpoint_auth_methods_supported: Vec<String>,
    #[serde(default)]
    authorization_response_iss_parameter_supported: bool,
}

async fn json_response<T: serde::de::DeserializeOwned>(
    mut response: Response,
) -> Result<T, String> {
    let status = response.status();
    if !status.is_success() {
        return Err(format!("OAuth 服务返回 HTTP {}", status.as_u16()));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "无法读取 OAuth 响应")? {
        if bytes.len().saturating_add(chunk.len()) > MAX_RESPONSE {
            return Err("OAuth 响应超过大小限制".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| "OAuth 响应格式无效".into())
}

async fn request(http: &Client, method: Method, url: Url) -> Result<Response, String> {
    http.request(method, url)
        .send()
        .await
        .map_err(|_| "无法连接 OAuth 服务".into())
}

async fn discover(http: &Client, resource: &str) -> Result<(AuthorizationServer, String), String> {
    let resource_url = safe_url(resource)?;
    // Only an authentication challenge may supply a metadata URL or a scope.
    let mut params = HashMap::new();
    if let Ok(response) = request(http, Method::GET, resource_url.clone()).await
        && matches!(
            response.status(),
            StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN
        )
    {
        params = challenge_params(response.headers());
    }
    let metadata = if let Some(url) = params.get("resource_metadata") {
        request(http, Method::GET, safe_url(url)?).await?
    } else {
        let path = well_known(&resource_url, "oauth-protected-resource", false);
        let response = request(http, Method::GET, path).await?;
        if response.status() == StatusCode::NOT_FOUND && resource_url.path() != "/" {
            let mut origin = resource_url.clone();
            origin.set_path("/");
            request(
                http,
                Method::GET,
                well_known(&origin, "oauth-protected-resource", false),
            )
            .await?
        } else {
            response
        }
    };
    let protected: ProtectedResource = json_response(metadata).await?;
    if resource_key(&protected.resource)? != resource {
        return Err("OAuth 元数据与该 MCP 服务地址不匹配".into());
    }
    let issuer = protected
        .authorization_servers
        .first()
        .ok_or("MCP 服务未提供授权服务器")?;
    let issuer = safe_url(&issuer_key(issuer)?)?;
    let response = request(
        http,
        Method::GET,
        well_known(&issuer, "oauth-authorization-server", false),
    )
    .await?;
    let response = if response.status() == StatusCode::NOT_FOUND {
        request(
            http,
            Method::GET,
            well_known(&issuer, "openid-configuration", true),
        )
        .await?
    } else {
        response
    };
    let metadata: AuthorizationServer = json_response(response).await?;
    if issuer_key(&metadata.issuer)? != issuer_key(issuer.as_str())? {
        return Err("OAuth 授权服务器的签发者与元数据不匹配".into());
    }
    safe_url(&metadata.authorization_endpoint)?;
    safe_url(&metadata.token_endpoint)?;
    if !metadata
        .code_challenge_methods_supported
        .iter()
        .any(|method| method == "S256")
    {
        return Err("OAuth 授权服务器未声明支持 PKCE S256".into());
    }
    let scope = params
        .remove("scope")
        .unwrap_or_else(|| protected.scopes_supported.join(" "));
    Ok((metadata, scope))
}

fn challenge_params(headers: &reqwest::header::HeaderMap) -> HashMap<String, String> {
    let pattern = regex::Regex::new(r#"(?i)(?:^|,)[ \t]*((?:resource_metadata)|(?:scope))[ \t]*=[ \t]*(?:"([^"\\]*)"|([^, \t]+))"#).expect("valid OAuth challenge pattern");
    for header in headers.get_all(reqwest::header::WWW_AUTHENTICATE) {
        let Ok(header) = header.to_str() else {
            continue;
        };
        let Some((scheme, rest)) = header.split_once(' ') else {
            continue;
        };
        if !scheme.eq_ignore_ascii_case("bearer") {
            continue;
        }
        return pattern
            .captures_iter(rest)
            .filter_map(|capture| {
                let key = capture.get(1)?.as_str().to_ascii_lowercase();
                let value = capture
                    .get(2)
                    .or_else(|| capture.get(3))?
                    .as_str()
                    .to_owned();
                Some((key, value))
            })
            .collect();
    }
    HashMap::new()
}

pub(super) struct Authorization {
    pub(super) url: Url,
    pub(super) state: String,
    pub(super) verifier: String,
    pub(super) redirect: Url,
    pub(super) expected_issuer: String,
    pub(super) require_issuer: bool,
    pub(super) record: Record,
}

pub(super) async fn prepare(
    http: &Client,
    input: Login,
    resource: &str,
    redirect: Url,
) -> Result<Authorization, String> {
    let (metadata, default_scope) = discover(http, resource).await?;
    let mut client_id = input.client_id.trim().to_owned();
    let mut secret = input.client_secret;
    let mut registered_auth = None;
    if client_id.is_empty() {
        if !secret.is_empty() {
            return Err("配置客户端密钥时需要填写客户端 ID".into());
        }
        let endpoint = metadata
            .registration_endpoint
            .as_deref()
            .ok_or("此 OAuth 服务需要预注册的客户端 ID")?;
        let response = http
            .post(safe_url(endpoint)?)
            .json(&json!({
                "client_name":"AIClaw","redirect_uris":[redirect.as_str()],
                "grant_types":["authorization_code","refresh_token"],"response_types":["code"],
                "token_endpoint_auth_method":"none"
            }))
            .send()
            .await
            .map_err(|_| "无法动态注册 OAuth 客户端")?;
        #[derive(Deserialize)]
        struct Registered {
            client_id: String,
            #[serde(default)]
            client_secret: String,
            token_endpoint_auth_method: Option<String>,
        }
        let registered: Registered = json_response(response).await?;
        client_id = registered.client_id;
        secret = registered.client_secret;
        registered_auth = registered.token_endpoint_auth_method;
    }
    if client_id.trim().is_empty() {
        return Err("OAuth 服务未返回客户端 ID".into());
    }
    let token_auth = match registered_auth.as_deref() {
        Some("none") => "none",
        Some(method @ ("client_secret_post" | "client_secret_basic")) if !secret.is_empty() => {
            method
        }
        Some(_) => return Err("OAuth 客户端鉴权方式不受支持".into()),
        None if secret.is_empty() => "none",
        None if metadata
            .token_endpoint_auth_methods_supported
            .iter()
            .any(|method| method == "client_secret_post") =>
        {
            "client_secret_post"
        }
        None => "client_secret_basic",
    }
    .to_owned();
    let state = nonce()?;
    let verifier = nonce()?;
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    let mut url = safe_url(&metadata.authorization_endpoint)?;
    let reserved = [
        "response_type",
        "client_id",
        "redirect_uri",
        "state",
        "code_challenge",
        "code_challenge_method",
        "resource",
        "scope",
    ];
    let retained = url
        .query_pairs()
        .filter(|(key, _)| !reserved.contains(&key.as_ref()))
        .map(|(key, value)| (key.into_owned(), value.into_owned()))
        .collect::<Vec<_>>();
    {
        let mut query = url.query_pairs_mut();
        query
            .clear()
            .extend_pairs(retained)
            .append_pair("response_type", "code")
            .append_pair("client_id", &client_id)
            .append_pair("redirect_uri", redirect.as_str())
            .append_pair("state", &state)
            .append_pair("code_challenge", &challenge)
            .append_pair("code_challenge_method", "S256")
            .append_pair("resource", resource);
        let scope = if input.scope.trim().is_empty() {
            default_scope.as_str()
        } else {
            input.scope.trim()
        };
        if !scope.is_empty() {
            query.append_pair("scope", scope);
        }
    }
    Ok(Authorization {
        url,
        state,
        verifier,
        redirect,
        expected_issuer: issuer_key(&metadata.issuer)?,
        require_issuer: metadata.authorization_response_iss_parameter_supported,
        record: Record {
            resource: resource.to_owned(),
            client_id,
            client_secret: secret,
            token_auth,
            token_endpoint: metadata.token_endpoint,
            access_token: String::new(),
            refresh_token: String::new(),
            expires_at: 0,
        },
    })
}

fn nonce() -> Result<String, String> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "无法生成 OAuth 随机值")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub(super) fn valid_callback_issuer(auth: &Authorization, issuer: Option<&str>) -> bool {
    match issuer {
        None => !auth.require_issuer,
        Some(issuer) => issuer_key(issuer).is_ok_and(|value| value == auth.expected_issuer),
    }
}

pub(super) async fn authorization_code(
    http: &Client,
    mut auth: Authorization,
    code: &str,
) -> Result<Record, String> {
    exchange(
        http,
        &mut auth.record,
        &[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", auth.redirect.as_str()),
            ("code_verifier", &auth.verifier),
        ],
    )
    .await?;
    Ok(auth.record)
}

pub(super) async fn refresh(http: &Client, mut record: Record) -> Result<Record, String> {
    let refresh = record.refresh_token.clone();
    exchange(
        http,
        &mut record,
        &[("grant_type", "refresh_token"), ("refresh_token", &refresh)],
    )
    .await?;
    Ok(record)
}

async fn exchange(
    http: &Client,
    record: &mut Record,
    params: &[(&str, &str)],
) -> Result<(), String> {
    let endpoint = safe_url(&record.token_endpoint)?;
    let mut fields = params.to_vec();
    fields.push(("resource", &record.resource));
    let mut request = http.post(endpoint);
    match record.token_auth.as_str() {
        "none" => fields.push(("client_id", &record.client_id)),
        "client_secret_post" => fields.extend([
            ("client_id", record.client_id.as_str()),
            ("client_secret", record.client_secret.as_str()),
        ]),
        "client_secret_basic" => {
            let encode = |raw: &str| {
                url::form_urlencoded::byte_serialize(raw.as_bytes()).collect::<String>()
            };
            request = request.basic_auth(
                encode(&record.client_id),
                Some(encode(&record.client_secret)),
            );
        }
        _ => return Err("OAuth 客户端鉴权方式不受支持".into()),
    }
    let request_body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();
    let response = request
        .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(request_body)
        .send()
        .await
        .map_err(|_| "无法连接 OAuth 令牌端点")?;
    #[derive(Deserialize)]
    struct Token {
        access_token: String,
        token_type: String,
        refresh_token: Option<String>,
        expires_in: Option<i64>,
    }
    let token: Token = json_response(response).await?;
    let lifetime = token.expires_in.unwrap_or(0);
    if !token.token_type.eq_ignore_ascii_case("bearer")
        || token.access_token.trim().is_empty()
        || reqwest::header::HeaderValue::from_str(&token.access_token).is_err()
        || lifetime < 0
    {
        return Err("OAuth 服务未返回有效的 Bearer 令牌".into());
    }
    record.access_token = token.access_token;
    if let Some(refresh) = token.refresh_token.filter(|token| !token.is_empty()) {
        record.refresh_token = refresh;
    }
    record.expires_at = if lifetime > 0 {
        now().saturating_add(lifetime)
    } else {
        0
    };
    Ok(())
}
