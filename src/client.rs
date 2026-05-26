use crate::paths;
use crate::protocol::{Request, Response, read_msg, write_msg};
use anyhow::{Context, Result, anyhow};
use std::time::Duration;
use tokio::net::UnixStream;

pub struct Client {
    stream: UnixStream,
}

impl Client {
    pub async fn connect() -> Result<Self> {
        let socket = paths::socket_path();
        let stream = UnixStream::connect(&socket)
            .await
            .with_context(|| format!("connect to {}", socket.display()))?;
        Ok(Self { stream })
    }

    pub async fn connect_or_spawn() -> Result<Self> {
        if let Ok(c) = Self::connect().await {
            return Ok(c);
        }
        tracing::info!("daemon not responding, spawning");
        spawn_daemon()?;

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        loop {
            if let Ok(c) = Self::connect().await {
                return Ok(c);
            }
            if std::time::Instant::now() > deadline {
                return Err(anyhow!("daemon did not start within 3s"));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    pub async fn send(&mut self, req: Request) -> Result<()> {
        write_msg(&mut self.stream, &req).await
    }

    pub async fn recv(&mut self) -> Result<Response> {
        read_msg(&mut self.stream).await
    }

    pub async fn request(&mut self, req: Request) -> Result<Response> {
        self.send(req).await?;
        self.recv().await
    }

    pub fn into_inner(self) -> UnixStream {
        self.stream
    }
}

fn spawn_daemon() -> Result<()> {
    use std::os::unix::process::CommandExt;
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe().context("current_exe")?;
    let dir = paths::runtime_dir();
    std::fs::create_dir_all(&dir).context("create runtime dir")?;
    let log_path = paths::daemon_log_path();
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .with_context(|| format!("open {}", log_path.display()))?;
    let log_dup = log.try_clone().context("dup log fd")?;

    let mut cmd = Command::new(&exe);
    cmd.arg("daemon");
    cmd.stdin(Stdio::null());
    cmd.stdout(log_dup);
    cmd.stderr(log);
    unsafe {
        cmd.pre_exec(|| {
            if libc::setsid() == -1 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    cmd.spawn().context("spawn daemon")?;
    Ok(())
}
