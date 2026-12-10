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

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct Route {
    pub(crate) plugin: String,
    pub(crate) connection: String,
    pub(crate) channel: String,
    pub(crate) external: String,
    pub(crate) session: String,
    pub(crate) provider: i64,
    pub(crate) model: String,
    pub(crate) title: String,
}

impl Store {
    pub(super) fn observe_telegram(
        &self,
        bot: &super::telegram::Bot,
        external: &str,
        display: &str,
        next_offset: i64,
    ) -> Result<Option<Route>, String> {
        self.write(|db| {
            // Advance the cursor before invoking the model or sending any reply.
            // An ambiguous shutdown must not cause a second reply.
            let Some(current) = super::telegram::bot(self, db, &bot.connection)? else {
                return Ok(None);
            };
            if current.token != bot.token {
                return Ok(None);
            }
            let advanced = db.execute(
                "INSERT INTO rust_telegram_offsets(connection_id,bot_key,next_offset) VALUES (?1,?2,?3)
                 ON CONFLICT(connection_id) DO UPDATE SET bot_key=excluded.bot_key,next_offset=excluded.next_offset
                 WHERE rust_telegram_offsets.bot_key<>excluded.bot_key
                    OR rust_telegram_offsets.next_offset<excluded.next_offset",
                rusqlite::params![bot.connection,bot.key(),next_offset],
            ).map_err(|_| ERROR)?;
            if advanced == 0 { return Ok(None); }
            observe_binding(db, &bot.plugin, "telegram", &bot.connection, external, display)
        })
    }

    pub(crate) fn attach_session(&self, route: &Route, session: &str) -> Result<bool, String> {
        self.write(|db| {
            let Some(current) = read_route(
                db,
                &route.plugin,
                &route.channel,
                &route.connection,
                &route.external,
            )?
            else {
                return Ok(false);
            };
            if current != *route {
                return Ok(false);
            }
            let changed = db
                .execute(
                    "UPDATE channel_bindings SET thread_uuid=?4,updated_at=?5
                 WHERE plugin_uuid=?1 AND channel_id=?6 AND connection_id=?2 AND external_key=?3",
                    rusqlite::params![
                        route.plugin,
                        route.connection,
                        route.external,
                        session,
                        now(),
                        route.channel
                    ],
                )
                .map_err(|_| ERROR)?;
            Ok(changed == 1)
        })
    }

    pub(super) fn telegram_route_active(
        &self,
        bot: &super::telegram::Bot,
        route: &Route,
    ) -> Result<bool, String> {
        let Some(db) = self.open(false)? else {
            return Ok(false);
        };
        let tx = db.unchecked_transaction().map_err(|_| ERROR)?;
        Ok(super::telegram::bot(self, &tx, &bot.connection)?
            .is_some_and(|current| current.token == bot.token)
            && read_route(
                &tx,
                &route.plugin,
                &route.channel,
                &route.connection,
                &route.external,
            )?
            .as_ref()
                == Some(route))
    }
}

pub(super) fn observe_binding(
    db: &rusqlite::Connection,
    plugin: &str,
    channel: &str,
    connection: &str,
    external: &str,
    display: &str,
) -> Result<Option<Route>, String> {
    db.execute(
        "INSERT INTO channel_bindings(plugin_uuid,channel_id,connection_id,external_key,display_name,
             allowed,approval_policy,last_message,created_at,updated_at)
         VALUES(?1,?2,?3,?4,?5,0,'never',?6,?6,?6)
         ON CONFLICT(plugin_uuid,channel_id,connection_id,external_key) DO UPDATE SET
             display_name=CASE WHEN excluded.display_name<>'' THEN excluded.display_name ELSE channel_bindings.display_name END,
             last_message=excluded.last_message, updated_at=excluded.updated_at",
        rusqlite::params![plugin,channel,connection,external,display,now()],
    ).map_err(|_| ERROR)?;
    read_route(db, plugin, channel, connection, external)
}

pub(super) fn read_route(
    db: &rusqlite::Connection,
    plugin: &str,
    channel: &str,
    connection: &str,
    external: &str,
) -> Result<Option<Route>, String> {
    use rusqlite::{OptionalExtension, params};
    db.query_row(
        "SELECT COALESCE(b.thread_uuid,''),b.provider_id,b.model_name,COALESCE(b.display_name,''),c.name
           FROM channel_bindings b JOIN channel_connections c ON c.uuid=b.connection_id AND c.plugin_uuid=b.plugin_uuid
                JOIN plugins p ON p.uuid=b.plugin_uuid
          WHERE b.plugin_uuid=?1 AND b.channel_id=?4 AND b.connection_id=?2
            AND b.external_key=?3 AND b.allowed AND p.enabled AND b.provider_id>0 AND TRIM(b.model_name)<>''",
        params![plugin,connection,external,channel],
        |row| {
            let other: String = row.get(3)?;
            let name: String = row.get(4)?;
            let title = if other.is_empty() { format!("{name} · {external}") }
                else if other.starts_with(&name) { other } else { format!("{name} · {other}") };
            Ok(Route {plugin:plugin.into(),connection:connection.into(),channel:channel.into(),external:external.into(),
                session:row.get(0)?,provider:row.get(1)?,model:row.get(2)?,title})
        },
    ).optional().map_err(|_| ERROR.into())
}
