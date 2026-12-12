use aiclaw_app_server::computer::{Action, Capture, ComputerHost, Observation, WindowBounds, WindowQuery};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_graphics::{
    CGPreflightScreenCaptureAccess, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGWindowIsOnscreen, kCGWindowLayer, kCGWindowName, kCGWindowNumber, kCGWindowOwnerName,
    kCGWindowOwnerPID,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

mod accessibility;
mod window_input;
mod screenshot;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

pub(crate) struct Desktop(mpsc::Sender<Request>);

struct Request {
    session: String,
    action: Action,
    cancel: CancellationToken,
    reply: oneshot::Sender<Result<Value, String>>,
}

impl Desktop {
    pub(crate) fn new() -> std::io::Result<Self> {
        let (send, mut receive) = mpsc::channel::<Request>(8);
        // Keep native AX elements and snapshots on a single worker.
        std::thread::Builder::new()
            .name("aiclaw-accessibility".into())
            .spawn(move || {
                let mut state = accessibility::State::default();
                while let Some(Request {
                    session,
                    action,
                    cancel,
                    reply,
                }) = receive.blocking_recv()
                {
                    if cancel.is_cancelled() || reply.is_closed() {
                        continue;
                    }
                    let result = match action {
                        Action::Permissions => {
                            let accessibility = unsafe { AXIsProcessTrusted() };
                            Ok(json!({"accessibility":accessibility,
                            "screenRecording":CGPreflightScreenCaptureAccess()}))
                        }
                        Action::WindowState(query) => state.read(&session, query, &cancel),
                        Action::Element(target, operation) => {
                            state.apply(&session, target, operation, &cancel)
                        }
                        Action::Input(target, operation) => window_input::apply(target, operation, &cancel),
                        Action::Windows { app, pid } => windows(app.as_deref(), pid),
                    };
                    let _ = reply.send(result);
                }
            })?;
        Ok(Self(send))
    }
}

impl ComputerHost for Desktop {
    fn supports_capture(&self) -> bool {
        screenshot::available()
    }

    fn supports_elements(&self) -> bool {
        true
    }

    fn supports_window_input(&self) -> bool {
        true
    }

    fn supports_background_input(&self) -> bool {
        true
    }

    fn capture<'a>(&'a self, target: &'a WindowQuery) -> Capture<'a> {
        Box::pin(screenshot::capture(
            target.pid,
            target.window_id,
            target.max_dimension,
        ))
    }

    fn window_bounds(&self, pid: u32, window: u32) -> WindowBounds<'_> {
        Box::pin(async move {
            if pid == std::process::id() {
                return None;
            }
            tokio::task::spawn_blocking(move || accessibility::overlay_frame(pid, window))
                .await.ok().flatten()
        })
    }

    fn observe<'a>(&'a self, action: Action) -> Observation<'a> {
        self.observe_in("", action)
    }

    fn observe_in<'a>(&'a self, session: &'a str, action: Action) -> Observation<'a> {
        Box::pin(async move {
            let cancel = CancellationToken::new();
            let _stop_on_drop = cancel.clone().drop_guard();
            let (reply, result) = oneshot::channel();
            self.0
                .try_send(Request {
                    session: session.into(),
                    action,
                    cancel,
                    reply,
                })
                .map_err(|_| "电脑操作服务忙或已关闭")?;
            result.await.map_err(|_| "电脑操作服务已关闭".to_owned())?
        })
    }
}

fn windows(app: Option<&str>, pid: Option<u32>) -> Result<Value, String> {
    let window_info = CGWindowListCopyWindowInfo(CGWindowListOption::ExcludeDesktopElements, 0)
        .ok_or("macOS 未提供窗口列表，请检查登录状态")?;
    // Quartz documents an array of Core Foundation dictionaries with CFString keys.
    let window_info = unsafe { CFRetained::cast_unchecked::<CFArray<CFType>>(window_info) };
    let keys = unsafe {
        (
            kCGWindowLayer,
            kCGWindowOwnerPID,
            kCGWindowNumber,
            kCGWindowOwnerName,
            kCGWindowName,
            kCGWindowIsOnscreen,
        )
    };
    let expected_app = app.map(str::to_lowercase);
    let mut windows = Vec::new();
    let mut truncated = false;
    for entry in window_info.iter() {
        let Ok(entry) = entry.downcast::<CFDictionary>() else {
            continue;
        };
        // Each dictionary uses Core Foundation objects for both keys and values.
        let entry = unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(entry) };
        let number = |key| entry.get(key)?.downcast::<CFNumber>().ok()?.as_i64();
        let text = |key| {
            entry.get(key)?.downcast::<CFString>().ok().map(|text| {
                text.to_string()
                    .chars()
                    .filter(|ch| !ch.is_control())
                    .take(256)
                    .collect::<String>()
            })
        };
        if number(keys.0) != Some(0) {
            continue;
        }
        let Some(owner_pid) = number(keys.1)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|pid| *pid > 0)
        else {
            continue;
        };
        let Some(window_id) = number(keys.2)
            .and_then(|value| u32::try_from(value).ok())
            .filter(|id| *id > 0)
        else {
            continue;
        };
        let Some(owner) = text(keys.3) else {
            continue;
        };
        if pid.is_some_and(|pid| pid != owner_pid)
            || expected_app
                .as_ref()
                .is_some_and(|filter| !owner.to_lowercase().contains(filter))
        {
            continue;
        }
        if windows.len() >= 80 {
            truncated = true;
            break;
        }
        let onscreen = entry
            .get(keys.5)
            .and_then(|value| value.downcast::<CFBoolean>().ok())
            .is_some_and(|value| value.as_bool());
        windows.push(json!({
            "pid":owner_pid,"window_id":window_id,"app":owner,
            "title":text(keys.4),"onscreen":onscreen
        }));
    }
    Ok(
        json!({"windows":windows,"truncated":truncated,"screenRecording":CGPreflightScreenCaptureAccess()}),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    #[ignore = "requires a logged-in macOS session and a controlled window"]
    async fn observes_fixture_window_by_pid() {
        let pid = std::env::var("AICLAW_COMPUTER_FIXTURE_PID")
            .unwrap()
            .parse()
            .unwrap();
        let expected: u32 = std::env::var("AICLAW_COMPUTER_FIXTURE_WINDOW")
            .unwrap()
            .parse()
            .unwrap();
        let desktop = Desktop::new().unwrap();
        let result = desktop
            .observe(Action::Windows {
                app: None,
                pid: Some(pid),
            })
            .await
            .unwrap();
        let rows = result["windows"].as_array().unwrap();
        assert!(rows.iter().any(|window| window["window_id"] == expected));
        assert!(
            rows.iter()
                .all(|window| window["pid"] == pid && window["window_id"].as_u64().unwrap() > 0)
        );
        assert!(result["screenRecording"].is_boolean());
        let permissions = desktop.observe(Action::Permissions).await.unwrap();
        assert!(
            permissions["accessibility"].is_boolean()
                && permissions["screenRecording"].is_boolean()
        );
        let request = |target_pid, id| {
            Action::WindowState(
                serde_json::from_value(json!({
                    "pid":target_pid,"window_id":id,"query":"Fixture Input|before"
                }))
                .unwrap(),
            )
        };
        let stale = desktop
            .observe(request(pid + 1, expected))
            .await
            .unwrap_err();
        assert!(stale.contains("重新列出窗口"));
        let result = desktop.observe(request(pid, expected)).await;
        if std::env::var_os("AICLAW_COMPUTER_EXPECT_CONTENT").is_some() {
            let read = result.unwrap();
            let rows = read["elements"].as_array().unwrap();
            assert_eq!(read["window_id"], expected);
            assert!(rows.iter().any(|row| row["value"] == "before"));
            assert!(!rows.iter().any(|row| row["label"] == "Commit Fixture"));
            println!("Read and filtered the controlled window's accessibility tree.");
        } else if permissions["accessibility"] == false {
            assert!(result.unwrap_err().contains("未授予"));
            println!("Confirmed accessibility permission refusal in this process.");
        } else if let Err(error) = result {
            assert!(
                error.contains("无法将指定窗口与辅助功能界面对应"),
                "{error}"
            );
            println!("Confirmed safe refusal when macOS cannot map the controlled window.");
        }
        assert!(
            windows(Some("fixture-owner-that-does-not-exist"), Some(pid)).unwrap()["windows"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}
