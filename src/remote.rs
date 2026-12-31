//! Plain OpenSSH remote transport, `~/.ssh/config` host discovery/management,
//! remote host probing, and reactive remote-host state for Rivet's Remote tab.
//!
//! No Rivet installation or daemon is required on the remote host:
//! - Interactive terminals launch `ssh -t` inside Rivet's local PTY daemon.
//! - Coding agents (Claude Code, ACP harnesses, Rho) launch directly over `ssh -T`
//!   and are hosted inside Rivet's local `acpd`.

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use nsh_core::prelude::*;
use serde::Serialize;

use crate::{
    acp,
    git,
    settings::{RemoteMachine, Settings},
    state::Shell,
};

/// Timeout for non-interactive OpenSSH reachability probes and fast commands.
const SSH_PROBE_TIMEOUT: Duration = Duration::from_secs(12);
/// Timeout for remote git / shell commands run from the palette.
const SSH_CMD_TIMEOUT: Duration = Duration::from_secs(30);

/// Returns a short, per-user OpenSSH `ControlPath` (`<dir>/cm-%C`) so repeated
/// non-interactive commands (`/finder`, `cd`, `git status`) reuse a single
/// multiplexed SSH connection (~10–30ms instead of a fresh handshake each time).
/// Uses `/tmp/rivet-ssh-<uid>` to stay well under macOS's 104-byte Unix socket cap.
fn ssh_control_path() -> Option<String> {
    #[cfg(unix)]
    let uid = unsafe { libc::geteuid() };
    #[cfg(not(unix))]
    let uid = 0u32;
    let dir = PathBuf::from(format!("/tmp/rivet-ssh-{uid}"));
    if std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    #[cfg(unix)]
    {
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Some(dir.join("cm-%C").to_string_lossy().into_owned())
}

/// Runs a non-interactive POSIX `sh -c` script on `host` over multiplexed OpenSSH
/// (`ControlMaster=auto`, `ControlPersist=60`), returning stdout or a clean error.
fn ssh_run_posix(
    host: &str,
    script: &str,
    positional_args: &[&str],
    timeout: Duration,
) -> Result<String, String> {
    let host = validate_ssh_host(host)?;
    let remote_cmd = posix_sh_exec(script, positional_args);

    let mut cmd = Command::new("ssh");
    cmd.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=accept-new",
        "-o",
        "ForwardAgent=no",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ConnectTimeout=8",
    ]);
    if let Some(cp) = ssh_control_path() {
        cmd.args([
            "-o",
            "ControlMaster=auto",
            "-o",
            "ControlPersist=60",
            "-o",
            &format!("ControlPath={cp}"),
        ]);
    }
    cmd.args(["--", host, &remote_cmd])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to launch ssh for `{host}`: {e}"))?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let out_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout_pipe {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr_pipe {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(15)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("SSH command failed for `{host}`: {e}"));
            }
        }
    };

    let stdout = String::from_utf8_lossy(&out_handle.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&err_handle.join().unwrap_or_default())
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" | ");

    let Some(status) = status else {
        if stderr.is_empty() {
            return Err(format!("SSH command on `{host}` timed out after {}s", timeout.as_secs()));
        }
        return Err(format!("SSH command on `{host}` timed out ({stderr})"));
    };

    if !status.success() {
        if stderr.is_empty() {
            return Err(format!(
                "SSH command on `{host}` failed (exit {})",
                status.code().unwrap_or(1)
            ));
        }
        return Err(stderr);
    }

    Ok(stdout)
}

/// Live stdio transport to a remote `rivet --acpd-bridge` process over `ssh -T`.
/// Kept for `acpd`'s legacy `--acpd-bridge` compatibility path.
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

/// Quotes a string with single quotes safe for POSIX `sh`, `bash`, `zsh`, and `fish`.
pub fn shell_single_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Builds a POSIX `sh -c '...' _ arg1 arg2 ...` command string with zero
/// backslashes inside the script body so it executes identically regardless of
/// whether the remote user's login shell is `sh`, `bash`, `zsh`, `dash`, or `fish`.
fn posix_sh_exec(script: &str, positional_args: &[&str]) -> String {
    debug_assert!(!script.contains('\''), "posix_sh_exec script must not contain single quotes");
    let mut out = format!("sh -c '{script}' _");
    for arg in positional_args {
        out.push(' ');
        out.push_str(&shell_single_quote(arg));
    }
    out
}

/// Builds the remote shell command that launches `rivet --acpd-bridge` (legacy bridge path).
pub fn remote_bridge_command(remote_bin: Option<&str>) -> String {
    if let Some(bin) = remote_bin.map(str::trim).filter(|s| !s.is_empty()) {
        return posix_sh_exec("exec \"$1\" --acpd-bridge", &[bin]);
    }
    posix_sh_exec(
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
        ),
        &[],
    )
}

/// Opens a hardened `ssh -T` bridge to `host` running `rivet --acpd-bridge` (legacy bridge path).
pub fn open_ssh_bridge(host: &str, remote_bin: Option<&str>) -> io::Result<SshBridge> {
    let host = validate_ssh_host(host).map_err(io::Error::other)?;
    let remote_cmd = remote_bridge_command(remote_bin);

    let mut cmd = Command::new("ssh");
    cmd.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=accept-new",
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

/// Information discovered from a plain OpenSSH probe (no Rivet binary required on the remote).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct RemoteHostInfo {
    pub hostname: String,
    pub home: String,
    pub os: String,
    /// Detected coding agent CLIs installed on the remote host (e.g. `claude`, `omp`, `agy`).
    pub agents: Vec<String>,
    /// Non-hidden top-level subdirectories under `$HOME` for quick workspace addition.
    pub home_dirs: Vec<String>,
}

/// POSIX `sh -c` probe body with zero backslashes inside single quotes (safe under fish & POSIX sh).
const PROBE_POSIX_SCRIPT: &str = concat!(
    "for d in ",
    "\"$HOME/.local/bin\" ",
    "\"$HOME/.cargo/bin\" ",
    "\"$HOME/.bun/bin\" ",
    "\"$HOME/.claude/local\" ",
    "\"$HOME/.npm-global/bin\" ",
    "\"$HOME/.volta/bin\" ",
    "\"$HOME/.local/share/mise/shims\" ",
    "\"$HOME/.asdf/shims\" ",
    "\"/opt/homebrew/bin\" ",
    "\"/usr/local/bin\"; ",
    "do [ -d \"$d\" ] && case \":$PATH:\" in *\":$d:\"*) ;; *) PATH=\"$d:$PATH\" ;; esac; done; ",
    "export PATH; ",
    "echo \"__RIVET_HOST__$(hostname -s 2>/dev/null || hostname 2>/dev/null || echo remote)\"; ",
    "echo \"__RIVET_HOME__$HOME\"; ",
    "echo \"__RIVET_OS__$(uname -s 2>/dev/null || echo unknown)\"; ",
    "for a in claude omp agy opencode codex rho gemini; do ",
    "command -v \"$a\" >/dev/null 2>&1 && echo \"__RIVET_AGENT__$a\"; ",
    "done; ",
    "count=0; ",
    "for p in \"$HOME\"/*/; do ",
    "[ -d \"$p\" ] || continue; ",
    "p=\"${p%/}\"; ",
    "echo \"__RIVET_DIR__$p\"; ",
    "count=$((count + 1)); ",
    "[ \"$count\" -ge 24 ] && break; ",
    "done; true"
);

/// Builds the remote `sh -c` probe command without backslashes inside single quotes.
#[cfg(test)]
fn build_probe_remote_command() -> String {
    posix_sh_exec(PROBE_POSIX_SCRIPT, &[])
}

pub fn parse_probe_output(stdout: &str, fallback_host: &str) -> RemoteHostInfo {
    let mut hostname = String::new();
    let mut home = String::new();
    let mut os = String::new();
    let mut agents = Vec::new();
    let mut home_dirs = Vec::new();
    for raw in stdout.lines() {
        let line = raw.trim();
        if let Some(v) = line.strip_prefix("__RIVET_HOST__") {
            let v = v.trim();
            if !v.is_empty() {
                hostname = v.to_owned();
            }
        } else if let Some(v) = line.strip_prefix("__RIVET_HOME__") {
            let v = v.trim();
            if !v.is_empty() {
                home = v.to_owned();
            }
        } else if let Some(v) = line.strip_prefix("__RIVET_OS__") {
            let v = v.trim();
            if !v.is_empty() {
                os = v.to_owned();
            }
        } else if let Some(v) = line.strip_prefix("__RIVET_AGENT__") {
            let v = v.trim();
            if !v.is_empty() && !agents.iter().any(|a| a == v) {
                agents.push(v.to_owned());
            }
        } else if let Some(v) = line.strip_prefix("__RIVET_DIR__") {
            let v = crate::settings::normalize_tab_path(v);
            if !v.is_empty() && v != "/" && !home_dirs.iter().any(|d| d == v) {
                home_dirs.push(v.to_owned());
            }
        }
    }
    if hostname.is_empty() {
        hostname = fallback_host.to_owned();
    }
    if home.is_empty() {
        home = "~".to_owned();
    }
    home_dirs.sort();
    RemoteHostInfo { hostname, home, os, agents, home_dirs }
}

/// Probes an OpenSSH host directly (non-interactive `ssh -T` with ControlMaster
/// multiplexing), returning its hostname, `$HOME`, OS, detected agent CLIs, and
/// top-level home folders.
pub fn probe_ssh_host(host: &str) -> Result<RemoteHostInfo, String> {
    let host = validate_ssh_host(host)?;
    let stdout = ssh_run_posix(host, PROBE_POSIX_SCRIPT, &[], SSH_PROBE_TIMEOUT)
        .map_err(|e| format!("SSH failed for `{host}`: {e}"))?;
    Ok(parse_probe_output(&stdout, host))
}

/// Lists immediate non-hidden subdirectories of `remote_dir` on `host`, sorted
/// case-insensitively (for remote `/finder`).
pub fn list_remote_folders(host: &str, remote_dir: &str) -> Result<Vec<String>, String> {
    let script = concat!(
        "target=\"$1\"; ",
        "case \"$target\" in ",
        "\"\"|\"~\") target=\"$HOME\" ;; ",
        "\"~/\"*) target=\"$HOME/${target#~/}\" ;; ",
        "esac; ",
        "cd \"$target\" 2>/dev/null || { echo \"Directory does not exist: $target\" >&2; exit 1; }; ",
        "for p in */; do ",
        "[ -d \"$p\" ] || continue; ",
        "echo \"__RIVET_F__${p%/}\"; ",
        "done; ",
        "true"
    );
    let stdout = ssh_run_posix(host, script, &[remote_dir], SSH_PROBE_TIMEOUT)?;
    Ok(parse_remote_folders_output(&stdout))
}

pub fn parse_remote_folders_output(stdout: &str) -> Vec<String> {
    let mut out: Vec<String> = stdout
        .lines()
        .filter_map(|l| l.trim().strip_prefix("__RIVET_F__"))
        .map(str::trim)
        .filter(|n| !n.is_empty() && !n.starts_with('.') && *n != "*")
        .map(str::to_owned)
        .collect();
    out.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then(a.cmp(b)));
    out.dedup();
    out
}

/// Verifies `remote_dir` exists on `host` and returns its canonical absolute path
/// (`cd "$target" && pwd`).
pub fn resolve_remote_dir(host: &str, remote_dir: &str) -> Result<String, String> {
    let script = concat!(
        "target=\"$1\"; ",
        "case \"$target\" in ",
        "\"\"|\"~\") target=\"$HOME\" ;; ",
        "\"~/\"*) target=\"$HOME/${target#~/}\" ;; ",
        "esac; ",
        "cd \"$target\" 2>/dev/null || { echo \"Directory does not exist\" >&2; exit 1; }; ",
        "echo \"__RIVET_PWD__$(pwd)\""
    );
    let stdout = ssh_run_posix(host, script, &[remote_dir], SSH_PROBE_TIMEOUT)?;
    stdout
        .lines()
        .filter_map(|l| l.trim().strip_prefix("__RIVET_PWD__"))
        .map(str::trim)
        .find(|s| !s.is_empty())
        .map(|s| crate::settings::normalize_tab_path(s).to_owned())
        .ok_or_else(|| "Directory does not exist".to_owned())
}

/// Runs `git <args...>` inside `remote_cwd` on `host` over multiplexed OpenSSH.
pub fn ssh_run_git(host: &str, remote_cwd: &str, args: &[&str]) -> Result<String, String> {
    let script = concat!(
        "target=\"$1\"; shift; ",
        "case \"$target\" in ",
        "\"\"|\"~\") target=\"$HOME\" ;; ",
        "\"~/\"*) target=\"$HOME/${target#~/}\" ;; ",
        "esac; ",
        "cd \"$target\" 2>/dev/null || { echo \"Directory does not exist: $target\" >&2; exit 1; }; ",
        "exec git \"$@\""
    );
    let mut positional: Vec<&str> = Vec::with_capacity(1 + args.len());
    positional.push(remote_cwd);
    positional.extend_from_slice(args);
    ssh_run_posix(host, script, &positional, SSH_CMD_TIMEOUT)
}

/// Runs a POSIX shell command line (`ls`, `mkdir`, custom `/commands`) inside
/// `remote_cwd` on `host` over multiplexed OpenSSH.
pub fn ssh_run_shell(host: &str, remote_cwd: &str, line: &str) -> Result<String, String> {
    let script = concat!(
        "for d in ",
        "\"$HOME/.local/bin\" ",
        "\"$HOME/.cargo/bin\" ",
        "\"$HOME/.bun/bin\" ",
        "\"$HOME/.claude/local\" ",
        "\"$HOME/.npm-global/bin\" ",
        "\"$HOME/.volta/bin\" ",
        "\"$HOME/.local/share/mise/shims\" ",
        "\"$HOME/.asdf/shims\" ",
        "\"/opt/homebrew/bin\" ",
        "\"/usr/local/bin\"; ",
        "do [ -d \"$d\" ] && case \":$PATH:\" in *\":$d:\"*) ;; *) PATH=\"$d:$PATH\" ;; esac; done; ",
        "export PATH; ",
        "target=\"$1\"; cmd=\"$2\"; ",
        "case \"$target\" in ",
        "\"\"|\"~\") target=\"$HOME\" ;; ",
        "\"~/\"*) target=\"$HOME/${target#~/}\" ;; ",
        "esac; ",
        "cd \"$target\" 2>/dev/null || { echo \"Directory does not exist: $target\" >&2; exit 1; }; ",
        "exec sh -c \"$cmd\""
    );
    ssh_run_posix(host, script, &[remote_cwd, line], SSH_CMD_TIMEOUT)
}

/// Builds `ssh` arguments for an interactive TTY shell on `host`, optionally
/// starting inside `remote_path` and optionally running `run_line` before
/// dropping into the interactive login shell. Intentionally omits `BatchMode=yes`
/// so password, passphrase, or 2FA prompts work interactively in the terminal tab.
#[cfg(test)]
pub fn ssh_terminal_args(host: &str, remote_path: Option<&str>) -> Result<Vec<String>, String> {
    ssh_terminal_args_with_command(host, remote_path, None)
}

pub fn ssh_terminal_args_with_command(
    host: &str,
    remote_path: Option<&str>,
    run_line: Option<&str>,
) -> Result<Vec<String>, String> {
    let host = validate_ssh_host(host)?;
    let mut args = vec![
        "-t".to_owned(),
        "-o".to_owned(),
        "ServerAliveInterval=15".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
        "-o".to_owned(),
        "StrictHostKeyChecking=accept-new".to_owned(),
        "--".to_owned(),
        host.to_owned(),
    ];
    let run_line = run_line.map(str::trim).filter(|s| !s.is_empty());
    let path = remote_path.map(str::trim).filter(|p| !p.is_empty() && *p != "~");
    if let Some(cmd_line) = run_line {
        let dir = path.unwrap_or("~");
        let script = concat!(
            "target=\"$1\"; cmd=\"$2\"; ",
            "case \"$target\" in ",
            "\"\"|\"~\") target=\"$HOME\" ;; ",
            "\"~/\"*) target=\"$HOME/${target#~/}\" ;; ",
            "esac; ",
            "cd \"$target\" 2>/dev/null || true; ",
            "\"${SHELL:-/bin/sh}\" -lc \"$cmd\"; ",
            "exec \"${SHELL:-/bin/sh}\" -l"
        );
        args.push(posix_sh_exec(script, &[dir, cmd_line]));
    } else if let Some(dir) = path {
        let script = concat!(
            "target=\"$1\"; ",
            "case \"$target\" in ",
            "\"~\") target=\"$HOME\" ;; ",
            "\"~/\"*) target=\"$HOME/${target#~/}\" ;; ",
            "esac; ",
            "cd \"$target\" 2>/dev/null || true; ",
            "exec \"${SHELL:-/bin/sh}\" -l"
        );
        args.push(posix_sh_exec(script, &[dir]));
    }
    Ok(args)
}

/// Builds a `Command` that spawns a coding agent (`program` + `args`) directly on
/// `host` inside `remote_cwd` over `ssh -T` (stdio JSON-RPC / stream-json).
pub fn ssh_agent_command(
    host: &str,
    remote_cwd: &str,
    program: &str,
    args: &[String],
) -> Result<Command, String> {
    let host = validate_ssh_host(host)?;
    let program = program.trim();
    if program.is_empty() {
        return Err("Remote agent program cannot be empty".into());
    }
    let cwd = remote_cwd.trim();
    let cwd = if cwd.is_empty() { "~" } else { cwd };

    let script = concat!(
        "for d in ",
        "\"$HOME/.local/bin\" ",
        "\"$HOME/.cargo/bin\" ",
        "\"$HOME/.bun/bin\" ",
        "\"$HOME/.claude/local\" ",
        "\"$HOME/.npm-global/bin\" ",
        "\"$HOME/.volta/bin\" ",
        "\"$HOME/.local/share/mise/shims\" ",
        "\"$HOME/.asdf/shims\" ",
        "\"/opt/homebrew/bin\" ",
        "\"/usr/local/bin\"; ",
        "do [ -d \"$d\" ] && case \":$PATH:\" in *\":$d:\"*) ;; *) PATH=\"$d:$PATH\" ;; esac; done; ",
        "export PATH; ",
        "unset CLAUDECODE CLAUDE_CODE_ENTRYPOINT; ",
        "target=\"$1\"; shift; ",
        "case \"$target\" in ",
        "\"~\") target=\"$HOME\" ;; ",
        "\"~/\"*) target=\"$HOME/${target#~/}\" ;; ",
        "esac; ",
        "cd \"$target\" || { echo \"Remote directory not found: $target\" >&2; exit 1; }; ",
        "exec \"$@\""
    );
    let mut positional: Vec<&str> = Vec::with_capacity(2 + args.len());
    positional.push(cwd);
    positional.push(program);
    for a in args {
        positional.push(a.as_str());
    }
    let remote_cmd = posix_sh_exec(script, &positional);

    let mut cmd = Command::new("ssh");
    cmd.args([
        "-T",
        "-o",
        "BatchMode=yes",
        "-o",
        "StrictHostKeyChecking=accept-new",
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

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Put ssh in its own process group so closing the tab cleanly ends it.
        // SAFETY: `setpgid` is async-signal-safe and touches no memory.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }

    Ok(cmd)
}

/// Builds a `CommandSpec` for a known remote agent binary name without probing
/// local binaries (since the binary runs on the remote host).
pub fn remote_command_spec_for_agent(agent: &str) -> acp::CommandSpec {
    let key = acp::harness_key(agent);
    let args: Vec<String> = match key.as_str() {
        "claude" => vec![
            "--print".into(),
            "--input-format".into(),
            "stream-json".into(),
            "--output-format".into(),
            "stream-json".into(),
            "--verbose".into(),
            "--include-partial-messages".into(),
            "--permission-prompt-tool".into(),
            "stdio".into(),
        ],
        "rho" => vec!["--mode".into(), "rpc".into()],
        _ => vec!["acp".into()],
    };
    let display = if key == "claude" {
        agent.to_owned()
    } else {
        format!("{agent} {}", args.join(" "))
    };
    acp::CommandSpec {
        program: agent.to_owned(),
        args,
        label: key,
        display,
    }
}

/// Chooses the agent command to spawn on a remote OpenSSH host:
/// 1. Explicit per-machine `agentCommand` if configured.
/// 2. The user's local default harness if that binary was detected on the remote.
/// 3. The first detected agent binary on the remote host.
/// 4. Fallback to local `acpCommand` settings (or `claude` / `omp acp`).
pub fn resolve_remote_agent_spec(
    machine: Option<&RemoteMachine>,
    probed: Option<&RemoteHostInfo>,
    local_settings: &Settings,
) -> acp::CommandSpec {
    if let Some(raw) = machine
        .and_then(|m| m.agent_command.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let words = acp::split_shell_words(raw);
        if let Some((prog, rest)) = words.split_first() {
            if rest.is_empty() {
                return remote_command_spec_for_agent(prog);
            }
            let display = words.join(" ");
            return acp::CommandSpec {
                program: prog.clone(),
                args: rest.to_vec(),
                label: acp::harness_key(prog),
                display,
            };
        }
    }

    if let Some(info) = probed {
        if let Some(local_default) = local_settings
            .extra
            .get(acp::ACP_COMMAND_KEY)
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let words = acp::split_shell_words(local_default);
            if let Some(prog) = words.first() {
                let wanted = acp::harness_key(prog);
                if info.agents.iter().any(|a| acp::harness_key(a) == wanted) {
                    if words.len() > 1 {
                        return acp::CommandSpec {
                            program: prog.clone(),
                            args: words[1..].to_vec(),
                            label: wanted,
                            display: words.join(" "),
                        };
                    }
                    return remote_command_spec_for_agent(prog);
                }
            }
        }
        if let Some(first) = info.agents.first() {
            return remote_command_spec_for_agent(first);
        }
    }

    let local = acp::parse_command_with_settings(&[], local_settings);
    if local.args.is_empty() {
        remote_command_spec_for_agent(&local.program)
    } else {
        local
    }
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

/// Builds a synthetic workspace key (`remote://<host>/<path>`) for a remote OpenSSH workspace.
pub fn workspace_key(host: &str, remote_path: &str) -> String {
    let norm = crate::settings::normalize_tab_path(remote_path);
    let path_part = if norm.is_empty() || norm == "~" {
        "/~".to_owned()
    } else if norm.starts_with('/') {
        norm.to_owned()
    } else {
        format!("/{norm}")
    };
    format!("{}{host}{path_part}", crate::acpd::REMOTE_WORKSPACE_PREFIX)
}

/// Converts a parsed remote workspace path back into a shell-usable path
/// (`"/~"` -> `"~"`, `"/~/foo"` -> `"~/foo"`, `"/home/ty/repo"` -> `"/home/ty/repo"`).
pub fn remote_path_from_key_path(key_path: &str) -> &str {
    if key_path == "/~" {
        "~"
    } else if key_path.starts_with("/~/") {
        &key_path[1..]
    } else {
        key_path
    }
}

/// Connection/probe state for one configured OpenSSH machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MachineStatus {
    Idle,
    Loading,
    Online(RemoteHostInfo),
    Error(String),
}

/// Reactive store of remote OpenSSH machine states and `~/.ssh/config` suggestions.
#[derive(Clone, Copy)]
pub struct RemoteState {
    pub statuses: Signal<HashMap<String, MachineStatus>>,
    pub ssh_suggestions: Signal<Vec<String>>,
    /// Synthetic workspace key (`remote://<host>/<path>`, or `"remote://"` when
    /// viewing the Remote tab with no machines configured yet), or `None` when
    /// viewing a local workspace. Never persisted into `settings.json`.
    pub active_remote: Signal<Option<String>>,
    /// Most recently viewed concrete remote workspace key (`remote://<host>/<path>`)
    /// so toggling Local ↔ Remote restores your place.
    pub last_remote: Signal<Option<String>>,
}

thread_local! {
    /// Engine-thread singleton so `try_remote_state()` works from `spawn_detached`
    /// (command palette), `spawn_root` (MCP server), and global keybindings—not just
    /// inside reactive descendants of `App`.
    static REMOTE_STATE: Cell<Option<RemoteState>> = const { Cell::new(None) };
}

pub fn provide() -> RemoteState {
    let state = RemoteState {
        statuses: signal(HashMap::new()),
        ssh_suggestions: signal(Vec::new()),
        active_remote: signal(None),
        last_remote: signal(None),
    };
    REMOTE_STATE.with(|slot| slot.set(Some(state)));
    provide_context(state);
    state
}

pub fn try_remote_state() -> Option<RemoteState> {
    use_context::<RemoteState>().or_else(|| REMOTE_STATE.with(Cell::get))
}

/// Expands a leading `~` or `~/...` in `remote_path` using the probed remote
/// `$HOME` when known, so ACP `session/new` receives an absolute path.
pub fn expand_remote_home(host: &str, remote_path: &str) -> String {
    let trimmed = remote_path.trim();
    if let Some(home) = try_remote_state()
        .and_then(|rs| rs.host_info_of(host))
        .map(|i| i.home)
        .filter(|h| h.starts_with('/'))
    {
        if trimmed.is_empty() || trimmed == "~" {
            return home;
        }
        if let Some(rest) = trimmed.strip_prefix("~/") {
            return format!("{}/{rest}", home.trim_end_matches('/'));
        }
    }
    trimmed.to_owned()
}

pub fn remote_state() -> RemoteState {
    try_remote_state().expect("remote::provide must run before remote_state()")
}

impl RemoteState {
    pub fn status_of(self, host: &str) -> MachineStatus {
        self.statuses
            .with(|m| m.get(host).cloned().unwrap_or(MachineStatus::Idle))
    }

    pub fn host_info_of(self, host: &str) -> Option<RemoteHostInfo> {
        self.statuses.with_untracked(|m| match m.get(host) {
            Some(MachineStatus::Online(info)) => Some(info.clone()),
            _ => None,
        })
    }

    pub fn discover_suggestions(self) {
        spawn(async move {
            let ssh = git::off_thread(ssh_config_hosts).await;
            self.ssh_suggestions.set(ssh);
        });
    }

    pub fn refresh_machine(self, machine: RemoteMachine) {
        let host = machine.host.clone();
        self.statuses.update(|m| {
            m.insert(host.clone(), MachineStatus::Loading);
        });
        let probe_host = host.clone();
        spawn(async move {
            let res = git::off_thread(move || probe_ssh_host(&probe_host)).await;
            let resolved_home = res
                .as_ref()
                .ok()
                .map(|i| i.home.clone())
                .filter(|h| h.starts_with('/'));
            self.statuses.update(|m| match res {
                Ok(info) => {
                    m.insert(host.clone(), MachineStatus::Online(info));
                }
                Err(e) => {
                    m.insert(host.clone(), MachineStatus::Error(e));
                }
            });
            // If the user already selected this host's placeholder `~` workspace before
            // the probe resolved its absolute `$HOME`, upgrade the key seamlessly so
            // the Home card stays highlighted and ACP receives an absolute path.
            if let Some(home) = resolved_home {
                let tilde_key = workspace_key(&host, "~");
                let abs_key = workspace_key(&host, &home);
                if self.active_remote.with_untracked(|r| r.as_deref() == Some(tilde_key.as_str())) {
                    self.active_remote.set(Some(abs_key.clone()));
                }
                if self.last_remote.with_untracked(|r| r.as_deref() == Some(tilde_key.as_str())) {
                    self.last_remote.set(Some(abs_key));
                }
            }
        });
    }

    /// Returns the SSH host of the currently active remote workspace, if any.
    pub fn active_host(self) -> Option<String> {
        self.active_remote.with(|r| {
            r.as_deref()
                .and_then(crate::acpd::parse_remote_workspace_key)
                .map(|(h, _)| h.to_owned())
        })
    }

    /// Selects `host` as the active remote machine in the Remote tab: lands on its
    /// first saved tab (or resolved `$HOME` / `~`) and refreshes its git status.
    pub fn select_machine(self, shell: Shell, host: &str) {
        let machine = Self::find_machine(shell, host);
        let target_path = machine
            .as_ref()
            .and_then(|m| m.all_tabs().into_iter().next().map(|t| t.path))
            .or_else(|| self.host_info_of(host).map(|i| i.home))
            .unwrap_or_else(|| "~".to_owned());
        let key = workspace_key(host, &target_path);
        shell.select_remote_workspace(key.clone());
        shell.refresh_status(key);
    }

    /// Switches the main view into Remote mode: restores the last viewed remote
    /// workspace (if that host still exists), else selects the first configured
    /// machine's first saved tab (or Home), else shows the empty Remote placeholder.
    pub fn enter_remote_view(self, shell: Shell) {
        let machines = shell.settings.with_untracked(|s| s.remotes());
        let remembered = self.last_remote.with_untracked(|r| r.clone()).filter(|key| {
            crate::acpd::parse_remote_workspace_key(key)
                .is_some_and(|(h, _)| machines.iter().any(|m| m.host == h))
        });
        let next = if let Some(key) = remembered {
            key
        } else if let Some(first) = machines.first() {
            let path = first
                .all_tabs()
                .into_iter()
                .next()
                .map(|t| t.path)
                .or_else(|| self.host_info_of(&first.host).map(|i| i.home))
                .unwrap_or_else(|| "~".to_owned());
            let key = workspace_key(&first.host, &path);
            self.last_remote.set(Some(key.clone()));
            key
        } else {
            crate::acpd::REMOTE_WORKSPACE_PREFIX.to_owned()
        };
        self.active_remote.set(Some(next.clone()));
        if crate::acpd::parse_remote_workspace_key(&next).is_some() {
            shell.refresh_status(next);
        }
    }

    pub fn refresh_all(self, shell: Shell) {
        let machines = shell.settings.with_untracked(|s| s.remotes());
        for machine in machines {
            self.refresh_machine(machine);
        }
        self.discover_suggestions();
    }

    pub fn add_machine(
        self,
        shell: Shell,
        host: String,
        label: Option<String>,
        agent_command: Option<String>,
    ) -> Result<(), String> {
        let host = validate_ssh_host(&host)?.to_owned();
        let label = label.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        let agent_command = agent_command.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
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
                saved_machine = Some(existing.clone());
            } else {
                let machine = RemoteMachine {
                    host: host.clone(),
                    label: label.clone(),
                    tabs: Vec::new(),
                    paths: Vec::new(),
                    bookmarks: std::collections::BTreeMap::new(),
                    agent_command: agent_command.clone(),
                    remote_bin: None,
                };
                saved_machine = Some(machine.clone());
                remotes.push(machine);
            }
            s.set_remotes(remotes);
        });
        if let Some(machine) = saved_machine {
            // If currently on the empty Remote placeholder, select the new machine's Home.
            if self
                .active_remote
                .with_untracked(|r| r.as_deref() == Some(crate::acpd::REMOTE_WORKSPACE_PREFIX))
            {
                let key = workspace_key(&machine.host, "~");
                self.last_remote.set(Some(key.clone()));
                self.active_remote.set(Some(key));
            }
            self.refresh_machine(machine);
        }
        Ok(())
    }

    pub fn remove_tab(self, shell: Shell, host: &str, path: &str) -> bool {
        let mut removed = false;
        shell.update_settings(|s| {
            let mut remotes = s.remotes();
            if let Some(existing) = remotes.iter_mut().find(|m| m.host == host) {
                removed = existing.remove_tab(path);
            }
            s.set_remotes(remotes);
        });
        removed
    }

    pub fn set_tab_pinned(self, shell: Shell, host: &str, path: &str, pinned: bool) {
        shell.update_settings(|s| {
            let mut remotes = s.remotes();
            if let Some(existing) = remotes.iter_mut().find(|m| m.host == host) {
                existing.set_tab_pinned(path, pinned);
            }
            s.set_remotes(remotes);
        });
    }

    pub fn remove_machine(self, shell: Shell, host: &str) {
        shell.update_settings(|s| {
            let mut remotes = s.remotes();
            remotes.retain(|m| m.host != host);
            s.set_remotes(remotes);
        });
        self.statuses.update(|m| {
            m.remove(host);
        });
        if self.last_remote.with_untracked(|r| {
            r.as_deref()
                .and_then(crate::acpd::parse_remote_workspace_key)
                .is_some_and(|(h, _)| h == host)
        }) {
            self.last_remote.set(None);
        }
        // If currently viewing a workspace on the removed host, move to the next
        // remaining machine (or empty remote view) rather than showing a dead host.
        if self.active_remote.with_untracked(|r| {
            r.as_deref()
                .and_then(crate::acpd::parse_remote_workspace_key)
                .is_some_and(|(h, _)| h == host)
        }) {
            self.enter_remote_view(shell);
        }
    }

    /// Finds the configured `RemoteMachine` for `host`, if saved in settings.
    pub fn find_machine(shell: Shell, host: &str) -> Option<RemoteMachine> {
        shell
            .settings
            .with_untracked(|s| s.remotes().into_iter().find(|m| m.host == host))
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
        assert!(validate_ssh_host("ty@devbox.local").is_ok());
        assert!(validate_ssh_host("").is_err());
        assert!(validate_ssh_host("-oProxyCommand=evil").is_err());
        assert!(validate_ssh_host("host with spaces").is_err());
    }

    #[test]
    fn remote_bridge_command_quotes_custom_bin_safely_for_posix_and_fish() {
        let cmd = remote_bridge_command(Some("/opt/my's/rivet"));
        assert!(cmd.starts_with("sh -c '"));
        assert!(cmd.contains(r"'/opt/my'\''s/rivet'"));
        let default_cmd = remote_bridge_command(None);
        assert!(default_cmd.starts_with("sh -c '"));
        assert!(default_cmd.contains("rvt-acpd"));
        assert!(default_cmd.contains("--acpd-bridge"));
    }

    #[test]
    fn probe_remote_command_exits_zero_under_posix_sh() {
        let cmd = build_probe_remote_command();
        let output = Command::new("/bin/sh")
            .args(["-c", &cmd])
            .output()
            .expect("run probe command locally via /bin/sh");
        assert!(
            output.status.success(),
            "probe exited with {:?}, stderr={}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        let info = parse_probe_output(&stdout, "fallback");
        assert!(!info.hostname.is_empty());
        assert!(!info.home.is_empty());
        assert!(!info.os.is_empty());
    }

    #[test]
    fn parses_probe_output_ignoring_motd_noise() {
        let stdout = r#"
Welcome to Ubuntu 24.04 LTS
__RIVET_HOST__devbox
__RIVET_HOME__/home/ty
__RIVET_OS__Linux
__RIVET_AGENT__claude
__RIVET_AGENT__omp
__RIVET_DIR__/home/ty/projects
__RIVET_DIR__/home/ty/code
"#;
        let info = parse_probe_output(stdout, "ty@10.0.0.5");
        assert_eq!(info.hostname, "devbox");
        assert_eq!(info.home, "/home/ty");
        assert_eq!(info.os, "Linux");
        assert_eq!(info.agents, vec!["claude", "omp"]);
        assert_eq!(info.home_dirs, vec!["/home/ty/code", "/home/ty/projects"]);
    }

    #[test]
    fn ssh_terminal_args_supports_home_and_explicit_paths() {
        let home_args = ssh_terminal_args("devbox", None).unwrap();
        assert_eq!(home_args.last().map(String::as_str), Some("devbox"));
        assert!(home_args.contains(&"-t".to_owned()));
        assert!(!home_args.contains(&"BatchMode=yes".to_owned()));

        let dir_args = ssh_terminal_args("devbox", Some("/home/ty/my's repo")).unwrap();
        let remote_cmd = dir_args.last().unwrap();
        assert!(remote_cmd.starts_with("sh -c '"));
        assert!(remote_cmd.contains(r"'/home/ty/my'\''s repo'"));

        let cmd_args = ssh_terminal_args_with_command("devbox", Some("/home/ty/app"), Some("cargo test")).unwrap();
        let run_cmd = cmd_args.last().unwrap();
        assert!(run_cmd.starts_with("sh -c '"));
        assert!(run_cmd.contains("'/home/ty/app'"));
        assert!(run_cmd.contains("'cargo test'"));
    }

    #[test]
    fn parses_remote_folders_ignoring_motd_hidden_and_unexpanded_glob() {
        let stdout = "Welcome!\n__RIVET_F__zebra\n__RIVET_F__Alpha\n__RIVET_F__.git\n__RIVET_F__*\n__RIVET_F__beta\n";
        assert_eq!(parse_remote_folders_output(stdout), vec!["Alpha", "beta", "zebra"]);
    }

    #[test]
    fn ssh_agent_command_builds_posix_wrapped_exec() {
        let cmd = ssh_agent_command("ty@devbox", "/home/ty/app", "claude", &["--print".into()]).unwrap();
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert!(args.contains(&"-T".to_owned()));
        assert!(args.contains(&"StrictHostKeyChecking=accept-new".to_owned()));
        assert!(args.contains(&"ty@devbox".to_owned()));
        let remote_cmd = args.last().unwrap();
        assert!(remote_cmd.starts_with("sh -c '"));
        assert!(remote_cmd.contains("'/home/ty/app'"));
        assert!(remote_cmd.contains("'claude'"));
        assert!(remote_cmd.contains("'--print'"));
    }

    #[test]
    fn workspace_key_and_path_round_trip() {
        assert_eq!(workspace_key("devbox", "~"), "remote://devbox/~");
        assert_eq!(workspace_key("devbox", "/home/ty/app/"), "remote://devbox/home/ty/app");
        assert_eq!(remote_path_from_key_path("/~"), "~");
        assert_eq!(remote_path_from_key_path("/~/app"), "~/app");
        assert_eq!(remote_path_from_key_path("/home/ty/app"), "/home/ty/app");
    }

    #[test]
    fn resolves_remote_agent_spec_from_machine_override_and_probed_harnesses() {
        let settings: Settings = serde_json::from_str(r#"{"acpCommand": "omp acp"}"#).unwrap();
        let probed = RemoteHostInfo {
            hostname: "devbox".into(),
            home: "/home/ty".into(),
            os: "Linux".into(),
            agents: vec!["claude".into(), "omp".into()],
            home_dirs: Vec::new(),
        };
        // Explicit machine override wins
        let m_override = RemoteMachine {
            host: "devbox".into(),
            label: None,
            tabs: Vec::new(),
            paths: Vec::new(),
            bookmarks: std::collections::BTreeMap::new(),
            agent_command: Some("claude".into()),
            remote_bin: None,
        };
        let spec = resolve_remote_agent_spec(Some(&m_override), Some(&probed), &settings);
        assert_eq!(spec.program, "claude");
        assert!(spec.args.contains(&"stream-json".to_owned()));

        // Otherwise prefers user's local default if installed remotely
        let m_auto = RemoteMachine {
            agent_command: None,
            ..m_override
        };
        let spec2 = resolve_remote_agent_spec(Some(&m_auto), Some(&probed), &settings);
        assert_eq!(spec2.program, "omp");
        assert_eq!(spec2.args, vec!["acp"]);

        // Otherwise falls back to first detected remote agent
        let probed_claude_only = RemoteHostInfo {
            agents: vec!["claude".into()],
            ..probed
        };
        let spec3 = resolve_remote_agent_spec(Some(&m_auto), Some(&probed_claude_only), &settings);
        assert_eq!(spec3.program, "claude");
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
            hostname: "10.0.0.12".into(),
            user: Some("ty".into()),
            port: Some(2222),
            identity_file: Some("~/.ssh/id_rivet_mac-mini".into()),
            identities_only: true,
            proxy_jump: None,
        };
        assert!(!upsert_ssh_config_host_at(&cfg, &entry).unwrap());
        let text = std::fs::read_to_string(&cfg).unwrap();
        assert!(text.contains("Host github.com\n    User git"));
        assert!(text.contains("Host mac-mini\n    HostName 10.0.0.12\n    User ty\n    Port 2222\n    IdentityFile ~/.ssh/id_rivet_mac-mini\n    IdentitiesOnly yes"));

        // Update existing host in-place
        let updated = SshHostEntry {
            hostname: "mac-mini.local".into(),
            port: None,
            ..entry.clone()
        };
        assert!(upsert_ssh_config_host_at(&cfg, &updated).unwrap());
        let text2 = std::fs::read_to_string(&cfg).unwrap();
        assert!(text2.contains("HostName mac-mini.local"));
        assert!(!text2.contains("10.0.0.12"));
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
