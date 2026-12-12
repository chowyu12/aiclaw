use std::{
    collections::HashSet,
    time::{Duration, Instant},
};

use aiclaw_app_server::computer::InputTarget;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use zbus::blocking::{Connection, Proxy};

use super::super::element_snapshots::{Command, Operation};
use super::{
    ACCESSIBLE, Bounds, Object, PASSWORD_ROLE, STATE_DEFUNCT, STATE_SHOWING, STATE_VISIBLE, Scope,
    TEXT, Target, UNKNOWN_ROLE, extents, interfaces, proxy, state,
};

const ACTION: &str = "org.a11y.atspi.Action";
const EDITABLE_TEXT: &str = "org.a11y.atspi.EditableText";
const STATE_EDITABLE: u32 = 7;
const STATE_ENABLED: u32 = 8;
const STATE_FOCUSED: u32 = 12;
const STATE_SENSITIVE: u32 = 24;
const STATE_SINGLE_LINE: u32 = 26;
const STALE: &str = "X11 窗口或元素已变化，请重新读取窗口";
const UNCERTAIN: &str = "Linux 应用未确认操作结果，请重新读取窗口核对";
const FOCUS: &str = "没有唯一可验证的普通文字焦点，请先选择目标输入框";
const PARTIAL_TEXT: &str = "文字可能已部分输入，请重新读取文字控件后再继续";

#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct Fingerprint {
    role: u32,
    frame: Bounds,
    label: [u8; 32],
    identifier: [u8; 32],
}

#[derive(Serialize, Deserialize)]
pub(super) struct Descriptor {
    node: Object,
    fingerprint: Fingerprint,
    click: Option<i32>,
    baseline: Option<[u8; 32]>,
}

impl Descriptor {
    pub(super) fn can_click(&self) -> bool {
        self.click.is_some()
    }

    pub(super) fn can_edit(&self) -> bool {
        self.baseline.is_some()
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Binding {
    bus_id: String,
    root: Object,
    target: Target,
    descriptor: Descriptor,
}

impl Binding {
    pub(super) fn new(bus_id: &str, root: Object, target: Target, descriptor: Descriptor) -> Self {
        Self {
            bus_id: bus_id.into(),
            root,
            target,
            descriptor,
        }
    }
}

fn digest(value: &str) -> [u8; 32] {
    Sha256::digest(value.as_bytes()).into()
}

fn fingerprint(accessible: &Proxy<'_>, role: u32, frame: Bounds) -> Option<Fingerprint> {
    if frame.2 <= 0 || frame.3 <= 0 {
        return None;
    }
    let label: String = accessible.get_property("Name").ok()?;
    let identifier: String = accessible.get_property("AccessibleId").unwrap_or_default();
    Some(Fingerprint {
        role,
        frame,
        label: digest(&label),
        identifier: digest(&identifier),
    })
}

fn full_text(bus: &Connection, node: &Object, supported: &[String]) -> Option<String> {
    if !supports(supported, TEXT) {
        return None;
    }
    let text = proxy(bus, node, TEXT)?;
    let count: i32 = text.get_property("CharacterCount").ok()?;
    if !(0..=8192).contains(&count) {
        return None;
    }
    if count == 0 {
        return Some(String::new());
    }
    let value: String = text.call("GetText", &(0_i32, count)).ok()?;
    (value.chars().count() == count as usize).then_some(value)
}

fn supports(interfaces: &[String], name: &str) -> bool {
    interfaces.iter().any(|interface| interface == name)
}

fn available(states: &[u32]) -> bool {
    !state(states, STATE_DEFUNCT)
        && state(states, STATE_SHOWING)
        && state(states, STATE_VISIBLE)
        && state(states, STATE_ENABLED)
        && state(states, STATE_SENSITIVE)
}

fn click_index(action: &Proxy<'_>) -> Option<i32> {
    let count: i32 = action.get_property("NActions").ok()?;
    if !(1..=12).contains(&count) {
        return None;
    }
    let mut match_index = None;
    for index in 0..count {
        let name: String = action.call("GetName", &(index,)).ok()?;
        if matches!(name.as_str(), "click" | "press" | "activate")
            && match_index.replace(index).is_some()
        {
            return None;
        }
    }
    match_index
}

pub(super) fn describe(
    bus: &Connection,
    node: &Object,
    accessible: &Proxy<'_>,
    states: &[u32],
    interfaces: &[String],
    frame: Option<Bounds>,
    role_id: u32,
    role: &str,
) -> Option<Descriptor> {
    if matches!(role_id, 0 | PASSWORD_ROLE | UNKNOWN_ROLE) || !available(states) {
        return None;
    }
    let click = if matches!(
        role,
        "push button" | "button" | "link" | "menu item" | "check box" | "toggle button"
    ) && supports(interfaces, ACTION)
    {
        proxy(bus, node, ACTION).and_then(|action| click_index(&action))
    } else {
        None
    };
    let baseline = if matches!(role, "text" | "entry")
        && state(states, STATE_EDITABLE)
        && supports(interfaces, EDITABLE_TEXT)
    {
        full_text(bus, node, interfaces).map(|value| digest(&value))
    } else {
        None
    };
    if click.is_none() && baseline.is_none() {
        return None;
    }
    Some(Descriptor {
        node: node.clone(),
        fingerprint: fingerprint(accessible, role_id, frame?)?,
        click,
        baseline,
    })
}

fn is_descendant(bus: &Connection, root: &Object, node: &Object, deadline: Instant) -> bool {
    let mut current = node.clone();
    for depth in 0..32 {
        if current.0 != root.0 || Instant::now() >= deadline {
            return false;
        }
        if &current == root {
            return depth > 0;
        }
        let Some(accessible) = proxy(bus, &current, ACCESSIBLE) else {
            return false;
        };
        let role: u32 = accessible.call("GetRole", &()).unwrap_or(0);
        if matches!(role, 0 | PASSWORD_ROLE | UNKNOWN_ROLE) {
            return false;
        }
        let Ok(parent) = accessible.get_property::<Object>("Parent") else {
            return false;
        };
        drop(accessible);
        current = parent;
    }
    false
}

fn focused_node(
    bus: &Connection,
    root: &Object,
    deadline: Instant,
) -> Result<Object, &'static str> {
    let mut pending = vec![(root.clone(), 0)];
    let mut seen = HashSet::new();
    let mut matched = None;
    while let Some((node, depth)) = pending.pop() {
        if node.0 != root.0
            || node.1.as_str() == "/org/a11y/atspi/null"
            || !seen.insert(node.1.clone())
        {
            continue;
        }
        if seen.len() > 250 || depth > 30 || Instant::now() >= deadline {
            return Err(FOCUS);
        }
        let accessible = proxy(bus, &node, ACCESSIBLE).ok_or(FOCUS)?;
        let states: Vec<u32> = accessible.call("GetState", &()).map_err(|_| FOCUS)?;
        if state(&states, STATE_DEFUNCT) {
            continue;
        }
        let role: u32 = accessible.call("GetRole", &()).map_err(|_| FOCUS)?;
        if depth > 0 && matches!(role, 0 | PASSWORD_ROLE | UNKNOWN_ROLE) {
            continue;
        }
        if state(&states, STATE_FOCUSED) && state(&states, STATE_EDITABLE) && available(&states) {
            let supported = interfaces(&accessible);
            if !supports(&supported, TEXT)
                || !supports(&supported, EDITABLE_TEXT)
                || matched.replace(node.clone()).is_some()
            {
                return Err(FOCUS);
            }
        }
        let children: Vec<Object> = accessible.call("GetChildren", &()).map_err(|_| FOCUS)?;
        if children.len() + pending.len() > 250 {
            return Err(FOCUS);
        }
        pending.extend(children.into_iter().rev().map(|child| (child, depth + 1)));
    }
    matched.ok_or(FOCUS)
}

fn selection(text: &Proxy<'_>) -> Result<(i32, i32), &'static str> {
    let count: i32 = text.call("GetNSelections", &()).map_err(|_| FOCUS)?;
    match count {
        0 => {
            let caret = text.get_property("CaretOffset").map_err(|_| FOCUS)?;
            Ok((caret, caret))
        }
        1 => text.call("GetSelection", &(0_i32,)).map_err(|_| FOCUS),
        _ => Err("不支持向多个文字选区输入"),
    }
}

fn char_offset(text: &str, index: i32) -> Option<usize> {
    let index = usize::try_from(index).ok()?;
    text.char_indices()
        .map(|(offset, _)| offset)
        .chain(std::iter::once(text.len()))
        .nth(index)
}

pub(super) fn type_text(
    parent: u32,
    address: InputTarget,
    value: &str,
) -> Result<Value, &'static str> {
    let scope = Scope::open(parent, address.pid, address.window_id)?;
    let deadline = Instant::now() + Duration::from_secs(4);
    let root = scope.resolve(deadline)?;
    super::super::input::activate_for_text(&scope.x11, scope.root, address)
        .map_err(|_| "X11 目标窗口未取得前台焦点，请先切换到目标窗口")?;
    let bus = &scope.bus;
    let node = focused_node(bus, &root, deadline)?;
    let accessible = proxy(bus, &node, ACCESSIBLE).ok_or(FOCUS)?;
    let supported = interfaces(&accessible);
    let text = proxy(bus, &node, TEXT).ok_or(FOCUS)?;
    let editable = proxy(bus, &node, EDITABLE_TEXT).ok_or(FOCUS)?;
    let original = full_text(bus, &node, &supported).ok_or(FOCUS)?;
    let (start, end) = selection(&text)?;
    let suffix_offset = char_offset(&original, end).ok_or(FOCUS)?;
    let prefix_offset = char_offset(&original, start)
        .filter(|offset| *offset <= suffix_offset)
        .ok_or(FOCUS)?;
    let prefix = &original[..prefix_offset];
    let suffix = &original[suffix_offset..];
    let expected = format!("{prefix}{value}{suffix}");
    if expected.chars().count() > 8192 {
        return Err("编辑后的文本超过 8192 个 Unicode 字符");
    }
    let verified_focus = || -> bool {
        Instant::now() < deadline
            && scope.matches(&root)
            && super::super::input::window_has_focus(&scope.x11, scope.root, address)
            && is_descendant(bus, &root, &node, deadline)
            && accessible
                .call::<_, _, u32>("GetRole", &())
                .is_ok_and(|role| !matches!(role, 0 | PASSWORD_ROLE | UNKNOWN_ROLE))
            && accessible
                .call::<_, _, Vec<u32>>("GetState", &())
                .is_ok_and(|states| {
                    available(&states)
                        && state(&states, STATE_FOCUSED)
                        && state(&states, STATE_EDITABLE)
                })
    };
    let states: Vec<u32> = accessible.call("GetState", &()).map_err(|_| FOCUS)?;
    if selection(&text)? != (start, end)
        || full_text(bus, &node, &supported).as_ref() != Some(&original)
        || !verified_focus()
    {
        return Err(FOCUS);
    }
    let accepted: bool = if start < end && state(&states, STATE_SINGLE_LINE) {
        // Replace a plain field in one request, avoiding a partially deleted selection.
        editable
            .call("SetTextContents", &(expected.as_str(),))
            .map_err(|_| PARTIAL_TEXT)?
    } else {
        if start < end {
            let deleted: bool = editable
                .call("DeleteText", &(start, end))
                .map_err(|_| PARTIAL_TEXT)?;
            let remaining = format!("{prefix}{suffix}");
            if !deleted
                || full_text(bus, &node, &supported).as_ref() != Some(&remaining)
                || !verified_focus()
            {
                return Err(PARTIAL_TEXT);
            }
        }
        // AT-SPI offsets count characters, and InsertText's length counts UTF-8 bytes.
        editable
            .call("InsertText", &(start, value, value.len() as i32))
            .map_err(|_| PARTIAL_TEXT)?
    };
    if !accepted || full_text(bus, &node, &supported).as_ref() != Some(&expected) {
        return Err(PARTIAL_TEXT);
    }
    let caret = start + value.chars().count() as i32;
    let caret_verified = verified_focus()
        && text
            .call::<_, _, bool>("SetCaretOffset", &(caret,))
            .unwrap_or(false);
    Ok(json!({
        "pid":address.pid,"window_id":address.window_id,"dispatched":true,"verified":true,
        "caret_verified":caret_verified,
        "message":"目标控件已写入文字并读回核对"
    }))
}

pub(super) fn execute(parent: u32, command: Command<Binding>) -> Result<Value, &'static str> {
    if let Operation::SetValue(value) = &command.operation
        && (value.chars().count() > 2048
            || value.len() > 8192
            || value
                .chars()
                .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\t')))
    {
        return Err("文本替换参数无效");
    }
    let scope = Scope::open(parent, command.pid, command.window_id)?;
    let deadline = Instant::now() + Duration::from_secs(4);
    let root = scope.resolve(deadline)?;
    if root != command.binding.root
        || scope.target != command.binding.target
        || scope.bus.server_guid() != command.binding.bus_id
    {
        return Err(STALE);
    }
    let saved = command.binding.descriptor;
    let node = &saved.node;
    let bus = &scope.bus;
    if !is_descendant(bus, &root, node, deadline) {
        return Err(STALE);
    }
    let accessible = proxy(bus, node, ACCESSIBLE).ok_or(STALE)?;
    let states: Vec<u32> = accessible.call("GetState", &()).map_err(|_| STALE)?;
    let role: u32 = accessible.call("GetRole", &()).map_err(|_| STALE)?;
    let role_name: String = accessible.call("GetRoleName", &()).map_err(|_| STALE)?;
    let live = describe(
        bus,
        node,
        &accessible,
        &states,
        &interfaces(&accessible),
        extents(bus, node),
        role,
        &role_name,
    )
    .ok_or(STALE)?;
    if live.fingerprint != saved.fingerprint || !scope.matches(&root) || Instant::now() >= deadline
    {
        return Err(STALE);
    }
    match command.operation {
        Operation::Click if saved.click.is_some() && live.click == saved.click => {
            let action = proxy(bus, node, ACTION).ok_or(STALE)?;
            let accepted: bool = action
                .call("DoAction", &(live.click.ok_or(STALE)?,))
                .map_err(|_| UNCERTAIN)?;
            if !accepted {
                return Err(UNCERTAIN);
            }
            Ok(json!({"dispatched":true,"message":"点击已交给目标应用，请重新读取窗口核对结果"}))
        }
        Operation::SetValue(value) if saved.baseline.is_some() => {
            let supported = interfaces(&accessible);
            let old_text = full_text(bus, node, &supported).ok_or(STALE)?;
            if Some(digest(&old_text)) != saved.baseline {
                return Err("字段内容已变化，请重新读取后再填写");
            }
            if live.baseline.is_none()
                || !supports(&supported, EDITABLE_TEXT)
                || Instant::now() >= deadline
            {
                return Err(STALE);
            }
            let editable = proxy(bus, node, EDITABLE_TEXT).ok_or(STALE)?;
            let accepted: bool = editable
                .call("SetTextContents", &(value.as_str(),))
                .map_err(|_| UNCERTAIN)?;
            if !accepted {
                return Err(UNCERTAIN);
            }
            let verified =
                full_text(bus, node, &supported).as_ref() == Some(&value) && scope.matches(&root);
            Ok(json!({"dispatched":true,"verified":verified}))
        }
        _ => Err("当前元素不支持此操作"),
    }
}
