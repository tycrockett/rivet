//! Minimal ACP (Agent Client Protocol) v1 stdio JSON-RPC 2.0 client, plus
//! native support for `rho --mode rpc` (JSON-lines RPC daemon).
//!
//! Spawns any ACP-speaking binary (`omp acp`, `goose acp`, …) or `rho --mode rpc`
//! in a workspace directory, completes the session handshake, and streams
//! assistant/tool/permission events back over an unbounded channel.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    ffi::OsString,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc as std_mpsc,
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::{settings::Settings, state::Shell};

pub const ACP_COMMAND_KEY: &str = "acpCommand";
pub const ACP_ARGS_KEY: &str = "acpArgs";
pub const ACP_MODES_KEY: &str = "acpModes";
pub const DEFAULT_ACP_COMMAND: &str = "omp acp";

const PROTOCOL_VERSION: u64 = 1;
const STDERR_TAIL_LINES: usize = 20;

/// What an ACP agent reports about a tool call's execution state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

impl ToolStatus {
    fn from_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "in_progress" => Self::InProgress,
            "completed" => Self::Completed,
            "failed" | "error" => Self::Failed,
            "cancelled" | "canceled" | "aborted" | "stopped" => Self::Cancelled,
            _ => Self::Pending,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::InProgress => "running",
            Self::Completed => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// Initial metadata for a tool call announced via `session/update` (`tool_call`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallData {
    pub id: String,
    pub title: String,
    pub name: Option<String>,
    pub kind: Option<String>,
    pub status: ToolStatus,
    pub output: String,
    pub raw_input: Option<Value>,
}

/// Incremental patch for an existing tool call (`tool_call_update`).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCallPatch {
    pub id: String,
    pub title: Option<String>,
    pub name: Option<String>,
    pub kind: Option<String>,
    pub status: Option<ToolStatus>,
    pub output: Option<String>,
    pub raw_input: Option<Value>,
}

/// One selectable choice inside an ACP `elicitation/create` form field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElicitationOption {
    pub value: String,
    pub label: String,
    pub description: Option<String>,
}

/// Supported field kinds inside an ACP `elicitation/create` (`mode: "form"`) request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ElicitationFieldKind {
    SingleSelect(Vec<ElicitationOption>),
    MultiSelect(Vec<ElicitationOption>),
    Boolean,
}

/// One question/field in an ACP `elicitation/create` form request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ElicitationField {
    pub key: String,
    pub label: String,
    pub description: Option<String>,
    pub required: bool,
    pub kind: ElicitationFieldKind,
}

/// An inbound `elicitation/create` (`mode: "form"`) waiting for the user's selections.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationRequest {
    pub request_id: Value,
    pub message: String,
    pub fields: Vec<ElicitationField>,
}

/// One choice presented by `session/request_permission`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionOption {
    pub option_id: String,
    pub name: String,
    pub kind: String,
}

/// One structured diff attached to a permission request (`toolCall.content`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDiff {
    pub path: Option<String>,
    pub old_text: Option<String>,
    pub new_text: String,
}

/// An inbound `session/request_permission` waiting for the user to pick an option.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermissionRequest {
    pub request_id: Value,
    pub tool_call_id: Option<String>,
    pub title: String,
    pub name: Option<String>,
    pub kind: Option<String>,
    pub locations: Vec<String>,
    pub diffs: Vec<PermissionDiff>,
    pub raw_input: Option<Value>,
    pub detail: Option<String>,
    pub options: Vec<PermissionOption>,
}

/// One slash command advertised by the ACP agent (`available_commands_update`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashCommand {
    pub name: String,
    pub description: String,
    pub hint: Option<String>,
}

/// One mode advertised by the ACP agent (`modes.availableModes` or `configOptions[category="mode"]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMode {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

/// The session's active mode and the list of modes it can switch between.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionModes {
    pub current_id: String,
    pub available: Vec<SessionMode>,
}

impl SessionModes {
    pub fn current_name(&self) -> &str {
        self.available
            .iter()
            .find(|m| m.id == self.current_id)
            .map(|m| m.name.as_str())
            .unwrap_or(&self.current_id)
    }
}

/// Context window usage reported by an ACP agent (`usage_update` notifications
/// or `usage` blocks on `session/new`, `session/load`, `session/prompt`, and
/// `session/update`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    /// Tokens currently occupying the session's context window.
    pub used: u64,
    /// Maximum context window capacity in tokens, if reported by the agent.
    pub size: Option<u64>,
}

/// Events streamed from the ACP subprocess to the UI tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AcpEvent {
    Ready {
        session_id: String,
        agent_name: Option<String>,
        model: Option<String>,
        modes: Option<SessionModes>,
    },
    Title(String),
    Model(String),
    Modes(SessionModes),
    CurrentMode(String),
    AvailableCommands(Vec<SlashCommand>),
    Usage(ContextUsage),
    UserChunk(String),
    TextChunk(String),
    ThoughtChunk(String),
    ToolCall(ToolCallData),
    ToolCallUpdate(ToolCallPatch),
    PermissionRequest(PermissionRequest),
    ElicitationRequest(ElicitationRequest),
    TurnDone {
        stop_reason: Option<String>,
        error: Option<String>,
    },
    /// Emitted by `acpd` when it auto-dispatches a queued prompt between turns
    /// so attached UI tabs stay in sync.
    QueuedPromptDispatched {
        queued_id: u64,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        attachments: Option<Value>,
    },
    /// Outcome of a mid-turn steering request (`_session/steering` or `rho` `steer`).
    /// When `prompt_required` is `true`, the previous turn had already settled before
    /// the steer arrived, so the caller should dispatch the prompt via `session/prompt`.
    SteerCompleted {
        #[serde(default)]
        prompt_required: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<String>,
    },
    Error(String),
    Exited {
        code: Option<i32>,
        stderr: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingMethod {
    Initialize,
    SessionNew,
    SessionLoad(String),
    SessionPrompt,
    SessionSteering,
    SessionSetMode(String),
    SessionSetConfigOption(String),
}

/// Parsed command for `/rivet` (or `/r`) `[agent [args...]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub label: String,
    pub display: String,
}

/// Normalizes a binary path or harness name to a canonical lowercase key
/// used for per-harness settings such as `acpModes`.
pub fn harness_key(program: &str) -> String {
    let trimmed = program.trim();
    Path::new(trimmed)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| trimmed.to_owned())
        .to_lowercase()
}

/// `settings.acpCommand` as configured by the user, or `None` when unset/blank.
pub fn default_command_of(s: &Settings) -> Option<String> {
    s.extra
        .get(ACP_COMMAND_KEY)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
}

pub fn default_command_setting(shell: Shell) -> Option<String> {
    shell.settings.with_untracked(default_command_of)
}

/// Persists `settings.acpCommand` (blank removes it, restoring the `omp acp` default).
pub fn set_default_command(shell: Shell, command: &str) {
    let command = command.trim();
    if default_command_setting(shell).as_deref().unwrap_or("") == command {
        return;
    }
    shell.update_settings(|s| {
        if command.is_empty() {
            s.extra.remove(ACP_COMMAND_KEY);
        } else {
            s.extra.insert(ACP_COMMAND_KEY.into(), command.into());
        }
    });
}

/// Configured per-harness launch arguments (`settings.acpArgs`), keyed by
/// lowercase binary name (e.g. `"rho" => "--mode rpc"`, `"agy" => "acp --sandbox"`).
pub fn default_args_of(s: &Settings) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(map) = s.extra.get(ACP_ARGS_KEY).and_then(Value::as_object) else {
        return out;
    };
    for (k, v) in map {
        let key = harness_key(k);
        let Some(args) = v.as_str().map(str::trim).filter(|a| !a.is_empty()) else {
            continue;
        };
        if !key.is_empty() {
            out.insert(key, args.to_owned());
        }
    }
    out
}

/// Sets or clears (`None` / blank) the default launch arguments for `harness` in `settings.acpArgs`.
pub fn set_default_args(shell: Shell, harness: &str, args: Option<&str>) {
    let key = harness_key(harness);
    if key.is_empty() {
        return;
    }
    let cleaned = args.map(str::trim).filter(|a| !a.is_empty()).map(str::to_owned);
    shell.update_settings(|s| {
        let mut all = default_args_of(s);
        match &cleaned {
            Some(a) => {
                all.insert(key.clone(), a.clone());
            }
            None => {
                all.remove(&key);
            }
        }
        if all.is_empty() {
            s.extra.remove(ACP_ARGS_KEY);
        } else {
            let obj = all.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
            s.extra.insert(ACP_ARGS_KEY.into(), Value::Object(obj));
        }
    });
}

/// Configured per-harness default ACP modes (`settings.acpModes`), keyed by
/// lowercase binary name (e.g. `"agy" => "auto"`).
pub fn default_modes_of(s: &Settings) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(map) = s.extra.get(ACP_MODES_KEY).and_then(Value::as_object) else {
        return out;
    };
    for (k, v) in map {
        let key = harness_key(k);
        let Some(mode) = v.as_str().map(str::trim).filter(|m| !m.is_empty()) else {
            continue;
        };
        if !key.is_empty() {
            out.insert(key, mode.to_owned());
        }
    }
    out
}

pub fn default_mode_for(s: &Settings, harness: &str) -> Option<String> {
    let key = harness_key(harness);
    if key.is_empty() {
        return None;
    }
    default_modes_of(s).remove(&key)
}

/// Sets or clears (`None` / blank) the default ACP mode for `harness` in `settings.acpModes`.
pub fn set_default_mode(shell: Shell, harness: &str, mode_id: Option<&str>) {
    let key = harness_key(harness);
    if key.is_empty() {
        return;
    }
    let cleaned = mode_id.map(str::trim).filter(|m| !m.is_empty()).map(str::to_owned);
    shell.update_settings(|s| {
        let mut modes = default_modes_of(s);
        match &cleaned {
            Some(m) => {
                modes.insert(key.clone(), m.clone());
            }
            None => {
                modes.remove(&key);
            }
        }
        if modes.is_empty() {
            s.extra.remove(ACP_MODES_KEY);
        } else {
            let obj = modes.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
            s.extra.insert(ACP_MODES_KEY.into(), Value::Object(obj));
        }
    });
}

/// Splits a shell-style command string on whitespace, honoring single/double
/// quotes and backslash escapes without altering short flags.
pub fn split_shell_words(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    let mut in_token = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' if quote != Some('\'') => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                    in_token = true;
                }
            }
            '\'' | '"' => match quote {
                None => {
                    quote = Some(c);
                    in_token = true;
                }
                Some(q) if q == c => quote = None,
                Some(_) => {
                    cur.push(c);
                    in_token = true;
                }
            },
            c if c.is_whitespace() && quote.is_none() => {
                if in_token {
                    out.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            _ => {
                cur.push(c);
                in_token = true;
            }
        }
    }
    if in_token {
        out.push(cur);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Protocol {
    Acp,
    RhoRpc,
}

fn has_mode_flag(args: &[String]) -> bool {
    args.iter().any(|a| a == "--mode" || a.starts_with("--mode="))
}

fn is_rpc_mode_invocation(args: &[String]) -> bool {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--mode=rpc" {
            return true;
        }
        if arg == "--mode" && iter.next().map(String::as_str) == Some("rpc") {
            return true;
        }
    }
    false
}

fn has_word_ci(haystack: &str, needle: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .any(|w| w.eq_ignore_ascii_case(needle))
}

fn help_has_acp_support(help: &str) -> bool {
    let lines: Vec<&str> = help.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if let Some(first) = trimmed.split_whitespace().next() {
            if first.trim_end_matches([',', ':']) == "acp" {
                return true;
            }
        }
        if trimmed.contains("--mode") {
            let window = lines[i..lines.len().min(i + 3)].join(" ");
            if has_word_ci(&window, "acp") {
                return true;
            }
        }
    }
    false
}

fn help_has_rpc_mode(help: &str) -> bool {
    let lines: Vec<&str> = help.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.contains("--mode") {
            let window = lines[i..lines.len().min(i + 3)].join(" ");
            if has_word_ci(&window, "rpc") {
                return true;
            }
        }
    }
    false
}

/// Infers default agent launch args from `<bin> --help`: prefers `acp` when the
/// binary advertises an `acp` subcommand or `--mode acp`, otherwise uses
/// `--mode rpc` if `--mode` lists `rpc`, falling back to `acp`.
fn detect_default_args_from_help(help: &str) -> Vec<String> {
    if help_has_acp_support(help) {
        vec!["acp".to_owned()]
    } else if help_has_rpc_mode(help) {
        vec!["--mode".to_owned(), "rpc".to_owned()]
    } else {
        vec!["acp".to_owned()]
    }
}

fn probe_help_output(bin: &Path) -> Option<String> {
    let mut child = Command::new(bin)
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = out_thread.join().unwrap_or_default();
    let err = err_thread.join().unwrap_or_default();
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if !err.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&String::from_utf8_lossy(&err));
    }
    Some(text)
}

fn probe_binary_default_args(bin: &Path) -> Vec<String> {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, Option<SystemTime>), Vec<String>>>> = OnceLock::new();
    let mtime = std::fs::metadata(bin).and_then(|m| m.modified()).ok();
    let key = (bin.to_path_buf(), mtime);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(cached) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return cached.clone();
    }
    let detected = probe_help_output(bin)
        .map(|help| detect_default_args_from_help(&help))
        .unwrap_or_else(|| vec!["acp".to_owned()]);
    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(key, detected.clone());
    detected
}

fn detect_default_args_for_program(program: &str) -> Vec<String> {
    match find_binary(program, None) {
        Some(bin) => probe_binary_default_args(&bin),
        None => vec!["acp".to_owned()],
    }
}

/// Resolves `/rivet` / `/r` arguments using both `settings.acpCommand` and
/// per-harness `settings.acpArgs`, falling back to `--help` auto-detection
/// (`acp` vs `--mode rpc`) when a harness has no explicit override.
pub fn parse_command_with_settings(args: &[String], settings: &Settings) -> CommandSpec {
    let default_cmd = default_command_of(settings);
    let harness_args = default_args_of(settings);
    parse_command_inner(args, default_cmd.as_deref(), &harness_args, detect_default_args_for_program)
}

/// Resolves `/rivet` / `/r` arguments into an agent invocation:
/// - empty → `default_cmd` (or `omp acp` when unset)
/// - single word `<bin>` → configured `acpArgs` or auto-detected (`acp` / `--mode rpc`)
/// - `<bin> --flags...` when default args use `--mode` → `<default_args...> --flags...`
/// - multiple words `<bin> <args...>` → verbatim
pub fn parse_command_with_default(args: &[String], default_cmd: Option<&str>) -> CommandSpec {
    parse_command_inner(args, default_cmd, &BTreeMap::new(), detect_default_args_for_program)
}

fn parse_command_inner(
    args: &[String],
    default_cmd: Option<&str>,
    harness_args: &BTreeMap<String, String>,
    probe: impl Fn(&str) -> Vec<String>,
) -> CommandSpec {
    let fallback_words: Vec<String>;
    let effective: &[String] = if args.is_empty() {
        fallback_words = default_cmd.map(split_shell_words).unwrap_or_default();
        &fallback_words
    } else {
        args
    };
    let resolve_default_args = |bin: &str| -> Vec<String> {
        let key = harness_key(bin);
        if let Some(configured) = harness_args.get(&key) {
            let words = split_shell_words(configured);
            if !words.is_empty() {
                return words;
            }
        }
        probe(bin)
    };
    let (program, cmd_args) = match effective {
        [] => ("omp".to_owned(), vec!["acp".to_owned()]),
        [bin] => (bin.clone(), resolve_default_args(bin)),
        [bin, rest @ ..] if rest.first().is_some_and(|a| a.starts_with('-')) && !has_mode_flag(rest) => {
            let defaults = resolve_default_args(bin);
            if is_rpc_mode_invocation(&defaults) {
                let mut full = defaults;
                full.extend_from_slice(rest);
                (bin.clone(), full)
            } else {
                (bin.clone(), rest.to_vec())
            }
        }
        [bin, rest @ ..] => (bin.clone(), rest.to_vec()),
    };
    let label = Path::new(&program)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| program.clone());
    let display = if cmd_args.is_empty() {
        label.clone()
    } else {
        format!("{label} {}", cmd_args.join(" "))
    };
    CommandSpec { program, args: cmd_args, label, display }
}

/// MCP server handed to ACP agents via `session/new` / `session/load` (`params.mcpServers`).
/// `Stdio` is always supported; `Http` and `Sse` are filtered by the agent's
/// advertised `agentCapabilities.mcpCapabilities.{http,sse}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum McpServerConfig {
    Stdio {
        name: String,
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: Vec<(String, String)>,
    },
    Http {
        name: String,
        url: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
    },
    Sse {
        name: String,
        url: String,
        #[serde(default)]
        headers: Vec<(String, String)>,
    },
}

impl McpServerConfig {
    pub fn name(&self) -> &str {
        match self {
            Self::Stdio { name, .. } | Self::Http { name, .. } | Self::Sse { name, .. } => name,
        }
    }

    pub fn transport_label(&self) -> &'static str {
        match self {
            Self::Stdio { .. } => "stdio",
            Self::Http { .. } => "http",
            Self::Sse { .. } => "sse",
        }
    }

    pub fn summary(&self) -> String {
        match self {
            Self::Stdio { command, args, .. } => {
                if args.is_empty() {
                    command.clone()
                } else {
                    format!("{command} {}", args.join(" "))
                }
            }
            Self::Http { url, .. } | Self::Sse { url, .. } => url.clone(),
        }
    }

    pub(crate) fn to_json(&self) -> Value {
        match self {
            Self::Stdio { name, command, args, env } => {
                let env_vars: Vec<Value> = env
                    .iter()
                    .map(|(k, v)| json!({ "name": k, "value": v }))
                    .collect();
                json!({
                    "name": name,
                    "command": command,
                    "args": args,
                    "env": env_vars,
                })
            }
            Self::Http { name, url, headers } => {
                let hdrs: Vec<Value> = headers
                    .iter()
                    .map(|(k, v)| json!({ "name": k, "value": v }))
                    .collect();
                json!({
                    "type": "http",
                    "name": name,
                    "url": url,
                    "headers": hdrs,
                })
            }
            Self::Sse { name, url, headers } => {
                let hdrs: Vec<Value> = headers
                    .iter()
                    .map(|(k, v)| json!({ "name": k, "value": v }))
                    .collect();
                json!({
                    "type": "sse",
                    "name": name,
                    "url": url,
                    "headers": hdrs,
                })
            }
        }
    }
}

/// Strategy when force-pushing a queued prompt during an active turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueueForceMode {
    /// Non-destructive mid-turn injection (`_session/steering` / `rho` `steer`).
    Steer,
    /// Cancel/abort the active turn and dispatch the queued prompt immediately on settle.
    Interrupt,
}

/// One content block sent inside ACP `session/prompt`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PromptBlock {
    Text(String),
    Image { mime_type: String, data: String },
}

/// Live handle to an ACP or `rho --mode rpc` session, either running directly
/// as an in-process child (`Local`) or hosted inside `acpd` (`Daemon`) so it
/// outlives Rivet restarts.
///
/// Calling [`close`] always terminates the underlying child process. Dropping a
/// `Local` handle also terminates its child, whereas dropping a `Daemon` handle
/// only disconnects from `acpd` so the agent keeps running in the background.
pub struct AcpClient {
    inner: ClientInner,
}

enum ClientInner {
    Local(Arc<LocalClient>),
    Daemon(crate::acpd::DaemonHandle),
}

struct LocalClient {
    writer: Mutex<Option<std_mpsc::Sender<String>>>,
    next_id: AtomicU64,
    pending: Arc<Mutex<HashMap<u64, PendingMethod>>>,
    session_id: Arc<Mutex<Option<String>>>,
    supports_images: AtomicBool,
    supports_steering: AtomicBool,
    resolved_harness: String,
    protocol: Protocol,
    cancel_requested: AtomicBool,
    child: Arc<Mutex<Option<Child>>>,
    closed: AtomicBool,
}

impl AcpClient {
    /// Canonical lowercase binary name of the resolved ACP executable
    /// (e.g. `"agy"` even when launched via a shell alias like `/r a`).
    pub fn resolved_harness(&self) -> &str {
        match &self.inner {
            ClientInner::Local(c) => &c.resolved_harness,
            ClientInner::Daemon(d) => d.resolved_harness(),
        }
    }

    /// Daemon session id when hosted inside `acpd`, or `None` for a direct local child.
    pub fn daemon_session_id(&self) -> Option<&str> {
        match &self.inner {
            ClientInner::Local(_) => None,
            ClientInner::Daemon(d) => Some(d.daemon_id()),
        }
    }

    pub fn is_daemon(&self) -> bool {
        matches!(self.inner, ClientInner::Daemon(_))
    }

    /// Whether the underlying harness supports non-destructive mid-turn steering
    /// (`_session/steering` in ACP or `steer` in `rho --mode rpc`).
    pub fn supports_steering(&self) -> bool {
        match &self.inner {
            ClientInner::Local(c) => c.supports_steering(),
            ClientInner::Daemon(d) => d.supports_steering(),
        }
    }

    /// Refreshes cached steering capability from `acpd` after `initialize` completes.
    pub fn refresh_supports_steering(&self) -> bool {
        match &self.inner {
            ClientInner::Local(c) => c.supports_steering(),
            ClientInner::Daemon(d) => d.refresh_supports_steering(),
        }
    }

    /// Spawns `program` with `args` in `cwd` directly as a child of the current
    /// process (used by `acpd` itself and unit tests).
    pub fn spawn(
        cwd: &str,
        program: &str,
        args: &[String],
        mcp_servers: Vec<McpServerConfig>,
        resume_session: Option<String>,
    ) -> Result<(Arc<Self>, UnboundedReceiver<AcpEvent>), String> {
        let (local, rx) = LocalClient::spawn(cwd, program, args, mcp_servers, resume_session)?;
        Ok((Arc::new(Self { inner: ClientInner::Local(local) }), rx))
    }

    /// Spawns `program` with `args` inside `acpd` so the session survives Rivet restarts.
    pub fn spawn_daemon(
        cwd: &str,
        program: &str,
        args: &[String],
        command: &str,
        mcp_servers: Vec<McpServerConfig>,
        resume_session: Option<String>,
    ) -> Result<(Arc<Self>, UnboundedReceiver<AcpEvent>), String> {
        let (handle, rx) = crate::acpd::DaemonHandle::spawn(cwd, program, args, command, mcp_servers, resume_session)?;
        Ok((Arc::new(Self { inner: ClientInner::Daemon(handle) }), rx))
    }

    /// Reattaches to a live session already hosted inside `acpd`.
    pub fn attach_daemon(
        daemon_id: &str,
    ) -> Result<(Arc<Self>, crate::acpd::AttachedSession, UnboundedReceiver<AcpEvent>), String> {
        let (handle, snapshot, rx) = crate::acpd::DaemonHandle::attach(daemon_id)?;
        Ok((Arc::new(Self { inner: ClientInner::Daemon(handle) }), snapshot, rx))
    }

    /// Sends one or more ACP content blocks along with the user's display text
    /// (recorded by `acpd` for instant replay on reattach).
    pub fn send_prompt(
        &self,
        display_text: &str,
        attachments: Option<Value>,
        blocks: &[PromptBlock],
    ) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(c) => c.send_prompt_blocks(blocks),
            ClientInner::Daemon(d) => d.send_prompt(display_text, attachments, blocks),
        }
    }

    /// Sends one or more ACP content blocks (text and optional images) to the active session.
    pub fn send_prompt_blocks(&self, blocks: &[PromptBlock]) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(c) => c.send_prompt_blocks(blocks),
            ClientInner::Daemon(d) => {
                let text = blocks
                    .iter()
                    .filter_map(|b| match b {
                        PromptBlock::Text(t) if !t.is_empty() => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                d.send_prompt(&text, None, blocks)
            }
        }
    }

    /// Enqueues a follow-up prompt in `acpd` so it auto-dispatches even while
    /// Rivet is closed. No-op for local clients (which manage their queue in UI).
    pub fn enqueue_prompt(&self, item: &crate::acpd::DaemonQueuedPrompt) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(_) => Ok(()),
            ClientInner::Daemon(d) => d.enqueue_prompt(item),
        }
    }

    /// Removes a previously queued follow-up prompt from `acpd`.
    pub fn remove_queued_prompt(&self, queued_id: u64) {
        if let ClientInner::Daemon(d) = &self.inner {
            d.remove_queued(queued_id);
        }
    }

    /// Injects a mid-turn steering prompt (`_session/steering` for supporting ACP
    /// servers, or `steer` for `rho --mode rpc`) without cancelling the active turn.
    pub fn steer_prompt_blocks(&self, blocks: &[PromptBlock]) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(c) => c.steer_prompt_blocks(blocks),
            ClientInner::Daemon(_) => Err("Use force_queued_prompt on daemon-backed sessions".into()),
        }
    }

    /// Forces immediate dispatch of a queued prompt in `acpd` using either
    /// non-destructive mid-turn steering (`Steer`) or cancel-and-dispatch (`Interrupt`).
    pub fn force_queued_prompt(&self, queued_id: u64, mode: QueueForceMode) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(_) => Err("force_queued_prompt requires a daemon-backed session".into()),
            ClientInner::Daemon(d) => d.force_queued(queued_id, mode),
        }
    }

    /// Sends a `session/cancel` notification (or `abort` for `rho --mode rpc`) to interrupt an active turn.
    pub fn cancel(&self) {
        match &self.inner {
            ClientInner::Local(c) => c.cancel(),
            ClientInner::Daemon(d) => d.cancel(),
        }
    }

    /// Switches the active ACP session mode (`session/set_mode`, with automatic
    /// fallback to `session/set_config_option` if the server only implements config options).
    pub fn set_mode(&self, mode_id: &str) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(c) => c.set_mode(mode_id),
            ClientInner::Daemon(d) => d.set_mode(mode_id),
        }
    }

    /// Responds to an inbound `session/request_permission` (or `rho` approval) request from the agent.
    pub fn respond_permission(&self, request_id: Value, option_id: Option<&str>) {
        match &self.inner {
            ClientInner::Local(c) => c.respond_permission(request_id, option_id),
            ClientInner::Daemon(d) => d.respond_permission(request_id, option_id),
        }
    }

    /// Responds to an inbound `elicitation/create` request from the agent.
    pub fn respond_elicitation(&self, request_id: Value, action: &str, content: Option<Value>) {
        match &self.inner {
            ClientInner::Local(c) => c.respond_elicitation(request_id, action, content),
            ClientInner::Daemon(d) => d.respond_elicitation(request_id, action, content),
        }
    }

    /// Explicitly terminates the ACP subprocess (called when closing a tab).
    pub fn close(&self) {
        match &self.inner {
            ClientInner::Local(c) => c.close(),
            ClientInner::Daemon(d) => d.kill(),
        }
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        if let ClientInner::Local(c) = &self.inner {
            c.close();
        }
    }
}

impl LocalClient {
    fn spawn(
        cwd: &str,
        program: &str,
        args: &[String],
        mcp_servers: Vec<McpServerConfig>,
        resume_session: Option<String>,
    ) -> Result<(Arc<Self>, UnboundedReceiver<AcpEvent>), String> {
        let resolved = resolve_invocation(program, args);
        let resolved_harness = harness_key(&resolved.bin.to_string_lossy());
        let protocol = if is_rpc_mode_invocation(&resolved.args) {
            Protocol::RhoRpc
        } else {
            Protocol::Acp
        };
        let mut cmd = Command::new(&resolved.bin);
        cmd.args(&resolved.args)
            .current_dir(cwd)
            .env("PATH", path_for(&resolved.bin, resolved.shell_path.as_deref()))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in &resolved.env {
            cmd.env(k, v);
        }
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // Put the child in its own process group so explicit tab close can
            // terminate it along with any tool subshells it spawned.
            // SAFETY: `setpgid` is async-signal-safe and touches no memory.
            unsafe {
                cmd.pre_exec(|| {
                    if libc::setpgid(0, 0) == -1 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }
        let mut child = cmd.spawn().map_err(|e| format!("Could not start `{program}`: {e}"))?;

        let stdin = child.stdin.take().ok_or_else(|| "ACP child stdin unavailable".to_owned())?;
        let stdout = child.stdout.take().ok_or_else(|| "ACP child stdout unavailable".to_owned())?;
        let stderr = child.stderr.take().ok_or_else(|| "ACP child stderr unavailable".to_owned())?;

        let (write_tx, write_rx) = std_mpsc::channel::<String>();
        let (event_tx, event_rx) = unbounded_channel::<AcpEvent>();

        let client = Arc::new(Self {
            writer: Mutex::new(Some(write_tx)),
            next_id: AtomicU64::new(1),
            pending: Arc::new(Mutex::new(HashMap::new())),
            session_id: Arc::new(Mutex::new(None)),
            supports_images: AtomicBool::new(false),
            supports_steering: AtomicBool::new(protocol == Protocol::RhoRpc),
            resolved_harness,
            protocol,
            cancel_requested: AtomicBool::new(false),
            child: Arc::new(Mutex::new(Some(child))),
            closed: AtomicBool::new(false),
        });

        // Dedicated writer thread so UI calls never block on a full pipe.
        thread::spawn(move || {
            let mut stdin = stdin;
            while let Ok(line) = write_rx.recv() {
                if stdin.write_all(line.as_bytes()).is_err() || stdin.write_all(b"\n").is_err() || stdin.flush().is_err() {
                    break;
                }
            }
        });

        // Capture the tail of stderr so startup/protocol failures surface clearly.
        let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
        let stderr_buf = stderr_tail.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().map_while(Result::ok) {
                let mut q = stderr_buf.lock().unwrap_or_else(|e| e.into_inner());
                if q.len() >= STDERR_TAIL_LINES {
                    q.pop_front();
                }
                q.push_back(line);
            }
        });

        // Stdout JSON-RPC / JSON-lines reader thread.
        let reader_client = client.clone();
        let reader_cwd = cwd.to_owned();
        thread::spawn(move || {
            read_loop(reader_client, reader_cwd, mcp_servers, resume_session, stdout, event_tx, stderr_tail);
        });
        // Kick off ACP handshake immediately (`rho --mode rpc` sends `session_start` on its own).
        if protocol == Protocol::Acp {
            client.send_initialize()?;
        }

        Ok((client, event_rx))
    }

    fn send_initialize(&self) -> Result<(), String> {
        self.send_request(
            PendingMethod::Initialize,
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {
                    "elicitation": {
                        "form": {}
                    }
                },
                "clientInfo": {
                    "name": "rivet",
                    "title": "Rivet",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )
    }

    fn send_session_new(&self, cwd: &str, mcp_servers: &[&McpServerConfig]) -> Result<(), String> {
        let mcp_servers: Vec<Value> = mcp_servers.iter().map(|s| s.to_json()).collect();
        self.send_request(
            PendingMethod::SessionNew,
            "session/new",
            json!({
                "cwd": cwd,
                "mcpServers": mcp_servers,
            }),
        )
    }

    fn send_session_load(&self, cwd: &str, session_id: String, mcp_servers: &[&McpServerConfig]) -> Result<(), String> {
        let mcp_servers: Vec<Value> = mcp_servers.iter().map(|s| s.to_json()).collect();
        self.send_request(
            PendingMethod::SessionLoad(session_id.clone()),
            "session/load",
            json!({
                "sessionId": session_id,
                "cwd": cwd,
                "mcpServers": mcp_servers,
            }),
        )
    }
    /// Sends one or more ACP content blocks (text and optional images) to the active session.
    pub fn send_prompt_blocks(&self, blocks: &[PromptBlock]) -> Result<(), String> {
        let session_id = self
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "Session is not ready yet".to_owned())?;
        if self.protocol == Protocol::RhoRpc {
            let text = blocks
                .iter()
                .filter_map(|b| match b {
                    PromptBlock::Text(t) if !t.is_empty() => Some(t.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            if text.is_empty() {
                return Err("Prompt has no sendable content".into());
            }
            self.cancel_requested.store(false, Ordering::Relaxed);
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            return self.send_json(&json!({
                "id": id.to_string(),
                "type": "prompt",
                "message": text,
            }));
        }
        let allow_images = self.supports_images.load(Ordering::Relaxed);
        let prompt: Vec<Value> = blocks
            .iter()
            .filter_map(|b| match b {
                PromptBlock::Text(t) => (!t.is_empty()).then(|| json!({ "type": "text", "text": t })),
                PromptBlock::Image { mime_type, data } if allow_images => Some(json!({
                    "type": "image",
                    "mimeType": mime_type,
                    "data": data,
                })),
                PromptBlock::Image { .. } => None,
            })
            .collect();
        if prompt.is_empty() {
            return Err("Prompt has no sendable content".into());
        }
        self.cancel_requested.store(false, Ordering::Relaxed);
        self.send_request(
            PendingMethod::SessionPrompt,
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": prompt,
            }),
        )
    }

    pub fn supports_steering(&self) -> bool {
        self.supports_steering.load(Ordering::Relaxed)
    }

    /// Injects a mid-turn steering prompt into a running session without cancelling it:
    /// `_session/steering` for ACP servers advertising `_meta.steering.supported`, or
    /// `{"type": "steer"}` for `rho --mode rpc`.
    pub fn steer_prompt_blocks(&self, blocks: &[PromptBlock]) -> Result<(), String> {
        let session_id = self
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "Session is not ready yet".to_owned())?;
        if self.protocol == Protocol::RhoRpc {
            let text = blocks
                .iter()
                .filter_map(|b| match b {
                    PromptBlock::Text(t) if !t.is_empty() => Some(t.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            if text.is_empty() {
                return Err("Prompt has no sendable content".into());
            }
            let id = self.next_id.fetch_add(1, Ordering::Relaxed);
            return self.send_json(&json!({
                "id": id.to_string(),
                "type": "steer",
                "message": text,
            }));
        }
        if !self.supports_steering.load(Ordering::Relaxed) {
            return Err("Agent does not support mid-turn steering".into());
        }
        let allow_images = self.supports_images.load(Ordering::Relaxed);
        let prompt: Vec<Value> = blocks
            .iter()
            .filter_map(|b| match b {
                PromptBlock::Text(t) => (!t.is_empty()).then(|| json!({ "type": "text", "text": t })),
                PromptBlock::Image { mime_type, data } if allow_images => Some(json!({
                    "type": "image",
                    "mimeType": mime_type,
                    "data": data,
                })),
                PromptBlock::Image { .. } => None,
            })
            .collect();
        if prompt.is_empty() {
            return Err("Prompt has no sendable content".into());
        }
        self.send_request(
            PendingMethod::SessionSteering,
            "_session/steering",
            json!({
                "sessionId": session_id,
                "prompt": prompt,
                "_meta": {
                    "steering": {
                        "idleBehavior": "promptRequired"
                    }
                }
            }),
        )
    }

    /// Sends a `session/cancel` notification (or `abort` for `rho --mode rpc`) to interrupt an active turn.
    pub fn cancel(&self) {
        self.cancel_requested.store(true, Ordering::Relaxed);
        if self.protocol == Protocol::RhoRpc {
            let _ = self.send_json(&json!({ "type": "abort" }));
            return;
        }
        let Some(session_id) = self.session_id.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return;
        };
        let _ = self.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": session_id },
        }));
    }

    /// Switches the active ACP session mode (`session/set_mode`, with automatic
    /// fallback to `session/set_config_option` if the server only implements config options).
    pub fn set_mode(&self, mode_id: &str) -> Result<(), String> {
        if self.protocol == Protocol::RhoRpc {
            return Err("Session modes are not supported in rho RPC mode".into());
        }
        let session_id = self
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "Session is not ready yet".to_owned())?;
        self.send_request(
            PendingMethod::SessionSetMode(mode_id.to_owned()),
            "session/set_mode",
            json!({
                "sessionId": session_id,
                "modeId": mode_id,
            }),
        )
    }

    fn send_set_config_option(&self, config_id: &str, value: &str) -> Result<(), String> {
        let session_id = self
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "Session is not ready yet".to_owned())?;
        self.send_request(
            PendingMethod::SessionSetConfigOption(value.to_owned()),
            "session/set_config_option",
            json!({
                "sessionId": session_id,
                "configId": config_id,
                "value": value,
            }),
        )
    }

    /// Responds to an inbound `session/request_permission` (or `rho` approval) request from the agent.
    pub fn respond_permission(&self, request_id: Value, option_id: Option<&str>) {
        if self.protocol == Protocol::RhoRpc {
            if let Some(approval_id) = request_id.as_str() {
                let decision = option_id.unwrap_or("deny");
                let _ = self.send_json(&json!({
                    "type": "tool_response",
                    "approval_id": approval_id,
                    "decision": decision,
                }));
            }
            return;
        }
        let outcome = match option_id {
            Some(id) => json!({ "outcome": "selected", "optionId": id }),
            None => json!({ "outcome": "cancelled" }),
        };
        let _ = self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": { "outcome": outcome },
        }));
    }

    /// Responds to an inbound `elicitation/create` request from the agent.
    pub fn respond_elicitation(&self, request_id: Value, action: &str, content: Option<Value>) {
        let mut result = serde_json::Map::new();
        result.insert("action".into(), json!(action));
        if let Some(c) = content {
            result.insert("content".into(), c);
        }
        let _ = self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": Value::Object(result),
        }));
    }

    fn respond_invalid_params(&self, request_id: Value, message: &str) {
        let _ = self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {
                "code": -32602,
                "message": message,
            },
        }));
    }

    fn respond_method_not_found(&self, request_id: Value, method: &str) {
        let _ = self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {
                "code": -32601,
                "message": format!("Method not supported by Rivet ACP client: {method}"),
            },
        }));
    }

    fn send_request(&self, kind: PendingMethod, method: &str, params: Value) -> Result<(), String> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id, kind);
        let res = self.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        if res.is_err() {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        }
        res
    }

    fn send_json(&self, value: &Value) -> Result<(), String> {
        let line = serde_json::to_string(value).map_err(|e| e.to_string())?;
        let guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let tx = guard.as_ref().ok_or_else(|| "ACP connection is closed".to_owned())?;
        tx.send(line).map_err(|_| "ACP process stdin closed".to_owned())
    }

    /// Closes stdin and kills the child process (and its process group). Safe to call multiple times.
    fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        // Dropping the sender closes stdin on the writer thread.
        self.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            #[cfg(unix)]
            {
                let pid = child.id() as libc::pid_t;
                if pid > 0 {
                    // SAFETY: child was spawned with `setpgid(0, 0)`, so `pid` is its process group.
                    unsafe {
                        libc::killpg(pid, libc::SIGTERM);
                    }
                }
            }
            let _ = child.kill();
            #[cfg(unix)]
            {
                let pid = child.id() as libc::pid_t;
                if pid > 0 {
                    // SAFETY: child has not been waited yet, so its pid/pgid cannot have been reused.
                    unsafe {
                        libc::killpg(pid, libc::SIGKILL);
                    }
                }
            }
            let _ = child.wait();
        }
    }
}

struct ReadState {
    agent_name: Option<String>,
    supports_http_mcp: bool,
    supports_sse_mcp: bool,
}

impl ReadState {
    fn filter_mcp_servers<'a>(&self, servers: &'a [McpServerConfig]) -> Vec<&'a McpServerConfig> {
        servers
            .iter()
            .filter(|s| match s {
                McpServerConfig::Stdio { .. } => true,
                McpServerConfig::Http { .. } => self.supports_http_mcp,
                McpServerConfig::Sse { .. } => self.supports_sse_mcp,
            })
            .collect()
    }
}

#[derive(Default)]
struct RhoReadState {
    ready_sent: bool,
    pending_resume_id: Option<String>,
    fallback_session: Option<(String, Option<String>)>,
    turn_active: bool,
    pending_stop_reason: Option<String>,
    in_flight_tools: HashMap<String, VecDeque<String>>,
    in_flight_ids: HashSet<String>,
    synthetic_tool_seq: u64,
}

impl RhoReadState {
    fn next_tool_id(&mut self) -> String {
        self.synthetic_tool_seq += 1;
        format!("rho-tool-{}", self.synthetic_tool_seq)
    }

    fn record_tool_start(&mut self, tool: &str, call_id: String) {
        self.in_flight_ids.insert(call_id.clone());
        self.in_flight_tools.entry(tool.to_owned()).or_default().push_back(call_id);
    }

    fn take_tool_id(&mut self, raw_call_id: &str, tool: &str) -> Option<String> {
        if !raw_call_id.is_empty() && self.in_flight_ids.remove(raw_call_id) {
            if let Some(q) = self.in_flight_tools.get_mut(tool) {
                if let Some(pos) = q.iter().position(|id| id == raw_call_id) {
                    q.remove(pos);
                }
            } else {
                for q in self.in_flight_tools.values_mut() {
                    if let Some(pos) = q.iter().position(|id| id == raw_call_id) {
                        q.remove(pos);
                        break;
                    }
                }
            }
            return Some(raw_call_id.to_owned());
        }
        let id = self.in_flight_tools.get_mut(tool).and_then(VecDeque::pop_front)?;
        self.in_flight_ids.remove(&id);
        Some(id)
    }
}

fn read_loop(
    client: Arc<LocalClient>,
    cwd: String,
    mcp_servers: Vec<McpServerConfig>,
    mut resume_session: Option<String>,
    stdout: std::process::ChildStdout,
    tx: UnboundedSender<AcpEvent>,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
) {
    let mut state = ReadState { agent_name: None, supports_http_mcp: false, supports_sse_mcp: false };
    let mut rho_state = RhoReadState::default();
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        match client.protocol {
            Protocol::Acp => {
                handle_message(&client, &cwd, &mcp_servers, &mut resume_session, &msg, &mut state, &tx);
            }
            Protocol::RhoRpc => {
                handle_rho_rpc_message(&client, &mut resume_session, &msg, &mut rho_state, &tx);
            }
        }
    }
    let code = client
        .child
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .and_then(|mut c| c.wait().ok())
        .and_then(|s| s.code());
    // Give stderr reader a brief moment to flush remaining lines on fast exit.
    thread::sleep(std::time::Duration::from_millis(20));
    let stderr = stderr_tail
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let _ = tx.send(AcpEvent::Exited { code, stderr });
}

fn extract_rho_usage(value: &Value) -> Option<ContextUsage> {
    let obj = value.as_object()?;
    let size = json_u64(obj, &["context_window", "contextWindow", "size"]).filter(|&s| s > 0);
    if let (Some(size), Some(pct)) = (
        size,
        obj.get("context_percent").or_else(|| obj.get("contextPercent")).and_then(Value::as_f64),
    ) {
        if pct.is_finite() && pct >= 0.0 {
            let used = ((pct / 100.0) * size as f64).round() as u64;
            return Some(ContextUsage { used, size: Some(size) });
        }
    }
    extract_context_usage_from_obj(obj)
}

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn handle_rho_rpc_message(
    client: &LocalClient,
    resume_session: &mut Option<String>,
    msg: &Value,
    state: &mut RhoReadState,
    tx: &UnboundedSender<AcpEvent>,
) {
    let Some(kind) = msg.get("type").and_then(Value::as_str) else {
        return;
    };
    match kind {
        "session_start" => {
            let session_id = msg.get("session_id").and_then(Value::as_str).unwrap_or("").trim().to_owned();
            let model = msg
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if !state.ready_sent {
                let effective_sid = if session_id.is_empty() { "rho".to_owned() } else { session_id };
                *client.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(effective_sid.clone());
                if let Some(target_sid) = resume_session.take().filter(|s| !s.is_empty() && s != &effective_sid) {
                    let req_id = format!("resume-{}", client.next_id.fetch_add(1, Ordering::Relaxed));
                    if client
                        .send_json(&json!({
                            "id": req_id,
                            "type": "resume_session",
                            "session_id": target_sid,
                        }))
                        .is_ok()
                    {
                        state.fallback_session = Some((effective_sid, model));
                        state.pending_resume_id = Some(req_id);
                        return;
                    }
                }
                state.ready_sent = true;
                let _ = tx.send(AcpEvent::Ready {
                    session_id: effective_sid,
                    agent_name: None,
                    model,
                    modes: None,
                });
            } else if let Some(m) = model {
                let _ = tx.send(AcpEvent::Model(m));
            }
        }
        "response" => {
            let command = msg.get("command").and_then(Value::as_str).unwrap_or("");
            let success = msg.get("success").and_then(Value::as_bool).unwrap_or(false);
            let req_id = msg.get("id").and_then(Value::as_str);
            if command == "resume_session" && state.pending_resume_id.is_some() && state.pending_resume_id.as_deref() == req_id {
                state.pending_resume_id = None;
                state.ready_sent = true;
                let (fallback_sid, fallback_model) = state.fallback_session.take().unwrap_or_else(|| ("rho".into(), None));
                if success {
                    let data = msg.get("data");
                    if let Some(messages) = data.and_then(|d| d.get("messages")).and_then(Value::as_array) {
                        for entry in messages {
                            let role = entry.get("role").and_then(Value::as_str).unwrap_or("");
                            match role {
                                "user" => {
                                    if let Some(c) = entry.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                        let _ = tx.send(AcpEvent::UserChunk(c.to_owned()));
                                    }
                                }
                                "assistant" => {
                                    if let Some(c) = entry.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                        let _ = tx.send(AcpEvent::TextChunk(c.to_owned()));
                                    }
                                }
                                "tool" => {
                                    let tool = entry.get("tool").and_then(Value::as_str).unwrap_or("tool").to_owned();
                                    let output = entry.get("output").and_then(Value::as_str).unwrap_or("").to_owned();
                                    let is_error = entry.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                                    let raw_input = entry.get("arguments").filter(|v| !v.is_null()).cloned();
                                    let _ = tx.send(AcpEvent::ToolCall(ToolCallData {
                                        id: state.next_tool_id(),
                                        title: tool.clone(),
                                        name: Some(tool),
                                        kind: None,
                                        status: if is_error { ToolStatus::Failed } else { ToolStatus::Completed },
                                        output,
                                        raw_input,
                                    }));
                                }
                                _ => {}
                            }
                        }
                    }
                    let sid = data
                        .and_then(|d| d.get("session_id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or(fallback_sid);
                    let model = data
                        .and_then(|d| d.get("model"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or(fallback_model);
                    *client.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.clone());
                    if let Some(usage) = data.and_then(extract_rho_usage) {
                        let _ = tx.send(AcpEvent::Usage(usage));
                    }
                    let _ = tx.send(AcpEvent::Ready {
                        session_id: sid,
                        agent_name: None,
                        model,
                        modes: None,
                    });
                } else {
                    let _ = tx.send(AcpEvent::Ready {
                        session_id: fallback_sid,
                        agent_name: None,
                        model: fallback_model,
                        modes: None,
                    });
                }
                return;
            }
            if command == "steer" {
                if success {
                    let _ = tx.send(AcpEvent::SteerCompleted {
                        prompt_required: !state.turn_active,
                        error: None,
                    });
                } else {
                    let message = msg
                        .get("error")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Rho RPC steer failed")
                        .to_owned();
                    let _ = tx.send(AcpEvent::SteerCompleted {
                        prompt_required: false,
                        error: Some(message),
                    });
                }
                return;
            }
            if !success {
                let message = msg
                    .get("error")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Rho RPC request failed")
                    .to_owned();
                if command == "prompt" {
                    state.turn_active = false;
                    state.pending_stop_reason = None;
                    let _ = tx.send(AcpEvent::TurnDone { stop_reason: None, error: Some(message) });
                } else {
                    let _ = tx.send(AcpEvent::Error(message));
                }
            }
        }
        "text_chunk" => {
            if let Some(content) = msg.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                let _ = tx.send(AcpEvent::TextChunk(content.to_owned()));
            }
        }
        "reasoning_chunk" => {
            if let Some(content) = msg.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                let _ = tx.send(AcpEvent::ThoughtChunk(content.to_owned()));
            }
        }
        "tool_call_start" => {
            let tool = msg.get("tool").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("tool").to_owned();
            let call_id = msg
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| state.next_tool_id());
            let raw_input = msg.get("arguments").filter(|v| !v.is_null()).cloned();
            state.record_tool_start(&tool, call_id.clone());
            let _ = tx.send(AcpEvent::ToolCall(ToolCallData {
                id: call_id,
                title: tool.clone(),
                name: Some(tool),
                kind: None,
                status: ToolStatus::InProgress,
                output: String::new(),
                raw_input,
            }));
        }
        "tool_call_result" => {
            let raw_call_id = msg.get("call_id").and_then(Value::as_str).unwrap_or("");
            let tool = msg.get("tool").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("tool").to_owned();
            let output = msg.get("output").and_then(Value::as_str).unwrap_or("").to_owned();
            let is_error = msg.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            let status = if is_error { ToolStatus::Failed } else { ToolStatus::Completed };
            if let Some(id) = state.take_tool_id(raw_call_id, &tool) {
                let _ = tx.send(AcpEvent::ToolCallUpdate(ToolCallPatch {
                    id,
                    title: None,
                    name: Some(tool),
                    kind: None,
                    status: Some(status),
                    output: Some(output),
                    raw_input: None,
                }));
            } else {
                let _ = tx.send(AcpEvent::ToolCall(ToolCallData {
                    id: state.next_tool_id(),
                    title: tool.clone(),
                    name: Some(tool),
                    kind: None,
                    status,
                    output,
                    raw_input: None,
                }));
            }
        }
        "tool_approval_request" | "approval_required" => {
            let Some(approval_id) = msg.get("approval_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                return;
            };
            let title = msg
                .get("tool")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Permission requested")
                .to_owned();
            let arguments = msg.get("arguments").filter(|v| !v.is_null()).cloned();
            let detail = msg
                .get("description")
                .and_then(Value::as_str)
                .or_else(|| arguments.as_ref().and_then(|a| a.get("body")).and_then(Value::as_str))
                .map(strip_ansi)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let options = vec![
                PermissionOption { option_id: "allow".into(), name: "Allow once".into(), kind: "allow_once".into() },
                PermissionOption { option_id: "always".into(), name: "Always allow".into(), kind: "allow_always".into() },
                PermissionOption { option_id: "deny".into(), name: "Deny".into(), kind: "reject_once".into() },
            ];
            let _ = tx.send(AcpEvent::PermissionRequest(PermissionRequest {
                request_id: Value::String(approval_id.to_owned()),
                tool_call_id: None,
                title,
                name: None,
                kind: None,
                locations: Vec::new(),
                diffs: Vec::new(),
                raw_input: None,
                detail,
                options,
            }));
        }
        "turn_start" => {
            state.turn_active = true;
            state.pending_stop_reason = None;
        }
        "turn_end" => {
            state.pending_stop_reason = msg.get("stop_reason").and_then(Value::as_str).map(str::to_owned);
        }
        "status_changed" => match msg.get("status").and_then(Value::as_str).unwrap_or("") {
            "busy" => {
                state.turn_active = true;
            }
            "idle" if state.turn_active => {
                state.turn_active = false;
                state.in_flight_tools.clear();
                state.in_flight_ids.clear();
                let cancelled = client.cancel_requested.swap(false, Ordering::Relaxed);
                let stop_reason = if cancelled {
                    Some("cancelled".into())
                } else {
                    state.pending_stop_reason.take().or_else(|| Some("end_turn".into()))
                };
                let _ = tx.send(AcpEvent::TurnDone { stop_reason, error: None });
            }
            _ => {}
        },
        "usage_update" => {
            if let Some(usage) = extract_rho_usage(msg) {
                let _ = tx.send(AcpEvent::Usage(usage));
            }
        }
        "error" => {
            let message = msg
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Rho RPC error")
                .to_owned();
            let _ = tx.send(AcpEvent::Error(message));
        }
        _ => {}
    }
}

fn handle_message(
    client: &LocalClient,
    cwd: &str,
    mcp_servers: &[McpServerConfig],
    resume_session: &mut Option<String>,
    msg: &Value,
    state: &mut ReadState,
    tx: &UnboundedSender<AcpEvent>,
) {
    let has_method = msg.get("method").and_then(Value::as_str);
    let has_id = msg.get("id").filter(|v| !v.is_null());

    // 1. Inbound request from agent (has both method and id).
    if let (Some(method), Some(id)) = (has_method, has_id) {
        if method == "session/request_permission" {
            if let Some(req) = parse_permission_request(id.clone(), msg.get("params")) {
                let _ = tx.send(AcpEvent::PermissionRequest(req));
                return;
            }
        }
        if method == "elicitation/create" {
            match parse_elicitation_request(id.clone(), msg.get("params")) {
                Ok(req) => {
                    let _ = tx.send(AcpEvent::ElicitationRequest(req));
                }
                Err(reason) => {
                    client.respond_invalid_params(id.clone(), reason);
                }
            }
            return;
        }
        client.respond_method_not_found(id.clone(), method);
        return;
    }

    // 2. Inbound notification from agent (method, no id).
    if let Some(method) = has_method {
        if method == "session/update" {
            for event in parse_session_updates(msg.get("params")) {
                let _ = tx.send(event);
            }
        }
        return;
    }

    // 3. Response to one of our requests (id, no method).
    let Some(id) = has_id.and_then(Value::as_u64) else {
        return;
    };
    let Some(kind) = client.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) else {
        return;
    };

    if let Some(err) = msg.get("error") {
        let code = err.get("code").and_then(Value::as_i64);
        let message = err.get("message").and_then(Value::as_str).unwrap_or("ACP request failed").to_owned();
        match kind {
            PendingMethod::SessionPrompt => {
                let cancelled = client.cancel_requested.swap(false, Ordering::Relaxed);
                let stop_reason = cancelled.then(|| "cancelled".to_owned());
                let _ = tx.send(AcpEvent::TurnDone { stop_reason, error: Some(message) });
            }
            PendingMethod::SessionSteering => {
                let _ = tx.send(AcpEvent::SteerCompleted {
                    prompt_required: false,
                    error: Some(message),
                });
            }
            PendingMethod::SessionLoad(_) => {
                // Stored session may no longer exist on disk; fall back to a fresh session.
                let servers = state.filter_mcp_servers(mcp_servers);
                if let Err(e) = client.send_session_new(cwd, &servers) {
                    let _ = tx.send(AcpEvent::Error(e));
                }
            }
            PendingMethod::SessionSetMode(mode_id) if code == Some(-32601) => {
                if let Err(e) = client.send_set_config_option("mode", &mode_id) {
                    let _ = tx.send(AcpEvent::Error(e));
                }
            }
            PendingMethod::Initialize
            | PendingMethod::SessionNew
            | PendingMethod::SessionSetMode(_)
            | PendingMethod::SessionSetConfigOption(_) => {
                let _ = tx.send(AcpEvent::Error(message));
            }
        }
        return;
    }

    let result = msg.get("result").unwrap_or(&Value::Null);
    match kind {
        PendingMethod::Initialize => {
            state.agent_name = result
                .get("agentInfo")
                .and_then(|i| i.get("title").or_else(|| i.get("name")))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let caps = result.get("agentCapabilities");
            state.supports_http_mcp = caps
                .and_then(|c| c.get("mcpCapabilities"))
                .and_then(|m| m.get("http"))
                .and_then(Value::as_bool)
                == Some(true);
            state.supports_sse_mcp = caps
                .and_then(|c| c.get("mcpCapabilities"))
                .and_then(|m| m.get("sse"))
                .and_then(Value::as_bool)
                == Some(true);
            let supports_images = caps
                .and_then(|c| c.get("promptCapabilities"))
                .and_then(|p| p.get("image"))
                .and_then(Value::as_bool)
                == Some(true);
            client.supports_images.store(supports_images, Ordering::Relaxed);
            let supports_steering = result
                .get("_meta")
                .or_else(|| caps.and_then(|c| c.get("_meta")))
                .and_then(|m| m.get("steering"))
                .and_then(|s| s.get("supported"))
                .and_then(Value::as_bool)
                == Some(true);
            client.supports_steering.store(supports_steering, Ordering::Relaxed);
            let supports_load = caps.and_then(|c| c.get("loadSession")).and_then(Value::as_bool) == Some(true);
            let servers = state.filter_mcp_servers(mcp_servers);
            let start = if supports_load {
                if let Some(sid) = resume_session.take().filter(|s| !s.is_empty()) {
                    client.send_session_load(cwd, sid, &servers)
                } else {
                    client.send_session_new(cwd, &servers)
                }
            } else {
                client.send_session_new(cwd, &servers)
            };
            if let Err(e) = start {
                let _ = tx.send(AcpEvent::Error(e));
            }
        }
        PendingMethod::SessionNew => {
            if let Some(sid) = result.get("sessionId").and_then(Value::as_str).map(str::to_owned) {
                *client.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.clone());
                let model = extract_model_from_config_options(result.get("configOptions"));
                let modes = extract_modes(result);
                if let Some(usage) = extract_context_usage(result) {
                    let _ = tx.send(AcpEvent::Usage(usage));
                }
                let _ = tx.send(AcpEvent::Ready {
                    session_id: sid,
                    agent_name: state.agent_name.clone(),
                    model,
                    modes,
                });
            } else {
                let _ = tx.send(AcpEvent::Error("session/new returned no sessionId".into()));
            }
        }
        PendingMethod::SessionLoad(sid) => {
            *client.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.clone());
            let model = extract_model_from_config_options(result.get("configOptions"));
            let modes = extract_modes(result);
            if let Some(usage) = extract_context_usage(result) {
                let _ = tx.send(AcpEvent::Usage(usage));
            }
            let _ = tx.send(AcpEvent::Ready {
                session_id: sid,
                agent_name: state.agent_name.clone(),
                model,
                modes,
            });
        }
        PendingMethod::SessionPrompt => {
            if let Some(usage) = extract_context_usage(result) {
                let _ = tx.send(AcpEvent::Usage(usage));
            }
            let cancelled = client.cancel_requested.swap(false, Ordering::Relaxed);
            let stop_reason = if cancelled {
                Some("cancelled".to_owned())
            } else {
                result.get("stopReason").and_then(Value::as_str).map(str::to_owned)
            };
            let _ = tx.send(AcpEvent::TurnDone { stop_reason, error: None });
        }
        PendingMethod::SessionSteering => {
            let outcome = result.get("outcome").and_then(Value::as_str).unwrap_or("");
            match outcome {
                "promptRequired" => {
                    let _ = tx.send(AcpEvent::SteerCompleted {
                        prompt_required: true,
                        error: None,
                    });
                }
                "failed" => {
                    let msg = result
                        .get("message")
                        .or_else(|| result.get("error"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Mid-turn steering failed")
                        .to_owned();
                    let _ = tx.send(AcpEvent::SteerCompleted {
                        prompt_required: false,
                        error: Some(msg),
                    });
                }
                _ => {
                    let _ = tx.send(AcpEvent::SteerCompleted {
                        prompt_required: false,
                        error: None,
                    });
                }
            }
        }
        PendingMethod::SessionSetMode(mode_id) => {
            let _ = tx.send(AcpEvent::CurrentMode(mode_id));
        }
        PendingMethod::SessionSetConfigOption(mode_id) => {
            if let Some(modes) = extract_modes_from_config_options(result.get("configOptions")) {
                let _ = tx.send(AcpEvent::Modes(modes));
            } else {
                let _ = tx.send(AcpEvent::CurrentMode(mode_id));
            }
            if let Some(model) = extract_model_from_config_options(result.get("configOptions")) {
                let _ = tx.send(AcpEvent::Model(model));
            }
        }
    }
}

fn parse_session_updates(params: Option<&Value>) -> Vec<AcpEvent> {
    let Some(update) = params.and_then(|p| p.get("update")) else {
        return Vec::new();
    };
    if update.get("sessionUpdate").and_then(Value::as_str) == Some("config_option_update") {
        let mut out = Vec::new();
        let opts = update.get("configOptions");
        if let Some(model) = extract_model_from_config_options(opts) {
            out.push(AcpEvent::Model(model));
        }
        if let Some(modes) = extract_modes_from_config_options(opts) {
            out.push(AcpEvent::Modes(modes));
        }
        return out;
    }
    let mut out: Vec<AcpEvent> = parse_session_update(params).into_iter().collect();
    if !matches!(out.first(), Some(AcpEvent::Usage(_))) {
        if let Some(usage) = extract_nested_context_usage(update) {
            out.push(AcpEvent::Usage(usage));
        }
    }
    out
}

fn json_u64(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<u64> {
    for &key in keys {
        if let Some(v) = obj.get(key) {
            if let Some(n) = v.as_u64() {
                return Some(n);
            }
            if let Some(f) = v.as_f64() {
                if f.is_finite() && f >= 0.0 {
                    return Some(f.round() as u64);
                }
            }
        }
    }
    None
}

fn extract_context_usage_from_obj(obj: &serde_json::Map<String, Value>) -> Option<ContextUsage> {
    let size = json_u64(
        obj,
        &["size", "contextWindow", "context_window", "contextSize", "context_size", "maxTokens", "max_tokens", "limit"],
    )
    .filter(|&s| s > 0);
    let direct_used = json_u64(
        obj,
        &["used", "usedTokens", "used_tokens", "contextUsed", "context_used", "totalTokens", "total_tokens"],
    );
    let used = direct_used.or_else(|| {
        let input = json_u64(obj, &["inputTokens", "input_tokens", "promptTokens", "prompt_tokens"]);
        let output = json_u64(obj, &["outputTokens", "output_tokens", "completionTokens", "completion_tokens"]);
        let cached_read = json_u64(obj, &["cachedReadTokens", "cached_read_tokens", "cacheReadTokens", "cache_read_tokens"]);
        let cached_write =
            json_u64(obj, &["cachedWriteTokens", "cached_write_tokens", "cacheWriteTokens", "cache_write_tokens"]);
        if input.is_some() || output.is_some() || cached_read.is_some() || cached_write.is_some() {
            Some(
                input
                    .unwrap_or(0)
                    .saturating_add(output.unwrap_or(0))
                    .saturating_add(cached_read.unwrap_or(0))
                    .saturating_add(cached_write.unwrap_or(0)),
            )
        } else {
            None
        }
    });
    match (used, size) {
        (Some(u), s) => Some(ContextUsage { used: u, size: s }),
        (None, Some(s)) => Some(ContextUsage { used: 0, size: Some(s) }),
        (None, None) => None,
    }
}

fn extract_nested_context_usage(value: &Value) -> Option<ContextUsage> {
    let obj = value.as_object()?;
    if let Some(nested) = obj.get("usage").and_then(Value::as_object) {
        if let Some(u) = extract_context_usage_from_obj(nested) {
            return Some(u);
        }
    }
    if let Some(meta_usage) = obj.get("_meta").and_then(|m| m.get("usage")).and_then(Value::as_object) {
        if let Some(u) = extract_context_usage_from_obj(meta_usage) {
            return Some(u);
        }
    }
    None
}

fn extract_context_usage(value: &Value) -> Option<ContextUsage> {
    extract_nested_context_usage(value).or_else(|| extract_context_usage_from_obj(value.as_object()?))
}

fn parse_session_update(params: Option<&Value>) -> Option<AcpEvent> {
    let update = params?.get("update")?;
    let kind = update.get("sessionUpdate")?.as_str()?;
    match kind {
        "user_message_chunk" => extract_content_text(update.get("content")).map(AcpEvent::UserChunk),
        "agent_message_chunk" => extract_content_text(update.get("content")).map(AcpEvent::TextChunk),
        "agent_thought_chunk" => extract_content_text(update.get("content")).map(AcpEvent::ThoughtChunk),
        "tool_call" => {
            let id = update.get("toolCallId")?.as_str()?.to_owned();
            let name = update.get("name").and_then(Value::as_str).map(str::to_owned);
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| name.clone())
                .unwrap_or_else(|| "Tool call".to_owned());
            let tool_kind = update.get("kind").and_then(Value::as_str).map(str::to_owned);
            let status = update.get("status").and_then(Value::as_str).map_or(ToolStatus::Pending, ToolStatus::from_str);
            let output = format_tool_content(update.get("content"), update.get("rawOutput"));
            let raw_input = update.get("rawInput").filter(|v| !v.is_null()).cloned();
            Some(AcpEvent::ToolCall(ToolCallData { id, title, name, kind: tool_kind, status, output, raw_input }))
        }
        "tool_call_update" => {
            let id = update.get("toolCallId")?.as_str()?.to_owned();
            let title = update.get("title").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
            let name = update.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
            let tool_kind = update.get("kind").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
            let status = update.get("status").and_then(Value::as_str).map(ToolStatus::from_str);
            let output_str = format_tool_content(update.get("content"), update.get("rawOutput"));
            let output = (!output_str.is_empty()).then_some(output_str);
            let raw_input = update.get("rawInput").filter(|v| !v.is_null()).cloned();
            Some(AcpEvent::ToolCallUpdate(ToolCallPatch { id, title, name, kind: tool_kind, status, output, raw_input }))
        }
        "session_info_update" => update.get("title").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|t| AcpEvent::Title(t.to_owned())),
        "current_mode_update" => update
            .get("currentModeId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|id| AcpEvent::CurrentMode(id.to_owned())),
        "config_option_update" => extract_model_from_config_options(update.get("configOptions")).map(AcpEvent::Model),
        "available_commands_update" => {
            let cmds = update
                .get("availableCommands")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| {
                            let name = c.get("name")?.as_str()?.trim();
                            if name.is_empty() {
                                return None;
                            }
                            let description = c.get("description").and_then(Value::as_str).unwrap_or("").trim().to_owned();
                            let hint = c
                                .get("input")
                                .and_then(|i| i.get("hint"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            Some(SlashCommand { name: name.to_owned(), description, hint })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            Some(AcpEvent::AvailableCommands(cmds))
        }
        "usage_update" => extract_context_usage(update).map(AcpEvent::Usage),
        _ => None,
    }
}

fn parse_permission_request(request_id: Value, params: Option<&Value>) -> Option<PermissionRequest> {
    let params = params?;
    let tool = params.get("toolCall");
    let tool_call_id = tool.and_then(|t| t.get("toolCallId")).and_then(Value::as_str).map(str::to_owned);
    let name = tool
        .and_then(|t| t.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let kind = tool
        .and_then(|t| t.get("kind"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let title = tool
        .and_then(|t| t.get("title").or_else(|| t.get("name")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Permission requested")
        .to_owned();
    let locations = tool
        .and_then(|t| t.get("locations"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|loc| loc.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut diffs = Vec::new();
    let mut content_texts = Vec::new();
    if let Some(arr) = tool.and_then(|t| t.get("content")).and_then(Value::as_array) {
        for item in arr {
            match item.get("type").and_then(Value::as_str) {
                Some("diff") => {
                    let path = item.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
                    let old_text = item.get("oldText").and_then(Value::as_str).map(str::to_owned);
                    let new_text = item.get("newText").and_then(Value::as_str).unwrap_or("").to_owned();
                    diffs.push(PermissionDiff { path, old_text, new_text });
                }
                Some("content") => {
                    if let Some(text) = extract_content_text(item.get("content")) {
                        content_texts.push(text);
                    }
                }
                _ => {
                    if let Some(text) = extract_content_text(Some(item)) {
                        content_texts.push(text);
                    }
                }
            }
        }
    }
    let raw_input = tool.and_then(|t| t.get("rawInput")).filter(|v| !v.is_null()).cloned();
    let detail = raw_input
        .as_ref()
        .map(|v| serde_json::to_string_pretty(v).unwrap_or_default())
        .filter(|s| !s.is_empty())
        .or_else(|| (!content_texts.is_empty()).then(|| content_texts.join("\n")));
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|o| {
                    Some(PermissionOption {
                        option_id: o.get("optionId")?.as_str()?.to_owned(),
                        name: o.get("name")?.as_str()?.to_owned(),
                        kind: o.get("kind").and_then(Value::as_str).unwrap_or("").to_owned(),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some(PermissionRequest {
        request_id,
        tool_call_id,
        title,
        name,
        kind,
        locations,
        diffs,
        raw_input,
        detail,
        options,
    })
}

fn parse_schema_options(schema: &Value) -> Vec<ElicitationOption> {
    if let Some(arr) = schema.get("oneOf").or_else(|| schema.get("anyOf")).and_then(Value::as_array) {
        let opts: Vec<ElicitationOption> = arr
            .iter()
            .filter_map(|item| {
                let value = item.get("const").and_then(Value::as_str)?.to_owned();
                let label = item
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.clone());
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                Some(ElicitationOption { value, label, description })
            })
            .collect();
        if !opts.is_empty() {
            return opts;
        }
    }
    if let Some(arr) = schema.get("enum").and_then(Value::as_array) {
        let names = schema.get("enumNames").and_then(Value::as_array);
        return arr
            .iter()
            .enumerate()
            .filter_map(|(i, v)| {
                let value = v.as_str()?.to_owned();
                let label = names
                    .and_then(|ns| ns.get(i))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.clone());
                Some(ElicitationOption { value, label, description: None })
            })
            .collect();
    }
    Vec::new()
}

fn parse_elicitation_request(request_id: Value, params: Option<&Value>) -> Result<ElicitationRequest, &'static str> {
    let Some(params) = params else {
        return Err("Missing elicitation params");
    };
    let mode = params.get("mode").and_then(Value::as_str).unwrap_or("form");
    if mode != "form" {
        return Err("Only form elicitation mode is supported");
    }
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let Some(schema) = params.get("requestedSchema") else {
        return Err("Missing requestedSchema");
    };
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return Err("Missing requestedSchema.properties");
    };
    let required: std::collections::HashSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut fields = Vec::new();
    for (key, prop) in props {
        let is_req = required.contains(key.as_str());
        let label = prop
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_default();
        let description = prop
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let prop_type = prop.get("type").and_then(Value::as_str);

        let kind = match prop_type {
            Some("boolean") => Some(ElicitationFieldKind::Boolean),
            Some("array") => {
                let opts = prop.get("items").map(parse_schema_options).unwrap_or_default();
                (!opts.is_empty()).then_some(ElicitationFieldKind::MultiSelect(opts))
            }
            Some("string") | None => {
                let opts = parse_schema_options(prop);
                (!opts.is_empty()).then_some(ElicitationFieldKind::SingleSelect(opts))
            }
            _ => None,
        };

        if let Some(kind) = kind {
            fields.push(ElicitationField { key: key.clone(), label, description, required: is_req, kind });
        } else if is_req {
            return Err("Unsupported required field type in requestedSchema");
        }
    }

    if fields.is_empty() {
        return Err("No selectable fields in requestedSchema");
    }

    Ok(ElicitationRequest { request_id, message, fields })
}

fn extract_content_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(s) = content.as_str() {
        return (!s.is_empty()).then(|| s.to_owned());
    }
    if content.get("type").and_then(Value::as_str) == Some("text") {
        let text = content.get("text").and_then(Value::as_str)?;
        return (!text.is_empty()).then(|| text.to_owned());
    }
    None
}

fn format_tool_content(content: Option<&Value>, raw_output: Option<&Value>) -> String {
    let mut parts = Vec::new();
    if let Some(arr) = content.and_then(Value::as_array) {
        for item in arr {
            match item.get("type").and_then(Value::as_str) {
                Some("content") => {
                    if let Some(text) = extract_content_text(item.get("content")) {
                        parts.push(text);
                    }
                }
                Some("diff") => {
                    let path = item.get("path").and_then(Value::as_str).unwrap_or("(file)");
                    let new_text = item.get("newText").and_then(Value::as_str).unwrap_or("");
                    parts.push(format!("diff: {path}\n{new_text}"));
                }
                _ => {
                    if let Some(text) = extract_content_text(Some(item)) {
                        parts.push(text);
                    }
                }
            }
        }
    }
    if parts.is_empty() {
        if let Some(raw) = raw_output.filter(|v| !v.is_null()) {
            if let Some(s) = raw.as_str() {
                if !s.is_empty() {
                    parts.push(s.to_owned());
                }
            } else if let Ok(s) = serde_json::to_string_pretty(raw) {
                parts.push(s);
            }
        }
    }
    parts.join("\n")
}

fn extract_model_from_config_options(options: Option<&Value>) -> Option<String> {
    let arr = options?.as_array()?;
    let opt = arr
        .iter()
        .find(|o| o.get("category").and_then(Value::as_str) == Some("model") || o.get("id").and_then(Value::as_str) == Some("model"))?;
    let current = opt.get("currentValue").and_then(Value::as_str)?;
    // Prefer the human-readable option name if present, else the raw id.
    let name = opt
        .get("options")
        .and_then(Value::as_array)
        .and_then(|opts| opts.iter().find(|o| o.get("value").and_then(Value::as_str) == Some(current)))
        .and_then(|o| o.get("name").and_then(Value::as_str));
    Some(name.unwrap_or(current).to_owned())
}

fn extract_modes(result: &Value) -> Option<SessionModes> {
    if let Some(modes) = result.get("modes") {
        let current_id = modes.get("currentModeId").and_then(Value::as_str).filter(|s| !s.is_empty());
        let available: Vec<SessionMode> = modes
            .get("availableModes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| {
                        let id = m.get("id")?.as_str()?.trim();
                        if id.is_empty() {
                            return None;
                        }
                        let name = m
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(id)
                            .to_owned();
                        let description = m
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        Some(SessionMode { id: id.to_owned(), name, description })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if let Some(current_id) = current_id {
            if !available.is_empty() {
                return Some(SessionModes { current_id: current_id.to_owned(), available });
            }
        }
    }
    extract_modes_from_config_options(result.get("configOptions"))
}

fn extract_modes_from_config_options(options: Option<&Value>) -> Option<SessionModes> {
    let arr = options?.as_array()?;
    let opt = arr
        .iter()
        .find(|o| o.get("category").and_then(Value::as_str) == Some("mode") || o.get("id").and_then(Value::as_str) == Some("mode"))?;
    let current_id = opt.get("currentValue").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let mut available = Vec::new();
    let mut push_item = |item: &Value| {
        let Some(id) = item.get("value").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_owned();
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        available.push(SessionMode { id: id.to_owned(), name, description });
    };
    if let Some(opts) = opt.get("options").and_then(Value::as_array) {
        for item in opts {
            if let Some(group_opts) = item.get("options").and_then(Value::as_array) {
                for sub in group_opts {
                    push_item(sub);
                }
            } else {
                push_item(item);
            }
        }
    }
    if available.is_empty() {
        return None;
    }
    Some(SessionModes { current_id: current_id.to_owned(), available })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedInvocation {
    bin: PathBuf,
    args: Vec<String>,
    env: Vec<(String, String)>,
    shell_path: Option<String>,
}

/// Resolves `program` + `args`: first checks direct paths / `PATH` / standard
/// install directories; if a bare name is not found, asks the user's interactive
/// shell (`zsh` / `bash`) whether it's an alias or lives on the shell's `PATH`.
fn resolve_invocation(program: &str, args: &[String]) -> ResolvedInvocation {
    if let Some(bin) = find_binary(program, None) {
        return ResolvedInvocation { bin, args: args.to_vec(), env: Vec::new(), shell_path: None };
    }
    let Some(lookup) = lookup_in_shell(program) else {
        return ResolvedInvocation { bin: PathBuf::from(program), args: args.to_vec(), env: Vec::new(), shell_path: None };
    };
    if let Some(alias) = lookup.alias {
        if let Some((env, expanded_prog, expanded_args)) = parse_alias_expansion(&alias) {
            let bin = find_binary(&expanded_prog, lookup.env_path.as_deref()).unwrap_or_else(|| PathBuf::from(&expanded_prog));
            let default_args = if args.first().map(String::as_str) == Some("acp")
                && !expanded_args.iter().any(|a| a == "acp")
                && !has_mode_flag(&expanded_args)
            {
                probe_binary_default_args(&bin)
            } else {
                vec!["acp".to_owned()]
            };
            let merged = merge_alias_args_with_default(&default_args, &expanded_args, args);
            return ResolvedInvocation { bin, args: merged, env, shell_path: lookup.env_path };
        }
    }
    if let Some(path) = lookup.bin_path {
        return ResolvedInvocation { bin: PathBuf::from(path), args: args.to_vec(), env: Vec::new(), shell_path: lookup.env_path };
    }
    ResolvedInvocation { bin: PathBuf::from(program), args: args.to_vec(), env: Vec::new(), shell_path: lookup.env_path }
}

/// Splits an alias body into optional leading `KEY=VAL` env pairs, the target
/// program, and its trailing arguments.
fn parse_alias_expansion(alias: &str) -> Option<(Vec<(String, String)>, String, Vec<String>)> {
    let words = split_shell_words(alias);
    let mut env = Vec::new();
    let mut iter = words.into_iter().peekable();
    while let Some(w) = iter.peek() {
        if let Some((k, v)) = w.split_once('=') {
            if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !k.starts_with(|c: char| c.is_ascii_digit()) {
                env.push((k.to_owned(), v.to_owned()));
                iter.next();
                continue;
            }
        }
        break;
    }
    let prog = iter.next()?;
    let rest: Vec<String> = iter.collect();
    Some((env, prog, rest))
}

/// Combines arguments from an expanded shell alias with the args passed to `/r`.
fn merge_alias_args(expanded: &[String], original: &[String]) -> Vec<String> {
    if original.first().map(String::as_str) == Some("acp") {
        if expanded.iter().any(|a| a == "acp") {
            let mut out = expanded.to_vec();
            out.extend_from_slice(&original[1..]);
            return out;
        }
        if expanded.first().is_some_and(|a| a.starts_with('-')) {
            let mut out = vec!["acp".to_owned()];
            out.extend_from_slice(expanded);
            out.extend_from_slice(&original[1..]);
            return out;
        }
    }
    let mut out = expanded.to_vec();
    out.extend_from_slice(original);
    out
}

/// Like [`merge_alias_args`], but translates the synthesized `acp` arg into
/// `default_args` (e.g. `["--mode", "rpc"]`) when the resolved binary defaults
/// to RPC mode and the alias does not already select a mode or `acp`.
fn merge_alias_args_with_default(default_args: &[String], expanded: &[String], original: &[String]) -> Vec<String> {
    if is_rpc_mode_invocation(default_args) && original.first().map(String::as_str) == Some("acp") {
        if expanded.iter().any(|a| a == "acp") || has_mode_flag(expanded) {
            let mut out = expanded.to_vec();
            out.extend_from_slice(&original[1..]);
            return out;
        }
        let mut out = default_args.to_vec();
        out.extend_from_slice(expanded);
        out.extend_from_slice(&original[1..]);
        return out;
    }
    merge_alias_args(expanded, original)
}

#[derive(Debug, Default)]
struct ShellLookup {
    alias: Option<String>,
    bin_path: Option<String>,
    env_path: Option<String>,
}

fn lookup_in_shell(program: &str) -> Option<ShellLookup> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_owned());
    let shell_name = Path::new(&shell).file_name().and_then(|s| s.to_str()).unwrap_or("");
    let script = match shell_name {
        "zsh" => {
            r#"if (( ${+aliases[$1]} )); then print -r -- "__RIVET_ALIAS__${aliases[$1]}"; elif p=$(whence -p -- "$1" 2>/dev/null); then print -r -- "__RIVET_PATH__$p"; fi; print -r -- "__RIVET_ENV_PATH__$PATH""#
        }
        "bash" => {
            r#"if [[ -n "${BASH_ALIASES[$1]+x}" ]]; then printf '__RIVET_ALIAS__%s\n' "${BASH_ALIASES[$1]}"; elif p=$(type -P -- "$1" 2>/dev/null); then printf '__RIVET_PATH__%s\n' "$p"; fi; printf '__RIVET_ENV_PATH__%s\n' "$PATH""#
        }
        _ => return None,
    };
    let output = Command::new(&shell)
        .args(["-ic", script, "--", program])
        .env("SHELL_SESSIONS_DISABLE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    Some(parse_shell_lookup(&stdout))
}

fn parse_shell_lookup(stdout: &str) -> ShellLookup {
    let mut out = ShellLookup::default();
    for line in stdout.lines() {
        if let Some(a) = line.strip_prefix("__RIVET_ALIAS__") {
            if !a.trim().is_empty() {
                out.alias = Some(a.to_owned());
            }
        } else if let Some(p) = line.strip_prefix("__RIVET_PATH__") {
            if !p.trim().is_empty() {
                out.bin_path = Some(p.trim().to_owned());
            }
        } else if let Some(p) = line.strip_prefix("__RIVET_ENV_PATH__") {
            if !p.trim().is_empty() {
                out.env_path = Some(p.trim().to_owned());
            }
        }
    }
    out
}

/// Resolves a binary name against `PATH`, optional interactive-shell `PATH`,
/// and common user install prefixes when launched from Finder with launchd's
/// minimal `PATH`. Returns `None` if a bare name was not found on disk.
fn find_binary(program: &str, extra_path: Option<&str>) -> Option<PathBuf> {
    let p = PathBuf::from(program);
    if p.components().count() > 1 {
        return Some(p);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(program);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    if let Some(path) = extra_path {
        for dir in std::env::split_paths(path) {
            let candidate = dir.join(program);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let home = dirs::home_dir().unwrap_or_default();
    for dir in [
        home.join(".bun/bin"),
        home.join(".cargo/bin"),
        home.join(".local/bin"),
        home.join(".claude/local"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ] {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

fn path_for(bin: &Path, extra_path: Option<&str>) -> OsString {
    let home = dirs::home_dir().unwrap_or_default();
    let mut dirs: Vec<PathBuf> = bin.parent().filter(|d| !d.as_os_str().is_empty()).map(PathBuf::from).into_iter().collect();
    if let Some(path) = extra_path {
        dirs.extend(std::env::split_paths(path));
    }
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    dirs.extend([
        home.join(".bun/bin"),
        home.join(".cargo/bin"),
        home.join(".local/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ]);
    std::env::join_paths(dirs).unwrap_or_default()
}

/// Returns `true` if `text` contains a GitHub (or GitHub Enterprise) pull
/// request URL such as `https://github.com/owner/repo/pull/42`.
pub(crate) fn contains_github_pr_url(text: &str) -> bool {
    let mut rest = text;
    while let Some(pos) = rest.find("/pull/") {
        let before = &rest[..pos];
        let after = &rest[pos + "/pull/".len()..];
        let digits_len = after.bytes().take_while(u8::is_ascii_digit).count();
        let valid_num = digits_len > 0
            && after
                .as_bytes()
                .get(digits_len)
                .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_' && *b != b'-');
        if valid_num {
            let url_start = before
                .rfind(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '`' | '{' | '}' | ',')
                })
                .map_or(0, |i| i + 1);
            let prefix = &before[url_start..];
            if let Some(after_scheme) = prefix.strip_prefix("https://").or_else(|| prefix.strip_prefix("http://")) {
                let mut segs = after_scheme.split('/');
                let host = segs.next().unwrap_or("");
                let owner = segs.next().unwrap_or("");
                let repo = segs.next().unwrap_or("");
                if !host.is_empty() && !owner.is_empty() && !repo.is_empty() && segs.next().is_none() {
                    return true;
                }
            }
        }
        rest = &rest[pos + "/pull/".len()..];
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShellPrKind {
    None,
    ReadOnly,
    Mutates,
}

fn split_shell_segments(input: &str) -> Vec<Vec<String>> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    let mut in_token = false;

    let flush_word = |words: &mut Vec<String>, cur: &mut String, in_token: &mut bool| {
        if *in_token {
            words.push(std::mem::take(cur));
            *in_token = false;
        }
    };

    while let Some(c) = chars.next() {
        match c {
            '\\' if quote != Some('\'') => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                    in_token = true;
                }
            }
            '\'' | '"' => match quote {
                None => {
                    quote = Some(c);
                    in_token = true;
                }
                Some(q) if q == c => quote = None,
                Some(_) => {
                    cur.push(c);
                    in_token = true;
                }
            },
            ';' | '|' | '&' | '\n' if quote.is_none() => {
                flush_word(&mut words, &mut cur, &mut in_token);
                if !words.is_empty() {
                    segments.push(std::mem::take(&mut words));
                }
            }
            c if c.is_whitespace() && quote.is_none() => {
                flush_word(&mut words, &mut cur, &mut in_token);
            }
            _ => {
                cur.push(c);
                in_token = true;
            }
        }
    }
    flush_word(&mut words, &mut cur, &mut in_token);
    if !words.is_empty() {
        segments.push(words);
    }
    segments
}

fn is_env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

fn api_path_targets_pulls(arg: &str) -> bool {
    let path = arg.split(['?', '#']).next().unwrap_or(arg).trim_end_matches('/');
    path.ends_with("/pulls")
}

fn api_is_explicit_get(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-X" || a == "--method" {
            if args.get(i + 1).is_some_and(|v| v.eq_ignore_ascii_case("GET")) {
                return true;
            }
            i += 2;
            continue;
        }
        if let Some(v) = a.strip_prefix("-X").filter(|s| !s.is_empty()).or_else(|| a.strip_prefix("--method=")) {
            if v.eq_ignore_ascii_case("GET") {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn classify_shell_pr_command_depth(cmd: &str, depth: u8) -> ShellPrKind {
    if depth > 3 {
        return ShellPrKind::None;
    }
    let mut saw_read_only = false;
    for seg in split_shell_segments(cmd) {
        let mut idx = 0;
        while idx < seg.len() {
            let w = seg[idx].as_str();
            if is_env_assignment(w) || matches!(w, "env" | "command" | "exec" | "nohup" | "time") {
                idx += 1;
                continue;
            }
            break;
        }
        let Some(prog) = seg.get(idx) else {
            continue;
        };
        let bin = harness_key(prog);
        let rest = &seg[idx + 1..];
        match bin.as_str() {
            "sh" | "bash" | "zsh" => {
                let mut i = 0;
                while i < rest.len() {
                    let a = rest[i].as_str();
                    if a.starts_with('-') && a.contains('c') && !a.starts_with("--") {
                        if let Some(script) = rest.get(i + 1) {
                            match classify_shell_pr_command_depth(script, depth + 1) {
                                ShellPrKind::Mutates => return ShellPrKind::Mutates,
                                ShellPrKind::ReadOnly => saw_read_only = true,
                                ShellPrKind::None => {}
                            }
                        }
                        break;
                    }
                    i += 1;
                }
            }
            "hub" => {
                if rest.iter().find(|a| !a.starts_with('-')).map(String::as_str) == Some("pull-request") {
                    return ShellPrKind::Mutates;
                }
            }
            "gh" => {
                let mut i = 0;
                while i < rest.len() {
                    let a = rest[i].as_str();
                    if a == "-R" || a == "--repo" {
                        i += 2;
                        continue;
                    }
                    if a.starts_with('-') {
                        i += 1;
                        continue;
                    }
                    break;
                }
                let Some(sub) = rest.get(i).map(String::as_str) else {
                    continue;
                };
                let sub_args = &rest[i + 1..];
                if sub == "pr" {
                    let mut j = 0;
                    while j < sub_args.len() {
                        let a = sub_args[j].as_str();
                        if a == "-R" || a == "--repo" {
                            j += 2;
                            continue;
                        }
                        if a.starts_with('-') {
                            j += 1;
                            continue;
                        }
                        break;
                    }
                    match sub_args.get(j).map(String::as_str) {
                        Some("create" | "ready" | "merge" | "close" | "reopen" | "edit") => {
                            return ShellPrKind::Mutates;
                        }
                        Some("view" | "list" | "status" | "checks" | "diff" | "checkout") => {
                            saw_read_only = true;
                        }
                        _ => {}
                    }
                } else if sub == "api" && sub_args.iter().any(|a| api_path_targets_pulls(a)) {
                    if api_is_explicit_get(sub_args) {
                        saw_read_only = true;
                    } else {
                        return ShellPrKind::Mutates;
                    }
                }
            }
            _ => {}
        }
    }
    if saw_read_only { ShellPrKind::ReadOnly } else { ShellPrKind::None }
}

/// Returns `true` if `cmd` invokes a PR-creating or PR-mutating CLI command
/// (`gh pr create`, `gh pr ready`, `gh pr merge`, `hub pull-request`, etc.).
#[cfg(test)]
pub(crate) fn command_mutates_pr(cmd: &str) -> bool {
    classify_shell_pr_command_depth(cmd, 0) == ShellPrKind::Mutates
}

fn strip_command_title_prefix(title: &str) -> &str {
    let trimmed = title.trim();
    if let Some((prefix, rest)) = trimmed.split_once(':') {
        let p = prefix.trim().to_ascii_lowercase();
        if matches!(p.as_str(), "bash" | "sh" | "zsh" | "shell" | "run_command" | "execute" | "exec" | "run" | "running") {
            return rest.trim();
        }
    }
    for prefix in ["run ", "running ", "exec ", "execute "] {
        if trimmed.len() > prefix.len() && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix) {
            return trimmed[prefix.len()..].trim();
        }
    }
    trimmed
}

fn identifier_tokens(name: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if c.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
        prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        cur.push(c.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn local_tool_segment(name: &str) -> &str {
    let tail = name.rsplit("__").next().unwrap_or(name);
    let tail = tail.rsplit(':').next().unwrap_or(tail);
    tail.rsplit('/').next().unwrap_or(tail)
}

/// Returns `true` if a tool's identifier names a PR creation or mutation tool
/// (e.g. `create_pull_request`, `mcp__github__create_pull_request`, `open_pr`).
pub(crate) fn is_pr_tool_name(name: &str) -> bool {
    let tokens = identifier_tokens(local_tool_segment(name));
    if tokens.is_empty() {
        return false;
    }
    if matches!(
        tokens[0].as_str(),
        "get" | "list" | "fetch" | "view" | "read" | "search" | "find" | "show" | "check" | "describe" | "lookup"
    ) {
        return false;
    }
    let has_verb = tokens.iter().any(|t| {
        matches!(
            t.as_str(),
            "create" | "open" | "submit" | "make" | "new" | "merge" | "close" | "reopen" | "update" | "edit" | "ready"
        )
    });
    if !has_verb {
        return false;
    }
    let has_pr_noun = tokens.iter().any(|t| matches!(t.as_str(), "pr" | "pullrequest" | "mergerequest"))
        || tokens.windows(2).any(|w| {
            matches!(
                (w[0].as_str(), w[1].as_str()),
                ("pull", "request" | "requests") | ("merge", "request" | "requests")
            )
        });
    has_pr_noun
}

fn is_read_only_mcp_tool_name(name: &str) -> bool {
    let tokens = identifier_tokens(local_tool_segment(name));
    tokens.first().is_some_and(|t| {
        matches!(
            t.as_str(),
            "get" | "list" | "fetch" | "view" | "read" | "search" | "find" | "show" | "check" | "describe" | "lookup"
        )
    })
}

fn extract_shell_commands(raw_input: Option<&Value>, title: &str) -> Vec<String> {
    let mut cmds = Vec::new();
    let stripped_title = strip_command_title_prefix(title);
    if !stripped_title.is_empty() {
        cmds.push(stripped_title.to_owned());
    }
    match raw_input {
        Some(Value::String(s)) if !s.trim().is_empty() => cmds.push(s.clone()),
        Some(Value::Object(map)) => {
            for key in ["CommandLine", "command", "cmd", "script", "bash", "shell", "input"] {
                if let Some(s) = map.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                    cmds.push(s.to_owned());
                }
            }
            if let Some(args) = map.get("args").and_then(Value::as_array) {
                let parts: Vec<&str> = args.iter().filter_map(Value::as_str).collect();
                if !parts.is_empty() {
                    let mut joined = String::new();
                    if let Some(prog) = map
                        .get("program")
                        .or_else(|| map.get("binary"))
                        .or_else(|| map.get("executable"))
                        .and_then(Value::as_str)
                    {
                        joined.push_str(prog);
                        joined.push(' ');
                    }
                    joined.push_str(&parts.join(" "));
                    cmds.push(joined);
                }
            }
        }
        _ => {}
    }
    cmds
}

/// Returns `true` when a completed ACP tool call appears to have created or
/// mutated a pull request (by tool name, shell command, or PR URL in output).
pub(crate) fn tool_indicates_pr_change(
    name: Option<&str>,
    kind: Option<&str>,
    title: &str,
    raw_input: Option<&Value>,
    output: &str,
) -> bool {
    if name.is_some_and(is_pr_tool_name) {
        return true;
    }
    let cmds = extract_shell_commands(raw_input, title);
    let mut saw_read_only_cmd = false;
    for cmd in &cmds {
        match classify_shell_pr_command_depth(cmd, 0) {
            ShellPrKind::Mutates => return true,
            ShellPrKind::ReadOnly => saw_read_only_cmd = true,
            ShellPrKind::None => {}
        }
    }
    if contains_github_pr_url(output) {
        let icon = crate::icons::ToolIcon::resolve(name, kind, title);
        let can_create_pr = matches!(
            icon,
            crate::icons::ToolIcon::Bash
                | crate::icons::ToolIcon::Eval
                | crate::icons::ToolIcon::Task
                | crate::icons::ToolIcon::Mcp
                | crate::icons::ToolIcon::Web
                | crate::icons::ToolIcon::Other
        );
        if !can_create_pr {
            return false;
        }
        if icon == crate::icons::ToolIcon::Mcp && name.is_some_and(is_read_only_mcp_tool_name) {
            return false;
        }
        if saw_read_only_cmd {
            return false;
        }
        return true;
    }
    false
}

/// Extracts an explicit working directory from a tool call's `rawInput`, if set.
pub(crate) fn tool_raw_input_cwd(raw_input: Option<&Value>) -> Option<String> {
    let map = raw_input?.as_object()?;
    for key in ["cwd", "Cwd", "workdir", "WorkDir", "working_directory", "workingDirectory", "directory"] {
        if let Some(raw) = map.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            let clean = if raw.len() > 1 { raw.trim_end_matches('/') } else { raw };
            return Some(clean.to_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rivet_command_variants() {
        let acp_only = |_: &str| vec!["acp".to_owned()];
        let def = parse_command_inner(&[], None, &BTreeMap::new(), acp_only);
        assert_eq!(def.program, "omp");
        assert_eq!(def.args, vec!["acp"]);
        assert_eq!(def.label, "omp");
        assert_eq!(def.display, "omp acp");

        let omp = parse_command_inner(&["omp".into()], None, &BTreeMap::new(), acp_only);
        assert_eq!(omp.program, "omp");
        assert_eq!(omp.args, vec!["acp"]);
        assert_eq!(omp.label, "omp");
        assert_eq!(omp.display, "omp acp");

        let goose = parse_command_inner(&["goose".into()], None, &BTreeMap::new(), acp_only);
        assert_eq!(goose.program, "goose");
        assert_eq!(goose.args, vec!["acp"]);
        assert_eq!(goose.label, "goose");
        assert_eq!(goose.display, "goose acp");

        let rpc_probe = |bin: &str| {
            if harness_key(bin) == "custom-rpc" {
                vec!["--mode".to_owned(), "rpc".to_owned()]
            } else {
                vec!["acp".to_owned()]
            }
        };
        let single = parse_command_inner(&["custom-rpc".into()], None, &BTreeMap::new(), rpc_probe);
        assert_eq!(single.program, "custom-rpc");
        assert_eq!(single.args, vec!["--mode", "rpc"]);
        assert_eq!(single.label, "custom-rpc");
        assert_eq!(single.display, "custom-rpc --mode rpc");

        let rpc_flags = parse_command_inner(&["custom-rpc".into(), "--no-permission".into()], None, &BTreeMap::new(), rpc_probe);
        assert_eq!(rpc_flags.program, "custom-rpc");
        assert_eq!(rpc_flags.args, vec!["--mode", "rpc", "--no-permission"]);
        assert_eq!(rpc_flags.display, "custom-rpc --mode rpc --no-permission");

        let explicit = parse_command_inner(&["/usr/local/bin/rho".into(), "acp".into(), "--t3code".into()], None, &BTreeMap::new(), rpc_probe);
        assert_eq!(explicit.program, "/usr/local/bin/rho");
        assert_eq!(explicit.args, vec!["acp", "--t3code"]);
        assert_eq!(explicit.label, "rho");
        assert_eq!(explicit.display, "rho acp --t3code");
    }

    #[test]
    fn detects_default_args_from_help_and_settings_acp_args() {
        // omp-style help lists both rpc and acp under --mode → prefers acp.
        let omp_help = "FLAGS\n  --mode=<value>   Output mode: text (default), json, rpc, acp, or rpc-ui\n";
        assert_eq!(detect_default_args_from_help(omp_help), vec!["acp"]);

        // rho-style multi-line clap help lists --mode with interactive/rpc/json and no acp → --mode rpc.
        let rho_help = "Options:\n      --mode <MODE>\n          Execution mode: interactive, rpc, or json [default: interactive]\n";
        assert_eq!(detect_default_args_from_help(rho_help), vec!["--mode", "rpc"]);

        // Subcommand-based ACP CLI → acp.
        let goose_help = "Commands:\n  acp    Start ACP server\n";
        assert_eq!(detect_default_args_from_help(goose_help), vec!["acp"]);

        // Unknown / empty help → fallback acp.
        assert_eq!(detect_default_args_from_help(""), vec!["acp"]);

        // settings.acpArgs overrides auto-detection for any harness name.
        let mut settings: Settings = serde_json::from_value(json!({})).unwrap();
        settings.extra.insert(
            ACP_ARGS_KEY.into(),
            json!({
                "AGY": "acp --sandbox",
                "/usr/local/bin/mycli": " --mode rpc --no-permission ",
                "blank": "   ",
            }),
        );
        let parsed = default_args_of(&settings);
        assert_eq!(parsed.get("agy").map(String::as_str), Some("acp --sandbox"));
        assert_eq!(parsed.get("mycli").map(String::as_str), Some("--mode rpc --no-permission"));
        assert!(!parsed.contains_key("blank"));

        let spec = parse_command_with_settings(&["agy".into()], &settings);
        assert_eq!(spec.args, vec!["acp", "--sandbox"]);
        assert_eq!(spec.display, "agy acp --sandbox");

        let rpc_spec = parse_command_with_settings(&["mycli".into()], &settings);
        assert_eq!(rpc_spec.args, vec!["--mode", "rpc", "--no-permission"]);

        let rpc_extra = parse_command_with_settings(&["mycli".into(), "--smol".into()], &settings);
        assert_eq!(rpc_extra.args, vec!["--mode", "rpc", "--no-permission", "--smol"]);

        // End-to-end --help probe on a real executable script (not named rho).
        let dir = std::env::temp_dir().join(format!("rivet-help-probe-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let script = dir.join("custom-agent");
        std::fs::write(
            &script,
            "#!/bin/sh\necho 'Options:'\necho '  --mode <MODE>'\necho '      Execution mode: interactive, rpc, or json'\n",
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }
        let empty: Settings = serde_json::from_value(json!({})).unwrap();
        let probed = parse_command_with_settings(&[script.to_str().unwrap().into()], &empty);
        assert_eq!(probed.args, vec!["--mode", "rpc"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_session_update_variants() {
        let chunk = parse_session_update(Some(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "hello" }
            }
        })));
        assert_eq!(chunk, Some(AcpEvent::TextChunk("hello".into())));

        let thought = parse_session_update(Some(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": "hmm" }
            }
        })));
        assert_eq!(thought, Some(AcpEvent::ThoughtChunk("hmm".into())));

        let call = parse_session_update(Some(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc1",
                "title": "Read README.md",
                "name": "read",
                "kind": "read",
                "status": "in_progress"
            }
        })));
        assert_eq!(
            call,
            Some(AcpEvent::ToolCall(ToolCallData {
                id: "tc1".into(),
                title: "Read README.md".into(),
                name: Some("read".into()),
                kind: Some("read".into()),
                status: ToolStatus::InProgress,
                output: String::new(),
                raw_input: None,
            }))
        );

        let patch = parse_session_update(Some(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc1",
                "status": "completed",
                "content": [{ "type": "content", "content": { "type": "text", "text": "ok" } }]
            }
        })));
        assert_eq!(
            patch,
            Some(AcpEvent::ToolCallUpdate(ToolCallPatch {
                id: "tc1".into(),
                title: None,
                name: None,
                kind: None,
                status: Some(ToolStatus::Completed),
                output: Some("ok".into()),
                raw_input: None,
            }))
        );
    }

    #[test]
    fn parses_permission_request() {
        let req = parse_permission_request(
            json!(5),
            Some(&json!({
                "sessionId": "s1",
                "toolCall": { "toolCallId": "c1", "title": "Run cargo test", "rawInput": { "cmd": "cargo test" } },
                "options": [
                    { "optionId": "allow-once", "name": "Allow once", "kind": "allow_once" },
                    { "optionId": "reject-once", "name": "Reject", "kind": "reject_once" }
                ]
            })),
        )
        .unwrap();
        assert_eq!(req.request_id, json!(5));
        assert_eq!(req.title, "Run cargo test");
        assert_eq!(req.options.len(), 2);
        assert_eq!(req.options[0].option_id, "allow-once");
    }

    #[test]
    fn extracts_model_name_from_config_options() {
        let opts = json!([
            { "id": "mode", "category": "mode", "currentValue": "default" },
            {
                "id": "model",
                "category": "model",
                "currentValue": "google/gemini-4-neon",
                "options": [
                    { "value": "google/gemini-4-neon", "name": "Gemini 4 Neon" }
                ]
            }
        ]);
        assert_eq!(extract_model_from_config_options(Some(&opts)), Some("Gemini 4 Neon".into()));
    }

    #[test]
    fn roundtrips_initialize_session_prompt_and_permission_over_stdio() {
        // Minimal mock ACP agent over stdio: handles initialize, session/new,
        // session/prompt (emitting thought, tool_call, permission request,
        // tool_call_update, text chunk, and prompt result).
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-acp","title":"Mock ACP","version":"0.1"},"agentCapabilities":{"mcpCapabilities":{"http":true},"promptCapabilities":{"image":true}}}}'
      ;;
    *'"method":"session/new"'*'"url":"http://127.0.0.1:41779/mcp?tab=7"'*'"name":"X-Rivet-Tab"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_1","configOptions":[{"id":"model","category":"model","currentValue":"m1","options":[{"value":"m1","name":"Mock Model"}]}]}}'
      ;;
    *'"method":"session/prompt"'*'"type":"image"'*'"mimeType":"image/png"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_1","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"thinking..."}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_1","update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","title":"Run ls","name":"bash","kind":"execute","status":"pending"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","id":99,"method":"session/request_permission","params":{"sessionId":"sess_1","toolCall":{"toolCallId":"tc_1","title":"Run ls"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}'
      ;;
    *'"id":99'*'"optionId":"allow"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_1","update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_1","status":"completed","content":[{"type":"content","content":{"type":"text","text":"Cargo.toml"}}]}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"All set."}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
      ;;
  esac
done
"#;
        let mcp = McpServerConfig::Http {
            name: "rivet".into(),
            url: "http://127.0.0.1:41779/mcp?tab=7".into(),
            headers: vec![("X-Rivet-Tab".into(), "7".into())],
        };
        let (client, mut rx) = AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), script.into()], vec![mcp], None).unwrap();
        let next = |rx: &mut UnboundedReceiver<AcpEvent>| {
            for _ in 0..200 {
                if let Ok(ev) = rx.try_recv() {
                    return ev;
                }
                thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("timed out waiting for ACP event");
        };

        assert_eq!(
            next(&mut rx),
            AcpEvent::Ready {
                session_id: "sess_1".into(),
                agent_name: Some("Mock ACP".into()),
                model: Some("Mock Model".into()),
                modes: None,
            }
        );

        client
            .send_prompt_blocks(&[
                PromptBlock::Text("hello".into()),
                PromptBlock::Image { mime_type: "image/png".into(), data: "AAAA".into() },
            ])
            .unwrap();
        assert_eq!(next(&mut rx), AcpEvent::ThoughtChunk("thinking...".into()));
        assert!(matches!(next(&mut rx), AcpEvent::ToolCall(tc) if tc.id == "tc_1" && tc.status == ToolStatus::Pending));

        let AcpEvent::PermissionRequest(req) = next(&mut rx) else {
            panic!("expected permission request");
        };
        assert_eq!(req.request_id, json!(99));
        client.respond_permission(req.request_id, Some("allow"));

        assert!(matches!(
            next(&mut rx),
            AcpEvent::ToolCallUpdate(p) if p.id == "tc_1" && p.status == Some(ToolStatus::Completed) && p.output.as_deref() == Some("Cargo.toml")
        ));
        assert_eq!(next(&mut rx), AcpEvent::TextChunk("All set.".into()));
        assert_eq!(
            next(&mut rx),
            AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None }
        );

        client.close();
    }

    #[test]
    fn loads_existing_session_replays_history_and_falls_back_on_error() {
        let next = |rx: &mut UnboundedReceiver<AcpEvent>| {
            for _ in 0..200 {
                if let Ok(ev) = rx.try_recv() {
                    return ev;
                }
                thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("timed out waiting for ACP event");
        };

        // 1. Successful session/load replays user & agent chunks, then emits Ready.
        let replay_script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock","title":"Mock"},"agentCapabilities":{"loadSession":true}}}'
      ;;
    *'"method":"session/load"'*'"sessionId":"sess_saved"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_saved","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"prior question"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_saved","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"prior answer"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"configOptions":[{"id":"model","category":"model","currentValue":"m2","options":[{"value":"m2","name":"Restored Model"}]}]}}'
      ;;
  esac
done
"#;
        let (client, mut rx) = AcpClient::spawn(
            "/tmp",
            "/bin/sh",
            &["-c".into(), replay_script.into()],
            Vec::new(),
            Some("sess_saved".into()),
        )
        .unwrap();
        assert_eq!(next(&mut rx), AcpEvent::UserChunk("prior question".into()));
        assert_eq!(next(&mut rx), AcpEvent::TextChunk("prior answer".into()));
        assert_eq!(
            next(&mut rx),
            AcpEvent::Ready {
                session_id: "sess_saved".into(),
                agent_name: Some("Mock".into()),
                model: Some("Restored Model".into()),
                modes: None,
            }
        );
        client.close();

        // 2. Failed session/load automatically falls back to session/new.
        let fallback_script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock"},"agentCapabilities":{"loadSession":true}}}'
      ;;
    *'"method":"session/load"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-32002,"message":"Session not found"}}'
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"sessionId":"sess_fresh"}}'
      ;;
  esac
done
"#;
        let (client2, mut rx2) = AcpClient::spawn(
            "/tmp",
            "/bin/sh",
            &["-c".into(), fallback_script.into()],
            Vec::new(),
            Some("sess_missing".into()),
        )
        .unwrap();
        assert_eq!(
            next(&mut rx2),
            AcpEvent::Ready {
                session_id: "sess_fresh".into(),
                agent_name: Some("mock".into()),
                model: None,
                modes: None,
            }
        );
        client2.close();
    }

    #[test]
    fn parses_available_commands_update() {
        let ev = parse_session_update(Some(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "available_commands_update",
                "availableCommands": [
                    { "name": "switch", "description": "Switch model", "input": { "hint": "[model]" } },
                    { "name": "fast", "description": "Toggle fast service" }
                ]
            }
        })));
        assert_eq!(
            ev,
            Some(AcpEvent::AvailableCommands(vec![
                SlashCommand { name: "switch".into(), description: "Switch model".into(), hint: Some("[model]".into()) },
                SlashCommand { name: "fast".into(), description: "Toggle fast service".into(), hint: None },
            ]))
        );
    }

    #[test]
    fn extracts_modes_from_modes_or_config_options_and_updates() {
        let from_modes = extract_modes(&json!({
            "modes": {
                "currentModeId": "default",
                "availableModes": [
                    { "id": "default", "name": "Default", "description": "Ask first" },
                    { "id": "auto", "name": "Auto", "description": "Approve safe commands" }
                ]
            }
        }))
        .unwrap();
        assert_eq!(from_modes.current_id, "default");
        assert_eq!(from_modes.current_name(), "Default");
        assert_eq!(from_modes.available.len(), 2);
        assert_eq!(from_modes.available[1].description.as_deref(), Some("Approve safe commands"));

        let from_config = extract_modes(&json!({
            "configOptions": [
                {
                    "id": "mode",
                    "category": "mode",
                    "currentValue": "plan",
                    "options": [
                        { "value": "default", "name": "Default" },
                        { "value": "plan", "name": "Plan", "description": "Read-only" }
                    ]
                }
            ]
        }))
        .unwrap();
        assert_eq!(from_config.current_id, "plan");
        assert_eq!(from_config.current_name(), "Plan");

        let ev = parse_session_update(Some(&json!({
            "sessionId": "s1",
            "update": { "sessionUpdate": "current_mode_update", "currentModeId": "auto" }
        })));
        assert_eq!(ev, Some(AcpEvent::CurrentMode("auto".into())));

        let updates = parse_session_updates(Some(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "config_option_update",
                "configOptions": [
                    { "id": "model", "category": "model", "currentValue": "m1", "options": [{ "value": "m1", "name": "Model 1" }] },
                    { "id": "mode", "category": "mode", "currentValue": "auto", "options": [{ "value": "default", "name": "Default" }, { "value": "auto", "name": "Auto" }] }
                ]
            }
        })));
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[0], AcpEvent::Model("Model 1".into()));
        assert!(matches!(&updates[1], AcpEvent::Modes(m) if m.current_id == "auto" && m.available.len() == 2));
    }

    #[test]
    fn switches_mode_and_falls_back_to_set_config_option() {
        let next = |rx: &mut UnboundedReceiver<AcpEvent>| {
            for _ in 0..200 {
                if let Ok(ev) = rx.try_recv() {
                    return ev;
                }
                thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("timed out waiting for ACP event");
        };

        // Agent that rejects session/set_mode with -32601 and handles session/set_config_option.
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock"}}}'
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"},{"id":"auto","name":"Auto"}]}}}'
      ;;
    *'"method":"session/set_mode"'*'"modeId":"auto"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":3,"error":{"code":-32601,"message":"Method not found"}}'
      ;;
    *'"method":"session/set_config_option"'*'"configId":"mode"'*'"value":"auto"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{"configOptions":[{"id":"mode","category":"mode","currentValue":"auto","options":[{"value":"default","name":"Default"},{"value":"auto","name":"Auto"}]}]}}'
      ;;
  esac
done
"#;
        let (client, mut rx) = AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), script.into()], Vec::new(), None).unwrap();
        let AcpEvent::Ready { modes: Some(modes), .. } = next(&mut rx) else {
            panic!("expected Ready with modes");
        };
        assert_eq!(modes.current_id, "default");

        client.set_mode("auto").unwrap();
        let AcpEvent::Modes(updated) = next(&mut rx) else {
            panic!("expected Modes update from fallback");
        };
        assert_eq!(updated.current_id, "auto");
        client.close();
    }

    #[test]
    fn parses_default_acp_command_and_alias_expansions() {
        let single_def = parse_command_with_default(&[], Some("agy"));
        assert_eq!(single_def.program, "agy");
        assert_eq!(single_def.args, vec!["acp"]);
        assert_eq!(single_def.display, "agy acp");

        let multi_def = parse_command_with_default(&[], Some("agy acp --sandbox"));
        assert_eq!(multi_def.program, "agy");
        assert_eq!(multi_def.args, vec!["acp", "--sandbox"]);
        assert_eq!(multi_def.display, "agy acp --sandbox");

        let override_def = parse_command_with_default(&["goose".into()], Some("agy acp"));
        assert_eq!(override_def.program, "goose");
        assert_eq!(override_def.args, vec!["acp"]);

        assert_eq!(split_shell_words("FOO=1 'my bin' --flag \"hello world\""), vec!["FOO=1", "my bin", "--flag", "hello world"]);

        let (env, prog, args) = parse_alias_expansion("DEBUG=1 agy --sandbox").unwrap();
        assert_eq!(env, vec![("DEBUG".into(), "1".into())]);
        assert_eq!(prog, "agy");
        assert_eq!(args, vec!["--sandbox"]);
        assert_eq!(merge_alias_args(&args, &["acp".into()]), vec!["acp", "--sandbox"]);
        assert_eq!(merge_alias_args(&["acp".into(), "--sandbox".into()], &["acp".into()]), vec!["acp", "--sandbox"]);
        assert_eq!(merge_alias_args(&["@pkg/agent".into()], &["acp".into()]), vec!["@pkg/agent", "acp"]);

        let lookup = parse_shell_lookup("welcome banner\n__RIVET_ALIAS__omp --model foo\n__RIVET_ENV_PATH__/opt/bin:/usr/bin\n");
        assert_eq!(lookup.alias.as_deref(), Some("omp --model foo"));
        assert_eq!(lookup.env_path.as_deref(), Some("/opt/bin:/usr/bin"));
    }

    #[test]
    fn reads_per_harness_default_modes_from_settings() {
        let mut s: Settings = serde_json::from_value(json!({})).unwrap();
        s.extra.insert(
            ACP_MODES_KEY.into(),
            json!({
                "AGY": "auto",
                "/usr/local/bin/omp": "plan",
                "empty": "   "
            }),
        );
        let modes = default_modes_of(&s);
        assert_eq!(modes.get("agy").map(String::as_str), Some("auto"));
        assert_eq!(modes.get("omp").map(String::as_str), Some("plan"));
        assert!(!modes.contains_key("empty"));
        assert_eq!(default_mode_for(&s, "/opt/homebrew/bin/agy").as_deref(), Some("auto"));
        assert_eq!(default_mode_for(&s, "goose"), None);
    }

    #[test]
    fn parses_structured_permission_request_fields() {
        let params = json!({
            "toolCall": {
                "toolCallId": "tc_42",
                "title": "File src/agent_tab.rs",
                "name": "edit_file",
                "kind": "edit",
                "locations": [{"path": "/repo/src/agent_tab.rs", "line": 12}],
                "content": [
                    {"type": "diff", "path": "/repo/src/agent_tab.rs", "oldText": "let a = 1;", "newText": "let a = 2;"}
                ],
                "rawInput": {
                    "Path": "/repo/src/agent_tab.rs",
                    "Target": "let a = 1;",
                    "Replacement": "let a = 2;"
                }
            },
            "options": [
                {"optionId": "allow_once", "name": "Allow", "kind": "allow_once"},
                {"optionId": "reject_once", "name": "Deny", "kind": "reject_once"}
            ]
        });
        let req = parse_permission_request(json!(7), Some(&params)).expect("parsed");
        assert_eq!(req.tool_call_id.as_deref(), Some("tc_42"));
        assert_eq!(req.name.as_deref(), Some("edit_file"));
        assert_eq!(req.kind.as_deref(), Some("edit"));
        assert_eq!(req.locations, vec!["/repo/src/agent_tab.rs"]);
        assert_eq!(
            req.diffs,
            vec![PermissionDiff {
                path: Some("/repo/src/agent_tab.rs".into()),
                old_text: Some("let a = 1;".into()),
                new_text: "let a = 2;".into(),
            }]
        );
        assert!(req.raw_input.is_some());
        assert_eq!(req.options.len(), 2);
    }

    #[test]
    fn parses_usage_update_and_nested_usage_blocks() {
        let std_update = parse_session_update(Some(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "usage_update",
                "used": 53000,
                "size": 200000
            }
        })));
        assert_eq!(std_update, Some(AcpEvent::Usage(ContextUsage { used: 53_000, size: Some(200_000) })));

        let prompt_usage = extract_context_usage(&json!({
            "stopReason": "end_turn",
            "usage": {
                "inputTokens": 35000,
                "outputTokens": 12000,
                "totalTokens": 47000,
                "contextWindow": 1000000
            }
        }));
        assert_eq!(prompt_usage, Some(ContextUsage { used: 47_000, size: Some(1_000_000) }));

        let summed_usage = extract_context_usage(&json!({
            "_meta": {
                "usage": {
                    "inputTokens": 10000,
                    "cachedReadTokens": 5000,
                    "outputTokens": 2500
                }
            }
        }));
        assert_eq!(summed_usage, Some(ContextUsage { used: 17_500, size: None }));

        // Arbitrary non-usage updates with unrelated top-level `size` must not produce usage events.
        let unrelated = parse_session_updates(Some(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "session_info_update",
                "title": "Fix layout",
                "size": 999
            }
        })));
        assert_eq!(unrelated, vec![AcpEvent::Title("Fix layout".into())]);
    }

    #[test]
    fn parses_elicitation_form_request() {
        let params = json!({
            "sessionId": "s1",
            "mode": "form",
            "message": "A few quick design questions:",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "cards": {
                        "type": "string",
                        "title": "Which tool calls should use the full-width card?",
                        "oneOf": [
                            { "const": "exec", "title": "(Recommended) Execution & subagent jobs" },
                            { "const": "all", "title": "Any tool call" }
                        ]
                    },
                    "features": {
                        "type": "array",
                        "title": "Which loaders do you want?",
                        "items": {
                            "anyOf": [
                                { "const": "bar", "title": "Sweeping top bar" },
                                { "const": "ring", "title": "Inline spinning ring" }
                            ]
                        }
                    },
                    "collapse": {
                        "type": "boolean",
                        "title": "Collapse when done?"
                    }
                },
                "required": ["cards", "collapse"]
            }
        });
        let req = parse_elicitation_request(json!(12), Some(&params)).expect("parsed");
        assert_eq!(req.request_id, json!(12));
        assert_eq!(req.message, "A few quick design questions:");
        assert_eq!(req.fields.len(), 3);
        assert_eq!(req.fields[0].key, "cards");
        assert!(req.fields[0].required);
        assert_eq!(
            req.fields[0].kind,
            ElicitationFieldKind::SingleSelect(vec![
                ElicitationOption { value: "exec".into(), label: "(Recommended) Execution & subagent jobs".into(), description: None },
                ElicitationOption { value: "all".into(), label: "Any tool call".into(), description: None },
            ])
        );
        assert_eq!(req.fields[1].key, "features");
        assert!(!req.fields[1].required);
        assert!(matches!(req.fields[1].kind, ElicitationFieldKind::MultiSelect(ref v) if v.len() == 2));
        assert_eq!(req.fields[2].kind, ElicitationFieldKind::Boolean);

        // Untitled schema fields leave `label` empty so the UI can promote `message`/`description`.
        let untitled = json!({
            "sessionId": "s1",
            "mode": "form",
            "message": "Allow running the migration script?",
            "requestedSchema": {
                "type": "object",
                "properties": {
                    "value": { "type": "boolean" }
                },
                "required": ["value"]
            }
        });
        let untitled_req = parse_elicitation_request(json!(14), Some(&untitled)).expect("parsed");
        assert_eq!(untitled_req.message, "Allow running the migration script?");
        assert_eq!(untitled_req.fields.len(), 1);
        assert_eq!(untitled_req.fields[0].key, "value");
        assert_eq!(untitled_req.fields[0].label, "");
        assert_eq!(untitled_req.fields[0].kind, ElicitationFieldKind::Boolean);

        // URL mode is rejected cleanly.
        assert!(parse_elicitation_request(json!(13), Some(&json!({ "mode": "url", "url": "https://example.com" }))).is_err());
    }

    #[test]
    fn roundtrips_elicitation_form_over_stdio() {
        let dir = std::env::temp_dir().join(format!("rivet-acp-elicit-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let script = dir.join("mock-elicit-acp.sh");
        let body = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*'"elicitation"'*'"form"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-acp"}}}'
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_e1"}}'
      ;;
    *'"method":"session/prompt"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":55,"method":"elicitation/create","params":{"sessionId":"sess_e1","mode":"form","message":"Pick style","requestedSchema":{"type":"object","properties":{"style":{"type":"string","title":"Loader style?","oneOf":[{"const":"bar","title":"Top bar"},{"const":"ring","title":"Spinner"}]}},"required":["style"]}}}'
      ;;
    *'"id":55'*'"action":"accept"'*'"style":"bar"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_e1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Using top bar."}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
      exit 0
      ;;
  esac
done
"#;
        std::fs::write(&script, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }

        let (client, mut rx) = AcpClient::spawn(
            dir.to_str().unwrap(),
            script.to_str().unwrap(),
            &[],
            Vec::new(),
            None,
        )
        .expect("spawn mock elicitation ACP");

        let next = |rx: &mut UnboundedReceiver<AcpEvent>| {
            let start = std::time::Instant::now();
            loop {
                if let Ok(ev) = rx.try_recv() {
                    return ev;
                }
                assert!(start.elapsed() < std::time::Duration::from_secs(3), "timed out waiting for ACP event");
                thread::sleep(std::time::Duration::from_millis(10));
            }
        };

        assert!(matches!(next(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "sess_e1"));
        client.send_prompt_blocks(&[PromptBlock::Text("build card".into())]).unwrap();

        let AcpEvent::ElicitationRequest(req) = next(&mut rx) else {
            panic!("expected elicitation request");
        };
        assert_eq!(req.request_id, json!(55));
        assert_eq!(req.fields.len(), 1);
        client.respond_elicitation(req.request_id, "accept", Some(json!({ "style": "bar" })));

        assert_eq!(next(&mut rx), AcpEvent::TextChunk("Using top bar.".into()));
        assert!(matches!(next(&mut rx), AcpEvent::TurnDone { stop_reason: Some(r), error: None } if r == "end_turn"));

        client.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn merges_rpc_alias_args_with_detected_default() {
        let rpc_default = vec!["--mode".to_owned(), "rpc".to_owned()];
        assert_eq!(
            merge_alias_args_with_default(&rpc_default, &["--smol".into()], &["acp".into()]),
            vec!["--mode", "rpc", "--smol"]
        );
        assert_eq!(
            merge_alias_args_with_default(&rpc_default, &["--mode".into(), "rpc".into(), "--smol".into()], &["acp".into()]),
            vec!["--mode", "rpc", "--smol"]
        );
        assert_eq!(
            merge_alias_args_with_default(&rpc_default, &["acp".into(), "--sandbox".into()], &["acp".into()]),
            vec!["acp", "--sandbox"]
        );
    }

    #[test]
    fn roundtrips_rho_rpc_session_prompt_tools_permission_and_resume_over_stdio() {
        let dir = std::env::temp_dir().join(format!("rivet-rho-rpc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let script = dir.join("mock-rpc-agent");
        let body = r#"#!/bin/sh
# Must be invoked with --mode rpc
if [ "$1" != "--mode" ] || [ "$2" != "rpc" ]; then
  echo "expected --mode rpc, got: $*" >&2
  exit 2
fi
printf '%s\n' '{"type":"session_start","session_id":"rho_s1","model":"claude-sonnet-4","provider":"anthropic"}'
while IFS= read -r line; do
  case "$line" in
    *'"type":"resume_session"'*'"session_id":"rho_saved"'*)
      printf '%s\n' '{"id":"resume-1","type":"response","command":"resume_session","success":true,"data":{"session_id":"rho_saved","model":"claude-opus-4","context_percent":12.5,"context_window":200000,"messages":[{"role":"user","content":"old q"},{"role":"assistant","content":"old a"}]}}'
      ;;
    *'"type":"prompt"'*'"message":"list files"'*)
      printf '%s\n' '{"id":"1","type":"response","command":"prompt","success":true}'
      printf '%s\n' '{"type":"status_changed","status":"busy"}'
      printf '%s\n' '{"type":"reasoning_chunk","content":"checking files"}'
      printf '%s\n' '{"type":"tool_call_start","call_id":"uuid-123","tool":"bash","arguments":{"command":"ls"}}'
      printf '%s\n' '{"type":"tool_approval_request","approval_id":"appr-1","tool":"bash","arguments":{"body":"Tool: bash\n\n\u001b[2mls\u001b[0m"},"description":"Tool: bash\n\n\u001b[2mls\u001b[0m"}'
      ;;
    *'"type":"tool_response"'*'"approval_id":"appr-1"'*'"decision":"allow"'*)
      printf '%s\n' '{"type":"response","command":"tool_response","success":true}'
      printf '%s\n' '{"type":"tool_call_result","call_id":"bash","tool":"bash","output":"Cargo.toml","is_error":false,"duration_ms":12}'
      printf '%s\n' '{"type":"text_chunk","content":"Found Cargo.toml."}'
      printf '%s\n' '{"type":"status_changed","status":"idle"}'
      printf '%s\n' '{"type":"usage_update","context_percent":25.0,"context_window":200000}'
      ;;
    *'"type":"prompt"'*'"message":"slow task"'*)
      printf '%s\n' '{"id":"2","type":"response","command":"prompt","success":true}'
      printf '%s\n' '{"type":"status_changed","status":"busy"}'
      printf '%s\n' '{"type":"text_chunk","content":"working..."}'
      ;;
    *'"type":"abort"'*)
      printf '%s\n' '{"type":"status_changed","status":"idle"}'
      printf '%s\n' '{"type":"response","command":"abort","success":true}'
      exit 0
      ;;
  esac
done
"#;
        std::fs::write(&script, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut perms = std::fs::metadata(&script).unwrap().permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(&script, perms).unwrap();
        }

        let next = |rx: &mut UnboundedReceiver<AcpEvent>| {
            let start = std::time::Instant::now();
            loop {
                if let Ok(ev) = rx.try_recv() {
                    return ev;
                }
                assert!(start.elapsed() < std::time::Duration::from_secs(3), "timed out waiting for rho RPC event");
                thread::sleep(std::time::Duration::from_millis(10));
            }
        };

        // 1. Fresh session: Ready -> prompt -> thought -> tool start -> approval -> tool result (matched by tool name) -> text -> TurnDone -> Usage -> cancel.
        let (client, mut rx) = AcpClient::spawn(
            dir.to_str().unwrap(),
            script.to_str().unwrap(),
            &["--mode".into(), "rpc".into()],
            Vec::new(),
            None,
        )
        .expect("spawn mock rho RPC");

        assert_eq!(
            next(&mut rx),
            AcpEvent::Ready {
                session_id: "rho_s1".into(),
                agent_name: None,
                model: Some("claude-sonnet-4".into()),
                modes: None,
            }
        );

        client
            .send_prompt_blocks(&[PromptBlock::Text("list files".into())])
            .expect("send rho prompt");

        assert_eq!(next(&mut rx), AcpEvent::ThoughtChunk("checking files".into()));
        let AcpEvent::ToolCall(tc) = next(&mut rx) else {
            panic!("expected tool call start");
        };
        assert_eq!(tc.id, "uuid-123");
        assert_eq!(tc.name.as_deref(), Some("bash"));
        assert_eq!(tc.status, ToolStatus::InProgress);

        let AcpEvent::PermissionRequest(perm) = next(&mut rx) else {
            panic!("expected permission request");
        };
        assert_eq!(perm.request_id, json!("appr-1"));
        assert_eq!(perm.detail.as_deref(), Some("Tool: bash\n\nls"));
        client.respond_permission(perm.request_id, Some("allow"));

        let AcpEvent::ToolCallUpdate(patch) = next(&mut rx) else {
            panic!("expected tool call update matched to uuid-123");
        };
        assert_eq!(patch.id, "uuid-123");
        assert_eq!(patch.status, Some(ToolStatus::Completed));
        assert_eq!(patch.output.as_deref(), Some("Cargo.toml"));

        assert_eq!(next(&mut rx), AcpEvent::TextChunk("Found Cargo.toml.".into()));
        assert_eq!(
            next(&mut rx),
            AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None }
        );
        assert_eq!(
            next(&mut rx),
            AcpEvent::Usage(ContextUsage { used: 50_000, size: Some(200_000) })
        );

        // Cancel flow.
        client
            .send_prompt_blocks(&[PromptBlock::Text("slow task".into())])
            .expect("send second prompt");
        assert_eq!(next(&mut rx), AcpEvent::TextChunk("working...".into()));
        client.cancel();
        assert_eq!(
            next(&mut rx),
            AcpEvent::TurnDone { stop_reason: Some("cancelled".into()), error: None }
        );
        client.close();

        // 2. Resume session replays messages and usage before emitting Ready.
        let (client2, mut rx2) = AcpClient::spawn(
            dir.to_str().unwrap(),
            script.to_str().unwrap(),
            &["--mode".into(), "rpc".into()],
            Vec::new(),
            Some("rho_saved".into()),
        )
        .expect("spawn resumed mock rho RPC");

        assert_eq!(next(&mut rx2), AcpEvent::UserChunk("old q".into()));
        assert_eq!(next(&mut rx2), AcpEvent::TextChunk("old a".into()));
        assert_eq!(
            next(&mut rx2),
            AcpEvent::Usage(ContextUsage { used: 25_000, size: Some(200_000) })
        );
        assert_eq!(
            next(&mut rx2),
            AcpEvent::Ready {
                session_id: "rho_saved".into(),
                agent_name: None,
                model: Some("claude-opus-4".into()),
                modes: None,
            }
        );
        client2.close();

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn parses_cancelled_and_error_tool_statuses_and_marks_acp_cancel_stop_reason() {
        assert_eq!(ToolStatus::from_str("cancelled"), ToolStatus::Cancelled);
        assert_eq!(ToolStatus::from_str("canceled"), ToolStatus::Cancelled);
        assert_eq!(ToolStatus::from_str("aborted"), ToolStatus::Cancelled);
        assert_eq!(ToolStatus::from_str("stopped"), ToolStatus::Cancelled);
        assert_eq!(ToolStatus::from_str("error"), ToolStatus::Failed);
        assert_eq!(ToolStatus::Cancelled.label(), "cancelled");

        assert_eq!(
            parse_session_update(Some(&json!({
                "sessionId": "s1",
                "update": {
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": "tc_abort",
                    "status": "cancelled"
                }
            }))),
            Some(AcpEvent::ToolCallUpdate(ToolCallPatch {
                id: "tc_abort".into(),
                title: None,
                name: None,
                kind: None,
                status: Some(ToolStatus::Cancelled),
                output: None,
                raw_input: None,
            }))
        );

        let dir = std::env::temp_dir().join(format!("rivet-acp-cancel-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let script = dir.join("mock-acp-cancel.sh");
        let body = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-acp"}}}'
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_cancel"}}'
      ;;
    *'"method":"session/prompt"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_cancel","update":{"sessionUpdate":"tool_call","toolCallId":"tc_slow","title":"sleep 60","kind":"execute","status":"in_progress"}}}'
      ;;
    *'"method":"session/cancel"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
      exit 0
      ;;
  esac
done
"#;
        std::fs::write(&script, body).expect("write mock cancel script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        }

        let (client, mut rx) = AcpClient::spawn(dir.to_str().unwrap(), script.to_str().unwrap(), &[], Vec::new(), None)
            .expect("spawn mock acp cancel");

        let next = |rx: &mut UnboundedReceiver<AcpEvent>| {
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                if let Ok(ev) = rx.try_recv() {
                    return ev;
                }
                assert!(Instant::now() < deadline, "timed out waiting for AcpEvent");
                thread::sleep(Duration::from_millis(10));
            }
        };

        assert!(matches!(next(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "sess_cancel"));
        client
            .send_prompt_blocks(&[PromptBlock::Text("run slow".into())])
            .expect("send prompt");
        assert!(matches!(next(&mut rx), AcpEvent::ToolCall(tc) if tc.id == "tc_slow" && tc.status == ToolStatus::InProgress));
        client.cancel();
        assert_eq!(
            next(&mut rx),
            AcpEvent::TurnDone { stop_reason: Some("cancelled".into()), error: None }
        );
        client.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_github_pr_urls() {
        assert!(contains_github_pr_url("https://github.com/acme/rivet/pull/42"));
        assert!(contains_github_pr_url("Created PR: https://github.com/acme/rivet/pull/42\n"));
        assert!(contains_github_pr_url("[PR #42](https://github.com/acme/rivet/pull/42)"));
        assert!(contains_github_pr_url(r#"{"html_url":"https://github.com/acme/rivet/pull/99"}"#));
        assert!(contains_github_pr_url("https://github.enterprise.local/org-1/repo.rs/pull/7/files"));
        assert!(contains_github_pr_url("See https://github.com/a/b/pull/12."));

        assert!(!contains_github_pr_url("https://github.com/acme/rivet/pull/new/feat-branch"));
        assert!(!contains_github_pr_url("https://github.com/acme/rivet/pulls"));
        assert!(!contains_github_pr_url("https://github.com/acme/rivet/issues/42"));
        assert!(!contains_github_pr_url("https://github.com/pull/42"));
        assert!(!contains_github_pr_url("/pull/42"));
        assert!(!contains_github_pr_url("https://github.com/acme/rivet/pull/42-foo"));
    }

    #[test]
    fn detects_pr_mutating_shell_commands() {
        assert!(command_mutates_pr("gh pr create --fill"));
        assert!(command_mutates_pr("git push -u origin feat && gh pr create --title \"Fix; bug\" --body \"a && b\""));
        assert!(command_mutates_pr("/opt/homebrew/bin/gh -R acme/rivet pr create --draft"));
        assert!(command_mutates_pr("GH_TOKEN= gh --repo acme/rivet pr create"));
        assert!(command_mutates_pr("bash -c 'gh pr create --fill'"));
        assert!(command_mutates_pr("gh pr ready 42"));
        assert!(command_mutates_pr("gh pr merge 42 --squash"));
        assert!(command_mutates_pr("hub pull-request -m 'Hello'"));
        assert!(command_mutates_pr("gh api repos/acme/rivet/pulls -f title=hi -f head=feat -f base=main"));

        assert!(!command_mutates_pr("gh pr view --json url"));
        assert!(!command_mutates_pr("gh pr list"));
        assert!(!command_mutates_pr("gh pr checks"));
        assert!(!command_mutates_pr("gh api -X GET repos/acme/rivet/pulls"));
        assert!(!command_mutates_pr("gh api --method=GET repos/acme/rivet/pulls"));
        assert!(!command_mutates_pr("echo \"gh pr create\""));
        assert!(!command_mutates_pr("git commit -m \"support gh pr create\""));
        assert!(!command_mutates_pr("git push -u origin feat"));
    }

    #[test]
    fn detects_pr_tool_names_and_completed_tool_calls() {
        assert!(is_pr_tool_name("create_pull_request"));
        assert!(is_pr_tool_name("mcp__github__create_pull_request"));
        assert!(is_pr_tool_name("github:createPullRequest"));
        assert!(is_pr_tool_name("open_pr"));
        assert!(is_pr_tool_name("merge_pull_request"));

        assert!(!is_pr_tool_name("get_pull_request"));
        assert!(!is_pr_tool_name("mcp__github__list_pull_requests"));
        assert!(!is_pr_tool_name("create_project"));
        assert!(!is_pr_tool_name("create_prompt"));
        assert!(!is_pr_tool_name("git_pull"));

        // Bash running gh pr create with or without URL in stdout.
        assert!(tool_indicates_pr_change(
            Some("bash"),
            Some("execute"),
            "Run command",
            Some(&json!({"command": "gh pr create --fill"})),
            "",
        ));
        assert!(tool_indicates_pr_change(
            Some("bash"),
            Some("execute"),
            "bash: gh pr create --draft",
            None,
            "",
        ));
        // Custom script / curl whose stdout prints a GitHub PR URL.
        assert!(tool_indicates_pr_change(
            Some("bash"),
            Some("execute"),
            "Create PR via script",
            Some(&json!({"command": "./scripts/open-pr.sh"})),
            "Opened https://github.com/acme/rivet/pull/101\n",
        ));
        // Subagent returning a created PR URL.
        assert!(tool_indicates_pr_change(
            Some("invoke_subagent"),
            Some("task"),
            "Open PR",
            None,
            "Done! Created https://github.com/acme/rivet/pull/102",
        ));
        // Read-only file/grep tools and read-only gh/MCP PR queries should not trigger.
        assert!(!tool_indicates_pr_change(
            Some("read_file"),
            Some("read"),
            "Read src/web.rs",
            None,
            "assert_eq!(label(\"https://github.com/o/r/pull/42/files\"), \"PR #42\");",
        ));
        assert!(!tool_indicates_pr_change(
            Some("grep"),
            Some("search"),
            "grep /pull/",
            None,
            "src/web.rs:707: https://github.com/o/r/pull/42/files",
        ));
        assert!(!tool_indicates_pr_change(
            Some("bash"),
            Some("execute"),
            "Check PR",
            Some(&json!({"command": "gh pr view --json url"})),
            r#"{"url":"https://github.com/acme/rivet/pull/42"}"#,
        ));
        assert!(!tool_indicates_pr_change(
            Some("mcp__github__get_pull_request"),
            Some("other"),
            "Get PR",
            None,
            r#"{"html_url":"https://github.com/acme/rivet/pull/42"}"#,
        ));
        // `git push` printing GitHub's "Create a pull request" /pull/new/ banner must not trigger.
        assert!(!tool_indicates_pr_change(
            Some("bash"),
            Some("execute"),
            "git push",
            Some(&json!({"command": "git push -u origin feat"})),
            "remote: Create a pull request for 'feat' on GitHub by visiting:\nremote:   https://github.com/acme/rivet/pull/new/feat\n",
        ));
    }

    fn next_steer_event(rx: &mut UnboundedReceiver<AcpEvent>) -> AcpEvent {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            match rx.try_recv() {
                Ok(ev) => return ev,
                Err(_) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                Err(e) => panic!("timed out waiting for ACP event: {e}"),
            }
        }
    }

    #[test]
    fn acp_steering_detects_capability_and_handles_injected_and_prompt_required() {
        let script = r#"
            while IFS= read -r line; do
                case "$line" in
                    *'"method":"initialize"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"omp","version":"19.4.1"},"agentCapabilities":{"loadSession":true},"_meta":{"steering":{"supported":true}}}}'
                        ;;
                    *'"method":"session/new"'*)
                        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_steer"}}'
                        ;;
                    *'"method":"_session/steering"'*'"text":"steer now"'*)
                        req_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                        case "$line" in
                            *'"idleBehavior":"promptRequired"'*)
                                printf '{"jsonrpc":"2.0","id":%s,"result":{"outcome":"injected","queue":"steering"}}\n' "$req_id"
                                ;;
                            *)
                                printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"missing idleBehavior"}}\n' "$req_id"
                                ;;
                        esac
                        ;;
                    *'"method":"_session/steering"'*'"text":"late steer"'*)
                        req_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                        printf '{"jsonrpc":"2.0","id":%s,"result":{"outcome":"promptRequired","queue":"steering"}}\n' "$req_id"
                        ;;
                esac
            done
        "#;

        let (client, mut rx) = AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), script.into()], Vec::new(), None)
            .expect("spawn mock steering ACP");
        assert!(matches!(next_steer_event(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "sess_steer"));
        assert!(client.supports_steering());

        client
            .steer_prompt_blocks(&[PromptBlock::Text("steer now".into())])
            .expect("send steer");
        assert_eq!(next_steer_event(&mut rx), AcpEvent::SteerCompleted { prompt_required: false, error: None });

        client
            .steer_prompt_blocks(&[PromptBlock::Text("late steer".into())])
            .expect("send late steer");
        assert_eq!(next_steer_event(&mut rx), AcpEvent::SteerCompleted { prompt_required: true, error: None });

        client.close();
    }

    #[test]
    fn rho_rpc_supports_steering_and_signals_prompt_required_when_idle() {
        let dir = std::env::temp_dir().join(format!("rivet-rho-steer-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("rho");
        let body = r#"#!/bin/sh
printf '%s\n' '{"type":"session_start","session_id":"rho_steer_1","model":"m1"}'
while IFS= read -r line; do
  case "$line" in
    *'"type":"prompt"'*)
      printf '%s\n' '{"type":"turn_start"}'
      printf '%s\n' '{"type":"status_changed","status":"busy"}'
      ;;
    *'"type":"steer"'*'"message":"mid-turn"'*)
      printf '%s\n' '{"id":"2","type":"response","command":"steer","success":true}'
      printf '%s\n' '{"type":"turn_end","stop_reason":"end_turn"}'
      printf '%s\n' '{"type":"status_changed","status":"idle"}'
      ;;
    *'"type":"steer"'*'"message":"when-idle"'*)
      printf '%s\n' '{"id":"3","type":"response","command":"steer","success":true}'
      ;;
  esac
done
"#;
        std::fs::write(&script, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        let (client, mut rx) = AcpClient::spawn(
            dir.to_str().unwrap(),
            script.to_str().unwrap(),
            &["--mode".into(), "rpc".into()],
            Vec::new(),
            None,
        )
        .expect("spawn mock rho");
        assert!(matches!(next_steer_event(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "rho_steer_1"));
        assert!(client.supports_steering());

        client
            .send_prompt_blocks(&[PromptBlock::Text("start".into())])
            .expect("send prompt");
        client
            .steer_prompt_blocks(&[PromptBlock::Text("mid-turn".into())])
            .expect("send steer mid-turn");
        assert_eq!(next_steer_event(&mut rx), AcpEvent::SteerCompleted { prompt_required: false, error: None });
        assert_eq!(next_steer_event(&mut rx), AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None });

        client
            .steer_prompt_blocks(&[PromptBlock::Text("when-idle".into())])
            .expect("send steer when idle");
        assert_eq!(next_steer_event(&mut rx), AcpEvent::SteerCompleted { prompt_required: true, error: None });

        client.close();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn filters_mcp_servers_by_agent_capabilities_and_serializes_stdio_http_sse() {
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"mcpCapabilities":{"http":true,"sse":false}}}}'
      ;;
    *'"method":"session/new"'*)
      if printf '%s' "$line" | grep -q '"name":"context7"' \
        && printf '%s' "$line" | grep -q '"command":"npx"' \
        && printf '%s' "$line" | grep -q '"name":"API_KEY"' \
        && printf '%s' "$line" | grep -q '"name":"linear"' \
        && printf '%s' "$line" | grep -q '"type":"http"' \
        && ! printf '%s' "$line" | grep -q '"name":"legacy-sse"'; then
        printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_mcp_ok"}}'
      else
        printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"unexpected mcpServers payload"}}'
      fi
      ;;
  esac
done
"#;
        let servers = vec![
            McpServerConfig::Stdio {
                name: "context7".into(),
                command: "npx".into(),
                args: vec!["-y".into(), "@upstash/context7-mcp".into()],
                env: vec![("API_KEY".into(), "secret".into())],
            },
            McpServerConfig::Http {
                name: "linear".into(),
                url: "https://mcp.linear.app/mcp".into(),
                headers: vec![("Authorization".into(), "Bearer tok".into())],
            },
            McpServerConfig::Sse {
                name: "legacy-sse".into(),
                url: "https://example.com/sse".into(),
                headers: Vec::new(),
            },
        ];
        let (client, mut rx) =
            AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), script.into()], servers, None).unwrap();
        assert!(matches!(next_steer_event(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "sess_mcp_ok"));
        client.close();
    }
}
