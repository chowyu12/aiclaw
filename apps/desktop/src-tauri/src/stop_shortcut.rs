use aiclaw_app_server::runtime::Runtime;
use tauri::{AppHandle, Emitter};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};

fn binding() -> Shortcut {
    let modifiers = if cfg!(target_os = "macos") {
        Modifiers::SUPER | Modifiers::SHIFT
    } else {
        Modifiers::CONTROL | Modifiers::ALT | Modifiers::SHIFT
    };
    Shortcut::new(Some(modifiers), Code::Escape)
}

pub(crate) fn install(app: &AppHandle, runtime: Runtime) -> bool {
    if let Err(error) = app.plugin(tauri_plugin_global_shortcut::Builder::new().build()) {
        eprintln!("无法初始化桌面停止快捷键：{error}");
        return false;
    }
    if let Err(error) = app
        .global_shortcut()
        .on_shortcut(binding(), move |app, _, event| {
            if event.state() != ShortcutState::Pressed {
                return;
            }
            let Ok(affected) = runtime.control_computer("stop") else {
                return;
            };
            let _ = app.emit_to(
                "main",
                super::COMPUTER_STATUS_EVENT,
                runtime.computer_status(),
            );
            if !affected.is_empty() {
                let runtime = runtime.clone();
                let app = app.clone();
                tauri::async_runtime::spawn_blocking(move || {
                    for session in affected {
                        runtime.notify_queue(&session, &|event| {
                            let _ = app.emit_to("main", super::AGENT_EVENT, &event);
                        });
                    }
                });
            }
        })
    {
        eprintln!("无法注册桌面停止快捷键，请使用应用内停止按钮：{error}");
        return false;
    }
    true
}

pub(crate) fn unregister(app: &AppHandle) {
    if let Err(error) = app.global_shortcut().unregister(binding()) {
        eprintln!("无法注销桌面停止快捷键：{error}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_the_existing_desktop_emergency_stop_keys() {
        let expected = if cfg!(target_os = "macos") {
            "Super+Shift+Escape"
        } else {
            "Control+Alt+Shift+Escape"
        };
        assert_eq!(binding(), expected.parse::<Shortcut>().unwrap());
    }
}
