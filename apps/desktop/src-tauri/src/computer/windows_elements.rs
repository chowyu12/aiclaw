use std::{
    collections::VecDeque,
    ptr::NonNull,
    time::{Duration, Instant},
};

use aiclaw_app_server::computer::{ElementOperation, ElementTarget, WindowQuery};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use windows::{
    Win32::{
        System::{
            Com::SAFEARRAY,
            Ole::{
                SafeArrayDestroy, SafeArrayGetDim, SafeArrayGetElement, SafeArrayGetElemsize,
                SafeArrayGetLBound, SafeArrayGetUBound,
            },
        },
        UI::Accessibility::{
            IUIAutomation2, IUIAutomationElement, IUIAutomationInvokePattern,
            IUIAutomationTreeWalker, IUIAutomationValuePattern, UIA_ButtonControlTypeId,
            UIA_EditControlTypeId, UIA_HyperlinkControlTypeId, UIA_InvokePatternId,
            UIA_MenuItemControlTypeId, UIA_ValuePatternId,
        },
    },
    core::BSTR,
};

use super::{Apartment, Snapshot, Walk, automation, root_matches, target_thread, target_window};

const STALE: &str = "窗口或元素已变化，或元素编号已失效，请重新读取窗口";
const UNCERTAIN: &str = "Windows 未确认操作结果，请重新读取窗口核对";
const SNAPSHOT_LIFETIME: Duration = Duration::from_secs(120);

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct Fingerprint {
    id: Vec<i32>,
    role: i32,
    bounds: [i32; 4],
    label: [u8; 32],
    identifier: [u8; 32],
}

#[derive(Serialize, Deserialize)]
pub(super) struct Descriptor {
    fingerprint: Fingerprint,
    click: bool,
    baseline: Option<[u8; 32]>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Binding {
    pub(super) index: usize,
    pub(super) root: Vec<i32>,
    pub(super) thread: u32,
    pub(super) descriptor: Descriptor,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Command {
    pid: u32,
    window_id: u32,
    binding: Binding,
    operation: Operation,
}

#[derive(Serialize, Deserialize)]
enum Operation {
    Click,
    SetValue(String),
}

struct Entry {
    session: String,
    pid: u32,
    window_id: u32,
    token: String,
    bindings: Vec<Binding>,
    created: Instant,
}

#[derive(Default)]
pub(crate) struct Snapshots(VecDeque<Entry>);

impl Snapshots {
    pub(crate) fn remember(
        &mut self,
        session: &str,
        pid: u32,
        window_id: u32,
        mut snapshot: Snapshot,
    ) -> Result<Value, String> {
        if session.is_empty() {
            return Ok(snapshot.state);
        }
        self.0.retain(|entry| {
            entry.session != session && entry.created.elapsed() < SNAPSHOT_LIFETIME
        });
        if snapshot.bindings.is_empty() {
            return Ok(snapshot.state);
        }
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|_| "无法生成 Windows 窗口快照编号")?;
        let token = hex::encode(nonce);
        if let Some(rows) = snapshot.state["elements"].as_array_mut() {
            for row in rows {
                if let Some(binding) = snapshot
                    .bindings
                    .iter()
                    .find(|binding| row["element_index"] == binding.index)
                {
                    row["element_token"] = json!(format!("{token}:{}", binding.index));
                    row["can_click"] = json!(binding.descriptor.click);
                    row["can_set_value"] = json!(binding.descriptor.baseline.is_some());
                }
            }
        }
        snapshot.state["snapshot_id"] = json!(token);
        if self.0.len() >= 12 {
            self.0.pop_front();
        }
        self.0.push_back(Entry {
            session: session.into(),
            pid,
            window_id,
            token,
            bindings: snapshot.bindings,
            created: Instant::now(),
        });
        Ok(snapshot.state)
    }

    pub(crate) fn take(
        &mut self,
        session: &str,
        target: ElementTarget,
        operation: ElementOperation,
    ) -> Result<Command, String> {
        self.0
            .retain(|entry| entry.created.elapsed() < SNAPSHOT_LIFETIME);
        let (id, index) = target.token.split_once(':').ok_or(STALE)?;
        let index = index.parse::<usize>().map_err(|_| STALE)?;
        let position = self
            .0
            .iter()
            .position(|entry| {
                entry.session == session
                    && entry.token == id
                    && entry.pid == target.pid
                    && entry.window_id == target.window_id
            })
            .ok_or(STALE)?;
        // A snapshot permits one attempted operation, including a worker that times out.
        let entry = self.0.remove(position).ok_or(STALE)?;
        let binding = entry
            .bindings
            .into_iter()
            .find(|binding| binding.index == index)
            .ok_or(STALE)?;
        let operation = match operation {
            ElementOperation::Click if binding.descriptor.click => Operation::Click,
            ElementOperation::SetValue(value) if binding.descriptor.baseline.is_some() => {
                Operation::SetValue(value)
            }
            _ => return Err("当前元素不支持此操作".into()),
        };
        Ok(Command {
            pid: target.pid,
            window_id: target.window_id,
            binding,
            operation,
        })
    }
}

struct RuntimeArray(NonNull<SAFEARRAY>);

impl Drop for RuntimeArray {
    fn drop(&mut self) {
        let _ = unsafe { SafeArrayDestroy(self.0.as_ptr()) };
    }
}

pub(super) fn runtime_id(node: &IUIAutomationElement) -> Option<Vec<i32>> {
    let array = RuntimeArray(NonNull::new(unsafe { node.GetRuntimeId() }.ok()?)?);
    let raw = array.0.as_ptr();
    if unsafe { SafeArrayGetDim(raw) } != 1
        || unsafe { SafeArrayGetElemsize(raw) } != size_of::<i32>() as u32
    {
        return None;
    }
    let first = unsafe { SafeArrayGetLBound(raw, 1) }.ok()?;
    let last = unsafe { SafeArrayGetUBound(raw, 1) }.ok()?;
    if !(0..32).contains(&last.checked_sub(first)?) {
        return None;
    }
    (first..=last)
        .map(|index| {
            let mut value = 0_i32;
            unsafe { SafeArrayGetElement(raw, &index, (&mut value as *mut i32).cast()) }.ok()?;
            Some(value)
        })
        .collect()
}

fn digest(value: &BSTR) -> Option<[u8; 32]> {
    let units: &[u16] = value;
    if units.len() > 8192 {
        return None;
    }
    let mut hash = Sha256::new();
    for unit in units {
        hash.update(unit.to_le_bytes());
    }
    Some(hash.finalize().into())
}

fn value_pattern(node: &IUIAutomationElement) -> Option<IUIAutomationValuePattern> {
    unsafe { node.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId) }.ok()
}

fn invoke_pattern(node: &IUIAutomationElement) -> Option<IUIAutomationInvokePattern> {
    unsafe { node.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId) }.ok()
}

fn enabled(node: &IUIAutomationElement) -> bool {
    unsafe { node.CurrentIsEnabled() }.is_ok_and(|value| value.as_bool())
        && unsafe { node.CurrentIsPassword() }.is_ok_and(|value| !value.as_bool())
        && unsafe { node.CurrentIsOffscreen() }.is_ok_and(|value| !value.as_bool())
}

fn fingerprint(node: &IUIAutomationElement, role: i32) -> Option<Fingerprint> {
    let rect = unsafe { node.CurrentBoundingRectangle() }.ok()?;
    if rect.right <= rect.left || rect.bottom <= rect.top {
        return None;
    }
    Some(Fingerprint {
        id: runtime_id(node)?,
        role,
        bounds: [rect.left, rect.top, rect.right, rect.bottom],
        label: digest(&unsafe { node.CurrentName() }.ok()?)?,
        identifier: digest(&unsafe { node.CurrentAutomationId() }.ok()?)?,
    })
}

pub(super) fn describe(node: &IUIAutomationElement) -> Option<Descriptor> {
    let role = unsafe { node.CurrentControlType() }.ok()?;
    let can_click = [
        UIA_ButtonControlTypeId,
        UIA_HyperlinkControlTypeId,
        UIA_MenuItemControlTypeId,
    ]
    .contains(&role);
    if (!can_click && role != UIA_EditControlTypeId) || !enabled(node) {
        return None;
    }
    let click = can_click && invoke_pattern(node).is_some();
    let baseline = (role == UIA_EditControlTypeId)
        .then(|| {
            let pattern = value_pattern(node)?;
            if unsafe { pattern.CurrentIsReadOnly() }.ok()?.as_bool() {
                return None;
            }
            digest(&unsafe { pattern.CurrentValue() }.ok()?)
        })
        .flatten();
    if !click && baseline.is_none() {
        return None;
    }
    Some(Descriptor {
        fingerprint: fingerprint(node, role.0)?,
        click,
        baseline,
    })
}

fn still_in_tree(
    automation: &IUIAutomation2,
    walker: &IUIAutomationTreeWalker,
    node: &IUIAutomationElement,
    root: &IUIAutomationElement,
    pid: u32,
    deadline: Instant,
) -> bool {
    let mut ancestor = node.clone();
    for _ in 0..32 {
        if Instant::now() >= deadline
            || unsafe { ancestor.CurrentProcessId() }.ok() != Some(pid as i32)
        {
            return false;
        }
        if unsafe { automation.CompareElements(&ancestor, root) }.is_ok_and(|same| same.as_bool()) {
            return true;
        }
        let Ok(parent) = (unsafe { walker.GetParentElement(&ancestor) }) else {
            return false;
        };
        ancestor = parent;
    }
    false
}

pub(super) fn execute(parent: u32, request: Command) -> Result<Value, &'static str> {
    if let Operation::SetValue(value) = &request.operation
        && (value.chars().count() > 2048
            || value.len() > 8192
            || value
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t')))
    {
        return Err("文本替换参数无效");
    }
    let (window, thread) = target_window(parent, request.pid, request.window_id)?;
    if thread != request.binding.thread {
        return Err(STALE);
    }
    let _apartment = Apartment::enter()?;
    let automation = automation(250)?;
    let root = unsafe { automation.ElementFromHandle(window) }.map_err(|_| STALE)?;
    if !root_matches(&root, window, request.pid)
        || runtime_id(&root).as_ref() != Some(&request.binding.root)
    {
        return Err(STALE);
    }
    let query = WindowQuery {
        pid: request.pid,
        window_id: request.window_id,
        query: None,
        max_elements: 250,
        max_depth: 30,
        timeout_ms: 4000,
        include_screenshot: false,
        include_accessibility_tree: true,
        max_dimension: 1280,
    };
    let deadline = Instant::now() + Duration::from_secs(4);
    let walker = unsafe { automation.ControlViewWalker() }.map_err(|_| STALE)?;
    let saved = request.binding.descriptor;
    let mut walk = Walk::new(&query, &walker, deadline, Some(&saved.fingerprint.id));
    walk.read(root.clone(), window);
    let [node] = walk.found.as_slice() else {
        return Err(STALE);
    };
    let prepare = || {
        let live_role = unsafe { node.CurrentControlType() }.map_err(|_| STALE)?.0;
        let live = fingerprint(node, live_role).ok_or(STALE)?;
        if !enabled(node)
            || live != saved.fingerprint
            || target_thread(window, request.pid) != Some(thread)
            || !still_in_tree(&automation, &walker, node, &root, request.pid, deadline)
        {
            return Err(STALE);
        }
        Ok(())
    };
    match request.operation {
        Operation::Click if saved.click => {
            let invoke = invoke_pattern(node).ok_or("该元素没有可用的点击动作")?;
            prepare()?;
            if Instant::now() >= deadline || target_thread(window, request.pid) != Some(thread) {
                return Err(STALE);
            }
            unsafe { invoke.Invoke() }.map_err(|_| UNCERTAIN)?;
            Ok(json!({"dispatched":true,"message":"点击已交给目标应用，请重新读取窗口核对结果"}))
        }
        Operation::SetValue(value) if saved.baseline.is_some() => {
            let pattern = value_pattern(node).ok_or("该元素不是可编辑的普通文本字段")?;
            if unsafe { pattern.CurrentIsReadOnly() }
                .map_err(|_| STALE)?
                .as_bool()
            {
                return Err("当前文本字段不可编辑");
            }
            prepare()?;
            let current = unsafe { pattern.CurrentValue() }.map_err(|_| STALE)?;
            if digest(&current) != saved.baseline {
                return Err("字段内容已变化，请重新读取后再填写");
            }
            if Instant::now() >= deadline || target_thread(window, request.pid) != Some(thread) {
                return Err(STALE);
            }
            let text = BSTR::from(value.as_str());
            unsafe { pattern.SetValue(&text) }.map_err(|_| UNCERTAIN)?;
            let verified = unsafe { pattern.CurrentValue() }.is_ok_and(|actual| actual == text)
                && target_thread(window, request.pid) == Some(thread);
            Ok(json!({"dispatched":true,"verified":verified}))
        }
        _ => Err("当前元素不支持此操作"),
    }
}
