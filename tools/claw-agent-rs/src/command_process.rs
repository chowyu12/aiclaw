#[cfg(windows)]
use std::process::Stdio;
use std::{path::Path, sync::Mutex};

use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
};

pub const MAX_OUTPUT: usize = 1_000_000;

pub async fn stream(
    mut input: impl AsyncRead + Unpin,
    budget: &Mutex<(usize, bool)>,
    notify: &impl Fn(String),
) {
    let mut data = [0; 8192];
    let mut pending = Vec::new();
    loop {
        let count = input.read(&mut data).await.unwrap_or_else(|_| {
            budget.lock().unwrap().1 = true;
            0
        });
        pending.extend_from_slice(&data[..count]);
        // Keep an incomplete UTF-8 character for the next pipe read.
        let end = match std::str::from_utf8(&pending) {
            Err(error) if count != 0 && error.error_len().is_none() => error.valid_up_to(),
            _ => pending.len(),
        };
        if end != 0 {
            let text = String::from_utf8_lossy(&pending[..end]);
            let mut limit = budget.lock().unwrap();
            let mut length = (MAX_OUTPUT - limit.0).min(text.len());
            while !text.is_char_boundary(length) {
                length -= 1;
            }
            limit.0 += length;
            limit.1 |= length < text.len();
            if length != 0 {
                notify(text[..length].into());
            }
            pending.drain(..end);
        }
        if count == 0 {
            break;
        }
    }
}

#[cfg(unix)]
pub fn shell(text: &str) -> Command {
    let program = std::env::var_os("SHELL")
        .filter(|value| Path::new(value).is_absolute())
        .unwrap_or_else(|| "/bin/sh".into());
    let mut command = Command::new(program);
    command.arg("-c").arg(text).process_group(0);
    command
}

#[cfg(windows)]
pub fn shell(text: &str) -> Command {
    let mut command = Command::new(system_executable("cmd.exe"));
    command
        .args(["/d", "/s", "/c"])
        .raw_arg(format!("\"{text}\""))
        .creation_flags(0x08000000);
    command
}

#[cfg(unix)]
pub(crate) fn model_shell(text: &str) -> Command {
    let mut command = Command::new("/bin/sh");
    command.arg("-c").arg(text).process_group(0);
    command
}

#[cfg(windows)]
pub(crate) fn model_shell(text: &str) -> Command {
    let mut command = Command::new(system_executable("WindowsPowerShell/v1.0/powershell.exe"));
    command
        .args(["-NoProfile", "-NonInteractive", "-Command", text])
        .creation_flags(0x08000000);
    command
}

#[cfg(windows)]
fn system_executable(name: &str) -> std::path::PathBuf {
    std::env::var_os("SystemRoot")
        .map(std::path::PathBuf::from)
        .filter(|path| path.is_absolute())
        .unwrap_or_else(|| "C:\\Windows".into())
        .join("System32")
        .join(name)
}

#[cfg(unix)]
pub fn kill_tree(pid: u32) {
    // The shell owns a separate process group, so its descendants stop with it.
    unsafe {
        libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

#[cfg(windows)]
pub fn kill_tree(pid: u32) {
    use std::os::windows::process::CommandExt;
    let _ = std::process::Command::new(system_executable("taskkill.exe"))
        .args(["/pid", &pid.to_string(), "/t", "/f"])
        .creation_flags(0x08000000)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
}
