use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum TranscriptSource {
    LocalFile { path: String },
    DockerExec { container: String, path: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Request {
    Ping,
    ListSessions,
    ReadTranscript { source: TranscriptSource },
    KillSession {
        source: TranscriptSource,
        /// The session's cwd (host path for LocalFile, in-container path for
        /// DockerExec). Used to identify the right Claude process — fd-walking
        /// alone misses idle Claudes that don't keep the transcript open.
        cwd: String,
    },
    Spawn {
        cmd: Vec<String>,
        cwd: Option<String>,
    },
    Input(Vec<u8>),
    Resize {
        rows: u16,
        cols: u16,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionInfo {
    pub session_id: String,
    pub cwd: String,
    pub git_branch: Option<String>,
    pub last_active_secs_ago: u64,
    pub source: String,
    pub transcript_source: Option<TranscriptSource>,
    pub waiting_for_user: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub role: String,
    pub timestamp: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Response {
    Pong,
    SessionList(Vec<SessionInfo>),
    TranscriptContent { entries: Vec<TranscriptEntry> },
    SessionKilled { pids: Vec<i32> },
    Spawned,
    Output(Vec<u8>),
    SessionEnded { exit_code: Option<i32> },
    Error(String),
}

pub async fn write_msg<W, M>(stream: &mut W, msg: &M) -> Result<()>
where
    W: AsyncWrite + Unpin,
    M: Serialize,
{
    let bytes = rmp_serde::to_vec(msg)?;
    let len: u32 = bytes.len().try_into()?;
    stream.write_u32(len).await?;
    stream.write_all(&bytes).await?;
    stream.flush().await?;
    Ok(())
}

pub async fn read_msg<R, M>(stream: &mut R) -> Result<M>
where
    R: AsyncRead + Unpin,
    M: for<'de> Deserialize<'de>,
{
    let len = stream.read_u32().await? as usize;
    let mut buf = vec![0u8; len];
    stream.read_exact(&mut buf).await?;
    Ok(rmp_serde::from_slice(&buf)?)
}
