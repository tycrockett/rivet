//! Headless ACP client capabilities (`fs/*` and `terminal/*`) handled directly
//! inside [`LocalClient`] (i.e. inside `acpd` when daemonized) so agents can
//! read/write workspace files and run commands even when no UI tab is attached.

use std::{
    collections::{HashMap, VecDeque},
    io::Read,
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc as std_mpsc,
    },
    thread,
    time::Duration,
};

use serde_json::{Value, json};

use super::{AcpEvent, EventSender, LocalClient};

/// Maximum file size served by `fs/read_text_file` (16 MiB).
const MAX_FS_READ_BYTES: u64 = 16 * 1024 * 1024;
/// Default ring buffer cap for `terminal/create` when `outputByteLimit` is omitted (1 MiB).
const DEFAULT_TERMINAL_OUTPUT_LIMIT: usize = 1024 * 1024;
/// Hard ceiling for `outputByteLimit` so one command cannot exhaust daemon RAM (16 MiB).
const MAX_TERMINAL_OUTPUT_LIMIT: usize = 16 * 1024 * 1024;

static TMP_WRITE_SEQ: AtomicU64 = AtomicU64::new(1);

fn resolve_path(cwd: &str, raw_path: &str) -> Result<PathBuf, (i64, String)> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err((-32602, "path must not be empty".to_owned()));
    }
    let p = Path::new(trimmed);
    if p.is_absolute() {
        Ok(p.to_path_buf())
    } else {
        Ok(Path::new(cwd).join(p))
    }
}

/// Handles `fs/read_text_file` against disk.
///
/// Params: `{ path: string, line?: number (1-based), limit?: number }`.
/// Returns: `{ content: string }`.
pub(in crate::acp) fn handle_fs_read_text_file(
    cwd: &str,
    params: Option<&Value>,
) -> Result<Value, (i64, String)> {
    let params = params.and_then(Value::as_object).ok_or((-32602, "Missing params object".to_owned()))?;
    let raw_path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or((-32602, "Missing string `path` parameter".to_owned()))?;
    let path = resolve_path(cwd, raw_path)?;

    let meta = std::fs::metadata(&path)
        .map_err(|e| (-32000, format!("Could not read `{}`: {e}", path.display())))?;
    if meta.len() > MAX_FS_READ_BYTES {
        return Err((
            -32000,
            format!(
                "File `{}` is too large ({} bytes, limit {} bytes)",
                path.display(),
                meta.len(),
                MAX_FS_READ_BYTES
            ),
        ));
    }

    let raw = std::fs::read_to_string(&path)
        .map_err(|e| (-32000, format!("Could not read `{}`: {e}", path.display())))?;

    let start_line = params
        .get("line")
        .and_then(Value::as_u64)
        .map(|n| n.saturating_sub(1) as usize);
    let limit = params
        .get("limit")
        .and_then(Value::as_u64)
        .map(|n| n as usize);

    let content = match (start_line, limit) {
        (None, None) => raw,
        (start, lim) => {
            let skip = start.unwrap_or(0);
            let iter = raw.split_inclusive('\n').skip(skip);
            match lim {
                Some(n) => iter.take(n).collect::<String>(),
                None => iter.collect::<String>(),
            }
        }
    };

    Ok(json!({ "content": content }))
}

/// Handles `fs/write_text_file` against disk and emits `AcpEvent::FileModified`.
///
/// Params: `{ path: string, content: string }`.
/// Returns: `{}`.
pub(in crate::acp) fn handle_fs_write_text_file(
    cwd: &str,
    params: Option<&Value>,
    tx: &EventSender,
) -> Result<Value, (i64, String)> {
    let params = params.and_then(Value::as_object).ok_or((-32602, "Missing params object".to_owned()))?;
    let raw_path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or((-32602, "Missing string `path` parameter".to_owned()))?;
    let content = params
        .get("content")
        .and_then(Value::as_str)
        .ok_or((-32602, "Missing string `content` parameter".to_owned()))?;

    let path = resolve_path(cwd, raw_path)?;
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .map_err(|e| (-32000, format!("Could not create directory `{}`: {e}", parent.display())))?;
        }
    }

    // Prefer atomic write via sibling temp file + rename so concurrent readers
    // never observe a half-written file.
    let seq = TMP_WRITE_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(
        ".rivet-acp-{}-{seq}.tmp",
        std::process::id()
    );
    let tmp_path = path
        .parent()
        .map(|p| p.join(&tmp_name))
        .unwrap_or_else(|| PathBuf::from(&tmp_name));

    let write_res = std::fs::write(&tmp_path, content).and_then(|()| {
        std::fs::rename(&tmp_path, &path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp_path);
        })
    });
    if let Err(_) = write_res {
        std::fs::write(&path, content)
            .map_err(|e| (-32000, format!("Could not write `{}`: {e}", path.display())))?;
    }

    let _ = tx.try_send(AcpEvent::FileModified {
        path: path.to_string_lossy().into_owned(),
    });

    Ok(json!({}))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TerminalExitStatus {
    exit_code: Option<i32>,
    signal: Option<String>,
}

impl TerminalExitStatus {
    fn from_status(status: ExitStatus) -> Self {
        let exit_code = status.code();
        #[cfg(unix)]
        let signal = {
            use std::os::unix::process::ExitStatusExt;
            status.signal().map(signal_name)
        };
        #[cfg(not(unix))]
        let signal = None;
        Self { exit_code, signal }
    }

    fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        if let Some(code) = self.exit_code {
            obj.insert("exitCode".into(), json!(code));
        } else {
            obj.insert("exitCode".into(), Value::Null);
        }
        if let Some(ref sig) = self.signal {
            obj.insert("signal".into(), json!(sig));
        } else {
            obj.insert("signal".into(), Value::Null);
        }
        Value::Object(obj)
    }
}

#[cfg(unix)]
fn signal_name(sig: i32) -> String {
    match sig {
        libc::SIGHUP => "SIGHUP".to_owned(),
        libc::SIGINT => "SIGINT".to_owned(),
        libc::SIGQUIT => "SIGQUIT".to_owned(),
        libc::SIGKILL => "SIGKILL".to_owned(),
        libc::SIGTERM => "SIGTERM".to_owned(),
        libc::SIGABRT => "SIGABRT".to_owned(),
        libc::SIGSEGV => "SIGSEGV".to_owned(),
        libc::SIGPIPE => "SIGPIPE".to_owned(),
        other => format!("SIG{other}"),
    }
}

struct TerminalOutputRing {
    bytes: VecDeque<u8>,
    limit: usize,
    truncated: bool,
}

impl TerminalOutputRing {
    fn new(limit: usize) -> Self {
        Self {
            bytes: VecDeque::new(),
            limit: limit.clamp(1024, MAX_TERMINAL_OUTPUT_LIMIT),
            truncated: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if chunk.len() >= self.limit {
            self.bytes.clear();
            let tail = &chunk[chunk.len() - self.limit..];
            self.bytes.extend(tail);
            self.truncated = true;
            return;
        }
        let excess = self.bytes.len().saturating_add(chunk.len()).saturating_sub(self.limit);
        if excess > 0 {
            self.bytes.drain(..excess);
            self.truncated = true;
        }
        self.bytes.extend(chunk);
    }

    fn snapshot(&self) -> (String, bool) {
        let raw: Vec<u8> = self.bytes.iter().copied().collect();
        // If we truncated in the middle of a multi-byte UTF-8 sequence, skip
        // leading continuation bytes (0b10xx_xxxx) so the string starts cleanly.
        let mut start = 0usize;
        if self.truncated {
            while start < raw.len() && (raw[start] & 0b1100_0000) == 0b1000_0000 {
                start += 1;
            }
        }
        let text = String::from_utf8_lossy(&raw[start..]).into_owned();
        (text, self.truncated)
    }
}

struct TerminalState {
    output: TerminalOutputRing,
    exit_status: Option<TerminalExitStatus>,
    released: bool,
}

struct ManagedTerminal {
    pid: u32,
    state: Mutex<TerminalState>,
    cvar: Condvar,
    killed: AtomicBool,
}

impl ManagedTerminal {
    fn kill_process_group(&self) {
        if self.killed.swap(true, Ordering::SeqCst) {
            return;
        }
        #[cfg(unix)]
        {
            let pgid = self.pid as libc::pid_t;
            if pgid > 0 {
                // SAFETY: child was spawned with `setpgid(0, 0)`, so `pgid` is its process group.
                unsafe {
                    libc::killpg(pgid, libc::SIGTERM);
                }
                // Give a brief grace window before SIGKILL if still running.
                let exited = {
                    let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                    guard.exit_status.is_some()
                };
                if !exited {
                    thread::sleep(Duration::from_millis(50));
                    let still_running = {
                        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                        guard.exit_status.is_none()
                    };
                    if still_running {
                        unsafe {
                            libc::killpg(pgid, libc::SIGKILL);
                        }
                    }
                }
            }
        }
    }
}

/// Per-session manager for ACP `terminal/*` host capability calls.
pub(in crate::acp) struct TerminalManager {
    next_id: AtomicU64,
    terminals: Mutex<HashMap<String, Arc<ManagedTerminal>>>,
}

impl TerminalManager {
    pub(in crate::acp) fn new() -> Self {
        Self {
            next_id: AtomicU64::new(1),
            terminals: Mutex::new(HashMap::new()),
        }
    }

    pub(in crate::acp) fn create(
        &self,
        default_cwd: &str,
        params: Option<&Value>,
    ) -> Result<Value, (i64, String)> {
        let params = params.and_then(Value::as_object).ok_or((-32602, "Missing params object".to_owned()))?;
        let command = params
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or((-32602, "Missing string `command` parameter".to_owned()))?;

        let args: Vec<String> = params
            .get("args")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        let cwd = params
            .get("cwd")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|p| {
                let path = Path::new(p);
                if path.is_absolute() {
                    path.to_path_buf()
                } else {
                    Path::new(default_cwd).join(path)
                }
            })
            .unwrap_or_else(|| PathBuf::from(default_cwd));

        let output_limit = params
            .get("outputByteLimit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(DEFAULT_TERMINAL_OUTPUT_LIMIT);

        // If no args were supplied and `command` looks like a shell command string
        // (contains whitespace or shell operators) rather than a single binary path,
        // run it through `sh -c`.
        let use_shell = args.is_empty()
            && !Path::new(command).exists()
            && command.chars().any(|c| c.is_whitespace() || "|&;<>()$".contains(c));

        let mut cmd = if use_shell {
            let mut c = Command::new("/bin/sh");
            c.arg("-c").arg(command);
            c
        } else {
            let mut c = Command::new(command);
            c.args(&args);
            c
        };

        cmd.current_dir(&cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Apply optional `env: [{ name, value }]` overrides.
        if let Some(env_arr) = params.get("env").and_then(Value::as_array) {
            for item in env_arr {
                if let (Some(name), Some(val)) = (
                    item.get("name").and_then(Value::as_str),
                    item.get("value").and_then(Value::as_str),
                ) {
                    cmd.env(name, val);
                }
            }
        }

        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: `setpgid(0, 0)` is async-signal-safe and places the command
            // in its own process group so `terminal/kill` & `release` reap all descendants.
            unsafe {
                cmd.pre_exec(|| {
                    libc::setpgid(0, 0);
                    Ok(())
                });
            }
        }

        let mut child: Child = cmd
            .spawn()
            .map_err(|e| (-32000, format!("Could not spawn `{command}`: {e}")))?;

        let pid = child.id();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let term = Arc::new(ManagedTerminal {
            pid,
            state: Mutex::new(TerminalState {
                output: TerminalOutputRing::new(output_limit),
                exit_status: None,
                released: false,
            }),
            cvar: Condvar::new(),
            killed: AtomicBool::new(false),
        });

        let stdout_handle = stdout.map(|mut out| {
            let term = term.clone();
            thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n) = out.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut st = term.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.output.push(&buf[..n]);
                }
            })
        });

        let stderr_handle = stderr.map(|mut err| {
            let term = term.clone();
            thread::spawn(move || {
                let mut buf = [0u8; 8192];
                while let Ok(n) = err.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut st = term.state.lock().unwrap_or_else(|e| e.into_inner());
                    st.output.push(&buf[..n]);
                }
            })
        });

        // Dedicated reaper thread: waits for child exit AND pipe readers to drain
        // before setting `exit_status` and waking any `terminal/wait_for_exit` waiters,
        // guaranteeing `terminal/output` sees all output produced before exit.
        let wait_term = term.clone();
        thread::spawn(move || {
            let status = child.wait().ok();
            if let Some(h) = stdout_handle {
                let _ = h.join();
            }
            if let Some(h) = stderr_handle {
                let _ = h.join();
            }
            let exit = status.map(TerminalExitStatus::from_status).unwrap_or(TerminalExitStatus {
                exit_code: None,
                signal: None,
            });
            let mut st = wait_term.state.lock().unwrap_or_else(|e| e.into_inner());
            st.exit_status = Some(exit);
            wait_term.cvar.notify_all();
        });

        let id = format!("term_{}", self.next_id.fetch_add(1, Ordering::Relaxed));
        self.terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), term);

        Ok(json!({ "terminalId": id }))
    }

    fn get_terminal(&self, params: Option<&Value>) -> Result<(String, Arc<ManagedTerminal>), (i64, String)> {
        let term_id = params
            .and_then(|p| p.get("terminalId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or((-32602, "Missing string `terminalId` parameter".to_owned()))?;
        let term = self
            .terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(term_id)
            .cloned()
            .ok_or((-32000, format!("Unknown terminalId `{term_id}`")))?;
        Ok((term_id.to_owned(), term))
    }

    pub(in crate::acp) fn output(&self, params: Option<&Value>) -> Result<Value, (i64, String)> {
        let (_id, term) = self.get_terminal(params)?;
        let st = term.state.lock().unwrap_or_else(|e| e.into_inner());
        let (output, truncated) = st.output.snapshot();
        let mut resp = json!({
            "output": output,
            "truncated": truncated,
        });
        if let Some(ref exit) = st.exit_status {
            resp["exitStatus"] = exit.to_json();
        }
        Ok(resp)
    }

    /// Handles `terminal/wait_for_exit` asynchronously off the caller's `read_loop`
    /// thread so concurrent `terminal/output`, `terminal/kill`, or `fs/*` requests
    /// never deadlock while waiting for a long-running command.
    pub(in crate::acp) fn wait_for_exit_async(
        &self,
        client: &LocalClient,
        request_id: Value,
        params: Option<&Value>,
    ) {
        let term = match self.get_terminal(params) {
            Ok((_id, t)) => t,
            Err((code, msg)) => {
                let _ = client.send_json(&json!({
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "error": { "code": code, "message": msg },
                }));
                return;
            }
        };

        // Fast path: already exited.
        {
            let st = term.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref exit) = st.exit_status {
                let _ = client.send_json(&json!({
                    "jsonrpc": "2.0",
                    "id": request_id,
                    "result": exit.to_json(),
                }));
                return;
            }
        }

        // Slow path: clone the writer sender (does not retain `LocalClient`)
        // and block on the `Condvar` in a dedicated waiter thread.
        let writer_tx: Option<std_mpsc::Sender<String>> = client
            .writer
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(writer_tx) = writer_tx else {
            return;
        };
        thread::spawn(move || {
            let mut st = term.state.lock().unwrap_or_else(|e| e.into_inner());
            while st.exit_status.is_none() && !st.released {
                st = term.cvar.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            let result = st
                .exit_status
                .as_ref()
                .map(TerminalExitStatus::to_json)
                .unwrap_or_else(|| json!({ "exitCode": Value::Null, "signal": "SIGKILL" }));
            drop(st);
            let reply = json!({
                "jsonrpc": "2.0",
                "id": request_id,
                "result": result,
            });
            if let Ok(line) = serde_json::to_string(&reply) {
                let _ = writer_tx.send(line);
            }
        });
    }

    pub(in crate::acp) fn kill(&self, params: Option<&Value>) -> Result<Value, (i64, String)> {
        let (_id, term) = self.get_terminal(params)?;
        term.kill_process_group();
        Ok(json!({}))
    }

    pub(in crate::acp) fn release(&self, params: Option<&Value>) -> Result<Value, (i64, String)> {
        let term_id = params
            .and_then(|p| p.get("terminalId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or((-32602, "Missing string `terminalId` parameter".to_owned()))?;
        let removed = self
            .terminals
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(term_id);
        if let Some(term) = removed {
            {
                let mut st = term.state.lock().unwrap_or_else(|e| e.into_inner());
                st.released = true;
                term.cvar.notify_all();
            }
            term.kill_process_group();
        }
        Ok(json!({}))
    }

    pub(in crate::acp) fn kill_all(&self) {
        let all: Vec<Arc<ManagedTerminal>> = {
            let mut map = self.terminals.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().map(|(_, t)| t).collect()
        };
        for term in all {
            {
                let mut st = term.state.lock().unwrap_or_else(|e| e.into_inner());
                st.released = true;
                term.cvar.notify_all();
            }
            term.kill_process_group();
        }
    }
}

impl Drop for TerminalManager {
    fn drop(&mut self) {
        self.kill_all();
    }
}
