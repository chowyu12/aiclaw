use std::{path::Path, time::Duration};

use serde_json::{Value, json};
use tokio::{fs, time};

use super::{Peer, random_hex};

const TIMEOUT: Duration = Duration::from_secs(60);
const INTERVAL: Duration = Duration::from_millis(200);

pub(super) async fn save(
    peer: &Peer,
    tab: u64,
    page_url: url::Url,
    url: url::Url,
) -> Result<String, String> {
    let mut transfer = Transfer {
        peer: peer.clone(),
        watch_id: random_hex::<16>().ok_or("无法生成浏览器下载标识")?,
        complete: false,
    };
    let result = time::timeout(TIMEOUT, async {
        peer.request(
            "downloads.managedStart",
            json!({"watchId":transfer.watch_id,"tabId":tab,"pageUrl":page_url,"url":url}),
        )
        .await
        .map_err(|error| {
            format!("浏览器未确认开始下载。{error}。请核对下载列表及扩展是否为当前版本")
        })?;
        loop {
            let receipt = peer
                .request(
                    "downloads.managedStatus",
                    json!({"watchId":transfer.watch_id}),
                )
                .await?;
            match receipt["state"].as_str() {
                Some("pending") => time::sleep(INTERVAL).await,
                Some("complete") => return verify_receipt(&receipt).await,
                Some("cancelled") => return Err("浏览器下载已取消".into()),
                _ => return Err("浏览器报告下载失败，请核对下载列表".into()),
            }
        }
    })
    .await
    .map_err(|_| "等待浏览器下载完成超时，请核对下载列表后再试".to_owned())?;
    transfer.complete = result.is_ok();
    result
}

async fn verify_receipt(receipt: &Value) -> Result<String, String> {
    let path = receipt["path"]
        .as_str()
        .map(Path::new)
        .filter(|path| path.is_absolute())
        .ok_or("浏览器未返回有效下载路径")?;
    let name = path.file_name().ok_or("浏览器未返回文件名")?;
    let metadata = fs::symlink_metadata(path)
        .await
        .map_err(|_| "浏览器报告下载完成，但本机无法读取该文件")?;
    if !metadata.is_file()
        || receipt["size"]
            .as_u64()
            .is_some_and(|size| size != metadata.len())
    {
        return Err("浏览器下载文件与完成记录不一致，请核对下载列表".into());
    }
    Ok(format!(
        "浏览器已确认下载完成\n{}",
        json!({"filename":name,"path":path})
    ))
}

struct Transfer {
    peer: Peer,
    watch_id: String,
    complete: bool,
}

impl Drop for Transfer {
    fn drop(&mut self) {
        let op = if self.complete {
            "downloads.managedRelease"
        } else {
            "downloads.managedCancel"
        };
        let peer = self.peer.clone();
        let watch_id = std::mem::take(&mut self.watch_id);
        tauri::async_runtime::spawn(async move {
            let _ = peer.request(op, json!({"watchId":watch_id})).await;
        });
    }
}
