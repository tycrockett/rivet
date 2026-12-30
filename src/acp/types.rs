use super::*;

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
    pub(super) fn from_str(s: &str) -> Self {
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

/// One file location associated with a tool call (`tool_call.locations`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolLocation {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<u32>,
}

/// Alias so tool-call diffs and permission diffs share one structured type.
pub type ToolDiff = PermissionDiff;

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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub diffs: Vec<ToolDiff>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub locations: Vec<ToolLocation>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diffs: Option<Vec<ToolDiff>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locations: Option<Vec<ToolLocation>>,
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

/// An inbound `elicitation/create` (`mode: "form"` or `mode: "url"`) waiting
/// for user input or browser authentication.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElicitationRequest {
    pub request_id: Value,
    pub message: String,
    pub fields: Vec<ElicitationField>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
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

/// One model advertised by the ACP agent (`configOptions[category="model"]` or `models.availableModels`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionModel {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
}

/// The session's active model option and the list of models it can switch between.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionModels {
    /// ACP `configOptions` id (e.g. `"model"`), or empty when advertised via `models.availableModels`.
    #[serde(default)]
    pub config_id: String,
    pub current_id: String,
    pub available: Vec<SessionModel>,
}

impl SessionModels {
    pub fn current_name(&self) -> Option<&str> {
        if self.current_id.is_empty() {
            return None;
        }
        Some(
            self.available
                .iter()
                .find(|m| m.id == self.current_id)
                .map(|m| m.name.as_str())
                .unwrap_or(&self.current_id),
        )
    }
}

/// One selectable choice inside a generic ACP `configOptions` entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionConfigChoice {
    pub value: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// One generic selectable session config option advertised by an ACP agent
/// (such as `thought_level` / reasoning effort, model, mode, or harness toggles).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionConfigOption {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    pub current_value: String,
    pub options: Vec<SessionConfigChoice>,
}

impl SessionConfigOption {
    pub fn current_name(&self) -> &str {
        self.options
            .iter()
            .find(|o| o.value == self.current_value)
            .map(|o| o.name.as_str())
            .unwrap_or(&self.current_value)
    }

    pub fn is_model_or_mode(&self) -> bool {
        let cat = self.category.as_deref().unwrap_or("");
        cat.eq_ignore_ascii_case("model")
            || cat.eq_ignore_ascii_case("mode")
            || self.id.eq_ignore_ascii_case("model")
            || self.id.eq_ignore_ascii_case("mode")
    }
}

/// One step in a native ACP `sessionUpdate: "plan"` checklist.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanEntry {
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
    pub status: String,
}

/// Per-turn token/cost/duration summary reported at turn completion when
/// exposed by the harness (e.g. Claude `result`, ACP `usage_update`).
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub struct TurnUsage {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost_usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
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

/// Lifecycle update for a background job (background shell command, subagent,
/// workflow, or scheduled task) reported by a harness.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackgroundJobUpdate {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    pub running: bool,
}

/// Events streamed from the ACP subprocess to the UI tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AcpEvent {
    Ready {
        session_id: String,
        agent_name: Option<String>,
        model: Option<String>,
        #[serde(default)]
        models: Option<SessionModels>,
        modes: Option<SessionModes>,
    },
    Title(String),
    Model(String),
    Models(SessionModels),
    CurrentModel(String),
    Modes(SessionModes),
    CurrentMode(String),
    /// Full set of generic ACP `configOptions` advertised by the agent
    /// (including `thought_level` / reasoning effort and harness-specific options).
    ConfigOptions(Vec<SessionConfigOption>),
    /// Native ACP `sessionUpdate: "plan"` task checklist.
    Plan(Vec<PlanEntry>),
    /// Transient live activity label reported by the harness (e.g. `"Compacting context…"`).
    ActivityStatus(Option<String>),
    /// Lifecycle update for an active background job (started, progressed, or completed).
    BackgroundJob(BackgroundJobUpdate),
    /// Per-turn token/cost/duration report emitted when a turn completes.
    TurnUsage(TurnUsage),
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
    /// Real-time outage, overload, rate-limit, or retry notice emitted while
    /// the agent is still running (from stderr, retry RPCs, or status updates).
    OutageNotice(crate::outage::SessionOutageSignal),
    Error(String),
    Exited {
        code: Option<i32>,
        stderr: String,
    },
    /// Emitted when an agent writes a file via the headless `fs/write_text_file`
    /// client capability so open file/changes tabs can refresh.
    FileModified {
        path: String,
    },
    /// Synthesized client-side when the Unix socket to `acpd` drops so open UI
    /// tabs can show a reconnecting indicator and auto-reattach instead of freezing.
    DaemonDisconnected,
}

/// Extracts structured [`ToolDiff`]s and [`ToolLocation`]s from common tool
/// input payloads (`Edit`, `MultiEdit`, `Write`, `Read`, `Patch`, Rho args).
pub(in crate::acp) fn extract_input_diffs_and_locations(
    tool_name: &str,
    input: Option<&Value>,
) -> (Vec<ToolDiff>, Vec<ToolLocation>) {
    let Some(obj) = input.and_then(Value::as_object) else {
        return (Vec::new(), Vec::new());
    };
    let path = obj
        .get("file_path")
        .or_else(|| obj.get("path"))
        .or_else(|| obj.get("notebook_path"))
        .or_else(|| obj.get("TargetFile"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let line = obj
        .get("line")
        .or_else(|| obj.get("offset"))
        .or_else(|| obj.get("StartLine"))
        .and_then(Value::as_u64)
        .and_then(|n| u32::try_from(n).ok());

    let mut locations = Vec::new();
    if let Some(ref p) = path {
        locations.push(ToolLocation { path: p.clone(), line });
    }

    let mut diffs = Vec::new();
    // Single edit: old_string/new_string or oldText/newText
    if let Some(new_s) = obj
        .get("new_string")
        .or_else(|| obj.get("newText"))
        .or_else(|| obj.get("ReplacementContent"))
        .and_then(Value::as_str)
    {
        let old_s = obj
            .get("old_string")
            .or_else(|| obj.get("oldText"))
            .or_else(|| obj.get("TargetContent"))
            .and_then(Value::as_str)
            .map(str::to_owned);
        diffs.push(ToolDiff { path: path.clone(), old_text: old_s, new_text: new_s.to_owned() });
    } else if let Some(edits) = obj
        .get("edits")
        .or_else(|| obj.get("ReplacementChunks"))
        .and_then(Value::as_array)
    {
        // MultiEdit / ReplacementChunks
        for edit in edits {
            let Some(eobj) = edit.as_object() else { continue };
            let Some(new_s) = eobj
                .get("new_string")
                .or_else(|| eobj.get("newText"))
                .or_else(|| eobj.get("ReplacementContent"))
                .and_then(Value::as_str)
            else {
                continue;
            };
            let old_s = eobj
                .get("old_string")
                .or_else(|| eobj.get("oldText"))
                .or_else(|| eobj.get("TargetContent"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let epath = eobj
                .get("file_path")
                .or_else(|| eobj.get("path"))
                .and_then(Value::as_str)
                .map(str::to_owned)
                .or_else(|| path.clone());
            diffs.push(ToolDiff { path: epath, old_text: old_s, new_text: new_s.to_owned() });
        }
    } else if matches!(
        tool_name.to_ascii_lowercase().as_str(),
        "write" | "write_file" | "write_to_file" | "create_file"
    ) {
        if let Some(content) = obj
            .get("content")
            .or_else(|| obj.get("CodeContent"))
            .and_then(Value::as_str)
        {
            diffs.push(ToolDiff { path: path.clone(), old_text: None, new_text: content.to_owned() });
        }
    }

    (diffs, locations)
}

/// Maximum byte size retained for any single tool call's output across all
/// protocols so one giant log dump cannot exceed `ptyd::FRAME_MAX` (64 MiB) or
/// evict the daemon's 16 MiB replay buffer.
pub(crate) const MAX_TOOL_OUTPUT_BYTES: usize = 256 * 1024;

/// Head+tail truncates an oversized tool output on UTF-8 char boundaries.
pub(crate) fn cap_tool_output(output: String, max_bytes: usize) -> String {
    if output.len() <= max_bytes {
        return output;
    }
    let marker_budget = 64usize;
    if max_bytes <= marker_budget {
        let mut end = max_bytes.min(output.len());
        while end > 0 && !output.is_char_boundary(end) {
            end -= 1;
        }
        return output[..end].to_owned();
    }
    let keep = max_bytes - marker_budget;
    let head_budget = keep * 2 / 3;
    let tail_budget = keep - head_budget;

    let mut head_end = head_budget.min(output.len());
    while head_end > 0 && !output.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = output.len().saturating_sub(tail_budget).max(head_end);
    while tail_start < output.len() && !output.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let omitted = tail_start.saturating_sub(head_end);
    let mut out = String::with_capacity(head_end + (output.len() - tail_start) + marker_budget);
    out.push_str(&output[..head_end]);
    out.push_str(&format!("\n… [truncated {omitted} bytes] …\n"));
    out.push_str(&output[tail_start..]);
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PendingMethod {
    Initialize,
    SessionNew,
    SessionLoad(String),
    SessionResume(String),
    SessionFork(String),
    SessionList,
    SessionPrompt,
    SessionSteering,
    SessionSetMode(String),
    SessionSetModel { model_id: String, allow_fallback: bool },
    SessionSetConfigOption { config_id: String, value: String, allow_fallback: bool },
}

/// Capabilities advertised by the connected harness during `initialize`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HarnessCapabilities {
    #[serde(default)]
    pub images: bool,
    #[serde(default)]
    pub embedded_context: bool,
    #[serde(default)]
    pub steering: bool,
    #[serde(default)]
    pub load_session: bool,
    #[serde(default)]
    pub list_sessions: bool,
    #[serde(default)]
    pub fork_session: bool,
    #[serde(default)]
    pub resume_session: bool,
    #[serde(default)]
    pub mcp_reconnect: bool,
}

/// How a spawned ACP/Claude/Rho session should initialize its history.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "mode", content = "session_id", rename_all = "snake_case")]
pub enum SessionStartMode {
    #[default]
    New,
    /// Load an existing session and replay history (`session/load` or `--resume`).
    Load(String),
    /// Resume an existing session without replaying history (`session/resume`, falling back to `session/load`).
    Resume(String),
    /// Branch an existing session into a new session id (`session/fork` or `--resume <sid> --fork-session`).
    Fork(String),
}

impl SessionStartMode {
    pub fn from_resume(resume_session: Option<String>) -> Self {
        match resume_session.filter(|s| !s.is_empty()) {
            Some(sid) => Self::Load(sid),
            None => Self::New,
        }
    }

    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::New => None,
            Self::Load(sid) | Self::Resume(sid) | Self::Fork(sid) => Some(sid.as_str()),
        }
    }
}

/// Parsed command for `/rivet` (or `/r`) `[agent [args...]]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSpec {
    pub program: String,
    pub args: Vec<String>,
    pub label: String,
    pub display: String,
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
    ResourceLink {
        uri: String,
        name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        description: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    Resource {
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        blob: Option<String>,
    },
}

impl PromptBlock {
    /// Renders a `Resource` or `ResourceLink` block as structured text for
    /// harnesses that do not advertise `promptCapabilities.embeddedContext`.
    pub fn to_fallback_text(&self) -> Option<String> {
        match self {
            Self::Text(t) => (!t.is_empty()).then(|| t.clone()),
            Self::Image { .. } => None,
            Self::ResourceLink { uri, name, title, .. } => {
                let label = title.as_deref().unwrap_or(name);
                Some(format!("<resource-link name=\"{label}\" uri=\"{uri}\" />"))
            }
            Self::Resource { uri, mime_type, text, .. } => {
                if let Some(body) = text.as_deref().filter(|s| !s.is_empty()) {
                    let mime_attr = mime_type
                        .as_deref()
                        .map(|m| format!(" mime=\"{m}\""))
                        .unwrap_or_default();
                    Some(format!("<resource uri=\"{uri}\"{mime_attr}>\n{body}\n</resource>"))
                } else {
                    Some(format!("<resource uri=\"{uri}\" />"))
                }
            }
        }
    }
}


