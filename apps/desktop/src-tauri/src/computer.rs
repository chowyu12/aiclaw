use aiclaw_app_server::computer::{Action, ComputerHost, Observation};
use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_graphics::{
    CGPreflightScreenCaptureAccess, CGWindowListCopyWindowInfo, CGWindowListOption,
    kCGWindowIsOnscreen, kCGWindowLayer, kCGWindowName, kCGWindowNumber, kCGWindowOwnerName,
    kCGWindowOwnerPID,
};
use serde_json::{Value, json};

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXIsProcessTrusted() -> bool;
}

pub(crate) struct Desktop;

impl ComputerHost for Desktop {
    fn observe<'a>(&'a self, action: Action) -> Observation<'a> {
        Box::pin(async move {
            tokio::task::spawn_blocking(move || match action {
                Action::Permissions => {
                    // Reports this process's accessibility grant without requesting one.
                    let accessibility = unsafe { AXIsProcessTrusted() };
                    Ok(json!({"accessibility":accessibility,
                        "screenRecording":CGPreflightScreenCaptureAccess()}))
                }
                Action::Windows { app, pid } => windows(app.as_deref(), pid),
            })
            .await
            .map_err(|_| "读取电脑状态失败")?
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
        let result = Desktop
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
        let permissions = Desktop.observe(Action::Permissions).await.unwrap();
        assert!(
            permissions["accessibility"].is_boolean()
                && permissions["screenRecording"].is_boolean()
        );
        assert!(
            windows(Some("fixture-owner-that-does-not-exist"), Some(pid)).unwrap()["windows"]
                .as_array()
                .unwrap()
                .is_empty()
        );
    }
}
