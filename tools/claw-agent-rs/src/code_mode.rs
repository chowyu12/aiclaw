use std::{
    cell::Cell as LocalCell,
    collections::{HashMap, HashSet, VecDeque},
    path::PathBuf,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use rquickjs::{
    CatchResultExt, Context, Ctx, Function, Object, Promise, Runtime, Value as JsValue,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const SCRIPT_BYTES: usize = 1024 * 1024;
const VALUE_BYTES: usize = 1024 * 1024;
pub(crate) const TOOL_RESULT_BYTES: usize = 4 * 1024 * 1024;
const STORE_BYTES: usize = 8 * VALUE_BYTES;
const STORE_KEYS: usize = 256;
const OUTPUT_CHUNK_BYTES: usize = 256 * 1024;
const MAX_CALLS: usize = 200;
const MAX_PARALLEL_READS: usize = 4;
const MAX_CELLS: usize = 8;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
mod process;
#[cfg(not(any(target_os = "android", target_os = "ios")))]
pub use process::worker_command;

mod media;
pub(crate) use media::{Data as MediaData, Kind as MediaKind, MAX_OBSERVATION_BYTES, Media};

const CPU_BUDGET: Duration = Duration::from_secs(30);
const CELL_LIFETIME: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Default)]
pub(crate) struct State {
    data: Arc<Mutex<HashMap<String, String>>>,
    worker: Option<PathBuf>,
}

impl State {
    pub(crate) fn new(worker: Option<PathBuf>) -> Self {
        Self {
            worker,
            ..Self::default()
        }
    }

    fn set(&self, key: String, value: String) -> Result<(), String> {
        if key.len() > 256 || value.len() > VALUE_BYTES {
            return Err("Code Mode 存储键或值超过上限".into());
        }
        let mut data = self.data.lock().unwrap();
        let before = data.get(&key).map(String::len).unwrap_or(0);
        let size = data.values().map(String::len).sum::<usize>() - before + value.len();
        if size > STORE_BYTES || (!data.contains_key(&key) && data.len() >= STORE_KEYS) {
            return Err("Code Mode 会话存储已满".into());
        }
        data.insert(key, value);
        Ok(())
    }
}

#[derive(Clone)]
pub(crate) struct Catalog(Arc<Vec<Entry>>);

struct Entry {
    label: String,
    detail: String,
    ident: String,
    definition: Value,
    parallel_read: bool,
}

impl Catalog {
    pub(crate) fn new(definitions: Vec<Value>, parallel_read: impl Fn(&str) -> bool) -> Self {
        let mut used = HashSet::from(["tool_search".to_owned(), "tool_describe".to_owned()]);
        let mut entries = Vec::new();
        for definition in definitions {
            let Some(name) = definition["name"].as_str() else {
                continue;
            };
            let stem = name
                .chars()
                .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
                .collect::<String>();
            let stem = stem.trim_matches('_');
            let stem = if stem.is_empty() { "tool" } else { stem };
            let mut ident = stem.to_owned();
            let mut suffix = 2;
            while !used.insert(ident.clone()) {
                ident = format!("{stem}_{suffix}");
                suffix += 1;
            }
            entries.push(Entry {
                label: format!("{ident} {name}").to_lowercase(),
                detail: definition["description"].as_str().unwrap_or_default().to_lowercase(),
                ident,
                parallel_read: parallel_read(name),
                definition,
            });
        }
        Self(Arc::new(entries))
    }

    pub(crate) fn definitions() -> Vec<Value> {
        let description = "Run JavaScript with top-level await. Call await tools.NAME({...}); use tool_search for names and tool_describe for schemas. Use Promise.all for independent reads. Other calls use the current approval policy. Helpers: text, image, generatedImage, audio, store, load, notify, yield_control, exit, setTimeout, clearTimeout, ALL_TOOLS. Use wait to collect a running cell and read_tool_output to recover retained output.";
        vec![
            json!({"name":"exec","description":description,"parameters":{"type":"object","properties":{
                "title":{"type":"string","minLength":1},"code":{"type":"string"},
                "yield_time_ms":{"type":"integer","minimum":0,"maximum":60000},"max_output_tokens":{"type":"integer","minimum":1,"maximum":6144}
            },"required":["title","code"],"additionalProperties":false}}),
            json!({"name":"wait","description":"Wait for a running cell. Use until_complete to wait through text yields up to the cell lifetime. Images and audio return early. Use terminate to cancel.","parameters":{
                "type":"object","properties":{"cell_id":{"type":"string"},"yield_time_ms":{"type":"integer","minimum":0,"maximum":60000},
                "max_output_tokens":{"type":"integer","minimum":1,"maximum":6144},"terminate":{"type":"boolean"},
                "until_complete":{"type":"boolean"}},"required":["cell_id"],"additionalProperties":false
            }}),
            json!({"name":"tool_search","description":"Find tools available to this session by task keywords. Use tool_describe for the exact input schema.","parameters":{
                "type":"object","properties":{"query":{"type":"string"},"limit":{"type":"integer","minimum":1,"maximum":20}},"required":["query"],"additionalProperties":false
            }}),
            json!({"name":"tool_describe","description":"Return the input schema and execution name for one tool that is available to this session.","parameters":{
                "type":"object","properties":{"name":{"type":"string"}},"required":["name"],"additionalProperties":false
            }}),
            crate::tool_output::definition(),
        ]
    }

    pub(crate) fn names(&self) -> Vec<String> {
        self.0
            .iter()
            .filter_map(|entry| entry.definition["name"].as_str().map(str::to_owned))
            .collect()
    }

    pub(crate) fn contains(&self, name: &str) -> bool {
        self.0.iter().any(|entry| entry.definition["name"] == name)
    }

    pub(crate) fn parallel_read(&self, name: &str) -> bool {
        self.0
            .iter()
            .any(|entry| entry.parallel_read && entry.definition["name"] == name)
    }

    fn summary(&self) -> Value {
        Value::Array(self.0.iter().map(|entry| json!({
            "name":entry.ident, "parallelRead":entry.parallel_read,
            "description":limit_text(entry.definition["description"].as_str().unwrap_or_default(), 1024)
        })).collect())
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = &Value> {
        self.0.iter().map(|entry| &entry.definition)
    }

    fn expand(query: &str) -> &str {
        match query {
            "office" | "办公" => "read_office write_docx write_xlsx write_pptx edit_docx",
            "skills" => "skill",
            "threads" => "thread",
            "邮件" | "邮箱" => "email",
            "浏览器" => "browser",
            "电脑" | "桌面" => "computer",
            "子代理" | "智能体" => "agent",
            "目标" => "goal",
            "计划任务" | "定时任务" => "schedule",
            "记忆" | "memory" => "remember",
            "会话" => "thread",
            "配置" => "config",
            "文档" | "word" => "docx",
            "表格" | "excel" => "xlsx",
            "幻灯片" | "powerpoint" => "pptx",
            _ => query,
        }
    }

    fn query(input: &Value, describe: bool) -> Result<&str, String> {
        let field = if describe { "name" } else { "query" };
        let query = input[field].as_str().unwrap_or("").trim();
        if query.is_empty() || query.len() > 512 {
            return Err("请输入工具名称或搜索关键词".into());
        }
        Ok(query)
    }

    pub(crate) fn has_match(&self, query: &str) -> bool {
        !self.matches(query, false, false).is_empty()
    }

    pub(crate) fn lookup(&self, name: &str, input: &Value, loaded: &HashSet<String>) -> Result<Vec<String>, String> {
        let describe = name == "tool_describe";
        let query = Self::query(input, describe)?;
        if describe {
            return Ok(self.contains(query).then(|| query.to_owned()).into_iter().collect());
        }
        let limit = input["limit"].as_u64().unwrap_or(3).clamp(1, 8) as usize;
        let found = self.matches(query, false, true);
        let exact = found.first().is_some_and(|hit| hit.0);
        let names = found.iter().filter_map(|(_, _, entry, _)| entry.definition["name"].as_str());
        let mut hits: Vec<_> = names.clone().filter(|name| exact || !loaded.contains(*name))
            .take(if exact { 1 } else { limit }).map(str::to_owned).collect();
        // Small remote catalogs can become visible during this very search.
        if hits.is_empty() {
            hits.extend(names.take(limit).filter(|name| name.starts_with("mcp__")).map(str::to_owned));
        }
        Ok(hits)
    }

    fn matches(&self, query: &str, describe: bool, native: bool) -> Vec<(bool, usize, &Entry, &str)> {
        let lower = query.to_lowercase();
        let expanded = Self::expand(&lower);
        let words: Vec<_> = expanded.split(|ch: char| ch.is_whitespace() || ch == '_' || ch == '-')
            .filter(|word| !word.is_empty())
            .chain((expanded != lower).then_some(lower.as_str())).collect();
        let mut found = Vec::new();
        for entry in self.0.iter() {
            let description = entry.definition["description"].as_str().unwrap_or_default();
            let original = entry.definition["name"].as_str().unwrap_or_default();
            let exact = if native {
                original.eq_ignore_ascii_case(query)
            } else if describe {
                entry.ident == query || original == query
            } else {
                entry.ident.eq_ignore_ascii_case(query) || original.eq_ignore_ascii_case(query)
            };
            let score: usize = words.iter().map(|word| {
                if entry.label.contains(word) { 3 } else { usize::from(entry.detail.contains(word)) }
            }).sum();
            if exact || (!describe && score > 0) {
                found.push((exact, score, entry, description));
            }
        }
        found.sort_by_key(|(exact, score, _, _)| (std::cmp::Reverse(*exact), std::cmp::Reverse(*score)));
        found
    }

    pub(crate) fn discover(&self, name: &str, input: &Value) -> Option<Result<String, String>> {
        let describe = match name {
            "tool_search" => false,
            "tool_describe" => true,
            _ => return None,
        };
        let query = match Self::query(input, describe) {
            Ok(query) => query,
            Err(error) => return Some(Err(error)),
        };
        let limit = input["limit"].as_u64().unwrap_or(8).clamp(1, 20) as usize;
        let found = self.matches(query, describe, false);
        let tools = found.into_iter().take(if describe { 1 } else { limit }).map(|(_, _, entry, description)| {
            let mut tool = json!({
                "name":entry.ident,"rawName":entry.definition["name"],
                "description":if describe { description } else { limit_text(description, 240) },
                "parallelRead":entry.parallel_read
            });
            if describe { tool["inputSchema"] = entry.definition["parameters"].clone(); }
            tool
        }).collect::<Vec<_>>();
        let output = json!({"tools":tools}).to_string();
        Some(if output.len() > VALUE_BYTES {
            Err("工具查询结果过长，请缩小范围".into())
        } else {
            Ok(output)
        })
    }

}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Execute {
    pub title: String,
    code: String,
    yield_time_ms: Option<u64>,
    max_output_tokens: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Wait {
    pub cell_id: String,
    #[serde(default)]
    pub terminate: bool,
    #[serde(default)]
    pub until_complete: bool,
    yield_time_ms: Option<u64>,
    max_output_tokens: Option<usize>,
}

pub(crate) struct Limits {
    pub wait: Duration,
    pub bytes: usize,
}

impl Limits {
    fn new(wait: Option<u64>, tokens: Option<usize>) -> Result<Self, String> {
        let wait = wait.unwrap_or(30_000);
        let tokens = tokens.unwrap_or(6000);
        if wait > 60_000 || !(1..=6144).contains(&tokens) {
            return Err("Code Mode 等待时间或输出上限无效".into());
        }
        Ok(Self {
            wait: Duration::from_millis(wait),
            bytes: tokens * 4,
        })
    }
}

impl Wait {
    pub(crate) fn limits(&self) -> Result<Limits, String> {
        Limits::new(self.yield_time_ms, self.max_output_tokens)
    }
}

#[derive(Default)]
pub(crate) struct Cells {
    next: u64,
    slots: HashMap<String, Cell>,
}

impl Cells {
    pub(crate) fn start(
        &mut self,
        request: Execute,
        catalog: Catalog,
        state: State,
    ) -> Result<(String, Cell, Limits), String> {
        if request.title.trim().is_empty()
            || request.title.len() > 1024
            || request.code.trim().is_empty()
            || request.code.len() > SCRIPT_BYTES
        {
            return Err("Code Mode 标题或代码无效".into());
        }
        if self.slots.len() >= MAX_CELLS {
            return Err("Code Mode 运行中的脚本已达上限".into());
        }
        let limits = Limits::new(request.yield_time_ms, request.max_output_tokens)?;
        self.next += 1;
        let id = format!("cell_{}", self.next);
        Ok((
            id,
            Cell::launch(request.code, catalog, state, CPU_BUDGET, CELL_LIFETIME),
            limits,
        ))
    }

    pub(crate) fn insert(&mut self, id: String, cell: Cell) {
        self.slots.insert(id, cell);
    }

    pub(crate) fn take(&mut self, id: &str) -> Option<Cell> {
        self.slots.remove(id)
    }

    pub(crate) async fn finish(self) -> usize {
        let mut running = 0;
        let mut cells = self.slots.into_values().collect::<Vec<_>>();
        for cell in &mut cells {
            running += usize::from(!cell.control.finished.load(Ordering::Acquire));
            cell.cancel();
        }
        for cell in cells {
            cell.join().await;
        }
        running
    }
}

pub(crate) struct QueuedMedia {
    pub(crate) media: Media,
    _item: OwnedSemaphorePermit,
    _bytes: OwnedSemaphorePermit,
}

pub(crate) enum Event {
    Output {
        text: String,
        truncated: bool,
    },
    Yield,
    Media(QueuedMedia),
    Invoke {
        name: String,
        arguments: String,
        reply: oneshot::Sender<Result<String, String>>,
    },
    InvokeBatch {
        calls: Vec<Invocation>,
        reply: oneshot::Sender<Vec<Result<String, String>>>,
    },
    Finished(Result<(), String>),
}

#[derive(Clone)]
struct CellControl {
    cancel: CancellationToken,
    finished: Arc<AtomicBool>,
    deadline: tokio::time::Instant,
}

impl CellControl {
    async fn report(&self, events: mpsc::Sender<Event>, result: Result<(), String>) {
        self.finished.store(true, Ordering::Release);
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => {}
            _ = events.send(Event::Finished(result)) => {}
        }
    }
}

pub(crate) struct Cell {
    pub events: mpsc::Receiver<Event>,
    control: CellControl,
    worker: Option<tokio::task::JoinHandle<()>>,
}

impl Drop for Cell {
    fn drop(&mut self) {
        self.control.cancel.cancel();
    }
}

impl Cell {
    fn launch(
        source: String,
        catalog: Catalog,
        state: State,
        budget: Duration,
        lifetime: Duration,
    ) -> Self {
        let (sender, events) = mpsc::channel(32);
        let control = CellControl {
            cancel: CancellationToken::new(),
            finished: Arc::new(AtomicBool::new(false)),
            deadline: tokio::time::Instant::now() + lifetime,
        };
        let worker_control = control.clone();
        let summary = catalog.summary();
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        if let Some(executable) = state.worker.clone() {
            let host = Host::new(catalog, state, sender);
            let worker = tokio::spawn(process::supervise(
                executable,
                source,
                summary,
                host,
                worker_control,
                budget,
            ));
            return Self {
                events,
                control,
                worker: Some(worker),
            };
        }
        #[cfg(any(target_os = "android", target_os = "ios"))]
        debug_assert!(state.worker.is_none());
        let host = Host::new(catalog, state, sender.clone());
        let worker = tokio::spawn(async move {
            let cancel = worker_control.cancel.clone();
            let deadline = worker_control.deadline;
            let runtime = tokio::runtime::Handle::current();
            let result = tokio::task::spawn_blocking(move || {
                let host = std::cell::RefCell::new(host);
                let host_cancel = cancel.clone();
                execute(&source, summary, &cancel, budget, deadline.into_std(), move |request| {
                    let mut host = host.borrow_mut();
                    runtime.block_on(async {
                        tokio::select! {
                            biased;
                            _ = host_cancel.cancelled() => Err("Code Mode 已停止".into()),
                            _ = tokio::time::sleep_until(deadline) => Err("Code Mode 脚本达到运行时限".into()),
                            result = host.handle(request) => result,
                        }
                    })
                })
            })
            .await
            .unwrap_or_else(|_| Err("Code Mode 工作线程意外终止".into()));
            worker_control.report(sender, result).await;
        });
        Self {
            events,
            control,
            worker: Some(worker),
        }
    }

    pub(crate) fn deadline(&self) -> tokio::time::Instant {
        self.control.deadline
    }

    fn cancel(&mut self) {
        self.control.cancel.cancel();
        self.events.close();
    }

    pub(crate) async fn stop(mut self) {
        self.cancel();
        self.join().await;
    }

    pub(crate) async fn join(mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = worker.await;
        }
    }
}

fn display(value: impl std::fmt::Display) -> String {
    value.to_string()
}

fn limit_text(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(text.len().min(limit))]
}

fn is_false(value: &bool) -> bool {
    !value
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Invocation {
    pub(crate) name: String,
    pub(crate) arguments: String,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
enum Request {
    Invoke {
        name: String,
        arguments: String,
    },
    InvokeBatch {
        calls: Vec<Invocation>,
    },
    NextBatchResult,
    Output {
        text: String,
        request_yield: bool,
        #[serde(default, skip_serializing_if = "is_false")]
        truncated: bool,
    },
    Media {
        kind: MediaKind,
        value: String,
    },
    Store {
        key: String,
        value: String,
    },
    Load {
        key: String,
    },
}

struct Host {
    catalog: Catalog,
    state: State,
    events: mpsc::Sender<Event>,
    calls: usize,
    messages: usize,
    batch_results: VecDeque<Result<String, String>>,
    media_items: Arc<Semaphore>,
    media_bytes: Arc<Semaphore>,
}

impl Host {
    fn new(catalog: Catalog, state: State, events: mpsc::Sender<Event>) -> Self {
        Self {
            catalog,
            state,
            events,
            calls: 0,
            messages: 0,
            batch_results: VecDeque::new(),
            media_items: Arc::new(Semaphore::new(media::MAX_ITEMS)),
            media_bytes: Arc::new(Semaphore::new(MAX_OBSERVATION_BYTES)),
        }
    }

    async fn handle(&mut self, request: Request) -> Result<String, String> {
        self.messages += 1;
        if self.messages > 4096 {
            return Err("Code Mode 主机请求超过上限".into());
        }
        match request {
            Request::Invoke { name, arguments } => {
                self.invoke(Invocation { name, arguments }).await
            }
            Request::InvokeBatch { calls } => self.invoke_batch(calls).await,
            Request::NextBatchResult => self
                .batch_results
                .pop_front()
                .ok_or("Code Mode 没有待收集的并行结果")?,
            Request::Media { kind, value } => {
                let media = Media::parse(kind, &value)?;
                let item = self
                    .media_items
                    .clone()
                    .try_acquire_owned()
                    .map_err(|_| "Code Mode 最多保留 16 个未收集的媒体")?;
                let bytes = self
                    .media_bytes
                    .clone()
                    .try_acquire_many_owned(media.pending_bytes() as u32)
                    .map_err(|_| "Code Mode 未收集的媒体超过 16 MiB")?;
                self.events
                    .send(Event::Media(QueuedMedia {
                        media,
                        _item: item,
                        _bytes: bytes,
                    }))
                    .await
                    .map_err(|_| "Code Mode 已停止")?;
                Ok(String::new())
            }
            Request::Store { key, value } => {
                if value.len() > VALUE_BYTES || serde_json::from_str::<Value>(&value).is_err() {
                    return Err("Code Mode 存储需要有效 JSON".into());
                }
                self.state.set(key, value)?;
                Ok(String::new())
            }
            Request::Load { key } => Ok(self
                .state
                .data
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .unwrap_or_default()),
            Request::Output {
                text,
                request_yield,
                truncated,
            } => {
                let prefix = limit_text(&text, OUTPUT_CHUNK_BYTES);
                let truncated = truncated || prefix.len() < text.len();
                if !prefix.is_empty() || truncated {
                    self.events
                        .send(Event::Output {
                            text: prefix.to_owned(),
                            truncated,
                        })
                        .await
                        .map_err(|_| "Code Mode 已停止")?;
                }
                if request_yield {
                    self.events
                        .send(Event::Yield)
                        .await
                        .map_err(|_| "Code Mode 已停止")?;
                }
                Ok(String::new())
            }
        }
    }

    fn prepare(&mut self, mut call: Invocation) -> Result<Prepared, String> {
        self.calls += 1;
        if self.calls > MAX_CALLS || call.arguments.len() > VALUE_BYTES {
            return Err("Code Mode 工具调用超过上限".into());
        }
        let args: Value = serde_json::from_str(&call.arguments).map_err(display)?;
        if !args.is_object() {
            return Err("工具参数必须是 JSON 对象".into());
        }
        if let Some(result) = self.catalog.discover(&call.name, &args) {
            return result.map(Prepared::Immediate);
        }
        let entry = self
            .catalog
            .0
            .iter()
            .find(|entry| entry.ident == call.name)
            .ok_or("此脚本没有该工具")?;
        call.name = entry.definition["name"]
            .as_str()
            .expect("tool name")
            .to_owned();
        Ok(Prepared::Tool(call, entry.parallel_read))
    }

    async fn invoke(&mut self, call: Invocation) -> Result<String, String> {
        match self.prepare(call)? {
            Prepared::Immediate(value) => Ok(value),
            Prepared::Tool(call, _) => {
                let (reply, result) = oneshot::channel();
                self.events
                    .send(Event::Invoke {
                        name: call.name,
                        arguments: call.arguments,
                        reply,
                    })
                    .await
                    .map_err(|_| "Code Mode 已停止")?;
                bounded_tool_result(result.await.map_err(|_| "Code Mode 已停止")?)
            }
        }
    }

    async fn invoke_batch(&mut self, inputs: Vec<Invocation>) -> Result<String, String> {
        if !(2..=MAX_PARALLEL_READS).contains(&inputs.len()) || !self.batch_results.is_empty() {
            return Err("Code Mode 并行批次无效".into());
        }
        let mut results = Vec::with_capacity(inputs.len());
        let mut calls = Vec::new();
        for input in inputs {
            match self.prepare(input) {
                Ok(Prepared::Tool(call, true)) => {
                    calls.push(call);
                    results.push(None);
                }
                Ok(Prepared::Tool(_, false)) => {
                    results.push(Some(Err("此工具需要单独调用".into())));
                }
                Ok(Prepared::Immediate(value)) => results.push(Some(Ok(value))),
                Err(error) => results.push(Some(Err(error))),
            }
        }
        if !calls.is_empty() {
            let count = calls.len();
            let (reply, result) = oneshot::channel();
            self.events
                .send(Event::InvokeBatch { calls, reply })
                .await
                .map_err(|_| "Code Mode 已停止")?;
            let outcomes = result.await.map_err(|_| "Code Mode 已停止")?;
            if outcomes.len() != count {
                return Err("Code Mode 并行结果数量不匹配".into());
            }
            for (slot, outcome) in results
                .iter_mut()
                .filter(|slot| slot.is_none())
                .zip(outcomes)
            {
                *slot = Some(bounded_tool_result(outcome));
            }
        }
        self.batch_results = results
            .into_iter()
            .map(|slot| slot.expect("resolved batch result"))
            .collect();
        Ok(String::new())
    }
}

enum Prepared {
    Immediate(String),
    Tool(Invocation, bool),
}

fn bounded_tool_result(result: Result<String, String>) -> Result<String, String> {
    match result {
        Ok(value) if value.len() > TOOL_RESULT_BYTES => {
            Err("工具结果超过 Code Mode 单次读取上限，请分页读取".into())
        }
        Err(error) => Err(limit_text(&error, VALUE_BYTES).to_owned()),
        other => other,
    }
}

fn tool_reply(result: Result<String, String>) -> String {
    match result {
        Ok(value) => json!({"ok":true,"value":value}),
        Err(error) => json!({"ok":false,"error":error}),
    }
    .to_string()
}

fn send_output(
    bridge: &impl Fn(Request) -> Result<String, String>,
    text: &str,
    request_yield: bool,
) -> Result<(), String> {
    let retained = limit_text(text, crate::tool_output::RETAINED_BYTES);
    let mut remaining = retained;
    loop {
        let chunk = limit_text(remaining, OUTPUT_CHUNK_BYTES);
        remaining = &remaining[chunk.len()..];
        let last = remaining.is_empty();
        bridge(Request::Output {
            text: chunk.to_owned(),
            request_yield: last && request_yield,
            truncated: last && retained.len() < text.len(),
        })?;
        if last {
            return Ok(());
        }
    }
}

fn execute(
    source: &str,
    summary: Value,
    cancel: &CancellationToken,
    budget: Duration,
    wall_deadline: Instant,
    exchange: impl Fn(Request) -> Result<String, String> + 'static,
) -> Result<(), String> {
    let runtime = Runtime::new().map_err(display)?;
    runtime.set_memory_limit(48 * 1024 * 1024);
    runtime.set_max_stack_size(512 * 1024);
    let deadline = Rc::new(LocalCell::new(Instant::now() + budget));
    let interrupted = deadline.clone();
    let interrupt_cancel = cancel.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || {
        let now = Instant::now();
        interrupt_cancel.is_cancelled() || now >= wall_deadline || now >= interrupted.get()
    })));
    let context = Context::full(&runtime).map_err(display)?;
    let clock_start = Instant::now();
    let result = context.with(|ctx| {
        let bridge = Rc::new(exchange);
        let tools = Rc::clone(&bridge);
        let tool_deadline = deadline.clone();
        let invoke = Function::new(ctx.clone(), move |name: String, arguments: String| {
            if arguments.len() > VALUE_BYTES {
                return tool_reply(Err("Code Mode 工具参数超过上限".into()));
            }
            let waiting = Instant::now();
            let result = tools(Request::Invoke { name, arguments });
            tool_deadline.set(tool_deadline.get() + waiting.elapsed());
            tool_reply(result)
        })
        .map_err(display)?;
        let batch_bridge = Rc::clone(&bridge);
        let batch_deadline = deadline.clone();
        let start_batch = Function::new(ctx.clone(), move |encoded: String| {
            // Arguments have already been serialized individually, so allow escaping again.
            if encoded.len() > MAX_PARALLEL_READS * (2 * VALUE_BYTES + 4096) {
                return "Code Mode 并行工具参数超过上限".into();
            }
            let Ok(calls) = serde_json::from_str::<Vec<Invocation>>(&encoded) else {
                return "Code Mode 并行调用参数无效".into();
            };
            let waiting = Instant::now();
            let result = batch_bridge(Request::InvokeBatch { calls });
            batch_deadline.set(batch_deadline.get() + waiting.elapsed());
            result.err().unwrap_or_default()
        })
        .map_err(display)?;
        let result_bridge = Rc::clone(&bridge);
        let next_batch = Function::new(ctx.clone(), move || {
            tool_reply(result_bridge(Request::NextBatchResult))
        })
        .map_err(display)?;
        let output_bridge = Rc::clone(&bridge);
        let output = Function::new(ctx.clone(), move |text: String, request_yield: bool| {
            send_output(&*output_bridge, &text, request_yield)
                .err()
                .unwrap_or_default()
        })
        .map_err(display)?;
        let media_bridge = Rc::clone(&bridge);
        let media = Function::new(ctx.clone(), move |kind: String, value: String| {
            if value.len() > media::MAX_ARGUMENT_BYTES {
                return "Code Mode 媒体超过 8 MiB".into();
            }
            let kind = match kind.as_str() {
                "image" => MediaKind::Image,
                "generatedImage" => MediaKind::GeneratedImage,
                "audio" => MediaKind::Audio,
                _ => return "未知的 Code Mode 媒体类型".into(),
            };
            media_bridge(Request::Media { kind, value })
                .err()
                .unwrap_or_default()
        })
        .map_err(display)?;
        let store_bridge = Rc::clone(&bridge);
        let store = Function::new(ctx.clone(), move |key: String, value: String| {
            if key.len() > 256 || value.len() > VALUE_BYTES {
                return "Code Mode 存储键或值超过上限".into();
            }
            store_bridge(Request::Store { key, value })
                .err()
                .unwrap_or_default()
        })
        .map_err(display)?;
        let load_bridge = Rc::clone(&bridge);
        let load = Function::new(ctx.clone(), move |key: String| {
            let result = if key.len() > 256 {
                Err("Code Mode 存储键超过上限".to_owned())
            } else {
                load_bridge(Request::Load { key })
            };
            serde_json::to_string(&result).unwrap_or_default()
        })
        .map_err(display)?;
        let now = Function::new(ctx.clone(), move || {
            clock_start.elapsed().as_millis() as f64
        })
        .map_err(display)?;
        let install: Function = ctx
            .eval(include_str!("code_mode/bootstrap.js"))
            .catch(&ctx)
            .map_err(display)?;
        let summary = ctx.json_parse(summary.to_string()).map_err(display)?;
        let host = Object::new(ctx.clone()).map_err(display)?;
        host.set("invoke", invoke).map_err(display)?;
        host.set("startBatch", start_batch).map_err(display)?;
        host.set("nextBatch", next_batch).map_err(display)?;
        host.set("output", output).map_err(display)?;
        host.set("emitMedia", media).map_err(display)?;
        host.set("save", store).map_err(display)?;
        host.set("read", load).map_err(display)?;
        host.set("now", now).map_err(display)?;
        let helpers: Object = install
            .call((host, summary, MAX_PARALLEL_READS))
            .catch(&ctx)
            .map_err(display)?;
        let timer: Function = helpers.get("timer").map_err(display)?;
        let flush: Function = helpers.get("flush").map_err(display)?;
        let early_exit: JsValue = helpers.get("earlyExit").map_err(display)?;
        let promise: Promise = ctx
            .eval(format!(
                "(async function () {{\n'use strict';\n{source}\n}})()"
            ))
            .catch(&ctx)
            .map_err(display)?;
        loop {
            let now = Instant::now();
            if now >= wall_deadline {
                return Err("Code Mode 脚本达到运行时限".into());
            }
            if cancel.is_cancelled() || now >= deadline.get() {
                return Err("Code Mode 已停止或执行超时".into());
            }
            if promise.state() != rquickjs::promise::PromiseState::Pending {
                // Calls already issued by a script still belong to this observation.
                flush.call::<_, ()>(()).catch(&ctx).map_err(display)?;
                let result = promise.result::<JsValue>().expect("settled script");
                let value = match result {
                    Ok(value) => value,
                    Err(rquickjs::Error::Exception) => {
                        let error = ctx.catch();
                        if error == early_exit {
                            return Ok(());
                        }
                        // Pass it back through QuickJS's exception formatter for a readable error.
                        return Err(Err::<(), _>(ctx.throw(error))
                            .catch(&ctx)
                            .unwrap_err()
                            .to_string());
                    }
                    Err(error) => return Err(error.to_string()),
                };
                if let Some(value) = render(&ctx, value)? {
                    send_output(&*bridge, &value, false)?;
                }
                return Ok(());
            }
            if !ctx.execute_pending_job() {
                let wait: f64 = timer.call(()).catch(&ctx).map_err(display)?;
                if wait < 0.0 {
                    return Err("Code Mode 的 Promise 未完成，且没有剩余计时器".into());
                }
                if wait > 0.0 {
                    let waiting = Instant::now();
                    thread::sleep(Duration::from_millis(wait.ceil().min(10.0) as u64));
                    deadline.set(deadline.get() + waiting.elapsed());
                }
            }
        }
    });
    result
}

fn render<'js>(ctx: &Ctx<'js>, value: JsValue<'js>) -> Result<Option<String>, String> {
    if value.is_undefined() {
        return Ok(None);
    }
    if let Some(text) = value.as_string() {
        return text.to_string().map(Some).map_err(display);
    }
    ctx.json_stringify(value)
        .catch(ctx)
        .map_err(display)?
        .map(|s| s.to_string().map_err(display))
        .transpose()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn sandbox_cannot_open_host_modules_and_interrupts_unbounded_code() {
        let catalog = Catalog::new(Vec::new(), |_| false);
        let mut cell = Cell::launch(
            "return [typeof require, typeof process, typeof fetch, typeof std, typeof os, typeof Atomics, typeof SharedArrayBuffer];".into(),
            catalog.clone(),
            State::default(),
            Duration::from_secs(2),
            CELL_LIFETIME,
        );
        let Some(Event::Output {
            text: value,
            truncated: false,
        }) = cell.events.recv().await
        else {
            panic!("missing output");
        };
        assert_eq!(
            value,
            r#"["undefined","undefined","undefined","undefined","undefined","undefined","undefined"]"#
        );
        assert!(matches!(
            cell.events.recv().await,
            Some(Event::Finished(Ok(())))
        ));

        let mut cell = Cell::launch(
            "while (true) {}".into(),
            catalog,
            State::default(),
            Duration::from_millis(50),
            CELL_LIFETIME,
        );
        let event = tokio::time::timeout(Duration::from_secs(2), cell.events.recv())
            .await
            .unwrap();
        assert!(matches!(event, Some(Event::Finished(Err(_)))));
    }
    #[tokio::test]
    async fn wall_deadline_expires_while_waiting_for_the_host() {
        let mut cell = Cell::launch(
            "return await tools.pending({});".into(),
            Catalog::new(vec![json!({"name":"pending"})], |_| false),
            State::default(),
            Duration::from_secs(30),
            Duration::from_millis(150),
        );
        let Some(Event::Invoke { reply, .. }) = cell.events.recv().await else {
            panic!("missing host call");
        };
        let report = tokio::time::timeout(Duration::from_secs(2), cell.events.recv())
            .await
            .unwrap();
        assert!(
            matches!(report, Some(Event::Finished(Err(message))) if message.contains("运行时限"))
        );
        cell.join().await;
        assert!(reply.send(Ok("too late".into())).is_err());
    }

    #[tokio::test]
    async fn finish_cancels_and_joins_cells_waiting_for_host_replies() {
        let mut cell = Cell::launch(
            "return await tools.pending({});".into(),
            Catalog::new(vec![json!({"name":"pending"})], |_| false),
            State::default(),
            CPU_BUDGET,
            CELL_LIFETIME,
        );
        let Some(Event::Invoke { reply, .. }) = cell.events.recv().await else {
            panic!("missing host call");
        };
        let mut cells = Cells::default();
        cells.insert("cell_1".into(), cell);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), cells.finish())
                .await
                .unwrap(),
            1
        );
        assert!(reply.send(Ok("too late".into())).is_err());
    }
    #[tokio::test]
    async fn batch_cannot_dispatch_a_mutating_tool() {
        let catalog = Catalog::new(
            vec![json!({"name":"read_file"}), json!({"name":"write_file"})],
            |name| name == "read_file",
        );
        let (sender, mut events) = mpsc::channel(4);
        let mut host = Host::new(catalog, State::default(), sender);
        let mut batch = Box::pin(host.invoke_batch(vec![
            Invocation {
                name: "read_file".into(),
                arguments: "{}".into(),
            },
            Invocation {
                name: "write_file".into(),
                arguments: "{}".into(),
            },
        ]));
        let event = tokio::select! {
            unexpected = &mut batch => panic!("batch finished before dispatch: {unexpected:?}"),
            event = events.recv() => event,
        };
        let Some(Event::InvokeBatch { calls, reply }) = event else {
            panic!("missing batch dispatch");
        };
        assert_eq!(
            calls
                .iter()
                .map(|call| call.name.as_str())
                .collect::<Vec<_>>(),
            ["read_file"]
        );
        reply.send(vec![Ok("read result".into())]).unwrap();
        batch.await.unwrap();
        assert_eq!(
            host.handle(Request::NextBatchResult).await.unwrap(),
            "read result"
        );
        assert!(
            host.handle(Request::NextBatchResult)
                .await
                .unwrap_err()
                .contains("单独调用")
        );
    }

    #[tokio::test]
    async fn stopping_an_embedded_cell_discards_the_pending_read_batch() {
        let mut cell = Cell::launch(
            "return await Promise.all([tools.read_fixture({}), tools.read_fixture({})]);".into(),
            Catalog::new(vec![json!({"name":"read_fixture"})], |_| true),
            State::default(),
            CPU_BUDGET,
            CELL_LIFETIME,
        );
        let Some(Event::InvokeBatch { calls, reply }) = cell.events.recv().await else {
            panic!("missing read batch");
        };
        assert_eq!(calls.len(), 2);
        tokio::time::timeout(Duration::from_secs(2), cell.stop())
            .await
            .unwrap();
        assert!(reply.send(vec![Ok("too late".into()); 2]).is_err());
    }
    #[tokio::test]
    async fn a_settled_script_drains_reads_it_has_already_issued() {
        let mut cell = Cell::launch(
            "tools.read_fixture({}); tools.read_fixture({}); return 'done';".into(),
            Catalog::new(vec![json!({"name":"read_fixture"})], |_| true),
            State::default(),
            CPU_BUDGET,
            CELL_LIFETIME,
        );
        let Some(Event::InvokeBatch { calls, reply }) = cell.events.recv().await else {
            panic!("finished before dispatching the read batch");
        };
        assert_eq!(calls.len(), 2);
        reply.send(vec![Ok("result".into()); 2]).unwrap();
        assert!(
            matches!(cell.events.recv().await, Some(Event::Output { text, .. }) if text == "done")
        );
        assert!(matches!(
            cell.events.recv().await,
            Some(Event::Finished(Ok(())))
        ));
        cell.join().await;
    }
}
