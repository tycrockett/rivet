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
    /// Synthesized client-side when the Unix socket to `acpd` drops so open UI
    /// tabs can show a reconnecting indicator and auto-reattach instead of freezing.
    DaemonDisconnected,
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
    SessionPrompt,
    SessionSteering,
    SessionSetMode(String),
    SessionSetModel { model_id: String, allow_fallback: bool },
    SessionSetConfigOption { config_id: String, value: String, allow_fallback: bool },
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
}


