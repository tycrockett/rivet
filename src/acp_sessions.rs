//! Saved-session listing for ACP, Claude Code, and Rho harnesses, backing
//! `@rivet/resume`, `@rivet/continue`, and the resume picker in native agent tabs.
//!
//! Routes ACP `session/list` through the tab's live [`AcpClient`] / `acpd`
//! connection with `nextCursor` pagination whenever available, lists Claude Code
//! sessions directly from `~/.claude/projects/<dashed-cwd>/*.jsonl` without
//! spawning a subprocess, and falls back to a one-off ACP probe only for exited
//! tabs without a live client.

use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::Child,
    sync::mpsc,
    thread,
    time::{Duration, Instant, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// How long a fallback probe harness gets to start up and answer requests.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);
/// Default page size for local filesystem-backed Claude session pagination.
const CLAUDE_PAGE_SIZE: usize = 30;

/// One saved session reported by a harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub title: Option<String>,
    /// Last activity, Unix ms.
    pub updated_at_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_prompt: Option<String>,
}

/// One page of saved sessions with an optional pagination cursor (`nextCursor`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SessionListPage {
    pub sessions: Vec<SessionSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Lists one page of saved sessions for `cwd`, preferring the live `client`
/// (ACP `session/list` via `acpd`, or zero-subprocess Claude JSONL scan) and
/// falling back to a one-off probe only when no live client is available.
pub fn list_sessions_page(
    client: Option<&crate::acp::AcpClient>,
    cwd: &str,
    program: &str,
    args: &[String],
    cursor: Option<&str>,
) -> Result<SessionListPage, String> {
    let remote_cwd = crate::acpd::parse_remote_workspace_key(cwd).map(|(_, path)| path);
    let effective_cwd = remote_cwd.unwrap_or(cwd);
    if let Some(c) = client {
        match c.list_sessions(effective_cwd, cursor) {
            Ok(page) => return Ok(page),
            Err(e) if remote_cwd.is_some() => return Err(e),
            Err(e) if e.contains("not support") || e.contains("not supported") => return Err(e),
            Err(_) => {
                // Live client may be disconnected/starting; fall through to direct/probe path.
            }
        }
    }
    if remote_cwd.is_some() || crate::acpd::is_remote_workspace_key(cwd) {
        return Err("Remote agent connection unavailable for listing sessions".into());
    }
    if crate::acp::is_claude_harness(program, args) {
        return list_claude_sessions(cwd, cursor);
    }
    let mut child = crate::acp::spawn_acp_probe(cwd, program, args)?;
    let result = request_list(&mut child, cwd, cursor);
    kill_probe_group(&mut child);
    result
}

/// Convenience wrapper returning the first page of sessions without a live client.
#[cfg(test)]
pub fn list_sessions(cwd: &str, program: &str, args: &[String]) -> Result<Vec<SessionSummary>, String> {
    list_sessions_page(None, cwd, program, args, None).map(|p| p.sessions)
}

fn kill_probe_group(child: &mut Child) {
    #[cfg(unix)]
    {
        let pid = child.id() as libc::pid_t;
        if pid > 0 {
            // SAFETY: `spawn_acp_probe` spawns via `harness_command` which sets `setpgid(0, 0)`.
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn request_list(child: &mut Child, cwd: &str, cursor: Option<&str>) -> Result<SessionListPage, String> {
    let mut stdin = child.stdin.take().ok_or("harness stdin unavailable")?;
    let stdout = child.stdout.take().ok_or("harness stdout unavailable")?;
    let (tx, rx) = mpsc::channel::<Value>();
    thread::spawn(move || {
        for line in BufReader::new(stdout).lines().map_while(Result::ok) {
            if let Ok(msg) = serde_json::from_str::<Value>(&line) {
                if tx.send(msg).is_err() {
                    break;
                }
            }
        }
    });
    let deadline = Instant::now() + LIST_TIMEOUT;
    let mut request = |id: u64, method: &str, params: Value| -> Result<Value, String> {
        let line = json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params });
        writeln!(stdin, "{line}")
            .and_then(|()| stdin.flush())
            .map_err(|e| format!("{method}: {e}"))?;
        loop {
            let msg = rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
                .map_err(|e| match e {
                    mpsc::RecvTimeoutError::Timeout => format!("{method} timed out"),
                    mpsc::RecvTimeoutError::Disconnected => format!("agent exited before answering {method}"),
                })?;
            // Skip notifications and agent→client requests.
            if msg.get("method").is_some() || msg.get("id").and_then(Value::as_u64) != Some(id) {
                continue;
            }
            if let Some(err) = msg.get("error") {
                let detail = err.get("message").and_then(Value::as_str).unwrap_or("unknown error");
                return Err(format!("{method} failed: {detail}"));
            }
            return Ok(msg.get("result").cloned().unwrap_or(Value::Null));
        }
    };
    let init = request(
        1,
        "initialize",
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {},
            "clientInfo": { "name": "rivet", "title": "Rivet", "version": env!("CARGO_PKG_VERSION") },
        }),
    )?;
    if init.pointer("/agentCapabilities/sessionCapabilities/list").is_none() {
        return Err("This agent does not support listing sessions".into());
    }
    let mut params = json!({ "cwd": cwd });
    if let Some(c) = cursor.filter(|s| !s.is_empty()) {
        params["cursor"] = Value::String(c.to_owned());
    }
    let list = request(2, "session/list", params)?;
    Ok(parse_session_list_page(&list))
}

/// Parses an ACP `session/list` response object into a [`SessionListPage`] with
/// `nextCursor`, newest first, skipping empty sessions.
pub fn parse_session_list_page(result: &Value) -> SessionListPage {
    let mut sessions: Vec<SessionSummary> = result
        .get("sessions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| s.pointer("/_meta/messageCount").and_then(Value::as_u64) != Some(0))
        .filter_map(|s| {
            let session_id = s.get("sessionId")?.as_str().filter(|id| !id.is_empty())?.to_owned();
            let title = s
                .get("title")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned);
            let updated_at_ms = s.get("updatedAt").and_then(Value::as_str).and_then(crate::prs::unix_ms_of);
            let message_count = s
                .pointer("/_meta/messageCount")
                .or_else(|| s.get("messageCount"))
                .and_then(Value::as_u64);
            let last_prompt = s
                .pointer("/_meta/lastPrompt")
                .or_else(|| s.get("lastPrompt"))
                .or_else(|| s.get("preview"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|t| !t.is_empty())
                .map(str::to_owned);
            Some(SessionSummary { session_id, title, updated_at_ms, message_count, last_prompt })
        })
        .collect();
    sessions.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
    let next_cursor = result
        .get("nextCursor")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    SessionListPage { sessions, next_cursor }
}

/// Lists Claude Code sessions saved in `~/.claude/projects/<dashed-cwd>/*.jsonl`
/// without spawning any subprocess.
pub fn list_claude_sessions(cwd: &str, cursor: Option<&str>) -> Result<SessionListPage, String> {
    let dir = claude_projects_dir(cwd);
    list_claude_sessions_in_dir(&dir, cursor)
}

fn claude_projects_dir(cwd: &str) -> PathBuf {
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let dashed: String = cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    home.join(".claude").join("projects").join(dashed)
}

fn list_claude_sessions_in_dir(dir: &Path, cursor: Option<&str>) -> Result<SessionListPage, String> {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return Ok(SessionListPage::default());
    };
    let mut files: Vec<(u64, String, PathBuf)> = Vec::new();
    for entry in rd.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).filter(|s| !s.is_empty()) else {
            continue;
        };
        if stem.starts_with("agent-") {
            continue;
        }
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_file() || meta.len() == 0 {
            continue;
        }
        let mtime_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        files.push((mtime_ms, stem.to_owned(), path));
    }
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));

    let offset: usize = cursor.and_then(|c| c.parse().ok()).unwrap_or(0);
    let mut sessions = Vec::new();
    let mut consumed = offset;
    for (mtime_ms, session_id, path) in files.iter().skip(offset) {
        consumed += 1;
        if let Some((title, last_prompt, msg_count)) = summarize_claude_jsonl(path) {
            if msg_count == 0 {
                continue;
            }
            sessions.push(SessionSummary {
                session_id: session_id.clone(),
                title: title.or_else(|| last_prompt.clone()),
                updated_at_ms: (*mtime_ms > 0).then_some(*mtime_ms),
                message_count: Some(msg_count),
                last_prompt,
            });
            if sessions.len() >= CLAUDE_PAGE_SIZE {
                break;
            }
        }
    }
    let next_cursor = (consumed < files.len()).then(|| consumed.to_string());
    Ok(SessionListPage { sessions, next_cursor })
}

fn summarize_claude_jsonl(path: &Path) -> Option<(Option<String>, Option<String>, u64)> {
    let text = std::fs::read_to_string(path).ok()?;
    let mut title: Option<String> = None;
    let mut last_prompt: Option<String> = None;
    let mut msg_count: u64 = 0;

    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_title = trimmed.contains("\"ai-title\"");
        let is_user = trimmed.contains("\"user\"");
        let is_assistant = trimmed.contains("\"assistant\"");
        if !is_title && !is_user && !is_assistant {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(trimmed) else { continue };
        let rec_type = rec.get("type").and_then(Value::as_str).unwrap_or("");
        if rec_type == "ai-title" {
            if let Some(t) = rec.get("aiTitle").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                title = Some(t.to_owned());
            }
        } else if rec_type == "assistant" {
            msg_count += 1;
        } else if rec_type == "user" {
            if let Some(p) = claude_user_prompt(&rec) {
                msg_count += 1;
                last_prompt = Some(p);
            }
        }
    }
    Some((title, last_prompt, msg_count))
}

fn claude_user_prompt(rec: &Value) -> Option<String> {
    if rec.get("isMeta").and_then(Value::as_bool).unwrap_or(false) {
        return None;
    }
    let msg = rec.get("message")?;
    if msg.get("role").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let text = match msg.get("content")? {
        Value::String(s) => s.as_str(),
        Value::Array(blocks) => {
            if blocks.iter().any(|b| b.get("type").and_then(Value::as_str) == Some("tool_result")) {
                return None;
            }
            blocks
                .iter()
                .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
                .and_then(|b| b.get("text"))
                .and_then(Value::as_str)?
        }
        _ => return None,
    };
    let t = text.trim();
    if t.is_empty() || t.starts_with('<') || t.starts_with("Caveat:") {
        return None;
    }
    Some(t.lines().next().unwrap_or(t).trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_newest_first_skips_empty_and_preserves_next_cursor() {
        let result = json!({
            "sessions": [
                { "sessionId": "old", "updatedAt": "2026-12-01T10:00:00.000Z", "_meta": { "messageCount": 4, "lastPrompt": "Check logs" } },
                { "sessionId": "empty", "updatedAt": "2026-12-03T10:00:00.000Z", "_meta": { "messageCount": 0 } },
                { "sessionId": "new", "title": "  Fix login  ", "updatedAt": "2026-12-02T10:00:00.000Z", "_meta": { "messageCount": 9 } },
                { "title": "no id" },
            ],
            "nextCursor": "50",
        });
        let page = parse_session_list_page(&result);
        assert_eq!(page.next_cursor.as_deref(), Some("50"));
        assert_eq!(page.sessions.iter().map(|s| s.session_id.as_str()).collect::<Vec<_>>(), ["new", "old"]);
        assert_eq!(page.sessions[0].title.as_deref(), Some("Fix login"));
        assert_eq!(page.sessions[0].message_count, Some(9));
        assert_eq!(page.sessions[1].title, None);
        assert_eq!(page.sessions[1].last_prompt.as_deref(), Some("Check logs"));
    }

    #[test]
    fn lists_sessions_from_a_mock_acp_agent() {
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"noise","params":{}}'
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"sessionCapabilities":{"list":{}}}}}' ;;
    *'"method":"session/list"'*'"cwd":"/tmp"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessions":[{"sessionId":"s1","title":"First","updatedAt":"2026-12-03T17:29:36.462Z"}],"nextCursor":"p2"}}' ;;
  esac
done
"#;
        let page = list_sessions_page(None, "/tmp", "/bin/sh", &["-c".into(), script.into()], None).unwrap();
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].session_id, "s1");
        assert_eq!(page.sessions[0].title.as_deref(), Some("First"));
        assert_eq!(page.next_cursor.as_deref(), Some("p2"));

        let no_list = r#"read -r line; printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}'; sleep 5"#;
        let err = list_sessions("/tmp", "/bin/sh", &["-c".into(), no_list.into()]).unwrap_err();
        assert!(err.contains("does not support listing"), "got: {err}");
    }

    #[test]
    fn lists_claude_sessions_from_jsonl_without_subprocess() {
        let dir = std::env::temp_dir().join(format!("rivet-claude-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("sess-abc.jsonl"),
            concat!(
                "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"Fix permissions\"}}\n",
                "{\"type\":\"assistant\",\"message\":{\"role\":\"assistant\",\"content\":[]}}\n",
                "{\"type\":\"ai-title\",\"aiTitle\":\"Permission Bar Redesign\"}\n",
            ),
        )
        .unwrap();
        std::fs::write(dir.join("agent-sub.jsonl"), "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"skip\"}}\n").unwrap();

        let page = list_claude_sessions_in_dir(&dir, None).unwrap();
        assert_eq!(page.sessions.len(), 1);
        assert_eq!(page.sessions[0].session_id, "sess-abc");
        assert_eq!(page.sessions[0].title.as_deref(), Some("Permission Bar Redesign"));
        assert_eq!(page.sessions[0].last_prompt.as_deref(), Some("Fix permissions"));
        assert_eq!(page.sessions[0].message_count, Some(2));
        assert_eq!(page.next_cursor, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn remote_workspace_key_never_spawns_local_probe() {
        let err = list_sessions_page(
            None,
            "remote://user@box.ts.net/home/user/repo",
            "",
            &[],
            None,
        )
        .unwrap_err();
        assert!(err.contains("Remote agent connection unavailable"), "got: {err}");
    }
}
