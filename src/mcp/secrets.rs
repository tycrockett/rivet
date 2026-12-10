//! Blind secret MCP tools (`listSecrets`, `useSecret`): allow agents to apply
//! secrets stored via Rivet's `>secret` semantic block (e.g. writing into `.env`,
//! installing SSH keys with mode `0600`, loading into `ssh-agent`, or pasting
//! into a terminal) without ever exposing secret values to the AI.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::{
    mcp::{Caller, ToolResult},
    secrets,
    semantic_blocks::expand_tilde,
    state::{self, Shell},
};

pub async fn call(shell: Shell, caller: Caller, name: &str, args: &Value) -> Option<ToolResult> {
    match name {
        "listSecrets" => Some(list_secrets()),
        "useSecret" => Some(use_secret(shell, caller, args)),
        _ => None,
    }
}

fn list_secrets() -> ToolResult {
    let items = secrets::list_metadata();
    serde_json::to_string_pretty(&json!({ "secrets": items })).map_err(|e| e.to_string())
}

fn caller_cwd(shell: Shell, caller: &Caller) -> String {
    shell
        .agent_for_caller(caller)
        .map(|a| a.cwd)
        .filter(|c| !crate::acpd::is_remote_workspace_key(c))
        .unwrap_or_else(|| shell.directory_untracked())
}

fn resolve_target_path(cwd: &str, raw_path: &str) -> PathBuf {
    let trimmed = raw_path.trim();
    if trimmed.starts_with("~/") || trimmed == "~" {
        return expand_tilde(trimmed);
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        Path::new(cwd).join(p)
    }
}

fn use_secret(shell: Shell, caller: Caller, args: &Value) -> ToolResult {
    let secret_ref = args
        .get("secret")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required string parameter `secret` (name or id)".to_owned())?;
    let action = args
        .get("action")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            "Missing required string parameter `action` (env_file | ssh_file | ssh_add | write_file | paste_terminal)"
                .to_owned()
        })?;

    let stored = secrets::get_by_id_or_name(secret_ref)
        .ok_or_else(|| format!("No stored secret matching `{secret_ref}`"))?;
    let cwd = caller_cwd(shell, &caller);

    match action {
        "env_file" => {
            let raw_path = args.get("path").and_then(Value::as_str).unwrap_or(".env");
            let dest = resolve_target_path(&cwd, raw_path);
            let env_key = args.get("envKey").and_then(Value::as_str);
            let msg = secrets::write_to_env_file(&stored, &dest, env_key)?;
            shell.notify_file_modified(&cwd, &dest.to_string_lossy());
            Ok(msg)
        }
        "ssh_file" => {
            let dest = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|p| resolve_target_path(&cwd, p));
            secrets::install_ssh_key(&stored, dest.as_deref())
        }
        "ssh_add" => secrets::load_into_ssh_agent(&stored),
        "write_file" => {
            let raw_path = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| "`write_file` requires a `path` parameter".to_owned())?;
            let dest = resolve_target_path(&cwd, raw_path);
            let msg = secrets::write_raw_file(&stored, &dest, true)?;
            shell.notify_file_modified(&cwd, &dest.to_string_lossy());
            Ok(msg)
        }
        "paste_terminal" => {
            let req_sid = args
                .get("terminal")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let target = shell.terms.with_untracked(|ts| {
                if let Some(sid) = req_sid {
                    ts.iter().find(|t| t.session_id == sid).map(|t| (t.id, t.session_id.clone()))
                } else {
                    shell
                        .key_terminal
                        .get_untracked()
                        .and_then(|id| ts.iter().find(|t| t.id == id))
                        .or_else(|| ts.iter().find(|t| t.cwd == cwd))
                        .map(|t| (t.id, t.session_id.clone()))
                }
            });
            let Some((tid, sid)) = target else {
                return Err("No matching open terminal found".into());
            };
            let append_nl = args.get("appendNewline").and_then(Value::as_bool).unwrap_or(false);
            let mut payload = stored.value.clone();
            if append_nl && !payload.ends_with('\n') {
                payload.push('\n');
            }
            state::pty_write(tid, &payload);
            Ok(format!("Pasted secret `{}` into terminal `{sid}` (value hidden)", stored.name))
        }
        other => Err(format!(
            "Unknown useSecret action `{other}`. Expected one of: env_file, ssh_file, ssh_add, write_file, paste_terminal"
        )),
    }
}
