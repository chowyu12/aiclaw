mod media;
mod transport;

use super::{
    BUNDLES, ERROR, Key, NOT_FOUND, Store, Values, account_for, accounts, create_account, lookup,
    persist_plugin, resolve, settings,
};
use base64::prelude::*;
use image::ImageEncoder;
use reqwest::{Client, Url};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::sync::Mutex;

const RELAY: &str = "https://ilinkai.weixin.qq.com";
const LIFETIME: Duration = Duration::from_secs(300);
const EXPIRED: &str = "微信登录二维码已过期";
const PROTOCOL_ERROR: &str = "微信中继返回的数据无效";

#[derive(Default)]
pub(super) struct Logins(Mutex<BTreeMap<String, Arc<Attempt>>>);

struct Attempt {
    owner: String,
    connection: String,
    expires: Instant,
    state: Mutex<LoginState>,
}

enum LoginState {
    Fetching,
    Pending(String),
    Saved(String),
    Expired,
}

#[derive(Deserialize)]
struct QrResponse {
    qrcode: String,
    qrcode_img_content: String,
}

#[derive(Deserialize)]
struct StatusResponse {
    status: String,
    #[serde(default)]
    bot_token: String,
    #[serde(default)]
    ilink_bot_id: String,
    #[serde(default)]
    baseurl: String,
    #[serde(default)]
    ilink_user_id: String,
}

impl Store {
    pub(crate) async fn wechat_login(&self, method: &str, params: Value) -> Result<Value, String> {
        let client = crate::http_client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .build()
            .map_err(|_| "无法初始化微信连接")?;
        self.wechat_login_at(&client, RELAY, method, &params).await
    }

    async fn wechat_login_at(
        &self,
        client: &Client,
        relay: &str,
        method: &str,
        params: &Value,
    ) -> Result<Value, String> {
        let owner = params["uuid"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or(NOT_FOUND)?;
        let connection = params["connectionId"].as_str().unwrap_or_default();
        match method {
            "wechat/loginStart" => {
                let db = self.open(false)?;
                let bundle = BUNDLES
                    .iter()
                    .find(|bundle| bundle.channel() == "wechat")
                    .ok_or(NOT_FOUND)?;
                let plugin = resolve(db.as_ref(), bundle)?;
                if plugin.uuid != owner {
                    return Err(NOT_FOUND.into());
                }
                if !connection.is_empty() {
                    account_for(db.as_ref().ok_or(NOT_FOUND)?, &plugin, connection)?;
                }
                drop(db);

                let token = uuid::Uuid::new_v4().simple().to_string();
                let attempt = Arc::new(Attempt {
                    owner: owner.into(),
                    connection: connection.into(),
                    expires: Instant::now() + LIFETIME,
                    state: Mutex::new(LoginState::Fetching),
                });
                {
                    let mut attempts = self.3.0.lock().await;
                    attempts.retain(|_, attempt| {
                        attempt.expires > Instant::now()
                            && (attempt.owner != owner || attempt.connection != connection)
                    });
                    if attempts.len() >= 16 {
                        return Err("同时进行的微信登录过多，请稍后重试".into());
                    }
                    attempts.insert(token.clone(), Arc::clone(&attempt));
                }
                let result = request_qr(client, relay).await;
                let mut state = attempt.state.lock().await;
                let mut attempts = self.3.0.lock().await;
                if !attempts.contains_key(&token) {
                    return Err(EXPIRED.into());
                }
                match result {
                    Ok((remote, image)) => {
                        *state = LoginState::Pending(remote);
                        Ok(json!({ "token": token, "image": image }))
                    }
                    Err(error) => {
                        attempts.remove(&token);
                        Err(error)
                    }
                }
            }
            "wechat/loginPoll" => {
                let token = params["token"].as_str().ok_or(EXPIRED)?;
                let attempt = self.3.0.lock().await.get(token).cloned().ok_or(EXPIRED)?;
                if attempt.owner != owner || attempt.connection != connection {
                    return Err(NOT_FOUND.into());
                }
                let mut state = attempt.state.lock().await;
                let remote = match &*state {
                    LoginState::Fetching => return Err(EXPIRED.into()),
                    LoginState::Saved(id) => return Ok(confirmed(id)),
                    LoginState::Expired => return Ok(json!({ "status": "expired" })),
                    LoginState::Pending(remote) => remote,
                };
                if attempt.expires <= Instant::now() {
                    *state = LoginState::Expired;
                    return Ok(json!({ "status": "expired" }));
                }
                let status: StatusResponse =
                    get(client, relay, "get_qrcode_status", ("qrcode", remote), 45).await?;
                let attempts = self.3.0.lock().await;
                if attempts
                    .get(token)
                    .is_none_or(|active| !Arc::ptr_eq(active, &attempt))
                {
                    return Err(EXPIRED.into());
                }
                let phase = status.status.trim().to_ascii_lowercase();
                if attempt.expires <= Instant::now() || phase == "expired" {
                    *state = LoginState::Expired;
                    return Ok(json!({ "status": "expired" }));
                }
                match phase.as_str() {
                    "wait" | "scaned" => Ok(json!({ "status": phase })),
                    "confirmed" => {
                        let id = self.save_wechat_login(owner, connection, &status)?;
                        let result = confirmed(&id);
                        *state = LoginState::Saved(id);
                        Ok(result)
                    }
                    _ => Err(PROTOCOL_ERROR.into()),
                }
            }
            _ => Err("未知微信登录操作".into()),
        }
    }

    fn save_wechat_login(
        &self,
        owner: &str,
        connection: &str,
        status: &StatusResponse,
    ) -> Result<String, String> {
        let bot_id = status.ilink_bot_id.trim();
        let bot_token = status.bot_token.trim();
        if bot_id.is_empty()
            || bot_id.chars().any(char::is_control)
            || bot_token.is_empty()
            || reqwest::header::HeaderValue::from_str(bot_token).is_err()
        {
            return Err(PROTOCOL_ERROR.into());
        }
        let base_url = if status.baseurl.trim().is_empty() {
            String::new()
        } else {
            relay_url(status.baseurl.trim())?.to_string()
        };
        self.write(|db| {
            let plugin = lookup(db, owner)?
                .filter(|plugin| plugin.bundle.channel() == "wechat")
                .ok_or(NOT_FOUND)?;
            persist_plugin(&self.0, db, &plugin)?;
            let fields = settings::definitions(&plugin.bundle.manifest)?;
            let mut target = if connection.is_empty() {
                None
            } else {
                Some(account_for(db, &plugin, connection)?)
            };
            for account in accounts(db, owner)? {
                let values =
                    Values::read_scope(db, owner, &account.uuid, &fields).map_err(|_| ERROR)?;
                if values.value(&self.0, "ilink_bot_id").as_deref() == Some(bot_id) {
                    if target
                        .as_ref()
                        .is_some_and(|target| target.uuid != account.uuid)
                    {
                        return Err("该微信号已绑定到另一个连接".into());
                    }
                    target = Some(account);
                    break;
                }
            }
            let target = match target {
                Some(target) => target,
                None => create_account(
                    db,
                    owner,
                    &format!("微信 {}", accounts(db, owner)?.len() + 1),
                )?,
            };
            let old = Values::read_scope(db, owner, &target.uuid, &fields).map_err(|_| ERROR)?;
            let previous_bot = old
                .value(&self.0, "ilink_bot_id")
                .filter(|id| !id.is_empty());
            if previous_bot.as_deref().is_some_and(|id| id != bot_id) {
                return Err("请扫描此连接原有微信号，或选择添加微信号".into());
            }
            let same_bot = previous_bot.is_some();
            for (key, value) in [
                ("bot_token", bot_token),
                ("ilink_bot_id", bot_id),
                ("base_url", &base_url),
                ("ilink_user_id", status.ilink_user_id.trim()),
            ] {
                if !value.is_empty() || !same_bot {
                    settings::write_scope(
                        &self.0,
                        db,
                        Key(owner, &target.uuid, key),
                        value,
                        &fields,
                        plugin.enabled,
                    )?;
                }
            }
            Ok(target.uuid)
        })
    }
}

fn confirmed(id: &str) -> Value {
    json!({ "status": "confirmed", "saved": true, "connectionId": id })
}

fn relay_url(raw: &str) -> Result<Url, String> {
    let url = Url::parse(raw).map_err(|_| PROTOCOL_ERROR)?;
    if url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host.ends_with(".weixin.qq.com"))
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
    {
        Ok(url)
    } else {
        Err("微信中继地址无效".into())
    }
}

async fn get<T: serde::de::DeserializeOwned>(
    client: &Client,
    relay: &str,
    endpoint: &str,
    query: (&str, &str),
    seconds: u64,
) -> Result<T, String> {
    let mut url =
        Url::parse(&format!("{relay}/ilink/bot/{endpoint}")).map_err(|_| PROTOCOL_ERROR)?;
    url.query_pairs_mut().append_pair(query.0, query.1);
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(seconds))
        .send()
        .await
        .map_err(|_| "无法连接微信中继，请检查网络后重试")?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!("微信中继返回 HTTP {}", response.status().as_u16()));
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| "读取微信中继响应失败")? {
        if body.len() + chunk.len() > 1024 * 1024 {
            return Err(PROTOCOL_ERROR.into());
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| PROTOCOL_ERROR.into())
}

async fn request_qr(client: &Client, relay: &str) -> Result<(String, String), String> {
    let qr: QrResponse = get(client, relay, "get_bot_qrcode", ("bot_type", "3"), 15).await?;
    let token = qr.qrcode.trim();
    if token.is_empty() || token.len() > 4096 {
        return Err(PROTOCOL_ERROR.into());
    }
    Ok((token.into(), qr_image(qr.qrcode_img_content.trim())?))
}

fn qr_image(payload: &str) -> Result<String, String> {
    if payload.trim().is_empty() || payload.len() > 4096 {
        return Err(PROTOCOL_ERROR.into());
    }
    let code = qrcode::QrCode::new(payload).map_err(|_| PROTOCOL_ERROR)?;
    let width = code.width();
    let scale = 320 / (width + 8);
    let side = ((width + 8) * scale) as u32;
    let pixels = image::GrayImage::from_fn(side, side, |x, y| {
        let x = (x as usize / scale).wrapping_sub(4);
        let y = (y as usize / scale).wrapping_sub(4);
        image::Luma([
            if x < width && y < width && code[(x, y)] == qrcode::Color::Dark {
                0
            } else {
                255
            },
        ])
    });
    let mut png = Vec::new();
    image::codecs::png::PngEncoder::new(&mut png)
        .write_image(pixels.as_raw(), side, side, image::ExtendedColorType::L8)
        .map_err(|_| "无法生成微信二维码")?;
    Ok(format!(
        "data:image/png;base64,{}",
        BASE64_STANDARD.encode(png)
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::TcpListener,
    };

    #[tokio::test]
    async fn login_pins_attempt_validates_relay_and_saves_once() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("aiclaw.db");
        let store = Store::new(path.clone());
        let owner = BUNDLES
            .iter()
            .find(|bundle| bundle.channel() == "wechat")
            .unwrap()
            .uuid;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let requests = [
                (
                    "/ilink/bot/get_bot_qrcode?bot_type=3",
                    json!({"qrcode":"remote+=/&", "qrcode_img_content":"https://example.test/login"}),
                ),
                (
                    "/ilink/bot/get_qrcode_status?qrcode=remote%2B%3D%2F%26",
                    json!({"status":"SCANED"}),
                ),
                (
                    "/ilink/bot/get_qrcode_status?qrcode=remote%2B%3D%2F%26",
                    json!({"status":"confirmed","bot_token":"fixture-token","ilink_bot_id":"first-bot","baseurl":"https://ilinkai.weixin.qq.com","ilink_user_id":"fixture-user"}),
                ),
                (
                    "/ilink/bot/get_bot_qrcode?bot_type=3",
                    json!({"qrcode":"restore", "qrcode_img_content":"https://example.test/reauth"}),
                ),
                (
                    "/ilink/bot/get_qrcode_status?qrcode=restore",
                    json!({"status":"confirmed","bot_token":"other-token","ilink_bot_id":"other-bot","baseurl":"https://ilinkai.weixin.qq.com"}),
                ),
            ];
            for (expected, response) in requests {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert_eq!(line.split_whitespace().nth(1), Some(expected));
                loop {
                    line.clear();
                    assert_ne!(stream.read_line(&mut line).await.unwrap(), 0);
                    if line == "\r\n" {
                        break;
                    }
                }
                let body = response.to_string();
                let data = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.get_mut().write_all(data.as_bytes()).await.unwrap();
            }
        });
        let client = Client::builder().no_proxy().build().unwrap();
        let start = json!({"uuid":owner});
        let qr = store
            .wechat_login_at(&client, &endpoint, "wechat/loginStart", &start)
            .await
            .unwrap();
        assert_ne!(qr["token"], "remote+=/&");
        let png = BASE64_STANDARD
            .decode(
                qr["image"]
                    .as_str()
                    .unwrap()
                    .strip_prefix("data:image/png;base64,")
                    .unwrap(),
            )
            .unwrap();
        let qr = qr["token"].clone();
        let pixels = image::load_from_memory(&png).unwrap().into_luma8();
        assert_eq!(pixels.get_pixel(0, 0).0, [255]);
        assert!(pixels.pixels().any(|pixel| pixel.0 == [0]));
        assert!(!path.exists());

        let wrong_target = json!({"uuid":owner,"connectionId":"another-connection","token":qr});
        assert_eq!(
            store
                .wechat_login_at(&client, &endpoint, "wechat/loginPoll", &wrong_target)
                .await
                .unwrap_err(),
            NOT_FOUND
        );
        let poll = json!({"uuid":owner,"token":qr});
        assert_eq!(
            store
                .wechat_login_at(&client, &endpoint, "wechat/loginPoll", &poll)
                .await
                .unwrap()["status"],
            "scaned"
        );
        assert!(!path.exists());
        let saved = store
            .wechat_login_at(&client, &endpoint, "wechat/loginPoll", &poll)
            .await
            .unwrap();
        let id = saved["connectionId"].as_str().unwrap();
        assert_eq!(saved["saved"], true);
        assert_eq!(
            store
                .wechat_login_at(&client, &endpoint, "wechat/loginPoll", &poll)
                .await
                .unwrap(),
            saved
        );

        let reauth = json!({"uuid":owner,"connectionId":id});
        let qr = store
            .wechat_login_at(&client, &endpoint, "wechat/loginStart", &reauth)
            .await
            .unwrap();
        let poll = json!({"uuid":owner,"connectionId":id,"token":qr["token"]});
        assert!(
            store
                .wechat_login_at(&client, &endpoint, "wechat/loginPoll", &poll)
                .await
                .is_err()
        );
        let db = store.open(false).unwrap().unwrap();
        let (raw, secret): (String, bool) = db.query_row(
            "SELECT value,secret FROM plugin_configs WHERE connection_id=?1 AND key='bot_token'",
            [id], |row| Ok((row.get(0)?, row.get(1)?)),
        ).unwrap();
        assert!(secret);
        assert!(!raw.contains("fixture-token"));
        let fields =
            settings::definitions(&lookup(&db, owner).unwrap().unwrap().bundle.manifest).unwrap();
        let stored = Values::read_scope(&db, owner, id, &fields).unwrap();
        assert_eq!(
            stored.value(&path, "bot_token").as_deref(),
            Some("fixture-token")
        );
        assert_eq!(accounts(&db, owner).unwrap().len(), 1);
        assert!(relay_url("https://ilinkai.weixin.qq.com").is_ok());
        assert!(relay_url("https://ilinkai.weixin.qq.com.example.test").is_err());
        assert!(relay_url("https://user@ilinkai.weixin.qq.com").is_err());
        server.await.unwrap();
    }
}
