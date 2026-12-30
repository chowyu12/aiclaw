// macOS integration probe only. No IPC registration or hooks in the shipped app.
#[cfg(target_os = "macos")]
#[path = "../src/freefall.rs"]
#[allow(dead_code)] // This test never prompts for permissions.
mod freefall;

#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    let app =
        objc2_app_kit::NSApplication::sharedApplication(objc2::MainThreadMarker::new().unwrap());
    std::thread::spawn(|| {
        let result = probe::run();
        if let Err(error) = &result {
            eprintln!("Freefall Brain probe failed: {error}");
        }
        std::process::exit(i32::from(result.is_err()));
    });
    app.run();
}

#[cfg(target_os = "macos")]
mod probe {
    use super::freefall::Embedded;
    use aiclaw_app_server::computer::{Action, ComputerHost, Freefall, NativeFreefall};
    use serde_json::{Value, json};
    use std::{
        ffi::{CString, c_char},
        io::{BufRead, BufReader, Write},
        os::{fd::AsRawFd, unix::net::UnixStream},
        path::Path,
        sync::Arc,
        time::Duration,
    };

    const APP: &str = "FixtureApp";
    const STEPS: [&str; 3] = [
        "click 184 105",
        r#"type "AIClaw-Embedded""#,
        "click 378 105",
    ];

    struct Fixture(Embedded, u64);
    impl NativeFreefall for Fixture {
        fn status(&self) -> Value {
            self.0.status()
        }
        fn capture(&self, app: &str) -> Result<Vec<u8>, String> {
            if app != APP {
                return Err("unexpected target".into());
            }
            let bytes = self.0.capture(app)?;
            if bytes.get(..8) != Some(&self.1.to_le_bytes()[..]) {
                self.cancel();
                return Err("fixture process changed".into());
            }
            Ok(bytes)
        }
        fn apply(&self, line: &str) -> Result<(), String> {
            self.0.apply(line)
        }
        fn cancel(&self) {
            self.0.cancel()
        }
    }

    // Run the bundled CPython on a worker. No Python executable, local server or
    // second accessibility client. The socket pair stays inside this process.
    fn brain(resources: &Path, pipe: UnixStream) -> Result<(), String> {
        type Entry = unsafe extern "C" fn(i32, *mut *mut c_char) -> i32;
        let python = resources.join("python");
        let args = [
            python.join("bin/python3.13").display().to_string(),
            "-I".into(),
            "-S".into(),
            "-B".into(),
            resources.join("probe.py").display().to_string(),
            pipe.as_raw_fd().to_string(),
            std::process::id().to_string(),
        ];
        let args: Vec<_> = args
            .iter()
            .map(|s| CString::new(s.as_str()).unwrap())
            .collect();
        let mut argv: Vec<_> = args.iter().map(|s| s.as_ptr().cast_mut()).collect();
        argv.push(std::ptr::null_mut());
        // SAFETY: CPython's public main ABI. argv is NUL-terminated and lives
        // through the call. Keep the dylib mapped for extension module cleanup.
        let exit = unsafe {
            let lib = libloading::os::unix::Library::open(
                Some(python.join("lib/libpython3.13.dylib")),
                libc::RTLD_NOW | libc::RTLD_GLOBAL,
            )
            .map_err(|e| e.to_string())?;
            let main = *lib
                .get::<Entry>(b"Py_BytesMain\0")
                .map_err(|e| e.to_string())?;
            std::mem::forget(lib);
            main(args.len() as i32, argv.as_mut_ptr())
        };
        if exit != 0 {
            return Err(format!("Brain returned {exit}"));
        }
        Ok(())
    }

    pub fn run() -> Result<(), Box<dyn std::error::Error>> {
        let resources = std::env::current_exe()?
            .parent()
            .unwrap()
            .join("../Resources")
            .canonicalize()?;
        let pid = std::env::args()
            .nth(1)
            .ok_or("missing fixture pid")?
            .parse()?;
        let fixture = Fixture(Embedded::new(Some(resources.join("native"))), pid);
        println!(
            "AIClaw host pid={} {}",
            std::process::id(),
            fixture.status()
        );
        if fixture.status()["available"] != true {
            return Err("existing host permissions required".into());
        }
        let host = Freefall::new(Arc::new(fixture));
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (mut tx, rx) = UnixStream::pair()?;
        tx.set_read_timeout(Some(Duration::from_secs(25)))?;
        tx.set_write_timeout(Some(Duration::from_secs(10)))?;
        let worker = std::thread::spawn(move || brain(&resources, rx));
        let mut input = BufReader::new(tx.try_clone()?);
        let mut line = String::new();
        // Do not hand a transient animation to the planner. Keep the
        // original host digest check immediately before every dispatch.
        let observe = || -> Result<Value, String> {
            let capture =
                || rt.block_on(host.observe_in("probe", Action::FreefallObserve(APP.into())));
            let mut prev = capture()?;
            for _ in 0..12 {
                std::thread::sleep(Duration::from_millis(60));
                let next = capture()?;
                if next["jpeg"] == prev["jpeg"] {
                    return Ok(next);
                }
                prev = next;
            }
            Err("fixture still animating".into())
        };
        let mut frame = observe()?;
        // Force one stale turn before any native operation.
        let mut steps = STEPS.into_iter().peekable();
        let mut stale = 0;
        while let Some(&expected) = steps.peek() {
            writeln!(tx, "{frame}")?;
            line.clear();
            input.read_line(&mut line)?;
            let request: Value = serde_json::from_str(&line)?;
            if request["line"] != expected || request["frame_id"] != frame["frame_id"] {
                return Err("unexpected action or frame".into());
            }
            let action = || {
                Action::FreefallAct(
                    serde_json::from_value(
                        json!({"app":APP,"line":expected,"frame_id":frame["frame_id"]}),
                    )
                    .unwrap(),
                )
            };
            if stale == 0 {
                // Replace the lease after the planner has seen the image.
                rt.block_on(host.observe_in("probe", Action::FreefallObserve(APP.into())))?;
            }
            if let Err(reason) = rt.block_on(host.observe_in("probe", action())) {
                // Only the host's pre-dispatch rejection allows a new turn.
                // Never retry a native error or an uncertain submission.
                if reason != "Freefall 画面已变化、过期或已使用，请重新观察。" || stale >= 3
                {
                    return Err(reason.into());
                }
                stale += 1;
                frame = observe()?;
                frame["rejected"] = json!(true);
                continue;
            }
            if stale == 0 {
                return Err("superseded frame accepted".into());
            }
            steps.next();
            if rt.block_on(host.observe_in("probe", action())).is_ok() {
                return Err("frame replay accepted".into());
            }
            println!("Dispatched {expected}, replay rejected");
            std::thread::sleep(Duration::from_millis(250));
            frame = observe()?;
        }
        writeln!(tx, "{frame}")?;
        host.invalidate();
        worker.join().map_err(|_| "brain thread panicked")??;
        Ok(())
    }
}
