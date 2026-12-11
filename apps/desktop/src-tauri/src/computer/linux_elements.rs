use std::time::{Duration, Instant};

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
const STATE_SENSITIVE: u32 = 24;
const STALE: &str = "X11 窗口或元素已变化，请重新读取窗口";
const UNCERTAIN: &str = "Linux 应用未确认操作结果，请重新读取窗口核对";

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
