use anyhow::Result;
use clap::{Parser, Subcommand};

mod client;
mod daemon;
mod discovery;
mod docker_discovery;
mod paths;
mod protocol;
mod run;
mod transport;
mod tui;

#[derive(Parser)]
#[command(name = "phalanx", about, version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Spawn an AI under the daemon and attach to it from this terminal.
    Run {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, required = true)]
        cmd: Vec<String>,
    },
    /// Run the daemon. Usually started automatically by `phalanx`.
    Daemon,
    /// Print the list of discovered Claude sessions (debug helper).
    ListSessions,
    /// Print the parsed entries of a Claude transcript file (debug helper).
    ReadTranscript {
        /// Path to the .jsonl transcript (inside `--container` if specified)
        path: String,
        /// How many trailing entries to show (default 5)
        #[arg(short, long, default_value_t = 5)]
        tail: usize,
        /// Read via `docker exec cat` in this container instead of from host filesystem
        #[arg(long)]
        container: Option<String>,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing();
    match Cli::parse().command {
        None => tui::launch().await,
        Some(Command::Run { cmd }) => run::launch(cmd).await,
        Some(Command::Daemon) => daemon::launch().await,
        Some(Command::ListSessions) => list_sessions().await,
        Some(Command::ReadTranscript {
            path,
            tail,
            container,
        }) => read_transcript(path, tail, container).await,
    }
}

async fn read_transcript(path: String, tail: usize, container: Option<String>) -> Result<()> {
    use crate::client::Client;
    use crate::protocol::{Request, Response, TranscriptSource};
    use anyhow::bail;

    let source = match container {
        Some(c) => TranscriptSource::DockerExec { container: c, path },
        None => TranscriptSource::LocalFile { path },
    };

    let mut c = Client::connect_or_spawn().await?;
    match c.request(Request::ReadTranscript { source }).await? {
        Response::TranscriptContent { entries } => {
            let total = entries.len();
            let start = total.saturating_sub(tail);
            for entry in &entries[start..] {
                let ts = entry.timestamp.as_deref().unwrap_or("");
                let snippet: String = entry.text.chars().take(120).collect();
                let snippet = snippet.replace('\n', " | ");
                println!("[{:9}] {ts}  {snippet}", entry.role);
            }
            eprintln!("({total} entries total, showing last {})", total.min(tail));
            Ok(())
        }
        other => bail!("unexpected response: {other:?}"),
    }
}

async fn list_sessions() -> Result<()> {
    use crate::client::Client;
    use crate::protocol::{Request, Response};
    use anyhow::bail;

    let mut c = Client::connect_or_spawn().await?;
    match c.request(Request::ListSessions).await? {
        Response::SessionList(infos) => {
            for info in &infos {
                let branch = info
                    .git_branch
                    .as_deref()
                    .map(|b| format!("  [{b}]"))
                    .unwrap_or_default();
                let bell = if info.waiting_for_user && info.last_active_secs_ago < 3600 {
                    " 🔔"
                } else {
                    ""
                };
                let container = match &info.transcript_source {
                    Some(crate::protocol::TranscriptSource::DockerExec {
                        container, ..
                    }) => format!("🐳{container}:"),
                    _ => String::new(),
                };
                println!(
                    "{}  {container}{}  ({}s ago){branch}{bell}",
                    info.session_id, info.cwd, info.last_active_secs_ago
                );
            }
            eprintln!("({} sessions)", infos.len());
            Ok(())
        }
        other => bail!("unexpected response: {other:?}"),
    }
}

fn init_tracing() {
    use tracing_subscriber::{EnvFilter, fmt};
    let filter =
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();
}
