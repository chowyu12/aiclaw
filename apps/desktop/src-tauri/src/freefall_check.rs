// Read-only installed-package probe. Never opens a session, asks for permission,
// captures a desktop, sends input, or uses a model account.
use aiclaw_app_server::computer::NativeFreefall;
use serde_json::json;
use std::{path::PathBuf, time::Duration};

pub fn run(root: PathBuf) -> Result<(), String> {
    let native = crate::freefall::Embedded::new(Some(root.clone()));
    let status = native.status();
    if status["loaded"] != true {
        return Err(status["message"].to_string());
    }
    let brain = crate::freefall_brain::EmbeddedBrain::from_resources(Some(root))
        .ok_or("Missing embedded Brain")?;
    let mut events = brain.start(json!({"probe":true,"goal":"Click Search once"}))?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|e| e.to_string())?;
    runtime.block_on(async {
        let mut jpeg = String::new();
        for (index, expected) in [
            "probe", "observe", "plan", "act", "observe", "plan", "finish",
        ]
        .iter()
        .enumerate()
        {
            let event = tokio::time::timeout(Duration::from_secs(25), events.recv())
                .await
                .map_err(|_| "Embedded Brain timed out")?
                .ok_or("Embedded Brain exited")?;
            let msg = event.message;
            if msg["op"].as_str() != Some(*expected) {
                return Err(format!("Unexpected Brain event at {index}"));
            }
            let reply = match *expected {
                "probe" if msg["pid"] == std::process::id() => {
                    jpeg = msg["jpeg"].as_str().ok_or("No Pillow JPEG")?.to_owned();
                    json!({"ok":true})
                }
                "observe" => json!({"width":436,"height":388,"jpeg":jpeg}),
                "plan" => json!({"line":if index==2 {"click 375 105"} else {"done \"ok\""}}),
                "act" if msg["line"] == "click 375 105" => json!({"ok":true}),
                "finish" if msg["status"] == "unverified" => return Ok(()),
                _ => return Err(format!("Failed Brain check at {index}")),
            };
            event.reply.send(reply).map_err(|_| "Brain disconnected")?;
        }
        Err("Missing finish".to_owned())
    })?;
    println!(
        "Freefall in-process check passed. pid={} permissions={status}",
        std::process::id()
    );
    Ok(())
}
