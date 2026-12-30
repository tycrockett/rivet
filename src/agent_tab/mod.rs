//! Native ACP agent tab (`TabItem::Agent`, opened by `/rivet`), styled to match
//! the Rivet command palette (`src/hub/palette/`).
//!
//! Keeps each open tab's live [`AcpClient`] and fine-grained reactive thread
//! state in a per-thread table keyed by tab id so switching tabs or moving
//! columns never resets the conversation or composer draft.
//!
//! Streaming performance:
//! - Each [`ThreadEntry`] holds its own leaf [`Signal`]s (`Copy`), so
//!   `live.entries` only mutates when a new block starts — never per token.
//! - Each row mounts once without a `dynamic` wrapper; `text(move || ...)`
//!   updates the native text node in-place instead of rebuilding views.
//! - Incoming text/thought chunks are drained in bursts and coalesced at a
//!   30 fps ceiling (with 0 ms latency on the first chunk of a burst).
//! - Auto-scroll runs strictly post-layout when content height grows.

use std::{
    cell::{Cell, RefCell},
    collections::{HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, LazyLock},
    time::Duration,
};

use nsh_base::{
    DiffLayout, DiffStats, DiffViewEvent, MarkdownOptions, TextViewCodeAction, TextViewLinkPressEvent, TextViewPart,
    TextViewParts, TextViewStyles, diff_view, input, text_view, theme as ui_theme,
};
use nsh_base::text_view::PartStyle;
use nsh_core::{
    FontFamily, PropertyValue, StyleKey, TextDecoration,
    element::{ImageSrc, Style as ElementStyle, create_root},
    keymap::When,
    platform::clipboard as nsh_clip,
    prelude::*,
    shader::Shader,
};

use crate::{
    acp::{
        AcpClient, AcpEvent, BackgroundJobUpdate, ContextUsage, ElicitationFieldKind, ElicitationRequest,
        PermissionDiff, PermissionOption, PermissionRequest, PlanEntry, PromptBlock, QueueForceMode,
        SessionConfigOption, SessionModels, SessionModes, SlashCommand, ToolCallData, ToolDiff, ToolLocation,
        ToolStatus, TurnUsage,
    },
    acp_sessions::SessionSummary,
    acpd::{AttachedSession, DaemonQueuedPrompt, DaemonStatus, ReplayItem},
    git,
    icons::{self, ToolIcon},
    outage::{self, OutageSeverity, Provider, ProviderCheckState, ProviderIncident, SessionOutageSignal},
    parked_queue::{self, ParkedItem, QCommand, WalkAnswer, WalkDraftAction, WalkSessionKey, WalkState},
    state::{AgentStatus, Select, Shell},
    terminals,
    theme,
};

mod attachments;
mod autocomplete;
mod composer;
mod events;
mod mcp_auth;
mod outage_ui;
mod permissions;
mod questions;
mod queue;
mod scroll;
mod search;
mod thread;
mod todo;
mod tools;
#[cfg(test)]
mod tests;

use self::attachments::*;
use self::autocomplete::*;
use self::composer::*;
use self::events::*;
use self::mcp_auth::*;
use self::outage_ui::*;
use self::permissions::*;
use self::questions::*;
use self::queue::*;
use self::scroll::*;
use self::search::*;
use self::thread::*;
use self::todo::*;
use self::tools::*;

pub use self::events::{
    attach, attach_note, close, send_prompt,
    start_remote_with_mode, start_with_mode,
};
pub use self::scroll::agent_view;
pub(crate) use self::autocomplete::RIVET_COMMAND_PREFIX;


/// Minimum interval between streaming text/thought signal flushes (~30 fps).
const STREAM_FLUSH_MS: f64 = 33.0;
/// Minimum characters revealed per tick while streaming a Thinking card (~300 chars/s).
const THOUGHT_MIN_CHARS_PER_TICK: usize = 10;
/// Adaptive backlog divisor for Thinking card streaming so large thought bursts
/// catch up smoothly within ~1–2 s without feeling abrupt or sluggish.
const THOUGHT_BACKLOG_DIVISOR: usize = 18;
/// Minimum interval between consecutive square tool tiles entering the thread (ms).
const TOOL_STAGGER_MS: f64 = 110.0;
/// Duration of each square tool tile's entrance animation (ms).
const TOOL_ENTER_MS: f32 = 220.0;
/// Starting scale of a square tool tile before easing up to 1.0.
const TOOL_ENTER_SCALE: f32 = 0.88;
/// Starting vertical offset (pt) of a square tool tile before settling to 0.0.
const TOOL_ENTER_OFFSET_Y: f32 = 5.0;
/// Maximum age (ms) after a tool tile is revealed during which mounting plays
/// its entrance animation (prevents stale tiles from re-animating on tab switch).
const TOOL_ENTER_FRESH_MS: f64 = 500.0;
/// Duration of a newly submitted user prompt bubble's entrance animation (ms).
const PROMPT_ENTER_MS: f32 = 260.0;
/// Starting scale of a newly submitted user prompt bubble before settling to 1.0.
const PROMPT_ENTER_SCALE: f32 = 0.94;
/// Starting vertical offset (pt) of a newly submitted user prompt bubble rising from the composer.
const PROMPT_ENTER_OFFSET_Y: f32 = 16.0;
/// Maximum age (ms) after a prompt is submitted during which mounting plays
/// its entrance animation (prevents replayed or tab-switched bubbles from re-animating).
const PROMPT_ENTER_FRESH_MS: f64 = 500.0;
/// Duration of the composer's subtle accent glow fade on prompt submission (ms).
const SUBMIT_GLOW_MS: f32 = 360.0;
/// Duration of the 1-line queued prompt card's entrance animation (ms).
const QUEUE_ENTER_MS: f32 = 220.0;
/// Starting vertical offset (pt) of the 1-line queued prompt card rising from the composer.
const QUEUE_ENTER_OFFSET_Y: f32 = 10.0;
/// Silence duration (ms) during an active turn with no running tools before
/// surfacing an unresponsive-model warning.
const MODEL_STALL_THRESHOLD_MS: f64 = 25_000.0;
/// Short quiet window (ms) after an inferred background job is launched before
/// showing the "Background job running" banner-loader so rapid parallel tool
/// calls or immediate status text don't flicker the banner.
const BACKGROUND_WAIT_DELAY_MS: f64 = 1_500.0;
/// Silence duration (ms) during `AgentStatus::Starting` before surfacing a
/// slow/unresponsive session startup warning.
const STARTUP_STALL_THRESHOLD_MS: f64 = 20_000.0;
/// Unresponsive duration (seconds) after which a stall escalates to `Major` severity.
const STALL_MAJOR_SECS: u64 = 60;
/// Same corner radius as the palette frame, cards, and terminal boxes.
const RADIUS: f32 = 12.0;
const FG: u32 = 0xffffff;
/// Single flat dark-gray fill for semantic block cards across composer, user prompts, and assistant output.
const SEMANTIC_CARD_BG: u32 = 0x27272a;

fn muted() -> Rgba {
    rgba(0xffffffb8)
}
fn faint() -> Rgba {
    rgba(0xffffff80)
}
fn line() -> Rgba {
    rgba(0xffffff1a)
}
fn warning() -> Rgba {
    rgb(0xe5c07b)
}
fn success() -> Rgba {
    rgb(0x98c379)
}
fn error_tone() -> Rgba {
    rgb(0xf87171)
}
fn panel() -> AdaptiveColor {
    ui_theme().card
}

fn mix(hex: u32, other: u32, pct: f32) -> Rgba {
    let ch = |shift: u32| {
        let a = ((hex >> shift) & 0xff) as f32;
        let b = ((other >> shift) & 0xff) as f32;
        ((a * pct + b * (1.0 - pct)).round() as u32) << shift
    };
    rgb(ch(16) | ch(8) | ch(0))
}

#[derive(Clone, Copy, PartialEq)]
struct ThreadEntry {
    key: u64,
    kind: EntryKind,
}

#[derive(Clone, Copy, PartialEq)]
struct ToolSignals {
    key: u64,
    title: Signal<String>,
    name: Signal<Option<String>>,
    kind: Signal<Option<String>>,
    status: Signal<ToolStatus>,
    output: Signal<String>,
    raw_input: Signal<Option<serde_json::Value>>,
    diffs: Signal<Vec<ToolDiff>>,
    locations: Signal<Vec<ToolLocation>>,
    /// Independent open/closed state for subagent cards so parallel delegated
    /// workers can be inspected side-by-side without collapsing each other.
    expanded: Signal<bool>,
    /// Timestamp (`unix_ms`) when this tile entered the thread live, consumed
    /// once on mount to play its entrance animation. `None` for replayed or
    /// already-animated tiles.
    animate_in: Signal<Option<f64>>,
}

#[derive(Clone, Copy, PartialEq)]
struct ToolGroupSignals {
    tools: Signal<Vec<ToolSignals>>,
    selected: Signal<Option<u64>>,
}


/// Compact per-turn metadata attached to the last assistant response of a settled turn.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct TurnMeta {
    pub(super) duration_ms: Option<u64>,
    pub(super) input_tokens: Option<u64>,
    pub(super) output_tokens: Option<u64>,
    pub(super) cost_usd: Option<f64>,
    pub(super) edited_files: Vec<String>,
}

#[derive(Clone, Copy, PartialEq)]
enum EntryKind {
    User {
        text: Signal<String>,
        attachments: Signal<Vec<Attachment>>,
        /// Timestamp (`unix_ms`) when this prompt was submitted live, consumed
        /// once on mount to play its entrance animation. `None` for replayed or
        /// already-animated messages.
        animate_in: Signal<Option<f64>>,
    },
    Assistant {
        text: Signal<String>,
        streaming: Signal<bool>,
        turn_meta: Signal<Option<TurnMeta>>,
    },
    Thought {
        text: Signal<String>,
        streaming: Signal<bool>,
        expanded: Signal<bool>,
        started_at_ms: f64,
        duration_ms: Signal<Option<u64>>,
    },
    ToolGroup(ToolGroupSignals),
}


#[derive(Debug, Clone, PartialEq, Eq)]
enum ParkedOverlay {
    List { items: Vec<ParkedItem> },
    ConfirmClear { count: usize },
    Notice(String),
    /// `@rivet/resume` / History picker: the harness's other saved sessions in this directory.
    Sessions {
        items: Vec<SessionSummary>,
        next_cursor: Option<String>,
        loading_more: bool,
    },
    /// `@rivet/mcp` / MCP chip overlay: manage, authenticate, and reconnect MCP servers.
    Mcp,
}

#[derive(Debug, Clone)]
struct PendingReload {
    previous_session_id: Option<String>,
    cleared_entries: bool,
    received_usage: bool,
    mcp_count: usize,
    previous_mode: Option<String>,
    /// Loading a different saved session (`@rivet/resume` / `@rivet/continue`) rather than reloading this one.
    resumed: bool,
}

#[derive(Clone)]
struct LiveAgent {
    /// Dedicated reactive root for this session's lifetime so signals and
    /// background tasks survive view unmounts (workspace/tab switches, column
    /// moves) and dispose cleanly when the tab is closed.
    owner: Owner,
    agent_name: Signal<String>,
    harness: String,
    cwd: String,
    client: Rc<RefCell<Option<Arc<AcpClient>>>>,
    /// Monotonic client generation bumped on `@rivet/reload` so stale event loops
    /// and batcher ticks from a replaced subprocess exit immediately.
    generation: Rc<Cell<u64>>,
    entries: Signal<Vec<ThreadEntry>>,
    tool_calls: Rc<RefCell<HashMap<String, ToolSignals>>>,
    permission: Signal<Option<PermissionRequest>>,
    permission_queue_len: Signal<usize>,
    permission_queue: Signal<Vec<PermissionRequest>>,
    permission_cursor: Signal<usize>,
    pending_permissions: Rc<RefCell<VecDeque<PermissionRequest>>>,
    question: Signal<Option<QuestionPrompt>>,
    pending_elicitations: Rc<RefCell<VecDeque<QuestionPrompt>>>,
    pending_ask_input: Rc<RefCell<Option<serde_json::Value>>>,
    turn_had_ask_tool: Rc<Cell<bool>>,
    /// True once an interactive ACP `elicitation/create` prompt was shown or answered
    /// during the current turn, preventing completed `ask` tool updates from re-opening
    /// the same question card as a `ReplyPrompt` at `TurnDone`.
    turn_had_elicitation: Rc<Cell<bool>>,
    /// Tool call IDs of `ask` tools already answered or dismissed via elicitation so
    /// subsequent completion `ToolCallUpdate` patches never re-record them.
    answered_ask_tools: Rc<RefCell<HashSet<String>>>,
    /// Tool call IDs that already triggered a Rivet PR refresh, avoiding duplicate fetches.
    pr_refreshed_tools: Rc<RefCell<HashSet<String>>>,
    /// True once a tool call in the current turn triggered a PR refresh.
    turn_pr_refreshed: Rc<Cell<bool>>,
    last_question_dismiss_ms: Rc<Cell<f64>>,
    error: Signal<Option<String>>,
    composer_segments: Signal<Vec<ComposerSegment>>,
    attachments: Signal<Vec<Attachment>>,
    /// Prompts queued while a turn (or startup) is in progress; dispatched FIFO
    /// when the session returns to `AgentStatus::Idle`.
    queued_prompts: Signal<Vec<QueuedPrompt>>,
    /// Keyboard prompt-selection state entered by pressing Up from the top of the
    /// composer: walks upward through queued prompts (bottom-to-top) and then sent
    /// user prompts in the transcript (newest-to-oldest). Hitting Enter edits the
    /// highlighted prompt in the composer; Left/Right cycles queue actions on a
    /// queued prompt; Down/Esc returns to the composer.
    prompt_nav: Signal<Option<PromptNav>>,
    /// Whether the underlying harness advertises non-destructive mid-turn steering
    /// (`_session/steering` in ACP or `steer` in `rho --mode rpc`).
    supports_steering: Signal<bool>,
    /// Local-client fallback flag: when true, the next `TurnDone` (even if cancelled)
    /// dispatches the front queued prompt instead of pausing the queue.
    force_dispatch_on_cancel: Rc<Cell<bool>>,
    /// Local-client in-flight steered prompts awaiting `SteerCompleted` (used if a
    /// turn settles right before a steer arrives and returns `prompt_required`).
    local_steering_in_flight: Rc<RefCell<VecDeque<QueuedPrompt>>>,
    /// Monotonic counter incremented whenever the user submits a prompt (sent
    /// immediately or added to the queue) to drive composer submit animations.
    /// The boolean marks whether it was sent directly (`true`) vs queued (`false`).
    submit_pulse: Signal<(u64, bool)>,
    /// Target `(seq, focus_target, utf16_offset)` for programmatic focus moves
    /// inside the composer (`None` offset places the caret at the end).
    pending_focus: Signal<Option<(u64, FocusTarget, Option<u32>)>>,
    /// Most recently focused (or focus-requested) composer slot, shared with
    /// `ComposerFocus` so out-of-composer actions like note injection insert
    /// into the active semantic block body rather than always trailing text.
    last_focused_target: Rc<Cell<Option<FocusTarget>>>,
    next_image_num: Rc<Cell<u32>>,
    status: Signal<AgentStatus>,
    model: Signal<Option<String>>,
    models: Signal<Option<SessionModels>>,
    modes: Signal<Option<SessionModes>>,
    config_options: Signal<Vec<SessionConfigOption>>,
    plan: Signal<Vec<PlanEntry>>,
    activity_status: Signal<Option<String>>,
    last_turn_usage: Rc<RefCell<Option<TurnUsage>>>,
    turn_started_at_ms: Rc<Cell<Option<f64>>>,
    turn_edited_files: Rc<RefCell<Vec<String>>>,
    path_cache_rev: Signal<u64>,
    usage: Signal<Option<ContextUsage>>,
    applied_default_mode: Rc<Cell<bool>>,
    commands: Signal<Vec<SlashCommand>>,
    /// True while auto-scroll should track content growth: set when a turn
    /// starts or the user scrolls back to the bottom, cleared on scrolling up.
    follow_tail: Rc<Cell<bool>>,
    /// Persisted scroll offset, viewport anchor, and measured entry heights
    /// across tab/worktree switches and column moves.
    scroll_memory: Rc<RefCell<ScrollMemory>>,
    /// Wall-clock timestamp (`unix_ms`) when this session started loading.
    started_at_ms: f64,
    /// True once the one-shot `/r` load dot-wave animation has been triggered.
    wave_played: Rc<Cell<bool>>,
    /// Latest TODO tool card, anchored at the top of the composer until all items complete.
    active_todo: Signal<Option<ToolSignals>>,
    /// Whether the anchored TODO header at the top of the composer is expanded.
    active_todo_expanded: Signal<bool>,
    /// Keys of older incomplete TODO tool cards superseded by a newer update (kept hidden inline).
    superseded_todos: Signal<HashSet<u64>>,
    /// Active sticky `@rivet/q` walk rendered as a borderless top extension of the composer.
    parked_walk: Signal<Option<WalkState>>,
    /// Compact `(current_1based, total)` summary for a paused mid-walk saved for this session.
    paused_walk_badge: Signal<Option<(usize, usize)>>,
    /// Transient `@rivet/q` composer header (`list`, `clear` confirmation, session picker, or one-line notice).
    parked_overlay: Signal<Option<ParkedOverlay>>,
    /// Open item count in this branch's `~/.claude/queue` file.
    parked_count: Signal<usize>,
    /// Queue file path to delete once a `@rivet/q plan` turn finishes without error or cancel.
    pending_queue_clear: Rc<RefCell<Option<PathBuf>>>,
    /// Active `@rivet/reload` (or resume) transition waiting for the replacement subprocess to replay or reach `Ready`.
    pending_reload: Rc<RefCell<Option<PendingReload>>>,
    /// Snapshot of MCP servers passed when this session was spawned/reloaded (#13).
    spawned_mcp_servers: Signal<Vec<crate::acp::McpServerConfig>>,
    /// `mcp::config::tracked_rev()` value at which the drift banner was dismissed.
    mcp_drift_dismissed_rev: Signal<u64>,
    /// Outage, retry, and unresponsive-model tracking signals for this ACP session.
    outage: OutageSignals,
    /// Dynamically detected MCP authentication notices for this ACP session.
    mcp_auth: McpAuthSignals,
}

impl LiveAgent {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        cwd: String,
        harness: String,
        agent_name: String,
        client: Option<Arc<AcpClient>>,
        supports_steering: bool,
        spawned_mcp_servers: Vec<crate::acp::McpServerConfig>,
        status: AgentStatus,
        started_at_ms: f64,
        wave_played: bool,
        applied_default_mode: bool,
    ) -> Self {
        let (owner, ()) = Owner::detached().run(|| create_root(|| ()));
        owner.run(|| Self {
            owner,
            agent_name: signal(agent_name),
            harness,
            cwd,
            client: Rc::new(RefCell::new(client)),
            generation: Rc::new(Cell::new(1)),
            entries: signal(Vec::new()),
            tool_calls: Rc::new(RefCell::new(HashMap::new())),
            permission: signal(None),
            permission_queue_len: signal(0),
            permission_queue: signal(Vec::new()),
            permission_cursor: signal(0),
            pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
            question: signal(None),
            pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
            pending_ask_input: Rc::new(RefCell::new(None)),
            turn_had_ask_tool: Rc::new(Cell::new(false)),
            turn_had_elicitation: Rc::new(Cell::new(false)),
            answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
            pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
            turn_pr_refreshed: Rc::new(Cell::new(false)),
            last_question_dismiss_ms: Rc::new(Cell::new(0.0_f64)),
            error: signal(None),
            composer_segments: signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
            attachments: signal(Vec::new()),
            queued_prompts: signal(Vec::new()),
            prompt_nav: signal(None),
            supports_steering: signal(supports_steering),
            force_dispatch_on_cancel: Rc::new(Cell::new(false)),
            local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
            submit_pulse: signal((0_u64, false)),
            pending_focus: signal(None),
            last_focused_target: Rc::new(Cell::new(None)),
            next_image_num: Rc::new(Cell::new(1_u32)),
            status: signal(status),
            model: signal(None),
            models: signal(None),
            modes: signal(None),
            config_options: signal(Vec::new()),
            plan: signal(Vec::new()),
            activity_status: signal(None),
            last_turn_usage: Rc::new(RefCell::new(None)),
            turn_started_at_ms: Rc::new(Cell::new(None)),
            turn_edited_files: Rc::new(RefCell::new(Vec::new())),
            path_cache_rev: signal(0),
            usage: signal(None),
            applied_default_mode: Rc::new(Cell::new(applied_default_mode)),
            commands: signal(Vec::new()),
            follow_tail: Rc::new(Cell::new(true)),
            scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
            started_at_ms,
            wave_played: Rc::new(Cell::new(wave_played)),
            active_todo: signal(None),
            active_todo_expanded: signal(true),
            superseded_todos: signal(HashSet::new()),
            parked_walk: signal(None),
            paused_walk_badge: signal(None),
            parked_overlay: signal(None),
            parked_count: signal(0),
            pending_queue_clear: Rc::new(RefCell::new(None)),
            pending_reload: Rc::new(RefCell::new(None)),
            spawned_mcp_servers: signal(spawned_mcp_servers),
            mcp_drift_dismissed_rev: signal(0),
            outage: OutageSignals::new(owner),
            mcp_auth: McpAuthSignals::new(owner),
        })
    }

    fn client(&self) -> Option<Arc<AcpClient>> {
        self.client.borrow().clone()
    }
}


thread_local! {
    static SESSIONS: RefCell<HashMap<u64, LiveAgent>> = RefCell::new(HashMap::new());
    static NEXT_KEY: Cell<u64> = const { Cell::new(1) };
    #[cfg(test)]
    static TEST_MCP_CONFIG_PATH: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}


