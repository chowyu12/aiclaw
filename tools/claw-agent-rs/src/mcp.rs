use std::{
    collections::{BTreeMap, HashMap, HashSet},
    fs,
    io::{Read, Write},
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use aho_corasick::{AhoCorasick, MatchKind};
use reqwest::header::{HeaderName, HeaderValue};
use rmcp::{
    ServiceExt,
    model::{CallToolRequestParams, ClientConfig, PaginatedRequestParams, ProtocolVersion, Tool},
    service::{RoleClient, RunningService},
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

const MAX_CONFIG_BYTES: usize = 512 * 1024;
const MAX_SERVERS: usize = 64;
const MAX_TOOLS_PER_SERVER: usize = 128;
const MAX_TOOL_BYTES: usize = 4 * 1024 * 1024;
const MAX_OUTPUT: usize = 256 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(12);
const CALL_TIMEOUT: Duration = Duration::from_secs(120);

type Client = RunningService<RoleClient, ClientConfig>;

#[derive(Clone)]
pub(crate) struct Config {
    path: PathBuf,
    writer: Arc<Mutex<()>>,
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
}

#[derive(Deserialize, Clone, Copy)]
#[serde(rename_all = "lowercase")]
enum Transport {
    Stdio,
    Http,
}

impl Config {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            writer: Arc::new(Mutex::new(())),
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
        serde_json::from_slice(&bytes).map_err(|_| "MCP 服务配置格式无效".into())
    }

    pub(crate) fn write(&self, rows: &Value) -> Result<Value, String> {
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
        let _writer = self.writer.lock().map_err(|_| "无法保存 MCP 服务配置")?;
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
        Ok(json!(rows))
    }

    pub(crate) async fn probe(&self, id: &str) -> Value {
        let start = Instant::now();
        let result = async {
            let rows = self.read()?;
            let row = rows
                .iter()
                .find(|row| row["id"] == id)
                .ok_or("找不到 MCP 服务")?;
            let server = Server::parse(row)?;
            let redactor = server.redactor()?;
            let (_, tools) = server.connect_and_list().await?;
            Ok::<_, String>(tools.iter().map(|tool| json!({
                "name":redactor.text(&tool.name),
                "description":tool.description.as_deref().map(|text| redactor.text(text)),
                "readOnly":read_only(tool)
            })).collect::<Vec<_>>())
        }
        .await;
        let duration = start.elapsed().as_millis();
        match result {
            Ok(tools) => json!({"ok":true,"durationMs":duration,"tools":tools}),
            Err(error) => json!({"ok":false,"durationMs":duration,"error":error}),
        }
    }

    pub(crate) async fn mount(&self) -> Mounted {
        let mut mounted = Mounted::default();
        let rows = match self.read() {
            Ok(rows) => rows,
            Err(error) => {
                mounted.status.insert("MCP".into(), error);
                return mounted;
            }
        };
        let mut tasks = tokio::task::JoinSet::new();
        let permit = Arc::new(tokio::sync::Semaphore::new(8));
        let deadline = tokio::time::Instant::now() + CONNECT_TIMEOUT;
        let mut names = HashSet::new();
        let mut conflicts = HashSet::new();
        let mut servers = Vec::new();
        for row in rows
            .iter()
            .filter(|row| row["enabled"] == true)
            .take(MAX_SERVERS)
        {
            match Server::parse(row) {
                Ok(server) if server.enabled => {
                    if !names.insert(server.name().to_owned()) {
                        conflicts.insert(server.name().to_owned());
                    }
                    servers.push(server);
                }
                Ok(_) => {}
                Err(error) => {
                    mounted
                        .status
                        .insert(row["label"].as_str().unwrap_or("MCP").into(), error);
                }
            }
        }
        for server in servers {
            if conflicts.contains(server.name()) {
                mounted
                    .status
                    .insert(server.name().into(), "MCP 服务名称重复".into());
                continue;
            }
            let permit = permit.clone();
            tasks.spawn(async move {
                let result = tokio::time::timeout_at(deadline, async {
                    let _permit = permit.acquire().await.map_err(|_| "MCP 启动已取消")?;
                    let redactor = server.redactor()?;
                    let (client, tools) = server.connect_and_list().await?;
                    Ok::<_, String>((client, tools, redactor))
                })
                .await
                .unwrap_or_else(|_| Err("MCP 启动超时".into()));
                (server, result)
            });
        }
        while let Some(result) = tasks.join_next().await {
            let Ok((server, result)) = result else {
                continue;
            };
            match result {
                Ok((client, tools, redactor)) => mounted.add(server, client, tools, redactor),
                Err(error) => {
                    mounted.status.insert(server.name().into(), error);
                }
            }
        }
        mounted
    }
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

    async fn connect_and_list(&self) -> Result<(Client, Vec<Tool>), String> {
        timeout(CONNECT_TIMEOUT, async {
            let client = self.connect().await?;
            let tools = if client
                .peer_info()
                .is_some_and(|info| info.capabilities.tools.is_none())
            {
                Vec::new()
            } else {
                list_tools(&client).await?
            };
            Ok((client, tools))
        })
        .await
        .map_err(|_| "MCP 启动超时")?
    }

    async fn connect(&self) -> Result<Client, String> {
        // This client uses initialize. The SDK's newer stateless protocol needs server/discover.
        let mut info = ClientConfig::default().with_protocol_version(ProtocolVersion::V_2025_11_25);
        info.client_info.name = "AIClaw".into();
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
                info.serve(transport)
                    .await
                    .map_err(|_| "MCP 进程握手失败".into())
            }
            Transport::Http => {
                if self.oauth {
                    return Err("此 Rust 版本尚未接入 MCP OAuth 登录".into());
                }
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
                let client = reqwest::Client::builder()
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
                info.serve(transport).await.map_err(|error| {
                    if error.is_authorization_required() {
                        "MCP 服务要求鉴权，请检查请求头或授权状态".into()
                    } else {
                        "MCP HTTP 握手失败，请检查连接地址和鉴权请求头".into()
                    }
                })
            }
        }
    }

    fn redactor(&self) -> Result<Redactor, String> {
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

async fn list_tools(client: &Client) -> Result<Vec<Tool>, String> {
    let mut cursor = None;
    let mut seen = HashSet::new();
    let mut names = HashSet::new();
    let mut tools = Vec::new();
    for _ in 0..16 {
        let params = cursor
            .take()
            .map(|cursor| PaginatedRequestParams::default().with_cursor(Some(cursor)));
        let page = client
            .list_tools(params)
            .await
            .map_err(|_| "MCP 工具清单读取失败")?;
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
    pub(crate) status: BTreeMap<String, String>,
}

struct Connection {
    client: Client,
    name: String,
    redactor: Redactor,
}

pub(crate) struct MountedTool {
    connection: Arc<Connection>,
    spec: Tool,
}

impl Mounted {
    fn add(&mut self, server: Server, client: Client, tools: Vec<Tool>, redactor: Redactor) {
        let connection = Arc::new(Connection {
            client,
            name: server.name().into(),
            redactor,
        });
        self.status.insert(connection.name.clone(), String::new());
        for spec in tools {
            let name = function_name(
                &server.id,
                &connection.redactor.text(server.name()),
                &connection.redactor.text(&spec.name),
                &spec.name,
            );
            self.tools.insert(
                name,
                MountedTool {
                    connection: connection.clone(),
                    spec,
                },
            );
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

impl MountedTool {
    pub(crate) fn read_only(&self) -> bool {
        read_only(&self.spec)
    }

    pub(crate) fn target(&self) -> String {
        format!(
            "{} · {}",
            self.redact(&self.connection.name),
            self.redact(&self.spec.name)
        )
    }

    pub(crate) fn redact(&self, data: &str) -> String {
        self.connection.redactor.text(data)
    }

    pub(crate) async fn call(
        &self,
        arguments: serde_json::Map<String, Value>,
    ) -> Result<String, String> {
        let result = timeout(
            CALL_TIMEOUT,
            self.connection.client.call_tool(
                CallToolRequestParams::new(self.spec.name.clone()).with_arguments(arguments),
            ),
        )
        .await
        .map_err(|_| "MCP 调用超时，结果待核对")?
        .map_err(|_| "MCP 调用失败，结果待核对")?;
        let failed = result.is_error == Some(true);
        let blocks = result
            .content
            .iter()
            .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
            .collect::<Vec<_>>();
        let mut text = if let Some(mut structured) = result.structured_content {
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
        text = self.redact(&text);
        if text.len() > MAX_OUTPUT {
            text.truncate(text.floor_char_boundary(MAX_OUTPUT));
            text.push_str("\n[MCP 输出超过大小限制，已截断]");
        }
        if failed { Err(text) } else { Ok(text) }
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
