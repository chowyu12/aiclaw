//! Embedded transport for the Rust mobile kernel build.

use aiclaw_app_server::runtime::Runtime;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, OnceLock},
};
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;

static HOST: OnceLock<Host> = OnceLock::new();

struct Host {
    runtime: Runtime,
    workspace: PathBuf,
    input: mpsc::Sender<String>,
}

pub(crate) async fn start(app: AppHandle) -> Result<String, String> {
    let root = app
        .path()
        .app_local_data_dir()
        .map_err(|error| error.to_string())?;
    let home = root.join("private");
    let workspace = root.join("workspace");
    for directory in [&home, &workspace] {
        std::fs::create_dir_all(directory).map_err(|error| error.to_string())?;
    }
    let host = HOST.get_or_init(|| {
        let runtime =
            Runtime::new(home.clone(), Some(home.join("aiclaw.db"))).with_mobile_services();
        let (input, requests) = mpsc::channel(32);
        let version = app.package_info().version.to_string();
        tauri::async_runtime::spawn(serve(runtime.clone(), requests, app, version));
        Host {
            runtime,
            workspace,
            input,
        }
    });
    Ok(host.workspace.to_string_lossy().into_owned())
}

pub(crate) async fn send(frame: String) -> Result<(), String> {
    if frame.len() > 16 * 1024 * 1024 {
        return Err("RPC frame exceeds 16 MiB".into());
    }
    HOST.get()
        .ok_or("Rust kernel has not started")?
        .input
        .send(frame)
        .await
        .map_err(|_| "Rust kernel stopped".into())
}

pub(crate) async fn chatgpt(app: AppHandle, params: Value) -> Result<Value, String> {
    use tauri_plugin_opener::OpenerExt;
    let runtime = &HOST.get().ok_or("Rust kernel has not started")?.runtime;
    if params["disconnect"] == true {
        let id = params["providerId"].as_i64().ok_or("无效的模型服务 ID")?;
        return runtime.disconnect_chatgpt_provider(id).await;
    }
    runtime.connect_chatgpt_provider(params, |url| {
        app.opener().open_url(url, None::<&str>)
            .map_err(|_| "无法打开浏览器进行 ChatGPT 授权".into())
    }).await
}

pub(crate) fn stop() {
    if let Some(host) = HOST.get() {
        host.runtime.interrupt_all();
    }
}

pub(crate) async fn transcribe_voice(
    encoded: String,
    provider_id: i64,
    model: String,
) -> Result<String, String> {
    HOST.get()
        .ok_or("Rust kernel has not started")?
        .runtime
        .transcribe_mobile_voice(&encoded, provider_id, &model)
        .await
}

async fn serve(
    runtime: Runtime,
    mut requests: mpsc::Receiver<String>,
    app: AppHandle,
    version: String,
) {
    let notify: Arc<dyn Fn(Value) + Send + Sync> = Arc::new(move |frame| {
        let _ = app.emit_to("main", "kernel-frame", frame.to_string());
    });
    while let Some(input) = requests.recv().await {
        let bytes = input.into_bytes();
        if let Some(request) = runtime.background_request(&bytes, notify.clone()) {
            let notify = notify.clone();
            tauri::async_runtime::spawn(async move { notify(request.await) });
            continue;
        }
        let runtime = runtime.clone();
        let notify = notify.clone();
        let version = version.clone();
        let stop = tauri::async_runtime::spawn_blocking(move || {
            if runtime.write_timeline_snapshot(&bytes, &*notify) {
                return false;
            }
            let requested = serde_json::from_slice::<Value>(&bytes).ok();
            if let Some(requested) = requested
                .as_ref()
                .filter(|frame| frame["method"] == "config/locale")
            {
                notify(json!({"jsonrpc":"2.0","id":requested["id"],"result":{}}));
                return false;
            }
            let mut dispatch = runtime.dispatch(&bytes);
            if let Some(mut response) = dispatch.response.take() {
                if requested.is_some_and(|request| request["method"] == "initialize")
                    && response["result"].is_object()
                {
                    response["result"]["version"] = json!(version);
                }
                notify(response);
            }
            if let Some(session) = dispatch.queue_changed {
                runtime.notify_queue(&session, &*notify);
            }
            if let Some(pending) = dispatch.pending {
                tauri::async_runtime::spawn(pending.run(notify));
            }
            dispatch.shutdown
        })
        .await
        .unwrap_or(true);
        if stop {
            break;
        }
    }
    runtime.interrupt_all();
}
