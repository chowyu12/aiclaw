use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

use serde_json::{Value, json};

struct Browser {
    id: &'static str,
    name: &'static str,
    url: &'static str,
}

const BROWSERS: &[Browser] = &[
    Browser {
        id: "edge",
        name: "Microsoft Edge",
        url: "edge://extensions",
    },
    Browser {
        id: "chrome",
        name: "Chrome",
        url: "chrome://extensions",
    },
    Browser {
        id: "brave",
        name: "Brave",
        url: "brave://extensions",
    },
    Browser {
        id: "arc",
        name: "Arc",
        url: "chrome://extensions",
    },
    Browser {
        id: "chromium",
        name: "Chromium",
        url: "chrome://extensions",
    },
];

pub(crate) fn installed() -> Vec<Value> {
    BROWSERS
        .iter()
        .filter(|browser| executable(browser).is_some())
        .map(|browser| json!({"id":browser.id,"name":browser.name,"isDefault":false,"fromStore":false}))
        .collect()
}

fn executable(browser: &Browser) -> Option<PathBuf> {
    locations(browser.id).into_iter().find(|path| usable(path))
}

pub(crate) fn open_extensions(id: &str) -> Result<(), String> {
    let browser = BROWSERS
        .iter()
        .find(|browser| browser.id == id)
        .ok_or("不支持此浏览器")?;
    let path = executable(browser).ok_or("找不到此浏览器")?;
    let mut command = if cfg!(target_os = "macos") {
        let mut command = Command::new("/usr/bin/open");
        command.arg("-a").arg(path);
        command
    } else {
        Command::new(path)
    };
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    let mut child = command
        .arg(browser.url)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| format!("无法启动浏览器：{error}"))?;
    #[cfg(target_os = "macos")]
    if !child.wait().map_err(|error| error.to_string())?.success() {
        return Err("无法打开浏览器扩展页".into());
    }
    #[cfg(not(target_os = "macos"))]
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

#[cfg(target_os = "macos")]
fn usable(path: &Path) -> bool {
    path.join("Contents/Info.plist").is_file()
}

#[cfg(not(target_os = "macos"))]
fn usable(path: &Path) -> bool {
    let Ok(metadata) = path.metadata() else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    metadata.is_file()
}

#[cfg(target_os = "macos")]
fn locations(id: &str) -> Vec<PathBuf> {
    let bundle = match id {
        "edge" => "Microsoft Edge.app",
        "chrome" => "Google Chrome.app",
        "brave" => "Brave Browser.app",
        "arc" => "Arc.app",
        "chromium" => "Chromium.app",
        _ => return Vec::new(),
    };
    let mut paths = vec![Path::new("/Applications").join(bundle)];
    if let Some(home) = std::env::home_dir() {
        paths.push(home.join("Applications").join(bundle));
    }
    paths
}

#[cfg(windows)]
fn locations(id: &str) -> Vec<PathBuf> {
    let binary = match id {
        "edge" => "Microsoft/Edge/Application/msedge.exe",
        "chrome" => "Google/Chrome/Application/chrome.exe",
        "brave" => "BraveSoftware/Brave-Browser/Application/brave.exe",
        "chromium" => "Chromium/Application/chrome.exe",
        _ => return Vec::new(),
    };
    ["ProgramFiles(x86)", "ProgramFiles", "LOCALAPPDATA"]
        .into_iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .filter(|directory| directory.is_absolute())
        .map(|directory| directory.join(binary))
        .collect()
}

#[cfg(target_os = "linux")]
fn locations(id: &str) -> Vec<PathBuf> {
    let (binaries, flatpak): (&[&str], &str) = match id {
        "edge" => (
            &["microsoft-edge-stable", "microsoft-edge"],
            "com.microsoft.Edge",
        ),
        "chrome" => (
            &["google-chrome-stable", "google-chrome"],
            "com.google.Chrome",
        ),
        "brave" => (&["brave-browser", "brave"], "com.brave.Browser"),
        "chromium" => (&["chromium", "chromium-browser"], "org.chromium.Chromium"),
        _ => return Vec::new(),
    };
    let mut paths: Vec<_> = ["/usr/bin", "/usr/local/bin", "/snap/bin"]
        .into_iter()
        .flat_map(|root| {
            binaries
                .iter()
                .map(move |binary| Path::new(root).join(binary))
        })
        .collect();
    paths.push(Path::new("/var/lib/flatpak/exports/bin").join(flatpak));
    if let Some(home) = std::env::home_dir() {
        paths.push(home.join(".local/share/flatpak/exports/bin").join(flatpak));
    }
    paths
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn locations(_id: &str) -> Vec<PathBuf> {
    Vec::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_extensions_rejects_urls_and_executable_paths() {
        for input in [
            "chrome://extensions",
            "/Applications/Google Chrome.app",
            "../edge",
        ] {
            assert_eq!(open_extensions(input).unwrap_err(), "不支持此浏览器");
        }
    }
}
