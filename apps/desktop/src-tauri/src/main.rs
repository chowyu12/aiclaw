#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::{
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use aiclaw_app_server::runtime::Runtime;
use serde_json::{Value, json};
use tauri::{Emitter, Manager, State, WebviewWindow, path::BaseDirectory};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;

mod browser;
mod browser_install;
mod command_runner;
mod computer_overlay;
mod diagnostics;
mod freefall;
mod freefall_brain;
mod freefall_check;
mod groups;
mod stop_shortcut;
mod updater;
mod window_layout;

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
    "codeMode",
    "profile",
    "sandboxCommands",
    "roles",
    "browser",
    "browserBackend",
    "browserPairToken",
];
const AGENT_EVENT: &str = "aiclaw://agent-event";
const BROWSER_BRIDGE_EVENT: &str = "aiclaw://browser-bridge";
const COMPUTER_STATUS_EVENT: &str = "aiclaw://computer-status";

struct DesktopHost {
    runtime: Runtime,
    commands: command_runner::Runner,
    browser: Arc<browser::DesktopBrowser>,
    legacy_dir: PathBuf,
    preferences: PathBuf,
    config_write: Mutex<()>,
    default_workspace: PathBuf,
    exiting: AtomicBool,
    stop_shortcut_registered: bool,
}

#[tauri::command]
fn desktop_preview_layout(
    window: WebviewWindow,
    layout: State<'_, window_layout::PreviewLayout>,
    open: bool,
) -> Result<(), String> {
    verify_window(&window)?;
    layout.set_open(&window, open).map_err(|error| error.to_string())
}

#[tauri::command]
async fn desktop_computer_control(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    action: String,
) -> Result<Value, String> {
    verify_window(&window)?;
    match action.as_str() {
        "status" => Ok(host.runtime.computer_status()),
        "diagnose" | "setup" => {
            let mut result = host.runtime.computer_diagnostics().await?;
            result["platform"] = json!(if cfg!(target_os = "macos") {
                "darwin"
            } else {
                std::env::consts::OS
            });
            #[cfg(target_os = "macos")]
            if action == "setup" && result["loaded"] == true && result["available"] != true {
                window.state::<Arc<freefall::Embedded>>().request_permission()?;
                let url = if result["accessibility"] != true {
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
                } else {
                    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
                };
                tauri_plugin_opener::open_url(url, None::<&str>).map_err(|_| "无法打开 macOS 权限设置")?;
            }
            Ok(result)
        }
        "pause" | "resume" | "stop" => {
            apply_desktop_control(window.app_handle().clone(), action).await
        }
        _ => Err("无效的桌面控制操作".into()),
    }
}

async fn apply_desktop_control(app: tauri::AppHandle, action: String) -> Result<Value, String> {
    let runtime = app.state::<DesktopHost>().runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let affected = runtime.control_computer(&action)?;
        let status = runtime.computer_status();
        let _ = app.emit_to("main", COMPUTER_STATUS_EVENT, &status);
        for session in affected {
            runtime.notify_queue(&session, &|event| {
                let _ = app.emit_to("main", AGENT_EVENT, &event);
            });
        }
        Ok(status)
    })
    .await
    .map_err(|_| "无法更新桌面控制状态")?
}

#[tauri::command]
async fn desktop_run_command(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    id: String,
    session_id: String,
    command: String,
) -> Result<bool, String> {
    verify_window(&window)?;
    let runtime = host.runtime.clone();
    let workspace_session = session_id.clone();
    let cwd = tauri::async_runtime::spawn_blocking(move || runtime.command_workspace(&workspace_session))
        .await
        .map_err(|_| "无法读取会话工作区")??;
    verify_window(&window)?;
    if host.exiting.load(Ordering::Acquire) {
        return Err("应用正在退出".into());
    }
    host.commands.start(window, id, session_id, &command, &cwd)?;
    Ok(true)
}

#[tauri::command]
async fn desktop_stop_command(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    id: String,
    session_id: String,
) -> Result<bool, String> {
    verify_window(&window)?;
    let commands = host.commands.clone();
    tauri::async_runtime::spawn_blocking(move || commands.stop(&id, &session_id))
        .await
        .map_err(|_| "无法停止命令".into())
}

#[tauri::command]
async fn desktop_rpc(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    method: String,
    mut params: Value,
) -> Result<Value, String> {
    verify_window(&window)?;
    if !matches!(
        method.as_str(),
        "initialize"
            | "provider/list"
            | "provider/models"
            | "provider/autoMark"
            | "provider/create"
            | "provider/update"
            | "provider/delete"
            | "session/start"
            | "session/resume"
            | "session/list"
            | "session/listArchived"
            | "session/search"
            | "session/search/cancel"
            | "session/history"
            | "session/context"
            | "session/configure"
            | "session/rename"
            | "session/archive"
            | "session/fork"
            | "session/delete"
            | "session/work"
            | "goal/set"
            | "goal/update"
            | "session/queueEdit"
            | "session/recover"
            | "turn/start"
            | "turn/interrupt"
            | "approval/pending"
            | "approval/respond"
            | "question/pending"
            | "question/respond"
            | "configuration/pending"
            | "configuration/respond"
            | "schedule/list"
            | "schedule/save"
            | "schedule/toggle"
            | "schedule/delete"
            | "usage/summary"
            | "changes/list"
            | "changes/undo"
            | "files/browse"
            | "files/preview"
            | "files/media"
            | "files/existingOutputs"
            | "files/listAttachments"
            | "search/list"
            | "search/create"
            | "search/update"
            | "search/delete"
            | "search/test"
            | "memory/read"
            | "memory/save"
            | "skills/list"
            | "skills/toggle"
            | "skills/remove"
            | "mcp/read"
            | "mcp/write"
            | "mcp/probe"
            | "provider/copilot/connect"
            | "provider/chatgpt/connect"
            | "provider/chatgpt/disconnect"
            | "mcp/oauth/login"
            | "mcp/oauth/status"
            | "mcp/oauth/logout"
            | "plugin/list"
            | "plugin/contributions"
            | "plugin/config"
            | "plugin/setConfig"
            | "plugin/saveEmail"
            | "plugin/install"
            | "plugin/delete"
            | "plugin/toggle"
            | "plugin/emailTest"
            | "wechat/loginStart"
            | "wechat/loginPoll"
            | "channel/status"
            | "channel/bindings"
            | "channel/authorize"
            | "channel/revoke"
            | "channel/connectionCreate"
            | "channel/connectionRename"
            | "channel/connectionDelete"
    ) {
        return Err("此操作尚未迁移到 Tauri 桌面端".into());
    }
    if method == "session/start" && !params["projectId"].is_null() {
        let app = window.app_handle().clone();
        return tauri::async_runtime::spawn_blocking(move || {
            start_project_session(&app.state::<DesktopHost>(), params)
        })
        .await
        .map_err(|_| "无法创建项目会话")?;
    }
    if method == "session/start"
        && let Some(input) = params.as_object_mut()
        && input.get("workdir").is_none_or(|value| {
            value.is_null() || value.as_str().is_some_and(|path| path.trim().is_empty())
        })
    {
        input.insert("workdir".into(), json!(host.default_workspace));
    }
    if method == "provider/copilot/connect" {
        if params["phase"] == "browser" {
            return tauri_plugin_opener::open_url("https://github.com/login/device", None::<&str>)
                .map(|_| Value::Null).map_err(|_| "无法打开 GitHub 授权浏览器".into());
        }
        return host.runtime.connect_copilot_provider(params).await;
    }
    if method == "provider/chatgpt/disconnect" {
        let id = params["providerId"].as_i64().ok_or("无效的模型服务 ID")?;
        return host.runtime.disconnect_chatgpt_provider(id).await;
    }
    if method == "provider/chatgpt/connect" {
        return host.runtime.connect_chatgpt_provider(params, |url| {
            tauri_plugin_opener::open_url(url, None::<&str>)
                .map_err(|_| "无法打开浏览器进行 ChatGPT 授权".into())
        }).await;
    }
    let runtime = host.runtime.clone();
    let request = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params}).to_string();
    if let Some(catalog) = runtime.model_catalog_request(request.as_bytes()) {
        return decode_rpc_response(catalog.await);
    }
    let search_events = window.clone();
    if let Some(search) = runtime.session_search_request(
        request.as_bytes(),
        Arc::new(move |event| {
            let _ = search_events.emit_to(search_events.label(), "aiclaw://agent-event", &event);
        }),
    ) {
        return decode_rpc_response(search.await);
    }
    if let Some(probe) = runtime.search_probe_request(request.as_bytes()) {
        return decode_rpc_response(probe.await);
    }
    if let Some(configure) = runtime.configuration_request(request.as_bytes(), Some(|url| {
        tauri_plugin_opener::open_url(url, None::<&str>)
            .map_err(|_| "无法打开浏览器进行 MCP 授权".into())
    })) {
        return decode_rpc_response(configure.await);
    }
    if let Some(login) = runtime.wechat_login_request(request.as_bytes()) {
        return decode_rpc_response(login.await);
    }
    if let Some(probe) = runtime.desktop_mail_probe(request.as_bytes()) {
        return decode_rpc_response(probe.await);
    }
    if let Some(probe) = runtime.mcp_probe_request(request.as_bytes()) {
        return decode_rpc_response(probe.await);
    }
    if let Some(oauth) = runtime.mcp_oauth_request(request.as_bytes()) {
        let mut result = decode_rpc_response(oauth.await)?;
        if let Some(url) = result
            .as_object_mut()
            .and_then(|object| object.remove("authorizationUrl"))
            && let Some(url) = url.as_str()
            && tauri_plugin_opener::open_url(url, None::<&str>).is_err()
        {
            if let Some(resource) = params["url"].as_str() {
                runtime.cancel_mcp_oauth(resource);
            }
            return Err("无法打开浏览器进行 MCP 授权".into());
        }
        return Ok(result);
    }
    let events = window.clone();
    let lifecycle_source = params["sessionId"].as_str().unwrap_or_default().to_owned();
    let dispatch = tauri::async_runtime::spawn_blocking(move || {
        let dispatch = runtime.dispatch(request.as_bytes());
        if matches!(method.as_str(), "session/fork" | "session/delete")
            && let Some(result) = dispatch
                .response
                .as_ref()
                .and_then(|frame| frame.get("result"))
            && let Err(error) = update_session_groups(
                &events.state::<DesktopHost>(),
                &method,
                &lifecycle_source,
                result,
            )
        {
            eprintln!("Failed to update desktop groups: {error}");
        }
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
async fn desktop_stage_attachment(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    request: tauri::ipc::Request<'_>,
) -> Result<Value, String> {
    verify_window(&window)?;
    let header = |key| {
        request
            .headers()
            .get(key)
            .and_then(|value| value.to_str().ok())
            .filter(|value| value.len() <= 2048)
            .ok_or("附件上传参数无效")
    };
    let name = url::form_urlencoded::parse(header("x-aiclaw-filename")?.as_bytes())
        .next()
        .map(|(_, name)| name.into_owned())
        .ok_or("缺少附件名称")?;
    let session_id = header("x-aiclaw-session")?.to_owned();
    let bytes = binary_body(
        request.body(),
        aiclaw_app_server::runtime::MAX_ATTACHMENT_BYTES,
    )?;
    let runtime = host.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        runtime.stage_attachment(&session_id, &name, &bytes)
    })
    .await
    .map_err(|error| error.to_string())?
}

fn binary_body(body: &tauri::ipc::InvokeBody, limit: usize) -> Result<Vec<u8>, String> {
    match body {
        tauri::ipc::InvokeBody::Raw(bytes) if bytes.len() <= limit => Ok(bytes.clone()),
        tauri::ipc::InvokeBody::Json(Value::Array(bytes)) if bytes.len() <= limit => bytes
            .iter()
            .map(|byte| byte.as_u64().and_then(|value| u8::try_from(value).ok()))
            .collect::<Option<Vec<_>>>()
            .ok_or_else(|| "上传内容无效".into()),
        tauri::ipc::InvokeBody::Raw(_) | tauri::ipc::InvokeBody::Json(Value::Array(_)) => {
            Err(format!("上传内容超过 {} MiB", limit / (1024 * 1024)))
        }
        _ => Err("上传内容无效".into()),
    }
}

#[tauri::command]
async fn desktop_transcribe_voice(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    request: tauri::ipc::Request<'_>,
) -> Result<String, String> {
    verify_window(&window)?;
    let wav = binary_body(request.body(), aiclaw_app_server::runtime::MAX_AUDIO_BYTES)?;
    host.runtime.transcribe_voice(wav).await
}

#[tauri::command]
async fn desktop_stage_audio(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    name: String,
    data: String,
) -> Result<String, String> {
    verify_window(&window)?;
    let runtime = host.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || runtime.stage_audio(&name, &data))
        .await
        .map_err(|_| "无法保存音频附件")?
}

#[tauri::command]
async fn desktop_save_attachment(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    session_id: String,
    id: String,
) -> Result<(), String> {
    verify_window(&window)?;
    let runtime = host.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (name, bytes) = runtime.attachment_original(&session_id, &id)?;
        let Some(destination) = window
            .dialog()
            .file()
            .set_file_name(name)
            .blocking_save_file()
        else {
            return Ok(());
        };
        let destination = destination.into_path().map_err(|error| error.to_string())?;
        let parent = destination.parent().ok_or("保存路径无效")?;
        let mut temp =
            tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
        temp.write_all(&bytes)
            .and_then(|_| temp.as_file().sync_all())
            .map_err(|error| error.to_string())?;
        temp.persist(destination)
            .map_err(|error| error.to_string())?;
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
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
async fn desktop_workspace_git(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    session_id: String,
    request: Value,
) -> Result<Value, String> {
    verify_window(&window)?;
    host.runtime.workspace_git(session_id, request).await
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
    let save = patch.is_some();
    if let Some(patch) = patch {
        let patch = patch.as_object().ok_or("无效的桌面配置")?;
        for (key, value) in patch {
            if key == "browserPairToken" || !CONFIG_FIELDS.contains(&key.as_str()) {
                return Err(format!("此设置尚未迁移到 Tauri 桌面端：{key}"));
            }
            let valid = match key.as_str() {
                "providerId" | "contextWindow" | "fontSize" => value.is_u64(),
                "roles" => valid_roles(value),
                "profile" => matches!(value.as_str(), Some("auto" | "on-write" | "always" | "bypass")),
                "browser" | "codeMode" | "sandboxCommands" => value.is_boolean(),
                "browserBackend" => matches!(value.as_str(), Some("builtin" | "extension")),
                _ => value.is_string(),
            };
            if !valid {
                return Err(format!("无效的桌面配置：{key}"));
            }
        }
        preferences.extend(patch.clone());
    }
    sync_browser(
        &host.browser,
        &legacy,
        &mut preferences,
        &host.preferences,
        save,
    )?;
    legacy.extend(preferences);
    let sandbox_commands = legacy.get("sandboxCommands").and_then(Value::as_bool).unwrap_or(true);
    legacy.insert("sandboxCommands".into(), Value::Bool(sandbox_commands));
    host.runtime.set_desktop_command_sandbox(sandbox_commands);
    host.runtime
        .set_desktop_policy(desktop_policy(legacy.get("profile")))?;
    host.runtime.set_desktop_roles(
        legacy
            .get("roles")
            .filter(|roles| valid_roles(roles))
            .cloned(),
    );
    host.runtime.set_desktop_chat_preferences(
        legacy.get("codeMode").and_then(Value::as_bool).unwrap_or(false),
        legacy.get("language").and_then(Value::as_str) != Some("zh-CN"),
    );
    Ok(Value::Object(legacy))
}

fn write_preferences(
    path: &Path,
    preferences: &serde_json::Map<String, Value>,
) -> Result<(), String> {
    let parent = path.parent().ok_or("无效的配置路径")?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let mut temp = tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    serde_json::to_writer_pretty(&mut temp, preferences).map_err(|error| error.to_string())?;
    temp.as_file()
        .sync_all()
        .map_err(|error| error.to_string())?;
    temp.persist(path).map_err(|error| error.to_string())?;
    Ok(())
}

fn sync_browser(
    browser: &browser::DesktopBrowser,
    legacy: &serde_json::Map<String, Value>,
    preferences: &mut serde_json::Map<String, Value>,
    path: &Path,
    mut save: bool,
) -> Result<(), String> {
    let field = |key| preferences.get(key).or_else(|| legacy.get(key));
    let enabled = field("browser").and_then(Value::as_bool) == Some(true);
    let extension = field("browserBackend").and_then(Value::as_str) == Some("extension");
    let token = if enabled && extension {
        match field("browserPairToken")
            .and_then(Value::as_str)
            .filter(|token| {
                (24..=128).contains(&token.len())
                    && token
                        .bytes()
                        .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
            }) {
            Some(token) => Some(token.to_owned()),
            None => {
                let token = browser::extension::new_token()?;
                preferences.insert("browserPairToken".into(), json!(token));
                save = true;
                Some(token)
            }
        }
    } else {
        None
    };
    if save {
        write_preferences(path, preferences)?;
    }
    browser.extension.configure(token);
    browser.configure(enabled && !extension);
    Ok(())
}

fn browser_extension_path(app: &tauri::AppHandle) -> Option<PathBuf> {
    let bundled = app
        .path()
        .resolve("browser-extension", BaseDirectory::Resource)
        .ok();
    bundled
        .filter(|path| path.join("manifest.json").is_file())
        .or_else(|| {
            let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../browser-extension");
            std::fs::canonicalize(source)
                .ok()
                .filter(|path| path.join("manifest.json").is_file())
        })
}

fn extension_view(app: &tauri::AppHandle, mut state: Value) -> Value {
    state["extensionManualSetup"] = json!(true);
    state["browsers"] = json!(browser_install::installed());
    state["extensionDir"] = json!(
        browser_extension_path(app)
            .and_then(|path| path.into_os_string().into_string().ok())
            .unwrap_or_default()
    );
    state
}

#[tauri::command]
fn desktop_browser_bridge(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    action: String,
) -> Result<Value, String> {
    verify_window(&window)?;
    let bridge = &host.browser.extension;
    match action.as_str() {
        "status" => Ok(extension_view(
            window.app_handle(),
            bridge.status().borrow().clone(),
        )),
        "repair" => {
            let _guard = host.config_write.lock().map_err(|_| "无法保存桌面配置")?;
            let legacy = read_object(&host.legacy_dir.join("config.json"))?;
            let mut preferences = read_object(&host.preferences)?;
            let token = browser::extension::new_token()?;
            preferences.insert("browserPairToken".into(), json!(token));
            sync_browser(
                &host.browser,
                &legacy,
                &mut preferences,
                &host.preferences,
                true,
            )?;
            Ok(json!(token))
        }
        "reveal" => {
            let directory =
                browser_extension_path(window.app_handle()).ok_or("找不到浏览器扩展目录")?;
            tauri_plugin_opener::open_path(directory, None::<&str>)
                .map_err(|_| "无法打开浏览器扩展目录")?;
            Ok(Value::Null)
        }
        _ => Err("无效的浏览器扩展操作".into()),
    }
}

#[tauri::command]
async fn desktop_open_browser_extensions(
    window: WebviewWindow,
    browser_id: String,
) -> Result<(), String> {
    verify_window(&window)?;
    tauri::async_runtime::spawn_blocking(move || browser_install::open_extensions(&browser_id))
        .await
        .map_err(|_| "无法打开浏览器扩展页")?
}

fn valid_roles(value: &Value) -> bool {
    value.as_object().is_some_and(|roles| {
        roles.iter().all(|(role, model)| {
            matches!(role.as_str(), "image" | "vision" | "stt" | "tts")
                && model.as_object().is_some_and(|fields| fields.len() == 2)
                && model["providerId"].as_u64().is_some()
                && model["model"]
                    .as_str()
                    .is_some_and(|name| name.len() <= 512)
        })
    })
}

fn desktop_policy(value: Option<&Value>) -> &str {
    match value.and_then(Value::as_str) {
        Some(policy @ ("on-write" | "always" | "bypass")) => policy,
        _ => "auto",
    }
}

#[tauri::command]
fn desktop_groups(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    request: Option<Value>,
) -> Result<Value, String> {
    verify_window(&window)?;
    let _guard = host.config_write.lock().map_err(|_| "无法读取会话分组")?;
    let path = host.legacy_dir.join("session-groups.json");
    let mut saved = groups::normalize(read_object(&path)?);
    if let Some(request) = request {
        let sessions = if groups::adopt_workspace(&saved, &request).is_some() {
            let dispatch = host.runtime.dispatch(
                br#"{"jsonrpc":"2.0","id":1,"method":"session/list","params":{}}"#,
            );
            let result = decode_rpc_response(dispatch.response.ok_or("无法读取会话列表")?)?;
            result["sessions"]
                .as_array()
                .ok_or("无法读取会话列表")?
                .clone()
        } else {
            Vec::new()
        };
        groups::apply(&mut saved, &request, &sessions)?;
        write_preferences(&path, saved.as_object().unwrap())?;
    }
    Ok(saved)
}

fn start_project_session(host: &DesktopHost, mut params: Value) -> Result<Value, String> {
    let project = params["projectId"]
        .as_str()
        .filter(|id| !id.is_empty())
        .ok_or("无效的项目 ID")?
        .to_owned();
    let _guard = host.config_write.lock().map_err(|_| "无法读取会话分组")?;
    let path = host.legacy_dir.join("session-groups.json");
    let mut saved = groups::normalize(read_object(&path)?);
    let workspace =
        groups::project_workspace(&saved, &project, &params["workdir"], &host.default_workspace)?;
    params["workdir"] = json!(workspace);
    let request = json!({"jsonrpc":"2.0","id":1,"method":"session/start","params":params}).to_string();
    let dispatch = host.runtime.dispatch(request.as_bytes());
    let result = decode_rpc_response(dispatch.response.ok_or("无法创建项目会话")?)?;
    let session = result["sessionId"].as_str().ok_or("新会话缺少 ID")?;
    let assignment = json!({"action":"assign","sessionId":session,"groupId":project});
    let persist = groups::apply(&mut saved, &assignment, &[])
        .and_then(|()| write_preferences(&path, saved.as_object().unwrap()));
    if let Err(error) = persist {
        // The failed assignment should not leave an ungrouped empty chat visible after retrying.
        let rollback = json!({"jsonrpc":"2.0","id":1,"method":"session/delete","params":{"sessionId":session}}).to_string();
        let deleted = host.runtime.dispatch(rollback.as_bytes()).response.is_some_and(|reply| {
            reply["result"]["deleted"].as_array().is_some_and(|ids| ids.iter().any(|id| id == session))
        });
        if !deleted {
            return Err(format!("未能保存项目归属，也无法撤销新会话：{session}。{error}"));
        }
        return Err(error);
    }
    Ok(result)
}

fn update_session_groups(
    host: &DesktopHost,
    method: &str,
    source: &str,
    result: &Value,
) -> Result<(), String> {
    let _guard = host.config_write.lock().map_err(|_| "无法读取会话分组")?;
    let path = host.legacy_dir.join("session-groups.json");
    let mut groups = read_object(&path)?;
    let inherited = groups
        .get("assignments")
        .and_then(|assignments| assignments[source].as_str())
        .filter(|id| {
            groups
                .get("groups")
                .and_then(Value::as_array)
                .is_some_and(|list| list.iter().any(|group| group["id"] == *id))
        })
        .map(str::to_owned);
    let Some(assignments) = groups.get_mut("assignments").and_then(Value::as_object_mut) else {
        return Ok(());
    };
    let mut changed = false;
    if method == "session/fork" {
        if let (Some(group), Some(target)) = (inherited, result["sessionId"].as_str()) {
            assignments.insert(target.into(), json!(group));
            changed = true;
        }
    } else if let Some(deleted) = result["deleted"].as_array() {
        for id in deleted.iter().filter_map(Value::as_str) {
            changed |= assignments.remove(id).is_some();
        }
    }
    if changed {
        write_preferences(&path, &groups)?;
    }
    Ok(())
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

async fn run_scheduled(
    app: tauri::AppHandle,
    id: String,
    automatic: bool,
) -> Result<String, String> {
    let native = app.clone();
    let (runtime, result, chinese) = tauri::async_runtime::spawn_blocking(move || {
        let host = native.state::<DesktopHost>();
        let runtime = host.runtime.clone();
        let mut chinese = false;
        let result = (|| -> Result<_, String> {
            if host.exiting.load(Ordering::Acquire) {
                return Err("应用正在退出".into());
            }
            let model = {
                let _config = host.config_write.lock().map_err(|_| "无法读取应用配置")?;
                let mut merged = read_object(&host.legacy_dir.join("config.json"))?;
                merged.extend(read_object(&host.preferences)?);
                chinese = merged.get("language").is_some_and(|language| language == "zh-CN");
                json!({
                    "providerId":merged.get("providerId").and_then(Value::as_i64).unwrap_or(0),
                    "model":merged.get("model").and_then(Value::as_str).unwrap_or(""),
                    "contextWindow":merged.get("contextWindow").and_then(Value::as_u64).unwrap_or(0),
                    "reasoningEffort":merged.get("reasoningEffort").and_then(Value::as_str).unwrap_or("medium")
                })
            };
            let (session, pending) =
                runtime.run_schedule(&id, automatic, model, &host.default_workspace)?;
            if pending.created_schedule_session() {
                let tag_session = || -> Result<(), String> {
                    let _config = host.config_write.lock().map_err(|_| "无法读取会话分组")?;
                    let path = host.legacy_dir.join("session-groups.json");
                    let mut saved = groups::normalize(read_object(&path)?);
                    if groups::mark_scheduled(&mut saved, &session) {
                        write_preferences(&path, saved.as_object().ok_or("会话分组无效")?)?;
                    }
                    Ok(())
                };
                if let Err(error) = tag_session() {
                    eprintln!("无法标记定时任务会话：{error}");
                }
            }
            Ok((session, pending))
        })();
        runtime.emit_schedules(&|event| {
            let _ = native.emit_to("main", AGENT_EVENT, &event);
        });
        (runtime, result, chinese)
    }).await.map_err(|_| "无法启动定时任务")?;
    let (session, pending) = result?;
    if app.state::<DesktopHost>().exiting.load(Ordering::Acquire) {
        runtime.interrupt_all();
    }
    tauri::async_runtime::spawn(pending.run(Arc::new(move |event| {
        if event["method"] == "schedule/completed" && event["params"]["announce"] == true {
            show_schedule_notification(&app, &event["params"], chinese);
        }
        let _ = app.emit_to("main", AGENT_EVENT, &event);
    })));
    Ok(session)
}

fn show_schedule_notification(app: &tauri::AppHandle, result: &Value, chinese: bool) {
    let name = result["name"].as_str().unwrap_or_default();
    let title = match (chinese, result["ok"] == true) {
        (true, true) => format!("定时任务「{name}」已完成"),
        (true, false) => format!("定时任务「{name}」未完成"),
        (false, true) => format!("Scheduled task completed: {name}"),
        (false, false) => format!("Scheduled task failed: {name}"),
    };
    let detail: String = result["detail"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(120)
        .collect();
    if let Err(error) = app
        .notification()
        .builder()
        .title(title)
        .body(detail)
        .show()
    {
        eprintln!("Failed to show scheduled task notification: {error}");
    }
}

#[tauri::command]
async fn desktop_run_schedule(window: WebviewWindow, id: String) -> Result<String, String> {
    verify_window(&window)?;
    run_scheduled(window.app_handle().clone(), id, false).await
}

async fn poll_schedules(app: tauri::AppHandle) {
    use std::time::Duration;

    tokio::time::sleep(Duration::from_secs(8)).await;
    while !app.state::<DesktopHost>().exiting.load(Ordering::Acquire) {
        let runtime = app.state::<DesktopHost>().runtime.clone();
        let native = app.clone();
        let due = tauri::async_runtime::spawn_blocking(move || {
            let (due, changed) = runtime.schedules_due()?;
            if changed {
                runtime.emit_schedules(&|event| {
                    let _ = native.emit_to("main", AGENT_EVENT, &event);
                });
            }
            Ok::<_, String>(due)
        })
        .await;
        if let Ok(Ok(tasks)) = due {
            for id in tasks {
                let _ = run_scheduled(app.clone(), id, true).await;
            }
        }
        tokio::time::sleep(Duration::from_secs(30)).await;
    }
}

fn source_url(raw: &str) -> Result<url::Url, String> {
    url::Url::parse(raw)
        .ok()
        .filter(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
        })
        .ok_or_else(|| "Invalid source URL".to_string())
}

#[tauri::command]
fn desktop_open_source(window: WebviewWindow, url: String) -> Result<(), String> {
    verify_window(&window)?;
    let target = source_url(&url)?;
    tauri_plugin_opener::open_url(target.as_str(), None::<&str>)
        .map_err(|_| "Cannot open source URL".to_string())
}

#[test]
fn source_links_only_open_web_pages_without_credentials() {
    for raw in ["https://example.org/a?q=1#part", "http://news.example.org/"] {
        assert_eq!(source_url(raw).unwrap().as_str(), raw);
    }
    for raw in [
        "file:///tmp/example",
        "javascript:alert(1)",
        "data:text/plain,hello",
        "custom://example.org",
        "//example.org",
        "https://user:pass@example.org/",
        "https://",
    ] {
        assert!(source_url(raw).is_err(), "{raw}");
    }
}

fn verify_window(window: &WebviewWindow) -> Result<(), String> {
    if window.label() != "main" {
        return Err("Desktop commands are limited to the main window".into());
    }
    let url = window.url().map_err(|error| error.to_string())?;
    if !trusted_application_url(&url) {
        return Err("Desktop commands are limited to bundled application pages".into());
    }
    Ok(())
}

fn trusted_application_url(url: &url::Url) -> bool {
    let bundled = matches!(
        (url.scheme(), url.host_str()),
        ("tauri", Some("localhost")) | ("http" | "https", Some("tauri.localhost"))
    );
    let vite = cfg!(all(debug_assertions, not(feature = "custom-protocol")))
        && url.scheme() == "http"
        && url.host_str() == Some("127.0.0.1")
        && url.port() == Some(1420);
    bundled || vite
}

#[tauri::command]
async fn desktop_memory_import(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
) -> Result<Value, String> {
    verify_window(&window)?;
    let runtime = host.runtime.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let Some(selected) = window
            .dialog()
            .file()
            .add_filter("Markdown / Text", &["md", "markdown", "txt"])
            .blocking_pick_file()
        else {
            return Ok(Value::Null);
        };
        let path = selected.into_path().map_err(|_| "无法读取所选文件路径")?;
        runtime.memory_import(&path)
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
fn desktop_open_skills(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
) -> Result<String, String> {
    verify_window(&window)?;
    let path = host.runtime.open_skills_dir()?;
    tauri_plugin_opener::open_path(&path, None::<&str>).map_err(|error| error.to_string())?;
    Ok(path.to_string_lossy().into_owned())
}

fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

#[cfg(not(target_os = "macos"))]
fn install_tray(app: &tauri::AppHandle, chinese: bool) -> tauri::Result<()> {
    use tauri::{
        menu::{Menu, MenuItem},
        tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    };

    let Some(icon) = app.default_window_icon() else {
        return Ok(());
    };
    let open = MenuItem::with_id(
        app,
        "tray-open",
        if chinese {
            "打开 AIClaw"
        } else {
            "Open AIClaw"
        },
        true,
        None::<&str>,
    )?;
    let quit = MenuItem::with_id(
        app,
        "tray-quit",
        if chinese {
            "退出 AIClaw"
        } else {
            "Quit AIClaw"
        },
        true,
        None::<&str>,
    )?;
    let menu = Menu::with_items(app, &[&open, &quit])?;
    TrayIconBuilder::new()
        .icon(icon.clone())
        .menu(&menu)
        .tooltip("AIClaw")
        .show_menu_on_left_click(false)
        .on_menu_event(|app, event| match event.id().as_ref() {
            "tray-open" => show_main_window(app),
            "tray-quit" => app.exit(0),
            _ => {}
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                show_main_window(tray.app_handle());
            }
        })
        .build(app)?;
    Ok(())
}

fn main() {
    if let Some(result) = aiclaw_app_server::code_mode_worker_command() {
        if result.is_err() {
            std::process::exit(1);
        }
        return;
    }
    let context = tauri::generate_context!();
    if std::env::args_os().nth(1).as_deref() == Some(std::ffi::OsStr::new("--check-freefall")) {
        let result = tauri::utils::platform::resource_dir(context.package_info(), &tauri::Env::default())
            .map_err(|e| e.to_string())
            .and_then(freefall_check::run);
        if let Err(message) = result {
            eprintln!("Freefall check failed: {message}");
            std::process::exit(1);
        }
        return;
    }
    tauri::Builder::default()
        .manage(window_layout::PreviewLayout::default())
        .manage(computer_overlay::Controls::default())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_opener::init())
        .setup(|app| {
            let legacy_dir = app.path().config_dir()?.join("aiclaw");
            let window_size =
                window_layout::WindowSizeStore::new(legacy_dir.join("window-size.json"));
            let main_window = app
                .get_webview_window("main")
                .expect("main window is configured");
            if let Err(error) = window_size.restore(&main_window) {
                eprintln!("Could not restore window size: {error}");
            }
            app.manage(window_size);
            app.manage(updater::Updates::new(legacy_dir.join("release-notes.json")));
            let preferences = app
                .path()
                .config_dir()?
                .join("com.aiclaw.desktop")
                .join("desktop-preferences.json");
            let home = app.path().home_dir()?;
            let app_dir = home.join(".aiclaw");
            let default_workspace = home.join("aiclaw");
            let app_db = app_dir.join("aiclaw.db");
            let bridge = browser::extension::Bridge::new(browser::extension::PORT);
            let browser = Arc::new(browser::DesktopBrowser::new(
                app.handle().clone(),
                bridge.clone(),
            ));
            let browser_app = app.handle().clone();
            let mut status = bridge.status();
            tauri::async_runtime::spawn(bridge.run());
            tauri::async_runtime::spawn(async move {
                while status.changed().await.is_ok() {
                    let view = extension_view(&browser_app, status.borrow_and_update().clone());
                    let _ = browser_app.emit_to("main", BROWSER_BRIDGE_EVENT, view);
                }
            });
            let runtime = Runtime::new(legacy_dir.join("agent-home"), Some(app_db))
                .with_code_worker(std::env::current_exe()?)
                .with_user_input()
                .with_desktop_configuration()
                .with_browser(browser.clone())
                .with_desktop_mail()
                .with_desktop_channels()?
                .with_schedules(legacy_dir.join("schedules.json"))
                .with_skills(home, app_dir)
                .with_attachment_root(legacy_dir.join("attachments").join("documents"))
                .with_mcp_config(legacy_dir.join("mcp-servers.json"));
            let native = Arc::new(freefall::Embedded::new(app.path().resource_dir().ok()));
            #[cfg(target_os = "macos")]
            app.manage(native.clone());
            let mut host = aiclaw_app_server::computer::Freefall::new(native);
            if let Some(brain) = freefall_brain::EmbeddedBrain::from_resources(app.path().resource_dir().ok()) {
                host = host.with_brain(brain);
            }
            let runtime = runtime.with_computer(Arc::new(host));
            let mut preferences_config = read_object(&preferences);
            let legacy_config = read_object(&legacy_dir.join("config.json"));
            if let (Ok(config), Ok(legacy)) = (&mut preferences_config, &legacy_config) {
                if let Err(error) = sync_browser(&browser, legacy, config, &preferences, false) {
                    eprintln!("{error}");
                }
            }
            let policy = match (&preferences_config, &legacy_config) {
                (Ok(preferences), Ok(legacy)) => {
                    desktop_policy(preferences.get("profile").or_else(|| legacy.get("profile")))
                }
                _ => "always",
            };
            runtime.set_desktop_policy(policy)?;
            let preference = |key: &str| {
                preferences_config
                    .as_ref()
                    .ok()
                    .and_then(|config| config.get(key))
                    .or_else(|| legacy_config.as_ref().ok().and_then(|config| config.get(key)))
            };
            runtime.set_desktop_command_sandbox(
                preference("sandboxCommands").and_then(Value::as_bool).unwrap_or(true),
            );
            runtime.set_desktop_roles(
                preference("roles").filter(|roles| valid_roles(roles)).cloned(),
            );
            runtime.set_desktop_chat_preferences(
                preference("codeMode").and_then(Value::as_bool).unwrap_or(false),
                preference("language").and_then(Value::as_str) != Some("zh-CN"),
            );
            let channel_runtime = runtime.clone();
            let channel_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                channel_runtime
                    .run_desktop_channels(Arc::new(move |event| {
                        let _ = channel_app.emit("aiclaw://agent-event", &event);
                    }))
                    .await;
            });
            let stop_shortcut_registered = stop_shortcut::install(app.handle(), runtime.clone());
            #[cfg(not(target_os = "macos"))]
            if let Err(error) = install_tray(
                app.handle(),
                preference("language").and_then(Value::as_str) == Some("zh-CN"),
            ) {
                eprintln!("Could not create the system tray icon: {error}");
            }
            app.manage(DesktopHost {
                runtime,
                commands: command_runner::Runner::default(),
                browser,
                legacy_dir,
                preferences,
                config_write: Mutex::new(()),
                default_workspace,
                exiting: AtomicBool::new(false),
                stop_shortcut_registered,
            });
            tauri::async_runtime::spawn(poll_schedules(app.handle().clone()));
            tauri::async_runtime::spawn(computer_overlay::run(app.handle().clone()));
            main_window.show()?;
            let _ = main_window.set_focus();
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() != "main" {
                return;
            }
            let app = window.app_handle();
            let size = app.state::<window_layout::WindowSizeStore>();
            match event {
                tauri::WindowEvent::Resized(physical) => {
                    if let Some(main) = app.get_webview_window("main") {
                        let _ = size.resized(
                            &main,
                            *physical,
                            &app.state::<window_layout::PreviewLayout>(),
                        );
                    }
                }
                tauri::WindowEvent::CloseRequested { api, .. } => {
                    size.flush();
                    if !app.state::<DesktopHost>().exiting.load(Ordering::Acquire) {
                        api.prevent_close();
                        let _ = window.hide();
                    }
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            desktop_rpc,
            desktop_open_source,
            desktop_computer_control,
            computer_overlay::desktop_overlay_status,
            computer_overlay::desktop_overlay_control,
            desktop_run_command,
            desktop_stop_command,
            diagnostics::desktop_diagnostics,
            updater::desktop_update,
            desktop_preferences,
            desktop_browser_bridge,
            desktop_open_browser_extensions,
            desktop_groups,
            desktop_pick_directory,
            desktop_workspace_open,
            desktop_workspace_git,
            desktop_stage_attachment,
            desktop_preview_layout,
            desktop_transcribe_voice,
            desktop_stage_audio,
            desktop_open_skills,
            desktop_run_schedule,
            desktop_memory_import,
            desktop_save_attachment
        ])
        .build(context)
        .expect("failed to start AIClaw desktop host")
        .run(|app, event| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                show_main_window(app);
            }
            if let tauri::RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::Destroyed,
                ..
            } = &event
                && label == "main"
            {
                computer_overlay::destroy(app);
            }
            if let tauri::RunEvent::ExitRequested { .. } = event {
                app.state::<window_layout::WindowSizeStore>().flush();
                let host = app.state::<DesktopHost>();
                if !host.exiting.swap(true, Ordering::AcqRel) && host.stop_shortcut_registered {
                    stop_shortcut::unregister(app);
                }
                host.runtime.interrupt_all();
                host.commands.stop_all();
                host.browser.configure(false);
                host.browser.extension.configure(None);
            }
        });
}
