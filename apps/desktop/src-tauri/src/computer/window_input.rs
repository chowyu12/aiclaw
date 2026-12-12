use std::time::Duration;

use aiclaw_app_server::computer::{
    InputTarget, Point, ScrollDirection, WindowInput, valid_window_text,
};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventSource, CGEventSourceStateID, CGEventTapLocation,
    CGEventType, CGMouseButton, CGPreflightPostEventAccess, CGScrollEventUnit,
};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

pub(super) fn apply(
    target: InputTarget,
    input: WindowInput,
    cancel: &CancellationToken,
) -> Result<Value, String> {
    if !CGPreflightPostEventAccess() {
        return Err("macOS 未授予向其他应用发送输入的权限".into());
    }
    let keyboard = matches!(input, WindowInput::Key { .. });
    let frame = super::accessibility::input_frame(target.pid, target.window_id, cancel)?;
    let (events, pointer) = match input {
        WindowInput::Click {
            point,
            count,
            right,
        } => {
            let point = screen_point(frame, point)?;
            (clicks(point, count, right)?, Some(point))
        }
        WindowInput::Scroll {
            point,
            direction,
            amount,
        } => {
            let point = screen_point(frame, point)?;
            (vec![scroll(point, direction, amount)?], Some(point))
        }
        WindowInput::Key { key, modifiers } => (keys(&key, &modifiers)?, None),
        WindowInput::Drag { from, to } => {
            drag(
                target,
                frame,
                screen_point(frame, from)?,
                screen_point(frame, to)?,
                cancel,
            )?;
            return Ok(receipt(target));
        }
        WindowInput::TypeText(text) => {
            type_text(target, frame, &text, cancel)?;
            return Ok(receipt(target));
        }
    };
    super::accessibility::activate_input_window(
        target.pid,
        target.window_id,
        frame,
        keyboard,
        cancel,
    )?;
    // Build complete down/up pairs before checking the target again.
    if super::accessibility::foreground_input_frame(target.pid, target.window_id, keyboard, cancel)?
        != frame
    {
        return Err("目标窗口已移动，请重新读取窗口".into());
    }
    if let Some(point) = pointer {
        super::accessibility::verify_pointer_target(
            target.pid,
            target.window_id,
            frame,
            point,
            cancel,
        )?;
    }
    if cancel.is_cancelled() {
        return Err("电脑操作已停止".into());
    }
    for event in &events {
        if pointer.is_some() {
            // Posting directly to a PID leaves AppKit mouse events without a window.
            post_pointer(event);
        } else {
            CGEvent::post_to_pid(target.pid as i32, Some(event));
        }
    }
    Ok(receipt(target))
}

fn receipt(target: InputTarget) -> Value {
    json!({"pid":target.pid,"window_id":target.window_id,"dispatched":true,"verified":false,
        "message":"Input dispatched after checking the target window. Read the window again to verify the result before repeating any action."})
}

fn post_pointer(event: &CGEvent) {
    CGEvent::post(CGEventTapLocation::SessionEventTap, Some(event));
}

fn drag(
    target: InputTarget,
    frame: CGRect,
    from: CGPoint,
    to: CGPoint,
    cancel: &CancellationToken,
) -> Result<(), String> {
    if from == to {
        return Err("拖拽起点和终点必须不同".into());
    }
    const DRAG_STEPS: u8 = 16;
    let mouse = |kind, point| {
        let event = CGEvent::new_mouse_event(None, kind, point, CGMouseButton::Left)
            .ok_or("无法创建拖拽事件")?;
        CGEvent::set_flags(Some(&event), CGEventFlags::empty());
        Ok::<_, String>(event)
    };
    let down = mouse(CGEventType::LeftMouseDown, from)?;
    let up = mouse(CGEventType::LeftMouseUp, from)?;
    let steps = (1..=DRAG_STEPS)
        .map(|step| {
            let t = f64::from(step) / f64::from(DRAG_STEPS);
            let point = CGPoint::new(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t);
            Ok((point, mouse(CGEventType::LeftMouseDragged, point)?))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let verify = |point| {
        super::accessibility::verify_pointer_target(
            target.pid,
            target.window_id,
            frame,
            point,
            cancel,
        )?;
        if cancel.is_cancelled() {
            return Err("电脑操作已停止".into());
        }
        Ok::<_, String>(())
    };
    super::accessibility::activate_input_window(
        target.pid,
        target.window_id,
        frame,
        false,
        cancel,
    )?;
    verify(to)?;
    verify(from)?;
    post_pointer(&down);
    let mut last = from;
    let result = steps.iter().try_for_each(|(point, event)| {
        std::thread::sleep(Duration::from_millis(10));
        verify(*point)?;
        post_pointer(event);
        last = *point;
        Ok::<_, String>(())
    });
    // A press always gets a matching release, even if a later step was stopped.
    CGEvent::set_location(Some(&up), last);
    post_pointer(&up);
    result.map_err(|error| format!("{error}。拖拽可能已部分执行，请重新观察窗口"))
}

fn type_text(
    target: InputTarget,
    frame: CGRect,
    text: &str,
    cancel: &CancellationToken,
) -> Result<(), String> {
    if !valid_window_text(text) {
        return Err("输入文字为空、过长或包含不支持的控制字符".into());
    }
    let pairs = unicode_events(text)?;
    super::accessibility::activate_input_window(target.pid, target.window_id, frame, true, cancel)?;
    let check_focus =
        || super::accessibility::text_focus(target.pid, target.window_id, frame, cancel);
    let field = check_focus()?;
    for (index, pair) in pairs.iter().enumerate() {
        let focus = if index == 0 {
            Ok(field.clone())
        } else {
            check_focus()
        };
        match focus {
            Ok(current) if current == field && !cancel.is_cancelled() => {}
            Err(error) if index > 0 => {
                return Err(format!("{error}。文字可能已部分输入，请重新观察窗口"));
            }
            _ if index > 0 => {
                return Err("焦点已变化或操作已停止。文字可能已部分输入，请重新观察窗口".into());
            }
            _ => return Err("电脑操作已停止".into()),
        }
        for event in pair {
            CGEvent::post_to_pid(target.pid as i32, Some(event));
        }
    }
    Ok(())
}

fn unicode_events(text: &str) -> Result<Vec<[CFRetained<CGEvent>; 2]>, String> {
    let units = text.encode_utf16().collect::<Vec<_>>();
    let mut offset = 0;
    let mut pairs = Vec::new();
    while offset < units.len() {
        let mut end = (offset + 16).min(units.len());
        if (0xd800..=0xdbff).contains(&units[end - 1]) {
            end -= 1;
        }
        let chunk = &units[offset..end];
        let event = |pressed| {
            let event =
                CGEvent::new_keyboard_event(None, 0, pressed).ok_or("无法创建文字输入事件")?;
            CGEvent::set_flags(Some(&event), CGEventFlags::empty());
            // CoreGraphics copies the supplied UTF-16 buffer into the event.
            unsafe {
                CGEvent::keyboard_set_unicode_string(
                    Some(&event),
                    chunk.len() as _,
                    chunk.as_ptr(),
                );
            }
            Ok::<_, String>(event)
        };
        pairs.push([event(true)?, event(false)?]);
        offset = end;
    }
    Ok(pairs)
}

fn screen_point(frame: CGRect, point: Point) -> Result<CGPoint, String> {
    if !point.x.is_finite()
        || !point.y.is_finite()
        || !(0.0..frame.size.width).contains(&point.x)
        || !(0.0..frame.size.height).contains(&point.y)
    {
        return Err("输入坐标在目标窗口之外".into());
    }
    let x = frame.origin.x + point.x;
    let y = frame.origin.y + point.y;
    if !x.is_finite() || !y.is_finite() {
        return Err("窗口位置无效".into());
    }
    Ok(CGPoint::new(x, y))
}

fn clicks(point: CGPoint, count: u8, right: bool) -> Result<Vec<CFRetained<CGEvent>>, String> {
    if !(1..=2).contains(&count) {
        return Err("点击次数无效".into());
    }
    let (button, down, up) = if right {
        (
            CGMouseButton::Right,
            CGEventType::RightMouseDown,
            CGEventType::RightMouseUp,
        )
    } else {
        (
            CGMouseButton::Left,
            CGEventType::LeftMouseDown,
            CGEventType::LeftMouseUp,
        )
    };
    let mut events = Vec::new();
    for click in 1..=count {
        for kind in [down, up] {
            let event = CGEvent::new_mouse_event(None, kind, point, button)
                .ok_or_else(|| "无法创建鼠标事件".to_owned())?;
            CGEvent::set_integer_value_field(
                Some(&event),
                CGEventField::MouseEventClickState,
                click.into(),
            );
            events.push(event);
        }
    }
    Ok(events)
}

fn scroll(
    point: CGPoint,
    direction: ScrollDirection,
    amount: u8,
) -> Result<CFRetained<CGEvent>, String> {
    let amount = i32::from(amount);
    let (vertical, horizontal) = match direction {
        ScrollDirection::Up => (amount, 0),
        ScrollDirection::Down => (-amount, 0),
        ScrollDirection::Left => (0, amount),
        ScrollDirection::Right => (0, -amount),
    };
    let event =
        CGEvent::new_scroll_wheel_event2(None, CGScrollEventUnit::Line, 2, vertical, horizontal, 0)
            .ok_or_else(|| "无法创建滚轮事件".to_owned())?;
    CGEvent::set_location(Some(&event), point);
    Ok(event)
}

fn keys(key: &str, modifiers: &[String]) -> Result<Vec<CFRetained<CGEvent>>, String> {
    Ok(key_pair(key, modifiers, None)?.into())
}

pub(super) fn background_key_pair(
    key: &str,
    modifiers: &[String],
) -> Result<[CFRetained<CGEvent>; 2], String> {
    let source =
        CGEventSource::new(CGEventSourceStateID::Private).ok_or("无法创建后台按键的私有事件源")?;
    let [down, up] = key_pair(key, modifiers, Some(&source))?;
    CGEvent::set_flags(Some(&up), CGEventFlags::empty());
    CGEvent::set_integer_value_field(Some(&down), CGEventField::KeyboardEventAutorepeat, 0);
    Ok([down, up])
}

fn key_pair(
    key: &str,
    modifiers: &[String],
    source: Option<&CGEventSource>,
) -> Result<[CFRetained<CGEvent>; 2], String> {
    let key = key_code(key).ok_or("当前不支持这个按键名称")?;
    let mut flags = CGEventFlags::empty();
    for modifier in modifiers {
        flags |= match modifier.as_str() {
            "cmd" => CGEventFlags::MaskCommand,
            "shift" => CGEventFlags::MaskShift,
            "ctrl" => CGEventFlags::MaskControl,
            "alt" => CGEventFlags::MaskAlternate,
            _ => return Err("不支持的组合键修饰符".into()),
        };
    }
    let event = |pressed| {
        let event = CGEvent::new_keyboard_event(source, key, pressed).ok_or("无法创建键盘事件")?;
        CGEvent::set_flags(Some(&event), flags);
        Ok::<_, String>(event)
    };
    Ok([event(true)?, event(false)?])
}

// macOS virtual key codes for the ANSI keyboard positions.
fn key_code(key: &str) -> Option<u16> {
    Some(match key {
        "a" => 0,
        "s" => 1,
        "d" => 2,
        "f" => 3,
        "h" => 4,
        "g" => 5,
        "z" => 6,
        "x" => 7,
        "c" => 8,
        "v" => 9,
        "b" => 11,
        "q" => 12,
        "w" => 13,
        "e" => 14,
        "r" => 15,
        "y" => 16,
        "t" => 17,
        "1" => 18,
        "2" => 19,
        "3" => 20,
        "4" => 21,
        "6" => 22,
        "5" => 23,
        "9" => 25,
        "7" => 26,
        "8" => 28,
        "0" => 29,
        "o" => 31,
        "u" => 32,
        "i" => 34,
        "p" => 35,
        "enter" | "return" => 36,
        "l" => 37,
        "j" => 38,
        "k" => 40,
        "n" => 45,
        "m" => 46,
        "tab" => 48,
        "space" => 49,
        "backspace" => 51,
        "escape" | "esc" => 53,
        "home" => 115,
        "pageup" | "page_up" => 116,
        "delete" => 117,
        "end" => 119,
        "pagedown" | "page_down" => 121,
        "left" | "arrowleft" => 123,
        "right" | "arrowright" => 124,
        "down" | "arrowdown" => 125,
        "up" | "arrowup" => 126,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_core_foundation::CGSize;

    fn fixture_target() -> InputTarget {
        let read = |name| std::env::var(name).unwrap().parse::<u32>().unwrap();
        InputTarget {
            pid: read("AICLAW_COMPUTER_FIXTURE_PID"),
            window_id: read("AICLAW_COMPUTER_FIXTURE_WINDOW"),
        }
    }

    #[test]
    #[ignore = "requires a logged-in macOS session and a controlled foreground window"]
    fn posts_input_to_a_controlled_appkit_window() {
        let target = fixture_target();
        let cancelled = CancellationToken::new();
        cancelled.cancel();
        let click = || WindowInput::Click {
            point: Point { x: 70.0, y: 80.0 },
            count: 1,
            right: false,
        };
        assert!(apply(target, click(), &cancelled).is_err());
        let stop = CancellationToken::new();
        let not_the_owner = InputTarget {
            pid: target.pid + 1,
            ..target
        };
        assert!(apply(not_the_owner, click(), &stop).is_err());
        assert!(apply(target, click(), &stop).unwrap()["dispatched"] == true);
        for (count, right) in [(2, false), (1, true)] {
            let input = WindowInput::Click {
                point: Point { x: 70.0, y: 80.0 },
                count,
                right,
            };
            assert!(apply(target, input, &stop).unwrap()["dispatched"] == true);
        }
        assert!(
            apply(
                target,
                WindowInput::Scroll {
                    point: Point { x: 70.0, y: 80.0 },
                    direction: ScrollDirection::Down,
                    amount: 2,
                },
                &stop,
            )
            .unwrap()["dispatched"]
                == true
        );
        assert!(
            apply(
                target,
                WindowInput::Key {
                    key: "a".into(),
                    modifiers: Vec::new(),
                },
                &stop
            )
            .unwrap()["dispatched"]
                == true
        );
    }

    #[test]
    #[ignore = "requires a controlled macOS window beneath a clickable overlay"]
    fn refuses_to_click_a_covered_window() {
        let target = fixture_target();
        let input = WindowInput::Click {
            point: Point { x: 70.0, y: 80.0 },
            count: 1,
            right: false,
        };
        let error = apply(target, input, &CancellationToken::new()).unwrap_err();
        assert!(error.contains("被其他窗口遮挡"), "{error}");
    }

    #[test]
    #[ignore = "requires a controlled macOS window prepared to record mouse drags"]
    fn drags_inside_a_controlled_appkit_window() {
        let input = WindowInput::Drag {
            from: Point { x: 70.0, y: 80.0 },
            to: Point { x: 200.0, y: 110.0 },
        };
        assert!(
            apply(fixture_target(), input, &CancellationToken::new()).unwrap()["dispatched"]
                == true
        );
    }

    #[test]
    #[ignore = "requires a controlled macOS window with a focused plain text field"]
    fn types_unicode_in_a_controlled_appkit_window() {
        let input = WindowInput::TypeText("abcdefghijklmno🙂你好 AIClaw".into());
        assert!(
            apply(fixture_target(), input, &CancellationToken::new()).unwrap()["dispatched"]
                == true
        );
    }

    #[test]
    fn constructs_only_bounded_window_events() {
        let frame = CGRect::new(CGPoint::new(-1400.0, 100.0), CGSize::new(300.0, 200.0));
        let point = screen_point(frame, Point { x: 20.0, y: 40.0 }).unwrap();
        assert_eq!(point, CGPoint::new(-1380.0, 140.0));
        assert!(screen_point(frame, Point { x: 300.0, y: 40.0 }).is_err());
        assert!(
            screen_point(
                frame,
                Point {
                    x: f64::NAN,
                    y: 40.0
                }
            )
            .is_err()
        );
        let events = clicks(point, 2, false).unwrap();
        assert_eq!(events.len(), 4);
        assert_eq!(
            CGEvent::integer_value_field(Some(&events[3]), CGEventField::MouseEventClickState),
            2
        );
        let input = keys("a", &["cmd".into(), "shift".into()]).unwrap();
        assert!(
            CGEvent::flags(Some(&input[0]))
                .contains(CGEventFlags::MaskCommand | CGEventFlags::MaskShift)
        );
        assert!(keys("unsupported", &[]).is_err());
    }
}
