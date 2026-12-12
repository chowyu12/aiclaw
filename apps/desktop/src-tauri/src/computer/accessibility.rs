use std::{
    collections::HashSet,
    ffi::c_void,
    ptr::{self, NonNull},
    time::{Duration, Instant},
};

use aiclaw_app_server::computer::WindowQuery;
mod elements;
pub(super) use elements::State;
use objc2_core_foundation::{
    CFArray, CFDictionary, CFGetTypeID, CFNumber, CFRange, CFRetained, CFString, CFType, CGPoint,
    CGRect, CGSize, kCFBooleanTrue,
};
use objc2_core_graphics::{
    CGWindowListCopyWindowInfo, CGWindowListOption, kCGWindowBounds, kCGWindowLayer, kCGWindowName,
    kCGWindowNumber, kCGWindowOwnerPID, kCGWindowSharingState,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const AX_SUCCESS: i32 = 0;
const AX_UNSUPPORTED_ATTRIBUTE: i32 = -25205;
const AX_NO_VALUE: i32 = -25212;
const AX_POINT: u32 = 1;
const AX_SIZE: u32 = 2;
const MAX_WINDOWS: usize = 64;
const AX_TIMEOUT: f32 = 0.12;

type Element = CFRetained<CFType>;
type List = CFArray<CFType>;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn AXUIElementPerformAction(element: *const CFType, action: *const CFString) -> i32;
    fn AXUIElementSetAttributeValue(
        element: *const CFType,
        name: *const CFString,
        value: *const CFType,
    ) -> i32;
    fn AXUIElementCreateApplication(pid: i32) -> *mut CFType;
    fn AXUIElementCreateSystemWide() -> *mut CFType;
    fn AXUIElementCopyElementAtPosition(
        system: *const CFType,
        x: f32,
        y: f32,
        output: *mut *mut CFType,
    ) -> i32;
    fn AXUIElementGetTypeID() -> usize;
    fn AXUIElementGetPid(element: *const CFType, pid: *mut i32) -> i32;
    fn AXUIElementSetMessagingTimeout(element: *const CFType, seconds: f32) -> i32;
    fn AXUIElementGetAttributeValueCount(
        element: *const CFType,
        name: *const CFString,
        count: *mut isize,
    ) -> i32;
    fn AXUIElementCopyAttributeValues(
        element: *const CFType,
        name: *const CFString,
        index: isize,
        maximum: isize,
        output: *mut *mut List,
    ) -> i32;
    fn AXUIElementCopyAttributeValue(
        element: *const CFType,
        name: *const CFString,
        output: *mut *mut CFType,
    ) -> i32;
    fn AXUIElementCopyMultipleAttributeValues(
        element: *const CFType,
        names: *const CFArray<CFString>,
        options: u32,
        output: *mut *mut List,
    ) -> i32;
    fn AXValueGetTypeID() -> usize;
    fn AXValueGetValue(value: *const CFType, value_type: u32, output: *mut c_void) -> bool;
}

#[link(name = "CoreGraphics", kind = "framework")]
unsafe extern "C" {
    fn CGRectMakeWithDictionaryRepresentation(dict: *const CFDictionary, rect: *mut CGRect)
    -> bool;
}

#[derive(Clone, PartialEq)]
pub(super) struct Window {
    bounds: CGRect,
    title: String,
    pub(super) sharing: Option<i64>,
}

fn application(pid: u32) -> Result<Element, String> {
    let application = NonNull::new(unsafe { AXUIElementCreateApplication(pid as i32) })
        .map(|app| unsafe { CFRetained::from_raw(app) })
        .ok_or("目标进程未提供辅助功能接口")?;
    set_timeout(&application);
    Ok(application)
}

fn permission() -> Result<(), String> {
    if unsafe { super::AXIsProcessTrusted() } {
        Ok(())
    } else {
        Err("未授予 AIClaw 辅助功能权限，请在系统设置中授权后重试".into())
    }
}

pub(super) fn quartz_window(pid: u32, id: u32) -> Result<Window, String> {
    quartz_window_with_options(pid, id, CGWindowListOption::OptionIncludingWindow, false)
}

pub(super) fn overlay_frame(pid: u32, id: u32) -> Option<aiclaw_app_server::computer::WindowFrame> {
    let bounds = quartz_window_with_options(pid, id, CGWindowListOption::OptionOnScreenOnly, false)
        .ok()?
        .bounds;
    Some(aiclaw_app_server::computer::WindowFrame {
        x: bounds.origin.x,
        y: bounds.origin.y,
        width: bounds.size.width,
        height: bounds.size.height,
    })
}

fn quartz_window_with_options(
    pid: u32,
    id: u32,
    options: CGWindowListOption,
    require_front: bool,
) -> Result<Window, String> {
    let missing = "目标进程的窗口已关闭或不可读取，请重新列出窗口";
    let relative = if options == CGWindowListOption::OptionOnScreenOnly {
        0
    } else {
        id
    };
    let records = CGWindowListCopyWindowInfo(
        options | CGWindowListOption::ExcludeDesktopElements,
        relative,
    )
    .ok_or(missing)?;
    // Quartz returns Core Foundation window dictionaries.
    let records = unsafe { CFRetained::cast_unchecked::<List>(records) };
    let (owner, number, layer, name, bounds) = unsafe {
        (
            kCGWindowOwnerPID,
            kCGWindowNumber,
            kCGWindowLayer,
            kCGWindowName,
            kCGWindowBounds,
        )
    };
    for entry in records
        .iter()
        .filter_map(|value| value.downcast::<CFDictionary>().ok())
    {
        let entry = unsafe { CFRetained::cast_unchecked::<CFDictionary<CFString, CFType>>(entry) };
        let integer = |key| entry.get(key)?.downcast::<CFNumber>().ok()?.as_i64();
        if integer(layer) != Some(0) {
            continue;
        }
        if integer(owner) != Some(i64::from(pid)) || integer(number) != Some(i64::from(id)) {
            if require_front {
                return Err("目标窗口已不在前台，请重新读取窗口".into());
            }
            continue;
        }
        let value = entry
            .get(bounds)
            .and_then(|value| value.downcast::<CFDictionary>().ok())
            .ok_or(missing)?;
        let mut bounds = CGRect::default();
        if !unsafe { CGRectMakeWithDictionaryRepresentation(&*value, &mut bounds) } {
            return Err(missing.into());
        }
        let title = entry.get(name).and_then(text).unwrap_or_default();
        return Ok(Window {
            bounds,
            title,
            sharing: integer(unsafe { kCGWindowSharingState }),
        });
    }
    Err(missing.into())
}

pub(super) fn input_frame(pid: u32, id: u32, cancel: &CancellationToken) -> Result<CGRect, String> {
    if pid == std::process::id() {
        return Err("电脑操作不能向 AIClaw 自身窗口发送输入".into());
    }
    permission()?;
    if cancel.is_cancelled() {
        return Err("电脑操作已停止".into());
    }
    Ok(quartz_window_with_options(pid, id, CGWindowListOption::OptionOnScreenOnly, false)?.bounds)
}

pub(super) fn activate_input_window(
    pid: u32,
    id: u32,
    frame: CGRect,
    require_focus: bool,
    cancel: &CancellationToken,
) -> Result<(), String> {
    if foreground_input_frame(pid, id, require_focus, cancel).is_ok_and(|bounds| bounds == frame) {
        return Ok(());
    }
    if input_frame(pid, id, cancel)? != frame {
        return Err("目标窗口已移动，请重新读取窗口".into());
    }
    let target =
        quartz_window_with_options(pid, id, CGWindowListOption::OptionOnScreenOnly, false)?;
    let app = application(pid)?;
    let deadline = Instant::now() + Duration::from_millis(800);
    let window = resolve(&app, &target, deadline, cancel)?;
    let name = CFString::from_str("AXFrontmost");
    let raise = CFString::from_str("AXRaise");
    let value = unsafe { kCFBooleanTrue }.ok_or("macOS 无法切换到目标窗口")?;
    if cancel.is_cancelled() || Instant::now() >= deadline || input_frame(pid, id, cancel)? != frame
    {
        return Err("目标窗口已变化或操作已停止".into());
    }
    if unsafe { AXUIElementSetAttributeValue(&*app, &*name, value.as_ref()) } != AX_SUCCESS {
        return Err("macOS 无法激活目标应用，请重新读取窗口".into());
    }
    if cancel.is_cancelled() {
        return Err("电脑操作已停止".into());
    }
    if unsafe { AXUIElementPerformAction(&*window, &*raise) } != AX_SUCCESS {
        return Err("macOS 无法切换到指定窗口，请重新读取窗口".into());
    }
    loop {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err("目标窗口没有取得前台焦点，未发送输入".into());
        }
        if foreground_input_frame(pid, id, require_focus, cancel)
            .is_ok_and(|bounds| bounds == frame)
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

pub(super) fn foreground_input_frame(
    pid: u32,
    id: u32,
    require_focus: bool,
    cancel: &CancellationToken,
) -> Result<CGRect, String> {
    if pid == std::process::id() {
        return Err("电脑操作不能向 AIClaw 自身窗口发送输入".into());
    }
    permission()?;
    let front =
        || quartz_window_with_options(pid, id, CGWindowListOption::OptionOnScreenOnly, true);
    let target = front()?;
    if require_focus {
        let application = application(pid)?;
        let window = resolve(
            &application,
            &target,
            Instant::now() + Duration::from_millis(850),
            cancel,
        )?;
        if attribute(&application, "AXFocusedWindow").as_ref() != Some(&window) {
            return Err("目标窗口不再拥有键盘焦点，请重新读取窗口".into());
        }
        if front()? != target {
            return Err("目标窗口已移动或发生变化，请重新读取窗口".into());
        }
    }
    if cancel.is_cancelled() {
        return Err("电脑操作已停止".into());
    }
    Ok(target.bounds)
}

pub(super) fn text_focus(
    pid: u32,
    id: u32,
    frame: CGRect,
    cancel: &CancellationToken,
) -> Result<CFRetained<CFType>, String> {
    let changed = "文字焦点已变化或无法确认，请重新读取窗口";
    if foreground_input_frame(pid, id, true, cancel)? != frame {
        return Err(changed.into());
    }
    let app = application(pid)?;
    let window = attribute(&app, "AXFocusedWindow").ok_or(changed)?;
    let field = attribute(&app, "AXFocusedUIElement").ok_or(changed)?;
    if attribute(&field, "AXSubrole").and_then(text).as_deref() == Some("AXSecureTextField") {
        return Err("不支持向密码输入框发送文字".into());
    }
    if attribute(&field, "AXWindow").as_ref() != Some(&window)
        || foreground_input_frame(pid, id, true, cancel)? != frame
    {
        return Err(changed.into());
    }
    Ok(field)
}

pub(super) fn verify_pointer_target(
    pid: u32,
    id: u32,
    frame: CGRect,
    point: CGPoint,
    cancel: &CancellationToken,
) -> Result<(), String> {
    let blocked = "操作位置已被其他窗口遮挡或目标窗口已移动，请重新读取窗口";
    let front =
        || quartz_window_with_options(pid, id, CGWindowListOption::OptionOnScreenOnly, true);
    let target = front()?;
    if target.bounds != frame {
        return Err(blocked.into());
    }
    let app = application(pid)?;
    let window = resolve(
        &app,
        &target,
        Instant::now() + Duration::from_millis(800),
        cancel,
    )?;
    let system = NonNull::new(unsafe { AXUIElementCreateSystemWide() })
        .map(|system| unsafe { CFRetained::from_raw(system) })
        .ok_or(blocked)?;
    set_timeout(&system);
    let mut hit = ptr::null_mut();
    let status = unsafe {
        AXUIElementCopyElementAtPosition(&*system, point.x as f32, point.y as f32, &mut hit)
    };
    let hit = NonNull::new(hit).map(|hit| unsafe { CFRetained::from_raw(hit) });
    let hit = hit.filter(|_| status == AX_SUCCESS).ok_or(blocked)?;
    let mut owner = 0;
    if unsafe { AXUIElementGetPid(&*hit, &mut owner) } != AX_SUCCESS || owner != pid as i32 {
        return Err(blocked.into());
    }
    if (hit != window && attribute(&hit, "AXWindow").as_ref() != Some(&window))
        || front()? != target
    {
        return Err(blocked.into());
    }
    Ok(())
}

fn resolve(
    app: &Element,
    target: &Window,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<Element, String> {
    let (mut windows, overflow) = collection(app, "AXWindows", MAX_WINDOWS)?;
    if overflow {
        return Err("目标应用的窗口太多，无法唯一核对指定窗口".into());
    }
    for name in ["AXMainWindow", "AXFocusedWindow"] {
        if let Some(window) = attribute(app, name)
            && CFGetTypeID(Some(&*window)) == unsafe { AXUIElementGetTypeID() }
            && !windows.contains(&window)
        {
            windows.push(window);
        }
    }
    let fields = keys(&["AXPosition", "AXSize", "AXTitle", "AXRole"]);
    let mut matched = None;
    for window in windows {
        if cancel.is_cancelled() || Instant::now() >= deadline {
            return Err("窗口身份核对已停止或超时，请重新读取".into());
        }
        set_timeout(&window);
        let info = attributes(&window, &fields)?;
        if info.get(3).and_then(text).as_deref() != Some("AXWindow") {
            continue;
        }
        let (Some(position), Some(size)) = (info.get(0), info.get(1)) else {
            continue;
        };
        let Some(bounds) = frame(&position, &size) else {
            continue;
        };
        let ax_title = info.get(2).and_then(text).unwrap_or_default();
        if same_bounds(bounds, target.bounds)
            && (target.title.is_empty() || ax_title.is_empty() || target.title == ax_title)
        {
            if matched.replace(window).is_some() {
                return Err("有多个辅助功能窗口与该窗口匹配，请重新选择".into());
            }
        }
    }
    matched.ok_or_else(|| "无法将指定窗口与辅助功能界面对应".into())
}

fn same_bounds(a: CGRect, b: CGRect) -> bool {
    let offsets = [
        a.origin.x - b.origin.x,
        a.origin.y - b.origin.y,
        a.size.width - b.size.width,
        a.size.height - b.size.height,
    ];
    a.size.width > 0.0 && a.size.height > 0.0 && offsets.iter().all(|diff| diff.abs() < 2.0)
}

struct Row {
    parent: Option<usize>,
    data: Value,
    matches: bool,
    binding: Option<elements::Binding>,
}

fn walk(
    root: Element,
    query: &WindowQuery,
    deadline: Instant,
    cancel: &CancellationToken,
) -> Result<(Vec<Row>, usize, bool), String> {
    let fields = elements::identity_fields();
    let terms: Vec<_> = query
        .query
        .as_deref()
        .unwrap_or_default()
        .split('|')
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase)
        .collect();
    let mut stack = vec![(root, 0, None)];
    let mut seen = HashSet::new();
    let mut rows: Vec<Row> = Vec::new();
    let mut truncated = false;
    while let Some((element, depth, parent)) = stack.pop() {
        if cancel.is_cancelled() {
            return Err("已停止读取窗口".into());
        }
        if Instant::now() >= deadline || seen.len() >= query.max_elements {
            truncated = true;
            break;
        }
        if !seen.insert(element.clone()) || !same_pid(&element, query.pid) {
            continue;
        }
        set_timeout(&element);
        let info = match attributes(&element, &fields) {
            Ok(info) => info,
            Err(error) if depth == 0 => return Err(error),
            Err(_) => {
                truncated = true;
                continue;
            }
        };
        let Some(identity) = elements::Identity::from_attributes(&info) else {
            continue;
        };
        let (role, label) = (&identity.role, &identity.label);
        if depth > 0 && role == "AXWindow" {
            continue;
        }
        let raw_value = if identity.secure() || Instant::now() >= deadline {
            None
        } else {
            attribute(&element, "AXValue")
        };
        let value = raw_value.clone().and_then(text).unwrap_or_default();
        let binding = elements::Binding::new(&element, &identity, raw_value);
        let matches = terms.is_empty()
            || [role, label, &value].iter().any(|field| {
                let field = field.to_lowercase();
                terms.iter().any(|term| field.contains(term))
            });
        let index = rows.len();
        rows.push(Row {
            parent,
            matches,
            binding,
            data: json!({
                "element_index":index+1,"parent_index":parent.map(|parent| parent+1),
                "role":role,"label":label,"value":value,"depth":depth
            }),
        });
        let remaining = query.max_elements.saturating_sub(seen.len() + stack.len());
        if Instant::now() >= deadline {
            truncated = true;
            break;
        }
        let max_children = if depth >= query.max_depth {
            0
        } else {
            remaining
        };
        match collection(&element, "AXChildren", max_children) {
            Ok((children, overflow)) => {
                truncated |= overflow;
                stack.extend(
                    children
                        .into_iter()
                        .rev()
                        .map(|child| (child, depth + 1, Some(index))),
                );
            }
            Err(_) => truncated = true,
        }
    }
    let visited = seen.len();
    Ok((matching_rows(rows), visited, truncated))
}

fn matching_rows(rows: Vec<Row>) -> Vec<Row> {
    let mut included: Vec<_> = rows.iter().map(|row| row.matches).collect();
    for index in (0..rows.len()).rev() {
        if included[index]
            && let Some(parent) = rows[index].parent
        {
            included[parent] = true;
        }
    }
    rows.into_iter()
        .zip(included)
        .filter_map(|(row, include)| include.then_some(row))
        .collect()
}

fn same_pid(el: &Element, expected: u32) -> bool {
    let mut pid = 0;
    let result = unsafe { AXUIElementGetPid(&**el, &mut pid) };
    result == AX_SUCCESS && pid == expected as i32
}

fn set_timeout(el: &Element) {
    unsafe { AXUIElementSetMessagingTimeout(&**el, AX_TIMEOUT) };
}

fn keys(names: &[&str]) -> CFRetained<CFArray<CFString>> {
    CFArray::from_retained_objects(
        &names
            .iter()
            .map(|name| CFString::from_str(name))
            .collect::<Vec<_>>(),
    )
}

fn attributes(el: &Element, keys: &CFArray<CFString>) -> Result<CFRetained<List>, String> {
    let mut out = ptr::null_mut();
    let result = unsafe { AXUIElementCopyMultipleAttributeValues(&**el, keys, 0, &mut out) };
    copied(result, out).ok_or_else(|| "辅助功能接口未返回窗口元素".into())
}

fn attribute(el: &Element, key: &str) -> Option<Element> {
    let mut out = ptr::null_mut();
    let key = CFString::from_str(key);
    let result = unsafe { AXUIElementCopyAttributeValue(&**el, &*key, &mut out) };
    copied(result, out)
}

fn collection(el: &Element, key: &str, max: usize) -> Result<(Vec<Element>, bool), String> {
    let key = CFString::from_str(key);
    let mut count = 0;
    match unsafe { AXUIElementGetAttributeValueCount(&**el, &*key, &mut count) } {
        AX_UNSUPPORTED_ATTRIBUTE | AX_NO_VALUE => return Ok((Vec::new(), false)),
        AX_SUCCESS => {}
        _ => return Err("辅助功能接口未返回元素列表".into()),
    }
    let requested = count.min(max as isize);
    if requested <= 0 {
        return Ok((Vec::new(), count > 0));
    }
    let mut out = ptr::null_mut();
    let result = unsafe { AXUIElementCopyAttributeValues(&**el, &*key, 0, requested, &mut out) };
    let values = copied(result, out).ok_or("辅助功能接口未返回元素列表")?;
    let element_type = unsafe { AXUIElementGetTypeID() };
    let elements = values
        .iter()
        .filter(|el| CFGetTypeID(Some(&**el)) == element_type)
        .collect();
    Ok((elements, count > requested))
}

fn copied<T: objc2_core_foundation::Type>(result: i32, out: *mut T) -> Option<CFRetained<T>> {
    // The AX Copy functions transfer an owned reference whenever they provide a value.
    let value = NonNull::new(out).map(|out| unsafe { CFRetained::from_raw(out) });
    (result == AX_SUCCESS).then_some(value).flatten()
}

fn frame(position: &CFType, size: &CFType) -> Option<CGRect> {
    let ax_value = unsafe { AXValueGetTypeID() };
    if CFGetTypeID(Some(position)) != ax_value || CFGetTypeID(Some(size)) != ax_value {
        return None;
    }
    let mut point = CGPoint::default();
    let mut dimensions = CGSize::default();
    // Each native value type has a fixed matching output buffer type.
    let valid = unsafe {
        AXValueGetValue(position, AX_POINT, ptr::from_mut(&mut point).cast())
            && AXValueGetValue(size, AX_SIZE, ptr::from_mut(&mut dimensions).cast())
    };
    valid.then(|| CGRect::new(point, dimensions))
}

fn text(value: Element) -> Option<String> {
    if let Some(number) = value.downcast_ref::<CFNumber>() {
        return number.as_f64().map(|number| number.to_string());
    }
    let string = value.downcast::<CFString>().ok()?;
    let mut units = [0; 500];
    let mut len = (string.length() as usize).min(units.len());
    // The initialized buffer covers the bounded UTF-16 range requested from Core Foundation.
    unsafe {
        string.characters(
            CFRange {
                location: 0,
                length: len as isize,
            },
            units.as_mut_ptr(),
        )
    };
    if len < string.length() as usize
        && units
            .get(len.saturating_sub(1))
            .is_some_and(|unit| (0xD800..=0xDBFF).contains(unit))
    {
        len -= 1;
    }
    Some(
        String::from_utf16_lossy(&units[..len])
            .chars()
            .filter(|c| !c.is_control() || *c == '\n')
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn window_matching_requires_finite_nearby_bounds() {
        let rect = |x, width| CGRect::new(CGPoint::new(x, 20.0), CGSize::new(width, 100.0));
        let target = rect(20.0, 100.0);
        assert!(same_bounds(rect(21.0, 100.0), target));
        assert!(!same_bounds(rect(22.0, 100.0), target));
        assert!(!same_bounds(rect(f64::NAN, 100.0), target));
        assert!(!same_bounds(rect(20.0, 0.0), target));
    }

    #[test]
    fn results_keep_ancestors_and_omit_unrelated_siblings() {
        let row = |index, parent, matches| Row {
            parent,
            data: json!({"element_index":index}),
            matches,
            binding: None,
        };
        let rows = vec![
            row(1, None, false),
            row(2, Some(0), false),
            row(3, Some(0), false),
            row(4, Some(2), true),
            row(5, Some(3), false),
        ];
        let results: Vec<_> = matching_rows(rows)
            .into_iter()
            .map(|row| row.data)
            .collect();
        assert_eq!(
            results,
            [
                json!({"element_index":1}),
                json!({"element_index":3}),
                json!({"element_index":4})
            ]
        );
    }
}
