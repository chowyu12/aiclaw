use serde_json::Value;
use std::{
    io::{self, BufRead, Read, Write},
    sync::mpsc::{Sender, channel},
};
use tokio::sync::oneshot;

const MAX_INPUT: usize = 16 * 1024 * 1024;

pub fn safe(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control() || matches!(ch, '\n' | '\t'))
        .collect()
}

#[derive(Clone)]
pub struct Console(Sender<WriteRequest>);

struct WriteRequest {
    stderr: bool,
    text: String,
    result: oneshot::Sender<io::Result<()>>,
}

impl Console {
    pub fn new() -> Self {
        let (sender, receiver) = channel::<WriteRequest>();
        std::thread::spawn(move || {
            let stdout = io::stdout();
            let stderr = io::stderr();
            while let Ok(request) = receiver.recv() {
                let result = if request.stderr {
                    write_text(stderr.lock(), &request.text)
                } else {
                    write_text(stdout.lock(), &request.text)
                };
                let _ = request.result.send(result);
            }
        });
        Self(sender)
    }

    pub async fn write(&self, stderr: bool, text: impl Into<String>) -> Result<(), String> {
        let (result, received) = oneshot::channel();
        self.0
            .send(WriteRequest {
                stderr,
                text: text.into(),
                result,
            })
            .map_err(|_| "terminal output is unavailable")?;
        received
            .await
            .map_err(|_| "terminal output is unavailable")?
            .map_err(|error| error.to_string())
    }

    pub async fn event(&self, event: Value) -> Result<(), String> {
        self.write(false, format!("{event}\n")).await
    }
}

fn write_text(mut writer: impl Write, text: &str) -> io::Result<()> {
    writer.write_all(text.as_bytes())?;
    writer.flush()
}

pub struct Input(Sender<ReadRequest>);

struct ReadRequest {
    entire_stream: bool,
    result: oneshot::Sender<Result<Option<String>, String>>,
}

impl Input {
    pub fn new() -> Self {
        let (sender, receiver) = channel::<ReadRequest>();
        std::thread::spawn(move || {
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            while let Ok(request) = receiver.recv() {
                let _ = request
                    .result
                    .send(read_text(&mut reader, request.entire_stream));
            }
        });
        Self(sender)
    }

    pub async fn read(&self, entire_stream: bool) -> Result<Option<String>, String> {
        let (result, received) = oneshot::channel();
        self.0
            .send(ReadRequest {
                entire_stream,
                result,
            })
            .map_err(|_| "terminal input is unavailable")?;
        received
            .await
            .map_err(|_| "terminal input is unavailable")?
    }
}

fn read_text(reader: &mut impl BufRead, entire_stream: bool) -> Result<Option<String>, String> {
    let mut bytes = Vec::new();
    let mut bounded = reader.take(MAX_INPUT as u64 + 1);
    let n = if entire_stream {
        bounded.read_to_end(&mut bytes)
    } else {
        bounded.read_until(b'\n', &mut bytes)
    }
    .map_err(|error| error.to_string())?;
    if n > MAX_INPUT {
        return Err("terminal input exceeds 16 MiB".into());
    }
    if n == 0 {
        return Ok(None);
    }
    let text = String::from_utf8(bytes).map_err(|_| "terminal input must be UTF-8")?;
    Ok(Some(if entire_stream {
        text
    } else {
        text.trim_end_matches(['\r', '\n']).into()
    }))
}
