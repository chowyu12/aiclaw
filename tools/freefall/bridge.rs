// Compiled inside the pinned Freefall platform crate. No sockets or secondary process.
use freefall_client_core::{
    Client, ClientConfig, media,
    privacy::CaptureScope,
    protocol::{Mode, WireCommand},
    transport::{Incoming, Transport},
};
use std::{
    cell::RefCell,
    ffi::{CStr, c_char},
    rc::Rc,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

#[derive(Clone, Default)]
struct Frame(Rc<RefCell<Vec<u8>>>);
impl Transport for Frame {
    fn send_text(&mut self, _: String) -> Result<(), String> {
        Ok(())
    }
    fn send_binary(&mut self, data: Vec<u8>) -> Result<(), String> {
        self.0.replace(data);
        Ok(())
    }
    fn recv(&mut self, _: Duration) -> Result<Option<Incoming>, String> {
        Ok(None)
    }
}
static EPOCH: AtomicU64 = AtomicU64::new(0);
thread_local! {
    static LAST:RefCell<Option<(Client<Frame>,u32,u64)>>=const {RefCell::new(None)};
    #[cfg(windows)]
    static INIT:Result<(),String>=crate::win::init();
}
fn capture(app: &str, out: &mut [u8]) -> Result<i32, String> {
    let epoch = EPOCH.load(Ordering::Acquire);
    let mut cfg = ClientConfig::new(crate::CLIENT_NAME);
    cfg.mode = Mode::Background;
    #[cfg(windows)]
    let (backends, target, monitor, display) = {
        INIT.with(Clone::clone)?;
        let target = crate::win::find_target(app)?;
        let mut b = crate::win::backends(Some(target), true)?;
        b.capture.refresh();
        let display = match b.capture.displays().as_slice() {
            [only] => only.id,
            list => {
                freefall_client_core::privacy::private_display(target, list, &b.capture.windows())
                    .ok_or("no display")?
            }
        };
        let monitor = crate::win::monitor::Monitor::start()?;
        let events: freefall_client_core::session::UserMonitor = Box::new(move || monitor.drain());
        (b, target, events, display)
    };
    #[cfg(not(windows))]
    let (backends, target, monitor, display) = {
        let b = crate::real_backends(cfg.mode, Some(app))?;
        let monitor = crate::require_monitor(cfg.mode, b.monitor)?;
        (
            b.backends,
            b.target.ok_or("missing target")?,
            crate::user_monitor(monitor),
            1,
        )
    };
    if target.pid == std::process::id() {
        return Err("self".into());
    }
    cfg.scope = CaptureScope::Private {
        display,
        binding: target,
        name: app.into(),
    };
    let frame = Frame::default();
    let mut client = Client::new(cfg, frame.clone(), backends);
    client.set_user_monitor(monitor);
    if !client.capture_once()? {
        return Err("no frame".into());
    }
    let data = frame.0.borrow();
    let (_, _, seq, jpeg) = media::decode(&data)?;
    let len = 24 + jpeg.len();
    if len > out.len() || epoch != EPOCH.load(Ordering::Acquire) {
        return Err("stopped".into());
    }
    out[..8].copy_from_slice(&(target.pid as u64).to_le_bytes());
    out[8..16].copy_from_slice(&target.start_time.to_le_bytes());
    // Included in AIClaw's frame digest, never in the JPEG sent to the model.
    #[cfg(windows)]
    out[16..24].copy_from_slice(&client.focus_stamp.to_le_bytes());
    #[cfg(not(windows))]
    out[16..24].fill(0);
    out[24..len].copy_from_slice(jpeg);
    LAST.with(|slot| slot.replace(Some((client, seq, epoch))));
    Ok(len as i32)
}
fn apply(line: &str) -> Result<i32, String> {
    let (mut client, seq, epoch) = LAST.with(|slot| slot.take()).ok_or("no frame")?;
    let cmd = WireCommand {
        cmd_id: "aiclaw".into(),
        line: line.into(),
        seq: Some(seq),
        frame_seq: Some(seq),
        mode: Some(Mode::Background),
        target: None,
        element: None,
        confirmed: None,
        activate: None,
    };
    #[cfg(windows)]
    let ok = client
        .execute_windows(&cmd, || epoch == EPOCH.load(Ordering::Acquire))
        .is_ok();
    #[cfg(not(windows))]
    let ok = {
        let mut cmd = cmd;
        client.bind_click(&mut cmd)?;
        if client.poll_user()? != freefall_client_core::safety::Decision::Ignore
            || epoch != EPOCH.load(Ordering::Acquire)
        {
            return Ok(-3);
        }
        client.execute(&cmd).ok
    };
    client.release_input();
    Ok(if ok { 0 } else { -4 })
}

// SAFETY: host passes a NUL terminated UTF-8 string and a writable buffer of cap bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn aiclaw_freefall_v1(
    op: i32,
    arg: *const c_char,
    out: *mut u8,
    cap: i32,
) -> i32 {
    std::panic::catch_unwind(|| {
        if op == 0 {
            #[cfg(target_os = "linux")]
            if std::env::var_os("DISPLAY").is_none()
                || std::env::var_os("WAYLAND_DISPLAY").is_some()
            {
                return -5;
            }
            return 3;
        }
        if op == 3 {
            EPOCH.fetch_add(1, Ordering::AcqRel);
            LAST.with(|slot| slot.take());
            return 0;
        }
        let Ok(text) = unsafe { CStr::from_ptr(arg) }.to_str() else {
            return -4;
        };
        match op {
            1 if cap > 24 => capture(text, unsafe {
                std::slice::from_raw_parts_mut(out, cap as usize)
            })
            .unwrap_or(-2),
            2 => apply(text).unwrap_or(-4),
            _ => -4,
        }
    })
    .unwrap_or(-4)
}
