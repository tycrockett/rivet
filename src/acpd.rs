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
    io::{self, Read, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
        process::CommandExt,
    },
    path::PathBuf,
    process::{Command, Stdio},
    sync::{
        Arc, LazyLock, Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    acp::{
        AcpClient, AcpEvent, ContextUsage, ElicitationRequest, EventReceiver, EventSender, HarnessCapabilities,
        MAX_TOOL_OUTPUT_BYTES, McpServerConfig, PermissionRequest, PlanEntry, PromptBlock, QueueForceMode,
        SessionConfigOption, SessionModels, SessionModes, SessionStartMode, SlashCommand, ToolCallData,
        ToolCallPatch, cap_tool_output, event_channel,
    },
    ptyd::{encode, read_frame, unix_ms},
    settings::data_dir,
};

/// Bumped when the wire changes. Clients accept daemons within
/// `[MIN_COMPATIBLE_PROTOCOL_VERSION, PROTOCOL_VERSION]` and never `SIGTERM` a
/// daemon that still has live sessions.
pub const PROTOCOL_VERSION: u32 = 7;
pub const MIN_COMPATIBLE_PROTOCOL_VERSION: u32 = 6;

/// Per-client outbox queue bound in `acpd`: if a UI client stalls and fills this
/// many pending frames, `acpd` drops that client's socket so the daemon never
/// stalls or OOMs (and the UI's auto-reconnect reattaches with a fresh snapshot).
const OUTBOX_CAPACITY: usize = 512;

/// Maximum raw events drained and coalesced per `acpd-pump` batch.
const PUMP_COALESCE_MAX_BATCH: usize = 64;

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

/// Non-allocating approximate serialized byte count for a [`serde_json::Value`].
fn json_approx_bytes(v: &Value) -> usize {
    match v {
        Value::Null => 4,
        Value::Bool(true) => 4,
        Value::Bool(false) => 5,
        Value::Number(_) => 12,
        Value::String(s) => s.len() + 2,
        Value::Array(arr) => 2 + arr.iter().map(|e| json_approx_bytes(e) + 1).sum::<usize>(),
        Value::Object(map) => 2 + map.iter().map(|(k, val)| k.len() + 4 + json_approx_bytes(val)).sum::<usize>(),
    }
}

fn tool_call_approx_bytes(tc: &ToolCallData) -> usize {
    let diffs_bytes: usize = tc
        .diffs
        .iter()
        .map(|d| {
            d.path.as_ref().map_or(0, String::len)
                + d.old_text.as_ref().map_or(0, String::len)
                + d.new_text.len()
                + 24
        })
        .sum();
    let locs_bytes: usize = tc.locations.iter().map(|l| l.path.len() + 12).sum();
    tc.id.len()
        + tc.title.len()
        + tc.name.as_ref().map_or(0, String::len)
        + tc.kind.as_ref().map_or(0, String::len)
        + tc.output.len()
        + tc.raw_input.as_ref().map_or(0, json_approx_bytes)
        + diffs_bytes
        + locs_bytes
        + 64
}

impl ReplayItem {
    fn approx_bytes(&self) -> usize {
        match self {
            Self::UserPrompt { text, attachments } => {
                text.len() + attachments.as_ref().map_or(0, json_approx_bytes) + 32
            }
            Self::UserChunk { text } | Self::Thought { text } | Self::Assistant { text } => text.len() + 24,
            Self::ToolCall { data: tc } => tool_call_approx_bytes(tc),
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

struct ReplayEntry {
    item: ReplayItem,
    bytes: usize,
}

/// Coalesced bounded replay log for one ACP session.
struct ReplayLog {
    items: VecDeque<ReplayEntry>,
    /// Maps `ToolCallData::id` -> monotonic logical index (`base_offset + deque_idx`).
    tool_index: HashMap<String, usize>,
    base_offset: usize,
    bytes: usize,
    max_bytes: usize,
}

impl ReplayLog {
    fn new(max_bytes: usize) -> Self {
        Self {
            items: VecDeque::new(),
            tool_index: HashMap::new(),
            base_offset: 0,
            bytes: 0,
            max_bytes,
        }
    }

    fn trim(&mut self) {
        while self.bytes > self.max_bytes && self.items.len() > 1 {
            if let Some(old) = self.items.pop_front() {
                let evicted_abs = self.base_offset;
                self.base_offset += 1;
                self.bytes = self.bytes.saturating_sub(old.bytes);
                if let ReplayItem::ToolCall { data } = &old.item {
                    if self.tool_index.get(&data.id).copied() == Some(evicted_abs) {
                        self.tool_index.remove(&data.id);
                    }
                }
            }
        }
    }

    fn push_item(&mut self, item: ReplayItem) {
        let bytes = item.approx_bytes();
        let abs_idx = self.base_offset + self.items.len();
        if let ReplayItem::ToolCall { data } = &item {
            self.tool_index.insert(data.id.clone(), abs_idx);
        }
        self.bytes += bytes;
        self.items.push_back(ReplayEntry { item, bytes });
        self.trim();
    }

    fn push_user_prompt(&mut self, text: String, attachments: Option<Value>) {
        self.push_item(ReplayItem::UserPrompt { text, attachments });
    }

    fn push_chunk(&mut self, chunk: &str, kind: u8) {
        if chunk.is_empty() {
            return;
        }
        if let Some(entry) = self.items.back_mut() {
            let text = match (&mut entry.item, kind) {
                (ReplayItem::UserChunk { text }, 0)
                | (ReplayItem::Thought { text }, 1)
                | (ReplayItem::Assistant { text }, 2) => Some(text),
                _ => None,
            };
            if let Some(text) = text {
                text.push_str(chunk);
                entry.bytes += chunk.len();
                self.bytes += chunk.len();
                self.trim();
                return;
            }
        }
        let item = match kind {
            0 => ReplayItem::UserChunk { text: chunk.to_owned() },
            1 => ReplayItem::Thought { text: chunk.to_owned() },
            _ => ReplayItem::Assistant { text: chunk.to_owned() },
        };
        self.push_item(item);
    }

    fn push_user_chunk(&mut self, chunk: &str) { self.push_chunk(chunk, 0); }
    fn push_thought(&mut self, chunk: &str) { self.push_chunk(chunk, 1); }
    fn push_assistant(&mut self, chunk: &str) { self.push_chunk(chunk, 2); }

    fn tool_entry_mut(&mut self, id: &str) -> Option<&mut ReplayEntry> {
        let abs_idx = *self.tool_index.get(id)?;
        let rel = abs_idx.checked_sub(self.base_offset)?;
        let entry = self.items.get_mut(rel)?;
        if matches!(&entry.item, ReplayItem::ToolCall { data } if data.id == id) {
            Some(entry)
        } else {
            None
        }
    }

    fn push_tool_call(&mut self, mut tc: ToolCallData) {
        tc.output = cap_tool_output(tc.output, MAX_TOOL_OUTPUT_BYTES);
        if let Some(entry) = self.tool_entry_mut(&tc.id) {
            let before = entry.bytes;
            let after = if let ReplayItem::ToolCall { data: existing } = &mut entry.item {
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
                if !tc.diffs.is_empty() {
                    existing.diffs = tc.diffs;
                }
                if !tc.locations.is_empty() {
                    existing.locations = tc.locations;
                }
                tool_call_approx_bytes(existing)
            } else {
                before
            };
            entry.bytes = after;
            self.bytes = self.bytes.saturating_sub(before) + after;
            self.trim();
            return;
        }
        self.push_item(ReplayItem::ToolCall { data: tc });
    }

    fn apply_tool_patch(&mut self, patch: &ToolCallPatch) {
        if let Some(entry) = self.tool_entry_mut(&patch.id) {
            let before = entry.bytes;
            let after = if let ReplayItem::ToolCall { data: existing } = &mut entry.item {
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
                    existing.output = cap_tool_output(out.clone(), MAX_TOOL_OUTPUT_BYTES);
                }
                if patch.raw_input.is_some() {
                    existing.raw_input = patch.raw_input.clone();
                }
                if let Some(diffs) = &patch.diffs {
                    if !diffs.is_empty() {
                        existing.diffs = diffs.clone();
                    }
                }
                if let Some(locs) = &patch.locations {
                    if !locs.is_empty() {
                        existing.locations = locs.clone();
                    }
                }
                tool_call_approx_bytes(existing)
            } else {
                before
            };
            entry.bytes = after;
            self.bytes = self.bytes.saturating_sub(before) + after;
            self.trim();
        }
    }

    fn push_turn_done(&mut self, stop_reason: Option<String>, error: Option<String>) {
        self.push_item(ReplayItem::TurnDone { stop_reason, error });
    }

    fn remove_user_prompt(&mut self, rev_index: usize, expected_text: &str) -> bool {
        let mut seen = 0usize;
        let mut target = None;
        for (i, entry) in self.items.iter().enumerate().rev() {
            let item_text = match &entry.item {
                ReplayItem::UserPrompt { text, .. } | ReplayItem::UserChunk { text } => text.as_str(),
                _ => continue,
            };
            if seen == rev_index {
                if item_text == expected_text {
                    target = Some(i);
                }
                break;
            }
            seen += 1;
        }
        if let Some(i) = target {
            if let Some(removed) = self.items.remove(i) {
                self.bytes = self.bytes.saturating_sub(removed.bytes);
                let removed_abs = self.base_offset + i;
                for slot in self.tool_index.values_mut() {
                    if *slot > removed_abs {
                        *slot -= 1;
                    }
                }
            }
            return true;
        }
        false
    }

    fn snapshot(&self) -> Vec<ReplayItem> {
        self.items.iter().map(|e| e.item.clone()).collect()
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

/// Identifies which machine hosts an `acpd` daemon.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum HostTarget {
    #[default]
    Local,
    Ssh {
        /// SSH host alias (from `~/.ssh/config`) or `user@host`.
        host: String,
        /// Optional explicit remote `rivet` binary path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        remote_bin: Option<String>,
    },
}

/// Synthetic workspace-key prefix used in `Shell::columns` and `AgentTab::cwd`
/// so remote workspaces never collide with local filesystem paths.
pub const REMOTE_WORKSPACE_PREFIX: &str = "remote://";

impl HostTarget {
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local)
    }

    pub fn ssh(host: impl Into<String>, remote_bin: Option<String>) -> Self {
        Self::Ssh {
            host: host.into(),
            remote_bin: remote_bin.filter(|b| !b.trim().is_empty()),
        }
    }

    pub fn ssh_host(&self) -> Option<&str> {
        match self {
            Self::Local => None,
            Self::Ssh { host, .. } => Some(host.as_str()),
        }
    }

    pub fn display_name(&self) -> &str {
        match self {
            Self::Local => "local",
            Self::Ssh { host, .. } => host.as_str(),
        }
    }

    /// Builds a stable workspace key for `Shell::columns` (`remote://<host><remote_path>`).
    pub fn workspace_key(&self, remote_path: &str) -> String {
        match self {
            Self::Local => remote_path.to_owned(),
            Self::Ssh { host, .. } => {
                let norm = crate::settings::normalize_tab_path(remote_path);
                let path_part = if norm.starts_with('/') { norm.to_owned() } else { format!("/{norm}") };
                format!("{REMOTE_WORKSPACE_PREFIX}{host}{path_part}")
            }
        }
    }
}

/// Returns true if `key` is a synthetic remote workspace key (`remote://...`).
pub fn is_remote_workspace_key(key: &str) -> bool {
    key.starts_with(REMOTE_WORKSPACE_PREFIX)
}

/// Parses `remote://<host>/<path>` back into `(host, "/<path>")`.
pub fn parse_remote_workspace_key(key: &str) -> Option<(&str, &str)> {
    let rest = key.strip_prefix(REMOTE_WORKSPACE_PREFIX)?;
    let slash = rest.find('/')?;
    let host = &rest[..slash];
    let path = &rest[slash..];
    (!host.is_empty() && !path.is_empty()).then_some((host, path))
}

/// One workspace tab on a remote machine that has opted in with `acceptRemote: true`,
/// along with any ACP sessions currently tracked for that tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteTabSummary {
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub sessions: Vec<SessionSummary>,
}

/// Response to `list_remote_tabs`: the remote host's identity, opt-in tabs,
/// and default ACP command so remote spawns can use the host's configured harness.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RemoteHostSnapshot {
    pub hostname: String,
    #[serde(default)]
    pub tabs: Vec<RemoteTabSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_acp_command: Option<String>,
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
    #[serde(default)]
    pub models: Option<SessionModels>,
    pub modes: Option<SessionModes>,
    #[serde(default)]
    pub config_options: Vec<SessionConfigOption>,
    #[serde(default)]
    pub plan: Vec<PlanEntry>,
    pub commands: Vec<SlashCommand>,
    pub usage: Option<ContextUsage>,
    pub status: DaemonStatus,
    pub last_error: Option<String>,
    #[serde(default)]
    pub last_outage: Option<crate::outage::SessionOutageSignal>,
    #[serde(default)]
    pub background_jobs: Vec<crate::acp::BackgroundJobUpdate>,
    pub exit_code: Option<i32>,
    pub exit_stderr: String,
    #[serde(default)]
    pub pending_permission: Option<PermissionRequest>,
    #[serde(default)]
    pub pending_permissions: Vec<PermissionRequest>,
    #[serde(default)]
    pub pending_elicitation: Option<ElicitationRequest>,
    #[serde(default)]
    pub pending_elicitations: Vec<ElicitationRequest>,
    #[serde(default)]
    pub supports_steering: bool,
    pub queued_prompts: Vec<DaemonQueuedPrompt>,
    pub replay: Vec<ReplayItem>,
}

impl AttachedSession {
    /// Returns all pending permission requests in FIFO order, falling back to
    /// the legacy single `pending_permission` field if `pending_permissions` is empty.
    pub fn all_pending_permissions(&self) -> Vec<PermissionRequest> {
        if !self.pending_permissions.is_empty() {
            self.pending_permissions.clone()
        } else {
            self.pending_permission.iter().cloned().collect()
        }
    }

    /// Returns all pending elicitation requests in FIFO order, falling back to
    /// the legacy single `pending_elicitation` field if `pending_elicitations` is empty.
    pub fn all_pending_elicitations(&self) -> Vec<ElicitationRequest> {
        if !self.pending_elicitations.is_empty() {
            self.pending_elicitations.clone()
        } else {
            self.pending_elicitation.iter().cloned().collect()
        }
    }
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
    models: Option<SessionModels>,
    modes: Option<SessionModes>,
    config_options: Vec<SessionConfigOption>,
    plan: Vec<PlanEntry>,
    commands: Vec<SlashCommand>,
    usage: Option<ContextUsage>,
    status: DaemonStatus,
    last_error: Option<String>,
    last_outage: Option<crate::outage::SessionOutageSignal>,
    background_jobs: Vec<crate::acp::BackgroundJobUpdate>,
    exit_code: Option<i32>,
    exit_stderr: String,
    pending_permissions: VecDeque<PermissionRequest>,
    pending_elicitations: VecDeque<ElicitationRequest>,
    queued_prompts: Vec<DaemonQueuedPrompt>,
    force_dispatch_on_cancel: bool,
    steering_in_flight: VecDeque<DaemonQueuedPrompt>,
    pending_steer_fallback: Option<DaemonQueuedPrompt>,
    replay: ReplayLog,
    client: Arc<AcpClient>,
    subscribers: HashMap<u64, Outbox>,
}

impl DaemonSession {
    fn has_pending_interaction(&self) -> bool {
        !self.pending_permissions.is_empty() || !self.pending_elicitations.is_empty()
    }

    fn sync_permission_status(&mut self) {
        if self.status == DaemonStatus::Exited {
            return;
        }
        if self.has_pending_interaction() {
            self.status = DaemonStatus::Permission;
        } else if self.status == DaemonStatus::Permission {
            self.status = DaemonStatus::Running;
        }
    }

    fn push_permission(&mut self, req: PermissionRequest) {
        if let Some(existing) = self.pending_permissions.iter_mut().find(|r| r.request_id == req.request_id) {
            *existing = req;
        } else {
            self.pending_permissions.push_back(req);
        }
        self.sync_permission_status();
    }

    fn push_elicitation(&mut self, req: ElicitationRequest) {
        if let Some(existing) = self.pending_elicitations.iter_mut().find(|r| r.request_id == req.request_id) {
            *existing = req;
        } else {
            self.pending_elicitations.push_back(req);
        }
        self.sync_permission_status();
    }

    fn prune_permissions_for_tool(&mut self, tool_call_id: &str) {
        let before = self.pending_permissions.len();
        self.pending_permissions
            .retain(|r| r.tool_call_id.as_deref() != Some(tool_call_id));
        if self.pending_permissions.len() != before {
            self.sync_permission_status();
        }
    }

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
            models: self.models.clone(),
            modes: self.modes.clone(),
            config_options: self.config_options.clone(),
            plan: self.plan.clone(),
            commands: self.commands.clone(),
            usage: self.usage,
            status: self.status,
            last_error: self.last_error.clone(),
            last_outage: self.last_outage.clone(),
            background_jobs: self.background_jobs.clone(),
            exit_code: self.exit_code,
            exit_stderr: self.exit_stderr.clone(),
            pending_permission: self.pending_permissions.front().cloned(),
            pending_permissions: self.pending_permissions.iter().cloned().collect(),
            pending_elicitation: self.pending_elicitations.front().cloned(),
            pending_elicitations: self.pending_elicitations.iter().cloned().collect(),
            supports_steering: self.client.supports_steering(),
            queued_prompts: self.queued_prompts.clone(),
            replay: self.replay.snapshot(),
        }
    }
}

/// Bounded per-client outbox. If a stalled client fills `OUTBOX_CAPACITY`,
/// `try_send` shuts down its socket cleanly so `acpd` never blocks or OOMs.
#[derive(Clone)]
struct Outbox {
    tx: mpsc::SyncSender<Arc<Vec<u8>>>,
    stream: Arc<UnixStream>,
}

impl Outbox {
    fn try_send(&self, frame: Arc<Vec<u8>>) -> bool {
        match self.tx.try_send(frame) {
            Ok(()) => true,
            Err(mpsc::TrySendError::Full(_)) => {
                let _ = self.stream.shutdown(std::net::Shutdown::Both);
                false
            }
            Err(mpsc::TrySendError::Disconnected(_)) => false,
        }
    }
}

/// Per-session lock wrapper so operations on one session never stall unrelated
/// sessions or client replies.
struct SessionSlot {
    session: Mutex<DaemonSession>,
    has_subscribers: AtomicBool,
    alive: AtomicBool,
}

impl SessionSlot {
    fn new(session: DaemonSession) -> Self {
        let has_subs = !session.subscribers.is_empty();
        let is_alive = session.status != DaemonStatus::Exited;
        Self {
            session: Mutex::new(session),
            has_subscribers: AtomicBool::new(has_subs),
            alive: AtomicBool::new(is_alive),
        }
    }

    fn lock(&self) -> MutexGuard<'_, DaemonSession> {
        self.session.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn sync_subscribers(&self, s: &DaemonSession) {
        self.has_subscribers.store(!s.subscribers.is_empty(), Ordering::Relaxed);
    }

    fn sync_alive(&self, s: &DaemonSession) {
        self.alive.store(s.status != DaemonStatus::Exited, Ordering::Relaxed);
    }
}

/// Top-level daemon registries with zero nested lock acquisitions:
/// - `sessions` RwLock is never held while locking any `SessionSlot` or `clients`.
/// - `clients` RwLock is never held while locking `sessions` or any `SessionSlot`.
/// - Disk `log()` and JSON serialization happen outside all registry/session locks.
#[derive(Default)]
struct DaemonState {
    sessions: RwLock<HashMap<String, Arc<SessionSlot>>>,
    clients: RwLock<HashMap<u64, Outbox>>,
    /// Client IDs that identified themselves as remote (`hello { remote: true }`),
    /// subject to per-tab `acceptRemote` enforcement.
    remote_clients: RwLock<HashSet<u64>>,
    next_session: AtomicU64,
    next_client: AtomicU64,
    /// Set by `"drain"` during a safe upgrade: daemon stops accepting new
    /// connections on the main socket and exits as soon as all live sessions finish.
    draining: AtomicBool,
    #[cfg(test)]
    test_settings: RwLock<Option<crate::settings::Settings>>,
}

type Shared = Arc<DaemonState>;

fn read_lock<T>(rw: &RwLock<T>) -> RwLockReadGuard<'_, T> {
    rw.read().unwrap_or_else(|e| e.into_inner())
}

fn write_lock<T>(rw: &RwLock<T>) -> RwLockWriteGuard<'_, T> {
    rw.write().unwrap_or_else(|e| e.into_inner())
}

/// Length-prefixed JSON wire frame directly from any `Serialize` value (skips
/// constructing an intermediate `serde_json::Value` DOM for large snapshots).
fn encode_serializable<T: Serialize>(value: &T) -> Result<Vec<u8>, String> {
    let body = serde_json::to_vec(value).map_err(|e| e.to_string())?;
    let mut frame = Vec::with_capacity(4 + body.len());
    frame.extend_from_slice(&(body.len() as u32).to_be_bytes());
    frame.extend_from_slice(&body);
    Ok(frame)
}

#[derive(Serialize)]
struct EventFrame<'a> {
    event: &'static str,
    daemon_id: &'a str,
    payload: &'a AcpEvent,
}

fn encode_event_frame(daemon_id: &str, event: &AcpEvent) -> Option<Arc<Vec<u8>>> {
    encode_serializable(&EventFrame { event: "acp", daemon_id, payload: event })
        .ok()
        .map(Arc::new)
}

fn broadcast_to_subscribers(subscribers: &mut HashMap<u64, Outbox>, frame: &Arc<Vec<u8>>) {
    subscribers.retain(|_, outbox| outbox.try_send(frame.clone()));
}

impl DaemonState {
    fn get_session(&self, daemon_id: &str) -> Option<Arc<SessionSlot>> {
        read_lock(&self.sessions).get(daemon_id).cloned()
    }

    fn all_sessions(&self) -> Vec<Arc<SessionSlot>> {
        read_lock(&self.sessions).values().cloned().collect()
    }

    fn client_outbox(&self, client: u64) -> Option<Outbox> {
        read_lock(&self.clients).get(&client).cloned()
    }

    fn mark_remote_client(&self, client: u64) {
        write_lock(&self.remote_clients).insert(client);
    }

    fn unmark_remote_client(&self, client: u64) {
        write_lock(&self.remote_clients).remove(&client);
    }

    fn is_remote_client(&self, client: u64) -> bool {
        read_lock(&self.remote_clients).contains(&client)
    }

    fn load_settings(&self) -> crate::settings::Settings {
        #[cfg(test)]
        if let Some(s) = read_lock(&self.test_settings).clone() {
            return s;
        }
        crate::settings::load()
    }

    fn send(&self, client: u64, frame: &Arc<Vec<u8>>) {
        if let Some(outbox) = self.client_outbox(client) {
            let _ = outbox.try_send(frame.clone());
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
        let frame = Arc::new(encode(&msg));
        self.send(client, &frame);
    }

    fn broadcast_session_event(&self, slot: &SessionSlot, daemon_id: &str, event: &AcpEvent) {
        if !slot.has_subscribers.load(Ordering::Relaxed) {
            return;
        }
        let Some(frame) = encode_event_frame(daemon_id, event) else { return };
        let mut s = slot.lock();
        broadcast_to_subscribers(&mut s.subscribers, &frame);
        slot.sync_subscribers(&s);
    }

    fn alive(&self) -> usize {
        read_lock(&self.sessions)
            .values()
            .filter(|slot| slot.alive.load(Ordering::Relaxed))
            .count()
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
    if argc < 2 {
        return;
    }
    // SAFETY: `argv` holds `argc` NUL-terminated strings.
    let arg1 = unsafe { std::ffi::CStr::from_ptr(*argv.add(1)) };
    if arg1 == c"--acpd" {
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
    if arg1 == c"--acpd-bridge" {
        // SAFETY: setting a signal's disposition touches no memory.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
        let no_start = argc >= 3 && unsafe { std::ffi::CStr::from_ptr(*argv.add(2)) } == c"--no-start";
        std::process::exit(match run_bridge(no_start) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("rivet: acpd bridge: {e}");
                1
            }
        });
    }
    if arg1 == c"--mcp-http-bridge" {
        // SAFETY: setting a signal's disposition touches no memory.
        unsafe { libc::signal(libc::SIGPIPE, libc::SIG_IGN) };
        let mut bridge_args = Vec::with_capacity((argc - 2).max(0) as usize);
        for i in 2..argc {
            // SAFETY: `argv` holds `argc` NUL-terminated strings.
            let cstr = unsafe { std::ffi::CStr::from_ptr(*argv.add(i as usize)) };
            bridge_args.push(cstr.to_string_lossy().into_owned());
        }
        std::process::exit(match crate::mcp::bridge::run_cli(&bridge_args) {
            Ok(()) => 0,
            Err(e) => {
                eprintln!("rivet: mcp http bridge: {e}");
                1
            }
        });
    }
}

/// Bridges raw framed bytes between `stdin`/`stdout` and the local `acpd.sock`
/// so a remote Rivet instance can tunnel `acpd` directly over `ssh -T`.
pub fn run_bridge(no_start: bool) -> io::Result<()> {
    let stream = if no_start { UnixStream::connect(socket_path())? } else { dial()? };
    let mut sock_read = stream.try_clone()?;
    let mut sock_write = stream;
    let stdin_thread = thread::Builder::new().name("acpd-bridge-in".into()).spawn(move || {
        let stdin = io::stdin();
        let locked_in = stdin.lock();
        let _ = copy_flushing(locked_in, &mut sock_write);
        let _ = sock_write.shutdown(std::net::Shutdown::Write);
    })?;
    let stdout = io::stdout();
    let mut locked_out = stdout.lock();
    let _ = copy_flushing(&mut sock_read, &mut locked_out);
    let _ = locked_out.flush();
    let _ = sock_read.shutdown(std::net::Shutdown::Both);
    drop(stdin_thread);
    Ok(())
}

/// Copies bytes from `reader` to `writer`, flushing after every read chunk.
/// Required when writing binary length-prefixed frames to `io::StdoutLock`,
/// which wraps fd 1 in a `LineWriter` and would otherwise buffer sub-1 KiB
/// frames without `\n` until EOF.
fn copy_flushing<R: Read, W: Write>(mut reader: R, mut writer: W) -> io::Result<()> {
    let mut buf = [0u8; 16 * 1024];
    loop {
        let n = match reader.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        writer.write_all(&buf[..n])?;
        writer.flush()?;
    }
}

fn local_hostname() -> String {
    let mut buf = [0u8; 256];
    // SAFETY: `gethostname` writes a NUL-terminated string into `buf`.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } == 0 {
        let len = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        if let Ok(s) = std::str::from_utf8(&buf[..len]) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "remote".to_owned())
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

    let shared: Shared = Arc::new(DaemonState::default());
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
        let alive = shared.alive();
        if shared.draining.load(Ordering::SeqCst) {
            if alive == 0 {
                log("draining daemon exiting cleanly (0 live sessions)");
                std::process::exit(0);
            }
            continue;
        }
        let has_clients = !read_lock(&shared.clients).is_empty();
        let busy = has_clients || alive > 0;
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
    let Ok(shutdown_handle) = stream.try_clone() else { return };
    let (tx, rx) = mpsc::sync_channel::<Arc<Vec<u8>>>(OUTBOX_CAPACITY);
    let outbox = Outbox { tx, stream: Arc::new(shutdown_handle) };
    let client = shared.next_client.fetch_add(1, Ordering::Relaxed) + 1;
    write_lock(&shared.clients).insert(client, outbox);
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
    write_lock(&shared.clients).remove(&client);
    shared.unmark_remote_client(client);
    for slot in shared.all_sessions() {
        let mut s = slot.lock();
        if s.subscribers.remove(&client).is_some() {
            slot.sync_subscribers(&s);
        }
    }
    if let Ok(handle) = writer {
        let _ = handle.join();
    }
}

fn enrich_mcp_servers(servers: Vec<McpServerConfig>, daemon_id: &str) -> Vec<McpServerConfig> {
    servers
        .into_iter()
        .map(|cfg| match cfg {
            McpServerConfig::Http { name, mut url, mut headers } if name == "rivet" => {
                let sep = if url.contains('?') { '&' } else { '?' };
                url.push_str(&format!("{sep}acp={daemon_id}"));
                headers.push(("X-Rivet-Acp-Session".into(), daemon_id.to_owned()));
                McpServerConfig::Http { name, url, headers }
            }
            other => other,
        })
        .collect()
}

fn handle(client: u64, msg: &Value, shared: &Shared) {
    let id = msg.get("id");
    let text = |k: &str| msg.get(k).and_then(Value::as_str);
    match text("type").unwrap_or_default() {
        "hello" => {
            if msg.get("remote").and_then(Value::as_bool) == Some(true) {
                shared.mark_remote_client(client);
            }
            shared.reply(
                client,
                id,
                Ok(json!({
                    "version": PROTOCOL_VERSION,
                    "min_version": MIN_COMPATIBLE_PROTOCOL_VERSION,
                    "pid": std::process::id(),
                    "alive": shared.alive(),
                    "draining": shared.draining.load(Ordering::Relaxed),
                    "hostname": local_hostname(),
                    "supports_ssh_spawn": true,
                })),
            );
        }
        "drain" => {
            if shared.is_remote_client(client) {
                shared.reply(client, id, Err("remote clients cannot drain acpd".to_owned()));
                return;
            }
            let alive = shared.alive();
            let already = shared.draining.swap(true, Ordering::SeqCst);
            if !already {
                // Release the main socket/pid so a newer daemon can take over for new
                // sessions while any live sessions here continue undisturbed until exit.
                let _ = std::fs::remove_file(socket_path());
                let _ = std::fs::remove_file(pid_path());
                log(&format!("client {client} initiated drain (alive={alive})"));
            }
            shared.reply(client, id, Ok(json!({ "draining": true, "alive": alive })));
        }
        "list_remote_tabs" => {
            let settings = shared.load_settings();
            let mut all_sessions: Vec<SessionSummary> =
                shared.all_sessions().into_iter().map(|slot| slot.lock().summary()).collect();
            all_sessions.sort_by(|a, b| a.daemon_id.cmp(&b.daemon_id));
            let tabs: Vec<RemoteTabSummary> = settings
                .remote_eligible_tabs()
                .into_iter()
                .map(|(tab, pinned)| {
                    let norm_tab = crate::settings::normalize_tab_path(&tab.path);
                    let sessions = all_sessions
                        .iter()
                        .filter(|s| crate::settings::normalize_tab_path(&s.cwd) == norm_tab)
                        .cloned()
                        .collect();
                    RemoteTabSummary {
                        name: tab.name.clone(),
                        path: tab.path.clone(),
                        group: tab.group.clone(),
                        pinned,
                        sessions,
                    }
                })
                .collect();
            let default_acp_command = settings
                .extra
                .get(crate::acp::ACP_COMMAND_KEY)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let snapshot = RemoteHostSnapshot {
                hostname: local_hostname(),
                tabs,
                default_acp_command,
            };
            shared.reply(client, id, Ok(json!({ "remote": snapshot })));
        }
        "list" => {
            let is_remote = shared.is_remote_client(client);
            let remote_settings = is_remote.then(|| shared.load_settings());
            let mut sessions: Vec<SessionSummary> = shared
                .all_sessions()
                .into_iter()
                .map(|slot| slot.lock().summary())
                .filter(|s| remote_settings.as_ref().is_none_or(|cfg| cfg.accepts_remote(&s.cwd)))
                .collect();
            sessions.sort_by(|a, b| a.daemon_id.cmp(&b.daemon_id));
            shared.reply(client, id, Ok(json!({ "sessions": sessions })));
        }
        "spawn" => {
            let cwd = text("cwd").unwrap_or_default().to_owned();
            let ssh_host = text("ssh_host").map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
            let mut program = text("program").unwrap_or_default().to_owned();
            let mut args: Vec<String> = msg
                .get("args")
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            let mut command = text("command").unwrap_or_default().to_owned();
            if shared.is_remote_client(client) {
                let remote_settings = shared.load_settings();
                if !remote_settings.accepts_remote(&cwd) {
                    shared.reply(
                        client,
                        id,
                        Err(format!(
                            "Workspace `{cwd}` does not exist on this machine or does not have Accept Remote enabled"
                        )),
                    );
                    return;
                }
                if program.trim().is_empty() {
                    let spec = crate::acp::parse_command_with_settings(&[], &remote_settings);
                    program = spec.program;
                    args = spec.args;
                    if command.trim().is_empty() {
                        command = spec.display;
                    }
                }
            }
            let mut mcp_servers: Vec<McpServerConfig> = msg
                .get("mcp_servers")
                .filter(|v| !v.is_null())
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_default();
            if mcp_servers.is_empty() {
                if let Some(single) = msg
                    .get("mcp_server")
                    .filter(|v| !v.is_null())
                    .and_then(|v| serde_json::from_value::<McpServerConfig>(v.clone()).ok())
                {
                    mcp_servers.push(single);
                }
            }
            let start_mode: SessionStartMode = msg
                .get("start_mode")
                .filter(|v| !v.is_null())
                .and_then(|v| serde_json::from_value(v.clone()).ok())
                .unwrap_or_else(|| SessionStartMode::from_resume(text("resume_session").map(str::to_owned)));

            let seq = shared.next_session.fetch_add(1, Ordering::Relaxed) + 1;
            let daemon_id = format!("acp-{}-{}", unix_ms() as u64, seq);
            let enriched_mcp = enrich_mcp_servers(mcp_servers, &daemon_id);
            let initial_sid = start_mode.session_id().map(str::to_owned);
            let stored_cwd = match ssh_host.as_deref() {
                Some(host) => crate::remote::workspace_key(host, &cwd),
                None => cwd.clone(),
            };
            let spawn_res = match ssh_host.as_deref() {
                Some(host) => AcpClient::spawn_ssh_with_mode(host, &cwd, &program, &args, start_mode),
                None => AcpClient::spawn_with_mode(&cwd, &program, &args, enriched_mcp, start_mode),
            };
            match spawn_res {
                Ok((acp_client, rx)) => {
                    let resolved_harness = acp_client.resolved_harness().to_owned();
                    let supports_steering = acp_client.supports_steering();
                    let mut subscribers = HashMap::new();
                    if let Some(tx) = shared.client_outbox(client) {
                        subscribers.insert(client, tx);
                    }
                    let command_for_reply = command.clone();
                    let session = DaemonSession {
                        daemon_id: daemon_id.clone(),
                        cwd: stored_cwd.clone(),
                        program: program.clone(),
                        args,
                        command,
                        resolved_harness: resolved_harness.clone(),
                        acp_session_id: initial_sid,
                        agent_name: None,
                        title: None,
                        model: None,
                        models: None,
                        modes: None,
                        config_options: Vec::new(),
                        plan: Vec::new(),
                        commands: Vec::new(),
                        usage: None,
                        status: DaemonStatus::Starting,
                        last_error: None,
                        last_outage: None,
                        background_jobs: Vec::new(),
                        exit_code: None,
                        exit_stderr: String::new(),
                        pending_permissions: VecDeque::new(),
                        pending_elicitations: VecDeque::new(),
                        queued_prompts: Vec::new(),
                        force_dispatch_on_cancel: false,
                        steering_in_flight: VecDeque::new(),
                        pending_steer_fallback: None,
                        replay: ReplayLog::new(REPLAY_MAX_BYTES),
                        client: acp_client,
                        subscribers,
                    };
                    let slot = Arc::new(SessionSlot::new(session));
                    write_lock(&shared.sessions).insert(daemon_id.clone(), slot.clone());
                    log(&format!("client {client} spawned {daemon_id} ({program}, in {cwd})"));
                    // Reply before starting the reader thread so the client registers
                    // the session's channel before the first event frame is written.
                    shared.reply(
                        client,
                        id,
                        Ok(json!({
                            "daemon_id": daemon_id,
                            "resolved_harness": resolved_harness,
                            "supports_steering": supports_steering,
                            "program": program,
                            "command": command_for_reply,
                        })),
                    );
                    spawn_event_pump(shared.clone(), daemon_id, slot, rx);
                }
                Err(e) => {
                    shared.reply(client, id, Err(e));
                }
            }
        }
        "attach" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let Some(slot) = shared.get_session(daemon_id) else {
                shared.reply(client, id, Err(format!("no session {daemon_id}")));
                return;
            };
            if shared.is_remote_client(client) {
                let session_cwd = slot.lock().cwd.clone();
                if !shared.load_settings().accepts_remote(&session_cwd) {
                    shared.reply(
                        client,
                        id,
                        Err(format!(
                            "Workspace `{session_cwd}` does not have Accept Remote enabled on this machine"
                        )),
                    );
                    return;
                }
            }
            let outbox = shared.client_outbox(client);
            let status_for_log;
            let attach_err: Option<String>;
            {
                let mut s = slot.lock();
                status_for_log = s.status;
                // Serialize and queue the snapshot directly to the client's outbox while holding
                // ONLY this session's lock (blocking zero other sessions), then register as a
                // subscriber so live events arrive strictly after the attach reply.
                let snapshot = s.snapshot();
                attach_err = if let Some(req_id) = id {
                    #[derive(Serialize)]
                    struct AttachReply<'a> {
                        id: &'a Value,
                        ok: bool,
                        daemon_id: &'a str,
                        snapshot: AttachedSession,
                    }
                    match encode_serializable(&AttachReply {
                        id: req_id,
                        ok: true,
                        daemon_id,
                        snapshot,
                    }) {
                        Ok(frame) => {
                            if let Some(tx) = &outbox {
                                let _ = tx.try_send(Arc::new(frame));
                            }
                            None
                        }
                        Err(e) => Some(e),
                    }
                } else {
                    None
                };
                if attach_err.is_none() {
                    if let Some(tx) = outbox {
                        s.subscribers.insert(client, tx);
                        slot.sync_subscribers(&s);
                    }
                }
            }
            if let Some(e) = attach_err {
                shared.reply(client, id, Err(e));
            } else {
                log(&format!("client {client} attached {daemon_id} (status={status_for_log:?})"));
            }
        }
        "detach" => {
            if let Some(slot) = shared.get_session(text("daemon_id").unwrap_or_default()) {
                let mut s = slot.lock();
                if s.subscribers.remove(&client).is_some() {
                    slot.sync_subscribers(&s);
                }
            }
        }
        "kill" => {
            let daemon_id = text("daemon_id").unwrap_or_default().to_owned();
            if shared.is_remote_client(client) {
                if let Some(slot) = shared.get_session(&daemon_id) {
                    let session_cwd = slot.lock().cwd.clone();
                    if !shared.load_settings().accepts_remote(&session_cwd) {
                        shared.reply(
                            client,
                            id,
                            Err(format!(
                                "Workspace `{session_cwd}` does not have Accept Remote enabled on this machine"
                            )),
                        );
                        return;
                    }
                }
            }
            let removed_slot = write_lock(&shared.sessions).remove(&daemon_id);
            if let Some(slot) = removed_slot {
                let (acp_client, status, other_subs) = {
                    let mut s = slot.lock();
                    let status = s.status;
                    let subs: Vec<Outbox> = s
                        .subscribers
                        .drain()
                        .filter_map(|(sub_id, tx)| (sub_id != client).then_some(tx))
                        .collect();
                    slot.sync_subscribers(&s);
                    (s.client.clone(), status, subs)
                };
                log(&format!("client {client} killed {daemon_id} (status={status:?})"));
                if status != DaemonStatus::Exited && !other_subs.is_empty() {
                    let exit_ev = AcpEvent::Exited { code: None, stderr: String::new() };
                    if let Some(frame) = encode_event_frame(&daemon_id, &exit_ev) {
                        for tx in other_subs {
                            let _ = tx.try_send(frame.clone());
                        }
                    }
                }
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
                    shared.reply(client, id, Err("missing blocks".into()));
                    return;
                }
            };
            let Some(slot) = shared.get_session(&daemon_id) else {
                shared.reply(client, id, Err("Agent session is closed".to_owned()));
                return;
            };
            let prep = {
                let mut s = slot.lock();
                match s.status {
                    DaemonStatus::Idle => {
                        s.status = DaemonStatus::Running;
                        s.last_error = None;
                        s.last_outage = None;
                        s.pending_permissions.clear();
                        s.pending_elicitations.clear();
                        s.replay.push_user_prompt(display_text, attachments);
                        Ok(s.client.clone())
                    }
                    DaemonStatus::Starting => Err("Agent session is still starting".into()),
                    DaemonStatus::Running => Err("Agent session is currently busy".into()),
                    DaemonStatus::Permission => Err("Agent session is waiting on a permission prompt".into()),
                    DaemonStatus::Exited => Err("Agent session has exited".into()),
                }
            };
            match prep {
                Ok(acp_client) => match acp_client.send_prompt_blocks(&blocks) {
                    Ok(()) => shared.reply(client, id, Ok(json!({}))),
                    Err(e) => {
                        {
                            let mut s = slot.lock();
                            if s.status == DaemonStatus::Running {
                                s.status = DaemonStatus::Idle;
                            }
                            s.last_error = Some(e.clone());
                        }
                        shared.reply(client, id, Err(e));
                    }
                },
                Err(e) => shared.reply(client, id, Err(e)),
            }
        }
        "enqueue_prompt" => {
            let daemon_id = text("daemon_id").unwrap_or_default().to_owned();
            let item: DaemonQueuedPrompt = match msg.get("item").and_then(|v| serde_json::from_value(v.clone()).ok()) {
                Some(item) => item,
                None => {
                    shared.reply(client, id, Err("missing queued item".into()));
                    return;
                }
            };
            let Some(slot) = shared.get_session(&daemon_id) else {
                shared.reply(client, id, Err("Agent session is closed".into()));
                return;
            };
            let should_dispatch = {
                let mut s = slot.lock();
                if s.status == DaemonStatus::Exited {
                    drop(s);
                    shared.reply(client, id, Err("Agent session has exited".into()));
                    return;
                }
                s.queued_prompts.push(item);
                s.status == DaemonStatus::Idle
            };
            shared.reply(client, id, Ok(json!({})));
            if should_dispatch {
                dispatch_next_queued(shared, &daemon_id, &slot);
            }
        }
        "remove_queued" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let queued_id = msg.get("queued_id").and_then(Value::as_u64).unwrap_or(0);
            if let Some(slot) = shared.get_session(daemon_id) {
                let mut s = slot.lock();
                s.queued_prompts.retain(|q| q.id != queued_id);
                if s.queued_prompts.is_empty() {
                    s.force_dispatch_on_cancel = false;
                }
            }
        }
        "remove_user_prompt" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let rev_index = msg.get("rev_index").and_then(Value::as_u64).unwrap_or(0) as usize;
            let expected_text = text("text").unwrap_or_default();
            if let Some(slot) = shared.get_session(daemon_id) {
                slot.lock().replay.remove_user_prompt(rev_index, expected_text);
            }
        }
        "session_caps" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let res = match shared.get_session(daemon_id) {
                Some(slot) => {
                    let c = slot.lock().client.clone();
                    let caps = c.capabilities();
                    Ok(json!({
                        "supports_steering": c.supports_steering(),
                        "capabilities": caps,
                    }))
                }
                None => Err("Agent session is closed".into()),
            };
            shared.reply(client, id, res);
        }
        "list_sessions" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let cwd = text("cwd").unwrap_or_default();
            let cursor = text("cursor");
            let acp_client = shared.get_session(daemon_id).map(|slot| slot.lock().client.clone());
            let res = match acp_client {
                Some(c) => c
                    .list_sessions(cwd, cursor)
                    .and_then(|page| serde_json::to_value(page).map_err(|e| e.to_string()))
                    .map(|page| json!({ "page": page })),
                None => Err("Agent session is closed".into()),
            };
            shared.reply(client, id, res);
        }
        "force_queued" => {
            enum ForcePlan {
                SendNow,
                Steer {
                    acp_client: Arc<AcpClient>,
                    item: DaemonQueuedPrompt,
                    dispatched_ev: AcpEvent,
                },
                CancelAndDispatch {
                    acp_client: Arc<AcpClient>,
                    pending_permissions: Vec<PermissionRequest>,
                    pending_elicitations: Vec<ElicitationRequest>,
                },
            }
            let daemon_id = text("daemon_id").unwrap_or_default().to_owned();
            let queued_id = msg.get("queued_id").and_then(Value::as_u64).unwrap_or(0);
            let mode = text("mode").unwrap_or("auto");
            let Some(slot) = shared.get_session(&daemon_id) else {
                shared.reply(client, id, Err("Agent session is closed".to_owned()));
                return;
            };
            let plan = {
                let mut s = slot.lock();
                match s.status {
                    DaemonStatus::Exited => Err("Agent session has exited".into()),
                    DaemonStatus::Starting => Err("Agent session is still starting".into()),
                    status => {
                        let pos = if queued_id == 0 {
                            (!s.queued_prompts.is_empty()).then_some(0)
                        } else {
                            s.queued_prompts.iter().position(|q| q.id == queued_id)
                        };
                        let Some(pos) = pos else {
                            drop(s);
                            shared.reply(client, id, Err("Queued prompt not found".into()));
                            return;
                        };
                        if pos != 0 {
                            let moved = s.queued_prompts.remove(pos);
                            s.queued_prompts.insert(0, moved);
                        }
                        let want_steer = match mode {
                            "steer" => true,
                            "interrupt" => false,
                            _ => s.client.supports_steering(),
                        };
                        match status {
                            DaemonStatus::Idle => Ok(ForcePlan::SendNow),
                            DaemonStatus::Running if want_steer && s.client.supports_steering() => {
                                let item = s.queued_prompts.remove(0);
                                s.steering_in_flight.push_back(item.clone());
                                s.last_error = None;
                                s.last_outage = None;
                                s.replay.push_user_prompt(item.text.clone(), item.attachments.clone());
                                let acp_client = s.client.clone();
                                let dispatched_ev = AcpEvent::QueuedPromptDispatched {
                                    queued_id: item.id,
                                    text: item.text.clone(),
                                    attachments: item.attachments.clone(),
                                };
                                Ok(ForcePlan::Steer { acp_client, item, dispatched_ev })
                            }
                            DaemonStatus::Running if mode == "steer" => {
                                Err("Agent does not support mid-turn steering".into())
                            }
                            DaemonStatus::Running | DaemonStatus::Permission => {
                                s.force_dispatch_on_cancel = true;
                                let pending_permissions = s.pending_permissions.drain(..).collect();
                                let pending_elicitations = s.pending_elicitations.drain(..).collect();
                                s.sync_permission_status();
                                Ok(ForcePlan::CancelAndDispatch {
                                    acp_client: s.client.clone(),
                                    pending_permissions,
                                    pending_elicitations,
                                })
                            }
                            DaemonStatus::Starting | DaemonStatus::Exited => unreachable!(),
                        }
                    }
                }
            };
            match plan {
                Err(e) => shared.reply(client, id, Err(e)),
                Ok(ForcePlan::SendNow) => {
                    shared.reply(client, id, Ok(json!({ "mode": "send" })));
                    dispatch_next_queued(shared, &daemon_id, &slot);
                }
                Ok(ForcePlan::Steer { acp_client, item, dispatched_ev }) => {
                    shared.broadcast_session_event(&slot, &daemon_id, &dispatched_ev);
                    match acp_client.steer_prompt_blocks(&item.blocks) {
                        Ok(()) => shared.reply(client, id, Ok(json!({ "mode": "steer" }))),
                        Err(e) => {
                            {
                                let mut s = slot.lock();
                                if let Some(idx) = s.steering_in_flight.iter().position(|q| q.id == item.id) {
                                    s.steering_in_flight.remove(idx);
                                }
                                s.last_error = Some(e.clone());
                            }
                            shared.reply(client, id, Err(e));
                        }
                    }
                }
                Ok(ForcePlan::CancelAndDispatch { acp_client, pending_permissions, pending_elicitations }) => {
                    shared.reply(client, id, Ok(json!({ "mode": "cancel_and_dispatch" })));
                    for req in pending_permissions {
                        acp_client.respond_permission(req.request_id, None);
                    }
                    for req in pending_elicitations {
                        acp_client.respond_elicitation(req.request_id, "cancel", None);
                    }
                    acp_client.cancel();
                }
            }
        }
        "cancel" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let cancel_plan = shared.get_session(daemon_id).map(|slot| {
                let mut s = slot.lock();
                s.force_dispatch_on_cancel = false;
                s.pending_steer_fallback = None;
                let perms: Vec<PermissionRequest> = s.pending_permissions.drain(..).collect();
                let elics: Vec<ElicitationRequest> = s.pending_elicitations.drain(..).collect();
                s.sync_permission_status();
                (s.client.clone(), perms, elics)
            });
            if let Some((c, perms, elics)) = cancel_plan {
                for req in perms {
                    c.respond_permission(req.request_id, None);
                }
                for req in elics {
                    c.respond_elicitation(req.request_id, "cancel", None);
                }
                c.cancel();
            }
        }
        "set_mode" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let mode_id = text("mode_id").unwrap_or_default();
            let acp_client = shared.get_session(daemon_id).map(|slot| slot.lock().client.clone());
            let res = match acp_client {
                Some(c) => c.set_mode(mode_id).map(|()| json!({})),
                None => Err("Agent session is closed".into()),
            };
            shared.reply(client, id, res);
        }
        "set_model" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let config_id = text("config_id");
            let model_id = text("model_id").unwrap_or_default();
            let acp_client = shared.get_session(daemon_id).map(|slot| slot.lock().client.clone());
            let res = match acp_client {
                Some(c) => c.set_model(config_id, model_id).map(|()| json!({})),
                None => Err("Agent session is closed".into()),
            };
            shared.reply(client, id, res);
        }
        "set_config_option" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let config_id = text("config_id").unwrap_or_default();
            let value = text("value").unwrap_or_default();
            let acp_client = shared.get_session(daemon_id).map(|slot| slot.lock().client.clone());
            let res = match acp_client {
                Some(c) => c.set_config_option(config_id, value).map(|()| json!({})),
                None => Err("Agent session is closed".into()),
            };
            shared.reply(client, id, res);
        }
        "reconnect_mcp" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let server_name = text("server_name").unwrap_or_default().to_owned();
            let acp_client = shared.get_session(daemon_id).map(|slot| slot.lock().client.clone());
            match acp_client {
                Some(c) => {
                    let shared = shared.clone();
                    let id = id.cloned();
                    let _ = thread::Builder::new().name("acpd-mcp-reconnect".into()).spawn(move || {
                        let res = c.reconnect_mcp(&server_name).map(|()| json!({}));
                        shared.reply(client, id.as_ref(), res);
                    });
                }
                None => shared.reply(client, id, Err("Agent session is closed".into())),
            }
        }
        "respond_permission" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let request_id = msg.get("request_id").cloned().unwrap_or(Value::Null);
            let option_id = text("option_id").map(str::to_owned);
            let acp_client = shared.get_session(daemon_id).map(|slot| {
                let mut s = slot.lock();
                if let Some(pos) = s.pending_permissions.iter().position(|r| r.request_id == request_id) {
                    s.pending_permissions.remove(pos);
                } else if request_id.is_null() {
                    s.pending_permissions.pop_front();
                }
                s.sync_permission_status();
                s.client.clone()
            });
            if let Some(c) = acp_client {
                c.respond_permission(request_id, option_id.as_deref());
            }
        }
        "respond_elicitation" => {
            let daemon_id = text("daemon_id").unwrap_or_default();
            let request_id = msg.get("request_id").cloned().unwrap_or(Value::Null);
            let action = text("action").unwrap_or("cancel").to_owned();
            let content = msg.get("content").filter(|v| !v.is_null()).cloned();
            let acp_client = shared.get_session(daemon_id).map(|slot| {
                let mut s = slot.lock();
                if let Some(pos) = s.pending_elicitations.iter().position(|r| r.request_id == request_id) {
                    s.pending_elicitations.remove(pos);
                } else if request_id.is_null() {
                    s.pending_elicitations.pop_front();
                }
                s.sync_permission_status();
                s.client.clone()
            });
            if let Some(c) = acp_client {
                c.respond_elicitation(request_id, &action, content);
            }
        }
        other => {
            shared.reply(client, id, Err(format!("unknown request {other}")));
        }
    }
}

enum PumpAction {
    None,
    DispatchNextQueued,
    DispatchSteerFallback(DaemonQueuedPrompt),
}

/// Merges adjacent high-frequency streaming events (`TextChunk`, `ThoughtChunk`,
/// `UserChunk`, and consecutive `Usage` snapshots) while preserving strict
/// ordering around all control, tool, permission, and turn-boundary events.
fn coalesce_events(events: Vec<AcpEvent>) -> Vec<AcpEvent> {
    let mut out: Vec<AcpEvent> = Vec::with_capacity(events.len());
    for ev in events {
        match (out.last_mut(), ev) {
            (Some(AcpEvent::TextChunk(prev)), AcpEvent::TextChunk(next)) => prev.push_str(&next),
            (Some(AcpEvent::ThoughtChunk(prev)), AcpEvent::ThoughtChunk(next)) => prev.push_str(&next),
            (Some(AcpEvent::UserChunk(prev)), AcpEvent::UserChunk(next)) => prev.push_str(&next),
            (Some(AcpEvent::Usage(prev)), AcpEvent::Usage(next)) => {
                prev.used = next.used;
                if next.size.is_some() {
                    prev.size = next.size;
                }
            }
            (_, ev) => out.push(ev),
        }
    }
    out
}

fn spawn_event_pump(
    shared: Shared,
    daemon_id: String,
    slot: Arc<SessionSlot>,
    mut rx: EventReceiver,
) {
    let _ = thread::Builder::new().name("acpd-pump".into()).spawn(move || {
        while let Some(first) = rx.blocking_recv() {
            let mut batch = vec![first];
            while batch.len() < PUMP_COALESCE_MAX_BATCH {
                match rx.try_recv() {
                    Ok(ev) => batch.push(ev),
                    Err(_) => break,
                }
            }
            let coalesced = coalesce_events(batch);
            for event in coalesced {
                // Pre-encode outside the session lock whenever subscribers exist so
                // JSON serialization never extends lock hold time.
                let pre_encoded = if slot.has_subscribers.load(Ordering::Relaxed) {
                    encode_event_frame(&daemon_id, &event)
                } else {
                    None
                };
                let action = {
                    let mut s = slot.lock();
                    let action = apply_daemon_event(&mut s, &event);
                    slot.sync_alive(&s);
                    if !s.subscribers.is_empty() {
                        if let Some(frame) = pre_encoded.or_else(|| encode_event_frame(&daemon_id, &event)) {
                            broadcast_to_subscribers(&mut s.subscribers, &frame);
                            slot.sync_subscribers(&s);
                        }
                    }
                    action
                };
                match action {
                    PumpAction::None => {}
                    PumpAction::DispatchNextQueued => dispatch_next_queued(&shared, &daemon_id, &slot),
                    PumpAction::DispatchSteerFallback(item) => {
                        dispatch_steer_fallback(&shared, &daemon_id, &slot, item)
                    }
                }
            }
        }
    });
}

fn clear_usage_size_on_model_change(prev: Option<&str>, next: &str, usage: &mut Option<ContextUsage>) {
    if prev.is_some_and(|p| p != next) {
        if let Some(u) = usage.as_mut() {
            u.size = None;
        }
    }
}

/// Applies `event` to the daemon's session state and replay log.
/// Returns the follow-up dispatch action when a session becomes eligible to send
/// the next queued prompt or fall back from a turn-end steer race.
fn apply_daemon_event(s: &mut DaemonSession, event: &AcpEvent) -> PumpAction {
    match event {
        AcpEvent::Ready { session_id, agent_name, model, models, modes } => {
            s.acp_session_id = Some(session_id.clone());
            if agent_name.is_some() {
                s.agent_name = agent_name.clone();
            }
            if let Some(next_model) = model.as_deref() {
                clear_usage_size_on_model_change(s.model.as_deref(), next_model, &mut s.usage);
                s.model = Some(next_model.to_owned());
            }
            if let Some(next_models) = models {
                if !next_models.current_id.is_empty() {
                    let prev_id = s.models.as_ref().map(|m| m.current_id.as_str()).filter(|s| !s.is_empty());
                    clear_usage_size_on_model_change(prev_id, &next_models.current_id, &mut s.usage);
                }
                s.models = Some(next_models.clone());
            }
            if modes.is_some() {
                s.modes = modes.clone();
            }
            s.pending_permissions.clear();
            s.pending_elicitations.clear();
            if s.status != DaemonStatus::Exited {
                s.status = DaemonStatus::Idle;
                if !s.queued_prompts.is_empty() {
                    return PumpAction::DispatchNextQueued;
                }
            }
            PumpAction::None
        }
        AcpEvent::Title(title) => {
            s.title = Some(title.clone());
            PumpAction::None
        }
        AcpEvent::Model(m) => {
            clear_usage_size_on_model_change(s.model.as_deref(), m, &mut s.usage);
            s.model = Some(m.clone());
            PumpAction::None
        }
        AcpEvent::Models(m) => {
            if !m.current_id.is_empty() {
                let prev_id = s.models.as_ref().map(|cur| cur.current_id.as_str()).filter(|s| !s.is_empty());
                clear_usage_size_on_model_change(prev_id, &m.current_id, &mut s.usage);
            }
            if let Some(name) = m.current_name().map(str::to_owned) {
                clear_usage_size_on_model_change(s.model.as_deref(), &name, &mut s.usage);
                s.model = Some(name);
            }
            s.models = Some(m.clone());
            PumpAction::None
        }
        AcpEvent::CurrentModel(model_id) => {
            let prev_id = s.models.as_ref().map(|m| m.current_id.clone());
            let display = if let Some(m) = s.models.as_mut() {
                m.current_id = model_id.clone();
                m.current_name().map(str::to_owned).unwrap_or_else(|| model_id.clone())
            } else {
                model_id.clone()
            };
            clear_usage_size_on_model_change(
                prev_id.as_deref().filter(|p| !p.is_empty()),
                model_id,
                &mut s.usage,
            );
            clear_usage_size_on_model_change(s.model.as_deref(), &display, &mut s.usage);
            s.model = Some(display);
            PumpAction::None
        }
        AcpEvent::Modes(m) => {
            s.modes = Some(m.clone());
            PumpAction::None
        }
        AcpEvent::CurrentMode(mode_id) => {
            if let Some(m) = s.modes.as_mut() {
                m.current_id = mode_id.clone();
            }
            PumpAction::None
        }
        AcpEvent::ConfigOptions(opts) => {
            s.config_options = opts.clone();
            PumpAction::None
        }
        AcpEvent::Plan(entries) => {
            s.plan = entries.clone();
            PumpAction::None
        }
        AcpEvent::ActivityStatus(_) | AcpEvent::TurnUsage(_) => PumpAction::None,
        AcpEvent::BackgroundJob(update) => {
            if update.running {
                if let Some(existing) = s.background_jobs.iter_mut().find(|j| {
                    j.id == update.id
                        || (update.tool_call_id.is_some() && j.tool_call_id == update.tool_call_id)
                }) {
                    existing.id = update.id.clone();
                    if update.tool_call_id.is_some() {
                        existing.tool_call_id = update.tool_call_id.clone();
                    }
                    if update.label.is_some() {
                        existing.label = update.label.clone();
                    }
                    if update.kind.is_some() {
                        existing.kind = update.kind.clone();
                    }
                    existing.running = true;
                } else {
                    s.background_jobs.push(update.clone());
                }
            } else {
                s.background_jobs.retain(|j| {
                    j.id != update.id
                        && !(update.tool_call_id.is_some() && j.tool_call_id == update.tool_call_id)
                });
            }
            PumpAction::None
        }
        AcpEvent::AvailableCommands(cmds) => {
            s.commands = cmds.clone();
            PumpAction::None
        }
        AcpEvent::Usage(next) => {
            let prev_size = s.usage.and_then(|u| u.size);
            s.usage = Some(ContextUsage { used: next.used, size: next.size.or(prev_size) });
            PumpAction::None
        }
        AcpEvent::UserChunk(chunk) => {
            s.replay.push_user_chunk(chunk);
            PumpAction::None
        }
        AcpEvent::TextChunk(chunk) => {
            s.last_outage = None;
            s.replay.push_assistant(chunk);
            PumpAction::None
        }
        AcpEvent::ThoughtChunk(chunk) => {
            s.last_outage = None;
            s.replay.push_thought(chunk);
            PumpAction::None
        }
        AcpEvent::ToolCall(tc) => {
            s.last_outage = None;
            s.replay.push_tool_call(tc.clone());
            if !matches!(tc.status, crate::acp::ToolStatus::Pending | crate::acp::ToolStatus::InProgress) {
                s.prune_permissions_for_tool(&tc.id);
            }
            PumpAction::None
        }
        AcpEvent::ToolCallUpdate(patch) => {
            s.last_outage = None;
            s.replay.apply_tool_patch(patch);
            if patch
                .status
                .is_some_and(|st| !matches!(st, crate::acp::ToolStatus::Pending | crate::acp::ToolStatus::InProgress))
            {
                s.prune_permissions_for_tool(&patch.id);
            }
            PumpAction::None
        }
        AcpEvent::PermissionRequest(req) => {
            s.push_permission(req.clone());
            PumpAction::None
        }
        AcpEvent::ElicitationRequest(req) => {
            s.push_elicitation(req.clone());
            PumpAction::None
        }
        AcpEvent::TurnDone { stop_reason, error } => {
            s.replay.push_turn_done(stop_reason.clone(), error.clone());
            s.pending_permissions.clear();
            s.pending_elicitations.clear();
            if let Some(err) = error {
                s.last_error = Some(err.clone());
                if let Some(sig) = crate::outage::classify_error_text(err) {
                    s.last_outage = Some(sig);
                }
            } else {
                s.last_outage = None;
            }
            let cancelled = stop_reason.as_deref() == Some("cancelled");
            let had_error = error.is_some();
            if s.status != DaemonStatus::Exited {
                s.status = DaemonStatus::Idle;
                if let Some(fallback) = s.pending_steer_fallback.take() {
                    return PumpAction::DispatchSteerFallback(fallback);
                }
                if !s.steering_in_flight.is_empty() {
                    return PumpAction::None;
                }
                let force = std::mem::take(&mut s.force_dispatch_on_cancel);
                if (force || (!had_error && !cancelled)) && !s.queued_prompts.is_empty() {
                    return PumpAction::DispatchNextQueued;
                }
            }
            PumpAction::None
        }
        AcpEvent::SteerCompleted { prompt_required, error } => {
            let item = s.steering_in_flight.pop_front();
            if let Some(err) = error {
                s.last_error = Some(err.clone());
                if let Some(sig) = crate::outage::classify_error_text(err) {
                    s.last_outage = Some(sig);
                }
                return PumpAction::None;
            }
            if *prompt_required {
                if let Some(item) = item {
                    if s.status == DaemonStatus::Idle {
                        return PumpAction::DispatchSteerFallback(item);
                    }
                    if s.status != DaemonStatus::Exited {
                        s.pending_steer_fallback = Some(item);
                    }
                }
                return PumpAction::None;
            }
            if s.status == DaemonStatus::Idle && s.steering_in_flight.is_empty() && !s.queued_prompts.is_empty() {
                return PumpAction::DispatchNextQueued;
            }
            PumpAction::None
        }
        AcpEvent::OutageNotice(sig) => {
            s.last_outage = Some(sig.clone());
            PumpAction::None
        }
        AcpEvent::Error(msg) => {
            s.last_error = Some(msg.clone());
            if let Some(sig) = crate::outage::classify_error_text(msg) {
                s.last_outage = Some(sig);
            }
            PumpAction::None
        }
        AcpEvent::Exited { code, stderr } => {
            s.status = DaemonStatus::Exited;
            s.exit_code = *code;
            s.exit_stderr = stderr.clone();
            if s.last_outage.is_none() {
                s.last_outage = crate::outage::classify_error_text(stderr);
            }
            s.pending_permissions.clear();
            s.pending_elicitations.clear();
            s.background_jobs.clear();
            s.queued_prompts.clear();
            s.force_dispatch_on_cancel = false;
            s.steering_in_flight.clear();
            s.pending_steer_fallback = None;
            PumpAction::None
        }
        AcpEvent::QueuedPromptDispatched { .. }
        | AcpEvent::FileModified { .. }
        | AcpEvent::DaemonDisconnected => PumpAction::None,
    }
}

fn send_queued_blocks(
    shared: &Shared,
    daemon_id: &str,
    slot: &SessionSlot,
    acp_client: &AcpClient,
    blocks: &[PromptBlock],
) {
    if let Err(e) = acp_client.send_prompt_blocks(blocks) {
        {
            let mut s = slot.lock();
            if s.status == DaemonStatus::Running {
                s.status = DaemonStatus::Idle;
            }
            s.last_error = Some(e.clone());
        }
        shared.broadcast_session_event(slot, daemon_id, &AcpEvent::TurnDone { stop_reason: None, error: Some(e) });
    }
}

fn dispatch_steer_fallback(shared: &Shared, daemon_id: &str, slot: &SessionSlot, item: DaemonQueuedPrompt) {
    let acp_client = {
        let mut s = slot.lock();
        if s.status != DaemonStatus::Idle {
            return;
        }
        s.status = DaemonStatus::Running;
        s.last_error = None;
        s.last_outage = None;
        s.pending_permissions.clear();
        s.pending_elicitations.clear();
        s.client.clone()
    };
    send_queued_blocks(shared, daemon_id, slot, &acp_client, &item.blocks);
}

fn dispatch_next_queued(shared: &Shared, daemon_id: &str, slot: &SessionSlot) {
    let popped = {
        let mut s = slot.lock();
        if s.status != DaemonStatus::Idle || s.queued_prompts.is_empty() {
            return;
        }
        let item = s.queued_prompts.remove(0);
        s.status = DaemonStatus::Running;
        s.last_error = None;
        s.last_outage = None;
        s.pending_permissions.clear();
        s.pending_elicitations.clear();
        s.replay.push_user_prompt(item.text.clone(), item.attachments.clone());
        let client = s.client.clone();
        let ev = AcpEvent::QueuedPromptDispatched {
            queued_id: item.id,
            text: item.text.clone(),
            attachments: item.attachments.clone(),
        };
        (client, item, ev)
    };
    let (acp_client, item, dispatched_ev) = popped;
    shared.broadcast_session_event(slot, daemon_id, &dispatched_ev);
    send_queued_blocks(shared, daemon_id, slot, &acp_client, &item.blocks);
}

// ---------------------------------------------------------------------------
// Client side (mirroring `src/pty.rs`)
// ---------------------------------------------------------------------------

struct Waiting {
    reply: mpsc::Sender<Value>,
    output: Option<EventSender>,
}

struct Conn {
    writer: Mutex<Box<dyn Write + Send>>,
    next_id: AtomicU64,
    waiting: Mutex<HashMap<u64, Waiting>>,
    sessions: Mutex<HashMap<String, Vec<EventSender>>>,
    dead: AtomicBool,
    supports_ssh_spawn: AtomicBool,
    cleanup: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Some(cb) = self.cleanup.get_mut().ok().and_then(Option::take) {
            cb();
        }
    }
}

fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Conn {
    fn open(stream: UnixStream) -> io::Result<Arc<Conn>> {
        let reader = stream.try_clone()?;
        let shutdown_stream = stream.try_clone()?;
        let cleanup: Box<dyn FnOnce() + Send> = Box::new(move || {
            let _ = shutdown_stream.shutdown(std::net::Shutdown::Both);
        });
        Self::open_io(Box::new(reader), Box::new(stream), Some(cleanup))
    }

    fn shutdown(&self) {
        self.dead.store(true, Ordering::SeqCst);
        if let Some(cb) = locked(&self.cleanup).take() {
            cb();
        }
    }

    fn open_io(
        mut reader: Box<dyn Read + Send>,
        writer: Box<dyn Write + Send>,
        cleanup: Option<Box<dyn FnOnce() + Send>>,
    ) -> io::Result<Arc<Conn>> {
        let conn = Arc::new(Conn {
            writer: Mutex::new(writer),
            next_id: AtomicU64::new(0),
            waiting: Mutex::new(HashMap::new()),
            sessions: Mutex::new(HashMap::new()),
            dead: AtomicBool::new(false),
            supports_ssh_spawn: AtomicBool::new(false),
            cleanup: Mutex::new(cleanup),
        });
        let c = conn.clone();
        thread::Builder::new().name("acp-client".into()).spawn(move || {
            while let Ok(msg) = read_frame(&mut reader) {
                c.dispatch(msg);
            }
            eprintln!("rivet: lost the acp daemon; notifying open agent tabs to reconnect");
            c.dead.store(true, Ordering::SeqCst);
            locked(&c.waiting).clear();
            let drained: Vec<Vec<EventSender>> = locked(&c.sessions).drain().map(|(_, v)| v).collect();
            for views in drained {
                for tx in views {
                    let _ = tx.try_send(AcpEvent::DaemonDisconnected);
                }
            }
            if let Some(cb) = locked(&c.cleanup).take() {
                cb();
            }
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
                let _ = tx.try_send(event.clone());
            }
        } else if let Some(views) = sessions.get_mut(daemon_id) {
            let mut ev = Some(event);
            let mut left = views.len();
            views.retain(|tx| {
                left -= 1;
                let item = if left == 0 { ev.take().unwrap() } else { ev.as_ref().unwrap().clone() };
                !matches!(tx.try_send(item), Err(tokio::sync::mpsc::error::TrySendError::Closed(_)))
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
        let mut w = locked(&self.writer);
        let _ = w.write_all(&encode(msg));
        let _ = w.flush();
    }

    fn request(&self, mut msg: Value, output: Option<EventSender>) -> Result<Value, String> {
        if self.dead.load(Ordering::SeqCst) {
            return Err("the acp daemon is gone".into());
        }
        let id = self.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        msg["id"] = id.into();
        let (reply, answer) = mpsc::channel();
        locked(&self.waiting).insert(id, Waiting { reply, output });
        let write_res = {
            let mut w = locked(&self.writer);
            w.write_all(&encode(&msg)).and_then(|()| w.flush())
        };
        if let Err(e) = write_res {
            locked(&self.waiting).remove(&id);
            return Err(e.to_string());
        }
        let reply = answer.recv_timeout(REPLY_TIMEOUT).map_err(|e| match e {
            mpsc::RecvTimeoutError::Timeout => "the acp daemon did not answer".to_owned(),
            mpsc::RecvTimeoutError::Disconnected => "the acp daemon closed the connection".to_owned(),
        })?;
        if reply["ok"] == true {
            Ok(reply)
        } else {
            Err(reply["error"].as_str().unwrap_or("the acp daemon refused").to_owned())
        }
    }
}

static CONNS: LazyLock<Mutex<HashMap<HostTarget, Arc<Conn>>>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn conn() -> io::Result<Arc<Conn>> {
    conn_for(&HostTarget::Local)
}

fn conn_for(target: &HostTarget) -> io::Result<Arc<Conn>> {
    if let Some(c) = locked(&CONNS)
        .get(target)
        .filter(|c| !c.dead.load(Ordering::SeqCst))
        .cloned()
    {
        return Ok(c);
    }
    let fresh = match target {
        HostTarget::Local => connect()?,
        HostTarget::Ssh { host, remote_bin } => connect_ssh(host, remote_bin.as_deref())?,
    };
    let mut map = locked(&CONNS);
    if let Some(existing) = map.get(target).filter(|c| !c.dead.load(Ordering::SeqCst)).cloned() {
        return Ok(existing);
    }
    map.insert(target.clone(), fresh.clone());
    Ok(fresh)
}

/// Drops any cached connection to `target` (e.g. when a user removes a remote
/// machine or explicitly forces a fresh reconnect).
pub fn disconnect_target(target: &HostTarget) {
    if let Some(conn) = locked(&CONNS).remove(target) {
        conn.shutdown();
    }
}

fn connect_ssh(host: &str, remote_bin: Option<&str>) -> io::Result<Arc<Conn>> {
    let crate::remote::SshBridge { reader, writer, cleanup, stderr } =
        crate::remote::open_ssh_bridge(host, remote_bin)?;
    let conn = Conn::open_io(reader, writer, Some(cleanup))?;
    let hello = conn
        .request(
            json!({ "type": "hello", "version": PROTOCOL_VERSION, "remote": true }),
            None,
        )
        .map_err(|e| {
            conn.shutdown();
            thread::sleep(Duration::from_millis(30));
            let detail = crate::remote::read_stderr_tail(&stderr);
            if detail.is_empty() {
                io::Error::other(format!("SSH handshake with `{host}` failed: {e}"))
            } else {
                io::Error::other(format!("SSH handshake with `{host}` failed: {e} ({detail})"))
            }
        })?;
    if decide_hello(&hello) != HelloDecision::Compatible {
        conn.shutdown();
        let server_ver = hello["version"].as_u64().unwrap_or(0);
        return Err(io::Error::other(format!(
            "Remote rivet on `{host}` uses acpd protocol v{server_ver}, incompatible with local v{PROTOCOL_VERSION}"
        )));
    }
    Ok(conn)
}

/// Evaluates a daemon `"hello"` response against this client's supported protocol
/// range, deciding whether to reuse, drain, replace, or keep the live daemon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HelloDecision {
    /// Compatible protocol version — reuse this daemon connection directly.
    Compatible,
    /// Incompatible version with 0 live sessions — safe to drain or SIGTERM.
    ReplaceIdle { pid: Option<i32> },
    /// Incompatible version with live sessions — NEVER SIGTERM; ask it to drain
    /// (unlink main socket so a fresh daemon can start while old sessions finish).
    DrainLive,
}

fn decide_hello(hello: &Value) -> HelloDecision {
    let server_ver = hello["version"].as_u64().unwrap_or(0) as u32;
    let server_min = hello["min_version"].as_u64().map_or(server_ver, |v| v as u32);
    let compatible = server_ver >= MIN_COMPATIBLE_PROTOCOL_VERSION && PROTOCOL_VERSION >= server_min;
    if compatible {
        return HelloDecision::Compatible;
    }
    let alive = hello["alive"].as_u64().unwrap_or(0);
    if alive > 0 {
        HelloDecision::DrainLive
    } else {
        HelloDecision::ReplaceIdle { pid: hello["pid"].as_u64().map(|p| p as i32) }
    }
}

fn connect() -> io::Result<Arc<Conn>> {
    for _ in 0..3 {
        let conn = Conn::open(dial()?)?;
        match conn.request(json!({ "type": "hello", "version": PROTOCOL_VERSION }), None) {
            Ok(hello) => match decide_hello(&hello) {
                HelloDecision::Compatible => {
                    conn.supports_ssh_spawn
                        .store(hello["supports_ssh_spawn"].as_bool().unwrap_or(false), Ordering::Relaxed);
                    return Ok(conn);
                }
                HelloDecision::ReplaceIdle { pid } => {
                    if conn.request(json!({ "type": "drain" }), None).is_err() {
                        if let Some(pid) = pid {
                            stop_daemon(pid);
                        }
                    }
                }
                HelloDecision::DrainLive => {
                    // Never SIGTERM a daemon that still hosts active agent turns.
                    // Ask it to drain (unlink main socket) so a new daemon can serve
                    // future tabs while existing sessions finish cleanly; if it predates
                    // `drain`, keep the connection rather than killing live sessions.
                    if conn.request(json!({ "type": "drain" }), None).is_err() {
                        eprintln!(
                            "rivet: older acp daemon has live sessions and predates drain; reusing without killing sessions"
                        );
                        return Ok(conn);
                    }
                }
            },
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
    host: HostTarget,
    daemon_id: String,
    resolved_harness: String,
    supports_steering: AtomicBool,
    killed: AtomicBool,
}

impl DaemonHandle {
    pub fn spawn_with_mode(
        cwd: &str,
        program: &str,
        args: &[String],
        command: &str,
        mcp_servers: Vec<McpServerConfig>,
        start_mode: SessionStartMode,
    ) -> Result<(Self, EventReceiver), String> {
        Self::spawn_on_target(&HostTarget::Local, cwd, program, args, command, mcp_servers, start_mode)
    }

    /// Spawns a coding agent directly on an OpenSSH host inside the local `acpd`.
    /// Returns `Ok(None)` if an older already-running local `acpd` does not yet
    /// advertise `supports_ssh_spawn`, so the caller can fall back to an in-process
    /// SSH child without disrupting running local agent tabs.
    pub fn spawn_ssh_with_mode(
        ssh_host: &str,
        remote_cwd: &str,
        program: &str,
        args: &[String],
        command: &str,
        start_mode: SessionStartMode,
    ) -> Result<Option<(Self, EventReceiver)>, String> {
        let conn = conn().map_err(|e| format!("Could not reach acp daemon: {e}"))?;
        if !conn.supports_ssh_spawn.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let (tx, rx) = event_channel();
        let reply = conn.request(
            json!({
                "type": "spawn",
                "ssh_host": ssh_host,
                "cwd": remote_cwd,
                "program": program,
                "args": args,
                "command": command,
                "mcp_servers": [],
                "resume_session": start_mode.session_id(),
                "start_mode": start_mode,
            }),
            Some(tx),
        )?;
        let daemon_id = reply["daemon_id"].as_str().ok_or("acpd spawn returned no daemon_id")?.to_owned();
        let resolved_harness = reply["resolved_harness"].as_str().unwrap_or_default().to_owned();
        let supports_steering = reply["supports_steering"].as_bool().unwrap_or(false);
        Ok(Some((
            Self {
                conn,
                host: HostTarget::ssh(ssh_host, None),
                daemon_id,
                resolved_harness,
                supports_steering: AtomicBool::new(supports_steering),
                killed: AtomicBool::new(false),
            },
            rx,
        )))
    }

    pub fn spawn_on_target(
        target: &HostTarget,
        cwd: &str,
        program: &str,
        args: &[String],
        command: &str,
        mcp_servers: Vec<McpServerConfig>,
        start_mode: SessionStartMode,
    ) -> Result<(Self, EventReceiver), String> {
        let conn = conn_for(target).map_err(|e| format!("Could not reach acp daemon ({}): {e}", target.display_name()))?;
        Self::spawn_on_with_mode_for(conn, target.clone(), cwd, program, args, command, mcp_servers, start_mode)
    }

    #[cfg(test)]
    fn spawn_on(
        conn: Arc<Conn>,
        cwd: &str,
        program: &str,
        args: &[String],
        command: &str,
        mcp_servers: Vec<McpServerConfig>,
        resume_session: Option<String>,
    ) -> Result<(Self, EventReceiver), String> {
        Self::spawn_on_with_mode_for(
            conn,
            HostTarget::Local,
            cwd,
            program,
            args,
            command,
            mcp_servers,
            SessionStartMode::from_resume(resume_session),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_on_with_mode_for(
        conn: Arc<Conn>,
        host: HostTarget,
        cwd: &str,
        program: &str,
        args: &[String],
        command: &str,
        mcp_servers: Vec<McpServerConfig>,
        start_mode: SessionStartMode,
    ) -> Result<(Self, EventReceiver), String> {
        let (tx, rx) = event_channel();
        let reply = conn.request(
            json!({
                "type": "spawn",
                "cwd": cwd,
                "program": program,
                "args": args,
                "command": command,
                "mcp_servers": mcp_servers,
                "resume_session": start_mode.session_id(),
                "start_mode": start_mode,
            }),
            Some(tx),
        )?;
        let daemon_id = reply["daemon_id"].as_str().ok_or("acpd spawn returned no daemon_id")?.to_owned();
        let resolved_harness = reply["resolved_harness"].as_str().unwrap_or_default().to_owned();
        let supports_steering = reply["supports_steering"].as_bool().unwrap_or(false);
        Ok((
            Self {
                conn,
                host,
                daemon_id,
                resolved_harness,
                supports_steering: AtomicBool::new(supports_steering),
                killed: AtomicBool::new(false),
            },
            rx,
        ))
    }

    pub fn attach(daemon_id: &str) -> Result<(Self, AttachedSession, EventReceiver), String> {
        Self::attach_on_target(&HostTarget::Local, daemon_id)
    }

    pub fn attach_on_target(
        target: &HostTarget,
        daemon_id: &str,
    ) -> Result<(Self, AttachedSession, EventReceiver), String> {
        let conn = conn_for(target).map_err(|e| format!("Could not reach acp daemon ({}): {e}", target.display_name()))?;
        Self::attach_on_for(conn, target.clone(), daemon_id)
    }

    #[cfg(test)]
    fn attach_on(
        conn: Arc<Conn>,
        daemon_id: &str,
    ) -> Result<(Self, AttachedSession, EventReceiver), String> {
        Self::attach_on_for(conn, HostTarget::Local, daemon_id)
    }

    fn attach_on_for(
        conn: Arc<Conn>,
        host: HostTarget,
        daemon_id: &str,
    ) -> Result<(Self, AttachedSession, EventReceiver), String> {
        let (tx, rx) = event_channel();
        let reply = conn.request(json!({ "type": "attach", "daemon_id": daemon_id }), Some(tx))?;
        let snapshot: AttachedSession =
            serde_json::from_value(reply["snapshot"].clone()).map_err(|e| format!("Invalid attach snapshot: {e}"))?;
        let handle = Self {
            conn,
            host,
            daemon_id: snapshot.daemon_id.clone(),
            resolved_harness: snapshot.resolved_harness.clone(),
            supports_steering: AtomicBool::new(snapshot.supports_steering),
            killed: AtomicBool::new(false),
        };
        Ok((handle, snapshot, rx))
    }

    pub fn host(&self) -> &HostTarget {
        &self.host
    }

    pub fn daemon_id(&self) -> &str {
        &self.daemon_id
    }

    pub fn resolved_harness(&self) -> &str {
        &self.resolved_harness
    }

    pub fn supports_steering(&self) -> bool {
        self.supports_steering.load(Ordering::Relaxed)
    }

    pub fn refresh_supports_steering(&self) -> bool {
        if let Ok(reply) = self.conn.request(
            json!({
                "type": "session_caps",
                "daemon_id": self.daemon_id,
            }),
            None,
        ) {
            let v = reply["supports_steering"].as_bool().unwrap_or(false);
            self.supports_steering.store(v, Ordering::Relaxed);
            return v;
        }
        self.supports_steering.load(Ordering::Relaxed)
    }

    pub fn capabilities(&self) -> HarnessCapabilities {
        if let Ok(reply) = self.conn.request(
            json!({
                "type": "session_caps",
                "daemon_id": self.daemon_id,
            }),
            None,
        ) {
            if let Ok(caps) = serde_json::from_value::<HarnessCapabilities>(reply["capabilities"].clone()) {
                self.supports_steering.store(caps.steering, Ordering::Relaxed);
                return caps;
            }
        }
        HarnessCapabilities { steering: self.supports_steering(), ..Default::default() }
    }

    pub fn list_sessions(
        &self,
        cwd: &str,
        cursor: Option<&str>,
    ) -> Result<crate::acp_sessions::SessionListPage, String> {
        let mut msg = json!({
            "type": "list_sessions",
            "daemon_id": self.daemon_id,
            "cwd": cwd,
        });
        if let Some(c) = cursor.filter(|s| !s.is_empty()) {
            msg["cursor"] = Value::String(c.to_owned());
        }
        let reply = self.conn.request(msg, None)?;
        serde_json::from_value(reply["page"].clone()).map_err(|e| format!("bad session list: {e}"))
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

    pub fn remove_user_prompt(&self, rev_index: usize, text: &str) {
        self.conn.send(&json!({
            "type": "remove_user_prompt",
            "daemon_id": self.daemon_id,
            "rev_index": rev_index,
            "text": text,
        }));
    }

    pub fn force_queued(&self, queued_id: u64, mode: QueueForceMode) -> Result<(), String> {
        let mode_str = match mode {
            QueueForceMode::Steer => "steer",
            QueueForceMode::Interrupt => "interrupt",
        };
        self.conn
            .request(
                json!({
                    "type": "force_queued",
                    "daemon_id": self.daemon_id,
                    "queued_id": queued_id,
                    "mode": mode_str,
                }),
                None,
            )
            .map(|_| ())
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

    pub fn set_model(&self, config_id: Option<&str>, model_id: &str) -> Result<(), String> {
        self.conn
            .request(
                json!({
                    "type": "set_model",
                    "daemon_id": self.daemon_id,
                    "config_id": config_id,
                    "model_id": model_id,
                }),
                None,
            )
            .map(|_| ())
    }

    pub fn set_config_option(&self, config_id: &str, value: &str) -> Result<(), String> {
        self.conn
            .request(
                json!({
                    "type": "set_config_option",
                    "daemon_id": self.daemon_id,
                    "config_id": config_id,
                    "value": value,
                }),
                None,
            )
            .map(|_| ())
    }

    pub fn reconnect_mcp(&self, server_name: &str) -> Result<(), String> {
        self.conn
            .request(
                json!({
                    "type": "reconnect_mcp",
                    "daemon_id": self.daemon_id,
                    "server_name": server_name,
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

    /// Unsubscribes this client from the session while leaving the agent running
    /// inside `acpd` (used when closing a remote tab locally).
    pub fn detach(&self) {
        self.conn.send(&json!({
            "type": "detach",
            "daemon_id": self.daemon_id,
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

/// Lists every workspace tab with `acceptRemote: true` on `target`, together
/// with any live/exited ACP sessions running in those tabs.
pub fn list_remote_tabs(target: &HostTarget) -> io::Result<RemoteHostSnapshot> {
    let reply = conn_for(target)?
        .request(json!({ "type": "list_remote_tabs" }), None)
        .map_err(io::Error::other)?;
    serde_json::from_value(reply["remote"].clone()).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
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

    fn next_ev(rx: &mut EventReceiver) -> AcpEvent {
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
        let shared: Shared = Arc::new(DaemonState::default());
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
            Vec::new(),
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
        conn1.shutdown();
        drop(conn1);

        // Wait for both turn 1 and the auto-dispatched queued turn 2 to complete while no UI is connected.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let done = {
                let slot = shared.get_session(&daemon_id).expect("session still alive in daemon");
                let s = slot.lock();
                s.status == DaemonStatus::Idle
                    && s.queued_prompts.is_empty()
                    && s.replay.items.iter().filter(|e| matches!(e.item, ReplayItem::TurnDone { .. })).count() == 2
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
        while shared.get_session(&daemon_id).is_some() {
            assert!(Instant::now() < deadline, "kill did not remove session");
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn pending_permission_survives_disconnect_and_reattaches() {
        let shared: Shared = Arc::new(DaemonState::default());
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
            Vec::new(),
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
        conn1.shutdown();
        drop(conn1);

        // Wait until the daemon captures the pending permission request.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if shared
                .get_session(&daemon_id)
                .is_some_and(|slot| {
                    let s = slot.lock();
                    s.status == DaemonStatus::Permission && !s.pending_permissions.is_empty()
                })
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
            diffs: Vec::new(),
            locations: Vec::new(),
        });
        log.apply_tool_patch(&ToolCallPatch {
            id: "t1".into(),
            title: None,
            name: None,
            kind: None,
            status: Some(crate::acp::ToolStatus::Completed),
            output: Some("done".into()),
            raw_input: None,
            diffs: None,
            locations: None,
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
    fn replay_log_remove_user_prompt_matches_reverse_ordinal_and_text() {
        let mut log = ReplayLog::new(1024 * 1024);
        log.push_user_chunk("replayed ");
        log.push_user_chunk("first");
        log.push_assistant("reply 1");
        log.push_user_prompt("second".into(), None);
        log.push_assistant("reply 2");

        // Text mismatch does not remove the wrong bubble.
        assert!(!log.remove_user_prompt(0, "wrong"));
        assert_eq!(log.snapshot().len(), 4);

        // rev_index 1 targets the older coalesced UserChunk bubble while keeping replies intact.
        assert!(log.remove_user_prompt(1, "replayed first"));
        let items = log.snapshot();
        assert_eq!(items.len(), 3);
        assert!(matches!(&items[0], ReplayItem::Assistant { text } if text == "reply 1"));
        assert!(matches!(&items[1], ReplayItem::UserPrompt { text, .. } if text == "second"));
        assert!(matches!(&items[2], ReplayItem::Assistant { text } if text == "reply 2"));

        // rev_index 0 now removes the remaining UserPrompt bubble.
        assert!(log.remove_user_prompt(0, "second"));
        let items = log.snapshot();
        assert_eq!(items.len(), 2);
        assert!(matches!(&items[0], ReplayItem::Assistant { text } if text == "reply 1"));
        assert!(matches!(&items[1], ReplayItem::Assistant { text } if text == "reply 2"));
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
            Vec::new(),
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
        conn1.shutdown();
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
        conn2.shutdown();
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

    #[test]
    fn force_queued_uses_native_steering_when_supported_and_falls_back_on_prompt_required() {
        let shared: Shared = Arc::new(DaemonState::default());
        let conn = connect_in_memory(&shared);

        // Mock omp-like ACP server advertising `_meta.steering.supported: true`.
        // Turn 1 holds open until `_session/steering` arrives, injects it mid-turn, then completes.
        // Turn 2 finishes before `_session/steering` responds with `promptRequired`, verifying fallback.
        let mock_script = r#"
            turn1_id=""
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"omp"},"_meta":{"steering":{"supported":true}}}}'
                        ;;
                    *'"method":"session/new"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_omp_steer"}}'
                        ;;
                    *'"method":"session/prompt"'*'"text":"turn 1"'*)
                        turn1_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"working on turn 1"}}}}'
                        ;;
                    *'"method":"_session/steering"'*'"text":"pivot now"'*)
                        req_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"outcome":"injected","queue":"steering"}}\n' "$req_id"
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"pivoted mid-turn"}}}}'
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$turn1_id"
                        ;;
                    *'"method":"session/prompt"'*'"text":"turn 2"'*)
                        turn2_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"turn 2"}}}}'
                        ;;
                    *'"method":"_session/steering"'*'"text":"race steer"'*)
                        req_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                        # Turn 2 finishes right before steering lands -> promptRequired!
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$turn2_id"
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"outcome":"promptRequired","queue":"steering"}}\n' "$req_id"
                        ;;
                    *'"method":"session/prompt"'*'"text":"race steer"'*)
                        req_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"fallback prompt ran"}}}}'
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$req_id"
                        ;;
                esac
            done
        "#;

        let (handle, mut rx) = DaemonHandle::spawn_on(
            conn.clone(),
            "/tmp",
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "omp acp",
            Vec::new(),
            None,
        )
        .expect("spawn omp-like session");
        assert!(matches!(next_ev(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "sess_omp_steer"));
        assert!(handle.refresh_supports_steering());

        // 1. Mid-turn steer: injects without cancelling turn 1.
        handle
            .send_prompt("turn 1", None, &[PromptBlock::Text("turn 1".into())])
            .expect("send turn 1");
        assert_eq!(next_ev(&mut rx), AcpEvent::ThoughtChunk("working on turn 1".into()));
        handle
            .enqueue_prompt(&DaemonQueuedPrompt {
                id: 101,
                text: "pivot now".into(),
                attachments: None,
                blocks: vec![PromptBlock::Text("pivot now".into())],
                queued_at_ms: 1.0,
            })
            .expect("enqueue pivot");
        handle.force_queued(101, QueueForceMode::Steer).expect("force steer");

        assert!(matches!(
            next_ev(&mut rx),
            AcpEvent::QueuedPromptDispatched { queued_id: 101, ref text, .. } if text == "pivot now"
        ));
        assert_eq!(next_ev(&mut rx), AcpEvent::SteerCompleted { prompt_required: false, error: None });
        assert_eq!(next_ev(&mut rx), AcpEvent::TextChunk("pivoted mid-turn".into()));
        assert_eq!(next_ev(&mut rx), AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None });

        // 2. Turn-end race (`promptRequired`): daemon automatically dispatches as a normal prompt.
        handle
            .send_prompt("turn 2", None, &[PromptBlock::Text("turn 2".into())])
            .expect("send turn 2");
        assert_eq!(next_ev(&mut rx), AcpEvent::ThoughtChunk("turn 2".into()));
        handle
            .enqueue_prompt(&DaemonQueuedPrompt {
                id: 102,
                text: "race steer".into(),
                attachments: None,
                blocks: vec![PromptBlock::Text("race steer".into())],
                queued_at_ms: 2.0,
            })
            .expect("enqueue race steer");
        handle.force_queued(102, QueueForceMode::Steer).expect("force race steer");

        assert!(matches!(
            next_ev(&mut rx),
            AcpEvent::QueuedPromptDispatched { queued_id: 102, ref text, .. } if text == "race steer"
        ));
        assert_eq!(next_ev(&mut rx), AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None });
        assert_eq!(next_ev(&mut rx), AcpEvent::SteerCompleted { prompt_required: true, error: None });
        assert_eq!(next_ev(&mut rx), AcpEvent::TextChunk("fallback prompt ran".into()));
        assert_eq!(next_ev(&mut rx), AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None });

        handle.kill();
    }

    #[test]
    fn force_queued_cancels_and_dispatches_when_steering_unsupported() {
        let shared: Shared = Arc::new(DaemonState::default());
        let conn = connect_in_memory(&shared);

        // Mock agy-like ACP server without `_meta.steering`.
        let mock_script = r#"
            active_id=""
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"Antigravity ACP Server"}}}'
                        ;;
                    *'"method":"session/new"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_agy"}}'
                        ;;
                    *'"method":"session/prompt"'*'"text":"slow work"'*)
                        active_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"running slow"}}}}'
                        ;;
                    *'"method":"session/cancel"'*)
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$active_id"
                        ;;
                    *'"method":"session/prompt"'*'"text":"urgent fix"'*)
                        req_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"fixed immediately"}}}}'
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$req_id"
                        ;;
                esac
            done
        "#;

        let (handle, mut rx) = DaemonHandle::spawn_on(
            conn.clone(),
            "/tmp",
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "agy acp",
            Vec::new(),
            None,
        )
        .expect("spawn agy-like session");
        assert!(matches!(next_ev(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "sess_agy"));
        assert!(!handle.refresh_supports_steering());

        handle
            .send_prompt("slow work", None, &[PromptBlock::Text("slow work".into())])
            .expect("send slow work");
        assert_eq!(next_ev(&mut rx), AcpEvent::ThoughtChunk("running slow".into()));

        handle
            .enqueue_prompt(&DaemonQueuedPrompt {
                id: 201,
                text: "urgent fix".into(),
                attachments: None,
                blocks: vec![PromptBlock::Text("urgent fix".into())],
                queued_at_ms: 1.0,
            })
            .expect("enqueue urgent fix");

        // Force-pushing cancels the active turn and immediately dispatches the queued prompt.
        handle.force_queued(201, QueueForceMode::Interrupt).expect("force cancel+dispatch");

        assert_eq!(next_ev(&mut rx), AcpEvent::TurnDone { stop_reason: Some("cancelled".into()), error: None });
        assert!(matches!(
            next_ev(&mut rx),
            AcpEvent::QueuedPromptDispatched { queued_id: 201, ref text, .. } if text == "urgent fix"
        ));
        assert_eq!(next_ev(&mut rx), AcpEvent::TextChunk("fixed immediately".into()));
        assert_eq!(next_ev(&mut rx), AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None });

        handle.kill();
    }

    #[test]
    fn force_queued_interrupt_cancels_even_when_steering_is_supported() {
        let shared: Shared = Arc::new(DaemonState::default());
        let conn = connect_in_memory(&shared);

        let mock_script = r#"
            active_id=""
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"omp"},"_meta":{"steering":{"supported":true}}}}'
                        ;;
                    *'"method":"session/new"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_omp_force"}}'
                        ;;
                    *'"method":"session/prompt"'*'"text":"long task"'*)
                        active_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"working"}}}}'
                        ;;
                    *'"method":"session/cancel"'*)
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$active_id"
                        ;;
                    *'"method":"session/prompt"'*'"text":"abort and run this"'*)
                        req_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"forced turn ran"}}}}'
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$req_id"
                        ;;
                esac
            done
        "#;

        let (handle, mut rx) = DaemonHandle::spawn_on(
            conn.clone(),
            "/tmp",
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "omp acp",
            Vec::new(),
            None,
        )
        .expect("spawn omp-like session");
        assert!(matches!(next_ev(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "sess_omp_force"));
        assert!(handle.refresh_supports_steering());

        handle
            .send_prompt("long task", None, &[PromptBlock::Text("long task".into())])
            .expect("send long task");
        assert_eq!(next_ev(&mut rx), AcpEvent::ThoughtChunk("working".into()));

        handle
            .enqueue_prompt(&DaemonQueuedPrompt {
                id: 301,
                text: "abort and run this".into(),
                attachments: None,
                blocks: vec![PromptBlock::Text("abort and run this".into())],
                queued_at_ms: 1.0,
            })
            .expect("enqueue forced prompt");

        // Explicitly choosing Interrupt cancels turn 1 instead of steering.
        handle.force_queued(301, QueueForceMode::Interrupt).expect("explicit interrupt");

        assert_eq!(next_ev(&mut rx), AcpEvent::TurnDone { stop_reason: Some("cancelled".into()), error: None });
        assert!(matches!(
            next_ev(&mut rx),
            AcpEvent::QueuedPromptDispatched { queued_id: 301, ref text, .. } if text == "abort and run this"
        ));
        assert_eq!(next_ev(&mut rx), AcpEvent::TextChunk("forced turn ran".into()));
        assert_eq!(next_ev(&mut rx), AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None });

        handle.kill();
    }

    #[test]
    fn concurrent_permissions_queue_in_order_survive_reattach_and_all_complete() {
        let shared: Shared = Arc::new(DaemonState::default());
        let conn1 = connect_in_memory(&shared);

        // Mock ACP server that sends two concurrent `session/request_permission`
        // requests (like parallel bash calls in `omp`) and only finishes the turn
        // once BOTH request IDs have received responses.
        let mock_script = r#"
            got77=0
            got78=0
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
                        ;;
                    *'"method":"session/new"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_multi_perm"}}'
                        ;;
                    *'"method":"session/prompt"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":77,"method":"session/request_permission","params":{"toolCall":{"toolCallId":"tc_a","title":"$ git log --author=cason"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}'
                        printf '%s\n' '{"jsonrpc":"2.0","id":78,"method":"session/request_permission","params":{"toolCall":{"toolCallId":"tc_b","title":"$ git log --grep=acl"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}'
                        ;;
                    *'"id":77'*)
                        got77=1
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ran-a;"}}}}'
                        if [ "$got77" = "1" ] && [ "$got78" = "1" ]; then
                            printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
                        fi
                        ;;
                    *'"id":78'*)
                        got78=1
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"ran-b;"}}}}'
                        if [ "$got77" = "1" ] && [ "$got78" = "1" ]; then
                            printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
                        fi
                        ;;
                esac
            done
        "#;

        let (handle1, mut rx1) = DaemonHandle::spawn_on(
            conn1,
            "/tmp",
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "omp acp",
            Vec::new(),
            None,
        )
        .expect("spawn");
        let daemon_id = handle1.daemon_id().to_owned();
        assert!(matches!(next_ev(&mut rx1), AcpEvent::Ready { .. }));

        handle1
            .send_prompt("run two git logs", None, &[PromptBlock::Text("run two git logs".into())])
            .expect("send prompt");

        // Wait until both permission requests are buffered in acpd, then disconnect.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if shared
                .get_session(&daemon_id)
                .is_some_and(|slot| {
                    let s = slot.lock();
                    s.status == DaemonStatus::Permission && s.pending_permissions.len() == 2
                })
            {
                break;
            }
            assert!(Instant::now() < deadline, "both permission requests never arrived");
            thread::sleep(Duration::from_millis(15));
        }
        drop(handle1);
        drop(rx1);

        // Reattach: both permissions must be restored in FIFO order.
        let conn2 = connect_in_memory(&shared);
        let (handle2, snap, mut rx2) = DaemonHandle::attach_on(conn2, &daemon_id).expect("reattach");
        assert_eq!(snap.status, DaemonStatus::Permission);
        assert_eq!(snap.pending_permissions.len(), 2);
        assert_eq!(snap.pending_permissions[0].request_id, json!(77));
        assert_eq!(snap.pending_permissions[1].request_id, json!(78));
        assert_eq!(snap.pending_permission.as_ref().map(|p| &p.request_id), Some(&json!(77)));

        // Answering only the first must keep daemon in Permission status until the second is answered.
        handle2.respond_permission(json!(77), Some("allow"));
        assert_eq!(next_ev(&mut rx2), AcpEvent::TextChunk("ran-a;".into()));
        {
            let slot = shared.get_session(&daemon_id).expect("session");
            let sess = slot.lock();
            assert_eq!(sess.status, DaemonStatus::Permission);
            assert_eq!(sess.pending_permissions.len(), 1);
            assert_eq!(sess.pending_permissions[0].request_id, json!(78));
        }

        // Answering the second unblocks the turn to completion.
        handle2.respond_permission(json!(78), Some("allow"));
        assert_eq!(next_ev(&mut rx2), AcpEvent::TextChunk("ran-b;".into()));
        assert_eq!(next_ev(&mut rx2), AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None });
        assert_eq!(shared.get_session(&daemon_id).unwrap().lock().status, DaemonStatus::Idle);

        handle2.kill();
    }

    #[test]
    fn cancel_responds_to_all_queued_permissions_and_tool_completion_prunes_stale() {
        let shared: Shared = Arc::new(DaemonState::default());
        let conn = connect_in_memory(&shared);

        let mock_script = r#"
            c81=0
            c82=0
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
                        ;;
                    *'"method":"session/new"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_cancel_multi"}}'
                        ;;
                    *'"method":"session/prompt"'*'"text":"cancel both"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":81,"method":"session/request_permission","params":{"toolCall":{"toolCallId":"tc_1","title":"cmd 1"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}'
                        printf '%s\n' '{"jsonrpc":"2.0","id":82,"method":"session/request_permission","params":{"toolCall":{"toolCallId":"tc_2","title":"cmd 2"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}'
                        ;;
                    *'"id":81'*)
                        c81=1
                        if [ "$c81" = "1" ] && [ "$c82" = "1" ]; then
                            printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}'
                        fi
                        ;;
                    *'"id":82'*)
                        c82=1
                        if [ "$c81" = "1" ] && [ "$c82" = "1" ]; then
                            printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}'
                        fi
                        ;;
                    *'"method":"session/prompt"'*'"text":"supersede"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":91,"method":"session/request_permission","params":{"toolCall":{"toolCallId":"tc_stale","title":"stale cmd"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}'
                        sleep 0.05
                        printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_stale","status":"failed"}}}'
                        ;;
                esac
            done
        "#;

        let (handle, mut rx) = DaemonHandle::spawn_on(
            conn,
            "/tmp",
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "omp acp",
            Vec::new(),
            None,
        )
        .expect("spawn");
        let daemon_id = handle.daemon_id().to_owned();
        assert!(matches!(next_ev(&mut rx), AcpEvent::Ready { .. }));

        handle
            .send_prompt("cancel both", None, &[PromptBlock::Text("cancel both".into())])
            .expect("send cancel both");
        assert!(matches!(next_ev(&mut rx), AcpEvent::PermissionRequest(p) if p.request_id == json!(81)));
        assert!(matches!(next_ev(&mut rx), AcpEvent::PermissionRequest(p) if p.request_id == json!(82)));

        // Cancel must reply-cancel BOTH queued permissions so the agent unblocks immediately.
        handle.cancel();
        assert_eq!(next_ev(&mut rx), AcpEvent::TurnDone { stop_reason: Some("cancelled".into()), error: None });
        assert_eq!(shared.get_session(&daemon_id).unwrap().lock().status, DaemonStatus::Idle);

        // Next turn: a superseded tool call whose status becomes Failed prunes its pending permission.
        handle
            .send_prompt("supersede", None, &[PromptBlock::Text("supersede".into())])
            .expect("send supersede");
        assert!(matches!(next_ev(&mut rx), AcpEvent::PermissionRequest(p) if p.request_id == json!(91)));
        assert!(matches!(next_ev(&mut rx), AcpEvent::ToolCallUpdate(p) if p.id == "tc_stale"));
        let slot = shared.get_session(&daemon_id).expect("session");
        let sess = slot.lock();
        assert!(sess.pending_permissions.is_empty());
        assert_eq!(sess.status, DaemonStatus::Running);
        drop(sess);

        handle.kill();
    }

    #[test]
    fn enrich_mcp_servers_only_modifies_builtin_rivet_server() {
        let servers = vec![
            McpServerConfig::Http {
                name: "rivet".into(),
                url: "http://127.0.0.1:41779/mcp?tab=4".into(),
                headers: vec![("X-Rivet-Tab".into(), "4".into())],
            },
            McpServerConfig::Http {
                name: "linear".into(),
                url: "https://mcp.linear.app/mcp".into(),
                headers: vec![("Authorization".into(), "Bearer tok".into())],
            },
            McpServerConfig::Stdio {
                name: "context7".into(),
                command: "npx".into(),
                args: vec!["-y".into(), "@upstash/context7-mcp".into()],
                env: Vec::new(),
            },
        ];
        let enriched = enrich_mcp_servers(servers, "acp-99-1");
        assert_eq!(
            enriched[0],
            McpServerConfig::Http {
                name: "rivet".into(),
                url: "http://127.0.0.1:41779/mcp?tab=4&acp=acp-99-1".into(),
                headers: vec![
                    ("X-Rivet-Tab".into(), "4".into()),
                    ("X-Rivet-Acp-Session".into(), "acp-99-1".into()),
                ],
            }
        );
        assert_eq!(
            enriched[1],
            McpServerConfig::Http {
                name: "linear".into(),
                url: "https://mcp.linear.app/mcp".into(),
                headers: vec![("Authorization".into(), "Bearer tok".into())],
            }
        );
        assert_eq!(
            enriched[2],
            McpServerConfig::Stdio {
                name: "context7".into(),
                command: "npx".into(),
                args: vec!["-y".into(), "@upstash/context7-mcp".into()],
                env: Vec::new(),
            }
        );
    }

    #[test]
    fn model_switch_clears_stale_context_window_size_in_daemon() {
        let mut usage = Some(ContextUsage { used: 60_000, size: Some(200_000) });
        // Same model keeps explicit size.
        clear_usage_size_on_model_change(Some("claude-sonnet-4-5"), "claude-sonnet-4-5", &mut usage);
        assert_eq!(usage, Some(ContextUsage { used: 60_000, size: Some(200_000) }));
        // Different model clears stale size while preserving used count.
        clear_usage_size_on_model_change(Some("claude-sonnet-4-5"), "gemini-2.5-pro", &mut usage);
        assert_eq!(usage, Some(ContextUsage { used: 60_000, size: None }));
    }

    #[test]
    fn replay_log_tool_index_stays_accurate_across_trim_and_user_prompt_removal() {
        let mut log = ReplayLog::new(600);
        log.push_user_prompt("first".into(), None);
        log.push_tool_call(ToolCallData {
            id: "t1".into(),
            title: "Run 1".into(),
            name: None,
            kind: None,
            status: crate::acp::ToolStatus::InProgress,
            output: String::new(),
            raw_input: Some(json!({ "cmd": "echo hi" })),
            diffs: Vec::new(),
            locations: Vec::new(),
        });
        log.push_user_prompt("second".into(), None);
        log.push_tool_call(ToolCallData {
            id: "t2".into(),
            title: "Run 2".into(),
            name: None,
            kind: None,
            status: crate::acp::ToolStatus::InProgress,
            output: String::new(),
            raw_input: None,
            diffs: Vec::new(),
            locations: Vec::new(),
        });

        // Remove the middle user prompt ("second"), shifting t2's deque index down by 1.
        assert!(log.remove_user_prompt(0, "second"));
        log.apply_tool_patch(&ToolCallPatch {
            id: "t2".into(),
            title: None,
            name: None,
            kind: None,
            status: Some(crate::acp::ToolStatus::Completed),
            output: Some("patched after remove".into()),
            raw_input: None,
            diffs: None,
            locations: None,
        });
        let snap = log.snapshot();
        assert!(snap.iter().any(|item| matches!(
            item,
            ReplayItem::ToolCall { data } if data.id == "t2" && data.output == "patched after remove"
        )));

        // Force front eviction via trim(); t2 remains patchable via base_offset.
        log.push_assistant(&"x".repeat(450));
        log.apply_tool_patch(&ToolCallPatch {
            id: "t2".into(),
            title: Some("Run 2 updated".into()),
            name: None,
            kind: None,
            status: None,
            output: None,
            raw_input: None,
            diffs: None,
            locations: None,
        });
        assert!(log.snapshot().iter().any(|item| matches!(
            item,
            ReplayItem::ToolCall { data } if data.id == "t2" && data.title == "Run 2 updated"
        )));
    }

    #[test]
    fn replay_log_caps_oversized_tool_output_preserving_earlier_history() {
        let mut log = ReplayLog::new(REPLAY_MAX_BYTES);
        log.push_user_prompt("keep this prompt".into(), None);
        let huge = "😀".repeat(200_000); // ~800 KiB multi-byte UTF-8
        log.push_tool_call(ToolCallData {
            id: "big".into(),
            title: "Cat huge".into(),
            name: None,
            kind: None,
            status: crate::acp::ToolStatus::Completed,
            output: huge,
            raw_input: None,
            diffs: Vec::new(),
            locations: Vec::new(),
        });
        let snap = log.snapshot();
        assert_eq!(snap.len(), 2);
        assert!(matches!(&snap[0], ReplayItem::UserPrompt { text, .. } if text == "keep this prompt"));
        match &snap[1] {
            ReplayItem::ToolCall { data } => {
                assert!(data.output.len() <= MAX_TOOL_OUTPUT_BYTES + 64);
                assert!(data.output.contains("[truncated "));
            }
            other => panic!("expected ToolCall, got {other:?}"),
        }
    }

    #[test]
    fn per_session_lock_does_not_block_unrelated_daemon_requests() {
        let shared: Shared = Arc::new(DaemonState::default());
        let conn_a = connect_in_memory(&shared);
        let conn_b = connect_in_memory(&shared);
        let mock_script = r#"
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-acp"}}}'
                        ;;
                    *'"method":"session/new"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_lock"}}'
                        ;;
                esac
            done
        "#;
        let (handle_a, _rx_a) = DaemonHandle::spawn_on(
            conn_a,
            "/tmp",
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "mock",
            Vec::new(),
            None,
        )
        .expect("spawn A");
        let slot_a = shared.get_session(handle_a.daemon_id()).expect("slot A");

        // Hold session A's mutex; an unrelated client's `hello` must still complete immediately.
        let _guard_a = slot_a.lock();
        let reply = conn_b.request(json!({ "type": "hello" }), None).expect("hello while A locked");
        assert_eq!(reply["ok"], true);
        drop(_guard_a);
        handle_a.kill();
    }

    #[test]
    fn coalesce_events_merges_adjacent_chunks_and_preserves_boundaries() {
        let tc = ToolCallData {
            id: "tc1".into(),
            title: "Run".into(),
            name: None,
            kind: None,
            status: crate::acp::ToolStatus::InProgress,
            output: String::new(),
            raw_input: None,
            diffs: Vec::new(),
            locations: Vec::new(),
        };
        let events = vec![
            AcpEvent::ThoughtChunk("a".into()),
            AcpEvent::ThoughtChunk("b".into()),
            AcpEvent::TextChunk("hel".into()),
            AcpEvent::TextChunk("lo".into()),
            AcpEvent::Usage(ContextUsage { used: 100, size: Some(1000) }),
            AcpEvent::Usage(ContextUsage { used: 200, size: None }),
            AcpEvent::ToolCall(tc.clone()),
            AcpEvent::TextChunk("after".into()),
        ];
        let out = coalesce_events(events);
        assert_eq!(
            out,
            vec![
                AcpEvent::ThoughtChunk("ab".into()),
                AcpEvent::TextChunk("hello".into()),
                AcpEvent::Usage(ContextUsage { used: 200, size: Some(1000) }),
                AcpEvent::ToolCall(tc),
                AcpEvent::TextChunk("after".into()),
            ]
        );
    }

    #[test]
    fn decide_hello_never_replaces_incompatible_daemon_with_live_sessions() {
        assert_eq!(
            decide_hello(&json!({ "version": PROTOCOL_VERSION, "min_version": MIN_COMPATIBLE_PROTOCOL_VERSION, "alive": 2 })),
            HelloDecision::Compatible
        );
        assert_eq!(
            decide_hello(&json!({ "version": PROTOCOL_VERSION + 5, "min_version": PROTOCOL_VERSION + 5, "alive": 3, "pid": 1234 })),
            HelloDecision::DrainLive
        );
        assert_eq!(
            decide_hello(&json!({ "version": PROTOCOL_VERSION + 5, "min_version": PROTOCOL_VERSION + 5, "alive": 0, "pid": 1234 })),
            HelloDecision::ReplaceIdle { pid: Some(1234) }
        );
    }

    #[test]
    fn conn_eof_notifies_subscribed_sessions_with_daemon_disconnected() {
        let shared: Shared = Arc::new(DaemonState::default());
        let (a, b) = UnixStream::pair().expect("unix stream pair");
        let server_shared = shared.clone();
        let server = thread::spawn(move || serve(b, &server_shared));
        let conn = Conn::open(a).expect("open conn");

        let mock_script = r#"
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-acp"}}}'
                        ;;
                    *'"method":"session/new"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_disc"}}'
                        ;;
                esac
            done
        "#;
        let (handle, mut rx) = DaemonHandle::spawn_on(
            conn.clone(),
            "/tmp",
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "mock",
            Vec::new(),
            None,
        )
        .expect("spawn");
        assert!(matches!(next_ev(&mut rx), AcpEvent::Ready { .. }));

        // Force socket EOF on the client side; subscriber must immediately see DaemonDisconnected.
        conn.shutdown();
        assert_eq!(next_ev(&mut rx), AcpEvent::DaemonDisconnected);

        // Clean up daemon session.
        if let Some(slot) = shared.get_session(handle.daemon_id()) {
            slot.lock().client.close();
        }
        let _ = server.join();
    }

    #[test]
    fn host_target_workspace_key_round_trips() {
        let target = HostTarget::ssh("ty@mac-mini.ts.net", None);
        let key = target.workspace_key("/Users/ty/rivet/");
        assert_eq!(key, "remote://ty@mac-mini.ts.net/Users/ty/rivet");
        assert!(is_remote_workspace_key(&key));
        assert_eq!(
            parse_remote_workspace_key(&key),
            Some(("ty@mac-mini.ts.net", "/Users/ty/rivet"))
        );
        assert!(!is_remote_workspace_key("/Users/ty/rivet"));
        assert_eq!(parse_remote_workspace_key("/Users/ty/rivet"), None);
    }

    #[test]
    fn remote_client_policy_enforces_accept_remote_tabs() {
        let shared = Arc::new(DaemonState::default());
        let allowed_dir = std::env::temp_dir().join(format!("rivet-acpd-remote-ok-{}", std::process::id()));
        let private_dir = std::env::temp_dir().join(format!("rivet-acpd-remote-priv-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&allowed_dir);
        let _ = std::fs::create_dir_all(&private_dir);
        let allowed_str = allowed_dir.to_string_lossy().into_owned();
        let private_str = private_dir.to_string_lossy().into_owned();

        let mut allowed_tab = crate::settings::Tab::new("allowed", allowed_str.clone());
        allowed_tab.accept_remote = true;
        let private_tab = crate::settings::Tab::new("private", private_str.clone());
        *write_lock(&shared.test_settings) = Some(crate::settings::Settings {
            directory: allowed_str.clone(),
            home: allowed_str.clone(),
            tabs: vec![allowed_tab, private_tab],
            pinned: Vec::new(),
            groups: Vec::new(),
            group_ids: Default::default(),
            bookmarks: Default::default(),
            commands: Default::default(),
            extra: Default::default(),
        });

        let mock_script = r#"
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-remote"}}}'
                        ;;
                    *'"method":"session/new"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_remote"}}'
                        ;;
                esac
            done
        "#;

        // Local client spawns one session in the private tab.
        let local_conn = connect_in_memory(&shared);
        let (priv_handle, mut priv_rx) = DaemonHandle::spawn_on(
            local_conn.clone(),
            &private_str,
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "mock",
            Vec::new(),
            None,
        )
        .expect("local spawn in private tab");
        assert!(matches!(next_ev(&mut priv_rx), AcpEvent::Ready { .. }));

        // Remote client identifies with `remote: true`.
        let remote_conn = connect_in_memory(&shared);
        let hello = remote_conn
            .request(json!({ "type": "hello", "version": PROTOCOL_VERSION, "remote": true }), None)
            .expect("remote hello");
        assert_eq!(hello["version"], PROTOCOL_VERSION);

        // Remote client cannot drain the daemon.
        let drain_err = remote_conn.request(json!({ "type": "drain" }), None).unwrap_err();
        assert!(drain_err.contains("remote clients cannot drain"));

        // Remote client cannot spawn in the private tab or an unknown directory.
        let priv_spawn_err = DaemonHandle::spawn_on(
            remote_conn.clone(),
            &private_str,
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "mock",
            Vec::new(),
            None,
        )
        .err()
        .expect("private spawn must fail");
        assert!(priv_spawn_err.contains("Accept Remote"));

        let unknown_spawn_err = DaemonHandle::spawn_on(
            remote_conn.clone(),
            "/tmp",
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "mock",
            Vec::new(),
            None,
        )
        .err()
        .expect("unknown path spawn must fail");
        assert!(unknown_spawn_err.contains("Accept Remote"));

        // Remote client cannot attach to the private tab's session.
        let priv_attach_err = DaemonHandle::attach_on(remote_conn.clone(), priv_handle.daemon_id())
            .err()
            .expect("private attach must fail");
        assert!(priv_attach_err.contains("Accept Remote"));

        // Remote client CAN spawn in the opt-in tab.
        let (remote_handle, mut remote_rx) = DaemonHandle::spawn_on(
            remote_conn.clone(),
            &allowed_str,
            "/bin/sh",
            &["-c".into(), mock_script.into()],
            "mock",
            Vec::new(),
            None,
        )
        .expect("remote spawn in acceptRemote tab");
        assert!(matches!(next_ev(&mut remote_rx), AcpEvent::Ready { .. }));

        // `list_remote_tabs` returns ONLY the opt-in tab with its live session.
        let reply = remote_conn
            .request(json!({ "type": "list_remote_tabs" }), None)
            .expect("list_remote_tabs");
        let snapshot: RemoteHostSnapshot = serde_json::from_value(reply["remote"].clone()).unwrap();
        assert_eq!(snapshot.tabs.len(), 1);
        assert_eq!(snapshot.tabs[0].name, "allowed");
        assert_eq!(snapshot.tabs[0].sessions.len(), 1);
        assert_eq!(snapshot.tabs[0].sessions[0].daemon_id, remote_handle.daemon_id());

        // Remote `list` also hides the private tab's session.
        let list_reply = remote_conn.request(json!({ "type": "list" }), None).expect("remote list");
        let visible: Vec<SessionSummary> = serde_json::from_value(list_reply["sessions"].clone()).unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].daemon_id, remote_handle.daemon_id());

        // Detach leaves the remote session alive inside `acpd`.
        remote_handle.detach();
        thread::sleep(Duration::from_millis(50));
        assert!(shared.get_session(remote_handle.daemon_id()).is_some());

        // Cleanup.
        remote_handle.kill();
        priv_handle.kill();
        remote_conn.shutdown();
        local_conn.shutdown();
        let _ = std::fs::remove_dir_all(&allowed_dir);
        let _ = std::fs::remove_dir_all(&private_dir);
    }

    #[test]
    fn copy_flushing_delivers_binary_frames_through_line_writer_before_eof() {
        let (mut src_write, src_read) = UnixStream::pair().expect("src pair");
        let (mut dst_read, dst_write) = UnixStream::pair().expect("dst pair");
        dst_read.set_read_timeout(Some(Duration::from_secs(2))).expect("timeout");

        // Wrap destination in `LineWriter`, matching `io::stdout().lock()`.
        let bridge = thread::spawn(move || {
            let line_writer = io::LineWriter::new(dst_write);
            let _ = copy_flushing(src_read, line_writer);
        });

        // Write a small length-prefixed JSON frame containing no `\n` and keep `src_write` open.
        let frame = encode(&json!({ "id": 1, "ok": true, "version": PROTOCOL_VERSION }));
        assert!(!frame.contains(&b'\n'));
        src_write.write_all(&frame).expect("write frame");

        // Must arrive immediately without closing `src_write` (EOF).
        let decoded = read_frame(&mut dst_read).expect("frame must flush before EOF");
        assert_eq!(decoded["id"], 1);
        assert_eq!(decoded["ok"], true);
        assert_eq!(decoded["version"], PROTOCOL_VERSION);

        drop(src_write);
        bridge.join().expect("bridge exit");
    }
}
