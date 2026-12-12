use std::time::{Duration, Instant};

use aiclaw_app_server::computer::{InputTarget, Point, ScrollDirection, WindowFrame, WindowInput};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use x11rb::{
    CURRENT_TIME, NONE,
    connection::Connection,
    protocol::{
        xproto::{
            BUTTON_PRESS_EVENT, BUTTON_RELEASE_EVENT, ClientMessageEvent, ConnectionExt, EventMask,
            KEY_PRESS_EVENT, KEY_RELEASE_EVENT, MOTION_NOTIFY_EVENT, Window,
        },
        xtest,
    },
    rust_connection::RustConnection,
};

const X11_ERROR: &str = "X11 输入请求失败，请重新观察窗口";
const CHANGED: &str = "X11 目标窗口已变化或失去焦点，请重新读取窗口";
const COVERED: &str = "X11 输入位置被其他窗口遮挡，请重新读取窗口";

#[derive(Clone, Copy, PartialEq)]
struct Position {
    x: i16,
    y: i16,
}

struct Target<'a> {
    connection: &'a RustConnection,
    root: Window,
    address: InputTarget,
    frame: WindowFrame,
    cancel: &'a CancellationToken,
}

impl Target<'_> {
    fn check_frame(&self) -> Result<(), String> {
        if self.cancel.is_cancelled() {
            return Err("电脑操作已停止".into());
        }
        if super::visible_frame(
            self.connection,
            self.root,
            self.address.window_id,
            self.address.pid,
        ) != Some(self.frame)
        {
            return Err(CHANGED.into());
        }
        Ok(())
    }

    fn owns(&self, window: Window) -> bool {
        belongs_to_window(self.connection, self.root, self.address, window)
    }

    fn focused(&self) -> bool {
        window_has_focus(self.connection, self.root, self.address)
    }
    fn verify_focus(&self) -> Result<(), String> {
        self.check_frame()?;
        if !self.focused() {
            return Err(CHANGED.into());
        }
        Ok(())
    }

    fn activate(&self) -> Result<(), String> {
        self.check_frame()?;
        if self.focused() {
            return Ok(());
        }
        let atom = self
            .connection
            .intern_atom(true, b"_NET_ACTIVE_WINDOW")
            .map_err(|_| X11_ERROR)?
            .reply()
            .map_err(|_| X11_ERROR)?
            .atom;
        if atom == NONE {
            return Err("X11 窗口管理器未提供前台切换，请先激活目标窗口".into());
        }
        let event =
            ClientMessageEvent::new(32, self.address.window_id, atom, [1, CURRENT_TIME, 0, 0, 0]);
        self.connection
            .send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            )
            .map_err(|_| X11_ERROR)?
            .check()
            .map_err(|_| X11_ERROR)?;
        let deadline = Instant::now() + Duration::from_millis(650);
        while !self.cancel.is_cancelled() && Instant::now() < deadline {
            if self.focused() {
                return self.check_frame();
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Err("X11 未能将目标窗口切至前台，未发送输入".into())
    }

    fn point(&self, point: Point) -> Result<Position, String> {
        let convert = |value: f64, start: f64, extent: f64| {
            if !(0.0..extent).contains(&value) {
                return Err("输入坐标在 X11 窗口之外");
            }
            i16::try_from((start + value.floor()) as i32).map_err(|_| "输入坐标超出 X11 屏幕范围")
        };
        Ok(Position {
            x: convert(point.x, self.frame.x, self.frame.width)?,
            y: convert(point.y, self.frame.y, self.frame.height)?,
        })
    }

    fn hit(&self, point: Position) -> Result<(), String> {
        let mut window = self.root;
        for _ in 0..32 {
            let reply = self
                .connection
                .translate_coordinates(self.root, window, point.x, point.y)
                .map_err(|_| X11_ERROR)?
                .reply()
                .map_err(|_| X11_ERROR)?;
            if !reply.same_screen {
                break;
            }
            if reply.child == NONE {
                return if self.owns(window) {
                    Ok(())
                } else {
                    Err(COVERED.into())
                };
            }
            window = reply.child;
        }
        Err(COVERED.into())
    }

    fn send(&self, kind: u8, detail: u8, point: Option<Position>) -> Result<(), String> {
        let (root, x, y) = if let Some(point) = point {
            (self.root, point.x, point.y)
        } else {
            (NONE, 0, 0)
        };
        xtest::fake_input(self.connection, kind, detail, CURRENT_TIME, root, x, y, 0)
            .map_err(|_| X11_ERROR)?
            .check()
            .map_err(|_| X11_ERROR.into())
    }

    fn move_pointer(&self, point: Position) -> Result<(), String> {
        self.verify_focus()?;
        self.hit(point)?;
        self.send(MOTION_NOTIFY_EVENT, 0, Some(point))?;
        self.verify_focus()?;
        let pointer = self
            .connection
            .query_pointer(self.root)
            .map_err(|_| X11_ERROR)?
            .reply()
            .map_err(|_| X11_ERROR)?;
        if !pointer.same_screen || pointer.root_x != point.x || pointer.root_y != point.y {
            return Err("X11 指针已移动，未发送下一步输入".into());
        }
        self.hit(point)
    }

    fn mouse_released(&self) -> Result<(), String> {
        let pointer = self
            .connection
            .query_pointer(self.root)
            .map_err(|_| X11_ERROR)?
            .reply()
            .map_err(|_| X11_ERROR)?;
        if u16::from(pointer.mask) & 0x1f00 != 0 {
            return Err("检测到鼠标按钮处于按下状态，请释放后重试".into());
        }
        Ok(())
    }
}

fn belongs_to_window(
    connection: &RustConnection,
    root: Window,
    address: InputTarget,
    mut window: Window,
) -> bool {
    if window <= 1 || window == root || super::owner_pid(connection, window) != Some(address.pid) {
        return false;
    }
    for _ in 0..32 {
        if window == address.window_id {
            return true;
        }
        let parent = connection
            .query_tree(window)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|tree| tree.parent);
        match parent {
            Some(parent) if parent > 1 && parent != root => window = parent,
            _ => return false,
        }
    }
    false
}

pub(super) fn window_has_focus(
    connection: &RustConnection,
    root: Window,
    address: InputTarget,
) -> bool {
    connection
        .get_input_focus()
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some_and(|reply| belongs_to_window(connection, root, address, reply.focus))
}

pub(super) fn activate_for_text(
    connection: &RustConnection,
    root: Window,
    address: InputTarget,
) -> Result<(), String> {
    let frame =
        super::visible_frame(connection, root, address.window_id, address.pid).ok_or(CHANGED)?;
    Target {
        connection,
        root,
        address,
        frame,
        cancel: &CancellationToken::new(),
    }
    .activate()
}

pub(super) fn apply(
    address: InputTarget,
    action: WindowInput,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    if cancel.is_cancelled() {
        return Err("电脑操作已停止".into());
    }
    if address.pid == 0 || address.pid == std::process::id() || address.window_id == 0 {
        return Err("X11 目标窗口参数无效".into());
    }
    let (connection, root) = super::connect()?;
    let atoms = super::Atoms::load(&connection).ok_or("X11 窗口属性不可读取")?;
    let (candidates, _) = super::candidates(&connection, root, &atoms)?;
    if !candidates.contains(&address.window_id)
        || super::app_name(address.pid, super::current_uid()?).is_none()
    {
        return Err("X11 目标窗口不属于可读取的当前用户进程".into());
    }
    let frame = super::visible_frame(&connection, root, address.window_id, address.pid)
        .ok_or("目标 X11 窗口不可见或与进程不匹配")?;
    xtest::get_version(&connection, 2, 2)
        .ok()
        .and_then(|request| request.reply().ok())
        .filter(|version| version.major_version >= 2)
        .ok_or("当前 X11 显示未提供 XTEST 输入扩展")?;
    let target = Target {
        connection: &connection,
        root,
        address,
        frame,
        cancel,
    };
    match action {
        WindowInput::Click {
            point,
            count,
            right,
        } => {
            if !(1..=2).contains(&count) {
                return Err("点击次数无效".into());
            }
            button(&target, point, if right { 3 } else { 1 }, count)?;
        }
        WindowInput::Scroll {
            point,
            direction,
            amount,
        } => {
            if !(1..=20).contains(&amount) {
                return Err("滚动行数无效".into());
            }
            let wheel = match direction {
                ScrollDirection::Up => 4,
                ScrollDirection::Down => 5,
                ScrollDirection::Left => 6,
                ScrollDirection::Right => 7,
            };
            button(&target, point, wheel, amount)?;
        }
        WindowInput::Drag { from, to } => drag(&target, from, to)?,
        WindowInput::Key { key, modifiers } => press_key(&target, &key, &modifiers)?,
        WindowInput::TypeText(_) => return Err("当前系统暂不支持向焦点输入文字".into()),
    }
    Ok(json!({
        "pid":address.pid,"window_id":address.window_id,"dispatched":true,"verified":false,
        "message":"Input dispatched after checking the target window. Read the window again to verify the result before repeating any action."
    }))
}

fn button(target: &Target<'_>, point: Point, button: u8, count: u8) -> Result<(), String> {
    let point = target.point(point)?;
    target.activate()?;
    target.mouse_released()?;
    for _ in 0..count {
        target.move_pointer(point)?;
        target.check_frame()?;
        target.send(BUTTON_PRESS_EVENT, button, None)?;
        target.send(BUTTON_RELEASE_EVENT, button, None)?;
    }
    Ok(())
}

fn drag(target: &Target<'_>, from: Point, to: Point) -> Result<(), String> {
    let (from, to) = (target.point(from)?, target.point(to)?);
    if from == to {
        return Err("拖拽起点和终点必须不同".into());
    }
    target.activate()?;
    target.mouse_released()?;
    target.hit(to)?;
    target.move_pointer(from)?;
    target.send(BUTTON_PRESS_EVENT, 1, None)?;
    let moved = (1..=16).try_for_each(|index| {
        std::thread::sleep(Duration::from_millis(12));
        let interpolate = |from, to| {
            let (from, to) = (i32::from(from), i32::from(to));
            (from + (to - from) * index / 16) as i16
        };
        target.move_pointer(Position {
            x: interpolate(from.x, to.x),
            y: interpolate(from.y, to.y),
        })
    });
    let released = target.send(BUTTON_RELEASE_EVENT, 1, None);
    moved
        .and(released)
        .map_err(|error| format!("{error}。拖拽可能已部分执行，请重新观察窗口"))
}

fn press_key(target: &Target<'_>, key: &str, modifiers: &[String]) -> Result<(), String> {
    let setup = target.connection.setup();
    let first = setup.min_keycode;
    let count = setup.max_keycode - first + 1;
    let mapping = target
        .connection
        .get_keyboard_mapping(first, count)
        .map_err(|_| X11_ERROR)?
        .reply()
        .map_err(|_| X11_ERROR)?;
    let stride = usize::from(mapping.keysyms_per_keycode);
    if stride == 0 {
        return Err("X11 键盘映射不可用".into());
    }
    let code = |keysym| {
        mapping
            .keysyms
            .chunks_exact(stride)
            .position(|symbols| symbols[0] == keysym)
            .and_then(|index| u8::try_from(index).ok()?.checked_add(first))
            .ok_or("当前 X11 键盘映射没有该按键")
    };
    let mut keys = Vec::with_capacity(modifiers.len() + 1);
    for modifier in modifiers {
        let symbol = match modifier.as_str() {
            "cmd" => 0xffeb,
            "shift" => 0xffe1,
            "ctrl" => 0xffe3,
            "alt" => 0xffe9,
            _ => return Err("无效的 X11 修饰键".into()),
        };
        keys.push(code(symbol)?);
    }
    keys.push(code(keysym(key).ok_or("X11 不支持这个按键名称")?)?);
    target.activate()?;
    target.verify_focus()?;
    let pressed = target
        .connection
        .query_keymap()
        .map_err(|_| X11_ERROR)?
        .reply()
        .map_err(|_| X11_ERROR)?;
    if pressed.keys.iter().any(|byte| *byte != 0) {
        return Err("检测到键盘按键处于按下状态，请释放后重试".into());
    }
    let mut held = Vec::new();
    let pressed = keys.into_iter().try_for_each(|key| {
        target.verify_focus()?;
        target.send(KEY_PRESS_EVENT, key, None)?;
        held.push(key);
        Ok::<_, String>(())
    });
    let mut result = pressed;
    for key in held.into_iter().rev() {
        result = result.and(target.send(KEY_RELEASE_EVENT, key, None));
    }
    result
}

fn keysym(name: &str) -> Option<u32> {
    Some(match name {
        "enter" | "return" => 0xff0d,
        "tab" => 0xff09,
        "space" => 0x20,
        "backspace" => 0xff08,
        "escape" | "esc" => 0xff1b,
        "home" => 0xff50,
        "pageup" | "page_up" => 0xff55,
        "delete" => 0xffff,
        "end" => 0xff57,
        "pagedown" | "page_down" => 0xff56,
        "left" | "arrowleft" => 0xff51,
        "right" | "arrowright" => 0xff53,
        "down" | "arrowdown" => 0xff54,
        "up" | "arrowup" => 0xff52,
        _ => match name.as_bytes() {
            [code @ (b'a'..=b'z' | b'0'..=b'9')] => u32::from(*code),
            _ => return None,
        },
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{BufRead, BufReader, Write},
        process::{Child, Command, Stdio},
        sync::mpsc,
        thread,
    };
    use x11rb::protocol::{
        Event,
        xproto::{CreateWindowAux, InputFocus, WindowClass},
    };

    struct ChildFixture(Child);

    impl Drop for ChildFixture {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    #[ignore = "launched by the isolated X11 input test"]
    fn x11_input_fixture_worker() {
        if std::env::var_os("AICLAW_X11_INPUT_FIXTURE").is_none() {
            return;
        }
        let (connection, root) = super::super::connect().unwrap();
        let id = connection.generate_id().unwrap();
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                id,
                root,
                60,
                70,
                320,
                220,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().event_mask(
                    EventMask::BUTTON_PRESS
                        | EventMask::BUTTON_RELEASE
                        | EventMask::KEY_PRESS
                        | EventMask::BUTTON_MOTION,
                ),
            )
            .unwrap()
            .check()
            .unwrap();
        connection.map_window(id).unwrap().check().unwrap();
        connection
            .set_input_focus(InputFocus::PARENT, id, CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        println!("fixture-window:{id}");
        std::io::stdout().flush().unwrap();
        loop {
            match connection.wait_for_event().unwrap() {
                Event::ButtonPress(event) => println!("fixture-button:{}", event.detail),
                Event::ButtonRelease(event) => {
                    println!("fixture-release:{}:{}", event.detail, event.event_x)
                }
                Event::KeyPress(event) => println!("fixture-key:{}", event.detail),
                _ => continue,
            }
            std::io::stdout().flush().unwrap();
        }
    }

    #[test]
    #[ignore = "requires an isolated Xvfb display"]
    fn verifies_x11_foreground_input() {
        let mut fixture = ChildFixture(
            Command::new(std::env::current_exe().unwrap())
                .args(["x11_input_fixture_worker", "--ignored", "--nocapture"])
                .env("AICLAW_X11_INPUT_FIXTURE", "1")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .spawn()
                .unwrap(),
        );
        let (sender, messages) = mpsc::channel();
        let stdout = fixture.0.stdout.take().unwrap();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        let next_event = || loop {
            let line = messages
                .recv_timeout(Duration::from_secs(8))
                .expect("fixture produced no output");
            if line.starts_with("fixture-") {
                break line;
            }
        };
        let id = next_event()
            .strip_prefix("fixture-window:")
            .unwrap()
            .parse()
            .unwrap();
        let address = InputTarget {
            pid: fixture.0.id(),
            window_id: id,
        };
        let cancel = CancellationToken::new();
        let point = Point { x: 20.0, y: 25.0 };
        let click = || WindowInput::Click {
            point,
            count: 1,
            right: false,
        };
        assert!(
            apply(
                InputTarget {
                    pid: address.pid + 1,
                    ..address
                },
                click(),
                &cancel
            )
            .is_err()
        );

        let (connection, root) = super::super::connect().unwrap();
        let blocker = connection.generate_id().unwrap();
        connection
            .create_window(
                x11rb::COPY_DEPTH_FROM_PARENT,
                blocker,
                root,
                65,
                75,
                80,
                80,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap()
            .check()
            .unwrap();
        connection.map_window(blocker).unwrap().check().unwrap();
        assert!(
            apply(address, click(), &cancel)
                .unwrap_err()
                .contains("遮挡")
        );
        connection.destroy_window(blocker).unwrap().check().unwrap();

        assert_eq!(
            apply(address, click(), &cancel).unwrap()["dispatched"],
            true
        );
        assert_eq!(next_event(), "fixture-button:1");
        assert_eq!(next_event(), "fixture-release:1:20");
        apply(
            address,
            WindowInput::Scroll {
                point,
                direction: ScrollDirection::Down,
                amount: 1,
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(next_event(), "fixture-button:5");
        assert_eq!(next_event(), "fixture-release:5:20");
        apply(
            address,
            WindowInput::Drag {
                from: point,
                to: Point { x: 180.0, y: 25.0 },
            },
            &cancel,
        )
        .unwrap();
        assert_eq!(next_event(), "fixture-button:1");
        assert_eq!(next_event(), "fixture-release:1:180");
        apply(
            address,
            WindowInput::Key {
                key: "a".into(),
                modifiers: Vec::new(),
            },
            &cancel,
        )
        .unwrap();
        assert!(next_event().starts_with("fixture-key:"));
        cancel.cancel();
        assert!(apply(address, click(), &cancel).is_err());
    }
}
