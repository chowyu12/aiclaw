use std::{
    env, io,
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
};

use aiclaw_app_server::session_store;
use serde::Deserialize;
use serde_json::{Value, json};

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Deserialize)]
struct Request {
    id: Option<Value>,
    method: String,
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = env::args_os().skip(1);
    match args.next().as_deref().and_then(|arg| arg.to_str()) {
        Some("version" | "--version" | "-v") => println!("{}", env!("CARGO_PKG_VERSION")),
        Some("serve") => {
            let mut data_home = env::home_dir().unwrap_or_default().join(".claw-agent");
            for arg in args {
                let arg = arg.to_str().ok_or("expected a UTF-8 argument")?;
                match arg.strip_prefix("--data-home=") {
                    Some(path) if !path.is_empty() => data_home = PathBuf::from(path),
                    _ => return Err(format!("unsupported argument: {arg}").into()),
                }
            }
            serve(io::stdin().lock(), io::stdout().lock(), &data_home)?;
        }
        _ => return Err("usage: aiclaw-app-server serve [--data-home=PATH]".into()),
    }
    Ok(())
}

fn serve(reader: impl BufRead, mut writer: impl Write, data_home: &Path) -> io::Result<()> {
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
        let (response, shutdown) = match serde_json::from_slice::<Value>(&line) {
            Ok(frame) => match serde_json::from_value::<Request>(frame) {
                Ok(Request {
                    id: Some(id),
                    method,
                }) if id.is_string() || id.is_i64() => {
                    let (response, shutdown) = dispatch(id, &method, data_home);
                    (Some(response), shutdown)
                }
                Ok(Request { id: None, .. }) => (None, false),
                _ => (Some(error(Value::Null, -32600, "invalid request")), false),
            },
            Err(_) => (Some(error(Value::Null, -32700, "invalid JSON")), false),
        };
        if let Some(response) = response {
            serde_json::to_writer(&mut writer, &response)?;
            writer.write_all(b"\n")?;
            writer.flush()?;
        }
        if shutdown {
            return Ok(());
        }
    }
}

fn dispatch(id: Value, method: &str, data_home: &Path) -> (Value, bool) {
    let result = match method {
        "initialize" => {
            json!({"version": env!("CARGO_PKG_VERSION"), "dataHome": data_home, "tools": []})
        }
        "session/list" | "session/listArchived" => {
            match session_store::list_sessions(data_home, method == "session/listArchived") {
                Ok(sessions) => json!({"sessions": sessions}),
                Err(err) => return (error(id, -32603, &err.to_string()), false),
            }
        }
        "shutdown" => json!({}),
        _ => return (error(id, -32601, "method not found"), false),
    };
    (
        json!({"jsonrpc": "2.0", "id": id, "result": result}),
        method == "shutdown",
    )
}

fn error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}
