use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

use aiclaw_app_server::browser::web_address;
use serde_json::json;
use tauri::webview::DownloadEvent;
use tempfile::{TempDir, TempPath};
use tokio::sync::oneshot;
use url::Url;

use super::{DOM_SCRIPT, Page};

const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Downloads {
    transfer: Mutex<Option<Transfer>>,
}

struct Transfer {
    url: Url,
    path: PathBuf,
    name: Option<String>,
    complete: Option<oneshot::Sender<Result<String, String>>>,
}

struct Lease {
    slot: Arc<Downloads>,
    directory: Option<TempDir>,
    path: PathBuf,
}

impl Downloads {
    pub(super) fn event(&self, event: DownloadEvent<'_>) -> bool {
        let mut slot = self.transfer.lock().unwrap();
        let Some(transfer) = slot.as_mut() else {
            return false;
        };
        match event {
            DownloadEvent::Requested {
                mut url,
                destination,
            } => {
                url.set_fragment(None);
                if url != transfer.url
                    || !web_address(&url)
                    || transfer.name.is_some()
                    || transfer.complete.is_none()
                {
                    return false;
                }
                transfer.name = Some(file_name(destination));
                *destination = transfer.path.clone();
                true
            }
            DownloadEvent::Finished {
                mut url,
                path,
                success,
            } => {
                url.set_fragment(None);
                if url != transfer.url || transfer.name.is_none() {
                    return false;
                }
                if let Some(sender) = transfer.complete.take() {
                    let result = if success && receipt_path_matches(path.as_deref(), &transfer.path)
                    {
                        Ok(transfer.name.take().unwrap())
                    } else {
                        Err("浏览器未确认下载成功，请核对后再试".into())
                    };
                    let _ = sender.send(result);
                }
                false
            }
            _ => false,
        }
    }
}

impl Lease {
    fn begin(
        slot: Arc<Downloads>,
        url: Url,
        root: &Path,
    ) -> Result<(Self, oneshot::Receiver<Result<String, String>>), String> {
        fs::create_dir_all(root).map_err(|_| "无法创建系统下载目录")?;
        let directory = tempfile::Builder::new()
            .prefix(".aiclaw-download-")
            .tempdir_in(root)
            .map_err(|_| "无法准备临时下载目录")?;
        let path = directory.path().join("payload");
        let (complete, receipt) = oneshot::channel();
        {
            let mut transfer = slot.transfer.lock().unwrap();
            if transfer.is_some() {
                return Err("当前网页已有下载正在进行".into());
            }
            *transfer = Some(Transfer {
                url,
                path: path.clone(),
                name: None,
                complete: Some(complete),
            });
        }
        Ok((
            Self {
                slot,
                directory: Some(directory),
                path,
            },
            receipt,
        ))
    }

    fn publish(&self, name: &str, root: &Path) -> Result<PathBuf, String> {
        // A completed event must correspond to a file at this transfer's private staging path.
        let file = fs::symlink_metadata(&self.path).map_err(|_| "未找到已下载的文件")?;
        if !file.file_type().is_file() {
            return Err("浏览器没有生成可保存的文件".into());
        }
        let mut staged = TempPath::try_from_path(&self.path).map_err(|_| "无法保存下载文件")?;
        let (base, extension) = name.rsplit_once('.').unwrap_or((name, ""));
        for counter in 0..1000 {
            let candidate = if counter == 0 {
                name.to_owned()
            } else if extension.is_empty() {
                format!("{base} ({counter})")
            } else {
                format!("{base} ({counter}).{extension}")
            };
            let path = root.join(candidate);
            match staged.persist_noclobber(&path) {
                Ok(()) => return Ok(path),
                Err(error) if error.error.kind() == std::io::ErrorKind::AlreadyExists => {
                    staged = error.path
                }
                Err(_) => return Err("无法保存下载文件到系统下载目录".into()),
            }
        }
        Err("同名下载文件过多，请整理后再试".into())
    }

    fn in_flight(&self) -> bool {
        self.slot
            .transfer
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|transfer| {
                transfer.path == self.path && transfer.name.is_some() && transfer.complete.is_some()
            })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let mut slot = self.slot.transfer.lock().unwrap();
        if slot
            .as_ref()
            .is_some_and(|transfer| transfer.path == self.path)
        {
            slot.take();
        }
        drop(slot);
        if let Some(directory) = self.directory.take() {
            let path = directory.path().to_owned();
            if directory.close().is_err() && path.is_dir() {
                // WebView2 may briefly retain its output handle after the browser closes.
                tauri::async_runtime::spawn(async move {
                    for _ in 0..20 {
                        tokio::time::sleep(Duration::from_millis(250)).await;
                        match tokio::fs::remove_dir_all(&path).await {
                            Ok(()) => break,
                            Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                            _ => {}
                        }
                    }
                });
            }
        }
    }
}

fn receipt_path_matches(reported: Option<&Path>, staged: &Path) -> bool {
    // WKWebView provides a status without a path; use the destination assigned at start.
    reported.is_none_or(|reported| {
        reported == staged
            || fs::canonicalize(reported)
                .ok()
                .zip(fs::canonicalize(staged).ok())
                .is_some_and(|(reported, staged)| reported == staged)
    })
}

fn file_name(destination: &Path) -> String {
    let proposed = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let sanitized: String = proposed
        .chars()
        .map(|ch| {
            if ch.is_control() || "<>:\"/\\|?*".contains(ch) {
                '_'
            } else {
                ch
            }
        })
        .collect();
    let name = sanitized[..sanitized.floor_char_boundary(180)].trim_matches(['.', ' ']);
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|prefix| {
        base.strip_prefix(prefix).is_some_and(|digit| {
            matches!(
                digit,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            )
        })
    });
    if name.is_empty() {
        "download".into()
    } else if reserved {
        format!("_{name}")
    } else {
        name.into()
    }
}

pub(super) async fn download(page: &Page, index: u64, root: &Path) -> Result<String, String> {
    let resolve = json!({"kind":"download_link","index":index});
    let link = page.evaluate(&format!("({DOM_SCRIPT})({resolve})")).await?;
    if let Some(error) = link["error"].as_str() {
        return Err(error.into());
    }
    let url = link["url"]
        .as_str()
        .and_then(|value| Url::parse(value).ok())
        .filter(web_address)
        .ok_or("下载链接无效")?;
    let (lease, receipt) = Lease::begin(page.downloads.clone(), url.clone(), root)?;
    let frame = lease
        .directory
        .as_ref()
        .and_then(|dir| dir.path().file_name())
        .and_then(|name| name.to_str())
        .ok_or("无法准备下载窗口")?;
    let request = json!({"kind":"download_start","index":index,"url":url,"frame":frame});
    let frame = json!(frame);
    let result = async {
        page.apply(request).await?;
        let name = tokio::time::timeout(TIMEOUT, receipt)
            .await
            .map_err(|_| "等待浏览器下载完成超时，请先核对下载状态")?
            .map_err(|_| "浏览器窗口已关闭")??;
        let file = lease.publish(&name, root)?;
        let name = file
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or(&name);
        Ok(format!(
            "浏览器已确认下载完成\n{}",
            json!({"filename":name,"path":file})
        ))
    }
    .await;
    if result.is_err() && lease.in_flight() {
        let _ = page.window.destroy();
    }
    drop(lease);
    let _ = page.window.eval(format!("Array.from(document.querySelectorAll('iframe')).find(frame => frame.name === {frame})?.remove();"));
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn admits_only_the_reserved_download_and_publishes_without_overwriting() {
        let root = tempfile::tempdir().unwrap();
        let url = Url::parse("https://example.com/report").unwrap();
        let unrelated = Url::parse("https://example.com/other").unwrap();
        let slot = Arc::new(Downloads::default());
        let (lease, mut receipt) = Lease::begin(slot.clone(), url.clone(), root.path()).unwrap();
        let mut path = root.path().join("report.txt");
        fs::write(&path, "existing").unwrap();
        assert!(!slot.event(DownloadEvent::Requested {
            url: unrelated,
            destination: &mut path,
        }));
        assert!(slot.event(DownloadEvent::Requested {
            url: url.clone(),
            destination: &mut path,
        }));
        assert_eq!(path, lease.path);
        fs::write(&path, "finished bytes").unwrap();
        assert!(lease.in_flight());
        slot.event(DownloadEvent::Finished {
            url: url.clone(),
            path: None,
            success: true,
        });
        let name = receipt.try_recv().unwrap().unwrap();
        assert!(!slot.event(DownloadEvent::Requested {
            url,
            destination: &mut path,
        }));
        let saved = lease.publish(&name, root.path()).unwrap();
        assert_eq!(saved.file_name().unwrap(), "report (1).txt");
        assert_eq!(
            fs::read_to_string(root.path().join("report.txt")).unwrap(),
            "existing"
        );
        assert_eq!(fs::read_to_string(saved).unwrap(), "finished bytes");
    }

    #[test]
    fn dropping_a_transfer_cleans_partial_bytes_and_disarms_late_downloads() {
        let root = tempfile::tempdir().unwrap();
        let slot = Arc::new(Downloads::default());
        let url = Url::parse("https://example.com/slow").unwrap();
        let (lease, _receipt) = Lease::begin(slot.clone(), url.clone(), root.path()).unwrap();
        let mut path = PathBuf::from("reserved.txt");
        assert!(slot.event(DownloadEvent::Requested {
            url: url.clone(),
            destination: &mut path
        }));
        fs::write(&path, "partial").unwrap();
        drop(lease);
        assert!(!slot.event(DownloadEvent::Finished {
            url,
            path: None,
            success: true
        }));
        assert_eq!(fs::read_dir(root.path()).unwrap().count(), 0);
    }
}
