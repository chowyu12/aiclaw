use std::{
    collections::{HashMap, HashSet},
    fs,
    io::{Read, Write},
    path::PathBuf,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::watch,
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::credentials::{open_credential, seal_credential};

mod flow;
pub(super) use flow::resource_key;

const CALLBACK_PATH: &str = "/oauth/callback";
const CALLBACK_TIMEOUT: Duration = Duration::from_secs(300);
const STORE_LIMIT: u64 = 4 * 1024 * 1024;
const NEEDS_LOGIN: &str = "请在 MCP 设置中登录此服务";

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub(super) struct Login {
    pub(super) url: String,
    client_id: String,
    client_secret: String,
    scope: String,
    redirect_port: u16,
}

#[derive(Clone, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
    resource: String,
    client_id: String,
    #[serde(default)]
    client_secret: String,
    token_endpoint: String,
    token_auth: String,
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default)]
    expires_at: i64,
}

#[derive(Clone)]
pub(super) struct Manager {
    path: Arc<PathBuf>,
    state: Arc<Mutex<State>>,
}

type Refresh = watch::Receiver<Option<Result<(), String>>>;

#[derive(Default)]
struct State {
    records: Option<HashMap<String, Record>>,
    attempts: HashMap<String, CancellationToken>,
    refreshes: HashMap<String, Refresh>,
    failures: HashMap<String, String>,
    rejected: HashSet<String>,
    closed: bool,
}

#[derive(Clone)]
pub(super) struct Bearer {
    manager: Manager,
    resource: String,
    token: String,
}

impl Bearer {
    pub(super) fn token(&self) -> &str {
        &self.token
    }

    pub(super) fn is_current(&self) -> bool {
        let state = self.manager.state.lock().unwrap();
        !state.closed
            && !state.rejected.contains(&self.resource)
            && state
                .records
                .as_ref()
                .and_then(|rows| rows.get(&self.resource))
                .is_some_and(|record| {
                    record.access_token == self.token
                        && (record.expires_at == 0 || record.expires_at > now())
                })
    }

    fn matches(&self, state: &State) -> bool {
        state
            .records
            .as_ref()
            .and_then(|rows| rows.get(&self.resource))
            .is_some_and(|record| record.access_token == self.token)
    }

    pub(super) fn reject(&self) {
        let mut state = self.manager.state.lock().unwrap();
        if self.matches(&state) {
            state.rejected.insert(self.resource.clone());
        }
    }
}

struct Attempt {
    manager: Manager,
    resource: String,
    cancel: CancellationToken,
}

impl Drop for Attempt {
    fn drop(&mut self) {
        let mut state = self.manager.state.lock().unwrap();
        if self.is_current(&state) {
            state.attempts.remove(&self.resource);
        }
    }
}

impl Attempt {
    fn is_current(&self, state: &State) -> bool {
        state
            .attempts
            .get(&self.resource)
            .is_some_and(|token| token == &self.cancel)
    }
}

impl Manager {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path: Arc::new(path),
            state: Arc::new(Mutex::new(State::default())),
        }
    }

    fn load(&self, state: &mut State) -> Result<(), String> {
        if state.records.is_some() {
            return Ok(());
        }
        let mut encoded = String::new();
        match fs::symlink_metadata(self.path.as_path()) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                state.records = Some(HashMap::new());
                return Ok(());
            }
            Ok(info) if info.is_file() && info.len() <= STORE_LIMIT => {}
            _ => return Err("无法读取 MCP OAuth 凭据".into()),
        }
        fs::File::open(self.path.as_path())
            .and_then(|file| file.take(STORE_LIMIT + 1).read_to_string(&mut encoded))
            .map_err(|_| "无法读取 MCP OAuth 凭据")?;
        let encoded = encoded.trim();
        if !encoded.starts_with("enc:v1:") || encoded.len() as u64 > STORE_LIMIT {
            return Err("MCP OAuth 凭据格式无效".into());
        }
        let plain =
            open_credential(self.path.as_path(), encoded).map_err(|_| "无法解密 MCP OAuth 凭据")?;
        state.records = Some(serde_json::from_str(&plain).map_err(|_| "MCP OAuth 凭据格式无效")?);
        Ok(())
    }

    fn persist(&self, state: &mut State, rows: HashMap<String, Record>) -> Result<(), String> {
        let parent = self.path.parent().ok_or("MCP OAuth 凭据路径无效")?;
        fs::create_dir_all(parent).map_err(|_| "无法创建 MCP OAuth 凭据目录")?;
        let plain = serde_json::to_string(&rows).map_err(|_| "无法编码 MCP OAuth 凭据")?;
        let encoded = seal_credential(self.path.as_path(), &plain, true)
            .map_err(|_| "无法加密 MCP OAuth 凭据")?;
        if encoded.len() as u64 > STORE_LIMIT {
            return Err("MCP OAuth 凭据超过大小限制".into());
        }
        let mut file =
            tempfile::NamedTempFile::new_in(parent).map_err(|_| "无法创建 MCP OAuth 凭据文件")?;
        file.write_all(encoded.as_bytes())
            .and_then(|_| file.as_file().sync_all())
            .map_err(|_| "无法写入 MCP OAuth 凭据")?;
        file.persist(self.path.as_path())
            .map_err(|_| "无法保存 MCP OAuth 凭据")?;
        state.records = Some(rows);
        Ok(())
    }

    pub(super) fn status(&self, url: &str) -> Result<Value, String> {
        let resource = resource_key(url)?;
        let mut state = self.state.lock().unwrap();
        self.load(&mut state)?;
        let record = state.records.as_ref().and_then(|rows| rows.get(&resource));
        let (status, error) = if state.attempts.contains_key(&resource) {
            ("authorizing", None)
        } else if let Some(error) = state.failures.get(&resource) {
            ("needs_login", Some(error))
        } else if let Some(record) = record.filter(|record| !record.access_token.is_empty()) {
            if state.rejected.contains(&resource)
                || record.expires_at != 0 && record.expires_at <= now()
            {
                ("expired", None)
            } else {
                ("connected", None)
            }
        } else {
            ("needs_login", None)
        };
        Ok(
            json!({"state":status,"error":error,"expiresAt":record.map(|record| record.expires_at).filter(|expiry| *expiry != 0)}),
        )
    }

    pub(super) async fn begin(&self, input: Login) -> Result<Value, String> {
        let resource = resource_key(&input.url)?;
        let attempt = {
            let mut state = self.state.lock().unwrap();
            self.load(&mut state)?;
            if state.closed || state.attempts.contains_key(&resource) {
                return Err("此 MCP 服务已有授权正在进行".into());
            }
            let cancel = CancellationToken::new();
            state.attempts.insert(resource.clone(), cancel.clone());
            Attempt {
                manager: self.clone(),
                resource,
                cancel,
            }
        };
        let http = flow::http_client()?;
        let (listener, authorization) = tokio::select! {
            _ = attempt.cancel.cancelled() => return Err("MCP OAuth 登录已取消".into()),
            prepared = async {
                let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, input.redirect_port)).await
                    .map_err(|_| "无法打开本机 OAuth 回调端口")?;
                let address = listener.local_addr().map_err(|_| "无法读取 OAuth 回调端口")?;
                let redirect = Url::parse(&format!("http://{address}{CALLBACK_PATH}")).map_err(|_| "OAuth 回调地址无效")?;
                let grant = flow::prepare(&http, input, &attempt.resource, redirect).await?;
                Ok::<_, String>((listener, grant))
            } => prepared?,
        };
        let browser_url = authorization.url.to_string();
        tokio::spawn(async move {
            tokio::select! {
                _ = attempt.cancel.cancelled() => {}
                result = timeout(CALLBACK_TIMEOUT, receive_callback(&attempt, listener, authorization, http)) => {
                    if result.is_err() {
                        let _ = attempt.manager.complete(&attempt, Err("OAuth 授权回调超时".into()));
                    }
                }
            }
        });
        Ok(json!({"state":"authorizing","authorizationUrl":browser_url}))
    }

    fn complete(&self, attempt: &Attempt, result: Result<Record, String>) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if state.closed || !attempt.is_current(&state) {
            return Err("MCP OAuth 登录已取消".into());
        }
        let resource = &attempt.resource;
        let result = result.and_then(|record| {
            let mut rows = state.records.as_ref().unwrap().clone();
            rows.insert(resource.clone(), record);
            self.persist(&mut state, rows)
        });
        match &result {
            Ok(()) => {
                state.refreshes.remove(resource);
                state.failures.remove(resource);
                state.rejected.remove(resource);
            }
            Err(error) => {
                state.failures.insert(resource.clone(), error.clone());
            }
        }
        result
    }

    pub(super) fn cancel(&self, url: &str) {
        if let Ok(resource) = resource_key(url)
            && let Some(cancel) = self.state.lock().unwrap().attempts.remove(&resource)
        {
            cancel.cancel();
        }
    }

    pub(super) fn logout(&self, url: &str) -> Result<Value, String> {
        let resource = resource_key(url)?;
        let mut state = self.state.lock().unwrap();
        self.load(&mut state)?;
        let mut rows = state.records.as_ref().unwrap().clone();
        if rows.remove(&resource).is_some() {
            self.persist(&mut state, rows)?;
        }
        if let Some(cancel) = state.attempts.remove(&resource) {
            cancel.cancel();
        }
        state.refreshes.remove(&resource);
        state.rejected.remove(&resource);
        state.failures.remove(&resource);
        Ok(json!({"disconnected":true}))
    }

    pub(super) fn shutdown(&self) {
        let mut state = self.state.lock().unwrap();
        state.closed = true;
        for (_, cancel) in state.attempts.drain() {
            cancel.cancel();
        }
        state.refreshes.clear();
    }

    pub(super) async fn bearer(&self, url: &str) -> Result<Bearer, String> {
        let resource = resource_key(url)?;
        let mut refreshed = false;
        loop {
            let mut refresh = {
                let mut state = self.state.lock().unwrap();
                self.load(&mut state)?;
                let record = state
                    .records
                    .as_ref()
                    .and_then(|rows| rows.get(&resource))
                    .filter(|_| !state.closed)
                    .ok_or(NEEDS_LOGIN)?;
                let rejected = state.rejected.contains(&resource);
                let valid = !rejected
                    && !record.access_token.is_empty()
                    && (record.expires_at == 0 || record.expires_at > now());
                if valid
                    && (refreshed
                        || record.refresh_token.is_empty()
                        || record.expires_at == 0
                        || record.expires_at > now() + 30)
                {
                    return Ok(Bearer {
                        manager: self.clone(),
                        resource,
                        token: record.access_token.clone(),
                    });
                }
                if refreshed || record.refresh_token.is_empty() {
                    return Err(NEEDS_LOGIN.into());
                }
                if let Some(error) = state.failures.get(&resource) {
                    if valid {
                        return Ok(Bearer {
                            manager: self.clone(),
                            resource,
                            token: record.access_token.clone(),
                        });
                    }
                    return Err(error.clone());
                }
                if let Some(refresh) = state.refreshes.get(&resource) {
                    refresh.clone()
                } else {
                    let record = record.clone();
                    let (sender, receiver) = watch::channel(None);
                    state.refreshes.insert(resource.clone(), receiver.clone());
                    let manager = self.clone();
                    let key = resource.clone();
                    tokio::spawn(async move {
                        let result = match flow::http_client() {
                            Ok(http) => flow::refresh(&http, record).await,
                            Err(error) => Err(error),
                        };
                        let result = manager.save_refresh(&key, &sender, result);
                        let _ = sender.send(Some(result));
                    });
                    receiver
                }
            };
            refresh
                .wait_for(Option::is_some)
                .await
                .map_err(|_| "MCP OAuth 刷新已取消")?;
            refreshed = true;
        }
    }

    fn save_refresh(
        &self,
        resource: &str,
        sender: &watch::Sender<Option<Result<(), String>>>,
        result: Result<Record, String>,
    ) -> Result<(), String> {
        let mut state = self.state.lock().unwrap();
        if !state
            .refreshes
            .get(resource)
            .is_some_and(|receiver| receiver.same_channel(&sender.subscribe()))
        {
            return Err("MCP OAuth 授权已更改".into());
        }
        state.refreshes.remove(resource);
        let result = result.and_then(|record| {
            let mut rows = state.records.as_ref().unwrap().clone();
            rows.insert(resource.to_owned(), record);
            self.persist(&mut state, rows)
        });
        if let Err(error) = &result {
            state.failures.insert(resource.to_owned(), error.clone());
        } else {
            state.rejected.remove(resource);
        }
        result
    }
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

async fn receive_callback(
    attempt: &Attempt,
    listener: TcpListener,
    grant: flow::Authorization,
    http: reqwest::Client,
) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            let _ = attempt
                .manager
                .complete(attempt, Err("无法接收 OAuth 回调".into()));
            return;
        };
        let result = timeout(Duration::from_secs(3), read_callback(&mut stream, &grant)).await;
        let Ok(Ok(code)) = result else {
            respond(&mut stream, "400 Bad Request", "Invalid OAuth callback.").await;
            continue;
        };
        let result = match code {
            Some(code) => flow::authorization_code(&http, grant, &code).await,
            None => Err("用户取消了 MCP OAuth 授权".into()),
        };
        let result = attempt.manager.complete(attempt, result);
        let (status, message) = if result.is_ok() {
            (
                "200 OK",
                "Authorization received. You can close this tab and return to AIClaw.",
            )
        } else {
            (
                "400 Bad Request",
                "Authorization failed. Return to AIClaw to try again.",
            )
        };
        respond(&mut stream, status, message).await;
        return;
    }
}

async fn read_callback(
    stream: &mut TcpStream,
    grant: &flow::Authorization,
) -> Result<Option<String>, ()> {
    let mut bytes = Vec::new();
    let mut buffer = [0; 1024];
    while !bytes.windows(4).any(|part| part == b"\r\n\r\n") {
        let count = stream.read(&mut buffer).await.map_err(|_| ())?;
        if count == 0 || bytes.len() + count > 16 * 1024 {
            return Err(());
        }
        bytes.extend_from_slice(&buffer[..count]);
    }
    let mut headers = [httparse::EMPTY_HEADER; 32];
    let mut request = httparse::Request::new(&mut headers);
    if !matches!(request.parse(&bytes), Ok(httparse::Status::Complete(_)))
        || request.method != Some("GET")
    {
        return Err(());
    }
    let expected_host = format!(
        "127.0.0.1:{}",
        grant.redirect.port_or_known_default().ok_or(())?
    );
    let hosts = request
        .headers
        .iter()
        .filter(|header| header.name.eq_ignore_ascii_case("host"))
        .map(|header| header.value)
        .collect::<Vec<_>>();
    if hosts != [expected_host.as_bytes()] {
        return Err(());
    }
    let path = request.path.ok_or(())?;
    if path.split_once('?').map(|(path, _)| path) != Some(CALLBACK_PATH) {
        return Err(());
    }
    let uri = grant.redirect.join(path).map_err(|_| ())?;
    let mut fields = HashMap::new();
    for (key, value) in uri.query_pairs() {
        if matches!(key.as_ref(), "state" | "code" | "error" | "iss")
            && fields
                .insert(key.into_owned(), value.into_owned())
                .is_some()
        {
            return Err(());
        }
    }
    let state = fields.get("state").ok_or(())?;
    if !bool::from(state.as_bytes().ct_eq(grant.state.as_bytes()))
        || !flow::valid_callback_issuer(grant, fields.get("iss").map(String::as_str))
    {
        return Err(());
    }
    match (fields.remove("code"), fields.remove("error")) {
        (Some(code), None) if !code.is_empty() => Ok(Some(code)),
        (None, Some(error)) if !error.is_empty() => Ok(None),
        _ => Err(()),
    }
}

async fn respond(stream: &mut TcpStream, status: &str, message: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nCache-Control: no-store\r\nContent-Security-Policy: default-src 'none'\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{message}",
        message.len(),
    );
    let _ = timeout(
        Duration::from_secs(1),
        stream.write_all(response.as_bytes()),
    )
    .await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_credentials_written_by_go() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mcp-oauth.enc");
        // Generated by the Go secrets.Cipher.Seal with the fixture key.
        let ciphertext = concat!(
            "enc:v1:zUP8VPQB3aKZlW09A8MBDiu/rX62n/WIx+REmi8dUkdGtNx7y/xDHoQtBlbdffE8RRopp0dWNqzpCrIEKdWqfukqk",
            "Q4dHAxTpJ+ZXTPeTYpPAgWfRO6vsNIkta862BpvrGlOIthb2k5RRJKm4OgZjf6F9moEuWeqLTt7oR1fUi58Z4tyKQxyCC/FNZbry1",
            "/GjD4QRTB9esKac38te1y3vgsl+BxMlfO9iRzwnO60EfhUJDH6UR2W3RwawIqY+uWTEFm0v+cI/TaCiq94UqVHKCba89YrnxPcz",
            "CJXROOleaGpFEzFUVZRuOziNe7cJQsdVvp1IuZvim4vPrP3bhIWd1z8",
        );
        fs::write(dir.path().join("secret.key"), "04".repeat(32)).unwrap();
        fs::write(&path, ciphertext).unwrap();
        let manager = Manager::new(path.clone());
        let url = "https://fixture.example/mcp";
        assert_eq!(manager.status(url).unwrap()["state"], "connected");
        assert_eq!(fs::read_to_string(path).unwrap(), ciphertext);
        assert_eq!(manager.logout(url).unwrap()["disconnected"], true);
        assert_eq!(manager.status(url).unwrap()["state"], "needs_login");
    }
}
