use std::{collections::HashMap, path::Path, sync::Arc};

use aiclaw_app_server::computer::{Action, Capture, ComputerHost, Observation, WindowQuery};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use windows::{
    Win32::{
        Foundation::{CloseHandle, HANDLE, HWND, LPARAM, RECT},
        Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute},
        Security::{EqualSid, GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser},
        System::Threading::{
            GetCurrentProcess, OpenProcess, OpenProcessToken, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
        },
        UI::WindowsAndMessaging::{
            EnumWindows, GA_ROOT, GetAncestor, GetWindowRect, GetWindowTextW,
            GetWindowThreadProcessId, IsIconic, IsWindowVisible,
        },
    },
    core::{BOOL, PWSTR},
};

#[path = "windows_accessibility.rs"]
mod accessibility;
#[path = "windows_capture.rs"]
mod capture;
#[path = "windows_worker.rs"]
mod worker;

pub(crate) fn worker_command() -> Option<i32> {
    capture::capture_worker_command().or_else(accessibility::accessibility_worker_command)
}

const MAX_WINDOWS: usize = 80;
const MAX_VISITED: usize = 2048;

pub(crate) struct Desktop(Arc<Semaphore>);

impl Desktop {
    pub(crate) fn new() -> std::io::Result<Self> {
        Ok(Self(Arc::new(Semaphore::new(1))))
    }
}

impl ComputerHost for Desktop {
    fn supports_capture(&self) -> bool {
        true
    }

    fn capture<'a>(&'a self, target: &'a WindowQuery) -> Capture<'a> {
        Box::pin(async move {
            let _permit = self.0.acquire().await.map_err(|_| "电脑操作服务已关闭")?;
            let program = std::env::current_exe().map_err(|_| "无法定位截图工作进程")?;
            capture::run(&program, target.pid, target.window_id, target.max_dimension).await
        })
    }

    fn observe(&self, action: Action) -> Observation<'_> {
        Box::pin(async move {
            match action {
                Action::Permissions => Ok(json!({
                    "platform":"windows","windowEnumeration":"currentInteractiveDesktop",
                    "accessibility":null,"screenRecording":null,"windowCapture":true,"windowTree":true
                })),
                Action::Windows { app, pid } => {
                    let permit = self
                        .0
                        .clone()
                        .acquire_owned()
                        .await
                        .map_err(|_| "电脑操作服务已关闭")?;
                    let cancel = CancellationToken::new();
                    let _stop_on_drop = cancel.clone().drop_guard();
                    // Keep the permit until the native call exits, even when the turn stops.
                    tokio::task::spawn_blocking(move || {
                        let _permit = permit;
                        windows(app, pid, &cancel)
                    })
                    .await
                    .map_err(|_| "Windows 窗口列表读取失败".to_owned())?
                }
                Action::WindowState(target) => {
                    let _permit = self.0.acquire().await.map_err(|_| "电脑操作服务已关闭")?;
                    let program =
                        std::env::current_exe().map_err(|_| "无法定位辅助功能工作进程")?;
                    accessibility::run(&program, &target).await
                }
                _ => Err("当前 Windows 后端无法操作窗口元素".into()),
            }
        })
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}

// The TOKEN_USER returned by Windows points into its caller-owned buffer.
// Keep the buffer aligned and in place for the entire comparison.
type TokenBuffer = [usize; 32];

fn token_user(process: HANDLE, buffer: &mut TokenBuffer) -> Option<()> {
    let mut handle = HANDLE::default();
    unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut handle) }.ok()?;
    let token = OwnedHandle(handle);
    let mut used = 0;
    unsafe {
        GetTokenInformation(
            token.0,
            TokenUser,
            Some(buffer.as_mut_ptr().cast()),
            size_of::<TokenBuffer>() as u32,
            &mut used,
        )
    }
    .ok()?;
    Some(())
}

fn application_name(pid: u32, current_user: &TokenBuffer) -> Option<String> {
    let process =
        OwnedHandle(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()? });
    let mut owner = TokenBuffer::default();
    token_user(process.0, &mut owner)?;
    let user = |buffer: &TokenBuffer| {
        // A successful TokenUser query initializes an aligned TOKEN_USER at offset zero.
        unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
    };
    unsafe { EqualSid(user(&owner), user(current_user)) }.ok()?;
    let mut path = [0_u16; 32768];
    let mut size = path.len() as u32;
    unsafe {
        QueryFullProcessImageNameW(
            process.0,
            PROCESS_NAME_WIN32,
            PWSTR(path.as_mut_ptr()),
            &mut size,
        )
    }
    .ok()?;
    let path = String::from_utf16_lossy(path.get(..size as usize)?);
    let name = Path::new(&path).file_stem()?.to_str()?;
    if [
        "aiclaw",
        "aiclaw-desktop",
        "electron",
        "claw-agent",
        "aiclawcomputeruse",
    ]
    .iter()
    .any(|excluded| name.eq_ignore_ascii_case(excluded))
    {
        return None;
    }
    Some(name.to_owned())
}

fn target_thread(window: HWND, pid: u32) -> Option<u32> {
    let mut owner = 0;
    let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut owner)) };
    (thread != 0
        && owner == pid
        && unsafe { GetAncestor(window, GA_ROOT) } == window
        && unsafe { IsWindowVisible(window) }.as_bool())
    .then_some(thread)
}

fn target_window(parent: u32, pid: u32, id: u32) -> Result<(HWND, u32), &'static str> {
    if parent == 0 || pid == 0 || pid == parent || pid == std::process::id() || id == 0 {
        return Err("Windows 目标窗口参数无效");
    }
    // Windows sign-extends the window handle's lower 32 bits across callers.
    let window = HWND((id as i32 as isize) as *mut _);
    let mut user = TokenBuffer::default();
    token_user(unsafe { GetCurrentProcess() }, &mut user).ok_or("无法确定当前 Windows 用户")?;
    application_name(pid, &user).ok_or("该进程不属于当前用户或不可读取")?;
    let thread = target_thread(window, pid).ok_or("窗口与进程不匹配，请重新列出窗口")?;
    Ok((window, thread))
}

struct Enumeration<'a> {
    current_user: &'a TokenBuffer,
    cancel: &'a CancellationToken,
    pid: Option<u32>,
    app: Option<String>,
    applications: HashMap<u32, Option<String>>,
    rows: Vec<Value>,
    visited: usize,
    truncated: bool,
}

impl Enumeration<'_> {
    fn inspect(&mut self, window: HWND) -> bool {
        if self.cancel.is_cancelled() {
            return false;
        }
        if self.visited == MAX_VISITED {
            self.truncated = true;
            return false;
        }
        self.visited += 1;
        if let Some(row) = self.row(window) {
            if self.rows.len() == MAX_WINDOWS {
                self.truncated = true;
                return false;
            }
            self.rows.push(row);
        }
        true
    }

    fn row(&mut self, window: HWND) -> Option<Value> {
        let mut pid = 0;
        let thread = unsafe { GetWindowThreadProcessId(window, Some(&mut pid)) };
        if thread == 0
            || pid == 0
            || pid > i32::MAX as u32
            || pid == std::process::id()
            || self.pid.is_some_and(|expected| pid != expected)
            || !unsafe { IsWindowVisible(window) }.as_bool()
        {
            return None;
        }
        let app = self
            .applications
            .entry(pid)
            .or_insert_with(|| application_name(pid, self.current_user))
            .as_ref()?;
        if self
            .app
            .as_ref()
            .is_some_and(|filter| !app.to_lowercase().contains(filter))
        {
            return None;
        }
        let mut title = [0; 1025];
        let count = unsafe { GetWindowTextW(window, &mut title) };
        let title: String = String::from_utf16_lossy(title.get(..usize::try_from(count).ok()?)?)
            .chars()
            .filter(|ch| !ch.is_control())
            .take(256)
            .collect();
        let mut bounds = RECT::default();
        if title.trim().is_empty()
            || unsafe { GetWindowRect(window, &mut bounds) }.is_err()
            || bounds.right <= bounds.left
            || bounds.bottom <= bounds.top
        {
            return None;
        }
        let mut cloaked = 0_u32;
        let _ = unsafe {
            DwmGetWindowAttribute(
                window,
                DWMWA_CLOAKED,
                (&mut cloaked as *mut u32).cast(),
                size_of::<u32>() as u32,
            )
        };
        let mut live_pid = 0;
        if unsafe { GetWindowThreadProcessId(window, Some(&mut live_pid)) } != thread
            || live_pid != pid
        {
            return None;
        }
        // HWND shares its lower 32 bits across 32- and 64-bit callers.
        let window_id = window.0 as usize as u32;
        (window_id != 0).then(|| {
            json!({
                "pid":pid, "window_id":window_id, "app":app, "title":title,
                "onscreen":cloaked == 0 && !unsafe { IsIconic(window) }.as_bool()
            })
        })
    }
}

unsafe extern "system" fn inspect(window: HWND, context: LPARAM) -> BOOL {
    // EnumWindows invokes this synchronously while the state is alive.
    let state = unsafe { &mut *(context.0 as *mut Enumeration<'_>) };
    BOOL::from(state.inspect(window))
}

fn windows(
    app: Option<String>,
    pid: Option<u32>,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let mut current_user = TokenBuffer::default();
    token_user(unsafe { GetCurrentProcess() }, &mut current_user)
        .ok_or("无法确定当前 Windows 用户")?;
    let mut state = Enumeration {
        current_user: &current_user,
        cancel,
        pid,
        app: app.map(|value| value.to_lowercase()),
        applications: HashMap::new(),
        rows: Vec::new(),
        visited: 0,
        truncated: false,
    };
    let result = unsafe {
        EnumWindows(
            Some(inspect),
            LPARAM((&mut state as *mut Enumeration<'_>) as isize),
        )
    };
    if cancel.is_cancelled() {
        return Err("已停止读取窗口列表".into());
    }
    if result.is_err() && !state.truncated {
        return Err("无法读取当前 Windows 桌面的窗口列表".into());
    }
    Ok(json!({"windows":state.rows,"truncated":state.truncated}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        process::{Child, Command, Stdio},
        thread,
        time::{Duration, Instant},
    };

    struct Fixture(Child);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn enumerates_fixture_on_current_windows_desktop() {
        const TITLE: &str = "AIClaw Win32 Window Fixture";
        let script = format!(
            "Add-Type -AssemblyName System.Windows.Forms; \
             $form = New-Object System.Windows.Forms.Form; \
             $form.Text = '{TITLE}'; \
             $form.BackColor = [System.Drawing.Color]::FromArgb(23, 145, 76); \
             $edit = New-Object System.Windows.Forms.TextBox; \
             $edit.Text = 'Readable Fixture Value'; \
             $edit.Top = 12; $edit.Left = 12; $form.Controls.Add($edit); \
             $password = New-Object System.Windows.Forms.TextBox; \
             $password.UseSystemPasswordChar = $true; \
             $password.Text = 'Fixture Password Must Stay Private'; \
             $password.Top = 42; $password.Left = 12; $form.Controls.Add($password); \
             [System.Windows.Forms.Application]::Run($form)"
        );
        let mut fixture = Fixture(
            Command::new("powershell.exe")
                .args([
                    "-NoLogo",
                    "-NoProfile",
                    "-NonInteractive",
                    "-STA",
                    "-Command",
                    &script,
                ])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let pid = fixture.0.id();
        let cancel = CancellationToken::new();
        let deadline = Instant::now() + Duration::from_secs(12);
        let window_id = loop {
            let output = windows(Some("PowerShell".into()), Some(pid), &cancel).unwrap();
            let rows = output["windows"].as_array().unwrap();
            if let Some(row) = rows.iter().find(|row| row["title"] == TITLE) {
                assert_eq!(row["pid"], pid);
                let window_id = row["window_id"].as_u64().unwrap() as u32;
                assert!(window_id > 0);
                assert!(rows.iter().all(|row| row["pid"] == pid));
                break window_id;
            }
            assert!(fixture.0.try_wait().unwrap().is_none(), "fixture exited");
            assert!(Instant::now() < deadline, "fixture window was not found");
            thread::sleep(Duration::from_millis(100));
        };
        assert_eq!(
            windows(Some("unmatched-application".into()), Some(pid), &cancel).unwrap()["windows"],
            json!([])
        );
        assert_eq!(
            windows(None, Some(std::process::id()), &cancel).unwrap()["windows"],
            json!([])
        );
        cancel.cancel();
        assert!(windows(None, Some(pid), &cancel).is_err());

        if let Some(program) = std::env::var_os("AICLAW_WINDOWS_COMPUTER_PROGRAM") {
            let program = Path::new(&program);
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            let bytes = runtime
                .block_on(capture::run(program, pid, window_id, 240))
                .unwrap();
            let screenshot = image::load_from_memory(&bytes).unwrap().into_rgb8();
            assert!(screenshot.width().max(screenshot.height()) <= 240);
            let center = screenshot.get_pixel(screenshot.width() / 2, screenshot.height() / 2);
            assert_eq!(center.0, [23, 145, 76]);
            assert!(
                runtime
                    .block_on(capture::run(program, pid + 1, window_id, 240))
                    .is_err()
            );
            let query = |target_pid, search: Option<&str>| {
                serde_json::from_value::<WindowQuery>(json!({
                    "pid":target_pid,"window_id":window_id,"timeout_ms":4000,"query":search
                }))
                .unwrap()
            };
            let tree = runtime
                .block_on(accessibility::run(program, &query(pid, None)))
                .unwrap();
            assert_eq!(tree["pid"], pid);
            assert_eq!(tree["window_id"], window_id);
            assert!(
                !tree
                    .to_string()
                    .contains("Fixture Password Must Stay Private")
            );
            let filtered = runtime
                .block_on(accessibility::run(
                    program,
                    &query(pid, Some("readable fixture value")),
                ))
                .unwrap();
            let rows = filtered["elements"].as_array().unwrap();
            let matching = rows
                .iter()
                .find(|row| row["value"] == "Readable Fixture Value")
                .unwrap_or_else(|| panic!("fixture value missing: {tree}"));
            let parent = &matching["parent_index"];
            assert!(rows.iter().any(|row| &row["element_index"] == parent));
            assert!(
                runtime
                    .block_on(accessibility::run(program, &query(pid + 1, None)))
                    .is_err()
            );
        }
    }
}
