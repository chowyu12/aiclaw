use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};

use aiclaw_app_server::browser::{Action, web_address};
use serde_json::{Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use super::{Bridge, Peer, random_hex};
use crate::browser::{DOM_SCRIPT, MAX_CONTROLS, format_snapshot};

#[derive(Default)]
pub(in crate::browser) struct Sessions {
    active: Mutex<HashMap<String, Arc<Session>>>,
}

struct Session {
    peer: Peer,
    owner: String,
    selected: AsyncMutex<Option<u64>>,
    listed: Mutex<HashMap<u64, String>>,
    stopped: CancellationToken,
}

impl Sessions {
    pub(in crate::browser) async fn action(
        &self,
        bridge: &Bridge,
        session: &str,
        action: Action,
        next_control: &AtomicU64,
    ) -> Result<String, String> {
        let connection = bridge.peer()?;
        let scope = {
            let mut active = self.active.lock().unwrap();
            active.retain(|_, scope| !scope.peer.cancel.is_cancelled());
            if let Some(scope) = active
                .get(session)
                .filter(|scope| scope.peer.id == connection.id)
            {
                scope.clone()
            } else {
                if !matches!(action, Action::Navigate(_) | Action::Tabs) {
                    return Err("请先打开网页，或重新列出标签页后选择".into());
                }
                if active.len() >= 64 {
                    return Err("浏览器会话数量已达上限，请关闭不用的会话".into());
                }
                let owner = random_hex::<16>().ok_or("无法生成浏览器会话标识")?;
                let scope = Arc::new(Session {
                    peer: connection,
                    owner: format!("aiclaw-tauri:{owner}"),
                    selected: AsyncMutex::new(None),
                    listed: Mutex::default(),
                    stopped: CancellationToken::new(),
                });
                active.insert(session.to_owned(), scope.clone());
                scope
            }
        };
        if matches!(action, Action::Tabs) {
            let tabs = scope.peer.visible_tabs().await?;
            *scope.listed.lock().unwrap() = tabs
                .iter()
                .filter_map(|tab| Some((tab["tabId"].as_u64()?, tab["url"].as_str()?.to_owned())))
                .collect();
            return Ok(json!({"tabs":tabs}).to_string());
        }
        if let Action::Navigate(url) = action {
            // Creation may finish after the caller stops waiting. Keep the session lock
            // through the extension reply so cleanup runs after the tab is registered.
            let start = next_control.fetch_add(MAX_CONTROLS, Ordering::Relaxed);
            return tokio::spawn(async move { scope.navigate(url, start).await })
                .await
                .map_err(|_| "浏览器导航任务已停止".to_owned())?;
        }
        let mut selected = scope.selected.lock().await;
        if scope.stopped.is_cancelled() {
            return Err("浏览器会话已停止".into());
        }
        if let Action::UseTab(id) = action {
            let expected = scope
                .listed
                .lock()
                .unwrap()
                .get(&id)
                .cloned()
                .ok_or("请使用最新标签页列表中的编号")?;
            let url = scope.tab_url(id).await?;
            if url.as_str() != expected {
                return Err("标签页地址已变化，请重新列出标签页".into());
            }
            let start = next_control.fetch_add(MAX_CONTROLS, Ordering::Relaxed);
            let snapshot = scope.read_at(id, Some(start), url).await?;
            *selected = Some(id);
            return Ok(snapshot);
        }
        let id = selected.ok_or("请先打开网页或选择一个标签页")?;
        match action {
            Action::Snapshot => {
                scope
                    .read(
                        id,
                        Some(next_control.fetch_add(MAX_CONTROLS, Ordering::Relaxed)),
                    )
                    .await
            }
            Action::Extract => scope.read(id, None).await,
            Action::Back => {
                let start = next_control.fetch_add(MAX_CONTROLS, Ordering::Relaxed);
                scope.back(id, start).await
            }
            _ => Err("当前扩展模式还不支持此网页操作".into()),
        }
    }

    pub(in crate::browser) fn close(&self, session: &str) {
        let Some(scope) = self.active.lock().unwrap().remove(session) else {
            return;
        };
        scope.stopped.cancel();
        tauri::async_runtime::spawn(async move {
            let _selected = scope.selected.lock().await;
            let _ = scope
                .peer
                .request("tabs.cleanup", json!({"owner":scope.owner}))
                .await;
        });
    }
}

impl Session {
    async fn navigate(&self, url: url::Url, start: u64) -> Result<String, String> {
        if !web_address(&url) {
            return Err("这个地址无法在 AIClaw 浏览器中打开".into());
        }
        let mut selected = self.selected.lock().await;
        if self.stopped.is_cancelled() {
            return Err("浏览器会话已停止".into());
        }
        let tab = if let Some(id) = *selected {
            self.tab_url(id).await?;
            if self.stopped.is_cancelled() {
                return Err("浏览器会话已停止".into());
            }
            self.peer
                .request("tabs.navigate", json!({"tabId":id,"url":url}))
                .await?
        } else {
            self.peer
                .request("tabs.create", json!({"url":url,"owner":self.owner}))
                .await?
        };
        let id = tab["tabId"]
            .as_u64()
            .filter(|id| *id > 0 && *id <= i32::MAX as u64)
            .ok_or("浏览器未返回有效标签页编号")?;
        if selected.is_some_and(|selected| selected != id) {
            return Err("浏览器返回了不同的标签页".into());
        }
        *selected = Some(id);
        self.read_at(id, Some(start), tab_url(&tab)?).await
    }

    async fn back(&self, id: u64, start: u64) -> Result<String, String> {
        self.tab_url(id).await?;
        let history = self.cdp(id, "Page.getNavigationHistory", json!({})).await?;
        let index = history["currentIndex"]
            .as_u64()
            .and_then(|index| index.checked_sub(1))
            .ok_or("当前标签页没有上一页")?;
        let entry = &history["entries"][index as usize];
        let entry_id = entry["id"].as_i64().ok_or("当前标签页没有上一页")?;
        let expected = tab_url(entry)?;
        self.cdp(
            id,
            "Page.navigateToHistoryEntry",
            json!({"entryId":entry_id}),
        )
        .await?;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(22);
        loop {
            let tab = self.peer.request("tabs.get", json!({"tabId":id})).await?;
            if tab["status"] == "complete" {
                let current = self.cdp(id, "Page.getNavigationHistory", json!({})).await?;
                if current["currentIndex"].as_u64() == Some(index)
                    && current["entries"][index as usize]["id"].as_i64() == Some(entry_id)
                {
                    let url = tab_url(&tab)?;
                    if url == expected {
                        return self.read_at(id, Some(start), url).await;
                    }
                }
            }
            if self.stopped.is_cancelled() {
                return Err("浏览器会话已停止".into());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err("浏览器尚未返回上一页，请重新读取当前网页".into());
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    }

    async fn tab_url(&self, id: u64) -> Result<url::Url, String> {
        let tab = self.peer.request("tabs.get", json!({"tabId":id})).await?;
        tab_url(&tab)
    }

    async fn read(&self, id: u64, first: Option<u64>) -> Result<String, String> {
        let url = self.tab_url(id).await?;
        self.read_at(id, first, url).await
    }

    async fn read_at(&self, id: u64, first: Option<u64>, url: url::Url) -> Result<String, String> {
        let tree = self.cdp(id, "Page.getFrameTree", json!({})).await?;
        let frame = &tree["frameTree"]["frame"];
        let frame_id = frame["id"].as_str().ok_or("浏览器未返回主页面")?;
        let world = self
            .cdp(
                id,
                "Page.createIsolatedWorld",
                json!({"frameId":frame_id,"worldName":"AIClaw Browser"}),
            )
            .await?;
        let context = world["executionContextId"]
            .as_u64()
            .ok_or("无法创建网页读取环境")?;
        let request = match first {
            Some(first) => json!({"kind":"snapshot","first":first,"limit":MAX_CONTROLS}),
            None => json!({"kind":"extract"}),
        };
        let expected = json!(url.as_str());
        let expression = format!("location.href === {expected} ? ({DOM_SCRIPT})({request}) : null");
        let result = self
            .cdp(
                id,
                "Runtime.evaluate",
                json!({
                    "contextId":context,"expression":expression,"returnByValue":true,"silent":true
                }),
            )
            .await?;
        let value = &result["result"]["value"];
        if value["url"].as_str() != Some(url.as_str()) || self.tab_url(id).await? != url {
            return Err("页面已变化，请重新读取当前网页".into());
        }
        if value.to_string().len() > 128 * 1024 {
            return Err("页面返回内容过长".into());
        }
        format_snapshot(value.clone(), &url)
    }

    async fn cdp(&self, tab: u64, method: &'static str, params: Value) -> Result<Value, String> {
        if self.stopped.is_cancelled() {
            return Err("浏览器会话已停止".into());
        }
        self.peer
            .request("cdp", json!({"tabId":tab,"method":method,"params":params}))
            .await
    }
}

fn tab_url(tab: &Value) -> Result<url::Url, String> {
    tab["url"]
        .as_str()
        .filter(|url| url.len() <= 8192)
        .and_then(|url| url::Url::parse(url).ok())
        .filter(web_address)
        .ok_or_else(|| "当前标签页没有可访问的 HTTP(S) 地址".into())
}
