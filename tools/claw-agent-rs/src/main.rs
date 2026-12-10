use std::{
    env, io,
    io::{BufRead, Read, Write},
    path::{Path, PathBuf},
};

use aiclaw_app_server::app_server::handle_frame;

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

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
        let (response, shutdown) = handle_frame(&line, data_home);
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
