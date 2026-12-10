#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use aiclaw_app_server::runtime::Runtime;
use serde_json::{Value, json};
use tauri::{Emitter, Manager, State, WebviewWindow};
use tauri_plugin_dialog::DialogExt;

const CONFIG_FIELDS: &[&str] = &[
    "providerId",
    "model",
    "contextWindow",
    "reasoningEffort",
    "reasoningSummary",
    "theme",
    "font",
    "fontSize",
    "language",
    "profile",
];

struct DesktopHost {
    runtime: Runtime,
    legacy_dir: PathBuf,
    preferences: PathBuf,
    config_write: Mutex<()>,
}

#[tauri::command]
async fn desktop_rpc(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    method: String,
    params: Value,
) -> Result<Value, String> {
    verify_window(&window)?;
    if !matches!(
        method.as_str(),
        "initialize"
            | "provider/list"
            | "provider/models"
            | "provider/create"
            | "provider/update"
            | "provider/delete"
            | "session/start"
            | "session/resume"
            | "session/list"
            | "session/listArchived"
            | "session/history"
            | "session/configure"
            | "session/rename"
            | "session/archive"
            | "session/work"
            | "session/queueEdit"
            | "session/recover"
            | "turn/start"
            | "turn/interrupt"
            | "approval/pending"
            | "approval/respond"
            | "changes/list"
            | "changes/undo"
            | "files/browse"
            | "files/preview"
            | "files/media"
            | "files/existingOutputs"
    ) {
        return Err("此操作尚未迁移到 Tauri 桌面端".into());
    }
    let runtime = host.runtime.clone();
    let request = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string();
    if let Some(catalog) = runtime.model_catalog_request(request.as_bytes()) {
        return decode_rpc_response(catalog.await);
    }
    let events = window.clone();
    let dispatch = tauri::async_runtime::spawn_blocking(move || {
        let dispatch = runtime.dispatch(request.as_bytes());
        if let Some(session) = &dispatch.queue_changed {
            runtime.notify_queue(session, &|event| {
                let _ = events.emit_to(events.label(), "aiclaw://agent-event", &event);
            });
        }
        dispatch
    })
    .await
    .map_err(|error| error.to_string())?;
    let response = decode_rpc_response(dispatch.response.ok_or("内核未返回响应")?)?;
    if let Some(pending) = dispatch.pending {
        tauri::async_runtime::spawn(pending.run(Arc::new(move |event| {
            let _ = window.emit_to(window.label(), "aiclaw://agent-event", &event);
        })));
    }
    Ok(response)
}

fn decode_rpc_response(response: Value) -> Result<Value, String> {
    if let Some(message) = response["error"]["message"].as_str() {
        return Err(message.to_owned());
    }
    Ok(response["result"].clone())
}

#[tauri::command]
async fn desktop_workspace_open(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    session_id: String,
    path: String,
    reveal: bool,
) -> Result<Value, String> {
    verify_window(&window)?;
    let runtime = host.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (target, safe_association) = runtime.workspace_open_target(&session_id, &path)?;
        if !reveal && safe_association {
            tauri_plugin_opener::open_path(&target, None::<&str>)
                .map_err(|error| error.to_string())?;
            return Ok(json!({"ok":true,"action":"open","detail":target}));
        }
        tauri_plugin_opener::reveal_item_in_dir(&target).map_err(|error| error.to_string())?;
        Ok(json!({"ok":true,"action":"reveal","detail":"已在文件管理器中显示此路径。"}))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
fn desktop_preferences(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    patch: Option<Value>,
) -> Result<Value, String> {
    verify_window(&window)?;
    let _guard = host
        .config_write
        .lock()
        .map_err(|error| error.to_string())?;
    let mut legacy = read_object(&host.legacy_dir.join("config.json"))?;
    legacy.retain(|key, _| CONFIG_FIELDS.contains(&key.as_str()));
    let mut preferences = read_object(&host.preferences)?;
    preferences.retain(|key, _| CONFIG_FIELDS.contains(&key.as_str()));
    if let Some(patch) = patch {
        let patch = patch.as_object().ok_or("无效的桌面配置")?;
        for (key, value) in patch {
            if !CONFIG_FIELDS.contains(&key.as_str()) {
                return Err(format!("此设置尚未迁移到 Tauri 桌面端：{key}"));
            }
            let valid = match key.as_str() {
                "providerId" | "contextWindow" | "fontSize" => value.is_u64(),
                "profile" => matches!(value.as_str(), Some("auto" | "always" | "bypass")),
                _ => value.is_string(),
            };
            if !valid {
                return Err(format!("无效的桌面配置：{key}"));
            }
        }
        preferences.extend(patch.clone());
        let parent = host.preferences.parent().ok_or("无效的配置路径")?;
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        let mut temp =
            tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
        serde_json::to_writer_pretty(&mut temp, &preferences).map_err(|error| error.to_string())?;
        temp.as_file()
            .sync_all()
            .map_err(|error| error.to_string())?;
        temp.persist(&host.preferences)
            .map_err(|error| error.to_string())?;
    }
    legacy.extend(preferences);
    host.runtime
        .set_desktop_policy(desktop_policy(legacy.get("profile")))?;
    Ok(Value::Object(legacy))
}

fn desktop_policy(value: Option<&Value>) -> &str {
    match value.and_then(Value::as_str) {
        Some(policy @ ("always" | "bypass")) => policy,
        _ => "auto",
    }
}

#[tauri::command]
fn desktop_groups(window: WebviewWindow, host: State<'_, DesktopHost>) -> Result<Value, String> {
    verify_window(&window)?;
    Ok(Value::Object(read_object(
        &host.legacy_dir.join("session-groups.json"),
    )?))
}

#[tauri::command]
async fn desktop_pick_directory(window: WebviewWindow) -> Result<Option<String>, String> {
    verify_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || {
        window
            .dialog()
            .file()
            .blocking_pick_folder()
            .map(|path| {
                path.into_path()
                    .map(|path| path.to_string_lossy().into_owned())
                    .map_err(|error| error.to_string())
            })
            .transpose()
    })
    .await
    .map_err(|error| error.to_string())?
}

fn read_object(path: &Path) -> Result<serde_json::Map<String, Value>, String> {
    match std::fs::read(path) {
        Ok(contents) => {
            serde_json::from_slice(&contents).map_err(|_| "桌面配置文件格式不正确".into())
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(serde_json::Map::new()),
        Err(error) => Err(error.to_string()),
    }
}

fn verify_window(window: &WebviewWindow) -> Result<(), String> {
    if window.label() != "main" {
        return Err("Desktop commands are limited to the main window".into());
    }
    let url = window.url().map_err(|error| error.to_string())?;
    if !matches!(
        (url.scheme(), url.host_str()),
        ("tauri", Some("localhost")) | ("http" | "https", Some("tauri.localhost"))
    ) {
        return Err("Desktop commands are limited to bundled application pages".into());
    }
    Ok(())
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let legacy_dir = app.path().config_dir()?.join("aiclaw");
            let preferences = app
                .path()
                .app_config_dir()?
                .join("desktop-preferences.json");
            let app_db = app.path().home_dir()?.join(".aiclaw").join("aiclaw.db");
            let runtime = Runtime::new(legacy_dir.join("agent-home"), Some(app_db));
            let preferences_config = read_object(&preferences);
            let legacy_config = read_object(&legacy_dir.join("config.json"));
            let policy = match (&preferences_config, &legacy_config) {
                (Ok(preferences), Ok(legacy)) => {
                    desktop_policy(preferences.get("profile").or_else(|| legacy.get("profile")))
                }
                _ => "always",
            };
            runtime.set_desktop_policy(policy)?;
            app.manage(DesktopHost {
                runtime,
                legacy_dir,
                preferences,
                config_write: Mutex::new(()),
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            desktop_rpc,
            desktop_preferences,
            desktop_groups,
            desktop_pick_directory,
            desktop_workspace_open
        ])
        .build(tauri::generate_context!())
        .expect("failed to start AIClaw desktop host")
        .run(|app, event| {
            if let tauri::RunEvent::ExitRequested { .. } = event {
                app.state::<DesktopHost>().runtime.interrupt_all();
            }
        });
}
