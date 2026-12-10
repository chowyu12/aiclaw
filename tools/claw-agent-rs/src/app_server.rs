use std::path::Path;

use serde::Deserialize;
use serde_json::{Value, json};

use crate::{session, session_store};

#[derive(Deserialize)]
struct Request {
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenameParams {
    session_id: String,
    title: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArchiveParams {
    session_id: String,
    archived: Option<bool>,
}

/// Dispatch one JSON-RPC frame for the stdio or in-process host.
pub fn handle_frame(line: &[u8], data_home: &Path, app_db: Option<&Path>) -> (Option<Value>, bool) {
    match serde_json::from_slice::<Value>(line) {
        Ok(frame) => match serde_json::from_value::<Request>(frame) {
            Ok(Request {
                id: Some(id),
                method,
                params,
            }) if id.is_string() || id.is_i64() => {
                let (response, shutdown) = dispatch(id, &method, params, data_home, app_db);
                (Some(response), shutdown)
            }
            Ok(Request { id: None, .. }) => (None, false),
            _ => (Some(error(Value::Null, -32600, "invalid request")), false),
        },
        Err(_) => (Some(error(Value::Null, -32700, "invalid JSON")), false),
    }
}

fn dispatch(
    id: Value,
    method: &str,
    params: Value,
    data_home: &Path,
    app_db: Option<&Path>,
) -> (Value, bool) {
    let result = match method {
        "initialize" => {
            json!({"version": env!("CARGO_PKG_VERSION"), "dataHome": data_home, "tools": []})
        }
        "usage/summary" => {
            let days = match params.get("days") {
                None | Some(Value::Null) if params.is_object() || params.is_null() => 30,
                Some(value) if value.is_i64() => value.as_i64().unwrap(),
                _ => return (error(id, -32602, "用量查询参数无效"), false),
            };
            match crate::usage::query(data_home, days) {
                Ok(summary) => summary,
                Err(message) => return (error(id, -32603, &message), false),
            }
        }
        "provider/list" => match crate::providers::list(app_db) {
            Ok(providers) => json!({"providers":providers}),
            Err(message) => return (error(id, -32603, &message), false),
        },
        "provider/create" | "provider/update" | "provider/delete" => {
            let outcome = match method {
                "provider/create" => crate::providers::create(app_db, params),
                "provider/update" => crate::providers::update(app_db, params),
                _ => crate::providers::delete(app_db, &params).map(|()| json!({})),
            };
            match outcome {
                Ok(result) => result,
                Err(message) => return (error(id, -32602, &message), false),
            }
        }
        "session/start" | "session/resume" | "session/configure" | "session/fork" => {
            let outcome = match method {
                "session/start" => session::start(data_home, params),
                "session/configure" => session::configure(data_home, app_db, params),
                "session/fork" => session::fork(data_home, &params, None),
                _ => session::resume(data_home, params),
            };
            match outcome {
                Ok(result) => result,
                Err(session::SessionError::Invalid(message)) => {
                    return (error(id, -32602, message), false);
                }
                Err(session::SessionError::InvalidDetail(message)) => {
                    return (error(id, -32602, &message), false);
                }
                Err(session::SessionError::Internal(message)) => {
                    return (error(id, -32603, &message), false);
                }
            }
        }
        "session/list" | "session/listArchived" => {
            match session_store::list_sessions(data_home, method == "session/listArchived") {
                Ok(sessions) => json!({"sessions": sessions}),
                Err(err) => return (error(id, -32603, &err.to_string()), false),
            }
        }
        "session/history" => {
            let Some(session_id) = params["sessionId"].as_str() else {
                return (error(id, -32602, "invalid params"), false);
            };
            match crate::history::stored_history(data_home, session_id) {
                Ok(Some(items)) if !items.is_empty() => json!({"items": items}),
                Ok(Some(_)) => json!({"items": null}),
                Ok(None) => return (error(id, -32603, "会话不存在"), false),
                Err(err) => return (error(id, -32603, &err.to_string()), false),
            }
        }
        "session/rename" => {
            let Ok(params) = serde_json::from_value::<RenameParams>(params) else {
                return (error(id, -32602, "invalid params"), false);
            };
            if params.session_id.is_empty() {
                return (error(id, -32602, "invalid params"), false);
            }
            let title = match session_store::normalize_title(params.title.as_deref().unwrap_or(""))
            {
                Ok(title) => title,
                Err(message) => return (error(id, -32602, message), false),
            };
            match session_store::rename(data_home, &params.session_id, title) {
                Ok(true) => json!({"sessionId": params.session_id, "title": title}),
                Ok(false) => return (error(id, -32602, "会话不存在"), false),
                Err(err) => return (error(id, -32603, &err.to_string()), false),
            }
        }
        "session/archive" => {
            let Ok(params) = serde_json::from_value::<ArchiveParams>(params) else {
                return (error(id, -32602, "invalid params"), false);
            };
            if params.session_id.is_empty() {
                return (error(id, -32602, "invalid params"), false);
            }
            match session_store::archive(
                data_home,
                &params.session_id,
                params.archived.unwrap_or(false),
            ) {
                Ok(sessions) => json!({"sessions": sessions}),
                Err(err) => return (error(id, -32603, &err.to_string()), false),
            }
        }
        "session/delete" => {
            let Some(session) = params["sessionId"].as_str().filter(|id| !id.is_empty()) else {
                return (error(id, -32602, "需要会话 ID"), false);
            };
            match session_store::delete(data_home, session, |_| {}) {
                Ok(deleted) => json!({"deleted":deleted}),
                Err(err) => return (error(id, -32603, &err.to_string()), false),
            }
        }
        "shutdown" => json!({}),
        _ => return (error(id, -32601, "method not found"), false),
    };
    (
        json!({"jsonrpc": "2.0", "id": id, "result": result}),
        method == "shutdown",
    )
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}
