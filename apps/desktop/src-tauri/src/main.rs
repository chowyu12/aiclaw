#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use aiclaw_app_server::session_store::{SessionSummary, list_sessions};
use tauri::{AppHandle, Manager, WebviewWindow};

#[tauri::command]
async fn session_catalog(
    app: AppHandle,
    webview: WebviewWindow,
    archived: bool,
) -> Result<Vec<SessionSummary>, String> {
    if webview.label() != "main" {
        return Err("Session catalog is limited to the main window".into());
    }
    // Electron uses the app name "aiclaw" under the OS configuration directory.
    // Keep reading that location so installing the new desktop host retains existing sessions.
    let data_home = app
        .path()
        .config_dir()
        .map_err(|error| error.to_string())?
        .join("aiclaw")
        .join("agent-home");
    tauri::async_runtime::spawn_blocking(move || list_sessions(&data_home, archived))
        .await
        .map_err(|error| error.to_string())?
        .map_err(|error| error.to_string())
}

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![session_catalog])
        .run(tauri::generate_context!())
        .expect("failed to start AIClaw desktop host");
}
