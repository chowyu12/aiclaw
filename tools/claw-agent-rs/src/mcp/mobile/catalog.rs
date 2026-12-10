use std::{
    collections::{BTreeMap, BTreeSet},
    sync::LazyLock,
    time::Duration,
};

use reqwest::RequestBuilder;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use url::{Host, Url};

const REGISTRY: &str = "https://registry.modelcontextprotocol.io/v0.1/servers";
const MODELSCOPE: &str = "https://modelscope.cn/openapi/v1/mcp/servers";
const PAGE_SIZE: usize = 20;
const MAX_BYTES: usize = 4 * 1024 * 1024;
static SCOPE_ID: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(r"^@?[A-Za-z0-9_][A-Za-z0-9_.-]*/[A-Za-z0-9_][A-Za-z0-9_.-]*$").unwrap()
});

#[derive(Default, Deserialize)]
#[serde(default)]
struct Input {
    source: String,
    query: String,
    cursor: String,
    id: String,
    language: String,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct Entry {
    id: String,
    title: String,
    description: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    page_url: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    restriction: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    headers: Vec<Header>,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(default, rename_all = "camelCase")]
struct Header {
    name: String,
    description: String,
    is_required: bool,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RegistryPage {
    servers: Vec<RegistryRow>,
    metadata: RegistryMetadata,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RegistryMetadata {
    next_cursor: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RegistryRow {
    server: RegistryServer,
    #[serde(rename = "_meta")]
    meta: BTreeMap<String, RegistryStatus>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct RegistryServer {
    name: String,
    title: String,
    description: String,
    website_url: String,
    remotes: Vec<Remote>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct RegistryStatus {
    status: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Remote {
    #[serde(rename = "type")]
    transport: String,
    url: String,
    headers: Vec<Header>,
    #[serde(rename = "variables")]
    variables: BTreeMap<String, Value>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ScopeRow {
    id: String,
    name: String,
    description: String,
    locales: BTreeMap<String, Localized>,
    server_config: Vec<ScopeConfig>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Localized {
    name: String,
    description: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ScopeConfig {
    transport: String,
    parameters: BTreeMap<String, Value>,
    #[serde(rename = "mcpServers")]
    servers: BTreeMap<String, ScopeEndpoint>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ScopeEndpoint {
    url: String,
    headers: BTreeMap<String, Value>,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct ScopePage {
    mcp_server_list: Vec<ScopeRow>,
    total_count: usize,
}

#[derive(Deserialize)]
struct ScopeReply<T> {
    success: bool,
    data: Option<T>,
}

pub(super) async fn query(params: Value) -> Result<Value, String> {
    let input: Input =
        serde_json::from_value(params).map_err(|_| "Invalid MCP catalog parameters")?;
    if input.query.len() > 600 || input.cursor.len() > 512 || input.id.len() > 180 {
        return Err("Catalog parameters are too long".into());
    }
    let client = crate::http_client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(12))
        .build()
        .map_err(|_| "Could not start MCP catalog request")?;

    match input.source.as_str() {
        "registry" => {
            let mut url = Url::parse(REGISTRY).expect("valid Registry URL");
            {
                let mut params = url.query_pairs_mut();
                params
                    .append_pair("limit", &PAGE_SIZE.to_string())
                    .append_pair("version", "latest");
                if !input.query.is_empty() {
                    params.append_pair("search", &input.query);
                }
                if !input.cursor.is_empty() {
                    params.append_pair("cursor", &input.cursor);
                }
            }
            let page: RegistryPage = read(client.get(url)).await?;
            let entries = registry_entries(page.servers);
            Ok(json!({"entries":entries,"next":page.metadata.next_cursor}))
        }
        "modelscope" if !input.id.is_empty() => {
            if !SCOPE_ID.is_match(&input.id) {
                return Err("Invalid ModelScope server ID".into());
            }
            let request = client.get(format!("{MODELSCOPE}/{}", input.id));
            let response: ScopeReply<ScopeRow> = read(request).await?;
            let row = response
                .data
                .filter(|row| response.success && row.id == input.id)
                .ok_or("Invalid ModelScope server response")?;
            Ok(json!(row.entry(&input.language, true)))
        }
        "modelscope" => {
            let page = if input.cursor.is_empty() {
                1
            } else {
                input
                    .cursor
                    .parse::<usize>()
                    .ok()
                    .filter(|page| (1..=100 / PAGE_SIZE).contains(page))
                    .ok_or("Invalid ModelScope catalog page")?
            };
            let request = client.put(MODELSCOPE).json(&json!({
                "search":input.query,"page_number":page,"page_size":PAGE_SIZE
            }));
            let response: ScopeReply<ScopePage> = read(request).await?;
            let data = response
                .data
                .filter(|_| response.success)
                .ok_or("ModelScope catalog request failed")?;
            let next = (page * PAGE_SIZE < data.total_count.min(100)
                && !data.mcp_server_list.is_empty())
            .then(|| (page + 1).to_string());
            let entries = data
                .mcp_server_list
                .into_iter()
                .filter(|row| SCOPE_ID.is_match(&row.id))
                .map(|row| row.entry(&input.language, false))
                .collect::<Vec<_>>();
            Ok(json!({"entries":entries,"next":next}))
        }
        _ => Err("Unknown MCP catalog".into()),
    }
}

async fn read<T: DeserializeOwned>(request: RequestBuilder) -> Result<T, String> {
    let mut response = request
        .header("Accept", "application/json")
        .send()
        .await
        .map_err(|_| "MCP catalog request failed")?;
    if response.status() != reqwest::StatusCode::OK {
        return Err(format!("MCP catalog HTTP {}", response.status().as_u16()));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| "Could not read MCP catalog")?
    {
        if chunk.len() > MAX_BYTES - bytes.len() {
            return Err("MCP catalog response is too large".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| "Invalid MCP catalog response".into())
}

fn public_url(raw: &str) -> String {
    if raw.contains(['{', '}', '<', '>']) {
        return String::new();
    }
    let Ok(url) = Url::parse(raw) else {
        return String::new();
    };
    let Some(Host::Domain(host)) = url.host() else {
        return String::new();
    };
    let host = host.trim_end_matches('.');
    if url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
        && host.contains('.')
        && !host.ends_with(".local")
        && !host.ends_with(".localhost")
    {
        return url.into();
    }
    String::new()
}

fn registry_entries(rows: Vec<RegistryRow>) -> Vec<Entry> {
    rows.into_iter()
        .filter(|row| {
            !row.server.name.is_empty()
                && row
                    .meta
                    .get("io.modelcontextprotocol.registry/official")
                    .is_some_and(|meta| meta.status == "active")
        })
        .map(|row| {
            let server = row.server;
            let page_url = if server.name == "ae.propick/propick" {
                "https://developers.propick.ae/en/mcp.html".into()
            } else {
                public_url(&server.website_url)
            };
            let mut entry = Entry {
                title: if server.title.is_empty() {
                    server.name.clone()
                } else {
                    server.title
                },
                id: server.name,
                description: server.description,
                page_url,
                restriction: "unsupported".into(),
                ..Entry::default()
            };
            for remote in server
                .remotes
                .into_iter()
                .filter(|remote| remote.transport == "streamable-http")
            {
                entry.restriction = "setup".into();
                let url = public_url(&remote.url);
                if url.is_empty() || !remote.variables.is_empty() {
                    continue;
                }
                if !remote.headers.iter().any(|header| header.is_required) {
                    entry.url = url;
                    entry.headers = remote.headers;
                    entry.restriction.clear();
                    break;
                }
                if entry.url.is_empty() {
                    entry.url = url;
                    entry.headers = remote.headers;
                }
            }
            entry
        })
        .collect()
}

impl ScopeRow {
    fn entry(self, language: &str, details: bool) -> Entry {
        let (title, description) = self
            .locales
            .get(language)
            .filter(|loc| !loc.name.is_empty())
            .map(|loc| (loc.name.clone(), loc.description.clone()))
            .unwrap_or((self.name, self.description));
        let mut entry = Entry {
            page_url: format!("https://modelscope.cn/mcp/servers/{}", self.id),
            title: if title.is_empty() {
                self.id.clone()
            } else {
                title
            },
            id: self.id,
            description,
            ..Entry::default()
        };
        if !details {
            return entry;
        }
        entry.restriction = "unsupported".into();
        for config in self.server_config.into_iter().filter(|config| {
            matches!(
                config.transport.as_str(),
                "streamable-http" | "streamable_http"
            )
        }) {
            entry.restriction = "setup".into();
            if config.servers.len() != 1 {
                continue;
            }
            let endpoint = config.servers.into_values().next().unwrap();
            let url = public_url(&endpoint.url);
            if !url.is_empty() && config.parameters.is_empty() && endpoint.headers.is_empty() {
                entry.url = url;
                entry.headers.clear();
                entry.restriction.clear();
                break;
            }
            if entry.url.is_empty() && entry.headers.is_empty() {
                entry.url = url;
                let names = endpoint
                    .headers
                    .keys()
                    .map(String::as_str)
                    .chain(
                        config
                            .parameters
                            .keys()
                            .filter_map(|key| key.strip_prefix("header_")),
                    )
                    .filter_map(|name| {
                        reqwest::header::HeaderName::from_bytes(name.as_bytes()).ok()
                    })
                    .map(|name| name.as_str().to_owned())
                    .collect::<BTreeSet<_>>();
                entry.headers = names
                    .into_iter()
                    .map(|name| Header {
                        name,
                        is_required: true,
                        ..Header::default()
                    })
                    .collect();
            }
        }
        entry
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_prefers_a_public_remote_and_keeps_configuration_hints() {
        let page: RegistryPage = serde_json::from_value(json!({"servers":[
            {"server":{"name":"with-choice","remotes":[
                {"type":"streamable-http","url":"https://example.org/private","headers":[{"name":"Authorization","isRequired":true}]},
                {"type":"streamable-http","url":"https://example.org/public"}
            ]},"_meta":{"io.modelcontextprotocol.registry/official":{"status":"active"}}},
            {"server":{"name":"needs-header","remotes":[
                {"type":"streamable-http","url":"https://example.org/mcp","headers":[{"name":"Authorization","isRequired":true}]}
            ]},"_meta":{"io.modelcontextprotocol.registry/official":{"status":"active"}}},
            {"server":{"name":"inactive"},"_meta":{"io.modelcontextprotocol.registry/official":{"status":"deprecated"}}}
        ]})).unwrap();
        let entries = registry_entries(page.servers);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].url, "https://example.org/public");
        assert!(entries[0].restriction.is_empty());
        assert_eq!(entries[1].restriction, "setup");
        assert_eq!(entries[1].headers[0].name, "Authorization");
    }

    #[test]
    fn modelscope_details_never_prefill_a_key_or_a_template() {
        let row: ScopeRow = serde_json::from_value(json!({
            "id":"@test/fetch", "name":"Fetch",
            "locales":{"zh":{"name":"抓取"}},
            "server_config":[{
                "transport":"streamable_http",
                "parameters":{"header_Authorization":{}},
                "mcpServers":{"remote":{"url":"https://example.org/{key}/mcp","headers":{"authorization":"secret"}}}
            }]
        })).unwrap();
        let entry = row.entry("zh", true);
        assert_eq!(entry.title, "抓取");
        assert_eq!(entry.restriction, "setup");
        assert_eq!(entry.headers.len(), 1);
        assert!(entry.url.is_empty());
        assert!(!json!(entry).to_string().contains("secret"));
        assert_eq!(public_url("https://example.org/mcp?secret=value"), "");
        assert_eq!(public_url("https://127.0.0.1/mcp"), "");
    }
}
