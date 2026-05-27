use crate::discovery::{
    DiscoveredSession, last_role_in_content, parse_first_meta_line_in_content,
    parse_transcript_content,
};
use crate::protocol::{TranscriptEntry, TranscriptSource};
use anyhow::{Context, Result};
use bollard::Docker;
use bollard::exec::{CreateExecOptions, StartExecResults};
use bollard::models::ContainerSummary;
use bollard::query_parameters::ListContainersOptions;
use std::time::{Duration, SystemTime};
use tokio_stream::StreamExt;

const SCAN_SCRIPT: &str = r#"
set +e
for proj in /home/*/.claude/projects /root/.claude/projects; do
  [ -d "$proj" ] || continue
  for d in "$proj"/*/; do
    [ -d "$d" ] || continue
    newest=""
    newest_t=0
    for f in "$d"*.jsonl; do
      [ -f "$f" ] || continue
      t=$(stat -c %Y "$f" 2>/dev/null) || continue
      [ "$t" -gt "$newest_t" ] && { newest="$f"; newest_t="$t"; }
    done
    [ -z "$newest" ] && continue
    echo "_PHALANX_SESSION_BEGIN_"
    echo "MTIME=$newest_t"
    echo "PATH=$newest"
    echo "_PHALANX_HEAD_BEGIN_"
    head -5 "$newest"
    echo "_PHALANX_HEAD_END_"
    echo "_PHALANX_TAIL_BEGIN_"
    tail -c 16384 "$newest"
    echo "_PHALANX_TAIL_END_"
    echo "_PHALANX_SESSION_END_"
  done
done
"#;

pub async fn discover_docker_sessions() -> Vec<DiscoveredSession> {
    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(e) => {
            tracing::debug!(error = %e, "docker not available");
            return Vec::new();
        }
    };

    let containers = match docker
        .list_containers(Some(ListContainersOptions {
            all: false,
            ..Default::default()
        }))
        .await
    {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(error = %e, "list_containers failed");
            return Vec::new();
        }
    };

    let mut all = Vec::new();
    for c in containers {
        let id = match &c.id {
            Some(id) => id.clone(),
            None => continue,
        };
        let name = container_display_name(&c);
        match scan_container(&docker, &id, &name).await {
            Ok(sessions) => {
                if !sessions.is_empty() {
                    tracing::debug!(container = %name, n = sessions.len(), "discovered docker sessions");
                }
                all.extend(sessions);
            }
            Err(e) => {
                tracing::debug!(container = %name, error = %e, "scan failed");
            }
        }
    }
    all
}

fn container_display_name(c: &ContainerSummary) -> String {
    c.names
        .as_ref()
        .and_then(|n| n.first())
        .map(|n| n.trim_start_matches('/').to_string())
        .or_else(|| c.id.as_ref().map(|id| id.chars().take(12).collect()))
        .unwrap_or_default()
}

async fn scan_container(
    docker: &Docker,
    id: &str,
    container_name: &str,
) -> Result<Vec<DiscoveredSession>> {
    let output = exec_capture(docker, id, &["sh", "-c", SCAN_SCRIPT]).await?;
    Ok(parse_scan_output(&output, container_name))
}

async fn exec_capture(docker: &Docker, id: &str, cmd: &[&str]) -> Result<String> {
    let cmd_vec: Vec<String> = cmd.iter().map(|s| s.to_string()).collect();
    let exec = docker
        .create_exec(
            id,
            CreateExecOptions {
                attach_stdout: Some(true),
                attach_stderr: Some(false),
                cmd: Some(cmd_vec),
                ..Default::default()
            },
        )
        .await
        .context("create_exec")?;

    let mut buf = Vec::new();
    if let StartExecResults::Attached { mut output, .. } = docker
        .start_exec(&exec.id, None)
        .await
        .context("start_exec")?
    {
        while let Some(msg) = output.next().await {
            if let Ok(log) = msg {
                use bollard::container::LogOutput;
                if let LogOutput::StdOut { message } = log {
                    buf.extend_from_slice(&message);
                }
            }
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[derive(Default)]
struct ScanSession {
    mtime: u64,
    path: String,
    head: String,
    tail: String,
}

#[derive(Clone, Copy)]
enum ParseState {
    Outside,
    Header,
    Head,
    Tail,
    Between,
}

fn parse_scan_output(output: &str, container_name: &str) -> Vec<DiscoveredSession> {
    let mut sessions = Vec::new();
    let mut state = ParseState::Outside;
    let mut current = ScanSession::default();

    for line in output.lines() {
        match line {
            "_PHALANX_SESSION_BEGIN_" => {
                current = ScanSession::default();
                state = ParseState::Header;
            }
            "_PHALANX_HEAD_BEGIN_" => state = ParseState::Head,
            "_PHALANX_HEAD_END_" => state = ParseState::Between,
            "_PHALANX_TAIL_BEGIN_" => state = ParseState::Tail,
            "_PHALANX_TAIL_END_" => state = ParseState::Between,
            "_PHALANX_SESSION_END_" => {
                if let Some(session) = to_discovered(&current, container_name) {
                    sessions.push(session);
                }
                state = ParseState::Outside;
            }
            _ => match state {
                ParseState::Header => {
                    if let Some(v) = line.strip_prefix("MTIME=") {
                        current.mtime = v.parse().unwrap_or(0);
                    } else if let Some(v) = line.strip_prefix("PATH=") {
                        current.path = v.to_string();
                    }
                }
                ParseState::Head => {
                    current.head.push_str(line);
                    current.head.push('\n');
                }
                ParseState::Tail => {
                    current.tail.push_str(line);
                    current.tail.push('\n');
                }
                _ => {}
            },
        }
    }
    sessions
}

fn to_discovered(scan: &ScanSession, container_name: &str) -> Option<DiscoveredSession> {
    let (session_id, cwd, git_branch) = parse_first_meta_line_in_content(&scan.head)?;
    let waiting_for_user = last_role_in_content(&scan.tail).as_deref() == Some("assistant");
    let last_active = SystemTime::UNIX_EPOCH + Duration::from_secs(scan.mtime);
    Some(DiscoveredSession {
        session_id,
        cwd,
        git_branch,
        last_active,
        transcript_source: TranscriptSource::DockerExec {
            container: container_name.to_string(),
            path: scan.path.clone(),
        },
        waiting_for_user,
    })
}

pub async fn parse_transcript_docker(container: &str, path: &str) -> Vec<TranscriptEntry> {
    let docker = match Docker::connect_with_local_defaults() {
        Ok(d) => d,
        Err(_) => return Vec::new(),
    };
    let Some(id) = find_container_id(&docker, container).await else {
        return Vec::new();
    };
    match exec_capture(&docker, &id, &["cat", path]).await {
        Ok(content) => parse_transcript_content(&content),
        Err(_) => Vec::new(),
    }
}

const KILL_SCRIPT: &str = r#"
TARGET="$1"
for pid_dir in /proc/[0-9]*; do
  pidnum=$(basename "$pid_dir")
  cwd=$(readlink "$pid_dir/cwd" 2>/dev/null)
  [ "$cwd" = "$TARGET" ] || continue
  comm=$(cat "$pid_dir/comm" 2>/dev/null)
  cmdline=$(tr "\0" " " < "$pid_dir/cmdline" 2>/dev/null)
  if [ "$comm" = "claude" ] || echo "$cmdline" | grep -qE '(^|/)claude($| )'; then
    kill -TERM "$pidnum" 2>/dev/null && echo "$pidnum"
  fi
done
"#;

/// Match by in-container cwd + claude executable name and SIGTERM. We can't
/// match by fd (claude doesn't keep the transcript open) and we can't use
/// host /proc (different pid namespace), so we shell into the container.
pub async fn kill_docker_session(container: &str, target_cwd: &str) -> anyhow::Result<Vec<i32>> {
    let docker =
        Docker::connect_with_local_defaults().map_err(|e| anyhow::anyhow!("docker: {e}"))?;
    let Some(id) = find_container_id(&docker, container).await else {
        anyhow::bail!("container `{container}` is not running");
    };
    let output = exec_capture(
        &docker,
        &id,
        &["sh", "-c", KILL_SCRIPT, "phalanx-kill", target_cwd],
    )
    .await?;
    let mut killed = Vec::new();
    for line in output.lines() {
        if let Ok(pid) = line.trim().parse::<i32>() {
            killed.push(pid);
        }
    }
    Ok(killed)
}

async fn find_container_id(docker: &Docker, name: &str) -> Option<String> {
    let containers = docker
        .list_containers(Some(ListContainersOptions {
            all: false,
            ..Default::default()
        }))
        .await
        .ok()?;
    for c in containers {
        let names = c.names.as_ref()?;
        for n in names {
            if n.trim_start_matches('/') == name {
                return c.id.clone();
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_session(path: &str, mtime: u64, branch: &str, last_role: &str) -> String {
        let head = format!(
            "{{\"type\":\"file-history-snapshot\"}}\n{{\"type\":\"user\",\"cwd\":\"/tmp/work\",\"sessionId\":\"sid-{branch}\",\"gitBranch\":\"{branch}\"}}"
        );
        let tail = format!("{{\"type\":\"{last_role}\"}}");
        format!(
            "_PHALANX_SESSION_BEGIN_\n\
             MTIME={mtime}\n\
             PATH={path}\n\
             _PHALANX_HEAD_BEGIN_\n\
             {head}\n\
             _PHALANX_HEAD_END_\n\
             _PHALANX_TAIL_BEGIN_\n\
             {tail}\n\
             _PHALANX_TAIL_END_\n\
             _PHALANX_SESSION_END_\n"
        )
    }

    #[test]
    fn parse_scan_output_empty() {
        assert!(parse_scan_output("", "ctnr").is_empty());
    }

    #[test]
    fn parse_scan_output_one_session_marked_waiting() {
        let out = sample_session("/a/b.jsonl", 1_700_000_000, "main", "assistant");
        let sessions = parse_scan_output(&out, "stategraph-server-1");
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.cwd, "/tmp/work");
        assert_eq!(s.session_id, "sid-main");
        assert_eq!(s.git_branch.as_deref(), Some("main"));
        assert!(s.waiting_for_user);
        match &s.transcript_source {
            TranscriptSource::DockerExec { container, path } => {
                assert_eq!(container, "stategraph-server-1");
                assert_eq!(path, "/a/b.jsonl");
            }
            other => panic!("expected DockerExec, got {other:?}"),
        }
    }

    #[test]
    fn parse_scan_output_user_last_means_not_waiting() {
        let out = sample_session("/a/b.jsonl", 1, "feature", "user");
        let sessions = parse_scan_output(&out, "x");
        assert_eq!(sessions.len(), 1);
        assert!(!sessions[0].waiting_for_user);
    }

    #[test]
    fn parse_scan_output_two_sessions() {
        let combined = format!(
            "{}{}",
            sample_session("/p1.jsonl", 10, "main", "assistant"),
            sample_session("/p2.jsonl", 20, "feat", "user"),
        );
        let sessions = parse_scan_output(&combined, "ctnr");
        assert_eq!(sessions.len(), 2);
    }
}
