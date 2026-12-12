use std::{
    sync::{Mutex, atomic::Ordering},
    time::Duration,
};

use aiclaw_app_server::{computer::WindowFrame, runtime::Runtime};
use serde::Serialize;
use serde_json::Value;
use tauri::{
    AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    WindowEvent, webview::NewWindowResponse,
};

use crate::{DesktopHost, apply_desktop_control, trusted_application_url};

mod layout;

const LABEL: &str = "computer-overlay";
const PAGE: &str = "tauri-computer-overlay.html";
const EVENT: &str = "aiclaw://computer-overlay";
const POLL: Duration = Duration::from_millis(250);

#[derive(Clone, Debug, PartialEq, Eq)]
struct Target {
    session: String,
    turn: String,
    pid: u32,
    window: u32,
}

impl Target {
    fn read(status: &Value) -> Option<Self> {
        if status["mode"] != "ready"
            || !matches!(
                status["active"]["phase"].as_str(),
                Some("observing" | "controlling")
            )
        {
            return None;
        }
        let activity = &status["active"];
        Some(Self {
            session: activity["sessionId"].as_str()?.into(),
            turn: activity["turnId"].as_str()?.into(),
            pid: u32::try_from(activity["pid"].as_u64()?).ok()?,
            window: u32::try_from(activity["windowId"].as_u64()?).ok()?,
        })
    }
}

#[derive(Clone, Serialize, PartialEq)]
pub(crate) struct View {
    phase: &'static str,
    app: String,
    pid: u32,
    window: u32,
    english: bool,
}

#[derive(Clone)]
struct Presentation {
    target: Target,
    frame: WindowFrame,
    view: View,
}

#[derive(Default)]
struct Presented {
    view: Option<View>,
    bounds: Option<WindowFrame>,
}

#[derive(Default)]
pub(crate) struct Controls(Mutex<Presented>);

fn trusted_overlay(url: &url::Url) -> bool {
    trusted_application_url(url) && url.path().strip_prefix('/') == Some(PAGE)
}

fn verify(window: &WebviewWindow) -> Result<(), String> {
    if window.label() != LABEL || !window.url().is_ok_and(|url| trusted_overlay(&url)) {
        return Err("Desktop overlay commands require the actual control window".into());
    }
    Ok(())
}

#[tauri::command]
pub(crate) fn desktop_overlay_status(
    window: WebviewWindow,
    controls: State<'_, Controls>,
) -> Result<Option<View>, String> {
    verify(&window)?;
    Ok(controls
        .0
        .lock()
        .map_err(|_| "无法读取桌面控制状态")?
        .view
        .clone())
}

#[tauri::command]
pub(crate) async fn desktop_overlay_control(
    window: WebviewWindow,
    controls: State<'_, Controls>,
    action: String,
) -> Result<(), String> {
    verify(&window)?;
    {
        let presented = controls.0.lock().map_err(|_| "无法读取桌面控制状态")?;
        let phase = presented.view.as_ref().map(|view| view.phase);
        if !matches!(
            (phase, action.as_str()),
            (Some("paused"), "resume" | "stop")
                | (Some("observing" | "controlling"), "pause" | "stop")
        ) {
            return Err("此时无法执行桌面控制操作".into());
        }
    }
    apply_desktop_control(window.app_handle().clone(), action)
        .await
        .map(|_| ())
}

async fn presentation(
    runtime: &Runtime,
    status: Value,
    previous: Option<&Presentation>,
) -> Option<Presentation> {
    if status["mode"] == "paused" {
        let previous = previous?;
        let mut view = previous.view.clone();
        view.phase = "paused";
        return Some(Presentation {
            target: previous.target.clone(),
            frame: previous.frame,
            view,
        });
    }
    let target = Target::read(&status)?;
    let frame = tokio::time::timeout(
        POLL,
        runtime.active_computer_window_bounds(target.pid, target.window),
    )
    .await
    .ok()
    .flatten()?;
    let current = runtime.computer_status();
    if Target::read(&current).as_ref() != Some(&target) {
        return None;
    }
    let activity = &current["active"];
    let view = View {
        phase: if activity["phase"] == "controlling" {
            "controlling"
        } else {
            "observing"
        },
        app: activity["app"].as_str().unwrap_or_default().to_owned(),
        pid: target.pid,
        window: target.window,
        english: runtime.desktop_english(),
    };
    Some(Presentation {
        target,
        frame,
        view,
    })
}

pub(crate) async fn run(app: AppHandle) {
    let runtime = app.state::<DesktopHost>().runtime.clone();
    let mut previous = None;
    let mut tick = tokio::time::interval(POLL);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if app.state::<DesktopHost>().exiting.load(Ordering::Acquire)
            || app.get_webview_window("main").is_none()
        {
            break;
        }
        let next = presentation(&runtime, runtime.computer_status(), previous.as_ref()).await;
        if next.is_some() && app.get_webview_window(LABEL).is_none() {
            let owner = app.clone();
            // WebView2 window creation must run outside the main-thread event handler.
            match tauri::async_runtime::spawn_blocking(move || build(&owner)).await {
                Ok(Ok(window)) => {
                    if app.get_webview_window("main").is_none() {
                        let _ = window.destroy();
                        break;
                    }
                }
                Ok(Err(error)) | Err(error) => {
                    eprintln!("Desktop control overlay: {error}");
                    break;
                }
            }
        }
        if next.is_some() || previous.is_some() {
            let display = next.clone();
            let main = app.clone();
            if app
                .run_on_main_thread(move || {
                    if let Err(error) = present(&main, display) {
                        let _ = present(&main, None);
                        eprintln!("Desktop control overlay: {error}");
                    }
                })
                .is_err()
            {
                break;
            }
        }
        previous = next;
    }
}

fn build(app: &AppHandle) -> tauri::Result<WebviewWindow> {
    let window = WebviewWindowBuilder::new(app, LABEL, WebviewUrl::App(PAGE.into()))
        .title("AIClaw Desktop Control")
        .decorations(false)
        .resizable(false)
        .focused(false)
        .focusable(false)
        .accept_first_mouse(true)
        .always_on_top(true)
        .visible_on_all_workspaces(true)
        .skip_taskbar(true)
        .content_protected(true)
        .visible(false)
        .on_navigation(trusted_overlay)
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .build()?;
    let handle = app.clone();
    window.on_window_event(move |event| {
        if let WindowEvent::CloseRequested { api, .. } = event
            && !handle
                .state::<DesktopHost>()
                .exiting
                .load(Ordering::Acquire)
        {
            api.prevent_close();
            let app = handle.clone();
            tauri::async_runtime::spawn(async move {
                let _ = apply_desktop_control(app, "stop".into()).await;
            });
        }
    });
    Ok(window)
}

fn present(app: &AppHandle, update: Option<Presentation>) -> tauri::Result<()> {
    if app.get_webview_window("main").is_none()
        || app.state::<DesktopHost>().exiting.load(Ordering::Acquire)
    {
        return Ok(());
    }
    let placed = update.and_then(|update| {
        let runtime = &app.state::<DesktopHost>().runtime;
        let status = runtime.computer_status();
        let current = if update.view.phase == "paused" {
            status["mode"] == "paused"
        } else {
            Target::read(&status).as_ref() == Some(&update.target)
        };
        if !current {
            return None;
        }
        layout::placement(update.frame, &displays(app)).map(|bounds| (bounds, update.view))
    });
    let state = app.state::<Controls>();
    let Some((bounds, view)) = placed else {
        *state.0.lock().unwrap() = Presented::default();
        if let Some(window) = app.get_webview_window(LABEL)
            && window.is_visible()?
        {
            window.hide()?;
            window.emit_to(LABEL, EVENT, Option::<View>::None)?;
        }
        return Ok(());
    };
    let Some(window) = app.get_webview_window(LABEL) else {
        return Ok(());
    };
    let (moved, changed) = {
        let mut prior = state.0.lock().unwrap();
        let moved = prior.bounds != Some(bounds);
        let changed = prior.view.as_ref() != Some(&view);
        prior.bounds = Some(bounds);
        prior.view = Some(view.clone());
        (moved, changed)
    };
    if moved {
        move_window(&window, bounds)?;
    }
    if changed {
        window.emit_to(LABEL, EVENT, view)?;
    }
    if !window.is_visible()? {
        show_window(&window)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn show_window(window: &WebviewWindow) -> tauri::Result<()> {
    let native = window.ns_window()?.cast::<objc2_app_kit::NSWindow>();
    // Tauri owns this live NSWindow and presentation runs on the AppKit main thread.
    unsafe { &*native }.orderFrontRegardless();
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn show_window(window: &WebviewWindow) -> tauri::Result<()> {
    window.show()
}

pub(crate) fn destroy(app: &AppHandle) {
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.destroy();
    }
}

#[cfg(target_os = "macos")]
fn displays(_: &AppHandle) -> Vec<layout::Display> {
    use objc2::MainThreadMarker;
    use objc2_app_kit::NSScreen;
    let Some(marker) = MainThreadMarker::new() else {
        return Vec::new();
    };
    let screens = NSScreen::screens(marker);
    let Some(primary) = screens.firstObject() else {
        return Vec::new();
    };
    let top = primary.frame().size.height;
    screens
        .iter()
        .map(|screen| {
            let frame = screen.frame();
            let work = screen.visibleFrame();
            layout::Display {
                bounds: WindowFrame {
                    x: frame.origin.x,
                    y: top - frame.origin.y - frame.size.height,
                    width: frame.size.width,
                    height: frame.size.height,
                },
                work: WindowFrame {
                    x: work.origin.x,
                    y: top - work.origin.y - work.size.height,
                    width: work.size.width,
                    height: work.size.height,
                },
                scale: 1.0,
            }
        })
        .collect()
}

#[cfg(not(target_os = "macos"))]
fn displays(app: &AppHandle) -> Vec<layout::Display> {
    app.available_monitors()
        .unwrap_or_default()
        .iter()
        .map(|monitor| {
            let position = monitor.position();
            let size = monitor.size();
            let work = monitor.work_area();
            layout::Display {
                bounds: WindowFrame {
                    x: f64::from(position.x),
                    y: f64::from(position.y),
                    width: f64::from(size.width),
                    height: f64::from(size.height),
                },
                work: WindowFrame {
                    x: f64::from(work.position.x),
                    y: f64::from(work.position.y),
                    width: f64::from(work.size.width),
                    height: f64::from(work.size.height),
                },
                scale: monitor.scale_factor(),
            }
        })
        .collect()
}

fn move_window(window: &WebviewWindow, bounds: WindowFrame) -> tauri::Result<()> {
    #[cfg(target_os = "macos")]
    {
        window.set_size(tauri::LogicalSize::new(bounds.width, bounds.height))?;
        window.set_position(tauri::LogicalPosition::new(bounds.x, bounds.y))?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        window.set_size(tauri::PhysicalSize::new(
            bounds.width as u32,
            bounds.height as u32,
        ))?;
        window.set_position(tauri::PhysicalPosition::new(
            bounds.x as i32,
            bounds.y as i32,
        ))?;
    }
    Ok(())
}
