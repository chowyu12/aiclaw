use std::{
    collections::HashSet,
    ffi::OsStr,
    fs,
    io::{self, Read},
    os::unix::fs::MetadataExt,
    path::Path,
    sync::Arc,
    time::Duration,
};

use aiclaw_app_server::computer::{Action, Capture, ComputerHost, Observation, WindowBounds, WindowQuery};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Semaphore};
use tokio_util::sync::CancellationToken;
use x11rb::{
    connection::Connection,
    protocol::{
        res::{self, ClientIdMask, ClientIdSpec},
        xproto::{Atom, AtomEnum, ConnectionExt, MapState, Window, WindowClass},
    },
    rust_connection::RustConnection,
};

#[path = "linux_accessibility.rs"]
mod accessibility;
#[path = "linux_capture.rs"]
mod capture;
#[path = "element_snapshots.rs"]
mod element_snapshots;
#[path = "linux_input.rs"]
mod input;
#[path = "worker.rs"]
mod worker;

const WORKER: &str = "--aiclaw-x11-windows-worker";
const MAX_WINDOWS: usize = 80;
const MAX_VISITED: usize = 1024;
const MAX_REQUEST: u64 = 4096;

pub(crate) struct Desktop {
    native: Arc<Semaphore>,
    elements: Mutex<accessibility::Snapshots>,
}

impl Desktop {
    pub(crate) fn new() -> io::Result<Self> {
        display().map_err(|reason| io::Error::new(io::ErrorKind::Unsupported, reason))?;
        Ok(Self {
            native: Arc::new(Semaphore::new(1)),
            elements: Mutex::default(),
        })
    }
}

impl ComputerHost for Desktop {
    fn window_bounds(&self, pid: u32, window: u32) -> WindowBounds<'_> {
        Box::pin(async move {
            let program = std::env::current_exe().ok()?;
            let bounds = run(&program, Filters { app: None, pid: Some(pid), frame: Some(window) }).await.ok()?;
            serde_json::from_value(bounds).ok()
        })
    }
    fn supports_capture(&self) -> bool {
        true
    }

    fn supports_elements(&self) -> bool {
        true
    }

    fn supports_window_input(&self) -> bool {
        true
    }

    fn capture<'a>(&'a self, target: &'a WindowQuery) -> Capture<'a> {
        Box::pin(async move {
            let _permit = self
                .native
                .acquire()
                .await
                .map_err(|_| "电脑操作服务已关闭")?;
            let program = std::env::current_exe().map_err(|_| "无法定位 X11 截图工作进程")?;
            capture::run(&program, target.pid, target.window_id, target.max_dimension).await
        })
    }

    fn observe(&self, action: Action) -> Observation<'_> {
        self.observe_in("", action)
    }

    fn observe_in<'a>(&'a self, session: &'a str, action: Action) -> Observation<'a> {
        Box::pin(async move {
            match action {
                Action::Permissions => Ok(json!({
                    "platform":"linux","windowEnumeration":"localX11",
                    "accessibility":null,"screenRecording":null,"windowCapture":true,"windowTree":true
                })),
                Action::Windows { app, pid } => {
                    let _permit = self
                        .native
                        .acquire()
                        .await
                        .map_err(|_| "电脑操作服务已关闭")?;
                    let program = std::env::current_exe().map_err(|_| "无法定位 X11 工作进程")?;
                    run(&program, Filters { app, pid, frame: None }).await
                }
                Action::WindowState(target) => {
                    let _permit = self
                        .native
                        .acquire()
                        .await
                        .map_err(|_| "电脑操作服务已关闭")?;
                    let program =
                        std::env::current_exe().map_err(|_| "无法定位辅助功能工作进程")?;
                    let snapshot = accessibility::read(&program, &target).await?;
                    self.elements.lock().await.remember(
                        session,
                        target.pid,
                        target.window_id,
                        snapshot,
                    )
                }
                Action::Input(target, aiclaw_app_server::computer::WindowInput::TypeText(text)) => {
                    let _permit = self
                        .native
                        .acquire()
                        .await
                        .map_err(|_| "电脑操作服务已关闭")?;
                    let program =
                        std::env::current_exe().map_err(|_| "无法定位辅助功能工作进程")?;
                    accessibility::type_text(&program, target, text).await
                }
                Action::Input(target, action) => {
                    let permit = self
                        .native
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| "电脑操作服务已关闭")?;
                    let cancel = CancellationToken::new();
                    let _stop_on_drop = cancel.clone().drop_guard();
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        input::apply(target, action, &cancel)
                    })
                    .await
                    .map_err(|_| "X11 窗口输入失败".to_owned())?
                }
                Action::Element(target, operation) => {
                    let _permit = self
                        .native
                        .acquire()
                        .await
                        .map_err(|_| "电脑操作服务已关闭")?;
                    let program =
                        std::env::current_exe().map_err(|_| "无法定位辅助功能工作进程")?;
                    let command = self
                        .elements
                        .lock()
                        .await
                        .take(session, target, operation)?;
                    accessibility::apply(&program, command).await
                }
            }
        })
    }
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Filters {
    app: Option<String>,
    pid: Option<u32>,
    frame: Option<u32>,
}

async fn run(program: &Path, filters: Filters) -> Result<Value, String> {
    let payload = serde_json::to_vec(&filters).map_err(|_| "无法准备 X11 窗口查询参数")?;
    let data = worker::exchange(
        program,
        &[WORKER.into(), std::process::id().to_string()],
        Some(&payload),
        512 * 1024,
        Duration::from_secs(5),
    )
    .await?;
    serde_json::from_slice(&data).map_err(|_| "X11 工作进程返回了无效的窗口列表".into())
}

pub(crate) fn worker_command() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    let flag = args.next()?;
    if flag == OsStr::new(capture::WORKER) {
        return Some(capture::worker_command(args));
    }
    if flag == OsStr::new(accessibility::WORKER) {
        return Some(accessibility::worker_command(args));
    }
    if flag != OsStr::new(WORKER) {
        return None;
    }
    let parent = args
        .next()
        .and_then(|arg| arg.to_str()?.parse::<u32>().ok());
    let result = match parent {
        Some(parent) if parent != 0 && args.next().is_none() => read_filters()
            .and_then(|filters| windows(parent, filters))
            .and_then(|result| serde_json::to_vec(&result).map_err(|_| "无法编码 X11 窗口列表")),
        _ => Err("X11 窗口查询参数无效"),
    };
    Some(worker::reply(result))
}

fn read_filters() -> Result<Filters, &'static str> {
    let invalid = "X11 窗口查询参数无效";
    let mut input = Vec::new();
    io::stdin()
        .take(MAX_REQUEST + 1)
        .read_to_end(&mut input)
        .map_err(|_| invalid)?;
    if input.len() as u64 > MAX_REQUEST {
        return Err(invalid);
    }
    let filters: Filters = serde_json::from_slice(&input).map_err(|_| invalid)?;
    if filters
        .pid
        .is_some_and(|pid| pid == 0 || pid > i32::MAX as u32)
        || filters.app.as_ref().is_some_and(|app| {
            app.trim().is_empty() || app.chars().count() > 200 || app.chars().any(char::is_control)
        })
    {
        return Err(invalid);
    }
    Ok(filters)
}

fn display() -> Result<String, &'static str> {
    let session = std::env::var("XDG_SESSION_TYPE").unwrap_or_default();
    if session.eq_ignore_ascii_case("wayland")
        || !session.eq_ignore_ascii_case("x11") && std::env::var_os("WAYLAND_DISPLAY").is_some()
    {
        return Err("Wayland 会话尚不支持原生窗口发现");
    }
    std::env::var("DISPLAY")
        .ok()
        .filter(|display| local_display(display))
        .ok_or("当前会话未提供本地 X11 显示")
}

fn local_display(display: &str) -> bool {
    let Some(number) = display
        .strip_prefix(':')
        .or_else(|| display.strip_prefix("unix:"))
    else {
        return false;
    };
    let (display, screen) = number.split_once('.').map_or((number, "0"), |pair| pair);
    [display, screen].iter().all(|number| {
        !number.is_empty()
            && number.bytes().all(|byte| byte.is_ascii_digit())
            && number.parse::<u16>().is_ok()
    })
}

struct Atoms {
    stacking: Atom,
    clients: Atom,
    title: Atom,
    utf8: Atom,
}

impl Atoms {
    fn load(connection: &RustConnection) -> Option<Self> {
        let intern =
            |name: &[u8]| Some(connection.intern_atom(true, name).ok()?.reply().ok()?.atom);
        Some(Self {
            stacking: intern(b"_NET_CLIENT_LIST_STACKING")?,
            clients: intern(b"_NET_CLIENT_LIST")?,
            title: intern(b"_NET_WM_NAME")?,
            utf8: intern(b"UTF8_STRING")?,
        })
    }
}

fn connect() -> Result<(RustConnection, Window), &'static str> {
    let display = display()?;
    let (connection, screen) =
        x11rb::connect(Some(&display)).map_err(|_| "无法连接本地 X11 显示")?;
    let version = res::query_version(&connection, 1, 2)
        .ok()
        .and_then(|request| request.reply().ok())
        .ok_or("X11 未提供可校验的窗口进程归属")?;
    if (version.server_major, version.server_minor) < (1, 2) {
        return Err("当前 X11 Resource 扩展无法校验窗口的所属进程");
    }
    let root = connection
        .setup()
        .roots
        .get(screen)
        .ok_or("X11 屏幕不可读取")?
        .root;
    Ok((connection, root))
}

fn current_uid() -> Result<u32, &'static str> {
    fs::metadata("/proc/self")
        .map(|metadata| metadata.uid())
        .map_err(|_| "无法校验当前 Linux 用户")
}

fn windows(parent: u32, filters: Filters) -> Result<Value, &'static str> {
    let (connection, root) = connect()?;
    let atoms = Atoms::load(&connection).ok_or("X11 窗口属性不可读取")?;
    let uid = current_uid()?;
    let (candidates, too_many) = candidates(&connection, root, &atoms)?;
    if let Some(id) = filters.frame {
        let Some(pid) = filters.pid.filter(|pid| *pid != parent && *pid != std::process::id()) else {
            return Err("找不到可定位的 X11 目标窗口");
        };
        if !candidates.contains(&id) || owner_pid(&connection, id) != Some(pid)
            || app_name(pid, uid).is_none()
        {
            return Err("找不到可定位的 X11 目标窗口");
        }
        return overlay_frame(&connection, root, id, pid).ok_or("目标 X11 窗口不可见");
    }
    let app_filter = filters.app.as_deref().map(str::trim).map(str::to_lowercase);
    let worker_pid = std::process::id();
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    let mut truncated = too_many || candidates.len() > MAX_VISITED;
    for window in candidates.into_iter().take(MAX_VISITED) {
        if !seen.insert(window) {
            continue;
        }
        let Some(pid) = owner_pid(&connection, window).filter(|pid| {
            *pid != parent
                && *pid != worker_pid
                && filters.pid.is_none_or(|expected| expected == *pid)
        }) else {
            continue;
        };
        let Some(app) = app_name(pid, uid) else {
            continue;
        };
        if app_filter
            .as_ref()
            .is_some_and(|filter| !app.to_lowercase().contains(filter))
        {
            continue;
        }
        let Ok(attributes) = connection
            .get_window_attributes(window)
            .map_err(|_| "无法发送 X11 窗口查询")?
            .reply()
        else {
            continue;
        };
        if attributes.class != WindowClass::INPUT_OUTPUT || attributes.override_redirect {
            continue;
        }
        let Some(title) = title(&connection, window, &atoms) else {
            continue;
        };
        if owner_pid(&connection, window) != Some(pid) {
            continue;
        }
        if rows.len() == MAX_WINDOWS {
            truncated = true;
            break;
        }
        rows.push(json!({
            "pid":pid,"window_id":window,"app":app,"title":title,
            "onscreen":attributes.map_state == MapState::VIEWABLE
        }));
    }
    Ok(json!({"windows":rows,"truncated":truncated}))
}

fn overlay_frame(
    connection: &RustConnection,
    root: Window,
    window: Window,
    pid: u32,
) -> Option<Value> {
    let frame = visible_frame(connection, root, window, pid)?;
    Some(json!({"x":frame.x,"y":frame.y,"width":frame.width,"height":frame.height}))
}

fn visible_frame(
    connection: &RustConnection,
    root: Window,
    window: Window,
    pid: u32,
) -> Option<aiclaw_app_server::computer::WindowFrame> {
    let attrs = connection
        .get_window_attributes(window)
        .ok()?
        .reply()
        .ok()?;
    if attrs.class != WindowClass::INPUT_OUTPUT
        || attrs.override_redirect
        || attrs.map_state != MapState::VIEWABLE
    {
        return None;
    }
    let geometry = connection.get_geometry(window).ok()?.reply().ok()?;
    let position = connection
        .translate_coordinates(window, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    if owner_pid(connection, window) != Some(pid) || !position.same_screen {
        return None;
    }
    Some(aiclaw_app_server::computer::WindowFrame {
        x: f64::from(position.dst_x),
        y: f64::from(position.dst_y),
        width: f64::from(geometry.width),
        height: f64::from(geometry.height),
    })
}

fn candidates(
    connection: &RustConnection,
    root: Window,
    atoms: &Atoms,
) -> Result<(Vec<Window>, bool), &'static str> {
    let failed = "无法读取 X11 顶层窗口";
    for atom in [atoms.stacking, atoms.clients]
        .into_iter()
        .filter(|atom| *atom != 0)
    {
        let property = connection
            .get_property(false, root, atom, AtomEnum::WINDOW, 0, MAX_VISITED as u32)
            .map_err(|_| failed)?
            .reply()
            .map_err(|_| failed)?;
        if property.type_ == u32::from(AtomEnum::WINDOW)
            && let Some(ids) = property.value32()
        {
            let mut windows: Vec<_> = ids.collect();
            windows.reverse();
            windows.retain(|id| *id != 0 && *id != root);
            return Ok((windows, property.bytes_after > 0));
        }
    }
    // Without an EWMH window manager (for example Xvfb), only consider root children.
    let mut windows = connection
        .query_tree(root)
        .map_err(|_| failed)?
        .reply()
        .map_err(|_| failed)?
        .children;
    windows.reverse();
    Ok((windows, false))
}

fn owner_pid(connection: &RustConnection, window: Window) -> Option<u32> {
    let ids = res::query_client_ids(
        connection,
        &[ClientIdSpec {
            client: window,
            mask: ClientIdMask::LOCAL_CLIENT_PID,
        }],
    )
    .ok()?
    .reply()
    .ok()?
    .ids;
    ids.into_iter().find_map(|id| {
        let pid = *id.value.first()?;
        (id.spec.mask == ClientIdMask::LOCAL_CLIENT_PID && pid > 0 && pid <= i32::MAX as u32)
            .then_some(pid)
    })
}

fn app_name(pid: u32, uid: u32) -> Option<String> {
    let process = format!("/proc/{pid}");
    if fs::metadata(&process).ok()?.uid() != uid {
        return None;
    }
    let exe = fs::read_link(Path::new(&process).join("exe")).ok()?;
    let name = exe.file_name()?.to_str()?;
    if ["aiclaw", "AIClaw", "aiclaw-desktop", "claw-agent"].contains(&name) {
        return None;
    }
    Some(name.to_owned())
}

fn title(connection: &RustConnection, window: Window, atoms: &Atoms) -> Option<String> {
    let property = |name: Atom, kind: Atom| {
        let value = connection
            .get_property(false, window, name, kind, 0, 256)
            .ok()?
            .reply()
            .ok()?;
        (value.type_ == kind && value.format == 8 && !value.value.is_empty()).then_some(value.value)
    };
    let title = if atoms.title != 0
        && atoms.utf8 != 0
        && let Some(utf8) = property(atoms.title, atoms.utf8)
    {
        String::from_utf8_lossy(&utf8).into_owned()
    } else {
        let title = property(AtomEnum::WM_NAME.into(), AtomEnum::STRING.into())?;
        title.into_iter().map(char::from).collect()
    };
    let title: String = title
        .chars()
        .filter(|ch| !ch.is_control())
        .take(256)
        .collect();
    (!title.trim().is_empty()).then_some(title)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aiclaw_app_server::computer::{ElementOperation, ElementTarget};
    use std::{
        process::{Child, Command, Stdio},
        thread,
        time::Instant,
    };
    use x11rb::wrapper::ConnectionExt as _;

    #[test]
    fn uses_only_local_x11_displays() {
        for display in [":0", "unix:19", ":13.2"] {
            assert!(local_display(display), "{display}");
        }
        for display in [
            "",
            "localhost:0",
            "192.0.2.1:3",
            ":1.2.3",
            "unix:/path:0",
            ":+1",
        ] {
            assert!(!local_display(display), "{display}");
        }
    }

    struct Fixture(Child);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "requires Xvfb, xmessage, and the built desktop executable"]
    fn verifies_x11_window_discovery_and_capture() {
        const TITLE: &str = "AIClaw X11 Window Fixture";
        let program = std::env::var_os("AICLAW_LINUX_COMPUTER_PROGRAM").unwrap();
        let program = Path::new(&program);
        let mut fixture = Fixture(
            Command::new("xmessage")
                .args([
                    "-title",
                    TITLE,
                    "-geometry",
                    "320x180+40+50",
                    "-bg",
                    "#26724a",
                    "-buttons",
                    "Close",
                    "X11 test window",
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let pid = fixture.0.id();
        let query = |pid, app: &str| {
            runtime
                .block_on(run(
                    program,
                    Filters {
                        pid: Some(pid),
                        app: Some(app.into()),
                        frame: None,
                    },
                ))
                .unwrap()
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let id = loop {
            let output = query(pid, "XMessage");
            let rows = output["windows"].as_array().unwrap();
            if let Some(row) = rows.iter().find(|row| row["title"] == TITLE) {
                assert_eq!(row["pid"], pid);
                assert_eq!(row["onscreen"], true);
                break row["window_id"].as_u64().unwrap() as u32;
            }
            assert!(fixture.0.try_wait().unwrap().is_none(), "fixture exited");
            assert!(Instant::now() < deadline, "fixture not listed: {output}");
            thread::sleep(Duration::from_millis(100));
        };
        let (connection, _) = x11rb::connect(None).unwrap();
        let spoofed_pid = pid + 1;
        let wm_pid = connection
            .intern_atom(false, b"_NET_WM_PID")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        connection
            .change_property32(
                x11rb::protocol::xproto::PropMode::REPLACE,
                id,
                wm_pid,
                AtomEnum::CARDINAL,
                &[spoofed_pid],
            )
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(query(pid, "xmessage")["windows"][0]["window_id"], id);
        let query_frame = |target_pid| {
            runtime.block_on(run(
                program,
                Filters { pid: Some(target_pid), app: None, frame: Some(id) },
            ))
        };
        let frame: aiclaw_app_server::computer::WindowFrame =
            serde_json::from_value(query_frame(pid).unwrap()).unwrap();
        assert_eq!((frame.width, frame.height), (320.0, 180.0));
        assert!(query_frame(spoofed_pid).is_err());
        assert!(
            query(spoofed_pid, "xmessage")["windows"]
                .as_array()
                .unwrap()
                .iter()
                .all(|row| row["window_id"] != id)
        );
        assert_eq!(query(pid, "different-program")["windows"], json!([]));
        let capture_window = |owner| runtime.block_on(capture::run(program, owner, id, 160));
        let first = image::load_from_memory(&capture_window(pid).unwrap())
            .unwrap()
            .into_rgb8();
        assert_eq!(first.width().max(first.height()), 160);
        assert!(first.pixels().any(|pixel| pixel.0 == [38, 114, 74]));
        assert!(capture_window(spoofed_pid).is_err());

        // Hold the target backing storage while drawing a separate red window over it.
        use x11rb::protocol::{
            composite::{self, Redirect},
            xproto::{ConfigureWindowAux, CreateWindowAux, StackMode},
        };
        let bounds = connection.get_geometry(id).unwrap().reply().unwrap();
        composite::query_version(&connection, 0, 4)
            .unwrap()
            .reply()
            .unwrap();
        composite::redirect_window(&connection, id, Redirect::AUTOMATIC)
            .unwrap()
            .check()
            .unwrap();
        let overlay = connection.generate_id().unwrap();
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                overlay,
                bounds.root,
                bounds.x,
                bounds.y,
                bounds.width,
                bounds.height,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().background_pixel(0x00ff_0000),
            )
            .unwrap()
            .check()
            .unwrap();
        connection.map_window(overlay).unwrap().check().unwrap();
        connection
            .configure_window(
                overlay,
                &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
            )
            .unwrap()
            .check()
            .unwrap();
        assert_eq!(
            connection
                .get_window_attributes(overlay)
                .unwrap()
                .reply()
                .unwrap()
                .map_state,
            MapState::VIEWABLE
        );
        let covered = image::load_from_memory(&capture_window(pid).unwrap())
            .unwrap()
            .into_rgb8();
        assert!(covered.pixels().any(|pixel| pixel.0 == [38, 114, 74]));
        assert!(covered.pixels().all(|pixel| pixel.0 != [255, 0, 0]));
    }

    #[test]
    #[ignore = "requires Xvfb, GTK 3, a D-Bus session, and the built desktop executable"]
    fn reads_only_the_selected_x11_accessibility_tree() {
        let program = std::env::var_os("AICLAW_LINUX_COMPUTER_PROGRAM").unwrap();
        let program = Path::new(&program);
        let fixture_source = r#"
import gi
gi.require_version("Gtk", "3.0")
from gi.repository import Gtk
windows = []
for title, value, position in [
    ("AIClaw AT-SPI Target", "readable fixture value", (40, 50)),
    ("AIClaw AT-SPI Other", "different window text", (450, 50)),
]:
    win = Gtk.Window(title=title)
    win.move(*position)
    win.set_default_size(320, 180)
    box = Gtk.Box(orientation=Gtk.Orientation.VERTICAL, spacing=8)
    win.add(box)
    entry = Gtk.Entry()
    entry.set_text(value)
    entry.get_accessible().set_name("Fixture input")
    box.pack_start(entry, False, False, 0)
    password = Gtk.Entry()
    password.set_visibility(False)
    password.set_text("secret fixture password")
    box.pack_start(password, False, False, 0)
    button = Gtk.Button(label="Click AT-SPI fixture")
    button.connect("clicked", lambda _button, owner=win: owner.set_title("Clicked AT-SPI fixture"))
    box.pack_start(button, False, False, 0)
    win.show_all()
    win.set_focus(entry)
    windows.append(win)
Gtk.main()
"#;
        let mut fixture = Fixture(
            Command::new("/usr/bin/python3")
                .args(["-c", fixture_source])
                .env_remove("NO_AT_BRIDGE")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let pid = fixture.0.id();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(12);
        let (id, readable) = loop {
            let rows = runtime
                .block_on(run(
                    program,
                    Filters {
                        app: None,
                        pid: Some(pid),
                        frame: None,
                    },
                ))
                .unwrap();
            if let Some(row) = rows["windows"]
                .as_array()
                .unwrap()
                .iter()
                .find(|row| row["title"] == "AIClaw AT-SPI Target")
            {
                let id = row["window_id"].as_u64().unwrap();
                let query: WindowQuery = serde_json::from_value(json!({
                    "pid":pid,"window_id":id,"timeout_ms":3500
                }))
                .unwrap();
                match runtime.block_on(accessibility::read(program, &query)) {
                    Ok(value) => break (id, value.state),
                    Err(error) if Instant::now() >= deadline => {
                        panic!("AT-SPI tree unavailable: {error}")
                    }
                    Err(_) => {}
                }
            }
            assert!(fixture.0.try_wait().unwrap().is_none(), "fixture exited");
            assert!(
                Instant::now() < deadline,
                "GTK fixture window not found: {rows}"
            );
            thread::sleep(Duration::from_millis(100));
        };
        assert_eq!(readable["pid"], pid);
        assert!(!readable.to_string().contains("secret fixture password"));
        assert!(!readable.to_string().contains("different window text"));
        let query: WindowQuery = serde_json::from_value(json!({
            "pid":pid,"window_id":id,"timeout_ms":3500,"query":"READABLE FIXTURE VALUE"
        }))
        .unwrap();
        let filtered = runtime
            .block_on(accessibility::read(program, &query))
            .unwrap();
        let mut snapshots = accessibility::Snapshots::default();
        let filtered = snapshots
            .remember("primary", pid, id as u32, filtered)
            .unwrap();
        let previous = runtime
            .block_on(accessibility::read(program, &query))
            .unwrap();
        let previous = snapshots
            .remember("before-change", pid, id as u32, previous)
            .unwrap();
        let rows = filtered["elements"].as_array().unwrap();
        let match_row = rows
            .iter()
            .find(|row| row["value"] == "readable fixture value")
            .unwrap_or_else(|| panic!("fixture text missing: {readable}"));
        assert!(
            rows.iter()
                .any(|row| row["element_index"] == match_row["parent_index"])
        );
        let stale = WindowQuery {
            pid: pid + 1,
            query: None,
            ..query
        };
        assert!(
            runtime
                .block_on(accessibility::read(program, &stale))
                .is_err()
        );
        let target = |row: &Value| ElementTarget {
            pid,
            window_id: id as u32,
            token: row["element_token"].as_str().unwrap().into(),
        };
        assert!(
            snapshots
                .take("unrelated", target(match_row), ElementOperation::Click)
                .is_err()
        );
        let write = snapshots
            .take(
                "primary",
                target(match_row),
                ElementOperation::SetValue("Updated GTK fixture".into()),
            )
            .unwrap();
        assert_eq!(
            runtime
                .block_on(accessibility::apply(program, write))
                .unwrap()["verified"],
            true
        );
        assert!(
            snapshots
                .take(
                    "primary",
                    target(match_row),
                    ElementOperation::SetValue("Replay".into())
                )
                .is_err()
        );
        let before = previous["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["value"] == "readable fixture value")
            .unwrap();
        let write_from_old_snapshot = snapshots
            .take(
                "before-change",
                target(before),
                ElementOperation::SetValue("Overwrite".into()),
            )
            .unwrap();
        assert!(
            runtime
                .block_on(accessibility::apply(program, write_from_old_snapshot))
                .is_err()
        );
        let complete = WindowQuery {
            pid,
            query: None,
            ..stale
        };
        let updated = runtime
            .block_on(accessibility::read(program, &complete))
            .unwrap();
        let updated = snapshots
            .remember("primary", pid, id as u32, updated)
            .unwrap();
        let elements = updated["elements"].as_array().unwrap();
        assert!(
            elements
                .iter()
                .any(|row| row["value"] == "Updated GTK fixture")
        );
        let address = aiclaw_app_server::computer::InputTarget {
            pid,
            window_id: id as u32,
        };
        let cancel = CancellationToken::new();
        let (connection, _) = connect().unwrap();
        connection
            .set_input_focus(
                x11rb::protocol::xproto::InputFocus::PARENT,
                address.window_id,
                x11rb::CURRENT_TIME,
            )
            .unwrap()
            .check()
            .unwrap();
        input::apply(
            address,
            aiclaw_app_server::computer::WindowInput::Key {
                key: "a".into(),
                modifiers: vec!["ctrl".into()],
            },
            &cancel,
        )
        .unwrap();
        thread::sleep(Duration::from_millis(100));
        assert!(
            runtime
                .block_on(accessibility::type_text(
                    program,
                    aiclaw_app_server::computer::InputTarget {
                        pid: pid + 1,
                        ..address
                    },
                    "must not reach a different process".into(),
                ))
                .is_err()
        );
        let first = runtime
            .block_on(accessibility::type_text(program, address, "中文🙂".into()))
            .unwrap();
        assert_eq!(first["verified"], true);
        assert_eq!(first["caret_verified"], true);
        let second = runtime
            .block_on(accessibility::type_text(program, address, "追加".into()))
            .unwrap();
        assert_eq!(second["verified"], true);
        let values = runtime
            .block_on(accessibility::read(program, &complete))
            .unwrap()
            .state;
        assert!(
            values["elements"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["value"] == "中文🙂追加"),
            "fixture did not replace the selection and insert at the new caret: {values}"
        );
        let button = elements
            .iter()
            .find(|row| row["label"] == "Click AT-SPI fixture")
            .unwrap();
        let click = snapshots
            .take("primary", target(button), ElementOperation::Click)
            .unwrap();
        assert_eq!(
            runtime
                .block_on(accessibility::apply(program, click))
                .unwrap()["dispatched"],
            true
        );
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let windows = runtime
                .block_on(run(
                    program,
                    Filters {
                        app: None,
                        pid: Some(pid),
                        frame: None,
                    },
                ))
                .unwrap();
            if windows["windows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["title"] == "Clicked AT-SPI fixture")
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "fixture did not receive the click"
            );
            thread::sleep(Duration::from_millis(50));
        }
    }
}
