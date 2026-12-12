use aiclaw_app_server::computer::{InputTarget, Point, ScrollDirection, WindowInput};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton,
    CGPreflightPostEventAccess, CGScrollEventUnit,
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
            CGEvent::post(CGEventTapLocation::SessionEventTap, Some(event));
        } else {
            CGEvent::post_to_pid(target.pid as i32, Some(event));
        }
    }
    Ok(
        json!({"pid":target.pid,"window_id":target.window_id,"dispatched":true,"verified":false,
        "message":"Input dispatched after checking the target window. Read the window again to verify the result before repeating any action."}),
    )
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
    [true, false]
        .into_iter()
        .map(|pressed| {
            let event =
                CGEvent::new_keyboard_event(None, key, pressed).ok_or("无法创建键盘事件")?;
            CGEvent::set_flags(Some(&event), flags);
            Ok(event)
        })
        .collect()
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

    #[test]
    #[ignore = "requires a logged-in macOS session and a controlled foreground window"]
    fn posts_input_to_a_controlled_appkit_window() {
        let read = |name| std::env::var(name).unwrap().parse::<u32>().unwrap();
        let target = InputTarget {
            pid: read("AICLAW_COMPUTER_FIXTURE_PID"),
            window_id: read("AICLAW_COMPUTER_FIXTURE_WINDOW"),
        };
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
        let read = |name| std::env::var(name).unwrap().parse::<u32>().unwrap();
        let target = InputTarget {
            pid: read("AICLAW_COMPUTER_FIXTURE_PID"),
            window_id: read("AICLAW_COMPUTER_FIXTURE_WINDOW"),
        };
        let input = WindowInput::Click {
            point: Point { x: 70.0, y: 80.0 },
            count: 1,
            right: false,
        };
        let error = apply(target, input, &CancellationToken::new()).unwrap_err();
        assert!(error.contains("被其他窗口遮挡"), "{error}");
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
