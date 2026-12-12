use std::time::{Duration, Instant};

use aiclaw_app_server::computer::{
    InputTarget, Point, ScrollDirection, WindowFrame, WindowInput, valid_window_text,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;
use windows::Win32::{
    Foundation::{HWND, POINT},
    UI::{
        HiDpi::{
            DPI_AWARENESS_CONTEXT, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
            SetThreadDpiAwarenessContext,
        },
        Input::KeyboardAndMouse::{
            GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS,
            KEYBDINPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE,
            MOUSE_EVENT_FLAGS, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_HWHEEL, MOUSEEVENTF_LEFTDOWN,
            MOUSEEVENTF_LEFTUP, MOUSEEVENTF_MOVE, MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP,
            MOUSEEVENTF_VIRTUALDESK, MOUSEEVENTF_WHEEL, MOUSEINPUT, SendInput, VIRTUAL_KEY,
            VK_LBUTTON, VK_RBUTTON,
        },
        WindowsAndMessaging::{
            ES_PASSWORD, GA_ROOT, GUITHREADINFO, GWL_STYLE, GetAncestor, GetClassNameW,
            GetForegroundWindow, GetGUIThreadInfo, GetSystemMetrics, GetWindowLongW,
            GetWindowThreadProcessId, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
            SM_YVIRTUALSCREEN, SetForegroundWindow, WindowFromPoint,
        },
    },
};

struct DpiContext(DPI_AWARENESS_CONTEXT);

impl Drop for DpiContext {
    fn drop(&mut self) {
        unsafe { SetThreadDpiAwarenessContext(self.0) };
    }
}

struct Target<'a> {
    hwnd: HWND,
    pid: u32,
    thread: u32,
    frame: WindowFrame,
    cancel: &'a CancellationToken,
}

impl Target<'_> {
    fn verify(&self) -> Result<(), String> {
        if self.cancel.is_cancelled() {
            return Err("电脑操作已停止".into());
        }
        if unsafe { GetForegroundWindow() } != self.hwnd
            || super::visible_frame(self.hwnd, self.pid, self.thread) != Some(self.frame)
        {
            return Err("目标窗口已移动或失去前台焦点，请重新读取窗口".into());
        }
        Ok(())
    }

    fn verify_point(&self, point: POINT) -> Result<(), String> {
        self.verify()?;
        let hit = unsafe { WindowFromPoint(point) };
        let mut owner = 0;
        unsafe { GetWindowThreadProcessId(hit, Some(&mut owner)) };
        if owner != self.pid || unsafe { GetAncestor(hit, GA_ROOT) } != self.hwnd {
            return Err("操作位置已被其他窗口遮挡，请重新读取窗口".into());
        }
        self.verify()
    }

    fn focus(&self) -> Result<HWND, String> {
        self.verify()?;
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        unsafe { GetGUIThreadInfo(self.thread, &mut info) }
            .map_err(|_| "无法确定目标窗口的键盘焦点")?;
        let mut owner = 0;
        unsafe { GetWindowThreadProcessId(info.hwndFocus, Some(&mut owner)) };
        if owner != self.pid || unsafe { GetAncestor(info.hwndFocus, GA_ROOT) } != self.hwnd {
            return Err("窗口已失去键盘焦点，请重新读取窗口".into());
        }
        self.verify()?;
        Ok(info.hwndFocus)
    }

    fn activate(&self) -> Result<(), String> {
        if unsafe { GetForegroundWindow() } == self.hwnd {
            return self.verify();
        }
        if self.cancel.is_cancelled()
            || super::visible_frame(self.hwnd, self.pid, self.thread) != Some(self.frame)
        {
            return Err("目标窗口已变化或操作已停止".into());
        }
        // Respect Windows foreground restrictions. Never attach to another thread's input queue.
        let _ = unsafe { SetForegroundWindow(self.hwnd) };
        let deadline = Instant::now() + Duration::from_millis(650);
        while !self.cancel.is_cancelled() && Instant::now() < deadline {
            if unsafe { GetForegroundWindow() } == self.hwnd {
                return self.verify();
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        Err("Windows 未能将目标窗口切至前台，未发送输入".into())
    }

    fn screen_point(&self, point: Point) -> Result<POINT, String> {
        if !(0.0..self.frame.width).contains(&point.x)
            || !(0.0..self.frame.height).contains(&point.y)
        {
            return Err("输入坐标在目标窗口之外".into());
        }
        Ok(POINT {
            x: (self.frame.x + point.x.floor()) as i32,
            y: (self.frame.y + point.y.floor()) as i32,
        })
    }
}

pub(super) fn apply(
    address: InputTarget,
    action: WindowInput,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    let dpi = DpiContext(unsafe {
        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
    });
    if dpi.0.is_invalid() {
        return Err("Windows 无法使用物理屏幕坐标".into());
    }
    let (hwnd, thread) = super::target_window(std::process::id(), address.pid, address.window_id)?;
    let frame = super::visible_frame(hwnd, address.pid, thread)
        .ok_or("目标窗口当前不可见，请重新列出窗口")?;
    let target = Target {
        hwnd,
        pid: address.pid,
        thread,
        frame,
        cancel,
    };
    match action {
        WindowInput::Click {
            point,
            count,
            right,
        } => click(&target, point, count, right)?,
        WindowInput::Scroll {
            point,
            direction,
            amount,
        } => scroll(&target, point, direction, amount)?,
        WindowInput::Drag { from, to } => drag(&target, from, to)?,
        WindowInput::Key { key, modifiers } => press_key(&target, &key, &modifiers)?,
        WindowInput::TypeText(text) => type_text(&target, &text)?,
    }
    Ok(json!({
        "pid":address.pid,"window_id":address.window_id,"dispatched":true,"verified":false,
        "message":"Input dispatched after checking the target window. Read the window again to verify the result before repeating any action."
    }))
}

fn click(target: &Target<'_>, point: Point, count: u8, right: bool) -> Result<(), String> {
    let point = target.screen_point(point)?;
    let move_to = absolute_move(point)?;
    let (down, up, button) = if right {
        (MOUSEEVENTF_RIGHTDOWN, MOUSEEVENTF_RIGHTUP, VK_RBUTTON)
    } else {
        (MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, VK_LBUTTON)
    };
    if !(1..=2).contains(&count) {
        return Err("点击次数无效".into());
    }
    let mut events = vec![move_to];
    let release = mouse(up, 0, 0, 0);
    for _ in 0..count {
        events.extend([mouse(down, 0, 0, 0), release]);
    }
    target.activate()?;
    target.verify_point(point)?;
    require_released([button])?;
    let sent = send(&events);
    if sent != events.len() && sent != 0 && sent % 2 == 0 {
        send(&[release]);
    }
    complete(sent, events.len())
}

fn scroll(
    target: &Target<'_>,
    point: Point,
    direction: ScrollDirection,
    amount: u8,
) -> Result<(), String> {
    let point = target.screen_point(point)?;
    let delta = i32::from(amount) * 120;
    let (flag, delta) = match direction {
        ScrollDirection::Up => (MOUSEEVENTF_WHEEL, delta),
        ScrollDirection::Down => (MOUSEEVENTF_WHEEL, -delta),
        ScrollDirection::Left => (MOUSEEVENTF_HWHEEL, -delta),
        ScrollDirection::Right => (MOUSEEVENTF_HWHEEL, delta),
    };
    let events = [absolute_move(point)?, mouse(flag, 0, 0, delta as u32)];
    target.activate()?;
    target.verify_point(point)?;
    complete(send(&events), events.len())
}

fn drag(target: &Target<'_>, from: Point, to: Point) -> Result<(), String> {
    let (from, to) = (target.screen_point(from)?, target.screen_point(to)?);
    if from == to {
        return Err("拖拽起点和终点必须不同".into());
    }
    let start = [absolute_move(from)?, mouse(MOUSEEVENTF_LEFTDOWN, 0, 0, 0)];
    let release = mouse(MOUSEEVENTF_LEFTUP, 0, 0, 0);
    target.activate()?;
    target.verify_point(to)?;
    target.verify_point(from)?;
    require_released([VK_LBUTTON])?;
    complete(send(&start), start.len())?;
    let result = (1..=16).try_for_each(|index| {
        std::thread::sleep(Duration::from_millis(12));
        let point = POINT {
            x: from.x + (to.x - from.x) * index / 16,
            y: from.y + (to.y - from.y) * index / 16,
        };
        let movement = absolute_move(point)?;
        target.verify_point(point)?;
        complete(send(&[movement]), 1)
    });
    let released = complete(send(&[release]), 1);
    result
        .and(released)
        .map_err(|error| format!("{error}。拖拽可能已部分执行，请重新观察窗口"))
}

fn mouse(flags: MOUSE_EVENT_FLAGS, x: i32, y: i32, data: u32) -> INPUT {
    INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 {
            mi: MOUSEINPUT {
                dx: x,
                dy: y,
                mouseData: data,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn absolute_move(point: POINT) -> Result<INPUT, String> {
    let metric = |index| unsafe { GetSystemMetrics(index) };
    let x = normalize(
        point.x,
        metric(SM_XVIRTUALSCREEN),
        metric(SM_CXVIRTUALSCREEN),
    )?;
    let y = normalize(
        point.y,
        metric(SM_YVIRTUALSCREEN),
        metric(SM_CYVIRTUALSCREEN),
    )?;
    Ok(mouse(
        MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK,
        x,
        y,
        0,
    ))
}

fn normalize(point: i32, origin: i32, extent: i32) -> Result<i32, String> {
    let relative = i64::from(point) - i64::from(origin);
    if !(1..=65536).contains(&extent) || !(0..i64::from(extent)).contains(&relative) {
        return Err("输入坐标超出 Windows 虚拟屏幕".into());
    }
    let extent = i64::from(extent);
    Ok(((relative * 65536 + extent - 1) / extent) as i32)
}

fn send(input: &[INPUT]) -> usize {
    unsafe { SendInput(input, size_of::<INPUT>() as i32) as usize }
}

fn complete(sent: usize, expected: usize) -> Result<(), String> {
    match sent {
        count if count == expected => Ok(()),
        0 => Err("Windows 拒绝注入输入，请检查目标窗口与应用权限".into()),
        _ => Err("Windows 只发送了部分输入，请重新观察窗口".into()),
    }
}

fn require_released(keys: impl IntoIterator<Item = VIRTUAL_KEY>) -> Result<(), String> {
    if keys
        .into_iter()
        .any(|key| unsafe { GetAsyncKeyState(i32::from(key.0)) } < 0)
    {
        return Err("检测到相关按键或鼠标按钮处于按下状态，请释放后重试".into());
    }
    Ok(())
}

fn keyboard(key: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: key,
                wScan: scan,
                dwFlags: flags,
                ..Default::default()
            },
        },
    }
}

fn press_key(target: &Target<'_>, name: &str, modifiers: &[String]) -> Result<(), String> {
    let primary = virtual_key(name).ok_or("Windows 不支持这个按键名称")?;
    let keys = modifiers
        .iter()
        .map(|name| match name.as_str() {
            "cmd" => Ok(VIRTUAL_KEY(0x5b)),
            "shift" => Ok(VIRTUAL_KEY(0x10)),
            "ctrl" => Ok(VIRTUAL_KEY(0x11)),
            "alt" => Ok(VIRTUAL_KEY(0x12)),
            _ => Err("无效的组合键修饰符"),
        })
        .chain(std::iter::once(Ok(primary)))
        .collect::<Result<Vec<_>, _>>()?;
    let make = |key: &VIRTUAL_KEY, up| {
        let mut flags = KEYBD_EVENT_FLAGS(0);
        if matches!(key.0, 0x21..=0x28 | 0x2e | 0x5b) {
            flags |= KEYEVENTF_EXTENDEDKEY;
        }
        if up {
            flags |= KEYEVENTF_KEYUP;
        }
        keyboard(*key, 0, flags)
    };
    let events = keys
        .iter()
        .map(|key| make(key, false))
        .chain(keys.iter().rev().map(|key| make(key, true)))
        .collect::<Vec<_>>();
    target.activate()?;
    target.focus()?;
    require_released(keys.iter().copied().chain([
        VIRTUAL_KEY(0x10),
        VIRTUAL_KEY(0x11),
        VIRTUAL_KEY(0x12),
        VIRTUAL_KEY(0x5b),
        VIRTUAL_KEY(0x5c),
    ]))?;
    let sent = send(&events);
    if sent != events.len() && sent != 0 {
        let still_down = sent.min(events.len() - sent);
        send(&events[events.len() - still_down..]);
    }
    complete(sent, events.len())
}

fn virtual_key(name: &str) -> Option<VIRTUAL_KEY> {
    let code = match name {
        "enter" | "return" => 0x0d,
        "tab" => 0x09,
        "space" => 0x20,
        "backspace" => 0x08,
        "escape" | "esc" => 0x1b,
        "home" => 0x24,
        "pageup" | "page_up" => 0x21,
        "delete" => 0x2e,
        "end" => 0x23,
        "pagedown" | "page_down" => 0x22,
        "left" | "arrowleft" => 0x25,
        "right" | "arrowright" => 0x27,
        "down" | "arrowdown" => 0x28,
        "up" | "arrowup" => 0x26,
        _ => match name.as_bytes() {
            [code @ (b'a'..=b'z' | b'0'..=b'9')] => u16::from(code.to_ascii_uppercase()),
            _ => return None,
        },
    };
    Some(VIRTUAL_KEY(code))
}

fn type_text(target: &Target<'_>, text: &str) -> Result<(), String> {
    if !valid_window_text(text) {
        return Err("输入文字为空、过长或包含不支持的控制字符".into());
    }
    target.activate()?;
    let field = target.focus()?;
    let mut class = [0; 256];
    let len = unsafe { GetClassNameW(field, &mut class) };
    let class = String::from_utf16_lossy(&class[..len.max(0) as usize]).to_ascii_lowercase();
    if class.contains("edit") && unsafe { GetWindowLongW(field, GWL_STYLE) } & ES_PASSWORD != 0 {
        return Err("不支持向密码输入框发送文字".into());
    }
    for ch in text.chars() {
        if target.focus()? != field {
            return Err("文字焦点已变化。文字可能已部分输入，请重新观察窗口".into());
        }
        let mut buffer = [0; 2];
        let events = ch
            .encode_utf16(&mut buffer)
            .iter()
            .flat_map(|unit| {
                [KEYEVENTF_UNICODE, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP]
                    .map(|flags| keyboard(VIRTUAL_KEY(0), *unit, flags))
            })
            .collect::<Vec<_>>();
        let sent = send(&events);
        if sent < events.len() && sent % 2 == 1 {
            send(&events[sent..=sent]);
        }
        complete(sent, events.len())?;
    }
    Ok(())
}
