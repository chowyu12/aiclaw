use std::{
    collections::HashMap,
    env, io,
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use aiclaw_app_server::{
    app_server::handle_frame,
    turn::{self, Admission},
};
use serde_json::{Value, json};
use tokio::{runtime::Runtime, sync::oneshot};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    match args.next().as_deref().and_then(|arg| arg.to_str()) {
        Some("version" | "--version" | "-v") => println!("{}", env!("CARGO_PKG_VERSION")),
        Some("serve") => {
            let home = env::home_dir();
            let mut data_home = home.clone().unwrap_or_default().join(".claw-agent");
            let mut app_db = home.map(|path| path.join(".aiclaw").join("aiclaw.db"));
            for arg in args {
                let arg = arg.to_str().ok_or("expected a UTF-8 argument")?;
                match arg.strip_prefix("--data-home=") {
                    Some(path) if !path.is_empty() => data_home = PathBuf::from(path),
                    _ if arg.starts_with("--app-db=") => {
                        let path = &arg["--app-db=".len()..];
                        app_db = (!path.is_empty()).then(|| PathBuf::from(path));
                    }
                    _ => return Err(format!("unsupported argument: {arg}").into()),
                }
            }
            serve(
                io::stdin().lock(),
                io::stdout(),
                &data_home,
                app_db.as_deref(),
            )?;
        }
        _ => {
            return Err("usage: aiclaw-app-server serve [--data-home=PATH] [--app-db=PATH]".into());
        }
    }
    Ok(())
}

fn serve(
    reader: impl BufRead,
    writer: impl Write + Send + 'static,
    data_home: &Path,
    app_db: Option<&Path>,
) -> io::Result<()> {
    let runtime = Runtime::new()?;
    let writer = Arc::new(Mutex::new(writer));
    let active = Arc::new(Mutex::new(HashMap::<String, ActiveTurn>::new()));
    let mut tasks = Vec::new();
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
            if let Ok(frame) = serde_json::from_slice::<Value>(&line)
                && let Some(method) = frame["method"].as_str()
                && let Some(id) = frame.get("id").filter(|id| id.is_i64() || id.is_string())
            {
                let params = &frame["params"];
                let session = params["sessionId"].as_str().unwrap_or("");
                match method {
                    "turn/start" => {
                        let busy = active.lock().unwrap().contains_key(session);
                        let admission = runtime.block_on(async {
                            turn::admit(data_home, app_db, params.clone(), busy)
                        });
                        match admission {
                            Ok(Admission::Replay { turn_id, queued }) => {
                                let mut result = json!({"turnId":turn_id});
                                if queued {
                                    result["queued"] = json!(true);
                                }
                                write_frame(&writer, &reply(id, result))?;
                            }
                            Ok(Admission::Start(turn)) => {
                                let (cancel, receiver) = oneshot::channel();
                                let session = turn.session_id.clone();
                                let turn_id = turn.turn_id.clone();
                                active.lock().unwrap().insert(
                                    session.clone(),
                                    ActiveTurn {
                                        turn_id: turn_id.clone(),
                                        cancel: Some(cancel),
                                    },
                                );
                                write_frame(&writer, &reply(id, json!({"turnId":turn_id})))?;
                                let output = Arc::clone(&writer);
                                let active = Arc::clone(&active);
                                tasks.push(runtime.spawn(turn.run(
                                    receiver,
                                    Arc::new(move |event| {
                                        if event["method"] == "turn/completed" {
                                            let mut active = active.lock().unwrap();
                                            let _ = write_frame(&output, &event);
                                            active.remove(&session);
                                        } else {
                                            let _ = write_frame(&output, &event);
                                        }
                                    }),
                                )));
                            }
                            Err(error) => {
                                write_frame(&writer, &failure(id, error.code, &error.message))?
                            }
                        }
                        continue;
                    }
                    "turn/interrupt" => {
                        let mut active = active.lock().unwrap();
                        let scope = params["turnId"].as_str().unwrap_or("");
                        let interrupted = active
                            .get_mut(session)
                            .filter(|turn| scope.is_empty() || scope == turn.turn_id)
                            .and_then(|turn| turn.cancel.take())
                            .is_some_and(|cancel| cancel.send(()).is_ok());
                        write_frame(&writer, &reply(id, json!({"interrupted":interrupted})))?;
                        continue;
                    }
                    "session/archive" if !active.lock().unwrap().is_empty() => {
                        write_frame(&writer, &failure(id, -32602, "请先等待活动轮次结束"))?;
                        continue;
                    }
                    "session/resume" => {
                        let turn_id = active
                            .lock()
                            .unwrap()
                            .get(session)
                            .map(|turn| turn.turn_id.clone());
                        if let Some(turn_id) = turn_id {
                            if !params["refresh"]["recoveryModel"].is_null() {
                                write_frame(
                                    &writer,
                                    &failure(
                                        id,
                                        -32602,
                                        "session is already active; configure its model instead",
                                    ),
                                )?;
                            } else if let (Some(mut response), _) = handle_frame(
                                &serde_json::to_vec(
                                    &json!({"id":id,"method":method,"params":{"sessionId":session}}),
                                )?,
                                data_home,
                                app_db,
                            ) {
                                if response["result"].is_object() {
                                    response["result"]["turnId"] = json!(turn_id);
                                }
                                write_frame(&writer, &response)?;
                            }
                            continue;
                        }
                    }
                    _ => {}
                }
            }
            let (response, shutdown) = handle_frame(&line, data_home, app_db);
            if let Some(response) = response {
                write_frame(&writer, &response)?;
            }
            if shutdown {
                return Ok(());
            }
        }
    })();
    for turn in active.lock().unwrap().values_mut() {
        if let Some(cancel) = turn.cancel.take() {
            let _ = cancel.send(());
        }
    }
    runtime.block_on(async {
        for task in tasks {
            let _ = task.await;
        }
    });
    outcome
}

struct ActiveTurn {
    turn_id: String,
    cancel: Option<oneshot::Sender<()>>,
}

fn write_frame(writer: &Mutex<impl Write>, frame: &Value) -> io::Result<()> {
    let mut writer = writer.lock().unwrap();
    serde_json::to_writer(&mut *writer, frame)?;
    writer.write_all(b"\n")?;
    writer.flush()
}

fn reply(id: &Value, result: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":result})
}

fn failure(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
}
