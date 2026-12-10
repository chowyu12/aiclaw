use rusqlite::named_params;
use serde::Deserialize;
use serde_json::{Value, json};

use super::{ERROR, NOT_FOUND, Store, account_for, has_table, lookup, now};

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Key {
    plugin_uuid: String,
    channel_id: String,
    connection_id: String,
    external_key: String,
}

pub(super) fn view(store: &Store) -> Result<Value, String> {
    let Some(db) = store.open(false)? else {
        return Ok(json!({"bindings":[]}));
    };
    if !has_table(&db, "channel_bindings").map_err(|_| ERROR)? {
        return Ok(json!({"bindings":[]}));
    }
    let mut statement = db
        .prepare(
            "SELECT b.plugin_uuid,b.channel_id,b.connection_id,b.external_key,
                COALESCE(c.name,''),COALESCE(b.display_name,''),COALESCE(b.thread_uuid,''),
                COALESCE(b.provider_id,0),COALESCE(b.model_name,''),b.allowed,
                COALESCE(b.approval_policy,'never'),COALESCE(b.allowed_tools,'[]'),b.last_message
           FROM channel_bindings b
           LEFT JOIN channel_connections c ON c.uuid=b.connection_id AND c.plugin_uuid=b.plugin_uuid
          ORDER BY b.updated_at DESC,b.id DESC",
        )
        .map_err(|_| ERROR)?;
    let rows = statement
        .query_map([], |row| {
            let policy: String = row.get(10)?;
            let tools: String = row.get(11)?;
            let tools = serde_json::from_str::<Vec<String>>(&tools).unwrap_or_default();
            Ok(json!({
                "pluginUuid":row.get::<_,String>(0)?,"channelId":row.get::<_,String>(1)?,
                "connectionId":row.get::<_,String>(2)?,"externalKey":row.get::<_,String>(3)?,
                "connectionName":row.get::<_,String>(4)?,"displayName":row.get::<_,String>(5)?,
                "sessionId":row.get::<_,String>(6)?,"providerId":row.get::<_,i64>(7)?,
                "model":row.get::<_,String>(8)?,"allowed":row.get::<_,bool>(9)?,
                "approvalPolicy":if policy == "bypass" { "bypass" } else { "never" },
                "allowedTools":tools,"lastMessage":row.get::<_,Option<String>>(12)?
            }))
        })
        .map_err(|_| ERROR)?;
    let view = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| ERROR)?;
    Ok(json!({"bindings":view}))
}

pub(super) fn update(store: &Store, params: &Value, allowed: bool) -> Result<Value, String> {
    let key: Key = serde_json::from_value(params.clone()).map_err(|_| "外部会话标识无效")?;
    let selection = if allowed {
        let provider = params["providerId"]
            .as_i64()
            .filter(|id| *id > 0)
            .ok_or("放行前请先选择模型渠道")?;
        let model = params["model"]
            .as_str()
            .map(str::trim)
            .filter(|model| !model.is_empty() && model.len() <= 200)
            .ok_or("放行前请先选择模型")?;
        let policy = params["approvalPolicy"].as_str().unwrap_or("never");
        if !matches!(policy, "never" | "bypass" | "") {
            return Err("无效的渠道审批策略".into());
        }
        Some((
            provider,
            model,
            if policy == "bypass" {
                "bypass"
            } else {
                "never"
            },
        ))
    } else {
        None
    };
    store.write(|db| {
        let plugin = lookup(db, &key.plugin_uuid)?.ok_or(NOT_FOUND)?;
        account_for(db, &plugin, &key.connection_id)?;
        if key.channel_id != plugin.bundle.channel() {
            return Err(NOT_FOUND.into());
        }
        let where_clause = "WHERE plugin_uuid=:plugin AND channel_id=:channel
              AND connection_id=:connection AND external_key=:external";
        let changed = if let Some((provider, model, policy)) = selection {
            db.execute(
                &format!(
                    "UPDATE channel_bindings SET allowed=1,provider_id=:provider,model_name=:model,
                   approval_policy=:policy,updated_at=:now {where_clause}"
                ),
                named_params! {":provider":provider,":model":model,":policy":policy,":now":now(),
                ":plugin":key.plugin_uuid,":channel":key.channel_id,
                ":connection":key.connection_id,":external":key.external_key},
            )
        } else {
            db.execute(
                &format!("UPDATE channel_bindings SET allowed=0,updated_at=:now {where_clause}"),
                named_params! {":now":now(),":plugin":key.plugin_uuid,":channel":key.channel_id,
                ":connection":key.connection_id,":external":key.external_key},
            )
        }
        .map_err(|_| ERROR)?;
        if changed != 1 {
            return Err("找不到该外部会话".into());
        }
        Ok(json!({}))
    })
}
