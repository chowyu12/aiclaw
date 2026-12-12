use std::{
    env, io,
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use aiclaw_app_server::runtime::Runtime;
use serde_json::Value;

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(not(any(target_os = "android", target_os = "ios")))]
    if let Some(result) = aiclaw_app_server::code_mode_worker_command() {
        return result.map_err(Into::into);
    }
    let mut args = env::args_os().skip(1);
    match args.next().as_deref().and_then(|arg| arg.to_str()) {
        Some("version" | "--version" | "-v") => println!("{}", env!("CARGO_PKG_VERSION")),
        Some("serve") => {
            let home = env::home_dir();
            let mut data_home = home.clone().unwrap_or_default().join(".claw-agent");
            let mut app_db = home.map(|path| path.join(".aiclaw").join("aiclaw.db"));
            let mut mobile = false;
            let mut desktop = false;
            let mut explicit_home = false;
            let mut explicit_db = false;
            for arg in args {
                let arg = arg.to_str().ok_or("expected a UTF-8 argument")?;
                match arg.strip_prefix("--data-home=") {
                    Some(path) if !path.is_empty() => {
                        data_home = PathBuf::from(path);
                        explicit_home = true;
                    }
                    _ if arg.starts_with("--app-db=") => {
                        let path = &arg["--app-db=".len()..];
                        app_db = (!path.is_empty()).then(|| PathBuf::from(path));
                        explicit_db = true;
                    }
                    _ if arg == "--mobile" => mobile = true,
                    _ if arg == "--desktop" => desktop = true,
                    _ => return Err(format!("unsupported argument: {arg}").into()),
                }
            }
            if mobile {
                if desktop || !explicit_home || explicit_db {
                    return Err(
                        "serve --mobile requires --data-home=PATH and uses its own app database"
                            .into(),
                    );
                }
                app_db = Some(data_home.join("aiclaw.db"));
            }
            if desktop && (!explicit_home || !explicit_db || app_db.is_none()) {
                return Err(
                    "serve --desktop requires explicit --data-home and --app-db paths".into(),
                );
            }
            serve(
                io::stdin().lock(),
                io::stdout(),
                &data_home,
                app_db.as_deref(),
                mobile,
                desktop,
            )?;
        }
        _ => {
            return Err("usage: aiclaw-app-server serve [--desktop|--mobile] [--data-home=PATH] [--app-db=PATH]".into());
        }
    }
    Ok(())
}

fn serve(
    reader: impl BufRead,
    writer: impl Write + Send + 'static,
    data_home: &Path,
    app_db: Option<&Path>,
    mobile: bool,
    desktop: bool,
) -> io::Result<()> {
    let executor = tokio::runtime::Runtime::new()?;
    let runtime = Runtime::new(data_home.to_owned(), app_db.map(Path::to_owned));
    let runtime = if mobile {
        runtime.with_mobile_services()
    } else {
        let runtime = runtime
            .with_desktop_mail()
            .with_desktop_channels()
            .map_err(io::Error::other)?
            .with_mcp_config(data_home.join("mcp-servers.json"));
        let runtime = if desktop {
            runtime.with_desktop_configuration()
        } else {
            runtime
        };
        #[cfg(not(any(target_os = "android", target_os = "ios")))]
        let runtime = runtime.with_code_worker(env::current_exe()?);
        if let Some(user_home) = std::env::home_dir() {
            let app_dir = app_db
                .and_then(Path::parent)
                .filter(|path| !path.as_os_str().is_empty())
                .map(Path::to_owned)
                .unwrap_or_else(|| user_home.join(".aiclaw"));
            runtime.with_skills(user_home, app_dir)
        } else {
            runtime
        }
    };
    let writer = Arc::new(Mutex::new(writer));
    let mut tasks = Vec::new();
    let mut requests = Vec::new();
    let outcome = (|| -> io::Result<()> {
        let mut reader = reader;
        let mut line = Vec::new();
        loop {
            line.clear();
            let read = reader
                .by_ref()
                .take((MAX_FRAME_BYTES + 1) as u64)
                .read_until(b'\n', &mut line)?;
            if read == 0 {
                return Ok(());
            }
            if read > MAX_FRAME_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "RPC frame exceeds 16 MiB",
                ));
            }
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            tasks.retain(|task: &tokio::task::JoinHandle<()>| !task.is_finished());
            requests.retain(|task: &tokio::task::JoinHandle<()>| !task.is_finished());
            let events = Arc::clone(&writer);
            if let Some(request) = runtime.background_request(
                &line,
                Arc::new(move |event| {
                    let _ = write_frame(&events, &event);
                }),
            ) {
                let output = Arc::clone(&writer);
                requests.push(executor.spawn(async move {
                    let _ = write_frame(&output, &request.await);
                }));
                continue;
            }
            let snapshot_output = Mutex::new(Ok(()));
            if runtime.write_timeline_snapshot(&line, &|frame| {
                *snapshot_output.lock().unwrap() = write_frame(&writer, &frame);
            }) {
                snapshot_output.into_inner().unwrap()?;
                continue;
            }
            let dispatch = executor.block_on(async { runtime.dispatch(&line) });
            if let Some(response) = dispatch.response {
                write_frame(&writer, &response)?;
            }
            if let Some(session) = dispatch.queue_changed {
                runtime.notify_queue(&session, &|event| {
                    let _ = write_frame(&writer, &event);
                });
            }
            if let Some(pending) = dispatch.pending {
                let output = Arc::clone(&writer);
                tasks.push(executor.spawn(pending.run(Arc::new(move |event| {
                    let _ = write_frame(&output, &event);
                }))));
            }
            if dispatch.shutdown {
                return Ok(());
            }
        }
    })();
    runtime.interrupt_all();
    for request in requests {
        request.abort();
    }
    executor.block_on(async {
        for task in tasks {
            let _ = task.await;
        }
    });
    outcome
}

fn write_frame(writer: &Mutex<impl Write>, frame: &Value) -> io::Result<()> {
    let mut writer = writer.lock().unwrap();
    serde_json::to_writer(&mut *writer, frame)?;
    writer.write_all(b"\n")?;
    writer.flush()
}
