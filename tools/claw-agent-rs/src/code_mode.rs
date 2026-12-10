use std::{
    cell::Cell as LocalCell,
    collections::{HashMap, HashSet},
    rc::Rc,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

use rquickjs::{
    CatchResultExt, Context, Ctx, Function, Object, Promise, Runtime, Value as JsValue,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

const SCRIPT_BYTES: usize = 1024 * 1024;
const VALUE_BYTES: usize = 1024 * 1024;
const STORE_BYTES: usize = 8 * VALUE_BYTES;
const STORE_KEYS: usize = 256;
const OUTPUT_BYTES: usize = 32 * 1024;
const MAX_CALLS: usize = 200;
const MAX_CELLS: usize = 8;
const CPU_BUDGET: Duration = Duration::from_secs(30);

#[derive(Clone, Default)]
pub(crate) struct State(Arc<Mutex<HashMap<String, String>>>);

impl State {
    fn set(&self, key: String, value: String) -> Result<(), String> {
        if key.len() > 256 || value.len() > VALUE_BYTES {
            return Err("Code Mode 存储键或值超过上限".into());
        }
        let mut data = self.0.lock().unwrap();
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
    ident: String,
    definition: Value,
}

impl Catalog {
    pub(crate) fn new(definitions: Vec<Value>) -> Self {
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
            entries.push(Entry { ident, definition });
        }
        Self(Arc::new(entries))
    }

    pub(crate) fn definitions(&self) -> Vec<Value> {
        let names = self
            .0
            .iter()
            .take(65)
            .map(|e| e.ident.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        let description = format!(
            "Run JavaScript with top-level await and return. Call await tools.NAME({{...}}); inspect complete input schemas using tools.tool_describe({{name:'NAME'}}) or tools.tool_search({{query:'...'}}). Results are parsed JSON or text. Each call uses the session's usual approval policy. Helpers: text(value), store(key,value), load(key), notify(value), yield_control(), exit(), setTimeout(), clearTimeout(), ALL_TOOLS. On a running cell use wait with its cell_id. Tools include {names}."
        );
        vec![
            json!({"name":"exec","description":description,"parameters":{"type":"object","properties":{
                "title":{"type":"string","minLength":1},"code":{"type":"string"},
                "yield_time_ms":{"type":"integer","minimum":0,"maximum":60000},"max_output_tokens":{"type":"integer","minimum":1,"maximum":6144}
            },"required":["title","code"],"additionalProperties":false}}),
            json!({"name":"wait","description":"Collect further output from a running Code Mode cell. Set terminate to cancel it.","parameters":{
                "type":"object","properties":{"cell_id":{"type":"string"},"yield_time_ms":{"type":"integer","minimum":0,"maximum":60000},
                "max_output_tokens":{"type":"integer","minimum":1,"maximum":6144},"terminate":{"type":"boolean"}},"required":["cell_id"],"additionalProperties":false
            }}),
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

    fn summary(&self) -> Value {
        Value::Array(self.0.iter().map(|entry| json!({"name":entry.ident,"description":entry.definition["description"]})).collect())
    }

    fn discover(&self, name: &str, input: &Value) -> Option<Result<String, String>> {
        let query = match name {
            "tool_search" => input["query"].as_str().unwrap_or("").to_lowercase(),
            "tool_describe" => input["name"].as_str().unwrap_or("").to_owned(),
            _ => return None,
        };
        let limit = input["limit"].as_u64().unwrap_or(8).clamp(1, 40) as usize;
        let tools = self.0.iter().filter(|entry| {
            let description = entry.definition["description"].as_str().unwrap_or_default();
            let original = entry.definition["name"].as_str().unwrap_or_default();
            if name == "tool_describe" {
                entry.ident == query || original == query
            } else {
                let combined = format!("{} {original} {description}", entry.ident).to_lowercase();
                query.split_whitespace().all(|token| combined.contains(token))
            }
        }).take(limit).map(|entry| json!({
            "name":entry.ident,"rawName":entry.definition["name"],"description":entry.definition["description"],
            "inputSchema":entry.definition["parameters"]
        })).collect::<Vec<_>>();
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
            Cell::launch(request.code, catalog, state, CPU_BUDGET),
            limits,
        ))
    }

    pub(crate) fn insert(&mut self, id: String, cell: Cell) {
        self.slots.insert(id, cell);
    }

    pub(crate) fn take(&mut self, id: &str) -> Option<Cell> {
        self.slots.remove(id)
    }
}

pub(crate) enum Event {
    Output {
        text: String,
        truncated: bool,
    },
    Yield,
    Invoke {
        name: String,
        arguments: String,
        reply: oneshot::Sender<Result<String, String>>,
    },
    Finished(Result<(), String>),
}

pub(crate) struct Cell {
    pub events: mpsc::Receiver<Event>,
    cancel: CancellationToken,
}

impl Drop for Cell {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

impl Cell {
    fn launch(source: String, catalog: Catalog, state: State, budget: Duration) -> Self {
        let (sender, events) = mpsc::channel(32);
        let cancel = CancellationToken::new();
        let worker_cancel = cancel.clone();
        tokio::task::spawn_blocking(move || {
            let result = execute(&source, catalog, state, &sender, &worker_cancel, budget);
            let _ = sender.blocking_send(Event::Finished(result));
        });
        Self { events, cancel }
    }
}

fn display(value: impl std::fmt::Display) -> String {
    value.to_string()
}

fn limit_text(text: &str, limit: usize) -> &str {
    &text[..text.floor_char_boundary(text.len().min(limit))]
}

fn send_output(
    sender: &mpsc::Sender<Event>,
    submitted: &LocalCell<usize>,
    already_truncated: &LocalCell<bool>,
    text: &str,
) {
    let prefix = limit_text(text, OUTPUT_BYTES.saturating_sub(submitted.get()));
    let truncated = prefix.len() < text.len() && !already_truncated.replace(true);
    if !prefix.is_empty() || truncated {
        submitted.set(submitted.get() + prefix.len());
        let _ = sender.blocking_send(Event::Output {
            text: prefix.to_owned(),
            truncated,
        });
    }
}

fn execute(
    source: &str,
    catalog: Catalog,
    state: State,
    sender: &mpsc::Sender<Event>,
    cancel: &CancellationToken,
    budget: Duration,
) -> Result<(), String> {
    let runtime = Runtime::new().map_err(display)?;
    runtime.set_memory_limit(48 * 1024 * 1024);
    runtime.set_max_stack_size(512 * 1024);
    let deadline = Rc::new(LocalCell::new(Instant::now() + budget));
    let interrupted = deadline.clone();
    let interrupt_cancel = cancel.clone();
    runtime.set_interrupt_handler(Some(Box::new(move || {
        interrupt_cancel.is_cancelled() || Instant::now() >= interrupted.get()
    })));
    let context = Context::full(&runtime).map_err(display)?;
    let clock_start = Instant::now();
    let result = context.with(|ctx| {
        let calls = LocalCell::new(0);
        let printed = Rc::new(LocalCell::new(0));
        let output_count = printed.clone();
        let truncated_output = Rc::new(LocalCell::new(false));
        let output_notice = truncated_output.clone();
        let channel = sender.clone();
        let tool_catalog = catalog.clone();
        let tool_channel = sender.clone();
        let tool_deadline = deadline.clone();
        let local = state.clone();
        let invoke = Function::new(
            ctx.clone(),
            move |name: String, arguments: String| -> String {
                let result = (|| {
                    calls.set(calls.get() + 1);
                    if calls.get() > MAX_CALLS || arguments.len() > VALUE_BYTES {
                        return Err("Code Mode 工具调用超过上限".into());
                    }
                    let args: Value = serde_json::from_str(&arguments).map_err(display)?;
                    if !args.is_object() {
                        return Err("工具参数必须是 JSON 对象".into());
                    }
                    if let Some(result) = tool_catalog.discover(&name, &args) {
                        return result;
                    }
                    let name = tool_catalog
                        .0
                        .iter()
                        .find(|entry| entry.ident == name)
                        .and_then(|entry| entry.definition["name"].as_str())
                        .ok_or("此脚本没有该工具")?
                        .to_owned();
                    let (reply, result) = oneshot::channel();
                    let waiting = Instant::now();
                    tool_channel
                        .blocking_send(Event::Invoke {
                            name,
                            arguments,
                            reply,
                        })
                        .map_err(|_| "Code Mode 已停止")?;
                    let result = result.blocking_recv().map_err(|_| "Code Mode 已停止")?;
                    tool_deadline.set(tool_deadline.get() + waiting.elapsed());
                    result.and_then(|value| {
                        if value.len() > VALUE_BYTES {
                            Err("工具结果超过 Code Mode 单次读取上限，请分页读取".into())
                        } else {
                            Ok(value)
                        }
                    })
                })();
                match result {
                    Ok(value) => json!({"ok":true,"value":value}),
                    Err(error) => json!({"ok":false,"error":error}),
                }
                .to_string()
            },
        )
        .map_err(display)?;
        let output = Function::new(ctx.clone(), move |output: String, should_yield: bool| {
            send_output(&channel, &output_count, &output_notice, &output);
            if should_yield {
                let _ = channel.blocking_send(Event::Yield);
            }
        })
        .map_err(display)?;
        let store = Function::new(ctx.clone(), move |key: String, value: String| {
            local.set(key, value).err().unwrap_or_default()
        })
        .map_err(display)?;
        let load = Function::new(ctx.clone(), move |key: String| {
            state
                .0
                .lock()
                .unwrap()
                .get(&key)
                .cloned()
                .unwrap_or_default()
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
        let summary = ctx
            .json_parse(catalog.summary().to_string())
            .map_err(display)?;
        let helpers: Object = install
            .call((invoke, output, store, load, now, summary))
            .catch(&ctx)
            .map_err(display)?;
        let timer: Function = helpers.get("timer").map_err(display)?;
        let early_exit: JsValue = helpers.get("earlyExit").map_err(display)?;
        let promise: Promise = ctx
            .eval(format!(
                "(async function () {{\n'use strict';\n{source}\n}})()"
            ))
            .catch(&ctx)
            .map_err(display)?;
        loop {
            if cancel.is_cancelled() || Instant::now() >= deadline.get() {
                return Err("Code Mode 已停止或执行超时".into());
            }
            if let Some(result) = promise.result::<JsValue>() {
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
                    send_output(sender, &printed, &truncated_output, &value);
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
        let catalog = Catalog::new(Vec::new());
        let mut cell = Cell::launch(
            "return [typeof require, typeof process, typeof fetch, typeof std, typeof os, typeof Atomics, typeof SharedArrayBuffer];".into(),
            catalog.clone(),
            State::default(),
            Duration::from_secs(2),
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
        );
        let event = tokio::time::timeout(Duration::from_secs(2), cell.events.recv())
            .await
            .unwrap();
        assert!(matches!(event, Some(Event::Finished(Err(_)))));
    }
}
