use std::{io::Write, path::Path};

use serde_json::Value;
use tauri::{Manager, State, WebviewWindow};
use tauri_plugin_dialog::DialogExt;
use zip::{ZipWriter, write::SimpleFileOptions};

use crate::{DesktopHost, desktop_policy, read_object, verify_window};

fn report(
    version: &str,
    config: &serde_json::Map<String, Value>,
    browser_connected: bool,
) -> String {
    let provider = config
        .get("providerId")
        .and_then(Value::as_u64)
        .filter(|id| *id > 0)
        .map_or_else(|| "not configured".into(), |id| format!("#{id}"));
    format!(
        "# AIClaw diagnostics\n\nVersion: {version}\nHost: Tauri 2\nKernel: embedded Rust\nPlatform: {} {}\n\nProvider: {provider}\nApproval policy: {}\nBrowser extension connected: {browser_connected}\n",
        std::env::consts::OS,
        std::env::consts::ARCH,
        desktop_policy(config.get("profile")),
    )
}

fn archive(path: &Path, report: &str) -> Result<(), String> {
    let parent = path.parent().ok_or("保存路径无效")?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|error| error.to_string())?;
    let mut archive = ZipWriter::new(file.as_file_mut());
    archive
        .start_file("report.txt", SimpleFileOptions::default())
        .map_err(|error| error.to_string())?;
    archive
        .write_all(report.as_bytes())
        .map_err(|error| error.to_string())?;
    archive.finish().map_err(|error| error.to_string())?;
    file.as_file()
        .sync_all()
        .map_err(|error| error.to_string())?;
    file.persist(path).map_err(|error| error.to_string())?;
    Ok(())
}

#[tauri::command]
pub(crate) async fn desktop_diagnostics(
    window: WebviewWindow,
    host: State<'_, DesktopHost>,
    action: String,
) -> Result<Option<String>, String> {
    verify_window(&window)?;
    let config = {
        let _guard = host.config_write.lock().map_err(|_| "无法读取应用配置")?;
        let mut config = read_object(&host.legacy_dir.join("config.json"))?;
        config.extend(read_object(&host.preferences)?);
        config
    };
    if action == "network" {
        let id = config
            .get("providerId")
            .and_then(Value::as_i64)
            .unwrap_or_default();
        let model = config
            .get("model")
            .and_then(Value::as_str)
            .unwrap_or_default();
        return Ok(Some(
            host.runtime.diagnose_provider_network(id, model).await,
        ));
    }
    let version = window.package_info().version.to_string();
    let extension = host.browser.extension.status();
    let connected = extension.borrow()["browser"]
        .as_str()
        .is_some_and(|name| !name.is_empty());
    let report = report(&version, &config, connected);
    match action.as_str() {
        "read" => Ok(Some(report)),
        "export" => tauri::async_runtime::spawn_blocking(move || {
            let Some(destination) = window
                .dialog()
                .file()
                .add_filter("ZIP", &["zip"])
                .set_file_name(format!("AIClaw-diagnostics-{version}.zip"))
                .blocking_save_file()
            else {
                return Ok(None);
            };
            let destination = destination.into_path().map_err(|error| error.to_string())?;
            archive(&destination, &report)?;
            Ok(Some(destination.to_string_lossy().into_owned()))
        })
        .await
        .map_err(|error| error.to_string())?,
        _ => Err("无效的诊断操作".into()),
    }
}
