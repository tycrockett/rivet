//! SSH bridge transport, machine discovery (`~/.ssh/config` + optional Tailscale),
//! and reactive remote-host state for Rivet's Remote workspace tab.

use std::{
    collections::{HashMap, HashSet},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use nsh_core::prelude::*;
use serde::Serialize;

use crate::{
    acpd::{self, HostTarget, RemoteHostSnapshot},
    git,
    settings::RemoteMachine,
    state::Shell,
};

/// Live stdio transport to a remote `rivet --acpd-bridge` process over `ssh -T`.
pub struct SshBridge {
    pub reader: Box<dyn Read + Send>,
    pub writer: Box<dyn Write + Send>,
    pub cleanup: Box<dyn FnOnce() + Send>,
    pub stderr: Arc<Mutex<String>>,
}

pub fn read_stderr_tail(stderr: &Arc<Mutex<String>>) -> String {
    stderr.lock().map(|s| s.trim().to_owned()).unwrap_or_default()
}

/// Validates an SSH host target to prevent option injection or blank entries.
pub fn validate_ssh_host(host: &str) -> Result<&str, String> {
    let trimmed = host.trim();
    if trimmed.is_empty() {
        return Err("SSH host cannot be empty".into());
    }
    if trimmed.starts_with('-') {
        return Err("SSH host cannot start with `-`".into());
    }
    if trimmed.chars().any(char::is_whitespace) || trimmed.contains('/') {
        return Err("SSH host cannot contain whitespace or `/`".into());
    }
    Ok(trimmed)
}

fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Builds the remote shell command that launches `rivet --acpd-bridge`.
/// Prefers the already-compiled `rvt-acpd` binary hardlink in Rivet's data dir
/// (0ms startup, zero `cargo` output) before falling back to `rivet` on `PATH`.
pub fn remote_bridge_command(remote_bin: Option<&str>) -> String {
    if let Some(bin) = remote_bin.map(str::trim).filter(|s| !s.is_empty()) {
        return format!("exec {} --acpd-bridge", shell_single_quote(bin));
    }
    // Single-line POSIX sh command safe for both macOS and Linux login/non-login shells.
    concat!(
        "if [ -x \"$HOME/Library/Application Support/Rivet/rvt-acpd\" ]; then ",
        "exec \"$HOME/Library/Application Support/Rivet/rvt-acpd\" --acpd-bridge; ",
        "elif [ -x \"${XDG_DATA_HOME:-$HOME/.local/share}/Rivet/rvt-acpd\" ]; then ",
        "exec \"${XDG_DATA_HOME:-$HOME/.local/share}/Rivet/rvt-acpd\" --acpd-bridge; ",
        "elif command -v rivet >/dev/null 2>&1; then ",
        "exec rivet --acpd-bridge; ",
        "elif [ -x \"$HOME/.local/bin/rivet\" ]; then ",
        "exec \"$HOME/.local/bin/rivet\" --acpd-bridge; ",
        "else echo \"rivet binary not found on remote host\" >&2; exit 127; fi"
    )
    .to_owned()
}

/// Opens a hardened `ssh -T` bridge to `host` running `rivet --acpd-bridge`.
pub fn open_ssh_bridge(host: &str, remote_bin: Option<&str>) -> io::Result<SshBridge> {
    let host = validate_ssh_host(host).map_err(io::Error::other)?;
    let remote_cmd = remote_bridge_command(remote_bin);

    let mut cmd = Command::new("ssh");
    cmd.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "ForwardAgent=no",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "ConnectTimeout=8",
        "--",
        host,
        &remote_cmd,
    ])
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| io::Error::other(format!("Failed to launch ssh for `{host}`: {e}")))?;
    let stdin = child.stdin.take().ok_or_else(|| io::Error::other("ssh stdin unavailable"))?;
    let stdout = child.stdout.take().ok_or_else(|| io::Error::other("ssh stdout unavailable"))?;
    let stderr_pipe = child.stderr.take();

    let stderr_buf = Arc::new(Mutex::new(String::new()));
    if let Some(err_stream) = stderr_pipe {
        let sink = stderr_buf.clone();
        let _ = thread::Builder::new().name("ssh-stderr".into()).spawn(move || {
            let reader = BufReader::new(err_stream);
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if let Ok(mut buf) = sink.lock() {
                    if !buf.is_empty() {
                        buf.push_str(" | ");
                    }
                    buf.push_str(trimmed);
                    if buf.len() > 600 {
                        let keep_from = buf.len() - 600;
                        let start = buf.ceil_char_boundary(keep_from);
                        buf.drain(..start);
                    }
                }
            }
        });
    }

    let child = Arc::new(Mutex::new(Some(child)));
    let cleanup_child = child.clone();
    let cleanup: Box<dyn FnOnce() + Send> = Box::new(move || {
        if let Ok(mut guard) = cleanup_child.lock() {
            if let Some(mut c) = guard.take() {
                let _ = c.kill();
                let _ = c.wait();
            }
        }
    });

    Ok(SshBridge {
        reader: Box::new(stdout),
        writer: Box::new(stdin),
        cleanup,
        stderr: stderr_buf,
    })
}

/// Parses concrete `Host` aliases from `~/.ssh/config` content, skipping wildcards
/// (`*`, `?`) and negations (`!`).
pub fn parse_ssh_config_hosts(contents: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for raw_line in contents.lines() {
        let line = raw_line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let mut parts = line.split_whitespace();
        let Some(key) = parts.next() else { continue };
        if !key.eq_ignore_ascii_case("host") {
            continue;
        }
        for token in parts {
            let token = token.trim();
            if token.is_empty()
                || token.contains('*')
                || token.contains('?')
                || token.starts_with('!')
                || token.starts_with('-')
            {
                continue;
            }
            if seen.insert(token.to_owned()) {
                out.push(token.to_owned());
            }
        }
    }
    out
}

/// Reads concrete SSH host aliases from `~/.ssh/config`.
pub fn ssh_config_hosts() -> Vec<String> {
    let Some(path) = ssh_config_path() else {
        return Vec::new();
    };
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_ssh_config_hosts(&contents)
}

pub fn ssh_config_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".ssh").join("config"))
}

/// Structured SSH host block written safely into `~/.ssh/config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshHostEntry {
    pub alias: String,
    pub hostname: String,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub identity_file: Option<String>,
    pub identities_only: bool,
    pub proxy_jump: Option<String>,
}

fn validate_ssh_token(field: &str, raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err(format!("`{field}` cannot be empty"));
    }
    if t.starts_with('-')
        || t.chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '*' | '?' | '!' | '#'))
    {
        return Err(format!("Invalid characters in `{field}`: `{t}`"));
    }
    Ok(t.to_owned())
}

fn validate_ssh_path_value(field: &str, raw: &str) -> Result<String, String> {
    let t = raw.trim();
    if t.is_empty() {
        return Err(format!("`{field}` cannot be empty"));
    }
    if t.chars().any(|c| c == '\n' || c == '\r' || c.is_control() || c == '"') {
        return Err(format!("Invalid characters in `{field}`"));
    }
    Ok(if t.chars().any(char::is_whitespace) { format!("\"{t}\"") } else { t.to_owned() })
}

fn format_ssh_host_block(entry: &SshHostEntry) -> Result<String, String> {
    let alias = validate_ssh_token("alias", &entry.alias)?;
    let hostname = validate_ssh_token("hostname", &entry.hostname)?;
    let mut lines = vec![format!("Host {alias}"), format!("    HostName {hostname}")];
    if let Some(user) = entry.user.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!("    User {}", validate_ssh_token("user", user)?));
    }
    if let Some(port) = entry.port.filter(|&p| p > 0) {
        lines.push(format!("    Port {port}"));
    }
    if let Some(id_file) = entry.identity_file.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!("    IdentityFile {}", validate_ssh_path_value("identityFile", id_file)?));
        if entry.identities_only {
            lines.push("    IdentitiesOnly yes".to_owned());
        }
    }
    if let Some(jump) = entry.proxy_jump.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        lines.push(format!("    ProxyJump {}", validate_ssh_token("proxyJump", jump)?));
    }
    Ok(lines.join("\n"))
}

/// Inserts or updates a single `Host <alias>` block in `config_path`, preserving
/// all other hosts and comments, and enforcing `0700`/`0600` permissions.
/// Returns `Ok(true)` if an existing block was updated, `Ok(false)` if appended.
pub fn upsert_ssh_config_host_at(config_path: &Path, entry: &SshHostEntry) -> Result<bool, String> {
    let alias = validate_ssh_token("alias", &entry.alias)?;
    let block = format_ssh_host_block(entry)?;
    let existing = std::fs::read_to_string(config_path).unwrap_or_default();

    let mut out_lines: Vec<String> = Vec::new();
    let mut replaced = false;
    let mut skipping = false;

    for line in existing.lines() {
        let code = line.split('#').next().unwrap_or("").trim();
        let mut parts = code.split_whitespace();
        let first = parts.next().unwrap_or("");
        if first.eq_ignore_ascii_case("host") || first.eq_ignore_ascii_case("match") {
            let tokens: Vec<&str> = parts.collect();
            if first.eq_ignore_ascii_case("host") && tokens.len() == 1 && tokens[0] == alias {
                if !replaced {
                    out_lines.push(block.clone());
                    replaced = true;
                }
                skipping = true;
                continue;
            }
            skipping = false;
        }
        if !skipping {
            out_lines.push(line.to_owned());
        }
    }

    if !replaced {
        while out_lines.last().is_some_and(|l| l.trim().is_empty()) {
            out_lines.pop();
        }
        if !out_lines.is_empty() {
            out_lines.push(String::new());
        }
        out_lines.push(block);
    }

    let mut rendered = out_lines.join("\n");
    rendered.push('\n');

    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
        #[cfg(unix)]
        if parent.file_name().and_then(|n| n.to_str()) == Some(".ssh") {
            let _ = std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700));
        }
    }
    let tmp = config_path.with_extension(format!("rivet.{}.tmp", std::process::id()));
    std::fs::write(&tmp, rendered).map_err(|e| format!("Could not write {}: {e}", config_path.display()))?;
    #[cfg(unix)]
    let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    std::fs::rename(&tmp, config_path).map_err(|e| format!("Could not update {}: {e}", config_path.display()))?;
    #[cfg(unix)]
    let _ = std::fs::set_permissions(config_path, std::fs::Permissions::from_mode(0o600));

    Ok(replaced)
}

pub fn upsert_ssh_config_host(entry: &SshHostEntry) -> Result<(PathBuf, bool), String> {
    let path = ssh_config_path().ok_or_else(|| "Home directory unavailable".to_owned())?;
    let updated = upsert_ssh_config_host_at(&path, entry)?;
    Ok((path, updated))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TailscalePeer {
    pub host: String,
    pub label: String,
    pub os: String,
    pub online: bool,
}

/// Best-effort discovery of Tailscale peers via `tailscale status --json`.
/// Returns an empty list silently when Tailscale is not installed or offline.
pub fn tailscale_peers() -> Vec<TailscalePeer> {
    let output = Command::new("tailscale")
        .args(["status", "--json"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output();
    let Ok(output) = output else {
        return Vec::new();
    };
    if !output.status.success() {
        return Vec::new();
    }
    let Ok(val) = serde_json::from_slice::<serde_json::Value>(&output.stdout) else {
        return Vec::new();
    };
    let Some(peers) = val.get("Peer").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for peer in peers.values() {
        let dns = peer
            .get("DNSName")
            .and_then(|v| v.as_str())
            .map(|s| s.trim_end_matches('.'))
            .unwrap_or("");
        let hostname = peer.get("HostName").and_then(|v| v.as_str()).unwrap_or("").trim();
        let host = if !dns.is_empty() { dns } else { hostname };
        if host.is_empty() {
            continue;
        }
        let label = if !hostname.is_empty() { hostname.to_owned() } else { host.to_owned() };
        let os = peer.get("OS").and_then(|v| v.as_str()).unwrap_or("").to_owned();
        let online = peer.get("Online").and_then(|v| v.as_bool()).unwrap_or(false);
        out.push(TailscalePeer { host: host.to_owned(), label, os, online });
    }
    out.sort_by(|a, b| b.online.cmp(&a.online).then_with(|| a.label.cmp(&b.label)));
    out
}

/// Connection/sync state for one configured remote machine.
#[derive(Debug, Clone, PartialEq)]
pub enum MachineStatus {
    Idle,
    Loading,
    Online(RemoteHostSnapshot),
    Error(String),
}

/// Reactive store of remote machine snapshots and discovered SSH/Tailscale hosts.
#[derive(Clone, Copy)]
pub struct RemoteState {
    pub statuses: Signal<HashMap<String, MachineStatus>>,
    pub ssh_suggestions: Signal<Vec<String>>,
    pub tailscale_suggestions: Signal<Vec<TailscalePeer>>,
    /// Synthetic workspace key (`remote://<host>/<path>`) when a remote tab is active,
    /// or `None` when viewing a local workspace. Never persisted into `settings.json`.
    pub active_remote: Signal<Option<String>>,
}

pub fn provide() -> RemoteState {
    let state = RemoteState {
        statuses: signal(HashMap::new()),
        ssh_suggestions: signal(Vec::new()),
        tailscale_suggestions: signal(Vec::new()),
        active_remote: signal(None),
    };
    provide_context(state);
    state
}

pub fn try_remote_state() -> Option<RemoteState> {
    use_context::<RemoteState>()
}

pub fn remote_state() -> RemoteState {
    try_remote_state().expect("remote::provide must run before remote_state()")
}

impl RemoteState {
    pub fn status_of(self, host: &str) -> MachineStatus {
        self.statuses
            .with(|m| m.get(host).cloned().unwrap_or(MachineStatus::Idle))
    }

    pub fn discover_suggestions(self) {
        spawn(async move {
            let (ssh, ts) = git::off_thread(|| (ssh_config_hosts(), tailscale_peers())).await;
            self.ssh_suggestions.set(ssh);
            self.tailscale_suggestions.set(ts);
        });
    }

    pub fn refresh_machine(self, machine: RemoteMachine) {
        let host = machine.host.clone();
        self.statuses.update(|m| {
            // Keep stale Online data visible? Marking Loading is clearest for explicit refresh.
            m.insert(host.clone(), MachineStatus::Loading);
        });
        let target = HostTarget::ssh(machine.host.clone(), machine.remote_bin.clone());
        spawn(async move {
            let res = git::off_thread(move || acpd::list_remote_tabs(&target)).await;
            self.statuses.update(|m| {
                match res {
                    Ok(snapshot) => {
                        m.insert(host.clone(), MachineStatus::Online(snapshot));
                    }
                    Err(e) => {
                        m.insert(host.clone(), MachineStatus::Error(e.to_string()));
                    }
                }
            });
        });
    }

    pub fn refresh_all(self, shell: Shell) {
        let machines = shell.settings.with_untracked(|s| s.remotes());
        for machine in machines {
            self.refresh_machine(machine);
        }
        self.discover_suggestions();
    }

    pub fn add_machine(self, shell: Shell, host: String, label: Option<String>, remote_bin: Option<String>) -> Result<(), String> {
        let host = validate_ssh_host(&host)?.to_owned();
        let label = label.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let remote_bin = remote_bin.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let machine = RemoteMachine { host: host.clone(), label, remote_bin };
        shell.update_settings(|s| {
            let mut remotes = s.remotes();
            if let Some(existing) = remotes.iter_mut().find(|m| m.host == host) {
                *existing = machine.clone();
            } else {
                remotes.push(machine.clone());
            }
            s.set_remotes(remotes);
        });
        self.refresh_machine(machine);
        Ok(())
    }

    pub fn remove_machine(self, shell: Shell, host: &str) {
        let target_bin = shell.settings.with_untracked(|s| {
            s.remotes()
                .into_iter()
                .find(|m| m.host == host)
                .and_then(|m| m.remote_bin)
        });
        acpd::disconnect_target(&HostTarget::ssh(host.to_owned(), target_bin));
        shell.update_settings(|s| {
            let mut remotes = s.remotes();
            remotes.retain(|m| m.host != host);
            s.set_remotes(remotes);
        });
        self.statuses.update(|m| {
            m.remove(host);
        });
        // If currently viewing a workspace on the removed host, return to local.
        if self
            .active_remote
            .with_untracked(|r| r.as_deref().and_then(acpd::parse_remote_workspace_key).is_some_and(|(h, _)| h == host))
        {
            self.active_remote.set(None);
        }
    }

    /// Finds the configured `RemoteMachine` for `host`, if saved in settings.
    pub fn find_machine(shell: Shell, host: &str) -> Option<RemoteMachine> {
        shell.settings.with_untracked(|s| s.remotes().into_iter().find(|m| m.host == host))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssh_config_skipping_wildcards_and_comments() {
        let cfg = r#"
# My machines
Host *
    ServerAliveInterval 60

Host mac-mini studio # home
    User ty

Host dev-*.internal !bastion-bad
    User ubuntu

Host prod-box
    HostName 10.0.0.5
"#;
        assert_eq!(parse_ssh_config_hosts(cfg), vec!["mac-mini", "studio", "prod-box"]);
    }

    #[test]
    fn validates_ssh_hosts_against_option_injection() {
        assert!(validate_ssh_host("mac-mini").is_ok());
        assert!(validate_ssh_host("ty@devbox.ts.net").is_ok());
        assert!(validate_ssh_host("").is_err());
        assert!(validate_ssh_host("-oProxyCommand=evil").is_err());
        assert!(validate_ssh_host("host with spaces").is_err());
    }

    #[test]
    fn remote_bridge_command_quotes_custom_bin_safely() {
        let cmd = remote_bridge_command(Some("/opt/my's/rivet"));
        assert_eq!(cmd, r"exec '/opt/my'\''s/rivet' --acpd-bridge");
        let default_cmd = remote_bridge_command(None);
        assert!(default_cmd.contains("rvt-acpd"));
        assert!(default_cmd.contains("--acpd-bridge"));
    }

    #[test]
    fn upserts_ssh_config_host_preserving_other_hosts_and_rejecting_injection() {
        let dir = std::env::temp_dir().join(format!("rivet-sshcfg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("config");
        std::fs::write(&cfg, "Host github.com\n    User git\n\nHost oldbox\n    HostName 10.0.0.1\n").unwrap();

        // Append a new host
        let entry = SshHostEntry {
            alias: "mac-mini".into(),
            hostname: "100.64.0.12".into(),
            user: Some("ty".into()),
            port: Some(2222),
            identity_file: Some("~/.ssh/id_rivet_mac-mini".into()),
            identities_only: true,
            proxy_jump: None,
        };
        assert!(!upsert_ssh_config_host_at(&cfg, &entry).unwrap());
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("Host github.com\n    User git"));
        assert!(text.contains("Host mac-mini\n    HostName 100.64.0.12\n    User ty\n    Port 2222\n    IdentityFile ~/.ssh/id_rivet_mac-mini\n    IdentitiesOnly yes"));

        // Update existing host in-place
        let updated = SshHostEntry {
            hostname: "mac-mini.tailnet.ts.net".into(),
            port: None,
            ..entry.clone()
        };
        assert!(upsert_ssh_config_host_at(&cfg, &updated).unwrap());
        let text2 = std::fs::read_to_string(&cfg).unwrap();
        assert!(text2.contains("HostName mac-mini.tailnet.ts.net"));
        assert!(!text2.contains("100.64.0.12"));
        assert!(text2.contains("Host oldbox\n    HostName 10.0.0.1"));

        #[cfg(unix)]
        {
            let mode = std::fs::metadata(&cfg).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Reject directive injection via newline or flags
        let evil = SshHostEntry {
            hostname: "example.com\nProxyCommand evil".into(),
            ..entry
        };
        assert!(upsert_ssh_config_host_at(&cfg, &evil).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
