use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use aiclaw_app_server::browser::{Action, Condition, ConditionTarget, Step, web_address};
use base64::{Engine, engine::general_purpose::STANDARD};
use serde_json::{Value, json};
use tokio::{sync::Mutex as AsyncMutex, time};
use tokio_util::sync::CancellationToken;

use super::{Bridge, Peer, download, random_hex};
use crate::browser::{
    DOM_SCRIPT, MAX_CONTROLS, NAVIGATION_START_TIMEOUT, PAGE_TIMEOUT, condition_request,
    element_request, format_snapshot, verification_result,
};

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

struct Document<'a> {
    session: &'a Session,
    tab: u64,
    url: url::Url,
    context: u64,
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
        let start = || next_control.fetch_add(MAX_CONTROLS, Ordering::Relaxed);
        match action {
            Action::Snapshot => scope.read(id, Some(start())).await,
            Action::Extract => scope.read(id, None).await,
            Action::Back => scope.back(id, start()).await,
            Action::Element { index, operation } => {
                scope
                    .perform(id, start(), element_request(index, operation, false))
                    .await
            }
            Action::Key(key) => {
                scope
                    .perform(id, start(), json!({"kind":"key","key":key}))
                    .await
            }
            Action::Scroll(dy) => {
                scope
                    .perform(id, start(), json!({"kind":"scroll_by","dy":dy}))
                    .await
            }
            Action::Download(index) => {
                let document = scope.document(id, scope.tab_url(id).await?).await?;
                let value = document
                    .evaluate(&json!({"kind":"download_link","index":index}))
                    .await?;
                if let Some(error) = value["error"].as_str() {
                    return Err(error.into());
                }
                let url = value["url"]
                    .as_str()
                    .and_then(|url| url::Url::parse(url).ok())
                    .filter(web_address)
                    .ok_or("下载链接无效")?;
                tokio::select! {
                    biased;
                    _ = scope.stopped.cancelled() => Err("浏览器会话已停止".into()),
                    result = download::save(&scope.peer, id, document.url, url) => result,
                }
            }
            Action::Check(condition) => scope.check(id, start(), condition).await,
            Action::Batch { steps, expect } => scope.batch(id, start(), steps, expect).await,
            _ => Err("当前扩展模式还不支持此网页操作".into()),
        }
    }

    pub(in crate::browser) async fn capture(
        &self,
        bridge: &Bridge,
        session: &str,
    ) -> Result<Vec<u8>, String> {
        let peer = bridge.peer()?;
        let scope = self
            .active
            .lock()
            .unwrap()
            .get(session)
            .filter(|scope| scope.peer.id == peer.id)
            .cloned()
            .ok_or("请先打开网页或选择标签页")?;
        let selected = scope.selected.lock().await;
        let id = selected.ok_or("请先打开网页或选择标签页")?;
        scope.screenshot(id).await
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

    async fn perform(&self, id: u64, start: u64, request: Value) -> Result<String, String> {
        let page = self.document(id, self.tab_url(id).await?).await?;
        page.apply(request).await?;
        self.settle_snapshot(id, start)
            .await
            .map_err(|error| format!("操作已执行，结果待核对。{error}"))
    }

    async fn settle_snapshot(&self, id: u64, start: u64) -> Result<String, String> {
        self.wait_after_action(id).await?;
        self.read(id, Some(start)).await
    }

    async fn wait_after_action(&self, id: u64) -> Result<(), String> {
        time::sleep(NAVIGATION_START_TIMEOUT).await;
        time::timeout(PAGE_TIMEOUT, async {
            loop {
                if self.stopped.is_cancelled() {
                    return Err("浏览器会话已停止".into());
                }
                let tab = self.peer.request("tabs.get", json!({"tabId":id})).await?;
                if tab["status"] == "complete" {
                    return Ok(());
                }
                time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .map_err(|_| "网页加载超时，请核对页面后再操作".to_owned())?
    }

    async fn check(&self, id: u64, start: u64, condition: Condition) -> Result<String, String> {
        let request = condition_request(condition.target);
        let deadline = time::Instant::now() + condition.timeout;
        let mut evidence = None;
        loop {
            let probe = async {
                let tab = self.peer.request("tabs.get", json!({"tabId":id})).await?;
                if tab["status"] != "complete" {
                    return Ok(None);
                }
                let url = tab_url(&tab)?;
                let result = async {
                    let document = self.document(id, url.clone()).await?;
                    document.evaluate(&request).await
                }
                .await;
                match result {
                    Ok(value) => observed(&value),
                    Err(error) if self.tab_url(id).await? == url => Err(error),
                    Err(_) => Ok(None),
                }
            };
            match time::timeout_at(deadline, probe).await {
                Ok(Ok(None)) => {}
                Ok(result) => {
                    evidence = result?;
                    break;
                }
                Err(_) => break,
            }
            if !wait_until(deadline).await {
                break;
            }
        }
        verification_result(evidence, self.read(id, Some(start)).await?)
    }

    async fn batch(
        &self,
        id: u64,
        start: u64,
        steps: Vec<Step>,
        expect: Option<Condition>,
    ) -> Result<String, String> {
        let document = self.document(id, self.tab_url(id).await?).await?;
        if let Some(selector) = expect
            .as_ref()
            .and_then(|condition| match &condition.target {
                ConditionTarget::Visible(selector)
                | ConditionTarget::Enabled(selector)
                | ConditionTarget::Text {
                    selector: Some(selector),
                    ..
                } => Some(selector),
                _ => None,
            })
        {
            document
                .apply(json!({"kind":"validate","selector":selector}))
                .await?;
        }
        let total = steps.len();
        for (number, step) in steps.into_iter().enumerate() {
            let request = element_request(step.index, step.operation, number + 1 < total);
            let result = async {
                document.wait_control(step.index).await?;
                document.apply(request).await
            }
            .await;
            if let Err(error) = result {
                let snapshot = self.read(id, Some(start)).await.unwrap_or_default();
                return Err(format!(
                    "批量操作停在第 {} 步，前 {number} 步已执行。{error}。请核对页面再决定后续操作。\n\n{snapshot}",
                    number + 1,
                ));
            }
        }
        let result = async {
            self.wait_after_action(id).await?;
            if let Some(condition) = expect {
                self.check(id, start, condition).await
            } else {
                self.read(id, Some(start)).await
            }
        }
        .await;
        result
            .map(|snapshot| format!("已执行 {total} 步\n{snapshot}"))
            .map_err(|error| format!("已执行 {total} 步，结果待核对。{error}"))
    }

    async fn screenshot(&self, id: u64) -> Result<Vec<u8>, String> {
        let url = self.tab_url(id).await?;
        let frame = self.main_frame(id).await?;
        let loader = frame["loaderId"].as_str().ok_or("浏览器未返回页面标识")?;
        let image = self
            .cdp(
                id,
                "Page.captureScreenshot",
                json!({"format":"png","captureBeyondViewport":false}),
            )
            .await
            .map_err(|_| "浏览器无法截取当前视口，请先将标签页切到前台")?;
        if self.main_frame(id).await?["loaderId"].as_str() != Some(loader)
            || self.tab_url(id).await? != url
        {
            return Err("截图时页面已变化，请重新截图".into());
        }
        let data = image["data"].as_str().ok_or("浏览器未返回截图")?;
        const MAX_BYTES: usize = 16 * 1024 * 1024;
        if data.len() > MAX_BYTES.div_ceil(3) * 4 {
            return Err("浏览器截图超过 16 MiB".into());
        }
        let bytes = STANDARD.decode(data).map_err(|_| "浏览器截图数据无效")?;
        if bytes.len() > MAX_BYTES || !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            return Err("浏览器未返回有效 PNG 截图".into());
        }
        Ok(bytes)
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
        let document = self.document(id, url).await?;
        let request = match first {
            Some(first) => json!({"kind":"snapshot","first":first,"limit":MAX_CONTROLS}),
            None => json!({"kind":"extract"}),
        };
        let value = document.evaluate(&request).await?;
        if value["url"].as_str() != Some(document.url.as_str())
            || self.tab_url(id).await? != document.url
        {
            return Err("页面已变化，请重新读取当前网页".into());
        }
        format_snapshot(value, &document.url)
    }

    async fn document(&self, id: u64, url: url::Url) -> Result<Document<'_>, String> {
        let frame = self.main_frame(id).await?;
        let frame_id = frame["id"].as_str().ok_or("浏览器未返回主页面")?;
        let world = self
            .cdp(
                id,
                "Page.createIsolatedWorld",
                json!({"frameId":frame_id,"worldName":self.owner}),
            )
            .await?;
        let context = world["executionContextId"]
            .as_u64()
            .ok_or("无法创建网页读取环境")?;
        Ok(Document {
            session: self,
            tab: id,
            url,
            context,
        })
    }

    async fn main_frame(&self, id: u64) -> Result<Value, String> {
        let tree = self.cdp(id, "Page.getFrameTree", json!({})).await?;
        Ok(tree["frameTree"]["frame"].clone())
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

impl Document<'_> {
    async fn evaluate(&self, request: &Value) -> Result<Value, String> {
        let expected = json!(self.url.as_str());
        let expression = format!("location.href === {expected} ? ({DOM_SCRIPT})({request}) : null");
        let result = self.session.cdp(self.tab, "Runtime.evaluate", json!({
            "contextId":self.context,"expression":expression,"returnByValue":true,"silent":true
        })).await?;
        let value = &result["result"]["value"];
        if !value.is_object() {
            return Err("页面已变化或网页未返回结果，请重新读取当前网页".into());
        }
        if value.to_string().len() > 128 * 1024 {
            return Err("页面返回内容过长".into());
        }
        Ok(value.clone())
    }

    async fn apply(&self, request: Value) -> Result<(), String> {
        let value = self.evaluate(&request).await?;
        match (value["ok"].as_bool(), value["error"].as_str()) {
            (Some(true), _) => Ok(()),
            (_, Some(error)) => Err(error.into()),
            _ => Err("操作结果待核对，请先重新读取页面".into()),
        }
    }

    async fn wait_control(&self, index: u64) -> Result<(), String> {
        let deadline = time::Instant::now() + Duration::from_millis(1200);
        let request = json!({"kind":"ready","index":index});
        while let Ok(value) = time::timeout_at(deadline, self.evaluate(&request)).await {
            if observed(&value?)?.is_some() {
                return Ok(());
            }
            if !wait_until(deadline).await {
                break;
            }
        }
        Err("原来的元素未进入可操作状态".into())
    }
}

fn observed(value: &Value) -> Result<Option<String>, String> {
    if let Some(error) = value["error"].as_str() {
        return Err(error.into());
    }
    Ok(value["match"]
        .as_str()
        .map(|evidence| evidence.chars().take(560).collect()))
}

async fn wait_until(deadline: time::Instant) -> bool {
    let remaining = deadline.saturating_duration_since(time::Instant::now());
    if remaining.is_zero() {
        return false;
    }
    time::sleep(remaining.min(Duration::from_millis(100))).await;
    true
}

fn tab_url(tab: &Value) -> Result<url::Url, String> {
    tab["url"]
        .as_str()
        .filter(|url| url.len() <= 8192)
        .and_then(|url| url::Url::parse(url).ok())
        .filter(web_address)
        .ok_or_else(|| "当前标签页没有可访问的 HTTP(S) 地址".into())
}
