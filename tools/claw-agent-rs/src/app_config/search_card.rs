use std::path::PathBuf;

use serde_json::{Value, json};

use crate::search;

use super::{CANCELLED, Cards, LIFETIME, Proposal, validate_card};

pub(super) const TESTED: &str = "搜索引擎连接测试通过";
pub(super) const SAVED_DISABLED: &str = "搜索引擎已保存为停用，连接尚未验证";

pub(super) fn list(path: &std::path::Path) -> Result<String, String> {
    let list = search::list(path)?;
    let engines: Vec<_> = list["engines"].as_array().unwrap().iter().map(|engine| {
        json!({"id":engine["id"].to_string(),"name":engine["name"],"provider":engine["provider"],
            "enabled":engine["enabled"],"apiKeySet":engine["apiKeySet"]})
    }).collect();
    Ok(json!(engines).to_string())
}

pub(super) fn prepare(
    path: &std::path::Path,
    proposal: Proposal,
    session: &str,
    turn: &str,
) -> Result<Value, String> {
    let (operation, editable) = match proposal.operation.as_str() {
        "save" => ("保存配置", true),
        "default" => ("设为默认", true),
        "enable" => ("启用", false),
        "disable" => ("停用", false),
        "delete" => ("删除", false),
        "test" => ("测试连接", false),
        _ => return Err("配置操作无效".into()),
    };
    if (!editable && !proposal.values.is_empty())
        || proposal.values.iter().any(|(key, value)| {
            !matches!(key.as_str(), "name" | "provider" | "baseUrl") || !value.is_string()
        })
    {
        return Err("配置建议含有未知字段。API Key 只能在卡片中填写".into());
    }
    let engine = match proposal.target_id {
        Some(id) => {
            let id = id.parse::<i64>().map_err(|_| "搜索引擎 ID 无效")?;
            let mut listed = search::list(path)?;
            listed["engines"]
                .as_array_mut()
                .unwrap()
                .drain(..)
                .find(|engine| engine["id"] == id)
                .ok_or("搜索引擎不存在")?
        }
        None if editable => Value::Null,
        None => return Err("缺少搜索引擎 ID".into()),
    };
    let value = |key: &str, default: &str| {
        proposal
            .values
            .get(key)
            .unwrap_or(&engine[key])
            .as_str()
            .unwrap_or(default)
            .to_owned()
    };
    let fields = if editable {
        json!([
            {"key":"name","label":"名称","kind":"text","value":value("name","")},
            {"key":"provider","label":"搜索引擎","kind":"select","value":value("provider","tavily"),
                "choices":["tavily","serpapi","aliyun-iqs"]},
            {"key":"baseUrl","label":"服务地址","kind":"text","value":value("baseUrl","")},
            {"key":"apiKey","label":"API Key","kind":"password","value":"","secret":true,
                "isSet":engine["apiKeySet"] == true}
        ])
    } else {
        json!([])
    };
    Ok(
        json!({"sessionId":session,"turnId":turn,"targetId":engine["id"],"targetName":engine["name"],
        "category":"search","categoryLabel":"搜索引擎","operation":proposal.operation,"operationLabel":operation,
        "title":"应用配置","note":"密钥只在此卡片填写，不会发送给模型。保存会修改应用配置；工具在当前任务结束后重新挂载生效。",
        "fields":fields,"expiresAt":chrono::Utc::now().timestamp_millis() + LIFETIME.as_millis() as i64}),
    )
}

pub(crate) async fn respond(
    path: PathBuf,
    cards: Cards,
    id: String,
    input: Value,
    active: impl Fn(&Value) -> bool + Send + 'static,
) -> Result<String, String> {
    let _in_flight = cards.start(&id)?;
    let card = cards.snapshot(&id).ok_or("配置请求已结束或正在保存")?;
    validate_card(&card, &active)?;
    if card["category"] != "search" {
        return Err("配置响应路径无效".into());
    }
    if input["cancel"] == true {
        return cards.respond_with(&id, |card| {
            validate_card(card, &active)?;
            Ok(CANCELLED.into())
        });
    }
    let target = card["targetId"].as_i64();
    let operation = card["operation"].as_str().ok_or("配置操作无效")?.to_owned();
    let patch = match operation.as_str() {
        "save" | "default" => {
            let form = input["values"].as_object().ok_or("表单参数无效")?;
            if form.len() != 4
                || ["name", "provider", "baseUrl", "apiKey"]
                    .iter()
                    .any(|key| !form.get(*key).is_some_and(Value::is_string))
            {
                return Err("表单参数无效".into());
            }
            let mut patch = form.clone();
            if patch["apiKey"]
                .as_str()
                .is_none_or(|key| key.trim().is_empty())
            {
                patch.remove("apiKey");
            }
            Value::Object(patch)
        }
        _ => json!({}),
    };
    let draft = if matches!(operation.as_str(), "save" | "default" | "enable" | "test") {
        let db = path.clone();
        let draft =
            tokio::task::spawn_blocking(move || search::CardDraft::prepare(&db, target, patch))
                .await
                .map_err(|_| "读取搜索引擎配置失败")??;
        validate_card(&card, &active)?;
        let connected = draft.has_key() && draft.probe().await;
        if !connected && operation != "save" {
            return Err("搜索引擎连接测试未通过，请检查地址和 API Key".into());
        }
        Some((draft, connected))
    } else {
        None
    };
    tokio::task::spawn_blocking(move || {
        let _in_flight = _in_flight;
        cards.respond_with(&id, |card| {
            validate_card(card, &active)?;
            match operation.as_str() {
                "disable" => {
                    search::save(&path, json!({"id":target,"enabled":false}), true)?;
                }
                "delete" => {
                    search::delete(&path, target.ok_or("缺少搜索引擎 ID")?)?;
                }
                "test" => return Ok(TESTED.into()),
                "save" | "default" | "enable" => {
                    let (draft, connected) = draft.ok_or("读取搜索引擎配置失败")?;
                    draft.save(
                        &path,
                        connected,
                        operation == "enable",
                        operation == "default",
                    )?;
                    if !connected {
                        return Ok(SAVED_DISABLED.into());
                    }
                }
                _ => return Err("配置操作无效".into()),
            }
            Ok("已更新搜索引擎配置".into())
        })
    })
    .await
    .map_err(|_| "保存搜索引擎配置失败")?
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_config::{self, METHOD, Proposal};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::TcpListener,
        sync::{mpsc, oneshot},
    };

    #[tokio::test]
    async fn saving_without_credentials_keeps_engine_disabled() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("app.db");
        let cards = Cards::default();
        let proposal: Proposal = serde_json::from_value(json!({
            "category":"search","operation":"save","values":{"name":"Test"}
        }))
        .unwrap();
        let card = prepare(&db, proposal, "session", "turn").unwrap();
        assert_eq!(card["fields"][3]["kind"], "password");
        assert_eq!(card["fields"][3]["value"], "");
        let (events, mut shown) = mpsc::unbounded_channel();
        let (_interrupt, mut stop) = oneshot::channel();
        let notify = |event| {
            let _ = events.send(event);
        };
        let (_, receipt) = tokio::join!(
            async {
                let event: Value = shown.recv().await.unwrap();
                let id = event["id"].as_str().unwrap().to_owned();
                assert_eq!(event["method"], METHOD);
                assert_eq!(search::list(&db).unwrap()["engines"], json!([]));
                let input =
                    json!({"values":{"name":"Test","provider":"tavily","baseUrl":"","apiKey":""}});
                assert_eq!(
                    respond(db.clone(), cards.clone(), id, input, |_| true)
                        .await
                        .unwrap(),
                    SAVED_DISABLED
                );
            },
            app_config::wait(&cards, card, &mut stop, &notify)
        );
        assert!(receipt.unwrap().contains("saved disabled"));
        let settings = search::list(&db).unwrap();
        let engine = &settings["engines"][0];
        assert_eq!(engine["enabled"], false);
        assert_eq!(engine["apiKeySet"], false);
        assert!(cards.pending().is_empty());
    }

    #[test]
    fn model_arguments_cannot_supply_search_credentials() {
        let directory = tempfile::tempdir().unwrap();
        let proposal: Proposal = serde_json::from_value(json!({
            "category":"search","operation":"save","values":{"apiKey":"fixture-secret"}
        }))
        .unwrap();
        let db = directory.path().join("app.db");
        assert!(prepare(&db, proposal, "session", "turn").is_err());
        assert!(!db.exists());
    }

    #[tokio::test]
    async fn making_an_engine_default_requires_a_successful_probe() {
        let directory = tempfile::tempdir().unwrap();
        let db = directory.path().join("app.db");
        search::save(
            &db,
            json!({"name":"Original","provider":"tavily","enabled":true}),
            false,
        )
        .unwrap();
        for accepted in [false, true] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = String::new();
                while !request.contains("fixture-key") {
                    let mut buffer = [0; 1024];
                    let count = socket.read(&mut buffer).await.unwrap();
                    assert!(count > 0);
                    request.push_str(&String::from_utf8_lossy(&buffer[..count]));
                }
                let (status, body) = if accepted {
                    ("200 OK", r#"{"results":[]}"#)
                } else {
                    ("401 Unauthorized", "{}")
                };
                socket.write_all(format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len(),
                ).as_bytes()).await.unwrap();
            });
            let cards = Cards::default();
            let proposal: Proposal = serde_json::from_value(json!({
                "category":"search","operation":"default"
            }))
            .unwrap();
            let card = prepare(&db, proposal, "session", "turn").unwrap();
            let (events, mut shown) = mpsc::unbounded_channel();
            let (_interrupt, mut stop) = oneshot::channel();
            let notify = |event| {
                let _ = events.send(event);
            };
            let (_, receipt) = tokio::join!(
                async {
                    let event: Value = shown.recv().await.unwrap();
                    let id = event["id"].as_str().unwrap().to_owned();
                    let input = json!({"values":{"name":"New","provider":"tavily","baseUrl":address,"apiKey":"fixture-key"}});
                    let result =
                        respond(db.clone(), cards.clone(), id.clone(), input, |_| true).await;
                    if accepted {
                        assert!(result.is_ok());
                    } else {
                        assert!(result.is_err());
                        let settings = search::list(&db).unwrap();
                        assert_eq!(settings["engines"].as_array().unwrap().len(), 1);
                        assert_eq!(settings["engines"][0]["enabled"], true);
                        assert_eq!(cards.pending().len(), 1);
                        respond(
                            db.clone(),
                            cards.clone(),
                            id,
                            json!({"cancel":true}),
                            |_| true,
                        )
                        .await
                        .unwrap();
                    }
                },
                app_config::wait(&cards, card, &mut stop, &notify)
            );
            assert!(!receipt.unwrap().contains("fixture-key"));
            tokio::time::timeout(std::time::Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap();
        }
        let settings = search::list(&db).unwrap();
        assert_eq!(settings["engines"][0]["enabled"], false);
        assert_eq!(settings["engines"][1]["enabled"], true);
    }
}
