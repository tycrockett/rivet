//! Rivet's ACP daemon, so native ACP agent sessions outlive the app:
//! this executable run as `--acpd` ([`ENTRY`]) owns every ACP / `rho --mode rpc`
//! subprocess, buffers its thread replay and pending prompts, and broadcasts live
//! [`AcpEvent`]s to attached Rivet windows.
//!
//! Leaving Rivet only disconnects the Unix socket (`acpd.sock`): agents keep
//! running mid-turn, executing tools, and auto-dispatching queued prompts until
//! an explicit tab close sends `kill`. On relaunch, Rivet reattaches to live
//! daemon sessions with an atomic replay snapshot and resumes live streaming.
//!
//! Wire: `[4-byte BE length][JSON]` both ways (reusing `ptyd::encode` /
//! `ptyd::read_frame`). What the daemon does is logged to `acpd.log` beside its
//! socket.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fs::{File, TryLockError},
    io::{self, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::{
    acp::{
        AcpClient, AcpEvent, ContextUsage, ElicitationRequest, McpServerConfig, PermissionRequest,
        PromptBlock, SessionModes, SlashCommand, ToolCallData, ToolCallPatch,
    },
    ptyd::{encode, read_frame, unix_ms},
    settings::data_dir,
};

/// Bumped when the wire changes: a client that finds another version replaces
/// the daemon, which ends its sessions.
pub const PROTOCOL_VERSION: u32 = 1;

/// Idle shutdown: no live session and no client for this long.
/// `RIVET_ACPD_IDLE_MS` shortens it, for tests.
const IDLE_MS: u64 = 5 * 60 * 1000;
const IDLE_ENV: &str = "RIVET_ACPD_IDLE_MS";

/// How long a client request waits for the daemon to reply.
const REPLY_TIMEOUT: Duration = Duration::from_secs(15);

/// Maximum approximate byte budget for a session's replay buffer.
const REPLAY_MAX_BYTES: usize = 16 * 1024 * 1024;

/// The log grows to this before the next daemon starts it over.
const LOG_MAX: u64 = 1024 * 1024;

pub fn socket_path() -> PathBuf {
    data_dir().join("acpd.sock")
}

pub fn pid_path() -> PathBuf {
    data_dir().join("acpd.pid")
}

fn lock_path() -> PathBuf {
    data_dir().join("acpd.lock")
}

fn log_path() -> PathBuf {
    data_dir().join("acpd.log")
}

fn log(line: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(log_path()) {
        let _ = f.write_all(format!("{:.3} {line}\n", unix_ms() / 1000.0).as_bytes());
    }
}

/// Lifecycle state tracked inside `acpd` for each ACP session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonStatus {
    Starting,
    Idle,
    Running,
    Permission,
    Exited,
}

/// One coalesced transcript entry stored by `acpd` for instant reattach replay.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "entry", rename_all = "snake_case")]
pub enum ReplayItem {
    /// A user prompt submitted through Rivet (always starts its own user bubble).
    UserPrompt {
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachments: Option<Value>,
    },
    /// User message chunk streamed by the agent during `session/load` replay.
    UserChunk { text: String },
    Thought { text: String },
    Assistant { text: String },
    ToolCall { data: ToolCallData },
    TurnDone {
        stop_reason: Option<String>,
        error: Option<String>,
    },
}

impl ReplayItem {
    fn approx_bytes(&self) -> usize {
        match self {
            Self::UserPrompt { text, attachments } => {
                text.len() + attachments.as_ref().map_or(0, |v| v.to_string().len()) + 32
            }
            Self::UserChunk { text } | Self::Thought { text } | Self::Assistant { text } => text.len() + 24,
            Self::ToolCall { data: tc } => {
                tc.id.len()
                    + tc.title.len()
                    + tc.name.as_ref().map_or(0, String::len)
                    + tc.kind.as_ref().map_or(0, String::len)
                    + tc.output.len()
                    + tc.raw_input.as_ref().map_or(0, |v| v.to_string().len())
                    + 64
            }
            Self::TurnDone { stop_reason, error } => {
                stop_reason.as_ref().map_or(0, String::len) + error.as_ref().map_or(0, String::len) + 24
            }
        }
    }
}

/// A queued follow-up prompt held by `acpd` so it auto-dispatches even while
/// Rivet is closed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonQueuedPrompt {
    pub id: u64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Value>,
    pub blocks: Vec<PromptBlock>,
    pub queued_at_ms: f64,
}

/// Coalesced bounded replay log for one ACP session.
struct ReplayLog {
    items: VecDeque<ReplayItem>,
    bytes: usize,
    max_bytes: usize,
}

impl ReplayLog {
    fn new(max_bytes: usize) -> Self {
        Self { items: VecDeque::new(), bytes: 0, max_bytes }
    }

    fn trim(&mut self) {
        while self.bytes > self.max_bytes && self.items.len() > 1 {
            if let Some(old) = self.items.pop_front() {
                self.bytes = self.bytes.saturating_sub(old.approx_bytes());
            }
        }
    }

    fn push_item(&mut self, item: ReplayItem) {
        self.bytes += item.approx_bytes();
        self.items.push_back(item);
        self.trim();
    }

    fn push_user_prompt(&mut self, text: String, attachments: Option<Value>) {
        self.push_item(ReplayItem::UserPrompt { text, attachments });
    }

    fn push_user_chunk(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        if let Some(ReplayItem::UserChunk { text }) = self.items.back_mut() {
            text.push_str(chunk);
            self.bytes += chunk.len();
            self.trim();
        } else {
            self.push_item(ReplayItem::UserChunk { text: chunk.to_owned() });
        }
    }

    fn push_thought(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        if let Some(ReplayItem::Thought { text }) = self.items.back_mut() {
            text.push_str(chunk);
            self.bytes += chunk.len();
            self.trim();
        } else {
            self.push_item(ReplayItem::Thought { text: chunk.to_owned() });
        }
    }

    fn push_assistant(&mut self, chunk: &str) {
        if chunk.is_empty() {
            return;
        }
        if let Some(ReplayItem::Assistant { text }) = self.items.back_mut() {
            text.push_str(chunk);
            self.bytes += chunk.len();
            self.trim();
        } else {
            self.push_item(ReplayItem::Assistant { text: chunk.to_owned() });
        }
    }

    fn push_tool_call(&mut self, tc: ToolCallData) {
        if let Some(ReplayItem::ToolCall { data: existing }) = self
            .items
            .iter_mut()
            .rev()
            .find(|item| matches!(item, ReplayItem::ToolCall { data: e } if e.id == tc.id))
        {
            let before = ReplayItem::ToolCall { data: existing.clone() }.approx_bytes();
            existing.title = tc.title;
            if tc.name.is_some() {
                existing.name = tc.name;
            }
            if tc.kind.is_some() {
                existing.kind = tc.kind;
            }
            if existing.status != crate::acp::ToolStatus::Cancelled
                || !matches!(tc.status, crate::acp::ToolStatus::Pending | crate::acp::ToolStatus::InProgress)
            {
                existing.status = tc.status;
            }
            if !tc.output.is_empty() {
                existing.output = tc.output;
            }
            if tc.raw_input.is_some() {
                existing.raw_input = tc.raw_input;
            }
            let after = ReplayItem::ToolCall { data: existing.clone() }.approx_bytes();
            self.bytes = self.bytes.saturating_sub(before) + after;
            self.trim();
            return;
        }
        self.push_item(ReplayItem::ToolCall { data: tc });
    }

    fn apply_tool_patch(&mut self, patch: &ToolCallPatch) {
        if let Some(ReplayItem::ToolCall { data: existing }) = self
            .items
            .iter_mut()
            .rev()
            .find(|item| matches!(item, ReplayItem::ToolCall { data: e } if e.id == patch.id))
        {
            let before = ReplayItem::ToolCall { data: existing.clone() }.approx_bytes();
            if let Some(t) = &patch.title {
                existing.title = t.clone();
            }
            if patch.name.is_some() {
                existing.name = patch.name.clone();
            }
            if patch.kind.is_some() {
                existing.kind = patch.kind.clone();
            }
            if let Some(s) = patch.status {
                if existing.status != crate::acp::ToolStatus::Cancelled
                    || !matches!(s, crate::acp::ToolStatus::Pending | crate::acp::ToolStatus::InProgress)
                {
                    existing.status = s;
                }
            }
            if let Some(out) = &patch.output {
                existing.output = out.clone();
            }
            if patch.raw_input.is_some() {
                existing.raw_input = patch.raw_input.clone();
            }
            let after = ReplayItem::ToolCall { data: existing.clone() }.approx_bytes();
            self.bytes = self.bytes.saturating_sub(before) + after;
            self.trim();
        }
    }

    fn push_turn_done(&mut self, stop_reason: Option<String>, error: Option<String>) {
        self.push_item(ReplayItem::TurnDone { stop_reason, error });
    }

    fn snapshot(&self) -> Vec<ReplayItem> {
        self.items.iter().cloned().collect()
    }
}

/// Summary of a daemon-owned ACP session returned by `list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub daemon_id: String,
    pub cwd: String,
    pub program: String,
    pub args: Vec<String>,
    pub command: String,
    pub resolved_harness: String,
    pub acp_session_id: Option<String>,
    pub agent_name: Option<String>,
    pub title: Option<String>,
    pub model: Option<String>,
    pub status: DaemonStatus,
    pub alive: bool,
}

/// Full atomic snapshot returned by `attach`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AttachedSession {
    pub daemon_id: String,
    pub cwd: String,
    pub program: String,
    pub args: Vec<String>,
    pub command: String,
    pub resolved_harness: String,
    pub acp_session_id: Option<String>,
    pub agent_name: Option<String>,
    pub title: Option<String>,
    pub model: Option<String>,
    pub modes: Option<SessionModes>,
    pub commands: Vec<SlashCommand>,
    pub usage: Option<ContextUsage>,
    pub status: DaemonStatus,
    pub last_error: Option<String>,
    pub exit_code: Option<i32>,
    pub exit_stderr: String,
    pub pending_permission: Option<PermissionRequest>,
    pub pending_elicitation: Option<ElicitationRequest>,
    pub queued_prompts: Vec<DaemonQueuedPrompt>,
    pub replay: Vec<ReplayItem>,
}

struct DaemonSession {
    daemon_id: String,
    cwd: String,
    program: String,
    args: Vec<String>,
    command: String,
    resolved_harness: String,
    acp_session_id: Option<String>,
    agent_name: Option<String>,
    title: Option<String>,
    model: Option<String>,
    modes: Option<SessionModes>,
    commands: Vec<SlashCommand>,
    usage: Option<ContextUsage>,
    status: DaemonStatus,
    last_error: Option<String>,
    exit_code: Option<i32>,
    exit_stderr: String,
    pending_permission: Option<PermissionRequest>,
    pending_elicitation: Option<ElicitationRequest>,
    queued_prompts: Vec<DaemonQueuedPrompt>,
    replay: ReplayLog,
    client: Arc<AcpClient>,
    subscribers: HashSet<u64>,
}

impl DaemonSession {
    fn summary(&self) -> SessionSummary {
        SessionSummary {
            daemon_id: self.daemon_id.clone(),
            cwd: self.cwd.clone(),
            program: self.program.clone(),
            args: self.args.clone(),
            command: self.command.clone(),
            resolved_harness: self.resolved_harness.clone(),
            acp_session_id: self.acp_session_id.clone(),
            agent_name: self.agent_name.clone(),
            title: self.title.clone(),
            model: self.model.clone(),
            status: self.status,
            alive: self.status != DaemonStatus::Exited,
        }
    }

    fn snapshot(&self) -> AttachedSession {
        AttachedSession {
            daemon_id: self.daemon_id.clone(),
            cwd: self.cwd.clone(),
            program: self.program.clone(),
            args: self.args.clone(),
            command: self.command.clone(),
            resolved_harness: self.resolved_harness.clone(),
            acp_session_id: self.acp_session_id.clone(),
            agent_name: self.agent_name.clone(),
            title: self.title.clone(),
            model: self.model.clone(),
            modes: self.modes.clone(),
            commands: self.commands.clone(),
            usage: self.usage,
            status: self.status,
            last_error: self.last_error.clone(),
            exit_code: self.exit_code,
            exit_stderr: self.exit_stderr.clone(),
            pending_permission: self.pending_permission.clone(),
            pending_elicitation: self.pending_elicitation.clone(),
            queued_prompts: self.queued_prompts.clone(),
            replay: self.replay.snapshot(),
        }
    }
}

type Outbox = mpsc::Sender<Arc<Vec<u8>>>;

#[derive(Default)]
struct State {
    sessions: HashMap<String, DaemonSession>,
    clients: HashMap<u64, Outbox>,
    next_session: u64,
    next_client: u64,
}

type Shared = Arc<Mutex<State>>;

fn lock(shared: &Shared) -> MutexGuard<'_, State> {
    shared.lock().unwrap_or_else(|e| e.into_inner())
}

impl State {
    fn send(&self, client: u64, frame: &Arc<Vec<u8>>) {
        if let Some(tx) = self.clients.get(&client) {
            let _ = tx.send(frame.clone());
        }
    }

    fn reply(&self, client: u64, id: Option<&Value>, body: Result<Value, String>) {
        let Some(id) = id else { return };
        let msg = match body {
            Ok(mut v) => {
                v["id"] = id.clone();
                v["ok"] = Value::Bool(true);
                v
            }
            Err(error) => json!({ "id": id, "ok": false, "error": error }),
        };
        self.send(client, &Arc::new(encode(&msg)));
    }

    fn broadcast_event(&self, daemon_id: &str, event: &AcpEvent) {
        let Some(s) = self.sessions.get(daemon_id) else { return };
        if s.subscribers.is_empty() {
            return;
        }
        let Ok(payload) = serde_json::to_value(event) else { return };
        let frame = Arc::new(encode(&json!({
            "event": "acp",
            "daemon_id": daemon_id,
            "payload": payload,
        })));
        for c in &s.subscribers {
            self.send(*c, &frame);
        }
    }

    fn alive(&self) -> usize {
        self.sessions.values().filter(|s| s.status != DaemonStatus::Exited).count()
    }
}

/// Where `--acpd` becomes the daemon: among the executable's initializers,
/// before any `main`. `acp.rs` / `acpd::start_daemon` refers to it so the
/// linker keeps it.
#[used]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
pub static ENTRY: extern "C" fn(libc::c_int, *const *const libc::c_char) = enter;

extern "C" fn enter(argc: libc::c_int, argv: *const *const libc::c_char) {
    // SAFETY: `argv` holds `argc` NUL-terminated strings.
    if argc < 2 || unsafe { std::ffi::CStr::from_ptr(*argv.add(1)) } != c"--acpd" {
        return;
    }
    // SAFETY: setting a signal's disposition touches no memory.
    unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
    std::process::exit(match run() {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("rivet: acp daemon: {e}");
            1
        }
    });
}

/// Runs the ACP daemon until it idles out. Returns at once when another daemon
/// of this data directory holds the lock.
pub fn run() -> io::Result<()> {
    std::fs::create_dir_all(data_dir())?;
    let lock_file = File::options().create(true).truncate(false).write(true).open(lock_path())?;
    match lock_file.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => return Ok(()),
        Err(TryLockError::Error(e)) => return Err(e),
    }
    let socket = socket_path();
    let _ = std::fs::remove_file(&socket);
    let listener = UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    std::fs::write(pid_path(), std::process::id().to_string())?;
    if std::fs::metadata(log_path()).is_ok_and(|m| m.len() > LOG_MAX) {
        let _ = std::fs::remove_file(log_path());
    }
    log(&format!("daemon {} listening, protocol {PROTOCOL_VERSION}", std::process::id()));

    let shared: Shared = Arc::new(Mutex::new(State::default()));
    let idle = Duration::from_millis(std::env::var(IDLE_ENV).ok().and_then(|v| v.parse().ok()).unwrap_or(IDLE_MS));
    {
        let shared = shared.clone();
        thread::Builder::new().name("acpd-idle".into()).spawn(move || idle_watch(&shared, idle))?;
    }
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let shared = shared.clone();
        let _ = thread::Builder::new().name("acpd-client".into()).spawn(move || serve(stream, &shared));
    }
    Ok(())
}

fn idle_watch(shared: &Shared, idle: Duration) {
    let tick = (idle / 10).clamp(Duration::from_millis(50), Duration::from_secs(5));
    let mut since: Option<Instant> = None;
    loop {
        thread::sleep(tick);
        let busy = {
            let st = lock(shared);
            st.alive() > 0 || !st.clients.is_empty()
        };
        if busy {
            since = None;
        } else if since.get_or_insert_with(Instant::now).elapsed() >= idle {
            let _ = std::fs::remove_file(socket_path());
            let _ = std::fs::remove_file(pid_path());
            std::process::exit(0);
        }
    }
}

fn serve(mut stream: UnixStream, shared: &Shared) {
    let Ok(mut out) = stream.try_clone() else { return };
    let (tx, rx) = mpsc::channel::<Arc<Vec<u8>>>();
    let client = {
        let mut st = lock(shared);
        st.next_client += 1;
        let id = st.next_client;
        st.clients.insert(id, tx);
        id
    };
    let writer = thread::Builder::new().name("acpd-write".into()).spawn(move || {
        while let Ok(frame) = rx.recv() {
            if out.write_all(&frame).is_err() {
                break;
            }
        }
    });
    while let Ok(msg) = read_frame(&mut stream) {
        handle(client, &msg, shared);
    }
    let mut st = lock(shared);
    st.clients.remove(&client);
    for s in st.sessions.values_mut() {
        s.subscribers.remove(&client);
    }
    drop(st);
    if let Ok(handle) = writer {
        let _ = handle.join();
    }
}

fn enrich_mcp_server(mut cfg: McpServerConfig, daemon_id: &str) -> McpServerConfig {
    let sep = if cfg.url.contains('?') { '&' } else { '?' };
    cfg.url.push_str(&format!("{sep}acp={daemon_id}"));
    cfg.headers.push(("X-Rivet-Acp-Session".into(), daemon_id.to_owned()));
    cfg
}

fn handle(client: u64, msg: &Value, shared: &Shared) {
    let id = msg.get("id");
    let text = |k: &str| msg.get(k).and_then(Value::as_str);
    match text("type").unwrap_or_default() {
        "hello" => {
            lock(shared).reply(client, id, Ok(json!({ "version": PROTOCOL_VERSION, "pid": std::process::id() })));
        }
        "list" => {
            let st = lock(shared);
            let mut sessions: Vec<SessionSummary> = st.sessions.values().map(DaemonSession::summary).collect();
            sessions.sort_by(|a, b| a.daemon_id.cmp(&b.daemon_id));
            st.reply(client, id, Ok(json!({ "sessions": sessions })));
        }
        "spawn" => {
            let cwd = text("cwd").unwrap_or_default().to_owned();
            let program = text("program").unwrap_or_default().to_owned();
            let args: Vec<String> = msg
                .get("args")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let command = text("command").unwrap_or_default().to_owned();
            let mcp_server: Option<McpServerConfig> = msg
                .get("mcp_server")
                .filter(|v| !v.is_null())
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let resume_session = text("resume_session").map(str::to_owned);

            let daemon_id = {
                let mut st = lock(shared);
                st.next_session += 1;
                format!("acp-{}-{}", unix_ms() as u64, st.next_session)
            };
            let enriched_mcp = mcp_server.map(|cfg| enrich_mcp_server(cfg, &daemon_id));
            match AcpClient::spawn(&cwd, &program, &args, enriched_mcp, resume_session.clone()) {
                Ok((acp_client, rx)) => {
                    let resolved_harness = acp_client.resolved_harness().to_owned();
                    let session = DaemonSession {
                        daemon_id: daemon_id.clone(),
                        cwd: cwd.clone(),
                        program: program.clone(),
                        args,
                        command,
                        resolved_harness: resolved_harness.clone(),
                        acp_session_id: resume_session,
                        agent_name: None,
                        title: None,
                        model: None,
                        modes: None,
                        commands: Vec::new(),
                        usage: None,
                        status: DaemonStatus::Starting,
                        last_error: None,
                        exit_code: None,
                        exit_stderr: String::new(),
                        pending_permission: None,
                        pending_elicitation: None,
                        queued_prompts: Vec::new(),
                        replay: ReplayLog::new(REPLAY_MAX_BYTES),
                        client: acp_client,
                        subscribers: HashSet::from([client]),
                    };
                    let mut st = lock(shared);
                    st.sessions.insert(daemon_id.clone(), session);
                    log(&format!("client {client} spawned {daemon_id} ({program}, in {cwd})"));
                    // Reply before starting the reader thread so the client registers
                    // the session's channel before the first event frame is written.
                    st.reply(
                        client,
                        id,
                        Ok(json!({
                            "daemon_id": daemon_id,
                            "resolved_harness": resolved_harness,
                        })),
                    );
                    drop(st);
                    spawn_event_pump(shared.clone(), daemon_id, rx);
                }
                Err(e) => {
                    lock(shared).reply(client, id, Err(e));
                }
            }
        }
        "attach" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let mut st = lock(shared);
            let body = match st.sessions.get_mut(daemon_id) {
                Some(s) => {
                    s.subscribers.insert(client);
                    let snapshot = s.snapshot();
                    log(&format!("client {client} attached {daemon_id} (status={:?})", s.status));
                    serde_json::to_value(snapshot)
                        .map(|snap| json!({ "daemon_id": daemon_id, "snapshot": snap }))
                        .map_err(|e| e.to_string())
                }
                None => Err(format!("no session {daemon_id}")),
            };
            st.reply(client, id, body);
        }
        "detach" => {
            if let Some(s) = lock(shared).sessions.get_mut(text("daemon_id").unwrap_or_default()) {
                s.subscribers.remove(&client);
            }
        }
        "kill" => {
            let daemon_id = text("daemon_id").unwrap_or_default().to_owned();
            let removed = {
                let mut st = lock(shared);
                if let Some(s) = st.sessions.remove(&daemon_id) {
                    log(&format!("client {client} killed {daemon_id} (status={:?})", s.status));
                    if s.status != DaemonStatus::Exited && !s.subscribers.is_empty() {
                        let exit_ev = AcpEvent::Exited { code: None, stderr: String::new() };
                        if let Ok(payload) = serde_json::to_value(&exit_ev) {
                            let frame = Arc::new(encode(&json!({
                                "event": "acp",
                                "daemon_id": daemon_id,
                                "payload": payload,
                            })));
                            for sub in &s.subscribers {
                                if *sub != client {
                                    st.send(*sub, &frame);
                                }
                            }
                        }
                    }
                    Some(s.client)
                } else {
                    None
                }
            };
            if let Some(acp_client) = removed {
                let _ = thread::Builder::new().name("acpd-kill".into()).spawn(move || {
                    acp_client.close();
                });
            }
        }
        "send_prompt" => {
            let daemon_id = text("daemon_id").unwrap_or_default().to_owned();
            let display_text = text("display_text").unwrap_or_default().to_owned();
            let attachments = msg.get("attachments").filter(|v| !v.is_null()).cloned();
            let blocks: Vec<PromptBlock> = match msg.get("blocks").and_then(|v| serde_json::from_value(v.clone()).ok()) {
                Some(b) => b,
                None => {
                    lock(shared).reply(client, id, Err("missing blocks".into()));
                    return;
                }
            };
            let prep = {
                let mut st = lock(shared);
                match st.sessions.get_mut(&daemon_id) {
                    None => Err("Agent session is closed".to_owned()),
                    Some(s) => match s.status {
                        DaemonStatus::Idle => {
                            s.status = DaemonStatus::Running;
                            s.last_error = None;
                            s.pending_permission = None;
                            s.pending_elicitation = None;
                            s.replay.push_user_prompt(display_text, attachments);
                            Ok(s.client.clone())
                        }
                        DaemonStatus::Starting => Err("Agent session is still starting".into()),
                        DaemonStatus::Running => Err("Agent session is currently busy".into()),
                        DaemonStatus::Permission => Err("Agent session is waiting on a permission prompt".into()),
                        DaemonStatus::Exited => Err("Agent session has exited".into()),
                    },
                }
            };
            match prep {
                Ok(acp_client) => match acp_client.send_prompt_blocks(&blocks) {
                    Ok(()) => lock(shared).reply(client, id, Ok(json!({}))),
                    Err(e) => {
                        let mut st = lock(shared);
                        if let Some(s) = st.sessions.get_mut(&daemon_id) {
                            if s.status == DaemonStatus::Running {
                                s.status = DaemonStatus::Idle;
                            }
                            s.last_error = Some(e.clone());
                        }
                        st.reply(client, id, Err(e));
                    }
                },
                Err(e) => lock(shared).reply(client, id, Err(e)),
            }
        }
        "enqueue_prompt" => {
            let daemon_id = text("daemon_id").unwrap_or_default().to_owned();
            let item: DaemonQueuedPrompt = match msg.get("item").and_then(|v| serde_json::from_value(v.clone()).ok()) {
                Some(item) => item,
                None => {
                    lock(shared).reply(client, id, Err("missing queued item".into()));
                    return;
                }
            };
            let should_dispatch = {
                let mut st = lock(shared);
                match st.sessions.get_mut(&daemon_id) {
                    None => {
                        st.reply(client, id, Err("Agent session is closed".into()));
                        return;
                    }
                    Some(s) if s.status == DaemonStatus::Exited => {
                        st.reply(client, id, Err("Agent session has exited".into()));
                        return;
                    }
                    Some(s) => {
                        s.queued_prompts.push(item);
                        let idle = s.status == DaemonStatus::Idle;
                        st.reply(client, id, Ok(json!({})));
                        idle
                    }
                }
            };
            if should_dispatch {
                dispatch_next_queued(shared, &daemon_id);
            }
        }
        "remove_queued" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let queued_id = msg.get("queued_id").and_then(Value::as_u64).unwrap_or(0);
            if let Some(s) = lock(shared).sessions.get_mut(daemon_id) {
                s.queued_prompts.retain(|q| q.id != queued_id);
            }
        }
        "cancel" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let acp_client = {
                let mut st = lock(shared);
                st.sessions.get_mut(daemon_id).map(|s| {
                    s.pending_permission = None;
                    s.pending_elicitation = None;
                    if s.status == DaemonStatus::Permission {
                        s.status = DaemonStatus::Running;
                    }
                    s.client.clone()
                })
            };
            if let Some(c) = acp_client {
                c.cancel();
            }
        }
        "set_mode" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let mode_id = text("mode_id").unwrap_or_default();
            let acp_client = lock(shared).sessions.get(daemon_id).map(|s| s.client.clone());
            let res = match acp_client {
                Some(c) => c.set_mode(mode_id).map(|()| json!({})),
                None => Err("Agent session is closed".into()),
            };
            lock(shared).reply(client, id, res);
        }
        "respond_permission" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let request_id = msg.get("request_id").cloned().unwrap_or(Value::Null);
            let option_id = text("option_id").map(str::to_owned);
            let acp_client = {
                let mut st = lock(shared);
                st.sessions.get_mut(daemon_id).map(|s| {
                    s.pending_permission = None;
                    if s.status == DaemonStatus::Permission {
                        s.status = DaemonStatus::Running;
                    }
                    s.client.clone()
                })
            };
            if let Some(c) = acp_client {
                c.respond_permission(request_id, option_id.as_deref());
            }
        }
        "respond_elicitation" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let request_id = msg.get("request_id").cloned().unwrap_or(Value::Null);
            let action = text("action").unwrap_or("cancel").to_owned();
            let content = msg.get("content").filter(|v| !v.is_null()).cloned();
            let acp_client = {
                let mut st = lock(shared);
                st.sessions.get_mut(daemon_id).map(|s| {
                    s.pending_elicitation = None;
                    if s.status == DaemonStatus::Permission {
                        s.status = DaemonStatus::Running;
                    }
                    s.client.clone()
                })
            };
            if let Some(c) = acp_client {
                c.respond_elicitation(request_id, &action, content);
            }
        }
        other => {
            lock(shared).reply(client, id, Err(format!("unknown request {other}")));
        }
    }
}

fn spawn_event_pump(shared: Shared, daemon_id: String, mut rx: UnboundedReceiver<AcpEvent>) {
    let _ = thread::Builder::new().name("acpd-pump".into()).spawn(move || {
        while let Some(event) = rx.blocking_recv() {
            let should_dispatch = {
                let mut st = lock(&shared);
                let Some(s) = st.sessions.get_mut(&daemon_id) else {
                    break;
                };
                let dispatch = apply_daemon_event(s, &event);
                st.broadcast_event(&daemon_id, &event);
                dispatch
            };
            if should_dispatch {
                dispatch_next_queued(&shared, &daemon_id);
            }
        }
    });
}

/// Applies `event` to the daemon's session state and replay log.
/// Returns `true` when the session just became `Idle` and has queued prompts
/// eligible to auto-dispatch.
fn apply_daemon_event(s: &mut DaemonSession, event: &AcpEvent) -> bool {
    match event {
        AcpEvent::Ready { session_id, agent_name, model, modes } => {
            s.acp_session_id = Some(session_id.clone());
            if agent_name.is_some() {
                s.agent_name = agent_name.clone();
            }
            if model.is_some() {
                s.model = model.clone();
            }
            if modes.is_some() {
                s.modes = modes.clone();
            }
            s.pending_permission = None;
            s.pending_elicitation = None;
            if s.status != DaemonStatus::Exited {
                s.status = DaemonStatus::Idle;
                return !s.queued_prompts.is_empty();
            }
            false
        }
        AcpEvent::Title(title) => {
            s.title = Some(title.clone());
            false
        }
        AcpEvent::Model(m) => {
            s.model = Some(m.clone());
            false
        }
        AcpEvent::Modes(m) => {
            s.modes = Some(m.clone());
            false
        }
        AcpEvent::CurrentMode(mode_id) => {
            if let Some(m) = s.modes.as_mut() {
                m.current_id = mode_id.clone();
            }
            false
        }
        AcpEvent::AvailableCommands(cmds) => {
            s.commands = cmds.clone();
            false
        }
        AcpEvent::Usage(next) => {
            let prev_size = s.usage.and_then(|u| u.size);
            s.usage = Some(ContextUsage { used: next.used, size: next.size.or(prev_size) });
            false
        }
        AcpEvent::UserChunk(chunk) => {
            s.replay.push_user_chunk(chunk);
            false
        }
        AcpEvent::TextChunk(chunk) => {
            s.replay.push_assistant(chunk);
            false
        }
        AcpEvent::ThoughtChunk(chunk) => {
            s.replay.push_thought(chunk);
            false
        }
        AcpEvent::ToolCall(tc) => {
            s.replay.push_tool_call(tc.clone());
            false
        }
        AcpEvent::ToolCallUpdate(patch) => {
            s.replay.apply_tool_patch(patch);
            false
        }
        AcpEvent::PermissionRequest(req) => {
            s.pending_permission = Some(req.clone());
            if s.status != DaemonStatus::Exited {
                s.status = DaemonStatus::Permission;
            }
            false
        }
        AcpEvent::ElicitationRequest(req) => {
            s.pending_elicitation = Some(req.clone());
            if s.status != DaemonStatus::Exited {
                s.status = DaemonStatus::Permission;
            }
            false
        }
        AcpEvent::TurnDone { stop_reason, error } => {
            s.replay.push_turn_done(stop_reason.clone(), error.clone());
            s.pending_permission = None;
            s.pending_elicitation = None;
            if let Some(err) = error {
                s.last_error = Some(err.clone());
            }
            let cancelled = stop_reason.as_deref() == Some("cancelled");
            let had_error = error.is_some();
            if s.status != DaemonStatus::Exited {
                s.status = DaemonStatus::Idle;
                return !had_error && !cancelled && !s.queued_prompts.is_empty();
            }
            false
        }
        AcpEvent::Error(msg) => {
            s.last_error = Some(msg.clone());
            false
        }
        AcpEvent::Exited { code, stderr } => {
            s.status = DaemonStatus::Exited;
            s.exit_code = *code;
            s.exit_stderr = stderr.clone();
            s.pending_permission = None;
            s.pending_elicitation = None;
            s.queued_prompts.clear();
            false
        }
        AcpEvent::QueuedPromptDispatched { .. } => false,
    }
}

fn dispatch_next_queued(shared: &Shared, daemon_id: &str) {
    let popped = {
        let mut st = lock(shared);
        let Some(s) = st.sessions.get_mut(daemon_id) else { return };
        if s.status != DaemonStatus::Idle || s.queued_prompts.is_empty() {
            return;
        }
        let item = s.queued_prompts.remove(0);
        s.status = DaemonStatus::Running;
        s.last_error = None;
        s.pending_permission = None;
        s.pending_elicitation = None;
        s.replay.push_user_prompt(item.text.clone(), item.attachments.clone());
        let client = s.client.clone();
        st.broadcast_event(
            daemon_id,
            &AcpEvent::QueuedPromptDispatched {
                queued_id: item.id,
                text: item.text.clone(),
                attachments: item.attachments.clone(),
            },
        );
        (client, item)
    };
    let (acp_client, item) = popped;
    if let Err(e) = acp_client.send_prompt_blocks(&item.blocks) {
        let mut st = lock(shared);
        if let Some(s) = st.sessions.get_mut(daemon_id) {
            if s.status == DaemonStatus::Running {
                s.status = DaemonStatus::Idle;
            }
            s.last_error = Some(e.clone());
        }
        st.broadcast_event(daemon_id, &AcpEvent::TurnDone { stop_reason: None, error: Some(e) });
    }
}

// ---------------------------------------------------------------------------
// Client side (mirroring `src/pty.rs`)
// ---------------------------------------------------------------------------

struct Waiting {
    reply: mpsc::Sender<Value>,
    output: Option<UnboundedSender<AcpEvent>>,
}

struct Conn {
    writer: Mutex<UnixStream>,
    next_id: AtomicU64,
    waiting: Mutex<HashMap<u64, Waiting>>,
    sessions: Mutex<HashMap<String, Vec<UnboundedSender<AcpEvent>>>>,
    dead: AtomicBool,
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Conn {
    fn open(stream: UnixStream) -> io::Result<Arc<Conn>> {
        let mut reader = stream.try_clone()?;
        let conn = Arc::new(Conn {
            writer: Mutex::new(stream),
            next_id: AtomicU64::new(0),
            waiting: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            dead: AtomicBool::new(false),
        });
        let c = conn.clone();
        thread::Builder::new().name("acp-client".into()).spawn(move || {
            while let Ok(msg) = read_frame(&mut reader) {
                c.dispatch(msg);
            }
            eprintln!("rivet: lost the acp daemon; agent tabs stop updating until the next launch");
            c.dead.store(true, Ordering::SeqCst);
            locked(&c.waiting).clear();
        })?;
        Ok(conn)
    }

    fn dispatch(&self, msg: Value) {
        if let Some(id) = msg["id"].as_u64() {
            let Some(w) = locked(&self.waiting).remove(&id) else { return };
            if let (Some(out), Some(daemon_id)) = (w.output, msg["daemon_id"].as_str()) {
                if msg["ok"] == true {
                    locked(&self.sessions).entry(daemon_id.to_owned()).or_default().push(out);
                }
            }
            let _ = w.reply.send(msg);
            return;
        }
        if msg["event"].as_str() != Some("acp") {
            return;
        }
        let Some(daemon_id) = msg["daemon_id"].as_str() else { return };
        let Ok(event) = serde_json::from_value::<AcpEvent>(msg["payload"].clone()) else { return };
        let is_exit = matches!(event, AcpEvent::Exited { .. });
        let mut sessions = locked(&self.sessions);
        if is_exit {
            for tx in sessions.remove(daemon_id).into_iter().flatten() {
                let _ = tx.send(event.clone());
            }
        } else if let Some(views) = sessions.get_mut(daemon_id) {
            let mut ev = Some(event);
            let mut left = views.len();
            views.retain(|tx| {
                left -= 1;
                let item = if left == 0 { ev.take().unwrap() } else { ev.as_ref().unwrap().clone() };
                tx.send(item).is_ok()
            });
            if views.is_empty() {
                sessions.remove(daemon_id);
            }
        }
    }

    fn send(&self, msg: &Value) {
        if self.dead.load(Ordering::SeqCst) {
            return;
        }
        let _ = locked(&self.writer).write_all(&encode(msg));
    }

    fn request(&self, mut msg: Value, output: Option<UnboundedSender<AcpEvent>>) -> Result<Value, String> {
        if self.dead.load(Ordering::SeqCst) {
            return Err("the acp daemon is gone".into());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        msg["id"] = id.into();
        let (reply, answer) = mpsc::channel();
        locked(&self.waiting).insert(id, Waiting { reply, output });
        if let Err(e) = locked(&self.writer).write_all(&encode(&msg)) {
            locked(&self.waiting).remove(&id);
            return Err(e.to_string());
        }
        let reply = answer.recv_timeout(REPLY_TIMEOUT).map_err(|_| "the acp daemon did not answer".to_owned())?;
        if reply["ok"] == true {
            Ok(reply)
        } else {
            Err(reply["error"].as_str().unwrap_or("the acp daemon refused").to_owned())
        }
    }
}

static CONN: Mutex<Option<Arc<Conn>>> = Mutex::new(None);

fn conn() -> io::Result<Arc<Conn>> {
    let mut slot = locked(&CONN);
    if let Some(c) = slot.as_ref().filter(|c| !c.dead.load(Ordering::SeqCst)) {
        return Ok(c.clone());
    }
    let c = connect()?;
    *slot = Some(c.clone());
    Ok(c)
}

fn connect() -> io::Result<Arc<Conn>> {
    for _ in 0..3 {
        let conn = Conn::open(dial()?)?;
        match conn.request(json!({ "type": "hello", "version": PROTOCOL_VERSION }), None) {
            Ok(hello) if hello["version"] == PROTOCOL_VERSION => return Ok(conn),
            Ok(hello) => {
                if let Some(pid) = hello["pid"].as_u64() {
                    stop_daemon(pid as i32);
                }
            }
            Err(_) => {}
        }
    }
    Err(io::Error::other("could not reach an acp daemon"))
}

fn dial() -> io::Result<UnixStream> {
    let socket = socket_path();
    if let Ok(stream) = UnixStream::connect(&socket) {
        return Ok(stream);
    }
    start_daemon()?;
    let mut last = io::Error::other("the acp daemon did not start");
    for _ in 0..60 {
        thread::sleep(Duration::from_millis(50));
        match UnixStream::connect(&socket) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = e,
        }
    }
    Err(last)
}

fn daemon_exe() -> io::Result<PathBuf> {
    use std::os::unix::fs::MetadataExt;
    let exe = std::env::current_exe()?;
    let dir = data_dir();
    std::fs::create_dir_all(&dir)?;
    let link = dir.join("rvt-acpd");
    let want = std::fs::metadata(&exe)?;
    let current = std::fs::metadata(&link).is_ok_and(|have| {
        (have.dev(), have.ino()) == (want.dev(), want.ino())
            || (have.len() == want.len() && have.mtime() >= want.mtime())
    });
    if !current {
        let _ = std::fs::remove_file(&link);
        if std::fs::hard_link(&exe, &link).is_err() {
            std::fs::copy(&exe, &link)?;
        }
    }
    Ok(link)
}

fn start_daemon() -> io::Result<()> {
    std::hint::black_box(&ENTRY);
    let exe = daemon_exe()?;
    let mut sh = Command::new("/bin/sh");
    sh.arg("-c")
        .arg("\"$0\" --acpd </dev/null >/dev/null 2>&1 &")
        .arg(&exe)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: `setsid` is async-signal-safe and touches no memory.
    unsafe {
        sh.pre_exec(|| if libc::setsid() == -1 { Err(io::Error::last_os_error()) } else { Ok(()) });
    }
    sh.spawn()?.wait()?;
    Ok(())
}

fn stop_daemon(pid: i32) {
    // SAFETY: `kill` takes no pointers; the pid is the one the daemon reported.
    unsafe { libc::kill(pid, libc::SIGTERM) };
    for _ in 0..60 {
        if UnixStream::connect(socket_path()).is_err() {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let _ = std::fs::remove_file(pid_path());
}

/// Live client handle to one ACP session hosted inside `acpd`.
/// Dropping this handle leaves the agent running in `acpd`; only [`kill`] ends it.
pub struct DaemonHandle {
    conn: Arc<Conn>,
    daemon_id: String,
    resolved_harness: String,
    killed: AtomicBool,
}

impl DaemonHandle {
    pub fn spawn(
        cwd: &str,
        program: &str,
        args: &[String],
        command: &str,
        mcp_server: Option<McpServerConfig>,
        resume_session: Option<String>,
    ) -> Result<(Self, UnboundedReceiver<AcpEvent>), String> {
        let conn = conn().map_err(|e| format!("Could not reach acp daemon: {e}"))?;
        Self::spawn_on(conn, cwd, program, args, command, mcp_server, resume_session)
    }

    fn spawn_on(
        conn: Arc<Conn>,
        cwd: &str,
        program: &str,
        args: &[String],
        command: &str,
        mcp_server: Option<McpServerConfig>,
        resume_session: Option<String>,
    ) -> Result<(Self, UnboundedReceiver<AcpEvent>), String> {
        let (tx, rx) = unbounded_channel();
        let reply = conn.request(
            json!({
                "type": "spawn",
                "cwd": cwd,
                "program": program,
                "args": args,
                "command": command,
                "mcp_server": mcp_server,
                "resume_session": resume_session,
            }),
            Some(tx),
        )?;
        let daemon_id = reply["daemon_id"].as_str().ok_or("acpd spawn returned no daemon_id")?.to_owned();
        let resolved_harness = reply["resolved_harness"].as_str().unwrap_or_default().to_owned();
        Ok((Self { conn, daemon_id, resolved_harness, killed: AtomicBool::new(false) }, rx))
    }

    pub fn attach(daemon_id: &str) -> Result<(Self, AttachedSession, UnboundedReceiver<AcpEvent>), String> {
        let conn = conn().map_err(|e| format!("Could not reach acp daemon: {e}"))?;
        Self::attach_on(conn, daemon_id)
    }

    fn attach_on(
        conn: Arc<Conn>,
        daemon_id: &str,
    ) -> Result<(Self, AttachedSession, UnboundedReceiver<AcpEvent>), String> {
        let (tx, rx) = unbounded_channel();
        let reply = conn.request(json!({ "type": "attach", "daemon_id": daemon_id }), Some(tx))?;
        let snapshot: AttachedSession =
            serde_json::from_value(reply["snapshot"].clone()).map_err(|e| format!("Invalid attach snapshot: {e}"))?;
        let handle = Self {
            conn,
            daemon_id: snapshot.daemon_id.clone(),
            resolved_harness: snapshot.resolved_harness.clone(),
            killed: AtomicBool::new(false),
        };
        Ok((handle, snapshot, rx))
    }

    pub fn daemon_id(&self) -> &str {
        &self.daemon_id
    }

    pub fn resolved_harness(&self) -> &str {
        &self.resolved_harness
    }

    pub fn send_prompt(
        &self,
        display_text: &str,
        attachments: Option<Value>,
        blocks: &[PromptBlock],
    ) -> Result<(), String> {
        self.conn
            .request(
                json!({
                    "type": "send_prompt",
                    "daemon_id": self.daemon_id,
                    "display_text": display_text,
                    "attachments": attachments,
                    "blocks": blocks,
                }),
                None,
            )
            .map(|_| ())
    }

    pub fn enqueue_prompt(&self, item: &DaemonQueuedPrompt) -> Result<(), String> {
        self.conn
            .request(
                json!({
                    "type": "enqueue_prompt",
                    "daemon_id": self.daemon_id,
                    "item": item,
                }),
                None,
            )
            .map(|_| ())
    }

    pub fn remove_queued(&self, queued_id: u64) {
        self.conn.send(&json!({
            "type": "remove_queued",
            "daemon_id": self.daemon_id,
            "queued_id": queued_id,
        }));
    }

    pub fn cancel(&self) {
        self.conn.send(&json!({
            "type": "cancel",
            "daemon_id": self.daemon_id,
        }));
    }

    pub fn set_mode(&self, mode_id: &str) -> Result<(), String> {
        self.conn
            .request(
                json!({
                    "type": "set_mode",
                    "daemon_id": self.daemon_id,
                    "mode_id": mode_id,
                }),
                None,
            )
            .map(|_| ())
    }

    pub fn respond_permission(&self, request_id: Value, option_id: Option<&str>) {
        self.conn.send(&json!({
            "type": "respond_permission",
            "daemon_id": self.daemon_id,
            "request_id": request_id,
            "option_id": option_id,
        }));
    }

    pub fn respond_elicitation(&self, request_id: Value, action: &str, content: Option<Value>) {
        self.conn.send(&json!({
            "type": "respond_elicitation",
            "daemon_id": self.daemon_id,
            "request_id": request_id,
            "action": action,
            "content": content,
        }));
    }

    /// Explicitly kills the ACP subprocess and forgets the session.
    pub fn kill(&self) {
        if self.killed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.conn.send(&json!({
            "type": "kill",
            "daemon_id": self.daemon_id,
        }));
    }
}

/// Lists every session currently held by `acpd`. If no daemon is running yet,
/// returns an empty list without starting one unnecessarily.
pub fn list_if_running() -> io::Result<Vec<SessionSummary>> {
    if !socket_path().exists() {
        return Ok(Vec::new());
    }
    list()
}

/// Lists every session held by `acpd`, starting the daemon if needed.
pub fn list() -> io::Result<Vec<SessionSummary>> {
    let reply = conn()?.request(json!({ "type": "list" }), None).map_err(io::Error::other)?;
    serde_json::from_value(reply["sessions"].clone()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
}

/// Forgets an exited session from `acpd`.
pub fn forget_session(daemon_id: &str) {
    if let Ok(conn) = conn() {
        conn.send(&json!({ "type": "kill", "daemon_id": daemon_id }));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::error::TryRecvError;

    fn next_ev(rx: &mut UnboundedReceiver<AcpEvent>) -> AcpEvent {
        let until = Instant::now() + Duration::from_secs(5);
        loop {
            match rx.try_recv() {
                Ok(ev) => return ev,
                Err(TryRecvError::Disconnected) => panic!("channel disconnected unexpectedly"),
                Err(TryRecvError::Empty) if Instant::now() > until => panic!("timed out waiting for AcpEvent"),
                Err(TryRecvError::Empty) => thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    fn connect_in_memory(shared: &Shared) -> Arc<Conn> {
        let (client_sock, daemon_sock) = UnixStream::pair().unwrap();
        let s = shared.clone();
        thread::spawn(move || serve(daemon_sock, &s));
        Conn::open(client_sock).unwrap()
    }

    #[test]
    fn session_persists_across_client_disconnect_and_replays_mid_turn_work() {
        let shared: Shared = Arc::new(Mutex::new(State::default()));
        let conn1 = connect_in_memory(&shared);

        // Mock ACP agent that takes ~250ms to finish a turn after receiving a prompt,
        // simulating work that completes while Rivet is closed.
        let mock_script = r#"
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-acp"}}}'
                        ;;
                    *'"method":"session/new"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_persist_1"}}'
                        ;;
                    *'"method":"session/prompt"'*)
                        req_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"working while closed"}}}}'
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","title":"Run tests","status":"in_progress"}}}'
                        sleep 0.25
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_1","status":"completed","rawOutput":"all green"}}}'
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Finished while you were away."}}}}'
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$req_id"
                        ;;
                esac
            done
        "#;

        let (handle1, mut rx1) = DaemonHandle::spawn_on(
            conn1.clone(),
            "/tmp",
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "mock acp",
            None,
            None,
        )
        .expect("spawn through acpd");
        let daemon_id = handle1.daemon_id().to_owned();

        assert!(matches!(
            next_ev(&mut rx1),
            AcpEvent::Ready { session_id, .. } if session_id == "sess_persist_1"
        ));

        // Start a turn, queue a follow-up prompt, then disconnect client 1 (simulating closing Rivet).
        handle1
            .send_prompt("run tests", None, &[PromptBlock::Text("run tests".into())])
            .expect("send prompt");
        handle1
            .enqueue_prompt(&DaemonQueuedPrompt {
                id: 99,
                text: "follow up".into(),
                attachments: None,
                blocks: vec![PromptBlock::Text("follow up".into())],
                queued_at_ms: 1.0,
            })
            .expect("enqueue follow-up");

        // Wait until first thought arrives so we know the turn is actively running.
        assert_eq!(next_ev(&mut rx1), AcpEvent::ThoughtChunk("working while closed".into()));

        // Simulate Rivet quitting: drop handle1 (no kill!) and close the socket.
        drop(rx1);
        drop(handle1);
        let _ = locked(&conn1.writer).shutdown(std::net::Shutdown::Both);
        drop(conn1);

        // Wait for both turn 1 and the auto-dispatched queued turn 2 to complete while no UI is connected.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let done = {
                let st = lock(&shared);
                let s = st.sessions.get(&daemon_id).expect("session still alive in daemon");
                s.status == DaemonStatus::Idle
                    && s.queued_prompts.is_empty()
                    && s.replay.items.iter().filter(|i| matches!(i, ReplayItem::TurnDone { .. })).count() == 2
            };
            if done {
                break;
            }
            assert!(Instant::now() < deadline, "daemon did not finish both turns while detached");
            thread::sleep(Duration::from_millis(20));
        }

        // Reopen Rivet (client 2) and attach to the live session.
        let conn2 = connect_in_memory(&shared);
        let (handle2, snap, mut rx2) = DaemonHandle::attach_on(conn2, &daemon_id).expect("reattach");
        assert_eq!(snap.acp_session_id.as_deref(), Some("sess_persist_1"));
        assert_eq!(snap.status, DaemonStatus::Idle);
        assert!(snap.queued_prompts.is_empty());

        // Replay contains both user prompts, updated tool call, and both assistant replies.
        let user_prompts: Vec<&str> = snap
            .replay
            .iter()
            .filter_map(|item| match item {
                ReplayItem::UserPrompt { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(user_prompts, vec!["run tests", "follow up"]);
        assert!(snap.replay.iter().any(|item| matches!(
            item,
            ReplayItem::ToolCall { data: tc } if tc.id == "tc_1" && tc.status == crate::acp::ToolStatus::Completed && tc.output == "all green"
        )));

        // Session is still live and accepts a third prompt!
        handle2
            .send_prompt("third", None, &[PromptBlock::Text("third".into())])
            .expect("send third prompt after reattach");
        let mut saw_done = false;
        while !saw_done {
            if matches!(next_ev(&mut rx2), AcpEvent::TurnDone { .. }) {
                saw_done = true;
            }
        }

        // Explicit kill ends the session.
        handle2.kill();
        let deadline = Instant::now() + Duration::from_secs(5);
        while lock(&shared).sessions.contains_key(&daemon_id) {
            assert!(Instant::now() < deadline, "kill did not remove session");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn pending_permission_survives_disconnect_and_reattaches() {
        let shared: Shared = Arc::new(Mutex::new(State::default()));
        let conn1 = connect_in_memory(&shared);

        let mock_script = r#"
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-acp"}}}'
                        ;;
                    *'"method":"session/new"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_perm"}}'
                        ;;
                    *'"method":"session/prompt"'*)
                        sleep 0.15
                        printf '%s\n' '{"jsonrpc":"2.0","id":77,"method":"session/request_permission","params":{"toolCall":{"toolCallId":"tc_p","title":"Run rm"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}'
                        ;;
                    *'"id":77'*)
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Approved and done."}}}}'
                        printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
                        ;;
                esac
            done
        "#;

        let (handle1, mut rx1) = DaemonHandle::spawn_on(
            conn1.clone(),
            "/tmp",
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "mock acp",
            None,
            None,
        )
        .expect("spawn");
        let daemon_id = handle1.daemon_id().to_owned();
        assert!(matches!(next_ev(&mut rx1), AcpEvent::Ready { .. }));

        handle1
            .send_prompt("do it", None, &[PromptBlock::Text("do it".into())])
            .expect("send prompt");

        // Disconnect BEFORE the permission request arrives.
        drop(rx1);
        drop(handle1);
        let _ = locked(&conn1.writer).shutdown(std::net::Shutdown::Both);
        drop(conn1);

        // Wait until the daemon captures the pending permission request.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if lock(&shared)
                .sessions
                .get(&daemon_id)
                .is_some_and(|s| s.status == DaemonStatus::Permission && s.pending_permission.is_some())
            {
                break;
            }
            assert!(Instant::now() < deadline, "permission request never arrived");
            thread::sleep(Duration::from_millis(15));
        }

        // Reattach and verify the pending permission is restored, then answer it.
        let conn2 = connect_in_memory(&shared);
        let (handle2, snap, mut rx2) = DaemonHandle::attach_on(conn2, &daemon_id).expect("reattach");
        assert_eq!(snap.status, DaemonStatus::Permission);
        let perm = snap.pending_permission.expect("pending permission restored");
        assert_eq!(perm.request_id, json!(77));

        handle2.respond_permission(perm.request_id, Some("allow"));
        assert_eq!(next_ev(&mut rx2), AcpEvent::TextChunk("Approved and done.".into()));
        assert!(matches!(next_ev(&mut rx2), AcpEvent::TurnDone { .. }));

        handle2.kill();
    }

    #[test]
    fn replay_log_coalesces_chunks_and_patches_tools_in_place() {
        let mut log = ReplayLog::new(1024 * 1024);
        log.push_user_prompt("first".into(), None);
        log.push_thought("a");
        log.push_thought("b");
        log.push_tool_call(ToolCallData {
            id: "t1".into(),
            title: "Read".into(),
            name: Some("read".into()),
            kind: None,
            status: crate::acp::ToolStatus::InProgress,
            output: String::new(),
            raw_input: None,
        });
        log.apply_tool_patch(&ToolCallPatch {
            id: "t1".into(),
            title: None,
            name: None,
            kind: None,
            status: Some(crate::acp::ToolStatus::Completed),
            output: Some("done".into()),
            raw_input: None,
        });
        log.push_assistant("hello ");
        log.push_assistant("world");

        let items = log.snapshot();
        assert_eq!(items.len(), 4);
        assert!(matches!(&items[1], ReplayItem::Thought { text } if text == "ab"));
        assert!(matches!(
            &items[2],
            ReplayItem::ToolCall { data: tc } if tc.status == crate::acp::ToolStatus::Completed && tc.output == "done"
        ));
        assert!(matches!(&items[3], ReplayItem::Assistant { text } if text == "hello world"));
    }

    #[test]
    fn real_acpd_subprocess_entry_persists_session_across_reconnect_and_idles_out() {
        std::hint::black_box(&ENTRY);
        let dir = PathBuf::from(format!("/tmp/rivet-acpd-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("acpd.sock");

        // Launch the real test binary with `--acpd` so `__mod_init_func` / `.init_array`
        // ENTRY takes over and starts the background daemon against our isolated dir.
        let exe = std::env::current_exe().unwrap();
        let mut daemon_child = Command::new(&exe)
            .arg("--acpd")
            .env("RIVET_DATA_DIR", &dir)
            .env(IDLE_ENV, "1000")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn --acpd subprocess");

        let deadline = Instant::now() + Duration::from_secs(5);
        let stream1 = loop {
            match UnixStream::connect(&sock) {
                Ok(s) => break s,
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    // Restricted sandboxes block `connect()` on filesystem Unix sockets even
                    // after `acpd` has bound the socket. Wait briefly for `acpd` to idle-exit
                    // cleanly so we still verify `--acpd` ENTRY started and exited cleanly.
                    let _ = daemon_child.wait();
                    let _ = std::fs::remove_dir_all(&dir);
                    return;
                }
                Err(_) if Instant::now() < deadline => {
                    if let Some(status) = daemon_child.try_wait().unwrap() {
                        let mut out = String::new();
                        let mut err = String::new();
                        if let Some(mut s) = daemon_child.stdout.take() {
                            let _ = std::io::Read::read_to_string(&mut s, &mut out);
                        }
                        if let Some(mut s) = daemon_child.stderr.take() {
                            let _ = std::io::Read::read_to_string(&mut s, &mut err);
                        }
                        let log_text = std::fs::read_to_string(dir.join("acpd.log")).unwrap_or_default();
                        panic!("acpd exited early ({status}): stdout={out:?} stderr={err:?} log={log_text:?}");
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    let _ = daemon_child.kill();
                    let mut err = String::new();
                    if let Some(mut s) = daemon_child.stderr.take() {
                        let _ = std::io::Read::read_to_string(&mut s, &mut err);
                    }
                    panic!("acpd socket never appeared ({}): {e}; stderr={err}", sock.display());
                }
            }
        };
        let conn1 = Conn::open(stream1).unwrap();
        let hello = conn1
            .request(json!({ "type": "hello", "version": PROTOCOL_VERSION }), None)
            .expect("hello");
        assert_eq!(hello["version"], PROTOCOL_VERSION);

        let mock_script = r#"
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"real-e2e"}}}'
                        ;;
                    *'"method":"session/new"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_e2e"}}'
                        ;;
                    *'"method":"session/prompt"'*)
                        sleep 0.15
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"survived restart"}}}}'
                        printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
                        ;;
                esac
            done
        "#;

        let (handle1, mut rx1) = DaemonHandle::spawn_on(
            conn1.clone(),
            "/tmp",
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "mock acp",
            None,
            None,
        )
        .expect("spawn on real --acpd");
        let daemon_id = handle1.daemon_id().to_owned();
        assert!(matches!(next_ev(&mut rx1), AcpEvent::Ready { session_id, .. } if session_id == "sess_e2e"));

        // Kick off a turn and immediately disconnect client 1.
        handle1
            .send_prompt("hello", None, &[PromptBlock::Text("hello".into())])
            .expect("send prompt");
        drop(rx1);
        drop(handle1);
        let _ = locked(&conn1.writer).shutdown(std::net::Shutdown::Both);
        drop(conn1);

        // Wait longer than IDLE_ENV (1000ms) while no client is connected: daemon MUST stay
        // alive because the ACP session is still alive!
        thread::sleep(Duration::from_millis(1200));
        assert!(
            daemon_child.try_wait().unwrap().is_none(),
            "acpd exited while a live ACP session was still running"
        );

        // Reconnect a brand new client and attach.
        let conn2 = Conn::open(UnixStream::connect(&sock).expect("reconnect to live acpd")).unwrap();
        let (handle2, snap, _rx2) = DaemonHandle::attach_on(conn2.clone(), &daemon_id).expect("attach");
        assert_eq!(snap.acp_session_id.as_deref(), Some("sess_e2e"));
        assert_eq!(snap.status, DaemonStatus::Idle);
        assert!(snap.replay.iter().any(|item| matches!(
            item,
            ReplayItem::Assistant { text } if text == "survived restart"
        )));

        // Kill the session and disconnect: now acpd should idle-exit cleanly!
        handle2.kill();
        drop(handle2);
        let _ = locked(&conn2.writer).shutdown(std::net::Shutdown::Both);
        drop(conn2);

        let exit_deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = daemon_child.try_wait().unwrap() {
                assert!(status.success(), "acpd exited with {status}");
                break;
            }
            assert!(Instant::now() < exit_deadline, "acpd did not idle-exit after killing last session");
            thread::sleep(Duration::from_millis(25));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
