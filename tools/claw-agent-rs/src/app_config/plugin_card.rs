use serde_json::{Value, json};

use crate::runtime::Runtime;

use super::{CANCELLED, LIFETIME, Proposal, validate_card};

const EMAIL: &str = "aiclaw.email";
const APPLIED: &str = "已更新插件配置";
pub(super) const MAIL_TESTED: &str = "邮箱连接测试通过";
pub(super) const MAIL_FAILED: &str = "邮箱连接测试未通过，配置未修改";
pub(super) const MAIL_SAVED_UNVERIFIED: &str = "邮箱配置已保存，连接测试未通过";
const MAIL_PUBLIC_FIELDS: &[&str] = &[
    "address",
    "name",
    "username",
    "imap_host",
    "imap_port",
    "smtp_host",
    "smtp_port",
];

fn plugins(runtime: &Runtime) -> Result<Vec<Value>, String> {
    let mut result = runtime.configuration_plugin("plugin/list", json!({}))?;
    Ok(result["plugins"]
        .as_array_mut()
        .map(std::mem::take)
        .unwrap_or_default())
}

pub(super) fn list(runtime: &Runtime, mail_only: bool) -> Result<String, String> {
    let plugins: Vec<_> = plugins(runtime)?.into_iter().filter(|plugin| {
        !mail_only || plugin["pluginId"] == EMAIL
    }).map(|plugin| {
        let connections: Vec<_> = plugin["connections"].as_array().into_iter().flatten().map(|account| {
            json!({"id":account["uuid"],"name":account["name"],"missingConfig":account["missingConfig"]})
        }).collect();
        json!({"id":plugin["uuid"],"pluginId":plugin["pluginId"],"name":plugin["name"],
            "source":plugin["source"],"enabled":plugin["enabled"],"permissions":plugin["permissions"],
            "missingConfig":plugin["missingConfig"],"connections":connections})
    }).collect();
    Ok(json!(plugins).to_string())
}

pub(super) fn prepare(
    runtime: &Runtime,
    proposal: Proposal,
    session: &str,
    turn: &str,
) -> Result<Value, String> {
    let installing = proposal.category == "plugin" && proposal.operation == "install";
    let plugin = if installing {
        if proposal.target_id.is_some() || !proposal.values.is_empty() {
            return Err("插件目录只能在配置卡片中填写".into());
        }
        Value::Null
    } else {
        plugins(runtime)?
            .into_iter()
            .find(|plugin| {
                if proposal.category == "email" {
                    plugin["pluginId"] == EMAIL
                        && proposal
                            .target_id
                            .as_deref()
                            .is_none_or(|id| plugin["uuid"] == id)
                } else {
                    proposal
                        .target_id
                        .as_deref()
                        .is_some_and(|id| plugin["uuid"] == id)
                }
            })
            .ok_or("找不到插件")?
    };
    let is_mail = plugin["pluginId"] == EMAIL;
    let label = match proposal.operation.as_str() {
        "save" => "保存配置",
        "enable" => "启用",
        "disable" => "停用",
        "test" if is_mail => "测试连接",
        "delete" if plugin["source"] != "builtin" => "删除",
        "install" if installing => "安装插件",
        _ => return Err("此插件不支持该配置操作".into()),
    };
    let mut note = "密钥只在此卡片填写，不会发送给模型。保存会修改应用配置；工具在当前任务结束后重新挂载生效。".to_owned();
    let mut details = Vec::new();
    let mut connection = String::new();
    let fields = if installing {
        note = "安装将读取此目录的插件；启用后可能启动程序并获得插件声明的权限。".into();
        vec![json!({"key":"path","label":"插件目录","kind":"text","value":"","required":true})]
    } else if proposal.operation == "save" {
        let allowed = |key: &str| {
            if is_mail {
                MAIL_PUBLIC_FIELDS.contains(&key)
            } else {
                key == "connectionId"
            }
        };
        if proposal
            .values
            .iter()
            .any(|(key, value)| !allowed(key) || !value.is_string())
        {
            return Err("配置建议含有未知字段。凭据和插件设置只能在卡片填写".into());
        }
        let accounts = plugin["connections"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if plugin["channels"].as_u64().unwrap_or_default() > 0 {
            let selected = proposal
                .values
                .get("connectionId")
                .and_then(Value::as_str)
                .or_else(|| {
                    if accounts.len() == 1 {
                        accounts[0]["uuid"].as_str()
                    } else {
                        None
                    }
                })
                .ok_or("请选择已有渠道账号");
            let selected = selected?;
            let account = accounts
                .iter()
                .find(|account| account["uuid"] == selected)
                .ok_or("找不到渠道账号")?;
            connection = selected.to_owned();
            if let Some(name) = account["name"].as_str() {
                details.push(name.to_owned());
            }
        } else if proposal.values.contains_key("connectionId") {
            return Err("此插件没有渠道账号".into());
        }
        let config = runtime.configuration_plugin(
            "plugin/config",
            json!({
                "uuid":plugin["uuid"],"connectionId":connection
            }),
        )?;
        let specs = config["fields"].as_array().ok_or("插件配置格式无效")?;
        if is_mail
            && proposal.values.keys().any(|key| {
                !specs
                    .iter()
                    .any(|field| field["key"] == *key && field["secret"] != true)
            })
        {
            return Err("邮箱配置建议含有未知字段".into());
        }
        specs.iter().map(|field| {
            let key = field["key"].as_str().unwrap_or_default();
            let secret = field["secret"] == true;
            let prior = field["value"].as_str().unwrap_or_default();
            let value = if secret { "" } else { proposal.values.get(key).and_then(Value::as_str).unwrap_or(prior) };
            let description = field["description"].as_str().filter(|s| !s.is_empty()).unwrap_or(key);
            json!({"key":key,"label":description,"kind":if secret {"password"} else {"text"},
                "value":value,"secret":secret,"required":field["required"]==true,"isSet":field["isSet"]==true})
        }).collect()
    } else {
        if !proposal.values.is_empty() {
            return Err("此配置操作不接受字段".into());
        }
        Vec::new()
    };
    if let Some(permissions) = plugin["permissions"].as_array() {
        for permission in permissions.iter().filter_map(Value::as_str) {
            details.push(permission.to_owned());
        }
    }
    Ok(
        json!({"sessionId":session,"turnId":turn,"targetId":plugin["uuid"],"targetName":plugin["name"],
        "connectionId":connection,"category":if is_mail {"email"} else {"plugin"},
        "categoryLabel":if is_mail {"邮件"} else {"插件"},"operation":proposal.operation,
        "operationLabel":label,"title":"应用配置","note":note,"noteDetails":details,"fields":fields,
        "expiresAt":chrono::Utc::now().timestamp_millis() + LIFETIME.as_millis() as i64}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_card_masks_credentials_and_requires_a_new_code_for_new_servers() {
        let dir = tempfile::tempdir().unwrap();
        let runtime = Runtime::new(dir.path().join("agent"), Some(dir.path().join("app.db")))
            .with_desktop_mail();
        let bundled = plugins(&runtime)
            .unwrap()
            .into_iter()
            .find(|plugin| plugin["pluginId"] == EMAIL)
            .unwrap();
        let uuid = &bundled["uuid"];
        runtime.save_mail_card(json!({"uuid":uuid,"changes":{
            "address":"test@example.com","password":"fixture-code","imap_host":"imap.example.com"
        }})).unwrap();
        let proposal: Proposal = serde_json::from_value(json!({
            "category":"email","operation":"save","values":{"imap_host":"different.example.com"}
        }))
        .unwrap();
        let card = prepare(&runtime, proposal, "session", "turn").unwrap();
        let fields = card["fields"].as_array().unwrap();
        let password = fields.iter().find(|f| f["key"] == "password").unwrap();
        assert_eq!(password["value"], "");
        assert_eq!(password["isSet"], true);
        assert!(!card.to_string().contains("fixture-code"));
        assert!(!list(&runtime, true).unwrap().contains("fixture-code"));
        let form_values: serde_json::Map<_, _> = fields
            .iter()
            .map(|f| (f["key"].as_str().unwrap().into(), f["value"].clone()))
            .collect();
        let input = json!({"values":form_values});
        let changes = form(&card, &input)
            .unwrap()
            .into_iter()
            .collect::<std::collections::BTreeMap<_, _>>();
        assert!(!changes.contains_key("password"));
        assert!(
            runtime
                .save_mail_card(json!({"uuid":uuid,"changes":changes}))
                .is_err()
        );
        let saved = runtime
            .configuration_plugin("plugin/config", json!({"uuid":uuid}))
            .unwrap();
        assert_eq!(
            saved["fields"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["key"] == "imap_host")
                .unwrap()["value"],
            "imap.example.com"
        );
        let credential_proposal = serde_json::from_value(json!({
            "category":"email","operation":"save","values":{"password":"unsafe-proposal"}
        }))
        .unwrap();
        assert!(prepare(&runtime, credential_proposal, "session", "turn").is_err());
    }

    #[test]
    fn local_plugin_card_uses_user_selected_path_and_saves_fields_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("notes");
        let skills = source.join("skills/notes");
        std::fs::create_dir_all(&skills).unwrap();
        std::fs::write(
            skills.join("SKILL.md"),
            "---\nname: Notes\ndescription: Review notes\n---\nReview notes.\n",
        )
        .unwrap();
        std::fs::write(source.join("plugin.json"), r#"{
            "name":"Notes bundle","schema_version":1,"contributes":{"skills":[{"dir":"skills/notes"}]},
            "config":{"label":{"type":"string"},"token":{"type":"string","secret":true}}
        }"#).unwrap();
        let runtime = Runtime::new(
            dir.path().join("agent"),
            Some(dir.path().join("app/aiclaw.db")),
        )
        .with_desktop_mail();
        let input = json!({"category":"plugin","operation":"install"});
        let proposal: Proposal = serde_json::from_value(input.clone()).unwrap();
        let install = prepare(&runtime, proposal, "session", "turn").unwrap();
        assert_eq!(install["fields"][0]["value"], "");
        let rejected: Proposal = serde_json::from_value(
            json!({"category":"plugin","operation":"install","values":{"path":source}}),
        )
        .unwrap();
        assert!(prepare(&runtime, rejected, "session", "turn").is_err());
        runtime
            .configuration_plugin("plugin/install", json!({"path":source}))
            .unwrap();
        let plugin = plugins(&runtime)
            .unwrap()
            .into_iter()
            .find(|plugin| plugin["name"] == "Notes bundle")
            .unwrap();
        let uuid = plugin["uuid"].as_str().unwrap();
        let proposal: Proposal =
            serde_json::from_value(json!({"category":"plugin","operation":"save","targetId":uuid}))
                .unwrap();
        let card = prepare(&runtime, proposal, "session", "turn").unwrap();
        let values = json!({"values":{"label":"Notes","token":"test-only-token"}});
        let changes = form(&card, &values).unwrap();
        let fields: Vec<_> = changes
            .iter()
            .map(|(key, value)| (key.as_str(), *value))
            .collect();
        runtime.save_plugin_card_fields(uuid, "", &fields).unwrap();
        assert!(
            runtime
                .save_plugin_card_fields(uuid, "", &[("label", "Wrong"), ("undeclared", "bad")])
                .is_err()
        );
        let restored = runtime
            .configuration_plugin("plugin/config", json!({"uuid":uuid}))
            .unwrap();
        assert_eq!(restored["fields"][0]["value"], "Notes");
        assert!(restored["fields"][1]["value"].is_null());
        assert_eq!(restored["fields"][1]["isSet"], true);
        assert!(!list(&runtime, false).unwrap().contains("test-only-token"));
    }
}

fn form<'a>(card: &Value, input: &'a Value) -> Result<Vec<(String, &'a str)>, String> {
    let fields = card["fields"].as_array().ok_or("表单参数无效")?;
    let values = input["values"].as_object().ok_or("表单参数无效")?;
    if values.len() != fields.len() {
        return Err("表单参数无效".into());
    }
    let mut changes = Vec::new();
    for field in fields {
        let key = field["key"].as_str().ok_or("表单参数无效")?;
        let value = values
            .get(key)
            .and_then(Value::as_str)
            .ok_or("表单参数无效")?;
        if field["required"] == true && field["isSet"] != true && value.trim().is_empty() {
            return Err("请填写必填配置项".into());
        }
        if field["secret"] != true || !value.trim().is_empty() {
            changes.push((key.to_owned(), value));
        }
    }
    Ok(changes)
}

fn apply(runtime: &Runtime, card: &Value, input: &Value) -> Result<(), String> {
    validate_card(card, |card| runtime.active_configuration_turn(card))?;
    let uuid = card["targetId"].as_str().unwrap_or_default();
    let is_mail = card["category"] == "email";
    match card["operation"].as_str() {
        Some("save") => {
            let changes = form(card, input)?;
            if is_mail {
                runtime.save_mail_card(json!({
                    "uuid":uuid,"changes":changes.into_iter().collect::<std::collections::BTreeMap<_, _>>()
                }))?;
            } else {
                let changes: Vec<_> = changes
                    .iter()
                    .map(|(key, value)| (key.as_str(), *value))
                    .collect();
                let connection = card["connectionId"].as_str().unwrap_or_default();
                runtime.save_plugin_card_fields(uuid, connection, &changes)?;
            }
        }
        Some("install") => {
            let values = form(card, input)?;
            let (_, path) = values.first().ok_or("缺少插件目录")?;
            runtime.configuration_plugin("plugin/install", json!({"path":path}))?;
        }
        Some("delete") if !is_mail => {
            runtime.configuration_plugin("plugin/delete", json!({"uuid":uuid}))?;
        }
        Some("disable" | "enable") if !is_mail || card["operation"] == "disable" => {
            runtime.configuration_plugin(
                "plugin/toggle",
                json!({"uuid":uuid,"enabled":card["operation"] == "enable"}),
            )?;
        }
        Some("enable" | "test") if is_mail => {}
        _ => return Err("此插件不支持该配置操作".into()),
    }
    Ok(())
}

pub(crate) async fn respond(runtime: Runtime, id: String, input: Value) -> Result<String, String> {
    let cards = runtime.configuration_cards().clone();
    let _in_flight = cards.start(&id)?;
    let card = cards.snapshot(&id).ok_or("配置请求已结束或正在保存")?;
    validate_card(&card, |card| runtime.active_configuration_turn(card))?;
    if input["cancel"] == true {
        return cards.respond_with(&id, |_| Ok(CANCELLED.into()));
    }
    let applying = runtime.clone();
    let submitted = card.clone();
    // Installing a bundle may read many files. The turn can stop while this confirmed operation runs.
    tokio::task::spawn_blocking(move || apply(&applying, &submitted, &input))
        .await
        .map_err(|_| "无法保存插件配置")??;
    let mut receipt = APPLIED;
    let operation = card["operation"].as_str().unwrap_or_default();
    if card["category"] == "email" && operation != "disable" {
        let uuid = card["targetId"].as_str().ok_or("找不到桌面邮件插件")?;
        validate_card(&card, |card| runtime.active_configuration_turn(card))?;
        let connected = runtime
            .test_mail_card(uuid, operation != "test", card.clone())
            .await?;
        if operation == "test" {
            receipt = if connected { MAIL_TESTED } else { MAIL_FAILED };
        } else if !connected && operation == "save" {
            receipt = MAIL_SAVED_UNVERIFIED;
        } else if !connected {
            return Err("邮箱连接测试未通过，请检查配置后重试".into());
        }
    }
    cards.respond_with(&id, |card| {
        validate_card(card, |card| runtime.active_configuration_turn(card))?;
        Ok(receipt.into())
    })
}
