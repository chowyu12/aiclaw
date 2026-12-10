#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::PathBuf;

use aiclaw_app_server::{
    history::stored_history,
    session_store::{SessionSummary, list_sessions},
};
use serde_json::Value;
use tauri::{AppHandle, Manager, WebviewWindow};

#[tauri::command]
async fn session_catalog(
    app: AppHandle,
    webview: WebviewWindow,
    archived: bool,
) -> Result<Vec<SessionSummary>, String> {
    let data_home = desktop_data_home(&app, &webview)?;
    tauri::async_runtime::spawn_blocking(move || list_sessions(&data_home, archived))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn session_history(
    app: AppHandle,
    webview: WebviewWindow,
    session_id: String,
) -> Result<Vec<Value>, String> {
    let data_home = desktop_data_home(&app, &webview)?;
    tauri::async_runtime::spawn_blocking(move || {
        stored_history(&data_home, &session_id)
            .map_err(|error| error.to_string())?
            .ok_or_else(|| "会话不存在".to_owned())
    })
    .await
    .map_err(|error| error.to_string())?
}

fn desktop_data_home(app: &AppHandle, webview: &WebviewWindow) -> Result<PathBuf, String> {
    if webview.label() != "main" {
        return Err("Session data is limited to the main window".into());
    }
    // Electron uses the app name "aiclaw" under the OS configuration directory.
    // Keep reading that location so installing the new desktop host retains existing sessions.
    app.path()
        .config_dir()
        .map(|directory| directory.join("aiclaw").join("agent-home"))
        .map_err(|error| error.to_string())
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![session_catalog, session_history])
        .run(tauri::generate_context!())
        .expect("failed to start AIClaw desktop host");
}
