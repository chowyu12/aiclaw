use std::{
    collections::HashMap,
    sync::{
        Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use aiclaw_app_server::browser::{Action, BrowserHost, BrowserResult, web_address};
use serde_json::Value;
use tauri::{
    AppHandle, Manager, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
    webview::{NewWindowResponse, PageLoadEvent, PermissionResponse},
};
use tokio::sync::{oneshot, watch};

const PAGE_TIMEOUT: Duration = Duration::from_secs(22);
const SCRIPT_TIMEOUT: Duration = Duration::from_secs(4);
const MAX_WINDOWS: usize = 16;

#[derive(Clone, Copy, Default)]
struct Load {
    started: u64,
    finished: u64,
}

#[derive(Clone)]
struct Page {
    window: WebviewWindow,
    load: watch::Receiver<Load>,
}

pub(crate) struct DesktopBrowser {
    app: AppHandle,
    enabled: AtomicBool,
    pages: Mutex<HashMap<String, Page>>,
    next: AtomicU64,
}

impl DesktopBrowser {
    pub(crate) fn new(app: AppHandle) -> Self {
        Self {
            app,
            enabled: AtomicBool::new(false),
            pages: Mutex::new(HashMap::new()),
            next: AtomicU64::new(1),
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
        if !self.enabled() {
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
            .on_download(|_, _| false)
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
        };
        let mut pages = self.pages.lock().unwrap();
        if !self.enabled() || pages.len() >= MAX_WINDOWS {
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
        self.enabled.load(Ordering::Acquire)
    }

    fn action<'a>(&'a self, session: &'a str, action: Action) -> BrowserResult<'a> {
        Box::pin(async move {
            if !self.enabled() {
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
                Action::Navigate(_) => unreachable!(),
            }
        })
    }

    fn close(&self, session: &str) {
        let page = self.pages.lock().unwrap().remove(session);
        if let Some(page) = page {
            let _ = page.window.destroy();
        }
    }
}

impl Page {
    async fn after_navigation(mut self, prior: u64) -> Result<String, String> {
        tokio::time::timeout(
            PAGE_TIMEOUT,
            self.load
                .wait_for(|load| load.finished > prior && load.finished >= load.started),
        )
        .await
        .map_err(|_| "网页加载超时。请核对窗口后再读取页面")?
        .map_err(|_| "浏览器窗口已关闭")?;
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
        let source = if main {
            "document.querySelector('main, [role=main], article') || document.body"
        } else {
            "document.body"
        };
        let value = self
            .evaluate(&format!(
                r#"(() => {{
            const element = {source};
            return {{
                title: document.title.slice(0, 250),
                url: location.href,
                text: (element?.innerText || "").trim().slice(0, 12000)
            }};
        }})()"#
            ))
            .await?;
        let url = self.window.url().map_err(|_| "当前页面地址不可用")?;
        if !web_address(&url) || value["url"].as_str() != Some(url.as_str()) {
            return Err("页面已变化，请重新读取当前网页".into());
        }
        let text = value["text"].as_str().ok_or("浏览器未返回页面内容")?;
        let title = value["title"].as_str().unwrap_or_default();
        Ok(format!("{title}\n{url}\n\n{text}"))
    }
}
