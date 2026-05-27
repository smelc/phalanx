use crate::discovery;
use crate::docker_discovery;
use crate::paths;
use crate::protocol::{Request, Response, SessionInfo, TranscriptSource, read_msg, write_msg};
use crate::transport::LocalPty;
use anyhow::{Context, Result, bail};
use portable_pty::PtySize;
use std::path::Path;
use std::time::SystemTime;
use tokio::net::{UnixListener, UnixStream};

pub async fn launch() -> Result<()> {
    let dir = paths::runtime_dir();
    tokio::fs::create_dir_all(&dir)
        .await
        .with_context(|| format!("create {}", dir.display()))?;

    let socket = paths::socket_path();
    let listener = bind_socket(&socket).await?;
    tracing::info!(socket = %socket.display(), "phalanxd listening");

    loop {
        let (stream, _) = listener.accept().await?;
        tokio::spawn(async move {
            if let Err(e) = handle_client(stream).await {
                tracing::warn!(error = %e, "client connection ended with error");
            }
        });
    }
}

async fn bind_socket(path: &Path) -> Result<UnixListener> {
    match UnixListener::bind(path) {
        Ok(l) => Ok(l),
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            match UnixStream::connect(path).await {
                Ok(_) => bail!("another phalanxd is listening on {}", path.display()),
                Err(_) => {
                    tracing::warn!(socket = %path.display(), "removing stale socket");
                    std::fs::remove_file(path).ok();
                    UnixListener::bind(path).context("rebind")
                }
            }
        }
        Err(e) => Err(e).with_context(|| format!("bind {}", path.display())),
    }
}

async fn handle_client(mut stream: UnixStream) -> Result<()> {
    loop {
        let req: Request = match read_msg(&mut stream).await {
            Ok(r) => r,
            Err(e) => {
                // A msgpack decode failure here means the client is speaking a
                // protocol the daemon doesn't know — almost certainly a fresh
                // build connecting to a stale daemon. Self-exit so the next
                // `phalanx` invocation auto-spawns a daemon with the new code.
                // Plain network EOF is not a mismatch; let the connection
                // close quietly.
                if e.downcast_ref::<rmp_serde::decode::Error>().is_some() {
                    tracing::warn!(error = %e, "protocol mismatch — daemon self-exiting");
                    std::process::exit(0);
                }
                return Ok(());
            }
        };
        match req {
            Request::Ping => {
                write_msg(&mut stream, &Response::Pong).await?;
            }
            Request::ListSessions => {
                let infos = collect_session_infos().await;
                write_msg(&mut stream, &Response::SessionList(infos)).await?;
            }
            Request::ReadTranscript { source } => {
                let entries = match source {
                    TranscriptSource::LocalFile { path } => {
                        discovery::parse_transcript(Path::new(&path)).await
                    }
                    TranscriptSource::DockerExec { container, path } => {
                        docker_discovery::parse_transcript_docker(&container, &path).await
                    }
                };
                write_msg(&mut stream, &Response::TranscriptContent { entries }).await?;
            }
            Request::KillSession { source, cwd } => {
                let result = match source {
                    TranscriptSource::LocalFile { .. } => {
                        discovery::kill_host_session(&cwd).await
                    }
                    TranscriptSource::DockerExec { container, .. } => {
                        docker_discovery::kill_docker_session(&container, &cwd).await
                    }
                };
                let resp = match result {
                    Ok(pids) => Response::SessionKilled { pids },
                    Err(e) => Response::Error(format!("kill: {e:#}")),
                };
                write_msg(&mut stream, &resp).await?;
            }
            Request::Spawn { cmd, cwd } => return handle_spawn(stream, cmd, cwd).await,
            other => {
                write_msg(
                    &mut stream,
                    &Response::Error(format!("unexpected request in idle: {other:?}")),
                )
                .await?;
            }
        }
    }
}

async fn collect_session_infos() -> Vec<SessionInfo> {
    let now = SystemTime::now();
    let (host, docker) = tokio::join!(
        discovery::discover_claude_sessions(),
        docker_discovery::discover_docker_sessions(),
    );

    let mut all: Vec<SessionInfo> = host
        .into_iter()
        .map(|d| to_session_info(d, "claude-host", now))
        .chain(
            docker
                .into_iter()
                .map(|d| to_session_info(d, "claude-docker", now)),
        )
        .collect();

    all.sort_by_key(|s| s.last_active_secs_ago);
    all
}

fn to_session_info(
    d: discovery::DiscoveredSession,
    source: &str,
    now: SystemTime,
) -> SessionInfo {
    SessionInfo {
        session_id: d.session_id,
        cwd: d.cwd,
        git_branch: d.git_branch,
        last_active_secs_ago: now
            .duration_since(d.last_active)
            .map(|x| x.as_secs())
            .unwrap_or(0),
        source: source.into(),
        transcript_source: Some(d.transcript_source),
        waiting_for_user: d.waiting_for_user,
    }
}

async fn handle_spawn(
    mut stream: UnixStream,
    cmd: Vec<String>,
    cwd: Option<String>,
) -> Result<()> {
    let pty = match LocalPty::spawn(cmd.clone(), cwd) {
        Ok(p) => p,
        Err(e) => {
            write_msg(&mut stream, &Response::Error(format!("spawn failed: {e:#}"))).await?;
            return Ok(());
        }
    };
    tracing::info!(?cmd, "session spawned");
    write_msg(&mut stream, &Response::Spawned).await?;

    let LocalPty {
        master,
        mut output_rx,
        input_tx,
        exit_rx,
    } = pty;

    let (mut socket_reader, mut socket_writer) = stream.into_split();
    let cmd_for_log = cmd.clone();

    let output_task = tokio::spawn(async move {
        loop {
            match output_rx.recv().await {
                Some(Ok(bytes)) => {
                    if write_msg(&mut socket_writer, &Response::Output(bytes))
                        .await
                        .is_err()
                    {
                        return;
                    }
                }
                Some(Err(e)) => {
                    tracing::warn!(error = %e, "pty read error");
                    break;
                }
                None => break,
            }
        }
        let exit_code = exit_rx.await.ok().flatten();
        tracing::info!(cmd = ?cmd_for_log, ?exit_code, "session ended");
        let _ = write_msg(&mut socket_writer, &Response::SessionEnded { exit_code }).await;
    });

    let input_task = tokio::spawn(async move {
        loop {
            match read_msg::<_, Request>(&mut socket_reader).await {
                Ok(Request::Input(bytes)) => {
                    if input_tx.send(bytes).await.is_err() {
                        break;
                    }
                }
                Ok(Request::Resize { rows, cols }) => {
                    let _ = master.resize(PtySize {
                        rows,
                        cols,
                        pixel_width: 0,
                        pixel_height: 0,
                    });
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
    });

    output_task.await.ok();
    input_task.abort();
    Ok(())
}
