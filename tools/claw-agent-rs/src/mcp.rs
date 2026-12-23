use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use aho_corasick::{AhoCorasick, MatchKind};
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::{
    ClientHandler, ServiceExt,
    model::{
        CallToolRequestParams, CallToolResponse, CallToolResult, CancelTaskParams, ClientConfig,
        GetTaskParams, PaginatedRequestParams, ProtocolVersion, TASKS_EXTENSION_ID, Task,
        TaskPayload, Tool,
    },
    service::{NotificationContext, RoleClient, RunningService, ServiceError},
    transport::{
        TokioChildProcess,
        streamable_http_client::{
            StreamableHttpClientTransport, StreamableHttpClientTransportConfig,
        },
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::time::timeout;

mod mobile;
mod oauth;
mod reuse;
use reuse::{Binding, Fingerprint, Pool, Slot};

const MAX_CONFIG_BYTES: usize = 512 * 1024;
const MAX_SERVERS: usize = 64;
const MAX_TOOLS_PER_SERVER: usize = 128;
const MAX_TOOL_BYTES: usize = 4 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const CALL_TIMEOUT: Duration = Duration::from_secs(120);
const TASK_TIMEOUT: Duration = Duration::from_secs(3600);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(3);

const TOOL_CATALOG_TTL: Duration = Duration::from_secs(120);
const TOOL_REFRESH_BACKOFF: Duration = Duration::from_secs(10);

type Client = RunningService<RoleClient, CatalogClient>;

struct CatalogClient {
    info: ClientConfig,
    generation: AtomicU64,
}

impl ClientHandler for CatalogClient {
    fn get_info(&self) -> ClientConfig {
        self.info.clone()
    }

    async fn on_tool_list_changed(&self, _context: NotificationContext<RoleClient>) {
        self.generation.fetch_add(1, Ordering::AcqRel);
    }
}

struct Catalog {
    tools: Vec<Tool>,
    generation: u64,
    fetched_at: Instant,
    retry_after: Option<(u64, Instant)>,
}

#[derive(Clone)]
pub(crate) struct Config {
    path: PathBuf,
    cli: bool,
    mobile: Option<mobile::Mobile>,
    plugin_db: Option<PathBuf>,
    writer: Arc<Mutex<()>>,
    pool: Arc<Mutex<Pool>>,
    oauth: oauth::Manager,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Server {
    id: String,
    label: String,
    transport: Transport,
    enabled: bool,
    #[serde(default)]
    url: String,
    #[serde(default)]
    headers: HashMap<String, String>,
    #[serde(default)]
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: HashMap<String, String>,
    #[serde(default)]
    oauth: bool,
    #[serde(default)]
    mobile_connection: Option<String>,
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Transport {
    Stdio,
    Http,
}

impl Config {
    pub(crate) fn new(path: PathBuf, oauth_path: PathBuf) -> Self {
        Self {
            path,
            cli: false,
            mobile: None,
            plugin_db: None,
            oauth: oauth::Manager::new(oauth_path),
            writer: Arc::new(Mutex::new(())),
            pool: Arc::new(Mutex::new(Pool::default())),
        }
    }

    pub(crate) fn with_plugins(mut self, db: Option<PathBuf>) -> Self {
        self.plugin_db = db;
        self
    }

    fn desktop_rows(&self) -> (Vec<Value>, BTreeMap<String, String>) {
        let (mut rows, mut errors) = match self.read() {
            Ok(rows) => (rows, BTreeMap::new()),
            Err(error) => (Vec::new(), BTreeMap::from([("MCP".into(), error)])),
        };
        if let Some(db) = &self.plugin_db {
            match crate::desktop_plugins::Installed::read(db) {
                Ok(plugins) => rows.extend(plugins.mcp),
                Err(error) => {
                    errors.insert("插件 MCP".into(), error);
                }
            }
        }
        (rows, errors)
    }

    fn reconcile(&self) {
        let (rows, _) = self.desktop_rows();
        let (configured, _) = enabled_servers(&rows);
        self.pool.lock().unwrap().reconcile(
            configured
                .iter()
                .map(|(server, fingerprint)| (server.id.as_str(), *fingerprint)),
        );
    }

    pub(crate) fn toggle_plugin(
        &self,
        db: &Path,
        uuid: &str,
        enabled: bool,
    ) -> Result<bool, String> {
        let _writer = self.writer.lock().map_err(|_| "无法更新插件 MCP")?;
        let changed = crate::desktop_plugins::toggle(db, uuid, enabled)?;
        if changed {
            self.reconcile();
        }
        Ok(changed)
    }

    pub(crate) fn remove_plugin(&self, db: &Path, uuid: &str) -> Result<(), String> {
        let _writer = self.writer.lock().map_err(|_| "无法更新插件 MCP")?;
        let result = crate::desktop_plugins::remove(db, uuid);
        self.reconcile();
        result
    }

    pub(crate) fn cli(path: PathBuf, oauth_path: PathBuf) -> Self {
        Self {
            cli: true,
            ..Self::new(path, oauth_path)
        }
    }

    pub(crate) fn read(&self) -> Result<Vec<Value>, String> {
        let info = match fs::symlink_metadata(&self.path) {
            Ok(info) => info,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err("无法读取 MCP 服务配置".into()),
        };
        if !info.is_file() || info.len() > MAX_CONFIG_BYTES as u64 {
            return Err("MCP 服务配置文件无效".into());
        }
        let mut bytes = Vec::new();
        fs::File::open(&self.path)
            .and_then(|file| {
                file.take(MAX_CONFIG_BYTES as u64 + 1)
                    .read_to_end(&mut bytes)
            })
            .map_err(|_| "无法读取 MCP 服务配置")?;
        if bytes.len() > MAX_CONFIG_BYTES {
            return Err("MCP 服务配置太大".into());
        }
        if self.cli {
            let config: Value = serde_json::from_slice(&bytes).map_err(|_| "CLI 配置格式无效")?;
            let Some(servers) = config
                .get("mcpServers")
                .filter(|servers| !servers.is_null())
            else {
                return Ok(Vec::new());
            };
            let servers = servers.as_object().ok_or("MCP 服务配置格式无效")?;
            if servers.len() > MAX_SERVERS {
                return Err("MCP 服务数量超出限制".into());
            }
            return servers
                .iter()
                .map(|(name, server)| {
                    let mut row = server.as_object().cloned().ok_or("MCP 服务配置格式无效")?;
                    let transport = if server["url"]
                        .as_str()
                        .is_some_and(|value| !value.is_empty())
                    {
                        "http"
                    } else {
                        "stdio"
                    };
                    row.insert("id".into(), json!(name));
                    row.insert("label".into(), json!(name));
                    row.insert("transport".into(), json!(transport));
                    row.entry("enabled").or_insert(json!(true));
                    Ok(Value::Object(row))
                })
                .collect();
        }
        serde_json::from_slice(&bytes).map_err(|_| "MCP 服务配置格式无效".into())
    }

    pub(crate) fn write(&self, rows: &Value) -> Result<Value, String> {
        let _writer = self.writer.lock().map_err(|_| "无法保存 MCP 服务配置")?;
        self.write_locked(rows)
    }

    fn write_locked(&self, rows: &Value) -> Result<Value, String> {
        let rows = rows
            .as_array()
            .filter(|rows| rows.len() <= MAX_SERVERS)
            .ok_or("MCP 服务列表无效")?;
        let serialized = serde_json::to_vec_pretty(rows).map_err(|_| "MCP 服务配置格式无效")?;
        if serialized.len() >= MAX_CONFIG_BYTES {
            return Err("MCP 服务配置太大".into());
        }
        let mut ids = HashSet::new();
        for row in rows {
            let server = Server::parse(row)?;
            if !ids.insert(server.id) {
                return Err("MCP 服务 ID 重复".into());
            }
        }
        let parent = self.path.parent().ok_or("MCP 服务配置路径无效")?;
        fs::create_dir_all(parent).map_err(|_| "无法创建 MCP 服务配置目录")?;
        let mut temp =
            tempfile::NamedTempFile::new_in(parent).map_err(|_| "无法打开 MCP 服务配置")?;
        temp.write_all(&serialized)
            .and_then(|_| temp.write_all(b"\n"))
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|_| "无法写入 MCP 服务配置")?;
        temp.persist(&self.path)
            .map_err(|_| "无法保存 MCP 服务配置")?;
        if self.mobile.is_none() {
            self.reconcile();
        } else {
            let (configured, _) = enabled_servers(rows);
            self.pool.lock().unwrap().reconcile(
                configured
                    .iter()
                    .map(|(server, fingerprint)| (server.id.as_str(), *fingerprint)),
            );
        }
        Ok(json!(rows))
    }

    pub(crate) fn edit_card_server(
        &self,
        id: &str,
        existing: Option<&Value>,
        replacement: Option<Value>,
        active: impl FnOnce() -> Result<(), String>,
    ) -> Result<(), String> {
        let _writer = self.writer.lock().map_err(|_| "无法保存 MCP 服务配置")?;
        let mut rows = self.read()?;
        active()?;
        let index = rows.iter().position(|row| row["id"] == id);
        if index.map(|index| &rows[index]) != existing {
            return Err("MCP 服务配置已更改，请重新打开配置卡片".into());
        }
        if let Some(candidate) = replacement.as_ref().filter(|row| row["enabled"] == true) {
            let server = Server::parse(candidate)?;
            if rows.iter().any(|row| {
                row["id"] != id && row["enabled"] == true
                    && Server::parse(row).is_ok_and(|other| other.name() == server.name())
            }) {
                return Err("已有同名的 MCP 服务处于启用状态".into());
            }
        }
        match (index, replacement) {
            (Some(index), Some(server)) => rows[index] = server,
            (None, Some(server)) => rows.push(server),
            (Some(index), None) => { rows.remove(index); }
            (None, None) => return Err("找不到 MCP 服务".into()),
        }
        self.write_locked(&json!(rows))?;
        Ok(())
    }

    pub(crate) fn close(&self, session: Option<&str>) {
        self.pool.lock().unwrap().close(session);
    }

    pub(crate) fn shutdown(&self) {
        self.oauth.shutdown();
        self.close(None);
    }

    pub(crate) async fn oauth_request(&self, method: &str, params: Value) -> Result<Value, String> {
        let url = params["url"].as_str().ok_or("缺少 MCP OAuth 服务地址")?;
        match method {
            "mcp/oauth/status" => self.oauth.status(url),
            "mcp/oauth/logout" => self.oauth.logout(url),
            "mcp/oauth/login" => {
                let resource = oauth::resource_key(url)?;
                let configured = self.read()?.iter().any(|row| {
                    row["oauth"] == true
                        && row["transport"] == "http"
                        && row["url"]
                            .as_str()
                            .and_then(|url| oauth::resource_key(url).ok())
                            .as_ref()
                            == Some(&resource)
                });
                if !configured {
                    return Err("请先保存启用 OAuth 的 MCP 服务配置".into());
                }
                let input = serde_json::from_value(params).map_err(|_| "MCP OAuth 登录参数无效")?;
                self.oauth.begin(input).await
            }
            _ => Err("未知的 MCP OAuth 操作".into()),
        }
    }

    pub(crate) fn cancel_oauth(&self, url: &str) {
        self.oauth.cancel(url);
    }

    pub(crate) async fn probe(&self, id: &str) -> Value {
        let start = Instant::now();
        let result = async {
            let rows = self.read()?;
            let row = rows
                .iter()
                .find(|row| row["id"] == id)
                .ok_or("找不到 MCP 服务")?;
            self.probe_card_draft(row).await
        }
        .await;
        let duration = start.elapsed().as_millis();
        match result {
            Ok(tools) => json!({"ok":true,"durationMs":duration,"tools":tools}),
            Err(error) => json!({"ok":false,"durationMs":duration,"error":error}),
        }
    }

    pub(crate) async fn probe_card_draft(&self, row: &Value) -> Result<Vec<Value>, String> {
        let server = Server::parse(row)?;
        let connection = server.open(&self.oauth).await?;
        let (_, tools) = connection.catalog();
        let redactor = &connection.redactor;
        Ok(tools.iter().map(|tool| json!({
            "name":redactor.text(&tool.name),
            "description":tool.description.as_deref().map(|text| redactor.text(text)),
            "readOnly":read_only(tool)
        })).collect())
    }

    pub(crate) async fn mount(&self, session: &str, session_servers: &Value) -> Mounted {
        let (slots, status) = {
            // Serialize snapshot admission with config writes. No I/O to a server under this lock.
            let _writer = self.writer.lock().unwrap();
            let (rows, mut errors) = if let Some(mobile) = &self.mobile {
                mobile.rows(session_servers)
            } else {
                self.desktop_rows()
            };
            let (configured, status) = enabled_servers(&rows);
            errors.extend(status);
            let mut pool = self.pool.lock().unwrap();
            pool.reconcile_for(
                self.mobile.as_ref().map(|_| session),
                configured
                    .iter()
                    .map(|(server, fingerprint)| (server.id.as_str(), *fingerprint)),
            );
            (pool.slots(session, configured.into_iter()), errors)
        };
        let mut mounted = Mounted {
            status,
            ..Mounted::default()
        };
        let mut tasks = tokio::task::JoinSet::new();
        let permit = Arc::new(tokio::sync::Semaphore::new(8));
        let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
        for (server, slot) in slots {
            let permit = permit.clone();
            let oauth = self.oauth.clone();
            tasks.spawn(async move {
                let result = tokio::time::timeout_at(deadline, async {
                    let _permit = permit.acquire().await.map_err(|_| "MCP 启动已取消")?;
                    slot.acquire(&server, &oauth).await
                })
                .await
                .unwrap_or_else(|_| Err("MCP 启动超时".into()));
                (server, slot, result)
            });
        }
        while let Some(result) = tasks.join_next().await {
            let Ok((server, slot, result)) = result else {
                continue;
            };
            match result {
                Ok(connection) if !slot.is_retired() => mounted.add(server, slot, connection),
                Ok(_) => {}
                Err(error) => {
                    mounted.status.insert(server.name().into(), error);
                }
            }
        }
        mounted.refresh().await;
        mounted
    }
}

fn enabled_servers(rows: &[Value]) -> (Vec<(Server, Fingerprint)>, BTreeMap<String, String>) {
    let mut status = BTreeMap::new();
    let mut labels = HashSet::new();
    let mut ids = HashSet::new();
    let mut duplicate_labels = HashSet::new();
    let mut duplicate_ids = HashSet::new();
    let mut configured = Vec::new();
    for row in rows
        .iter()
        .filter(|row| row["enabled"] == true)
        .take(MAX_SERVERS)
    {
        match Server::parse(row) {
            Ok(server) if server.enabled => {
                if !labels.insert(server.name().to_owned()) {
                    duplicate_labels.insert(server.name().to_owned());
                }
                if !ids.insert(server.id.clone()) {
                    duplicate_ids.insert(server.id.clone());
                }
                let fingerprint = Sha256::digest(row.to_string().as_bytes()).into();
                configured.push((server, fingerprint));
            }
            Ok(_) => {}
            Err(error) => {
                status.insert(row["label"].as_str().unwrap_or("MCP").into(), error);
            }
        }
    }
    configured.retain(|(server, _)| {
        if duplicate_labels.contains(server.name()) || duplicate_ids.contains(&server.id) {
            status.insert(server.name().into(), "MCP 服务名称或 ID 重复".into());
            false
        } else {
            true
        }
    });
    (configured, status)
}

impl Server {
    fn parse(row: &Value) -> Result<Self, String> {
        let server: Self =
            serde_json::from_value(row.clone()).map_err(|_| "MCP 服务配置格式无效")?;
        if server.id.is_empty()
            || server.id.len() > 128
            || server.label.len() > 160
            || server.id.chars().any(char::is_control)
            || server.label.chars().any(char::is_control)
        {
            return Err("MCP 服务名称或 ID 无效".into());
        }
        Ok(server)
    }

    fn name(&self) -> &str {
        if self.label.trim().is_empty() {
            &self.id
        } else {
            self.label.trim()
        }
    }

    async fn open(&self, oauth: &oauth::Manager) -> Result<Connection, String> {
        timeout(CONNECT_TIMEOUT, async {
            let mut bearer = if self.oauth && matches!(self.transport, Transport::Http) {
                Some(oauth.bearer(&self.url).await?)
            } else {
                None
            };
            let (client, catalog) = match self.connect_and_list(bearer.as_ref()).await {
                Err(_) if bearer.as_ref().is_some_and(|token| !token.is_current()) => {
                    bearer = Some(oauth.bearer(&self.url).await?);
                    self.connect_and_list(bearer.as_ref()).await?
                }
                result => result?,
            };
            let redactor = self.redactor(bearer.as_ref())?;
            Ok(Connection::new(client, redactor, catalog, bearer))
        })
        .await
        .map_err(|_| "MCP 启动超时")?
    }

    async fn connect_and_list(
        &self,
        bearer: Option<&oauth::Bearer>,
    ) -> Result<(Client, Catalog), String> {
        let client = self.connect(bearer).await?;
        let generation = client.service().generation.load(Ordering::Acquire);
        let tools = if client
            .peer_info()
            .is_some_and(|info| info.capabilities.tools.is_none())
        {
            Vec::new()
        } else {
            list_tools(&client, bearer).await?
        };
        Ok((
            client,
            Catalog {
                tools,
                generation,
                fetched_at: Instant::now(),
                retry_after: None,
            },
        ))
    }

    async fn connect(&self, bearer: Option<&oauth::Bearer>) -> Result<Client, String> {
        // This client uses initialize. The SDK's newer stateless protocol needs server/discover.
        let mut info = ClientConfig::default().with_protocol_version(ProtocolVersion::V_2025_11_25);
        info.capabilities
            .extensions
            .get_or_insert_with(Default::default)
            .insert(TASKS_EXTENSION_ID.into(), Default::default());
        info.client_info.name = "AIClaw".into();
        let handler = CatalogClient {
            info,
            generation: AtomicU64::new(0),
        };
        match self.transport {
            Transport::Stdio => {
                if self.command.trim().is_empty() {
                    return Err("请填写 MCP 启动命令".into());
                }
                let mut command = tokio::process::Command::new(self.command.trim());
                command.args(&self.args).envs(&self.env);
                let (transport, _) = TokioChildProcess::builder(command)
                    .stderr(Stdio::null())
                    .max_line_length(MAX_TOOL_BYTES)
                    .spawn()
                    .map_err(|error| match error.kind() {
                        std::io::ErrorKind::NotFound => "找不到 MCP 启动命令",
                        std::io::ErrorKind::PermissionDenied => "没有权限启动 MCP 进程",
                        _ => "无法启动 MCP 进程",
                    })?;
                handler
                    .serve(transport)
                    .await
                    .map_err(|_| "MCP 进程握手失败".into())
            }
            Transport::Http => {
                let url = endpoint(&self.url)?;
                let mut headers = HashMap::new();
                for (name, value) in &self.headers {
                    let header = HeaderName::from_bytes(name.as_bytes())
                        .map_err(|_| "MCP 请求头名称无效")?;
                    if matches!(
                        header.as_str(),
                        "host"
                            | "connection"
                            | "content-length"
                            | "transfer-encoding"
                            | "content-type"
                            | "accept"
                            | "last-event-id"
                    ) || header.as_str().starts_with("mcp-")
                    {
                        return Err("MCP 协议请求头由客户端管理".into());
                    }
                    let mut value = HeaderValue::from_str(value).map_err(|_| "MCP 请求头值无效")?;
                    value.set_sensitive(true);
                    if headers.insert(header, value).is_some() {
                        return Err("MCP 请求头定义重复".into());
                    }
                }
                if let Some(bearer) = bearer {
                    let mut value = HeaderValue::from_str(&format!("Bearer {}", bearer.token()))
                        .map_err(|_| "MCP OAuth 令牌无效")?;
                    value.set_sensitive(true);
                    headers.insert(reqwest::header::AUTHORIZATION, value);
                }
                let client = crate::http_client::builder()
                    .redirect(reqwest::redirect::Policy::none())
                    .retry(reqwest::retry::never())
                    .connect_timeout(Duration::from_secs(8))
                    .build()
                    .map_err(|_| "无法初始化 MCP HTTP 客户端")?;
                let config = StreamableHttpClientTransportConfig::with_uri(url.as_str())
                    .custom_headers(headers)
                    .max_json_response_size(MAX_TOOL_BYTES)
                    .max_sse_event_size(MAX_TOOL_BYTES)
                    .max_error_response_size(0)
                    .reinit_on_expired_session(false);
                let transport = StreamableHttpClientTransport::with_client(client, config);
                handler.serve(transport).await.map_err(|error| {
                    if error.is_authorization_required() {
                        if let Some(bearer) = bearer {
                            bearer.reject();
                        }
                        "MCP 服务要求鉴权，请检查请求头或授权状态".into()
                    } else {
                        "MCP HTTP 握手失败，请检查连接地址和鉴权请求头".into()
                    }
                })
            }
        }
    }

    fn redactor(&self, bearer: Option<&oauth::Bearer>) -> Result<Redactor, String> {
        let mut secrets = vec![self.url.as_str().to_owned()];
        if let Ok(url) = url::Url::parse(&self.url) {
            secrets.extend(
                url.path()
                    .split('/')
                    .filter(|part| part.len() >= 12)
                    .map(str::to_owned),
            );
            secrets.extend(url.query_pairs().map(|(_, value)| value.into_owned()));
        }
        for value in self.headers.values().chain(self.env.values()) {
            secrets.push(value.clone());
            if let Some((scheme, token)) = value.split_once(' ')
                && (scheme.eq_ignore_ascii_case("bearer") || scheme.eq_ignore_ascii_case("basic"))
            {
                secrets.push(token.to_owned());
            }
        }
        secrets.retain(|value| value.trim().len() >= 4);
        if let Some(bearer) = bearer {
            secrets.push(bearer.token().to_owned());
        }
        secrets.sort_unstable();
        secrets.dedup();
        if secrets.is_empty() {
            return Ok(Redactor(None));
        }
        AhoCorasick::builder()
            .match_kind(MatchKind::LeftmostLongest)
            .build(secrets)
            .map(|matcher| Redactor(Some(matcher)))
            .map_err(|_| "无法初始化 MCP 凭据过滤".into())
    }
}

struct Redactor(Option<AhoCorasick>);

impl Redactor {
    fn text(&self, text: &str) -> String {
        self.0.as_ref().map_or_else(
            || text.into(),
            |matcher| {
                let mut result = String::new();
                matcher.replace_all_with(text, &mut result, |_, _, output| {
                    output.push_str("[REDACTED]");
                    true
                });
                result
            },
        )
    }

    fn value(&self, value: &mut Value) {
        match value {
            Value::String(text) => *text = self.text(text),
            Value::Array(items) => items.iter_mut().for_each(|item| self.value(item)),
            Value::Object(map) => {
                let old = std::mem::take(map);
                map.extend(old.into_iter().map(|(key, mut value)| {
                    self.value(&mut value);
                    (self.text(&key), value)
                }));
            }
            _ => {}
        }
    }
}

fn endpoint(value: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(value.trim()).map_err(|_| "MCP 连接地址无效")?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err("请输入没有内嵌用户名、密码或片段的 HTTP(S) 地址".into());
    }
    Ok(url)
}

async fn list_tools(client: &Client, bearer: Option<&oauth::Bearer>) -> Result<Vec<Tool>, String> {
    let mut cursor = None;
    let mut seen = HashSet::new();
    let mut names = HashSet::new();
    let mut tools = Vec::new();
    for _ in 0..16 {
        let params = cursor
            .take()
            .map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
        let page = client.list_tools(params).await.map_err(|error| {
            if error.is_authorization_required()
                && let Some(bearer) = bearer
            {
                bearer.reject();
            }
            "MCP 工具清单读取失败"
        })?;
        if tools.len() + page.tools.len() > MAX_TOOLS_PER_SERVER {
            return Err("MCP 工具清单超过数量限制".into());
        }
        for tool in page.tools {
            if !names.insert(tool.name.clone()) {
                return Err("MCP 服务返回了重名工具".into());
            }
            tools.push(tool);
        }
        cursor = page.next_cursor;
        let Some(next) = cursor.as_ref() else {
            return Ok(tools);
        };
        if !seen.insert(next.clone()) {
            break;
        }
    }
    Err("MCP 工具清单分页无效".into())
}

fn read_only(tool: &Tool) -> bool {
    tool.annotations
        .as_ref()
        .and_then(|annotations| annotations.read_only_hint)
        .unwrap_or(false)
}

#[derive(Default)]
pub(crate) struct Mounted {
    tools: BTreeMap<String, MountedTool>,
    bindings: BTreeMap<String, Binding>,
    pub(crate) status: BTreeMap<String, String>,
}

struct Connection {
    client: Client,
    redactor: Redactor,
    catalog: Mutex<Catalog>,
    bearer: Option<oauth::Bearer>,
}

pub(crate) struct MountedTool {
    connection: Arc<Connection>,
    slot: Arc<Slot>,
    server_id: String,
    label: String,
    generation: u64,
    spec: Tool,
}

impl Mounted {
    pub(crate) fn redact_command_output(&self, mut text: String) -> String {
        for binding in self.bindings.values() {
            text = binding.connection.redactor.text(&text);
        }
        text
    }

    fn add(&mut self, server: Server, slot: Arc<Slot>, connection: Arc<Connection>) {
        let binding = Binding {
            name: server.name().to_owned(),
            id: server.id,
            slot,
            connection,
        };
        self.add_tools(&binding);
        self.status.insert(binding.name.clone(), String::new());
        self.bindings.insert(binding.id.clone(), binding);
    }

    fn add_tools(&mut self, binding: &Binding) {
        let (generation, tools) = binding.connection.catalog();
        for spec in tools {
            let name = function_name(
                &binding.id,
                &binding.connection.redactor.text(&binding.name),
                &binding.connection.redactor.text(&spec.name),
                &spec.name,
            );
            self.tools.insert(
                name,
                MountedTool {
                    connection: binding.connection.clone(),
                    slot: binding.slot.clone(),
                    server_id: binding.id.clone(),
                    label: binding.name.clone(),
                    generation,
                    spec,
                },
            );
        }
    }

    fn update_catalogs(&mut self, outcomes: BTreeMap<String, Result<(), String>>) {
        for (id, result) in outcomes {
            let Some(binding) = self.bindings.remove(&id) else {
                continue;
            };
            if binding.slot.is_retired() || binding.connection.is_closed() || result.is_ok() {
                self.tools.retain(|_, tool| tool.server_id != id);
            }
            if binding.slot.is_retired() || binding.connection.is_closed() {
                self.status.insert(
                    binding.name,
                    result.err().unwrap_or_else(|| "MCP 连接已关闭".into()),
                );
                continue;
            }
            match result {
                Ok(()) => {
                    self.add_tools(&binding);
                    self.status.insert(binding.name.clone(), String::new());
                }
                Err(error) => {
                    self.status.insert(binding.name.clone(), error);
                }
            }
            self.bindings.insert(id, binding);
        }
    }

    pub(crate) fn definitions(&self) -> impl Iterator<Item = Value> + '_ {
        self.tools.iter().map(|(name, tool)| {
            let description = tool.redact(tool.spec.description.as_deref().unwrap_or_default());
            let mut parameters = json!(tool.spec.input_schema.as_ref());
            tool.connection.redactor.value(&mut parameters);
            json!({"name":name,"description":description,"parameters":parameters})
        })
    }

    pub(crate) fn get(&self, name: &str) -> Option<&MountedTool> {
        self.tools.get(name)
    }
}

impl Connection {
    fn generation(&self) -> u64 {
        self.client.service().generation.load(Ordering::Acquire)
    }

    fn needs_refresh(&self) -> bool {
        if self.is_closed() {
            return true;
        }
        if self
            .client
            .peer_info()
            .is_some_and(|info| info.capabilities.tools.is_none())
        {
            return false;
        }
        let catalog = self.catalog.lock().unwrap();
        let generation = self.generation();
        if catalog
            .retry_after
            .is_some_and(|(failed_generation, retry_at)| {
                failed_generation == generation && Instant::now() < retry_at
            })
        {
            return false;
        }
        catalog.generation != generation || catalog.fetched_at.elapsed() >= TOOL_CATALOG_TTL
    }

    async fn refresh(&self) -> Result<(), String> {
        if self.is_closed() {
            return Err("MCP 连接已关闭".into());
        }
        let generation = self.generation();
        // Leave the throttle in place when a stopped turn drops an in-progress list request.
        self.catalog.lock().unwrap().retry_after =
            Some((generation, Instant::now() + TOOL_REFRESH_BACKOFF));
        let tools = list_tools(&self.client, self.bearer.as_ref()).await?;
        *self.catalog.lock().unwrap() = Catalog {
            tools,
            generation,
            fetched_at: Instant::now(),
            retry_after: None,
        };
        Ok(())
    }
}

pub(crate) struct MountedOutput {
    pub(crate) text: String,
    pub(crate) complete: bool,
    pub(crate) failed: bool,
}

impl MountedOutput {
    fn bounded(mut text: String, failed: bool) -> Self {
        let complete = text.len() <= crate::tool_output::RETAINED_BYTES;
        if !complete {
            text.truncate(text.floor_char_boundary(crate::tool_output::RETAINED_BYTES));
        }
        Self {
            text,
            complete,
            failed,
        }
    }
}

impl MountedTool {
    pub(crate) fn usage_source(&self) -> String {
        format!("mcp:{}", self.redact(&self.label))
    }

    pub(crate) fn read_only(&self) -> bool {
        read_only(&self.spec)
    }

    pub(crate) fn parallel_read(&self) -> bool {
        self.read_only()
            && self
                .spec
                .annotations
                .as_ref()
                .and_then(|annotations| annotations.destructive_hint)
                != Some(true)
    }

    pub(crate) fn target(&self) -> String {
        format!(
            "{} · {}",
            self.redact(&self.label),
            self.redact(&self.spec.name)
        )
    }

    pub(crate) fn redact(&self, data: &str) -> String {
        self.connection.redactor.text(data)
    }

    pub(crate) fn interrupt(&self) {
        self.connection.client.cancellation_token().cancel();
    }

    pub(crate) fn check_available(&self) -> Result<(), String> {
        if self.slot.is_retired() || self.connection.is_closed() {
            return Err("MCP 服务已停用、更新或断开连接".into());
        }
        if self.generation != self.connection.generation() {
            return Err("MCP 工具清单已变化，请用更新后的清单重新选择工具".into());
        }
        Ok(())
    }

    pub(crate) async fn cancel(&self, task: Option<String>) {
        if let Some(id) = task {
            // Cooperative cancellation. Never retry the original tool invocation.
            let _ = timeout(
                CANCEL_TIMEOUT,
                self.connection
                    .client
                    .peer()
                    .cancel_task(CancelTaskParams::new(id)),
            )
            .await;
        } else {
            self.interrupt();
        }
    }

    async fn poll_task(
        &self,
        mut task: Task,
        progress: &(dyn Fn(&str) + Sync),
    ) -> Result<CallToolResult, String> {
        let mut previous = String::new();
        loop {
            if !task.status.is_terminal() {
                let message = self.redact(task.status_message.as_deref().unwrap_or("执行中"));
                let message = message
                    .chars()
                    .filter(|c| !c.is_control())
                    .take(256)
                    .collect::<String>();
                if message != previous {
                    progress(&message);
                    previous = message;
                }
                tokio::time::sleep(Duration::from_millis(
                    task.poll_interval_ms.unwrap_or(1000).max(250),
                ))
                .await;
            }
            // A tools/list_changed notification must not abandon an accepted job.
            if self.slot.is_retired() || self.connection.is_closed() {
                return Err("MCP 服务已断开，任务结果待核对".into());
            }
            let next = timeout(
                CALL_TIMEOUT,
                self.connection
                    .client
                    .peer()
                    .get_task(GetTaskParams::new(task.task_id.clone())),
            )
            .await
            .map_err(|_| "MCP 任务查询超时，结果待核对")?
            .map_err(|error| {
                if error.is_authorization_required()
                    && let Some(bearer) = &self.connection.bearer
                {
                    bearer.reject();
                }
                "MCP 任务查询失败，结果待核对"
            })?
            .task;
            if next.task.task_id != task.task_id {
                return Err("MCP 任务标识不匹配".into());
            }
            task = next.task;
            match next.payload {
                TaskPayload::Working => continue,
                TaskPayload::Completed { result } => {
                    return serde_json::from_value(Value::Object(result))
                        .map_err(|_| "无法读取 MCP 任务结果".into());
                }
                TaskPayload::Failed { .. } => return Err("MCP 任务失败".into()),
                TaskPayload::Cancelled => return Err("MCP 任务已取消".into()),
                _ => {
                    self.cancel(Some(task.task_id)).await;
                    return Err("MCP 任务需要额外输入，已请求取消".into());
                }
            }
        }
    }

    pub(crate) async fn call(
        &self,
        arguments: serde_json::Map<String, Value>,
        preserve_envelope: bool,
        task_id: &mut Option<String>,
        progress: &(dyn Fn(&str) + Sync),
    ) -> Result<MountedOutput, String> {
        self.check_available()?;
        let client = &self.connection.client;
        let params = CallToolRequestParams::new(self.spec.name.clone()).with_arguments(arguments);
        let result = timeout(CALL_TIMEOUT, async {
            if client
                .peer_info()
                .is_some_and(|info| info.capabilities.supports_tasks())
            {
                client.call_tool_once(params).await
            } else {
                // Keep the SDK's multi-round input handling on ordinary servers.
                client
                    .call_tool(params)
                    .await
                    .map(CallToolResponse::Complete)
            }
        })
        .await;
        let result = match result {
            Ok(Ok(CallToolResponse::Complete(result))) => result,
            Ok(Ok(CallToolResponse::Task(created))) => {
                *task_id = Some(created.task.task_id.clone());
                match timeout(TASK_TIMEOUT, self.poll_task(created.task, progress)).await {
                    Ok(result) => result?,
                    Err(_) => {
                        self.cancel(task_id.take()).await;
                        return Err("MCP 任务超时，已请求取消，结果待核对".into());
                    }
                }
            }
            Ok(Ok(_)) => return Err("MCP 工具需要额外输入".into()),
            Ok(Err(ServiceError::McpError(_))) => return Err("MCP 服务返回了工具错误".into()),
            Ok(Err(error)) => {
                if error.is_authorization_required()
                    && let Some(bearer) = &self.connection.bearer
                {
                    bearer.reject();
                }
                self.interrupt();
                return Err("MCP 调用失败，结果待核对".into());
            }
            Err(_) => {
                self.interrupt();
                return Err("MCP 调用超时，结果待核对".into());
            }
        };
        let failed = result.is_error == Some(true);
        if preserve_envelope
            && (result.structured_content.is_some()
                || result.content.iter().any(|item| item.as_text().is_none()))
        {
            let mut envelope = serde_json::to_value(&result).map_err(|_| "无法读取 MCP 结果")?;
            self.connection.redactor.value(&mut envelope);
            return Ok(MountedOutput::bounded(envelope.to_string(), failed));
        }
        let blocks = result
            .content
            .iter()
            .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
            .collect::<Vec<_>>();
        let text = if let Some(mut structured) = result.structured_content {
            self.connection.redactor.value(&mut structured);
            let data = structured.to_string();
            if blocks.is_empty() {
                data
            } else {
                format!("{}\n{}", blocks.join("\n"), data)
            }
        } else if blocks.is_empty() && !result.content.is_empty() {
            "MCP 返回了此 Rust 版本尚不能展示的非文本内容".into()
        } else {
            blocks.join("\n")
        };
        Ok(MountedOutput::bounded(self.redact(&text), failed))
    }
}

fn function_name(id: &str, label: &str, name: &str, raw_name: &str) -> String {
    let slug = |text: &str, limit: usize| {
        text.chars()
            .take(limit)
            .map(|character| {
                if character.is_ascii_alphanumeric() || matches!(character, '_' | '-') {
                    character
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    let digest = Sha256::digest(format!("{id}\0{raw_name}").as_bytes());
    let suffix = digest[..6]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    format!("mcp__{}__{}_{suffix}", slug(label, 17), slug(name, 25))
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn cli_reads_legacy_http_and_stdio_server_entries() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.json");
        fs::write(&path, json!({
            "model":"fixture",
            "mcpServers":{
                "docs":{"url":"https://example.test/mcp","headers":{"X-Custom":"value"}},
                "local":{"command":"fixture-program","args":["--stdio"],"env":{"EXAMPLE":"yes"}},
                "disabled":{"url":"https://disabled.test/mcp","enabled":false}
            }
        }).to_string()).unwrap();
        let config = Config::cli(path, directory.path().join("oauth.enc"));
        let rows = config.read().unwrap();
        let (servers, errors) = enabled_servers(&rows);
        assert!(errors.is_empty());
        assert_eq!(servers.len(), 2);
        let http = servers
            .iter()
            .find(|(server, _)| server.id == "docs")
            .unwrap();
        assert_eq!(http.0.headers["X-Custom"], "value");
        let local = servers
            .iter()
            .find(|(server, _)| server.id == "local")
            .unwrap();
        assert_eq!(local.0.args, ["--stdio"]);
        assert_eq!(local.0.env["EXAMPLE"], "yes");
    }
}
