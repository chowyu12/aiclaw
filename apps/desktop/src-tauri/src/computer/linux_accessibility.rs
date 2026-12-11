use std::{
    collections::HashSet,
    ffi::OsString,
    io::Read,
    path::Path,
    time::{Duration, Instant},
};

use aiclaw_app_server::computer::WindowQuery;
use serde_json::{Value, json};
use x11rb::{
    protocol::xproto::{ConnectionExt, MapState, Window, WindowClass},
    rust_connection::RustConnection,
};
use zbus::{
    Address,
    address::Transport,
    blocking::{Connection, Proxy, connection::Builder, fdo::DBusProxy},
    names::BusName,
    zvariant::OwnedObjectPath,
};

use super::{Atoms, app_name, candidates, connect, current_uid, owner_pid, title, worker};

pub(super) const WORKER: &str = "--aiclaw-linux-accessibility-worker";
const ACCESSIBLE: &str = "org.a11y.atspi.Accessible";
const COMPONENT: &str = "org.a11y.atspi.Component";
const TEXT: &str = "org.a11y.atspi.Text";
const ROOT: &str = "/org/a11y/atspi/accessible/root";
const PASSWORD_ROLE: u32 = 40;
const UNKNOWN_ROLE: u32 = 67;
const STATE_DEFUNCT: u32 = 6;
const STATE_SHOWING: u32 = 25;
const STATE_VISIBLE: u32 = 30;
const MAX_REQUEST: u64 = 4096;
const MAX_RESPONSE: u64 = 2 * 1024 * 1024;
const MAX_TEXT: usize = 512;
const TIMEOUT: Duration = Duration::from_millis(250);

type Object = (String, OwnedObjectPath);
type Bounds = (i32, i32, i32, i32);

pub(super) async fn run(program: &Path, query: &WindowQuery) -> Result<Value, String> {
    let payload = serde_json::to_vec(query).map_err(|_| "无法准备 Linux 窗口读取参数")?;
    let response = worker::exchange(
        program,
        &[WORKER.into(), std::process::id().to_string()],
        Some(&payload),
        MAX_RESPONSE,
        Duration::from_millis(query.timeout_ms.clamp(100, 4000) + 2200),
    )
    .await?;
    serde_json::from_slice(&response).map_err(|_| "Linux 辅助功能进程返回了无效的数据".into())
}

pub(super) fn worker_command(mut args: impl Iterator<Item = OsString>) -> i32 {
    let parent = args.next().and_then(|arg| arg.to_str()?.parse().ok());
    let result = match parent {
        Some(parent) if args.next().is_none() => {
            read_query().and_then(|query| snapshot(parent, query))
        }
        _ => Err("Linux 窗口读取参数无效"),
    };
    worker::reply(result)
}

fn read_query() -> Result<WindowQuery, &'static str> {
    let invalid = "Linux 窗口读取参数无效";
    let mut input = Vec::new();
    std::io::stdin()
        .take(MAX_REQUEST + 1)
        .read_to_end(&mut input)
        .map_err(|_| invalid)?;
    if input.len() as u64 > MAX_REQUEST {
        return Err(invalid);
    }
    let query: WindowQuery = serde_json::from_slice(&input).map_err(|_| invalid)?;
    if !query.include_accessibility_tree
        || !(1..=250).contains(&query.max_elements)
        || !(1..=30).contains(&query.max_depth)
        || !(100..=4000).contains(&query.timeout_ms)
        || query
            .query
            .as_ref()
            .is_some_and(|search| search.chars().count() > 200)
    {
        return Err(invalid);
    }
    Ok(query)
}

#[derive(PartialEq, Eq)]
struct Target {
    title: String,
    frame: Bounds,
}

fn identity(
    connection: &RustConnection,
    root: Window,
    id: Window,
    pid: u32,
    atoms: &Atoms,
) -> Option<Target> {
    if owner_pid(connection, id) != Some(pid) {
        return None;
    }
    let attrs = connection.get_window_attributes(id).ok()?.reply().ok()?;
    if attrs.class != WindowClass::INPUT_OUTPUT
        || attrs.override_redirect
        || attrs.map_state != MapState::VIEWABLE
    {
        return None;
    }
    let geometry = connection.get_geometry(id).ok()?.reply().ok()?;
    let location = connection
        .translate_coordinates(id, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    if geometry.root != root || !location.same_screen || geometry.width == 0 || geometry.height == 0
    {
        return None;
    }
    Some(Target {
        title: title(connection, id, atoms)?,
        frame: (
            location.dst_x.into(),
            location.dst_y.into(),
            geometry.width.into(),
            geometry.height.into(),
        ),
    })
}

fn bus() -> Result<Connection, &'static str> {
    let missing = "Linux AT-SPI 会话总线不可用，请检查桌面辅助功能服务";
    let session = Builder::session()
        .map_err(|_| missing)?
        .method_timeout(Duration::from_secs(1))
        .build()
        .map_err(|_| missing)?;
    let bridge = Proxy::new(&session, "org.a11y.Bus", "/org/a11y/bus", "org.a11y.Bus")
        .map_err(|_| missing)?;
    let address: String = bridge.call("GetAddress", &()).map_err(|_| missing)?;
    let address: Address = address.parse().map_err(|_| missing)?;
    if !matches!(address.transport(), Transport::Unix(_)) {
        return Err("Linux AT-SPI 总线不在本机");
    }
    Builder::address(address)
        .map_err(|_| missing)?
        .method_timeout(TIMEOUT)
        .build()
        .map_err(|_| missing)
}

fn snapshot(parent: u32, query: WindowQuery) -> Result<Vec<u8>, &'static str> {
    let pid = query.pid;
    let id = query.window_id;
    if parent == 0 || pid == 0 || pid == parent || pid == std::process::id() || id == 0 {
        return Err("Linux 目标窗口参数无效");
    }
    let (x11, root) = connect()?;
    let uid = current_uid()?;
    let process = app_name(pid, uid).ok_or("该 X11 进程不属于当前用户或不可读取")?;
    let atoms = Atoms::load(&x11).ok_or("X11 窗口属性不可读取")?;
    let stale = "目标窗口已变化或不可见，请重新列出 X11 窗口";
    if !candidates(&x11, root, &atoms)?.0.contains(&id) {
        return Err(stale);
    }
    let target = identity(&x11, root, id, pid, &atoms).ok_or(stale)?;
    let bus = bus()?;
    let desktop = Proxy::new(&bus, "org.a11y.atspi.Registry", ROOT, ACCESSIBLE)
        .map_err(|_| "Linux AT-SPI 尚未提供应用列表")?;
    let broker = DBusProxy::new(&bus).map_err(|_| "无法验证 AT-SPI 窗口进程")?;
    let deadline = Instant::now() + Duration::from_millis(query.timeout_ms);
    let root_object = resolve(&bus, &desktop, &broker, pid, &target, deadline)?;
    let tree = walk(&bus, &root_object, &query, deadline);
    if tree.rows.is_empty()
        || identity(&x11, root, id, pid, &atoms).as_ref() != Some(&target)
        || app_name(pid, uid).as_ref() != Some(&process)
        || bus_pid(&broker, &root_object.0) != Some(pid)
        || !matches_target(&bus, &root_object, &target)
    {
        return Err(stale);
    }
    serde_json::to_vec(&json!({
        "pid":pid,"window_id":id,"title":target.title,"nodes_visited":tree.visited,
        "truncated":tree.truncated,"elements":projection(tree.rows),
    }))
    .map_err(|_| "无法编码 Linux 辅助功能树")
}

fn bus_pid(broker: &DBusProxy<'_>, name: &str) -> Option<u32> {
    if !name.starts_with(':') {
        return None;
    }
    broker
        .get_connection_unix_process_id(BusName::try_from(name).ok()?)
        .ok()
}

fn proxy<'a>(bus: &'a Connection, node: &'a Object, interface: &'static str) -> Option<Proxy<'a>> {
    Proxy::new(bus, node.0.as_str(), node.1.as_ref(), interface).ok()
}

fn extents(bus: &Connection, node: &Object) -> Option<Bounds> {
    proxy(bus, node, COMPONENT)?
        .call("GetExtents", &(0_u32,))
        .ok()
}

fn matches_target(bus: &Connection, node: &Object, target: &Target) -> bool {
    let Some(accessible) = proxy(bus, node, ACCESSIBLE) else {
        return false;
    };
    let role: String = accessible.call("GetRoleName", &()).unwrap_or_default();
    if !matches!(role.as_str(), "frame" | "dialog" | "window" | "alert") {
        return false;
    }
    let states: Vec<u32> = accessible.call("GetState", &()).unwrap_or_default();
    if state(&states, STATE_DEFUNCT) || !state(&states, STATE_SHOWING) {
        return false;
    }
    let name: String = accessible.get_property("Name").unwrap_or_default();
    name.trim() == target.title.trim()
        && extents(bus, node).is_some_and(|reported| matches_frame(reported, target.frame))
}

fn matches_frame(reported: Bounds, frame: Bounds) -> bool {
    let (x, y, width, height) = reported;
    width > 0
        && height > 0
        && x.abs_diff(frame.0) <= 24
        && y.abs_diff(frame.1) <= 32
        && width.abs_diff(frame.2) <= 48
        && height.abs_diff(frame.3) <= 64
}

fn resolve(
    bus: &Connection,
    desktop: &Proxy<'_>,
    broker: &DBusProxy<'_>,
    pid: u32,
    target: &Target,
    deadline: Instant,
) -> Result<Object, &'static str> {
    let failed = "无法唯一对应 X11 与 AT-SPI 窗口";
    let apps: Vec<Object> = desktop.call("GetChildren", &()).map_err(|_| failed)?;
    if apps.len() > 512 {
        return Err(failed);
    }
    let mut matched = None;
    let mut scanned = 0;
    for app in apps {
        if Instant::now() >= deadline {
            return Err(failed);
        }
        if bus_pid(broker, &app.0) != Some(pid) {
            continue;
        }
        let Some(accessible) = proxy(bus, &app, ACCESSIBLE) else {
            continue;
        };
        let mut pending = Vec::new();
        let children: Vec<Object> = accessible.call("GetChildren", &()).map_err(|_| failed)?;
        pending.extend(children.into_iter().map(|node| (node, 1)));
        while let Some((node, depth)) = pending.pop() {
            if scanned >= 128 || Instant::now() >= deadline {
                return Err(failed);
            }
            scanned += 1;
            if node.0 != app.0 || node.1.as_str() == "/org/a11y/atspi/null" {
                continue;
            }
            if matches_target(bus, &node, target) {
                if matched.replace(node).is_some() {
                    return Err(failed);
                }
            } else if depth < 2
                && let Some(accessible) = proxy(bus, &node, ACCESSIBLE)
            {
                let children: Vec<Object> =
                    accessible.call("GetChildren", &()).map_err(|_| failed)?;
                if children.len() + pending.len() > 128 {
                    return Err(failed);
                }
                pending.extend(children.into_iter().map(|child| (child, depth + 1)));
            }
        }
    }
    matched.ok_or(failed)
}

struct Row {
    parent: Option<usize>,
    matched: bool,
    data: Value,
}

#[derive(Default)]
struct Tree {
    rows: Vec<Row>,
    visited: usize,
    truncated: bool,
}

fn walk(bus: &Connection, root: &Object, query: &WindowQuery, deadline: Instant) -> Tree {
    let mut tree = Tree::default();
    let terms: Vec<_> = query
        .query
        .as_deref()
        .unwrap_or("")
        .split('|')
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .map(str::to_lowercase)
        .collect();
    let mut pending = vec![(root.clone(), 0, None)];
    let mut seen = HashSet::new();
    while let Some((node, depth, parent)) = pending.pop() {
        if tree.visited >= query.max_elements || Instant::now() >= deadline {
            tree.truncated = true;
            break;
        }
        tree.visited += 1;
        if node.0 != root.0
            || node.1.as_str() == "/org/a11y/atspi/null"
            || !seen.insert(node.1.clone())
        {
            continue;
        }
        let Some(accessible) = proxy(bus, &node, ACCESSIBLE) else {
            continue;
        };
        let states: Vec<u32> = accessible.call("GetState", &()).unwrap_or_default();
        if state(&states, STATE_DEFUNCT)
            || depth > 0 && !(state(&states, STATE_SHOWING) && state(&states, STATE_VISIBLE))
        {
            continue;
        }
        let role_id: u32 = accessible.call("GetRole", &()).unwrap_or(0);
        let restricted = matches!(role_id, 0 | PASSWORD_ROLE | UNKNOWN_ROLE);
        let role = clipped(accessible.call("GetRoleName", &()).unwrap_or_default());
        let (label, identifier, value) = if restricted {
            (String::new(), String::new(), String::new())
        } else {
            (
                clipped(accessible.get_property("Name").unwrap_or_default()),
                clipped(accessible.get_property("AccessibleId").unwrap_or_default()),
                read_text(bus, &node, &accessible),
            )
        };
        let frame = extents(bus, &node).map(|(x, y, width, height)| {
            json!({
                "x":x,"y":y,"width":width.max(0),"height":height.max(0)
            })
        });
        let matched = terms.is_empty()
            || [&role, &label, &identifier, &value].iter().any(|field| {
                let field = field.to_lowercase();
                terms.iter().any(|term| field.contains(term))
            });
        let index = tree.rows.len();
        tree.rows.push(Row {
            parent,
            matched,
            data: json!({
                "element_index":index+1,"parent_index":parent.map(|i| i+1),"depth":depth,
                "role":role,"control_type":role_id,"label":label,"identifier":identifier,
                "value":value,"frame":frame
            }),
        });
        if restricted {
            continue;
        }
        let Ok::<Vec<Object>, _>(mut children) = accessible.call("GetChildren", &()) else {
            tree.truncated = true;
            continue;
        };
        let remaining = if depth == query.max_depth {
            0
        } else {
            query
                .max_elements
                .saturating_sub(tree.visited + pending.len())
        };
        tree.truncated |= children.len() > remaining;
        children.truncate(remaining);
        pending.extend(
            children
                .into_iter()
                .rev()
                .map(|child| (child, depth + 1, Some(index))),
        );
    }
    tree
}

fn state(states: &[u32], state: u32) -> bool {
    states
        .get((state / 32) as usize)
        .is_some_and(|bits| bits & (1 << (state % 32)) != 0)
}

fn read_text(bus: &Connection, node: &Object, accessible: &Proxy<'_>) -> String {
    // Older ATK bridges can abort when a client queries Text on a non-text widget.
    let interfaces: Vec<String> = accessible.call("GetInterfaces", &()).unwrap_or_default();
    if !interfaces.iter().any(|interface| interface == TEXT) {
        return String::new();
    }
    let Some(text) = proxy(bus, node, TEXT) else {
        return String::new();
    };
    let count: i32 = text.get_property("CharacterCount").unwrap_or(0);
    if count <= 0 {
        return String::new();
    }
    clipped(
        text.call("GetText", &(0_i32, count.min(MAX_TEXT as i32)))
            .unwrap_or_default(),
    )
}

fn clipped(value: String) -> String {
    value
        .chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .take(MAX_TEXT)
        .collect()
}

fn projection(rows: Vec<Row>) -> Vec<Value> {
    let mut included: Vec<_> = rows.iter().map(|row| row.matched).collect();
    for (index, row) in rows.iter().enumerate().rev() {
        if included[index]
            && let Some(parent) = row.parent
        {
            included[parent] = true;
        }
    }
    rows.into_iter()
        .zip(included)
        .filter_map(|(row, include)| include.then_some(row.data))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_window_frame_matching_to_nearby_positive_bounds() {
        let target = (40, 50, 320, 180);
        assert!(matches_frame((38, 25, 324, 211), target));
        assert!(!matches_frame((450, 50, 320, 180), target));
        assert!(!matches_frame((40, 50, 0, 180), target));
    }

    #[test]
    fn retains_ancestors_of_search_matches() {
        let row = |parent, matched, index| Row {
            parent,
            matched,
            data: json!(index),
        };
        assert_eq!(
            projection(vec![
                row(None, false, 1),
                row(Some(0), false, 2),
                row(Some(0), false, 3),
                row(Some(1), true, 4),
            ]),
            vec![json!(1), json!(2), json!(4)]
        );
    }
}
