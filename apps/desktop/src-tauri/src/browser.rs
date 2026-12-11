use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use aiclaw_app_server::browser::{
    Action, BrowserCapture, BrowserHost, BrowserResult, Condition, ConditionTarget, ElementAction,
    Step, web_address,
};
use serde_json::{Value, json};
use tauri::{
    AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    webview::{NewWindowResponse, PageLoadEvent, PermissionResponse},
};
use tokio::sync::{oneshot, watch};

mod download;
pub(crate) mod extension;
mod screenshot;

const PAGE_TIMEOUT: Duration = Duration::from_secs(22);
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_WINDOWS: usize = 16;
const MAX_CONTROLS: u64 = 64;
const NAVIGATION_START_TIMEOUT: Duration = Duration::from_millis(300);
const DOM_SCRIPT: &str = include_str!("browser_dom.js");

#[derive(Clone, Copy, Default)]
struct Load {
    started: u64,
    finished: u64,
}

#[derive(Clone)]
struct Page {
    window: WebviewWindow,
    load: watch::Receiver<Load>,
    next_control: Arc<AtomicU64>,
    downloads: Arc<download::Downloads>,
}

pub(crate) struct DesktopBrowser {
    app: AppHandle,
    pub(crate) extension: Arc<extension::Bridge>,
    extension_sessions: extension::Sessions,
    enabled: AtomicBool,
    pages: Mutex<HashMap<String, Page>>,
    next: AtomicU64,
    next_control: Arc<AtomicU64>,
}

impl DesktopBrowser {
    pub(crate) fn new(app: AppHandle, extension: Arc<extension::Bridge>) -> Self {
        Self {
            app,
            extension,
            extension_sessions: extension::Sessions::default(),
            enabled: AtomicBool::new(false),
            pages: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
            next_control: Arc::new(AtomicU64::new(1)),
        }
    }

    pub(crate) fn configure(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Release);
        if !enabled {
            let pages = std::mem::take(&mut *self.pages.lock().unwrap());
            for page in pages.into_values() {
                let _ = page.window.destroy();
            }
        }
    }

    fn existing(&self, session: &str) -> Option<Page> {
        let page = self.pages.lock().unwrap().get(session)?.clone();
        self.app.get_webview_window(page.window.label())?;
        Some(page)
    }

    fn open(&self, session: &str, url: url::Url) -> Result<Page, String> {
        if !self.enabled.load(Ordering::Acquire) {
            return Err("浏览器已停用".into());
        }
        {
            let mut pages = self.pages.lock().unwrap();
            pages.retain(|_, page| self.app.get_webview_window(page.window.label()).is_some());
            if pages.len() >= MAX_WINDOWS {
                return Err("浏览器窗口数量已达上限，请先关闭不用的窗口".into());
            }
        }
        let (load, receiver) = watch::channel(Load::default());
        let downloads = Arc::new(download::Downloads::default());
        let download_events = downloads.clone();
        let label = format!(
            "aiclaw-browser-{}",
            self.next.fetch_add(1, Ordering::Relaxed)
        );
        let window = WebviewWindowBuilder::new(&self.app, label, WebviewUrl::External(url))
            .title("AIClaw 浏览器")
            .inner_size(1024.0, 760.0)
            .incognito(true)
            .on_navigation(web_address)
            .on_new_window(|_, _| NewWindowResponse::Deny)
            .on_permission_request(|_, _| PermissionResponse::Deny)
            .on_download(move |_, event| download_events.event(event))
            .on_page_load(move |_, event| {
                if !web_address(event.url()) {
                    return;
                }
                load.send_modify(|state| match event.event() {
                    PageLoadEvent::Started => state.started += 1,
                    PageLoadEvent::Finished => state.finished = state.started.max(1),
                });
            })
            .build()
            .map_err(|_| "无法创建 AIClaw 浏览器窗口")?;
        let page = Page {
            window,
            load: receiver,
            next_control: self.next_control.clone(),
            downloads,
        };
        let mut pages = self.pages.lock().unwrap();
        if !self.enabled.load(Ordering::Acquire) || pages.len() >= MAX_WINDOWS {
            drop(pages);
            let _ = page.window.destroy();
            return Err("浏览器已停用或打开的窗口过多".into());
        }
        pages.insert(session.to_owned(), page.clone());
        Ok(page)
    }
}

impl BrowserHost for DesktopBrowser {
    fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire) || self.extension.selected()
    }

    fn extension_selected(&self) -> bool {
        self.extension.selected()
    }

    fn action<'a>(&'a self, session: &'a str, action: Action) -> BrowserResult<'a> {
        Box::pin(async move {
            if self.extension.selected() {
                return self
                    .extension_sessions
                    .action(&self.extension, session, action, &self.next_control)
                    .await;
            }
            if !self.enabled.load(Ordering::Acquire) {
                return Err("浏览器已停用".into());
            }
            if let Action::Navigate(url) = action {
                if !web_address(&url) {
                    return Err("这个地址无法在 AIClaw 浏览器中打开".into());
                }
                let (page, prior) = if let Some(page) = self.existing(session) {
                    let prior = page.load.borrow().started;
                    page.window.navigate(url).map_err(|_| "无法打开网页")?;
                    (page, prior)
                } else {
                    (self.open(session, url)?, 0)
                };
                return page.after_navigation(prior).await;
            }
            let page = self.existing(session).ok_or("请先打开一个网页")?;
            match action {
                Action::Extract => page.read(true).await,
                Action::Snapshot => page.read(false).await,
                Action::Tabs | Action::UseTab(_) => Err("请在设置里启用浏览器扩展".into()),
                Action::Screenshot => Err("浏览器截图需通过图片工具返回".into()),
                Action::Back => {
                    let prior = page.load.borrow().started;
                    let result = page.evaluate(
                        "(() => { if (history.length < 2) return false; history.back(); return true; })()"
                    ).await?;
                    if result == true {
                        page.after_navigation(prior).await
                    } else {
                        Err("当前网页没有上一页".into())
                    }
                }
                Action::Scroll(dy) => {
                    page.evaluate(&format!(
                        "(() => {{ window.scrollBy(0,{dy}); return true; }})()"
                    ))
                    .await?;
                    page.read(false).await
                }
                Action::Element { index, operation } => page.control(index, operation).await,
                Action::Download(index) => {
                    let path = self.app.path();
                    let root = path
                        .download_dir()
                        .or_else(|_| path.home_dir().map(|dir| dir.join("Downloads")))
                        .map_err(|_| "无法确定系统下载目录")?;
                    download::download(&page, index, &root).await
                }
                Action::Key(key) => page.perform(json!({"kind":"key","key":key})).await,
                Action::Check(condition) => page.check(condition).await,
                Action::Batch { steps, expect } => page.batch(steps, expect).await,
                Action::Navigate(_) => unreachable!(),
            }
        })
    }

    fn close(&self, session: &str) {
        self.extension_sessions.close(session);
        let page = self.pages.lock().unwrap().remove(session);
        if let Some(page) = page {
            let _ = page.window.destroy();
        }
    }

    fn supports_capture(&self) -> bool {
        self.extension.selected()
            || cfg!(any(
                target_os = "macos",
                target_os = "windows",
                target_os = "linux"
            ))
    }

    fn capture<'a>(&'a self, session: &'a str) -> BrowserCapture<'a> {
        Box::pin(async move {
            if self.extension.selected() {
                return self
                    .extension_sessions
                    .capture(&self.extension, session)
                    .await;
            }
            if !self.enabled.load(Ordering::Acquire) {
                return Err("浏览器已停用".into());
            }
            let page = self.existing(session).ok_or("请先打开一个网页")?;
            screenshot::capture(&page).await
        })
    }
}

impl Page {
    async fn control(self, index: u64, operation: ElementAction) -> Result<String, String> {
        self.perform(element_request(index, operation, false)).await
    }

    async fn perform(self, request: Value) -> Result<String, String> {
        let prior = self.load.borrow().started;
        self.apply(request).await?;
        self.settle(prior).await?.read(false).await
    }

    async fn batch(self, steps: Vec<Step>, expect: Option<Condition>) -> Result<String, String> {
        let prior = self.load.borrow().started;
        let total = steps.len();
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
            self.apply(json!({"kind":"validate","selector":selector}))
                .await?;
        }
        for (number, step) in steps.into_iter().enumerate() {
            let more = number + 1 < total;
            let request = element_request(step.index, step.operation, more);
            let result = async {
                if self.load.borrow().started != prior {
                    return Err("网页已提前跳转".into());
                }
                if self
                    .observe(
                        json!({"kind":"ready","index":step.index}),
                        Duration::from_millis(1200),
                    )
                    .await?
                    .is_none()
                {
                    return Err("原来的元素未进入可操作状态".into());
                }
                self.apply(request).await
            }
            .await;
            if let Err(error) = result {
                let note = format!(
                    "批量操作停在第 {} 步，前 {number} 步已执行。{error}。请核对页面再决定后续操作。",
                    number + 1
                );
                let snapshot = self.read(false).await.unwrap_or_default();
                return Err(format!("{note}\n\n{snapshot}"));
            }
        }
        let page = self
            .settle(prior)
            .await
            .map_err(|error| format!("已执行 {total} 步，结果待核对。{error}"))?;
        let result = if let Some(condition) = expect {
            page.check(condition).await
        } else {
            page.read(false).await
        };
        result
            .map(|snapshot| format!("已执行 {total} 步\n{snapshot}"))
            .map_err(|error| format!("已执行 {total} 步，结果待核对。{error}"))
    }

    async fn check(&self, condition: Condition) -> Result<String, String> {
        let request = condition_request(condition.target);
        let evidence = self.observe(request, condition.timeout).await?;
        let snapshot = self.read(false).await?;
        verification_result(evidence, snapshot)
    }

    async fn observe(&self, request: Value, timeout: Duration) -> Result<Option<String>, String> {
        let script = format!("({DOM_SCRIPT})({request})");
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let started = self.load.borrow().started;
            if self.load.borrow().finished >= started {
                match tokio::time::timeout_at(deadline, self.evaluate(&script)).await {
                    Ok(Ok(value)) => {
                        if let Some(error) = value["error"].as_str() {
                            return Err(error.into());
                        }
                        if let Some(evidence) = value["match"].as_str() {
                            return Ok(Some(evidence.chars().take(560).collect::<String>()));
                        }
                    }
                    Ok(Err(error)) if self.load.borrow().started == started => return Err(error),
                    Ok(Err(_)) => {}
                    Err(_) => return Ok(None),
                }
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Ok(None);
            }
            tokio::time::sleep(remaining.min(Duration::from_millis(100))).await;
        }
    }

    async fn apply(&self, request: Value) -> Result<(), String> {
        let value = self.evaluate(&format!("({DOM_SCRIPT})({request})")).await?;
        if let Some(error) = value["error"].as_str() {
            return Err(error.into());
        }
        if value["ok"] != true {
            return Err("操作结果待核对，请先重新读取页面".into());
        }
        Ok(())
    }

    async fn settle(mut self, prior: u64) -> Result<Self, String> {
        let started = tokio::time::timeout(NAVIGATION_START_TIMEOUT, async {
            self.load
                .wait_for(|load| load.started > prior)
                .await
                .map(|_| ())
        })
        .await;
        match started {
            Ok(Ok(())) => self.wait_loaded(prior).await?,
            Ok(Err(_)) => return Err("浏览器窗口已关闭".into()),
            Err(_) => {}
        }
        Ok(self)
    }

    async fn wait_loaded(&mut self, prior: u64) -> Result<(), String> {
        tokio::time::timeout(
            PAGE_TIMEOUT,
            self.load
                .wait_for(|load| load.finished > prior && load.finished >= load.started),
        )
        .await
        .map_err(|_| "网页加载超时。请核对窗口后再读取页面")?
        .map_err(|_| "浏览器窗口已关闭")?;
        Ok(())
    }

    async fn after_navigation(mut self, prior: u64) -> Result<String, String> {
        self.wait_loaded(prior).await?;
        self.read(false).await
    }

    async fn evaluate(&self, script: &str) -> Result<Value, String> {
        if !self.window.url().ok().is_some_and(|url| web_address(&url)) {
            return Err("当前页面无法读取".into());
        }
        let (send, receive) = oneshot::channel();
        let send = Mutex::new(Some(send));
        self.window
            .eval_with_callback(script, move |output| {
                if let Some(send) = send.lock().unwrap().take() {
                    let _ = send.send(output);
                }
            })
            .map_err(|_| "浏览器窗口不可用")?;
        let raw = tokio::time::timeout(SCRIPT_TIMEOUT, receive)
            .await
            .map_err(|_| "浏览器未及时返回页面内容")?
            .map_err(|_| "浏览器窗口已关闭")?;
        if raw.len() > 128 * 1024 {
            return Err("页面返回内容过长".into());
        }
        serde_json::from_str(&raw).map_err(|_| "无法读取当前页面".into())
    }

    async fn read(&self, main: bool) -> Result<String, String> {
        let request = if main {
            json!({"kind":"extract"})
        } else {
            let start = self.next_control.fetch_add(MAX_CONTROLS, Ordering::Relaxed);
            json!({"kind":"snapshot","first":start,"limit":MAX_CONTROLS})
        };
        let value = self.evaluate(&format!("({DOM_SCRIPT})({request})")).await?;
        let url = self.window.url().map_err(|_| "当前页面地址不可用")?;
        if !web_address(&url) || value["url"].as_str() != Some(url.as_str()) {
            return Err("页面已变化，请重新读取当前网页".into());
        }
        format_snapshot(value, &url)
    }
}

fn format_snapshot(value: Value, url: &url::Url) -> Result<String, String> {
    let text = value["text"].as_str().ok_or("浏览器未返回页面内容")?;
    let title = value["title"].as_str().unwrap_or_default();
    let mut snapshot = format!("{title}\n{url}");
    if let Some(controls) = value["controls"].as_array()
        && !controls.is_empty()
    {
        use std::fmt::Write;
        snapshot.push_str("\n\n可操作元素\n");
        for control in controls {
            let Some(index) = control["index"].as_u64() else {
                continue;
            };
            let label = control["label"].as_str().unwrap_or_default();
            let kind = control["kind"].as_str().unwrap_or_default();
            let _ = write!(snapshot, "[{index}] {kind} {label}");
            if let Some(options) = control["options"].as_array() {
                let options = options.iter().filter_map(Value::as_str).collect::<Vec<_>>();
                let selected = control["selected"].as_str().unwrap_or_default();
                let _ = write!(snapshot, "（已选 {selected}，选项 {}）", options.join("、"));
            }
            snapshot.push('\n');
        }
    }
    snapshot.push_str("\n\n");
    snapshot.push_str(text);
    Ok(snapshot)
}

fn condition_request(target: ConditionTarget) -> Value {
    match target {
        ConditionTarget::Visible(selector) => {
            json!({"kind":"check","match":"visible","selector":selector})
        }
        ConditionTarget::Enabled(selector) => {
            json!({"kind":"check","match":"enabled","selector":selector})
        }
        ConditionTarget::Text { selector, value } => {
            json!({"kind":"check","match":"text_contains","selector":selector,"value":value})
        }
        ConditionTarget::Url(value) => {
            json!({"kind":"check","match":"url_contains","value":value})
        }
    }
}

fn verification_result(evidence: Option<String>, snapshot: String) -> Result<String, String> {
    match evidence {
        Some(evidence) => Ok(format!(
            "Verification matched（已匹配）\n{evidence}\n\n{snapshot}"
        )),
        None => Err(format!("等待结束，条件未匹配\n\n{snapshot}")),
    }
}

fn element_request(index: u64, operation: ElementAction, keep_snapshot: bool) -> Value {
    let mut request = match operation {
        ElementAction::Click => json!({"kind":"click","index":index}),
        ElementAction::Type { text, submit } => {
            json!({"kind":"type","index":index,"text":text,"submit":submit})
        }
        ElementAction::Select(value) => json!({"kind":"select","index":index,"value":value}),
        ElementAction::Scroll => json!({"kind":"scroll","index":index}),
    };
    request["keepSnapshot"] = json!(keep_snapshot);
    request
}
