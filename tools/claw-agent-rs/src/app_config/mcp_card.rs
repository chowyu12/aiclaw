use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::{mcp::Config, runtime::Runtime};

use super::{CANCELLED, LIFETIME, Proposal, validate_card};

pub(super) const TESTED: &str = "MCP 连接测试通过";
pub(super) const SAVED_DISABLED: &str = "MCP 服务已保存为停用，连接尚未验证";
pub(super) const LOGIN_STARTED: &str = "已打开 MCP 授权页面，请在浏览器完成授权";

pub(super) fn list(config: &Config) -> Result<String, String> {
    let servers: Vec<_> = config.read()?.into_iter().map(|row| {
        json!({"id":row["id"],"name":row["label"],"transport":row["transport"],"enabled":row["enabled"],
            "oauth":row["oauth"] == true,"credentialsSet":has_map(&row["headers"]) || has_map(&row["env"])})
    }).collect();
    Ok(json!(servers).to_string())
}

pub(super) fn prepare(
    config: &Config,
    proposal: Proposal,
    session: &str,
    turn: &str,
) -> Result<Value, String> {
    let operation = match proposal.operation.as_str() {
        "save" => "保存配置",
        "enable" => "启用",
        "disable" => "停用",
        "delete" => "删除",
        "test" => "测试连接",
        "login" => "登录授权",
        _ => return Err("MCP 配置操作无效".into()),
    };
    let existing = match proposal.target_id {
        Some(id) => find(config, &id)?,
        None if proposal.operation == "save" => Value::Null,
        None => return Err("缺少 MCP 服务 ID".into()),
    };
    if proposal
        .values
        .iter()
        .any(|(key, value)| match key.as_str() {
            "label" | "transport" | "url" | "command" => !value.is_string(),
            "args" => !value
                .as_array()
                .is_some_and(|args| args.iter().all(Value::is_string)),
            "oauth" => !value.is_boolean(),
            _ => true,
        })
        || (proposal.operation != "save" && !proposal.values.is_empty())
    {
        return Err("MCP 配置建议含有未知字段，凭据只能在卡片中填写".into());
    }
    let fields = if proposal.operation == "save" {
        let value = |key: &str, default: Value| {
            let prior = proposal.values.get(key).unwrap_or(&existing[key]);
            if prior.is_null() {
                default
            } else {
                prior.clone()
            }
        };
        json!([
            {"key":"label","label":"名称","kind":"text","value":value("label",json!(""))},
            {"key":"transport","label":"传输方式","kind":"select","value":value("transport",json!("http")),"choices":["http","stdio"]},
            {"key":"url","label":"服务地址","kind":"text","value":value("url",json!(""))},
            {"key":"command","label":"启动命令","kind":"text","value":value("command",json!(""))},
            {"key":"args","label":"启动参数（JSON 数组）","kind":"json","value":value("args",json!([])).to_string()},
            {"key":"env","label":"环境变量（JSON 对象）","kind":"json","value":"","secret":true,"isSet":has_map(&existing["env"])},
            {"key":"headers","label":"请求头（JSON 对象）","kind":"json","value":"","secret":true,"isSet":has_map(&existing["headers"])},
            {"key":"oauth","label":"OAuth","kind":"boolean","value":value("oauth",json!(false))},
            {"key":"oauthClientId","label":"OAuth 客户端 ID","kind":"text","value":value("oauthClientId",json!(""))},
            {"key":"oauthScope","label":"OAuth 授权范围","kind":"text","value":value("oauthScope",json!(""))},
            {"key":"oauthRedirectPort","label":"OAuth 回调端口","kind":"text",
                "value":existing["oauthRedirectPort"].as_u64().filter(|port| *port != 0).map(|port| port.to_string()).unwrap_or_default()},
            {"key":"import","label":"导入 MCP JSON（可选）","kind":"json","value":"","secret":true},
            {"key":"enabled","label":"启用","kind":"boolean","value":existing["enabled"] == true}
        ])
    } else if proposal.operation == "login" {
        json!([{"key":"clientSecret","label":"OAuth 客户端密钥","kind":"password","value":"","secret":true}])
    } else {
        json!([])
    };
    Ok(
        json!({"sessionId":session,"turnId":turn,"targetId":existing["id"],"targetName":existing["label"],
        "category":"mcp","categoryLabel":"MCP","operation":proposal.operation,"operationLabel":operation,
        "title":"应用配置","note":"stdio 测试与启用会执行配置中的命令；请核对命令、参数和服务来源。",
        "fields":fields,"revision":revision(&existing),"expiresAt":chrono::Utc::now().timestamp_millis() + LIFETIME.as_millis() as i64}),
    )
}

fn revision(row: &Value) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(row.to_string().as_bytes()))
}

fn find(config: &Config, id: &str) -> Result<Value, String> {
    config
        .read()?
        .into_iter()
        .find(|row| row["id"] == id)
        .ok_or_else(|| "找不到 MCP 服务".into())
}

fn has_map(value: &Value) -> bool {
    value.as_object().is_some_and(|map| !map.is_empty())
}

fn string_map(value: &Value) -> Result<Value, String> {
    if value
        .as_object()
        .is_some_and(|map| map.values().all(Value::is_string))
    {
        return Ok(value.clone());
    }
    Err("MCP 请求头和环境变量必须是值为字符串的 JSON 对象".into())
}

fn draft(existing: Option<&Value>, input: &Value, id: &str) -> Result<Value, String> {
    let values = input["values"].as_object().ok_or("表单参数无效")?;
    let text_keys = [
        "label",
        "transport",
        "url",
        "command",
        "args",
        "env",
        "headers",
        "import",
        "oauthClientId",
        "oauthScope",
        "oauthRedirectPort",
    ];
    if values.len() != text_keys.len() + 2
        || text_keys
            .iter()
            .any(|key| !values.get(*key).is_some_and(Value::is_string))
        || ["oauth", "enabled"]
            .iter()
            .any(|key| !values.get(*key).is_some_and(Value::is_boolean))
    {
        return Err("表单参数无效".into());
    }
    let text = |key| values[key].as_str().unwrap().trim();
    let mut row = Value::Object(
        existing
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default(),
    );
    row["id"] = json!(id);
    for key in ["label", "transport", "url", "command"] {
        row[key] = json!(text(key));
    }
    row["args"] = json!(
        serde_json::from_str::<Vec<String>>(text("args"))
            .map_err(|_| "MCP 启动参数必须是字符串数组")?
    );
    row["oauth"] = values["oauth"].clone();
    row["oauthClientId"] = json!(text("oauthClientId"));
    row["oauthScope"] = json!(text("oauthScope"));
    row["oauthRedirectPort"] = if text("oauthRedirectPort").is_empty() {
        json!(0)
    } else {
        json!(
            text("oauthRedirectPort")
                .parse::<u16>()
                .map_err(|_| "OAuth 回调端口无效")?
        )
    };
    row["enabled"] = values["enabled"].clone();
    let mut supplied = Map::new();
    for key in ["env", "headers"] {
        if !text(key).is_empty() {
            let value = serde_json::from_str(text(key)).map_err(|_| "MCP 凭据 JSON 格式无效")?;
            supplied.insert(key.to_owned(), string_map(&value)?);
        }
    }
    if !text("import").is_empty() {
        let contents: Value =
            serde_json::from_str(text("import")).map_err(|_| "MCP 导入 JSON 格式无效")?;
        let server = if let Some(wrapped) = contents.get("mcpServers") {
            let (label, server) = wrapped
                .as_object()
                .filter(|servers| servers.len() == 1)
                .and_then(|servers| servers.iter().next())
                .ok_or("每张卡片只能导入一个 MCP 服务")?;
            row["label"] = json!(label);
            server
        } else {
            &contents
        };
        let server = server.as_object().ok_or("MCP 导入 JSON 格式无效")?;
        for key in ["url", "command"] {
            let value = match server.get(key) {
                Some(value) => value.as_str().ok_or("MCP 连接地址或命令无效")?,
                None => "",
            };
            row[key] = json!(value.trim());
        }
        row["transport"] = if row["url"] == "" {
            json!("stdio")
        } else {
            json!("http")
        };
        row["args"] = match server.get("args") {
            Some(args)
                if args
                    .as_array()
                    .is_some_and(|args| args.iter().all(Value::is_string)) =>
            {
                args.clone()
            }
            Some(_) => return Err("MCP 启动参数必须是字符串数组".into()),
            None => json!([]),
        };
        for key in ["env", "headers"] {
            if let Some(value) = server.get(key) {
                supplied.insert(key.to_owned(), string_map(value)?);
            }
        }
        for key in ["oauth", "oauthClientId", "oauthScope", "oauthRedirectPort"] {
            if let Some(value) = server.get(key) {
                let valid = match key {
                    "oauth" => value.is_boolean(),
                    "oauthRedirectPort" => value
                        .as_u64()
                        .is_some_and(|port| u16::try_from(port).is_ok()),
                    _ => value.is_string(),
                };
                if !valid {
                    return Err("MCP 导入 OAuth 配置无效".into());
                }
                row[key] = value.clone();
            }
        }
    }
    match row["transport"].as_str() {
        Some("http") => {
            let url = row["url"]
                .as_str()
                .and_then(|text| url::Url::parse(text).ok())
                .filter(|url| {
                    matches!(url.scheme(), "https" | "http")
                        && url.has_host()
                        && url.username().is_empty()
                        && url.password().is_none()
                        && url.fragment().is_none()
                });
            if url.is_none() {
                return Err("MCP 连接需要不含用户名、密码和片段的 HTTP(S) 地址".into());
            }
        }
        Some("stdio") if row["command"] != "" => {
            if row["oauth"] == true {
                return Err("OAuth 仅适用于 HTTP MCP 服务".into());
            }
        }
        _ => return Err("请选择传输方式并填写 MCP 地址或命令".into()),
    }
    if row["label"] == "" {
        return Err("请填写 MCP 服务名称".into());
    }
    if let Some(old) = existing {
        let default_args = json!([]);
        let same_http =
            row["transport"] == "http" && old["transport"] == "http" && row["url"] == old["url"];
        let same_stdio = row["transport"] == "stdio"
            && old["transport"] == "stdio"
            && row["command"] == old["command"]
            && &row["args"] == old.get("args").unwrap_or(&default_args);
        if (row["transport"] == "http"
            && has_map(&old["headers"])
            && !same_http
            && !supplied.contains_key("headers"))
            || (row["transport"] == "stdio"
                && has_map(&old["env"])
                && !same_stdio
                && !supplied.contains_key("env"))
        {
            return Err("更换 MCP 地址或命令后，请重新填写凭据，或填写 {} 清除旧凭据".into());
        }
    }
    if row["transport"] == "http" {
        row["env"] = json!({});
    } else {
        row["headers"] = json!({});
    }
    for (key, value) in supplied {
        let used = (key == "env" && row["transport"] == "stdio")
            || (key == "headers" && row["transport"] == "http");
        if used {
            row[&key] = value;
        }
    }
    Ok(row)
}

pub(crate) async fn respond(
    runtime: Runtime,
    id: String,
    input: Value,
    open: Option<fn(&str) -> Result<(), String>>,
) -> Result<String, String> {
    let cards = runtime.configuration_cards().clone();
    let _in_flight = cards.start(&id)?;
    let card = cards.snapshot(&id).ok_or("配置请求已结束或正在保存")?;
    let active = |card: &Value| validate_card(card, |card| runtime.active_configuration_turn(card));
    active(&card)?;
    if card["category"] != "mcp" {
        return Err("配置响应路径无效".into());
    }
    if input["cancel"] == true {
        return cards.respond_with(&id, |_| Ok(CANCELLED.into()));
    }
    let config = runtime.mcp_for_card().ok_or("MCP 服务配置不可用")?;
    let existing = card["targetId"]
        .as_str()
        .map(|id| find(config, id))
        .transpose()?;
    if card["revision"] != revision(existing.as_ref().unwrap_or(&Value::Null)) {
        return Err("MCP 服务配置已更改，请重新打开配置卡片".into());
    }
    let server_id = card["targetId"]
        .as_str()
        .map(str::to_owned)
        .unwrap_or_else(|| format!("m_{}", uuid::Uuid::new_v4()));
    let operation = card["operation"].as_str().ok_or("MCP 配置操作无效")?;
    if operation == "login" {
        let open = open.ok_or("此客户端无法打开 MCP 授权页面")?;
        let server = existing.as_ref().ok_or("找不到 MCP 服务")?;
        if server["oauth"] != true || server["transport"] != "http" {
            return Err("此 MCP 服务未启用 OAuth".into());
        }
        let url = server["url"].as_str().ok_or("缺少 MCP 服务地址")?;
        let secret = input["values"]
            .as_object()
            .filter(|values| values.len() == 1)
            .and_then(|values| values.get("clientSecret"))
            .and_then(Value::as_str)
            .ok_or("OAuth 表单参数无效")?;
        let auth = config
            .oauth_request(
                "mcp/oauth/login",
                json!({
                    "url":url,"clientId":server["oauthClientId"].as_str().unwrap_or_default(),
                    "clientSecret":secret,"scope":server["oauthScope"].as_str().unwrap_or_default(),
                    "redirectPort":server["oauthRedirectPort"].as_u64().unwrap_or_default()
                }),
            )
            .await?;
        let browser = auth["authorizationUrl"]
            .as_str()
            .ok_or("MCP 授权页面不可用")?;
        if let Err(error) = active(&card).and_then(|()| open(browser)) {
            config.cancel_oauth(url);
            return Err(error);
        }
        return cards.respond_with(&id, |_| Ok(LOGIN_STARTED.into()));
    }
    let mut receipt = "已更新 MCP 服务配置";
    let replacement = match operation {
        "delete" => None,
        "disable" => {
            let mut row = existing.clone().ok_or("找不到 MCP 服务")?;
            row["enabled"] = json!(false);
            Some(row)
        }
        "save" | "enable" | "test" => {
            let mut row = if operation == "save" {
                draft(existing.as_ref(), &input, &server_id)?
            } else {
                existing.clone().ok_or("找不到 MCP 服务")?
            };
            active(&card)?;
            if config.probe_card_draft(&row).await.is_err() {
                if operation != "save" || row["oauth"] != true {
                    return Err("MCP 连接测试未通过，请检查服务地址、命令和凭据".into());
                }
                row["enabled"] = json!(false);
                receipt = SAVED_DISABLED;
            } else if operation == "test" {
                active(&card)?;
                return cards.respond_with(&id, |_| Ok(TESTED.into()));
            } else if operation == "enable" {
                row["enabled"] = json!(true);
            }
            Some(row)
        }
        _ => return Err("MCP 配置操作无效".into()),
    };
    let config = config.clone();
    let store = runtime.clone();
    tokio::task::spawn_blocking(move || {
        let _in_flight = _in_flight;
        config.edit_card_server(&server_id, existing.as_ref(), replacement, || {
            validate_card(&card, |card| store.active_configuration_turn(card))
        })?;
        cards.respond_with(&id, |_| Ok(receipt.into()))
    })
    .await
    .map_err(|_| "无法保存 MCP 服务配置")?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(url: &str) -> Value {
        json!({"values":{
            "label":"Example","transport":"http","url":url,"command":"","args":"[]","env":"",
            "headers":"","oauth":false,"oauthClientId":"","oauthScope":"","oauthRedirectPort":"",
            "import":"","enabled":true
        }})
    }

    #[test]
    fn a_new_mcp_endpoint_cannot_reuse_saved_credentials_silently() {
        let mut existing = draft(None, &form("https://first.example/mcp"), "server").unwrap();
        existing["headers"] = json!({"Authorization":"Bearer fixture-token"});
        assert!(
            draft(
                Some(&existing),
                &form("https://second.example/mcp"),
                "server"
            )
            .is_err()
        );
        let same = draft(
            Some(&existing),
            &form("https://first.example/mcp"),
            "server",
        )
        .unwrap();
        assert_eq!(same["headers"], existing["headers"]);
        let mut replacement = form("https://second.example/mcp");
        replacement["values"]["headers"] = json!("{}");
        assert_eq!(
            draft(Some(&existing), &replacement, "server").unwrap()["headers"],
            json!({})
        );
    }

    #[test]
    fn importing_mcp_json_does_not_expose_credentials_to_the_model() {
        let directory = tempfile::tempdir().unwrap();
        let config = Config::new(
            directory.path().join("mcp.json"),
            directory.path().join("oauth.enc"),
        );
        let mut input = form("");
        input["values"]["import"] = json!(json!({"mcpServers":{
            "Docs":{"url":"https://first.example/mcp","headers":{"Authorization":"Bearer fixture-token"},
                "oauth":true,"oauthClientId":"fixture-client","oauthRedirectPort":8500}
        }}).to_string());
        let row = draft(None, &input, "server").unwrap();
        assert_eq!(row["label"], "Docs");
        assert_eq!(row["oauth"], true);
        assert_eq!(row["oauthRedirectPort"], 8500);
        config.write(&json!([row])).unwrap();
        let model_list = list(&config).unwrap();
        assert!(!model_list.contains("fixture-token"));
        assert!(!model_list.contains("first.example"));
        let proposal = serde_json::from_value(
            json!({"category":"mcp","operation":"save","targetId":"server"}),
        )
        .unwrap();
        let card = prepare(&config, proposal, "session", "turn").unwrap();
        assert!(!card.to_string().contains("fixture-token"));
        let unauthorized = serde_json::from_value(json!({"category":"mcp","operation":"save",
            "targetId":"server","values":{"headers":{"Authorization":"injected"}}}))
        .unwrap();
        assert!(prepare(&config, unauthorized, "session", "turn").is_err());
    }

    #[test]
    fn card_changes_preserve_other_services_and_reject_stale_or_cancelled_writes() {
        let directory = tempfile::tempdir().unwrap();
        let config = Config::new(
            directory.path().join("mcp.json"),
            directory.path().join("oauth.enc"),
        );
        let first = draft(None, &form("https://first.example/mcp"), "first").unwrap();
        let mut other = draft(None, &form("https://second.example/mcp"), "other").unwrap();
        config.write(&json!([first])).unwrap();
        assert!(
            config
                .edit_card_server("other", None, Some(other.clone()), || Ok(()))
                .is_err()
        );
        other["label"] = json!("Other");
        config.write(&json!([first, other])).unwrap();
        let mut edited = first.clone();
        edited["enabled"] = json!(false);
        assert!(
            config
                .edit_card_server("first", Some(&first), Some(edited.clone()), || Err(
                    "cancelled".into()
                ))
                .is_err()
        );
        config
            .edit_card_server("first", Some(&first), Some(edited.clone()), || Ok(()))
            .unwrap();
        assert!(
            config
                .edit_card_server("first", Some(&first), None, || Ok(()))
                .is_err()
        );
        assert_eq!(config.read().unwrap(), vec![edited, other]);
    }
}
