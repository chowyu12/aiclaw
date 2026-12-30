// Exercise the real Freefall parser, UIA locator and pattern planner. Replace
// only the OS tree, COM calls and message queue so these also run on macOS.
use freefall_client_core::{
    Client, ClientConfig,
    backend::{Accessibility, AxAction},
    fakes,
    privacy::{AxNode, CaptureScope, TargetBinding},
    protocol::{AxElement, Mode, WireCommand},
    transport::{MemTransport, mem_pair},
};
use freefall_windows::uia::{self, Patterns, UiaAct, UiaElement, control};
use std::{cell::RefCell, rc::Rc};

const APP: TargetBinding = TargetBinding {
    pid: 123,
    start_time: 45,
};

#[derive(Default)]
struct State {
    elements: Vec<UiaElement>,
    calls: Vec<UiaAct>,
    fail: bool,
}
struct Automation(Rc<RefCell<State>>);
fn start(pid: u32) -> Option<u64> {
    (pid == APP.pid).then_some(APP.start_time)
}
impl Accessibility for Automation {
    fn tree(
        &mut self,
        target: TargetBinding,
        _: [f64; 4],
        _: [u32; 2],
    ) -> Result<Vec<AxNode>, String> {
        assert_eq!(target, APP);
        Ok(self
            .0
            .borrow()
            .elements
            .iter()
            .map(|e| uia::to_ax(e, &start))
            .collect())
    }
    fn act(
        &mut self,
        target: TargetBinding,
        el: &AxElement,
        action: &AxAction,
    ) -> Result<&'static str, String> {
        assert_eq!(target, APP);
        let mut state = self.0.borrow_mut();
        let e = uia::locate(&state.elements, el, &start, target).ok_or("stale_target")?;
        let plan = uia::plan_act(e, action, e.value.as_deref(), true)?;
        let via = plan.via();
        state.calls.push(plan);
        if state.fail {
            return Err("COM result unknown".into());
        }
        Ok(via)
    }
}

struct Fixture {
    client: Client<MemTransport>,
    os: fakes::FakeHandles,
    state: Rc<RefCell<State>>,
}
fn element(kind: i32) -> UiaElement {
    UiaElement {
        process_id: APP.pid,
        control_type: kind,
        is_enabled: true,
        rect: [10, 10, 100, 40],
        name: "control".into(),
        ..Default::default()
    }
}
fn field() -> UiaElement {
    UiaElement {
        has_keyboard_focus: true,
        value: Some("原文".into()),
        patterns: Patterns {
            value: true,
            ..Default::default()
        },
        ..element(control::EDIT)
    }
}
impl Fixture {
    fn new(elements: Vec<UiaElement>) -> Self {
        let state = Rc::new(RefCell::new(State {
            elements,
            ..Default::default()
        }));
        let (mut backends, os) = fakes::backends(Some(APP));
        backends.ax = Box::new(Automation(state.clone()));
        let mut cfg = ClientConfig::new(freefall_windows::CLIENT_NAME);
        cfg.mode = Mode::Background;
        cfg.scope = CaptureScope::Private {
            display: 1,
            binding: APP,
            name: "fixture".into(),
        };
        let (tx, _receiver) = mem_pair();
        let mut client = Client::new(cfg, tx, backends);
        assert!(client.capture_once().unwrap());
        Self { client, os, state }
    }
    fn run(&mut self, line: &str) -> Result<(), String> {
        self.client.execute_windows(&command(line), || true)
    }
    fn no_input(&self) {
        assert!(self.state.borrow().calls.is_empty());
        assert!(self.os.posted.borrow().is_empty());
    }
}
fn command(line: &str) -> WireCommand {
    WireCommand {
        cmd_id: "test".into(),
        line: line.into(),
        seq: Some(1),
        frame_seq: Some(1),
        mode: Some(Mode::Background),
        target: None,
        element: None,
        confirmed: None,
        activate: None,
    }
}

#[test]
fn click_prefers_the_nested_control_and_posts_no_messages() {
    for (kind, patterns, expected) in [
        (
            control::BUTTON,
            Patterns {
                invoke: true,
                ..Default::default()
            },
            UiaAct::Invoke,
        ),
        (
            control::CHECK_BOX,
            Patterns {
                toggle: true,
                ..Default::default()
            },
            UiaAct::Toggle,
        ),
        (
            control::LIST_ITEM,
            Patterns {
                selection_item: true,
                ..Default::default()
            },
            UiaAct::Select,
        ),
        (
            control::MENU_ITEM,
            Patterns {
                expand_collapse: true,
                ..Default::default()
            },
            UiaAct::Expand,
        ),
    ] {
        let mut f = Fixture::new(vec![
            UiaElement {
                rect: [0, 0, 400, 400],
                ..element(control::DOCUMENT)
            },
            UiaElement {
                patterns,
                ..element(kind)
            },
        ]);
        f.run("click 20 20").unwrap();
        assert_eq!(f.state.borrow().calls, vec![expected]);
        assert!(f.os.posted.borrow().is_empty());
    }
}
#[test]
fn type_uses_value_pattern_only_on_the_focused_field() {
    let mut f = Fixture::new(vec![
        UiaElement {
            has_keyboard_focus: false,
            rect: [10, 80, 100, 40],
            ..field()
        },
        field(),
    ]);
    f.run(r#"type " + 新文""#).unwrap();
    assert_eq!(
        f.state.borrow().calls,
        vec![UiaAct::SetValue("原文 + 新文".into())]
    );
    assert!(f.os.posted.borrow().is_empty());
}
#[test]
fn unsupported_patterns_and_raw_gestures_use_background_messages() {
    for (el, line) in [
        (element(control::BUTTON), "click 20 20"),
        (field(), "click 20 20"),
        (
            UiaElement {
                patterns: Patterns::default(),
                ..field()
            },
            r#"type "hello""#,
        ),
        (element(control::BUTTON), "click 20 20 right"),
        (element(control::BUTTON), "drag 20 20 40 40"),
        (element(control::BUTTON), "click 200 200"),
    ] {
        let mut f = Fixture::new(vec![el]);
        f.run(line).unwrap();
        assert!(f.state.borrow().calls.is_empty());
        let posted = f.os.posted.borrow();
        assert!(!posted.is_empty());
        assert!(posted.iter().all(|(mode, _)| *mode == Mode::Background));
    }
}
#[test]
fn uncertain_com_result_never_causes_a_second_submission() {
    let button = UiaElement {
        patterns: Patterns {
            invoke: true,
            ..Default::default()
        },
        ..element(control::BUTTON)
    };
    for (el, line) in [(button, "click 20 20"), (field(), r#"type "hello""#)] {
        let mut f = Fixture::new(vec![el]);
        f.state.borrow_mut().fail = true;
        assert!(f.run(line).is_err());
        assert_eq!(f.state.borrow().calls.len(), 1);
        assert!(f.os.posted.borrow().is_empty());
    }
}
#[test]
fn protected_disabled_or_ambiguous_controls_do_not_fall_back() {
    for (nodes, line) in [
        (
            vec![UiaElement {
                is_password: true,
                ..field()
            }],
            r#"type "hello""#,
        ),
        (
            vec![UiaElement {
                is_enabled: false,
                ..element(control::BUTTON)
            }],
            "click 20 20",
        ),
        (vec![field(), field()], r#"type "hello""#),
        (
            vec![element(control::BUTTON), element(control::BUTTON)],
            "click 20 20",
        ),
    ] {
        let mut f = Fixture::new(nodes);
        assert!(f.run(line).is_err());
        f.no_input();
    }
}
#[test]
fn stale_frame_changed_target_and_interruption_revoke_both_paths() {
    let mut f = Fixture::new(vec![element(control::BUTTON)]);
    f.state.borrow_mut().elements.clear();
    assert!(f.run("click 20 20").is_err());
    let mut old = command("click 200 200");
    old.frame_seq = Some(0);
    assert!(f.client.execute_windows(&old, || true).is_err());
    assert!(
        f.client
            .execute_windows(&command("click 200 200"), || false)
            .is_err()
    );
    f.os.alive.borrow_mut().insert(APP.pid, 999);
    assert!(f.run("click 200 200").is_err());
    f.no_input();
}

#[test]
fn invisible_focus_change_invalidates_the_frame_and_stops_typing() {
    let mut left = field();
    let mut right = UiaElement {
        rect: [10, 80, 100, 40],
        has_keyboard_focus: false,
        ..field()
    };
    let mut f = Fixture::new(vec![left.clone(), right.clone()]);
    left.has_keyboard_focus = false;
    right.has_keyboard_focus = true;
    let moved = vec![left, right];
    let next = Fixture::new(moved.clone());
    assert_ne!(f.client.focus_stamp, next.client.focus_stamp);
    f.state.borrow_mut().elements = moved;
    assert!(f.run(r#"type "hello""#).is_err());
    f.no_input();
}

// On a Windows runner use the pinned Win32 fixture and real COM provider.
// Keep the message backend fake: a posted click cannot make this test pass.
#[cfg(windows)]
#[test]
fn native_button_is_invoked_without_posting_a_click() {
    use freefall_client_core::privacy::element_table;
    use freefall_windows::win;
    use std::{
        io::{BufRead, BufReader},
        process::{Child, Command, Stdio},
        sync::mpsc,
        thread,
        time::Duration,
    };
    struct FixtureProcess(Child);
    impl Drop for FixtureProcess {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    win::init().unwrap();
    let mut child = FixtureProcess(
        Command::new(env!("CARGO_BIN_EXE_freefall-fixture"))
            .stdout(Stdio::piped())
            .spawn()
            .unwrap(),
    );
    let output = child.0.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for line in BufReader::new(output).lines().map_while(Result::ok) {
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let timeout = Duration::from_secs(10);
    assert_eq!(
        rx.recv_timeout(timeout).unwrap(),
        format!("ready pid={}", child.0.id())
    );
    let target = win::find_target("freefall-fixture").unwrap();
    assert_eq!(target.pid, child.0.id());
    let (mut b, os) = fakes::backends(Some(target));
    b.ax = Box::new(win::ax::WinAx::new(true).unwrap());
    let mut cfg = ClientConfig::new(freefall_windows::CLIENT_NAME);
    cfg.mode = Mode::Background;
    cfg.scope = CaptureScope::Private {
        display: 1,
        binding: target,
        name: "freefall-fixture".into(),
    };
    let (tx, _receiver) = mem_pair();
    let mut client = Client::new(cfg, tx, b);
    assert!(client.capture_once().unwrap());
    let region = os.plans.borrow()[0].region;
    let tree = win::ax::WinAx::new(true)
        .unwrap()
        .tree(target, region, fakes::FIXTURE_SIZE)
        .unwrap();
    let (elements, _) = element_table(&tree, target, fakes::FIXTURE_SIZE);
    let button = elements
        .iter()
        .find(|el| el.role == "button" && el.title.as_deref() == Some("Press me"))
        .unwrap();
    let click = format!(
        "click {} {}",
        button.x + button.w / 2,
        button.y + button.h / 2
    );
    client.execute_windows(&command(&click), || true).unwrap();
    assert!(os.posted.borrow().is_empty());
    assert_eq!(rx.recv_timeout(timeout).unwrap(), "pressed name=");
}
