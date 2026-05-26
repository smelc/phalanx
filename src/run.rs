use crate::client::Client;
use crate::protocol::{Request, Response, read_msg, write_msg};
use anyhow::{Context, Result, bail};
use crossterm::terminal;
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

pub async fn launch(cmd: Vec<String>) -> Result<()> {
    let cwd = std::env::current_dir()
        .ok()
        .and_then(|p| p.into_os_string().into_string().ok());

    let client = Client::connect_or_spawn().await?;
    let stream = client.into_inner();
    let (mut reader, writer) = stream.into_split();
    let writer = Arc::new(Mutex::new(writer));

    {
        let mut w = writer.lock().await;
        write_msg(&mut *w, &Request::Spawn { cmd, cwd }).await?;
    }

    match read_msg::<_, Response>(&mut reader).await? {
        Response::Spawned => {}
        Response::Error(msg) => bail!("spawn failed: {msg}"),
        other => bail!("unexpected response: {other:?}"),
    }

    let stdin_tty = std::io::stdin().is_terminal();
    let stdout_tty = std::io::stdout().is_terminal();

    if stdout_tty {
        let (cols, rows) = terminal::size().unwrap_or((80, 24));
        let mut w = writer.lock().await;
        let _ = write_msg(&mut *w, &Request::Resize { rows, cols }).await;
    }

    let _raw_guard = if stdin_tty {
        terminal::enable_raw_mode().context("enable raw mode")?;
        Some(RawGuard)
    } else {
        None
    };

    let writer_stdin = Arc::clone(&writer);
    let stdin_task = tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        let mut buf = [0u8; 4096];
        loop {
            let n = match stdin.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => n,
            };
            let bytes = buf[..n].to_vec();
            let mut w = writer_stdin.lock().await;
            if write_msg(&mut *w, &Request::Input(bytes)).await.is_err() {
                return;
            }
        }
        // EOF on stdin: half-close the socket so the daemon drops PTY input.
        let mut w = writer_stdin.lock().await;
        let _ = w.shutdown().await;
    });

    let winch_task = if stdout_tty {
        let writer_winch = Arc::clone(&writer);
        Some(tokio::spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            if let Ok(mut sig) = signal(SignalKind::window_change()) {
                while sig.recv().await.is_some() {
                    let (cols, rows) = terminal::size().unwrap_or((80, 24));
                    let mut w = writer_winch.lock().await;
                    let _ = write_msg(&mut *w, &Request::Resize { rows, cols }).await;
                }
            }
        }))
    } else {
        None
    };

    let mut exit_code = 0i32;
    loop {
        match read_msg::<_, Response>(&mut reader).await {
            Ok(Response::Output(bytes)) => {
                let mut out = std::io::stdout().lock();
                out.write_all(&bytes).ok();
                out.flush().ok();
            }
            Ok(Response::SessionEnded { exit_code: ec }) => {
                exit_code = ec.unwrap_or(0);
                break;
            }
            Ok(Response::Error(msg)) => {
                eprintln!("\r\ndaemon error: {msg}");
                exit_code = 1;
                break;
            }
            Ok(_) => continue,
            Err(_) => break,
        }
    }

    stdin_task.abort();
    if let Some(t) = winch_task {
        t.abort();
    }
    drop(_raw_guard);
    std::process::exit(exit_code);
}

struct RawGuard;
impl Drop for RawGuard {
    fn drop(&mut self) {
        let _ = terminal::disable_raw_mode();
    }
}
