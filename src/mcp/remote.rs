//! MCP tools for setting up and managing plain OpenSSH remote machines from an
//! ACP agent tab:
//! - `listRemotes`
//! - `configureSshHost` (supports blind `identitySecret` from Rivet's `>secret` vault)
//! - `addRemoteMachine`
//! - `removeRemoteMachine`
//! - `testRemoteMachine`

use std::path::PathBuf;

use serde_json::{Value, json};

use crate::{
    git,
    mcp::ToolResult,
    remote::{self, MachineStatus, SshHostEntry},
    secrets,
    settings::RemoteMachine,
    state::Shell,
};

pub async fn call(shell: Shell, name: &str, args: &Value) -> Option<ToolResult> {
    match name {
        "listRemotes" => Some(list_remotes(shell).await),
        "configureSshHost" => Some(configure_ssh_host(args)),
        "addRemoteMachine" => Some(add_remote_machine(shell, args).await),
        "removeRemoteMachine" => Some(remove_remote_machine(shell, args)),
        "testRemoteMachine" => Some(test_remote_machine(shell, args).await),
        _ => None,
    }
}

async fn list_remotes(shell: Shell) -> ToolResult {
    let remotes = shell.settings.with_untracked(|s| s.remotes());
    let ssh_hosts = git::off_thread(remote::ssh_config_hosts).await;
    let payload = json!({
        "remotes": remotes,
        "discoveredSshConfigHosts": ssh_hosts,
    });
    serde_json::to_string_pretty(&payload).map_err(|e| e.to_string())
}

fn sanitize_alias_for_keyfile(alias: &str) -> String {
    let cleaned: String = alias
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') { c } else { '_' })
        .collect();
    if cleaned.is_empty() { "remote".to_owned() } else { cleaned }
}

fn configure_ssh_host(args: &Value) -> ToolResult {
    let alias = args
        .get("alias")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required string parameter `alias`".to_owned())?;
    let hostname = args
        .get("hostname")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required string parameter `hostname`".to_owned())?;
    let user = args
        .get("user")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let port = match args.get("port") {
        Some(v) if !v.is_null() => {
            let p = v
                .as_u64()
                .and_then(|n| u16::try_from(n).ok())
                .filter(|&p| p > 0)
                .ok_or_else(|| "Invalid `port`: expected an integer between 1 and 65535".to_owned())?;
            Some(p)
        }
        _ => None,
    };
    let proxy_jump = args
        .get("proxyJump")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut identity_file = args
        .get("identityFile")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let mut notes: Vec<String> = Vec::new();
    if let Some(secret_ref) = args
        .get("identitySecret")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let stored = secrets::get_by_id_or_name(secret_ref)
            .ok_or_else(|| format!("No stored secret matching `{secret_ref}`"))?;
        let dest: PathBuf = if let Some(ref custom) = identity_file {
            crate::semantic_blocks::expand_tilde(custom)
        } else {
            let home = dirs::home_dir().ok_or_else(|| "Home directory unavailable".to_owned())?;
            home.join(".ssh")
                .join(format!("id_rivet_{}", sanitize_alias_for_keyfile(alias)))
        };
        let install_msg = secrets::install_ssh_key(&stored, Some(&dest))?;
        notes.push(install_msg);
        identity_file = Some(crate::paths::tilde(&dest.to_string_lossy()));
        if args.get("addToAgent").and_then(Value::as_bool).unwrap_or(false) {
            notes.push(secrets::load_into_ssh_agent(&stored)?);
        }
    }

    let identities_only = args
        .get("identitiesOnly")
        .and_then(Value::as_bool)
        .unwrap_or(identity_file.is_some());

    let entry = SshHostEntry {
        alias: alias.to_owned(),
        hostname: hostname.to_owned(),
        user,
        port,
        identity_file: identity_file.clone(),
        identities_only,
        proxy_jump,
    };
    let (config_path, updated) = remote::upsert_ssh_config_host(&entry)?;
    if let Some(rs) = remote::try_remote_state() {
        rs.discover_suggestions();
    }

    let result = json!({
        "ok": true,
        "action": if updated { "updated" } else { "added" },
        "alias": entry.alias,
        "configPath": crate::paths::tilde(&config_path.to_string_lossy()),
        "identityFile": identity_file,
        "notes": notes,
    });
    serde_json::to_string_pretty(&result).map_err(|e| e.to_string())
}

async fn add_remote_machine(shell: Shell, args: &Value) -> ToolResult {
    let raw_host = args
        .get("host")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required string parameter `host` (SSH alias or user@host)".to_owned())?;
    let host = remote::validate_ssh_host(raw_host)?.to_owned();
    let label = args
        .get("label")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let agent_command = args
        .get("agentCommand")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let paths: Option<Vec<String>> = args.get("paths").and_then(Value::as_array).map(|arr| {
        arr.iter()
            .filter_map(Value::as_str)
            .map(crate::settings::normalize_tab_path)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    });
    let test_connection = args.get("testConnection").and_then(Value::as_bool).unwrap_or(true);

    let mut saved_machine = None;
    shell.update_settings(|s| {
        let mut remotes = s.remotes();
        if let Some(existing) = remotes.iter_mut().find(|m| m.host == host) {
            if label.is_some() {
                existing.label = label.clone();
            }
            if agent_command.is_some() {
                existing.agent_command = agent_command.clone();
            }
            if let Some(new_paths) = paths.clone() {
                existing.paths = new_paths;
            }
            saved_machine = Some(existing.clone());
        } else {
            let machine = RemoteMachine {
                host: host.clone(),
                label: label.clone(),
                tabs: Vec::new(),
                paths: paths.clone().unwrap_or_default(),
                bookmarks: std::collections::BTreeMap::new(),
                agent_command: agent_command.clone(),
                remote_bin: None,
            };
            saved_machine = Some(machine.clone());
            remotes.push(machine);
        }
        s.set_remotes(remotes);
    });

    if !test_connection {
        if let (Some(rs), Some(machine)) = (remote::try_remote_state(), saved_machine) {
            rs.refresh_machine(machine);
        }
        return serde_json::to_string_pretty(&json!({
            "ok": true,
            "host": host,
            "label": label,
            "tested": false,
        }))
        .map_err(|e| e.to_string());
    }

    let probe_host = host.clone();
    let probe = git::off_thread(move || remote::probe_ssh_host(&probe_host)).await;
    match probe {
        Ok(info) => {
            if let Some(rs) = remote::try_remote_state() {
                rs.statuses.update(|m| {
                    m.insert(host.clone(), MachineStatus::Online(info.clone()));
                });
            }
            serde_json::to_string_pretty(&json!({
                "ok": true,
                "host": host,
                "reachable": true,
                "hostname": info.hostname,
                "home": info.home,
                "os": info.os,
                "detectedAgents": info.agents,
                "homeDirs": info.home_dirs,
            }))
            .map_err(|e| e.to_string())
        }
        Err(err_str) => {
            if let Some(rs) = remote::try_remote_state() {
                rs.statuses.update(|m| {
                    m.insert(host.clone(), MachineStatus::Error(err_str.clone()));
                });
            }
            serde_json::to_string_pretty(&json!({
                "ok": true,
                "host": host,
                "reachable": false,
                "error": err_str,
            }))
            .map_err(|e| e.to_string())
        }
    }
}

fn remove_remote_machine(shell: Shell, args: &Value) -> ToolResult {
    let host = args
        .get("host")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required string parameter `host`".to_owned())?;
    let existed = shell.settings.with_untracked(|s| s.remotes().iter().any(|m| m.host == host));
    if !existed {
        return Err(format!("No configured remote machine `{host}`"));
    }
    if let Some(rs) = remote::try_remote_state() {
        rs.remove_machine(shell, host);
    } else {
        shell.update_settings(|s| {
            let mut remotes = s.remotes();
            remotes.retain(|m| m.host != host);
            s.set_remotes(remotes);
        });
    }
    Ok(format!("Removed remote machine `{host}`"))
}

async fn test_remote_machine(shell: Shell, args: &Value) -> ToolResult {
    let raw_host = args
        .get("host")
        .and_then(Value::as_str)
        .ok_or_else(|| "Missing required string parameter `host`".to_owned())?;
    let host = remote::validate_ssh_host(raw_host)?.to_owned();
    let probe_host = host.clone();
    let probe = git::off_thread(move || remote::probe_ssh_host(&probe_host)).await;
    match probe {
        Ok(info) => {
            if let Some(rs) = remote::try_remote_state() {
                if remote::RemoteState::find_machine(shell, &host).is_some() {
                    rs.statuses.update(|m| {
                        m.insert(host.clone(), MachineStatus::Online(info.clone()));
                    });
                }
            }
            serde_json::to_string_pretty(&json!({
                "host": host,
                "reachable": true,
                "hostname": info.hostname,
                "home": info.home,
                "os": info.os,
                "detectedAgents": info.agents,
                "homeDirs": info.home_dirs,
            }))
            .map_err(|e| e.to_string())
        }
        Err(err_str) => {
            if let Some(rs) = remote::try_remote_state() {
                if remote::RemoteState::find_machine(shell, &host).is_some() {
                    rs.statuses.update(|m| {
                        m.insert(host.clone(), MachineStatus::Error(err_str.clone()));
                    });
                }
            }
            serde_json::to_string_pretty(&json!({
                "host": host,
                "reachable": false,
                "error": err_str,
            }))
            .map_err(|e| e.to_string())
        }
    }
}
