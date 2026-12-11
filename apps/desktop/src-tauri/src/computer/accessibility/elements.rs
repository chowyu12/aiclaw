use std::{collections::VecDeque, time::Duration};

use aiclaw_app_server::computer::{ElementOperation, ElementTarget};

use super::*;

const SNAPSHOT_LIFETIME: Duration = Duration::from_secs(120);
const SNAPSHOTS: usize = 12;
const STALE: &str = "电脑窗口快照已失效，请重新读取窗口后再操作";

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementCopyActionNames(element: *const CFType, actions: *mut *mut List) -> i32;
    fn AXUIElementPerformAction(element: *const CFType, action: *const CFString) -> i32;
    fn AXUIElementIsAttributeSettable(
        element: *const CFType,
        name: *const CFString,
        settable: *mut u8,
    ) -> i32;
    fn AXUIElementSetAttributeValue(
        element: *const CFType,
        name: *const CFString,
        value: *const CFType,
    ) -> i32;
}

#[derive(Default)]
pub(in crate::computer) struct State {
    snapshots: VecDeque<Snapshot>,
}

struct Snapshot {
    session: String,
    id: String,
    pid: u32,
    window_id: u32,
    window: Window,
    root: Element,
    elements: Vec<(usize, Binding)>,
    at: Instant,
}

#[derive(Clone, PartialEq)]
pub(super) struct Identity {
    pub(super) role: String,
    subrole: String,
    pub(super) label: String,
    identifier: String,
}

pub(super) struct Binding {
    element: Element,
    identity: Identity,
    base_value: Option<CFRetained<CFString>>,
}

impl State {
    pub(in crate::computer) fn read(
        &mut self,
        session: &str,
        query: WindowQuery,
        cancel: &CancellationToken,
    ) -> Result<Value, String> {
        self.snapshots
            .retain(|entry| entry.session != session && entry.at.elapsed() < SNAPSHOT_LIFETIME);
        let target = quartz_window(query.pid, query.window_id)?;
        permission()?;
        let deadline = Instant::now() + Duration::from_millis(query.timeout_ms);
        let root = resolve(&application(query.pid)?, &target, deadline, cancel)?;
        let (rows, visited, truncated) = walk(root.clone(), &query, deadline, cancel)?;
        if cancel.is_cancelled() {
            return Err("已停止读取窗口".into());
        }
        permission()?;
        if quartz_window(query.pid, query.window_id)? != target {
            return Err("读取时窗口已变化，请重新列出窗口".into());
        }
        let mut snapshot = None;
        let mut targets = Vec::new();
        let mut output = Vec::with_capacity(rows.len());
        let mut token_bytes = [0; 16];
        if !session.is_empty() && rows.iter().any(|row| row.binding.is_some()) {
            getrandom::fill(&mut token_bytes).map_err(|_| "无法生成电脑窗口快照编号")?;
            snapshot = Some(hex::encode(token_bytes));
        }
        for mut row in rows {
            if let (Some(snapshot), Some(binding), Some(index)) =
                (&snapshot, row.binding, row.data["element_index"].as_u64())
            {
                row.data["element_token"] = json!(format!("{snapshot}:{index}"));
                targets.push((index as usize, binding));
            }
            output.push(row.data);
        }
        let mut response = json!({
            "pid":query.pid,"window_id":query.window_id,"title":target.title,
            "elements":output,"nodes_visited":visited,"truncated":truncated
        });
        if cancel.is_cancelled() {
            return Err("已停止读取窗口".into());
        }
        if let Some(snapshot) = snapshot {
            response["snapshot_id"] = json!(snapshot);
            if self.snapshots.len() >= SNAPSHOTS {
                self.snapshots.pop_front();
            }
            self.snapshots.push_back(Snapshot {
                session: session.into(),
                id: snapshot,
                pid: query.pid,
                window_id: query.window_id,
                window: target,
                root,
                elements: targets,
                at: Instant::now(),
            });
        }
        Ok(response)
    }

    fn take(&mut self, session: &str, target: &ElementTarget) -> Result<(Snapshot, usize), String> {
        self.snapshots
            .retain(|entry| entry.at.elapsed() < SNAPSHOT_LIFETIME);
        let (id, index) = target.token.split_once(':').ok_or(STALE)?;
        let index = index.parse::<usize>().map_err(|_| STALE)?;
        let position = self
            .snapshots
            .iter()
            .position(|entry| {
                entry.session == session
                    && entry.id == id
                    && entry.pid == target.pid
                    && entry.window_id == target.window_id
            })
            .ok_or(STALE)?;
        // Spend the snapshot before dispatch. A timeout can leave the result unknown.
        Ok((self.snapshots.remove(position).ok_or(STALE)?, index))
    }

    pub(in crate::computer) fn apply(
        &mut self,
        session: &str,
        target: ElementTarget,
        operation: ElementOperation,
        cancel: &CancellationToken,
    ) -> Result<Value, String> {
        let (snapshot, index) = self.take(session, &target)?;
        let binding = snapshot
            .elements
            .iter()
            .find_map(|(number, element)| (*number == index).then_some(element))
            .ok_or(STALE)?;
        permission()?;
        if cancel.is_cancelled() {
            return Err("电脑操作已停止".into());
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        let confirm_window = || {
            if quartz_window(target.pid, target.window_id)? == snapshot.window {
                Ok(())
            } else {
                Err(STALE.to_owned())
            }
        };
        confirm_window()?;
        let live_window = resolve(
            &application(target.pid)?,
            &snapshot.window,
            deadline,
            cancel,
        )?;
        if live_window != snapshot.root
            || !belongs_to(&binding.element, &live_window, target.pid, deadline, cancel)
            || Identity::from_attributes(&*attributes(&binding.element, &identity_fields())?)
                .as_ref()
                != Some(&binding.identity)
        {
            return Err(STALE.into());
        }
        if let Some(enabled) = attribute(&binding.element, "AXEnabled")
            .and_then(|value| value.downcast::<objc2_core_foundation::CFBoolean>().ok())
            && !enabled.as_bool()
        {
            return Err("目标元素当前不可操作".into());
        }
        let verify_before_commit = || -> Result<(), String> {
            if cancel.is_cancelled() || Instant::now() >= deadline {
                return Err("电脑操作已停止或超时".into());
            }
            permission()?;
            confirm_window()?;
            // Stop can arrive while Quartz is checking the window.
            if cancel.is_cancelled() || Instant::now() >= deadline {
                return Err("电脑操作已停止或超时".into());
            }
            Ok(())
        };
        match operation {
            ElementOperation::Click => {
                if !binding.identity.supports_click() || !supports_press(&binding.element) {
                    return Err("该元素不提供可用的辅助功能点击动作".into());
                }
                let press = CFString::from_str("AXPress");
                verify_before_commit()?;
                let status = unsafe { AXUIElementPerformAction(&*binding.element, &*press) };
                check_action(status)?;
                Ok(
                    json!({"dispatched":true,"message":"点击已交给目标应用，请重新读取窗口核对结果"}),
                )
            }
            ElementOperation::SetValue(value) => {
                let previous = binding
                    .base_value
                    .as_ref()
                    .ok_or("该元素不是可编辑的普通文本字段")?;
                let key = CFString::from_str("AXValue");
                let new_value = CFString::from_str(&value);
                let mut settable = 0_u8;
                let status = unsafe {
                    AXUIElementIsAttributeSettable(&*binding.element, &*key, &mut settable)
                };
                if status != AX_SUCCESS || settable == 0 {
                    return Err("当前文本字段不可编辑".into());
                }
                verify_before_commit()?;
                if current_value(&binding.element).as_ref() != Some(previous) {
                    return Err("字段内容已变化，请重新读取后再填写".into());
                }
                if cancel.is_cancelled() || Instant::now() >= deadline {
                    return Err("电脑操作已停止或超时".into());
                }
                let status =
                    unsafe { AXUIElementSetAttributeValue(&*binding.element, &*key, &**new_value) };
                check_action(status)?;
                if !cancel.is_cancelled()
                    && verify_before_commit().is_ok()
                    && current_value(&binding.element).as_ref() == Some(&new_value)
                {
                    Ok(json!({"dispatched":true,"verified":true}))
                } else {
                    Ok(
                        json!({"dispatched":true,"verified":false,"message":"写入请求已发送，请读取窗口核对结果"}),
                    )
                }
            }
        }
    }
}

pub(super) fn identity_fields() -> CFRetained<CFArray<CFString>> {
    keys(&[
        "AXRole",
        "AXSubrole",
        "AXTitle",
        "AXDescription",
        "AXIdentifier",
    ])
}

impl Identity {
    pub(super) fn from_attributes(info: &List) -> Option<Self> {
        let role = info.get(0).and_then(text)?;
        Some(Self {
            role,
            subrole: info.get(1).and_then(text).unwrap_or_default(),
            label: info
                .get(2)
                .and_then(text)
                .filter(|s| !s.is_empty())
                .or_else(|| info.get(3).and_then(text))
                .unwrap_or_default(),
            identifier: info.get(4).and_then(text).unwrap_or_default(),
        })
    }

    pub(super) fn secure(&self) -> bool {
        self.subrole == "AXSecureTextField"
    }

    fn supports_click(&self) -> bool {
        !self.secure()
            && matches!(
                self.role.as_str(),
                "AXButton"
                    | "AXCheckBox"
                    | "AXRadioButton"
                    | "AXPopUpButton"
                    | "AXLink"
                    | "AXMenuButton"
                    | "AXTab"
            )
    }

    fn supports_text(&self) -> bool {
        !self.secure() && matches!(self.role.as_str(), "AXTextField" | "AXTextArea")
    }
}

impl Binding {
    pub(super) fn new(
        element: &Element,
        identity: &Identity,
        value: Option<Element>,
    ) -> Option<Self> {
        let base_value = if identity.supports_text() {
            value
                .and_then(|value| value.downcast::<CFString>().ok())
                .filter(|s| s.length() <= 8192)
        } else {
            None
        };
        if !identity.supports_click() && base_value.is_none() {
            return None;
        }
        Some(Self {
            element: element.clone(),
            identity: identity.clone(),
            base_value,
        })
    }
}

fn belongs_to(
    element: &Element,
    root: &Element,
    pid: u32,
    deadline: Instant,
    cancel: &CancellationToken,
) -> bool {
    let mut node = element.clone();
    // Exact identity comparisons prevent rebinding stale controls by row index or label.
    for _ in 0..32 {
        if cancel.is_cancelled() || Instant::now() >= deadline || !same_pid(&node, pid) {
            return false;
        }
        if &node == root {
            return true;
        }
        set_timeout(&node);
        let Some(parent) = attribute(&node, "AXParent") else {
            return false;
        };
        if CFGetTypeID(Some(&*parent)) != unsafe { AXUIElementGetTypeID() } || parent == node {
            return false;
        }
        node = parent;
    }
    false
}

fn current_value(element: &Element) -> Option<CFRetained<CFString>> {
    attribute(element, "AXValue").and_then(|value| value.downcast::<CFString>().ok())
}

fn supports_press(element: &Element) -> bool {
    let mut out = ptr::null_mut();
    let status = unsafe { AXUIElementCopyActionNames(&**element, &mut out) };
    copied(status, out).is_some_and(|actions| {
        actions
            .iter()
            .any(|name| text(name).as_deref() == Some("AXPress"))
    })
}

fn check_action(status: i32) -> Result<(), String> {
    if status == AX_SUCCESS {
        Ok(())
    } else if status == -25204 {
        Err("应用没有确认操作结果，请重新读取窗口再决定后续操作".into())
    } else {
        Err(format!("目标应用未能执行辅助功能操作（{status}）"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshots_are_scoped_expiring_and_spent_once() {
        let mut state = State::default();
        let id = "a".repeat(32);
        let target = |pid, window_id| ElementTarget {
            pid,
            window_id,
            token: format!("{id}:1"),
        };
        let snapshot = |at| Snapshot {
            session: "original".into(),
            id: id.clone(),
            pid: 123,
            window_id: 45,
            window: Window {
                bounds: CGRect::default(),
                title: String::new(),
                sharing: Some(1),
            },
            root: unsafe { CFRetained::cast_unchecked(CFString::from_str("test placeholder")) },
            elements: vec![],
            at,
        };
        state
            .snapshots
            .push_back(snapshot(Instant::now() - SNAPSHOT_LIFETIME));
        assert!(state.take("original", &target(123, 45)).is_err());
        state.snapshots.push_back(snapshot(Instant::now()));
        assert!(state.take("other", &target(123, 45)).is_err());
        assert!(state.take("original", &target(124, 45)).is_err());
        assert!(state.take("original", &target(123, 42)).is_err());
        assert_eq!(state.take("original", &target(123, 45)).unwrap().1, 1);
        assert!(state.take("original", &target(123, 45)).is_err());
    }

    #[test]
    fn only_supported_roles_can_supply_element_handles() {
        let identity = |role: &str, subrole: &str| Identity {
            role: role.into(),
            subrole: subrole.into(),
            label: String::new(),
            identifier: String::new(),
        };
        assert!(identity("AXButton", "").supports_click());
        assert!(!identity("AXWindow", "").supports_click());
        assert!(identity("AXTextField", "").supports_text());
        assert!(!identity("AXTextField", "AXSecureTextField").supports_text());
        assert!(check_action(-25204).unwrap_err().contains("没有确认"));
    }
}
