use std::{
    cell::RefCell,
    io::{self, BufRead, Read, Write},
    path::PathBuf,
    process::Stdio,
};

use serde::de::DeserializeOwned;
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::Command,
    time::timeout,
};

use super::*;

const WORKER_ARG: &str = "--aiclaw-code-worker";
const FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Initialization {
    source: String,
    summary: Value,
    budget_ms: u64,
}

#[derive(Serialize, Deserialize)]
enum Packet {
    Request(Request),
    Finished(Result<(), String>),
}

pub fn worker_command() -> Option<io::Result<()>> {
    let mut args = std::env::args_os();
    args.next();
    (args.next().is_some_and(|arg| arg == WORKER_ARG) && args.next().is_none()).then(run_worker)
}

fn run_worker() -> io::Result<()> {
    let mut input = io::stdin().lock();
    let output = io::stdout().lock();
    let initial: Initialization = read_frame(&mut input)?;
    if initial.source.len() > SCRIPT_BYTES || !initial.summary.is_array() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid Code Mode initialization",
        ));
    }
    let pipe = RefCell::new((input, output));
    let result = execute(
        &initial.source,
        initial.summary,
        &CancellationToken::new(),
        Duration::from_millis(initial.budget_ms).min(CPU_BUDGET),
        Instant::now() + CELL_LIFETIME,
        move |request| {
            let (input, output) = &mut *pipe.borrow_mut();
            output
                .write_all(&encode(&Packet::Request(request)).map_err(display)?)
                .map_err(display)?;
            output.flush().map_err(display)?;
            read_frame::<Result<String, String>>(input).map_err(display)?
        },
    )
    .map_err(|error| limit_text(&error, VALUE_BYTES).to_owned());
    let mut output = io::stdout().lock();
    output.write_all(&encode(&Packet::Finished(result))?)?;
    output.flush()
}

pub(super) async fn supervise(
    executable: PathBuf,
    source: String,
    summary: Value,
    mut host: Host,
    control: CellControl,
    budget: Duration,
) {
    let result = supervise_child(executable, source, summary, &mut host, &control, budget).await;
    let report = result.unwrap_or_else(|error| Err(format!("Code Mode 工作进程通信失败：{error}")));
    control.report(host.events, report).await;
}

async fn supervise_child(
    executable: PathBuf,
    source: String,
    summary: Value,
    host: &mut Host,
    control: &CellControl,
    budget: Duration,
) -> io::Result<Result<(), String>> {
    let mut command = Command::new(executable);
    command
        .arg(WORKER_ARG)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .env_clear()
        .current_dir(std::env::temp_dir())
        .kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(0x08000000); // CREATE_NO_WINDOW
    let mut child = command.spawn()?;
    let mut input = child.stdin.take().expect("piped worker stdin");
    let mut output = BufReader::new(child.stdout.take().expect("piped worker stdout"));
    let initial = Initialization {
        source,
        summary,
        budget_ms: budget.as_millis() as u64,
    };
    let result = tokio::select! {
        biased;
        _ = control.cancel.cancelled() => Err(io::Error::new(io::ErrorKind::Interrupted, "worker cancelled")),
        _ = tokio::time::sleep_until(control.deadline) => Err(io::Error::new(io::ErrorKind::TimedOut, "脚本达到运行时限")),
        result = relay(&mut input, &mut output, host, initial) => result,
    };
    drop(input);
    if result.is_ok() {
        let exited = tokio::select! {
            biased;
            _ = control.cancel.cancelled() => None,
            status = timeout(Duration::from_secs(5), child.wait()) => status.ok(),
        };
        match exited {
            Some(Ok(status)) if status.success() => return result,
            Some(Ok(status)) => {
                return Err(io::Error::other(format!("worker exited with {status}")));
            }
            Some(Err(error)) => return Err(error),
            None => {}
        }
    }
    let _ = child.kill().await;
    result.and_then(|_| {
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "worker did not exit",
        ))
    })
}

async fn relay(
    mut input: impl AsyncWrite + Unpin,
    mut output: impl AsyncBufRead + Unpin,
    host: &mut Host,
    initial: Initialization,
) -> io::Result<Result<(), String>> {
    input.write_all(&encode(&initial)?).await?;
    input.flush().await?;
    loop {
        let mut frame = Vec::new();
        (&mut output)
            .take((FRAME_BYTES + 1) as u64)
            .read_until(b'\n', &mut frame)
            .await?;
        match decode(&frame)? {
            Packet::Request(request) => {
                let reply = host.handle(request).await;
                input.write_all(&encode(&reply)?).await?;
                input.flush().await?;
            }
            Packet::Finished(result) => return Ok(result),
        }
    }
}

fn read_frame<T: DeserializeOwned>(input: &mut impl BufRead) -> io::Result<T> {
    let mut frame = Vec::new();
    Read::take(input, (FRAME_BYTES + 1) as u64).read_until(b'\n', &mut frame)?;
    decode(&frame)
}

fn decode<T: DeserializeOwned>(frame: &[u8]) -> io::Result<T> {
    if frame.len() > FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Code Mode frame exceeds 16 MiB",
        ));
    }
    if frame.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "incomplete Code Mode frame",
        ));
    }
    Ok(serde_json::from_slice(frame)?)
}

fn encode(value: &impl Serialize) -> io::Result<Vec<u8>> {
    let mut frame = serde_json::to_vec(value)?;
    if frame.len() >= FRAME_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Code Mode frame exceeds 16 MiB",
        ));
    }
    frame.push(b'\n');
    Ok(frame)
}
