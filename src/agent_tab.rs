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
    collections::{HashMap, VecDeque},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, LazyLock},
    time::Duration,
};

use nsh_base::{
    MarkdownOptions, TextViewCodeAction, TextViewLinkPressEvent, TextViewPart, TextViewParts, TextViewStyles, input,
    text_view, theme as ui_theme,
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
        AcpClient, AcpEvent, ContextUsage, ElicitationFieldKind, ElicitationRequest, PermissionDiff,
        PermissionOption, PermissionRequest, PromptBlock, SessionModes, SlashCommand, ToolCallData, ToolStatus,
    },
    acpd::{AttachedSession, DaemonQueuedPrompt, DaemonStatus, ReplayItem},
    icons::{self, ToolIcon},
    state::{AgentStatus, Select, Shell},
    terminals,
    theme,
};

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
/// Running job card's sweeping top loader bar share of the card's width (matches palette `cards::LOADER`).
const JOB_LOADER_WIDTH: f32 = 0.33;
/// Sweep period (ms) for a running job card's top loader bar.
const JOB_LOADER_MS: f32 = 1200.0;
/// Same corner radius as the palette frame, cards, and terminal boxes.
const RADIUS: f32 = 12.0;
const FG: u32 = 0xffffff;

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

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
struct Attachment {
    id: u64,
    tag: String,
    kind: AttachmentKind,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
enum AttachmentKind {
    Image {
        preview_url: String,
        mime_type: String,
        data: String,
    },
    Note {
        name: String,
        content: String,
    },
}

fn serialize_attachments(attachments: &[Attachment]) -> Option<serde_json::Value> {
    if attachments.is_empty() {
        return None;
    }
    serde_json::to_value(attachments).ok()
}

fn deserialize_attachments(value: Option<serde_json::Value>) -> Vec<Attachment> {
    value
        .and_then(|v| serde_json::from_value::<Vec<Attachment>>(v).ok())
        .unwrap_or_default()
}

#[derive(Debug, Clone, PartialEq)]
struct QueuedPrompt {
    id: u64,
    text: String,
    attachments: Vec<Attachment>,
    queued_at_ms: f64,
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
    },
    Thought {
        text: Signal<String>,
        streaming: Signal<bool>,
    },
    ToolGroup(ToolGroupSignals),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QuestionChoice {
    value: String,
    label: String,
    description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QuestionItem {
    key: String,
    prompt: String,
    multi_select: bool,
    is_boolean: bool,
    required: bool,
    options: Vec<QuestionChoice>,
}

#[derive(Debug, Clone, PartialEq)]
enum QuestionSource {
    Elicitation { request_id: serde_json::Value },
    ReplyPrompt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QuestionRow {
    Option { q_idx: usize, opt_idx: usize },
    Submit,
}

#[derive(Debug, Clone, PartialEq)]
struct QuestionPrompt {
    key: u64,
    source: QuestionSource,
    questions: Vec<QuestionItem>,
    selected: Vec<Vec<usize>>,
    cursor: usize,
}

impl QuestionPrompt {
    fn new(source: QuestionSource, questions: Vec<QuestionItem>) -> Self {
        let len = questions.len();
        Self { key: next_key(), source, questions, selected: vec![Vec::new(); len], cursor: 0 }
    }

    fn from_elicitation(req: ElicitationRequest) -> Option<Self> {
        let questions: Vec<QuestionItem> = req
            .fields
            .into_iter()
            .filter_map(|f| {
                let prompt = if f.label.is_empty() { f.key.clone() } else { f.label };
                match f.kind {
                    ElicitationFieldKind::SingleSelect(opts) if !opts.is_empty() => Some(QuestionItem {
                        key: f.key,
                        prompt,
                        multi_select: false,
                        is_boolean: false,
                        required: f.required,
                        options: opts
                            .into_iter()
                            .map(|o| QuestionChoice { value: o.value, label: o.label, description: o.description })
                            .collect(),
                    }),
                    ElicitationFieldKind::MultiSelect(opts) if !opts.is_empty() => Some(QuestionItem {
                        key: f.key,
                        prompt,
                        multi_select: true,
                        is_boolean: false,
                        required: f.required,
                        options: opts
                            .into_iter()
                            .map(|o| QuestionChoice { value: o.value, label: o.label, description: o.description })
                            .collect(),
                    }),
                    ElicitationFieldKind::Boolean => Some(QuestionItem {
                        key: f.key,
                        prompt,
                        multi_select: false,
                        is_boolean: true,
                        required: f.required,
                        options: vec![
                            QuestionChoice { value: "true".into(), label: "Yes".into(), description: None },
                            QuestionChoice { value: "false".into(), label: "No".into(), description: None },
                        ],
                    }),
                    _ => None,
                }
            })
            .collect();
        if questions.is_empty() {
            return None;
        }
        Some(Self::new(QuestionSource::Elicitation { request_id: req.request_id }, questions))
    }

    fn is_elicitation(&self) -> bool {
        matches!(self.source, QuestionSource::Elicitation { .. })
    }

    fn has_multi_select(&self) -> bool {
        self.questions.iter().any(|q| q.multi_select)
    }

    fn option_row_count(&self) -> usize {
        self.questions.iter().map(|q| q.options.len()).sum()
    }

    fn row_count(&self) -> usize {
        let opts = self.option_row_count();
        if self.has_multi_select() { opts + 1 } else { opts }
    }

    fn row_at(&self, flat: usize) -> Option<QuestionRow> {
        let mut offset = 0;
        for (q_idx, q) in self.questions.iter().enumerate() {
            if flat < offset + q.options.len() {
                return Some(QuestionRow::Option { q_idx, opt_idx: flat - offset });
            }
            offset += q.options.len();
        }
        if self.has_multi_select() && flat == offset {
            Some(QuestionRow::Submit)
        } else {
            None
        }
    }

    fn first_row_of(&self, q_idx: usize) -> usize {
        self.questions.iter().take(q_idx).map(|q| q.options.len()).sum()
    }

    fn is_selected(&self, q_idx: usize, opt_idx: usize) -> bool {
        self.selected.get(q_idx).is_some_and(|picks| picks.contains(&opt_idx))
    }

    fn all_required_answered(&self) -> bool {
        self.questions
            .iter()
            .enumerate()
            .all(|(i, q)| !q.required || !self.selected[i].is_empty())
    }

    fn all_answered(&self) -> bool {
        self.questions.iter().enumerate().all(|(i, _)| !self.selected[i].is_empty())
    }

    fn next_unanswered_question(&self, after_q: usize) -> Option<usize> {
        let n = self.questions.len();
        if n == 0 {
            return None;
        }
        ((after_q + 1)..n)
            .chain(0..=after_q)
            .find(|&i| self.selected[i].is_empty())
    }

    fn move_cursor(&mut self, delta: isize) {
        let total = self.row_count();
        if total == 0 {
            return;
        }
        let next = (self.cursor as isize + delta).rem_euclid(total as isize) as usize;
        self.cursor = next;
    }

    fn toggle_cursor(&mut self) {
        let Some(QuestionRow::Option { q_idx, opt_idx }) = self.row_at(self.cursor) else {
            return;
        };
        if self.questions[q_idx].multi_select {
            let picks = &mut self.selected[q_idx];
            if let Some(pos) = picks.iter().position(|&x| x == opt_idx) {
                picks.remove(pos);
            } else {
                picks.push(opt_idx);
                picks.sort_unstable();
            }
        }
    }

    /// Activates the currently highlighted row (Enter). Returns `true` when ready to submit.
    fn activate_cursor(&mut self) -> bool {
        let Some(row) = self.row_at(self.cursor) else {
            return false;
        };
        match row {
            QuestionRow::Submit => {
                if self.all_required_answered() {
                    true
                } else {
                    if let Some(first_req) = self
                        .questions
                        .iter()
                        .enumerate()
                        .find_map(|(i, q)| (q.required && self.selected[i].is_empty()).then_some(i))
                    {
                        self.cursor = self.first_row_of(first_req);
                    }
                    false
                }
            }
            QuestionRow::Option { q_idx, opt_idx } => {
                if self.questions[q_idx].multi_select {
                    self.toggle_cursor();
                    false
                } else {
                    self.selected[q_idx] = vec![opt_idx];
                    if !self.has_multi_select() {
                        if self.all_answered() {
                            return true;
                        }
                        if let Some(next_q) = self.next_unanswered_question(q_idx) {
                            self.cursor = self.first_row_of(next_q);
                        }
                        false
                    } else {
                        if let Some(next_q) = self.next_unanswered_question(q_idx) {
                            self.cursor = self.first_row_of(next_q);
                        } else {
                            self.cursor = self.option_row_count();
                        }
                        false
                    }
                }
            }
        }
    }

    fn activate_option(&mut self, q_idx: usize, opt_idx: usize) -> bool {
        self.cursor = self.first_row_of(q_idx) + opt_idx;
        self.activate_cursor()
    }

    fn format_reply_text(&self) -> String {
        if self.questions.len() == 1 {
            let q = &self.questions[0];
            let labels: Vec<&str> = self.selected[0]
                .iter()
                .filter_map(|&idx| q.options.get(idx).map(|o| o.label.as_str()))
                .collect();
            return labels.join(", ");
        }
        let mut lines = Vec::new();
        for (i, q) in self.questions.iter().enumerate() {
            let labels: Vec<&str> = self.selected[i]
                .iter()
                .filter_map(|&idx| q.options.get(idx).map(|o| o.label.as_str()))
                .collect();
            if labels.is_empty() {
                continue;
            }
            let answer = labels.join(", ");
            if q.prompt.is_empty() {
                lines.push(format!("{}. {answer}", i + 1));
            } else {
                lines.push(format!("{}. {} — {answer}", i + 1, q.prompt));
            }
        }
        lines.join("\n")
    }

    fn build_elicitation_content(&self) -> serde_json::Value {
        let mut map = serde_json::Map::new();
        for (i, q) in self.questions.iter().enumerate() {
            let picks = &self.selected[i];
            if q.is_boolean {
                if let Some(&idx) = picks.first() {
                    map.insert(q.key.clone(), serde_json::Value::Bool(idx == 0));
                }
            } else if q.multi_select {
                let vals: Vec<serde_json::Value> = picks
                    .iter()
                    .filter_map(|&idx| q.options.get(idx).map(|o| serde_json::Value::String(o.value.clone())))
                    .collect();
                map.insert(q.key.clone(), serde_json::Value::Array(vals));
            } else if let Some(&idx) = picks.first() {
                if let Some(opt) = q.options.get(idx) {
                    map.insert(q.key.clone(), serde_json::Value::String(opt.value.clone()));
                }
            }
        }
        serde_json::Value::Object(map)
    }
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
    client: Option<Arc<AcpClient>>,
    entries: Signal<Vec<ThreadEntry>>,
    tool_calls: Rc<RefCell<HashMap<String, ToolSignals>>>,
    permission: Signal<Option<PermissionRequest>>,
    question: Signal<Option<QuestionPrompt>>,
    pending_ask_input: Rc<RefCell<Option<serde_json::Value>>>,
    turn_had_ask_tool: Rc<Cell<bool>>,
    last_question_dismiss_ms: Rc<Cell<f64>>,
    error: Signal<Option<String>>,
    draft: Signal<String>,
    attachments: Signal<Vec<Attachment>>,
    /// Prompts queued while a turn (or startup) is in progress; dispatched FIFO
    /// when the session returns to `AgentStatus::Idle`.
    queued_prompts: Signal<Vec<QueuedPrompt>>,
    /// Monotonic counter incremented whenever the user submits a prompt (sent
    /// immediately or added to the queue) to drive composer submit animations.
    /// The boolean marks whether it was sent directly (`true`) vs queued (`false`).
    submit_pulse: Signal<(u64, bool)>,
    /// Monotonic counter incremented to move keyboard focus into the composer
    /// (e.g. after pulling a queued prompt back into the draft for editing).
    focus_composer: Signal<u64>,
    next_image_num: Rc<Cell<u32>>,
    status: Signal<AgentStatus>,
    model: Signal<Option<String>>,
    modes: Signal<Option<SessionModes>>,
    usage: Signal<Option<ContextUsage>>,
    applied_default_mode: Rc<Cell<bool>>,
    commands: Signal<Vec<SlashCommand>>,
    /// True while auto-scroll should track content growth: set when a turn
    /// starts or the user scrolls back to the bottom, cleared on scrolling up.
    follow_tail: Rc<Cell<bool>>,
    /// Wall-clock timestamp (`unix_ms`) when this session started loading.
    started_at_ms: f64,
    /// True once the one-shot `/r` load dot-wave animation has been triggered.
    wave_played: Rc<Cell<bool>>,
}

/// Picks the byte length of the next progressive slice to reveal from buffered
/// Thinking card text on a single streaming tick (~30 fps).
///
/// Adapts smoothly to backlog size (minimum [`THOUGHT_MIN_CHARS_PER_TICK`] chars
/// per tick, scaling up gently on large bursts) and prefers breaking cleanly on
/// nearby whitespace so prose streams word-by-word like normal assistant output.
fn next_thought_chunk_bytes(s: &str) -> usize {
    if s.is_empty() {
        return 0;
    }
    let total_chars = s.chars().count();
    let target_chars = total_chars.div_ceil(THOUGHT_BACKLOG_DIVISOR).max(THOUGHT_MIN_CHARS_PER_TICK);
    if target_chars >= total_chars {
        return s.len();
    }

    let mut iter = s.char_indices();
    let mut split_byte = s.len();
    let mut prev_ws = false;
    for _ in 0..target_chars {
        if let Some((idx, ch)) = iter.next() {
            split_byte = idx + ch.len_utf8();
            prev_ws = ch.is_whitespace();
        }
    }

    if !prev_ws {
        const WORD_LOOKAHEAD: usize = 5;
        let mut lookahead = s[split_byte..].char_indices();
        for _ in 0..WORD_LOOKAHEAD {
            let Some((rel, ch)) = lookahead.next() else {
                return s.len();
            };
            if ch.is_whitespace() {
                return if ch == '\n' {
                    split_byte + rel
                } else {
                    split_byte + rel + ch.len_utf8()
                };
            }
        }
    }

    split_byte
}

/// Returns how many milliseconds to wait before revealing the next square tool
/// tile so consecutive tools always enter 1 at a time, even when they arrive
/// in the same burst.
fn tool_stagger_wait_ms(now_ms: f64, last_reveal_ms: f64) -> Option<u64> {
    if last_reveal_ms <= 0.0 {
        return None;
    }
    let elapsed = now_ms - last_reveal_ms;
    if elapsed >= TOOL_STAGGER_MS {
        None
    } else {
        Some((TOOL_STAGGER_MS - elapsed).ceil().clamp(1.0, TOOL_STAGGER_MS) as u64)
    }
}

/// Returns whether a newly mounted square tool tile should play its one-shot
/// entrance animation.
fn should_animate_tool_tile(revealed_at_ms: Option<f64>, now_ms: f64, reduced_motion: bool) -> bool {
    if reduced_motion {
        return false;
    }
    let Some(ts) = revealed_at_ms else {
        return false;
    };
    (now_ms - ts).max(0.0) < TOOL_ENTER_FRESH_MS
}

/// Returns whether a newly submitted user prompt bubble (or queue card) should
/// play its one-shot entrance animation.
fn should_animate_prompt(submitted_at_ms: Option<f64>, now_ms: f64, reduced_motion: bool) -> bool {
    if reduced_motion {
        return false;
    }
    let Some(ts) = submitted_at_ms else {
        return false;
    };
    (now_ms - ts).max(0.0) < PROMPT_ENTER_FRESH_MS
}

/// Formats a queued prompt into a clean single-line preview for the 1-line queue card.
fn queued_prompt_preview(text: &str, attachments: &[Attachment]) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if !collapsed.is_empty() {
        return collapsed;
    }
    attachments
        .iter()
        .map(|a| a.tag.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

enum QueuedItem {
    Thought(String),
    Text(String),
    User(String),
    Tool(ToolSignals),
    TurnDone {
        stop_reason: Option<String>,
        error: Option<String>,
    },
}

struct StreamBatcher {
    shell: Shell,
    id: u64,
    live: LiveAgent,
    queue: RefCell<VecDeque<QueuedItem>>,
    last_text_flush_ms: Cell<f64>,
    last_tool_reveal_ms: Cell<f64>,
    tick_scheduled: Cell<bool>,
}

impl StreamBatcher {
    fn new(shell: Shell, id: u64, live: LiveAgent) -> Rc<Self> {
        Rc::new(Self {
            shell,
            id,
            live,
            queue: RefCell::new(VecDeque::new()),
            last_text_flush_ms: Cell::new(0.0),
            last_tool_reveal_ms: Cell::new(0.0),
            tick_scheduled: Cell::new(false),
        })
    }

    fn is_replaying(&self) -> bool {
        self.live.status.get_untracked() == AgentStatus::Starting
    }

    fn push_thought(&self, chunk: String) {
        if chunk.is_empty() {
            return;
        }
        if self.is_replaying() && self.queue.borrow().is_empty() {
            append_thought(&self.live, chunk);
            return;
        }
        let mut q = self.queue.borrow_mut();
        if let Some(QueuedItem::Thought(buf)) = q.back_mut() {
            buf.push_str(&chunk);
        } else {
            q.push_back(QueuedItem::Thought(chunk));
        }
    }

    fn push_text(&self, chunk: String) {
        if chunk.is_empty() {
            return;
        }
        if self.is_replaying() && self.queue.borrow().is_empty() {
            append_assistant(&self.live, chunk);
            return;
        }
        let mut q = self.queue.borrow_mut();
        if let Some(QueuedItem::Text(buf)) = q.back_mut() {
            buf.push_str(&chunk);
        } else {
            q.push_back(QueuedItem::Text(chunk));
        }
    }

    fn push_user(&self, chunk: String) {
        if chunk.is_empty() {
            return;
        }
        if self.is_replaying() && self.queue.borrow().is_empty() {
            append_user(&self.live, chunk);
            return;
        }
        let mut q = self.queue.borrow_mut();
        if let Some(QueuedItem::User(buf)) = q.back_mut() {
            buf.push_str(&chunk);
        } else {
            q.push_back(QueuedItem::User(chunk));
        }
    }

    fn push_tool(&self, tc: ToolCallData) {
        record_ask_tool_call(&self.live, tc.name.as_deref(), &tc.title, tc.raw_input.as_ref());
        let existing = self.live.tool_calls.borrow().get(&tc.id).copied();
        if let Some(tool) = existing {
            tool.title.set(tc.title);
            if tc.name.is_some() {
                tool.name.set(tc.name);
            }
            if tc.kind.is_some() {
                tool.kind.set(tc.kind);
            }
            update_tool_status(tool, tc.status);
            if !tc.output.is_empty() {
                tool.output.set(tc.output);
            }
            if tc.raw_input.is_some() {
                tool.raw_input.set(tc.raw_input);
            }
            return;
        }

        // Register immediately in `tool_calls` so `ToolCallUpdate` and
        // `PermissionRequest` stay live even while this tile waits its turn.
        let tool = self.live.owner.run(|| ToolSignals {
            key: next_key(),
            title: signal(tc.title),
            name: signal(tc.name),
            kind: signal(tc.kind),
            status: signal(tc.status),
            output: signal(tc.output),
            raw_input: signal(tc.raw_input),
            animate_in: signal(None),
        });
        self.live.tool_calls.borrow_mut().insert(tc.id, tool);

        if self.is_replaying() && self.queue.borrow().is_empty() {
            reveal_tool(&self.live, tool, None);
        } else {
            self.queue.borrow_mut().push_back(QueuedItem::Tool(tool));
        }
    }

    fn push_turn_done(&self, stop_reason: Option<String>, error: Option<String>) {
        if error.is_some() || is_cancelled_stop_reason(stop_reason.as_deref()) || self.queue.borrow().is_empty() {
            self.flush_all();
            apply_turn_done(self.shell, self.id, &self.live, stop_reason, error);
        } else {
            self.queue.borrow_mut().push_back(QueuedItem::TurnDone { stop_reason, error });
        }
    }

    fn flush_all(&self) {
        while let Some(item) = self.queue.borrow_mut().pop_front() {
            match item {
                QueuedItem::Thought(t) if !t.is_empty() => append_thought(&self.live, t),
                QueuedItem::Text(t) if !t.is_empty() => append_assistant(&self.live, t),
                QueuedItem::User(u) if !u.is_empty() => append_user(&self.live, u),
                QueuedItem::Tool(tool) => reveal_tool(&self.live, tool, None),
                QueuedItem::TurnDone { stop_reason, error } => {
                    apply_turn_done(self.shell, self.id, &self.live, stop_reason, error);
                }
                _ => {}
            }
        }
        let now = nsh_core::time::unix_ms();
        self.last_text_flush_ms.set(now);
        self.last_tool_reveal_ms.set(now);
    }

    /// Advances the presentation queue at `now` and returns `Some(wait_ms)` if
    /// another tick is needed to finish streaming or staggering remaining items.
    fn step(&self, now: f64) -> Option<u64> {
        loop {
            let front_kind = {
                let q = self.queue.borrow();
                match q.front() {
                    None => return None,
                    Some(QueuedItem::Thought(_)) => 0,
                    Some(QueuedItem::Text(_)) => 1,
                    Some(QueuedItem::User(_)) => 2,
                    Some(QueuedItem::Tool(_)) => 3,
                    Some(QueuedItem::TurnDone { .. }) => 4,
                }
            };

            match front_kind {
                // Thinking card: stream progressively slice-by-slice at ~30 fps.
                0 => {
                    let elapsed = now - self.last_text_flush_ms.get();
                    if elapsed < STREAM_FLUSH_MS {
                        return Some((STREAM_FLUSH_MS - elapsed).ceil().clamp(1.0, STREAM_FLUSH_MS) as u64);
                    }
                    let (slice, more_in_front, has_next) = {
                        let mut q = self.queue.borrow_mut();
                        let Some(QueuedItem::Thought(buf)) = q.front_mut() else {
                            continue;
                        };
                        let take = next_thought_chunk_bytes(buf);
                        let slice: String = buf.drain(..take).collect();
                        let more = !buf.is_empty();
                        if !more {
                            q.pop_front();
                        }
                        (slice, more, !q.is_empty())
                    };
                    if !slice.is_empty() {
                        append_thought(&self.live, slice);
                        self.last_text_flush_ms.set(now);
                    }
                    if more_in_front || has_next {
                        return Some(STREAM_FLUSH_MS as u64);
                    }
                    return None;
                }

                // Assistant reply: flush coalesced chunks at ~30 fps.
                1 => {
                    let elapsed = now - self.last_text_flush_ms.get();
                    if elapsed < STREAM_FLUSH_MS {
                        return Some((STREAM_FLUSH_MS - elapsed).ceil().clamp(1.0, STREAM_FLUSH_MS) as u64);
                    }
                    let text = {
                        let mut q = self.queue.borrow_mut();
                        match q.pop_front() {
                            Some(QueuedItem::Text(t)) => t,
                            _ => continue,
                        }
                    };
                    if !text.is_empty() {
                        append_assistant(&self.live, text);
                        self.last_text_flush_ms.set(now);
                    }
                    if self.queue.borrow().is_empty() {
                        return None;
                    }
                }

                // User chunk: apply immediately in order.
                2 => {
                    let user = {
                        let mut q = self.queue.borrow_mut();
                        match q.pop_front() {
                            Some(QueuedItem::User(u)) => u,
                            _ => continue,
                        }
                    };
                    if !user.is_empty() {
                        append_user(&self.live, user);
                    }
                }

                // Square tool tile: reveal 1 at a time spaced by TOOL_STAGGER_MS.
                3 => {
                    if let Some(wait) = tool_stagger_wait_ms(now, self.last_tool_reveal_ms.get()) {
                        return Some(wait);
                    }
                    let (tool, next_is_tool, has_more) = {
                        let mut q = self.queue.borrow_mut();
                        let Some(QueuedItem::Tool(tool)) = q.pop_front() else {
                            continue;
                        };
                        let next_is_tool = matches!(q.front(), Some(QueuedItem::Tool(_)));
                        (tool, next_is_tool, !q.is_empty())
                    };
                    reveal_tool(&self.live, tool, Some(now));
                    self.last_tool_reveal_ms.set(now);
                    if next_is_tool {
                        return Some(TOOL_STAGGER_MS as u64);
                    }
                    if has_more {
                        return Some(STREAM_FLUSH_MS as u64);
                    }
                    return None;
                }

                // TurnDone: settle once preceding visual items have finished.
                _ => {
                    let Some(QueuedItem::TurnDone { stop_reason, error }) = self.queue.borrow_mut().pop_front() else {
                        continue;
                    };
                    apply_turn_done(self.shell, self.id, &self.live, stop_reason, error);
                }
            }
        }
    }

    fn flush_or_schedule(self: &Rc<Self>) {
        if self.tick_scheduled.get() || self.queue.borrow().is_empty() {
            return;
        }
        let now = nsh_core::time::unix_ms();
        let Some(wait_ms) = self.step(now) else {
            return;
        };
        if self.tick_scheduled.replace(true) {
            return;
        }
        let this = self.clone();
        self.live.owner.run(|| {
            spawn(async move {
                timer(Duration::from_millis(wait_ms)).await;
                this.tick_scheduled.set(false);
                if SESSIONS.with(|s| s.borrow().contains_key(&this.id)) {
                    this.flush_or_schedule();
                }
            });
        });
    }
}

thread_local! {
    static SESSIONS: RefCell<HashMap<u64, LiveAgent>> = RefCell::new(HashMap::new());
    static NEXT_KEY: Cell<u64> = const { Cell::new(1) };
}

fn next_key() -> u64 {
    NEXT_KEY.with(|n| {
        let k = n.get();
        n.set(k + 1);
        k
    })
}

/// Starts an ACP subprocess for tab `id` (hosted in `acpd` so it persists
/// across Rivet restarts, falling back to a direct subprocess if the daemon is
/// unavailable) and wires its event stream into the tab's reactive state.
pub fn start(
    shell: Shell,
    id: u64,
    cwd: String,
    program: String,
    args: Vec<String>,
    display: String,
    resume_session: Option<String>,
) {
    let (
        owner,
        (
            entries,
            permission,
            question,
            error,
            draft,
            attachments,
            queued_prompts,
            submit_pulse,
            focus_composer,
            status,
            model,
            modes,
            usage,
            commands,
        ),
    ) = Owner::detached().run(|| {
        create_root(|| {
            (
                signal(Vec::new()),
                signal(None),
                signal(None),
                signal(None),
                signal(String::new()),
                signal(Vec::new()),
                signal(Vec::new()),
                signal((0_u64, false)),
                signal(0_u64),
                signal(AgentStatus::Starting),
                signal(None),
                signal(None),
                signal(None),
                signal(Vec::new()),
            )
        })
    });
    let tool_calls = Rc::new(RefCell::new(HashMap::new()));
    let pending_ask_input = Rc::new(RefCell::new(None));
    let turn_had_ask_tool = Rc::new(Cell::new(false));
    let last_question_dismiss_ms = Rc::new(Cell::new(0.0_f64));
    let next_image_num = Rc::new(Cell::new(1_u32));
    let applied_default_mode = Rc::new(Cell::new(false));
    let follow_tail = Rc::new(Cell::new(true));
    let started_at_ms = nsh_core::time::unix_ms();

    let mcp = Some(crate::mcp::acp_server_for_tab(id));
    let spawned = if cfg!(test) {
        AcpClient::spawn(&cwd, &program, &args, mcp, resume_session)
    } else {
        match AcpClient::spawn_daemon(&cwd, &program, &args, &display, mcp.clone(), resume_session.clone()) {
            Ok(pair) => Ok(pair),
            Err(e) => {
                eprintln!("rivet: acpd spawn failed ({e}); falling back to direct ACP subprocess");
                AcpClient::spawn(&cwd, &program, &args, mcp, resume_session)
            }
        }
    };

    match spawned {
        Ok((client, rx)) => {
            if let Some(did) = client.daemon_session_id() {
                let did = did.to_owned();
                shell.update_agent(id, |a| a.daemon_session_id = Some(did));
            }
            let harness = client.resolved_harness().to_owned();
            let agent_name = owner.run(|| signal(friendly_agent_name(None, &harness)));
            let live = LiveAgent {
                owner,
                agent_name,
                harness,
                cwd,
                client: Some(client),
                entries,
                tool_calls,
                permission,
                question,
                pending_ask_input,
                turn_had_ask_tool,
                last_question_dismiss_ms,
                error,
                draft,
                attachments,
                queued_prompts,
                submit_pulse,
                focus_composer,
                next_image_num,
                status,
                model,
                modes,
                usage,
                applied_default_mode,
                commands,
                follow_tail,
                started_at_ms,
                wave_played: Rc::new(Cell::new(false)),
            };
            SESSIONS.with(|s| s.borrow_mut().insert(id, live.clone()));
            spawn_event_loop(shell, id, live, rx);
        }
        Err(msg) => {
            status.set(AgentStatus::Exited);
            error.set(Some(msg));
            shell.update_agent(id, |a| a.status = AgentStatus::Exited);
            SESSIONS.with(|s| {
                let harness = crate::acp::harness_key(&program);
                let agent_name = owner.run(|| signal(friendly_agent_name(None, &harness)));
                s.borrow_mut().insert(
                    id,
                    LiveAgent {
                        owner,
                        agent_name,
                        harness,
                        cwd,
                        client: None,
                        entries,
                        tool_calls,
                        permission,
                        question,
                        pending_ask_input,
                        turn_had_ask_tool,
                        last_question_dismiss_ms,
                        error,
                        draft,
                        attachments,
                        queued_prompts,
                        submit_pulse,
                        focus_composer,
                        next_image_num,
                        status,
                        model,
                        modes,
                        usage,
                        applied_default_mode,
                        commands,
                        follow_tail,
                        started_at_ms,
                        wave_played: Rc::new(Cell::new(true)),
                    },
                )
            });
        }
    }
}

/// Reattaches tab `id` to a live session still running inside `acpd`, replaying
/// its buffered transcript and live status before resuming event streaming.
pub fn attach(
    shell: Shell,
    id: u64,
    client: Arc<AcpClient>,
    snapshot: AttachedSession,
    rx: tokio::sync::mpsc::UnboundedReceiver<AcpEvent>,
) {
    let (
        owner,
        (
            entries,
            permission,
            question,
            error,
            draft,
            attachments,
            queued_prompts,
            submit_pulse,
            focus_composer,
            status,
            model,
            modes,
            usage,
            commands,
        ),
    ) = Owner::detached().run(|| {
        create_root(|| {
            (
                signal(Vec::new()),
                signal(None),
                signal(None),
                signal(None),
                signal(String::new()),
                signal(Vec::new()),
                signal(Vec::new()),
                signal((0_u64, false)),
                signal(0_u64),
                signal(AgentStatus::Starting),
                signal(None),
                signal(None),
                signal(None),
                signal(Vec::new()),
            )
        })
    });
    let harness = snapshot.resolved_harness.clone();
    let agent_name = owner.run(|| signal(friendly_agent_name(snapshot.agent_name.as_deref(), &harness)));
    let live = LiveAgent {
        owner,
        agent_name,
        harness,
        cwd: snapshot.cwd.clone(),
        client: Some(client),
        entries,
        tool_calls: Rc::new(RefCell::new(HashMap::new())),
        permission,
        question,
        pending_ask_input: Rc::new(RefCell::new(None)),
        turn_had_ask_tool: Rc::new(Cell::new(false)),
        last_question_dismiss_ms: Rc::new(Cell::new(0.0_f64)),
        next_image_num: Rc::new(Cell::new(1_u32)),
        error,
        draft,
        attachments,
        queued_prompts,
        submit_pulse,
        focus_composer,
        status,
        model,
        modes,
        usage,
        // Don't override whatever mode the live session is already running in.
        applied_default_mode: Rc::new(Cell::new(snapshot.status != DaemonStatus::Starting)),
        commands,
        follow_tail: Rc::new(Cell::new(true)),
        started_at_ms: nsh_core::time::unix_ms(),
        wave_played: Rc::new(Cell::new(true)),
    };

    live.model.set(snapshot.model.clone());
    live.modes.set(snapshot.modes.clone());
    live.commands.set(snapshot.commands.clone());
    live.usage.set(snapshot.usage);
    if !snapshot.queued_prompts.is_empty() {
        let restored_queue: Vec<QueuedPrompt> = snapshot
            .queued_prompts
            .into_iter()
            .map(|q| QueuedPrompt {
                id: q.id,
                text: q.text,
                attachments: deserialize_attachments(q.attachments),
                queued_at_ms: q.queued_at_ms,
            })
            .collect();
        live.queued_prompts.set(restored_queue);
    }

    // Replay buffered conversation entries synchronously with no entrance animations.
    for item in snapshot.replay {
        match item {
            ReplayItem::UserPrompt { text, attachments } => {
                finish_assistant(&live);
                live.turn_had_ask_tool.set(false);
                *live.pending_ask_input.borrow_mut() = None;
                let parsed = deserialize_attachments(attachments);
                let (body, attached, animate_in) = live.owner.run(|| (signal(text), signal(parsed), signal(None)));
                live.entries.update(|list| {
                    list.push(ThreadEntry {
                        key: next_key(),
                        kind: EntryKind::User { text: body, attachments: attached, animate_in },
                    });
                });
            }
            ReplayItem::UserChunk { text } => append_user(&live, text),
            ReplayItem::Thought { text } => append_thought(&live, text),
            ReplayItem::Assistant { text } => append_assistant(&live, text),
            ReplayItem::ToolCall { data: tc } => {
                apply_event(shell, id, &live, AcpEvent::ToolCall(tc));
            }
            ReplayItem::TurnDone { stop_reason, error } => {
                finish_assistant(&live);
                let cancelled = is_cancelled_stop_reason(stop_reason.as_deref());
                let terminal = if cancelled {
                    ToolStatus::Cancelled
                } else if error.is_some() {
                    ToolStatus::Failed
                } else {
                    ToolStatus::Completed
                };
                settle_running_tools(&live, terminal);
                live.turn_had_ask_tool.set(false);
                *live.pending_ask_input.borrow_mut() = None;
            }
        }
    }

    let final_status = match snapshot.status {
        DaemonStatus::Starting => AgentStatus::Starting,
        DaemonStatus::Idle => {
            finish_assistant(&live);
            settle_running_tools(&live, ToolStatus::Completed);
            AgentStatus::Idle
        }
        DaemonStatus::Running => AgentStatus::Running,
        DaemonStatus::Permission => AgentStatus::Permission,
        DaemonStatus::Exited => {
            finish_assistant(&live);
            settle_running_tools(&live, ToolStatus::Failed);
            AgentStatus::Exited
        }
    };
    live.status.set(final_status);
    if let Some(err) = snapshot.last_error {
        live.error.set(Some(err));
    }
    if final_status == AgentStatus::Exited && live.error.with_untracked(Option::is_none) {
        let detail = snapshot.exit_stderr.trim();
        if !detail.is_empty() {
            live.error.set(Some(format!("Process exited ({}) — {detail}", exit_label(snapshot.exit_code))));
        } else if snapshot.exit_code.is_some_and(|c| c != 0) {
            live.error.set(Some(format!("Process exited with status {}", exit_label(snapshot.exit_code))));
        }
    }
    if let Some(perm) = snapshot.pending_permission {
        apply_event(shell, id, &live, AcpEvent::PermissionRequest(perm));
    }
    if let Some(elic) = snapshot.pending_elicitation {
        apply_event(shell, id, &live, AcpEvent::ElicitationRequest(elic));
    }

    let last_prompt = live.entries.with_untracked(|list| {
        list.iter().rev().find_map(|e| match e.kind {
            EntryKind::User { text, .. } => text.with_untracked(|s| prompt_preview(s)),
            _ => None,
        })
    });
    let daemon_id = snapshot.daemon_id;
    let acp_session_id = snapshot.acp_session_id;
    let title = snapshot.title;
    let agent_reported_name = snapshot.agent_name;
    let model_name = snapshot.model;
    shell.update_agent(id, |a| {
        a.status = final_status;
        a.daemon_session_id = Some(daemon_id);
        if acp_session_id.is_some() {
            a.session_id = acp_session_id;
        }
        a.model = model_name;
        if let Some(t) = title.filter(|s| !s.is_empty()) {
            a.label = t;
        } else if let Some(n) = agent_reported_name.filter(|s| !s.is_empty()) {
            a.label = n;
        }
        if last_prompt.is_some() {
            a.prompt = last_prompt;
        }
    });

    SESSIONS.with(|s| s.borrow_mut().insert(id, live.clone()));
    spawn_event_loop(shell, id, live, rx);
}

fn spawn_event_loop(
    shell: Shell,
    id: u64,
    live: LiveAgent,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<AcpEvent>,
) {
    let batcher = StreamBatcher::new(shell, id, live.clone());
    let owner = live.owner;
    owner.run(|| {
        spawn(async move {
            while let Some(first) = rx.recv().await {
                if !SESSIONS.with(|s| s.borrow().contains_key(&id)) {
                    break;
                }
                ingest_event(shell, id, &live, &batcher, first);
                while let Ok(next) = rx.try_recv() {
                    if !SESSIONS.with(|s| s.borrow().contains_key(&id)) {
                        return;
                    }
                    ingest_event(shell, id, &live, &batcher, next);
                }
                batcher.flush_or_schedule();
            }
            batcher.flush_all();
        });
    });
}

/// Attaches a Rivet note to ACP tab `id`'s composer with an inline `[Note: <name>]`
/// tag and a 40×40 icon attachment tile below the input.
pub fn attach_note(id: u64, name: &str, text: &str) -> bool {
    let Some(live) = SESSIONS.with(|s| s.borrow().get(&id).cloned()) else {
        return false;
    };
    let name = name.trim();
    let name = if name.is_empty() { "note" } else { name };
    let tag = format!("[Note: {name}]");
    let content = text.trim_end().to_owned();
    let mut updated_existing = false;
    live.attachments.update(|list| {
        if let Some(existing) = list.iter_mut().find(|a| a.tag == tag) {
            existing.kind = AttachmentKind::Note { name: name.to_owned(), content: content.clone() };
            updated_existing = true;
        } else {
            list.push(Attachment {
                id: next_key(),
                tag: tag.clone(),
                kind: AttachmentKind::Note { name: name.to_owned(), content: content.clone() },
            });
        }
    });
    if !updated_existing || !live.draft.with_untracked(|d| d.contains(&tag)) {
        live.draft.update(|d| insert_tag_at_end(d, &tag));
    }
    true
}

/// Programmatically sends `text` as a user prompt to ACP tab `id` (used by MCP).
/// If the agent is currently busy or starting, the prompt is queued FIFO and
/// dispatched automatically once the current turn finishes.
pub fn send_prompt(shell: Shell, id: u64, text: &str) -> Result<(), String> {
    let live = SESSIONS.with(|s| s.borrow().get(&id).cloned()).ok_or_else(|| "Agent session is closed".to_owned())?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("Prompt text is empty".into());
    }
    match live.status.get_untracked() {
        AgentStatus::Idle => send_prompt_with_attachments(shell, id, trimmed, Vec::new()),
        AgentStatus::Starting | AgentStatus::Running | AgentStatus::Permission => {
            enqueue_prompt(&live, trimmed.to_owned(), Vec::new());
            Ok(())
        }
        AgentStatus::Exited => Err("Agent session has exited".into()),
    }
}

fn enqueue_prompt(live: &LiveAgent, text: String, attachments: Vec<Attachment>) {
    let trimmed = text.trim().to_owned();
    if trimmed.is_empty() && attachments.is_empty() {
        return;
    }
    let blocks = build_prompt_blocks(&trimmed, &attachments);
    let attachments_json = serialize_attachments(&attachments);
    let queued_id = next_key();
    let queued_at_ms = nsh_core::time::unix_ms();
    let item = QueuedPrompt {
        id: queued_id,
        text: trimmed.clone(),
        attachments,
        queued_at_ms,
    };
    live.queued_prompts.update(|q| q.push(item));
    if let Some(client) = live.client.as_ref() {
        if let Err(e) = client.enqueue_prompt(&DaemonQueuedPrompt {
            id: queued_id,
            text: trimmed,
            attachments: attachments_json,
            blocks,
            queued_at_ms,
        }) {
            live.queued_prompts.update(|q| q.retain(|i| i.id != queued_id));
            live.error.set(Some(e));
        }
    }
}

fn remove_queued_prompt(live: &LiveAgent, queued_id: u64) {
    live.queued_prompts.update(|q| q.retain(|item| item.id != queued_id));
    if let Some(client) = live.client.as_ref() {
        client.remove_queued_prompt(queued_id);
    }
}

fn pull_queued_prompt_to_draft(live: &LiveAgent, queued_id: u64) -> bool {
    let composer_empty = live.draft.with_untracked(|d| d.trim().is_empty())
        && live.attachments.with_untracked(Vec::is_empty);
    if !composer_empty {
        return false;
    }
    let mut pulled = None;
    live.queued_prompts.update(|q| {
        if let Some(pos) = q.iter().position(|item| item.id == queued_id) {
            pulled = Some(q.remove(pos));
        }
    });
    let Some(item) = pulled else {
        return false;
    };
    if let Some(client) = live.client.as_ref() {
        client.remove_queued_prompt(item.id);
    }
    let next_img = item
        .attachments
        .iter()
        .filter(|a| matches!(a.kind, AttachmentKind::Image { .. }))
        .count() as u32
        + 1;
    live.draft.set(item.text);
    live.attachments.set(item.attachments);
    live.next_image_num.set(next_img);
    live.focus_composer.update(|n| *n = n.wrapping_add(1));
    true
}

fn dispatch_next_queued(shell: Shell, id: u64, live: &LiveAgent) -> bool {
    if live.status.get_untracked() != AgentStatus::Idle {
        return false;
    }
    if live.queued_prompts.with_untracked(Vec::is_empty) {
        return false;
    }
    let mut next = None;
    live.queued_prompts.update(|q| {
        if !q.is_empty() {
            next = Some(q.remove(0));
        }
    });
    let Some(item) = next else {
        return false;
    };
    if let Some(client) = live.client.as_ref() {
        client.remove_queued_prompt(item.id);
    }
    send_prompt_with_attachments(shell, id, &item.text, item.attachments).is_ok()
}

fn send_prompt_with_attachments(shell: Shell, id: u64, text: &str, attachments: Vec<Attachment>) -> Result<(), String> {
    let live = SESSIONS.with(|s| s.borrow().get(&id).cloned()).ok_or_else(|| "Agent session is closed".to_owned())?;
    match live.status.get_untracked() {
        AgentStatus::Idle => {}
        AgentStatus::Starting => return Err("Agent session is still starting".into()),
        AgentStatus::Running => return Err("Agent session is currently busy".into()),
        AgentStatus::Permission => return Err("Agent session is waiting on a permission prompt".into()),
        AgentStatus::Exited => return Err("Agent session has exited".into()),
    }
    let display_text = text.trim().to_owned();
    if display_text.is_empty() && attachments.is_empty() {
        return Err("Prompt text is empty".into());
    }
    let client = live.client.as_ref().ok_or_else(|| "Agent connection unavailable".to_owned())?;
    let blocks = build_prompt_blocks(&display_text, &attachments);
    let attachments_json = serialize_attachments(&attachments);
    live.error.set(None);
    live.question.set(None);
    live.turn_had_ask_tool.set(false);
    *live.pending_ask_input.borrow_mut() = None;
    live.follow_tail.set(true);
    finish_assistant(&live);
    let preview = prompt_preview(&display_text);
    let (body, attached, animate_in) = live.owner.run(|| {
        (
            signal(display_text.clone()),
            signal(attachments),
            signal(Some(nsh_core::time::unix_ms())),
        )
    });
    live.entries.update(|list| {
        list.push(ThreadEntry {
            key: next_key(),
            kind: EntryKind::User { text: body, attachments: attached, animate_in },
        });
    });
    live.status.set(AgentStatus::Running);
    shell.update_agent(id, |a| {
        a.status = AgentStatus::Running;
        if preview.is_some() {
            a.prompt = preview;
        }
    });
    if let Err(e) = client.send_prompt(&display_text, attachments_json, &blocks) {
        live.error.set(Some(e.clone()));
        live.status.set(AgentStatus::Idle);
        shell.update_agent(id, |a| a.status = AgentStatus::Idle);
        return Err(e);
    }
    Ok(())
}

/// Closes tab `id`'s ACP subprocess and drops its state.
pub fn close(id: u64) {
    if let Some(live) = SESSIONS.with(|s| s.borrow_mut().remove(&id)) {
        if let Some(client) = live.client {
            client.close();
        }
        live.owner.dispose();
    }
}

fn ingest_event(shell: Shell, id: u64, live: &LiveAgent, batcher: &StreamBatcher, event: AcpEvent) {
    match event {
        AcpEvent::TextChunk(chunk) => batcher.push_text(chunk),
        AcpEvent::ThoughtChunk(chunk) => batcher.push_thought(chunk),
        AcpEvent::UserChunk(chunk) => batcher.push_user(chunk),
        AcpEvent::ToolCall(tc) => batcher.push_tool(tc),
        AcpEvent::TurnDone { stop_reason, error } => batcher.push_turn_done(stop_reason, error),
        other @ (AcpEvent::Ready { .. } | AcpEvent::Exited { .. } | AcpEvent::QueuedPromptDispatched { .. }) => {
            batcher.flush_all();
            apply_event(shell, id, live, other);
        }
        other => apply_event(shell, id, live, other),
    }
}

fn reveal_tool(live: &LiveAgent, tool: ToolSignals, animate_at_ms: Option<f64>) {
    finish_assistant(live);
    tool.animate_in.set(animate_at_ms);
    let last_group = live.entries.with_untracked(|list| match list.last().map(|e| e.kind) {
        Some(EntryKind::ToolGroup(g)) => Some(g),
        _ => None,
    });
    if let Some(group) = last_group {
        group.tools.update(|t| t.push(tool));
    } else {
        let group = live.owner.run(|| ToolGroupSignals {
            tools: signal(vec![tool]),
            selected: signal(None),
        });
        live.entries.update(|list| {
            list.push(ThreadEntry { key: next_key(), kind: EntryKind::ToolGroup(group) });
        });
    }
}

fn is_cancelled_stop_reason(stop_reason: Option<&str>) -> bool {
    matches!(stop_reason, Some("cancelled" | "canceled"))
}

fn settle_running_tools(live: &LiveAgent, terminal: ToolStatus) {
    let tools: Vec<ToolSignals> = live.tool_calls.borrow().values().copied().collect();
    for tool in tools {
        if job_is_running(tool.status.get_untracked()) {
            tool.status.set(terminal);
        }
    }
}

fn update_tool_status(tool: ToolSignals, next: ToolStatus) {
    if tool.status.get_untracked() != ToolStatus::Cancelled || !job_is_running(next) {
        tool.status.set(next);
    }
}

fn apply_turn_done(shell: Shell, id: u64, live: &LiveAgent, stop_reason: Option<String>, error: Option<String>) {
    finish_assistant(live);
    live.permission.set(None);
    if live.question.with_untracked(|q| q.as_ref().is_some_and(QuestionPrompt::is_elicitation)) {
        live.question.set(None);
    }
    let had_ask = live.turn_had_ask_tool.replace(false);
    let raw_ask = live.pending_ask_input.borrow_mut().take();
    let cancelled = is_cancelled_stop_reason(stop_reason.as_deref());
    let had_error = error.is_some();
    let terminal_tool_status = if cancelled {
        ToolStatus::Cancelled
    } else if had_error {
        ToolStatus::Failed
    } else {
        ToolStatus::Completed
    };
    settle_running_tools(live, terminal_tool_status);
    let has_queued = !live.queued_prompts.with_untracked(Vec::is_empty);
    if let Some(msg) = error {
        live.error.set(Some(msg));
    } else if !cancelled && !has_queued && live.question.with_untracked(Option::is_none) {
        if let Some(questions) = extract_turn_questions(live, raw_ask.as_ref(), had_ask) {
            live.question.set(Some(QuestionPrompt::new(QuestionSource::ReplyPrompt, questions)));
        }
    }
    if live.status.get_untracked() != AgentStatus::Exited {
        live.status.set(AgentStatus::Idle);
        shell.update_agent(id, |a| a.status = AgentStatus::Idle);
        if !had_error && !cancelled && !live.client.as_ref().is_some_and(|c| c.is_daemon()) {
            dispatch_next_queued(shell, id, live);
        }
    }
}

fn finish_assistant(live: &LiveAgent) {
    let active = live.entries.with_untracked(|list| match list.last().map(|e| e.kind) {
        Some(EntryKind::Assistant { streaming, .. }) | Some(EntryKind::Thought { streaming, .. }) => Some(streaming),
        _ => None,
    });
    if let Some(streaming) = active {
        if streaming.get_untracked() {
            streaming.set(false);
        }
    }
}

fn append_user(live: &LiveAgent, chunk: String) {
    let existing = live.entries.with_untracked(|list| match list.last().map(|e| e.kind) {
        Some(EntryKind::User { text, .. }) => Some(text),
        _ => None,
    });
    if let Some(text) = existing {
        text.update(|s| s.push_str(&chunk));
    } else {
        finish_assistant(live);
        let (text, attachments, animate_in) = live.owner.run(|| (signal(chunk), signal(Vec::new()), signal(None)));
        live.entries.update(|list| {
            list.push(ThreadEntry { key: next_key(), kind: EntryKind::User { text, attachments, animate_in } });
        });
    }
}

fn append_assistant(live: &LiveAgent, chunk: String) {
    let existing = live.entries.with_untracked(|list| match list.last().map(|e| e.kind) {
        Some(EntryKind::Assistant { text, streaming }) => Some((text, streaming)),
        _ => None,
    });
    if let Some((text, streaming)) = existing {
        if !streaming.get_untracked() {
            streaming.set(true);
        }
        text.update(|s| s.push_str(&chunk));
    } else {
        finish_assistant(live);
        let (text, streaming) = live.owner.run(|| (signal(chunk), signal(true)));
        live.entries.update(|list| {
            list.push(ThreadEntry { key: next_key(), kind: EntryKind::Assistant { text, streaming } });
        });
    }
}

fn append_thought(live: &LiveAgent, chunk: String) {
    let existing = live.entries.with_untracked(|list| match list.last().map(|e| e.kind) {
        Some(EntryKind::Thought { text, streaming, .. }) => Some((text, streaming)),
        _ => None,
    });
    if let Some((text, streaming)) = existing {
        if !streaming.get_untracked() {
            streaming.set(true);
        }
        text.update(|s| s.push_str(&chunk));
    } else {
        finish_assistant(live);
        let (text, streaming) = live.owner.run(|| (signal(chunk), signal(true)));
        live.entries.update(|list| {
            list.push(ThreadEntry {
                key: next_key(),
                kind: EntryKind::Thought { text, streaming },
            });
        });
    }
}

fn apply_event(shell: Shell, id: u64, live: &LiveAgent, event: AcpEvent) {
    match event {
        AcpEvent::Ready { session_id, agent_name, model, modes } => {
            finish_assistant(live);
            settle_running_tools(live, ToolStatus::Completed);
            live.turn_had_ask_tool.set(false);
            *live.pending_ask_input.borrow_mut() = None;
            live.status.set(AgentStatus::Idle);
            live.model.set(model.clone());
            live.modes.set(modes.clone());
            live.agent_name.set(friendly_agent_name(agent_name.as_deref(), &live.harness));
            if !live.applied_default_mode.replace(true) {
                if let Some(m) = modes.as_ref() {
                    let configured = shell.settings.with_untracked(|s| crate::acp::default_mode_for(s, &live.harness));
                    if let Some(target) = configured {
                        let matched = m
                            .available
                            .iter()
                            .find(|opt| opt.id == target)
                            .or_else(|| {
                                m.available.iter().find(|opt| {
                                    opt.id.eq_ignore_ascii_case(&target) || opt.name.eq_ignore_ascii_case(&target)
                                })
                            });
                        if let Some(opt) = matched {
                            if opt.id != m.current_id {
                                set_mode(live, &opt.id);
                            }
                        }
                    }
                }
            }
            let replayed_prompt = live.entries.with_untracked(|list| {
                list.iter().rev().find_map(|e| match e.kind {
                    EntryKind::User { text, .. } => text.with_untracked(|s| prompt_preview(s)),
                    _ => None,
                })
            });
            shell.update_agent(id, |a| {
                a.status = AgentStatus::Idle;
                a.session_id = Some(session_id);
                a.model = model;
                if let Some(name) = agent_name.filter(|n| !n.is_empty()) {
                    a.label = name;
                }
                if a.prompt.is_none() {
                    a.prompt = replayed_prompt;
                }
            });
            if !live.client.as_ref().is_some_and(|c| c.is_daemon()) {
                dispatch_next_queued(shell, id, live);
            }
        }
        AcpEvent::Title(title) => {
            shell.update_agent(id, |a| a.label = title);
        }
        AcpEvent::Model(m) => {
            live.model.set(Some(m.clone()));
            shell.update_agent(id, |a| a.model = Some(m));
        }
        AcpEvent::Modes(m) => {
            live.modes.set(Some(m));
        }
        AcpEvent::CurrentMode(mode_id) => {
            live.modes.update(|cur| {
                if let Some(m) = cur.as_mut() {
                    m.current_id = mode_id;
                }
            });
        }
        AcpEvent::AvailableCommands(cmds) => {
            live.commands.set(cmds);
        }
        AcpEvent::Usage(next) => {
            live.usage.update(|cur| {
                let prev_size = cur.and_then(|u| u.size);
                *cur = Some(ContextUsage {
                    used: next.used,
                    size: next.size.or(prev_size),
                });
            });
        }
        AcpEvent::UserChunk(chunk) => append_user(live, chunk),
        AcpEvent::TextChunk(chunk) => append_assistant(live, chunk),
        AcpEvent::ThoughtChunk(chunk) => append_thought(live, chunk),
        AcpEvent::ToolCall(tc) => {
            record_ask_tool_call(live, tc.name.as_deref(), &tc.title, tc.raw_input.as_ref());
            let existing = live.tool_calls.borrow().get(&tc.id).copied();
            if let Some(tool) = existing {
                tool.title.set(tc.title);
                if tc.name.is_some() {
                    tool.name.set(tc.name);
                }
                if tc.kind.is_some() {
                    tool.kind.set(tc.kind);
                }
                update_tool_status(tool, tc.status);
                if !tc.output.is_empty() {
                    tool.output.set(tc.output);
                }
                if tc.raw_input.is_some() {
                    tool.raw_input.set(tc.raw_input);
                }
            } else {
                let tool = live.owner.run(|| ToolSignals {
                    key: next_key(),
                    title: signal(tc.title),
                    name: signal(tc.name),
                    kind: signal(tc.kind),
                    status: signal(tc.status),
                    output: signal(tc.output),
                    raw_input: signal(tc.raw_input),
                    animate_in: signal(None),
                });
                live.tool_calls.borrow_mut().insert(tc.id, tool);
                reveal_tool(live, tool, None);
            }
        }
        AcpEvent::ToolCallUpdate(patch) => {
            if let Some(tool) = live.tool_calls.borrow().get(&patch.id).copied() {
                if let Some(t) = patch.title {
                    tool.title.set(t);
                }
                if patch.name.is_some() {
                    tool.name.set(patch.name);
                }
                if patch.kind.is_some() {
                    tool.kind.set(patch.kind);
                }
                if let Some(s) = patch.status {
                    update_tool_status(tool, s);
                }
                if let Some(out) = patch.output {
                    tool.output.set(out);
                }
                let name = tool.name.get_untracked();
                let title = tool.title.get_untracked();
                record_ask_tool_call(live, name.as_deref(), &title, patch.raw_input.as_ref());
                if patch.raw_input.is_some() {
                    tool.raw_input.set(patch.raw_input);
                }
            }
        }
        AcpEvent::PermissionRequest(mut req) => {
            if let Some(tool) = req
                .tool_call_id
                .as_deref()
                .and_then(|tc_id| live.tool_calls.borrow().get(tc_id).copied())
            {
                if req.name.is_none() {
                    req.name = tool.name.get_untracked();
                }
                if req.kind.is_none() {
                    req.kind = tool.kind.get_untracked();
                }
                if req.title == "Permission requested" {
                    let t = tool.title.get_untracked();
                    if !t.is_empty() {
                        req.title = t;
                    }
                }
                if req.raw_input.is_some() && tool.raw_input.with_untracked(Option::is_none) {
                    tool.raw_input.set(req.raw_input.clone());
                } else if req.raw_input.is_none() {
                    req.raw_input = tool.raw_input.get_untracked();
                }
            }
            live.permission.set(Some(req));
            live.status.set(AgentStatus::Permission);
            shell.update_agent(id, |a| a.status = AgentStatus::Permission);
        }
        AcpEvent::ElicitationRequest(req) => {
            if let Some(prompt) = QuestionPrompt::from_elicitation(req) {
                live.question.set(Some(prompt));
                live.status.set(AgentStatus::Permission);
                shell.update_agent(id, |a| a.status = AgentStatus::Permission);
            }
        }
        AcpEvent::TurnDone { stop_reason, error } => {
            apply_turn_done(shell, id, live, stop_reason, error);
        }
        AcpEvent::QueuedPromptDispatched { queued_id, text, attachments } => {
            live.queued_prompts.update(|q| q.retain(|item| item.id != queued_id));
            live.error.set(None);
            live.question.set(None);
            live.turn_had_ask_tool.set(false);
            *live.pending_ask_input.borrow_mut() = None;
            live.follow_tail.set(true);
            finish_assistant(live);
            let preview = prompt_preview(&text);
            let parsed_attachments = deserialize_attachments(attachments);
            let (body, attached, animate_in) = live.owner.run(|| {
                (
                    signal(text),
                    signal(parsed_attachments),
                    signal(Some(nsh_core::time::unix_ms())),
                )
            });
            live.entries.update(|list| {
                list.push(ThreadEntry {
                    key: next_key(),
                    kind: EntryKind::User { text: body, attachments: attached, animate_in },
                });
            });
            live.status.set(AgentStatus::Running);
            shell.update_agent(id, |a| {
                a.status = AgentStatus::Running;
                if preview.is_some() {
                    a.prompt = preview;
                }
            });
        }
        AcpEvent::Error(msg) => {
            live.error.set(Some(msg));
        }
        AcpEvent::Exited { code, stderr } => {
            let was_starting = live.status.get_untracked() == AgentStatus::Starting;
            finish_assistant(live);
            settle_running_tools(live, ToolStatus::Failed);
            live.permission.set(None);
            live.question.set(None);
            live.status.set(AgentStatus::Exited);
            shell.update_agent(id, |a| a.status = AgentStatus::Exited);
            let detail = stderr.trim();
            if !detail.is_empty() {
                live.error.set(Some(format!("Process exited ({}) — {detail}", exit_label(code))));
            } else if code.is_some_and(|c| c != 0) {
                live.error.set(Some(format!("Process exited with status {}", exit_label(code))));
            } else if was_starting {
                live.error.set(Some("Process exited before starting a session".into()));
            }
        }
    }
}

fn exit_label(code: Option<i32>) -> String {
    code.map_or_else(|| "signal".to_owned(), |c| c.to_string())
}

fn send_draft(shell: Shell, id: u64, live: &LiveAgent) {
    let status = live.status.get_untracked();
    if status == AgentStatus::Permission {
        let trimmed = live.draft.get_untracked();
        if let Some(req) = live.permission.get_untracked() {
            if let Ok(idx) = trimmed.trim().parse::<usize>() {
                if let Some(opt) = idx.checked_sub(1).and_then(|i| req.options.get(i)) {
                    live.draft.set(String::new());
                    answer_permission(shell, id, live, Some(&opt.option_id));
                    return;
                }
            }
        }
    }
    if status == AgentStatus::Exited {
        return;
    }
    let text = live.draft.get_untracked();
    let attachments = live.attachments.get_untracked();
    if text.trim().is_empty() && attachments.is_empty() {
        return;
    }
    live.draft.set(String::new());
    live.attachments.set(Vec::new());
    live.next_image_num.set(1);
    let direct_send = status == AgentStatus::Idle;
    live.submit_pulse.update(|(n, direct)| {
        *n = n.wrapping_add(1);
        *direct = direct_send;
    });
    if direct_send {
        let _ = send_prompt_with_attachments(shell, id, &text, attachments);
    } else {
        enqueue_prompt(live, text, attachments);
    }
}

fn cancel_turn(shell: Shell, id: u64, live: &LiveAgent) {
    settle_running_tools(live, ToolStatus::Cancelled);
    if let Some(client) = live.client.as_ref() {
        if let Some(req) = live.permission.get_untracked() {
            client.respond_permission(req.request_id, None);
            live.permission.set(None);
        }
        if let Some(q) = live.question.get_untracked() {
            if let QuestionSource::Elicitation { request_id } = q.source {
                client.respond_elicitation(request_id, "cancel", None);
            }
            live.question.set(None);
        }
        client.cancel();
        if live.status.get_untracked() == AgentStatus::Permission {
            live.status.set(AgentStatus::Running);
            shell.update_agent(id, |a| a.status = AgentStatus::Running);
        }
    }
}

fn answer_permission(shell: Shell, id: u64, live: &LiveAgent, option_id: Option<&str>) {
    let Some(req) = live.permission.get_untracked() else {
        return;
    };
    live.permission.set(None);
    if let Some(client) = live.client.as_ref() {
        client.respond_permission(req.request_id, option_id);
    }
    live.status.set(AgentStatus::Running);
    shell.update_agent(id, |a| a.status = AgentStatus::Running);
}

fn is_ask_tool(name: Option<&str>, title: &str) -> bool {
    let matches_key = |s: &str| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "ask" | "ask_user" | "ask_question" | "askuserquestion" | "ask_user_question"
        )
    };
    name.is_some_and(matches_key) || matches_key(title)
}

fn record_ask_tool_call(live: &LiveAgent, name: Option<&str>, title: &str, raw_input: Option<&serde_json::Value>) {
    if !is_ask_tool(name, title) {
        return;
    }
    live.turn_had_ask_tool.set(true);
    if let Some(raw) = raw_input {
        *live.pending_ask_input.borrow_mut() = Some(raw.clone());
    }
}

fn extract_turn_questions(
    live: &LiveAgent,
    raw_input: Option<&serde_json::Value>,
    had_ask_tool: bool,
) -> Option<Vec<QuestionItem>> {
    if let Some(raw) = raw_input {
        if let Some(qs) = parse_questions_from_raw_input(raw) {
            return Some(qs);
        }
    }
    let last_assistant = live.entries.with_untracked(|list| {
        list.iter().rev().find_map(|e| match e.kind {
            EntryKind::Assistant { text, .. } => Some(text.get_untracked()),
            EntryKind::User { .. } => None,
            _ => None,
        })
    })?;
    // Make sure the last assistant message came after the last user message.
    let assistant_after_user = live.entries.with_untracked(|list| {
        let last_user_idx = list.iter().rposition(|e| matches!(e.kind, EntryKind::User { .. }));
        let last_asst_idx = list.iter().rposition(|e| matches!(e.kind, EntryKind::Assistant { .. }));
        match (last_asst_idx, last_user_idx) {
            (Some(a), Some(u)) => a > u,
            (Some(_), None) => true,
            _ => false,
        }
    });
    if !assistant_after_user {
        return None;
    }
    parse_questions_from_markdown(&last_assistant, had_ask_tool)
}

fn parse_raw_option(v: &serde_json::Value) -> Option<QuestionChoice> {
    if let Some(s) = v.as_str() {
        let label = s.trim();
        if label.is_empty() {
            return None;
        }
        return Some(QuestionChoice { value: label.to_owned(), label: label.to_owned(), description: None });
    }
    let obj = v.as_object()?;
    let label = obj
        .get("label")
        .or_else(|| obj.get("title"))
        .or_else(|| obj.get("name"))
        .or_else(|| obj.get("text"))
        .or_else(|| obj.get("value"))
        .and_then(serde_json::Value::as_str)?
        .trim();
    if label.is_empty() {
        return None;
    }
    let value = obj
        .get("value")
        .or_else(|| obj.get("id"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(label)
        .to_owned();
    let description = obj
        .get("description")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(QuestionChoice { value, label: label.to_owned(), description })
}

fn parse_raw_question_obj(idx: usize, obj: &serde_json::Map<String, serde_json::Value>) -> Option<QuestionItem> {
    let prompt = obj
        .get("question")
        .or_else(|| obj.get("prompt"))
        .or_else(|| obj.get("title"))
        .or_else(|| obj.get("text"))
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let multi_select = obj
        .get("is_multi_select")
        .or_else(|| obj.get("multiSelect"))
        .or_else(|| obj.get("multi_select"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let options: Vec<QuestionChoice> = obj
        .get("options")
        .or_else(|| obj.get("choices"))
        .and_then(serde_json::Value::as_array)?
        .iter()
        .filter_map(parse_raw_option)
        .collect();
    if options.len() < 2 {
        return None;
    }
    Some(QuestionItem {
        key: format!("q_{idx}"),
        prompt,
        multi_select,
        is_boolean: false,
        required: true,
        options,
    })
}

fn parse_questions_from_raw_input(raw: &serde_json::Value) -> Option<Vec<QuestionItem>> {
    let obj = raw.as_object()?;
    if let Some(arr) = obj.get("questions").and_then(serde_json::Value::as_array) {
        let qs: Vec<QuestionItem> = arr
            .iter()
            .enumerate()
            .filter_map(|(i, item)| item.as_object().and_then(|o| parse_raw_question_obj(i, o)))
            .collect();
        return (!qs.is_empty()).then_some(qs);
    }
    parse_raw_question_obj(0, obj).map(|q| vec![q])
}

/// Parses `[1] ...` / `- [1] ...` / `• [1] ...` (and `1. ...` when `allow_numbered`)
/// option lines from assistant Markdown text into structured questions.
fn parse_markdown_option_line(line: &str, allow_numbered: bool) -> Option<(usize, String)> {
    let trimmed = line.trim_start();
    // Optional bullet marker before `[N]`: `- `, `* `, `+ `, `• `.
    let after_bullet = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("+ "))
        .or_else(|| trimmed.strip_prefix("• "))
        .map(str::trim_start)
        .unwrap_or(trimmed);

    if let Some(rest) = after_bullet.strip_prefix('[') {
        if let Some((num_str, tail)) = rest.split_once(']') {
            if !num_str.is_empty() && num_str.bytes().all(|b| b.is_ascii_digit()) {
                if let Ok(n) = num_str.parse::<usize>() {
                    if n >= 1 {
                        let label = tail.trim_start_matches([' ', '\t', '.', ':', '-', '–', '—']).trim();
                        if !label.is_empty() {
                            return Some((n, label.to_owned()));
                        }
                    }
                }
            }
        }
    }

    if allow_numbered {
        let digits: usize = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
        if digits > 0 {
            let rest = &trimmed[digits..];
            if let Some(tail) = rest.strip_prefix(". ").or_else(|| rest.strip_prefix(") ")) {
                if let Ok(n) = trimmed[..digits].parse::<usize>() {
                    let label = tail.trim();
                    if n >= 1 && !label.is_empty() {
                        return Some((n, label.to_owned()));
                    }
                }
            }
        }
    }

    None
}

fn clean_question_heading(line: &str) -> String {
    let mut s = line.trim();
    // Strip markdown heading prefixes (#, ##, ###) and optional numbering like "1. " or "Q1: ".
    while let Some(rest) = s.strip_prefix('#') {
        s = rest.trim_start();
    }
    if let Some(stripped) = s.strip_prefix("**").and_then(|t| t.strip_suffix("**")) {
        s = stripped.trim();
    }
    s.to_owned()
}

fn parse_questions_from_markdown(text: &str, allow_numbered: bool) -> Option<Vec<QuestionItem>> {
    let mut in_fence = false;
    let mut questions: Vec<QuestionItem> = Vec::new();
    let mut pending_prompt: Option<String> = None;

    struct ActiveRun {
        prompt: String,
        options: Vec<String>,
        expected_next: usize,
    }
    let mut active: Option<ActiveRun> = None;

    let flush_run = |active: &mut Option<ActiveRun>, questions: &mut Vec<QuestionItem>| {
        if let Some(run) = active.take() {
            if run.options.len() >= 2 {
                let lower_prompt = run.prompt.to_ascii_lowercase();
                let multi_select = lower_prompt.contains("select all")
                    || lower_prompt.contains("multi-select")
                    || lower_prompt.contains("multiple choices")
                    || lower_prompt.contains("pick any");
                let idx = questions.len();
                let options = run
                    .options
                    .into_iter()
                    .map(|label| QuestionChoice { value: label.clone(), label, description: None })
                    .collect();
                questions.push(QuestionItem {
                    key: format!("q_{idx}"),
                    prompt: run.prompt,
                    multi_select,
                    is_boolean: false,
                    required: true,
                    options,
                });
            }
        }
    };

    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            flush_run(&mut active, &mut questions);
            pending_prompt = None;
            continue;
        }
        if in_fence {
            continue;
        }
        if trimmed.is_empty() {
            flush_run(&mut active, &mut questions);
            continue;
        }

        if let Some((num, label)) = parse_markdown_option_line(raw_line, allow_numbered) {
            if let Some(run) = active.as_mut() {
                if num == run.expected_next {
                    run.options.push(label);
                    run.expected_next += 1;
                    continue;
                }
                flush_run(&mut active, &mut questions);
            }
            if num == 1 {
                active = Some(ActiveRun {
                    prompt: pending_prompt.take().unwrap_or_default(),
                    options: vec![label],
                    expected_next: 2,
                });
                continue;
            }
        }

        // Wrapped continuation line indented under the previous option.
        if let Some(run) = active.as_mut() {
            let indented = raw_line.starts_with("  ") || raw_line.starts_with('\t');
            let is_bullet = trimmed.starts_with("- ") || trimmed.starts_with("* ") || trimmed.starts_with("• ");
            if indented && !is_bullet {
                if let Some(last) = run.options.last_mut() {
                    last.push(' ');
                    last.push_str(trimmed);
                }
                continue;
            }
            flush_run(&mut active, &mut questions);
        }

        let cleaned = clean_question_heading(trimmed);
        if !cleaned.is_empty() {
            pending_prompt = Some(cleaned);
        }
    }
    flush_run(&mut active, &mut questions);

    (!questions.is_empty()).then_some(questions)
}

fn move_question_cursor(live: &LiveAgent, delta: isize) {
    live.question.update(|q| {
        if let Some(prompt) = q.as_mut() {
            prompt.move_cursor(delta);
        }
    });
}

fn set_question_cursor(live: &LiveAgent, flat: usize) {
    live.question.update(|q| {
        if let Some(prompt) = q.as_mut() {
            if flat < prompt.row_count() {
                prompt.cursor = flat;
            }
        }
    });
}

fn toggle_question_cursor(live: &LiveAgent) {
    live.question.update(|q| {
        if let Some(prompt) = q.as_mut() {
            prompt.toggle_cursor();
        }
    });
}

fn activate_question_cursor(shell: Shell, id: u64, live: &LiveAgent) {
    let mut ready_to_submit = false;
    live.question.update(|q| {
        if let Some(prompt) = q.as_mut() {
            ready_to_submit = prompt.activate_cursor();
        }
    });
    if ready_to_submit {
        submit_question_prompt(shell, id, live);
    }
}

fn activate_question_option(shell: Shell, id: u64, live: &LiveAgent, q_idx: usize, opt_idx: usize) {
    let mut ready_to_submit = false;
    live.question.update(|q| {
        if let Some(prompt) = q.as_mut() {
            ready_to_submit = prompt.activate_option(q_idx, opt_idx);
        }
    });
    if ready_to_submit {
        submit_question_prompt(shell, id, live);
    }
}

fn submit_question_prompt(shell: Shell, id: u64, live: &LiveAgent) {
    let Some(prompt) = live.question.get_untracked() else {
        return;
    };
    live.question.set(None);
    live.turn_had_ask_tool.set(false);
    *live.pending_ask_input.borrow_mut() = None;
    match prompt.source {
        QuestionSource::Elicitation { ref request_id } => {
            let content = prompt.build_elicitation_content();
            if let Some(client) = live.client.as_ref() {
                client.respond_elicitation(request_id.clone(), "accept", Some(content));
            }
            live.status.set(AgentStatus::Running);
            shell.update_agent(id, |a| a.status = AgentStatus::Running);
        }
        QuestionSource::ReplyPrompt => {
            let reply = prompt.format_reply_text();
            if !reply.trim().is_empty() {
                let _ = send_prompt_with_attachments(shell, id, &reply, Vec::new());
            }
        }
    }
}

fn dismiss_question(shell: Shell, id: u64, live: &LiveAgent) {
    let Some(prompt) = live.question.get_untracked() else {
        return;
    };
    live.last_question_dismiss_ms.set(nsh_core::time::unix_ms());
    live.question.set(None);
    if let QuestionSource::Elicitation { request_id } = prompt.source {
        live.turn_had_ask_tool.set(false);
        *live.pending_ask_input.borrow_mut() = None;
        if let Some(client) = live.client.as_ref() {
            client.respond_elicitation(request_id, "cancel", None);
        }
        if live.status.get_untracked() == AgentStatus::Permission {
            live.status.set(AgentStatus::Running);
            shell.update_agent(id, |a| a.status = AgentStatus::Running);
        }
    }
}

fn set_mode(live: &LiveAgent, mode_id: &str) {
    let Some(client) = live.client.as_ref() else {
        return;
    };
    match client.set_mode(mode_id) {
        Ok(()) => live.error.set(None),
        Err(e) => live.error.set(Some(e)),
    }
}

fn mode_tone(mode_id: &str) -> Rgba {
    match mode_id {
        "auto" => success(),
        "accept-edits" | "accept_edits" => rgb(0x38bdf8),
        "plan" => warning(),
        _ => muted(),
    }
}

fn friendly_agent_name(reported: Option<&str>, harness: &str) -> String {
    let h = harness.trim().to_lowercase();
    let r_raw = reported.map(str::trim).filter(|s| !s.is_empty());
    let r_lower = r_raw.map(str::to_lowercase);

    let matches_any = |needles: &[&str]| {
        needles.iter().any(|&n| h == n || r_lower.as_deref() == Some(n))
    };
    if matches_any(&["agy", "antigravity"]) || r_lower.as_deref().is_some_and(|r| r.contains("antigravity")) {
        return "Antigravity".into();
    }
    if matches_any(&["omp", "oh-my-pi", "oh my pi"]) {
        return "Oh My Pi".into();
    }
    if matches_any(&["claude", "claude-code", "claude-code-acp"])
        || r_lower.as_deref().is_some_and(|r| r.contains("claude"))
    {
        return "Claude".into();
    }
    if matches_any(&["codex", "codex-acp"]) || r_lower.as_deref().is_some_and(|r| r.contains("codex")) {
        return "Codex".into();
    }
    if matches_any(&["opencode", "open-code"]) {
        return "OpenCode".into();
    }
    if matches_any(&["gemini", "gemini-cli"]) {
        return "Gemini".into();
    }
    if matches_any(&["goose"]) {
        return "Goose".into();
    }
    if matches_any(&["rho"]) {
        return "Rho".into();
    }

    if let Some(raw) = r_raw {
        let cleaned = strip_agent_suffix(raw);
        if !cleaned.is_empty() {
            return cleaned.to_owned();
        }
    }
    let cleaned = strip_agent_suffix(harness.trim());
    let base = if cleaned.is_empty() { harness.trim() } else { cleaned };
    if base.chars().all(|c| !c.is_uppercase()) {
        let mut chars = base.chars();
        if let Some(first) = chars.next() {
            return format!("{}{}", first.to_uppercase(), chars.as_str());
        }
    }
    base.to_owned()
}

fn strip_agent_suffix(s: &str) -> &str {
    let mut cur = s.trim();
    loop {
        let lower = cur.to_lowercase();
        let next = [" acp server", " acp", "-acp", "_acp", " cli", " server"]
            .iter()
            .find_map(|suf| lower.ends_with(suf).then(|| cur[..cur.len() - suf.len()].trim_end()));
        match next {
            Some(trimmed) if !trimmed.is_empty() => cur = trimmed,
            _ => return cur,
        }
    }
}

/// Pill chip matching `src/hub/palette/cards.rs::chip`.
fn chip(icon: impl IntoReactive<SharedString>, label: impl IntoReactive<SharedString>, tone: impl Fn() -> Rgba + Copy + 'static) -> View {
    view()
        .flex_row()
        .items_center()
        .gap_1()
        .min_w(px(0.0))
        .rounded_full()
        .px_2()
        .py(px(2.0))
        .bg(rgba(0xffffff24))
        .child(text(icon).flex_shrink(0.0).text_size(px(10.0)).text_color(tone))
        .child(
            text(label)
                .min_w(px(0.0))
                .number_of_lines(1)
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(tone),
        )
}

/// Returns `(from_hex, to_hex, text_hex)` for the composer's agent pill gradient,
/// matching well-known harnesses and deterministically picking a cohesive pair for
/// any other ACP agent name.
fn agent_chip_palette(name: &str) -> (u32, u32, u32) {
    match name.trim().to_lowercase().as_str() {
        "antigravity" => (0x3b82f6, 0x8b5cf6, 0xe0e7ff),
        "oh my pi" => (0xf59e0b, 0xea580c, 0xfef3c7),
        "claude" => (0xd97757, 0xb45309, 0xffedd5),
        "codex" => (0x10b981, 0x0d9488, 0xd1fae5),
        "gemini" => (0x38bdf8, 0xa855f7, 0xe0f2fe),
        "opencode" => (0x06b6d4, 0x3b82f6, 0xcffafe),
        "goose" => (0xf43f5e, 0x9333ea, 0xffe4e6),
        "rho" => (0x8b5cf6, 0xd946ef, 0xf3e8ff),
        other => {
            const FALLBACKS: &[(u32, u32, u32)] = &[
                (0x38bdf8, 0x6366f1, 0xe0f2fe),
                (0x14b8a6, 0x22c55e, 0xccfbf1),
                (0xf59e0b, 0xf43f5e, 0xfef3c7),
                (0xa855f7, 0xec4899, 0xf3e8ff),
                (0x0ea5e9, 0x10b981, 0xe0f2fe),
                (0xf97316, 0xeab308, 0xffedd5),
            ];
            let hash = other.bytes().fold(5381_usize, |h, b| h.wrapping_mul(33).wrapping_add(b as usize));
            FALLBACKS[hash % FALLBACKS.len()]
        }
    }
}

/// Dynamic gradient pill chip for the active ACP harness.
fn agent_chip(agent_name: Signal<String>) -> View {
    view()
        .flex_row()
        .items_center()
        .min_w(px(0.0))
        .rounded_full()
        .px(px(9.0))
        .py(px(4.0))
        .bg_linear_to_br()
        .gradient_from(move || Hsla::from(rgb(agent_chip_palette(&agent_name.get()).0)).opacity(0.36))
        .gradient_to(move || Hsla::from(rgb(agent_chip_palette(&agent_name.get()).1)).opacity(0.16))
        .child(
            text(move || SharedString::from(agent_name.get()))
                .min_w(px(0.0))
                .number_of_lines(1)
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || Hsla::from(rgb(agent_chip_palette(&agent_name.get()).2))),
        )
}

/// Condenses a user prompt into a single-line snippet for the workspace strip chip.
fn prompt_preview(raw: &str) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    const MAX_CHARS: usize = 80;
    if collapsed.chars().count() <= MAX_CHARS {
        Some(collapsed)
    } else {
        let mut out: String = collapsed.chars().take(MAX_CHARS - 1).collect();
        out.push('…');
        Some(out)
    }
}

/// Fallback context window size inferred from a reported model name when an ACP
/// harness emits token usage without an explicit `size` / `contextWindow`.
fn inferred_context_window(model: &str) -> Option<u64> {
    let m = model.trim().to_lowercase();
    if m.is_empty() {
        return None;
    }
    if m.contains("1m") || m.contains("gemini") || m.contains("gpt-4.1") {
        return Some(1_000_000);
    }
    if m.contains("gpt-5") || m.contains("codex") {
        return Some(400_000);
    }
    if m.contains("claude")
        || m.contains("sonnet")
        || m.contains("opus")
        || m.contains("haiku")
        || m.contains("gpt-4o")
        || m.contains("o1")
        || m.contains("o3")
        || m.contains("o4")
    {
        return Some(200_000);
    }
    None
}

fn resolve_context_usage(usage: Option<ContextUsage>, model: Option<&str>) -> (u64, Option<u64>, f64) {
    let used = usage.map_or(0, |u| u.used);
    let size = usage.and_then(|u| u.size).or_else(|| model.and_then(inferred_context_window));
    let pct = match size {
        Some(cap) if cap > 0 => (used as f64 / cap as f64).clamp(0.0, 1.0),
        _ => 0.0,
    };
    (used, size, pct)
}

fn format_tokens(n: u64) -> String {
    if n >= 1_000_000 {
        let m = n as f64 / 1_000_000.0;
        let s = format!("{m:.1}");
        format!("{}M", s.trim_end_matches(".0"))
    } else if n >= 100_000 {
        format!("{}k", (n + 500) / 1_000)
    } else if n >= 1_000 {
        let k = n as f64 / 1_000.0;
        let s = format!("{k:.1}");
        format!("{}k", s.trim_end_matches(".0"))
    } else {
        n.to_string()
    }
}

fn format_context_chip_label(used: u64, size: Option<u64>, pct: f64) -> String {
    if size.is_some() {
        format!("{}%", (pct * 100.0).round() as u32)
    } else if used > 0 {
        format_tokens(used)
    } else {
        "0%".to_owned()
    }
}

fn format_context_tooltip(used: u64, size: Option<u64>, pct: f64) -> String {
    match size {
        Some(cap) => format!(
            "Context: {} / {} tokens ({}%)",
            format_tokens(used),
            format_tokens(cap),
            (pct * 100.0).round() as u32
        ),
        None if used > 0 => format!("Context: {} tokens used", format_tokens(used)),
        None => "Context usage: 0%".to_owned(),
    }
}

fn context_usage_tone(used: u64, size: Option<u64>, pct: f64) -> Rgba {
    if used == 0 {
        muted()
    } else if size.is_none() {
        muted()
    } else if pct >= 0.85 {
        error_tone()
    } else if pct >= 0.65 {
        warning()
    } else {
        success()
    }
}

/// Compact pill chip in the ACP composer displaying a mini context usage
/// progress bar and percentage (with exact token counts on hover).
fn context_usage_chip(usage: Signal<Option<ContextUsage>>, model: Signal<Option<String>>) -> impl IntoElement {
    const TRACK_W: f32 = 36.0;
    let resolved = move || {
        let u = usage.get();
        let m = model.get();
        resolve_context_usage(u, m.as_deref())
    };
    let bar_tone = move || {
        let (used, size, pct) = resolved();
        context_usage_tone(used, size, pct)
    };
    let label_tone = move || {
        let (used, size, pct) = resolved();
        if used == 0 || size.is_none() || pct < 0.65 {
            muted()
        } else {
            context_usage_tone(used, size, pct)
        }
    };
    let fill_w = move || {
        let (used, size, pct) = resolved();
        if used == 0 {
            0.0
        } else if size.is_some() {
            (pct as f32 * TRACK_W).clamp(2.0, TRACK_W)
        } else {
            4.0
        }
    };
    let label = move || {
        let (used, size, pct) = resolved();
        SharedString::from(format_context_chip_label(used, size, pct))
    };
    let tip = move || {
        let (used, size, pct) = resolved();
        SharedString::from(format_context_tooltip(used, size, pct))
    };

    view()
        .flex_row()
        .items_center()
        .gap(px(5.0))
        .flex_shrink_0()
        .rounded_full()
        .px_2()
        .py(px(4.0))
        .bg(rgba(0xffffff24))
        .tooltip(
            view()
                .px_2()
                .py_1()
                .rounded(px(4.0))
                .border_1()
                .border_color(move || Hsla::from(rgb(theme::current().vars.border)))
                .bg(move || Hsla::from(rgb(theme::current().vars.bg_widget)))
                .child(
                    text(tip)
                        .text_size(px(11.0))
                        .text_color(move || Hsla::from(rgb(theme::current().vars.fg))),
                )
                .into_element(),
        )
        .child(
            view()
                .w(px(TRACK_W))
                .h(px(4.0))
                .flex_shrink_0()
                .rounded_full()
                .overflow_hidden()
                .bg(rgba(0xffffff24))
                .child(
                    view()
                        .h_full()
                        .w(move || px(fill_w()))
                        .rounded_full()
                        .bg(bar_tone),
                ),
        )
        .child(
            text(label)
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .tabular_nums()
                .text_color(label_tone),
        )
}

/// Full-bleed GPU dot-wave loader rendered behind the ACP session while starting.
///
/// Uses a point-space dot lattice driven by interfering Gerstner-style swells
/// plus an upward ripple from the composer area. Both `uniforms.intensity`
/// (wave energy 0..1) and `uniforms.phase` (integrated wave clock in
/// centi-seconds) animate natively so the waves accelerate smoothly on start
/// and physically coast, flatten, cool in color, and dissolve on cooldown.
const DOT_WAVE_WGSL: &str = r#"
struct Uniforms {
    fg: vec4f,
    accent: vec4f,
    info: vec4f,
    intensity: f32,
    phase: f32,
}

fn dot_wave_field(pos: vec2f, t: f32, origin: vec2f) -> vec4f {
    // Primary diagonal ocean swell (bottom-left -> top-right)
    let p1 = dot(pos, vec2f(0.88, -0.47)) * 0.024 - t * 2.4;
    let s1 = sin(p1);
    let c1 = cos(p1);

    // Secondary cross-swell creating organic interference crests
    let p2 = dot(pos, vec2f(0.38, 0.92)) * 0.019 - t * 1.65 + 1.2;
    let s2 = sin(p2);

    // Upward radial ripple originating near the bottom-center composer
    let p3 = length(pos - origin) * 0.027 - t * 2.9;
    let s3 = sin(p3);

    // Combined wave height in [-1, 1], plus orbital horizontal phase and tint phase
    let raw = 0.50 * s1 + 0.30 * s2 + 0.20 * s3;
    return vec4f(raw, c1, s2, s3);
}

fn shade(uv: vec2f) -> vec4f {
    let amp = clamp(uniforms.intensity, 0.0, 1.0);
    if (amp <= 0.001) {
        return vec4f(0.0);
    }

    let size = max(nsh.size, vec2f(1.0));
    let half_size = size * 0.5;
    let rel = uv * size - half_size;
    let origin = vec2f(0.0, half_size.y * 0.78);
    let max_dist = max(length(size), 1.0);

    let spacing = 22.0;
    let base_cell = round(rel / spacing);
    let aa = 0.8 / max(nsh.scale, 1.0);
    let t = uniforms.phase * 0.01;

    var accum_rgb = vec3f(0.0);
    var accum_a = 0.0;

    // 3x3 neighborhood guarantees displaced dots and crest halos never clip at cell edges.
    for (var oy: i32 = -1; oy <= 1; oy = oy + 1) {
        for (var ox: i32 = -1; ox <= 1; ox = ox + 1) {
            let cell = base_cell + vec2f(f32(ox), f32(oy));
            let anchor = cell * spacing;

            // Staggered warm-up / cooldown radiating from the bottom-center composer.
            let dist_norm = clamp(length(anchor - origin) / max_dist, 0.0, 1.0);
            let e = smoothstep(dist_norm * 0.45, dist_norm * 0.45 + 0.55, amp);
            if (e <= 0.001) {
                continue;
            }

            let w = dot_wave_field(anchor, t, origin);
            let raw = w.x;
            let c1 = w.y;
            let s2 = w.z;

            // Normalized [0, 1] wave height and sharpened crest curve
            let h = clamp(raw * 0.5 + 0.5, 0.0, 1.0);
            let crest = h * h;

            // Multi-stage physical emergence & dissolve:
            // 1. Calm dot lattice fades in softly first (dissolves last),
            // 2. Wave lift & swelling scale quadratically,
            // 3. Theme heat & luminous crest halos bloom last (subside first).
            let motion_amp = e * e;
            let heat_amp = smoothstep(0.18, 0.90, e);
            let halo_amp = motion_amp * e;
            let vis_amp = smoothstep(0.0, 0.72, e) * smoothstep(0.0, 0.25, amp);

            // Gerstner-style orbital dot motion: crests lift up and drift along the swell
            let disp = vec2f(c1 * 1.5 + s2 * 0.6, -raw * 4.8) * motion_amp;
            let center = anchor + disp;
            let d = length(rel - center);

            // Dot radius swells smoothly from fine pinpoints as crests roll past
            let r = mix(0.35, mix(1.05, 2.65, crest * motion_amp), smoothstep(0.0, 0.65, e));

            // Crisp Retina-sharp anti-aliased dot core
            let core = 1.0 - smoothstep(r - aa, r + aa, d);

            // Soft luminous halo around elevated crest dots
            let glow_sigma = r * 1.7 + 0.4;
            let halo = exp(-(d * d) / (2.0 * glow_sigma * glow_sigma)) * crest * 0.16 * halo_amp;

            // Theme-native palette: neutral fg in troughs, cooling from info/accent on crests
            let tint = mix(uniforms.info.rgb, uniforms.accent.rgb, smoothstep(-0.65, 0.65, s2));
            let col = mix(uniforms.fg.rgb, tint, smoothstep(0.10, 0.80, crest) * heat_amp);

            let alpha = core * mix(0.06, 0.44, crest * e) * vis_amp + halo;
            accum_rgb = accum_rgb + col * alpha;
            accum_a = accum_a + alpha;
        }
    }

    let out_a = clamp(accum_a, 0.0, 1.0);
    if (out_a <= 0.0001) {
        return vec4f(0.0);
    }
    return vec4f(accum_rgb / max(accum_a, 0.0001), out_a);
}
"#;

/// Wave clock speed while cruising (centi-seconds per real second).
const WAVE_CRUISE_SPEED: f32 = 100.0;
/// Duration of smooth warm-up fade and acceleration from rest (ms).
const WAVE_WARMUP_MS: f32 = 1000.0;
/// Duration of full-swell wave cruise between warm-up and cooldown (ms).
const WAVE_HOLD_MS: f32 = 600.0;
/// Duration of smooth cooldown coast and dissolve back to stillness (ms).
const WAVE_COOLDOWN_MS: f32 = 1400.0;
/// Total duration of the `/r` load dot-wave animation (3 seconds).
const WAVE_TOTAL_MS: f32 = WAVE_WARMUP_MS + WAVE_HOLD_MS + WAVE_COOLDOWN_MS;
/// Post-mount beat before starting the animation clock so the view paints its
/// initial transparent frame before the wave emerges from zero.
const WAVE_START_DELAY_MS: u64 = 32;

static DOT_WAVE_SHADER: LazyLock<Option<Shader>> = LazyLock::new(|| match Shader::compile(DOT_WAVE_WGSL) {
    Ok(s) => Some(s),
    Err(err) => {
        eprintln!("rivet: failed to compile ACP dot-wave shader: {err}");
        None
    }
});

/// Returns true once when a newly loaded `/r` session mounts so the 3-second
/// dot-wave plays on load without replaying on later tab switches.
fn should_play_load_wave(status: AgentStatus, wave_played: &Cell<bool>, started_at_ms: f64, now_ms: f64) -> bool {
    if wave_played.get() {
        return false;
    }
    wave_played.set(true);
    if status == AgentStatus::Exited {
        return false;
    }
    status == AgentStatus::Starting || (now_ms - started_at_ms).max(0.0) < WAVE_TOTAL_MS as f64
}

/// Computes a C¹ velocity-continuous timing segment transitioning `phase`
/// linearly in speed from `v0` to `v1` (centi-seconds/sec) over `duration_ms`.
fn wave_phase_segment(v0: f32, v1: f32, duration_ms: f32) -> (f32, Easing) {
    let v_avg = 0.5 * (v0 + v1);
    let delta = v_avg * (duration_ms / 1000.0);
    let s0 = v0 / v_avg;
    let s1 = v1 / v_avg;
    let easing = Easing::Bezier(1.0 / 3.0, s0 / 3.0, 2.0 / 3.0, 1.0 - s1 / 3.0);
    (delta, easing)
}

/// Builds the synchronized 3-second load wave animation: smooth ease-in-out
/// intensity bloom, hold, and dissolve paired with C¹ continuous phase
/// acceleration, cruise, and deceleration back to rest.
fn build_load_wave_animation(intensity: &AnimatedValue, phase: &AnimatedValue) -> Animation {
    let (warm_delta, warm_easing) = wave_phase_segment(0.0, WAVE_CRUISE_SPEED, WAVE_WARMUP_MS);
    let hold_delta = WAVE_CRUISE_SPEED * (WAVE_HOLD_MS / 1000.0);
    let (cool_delta, cool_easing) = wave_phase_segment(WAVE_CRUISE_SPEED, 0.0, WAVE_COOLDOWN_MS);

    let intensity_track = Animation::sequence([
        Animation::timing(intensity, 1.0, Timing::new(WAVE_WARMUP_MS, Easing::EaseInOut)),
        Animation::delay(WAVE_HOLD_MS),
        Animation::timing(intensity, 0.0, Timing::new(WAVE_COOLDOWN_MS, Easing::EaseInOut)),
    ]);

    let phase_track = Animation::sequence([
        Animation::timing(phase, warm_delta, Timing::new(WAVE_WARMUP_MS, warm_easing)),
        Animation::timing(phase, warm_delta + hold_delta, Timing::new(WAVE_HOLD_MS, Easing::Linear)),
        Animation::timing(
            phase,
            warm_delta + hold_delta + cool_delta,
            Timing::new(WAVE_COOLDOWN_MS, cool_easing),
        ),
    ]);

    Animation::parallel([intensity_track, phase_track])
}

/// Root container for an ACP agent tab with the full-background dot-wave loader.
///
/// Both `intensity` and `phase` animate together via native display-link
/// drivers over [`WAVE_TOTAL_MS`] (3 seconds), emerging smoothly from zero on
/// load, cruising, coasting to rest, and dropping to 0% GPU/CPU once settled.
fn dot_wave_backdrop(play_on_mount: bool) -> ShaderView {
    let intensity = animated_value(0.0);
    let phase = animated_value(0.0);
    let wave_anim: Rc<RefCell<Option<Animation>>> = Rc::new(RefCell::new(None));
    let alive = Rc::new(Cell::new(true));

    {
        let wave_anim = wave_anim.clone();
        let alive = alive.clone();
        cleanup(move || {
            alive.set(false);
            if let Some(anim) = wave_anim.borrow_mut().take() {
                anim.stop();
            }
            intensity.stop();
            phase.stop();
        });
    }

    if play_on_mount {
        let wave_anim = wave_anim.clone();
        let alive = alive.clone();
        spawn(async move {
            // Wait a brief beat so the ShaderView mounts, lays out, and paints
            // its initial transparent frame before the animation clock starts.
            timer(Duration::from_millis(WAVE_START_DELAY_MS)).await;
            if !alive.get() {
                return;
            }
            let anim = build_load_wave_animation(&intensity, &phase);
            let end = anim.start();
            *wave_anim.borrow_mut() = Some(anim);
            if end.await && alive.get() {
                wave_anim.borrow_mut().take();
                intensity.set(0.0);
                phase.set(0.0);
            }
        });
    }

    let mut root = shader();
    if let Some(program) = DOT_WAVE_SHADER.as_ref() {
        root = root
            .source(program.clone())
            .uniform("fg", move || Hsla::from(rgb(theme::current().vars.fg)))
            .uniform("accent", move || Hsla::from(rgb(theme::current().vars.accent)))
            .uniform("info", move || Hsla::from(rgb(theme::current().vars.info)))
            .uniform("intensity", &intensity)
            .uniform("phase", &phase);
    }
    root
}

/// Spinning ring loader shown beneath the last chat entry while the ACP session
/// is starting or actively running a turn.
fn chat_spinner(status: Signal<AgentStatus>) -> impl IntoElement {
    when(
        move || matches!(status.get(), AgentStatus::Starting | AgentStatus::Running),
        move || {
            let angle = animated_value(0.0);
            let spin = Animation::timing(&angle, 360.0, Timing::new(850.0, Easing::Linear)).looped(None);
            let _ = spin.start();
            cleanup(move || spin.stop());
            view()
                .w_full()
                .flex_row()
                .items_center()
                .px_1()
                .py_1()
                .child(
                    view()
                        .w(px(16.0))
                        .h(px(16.0))
                        .flex_shrink(0.0)
                        .rounded_full()
                        .border_2()
                        .border_color(move || Hsla::from(rgb(theme::current().vars.fg)).opacity(0.16))
                        .border_t_color(move || Hsla::from(rgb(theme::current().vars.accent)))
                        .bind_rotate(&angle),
                )
        },
    )
}

/// The mounted view for Agent tab `id`.
pub fn agent_view(shell: Shell, id: u64) -> AnyElement {
    let Some(live) = SESSIONS.with(|s| s.borrow().get(&id).cloned()) else {
        return view()
            .flex_1()
            .items_center()
            .justify_center()
            .bg(move || Hsla::from(rgb(theme::current().xterm.background)))
            .child(text("Agent session ended").text_size(px(12.0)).text_color(muted()))
            .into_element();
    };
    provide_context(markdown_parts(shell));


    let scroll_ref = element_ref();
    let last_scroll_y = Rc::new(Cell::new(0.0_f32));
    let last_content_h = Rc::new(Cell::new(0.0_f32));
    let scroll_y = signal(0.0_f32);
    let user_bounds: Signal<HashMap<u64, (f32, f32)>> = signal(HashMap::new());
    let last_user = computed({
        let entries = live.entries;
        move || {
            entries.with(|list| {
                list.iter().rev().find_map(|e| match e.kind {
                    EntryKind::User { text, attachments, .. } => Some((e.key, text, attachments)),
                    _ => None,
                })
            })
        }
    });
    let sticky_prompt = computed(move || {
        let (key, text, attachments) = last_user.get()?;
        let (y, h) = user_bounds.with(|m| m.get(&key).copied())?;
        should_float_prompt(scroll_y.get(), y, h).then_some((key, text, attachments))
    });
    let follow_on_scroll = live.follow_tail.clone();
    let follow_on_content = live.follow_tail.clone();
    let status_on_content = live.status;

    let play_wave = should_play_load_wave(
        live.status.get_untracked(),
        &live.wave_played,
        live.started_at_ms,
        nsh_core::time::unix_ms(),
    );

    dot_wave_backdrop(play_wave)
        .flex_1()
        .min_h(px(0.0))
        .flex_col()
        .p_3()
        .bg(move || Hsla::from(rgb(theme::current().xterm.background)))
        .child(header(&live))
        .child(
            view()
                .relative()
                .flex_1()
                .min_h(px(0.0))
                .flex_col()
                .child(
                    scroll()
                        .element_ref(&scroll_ref)
                        .flex_1()
                        .min_h(px(0.0))
                        .on_scroll(move |ev: &ScrollEvent| {
                            let y = ev.offset.y.0;
                            let clamped = y.max(0.0);
                            if (scroll_y.get_untracked() - clamped).abs() >= 0.5 {
                                scroll_y.set(clamped);
                            }
                            let prev_y = last_scroll_y.replace(y);
                            let next = next_follow_tail(
                                follow_on_scroll.get(),
                                y,
                                prev_y,
                                ev.content_size.height.0,
                                ev.size.height.0,
                            );
                            follow_on_scroll.set(next);
                        })
                        .child(
                            view()
                                .w_full()
                                .max_w(px(720.0))
                                .self_center()
                                .px_4()
                                .pt_4()
                                .pb_4()
                                .gap_3()
                                .on_layout(move |b: &Bounds<Points>| {
                                    let h = b.size.height.0;
                                    let prev = last_content_h.replace(h);
                                    if h > prev + 0.5
                                        && follow_on_content.get()
                                        && (prev <= 0.5
                                            || matches!(
                                                status_on_content.get_untracked(),
                                                AgentStatus::Starting | AgentStatus::Running | AgentStatus::Permission
                                            ))
                                    {
                                        scroll_ref.scroll_to_end(false);
                                    }
                                })
                                .child(each(
                                    {
                                        let entries = live.entries;
                                        move || entries.get()
                                    },
                                    |e| e.key,
                                    {
                                        let cwd = live.cwd.clone();
                                        move |entry, _| entry_row(shell, cwd.clone(), entry.get_untracked(), user_bounds, sticky_prompt)
                                    },
                                ))
                                .child(chat_spinner(live.status)),
                        ),
                )
                .child(sticky_prompt_overlay(
                    shell,
                    sticky_prompt,
                    user_bounds,
                    scroll_ref,
                    live.follow_tail.clone(),
                )),
        )
        .child(
            view()
                .w_full()
                .max_w(px(720.0))
                .self_center()
                .mt_1()
                .gap_2()
                .child(permission_bar(shell, id, live.clone()))
                .child(question_bar(shell, id, live.clone()))
                .child(error_bar(live.error))
                .child(queued_prompt_bar(shell, id, live.clone()))
                .child(composer(shell, id, live)),
        )
        .into_element()
}

const TAIL_SLOP: f32 = 24.0;

fn next_follow_tail(follow: bool, y: f32, prev_y: f32, content_h: f32, viewport_h: f32) -> bool {
    let max_y = (content_h - viewport_h).max(0.0);
    if max_y <= 0.5 {
        return true;
    }
    let scrolled_up = y < prev_y - 0.5;
    if scrolled_up && y < max_y - 1.0 {
        return false;
    }
    if max_y - y > TAIL_SLOP {
        false
    } else if !scrolled_up {
        true
    } else {
        follow
    }
}

const STICKY_TOP: f32 = 8.0;
const STICKY_MAX_HEIGHT: f32 = 64.0;

/// Returns whether the last user prompt (at `prompt_y`, height `prompt_h` inside
/// the scroll content) has scrolled past the top sticky zone and should float.
fn should_float_prompt(scroll_y: f32, prompt_y: f32, prompt_h: f32) -> bool {
    if prompt_h <= 0.0 || scroll_y <= 0.5 {
        return false;
    }
    let trigger_y = (prompt_y + (prompt_h - STICKY_MAX_HEIGHT).max(0.0) - STICKY_TOP).max(1.0);
    scroll_y >= trigger_y
}

fn sticky_prompt_overlay(
    shell: Shell,
    sticky: Memo<Option<(u64, Signal<String>, Signal<Vec<Attachment>>)>>,
    user_bounds: Signal<HashMap<u64, (f32, f32)>>,
    scroll_ref: ElementRef,
    follow_tail: Rc<Cell<bool>>,
) -> impl IntoElement {
    let size = move || shell.font_size_tracked();
    dynamic(move || {
        let Some((key, body, attachments)) = sticky.get() else {
            return None;
        };
        let has_text = !body.with(String::is_empty);
        let has_attachments = !attachments.with(Vec::is_empty);
        if !has_text && !has_attachments {
            return None;
        }
        let follow = follow_tail.clone();
        let jump_to_prompt = Rc::new(move || {
            follow.set(false);
            if let Some((y, _)) = user_bounds.with_untracked(|m| m.get(&key).copied()) {
                scroll_ref.scroll_to(point(px(0.0), px((y - 16.0).max(0.0))), true);
            }
        });
        let content: AnyElement = if has_text {
            let jump = jump_to_prompt.clone();
            view()
                .max_w(px(520.0))
                .rounded(px(RADIUS))
                .px(px(14.0))
                .py_2()
                .bg_linear_to_br()
                .gradient_from(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.11))))
                .gradient_to(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.03))))
                .border_1()
                .border_color(move || Hsla::from(rgb(theme::current().vars.fg)).opacity(0.14))
                .shadow_lg()
                .cursor_pointer()
                .on_press(move || jump())
                .child(dynamic(move || {
                    let t = body.get();
                    if t.is_empty() {
                        return None;
                    }
                    Some(paint_tagged_text(&t, size(), Some(size() * 1.65), Some(2)))
                }))
                .into_element()
        } else {
            let jump = jump_to_prompt.clone();
            attachment_strip(attachments, None)
                .cursor_pointer()
                .on_press(move || jump())
                .into_element()
        };
        Some(
            view()
                .absolute()
                .top(px(STICKY_TOP))
                .left_0()
                .right_0()
                .items_center()
                .pointer_events(PointerEvents::BoxNone)
                .child(
                    view()
                        .w_full()
                        .max_w(px(720.0))
                        .px_4()
                        .items_end()
                        .pointer_events(PointerEvents::BoxNone)
                        .child(content),
                ),
        )
    })
}

fn header(live: &LiveAgent) -> impl IntoElement {
    let title = crate::paths::tilde(&live.cwd);

    view()
        .flex_row()
        .items_center()
        .gap_2()
        .px_2()
        .pb_2()
        .min_w(px(0.0))
        .child(
            text(title)
                .flex_1()
                .min_w(px(0.0))
                .number_of_lines(1)
                .text_size(px(15.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(FG)),
        )
}

fn tool_glyph(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Pending => "○",
        ToolStatus::InProgress => "◐",
        ToolStatus::Completed => "✓",
        ToolStatus::Failed => "✕",
        ToolStatus::Cancelled => "■",
    }
}

fn tool_tone(status: ToolStatus) -> Rgba {
    match status {
        ToolStatus::Pending => faint(),
        ToolStatus::InProgress => rgb(FG),
        ToolStatus::Completed => success(),
        ToolStatus::Failed => error_tone(),
        ToolStatus::Cancelled => muted(),
    }
}

/// Mounts a single thread entry once; all streaming/status updates flow
/// directly into leaf text/style signals without tearing down views.
fn entry_row(
    shell: Shell,
    cwd: String,
    entry: ThreadEntry,
    user_bounds: Signal<HashMap<u64, (f32, f32)>>,
    sticky_prompt: Memo<Option<(u64, Signal<String>, Signal<Vec<Attachment>>)>>,
) -> AnyElement {
    let size = move || shell.font_size_tracked();
    match entry.kind {
        // Right-aligned user bubble: dark with light diagonal gradient and inline tag pills,
        // with 40×40 rounded attachment squares outside and below the bubble.
        EntryKind::User { text: body, attachments, animate_in } => {
            let entry_key = entry.key;
            let submitted_at = animate_in.get_untracked();
            if submitted_at.is_some() {
                animate_in.set(None);
            }
            let animate = should_animate_prompt(submitted_at, nsh_core::time::unix_ms(), reduce_motion());

            let content = view()
                .items_end()
                .gap(px(6.0))
                .child(when(
                    move || !body.with(String::is_empty),
                    move || {
                        view()
                            .max_w(px(520.0))
                            .rounded(px(RADIUS))
                            .px(px(14.0))
                            .py_2()
                            .bg_linear_to_br()
                            .gradient_from(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.11))))
                            .gradient_to(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.03))))
                            .child(dynamic(move || {
                                let t = body.get();
                                if t.is_empty() {
                                    return None;
                                }
                                Some(paint_tagged_text(&t, size(), Some(size() * 1.65), None))
                            }))
                    },
                ))
                .child(when(
                    move || !attachments.with(Vec::is_empty),
                    move || attachment_strip(attachments, None),
                ));

            let bubble = if animate {
                let progress = animated_value(0.0);
                let scale = progress.interpolate(&[0.0, 1.0], &[PROMPT_ENTER_SCALE, 1.0]);
                let offset_y = progress.interpolate(&[0.0, 1.0], &[PROMPT_ENTER_OFFSET_Y, 0.0]);
                let _ = progress.timing(1.0, PROMPT_ENTER_MS, Easing::Bezier(0.16, 1.0, 0.3, 1.0));
                cleanup(move || progress.stop());
                content
                    .bind_opacity(&progress)
                    .bind_scale(&scale)
                    .bind_translate_y(&offset_y)
            } else {
                content
            };

            view()
                .w_full()
                .items_end()
                .opacity(move || {
                    if sticky_prompt.get().is_some_and(|(k, _, _)| k == entry_key) {
                        0.0_f32
                    } else {
                        1.0_f32
                    }
                })
                .on_layout(move |b: &Bounds<Points>| {
                    let next = (b.origin.y.0, b.size.height.0);
                    let same = user_bounds.with_untracked(|m| {
                        m.get(&entry_key)
                            .is_some_and(|&(py, ph)| (py - next.0).abs() < 0.5 && (ph - next.1).abs() < 0.5)
                    });
                    if !same {
                        user_bounds.update(|m| {
                            m.insert(entry_key, next);
                        });
                    }
                })
                .child(bubble)
                .into_element()
        }

        // Assistant response: streaming Markdown rendered natively via `nsh_base::text_view`,
        // with Rivet-themed inline code colors and clickable underlined file links.
        EntryKind::Assistant { text: body, streaming } => {
            let md_cwd = cwd.clone();
            let click_cwd = cwd;
            view()
                .w_full()
                .px_1()
                .py(px(2.0))
                .child(
                    text_view()
                        .w_full()
                        .markdown(move || Some(SharedString::from(linkify_files(&body.get(), &md_cwd))))
                        .styles(move || markdown_styles())
                        .options(move || MarkdownOptions {
                            streaming: streaming.get(),
                            ..MarkdownOptions::default()
                        })
                        .selectable(true)
                        .code_block_actions(vec![TextViewCodeAction::new("copy").with_label("Copy")])
                        .on_link_press(move |ev: &TextViewLinkPressEvent| {
                            handle_link_press(shell, &click_cwd, ev.url.as_ref());
                        }),
                )
                .into_element()
        }

        // Thinking card: dark borderless card showing italicized Markdown thought directly.
        EntryKind::Thought { text: body, streaming } => {
            let md_cwd = cwd.clone();
            let click_cwd = cwd;
            view()
                .w_full()
                .p_3()
                .rounded(px(RADIUS))
                .overflow_hidden()
                .bg(rgba(0x0000004d))
                .child(
                    text_view()
                        .w_full()
                        .markdown(move || Some(SharedString::from(linkify_files(&body.get(), &md_cwd))))
                        .styles(move || thought_markdown_styles(shell))
                        .options(move || MarkdownOptions {
                            streaming: streaming.get(),
                            ..MarkdownOptions::default()
                        })
                        .selectable(true)
                        .code_block_actions(vec![TextViewCodeAction::new("copy").with_label("Copy")])
                        .on_link_press(move |ev: &TextViewLinkPressEvent| {
                            handle_link_press(shell, &click_cwd, ev.url.as_ref());
                        }),
                )
                .into_element()
        }

        // Consecutive tool calls rendered as compact 52×52 square tiles (plus a
        // detail drawer) and full-width job cards for execution/subagent tools.
        EntryKind::ToolGroup(group) => tool_group_row(shell, cwd, group),
    }
}

fn tool_icon_of(tool: ToolSignals) -> ToolIcon {
    let name = tool.name.get();
    let kind = tool.kind.get();
    let title = tool.title.get();
    ToolIcon::resolve(name.as_deref(), kind.as_deref(), &title)
}

fn job_is_running(status: ToolStatus) -> bool {
    matches!(status, ToolStatus::Pending | ToolStatus::InProgress)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct JobSummary {
    headline: String,
    detail: Option<String>,
    headline_mono: bool,
}

fn single_line_summary(s: &str) -> Option<String> {
    s.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_owned)
}

fn is_generic_job_title(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "" | "tool call"
            | "bash"
            | "shell"
            | "sh"
            | "zsh"
            | "run_command"
            | "run command"
            | "execute"
            | "exec"
            | "terminal"
            | "command"
            | "shell_command"
            | "task"
            | "subagent"
            | "agent"
            | "wait"
            | "invoke_subagent"
            | "run_workflow"
            | "dispatch"
            | "delegate"
            | "eval"
            | "python"
            | "code"
            | "debug"
    )
}

fn clean_job_title(title: &str) -> (Option<String>, bool) {
    let Some(first) = single_line_summary(title) else {
        return (None, false);
    };
    let mut cleaned = first.as_str();
    let mut code_prefix = false;
    if let Some((prefix, rest)) = cleaned.split_once(':') {
        let p = prefix.trim().to_ascii_lowercase();
        let rest = rest.trim();
        if !rest.is_empty() {
            if matches!(p.as_str(), "bash" | "sh" | "zsh" | "shell" | "run_command" | "execute" | "exec" | "eval" | "python" | "code") {
                cleaned = rest;
                code_prefix = true;
            } else if matches!(p.as_str(), "run" | "running" | "task" | "subagent" | "agent") {
                cleaned = rest;
            }
        }
    }
    if is_generic_job_title(cleaned) {
        (None, false)
    } else {
        (Some(cleaned.to_owned()), code_prefix)
    }
}

fn title_matches_command(title: &str, command: &str) -> bool {
    if title.eq_ignore_ascii_case(command) {
        return true;
    }
    for prefix in ["run ", "running ", "exec ", "execute "] {
        if title.len() > prefix.len()
            && title[..prefix.len()].eq_ignore_ascii_case(prefix)
            && title[prefix.len()..].trim().eq_ignore_ascii_case(command)
        {
            return true;
        }
    }
    false
}

/// Builds a concise, human-friendly summary for a full-width job card from the
/// tool's icon category, ACP title, and optional `rawInput` JSON payload.
fn describe_job(icon: ToolIcon, title: &str, raw_input: Option<&serde_json::Value>) -> JobSummary {
    let raw_obj = raw_input.and_then(serde_json::Value::as_object);
    let (clean_title, code_prefix) = clean_job_title(title);

    match icon {
        ToolIcon::Bash => {
            let summary = raw_obj
                .and_then(|m| json_str(m, &["toolSummary", "description", "summary"]))
                .and_then(single_line_summary);
            let command = raw_obj
                .and_then(|m| json_str(m, &["CommandLine", "command", "cmd", "script"]))
                .and_then(single_line_summary);
            if let Some(headline) = summary {
                let detail = command.filter(|c| !c.eq_ignore_ascii_case(&headline));
                JobSummary { headline, detail, headline_mono: false }
            } else if let (Some(t), Some(c)) = (clean_title.as_ref(), command.as_ref()) {
                if title_matches_command(t, c) {
                    JobSummary { headline: c.clone(), detail: None, headline_mono: true }
                } else {
                    JobSummary { headline: t.clone(), detail: Some(c.clone()), headline_mono: false }
                }
            } else if let Some(c) = command {
                JobSummary { headline: c, detail: None, headline_mono: true }
            } else if let Some(t) = clean_title {
                JobSummary { headline: t, detail: None, headline_mono: code_prefix }
            } else {
                JobSummary { headline: "Shell command".to_owned(), detail: None, headline_mono: false }
            }
        }
        ToolIcon::Task => {
            let role = raw_obj
                .and_then(|m| json_str(m, &["Role", "role", "description", "toolSummary", "summary", "subagent_type", "TypeName", "name"]))
                .and_then(single_line_summary);
            let prompt = raw_obj
                .and_then(|m| json_str(m, &["Prompt", "prompt", "task", "instructions"]))
                .and_then(single_line_summary);
            if let Some(headline) = role {
                let detail = prompt.filter(|p| !p.eq_ignore_ascii_case(&headline));
                JobSummary { headline, detail, headline_mono: false }
            } else if let Some(headline) = clean_title {
                let detail = prompt.filter(|p| !p.eq_ignore_ascii_case(&headline));
                JobSummary { headline, detail, headline_mono: false }
            } else if let Some(headline) = prompt {
                JobSummary { headline, detail: None, headline_mono: false }
            } else {
                JobSummary { headline: "Subagent task".to_owned(), detail: None, headline_mono: false }
            }
        }
        _ => {
            let summary = raw_obj
                .and_then(|m| json_str(m, &["toolSummary", "description", "summary"]))
                .and_then(single_line_summary);
            let code = raw_obj
                .and_then(|m| json_str(m, &["code", "expression", "script", "source"]))
                .and_then(single_line_summary);
            if let Some(headline) = summary {
                let detail = code.filter(|c| !c.eq_ignore_ascii_case(&headline));
                JobSummary { headline, detail, headline_mono: false }
            } else if let Some(headline) = clean_title {
                let detail = code.filter(|c| !c.eq_ignore_ascii_case(&headline));
                JobSummary { headline, detail, headline_mono: code_prefix }
            } else if let Some(headline) = code {
                JobSummary { headline, detail: None, headline_mono: true }
            } else {
                JobSummary { headline: "Evaluate code".to_owned(), detail: None, headline_mono: false }
            }
        }
    }
}

/// Returns the full raw command/code/prompt for a job card's expanded drawer
/// when it was multi-line or long enough to be truncated in the collapsed header.
fn job_full_input(icon: ToolIcon, raw_input: Option<&serde_json::Value>) -> Option<String> {
    let raw_obj = raw_input?.as_object()?;
    let keys: &[&str] = match icon {
        ToolIcon::Bash => &["CommandLine", "command", "cmd", "script"],
        ToolIcon::Task => &["Prompt", "prompt", "task", "instructions"],
        _ => &["code", "expression", "script", "source"],
    };
    let full = json_str(raw_obj, keys)?.trim();
    if full.contains('\n') || full.chars().count() > 80 {
        Some(full.to_owned())
    } else {
        None
    }
}

/// Sweeping 2px top bar for a running job card, matching `src/hub/palette/cards.rs::loader`.
fn job_card_loader() -> View {
    if reduce_motion() {
        return view()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(2.0))
            .child(view().h_full().w(relative(JOB_LOADER_WIDTH)).bg(rgba(0xffffffa6)));
    }
    let width = animated_value(0.0);
    let at = animated_value(-JOB_LOADER_WIDTH);
    let sweep = Animation::timing(&at, 1.0, Timing::new(JOB_LOADER_MS, Easing::EaseInOut)).looped(None);
    let _ = sweep.start();
    cleanup(move || sweep.stop());
    view()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .h(px(2.0))
        .on_layout(move |b: &Bounds<Points>| width.set(b.size.width.0))
        .child(
            view()
                .h_full()
                .w(relative(JOB_LOADER_WIDTH))
                .bg(rgb(FG))
                .bind_translate_x(&at.mul(&width)),
        )
}

fn tool_group_row(shell: Shell, cwd: String, group: ToolGroupSignals) -> AnyElement {
    view()
        .w_full()
        .gap_2()
        .child(
            view()
                .w_full()
                .flex_row()
                .flex_wrap()
                .gap_2()
                .child(each(
                    move || group.tools.get(),
                    |t| t.key,
                    move |item, _| tool_item(item.get_untracked(), group.selected),
                )),
        )
        .child(dynamic(move || {
            let sel_key = group.selected.get()?;
            let tool = group.tools.with_untracked(|list| list.iter().find(|t| t.key == sel_key).copied())?;
            if tool_icon_of(tool).is_job() {
                return None;
            }
            Some(tool_detail_drawer(shell, cwd.clone(), tool, group.selected))
        }))
        .into_element()
}

fn tool_item(tool: ToolSignals, selected: Signal<Option<u64>>) -> impl IntoElement {
    let is_job = computed(move || tool_icon_of(tool).is_job());
    dynamic(move || {
        if is_job.get() {
            tool_job_card(tool, selected).into_element()
        } else {
            tool_tile(tool, selected).into_element()
        }
    })
}

fn tool_job_card(tool: ToolSignals, selected: Signal<Option<u64>>) -> impl IntoElement {
    let is_selected = move || selected.get() == Some(tool.key);
    let icon = move || tool_icon_of(tool);
    let summary = computed(move || {
        let ic = tool_icon_of(tool);
        let title = tool.title.get();
        tool.raw_input.with(|raw| describe_job(ic, &title, raw.as_ref()))
    });

    let revealed_at = tool.animate_in.get_untracked();
    if revealed_at.is_some() {
        tool.animate_in.set(None);
    }
    let animate = should_animate_tool_tile(revealed_at, nsh_core::time::unix_ms(), reduce_motion());

    let card = view()
        .relative()
        .w_full()
        .flex_shrink_0()
        .rounded(px(RADIUS))
        .overflow_hidden()
        .bg(move || {
            if is_selected() {
                AdaptiveColor::from(rgba(0xffffff1a))
            } else {
                panel()
            }
        })
        .child(when(move || job_is_running(tool.status.get()), job_card_loader))
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .px_3()
                .py(px(10.0))
                .cursor_pointer()
                .hover(|s| s.bg(rgba(0xffffff0a)))
                .on_press(move || {
                    selected.update(|cur| {
                        *cur = if *cur == Some(tool.key) { None } else { Some(tool.key) };
                    });
                })
                .child(
                    svg(move || ImageSrc::svg_markup(icon().svg()))
                        .w(px(18.0))
                        .h(px(18.0))
                        .flex_shrink_0()
                        .text_color(move || Hsla::from(rgb(icon().color(&theme::current().vars)))),
                )
                .child(
                    view().flex_1().min_w(px(0.0)).child(dynamic(move || {
                        let vm = summary.get();
                        let mut headline = text(vm.headline)
                            .w_full()
                            .number_of_lines(1)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(FG));
                        if vm.headline_mono {
                            headline = headline.font_family(terminals::font_family());
                        }
                        let mut col = view().w_full().min_w(px(0.0)).gap(px(2.0)).child(headline);
                        if let Some(detail) = vm.detail {
                            col = col.child(
                                text(detail)
                                    .w_full()
                                    .number_of_lines(1)
                                    .font_family(terminals::font_family())
                                    .text_size(px(10.5))
                                    .text_color(faint()),
                            );
                        }
                        col
                    })),
                )
                .child(
                    chip(
                        move || SharedString::from(tool_glyph(tool.status.get())),
                        move || SharedString::from(tool.status.get().label()),
                        move || tool_tone(tool.status.get()),
                    )
                    .flex_shrink_0(),
                ),
        )
        .child(when(is_selected, move || {
            view()
                .w_full()
                .child(dynamic(move || {
                    let ic = tool_icon_of(tool);
                    let full = tool.raw_input.with(|raw| job_full_input(ic, raw.as_ref()))?;
                    Some(
                        scroll()
                            .max_h(px(120.0))
                            .border_t_1()
                            .border_color(line())
                            .px_3()
                            .py_2()
                            .child(
                                text(full)
                                    .font_family(terminals::font_family())
                                    .text_size(px(11.0))
                                    .line_height(px(17.0))
                                    .text_color(rgb(FG)),
                            ),
                    )
                }))
                .child(dynamic(move || {
                    let out = tool.output.get();
                    if out.is_empty() {
                        let empty_label = match tool.status.get() {
                            ToolStatus::Pending | ToolStatus::InProgress => "Running…",
                            ToolStatus::Cancelled => "Cancelled",
                            ToolStatus::Completed | ToolStatus::Failed => "No output",
                        };
                        Some(
                            view()
                                .border_t_1()
                                .border_color(line())
                                .px_3()
                                .py_2()
                                .child(text(empty_label).text_size(px(11.0)).text_color(faint()))
                                .into_element(),
                        )
                    } else {
                        Some(
                            scroll()
                                .max_h(px(260.0))
                                .border_t_1()
                                .border_color(line())
                                .px_3()
                                .py_2()
                                .child(
                                    text(out)
                                        .font_family(terminals::font_family())
                                        .text_size(px(11.0))
                                        .line_height(px(18.0))
                                        .text_color(muted()),
                                )
                                .into_element(),
                        )
                    }
                }))
        }));

    if animate {
        let progress = animated_value(0.0);
        let offset_y = progress.interpolate(&[0.0, 1.0], &[TOOL_ENTER_OFFSET_Y, 0.0]);
        let _ = progress.timing(1.0, TOOL_ENTER_MS, Easing::Bezier(0.16, 1.0, 0.3, 1.0));
        cleanup(move || progress.stop());
        card.bind_opacity(&progress).bind_translate_y(&offset_y)
    } else {
        card
    }
}

fn tool_tile(tool: ToolSignals, selected: Signal<Option<u64>>) -> impl IntoElement {
    let is_selected = move || selected.get() == Some(tool.key);
    let icon = move || tool_icon_of(tool);
    let label = move || {
        let ic = tool_icon_of(tool);
        let name = tool.name.get();
        let title = tool.title.get();
        icons::tile_label(ic, name.as_deref(), &title)
    };
    let revealed_at = tool.animate_in.get_untracked();
    if revealed_at.is_some() {
        tool.animate_in.set(None);
    }
    let animate = should_animate_tool_tile(revealed_at, nsh_core::time::unix_ms(), reduce_motion());

    let tile = view()
        .relative()
        .w(px(52.0))
        .h(px(52.0))
        .rounded(px(8.0))
        .bg(move || {
            if is_selected() {
                AdaptiveColor::from(rgba(0xffffff1a))
            } else {
                panel()
            }
        })
        .items_center()
        .justify_center()
        .gap(px(3.0))
        .px(px(4.0))
        .py(px(5.0))
        .hover(|s| s.bg(rgba(0xffffff14)))
        .on_press(move || {
            selected.update(|cur| {
                *cur = if *cur == Some(tool.key) { None } else { Some(tool.key) };
            });
        })
        .child(
            text(move || match tool.status.get() {
                ToolStatus::Completed => "",
                other => tool_glyph(other),
            })
            .absolute()
            .top(px(3.0))
            .right(px(4.0))
            .text_size(px(9.0))
            .text_color(move || tool_tone(tool.status.get())),
        )
        .child(
            svg(move || ImageSrc::svg_markup(icon().svg()))
                .w(px(20.0))
                .h(px(20.0))
                .text_color(move || Hsla::from(rgb(icon().color(&theme::current().vars)))),
        )
        .child(
            text(label)
                .w_full()
                .text_center()
                .number_of_lines(1)
                .font_family(terminals::font_family())
                .text_size(px(9.0))
                .text_color(muted()),
        );

    if animate {
        let progress = animated_value(0.0);
        let scale = progress.interpolate(&[0.0, 1.0], &[TOOL_ENTER_SCALE, 1.0]);
        let offset_y = progress.interpolate(&[0.0, 1.0], &[TOOL_ENTER_OFFSET_Y, 0.0]);
        let _ = progress.timing(1.0, TOOL_ENTER_MS, Easing::Bezier(0.16, 1.0, 0.3, 1.0));
        cleanup(move || progress.stop());
        tile.bind_opacity(&progress)
            .bind_scale(&scale)
            .bind_translate_y(&offset_y)
    } else {
        tile
    }
}

fn tool_detail_drawer(shell: Shell, cwd: String, tool: ToolSignals, selected: Signal<Option<u64>>) -> impl IntoElement {
    let icon = move || tool_icon_of(tool);
    let title_cwd = cwd.clone();
    view()
        .w_full()
        .rounded(px(RADIUS))
        .overflow_hidden()
        .bg(move || panel())
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .px_3()
                .py(px(8.0))
                .gap_2()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            svg(move || ImageSrc::svg_markup(icon().svg()))
                                .w(px(16.0))
                                .h(px(16.0))
                                .flex_shrink_0()
                                .text_color(move || Hsla::from(rgb(icon().color(&theme::current().vars)))),
                        )
                        .child(dynamic(move || {
                            let t = tool.title.get();
                            if let Some((abs, line, col)) = extract_file_from_title(&t, &title_cwd) {
                                let open_cwd = title_cwd.clone();
                                Some(
                                    text(t)
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .number_of_lines(1)
                                        .font_family(terminals::font_family())
                                        .text_size(px(11.0))
                                        .underline()
                                        .cursor_pointer()
                                        .text_color(move || Hsla::from(rgb(theme::current().vars.info)))
                                        .on_press(move || open_file_in_rivet(shell, &open_cwd, &abs, line, col))
                                        .into_element(),
                                )
                            } else {
                                Some(
                                    text(t)
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .number_of_lines(1)
                                        .font_family(terminals::font_family())
                                        .text_size(px(11.0))
                                        .text_color(rgb(FG))
                                        .into_element(),
                                )
                            }
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .flex_shrink_0()
                        .child(chip(
                            move || SharedString::from(tool_glyph(tool.status.get())),
                            move || SharedString::from(tool.status.get().label()),
                            move || tool_tone(tool.status.get()),
                        ))
                        .child(
                            text("×")
                                .px_1()
                                .text_size(px(13.0))
                                .text_color(faint())
                                .hover(|s| s.text_color(rgb(FG)))
                                .on_press(move || selected.set(None)),
                        ),
                ),
        )
        .child(dynamic(move || {
            let out = tool.output.get();
            if out.is_empty() {
                Some(
                    view()
                        .border_t_1()
                        .border_color(line())
                        .px_3()
                        .py_2()
                        .child(text("No output").text_size(px(11.0)).text_color(faint()))
                        .into_element(),
                )
            } else {
                Some(
                    scroll()
                        .max_h(px(260.0))
                        .border_t_1()
                        .border_color(line())
                        .px_3()
                        .py_2()
                        .child(
                            text(out)
                                .font_family(terminals::font_family())
                                .text_size(px(11.0))
                                .line_height(px(18.0))
                                .text_color(muted()),
                        )
                        .into_element(),
                )
            }
        }))
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PermissionBadgeTone {
    Muted,
    Added,
    Removed,
    Danger,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PermissionBadge {
    label: String,
    tone: PermissionBadgeTone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum DiffRow {
    Context(String),
    Removed(String),
    Added(String),
    Separator(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PermissionBody {
    None,
    Diff(Vec<DiffRow>),
    Command {
        command: String,
        cwd: Option<String>,
    },
    FilePreview {
        lines: Vec<String>,
        total_lines: usize,
        is_addition: bool,
    },
    Fields(Vec<(String, String)>),
    Text(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PermissionView {
    icon: ToolIcon,
    action_label: String,
    target: Option<String>,
    file_link: Option<(PathBuf, Option<u32>, Option<u32>)>,
    badges: Vec<PermissionBadge>,
    body: PermissionBody,
}

fn shorten_path(raw: &str, cwd: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if !cwd.is_empty() {
        let base = cwd.trim_end_matches('/');
        if trimmed == base {
            return ".".to_owned();
        }
        if let Some(rest) = trimmed.strip_prefix(base).and_then(|s| s.strip_prefix('/')) {
            if !rest.is_empty() {
                return rest.to_owned();
            }
        }
    }
    if let Some(home) = dirs::home_dir() {
        let home_str = home.to_string_lossy();
        let home_base = home_str.trim_end_matches('/');
        if trimmed == home_base {
            return "~".to_owned();
        }
        if let Some(rest) = trimmed.strip_prefix(home_base).and_then(|s| s.strip_prefix('/')) {
            return format!("~/{rest}");
        }
    }
    trimmed.to_owned()
}

fn json_get_ci<'a>(map: &'a serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<&'a serde_json::Value> {
    for &key in keys {
        if let Some(v) = map.get(key) {
            if !v.is_null() {
                return Some(v);
            }
        }
    }
    for &key in keys {
        if let Some((_, v)) = map.iter().find(|(k, v)| !v.is_null() && k.eq_ignore_ascii_case(key)) {
            return Some(v);
        }
    }
    None
}

fn json_str<'a>(map: &'a serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<&'a str> {
    json_get_ci(map, keys).and_then(serde_json::Value::as_str).filter(|s| !s.is_empty())
}

fn json_str_any<'a>(map: &'a serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<&'a str> {
    json_get_ci(map, keys).and_then(serde_json::Value::as_str)
}

fn json_bool(map: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> bool {
    json_get_ci(map, keys).and_then(serde_json::Value::as_bool).unwrap_or(false)
}

fn json_u32(map: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<u32> {
    json_get_ci(map, keys).and_then(serde_json::Value::as_u64).and_then(|n| u32::try_from(n).ok())
}

fn extract_raw_input_diffs(map: &serde_json::Map<String, serde_json::Value>) -> Vec<PermissionDiff> {
    let path = json_str(map, &["Path", "file_path", "path", "TargetFile", "target_file", "filename"]).map(str::to_owned);

    if let Some(chunks) = json_get_ci(map, &["ReplacementChunks", "replacement_chunks", "edits"]).and_then(serde_json::Value::as_array) {
        let mut out = Vec::new();
        for chunk in chunks {
            let Some(obj) = chunk.as_object() else { continue };
            let old_text = json_str_any(obj, &["TargetContent", "target_content", "Target", "old_string", "old_str", "oldText", "old_text"])
                .map(str::to_owned);
            let new_text = json_str_any(
                obj,
                &["ReplacementContent", "replacement_content", "Replacement", "new_string", "new_str", "newText", "new_text"],
            )
            .map(str::to_owned);
            if let Some(new_text) = new_text {
                out.push(PermissionDiff { path: path.clone(), old_text, new_text });
            }
        }
        if !out.is_empty() {
            return out;
        }
    }

    const PAIRS: &[(&str, &str)] = &[
        ("Target", "Replacement"),
        ("old_string", "new_string"),
        ("old_str", "new_str"),
        ("oldText", "newText"),
        ("old_text", "new_text"),
        ("TargetContent", "ReplacementContent"),
        ("search", "replace"),
    ];
    for &(old_k, new_k) in PAIRS {
        let old_text = json_str_any(map, &[old_k]).map(str::to_owned);
        let new_text = json_str_any(map, &[new_k]).map(str::to_owned);
        if old_text.is_some() || new_text.is_some() {
            return vec![PermissionDiff {
                path,
                old_text,
                new_text: new_text.unwrap_or_default(),
            }];
        }
    }

    Vec::new()
}

fn split_code_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let trimmed = s.strip_suffix('\n').unwrap_or(s);
    trimmed.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect()
}

/// Computes a compact unified line diff with 2 lines of surrounding context
/// and returns `(rows, total_added, total_removed)`.
fn build_unified_diff(old: &str, new: &str) -> (Vec<DiffRow>, usize, usize) {
    const CONTEXT: usize = 2;
    const MAX_LCS_CELLS: usize = 200_000;

    let old_lines = split_code_lines(old);
    let new_lines = split_code_lines(new);

    if old_lines.is_empty() && new_lines.is_empty() {
        return (Vec::new(), 0, 0);
    }
    if old_lines.is_empty() {
        let added = new_lines.len();
        let rows = new_lines.into_iter().map(|l| DiffRow::Added(l.to_owned())).collect();
        return (rows, added, 0);
    }
    if new_lines.is_empty() {
        let removed = old_lines.len();
        let rows = old_lines.into_iter().map(|l| DiffRow::Removed(l.to_owned())).collect();
        return (rows, 0, removed);
    }

    // Strip common leading and trailing lines so DP only runs on the changed core.
    let mut prefix = 0;
    let min_len = old_lines.len().min(new_lines.len());
    while prefix < min_len && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < (min_len - prefix)
        && old_lines[old_lines.len() - 1 - suffix] == new_lines[new_lines.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let mut raw: Vec<DiffRow> = Vec::new();
    for line in &old_lines[..prefix] {
        raw.push(DiffRow::Context((*line).to_owned()));
    }

    let mid_old = &old_lines[prefix..old_lines.len() - suffix];
    let mid_new = &new_lines[prefix..new_lines.len() - suffix];
    let mut total_added = 0usize;
    let mut total_removed = 0usize;

    if mid_old.len().saturating_mul(mid_new.len()) <= MAX_LCS_CELLS {
        let m = mid_old.len();
        let n = mid_new.len();
        let stride = n + 1;
        let mut dp = vec![0u32; (m + 1) * stride];
        for i in (0..m).rev() {
            for j in (0..n).rev() {
                dp[i * stride + j] = if mid_old[i] == mid_new[j] {
                    dp[(i + 1) * stride + (j + 1)] + 1
                } else {
                    dp[(i + 1) * stride + j].max(dp[i * stride + (j + 1)])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < m && j < n {
            if mid_old[i] == mid_new[j] {
                raw.push(DiffRow::Context(mid_old[i].to_owned()));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * stride + j] >= dp[i * stride + (j + 1)] {
                raw.push(DiffRow::Removed(mid_old[i].to_owned()));
                total_removed += 1;
                i += 1;
            } else {
                raw.push(DiffRow::Added(mid_new[j].to_owned()));
                total_added += 1;
                j += 1;
            }
        }
        while i < m {
            raw.push(DiffRow::Removed(mid_old[i].to_owned()));
            total_removed += 1;
            i += 1;
        }
        while j < n {
            raw.push(DiffRow::Added(mid_new[j].to_owned()));
            total_added += 1;
            j += 1;
        }
    } else {
        for line in mid_old {
            raw.push(DiffRow::Removed((*line).to_owned()));
            total_removed += 1;
        }
        for line in mid_new {
            raw.push(DiffRow::Added((*line).to_owned()));
            total_added += 1;
        }
    }

    for line in &old_lines[old_lines.len() - suffix..] {
        raw.push(DiffRow::Context((*line).to_owned()));
    }

    if total_added == 0 && total_removed == 0 {
        let preview = raw.into_iter().take(4).collect();
        return (preview, 0, 0);
    }

    // Keep only changed rows plus `CONTEXT` unchanged lines around each change.
    let mut keep = vec![false; raw.len()];
    for (idx, row) in raw.iter().enumerate() {
        if matches!(row, DiffRow::Added(_) | DiffRow::Removed(_)) {
            let start = idx.saturating_sub(CONTEXT);
            let end = (idx + CONTEXT + 1).min(raw.len());
            for k in &mut keep[start..end] {
                *k = true;
            }
        }
    }

    let mut out = Vec::new();
    let mut skipped_run = false;
    for (idx, row) in raw.into_iter().enumerate() {
        if keep[idx] {
            if skipped_run && !out.is_empty() {
                out.push(DiffRow::Separator("···".to_owned()));
            }
            skipped_run = false;
            out.push(row);
        } else {
            skipped_run = true;
        }
    }

    (out, total_added, total_removed)
}

fn clean_file_title(title: &str, cwd: &str) -> Option<String> {
    let trimmed = title.trim();
    if trimmed.is_empty() || trimmed == "Permission requested" {
        return None;
    }
    let stripped = trimmed
        .strip_prefix("File ")
        .or_else(|| trimmed.strip_prefix("file "))
        .or_else(|| trimmed.strip_prefix("Edit "))
        .or_else(|| trimmed.strip_prefix("Editing "))
        .or_else(|| trimmed.strip_prefix("Write "))
        .or_else(|| trimmed.strip_prefix("Writing "))
        .or_else(|| trimmed.strip_prefix("Read "))
        .or_else(|| trimmed.strip_prefix("Reading "))
        .or_else(|| trimmed.strip_prefix("Delete "))
        .or_else(|| trimmed.strip_prefix("Deleting "))
        .unwrap_or(trimmed)
        .trim();
    if stripped.is_empty() {
        return None;
    }
    Some(shorten_path(stripped, cwd))
}

fn humanize_key(key: &str) -> String {
    let mut out = String::with_capacity(key.len() + 4);
    let mut prev_lower_or_digit = false;
    for ch in key.chars() {
        if ch == '_' || ch == '-' {
            if !out.ends_with(' ') && !out.is_empty() {
                out.push(' ');
            }
            prev_lower_or_digit = false;
            continue;
        }
        if ch.is_uppercase() && prev_lower_or_digit {
            out.push(' ');
            out.push(ch.to_ascii_lowercase());
        } else if out.is_empty() {
            out.push(ch.to_ascii_uppercase());
        } else {
            out.push(ch.to_ascii_lowercase());
        }
        prev_lower_or_digit = ch.is_lowercase() || ch.is_ascii_digit();
    }
    out
}

fn truncate_preview_text(s: &str, max_lines: usize, max_chars: usize) -> String {
    let lines: Vec<&str> = s.lines().collect();
    let clipped_lines = if lines.len() > max_lines {
        format!("{}\n… {} more lines", lines[..max_lines].join("\n"), lines.len() - max_lines)
    } else {
        s.to_owned()
    };
    if clipped_lines.chars().count() > max_chars {
        let head: String = clipped_lines.chars().take(max_chars).collect();
        format!("{head}…")
    } else {
        clipped_lines
    }
}

fn format_field_value(v: &serde_json::Value, cwd: &str) -> Option<String> {
    match v {
        serde_json::Value::Null => None,
        serde_json::Value::Bool(b) => Some(if *b { "yes" } else { "no" }.to_owned()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::String(s) => {
            if s.is_empty() {
                return None;
            }
            let display = if s.starts_with('/') && !s.contains('\n') {
                shorten_path(s, cwd)
            } else {
                truncate_preview_text(s, 10, 600)
            };
            Some(display)
        }
        serde_json::Value::Array(arr) => {
            if arr.is_empty() {
                return None;
            }
            if arr.iter().all(|item| item.is_string()) {
                let joined = arr
                    .iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(|s| if s.starts_with('/') { shorten_path(s, cwd) } else { s.to_owned() })
                    .collect::<Vec<_>>()
                    .join(", ");
                return Some(truncate_preview_text(&joined, 6, 400));
            }
            serde_json::to_string_pretty(v).ok().map(|s| truncate_preview_text(&s, 10, 600))
        }
        serde_json::Value::Object(obj) => {
            if obj.is_empty() {
                return None;
            }
            serde_json::to_string_pretty(v).ok().map(|s| truncate_preview_text(&s, 10, 600))
        }
    }
}

fn plural_lines(n: usize) -> String {
    if n == 1 { "1 line".to_owned() } else { format!("{n} lines") }
}

fn resolve_file_link(raw_path: Option<&str>, title: &str, cwd: &str, line: Option<u32>) -> Option<(PathBuf, Option<u32>, Option<u32>)> {
    if let Some(p) = raw_path {
        if let Some((abs, parsed_line, col)) = parse_file_target(p, cwd) {
            return Some((abs, line.or(parsed_line), col));
        }
    }
    extract_file_from_title(title, cwd).map(|(abs, parsed_line, col)| (abs, line.or(parsed_line), col))
}

/// Converts a raw ACP `PermissionRequest` into a clear, human-readable summary
/// with structured diffs, command blocks, relative file paths, and badges.
fn describe_permission(req: &PermissionRequest, cwd: &str) -> PermissionView {
    const MAX_DIFF_ROWS: usize = 80;
    const MAX_PREVIEW_LINES: usize = 60;

    let raw_obj = req.raw_input.as_ref().and_then(serde_json::Value::as_object);
    let mut icon = ToolIcon::resolve(req.name.as_deref(), req.kind.as_deref(), &req.title);

    // 1. File edit / diff (from ACP `content` diffs or edit-tool `rawInput`).
    let diffs = if !req.diffs.is_empty() {
        req.diffs.clone()
    } else if let Some(map) = raw_obj {
        extract_raw_input_diffs(map)
    } else {
        Vec::new()
    };

    if !diffs.is_empty() {
        icon = ToolIcon::Edit;
        let raw_path = diffs
            .iter()
            .find_map(|d| d.path.as_deref())
            .or_else(|| raw_obj.and_then(|m| json_str(m, &["Path", "file_path", "path", "TargetFile", "target_file", "filename"])))
            .or_else(|| req.locations.first().map(String::as_str));
        let target = raw_path
            .map(|p| shorten_path(p, cwd))
            .or_else(|| clean_file_title(&req.title, cwd));
        let file_link = resolve_file_link(raw_path, &req.title, cwd, None);

        let mut rows = Vec::new();
        let mut total_added = 0usize;
        let mut total_removed = 0usize;
        for (i, d) in diffs.iter().enumerate() {
            if i > 0 && !rows.is_empty() {
                rows.push(DiffRow::Separator("···".to_owned()));
            }
            let (mut hunk, add, rem) = match d.old_text.as_deref() {
                Some(old) => build_unified_diff(old, &d.new_text),
                None => {
                    let added_lines = split_code_lines(&d.new_text);
                    let count = added_lines.len();
                    let list = added_lines.into_iter().map(|l| DiffRow::Added(l.to_owned())).collect();
                    (list, count, 0)
                }
            };
            total_added += add;
            total_removed += rem;
            rows.append(&mut hunk);
        }

        if rows.len() > MAX_DIFF_ROWS {
            let extra = rows.len() - MAX_DIFF_ROWS;
            rows.truncate(MAX_DIFF_ROWS);
            rows.push(DiffRow::Separator(format!("… {} more {}", extra, if extra == 1 { "line" } else { "lines" })));
        }

        let mut badges = Vec::new();
        if total_added > 0 {
            badges.push(PermissionBadge { label: format!("+{total_added}"), tone: PermissionBadgeTone::Added });
        }
        if total_removed > 0 {
            badges.push(PermissionBadge { label: format!("-{total_removed}"), tone: PermissionBadgeTone::Removed });
        }

        let body = if rows.is_empty() { PermissionBody::None } else { PermissionBody::Diff(rows) };
        return PermissionView {
            icon,
            action_label: "Edit file".to_owned(),
            target,
            file_link,
            badges,
            body,
        };
    }

    // 2. Shell / command execution.
    let command = raw_obj.and_then(|m| json_str(m, &["CommandLine", "command", "cmd", "script"]));
    if command.is_some() || icon == ToolIcon::Bash {
        icon = ToolIcon::Bash;
        let cmd_text = command
            .map(str::to_owned)
            .or_else(|| {
                let t = req.title.trim();
                (!t.is_empty() && t != "Permission requested").then(|| t.to_owned())
            })
            .unwrap_or_default();
        let summary = raw_obj
            .and_then(|m| json_str(m, &["toolSummary", "description", "summary"]))
            .map(str::to_owned)
            .or_else(|| {
                let t = req.title.trim();
                let lower = t.to_ascii_lowercase();
                if !t.is_empty()
                    && t != cmd_text
                    && !matches!(lower.as_str(), "permission requested" | "run_command" | "run command" | "bash" | "shell" | "execute")
                {
                    Some(t.to_owned())
                } else {
                    None
                }
            });
        let cmd_cwd = raw_obj
            .and_then(|m| json_str(m, &["Cwd", "cwd", "workdir", "working_directory"]))
            .map(|p| shorten_path(p, cwd))
            .filter(|p| !p.is_empty() && p != ".");
        let mut badges = Vec::new();
        if raw_obj.is_some_and(|m| json_bool(m, &["BypassSandbox", "bypass_sandbox", "dangerouslyDisableSandbox"])) {
            badges.push(PermissionBadge { label: "Outside sandbox".to_owned(), tone: PermissionBadgeTone::Danger });
        }
        if raw_obj.is_some_and(|m| json_bool(m, &["IsDaemon", "is_daemon", "run_in_background"])) {
            badges.push(PermissionBadge { label: "Background".to_owned(), tone: PermissionBadgeTone::Muted });
        }
        let body = if cmd_text.is_empty() {
            PermissionBody::None
        } else {
            PermissionBody::Command { command: cmd_text, cwd: cmd_cwd }
        };
        return PermissionView {
            icon,
            action_label: "Run command".to_owned(),
            target: summary,
            file_link: None,
            badges,
            body,
        };
    }

    // 3. File write / create / append.
    let write_content = raw_obj.and_then(|m| json_str_any(m, &["Content", "content", "CodeContent", "text"]));
    let raw_path = raw_obj
        .and_then(|m| json_str(m, &["Path", "file_path", "path", "TargetFile", "target_file", "filename"]))
        .or_else(|| req.locations.first().map(String::as_str));

    if (write_content.is_some() && raw_path.is_some()) || icon == ToolIcon::Write {
        icon = ToolIcon::Write;
        let append = raw_obj.is_some_and(|m| json_bool(m, &["Append", "append"]));
        let overwrite = raw_obj.is_some_and(|m| json_bool(m, &["Overwrite", "overwrite"]));
        let file_link = resolve_file_link(raw_path, &req.title, cwd, None);
        let exists = file_link.is_some();
        let action_label = if append {
            "Append to file"
        } else if overwrite && exists {
            "Overwrite file"
        } else if raw_path.is_some() && !exists {
            "Create file"
        } else {
            "Write file"
        }
        .to_owned();
        let target = raw_path
            .map(|p| shorten_path(p, cwd))
            .or_else(|| clean_file_title(&req.title, cwd));

        let mut badges = Vec::new();
        let body = if let Some(content) = write_content {
            let all_lines = split_code_lines(content);
            let total_lines = all_lines.len();
            if total_lines > 0 {
                badges.push(PermissionBadge { label: plural_lines(total_lines), tone: PermissionBadgeTone::Muted });
            }
            let lines = all_lines.into_iter().take(MAX_PREVIEW_LINES).map(str::to_owned).collect();
            PermissionBody::FilePreview { lines, total_lines, is_addition: append || !exists }
        } else {
            PermissionBody::None
        };
        return PermissionView { icon, action_label, target, file_link, badges, body };
    }

    // 4. File read.
    let start_line = raw_obj.and_then(|m| json_u32(m, &["StartLine", "start_line", "offset"]));
    let end_line = raw_obj.and_then(|m| json_u32(m, &["EndLine", "end_line"]));
    let limit = raw_obj.and_then(|m| json_u32(m, &["limit"]));
    if icon == ToolIcon::Read || (raw_path.is_some() && (start_line.is_some() || end_line.is_some() || limit.is_some())) {
        icon = ToolIcon::Read;
        let target = raw_path
            .map(|p| shorten_path(p, cwd))
            .or_else(|| clean_file_title(&req.title, cwd));
        let file_link = resolve_file_link(raw_path, &req.title, cwd, start_line);
        let mut badges = Vec::new();
        let range_label = match (start_line, end_line, limit) {
            (Some(s), Some(e), _) => Some(format!("lines {s}–{e}")),
            (Some(s), None, Some(l)) if l > 0 => Some(format!("lines {s}–{}", s.saturating_add(l - 1))),
            (Some(s), None, _) => Some(format!("from line {s}")),
            (None, Some(e), _) => Some(format!("lines 1–{e}")),
            _ => None,
        };
        if let Some(label) = range_label {
            badges.push(PermissionBadge { label, tone: PermissionBadgeTone::Muted });
        }
        return PermissionView {
            icon,
            action_label: "Read file".to_owned(),
            target,
            file_link,
            badges,
            body: PermissionBody::None,
        };
    }

    // 5. File delete / move.
    if icon == ToolIcon::Delete {
        let target = raw_path
            .map(|p| shorten_path(p, cwd))
            .or_else(|| clean_file_title(&req.title, cwd));
        let file_link = resolve_file_link(raw_path, &req.title, cwd, None);
        return PermissionView {
            icon,
            action_label: "Delete file".to_owned(),
            target,
            file_link,
            badges: Vec::new(),
            body: PermissionBody::None,
        };
    }
    if icon == ToolIcon::Move {
        let src = raw_obj.and_then(|m| json_str(m, &["source", "from", "old_path", "Path", "path"]));
        let dst = raw_obj.and_then(|m| json_str(m, &["destination", "to", "new_path", "target"]));
        let target = match (src, dst) {
            (Some(s), Some(d)) => Some(format!("{} → {}", shorten_path(s, cwd), shorten_path(d, cwd))),
            _ => raw_path
                .map(|p| shorten_path(p, cwd))
                .or_else(|| clean_file_title(&req.title, cwd)),
        };
        return PermissionView {
            icon,
            action_label: "Move file".to_owned(),
            target,
            file_link: resolve_file_link(src.or(raw_path), &req.title, cwd, None),
            badges: Vec::new(),
            body: PermissionBody::None,
        };
    }

    // 6. Web search / URL fetch.
    let url = raw_obj.and_then(|m| json_str(m, &["url", "Url", "uri"]));
    let query = raw_obj.and_then(|m| json_str(m, &["query", "Query"]));
    if icon == ToolIcon::Web || url.is_some() || query.is_some() {
        icon = ToolIcon::Web;
        let (action_label, target) = if let Some(q) = query {
            ("Web search".to_owned(), Some(q.to_owned()))
        } else if let Some(u) = url {
            ("Fetch URL".to_owned(), Some(u.to_owned()))
        } else {
            ("Web request".to_owned(), clean_file_title(&req.title, cwd))
        };
        let mut badges = Vec::new();
        if let Some(domain) = raw_obj.and_then(|m| json_str(m, &["domain", "Domain"])) {
            badges.push(PermissionBadge { label: domain.to_owned(), tone: PermissionBadgeTone::Muted });
        }
        return PermissionView {
            icon,
            action_label,
            target,
            file_link: None,
            badges,
            body: PermissionBody::None,
        };
    }

    // 7. Generic / MCP / search / other tools: clean key-value fields instead of raw JSON.
    let action_label = match icon {
        ToolIcon::Grep => "Search files".to_owned(),
        ToolIcon::Glob => "Find files".to_owned(),
        ToolIcon::Mcp => "MCP tool".to_owned(),
        ToolIcon::Task => "Run subagent".to_owned(),
        ToolIcon::SwitchMode => "Switch mode".to_owned(),
        ToolIcon::Edit => "Edit file".to_owned(),
        _ => "Approval needed".to_owned(),
    };
    let target = raw_path
        .map(|p| shorten_path(p, cwd))
        .or_else(|| {
            let t = req.title.trim();
            if t.is_empty() || t == "Permission requested" {
                req.name.as_deref().map(humanize_key)
            } else {
                Some(clean_file_title(t, cwd).unwrap_or_else(|| t.to_owned()))
            }
        });
    let file_link = resolve_file_link(raw_path, &req.title, cwd, None);

    let body = match req.raw_input.as_ref() {
        Some(serde_json::Value::Object(map)) => {
            let mut pairs = Vec::new();
            for (k, v) in map {
                // Skip the path key if it is already shown as the header target.
                if raw_path.is_some()
                    && matches!(k.to_ascii_lowercase().as_str(), "path" | "file_path" | "targetfile" | "target_file" | "filename")
                {
                    continue;
                }
                if let Some(formatted) = format_field_value(v, cwd) {
                    pairs.push((humanize_key(k), formatted));
                }
            }
            if pairs.is_empty() { PermissionBody::None } else { PermissionBody::Fields(pairs) }
        }
        Some(serde_json::Value::String(s)) if !s.trim().is_empty() => {
            PermissionBody::Text(truncate_preview_text(s, 24, 1600))
        }
        _ => match req.detail.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            Some(d) => PermissionBody::Text(truncate_preview_text(d, 24, 1600)),
            None => PermissionBody::None,
        },
    };

    PermissionView { icon, action_label, target, file_link, badges: Vec::new(), body }
}

fn permission_option_hint(opt: &PermissionOption, all: &[PermissionOption]) -> Option<&'static str> {
    let lower = opt.name.to_ascii_lowercase();
    match opt.kind.as_str() {
        "allow_always" if !lower.contains("always") && !lower.contains("session") && !lower.contains("all") => {
            Some("for this session")
        }
        "reject_always" if !lower.contains("always") && !lower.contains("never") => Some("always decline"),
        "allow_once"
            if all.iter().any(|o| o.kind == "allow_always")
                && !lower.contains("once")
                && !lower.contains("this") =>
        {
            Some("this time")
        }
        _ => None,
    }
}

/// Permission card matching `palette/cards.rs::choice_card`, with structured
/// action headers, unified diffs, command blocks, and clickable file paths.
fn permission_bar(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let perm = live.permission;
    let cwd = live.cwd.clone();
    dynamic(move || {
        let req = perm.get()?;
        let live_cancel = live.clone();
        let vm = describe_permission(&req, &cwd);

        let icon = vm.icon;
        let mut header = view()
            .flex_row()
            .items_center()
            .gap_2()
            .px_3()
            .pt(px(10.0))
            .pb_2()
            .child(chip("✋", vm.action_label.clone(), warning))
            .child(
                svg(ImageSrc::svg_markup(icon.svg()))
                    .w(px(14.0))
                    .h(px(14.0))
                    .flex_shrink_0()
                    .text_color(move || Hsla::from(rgb(icon.color(&theme::current().vars)))),
            );

        if let Some(target) = vm.target {
            if let Some((abs, line_no, col_no)) = vm.file_link {
                let open_cwd = cwd.clone();
                header = header.child(
                    text(target)
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .font_family(terminals::font_family())
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .underline()
                        .cursor_pointer()
                        .text_color(move || Hsla::from(rgb(theme::current().vars.info)))
                        .on_press(move || open_file_in_rivet(shell, &open_cwd, &abs, line_no, col_no)),
                );
            } else {
                header = header.child(
                    text(target)
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .font_family(terminals::font_family())
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(FG)),
                );
            }
        } else {
            header = header.child(view().flex_1());
        }

        if !vm.badges.is_empty() {
            let mut badge_row = view().flex_row().items_center().gap_1().flex_shrink_0();
            for badge in vm.badges {
                badge_row = match badge.tone {
                    PermissionBadgeTone::Added => badge_row.child(
                        text(badge.label)
                            .font_family(terminals::font_family())
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(success()),
                    ),
                    PermissionBadgeTone::Removed => badge_row.child(
                        text(badge.label)
                            .font_family(terminals::font_family())
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(error_tone()),
                    ),
                    PermissionBadgeTone::Danger => badge_row.child(
                        view()
                            .rounded_full()
                            .px_2()
                            .py(px(1.0))
                            .bg(rgba(0xf8717126))
                            .child(
                                text(badge.label)
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(error_tone()),
                            ),
                    ),
                    PermissionBadgeTone::Muted => badge_row.child(
                        text(badge.label)
                            .font_family(terminals::font_family())
                            .text_size(px(10.0))
                            .text_color(faint()),
                    ),
                };
            }
            header = header.child(badge_row);
        }

        let mut card = view()
            .w_full()
            .rounded(px(RADIUS))
            .overflow_hidden()
            .bg(move || panel())
            .border_1()
            .border_color(warning())
            .child(header);

        match vm.body {
            PermissionBody::None => {}
            PermissionBody::Diff(rows) => {
                let mut list = view().w_full().py_1();
                for row in rows {
                    list = match row {
                        DiffRow::Removed(line_text) => list.child(
                            view().w_full().px_3().py(px(1.0)).bg(rgba(0xf871711a)).child(
                                text(format!("- {line_text}"))
                                    .font_family(terminals::font_family())
                                    .text_size(px(11.0))
                                    .line_height(px(17.0))
                                    .text_color(error_tone()),
                            ),
                        ),
                        DiffRow::Added(line_text) => list.child(
                            view().w_full().px_3().py(px(1.0)).bg(rgba(0x98c3791a)).child(
                                text(format!("+ {line_text}"))
                                    .font_family(terminals::font_family())
                                    .text_size(px(11.0))
                                    .line_height(px(17.0))
                                    .text_color(success()),
                            ),
                        ),
                        DiffRow::Context(line_text) => list.child(
                            view().w_full().px_3().py(px(1.0)).child(
                                text(format!("  {line_text}"))
                                    .font_family(terminals::font_family())
                                    .text_size(px(11.0))
                                    .line_height(px(17.0))
                                    .text_color(muted()),
                            ),
                        ),
                        DiffRow::Separator(msg) => list.child(
                            view().w_full().px_3().py(px(2.0)).child(
                                text(msg)
                                    .font_family(terminals::font_family())
                                    .text_size(px(10.0))
                                    .text_color(faint()),
                            ),
                        ),
                    };
                }
                card = card.child(
                    scroll()
                        .max_h(px(220.0))
                        .border_t_1()
                        .border_color(line())
                        .child(list),
                );
            }
            PermissionBody::Command { command, cwd: cmd_cwd } => {
                let mut col = view().w_full().px_3().py_2().gap_1();
                if let Some(dir) = cmd_cwd {
                    col = col.child(
                        text(format!("in {dir}"))
                            .font_family(terminals::font_family())
                            .text_size(px(10.0))
                            .text_color(faint()),
                    );
                }
                col = col.child(
                    text(format!("$ {command}"))
                        .font_family(terminals::font_family())
                        .text_size(px(11.5))
                        .line_height(px(17.0))
                        .text_color(rgb(FG)),
                );
                card = card.child(scroll().max_h(px(180.0)).border_t_1().border_color(line()).child(col));
            }
            PermissionBody::FilePreview { lines, total_lines, is_addition } => {
                let mut list = view().w_full().py_1();
                let prefix = if is_addition { "+ " } else { "" };
                let color = if is_addition { success() } else { muted() };
                for line_text in &lines {
                    let row = view().w_full().px_3().py(px(1.0)).child(
                        text(format!("{prefix}{line_text}"))
                            .font_family(terminals::font_family())
                            .text_size(px(11.0))
                            .line_height(px(17.0))
                            .text_color(color),
                    );
                    list = list.child(if is_addition { row.bg(rgba(0x98c37912)) } else { row });
                }
                if total_lines > lines.len() {
                    let extra = total_lines - lines.len();
                    list = list.child(
                        view().w_full().px_3().py(px(2.0)).child(
                            text(format!("… {} more {}", extra, if extra == 1 { "line" } else { "lines" }))
                                .font_family(terminals::font_family())
                                .text_size(px(10.0))
                                .text_color(faint()),
                        ),
                    );
                }
                card = card.child(scroll().max_h(px(220.0)).border_t_1().border_color(line()).child(list));
            }
            PermissionBody::Fields(pairs) => {
                let mut col = view().w_full().px_3().py_2().gap(px(6.0));
                for (k, v) in pairs {
                    col = col.child(
                        view()
                            .w_full()
                            .gap(px(1.0))
                            .child(text(k).text_size(px(10.0)).font_weight(FontWeight::MEDIUM).text_color(faint()))
                            .child(
                                text(v)
                                    .font_family(terminals::font_family())
                                    .text_size(px(11.0))
                                    .line_height(px(16.0))
                                    .text_color(muted()),
                            ),
                    );
                }
                card = card.child(scroll().max_h(px(200.0)).border_t_1().border_color(line()).child(col));
            }
            PermissionBody::Text(detail) => {
                card = card.child(
                    scroll()
                        .max_h(px(200.0))
                        .border_t_1()
                        .border_color(line())
                        .px_3()
                        .py_2()
                        .child(
                            text(detail)
                                .font_family(terminals::font_family())
                                .text_size(px(11.0))
                                .line_height(px(17.0))
                                .text_color(muted()),
                        ),
                );
            }
        }

        for (idx, opt) in req.options.iter().enumerate() {
            let live_opt = live.clone();
            let opt_id = opt.option_id.clone();
            let tone = if opt.kind.starts_with("allow") {
                success()
            } else if opt.kind.starts_with("reject") {
                error_tone()
            } else {
                rgb(0x38bdf8)
            };
            let hint = permission_option_hint(opt, &req.options);
            let mut row = view()
                .w_full()
                .flex_row()
                .items_center()
                .gap_2()
                .px_3()
                .py(px(6.0))
                .border_t_1()
                .border_color(line())
                .cursor_pointer()
                .hover(|s| s.bg(rgba(0xffffff1a)))
                .on_press(move || answer_permission(shell, id, &live_opt, Some(&opt_id)))
                .child(
                    view()
                        .h(px(20.0))
                        .min_w(px(20.0))
                        .items_center()
                        .justify_center()
                        .rounded_md()
                        .border_1()
                        .border_color(line())
                        .bg(move || panel())
                        .px_1()
                        .child(text((idx + 1).to_string()).text_size(px(10.0)).font_weight(FontWeight::BOLD).text_color(tone)),
                )
                .child(text(opt.name.clone()).text_size(px(12.0)).font_weight(FontWeight::SEMIBOLD).text_color(rgb(FG)));
            if let Some(h) = hint {
                row = row.child(text(h).text_size(px(11.0)).text_color(faint()));
            }
            card = card.child(row);
        }
        card = card.child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .gap_2()
                .px_3()
                .py(px(6.0))
                .border_t_1()
                .border_color(line())
                .cursor_pointer()
                .hover(|s| s.bg(rgba(0xffffff1a)))
                .on_press(move || answer_permission(shell, id, &live_cancel, None))
                .child(
                    view()
                        .h(px(20.0))
                        .min_w(px(20.0))
                        .items_center()
                        .justify_center()
                        .rounded_md()
                        .border_1()
                        .border_color(line())
                        .bg(move || panel())
                        .px_1()
                        .child(text("Esc").text_size(px(9.0)).font_weight(FontWeight::MEDIUM).text_color(faint())),
                )
                .child(text("Cancel").text_size(px(11.0)).font_weight(FontWeight::MEDIUM).text_color(muted()))
                .child(text("Abort request").text_size(px(11.0)).text_color(faint())),
        );
        Some(card)
    })
}

/// Simple stacked option picker for ACP elicitations and `ask_question` prompts.
/// All questions are stacked inside one understated card navigated with ↑/↓ and Enter.
fn question_bar(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let question = live.question;
    let prompt_key = computed(move || question.with(|q| q.as_ref().map(|p| p.key)));
    dynamic(move || {
        let _key = prompt_key.get()?;
        let initial = question.get_untracked()?;
        let has_multi = initial.has_multi_select();
        let submit_idx = initial.option_row_count();

        let mut sections = view().w_full().gap(px(18.0));
        let mut flat = 0_usize;

        for (q_idx, item) in initial.questions.iter().enumerate() {
            let mut section = view().w_full().gap(px(8.0));
            if !item.prompt.is_empty() {
                let mut heading = view().w_full().flex_row().items_baseline().gap_2().px(px(10.0));
                heading = heading.child(
                    text(item.prompt.clone())
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(14.0))
                        .line_height(px(20.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(FG)),
                );
                if item.multi_select {
                    heading = heading.child(text("multi").text_size(px(11.0)).text_color(faint()));
                }
                section = section.child(heading);
            }

            let mut list = view().w_full().gap(px(6.0));
            for (opt_idx, opt) in item.options.iter().enumerate() {
                let flat_idx = flat;
                flat += 1;
                let live_hover = live.clone();
                let live_click = live.clone();

                let mut label_col = view().flex_1().min_w(px(0.0)).gap(px(2.0)).child(
                    text(opt.label.clone())
                        .text_size(px(13.5))
                        .line_height(px(20.0))
                        .text_color(move || {
                            let active = question.with(|q| {
                                q.as_ref()
                                    .is_some_and(|p| p.cursor == flat_idx || p.is_selected(q_idx, opt_idx))
                            });
                            if active { rgb(FG) } else { muted() }
                        }),
                );
                if let Some(desc) = opt.description.as_ref() {
                    label_col = label_col.child(
                        text(desc.clone())
                            .text_size(px(12.0))
                            .line_height(px(17.0))
                            .text_color(faint()),
                    );
                }

                let radio = view()
                    .w(px(15.0))
                    .h(px(15.0))
                    .mt(px(2.5))
                    .flex_shrink_0()
                    .rounded_full()
                    .border_1()
                    .items_center()
                    .justify_center()
                    .border_color(move || {
                        let (sel, cur) = question.with(|q| {
                            q.as_ref()
                                .map_or((false, false), |p| (p.is_selected(q_idx, opt_idx), p.cursor == flat_idx))
                        });
                        if sel {
                            Hsla::from(rgb(theme::current().vars.accent))
                        } else if cur {
                            Hsla::from(rgba(0xffffff59))
                        } else {
                            Hsla::from(rgba(0xffffff33))
                        }
                    })
                    .child(view().w(px(7.0)).h(px(7.0)).rounded_full().bg(move || {
                        let sel = question.with(|q| q.as_ref().is_some_and(|p| p.is_selected(q_idx, opt_idx)));
                        if sel {
                            Hsla::from(rgb(theme::current().vars.accent))
                        } else {
                            Hsla::from(rgba(0x00000000))
                        }
                    }));

                let row = view()
                    .w_full()
                    .flex_row()
                    .items_start()
                    .gap(px(10.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .bg(move || {
                        let is_cur = question.with(|q| q.as_ref().is_some_and(|p| p.cursor == flat_idx));
                        if is_cur { rgba(0xffffff1a) } else { rgba(0x00000000) }
                    })
                    .on_mouse_enter(move |_: &_| set_question_cursor(&live_hover, flat_idx))
                    .on_press(move || activate_question_option(shell, id, &live_click, q_idx, opt_idx))
                    .child(radio)
                    .child(label_col);

                list = list.child(row);
            }

            section = section.child(list);
            sections = sections.child(section);
        }

        if has_multi {
            let live_hover = live.clone();
            let live_submit = live.clone();
            sections = sections.child(
                view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .gap(px(10.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded(px(8.0))
                    .cursor_pointer()
                    .bg(move || {
                        let is_cur = question.with(|q| q.as_ref().is_some_and(|p| p.cursor == submit_idx));
                        if is_cur { rgba(0xffffff1a) } else { rgba(0xffffff0a) }
                    })
                    .on_mouse_enter(move |_: &_| set_question_cursor(&live_hover, submit_idx))
                    .on_press(move || {
                        set_question_cursor(&live_submit, submit_idx);
                        activate_question_cursor(shell, id, &live_submit);
                    })
                    .child(
                        text("↵")
                            .w(px(15.0))
                            .flex_shrink_0()
                            .text_center()
                            .text_size(px(12.0))
                            .text_color(move || Hsla::from(rgb(theme::current().vars.accent))),
                    )
                    .child(
                        text("Submit")
                            .text_size(px(13.5))
                            .line_height(px(20.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(FG)),
                    ),
            );
        }

        let hint = if has_multi {
            "↑↓ move · ↵ toggle · esc dismiss"
        } else {
            "↑↓ move · ↵ select · esc dismiss"
        };

        Some(
            view()
                .w_full()
                .rounded(px(RADIUS))
                .overflow_hidden()
                .bg(rgba(0x00000059))
                .border_1()
                .border_color(rgba(0xffffff14))
                .child(
                    scroll()
                        .max_h(px(420.0))
                        .child(
                            view()
                                .w_full()
                                .p(px(16.0))
                                .gap(px(14.0))
                                .child(sections)
                                .child(
                                    text(hint)
                                        .px(px(10.0))
                                        .pt(px(2.0))
                                        .text_size(px(11.0))
                                        .text_color(faint()),
                                ),
                        ),
                ),
        )
    })
}

fn error_bar(error: Signal<Option<String>>) -> impl IntoElement {
    dynamic(move || {
        let msg = error.get()?;
        Some(
            view()
                .w_full()
                .rounded(px(RADIUS))
                .px_3()
                .py_2()
                .bg(mix(0xf87171, 0x27272a, 0.3))
                .child(
                    text(msg)
                        .font_family(terminals::font_family())
                        .text_size(px(11.0))
                        .line_height(px(18.0))
                        .text_color(rgb(FG)),
                ),
        )
    })
}

/// Compact 1-line card above the composer showing the next queued prompt while a
/// turn (or startup) is running, matching the composer's width, radius, and background.
fn queued_prompt_bar(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let queued = live.queued_prompts;
    let status = live.status;

    when(
        move || !queued.with(Vec::is_empty),
        move || {
            let live_edit = live.clone();
            let live_send = live.clone();
            let live_remove = live.clone();

            let first_at = queued.with_untracked(|q| q.first().map(|item| item.queued_at_ms));
            let animate = should_animate_prompt(first_at, nsh_core::time::unix_ms(), reduce_motion());

            // Subtle accent pulse whenever additional prompts are queued into an already-visible card.
            let pulse_glow = animated_value(0.0);
            let prev_len = Rc::new(Cell::new(queued.with_untracked(Vec::len)));
            {
                let prev_len = prev_len.clone();
                effect(move || {
                    let len = queued.with(Vec::len);
                    let prev = prev_len.replace(len);
                    if len > prev && !reduce_motion() {
                        pulse_glow.set(1.0);
                        let _ = pulse_glow.timing(0.0, SUBMIT_GLOW_MS, Easing::EaseOut);
                    }
                });
            }
            cleanup(move || pulse_glow.stop());

            let card = view()
                .relative()
                .w_full()
                .flex_row()
                .items_center()
                .gap_2()
                .rounded(px(RADIUS))
                .px_3()
                .py(px(8.0))
                .bg(rgba(0x00000059))
                .overflow_hidden()
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .rounded(px(RADIUS))
                        .border_1()
                        .border_color(move || Hsla::from(rgb(theme::current().vars.accent)).opacity(0.4))
                        .bg(move || Hsla::from(rgb(theme::current().vars.accent)).opacity(0.12))
                        .bind_opacity(&pulse_glow)
                        .pointer_events(PointerEvents::None),
                )
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .cursor_pointer()
                        .on_press(move || {
                            if let Some(front_id) = queued.with_untracked(|q| q.first().map(|item| item.id)) {
                                pull_queued_prompt_to_draft(&live_edit, front_id);
                            }
                        })
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .rounded_full()
                                .px_2()
                                .py(px(2.0))
                                .bg(rgba(0xffffff24))
                                .child(
                                    text("↳")
                                        .flex_shrink_0()
                                        .text_size(px(10.0))
                                        .text_color(move || Hsla::from(rgb(theme::current().vars.accent))),
                                )
                                .child(
                                    text(move || {
                                        let count = queued.with(Vec::len);
                                        if count <= 1 {
                                            SharedString::from("Queued")
                                        } else {
                                            SharedString::from(format!("Queued · {count}"))
                                        }
                                    })
                                    .number_of_lines(1)
                                    .text_size(px(10.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .tabular_nums()
                                    .text_color(muted()),
                                ),
                        )
                        .child(
                            text(move || {
                                queued.with(|q| {
                                    q.first()
                                        .map(|item| SharedString::from(queued_prompt_preview(&item.text, &item.attachments)))
                                        .unwrap_or_default()
                                })
                            })
                            .flex_1()
                            .min_w(px(0.0))
                            .number_of_lines(1)
                            .font_family(terminals::font_family())
                            .text_size(move || px(shell.font_size_tracked()))
                            .text_color(rgb(FG)),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink_0()
                        .child(when(
                            move || status.get() == AgentStatus::Idle,
                            move || {
                                let live_send = live_send.clone();
                                view()
                                    .w(px(22.0))
                                    .h(px(22.0))
                                    .items_center()
                                    .justify_center()
                                    .rounded_full()
                                    .bg(rgb(FG))
                                    .cursor_pointer()
                                    .on_press(move || {
                                        dispatch_next_queued(shell, id, &live_send);
                                    })
                                    .child(
                                        text("↑")
                                            .text_size(px(12.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(move || rgb(theme::current().xterm.background)),
                                    )
                            },
                        ))
                        .child(
                            view()
                                .w(px(22.0))
                                .h(px(22.0))
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .cursor_pointer()
                                .hover(|s| s.bg(rgba(0xffffff1f)))
                                .on_press(move || {
                                    if let Some(front_id) = queued.with_untracked(|q| q.first().map(|item| item.id)) {
                                        remove_queued_prompt(&live_remove, front_id);
                                    }
                                })
                                .child(
                                    text("×")
                                        .text_size(px(13.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(muted()),
                                ),
                        ),
                );

            if animate {
                let progress = animated_value(0.0);
                let offset_y = progress.interpolate(&[0.0, 1.0], &[QUEUE_ENTER_OFFSET_Y, 0.0]);
                let scale = progress.interpolate(&[0.0, 1.0], &[0.98, 1.0]);
                let _ = progress.timing(1.0, QUEUE_ENTER_MS, Easing::Bezier(0.16, 1.0, 0.3, 1.0));
                cleanup(move || progress.stop());
                card.bind_opacity(&progress)
                    .bind_translate_y(&offset_y)
                    .bind_scale(&scale)
            } else {
                card
            }
        },
    )
}

/// Floating dark composer box + inline attachments + circular send/stop button
/// + Bolt block caret matching `src/hub/palette/`.
fn composer(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let height = signal(44.0_f32);
    let composer_h = signal(88.0_f32);
    let focused = signal(false);
    let collapsed = signal(true);
    let selection = signal((0_usize, 0_usize));
    let caret = computed(move || selection.get().0);
    let caret_at = signal((0.0_f32, 0.0_f32, 0.0_f32));
    let force_sel = signal_with((0_u32, 0_u32), SignalEquals::Never);
    let input_ref = element_ref();
    let sel = signal(0_usize);
    let dismissed = signal(None::<usize>);

    let agent_name = live.agent_name;
    let model = live.model;
    let modes = live.modes;
    let usage = live.usage;
    let mode_menu_open = signal(false);
    let draft = live.draft;
    let attachments = live.attachments;
    let commands = live.commands;
    let status = live.status;
    let question = live.question;
    let submit_pulse = live.submit_pulse;
    let focus_composer = live.focus_composer;
    let cwd_for_keys = live.cwd.clone();
    let hub_ctx = use_context::<crate::hub::Hub>();

    // Focus the composer input when a queued prompt is pulled back for editing.
    {
        let last_focus = Rc::new(Cell::new(focus_composer.get_untracked()));
        effect(move || {
            let seq = focus_composer.get();
            if seq == last_focus.get() {
                return;
            }
            last_focus.set(seq);
            let units = draft.with_untracked(|d| utf16_of(d, d.len()));
            selection.set((units as usize, units as usize));
            force_sel.set((units, units));
            input_ref.focus();
        });
    }

    // Tactile submit feedback: brief accent glow across the composer and a
    // crisp button scale pulse whenever a prompt is sent or queued.
    let submit_glow = animated_value(0.0);
    let btn_scale = animated_value(1.0);
    let last_pulse = Rc::new(Cell::new(submit_pulse.get_untracked().0));
    let pulse_anim: Rc<RefCell<Option<Animation>>> = Rc::new(RefCell::new(None));
    {
        let last_pulse = last_pulse.clone();
        let pulse_anim = pulse_anim.clone();
        effect(move || {
            let (n, direct_send) = submit_pulse.get();
            if n == last_pulse.get() {
                return;
            }
            last_pulse.set(n);
            if reduce_motion() {
                return;
            }
            submit_glow.set(1.0);
            let _ = submit_glow.timing(0.0, SUBMIT_GLOW_MS, Easing::EaseOut);
            if direct_send {
                if let Some(prev) = pulse_anim.borrow_mut().take() {
                    prev.stop();
                }
                let pop = Animation::sequence([
                    Animation::timing(&btn_scale, 0.86, Timing::new(70.0, Easing::EaseOut)),
                    Animation::timing(&btn_scale, 1.0, Timing::new(150.0, Easing::Bezier(0.16, 1.0, 0.3, 1.0))),
                ]);
                let _ = pop.start();
                *pulse_anim.borrow_mut() = Some(pop);
            }
        });
    }
    cleanup(move || {
        if let Some(anim) = pulse_anim.borrow_mut().take() {
            anim.stop();
        }
        submit_glow.stop();
        btn_scale.stop();
    });

    let menu = computed(move || {
        let v = draft.get();
        let at = byte_of(&v, caret.get()).min(v.len());
        commands.with(|cmds| slash_suggestions(&v, at, cmds))
    });
    let open = computed(move || {
        let m = menu.get()?;
        (focused.get() && !m.items.is_empty() && dismissed.get() != Some(m.from)).then_some(m)
    });
    let question_keys_active = computed(move || {
        if !question.with(Option::is_some) || open.get().is_some() || mode_menu_open.get() {
            return false;
        }
        if !draft.with(|d| d.is_empty()) {
            return false;
        }
        if shell.panes_overlay.get() {
            return false;
        }
        if hub_ctx.is_some_and(|h| h.palette_focused.get()) {
            return false;
        }
        shell.directory() == cwd_for_keys && shell.shown(&cwd_for_keys) == Some(id)
    });

    let accept = move |item: &SlashSuggestion| {
        let Some(m) = open.get_untracked() else {
            return;
        };
        let v = draft.get_untracked();
        let at = byte_of(&v, caret.get_untracked()).min(v.len());
        let next = format!("{}{}{}", &v[..m.from], item.insert, &v[at..]);
        let to = m.from + item.insert.len();
        let units = utf16_of(&next, to);
        draft.set(next);
        selection.set((units as usize, units as usize));
        force_sel.set((units, units));
        dismissed.set(None);
        sel.set(0);
        input_ref.focus();
    };

    let send_submit = Rc::new({
        let live = live.clone();
        move || send_draft(shell, id, &live)
    });
    let send_btn = send_submit.clone();
    let queue_btn = send_submit.clone();
    let esc_live = live.clone();
    let q_down_live = live.clone();
    let q_up_live = live.clone();
    let q_enter_live = live.clone();
    let q_submit_live = live.clone();
    let q_space_live = live.clone();
    let q_esc_live = live.clone();
    let paste_live = live.clone();
    let drop_live = live.clone();
    let remove_live = live.clone();
    let mode_pick_live = live.clone();
    let stop_live = live;

    let has_draft = move || !draft.with(|d| d.trim().is_empty()) || !attachments.with(Vec::is_empty);
    let can_submit = move || status.get() != AgentStatus::Exited && has_draft();
    let is_busy = move || matches!(status.get(), AgentStatus::Running | AgentStatus::Permission);

    // Intercept Cmd+V while the composer has focus so pasted clipboard images
    // attach cleanly with an inline tag + 40×40 preview, while plain text still pastes normally.
    effect(move || {
        if !focused.get() {
            return;
        }
        let live = paste_live.clone();
        on_key_with("cmd+v", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
            let live = live.clone();
            let sel_range = selection.get_untracked();
            spawn(async move {
                handle_paste(&live, sel_range, selection).await;
            });
        });
    });

    // Slash-command autocomplete navigation (Up, Down, Tab, Escape) while the popup is open.
    effect(move || {
        if open.get().is_none() {
            return;
        }
        on_key_with("down", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            let n = open.get_untracked().map_or(1, |m| m.items.len()).max(1);
            sel.update(|s| *s = (*s + 1) % n);
        });
        on_key_with("up", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            let n = open.get_untracked().map_or(1, |m| m.items.len()).max(1);
            sel.update(|s| *s = (*s + n - 1) % n);
        });
        on_key_with("tab", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
            if let Some(m) = open.get_untracked() {
                let item = m.items[sel.get_untracked().min(m.items.len() - 1)].clone();
                accept(&item);
            }
        });
        on_key_with("escape", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
            if let Some(m) = open.get_untracked() {
                dismissed.set(Some(m.from));
            }
        });
    });

    // Dismiss mode picker on Escape.
    effect(move || {
        if !mode_menu_open.get() {
            return;
        }
        on_key_with("escape", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
            mode_menu_open.set(false);
        });
    });

    // Keyboard navigation for the stacked question picker (Up, Down, Enter, Space, Escape).
    effect(move || {
        if !question_keys_active.get() {
            return;
        }
        let live_down = q_down_live.clone();
        on_key_with("down", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            move_question_cursor(&live_down, 1);
        });
        let live_up = q_up_live.clone();
        on_key_with("up", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            move_question_cursor(&live_up, -1);
        });
        let live_esc = q_esc_live.clone();
        on_key_with("escape", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
            dismiss_question(shell, id, &live_esc);
        });
        if question.with(|q| q.as_ref().is_some_and(QuestionPrompt::has_multi_select)) {
            let live_space = q_space_live.clone();
            on_key_with("space", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                toggle_question_cursor(&live_space);
            });
        }
        if !focused.get() {
            let live_enter = q_enter_live.clone();
            on_key_with("enter", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                activate_question_cursor(shell, id, &live_enter);
            });
        }
    });

    view()
        .relative()
        .gap_2()
        .rounded(px(RADIUS))
        .px_2()
        .pt_2()
        .pb(px(6.0))
        .bg(rgba(0x00000059))
        .on_layout(move |b: &Bounds<Points>| composer_h.set(b.size.height.0))
        .on_file_drop(move |ev: &FileDropEvent| {
            let sel_range = selection.get_untracked();
            for uri in &ev.uris {
                attach_image_file_uri(&drop_live, sel_range, uri);
            }
        })
        .child(
            view()
                .absolute()
                .inset_0()
                .rounded(px(RADIUS))
                .border_1()
                .border_color(move || Hsla::from(rgb(theme::current().vars.accent)).opacity(0.45))
                .bg(move || Hsla::from(rgb(theme::current().vars.accent)).opacity(0.12))
                .bind_opacity(&submit_glow)
                .pointer_events(PointerEvents::None),
        )
        .child(when(move || mode_menu_open.get() && open.get().is_none(), move || {
            let live_pick = mode_pick_live.clone();
            view()
                .absolute()
                .bottom(move || px(composer_h.get() + 6.0))
                .left_0()
                .right_0()
                .max_w(px(420.0))
                .rounded(px(RADIUS))
                .overflow_hidden()
                .bg(move || ui_theme().popover)
                .border_1()
                .border_color(move || ui_theme().border)
                .child(dynamic(move || {
                    let m = modes.get()?;
                    let cur = m.current_id.clone();
                    let harness = live_pick.harness.clone();
                    let saved_default = shell.settings.with(|s| crate::acp::default_mode_for(s, &harness));
                    let mut col = view().w_full();
                    for opt in m.available {
                        let active = opt.id == cur;
                        let is_default = saved_default
                            .as_deref()
                            .is_some_and(|d| d.eq_ignore_ascii_case(&opt.id) || d.eq_ignore_ascii_case(&opt.name));
                        let opt_id = opt.id.clone();
                        let opt_id_def = opt.id.clone();
                        let harness_def = harness.clone();
                        let live_opt = live_pick.clone();
                        let live_def = live_pick.clone();
                        let tone = mode_tone(&opt.id);
                        let mut body = view()
                            .flex_1()
                            .min_w(px(0.0))
                            .gap(px(2.0))
                            .child(
                                text(opt.name)
                                    .text_xs()
                                    .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                                    .text_color(if active { rgb(FG) } else { muted() }),
                            );
                        if let Some(desc) = opt.description {
                            body = body.child(
                                text(desc)
                                    .text_size(px(10.0))
                                    .text_color(move || ui_theme().muted_foreground),
                            );
                        }
                        col = col.child(
                            view()
                                .w_full()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .px_3()
                                .py(px(7.0))
                                .bg(move || if active { ui_theme().accent } else { ui_theme().popover.opacity(0.0) })
                                .hover(|s| s.bg(rgba(0xffffff14)))
                                .child(
                                    view()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .cursor_pointer()
                                        .on_press_down(move || {
                                            mode_menu_open.set(false);
                                            set_mode(&live_opt, &opt_id);
                                        })
                                        .child(
                                            text(if active { "✓" } else { " " })
                                                .w(px(12.0))
                                                .flex_shrink_0()
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(tone),
                                        )
                                        .child(body),
                                )
                                .child(
                                    view()
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .px_2()
                                        .py(px(2.0))
                                        .cursor_pointer()
                                        .bg(if is_default { rgba(0xffffff24) } else { rgba(0xffffff0f) })
                                        .hover(|s| s.bg(rgba(0xffffff33)))
                                        .on_press_down(move || {
                                            if is_default {
                                                crate::acp::set_default_mode(shell, &harness_def, None);
                                            } else {
                                                crate::acp::set_default_mode(shell, &harness_def, Some(&opt_id_def));
                                                if !active {
                                                    set_mode(&live_def, &opt_id_def);
                                                }
                                            }
                                        })
                                        .child(
                                            text(if is_default { "default" } else { "set default" })
                                                .text_size(px(9.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if is_default { tone } else { faint() }),
                                        ),
                                ),
                        );
                    }
                    Some(col)
                }))
        }))
        .child(when(move || open.get().is_some(), move || {
            let items = move || open.get().map(|m| m.items).unwrap_or_default();
            view()
                .absolute()
                .bottom(move || px(composer_h.get() + 6.0))
                .left_0()
                .right_0()
                .max_w(px(520.0))
                .rounded(px(RADIUS))
                .overflow_hidden()
                .bg(move || ui_theme().popover)
                .border_1()
                .border_color(move || ui_theme().border)
                .child(
                    scroll()
                        .max_h(px(260.0))
                        .child(each(items, |s| s.name.clone(), move |item, i| {
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .px_3()
                                .py(px(6.0))
                                .bg(move || if sel.get() == i.get() { ui_theme().accent } else { ui_theme().popover.opacity(0.0) })
                                .on_mouse_enter(move |_: &_| sel.set(i.get_untracked()))
                                .on_press_down(move || accept(&item.get_untracked()))
                                .child(
                                    text(move || format!("/{}", item.get().name))
                                        .font_family(terminals::font_family())
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .number_of_lines(1)
                                        .flex_shrink_0()
                                        .text_color(move || Hsla::from(rgb(theme::current().vars.accent))),
                                )
                                .child(dynamic(move || {
                                    let hint = item.get().hint?;
                                    Some(
                                        text(hint)
                                            .font_family(terminals::font_family())
                                            .text_xs()
                                            .number_of_lines(1)
                                            .flex_shrink_0()
                                            .text_color(faint()),
                                    )
                                }))
                                .child(
                                    text(move || item.get().description)
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .text_xs()
                                        .number_of_lines(1)
                                        .text_color(move || ui_theme().muted_foreground),
                                )
                        })),
                )
        }))
        .child(
            view()
                .relative()
                .w_full()
                .overflow_hidden()
                .child(
                    view()
                        .absolute()
                        .top_0()
                        .left_0()
                        .right_0()
                        .px(px(10.0))
                        .py(px(8.0))
                        .pointer_events(PointerEvents::None)
                        .child(dynamic(move || {
                            let v = draft.get();
                            let sz = shell.font_size_tracked();
                            if v.is_empty() {
                                return view().into_element();
                            }
                            untracked(|| paint_tagged_text(&v, sz, None, None))
                        })),
                )
                .child(block_caret(shell, draft, caret, caret_at, focused, collapsed))
                .child(
                    input()
                        .element_ref(&input_ref)
                        .multiline(true)
                        .submit_behavior(SubmitBehavior::Submit)
                        .value(move || draft.get())
                        .on_change(move |t: &str| {
                            draft.set(t.to_owned());
                            dismissed.set(None);
                            mode_menu_open.set(false);
                            sel.set(0);
                            prune_removed_tags(t, attachments);
                        })
                        .on_submit({
                            let send_submit = send_submit.clone();
                            let q_submit_live = q_submit_live.clone();
                            move |_: &str| {
                                if let Some(m) = open.get_untracked() {
                                    let item = m.items[sel.get_untracked().min(m.items.len() - 1)].clone();
                                    let v = draft.get_untracked();
                                    let at = byte_of(&v, caret.get_untracked()).min(v.len());
                                    let typed = v[m.from.min(at)..at].trim();
                                    let exact = format!("/{}", item.name);
                                    if typed != exact {
                                        accept(&item);
                                        return;
                                    }
                                }
                                if question_keys_active.get_untracked() {
                                    activate_question_cursor(shell, id, &q_submit_live);
                                    return;
                                }
                                send_submit();
                            }
                        })
                        .on_focus(move || focused.set(true))
                        .on_blur(move || focused.set(false))
                        .on_selection_change(move |s: &Selection| {
                            selection.set((s.start as usize, s.end as usize));
                            collapsed.set(s.start == s.end);
                            sel.set(0);
                        })
                        .selected_range(move || force_sel.get())
                        .on_caret_move(move |c: &CaretEvent| {
                            caret_at.set((c.bounds.origin.x.0, c.bounds.origin.y.0, c.bounds.size.height.0))
                        })
                        .on_key_press(move |key: &str| {
                            if key == "Escape" {
                                if mode_menu_open.get_untracked() {
                                    mode_menu_open.set(false);
                                } else if let Some(m) = open.get_untracked() {
                                    dismissed.set(Some(m.from));
                                } else if question.with_untracked(Option::is_some) {
                                    dismiss_question(shell, id, &esc_live);
                                } else if matches!(status.get_untracked(), AgentStatus::Running | AgentStatus::Permission)
                                    && (nsh_core::time::unix_ms() - esc_live.last_question_dismiss_ms.get()) > 150.0
                                {
                                    cancel_turn(shell, id, &esc_live);
                                }
                            }
                        })
                        .on_content_size_change(move |s: &Size<Points>| height.set((s.height.0 + 16.0).clamp(44.0, 160.0)))
                        .auto_focus(true)
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .placeholder(move || {
                            if let Some(is_elicit) = question.with(|q| q.as_ref().map(QuestionPrompt::is_elicitation)) {
                                return if is_elicit {
                                    "Use ↑↓ and Enter above, or Esc to cancel…"
                                } else {
                                    "Use ↑↓ and Enter above, or type a reply…"
                                };
                            }
                            match status.get() {
                                AgentStatus::Starting => "Starting… (type to queue)",
                                AgentStatus::Idle => "Message…",
                                AgentStatus::Running => "Queue a follow-up…",
                                AgentStatus::Permission => "Type option number + Enter, or queue a follow-up…",
                                AgentStatus::Exited => "Session exited",
                            }
                        })
                        .placeholder_color(rgba(0xffffff80))
                        .caret_color(rgba(0xffffff00))
                        .selection_color(rgba(0xffffff40))
                        .text_color(rgba(0xffffff00))
                        .font_family(terminals::font_family())
                        .text_size(move || px(shell.font_size_tracked()))
                        .px(px(10.0))
                        .py(px(8.0))
                        .w_full()
                        .h(move || px(height.get())),
                ),
        )
        .child(when(
            move || !attachments.with(Vec::is_empty),
            move || {
                let live = remove_live.clone();
                attachment_strip(
                    attachments,
                    Some(Rc::new(move |att_id: u64| remove_attachment(&live, att_id))),
                )
            },
        ))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .px_2()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .flex_wrap()
                        .gap_2()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(agent_chip(agent_name))
                        .child(dynamic(move || {
                            let m = model.get()?;
                            Some(chip("◈", m, muted).py(px(4.0)))
                        }))
                        .child(dynamic(move || {
                            let m = modes.get()?;
                            if m.available.len() < 2 {
                                return None;
                            }
                            let label = format!("{} ▾", m.current_name());
                            let tone = mode_tone(&m.current_id);
                            let enabled = !matches!(status.get(), AgentStatus::Starting | AgentStatus::Exited);
                            Some(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .min_w(px(0.0))
                                    .rounded_full()
                                    .px_2()
                                    .py(px(4.0))
                                    .bg(move || if mode_menu_open.get() { rgba(0xffffff38) } else { rgba(0xffffff24) })
                                    .hover(|s| s.bg(rgba(0xffffff33)))
                                    .cursor_pointer()
                                    .opacity(if enabled { 1.0_f32 } else { 0.5_f32 })
                                    .on_press(move || {
                                        if enabled {
                                            mode_menu_open.update(|v| *v = !*v);
                                        }
                                    })
                                    .child(text("◐").flex_shrink(0.0).text_size(px(10.0)).text_color(tone))
                                    .child(
                                        text(label)
                                            .min_w(px(0.0))
                                            .number_of_lines(1)
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(tone),
                                    ),
                            )
                        }))
                        .child(context_usage_chip(usage, model)),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .flex_shrink_0()
                        .child(when(
                            move || is_busy() && has_draft(),
                            move || {
                                let queue_btn = queue_btn.clone();
                                let btn = view()
                                    .w(px(32.0))
                                    .h(px(32.0))
                                    .items_center()
                                    .justify_center()
                                    .rounded_full()
                                    .bg(rgb(FG))
                                    .cursor_pointer()
                                    .on_press(move || queue_btn())
                                    .child(
                                        text("↑")
                                            .text_size(px(16.0))
                                            .font_weight(FontWeight::BOLD)
                                            .text_color(move || rgb(theme::current().xterm.background)),
                                    );
                                if !reduce_motion() {
                                    let p = animated_value(0.0);
                                    let s = p.interpolate(&[0.0, 1.0], &[0.82, 1.0]);
                                    let _ = p.timing(1.0, 150.0, Easing::Bezier(0.16, 1.0, 0.3, 1.0));
                                    cleanup(move || p.stop());
                                    btn.bind_opacity(&p).bind_scale(&s)
                                } else {
                                    btn
                                }
                            },
                        ))
                        .child(
                            view()
                                .flex_shrink_0()
                                .w(px(32.0))
                                .h(px(32.0))
                                .items_center()
                                .justify_center()
                                .rounded_full()
                                .bg(move || if is_busy() { error_tone() } else { rgb(FG) })
                                .opacity(move || if is_busy() || can_submit() { 1.0_f32 } else { 0.4_f32 })
                                .cursor_pointer()
                                .bind_scale(&btn_scale)
                                .on_press(move || {
                                    if is_busy() {
                                        cancel_turn(shell, id, &stop_live);
                                    } else if can_submit() {
                                        send_btn();
                                    }
                                })
                                .child(
                                    text(move || if is_busy() { "■" } else { "↑" })
                                        .text_size(move || if is_busy() { px(12.0) } else { px(16.0) })
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(move || if is_busy() { rgb(FG) } else { rgb(theme::current().xterm.background) }),
                                ),
                        ),
                ),
        )
}

/// A UTF-16 offset (what the input reports) as a byte offset in `s`.
fn byte_of(s: &str, utf16: usize) -> usize {
    let mut units = 0;
    for (i, c) in s.char_indices() {
        if units >= utf16 {
            return i;
        }
        units += c.len_utf16();
    }
    s.len()
}

/// The Bolt/Rivet palette's terminal block caret: white cell one character wide
/// matching the input's line height, inverting the glyph under it to black.
fn block_caret(
    shell: Shell,
    value: Signal<String>,
    caret: Memo<usize>,
    caret_at: Signal<(f32, f32, f32)>,
    focused: Signal<bool>,
    collapsed: Signal<bool>,
) -> impl IntoElement {
    let under = move || {
        let v = value.get();
        let at = byte_of(&v, caret.get()).min(v.len());
        v[at..].chars().next().filter(|c| *c != '\n').map(String::from).unwrap_or_default()
    };
    let font_size = move || shell.font_size_tracked();
    let cell = move || measure_text(&format!("{}px {}", font_size(), terminals::font_family()), "0").0;
    view()
        .absolute()
        .opacity(move || if focused.get() && collapsed.get() && caret_at.get().2 > 0.0 { 1.0_f32 } else { 0.0 })
        .left(move || px(caret_at.get().0))
        .top(move || px(caret_at.get().1))
        .w(move || px(cell()))
        .h(move || px(caret_at.get().2))
        .bg(white())
        .pointer_events(PointerEvents::None)
        .child(
            text(under)
                .font_family(terminals::font_family())
                .text_size(move || px(font_size()))
                .number_of_lines(1)
                .text_color(rgb(0x000000)),
        )
}

/// Rivet-themed Markdown typography and part colors for `nsh_base::text_view`,
/// tracking `theme::current().vars` and `fontSize` live.
fn markdown_parts(shell: Shell) -> TextViewParts {
    let color = |pick: fn(&theme::Vars) -> u32| move || Hsla::from(rgb(pick(&theme::current().vars)));
    let prose = move || shell.font_size_tracked() + 1.0;
    let code_size = move || shell.font_size_tracked();
    TextViewParts::new()
        .part(TextViewPart::Root, move |s| {
            s.font_family(terminals::font_family())
                .text_color(color(|v| v.fg))
                .text_size(move || px(prose()))
                .line_height(move || px(prose() * 1.6))
        })
        .part(TextViewPart::Heading, move |s| {
            s.text_color(color(|v| v.fg)).font_weight(FontWeight::SEMIBOLD)
        })
        .part(TextViewPart::Heading1, move |s| s.text_size(move || px(prose() + 6.0)))
        .part(TextViewPart::Heading2, move |s| s.text_size(move || px(prose() + 4.0)))
        .part(TextViewPart::Heading3, move |s| s.text_size(move || px(prose() + 2.0)))
        .part(TextViewPart::Heading4, move |s| s.text_size(move || px(prose() + 1.0)))
        .part(TextViewPart::Strong, move |s| s.text_color(color(|v| v.fg)).font_weight(FontWeight::SEMIBOLD))
        .part(TextViewPart::Code, move |s| {
            s.font_family(terminals::font_family())
                .text_size(move || px(code_size()))
                .bg(color(|v| v.bg_surface))
                .text_color(color(|v| v.accent))
                .px(px(4.0))
                .py(px(1.0))
                .rounded(px(4.0))
        })
        .part(TextViewPart::CodeBlock, move |s| {
            s.bg(color(|v| v.bg_widget))
                .border_1()
                .border_color(color(|v| v.border))
                .rounded(px(RADIUS))
        })
        .part(TextViewPart::CodeBlockCode, move |s| {
            s.font_family(terminals::font_family())
                .text_size(move || px(code_size()))
                .line_height(move || px(code_size() * terminals::CODE_LINE))
        })
        .part(TextViewPart::Blockquote, move |s| {
            s.border_l_color(color(|v| v.accent)).text_color(color(|v| v.fg_muted))
        })
        .part(TextViewPart::Link, move |s| s.text_color(color(|v| v.info)))
        .part(TextViewPart::Rule, move |s| s.border_t_color(color(|v| v.border)))
        .part(TextViewPart::TableHead, move |s| s.bg(color(|v| v.bg_surface)))
        .part(TextViewPart::TableRow, move |s| s.border_b_color(color(|v| v.border)))
        .part(TextViewPart::ListMarker, move |s| s.text_color(color(|v| v.fg_muted)))
}

/// Inline part styles applied directly over `TextView`'s defaults so backtick
/// code spans and file/web links always render in Rivet's active theme colors.
fn markdown_styles() -> TextViewStyles {
    let v = theme::current().vars;
    let font = FontFamily::new(terminals::font_family());
    let root = ElementStyle::default().with(StyleKey::FontFamily, PropertyValue::FontFamily(Some(font.clone())));
    let code = ElementStyle::default()
        .with(StyleKey::FontFamily, PropertyValue::FontFamily(Some(font)))
        .with(StyleKey::Color, PropertyValue::Color(Some(rgb(v.accent).into())))
        .with(StyleKey::BackgroundColor, PropertyValue::Color(Some(rgb(v.bg_surface).into())))
        .with(StyleKey::BorderRadius, PropertyValue::Points(px(4.0)));

    let link = ElementStyle::default()
        .with(StyleKey::Color, PropertyValue::Color(Some(rgb(v.info).into())))
        .with(
            StyleKey::TextDecorationLine,
            PropertyValue::TextDecoration(Some(TextDecoration { underline: true, line_through: false })),
        )
        .with(StyleKey::Cursor, PropertyValue::Cursor(Cursor::Pointer));

    let mut styles = TextViewStyles::default();
    styles.root = Some(PartStyle(root));
    styles.code = Some(PartStyle(code));
    styles.link = Some(PartStyle(link));
    styles
}

/// Muted Markdown styles for the Thinking card (uses `fg_muted` for prose while
/// keeping themed inline code and clickable underlined file links).
fn thought_markdown_styles(shell: Shell) -> TextViewStyles {
    let v = theme::current().vars;
    let sz = shell.font_size_tracked();
    let mut styles = markdown_styles();
    let root = ElementStyle::default()
        .with(StyleKey::FontFamily, PropertyValue::FontFamily(Some(FontFamily::new(terminals::font_family()))))
        .with(StyleKey::Color, PropertyValue::Color(Some(rgb(v.fg_muted).into())))
        .with(StyleKey::FontSize, PropertyValue::FontSize(Some(px(sz)), None))
        .with(StyleKey::FontStyle, PropertyValue::OptBool(Some(true)));
    styles.root = Some(PartStyle(root));
    styles
}

const FILE_SCHEME: &str = "rivet-file://";

fn handle_link_press(shell: Shell, cwd: &str, url: &str) {
    if let Some((path, line, col)) = decode_file_url(url) {
        open_file_in_rivet(shell, cwd, &path, line, col);
        return;
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        shell.open_web(cwd.to_owned(), url.to_owned());
        return;
    }
    if let Some((path, line, col)) = parse_file_target(url, cwd) {
        open_file_in_rivet(shell, cwd, &path, line, col);
    }
}

fn open_file_in_rivet(shell: Shell, cwd: &str, path: &Path, line: Option<u32>, col: Option<u32>) {
    let select = line.map(|l| {
        let pos = (l.saturating_sub(1), col.unwrap_or(1).saturating_sub(1));
        Select { anchor: pos, head: pos }
    });
    shell.open_editable_at(cwd.to_owned(), path.to_string_lossy().into_owned(), select);
}

fn encode_file_url(path: &Path, line: Option<u32>, col: Option<u32>) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(FILE_SCHEME.len() + raw.len() + 16);
    out.push_str(FILE_SCHEME);
    for b in raw.bytes() {
        match b {
            b'%' | b' ' | b'#' | b'?' | b'(' | b')' | b'[' | b']' => {
                out.push_str(&format!("%{b:02X}"));
            }
            _ => out.push(b as char),
        }
    }
    if let Some(l) = line {
        out.push_str(&format!("?line={l}"));
        if let Some(c) = col {
            out.push_str(&format!("&col={c}"));
        }
    }
    out
}

fn decode_file_url(url: &str) -> Option<(PathBuf, Option<u32>, Option<u32>)> {
    let rest = url.strip_prefix(FILE_SCHEME)?;
    let (encoded_path, query) = rest.split_once('?').map_or((rest, ""), |(p, q)| (p, q));
    let bytes = encoded_path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    decoded.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        decoded.push(bytes[i]);
        i += 1;
    }
    let path_str = String::from_utf8(decoded).ok()?;
    let mut line = None;
    let mut col = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "line" => line = v.parse::<u32>().ok(),
                "col" => col = v.parse::<u32>().ok(),
                _ => {}
            }
        }
    }
    Some((PathBuf::from(path_str), line, col))
}

/// Splits optional `:line`, `:line:col`, `:line-end`, or `#Lline` off `raw`
/// and resolves it against `cwd`, returning `Some` only if the file exists.
fn parse_file_target(raw: &str, cwd: &str) -> Option<(PathBuf, Option<u32>, Option<u32>)> {
    let s = raw.trim().trim_matches(|c| matches!(c, '`' | '"' | '\''));
    if s.is_empty() || s.contains("://") && !s.starts_with("file://") || s.starts_with("mailto:") {
        return None;
    }
    let s = s.strip_prefix("file://").unwrap_or(s);
    let (s, hash_line) = match s.split_once("#L") {
        Some((p, rest)) => {
            let num = rest.split(|c: char| !c.is_ascii_digit()).next().and_then(|d| d.parse::<u32>().ok());
            (p, num)
        }
        None => (s, None),
    };

    let (path_part, line, col) = split_line_col(s);
    let line = line.or(hash_line);
    if path_part.is_empty() || path_part == "." || path_part == ".." {
        return None;
    }
    if !path_part.contains('/') && !path_part.contains('.') {
        return None;
    }
    let candidate = if let Some(rest) = path_part.strip_prefix("~/") {
        dirs::home_dir()?.join(rest)
    } else {
        let p = Path::new(path_part);
        if p.is_absolute() { p.to_path_buf() } else { Path::new(cwd).join(p) }
    };
    candidate.is_file().then_some((candidate, line, col))
}

fn split_line_col(s: &str) -> (&str, Option<u32>, Option<u32>) {
    let Some((prefix, last)) = s.rsplit_once(':') else {
        return (s, None, None);
    };
    if let Some((start, _end)) = last.split_once('-') {
        if let Ok(line) = start.parse::<u32>() {
            return (prefix, Some(line), None);
        }
    }
    if let Ok(n) = last.parse::<u32>() {
        if let Some((p2, prev)) = prefix.rsplit_once(':') {
            if let Ok(line) = prev.parse::<u32>() {
                return (p2, Some(line), Some(n));
            }
        }
        return (prefix, Some(n), None);
    }
    (s, None, None)
}

fn extract_file_from_title(title: &str, cwd: &str) -> Option<(PathBuf, Option<u32>, Option<u32>)> {
    for tok in title.split_whitespace().rev() {
        let cleaned = tok.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';'));
        if let Some(found) = parse_file_target(cleaned, cwd) {
            return Some(found);
        }
    }
    None
}

/// Rewrites existing workspace file references (both `` `path` `` and bare `path`)
/// outside fenced code blocks and existing Markdown links into clickable
/// `rivet-file://` links so `TextView` renders them underlined and colored.
fn linkify_files(markdown: &str, cwd: &str) -> String {
    if cwd.is_empty() || markdown.is_empty() {
        return markdown.to_owned();
    }
    let mut out = String::with_capacity(markdown.len() + 64);
    let mut fence: Option<(char, usize)> = None;

    for segment in markdown.split_inclusive('\n') {
        let (line, nl) = match segment.strip_suffix('\n') {
            Some(l) => (l, "\n"),
            None => (segment, ""),
        };
        let trimmed = line.trim_start();
        if let Some((fc, flen)) = fence {
            out.push_str(line);
            out.push_str(nl);
            let count = trimmed.chars().take_while(|c| *c == fc).count();
            if count >= flen && trimmed[count * fc.len_utf8()..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            let fc = trimmed.chars().next().unwrap();
            let count = trimmed.chars().take_while(|c| *c == fc).count();
            if count >= 3 {
                fence = Some((fc, count));
                out.push_str(line);
                out.push_str(nl);
                continue;
            }
        }
        linkify_line(line, cwd, &mut out);
        out.push_str(nl);
    }
    out
}

fn linkify_line(line: &str, cwd: &str, out: &mut String) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                if let Some(close_bracket) = line[i + 1..].find(']') {
                    let after_bracket = i + 1 + close_bracket + 1;
                    if bytes.get(after_bracket) == Some(&b'(') {
                        if let Some(close_paren) = line[after_bracket + 1..].find(')') {
                            let end = after_bracket + 1 + close_paren + 1;
                            out.push_str(&line[i..end]);
                            i = end;
                            continue;
                        }
                    }
                }
                out.push('[');
                i += 1;
            }
            b'`' => {
                let ticks = bytes[i..].iter().take_while(|b| **b == b'`').count();
                let start = i + ticks;
                let needle = &line[i..start];
                if let Some(rel_end) = line[start..].find(needle) {
                    let end = start + rel_end;
                    let inner = &line[start..end];
                    if ticks == 1 {
                        if let Some((abs, l, c)) = parse_file_target(inner, cwd) {
                            let url = encode_file_url(&abs, l, c);
                            out.push('[');
                            out.push_str(inner);
                            out.push_str("](");
                            out.push_str(&url);
                            out.push(')');
                            i = end + ticks;
                            continue;
                        }
                    }
                    out.push_str(&line[i..end + ticks]);
                    i = end + ticks;
                } else {
                    out.push_str(&line[i..]);
                    break;
                }
            }
            b if is_path_start(b, i.checked_sub(1).and_then(|p| bytes.get(p).copied())) => {
                let start = i;
                let mut end = i;
                while end < bytes.len() && is_path_byte(bytes[end]) {
                    end += 1;
                }
                let raw = &line[start..end];
                let core = raw.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ')' | ']' | '!' | '?' | ':'));
                let suffix = &raw[core.len()..];
                if !core.is_empty() && !core.contains("://") && !core.contains('@') {
                    if let Some((abs, l, c)) = parse_file_target(core, cwd) {
                        let url = encode_file_url(&abs, l, c);
                        out.push('[');
                        out.push_str(core);
                        out.push_str("](");
                        out.push_str(&url);
                        out.push(')');
                        out.push_str(suffix);
                        i = end;
                        continue;
                    }
                }
                out.push_str(raw);
                i = end;
            }
            _ => {
                let ch = line[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
}

fn is_path_start(b: u8, prev: Option<u8>) -> bool {
    let ok_prev = match prev {
        None => true,
        Some(p) => matches!(p, b' ' | b'\t' | b'(' | b'[' | b'"' | b'\'' | b',' | b':' | b';'),
    };
    ok_prev && (b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'~' | b'_'))
}

fn is_path_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'~' | b'#')
}

/// Horizontal row of 40×40px rounded attachment squares (images fill the square;
/// Rivet notes show a centered note icon). When `on_remove` is `Some` (composer),
/// tiles are left-aligned inside a padded row with a compact `×` corner button;
/// when `None` (sent prompt), tiles are right-aligned below the user bubble.
fn attachment_strip(attachments: Signal<Vec<Attachment>>, on_remove: Option<Rc<dyn Fn(u64)>>) -> View {
    let strip = if on_remove.is_some() {
        view().w_full().flex_row().flex_wrap().gap_2().px_2()
    } else {
        view().max_w(px(520.0)).flex_row().flex_wrap().justify_end().gap_2()
    };
    strip
        .child(each(
            move || attachments.get(),
            |a| a.id,
            move |item, _| {
                let att = item.get_untracked();
                let att_id = att.id;
                let remove_cb = on_remove.clone();
                let mut tile = view()
                    .relative()
                    .w(px(40.0))
                    .h(px(40.0))
                    .rounded(px(8.0))
                    .overflow_hidden();
                tile = match att.kind {
                    AttachmentKind::Image { preview_url, .. } => tile.child(
                        image(preview_url)
                            .w(px(40.0))
                            .h(px(40.0))
                            .object_fit(ResizeMode::Cover),
                    ),
                    AttachmentKind::Note { .. } => tile
                        .bg(move || panel())
                        .items_center()
                        .justify_center()
                        .child(
                            svg(ImageSrc::svg_markup(icons::NOTE_SVG))
                                .w(px(20.0))
                                .h(px(20.0))
                                .text_color(move || Hsla::from(rgb(theme::current().vars.accent))),
                        ),
                };
                if let Some(cb) = remove_cb {
                    tile = tile.child(
                        view()
                            .absolute()
                            .top(px(2.0))
                            .right(px(2.0))
                            .w(px(14.0))
                            .h(px(14.0))
                            .rounded_full()
                            .items_center()
                            .justify_center()
                            .bg(rgba(0x000000bf))
                            .hover(|s| s.bg(rgba(0x000000e6)))
                            .cursor_pointer()
                            .on_press(move || cb(att_id))
                            .child(text("×").text_size(px(9.0)).font_weight(FontWeight::BOLD).text_color(rgb(FG))),
                    );
                }
                tile
            },
        ))
}

/// Paints a user message with `[Image #N]` and `[Note: ...]` inline tags styled
/// as subtle themed pills. Pass `line_height: None` in the composer backdrop so
/// it matches multiline `input()`'s natural line metrics on macOS.
fn paint_tagged_text(body: &str, font_size: f32, line_height: Option<f32>, max_lines: Option<u32>) -> AnyElement {
    let v = theme::current().vars;
    let mut out = text("")
        .font_family(terminals::font_family())
        .text_size(px(font_size))
        .text_color(rgb(FG));
    if let Some(lh) = line_height {
        out = out.line_height(px(lh));
    }
    if let Some(lines) = max_lines {
        out = out.number_of_lines(lines);
    }
    let mut pos = 0;
    // Highlight a leading `/command` token in the composer and sent user bubbles.
    let lead = body.len() - body.trim_start_matches([' ', '\t']).len();
    if body[lead..].starts_with('/') {
        let rest = &body[lead + 1..];
        let cmd_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
        if cmd_len > 0 {
            if lead > 0 {
                out = out.child(body[..lead].to_owned());
            }
            let end = lead + 1 + cmd_len;
            let c = rgb(v.accent);
            out = out.child(
                text(body[lead..end].to_owned())
                    .text_color(c)
                    .font_weight(FontWeight::MEDIUM)
                    .bg(Rgba { a: 0.20, ..c })
                    .rounded(px(5.0)),
            );
            pos = end;
        }
    }
    while let Some(rel) = body[pos..].find('[') {
        let start = pos + rel;
        if let Some(close) = body[start + 1..].find(']') {
            let end = start + 1 + close + 1;
            let tok = &body[start..end];
            let pill_tone = if tok.starts_with("[Image #") {
                Some(v.info)
            } else if tok.starts_with("[Note: ") {
                Some(v.accent)
            } else {
                None
            };
            if let Some(hex) = pill_tone {
                if start > pos {
                    out = out.child(body[pos..start].to_owned());
                }
                let c = rgb(hex);
                out = out.child(
                    text(tok.to_owned())
                        .text_color(c)
                        .font_weight(FontWeight::MEDIUM)
                        .bg(Rgba { a: 0.24, ..c })
                        .rounded(px(5.0)),
                );
                pos = end;
                continue;
            }
        }
        out = out.child(body[pos..=start].to_owned());
        pos = start + 1;
    }
    if pos < body.len() {
        out = out.child(body[pos..].to_owned());
    }
    out.into_element()
}

async fn handle_paste(live: &LiveAgent, sel: (usize, usize), selection: Signal<(usize, usize)>) {
    if let Some(img) = clipboard_image().await {
        if let Some((mime, data)) = parse_data_uri(&img.url) {
            attach_image(live, sel, selection, img.url, mime, data);
            return;
        }
    }
    let files = clipboard_files().await;
    let mut attached_any = false;
    for uri in files {
        if attach_image_file_uri(live, selection.get_untracked(), &uri) {
            attached_any = true;
        }
    }
    if attached_any {
        return;
    }
    let pasted = clipboard_string().await;
    if !pasted.is_empty() {
        insert_text_at_selection(live.draft, sel, selection, &pasted);
    }
}

fn attach_image(
    live: &LiveAgent,
    sel: (usize, usize),
    selection: Signal<(usize, usize)>,
    preview_url: String,
    mime_type: String,
    data: String,
) {
    let num = live.next_image_num.get();
    live.next_image_num.set(num + 1);
    let tag = format!("[Image #{num}]");
    live.attachments.update(|list| {
        list.push(Attachment {
            id: next_key(),
            tag: tag.clone(),
            kind: AttachmentKind::Image { preview_url, mime_type, data },
        });
    });
    let snippet = format!("{tag} ");
    insert_text_at_selection(live.draft, sel, selection, &snippet);
}

fn attach_image_file_uri(live: &LiveAgent, sel: (usize, usize), uri: &str) -> bool {
    let path_str = uri.strip_prefix("file://").unwrap_or(uri);
    let decoded = percent_decode(path_str);
    let Ok(bytes) = std::fs::read(&decoded) else { return false };
    let Some(mime) = nsh_clip::image_mime(&bytes) else { return false };
    let preview_url = nsh_clip::data_uri(mime, &bytes);
    let Some((mime_owned, data)) = parse_data_uri(&preview_url) else { return false };
    let num = live.next_image_num.get();
    live.next_image_num.set(num + 1);
    let tag = format!("[Image #{num}]");
    live.attachments.update(|list| {
        list.push(Attachment {
            id: next_key(),
            tag: tag.clone(),
            kind: AttachmentKind::Image { preview_url, mime_type: mime_owned, data },
        });
    });
    live.draft.update(|d| {
        let (start, end) = (sel.0.min(sel.1), sel.0.max(sel.1));
        let a = byte_of(d, start).min(d.len());
        let b = byte_of(d, end).min(d.len());
        let lead = if a > 0 && !d[..a].ends_with(char::is_whitespace) { " " } else { "" };
        d.replace_range(a..b, &format!("{lead}{tag} "));
    });
    true
}

fn insert_text_at_selection(draft: Signal<String>, sel: (usize, usize), selection: Signal<(usize, usize)>, insert: &str) {
    let (start, end) = (sel.0.min(sel.1), sel.0.max(sel.1));
    let mut new_pos = start;
    draft.update(|d| {
        let a = byte_of(d, start).min(d.len());
        let b = byte_of(d, end).min(d.len());
        d.replace_range(a..b, insert);
        new_pos = start + insert.encode_utf16().count();
    });
    selection.set((new_pos, new_pos));
}

fn insert_tag_at_end(draft: &mut String, tag: &str) {
    if !draft.is_empty() && !draft.ends_with(char::is_whitespace) {
        draft.push(' ');
    }
    draft.push_str(tag);
    draft.push(' ');
}

fn remove_attachment(live: &LiveAgent, att_id: u64) {
    let mut removed_tag = None;
    live.attachments.update(|list| {
        if let Some(pos) = list.iter().position(|a| a.id == att_id) {
            removed_tag = Some(list.remove(pos).tag);
        }
    });
    if let Some(tag) = removed_tag {
        live.draft.update(|d| remove_tag_from_draft(d, &tag));
    }
}

fn prune_removed_tags(text: &str, attachments: Signal<Vec<Attachment>>) {
    let stale = attachments.with_untracked(|list| list.iter().any(|a| !text.contains(&a.tag)));
    if stale {
        attachments.update(|list| list.retain(|a| text.contains(&a.tag)));
    }
}

fn remove_tag_from_draft(draft: &mut String, tag: &str) {
    if let Some(at) = draft.find(tag) {
        let mut end = at + tag.len();
        if draft[end..].starts_with(' ') {
            end += 1;
        }
        let mut start = at;
        if start > 0 && end == draft.len() && draft[..start].ends_with(' ') {
            start -= 1;
        }
        draft.replace_range(start..end, "");
    }
}

fn parse_data_uri(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64")?;
    (!mime.is_empty() && !data.is_empty()).then(|| (mime.to_owned(), data.to_owned()))
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

/// Expands note attachments into the text prompt and appends image content blocks.
fn build_prompt_blocks(draft: &str, attachments: &[Attachment]) -> Vec<PromptBlock> {
    let mut text = draft.trim().to_owned();
    let mut extra_notes = Vec::new();
    for att in attachments {
        if let AttachmentKind::Note { name, content } = &att.kind {
            if text == att.tag {
                text = content.clone();
            } else {
                extra_notes.push(format!("<rivet-note name=\"{name}\">\n{content}\n</rivet-note>"));
            }
        }
    }
    if !extra_notes.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&extra_notes.join("\n\n"));
    }
    let mut blocks = Vec::new();
    if !text.is_empty() {
        blocks.push(PromptBlock::Text(text));
    }
    for att in attachments {
        if let AttachmentKind::Image { mime_type, data, .. } = &att.kind {
            blocks.push(PromptBlock::Image {
                mime_type: mime_type.clone(),
                data: data.clone(),
            });
        }
    }
    blocks
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SlashSuggestion {
    name: String,
    description: String,
    hint: Option<String>,
    insert: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SlashMenu {
    from: usize,
    items: Vec<SlashSuggestion>,
}

fn utf16_of(s: &str, byte: usize) -> u32 {
    s[..byte.min(s.len())].encode_utf16().count() as u32
}

/// Matches ACP slash commands when the composer starts with `/<query>` and the
/// caret is still within that command token.
fn slash_suggestions(text: &str, caret_byte: usize, commands: &[SlashCommand]) -> Option<SlashMenu> {
    if commands.is_empty() {
        return None;
    }
    let head = &text[..caret_byte.min(text.len())];
    let trimmed_start = head.trim_start_matches([' ', '\t']);
    let from = head.len() - trimmed_start.len();
    let rest = trimmed_start.strip_prefix('/')?;
    // Stop suggesting once the user moves past the command word into arguments.
    if rest.chars().any(char::is_whitespace) {
        return None;
    }
    let query = rest.to_ascii_lowercase();
    let mut exact = Vec::new();
    let mut prefix = Vec::new();
    let mut contains = Vec::new();
    for cmd in commands {
        let name_lower = cmd.name.to_ascii_lowercase();
        let desc_lower = cmd.description.to_ascii_lowercase();
        let insert = if cmd.hint.is_some() {
            format!("/{} ", cmd.name)
        } else {
            format!("/{}", cmd.name)
        };
        let item = SlashSuggestion {
            name: cmd.name.clone(),
            description: cmd.description.clone(),
            hint: cmd.hint.clone(),
            insert,
        };
        if query.is_empty() {
            prefix.push(item);
        } else if name_lower == query {
            exact.push(item);
        } else if name_lower.starts_with(&query) {
            prefix.push(item);
        } else if name_lower.contains(&query) || desc_lower.contains(&query) {
            contains.push(item);
        }
    }
    prefix.sort_by(|a, b| a.name.cmp(&b.name));
    contains.sort_by(|a, b| a.name.cmp(&b.name));
    let mut items = Vec::new();
    items.extend(exact);
    items.extend(prefix);
    items.extend(contains);
    items.truncate(12);
    (!items.is_empty()).then_some(SlashMenu { from, items })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linkifies_backtick_and_bare_workspace_files_and_skips_code_blocks() {
        let cwd = env!("CARGO_MANIFEST_DIR");
        let md = "Updated `src/agent_tab.rs:42` and Cargo.toml, kept `not_a_file` inline.\n```rust\n// Cargo.toml inside fence\n```\n";
        let linked = linkify_files(md, cwd);
        assert!(linked.contains("[src/agent_tab.rs:42](rivet-file://"), "got: {linked}");
        assert!(linked.contains("?line=42)"), "got: {linked}");
        assert!(linked.contains("[Cargo.toml](rivet-file://"), "got: {linked}");
        assert!(linked.contains("kept `not_a_file` inline"), "got: {linked}");
        assert!(linked.contains("// Cargo.toml inside fence"), "got: {linked}");
        assert!(!linked.contains("// [Cargo.toml]"), "got: {linked}");
    }

    #[test]
    fn roundtrips_encoded_file_urls_with_spaces_and_line_col() {
        let p = PathBuf::from("/tmp/my folder/file (1).rs");
        let url = encode_file_url(&p, Some(12), Some(4));
        assert_eq!(decode_file_url(&url), Some((p, Some(12), Some(4))));
    }

    #[test]
    fn parses_data_uri_and_removes_tags_cleanly() {
        assert_eq!(
            parse_data_uri("data:image/png;base64,iVBORw=="),
            Some(("image/png".into(), "iVBORw==".into()))
        );
        assert_eq!(parse_data_uri("https://example.com/a.png"), None);

        let mut d = "Look at [Image #1] please".to_owned();
        remove_tag_from_draft(&mut d, "[Image #1]");
        assert_eq!(d, "Look at please");

        let mut d2 = "hello".to_owned();
        insert_tag_at_end(&mut d2, "[Note: handoff]");
        assert_eq!(d2, "hello [Note: handoff] ");
        remove_tag_from_draft(&mut d2, "[Note: handoff]");
        assert_eq!(d2, "hello");
    }

    #[test]
    fn builds_prompt_blocks_for_notes_and_images() {
        let note = Attachment {
            id: 1,
            tag: "[Note: design]".into(),
            kind: AttachmentKind::Note { name: "design".into(), content: "Design details here".into() },
        };
        let img = Attachment {
            id: 2,
            tag: "[Image #1]".into(),
            kind: AttachmentKind::Image {
                preview_url: "data:image/png;base64,AAAA".into(),
                mime_type: "image/png".into(),
                data: "AAAA".into(),
            },
        };
        let blocks = build_prompt_blocks("Review [Note: design] and [Image #1]", &[note.clone(), img]);
        assert_eq!(blocks.len(), 2);
        assert!(matches!(&blocks[0], PromptBlock::Text(t) if t.contains("Design details here")));
        assert!(matches!(&blocks[1], PromptBlock::Image { mime_type, data } if mime_type == "image/png" && data == "AAAA"));

        // Standalone note expands verbatim.
        let solo = build_prompt_blocks("[Note: design]", &[note]);
        assert_eq!(solo, vec![PromptBlock::Text("Design details here".into())]);
    }

    #[test]
    fn slash_autocomplete_ranks_exact_then_prefix_then_contains_and_stops_at_space() {
        let cmds = vec![
            SlashCommand { name: "model".into(), description: "Show current model".into(), hint: None },
            SlashCommand { name: "modelpreset".into(), description: "Manage model presets".into(), hint: Some("[name]".into()) },
            SlashCommand { name: "switch".into(), description: "Switch model for session".into(), hint: Some("[model]".into()) },
        ];
        let m = slash_suggestions("/mo", 3, &cmds).unwrap();
        assert_eq!(m.from, 0);
        assert_eq!(m.items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), vec!["model", "modelpreset", "switch"]);
        assert_eq!(m.items[0].insert, "/model");
        assert_eq!(m.items[1].insert, "/modelpreset ");

        let exact = slash_suggestions("/model", 6, &cmds).unwrap();
        assert_eq!(exact.items[0].name, "model");

        // Once a space follows the command name, autocomplete closes.
        assert!(slash_suggestions("/model foo", 10, &cmds).is_none());
        assert!(slash_suggestions("hello /model", 12, &cmds).is_none());
    }

    #[test]
    fn follow_tail_clears_on_scroll_up_and_resumes_at_bottom() {
        // Small upward nudge from the bottom immediately disengages auto-scroll.
        assert!(!next_follow_tail(true, 395.0, 400.0, 1000.0, 600.0));
        // Staying at the top keeps auto-scroll off.
        assert!(!next_follow_tail(false, 0.0, 0.0, 1000.0, 600.0));
        // Jumping away from the bottom (e.g. scrollbar click before prev_y updated) disengages.
        assert!(!next_follow_tail(true, 100.0, 0.0, 1000.0, 600.0));
        // Scrolling back down to within TAIL_SLOP of bottom re-engages.
        assert!(next_follow_tail(false, 385.0, 350.0, 1000.0, 600.0));
        // Rubber-band overscroll past bottom springing back to max_y preserves follow_tail.
        assert!(next_follow_tail(true, 410.0, 425.0, 1000.0, 600.0));
        assert!(next_follow_tail(true, 400.0, 410.0, 1000.0, 600.0));
        // Content shorter than viewport stays pinned.
        assert!(next_follow_tail(false, 0.0, 0.0, 400.0, 600.0));
    }

    #[test]
    fn sticky_prompt_floats_only_after_scrolling_past_last_prompt() {
        // Short first prompt at top padding (y=16, h=38): does not float at scroll 0 or before reaching STICKY_TOP.
        assert!(!should_float_prompt(0.0, 16.0, 38.0));
        assert!(!should_float_prompt(7.5, 16.0, 38.0));
        // Latches seamlessly once scrolled to y - STICKY_TOP (8px) and stays floating beyond it.
        assert!(should_float_prompt(8.0, 16.0, 38.0));
        assert!(should_float_prompt(450.0, 16.0, 38.0));

        // Later prompt further down the thread (y=900, h=38): scrolling above it never floats it.
        assert!(!should_float_prompt(400.0, 900.0, 38.0));
        assert!(!should_float_prompt(891.5, 900.0, 38.0));
        assert!(should_float_prompt(892.0, 900.0, 38.0));
        assert!(should_float_prompt(1400.0, 900.0, 38.0));

        // Tall multi-line prompt (y=900, h=200): lets user read through the full prompt before floating.
        assert!(!should_float_prompt(950.0, 900.0, 200.0));
        assert!(!should_float_prompt(1027.0, 900.0, 200.0));
        assert!(should_float_prompt(1028.0, 900.0, 200.0));

        // Unmeasured prompt never floats.
        assert!(!should_float_prompt(500.0, 16.0, 0.0));
    }

    #[test]
    fn dot_wave_shader_compiles_with_expected_uniforms_and_active_states() {
        let compiled = Shader::compile(DOT_WAVE_WGSL).expect("dot-wave WGSL should compile and validate");
        assert!(!compiled.animated(), "dot-wave clock should be driven by animated phase uniform for cooldown");

        let names: Vec<&str> = compiled.uniforms().iter().map(|u| u.name.as_ref()).collect();
        assert_eq!(names, vec!["fg", "accent", "info", "intensity", "phase"]);

        let mut warnings = Vec::new();
        let values = vec![
            (Arc::from("fg"), nsh_core::shader::UniformValue::from(Hsla::from(rgb(0xdce1ea)))),
            (Arc::from("accent"), nsh_core::shader::UniformValue::from(Hsla::from(rgb(0xe89149)))),
            (Arc::from("info"), nsh_core::shader::UniformValue::from(Hsla::from(rgb(0x5ce1e6)))),
            (Arc::from("intensity"), nsh_core::shader::UniformValue::from(1.0_f32)),
            (Arc::from("phase"), nsh_core::shader::UniformValue::from(123.4_f32)),
        ];
        let _layer = nsh_core::shader::ShaderLayer::new(compiled, &values, &mut warnings);
        assert!(warnings.is_empty(), "unexpected uniform warnings: {warnings:?}");

        // Total load animation lasts exactly 3 seconds.
        assert!((WAVE_TOTAL_MS - 3000.0).abs() < 0.01);

        // Warm-up accelerates from 0 to WAVE_CRUISE_SPEED with C1 continuity.
        let (warm_delta, warm_easing) = wave_phase_segment(0.0, WAVE_CRUISE_SPEED, WAVE_WARMUP_MS);
        assert!((warm_delta - 0.5 * WAVE_CRUISE_SPEED * (WAVE_WARMUP_MS / 1000.0)).abs() < 0.01);
        assert!(matches!(warm_easing, Easing::Bezier(_, y1, _, y2) if y1.abs() < 0.001 && (y2 - 1.0 / 3.0).abs() < 0.001));

        // Cooldown decelerates from WAVE_CRUISE_SPEED to 0 with C1 continuity.
        let (cool_delta, cool_easing) = wave_phase_segment(WAVE_CRUISE_SPEED, 0.0, WAVE_COOLDOWN_MS);
        assert!((cool_delta - 0.5 * WAVE_CRUISE_SPEED * (WAVE_COOLDOWN_MS / 1000.0)).abs() < 0.01);
        assert!(matches!(cool_easing, Easing::Bezier(_, y1, _, y2) if (y1 - 2.0 / 3.0).abs() < 0.001 && (y2 - 1.0).abs() < 0.001));

        // Plays once on initial load, even if ACP already reached Idle right after start.
        let played = Cell::new(false);
        assert!(should_play_load_wave(AgentStatus::Starting, &played, 1000.0, 1020.0));
        assert!(!should_play_load_wave(AgentStatus::Starting, &played, 1000.0, 1050.0));

        let fast_ready = Cell::new(false);
        assert!(should_play_load_wave(AgentStatus::Idle, &fast_ready, 1000.0, 1100.0));
        assert!(!should_play_load_wave(AgentStatus::Idle, &fast_ready, 1000.0, 1150.0));

        // Does not play for stale background tabs or failed spawns.
        let stale = Cell::new(false);
        assert!(!should_play_load_wave(AgentStatus::Idle, &stale, 1000.0, 10_000.0));
        let exited = Cell::new(false);
        assert!(!should_play_load_wave(AgentStatus::Exited, &exited, 1000.0, 1010.0));
    }

    #[test]
    fn resolves_friendly_agent_names_from_harness_and_acp_info() {
        assert_eq!(friendly_agent_name(None, "agy"), "Antigravity");
        assert_eq!(friendly_agent_name(Some("Antigravity ACP Server"), "agy"), "Antigravity");
        assert_eq!(friendly_agent_name(None, "omp"), "Oh My Pi");
        assert_eq!(friendly_agent_name(Some("omp"), "omp"), "Oh My Pi");
        assert_eq!(friendly_agent_name(Some("Claude Code"), "claude-code-acp"), "Claude");
        assert_eq!(friendly_agent_name(None, "opencode"), "OpenCode");
        assert_eq!(friendly_agent_name(Some("Custom Bot ACP Server"), "custom"), "Custom Bot");
        assert_eq!(friendly_agent_name(None, "myagent-acp"), "Myagent");

        assert_ne!(agent_chip_palette("Antigravity"), agent_chip_palette("Oh My Pi"));
        assert_ne!(agent_chip_palette("Oh My Pi"), agent_chip_palette("Claude"));
        assert_eq!(agent_chip_palette("Custom Bot"), agent_chip_palette("custom bot"));
    }

    fn make_perm(
        title: &str,
        name: Option<&str>,
        kind: Option<&str>,
        diffs: Vec<PermissionDiff>,
        raw_input: Option<serde_json::Value>,
    ) -> PermissionRequest {
        let detail = raw_input.as_ref().and_then(|v| serde_json::to_string_pretty(v).ok());
        PermissionRequest {
            request_id: serde_json::json!(1),
            tool_call_id: None,
            title: title.into(),
            name: name.map(str::to_owned),
            kind: kind.map(str::to_owned),
            locations: Vec::new(),
            diffs,
            raw_input,
            detail,
            options: vec![
                PermissionOption { option_id: "allow".into(), name: "Allow".into(), kind: "allow_once".into() },
                PermissionOption { option_id: "deny".into(), name: "Deny".into(), kind: "reject_once".into() },
            ],
        }
    }

    #[test]
    fn describes_edit_file_permission_as_clean_diff_instead_of_raw_json() {
        let cwd = "/Users/crockettty/.p/rivet";
        let req = make_perm(
            "File src/agent_tab.rs",
            None,
            None,
            Vec::new(),
            Some(serde_json::json!({
                "Path": "/Users/crockettty/.p/rivet/src/agent_tab.rs",
                "Target": "fn foo() {\n    let x = 1;\n    println!(\"{x}\");\n}",
                "Replacement": "fn foo() {\n    let x = 2;\n    let y = 3;\n    println!(\"{x} {y}\");\n}"
            })),
        );
        let vm = describe_permission(&req, cwd);
        assert_eq!(vm.action_label, "Edit file");
        assert_eq!(vm.target.as_deref(), Some("src/agent_tab.rs"));
        assert_eq!(
            vm.badges,
            vec![
                PermissionBadge { label: "+3".into(), tone: PermissionBadgeTone::Added },
                PermissionBadge { label: "-2".into(), tone: PermissionBadgeTone::Removed },
            ]
        );
        let PermissionBody::Diff(rows) = vm.body else {
            panic!("expected Diff body, got {:?}", vm.body);
        };
        assert!(rows.contains(&DiffRow::Context("fn foo() {".into())));
        assert!(rows.contains(&DiffRow::Removed("    let x = 1;".into())));
        assert!(rows.contains(&DiffRow::Added("    let x = 2;".into())));
        assert!(rows.contains(&DiffRow::Added("    let y = 3;".into())));
    }

    #[test]
    fn describes_run_command_permission_with_summary_and_sandbox_warning() {
        let cwd = "/Users/crockettty/.p/rivet";
        let req = make_perm(
            "run_command",
            Some("run_command"),
            Some("execute"),
            Vec::new(),
            Some(serde_json::json!({
                "CommandLine": "cargo test --lib",
                "toolSummary": "Unit test execution",
                "BypassSandbox": true,
                "WaitMsBeforeAsync": 5000
            })),
        );
        let vm = describe_permission(&req, cwd);
        assert_eq!(vm.action_label, "Run command");
        assert_eq!(vm.target.as_deref(), Some("Unit test execution"));
        assert_eq!(
            vm.badges,
            vec![PermissionBadge { label: "Outside sandbox".into(), tone: PermissionBadgeTone::Danger }]
        );
        assert_eq!(
            vm.body,
            PermissionBody::Command { command: "cargo test --lib".into(), cwd: None }
        );
    }

    #[test]
    fn describes_write_read_and_generic_permissions_cleanly() {
        let cwd = "/repo";

        // Write / append file
        let write_req = make_perm(
            "File notes.md",
            Some("write_file"),
            Some("edit"),
            Vec::new(),
            Some(serde_json::json!({
                "Path": "/repo/notes.md",
                "Content": "line 1\nline 2\n",
                "Append": true
            })),
        );
        let write_vm = describe_permission(&write_req, cwd);
        assert_eq!(write_vm.action_label, "Append to file");
        assert_eq!(write_vm.target.as_deref(), Some("notes.md"));
        assert_eq!(
            write_vm.badges,
            vec![PermissionBadge { label: "2 lines".into(), tone: PermissionBadgeTone::Muted }]
        );
        assert_eq!(
            write_vm.body,
            PermissionBody::FilePreview {
                lines: vec!["line 1".into(), "line 2".into()],
                total_lines: 2,
                is_addition: true,
            }
        );

        // Read file has compact header and no noisy JSON body
        let read_req = make_perm(
            "File src/lib.rs",
            Some("read_file"),
            Some("read"),
            Vec::new(),
            Some(serde_json::json!({
                "Path": "/repo/src/lib.rs",
                "StartLine": 10,
                "EndLine": 50
            })),
        );
        let read_vm = describe_permission(&read_req, cwd);
        assert_eq!(read_vm.action_label, "Read file");
        assert_eq!(read_vm.target.as_deref(), Some("src/lib.rs"));
        assert_eq!(
            read_vm.badges,
            vec![PermissionBadge { label: "lines 10–50".into(), tone: PermissionBadgeTone::Muted }]
        );
        assert_eq!(read_vm.body, PermissionBody::None);

        // Generic MCP tool renders clean key-value fields
        let mcp_req = make_perm(
            "mcp__rivet__notes_save",
            Some("mcp__rivet__notes_save"),
            None,
            Vec::new(),
            Some(serde_json::json!({
                "noteName": "todo",
                "content": "first line\nsecond line"
            })),
        );
        let mcp_vm = describe_permission(&mcp_req, cwd);
        assert_eq!(mcp_vm.action_label, "MCP tool");
        assert_eq!(
            mcp_vm.body,
            PermissionBody::Fields(vec![
                ("Note name".into(), "todo".into()),
                ("Content".into(), "first line\nsecond line".into()),
            ])
        );
    }

    #[test]
    fn unified_diff_collapses_distant_unchanged_lines() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\n";
        let new = "a\nB\nc\nd\ne\nf\ng\nh\ni\nJ\nk\n";
        let (rows, added, removed) = build_unified_diff(old, new);
        assert_eq!(added, 2);
        assert_eq!(removed, 2);
        assert!(rows.contains(&DiffRow::Separator("···".into())));
        assert!(!rows.contains(&DiffRow::Context("f".into())));
    }

    #[test]
    fn thought_streaming_slices_utf8_and_word_boundaries_progressively() {
        assert_eq!(next_thought_chunk_bytes(""), 0);
        assert_eq!(next_thought_chunk_bytes("short"), 5);

        // Prose snaps cleanly to nearby whitespace and reconstructs identically.
        let prose = "Checking `src/agent_tab.rs` — let's inspect the thinking card and tool tiles…\nNext line here.";
        let mut remaining = prose;
        let mut rebuilt = String::new();
        let mut ticks = 0;
        while !remaining.is_empty() {
            let n = next_thought_chunk_bytes(remaining);
            assert!(n > 0 && n <= remaining.len());
            assert!(remaining.is_char_boundary(n));
            rebuilt.push_str(&remaining[..n]);
            remaining = &remaining[n..];
            ticks += 1;
        }
        assert_eq!(rebuilt, prose);
        assert!(ticks >= 5, "expected multi-tick streaming, got {ticks} ticks");

        // Long unspaced strings still advance cleanly without hanging.
        let long_token = "a".repeat(200);
        let first = next_thought_chunk_bytes(&long_token);
        assert!(first >= THOUGHT_MIN_CHARS_PER_TICK && first < long_token.len());

        // Large bursts adaptively catch up faster than the base rate.
        let burst = "word ".repeat(300);
        let burst_first = next_thought_chunk_bytes(&burst);
        assert!(burst_first > THOUGHT_MIN_CHARS_PER_TICK * 2);
    }

    #[test]
    fn tool_stagger_spaces_simultaneous_and_rapid_tools_one_at_a_time() {
        // First tool ever enters immediately.
        assert_eq!(tool_stagger_wait_ms(1000.0, 0.0), None);
        // Simultaneous tool landing at the same timestamp waits full stagger interval.
        assert_eq!(tool_stagger_wait_ms(1000.0, 1000.0), Some(TOOL_STAGGER_MS as u64));
        // Tool landing 35 ms later waits the remaining 75 ms.
        assert_eq!(tool_stagger_wait_ms(1035.0, 1000.0), Some(75));
        // Sub-millisecond early timer wakeup still waits 1 ms instead of 0.
        assert_eq!(tool_stagger_wait_ms(1000.0 + TOOL_STAGGER_MS - 0.3, 1000.0), Some(1));
        // Once the interval has elapsed, the next tool enters immediately.
        assert_eq!(tool_stagger_wait_ms(1000.0 + TOOL_STAGGER_MS, 1000.0), None);
    }

    #[test]
    fn tool_tile_entrance_animation_runs_only_for_fresh_live_tiles() {
        assert!(should_animate_tool_tile(Some(1000.0), 1016.0, false));
        assert!(!should_animate_tool_tile(Some(1000.0), 1000.0 + TOOL_ENTER_FRESH_MS, false));
        assert!(!should_animate_tool_tile(None, 1016.0, false));
        assert!(!should_animate_tool_tile(Some(1000.0), 1016.0, true));
    }

    #[test]
    fn resolves_and_formats_context_usage_chip_and_tooltip() {
        assert_eq!(format_tokens(0), "0");
        assert_eq!(format_tokens(950), "950");
        assert_eq!(format_tokens(53_000), "53k");
        assert_eq!(format_tokens(53_400), "53.4k");
        assert_eq!(format_tokens(200_000), "200k");
        assert_eq!(format_tokens(1_000_000), "1M");

        // Explicit ACP usage_update (used + size) takes precedence over model fallback.
        let (used, size, pct) = resolve_context_usage(
            Some(ContextUsage { used: 53_000, size: Some(200_000) }),
            Some("gemini-2.5-pro"),
        );
        assert_eq!((used, size), (53_000, Some(200_000)));
        assert!((pct - 0.265).abs() < 0.001);
        assert_eq!(format_context_chip_label(used, size, pct), "27%");
        assert_eq!(format_context_tooltip(used, size, pct), "Context: 53k / 200k tokens (27%)");

        // Missing size falls back to inferred model window when known.
        let (used, size, pct) = resolve_context_usage(
            Some(ContextUsage { used: 100_000, size: None }),
            Some("claude-sonnet-4-5"),
        );
        assert_eq!((used, size), (100_000, Some(200_000)));
        assert_eq!(format_context_chip_label(used, size, pct), "50%");

        // Unknown model with no size shows formatted token count cleanly.
        let (used, size, pct) = resolve_context_usage(
            Some(ContextUsage { used: 12_400, size: None }),
            Some("custom-local-model"),
        );
        assert_eq!((used, size), (12_400, None));
        assert_eq!(format_context_chip_label(used, size, pct), "12.4k");
        assert_eq!(format_context_tooltip(used, size, pct), "Context: 12.4k tokens used");

        // Empty initial state renders 0%.
        let (used, size, pct) = resolve_context_usage(None, None);
        assert_eq!(format_context_chip_label(used, size, pct), "0%");
        assert_eq!(format_context_tooltip(used, size, pct), "Context usage: 0%");

        // Prompt preview collapses newlines and truncates cleanly.
        assert_eq!(prompt_preview("   \n  "), None);
        assert_eq!(prompt_preview("fix  the\nlayout"), Some("fix the layout".into()));
        let long = "x".repeat(100);
        let preview = prompt_preview(&long).unwrap();
        assert_eq!(preview.chars().count(), 80);
        assert!(preview.ends_with('…'));
    }

    #[test]
    fn parses_bracketed_markdown_questions_and_ignores_plain_text() {
        let md = "\
Before implementing the full-width running job card, a few quick design questions:

Which tool calls should use the full-width card?

- [1] (Recommended) Execution & subagent jobs (Bash/shell, Task/subagent, Eval)
- [2] Any tool call while it is Pending or InProgress
- [3] Only shell commands (Bash / run_command / execute)
- [4] Execution, subagent, Web, and MCP tools

What should happen once the job completes or fails?

- [1] (Recommended) Collapse back into a normal 52×52 square tile
- [2] Stay a full-width card (stop loader and show done/failed state)

Which loader style do you want on the card?

- [1] (Recommended) Sweeping top bar (matching Rivet palette job cards)
- [2] Inline spinning ring (matching the ACP chat spinner)
- [3] Both (sweeping top bar + small inline spinner)
";
        let qs = parse_questions_from_markdown(md, false).expect("parsed 3 questions");
        assert_eq!(qs.len(), 3);
        assert_eq!(qs[0].prompt, "Which tool calls should use the full-width card?");
        assert_eq!(qs[0].options.len(), 4);
        assert_eq!(qs[0].options[0].label, "(Recommended) Execution & subagent jobs (Bash/shell, Task/subagent, Eval)");
        assert_eq!(qs[1].prompt, "What should happen once the job completes or fails?");
        assert_eq!(qs[1].options.len(), 2);
        assert_eq!(qs[2].prompt, "Which loader style do you want on the card?");
        assert_eq!(qs[2].options.len(), 3);

        // Plain prose & code blocks should not produce a question picker.
        assert_eq!(parse_questions_from_markdown("Here is a summary:\n- item one\n- item two", false), None);
        assert_eq!(
            parse_questions_from_markdown("Example:\n```\n- [1] foo\n- [2] bar\n```", false),
            None
        );
    }

    #[test]
    fn parses_ask_question_raw_input_and_drives_stacked_arrow_enter_flow() {
        let raw = serde_json::json!({
            "questions": [
                {
                    "question": "Which card scope?",
                    "is_multi_select": false,
                    "options": ["Exec & subagents", "All tools"]
                },
                {
                    "question": "After completion?",
                    "is_multi_select": false,
                    "options": ["Collapse to tile", "Stay full-width"]
                }
            ]
        });
        let qs = parse_questions_from_raw_input(&raw).expect("parsed rawInput");
        let mut prompt = QuestionPrompt::new(QuestionSource::ReplyPrompt, qs);
        assert_eq!(prompt.row_count(), 4);
        assert_eq!(prompt.cursor, 0);

        // Wrap upward from 0 to last option, then back down to option 1 of Q1.
        prompt.move_cursor(-1);
        assert_eq!(prompt.cursor, 3);
        prompt.move_cursor(2);
        assert_eq!(prompt.cursor, 1);

        // Enter on Q1 option 1 selects it and advances cursor to Q2 option 0 (index 2).
        assert!(!prompt.activate_cursor());
        assert_eq!(prompt.selected[0], vec![1]);
        assert_eq!(prompt.cursor, 2);

        // Move down to Q2 option 1 and hit Enter -> all questions answered, submits immediately.
        prompt.move_cursor(1);
        assert!(prompt.activate_cursor());
        assert_eq!(prompt.selected[1], vec![1]);
        assert_eq!(
            prompt.format_reply_text(),
            "1. Which card scope? — All tools\n2. After completion? — Stay full-width"
        );
    }

    #[test]
    fn multi_select_and_boolean_elicitation_toggles_and_builds_json_content() {
        let req = crate::acp::ElicitationRequest {
            request_id: serde_json::json!(42),
            message: "Pick options".into(),
            fields: vec![
                crate::acp::ElicitationField {
                    key: "loaders".into(),
                    label: "Which loaders?".into(),
                    description: None,
                    required: true,
                    kind: ElicitationFieldKind::MultiSelect(vec![
                        crate::acp::ElicitationOption { value: "bar".into(), label: "Top bar".into(), description: None },
                        crate::acp::ElicitationOption { value: "ring".into(), label: "Spinner".into(), description: None },
                    ]),
                },
                crate::acp::ElicitationField {
                    key: "collapse".into(),
                    label: "Collapse when done?".into(),
                    description: None,
                    required: true,
                    kind: ElicitationFieldKind::Boolean,
                },
            ],
        };
        let mut prompt = QuestionPrompt::from_elicitation(req).expect("prompt");
        assert!(prompt.has_multi_select());
        assert_eq!(prompt.row_count(), 5); // 2 + 2 + Submit

        // Toggle both multi-select options with Enter, then pick "No" for boolean.
        assert!(!prompt.activate_cursor()); // toggles "bar"
        prompt.move_cursor(1);
        assert!(!prompt.activate_cursor()); // toggles "ring"
        prompt.move_cursor(2); // "No" (index 3)
        assert!(!prompt.activate_cursor()); // selects No, jumps to Submit (index 4)
        assert_eq!(prompt.cursor, 4);
        assert!(prompt.activate_cursor()); // submits!

        assert_eq!(
            prompt.build_elicitation_content(),
            serde_json::json!({
                "loaders": ["bar", "ring"],
                "collapse": false
            })
        );
    }

    #[test]
    fn describes_job_cards_cleanly_for_bash_task_and_eval() {
        assert!(job_is_running(ToolStatus::Pending));
        assert!(job_is_running(ToolStatus::InProgress));
        assert!(!job_is_running(ToolStatus::Completed));
        assert!(!job_is_running(ToolStatus::Failed));
        assert!(!job_is_running(ToolStatus::Cancelled));

        // Bash with both summary and command shows summary + concise command detail.
        let bash_raw = serde_json::json!({
            "toolSummary": "Unit test execution",
            "CommandLine": "cargo test --lib\necho done"
        });
        assert_eq!(
            describe_job(ToolIcon::Bash, "run_command", Some(&bash_raw)),
            JobSummary {
                headline: "Unit test execution".into(),
                detail: Some("cargo test --lib".into()),
                headline_mono: false,
            }
        );
        assert_eq!(
            job_full_input(ToolIcon::Bash, Some(&bash_raw)).as_deref(),
            Some("cargo test --lib\necho done")
        );

        // Bash with command matching title avoids duplicate detail and uses mono headline.
        let cmd_only = serde_json::json!({ "command": "cargo test --lib" });
        assert_eq!(
            describe_job(ToolIcon::Bash, "Run cargo test --lib", Some(&cmd_only)),
            JobSummary {
                headline: "cargo test --lib".into(),
                detail: None,
                headline_mono: true,
            }
        );
        assert_eq!(job_full_input(ToolIcon::Bash, Some(&cmd_only)), None);

        // Bash with only a colon-prefixed title cleans the prefix.
        assert_eq!(
            describe_job(ToolIcon::Bash, "bash: git status", None),
            JobSummary {
                headline: "git status".into(),
                detail: None,
                headline_mono: true,
            }
        );

        // Generic title without raw input falls back cleanly.
        assert_eq!(
            describe_job(ToolIcon::Bash, "run_command", None),
            JobSummary {
                headline: "Shell command".into(),
                detail: None,
                headline_mono: false,
            }
        );

        // Task subagent shows role and prompt snippet.
        let task_raw = serde_json::json!({
            "Role": "Codebase Researcher",
            "Prompt": "Find all ACP tool rendering paths"
        });
        assert_eq!(
            describe_job(ToolIcon::Task, "invoke_subagent", Some(&task_raw)),
            JobSummary {
                headline: "Codebase Researcher".into(),
                detail: Some("Find all ACP tool rendering paths".into()),
                headline_mono: false,
            }
        );

        // Eval falls back to code snippet in monospace.
        let eval_raw = serde_json::json!({ "code": "sum(range(10))" });
        assert_eq!(
            describe_job(ToolIcon::Eval, "eval", Some(&eval_raw)),
            JobSummary {
                headline: "sum(range(10))".into(),
                detail: None,
                headline_mono: true,
            }
        );
    }

    #[test]
    fn prompt_entrance_animation_runs_only_for_fresh_live_submissions() {
        assert!(should_animate_prompt(Some(1000.0), 1016.0, false));
        assert!(!should_animate_prompt(Some(1000.0), 1000.0 + PROMPT_ENTER_FRESH_MS, false));
        assert!(!should_animate_prompt(None, 1016.0, false));
        assert!(!should_animate_prompt(Some(1000.0), 1016.0, true));
    }

    #[test]
    fn queued_prompt_preview_collapses_lines_and_falls_back_to_attachments() {
        assert_eq!(
            queued_prompt_preview("  first line\n\tsecond   line  ", &[]),
            "first line second line"
        );
        let img = Attachment {
            id: 1,
            tag: "[Image #1]".into(),
            kind: AttachmentKind::Image {
                preview_url: "data:image/png;base64,AAAA".into(),
                mime_type: "image/png".into(),
                data: "AAAA".into(),
            },
        };
        let note = Attachment {
            id: 2,
            tag: "[Note: spec]".into(),
            kind: AttachmentKind::Note { name: "spec".into(), content: "body".into() },
        };
        assert_eq!(queued_prompt_preview("   \n ", &[img, note]), "[Image #1] [Note: spec]");
    }

    #[test]
    fn thread_entries_survive_view_unmount_and_remount_across_workspace_switches() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };
        use crate::{collapse::Collapse, settings::Settings};

        let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
        let mut call_id = 0_u32;
        let mut run_in_core = |core: &mut Core<ApproxTextEngine>, f: Box<dyn FnOnce()>| {
            call_id += 1;
            let f = RefCell::new(Some(f));
            let done = Rc::new(Cell::new(false));
            let done_inner = done.clone();
            core.apply(Op::Rust(RustOp {
                call: call_id,
                run: RustCall::Op(Box::new(move |_| {
                    (f.borrow_mut().take().unwrap())();
                    done_inner.set(true);
                    Ok(Box::new(()) as Box<dyn ToJs>)
                })),
            }))
            .expect("rust op executes cleanly");
            assert!(done.get(), "closure panicked inside reactive runtime");
        };

        let app_owner_cell = Rc::new(Cell::new(Owner::detached()));
        let shell_cell: Rc<Cell<Option<Shell>>> = Rc::new(Cell::new(None));
        let tab_id = 999_001;

        {
            let app_owner_cell = app_owner_cell.clone();
            let shell_cell = shell_cell.clone();
            run_in_core(
                &mut core,
                Box::new(move || {
                    let (app_owner, shell) = create_root(|| Shell {
                        settings: signal(Settings {
                            directory: "/tmp".into(),
                            home: "/tmp".into(),
                            tabs: Vec::new(),
                            pinned: Vec::new(),
                            groups: Vec::new(),
                            group_ids: Default::default(),
                            bookmarks: Default::default(),
                            commands: Default::default(),
                            extra: Default::default(),
                        }),
                        terms: signal(Vec::new()),
                        docs: signal(Vec::new()),
                        webs: signal(Vec::new()),
                        agents: signal(Vec::new()),
                        changes: signal(Vec::new()),
                        settings_tab: signal(None),
                        columns: signal(HashMap::new()),
                        statuses: signal(HashMap::new()),
                        sidebar_open: signal(true),
                        collapse: signal(Collapse::default()),
                        collapse_tick: signal(0),
                        panes_overlay: signal(false),
                        focus_pending: signal(false),
                        key_terminal: signal(None),
                        run_id: signal(0),
                    });
                    app_owner_cell.set(app_owner);
                    shell_cell.set(Some(shell));

                    // Start the session inside a transient UI owner (e.g. notes strip) and then
                    // dispose that owner to simulate switching away from the workspace immediately.
                    let mock_script = r#"
                        while IFS= read -r line; do
                            case "$line" in
                                *'"method":"initialize"'*)
                                    printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-acp"}}}'
                                    ;;
                                *'"method":"session/new"'*)
                                    printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_test"}}'
                                    ;;
                                *'"method":"session/prompt"'*)
                                    printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
                                    ;;
                            esac
                        done
                    "#;
                    let (transient_owner, ()) = create_root(|| {
                        start(
                            shell,
                            tab_id,
                            "/tmp".into(),
                            "/bin/sh".into(),
                            vec!["-c".into(), mock_script.into()],
                            "mock acp".into(),
                            None,
                        );
                    });
                    transient_owner.dispose();
                }),
            );
        }

        // Let the mock ACP handshake finish so the session reaches `Idle`.
        let ready = Rc::new(Cell::new(false));
        for _ in 0..100 {
            core.run_component_tasks();
            let ready_check = ready.clone();
            run_in_core(
                &mut core,
                Box::new(move || {
                    let live = SESSIONS
                        .with(|s| s.borrow().get(&tab_id).cloned())
                        .expect("session registered");
                    if live.status.get_untracked() == AgentStatus::Idle {
                        ready_check.set(true);
                    }
                }),
            );
            if ready.get() {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(ready.get(), "mock ACP session should reach Idle even after caller owner was disposed");

        let app_owner = app_owner_cell.get();
        let shell = shell_cell.get().expect("shell initialized");
        run_in_core(
            &mut core,
            Box::new(move || {
                let live = SESSIONS
                    .with(|s| s.borrow().get(&tab_id).cloned())
                    .expect("session registered");
                assert!(live.owner.is_live(), "session owner must outlive caller owner");

                // Mount #1 (Workspace A): submit first prompt and stream reply/thought/tool
                // while running under the mounted view's owner.
                let (view_owner_1, ()) = create_root(|| {
                    send_prompt_with_attachments(shell, tab_id, "first prompt", Vec::new())
                        .expect("first prompt sends");
                    append_thought(&live, "thinking...".into());
                    append_assistant(&live, "first answer".into());
                    apply_event(
                        shell,
                        tab_id,
                        &live,
                        AcpEvent::ToolCall(ToolCallData {
                            id: "tc_1".into(),
                            title: "Read Cargo.toml".into(),
                            name: Some("read".into()),
                            kind: Some("read".into()),
                            status: ToolStatus::Completed,
                            output: "ok".into(),
                            raw_input: None,
                        }),
                    );
                    live.status.set(AgentStatus::Idle);
                });

                // Switch to Workspace B: view #1 unmounts and disposes its owner.
                view_owner_1.dispose();

                // Switch back to Workspace A (Mount #2): every thread entry signal must still
                // be live and readable, and sending a second prompt must also survive another switch.
                let (view_owner_2, ()) = create_root(|| {
                    let entries = live.entries.get();
                    assert_eq!(entries.len(), 4);
                    match entries[0].kind {
                        EntryKind::User { text, attachments, animate_in } => {
                            assert_eq!(text.get(), "first prompt");
                            assert!(attachments.get().is_empty());
                            assert!(animate_in.get_untracked().is_some());
                            animate_in.set(None);
                        }
                        _ => panic!("expected first entry to be user prompt"),
                    }
                    match entries[1].kind {
                        EntryKind::Thought { text, streaming } => {
                            assert_eq!(text.get(), "thinking...");
                            assert!(!streaming.get());
                        }
                        _ => panic!("expected second entry to be thought"),
                    }
                    match entries[2].kind {
                        EntryKind::Assistant { text, streaming } => {
                            assert_eq!(text.get(), "first answer");
                            assert!(!streaming.get());
                        }
                        _ => panic!("expected third entry to be assistant"),
                    }
                    match entries[3].kind {
                        EntryKind::ToolGroup(group) => {
                            let tools = group.tools.get();
                            assert_eq!(tools.len(), 1);
                            assert_eq!(tools[0].title.get(), "Read Cargo.toml");
                            assert_eq!(group.selected.get(), None);
                        }
                        _ => panic!("expected fourth entry to be tool group"),
                    }

                    // Send a second prompt while mounted in view #2.
                    send_prompt_with_attachments(shell, tab_id, "second prompt", Vec::new())
                        .expect("second prompt sends");
                });

                // Switch away and back again (Mount #3): both prompts remain intact.
                view_owner_2.dispose();
                let (view_owner_3, ()) = create_root(|| {
                    let user_texts: Vec<String> = live
                        .entries
                        .get()
                        .into_iter()
                        .filter_map(|e| match e.kind {
                            EntryKind::User { text, .. } => Some(text.get()),
                            _ => None,
                        })
                        .collect();
                    assert_eq!(user_texts, vec!["first prompt", "second prompt"]);
                });
                view_owner_3.dispose();

                let session_owner = live.owner;
                close(tab_id);
                assert!(!session_owner.is_live(), "closing session disposes its owner");
                app_owner.dispose();
            }),
        );
    }

    #[test]
    fn cancelling_or_ending_turn_stops_loading_tool_cards() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };
        use crate::{collapse::Collapse, settings::Settings};

        let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
        let mut call_id = 0_u32;
        let mut run_in_core = |core: &mut Core<ApproxTextEngine>, f: Box<dyn FnOnce()>| {
            call_id += 1;
            let f = RefCell::new(Some(f));
            let done = Rc::new(Cell::new(false));
            let done_inner = done.clone();
            core.apply(Op::Rust(RustOp {
                call: call_id,
                run: RustCall::Op(Box::new(move |_| {
                    (f.borrow_mut().take().unwrap())();
                    done_inner.set(true);
                    Ok(Box::new(()) as Box<dyn ToJs>)
                })),
            }))
            .expect("rust op executes cleanly");
            assert!(done.get(), "closure panicked inside reactive runtime");
        };

        let tab_id = 999_002;
        run_in_core(
            &mut core,
            Box::new(move || {
                let (app_owner, shell) = create_root(|| Shell {
                    settings: signal(Settings {
                        directory: "/tmp".into(),
                        home: "/tmp".into(),
                        tabs: Vec::new(),
                        pinned: Vec::new(),
                        groups: Vec::new(),
                        group_ids: Default::default(),
                        bookmarks: Default::default(),
                        commands: Default::default(),
                        extra: Default::default(),
                    }),
                    terms: signal(Vec::new()),
                    docs: signal(Vec::new()),
                    webs: signal(Vec::new()),
                    agents: signal(Vec::new()),
                    changes: signal(Vec::new()),
                    settings_tab: signal(None),
                    columns: signal(HashMap::new()),
                    statuses: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                });

                // Start a session whose command exits cleanly; we'll drive live events directly.
                start(
                    shell,
                    tab_id,
                    "/tmp".into(),
                    "/bin/sh".into(),
                    vec!["-c".into(), "cat >/dev/null".into()],
                    "mock acp".into(),
                    None,
                );
                let live = SESSIONS
                    .with(|s| s.borrow().get(&tab_id).cloned())
                    .expect("session registered");
                live.status.set(AgentStatus::Running);

                // Emit one completed tool, one in-progress bash card, and one pending tool.
                for (id, name, status) in [
                    ("tc_done", "read", ToolStatus::Completed),
                    ("tc_run", "bash", ToolStatus::InProgress),
                    ("tc_wait", "bash", ToolStatus::Pending),
                ] {
                    apply_event(
                        shell,
                        tab_id,
                        &live,
                        AcpEvent::ToolCall(ToolCallData {
                            id: id.into(),
                            title: id.into(),
                            name: Some(name.into()),
                            kind: None,
                            status,
                            output: String::new(),
                            raw_input: None,
                        }),
                    );
                }

                // Clicking stop immediately settles running/pending tools to Cancelled without touching Completed.
                cancel_turn(shell, tab_id, &live);
                let status_of = |id: &str| {
                    live.tool_calls
                        .borrow()
                        .get(id)
                        .copied()
                        .expect("tool present")
                        .status
                        .get_untracked()
                };
                assert_eq!(status_of("tc_done"), ToolStatus::Completed);
                assert_eq!(status_of("tc_run"), ToolStatus::Cancelled);
                assert_eq!(status_of("tc_wait"), ToolStatus::Cancelled);
                assert!(!job_is_running(status_of("tc_run")));

                // A late in-flight InProgress update must not restart the loader, though partial output still lands.
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::ToolCallUpdate(crate::acp::ToolCallPatch {
                        id: "tc_run".into(),
                        title: None,
                        name: None,
                        kind: None,
                        status: Some(ToolStatus::InProgress),
                        output: Some("partial stdout".into()),
                        raw_input: None,
                    }),
                );
                assert_eq!(status_of("tc_run"), ToolStatus::Cancelled);
                assert_eq!(
                    live.tool_calls.borrow().get("tc_run").unwrap().output.get_untracked(),
                    "partial stdout"
                );

                // A subsequent terminal status update (e.g. Failed) is still accepted.
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::ToolCallUpdate(crate::acp::ToolCallPatch {
                        id: "tc_run".into(),
                        title: None,
                        name: None,
                        kind: None,
                        status: Some(ToolStatus::Failed),
                        output: None,
                        raw_input: None,
                    }),
                );
                assert_eq!(status_of("tc_run"), ToolStatus::Failed);

                // Server-side TurnDone { stop_reason: cancelled } also settles any running tool.
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::ToolCall(ToolCallData {
                        id: "tc_server_cancel".into(),
                        title: "sleep 30".into(),
                        name: Some("bash".into()),
                        kind: None,
                        status: ToolStatus::InProgress,
                        output: String::new(),
                        raw_input: None,
                    }),
                );
                apply_turn_done(shell, tab_id, &live, Some("cancelled".into()), None);
                assert_eq!(status_of("tc_server_cancel"), ToolStatus::Cancelled);

                // Turn error and process exit settle any remaining running tool to Failed.
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::ToolCall(ToolCallData {
                        id: "tc_err".into(),
                        title: "cargo test".into(),
                        name: Some("bash".into()),
                        kind: None,
                        status: ToolStatus::InProgress,
                        output: String::new(),
                        raw_input: None,
                    }),
                );
                apply_turn_done(shell, tab_id, &live, None, Some("boom".into()));
                assert_eq!(status_of("tc_err"), ToolStatus::Failed);

                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::ToolCall(ToolCallData {
                        id: "tc_exit".into(),
                        title: "cargo build".into(),
                        name: Some("bash".into()),
                        kind: None,
                        status: ToolStatus::InProgress,
                        output: String::new(),
                        raw_input: None,
                    }),
                );
                apply_event(shell, tab_id, &live, AcpEvent::Exited { code: Some(1), stderr: String::new() });
                assert_eq!(status_of("tc_exit"), ToolStatus::Failed);

                close(tab_id);
                app_owner.dispose();
            }),
        );
    }

    #[test]
    fn reattach_restores_transcript_pending_permission_queue_and_streams_live() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };
        use crate::{collapse::Collapse, settings::Settings, state::AgentTab};

        let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
        let mut call_id = 0_u32;
        let mut run_in_core = |core: &mut Core<ApproxTextEngine>, f: Box<dyn FnOnce()>| {
            call_id += 1;
            let f = RefCell::new(Some(f));
            let done = Rc::new(Cell::new(false));
            let done_inner = done.clone();
            core.apply(Op::Rust(RustOp {
                call: call_id,
                run: RustCall::Op(Box::new(move |_| {
                    (f.borrow_mut().take().unwrap())();
                    done_inner.set(true);
                    Ok(Box::new(()) as Box<dyn ToJs>)
                })),
            }))
            .expect("rust op executes cleanly");
            assert!(done.get(), "closure panicked inside reactive runtime");
        };

        let tab_id: u64 = 999_889;
        let app_owner_cell: Rc<Cell<Owner>> = Rc::new(Cell::new(Owner::detached()));
        let shell_cell: Rc<Cell<Option<Shell>>> = Rc::new(Cell::new(None));

        let (tx, rx) = tokio::sync::mpsc::unbounded_channel::<AcpEvent>();
        let mock_script = "while IFS= read -r _; do :; done";
        let (client, _local_rx) =
            AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), mock_script.into()], None, None).unwrap();

        let snapshot = AttachedSession {
            daemon_id: "acp-42-1".into(),
            cwd: "/tmp".into(),
            program: "omp".into(),
            args: vec!["acp".into()],
            command: "omp acp".into(),
            resolved_harness: "omp".into(),
            acp_session_id: Some("sess_live_42".into()),
            agent_name: Some("Oh My Pi".into()),
            title: Some("Fix persistence".into()),
            model: Some("claude-opus".into()),
            modes: None,
            commands: Vec::new(),
            usage: Some(ContextUsage { used: 12_000, size: Some(200_000) }),
            status: DaemonStatus::Permission,
            last_error: None,
            exit_code: None,
            exit_stderr: String::new(),
            pending_permission: Some(PermissionRequest {
                request_id: serde_json::json!(7),
                tool_call_id: Some("tc_1".into()),
                title: "Permission requested".into(),
                name: None,
                kind: None,
                locations: Vec::new(),
                diffs: Vec::new(),
                raw_input: None,
                detail: None,
                options: vec![PermissionOption {
                    option_id: "allow".into(),
                    name: "Allow".into(),
                    kind: "allow_once".into(),
                }],
            }),
            pending_elicitation: None,
            queued_prompts: vec![DaemonQueuedPrompt {
                id: 501,
                text: "follow up".into(),
                attachments: None,
                blocks: vec![PromptBlock::Text("follow up".into())],
                queued_at_ms: 1.0,
            }],
            replay: vec![
                ReplayItem::UserPrompt { text: "make acp persist".into(), attachments: None },
                ReplayItem::Thought { text: "designing acpd".into() },
                ReplayItem::ToolCall {
                    data: ToolCallData {
                        id: "tc_1".into(),
                        title: "Edit src/acpd.rs".into(),
                        name: Some("edit".into()),
                        kind: Some("edit".into()),
                        status: ToolStatus::InProgress,
                        output: String::new(),
                        raw_input: None,
                    },
                },
                ReplayItem::Assistant { text: "Working on it".into() },
            ],
        };

        {
            let app_owner_cell = app_owner_cell.clone();
            let shell_cell = shell_cell.clone();
            let client = client.clone();
            run_in_core(
                &mut core,
                Box::new(move || {
                    let (app_owner, shell) = create_root(|| Shell {
                        settings: signal(Settings {
                            directory: "/tmp".into(),
                            home: "/tmp".into(),
                            tabs: Vec::new(),
                            pinned: Vec::new(),
                            groups: Vec::new(),
                            group_ids: Default::default(),
                            bookmarks: Default::default(),
                            commands: Default::default(),
                            extra: Default::default(),
                        }),
                        terms: signal(Vec::new()),
                        docs: signal(Vec::new()),
                        webs: signal(Vec::new()),
                        agents: signal(vec![AgentTab {
                            id: tab_id,
                            cwd: "/tmp".into(),
                            program: "omp".into(),
                            args: vec!["acp".into()],
                            label: "omp".into(),
                            command: "omp acp".into(),
                            status: AgentStatus::Starting,
                            session_id: None,
                            daemon_session_id: Some("acp-42-1".into()),
                            model: None,
                            prompt: None,
                        }]),
                        changes: signal(Vec::new()),
                        settings_tab: signal(None),
                        columns: signal(HashMap::new()),
                        statuses: signal(HashMap::new()),
                        sidebar_open: signal(true),
                        collapse: signal(Collapse::default()),
                        collapse_tick: signal(0),
                        panes_overlay: signal(false),
                        focus_pending: signal(false),
                        key_terminal: signal(None),
                        run_id: signal(0),
                    });
                    app_owner_cell.set(app_owner);
                    shell_cell.set(Some(shell));

                    attach(shell, tab_id, client, snapshot, rx);

                    let live = SESSIONS.with(|s| s.borrow().get(&tab_id).cloned()).expect("attached");
                    assert_eq!(live.status.get_untracked(), AgentStatus::Permission);
                    assert_eq!(live.entries.get_untracked().len(), 4);
                    assert_eq!(live.queued_prompts.get_untracked().len(), 1);
                    assert_eq!(live.queued_prompts.get_untracked()[0].text, "follow up");
                    let perm = live.permission.get_untracked().expect("permission restored");
                    assert_eq!(perm.title, "Edit src/acpd.rs");
                    assert_eq!(perm.name.as_deref(), Some("edit"));

                    let tab = shell.agent(tab_id).expect("tab exists");
                    assert_eq!(tab.session_id.as_deref(), Some("sess_live_42"));
                    assert_eq!(tab.daemon_session_id.as_deref(), Some("acp-42-1"));
                    assert_eq!(tab.label, "Fix persistence");
                    assert_eq!(tab.prompt.as_deref(), Some("make acp persist"));
                    assert_eq!(tab.status, AgentStatus::Permission);
                }),
            );
        }

        // Stream a live completion + daemon-dispatched queued prompt after reattach.
        tx.send(AcpEvent::TextChunk(" — all done!".into())).unwrap();
        tx.send(AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None }).unwrap();
        tx.send(AcpEvent::QueuedPromptDispatched {
            queued_id: 501,
            text: "follow up".into(),
            attachments: None,
        })
        .unwrap();

        for _ in 0..20 {
            core.run_component_tasks();
            std::thread::sleep(Duration::from_millis(10));
        }

        let app_owner = app_owner_cell.get();
        let shell = shell_cell.get().unwrap();
        run_in_core(
            &mut core,
            Box::new(move || {
                let live = SESSIONS.with(|s| s.borrow().get(&tab_id).cloned()).expect("attached");
                assert_eq!(live.status.get_untracked(), AgentStatus::Running);
                assert!(live.queued_prompts.get_untracked().is_empty());
                assert!(live.permission.get_untracked().is_none());
                assert_eq!(shell.agent(tab_id).unwrap().prompt.as_deref(), Some("follow up"));
                close(tab_id);
                app_owner.dispose();
            }),
        );
    }
}
