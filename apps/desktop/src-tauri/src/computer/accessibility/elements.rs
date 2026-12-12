use std::{collections::VecDeque, time::Duration};

use aiclaw_app_server::computer::{ElementOperation, ElementTarget, valid_window_text};
use objc2::rc::Retained;
use objc2_app_kit::{NSPasteboard, NSWorkspace};
use objc2_core_foundation::CFBoolean;
use objc2_core_graphics::{CGEvent, CGPreflightPostEventAccess};

use super::*;

const SNAPSHOT_LIFETIME: Duration = Duration::from_secs(120);
const SNAPSHOTS: usize = 12;
const STALE: &str = "电脑窗口快照已失效，请重新读取窗口后再操作";
const AX_RANGE: u32 = 4;
const BACKGROUND_CHANGED: &str = "后台文字焦点、窗口或设备状态已变化，请重新读取窗口";
const BACKGROUND_UNCERTAIN: &str = "后台文字可能已写入，请重新读取窗口核对后再继续";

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
    fn AXValueCreate(value_type: u32, data: *const c_void) -> *mut CFType;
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
    process_generation: Option<(u64, u64)>,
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
    base_selection: Option<CFRange>,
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
        let generation = process_generation(query.pid);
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
                if binding.base_selection.is_some() && generation.is_some() {
                    row.data["can_insert_background_text"] = json!(true);
                    row.data["can_press_background_key"] = json!(true);
                }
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
                process_generation: generation,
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
            ElementOperation::InsertBackgroundText(value) => insert_background_text(
                binding,
                &target,
                &live_window,
                &value,
                snapshot.process_generation,
                &verify_before_commit,
            ),
            ElementOperation::PressBackgroundKey { key, modifiers } => {
                let context = BackgroundContext::new(target.pid, snapshot.process_generation)?;
                let guard = || context.check_field(binding, &live_window, &verify_before_commit);
                press_background_key(binding, &context, &key, &modifiers, guard)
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
        let base_selection = if base_value.is_some() && !protected(element) {
            selected_range(element)
        } else {
            None
        };
        Some(Self {
            element: element.clone(),
            identity: identity.clone(),
            base_value,
            base_selection,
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

fn protected(element: &Element) -> bool {
    attribute(element, "AXProtectedContent")
        .and_then(|value| value.downcast::<CFBoolean>().ok())
        .is_some_and(|value| value.as_bool())
}

fn selected_range(element: &Element) -> Option<CFRange> {
    let value = attribute(element, "AXSelectedTextRange")?;
    if CFGetTypeID(Some(&*value)) != unsafe { AXValueGetTypeID() } {
        return None;
    }
    let mut range = CFRange {
        location: 0,
        length: 0,
    };
    let valid = unsafe { AXValueGetValue(&*value, AX_RANGE, (&mut range as *mut CFRange).cast()) };
    (valid && range.location >= 0 && range.length >= 0).then_some(range)
}

fn focused_background_field(app: &Element, window: &Element, field: &Element) -> bool {
    if attribute(app, "AXFocusedWindow").is_some_and(|focused| &focused != window) {
        return false;
    }
    if let Some(focused) = attribute(app, "AXFocusedUIElement") {
        return &focused == field;
    }
    attribute(field, "AXFocused")
        .and_then(|value| value.downcast::<CFBoolean>().ok())
        .is_some_and(|focused| focused.as_bool())
}

fn replace_selection(value: &str, range: CFRange, text: &str) -> Option<(String, CFRange)> {
    let start = usize::try_from(range.location).ok()?;
    let end = start.checked_add(usize::try_from(range.length).ok()?)?;
    let units = value.encode_utf16().collect::<Vec<_>>();
    let before = String::from_utf16(units.get(..start)?).ok()?;
    let after = String::from_utf16(units.get(end..)?).ok()?;
    let result = format!("{before}{text}{after}");
    if result.encode_utf16().count() > 8192 {
        return None;
    }
    Some((
        result,
        CFRange {
            location: (start + text.encode_utf16().count()) as isize,
            length: 0,
        },
    ))
}

fn settable(element: &Element, key: &CFString) -> bool {
    let mut writable = 0;
    let status = unsafe { AXUIElementIsAttributeSettable(&**element, key, &mut writable) };
    status == AX_SUCCESS && writable != 0
}

fn process_generation(pid: u32) -> Option<(u64, u64)> {
    let pid_i32 = i32::try_from(pid).ok().filter(|pid| *pid > 0)?;
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as i32;
    let returned = unsafe {
        libc::proc_pidinfo(
            pid_i32,
            libc::PROC_PIDTBSDINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if returned != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    (info.pbi_pid == pid && info.pbi_uid == unsafe { libc::geteuid() } && info.pbi_start_tvsec > 0)
        .then_some((info.pbi_start_tvsec, info.pbi_start_tvusec))
}

struct BackgroundContext {
    pid: u32,
    generation: (u64, u64),
    app: Element,
    foreground: i32,
    workspace: Retained<NSWorkspace>,
    pasteboard: Retained<NSPasteboard>,
    pointer: CGPoint,
    clipboard: isize,
}

impl BackgroundContext {
    fn new(pid: u32, generation: Option<(u64, u64)>) -> Result<Self, String> {
        let generation = generation
            .filter(|generation| process_generation(pid) == Some(*generation))
            .ok_or(BACKGROUND_CHANGED)?;
        let workspace = NSWorkspace::sharedWorkspace();
        let pasteboard = NSPasteboard::generalPasteboard();
        let foreground = workspace
            .frontmostApplication()
            .ok_or(BACKGROUND_CHANGED)?
            .processIdentifier();
        if foreground == pid as i32 {
            return Err("目标已在前台，请使用前台输入".into());
        }
        Ok(Self {
            pid,
            generation,
            app: application(pid)?,
            foreground,
            workspace,
            pointer: Self::pointer().ok_or(BACKGROUND_CHANGED)?,
            clipboard: pasteboard.changeCount(),
            pasteboard,
        })
    }

    fn pointer() -> Option<CGPoint> {
        CGEvent::new(None).map(|event| CGEvent::location(Some(&event)))
    }

    fn same_process(&self) -> bool {
        process_generation(self.pid) == Some(self.generation)
    }

    fn check_field(
        &self,
        binding: &Binding,
        window: &Element,
        verify_window: &impl Fn() -> Result<(), String>,
    ) -> Result<(), String> {
        verify_window()?;
        if !self.same_process()
            || !self
                .workspace
                .frontmostApplication()
                .is_some_and(|app| app.processIdentifier() == self.foreground)
            || Self::pointer() != Some(self.pointer)
            || self.pasteboard.changeCount() != self.clipboard
            || protected(&binding.element)
            || !focused_background_field(&self.app, window, &binding.element)
        {
            return Err(BACKGROUND_CHANGED.into());
        }
        Ok(())
    }
}

fn check_observed_text(binding: &Binding) -> Result<(), String> {
    if binding.base_value.is_none()
        || binding.base_selection.is_none()
        || current_value(&binding.element) != binding.base_value
        || selected_range(&binding.element) != binding.base_selection
    {
        return Err(BACKGROUND_CHANGED.into());
    }
    Ok(())
}

fn press_background_key(
    binding: &Binding,
    context: &BackgroundContext,
    key: &str,
    modifiers: &[String],
    check: impl Fn() -> Result<(), String>,
) -> Result<Value, String> {
    if !CGPreflightPostEventAccess() {
        return Err("macOS 未授予向其他应用发送输入的权限".into());
    }
    let field = &binding.element;
    if !binding.identity.supports_text() || !settable(field, &CFString::from_str("AXValue")) {
        return Err("该元素不是可编辑的普通文本字段".into());
    }
    let [down, up] = super::super::window_input::background_key_pair(key, modifiers)?;
    check_observed_text(binding)?;
    check()?;
    CGEvent::post_to_pid(context.pid as i32, Some(&down));
    // Always pair the press and release, unless the original process exited.
    if !context.same_process() {
        return Err("目标后台进程已退出。请重新读取窗口核对按键结果".into());
    }
    CGEvent::post_to_pid(context.pid as i32, Some(&up));
    std::thread::sleep(Duration::from_millis(40));
    if check().is_err() {
        return Err("后台按键已发送，焦点或设备状态已变化，请重新读取窗口核对".into());
    }
    Ok(json!({"dispatched":true,"verified":false,"background":true,
        "message":"按键已发往已核对的后台进程，请重新读取窗口核对效果"}))
}

fn insert_background_text(
    binding: &Binding,
    target: &ElementTarget,
    window: &Element,
    value: &str,
    generation: Option<(u64, u64)>,
    verify_window: &impl Fn() -> Result<(), String>,
) -> Result<Value, String> {
    let field = &binding.element;
    let original = binding.base_value.as_ref().ok_or(BACKGROUND_CHANGED)?;
    let selection = binding.base_selection.ok_or(BACKGROUND_CHANGED)?;
    if !binding.identity.supports_text() || !valid_window_text(value) || protected(field) {
        return Err("该元素不支持后台普通文字输入".into());
    }
    let (result, caret) = replace_selection(&original.to_string(), selection, value)
        .ok_or("文字选区无效或编辑结果超过 8192 个 UTF-16 单元")?;
    let context = BackgroundContext::new(target.pid, generation)?;
    let check = || context.check_field(binding, window, verify_window);
    let selected_key = CFString::from_str("AXSelectedText");
    let range_key = CFString::from_str("AXSelectedTextRange");
    let value_key = CFString::from_str("AXValue");
    let range_value =
        NonNull::new(unsafe { AXValueCreate(AX_RANGE, (&caret as *const CFRange).cast()) })
            .map(|range| unsafe { CFRetained::from_raw(range) })
            .ok_or("无法创建文字光标位置")?;
    if !settable(field, &range_key) {
        return Err("后台文字字段未提供可写的选区".into());
    }
    let (key, payload) = if settable(field, &selected_key) {
        (selected_key, CFString::from_str(value))
    } else if settable(field, &value_key) {
        (value_key, CFString::from_str(&result))
    } else {
        return Err("后台文字字段不可编辑".into());
    };
    check_observed_text(binding)?;
    check()?;
    check_action(unsafe { AXUIElementSetAttributeValue(&**field, &*key, &**payload) })?;
    let expected = CFString::from_str(&result);
    if current_value(field).as_ref() != Some(&expected) || check().is_err() {
        return Err(BACKGROUND_UNCERTAIN.into());
    }
    if selected_range(field) != Some(caret) {
        let status = unsafe { AXUIElementSetAttributeValue(&**field, &*range_key, &*range_value) };
        if status != AX_SUCCESS {
            return Err(BACKGROUND_UNCERTAIN.into());
        }
    }
    if check().is_err()
        || selected_range(field) != Some(caret)
        || current_value(field).as_ref() != Some(&expected)
    {
        return Err(BACKGROUND_UNCERTAIN.into());
    }
    Ok(json!({"dispatched":true,"verified":true,"background":true}))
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
    fn background_text_replacement_preserves_utf16_boundaries() {
        let range = CFRange {
            location: 1,
            length: 2,
        };
        let (value, caret) = replace_selection("a🙂b", range, "中文").unwrap();
        assert_eq!(value, "a中文b");
        assert_eq!(
            caret,
            CFRange {
                location: 3,
                length: 0
            }
        );
        assert!(
            replace_selection(
                "a🙂b",
                CFRange {
                    location: 2,
                    length: 0
                },
                "x"
            )
            .is_none()
        );
    }

    #[test]
    #[ignore = "requires controlled, separately running macOS target and frontmost sentinel windows"]
    fn inserts_literal_text_into_background_fixture() {
        let read = |name| std::env::var(name).unwrap().parse::<u32>().unwrap();
        let pid = read("AICLAW_COMPUTER_FIXTURE_PID");
        let window_id = read("AICLAW_COMPUTER_FIXTURE_WINDOW");
        let query = serde_json::from_value(json!({
            "pid":pid,"window_id":window_id,"include_screenshot":true,"timeout_ms":3500
        }))
        .unwrap();
        let stop = CancellationToken::new();
        let mut state = State::default();
        let view = state.read("background-fixture", query, &stop).unwrap();
        let field = view["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["value"] == "seed" && row["can_insert_background_text"] == true)
            .unwrap_or_else(|| panic!("target fixture field not found: {view}"));
        let token = field["element_token"].as_str().unwrap().to_owned();
        let target = || ElementTarget {
            pid,
            window_id,
            token: token.clone(),
        };
        let insert = || ElementOperation::InsertBackgroundText("中文🙂".into());
        assert!(state.apply("unrelated", target(), insert(), &stop).is_err());
        assert_eq!(
            state
                .apply("background-fixture", target(), insert(), &stop)
                .unwrap()["verified"],
            true
        );
        assert!(
            state
                .apply("background-fixture", target(), insert(), &stop)
                .is_err()
        );
    }

    #[test]
    #[ignore = "requires a controlled background editor and a separate frontmost sentinel"]
    fn delivers_background_key_chord_to_fixture() {
        let read = |name| std::env::var(name).unwrap().parse::<u32>().unwrap();
        let pid = read("AICLAW_COMPUTER_FIXTURE_PID");
        let window_id = read("AICLAW_COMPUTER_FIXTURE_WINDOW");
        let query = serde_json::from_value(json!({
            "pid":pid,"window_id":window_id,"include_screenshot":true,"timeout_ms":3500
        }))
        .unwrap();
        let stop = CancellationToken::new();
        let mut state = State::default();
        let view = state.read("background-key-fixture", query, &stop).unwrap();
        let field = view["elements"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["value"] == "seed中文🙂" && row["can_press_background_key"] == true)
            .unwrap_or_else(|| panic!("target fixture field not found: {view}"));
        let target = ElementTarget {
            pid,
            window_id,
            token: field["element_token"].as_str().unwrap().to_owned(),
        };
        let output = state
            .apply(
                "background-key-fixture",
                target,
                ElementOperation::PressBackgroundKey {
                    key: "a".into(),
                    modifiers: vec!["shift".into()],
                },
                &stop,
            )
            .unwrap();
        assert_eq!(output["dispatched"], true);
        assert_eq!(output["verified"], false);
    }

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
            process_generation: None,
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
