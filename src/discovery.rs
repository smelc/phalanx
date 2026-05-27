use crate::protocol::{TranscriptEntry, TranscriptSource};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use tokio::io::{AsyncBufReadExt, BufReader};

#[derive(Debug, Clone)]
pub struct DiscoveredSession {
    pub session_id: String,
    pub cwd: String,
    pub git_branch: Option<String>,
    pub last_active: SystemTime,
    pub transcript_source: TranscriptSource,
    pub waiting_for_user: bool,
}

#[derive(Deserialize)]
struct LineMeta {
    #[serde(default)]
    cwd: Option<String>,
    #[serde(rename = "sessionId", default)]
    session_id: Option<String>,
    #[serde(rename = "gitBranch", default)]
    git_branch: Option<String>,
}

pub async fn discover_claude_sessions() -> Vec<DiscoveredSession> {
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Vec::new();
    };
    let projects_dir = home.join(".claude").join("projects");

    let mut entries = match tokio::fs::read_dir(&projects_dir).await {
        Ok(e) => e,
        Err(_) => return Vec::new(),
    };

    let mut sessions = Vec::new();
    while let Ok(Some(project)) = entries.next_entry().await {
        let project_path = project.path();
        if !project_path.is_dir() {
            continue;
        }
        if let Some(s) = newest_session_in(&project_path).await {
            sessions.push(s);
        }
    }
    sessions.sort_by_key(|s| std::cmp::Reverse(s.last_active));
    sessions
}

async fn newest_session_in(project_path: &Path) -> Option<DiscoveredSession> {
    let mut transcripts = tokio::fs::read_dir(project_path).await.ok()?;
    let mut newest: Option<(PathBuf, SystemTime)> = None;
    while let Ok(Some(entry)) = transcripts.next_entry().await {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(meta) = entry.metadata().await else {
            continue;
        };
        let Ok(mtime) = meta.modified() else {
            continue;
        };
        match &newest {
            Some((_, t)) if *t >= mtime => {}
            _ => newest = Some((path, mtime)),
        }
    }
    let (path, mtime) = newest?;
    let meta = parse_first_meta_line(&path).await?;
    let waiting_for_user = last_role(&path).await.as_deref() == Some("assistant");
    let path_str = path.to_string_lossy().into_owned();
    Some(DiscoveredSession {
        session_id: meta.session_id?,
        cwd: meta.cwd?,
        git_branch: meta.git_branch,
        last_active: mtime,
        transcript_source: TranscriptSource::LocalFile { path: path_str },
        waiting_for_user,
    })
}

async fn parse_first_meta_line(path: &Path) -> Option<LineMeta> {
    let file = tokio::fs::File::open(path).await.ok()?;
    let mut reader = BufReader::new(file);
    for _ in 0..5 {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await.ok()?;
        if n == 0 {
            return None;
        }
        let Ok(meta) = serde_json::from_str::<LineMeta>(&line) else {
            continue;
        };
        if meta.cwd.is_some() && meta.session_id.is_some() {
            return Some(meta);
        }
    }
    None
}

async fn last_role(path: &Path) -> Option<String> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut file = tokio::fs::File::open(path).await.ok()?;
    let len = file.metadata().await.ok()?.len();
    let start = len.saturating_sub(16 * 1024);
    file.seek(std::io::SeekFrom::Start(start)).await.ok()?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf).await.ok()?;
    let content = String::from_utf8_lossy(&buf);
    last_role_in_content(&content)
}

/// Scan a tail-of-transcript content string and return the role
/// ("user" or "assistant") of the most recent meaningful entry.
pub fn last_role_in_content(content: &str) -> Option<String> {
    let mut last: Option<String> = None;
    for line in content.lines() {
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        let typ = v.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if typ == "user" || typ == "assistant" {
            last = Some(typ.to_string());
        }
    }
    last
}

pub async fn parse_transcript(path: &Path) -> Vec<TranscriptEntry> {
    let Ok(content) = tokio::fs::read_to_string(path).await else {
        return Vec::new();
    };
    parse_transcript_content(&content)
}

/// Parse a JSONL transcript content string into structured entries.
/// Public so docker_discovery can reuse it on docker-exec'd content.
pub fn parse_transcript_content(content: &str) -> Vec<TranscriptEntry> {
    let mut entries = Vec::new();
    for line in content.lines() {
        if let Some(e) = parse_entry(line) {
            entries.push(e);
        }
    }
    entries
}

pub fn parse_first_meta_line_in_content(content: &str) -> Option<(String, String, Option<String>)> {
    for (i, line) in content.lines().enumerate() {
        if i >= 5 {
            break;
        }
        let Ok(meta) = serde_json::from_str::<LineMeta>(line) else {
            continue;
        };
        if let (Some(c), Some(s)) = (meta.cwd, meta.session_id) {
            return Some((s, c, meta.git_branch));
        }
    }
    None
}

fn parse_entry(line: &str) -> Option<TranscriptEntry> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    let typ = v.get("type")?.as_str()?;
    let timestamp = v
        .get("timestamp")
        .and_then(|t| t.as_str())
        .map(String::from);

    let (role, text) = match typ {
        "user" => {
            let msg = v.get("message")?;
            let content = msg.get("content")?;
            let text = extract_user_text(content)?;
            ("user", text)
        }
        "assistant" => {
            let msg = v.get("message")?;
            let content = msg.get("content")?.as_array()?;
            let text = extract_assistant_text(content);
            ("assistant", text)
        }
        _ => return None,
    };

    if text.trim().is_empty() {
        return None;
    }

    Some(TranscriptEntry {
        role: role.to_string(),
        timestamp,
        text,
    })
}

fn extract_user_text(content: &serde_json::Value) -> Option<String> {
    match content {
        serde_json::Value::String(s) => Some(s.clone()),
        serde_json::Value::Array(arr) => {
            let mut parts = Vec::new();
            for c in arr {
                let typ = c.get("type").and_then(|t| t.as_str()).unwrap_or("");
                if typ == "text" || typ.is_empty() {
                    if let Some(t) = c.get("text").and_then(|t| t.as_str()) {
                        parts.push(t.to_string());
                    }
                } else if typ == "tool_result" {
                    let res = match c.get("content") {
                        Some(serde_json::Value::String(s)) => s.clone(),
                        Some(other) => other.to_string(),
                        None => String::new(),
                    };
                    parts.push(format!("[tool_result: {}]", truncate(&res, 300)));
                }
            }
            Some(parts.join("\n"))
        }
        _ => None,
    }
}

fn extract_assistant_text(content: &[serde_json::Value]) -> String {
    let mut parts = Vec::new();
    for c in content {
        let typ = c.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match typ {
            "text" => {
                if let Some(t) = c.get("text").and_then(|t| t.as_str()) {
                    parts.push(t.to_string());
                }
            }
            "thinking" => {
                if let Some(t) = c.get("thinking").and_then(|t| t.as_str()) {
                    parts.push(format!("[thinking: {}]", truncate(t, 200)));
                }
            }
            "tool_use" => {
                let name = c.get("name").and_then(|n| n.as_str()).unwrap_or("?");
                let input = c
                    .get("input")
                    .map(|i| i.to_string())
                    .unwrap_or_default();
                parts.push(format!("[used {name}: {}]", truncate(&input, 150)));
            }
            _ => {}
        }
    }
    parts.join("\n")
}

fn truncate(s: &str, n: usize) -> String {
    if s.len() <= n {
        s.to_string()
    } else {
        let mut end = n;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}...", &s[..end])
    }
}

/// Find every claude process on the host whose `cwd` symlink points at
/// `target_cwd`, and SIGTERM it. We match on cwd (not fd) because Claude
/// opens the transcript per-write rather than keeping it open, so `lsof` on
/// the .jsonl file is empty for idle sessions.
pub async fn kill_host_session(target_cwd: &str) -> anyhow::Result<Vec<i32>> {
    let target = target_cwd.to_string();
    tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<i32>> {
        let mut killed = Vec::new();
        for entry in std::fs::read_dir("/proc")?.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Ok(pid) = name_str.parse::<i32>() else {
                continue;
            };
            if !cwd_matches(pid, &target) {
                continue;
            }
            if !is_claude_proc(pid) {
                continue;
            }
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
            killed.push(pid);
        }
        Ok(killed)
    })
    .await?
}

fn cwd_matches(pid: i32, target_cwd: &str) -> bool {
    match std::fs::read_link(format!("/proc/{pid}/cwd")) {
        Ok(p) => p.to_string_lossy() == target_cwd,
        Err(_) => false,
    }
}

fn is_claude_proc(pid: i32) -> bool {
    let comm = std::fs::read_to_string(format!("/proc/{pid}/comm")).unwrap_or_default();
    if comm.trim() == "claude" {
        return true;
    }
    let cmdline = std::fs::read_to_string(format!("/proc/{pid}/cmdline")).unwrap_or_default();
    for arg in cmdline.split('\0').filter(|a| !a.is_empty()) {
        if let Some(name) = std::path::Path::new(arg)
            .file_name()
            .and_then(|s| s.to_str())
        {
            if name == "claude" {
                return true;
            }
        }
    }
    false
}
