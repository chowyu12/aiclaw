use std::{
    io::Write,
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use reqwest::{Client, Response, StatusCode, redirect};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tauri::{Emitter, Manager, State, WebviewWindow};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::Mutex,
};

const SITE: &str = "https://zhouyimo.cn/downloads";
const OSS: &str = "https://goaiclaw.oss-cn-shanghai.aliyuncs.com/releases";
const GITHUB: &str = "https://github.com/chowyu12/aiclaw/releases";
const API: &str = "https://api.github.com/repos/chowyu12/aiclaw/releases";
const MAX_JSON: usize = 2 * 1024 * 1024;
const MAX_PACKAGE: u64 = 2 * 1024 * 1024 * 1024;
const PROGRESS: &str = "aiclaw://update-progress";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Package {
    name: String,
    url: String,
    fallback: Option<String>,
    size: u64,
    sha256: String,
}

#[derive(Default)]
struct History {
    notes: Vec<Value>,
    saved: u64,
    retry: u64,
    initialized: bool,
}

pub(crate) struct Updates {
    cache_path: PathBuf,
    installation: Mutex<()>,
    history: Mutex<History>,
}

impl Updates {
    pub(crate) fn new(cache_path: PathBuf) -> Self {
        Self {
            cache_path,
            installation: Mutex::default(),
            history: Mutex::default(),
        }
    }
}

fn client() -> Result<Client, String> {
    Client::builder()
        .user_agent("AIClaw Desktop")
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .redirect(redirect::Policy::custom(|attempt| {
            let url = attempt.url();
            if attempt.previous().len() <= 5
                && url.scheme() == "https"
                && url.username().is_empty()
                && url.password().is_none()
                && url.port().is_none()
                && matches!(
                    url.host_str(),
                    Some(
                        "github.com"
                            | "release-assets.githubusercontent.com"
                            | "objects.githubusercontent.com"
                            | "zhouyimo.cn"
                            | "goaiclaw.oss-cn-shanghai.aliyuncs.com"
                    )
                )
            {
                attempt.follow()
            } else {
                attempt.error("invalid update redirect")
            }
        }))
        .build()
        .map_err(|e| e.to_string())
}

async fn metadata(client: &Client, url: &str) -> Result<Response, String> {
    client
        .get(url)
        .header("accept", "application/json")
        .header("cache-control", "no-cache")
        .timeout(Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| e.to_string())
}

async fn json_body(mut response: Response) -> Result<Value, String> {
    if response.status() != StatusCode::OK {
        return Err(format!("HTTP {}", response.status().as_u16()));
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        if bytes.len() + chunk.len() > MAX_JSON {
            return Err("发布信息超过大小限制".into());
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|e| e.to_string())
}

fn version(text: &str) -> Option<[u64; 3]> {
    let mut parts = text.split('.');
    let mut result = [0; 3];
    for value in &mut result {
        let part = parts.next()?;
        if part.is_empty()
            || (part.len() > 1 && part.starts_with('0'))
            || !part.bytes().all(|byte| byte.is_ascii_digit())
        {
            return None;
        }
        *value = part.parse().ok()?;
    }
    parts.next().is_none().then_some(result)
}

fn tag(release: &Value) -> Option<&str> {
    let tag = release["tag_name"].as_str()?;
    version(tag.strip_prefix('v')?)?;
    Some(tag)
}

fn package_names(tag: &str, os: &str, arch: &str, appimage: bool) -> Vec<String> {
    let suffix = match (os, arch) {
        ("macos", "aarch64") => "mac-arm64.dmg",
        ("macos", "x86_64") => "mac-x64.dmg",
        ("windows", "x86_64") => "win-x64-setup.exe",
        ("linux", "x86_64") => {
            let names = if appimage {
                ["linux-x64.AppImage", "linux-x64.deb"]
            } else {
                ["linux-x64.deb", "linux-x64.AppImage"]
            };
            return names
                .map(|name| format!("AIClaw-{tag}-tauri-{name}"))
                .to_vec();
        }
        _ => return Vec::new(),
    };
    vec![format!("AIClaw-{tag}-tauri-{suffix}")]
}

fn candidate(release: &Value, mirror: bool) -> Option<(String, Package)> {
    if !mirror && (release["draft"] != false || release["prerelease"] != false) {
        return None;
    }
    let tag = tag(release)?;
    let names = package_names(
        tag,
        std::env::consts::OS,
        std::env::consts::ARCH,
        std::env::var_os("APPIMAGE").is_some(),
    );
    select_package(release, tag, &names, mirror).map(|package| (tag[1..].to_owned(), package))
}

fn select_package(release: &Value, tag: &str, names: &[String], mirror: bool) -> Option<Package> {
    let assets = release["assets"].as_array()?;
    names.iter().find_map(|name| {
        let asset = assets.iter().find(|asset| asset["name"] == name.as_str())?;
        let sha256 = asset["digest"].as_str()?.strip_prefix("sha256:")?;
        if sha256.len() != 64 || !sha256.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        let size = asset["size"]
            .as_u64()
            .filter(|&n| n > 0 && n <= MAX_PACKAGE)?;
        let github = format!("{GITHUB}/download/{tag}/{name}");
        let (url, fallback) = if mirror {
            let site = format!("{SITE}/{tag}/{name}");
            let oss = format!("{OSS}/{tag}/{name}");
            if asset["browser_download_url"] != site {
                return None;
            }
            match asset.get("oss_download_url") {
                None => (site, Some(github)),
                Some(value) if value == oss.as_str() => (oss, Some(github)),
                _ => return None,
            }
        } else {
            if asset["browser_download_url"] != github {
                return None;
            }
            (github, None)
        };
        Some(Package {
            name: name.clone(),
            url,
            fallback,
            size,
            sha256: sha256.to_ascii_lowercase(),
        })
    })
}

async fn latest(client: &Client) -> Result<Option<(String, Package)>, String> {
    let site = format!("{SITE}/latest.json");
    let github = format!("{API}/latest");
    let load = async |url: &str| json_body(metadata(client, url).await?).await;
    let (mirror, github) = tokio::join!(load(&site), load(&github));
    let valid = |release: &Value| tag(release).is_some() && release["assets"].is_array();
    if !mirror.as_ref().is_ok_and(valid) && !github.as_ref().is_ok_and(valid) {
        return Err("无法从官网或 GitHub 获取稳定版本".into());
    }
    let mirror = mirror.ok().and_then(|release| candidate(&release, true));
    let github = github.ok().and_then(|release| candidate(&release, false));
    Ok(match (mirror, github) {
        (Some(site), Some(github)) if version(&github.0) > version(&site.0) => Some(github),
        (Some(site), _) => Some(site),
        (_, github) => github,
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn notes(data: Value) -> Result<Vec<Value>, String> {
    let data = data.as_array().ok_or("更新日志格式错误")?;
    Ok(data.iter().filter_map(|release| {
        if release["draft"] != false || release["prerelease"] != false {
            return None;
        }
        let tag = tag(release)?;
        let published = release["published_at"].as_str()?;
        let body: String = release["body"].as_str().unwrap_or_default().chars().take(100_000).collect();
        Some(json!({"tag":tag,"publishedAt":published,"body":body,"url":format!("{GITHUB}/tag/{tag}")}))
    }).take(10).collect())
}

async fn read_history(path: &Path, now: u64) -> Option<(Vec<Value>, u64)> {
    let file = tokio::fs::File::open(path).await.ok()?;
    let mut bytes = Vec::new();
    file.take(MAX_JSON as u64 + 1)
        .read_to_end(&mut bytes)
        .await
        .ok()?;
    if bytes.len() > MAX_JSON {
        return None;
    }
    let mut data: Value = serde_json::from_slice(&bytes).ok()?;
    let saved = data["savedAt"]
        .as_u64()
        .filter(|&saved| saved <= now)
        .unwrap_or(0);
    Some((notes(data["releases"].take()).ok()?, saved))
}

async fn save_history(path: PathBuf, cache: &History) {
    let releases: Vec<_> = cache
        .notes
        .iter()
        .map(|note| {
            json!({
                "tag_name":note["tag"],"published_at":note["publishedAt"],"body":note["body"],
                "draft":false,"prerelease":false,
            })
        })
        .collect();
    let json = json!({"savedAt":cache.saved,"releases":releases});
    let _ = tokio::task::spawn_blocking(move || -> Option<()> {
        let parent = path.parent()?;
        std::fs::create_dir_all(parent).ok()?;
        let mut file = tempfile::NamedTempFile::new_in(parent).ok()?;
        serde_json::to_writer(&mut file, &json).ok()?;
        file.flush().ok()?;
        file.persist(path).ok()?;
        Some(())
    })
    .await;
}

async fn history(client: &Client, cache: &mut History, path: &Path) -> Value {
    let now = now_ms();
    if !cache.initialized {
        cache.initialized = true;
        if let Some((notes, saved)) = read_history(path, now).await {
            cache.notes = notes;
            cache.saved = saved;
        }
    }
    if now < cache.retry {
        return json!({"notes":cache.notes,"status":"limited","retryAt":cache.retry});
    }
    if now.saturating_sub(cache.saved) < 15 * 60_000 {
        return json!({"notes":cache.notes,"status":"ok"});
    }
    if let Ok(response) = metadata(client, &format!("{API}?per_page=10")).await {
        let headers = response.headers();
        let remaining = headers
            .get("x-ratelimit-remaining")
            .and_then(|v| v.to_str().ok());
        let seconds = |key| {
            headers
                .get(key)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.parse::<u64>().ok())
        };
        let retry = seconds("retry-after");
        if response.status() == StatusCode::TOO_MANY_REQUESTS
            || (response.status() == StatusCode::FORBIDDEN
                && (remaining == Some("0") || retry.is_some()))
        {
            let reset = seconds("x-ratelimit-reset")
                .unwrap_or(0)
                .saturating_mul(1000);
            cache.retry = retry
                .map(|s| now.saturating_add(s.saturating_mul(1000)))
                .unwrap_or_else(|| if reset > now { reset } else { now + 60_000 })
                .max(now + 1000);
            return json!({"notes":cache.notes,"status":"limited","retryAt":cache.retry});
        }
        if let Ok(releases) = json_body(response).await.and_then(notes) {
            cache.notes = releases;
            cache.saved = now;
            save_history(path.to_owned(), cache).await;
            return json!({"notes":cache.notes,"status":"ok"});
        }
    }
    json!({"notes":cache.notes,"status":"unavailable"})
}

async fn cached_package(path: &Path, package: &Package) -> bool {
    async {
        let metadata = tokio::fs::symlink_metadata(path).await.ok()?;
        if !metadata.is_file() || metadata.len() != package.size {
            return None;
        }
        let mut file = tokio::fs::File::open(path).await.ok()?;
        let mut sha = Sha256::new();
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let read = file.read(&mut buffer).await.ok()?;
            if read == 0 {
                break;
            }
            sha.update(&buffer[..read]);
        }
        Some(hex::encode(sha.finalize()) == package.sha256)
    }
    .await
    .unwrap_or(false)
}

async fn download_from(
    client: &Client,
    url: &str,
    package: &Package,
    destination: &Path,
    progress: &impl Fn(u64, &str),
) -> Result<(), String> {
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(15 * 60))
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if response.status() != StatusCode::OK
        || response
            .content_length()
            .is_some_and(|length| length != package.size)
    {
        return Err("安装包响应与发布信息不一致".into());
    }
    let parent = destination.parent().ok_or("无效的更新缓存目录")?;
    let temp = tempfile::NamedTempFile::new_in(parent).map_err(|e| e.to_string())?;
    let mut file = tokio::fs::File::from_std(temp.reopen().map_err(|e| e.to_string())?);
    let mut received = 0;
    let mut sha = Sha256::new();
    let mut last_report = std::time::Instant::now();
    progress(0, "downloading");
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? {
        received += chunk.len() as u64;
        if received > package.size {
            return Err("安装包大于发布信息中记录的大小".into());
        }
        sha.update(&chunk);
        file.write_all(&chunk).await.map_err(|e| e.to_string())?;
        if last_report.elapsed() >= Duration::from_millis(100) {
            progress(received, "downloading");
            last_report = std::time::Instant::now();
        }
    }
    progress(received, "verifying");
    if received != package.size || hex::encode(sha.finalize()) != package.sha256 {
        return Err("安装包 SHA-256 校验失败".into());
    }
    file.sync_all().await.map_err(|e| e.to_string())?;
    drop(file);
    temp.persist(destination).map_err(|e| e.to_string())?;
    Ok(())
}

async fn download(
    client: &Client,
    package: &Package,
    directory: PathBuf,
    window: &WebviewWindow,
) -> Result<PathBuf, String> {
    tokio::fs::create_dir_all(&directory)
        .await
        .map_err(|e| e.to_string())?;
    let path = directory.join(&package.name);
    let progress = |received, phase: &str| {
        let _ = window.emit_to(
            window.label(),
            PROGRESS,
            json!({"received":received,"total":package.size,"phase":phase}),
        );
    };
    if !cached_package(&path, package).await {
        let result = download_from(client, &package.url, package, &path, &progress).await;
        match (result, &package.fallback) {
            (Err(_), Some(url)) => download_from(client, url, package, &path, &progress).await?,
            (result, _) => result?,
        }
    }
    progress(package.size, "installing");
    Ok(path)
}

#[cfg(target_os = "macos")]
fn replace_macos_application(path: &Path, version: &str, log_dir: &Path) -> Result<bool, String> {
    use std::{
        fs::OpenOptions,
        os::unix::{fs::OpenOptionsExt, process::CommandExt},
        process::{Command, Stdio},
    };

    const SCRIPT: &str = include_str!("updater-macos.sh");
    let executable = std::env::current_exe().map_err(|error| error.to_string())?;
    let Some(bundle) = executable.ancestors().nth(3).filter(|bundle| {
        bundle
            .extension()
            .is_some_and(|extension| extension == "app")
            && executable.ends_with("Contents/MacOS/AIClaw")
    }) else {
        return Ok(false);
    };
    let Some(parent) = bundle.parent() else {
        return Ok(false);
    };
    let stage = match tempfile::Builder::new()
        .prefix(".aiclaw-update-")
        .tempdir_in(parent)
    {
        Ok(stage) => stage,
        Err(_) => return Ok(false),
    };
    let arch = if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "x86_64"
    };
    let output = Command::new("/bin/bash")
        .args(["-c", SCRIPT, "aiclaw-macos-updater", "prepare"])
        .arg(bundle)
        .arg(stage.path())
        .arg(path)
        .args([version, arch])
        .output()
        .map_err(|error| error.to_string())?;
    if output.status.code() == Some(78) {
        return Ok(false);
    }
    if !output.status.success() {
        return Err(format!(
            "无法验证 macOS 更新包：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let log = OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(log_dir.join("update-install.log"))
        .map_err(|error| error.to_string())?;
    Command::new("/bin/bash")
        .args(["-c", SCRIPT, "aiclaw-macos-updater", "replace"])
        .arg(bundle)
        .arg(stage.path())
        .arg(std::process::id().to_string())
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|error| error.to_string())?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|error| error.to_string())?;
    // The replacement process still needs this directory and will clean it up.
    let _ = stage.keep();
    Ok(true)
}

#[tauri::command]
pub(crate) async fn desktop_update(
    window: WebviewWindow,
    updates: State<'_, Updates>,
    action: String,
) -> Result<Value, String> {
    super::verify_window(&window)?;
    let current = window.package_info().version.to_string();
    if action == "version" {
        return Ok(json!(current));
    }
    if action == "prepare" {
        return Ok(json!({"ready":false,"version":"","detail":""}));
    }
    let client = client()?;
    match action.as_str() {
        "releases" => {
            let mut cache = updates.history.lock().await;
            Ok(history(&client, &mut cache, &updates.cache_path).await)
        }
        "check" => {
            let (release, error) = match latest(&client).await {
                Ok(release) => (release, String::new()),
                Err(error) => (None, error),
            };
            let latest = release
                .as_ref()
                .map(|(version, _)| version.as_str())
                .unwrap_or(&current);
            let has_update = release.is_some() && version(latest) > version(&current);
            Ok(json!({
                "current":current,"latest":latest,"hasUpdate":has_update,"error":error,
                "canInstall":has_update,"autoPrepare":false,"installLabel":"下载并打开安装包",
            }))
        }
        "install" => {
            let _installation = updates
                .installation
                .try_lock()
                .map_err(|_| "正在下载更新")?;
            let (latest, package) = latest(&client)
                .await?
                .filter(|(latest, _)| version(latest) > version(&current))
                .ok_or("没有适用于当前平台的新安装包")?;
            let directory = window
                .path()
                .app_cache_dir()
                .map_err(|e| e.to_string())?
                .join("updates")
                .join(&latest);
            let path = download(&client, &package, directory, &window).await?;
            #[cfg(target_os = "linux")]
            {
                use std::os::unix::fs::PermissionsExt;
                if package.name.ends_with(".AppImage") {
                    tokio::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700))
                        .await
                        .map_err(|e| e.to_string())?;
                }
                tauri_plugin_opener::reveal_item_in_dir(&path).map_err(|e| e.to_string())?;
            }
            #[cfg(target_os = "macos")]
            let replace = {
                let image = path.clone();
                let log_dir = window
                    .path()
                    .app_cache_dir()
                    .map_err(|error| error.to_string())?;
                tauri::async_runtime::spawn_blocking(move || {
                    replace_macos_application(&image, &latest, &log_dir)
                })
                .await
                .map_err(|error| error.to_string())??
            };
            #[cfg(target_os = "macos")]
            if !replace {
                tauri_plugin_opener::open_path(&path, None::<&str>).map_err(|e| e.to_string())?;
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            tauri_plugin_opener::open_path(&path, None::<&str>).map_err(|e| e.to_string())?;
            #[cfg(not(target_os = "macos"))]
            let replace = cfg!(target_os = "windows");
            if replace {
                let app = window.app_handle().clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    app.exit(0);
                });
            }
            Ok(json!({"started":true,"exitPending":replace,"detail":""}))
        }
        _ => Err("未知更新操作".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Read, net::TcpListener, thread};

    #[test]
    fn selects_native_installers_and_rejects_rewritten_origin_and_legacy_packages() {
        let tag = "v3.16.2";
        let names = package_names(tag, "windows", "x86_64", false);
        assert_eq!(names, ["AIClaw-v3.16.2-tauri-win-x64-setup.exe"]);
        let name = &names[0];
        let asset_path = format!("{tag}/{name}");
        let mut release = json!({"tag_name":tag,"assets":[{
            "name": name, "browser_download_url": format!("{SITE}/{asset_path}"),
            "oss_download_url": format!("{OSS}/{asset_path}"),
            "size": 12, "digest":format!("sha256:{}", "a".repeat(64)),
        }]});
        let package = select_package(&release, tag, &names, true).unwrap();
        assert_eq!(package.url, format!("{OSS}/{asset_path}"));
        assert_eq!(
            package.fallback,
            Some(format!("{GITHUB}/download/{asset_path}"))
        );
        release["assets"][0]["oss_download_url"] = json!("https://example.com/installer.exe");
        assert!(select_package(&release, tag, &names, true).is_none());
        release["assets"][0]["name"] = json!("AIClaw-v3.16.2-win-x64-setup.exe");
        assert!(select_package(&release, tag, &names, false).is_none());
        assert!(version("3.16.2") > version("3.9.20"));
        assert_eq!(version("3.16.2-preview"), None);
        assert!(package_names(tag, "linux", "x86_64", true)[0].ends_with(".AppImage"));
        assert!(package_names(tag, "linux", "x86_64", false)[0].ends_with(".deb"));
    }

    #[tokio::test]
    async fn a_download_becomes_visible_only_after_size_and_digest_verification() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("installer");
        let bytes = b"fixture";
        let package = Package {
            name: "installer".into(),
            url: String::new(),
            fallback: None,
            size: bytes.len() as u64,
            sha256: hex::encode(Sha256::digest(bytes)),
        };
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/installer", listener.local_addr().unwrap());
        let server = thread::spawn(move || {
            for body in [b"corrupt", bytes] {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).unwrap();
                    request.extend(byte);
                }
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .unwrap();
                stream.write_all(body).unwrap();
            }
        });
        let client = Client::builder().no_proxy().build().unwrap();
        assert!(
            download_from(&client, &url, &package, &path, &|_, _| {})
                .await
                .is_err()
        );
        assert!(!path.exists());
        download_from(&client, &url, &package, &path, &|_, _| {})
            .await
            .unwrap();
        assert!(cached_package(&path, &package).await);
        assert_eq!(std::fs::read(&path).unwrap(), bytes);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn reads_legacy_release_history_and_ignores_draft_and_preview_notes() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("release-notes.json");
        let timestamp = 6000;
        let release = json!({
            "tag_name":"v3.16.2","published_at":"2026-12-10T12:00:00Z",
            "draft":false,"prerelease":false,"body":"Verified package",
        });
        let mut prerelease = release.clone();
        prerelease["prerelease"] = json!(true);
        let mut draft = release.clone();
        draft["draft"] = json!(true);
        std::fs::write(
            &path,
            json!({"releases":[draft, prerelease, release],"savedAt":timestamp}).to_string(),
        )
        .unwrap();
        let (notes, saved) = read_history(&path, 7000).await.unwrap();
        assert_eq!(saved, timestamp);
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0]["tag"], "v3.16.2");
        assert_eq!(notes[0]["body"], "Verified package");
    }
}
