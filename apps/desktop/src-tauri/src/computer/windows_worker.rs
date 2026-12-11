use std::{io::Write, path::Path, process::Stdio, time::Duration};

use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

const CREATE_NO_WINDOW: u32 = 0x08000000;

pub(super) async fn exchange(
    program: &Path,
    args: &[String],
    input: Option<&[u8]>,
    max_output: u64,
    budget: Duration,
) -> Result<Vec<u8>, String> {
    let mut child = Command::new(program)
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| "无法启动 Windows 电脑操作进程")?;
    let stdout = child.stdout.take().ok_or("无法读取 Windows 电脑操作结果")?;
    let mut output = Vec::new();
    let result = timeout(budget, async {
        if let Some(input) = input {
            let mut stdin = child.stdin.take().ok_or("无法写入 Windows 电脑操作参数")?;
            stdin
                .write_all(input)
                .await
                .map_err(|_| "无法写入 Windows 电脑操作参数")?;
        }
        stdout
            .take(max_output + 1)
            .read_to_end(&mut output)
            .await
            .map_err(|_| "无法读取 Windows 电脑操作数据")?;
        if output.len() as u64 > max_output {
            return Err("Windows 电脑操作数据超出上限");
        }
        let status = child.wait().await.map_err(|_| "Windows 电脑操作进程异常")?;
        if !status.success() {
            return Err("Windows 电脑操作进程未正常结束");
        }
        Ok(())
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            let _ = child.kill().await;
            return Err(error.into());
        }
        Err(_) => {
            let _ = child.kill().await;
            return Err("Windows 电脑操作超时".into());
        }
    }
    match output.first() {
        Some(0) if output.len() > 1 => {
            output.remove(0);
            Ok(output)
        }
        Some(1) => Err(String::from_utf8_lossy(&output[1..])
            .chars()
            .take(240)
            .collect()),
        _ => Err("Windows 电脑操作进程返回了无效的数据".into()),
    }
}

pub(super) fn reply(result: Result<Vec<u8>, &'static str>) -> i32 {
    let mut output = std::io::stdout().lock();
    let written = match result {
        Ok(data) => output.write_all(&[0]).and_then(|_| output.write_all(&data)),
        Err(error) => output
            .write_all(&[1])
            .and_then(|_| output.write_all(error.as_bytes())),
    };
    i32::from(written.and_then(|_| output.flush()).is_err())
}
