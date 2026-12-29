use std::{
    fs::{File, OpenOptions},
    path::Path,
    time::Duration,
};

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use ring::{
    rand::{SecureRandom, SystemRandom},
    signature,
};
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use tokio::{net::TcpListener, time::timeout};
use url::Url;

use crate::{credentials, oauth_loopback};

pub(super) const RESOURCE: &str = "https://api.openai.com/v1";
const ISSUER: &str = "https://auth.openai.com";
const TOKEN_URL: &str = "https://auth.openai.com/api/accounts/oauth/token";
const PLAN_SCOPE: &str = "chatgpt.tokens.use.direct";
const CALLBACK_PATH: &str = "/auth/callback";

#[derive(Serialize, Deserialize)]
pub(super) struct Account {
    pub(super) client_id: String,
    pub(super) subject: String,
    pub(super) label: String,
    id_token: String,
    pub(super) access_token: String,
    refresh_token: String,
    expires_at: i64,
}

fn host_id(path: &Path) -> Result<String, String> {
    let operation = || -> rusqlite::Result<String> {
        let db = Connection::open(path)?;
        db.busy_timeout(Duration::from_secs(5))?;
        db.execute_batch("CREATE TABLE IF NOT EXISTS provider_login_host (slot INTEGER PRIMARY KEY, id TEXT NOT NULL);")?;
        db.execute(
            "INSERT OR IGNORE INTO provider_login_host VALUES(1, ?1)",
            [format!("urn:uuid:{}", uuid::Uuid::new_v4())],
        )?;
        db.query_row(
            "SELECT id FROM provider_login_host WHERE slot=1",
            [],
            |row| row.get(0),
        )
    };
    operation().map_err(|_| "无法保存 ChatGPT 设备标识".into())
}

pub(super) async fn connect(
    path: &Path,
    existing: Option<&Account>,
    open_browser: impl FnOnce(&str) -> Result<(), String>,
) -> Result<Account, String> {
    let host = host_id(path)?;
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0))
        .await
        .map_err(|_| "无法启动 ChatGPT 登录回调")?;
    let port = listener
        .local_addr()
        .map_err(|_| "无法读取登录回调端口")?
        .port();
    let redirect = Url::parse(&format!("http://127.0.0.1:{port}{CALLBACK_PATH}"))
        .map_err(|_| "登录回调地址无效")?;
    let state = random()?;
    let nonce = random()?;
    let verifier = random()?;
    let authorization = authorization_url(&host, &redirect, &state, &nonce, &verifier, existing)?;
    open_browser(authorization.as_str())?;
    let http = http_client()?;
    timeout(Duration::from_secs(300), async {
        loop {
            let (mut stream, _) = listener
                .accept()
                .await
                .map_err(|_| "无法接收 ChatGPT 登录回调")?;
            let parsed = timeout(
                Duration::from_secs(3),
                oauth_loopback::read_fields(
                    &mut stream,
                    &redirect,
                    &["state", "code", "error", "client_id"],
                ),
            )
            .await;
            let fields = match parsed {
                Ok(Ok(fields))
                    if fields.get("state").is_some_and(|value| {
                        bool::from(value.as_bytes().ct_eq(state.as_bytes()))
                    }) =>
                {
                    fields
                }
                _ => {
                    oauth_loopback::respond(
                        &mut stream,
                        "400 Bad Request",
                        "Invalid sign-in callback.",
                    )
                    .await;
                    continue;
                }
            };
            let result = async {
                if fields.contains_key("error") {
                    return Err("ChatGPT 授权未完成".into());
                }
                let code = fields
                    .get("code")
                    .filter(|value| !value.is_empty())
                    .ok_or("ChatGPT 未返回授权码")?;
                let supplied = fields.get("client_id").map(String::as_str);
                let client_id = match existing {
                    Some(account) if supplied.is_none_or(|value| value == account.client_id) => {
                        account.client_id.as_str()
                    }
                    None => supplied
                        .filter(|value| {
                            value.starts_with("oaiapp_")
                                && value.len() <= 256
                                && value.bytes().all(|byte| {
                                    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
                                })
                        })
                        .ok_or("ChatGPT 未返回有效的客户端标识")?,
                    _ => return Err("ChatGPT 登录与选中的账号注册不匹配".into()),
                };
                let tokens = token_request(
                    &http,
                    &[
                        ("grant_type", "authorization_code"),
                        ("client_id", client_id),
                        ("code", code),
                        ("code_verifier", &verifier),
                        ("redirect_uri", redirect.as_str()),
                        ("resource", RESOURCE),
                    ],
                )
                .await?;
                let id_token = field(&tokens, "id_token")?;
                let jwks = read_json(http.get(format!("{ISSUER}/.well-known/jwks.json"))).await?;
                let claims = validate_identity(&id_token, client_id, &nonce, &jwks)?;
                let subject = field(&claims, "sub")?;
                if existing.is_some_and(|account| account.subject != subject) {
                    return Err("登录的 ChatGPT 账号和当前渠道不一致".into());
                }
                let mut account = Account {
                    client_id: client_id.into(),
                    subject,
                    id_token,
                    label: claims["email"]
                        .as_str()
                        .filter(|email| !email.is_empty() && email.len() <= 254)
                        .unwrap_or("ChatGPT")
                        .into(),
                    access_token: String::new(),
                    refresh_token: String::new(),
                    expires_at: 0,
                };
                account.replace_tokens(&tokens, true)?;
                Ok(account)
            }
            .await;
            let (status, message) = if result.is_ok() {
                ("200 OK", "Sign-in completed. Return to AIClaw.")
            } else {
                (
                    "400 Bad Request",
                    "Sign-in could not be completed. Return to AIClaw.",
                )
            };
            oauth_loopback::respond(&mut stream, status, message).await;
            return result;
        }
    })
    .await
    .map_err(|_| "ChatGPT 登录超时".to_owned())?
}

fn authorization_url(
    host: &str,
    redirect: &Url,
    state: &str,
    nonce: &str,
    verifier: &str,
    existing: Option<&Account>,
) -> Result<Url, String> {
    let mut url = Url::parse(&format!("{ISSUER}/api/accounts/authorize"))
        .map_err(|_| "ChatGPT 登录地址无效")?;
    let mut query = url.query_pairs_mut();
    query.extend_pairs([
        (
            "client_id",
            existing
                .map(|account| account.client_id.as_str())
                .unwrap_or("dynamic_agent_client"),
        ),
        ("ext_agent_host_id", host),
        ("response_type", "code"),
        ("redirect_uri", redirect.as_str()),
        (
            "scope",
            "openid profile email offline_access resource.invoke chatgpt.tokens.use.direct",
        ),
        ("resource", RESOURCE),
        ("state", state),
        ("nonce", nonce),
        ("code_challenge_method", "S256"),
        (
            "code_challenge",
            &URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes())),
        ),
    ]);
    if let Some(account) = existing {
        if !account.id_token.is_empty() {
            query.append_pair("id_token_hint", &account.id_token);
        }
    } else {
        query.append_pair("agent_name_hint", "AIClaw");
    }
    drop(query);
    Ok(url)
}

pub(super) fn decode_account(path: &Path, encrypted: &str) -> Result<Account, String> {
    let plain = credentials::open_credential(path, encrypted)?;
    serde_json::from_str(&plain).map_err(|_| "请在模型服务中重新连接 ChatGPT".into())
}

impl Account {
    pub(super) fn connected(&self) -> bool {
        !self.access_token.is_empty() && !self.refresh_token.is_empty()
    }

    fn replace_tokens(&mut self, response: &Value, initial: bool) -> Result<(), String> {
        if (initial || response.get("scope").is_some())
            && !response["scope"].as_str().is_some_and(|scope| {
                scope
                    .split_ascii_whitespace()
                    .any(|value| value == PLAN_SCOPE)
            })
        {
            return Err("ChatGPT 账号未授予使用订阅模型的权限".into());
        }
        let access = field(response, "access_token")?;
        let expiry = response["expires_in"]
            .as_i64()
            .filter(|seconds| (1..=31_536_000).contains(seconds))
            .ok_or("ChatGPT 未返回有效的令牌过期时间")?;
        let refresh = field(response, "refresh_token")?;
        self.access_token = access;
        self.refresh_token = refresh;
        self.expires_at = chrono::Utc::now().timestamp() + expiry;
        Ok(())
    }

    fn needs_refresh(&self, rejected: Option<&str>) -> bool {
        self.expires_at <= chrono::Utc::now().timestamp() + 60
            || rejected == Some(self.access_token.as_str())
    }

    async fn refresh_if_needed(&mut self, rejected: Option<&str>) -> Result<bool, String> {
        if !self.needs_refresh(rejected) {
            return Ok(false);
        }
        let response = token_request(
            &http_client()?,
            &[
                ("grant_type", "refresh_token"),
                ("client_id", &self.client_id),
                ("refresh_token", &self.refresh_token),
                ("resource", RESOURCE),
            ],
        )
        .await?;
        self.replace_tokens(&response, false)?;
        Ok(true)
    }
}

fn validate_identity(
    token: &str,
    client_id: &str,
    nonce: &str,
    jwks: &Value,
) -> Result<Value, String> {
    let invalid = || "ChatGPT 身份验证失败，请重新登录".to_owned();
    let mut parts = token.split('.');
    let header_segment = parts.next().ok_or_else(invalid)?;
    let claims_segment = parts.next().ok_or_else(invalid)?;
    let signed = token.rsplit_once('.').ok_or_else(invalid)?.0;
    let signature = URL_SAFE_NO_PAD
        .decode(parts.next().ok_or_else(invalid)?)
        .map_err(|_| invalid())?;
    if parts.next().is_some() {
        return Err(invalid());
    }
    let decode = |part| -> Result<Value, String> {
        let bytes = URL_SAFE_NO_PAD.decode(part).map_err(|_| invalid())?;
        serde_json::from_slice(&bytes).map_err(|_| invalid())
    };
    let header = decode(header_segment)?;
    let kid = header["kid"]
        .as_str()
        .filter(|kid| !kid.is_empty())
        .ok_or_else(invalid)?;
    if header["alg"] != "RS256" {
        return Err(invalid());
    }
    let key = jwks["keys"]
        .as_array()
        .and_then(|keys| {
            keys.iter().find(|key| {
                key["kid"] == kid
                    && key["kty"] == "RSA"
                    && key["use"].as_str().is_none_or(|use_| use_ == "sig")
            })
        })
        .ok_or_else(invalid)?;
    let component = |name| {
        URL_SAFE_NO_PAD
            .decode(key[name].as_str().ok_or_else(invalid)?)
            .map_err(|_| invalid())
    };
    let modulus = component("n")?;
    let exponent = component("e")?;
    signature::RsaPublicKeyComponents {
        n: modulus.as_slice(),
        e: exponent.as_slice(),
    }
    .verify(
        &signature::RSA_PKCS1_2048_8192_SHA256,
        signed.as_bytes(),
        &signature,
    )
    .map_err(|_| invalid())?;
    let claims = decode(claims_segment)?;
    let audience = &claims["aud"];
    let valid_audience = audience == client_id
        || audience.as_array().is_some_and(|entries| {
            entries.iter().any(|entry| entry == client_id)
                && (entries.len() == 1 || claims["azp"] == client_id)
        });
    if claims["iss"] != ISSUER
        || !valid_audience
        || !claims["nonce"]
            .as_str()
            .is_some_and(|value| bool::from(value.as_bytes().ct_eq(nonce.as_bytes())))
        || claims["exp"]
            .as_i64()
            .is_none_or(|exp| exp <= chrono::Utc::now().timestamp())
    {
        return Err(invalid());
    }
    Ok(claims)
}

fn http_client() -> Result<reqwest::Client, String> {
    crate::http_client::builder()
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|_| "无法初始化 ChatGPT 授权连接".into())
}

async fn token_request(http: &reqwest::Client, fields: &[(&str, &str)]) -> Result<Value, String> {
    let body = url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(fields)
        .finish();
    read_json(
        http.post(TOKEN_URL)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body),
    )
    .await
}

async fn read_json(request: reqwest::RequestBuilder) -> Result<Value, String> {
    let mut response = request
        .send()
        .await
        .map_err(|_| "无法连接 ChatGPT 授权服务")?;
    let status = response.status();
    let mut payload = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "无法读取 ChatGPT 授权结果")?
    {
        if payload.len() + chunk.len() > 256 * 1024 {
            return Err("ChatGPT 授权结果过大".into());
        }
        payload.extend_from_slice(&chunk);
    }
    if !status.is_success() {
        return Err(authorization_error(status, &payload));
    }
    serde_json::from_slice(&payload).map_err(|_| "ChatGPT 授权结果格式无效".into())
}

fn authorization_error(status: reqwest::StatusCode, payload: &[u8]) -> String {
    if matches!(status.as_u16(), 400 | 401)
        && serde_json::from_slice::<Value>(payload).is_ok_and(|v| v["error"] == "invalid_grant")
    {
        return "ChatGPT 授权已失效，请在「模型服务」中重新连接 ChatGPT。".into();
    }
    format!("ChatGPT 授权服务返回 HTTP {}", status.as_u16())
}

fn field(value: &Value, name: &str) -> Result<String, String> {
    value[name]
        .as_str()
        .filter(|field| !field.is_empty() && field.len() <= 24_576)
        .map(str::to_owned)
        .ok_or_else(|| "ChatGPT 授权结果缺少有效数据".into())
}

fn random() -> Result<String, String> {
    let mut bytes = [0; 32];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "无法生成授权随机数")?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

pub(crate) async fn connect_provider(
    path: &Path,
    params: &Value,
    open_browser: impl FnOnce(&str) -> Result<(), String>,
) -> Result<Value, String> {
    let id = params["providerId"].as_i64().filter(|id| *id > 0);
    let model = params["model"].as_str().unwrap_or_default().trim();
    if id.is_none()
        && (model.is_empty()
            || model.len() > 160
            || !model.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b':')
            }))
    {
        return Err("请填写有效的 ChatGPT 模型 ID".into());
    }
    let original = id.map(|id| stored_account(path, id, false)).transpose()?;
    let previous = original
        .as_deref()
        .map(|stored| decode_account(path, stored))
        .transpose()?;
    let account = connect(path, previous.as_ref(), open_browser).await?;
    // Do not hold the lock while the user is in the browser. A late callback
    // must not undo a sign-out or a more recent sign-in.
    let _guard = lock_accounts(path).await?;
    if let (Some(id), Some(original)) = (id, original) {
        check_reconnect(path, id, &original)?;
    }
    let credential = serde_json::to_string(&account).map_err(|_| "无法保存 ChatGPT 凭据")?;
    let changes = if let Some(id) = id {
        serde_json::json!({"id":id,"type":"chatgpt-plan","baseUrl":RESOURCE,"apiProtocol":"responses","apiKey":credential})
    } else {
        serde_json::json!({"name":format!("ChatGPT · {}", account.label),"type":"chatgpt-plan",
            "baseUrl":RESOURCE,"apiProtocol":"responses","apiKey":credential,"models":[model]})
    };
    super::mutations::save_account_provider(path, changes, id.is_some())
}

fn check_reconnect(path: &Path, id: i64, original: &str) -> Result<(), String> {
    if stored_account(path, id, false)? != original {
        return Err("ChatGPT 登录状态已变化，请重新连接".into());
    }
    Ok(())
}

pub(crate) fn retry_auth(status: reqwest::StatusCode, retried: bool) -> Result<bool, String> {
    if status != reqwest::StatusCode::UNAUTHORIZED {
        return Ok(false);
    }
    if retried {
        return Err("ChatGPT 授权已失效，请在「模型服务」中重新连接 ChatGPT。".into());
    }
    Ok(true)
}

async fn lock_accounts(path: &Path) -> Result<File, String> {
    let lock = path.with_file_name("chatgpt-accounts.lock");
    tokio::task::spawn_blocking(move || {
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(lock)
            .map_err(|_| "无法打开 ChatGPT 凭据锁")?;
        file.lock().map_err(|_| "无法锁定 ChatGPT 凭据")?;
        Ok(file)
    })
    .await
    .map_err(|_| "无法锁定 ChatGPT 凭据")?
}

// Under the account lock, only renew the rejected token if another request
// hasn't already rotated it. Never replay a failed stream or a transport error.
pub(crate) async fn access_for(
    path: &Path,
    id: i64,
    rejected: Option<&str>,
) -> Result<String, String> {
    let _refresh = lock_accounts(path).await?;
    let stored = stored_account(path, id, true)?;
    let mut account = decode_account(path, &stored)?;
    if !account.connected() {
        return Err("请在模型服务中连接 ChatGPT 账号".into());
    }
    if account.refresh_if_needed(rejected).await? {
        persist_account(path, id, &stored, &account)?;
    }
    Ok(account.access_token)
}

pub(crate) async fn disconnect_provider(path: &Path, id: i64) -> Result<Value, String> {
    let _refresh = lock_accounts(path).await?;
    let current = stored_account(path, id, false)?;
    let mut account = decode_account(path, &current)?;
    let revoked = if account.refresh_token.is_empty() {
        true
    } else if let Ok(http) = http_client() {
        let form = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("token", account.refresh_token.as_str()),
                ("token_type_hint", "refresh_token"),
                ("client_id", account.client_id.as_str()),
            ])
            .finish();
        http.post(format!("{ISSUER}/api/accounts/oauth/revoke"))
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(form)
            .send()
            .await
            .is_ok_and(|result| result.status().is_success())
    } else {
        false
    };
    account.id_token.clear();
    account.access_token.clear();
    account.refresh_token.clear();
    account.expires_at = 0;
    persist_account(path, id, &current, &account)?;
    Ok(serde_json::json!({"revoked":revoked}))
}

// A refresh may only replace the credential it used. Sign-out must also work
// for a disabled channel, without overwriting a concurrent re-login.
fn persist_account(path: &Path, id: i64, previous: &str, account: &Account) -> Result<(), String> {
    let record = serde_json::to_string(account).map_err(|_| "无法保存 ChatGPT 账号记录")?;
    let encrypted = credentials::seal_credential(path, &record, false)?;
    let mut db = super::mutations::open_write(path, false)?;
    let tx = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .map_err(|_| "无法写入 ChatGPT 登录状态")?;
    super::mutations::ensure_columns(&tx)?;
    let changed = tx
        .execute(
            "UPDATE providers SET api_key=?1, revision=COALESCE(revision,1)+1
             WHERE id=?2 AND type='chatgpt-plan' AND api_key=?3 AND (?4=0 OR enabled=1)",
            rusqlite::params![encrypted, id, previous, account.connected()],
        )
        .map_err(|_| "无法更新 ChatGPT 登录状态")?;
    if changed != 1 {
        return Err("ChatGPT 渠道已变化，请重试".into());
    }
    tx.commit().map_err(|_| "无法保存 ChatGPT 登录状态".into())
}

fn stored_account(path: &Path, id: i64, enabled: bool) -> Result<String, String> {
    super::open(path)?.query_row(
        "SELECT api_key FROM providers WHERE id=?1 AND type='chatgpt-plan' AND (?2=0 OR enabled=1)",
        rusqlite::params![id, enabled],
        |row| row.get(0),
    ).map_err(|_| "ChatGPT 渠道不存在、已停用或未登录".into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_retry_the_first_subscription_401() {
        use reqwest::StatusCode;
        assert!(retry_auth(StatusCode::UNAUTHORIZED, false).unwrap());
        assert!(
            retry_auth(StatusCode::UNAUTHORIZED, true)
                .unwrap_err()
                .contains("重新连接")
        );
        for status in [
            StatusCode::OK,
            StatusCode::FORBIDDEN,
            StatusCode::TOO_MANY_REQUESTS,
            StatusCode::BAD_GATEWAY,
        ] {
            assert!(!retry_auth(status, false).unwrap());
        }
    }

    #[test]
    fn invalid_grant_suggests_reconnection_without_echoing_response() {
        let body = br#"{"error":"invalid_grant","error_description":"private"}"#;
        let error = authorization_error(reqwest::StatusCode::BAD_REQUEST, body);
        assert!(error.contains("重新连接") && !error.contains("private"));
        assert_eq!(
            authorization_error(reqwest::StatusCode::BAD_GATEWAY, b"private"),
            "ChatGPT 授权服务返回 HTTP 502"
        );
    }

    #[tokio::test]
    async fn rotated_credentials_survive_reopen_and_stale_writes_are_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("app.db");
        let initial = serde_json::json!({
            "client_id":"fixture","subject":"account","label":"fixture","id_token":"id",
            "access_token":"old","refresh_token":"previous-token","expires_at":0
        });
        let provider = super::super::mutations::save_account_provider(
            &path,
            serde_json::json!({
                "name":"ChatGPT","type":"chatgpt-plan","baseUrl":RESOURCE,
                "apiProtocol":"responses","apiKey":initial.to_string(),"models":["fixture"]
            }),
            false,
        )
        .unwrap();
        let id = provider["id"].as_i64().unwrap();
        let old = stored_account(&path, id, true).unwrap();
        let mut account = decode_account(&path, &old).unwrap();
        account
            .replace_tokens(
                &serde_json::json!({
                    "access_token":"new-access","refresh_token":"new-refresh","expires_in":3600
                }),
                false,
            )
            .unwrap();
        persist_account(&path, id, &old, &account).unwrap();
        let rotated = stored_account(&path, id, true).unwrap();
        assert!(!rotated.contains("new-refresh"));
        assert_eq!(
            decode_account(&path, &rotated).unwrap().refresh_token,
            "new-refresh"
        );
        assert_eq!(access_for(&path, id, None).await.unwrap(), "new-access");
        assert!(account.needs_refresh(Some("new-access")));
        assert!(!account.needs_refresh(Some("old")));
        assert_eq!(
            access_for(&path, id, Some("old")).await.unwrap(),
            "new-access"
        );
        assert_eq!(stored_account(&path, id, true).unwrap(), rotated);
        assert!(persist_account(&path, id, &old, &account).is_err());

        super::super::mutations::update(Some(&path), serde_json::json!({"id":id,"enabled":false}))
            .unwrap();
        assert!(persist_account(&path, id, &rotated, &account).is_err());
        // Simulate an already revoked token so this test never calls the network.
        account.refresh_token.clear();
        persist_account(&path, id, &rotated, &account).unwrap();
        let pending_login = stored_account(&path, id, false).unwrap();
        check_reconnect(&path, id, &pending_login).unwrap();
        disconnect_provider(&path, id).await.unwrap();
        assert!(check_reconnect(&path, id, &pending_login).is_err());
        let cleared = decode_account(&path, &stored_account(&path, id, false).unwrap()).unwrap();
        assert!(cleared.id_token.is_empty() && cleared.access_token.is_empty());
        assert!(cleared.refresh_token.is_empty() && cleared.expires_at == 0);
    }

    #[test]
    fn validates_signed_identity_and_binds_it_to_the_attempt() {
        let jwks: Value = serde_json::from_str(r#"{"keys":[{"kty":"RSA","n":"tQKYEKz-4noeGVcVjmvusQ1vf2h9ZxafZ2JMa7DitpuRdkZRLmkF1YFvNUx8Vk3tnYCLdZmAbbmFSMFYNu9nZIjFpGbYidsjUoE1k7sV_izTUvnlfee5e3aMfXq7x4fVY2UkL-qSJ7j599RQBkshK0zM3XwDbYh7PE0vs5gPOMEoAmSx0WijSFlpRAGH9ATEe2yR4z-adbBtD410kypNkOWtHCeFTuJPVNZY0_IZ28KY6zKrEbO5lq9IAQFRgJyR9WpduIxf4jXgdSavqAiO3iaKrQ5E8VLRlJpxGwuau5PHvpC5UpnWKqQs0akW6fk4XkxJ49deA_0S_KuREplGAw","e":"AQAB","kid":"fixture","use":"sig"}]}"#).unwrap();
        let token = "eyJhbGciOiJSUzI1NiIsImtpZCI6ImZpeHR1cmUifQ.eyJpc3MiOiJodHRwczovL2F1dGgub3BlbmFpLmNvbSIsImF1ZCI6Im9haWFwcF9maXh0dXJlIiwibm9uY2UiOiJmaXh0dXJlLW5vbmNlIiwiZXhwIjo0MTAyNDQ0ODAwLCJzdWIiOiJmaXh0dXJlLWFjY291bnQifQ.kF3C8oU5hL9sp8BwFArHmGRqU4koH1XBsH46tHMDgEL0Av459-K7R-nHuV-gjHBKdaQCSd5J4CMkxO2CuIWVne-NfrwRE9pLGrDpPtKlagYnT3gdx9RtD0v2owcH0j-adFoZdNAm8nCLDYWJnN-dwJJPykvs-wdocD_Zf0fnD2Kgu1UqjC40lVRhagQjHwgVOf-9GDYUYTW5Sa4XvBdBYDWGyzGvI6Tq9vdrA3DolqwktCng-CY4Ad9B_cdvk0QcH2itDdIt7LwJ647GJXyHhC5oAt4bAV5y9Zm5dc8Hq4QENOUFEq_ZWV3T_J7f0BXNCUB1yXvuAXAsmWDk2v3KWQ";
        let identity = validate_identity(token, "oaiapp_fixture", "fixture-nonce", &jwks).unwrap();
        assert_eq!(identity["sub"], "fixture-account");
        assert!(validate_identity(token, "oaiapp_other", "fixture-nonce", &jwks).is_err());
        assert!(validate_identity(token, "oaiapp_fixture", "different-nonce", &jwks).is_err());
        let mut parts: Vec<_> = token.split('.').map(str::to_owned).collect();
        parts[1] = URL_SAFE_NO_PAD.encode(br#"{"sub":"altered"}"#);
        assert!(
            validate_identity(&parts.join("."), "oaiapp_fixture", "fixture-nonce", &jwks).is_err()
        );
    }

    #[test]
    fn builds_an_authorization_request_for_the_installed_app() {
        let redirect = Url::parse("http://127.0.0.1:41592/auth/callback").unwrap();
        let url = authorization_url(
            "urn:uuid:fixture",
            &redirect,
            "state",
            "nonce",
            "verifier",
            None,
        )
        .unwrap();
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["client_id"], "dynamic_agent_client");
        assert_eq!(query["redirect_uri"], redirect.as_str());
        assert_eq!(query["agent_name_hint"], "AIClaw");
        assert_eq!(query["code_challenge_method"], "S256");
        assert_eq!(query["resource"], RESOURCE);
        assert!(
            query["scope"]
                .split_ascii_whitespace()
                .any(|part| part == PLAN_SCOPE)
        );
        assert!(!query.contains_key("code_verifier"));
    }
}
