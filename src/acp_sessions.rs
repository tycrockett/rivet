//! Saved-session listing for ACP harnesses (`session/list`), behind
//! `@rivet/resume` and `@rivet/continue` in native agent tabs.
//!
//! Runs against a separate, session-less instance of the tab's harness: the
//! tab's own process may live inside `acpd`, and listing needs no session.

use std::{
    io::{BufRead, BufReader, Write},
    process::Child,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use serde_json::{Value, json};

/// How long the harness gets to start up and answer both requests.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);

/// One saved session reported by the harness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionSummary {
    pub session_id: String,
    pub title: Option<String>,
    /// Last activity, Unix ms.
    pub updated_at_ms: Option<u64>,
}

/// The harness's saved sessions for `cwd` (first `session/list` page), newest
/// first, skipping sessions with no messages. Blocks; call off the UI thread.
pub fn list_sessions(cwd: &str, program: &str, args: &[String]) -> Result<Vec<SessionSummary>, String> {
    let mut child = crate::acp::spawn_acp_probe(cwd, program, args)?;
    let result = request_list(&mut child, cwd);
    let _ = child.kill();
    let _ = child.wait();
    result
}

fn request_list(child: &mut Child, cwd: &str) -> Result<Vec<SessionSummary>, String> {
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
    let list = request(2, "session/list", json!({ "cwd": cwd }))?;
    Ok(parse_session_list(&list))
}

fn parse_session_list(result: &Value) -> Vec<SessionSummary> {
    let mut out: Vec<SessionSummary> = result
        .get("sessions")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|s| s.pointer("/_meta/messageCount").and_then(Value::as_u64) != Some(0))
        .filter_map(|s| {
            Some(SessionSummary {
                session_id: s.get("sessionId")?.as_str().filter(|id| !id.is_empty())?.to_owned(),
                title: s
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .map(str::to_owned),
                updated_at_ms: s.get("updatedAt").and_then(Value::as_str).and_then(crate::prs::unix_ms_of),
            })
        })
        .collect();
    out.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_newest_first_and_skips_empty_sessions() {
        let result = json!({
            "sessions": [
                { "sessionId": "old", "updatedAt": "2026-12-01T10:00:00.000Z", "_meta": { "messageCount": 4 } },
                { "sessionId": "empty", "updatedAt": "2026-12-03T10:00:00.000Z", "_meta": { "messageCount": 0 } },
                { "sessionId": "new", "title": "  Fix login  ", "updatedAt": "2026-12-02T10:00:00.000Z" },
                { "title": "no id" },
            ],
            "nextCursor": "50",
        });
        let sessions = parse_session_list(&result);
        assert_eq!(sessions.iter().map(|s| s.session_id.as_str()).collect::<Vec<_>>(), ["new", "old"]);
        assert_eq!(sessions[0].title.as_deref(), Some("Fix login"));
        assert_eq!(sessions[1].title, None);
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
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessions":[{"sessionId":"s1","title":"First","updatedAt":"2026-12-03T17:29:36.462Z"}]}}' ;;
  esac
done
"#;
        let sessions = list_sessions("/tmp", "/bin/sh", &["-c".into(), script.into()]).unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].session_id, "s1");
        assert_eq!(sessions[0].title.as_deref(), Some("First"));
        assert!(sessions[0].updated_at_ms.is_some());

        let no_list = r#"read -r line; printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}'; sleep 5"#;
        let err = list_sessions("/tmp", "/bin/sh", &["-c".into(), no_list.into()]).unwrap_err();
        assert!(err.contains("does not support listing"), "got: {err}");
    }
}
