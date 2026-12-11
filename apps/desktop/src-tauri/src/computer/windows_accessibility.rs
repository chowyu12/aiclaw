use std::{
    ffi::OsStr,
    io::Read,
    path::Path,
    time::{Duration, Instant},
};

use aiclaw_app_server::computer::WindowQuery;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use windows::{
    Win32::{
        Foundation::{E_POINTER, HWND},
        System::Com::{
            CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
            CoUninitialize,
        },
        UI::{
            Accessibility::{
                CUIAutomation8, IUIAutomation2, IUIAutomationElement, IUIAutomationTreeWalker,
                IUIAutomationValuePattern, UIA_ValuePatternId,
            },
            WindowsAndMessaging::{GA_ROOT, GetAncestor},
        },
    },
    core::Result as WindowsResult,
};

use super::{target_thread, target_window, worker};

#[path = "windows_elements.rs"]
mod elements;
use super::element_snapshots::{Bound, Command};
pub(super) type Snapshots = super::element_snapshots::Snapshots<elements::Binding>;
pub(super) type Snapshot = super::element_snapshots::Snapshot<elements::Binding>;

const WORKER: &str = "--aiclaw-windows-accessibility-worker";
const MAX_REQUEST: u64 = 24 * 1024;
const MAX_RESPONSE: u64 = 2 * 1024 * 1024;
const MAX_FIELD_CHARS: usize = 512;

#[derive(Serialize, Deserialize)]
enum Request<Q> {
    Read(Q),
    Apply(Command<elements::Binding>),
}

pub(super) async fn read(program: &Path, query: &WindowQuery) -> Result<Snapshot, String> {
    let budget = Duration::from_millis(query.timeout_ms.clamp(100, 4000) + 1800);
    exchange(program, &Request::Read(query), budget).await
}

pub(super) async fn apply(
    program: &Path,
    command: Command<elements::Binding>,
) -> Result<Value, String> {
    exchange::<Value, WindowQuery>(program, &Request::Apply(command), Duration::from_secs(7))
        .await
        .map_err(|error| {
            if error.contains("超时") || error.contains("进程未正常结束") {
                format!("{error}。操作结果待核对，请重新读取窗口。")
            } else {
                error
            }
        })
}

async fn exchange<T: serde::de::DeserializeOwned, Q: Serialize>(
    program: &Path,
    request: &Request<Q>,
    budget: Duration,
) -> Result<T, String> {
    let payload = serde_json::to_vec(request).map_err(|_| "无法准备 Windows 辅助功能参数")?;
    let bytes = worker::exchange(
        program,
        &[WORKER.to_owned(), std::process::id().to_string()],
        Some(&payload),
        MAX_RESPONSE,
        budget,
    )
    .await?;
    serde_json::from_slice(&bytes).map_err(|_| "辅助功能进程返回了无效的数据".into())
}

pub(super) fn accessibility_worker_command() -> Option<i32> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() != Some(OsStr::new(WORKER)) {
        return None;
    }
    let parent = args.next().and_then(|arg| arg.to_str()?.parse().ok());
    let result = match parent {
        Some(parent) if args.next().is_none() => read_request().and_then(|request| match request {
            Request::Read(query) => snapshot(parent, query).and_then(|snapshot| {
                serde_json::to_vec(&snapshot).map_err(|_| "无法编码 Windows 辅助功能树")
            }),
            Request::Apply(command) => elements::execute(parent, command).and_then(|result| {
                serde_json::to_vec(&result).map_err(|_| "无法编码 Windows 元素操作结果")
            }),
        }),
        _ => Err("Windows 窗口读取参数无效"),
    };
    Some(worker::reply(result))
}

fn read_request() -> Result<Request<WindowQuery>, &'static str> {
    let invalid = "Windows 窗口读取参数无效";
    let mut input = Vec::new();
    std::io::stdin()
        .take(MAX_REQUEST + 1)
        .read_to_end(&mut input)
        .map_err(|_| invalid)?;
    if input.len() as u64 > MAX_REQUEST {
        return Err(invalid);
    }
    let request: Request<WindowQuery> = serde_json::from_slice(&input).map_err(|_| invalid)?;
    if let Request::Read(query) = &request
        && (!query.include_accessibility_tree
            || !(1..=250).contains(&query.max_elements)
            || !(1..=30).contains(&query.max_depth)
            || !(100..=4000).contains(&query.timeout_ms)
            || query
                .query
                .as_ref()
                .is_some_and(|query| query.chars().count() > 200))
    {
        return Err(invalid);
    }
    Ok(request)
}

struct Apartment;

impl Apartment {
    fn enter() -> Result<Self, &'static str> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) }
            .ok()
            .map_err(|_| "无法启动 Windows 辅助功能接口")?;
        Ok(Self)
    }
}

impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

fn automation(timeout: u32) -> Result<IUIAutomation2, &'static str> {
    let automation: IUIAutomation2 =
        unsafe { CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER) }
            .map_err(|_| "Windows 未提供 UI Automation 服务")?;
    unsafe {
        automation
            .SetConnectionTimeout(timeout)
            .and_then(|_| automation.SetTransactionTimeout(timeout))
            .and_then(|_| automation.SetAutoSetFocus(false))
    }
    .map_err(|_| "无法设置 Windows 辅助功能读取时限")?;
    Ok(automation)
}

fn snapshot(parent: u32, query: WindowQuery) -> Result<Snapshot, &'static str> {
    let (window, thread) = target_window(parent, query.pid, query.window_id)?;
    let _apartment = Apartment::enter()?;
    let automation = automation((query.timeout_ms as u32).min(250))?;
    let deadline = Instant::now() + Duration::from_millis(query.timeout_ms);
    let unavailable = "Windows 辅助功能窗口已变化或不可读取，请重新列出窗口";
    let root = unsafe { automation.ElementFromHandle(window) }.map_err(|_| unavailable)?;
    if !root_matches(&root, window, query.pid) {
        return Err(unavailable);
    }
    let walker =
        unsafe { automation.ControlViewWalker() }.map_err(|_| "Windows 未提供可读取的控件树")?;
    let mut walk = Walk::new(&query, &walker, deadline, None);
    walk.read(root.clone(), window);
    if walk.rows.is_empty()
        || target_thread(window, query.pid) != Some(thread)
        || !root_matches(&root, window, query.pid)
    {
        return Err(unavailable);
    }
    let visited = walk.visited;
    let truncated = walk.truncated;
    let root_id = elements::runtime_id(&root);
    let (rows, bindings) = walk.projection(root_id.as_deref(), thread);
    Ok(Snapshot {
        state: json!({
            "pid":query.pid,"window_id":query.window_id,"elements":rows,
            "nodes_visited":visited,"truncated":truncated
        }),
        bindings,
    })
}

fn root_matches(root: &IUIAutomationElement, window: HWND, pid: u32) -> bool {
    unsafe { root.CurrentProcessId() }.ok() == Some(pid as i32)
        && unsafe { root.CurrentNativeWindowHandle() }.ok() == Some(window)
}

struct Row {
    parent: Option<usize>,
    matched: bool,
    data: Value,
    binding: Option<elements::Descriptor>,
}

struct Walk<'a> {
    query: &'a WindowQuery,
    walker: &'a IUIAutomationTreeWalker,
    deadline: Instant,
    terms: Vec<String>,
    visited: usize,
    truncated: bool,
    rows: Vec<Row>,
    find: Option<&'a [i32]>,
    found: Vec<IUIAutomationElement>,
}

impl<'a> Walk<'a> {
    fn new(
        query: &'a WindowQuery,
        walker: &'a IUIAutomationTreeWalker,
        deadline: Instant,
        find: Option<&'a [i32]>,
    ) -> Self {
        let terms = query
            .query
            .as_deref()
            .unwrap_or("")
            .split('|')
            .map(str::trim)
            .filter(|term| !term.is_empty())
            .map(str::to_lowercase)
            .collect();
        Self {
            query,
            walker,
            deadline,
            terms,
            visited: 0,
            truncated: false,
            rows: Vec::new(),
            find,
            found: Vec::new(),
        }
    }

    fn read(&mut self, root: IUIAutomationElement, window: HWND) {
        let mut pending = vec![(root, 0, None)];
        while let Some((node, depth, parent)) = pending.pop() {
            if self.visited == self.query.max_elements || Instant::now() >= self.deadline {
                self.truncated = true;
                break;
            }
            self.visited += 1;
            if depth != 0
                && let Some(sibling) =
                    self.adjacent(unsafe { self.walker.GetNextSiblingElement(&node) })
            {
                pending.push((sibling, depth, parent));
            }
            if unsafe { node.CurrentProcessId() }.ok() != Some(self.query.pid as i32) {
                self.truncated = true;
                continue;
            }
            if let Ok(handle) = unsafe { node.CurrentNativeWindowHandle() }
                && !handle.is_invalid()
                && unsafe { GetAncestor(handle, GA_ROOT) } != window
            {
                self.truncated = true;
                continue;
            }
            // A provider that cannot identify a password control is not trusted with its text.
            let restricted =
                !unsafe { node.CurrentIsPassword() }.is_ok_and(|value| !value.as_bool());
            let visible = depth == 0
                || unsafe { node.CurrentIsOffscreen() }.is_ok_and(|value| !value.as_bool());
            let parent = if let Some(find) = self.find {
                if visible && !restricted && elements::runtime_id(&node).as_deref() == Some(find) {
                    self.found.push(node.clone());
                }
                parent
            } else if visible {
                Some(self.push_row(&node, depth, parent, restricted))
            } else {
                parent
            };
            if restricted {
                continue;
            }
            if depth == self.query.max_depth {
                self.truncated = true;
            } else if let Some(child) =
                self.adjacent(unsafe { self.walker.GetFirstChildElement(&node) })
            {
                pending.push((child, depth + 1, parent));
            }
        }
    }

    fn adjacent(
        &mut self,
        result: WindowsResult<IUIAutomationElement>,
    ) -> Option<IUIAutomationElement> {
        match result {
            Ok(element) => Some(element),
            // A successful native call with no adjacent element yields a null interface.
            Err(error) if error.code() == E_POINTER => None,
            Err(_) => {
                self.truncated = true;
                None
            }
        }
    }

    fn push_row(
        &mut self,
        node: &IUIAutomationElement,
        depth: usize,
        parent: Option<usize>,
        restricted: bool,
    ) -> usize {
        let role = clipped(unsafe { node.CurrentLocalizedControlType() }.ok());
        let control_type = unsafe { node.CurrentControlType() }.ok().map(|kind| kind.0);
        let (label, identifier, value) = if restricted {
            (String::new(), String::new(), String::new())
        } else {
            let label = clipped(unsafe { node.CurrentName() }.ok());
            let identifier = clipped(unsafe { node.CurrentAutomationId() }.ok());
            let value = clipped(
                unsafe {
                    node.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)
                }
                .ok()
                .and_then(|pattern| unsafe { pattern.CurrentValue() }.ok()),
            );
            (label, identifier, value)
        };
        let frame = unsafe { node.CurrentBoundingRectangle() }.ok().map(|rect| {
            json!({
                "x":rect.left,"y":rect.top,
                "width":rect.right.saturating_sub(rect.left).max(0),
                "height":rect.bottom.saturating_sub(rect.top).max(0)
            })
        });
        let matched = self.terms.is_empty()
            || [&role, &label, &identifier, &value].iter().any(|field| {
                let field = field.to_lowercase();
                self.terms.iter().any(|term| field.contains(term))
            });
        let index = self.rows.len();
        self.rows.push(Row {
            parent,
            matched,
            binding: (!restricted && depth > 0)
                .then(|| elements::describe(node))
                .flatten(),
            data: json!({
                "element_index":index + 1,"parent_index":parent.map(|index| index + 1),
                "depth":depth,"role":role,"control_type":control_type,
                "label":label,"identifier":identifier,"value":value,"frame":frame
            }),
        });
        index
    }

    fn projection(
        self,
        root_id: Option<&[i32]>,
        thread: u32,
    ) -> (Vec<Value>, Vec<Bound<elements::Binding>>) {
        let mut included: Vec<bool> = self.rows.iter().map(|row| row.matched).collect();
        for (index, row) in self.rows.iter().enumerate().rev() {
            if included[index]
                && let Some(parent) = row.parent
            {
                included[parent] = true;
            }
        }
        let mut rows = Vec::new();
        let mut bindings = Vec::new();
        for (index, (row, include)) in self.rows.into_iter().zip(included).enumerate() {
            if !include {
                continue;
            }
            if let (Some(descriptor), Some(root_id)) = (row.binding, root_id) {
                bindings.push(Bound {
                    index: index + 1,
                    click: descriptor.click,
                    edit: descriptor.baseline.is_some(),
                    data: elements::Binding {
                        descriptor,
                        root: root_id.to_vec(),
                        thread,
                    },
                });
            }
            rows.push(row.data);
        }
        (rows, bindings)
    }
}

fn clipped(value: Option<windows::core::BSTR>) -> String {
    value
        .map(|value| {
            value
                .to_string()
                .chars()
                .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
                .take(MAX_FIELD_CHARS)
                .collect()
        })
        .unwrap_or_default()
}
