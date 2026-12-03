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
        PermissionOption, PermissionRequest, PromptBlock, QueueForceMode, SessionModels, SessionModes, SlashCommand,
        ToolCallData, ToolStatus,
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
    Link {
        url: String,
    },
}

impl Attachment {
    fn shows_in_strip(&self) -> bool {
        !matches!(self.kind, AttachmentKind::Link { .. })
    }
}

fn link_tags_from_attachments(attachments: &[Attachment]) -> Vec<(String, String)> {
    attachments
        .iter()
        .filter_map(|a| match &a.kind {
            AttachmentKind::Link { url } => Some((a.tag.clone(), url.clone())),
            _ => None,
        })
        .collect()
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum ComposerPart {
    Text(String),
    Block { tag: String, content: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SemanticTrigger {
    before: String,
    tag: String,
    after: String,
}

#[derive(Clone, PartialEq)]
struct ComposerSegment {
    id: u64,
    kind: ComposerSegmentKind,
}

#[derive(Clone, PartialEq)]
enum ComposerSegmentKind {
    Text { text: Signal<String> },
    Block { tag: SharedString, content: Signal<String> },
}

#[derive(Clone)]
struct ActiveInput {
    seg_id: u64,
    text: Signal<String>,
    selection: Signal<(usize, usize)>,
    force_sel: Signal<(u32, u32)>,
}

impl ComposerSegment {
    fn new_text_in_current_owner(initial: String) -> Self {
        Self {
            id: next_key(),
            kind: ComposerSegmentKind::Text { text: signal(initial) },
        }
    }

    fn new_text(owner: Owner, initial: String) -> Self {
        owner.run(|| Self::new_text_in_current_owner(initial))
    }

    fn new_block(owner: Owner, tag: impl Into<SharedString>, initial: String) -> Self {
        owner.run(|| Self {
            id: next_key(),
            kind: ComposerSegmentKind::Block {
                tag: tag.into(),
                content: signal(initial),
            },
        })
    }

    fn text_signal(&self) -> Signal<String> {
        match &self.kind {
            ComposerSegmentKind::Text { text } => *text,
            ComposerSegmentKind::Block { content, .. } => *content,
        }
    }
}

/// Detects when typing a single space immediately after `$<tag>` (at start of
/// input or preceded by whitespace) should transform `$<tag> ` into a semantic
/// block card. Accepts any non-empty, non-whitespace tag name; ignores pastes
/// and deletions.
fn detect_semantic_trigger(prev: &str, next: &str, caret_before: Option<usize>) -> Option<SemanticTrigger> {
    let prefix = prev
        .char_indices()
        .zip(next.chars())
        .take_while(|((_, a), b)| a == b)
        .last()
        .map_or(0, |((i, c), _)| i + c.len_utf8());
    let prev_rest = &prev[prefix..];
    let next_rest = &next[prefix..];
    let suffix = prev_rest
        .chars()
        .rev()
        .zip(next_rest.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    let inserted = &next[prefix..next.len() - suffix];
    if inserted != " " {
        return None;
    }
    // When typing a space immediately before an existing space (e.g. `$orient` before ` world`),
    // common-prefix walks past the existing space; disambiguate using the pre-edit caret.
    let mut space_pos = prefix;
    if let Some(c) = caret_before {
        let mut run_start = prefix;
        while run_start > 0 && next.as_bytes()[run_start - 1] == b' ' {
            run_start -= 1;
        }
        if c >= run_start && c <= prefix {
            space_pos = c;
        }
    }
    let head = &next[..space_pos];
    let token_start = head
        .rfind(char::is_whitespace)
        .map_or(0, |i| i + head[i..].chars().next().map_or(1, char::len_utf8));
    let token = &head[token_start..];
    let tag = token.strip_prefix('$')?;
    if tag.is_empty() {
        return None;
    }
    Some(SemanticTrigger {
        before: next[..token_start].to_owned(),
        tag: tag.to_owned(),
        after: next[space_pos + 1..].to_owned(),
    })
}

/// Serializes interleaved ordinary text and semantic blocks into a standard
/// text prompt, rendering each block as `<tag>content</tag>` in position.
fn serialize_composer_parts(parts: &[ComposerPart]) -> String {
    let mut out = String::new();
    let mut prev_was_block = false;
    for part in parts {
        match part {
            ComposerPart::Text(t) => {
                if t.is_empty() {
                    continue;
                }
                if prev_was_block && !out.is_empty() && !t.starts_with(char::is_whitespace) {
                    out.push('\n');
                }
                out.push_str(t);
                prev_was_block = false;
            }
            ComposerPart::Block { tag, content } => {
                if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                    out.push('\n');
                }
                out.push('<');
                out.push_str(tag);
                out.push('>');
                out.push_str(content);
                out.push_str("</");
                out.push_str(tag);
                out.push('>');
                prev_was_block = true;
            }
        }
    }
    out.trim().to_owned()
}

fn is_valid_xml_semantic_tag(tag: &str) -> bool {
    !tag.is_empty()
        && !tag.starts_with(['/', '!', '?'])
        && !tag.chars().any(|c| c.is_whitespace() || matches!(c, '<' | '>'))
}

fn strip_outer_newlines(s: &str) -> &str {
    let s = s.strip_prefix("\r\n").or_else(|| s.strip_prefix('\n')).unwrap_or(s);
    s.strip_suffix("\r\n").or_else(|| s.strip_suffix('\n')).unwrap_or(s)
}

fn find_closing_tag(s: &str, after_open: usize, tag: &str) -> Option<(usize, usize)> {
    let open_pat = format!("<{tag}>");
    let close_pat = format!("</{tag}>");
    let mut pos = after_open;
    let mut depth = 1usize;
    while pos < s.len() {
        let next_close = s[pos..].find(&close_pat).map(|o| pos + o)?;
        if let Some(next_open_rel) = s[pos..next_close].find(&open_pat) {
            depth += 1;
            pos = pos + next_open_rel + open_pat.len();
        } else {
            depth -= 1;
            if depth == 0 {
                return Some((next_close, next_close + close_pat.len()));
            }
            pos = next_close + close_pat.len();
        }
    }
    None
}

/// Checks whether a line starting at `pos` opens a Markdown fenced code block
/// (up to 3 leading spaces followed by 3+ backticks or tildes). Returns
/// `(fence_char, fence_len, after_line_end)` if so.
fn match_code_fence_open(s: &str, pos: usize) -> Option<(u8, usize, usize)> {
    let bytes = s.as_bytes();
    let mut i = pos;
    let mut spaces = 0;
    while i < bytes.len() && bytes[i] == b' ' && spaces < 3 {
        i += 1;
        spaces += 1;
    }
    let ch = *bytes.get(i)?;
    if ch != b'`' && ch != b'~' {
        return None;
    }
    let start = i;
    while i < bytes.len() && bytes[i] == ch {
        i += 1;
    }
    let len = i - start;
    if len < 3 {
        return None;
    }
    let line_end = s[i..].find('\n').map_or(s.len(), |o| i + o + 1);
    // Per CommonMark, backtick fence info strings cannot contain backticks.
    if ch == b'`' && s[i..line_end].contains('`') {
        return None;
    }
    Some((ch, len, line_end))
}

fn skip_fenced_code_block(s: &str, after_open_line: usize, fence_ch: u8, fence_len: usize) -> usize {
    let bytes = s.as_bytes();
    let mut pos = after_open_line;
    while pos < bytes.len() {
        let line_end = s[pos..].find('\n').map_or(bytes.len(), |o| pos + o + 1);
        let mut i = pos;
        let mut spaces = 0;
        while i < line_end && bytes[i] == b' ' && spaces < 3 {
            i += 1;
            spaces += 1;
        }
        let run_start = i;
        while i < line_end && bytes[i] == fence_ch {
            i += 1;
        }
        if i - run_start >= fence_len
            && s[i..line_end].chars().all(|c| c == ' ' || c == '\t' || c == '\r' || c == '\n')
        {
            return line_end;
        }
        pos = line_end;
    }
    bytes.len()
}

/// Parses `<tag>content</tag>` semantic blocks interleaved with ordinary text.
/// When `skip_code` is true (for Markdown output), ignores tags inside fenced
/// code blocks and inline backtick spans.
fn parse_semantic_parts(input: &str, skip_code: bool) -> Vec<ComposerPart> {
    if input.is_empty() {
        return Vec::new();
    }
    if !input.contains("</") {
        return vec![ComposerPart::Text(input.to_owned())];
    }
    let bytes = input.as_bytes();
    let mut raw = Vec::new();
    let mut i = 0usize;
    let mut text_start = 0usize;
    let mut at_line_start = true;
    let mut found_block = false;

    while i < bytes.len() {
        if skip_code {
            if at_line_start {
                if let Some((ch, len, after_open)) = match_code_fence_open(input, i) {
                    i = skip_fenced_code_block(input, after_open, ch, len);
                    at_line_start = true;
                    continue;
                }
            }
            if bytes[i] == b'`' {
                let tick_start = i;
                while i < bytes.len() && bytes[i] == b'`' {
                    i += 1;
                }
                let ticks = i - tick_start;
                let mut j = i;
                let mut closed = None;
                while j < bytes.len() {
                    if bytes[j] == b'`' {
                        let run_start = j;
                        while j < bytes.len() && bytes[j] == b'`' {
                            j += 1;
                        }
                        if j - run_start == ticks {
                            closed = Some(j);
                            break;
                        }
                    } else {
                        j += 1;
                    }
                }
                if let Some(end) = closed {
                    at_line_start = input[..end].ends_with('\n');
                    i = end;
                } else {
                    at_line_start = false;
                }
                continue;
            }
        }

        if bytes[i] == b'<' {
            if let Some(rel_close) = input[i + 1..].find('>') {
                let close_angle = i + 1 + rel_close;
                let tag = &input[i + 1..close_angle];
                if is_valid_xml_semantic_tag(tag) {
                    if let Some((content_end, after_close)) = find_closing_tag(input, close_angle + 1, tag) {
                        if i > text_start {
                            raw.push(ComposerPart::Text(input[text_start..i].to_owned()));
                        }
                        let body = strip_outer_newlines(&input[close_angle + 1..content_end]);
                        raw.push(ComposerPart::Block {
                            tag: tag.to_owned(),
                            content: body.to_owned(),
                        });
                        found_block = true;
                        i = after_close;
                        text_start = after_close;
                        at_line_start = input[..i].ends_with('\n');
                        continue;
                    }
                }
            }
        }

        let c = input[i..].chars().next().unwrap();
        at_line_start = c == '\n';
        i += c.len_utf8();
    }

    if !found_block {
        return vec![ComposerPart::Text(input.to_owned())];
    }
    if text_start < input.len() {
        raw.push(ComposerPart::Text(input[text_start..].to_owned()));
    }

    // Strip single separator newlines introduced between stacked blocks and surrounding text.
    let len = raw.len();
    let mut out = Vec::with_capacity(len);
    for (idx, part) in raw.iter().enumerate() {
        match part {
            ComposerPart::Block { .. } => out.push(part.clone()),
            ComposerPart::Text(t) => {
                let prev_is_block = idx > 0 && matches!(raw[idx - 1], ComposerPart::Block { .. });
                let next_is_block = idx + 1 < len && matches!(raw[idx + 1], ComposerPart::Block { .. });
                let mut s = t.as_str();
                if prev_is_block {
                    s = s.strip_prefix("\r\n").or_else(|| s.strip_prefix('\n')).unwrap_or(s);
                }
                if next_is_block {
                    s = s.strip_suffix("\r\n").or_else(|| s.strip_suffix('\n')).unwrap_or(s);
                }
                if !s.is_empty() && !(prev_is_block && next_is_block && s.trim().is_empty()) {
                    out.push(ComposerPart::Text(s.to_owned()));
                }
            }
        }
    }
    out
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
    description: Option<String>,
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
    message: Option<String>,
    questions: Vec<QuestionItem>,
    selected: Vec<Vec<usize>>,
    cursor: usize,
}

impl QuestionPrompt {
    fn new(source: QuestionSource, questions: Vec<QuestionItem>) -> Self {
        Self::with_message(source, None, questions)
    }

    fn with_message(source: QuestionSource, message: Option<String>, questions: Vec<QuestionItem>) -> Self {
        let len = questions.len();
        Self { key: next_key(), source, message, questions, selected: vec![Vec::new(); len], cursor: 0 }
    }

    fn from_elicitation(req: ElicitationRequest) -> Option<Self> {
        let mut card_message = Some(req.message.trim().to_owned()).filter(|s| !s.is_empty());

        let parsed: Vec<_> = req
            .fields
            .into_iter()
            .filter_map(|f| {
                let (multi_select, is_boolean, options) = match f.kind {
                    ElicitationFieldKind::SingleSelect(opts) if !opts.is_empty() => (
                        false,
                        false,
                        opts.into_iter()
                            .map(|o| QuestionChoice { value: o.value, label: o.label, description: o.description })
                            .collect(),
                    ),
                    ElicitationFieldKind::MultiSelect(opts) if !opts.is_empty() => (
                        true,
                        false,
                        opts.into_iter()
                            .map(|o| QuestionChoice { value: o.value, label: o.label, description: o.description })
                            .collect(),
                    ),
                    ElicitationFieldKind::Boolean => (
                        false,
                        true,
                        vec![
                            QuestionChoice { value: "true".into(), label: "Yes".into(), description: None },
                            QuestionChoice { value: "false".into(), label: "No".into(), description: None },
                        ],
                    ),
                    _ => return None,
                };
                Some((f.key, f.label, f.description, f.required, multi_select, is_boolean, options))
            })
            .collect();

        if parsed.is_empty() {
            return None;
        }

        let single_field = parsed.len() == 1;
        let questions: Vec<QuestionItem> = parsed
            .into_iter()
            .map(|(key, label, description, required, multi_select, is_boolean, options)| {
                let trimmed_label = label.trim();
                // Treat an empty label (no schema `title`) or a raw lowercase schema key echoed
                // back as `label` (e.g. `"value"` from an older daemon) as untitled.
                let is_untitled = trimmed_label.is_empty()
                    || (trimmed_label == key
                        && !trimmed_label.contains(' ')
                        && trimmed_label.chars().all(|c| !c.is_uppercase()));
                let desc = description.map(|d| d.trim().to_owned()).filter(|d| !d.is_empty());

                let (prompt, description) = if single_field {
                    if is_untitled {
                        if let Some(msg) = card_message.take() {
                            let d = desc.filter(|d| d != &msg);
                            (msg, d)
                        } else if let Some(d) = desc {
                            (d, None)
                        } else {
                            (key.clone(), None)
                        }
                    } else {
                        let title = trimmed_label.to_owned();
                        if card_message.as_deref() == Some(title.as_str()) {
                            card_message = None;
                        }
                        let d = desc.filter(|d| d != &title && card_message.as_deref() != Some(d.as_str()));
                        (title, d)
                    }
                } else if !is_untitled {
                    let title = trimmed_label.to_owned();
                    let d = desc.filter(|d| d != &title);
                    (title, d)
                } else if let Some(d) = desc {
                    (d, None)
                } else {
                    (key.clone(), None)
                };

                QuestionItem { key, prompt, description, multi_select, is_boolean, required, options }
            })
            .collect();

        Some(Self::with_message(
            QuestionSource::Elicitation { request_id: req.request_id },
            card_message,
            questions,
        ))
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

#[derive(Debug, Clone, PartialEq, Eq)]
enum ParkedOverlay {
    List { items: Vec<ParkedItem> },
    ConfirmClear { count: usize },
    Notice(String),
    /// `@rivet/resume` picker: the harness's other saved sessions in this directory.
    Sessions { items: Vec<SessionSummary> },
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
    /// Target `(seq, segment_id, utf16_offset)` for programmatic focus moves
    /// inside the composer (`None` offset places the caret at the end).
    pending_focus: Signal<Option<(u64, u64, Option<u32>)>>,
    next_image_num: Rc<Cell<u32>>,
    status: Signal<AgentStatus>,
    model: Signal<Option<String>>,
    models: Signal<Option<SessionModels>>,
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
    /// Outage, retry, and unresponsive-model tracking signals for this ACP session.
    outage: OutageSignals,
}

impl LiveAgent {
    fn client(&self) -> Option<Arc<AcpClient>> {
        self.client.borrow().clone()
    }
}

#[derive(Clone, Copy)]
struct OutageSignals {
    /// Active outage / overload / retry signal reported by this ACP session.
    session_notice: Signal<Option<SessionOutageSignal>>,
    /// Wall-clock timestamp (`unix_ms`) of the last meaningful model/turn activity.
    last_activity_ms: Signal<f64>,
    /// Elapsed silence in seconds once the stall threshold is crossed.
    unresponsive_secs: Signal<Option<u64>>,
    /// Key of the currently dismissed banner so it stays quiet until a different outage occurs.
    dismissed_key: Signal<Option<String>>,
}

impl OutageSignals {
    fn new(owner: Owner) -> Self {
        let now = nsh_core::time::unix_ms();
        owner.run(|| Self {
            session_notice: signal(None),
            last_activity_ms: signal(now),
            unresponsive_secs: signal(None),
            dismissed_key: signal(None),
        })
    }

    #[cfg(test)]
    fn in_current_owner() -> Self {
        let now = nsh_core::time::unix_ms();
        Self {
            session_notice: signal(None),
            last_activity_ms: signal(now),
            unresponsive_secs: signal(None),
            dismissed_key: signal(None),
        }
    }
}

/// Resolved presentation model for the ACP outage / unresponsive-model banner.
#[derive(Debug, Clone, PartialEq, Eq)]
struct OutageBanner {
    key: String,
    severity: OutageSeverity,
    badge: String,
    title: String,
    detail: Option<String>,
    status_url: Option<String>,
    refresh_provider: Option<Provider>,
    can_stop: bool,
    can_reload: bool,
    checking: bool,
}

fn format_stall_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem}s")
        }
    }
}

fn compute_stall_secs(
    status: AgentStatus,
    has_active_tool: bool,
    last_activity_ms: f64,
    now_ms: f64,
) -> Option<u64> {
    let threshold = match status {
        AgentStatus::Starting => STARTUP_STALL_THRESHOLD_MS,
        AgentStatus::Running if !has_active_tool => MODEL_STALL_THRESHOLD_MS,
        _ => return None,
    };
    let elapsed_ms = (now_ms - last_activity_ms).max(0.0);
    if elapsed_ms < threshold {
        return None;
    }
    Some((elapsed_ms / 1000.0).floor() as u64)
}

fn resolve_outage_banner(
    status: AgentStatus,
    provider: Option<Provider>,
    provider_state: &ProviderCheckState,
    fallback_incident: Option<&ProviderIncident>,
    session_notice: Option<&SessionOutageSignal>,
    unresponsive_secs: Option<u64>,
    checking_status: bool,
    dismissed_key: Option<&str>,
) -> Option<OutageBanner> {
    let active_incident = provider_state.incident().or(fallback_incident);
    let can_stop = status == AgentStatus::Running;
    let can_reload = matches!(status, AgentStatus::Starting | AgentStatus::Exited);

    let banner = if let Some(inc) = active_incident {
        let mut details = Vec::new();
        if let Some(sig) = session_notice {
            details.push(sig.title.clone());
        } else if let Some(secs) = unresponsive_secs {
            let dur = format_stall_duration(secs);
            if status == AgentStatus::Starting {
                details.push(format!("Session unresponsive for {dur}"));
            } else {
                details.push(format!("Model unresponsive for {dur}"));
            }
        }
        if let Some(d) = inc.detail.as_deref().filter(|s| !s.is_empty()) {
            details.push(d.to_owned());
        }
        let severity = match session_notice {
            Some(sig) => inc.severity.max(sig.kind.severity()),
            None => inc.severity,
        };
        let badge = match severity {
            OutageSeverity::Major => "OUTAGE",
            OutageSeverity::Degraded => "DEGRADED",
        };
        OutageBanner {
            key: format!("incident:{}:{}", inc.provider.label(), inc.id),
            severity,
            badge: badge.to_owned(),
            title: format!("{}: {}", inc.provider.label(), inc.title),
            detail: (!details.is_empty()).then(|| details.join(" · ")),
            status_url: Some(inc.url.clone()),
            refresh_provider: Some(inc.provider),
            can_stop: can_stop && (unresponsive_secs.is_some() || session_notice.is_some()),
            can_reload: can_reload && (unresponsive_secs.is_some() || session_notice.is_some()),
            checking: checking_status,
        }
    } else if let Some(sig) = session_notice {
        let badge = if sig.retrying {
            "RETRYING"
        } else if sig.kind.severity() == OutageSeverity::Major {
            "OUTAGE"
        } else {
            "DEGRADED"
        };
        let mut detail = sig.detail.clone();
        if let Some(secs) = unresponsive_secs {
            let dur = format_stall_duration(secs);
            if !detail.is_empty() {
                detail = format!("No response for {dur} · {detail}");
            } else {
                detail = format!("No response for {dur}");
            }
        }
        OutageBanner {
            key: format!("session:{:?}:{}", sig.kind, sig.title),
            severity: sig.kind.severity(),
            badge: badge.to_owned(),
            title: sig.title.clone(),
            detail: (!detail.is_empty()).then_some(detail),
            status_url: provider.map(|p| p.status_url().to_owned()),
            refresh_provider: provider,
            can_stop,
            can_reload,
            checking: checking_status,
        }
    } else if let Some(secs) = unresponsive_secs {
        let dur = format_stall_duration(secs);
        let severity = if secs >= STALL_MAJOR_SECS {
            OutageSeverity::Major
        } else {
            OutageSeverity::Degraded
        };
        let (key, title) = if status == AgentStatus::Starting {
            ("stall:starting".to_owned(), format!("Session not responding ({dur})"))
        } else {
            ("stall:running".to_owned(), format!("Model not responding ({dur})"))
        };
        let detail = if checking_status {
            match provider {
                Some(p) => format!("Checking {} status…", p.label()),
                None => "Checking provider status…".to_owned(),
            }
        } else if let Some(p) = provider {
            if matches!(provider_state, ProviderCheckState::Operational) {
                format!("{} status reports operational — request may be stuck or silently retrying.", p.label())
            } else {
                format!("No output received yet — check {} status or stop and retry.", p.label())
            }
        } else {
            "No output received yet — the model may be overloaded, rate-limited, or stuck.".to_owned()
        };
        OutageBanner {
            key,
            severity,
            badge: "UNRESPONSIVE".to_owned(),
            title,
            detail: Some(detail),
            status_url: provider.map(|p| p.status_url().to_owned()),
            refresh_provider: provider,
            can_stop,
            can_reload,
            checking: checking_status,
        }
    } else {
        return None;
    };

    if dismissed_key == Some(banner.key.as_str()) {
        return None;
    }
    Some(banner)
}

fn tab_provider(live: &LiveAgent) -> Option<Provider> {
    let model = live.model.get();
    let model_id = live.models.with(|m| {
        m.as_ref()
            .map(|sm| sm.current_id.clone())
            .filter(|s| !s.is_empty())
    });
    let agent_name = live.agent_name.get();
    outage::infer_provider(model.as_deref(), model_id.as_deref(), Some(&agent_name), &live.harness)
}

fn tab_provider_untracked(live: &LiveAgent) -> Option<Provider> {
    let model = live.model.get_untracked();
    let model_id = live.models.with_untracked(|m| {
        m.as_ref()
            .map(|sm| sm.current_id.clone())
            .filter(|s| !s.is_empty())
    });
    let agent_name = live.agent_name.get_untracked();
    outage::infer_provider(model.as_deref(), model_id.as_deref(), Some(&agent_name), &live.harness)
}

fn has_active_tool_untracked(live: &LiveAgent) -> bool {
    live.tool_calls
        .borrow()
        .values()
        .any(|t| matches!(t.status.get_untracked(), ToolStatus::Pending | ToolStatus::InProgress))
}

fn touch_model_activity(live: &LiveAgent, clear_notice: bool) {
    live.outage.last_activity_ms.set(nsh_core::time::unix_ms());
    if live.outage.unresponsive_secs.get_untracked().is_some() {
        live.outage.unresponsive_secs.set(None);
    }
    if live
        .outage
        .dismissed_key
        .with_untracked(|k| k.as_deref().is_some_and(|s| s.starts_with("stall:")))
    {
        live.outage.dismissed_key.set(None);
    }
    if clear_notice && live.outage.session_notice.with_untracked(Option::is_some) {
        live.outage.session_notice.set(None);
    }
}

fn record_session_outage(live: &LiveAgent, sig: SessionOutageSignal) {
    let next_key = format!("session:{:?}:{}", sig.kind, sig.title);
    if live
        .outage
        .dismissed_key
        .with_untracked(|k| k.as_deref().is_some_and(|s| s.starts_with("session:") && s != next_key))
    {
        live.outage.dismissed_key.set(None);
    }
    live.outage.session_notice.set(Some(sig));
    outage::trigger_refresh(tab_provider_untracked(live), false);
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
    generation: u64,
    queue: RefCell<VecDeque<QueuedItem>>,
    last_text_flush_ms: Cell<f64>,
    last_tool_reveal_ms: Cell<f64>,
    tick_scheduled: Cell<bool>,
}

impl StreamBatcher {
    fn new(shell: Shell, id: u64, live: LiveAgent, generation: u64) -> Rc<Self> {
        Rc::new(Self {
            shell,
            id,
            live,
            generation,
            queue: RefCell::new(VecDeque::new()),
            last_text_flush_ms: Cell::new(0.0),
            last_tool_reveal_ms: Cell::new(0.0),
            tick_scheduled: Cell::new(false),
        })
    }

    fn is_current(&self) -> bool {
        self.live.generation.get() == self.generation && SESSIONS.with(|s| s.borrow().contains_key(&self.id))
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
        record_ask_tool_call(&self.live, &tc.id, tc.name.as_deref(), &tc.title, Some(tc.status), tc.raw_input.as_ref());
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
            if !self.is_replaying() {
                maybe_refresh_pr_for_tool(self.shell, &self.live, &tc.id, tool);
                if !job_is_running(tc.status) {
                    prune_permissions_for_tool(self.shell, self.id, &self.live, &tc.id);
                }
            }
            return;
        }

        // Register immediately in `tool_calls` so `ToolCallUpdate` and
        // `PermissionRequest` stay live even while this tile waits its turn.
        let tc_id = tc.id.clone();
        let tool = self.live.owner.run(|| ToolSignals {
            key: next_key(),
            title: signal(tc.title),
            name: signal(tc.name),
            kind: signal(tc.kind),
            status: signal(tc.status),
            output: signal(tc.output),
            raw_input: signal(tc.raw_input),
            expanded: signal(false),
            animate_in: signal(None),
        });
        self.live.tool_calls.borrow_mut().insert(tc.id, tool);
        if !self.is_replaying() {
            maybe_refresh_pr_for_tool(self.shell, &self.live, &tc_id, tool);
        }

        if self.is_replaying() && self.queue.borrow().is_empty() {
            reveal_tool(&self.live, tool, None);
        } else {
            self.queue.borrow_mut().push_back(QueuedItem::Tool(tool));
        }
        if !self.is_replaying() && !job_is_running(tc.status) {
            prune_permissions_for_tool(self.shell, self.id, &self.live, &tc_id);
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
        if !self.is_current() {
            self.queue.borrow_mut().clear();
            return;
        }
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
        if !self.is_current() || self.tick_scheduled.get() || self.queue.borrow().is_empty() {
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
                if this.is_current() {
                    this.flush_or_schedule();
                }
            });
        });
    }
}

thread_local! {
    static SESSIONS: RefCell<HashMap<u64, LiveAgent>> = RefCell::new(HashMap::new());
    static NEXT_KEY: Cell<u64> = const { Cell::new(1) };
    #[cfg(test)]
    static TEST_MCP_CONFIG_PATH: RefCell<Option<PathBuf>> = const { RefCell::new(None) };
}

fn mcp_servers_for_tab(id: u64, program: &str) -> Vec<crate::acp::McpServerConfig> {
    #[cfg(test)]
    if let Some(path) = TEST_MCP_CONFIG_PATH.with(|p| p.borrow().clone()) {
        return crate::mcp::config::servers_for_tab_from(&path, id, program);
    }
    if cfg!(test) {
        vec![crate::mcp::acp_server_for_tab(id)]
    } else {
        crate::mcp::config::servers_for_tab(id, program)
    }
}

fn spawn_acp_client(
    cwd: &str,
    program: &str,
    args: &[String],
    display: &str,
    mcp_servers: Vec<crate::acp::McpServerConfig>,
    resume_session: Option<String>,
) -> Result<(Arc<AcpClient>, tokio::sync::mpsc::UnboundedReceiver<AcpEvent>), String> {
    if cfg!(test) {
        AcpClient::spawn(cwd, program, args, mcp_servers, resume_session)
    } else {
        match AcpClient::spawn_daemon(cwd, program, args, display, mcp_servers.clone(), resume_session.clone()) {
            Ok(pair) => Ok(pair),
            Err(e) => {
                eprintln!("rivet: acpd spawn failed ({e}); falling back to direct ACP subprocess");
                AcpClient::spawn(cwd, program, args, mcp_servers, resume_session)
            }
        }
    }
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
            composer_segments,
            attachments,
            queued_prompts,
            submit_pulse,
            pending_focus,
            status,
            model,
            models,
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
                signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                signal(Vec::new()),
                signal(Vec::new()),
                signal((0_u64, false)),
                signal(None),
                signal(AgentStatus::Starting),
                signal(None),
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
    let turn_had_elicitation = Rc::new(Cell::new(false));
    let answered_ask_tools = Rc::new(RefCell::new(HashSet::new()));
    let pr_refreshed_tools = Rc::new(RefCell::new(HashSet::new()));
    let turn_pr_refreshed = Rc::new(Cell::new(false));
    let last_question_dismiss_ms = Rc::new(Cell::new(0.0_f64));
    let next_image_num = Rc::new(Cell::new(1_u32));
    let applied_default_mode = Rc::new(Cell::new(false));
    let follow_tail = Rc::new(Cell::new(true));
    let started_at_ms = nsh_core::time::unix_ms();

    let mcp_servers = mcp_servers_for_tab(id, &program);
    let spawned = spawn_acp_client(&cwd, &program, &args, &display, mcp_servers, resume_session);

    match spawned {
        Ok((client, rx)) => {
            if let Some(did) = client.daemon_session_id() {
                let did = did.to_owned();
                shell.update_agent(id, |a| a.daemon_session_id = Some(did));
            }
            let harness = client.resolved_harness().to_owned();
            let agent_name = owner.run(|| signal(friendly_agent_name(None, &harness)));
            let supports_steering = owner.run(|| signal(client.supports_steering()));
            let live = LiveAgent {
                owner,
                agent_name,
                harness,
                cwd,
                client: Rc::new(RefCell::new(Some(client))),
                generation: Rc::new(Cell::new(1)),
                entries,
                tool_calls,
                permission,
                permission_queue_len: owner.run(|| signal(0)),
                pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                question,
                pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                pending_ask_input,
                turn_had_ask_tool,
                turn_had_elicitation,
                answered_ask_tools,
                pr_refreshed_tools,
                turn_pr_refreshed,
                last_question_dismiss_ms,
                error,
                composer_segments,
                attachments,
                queued_prompts,
                prompt_nav: owner.run(|| signal(None)),
                supports_steering,
                force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                submit_pulse,
                pending_focus,
                next_image_num,
                status,
                model,
                models,
                modes,
                usage,
                applied_default_mode,
                commands,
                follow_tail,
                started_at_ms,
                wave_played: Rc::new(Cell::new(false)),
                active_todo: owner.run(|| signal(None)),
                active_todo_expanded: owner.run(|| signal(true)),
                superseded_todos: owner.run(|| signal(HashSet::new())),
                parked_walk: owner.run(|| signal(None)),
                paused_walk_badge: owner.run(|| signal(None)),
                parked_overlay: owner.run(|| signal(None)),
                parked_count: owner.run(|| signal(0)),
                pending_queue_clear: Rc::new(RefCell::new(None)),
                pending_reload: Rc::new(RefCell::new(None)),
                outage: OutageSignals::new(owner),
            };
            SESSIONS.with(|s| s.borrow_mut().insert(id, live.clone()));
            restore_persisted_walk(shell, id, &live, false);
            refresh_parked_count_async(live.clone());
            spawn_event_loop(shell, id, live, 1, rx);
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
                        client: Rc::new(RefCell::new(None)),
                        generation: Rc::new(Cell::new(1)),
                        entries,
                        tool_calls,
                        permission,
                        permission_queue_len: owner.run(|| signal(0)),
                        pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                        question,
                        pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                        pending_ask_input,
                        turn_had_ask_tool,
                        turn_had_elicitation,
                        answered_ask_tools,
                        pr_refreshed_tools,
                        turn_pr_refreshed,
                        last_question_dismiss_ms,
                        error,
                        composer_segments,
                        attachments,
                        queued_prompts,
                        prompt_nav: owner.run(|| signal(None)),
                        supports_steering: owner.run(|| signal(false)),
                        force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                        local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                        submit_pulse,
                        pending_focus,
                        next_image_num,
                        status,
                        model,
                        models,
                        modes,
                        usage,
                        applied_default_mode,
                        commands,
                        follow_tail,
                        started_at_ms,
                        wave_played: Rc::new(Cell::new(true)),
                        active_todo: owner.run(|| signal(None)),
                        active_todo_expanded: owner.run(|| signal(true)),
                        superseded_todos: owner.run(|| signal(HashSet::new())),
                        parked_walk: owner.run(|| signal(None)),
                        paused_walk_badge: owner.run(|| signal(None)),
                        parked_overlay: owner.run(|| signal(None)),
                        parked_count: owner.run(|| signal(0)),
                        pending_queue_clear: Rc::new(RefCell::new(None)),
                        pending_reload: Rc::new(RefCell::new(None)),
                        outage: OutageSignals::new(owner),
                    },
                )
            });
            if let Some(live) = SESSIONS.with(|s| s.borrow().get(&id).cloned()) {
                restore_persisted_walk(shell, id, &live, false);
            }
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
            composer_segments,
            attachments,
            queued_prompts,
            submit_pulse,
            pending_focus,
            status,
            model,
            models,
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
                signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                signal(Vec::new()),
                signal(Vec::new()),
                signal((0_u64, false)),
                signal(None),
                signal(AgentStatus::Starting),
                signal(None),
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
        client: Rc::new(RefCell::new(Some(client))),
        generation: Rc::new(Cell::new(1)),
        entries,
        tool_calls: Rc::new(RefCell::new(HashMap::new())),
        permission,
        permission_queue_len: owner.run(|| signal(0)),
        pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
        question,
        pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
        pending_ask_input: Rc::new(RefCell::new(None)),
        turn_had_ask_tool: Rc::new(Cell::new(false)),
        turn_had_elicitation: Rc::new(Cell::new(false)),
        answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
        pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
        turn_pr_refreshed: Rc::new(Cell::new(false)),
        last_question_dismiss_ms: Rc::new(Cell::new(0.0_f64)),
        next_image_num: Rc::new(Cell::new(1_u32)),
        error,
        composer_segments,
        attachments,
        queued_prompts,
        prompt_nav: owner.run(|| signal(None)),
        supports_steering: owner.run(|| signal(snapshot.supports_steering)),
        force_dispatch_on_cancel: Rc::new(Cell::new(false)),
        local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
        submit_pulse,
        pending_focus,
        status,
        model,
        models,
        modes,
        usage,
        // Don't override whatever mode the live session is already running in.
        applied_default_mode: Rc::new(Cell::new(snapshot.status != DaemonStatus::Starting)),
        commands,
        follow_tail: Rc::new(Cell::new(true)),
        started_at_ms: nsh_core::time::unix_ms(),
        wave_played: Rc::new(Cell::new(true)),
        active_todo: owner.run(|| signal(None)),
        active_todo_expanded: owner.run(|| signal(true)),
        superseded_todos: owner.run(|| signal(HashSet::new())),
        parked_walk: owner.run(|| signal(None)),
        paused_walk_badge: owner.run(|| signal(None)),
        parked_overlay: owner.run(|| signal(None)),
        parked_count: owner.run(|| signal(0)),
        pending_queue_clear: Rc::new(RefCell::new(None)),
        pending_reload: Rc::new(RefCell::new(None)),
        outage: OutageSignals::new(owner),
    };

    restore_persisted_walk(shell, id, &live, false);
    refresh_parked_count_async(live.clone());

    live.model.set(snapshot.model.clone());
    live.models.set(snapshot.models.clone());
    live.modes.set(snapshot.modes.clone());
    live.commands.set(snapshot.commands.clone());
    let pending_permissions = snapshot.all_pending_permissions();
    let pending_elicitations = snapshot.all_pending_elicitations();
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
                live.turn_had_elicitation.set(false);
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
                if snapshot.status == DaemonStatus::Running
                    && tc.status == ToolStatus::Completed
                    && is_ask_tool(tc.name.as_deref(), &tc.title)
                {
                    live.answered_ask_tools.borrow_mut().insert(tc.id.clone());
                }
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
                live.turn_had_elicitation.set(false);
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
    if let Some(sig) = snapshot.last_outage {
        live.outage.session_notice.set(Some(sig));
    } else if let Some(sig) = live.error.with_untracked(|e| e.as_deref().and_then(outage::classify_error_text)) {
        live.outage.session_notice.set(Some(sig));
    }
    if final_status == AgentStatus::Exited && live.error.with_untracked(Option::is_none) {
        let detail = snapshot.exit_stderr.trim();
        if !detail.is_empty() {
            live.error.set(Some(format!("Process exited ({}) — {detail}", exit_label(snapshot.exit_code))));
        } else if snapshot.exit_code.is_some_and(|c| c != 0) {
            live.error.set(Some(format!("Process exited with status {}", exit_label(snapshot.exit_code))));
        }
    }
    for perm in pending_permissions {
        apply_event(shell, id, &live, AcpEvent::PermissionRequest(perm));
    }
    for elic in pending_elicitations {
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
    spawn_event_loop(shell, id, live, 1, rx);
}

fn spawn_event_loop(
    shell: Shell,
    id: u64,
    live: LiveAgent,
    generation: u64,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<AcpEvent>,
) {
    let batcher = StreamBatcher::new(shell, id, live.clone(), generation);
    let owner = live.owner;
    owner.run(|| {
        spawn(async move {
            while let Some(first) = rx.recv().await {
                if !batcher.is_current() {
                    break;
                }
                ingest_event(shell, id, &live, &batcher, first);
                while let Ok(next) = rx.try_recv() {
                    if !batcher.is_current() {
                        return;
                    }
                    ingest_event(shell, id, &live, &batcher, next);
                }
                batcher.flush_or_schedule();
            }
            if batcher.is_current() {
                batcher.flush_all();
            }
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
    if !updated_existing || !composer_contains_untracked(&live, &tag) {
        if let Some((_, trailing)) = composer_trailing_text_signal(&live) {
            trailing.update(|d| insert_tag_at_end(d, &tag));
        }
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
    if let Some(client) = live.client() {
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

fn clear_nav_if_queued_removed(live: &LiveAgent, removed_id: u64) {
    if matches!(
        live.prompt_nav.get_untracked(),
        Some(PromptNav::Queued { queued_id, .. }) if queued_id == removed_id
    ) {
        live.prompt_nav.set(None);
    }
}

fn remove_queued_prompt(live: &LiveAgent, queued_id: u64) {
    live.queued_prompts.update(|q| q.retain(|item| item.id != queued_id));
    clear_nav_if_queued_removed(live, queued_id);
    if let Some(client) = live.client() {
        client.remove_queued_prompt(queued_id);
    }
}

/// Action selectable on a queued prompt row (via click or Left/Right + Enter).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueAction {
    /// Pull the queued prompt back into the composer to edit (default on Up).
    Edit,
    /// Non-destructive mid-turn steer (`_session/steering` or `rho` `steer`).
    Steer,
    /// Cancel/interrupt the running turn and dispatch this queued prompt immediately.
    Force,
    /// Dispatch immediately while Idle.
    Send,
    /// Remove the queued prompt from the queue.
    Cancel,
}

/// Highlighted prompt target when navigating upward from the composer with arrow keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PromptNav {
    /// A queued prompt card above the composer (`action` defaults to `QueueAction::Edit`).
    Queued { queued_id: u64, action: QueueAction },
    /// A sent user prompt bubble in the chat transcript.
    Sent { entry_key: u64 },
}

fn queue_actions_for(status: AgentStatus, supports_steering: bool) -> &'static [QueueAction] {
    match status {
        AgentStatus::Idle => &[QueueAction::Edit, QueueAction::Send, QueueAction::Cancel],
        AgentStatus::Running if supports_steering => {
            &[QueueAction::Edit, QueueAction::Steer, QueueAction::Force, QueueAction::Cancel]
        }
        AgentStatus::Running | AgentStatus::Permission => {
            &[QueueAction::Edit, QueueAction::Force, QueueAction::Cancel]
        }
        AgentStatus::Starting | AgentStatus::Exited => &[QueueAction::Edit, QueueAction::Cancel],
    }
}

fn resolve_queue_action(action: QueueAction, status: AgentStatus, supports_steering: bool) -> QueueAction {
    let actions = queue_actions_for(status, supports_steering);
    if actions.contains(&action) {
        action
    } else {
        actions.first().copied().unwrap_or(QueueAction::Edit)
    }
}

fn selected_queue_action(
    nav: Option<PromptNav>,
    queued_id: u64,
    status: AgentStatus,
    supports_steering: bool,
) -> Option<QueueAction> {
    match nav {
        Some(PromptNav::Queued { queued_id: qid, action }) if qid == queued_id => {
            Some(resolve_queue_action(action, status, supports_steering))
        }
        _ => None,
    }
}

/// Ordered list of selectable prompts from top (oldest sent prompt) to bottom
/// (newest queued prompt immediately above the composer).
fn navigable_prompt_targets(live: &LiveAgent) -> Vec<PromptNav> {
    let mut targets = live.entries.with_untracked(|entries| {
        entries
            .iter()
            .filter_map(|e| match e.kind {
                EntryKind::User { text, attachments, .. }
                    if !text.with_untracked(String::is_empty)
                        || !attachments.with_untracked(Vec::is_empty) =>
                {
                    Some(PromptNav::Sent { entry_key: e.key })
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    });
    live.queued_prompts.with_untracked(|queued| {
        for item in queued {
            targets.push(PromptNav::Queued {
                queued_id: item.id,
                action: QueueAction::Edit,
            });
        }
    });
    targets
}

fn has_sent_prompts_tracked(entries: Signal<Vec<ThreadEntry>>) -> bool {
    entries.with(|list| {
        list.iter().any(|e| match e.kind {
            EntryKind::User { text, attachments, .. } => {
                !text.with(String::is_empty) || !attachments.with(Vec::is_empty)
            }
            _ => false,
        })
    })
}

fn prompt_nav_same_item(a: PromptNav, b: PromptNav) -> bool {
    match (a, b) {
        (PromptNav::Queued { queued_id: x, .. }, PromptNav::Queued { queued_id: y, .. }) => x == y,
        (PromptNav::Sent { entry_key: x }, PromptNav::Sent { entry_key: y }) => x == y,
        _ => false,
    }
}

/// Moves prompt selection up (`delta < 0`) or down (`delta > 0`) through the
/// vertical stack `[sent prompts (oldest..newest), queued prompts (front..back)]`.
/// Returns `true` if a prompt remains highlighted, or `false` if navigation exited
/// downward back into the composer.
fn move_prompt_nav_vertical(live: &LiveAgent, delta: isize) -> bool {
    let targets = navigable_prompt_targets(live);
    if targets.is_empty() {
        live.prompt_nav.set(None);
        return false;
    }
    let Some(cur) = live.prompt_nav.get_untracked() else {
        if delta < 0 {
            if let Some(&last) = targets.last() {
                live.prompt_nav.set(Some(last));
                return true;
            }
        }
        return false;
    };
    let Some(pos) = targets.iter().position(|&t| prompt_nav_same_item(t, cur)) else {
        if delta < 0 {
            if let Some(&last) = targets.last() {
                live.prompt_nav.set(Some(last));
                return true;
            }
        }
        live.prompt_nav.set(None);
        return false;
    };
    if delta < 0 {
        let next_pos = pos.saturating_sub((-delta) as usize);
        if next_pos != pos {
            live.prompt_nav.set(Some(targets[next_pos]));
        }
        true
    } else if delta > 0 {
        let next_pos = pos.saturating_add(delta as usize);
        if next_pos < targets.len() {
            live.prompt_nav.set(Some(targets[next_pos]));
            true
        } else {
            live.prompt_nav.set(None);
            false
        }
    } else {
        true
    }
}

fn move_queue_action(live: &LiveAgent, delta: isize) {
    let Some(PromptNav::Queued { queued_id, action }) = live.prompt_nav.get_untracked() else {
        return;
    };
    if !live.queued_prompts.with_untracked(|q| q.iter().any(|i| i.id == queued_id)) {
        live.prompt_nav.set(None);
        return;
    }
    let actions = queue_actions_for(live.status.get_untracked(), live.supports_steering.get_untracked());
    if actions.is_empty() {
        return;
    }
    let resolved = resolve_queue_action(action, live.status.get_untracked(), live.supports_steering.get_untracked());
    let cur = actions.iter().position(|&a| a == resolved).unwrap_or(0);
    let n = actions.len();
    let next = if delta >= 0 {
        (cur + delta as usize) % n
    } else {
        (cur + n - ((-delta) as usize % n)) % n
    };
    live.prompt_nav.set(Some(PromptNav::Queued {
        queued_id,
        action: actions[next],
    }));
}

fn activate_prompt_nav(shell: Shell, id: u64, live: &LiveAgent) {
    let Some(nav) = live.prompt_nav.get_untracked() else {
        return;
    };
    match nav {
        PromptNav::Sent { entry_key } => {
            live.prompt_nav.set(None);
            pull_sent_prompt_to_draft(live, entry_key);
        }
        PromptNav::Queued { queued_id, action } => {
            if !live.queued_prompts.with_untracked(|q| q.iter().any(|item| item.id == queued_id)) {
                live.prompt_nav.set(None);
                return;
            }
            let resolved = resolve_queue_action(
                action,
                live.status.get_untracked(),
                live.supports_steering.get_untracked(),
            );
            match resolved {
                QueueAction::Edit => {
                    live.prompt_nav.set(None);
                    pull_queued_prompt_to_draft(live, queued_id, true);
                }
                QueueAction::Steer => {
                    force_dispatch_queued(shell, id, live, queued_id, QueueForceMode::Steer);
                    live.prompt_nav.set(None);
                }
                QueueAction::Force => {
                    force_dispatch_queued(shell, id, live, queued_id, QueueForceMode::Interrupt);
                    live.prompt_nav.set(None);
                }
                QueueAction::Send => {
                    dispatch_queued_prompt(shell, id, live, Some(queued_id));
                    live.prompt_nav.set(None);
                }
                QueueAction::Cancel => {
                    let next_queued = live.queued_prompts.with_untracked(|q| {
                        let pos = q.iter().position(|item| item.id == queued_id)?;
                        if pos + 1 < q.len() {
                            Some(q[pos + 1].id)
                        } else if pos > 0 {
                            Some(q[pos - 1].id)
                        } else {
                            None
                        }
                    });
                    remove_queued_prompt(live, queued_id);
                    if let Some(next_id) = next_queued {
                        live.prompt_nav.set(Some(PromptNav::Queued {
                            queued_id: next_id,
                            action: QueueAction::Edit,
                        }));
                    } else {
                        live.prompt_nav.set(None);
                    }
                }
            }
        }
    }
}

fn load_prompt_into_composer(live: &LiveAgent, text: String, attachments: Vec<Attachment>) {
    let next_img = attachments
        .iter()
        .filter(|a| matches!(a.kind, AttachmentKind::Image { .. }))
        .count() as u32
        + 1;
    set_composer_plain_text(live, text, true);
    live.attachments.set(attachments);
    live.next_image_num.set(next_img);
}

fn pull_queued_prompt_to_draft(live: &LiveAgent, queued_id: u64, allow_replace: bool) -> bool {
    if !allow_replace {
        let composer_empty = composer_is_empty_untracked(live)
            && live.attachments.with_untracked(Vec::is_empty);
        if !composer_empty {
            return false;
        }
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
    clear_nav_if_queued_removed(live, item.id);
    if let Some(client) = live.client() {
        client.remove_queued_prompt(item.id);
    }
    load_prompt_into_composer(live, item.text, item.attachments);
    true
}

fn pull_sent_prompt_to_draft(live: &LiveAgent, entry_key: u64) -> bool {
    let found = live.entries.with_untracked(|entries| {
        entries.iter().find_map(|e| {
            if e.key != entry_key {
                return None;
            }
            match e.kind {
                EntryKind::User { text, attachments, .. } => {
                    let body = text.get_untracked();
                    let cloned_attachments = attachments
                        .get_untracked()
                        .into_iter()
                        .map(|mut a| {
                            a.id = next_key();
                            a
                        })
                        .collect::<Vec<_>>();
                    Some((body, cloned_attachments))
                }
                _ => None,
            }
        })
    });
    let Some((text, attachments)) = found else {
        return false;
    };
    load_prompt_into_composer(live, text, attachments);
    true
}

fn dispatch_queued_prompt(shell: Shell, id: u64, live: &LiveAgent, queued_id: Option<u64>) -> bool {
    if live.status.get_untracked() != AgentStatus::Idle {
        return false;
    }
    if live.queued_prompts.with_untracked(Vec::is_empty) {
        return false;
    }
    let mut next = None;
    live.queued_prompts.update(|q| {
        let pos = match queued_id {
            Some(qid) => q.iter().position(|item| item.id == qid),
            None => (!q.is_empty()).then_some(0),
        };
        if let Some(pos) = pos {
            next = Some(q.remove(pos));
        }
    });
    let Some(item) = next else {
        return false;
    };
    clear_nav_if_queued_removed(live, item.id);
    if let Some(client) = live.client() {
        client.remove_queued_prompt(item.id);
    }
    send_prompt_with_attachments(shell, id, &item.text, item.attachments).is_ok()
}

fn dispatch_next_queued(shell: Shell, id: u64, live: &LiveAgent) -> bool {
    dispatch_queued_prompt(shell, id, live, None)
}

/// Immediately pushes a queued prompt using the requested `mode`:
/// - `Idle`: dispatches it as a normal prompt.
/// - `QueueForceMode::Steer` while `Running` on a steering-capable harness (`omp acp`, `rho --mode rpc`):
///   injects it mid-turn via `_session/steering` / `steer` without aborting the turn.
/// - `QueueForceMode::Interrupt` (or `Permission` / non-steering harness like `agy acp`):
///   cancels the active turn / pending prompt and dispatches the queued prompt as
///   soon as the turn settles.
fn force_dispatch_queued(shell: Shell, id: u64, live: &LiveAgent, queued_id: u64, mode: QueueForceMode) {
    let status = live.status.get_untracked();
    if matches!(status, AgentStatus::Starting | AgentStatus::Exited) {
        return;
    }
    let Some(client) = live.client() else {
        return;
    };
    if client.is_daemon() {
        let is_steer =
            mode == QueueForceMode::Steer && status == AgentStatus::Running && live.supports_steering.get_untracked();
        if !is_steer && matches!(status, AgentStatus::Running | AgentStatus::Permission) {
            settle_running_tools(live, ToolStatus::Cancelled);
            clear_pending_permissions(live);
            clear_pending_elicitations(live, true);
        }
        if let Err(e) = client.force_queued_prompt(queued_id, mode) {
            live.error.set(Some(e));
        }
        return;
    }

    // Local-client fallback (direct subprocess or tests).
    match status {
        AgentStatus::Idle => {
            let mut target = None;
            live.queued_prompts.update(|q| {
                let pos = if queued_id == 0 {
                    (!q.is_empty()).then_some(0)
                } else {
                    q.iter().position(|item| item.id == queued_id)
                };
                if let Some(pos) = pos {
                    target = Some(q.remove(pos));
                }
            });
            if let Some(item) = target {
                clear_nav_if_queued_removed(live, item.id);
                let _ = send_prompt_with_attachments(shell, id, &item.text, item.attachments);
            }
        }
        AgentStatus::Running if mode == QueueForceMode::Steer && client.supports_steering() => {
            let mut target = None;
            live.queued_prompts.update(|q| {
                let pos = if queued_id == 0 {
                    (!q.is_empty()).then_some(0)
                } else {
                    q.iter().position(|item| item.id == queued_id)
                };
                if let Some(pos) = pos {
                    target = Some(q.remove(pos));
                }
            });
            let Some(item) = target else { return };
            clear_nav_if_queued_removed(live, item.id);
            let blocks = build_prompt_blocks(&item.text, &item.attachments);
            live.error.set(None);
            live.follow_tail.set(true);
            finish_assistant(live);
            let preview = prompt_preview(&item.text);
            let (body, attached, animate_in) = live.owner.run(|| {
                (
                    signal(item.text.clone()),
                    signal(item.attachments.clone()),
                    signal(Some(nsh_core::time::unix_ms())),
                )
            });
            live.entries.update(|list| {
                list.push(ThreadEntry {
                    key: next_key(),
                    kind: EntryKind::User { text: body, attachments: attached, animate_in },
                });
            });
            if let Some(p) = preview {
                shell.update_agent(id, |a| a.prompt = Some(p));
            }
            live.local_steering_in_flight.borrow_mut().push_back(item);
            if let Err(e) = client.steer_prompt_blocks(&blocks) {
                live.local_steering_in_flight.borrow_mut().pop_back();
                live.error.set(Some(e));
            }
        }
        AgentStatus::Running | AgentStatus::Permission => {
            live.queued_prompts.update(|q| {
                if let Some(pos) = q.iter().position(|item| item.id == queued_id) {
                    if pos != 0 {
                        let moved = q.remove(pos);
                        q.insert(0, moved);
                    }
                }
            });
            live.force_dispatch_on_cancel.set(true);
            cancel_turn_inner(shell, id, live, true);
        }
        AgentStatus::Starting | AgentStatus::Exited => {}
    }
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
    let client = live.client().ok_or_else(|| "Agent connection unavailable".to_owned())?;
    let blocks = build_prompt_blocks(&display_text, &attachments);
    let attachments_json = serialize_attachments(&attachments);
    live.error.set(None);
    touch_model_activity(&live, true);
    clear_pending_permissions(&live);
    clear_pending_elicitations(&live, true);
    live.turn_had_ask_tool.set(false);
    live.turn_had_elicitation.set(false);
    live.turn_pr_refreshed.set(false);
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
        live.generation.set(live.generation.get().wrapping_add(1));
        if let Some(client) = live.client.borrow_mut().take() {
            client.close();
        }
        live.owner.dispose();
    }
}

fn ingest_event(shell: Shell, id: u64, live: &LiveAgent, batcher: &StreamBatcher, event: AcpEvent) {
    let is_non_empty_replay = match &event {
        AcpEvent::UserChunk(s) | AcpEvent::TextChunk(s) | AcpEvent::ThoughtChunk(s) => !s.is_empty(),
        AcpEvent::ToolCall(_) => true,
        _ => false,
    };
    if is_non_empty_replay {
        let should_clear = {
            let mut guard = live.pending_reload.borrow_mut();
            match guard.as_mut() {
                Some(pending) if !pending.cleared_entries => {
                    pending.cleared_entries = true;
                    true
                }
                _ => false,
            }
        };
        if should_clear {
            clear_transcript_for_reload(live);
        }
    }
    match &event {
        AcpEvent::TextChunk(s) | AcpEvent::ThoughtChunk(s) if !s.is_empty() => {
            touch_model_activity(live, true);
        }
        AcpEvent::ToolCall(_) | AcpEvent::ToolCallUpdate(_) => {
            touch_model_activity(live, true);
        }
        AcpEvent::PermissionRequest(_) | AcpEvent::ElicitationRequest(_) => {
            touch_model_activity(live, false);
        }
        _ => {}
    }
    match event {
        AcpEvent::TextChunk(chunk) => batcher.push_text(chunk),
        AcpEvent::ThoughtChunk(chunk) => batcher.push_thought(chunk),
        AcpEvent::UserChunk(chunk) => batcher.push_user(chunk),
        AcpEvent::ToolCall(tc) => batcher.push_tool(tc),
        AcpEvent::TurnDone { stop_reason, error } => batcher.push_turn_done(stop_reason, error),
        other @ (AcpEvent::Ready { .. }
        | AcpEvent::Exited { .. }
        | AcpEvent::QueuedPromptDispatched { .. }
        | AcpEvent::SteerCompleted { .. }) => {
            batcher.flush_all();
            apply_event(shell, id, live, other);
        }
        other => apply_event(shell, id, live, other),
    }
}

fn tool_icon_untracked(tool: ToolSignals) -> ToolIcon {
    let name = tool.name.get_untracked();
    let kind = tool.kind.get_untracked();
    let title = tool.title.get_untracked();
    ToolIcon::resolve(name.as_deref(), kind.as_deref(), &title)
}

/// Returns whether a TODO tool call should remain anchored at the top of the
/// composer (true while it has open items or is still running, false once all
/// items are complete or the tool was cancelled without a live checklist).
fn todo_snapshot_is_active(status: ToolStatus, snap: Option<&TodoSnapshot>) -> bool {
    if let Some(s) = snap {
        if s.all_complete() {
            return false;
        }
        return status != ToolStatus::Cancelled;
    }
    job_is_running(status)
}

fn todo_tool_snapshot_untracked(tool: ToolSignals) -> Option<TodoSnapshot> {
    let out = tool.output.get_untracked();
    tool.raw_input.with_untracked(|raw| parse_todo_snapshot(&out, raw.as_ref()))
}

fn is_todo_tool_anchored(tool: ToolSignals) -> bool {
    let status = tool.status.get();
    let out = tool.output.get();
    let snap = tool.raw_input.with(|raw| parse_todo_snapshot(&out, raw.as_ref()));
    todo_snapshot_is_active(status, snap.as_ref())
}

fn is_todo_tool_anchored_untracked(tool: ToolSignals) -> bool {
    let status = tool.status.get_untracked();
    let snap = todo_tool_snapshot_untracked(tool);
    todo_snapshot_is_active(status, snap.as_ref())
}

fn is_todo_hidden_inline(
    tool: ToolSignals,
    active_todo: Option<ToolSignals>,
    superseded_todos: Signal<HashSet<u64>>,
) -> bool {
    if !tool_icon_of(tool).is_todo() {
        return false;
    }
    if superseded_todos.with(|set| set.contains(&tool.key)) {
        return true;
    }
    active_todo == Some(tool) && is_todo_tool_anchored(tool)
}

/// Keeps the newest todo card focused, anchors it at the top of the composer
/// while incomplete, and marks superseded incomplete snapshots hidden inline
/// while preserving previously completed TODO cards in the transcript.
fn focus_latest_todo_card(live: &LiveAgent, latest: ToolSignals) {
    if !tool_icon_untracked(latest).is_todo() {
        return;
    }
    let others: Vec<ToolSignals> = live
        .tool_calls
        .borrow()
        .values()
        .copied()
        .filter(|t| t.key != latest.key && tool_icon_untracked(*t).is_todo())
        .collect();
    for prev in &others {
        prev.expanded.set(false);
    }
    latest.expanded.set(true);

    // Don't let a failed/cancelled todo call with no parseable checklist clobber an active anchored todo.
    let latest_status = latest.status.get_untracked();
    let latest_snap = todo_tool_snapshot_untracked(latest);
    if matches!(latest_status, ToolStatus::Failed | ToolStatus::Cancelled) && latest_snap.is_none() {
        return;
    }

    let starting_fresh = match live.active_todo.get_untracked() {
        None => true,
        Some(prev) if prev.key != latest.key => {
            let prev_complete = todo_tool_snapshot_untracked(prev).is_some_and(|s| s.all_complete());
            if !prev_complete {
                live.superseded_todos.update(|set| {
                    set.insert(prev.key);
                });
            }
            prev_complete
        }
        Some(_) => false,
    };
    if starting_fresh {
        live.active_todo_expanded.set(true);
    }
    live.active_todo.set(Some(latest));
}

fn reveal_tool(live: &LiveAgent, tool: ToolSignals, animate_at_ms: Option<f64>) {
    finish_assistant(live);
    tool.animate_in.set(animate_at_ms);
    focus_latest_todo_card(live, tool);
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

fn settle_running_tools(live: &LiveAgent, terminal: ToolStatus) -> Vec<(String, ToolSignals)> {
    let tools: Vec<(String, ToolSignals)> = live
        .tool_calls
        .borrow()
        .iter()
        .map(|(id, &tool)| (id.clone(), tool))
        .collect();
    let mut settled = Vec::new();
    for (id, tool) in tools {
        if job_is_running(tool.status.get_untracked()) {
            tool.status.set(terminal);
            settled.push((id, tool));
        }
    }
    settled
}

fn maybe_refresh_pr_for_tool(shell: Shell, live: &LiveAgent, tool_id: &str, tool: ToolSignals) {
    if live.status.get_untracked() == AgentStatus::Starting {
        return;
    }
    if tool.status.get_untracked() != ToolStatus::Completed {
        return;
    }
    if live.pr_refreshed_tools.borrow().contains(tool_id) {
        return;
    }
    let name = tool.name.get_untracked();
    let kind = tool.kind.get_untracked();
    let title = tool.title.get_untracked();
    let raw_input = tool.raw_input.get_untracked();
    let output = tool.output.get_untracked();
    if !crate::acp::tool_indicates_pr_change(name.as_deref(), kind.as_deref(), &title, raw_input.as_ref(), &output) {
        return;
    }
    live.pr_refreshed_tools.borrow_mut().insert(tool_id.to_owned());
    live.turn_pr_refreshed.set(true);
    shell.refresh_pr(live.cwd.clone());
    if let Some(extra_cwd) = crate::acp::tool_raw_input_cwd(raw_input.as_ref()) {
        if extra_cwd != live.cwd && Path::new(&extra_cwd).is_dir() {
            shell.refresh_pr(extra_cwd);
        }
    }
}

fn turn_assistant_mentions_pr_url(live: &LiveAgent) -> bool {
    live.entries.with_untracked(|list| {
        let start = list
            .iter()
            .rposition(|e| matches!(e.kind, EntryKind::User { .. }))
            .map_or(0, |idx| idx + 1);
        list[start..].iter().any(|e| match e.kind {
            EntryKind::Assistant { text, .. } => text.with_untracked(|s| crate::acp::contains_github_pr_url(s)),
            _ => false,
        })
    })
}

fn update_tool_status(tool: ToolSignals, next: ToolStatus) {
    if tool.status.get_untracked() != ToolStatus::Cancelled || !job_is_running(next) {
        tool.status.set(next);
    }
}

fn apply_turn_done(shell: Shell, id: u64, live: &LiveAgent, stop_reason: Option<String>, error: Option<String>) {
    finish_assistant(live);
    clear_pending_permissions(live);
    clear_pending_elicitations(live, false);
    let had_ask = live.turn_had_ask_tool.replace(false);
    live.turn_had_elicitation.set(false);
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
    let settled = settle_running_tools(live, terminal_tool_status);
    let was_replaying = live.status.get_untracked() == AgentStatus::Starting;
    if !was_replaying && terminal_tool_status == ToolStatus::Completed {
        for (tool_id, tool) in settled {
            maybe_refresh_pr_for_tool(shell, live, &tool_id, tool);
        }
        if !live.turn_pr_refreshed.get() && turn_assistant_mentions_pr_url(live) {
            live.turn_pr_refreshed.set(true);
            shell.refresh_pr(live.cwd.clone());
        }
    }
    live.turn_pr_refreshed.set(false);
    let has_queued = !live.queued_prompts.with_untracked(Vec::is_empty);
    touch_model_activity(live, error.is_none());
    if let Some(msg) = error {
        if let Some(sig) = outage::classify_error_text(&msg) {
            record_session_outage(live, sig);
        }
        live.error.set(Some(msg));
    } else if !cancelled && !has_queued && live.question.with_untracked(Option::is_none) {
        if let Some(questions) = extract_turn_questions(live, raw_ask.as_ref(), had_ask) {
            live.question.set(Some(QuestionPrompt::new(QuestionSource::ReplyPrompt, questions)));
        }
    }
    if !was_replaying {
        if let Some(queue_path) = live.pending_queue_clear.borrow_mut().take() {
            if !had_error && !cancelled {
                if let Err(err) = parked_queue::delete_file(&queue_path) {
                    live.error.set(Some(err));
                }
                refresh_parked_count_async(live.clone());
            }
        }
    }
    if live.status.get_untracked() != AgentStatus::Exited {
        live.status.set(AgentStatus::Idle);
        shell.update_agent(id, |a| a.status = AgentStatus::Idle);
        let force = live.force_dispatch_on_cancel.replace(false);
        if (force || (!had_error && !cancelled))
            && live.local_steering_in_flight.borrow().is_empty()
            && !live.client().is_some_and(|c| c.is_daemon())
        {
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

fn clear_live_usage_size(live: &LiveAgent) {
    live.usage.update(|cur| {
        if let Some(u) = cur.as_mut() {
            u.size = None;
        }
    });
}

fn apply_event(shell: Shell, id: u64, live: &LiveAgent, event: AcpEvent) {
    match event {
        AcpEvent::Ready { session_id, agent_name, model, models, modes } => {
            let pending_reload = live.pending_reload.borrow_mut().take();
            let reload_fresh_fallback = pending_reload
                .as_ref()
                .and_then(|p| p.previous_session_id.as_deref())
                .is_some_and(|prev| prev != session_id.as_str());
            if let Some(ref pending) = pending_reload {
                if reload_fresh_fallback {
                    if !pending.cleared_entries {
                        clear_transcript_for_reload(live);
                        shell.update_agent(id, |a| a.prompt = None);
                    }
                    if !pending.received_usage {
                        live.usage.set(None);
                    }
                }
            }
            finish_assistant(live);
            settle_running_tools(live, ToolStatus::Completed);
            clear_pending_permissions(live);
            clear_pending_elicitations(live, false);
            live.turn_had_ask_tool.set(false);
            live.turn_had_elicitation.set(false);
            live.turn_pr_refreshed.set(false);
            *live.pending_ask_input.borrow_mut() = None;
            touch_model_activity(live, true);
            live.status.set(AgentStatus::Idle);
            if let Some(client) = live.client() {
                live.supports_steering.set(client.refresh_supports_steering());
            }
            let prev_model = live.model.get_untracked();
            let prev_model_id = live.models.with_untracked(|cur| {
                cur.as_ref().map(|m| m.current_id.clone()).filter(|s| !s.is_empty())
            });
            let model_changed = (prev_model.as_deref().is_some() && model.as_deref().is_some() && prev_model != model)
                || (prev_model_id.as_deref().is_some()
                    && models
                        .as_ref()
                        .map(|m| m.current_id.as_str())
                        .filter(|s| !s.is_empty())
                        .is_some_and(|next_id| prev_model_id.as_deref() != Some(next_id)));
            if model_changed && !pending_reload.as_ref().is_some_and(|p| p.received_usage) {
                clear_live_usage_size(live);
            }
            live.model.set(model.clone());
            live.models.set(models.clone());
            live.modes.set(modes.clone());
            live.agent_name.set(friendly_agent_name(agent_name.as_deref(), &live.harness));
            if let Some(ref pending) = pending_reload {
                if let (Some(prev_mode), Some(m)) = (pending.previous_mode.as_deref(), modes.as_ref()) {
                    if let Some(opt) = m.available.iter().find(|o| o.id == prev_mode) {
                        if opt.id != m.current_id {
                            set_mode(live, &opt.id);
                        }
                    }
                }
                let n = pending.mcp_count;
                let noun = if n == 1 { "MCP server" } else { "MCP servers" };
                let notice = match (pending.resumed, reload_fresh_fallback) {
                    (true, false) => format!("Resumed session ({n} {noun})"),
                    (true, true) => format!("Could not resume; started a fresh session ({n} {noun})"),
                    (false, false) => format!("Reloaded session ({n} {noun})"),
                    (false, true) => format!("Reloaded as fresh session ({n} {noun})"),
                };
                live.parked_overlay.set(Some(ParkedOverlay::Notice(notice)));
            }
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
            let prev_session_id = shell
                .agent(id)
                .and_then(|a| a.session_id)
                .filter(|s| !s.is_empty());
            let session_changed = reload_fresh_fallback
                || prev_session_id
                    .as_deref()
                    .is_some_and(|prev| prev != session_id.as_str());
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
            if live.parked_walk.with_untracked(Option::is_some) {
                if session_changed {
                    live.parked_walk.update(|w| {
                        if let Some(state) = w.as_mut() {
                            state.from_paste = true;
                            state.last_sent_cursor = None;
                        }
                    });
                }
                persist_active_walk(shell, id, live);
            } else {
                restore_persisted_walk(shell, id, live, false);
            }
            if !live.client().is_some_and(|c| c.is_daemon()) {
                dispatch_next_queued(shell, id, live);
            }
        }
        AcpEvent::Title(title) => {
            shell.update_agent(id, |a| a.label = title);
        }
        AcpEvent::Model(m) => {
            if live.model.with_untracked(|prev| prev.as_deref().is_some_and(|p| p != m)) {
                clear_live_usage_size(live);
            }
            live.model.set(Some(m.clone()));
            shell.update_agent(id, |a| a.model = Some(m));
        }
        AcpEvent::Models(m) => {
            let prev_id = live.models.with_untracked(|cur| {
                cur.as_ref().map(|sm| sm.current_id.clone()).filter(|s| !s.is_empty())
            });
            let display = m.current_name().map(str::to_owned);
            let id_changed = prev_id.as_deref().is_some_and(|p| !m.current_id.is_empty() && p != m.current_id);
            let name_changed = display
                .as_deref()
                .is_some_and(|next| live.model.with_untracked(|prev| prev.as_deref().is_some_and(|p| p != next)));
            if id_changed || name_changed {
                clear_live_usage_size(live);
            }
            live.models.set(Some(m));
            if let Some(name) = display {
                live.model.set(Some(name.clone()));
                shell.update_agent(id, |a| a.model = Some(name));
            }
        }
        AcpEvent::CurrentModel(model_id) => {
            let mut display = model_id.clone();
            let mut id_changed = false;
            live.models.update(|cur| {
                if let Some(m) = cur.as_mut() {
                    id_changed = !m.current_id.is_empty() && m.current_id != model_id;
                    m.current_id = model_id.clone();
                    if let Some(name) = m.current_name() {
                        display = name.to_owned();
                    }
                }
            });
            let name_changed = live.model.with_untracked(|prev| prev.as_deref().is_some_and(|p| p != display));
            if id_changed || name_changed {
                clear_live_usage_size(live);
            }
            live.model.set(Some(display.clone()));
            shell.update_agent(id, |a| a.model = Some(display));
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
            if let Some(pending) = live.pending_reload.borrow_mut().as_mut() {
                pending.received_usage = true;
            }
            live.usage.update(|cur| {
                let prev_size = cur.and_then(|u| u.size);
                *cur = Some(ContextUsage {
                    used: next.used,
                    size: next.size.or(prev_size),
                });
            });
        }
        AcpEvent::UserChunk(chunk) => append_user(live, chunk),
        AcpEvent::TextChunk(chunk) => {
            if !chunk.is_empty() {
                touch_model_activity(live, true);
            }
            append_assistant(live, chunk);
        }
        AcpEvent::ThoughtChunk(chunk) => {
            if !chunk.is_empty() {
                touch_model_activity(live, true);
            }
            append_thought(live, chunk);
        }
        AcpEvent::ToolCall(tc) => {
            touch_model_activity(live, true);
            record_ask_tool_call(live, &tc.id, tc.name.as_deref(), &tc.title, Some(tc.status), tc.raw_input.as_ref());
            let existing = live.tool_calls.borrow().get(&tc.id).copied();
            if let Some(tool) = existing {
                let was_todo = tool_icon_untracked(tool).is_todo();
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
                if !was_todo && tool_icon_untracked(tool).is_todo() {
                    focus_latest_todo_card(live, tool);
                }
                maybe_refresh_pr_for_tool(shell, live, &tc.id, tool);
                if !job_is_running(tc.status) {
                    prune_permissions_for_tool(shell, id, live, &tc.id);
                }
            } else {
                let tc_id = tc.id.clone();
                let tool = live.owner.run(|| ToolSignals {
                    key: next_key(),
                    title: signal(tc.title),
                    name: signal(tc.name),
                    kind: signal(tc.kind),
                    status: signal(tc.status),
                    output: signal(tc.output),
                    raw_input: signal(tc.raw_input),
                    expanded: signal(false),
                    animate_in: signal(None),
                });
                live.tool_calls.borrow_mut().insert(tc.id, tool);
                reveal_tool(live, tool, None);
                maybe_refresh_pr_for_tool(shell, live, &tc_id, tool);
                if !job_is_running(tc.status) {
                    prune_permissions_for_tool(shell, id, live, &tc_id);
                }
            }
        }
        AcpEvent::ToolCallUpdate(patch) => {
            let terminal_status = patch.status.is_some_and(|s| !job_is_running(s));
            if let Some(tool) = live.tool_calls.borrow().get(&patch.id).copied() {
                let was_todo = tool_icon_untracked(tool).is_todo();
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
                if !was_todo && tool_icon_untracked(tool).is_todo() {
                    focus_latest_todo_card(live, tool);
                }
                let name = tool.name.get_untracked();
                let title = tool.title.get_untracked();
                let current_status = tool.status.get_untracked();
                record_ask_tool_call(
                    live,
                    &patch.id,
                    name.as_deref(),
                    &title,
                    Some(current_status),
                    patch.raw_input.as_ref(),
                );
                if patch.raw_input.is_some() {
                    tool.raw_input.set(patch.raw_input);
                }
                maybe_refresh_pr_for_tool(shell, live, &patch.id, tool);
            }
            if terminal_status {
                prune_permissions_for_tool(shell, id, live, &patch.id);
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
            enqueue_permission(shell, id, live, req);
        }
        AcpEvent::ElicitationRequest(req) => {
            let fallback_id = req.request_id.clone();
            if let Some(prompt) = QuestionPrompt::from_elicitation(req) {
                live.turn_had_elicitation.set(true);
                mark_active_ask_tools_answered(live);
                enqueue_elicitation(shell, id, live, prompt);
            } else if let Some(client) = live.client() {
                client.respond_elicitation(fallback_id, "cancel", None);
            }
        }
        AcpEvent::TurnDone { stop_reason, error } => {
            apply_turn_done(shell, id, live, stop_reason, error);
        }
        AcpEvent::QueuedPromptDispatched { queued_id, text, attachments } => {
            live.queued_prompts.update(|q| q.retain(|item| item.id != queued_id));
            clear_nav_if_queued_removed(live, queued_id);
            live.error.set(None);
            touch_model_activity(live, true);
            if live.pending_elicitations.borrow().is_empty() {
                live.question.set(None);
            }
            live.turn_had_ask_tool.set(false);
            live.turn_had_elicitation.set(false);
            live.turn_pr_refreshed.set(false);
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
            let next_status = if has_pending_interaction(live) {
                AgentStatus::Permission
            } else {
                AgentStatus::Running
            };
            live.status.set(next_status);
            shell.update_agent(id, |a| {
                a.status = next_status;
                if preview.is_some() {
                    a.prompt = preview;
                }
            });
        }
        AcpEvent::OutageNotice(sig) => {
            record_session_outage(live, sig);
        }
        AcpEvent::Error(msg) => {
            if let Some(sig) = outage::classify_error_text(&msg) {
                record_session_outage(live, sig);
            }
            live.error.set(Some(msg));
        }
        AcpEvent::SteerCompleted { prompt_required, error } => {
            let local_item = live.local_steering_in_flight.borrow_mut().pop_front();
            if let Some(msg) = error {
                if let Some(sig) = outage::classify_error_text(&msg) {
                    record_session_outage(live, sig);
                }
                live.error.set(Some(msg));
            } else if prompt_required {
                if let Some(client) = live.client() {
                    if client.is_daemon() {
                        if live.status.get_untracked() == AgentStatus::Idle {
                            touch_model_activity(live, true);
                            live.status.set(AgentStatus::Running);
                            shell.update_agent(id, |a| a.status = AgentStatus::Running);
                        }
                    } else if let Some(item) = local_item {
                        let blocks = build_prompt_blocks(&item.text, &item.attachments);
                        touch_model_activity(live, true);
                        live.status.set(AgentStatus::Running);
                        shell.update_agent(id, |a| a.status = AgentStatus::Running);
                        if let Err(e) = client.send_prompt_blocks(&blocks) {
                            live.status.set(AgentStatus::Idle);
                            shell.update_agent(id, |a| a.status = AgentStatus::Idle);
                            if let Some(sig) = outage::classify_error_text(&e) {
                                record_session_outage(live, sig);
                            }
                            live.error.set(Some(e));
                        }
                    }
                }
            }
        }
        AcpEvent::Exited { code, stderr } => {
            if live.pending_reload.borrow_mut().take().is_some()
                && live
                    .parked_overlay
                    .with_untracked(|o| matches!(o, Some(ParkedOverlay::Notice(m)) if m == RELOADING_NOTICE || m == RESUMING_NOTICE))
            {
                live.parked_overlay.set(None);
            }
            let was_starting = live.status.get_untracked() == AgentStatus::Starting;
            finish_assistant(live);
            settle_running_tools(live, ToolStatus::Failed);
            clear_pending_permissions(live);
            clear_pending_elicitations(live, true);
            live.outage.unresponsive_secs.set(None);
            live.status.set(AgentStatus::Exited);
            shell.update_agent(id, |a| a.status = AgentStatus::Exited);
            let detail = stderr.trim();
            if live.outage.session_notice.with_untracked(Option::is_none) {
                if let Some(sig) = outage::classify_error_text(detail) {
                    record_session_outage(live, sig);
                }
            }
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

fn refresh_parked_count_async(live: LiveAgent) {
    let cwd = live.cwd.clone();
    let count_sig = live.parked_count;
    spawn(async move {
        let count = git::off_thread(move || {
            let path = parked_queue::queue_file_for_cwd(&cwd);
            parked_queue::read_items(&path).len()
        })
        .await;
        count_sig.set(count);
    });
}

fn walk_session_ids(shell: Shell, id: u64) -> (Option<String>, Option<String>) {
    shell
        .agent(id)
        .map(|tab| (tab.session_id, tab.daemon_session_id))
        .unwrap_or((None, None))
}

fn persist_active_walk(shell: Shell, id: u64, live: &LiveAgent) {
    let Some(state) = live.parked_walk.get_untracked() else {
        return;
    };
    let (sid, did) = walk_session_ids(shell, id);
    let key = WalkSessionKey {
        session_id: sid.as_deref(),
        daemon_session_id: did.as_deref(),
        cwd: &live.cwd,
    };
    parked_queue::save_walk(key, &state, true);
    live.paused_walk_badge.set(None);
}

fn pause_active_walk(shell: Shell, id: u64, live: &LiveAgent) {
    let Some(state) = live.parked_walk.get_untracked() else {
        return;
    };
    let (sid, did) = walk_session_ids(shell, id);
    let key = WalkSessionKey {
        session_id: sid.as_deref(),
        daemon_session_id: did.as_deref(),
        cwd: &live.cwd,
    };
    parked_queue::save_walk(key, &state, false);
    live.parked_walk.set(None);
    live.paused_walk_badge.set(state.badge_progress());
}

/// Restores a persisted `@rivet/q` walk for tab `id`'s session.
/// When `replace_existing` is true (e.g., switching sessions via `@rivet/resume`),
/// replaces any open walk with the target session's active walk (or `None`).
fn restore_persisted_walk(shell: Shell, id: u64, live: &LiveAgent, replace_existing: bool) {
    let (sid, did) = walk_session_ids(shell, id);
    let key = WalkSessionKey {
        session_id: sid.as_deref(),
        daemon_session_id: did.as_deref(),
        cwd: &live.cwd,
    };
    if !replace_existing && live.parked_walk.with_untracked(Option::is_some) {
        persist_active_walk(shell, id, live);
        return;
    }
    match parked_queue::load_session_walk(key) {
        Some(saved) if saved.active => {
            parked_queue::rebind_session_walk(key);
            live.parked_walk.set(Some(saved.state));
            live.paused_walk_badge.set(None);
        }
        Some(saved) => {
            parked_queue::rebind_session_walk(key);
            if replace_existing {
                live.parked_walk.set(None);
            }
            live.paused_walk_badge.set(saved.state.badge_progress());
        }
        None => {
            if replace_existing {
                live.parked_walk.set(None);
            }
            live.paused_walk_badge.set(None);
        }
    }
}

fn other_active_walk_sessions(shell: Shell, id: u64) -> Vec<(Option<String>, Option<String>)> {
    let active_ids: Vec<u64> = SESSIONS.with(|s| {
        s.borrow()
            .iter()
            .filter_map(|(&tab_id, live)| {
                (tab_id != id && live.parked_walk.with_untracked(Option::is_some)).then_some(tab_id)
            })
            .collect()
    });
    if active_ids.is_empty() {
        return Vec::new();
    }
    shell.agents.with_untracked(|agents| {
        agents
            .iter()
            .filter(|a| active_ids.contains(&a.id))
            .map(|a| (a.session_id.clone(), a.daemon_session_id.clone()))
            .collect()
    })
}

fn resume_parked_walk(shell: Shell, id: u64, live: &LiveAgent) {
    if live.parked_walk.with_untracked(Option::is_some) {
        live.parked_overlay.set(None);
        return;
    }
    let (sid, did) = walk_session_ids(shell, id);
    let key = WalkSessionKey {
        session_id: sid.as_deref(),
        daemon_session_id: did.as_deref(),
        cwd: &live.cwd,
    };
    let excluded = other_active_walk_sessions(shell, id);
    let Some(mut resumed) = parked_queue::load_resumable_walk(key, &excluded) else {
        live.parked_overlay
            .set(Some(ParkedOverlay::Notice("No walk to resume.".into())));
        return;
    };
    resumed.state.last_sent_cursor = None;
    if !resumed.same_session {
        resumed.state.from_paste = true;
    }
    if !resumed.state.has_unanswered() {
        resumed.state.expanded = true;
    }
    live.parked_overlay.set(None);
    live.paused_walk_badge.set(None);
    live.parked_walk.set(Some(resumed.state));
    persist_active_walk(shell, id, live);
}

fn dismiss_paused_walk(shell: Shell, id: u64, live: &LiveAgent) {
    let (sid, did) = walk_session_ids(shell, id);
    let key = WalkSessionKey {
        session_id: sid.as_deref(),
        daemon_session_id: did.as_deref(),
        cwd: &live.cwd,
    };
    parked_queue::delete_session_walk(key);
    live.paused_walk_badge.set(None);
}

fn latest_walk_source(live: &LiveAgent) -> Option<String> {
    live.entries.with_untracked(|entries| {
        entries
            .iter()
            .rev()
            .find_map(|e| match e.kind {
                EntryKind::Assistant { text, .. } => {
                    let t = text.get_untracked();
                    (!t.trim().is_empty()).then_some(t)
                }
                _ => None,
            })
            .or_else(|| {
                entries.iter().rev().find_map(|e| match e.kind {
                    EntryKind::User { text, .. } => {
                        let t = text.get_untracked();
                        (!t.trim().is_empty()).then_some(t)
                    }
                    _ => None,
                })
            })
    })
}

fn open_parked_list(live: &LiveAgent) {
    let path = parked_queue::queue_file_for_cwd(&live.cwd);
    let items = parked_queue::read_items(&path);
    live.parked_count.set(items.len());
    if items.is_empty() {
        live.parked_overlay.set(Some(ParkedOverlay::Notice("Queue empty.".into())));
    } else {
        live.parked_overlay.set(Some(ParkedOverlay::List { items }));
    }
}

fn toggle_parked_list(live: &LiveAgent) {
    let showing_list = live
        .parked_overlay
        .with_untracked(|o| matches!(o, Some(ParkedOverlay::List { .. })));
    if showing_list {
        live.parked_overlay.set(None);
    } else {
        open_parked_list(live);
    }
}

fn remove_parked_item(live: &LiveAgent, index: usize) {
    let path = parked_queue::queue_file_for_cwd(&live.cwd);
    match parked_queue::remove_item_at(&path, index) {
        Ok(items) => {
            live.parked_count.set(items.len());
            if items.is_empty() {
                live.parked_overlay.set(None);
            } else {
                live.parked_overlay.set(Some(ParkedOverlay::List { items }));
            }
        }
        Err(err) => live.error.set(Some(err)),
    }
}

fn confirm_clear_parked(live: &LiveAgent) {
    let path = parked_queue::queue_file_for_cwd(&live.cwd);
    match parked_queue::clear_file(&path) {
        Ok(()) => {
            live.parked_count.set(0);
            live.parked_overlay.set(Some(ParkedOverlay::Notice("Queue cleared.".into())));
        }
        Err(err) => live.error.set(Some(err)),
    }
}

fn start_parked_plan(shell: Shell, id: u64, live: &LiveAgent) {
    pause_active_walk(shell, id, live);
    live.parked_overlay.set(None);
    if live.status.get_untracked() == AgentStatus::Exited {
        live.parked_overlay
            .set(Some(ParkedOverlay::Notice("Session exited — cannot plan queue.".into())));
        return;
    }
    let path = parked_queue::queue_file_for_cwd(&live.cwd);
    let items = parked_queue::read_items(&path);
    live.parked_count.set(items.len());
    if items.is_empty() {
        live.parked_overlay.set(Some(ParkedOverlay::Notice("Queue empty.".into())));
        return;
    }
    let plan_mode_id = live.modes.with_untracked(|m| {
        m.as_ref().and_then(|sm| {
            sm.available
                .iter()
                .find(|opt| opt.id.eq_ignore_ascii_case("plan") || opt.name.eq_ignore_ascii_case("plan"))
                .map(|opt| opt.id.clone())
        })
    });
    let in_plan_mode = if let Some(mode_id) = plan_mode_id {
        set_mode(live, &mode_id);
        true
    } else {
        false
    };
    let prompt = parked_queue::build_plan_prompt(&items, in_plan_mode);
    *live.pending_queue_clear.borrow_mut() = Some(path);
    let status = live.status.get_untracked();
    let direct_send = status == AgentStatus::Idle;
    live.submit_pulse.update(|(n, direct)| {
        *n = n.wrapping_add(1);
        *direct = direct_send;
    });
    if direct_send {
        if send_prompt_with_attachments(shell, id, &prompt, Vec::new()).is_err() {
            live.pending_queue_clear.borrow_mut().take();
        }
    } else {
        enqueue_prompt(live, prompt, Vec::new());
    }
}

fn try_handle_parked_command(shell: Shell, id: u64, live: &LiveAgent, attachments: &[Attachment]) -> bool {
    if attachments.iter().any(Attachment::shows_in_strip) {
        return false;
    }
    let Some(plain) = composer_single_plain_text(live) else {
        return false;
    };
    let expanded = expand_link_tags(&plain, attachments);
    let in_walk = live.parked_walk.with_untracked(Option::is_some);
    let Some(cmd) = parked_queue::parse_command(&expanded, in_walk) else {
        return false;
    };
    clear_composer(live, true);
    if !attachments.is_empty() {
        live.attachments.set(Vec::new());
    }
    match cmd {
        QCommand::Walk { pasted } => {
            if pasted.is_none() && in_walk {
                live.parked_overlay.set(None);
                live.parked_walk.update(|w| {
                    if let Some(state) = w.as_mut() {
                        state.expanded = !state.expanded;
                    }
                });
                persist_active_walk(shell, id, live);
                return true;
            }
            let from_paste = pasted.is_some();
            let source = pasted.or_else(|| latest_walk_source(live));
            let items = source
                .as_deref()
                .map(parked_queue::split_walk_items)
                .unwrap_or_default();
            if items.is_empty() {
                open_parked_list(live);
            } else {
                live.parked_overlay.set(None);
                live.paused_walk_badge.set(None);
                live.parked_walk.set(Some(WalkState::new(items, from_paste)));
                persist_active_walk(shell, id, live);
            }
        }
        QCommand::List => {
            open_parked_list(live);
        }
        QCommand::Clear => {
            let path = parked_queue::queue_file_for_cwd(&live.cwd);
            let count = parked_queue::read_items(&path).len();
            live.parked_count.set(count);
            if count == 0 {
                live.parked_overlay.set(Some(ParkedOverlay::Notice("Queue empty.".into())));
            } else {
                live.parked_overlay.set(Some(ParkedOverlay::ConfirmClear { count }));
            }
        }
        QCommand::Resume => {
            resume_parked_walk(shell, id, live);
        }
        QCommand::Plan => {
            start_parked_plan(shell, id, live);
        }
        QCommand::Add(desc) => {
            let walk_item = live
                .parked_walk
                .with_untracked(|w| w.as_ref().and_then(|s| s.current().map(|i| i.raw.clone())));
            let ctx = parked_queue::harvest_walk_context(&desc, walk_item.as_deref());
            let path = parked_queue::queue_file_for_cwd(&live.cwd);
            if let Err(err) = parked_queue::append_item(&path, &desc, ctx.as_deref()) {
                live.error.set(Some(err));
                return true;
            }
            live.parked_count.set(parked_queue::read_items(&path).len());
            if in_walk {
                let mut done_count = None;
                live.parked_walk.update(|w| {
                    if let Some(state) = w.as_mut() {
                        done_count = state.record_and_advance(WalkAnswer::Queued(desc.clone()));
                    }
                });
                if let Some(n) = done_count {
                    pause_active_walk(shell, id, live);
                    live.parked_overlay
                        .set(Some(ParkedOverlay::Notice(format!("Done — {n} queued."))));
                } else {
                    persist_active_walk(shell, id, live);
                    live.parked_overlay.set(None);
                }
            } else {
                live.parked_overlay
                    .set(Some(ParkedOverlay::Notice(format!("Queued: {desc}"))));
            }
        }
        QCommand::WalkQueueCurrent => {
            let walk_item = live
                .parked_walk
                .with_untracked(|w| w.as_ref().and_then(|s| s.current().map(|i| i.raw.clone())));
            let Some((desc, ctx)) = walk_item.as_deref().and_then(parked_queue::walk_item_to_entry) else {
                return true;
            };
            let path = parked_queue::queue_file_for_cwd(&live.cwd);
            if let Err(err) = parked_queue::append_item(&path, &desc, ctx.as_deref()) {
                live.error.set(Some(err));
                return true;
            }
            live.parked_count.set(parked_queue::read_items(&path).len());
            let mut done_count = None;
            live.parked_walk.update(|w| {
                if let Some(state) = w.as_mut() {
                    done_count = state.record_and_advance(WalkAnswer::Queued(desc.clone()));
                }
            });
            if let Some(n) = done_count {
                pause_active_walk(shell, id, live);
                live.parked_overlay
                    .set(Some(ParkedOverlay::Notice(format!("Done — {n} queued."))));
            } else {
                persist_active_walk(shell, id, live);
                live.parked_overlay.set(None);
            }
        }
        QCommand::WalkSkip => {
            let mut done_count = None;
            live.parked_walk.update(|w| {
                if let Some(state) = w.as_mut() {
                    done_count = state.record_and_advance(WalkAnswer::Skipped);
                }
            });
            if let Some(n) = done_count {
                pause_active_walk(shell, id, live);
                live.parked_overlay
                    .set(Some(ParkedOverlay::Notice(format!("Done — {n} queued."))));
            } else {
                persist_active_walk(shell, id, live);
                live.parked_overlay.set(None);
            }
        }
        QCommand::WalkEnd => {
            pause_active_walk(shell, id, live);
            live.parked_overlay.set(None);
        }
    }
    true
}

const RELOADING_NOTICE: &str = "Reloading session…";
const RESUMING_NOTICE: &str = "Resuming session…";
const LOADING_SESSIONS_NOTICE: &str = "Loading sessions…";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionCommand {
    Reload,
    Resume,
    Continue,
}

/// The rest of `text` after a leading `@rivet/` (ASCII case-insensitive).
fn strip_rivet_prefix(text: &str) -> Option<&str> {
    let n = RIVET_COMMAND_PREFIX.len();
    text.get(..n).filter(|p| p.eq_ignore_ascii_case(RIVET_COMMAND_PREFIX))?;
    text.get(n..)
}

/// `@rivet/reload`, `@rivet/resume`, or `@rivet/continue` alone on the line.
fn parse_session_command(text: &str) -> Option<SessionCommand> {
    let name = strip_rivet_prefix(text.trim())?;
    [
        ("reload", SessionCommand::Reload),
        ("resume", SessionCommand::Resume),
        ("continue", SessionCommand::Continue),
    ]
    .into_iter()
    .find_map(|(n, cmd)| name.eq_ignore_ascii_case(n).then_some(cmd))
}

fn clear_transcript_for_reload(live: &LiveAgent) {
    live.entries.set(Vec::new());
    live.tool_calls.borrow_mut().clear();
    live.answered_ask_tools.borrow_mut().clear();
    live.pr_refreshed_tools.borrow_mut().clear();
    live.active_todo.set(None);
    live.active_todo_expanded.set(true);
    live.superseded_todos.set(HashSet::new());
}

/// Restarts the tab's ACP subprocess in place with freshly loaded `mcp.json`
/// servers (and any updated agent config), loading saved session `resume` when
/// given (`@rivet/resume`, `@rivet/continue`), else the current `session_id`,
/// when the harness supports `session/load`.
fn reload_session(shell: Shell, id: u64, live: &LiveAgent, resume: Option<String>) {
    let resumed = resume.is_some();
    if let Some(sid) = resume {
        shell.update_agent(id, |a| {
            a.session_id = Some(sid);
            a.prompt = None;
        });
    }
    let Some(tab) = shell.agent(id) else {
        live.error.set(Some("Agent session metadata unavailable".into()));
        return;
    };
    let previous_mode = live
        .modes
        .with_untracked(|m| m.as_ref().map(|sm| sm.current_id.clone()));
    let generation = live.generation.get().wrapping_add(1);
    live.generation.set(generation);

    finish_assistant(live);
    settle_running_tools(live, ToolStatus::Cancelled);
    clear_pending_permissions(live);
    clear_pending_elicitations(live, true);
    live.turn_had_ask_tool.set(false);
    live.turn_had_elicitation.set(false);
    live.turn_pr_refreshed.set(false);
    *live.pending_ask_input.borrow_mut() = None;
    live.force_dispatch_on_cancel.set(false);
    live.local_steering_in_flight.borrow_mut().clear();
    live.error.set(None);
    touch_model_activity(live, true);
    live.commands.set(Vec::new());
    if let Some(old_client) = live.client.borrow_mut().take() {
        old_client.close();
    }

    let mcp_servers = mcp_servers_for_tab(id, &tab.program);
    let mcp_count = mcp_servers.len();
    let resume_session = tab.session_id.filter(|s| !s.is_empty());

    live.status.set(AgentStatus::Starting);
    shell.update_agent(id, |a| {
        a.status = AgentStatus::Starting;
        a.daemon_session_id = None;
    });
    if resumed {
        // The resumed session replays its own transcript; nothing of this one carries over.
        clear_transcript_for_reload(live);
        live.usage.set(None);
        restore_persisted_walk(shell, id, live, true);
    }
    live.parked_overlay.set(Some(ParkedOverlay::Notice(
        if resumed { RESUMING_NOTICE } else { RELOADING_NOTICE }.into(),
    )));
    *live.pending_reload.borrow_mut() = Some(PendingReload {
        previous_session_id: resume_session.clone(),
        cleared_entries: resumed,
        received_usage: false,
        mcp_count,
        previous_mode,
        resumed,
    });

    match spawn_acp_client(&tab.cwd, &tab.program, &tab.args, &tab.command, mcp_servers, resume_session) {
        Ok((client, rx)) => {
            if let Some(did) = client.daemon_session_id() {
                let did = did.to_owned();
                shell.update_agent(id, |a| a.daemon_session_id = Some(did));
                if live.parked_walk.with_untracked(Option::is_some) {
                    persist_active_walk(shell, id, live);
                } else {
                    restore_persisted_walk(shell, id, live, false);
                }
            }
            live.supports_steering.set(client.supports_steering());
            if client.is_daemon() {
                for item in live.queued_prompts.get_untracked() {
                    let blocks = build_prompt_blocks(&item.text, &item.attachments);
                    let attachments_json = serialize_attachments(&item.attachments);
                    let _ = client.enqueue_prompt(&DaemonQueuedPrompt {
                        id: item.id,
                        text: item.text,
                        attachments: attachments_json,
                        blocks,
                        queued_at_ms: item.queued_at_ms,
                    });
                }
            }
            *live.client.borrow_mut() = Some(client);
            spawn_event_loop(shell, id, live.clone(), generation, rx);
        }
        Err(msg) => {
            *live.pending_reload.borrow_mut() = None;
            live.parked_overlay.set(None);
            live.status.set(AgentStatus::Exited);
            live.error.set(Some(msg));
            shell.update_agent(id, |a| a.status = AgentStatus::Exited);
        }
    }
}

/// Lists the harness's saved sessions for this tab's directory other than the
/// current one, then shows them as a picker (`@rivet/resume`) or, with
/// `latest`, resumes the newest (`@rivet/continue`).
fn pick_session(shell: Shell, id: u64, live: &LiveAgent, latest: bool) {
    let Some(tab) = shell.agent(id) else {
        live.error.set(Some("Agent session metadata unavailable".into()));
        return;
    };
    live.parked_overlay
        .set(Some(ParkedOverlay::Notice(LOADING_SESSIONS_NOTICE.into())));
    let task_live = live.clone();
    live.owner.run(|| {
        spawn(async move {
            let (cwd, program, args) = (tab.cwd, tab.program, tab.args);
            let listed = git::off_thread(move || crate::acp_sessions::list_sessions(&cwd, &program, &args)).await;
            // Dismissing the loading notice cancels the pick.
            let waiting = task_live
                .parked_overlay
                .with_untracked(|o| matches!(o, Some(ParkedOverlay::Notice(m)) if m == LOADING_SESSIONS_NOTICE));
            if !waiting {
                return;
            }
            let current = shell.agent(id).and_then(|a| a.session_id);
            let notice = |msg: String| task_live.parked_overlay.set(Some(ParkedOverlay::Notice(msg)));
            match listed {
                Err(e) => notice(e),
                Ok(mut items) => {
                    items.retain(|s| current.as_deref() != Some(s.session_id.as_str()));
                    if items.is_empty() {
                        notice("No other saved sessions in this directory.".into());
                    } else if latest {
                        reload_session(shell, id, &task_live, Some(items.swap_remove(0).session_id));
                    } else {
                        task_live.parked_overlay.set(Some(ParkedOverlay::Sessions { items }));
                    }
                }
            }
        });
    });
}

fn try_handle_session_command(shell: Shell, id: u64, live: &LiveAgent, has_attachments: bool) -> bool {
    if has_attachments {
        return false;
    }
    let Some(cmd) = composer_single_plain_text(live).and_then(|t| parse_session_command(&t)) else {
        return false;
    };
    clear_composer(live, true);
    match cmd {
        SessionCommand::Reload => reload_session(shell, id, live, None),
        SessionCommand::Resume => pick_session(shell, id, live, false),
        SessionCommand::Continue => pick_session(shell, id, live, true),
    }
    true
}

/// Catches a mistyped `@rivet/…` command so it is not sent to the agent as a prompt.
fn try_handle_unknown_rivet_command(live: &LiveAgent, has_attachments: bool) -> bool {
    if has_attachments {
        return false;
    }
    let Some(plain) = composer_single_plain_text(live) else {
        return false;
    };
    let Some(word) = plain.split_whitespace().next().filter(|w| strip_rivet_prefix(w).is_some()) else {
        return false;
    };
    let known = rivet_commands(live.parked_walk.with_untracked(Option::is_some))
        .iter()
        .map(|c| format!("{RIVET_COMMAND_PREFIX}{}", c.name))
        .collect::<Vec<_>>()
        .join(", ");
    live.parked_overlay.set(Some(ParkedOverlay::Notice(format!(
        "Unknown Rivet command {word}. Try {known}."
    ))));
    true
}

fn prepend_walk_focus_if_needed(live: &LiveAgent, text: String) -> String {
    let needs_focus = live
        .parked_walk
        .with_untracked(|w| w.as_ref().is_some_and(|s| s.last_sent_cursor != Some(s.cursor)));
    if !needs_focus {
        return text;
    }
    let trimmed = text.trim();
    // Don't break harness slash commands (`/compact`, `/clear`, ...) or
    // duplicate an existing `<q-item>` block (e.g., from pulling back a sent prompt).
    if matches!(
        leading_command_span_in(trimmed, false),
        Some((_, _, CommandSpanTone::Harness))
    ) {
        return text;
    }
    let open_tag = format!("<{}>", parked_queue::WALK_FOCUS_TAG);
    if trimmed.contains(&open_tag) {
        return text;
    }
    let mut block = None;
    live.parked_walk.update(|w| {
        if let Some(state) = w.as_mut() {
            block = state.take_focus_block();
        }
    });
    match block {
        Some(b) if trimmed.is_empty() => b,
        Some(b) => format!("{b}\n{text}"),
        None => text,
    }
}

fn send_draft(shell: Shell, id: u64, live: &LiveAgent) {
    live.prompt_nav.set(None);
    let status = live.status.get_untracked();
    if status == AgentStatus::Permission {
        if let Some(plain) = composer_single_plain_text(live) {
            if let Some(req) = live.permission.get_untracked() {
                if let Ok(idx) = plain.trim().parse::<usize>() {
                    if let Some(opt) = idx.checked_sub(1).and_then(|i| req.options.get(i)) {
                        clear_composer(live, true);
                        answer_permission(shell, id, live, Some(&opt.option_id));
                        return;
                    }
                }
            }
        }
    }
    let attachments = live.attachments.get_untracked();
    if try_handle_session_command(shell, id, live, !attachments.is_empty()) {
        return;
    }
    if try_handle_parked_command(shell, id, live, &attachments) {
        return;
    }
    if try_handle_unknown_rivet_command(live, !attachments.is_empty()) {
        return;
    }
    if status == AgentStatus::Exited {
        return;
    }
    let text = serialize_composer(live);
    if text.is_empty() && attachments.is_empty() {
        return;
    }
    let sent_cursor_before = live
        .parked_walk
        .with_untracked(|w| w.as_ref().and_then(|s| s.last_sent_cursor));
    let text = prepend_walk_focus_if_needed(live, text);
    let sent_cursor_after = live
        .parked_walk
        .with_untracked(|w| w.as_ref().and_then(|s| s.last_sent_cursor));
    if sent_cursor_before != sent_cursor_after {
        persist_active_walk(shell, id, live);
    }
    if live
        .parked_overlay
        .with_untracked(|o| matches!(o, Some(ParkedOverlay::Notice(_))))
    {
        live.parked_overlay.set(None);
    }
    clear_composer(live, true);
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

fn has_pending_interaction(live: &LiveAgent) -> bool {
    !live.pending_permissions.borrow().is_empty() || !live.pending_elicitations.borrow().is_empty()
}

fn sync_interactive_status(shell: Shell, id: u64, live: &LiveAgent) {
    let current = live.status.get_untracked();
    if matches!(current, AgentStatus::Exited | AgentStatus::Starting) {
        return;
    }
    if has_pending_interaction(live) {
        if current != AgentStatus::Permission {
            live.status.set(AgentStatus::Permission);
            shell.update_agent(id, |a| a.status = AgentStatus::Permission);
        }
    } else if current == AgentStatus::Permission {
        live.status.set(AgentStatus::Running);
        shell.update_agent(id, |a| a.status = AgentStatus::Running);
    }
}

fn sync_permission_signals(live: &LiveAgent) {
    let (front, len) = {
        let q = live.pending_permissions.borrow();
        (q.front().cloned(), q.len())
    };
    if live.permission.get_untracked() != front {
        live.permission.set(front);
    }
    if live.permission_queue_len.get_untracked() != len {
        live.permission_queue_len.set(len);
    }
}

fn enqueue_permission(shell: Shell, id: u64, live: &LiveAgent, req: PermissionRequest) {
    {
        let mut q = live.pending_permissions.borrow_mut();
        if let Some(existing) = q.iter_mut().find(|r| r.request_id == req.request_id) {
            *existing = req;
        } else {
            q.push_back(req);
        }
    }
    sync_permission_signals(live);
    sync_interactive_status(shell, id, live);
}

fn prune_permissions_for_tool(shell: Shell, id: u64, live: &LiveAgent, tool_call_id: &str) {
    let changed = {
        let mut q = live.pending_permissions.borrow_mut();
        let before = q.len();
        q.retain(|r| r.tool_call_id.as_deref() != Some(tool_call_id));
        q.len() != before
    };
    if changed {
        sync_permission_signals(live);
        sync_interactive_status(shell, id, live);
    }
}

fn clear_pending_permissions(live: &LiveAgent) {
    live.pending_permissions.borrow_mut().clear();
    sync_permission_signals(live);
}

fn elicitation_request_id(prompt: &QuestionPrompt) -> Option<&serde_json::Value> {
    match &prompt.source {
        QuestionSource::Elicitation { request_id } => Some(request_id),
        QuestionSource::ReplyPrompt => None,
    }
}

fn enqueue_elicitation(shell: Shell, id: u64, live: &LiveAgent, prompt: QuestionPrompt) {
    let incoming_id = elicitation_request_id(&prompt).cloned();
    let should_display = {
        let mut q = live.pending_elicitations.borrow_mut();
        if let Some(ref rid) = incoming_id {
            if let Some(pos) = q.iter().position(|p| elicitation_request_id(p) == Some(rid)) {
                q[pos] = prompt.clone();
                pos == 0
            } else {
                let was_empty = q.is_empty();
                q.push_back(prompt.clone());
                was_empty
            }
        } else {
            let was_empty = q.is_empty();
            q.push_back(prompt.clone());
            was_empty
        }
    };
    let active_is_elicitation = live
        .question
        .with_untracked(|q| q.as_ref().is_some_and(QuestionPrompt::is_elicitation));
    if should_display || !active_is_elicitation {
        let front = live.pending_elicitations.borrow().front().cloned();
        live.question.set(front);
    }
    sync_interactive_status(shell, id, live);
}

fn clear_pending_elicitations(live: &LiveAgent, clear_reply_prompt: bool) {
    live.pending_elicitations.borrow_mut().clear();
    if clear_reply_prompt
        || live
            .question
            .with_untracked(|q| q.as_ref().is_some_and(QuestionPrompt::is_elicitation))
    {
        live.question.set(None);
    }
}

fn cancel_turn(shell: Shell, id: u64, live: &LiveAgent) {
    cancel_turn_inner(shell, id, live, false);
}

fn cancel_turn_inner(shell: Shell, id: u64, live: &LiveAgent, preserve_force: bool) {
    if !preserve_force {
        live.force_dispatch_on_cancel.set(false);
    }
    settle_running_tools(live, ToolStatus::Cancelled);
    let perms: Vec<PermissionRequest> = live.pending_permissions.borrow_mut().drain(..).collect();
    sync_permission_signals(live);
    let mut elic_ids: Vec<serde_json::Value> = live
        .pending_elicitations
        .borrow_mut()
        .drain(..)
        .filter_map(|q| match q.source {
            QuestionSource::Elicitation { request_id } => Some(request_id),
            QuestionSource::ReplyPrompt => None,
        })
        .collect();
    if let Some(q) = live.question.get_untracked() {
        if let QuestionSource::Elicitation { request_id } = q.source {
            if !elic_ids.iter().any(|id| id == &request_id) {
                elic_ids.push(request_id);
            }
        }
        live.question.set(None);
    }
    if !elic_ids.is_empty() {
        mark_active_ask_tools_answered(live);
    }
    if let Some(client) = live.client() {
        for req in perms {
            client.respond_permission(req.request_id, None);
        }
        for request_id in elic_ids {
            client.respond_elicitation(request_id, "cancel", None);
        }
        client.cancel();
        sync_interactive_status(shell, id, live);
    }
}

fn answer_permission(shell: Shell, id: u64, live: &LiveAgent, option_id: Option<&str>) {
    let req = live
        .pending_permissions
        .borrow_mut()
        .pop_front()
        .or_else(|| live.permission.get_untracked());
    let Some(req) = req else {
        sync_permission_signals(live);
        return;
    };
    sync_permission_signals(live);
    if let Some(client) = live.client() {
        client.respond_permission(req.request_id, option_id);
    }
    sync_interactive_status(shell, id, live);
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

fn mark_active_ask_tools_answered(live: &LiveAgent) {
    let ask_ids: Vec<String> = live
        .tool_calls
        .borrow()
        .iter()
        .filter_map(|(tc_id, tool)| {
            let name = tool.name.get_untracked();
            let title = tool.title.get_untracked();
            is_ask_tool(name.as_deref(), &title).then(|| tc_id.clone())
        })
        .collect();
    if !ask_ids.is_empty() {
        live.answered_ask_tools.borrow_mut().extend(ask_ids);
    }
    live.turn_had_ask_tool.set(false);
    *live.pending_ask_input.borrow_mut() = None;
}

fn record_ask_tool_call(
    live: &LiveAgent,
    tool_id: &str,
    name: Option<&str>,
    title: &str,
    status: Option<ToolStatus>,
    raw_input: Option<&serde_json::Value>,
) {
    if !is_ask_tool(name, title) {
        return;
    }
    if live.answered_ask_tools.borrow().contains(tool_id) {
        return;
    }
    if status == Some(ToolStatus::Completed) && live.turn_had_elicitation.get() {
        live.answered_ask_tools.borrow_mut().insert(tool_id.to_owned());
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
    let description = obj
        .get("description")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(QuestionItem {
        key: format!("q_{idx}"),
        prompt,
        description,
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
                    description: None,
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
    live.turn_had_ask_tool.set(false);
    *live.pending_ask_input.borrow_mut() = None;
    match prompt.source {
        QuestionSource::Elicitation { ref request_id } => {
            let next = {
                let mut q = live.pending_elicitations.borrow_mut();
                if let Some(pos) = q.iter().position(|p| elicitation_request_id(p) == Some(request_id)) {
                    q.remove(pos);
                }
                q.front().cloned()
            };
            live.question.set(next);
            live.turn_had_elicitation.set(true);
            mark_active_ask_tools_answered(live);
            let content = prompt.build_elicitation_content();
            if let Some(client) = live.client() {
                client.respond_elicitation(request_id.clone(), "accept", Some(content));
            }
            sync_interactive_status(shell, id, live);
        }
        QuestionSource::ReplyPrompt => {
            live.question.set(None);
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
    if let QuestionSource::Elicitation { request_id } = prompt.source {
        let next = {
            let mut q = live.pending_elicitations.borrow_mut();
            if let Some(pos) = q.iter().position(|p| elicitation_request_id(p) == Some(&request_id)) {
                q.remove(pos);
            }
            q.front().cloned()
        };
        live.question.set(next);
        live.turn_had_elicitation.set(true);
        mark_active_ask_tools_answered(live);
        if let Some(client) = live.client() {
            client.respond_elicitation(request_id, "cancel", None);
        }
        sync_interactive_status(shell, id, live);
    } else {
        live.question.set(None);
    }
}

fn set_mode(live: &LiveAgent, mode_id: &str) {
    let Some(client) = live.client() else {
        return;
    };
    match client.set_mode(mode_id) {
        Ok(()) => live.error.set(None),
        Err(e) => live.error.set(Some(e)),
    }
}

fn set_model(live: &LiveAgent, config_id: Option<&str>, model_id: &str) {
    let Some(client) = live.client() else {
        return;
    };
    match client.set_model(config_id, model_id) {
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

fn has_model_token(m: &str, token: &str) -> bool {
    m.split(|c: char| !c.is_ascii_alphanumeric()).any(|part| part == token)
}

/// Fallback context window size inferred from a reported model name or ID when
/// an ACP harness emits token usage without an explicit `size` / `contextWindow`.
fn inferred_context_window(model: &str) -> Option<u64> {
    let m = model.trim().to_lowercase();
    if m.is_empty() {
        return None;
    }
    if has_model_token(&m, "1m") || has_model_token(&m, "1000k") {
        return Some(1_000_000);
    }
    if has_model_token(&m, "200k") {
        return Some(200_000);
    }
    if has_model_token(&m, "128k") {
        return Some(128_000);
    }
    if m.contains("gemini") || m.contains("gpt-4.1") || m.contains("gpt-5.4") {
        return Some(1_000_000);
    }
    if m.contains("gpt-5") || m.contains("codex") {
        return Some(400_000);
    }
    if m.contains("gpt-4o") {
        return Some(128_000);
    }
    if m.contains("claude")
        || m.contains("sonnet")
        || m.contains("opus")
        || m.contains("haiku")
        || has_model_token(&m, "o1")
        || has_model_token(&m, "o3")
        || has_model_token(&m, "o4")
    {
        return Some(200_000);
    }
    None
}

fn resolve_context_usage_with_model_id(
    usage: Option<ContextUsage>,
    model: Option<&str>,
    model_id: Option<&str>,
) -> (u64, Option<u64>, f64) {
    let used = usage.map_or(0, |u| u.used);
    // Prefer an explicit agent-reported size. When inferring from the active
    // model, check both the raw model ID (which may carry tags like `[1m]`)
    // and the display name, preferring the larger window if one carries a
    // specific tier qualifier (e.g. `claude-opus-4-6[1m]` vs `"Opus 4.6"`).
    let inferred = match (model.and_then(inferred_context_window), model_id.and_then(inferred_context_window)) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    };
    let size = usage.and_then(|u| u.size).or(inferred);
    let pct = match size {
        Some(cap) if cap > 0 => (used as f64 / cap as f64).clamp(0.0, 1.0),
        _ => 0.0,
    };
    (used, size, pct)
}

#[cfg(test)]
fn resolve_context_usage(usage: Option<ContextUsage>, model: Option<&str>) -> (u64, Option<u64>, f64) {
    resolve_context_usage_with_model_id(usage, model, None)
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
fn context_usage_chip(
    usage: Signal<Option<ContextUsage>>,
    model: Signal<Option<String>>,
    models: Signal<Option<SessionModels>>,
) -> impl IntoElement {
    const TRACK_W: f32 = 36.0;
    let resolved = move || {
        let u = usage.get();
        let m = model.get();
        let mid = models.with(|ms| ms.as_ref().map(|s| s.current_id.clone()).filter(|s| !s.is_empty()));
        resolve_context_usage_with_model_id(u, m.as_deref(), mid.as_deref())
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
/// is starting or actively running a turn, with a subtle status hint if the
/// model is unresponsive or retrying after a provider error.
fn chat_spinner(status: Signal<AgentStatus>, outage: OutageSignals) -> impl IntoElement {
    when(
        move || matches!(status.get(), AgentStatus::Starting | AgentStatus::Running),
        move || {
            let angle = animated_value(0.0);
            let spin = Animation::timing(&angle, 360.0, Timing::new(850.0, Easing::Linear)).looped(None);
            let _ = spin.start();
            cleanup(move || spin.stop());
            let hint = computed(move || {
                if let Some(sig) = outage.session_notice.get() {
                    return Some((sig.title, sig.kind.severity()));
                }
                let secs = outage.unresponsive_secs.get()?;
                let dur = format_stall_duration(secs);
                let label = if status.get() == AgentStatus::Starting {
                    format!("Starting session · {dur}")
                } else {
                    format!("Waiting on model · {dur}")
                };
                let sev = if secs >= STALL_MAJOR_SECS {
                    OutageSeverity::Major
                } else {
                    OutageSeverity::Degraded
                };
                Some((label, sev))
            });
            view()
                .w_full()
                .flex_row()
                .items_center()
                .gap_2()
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
                        .border_t_color(move || match hint.get().map(|(_, s)| s) {
                            Some(OutageSeverity::Major) => Hsla::from(error_tone()),
                            Some(OutageSeverity::Degraded) => Hsla::from(warning()),
                            None => Hsla::from(rgb(theme::current().vars.accent)),
                        })
                        .bind_rotate(&angle),
                )
                .child(dynamic(move || {
                    let (label, sev) = hint.get()?;
                    let tone = match sev {
                        OutageSeverity::Major => error_tone(),
                        OutageSeverity::Degraded => warning(),
                    };
                    Some(
                        text(label)
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(tone),
                    )
                }))
        },
    )
}

#[derive(Clone, Copy, PartialEq, Props)]
pub struct AgentViewProps {
    /// The Agent tab ([`crate::state::AgentTab::id`]).
    pub tab: Prop<u32>,
    /// The column showing it ([`crate::panes::Group::id`]).
    pub group: Prop<u32>,
}

/// The mounted view for an Agent tab. A component: `TextView` descendants adopt
/// the nearest ancestor component's owner, so `markdown_parts` must be provided
/// by a component rather than a plain function nested inside `resizable_panel`.
#[component]
pub fn AgentView(props: AgentViewProps) -> impl IntoElement {
    let shell = crate::state::shell();
    let id = u64::from(props.tab.get_untracked());
    let group = u64::from(props.group.get_untracked());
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

    let column_active = computed(move || {
        let dir = shell.directory();
        shell.columns.with(|c| c.get(&dir).map_or(0, |cols| cols.active_group)) == group
    });
    let hub_ctx = use_context::<crate::hub::Hub>();
    let palette_open = computed(move || hub_ctx.is_some_and(|h| h.palette.with(Option::is_some)));
    let composer_focus = ComposerFocus::new(shell, group, column_active, live.composer_segments);
    let should_auto_focus = column_active.get_untracked()
        && !shell.panes_overlay.get_untracked()
        && (!palette_open.get_untracked() || shell.focus_pending.get_untracked());

    // Focus the composer input when this column becomes active, when a tab/column
    // click requests focus (`focus_pending`), or when the palette / panes overlay
    // closes over it — mirroring `TermView`.
    let was_open = Cell::new(palette_open.get_untracked());
    {
        let focus = composer_focus.clone();
        effect(move || {
            let ready = column_active.get() && !shell.panes_overlay.get();
            let pending = shell.focus_pending.get();
            let open = palette_open.get();
            let prev_open = was_open.replace(open);
            if open && !prev_open {
                untracked(|| shell.focus_pending.set(false));
                return;
            }
            if ready && (!open || pending) {
                focus.focus();
                untracked(|| shell.focus_pending.set(false));
            }
        });
    }

    // Re-focus the composer input whenever the Rivet window regains OS focus
    // while this ACP tab is in the active column.
    {
        let focus = composer_focus.clone();
        nsh_core::element::desktop::current_window().on_focus_change(move |focused| {
            if !focused {
                return;
            }
            let palette_focused = hub_ctx.is_some_and(|h| h.palette_focused.get_untracked());
            if column_active.get_untracked() && !shell.panes_overlay.get_untracked() && !palette_focused {
                focus.focus();
                shell.focus_pending.set(false);
            }
        });
    }


    let scroll_ref = element_ref();
    let scroll_y = signal(0.0_f32);
    let content_h = signal(0.0_f32);
    let viewport_h = signal(0.0_f32);
    let tail_state = Rc::new(RefCell::new(TailSeekState::new()));
    let seek_gen = Rc::new(Cell::new(0_u64));
    let view_alive = Rc::new(Cell::new(true));
    // Mounting a fresh AgentView always starts its scroll view at y = 0; reset
    // follow_tail so switching back from another worktree/tab lands at the bottom.
    live.follow_tail.set(true);
    {
        let alive = view_alive.clone();
        cleanup(move || alive.set(false));
    }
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
    let show_scroll_down = computed(move || can_scroll_down(scroll_y.get(), content_h.get(), viewport_h.get()));
    let follow_on_viewport = live.follow_tail.clone();
    let follow_on_scroll = live.follow_tail.clone();
    let follow_on_drag = live.follow_tail.clone();
    let follow_on_content = live.follow_tail.clone();
    let status_on_viewport = live.status;
    let status_on_content = live.status;

    // Keep any keyboard-highlighted sent user prompt scrolled cleanly into view.
    {
        let prompt_nav = live.prompt_nav;
        let follow_on_nav = live.follow_tail.clone();
        let tail_on_nav = tail_state.clone();
        let gen_on_nav = seek_gen.clone();
        let alive_on_nav = view_alive.clone();
        effect(move || {
            let Some(PromptNav::Sent { entry_key }) = prompt_nav.get() else {
                return;
            };
            let Some((y, h)) = user_bounds.with_untracked(|m| m.get(&entry_key).copied()) else {
                return;
            };
            let hidden_by_sticky = sticky_prompt
                .get_untracked()
                .is_some_and(|(k, _, _)| k == entry_key);
            if let Some(target_y) = prompt_nav_scroll_target(
                y,
                h,
                scroll_y.get_untracked(),
                viewport_h.get_untracked(),
                hidden_by_sticky,
            ) {
                follow_on_nav.set(false);
                let action = tail_on_nav.borrow_mut().cancel();
                apply_tail_seek_action(action, scroll_ref, scroll_y, &tail_on_nav, &gen_on_nav, &alive_on_nav);
                scroll_ref.scroll_to(point(px(0.0), px(target_y)), true);
            }
        });
    }

    // Watch for an unresponsive model or slow session startup while this tab is mounted.
    // On the initial transition into a stall, trigger an immediate provider status check.
    {
        let update_stall = {
            let live = live.clone();
            move || {
                let st = live.status.get_untracked();
                let active_tool = has_active_tool_untracked(&live);
                let next = compute_stall_secs(
                    st,
                    active_tool,
                    live.outage.last_activity_ms.get_untracked(),
                    nsh_core::time::unix_ms(),
                );
                let prev = live.outage.unresponsive_secs.get_untracked();
                if next != prev {
                    live.outage.unresponsive_secs.set(next);
                    if prev.is_none() && next.is_some() {
                        outage::trigger_refresh(tab_provider_untracked(&live), false);
                    }
                }
            }
        };
        update_stall();
        set_interval(Duration::from_secs(2), update_stall);
    }

    let play_wave = should_play_load_wave(
        live.status.get_untracked(),
        &live.wave_played,
        live.started_at_ms,
        nsh_core::time::unix_ms(),
    );

    // Keep the component root as a plain `Tag::View` so `nsh-core`'s
    // `Core::retag` (which omits `node.shader` when retagging a `View` host
    // into a `Shader`) does not drop the dot-wave shader layer and uniforms.
    let press_focus = composer_focus.clone();
    view()
        .flex_1()
        .min_h(px(0.0))
        .flex_col()
        .on_press(move |_: &PressEvent| {
            shell.focus_column(group);
            press_focus.focus();
            shell.focus_pending.set(false);
        })
        .child(
            dot_wave_backdrop(play_wave)
                .flex_1()
                .min_h(px(0.0))
                .flex_col()
                .p_3()
                .bg(move || Hsla::from(rgb(theme::current().xterm.background)))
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
                                .on_layout({
                                    let tail_state = tail_state.clone();
                                    let seek_gen = seek_gen.clone();
                                    let alive = view_alive.clone();
                                    move |b: &Bounds<Points>| {
                                        let vh = b.size.height.0;
                                        if (viewport_h.get_untracked() - vh).abs() >= 0.5 {
                                            viewport_h.set(vh);
                                        }
                                        let active = matches!(
                                            status_on_viewport.get_untracked(),
                                            AgentStatus::Starting
                                                | AgentStatus::Running
                                                | AgentStatus::Permission
                                        );
                                        let action = tail_state.borrow_mut().on_viewport_layout(
                                            vh,
                                            follow_on_viewport.get(),
                                            active,
                                        );
                                        apply_tail_seek_action(
                                            action,
                                            scroll_ref,
                                            scroll_y,
                                            &tail_state,
                                            &seek_gen,
                                            &alive,
                                        );
                                    }
                                })
                                .on_scroll({
                                    let tail_state = tail_state.clone();
                                    let seek_gen = seek_gen.clone();
                                    let alive = view_alive.clone();
                                    move |ev: &ScrollEvent| {
                                        let y = ev.offset.y.0;
                                        let clamped = y.max(0.0);
                                        if (scroll_y.get_untracked() - clamped).abs() >= 0.5 {
                                            scroll_y.set(clamped);
                                        }
                                        let ch = ev.content_size.height.0;
                                        if ch > 0.5 && (content_h.get_untracked() - ch).abs() >= 0.5 {
                                            content_h.set(ch);
                                        }
                                        let vh = ev.size.height.0;
                                        if vh > 0.5 && (viewport_h.get_untracked() - vh).abs() >= 0.5 {
                                            viewport_h.set(vh);
                                        }
                                        let (next, action) = tail_state.borrow_mut().on_scroll(
                                            y,
                                            ch,
                                            vh,
                                            follow_on_scroll.get(),
                                        );
                                        follow_on_scroll.set(next);
                                        apply_tail_seek_action(
                                            action,
                                            scroll_ref,
                                            scroll_y,
                                            &tail_state,
                                            &seek_gen,
                                            &alive,
                                        );
                                    }
                                })
                                .on_scroll_drag_start({
                                    let tail_state = tail_state.clone();
                                    let seek_gen = seek_gen.clone();
                                    let alive = view_alive.clone();
                                    move |_: &Point<Points>| {
                                        let (next, action) = tail_state
                                            .borrow_mut()
                                            .on_scroll_drag_start(follow_on_drag.get());
                                        follow_on_drag.set(next);
                                        apply_tail_seek_action(
                                            action,
                                            scroll_ref,
                                            scroll_y,
                                            &tail_state,
                                            &seek_gen,
                                            &alive,
                                        );
                                    }
                                })
                                .on_scroll_drag_end({
                                    let tail_state = tail_state.clone();
                                    move |_: &Point<Points>| {
                                        tail_state.borrow_mut().on_scroll_drag_end();
                                    }
                                })
                                .on_scroll_end({
                                    let tail_state = tail_state.clone();
                                    let seek_gen = seek_gen.clone();
                                    let alive = view_alive.clone();
                                    move |offset: &Point<Points>| {
                                        let action = tail_state.borrow_mut().on_scroll_end(offset.y.0);
                                        apply_tail_seek_action(
                                            action,
                                            scroll_ref,
                                            scroll_y,
                                            &tail_state,
                                            &seek_gen,
                                            &alive,
                                        );
                                    }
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
                                        .on_layout({
                                            let tail_state = tail_state.clone();
                                            let seek_gen = seek_gen.clone();
                                            let alive = view_alive.clone();
                                            move |b: &Bounds<Points>| {
                                                let h = b.size.height.0;
                                                if (content_h.get_untracked() - h).abs() >= 0.5 {
                                                    content_h.set(h);
                                                }
                                                let active = matches!(
                                                    status_on_content.get_untracked(),
                                                    AgentStatus::Starting
                                                        | AgentStatus::Running
                                                        | AgentStatus::Permission
                                                );
                                                let action = tail_state.borrow_mut().on_content_layout(
                                                    h,
                                                    follow_on_content.get(),
                                                    active,
                                                );
                                                apply_tail_seek_action(
                                                    action,
                                                    scroll_ref,
                                                    scroll_y,
                                                    &tail_state,
                                                    &seek_gen,
                                                    &alive,
                                                );
                                            }
                                        })
                                        .child(each(
                                            {
                                                let entries = live.entries;
                                                move || entries.get()
                                            },
                                            |e| e.key,
                                            {
                                                let live_entry = live.clone();
                                                move |entry, _| {
                                                    entry_row(
                                                        shell,
                                                        live_entry.clone(),
                                                        entry.get_untracked(),
                                                        user_bounds,
                                                        sticky_prompt,
                                                    )
                                                }
                                            },
                                        ))
                                        .child(chat_spinner(live.status, live.outage)),
                                ),
                        )
                        .child(sticky_prompt_overlay(
                            shell,
                            sticky_prompt,
                            user_bounds,
                            scroll_ref,
                            live.follow_tail.clone(),
                            {
                                let tail_state = tail_state.clone();
                                let seek_gen = seek_gen.clone();
                                let alive = view_alive.clone();
                                Rc::new(move || {
                                    let action = tail_state.borrow_mut().cancel();
                                    apply_tail_seek_action(
                                        action,
                                        scroll_ref,
                                        scroll_y,
                                        &tail_state,
                                        &seek_gen,
                                        &alive,
                                    );
                                })
                            },
                        ))
                        .child(scroll_to_bottom_overlay(
                            show_scroll_down,
                            {
                                let follow = live.follow_tail.clone();
                                let tail_state = tail_state.clone();
                                let seek_gen = seek_gen.clone();
                                let alive = view_alive.clone();
                                Rc::new(move || {
                                    follow.set(true);
                                    let action = tail_state.borrow_mut().start_animate_to_bottom();
                                    apply_tail_seek_action(
                                        action,
                                        scroll_ref,
                                        scroll_y,
                                        &tail_state,
                                        &seek_gen,
                                        &alive,
                                    );
                                })
                            },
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
                        .child(outage_bar(shell, id, live.clone()))
                        .child(error_bar(live.error, live.outage))
                        .child(queued_prompt_bar(shell, id, live.clone()))
                        .child(composer(shell, id, live, composer_focus, should_auto_focus)),
                ),
        )
        .into_element()
}

const TAIL_SLOP: f32 = 24.0;
const SCROLL_DOWN_THRESHOLD: f32 = 4.0;
const SCROLL_DOWN_ARROW_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 5v14"/><path d="m19 12-7 7-7-7"/></svg>"#;

/// Returns whether the chat transcript has remaining scrollable content below
/// the current viewport position.
fn can_scroll_down(scroll_y: f32, content_h: f32, viewport_h: f32) -> bool {
    if viewport_h <= 0.5 || content_h <= 0.5 {
        return false;
    }
    let max_y = (content_h - viewport_h).max(0.0);
    max_y - scroll_y.max(0.0) > SCROLL_DOWN_THRESHOLD
}

/// Computes the target `scroll_y` needed to keep a keyboard-highlighted sent
/// user prompt at `[prompt_y, prompt_y + prompt_h]` comfortably inside the
/// viewport `[scroll_y, scroll_y + viewport_h]`, returning `None` when it is
/// already visible and not hidden behind the sticky prompt overlay.
fn prompt_nav_scroll_target(
    prompt_y: f32,
    prompt_h: f32,
    scroll_y: f32,
    viewport_h: f32,
    hidden_by_sticky: bool,
) -> Option<f32> {
    if viewport_h <= 0.5 {
        return None;
    }
    let pad = 24.0_f32.min(viewport_h * 0.15);
    if hidden_by_sticky || prompt_y < scroll_y + pad {
        return Some((prompt_y - pad).max(0.0));
    }
    if prompt_h > viewport_h - 2.0 * pad {
        let target = (prompt_y - pad).max(0.0);
        return ((target - scroll_y).abs() >= 1.0).then_some(target);
    }
    if prompt_y + prompt_h > scroll_y + viewport_h - pad {
        return Some((prompt_y + prompt_h - viewport_h + pad).max(0.0));
    }
    None
}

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

/// Quiet duration (ms) with no further layout growth or snap re-issues before
/// a `BottomSeek::Snap` concludes that culled content has finished measuring
/// and the transcript has settled at the true bottom.
const BOTTOM_SEEK_SETTLE_MS: u64 = 220;
/// Fallback deadline (ms) for an animated scroll-to-bottom (`nsh`'s native
/// scroll animation is 300ms) in case `on_scroll_end` is delayed or omitted.
const BOTTOM_SEEK_ANIMATE_TIMEOUT_MS: u64 = 450;
/// Safety cap on consecutive snap re-issues for an unchanged `max_y`.
const BOTTOM_SEEK_MAX_REISSUES: u8 = 8;

/// Programmatic scroll-to-bottom mode for an ACP transcript.
///
/// `nsh-core` culls offscreen scroll content and lays out culled text with
/// heuristic size estimates (`cull.rs` / `estimate_text`). A one-shot
/// `scroll_to_end` resolves against that estimated height; once the viewport
/// approaches the bottom, culled nodes mount, measure for real
/// (`measure_for_real`), and grow the transcript downward while `resize_anchor`
/// keeps the top of the viewport pinned — stopping the scroll short of the true
/// bottom. Keeping a seek active until layout settles lets both initial tab
/// switches and down-arrow clicks land all the way at the bottom.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BottomSeek {
    Idle,
    /// Instant snap to bottom (initial mount / tab switch, large jump on prompt
    /// submit, or brief post-arrival settle after an animated seek).
    Snap,
    /// Animated scroll to bottom (down-arrow button click).
    Animate,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScrollCmd {
    None,
    SnapToEnd,
    AnimateToEnd,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct SeekAction {
    cmd: ScrollCmd,
    optimistic_y: Option<f32>,
    arm_settle_ms: Option<u64>,
    cancel_timer: bool,
}

impl SeekAction {
    const fn none() -> Self {
        Self {
            cmd: ScrollCmd::None,
            optimistic_y: None,
            arm_settle_ms: None,
            cancel_timer: false,
        }
    }

    const fn cancel_timer() -> Self {
        Self {
            cmd: ScrollCmd::None,
            optimistic_y: None,
            arm_settle_ms: None,
            cancel_timer: true,
        }
    }

    const fn settle(ms: u64) -> Self {
        Self {
            cmd: ScrollCmd::None,
            optimistic_y: None,
            arm_settle_ms: Some(ms),
            cancel_timer: false,
        }
    }

    const fn snap(max_y: f32) -> Self {
        Self {
            cmd: ScrollCmd::SnapToEnd,
            optimistic_y: Some(max_y),
            arm_settle_ms: Some(BOTTOM_SEEK_SETTLE_MS),
            cancel_timer: false,
        }
    }

    const fn snap_unknown_vh() -> Self {
        Self {
            cmd: ScrollCmd::SnapToEnd,
            optimistic_y: None,
            arm_settle_ms: Some(BOTTOM_SEEK_SETTLE_MS),
            cancel_timer: false,
        }
    }

    const fn snap_no_timer(max_y: f32) -> Self {
        Self {
            cmd: ScrollCmd::SnapToEnd,
            optimistic_y: Some(max_y),
            arm_settle_ms: None,
            cancel_timer: false,
        }
    }

    const fn snap_no_timer_unknown_vh() -> Self {
        Self {
            cmd: ScrollCmd::SnapToEnd,
            optimistic_y: None,
            arm_settle_ms: None,
            cancel_timer: false,
        }
    }

    const fn animate() -> Self {
        Self {
            cmd: ScrollCmd::AnimateToEnd,
            optimistic_y: None,
            arm_settle_ms: Some(BOTTOM_SEEK_ANIMATE_TIMEOUT_MS),
            cancel_timer: false,
        }
    }
}

#[derive(Debug, Clone)]
struct TailSeekState {
    seek: BottomSeek,
    dragging: bool,
    actual_y: f32,
    last_scroll_ch: f32,
    content_h: f32,
    viewport_h: f32,
    last_target_max_y: f32,
    reissues: u8,
}

impl TailSeekState {
    fn new() -> Self {
        Self {
            seek: BottomSeek::Snap,
            dragging: false,
            actual_y: 0.0,
            last_scroll_ch: 0.0,
            content_h: 0.0,
            viewport_h: 0.0,
            last_target_max_y: -1.0,
            reissues: 0,
        }
    }

    fn record_target(&mut self, max_y: f32) {
        if (max_y - self.last_target_max_y).abs() >= 0.5 {
            self.last_target_max_y = max_y;
            self.reissues = 1;
        } else {
            self.reissues = self.reissues.saturating_add(1);
        }
    }

    fn on_viewport_layout(&mut self, vh: f32, follow_tail: bool, _active_status: bool) -> SeekAction {
        let prev_vh = self.viewport_h;
        self.viewport_h = vh;
        if vh <= 0.5 || self.content_h <= 0.5 || self.dragging {
            return SeekAction::none();
        }
        let max_y = (self.content_h - vh).max(0.0);
        let shrank = prev_vh > 0.5 && vh < prev_vh - 0.5;
        match self.seek {
            BottomSeek::Snap => {
                if max_y > 0.5 && (prev_vh <= 0.5 || shrank || max_y - self.actual_y.max(0.0) > 0.5) {
                    if (max_y - self.last_target_max_y).abs() >= 0.5 || self.reissues < BOTTOM_SEEK_MAX_REISSUES {
                        self.record_target(max_y);
                        return SeekAction::snap(max_y);
                    }
                }
                SeekAction::settle(BOTTOM_SEEK_SETTLE_MS)
            }
            BottomSeek::Animate => {
                if shrank && max_y > self.last_target_max_y + 1.0 {
                    self.record_target(max_y);
                    return SeekAction::animate();
                }
                SeekAction::none()
            }
            BottomSeek::Idle => {
                if shrank && follow_tail && max_y > 0.5 {
                    self.seek = BottomSeek::Snap;
                    self.record_target(max_y);
                    return SeekAction::snap(max_y);
                }
                SeekAction::none()
            }
        }
    }

    fn on_content_layout(&mut self, h: f32, follow_tail: bool, active_status: bool) -> SeekAction {
        let prev_h = self.content_h;
        self.content_h = h;
        if self.dragging {
            return SeekAction::none();
        }
        let vh = self.viewport_h;
        let max_y = if vh > 0.5 { (h - vh).max(0.0) } else { 0.0 };
        match self.seek {
            BottomSeek::Snap => {
                if vh <= 0.5 {
                    if prev_h <= 0.5 && h > 0.5 {
                        self.reissues = 0;
                        return SeekAction::snap_unknown_vh();
                    }
                    return SeekAction::settle(BOTTOM_SEEK_SETTLE_MS);
                }
                if max_y > 0.5 && (prev_h <= 0.5 || h > prev_h + 0.5 || max_y - self.actual_y.max(0.0) > 0.5) {
                    if (max_y - self.last_target_max_y).abs() >= 0.5 || self.reissues < BOTTOM_SEEK_MAX_REISSUES {
                        self.record_target(max_y);
                        return SeekAction::snap(max_y);
                    }
                }
                SeekAction::settle(BOTTOM_SEEK_SETTLE_MS)
            }
            BottomSeek::Animate => {
                if vh > 0.5 && max_y > self.last_target_max_y + 4.0 {
                    self.record_target(max_y);
                    return SeekAction::animate();
                }
                SeekAction::none()
            }
            BottomSeek::Idle => {
                if h > prev_h + 0.5 && follow_tail && (prev_h <= 0.5 || active_status) {
                    let large_jump = vh > 0.5 && max_y - self.actual_y.max(0.0) > vh * 0.5;
                    if prev_h <= 0.5 || large_jump {
                        self.seek = BottomSeek::Snap;
                        if vh > 0.5 {
                            self.record_target(max_y);
                            return SeekAction::snap(max_y);
                        }
                        return SeekAction::snap_unknown_vh();
                    }
                    if vh > 0.5 {
                        return SeekAction::snap_no_timer(max_y);
                    }
                    return SeekAction::snap_no_timer_unknown_vh();
                }
                SeekAction::none()
            }
        }
    }

    fn on_scroll(&mut self, y: f32, ch: f32, vh: f32, follow_tail: bool) -> (bool, SeekAction) {
        let clamped = y.max(0.0);
        let prev_y = self.actual_y;
        let prev_ch = self.last_scroll_ch;
        self.actual_y = y;
        self.last_scroll_ch = ch;
        if ch > 0.5 {
            self.content_h = ch;
        }
        if vh > 0.5 {
            self.viewport_h = vh;
        }
        let effective_ch = if ch > 0.5 { ch } else { self.content_h };
        let effective_vh = if vh > 0.5 { vh } else { self.viewport_h };
        let max_y = (effective_ch - effective_vh).max(0.0);

        match self.seek {
            BottomSeek::Idle => (next_follow_tail(follow_tail, y, prev_y, effective_ch, effective_vh), SeekAction::none()),
            BottomSeek::Snap => {
                // Detect a manual upward scroll (e.g. mouse wheel or PageUp)
                // without ScrollDragStart. Require stable content height so
                // `resize_anchor` shifting y upward when an estimated block
                // shrinks does not falsely abort the mount snap.
                let content_stable = prev_ch > 0.5 && (ch - prev_ch).abs() < 0.5;
                if y < prev_y - 0.5 && y < max_y - 1.0 && content_stable {
                    self.seek = BottomSeek::Idle;
                    return (false, SeekAction::cancel_timer());
                }
                if effective_vh > 0.5 && max_y - clamped > 0.5 {
                    let target_grew = max_y > self.last_target_max_y + 0.5;
                    if target_grew || self.reissues < BOTTOM_SEEK_MAX_REISSUES {
                        self.record_target(max_y);
                        return (true, SeekAction::snap(max_y));
                    }
                }
                (true, SeekAction::settle(BOTTOM_SEEK_SETTLE_MS))
            }
            BottomSeek::Animate => {
                let content_stable = prev_ch > 0.5 && (ch - prev_ch).abs() < 0.5;
                if y < prev_y - 0.5 && y < max_y - 1.0 && content_stable {
                    self.seek = BottomSeek::Idle;
                    return (false, SeekAction::cancel_timer());
                }
                if effective_vh > 0.5 && max_y > self.last_target_max_y + 4.0 {
                    self.record_target(max_y);
                    return (true, SeekAction::animate());
                }
                (true, SeekAction::none())
            }
        }
    }

    fn on_scroll_drag_start(&mut self, follow_tail: bool) -> (bool, SeekAction) {
        self.dragging = true;
        let was_seeking = self.seek != BottomSeek::Idle;
        self.seek = BottomSeek::Idle;
        let next = if was_seeking && can_scroll_down(self.actual_y, self.content_h, self.viewport_h) {
            false
        } else {
            follow_tail
        };
        (next, SeekAction::cancel_timer())
    }

    fn on_scroll_drag_end(&mut self) {
        self.dragging = false;
    }

    fn on_scroll_end(&mut self, y: f32) -> SeekAction {
        self.dragging = false;
        self.actual_y = y;
        if self.seek != BottomSeek::Animate {
            return SeekAction::none();
        }
        let clamped = y.max(0.0);
        let max_y = if self.viewport_h > 0.5 {
            (self.content_h - self.viewport_h).max(0.0)
        } else {
            0.0
        };
        if self.viewport_h > 0.5 && max_y - clamped > SCROLL_DOWN_THRESHOLD {
            if (max_y - self.last_target_max_y).abs() >= 0.5 || self.reissues < BOTTOM_SEEK_MAX_REISSUES {
                self.record_target(max_y);
                return SeekAction::animate();
            }
        }
        // Arrived at the current bottom: keep a brief Snap settle window so any
        // newly unculled bottom content that finishes measuring right after
        // landing snaps cleanly to the final bottom.
        self.seek = BottomSeek::Snap;
        self.reissues = 0;
        if self.viewport_h > 0.5 && max_y - clamped > 0.5 {
            self.record_target(max_y);
            return SeekAction::snap(max_y);
        }
        SeekAction::settle(BOTTOM_SEEK_SETTLE_MS)
    }

    fn start_animate_to_bottom(&mut self) -> SeekAction {
        self.dragging = false;
        self.seek = BottomSeek::Animate;
        let max_y = if self.viewport_h > 0.5 {
            (self.content_h - self.viewport_h).max(0.0)
        } else {
            0.0
        };
        self.last_target_max_y = max_y;
        self.reissues = 1;
        SeekAction::animate()
    }

    fn cancel(&mut self) -> SeekAction {
        self.seek = BottomSeek::Idle;
        self.dragging = false;
        SeekAction::cancel_timer()
    }

    fn on_settle_timeout(&mut self) -> SeekAction {
        if self.seek == BottomSeek::Idle || self.dragging {
            return SeekAction::none();
        }
        let max_y = if self.viewport_h > 0.5 {
            (self.content_h - self.viewport_h).max(0.0)
        } else {
            0.0
        };
        let clamped = self.actual_y.max(0.0);
        if self.viewport_h > 0.5 && max_y - clamped > 0.5 {
            let target_grew = max_y > self.last_target_max_y + 0.5;
            if target_grew || self.reissues < BOTTOM_SEEK_MAX_REISSUES {
                self.seek = BottomSeek::Snap;
                self.record_target(max_y);
                return SeekAction::snap(max_y);
            }
        }
        self.seek = BottomSeek::Idle;
        SeekAction::none()
    }
}

fn apply_tail_seek_action(
    action: SeekAction,
    scroll_ref: ElementRef,
    scroll_y: Signal<f32>,
    tail_state: &Rc<RefCell<TailSeekState>>,
    seek_gen: &Rc<Cell<u64>>,
    alive: &Rc<Cell<bool>>,
) {
    if let Some(y) = action.optimistic_y {
        if (scroll_y.get_untracked() - y).abs() >= 0.5 {
            scroll_y.set(y);
        }
    }
    match action.cmd {
        ScrollCmd::None => {}
        ScrollCmd::SnapToEnd => scroll_ref.scroll_to_end(false),
        ScrollCmd::AnimateToEnd => scroll_ref.scroll_to_end(true),
    }
    if action.cancel_timer {
        seek_gen.set(seek_gen.get().wrapping_add(1));
    }
    if let Some(ms) = action.arm_settle_ms {
        let token = seek_gen.get().wrapping_add(1);
        seek_gen.set(token);
        let tail_state = tail_state.clone();
        let seek_gen = seek_gen.clone();
        let alive = alive.clone();
        spawn(async move {
            timer(Duration::from_millis(ms)).await;
            if !alive.get() || seek_gen.get() != token {
                return;
            }
            let next = tail_state.borrow_mut().on_settle_timeout();
            apply_tail_seek_action(next, scroll_ref, scroll_y, &tail_state, &seek_gen, &alive);
        });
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
    on_cancel_seek: Rc<dyn Fn()>,
) -> impl IntoElement {
    let size = move || shell.font_size_tracked();
    dynamic(move || {
        let Some((key, body, attachments)) = sticky.get() else {
            return None;
        };
        let has_text = !body.with(String::is_empty);
        let has_attachments = attachments.with(|list| list.iter().any(Attachment::shows_in_strip));
        if !has_text && !has_attachments {
            return None;
        }
        let follow = follow_tail.clone();
        let cancel_seek = on_cancel_seek.clone();
        let jump_to_prompt = Rc::new(move || {
            follow.set(false);
            cancel_seek();
            if let Some((y, _)) = user_bounds.with_untracked(|m| m.get(&key).copied()) {
                scroll_ref.scroll_to(point(px(0.0), px((y - 16.0).max(0.0))), true);
            }
        });
        let content: AnyElement = if has_text {
            let jump = jump_to_prompt.clone();
            dynamic(move || {
                let t = body.get();
                if t.is_empty() {
                    return None;
                }
                let links = attachments.with(|list| link_tags_from_attachments(list));
                let jump_click = jump.clone();
                let parts = parse_semantic_parts(&t, false);
                let has_blocks = parts.iter().any(|p| matches!(p, ComposerPart::Block { .. }));
                if !has_blocks {
                    return Some(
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
                            .on_press(move || jump_click())
                            .child(paint_tagged_text(&t, size(), Some(size() * 1.65), Some(2), &links, None))
                            .into_element(),
                    );
                }
                let mut col = view()
                    .max_w(px(520.0))
                    .items_end()
                    .gap(px(4.0))
                    .cursor_pointer()
                    .on_press(move || jump_click());
                for part in parts.into_iter().take(2) {
                    match part {
                        ComposerPart::Text(txt) => {
                            let trimmed = txt.trim();
                            if !trimmed.is_empty() {
                                col = col.child(
                                    view()
                                        .max_w(px(520.0))
                                        .rounded(px(RADIUS))
                                        .px(px(14.0))
                                        .py_2()
                                        .bg_linear_to_br()
                                        .gradient_from(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.11))))
                                        .gradient_to(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.03))))
                                        .shadow_lg()
                                        .child(paint_tagged_text(
                                            trimmed,
                                            size(),
                                            Some(size() * 1.65),
                                            Some(1),
                                            &links,
                                            None,
                                        )),
                                );
                            }
                        }
                        ComposerPart::Block { tag, content } => {
                            col = col.child(semantic_text_card(tag, content, size(), Some(1), &links, None).shadow_lg());
                        }
                    }
                }
                Some(col.into_element())
            })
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

/// Floating circular down-arrow button centered horizontally at the bottom of
/// the chat viewport (just above the chat input) whenever there is remaining
/// space to scroll down.
fn scroll_to_bottom_overlay(
    show: Memo<bool>,
    on_press_bottom: Rc<dyn Fn()>,
) -> impl IntoElement {
    when(move || show.get(), move || {
        let on_press_bottom = on_press_bottom.clone();
        view()
            .absolute()
            .bottom(px(8.0))
            .left_0()
            .right_0()
            .items_center()
            .pointer_events(PointerEvents::BoxNone)
            .child(
                view()
                    .w(px(30.0))
                    .h(px(30.0))
                    .rounded_full()
                    .items_center()
                    .justify_center()
                    .bg(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.08))).opacity(0.92))
                    .border_1()
                    .border_color(move || Hsla::from(rgb(theme::current().vars.fg)).opacity(0.16))
                    .shadow_lg()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgba(0xffffff24)))
                    .on_press(move || on_press_bottom())
                    .child(
                        svg(ImageSrc::svg_markup(SCROLL_DOWN_ARROW_SVG))
                            .w(px(15.0))
                            .h(px(15.0))
                            .text_color(rgb(FG)),
                    ),
            )
    })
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

fn semantic_text_card(
    tag: String,
    content: String,
    font_size: f32,
    max_lines: Option<u32>,
    links: &[(String, String)],
    on_open_link: Option<&Rc<dyn Fn(String)>>,
) -> View {
    let mut card = view()
        .max_w(px(520.0))
        .rounded(px(8.0))
        .overflow_hidden()
        .bg(rgb(SEMANTIC_CARD_BG))
        .px(px(12.0))
        .py(px(8.0))
        .gap(px(4.0))
        .child(
            text(tag)
                .font_family(terminals::font_family())
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .number_of_lines(1)
                .text_color(move || Hsla::from(rgb(theme::current().vars.accent))),
        );
    if !content.is_empty() {
        card = card.child(paint_tagged_text(
            &content,
            font_size,
            Some(font_size * 1.55),
            max_lines,
            links,
            on_open_link,
        ));
    }
    card
}

fn render_user_prompt_body(
    body: &str,
    font_size: f32,
    links: &[(String, String)],
    on_open_link: Option<&Rc<dyn Fn(String)>>,
) -> AnyElement {
    let parts = parse_semantic_parts(body, false);
    let has_blocks = parts.iter().any(|p| matches!(p, ComposerPart::Block { .. }));
    if !has_blocks {
        return view()
            .max_w(px(520.0))
            .rounded(px(RADIUS))
            .px(px(14.0))
            .py_2()
            .bg_linear_to_br()
            .gradient_from(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.11))))
            .gradient_to(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.03))))
            .child(paint_tagged_text(body, font_size, Some(font_size * 1.65), None, links, on_open_link))
            .into_element();
    }
    let mut col = view().items_end().gap(px(6.0));
    for part in parts {
        match part {
            ComposerPart::Text(txt) => {
                let trimmed = txt.trim();
                if !trimmed.is_empty() {
                    col = col.child(
                        view()
                            .max_w(px(520.0))
                            .rounded(px(RADIUS))
                            .px(px(14.0))
                            .py_2()
                            .bg_linear_to_br()
                            .gradient_from(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.11))))
                            .gradient_to(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.03))))
                            .child(paint_tagged_text(
                                trimmed,
                                font_size,
                                Some(font_size * 1.65),
                                None,
                                links,
                                on_open_link,
                            )),
                    );
                }
            }
            ComposerPart::Block { tag, content } => {
                col = col.child(semantic_text_card(tag, content, font_size, None, links, on_open_link));
            }
        }
    }
    col.into_element()
}

fn assistant_markdown_view(
    shell: Shell,
    md_cwd: String,
    click_cwd: String,
    streaming: Signal<bool>,
    markdown: impl Fn() -> String + 'static,
) -> AnyElement {
    text_view()
        .w_full()
        .markdown(move || Some(SharedString::from(linkify_files(&markdown(), &md_cwd))))
        .styles(move || markdown_styles())
        .options(move || MarkdownOptions {
            streaming: streaming.get(),
            ..MarkdownOptions::default()
        })
        .selectable(true)
        .code_block_actions(vec![TextViewCodeAction::new("copy").with_label("Copy")])
        .on_link_press(move |ev: &TextViewLinkPressEvent| {
            handle_link_press(shell, &click_cwd, ev.url.as_ref());
        })
        .into_element()
}

/// Mounts a single thread entry once; all streaming/status updates flow
/// directly into leaf text/style signals without tearing down views.
fn entry_row(
    shell: Shell,
    live: LiveAgent,
    entry: ThreadEntry,
    user_bounds: Signal<HashMap<u64, (f32, f32)>>,
    sticky_prompt: Memo<Option<(u64, Signal<String>, Signal<Vec<Attachment>>)>>,
) -> AnyElement {
    let cwd = live.cwd.clone();
    let active_todo = live.active_todo;
    let superseded_todos = live.superseded_todos;
    let prompt_nav = live.prompt_nav;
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
            let is_sel = move || matches!(prompt_nav.get(), Some(PromptNav::Sent { entry_key: k }) if k == entry_key);

            let open_link: Rc<dyn Fn(String)> = Rc::new({
                let cwd = cwd.clone();
                move |url: String| handle_link_press(shell, &cwd, &url)
            });

            let content = view()
                .items_end()
                .gap(px(6.0))
                .child(when(
                    move || !body.with(String::is_empty),
                    move || {
                        let open_link = open_link.clone();
                        dynamic(move || {
                            let t = body.get();
                            if t.is_empty() {
                                return None;
                            }
                            let links = attachments.with(|list| link_tags_from_attachments(list));
                            Some(render_user_prompt_body(&t, size(), &links, Some(&open_link)))
                        })
                    },
                ))
                .child(when(
                    move || attachments.with(|list| list.iter().any(Attachment::shows_in_strip)),
                    move || attachment_strip(attachments, None),
                ));

            let framed = view()
                .items_end()
                .gap(px(4.0))
                .child(
                    view()
                        .items_end()
                        .rounded(px(RADIUS + 3.0))
                        .p(px(2.0))
                        .border_1()
                        .border_color(move || {
                            if is_sel() {
                                Hsla::from(rgb(theme::current().vars.accent)).opacity(0.80)
                            } else {
                                rgba(0x00000000).into()
                            }
                        })
                        .bg(move || {
                            if is_sel() {
                                Hsla::from(rgb(theme::current().vars.accent)).opacity(0.10)
                            } else {
                                rgba(0x00000000).into()
                            }
                        })
                        .child(content),
                )
                .child(when(is_sel, move || {
                    let live_edit = live.clone();
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            text("↑↓ select · Esc")
                                .text_size(px(10.0))
                                .text_color(faint()),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .h(px(20.0))
                                .px_2()
                                .rounded_full()
                                .bg(move || Hsla::from(rgb(theme::current().vars.accent)))
                                .cursor_pointer()
                                .on_press(move || {
                                    live_edit.prompt_nav.set(None);
                                    pull_sent_prompt_to_draft(&live_edit, entry_key);
                                })
                                .child(
                                    text("↵ Edit")
                                        .number_of_lines(1)
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(move || rgb(theme::current().xterm.background)),
                                ),
                        )
                }));

            let bubble = if animate {
                let progress = animated_value(0.0);
                let scale = progress.interpolate(&[0.0, 1.0], &[PROMPT_ENTER_SCALE, 1.0]);
                let offset_y = progress.interpolate(&[0.0, 1.0], &[PROMPT_ENTER_OFFSET_Y, 0.0]);
                let _ = progress.timing(1.0, PROMPT_ENTER_MS, Easing::Bezier(0.16, 1.0, 0.3, 1.0));
                cleanup(move || progress.stop());
                framed
                    .bind_opacity(&progress)
                    .bind_scale(&scale)
                    .bind_translate_y(&offset_y)
            } else {
                framed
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
            let shape = computed(move || {
                body.with(|s| {
                    if !s.contains("</") {
                        return Vec::new();
                    }
                    let parts = parse_semantic_parts(s, true);
                    if !parts.iter().any(|p| matches!(p, ComposerPart::Block { .. })) {
                        return Vec::new();
                    }
                    parts
                        .into_iter()
                        .enumerate()
                        .map(|(idx, p)| match p {
                            ComposerPart::Text(_) => (idx, None),
                            ComposerPart::Block { tag, .. } => (idx, Some(tag)),
                        })
                        .collect::<Vec<_>>()
                })
            });
            let has_blocks = computed(move || !shape.with(Vec::is_empty));
            view()
                .w_full()
                .px_1()
                .py(px(2.0))
                .child(dynamic(move || {
                    if !has_blocks.get() {
                        let md_cwd = cwd.clone();
                        let click_cwd = cwd.clone();
                        return assistant_markdown_view(shell, md_cwd, click_cwd, streaming, move || body.get());
                    }
                    let row_cwd = cwd.clone();
                    view()
                        .w_full()
                        .gap(px(8.0))
                        .child(each(
                            move || shape.get(),
                            |(idx, tag)| (*idx, tag.clone()),
                            move |item, _| {
                                let (idx, tag) = item.get_untracked();
                                let md_cwd = row_cwd.clone();
                                let click_cwd = row_cwd.clone();
                                match tag {
                                    None => assistant_markdown_view(shell, md_cwd, click_cwd, streaming, move || {
                                        body.with(|s| match parse_semantic_parts(s, true).into_iter().nth(idx) {
                                            Some(ComposerPart::Text(t)) => t,
                                            _ => String::new(),
                                        })
                                    }),
                                    Some(tag_name) => {
                                        let md_cwd_body = md_cwd.clone();
                                        let click_cwd_body = click_cwd.clone();
                                        view()
                                            .w_full()
                                            .rounded(px(8.0))
                                            .overflow_hidden()
                                            .bg(rgb(SEMANTIC_CARD_BG))
                                            .px(px(12.0))
                                            .py(px(8.0))
                                            .gap(px(4.0))
                                            .child(
                                                text(tag_name)
                                                    .font_family(terminals::font_family())
                                                    .text_size(px(11.0))
                                                    .font_weight(FontWeight::SEMIBOLD)
                                                    .number_of_lines(1)
                                                    .text_color(move || Hsla::from(rgb(theme::current().vars.accent))),
                                            )
                                            .child(when(
                                                move || {
                                                    body.with(|s| {
                                                        match parse_semantic_parts(s, true).into_iter().nth(idx) {
                                                            Some(ComposerPart::Block { content, .. }) => !content.is_empty(),
                                                            _ => false,
                                                        }
                                                    })
                                                },
                                                move || {
                                                    let md_cwd = md_cwd_body.clone();
                                                    let click_cwd = click_cwd_body.clone();
                                                    assistant_markdown_view(
                                                        shell,
                                                        md_cwd,
                                                        click_cwd,
                                                        streaming,
                                                        move || {
                                                            body.with(|s| {
                                                                match parse_semantic_parts(s, true).into_iter().nth(idx) {
                                                                    Some(ComposerPart::Block { content, .. }) => content,
                                                                    _ => String::new(),
                                                                }
                                                            })
                                                        },
                                                    )
                                                },
                                            ))
                                            .into_element()
                                    }
                                }
                            },
                        ))
                        .into_element()
                }))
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
        EntryKind::ToolGroup(group) => tool_group_row(shell, cwd, group, active_todo, superseded_todos),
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct SubagentSummary {
    /// Human-readable role or job title (e.g. "Codebase Researcher", "Explore auth flow").
    role: String,
    /// Kind/type pill shown next to the role (e.g. "research", "Explore", "workflow", "subagent").
    badge: String,
    /// Optional explicit model override (omits "inherit"/"default").
    model: Option<String>,
    /// Optional workspace/isolation mode (omits "inherit"/"default").
    workspace: Option<String>,
    /// Natural-language brief preview shown in the card body (proportional font).
    brief: Option<String>,
    /// Full prompt/instructions text for the expanded drawer.
    full_prompt: Option<String>,
}

fn collapse_prose_preview(raw: &str, max_chars: usize) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() <= max_chars {
        Some(collapsed)
    } else {
        let mut out: String = collapsed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        Some(out)
    }
}

fn non_default_meta(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("inherit")
        || trimmed.eq_ignore_ascii_case("default")
        || trimmed.eq_ignore_ascii_case("auto")
    {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Extracts structured identity, metadata pills, and natural-language brief for
/// a delegated subagent/workflow card from ACP tool metadata and `rawInput`.
fn describe_subagent(
    name: Option<&str>,
    title: &str,
    raw_input: Option<&serde_json::Value>,
) -> SubagentSummary {
    let raw_obj = raw_input.and_then(serde_json::Value::as_object);
    let (clean_title, _) = clean_job_title(title);
    let is_workflow = name
        .map(|n| n.trim().eq_ignore_ascii_case("run_workflow"))
        .unwrap_or(false)
        || title.trim().to_ascii_lowercase().starts_with("workflow");

    let agent_type = raw_obj
        .and_then(|m| json_str(m, &["subagent_type", "TypeName", "agent_type", "agent", "type"]))
        .and_then(single_line_summary);

    let role_field = raw_obj
        .and_then(|m| json_str(m, &["Role", "role", "description", "toolSummary", "summary", "title", "name"]))
        .and_then(single_line_summary)
        .filter(|s| !is_generic_job_title(s));

    let full_prompt = raw_obj
        .and_then(|m| json_str(m, &["Prompt", "prompt", "task", "instructions", "context"]))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let role = role_field
        .or(clean_title)
        .or_else(|| agent_type.clone())
        .unwrap_or_else(|| if is_workflow { "Workflow".to_owned() } else { "Subagent".to_owned() });

    let badge = match agent_type {
        Some(kind) if !kind.eq_ignore_ascii_case(&role) => kind,
        _ if is_workflow => "workflow".to_owned(),
        _ => "subagent".to_owned(),
    };

    let model = non_default_meta(raw_obj.and_then(|m| json_str(m, &["Model", "model"])));
    let workspace = non_default_meta(raw_obj.and_then(|m| json_str(m, &["Workspace", "workspace", "isolation"])));

    let brief = full_prompt
        .as_deref()
        .and_then(|p| collapse_prose_preview(p, 200))
        .filter(|b| !b.eq_ignore_ascii_case(&role));

    SubagentSummary { role, badge, model, workspace, brief, full_prompt }
}

fn subagent_show_full_brief(summary: &SubagentSummary) -> bool {
    let Some(full) = summary.full_prompt.as_deref() else {
        return false;
    };
    if full.eq_ignore_ascii_case(&summary.role) {
        return false;
    }
    full.contains('\n') || full.chars().count() > 110
}

/// Condenses a subagent's Markdown/prose output into a clean 1-line excerpt for
/// the collapsed card footer, stripping leading Markdown markers and fenced blocks.
fn subagent_output_preview(output: &str) -> Option<String> {
    let mut parts = Vec::new();
    let mut len = 0usize;
    let mut in_fence = false;
    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let stripped = trimmed
            .trim_start_matches(['#', '>', '-', '*', '+'])
            .trim();
        if stripped.is_empty() {
            continue;
        }
        let cleaned = stripped.replace("**", "").replace('`', "");
        let cleaned = cleaned.trim();
        if cleaned.is_empty() {
            continue;
        }
        len += cleaned.chars().count();
        parts.push(cleaned.to_owned());
        if len >= 140 || parts.len() >= 2 {
            break;
        }
    }
    if parts.is_empty() {
        return None;
    }
    collapse_prose_preview(&parts.join(" · "), 140)
}

/// Returns `(primary_hex, secondary_hex, label_hex)` for a subagent card based
/// on its kind badge and role so delegated agents stand apart from flat neutral
/// execution cards and sibling subagents remain visually distinct.
fn subagent_palette(badge: &str, role: &str) -> (u32, u32, u32) {
    let probe = format!("{} {}", badge.trim(), role.trim()).to_ascii_lowercase();
    if probe.contains("research")
        || probe.contains("explore")
        || probe.contains("search")
        || probe.contains("scout")
    {
        (0x38bdf8, 0x6366f1, 0xe0f2fe)
    } else if probe.contains("plan") || probe.contains("architect") || probe.contains("design") {
        (0xa78bfa, 0xd946ef, 0xf3e8ff)
    } else if probe.contains("review")
        || probe.contains("audit")
        || probe.contains("verify")
        || probe.contains("test")
        || probe.contains("qa")
    {
        (0x2dd4bf, 0x10b981, 0xccfbf1)
    } else if probe.contains("debug") || probe.contains("fix") || probe.contains("bug") {
        (0xfb7185, 0xf59e0b, 0xffe4e6)
    } else if probe.contains("workflow") || probe.contains("swarm") || probe.contains("orchestrat") {
        (0x60a5fa, 0x8b5cf6, 0xdbeafe)
    } else {
        (0x818cf8, 0xa855f7, 0xe0e7ff)
    }
}

fn subagent_status_label(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Pending => "Queued",
        ToolStatus::InProgress => "Working",
        ToolStatus::Completed => "Done",
        ToolStatus::Failed => "Failed",
        ToolStatus::Cancelled => "Stopped",
    }
}

/// Circular tinted bot avatar badge with a concentric orbital spinner ring while
/// the subagent is active.
fn subagent_avatar(palette: Memo<(u32, u32, u32)>, status: Signal<ToolStatus>) -> View {
    view()
        .relative()
        .w(px(30.0))
        .h(px(30.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .child(
            view()
                .w(px(26.0))
                .h(px(26.0))
                .rounded_full()
                .items_center()
                .justify_center()
                .border_1()
                .bg_linear_to_br()
                .gradient_from(move || {
                    if status.get() == ToolStatus::Failed {
                        Hsla::from(error_tone()).opacity(0.28)
                    } else {
                        Hsla::from(rgb(palette.get().0)).opacity(0.28)
                    }
                })
                .gradient_to(move || {
                    if status.get() == ToolStatus::Failed {
                        Hsla::from(error_tone()).opacity(0.10)
                    } else {
                        Hsla::from(rgb(palette.get().1)).opacity(0.14)
                    }
                })
                .border_color(move || {
                    if status.get() == ToolStatus::Failed {
                        Hsla::from(error_tone()).opacity(0.55)
                    } else if job_is_running(status.get()) {
                        Hsla::from(rgb(palette.get().0)).opacity(0.18)
                    } else {
                        Hsla::from(rgb(palette.get().0)).opacity(0.42)
                    }
                })
                .child(
                    svg(ImageSrc::svg_markup(ToolIcon::Task.svg()))
                        .w(px(14.0))
                        .h(px(14.0))
                        .text_color(move || {
                            if status.get() == ToolStatus::Failed {
                                Hsla::from(error_tone())
                            } else {
                                Hsla::from(rgb(palette.get().2))
                            }
                        }),
                ),
        )
        .child(when(
            move || job_is_running(status.get()),
            move || {
                if reduce_motion() {
                    return view()
                        .absolute()
                        .inset_0()
                        .rounded_full()
                        .border_2()
                        .border_color(move || Hsla::from(rgb(palette.get().0)).opacity(0.55));
                }
                let angle = animated_value(0.0);
                let spin = Animation::timing(&angle, 360.0, Timing::new(950.0, Easing::Linear)).looped(None);
                let _ = spin.start();
                cleanup(move || spin.stop());
                view()
                    .absolute()
                    .inset_0()
                    .rounded_full()
                    .border_2()
                    .border_color(move || Hsla::from(rgb(palette.get().0)).opacity(0.16))
                    .border_t_color(move || Hsla::from(rgb(palette.get().0)))
                    .bind_rotate(&angle)
            },
        ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TodoStatus {
    Completed,
    InProgress,
    Pending,
    Cancelled,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TodoItem {
    text: String,
    details: Option<String>,
    status: TodoStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TodoPhase {
    title: Option<String>,
    items: Vec<TodoItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TodoSnapshot {
    phases: Vec<TodoPhase>,
    active_phase_index: Option<usize>,
    overall_done: usize,
    overall_total: usize,
    overall_open: usize,
    summary_note: Option<String>,
}

impl TodoSnapshot {
    fn all_complete(&self) -> bool {
        self.overall_total > 0 && self.overall_open == 0
    }

    fn active_item(&self) -> Option<(Option<&str>, &TodoItem)> {
        for phase in &self.phases {
            if let Some(item) = phase.items.iter().find(|i| i.status == TodoStatus::InProgress) {
                return Some((phase.title.as_deref(), item));
            }
        }
        for phase in &self.phases {
            if let Some(item) = phase.items.iter().find(|i| matches!(i.status, TodoStatus::Pending | TodoStatus::Blocked)) {
                return Some((phase.title.as_deref(), item));
            }
        }
        None
    }

    fn active_phase_title(&self) -> Option<&str> {
        self.active_phase_index
            .and_then(|idx| self.phases.get(idx))
            .and_then(|p| p.title.as_deref())
    }

    fn footer_summary(&self) -> String {
        let mut parts = Vec::new();
        parts.push(format!("{} of {} done", self.overall_done, self.overall_total));
        if self.all_complete() {
            parts.push("all complete".to_owned());
        } else {
            parts.push(format!("{} open", self.overall_open));
        }
        let named_phases = self.phases.iter().filter(|p| p.title.is_some()).count();
        if named_phases > 1 {
            if let Some(idx) = self.active_phase_index {
                parts.push(format!("phase {}/{}", idx + 1, self.phases.len()));
            }
        }
        parts.join(" · ")
    }
}

fn parse_todo_status(raw: &str) -> Option<TodoStatus> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "completed" | "done" | "complete" | "checked" | "x" => Some(TodoStatus::Completed),
        "in_progress" | "in-progress" | "in progress" | "active" | "working" | "running" | "started" | "~" | "*"
        | ">" | "→" | "•" | "/" => Some(TodoStatus::InProgress),
        "pending" | "open" | "todo" | "not_started" | "not-started" | "queued" | "waiting" | "" => {
            Some(TodoStatus::Pending)
        }
        "abandoned" | "cancelled" | "canceled" | "skipped" | "dropped" | "-" => Some(TodoStatus::Cancelled),
        "blocked" | "failed" | "gate_failed" | "error" | "!" => Some(TodoStatus::Blocked),
        _ => None,
    }
}

fn strip_todo_bullet(s: &str) -> Option<&str> {
    let trimmed = s.trim_start();
    for prefix in ["- ", "* ", "• "] {
        if let Some(rest) = trimmed.strip_prefix(prefix) {
            return Some(rest.trim_start());
        }
    }
    let digits_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digits_len > 0 {
        let after = &trimmed[digits_len..];
        if let Some(rest) = after.strip_prefix(". ").or_else(|| after.strip_prefix(") ")) {
            return Some(rest.trim_start());
        }
    }
    None
}

fn strip_trailing_status_bracket(s: &str) -> Option<(&str, TodoStatus)> {
    let trimmed = s.trim_end();
    if !trimmed.ends_with(']') {
        return None;
    }
    let open = trimmed.rfind('[')?;
    let inside = &trimmed[open + 1..trimmed.len() - 1];
    let status = parse_todo_status(inside)?;
    let before = trimmed[..open].trim_end();
    if before.is_empty() {
        return None;
    }
    Some((before, status))
}

/// Parses an OMP `Remaining items` line such as:
/// `- Run repo checks (a, b) [pending] (Verify & Push)`
fn parse_remaining_todo_line(line: &str) -> Option<(Option<String>, TodoItem)> {
    let body = strip_todo_bullet(line)?;
    let trimmed = body.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Check for trailing `[status] (Phase Name)` by scanning from the right so
    // parenthetical notes inside the task text are preserved intact.
    if trimmed.ends_with(')') {
        if let Some(open_paren) = trimmed.rfind('(') {
            let phase = trimmed[open_paren + 1..trimmed.len() - 1].trim();
            let before_paren = trimmed[..open_paren].trim_end();
            if !phase.is_empty() {
                if let Some((text, status)) = strip_trailing_status_bracket(before_paren) {
                    return Some((
                        Some(phase.to_owned()),
                        TodoItem { text: text.to_owned(), details: None, status },
                    ));
                }
            }
        }
    }
    if let Some((text, status)) = strip_trailing_status_bracket(trimmed) {
        return Some((None, TodoItem { text: text.to_owned(), details: None, status }));
    }
    None
}

fn strip_trailing_status_paren(s: &str) -> Option<(&str, TodoStatus)> {
    let trimmed = s.trim_end();
    if !trimmed.ends_with(')') {
        return None;
    }
    let open = trimmed.rfind('(')?;
    let inside = trimmed[open + 1..trimmed.len() - 1].trim();
    // Only match explicit multi-character status keywords so normal parenthetical
    // notes like `(Verify & Push)` or `(a)` are never stripped.
    let status = match inside.to_ascii_lowercase().as_str() {
        "completed" | "done" => TodoStatus::Completed,
        "in_progress" | "in-progress" | "in progress" | "active" => TodoStatus::InProgress,
        "pending" | "open" => TodoStatus::Pending,
        "abandoned" | "cancelled" | "canceled" | "skipped" => TodoStatus::Cancelled,
        "blocked" | "failed" | "gate_failed" => TodoStatus::Blocked,
        _ => return None,
    };
    let before = trimmed[..open].trim_end();
    if before.is_empty() {
        return None;
    }
    Some((before, status))
}

fn parse_checkbox_todo_line(line: &str) -> Option<TodoItem> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    // 1. Bullet + bracketed checkbox or status token: `- [X] ...`, `- [~] ...`, `- [in_progress] ...`
    if let Some(rest) = strip_todo_bullet(trimmed) {
        if let Some(after_open) = rest.strip_prefix('[') {
            if let Some(close) = after_open.find(']') {
                let marker = &after_open[..close];
                let after = after_open[close + 1..].trim();
                if !after.is_empty() {
                    if let Some(mut status) = parse_todo_status(marker) {
                        let mut text = after;
                        if let Some((clean, trailing_status)) =
                            strip_trailing_status_bracket(text).or_else(|| strip_trailing_status_paren(text))
                        {
                            if status == TodoStatus::Pending {
                                status = trailing_status;
                            }
                            text = clean;
                        }
                        return Some(TodoItem { text: text.to_owned(), details: None, status });
                    }
                }
            }
        }
        // Bullet + trailing `[status]` without leading checkbox: `- Run tests [in_progress]`
        if let Some((text, status)) = strip_trailing_status_bracket(rest) {
            return Some(TodoItem { text: text.to_owned(), details: None, status });
        }
    }

    // 2. Unicode status glyph at line start: `✓ Task`, `● Task`, `○ Task`, `◐ Task`, `☑ Task`, `☐ Task`
    let unicode_prefixes: &[(&str, TodoStatus)] = &[
        ("✓ ", TodoStatus::Completed),
        ("✔ ", TodoStatus::Completed),
        ("☑ ", TodoStatus::Completed),
        ("✅ ", TodoStatus::Completed),
        ("● ", TodoStatus::InProgress),
        ("◐ ", TodoStatus::InProgress),
        ("◑ ", TodoStatus::InProgress),
        ("▸ ", TodoStatus::InProgress),
        ("→ ", TodoStatus::InProgress),
        ("☐ ", TodoStatus::Pending),
        ("○ ", TodoStatus::Pending),
        ("✗ ", TodoStatus::Cancelled),
        ("✘ ", TodoStatus::Cancelled),
        ("⊘ ", TodoStatus::Cancelled),
    ];
    let probe = strip_todo_bullet(trimmed).unwrap_or(trimmed);
    for &(prefix, status) in unicode_prefixes {
        if let Some(rest) = probe.strip_prefix(prefix) {
            let text = rest.trim();
            if !text.is_empty() {
                return Some(TodoItem { text: text.to_owned(), details: None, status });
            }
        }
    }

    None
}

fn parse_overall_counts(line: &str) -> Option<(usize, usize, usize)> {
    let trimmed = line.trim();
    let rest = trimmed
        .strip_prefix("Overall:")
        .or_else(|| trimmed.strip_prefix("overall:"))?
        .trim();
    let first_tok = rest.split_whitespace().next()?;
    let (done_s, total_s) = first_tok.split_once('/')?;
    let done: usize = done_s.parse().ok()?;
    let total: usize = total_s.trim_end_matches(|c: char| !c.is_ascii_digit()).parse().ok()?;
    let open = rest
        .split(',')
        .nth(1)
        .and_then(|seg| seg.split_whitespace().next())
        .and_then(|n| n.parse::<usize>().ok())
        .unwrap_or_else(|| total.saturating_sub(done));
    Some((done, total, open))
}

fn parse_active_phase_name(line: &str) -> Option<String> {
    let trimmed = line.trim();
    let lower = trimmed.to_ascii_lowercase();
    if !lower.starts_with("active phase") {
        return None;
    }
    let start = trimmed.find('"')? + 1;
    let end = trimmed[start..].find('"')? + start;
    let name = trimmed[start..end].trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn is_todo_metadata_line(trimmed: &str) -> bool {
    let lower = trimmed.to_ascii_lowercase();
    lower.starts_with("remaining items")
        || lower.starts_with("overall:")
        || lower.starts_with("active phase")
        || lower.starts_with("no remaining items")
        || lower.starts_with("summary:")
        || lower.starts_with("status:")
        || lower.starts_with("note:")
        || lower.starts_with("details:")
}

fn parse_phase_heading_line(line: &str) -> Option<String> {
    let trimmed = line.trim();
    if trimmed.is_empty() || strip_todo_bullet(trimmed).is_some() || is_todo_metadata_line(trimmed) {
        return None;
    }
    if trimmed.starts_with('#') {
        let heading = trimmed.trim_start_matches('#').trim().trim_end_matches(':').trim();
        return (!heading.is_empty()).then(|| heading.to_owned());
    }
    if let Some(before_colon) = trimmed.strip_suffix(':') {
        let heading = before_colon.trim();
        if !heading.is_empty() && heading.len() <= 80 && !heading.contains("http://") && !heading.contains("https://") {
            return Some(heading.to_owned());
        }
    }
    None
}

fn normalize_todo_match_key(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

fn finalize_todo_snapshot(
    mut phases: Vec<TodoPhase>,
    active_phase_name: Option<String>,
    overall_override: Option<(usize, usize, usize)>,
    summary_note: Option<String>,
) -> Option<TodoSnapshot> {
    phases.retain(|p| !p.items.is_empty());
    if phases.is_empty() {
        return None;
    }
    let mut parsed_done = 0_usize;
    let mut parsed_open = 0_usize;
    let mut parsed_total = 0_usize;
    for phase in &phases {
        for item in &phase.items {
            parsed_total += 1;
            match item.status {
                TodoStatus::Completed => parsed_done += 1,
                TodoStatus::InProgress | TodoStatus::Pending | TodoStatus::Blocked => parsed_open += 1,
                TodoStatus::Cancelled => {}
            }
        }
    }

    let (overall_done, overall_total, overall_open) = match overall_override {
        Some((d, t, o)) if t >= parsed_total => (d, t, o),
        _ => (parsed_done, parsed_total, parsed_open),
    };

    let active_phase_index = active_phase_name
        .as_deref()
        .and_then(|name| {
            phases.iter().position(|p| {
                p.title.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(name))
            })
        })
        .or_else(|| {
            phases.iter().position(|p| p.items.iter().any(|i| i.status == TodoStatus::InProgress))
        })
        .or_else(|| {
            phases
                .iter()
                .position(|p| p.items.iter().any(|i| matches!(i.status, TodoStatus::Pending | TodoStatus::Blocked)))
        });

    Some(TodoSnapshot {
        phases,
        active_phase_index,
        overall_done,
        overall_total,
        overall_open,
        summary_note,
    })
}

fn parse_todo_text(text: &str) -> Option<TodoSnapshot> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) {
            if let Some(snap) = parse_todo_json(&val) {
                return Some(snap);
            }
        }
    }

    let mut remaining: Vec<(Option<String>, TodoItem)> = Vec::new();
    let mut in_remaining = false;
    let mut overall_override: Option<(usize, usize, usize)> = None;
    let mut active_phase_name: Option<String> = None;
    let mut phases: Vec<TodoPhase> = Vec::new();
    let mut current_phase: Option<usize> = None;

    for raw_line in trimmed.lines() {
        let line = raw_line.trim_end();
        let t = line.trim();
        if t.is_empty() {
            in_remaining = false;
            continue;
        }

        let lower = t.to_ascii_lowercase();
        if lower.starts_with("remaining items") {
            in_remaining = true;
            continue;
        }
        if let Some(counts) = parse_overall_counts(t) {
            in_remaining = false;
            overall_override = Some(counts);
            continue;
        }
        if let Some(name) = parse_active_phase_name(t) {
            in_remaining = false;
            active_phase_name = Some(name);
            continue;
        }

        if in_remaining {
            if let Some(entry) = parse_remaining_todo_line(line) {
                remaining.push(entry);
                continue;
            }
            in_remaining = false;
        }

        if let Some(item) = parse_checkbox_todo_line(line) {
            let idx = match current_phase {
                Some(i) => i,
                None => {
                    phases.push(TodoPhase { title: None, items: Vec::new() });
                    let i = phases.len() - 1;
                    current_phase = Some(i);
                    i
                }
            };
            phases[idx].items.push(item);
            continue;
        }

        if let Some(heading) = parse_phase_heading_line(line) {
            phases.push(TodoPhase { title: Some(heading), items: Vec::new() });
            current_phase = Some(phases.len() - 1);
        }
    }

    let has_phase_items = phases.iter().any(|p| !p.items.is_empty());
    if has_phase_items {
        // Cross-reference `Remaining items` to preserve `[in_progress]` / `[blocked]`
        // status and backfill any truncated trailing phase.
        for (rem_phase, rem_item) in remaining {
            let rem_key = normalize_todo_match_key(&rem_item.text);
            let mut matched = false;
            for phase in &mut phases {
                let phase_ok = rem_phase.as_deref().is_none_or(|rp| {
                    phase.title.as_deref().is_none_or(|pt| pt.eq_ignore_ascii_case(rp))
                });
                if !phase_ok {
                    continue;
                }
                if let Some(existing) = phase
                    .items
                    .iter_mut()
                    .find(|it| normalize_todo_match_key(&it.text) == rem_key)
                {
                    if existing.status == TodoStatus::Pending
                        && matches!(rem_item.status, TodoStatus::InProgress | TodoStatus::Blocked | TodoStatus::Cancelled)
                    {
                        existing.status = rem_item.status;
                    }
                    matched = true;
                    break;
                }
            }
            if !matched {
                if let Some(rp) = rem_phase {
                    if let Some(phase) = phases
                        .iter_mut()
                        .find(|p| p.title.as_deref().is_some_and(|t| t.eq_ignore_ascii_case(&rp)))
                    {
                        phase.items.push(rem_item);
                    }
                }
            }
        }
    } else if !remaining.is_empty() {
        // Only the `Remaining items` block was present; group cleanly by phase.
        phases.clear();
        for (rem_phase, rem_item) in remaining {
            if let Some(existing) = phases.iter_mut().find(|p| match (&p.title, &rem_phase) {
                (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
                (None, None) => true,
                _ => false,
            }) {
                existing.items.push(rem_item);
            } else {
                phases.push(TodoPhase { title: rem_phase, items: vec![rem_item] });
            }
        }
    }

    finalize_todo_snapshot(phases, active_phase_name, overall_override, None)
}

fn parse_todo_item_value(val: &serde_json::Value) -> Option<(Option<String>, TodoItem)> {
    if let Some(s) = val.as_str() {
        let text = s.trim();
        if text.is_empty() {
            return None;
        }
        return Some((None, TodoItem { text: text.to_owned(), details: None, status: TodoStatus::Pending }));
    }
    let map = val.as_object()?;
    let text = json_str(map, &["content", "title", "step", "text", "subject", "name", "activeForm"])?
        .trim()
        .to_owned();
    if text.is_empty() {
        return None;
    }
    let status = json_str(map, &["status", "state"])
        .and_then(parse_todo_status)
        .unwrap_or_else(|| {
            if json_bool(map, &["completed", "done"]) {
                TodoStatus::Completed
            } else {
                TodoStatus::Pending
            }
        });
    let details = json_str(map, &["details", "description", "notes", "note"])
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case(&text))
        .map(str::to_owned);
    let phase = json_str(map, &["phase", "group", "section"]).map(|s| s.trim().to_owned());
    Some((phase, TodoItem { text, details, status }))
}

fn parse_todo_array(arr: &[serde_json::Value]) -> Vec<TodoPhase> {
    let mut phases: Vec<TodoPhase> = Vec::new();
    for entry in arr {
        let Some((phase, item)) = parse_todo_item_value(entry) else {
            continue;
        };
        if let Some(existing) = phases.iter_mut().find(|p| match (&p.title, &phase) {
            (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
            (None, None) => true,
            _ => false,
        }) {
            existing.items.push(item);
        } else {
            phases.push(TodoPhase { title: phase, items: vec![item] });
        }
    }
    phases
}

fn parse_todo_phases_array(arr: &[serde_json::Value]) -> Vec<TodoPhase> {
    let mut phases = Vec::new();
    for entry in arr {
        let Some(map) = entry.as_object() else {
            continue;
        };
        let title = json_str(map, &["name", "title", "label"]).map(|s| s.trim().to_owned());
        let tasks = json_get_ci(map, &["tasks", "items", "todos", "steps"])
            .and_then(serde_json::Value::as_array)
            .map(|list| list.iter().filter_map(parse_todo_item_value).map(|(_, it)| it).collect::<Vec<_>>())
            .unwrap_or_default();
        if !tasks.is_empty() {
            phases.push(TodoPhase { title, items: tasks });
        }
    }
    phases
}

fn parse_todo_json(val: &serde_json::Value) -> Option<TodoSnapshot> {
    if let Some(arr) = val.as_array() {
        return finalize_todo_snapshot(parse_todo_array(arr), None, None, None);
    }
    let map = val.as_object()?;
    let note = json_str(map, &["explanation", "summary"])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some(arr) = json_get_ci(map, &["phases"]).and_then(serde_json::Value::as_array) {
        let phases = parse_todo_phases_array(arr);
        if let Some(snap) = finalize_todo_snapshot(phases, None, None, note.clone()) {
            return Some(snap);
        }
    }

    if let Some(ops) = json_get_ci(map, &["ops"]).and_then(serde_json::Value::as_array) {
        // OMP `todo_write` ops: prefer the latest `replace` op with full phases,
        // otherwise gather any `add_phase` / `add` ops so pending tool calls still preview cleanly.
        for op in ops.iter().rev() {
            if let Some(om) = op.as_object() {
                if let Some(arr) = json_get_ci(om, &["phases"]).and_then(serde_json::Value::as_array) {
                    let phases = parse_todo_phases_array(arr);
                    if let Some(snap) = finalize_todo_snapshot(phases, None, None, note.clone()) {
                        return Some(snap);
                    }
                }
            }
        }
        let mut phases: Vec<TodoPhase> = Vec::new();
        for op in ops {
            let Some(om) = op.as_object() else {
                continue;
            };
            let kind = json_str(om, &["op", "action"]).unwrap_or("").to_ascii_lowercase();
            if kind == "add_phase" {
                let title = json_str(om, &["name", "title"]).map(|s| s.trim().to_owned());
                let tasks = json_get_ci(om, &["tasks", "items"])
                    .and_then(serde_json::Value::as_array)
                    .map(|list| list.iter().filter_map(parse_todo_item_value).map(|(_, it)| it).collect::<Vec<_>>())
                    .unwrap_or_default();
                if !tasks.is_empty() {
                    phases.push(TodoPhase { title, items: tasks });
                }
            } else if kind == "add" {
                if let Some((phase, item)) = parse_todo_item_value(op) {
                    phases.push(TodoPhase { title: phase, items: vec![item] });
                }
            }
        }
        if let Some(snap) = finalize_todo_snapshot(phases, None, None, note.clone()) {
            return Some(snap);
        }
    }

    for key in ["todos", "plan", "steps", "tasks", "items"] {
        if let Some(arr) = json_get_ci(map, &[key]).and_then(serde_json::Value::as_array) {
            let phases = parse_todo_array(arr);
            if let Some(snap) = finalize_todo_snapshot(phases, None, None, note.clone()) {
                return Some(snap);
            }
        }
    }

    None
}

fn parse_todo_snapshot(output: &str, raw_input: Option<&serde_json::Value>) -> Option<TodoSnapshot> {
    parse_todo_text(output).or_else(|| raw_input.and_then(parse_todo_json))
}

fn todo_card_title(name: Option<&str>, title: &str) -> &'static str {
    let probe = name.unwrap_or(title).trim().to_ascii_lowercase();
    if probe.contains("plan") {
        "Plan"
    } else {
        "Todo"
    }
}

fn render_todo_snapshot_body(snap: &TodoSnapshot, compact: bool) -> AnyElement {
    let section_gap = if compact { px(10.0) } else { px(18.0) };
    let list_gap = if compact { px(4.0) } else { px(6.0) };
    let row_py = if compact { px(5.0) } else { px(8.0) };
    let item_size = if compact { px(12.5) } else { px(13.5) };
    let item_lh = if compact { px(18.0) } else { px(20.0) };
    let phase_size = if compact { px(12.5) } else { px(14.0) };
    let phase_lh = if compact { px(18.0) } else { px(20.0) };

    let mut sections = view().w_full().gap(section_gap);
    for phase in &snap.phases {
        let mut section = view().w_full().gap(if compact { px(4.0) } else { px(8.0) });
        let phase_total = phase.items.len();
        let phase_done = phase.items.iter().filter(|i| i.status == TodoStatus::Completed).count();
        let phase_complete = phase_total > 0 && phase_done == phase_total;

        if let Some(title) = phase.title.as_ref() {
            let heading = view()
                .w_full()
                .flex_row()
                .items_baseline()
                .gap_2()
                .px(px(10.0))
                .child(
                    text(title.clone())
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(phase_size)
                        .line_height(phase_lh)
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if phase_complete { muted() } else { rgb(FG) }),
                )
                .child(
                    text(format!("{phase_done}/{phase_total}"))
                        .text_size(px(11.0))
                        .text_color(if phase_complete { success() } else { faint() }),
                );
            section = section.child(heading);
        }

        let mut list = view().w_full().gap(list_gap);
        for item in &phase.items {
            let indicator = match item.status {
                TodoStatus::InProgress => view()
                    .w(px(15.0))
                    .h(px(15.0))
                    .mt(px(1.5))
                    .flex_shrink_0()
                    .rounded_full()
                    .border_1()
                    .items_center()
                    .justify_center()
                    .border_color(move || Hsla::from(rgb(theme::current().vars.accent)))
                    .child(
                        view()
                            .w(px(7.0))
                            .h(px(7.0))
                            .rounded_full()
                            .bg(move || Hsla::from(rgb(theme::current().vars.accent))),
                    ),
                TodoStatus::Completed => view()
                    .w(px(15.0))
                    .h(px(15.0))
                    .mt(px(1.5))
                    .flex_shrink_0()
                    .rounded_full()
                    .border_1()
                    .items_center()
                    .justify_center()
                    .border_color(Hsla::from(success()).opacity(0.65))
                    .bg(Hsla::from(success()).opacity(0.16))
                    .child(
                        text("✓")
                            .text_size(px(9.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(success()),
                    ),
                TodoStatus::Pending => view()
                    .w(px(15.0))
                    .h(px(15.0))
                    .mt(px(1.5))
                    .flex_shrink_0()
                    .rounded_full()
                    .border_1()
                    .items_center()
                    .justify_center()
                    .border_color(rgba(0xffffff33)),
                TodoStatus::Blocked => view()
                    .w(px(15.0))
                    .h(px(15.0))
                    .mt(px(1.5))
                    .flex_shrink_0()
                    .rounded_full()
                    .border_1()
                    .items_center()
                    .justify_center()
                    .border_color(Hsla::from(warning()).opacity(0.75))
                    .bg(Hsla::from(warning()).opacity(0.14))
                    .child(
                        text("!")
                            .text_size(px(9.5))
                            .font_weight(FontWeight::BOLD)
                            .text_color(warning()),
                    ),
                TodoStatus::Cancelled => view()
                    .w(px(15.0))
                    .h(px(15.0))
                    .mt(px(1.5))
                    .flex_shrink_0()
                    .rounded_full()
                    .border_1()
                    .items_center()
                    .justify_center()
                    .border_color(rgba(0xffffff26))
                    .child(text("–").text_size(px(9.5)).text_color(faint())),
            };

            let mut label = text(item.text.clone())
                .text_size(item_size)
                .line_height(item_lh)
                .text_color(match item.status {
                    TodoStatus::InProgress => rgb(FG),
                    TodoStatus::Pending => muted(),
                    TodoStatus::Completed | TodoStatus::Cancelled => faint(),
                    TodoStatus::Blocked => warning(),
                });
            if item.status == TodoStatus::Cancelled {
                label = label.line_through();
            }

            let mut label_col = view().flex_1().min_w(px(0.0)).gap(px(2.0)).child(label);
            if let Some(details) = item.details.as_ref() {
                label_col = label_col.child(
                    text(details.clone())
                        .text_size(if compact { px(11.5) } else { px(12.0) })
                        .line_height(if compact { px(16.0) } else { px(17.0) })
                        .text_color(faint()),
                );
            }

            let row = view()
                .w_full()
                .flex_row()
                .items_start()
                .gap(px(10.0))
                .px(px(10.0))
                .py(row_py)
                .rounded(px(8.0))
                .bg(if item.status == TodoStatus::InProgress {
                    rgba(0xffffff1a)
                } else {
                    rgba(0x00000000)
                })
                .child(indicator)
                .child(label_col);

            list = list.child(row);
        }

        section = section.child(list);
        sections = sections.child(section);
    }

    let mut body = if compact {
        view().w_full().pb(px(6.0)).gap(px(8.0))
    } else {
        view().w_full().p(px(16.0)).gap(px(14.0))
    };
    if let Some(note) = snap.summary_note.as_ref() {
        body = body.child(
            text(note.clone())
                .px(px(10.0))
                .text_size(if compact { px(11.5) } else { px(12.0) })
                .line_height(if compact { px(16.0) } else { px(17.0) })
                .text_color(faint()),
        );
    }
    body = body.child(sections);
    if !compact {
        body = body.child(
            text(snap.footer_summary())
                .px(px(10.0))
                .pt(px(2.0))
                .text_size(px(11.0))
                .text_color(faint()),
        );
    }
    body.into_element()
}

/// Full-width collapsible checklist card for `todo` / `todowrite` / `plan` tool calls,
/// following the understated visual language of [`question_bar`]: translucent dark surface,
/// hairline border, stacked phase sections, circular status indicators, active-row highlight,
/// proportional typography, and a quiet progress footer.
fn tool_todo_card(tool: ToolSignals) -> impl IntoElement {
    let is_expanded = move || tool.expanded.get();
    let toggle = move || tool.expanded.update(|open| *open = !*open);

    let snapshot = computed(move || {
        let out = tool.output.get();
        tool.raw_input.with(|raw| parse_todo_snapshot(&out, raw.as_ref()))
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
        .bg(rgba(0x00000059))
        .border_1()
        .border_color(rgba(0xffffff14))
        // Clickable header row: always visible, summarizes progress and active task when collapsed.
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .px(px(16.0))
                .py(px(12.0))
                .cursor_pointer()
                .hover(|s| s.bg(rgba(0xffffff0a)))
                .on_press(toggle)
                .child(
                    svg(move || ImageSrc::svg_markup(ToolIcon::Todo.svg()))
                        .w(px(16.0))
                        .h(px(16.0))
                        .flex_shrink_0()
                        .text_color(move || {
                            let status = tool.status.get();
                            if status == ToolStatus::Failed {
                                Hsla::from(error_tone())
                            } else if let Some(snap) = snapshot.get() {
                                if snap.all_complete() {
                                    Hsla::from(success())
                                } else if snap.active_item().is_some_and(|(_, it)| it.status == TodoStatus::InProgress)
                                    || job_is_running(status)
                                {
                                    Hsla::from(rgb(theme::current().vars.accent))
                                } else {
                                    Hsla::from(muted())
                                }
                            } else {
                                Hsla::from(muted())
                            }
                        }),
                )
                .child(
                    view().flex_1().min_w(px(0.0)).child(dynamic(move || {
                        let name = tool.name.get();
                        let title = tool.title.get();
                        let heading = todo_card_title(name.as_deref(), &title);
                        let snap = snapshot.get();
                        let expanded = is_expanded();

                        let mut top = view().w_full().flex_row().items_baseline().gap(px(8.0)).child(
                            text(heading)
                                .flex_shrink_0()
                                .text_size(px(13.5))
                                .line_height(px(20.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(FG)),
                        );

                        if !expanded {
                            if let Some(ref s) = snap {
                                if let Some(phase_name) = s.active_phase_title() {
                                    top = top.child(
                                        text(phase_name.to_owned())
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .number_of_lines(1)
                                            .text_size(px(12.0))
                                            .line_height(px(18.0))
                                            .text_color(faint()),
                                    );
                                }
                            }
                        }

                        let mut col = view().w_full().min_w(px(0.0)).gap(px(2.0)).child(top);
                        if !expanded {
                            if let Some(ref s) = snap {
                                if let Some((_, item)) = s.active_item() {
                                    let is_active = item.status == TodoStatus::InProgress;
                                    let mut preview = view().w_full().flex_row().items_center().gap(px(6.0));
                                    if is_active {
                                        preview = preview.child(
                                            view()
                                                .w(px(6.0))
                                                .h(px(6.0))
                                                .flex_shrink_0()
                                                .rounded_full()
                                                .bg(move || Hsla::from(rgb(theme::current().vars.accent))),
                                        );
                                    }
                                    preview = preview.child(
                                        text(item.text.clone())
                                            .flex_1()
                                            .min_w(px(0.0))
                                            .number_of_lines(1)
                                            .text_size(px(12.0))
                                            .line_height(px(17.0))
                                            .text_color(if is_active { muted() } else { faint() }),
                                    );
                                    col = col.child(preview);
                                } else if s.all_complete() {
                                    col = col.child(
                                        text(format!("All {} complete", s.overall_total))
                                            .number_of_lines(1)
                                            .text_size(px(12.0))
                                            .line_height(px(17.0))
                                            .text_color(faint()),
                                    );
                                }
                            } else {
                                let out = tool.output.get();
                                if let Some(first) = single_line_summary(&out) {
                                    col = col.child(
                                        text(first)
                                            .number_of_lines(1)
                                            .text_size(px(12.0))
                                            .line_height(px(17.0))
                                            .text_color(faint()),
                                    );
                                }
                            }
                        }
                        col
                    })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .flex_shrink_0()
                        .child(dynamic(move || {
                            let status = tool.status.get();
                            if status != ToolStatus::Completed {
                                return Some(
                                    chip(
                                        move || SharedString::from(tool_glyph(tool.status.get())),
                                        move || SharedString::from(tool.status.get().label()),
                                        move || tool_tone(tool.status.get()),
                                    )
                                    .into_element(),
                                );
                            }
                            if let Some(snap) = snapshot.get() {
                                let all_done = snap.all_complete();
                                let label = if all_done {
                                    format!("✓ {}/{}", snap.overall_done, snap.overall_total)
                                } else {
                                    format!("{}/{}", snap.overall_done, snap.overall_total)
                                };
                                Some(
                                    view()
                                        .rounded_full()
                                        .px(px(8.0))
                                        .py(px(2.0))
                                        .bg(if all_done {
                                            Hsla::from(success()).opacity(0.16)
                                        } else {
                                            Hsla::from(rgba(0xffffff12))
                                        })
                                        .child(
                                            text(label)
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if all_done { success() } else { muted() }),
                                        )
                                        .into_element(),
                                )
                            } else {
                                Some(
                                    chip(
                                        move || SharedString::from(tool_glyph(tool.status.get())),
                                        move || SharedString::from(tool.status.get().label()),
                                        move || tool_tone(tool.status.get()),
                                    )
                                    .into_element(),
                                )
                            }
                        }))
                        .child(
                            text(move || if is_expanded() { "▾" } else { "▸" })
                                .text_size(px(11.0))
                                .text_color(faint()),
                        ),
                ),
        )
        // Expanded body mirroring `question_bar`: stacked phase sections, 15px status rings,
        // subtle highlight on the active item, proportional typography, and quiet footer.
        .child(when(is_expanded, move || {
            view().w_full().border_t_1().border_color(rgba(0xffffff14)).child(dynamic(move || {
                let Some(snap) = snapshot.get() else {
                    let out = tool.output.get();
                    let body_text = if out.trim().is_empty() {
                        match tool.status.get() {
                            ToolStatus::Pending | ToolStatus::InProgress => "Updating todos…".to_owned(),
                            ToolStatus::Cancelled => "Cancelled".to_owned(),
                            ToolStatus::Completed | ToolStatus::Failed => "No todo items".to_owned(),
                        }
                    } else {
                        out
                    };
                    let is_placeholder = tool.output.with(|s| s.trim().is_empty());
                    return Some(
                        view()
                            .w_full()
                            .p(px(16.0))
                            .child(
                                text(body_text)
                                    .px(px(10.0))
                                    .text_size(px(13.0))
                                    .line_height(px(19.0))
                                    .text_color(if is_placeholder { faint() } else { muted() }),
                            )
                            .into_element(),
                    );
                };

                Some(render_todo_snapshot_body(&snap, false))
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

fn tool_group_row(
    shell: Shell,
    cwd: String,
    group: ToolGroupSignals,
    active_todo: Signal<Option<ToolSignals>>,
    superseded_todos: Signal<HashSet<u64>>,
) -> AnyElement {
    let has_visible = computed(move || {
        let active = active_todo.get();
        group
            .tools
            .with(|list| list.iter().copied().any(|t| !is_todo_hidden_inline(t, active, superseded_todos)))
    });
    when(move || has_visible.get(), move || {
        let item_cwd = cwd.clone();
        let drawer_cwd = cwd.clone();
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
                        move || {
                            let active = active_todo.get();
                            group.tools.with(|list| {
                                list.iter()
                                    .copied()
                                    .filter(|t| !is_todo_hidden_inline(*t, active, superseded_todos))
                                    .collect::<Vec<_>>()
                            })
                        },
                        |t| t.key,
                        move |item, _| tool_item(shell, item_cwd.clone(), item.get_untracked(), group.selected),
                    )),
            )
            .child(dynamic(move || {
                let sel_key = group.selected.get()?;
                let tool = group.tools.with_untracked(|list| list.iter().find(|t| t.key == sel_key).copied())?;
                let ic = tool_icon_of(tool);
                if ic.is_job() || ic.is_todo() {
                    return None;
                }
                Some(tool_detail_drawer(shell, drawer_cwd.clone(), tool, group.selected))
            }))
    })
    .into_element()
}

fn tool_item(shell: Shell, cwd: String, tool: ToolSignals, selected: Signal<Option<u64>>) -> impl IntoElement {
    let icon = computed(move || tool_icon_of(tool));
    dynamic(move || {
        let ic = icon.get();
        if ic.is_subagent() {
            tool_subagent_card(shell, cwd.clone(), tool).into_element()
        } else if ic.is_todo() {
            tool_todo_card(tool).into_element()
        } else if ic.is_job() {
            tool_job_card(tool, selected).into_element()
        } else {
            tool_tile(tool, selected).into_element()
        }
    })
}

/// Dedicated card for delegated subagents and workflows, visually distinct from
/// flat shell/eval execution cards via a tinted gradient surface, 3px left
/// branch rail, circular bot avatar with orbital activity ring, identity/model
/// metadata pills, proportional prose brief, collapsed reply preview, and
/// native Markdown output drawer with clickable file links.
fn tool_subagent_card(shell: Shell, cwd: String, tool: ToolSignals) -> impl IntoElement {
    let is_expanded = move || tool.expanded.get();
    let toggle = move || tool.expanded.update(|open| *open = !*open);

    let summary = computed(move || {
        let name = tool.name.get();
        let title = tool.title.get();
        tool.raw_input.with(|raw| describe_subagent(name.as_deref(), &title, raw.as_ref()))
    });
    let palette = computed(move || {
        let vm = summary.get();
        subagent_palette(&vm.badge, &vm.role)
    });

    let revealed_at = tool.animate_in.get_untracked();
    if revealed_at.is_some() {
        tool.animate_in.set(None);
    }
    let animate = should_animate_tool_tile(revealed_at, nsh_core::time::unix_ms(), reduce_motion());

    let md_cwd = cwd.clone();
    let click_cwd = cwd;

    let card = view()
        .relative()
        .w_full()
        .flex_shrink_0()
        .rounded(px(RADIUS))
        .overflow_hidden()
        .border_1()
        .border_color(move || {
            let status = tool.status.get();
            if status == ToolStatus::Failed {
                Hsla::from(error_tone()).opacity(0.45)
            } else {
                let (primary, _, _) = palette.get();
                let alpha = if job_is_running(status) {
                    0.38
                } else if is_expanded() {
                    0.34
                } else {
                    0.22
                };
                Hsla::from(rgb(primary)).opacity(alpha)
            }
        })
        .bg_linear_to_br()
        .gradient_from(move || {
            let base = theme::current().vars.bg_widget;
            if tool.status.get() == ToolStatus::Failed {
                Hsla::from(rgb(theme::mix(0xf87171, 0.14, base)))
            } else {
                let (primary, _, _) = palette.get();
                let pct = if is_expanded() { 0.15 } else { 0.11 };
                Hsla::from(rgb(theme::mix(primary, pct, base)))
            }
        })
        .gradient_to(move || {
            let base = theme::current().vars.bg_widget;
            if tool.status.get() == ToolStatus::Failed {
                Hsla::from(rgb(theme::mix(0xf87171, 0.05, base)))
            } else {
                let (_, secondary, _) = palette.get();
                let pct = if is_expanded() { 0.06 } else { 0.04 };
                Hsla::from(rgb(theme::mix(secondary, pct, base)))
            }
        })
        // 3px left vertical branch rail signaling a delegated child agent thread.
        .child(
            view()
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .w(px(3.0))
                .bg(move || {
                    let status = tool.status.get();
                    if status == ToolStatus::Failed {
                        Hsla::from(error_tone()).opacity(0.9)
                    } else {
                        let (primary, _, _) = palette.get();
                        let alpha = if job_is_running(status) {
                            0.95
                        } else if status == ToolStatus::Cancelled {
                            0.35
                        } else {
                            0.6
                        };
                        Hsla::from(rgb(primary)).opacity(alpha)
                    }
                }),
        )
        // Main clickable header: circular bot avatar + identity/pills/brief + status/chevron.
        .child(
            view()
                .w_full()
                .flex_row()
                .items_start()
                .gap(px(10.0))
                .pl(px(14.0))
                .pr_3()
                .py(px(11.0))
                .cursor_pointer()
                .hover(|s| s.bg(rgba(0xffffff08)))
                .on_press(toggle)
                .child(subagent_avatar(palette, tool.status))
                .child(
                    view().flex_1().min_w(px(0.0)).child(dynamic(move || {
                        let vm = summary.get();
                        let (primary, _, label_hex) = palette.get();

                        let mut id_row = view()
                            .w_full()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                text(vm.role)
                                    .number_of_lines(1)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(FG)),
                            )
                            .child(
                                view()
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .px(px(7.0))
                                    .py(px(1.5))
                                    .bg(Hsla::from(rgb(primary)).opacity(0.22))
                                    .child(
                                        text(vm.badge)
                                            .uppercase()
                                            .text_size(px(9.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(Hsla::from(rgb(label_hex))),
                                    ),
                            );

                        if let Some(model) = vm.model {
                            id_row = id_row.child(
                                view()
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .bg(rgba(0xffffff12))
                                    .child(
                                        text(model)
                                            .font_family(terminals::font_family())
                                            .text_size(px(9.5))
                                            .text_color(muted()),
                                    ),
                            );
                        }

                        if let Some(workspace) = vm.workspace {
                            id_row = id_row.child(
                                view()
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .bg(rgba(0xffffff12))
                                    .child(
                                        text(workspace)
                                            .font_family(terminals::font_family())
                                            .text_size(px(9.5))
                                            .text_color(faint()),
                                    ),
                            );
                        }

                        let mut col = view().w_full().min_w(px(0.0)).gap(px(4.0)).child(id_row);
                        if let Some(brief) = vm.brief {
                            col = col.child(
                                text(brief)
                                    .w_full()
                                    .number_of_lines(2)
                                    .text_size(px(11.0))
                                    .line_height(px(16.0))
                                    .text_color(muted()),
                            );
                        }
                        col
                    })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .flex_shrink_0()
                        .pt(px(2.0))
                        .child(chip(
                            move || SharedString::from(tool_glyph(tool.status.get())),
                            move || SharedString::from(subagent_status_label(tool.status.get())),
                            move || tool_tone(tool.status.get()),
                        ))
                        .child(
                            text(move || if is_expanded() { "▾" } else { "▸" })
                                .text_size(px(11.0))
                                .text_color(faint()),
                        ),
                ),
        )
        // Collapsed 1-line reply preview strip when the subagent has emitted output.
        .child(dynamic(move || {
            if is_expanded() {
                return None;
            }
            let preview = tool.output.with(|out| subagent_output_preview(out))?;
            let (_, _, label_hex) = palette.get();
            Some(
                view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .border_t_1()
                    .border_color(rgba(0xffffff12))
                    .bg(rgba(0x00000024))
                    .pl(px(14.0))
                    .pr_3()
                    .py(px(7.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgba(0x00000038)))
                    .on_press(toggle)
                    .child(
                        text("↳")
                            .flex_shrink_0()
                            .text_size(px(11.0))
                            .text_color(Hsla::from(rgb(label_hex)).opacity(0.85)),
                    )
                    .child(
                        text(preview)
                            .flex_1()
                            .min_w(px(0.0))
                            .number_of_lines(1)
                            .text_size(px(11.0))
                            .text_color(muted()),
                    )
                    .child(
                        text("Read")
                            .flex_shrink_0()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(faint()),
                    ),
            )
        }))
        // Expanded drawer: optional full BRIEF well + native Markdown RESPONSE.
        .child(when(is_expanded, move || {
            let md_cwd = md_cwd.clone();
            let click_cwd = click_cwd.clone();
            let has_output = computed(move || !tool.output.with(String::is_empty));
            view()
                .w_full()
                .child(dynamic(move || {
                    let vm = summary.get();
                    if !subagent_show_full_brief(&vm) {
                        return None;
                    }
                    let full = vm.full_prompt?;
                    Some(
                        view()
                            .w_full()
                            .border_t_1()
                            .border_color(rgba(0xffffff14))
                            .bg(rgba(0x00000028))
                            .pl(px(14.0))
                            .pr_3()
                            .py_2()
                            .gap(px(4.0))
                            .child(
                                text("BRIEF")
                                    .text_size(px(9.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(faint()),
                            )
                            .child(
                                scroll().max_h(px(130.0)).child(
                                    text(full)
                                        .w_full()
                                        .text_size(px(11.0))
                                        .line_height(px(17.0))
                                        .text_color(muted()),
                                ),
                            ),
                    )
                }))
                .child(dynamic(move || {
                    if !has_output.get() {
                        let empty_label = match tool.status.get() {
                            ToolStatus::Pending => "Waiting for subagent to start…",
                            ToolStatus::InProgress => "Subagent is working…",
                            ToolStatus::Cancelled => "Subagent stopped",
                            ToolStatus::Completed | ToolStatus::Failed => "No response returned",
                        };
                        Some(
                            view()
                                .w_full()
                                .border_t_1()
                                .border_color(rgba(0xffffff14))
                                .pl(px(14.0))
                                .pr_3()
                                .py_2()
                                .child(text(empty_label).italic().text_size(px(11.0)).text_color(faint()))
                                .into_element(),
                        )
                    } else {
                        let link_cwd = md_cwd.clone();
                        let press_cwd = click_cwd.clone();
                        Some(
                            view()
                                .w_full()
                                .border_t_1()
                                .border_color(rgba(0xffffff14))
                                .bg(rgba(0x0000001c))
                                .pl(px(14.0))
                                .pr_3()
                                .py_2()
                                .gap(px(4.0))
                                .child(
                                    text("RESPONSE")
                                        .text_size(px(9.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(faint()),
                                )
                                .child(
                                    scroll().max_h(px(320.0)).child(
                                        text_view()
                                            .w_full()
                                            .markdown(move || {
                                                Some(SharedString::from(linkify_files(&tool.output.get(), &link_cwd)))
                                            })
                                            .styles(move || subagent_markdown_styles(shell))
                                            .options(move || MarkdownOptions {
                                                streaming: job_is_running(tool.status.get()),
                                                ..MarkdownOptions::default()
                                            })
                                            .selectable(true)
                                            .code_block_actions(vec![
                                                TextViewCodeAction::new("copy").with_label("Copy"),
                                            ])
                                            .on_link_press(move |ev: &TextViewLinkPressEvent| {
                                                handle_link_press(shell, &press_cwd, ev.url.as_ref());
                                            }),
                                    ),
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
    DiffWithFields {
        fields: Vec<(String, String)>,
        rows: Vec<DiffRow>,
    },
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

fn extract_raw_input_diffs_with_keys(
    map: &serde_json::Map<String, serde_json::Value>,
) -> (Vec<PermissionDiff>, Vec<&'static str>) {
    let path = json_str(map, &["Path", "file_path", "path", "TargetFile", "target_file", "filename"]).map(str::to_owned);

    const ARRAY_KEYS: &[&str] = &[
        "ReplacementChunks",
        "replacement_chunks",
        "edits",
        "patch",
        "patches",
        "changes",
        "hunks",
    ];
    for &arr_key in ARRAY_KEYS {
        if let Some(chunks) = json_get_ci(map, &[arr_key]).and_then(serde_json::Value::as_array) {
            let mut out = Vec::new();
            for chunk in chunks {
                let Some(obj) = chunk.as_object() else { continue };
                let old_text = json_str_any(
                    obj,
                    &[
                        "TargetContent",
                        "target_content",
                        "Target",
                        "old_string",
                        "old_str",
                        "oldText",
                        "old_text",
                        "old",
                        "before",
                        "search",
                        "find",
                    ],
                )
                .map(str::to_owned);
                let new_text = json_str_any(
                    obj,
                    &[
                        "ReplacementContent",
                        "replacement_content",
                        "Replacement",
                        "new_string",
                        "new_str",
                        "newText",
                        "new_text",
                        "new",
                        "after",
                        "replace",
                        "content",
                        "text",
                    ],
                )
                .map(str::to_owned);
                if let Some(new_text) = new_text {
                    out.push(PermissionDiff { path: path.clone(), old_text, new_text });
                } else if old_text.is_some() {
                    out.push(PermissionDiff { path: path.clone(), old_text, new_text: String::new() });
                }
            }
            if !out.is_empty() {
                return (out, vec![arr_key]);
            }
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
        ("before", "after"),
    ];
    for &(old_k, new_k) in PAIRS {
        let old_text = json_str_any(map, &[old_k]).map(str::to_owned);
        let new_text = json_str_any(map, &[new_k]).map(str::to_owned);
        if old_text.is_some() || new_text.is_some() {
            return (
                vec![PermissionDiff {
                    path,
                    old_text,
                    new_text: new_text.unwrap_or_default(),
                }],
                vec![old_k, new_k],
            );
        }
    }

    (Vec::new(), Vec::new())
}

fn extract_raw_input_diffs(map: &serde_json::Map<String, serde_json::Value>) -> Vec<PermissionDiff> {
    extract_raw_input_diffs_with_keys(map).0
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct ParsedMcpTool {
    server: Option<String>,
    action: String,
    raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ToolApprovalPrompt {
    tool_name: String,
    mcp: Option<ParsedMcpTool>,
    icon: ToolIcon,
    server_badge: Option<String>,
    action_title: String,
    target: Option<String>,
    subtitle: Option<String>,
    badges: Vec<PermissionBadge>,
    meta_fields: Vec<(String, String)>,
    detail_fields: Vec<(String, String)>,
    diff_rows: Vec<DiffRow>,
    fallback_text: Option<String>,
    raw_text: String,
    has_raw_body: bool,
}

impl ToolApprovalPrompt {
    fn has_structured_body(&self) -> bool {
        !self.meta_fields.is_empty()
            || !self.diff_rows.is_empty()
            || !self.detail_fields.is_empty()
            || self.fallback_text.is_some()
    }
}

fn humanize_server_name(raw: &str) -> String {
    let trimmed = raw.trim();
    match trimmed.to_ascii_lowercase().as_str() {
        "github" => return "GitHub".to_owned(),
        "gitlab" => return "GitLab".to_owned(),
        "openai" => return "OpenAI".to_owned(),
        "graphql" => return "GraphQL".to_owned(),
        "postgres" | "postgresql" => return "PostgreSQL".to_owned(),
        "sqlite" => return "SQLite".to_owned(),
        "aws" => return "AWS".to_owned(),
        "gcp" => return "GCP".to_owned(),
        "mcp" => return "MCP".to_owned(),
        _ => {}
    }
    trimmed
        .split(|c: char| c == '_' || c == '-' || c.is_whitespace())
        .filter(|w| !w.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_ascii_uppercase(), chars.as_str().to_ascii_lowercase()),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn strip_mcp_prefix(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case("mcp__") {
        Some(&trimmed[5..])
    } else if trimmed.len() >= 4
        && (trimmed[..4].eq_ignore_ascii_case("mcp_") || trimmed[..4].eq_ignore_ascii_case("mcp:"))
    {
        Some(&trimmed[4..])
    } else {
        None
    }
}

fn parse_mcp_tool_name(raw: &str) -> Option<ParsedMcpTool> {
    let rest = strip_mcp_prefix(raw)?.trim();
    if rest.is_empty() {
        return None;
    }

    let (server_raw, tool_raw) = if let Some((s, t)) = rest.split_once("__") {
        (Some(s), t)
    } else if let Some((s, t)) = rest.split_once(':') {
        (Some(s), t)
    } else if let Some((s, t)) = rest.split_once('/') {
        (Some(s), t)
    } else if let Some((s, t)) = rest.split_once('_') {
        let lower_first = s.to_ascii_lowercase();
        let is_bare_verb = matches!(
            lower_first.as_str(),
            "get" | "list" | "fetch" | "view" | "read" | "search" | "find" | "show" | "check" | "create" | "save"
                | "update" | "delete" | "remove" | "edit" | "write" | "send" | "post" | "run" | "open" | "close"
                | "add" | "set" | "put" | "patch"
        );
        if is_bare_verb || t.is_empty() {
            (None, rest)
        } else {
            (Some(s), t)
        }
    } else {
        (None, rest)
    };

    let clean_tool = if let Some(srv) = server_raw {
        let prefix_us = format!("{}_", srv.to_ascii_lowercase());
        let prefix_dash = format!("{}-", srv.to_ascii_lowercase());
        let tool_lower = tool_raw.to_ascii_lowercase();
        if tool_lower.starts_with(&prefix_us) && tool_raw.len() > prefix_us.len() {
            &tool_raw[prefix_us.len()..]
        } else if tool_lower.starts_with(&prefix_dash) && tool_raw.len() > prefix_dash.len() {
            &tool_raw[prefix_dash.len()..]
        } else {
            tool_raw
        }
    } else {
        tool_raw
    };

    let server = server_raw.map(str::trim).filter(|s| !s.is_empty()).map(humanize_server_name);
    let action = humanize_key(clean_tool);
    if action.is_empty() {
        return None;
    }
    Some(ParsedMcpTool { server, action, raw: raw.trim().to_owned() })
}

fn split_json_prefix(s: &str) -> Option<(&str, &str)> {
    let first = *s.as_bytes().first()?;
    if first != b'{' && first != b'[' {
        return None;
    }
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    for (i, ch) in s.char_indices() {
        if in_string {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_string = false;
            }
            continue;
        }
        match ch {
            '"' => in_string = true,
            '{' | '[' => depth += 1,
            '}' | ']' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let end = i + ch.len_utf8();
                    return Some((&s[..end], s[end..].trim()));
                }
            }
            _ => {}
        }
    }
    None
}

fn escape_relaxed_json_strings(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 32);
    let mut in_string = false;
    let mut escaped = false;
    for ch in s.chars() {
        if in_string {
            if escaped {
                escaped = false;
                out.push(ch);
            } else if ch == '\\' {
                escaped = true;
                out.push(ch);
            } else if ch == '"' {
                in_string = false;
                out.push(ch);
            } else if ch == '\n' {
                out.push_str("\\n");
            } else if ch == '\r' {
                out.push_str("\\r");
            } else if ch == '\t' {
                out.push_str("\\t");
            } else if (ch as u32) < 0x20 {
                let _ = std::fmt::Write::write_fmt(&mut out, format_args!("\\u{:04x}", ch as u32));
            } else {
                out.push(ch);
            }
        } else {
            if ch == '"' {
                in_string = true;
            }
            out.push(ch);
        }
    }
    out
}

/// Parses a leading JSON object/array, tolerating raw unescaped newlines/tabs
/// inside string literals (commonly emitted by CLI-oriented ACP harnesses).
fn parse_relaxed_json_prefix(s: &str) -> Option<(serde_json::Value, String)> {
    let trimmed = s.trim();
    let (json_slice, trailing) = split_json_prefix(trimmed)?;
    let value = serde_json::from_str::<serde_json::Value>(json_slice)
        .or_else(|_| serde_json::from_str::<serde_json::Value>(&escape_relaxed_json_strings(json_slice)))
        .ok()?;
    Some((value, trailing.to_owned()))
}

fn dedent_diff_pair(old: Option<&str>, new: &str) -> (Option<String>, String) {
    let mut min_indent = usize::MAX;
    let inspect = |s: &str, min_indent: &mut usize| {
        for line in split_code_lines(s) {
            if line.trim().is_empty() {
                continue;
            }
            let leading = line.bytes().take_while(|&b| b == b' ' || b == b'\t').count();
            *min_indent = (*min_indent).min(leading);
        }
    };
    if let Some(o) = old {
        inspect(o, &mut min_indent);
    }
    inspect(new, &mut min_indent);

    if min_indent == 0 || min_indent == usize::MAX {
        return (old.map(str::to_owned), new.to_owned());
    }

    let strip_indent = |s: &str| -> String {
        split_code_lines(s)
            .into_iter()
            .map(|line| {
                if line.trim().is_empty() {
                    ""
                } else {
                    let cut = min_indent.min(line.len());
                    &line[cut..]
                }
            })
            .collect::<Vec<_>>()
            .join("\n")
    };

    (old.map(strip_indent), strip_indent(new))
}

fn build_diff_rows_from_diffs(
    diffs: &[PermissionDiff],
    max_rows: usize,
    clean_mcp_ws: bool,
) -> (Vec<DiffRow>, usize, usize) {
    let mut rows = Vec::new();
    let mut total_added = 0usize;
    let mut total_removed = 0usize;

    for (i, d) in diffs.iter().enumerate() {
        if i > 0 && !rows.is_empty() {
            rows.push(DiffRow::Separator("···".to_owned()));
        }
        let (old_owned, new_owned) = if clean_mcp_ws {
            dedent_diff_pair(d.old_text.as_deref(), &d.new_text)
        } else {
            (d.old_text.clone(), d.new_text.clone())
        };
        let (mut hunk, add, rem) = match old_owned.as_deref() {
            Some(old) => build_unified_diff(old, &new_owned),
            None => {
                let added_lines = split_code_lines(&new_owned);
                let count = added_lines.len();
                let list = added_lines.into_iter().map(|l| DiffRow::Added(l.to_owned())).collect();
                (list, count, 0)
            }
        };
        if clean_mcp_ws {
            while matches!(hunk.first(), Some(DiffRow::Context(l)) if l.trim().is_empty()) {
                hunk.remove(0);
            }
            while matches!(hunk.last(), Some(DiffRow::Context(l)) if l.trim().is_empty()) {
                hunk.pop();
            }
        }
        total_added += add;
        total_removed += rem;
        rows.append(&mut hunk);
    }

    if rows.len() > max_rows {
        let extra = rows.len() - max_rows;
        rows.truncate(max_rows);
        rows.push(DiffRow::Separator(format!(
            "… {} more {}",
            extra,
            if extra == 1 { "line" } else { "lines" }
        )));
    }

    (rows, total_added, total_removed)
}

fn extract_mcp_target(
    map: &serde_json::Map<String, serde_json::Value>,
    cwd: &str,
) -> Option<(String, String)> {
    const TARGET_KEYS: &[&str] = &[
        "id",
        "identifier",
        "issue",
        "issue_id",
        "issueId",
        "ticket",
        "key",
        "path",
        "file_path",
        "filePath",
        "filename",
        "noteName",
        "note_name",
        "channel",
        "channel_id",
        "channelId",
        "recipient",
        "to",
        "repo",
        "repository",
        "project",
        "team",
        "initiative",
        "document",
        "release",
        "title",
        "name",
        "subject",
        "url",
        "uri",
        "query",
    ];
    for &key in TARGET_KEYS {
        let Some((actual_key, value)) = map.iter().find(|(k, v)| !v.is_null() && k.eq_ignore_ascii_case(key)) else {
            continue;
        };
        let display = match value {
            serde_json::Value::String(s) => {
                let t = s.trim();
                if t.is_empty() || t.contains('\n') || t.chars().count() > 80 {
                    continue;
                }
                if t.starts_with('/') {
                    shorten_path(t, cwd)
                } else {
                    t.to_owned()
                }
            }
            serde_json::Value::Number(n) => n.to_string(),
            _ => continue,
        };
        return Some((actual_key.clone(), display));
    }
    None
}

fn split_mcp_fields(
    map: &serde_json::Map<String, serde_json::Value>,
    skip_keys: &[String],
    cwd: &str,
) -> (Vec<(String, String)>, Vec<(String, String)>) {
    let mut meta = Vec::new();
    let mut detail = Vec::new();

    for (k, v) in map {
        if skip_keys.iter().any(|skip| skip.eq_ignore_ascii_case(k)) {
            continue;
        }
        let Some(formatted) = format_field_value(v, cwd) else {
            continue;
        };
        let label = humanize_key(k);
        let is_compact = !formatted.contains('\n')
            && formatted.chars().count() <= 64
            && !matches!(v, serde_json::Value::Object(_))
            && !matches!(v, serde_json::Value::Array(arr) if !arr.iter().all(serde_json::Value::is_string));
        if is_compact {
            meta.push((label, formatted));
        } else {
            detail.push((label, formatted));
        }
    }

    (meta, detail)
}

fn strip_ci_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

fn clean_tool_token(raw: &str) -> &str {
    raw.trim()
        .trim_matches(|c| matches!(c, '`' | '"' | '\''))
        .trim_end_matches(|c| matches!(c, '?' | '.' | ':'))
        .trim_matches(|c| matches!(c, '`' | '"' | '\''))
}

fn parse_tool_approval_header(text: &str) -> Option<(String, String)> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (first_line, rest_lines) = match trimmed.split_once('\n') {
        Some((first, rest)) => (first.trim(), rest.trim()),
        None => (trimmed, ""),
    };

    const PREFIXES: &[&str] = &[
        "allow mcp tool:",
        "approve mcp tool:",
        "allow tool:",
        "approve tool:",
        "run tool:",
        "call tool:",
        "execute tool:",
        "use tool:",
    ];

    let mut matched_explicit = false;
    let after_prefix = PREFIXES.iter().find_map(|p| {
        strip_ci_prefix(first_line, p).map(|r| {
            matched_explicit = true;
            r.trim()
        })
    });

    let candidate = if let Some(after) = after_prefix {
        after
    } else if let Some(after) = strip_ci_prefix(first_line, "tool:") {
        let has_arg_body = !rest_lines.is_empty()
            && (rest_lines.starts_with('{')
                || strip_ci_prefix(rest_lines, "arguments:").is_some()
                || strip_ci_prefix(rest_lines, "args:").is_some()
                || strip_ci_prefix(rest_lines, "input:").is_some()
                || strip_ci_prefix(rest_lines, "parameters:").is_some()
                || strip_ci_prefix(rest_lines, "params:").is_some());
        if !has_arg_body {
            return None;
        }
        after.trim()
    } else if strip_mcp_prefix(clean_tool_token(first_line.split_whitespace().next().unwrap_or(""))).is_some()
        && !rest_lines.is_empty()
        && (rest_lines.starts_with('{')
            || strip_ci_prefix(rest_lines, "arguments:").is_some()
            || strip_ci_prefix(rest_lines, "args:").is_some()
            || strip_ci_prefix(rest_lines, "input:").is_some()
            || strip_ci_prefix(rest_lines, "parameters:").is_some()
            || strip_ci_prefix(rest_lines, "params:").is_some())
    {
        first_line
    } else {
        return None;
    };

    if candidate.is_empty() {
        return None;
    }

    let (raw_token, inline_rest) = match candidate.split_once(char::is_whitespace) {
        Some((tok, rem)) => (tok, rem.trim()),
        None => (candidate, ""),
    };
    let tool_name = clean_tool_token(raw_token);
    if tool_name.is_empty()
        || !tool_name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.' | '/'))
    {
        return None;
    }

    // If there's extra prose on the first line that isn't inline JSON / Arguments, don't misparse prose.
    let combined_rest = if inline_rest.is_empty() {
        rest_lines.to_owned()
    } else if inline_rest.starts_with('{')
        || strip_ci_prefix(inline_rest, "arguments:").is_some()
        || strip_ci_prefix(inline_rest, "args:").is_some()
        || strip_ci_prefix(inline_rest, "input:").is_some()
        || strip_ci_prefix(inline_rest, "parameters:").is_some()
        || strip_ci_prefix(inline_rest, "params:").is_some()
    {
        if rest_lines.is_empty() {
            inline_rest.to_owned()
        } else {
            format!("{inline_rest}\n{rest_lines}")
        }
    } else if matched_explicit && rest_lines.is_empty() {
        // E.g. "Allow tool: mcp__linear_save_issue — update MEM-1596?"
        inline_rest.trim_start_matches(['—', '–', '-', ' ']).to_owned()
    } else {
        return None;
    };

    Some((tool_name.to_owned(), combined_rest))
}

fn strip_arguments_label(body: &str) -> (&str, bool) {
    let trimmed = body.trim();
    const LABELS: &[&str] = &["arguments:", "args:", "input:", "parameters:", "params:"];
    for &label in LABELS {
        if let Some(after) = strip_ci_prefix(trimmed, label) {
            return (after.trim(), true);
        }
    }
    (trimmed, false)
}

fn build_tool_approval_prompt(
    tool_name: String,
    args_value: Option<&serde_json::Value>,
    fallback_text: Option<String>,
    trailing_note: Option<String>,
    raw_text: String,
    has_raw_body: bool,
    cwd: &str,
) -> ToolApprovalPrompt {
    const MAX_DIFF_ROWS: usize = 80;

    let mcp = parse_mcp_tool_name(&tool_name);
    let icon = if mcp.is_some() {
        ToolIcon::Mcp
    } else {
        ToolIcon::resolve(Some(&tool_name), None, &tool_name)
    };
    let (server_badge, action_title) = if let Some(ref parsed) = mcp {
        (parsed.server.clone().or_else(|| Some("MCP".to_owned())), parsed.action.clone())
    } else {
        (Some("Tool".to_owned()), humanize_key(&tool_name))
    };

    let mut target = None;
    let mut subtitle = trailing_note.filter(|s| !s.is_empty());
    let mut badges = Vec::new();
    let mut meta_fields = Vec::new();
    let mut detail_fields = Vec::new();
    let mut diff_rows = Vec::new();
    let mut fallback = fallback_text;

    match args_value {
        Some(serde_json::Value::Object(map)) if !map.is_empty() => {
            let mut skip_keys: Vec<String> = Vec::new();

            if let Some(summary) = json_str(map, &["toolSummary", "tool_summary"]) {
                if subtitle.is_none() {
                    subtitle = Some(summary.to_owned());
                }
                skip_keys.push("toolSummary".to_owned());
                skip_keys.push("tool_summary".to_owned());
            }

            if let Some((target_key, target_val)) = extract_mcp_target(map, cwd) {
                target = Some(target_val);
                skip_keys.push(target_key);
            }

            let (diffs, diff_keys) = extract_raw_input_diffs_with_keys(map);
            for k in diff_keys {
                skip_keys.push(k.to_owned());
            }
            if !diffs.is_empty() {
                let (rows, added, removed) = build_diff_rows_from_diffs(&diffs, MAX_DIFF_ROWS, mcp.is_some());
                if added > 0 {
                    badges.push(PermissionBadge { label: format!("+{added}"), tone: PermissionBadgeTone::Added });
                }
                if removed > 0 {
                    badges.push(PermissionBadge { label: format!("-{removed}"), tone: PermissionBadgeTone::Removed });
                }
                diff_rows = rows;
            }

            let (meta, detail) = split_mcp_fields(map, &skip_keys, cwd);
            meta_fields = meta;
            detail_fields = detail;
            fallback = None;
        }
        Some(serde_json::Value::Object(_)) => {
            // Empty `{}` arguments object: no noisy body needed.
            fallback = None;
        }
        Some(other) => {
            if let Some(formatted) = format_field_value(other, cwd) {
                fallback = Some(formatted);
            }
        }
        None => {}
    }

    ToolApprovalPrompt {
        tool_name,
        mcp,
        icon,
        server_badge,
        action_title,
        target,
        subtitle,
        badges,
        meta_fields,
        detail_fields,
        diff_rows,
        fallback_text: fallback,
        raw_text,
        has_raw_body,
    }
}

fn parse_tool_approval_prompt(text: &str, cwd: &str) -> Option<ToolApprovalPrompt> {
    let (tool_name, rest) = parse_tool_approval_header(text)?;
    let (after_label, had_label) = strip_arguments_label(&rest);
    let has_raw_body = !rest.is_empty();

    let (args_value, fallback_text, trailing_note) = if after_label.is_empty() {
        (None, None, None)
    } else if let Some((val, trailing)) = parse_relaxed_json_prefix(after_label) {
        let note = (!trailing.is_empty()).then_some(trailing);
        (Some(val), None, note)
    } else if had_label || after_label.starts_with('{') || after_label.starts_with('[') {
        (None, Some(truncate_preview_text(after_label, 24, 1600)), None)
    } else {
        (None, None, Some(after_label.to_owned()))
    };

    Some(build_tool_approval_prompt(
        tool_name,
        args_value.as_ref(),
        fallback_text,
        trailing_note,
        text.trim().to_owned(),
        has_raw_body,
        cwd,
    ))
}

fn extract_question_tool_approval(prompt: &QuestionPrompt, cwd: &str) -> Option<(ToolApprovalPrompt, bool)> {
    if let Some(msg) = prompt.message.as_deref() {
        if let Some(parsed) = parse_tool_approval_prompt(msg, cwd) {
            return Some((parsed, false));
        }
    }
    if prompt.questions.len() == 1 {
        if let Some(parsed) = parse_tool_approval_prompt(&prompt.questions[0].prompt, cwd) {
            return Some((parsed, true));
        }
    }
    None
}

/// Converts a raw ACP `PermissionRequest` into a clear, human-readable summary
/// with structured diffs, command blocks, relative file paths, and badges.
fn describe_permission(req: &PermissionRequest, cwd: &str) -> PermissionView {
    const MAX_DIFF_ROWS: usize = 80;
    const MAX_PREVIEW_LINES: usize = 60;

    let raw_obj = req.raw_input.as_ref().and_then(serde_json::Value::as_object);
    let mut icon = ToolIcon::resolve(req.name.as_deref(), req.kind.as_deref(), &req.title);

    // 0a. Fallback for harnesses that embed `"Allow tool: <name>\nArguments:\n{...}"` in detail/title.
    if req.raw_input.is_none() && req.diffs.is_empty() {
        let parsed = req
            .detail
            .as_deref()
            .and_then(|d| parse_tool_approval_prompt(d, cwd))
            .or_else(|| parse_tool_approval_prompt(&req.title, cwd));
        if let Some(approval) = parsed {
            let action_label = if approval.mcp.is_some() {
                "MCP tool".to_owned()
            } else {
                "Approval needed".to_owned()
            };
            let mut parts = Vec::new();
            if let Some(ref m) = approval.mcp {
                if let Some(ref srv) = m.server {
                    parts.push(srv.clone());
                }
                parts.push(m.action.clone());
            } else {
                parts.push(approval.action_title.clone());
            }
            if let Some(ref t) = approval.target {
                parts.push(t.clone());
            }
            let target = (!parts.is_empty()).then(|| parts.join(" · "));

            let mut fields = approval.meta_fields;
            fields.extend(approval.detail_fields);
            let body = if !approval.diff_rows.is_empty() {
                if fields.is_empty() {
                    PermissionBody::Diff(approval.diff_rows)
                } else {
                    PermissionBody::DiffWithFields { fields, rows: approval.diff_rows }
                }
            } else if !fields.is_empty() {
                PermissionBody::Fields(fields)
            } else if let Some(fallback) = approval.fallback_text {
                PermissionBody::Text(fallback)
            } else {
                PermissionBody::None
            };

            return PermissionView {
                icon: approval.icon,
                action_label,
                target,
                file_link: None,
                badges: approval.badges,
                body,
            };
        }
    }

    // 0b. MCP tools: keep MCP identity (never mislabel as local file edit or web search),
    // humanize `<server> · <action>`, and render `patch`/`edits` arguments as unified diffs.
    let parsed_mcp = req
        .name
        .as_deref()
        .and_then(parse_mcp_tool_name)
        .or_else(|| parse_mcp_tool_name(&req.title));
    if icon == ToolIcon::Mcp || parsed_mcp.is_some() {
        icon = ToolIcon::Mcp;
        let base_label = match parsed_mcp.as_ref() {
            Some(m) => match m.server.as_deref() {
                Some(srv) => format!("{srv} · {}", m.action),
                None => m.action.clone(),
            },
            None => {
                let t = req.title.trim();
                if t.is_empty() || t == "Permission requested" {
                    req.name.as_deref().map(humanize_key).unwrap_or_default()
                } else {
                    t.to_owned()
                }
            }
        };

        let (diffs, diff_keys) = if !req.diffs.is_empty() {
            (req.diffs.clone(), Vec::new())
        } else if let Some(map) = raw_obj {
            extract_raw_input_diffs_with_keys(map)
        } else {
            (Vec::new(), Vec::new())
        };

        if !diffs.is_empty() {
            let (rows, total_added, total_removed) = build_diff_rows_from_diffs(&diffs, MAX_DIFF_ROWS, true);
            let mut badges = Vec::new();
            if total_added > 0 {
                badges.push(PermissionBadge { label: format!("+{total_added}"), tone: PermissionBadgeTone::Added });
            }
            if total_removed > 0 {
                badges.push(PermissionBadge { label: format!("-{total_removed}"), tone: PermissionBadgeTone::Removed });
            }

            let mut skip_keys: Vec<String> = diff_keys.into_iter().map(str::to_owned).collect();
            let promoted_target = raw_obj.and_then(|map| extract_mcp_target(map, cwd));
            let target = match promoted_target {
                Some((key, val)) => {
                    skip_keys.push(key);
                    if base_label.is_empty() {
                        Some(val)
                    } else {
                        Some(format!("{base_label} · {val}"))
                    }
                }
                None => (!base_label.is_empty()).then_some(base_label),
            };

            let extra_fields: Vec<(String, String)> = raw_obj
                .map(|map| {
                    let (mut meta, detail) = split_mcp_fields(map, &skip_keys, cwd);
                    meta.extend(detail);
                    meta
                })
                .unwrap_or_default();

            let body = if rows.is_empty() {
                if extra_fields.is_empty() {
                    PermissionBody::None
                } else {
                    PermissionBody::Fields(extra_fields)
                }
            } else if extra_fields.is_empty() {
                PermissionBody::Diff(rows)
            } else {
                PermissionBody::DiffWithFields { fields: extra_fields, rows }
            };

            return PermissionView {
                icon,
                action_label: "MCP tool".to_owned(),
                target,
                file_link: None,
                badges,
                body,
            };
        }

        let body = match req.raw_input.as_ref() {
            Some(serde_json::Value::Object(map)) => {
                let mut pairs = Vec::new();
                for (k, v) in map {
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

        return PermissionView {
            icon,
            action_label: "MCP tool".to_owned(),
            target: (!base_label.is_empty()).then_some(base_label),
            file_link: None,
            badges: Vec::new(),
            body,
        };
    }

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

        let (rows, total_added, total_removed) = build_diff_rows_from_diffs(&diffs, MAX_DIFF_ROWS, false);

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

fn render_diff_rows(rows: &[DiffRow]) -> impl IntoElement {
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
                    text(msg.clone())
                        .font_family(terminals::font_family())
                        .text_size(px(10.0))
                        .text_color(faint()),
                ),
            ),
        };
    }
    list
}

fn render_tool_approval_panel(approval: ToolApprovalPrompt) -> impl IntoElement {
    let show_raw = signal(false);
    let icon = approval.icon;
    let has_structured = approval.has_structured_body();
    let has_raw_body = approval.has_raw_body;

    let mut top_row = view()
        .w_full()
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            svg(ImageSrc::svg_markup(icon.svg()))
                .w(px(14.0))
                .h(px(14.0))
                .flex_shrink_0()
                .text_color(move || Hsla::from(rgb(icon.color(&theme::current().vars)))),
        );

    if let Some(badge) = approval.server_badge.clone() {
        top_row = top_row.child(
            view()
                .rounded_full()
                .px_2()
                .py(px(1.5))
                .bg(rgba(0xffffff12))
                .flex_shrink_0()
                .child(
                    text(badge)
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || Hsla::from(rgb(icon.color(&theme::current().vars)))),
                ),
        );
    }

    top_row = top_row.child(
        text(approval.action_title.clone())
            .text_size(px(13.0))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(FG))
            .flex_shrink_0(),
    );

    if let Some(target) = approval.target.clone() {
        top_row = top_row.child(
            view()
                .min_w(px(0.0))
                .rounded(px(5.0))
                .px(px(6.0))
                .py(px(1.5))
                .bg(rgba(0xffffff0f))
                .child(
                    text(target)
                        .number_of_lines(1)
                        .font_family(terminals::font_family())
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(FG)),
                ),
        );
    }

    top_row = top_row.child(view().flex_1().min_w(px(4.0)));

    if !approval.badges.is_empty() {
        let mut badge_row = view().flex_row().items_center().gap_1().flex_shrink_0();
        for badge in &approval.badges {
            badge_row = match badge.tone {
                PermissionBadgeTone::Added => badge_row.child(
                    text(badge.label.clone())
                        .font_family(terminals::font_family())
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(success()),
                ),
                PermissionBadgeTone::Removed => badge_row.child(
                    text(badge.label.clone())
                        .font_family(terminals::font_family())
                        .text_size(px(10.5))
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
                            text(badge.label.clone())
                                .text_size(px(10.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(error_tone()),
                        ),
                ),
                PermissionBadgeTone::Muted => badge_row.child(
                    text(badge.label.clone())
                        .font_family(terminals::font_family())
                        .text_size(px(10.5))
                        .text_color(faint()),
                ),
            };
        }
        top_row = top_row.child(badge_row);
    }

    if has_raw_body {
        top_row = top_row.child(
            view()
                .rounded(px(5.0))
                .px(px(6.0))
                .py(px(2.0))
                .bg(rgba(0xffffff0a))
                .flex_shrink_0()
                .cursor_pointer()
                .hover(|s| s.bg(rgba(0xffffff1a)))
                .on_press(move || show_raw.update(|v| *v = !*v))
                .child(
                    text(move || if show_raw.get() { "Formatted" } else { "Raw" })
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(faint()),
                ),
        );
    }

    let mut header = view().w_full().px(px(14.0)).py(px(11.0)).gap(px(5.0)).child(top_row);
    if let Some(sub) = approval.subtitle.clone() {
        header = header.child(
            text(sub)
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(muted()),
        );
    }

    let meta_fields = approval.meta_fields;
    let diff_rows = approval.diff_rows;
    let detail_fields = approval.detail_fields;
    let fallback_text = approval.fallback_text;
    let raw_text = approval.raw_text;

    view()
        .w_full()
        .child(header)
        .child(dynamic(move || {
            let raw_mode = show_raw.get();
            if !raw_mode && !has_structured {
                return None;
            }

            let content = if raw_mode {
                view().w_full().px(px(14.0)).py(px(10.0)).child(
                    text(raw_text.clone())
                        .font_family(terminals::font_family())
                        .text_size(px(11.0))
                        .line_height(px(17.0))
                        .text_color(muted()),
                )
            } else {
                let mut col = view().w_full();
                let has_diff = !diff_rows.is_empty();
                let has_details = !detail_fields.is_empty();

                if !meta_fields.is_empty() {
                    let mut meta_row = view()
                        .w_full()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(12.0))
                        .px(px(14.0))
                        .py(px(8.0));
                    for (k, v) in &meta_fields {
                        meta_row = meta_row.child(
                            view()
                                .flex_row()
                                .items_baseline()
                                .gap(px(5.0))
                                .child(
                                    text(k.clone())
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(faint()),
                                )
                                .child(
                                    text(v.clone())
                                        .font_family(terminals::font_family())
                                        .text_size(px(11.5))
                                        .text_color(rgb(FG)),
                                ),
                        );
                    }
                    if has_diff || has_details || fallback_text.is_some() {
                        meta_row = meta_row.border_b_1().border_color(rgba(0xffffff0d));
                    }
                    col = col.child(meta_row);
                }

                if has_diff {
                    let mut diff_box = view().w_full().child(render_diff_rows(&diff_rows));
                    if has_details || fallback_text.is_some() {
                        diff_box = diff_box.border_b_1().border_color(rgba(0xffffff0d));
                    }
                    col = col.child(diff_box);
                }

                if has_details {
                    let mut fields_col = view().w_full().px(px(14.0)).py(px(9.0)).gap(px(8.0));
                    for (k, v) in &detail_fields {
                        let looks_structured = v.starts_with('{') || v.starts_with('[');
                        let val_el = if looks_structured {
                            text(v.clone())
                                .font_family(terminals::font_family())
                                .text_size(px(11.0))
                                .line_height(px(17.0))
                                .text_color(muted())
                        } else {
                            text(v.clone())
                                .text_size(px(12.0))
                                .line_height(px(18.0))
                                .text_color(muted())
                        };
                        fields_col = fields_col.child(
                            view()
                                .w_full()
                                .gap(px(2.0))
                                .child(
                                    text(k.clone())
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(faint()),
                                )
                                .child(val_el),
                        );
                    }
                    col = col.child(fields_col);
                }

                if let Some(ref fallback) = fallback_text {
                    col = col.child(
                        view().w_full().px(px(14.0)).py(px(9.0)).child(
                            text(fallback.clone())
                                .font_family(terminals::font_family())
                                .text_size(px(11.0))
                                .line_height(px(17.0))
                                .text_color(muted()),
                        ),
                    );
                }

                col
            };

            Some(
                scroll()
                    .max_h(px(220.0))
                    .border_t_1()
                    .border_color(rgba(0xffffff12))
                    .child(content),
            )
        }))
}

/// Permission card matching `palette/cards.rs::choice_card`, with structured
/// action headers, unified diffs, command blocks, and clickable file paths.
fn permission_bar(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let perm = live.permission;
    let queue_len = live.permission_queue_len;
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
            .child(dynamic(move || {
                let total = queue_len.get();
                (total > 1).then(|| {
                    view()
                        .rounded_full()
                        .px_2()
                        .py(px(1.0))
                        .bg(rgba(0xf59e0b26))
                        .flex_shrink_0()
                        .child(
                            text(format!("1 / {total}"))
                                .font_family(terminals::font_family())
                                .text_size(px(10.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(warning()),
                        )
                })
            }))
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
                card = card.child(
                    scroll()
                        .max_h(px(220.0))
                        .border_t_1()
                        .border_color(line())
                        .child(render_diff_rows(&rows)),
                );
            }
            PermissionBody::DiffWithFields { fields, rows } => {
                let mut col = view().w_full();
                if !fields.is_empty() {
                    let mut meta_row = view()
                        .w_full()
                        .flex_row()
                        .flex_wrap()
                        .gap(px(12.0))
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(line());
                    for (k, v) in fields {
                        meta_row = meta_row.child(
                            view()
                                .flex_row()
                                .items_baseline()
                                .gap(px(5.0))
                                .child(text(k).text_size(px(10.0)).font_weight(FontWeight::MEDIUM).text_color(faint()))
                                .child(
                                    text(v)
                                        .font_family(terminals::font_family())
                                        .text_size(px(11.0))
                                        .text_color(muted()),
                                ),
                        );
                    }
                    col = col.child(meta_row);
                }
                col = col.child(render_diff_rows(&rows));
                card = card.child(
                    scroll()
                        .max_h(px(240.0))
                        .border_t_1()
                        .border_color(line())
                        .child(col),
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
/// Tool-approval elicitations (e.g. `Allow tool: mcp__...`) are formatted with a
/// structured header, compact unified diff / fields preview, and pinned options.
fn question_bar(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let question = live.question;
    let cwd = live.cwd.clone();
    let prompt_key = computed(move || question.with(|q| q.as_ref().map(|p| p.key)));
    dynamic(move || {
        let _key = prompt_key.get()?;
        let initial = question.get_untracked()?;
        let has_multi = initial.has_multi_select();
        let submit_idx = initial.option_row_count();
        let tool_approval = extract_question_tool_approval(&initial, &cwd);
        let suppress_message = matches!(tool_approval, Some((_, false)));
        let suppress_first_prompt = matches!(tool_approval, Some((_, true)));

        let mut sections = view().w_full().gap(px(18.0));
        let mut flat = 0_usize;

        if !suppress_message {
            if let Some(msg) = initial.message.as_ref().filter(|m| !m.is_empty()) {
                sections = sections.child(
                    view().w_full().px(px(10.0)).child(
                        text(msg.clone())
                            .text_size(px(13.0))
                            .line_height(px(19.0))
                            .text_color(muted()),
                    ),
                );
            }
        }

        for (q_idx, item) in initial.questions.iter().enumerate() {
            let mut section = view().w_full().gap(px(8.0));
            let show_prompt = !item.prompt.is_empty() && !(q_idx == 0 && suppress_first_prompt);
            if show_prompt || item.description.is_some() {
                let mut header = view().w_full().px(px(10.0)).gap(px(3.0));
                if show_prompt {
                    let mut heading = view().w_full().flex_row().items_baseline().gap_2();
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
                    header = header.child(heading);
                }
                if let Some(desc) = item.description.as_ref().filter(|d| !d.is_empty()) {
                    header = header.child(
                        text(desc.clone())
                            .text_size(px(12.0))
                            .line_height(px(17.0))
                            .text_color(faint()),
                    );
                }
                section = section.child(header);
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

        let card = view()
            .w_full()
            .rounded(px(RADIUS))
            .overflow_hidden()
            .bg(rgba(0x00000059))
            .border_1()
            .border_color(rgba(0xffffff14));

        if let Some((approval, _)) = tool_approval {
            Some(
                card.child(render_tool_approval_panel(approval)).child(
                    scroll()
                        .max_h(px(220.0))
                        .border_t_1()
                        .border_color(rgba(0xffffff12))
                        .child(
                            view()
                                .w_full()
                                .px(px(10.0))
                                .py(px(10.0))
                                .gap(px(10.0))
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
        } else {
            Some(
                card.child(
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
        }
    })
}

fn outage_action_button(label: impl Into<SharedString>, tone: Rgba, on_press: impl Fn() + 'static) -> View {
    view()
        .flex_row()
        .items_center()
        .rounded_full()
        .px(px(8.0))
        .py(px(3.0))
        .bg(rgba(0xffffff1a))
        .hover(|s| s.bg(rgba(0xffffff2e)))
        .cursor_pointer()
        .on_press(on_press)
        .child(
            text(label.into())
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(tone),
        )
}

/// Surfaces active provider outages, overload/retry signals, and unresponsive
/// model stalls right above the ACP composer with direct recovery actions.
fn outage_bar(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let monitor = outage::maybe_monitor();
    dynamic(move || {
        let status = live.status.get();
        let provider = tab_provider(&live);
        let (provider_state, fallback_incident, checking) = match monitor {
            Some(m) => match provider {
                Some(p) => (m.state_of(p), None, m.is_checking(Some(p))),
                None => {
                    let fallback = m.active_incidents().into_iter().next();
                    (ProviderCheckState::Unknown, fallback, m.is_checking(None))
                }
            },
            None => (ProviderCheckState::Unknown, None, false),
        };
        let session_notice = live.outage.session_notice.get();
        let unresponsive_secs = live.outage.unresponsive_secs.get();
        let dismissed = live.outage.dismissed_key.get();

        let banner = resolve_outage_banner(
            status,
            provider,
            &provider_state,
            fallback_incident.as_ref(),
            session_notice.as_ref(),
            unresponsive_secs,
            checking,
            dismissed.as_deref(),
        )?;

        let (bg_color, accent_color) = match banner.severity {
            OutageSeverity::Major => (mix(0xf87171, 0x27272a, 0.24), error_tone()),
            OutageSeverity::Degraded => (mix(0xf59e0b, 0x27272a, 0.22), warning()),
        };

        let mut actions = view().flex_row().items_center().gap_1().flex_shrink_0();
        if banner.can_stop {
            let stop_live = live.clone();
            actions = actions.child(outage_action_button("Stop", rgb(FG), move || {
                cancel_turn(shell, id, &stop_live);
            }));
        }
        if banner.can_reload {
            let reload_live = live.clone();
            actions = actions.child(outage_action_button("Reload", rgb(FG), move || {
                reload_session(shell, id, &reload_live, None);
            }));
        }
        if let Some(url) = banner.status_url.clone() {
            actions = actions.child(outage_action_button("Status ↗", accent_color, move || {
                let _ = open_url(url.clone());
            }));
        }
        let refresh_provider = banner.refresh_provider;
        let refresh_label = if banner.checking { "Checking…" } else { "↻" };
        actions = actions.child(outage_action_button(refresh_label, muted(), move || {
            outage::trigger_refresh(refresh_provider, true);
        }));
        let dismiss_key = banner.key.clone();
        let dismiss_sig = live.outage.dismissed_key;
        actions = actions.child(outage_action_button("×", muted(), move || {
            dismiss_sig.set(Some(dismiss_key.clone()));
        }));

        let header = view()
            .w_full()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(
                        view()
                            .flex_shrink_0()
                            .rounded_full()
                            .px(px(6.0))
                            .py(px(2.0))
                            .bg(Hsla::from(accent_color).opacity(0.22))
                            .child(
                                text(banner.badge)
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(accent_color),
                            ),
                    )
                    .child(
                        text(banner.title)
                            .min_w(px(0.0))
                            .number_of_lines(1)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(FG)),
                    ),
            )
            .child(actions);

        let mut card = view()
            .w_full()
            .flex_col()
            .gap_1()
            .rounded(px(RADIUS))
            .border_1()
            .border_color(Hsla::from(accent_color).opacity(0.45))
            .px_3()
            .py_2()
            .bg(bg_color)
            .child(header);

        if let Some(detail) = banner.detail {
            card = card.child(
                text(detail)
                    .font_family(terminals::font_family())
                    .number_of_lines(2)
                    .text_size(px(10.5))
                    .line_height(px(16.0))
                    .text_color(Hsla::from(rgb(FG)).opacity(0.8)),
            );
        }

        Some(card)
    })
}

fn error_bar(error: Signal<Option<String>>, outage: OutageSignals) -> impl IntoElement {
    dynamic(move || {
        let msg = error.get()?;
        // Avoid showing the same provider outage twice when `outage_bar` is already displaying it.
        if let Some(sig) = outage.session_notice.get() {
            let session_key = format!("session:{:?}:{}", sig.kind, sig.title);
            let dismissed = outage
                .dismissed_key
                .with(|k| k.as_deref() == Some(session_key.as_str()));
            if !dismissed && outage::classify_error_text(&msg).is_some() {
                return None;
            }
        }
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

/// Compact stack of 1-line cards above the composer showing queued prompts while
/// a turn (or startup) is running, matching the composer's width, radius, and
/// background. Each row is selectable with Up/Down (Enter pulls it into the
/// composer to edit; Left/Right cycles Edit / Steer / Force / Send / Cancel).
fn queued_prompt_bar(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let queued = live.queued_prompts;
    let prompt_nav = live.prompt_nav;
    let status = live.status;
    let supports_steering = live.supports_steering;

    when(
        move || !queued.with(Vec::is_empty),
        move || {
            let live_row = live.clone();
            view().w_full().gap(px(6.0)).child(each(
                move || queued.get(),
                |item| item.id,
                move |item_sig, idx_sig| {
                    let initial = item_sig.get_untracked();
                    let item_id = initial.id;
                    let animate = should_animate_prompt(
                        Some(initial.queued_at_ms),
                        nsh_core::time::unix_ms(),
                        reduce_motion(),
                    );
                    let live_edit = live_row.clone();
                    let live_edit_btn = live_row.clone();
                    let live_send = live_row.clone();
                    let live_steer = live_row.clone();
                    let live_force = live_row.clone();
                    let live_remove = live_row.clone();
                    let selected = move || {
                        selected_queue_action(prompt_nav.get(), item_id, status.get(), supports_steering.get())
                    };
                    let row_selected = move || selected().is_some();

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
                        .border_1()
                        .border_color(move || {
                            if row_selected() {
                                Hsla::from(rgb(theme::current().vars.accent)).opacity(0.75)
                            } else {
                                rgba(0x00000000).into()
                            }
                        })
                        .overflow_hidden()
                        .child(
                            view()
                                .absolute()
                                .inset_0()
                                .rounded(px(RADIUS))
                                .bg(move || {
                                    if selected() == Some(QueueAction::Edit) {
                                        Hsla::from(rgb(theme::current().vars.accent)).opacity(0.11)
                                    } else {
                                        rgba(0x00000000).into()
                                    }
                                })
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
                                    let was_selected = matches!(
                                        prompt_nav.get_untracked(),
                                        Some(PromptNav::Queued { queued_id, .. }) if queued_id == item_id
                                    );
                                    prompt_nav.set(None);
                                    pull_queued_prompt_to_draft(&live_edit, item_id, was_selected);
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
                                                    let pos = idx_sig.get() + 1;
                                                    SharedString::from(format!("Queued · {pos}/{count}"))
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
                                        let item = item_sig.get();
                                        SharedString::from(queued_prompt_preview(&item.text, &item.attachments))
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
                                .child(when(row_selected, move || {
                                    let live_edit_btn = live_edit_btn.clone();
                                    let is_sel = move || selected() == Some(QueueAction::Edit);
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .h(px(22.0))
                                        .px_2()
                                        .rounded_full()
                                        .bg(move || {
                                            if is_sel() {
                                                Hsla::from(rgb(theme::current().vars.accent))
                                            } else {
                                                rgba(0xffffff14).into()
                                            }
                                        })
                                        .hover(move |s| {
                                            if is_sel() {
                                                s.bg(Hsla::from(rgb(theme::current().vars.accent)))
                                            } else {
                                                s.bg(rgba(0xffffff24))
                                            }
                                        })
                                        .cursor_pointer()
                                        .on_press(move || {
                                            prompt_nav.set(None);
                                            pull_queued_prompt_to_draft(&live_edit_btn, item_id, true);
                                        })
                                        .child(
                                            text("↵ Edit")
                                                .number_of_lines(1)
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(move || {
                                                    if is_sel() {
                                                        Hsla::from(rgb(theme::current().xterm.background))
                                                    } else {
                                                        Hsla::from(rgb(FG))
                                                    }
                                                }),
                                        )
                                }))
                                .child(when(
                                    move || status.get() == AgentStatus::Idle,
                                    move || {
                                        let live_send = live_send.clone();
                                        let is_sel = move || selected() == Some(QueueAction::Send);
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .justify_center()
                                            .gap_1()
                                            .h(px(22.0))
                                            .px(move || if row_selected() { px(8.0) } else { px(0.0) })
                                            .min_w(px(22.0))
                                            .rounded_full()
                                            .bg(move || {
                                                if is_sel() {
                                                    Hsla::from(rgb(theme::current().vars.accent))
                                                } else {
                                                    Hsla::from(rgb(FG))
                                                }
                                            })
                                            .cursor_pointer()
                                            .on_press(move || {
                                                prompt_nav.set(None);
                                                dispatch_queued_prompt(shell, id, &live_send, Some(item_id));
                                            })
                                            .child(
                                                text(move || {
                                                    if row_selected() {
                                                        SharedString::from("↑ Send")
                                                    } else {
                                                        SharedString::from("↑")
                                                    }
                                                })
                                                .number_of_lines(1)
                                                .text_size(move || if row_selected() { px(10.0) } else { px(12.0) })
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(move || rgb(theme::current().xterm.background)),
                                            )
                                    },
                                ))
                                .child(when(
                                    move || status.get() == AgentStatus::Running && supports_steering.get(),
                                    move || {
                                        let live_steer = live_steer.clone();
                                        let is_sel = move || selected() == Some(QueueAction::Steer);
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .h(px(22.0))
                                            .px_2()
                                            .rounded_full()
                                            .bg(move || {
                                                if is_sel() {
                                                    Hsla::from(rgb(theme::current().vars.accent))
                                                } else {
                                                    Hsla::from(rgb(theme::current().vars.accent)).opacity(0.20)
                                                }
                                            })
                                            .hover(move |s| {
                                                if is_sel() {
                                                    s.bg(Hsla::from(rgb(theme::current().vars.accent)))
                                                } else {
                                                    s.bg(Hsla::from(rgb(theme::current().vars.accent)).opacity(0.34))
                                                }
                                            })
                                            .cursor_pointer()
                                            .on_press(move || {
                                                prompt_nav.set(None);
                                                force_dispatch_queued(
                                                    shell,
                                                    id,
                                                    &live_steer,
                                                    item_id,
                                                    QueueForceMode::Steer,
                                                );
                                            })
                                            .child(
                                                text("↑")
                                                    .flex_shrink_0()
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(move || {
                                                        if is_sel() {
                                                            Hsla::from(rgb(theme::current().xterm.background))
                                                        } else {
                                                            Hsla::from(rgb(theme::current().vars.accent))
                                                        }
                                                    }),
                                            )
                                            .child(
                                                text("Steer")
                                                    .number_of_lines(1)
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(move || {
                                                        if is_sel() {
                                                            Hsla::from(rgb(theme::current().xterm.background))
                                                        } else {
                                                            Hsla::from(rgb(FG))
                                                        }
                                                    }),
                                            )
                                    },
                                ))
                                .child(when(
                                    move || matches!(status.get(), AgentStatus::Running | AgentStatus::Permission),
                                    move || {
                                        let live_force = live_force.clone();
                                        let is_sel = move || selected() == Some(QueueAction::Force);
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .h(px(22.0))
                                            .px_2()
                                            .rounded_full()
                                            .bg(move || {
                                                if is_sel() {
                                                    Hsla::from(rgb(FG))
                                                } else {
                                                    rgba(0xffffff1f).into()
                                                }
                                            })
                                            .hover(move |s| {
                                                if is_sel() {
                                                    s.bg(rgb(FG))
                                                } else {
                                                    s.bg(rgba(0xffffff33))
                                                }
                                            })
                                            .cursor_pointer()
                                            .on_press(move || {
                                                prompt_nav.set(None);
                                                force_dispatch_queued(
                                                    shell,
                                                    id,
                                                    &live_force,
                                                    item_id,
                                                    QueueForceMode::Interrupt,
                                                );
                                            })
                                            .child(
                                                text("↑")
                                                    .flex_shrink_0()
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(move || {
                                                        if is_sel() {
                                                            Hsla::from(rgb(theme::current().xterm.background))
                                                        } else {
                                                            Hsla::from(rgb(FG))
                                                        }
                                                    }),
                                            )
                                            .child(
                                                text("Force")
                                                    .number_of_lines(1)
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(move || {
                                                        if is_sel() {
                                                            Hsla::from(rgb(theme::current().xterm.background))
                                                        } else {
                                                            Hsla::from(rgb(FG))
                                                        }
                                                    }),
                                            )
                                    },
                                ))
                                .child({
                                    let is_sel = move || selected() == Some(QueueAction::Cancel);
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .justify_center()
                                        .gap_1()
                                        .h(px(22.0))
                                        .min_w(px(22.0))
                                        .px(move || if row_selected() { px(8.0) } else { px(0.0) })
                                        .rounded_full()
                                        .bg(move || {
                                            if is_sel() {
                                                error_tone()
                                            } else if row_selected() {
                                                rgba(0xffffff14).into()
                                            } else {
                                                rgba(0x00000000).into()
                                            }
                                        })
                                        .cursor_pointer()
                                        .hover(move |s| {
                                            if is_sel() {
                                                s.bg(error_tone())
                                            } else {
                                                s.bg(rgba(0xffffff1f))
                                            }
                                        })
                                        .on_press(move || {
                                            remove_queued_prompt(&live_remove, item_id);
                                        })
                                        .child(
                                            text(move || {
                                                if row_selected() {
                                                    SharedString::from("× Cancel")
                                                } else {
                                                    SharedString::from("×")
                                                }
                                            })
                                            .number_of_lines(1)
                                            .text_size(move || if row_selected() { px(10.0) } else { px(13.0) })
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(move || {
                                                if is_sel() {
                                                    Hsla::from(rgb(FG))
                                                } else {
                                                    muted().into()
                                                }
                                            }),
                                        )
                                }),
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
            ))
        },
    )
}

fn composer_snapshot(live: &LiveAgent) -> Vec<ComposerPart> {
    live.composer_segments.with_untracked(|segs| {
        segs.iter()
            .map(|seg| match &seg.kind {
                ComposerSegmentKind::Text { text } => ComposerPart::Text(text.get_untracked()),
                ComposerSegmentKind::Block { tag, content } => ComposerPart::Block {
                    tag: tag.to_string(),
                    content: content.get_untracked(),
                },
            })
            .collect()
    })
}

fn serialize_composer(live: &LiveAgent) -> String {
    serialize_composer_parts(&composer_snapshot(live))
}

fn composer_is_empty_untracked(live: &LiveAgent) -> bool {
    live.composer_segments.with_untracked(|segs| {
        segs.len() == 1
            && matches!(
                &segs[0].kind,
                ComposerSegmentKind::Text { text } if text.with_untracked(|t| t.trim().is_empty())
            )
    })
}

fn composer_has_draft(segments: Signal<Vec<ComposerSegment>>, attachments: Signal<Vec<Attachment>>) -> bool {
    if !attachments.with(Vec::is_empty) {
        return true;
    }
    segments.with(|segs| {
        segs.iter().any(|seg| match &seg.kind {
            ComposerSegmentKind::Text { text } => text.with(|t| !t.trim().is_empty()),
            ComposerSegmentKind::Block { .. } => true,
        })
    })
}

fn composer_strictly_empty(segments: Signal<Vec<ComposerSegment>>) -> bool {
    segments.with(|segs| {
        segs.len() == 1
            && matches!(
                &segs[0].kind,
                ComposerSegmentKind::Text { text } if text.with(String::is_empty)
            )
    })
}

fn composer_single_plain_text(live: &LiveAgent) -> Option<String> {
    live.composer_segments.with_untracked(|segs| {
        if segs.len() != 1 {
            return None;
        }
        match &segs[0].kind {
            ComposerSegmentKind::Text { text } => Some(text.get_untracked()),
            ComposerSegmentKind::Block { .. } => None,
        }
    })
}

fn composer_contains_untracked(live: &LiveAgent, needle: &str) -> bool {
    live.composer_segments.with_untracked(|segs| {
        segs.iter()
            .any(|seg| seg.text_signal().with_untracked(|t| t.contains(needle)))
    })
}

fn composer_trailing_text_signal(live: &LiveAgent) -> Option<(u64, Signal<String>)> {
    live.composer_segments.with_untracked(|segs| {
        segs.iter().rev().find_map(|seg| match &seg.kind {
            ComposerSegmentKind::Text { text } => Some((seg.id, *text)),
            ComposerSegmentKind::Block { .. } => None,
        })
    })
}

fn request_segment_focus(live: &LiveAgent, seg_id: u64, offset: Option<u32>) {
    live.pending_focus.set(Some((next_key(), seg_id, offset)));
}

fn clear_composer(live: &LiveAgent, focus: bool) {
    let mut keep_id = None;
    let owner = live.owner;
    live.composer_segments.update(|segs| {
        if let Some(last) = segs.pop() {
            if let ComposerSegmentKind::Text { text } = last.kind {
                text.set(String::new());
                keep_id = Some(last.id);
                segs.clear();
                segs.push(last);
                return;
            }
        }
        segs.clear();
        let fresh = ComposerSegment::new_text(owner, String::new());
        keep_id = Some(fresh.id);
        segs.push(fresh);
    });
    if focus {
        if let Some(id) = keep_id {
            request_segment_focus(live, id, Some(0));
        }
    }
}

fn set_composer_plain_text(live: &LiveAgent, text_val: String, focus_end: bool) {
    let parts = parse_semantic_parts(&text_val, false);
    let has_blocks = parts.iter().any(|p| matches!(p, ComposerPart::Block { .. }));
    let owner = live.owner;
    if has_blocks {
        let mut next_segs = Vec::with_capacity(parts.len() + 1);
        for part in parts {
            match part {
                ComposerPart::Text(t) => next_segs.push(ComposerSegment::new_text(owner, t)),
                ComposerPart::Block { tag, content } => {
                    next_segs.push(ComposerSegment::new_block(owner, tag, content));
                }
            }
        }
        if !matches!(next_segs.last(), Some(s) if matches!(s.kind, ComposerSegmentKind::Text { .. })) {
            next_segs.push(ComposerSegment::new_text(owner, String::new()));
        }
        let focus_id = next_segs.last().map(|s| s.id);
        if focus_end {
            if let Some(id) = focus_id {
                request_segment_focus(live, id, None);
            }
        }
        live.composer_segments.set(next_segs);
        return;
    }
    let end_u16 = utf16_of(&text_val, text_val.len());
    let mut keep_id = None;
    live.composer_segments.update(|segs| {
        if let Some(last) = segs.pop() {
            if let ComposerSegmentKind::Text { text } = last.kind {
                text.set(text_val);
                keep_id = Some(last.id);
                segs.clear();
                segs.push(last);
                return;
            }
        }
        segs.clear();
        let fresh = ComposerSegment::new_text(owner, text_val);
        keep_id = Some(fresh.id);
        segs.push(fresh);
    });
    if focus_end {
        if let Some(id) = keep_id {
            request_segment_focus(live, id, Some(end_u16));
        }
    }
}

fn transform_text_to_semantic_block(live: &LiveAgent, seg_id: u64, trigger: SemanticTrigger) {
    let block = ComposerSegment::new_block(live.owner, trigger.tag, String::new());
    let block_id = block.id;
    let owner = live.owner;
    // Set pending_focus before mutating segments so mount-time auto_focus sees it
    // regardless of whether `each` mounts synchronously or on flush.
    request_segment_focus(live, block_id, Some(0));
    let mut transformed = false;
    live.composer_segments.update(|segs| {
        let Some(idx) = segs.iter().position(|s| s.id == seg_id) else {
            return;
        };
        let ComposerSegmentKind::Text { text } = segs[idx].kind else {
            return;
        };
        transformed = true;
        let is_last = idx + 1 == segs.len();
        if !trigger.before.is_empty() {
            text.set(trigger.before);
            segs.insert(idx + 1, block);
            if !trigger.after.is_empty() || is_last {
                segs.insert(idx + 2, ComposerSegment::new_text(owner, trigger.after));
            }
        } else if !trigger.after.is_empty() || is_last {
            text.set(trigger.after);
            segs.insert(idx, block);
        } else {
            segs[idx] = block;
        }
    });
    if !transformed {
        live.pending_focus.set(None);
    }
}

fn remove_semantic_block(live: &LiveAgent, block_id: u64) {
    let mut focus_target: Option<(u64, Option<u32>)> = None;
    live.composer_segments.update(|segs| {
        let Some(idx) = segs.iter().position(|s| s.id == block_id) else {
            return;
        };
        if !matches!(segs[idx].kind, ComposerSegmentKind::Block { .. }) {
            return;
        }
        let prev_text = idx.checked_sub(1).and_then(|p| match &segs[p].kind {
            ComposerSegmentKind::Text { text } => Some((segs[p].id, *text)),
            ComposerSegmentKind::Block { .. } => None,
        });
        let next_text = segs.get(idx + 1).and_then(|s| match &s.kind {
            ComposerSegmentKind::Text { text } => Some((s.id, *text)),
            ComposerSegmentKind::Block { .. } => None,
        });
        match (prev_text, next_text) {
            (Some((prev_id, prev_sig)), Some((_, next_sig))) => {
                let left = prev_sig.get_untracked();
                let right = next_sig.get_untracked();
                let join_u16 = utf16_of(&left, left.len());
                prev_sig.set(format!("{left}{right}"));
                segs.drain(idx..=idx + 1);
                focus_target = Some((prev_id, Some(join_u16)));
            }
            _ => {
                segs.remove(idx);
                if let Some(prev) = idx.checked_sub(1).and_then(|p| segs.get(p)) {
                    focus_target = Some((prev.id, None));
                } else if let Some(next) = segs.get(idx) {
                    focus_target = Some((next.id, Some(0)));
                }
            }
        }
    });
    if let Some((target_id, offset)) = focus_target {
        request_segment_focus(live, target_id, offset);
    }
    prune_removed_tags(live);
}

fn prune_empty_text_segment(live: &LiveAgent, seg_id: u64) {
    live.composer_segments.update(|segs| {
        if segs.len() <= 1 {
            return;
        }
        let Some(idx) = segs.iter().position(|s| s.id == seg_id) else {
            return;
        };
        if idx + 1 >= segs.len() {
            return;
        }
        if matches!(&segs[idx].kind, ComposerSegmentKind::Text { text } if text.with_untracked(String::is_empty)) {
            segs.remove(idx);
        }
    });
}

fn focus_prev_from_empty_text(live: &LiveAgent, seg_id: u64) {
    let mut target_id = None;
    live.composer_segments.update(|segs| {
        let Some(idx) = segs.iter().position(|s| s.id == seg_id) else {
            return;
        };
        let Some(prev_idx) = idx.checked_sub(1) else {
            return;
        };
        target_id = Some(segs[prev_idx].id);
        if idx + 1 < segs.len() {
            segs.remove(idx);
        }
    });
    if let Some(prev_id) = target_id {
        request_segment_focus(live, prev_id, None);
    }
}

/// Returns `(at_top, at_bottom)` for a composer segment's current text, UTF-16 selection,
/// and optional visual caret geometry `(caret_y, caret_h, content_h, top_pad)`.
fn caret_at_segment_edges(
    text: &str,
    selection: (usize, usize),
    visual: Option<(f32, f32, f32, f32)>,
) -> (bool, bool) {
    if selection.0 != selection.1 {
        return (false, false);
    }
    let caret_byte = byte_of(text, selection.0).min(text.len());
    let mut at_top = !text[..caret_byte].contains('\n');
    let mut at_bottom = !text[caret_byte..].contains('\n');
    if let Some((caret_y, caret_h, content_h, top_pad)) = visual {
        if caret_h > 0.0 && content_h > caret_h * 1.5 {
            if caret_y > top_pad + caret_h * 0.5 {
                at_top = false;
            }
            if (caret_y - top_pad) + caret_h < content_h - caret_h * 0.5 {
                at_bottom = false;
            }
        }
    }
    (at_top, at_bottom)
}

/// Handles pressing Up from the top line of composer segment `focused_seg_id`:
/// - Moves to the end of the previous segment when `idx > 0`.
/// - Highlights the bottom-most queued prompt when queued prompts are present.
/// - Otherwise, if segment 0 is a semantic block, inserts a leading empty text
///   segment above it and focuses it so the user can leave the block upward.
/// - Otherwise highlights the most recent sent user prompt in the transcript.
fn navigate_composer_up(live: &LiveAgent, focused_seg_id: u64) -> bool {
    let seg_info = live.composer_segments.with_untracked(|segs| {
        let idx = segs.iter().position(|s| s.id == focused_seg_id)?;
        let prev_id = idx.checked_sub(1).map(|p| segs[p].id);
        let is_block = matches!(segs[idx].kind, ComposerSegmentKind::Block { .. });
        Some((idx, prev_id, is_block))
    });
    let Some((idx, prev_id, is_block)) = seg_info else {
        return false;
    };
    if let Some(prev_id) = prev_id {
        request_segment_focus(live, prev_id, None);
        return true;
    }
    debug_assert_eq!(idx, 0);
    if !live.queued_prompts.with_untracked(Vec::is_empty) {
        return move_prompt_nav_vertical(live, -1);
    }
    if is_block {
        let leading = ComposerSegment::new_text(live.owner, String::new());
        let leading_id = leading.id;
        request_segment_focus(live, leading_id, Some(0));
        live.composer_segments.update(|segs| {
            segs.insert(0, leading);
        });
        return true;
    }
    move_prompt_nav_vertical(live, -1)
}

/// Handles pressing Down from the bottom line of composer segment `focused_seg_id`:
/// - Moves to the start of the next segment when `idx + 1 < len`.
/// - If the last segment is a semantic block with no trailing text segment, appends
///   a fresh text segment below it and focuses it so the user can leave the block downward.
fn navigate_composer_down(live: &LiveAgent, focused_seg_id: u64) -> bool {
    let seg_info = live.composer_segments.with_untracked(|segs| {
        let idx = segs.iter().position(|s| s.id == focused_seg_id)?;
        let next_id = segs.get(idx + 1).map(|s| s.id);
        let is_block = matches!(segs[idx].kind, ComposerSegmentKind::Block { .. });
        Some((next_id, is_block))
    });
    let Some((next_id, is_block)) = seg_info else {
        return false;
    };
    if let Some(next_id) = next_id {
        request_segment_focus(live, next_id, Some(0));
        return true;
    }
    if is_block {
        let trailing = ComposerSegment::new_text(live.owner, String::new());
        let trailing_id = trailing.id;
        request_segment_focus(live, trailing_id, Some(0));
        live.composer_segments.update(|segs| {
            segs.push(trailing);
        });
        return true;
    }
    false
}

/// Coordinates focusing the ACP composer's active/last-used/trailing input
/// when the ACP pane is clicked, its column becomes active, or the Rivet OS
/// window regains focus — without disturbing caret position or selection when
/// an input inside the composer already has focus.
#[derive(Clone)]
struct ComposerFocus {
    shell: Shell,
    group: u64,
    column_active: Memo<bool>,
    focused_seg: Signal<Option<u64>>,
    last_focused_seg: Rc<Cell<Option<u64>>>,
    segment_refs: Rc<RefCell<HashMap<u64, ElementRef>>>,
    segments: Signal<Vec<ComposerSegment>>,
}

impl ComposerFocus {
    fn new(
        shell: Shell,
        group: u64,
        column_active: Memo<bool>,
        segments: Signal<Vec<ComposerSegment>>,
    ) -> Self {
        Self {
            shell,
            group,
            column_active,
            focused_seg: signal(None),
            last_focused_seg: Rc::new(Cell::new(None)),
            segment_refs: Rc::new(RefCell::new(HashMap::new())),
            segments,
        }
    }

    fn register(&self, seg_id: u64, input_ref: ElementRef) {
        self.segment_refs.borrow_mut().insert(seg_id, input_ref);
        let refs = self.segment_refs.clone();
        cleanup(move || {
            refs.borrow_mut().remove(&seg_id);
        });
    }

    fn on_segment_focus(&self, seg_id: u64) {
        self.last_focused_seg.set(Some(seg_id));
        if !self.column_active.get_untracked() {
            self.shell.focus_column(self.group);
        }
    }

    fn focus(&self) {
        let input_ref = {
            let refs = self.segment_refs.borrow();
            let target = self
                .focused_seg
                .get_untracked()
                .or_else(|| self.last_focused_seg.get())
                .filter(|seg_id| refs.contains_key(seg_id))
                .or_else(|| self.segments.with_untracked(|segs| segs.last().map(|s| s.id)));
            target.and_then(|seg_id| refs.get(&seg_id).copied())
        };
        if let Some(input_ref) = input_ref {
            input_ref.focus();
        }
    }
}

#[derive(Clone)]
struct ComposerCtx {
    shell: Shell,
    id: u64,
    live: LiveAgent,
    composer_focus: ComposerFocus,
    focused_seg: Signal<Option<u64>>,
    focused_selection: Signal<(usize, usize)>,
    focused_visual: Signal<Option<(f32, f32, f32, f32)>>,
    active_input: Rc<RefCell<Option<ActiveInput>>>,
    open: Memo<Option<SlashMenu>>,
    sel: Signal<usize>,
    dismissed: Signal<Option<usize>>,
    mode_menu_open: Signal<bool>,
    model_menu_open: Signal<bool>,
    question_keys_active: Memo<bool>,
    send_submit: Rc<dyn Fn()>,
    accept_slash: Rc<dyn Fn(&SlashSuggestion)>,
    handle_escape: Rc<dyn Fn()>,
    initial_focus_id: Option<u64>,
}

/// Editable ordinary text segment inside the composer, preserving inline
/// `[Image #N]` / `[Note: ...]` / `[↗ ...]` pill rendering, Bolt block caret,
/// and `$<tag> ` semantic block trigger detection.
fn composer_text_segment(ctx: ComposerCtx, seg_id: u64, text_sig: Signal<String>) -> AnyElement {
    let segments = ctx.live.composer_segments;
    let attachments = ctx.live.attachments;
    let pending_focus = ctx.live.pending_focus;
    let prompt_nav = ctx.live.prompt_nav;
    let status = ctx.live.status;
    let question = ctx.live.question;
    let parked_walk = ctx.live.parked_walk;
    let focused = signal(false);
    let caret_focused = computed(move || focused.get() && prompt_nav.get().is_none());
    let collapsed = signal(true);
    let selection = signal((0_usize, 0_usize));
    let caret = computed(move || selection.get().0);
    let caret_at = signal((0.0_f32, 0.0_f32, 0.0_f32));
    let content_h = signal(0.0_f32);
    let force_sel = signal_with((0_u32, 0_u32), SignalEquals::Never);
    let input_ref = element_ref();
    ctx.composer_focus.register(seg_id, input_ref);
    let composer_focus_on_focus = ctx.composer_focus.clone();
    let has_blocks = move || segments.with(|s| s.len() > 1);
    let is_last = move || segments.with(|s| s.last().is_some_and(|last| last.id == seg_id));
    let height = signal(if segments.with_untracked(|s| s.len() > 1) { 36.0_f32 } else { 44.0_f32 });

    let last_focus_seq = Rc::new(Cell::new(0_u64));
    let mount_focus = pending_focus.with_untracked(|p| match *p {
        Some((seq, tid, offset)) if tid == seg_id => Some((seq, offset)),
        _ => None,
    });
    let auto_focus = if let Some((seq, offset)) = mount_focus {
        last_focus_seq.set(seq);
        pending_focus.set(None);
        let pos = offset.unwrap_or_else(|| text_sig.with_untracked(|t| utf16_of(t, t.len())));
        selection.set((pos as usize, pos as usize));
        force_sel.set((pos, pos));
        true
    } else {
        pending_focus.with_untracked(Option::is_none) && ctx.initial_focus_id == Some(seg_id)
    };

    {
        let last_focus_seq = last_focus_seq.clone();
        effect(move || {
            let Some((seq, tid, offset)) = pending_focus.get() else {
                return;
            };
            if tid != seg_id || seq == last_focus_seq.get() {
                return;
            }
            last_focus_seq.set(seq);
            pending_focus.set(None);
            let pos = offset.unwrap_or_else(|| text_sig.with_untracked(|t| utf16_of(t, t.len())));
            selection.set((pos as usize, pos as usize));
            force_sel.set((pos, pos));
            input_ref.focus();
        });
    }

    let live_change = ctx.live.clone();
    let live_blur = ctx.live.clone();
    let live_key = ctx.live.clone();
    let live_submit = ctx.live.clone();
    let active_on_focus = ctx.active_input.clone();
    let active_on_blur = ctx.active_input.clone();
    let send_submit = ctx.send_submit.clone();
    let accept_slash = ctx.accept_slash.clone();
    let handle_escape = ctx.handle_escape.clone();
    let shell = ctx.shell;
    let id = ctx.id;
    let focused_seg = ctx.focused_seg;
    let focused_selection = ctx.focused_selection;
    let focused_visual = ctx.focused_visual;
    let open = ctx.open;
    let sel = ctx.sel;
    let dismissed = ctx.dismissed;
    let mode_menu_open = ctx.mode_menu_open;
    let model_menu_open = ctx.model_menu_open;
    let question_keys_active = ctx.question_keys_active;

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
                    let v = text_sig.get();
                    let sz = shell.font_size_tracked();
                    if v.is_empty() {
                        return view().into_element();
                    }
                    let links = attachments.with(|list| link_tags_from_attachments(list));
                    let in_walk = parked_walk.with(Option::is_some);
                    untracked(|| paint_tagged_text_in(&v, sz, None, None, &links, None, in_walk))
                })),
        )
        .child(block_caret(shell, text_sig, caret, caret_at, caret_focused, collapsed))
        .child(
            input()
                .element_ref(&input_ref)
                .multiline(true)
                .submit_behavior(SubmitBehavior::Submit)
                .value(move || text_sig.get())
                .on_change(move |t: &str| {
                    if prompt_nav.get_untracked().is_some() {
                        prompt_nav.set(None);
                    }
                    let prev = text_sig.get_untracked();
                    let sel_before = selection.get_untracked();
                    let caret_before = byte_of(&prev, sel_before.0);
                    dismissed.set(None);
                    mode_menu_open.set(false);
                    model_menu_open.set(false);
                    sel.set(0);
                    if let Some(trigger) = detect_semantic_trigger(&prev, t, Some(caret_before)) {
                        transform_text_to_semantic_block(&live_change, seg_id, trigger);
                        prune_removed_tags(&live_change);
                        return;
                    }
                    apply_link_aware_text_change(&live_change, text_sig, selection, force_sel, &prev, t, sel_before);
                })
                .on_submit(move |_: &str| {
                    if prompt_nav.get_untracked().is_some() {
                        activate_prompt_nav(shell, id, &live_submit);
                        return;
                    }
                    if let Some(m) = open.get_untracked() {
                        let item = m.items[sel.get_untracked().min(m.items.len() - 1)].clone();
                        let v = text_sig.get_untracked();
                        let at = byte_of(&v, caret.get_untracked()).min(v.len());
                        if !slash_menu_matches_exact(&v, at, &m, &item) {
                            accept_slash(&item);
                            return;
                        }
                    }
                    if question_keys_active.get_untracked() {
                        activate_question_cursor(shell, id, &live_submit);
                        return;
                    }
                    send_submit();
                })
                .on_focus(move || {
                    focused.set(true);
                    if prompt_nav.get_untracked().is_some() {
                        prompt_nav.set(None);
                    }
                    focused_seg.set(Some(seg_id));
                    focused_selection.set(selection.get_untracked());
                    focused_visual.set(None);
                    *active_on_focus.borrow_mut() = Some(ActiveInput {
                        seg_id,
                        text: text_sig,
                        selection,
                        force_sel,
                    });
                    composer_focus_on_focus.on_segment_focus(seg_id);
                })
                .on_blur(move || {
                    focused.set(false);
                    if focused_seg.get_untracked() == Some(seg_id) {
                        focused_seg.set(None);
                        focused_visual.set(None);
                    }
                    if active_on_blur.borrow().as_ref().is_some_and(|a| a.seg_id == seg_id) {
                        *active_on_blur.borrow_mut() = None;
                    }
                    prune_empty_text_segment(&live_blur, seg_id);
                })
                .on_selection_change(move |s: &Selection| {
                    let range = (s.start as usize, s.end as usize);
                    selection.set(range);
                    if prompt_nav.get_untracked().is_some() {
                        prompt_nav.set(None);
                    }
                    if focused_seg.get_untracked() == Some(seg_id) {
                        focused_selection.set(range);
                    }
                    collapsed.set(s.start == s.end);
                    sel.set(0);
                })
                .selected_range(move || force_sel.get())
                .on_caret_move(move |c: &CaretEvent| {
                    let y = c.bounds.origin.y.0;
                    let h = c.bounds.size.height.0;
                    caret_at.set((c.bounds.origin.x.0, y, h));
                    if focused_seg.get_untracked() == Some(seg_id) {
                        focused_visual.set(Some((y, h, content_h.get_untracked(), 8.0)));
                    }
                })
                .on_key_press(move |key: &str| match key {
                    "Escape" => handle_escape(),
                    "Backspace" if text_sig.with_untracked(String::is_empty) => {
                        focus_prev_from_empty_text(&live_key, seg_id);
                    }
                    _ => {}
                })
                .on_content_size_change(move |s: &Size<Points>| {
                    content_h.set(s.height.0);
                    let min_h = if segments.with_untracked(|segs| segs.len() > 1) { 36.0 } else { 44.0 };
                    height.set((s.height.0 + 16.0).clamp(min_h, 160.0));
                })
                .auto_focus(auto_focus)
                .auto_correct(false)
                .auto_capitalize(AutoCapitalize::None)
                .placeholder(move || {
                    if has_blocks() {
                        if !is_last() {
                            return "";
                        }
                        return match status.get() {
                            AgentStatus::Exited => "Session exited — type @rivet/reload to restart",
                            _ => "Continue typing or $tag…",
                        };
                    }
                    if let Some(is_elicit) = question.with(|q| q.as_ref().map(QuestionPrompt::is_elicitation)) {
                        return if is_elicit {
                            "Use ↑↓ and Enter above, or Esc to cancel…"
                        } else {
                            "Use ↑↓ and Enter above, or type a reply…"
                        };
                    }
                    if parked_walk.with(Option::is_some) && status.get() != AgentStatus::Exited {
                        return "Ask about this item, @q, @skip, @next, @plan, or @end…";
                    }
                    match status.get() {
                        AgentStatus::Starting => "Starting… (type to queue)",
                        AgentStatus::Idle => "Message…",
                        AgentStatus::Running => "Queue a follow-up…",
                        AgentStatus::Permission => "Type option number + Enter, or queue a follow-up…",
                        AgentStatus::Exited => "Session exited — type @rivet/reload to restart",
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
        )
        .into_element()
}

/// Editable semantic block card inside the composer (`$<tag> ` → card titled `<tag>`).
/// Serialized client-side as `<tag>content</tag>` on prompt submission.
fn composer_semantic_card(ctx: ComposerCtx, seg_id: u64, tag: SharedString, content: Signal<String>) -> AnyElement {
    let attachments = ctx.live.attachments;
    let pending_focus = ctx.live.pending_focus;
    let prompt_nav = ctx.live.prompt_nav;
    let selection = signal((0_usize, 0_usize));
    let force_sel = signal_with((0_u32, 0_u32), SignalEquals::Never);
    let input_ref = element_ref();
    ctx.composer_focus.register(seg_id, input_ref);
    let composer_focus_on_focus = ctx.composer_focus.clone();
    let content_h = signal(0.0_f32);
    let height = signal(34.0_f32);

    let last_focus_seq = Rc::new(Cell::new(0_u64));
    let mount_focus = pending_focus.with_untracked(|p| match *p {
        Some((seq, tid, offset)) if tid == seg_id => Some((seq, offset)),
        _ => None,
    });
    let auto_focus = if let Some((seq, offset)) = mount_focus {
        last_focus_seq.set(seq);
        pending_focus.set(None);
        let pos = offset.unwrap_or_else(|| content.with_untracked(|t| utf16_of(t, t.len())));
        selection.set((pos as usize, pos as usize));
        force_sel.set((pos, pos));
        true
    } else {
        pending_focus.with_untracked(Option::is_none) && ctx.initial_focus_id == Some(seg_id)
    };

    {
        let last_focus_seq = last_focus_seq.clone();
        effect(move || {
            let Some((seq, tid, offset)) = pending_focus.get() else {
                return;
            };
            if tid != seg_id || seq == last_focus_seq.get() {
                return;
            }
            last_focus_seq.set(seq);
            pending_focus.set(None);
            let pos = offset.unwrap_or_else(|| content.with_untracked(|t| utf16_of(t, t.len())));
            selection.set((pos as usize, pos as usize));
            force_sel.set((pos, pos));
            input_ref.focus();
        });
    }

    let live_change = ctx.live.clone();
    let live_remove_btn = ctx.live.clone();
    let live_remove_key = ctx.live.clone();
    let live_submit = ctx.live.clone();
    let active_on_focus = ctx.active_input.clone();
    let active_on_blur = ctx.active_input.clone();
    let send_submit = ctx.send_submit.clone();
    let handle_escape = ctx.handle_escape.clone();
    let shell = ctx.shell;
    let id = ctx.id;
    let focused_seg = ctx.focused_seg;
    let focused_selection = ctx.focused_selection;
    let focused_visual = ctx.focused_visual;
    let mode_menu_open = ctx.mode_menu_open;
    let model_menu_open = ctx.model_menu_open;
    let placeholder = format!("Write {tag}…");

    view()
        .w_full()
        .rounded(px(8.0))
        .overflow_hidden()
        .bg(rgb(SEMANTIC_CARD_BG))
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .px(px(10.0))
                .pt(px(7.0))
                .pb(px(2.0))
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex_row()
                        .items_center()
                        .cursor_pointer()
                        .on_press(move || input_ref.focus())
                        .child(
                            text(tag)
                                .font_family(terminals::font_family())
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .number_of_lines(1)
                                .text_color(move || Hsla::from(rgb(theme::current().vars.accent))),
                        ),
                )
                .child(
                    view()
                        .flex_shrink_0()
                        .w(px(18.0))
                        .h(px(18.0))
                        .rounded(px(4.0))
                        .items_center()
                        .justify_center()
                        .cursor_pointer()
                        .hover(|s| s.bg(rgba(0xffffff1a)))
                        .on_press(move || remove_semantic_block(&live_remove_btn, seg_id))
                        .child(
                            text("×")
                                .text_size(px(12.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(faint()),
                        ),
                ),
        )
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
                        .pt(px(2.0))
                        .pb(px(7.0))
                        .pointer_events(PointerEvents::None)
                        .child(dynamic(move || {
                            let v = content.get();
                            let sz = shell.font_size_tracked();
                            if v.is_empty() {
                                return view().into_element();
                            }
                            let links = attachments.with(|list| link_tags_from_attachments(list));
                            untracked(|| paint_tagged_text(&v, sz, None, None, &links, None))
                        })),
                )
                .child(
                    input()
                        .element_ref(&input_ref)
                        .multiline(true)
                        .submit_behavior(SubmitBehavior::Submit)
                        .value(move || content.get())
                        .on_change(move |t: &str| {
                            if prompt_nav.get_untracked().is_some() {
                                prompt_nav.set(None);
                            }
                            let prev = content.get_untracked();
                            let sel_before = selection.get_untracked();
                            mode_menu_open.set(false);
                            model_menu_open.set(false);
                            apply_link_aware_text_change(
                                &live_change,
                                content,
                                selection,
                                force_sel,
                                &prev,
                                t,
                                sel_before,
                            );
                        })
                        .on_submit(move |_: &str| {
                            if prompt_nav.get_untracked().is_some() {
                                activate_prompt_nav(shell, id, &live_submit);
                                return;
                            }
                            send_submit();
                        })
                        .on_focus(move || {
                            if prompt_nav.get_untracked().is_some() {
                                prompt_nav.set(None);
                            }
                            focused_seg.set(Some(seg_id));
                            focused_selection.set(selection.get_untracked());
                            focused_visual.set(None);
                            *active_on_focus.borrow_mut() = Some(ActiveInput {
                                seg_id,
                                text: content,
                                selection,
                                force_sel,
                            });
                            composer_focus_on_focus.on_segment_focus(seg_id);
                        })
                        .on_blur(move || {
                            if focused_seg.get_untracked() == Some(seg_id) {
                                focused_seg.set(None);
                                focused_visual.set(None);
                            }
                            if active_on_blur.borrow().as_ref().is_some_and(|a| a.seg_id == seg_id) {
                                *active_on_blur.borrow_mut() = None;
                            }
                        })
                        .on_selection_change(move |s: &Selection| {
                            let range = (s.start as usize, s.end as usize);
                            selection.set(range);
                            if prompt_nav.get_untracked().is_some() {
                                prompt_nav.set(None);
                            }
                            if focused_seg.get_untracked() == Some(seg_id) {
                                focused_selection.set(range);
                            }
                        })
                        .selected_range(move || force_sel.get())
                        .on_caret_move(move |c: &CaretEvent| {
                            if focused_seg.get_untracked() == Some(seg_id) {
                                focused_visual.set(Some((
                                    c.bounds.origin.y.0,
                                    c.bounds.size.height.0,
                                    content_h.get_untracked(),
                                    2.0,
                                )));
                            }
                        })
                        .on_key_press(move |key: &str| match key {
                            "Escape" => handle_escape(),
                            "Backspace" if content.with_untracked(String::is_empty) => {
                                remove_semantic_block(&live_remove_key, seg_id);
                            }
                            _ => {}
                        })
                        .on_content_size_change(move |s: &Size<Points>| {
                            content_h.set(s.height.0);
                            height.set((s.height.0 + 12.0).clamp(34.0, 140.0));
                        })
                        .auto_focus(auto_focus)
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .placeholder(placeholder)
                        .placeholder_color(rgba(0xffffff55))
                        .text_color(rgba(0xffffff00))
                        .caret_color(move || if prompt_nav.get().is_some() { rgba(0xffffff00) } else { rgb(FG) })
                        .selection_color(rgba(0xffffff40))
                        .font_family(terminals::font_family())
                        .text_size(move || px(shell.font_size_tracked()))
                        .px(px(10.0))
                        .pt(px(2.0))
                        .pb(px(7.0))
                        .w_full()
                        .h(move || px(height.get())),
                ),
        )
        .into_element()
}

/// Active incomplete TODO checklist anchored at the top of the composer as a
/// borderless top extension (matching `@rivet/q`'s `parked_queue_header`). Stays
/// pinned across streaming output and collapses/expands on click, then unanchors
/// automatically once all items are complete.
fn active_todo_header(live: LiveAgent) -> impl IntoElement {
    let active_sig = live.active_todo;
    let expanded_sig = live.active_todo_expanded;

    dynamic(move || {
        let tool = active_sig.get()?;
        let status = tool.status.get();
        let out = tool.output.get();
        let snap = tool.raw_input.with(|raw| parse_todo_snapshot(&out, raw.as_ref()));
        if !todo_snapshot_is_active(status, snap.as_ref()) {
            return None;
        }

        let expanded = expanded_sig.get();
        let name = tool.name.get();
        let title = tool.title.get();
        let heading = todo_card_title(name.as_deref(), &title);
        let is_running = job_is_running(status);
        let has_in_progress = snap
            .as_ref()
            .and_then(TodoSnapshot::active_item)
            .is_some_and(|(_, it)| it.status == TodoStatus::InProgress);

        let icon_color = move || {
            if status == ToolStatus::Failed {
                Hsla::from(error_tone())
            } else if has_in_progress || is_running {
                Hsla::from(rgb(theme::current().vars.accent))
            } else {
                Hsla::from(muted())
            }
        };

        let mut summary_row = view()
            .flex_1()
            .min_w(px(0.0))
            .flex_row()
            .items_center()
            .gap(px(8.0))
            .cursor_pointer()
            .on_press(move || expanded_sig.update(|open| *open = !*open))
            .child(
                svg(ImageSrc::svg_markup(ToolIcon::Todo.svg()))
                    .w(px(14.0))
                    .h(px(14.0))
                    .flex_shrink_0()
                    .text_color(icon_color),
            );

        if expanded {
            summary_row = summary_row.child(
                text(heading)
                    .flex_shrink_0()
                    .text_size(px(12.5))
                    .line_height(px(18.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(FG)),
            );
            if let Some(ref s) = snap {
                summary_row = summary_row
                    .child(
                        view()
                            .rounded_full()
                            .px(px(7.0))
                            .py(px(1.0))
                            .bg(rgba(0xffffff12))
                            .flex_shrink_0()
                            .child(
                                text(format!("{}/{}", s.overall_done, s.overall_total))
                                    .text_size(px(10.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(muted()),
                            ),
                    )
                    .child(
                        text(s.footer_summary())
                            .flex_1()
                            .min_w(px(0.0))
                            .number_of_lines(1)
                            .text_size(px(11.0))
                            .text_color(faint()),
                    );
            } else {
                summary_row = summary_row.child(
                    text("Updating todos…")
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(11.5))
                        .text_color(faint()),
                );
            }
        } else if let Some(ref s) = snap {
            summary_row = summary_row.child(
                text(format!("{}/{}", s.overall_done, s.overall_total))
                    .flex_shrink_0()
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(faint()),
            );
            if let Some((_, item)) = s.active_item() {
                let is_active = item.status == TodoStatus::InProgress;
                if is_active {
                    summary_row = summary_row.child(
                        view()
                            .w(px(6.0))
                            .h(px(6.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(move || Hsla::from(rgb(theme::current().vars.accent))),
                    );
                }
                summary_row = summary_row.child(
                    text(item.text.clone())
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(12.5))
                        .line_height(px(18.0))
                        .text_color(if is_active { rgb(FG) } else { muted() }),
                );
            } else {
                summary_row = summary_row.child(
                    text(heading)
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(12.5))
                        .line_height(px(18.0))
                        .text_color(muted()),
                );
            }
        } else {
            let fallback = single_line_summary(&out).unwrap_or_else(|| "Updating todos…".to_owned());
            summary_row = summary_row
                .child(
                    text(heading)
                        .flex_shrink_0()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(muted()),
                )
                .child(
                    text(fallback)
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(12.0))
                        .line_height(px(18.0))
                        .text_color(faint()),
                );
        }

        summary_row = summary_row.child(
            text(if expanded { "▾" } else { "▸" })
                .flex_shrink_0()
                .text_size(px(11.0))
                .text_color(faint()),
        );

        let header_row = view()
            .w_full()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .px(px(10.0))
            .pt(px(6.0))
            .pb(px(6.0))
            .child(summary_row)
            .child(
                view()
                    .flex_shrink_0()
                    .px_1()
                    .cursor_pointer()
                    .on_press(move || {
                        active_sig.set(None);
                        expanded_sig.set(true);
                    })
                    .child(text("×").text_size(px(12.0)).text_color(faint())),
            );

        let mut container = view()
            .w_full()
            .border_b_1()
            .border_color(rgba(0xffffff0f))
            .child(header_row);

        if expanded {
            let body: AnyElement = if let Some(ref s) = snap {
                render_todo_snapshot_body(s, true)
            } else {
                let placeholder = if out.trim().is_empty() {
                    "Updating todos…".to_owned()
                } else {
                    out
                };
                view()
                    .w_full()
                    .px(px(10.0))
                    .pb(px(8.0))
                    .child(
                        text(placeholder)
                            .text_size(px(12.0))
                            .line_height(px(17.0))
                            .text_color(faint()),
                    )
                    .into_element()
            };
            container = container.child(scroll().w_full().max_h(px(260.0)).child(body));
        }

        Some(container.into_element())
    })
}

fn walk_action_badge(action: WalkDraftAction) -> View {
    let (label, tone) = match action {
        WalkDraftAction::Enqueue { has_note: true } => ("enqueue note", rgb(theme::current().vars.info)),
        WalkDraftAction::Enqueue { has_note: false } => ("enqueue as-is", rgb(theme::current().vars.info)),
        WalkDraftAction::Skip { is_next: true } => ("next", warning()),
        WalkDraftAction::Skip { is_next: false } => ("skip", warning()),
        WalkDraftAction::Plan => ("plan queue", success()),
        WalkDraftAction::End => ("end walk", muted()),
    };
    view()
        .flex_shrink_0()
        .rounded_full()
        .px_2()
        .py(px(2.0))
        .bg(Rgba { a: 0.18, ..tone })
        .border_1()
        .border_color(Rgba { a: 0.42, ..tone })
        .child(
            text(label)
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(tone),
        )
}

fn walk_action_button(action: WalkDraftAction, on_submit: Rc<dyn Fn()>) -> View {
    match action {
        WalkDraftAction::End => view()
            .flex_shrink_0()
            .h(px(32.0))
            .px_3()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(rgba(0xffffff26))
            .border_1()
            .border_color(rgba(0xffffff3d))
            .cursor_pointer()
            .on_press(move || on_submit())
            .child(
                text("End walk")
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(FG)),
            ),
        _ => {
            let (label, tone) = match action {
                WalkDraftAction::Enqueue { .. } => ("+ Enqueue", rgb(theme::current().vars.info)),
                WalkDraftAction::Skip { is_next: true } => ("Next →", warning()),
                WalkDraftAction::Skip { is_next: false } => ("Skip →", warning()),
                WalkDraftAction::Plan => ("Plan →", success()),
                WalkDraftAction::End => unreachable!(),
            };
            view()
                .flex_shrink_0()
                .h(px(32.0))
                .px_3()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(tone)
                .cursor_pointer()
                .on_press(move || on_submit())
                .child(
                    text(label)
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(move || rgb(theme::current().xterm.background)),
                )
        }
    }
}

/// Floating dark composer box + semantic block cards + inline attachments
/// + circular send/stop button + Bolt block caret matching `src/hub/palette/`.
fn parked_queue_header(
    shell: Shell,
    id: u64,
    live: LiveAgent,
    walk_action: Memo<Option<WalkDraftAction>>,
) -> impl IntoElement {
    let walk_sig = live.parked_walk;
    let overlay_sig = live.parked_overlay;
    let cwd = live.cwd.clone();

    dynamic(move || {
        if let Some(overlay) = overlay_sig.get() {
            let el: AnyElement = match overlay {
                ParkedOverlay::Notice(msg) => view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px(px(10.0))
                    .pt(px(6.0))
                    .pb(px(2.0))
                    .cursor_pointer()
                    .on_press(move || overlay_sig.set(None))
                    .child(
                        text(msg)
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(px(12.0))
                            .line_height(px(17.0))
                            .text_color(muted()),
                    )
                    .into_element(),
                ParkedOverlay::ConfirmClear { count } => {
                    let live_clear = live.clone();
                    let noun = if count == 1 { "item" } else { "items" };
                    view()
                        .w_full()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .px(px(10.0))
                        .pt(px(6.0))
                        .pb(px(4.0))
                        .child(
                            text(format!("Clear {count} queued {noun}?"))
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(px(12.5))
                                .line_height(px(18.0))
                                .text_color(rgb(FG)),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_3()
                                .flex_shrink_0()
                                .child(
                                    view()
                                        .cursor_pointer()
                                        .on_press(move || confirm_clear_parked(&live_clear))
                                        .child(
                                            text("clear")
                                                .text_size(px(12.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(error_tone()),
                                        ),
                                )
                                .child(
                                    view()
                                        .cursor_pointer()
                                        .on_press(move || overlay_sig.set(None))
                                        .child(text("cancel").text_size(px(12.0)).text_color(muted())),
                                ),
                        )
                        .into_element()
                }
                ParkedOverlay::List { items } => {
                    let live_plan = live.clone();
                    let live_resume = live.clone();
                    let can_resume_walk =
                        walk_sig.with(Option::is_none) && live.paused_walk_badge.with(Option::is_some);
                    let count = items.len();
                    let mut list = view().w_full().px(px(10.0)).pt(px(6.0)).pb(px(4.0)).gap(px(8.0));
                    let mut actions = view()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .flex_shrink_0();
                    if can_resume_walk {
                        actions = actions.child(
                            view()
                                .cursor_pointer()
                                .on_press(move || resume_parked_walk(shell, id, &live_resume))
                                .child(
                                    text("resume")
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(muted()),
                                ),
                        );
                    }
                    actions = actions
                        .child(
                            view()
                                .cursor_pointer()
                                .on_press(move || start_parked_plan(shell, id, &live_plan))
                                .child(
                                    text("plan")
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(muted()),
                                ),
                        )
                        .child(
                            view()
                                .cursor_pointer()
                                .on_press(move || {
                                    overlay_sig.set(Some(ParkedOverlay::ConfirmClear { count }))
                                })
                                .child(text("clear").text_size(px(11.5)).text_color(faint())),
                        )
                        .child(
                            view()
                                .cursor_pointer()
                                .on_press(move || overlay_sig.set(None))
                                .child(text("×").text_size(px(13.0)).text_color(faint())),
                        );
                    list = list.child(
                        view()
                            .w_full()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                text(format!("{count} queued"))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(faint()),
                            )
                            .child(actions),
                    );
                    for (idx, item) in items.into_iter().enumerate() {
                        let live_rm = live.clone();
                        let mut item_col = view().w_full().gap(px(2.0)).child(
                            view()
                                .w_full()
                                .flex_row()
                                .items_baseline()
                                .gap_2()
                                .child(
                                    text(format!("{}.", idx + 1))
                                        .w(px(20.0))
                                        .flex_shrink_0()
                                        .text_size(px(11.5))
                                        .text_color(faint()),
                                )
                                .child(
                                    text(item.description.clone())
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .text_size(px(12.5))
                                        .line_height(px(18.0))
                                        .text_color(rgb(FG)),
                                )
                                .child(
                                    view()
                                        .flex_shrink_0()
                                        .px_1()
                                        .cursor_pointer()
                                        .on_press(move || remove_parked_item(&live_rm, idx))
                                        .child(text("×").text_size(px(12.0)).text_color(faint())),
                                ),
                        );
                        if let Some(ctx) = item.display_context() {
                            let target = item
                                .context_ref
                                .as_deref()
                                .and_then(|r| parse_file_target(r, &cwd));
                            if let Some((path, line, col)) = target {
                                let cwd_open = cwd.clone();
                                item_col = item_col.child(
                                    view()
                                        .w_full()
                                        .pl(px(28.0))
                                        .cursor_pointer()
                                        .on_press(move || open_file_in_rivet(shell, &cwd_open, &path, line, col))
                                        .child(
                                            text(ctx)
                                                .text_size(px(11.5))
                                                .line_height(px(16.0))
                                                .text_color(muted()),
                                        ),
                                );
                            } else {
                                item_col = item_col.child(
                                    view().w_full().pl(px(28.0)).child(
                                        text(ctx)
                                            .text_size(px(11.5))
                                            .line_height(px(16.0))
                                            .text_color(muted()),
                                    ),
                                );
                            }
                        }
                        list = list.child(item_col);
                    }
                    scroll().w_full().max_h(px(260.0)).child(list).into_element()
                }
                ParkedOverlay::Sessions { items } => {
                    let now = nsh_core::time::unix_ms() as u64;
                    let mut list = view().w_full().px(px(10.0)).pt(px(6.0)).pb(px(4.0)).gap(px(2.0));
                    list = list.child(
                        view()
                            .w_full()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .pb(px(4.0))
                            .child(
                                text("Resume a session")
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(faint()),
                            )
                            .child(
                                view()
                                    .flex_shrink_0()
                                    .cursor_pointer()
                                    .on_press(move || overlay_sig.set(None))
                                    .child(text("×").text_size(px(13.0)).text_color(faint())),
                            ),
                    );
                    for session in items {
                        let live_pick = live.clone();
                        let title = session
                            .title
                            .unwrap_or_else(|| format!("Untitled · {}", session.session_id.get(..8).unwrap_or(&session.session_id)));
                        let age = session
                            .updated_at_ms
                            .map(|t| format!("{} ago", crate::sidebar::format_age(now.saturating_sub(t))))
                            .unwrap_or_default();
                        let sid = session.session_id;
                        list = list.child(
                            view()
                                .w_full()
                                .flex_row()
                                .items_baseline()
                                .gap_2()
                                .py(px(3.0))
                                .cursor_pointer()
                                .on_press(move || reload_session(shell, id, &live_pick, Some(sid.clone())))
                                .child(
                                    text(title)
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .number_of_lines(1)
                                        .text_size(px(12.5))
                                        .line_height(px(18.0))
                                        .text_color(rgb(FG)),
                                )
                                .child(
                                    text(age)
                                        .flex_shrink_0()
                                        .text_size(px(11.5))
                                        .text_color(faint()),
                                ),
                        );
                    }
                    scroll().w_full().max_h(px(260.0)).child(list).into_element()
                }
            };
            return Some(el);
        }

        let walk = walk_sig.get()?;
        let total = walk.items.len();
        if total == 0 {
            return None;
        }
        let pending_action = walk_action.get();
        let dimming_skip = matches!(pending_action, Some(WalkDraftAction::Skip { .. }));

        if !walk.expanded {
            let idx = walk.cursor.min(total - 1);
            let item = &walk.items[idx];
            let mut header_row = view()
                .w_full()
                .flex_row()
                .items_baseline()
                .gap_2()
                .child(
                    text(format!("{}/{total}", idx + 1))
                        .flex_shrink_0()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(faint()),
                )
                .child(
                    text(item.raw.clone())
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(13.0))
                        .line_height(px(19.0))
                        .text_color(if dimming_skip { muted() } else { rgb(FG) }),
                );
            if let Some(action) = pending_action {
                header_row = header_row.child(walk_action_badge(action));
            }
            let live_expand = live.clone();
            let mut body = view()
                .w_full()
                .px(px(10.0))
                .pt(px(6.0))
                .pb(px(4.0))
                .gap(px(4.0))
                .cursor_pointer()
                .on_press(move || {
                    walk_sig.update(|w| {
                        if let Some(state) = w.as_mut() {
                            state.expanded = true;
                        }
                    });
                    persist_active_walk(shell, id, &live_expand);
                })
                .child(header_row);
            if let Some(ans) = item.answer.as_ref() {
                body = body.child(walk_answer_line(ans));
            }
            return Some(body.into_element());
        }

        let mut list = view().w_full().px(px(10.0)).pt(px(6.0)).pb(px(4.0)).gap(px(10.0));
        for (idx, item) in walk.items.iter().enumerate() {
            let is_current = idx == walk.cursor;
            let is_skipped = matches!(item.answer, Some(WalkAnswer::Skipped));
            let mut item_row = view()
                .w_full()
                .flex_row()
                .items_baseline()
                .gap_2()
                .child(
                    text(format!("{}/{total}", idx + 1))
                        .flex_shrink_0()
                        .text_size(px(11.5))
                        .font_weight(if is_current { FontWeight::BOLD } else { FontWeight::NORMAL })
                        .text_color(if is_current { muted() } else { faint() }),
                )
                .child(
                    text(item.raw.clone())
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(if is_current { px(13.0) } else { px(12.5) })
                        .line_height(if is_current { px(19.0) } else { px(18.0) })
                        .font_weight(if is_current { FontWeight::BOLD } else { FontWeight::NORMAL })
                        .text_color(if is_current {
                            if dimming_skip { muted() } else { rgb(FG) }
                        } else if is_skipped {
                            faint()
                        } else {
                            muted()
                        }),
                );
            if is_current {
                if let Some(action) = pending_action {
                    item_row = item_row.child(walk_action_badge(action));
                }
            }
            let live_click = live.clone();
            let mut row = view()
                .w_full()
                .gap(px(3.0))
                .cursor_pointer()
                .on_press(move || {
                    walk_sig.update(|w| {
                        if let Some(state) = w.as_mut() {
                            if state.cursor == idx {
                                state.expanded = false;
                            } else {
                                state.cursor = idx;
                            }
                        }
                    });
                    persist_active_walk(shell, id, &live_click);
                })
                .child(item_row);
            if let Some(ans) = item.answer.as_ref() {
                row = row.child(walk_answer_line(ans));
            }
            list = list.child(row);
        }
        Some(scroll().w_full().max_h(px(260.0)).child(list).into_element())
    })
}

fn walk_answer_line(answer: &WalkAnswer) -> View {
    match answer {
        WalkAnswer::Queued(desc) => view().w_full().pl(px(28.0)).child(
            text(desc.clone())
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(muted()),
        ),
        WalkAnswer::Skipped => view().w_full().pl(px(28.0)).child(
            text("skipped")
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(faint()),
        ),
    }
}

/// Prefix of Rivet's own composer commands (`@rivet/reload`), kept apart from
/// the harness's `/` slash commands so neither shadows the other.
pub(crate) const RIVET_COMMAND_PREFIX: &str = "@rivet/";

/// Rivet's own composer commands, typed as `@rivet/<name>`.
fn rivet_commands(in_walk: bool) -> Vec<SlashCommand> {
    let cmd = |name: &str, description: &str, hint: Option<&str>| SlashCommand {
        name: name.into(),
        description: description.into(),
        hint: hint.map(Into::into),
    };
    let mut out = vec![
        cmd(
            "q",
            "Park an item for later, or walk a list one item at a time",
            Some("[description | list | plan | clear | resume]"),
        ),
        cmd("reload", "Restart session to reload MCP servers and agent config", None),
        cmd("resume", "Pick a saved session in this directory to resume", None),
        cmd("continue", "Resume the most recent other session in this directory", None),
    ];
    if in_walk {
        out.push(cmd("end", "End the active @rivet/q walk", None));
    }
    out
}

fn composer(
    shell: Shell,
    id: u64,
    live: LiveAgent,
    composer_focus: ComposerFocus,
    should_auto_focus: bool,
) -> impl IntoElement {
    let composer_h = signal(88.0_f32);
    let focused_seg = composer_focus.focused_seg;
    let focused_selection = signal((0_usize, 0_usize));
    let focused_visual = signal(None::<(f32, f32, f32, f32)>);
    let active_input: Rc<RefCell<Option<ActiveInput>>> = Rc::new(RefCell::new(None));
    let sel = signal(0_usize);
    let dismissed = signal(None::<usize>);

    let agent_name = live.agent_name;
    let model = live.model;
    let models = live.models;
    let modes = live.modes;
    let usage = live.usage;
    let mode_menu_open = signal(false);
    let model_menu_open = signal(false);
    let segments = live.composer_segments;
    let attachments = live.attachments;
    let entries = live.entries;
    let queued = live.queued_prompts;
    let prompt_nav = live.prompt_nav;
    let commands = live.commands;
    let status = live.status;
    let question = live.question;
    let parked_walk = live.parked_walk;
    let paused_walk_badge = live.paused_walk_badge;
    let parked_overlay = live.parked_overlay;
    let parked_count = live.parked_count;
    let submit_pulse = live.submit_pulse;
    let cwd_for_keys = live.cwd.clone();
    let cwd_for_queue_keys = live.cwd.clone();
    let cwd_for_branch = live.cwd.clone();
    let branch_live = live.clone();
    let hub_ctx = use_context::<crate::hub::Hub>();
    let initial_focus_id = should_auto_focus
        .then(|| segments.with_untracked(|segs| segs.last().map(|s| s.id)))
        .flatten();

    {
        let last_branch: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
        effect(move || {
            let cur_branch = shell
                .statuses
                .with(|m| m.get(&cwd_for_branch).map(|s| s.branch.clone()));
            let mut prev = last_branch.borrow_mut();
            if *prev != cur_branch {
                *prev = cur_branch;
                refresh_parked_count_async(branch_live.clone());
            }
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

    let any_focused = computed(move || focused_seg.get().is_some());
    let has_blocks = computed(move || segments.with(|segs| segs.len() > 1));

    let menu = computed(move || {
        let v = segments.with(|segs| {
            if segs.len() != 1 {
                return None;
            }
            match &segs[0].kind {
                ComposerSegmentKind::Text { text } => Some(text.get()),
                ComposerSegmentKind::Block { .. } => None,
            }
        })?;
        let at = byte_of(&v, focused_selection.get().0).min(v.len());
        let in_walk = parked_walk.with(Option::is_some);
        commands.with(|cmds| slash_suggestions(&v, at, cmds, in_walk))
    });
    let open = computed(move || {
        let m = menu.get()?;
        (any_focused.get() && !m.items.is_empty() && dismissed.get() != Some(m.from)).then_some(m)
    });
    let question_keys_active = computed(move || {
        if !question.with(Option::is_some)
            || open.get().is_some()
            || mode_menu_open.get()
            || model_menu_open.get()
            || prompt_nav.get().is_some()
        {
            return false;
        }
        if !composer_strictly_empty(segments) {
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
    let prompt_nav_keys_active = computed(move || {
        if prompt_nav.get().is_none()
            || open.get().is_some()
            || mode_menu_open.get()
            || model_menu_open.get()
        {
            return false;
        }
        if shell.panes_overlay.get() {
            return false;
        }
        if hub_ctx.is_some_and(|h| h.palette_focused.get()) {
            return false;
        }
        shell.directory() == cwd_for_queue_keys && shell.shown(&cwd_for_queue_keys) == Some(id)
    });
    let segment_edges = computed(move || {
        let cid = focused_seg.get()?;
        let selection = focused_selection.get();
        let visual = focused_visual.get();
        segments.with(|segs| {
            let idx = segs.iter().position(|s| s.id == cid)?;
            let is_block = matches!(segs[idx].kind, ComposerSegmentKind::Block { .. });
            let (at_top, at_bottom) = segs[idx].text_signal().with(|t| caret_at_segment_edges(t, selection, visual));
            Some((idx, segs.len(), is_block, at_top, at_bottom))
        })
    });
    let can_up_from_composer = computed(move || {
        if !any_focused.get()
            || open.get().is_some()
            || mode_menu_open.get()
            || model_menu_open.get()
            || question_keys_active.get()
            || prompt_nav.get().is_some()
        {
            return false;
        }
        let Some((idx, _, is_block, at_top, _)) = segment_edges.get() else {
            return false;
        };
        if !at_top {
            return false;
        }
        if idx > 0 {
            return true;
        }
        let has_queue = !queued.with(Vec::is_empty);
        let has_sent = has_sent_prompts_tracked(entries);
        has_queue || is_block || has_sent
    });
    let can_down_from_composer = computed(move || {
        if !any_focused.get()
            || open.get().is_some()
            || mode_menu_open.get()
            || model_menu_open.get()
            || question_keys_active.get()
            || prompt_nav.get().is_some()
        {
            return false;
        }
        let Some((idx, len, is_block, _, at_bottom)) = segment_edges.get() else {
            return false;
        };
        at_bottom && (idx + 1 < len || is_block)
    });

    let accept_slash: Rc<dyn Fn(&SlashSuggestion)> = Rc::new({
        let live = live.clone();
        move |item: &SlashSuggestion| {
            let Some(m) = open.get_untracked() else {
                return;
            };
            let seg = segments.with_untracked(|segs| {
                if segs.len() != 1 {
                    return None;
                }
                match &segs[0].kind {
                    ComposerSegmentKind::Text { text } => Some((segs[0].id, *text)),
                    ComposerSegmentKind::Block { .. } => None,
                }
            });
            let Some((seg_id, text_sig)) = seg else {
                return;
            };
            let v = text_sig.get_untracked();
            let at = byte_of(&v, focused_selection.get_untracked().0).min(v.len());
            let next = format!("{}{}{}", &v[..m.from], item.insert, &v[at..]);
            let to = m.from + item.insert.len();
            let units = utf16_of(&next, to);
            text_sig.set(next);
            dismissed.set(Some(m.from));
            sel.set(0);
            request_segment_focus(&live, seg_id, Some(units));
        }
    });

    let send_submit: Rc<dyn Fn()> = Rc::new({
        let live = live.clone();
        move || send_draft(shell, id, &live)
    });
    let handle_escape: Rc<dyn Fn()> = Rc::new({
        let esc_live = live.clone();
        move || {
            if esc_live.prompt_nav.get_untracked().is_some() {
                esc_live.prompt_nav.set(None);
                esc_live.last_question_dismiss_ms.set(nsh_core::time::unix_ms());
            } else if mode_menu_open.get_untracked() {
                mode_menu_open.set(false);
            } else if model_menu_open.get_untracked() {
                model_menu_open.set(false);
            } else if let Some(m) = open.get_untracked() {
                dismissed.set(Some(m.from));
            } else if esc_live.parked_overlay.with_untracked(Option::is_some) {
                esc_live.parked_overlay.set(None);
            } else if esc_live.parked_walk.with_untracked(|w| w.as_ref().is_some_and(|s| s.expanded)) {
                esc_live.parked_walk.update(|w| {
                    if let Some(state) = w.as_mut() {
                        state.expanded = false;
                    }
                });
                persist_active_walk(shell, id, &esc_live);
            } else if esc_live.active_todo_expanded.get_untracked()
                && esc_live
                    .active_todo
                    .get_untracked()
                    .is_some_and(is_todo_tool_anchored_untracked)
            {
                esc_live.active_todo_expanded.set(false);
            } else if question.with_untracked(Option::is_some) {
                dismiss_question(shell, id, &esc_live);
            } else if matches!(status.get_untracked(), AgentStatus::Running | AgentStatus::Permission)
                && (nsh_core::time::unix_ms() - esc_live.last_question_dismiss_ms.get()) > 150.0
            {
                cancel_turn(shell, id, &esc_live);
            }
        }
    });

    let send_btn = send_submit.clone();
    let queue_btn = send_submit.clone();
    let accept_for_keys = accept_slash.clone();
    let accept_for_menu = accept_slash.clone();
    let q_down_live = live.clone();
    let q_up_live = live.clone();
    let q_enter_live = live.clone();
    let q_space_live = live.clone();
    let q_esc_live = live.clone();
    let paste_live = live.clone();
    let drop_live = live.clone();
    let remove_live = live.clone();
    let mode_pick_live = live.clone();
    let model_pick_live = live.clone();
    let tab_live = live.clone();
    let shift_tab_live = live.clone();
    let nav_up_live = live.clone();
    let nav_down_live = live.clone();
    let qn_left_live = live.clone();
    let qn_right_live = live.clone();
    let qn_up_live = live.clone();
    let qn_down_live = live.clone();
    let qn_esc_live = live.clone();
    let qn_enter_live = live.clone();
    let seg_ctx = ComposerCtx {
        shell,
        id,
        live: live.clone(),
        composer_focus,
        focused_seg,
        focused_selection,
        focused_visual,
        active_input: active_input.clone(),
        open,
        sel,
        dismissed,
        mode_menu_open,
        model_menu_open,
        question_keys_active,
        send_submit: send_submit.clone(),
        accept_slash,
        handle_escape,
        initial_focus_id,
    };
    let parked_header_live = live.clone();
    let parked_chip_live = live.clone();
    let resume_chip_live = live.clone();
    let dismiss_chip_live = live.clone();
    let stop_live = live;

    let has_draft = move || composer_has_draft(segments, attachments);
    let walk_action = computed(move || {
        if !parked_walk.with(Option::is_some)
            || attachments.with(|list| list.iter().any(Attachment::shows_in_strip))
        {
            return None;
        }
        let plain = segments.with(|segs| {
            if segs.len() != 1 {
                return None;
            }
            match &segs[0].kind {
                ComposerSegmentKind::Text { text } => Some(text.get()),
                ComposerSegmentKind::Block { .. } => None,
            }
        })?;
        parked_queue::walk_draft_action(&plain, true)
    });
    let can_submit = move || {
        if !has_draft() {
            return false;
        }
        if status.get() != AgentStatus::Exited {
            return true;
        }
        if walk_action.get().is_some() {
            return true;
        }
        attachments.with(Vec::is_empty)
            && segments.with(|segs| {
                segs.len() == 1
                    && match &segs[0].kind {
                        ComposerSegmentKind::Text { text } => text.with(|t| {
                            parse_session_command(t).is_some() || parked_queue::parse_command(t, false).is_some()
                        }),
                        ComposerSegmentKind::Block { .. } => false,
                    }
            })
    };
    let is_busy = move || matches!(status.get(), AgentStatus::Running | AgentStatus::Permission);

    // Intercept Cmd+V while any composer input has focus. Leave Cmd+Enter
    // unbound so the app-level `hints.activate` keybinding (⌘⏎) still works.
    {
        let active_paste = active_input.clone();
        effect(move || {
            if !any_focused.get() {
                return;
            }
            let live = paste_live.clone();
            let active_paste = active_paste.clone();
            on_key_with("cmd+v", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                let live = live.clone();
                let target = active_paste.borrow().clone();
                spawn(async move {
                    handle_paste(&live, target).await;
                });
            });
        });
    }

    // Tab / Shift+Tab cycle keyboard focus between composer segments when semantic blocks exist.
    effect(move || {
        if !any_focused.get()
            || !has_blocks.get()
            || open.get().is_some()
            || mode_menu_open.get()
            || model_menu_open.get()
            || prompt_nav.get().is_some()
        {
            return;
        }
        let live_next = tab_live.clone();
        on_key_with("tab", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
            let cur = focused_seg.get_untracked();
            let next_id = segments.with_untracked(|segs| {
                if segs.len() < 2 {
                    return None;
                }
                let pos = cur.and_then(|cid| segs.iter().position(|s| s.id == cid)).unwrap_or(0);
                Some(segs[(pos + 1) % segs.len()].id)
            });
            if let Some(target_id) = next_id {
                request_segment_focus(&live_next, target_id, None);
            }
        });
        let live_prev = shift_tab_live.clone();
        on_key_with("shift+tab", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
            let cur = focused_seg.get_untracked();
            let prev_id = segments.with_untracked(|segs| {
                if segs.len() < 2 {
                    return None;
                }
                let pos = cur.and_then(|cid| segs.iter().position(|s| s.id == cid)).unwrap_or(0);
                Some(segs[(pos + segs.len() - 1) % segs.len()].id)
            });
            if let Some(target_id) = prev_id {
                request_segment_focus(&live_prev, target_id, None);
            }
        });
    });

    // Up / Down arrows move across semantic blocks and up from the chat composer into queued and sent prompts.
    effect(move || {
        if !can_up_from_composer.get() {
            return;
        }
        let live_up = nav_up_live.clone();
        on_key_with("up", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            if let Some(cid) = focused_seg.get_untracked() {
                navigate_composer_up(&live_up, cid);
            }
        });
    });
    effect(move || {
        if !can_down_from_composer.get() {
            return;
        }
        let live_down = nav_down_live.clone();
        on_key_with("down", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            if let Some(cid) = focused_seg.get_untracked() {
                navigate_composer_down(&live_down, cid);
            }
        });
    });

    // Keyboard navigation while highlighting a queued or sent prompt (Up/Down move between prompts,
    // Left/Right cycle Edit/Steer/Force/Send/Cancel on queued prompts, Enter edits or runs action, Esc returns to chat).
    effect(move || {
        if !prompt_nav_keys_active.get() {
            return;
        }
        let live_left = qn_left_live.clone();
        on_key_with("left", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            move_queue_action(&live_left, -1);
        });
        let live_right = qn_right_live.clone();
        on_key_with("right", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            move_queue_action(&live_right, 1);
        });
        let live_up = qn_up_live.clone();
        on_key_with("up", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            move_prompt_nav_vertical(&live_up, -1);
        });
        let live_down = qn_down_live.clone();
        on_key_with("down", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            if !move_prompt_nav_vertical(&live_down, 1) && !any_focused.get_untracked() {
                if let Some(first_id) = segments.with_untracked(|segs| segs.first().map(|s| s.id)) {
                    request_segment_focus(&live_down, first_id, Some(0));
                }
            }
        });
        let live_esc = qn_esc_live.clone();
        on_key_with("escape", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
            live_esc.prompt_nav.set(None);
            live_esc.last_question_dismiss_ms.set(nsh_core::time::unix_ms());
        });
        if !any_focused.get() {
            let live_enter = qn_enter_live.clone();
            on_key_with("enter", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                activate_prompt_nav(shell, id, &live_enter);
            });
        }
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
        let accept_key = accept_for_keys.clone();
        on_key_with("tab", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
            if let Some(m) = open.get_untracked() {
                let item = m.items[sel.get_untracked().min(m.items.len() - 1)].clone();
                accept_key(&item);
            }
        });
        on_key_with("escape", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
            if let Some(m) = open.get_untracked() {
                dismissed.set(Some(m.from));
            }
        });
    });

    // Dismiss mode / model pickers on Escape.
    effect(move || {
        if !mode_menu_open.get() && !model_menu_open.get() {
            return;
        }
        on_key_with("escape", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
            mode_menu_open.set(false);
            model_menu_open.set(false);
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
        if !any_focused.get() {
            let live_enter = q_enter_live.clone();
            on_key_with("enter", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                activate_question_cursor(shell, id, &live_enter);
            });
        }
    });

    let active_drop = active_input;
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
            let target = active_drop.borrow().clone();
            for uri in &ev.uris {
                attach_image_file_uri(&drop_live, target.as_ref(), uri);
            }
        })
        .child(dynamic(move || {
            let action = walk_action.get()?;
            let (border_alpha, bg_alpha, tone) = match action {
                WalkDraftAction::Enqueue { .. } => (0.55_f32, 0.08_f32, rgb(theme::current().vars.info)),
                WalkDraftAction::Skip { .. } => (0.48_f32, 0.06_f32, warning()),
                WalkDraftAction::Plan => (0.52_f32, 0.07_f32, success()),
                WalkDraftAction::End => (0.28_f32, 0.04_f32, rgb(FG)),
            };
            Some(
                view()
                    .absolute()
                    .inset_0()
                    .rounded(px(RADIUS))
                    .border_1()
                    .border_color(Rgba { a: border_alpha, ..tone })
                    .bg(Rgba { a: bg_alpha, ..tone })
                    .pointer_events(PointerEvents::None),
            )
        }))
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
        .child(when(move || model_menu_open.get() && open.get().is_none(), move || {
            let live_pick = model_pick_live.clone();
            view()
                .absolute()
                .bottom(move || px(composer_h.get() + 6.0))
                .left_0()
                .right_0()
                .max_w(px(440.0))
                .rounded(px(RADIUS))
                .overflow_hidden()
                .bg(move || ui_theme().popover)
                .border_1()
                .border_color(move || ui_theme().border)
                .child(
                    scroll()
                        .max_h(px(280.0))
                        .child(dynamic(move || {
                            let m = models.get()?;
                            let cur = m.current_id.clone();
                            let config_id = (!m.config_id.is_empty()).then_some(m.config_id.clone());
                            let mut col = view().w_full();
                            for opt in m.available {
                                let active = !cur.is_empty() && opt.id == cur;
                                let opt_id = opt.id.clone();
                                let cid = config_id.clone();
                                let live_opt = live_pick.clone();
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
                                        .cursor_pointer()
                                        .bg(move || {
                                            if active { ui_theme().accent } else { ui_theme().popover.opacity(0.0) }
                                        })
                                        .hover(|s| s.bg(rgba(0xffffff14)))
                                        .on_press_down(move || {
                                            model_menu_open.set(false);
                                            set_model(&live_opt, cid.as_deref(), &opt_id);
                                        })
                                        .child(
                                            text(if active { "✓" } else { " " })
                                                .w(px(12.0))
                                                .flex_shrink_0()
                                                .text_size(px(11.0))
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(move || rgb(theme::current().vars.accent)),
                                        )
                                        .child(body),
                                );
                            }
                            Some(col)
                        })),
                )
        }))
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
            let accept_menu = accept_for_menu.clone();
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
                        .child(each(items, |s| s.insert.clone(), move |item, i| {
                            let accept_row = accept_menu.clone();
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .px_3()
                                .py(px(6.0))
                                .bg(move || if sel.get() == i.get() { ui_theme().accent } else { ui_theme().popover.opacity(0.0) })
                                .on_mouse_enter(move |_: &_| sel.set(i.get_untracked()))
                                .on_press_down(move || accept_row(&item.get_untracked()))
                                .child(
                                    text(move || item.get().insert.trim_end().to_owned())
                                        .font_family(terminals::font_family())
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .number_of_lines(1)
                                        .flex_shrink_0()
                                        .text_color(move || {
                                            let vars = theme::current().vars;
                                            let tone = item.with(|i| {
                                                let ins = i.insert.trim_end();
                                                if ins.eq_ignore_ascii_case("@skip") || ins.eq_ignore_ascii_case("@next") {
                                                    warning()
                                                } else if ins.eq_ignore_ascii_case("@plan") {
                                                    success()
                                                } else if ins.eq_ignore_ascii_case("@end") {
                                                    muted()
                                                } else if ins.starts_with(RIVET_COMMAND_PREFIX)
                                                    || ins.eq_ignore_ascii_case("@q")
                                                {
                                                    rgb(vars.info)
                                                } else {
                                                    rgb(vars.accent)
                                                }
                                            });
                                            Hsla::from(tone)
                                        }),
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
        .child(active_todo_header(parked_header_live.clone()))
        .child(parked_queue_header(shell, id, parked_header_live, walk_action))
        .child(
            scroll()
                .w_full()
                .max_h(px(340.0))
                .child(
                    view()
                        .w_full()
                        .gap(px(6.0))
                        .child(each(
                            move || segments.get(),
                            |s| s.id,
                            move |item, _| {
                                let seg = item.get_untracked();
                                match seg.kind {
                                    ComposerSegmentKind::Text { text } => {
                                        composer_text_segment(seg_ctx.clone(), seg.id, text)
                                    }
                                    ComposerSegmentKind::Block { tag, content } => {
                                        composer_semantic_card(seg_ctx.clone(), seg.id, tag, content)
                                    }
                                }
                            },
                        )),
                ),
        )
        .child(when(
            move || attachments.with(|list| list.iter().any(Attachment::shows_in_strip)),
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
                            let ms = models.get();
                            let selectable = ms.as_ref().is_some_and(|m| {
                                m.available.len() >= 2 || (!m.available.is_empty() && m.current_id.is_empty())
                            });
                            if selectable {
                                let ms = ms?;
                                let current_label = model
                                    .get()
                                    .or_else(|| ms.current_name().map(str::to_owned));
                                let unselected = current_label.is_none();
                                let label = format!("{} ▾", current_label.unwrap_or_else(|| "Select model".into()));
                                let tone = if unselected { warning() } else { muted() };
                                let enabled = !matches!(status.get(), AgentStatus::Starting | AgentStatus::Exited);
                                return Some(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .min_w(px(0.0))
                                        .rounded_full()
                                        .px_2()
                                        .py(px(4.0))
                                        .bg(move || {
                                            if model_menu_open.get() { rgba(0xffffff38) } else { rgba(0xffffff24) }
                                        })
                                        .hover(|s| s.bg(rgba(0xffffff33)))
                                        .cursor_pointer()
                                        .opacity(if enabled { 1.0_f32 } else { 0.5_f32 })
                                        .on_press(move || {
                                            if enabled {
                                                mode_menu_open.set(false);
                                                model_menu_open.update(|v| *v = !*v);
                                            }
                                        })
                                        .child(text("◈").flex_shrink(0.0).text_size(px(10.0)).text_color(tone))
                                        .child(
                                            text(label)
                                                .min_w(px(0.0))
                                                .number_of_lines(1)
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(tone),
                                        ),
                                );
                            }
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
                                            model_menu_open.set(false);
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
                        .child(context_usage_chip(usage, model, models))
                        .child(dynamic(move || {
                            let count = parked_count.get();
                            if count == 0 {
                                return None;
                            }
                            let live_chip = parked_chip_live.clone();
                            let active = parked_overlay.with(|o| matches!(o, Some(ParkedOverlay::List { .. })));
                            Some(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .rounded_full()
                                    .px_2()
                                    .py(px(4.0))
                                    .bg(if active { rgba(0xffffff38) } else { rgba(0xffffff1a) })
                                    .hover(|s| s.bg(rgba(0xffffff2e)))
                                    .cursor_pointer()
                                    .on_press(move || toggle_parked_list(&live_chip))
                                    .child(
                                        text(format!("q · {count}"))
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(if active { rgb(FG) } else { muted() }),
                                    ),
                            )
                        }))
                        .child(dynamic(move || {
                            if parked_walk.with(Option::is_some) {
                                return None;
                            }
                            let (cur, total) = paused_walk_badge.get()?;
                            let live_resume = resume_chip_live.clone();
                            let live_dismiss = dismiss_chip_live.clone();
                            Some(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .rounded_full()
                                    .bg(rgba(0xffffff1a))
                                    .child(
                                        view()
                                            .pl_2()
                                            .pr_1()
                                            .py(px(4.0))
                                            .rounded_full()
                                            .hover(|s| s.bg(rgba(0xffffff24)))
                                            .cursor_pointer()
                                            .on_press(move || resume_parked_walk(shell, id, &live_resume))
                                            .child(
                                                text(format!("resume q · {cur}/{total}"))
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(muted()),
                                            ),
                                    )
                                    .child(
                                        view()
                                            .pl(px(2.0))
                                            .pr_2()
                                            .py(px(4.0))
                                            .rounded_full()
                                            .hover(|s| s.bg(rgba(0xffffff24)))
                                            .cursor_pointer()
                                            .on_press(move || dismiss_paused_walk(shell, id, &live_dismiss))
                                            .child(
                                                text("×")
                                                    .text_size(px(10.5))
                                                    .text_color(faint()),
                                            ),
                                    ),
                            )
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .flex_shrink_0()
                        .child(dynamic(move || {
                            if !is_busy() || !has_draft() {
                                return None;
                            }
                            let queue_btn = queue_btn.clone();
                            let btn = if let Some(action) = walk_action.get() {
                                walk_action_button(action, queue_btn)
                            } else {
                                view()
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
                                    )
                            };
                            if !reduce_motion() {
                                let p = animated_value(0.0);
                                let s = p.interpolate(&[0.0, 1.0], &[0.82, 1.0]);
                                let _ = p.timing(1.0, 150.0, Easing::Bezier(0.16, 1.0, 0.3, 1.0));
                                cleanup(move || p.stop());
                                Some(btn.bind_opacity(&p).bind_scale(&s).into_element())
                            } else {
                                Some(btn.into_element())
                            }
                        }))
                        .child(dynamic(move || {
                            if !is_busy() {
                                if let Some(action) = walk_action.get() {
                                    return walk_action_button(action, send_btn.clone())
                                        .bind_scale(&btn_scale)
                                        .into_element();
                                }
                            }
                            let send_btn = send_btn.clone();
                            let stop_live = stop_live.clone();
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
                                        .text_color(move || {
                                            if is_busy() {
                                                rgb(FG)
                                            } else {
                                                rgb(theme::current().xterm.background)
                                            }
                                        }),
                                )
                                .into_element()
                        })),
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
    focused: Memo<bool>,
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

/// Compact Markdown styles for an expanded subagent card's response section.
fn subagent_markdown_styles(shell: Shell) -> TextViewStyles {
    let v = theme::current().vars;
    let sz = (shell.font_size_tracked() - 1.0).max(11.0);
    let mut styles = markdown_styles();
    let root = ElementStyle::default()
        .with(StyleKey::FontFamily, PropertyValue::FontFamily(Some(FontFamily::new(terminals::font_family()))))
        .with(StyleKey::Color, PropertyValue::Color(Some(rgb(v.fg).into())))
        .with(StyleKey::FontSize, PropertyValue::FontSize(Some(px(sz)), None));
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
            move || attachments.with(|list| list.iter().filter(|a| a.shows_in_strip()).cloned().collect::<Vec<_>>()),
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
                    AttachmentKind::Link { .. } => tile,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CommandSpanTone {
    Harness,
    Rivet,
    WalkSkip,
    WalkPlan,
    WalkEnd,
}

/// Byte range of a leading command token, the harness's `/command` or Rivet's
/// own `@rivet/command`, and whether it is Rivet's.
#[cfg(test)]
fn leading_command_span(body: &str) -> Option<(usize, usize, bool)> {
    leading_command_span_in(body, false).map(|(s, e, tone)| (s, e, tone != CommandSpanTone::Harness))
}

/// Byte range and visual tone of a leading command token in `body`.
/// In `@rivet/q` walk mode, also recognizes the short `@q`, `@skip`, `@next`,
/// `@plan`, and `@end` prefixes.
fn leading_command_span_in(body: &str, in_walk: bool) -> Option<(usize, usize, CommandSpanTone)> {
    let lead = body.len() - body.trim_start_matches([' ', '\t']).len();
    let token = &body[lead..];
    if in_walk {
        if let Some(after_q) = token.strip_prefix("@q").or_else(|| token.strip_prefix("@Q")) {
            if after_q.is_empty() || after_q.starts_with(char::is_whitespace) {
                return Some((lead, lead + 2, CommandSpanTone::Rivet));
            }
        }
        let word_end = token.find(char::is_whitespace).unwrap_or(token.len());
        let word = &token[..word_end];
        if token[word_end..].trim().is_empty() {
            if word.eq_ignore_ascii_case("@skip") || word.eq_ignore_ascii_case("@next") {
                return Some((lead, lead + word_end, CommandSpanTone::WalkSkip));
            }
            if word.eq_ignore_ascii_case("@plan") {
                return Some((lead, lead + word_end, CommandSpanTone::WalkPlan));
            }
            if word.eq_ignore_ascii_case("@end") {
                return Some((lead, lead + word_end, CommandSpanTone::WalkEnd));
            }
        }
    }
    let (prefix_len, rest, tone) = match token.strip_prefix('/') {
        Some(rest) => (1, rest, CommandSpanTone::Harness),
        None => (RIVET_COMMAND_PREFIX.len(), strip_rivet_prefix(token)?, CommandSpanTone::Rivet),
    };
    let cmd_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
    (cmd_len > 0).then_some((lead, lead + prefix_len + cmd_len, tone))
}

/// Paints a user message with `[Image #N]`, `[Note: ...]`, and inline link chip
/// (`[↗ ...]`) tags styled as subtle themed pills. Pass `line_height: None` in
/// the composer backdrop so it matches multiline `input()`'s natural line
/// metrics on macOS.
fn paint_tagged_text(
    body: &str,
    font_size: f32,
    line_height: Option<f32>,
    max_lines: Option<u32>,
    links: &[(String, String)],
    on_open_link: Option<&Rc<dyn Fn(String)>>,
) -> AnyElement {
    paint_tagged_text_in(body, font_size, line_height, max_lines, links, on_open_link, false)
}

fn paint_tagged_text_in(
    body: &str,
    font_size: f32,
    line_height: Option<f32>,
    max_lines: Option<u32>,
    links: &[(String, String)],
    on_open_link: Option<&Rc<dyn Fn(String)>>,
    in_walk: bool,
) -> AnyElement {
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
    // Highlight a leading command token in the composer and sent user bubbles:
    // the harness's `/command` in accent, Rivet's `@rivet/command` / walk `@q` in info,
    // and walk `@skip` / `@next` in warning.
    if let Some((lead, end, tone)) = leading_command_span_in(body, in_walk) {
        if lead > 0 {
            out = out.child(body[..lead].to_owned());
        }
        let c = match tone {
            CommandSpanTone::Harness => rgb(v.accent),
            CommandSpanTone::Rivet => rgb(v.info),
            CommandSpanTone::WalkSkip => warning(),
            CommandSpanTone::WalkPlan => success(),
            CommandSpanTone::WalkEnd => muted(),
        };
        out = out.child(
            text(body[lead..end].to_owned())
                .text_color(c)
                .font_weight(FontWeight::MEDIUM)
                .bg(Rgba { a: 0.20, ..c })
                .rounded(px(5.0)),
        );
        pos = end;
    }
    while let Some(rel) = body[pos..].find('[') {
        let start = pos + rel;
        if let Some(close) = body[start + 1..].find(']') {
            let end = start + 1 + close + 1;
            let tok = &body[start..end];
            let link_url = links
                .iter()
                .find(|(tag, _)| tag == tok)
                .map(|(_, url)| url.as_str());
            let pill_tone = if tok.starts_with("[Image #") {
                Some((v.info, 0.24_f32))
            } else if tok.starts_with("[Note: ") {
                Some((v.accent, 0.24_f32))
            } else if link_url.is_some() {
                Some((v.info, 0.20_f32))
            } else {
                None
            };
            if let Some((hex, alpha)) = pill_tone {
                if start > pos {
                    out = out.child(body[pos..start].to_owned());
                }
                let c = rgb(hex);
                let mut pill = text(tok.to_owned())
                    .text_color(c)
                    .font_weight(FontWeight::MEDIUM)
                    .bg(Rgba { a: alpha, ..c })
                    .rounded(px(5.0));
                if let (Some(url), Some(open)) = (link_url, on_open_link) {
                    let open = open.clone();
                    let target = url.to_owned();
                    let tip = url.to_owned();
                    pill = pill
                        .cursor_pointer()
                        .tooltip(
                            view()
                                .max_w(px(420.0))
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
                        .on_press(move || open(target.clone()));
                }
                out = out.child(pill);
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

async fn handle_paste(live: &LiveAgent, active: Option<ActiveInput>) {
    if let Some(img) = clipboard_image().await {
        if let Some((mime, data)) = parse_data_uri(&img.url) {
            attach_image(live, active.as_ref(), img.url, mime, data);
            return;
        }
    }
    let files = clipboard_files().await;
    let mut attached_any = false;
    for uri in files {
        if attach_image_file_uri(live, active.as_ref(), &uri) {
            attached_any = true;
        }
    }
    if attached_any {
        return;
    }
    let pasted = clipboard_string().await;
    if !pasted.is_empty() {
        paste_text_into_composer(live, active.as_ref(), &pasted);
    }
}

fn paste_text_into_composer(live: &LiveAgent, active: Option<&ActiveInput>, pasted: &str) {
    if let Some(url) = standalone_url(pasted) {
        let tag = register_link_attachment(live, url);
        if let Some(inp) = active {
            let sel = inp.selection.get_untracked();
            let (start, end) = (sel.0.min(sel.1), sel.0.max(sel.1));
            let mut new_pos = start;
            inp.text.update(|d| {
                let a = byte_of(d, start).min(d.len());
                let b = byte_of(d, end).min(d.len());
                let add_space = d[b..].is_empty()
                    && !d[..a].ends_with(|c: char| matches!(c, '(' | '[' | '{' | '<' | '"' | '\''));
                let insert = if add_space { format!("{tag} ") } else { tag.clone() };
                d.replace_range(a..b, &insert);
                new_pos = start + insert.encode_utf16().count();
            });
            inp.selection.set((new_pos, new_pos));
            inp.force_sel.set((new_pos as u32, new_pos as u32));
        } else if let Some((_, trailing)) = composer_trailing_text_signal(live) {
            trailing.update(|d| insert_tag_at_end(d, &tag));
        }
        prune_removed_tags(live);
        return;
    }
    let (chipified, _) = chipify_links_in_text(live, pasted);
    if let Some(inp) = active {
        let sel = inp.selection.get_untracked();
        insert_text_at_selection(inp.text, sel, inp.selection, inp.force_sel, &chipified);
    } else if let Some((_, trailing)) = composer_trailing_text_signal(live) {
        trailing.update(|d| d.push_str(&chipified));
    }
    prune_removed_tags(live);
}

fn apply_link_aware_text_change(
    live: &LiveAgent,
    text_sig: Signal<String>,
    selection: Signal<(usize, usize)>,
    force_sel: Signal<(u32, u32)>,
    prev: &str,
    next: &str,
    sel_before: (usize, usize),
) {
    let caret_before = (sel_before.0 == sel_before.1).then(|| byte_of(prev, sel_before.0));
    if let Some(caret) = caret_before {
        let deleted = live
            .attachments
            .with_untracked(|list| detect_atomic_link_delete(prev, next, Some(caret), list));
        if let Some((rewritten, new_caret)) = deleted {
            let pos = utf16_of(&rewritten, new_caret);
            text_sig.set(rewritten);
            selection.set((pos as usize, pos as usize));
            force_sel.set((pos, pos));
            prune_removed_tags(live);
            return;
        }
    }
    if let Some(trigger) = detect_typed_link_trigger(prev, next, caret_before) {
        let tag = register_link_attachment(live, &trigger.url);
        let rewritten = format!("{}{}{}", &next[..trigger.url_start], tag, &next[trigger.url_end..]);
        let new_caret = trigger.url_start + tag.len() + (trigger.caret_after_ws - trigger.url_end);
        let pos = utf16_of(&rewritten, new_caret);
        text_sig.set(rewritten);
        selection.set((pos as usize, pos as usize));
        force_sel.set((pos, pos));
        prune_removed_tags(live);
        return;
    }
    if let Some((ins_start, ins_end)) = detect_pasted_links_edit(prev, next) {
        let inserted = &next[ins_start..ins_end];
        let (chipified, changed) = if let Some(url) = standalone_url(inserted) {
            let tag = register_link_attachment(live, url);
            let before = &next[..ins_start];
            let after = &next[ins_end..];
            let add_space =
                after.is_empty() && !before.ends_with(|c: char| matches!(c, '(' | '[' | '{' | '<' | '"' | '\''));
            let snippet = if add_space { format!("{tag} ") } else { tag };
            (snippet, true)
        } else {
            chipify_links_in_text(live, inserted)
        };
        if changed {
            let rewritten = format!("{}{}{}", &next[..ins_start], chipified, &next[ins_end..]);
            let new_caret = ins_start + chipified.len();
            let pos = utf16_of(&rewritten, new_caret);
            text_sig.set(rewritten);
            selection.set((pos as usize, pos as usize));
            force_sel.set((pos, pos));
            prune_removed_tags(live);
            return;
        }
    }
    text_sig.set(next.to_owned());
    prune_removed_tags(live);
}

fn attach_image(
    live: &LiveAgent,
    active: Option<&ActiveInput>,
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
    if let Some(inp) = active {
        let sel = inp.selection.get_untracked();
        insert_text_at_selection(inp.text, sel, inp.selection, inp.force_sel, &snippet);
    } else if let Some((_, trailing)) = composer_trailing_text_signal(live) {
        trailing.update(|d| insert_tag_at_end(d, &tag));
    }
}

fn attach_image_file_uri(live: &LiveAgent, active: Option<&ActiveInput>, uri: &str) -> bool {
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
    if let Some(inp) = active {
        let sel = inp.selection.get_untracked();
        let (start, end) = (sel.0.min(sel.1), sel.0.max(sel.1));
        let mut new_pos = start;
        inp.text.update(|d| {
            let a = byte_of(d, start).min(d.len());
            let b = byte_of(d, end).min(d.len());
            let lead = if a > 0 && !d[..a].ends_with(char::is_whitespace) { " " } else { "" };
            let insert = format!("{lead}{tag} ");
            d.replace_range(a..b, &insert);
            new_pos = start + insert.encode_utf16().count();
        });
        inp.selection.set((new_pos, new_pos));
        inp.force_sel.set((new_pos as u32, new_pos as u32));
    } else if let Some((_, trailing)) = composer_trailing_text_signal(live) {
        trailing.update(|d| insert_tag_at_end(d, &tag));
    }
    true
}

fn insert_text_at_selection(
    target: Signal<String>,
    sel: (usize, usize),
    selection: Signal<(usize, usize)>,
    force_sel: Signal<(u32, u32)>,
    insert: &str,
) {
    let (start, end) = (sel.0.min(sel.1), sel.0.max(sel.1));
    let mut new_pos = start;
    target.update(|d| {
        let a = byte_of(d, start).min(d.len());
        let b = byte_of(d, end).min(d.len());
        d.replace_range(a..b, insert);
        new_pos = start + insert.encode_utf16().count();
    });
    selection.set((new_pos, new_pos));
    force_sel.set((new_pos as u32, new_pos as u32));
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
        live.composer_segments.with_untracked(|segs| {
            for seg in segs {
                let sig = seg.text_signal();
                if sig.with_untracked(|d| d.contains(&tag)) {
                    sig.update(|d| remove_tag_from_draft(d, &tag));
                }
            }
        });
    }
}

fn prune_removed_tags(live: &LiveAgent) {
    let stale = live
        .attachments
        .with_untracked(|list| list.iter().any(|a| !composer_contains_untracked(live, &a.tag)));
    if stale {
        live.attachments
            .update(|list| list.retain(|a| composer_contains_untracked(live, &a.tag)));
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct TypedLinkTrigger {
    url_start: usize,
    url_end: usize,
    url: String,
    caret_after_ws: usize,
}

fn has_http_scheme_prefix(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if b.len() >= 8 && b[..8].eq_ignore_ascii_case(b"https://") {
        Some(8)
    } else if b.len() >= 7 && b[..7].eq_ignore_ascii_case(b"http://") {
        Some(7)
    } else {
        None
    }
}

fn contains_http_scheme(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 7 <= bytes.len() {
        if (bytes[i] == b'h' || bytes[i] == b'H') && has_http_scheme_prefix(&s[i..]).is_some() {
            return true;
        }
        i += 1;
    }
    false
}

fn is_url_stop_char(c: char) -> bool {
    c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"' | '\'' | '`' | '{' | '}' | '|' | '\\' | '^')
}

fn is_valid_url_authority(authority: &str) -> bool {
    if authority.is_empty() {
        return false;
    }
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if host_port.is_empty() {
        return false;
    }
    let host = if host_port.starts_with('[') {
        let Some(end) = host_port.find(']') else {
            return false;
        };
        let rest = &host_port[end + 1..];
        if !rest.is_empty() {
            let Some(port) = rest.strip_prefix(':') else {
                return false;
            };
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
        }
        &host_port[1..end]
    } else {
        match host_port.rsplit_once(':') {
            Some((h, port)) if !h.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
            Some((_, _)) => return false,
            None => host_port,
        }
    };
    !host.is_empty()
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host.bytes().any(|b| b.is_ascii_alphanumeric())
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'_'))
}

/// Scans an `http://` or `https://` URL starting at `start` in `s`, trimming
/// trailing sentence punctuation and unmatched closing brackets/parens.
/// Returns the end byte offset in `s` when valid.
fn extract_url_end(s: &str, start: usize) -> Option<usize> {
    let slice = &s[start..];
    let scheme_len = has_http_scheme_prefix(slice)?;
    let mut rel_end = scheme_len;
    for (i, c) in slice[scheme_len..].char_indices() {
        if is_url_stop_char(c) {
            break;
        }
        rel_end = scheme_len + i + c.len_utf8();
    }
    let mut cand = &slice[..rel_end];
    loop {
        let before = cand.len();
        cand = cand.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?'));
        if cand.ends_with(')') {
            let opens = cand.bytes().filter(|&b| b == b'(').count();
            let closes = cand.bytes().filter(|&b| b == b')').count();
            if closes > opens {
                cand = &cand[..cand.len() - 1];
            }
        }
        if cand.ends_with(']') {
            let opens = cand.bytes().filter(|&b| b == b'[').count();
            let closes = cand.bytes().filter(|&b| b == b']').count();
            if closes > opens {
                cand = &cand[..cand.len() - 1];
            }
        }
        if cand.len() == before {
            break;
        }
    }
    if cand.len() <= scheme_len {
        return None;
    }
    let after_scheme = &cand[scheme_len..];
    let auth_end = after_scheme.find(['/', '?', '#']).unwrap_or(after_scheme.len());
    if !is_valid_url_authority(&after_scheme[..auth_end]) {
        return None;
    }
    Some(start + cand.len())
}

/// Returns the trimmed URL when `s` consists solely of a single standalone `http(s)://` URL.
fn standalone_url(s: &str) -> Option<&str> {
    let trimmed = s.trim();
    let end = extract_url_end(trimmed, 0)?;
    (end == trimmed.len()).then_some(trimmed)
}

fn is_url_preceding_boundary(s: &str, start: usize) -> bool {
    if start == 0 {
        return true;
    }
    if s[..start].ends_with("](") {
        return false;
    }
    let Some(prev) = s[..start].chars().next_back() else {
        return true;
    };
    prev.is_whitespace() || matches!(prev, '(' | '[' | '<' | '"' | '\'' | ',' | ';' | ':')
}

/// Finds non-overlapping `http(s)://` URL byte ranges in `s`, skipping fenced
/// code blocks, inline backtick spans, and Markdown inline links (`](url)`).
fn find_urls_in_text(s: &str) -> Vec<(usize, usize)> {
    if !contains_http_scheme(s) {
        return Vec::new();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let after_open = i + ticks;
            let fence = &s[i..after_open];
            if let Some(rel_close) = s[after_open..].find(fence) {
                i = after_open + rel_close + ticks;
            } else {
                break;
            }
            continue;
        }
        if (bytes[i] == b'h' || bytes[i] == b'H')
            && has_http_scheme_prefix(&s[i..]).is_some()
            && is_url_preceding_boundary(s, i)
        {
            if let Some(end) = extract_url_end(s, i) {
                out.push((i, end));
                i = end;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    out
}

fn truncate_chars_ellipsis(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    if max_chars <= 1 {
        return "…".into();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// Formats a compact, readable inline chip label for an `http(s)://` URL.
fn format_link_chip_label(url: &str) -> String {
    const MAX_LABEL: usize = 32;
    let Some((scheme, rest)) = url.split_once("://") else {
        return truncate_chars_ellipsis(url, MAX_LABEL);
    };
    let is_https = scheme.eq_ignore_ascii_case("https");
    let is_http = scheme.eq_ignore_ascii_case("http");
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = (&rest[..auth_end], &rest[auth_end..]);
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    let path = &tail[..path_end];

    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (raw_host, port) = if host_port.starts_with('[') {
        if let Some(close) = host_port.find(']') {
            let p = host_port[close + 1..].strip_prefix(':');
            (&host_port[..=close], p)
        } else {
            (host_port, None)
        }
    } else {
        match host_port.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() && !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (h, Some(p)),
            _ => (host_port, None),
        }
    };
    let host_lower = raw_host.to_ascii_lowercase();
    let host = host_lower.strip_prefix("www.").unwrap_or(&host_lower);
    let keep_port = port.filter(|&p| !((is_http && p == "80") || (is_https && p == "443")));
    let host_display = match keep_port {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    };

    // GitHub PRs: `https://github.com/org/repo/pull/42...` -> `PR #42`
    if let Some(at) = path.find("/pull/") {
        let after = &path[at + 6..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        let rest_after = &after[digits.len()..];
        if !digits.is_empty() && (rest_after.is_empty() || rest_after.starts_with('/')) {
            return format!("PR #{digits}");
        }
    }

    // GitHub Issues: `https://github.com/org/repo/issues/42...` -> `Issue #42`
    if (host == "github.com" || host.starts_with("github.")) && path.contains("/issues/") {
        if let Some(at) = path.find("/issues/") {
            let after = &path[at + 8..];
            let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
            let rest_after = &after[digits.len()..];
            if !digits.is_empty() && (rest_after.is_empty() || rest_after.starts_with('/')) {
                return format!("Issue #{digits}");
            }
        }
    }

    // Linear Issues: `https://linear.app/<ws>/issue/ENG-42/...` -> `ENG-42`
    if host == "linear.app" {
        if let Some(at) = path.find("/issue/") {
            let after = &path[at + 7..];
            let key = after.split('/').next().unwrap_or("");
            if let Some((prefix, num)) = key.split_once('-') {
                if !prefix.is_empty()
                    && prefix.bytes().all(|b| b.is_ascii_alphanumeric())
                    && !num.is_empty()
                    && num.bytes().all(|b| b.is_ascii_digit())
                {
                    return key.to_ascii_uppercase();
                }
            }
        }
    }

    let trimmed_path = path.trim_end_matches('/');
    let raw_label = if trimmed_path.is_empty() {
        host_display
    } else if host_display.chars().count() + trimmed_path.chars().count() <= MAX_LABEL {
        format!("{host_display}{trimmed_path}")
    } else {
        let segs: Vec<&str> = trimmed_path.split('/').filter(|s| !s.is_empty()).collect();
        match segs.as_slice() {
            [] => host_display,
            [only] => format!("{host_display}/{only}"),
            [.., last] => format!("{host_display}/…/{last}"),
        }
    };
    let clean: String = raw_label
        .chars()
        .filter(|c| !matches!(c, '[' | ']' | '\n' | '\r' | '\t'))
        .collect();
    truncate_chars_ellipsis(&clean, MAX_LABEL)
}

/// Registers (or reuses) an `AttachmentKind::Link` for `url` and returns its
/// unique inline chip token (e.g. `[↗ PR #42]` or `[↗ docs.rs/…/text]`).
fn register_link_attachment(live: &LiveAgent, url: &str) -> String {
    let mut assigned = String::new();
    live.attachments.update(|list| {
        if let Some(existing) = list.iter().find(|a| matches!(&a.kind, AttachmentKind::Link { url: u } if u == url)) {
            assigned = existing.tag.clone();
            return;
        }
        let base_label = format_link_chip_label(url);
        let mut candidate = format!("[↗ {base_label}]");
        let mut suffix = 2_u32;
        while list.iter().any(|a| a.tag == candidate) {
            candidate = format!("[↗ {base_label} #{suffix}]");
            suffix += 1;
        }
        assigned = candidate.clone();
        list.push(Attachment {
            id: next_key(),
            tag: candidate,
            kind: AttachmentKind::Link { url: url.to_owned() },
        });
    });
    assigned
}

/// Replaces all eligible `http(s)://` URLs in `text` with registered link chip
/// tokens. Returns `(transformed, changed)`.
fn chipify_links_in_text(live: &LiveAgent, text: &str) -> (String, bool) {
    let spans = find_urls_in_text(text);
    if spans.is_empty() {
        return (text.to_owned(), false);
    }
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for (start, end) in spans {
        out.push_str(&text[pos..start]);
        let tag = register_link_attachment(live, &text[start..end]);
        out.push_str(&tag);
        pos = end;
    }
    out.push_str(&text[pos..]);
    (out, true)
}

/// Detects when typing whitespace (` `, `\n`, or `\t`) immediately after an
/// `http(s)://` URL should convert that URL into an inline link chip.
fn detect_typed_link_trigger(prev: &str, next: &str, caret_before: Option<usize>) -> Option<TypedLinkTrigger> {
    let prefix = prev
        .char_indices()
        .zip(next.chars())
        .take_while(|((_, a), b)| a == b)
        .last()
        .map_or(0, |((i, c), _)| i + c.len_utf8());
    let prev_rest = &prev[prefix..];
    let next_rest = &next[prefix..];
    let suffix = prev_rest
        .chars()
        .rev()
        .zip(next_rest.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    if prefix + suffix > next.len() {
        return None;
    }
    let inserted = &next[prefix..next.len() - suffix];
    if !matches!(inserted, " " | "\n" | "\t") {
        return None;
    }
    let ws_byte = inserted.as_bytes()[0];
    let mut ws_pos = prefix;
    if let Some(c) = caret_before {
        let mut run_start = prefix;
        while run_start > 0 && next.as_bytes()[run_start - 1] == ws_byte {
            run_start -= 1;
        }
        if c >= run_start && c <= prefix {
            ws_pos = c;
        }
    }
    let head = &next[..ws_pos];
    let token_start = head
        .rfind(char::is_whitespace)
        .map_or(0, |i| i + head[i..].chars().next().map_or(1, char::len_utf8));
    let token = &head[token_start..];
    if token.is_empty() || !contains_http_scheme(token) {
        return None;
    }
    // Allow leading opening delimiters like `(https://...)`, `[https://...]`, `"https://..."`.
    let mut url_rel = 0;
    for (i, c) in token.char_indices() {
        if matches!(c, '(' | '[' | '<' | '"' | '\'') {
            url_rel = i + c.len_utf8();
        } else {
            break;
        }
    }
    let url_start = token_start + url_rel;
    if !is_url_preceding_boundary(next, url_start) {
        return None;
    }
    let url_end = extract_url_end(next, url_start)?;
    let trailing = &next[url_end..ws_pos];
    if !trailing
        .chars()
        .all(|c| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '>' | '"' | '\''))
    {
        return None;
    }
    Some(TypedLinkTrigger {
        url_start,
        url_end,
        url: next[url_start..url_end].to_owned(),
        caret_after_ws: ws_pos + inserted.len(),
    })
}

/// Detects a multi-character insertion in `on_change` (e.g. native Edit -> Paste
/// bypassing Cmd+V) that contains an `http(s)://` URL. Returns the byte range
/// `(prefix, end)` of the inserted slice in `next`.
fn detect_pasted_links_edit(prev: &str, next: &str) -> Option<(usize, usize)> {
    if next.len() <= prev.len() {
        return None;
    }
    let prefix = prev
        .char_indices()
        .zip(next.chars())
        .take_while(|((_, a), b)| a == b)
        .last()
        .map_or(0, |((i, c), _)| i + c.len_utf8());
    let prev_rest = &prev[prefix..];
    let next_rest = &next[prefix..];
    let suffix = prev_rest
        .chars()
        .rev()
        .zip(next_rest.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    let ins_end = next.len().saturating_sub(suffix);
    if ins_end <= prefix {
        return None;
    }
    let inserted = &next[prefix..ins_end];
    if inserted.chars().count() < 8 || !contains_http_scheme(inserted) {
        return None;
    }
    Some((prefix, ins_end))
}

/// If `next` deleted a single character inside an existing inline link chip in
/// `prev` (e.g. Backspace at the end of `[↗ PR #42]`), removes the entire chip
/// atomically and returns `(rewritten, new_caret_byte)`.
fn detect_atomic_link_delete(
    prev: &str,
    next: &str,
    caret_before: Option<usize>,
    attachments: &[Attachment],
) -> Option<(String, usize)> {
    if next.len() >= prev.len() {
        return None;
    }
    let has_links = attachments.iter().any(|a| matches!(a.kind, AttachmentKind::Link { .. }));
    if !has_links {
        return None;
    }
    let prefix = prev
        .char_indices()
        .zip(next.chars())
        .take_while(|((_, a), b)| a == b)
        .last()
        .map_or(0, |((i, c), _)| i + c.len_utf8());
    let prev_rest = &prev[prefix..];
    let next_rest = &next[prefix..];
    let suffix = prev_rest
        .chars()
        .rev()
        .zip(next_rest.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    if prefix + suffix != next.len() {
        return None;
    }
    let mut del_start = prefix;
    let mut del_end = prev.len() - suffix;
    let deleted = &prev[del_start..del_end];
    if deleted.chars().count() != 1 {
        return None;
    }
    // Disambiguate deleting one of several repeated chars using pre-edit caret.
    if let Some(c) = caret_before.filter(|&c| c <= prev.len() && prev.is_char_boundary(c)) {
        if c > 0 {
            if let Some(ch) = prev[..c].chars().next_back() {
                let b_start = c - ch.len_utf8();
                if &prev[b_start..c] == deleted && format!("{}{}", &prev[..b_start], &prev[c..]) == next {
                    del_start = b_start;
                    del_end = c;
                }
            }
        }
        if !(del_start <= c && c <= del_end) && c < prev.len() {
            if let Some(ch) = prev[c..].chars().next() {
                let f_end = c + ch.len_utf8();
                if &prev[c..f_end] == deleted && format!("{}{}", &prev[..c], &prev[f_end..]) == next {
                    del_start = c;
                    del_end = f_end;
                }
            }
        }
    }

    for att in attachments {
        if !matches!(att.kind, AttachmentKind::Link { .. }) || att.tag.is_empty() {
            continue;
        }
        let mut search = 0;
        while let Some(rel) = prev[search..].find(&att.tag) {
            let start = search + rel;
            let end = start + att.tag.len();
            if del_start >= start && del_end <= end {
                let mut remove_end = end;
                if prev[remove_end..].starts_with(' ') && (start == 0 || prev[..start].ends_with(' ')) {
                    remove_end += 1;
                }
                let rewritten = format!("{}{}", &prev[..start], &prev[remove_end..]);
                return Some((rewritten, start));
            }
            search = end;
        }
    }
    None
}

/// Replaces inline link chip tokens (`[↗ ...]`) with their full URLs in a
/// single pass so prompts sent to the agent carry the exact original links.
fn expand_link_tags(text: &str, attachments: &[Attachment]) -> String {
    let links: HashMap<&str, &str> = attachments
        .iter()
        .filter_map(|a| match &a.kind {
            AttachmentKind::Link { url } => Some((a.tag.as_str(), url.as_str())),
            _ => None,
        })
        .collect();
    if links.is_empty() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 64);
    let mut pos = 0;
    while let Some(rel) = text[pos..].find('[') {
        let start = pos + rel;
        if let Some(close) = text[start + 1..].find(']') {
            let end = start + 1 + close + 1;
            let tok = &text[start..end];
            if let Some(url) = links.get(tok) {
                out.push_str(&text[pos..start]);
                out.push_str(url);
                pos = end;
                continue;
            }
        }
        out.push_str(&text[pos..=start]);
        pos = start + 1;
    }
    out.push_str(&text[pos..]);
    out
}

/// Expands link chips and note attachments into the text prompt and appends image content blocks.
fn build_prompt_blocks(draft: &str, attachments: &[Attachment]) -> Vec<PromptBlock> {
    let mut text = expand_link_tags(draft.trim(), attachments);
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

fn walk_shorthand_commands() -> Vec<SlashCommand> {
    let cmd = |name: &str, description: &str, hint: Option<&str>| SlashCommand {
        name: name.into(),
        description: description.into(),
        hint: hint.map(Into::into),
    };
    vec![
        cmd("q", "Enqueue this item (with optional note) and advance", Some("[note]")),
        cmd("skip", "Skip this walk item and advance", None),
        cmd("next", "Skip this walk item and advance", None),
        cmd("plan", "Plan all queued items and end the walk", None),
        cmd("end", "End the active walk without clearing the queue", None),
    ]
}

fn collect_command_suggestions(
    prefix: &str,
    query: &str,
    commands: &[SlashCommand],
    match_desc: bool,
    exact: &mut Vec<SlashSuggestion>,
    prefix_matches: &mut Vec<SlashSuggestion>,
    contains: &mut Vec<SlashSuggestion>,
) {
    for cmd in commands {
        let name_lower = cmd.name.to_ascii_lowercase();
        let desc_lower = cmd.description.to_ascii_lowercase();
        let space = if cmd.hint.is_some() { " " } else { "" };
        let item = SlashSuggestion {
            name: cmd.name.clone(),
            description: cmd.description.clone(),
            hint: cmd.hint.clone(),
            insert: format!("{prefix}{}{space}", cmd.name),
        };
        if query.is_empty() {
            prefix_matches.push(item);
        } else if name_lower == query {
            exact.push(item);
        } else if name_lower.starts_with(query) {
            prefix_matches.push(item);
        } else if match_desc && (name_lower.contains(query) || desc_lower.contains(query)) {
            contains.push(item);
        }
    }
}

/// Matches the composer's leading command token while the caret is still in
/// it: `/<query>` against the harness's slash commands, `@rivet/<query>`
/// (or any prefix of `@rivet/`) against Rivet's own commands, and while in a
/// `@rivet/q` walk, `@q`, `@skip`, and `@next`.
fn slash_suggestions(text: &str, caret_byte: usize, server_cmds: &[SlashCommand], in_walk: bool) -> Option<SlashMenu> {
    let head = &text[..caret_byte.min(text.len())];
    let token = head.trim_start_matches([' ', '\t']);
    let from = head.len() - token.len();
    // Stop suggesting once the user moves past the command word into arguments.
    if token.chars().any(char::is_whitespace) {
        return None;
    }
    let mut exact = Vec::new();
    let mut prefix_matches = Vec::new();
    let mut contains = Vec::new();
    if let Some(rest) = token.strip_prefix('/') {
        let query = rest.to_ascii_lowercase();
        collect_command_suggestions("/", &query, server_cmds, true, &mut exact, &mut prefix_matches, &mut contains);
        prefix_matches.sort_by(|a, b| a.name.cmp(&b.name));
        contains.sort_by(|a, b| a.name.cmp(&b.name));
    } else if token.starts_with('@') {
        let lower = token.to_ascii_lowercase();
        if let Some(q) = lower.strip_prefix(RIVET_COMMAND_PREFIX) {
            let rivet = rivet_commands(in_walk);
            collect_command_suggestions(
                RIVET_COMMAND_PREFIX,
                q,
                &rivet,
                true,
                &mut exact,
                &mut prefix_matches,
                &mut contains,
            );
            prefix_matches.sort_by(|a, b| a.name.cmp(&b.name));
            contains.sort_by(|a, b| a.name.cmp(&b.name));
        } else {
            let mut matched_any_group = false;
            if in_walk {
                let short_q = &lower[1..];
                let shorts = walk_shorthand_commands();
                let mut short_prefix = Vec::new();
                collect_command_suggestions(
                    "@",
                    short_q,
                    &shorts,
                    false,
                    &mut exact,
                    &mut short_prefix,
                    &mut contains,
                );
                if !exact.is_empty() || !short_prefix.is_empty() || !contains.is_empty() {
                    matched_any_group = true;
                }
                prefix_matches.extend(short_prefix);
            }
            if RIVET_COMMAND_PREFIX.starts_with(lower.as_str()) {
                matched_any_group = true;
                let rivet = rivet_commands(in_walk);
                let mut rivet_prefix = Vec::new();
                collect_command_suggestions(
                    RIVET_COMMAND_PREFIX,
                    "",
                    &rivet,
                    false,
                    &mut exact,
                    &mut rivet_prefix,
                    &mut contains,
                );
                rivet_prefix.sort_by(|a, b| a.name.cmp(&b.name));
                prefix_matches.extend(rivet_prefix);
            }
            if !matched_any_group {
                return None;
            }
            contains.sort_by(|a, b| a.name.cmp(&b.name));
        }
    } else {
        return None;
    }
    let mut items = Vec::new();
    items.extend(exact);
    items.extend(prefix_matches);
    items.extend(contains);
    items.truncate(12);
    (!items.is_empty()).then_some(SlashMenu { from, items })
}

/// Whether the token currently under the command popup already matches `item`'s
/// exact command word, so pressing Enter submits instead of re-inserting it.
fn slash_menu_matches_exact(text: &str, caret_byte: usize, menu: &SlashMenu, item: &SlashSuggestion) -> bool {
    let at = caret_byte.min(text.len());
    let typed = text.get(menu.from.min(at)..at).unwrap_or("").trim();
    typed.eq_ignore_ascii_case(item.insert.trim_end())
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
        let m = slash_suggestions("/mo", 3, &cmds, false).unwrap();
        assert_eq!(m.from, 0);
        assert_eq!(m.items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), vec!["model", "modelpreset", "switch"]);
        assert_eq!(m.items[0].insert, "/model");
        assert_eq!(m.items[1].insert, "/modelpreset ");

        let exact = slash_suggestions("/model", 6, &cmds, false).unwrap();
        assert_eq!(exact.items[0].name, "model");

        // Once a space follows the command name, autocomplete closes.
        assert!(slash_suggestions("/model foo", 10, &cmds, false).is_none());
        assert!(slash_suggestions("hello /model", 12, &cmds, false).is_none());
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
    fn scroll_to_bottom_shows_only_when_scrollable_below() {
        // Unmeasured viewport or content never shows the button.
        assert!(!can_scroll_down(0.0, 0.0, 600.0));
        assert!(!can_scroll_down(0.0, 1000.0, 0.0));
        // Content that fits inside the viewport has nothing to scroll down to.
        assert!(!can_scroll_down(0.0, 400.0, 600.0));
        assert!(!can_scroll_down(0.0, 600.0, 600.0));
        // Sitting at or within sub-pixel threshold of the bottom hides the button.
        assert!(!can_scroll_down(400.0, 1000.0, 600.0));
        assert!(!can_scroll_down(397.0, 1000.0, 600.0));
        assert!(!can_scroll_down(410.0, 1000.0, 600.0));
        // Any meaningful scrollable space below shows the button.
        assert!(can_scroll_down(395.0, 1000.0, 600.0));
        assert!(can_scroll_down(0.0, 1000.0, 600.0));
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
            (Arc::from("fg"), nsh_core::shader::UniformValue::from(Hsla::from(rgb(0xd8ddf0)))),
            (Arc::from("accent"), nsh_core::shader::UniformValue::from(Hsla::from(rgb(0x818cf8)))),
            (Arc::from("info"), nsh_core::shader::UniformValue::from(Hsla::from(rgb(0xcfa558)))),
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
        assert_eq!(mcp_vm.target.as_deref(), Some("Rivet · Notes save"));
        assert_eq!(
            mcp_vm.body,
            PermissionBody::Fields(vec![
                ("Note name".into(), "todo".into()),
                ("Content".into(), "first line\nsecond line".into()),
            ])
        );
    }

    #[test]
    fn parses_mcp_tool_names_across_delimiter_conventions() {
        let linear_single = parse_mcp_tool_name("mcp__linear_save_issue").expect("parsed");
        assert_eq!(linear_single.server.as_deref(), Some("Linear"));
        assert_eq!(linear_single.action, "Save issue");

        let linear_double = parse_mcp_tool_name("mcp__linear__save_issue").expect("parsed");
        assert_eq!(linear_double.server.as_deref(), Some("Linear"));
        assert_eq!(linear_double.action, "Save issue");

        let slack_dedup = parse_mcp_tool_name("mcp_slack_slack_read_channel").expect("parsed");
        assert_eq!(slack_dedup.server.as_deref(), Some("Slack"));
        assert_eq!(slack_dedup.action, "Read channel");

        let github = parse_mcp_tool_name("mcp__github__create_pull_request").expect("parsed");
        assert_eq!(github.server.as_deref(), Some("GitHub"));
        assert_eq!(github.action, "Create pull request");

        let gdrive = parse_mcp_tool_name("mcp:google-drive:upload_file").expect("parsed");
        assert_eq!(gdrive.server.as_deref(), Some("Google Drive"));
        assert_eq!(gdrive.action, "Upload file");

        let bare = parse_mcp_tool_name("mcp__list_issues").expect("parsed");
        assert_eq!(bare.server, None);
        assert_eq!(bare.action, "List issues");

        assert!(parse_mcp_tool_name("run_command").is_none());
    }

    #[test]
    fn parses_mcp_question_with_relaxed_multiline_json_patch_into_clean_diff() {
        let message = concat!(
            "Allow tool: mcp__linear_save_issue\n",
            "Arguments:\n",
            "{\n",
            "  \"id\": \"MEM-1596\",\n",
            "  \"patch\": [\n",
            "    {\n",
            "      \"op\": \"replace\",\n",
            "      \"old_string\": \"\n",
            "      - [ ] `buf build` and `cargo check` succeed with generated Protobuf + ProtoJSON types for both packages.\n",
            "      - [ ] Contracts contain zero vendor-specific fields (no service IDs) and distinguish `INCONCLUSIVE`/`UNSPECIFIED` from `CLEAN`/`UNLOCKED`.\n",
            "      - [ ] All `Re-orient` checks still pass after the change.\n",
            "      \",\n",
            "      \"new_string\": \"\n",
            "      - [x] `buf build` and `cargo check` succeed with generated Protobuf + ProtoJSON types for both packages.\n",
            "      - [x] Contracts contain zero vendor-specific fields (no service IDs) and distinguish `INCONCLUSIVE`/`UNSPECIFIED` from `CLEAN`/`UNLOCKED`.\n",
            "      - [x] All `Re-orient` checks still pass after the change.\n",
            "      \"\n",
            "    }\n",
            "  ]\n",
            "}"
        );
        let req = crate::acp::ElicitationRequest {
            request_id: serde_json::json!(42),
            message: message.into(),
            fields: vec![crate::acp::ElicitationField {
                key: "allow".into(),
                label: "".into(),
                description: None,
                required: true,
                kind: ElicitationFieldKind::Boolean,
            }],
        };
        let prompt = QuestionPrompt::from_elicitation(req).expect("prompt");
        let (approval, suppress_first_prompt) =
            extract_question_tool_approval(&prompt, "/Users/crockettty/.p/rivet").expect("tool approval");

        assert!(suppress_first_prompt);
        assert_eq!(approval.icon, ToolIcon::Mcp);
        assert_eq!(approval.server_badge.as_deref(), Some("Linear"));
        assert_eq!(approval.action_title, "Save issue");
        assert_eq!(approval.target.as_deref(), Some("MEM-1596"));
        assert_eq!(
            approval.badges,
            vec![
                PermissionBadge { label: "+3".into(), tone: PermissionBadgeTone::Added },
                PermissionBadge { label: "-3".into(), tone: PermissionBadgeTone::Removed },
            ]
        );
        assert!(approval.meta_fields.is_empty());
        assert!(approval.detail_fields.is_empty());
        assert!(approval.fallback_text.is_none());
        assert_eq!(
            approval.diff_rows,
            vec![
                DiffRow::Removed(
                    "- [ ] `buf build` and `cargo check` succeed with generated Protobuf + ProtoJSON types for both packages."
                        .into(),
                ),
                DiffRow::Removed(
                    "- [ ] Contracts contain zero vendor-specific fields (no service IDs) and distinguish `INCONCLUSIVE`/`UNSPECIFIED` from `CLEAN`/`UNLOCKED`."
                        .into(),
                ),
                DiffRow::Removed("- [ ] All `Re-orient` checks still pass after the change.".into()),
                DiffRow::Added(
                    "- [x] `buf build` and `cargo check` succeed with generated Protobuf + ProtoJSON types for both packages."
                        .into(),
                ),
                DiffRow::Added(
                    "- [x] Contracts contain zero vendor-specific fields (no service IDs) and distinguish `INCONCLUSIVE`/`UNSPECIFIED` from `CLEAN`/`UNLOCKED`."
                        .into(),
                ),
                DiffRow::Added("- [x] All `Re-orient` checks still pass after the change.".into()),
            ]
        );
    }

    #[test]
    fn parses_mcp_question_with_titled_field_metadata_and_fallback() {
        let req = crate::acp::ElicitationRequest {
            request_id: serde_json::json!(43),
            message: "Allow tool: mcp__slack_slack_send_message\nArguments:\n{\"channel\":\"#deployments\",\"thread_ts\":\"1733172000.000100\",\"toolSummary\":\"Post staging rollout notice\",\"text\":\"Rolling out v2.4.0 now.\\nWatch error rates.\"}"
                .into(),
            fields: vec![crate::acp::ElicitationField {
                key: "decision".into(),
                label: "Allow this tool call?".into(),
                description: None,
                required: true,
                kind: ElicitationFieldKind::Boolean,
            }],
        };
        let prompt = QuestionPrompt::from_elicitation(req).expect("prompt");
        let (approval, suppress_first_prompt) =
            extract_question_tool_approval(&prompt, "/repo").expect("tool approval");

        assert!(!suppress_first_prompt);
        assert_eq!(approval.server_badge.as_deref(), Some("Slack"));
        assert_eq!(approval.action_title, "Send message");
        assert_eq!(approval.target.as_deref(), Some("#deployments"));
        assert_eq!(approval.subtitle.as_deref(), Some("Post staging rollout notice"));
        assert_eq!(approval.meta_fields, vec![("Thread ts".into(), "1733172000.000100".into())]);
        assert_eq!(
            approval.detail_fields,
            vec![("Text".into(), "Rolling out v2.4.0 now.\nWatch error rates.".into())]
        );

        // Truncated / non-JSON arguments still render a clean MCP header with fallback preview.
        let truncated = parse_tool_approval_prompt(
            "Allow tool: mcp__linear_save_issue\nArguments:\n{\"id\":\"MEM-1596\",\"body\":\"unterminated...",
            "/repo",
        )
        .expect("fallback approval");
        assert_eq!(truncated.server_badge.as_deref(), Some("Linear"));
        assert_eq!(truncated.action_title, "Save issue");
        assert!(truncated.fallback_text.as_deref().is_some_and(|s| s.contains("MEM-1596")));

        // Regular prose questions are untouched.
        let ordinary = crate::acp::ElicitationRequest {
            request_id: serde_json::json!(44),
            message: "Allow running the migration script?".into(),
            fields: vec![crate::acp::ElicitationField {
                key: "value".into(),
                label: "".into(),
                description: None,
                required: true,
                kind: ElicitationFieldKind::Boolean,
            }],
        };
        let ordinary_prompt = QuestionPrompt::from_elicitation(ordinary).expect("prompt");
        assert!(extract_question_tool_approval(&ordinary_prompt, "/repo").is_none());
    }

    #[test]
    fn describes_mcp_permission_with_patch_and_query_without_mislabeling() {
        let cwd = "/repo";

        // MCP patch permission keeps MCP identity, shows diff + extra metadata fields.
        let patch_req = make_perm(
            "mcp__linear_save_issue",
            Some("mcp__linear_save_issue"),
            None,
            Vec::new(),
            Some(serde_json::json!({
                "id": "MEM-1596",
                "state": "In Progress",
                "patch": [
                    {
                        "op": "replace",
                        "old_string": "- [ ] check builds",
                        "new_string": "- [x] check builds"
                    }
                ]
            })),
        );
        let patch_vm = describe_permission(&patch_req, cwd);
        assert_eq!(patch_vm.icon, ToolIcon::Mcp);
        assert_eq!(patch_vm.action_label, "MCP tool");
        assert_eq!(patch_vm.target.as_deref(), Some("Linear · Save issue · MEM-1596"));
        assert_eq!(
            patch_vm.badges,
            vec![
                PermissionBadge { label: "+1".into(), tone: PermissionBadgeTone::Added },
                PermissionBadge { label: "-1".into(), tone: PermissionBadgeTone::Removed },
            ]
        );
        assert_eq!(
            patch_vm.body,
            PermissionBody::DiffWithFields {
                fields: vec![("State".into(), "In Progress".into())],
                rows: vec![
                    DiffRow::Removed("- [ ] check builds".into()),
                    DiffRow::Added("- [x] check builds".into()),
                ],
            }
        );

        // MCP search tool with `query` is NOT mislabeled as Web search.
        let query_req = make_perm(
            "mcp__linear_list_issues",
            Some("mcp__linear_list_issues"),
            None,
            Vec::new(),
            Some(serde_json::json!({
                "query": "protobuf",
                "team": "MEM"
            })),
        );
        let query_vm = describe_permission(&query_req, cwd);
        assert_eq!(query_vm.icon, ToolIcon::Mcp);
        assert_eq!(query_vm.action_label, "MCP tool");
        assert_eq!(query_vm.target.as_deref(), Some("Linear · List issues"));

        // Text-embedded `"Allow tool: ..."` permission request without `raw_input` also parses cleanly.
        let text_req = PermissionRequest {
            request_id: serde_json::json!(99),
            tool_call_id: None,
            title: "Permission requested".into(),
            name: None,
            kind: None,
            locations: Vec::new(),
            diffs: Vec::new(),
            raw_input: None,
            detail: Some(
                "Allow tool: mcp__linear_save_issue\nArguments:\n{\"id\":\"MEM-1596\",\"patch\":[{\"op\":\"replace\",\"old_string\":\"a\",\"new_string\":\"b\"}]}"
                    .into(),
            ),
            options: Vec::new(),
        };
        let text_vm = describe_permission(&text_req, cwd);
        assert_eq!(text_vm.icon, ToolIcon::Mcp);
        assert_eq!(text_vm.action_label, "MCP tool");
        assert_eq!(text_vm.target.as_deref(), Some("Linear · Save issue · MEM-1596"));
        assert_eq!(
            text_vm.body,
            PermissionBody::Diff(vec![DiffRow::Removed("a".into()), DiffRow::Added("b".into())])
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

        // Model window inference handles gpt-4o (128k), gpt-5.4 (1M), raw model_id `[1m]`,
        // and avoids false positives like `pro1` / `nano4` matching `o1` / `o4`.
        assert_eq!(inferred_context_window("gpt-4o"), Some(128_000));
        assert_eq!(inferred_context_window("gpt-5.4"), Some(1_000_000));
        assert_eq!(inferred_context_window("o3-mini"), Some(200_000));
        assert_eq!(inferred_context_window("custom-pro1"), None);
        assert_eq!(inferred_context_window("local-nano4"), None);
        let (used, size, pct) = resolve_context_usage_with_model_id(
            Some(ContextUsage { used: 100_000, size: None }),
            Some("Opus 4.6"),
            Some("claude-opus-4-6[1m]"),
        );
        assert_eq!((used, size), (100_000, Some(1_000_000)));
        assert_eq!(format_context_chip_label(used, size, pct), "10%");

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
    fn context_usage_chip_updates_bar_label_and_tooltip_reactively() {
        use nsh_core::{
            ApproxTextEngine, Core, MountItem, Op,
            element::{Root, RustCall, RustOp, ToJs},
        };

        thread_local! {
            static TEST_USAGE: Cell<Option<Signal<Option<ContextUsage>>>> = const { Cell::new(None) };
            static TEST_MODEL: Cell<Option<Signal<Option<String>>>> = const { Cell::new(None) };
            static TEST_MODELS: Cell<Option<Signal<Option<SessionModels>>>> = const { Cell::new(None) };
        }

        #[component]
        fn ChipHost() -> impl IntoElement {
            theme::provide();
            let usage = signal(None::<ContextUsage>);
            let model = signal(Some("claude-sonnet-4-5".to_owned()));
            let models = signal(None::<SessionModels>);
            TEST_USAGE.with(|c| c.set(Some(usage)));
            TEST_MODEL.with(|c| c.set(Some(model)));
            TEST_MODELS.with(|c| c.set(Some(models)));
            view().child(context_usage_chip(usage, model, models))
        }

        let mut core = Core::new(ApproxTextEngine, Size::new(px(400.0), px(120.0)));
        core.mount_root(&Root::new::<ChipHost>(|| ()));
        let batch1 = core.commit().expect("initial mount");
        let texts1: Vec<String> = batch1
            .items
            .iter()
            .filter_map(|i| match i {
                MountItem::Text { text, .. } => Some(text.text.clone()),
                _ => None,
            })
            .collect();
        assert!(texts1.iter().any(|t| t == "0%"), "expected initial 0%, got {texts1:?}");

        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(|_| {
                TEST_USAGE.with(|c| c.get().unwrap().set(Some(ContextUsage { used: 100_000, size: Some(200_000) })));
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("update usage");
        let batch2 = core.commit().expect("after usage update");
        let texts2: Vec<String> = batch2
            .items
            .iter()
            .filter_map(|i| match i {
                MountItem::Text { text, .. } => Some(text.text.clone()),
                _ => None,
            })
            .collect();
        let frames2: Vec<(f32, f32)> = batch2
            .items
            .iter()
            .filter_map(|i| match i {
                MountItem::Frame { frame, .. } if (frame.size.height.0 - 4.0).abs() < 0.5 => {
                    Some((frame.size.width.0, frame.size.height.0))
                }
                _ => None,
            })
            .collect();
        assert!(texts2.iter().any(|t| t == "50%"), "expected 50% label, got {texts2:?}");
        assert!(
            frames2.iter().any(|(w, _)| (*w - 18.0).abs() < 0.5),
            "expected 18px fill width (50% of 36px), got {frames2:?}"
        );

        // Switching to a 1M model (clearing stale explicit size) immediately recomputes the chip to 10%.
        core.apply(Op::Rust(RustOp {
            call: 2,
            run: RustCall::Op(Box::new(|_| {
                TEST_USAGE.with(|c| c.get().unwrap().set(Some(ContextUsage { used: 100_000, size: None })));
                TEST_MODEL.with(|c| c.get().unwrap().set(Some("Opus 4.6".into())));
                TEST_MODELS.with(|c| {
                    c.get().unwrap().set(Some(SessionModels {
                        config_id: String::new(),
                        current_id: "claude-opus-4-6[1m]".into(),
                        available: vec![],
                    }))
                });
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("switch model");
        let batch3 = core.commit().expect("after model switch");
        let texts3: Vec<String> = batch3
            .items
            .iter()
            .filter_map(|i| match i {
                MountItem::Text { text, .. } => Some(text.text.clone()),
                _ => None,
            })
            .collect();
        assert!(texts3.iter().any(|t| t == "10%"), "expected 10% label after 1M switch, got {texts3:?}");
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
        assert_eq!(prompt.message.as_deref(), Some("Pick options"));
    }

    #[test]
    fn single_untitled_boolean_elicitation_promotes_message_over_raw_key() {
        let req = crate::acp::ElicitationRequest {
            request_id: serde_json::json!(7),
            message: "Allow running the migration script?".into(),
            fields: vec![crate::acp::ElicitationField {
                key: "value".into(),
                label: "".into(),
                description: Some("Applies pending SQL migrations.".into()),
                required: true,
                kind: ElicitationFieldKind::Boolean,
            }],
        };
        let prompt = QuestionPrompt::from_elicitation(req).expect("prompt");
        assert_eq!(prompt.message, None);
        assert_eq!(prompt.questions.len(), 1);
        assert_eq!(prompt.questions[0].key, "value");
        assert_eq!(prompt.questions[0].prompt, "Allow running the migration script?");
        assert_eq!(prompt.questions[0].description.as_deref(), Some("Applies pending SQL migrations."));

        // Also handles legacy daemon snapshots where `label` fell back to the raw key (`"value"`).
        let legacy_req = crate::acp::ElicitationRequest {
            request_id: serde_json::json!(8),
            message: "Continue with deploy?".into(),
            fields: vec![crate::acp::ElicitationField {
                key: "value".into(),
                label: "value".into(),
                description: None,
                required: true,
                kind: ElicitationFieldKind::Boolean,
            }],
        };
        let legacy_prompt = QuestionPrompt::from_elicitation(legacy_req).expect("prompt");
        assert_eq!(legacy_prompt.message, None);
        assert_eq!(legacy_prompt.questions[0].prompt, "Continue with deploy?");

        // When message is empty, promotes field description over raw key.
        let desc_only_req = crate::acp::ElicitationRequest {
            request_id: serde_json::json!(9),
            message: "".into(),
            fields: vec![crate::acp::ElicitationField {
                key: "value".into(),
                label: "".into(),
                description: Some("Delete temporary files?".into()),
                required: true,
                kind: ElicitationFieldKind::Boolean,
            }],
        };
        let desc_prompt = QuestionPrompt::from_elicitation(desc_only_req).expect("prompt");
        assert_eq!(desc_prompt.message, None);
        assert_eq!(desc_prompt.questions[0].prompt, "Delete temporary files?");
        assert_eq!(desc_prompt.questions[0].description, None);

        // Deduplicates when top-level message matches the single field's explicit title.
        let dup_req = crate::acp::ElicitationRequest {
            request_id: serde_json::json!(10),
            message: "Collapse when done?".into(),
            fields: vec![crate::acp::ElicitationField {
                key: "collapse".into(),
                label: "Collapse when done?".into(),
                description: None,
                required: true,
                kind: ElicitationFieldKind::Boolean,
            }],
        };
        let dup_prompt = QuestionPrompt::from_elicitation(dup_req).expect("prompt");
        assert_eq!(dup_prompt.message, None);
        assert_eq!(dup_prompt.questions[0].prompt, "Collapse when done?");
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
    fn describes_subagent_cards_with_identity_metadata_and_previews() {
        // Antigravity invoke_subagent with explicit model and branch workspace.
        let agy_raw = serde_json::json!({
            "TypeName": "research",
            "Role": "Codebase Researcher",
            "Model": "flash",
            "Workspace": "branch",
            "Prompt": "Find all ACP tool rendering paths\nand inspect icons."
        });
        let agy = describe_subagent(Some("invoke_subagent"), "invoke_subagent", Some(&agy_raw));
        assert_eq!(agy.role, "Codebase Researcher");
        assert_eq!(agy.badge, "research");
        assert_eq!(agy.model.as_deref(), Some("flash"));
        assert_eq!(agy.workspace.as_deref(), Some("branch"));
        assert_eq!(agy.brief.as_deref(), Some("Find all ACP tool rendering paths and inspect icons."));
        assert!(subagent_show_full_brief(&agy));

        // Inherit/default metadata values are omitted so pills stay signal-rich.
        let claude_raw = serde_json::json!({
            "subagent_type": "Explore",
            "description": "Audit auth middleware",
            "model": "inherit",
            "isolation": "worktree",
            "prompt": "Trace token verification"
        });
        let claude = describe_subagent(Some("Agent"), "Agent", Some(&claude_raw));
        assert_eq!(claude.role, "Audit auth middleware");
        assert_eq!(claude.badge, "Explore");
        assert_eq!(claude.model, None);
        assert_eq!(claude.workspace.as_deref(), Some("worktree"));
        assert_eq!(claude.brief.as_deref(), Some("Trace token verification"));
        assert!(!subagent_show_full_brief(&claude));

        // Workflow tool gets workflow badge and clean fallback.
        let wf_raw = serde_json::json!({ "Description": "Fan out lint fixes" });
        let wf = describe_subagent(Some("run_workflow"), "run_workflow", Some(&wf_raw));
        assert_eq!(wf.role, "Fan out lint fixes");
        assert_eq!(wf.badge, "workflow");
        assert_eq!(wf.brief, None);

        // Title-only subagent strips prefix and defaults badge to subagent.
        let titled = describe_subagent(Some("subagent"), "Subagent: Review PR diff", None);
        assert_eq!(titled.role, "Review PR diff");
        assert_eq!(titled.badge, "subagent");

        // Output preview strips Markdown headings, fences, and emphasis.
        let md = "```\nignored\n```\n## Summary\n- Found **3** files in `src/agent_tab.rs`\nMore detail";
        assert_eq!(
            subagent_output_preview(md).as_deref(),
            Some("Summary · Found 3 files in src/agent_tab.rs")
        );
        assert_eq!(subagent_output_preview("   \n\n"), None);

        // Distinct palettes across subagent specializations and agent-native status labels.
        assert_ne!(
            subagent_palette("research", "Codebase Researcher"),
            subagent_palette("review", "Code Reviewer")
        );
        assert_ne!(
            subagent_palette("plan", "Architect"),
            subagent_palette("debug", "Bug Hunter")
        );
        assert_eq!(subagent_status_label(ToolStatus::Pending), "Queued");
        assert_eq!(subagent_status_label(ToolStatus::InProgress), "Working");
        assert_eq!(subagent_status_label(ToolStatus::Completed), "Done");
        assert_eq!(subagent_status_label(ToolStatus::Failed), "Failed");
        assert_eq!(subagent_status_label(ToolStatus::Cancelled), "Stopped");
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
                        pr_refresh: signal(HashMap::new()),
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
                    pr_refresh: signal(HashMap::new()),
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
            AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), mock_script.into()], Vec::new(), None).unwrap();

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
            models: None,
            modes: None,
            commands: Vec::new(),
            usage: Some(ContextUsage { used: 12_000, size: Some(200_000) }),
            status: DaemonStatus::Permission,
            last_error: None,
            last_outage: None,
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
            pending_permissions: Vec::new(),
            pending_elicitation: None,
            pending_elicitations: Vec::new(),
            supports_steering: false,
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
                        pr_refresh: signal(HashMap::new()),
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

    #[test]
    fn detects_dynamic_semantic_tag_triggers_and_ignores_non_triggers() {
        // Arbitrary dynamic tags: numeric, words, punctuation, Unicode.
        assert_eq!(
            detect_semantic_trigger("$1", "$1 ", Some(2)),
            Some(SemanticTrigger {
                before: String::new(),
                tag: "1".into(),
                after: String::new(),
            })
        );
        assert_eq!(
            detect_semantic_trigger("$orient", "$orient ", Some(7)),
            Some(SemanticTrigger {
                before: String::new(),
                tag: "orient".into(),
                after: String::new(),
            })
        );
        assert_eq!(
            detect_semantic_trigger("$role", "$role ", Some(5)),
            Some(SemanticTrigger {
                before: String::new(),
                tag: "role".into(),
                after: String::new(),
            })
        );
        assert_eq!(
            detect_semantic_trigger("$-foo", "$-foo ", Some(5)),
            Some(SemanticTrigger {
                before: String::new(),
                tag: "-foo".into(),
                after: String::new(),
            })
        );
        assert_eq!(
            detect_semantic_trigger("$_foo", "$_foo ", Some(5)),
            Some(SemanticTrigger {
                before: String::new(),
                tag: "_foo".into(),
                after: String::new(),
            })
        );
        assert_eq!(
            detect_semantic_trigger("$step.1", "$step.1 ", Some(7)),
            Some(SemanticTrigger {
                before: String::new(),
                tag: "step.1".into(),
                after: String::new(),
            })
        );

        // Surrounding text and newlines.
        assert_eq!(
            detect_semantic_trigger("Intro\n$system-prompt_2\nOutro", "Intro\n$system-prompt_2 \nOutro", Some(22)),
            Some(SemanticTrigger {
                before: "Intro\n".into(),
                tag: "system-prompt_2".into(),
                after: "\nOutro".into(),
            })
        );

        // Trigger after ordinary text and multi-byte UTF-8.
        assert_eq!(
            detect_semantic_trigger("café $contexté", "café $context é", Some(14)),
            Some(SemanticTrigger {
                before: "café ".into(),
                tag: "context".into(),
                after: "é".into(),
            })
        );

        // Trigger when typing space right before an existing space (disambiguated by caret).
        assert_eq!(
            detect_semantic_trigger("Hello $orient world", "Hello $orient  world", Some(13)),
            Some(SemanticTrigger {
                before: "Hello ".into(),
                tag: "orient".into(),
                after: " world".into(),
            })
        );

        // Non-triggers: bare dollar, no leading whitespace boundary, paste, backspace, extra space.
        assert_eq!(detect_semantic_trigger("$", "$ ", Some(1)), None);
        assert_eq!(detect_semantic_trigger("foo$orient", "foo$orient ", Some(10)), None);
        assert_eq!(detect_semantic_trigger("foo$1", "foo$1 ", Some(5)), None);
        assert_eq!(detect_semantic_trigger("", "echo $HOME is set", Some(0)), None);
        assert_eq!(detect_semantic_trigger("$orient x", "$orient ", Some(9)), None);
        assert_eq!(detect_semantic_trigger("$orient ", "$orient  ", Some(8)), None);
    }

    #[test]
    fn serializes_semantic_blocks_preserving_position_and_multiline_content() {
        // Example from spec: single role card.
        assert_eq!(
            serialize_composer_parts(&[
                ComposerPart::Block {
                    tag: "role".into(),
                    content: "You are a senior engineer.".into(),
                },
                ComposerPart::Text(String::new()),
            ]),
            "<role>You are a senior engineer.</role>"
        );

        // Multiline block content + ordinary text before and after.
        assert_eq!(
            serialize_composer_parts(&[
                ComposerPart::Text("Follow these instructions:\n".into()),
                ComposerPart::Block {
                    tag: "role".into(),
                    content: "You are a senior engineer.\nBe concise.".into(),
                },
                ComposerPart::Text("Now review the diff.".into()),
            ]),
            "Follow these instructions:\n<role>You are a senior engineer.\nBe concise.</role>\nNow review the diff."
        );

        // Multiple blocks interleaved with ordinary text.
        assert_eq!(
            serialize_composer_parts(&[
                ComposerPart::Block {
                    tag: "role".into(),
                    content: "Reviewer".into(),
                },
                ComposerPart::Block {
                    tag: "context".into(),
                    content: "Rust GUI".into(),
                },
                ComposerPart::Text(" and also ".into()),
                ComposerPart::Block {
                    tag: "task".into(),
                    content: "Find edge cases".into(),
                },
                ComposerPart::Text(" please.".into()),
            ]),
            "<role>Reviewer</role>\n<context>Rust GUI</context> and also <task>Find edge cases</task> please."
        );

        // Inline surrounding text without trailing whitespace separates cleanly.
        assert_eq!(
            serialize_composer_parts(&[
                ComposerPart::Text("Intro".into()),
                ComposerPart::Block {
                    tag: "focus".into(),
                    content: "performance".into(),
                },
                ComposerPart::Text("Outro".into()),
            ]),
            "Intro\n<focus>performance</focus>\nOutro"
        );

        // Plain text only.
        assert_eq!(
            serialize_composer_parts(&[ComposerPart::Text("  hello world  ".into())]),
            "hello world"
        );
    }

    #[test]
    fn parses_xml_semantic_cards_in_prompts_and_markdown_output() {
        // Single card and arbitrary numeric/word tags.
        assert_eq!(
            parse_semantic_parts("<1>First step</1>\n<orient>Check layout</orient>", false),
            vec![
                ComposerPart::Block { tag: "1".into(), content: "First step".into() },
                ComposerPart::Block { tag: "orient".into(), content: "Check layout".into() },
            ]
        );

        // Strips single outer wrapper newlines inside tags and separator newlines around blocks.
        assert_eq!(
            parse_semantic_parts("Intro\n<orient>\nLine 1\nLine 2\n</orient>\nOutro", true),
            vec![
                ComposerPart::Text("Intro".into()),
                ComposerPart::Block { tag: "orient".into(), content: "Line 1\nLine 2".into() },
                ComposerPart::Text("Outro".into()),
            ]
        );

        // Ignores tags inside inline backticks and fenced code blocks for Markdown output.
        let md = "Use `<role>text</role>` or:\n```xml\n<1>inside fence</1>\n```\n<summary>Real card</summary>";
        assert_eq!(
            parse_semantic_parts(md, true),
            vec![
                ComposerPart::Text("Use `<role>text</role>` or:\n```xml\n<1>inside fence</1>\n```".into()),
                ComposerPart::Block { tag: "summary".into(), content: "Real card".into() },
            ]
        );

        // Leaves unclosed tags, generics, and HTML-with-attributes untouched.
        assert_eq!(
            parse_semantic_parts("Vec<String> and <div class=\"x\">ok</div> and <orient>streaming", true),
            vec![ComposerPart::Text(
                "Vec<String> and <div class=\"x\">ok</div> and <orient>streaming".into()
            )]
        );

        // Nested same-name tags stay balanced.
        assert_eq!(
            parse_semantic_parts("<box>a <box>b</box> c</box>", false),
            vec![ComposerPart::Block { tag: "box".into(), content: "a <box>b</box> c".into() }]
        );
    }

    #[test]
    fn semantic_block_lifecycle_splits_merges_prunes_and_clears_cleanly() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };
        let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
        let run_in_core = |core: &mut Core<ApproxTextEngine>, f: Box<dyn FnOnce()>| {
            let f = RefCell::new(Some(f));
            let done = Rc::new(Cell::new(false));
            let done_inner = done.clone();
            core.apply(Op::Rust(RustOp {
                call: 1,
                run: RustCall::Op(Box::new(move |_| {
                    (f.borrow_mut().take().unwrap())();
                    done_inner.set(true);
                    Ok(Box::new(()) as Box<dyn ToJs>)
                })),
            }))
            .expect("rust op executes cleanly");
            assert!(done.get(), "closure panicked inside reactive runtime");
        };
        run_in_core(
            &mut core,
            Box::new(|| {
                let (owner, (composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
                    create_root(|| {
                        (
                            signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                            signal(Vec::new()),
                            signal(None),
                        )
                    })
                });
                let live = LiveAgent {
                    owner,
                    agent_name: owner.run(|| signal("Agent".into())),
                    harness: "omp".into(),
                    cwd: "/tmp".into(),
                    client: Rc::new(RefCell::new(None)),
                    generation: Rc::new(Cell::new(1)),
                    entries: owner.run(|| signal(Vec::new())),
                    tool_calls: Rc::new(RefCell::new(HashMap::new())),
                    permission: owner.run(|| signal(None)),
                    permission_queue_len: owner.run(|| signal(0)),
                    pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                    question: owner.run(|| signal(None)),
                    pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                    pending_ask_input: Rc::new(RefCell::new(None)),
                    turn_had_ask_tool: Rc::new(Cell::new(false)),
                    turn_had_elicitation: Rc::new(Cell::new(false)),
                    answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                    pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                    turn_pr_refreshed: Rc::new(Cell::new(false)),
                    last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                    error: owner.run(|| signal(None)),
                    composer_segments,
                    attachments,
                    queued_prompts: owner.run(|| signal(Vec::new())),
                    prompt_nav: owner.run(|| signal(None)),
                    supports_steering: owner.run(|| signal(false)),
                    force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                    local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                    submit_pulse: owner.run(|| signal((0, false))),
                    pending_focus,
                    next_image_num: Rc::new(Cell::new(1)),
                    status: owner.run(|| signal(AgentStatus::Idle)),
                    model: owner.run(|| signal(None)),
                    models: owner.run(|| signal(None)),
                    modes: owner.run(|| signal(None)),
                    usage: owner.run(|| signal(None)),
                    applied_default_mode: Rc::new(Cell::new(false)),
                    commands: owner.run(|| signal(Vec::new())),
                    follow_tail: Rc::new(Cell::new(true)),
                    started_at_ms: 0.0,
                    wave_played: Rc::new(Cell::new(true)),
                    active_todo: owner.run(|| signal(None)),
                    active_todo_expanded: owner.run(|| signal(true)),
                    superseded_todos: owner.run(|| signal(HashSet::new())),
                    parked_walk: owner.run(|| signal(None)),
                    paused_walk_badge: owner.run(|| signal(None)),
                    parked_overlay: owner.run(|| signal(None)),
                    parked_count: owner.run(|| signal(0)),
                    pending_queue_clear: Rc::new(RefCell::new(None)),
                    pending_reload: Rc::new(RefCell::new(None)),
                    outage: OutageSignals::new(owner),
                };

                // 1. Typing `$role ` at start creates [Block(role), Text("")], focusing role.
                let initial_id = live.composer_segments.with_untracked(|s| s[0].id);
                let trig = detect_semantic_trigger("$role", "$role ", Some(5)).unwrap();
                transform_text_to_semantic_block(&live, initial_id, trig);
                let role_id = live.composer_segments.with_untracked(|s| {
                    assert_eq!(s.len(), 2);
                    assert!(matches!(&s[0].kind, ComposerSegmentKind::Block { tag, .. } if tag.as_ref() == "role"));
                    assert!(matches!(&s[1].kind, ComposerSegmentKind::Text { .. }));
                    s[0].id
                });
                assert_eq!(live.pending_focus.get_untracked().map(|(_, id, off)| (id, off)), Some((role_id, Some(0))));
                live.composer_segments.with_untracked(|s| s[0].text_signal().set("You are a senior engineer.".into()));
                assert_eq!(serialize_composer(&live), "<role>You are a senior engineer.</role>");

                // 2. Typing `Hello $task world` in the trailing text splits around the new block.
                let trailing_id = live.composer_segments.with_untracked(|s| s[1].id);
                let trig2 = detect_semantic_trigger("Hello $taskworld", "Hello $task world", Some(11)).unwrap();
                transform_text_to_semantic_block(&live, trailing_id, trig2);
                let task_id = live.composer_segments.with_untracked(|s| {
                    assert_eq!(s.len(), 4);
                    assert!(matches!(&s[1].kind, ComposerSegmentKind::Text { .. }));
                    assert!(matches!(&s[2].kind, ComposerSegmentKind::Block { tag, .. } if tag.as_ref() == "task"));
                    assert!(matches!(&s[3].kind, ComposerSegmentKind::Text { .. }));
                    s[2].text_signal().set("Fix bug\nAdd test".into());
                    s[2].id
                });
                assert_eq!(
                    serialize_composer(&live),
                    "<role>You are a senior engineer.</role>\nHello <task>Fix bug\nAdd test</task>\nworld"
                );

                // 3. Removing `task` merges `Hello ` and `world` back together and places caret at join.
                remove_semantic_block(&live, task_id);
                let merged_text_id = live.composer_segments.with_untracked(|s| {
                    assert_eq!(s.len(), 2);
                    assert_eq!(s[1].text_signal().get_untracked(), "Hello world");
                    s[1].id
                });
                assert_eq!(
                    live.pending_focus.get_untracked().map(|(_, id, off)| (id, off)),
                    Some((merged_text_id, Some(6)))
                );

                // 4. Pruning an empty non-trailing text segment removes it, while trailing stays.
                let t0_id = live.composer_segments.with_untracked(|s| s[1].id);
                let trig3 = detect_semantic_trigger("Hello world$notes", "Hello world$notes ", Some(17));
                assert!(trig3.is_none());
                let trig3 = detect_semantic_trigger("Hello $notes", "Hello $notes ", Some(12)).unwrap();
                transform_text_to_semantic_block(&live, t0_id, trig3);
                let (mid_text_id, notes_id, end_text_id) = live.composer_segments.with_untracked(|s| {
                    assert_eq!(s.len(), 4);
                    (s[1].id, s[2].id, s[3].id)
                });
                // Backspace in empty trailing text moves focus to preceding block without dropping trailing text.
                focus_prev_from_empty_text(&live, end_text_id);
                assert_eq!(live.pending_focus.get_untracked().map(|(_, id, off)| (id, off)), Some((notes_id, None)));
                assert_eq!(live.composer_segments.with_untracked(Vec::len), 4);

                // Clearing middle text and blurring prunes the empty middle text segment.
                live.composer_segments.with_untracked(|s| s[1].text_signal().set(String::new()));
                prune_empty_text_segment(&live, mid_text_id);
                assert_eq!(live.composer_segments.with_untracked(Vec::len), 3);
                prune_empty_text_segment(&live, end_text_id);
                assert_eq!(live.composer_segments.with_untracked(Vec::len), 3);

                // 5. Removing blocks restores the single plain text segment.
                remove_semantic_block(&live, notes_id);
                remove_semantic_block(&live, role_id);
                live.composer_segments.with_untracked(|s| {
                    assert_eq!(s.len(), 1);
                    assert_eq!(s[0].text_signal().get_untracked(), "");
                });

                // 6. Pulling back serialized semantic text restores editable cards, and clearing resets cleanly.
                set_composer_plain_text(&live, "<1>First</1>\nHello".into(), true);
                live.composer_segments.with_untracked(|s| {
                    assert_eq!(s.len(), 2);
                    assert!(matches!(&s[0].kind, ComposerSegmentKind::Block { tag, content } if tag.as_ref() == "1" && content.get_untracked() == "First"));
                    assert_eq!(s[1].text_signal().get_untracked(), "Hello");
                });
                set_composer_plain_text(&live, "Hello world".into(), true);
                assert_eq!(composer_single_plain_text(&live).as_deref(), Some("Hello world"));
                clear_composer(&live, true);
                assert!(composer_is_empty_untracked(&live));
                assert_eq!(serialize_composer(&live), "");
                owner.dispose();
            }),
        );
    }

    #[test]
    fn acp_pr_creation_triggers_shell_pr_refresh() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };
        use crate::{collapse::Collapse, settings::Settings};

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("tokio runtime");
        let _rt_guard = rt.enter();

        let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
        let call_id = Cell::new(0_u32);
        let run_in_core = |core: &mut Core<ApproxTextEngine>, f: Box<dyn FnOnce()>| {
            let next_id = call_id.get() + 1;
            call_id.set(next_id);
            let f = RefCell::new(Some(f));
            let done = Rc::new(Cell::new(false));
            let done_inner = done.clone();
            core.apply(Op::Rust(RustOp {
                call: next_id,
                run: RustCall::Op(Box::new(move |_| {
                    (f.borrow_mut().take().unwrap())();
                    done_inner.set(true);
                    Ok(Box::new(()) as Box<dyn ToJs>)
                })),
            }))
            .expect("rust op executes cleanly");
            assert!(done.get(), "closure panicked inside reactive runtime");
        };

        let tab_id = 999_004;
        let shell_cell = Rc::new(Cell::new(None::<Shell>));
        let app_owner_cell = Rc::new(Cell::new(None::<Owner>));
        let live_cell = Rc::new(RefCell::new(None::<LiveAgent>));

        let wait_pr_seq = |core: &mut Core<ApproxTextEngine>, shell: Shell, expected: u64| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            loop {
                core.run_component_tasks();
                let seq = Rc::new(Cell::new(0_u64));
                let seq_in = seq.clone();
                run_in_core(
                    core,
                    Box::new(move || {
                        seq_in.set(shell.pr_refresh.with_untracked(|m| m.get("/tmp").copied().unwrap_or(0)));
                    }),
                );
                if seq.get() >= expected {
                    return seq.get();
                }
                assert!(std::time::Instant::now() < deadline, "timed out waiting for pr_refresh >= {expected}");
                std::thread::sleep(Duration::from_millis(15));
            }
        };

        {
            let (shell_cell, app_owner_cell, live_cell) = (shell_cell.clone(), app_owner_cell.clone(), live_cell.clone());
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
                        pr_refresh: signal(HashMap::new()),
                        sidebar_open: signal(true),
                        collapse: signal(Collapse::default()),
                        collapse_tick: signal(0),
                        panes_overlay: signal(false),
                        focus_pending: signal(false),
                        key_terminal: signal(None),
                        run_id: signal(0),
                    });
                    app_owner_cell.set(Some(app_owner));
                    shell_cell.set(Some(shell));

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

                    app_owner.run(|| {
                        // 1. Replay while Starting must NOT trigger a PR refresh.
                        apply_event(
                            shell,
                            tab_id,
                            &live,
                            AcpEvent::ToolCall(ToolCallData {
                                id: "tc_replay".into(),
                                title: "gh pr create --fill".into(),
                                name: Some("bash".into()),
                                kind: Some("execute".into()),
                                status: ToolStatus::Completed,
                                output: "https://github.com/acme/rivet/pull/1\n".into(),
                                raw_input: Some(serde_json::json!({"command": "gh pr create --fill"})),
                            }),
                        );
                        assert_eq!(shell.pr_refresh.with_untracked(|m| m.get("/tmp").copied().unwrap_or(0)), 0);

                        // 2. Live session: in-progress `gh pr create` does not trigger until Completed.
                        live.status.set(AgentStatus::Running);
                        apply_event(
                            shell,
                            tab_id,
                            &live,
                            AcpEvent::ToolCall(ToolCallData {
                                id: "tc_pr_1".into(),
                                title: "Create PR".into(),
                                name: Some("bash".into()),
                                kind: Some("execute".into()),
                                status: ToolStatus::InProgress,
                                output: String::new(),
                                raw_input: Some(serde_json::json!({"command": "gh pr create --fill"})),
                            }),
                        );
                        assert!(!live.turn_pr_refreshed.get());

                        // 3. Completing `gh pr create` triggers a PR refresh immediately.
                        apply_event(
                            shell,
                            tab_id,
                            &live,
                            AcpEvent::ToolCallUpdate(crate::acp::ToolCallPatch {
                                id: "tc_pr_1".into(),
                                title: None,
                                name: None,
                                kind: None,
                                status: Some(ToolStatus::Completed),
                                output: Some("https://github.com/acme/rivet/pull/42\n".into()),
                                raw_input: None,
                            }),
                        );
                        assert!(live.turn_pr_refreshed.get());
                    });
                    *live_cell.borrow_mut() = Some(live);
                }),
            );
        }

        let shell = shell_cell.get().expect("shell created");
        assert_eq!(wait_pr_seq(&mut core, shell, 1), 1);

        // 4. Read tool printing a PR URL must not refresh, while assistant text
        //    mentioning a PR URL on a new turn's TurnDone triggers a refresh.
        {
            let live = live_cell.borrow().clone().expect("live session");
            let app_owner = app_owner_cell.get().expect("app owner");
            run_in_core(
                &mut core,
                Box::new(move || {
                    app_owner.run(|| {
                        apply_event(
                            shell,
                            tab_id,
                            &live,
                            AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None },
                        );
                        live.status.set(AgentStatus::Running);
                        append_user(&live, "open another PR".into());
                        apply_event(
                            shell,
                            tab_id,
                            &live,
                            AcpEvent::ToolCall(ToolCallData {
                                id: "tc_read".into(),
                                title: "Read src/web.rs".into(),
                                name: Some("read_file".into()),
                                kind: Some("read".into()),
                                status: ToolStatus::Completed,
                                output: "https://github.com/acme/rivet/pull/42/files".into(),
                                raw_input: None,
                            }),
                        );
                        assert!(!live.turn_pr_refreshed.get());

                        append_assistant(&live, "Opened PR https://github.com/acme/rivet/pull/43".into());
                        apply_event(
                            shell,
                            tab_id,
                            &live,
                            AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None },
                        );
                    });
                }),
            );
        }
        assert_eq!(wait_pr_seq(&mut core, shell, 2), 2);

        // Clean up.
        run_in_core(
            &mut core,
            Box::new(move || {
                close(tab_id);
                if let Some(owner) = app_owner_cell.take() {
                    owner.dispose();
                }
            }),
        );
    }

    #[test]
    fn agent_view_component_preserves_markdown_parts_for_live_streamed_replies() {
        use nsh_base::{h_resizable, resizable_panel};
        use nsh_core::{
            ApproxTextEngine, Core, MountItem, Op,
            element::{Root, RustCall, RustOp, ToJs},
        };
        use crate::{collapse::Collapse, settings::Settings, state::AgentTab};

        const TEST_TAB_ID: u64 = 999_891;

        thread_local! {
            static TEST_LIVE: RefCell<Option<LiveAgent>> = const { RefCell::new(None) };
            static TEST_FONT: Cell<f32> = const { Cell::new(0.0) };
        }

        #[component]
        fn TestHost() -> impl IntoElement {
            theme::provide();
            let shell = Shell {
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
                    id: TEST_TAB_ID,
                    cwd: "/tmp".into(),
                    program: "omp".into(),
                    args: vec!["acp".into()],
                    label: "omp".into(),
                    command: "omp acp".into(),
                    status: AgentStatus::Idle,
                    session_id: None,
                    daemon_session_id: None,
                    model: None,
                    prompt: None,
                }]),
                changes: signal(Vec::new()),
                settings_tab: signal(None),
                columns: signal(HashMap::new()),
                statuses: signal(HashMap::new()),
                pr_refresh: signal(HashMap::new()),
                sidebar_open: signal(true),
                collapse: signal(Collapse::default()),
                collapse_tick: signal(0),
                panes_overlay: signal(false),
                focus_pending: signal(false),
                key_terminal: signal(None),
                run_id: signal(0),
            };
            provide_context(shell);
            TEST_FONT.with(|f| f.set(shell.font_size_tracked()));

            let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
                create_root(|| {
                    let initial = vec![ThreadEntry {
                        key: next_key(),
                        kind: EntryKind::Assistant {
                            text: signal("First reply with `alpha`".into()),
                            streaming: signal(false),
                        },
                    }];
                    (
                        signal(initial),
                        signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                        signal(Vec::new()),
                        signal(None),
                    )
                })
            });
            let live = LiveAgent {
                owner,
                agent_name: owner.run(|| signal("Agent".into())),
                harness: "omp".into(),
                cwd: "/tmp".into(),
                client: Rc::new(RefCell::new(None)),
                generation: Rc::new(Cell::new(1)),
                entries,
                tool_calls: Rc::new(RefCell::new(HashMap::new())),
                permission: owner.run(|| signal(None)),
                permission_queue_len: owner.run(|| signal(0)),
                pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                question: owner.run(|| signal(None)),
                pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                pending_ask_input: Rc::new(RefCell::new(None)),
                turn_had_ask_tool: Rc::new(Cell::new(false)),
                turn_had_elicitation: Rc::new(Cell::new(false)),
                answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                turn_pr_refreshed: Rc::new(Cell::new(false)),
                last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                error: owner.run(|| signal(None)),
                composer_segments,
                attachments,
                queued_prompts: owner.run(|| signal(Vec::new())),
                prompt_nav: owner.run(|| signal(None)),
                supports_steering: owner.run(|| signal(false)),
                force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                submit_pulse: owner.run(|| signal((0, false))),
                pending_focus,
                next_image_num: Rc::new(Cell::new(1)),
                status: owner.run(|| signal(AgentStatus::Idle)),
                model: owner.run(|| signal(None)),
                models: owner.run(|| signal(None)),
                modes: owner.run(|| signal(None)),
                usage: owner.run(|| signal(None)),
                applied_default_mode: Rc::new(Cell::new(false)),
                commands: owner.run(|| signal(Vec::new())),
                follow_tail: Rc::new(Cell::new(true)),
                started_at_ms: 0.0,
                wave_played: Rc::new(Cell::new(true)),
                active_todo: owner.run(|| signal(None)),
                active_todo_expanded: owner.run(|| signal(true)),
                superseded_todos: owner.run(|| signal(HashSet::new())),
                parked_walk: owner.run(|| signal(None)),
                paused_walk_badge: owner.run(|| signal(None)),
                parked_overlay: owner.run(|| signal(None)),
                parked_count: owner.run(|| signal(0)),
                pending_queue_clear: Rc::new(RefCell::new(None)),
                pending_reload: Rc::new(RefCell::new(None)),
                outage: OutageSignals::new(owner),
            };
            SESSIONS.with(|s| s.borrow_mut().insert(TEST_TAB_ID, live.clone()));
            TEST_LIVE.with(|c| *c.borrow_mut() = Some(live));

            view().flex_1().child(
                h_resizable().flex_1().child(
                    resizable_panel()
                        .min_size(px(300.0))
                        .child(each(
                            move || vec![TEST_TAB_ID],
                            |id| *id,
                            move |id, _| agent_view().tab(id.get_untracked() as u32).group(0).flex_1().into_element(),
                        )),
                ),
            )
        }

        let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
        core.mount_root(&Root::new::<TestHost>(|| ()));
        let batch1 = core.commit().expect("initial mount commits");

        let base_font = TEST_FONT.with(Cell::get);
        let expected_prose = base_font + 1.0;
        let expected_code = base_font;

        let find_text_sizes = |items: &[MountItem], needle: &str| -> (String, Vec<f32>) {
            items
                .iter()
                .find_map(|item| match item {
                    MountItem::Text { text, .. } if text.text.contains(needle) => {
                        Some((text.text.clone(), text.spans.iter().map(|s| s.style.font_size.0).collect()))
                    }
                    _ => None,
                })
                .unwrap_or_else(|| panic!("expected mounted text containing {needle:?}"))
        };

        let (first_text, first_sizes) = find_text_sizes(&batch1.items, "First reply");
        assert_eq!(first_sizes, vec![expected_prose, expected_code]);
        assert!(first_text.contains('\u{fffc}'), "initial inline code should keep markdown_parts padding");

        // Append a user turn and a brand-new live-streamed assistant reply after
        // ResizablePanel has already rendered (so a new TextView component mounts).
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(|_| {
                let live = TEST_LIVE.with(|c| c.borrow().clone().expect("live"));
                append_user(&live, "follow up".into());
                append_assistant(&live, "Second reply with `beta`".into());
                assert_eq!(live.entries.get_untracked().len(), 3);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("append_assistant succeeds");
        let batch2 = core.commit().expect("live reply commits");

        let (second_text, second_sizes) = find_text_sizes(&batch2.items, "Second reply");
        assert_eq!(
            second_sizes,
            vec![expected_prose, expected_code],
            "live-streamed reply must inherit AgentView's markdown_parts instead of TextView's 15pt/13pt defaults"
        );
        assert!(
            second_text.contains('\u{fffc}'),
            "live-streamed inline code should keep markdown_parts padding"
        );

        // Clean up session state.
        let _ = core.apply(Op::Rust(RustOp {
            call: 2,
            run: RustCall::Op(Box::new(|_| {
                close(TEST_TAB_ID);
                TEST_LIVE.with(|c| c.borrow_mut().take());
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }));
    }

    #[test]
    fn agent_view_component_mounts_dot_wave_shader_with_full_bounds() {
        use nsh_core::{
            ApproxTextEngine, Core, MountItem, Op,
            element::{Root, RustCall, RustOp, ToJs},
        };
        use crate::{collapse::Collapse, settings::Settings, state::AgentTab};

        const TEST_TAB_ID: u64 = 999_892;

        thread_local! {
            static WAVE_PLAYED: RefCell<Option<Rc<Cell<bool>>>> = const { RefCell::new(None) };
        }

        #[component]
        fn TestHost() -> impl IntoElement {
            theme::provide();
            let shell = Shell {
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
                    id: TEST_TAB_ID,
                    cwd: "/tmp".into(),
                    program: "omp".into(),
                    args: vec!["acp".into()],
                    label: "omp".into(),
                    command: "omp acp".into(),
                    status: AgentStatus::Starting,
                    session_id: None,
                    daemon_session_id: None,
                    model: None,
                    prompt: None,
                }]),
                changes: signal(Vec::new()),
                settings_tab: signal(None),
                columns: signal(HashMap::new()),
                statuses: signal(HashMap::new()),
                pr_refresh: signal(HashMap::new()),
                sidebar_open: signal(true),
                collapse: signal(Collapse::default()),
                collapse_tick: signal(0),
                panes_overlay: signal(false),
                focus_pending: signal(false),
                key_terminal: signal(None),
                run_id: signal(0),
            };
            provide_context(shell);

            let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
                create_root(|| {
                    (
                        signal(Vec::new()),
                        signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                        signal(Vec::new()),
                        signal(None),
                    )
                })
            });
            let wave_played = Rc::new(Cell::new(false));
            WAVE_PLAYED.with(|w| *w.borrow_mut() = Some(wave_played.clone()));
            let live = LiveAgent {
                owner,
                agent_name: owner.run(|| signal("Agent".into())),
                harness: "omp".into(),
                cwd: "/tmp".into(),
                client: Rc::new(RefCell::new(None)),
                generation: Rc::new(Cell::new(1)),
                entries,
                tool_calls: Rc::new(RefCell::new(HashMap::new())),
                permission: owner.run(|| signal(None)),
                permission_queue_len: owner.run(|| signal(0)),
                pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                question: owner.run(|| signal(None)),
                pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                pending_ask_input: Rc::new(RefCell::new(None)),
                turn_had_ask_tool: Rc::new(Cell::new(false)),
                turn_had_elicitation: Rc::new(Cell::new(false)),
                answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                turn_pr_refreshed: Rc::new(Cell::new(false)),
                last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                error: owner.run(|| signal(None)),
                composer_segments,
                attachments,
                queued_prompts: owner.run(|| signal(Vec::new())),
                prompt_nav: owner.run(|| signal(None)),
                supports_steering: owner.run(|| signal(false)),
                force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                submit_pulse: owner.run(|| signal((0, false))),
                pending_focus,
                next_image_num: Rc::new(Cell::new(1)),
                status: owner.run(|| signal(AgentStatus::Starting)),
                model: owner.run(|| signal(None)),
                models: owner.run(|| signal(None)),
                modes: owner.run(|| signal(None)),
                usage: owner.run(|| signal(None)),
                applied_default_mode: Rc::new(Cell::new(false)),
                commands: owner.run(|| signal(Vec::new())),
                follow_tail: Rc::new(Cell::new(true)),
                started_at_ms: nsh_core::time::unix_ms(),
                wave_played,
                active_todo: owner.run(|| signal(None)),
                active_todo_expanded: owner.run(|| signal(false)),
                superseded_todos: owner.run(|| signal(HashSet::new())),
                parked_walk: owner.run(|| signal(None)),
                paused_walk_badge: owner.run(|| signal(None)),
                parked_overlay: owner.run(|| signal(None)),
                parked_count: owner.run(|| signal(0)),
                pending_queue_clear: Rc::new(RefCell::new(None)),
                pending_reload: Rc::new(RefCell::new(None)),
                outage: OutageSignals::new(owner),
            };
            SESSIONS.with(|s| s.borrow_mut().insert(TEST_TAB_ID, live));

            view().flex_1().child(agent_view().tab(TEST_TAB_ID as u32).group(0).flex_1())
        }

        let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
        core.mount_root(&Root::new::<TestHost>(|| ()));
        let batch = core.commit().expect("initial mount commits");

        let shader_id = batch
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::Shader { id, layer: Some(_) } => Some(*id),
                _ => None,
            })
            .expect("AgentView must emit a mounted MountItem::Shader layer for the dot-wave backdrop");

        let shader_frame = batch
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::Frame { id, frame } if *id == shader_id => Some(*frame),
                _ => None,
            })
            .expect("dot-wave ShaderView must receive a layout frame");
        assert!(
            (shader_frame.size.width.0 - 800.0).abs() < 1.0 && (shader_frame.size.height.0 - 600.0).abs() < 1.0,
            "dot-wave ShaderView should fill the AgentView container, got {:?}",
            shader_frame.size
        );
        assert!(
            WAVE_PLAYED.with(|w| w.borrow().as_ref().is_some_and(|flag| flag.get())),
            "initial mount of a starting ACP session should trigger the one-shot load wave"
        );

        let _ = core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(|_| {
                close(TEST_TAB_ID);
                WAVE_PLAYED.with(|w| w.borrow_mut().take());
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }));
    }

    #[test]
    fn agent_view_focuses_composer_on_click_column_activation_and_window_focus() {
        use nsh_core::{
            ApproxTextEngine, Command, Core, EventKind, EventPayload, MountItem, Op,
            desktop::{WindowMode, WindowPlacement, WindowState},
            element::{Environment, Root, RustCall, RustOp, ToJs},
            platform::Os,
        };
        use crate::{collapse::Collapse, panes::Columns, settings::Settings, state::AgentTab};

        const TEST_TAB_ID: u64 = 999_893;
        const OTHER_TAB_ID: u64 = 999_894;

        thread_local! {
            static TEST_SHELL: RefCell<Option<Shell>> = const { RefCell::new(None) };
            static TEST_GROUPS: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
        }

        #[component]
        fn TestHost() -> impl IntoElement {
            theme::provide();
            let mut cols = Columns::default();
            cols.add(OTHER_TAB_ID, true);
            let other_group = cols.active_group;
            cols.add(TEST_TAB_ID, true);
            let acp_group = cols.active_group;
            // Start with the non-ACP column active so the ACP tab mounts inactive.
            cols.active_group = other_group;
            TEST_GROUPS.with(|g| g.set((other_group, acp_group)));

            let mut columns = HashMap::new();
            columns.insert("/tmp".to_owned(), cols);
            let shell = Shell {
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
                    id: TEST_TAB_ID,
                    cwd: "/tmp".into(),
                    program: "omp".into(),
                    args: vec!["acp".into()],
                    label: "omp".into(),
                    command: "omp acp".into(),
                    status: AgentStatus::Idle,
                    session_id: None,
                    daemon_session_id: None,
                    model: None,
                    prompt: None,
                }]),
                changes: signal(Vec::new()),
                settings_tab: signal(None),
                columns: signal(columns),
                statuses: signal(HashMap::new()),
                pr_refresh: signal(HashMap::new()),
                sidebar_open: signal(true),
                collapse: signal(Collapse::default()),
                collapse_tick: signal(0),
                panes_overlay: signal(false),
                focus_pending: signal(false),
                key_terminal: signal(None),
                run_id: signal(0),
            };
            provide_context(shell);
            TEST_SHELL.with(|s| *s.borrow_mut() = Some(shell));

            let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
                create_root(|| {
                    let block = ComposerSegment::new_block(Owner::current(), "role", "reviewer".into());
                    let text = ComposerSegment::new_text_in_current_owner("check this".into());
                    (
                        signal(Vec::new()),
                        signal(vec![block, text]),
                        signal(Vec::new()),
                        signal(None),
                    )
                })
            });
            let live = LiveAgent {
                owner,
                agent_name: owner.run(|| signal("Agent".into())),
                harness: "omp".into(),
                cwd: "/tmp".into(),
                client: Rc::new(RefCell::new(None)),
                generation: Rc::new(Cell::new(1)),
                entries,
                tool_calls: Rc::new(RefCell::new(HashMap::new())),
                permission: owner.run(|| signal(None)),
                permission_queue_len: owner.run(|| signal(0)),
                pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                question: owner.run(|| signal(None)),
                pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                pending_ask_input: Rc::new(RefCell::new(None)),
                turn_had_ask_tool: Rc::new(Cell::new(false)),
                turn_had_elicitation: Rc::new(Cell::new(false)),
                answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                turn_pr_refreshed: Rc::new(Cell::new(false)),
                last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                error: owner.run(|| signal(None)),
                composer_segments,
                attachments,
                queued_prompts: owner.run(|| signal(Vec::new())),
                prompt_nav: owner.run(|| signal(None)),
                supports_steering: owner.run(|| signal(false)),
                force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                submit_pulse: owner.run(|| signal((0, false))),
                pending_focus,
                next_image_num: Rc::new(Cell::new(1)),
                status: owner.run(|| signal(AgentStatus::Idle)),
                model: owner.run(|| signal(None)),
                models: owner.run(|| signal(None)),
                modes: owner.run(|| signal(None)),
                usage: owner.run(|| signal(None)),
                applied_default_mode: Rc::new(Cell::new(false)),
                commands: owner.run(|| signal(Vec::new())),
                follow_tail: Rc::new(Cell::new(true)),
                started_at_ms: 0.0,
                wave_played: Rc::new(Cell::new(true)),
                active_todo: owner.run(|| signal(None)),
                active_todo_expanded: owner.run(|| signal(false)),
                superseded_todos: owner.run(|| signal(HashSet::new())),
                parked_walk: owner.run(|| signal(None)),
                paused_walk_badge: owner.run(|| signal(None)),
                parked_overlay: owner.run(|| signal(None)),
                parked_count: owner.run(|| signal(0)),
                pending_queue_clear: Rc::new(RefCell::new(None)),
                pending_reload: Rc::new(RefCell::new(None)),
                outage: OutageSignals::new(owner),
            };
            SESSIONS.with(|s| s.borrow_mut().insert(TEST_TAB_ID, live));

            view().flex_1().child(agent_view().tab(TEST_TAB_ID as u32).group(acp_group as u32).flex_1())
        }

        let set_window_focused = |core: &mut Core<ApproxTextEngine>, focused: bool| {
            let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(800.0), px(600.0)));
            let mut state = WindowState::new(bounds, WindowPlacement::new(WindowMode::Normal, bounds));
            state.focused = focused;
            core.set_environment(Environment {
                os: Os::MacOs,
                window_state: Some(state),
                ..Default::default()
            });
        };

        let focused_inputs = |batch: Option<&nsh_core::MountBatch>| -> Vec<u32> {
            batch
                .into_iter()
                .flat_map(|b| b.items.iter())
                .filter_map(|item| match item {
                    MountItem::Command { id, command: Command::Focus } => Some(*id),
                    _ => None,
                })
                .collect()
        };

        let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
        set_window_focused(&mut core, true);
        core.mount_root(&Root::new::<TestHost>(|| ()));
        let batch1 = core.commit().expect("initial mount commits");

        let (other_group, acp_group) = TEST_GROUPS.with(Cell::get);
        let input_ids: Vec<u32> = batch1
            .items
            .iter()
            .filter_map(|item| match item {
                MountItem::Create { id, kind: nsh_core::ViewKind::Input } => Some(*id),
                _ => None,
            })
            .collect();
        assert_eq!(input_ids.len(), 2, "expected semantic block input + trailing text input");
        let block_input_id = batch1
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::Input { id, config } if config.placeholder == "Write role…" => Some(*id),
                _ => None,
            })
            .expect("semantic block input should mount");
        let text_input_id = *input_ids
            .iter()
            .find(|&&id| id != block_input_id)
            .expect("trailing text input should mount");

        // TestHost mounts a root view under ROOT_ID, and AgentView is its single child.
        let host_view_id = batch1
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::Insert { parent, child, .. } if *parent == nsh_core::ROOT_ID => Some(*child),
                _ => None,
            })
            .expect("TestHost root view should be inserted under ROOT_ID");
        let agent_root_id = batch1
            .items
            .iter()
            .find_map(|item| match item {
                MountItem::Insert { parent, child, .. } if *parent == host_view_id => Some(*child),
                _ => None,
            })
            .expect("AgentView root should be inserted under TestHost root");

        // 1. Inactive ACP column must not steal focus on mount or OS window refocus.
        assert!(focused_inputs(Some(&batch1)).is_empty(), "inactive ACP tab should not emit Focus on mount");
        set_window_focused(&mut core, false);
        let _ = core.commit();
        set_window_focused(&mut core, true);
        let batch_inactive_win = core.commit();
        assert!(
            focused_inputs(batch_inactive_win.as_ref()).is_empty(),
            "OS window focus must not steal focus when another column is active"
        );

        // 2. Clicking the ACP view activates its column and focuses the trailing composer input.
        assert!(core.component_event(agent_root_id, EventKind::Press, &EventPayload::None));
        let batch_click = core.commit();
        assert!(
            focused_inputs(batch_click.as_ref()).contains(&text_input_id),
            "clicking AgentView should focus the composer input, got {:?}",
            focused_inputs(batch_click.as_ref())
        );
        let _ = core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(move |_| {
                let shell = TEST_SHELL.with(|s| s.borrow().expect("shell"));
                assert_eq!(
                    shell.columns.with_untracked(|c| c.get("/tmp").map(|cols| cols.active_group)),
                    Some(acp_group),
                    "clicking AgentView should activate its column"
                );
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }));

        // 3. Regaining OS window focus while ACP column is active focuses the composer input.
        set_window_focused(&mut core, false);
        let _ = core.commit();
        set_window_focused(&mut core, true);
        let batch_win_focus = core.commit();
        assert!(
            focused_inputs(batch_win_focus.as_ref()).contains(&text_input_id),
            "regaining OS window focus should focus the composer input, got {:?}",
            focused_inputs(batch_win_focus.as_ref())
        );

        // 4. Focusing and blurring the semantic block card remembers it as the refocus target.
        assert!(core.component_event(block_input_id, EventKind::Focus, &EventPayload::None));
        let _ = core.commit();
        assert!(core.component_event(block_input_id, EventKind::Blur, &EventPayload::None));
        let _ = core.commit();
        set_window_focused(&mut core, false);
        let _ = core.commit();
        set_window_focused(&mut core, true);
        let batch_block_refocus = core.commit();
        assert!(
            focused_inputs(batch_block_refocus.as_ref()).contains(&block_input_id),
            "regaining focus should restore focus to the last focused semantic block input, got {:?}",
            focused_inputs(batch_block_refocus.as_ref())
        );

        // 5. While panes_overlay is open, OS window focus must not steal focus; closing it restores focus.
        let _ = core.apply(Op::Rust(RustOp {
            call: 2,
            run: RustCall::Op(Box::new(|_| {
                let shell = TEST_SHELL.with(|s| s.borrow().expect("shell"));
                shell.panes_overlay.set(true);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }));
        let _ = core.commit();
        set_window_focused(&mut core, false);
        let _ = core.commit();
        set_window_focused(&mut core, true);
        let batch_overlay_win = core.commit();
        assert!(
            focused_inputs(batch_overlay_win.as_ref()).is_empty(),
            "OS window focus must not focus composer while panes overlay is open"
        );
        let _ = core.apply(Op::Rust(RustOp {
            call: 3,
            run: RustCall::Op(Box::new(|_| {
                let shell = TEST_SHELL.with(|s| s.borrow().expect("shell"));
                shell.panes_overlay.set(false);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }));
        let batch_overlay_close = core.commit();
        assert!(
            focused_inputs(batch_overlay_close.as_ref()).contains(&block_input_id),
            "closing panes overlay should focus the composer input"
        );

        // 6. Switching away to another column and back via focus_column focuses the composer input.
        let _ = core.apply(Op::Rust(RustOp {
            call: 4,
            run: RustCall::Op(Box::new(move |_| {
                let shell = TEST_SHELL.with(|s| s.borrow().expect("shell"));
                shell.focus_column(other_group);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }));
        let _ = core.commit();
        let _ = core.apply(Op::Rust(RustOp {
            call: 5,
            run: RustCall::Op(Box::new(move |_| {
                let shell = TEST_SHELL.with(|s| s.borrow().expect("shell"));
                shell.focus_column(acp_group);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }));
        let batch_col_focus = core.commit();
        assert!(
            focused_inputs(batch_col_focus.as_ref()).contains(&block_input_id),
            "activating ACP column should focus the composer input"
        );

        // Clean up session state.
        let _ = core.apply(Op::Rust(RustOp {
            call: 6,
            run: RustCall::Op(Box::new(|_| {
                close(TEST_TAB_ID);
                TEST_SHELL.with(|s| s.borrow_mut().take());
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }));
    }

    #[test]
    fn parses_omp_phased_todo_output_without_duplicating_remaining_items() {
        let output = "\
Remaining items (3):
  - Run pytest, ruff, pyright for ticket-to-gherkin, uat-restate, uat-telemetry [in_progress] (Verify & Push)
  - Run repo checks (check-agent-docs, check-repo-guards, check-doc-drift, ripwire) [pending] (Verify & Push)
  - Commit, push, and reply on thread #4761488187 [pending] (Verify & Push)
Overall: 2/5 done, 3 open.
Active phase 2/2 \"Verify & Push\" (0/3).
  Implement:
    - [X] Fetch `state` and `team.states` together on every `post.snapshot()` page (deleting `_state_selection`/`_next_state`/`_workflow_state`)
    - [X] Add regression test for team move between comment pages and update page-2 snapshot test mocks
  Verify & Push:
    - [ ] Run pytest, ruff, pyright for ticket-to-gherkin, uat-restate, uat-telemetry
    - [ ] Run repo checks (check-agent-docs, check-repo-guards, check-doc-drift, ripwire)
    - [ ] Commit, push, and reply on thread #4761488187";

        let snap = parse_todo_snapshot(output, None).expect("parsed OMP todo snapshot");
        assert_eq!(snap.phases.len(), 2);
        assert_eq!(snap.phases[0].title.as_deref(), Some("Implement"));
        assert_eq!(snap.phases[0].items.len(), 2);
        assert_eq!(snap.phases[0].items[0].status, TodoStatus::Completed);
        assert_eq!(snap.phases[0].items[1].status, TodoStatus::Completed);

        assert_eq!(snap.phases[1].title.as_deref(), Some("Verify & Push"));
        assert_eq!(snap.phases[1].items.len(), 3);
        // Cross-referenced `[in_progress]` from `Remaining items` upgrades `[ ]` -> `InProgress`.
        assert_eq!(snap.phases[1].items[0].status, TodoStatus::InProgress);
        assert_eq!(snap.phases[1].items[1].status, TodoStatus::Pending);
        assert!(snap.phases[1].items[1].text.contains("(check-agent-docs, check-repo-guards, check-doc-drift, ripwire)"));
        assert_eq!(snap.phases[1].items[2].status, TodoStatus::Pending);

        assert_eq!(snap.active_phase_index, Some(1));
        assert_eq!(snap.active_phase_title(), Some("Verify & Push"));
        assert_eq!(snap.overall_done, 2);
        assert_eq!(snap.overall_total, 5);
        assert_eq!(snap.overall_open, 3);
        assert_eq!(snap.footer_summary(), "2 of 5 done · 3 open · phase 2/2");

        // Also backfills a trailing phase whose body was truncated before its items.
        let truncated = "\
Remaining items (2):
  - Run pytest [in_progress] (Verify & Push)
  - Commit and push [pending] (Verify & Push)
Overall: 1/3 done, 2 open.
Active phase 2/2 \"Verify & Push\" (0/2).
  Implement:
    - [X] Update snapshot fetch
  Verify & Push:";
        let snap_trunc = parse_todo_snapshot(truncated, None).expect("parsed truncated OMP todo");
        assert_eq!(snap_trunc.phases.len(), 2);
        assert_eq!(snap_trunc.phases[1].items.len(), 2);
        assert_eq!(snap_trunc.phases[1].items[0].status, TodoStatus::InProgress);
        assert_eq!(snap_trunc.phases[1].items[1].status, TodoStatus::Pending);
    }

    #[test]
    fn parses_structured_json_todo_inputs_and_flat_checklists() {
        // Claude Code `TodoWrite` rawInput when output is a plain confirmation string.
        let claude_input = serde_json::json!({
            "todos": [
                { "content": "Inspect question card", "status": "completed" },
                { "content": "Design todo card", "status": "in_progress", "notes": "Match 15px radio rings" },
                { "content": "Run cargo test", "status": "pending" }
            ]
        });
        let snap = parse_todo_snapshot("Todos have been modified successfully.", Some(&claude_input))
            .expect("falls back to TodoWrite rawInput");
        assert_eq!(snap.phases.len(), 1);
        assert_eq!(snap.phases[0].title, None);
        assert_eq!(snap.phases[0].items.len(), 3);
        assert_eq!(snap.phases[0].items[0].status, TodoStatus::Completed);
        assert_eq!(snap.phases[0].items[1].status, TodoStatus::InProgress);
        assert_eq!(snap.phases[0].items[1].details.as_deref(), Some("Match 15px radio rings"));
        assert_eq!(snap.overall_done, 1);
        assert_eq!(snap.overall_total, 3);
        assert_eq!(snap.overall_open, 2);
        assert_eq!(snap.footer_summary(), "1 of 3 done · 2 open");

        // Codex `update_plan` rawInput with explanation.
        let codex_input = serde_json::json!({
            "explanation": "Focusing on parser coverage next",
            "plan": [
                { "step": "Add parser", "status": "completed" },
                { "step": "Add unit tests", "status": "completed" }
            ]
        });
        let plan = parse_todo_snapshot("", Some(&codex_input)).expect("parses Codex plan");
        assert!(plan.all_complete());
        assert_eq!(plan.summary_note.as_deref(), Some("Focusing on parser coverage next"));
        assert_eq!(plan.footer_summary(), "2 of 2 done · all complete");

        // OMP `todo_write` replace ops rawInput while tool is still running.
        let omp_ops = serde_json::json!({
            "ops": [
                {
                    "op": "replace",
                    "phases": [
                        {
                            "name": "Build",
                            "tasks": [
                                { "content": "Wire card", "status": "in_progress" },
                                { "content": "Verify tests", "status": "pending" }
                            ]
                        }
                    ]
                }
            ]
        });
        let omp = parse_todo_snapshot("", Some(&omp_ops)).expect("parses OMP ops");
        assert_eq!(omp.phases[0].title.as_deref(), Some("Build"));
        assert_eq!(omp.active_item().map(|(_, i)| i.text.as_str()), Some("Wire card"));

        // Plain markdown checklist with parenthetical status.
        let md = "- [x] Done step\n- [ ] Active step (in_progress)\n- [-] Skipped step\n";
        let flat = parse_todo_snapshot(md, None).expect("parses markdown checklist");
        assert_eq!(flat.phases[0].items[0].status, TodoStatus::Completed);
        assert_eq!(flat.phases[0].items[1].status, TodoStatus::InProgress);
        assert_eq!(flat.phases[0].items[1].text, "Active step");
        assert_eq!(flat.phases[0].items[2].status, TodoStatus::Cancelled);
    }

    #[test]
    fn latest_todo_card_expands_and_auto_collapses_previous_snapshots() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };
        let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(|_| {
                let owner = Owner::detached();
                let live = LiveAgent {
                    owner,
                    agent_name: owner.run(|| signal("Agent".into())),
                    harness: "omp".into(),
                    cwd: "/tmp".into(),
                    client: Rc::new(RefCell::new(None)),
                    generation: Rc::new(Cell::new(1)),
                    entries: owner.run(|| signal(Vec::new())),
                    tool_calls: Rc::new(RefCell::new(HashMap::new())),
                    permission: owner.run(|| signal(None)),
                    permission_queue_len: owner.run(|| signal(0)),
                    pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                    question: owner.run(|| signal(None)),
                    pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                    pending_ask_input: Rc::new(RefCell::new(None)),
                    turn_had_ask_tool: Rc::new(Cell::new(false)),
                    turn_had_elicitation: Rc::new(Cell::new(false)),
                    answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                    pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                    turn_pr_refreshed: Rc::new(Cell::new(false)),
                    last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                    error: owner.run(|| signal(None)),
                    composer_segments: owner.run(|| signal(Vec::new())),
                    attachments: owner.run(|| signal(Vec::new())),
                    queued_prompts: owner.run(|| signal(Vec::new())),
                    prompt_nav: owner.run(|| signal(None)),
                    supports_steering: owner.run(|| signal(false)),
                    force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                    local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                    submit_pulse: owner.run(|| signal((0, false))),
                    pending_focus: owner.run(|| signal(None)),
                    next_image_num: Rc::new(Cell::new(1)),
                    status: owner.run(|| signal(AgentStatus::Running)),
                    model: owner.run(|| signal(None)),
                    models: owner.run(|| signal(None)),
                    modes: owner.run(|| signal(None)),
                    usage: owner.run(|| signal(None)),
                    applied_default_mode: Rc::new(Cell::new(false)),
                    commands: owner.run(|| signal(Vec::new())),
                    follow_tail: Rc::new(Cell::new(true)),
                    started_at_ms: 0.0,
                    wave_played: Rc::new(Cell::new(true)),
                    active_todo: owner.run(|| signal(None)),
                    active_todo_expanded: owner.run(|| signal(true)),
                    superseded_todos: owner.run(|| signal(HashSet::new())),
                    parked_walk: owner.run(|| signal(None)),
                    paused_walk_badge: owner.run(|| signal(None)),
                    parked_overlay: owner.run(|| signal(None)),
                    parked_count: owner.run(|| signal(0)),
                    pending_queue_clear: Rc::new(RefCell::new(None)),
                    pending_reload: Rc::new(RefCell::new(None)),
                    outage: OutageSignals::new(owner),
                };

                let mk_tool = |name: &str| {
                    owner.run(|| ToolSignals {
                        key: next_key(),
                        title: signal(name.to_owned()),
                        name: signal(Some(name.to_owned())),
                        kind: signal(None),
                        status: signal(ToolStatus::Completed),
                        output: signal(String::new()),
                        raw_input: signal(None),
                        expanded: signal(false),
                        animate_in: signal(None),
                    })
                };

                let todo1 = mk_tool("todo");
                live.tool_calls.borrow_mut().insert("tc_1".into(), todo1);
                reveal_tool(&live, todo1, None);
                assert!(todo1.expanded.get_untracked(), "first todo card opens expanded");

                let subagent = mk_tool("task");
                live.tool_calls.borrow_mut().insert("tc_2".into(), subagent);
                reveal_tool(&live, subagent, None);
                assert!(!subagent.expanded.get_untracked(), "non-todo cards keep default collapsed state");
                assert!(todo1.expanded.get_untracked(), "non-todo tools do not collapse active todo card");

                let todo2 = mk_tool("todo_write");
                live.tool_calls.borrow_mut().insert("tc_3".into(), todo2);
                reveal_tool(&live, todo2, None);
                assert!(!todo1.expanded.get_untracked(), "older todo card auto-collapses on newer todo");
                assert!(todo2.expanded.get_untracked(), "newest todo card opens expanded");
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("todo lifecycle test passes");
    }

    #[test]
    fn todo_card_anchors_at_composer_until_completed_and_preserves_finished_cards() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };
        let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(|_| {
                let owner = Owner::detached();
                let live = LiveAgent {
                    owner,
                    agent_name: owner.run(|| signal("Agent".into())),
                    harness: "omp".into(),
                    cwd: "/tmp".into(),
                    client: Rc::new(RefCell::new(None)),
                    generation: Rc::new(Cell::new(1)),
                    entries: owner.run(|| signal(Vec::new())),
                    tool_calls: Rc::new(RefCell::new(HashMap::new())),
                    permission: owner.run(|| signal(None)),
                    permission_queue_len: owner.run(|| signal(0)),
                    pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                    question: owner.run(|| signal(None)),
                    pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                    pending_ask_input: Rc::new(RefCell::new(None)),
                    turn_had_ask_tool: Rc::new(Cell::new(false)),
                    turn_had_elicitation: Rc::new(Cell::new(false)),
                    answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                    pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                    turn_pr_refreshed: Rc::new(Cell::new(false)),
                    last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                    error: owner.run(|| signal(None)),
                    composer_segments: owner.run(|| signal(Vec::new())),
                    attachments: owner.run(|| signal(Vec::new())),
                    queued_prompts: owner.run(|| signal(Vec::new())),
                    prompt_nav: owner.run(|| signal(None)),
                    supports_steering: owner.run(|| signal(false)),
                    force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                    local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                    submit_pulse: owner.run(|| signal((0, false))),
                    pending_focus: owner.run(|| signal(None)),
                    next_image_num: Rc::new(Cell::new(1)),
                    status: owner.run(|| signal(AgentStatus::Running)),
                    model: owner.run(|| signal(None)),
                    models: owner.run(|| signal(None)),
                    modes: owner.run(|| signal(None)),
                    usage: owner.run(|| signal(None)),
                    applied_default_mode: Rc::new(Cell::new(false)),
                    commands: owner.run(|| signal(Vec::new())),
                    follow_tail: Rc::new(Cell::new(true)),
                    started_at_ms: 0.0,
                    wave_played: Rc::new(Cell::new(true)),
                    active_todo: owner.run(|| signal(None)),
                    active_todo_expanded: owner.run(|| signal(true)),
                    superseded_todos: owner.run(|| signal(HashSet::new())),
                    parked_walk: owner.run(|| signal(None)),
                    paused_walk_badge: owner.run(|| signal(None)),
                    parked_overlay: owner.run(|| signal(None)),
                    parked_count: owner.run(|| signal(0)),
                    pending_queue_clear: Rc::new(RefCell::new(None)),
                    pending_reload: Rc::new(RefCell::new(None)),
                    outage: OutageSignals::new(owner),
                };

                let mk_todo = |status: ToolStatus, out: &str| {
                    owner.run(|| ToolSignals {
                        key: next_key(),
                        title: signal("todo_write".to_owned()),
                        name: signal(Some("todo_write".to_owned())),
                        kind: signal(None),
                        status: signal(status),
                        output: signal(out.to_owned()),
                        raw_input: signal(None),
                        expanded: signal(false),
                        animate_in: signal(None),
                    })
                };

                // 1. First incomplete todo anchors in composer (open by default) and hides inline.
                let todo1 = mk_todo(ToolStatus::Completed, "- [~] Build parser\n- [ ] Add tests");
                live.tool_calls.borrow_mut().insert("tc_1".into(), todo1);
                reveal_tool(&live, todo1, None);
                assert_eq!(live.active_todo.get_untracked().map(|t| t.key), Some(todo1.key));
                assert!(live.active_todo_expanded.get_untracked());
                assert!(is_todo_tool_anchored_untracked(todo1));
                assert!(is_todo_hidden_inline(todo1, live.active_todo.get_untracked(), live.superseded_todos));

                // 2. Updated incomplete todo supersedes #1, stays anchored, and preserves user collapse.
                live.active_todo_expanded.set(false);
                let todo2 = mk_todo(ToolStatus::Completed, "- [x] Build parser\n- [~] Add tests");
                live.tool_calls.borrow_mut().insert("tc_2".into(), todo2);
                reveal_tool(&live, todo2, None);
                assert_eq!(live.active_todo.get_untracked().map(|t| t.key), Some(todo2.key));
                assert!(!live.active_todo_expanded.get_untracked());
                assert!(is_todo_hidden_inline(todo1, live.active_todo.get_untracked(), live.superseded_todos));
                assert!(is_todo_hidden_inline(todo2, live.active_todo.get_untracked(), live.superseded_todos));

                // 3. A failed todo call without a snapshot must not clobber active #2.
                let failed = mk_todo(ToolStatus::Failed, "invalid schema");
                live.tool_calls.borrow_mut().insert("tc_err".into(), failed);
                reveal_tool(&live, failed, None);
                assert_eq!(live.active_todo.get_untracked().map(|t| t.key), Some(todo2.key));

                // 4. Completing all items unanchors #3 from the composer and reveals it inline.
                let todo3 = mk_todo(ToolStatus::Completed, "- [x] Build parser\n- [x] Add tests");
                live.tool_calls.borrow_mut().insert("tc_3".into(), todo3);
                reveal_tool(&live, todo3, None);
                assert_eq!(live.active_todo.get_untracked().map(|t| t.key), Some(todo3.key));
                assert!(!is_todo_tool_anchored_untracked(todo3));
                assert!(is_todo_hidden_inline(todo2, live.active_todo.get_untracked(), live.superseded_todos));
                assert!(!is_todo_hidden_inline(todo3, live.active_todo.get_untracked(), live.superseded_todos));

                // 5. Starting a fresh todo later keeps completed #3 visible inline and reopens #4 expanded.
                let todo4 = mk_todo(ToolStatus::Completed, "- [~] Ship release\n- [ ] Announce");
                live.tool_calls.borrow_mut().insert("tc_4".into(), todo4);
                reveal_tool(&live, todo4, None);
                assert_eq!(live.active_todo.get_untracked().map(|t| t.key), Some(todo4.key));
                assert!(live.active_todo_expanded.get_untracked());
                assert!(is_todo_tool_anchored_untracked(todo4));
                assert!(!is_todo_hidden_inline(todo3, live.active_todo.get_untracked(), live.superseded_todos));
                assert!(is_todo_hidden_inline(todo4, live.active_todo.get_untracked(), live.superseded_todos));

                // 6. Manually dismissing #4 unanchors it and reveals it inline.
                live.active_todo.set(None);
                assert!(!is_todo_hidden_inline(todo4, live.active_todo.get_untracked(), live.superseded_todos));

                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("anchored todo lifecycle test passes");
    }

    #[test]
    fn answered_elicitation_does_not_reopen_same_question_after_ask_tool_completion() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };
        let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(|_| {
                let owner = Owner::detached();
                let shell = owner.run(|| Shell {
                    settings: signal(crate::settings::Settings {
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
                    pr_refresh: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(crate::collapse::Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                });
                let tab_id = 9901;
                let live = LiveAgent {
                    owner,
                    agent_name: owner.run(|| signal("Agent".into())),
                    harness: "omp".into(),
                    cwd: "/tmp".into(),
                    client: Rc::new(RefCell::new(None)),
                    generation: Rc::new(Cell::new(1)),
                    entries: owner.run(|| signal(Vec::new())),
                    tool_calls: Rc::new(RefCell::new(HashMap::new())),
                    permission: owner.run(|| signal(None)),
                    permission_queue_len: owner.run(|| signal(0)),
                    pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                    question: owner.run(|| signal(None)),
                    pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                    pending_ask_input: Rc::new(RefCell::new(None)),
                    turn_had_ask_tool: Rc::new(Cell::new(false)),
                    turn_had_elicitation: Rc::new(Cell::new(false)),
                    answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                    pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                    turn_pr_refreshed: Rc::new(Cell::new(false)),
                    last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                    error: owner.run(|| signal(None)),
                    composer_segments: owner.run(|| signal(Vec::new())),
                    attachments: owner.run(|| signal(Vec::new())),
                    queued_prompts: owner.run(|| signal(Vec::new())),
                    prompt_nav: owner.run(|| signal(None)),
                    supports_steering: owner.run(|| signal(false)),
                    force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                    local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                    submit_pulse: owner.run(|| signal((0, false))),
                    pending_focus: owner.run(|| signal(None)),
                    next_image_num: Rc::new(Cell::new(1)),
                    status: owner.run(|| signal(AgentStatus::Running)),
                    model: owner.run(|| signal(None)),
                    models: owner.run(|| signal(None)),
                    modes: owner.run(|| signal(None)),
                    usage: owner.run(|| signal(None)),
                    applied_default_mode: Rc::new(Cell::new(false)),
                    commands: owner.run(|| signal(Vec::new())),
                    follow_tail: Rc::new(Cell::new(true)),
                    started_at_ms: 0.0,
                    wave_played: Rc::new(Cell::new(true)),
                    active_todo: owner.run(|| signal(None)),
                    active_todo_expanded: owner.run(|| signal(true)),
                    superseded_todos: owner.run(|| signal(HashSet::new())),
                    parked_walk: owner.run(|| signal(None)),
                    paused_walk_badge: owner.run(|| signal(None)),
                    parked_overlay: owner.run(|| signal(None)),
                    parked_count: owner.run(|| signal(0)),
                    pending_queue_clear: Rc::new(RefCell::new(None)),
                    pending_reload: Rc::new(RefCell::new(None)),
                    outage: OutageSignals::new(owner),
                };

                let raw_ask_input = serde_json::json!({
                    "questions": [{
                        "question": "Where should the TODO card live?",
                        "options": ["Full-width card", "Detail drawer"]
                    }]
                });

                // 1. Agent starts `ask` tool with rawInput.
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::ToolCall(ToolCallData {
                        id: "tc_ask_1".into(),
                        title: "ask".into(),
                        name: Some("ask".into()),
                        kind: None,
                        status: ToolStatus::InProgress,
                        output: String::new(),
                        raw_input: Some(raw_ask_input.clone()),
                    }),
                );

                // 2. Agent sends interactive ACP elicitation -> question card appears once.
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::ElicitationRequest(crate::acp::ElicitationRequest {
                        request_id: serde_json::json!(101),
                        message: "Where should the TODO card live?".into(),
                        fields: vec![crate::acp::ElicitationField {
                            key: "placement".into(),
                            label: "Where should the TODO card live?".into(),
                            description: None,
                            required: true,
                            kind: ElicitationFieldKind::SingleSelect(vec![
                                crate::acp::ElicitationOption {
                                    value: "card".into(),
                                    label: "Full-width card".into(),
                                    description: None,
                                },
                                crate::acp::ElicitationOption {
                                    value: "drawer".into(),
                                    label: "Detail drawer".into(),
                                    description: None,
                                },
                            ]),
                        }],
                    }),
                );
                assert!(live.question.with_untracked(Option::is_some));

                // 3. User answers the elicitation card.
                activate_question_option(shell, tab_id, &live, 0, 0);
                assert!(live.question.with_untracked(Option::is_none));

                // 4. Agent finishes `ask` tool call and echoes `rawInput` on completion.
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::ToolCallUpdate(crate::acp::ToolCallPatch {
                        id: "tc_ask_1".into(),
                        title: None,
                        name: Some("ask".into()),
                        kind: None,
                        status: Some(ToolStatus::Completed),
                        output: Some("Answered: Full-width card".into()),
                        raw_input: Some(raw_ask_input.clone()),
                    }),
                );

                // 5. Agent emits a normal numbered summary and ends the turn.
                append_assistant(&live, "Done! Summary:\n1. Added card\n2. Added tests".into());
                apply_turn_done(shell, tab_id, &live, Some("end_turn".into()), None);
                assert!(
                    live.question.with_untracked(Option::is_none),
                    "completed ask tool after answered elicitation must not reopen the question card"
                );

                // 6. On a subsequent turn WITHOUT elicitation, non-interactive `ask_question` still works.
                live.status.set(AgentStatus::Running);
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::ToolCall(ToolCallData {
                        id: "tc_ask_2".into(),
                        title: "ask_question".into(),
                        name: Some("ask_question".into()),
                        kind: None,
                        status: ToolStatus::Completed,
                        output: String::new(),
                        raw_input: Some(raw_ask_input),
                    }),
                );
                apply_turn_done(shell, tab_id, &live, Some("end_turn".into()), None);
                assert!(
                    live.question.with_untracked(Option::is_some),
                    "non-elicitation ask tool fallback still opens ReplyPrompt once"
                );

                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("elicitation deduplication test passes");
    }

    #[test]
    fn caret_edge_detection_handles_newlines_selection_and_soft_wrap() {
        assert_eq!(caret_at_segment_edges("", (0, 0), None), (true, true));
        assert_eq!(caret_at_segment_edges("hello", (2, 2), None), (true, true));
        assert_eq!(caret_at_segment_edges("hello", (1, 4), None), (false, false));
        assert_eq!(caret_at_segment_edges("line1\nline2\nline3", (3, 3), None), (true, false));
        assert_eq!(caret_at_segment_edges("line1\nline2\nline3", (8, 8), None), (false, false));
        assert_eq!(caret_at_segment_edges("line1\nline2\nline3", (14, 14), None), (false, true));
        // Soft-wrapped 2-line single paragraph (content_h = 36, line_h = 18, top_pad = 8):
        // visual line 0 (y = 8) is top-only; visual line 1 (y = 26) is bottom-only.
        assert_eq!(caret_at_segment_edges("wrapped text", (2, 2), Some((8.0, 18.0, 36.0, 8.0))), (true, false));
        assert_eq!(caret_at_segment_edges("wrapped text", (10, 10), Some((26.0, 18.0, 36.0, 8.0))), (false, true));
    }

    #[test]
    fn keyboard_navigation_moves_across_semantic_blocks_and_queue_bar_actions() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };
        let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(|_| {
                let owner = Owner::detached();
                let shell = owner.run(|| Shell {
                    settings: signal(crate::settings::Settings {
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
                    pr_refresh: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(crate::collapse::Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                });
                let live = owner.run(|| {
                    let text0 = ComposerSegment::new_text(owner, "intro".into());
                    let block = ComposerSegment::new_block(owner, SharedString::from("role"), "reviewer".into());
                    let text1 = ComposerSegment::new_text(owner, String::new());
                    LiveAgent {
                        owner,
                        agent_name: signal("omp".into()),
                        harness: "omp".into(),
                        cwd: "/tmp".into(),
                        client: Rc::new(RefCell::new(None)),
                        generation: Rc::new(Cell::new(1)),
                        entries: signal(Vec::new()),
                        tool_calls: Rc::new(RefCell::new(HashMap::new())),
                        permission: signal(None),
                        permission_queue_len: signal(0),
                        pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                        question: signal(None),
                        pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                        pending_ask_input: Rc::new(RefCell::new(None)),
                        turn_had_ask_tool: Rc::new(Cell::new(false)),
                        turn_had_elicitation: Rc::new(Cell::new(false)),
                        answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                        pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                        turn_pr_refreshed: Rc::new(Cell::new(false)),
                        last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                        error: signal(None),
                        composer_segments: signal(vec![text0, block, text1]),
                        attachments: signal(Vec::new()),
                        queued_prompts: signal(Vec::new()),
                        prompt_nav: signal(None),
                        supports_steering: signal(true),
                        force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                        local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                        submit_pulse: signal((0, false)),
                        pending_focus: signal(None),
                        next_image_num: Rc::new(Cell::new(1)),
                        status: signal(AgentStatus::Running),
                        model: signal(None),
                        models: signal(None),
                        modes: signal(None),
                        usage: signal(None),
                        applied_default_mode: Rc::new(Cell::new(false)),
                        commands: signal(Vec::new()),
                        follow_tail: Rc::new(Cell::new(true)),
                        started_at_ms: 0.0,
                        wave_played: Rc::new(Cell::new(true)),
                        active_todo: signal(None),
                        active_todo_expanded: signal(true),
                        superseded_todos: signal(HashSet::new()),
                        parked_walk: signal(None),
                        paused_walk_badge: signal(None),
                        parked_overlay: signal(None),
                        parked_count: signal(0),
                        pending_queue_clear: Rc::new(RefCell::new(None)),
                        pending_reload: Rc::new(RefCell::new(None)),
                        outage: OutageSignals::in_current_owner(),
                    }
                });

                let (id0, id1, id2) = live
                    .composer_segments
                    .with_untracked(|s| (s[0].id, s[1].id, s[2].id));

                // 1. Down from intro text moves INTO semantic block (caret at start).
                assert!(navigate_composer_down(&live, id0));
                assert!(matches!(live.pending_focus.get_untracked(), Some((_, tid, Some(0))) if tid == id1));

                // 2. Down from semantic block leaves block into trailing text (caret at start).
                assert!(navigate_composer_down(&live, id1));
                assert!(matches!(live.pending_focus.get_untracked(), Some((_, tid, Some(0))) if tid == id2));

                // 3. Up from trailing text moves back INTO semantic block (caret at end).
                assert!(navigate_composer_up(&live, id2));
                assert!(matches!(live.pending_focus.get_untracked(), Some((_, tid, None)) if tid == id1));

                // 4. Up from semantic block leaves block into intro text (caret at end).
                assert!(navigate_composer_up(&live, id1));
                assert!(matches!(live.pending_focus.get_untracked(), Some((_, tid, None)) if tid == id0));

                // 5. Up from segment 0 with no queued or sent prompts does nothing.
                assert!(!navigate_composer_up(&live, id0));
                assert_eq!(live.prompt_nav.get_untracked(), None);

                // 6. Enqueue two prompts; Up from segment 0 highlights the newest (bottom-most)
                //    queued prompt with Edit selected by default so Enter edits it.
                enqueue_prompt(&live, "first queued".into(), Vec::new());
                enqueue_prompt(&live, "second queued".into(), Vec::new());
                let (q0, q1) = live.queued_prompts.with_untracked(|q| (q[0].id, q[1].id));
                assert!(navigate_composer_up(&live, id0));
                assert_eq!(
                    live.prompt_nav.get_untracked(),
                    Some(PromptNav::Queued { queued_id: q1, action: QueueAction::Edit })
                );
                assert_eq!(
                    selected_queue_action(live.prompt_nav.get_untracked(), q1, AgentStatus::Running, true),
                    Some(QueueAction::Edit)
                );

                // 7. Right cycles Edit -> Steer -> Force -> Cancel -> Edit; Left reverses.
                move_queue_action(&live, 1);
                assert_eq!(
                    selected_queue_action(live.prompt_nav.get_untracked(), q1, AgentStatus::Running, true),
                    Some(QueueAction::Steer)
                );
                move_queue_action(&live, 1);
                assert_eq!(
                    selected_queue_action(live.prompt_nav.get_untracked(), q1, AgentStatus::Running, true),
                    Some(QueueAction::Force)
                );
                move_queue_action(&live, 1);
                assert_eq!(
                    selected_queue_action(live.prompt_nav.get_untracked(), q1, AgentStatus::Running, true),
                    Some(QueueAction::Cancel)
                );
                move_queue_action(&live, -1);
                assert_eq!(
                    selected_queue_action(live.prompt_nav.get_untracked(), q1, AgentStatus::Running, true),
                    Some(QueueAction::Force)
                );

                // 8. Without steering (e.g. agy), actions are [Edit, Force, Cancel]; Idle is [Edit, Send, Cancel].
                assert_eq!(
                    queue_actions_for(AgentStatus::Running, false),
                    &[QueueAction::Edit, QueueAction::Force, QueueAction::Cancel]
                );
                assert_eq!(
                    queue_actions_for(AgentStatus::Idle, true),
                    &[QueueAction::Edit, QueueAction::Send, QueueAction::Cancel]
                );

                // 9. Activating Cancel removes the highlighted queued item and moves prompt_nav
                //    to the remaining queued item (defaulting to Edit); cancelling the last item
                //    clears prompt_nav back to None.
                move_queue_action(&live, 1); // back to Cancel on q1
                activate_prompt_nav(shell, 1, &live);
                assert_eq!(live.queued_prompts.with_untracked(Vec::len), 1);
                assert_eq!(
                    live.prompt_nav.get_untracked(),
                    Some(PromptNav::Queued { queued_id: q0, action: QueueAction::Edit })
                );
                move_queue_action(&live, -1); // wraps from Edit to Cancel on q0
                activate_prompt_nav(shell, 1, &live);
                assert!(live.queued_prompts.with_untracked(Vec::is_empty));
                assert_eq!(live.prompt_nav.get_untracked(), None);

                // 10. Semantic block at index 0 with no queue inserts a leading text segment on Up.
                live.composer_segments.update(|s| {
                    s.remove(0);
                });
                assert!(navigate_composer_up(&live, id1));
                assert_eq!(live.composer_segments.with_untracked(Vec::len), 3);
                assert!(matches!(
                    live.composer_segments.with_untracked(|s| s[0].kind.clone()),
                    ComposerSegmentKind::Text { .. }
                ));

                // 11. Full vertical prompt navigation: queued prompts (bottom-to-top) ->
                //     sent user prompts in the transcript (newest-to-oldest) -> Enter edits.
                let (u0_key, u1_key) = owner.run(|| {
                    let k0 = next_key();
                    let k1 = next_key();
                    let note_att = Attachment {
                        id: next_key(),
                        tag: "[Note: spec]".into(),
                        kind: AttachmentKind::Note {
                            name: "spec".into(),
                            content: "details".into(),
                        },
                    };
                    live.entries.set(vec![
                        ThreadEntry {
                            key: k0,
                            kind: EntryKind::User {
                                text: signal("first sent <ctx>alpha</ctx>".into()),
                                attachments: signal(vec![note_att]),
                                animate_in: signal(None),
                            },
                        },
                        ThreadEntry {
                            key: next_key(),
                            kind: EntryKind::Assistant {
                                text: signal("assistant reply".into()),
                                streaming: signal(false),
                            },
                        },
                        ThreadEntry {
                            key: k1,
                            kind: EntryKind::User {
                                text: signal("second sent".into()),
                                attachments: signal(Vec::new()),
                                animate_in: signal(None),
                            },
                        },
                    ]);
                    (k0, k1)
                });
                enqueue_prompt(&live, "queued one".into(), Vec::new());
                enqueue_prompt(&live, "queued two".into(), Vec::new());
                let (qa, qb) = live.queued_prompts.with_untracked(|q| (q[0].id, q[1].id));

                let leading_id = live.composer_segments.with_untracked(|s| s[0].id);
                // Up from composer enters bottom-most queued prompt (qb) with Edit selected.
                assert!(navigate_composer_up(&live, leading_id));
                assert_eq!(
                    live.prompt_nav.get_untracked(),
                    Some(PromptNav::Queued { queued_id: qb, action: QueueAction::Edit })
                );
                // Up -> qa -> u1 -> u0 -> stays clamped at u0.
                assert!(move_prompt_nav_vertical(&live, -1));
                assert_eq!(
                    live.prompt_nav.get_untracked(),
                    Some(PromptNav::Queued { queued_id: qa, action: QueueAction::Edit })
                );
                assert!(move_prompt_nav_vertical(&live, -1));
                assert_eq!(live.prompt_nav.get_untracked(), Some(PromptNav::Sent { entry_key: u1_key }));
                assert!(move_prompt_nav_vertical(&live, -1));
                assert_eq!(live.prompt_nav.get_untracked(), Some(PromptNav::Sent { entry_key: u0_key }));
                assert!(move_prompt_nav_vertical(&live, -1));
                assert_eq!(live.prompt_nav.get_untracked(), Some(PromptNav::Sent { entry_key: u0_key }));

                // Removing an unrelated queued prompt does NOT clear our sent-prompt highlight.
                remove_queued_prompt(&live, qa);
                assert_eq!(live.prompt_nav.get_untracked(), Some(PromptNav::Sent { entry_key: u0_key }));

                // Hitting Enter on highlighted sent prompt u0 pulls its text, semantic blocks,
                // and cloned attachments into the composer for editing while keeping the entry intact.
                activate_prompt_nav(shell, 1, &live);
                assert_eq!(live.prompt_nav.get_untracked(), None);
                assert_eq!(
                    serialize_composer_parts(&composer_snapshot(&live)),
                    "first sent <ctx>alpha</ctx>"
                );
                assert_eq!(live.attachments.with_untracked(Vec::len), 1);
                assert_eq!(live.entries.with_untracked(Vec::len), 3);

                // Re-enter Up from composer -> hits remaining queued prompt qb;
                // hitting Enter pulls qb out of the queue into the composer (replacing draft).
                let top_seg = live.composer_segments.with_untracked(|s| s[0].id);
                assert!(navigate_composer_up(&live, top_seg));
                assert_eq!(
                    live.prompt_nav.get_untracked(),
                    Some(PromptNav::Queued { queued_id: qb, action: QueueAction::Edit })
                );
                activate_prompt_nav(shell, 1, &live);
                assert_eq!(live.prompt_nav.get_untracked(), None);
                assert!(live.queued_prompts.with_untracked(Vec::is_empty));
                assert_eq!(serialize_composer_parts(&composer_snapshot(&live)), "queued two");
                assert!(live.attachments.with_untracked(Vec::is_empty));

                // Down from the bottom-most highlighted prompt exits cleanly back to composer (None).
                let top_seg = live.composer_segments.with_untracked(|s| s[0].id);
                assert!(navigate_composer_up(&live, top_seg));
                assert_eq!(live.prompt_nav.get_untracked(), Some(PromptNav::Sent { entry_key: u1_key }));
                assert!(!move_prompt_nav_vertical(&live, 1));
                assert_eq!(live.prompt_nav.get_untracked(), None);

                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("keyboard navigation test passes");
    }

    #[test]
    fn prompt_nav_scroll_target_keeps_highlighted_prompt_in_view() {
        // Already comfortably visible: no scroll needed.
        assert_eq!(prompt_nav_scroll_target(120.0, 48.0, 50.0, 400.0, false), None);
        // Above viewport: scrolls up to prompt_y - pad.
        assert_eq!(prompt_nav_scroll_target(40.0, 48.0, 200.0, 400.0, false), Some(16.0));
        // Near top edge: clamps to 0.
        assert_eq!(prompt_nav_scroll_target(10.0, 48.0, 200.0, 400.0, false), Some(0.0));
        // Hidden behind sticky prompt overlay: scrolls up to un-float the real bubble.
        assert_eq!(prompt_nav_scroll_target(300.0, 48.0, 310.0, 400.0, true), Some(276.0));
        // Below viewport: scrolls down so bottom edge sits pad above viewport bottom.
        assert_eq!(prompt_nav_scroll_target(520.0, 60.0, 100.0, 400.0, false), Some(204.0));
    }

    #[test]
    fn parked_q_strict_walk_keeps_plain_questions_live_and_records_answers() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };

        let tmp_root = std::env::temp_dir().join(format!("rivet-agent-q-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let tmp_root_run = tmp_root.clone();

        let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(move |_| {
                parked_queue::set_test_queue_root(Some(tmp_root_run.clone()));
                let owner = Owner::detached();
                let shell = owner.run(|| Shell {
                    settings: signal(crate::settings::Settings {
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
                    pr_refresh: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(crate::collapse::Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                });
                let live = owner.run(|| {
                    let assistant_text = signal(
                        "Found 2 issues:\n- `src/retry.rs:42` skips timestamp write\n- stale flag in `src/flags.rs:10`"
                            .to_owned(),
                    );
                    LiveAgent {
                        owner,
                        agent_name: signal("Claude".into()),
                        harness: "claude".into(),
                        cwd: "/tmp".into(),
                        client: Rc::new(RefCell::new(None)),
                        generation: Rc::new(Cell::new(1)),
                        entries: signal(vec![ThreadEntry {
                            key: 1,
                            kind: EntryKind::Assistant {
                                text: assistant_text,
                                streaming: signal(false),
                            },
                        }]),
                        tool_calls: Rc::new(RefCell::new(HashMap::new())),
                        permission: signal(None),
                        permission_queue_len: signal(0),
                        pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                        question: signal(None),
                        pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                        pending_ask_input: Rc::new(RefCell::new(None)),
                        turn_had_ask_tool: Rc::new(Cell::new(false)),
                        turn_had_elicitation: Rc::new(Cell::new(false)),
                        answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                        pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                        turn_pr_refreshed: Rc::new(Cell::new(false)),
                        last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                        error: signal(None),
                        composer_segments: signal(vec![ComposerSegment::new_text(owner, String::new())]),
                        attachments: signal(Vec::new()),
                        queued_prompts: signal(Vec::new()),
                        prompt_nav: signal(None),
                        supports_steering: signal(false),
                        force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                        local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                        submit_pulse: signal((0, true)),
                        pending_focus: signal(None),
                        next_image_num: Rc::new(Cell::new(1)),
                        status: signal(AgentStatus::Idle),
                        model: signal(None),
                        models: signal(None),
                        modes: signal(None),
                        usage: signal(None),
                        applied_default_mode: Rc::new(Cell::new(false)),
                        commands: signal(Vec::new()),
                        follow_tail: Rc::new(Cell::new(true)),
                        started_at_ms: 0.0,
                        wave_played: Rc::new(Cell::new(true)),
                        active_todo: signal(None),
                        active_todo_expanded: signal(true),
                        superseded_todos: signal(HashSet::new()),
                        parked_walk: signal(None),
                        paused_walk_badge: signal(None),
                        parked_overlay: signal(None),
                        parked_count: signal(0),
                        pending_queue_clear: Rc::new(RefCell::new(None)),
                        pending_reload: Rc::new(RefCell::new(None)),
                        outage: OutageSignals::in_current_owner(),
                    }
                });

                // 1. Bare `@rivet/q` splits the latest assistant list into a collapsed 1-at-a-time walk.
                set_composer_plain_text(&live, "@rivet/q".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                let walk = live.parked_walk.get_untracked().expect("walk started");
                assert_eq!(walk.items.len(), 2);
                assert_eq!(walk.cursor, 0);
                assert!(!walk.expanded);

                // 2. Strict mode: plain follow-up question passes through to ACP without moving cursor,
                //    auto-prepending a `<q-item>` semantic block once per cursor while leaving slash commands alone.
                set_composer_plain_text(&live, "why does retry skip the timestamp?".into(), false);
                assert!(!try_handle_parked_command(shell, 1, &live, &[]));
                assert_eq!(live.parked_walk.get_untracked().unwrap().cursor, 0);
                assert_eq!(prepend_walk_focus_if_needed(&live, "/compact".into()), "/compact");
                let first_sent = prepend_walk_focus_if_needed(&live, "why does retry skip the timestamp?".into());
                assert_eq!(
                    first_sent,
                    "<q-item>1/2: `src/retry.rs:42` skips timestamp write</q-item>\nwhy does retry skip the timestamp?"
                );
                assert_eq!(
                    parse_semantic_parts(&first_sent, false),
                    vec![
                        ComposerPart::Block {
                            tag: "q-item".into(),
                            content: "1/2: `src/retry.rs:42` skips timestamp write".into(),
                        },
                        ComposerPart::Text("\nwhy does retry skip the timestamp?".into()),
                    ]
                );
                assert_eq!(
                    prepend_walk_focus_if_needed(&live, "and on restart?".into()),
                    "and on restart?"
                );

                // 3. `@rivet/q <note>` queues the item, records the answer under item 0, and advances to item 1.
                set_composer_plain_text(&live, "@rivet/q write timestamp on retry".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                assert_eq!(live.parked_count.get_untracked(), 1);
                let walk = live.parked_walk.get_untracked().expect("walk still active");
                assert_eq!(walk.cursor, 1);
                assert_eq!(
                    walk.items[0].answer,
                    Some(WalkAnswer::Queued("write timestamp on retry".into()))
                );
                // Advancing to item 1 emits item 1's `<q-item>` block on the next submission,
                // unless the draft already contains a `<q-item>` block (e.g., prompt pullback).
                assert_eq!(
                    prepend_walk_focus_if_needed(&live, "<q-item>custom</q-item>\nquestion".into()),
                    "<q-item>custom</q-item>\nquestion"
                );
                assert_eq!(
                    prepend_walk_focus_if_needed(&live, "is this flag still read?".into()),
                    "<q-item>2/2: stale flag in `src/flags.rs:10`</q-item>\nis this flag still read?"
                );

                // 4. `skip` marks item 1 skipped and finishes the walk with a summary notice.
                set_composer_plain_text(&live, "skip".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                assert!(live.parked_walk.get_untracked().is_none());
                assert_eq!(
                    live.parked_overlay.get_untracked(),
                    Some(ParkedOverlay::Notice("Done — 1 queued.".into()))
                );

                // 5. `@rivet/q list` loads the persisted item and `@rivet/q clear` asks confirmation before truncating.
                set_composer_plain_text(&live, "@rivet/q list".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                assert!(matches!(
                    live.parked_overlay.get_untracked(),
                    Some(ParkedOverlay::List { ref items }) if items.len() == 1
                ));
                set_composer_plain_text(&live, "@rivet/q clear".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                assert_eq!(
                    live.parked_overlay.get_untracked(),
                    Some(ParkedOverlay::ConfirmClear { count: 1 })
                );
                confirm_clear_parked(&live);
                assert_eq!(live.parked_count.get_untracked(), 0);

                // 6. Walk shorthands: bare `@q` enqueues current item as-is, `@q <note>` queues note, `@next` / `@skip` advance.
                set_composer_plain_text(&live, "@rivet/q\n- Fix retry in `src/retry.rs:42`\n- Clean up stale flag\n- Drop old cache".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                assert_eq!(live.parked_walk.get_untracked().unwrap().items.len(), 3);

                set_composer_plain_text(&live, "@q".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                assert_eq!(live.parked_count.get_untracked(), 1);
                let walk = live.parked_walk.get_untracked().expect("walk on item 1");
                assert_eq!(walk.cursor, 1);
                assert_eq!(
                    walk.items[0].answer,
                    Some(WalkAnswer::Queued("Fix retry in `src/retry.rs:42`".into()))
                );

                set_composer_plain_text(&live, "@next".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                let walk = live.parked_walk.get_untracked().expect("walk on item 2");
                assert_eq!(walk.cursor, 2);
                assert_eq!(walk.items[1].answer, Some(WalkAnswer::Skipped));

                set_composer_plain_text(&live, "@q drop legacy cache key".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                assert!(live.parked_walk.get_untracked().is_none());
                assert_eq!(live.parked_count.get_untracked(), 2);
                assert_eq!(
                    live.parked_overlay.get_untracked(),
                    Some(ParkedOverlay::Notice("Done — 2 queued.".into()))
                );

                // `@end` closes the walk early without clearing queued items.
                set_composer_plain_text(&live, "@rivet/q\nOnly one item".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                set_composer_plain_text(&live, "@end".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                assert!(live.parked_walk.get_untracked().is_none());
                assert_eq!(live.parked_count.get_untracked(), 2);

                // `@plan` ends the walk and queues the combined plan prompt (or notices if session exited).
                set_composer_plain_text(&live, "@rivet/q\nOnly one item".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                set_composer_plain_text(&live, "@plan".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                assert!(live.parked_walk.get_untracked().is_none());

                // `@skip` finishes a 1-item walk cleanly.
                set_composer_plain_text(&live, "@rivet/q\nOnly one item".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                set_composer_plain_text(&live, "@skip".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                assert!(live.parked_walk.get_untracked().is_none());
                assert_eq!(
                    live.parked_overlay.get_untracked(),
                    Some(ParkedOverlay::Notice("Done — 0 queued.".into()))
                );

                parked_queue::set_test_queue_root(None);
                let _ = std::fs::remove_dir_all(&tmp_root_run);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("parked q strict walk test passes");
    }

    #[test]
    fn parked_q_walk_persists_across_restart_and_resumes_after_exit() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };

        let tmp_root = std::env::temp_dir().join(format!(
            "rivet-agent-q-persist-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_root);
        let tmp_root_run = tmp_root.clone();

        let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(move |_| {
                parked_queue::set_test_queue_root(Some(tmp_root_run.clone()));
                let owner = Owner::detached();
                let make_live = |cwd: &str| {
                    owner.run(|| LiveAgent {
                        owner,
                        agent_name: signal("Claude".into()),
                        harness: "claude".into(),
                        cwd: cwd.into(),
                        client: Rc::new(RefCell::new(None)),
                        generation: Rc::new(Cell::new(1)),
                        entries: signal(vec![ThreadEntry {
                            key: 1,
                            kind: EntryKind::Assistant {
                                text: signal(
                                    "- Fix retry in `src/retry.rs:42`\n- Drop stale flag\n- Clean up old cache".into(),
                                ),
                                streaming: signal(false),
                            },
                        }]),
                        tool_calls: Rc::new(RefCell::new(HashMap::new())),
                        permission: signal(None),
                        permission_queue_len: signal(0),
                        pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                        question: signal(None),
                        pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                        pending_ask_input: Rc::new(RefCell::new(None)),
                        turn_had_ask_tool: Rc::new(Cell::new(false)),
                        turn_had_elicitation: Rc::new(Cell::new(false)),
                        answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                        pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                        turn_pr_refreshed: Rc::new(Cell::new(false)),
                        last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                        error: signal(None),
                        composer_segments: signal(vec![ComposerSegment::new_text(owner, String::new())]),
                        attachments: signal(Vec::new()),
                        queued_prompts: signal(Vec::new()),
                        prompt_nav: signal(None),
                        supports_steering: signal(false),
                        force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                        local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                        submit_pulse: signal((0, true)),
                        pending_focus: signal(None),
                        next_image_num: Rc::new(Cell::new(1)),
                        status: signal(AgentStatus::Idle),
                        model: signal(None),
                        models: signal(None),
                        modes: signal(None),
                        usage: signal(None),
                        applied_default_mode: Rc::new(Cell::new(false)),
                        commands: signal(Vec::new()),
                        follow_tail: Rc::new(Cell::new(true)),
                        started_at_ms: 0.0,
                        wave_played: Rc::new(Cell::new(true)),
                        active_todo: signal(None),
                        active_todo_expanded: signal(true),
                        superseded_todos: signal(HashSet::new()),
                        parked_walk: signal(None),
                        paused_walk_badge: signal(None),
                        parked_overlay: signal(None),
                        parked_count: signal(0),
                        pending_queue_clear: Rc::new(RefCell::new(None)),
                        pending_reload: Rc::new(RefCell::new(None)),
                        outage: OutageSignals::in_current_owner(),
                    })
                };
                let shell = owner.run(|| Shell {
                    settings: signal(crate::settings::Settings {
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
                    agents: signal(vec![crate::state::AgentTab {
                        id: 1,
                        cwd: "/tmp/persist-repo".into(),
                        program: "claude".into(),
                        args: Vec::new(),
                        label: "Claude".into(),
                        command: "claude".into(),
                        status: AgentStatus::Idle,
                        session_id: Some("sess-persist-1".into()),
                        daemon_session_id: Some("acp-persist-1".into()),
                        model: None,
                        prompt: None,
                    }]),
                    changes: signal(Vec::new()),
                    settings_tab: signal(None),
                    columns: signal(HashMap::new()),
                    statuses: signal(HashMap::new()),
                    pr_refresh: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(crate::collapse::Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                });

                let live = make_live("/tmp/persist-repo");

                // 1. Start a walk, queue item 0, advance to item 1, and mark item 1 focus sent.
                set_composer_plain_text(&live, "@rivet/q".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                set_composer_plain_text(&live, "@q write retry timestamp".into(), false);
                assert!(try_handle_parked_command(shell, 1, &live, &[]));
                let _ = prepend_walk_focus_if_needed(&live, "is this flag still used?".into());
                persist_active_walk(shell, 1, &live);

                // 2. Simulate a Rivet restart (brand new LiveAgent) while walk is active:
                //    auto-restores exact cursor, answers, and last_sent_cursor.
                let restarted = make_live("/tmp/persist-repo");
                restore_persisted_walk(shell, 1, &restarted, false);
                let restored_walk = restarted.parked_walk.get_untracked().expect("walk auto-restored");
                assert_eq!(restored_walk.cursor, 1);
                assert_eq!(restored_walk.items.len(), 3);
                assert_eq!(
                    restored_walk.items[0].answer,
                    Some(WalkAnswer::Queued("write retry timestamp".into()))
                );
                assert_eq!(restored_walk.last_sent_cursor, Some(1));
                assert_eq!(restarted.paused_walk_badge.get_untracked(), None);

                // 3. Exit with `@end`: pauses walk on disk and shows `resume q · 2/3` badge.
                set_composer_plain_text(&restarted, "@end".into(), false);
                assert!(try_handle_parked_command(shell, 1, &restarted, &[]));
                assert!(restarted.parked_walk.get_untracked().is_none());
                assert_eq!(restarted.paused_walk_badge.get_untracked(), Some((2, 3)));

                // 4. Restarting while paused does NOT auto-open walk, but restores the resume badge.
                let restarted_paused = make_live("/tmp/persist-repo");
                restore_persisted_walk(shell, 1, &restarted_paused, false);
                assert!(restarted_paused.parked_walk.get_untracked().is_none());
                assert_eq!(restarted_paused.paused_walk_badge.get_untracked(), Some((2, 3)));

                // 5. `@rivet/q resume` brings it back at item 2/3 and clears `last_sent_cursor`
                //    so the next message re-anchors `<q-item>`.
                set_composer_plain_text(&restarted_paused, "@rivet/q resume".into(), false);
                assert!(try_handle_parked_command(shell, 1, &restarted_paused, &[]));
                let resumed = restarted_paused.parked_walk.get_untracked().expect("walk resumed");
                assert_eq!(resumed.cursor, 1);
                assert_eq!(resumed.last_sent_cursor, None);
                assert!(!resumed.from_paste);
                assert_eq!(restarted_paused.paused_walk_badge.get_untracked(), None);

                // 6. Fresh-session Ready fallback keeps the active walk open and flips `from_paste = true`.
                apply_event(
                    shell,
                    1,
                    &restarted_paused,
                    AcpEvent::Ready {
                        session_id: "sess-fresh-fallback".into(),
                        agent_name: Some("Claude".into()),
                        model: None,
                        models: None,
                        modes: None,
                    },
                );
                let after_fallback = restarted_paused
                    .parked_walk
                    .get_untracked()
                    .expect("walk survives fresh session fallback");
                assert!(after_fallback.from_paste);
                assert_eq!(after_fallback.cursor, 1);

                // 7. Finish the remaining items: badge stays None, yet `@rivet/q resume` still
                //    reopens the completed walk expanded so the user can revisit any item.
                set_composer_plain_text(&restarted_paused, "@skip".into(), false);
                assert!(try_handle_parked_command(shell, 1, &restarted_paused, &[]));
                set_composer_plain_text(&restarted_paused, "@skip".into(), false);
                assert!(try_handle_parked_command(shell, 1, &restarted_paused, &[]));
                assert!(restarted_paused.parked_walk.get_untracked().is_none());
                assert_eq!(restarted_paused.paused_walk_badge.get_untracked(), None);

                set_composer_plain_text(&restarted_paused, "@rivet/q resume".into(), false);
                assert!(try_handle_parked_command(shell, 1, &restarted_paused, &[]));
                let reopened = restarted_paused
                    .parked_walk
                    .get_untracked()
                    .expect("completed walk reopened");
                assert!(reopened.expanded);
                assert_eq!(reopened.items.len(), 3);

                // 8. Pause then dismiss removes the saved walk so `@rivet/q resume` reports none.
                set_composer_plain_text(&restarted_paused, "@end".into(), false);
                assert!(try_handle_parked_command(shell, 1, &restarted_paused, &[]));
                dismiss_paused_walk(shell, 1, &restarted_paused);
                // Also remove the pre-fallback entry so cwd fallback finds nothing.
                parked_queue::delete_session_walk(WalkSessionKey {
                    session_id: Some("sess-persist-1"),
                    daemon_session_id: Some("acp-persist-1"),
                    cwd: "/tmp/persist-repo",
                });
                set_composer_plain_text(&restarted_paused, "@rivet/q resume".into(), false);
                assert!(try_handle_parked_command(shell, 1, &restarted_paused, &[]));
                assert!(restarted_paused.parked_walk.get_untracked().is_none());
                assert_eq!(
                    restarted_paused.parked_overlay.get_untracked(),
                    Some(ParkedOverlay::Notice("No walk to resume.".into()))
                );

                parked_queue::set_test_queue_root(None);
                let _ = std::fs::remove_dir_all(&tmp_root_run);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("parked q persistence and resume test passes");
    }

    #[test]
    fn concurrent_permissions_queue_fifo_and_prune_on_tool_completion() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };

        let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(|_| {
                let owner = Owner::detached();
                let tab_id = 91_u64;
                let shell = owner.run(|| Shell {
                    settings: signal(crate::settings::Settings {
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
                    agents: signal(vec![crate::state::AgentTab {
                        id: tab_id,
                        cwd: "/tmp".into(),
                        program: "omp".into(),
                        args: vec!["acp".into()],
                        label: "omp".into(),
                        command: "omp acp".into(),
                        status: AgentStatus::Running,
                        session_id: None,
                        daemon_session_id: None,
                        model: None,
                        prompt: None,
                    }]),
                    changes: signal(Vec::new()),
                    settings_tab: signal(None),
                    columns: signal(HashMap::new()),
                    statuses: signal(HashMap::new()),
                    pr_refresh: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(crate::collapse::Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                });
                let live = owner.run(|| LiveAgent {
                    owner,
                    agent_name: signal("omp".into()),
                    harness: "omp".into(),
                    cwd: "/tmp".into(),
                    client: Rc::new(RefCell::new(None)),
                    generation: Rc::new(Cell::new(1)),
                    entries: signal(Vec::new()),
                    tool_calls: Rc::new(RefCell::new(HashMap::new())),
                    permission: signal(None),
                    permission_queue_len: signal(0),
                    pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                    question: signal(None),
                    pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                    pending_ask_input: Rc::new(RefCell::new(None)),
                    turn_had_ask_tool: Rc::new(Cell::new(false)),
                    turn_had_elicitation: Rc::new(Cell::new(false)),
                    answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                    pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                    turn_pr_refreshed: Rc::new(Cell::new(false)),
                    last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                    error: signal(None),
                    composer_segments: signal(vec![ComposerSegment::new_text(owner, String::new())]),
                    attachments: signal(Vec::new()),
                    queued_prompts: signal(Vec::new()),
                    prompt_nav: signal(None),
                    supports_steering: signal(false),
                    force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                    local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                    submit_pulse: signal((0, true)),
                    pending_focus: signal(None),
                    next_image_num: Rc::new(Cell::new(1)),
                    status: signal(AgentStatus::Running),
                    model: signal(None),
                    models: signal(None),
                    modes: signal(None),
                    usage: signal(None),
                    applied_default_mode: Rc::new(Cell::new(false)),
                    commands: signal(Vec::new()),
                    follow_tail: Rc::new(Cell::new(true)),
                    started_at_ms: 0.0,
                    wave_played: Rc::new(Cell::new(true)),
                    active_todo: signal(None),
                    active_todo_expanded: signal(true),
                    superseded_todos: signal(HashSet::new()),
                    parked_walk: signal(None),
                    paused_walk_badge: signal(None),
                    parked_overlay: signal(None),
                    parked_count: signal(0),
                    pending_queue_clear: Rc::new(RefCell::new(None)),
                    pending_reload: Rc::new(RefCell::new(None)),
                    outage: OutageSignals::in_current_owner(),
                });

                let mk_perm = |id: u64, tc_id: &str, title: &str| PermissionRequest {
                    request_id: serde_json::json!(id),
                    tool_call_id: Some(tc_id.into()),
                    title: title.into(),
                    name: Some("bash".into()),
                    kind: Some("execute".into()),
                    locations: Vec::new(),
                    diffs: Vec::new(),
                    raw_input: None,
                    detail: None,
                    options: vec![PermissionOption {
                        option_id: "allow".into(),
                        name: "Allow".into(),
                        kind: "allow_once".into(),
                    }],
                };

                // Three concurrent permission requests arrive back-to-back.
                apply_event(shell, tab_id, &live, AcpEvent::PermissionRequest(mk_perm(1, "tc_1", "cmd 1")));
                apply_event(shell, tab_id, &live, AcpEvent::PermissionRequest(mk_perm(2, "tc_2", "cmd 2")));
                apply_event(shell, tab_id, &live, AcpEvent::PermissionRequest(mk_perm(3, "tc_3", "cmd 3")));

                assert_eq!(live.status.get_untracked(), AgentStatus::Permission);
                assert_eq!(shell.agent(tab_id).unwrap().status, AgentStatus::Permission);
                assert_eq!(live.permission_queue_len.get_untracked(), 3);
                assert_eq!(live.permission.get_untracked().unwrap().request_id, serde_json::json!(1));

                // Superseded tool call #2 finishes as Failed -> pruned from queue without clobbering #1 or #3.
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::ToolCallUpdate(crate::acp::ToolCallPatch {
                        id: "tc_2".into(),
                        title: None,
                        name: None,
                        kind: None,
                        status: Some(ToolStatus::Failed),
                        output: Some("Permission request superseded by user steering".into()),
                        raw_input: None,
                    }),
                );
                assert_eq!(live.permission_queue_len.get_untracked(), 2);
                assert_eq!(live.permission.get_untracked().unwrap().request_id, serde_json::json!(1));
                assert_eq!(live.status.get_untracked(), AgentStatus::Permission);

                // Answering #1 advances straight to #3 and stays in Permission status.
                answer_permission(shell, tab_id, &live, Some("allow"));
                assert_eq!(live.permission_queue_len.get_untracked(), 1);
                assert_eq!(live.permission.get_untracked().unwrap().request_id, serde_json::json!(3));
                assert_eq!(live.status.get_untracked(), AgentStatus::Permission);
                assert_eq!(shell.agent(tab_id).unwrap().status, AgentStatus::Permission);

                // Answering #3 drains the queue and returns to Running.
                answer_permission(shell, tab_id, &live, Some("allow"));
                assert_eq!(live.permission_queue_len.get_untracked(), 0);
                assert!(live.permission.get_untracked().is_none());
                assert_eq!(live.status.get_untracked(), AgentStatus::Running);
                assert_eq!(shell.agent(tab_id).unwrap().status, AgentStatus::Running);

                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("concurrent permissions queue test passes");
    }

    #[test]
    fn mixed_permission_and_parallel_elicitations_stay_in_permission_until_all_answered() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };

        let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(|_| {
                let owner = Owner::detached();
                let tab_id = 92_u64;
                let shell = owner.run(|| Shell {
                    settings: signal(crate::settings::Settings {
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
                    agents: signal(vec![crate::state::AgentTab {
                        id: tab_id,
                        cwd: "/tmp".into(),
                        program: "omp".into(),
                        args: vec!["acp".into()],
                        label: "omp".into(),
                        command: "omp acp".into(),
                        status: AgentStatus::Running,
                        session_id: None,
                        daemon_session_id: None,
                        model: None,
                        prompt: None,
                    }]),
                    changes: signal(Vec::new()),
                    settings_tab: signal(None),
                    columns: signal(HashMap::new()),
                    statuses: signal(HashMap::new()),
                    pr_refresh: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(crate::collapse::Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                });
                let live = owner.run(|| LiveAgent {
                    owner,
                    agent_name: signal("omp".into()),
                    harness: "omp".into(),
                    cwd: "/tmp".into(),
                    client: Rc::new(RefCell::new(None)),
                    generation: Rc::new(Cell::new(1)),
                    entries: signal(Vec::new()),
                    tool_calls: Rc::new(RefCell::new(HashMap::new())),
                    permission: signal(None),
                    permission_queue_len: signal(0),
                    pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                    question: signal(None),
                    pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                    pending_ask_input: Rc::new(RefCell::new(None)),
                    turn_had_ask_tool: Rc::new(Cell::new(false)),
                    turn_had_elicitation: Rc::new(Cell::new(false)),
                    answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                    pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                    turn_pr_refreshed: Rc::new(Cell::new(false)),
                    last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                    error: signal(None),
                    composer_segments: signal(vec![ComposerSegment::new_text(owner, String::new())]),
                    attachments: signal(Vec::new()),
                    queued_prompts: signal(Vec::new()),
                    prompt_nav: signal(None),
                    supports_steering: signal(false),
                    force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                    local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                    submit_pulse: signal((0, true)),
                    pending_focus: signal(None),
                    next_image_num: Rc::new(Cell::new(1)),
                    status: signal(AgentStatus::Running),
                    model: signal(None),
                    models: signal(None),
                    modes: signal(None),
                    usage: signal(None),
                    applied_default_mode: Rc::new(Cell::new(false)),
                    commands: signal(Vec::new()),
                    follow_tail: Rc::new(Cell::new(true)),
                    started_at_ms: 0.0,
                    wave_played: Rc::new(Cell::new(true)),
                    active_todo: signal(None),
                    active_todo_expanded: signal(true),
                    superseded_todos: signal(HashSet::new()),
                    parked_walk: signal(None),
                    paused_walk_badge: signal(None),
                    parked_overlay: signal(None),
                    parked_count: signal(0),
                    pending_queue_clear: Rc::new(RefCell::new(None)),
                    pending_reload: Rc::new(RefCell::new(None)),
                    outage: OutageSignals::in_current_owner(),
                });

                let mk_elic = |id: u64, msg: &str| crate::acp::ElicitationRequest {
                    request_id: serde_json::json!(id),
                    message: msg.into(),
                    fields: vec![crate::acp::ElicitationField {
                        key: "confirm".into(),
                        label: msg.into(),
                        description: None,
                        required: true,
                        kind: ElicitationFieldKind::Boolean,
                    }],
                };

                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::PermissionRequest(PermissionRequest {
                        request_id: serde_json::json!(10),
                        tool_call_id: Some("tc_p".into()),
                        title: "run cmd".into(),
                        name: Some("bash".into()),
                        kind: Some("execute".into()),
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
                );
                apply_event(shell, tab_id, &live, AcpEvent::ElicitationRequest(mk_elic(20, "First?")));
                apply_event(shell, tab_id, &live, AcpEvent::ElicitationRequest(mk_elic(21, "Second?")));

                // Answering the permission must keep Permission status while elicitations remain.
                answer_permission(shell, tab_id, &live, Some("allow"));
                assert!(live.permission.get_untracked().is_none());
                assert_eq!(live.status.get_untracked(), AgentStatus::Permission);
                assert_eq!(
                    live.question.get_untracked().unwrap().source,
                    QuestionSource::Elicitation { request_id: serde_json::json!(20) }
                );

                // Submitting elicitation 20 advances to elicitation 21 and stays in Permission status.
                submit_question_prompt(shell, tab_id, &live);
                assert_eq!(live.status.get_untracked(), AgentStatus::Permission);
                assert_eq!(
                    live.question.get_untracked().unwrap().source,
                    QuestionSource::Elicitation { request_id: serde_json::json!(21) }
                );

                // Dismissing elicitation 21 drains the last pending interaction -> Running.
                dismiss_question(shell, tab_id, &live);
                assert!(live.question.get_untracked().is_none());
                assert_eq!(live.status.get_untracked(), AgentStatus::Running);
                assert_eq!(shell.agent(tab_id).unwrap().status, AgentStatus::Running);

                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("mixed permission and parallel elicitations test passes");
    }

    #[test]
    fn rivet_commands_parse_and_autocomplete_apart_from_harness_slash_commands() {
        assert_eq!(parse_session_command("@rivet/reload"), Some(SessionCommand::Reload));
        assert_eq!(parse_session_command("  @RIVET/Resume \n"), Some(SessionCommand::Resume));
        assert_eq!(parse_session_command("@rivet/continue"), Some(SessionCommand::Continue));
        assert_eq!(parse_session_command("@rivet/reload now"), None);
        assert_eq!(parse_session_command("/reload"), None);
        assert_eq!(parse_session_command("please @rivet/reload"), None);

        let server = vec![SlashCommand {
            name: "reload".into(),
            description: "server reload".into(),
            hint: None,
        }];
        // `/` lists only the harness's own commands.
        let slash = slash_suggestions("/rel", 4, &server, false).expect("harness /reload");
        assert_eq!(slash.items.iter().map(|i| i.insert.as_str()).collect::<Vec<_>>(), ["/reload"]);
        assert!(slash_suggestions("/q", 2, &server, false).is_none());

        // `@`, `@riv`, and `@rivet/` list Rivet's commands; `@rivet/res` narrows them.
        for typed in ["@", "@riv", "@rivet/"] {
            let m = slash_suggestions(typed, typed.len(), &server, false).expect(typed);
            assert!(m.items.iter().all(|i| i.insert.starts_with("@rivet/")), "{typed}");
            assert!(m.items.iter().any(|i| i.name == "resume"), "{typed}");
            assert!(!m.items.iter().any(|i| i.name == "end"), "{typed}");
        }
        let m = slash_suggestions("@rivet/res", 10, &server, false).unwrap();
        assert_eq!(m.items[0].insert, "@rivet/resume");
        assert!(!slash_menu_matches_exact("@rivet/res", 10, &m, &m.items[0]));
        let exact_resume = slash_suggestions("@rivet/resume", 13, &server, false).unwrap();
        assert!(slash_menu_matches_exact("@rivet/resume", 13, &exact_resume, &exact_resume.items[0]));
        let padded_resume = slash_suggestions("  @rivet/resume", 15, &server, false).unwrap();
        assert!(slash_menu_matches_exact("  @rivet/resume", 15, &padded_resume, &padded_resume.items[0]));
        let exact_q = slash_suggestions("@rivet/q", 8, &server, false).unwrap();
        assert_eq!(exact_q.items[0].insert, "@rivet/q ");
        assert!(slash_menu_matches_exact("@rivet/q", 8, &exact_q, &exact_q.items[0]));
        assert!(!slash_menu_matches_exact("/rel", 4, &slash, &slash.items[0]));
        let exact_slash = slash_suggestions("/reload", 7, &server, false).unwrap();
        assert!(slash_menu_matches_exact("/reload", 7, &exact_slash, &exact_slash.items[0]));
        let walk = slash_suggestions("@rivet/", 7, &server, true).unwrap();
        assert!(walk.items.iter().any(|i| i.name == "end"));
        let walk_at = slash_suggestions("@", 1, &server, true).unwrap();
        assert_eq!(
            walk_at.items.iter().take(5).map(|i| i.insert.as_str()).collect::<Vec<_>>(),
            ["@q ", "@skip", "@next", "@plan", "@end"]
        );
        let walk_q = slash_suggestions("@q", 2, &server, true).unwrap();
        assert_eq!(walk_q.items.iter().map(|i| i.insert.as_str()).collect::<Vec<_>>(), ["@q "]);
        assert!(slash_menu_matches_exact("@q", 2, &walk_q, &walk_q.items[0]));
        let walk_skip = slash_suggestions("@sk", 3, &server, true).unwrap();
        assert_eq!(walk_skip.items.iter().map(|i| i.insert.as_str()).collect::<Vec<_>>(), ["@skip"]);
        let walk_next = slash_suggestions("@ne", 3, &server, true).unwrap();
        assert_eq!(walk_next.items.iter().map(|i| i.insert.as_str()).collect::<Vec<_>>(), ["@next"]);
        let walk_plan = slash_suggestions("@pl", 3, &server, true).unwrap();
        assert_eq!(walk_plan.items.iter().map(|i| i.insert.as_str()).collect::<Vec<_>>(), ["@plan"]);
        let walk_end = slash_suggestions("@en", 3, &server, true).unwrap();
        assert_eq!(walk_end.items.iter().map(|i| i.insert.as_str()).collect::<Vec<_>>(), ["@end"]);
        assert!(slash_suggestions("@note", 5, &server, true).is_none());
        assert!(slash_suggestions("@q", 2, &server, false).is_none());
        assert!(slash_suggestions("@skip", 5, &server, false).is_none());
        assert!(slash_suggestions("@next", 5, &server, false).is_none());
        assert!(slash_suggestions("@plan", 5, &server, false).is_none());
        assert!(slash_suggestions("@end", 4, &server, false).is_none());
        assert!(slash_suggestions("@alice", 6, &server, false).is_none());
    }

    #[test]
    fn leading_command_span_marks_harness_and_rivet_commands() {
        assert_eq!(leading_command_span("/model gpt"), Some((0, 6, false)));
        assert_eq!(leading_command_span("  @rivet/q fix retry"), Some((2, 10, true)));
        assert_eq!(leading_command_span("@RIVET/resume"), Some((0, 13, true)));
        assert_eq!(leading_command_span("@rivet/"), None);
        assert_eq!(leading_command_span("/"), None);
        assert_eq!(leading_command_span("@alice hi"), None);
        assert_eq!(leading_command_span("ask @rivet/reload"), None);
        assert_eq!(leading_command_span_in("@q fix retry", false), None);
        assert_eq!(leading_command_span_in("@q fix retry", true), Some((0, 2, CommandSpanTone::Rivet)));
        assert_eq!(leading_command_span_in("  @Q", true), Some((2, 4, CommandSpanTone::Rivet)));
        assert_eq!(leading_command_span_in("@query", true), None);
        assert_eq!(leading_command_span_in("@skip", true), Some((0, 5, CommandSpanTone::WalkSkip)));
        assert_eq!(leading_command_span_in("@next", true), Some((0, 5, CommandSpanTone::WalkSkip)));
        assert_eq!(leading_command_span_in("@plan", true), Some((0, 5, CommandSpanTone::WalkPlan)));
        assert_eq!(leading_command_span_in("@end", true), Some((0, 4, CommandSpanTone::WalkEnd)));
        assert_eq!(leading_command_span_in("@skip extra", true), None);
        assert_eq!(leading_command_span_in("@plan extra", true), None);
        assert_eq!(leading_command_span_in("@end extra", true), None);
        assert_eq!(leading_command_span_in("@skip", false), None);
        assert_eq!(leading_command_span_in("@plan", false), None);
        assert_eq!(leading_command_span_in("@end", false), None);
    }

    #[test]
    fn reload_command_restarts_session_with_updated_mcp_json_and_replays_without_duplicates() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };

        let tmp_dir = std::env::temp_dir().join(format!("rivet-agent-reload-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let mcp_path = tmp_dir.join("mcp.json");
        let log_path = tmp_dir.join("acp.log");
        std::fs::write(&mcp_path, "{\n  \"mcpServers\": {}\n}\n").unwrap();

        let script = format!(
            r#"
log="{log}"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1,"agentInfo":{{"name":"mock-acp","title":"Mock ACP","version":"0.1"}},"agentCapabilities":{{"loadSession":true,"mcpCapabilities":{{"http":true}}}}}}}}'
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' "$line" >> "$log"
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"sess_reload_1"}}}}'
      ;;
    *'"method":"session/load"'*)
      printf '%s\n' "$line" >> "$log"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"user_message_chunk","content":{{"type":"text","text":"replayed question"}}}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"replayed answer"}}}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{}}}}'
      ;;
  esac
done
"#,
            log = log_path.display()
        );

        let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
        let tab_id: u64 = 99210;
        let shell_holder: Rc<RefCell<Option<Shell>>> = Rc::new(RefCell::new(None));
        let owner_holder: Rc<RefCell<Option<Owner>>> = Rc::new(RefCell::new(None));

        let mcp_path_start = mcp_path.clone();
        let script_start = script.clone();
        let shell_out = shell_holder.clone();
        let owner_out = owner_holder.clone();
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(move |_| {
                TEST_MCP_CONFIG_PATH.with(|p| *p.borrow_mut() = Some(mcp_path_start));
                let owner = Owner::detached();
                let shell = owner.run(|| Shell {
                    settings: signal(crate::settings::Settings {
                        directory: "/tmp".into(),
                        home: "/tmp".into(),
                        tabs: Vec::new(),
                        pinned: Vec::new(),
                        groups: Vec::new(),
                        group_ids: std::collections::BTreeMap::new(),
                        bookmarks: std::collections::BTreeMap::new(),
                        commands: std::collections::BTreeMap::new(),
                        extra: serde_json::Map::new(),
                    }),
                    terms: signal(Vec::new()),
                    docs: signal(Vec::new()),
                    webs: signal(Vec::new()),
                    agents: signal(vec![crate::state::AgentTab {
                        id: tab_id,
                        cwd: "/tmp".into(),
                        program: "/bin/sh".into(),
                        args: vec!["-c".into(), script_start.clone()],
                        label: "mock".into(),
                        command: "mock".into(),
                        status: AgentStatus::Starting,
                        session_id: None,
                        daemon_session_id: None,
                        model: None,
                        prompt: None,
                    }]),
                    changes: signal(Vec::new()),
                    settings_tab: signal(None),
                    columns: signal(std::collections::HashMap::new()),
                    statuses: signal(std::collections::HashMap::new()),
                    pr_refresh: signal(std::collections::HashMap::new()),
                    sidebar_open: signal(false),
                    collapse: signal(crate::collapse::Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                });
                start(
                    shell,
                    tab_id,
                    "/tmp".into(),
                    "/bin/sh".into(),
                    vec!["-c".into(), script_start],
                    "mock".into(),
                    None,
                );
                *shell_out.borrow_mut() = Some(shell);
                *owner_out.borrow_mut() = Some(owner);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("starts mock ACP tab");

        let wait_idle = |core: &mut Core<ApproxTextEngine>, call_base: u32| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut n = 0_u32;
            loop {
                core.run_component_tasks();
                let ready = Rc::new(Cell::new(false));
                let ready_out = ready.clone();
                core.apply(Op::Rust(RustOp {
                    call: call_base + n,
                    run: RustCall::Op(Box::new(move |_| {
                        let st = SESSIONS.with(|s| {
                            s.borrow()
                                .get(&tab_id)
                                .map(|l| l.status.get_untracked())
                        });
                        ready_out.set(st == Some(AgentStatus::Idle));
                        Ok(Box::new(()) as Box<dyn ToJs>)
                    })),
                }))
                .unwrap();
                if ready.get() {
                    return;
                }
                assert!(std::time::Instant::now() < deadline, "timed out waiting for Idle");
                std::thread::sleep(std::time::Duration::from_millis(15));
                n += 1;
            }
        };

        wait_idle(&mut core, 100);

        // Verify initial session/new saw only built-in rivet (not context7).
        let first_log = std::fs::read_to_string(&log_path).unwrap();
        assert!(first_log.contains("\"method\":\"session/new\""), "got: {first_log}");
        assert!(!first_log.contains("context7"), "got: {first_log}");

        // Add a new MCP server to mcp.json, seed an existing transcript entry, and run `@rivet/reload`.
        std::fs::write(
            &mcp_path,
            r#"{
  "mcpServers": {
    "context7": {
      "command": "npx",
      "args": ["-y", "@upstash/context7-mcp"]
    }
  }
}"#,
        )
        .unwrap();

        let shell_for_reload = shell_holder.borrow().unwrap();
        core.apply(Op::Rust(RustOp {
            call: 500,
            run: RustCall::Op(Box::new(move |_| {
                let live = SESSIONS.with(|s| s.borrow().get(&tab_id).cloned()).unwrap();
                append_user(&live, "old stale prompt".into());
                append_assistant(&live, "old stale reply".into());
                assert_eq!(live.entries.with_untracked(Vec::len), 2);
                set_composer_plain_text(&live, "@rivet/reload".into(), false);
                send_draft(shell_for_reload, tab_id, &live);
                assert!(composer_strictly_empty(live.composer_segments));
                assert_eq!(live.status.get_untracked(), AgentStatus::Starting);
                assert_eq!(
                    live.parked_overlay.get_untracked(),
                    Some(ParkedOverlay::Notice("Reloading session…".into()))
                );
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("triggers @rivet/reload");

        wait_idle(&mut core, 600);

        // Verify reloaded session used session/load with the new MCP server and replaced entries cleanly.
        let full_log = std::fs::read_to_string(&log_path).unwrap();
        let lines: Vec<&str> = full_log.lines().collect();
        assert_eq!(lines.len(), 2, "expected session/new then session/load, got: {full_log}");
        assert!(lines[1].contains("\"method\":\"session/load\""), "got: {}", lines[1]);
        assert!(lines[1].contains("\"sessionId\":\"sess_reload_1\""), "got: {}", lines[1]);
        assert!(lines[1].contains("\"name\":\"context7\""), "got: {}", lines[1]);

        core.apply(Op::Rust(RustOp {
            call: 900,
            run: RustCall::Op(Box::new(move |_| {
                let live = SESSIONS.with(|s| s.borrow().get(&tab_id).cloned()).unwrap();
                let entries: Vec<String> = live.entries.with_untracked(|list| {
                    list.iter()
                        .map(|e| match e.kind {
                            EntryKind::User { text, .. } => format!("U:{}", text.get_untracked()),
                            EntryKind::Assistant { text, .. } => format!("A:{}", text.get_untracked()),
                            _ => "OTHER".into(),
                        })
                        .collect()
                });
                assert_eq!(entries, vec!["U:replayed question", "A:replayed answer"]);
                assert_eq!(
                    live.parked_overlay.get_untracked(),
                    Some(ParkedOverlay::Notice("Reloaded session (2 MCP servers)".into()))
                );
                close(tab_id);
                TEST_MCP_CONFIG_PATH.with(|p| *p.borrow_mut() = None);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("verifies reload state");

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn reload_preserves_entries_on_silent_resume_and_clears_on_fresh_fallback() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{RustCall, RustOp, ToJs},
        };

        let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(|_| {
                let owner = Owner::detached();
                let tab_id = 99211;
                let shell = owner.run(|| Shell {
                    settings: signal(crate::settings::Settings {
                        directory: "/tmp".into(),
                        home: "/tmp".into(),
                        tabs: Vec::new(),
                        pinned: Vec::new(),
                        groups: Vec::new(),
                        group_ids: std::collections::BTreeMap::new(),
                        bookmarks: std::collections::BTreeMap::new(),
                        commands: std::collections::BTreeMap::new(),
                        extra: serde_json::Map::new(),
                    }),
                    terms: signal(Vec::new()),
                    docs: signal(Vec::new()),
                    webs: signal(Vec::new()),
                    agents: signal(vec![crate::state::AgentTab {
                        id: tab_id,
                        cwd: "/tmp".into(),
                        program: "mock".into(),
                        args: Vec::new(),
                        label: "mock".into(),
                        command: "mock".into(),
                        status: AgentStatus::Starting,
                        session_id: Some("sess_a".into()),
                        daemon_session_id: None,
                        model: None,
                        prompt: Some("keep me".into()),
                    }]),
                    changes: signal(Vec::new()),
                    settings_tab: signal(None),
                    columns: signal(std::collections::HashMap::new()),
                    statuses: signal(std::collections::HashMap::new()),
                    pr_refresh: signal(std::collections::HashMap::new()),
                    sidebar_open: signal(false),
                    collapse: signal(crate::collapse::Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                });
                let live = owner.run(|| LiveAgent {
                    owner,
                    agent_name: signal("Mock".into()),
                    harness: "mock".into(),
                    cwd: "/tmp".into(),
                    client: Rc::new(RefCell::new(None)),
                    generation: Rc::new(Cell::new(1)),
                    entries: signal(Vec::new()),
                    tool_calls: Rc::new(RefCell::new(HashMap::new())),
                    permission: signal(None),
                    permission_queue_len: signal(0),
                    pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                    question: signal(None),
                    pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                    pending_ask_input: Rc::new(RefCell::new(None)),
                    turn_had_ask_tool: Rc::new(Cell::new(false)),
                    turn_had_elicitation: Rc::new(Cell::new(false)),
                    answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                    pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                    turn_pr_refreshed: Rc::new(Cell::new(false)),
                    last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                    error: signal(None),
                    composer_segments: signal(vec![ComposerSegment::new_text(owner, String::new())]),
                    attachments: signal(Vec::new()),
                    queued_prompts: signal(Vec::new()),
                    prompt_nav: signal(None),
                    supports_steering: signal(false),
                    force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                    local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                    submit_pulse: signal((0, false)),
                    pending_focus: signal(None),
                    next_image_num: Rc::new(Cell::new(1)),
                    status: signal(AgentStatus::Starting),
                    model: signal(None),
                    models: signal(None),
                    modes: signal(None),
                    usage: signal(Some(ContextUsage { used: 1200, size: Some(10000) })),
                    applied_default_mode: Rc::new(Cell::new(true)),
                    commands: signal(Vec::new()),
                    follow_tail: Rc::new(Cell::new(true)),
                    started_at_ms: 0.0,
                    wave_played: Rc::new(Cell::new(true)),
                    active_todo: signal(None),
                    active_todo_expanded: signal(true),
                    superseded_todos: signal(HashSet::new()),
                    parked_walk: signal(None),
                    paused_walk_badge: signal(None),
                    parked_overlay: signal(None),
                    parked_count: signal(0),
                    pending_queue_clear: Rc::new(RefCell::new(None)),
                    pending_reload: Rc::new(RefCell::new(None)),
                    outage: OutageSignals::in_current_owner(),
                });

                // 1. Silent session/load (same session_id, zero replay chunks) keeps existing entries.
                append_user(&live, "kept prompt".into());
                *live.pending_reload.borrow_mut() = Some(PendingReload {
                    previous_session_id: Some("sess_a".into()),
                    cleared_entries: false,
                    received_usage: false,
                    mcp_count: 1,
                    previous_mode: None,
                    resumed: false,
                });
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::Ready {
                        session_id: "sess_a".into(),
                        agent_name: None,
                        model: None,
                        models: None,
                        modes: None,
                    },
                );
                assert_eq!(live.entries.with_untracked(Vec::len), 1);
                assert_eq!(
                    live.parked_overlay.get_untracked(),
                    Some(ParkedOverlay::Notice("Reloaded session (1 MCP server)".into()))
                );

                // 2. Fresh-session fallback (different session_id) clears stale entries and usage.
                *live.pending_reload.borrow_mut() = Some(PendingReload {
                    previous_session_id: Some("sess_a".into()),
                    cleared_entries: false,
                    received_usage: false,
                    mcp_count: 3,
                    previous_mode: None,
                    resumed: false,
                });
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::Ready {
                        session_id: "sess_b".into(),
                        agent_name: None,
                        model: None,
                        models: None,
                        modes: None,
                    },
                );
                assert_eq!(live.entries.with_untracked(Vec::len), 0);
                assert!(live.usage.get_untracked().is_none());
                assert_eq!(
                    live.parked_overlay.get_untracked(),
                    Some(ParkedOverlay::Notice("Reloaded as fresh session (3 MCP servers)".into()))
                );

                // 3. Fresh-session fallback preserves fresh usage emitted just before Ready.
                live.usage.set(Some(ContextUsage { used: 99_000, size: Some(200_000) }));
                *live.pending_reload.borrow_mut() = Some(PendingReload {
                    previous_session_id: Some("sess_b".into()),
                    cleared_entries: false,
                    received_usage: false,
                    mcp_count: 1,
                    previous_mode: None,
                    resumed: false,
                });
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::Usage(ContextUsage { used: 0, size: Some(1_000_000) }),
                );
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::Ready {
                        session_id: "sess_c".into(),
                        agent_name: None,
                        model: Some("gemini-2.5-pro".into()),
                        models: None,
                        modes: None,
                    },
                );
                assert_eq!(live.usage.get_untracked(), Some(ContextUsage { used: 0, size: Some(1_000_000) }));

                // 4. Switching to a different model clears stale explicit context window size while keeping used.
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::Usage(ContextUsage { used: 80_000, size: Some(1_000_000) }),
                );
                apply_event(shell, tab_id, &live, AcpEvent::Model("claude-sonnet-4-5".into()));
                assert_eq!(live.usage.get_untracked(), Some(ContextUsage { used: 80_000, size: None }));

                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("reload resume/fallback semantics test passes");
    }

    #[test]
    fn format_link_chip_label_summarizes_common_urls() {
        assert_eq!(
            format_link_chip_label("https://github.com/acme/rivet/pull/42/files?w=1#diff-abc"),
            "PR #42"
        );
        assert_eq!(
            format_link_chip_label("https://github.com/acme/rivet/issues/108#issuecomment-1"),
            "Issue #108"
        );
        assert_eq!(
            format_link_chip_label("https://linear.app/acme/issue/ENG-42/inline-link-chips"),
            "ENG-42"
        );
        assert_eq!(
            format_link_chip_label("http://localhost:3000/api/v1"),
            "localhost:3000/api/v1"
        );
        assert_eq!(
            format_link_chip_label("https://www.Example.com:443/docs/"),
            "example.com/docs"
        );
        assert_eq!(format_link_chip_label("https://docs.rs/"), "docs.rs");
        assert_eq!(
            format_link_chip_label("https://docs.rs/nsh-core/0.6.1/nsh_core/element/struct.Text.html"),
            "docs.rs/…/struct.Text.html"
        );
        let long_label = format_link_chip_label(
            "https://example.org/a/b/c/super-long-article-slug-that-exceeds-thirty-two-characters",
        );
        assert!(long_label.chars().count() <= 32, "too long: {long_label}");
        assert!(long_label.ends_with('…'), "expected ellipsis: {long_label}");
    }

    #[test]
    fn find_urls_in_text_handles_boundaries_punctuation_and_code() {
        let s = "Check (https://github.com/acme/rivet/pull/42), https://en.wikipedia.org/wiki/Rust_(programming_language). Skip [PR](https://github.com/acme/rivet/pull/9) and `https://code.example.com` and https://.";
        let urls: Vec<&str> = find_urls_in_text(s).into_iter().map(|(a, b)| &s[a..b]).collect();
        assert_eq!(
            urls,
            vec![
                "https://github.com/acme/rivet/pull/42",
                "https://en.wikipedia.org/wiki/Rust_(programming_language)",
            ]
        );
        assert_eq!(
            standalone_url("  https://example.com/path?a=1#b  "),
            Some("https://example.com/path?a=1#b")
        );
        assert_eq!(standalone_url("see https://example.com"), None);
        assert_eq!(standalone_url("https://"), None);
    }

    #[test]
    fn detect_typed_link_trigger_on_whitespace_and_skips_partial_typing() {
        // Still typing characters inside URL -> no trigger.
        assert_eq!(
            detect_typed_link_trigger("https://example.co", "https://example.com", Some(18)),
            None
        );
        // Typing space finishes URL.
        let t = detect_typed_link_trigger("see https://example.com/a", "see https://example.com/a ", Some(25))
            .expect("space triggers link chip");
        assert_eq!(t.url, "https://example.com/a");
        assert_eq!((t.url_start, t.url_end, t.caret_after_ws), (4, 25, 26));

        // Typing newline after parenthesized URL with trailing period trims punctuation cleanly.
        let t2 = detect_typed_link_trigger(
            "see (https://example.com/a).",
            "see (https://example.com/a).\n",
            Some(28),
        )
        .expect("newline triggers link chip");
        assert_eq!(t2.url, "https://example.com/a");
        assert_eq!((t2.url_start, t2.url_end, t2.caret_after_ws), (5, 26, 29));

        // Typing space before an existing space disambiguates with caret_before.
        let t3 = detect_typed_link_trigger(
            "https://example.com world",
            "https://example.com  world",
            Some(19),
        )
        .expect("space before existing space triggers link chip");
        assert_eq!(t3.url, "https://example.com");
        assert_eq!((t3.url_start, t3.url_end, t3.caret_after_ws), (0, 19, 20));

        // Markdown link syntax is preserved.
        assert_eq!(
            detect_typed_link_trigger("[doc](https://example.com)", "[doc](https://example.com) ", Some(26)),
            None
        );
    }

    #[test]
    fn detect_atomic_link_delete_removes_whole_chip_on_single_char_delete() {
        let att = Attachment {
            id: 1,
            tag: "[↗ PR #42]".into(),
            kind: AttachmentKind::Link {
                url: "https://github.com/acme/rivet/pull/42".into(),
            },
        };
        // Backspace at end of chip surrounded by spaces removes chip + collapses duplicate space.
        let prev = "check [↗ PR #42] please";
        let next = "check [↗ PR #42 please";
        let caret = "check [↗ PR #42]".len();
        assert_eq!(
            detect_atomic_link_delete(prev, next, Some(caret), &[att.clone()]),
            Some(("check please".to_owned(), 6))
        );
        // Backspace at end of chip at end of draft leaves preceding space intact.
        let prev2 = "check [↗ PR #42]";
        let next2 = "check [↗ PR #42";
        assert_eq!(
            detect_atomic_link_delete(prev2, next2, Some(prev2.len()), &[att.clone()]),
            Some(("check ".to_owned(), 6))
        );
        // Normal backspace outside chip does not trigger atomic delete.
        assert_eq!(
            detect_atomic_link_delete("check [↗ PR #42] ok", "check [↗ PR #42] o", Some(19), &[att]),
            None
        );
    }

    #[test]
    fn expand_link_tags_and_build_prompt_blocks_round_trip() {
        let link1 = Attachment {
            id: 1,
            tag: "[↗ PR #42]".into(),
            kind: AttachmentKind::Link {
                url: "https://github.com/acme/rivet/pull/42".into(),
            },
        };
        let link2 = Attachment {
            id: 2,
            tag: "[↗ ENG-9]".into(),
            kind: AttachmentKind::Link {
                url: "https://linear.app/acme/issue/ENG-9/chips".into(),
            },
        };
        let note = Attachment {
            id: 3,
            tag: "[Note: spec]".into(),
            kind: AttachmentKind::Note {
                name: "spec".into(),
                content: "Spec details".into(),
            },
        };
        assert!(!link1.shows_in_strip());
        assert!(note.shows_in_strip());

        let attachments = vec![link1.clone(), link2.clone(), note.clone()];
        let serialized = serialize_attachments(&attachments);
        assert_eq!(deserialize_attachments(serialized), attachments);

        let blocks = build_prompt_blocks(
            "Compare [↗ PR #42] with [↗ ENG-9] and [↗ PR #42] using [Note: spec]",
            &attachments,
        );
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            PromptBlock::Text(t) => {
                assert!(
                    t.starts_with(
                        "Compare https://github.com/acme/rivet/pull/42 with https://linear.app/acme/issue/ENG-9/chips and https://github.com/acme/rivet/pull/42 using [Note: spec]"
                    ),
                    "got: {t}"
                );
                assert!(t.contains("<rivet-note name=\"spec\">\nSpec details\n</rivet-note>"));
            }
            other => panic!("expected Text block, got {other:?}"),
        }
    }

    #[test]
    fn composer_link_chip_paste_type_dedupe_and_backspace_flow() {
        use nsh_core::{
            ApproxTextEngine, Core, Op,
            element::{Root, RustCall, RustOp, ToJs},
        };

        #[component]
        fn DummyHost() -> impl IntoElement {
            view()
        }

        let mut core = Core::new(ApproxTextEngine, Size::new(px(400.0), px(200.0)));
        core.mount_root(&Root::new::<DummyHost>(|| ()));
        core.commit().expect("mount");

        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(|_| {
                let owner = Owner::detached();
                let (live, text_sig, selection, force_sel) = owner.run(|| {
                    let seg = ComposerSegment::new_text_in_current_owner(String::new());
                    let text_sig = seg.text_signal();
                    let selection = signal((0_usize, 0_usize));
                    let force_sel = signal_with((0_u32, 0_u32), SignalEquals::Never);
                    let live = LiveAgent {
                        owner,
                        agent_name: signal("Claude".into()),
                        harness: "claude".into(),
                        cwd: "/tmp".into(),
                        client: Rc::new(RefCell::new(None)),
                        generation: Rc::new(Cell::new(1)),
                        entries: signal(Vec::new()),
                        tool_calls: Rc::new(RefCell::new(HashMap::new())),
                        permission: signal(None),
                        permission_queue_len: signal(0),
                        pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                        question: signal(None),
                        pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                        pending_ask_input: Rc::new(RefCell::new(None)),
                        turn_had_ask_tool: Rc::new(Cell::new(false)),
                        turn_had_elicitation: Rc::new(Cell::new(false)),
                        answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                        pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                        turn_pr_refreshed: Rc::new(Cell::new(false)),
                        last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                        error: signal(None),
                        composer_segments: signal(vec![seg]),
                        attachments: signal(Vec::new()),
                        queued_prompts: signal(Vec::new()),
                        prompt_nav: signal(None),
                        supports_steering: signal(false),
                        force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                        local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                        submit_pulse: signal((0, true)),
                        pending_focus: signal(None),
                        next_image_num: Rc::new(Cell::new(1)),
                        status: signal(AgentStatus::Idle),
                        model: signal(None),
                        models: signal(None),
                        modes: signal(None),
                        usage: signal(None),
                        applied_default_mode: Rc::new(Cell::new(false)),
                        commands: signal(Vec::new()),
                        follow_tail: Rc::new(Cell::new(true)),
                        started_at_ms: 0.0,
                        wave_played: Rc::new(Cell::new(true)),
                        active_todo: signal(None),
                        active_todo_expanded: signal(true),
                        superseded_todos: signal(HashSet::new()),
                        parked_walk: signal(None),
                        paused_walk_badge: signal(None),
                        parked_overlay: signal(None),
                        parked_count: signal(0),
                        pending_queue_clear: Rc::new(RefCell::new(None)),
                        pending_reload: Rc::new(RefCell::new(None)),
                        outage: OutageSignals::in_current_owner(),
                    };
                    (live, text_sig, selection, force_sel)
                });
                let active = ActiveInput {
                    seg_id: live.composer_segments.with_untracked(|s| s[0].id),
                    text: text_sig,
                    selection,
                    force_sel,
                };

                // 1. Pasting a standalone URL creates an inline chip with trailing space and no strip tile.
                paste_text_into_composer(&live, Some(&active), "https://github.com/acme/rivet/pull/42");
                assert_eq!(text_sig.get_untracked(), "[↗ PR #42] ");
                assert_eq!(live.attachments.with_untracked(Vec::len), 1);
                assert!(!live.attachments.with_untracked(|l| l.iter().any(Attachment::shows_in_strip)));

                // 2. Pasting a different URL with the same label disambiguates to #2.
                paste_text_into_composer(&live, Some(&active), "https://github.com/other/repo/pull/42");
                assert_eq!(text_sig.get_untracked(), "[↗ PR #42] [↗ PR #42 #2] ");
                assert_eq!(live.attachments.with_untracked(Vec::len), 2);

                // 3. Typing a URL + space converts it inline via apply_link_aware_text_change.
                let prev = text_sig.get_untracked();
                let typed = format!("{prev}https://docs.rs/tokio");
                let caret_u16 = utf16_of(&typed, typed.len()) as usize;
                text_sig.set(typed.clone());
                selection.set((caret_u16, caret_u16));
                apply_link_aware_text_change(
                    &live,
                    text_sig,
                    selection,
                    force_sel,
                    &typed,
                    &format!("{typed} "),
                    (caret_u16, caret_u16),
                );
                assert_eq!(
                    text_sig.get_untracked(),
                    "[↗ PR #42] [↗ PR #42 #2] [↗ docs.rs/tokio] "
                );
                assert_eq!(live.attachments.with_untracked(Vec::len), 3);

                // 4. Backspacing the trailing space then backspacing the chip removes the whole chip & prunes attachment.
                let before_bs = "[↗ PR #42] [↗ PR #42 #2] [↗ docs.rs/tokio]";
                let after_bs = "[↗ PR #42] [↗ PR #42 #2] [↗ docs.rs/tokio";
                let end_u16 = utf16_of(before_bs, before_bs.len()) as usize;
                text_sig.set(before_bs.to_owned());
                selection.set((end_u16, end_u16));
                apply_link_aware_text_change(
                    &live,
                    text_sig,
                    selection,
                    force_sel,
                    before_bs,
                    after_bs,
                    (end_u16, end_u16),
                );
                assert_eq!(text_sig.get_untracked(), "[↗ PR #42] [↗ PR #42 #2] ");
                assert_eq!(live.attachments.with_untracked(Vec::len), 2);

                // 5. Expanding prompt blocks recovers both original full URLs.
                let blocks = build_prompt_blocks(&serialize_composer(&live), &live.attachments.get_untracked());
                assert_eq!(
                    blocks,
                    vec![PromptBlock::Text(
                        "https://github.com/acme/rivet/pull/42 https://github.com/other/repo/pull/42".into()
                    )]
                );

                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("composer link chip flow passes");
    }

    #[test]
    fn paint_tagged_text_renders_link_chip_pills_and_leaves_unknown_brackets_plain() {
        use nsh_core::{ApproxTextEngine, Core, MountItem, element::Root};

        #[component]
        fn LinkPillHost() -> impl IntoElement {
            theme::provide();
            let links = vec![(
                "[↗ PR #42]".to_owned(),
                "https://github.com/acme/rivet/pull/42".to_owned(),
            )];
            let opened: Rc<dyn Fn(String)> = Rc::new(|_| {});
            view().child(paint_tagged_text(
                "Review [↗ PR #42] and [not a link]",
                13.0,
                Some(20.0),
                None,
                &links,
                Some(&opened),
            ))
        }

        let mut core = Core::new(ApproxTextEngine, Size::new(px(480.0), px(120.0)));
        core.mount_root(&Root::new::<LinkPillHost>(|| ()));
        let batch = core.commit().expect("mount paint_tagged_text");
        let texts: Vec<_> = batch
            .items
            .iter()
            .filter_map(|i| match i {
                MountItem::Text { text, .. } => Some(text),
                _ => None,
            })
            .collect();
        let combined = texts.iter().find(|t| t.text.contains("[↗ PR #42]")).expect("text mounted");
        assert!(combined.text.contains("[not a link]"));
        let pill_span = combined
            .spans
            .iter()
            .find(|s| {
                let a = byte_of(&combined.text, s.start as usize);
                let b = byte_of(&combined.text, s.end as usize);
                &combined.text[a..b] == "[↗ PR #42]"
            })
            .expect("link chip span");
        assert!(pill_span.style.background.is_some(), "link chip should have pill background");
        assert!(!combined.links.is_empty(), "link chip should be pressable");
        let plain_span = combined
            .spans
            .iter()
            .find(|s| {
                let a = byte_of(&combined.text, s.start as usize);
                let b = byte_of(&combined.text, s.end as usize);
                combined.text[a..b].contains("[not a link]")
            })
            .expect("plain bracket span");
        assert!(plain_span.style.background.is_none(), "unknown bracket should stay plain");
    }

    #[test]
    fn stall_detection_ignores_idle_and_active_tools_and_flags_silent_models() {
        assert_eq!(compute_stall_secs(AgentStatus::Idle, false, 0.0, 100_000.0), None);
        assert_eq!(compute_stall_secs(AgentStatus::Permission, false, 0.0, 100_000.0), None);
        assert_eq!(compute_stall_secs(AgentStatus::Exited, false, 0.0, 100_000.0), None);
        // Running tool calls (e.g. long bash/test command) must not trigger a model stall.
        assert_eq!(compute_stall_secs(AgentStatus::Running, true, 0.0, 100_000.0), None);
        // Below thresholds: no stall yet.
        assert_eq!(compute_stall_secs(AgentStatus::Running, false, 10_000.0, 34_999.0), None);
        assert_eq!(compute_stall_secs(AgentStatus::Starting, false, 10_000.0, 29_999.0), None);
        // At/above thresholds: reports elapsed silent seconds.
        assert_eq!(compute_stall_secs(AgentStatus::Running, false, 10_000.0, 42_500.0), Some(32));
        assert_eq!(compute_stall_secs(AgentStatus::Starting, false, 10_000.0, 31_000.0), Some(21));
    }

    #[test]
    fn outage_banner_merges_provider_incidents_session_errors_stalls_and_dismissals() {
        let incident = ProviderIncident {
            provider: Provider::Anthropic,
            id: "inc_529".into(),
            severity: OutageSeverity::Major,
            title: "Elevated errors on Claude API".into(),
            detail: Some("Investigating 529 errors.".into()),
            url: "https://status.claude.com/incidents/inc_529".into(),
        };
        let state_outage = ProviderCheckState::Outage(incident.clone());

        // 1. Confirmed provider outage combined with stall shows merged detail and Stop action.
        let merged = resolve_outage_banner(
            AgentStatus::Running,
            Some(Provider::Anthropic),
            &state_outage,
            None,
            None,
            Some(35),
            false,
            None,
        )
        .expect("merged banner");
        assert_eq!(merged.badge, "OUTAGE");
        assert_eq!(merged.severity, OutageSeverity::Major);
        assert_eq!(merged.title, "Anthropic: Elevated errors on Claude API");
        assert!(merged.detail.as_deref().unwrap().contains("Model unresponsive for 35s"));
        assert!(merged.detail.as_deref().unwrap().contains("Investigating 529 errors."));
        assert!(merged.can_stop);
        assert_eq!(merged.status_url.as_deref(), Some("https://status.claude.com/incidents/inc_529"));

        // Dismissing that specific incident hides it, while a different incident ID still shows.
        assert_eq!(
            resolve_outage_banner(
                AgentStatus::Running,
                Some(Provider::Anthropic),
                &state_outage,
                None,
                None,
                Some(35),
                false,
                Some(&merged.key),
            ),
            None
        );

        // 2. Live session retry signal without a status-page outage yet.
        let retry_sig = outage::classify_error_text("HTTP 529 overloaded_error — retrying in 5s").unwrap();
        let retrying = resolve_outage_banner(
            AgentStatus::Running,
            Some(Provider::Anthropic),
            &ProviderCheckState::Operational,
            None,
            Some(&retry_sig),
            None,
            false,
            None,
        )
        .expect("retrying banner");
        assert_eq!(retrying.badge, "RETRYING");
        assert!(retrying.can_stop);
        assert_eq!(retrying.status_url.as_deref(), Some("https://status.claude.com"));

        // 3. Unresponsive model alone: Degraded at 30s, escalates to Major at 65s.
        let stall_30 = resolve_outage_banner(
            AgentStatus::Running,
            Some(Provider::OpenAi),
            &ProviderCheckState::Operational,
            None,
            None,
            Some(30),
            false,
            None,
        )
        .expect("stall 30s");
        assert_eq!(stall_30.badge, "UNRESPONSIVE");
        assert_eq!(stall_30.severity, OutageSeverity::Degraded);
        assert_eq!(stall_30.title, "Model not responding (30s)");
        assert!(stall_30.detail.as_deref().unwrap().contains("OpenAI status reports operational"));
        assert!(stall_30.can_stop);
        assert!(!stall_30.can_reload);

        let stall_65 = resolve_outage_banner(
            AgentStatus::Starting,
            Some(Provider::Google),
            &ProviderCheckState::Unknown,
            None,
            None,
            Some(65),
            true,
            None,
        )
        .expect("stall 65s");
        assert_eq!(stall_65.severity, OutageSeverity::Major);
        assert_eq!(stall_65.title, "Session not responding (1m 5s)");
        assert_eq!(stall_65.detail.as_deref(), Some("Checking Google status…"));
        assert!(stall_65.can_reload);
        assert!(!stall_65.can_stop);
    }

    #[test]
    fn tail_seek_mount_follows_culled_growth_when_idle_and_running() {
        // 1. Idle session ("just sitting"): initial mount layout uses estimated height (4200),
        //    jumps to 3500, then culled bottom views measure taller (4650) and resize_anchor
        //    nudges y to 3550. Must keep snapping to the true bottom (3950), then settle to Idle.
        let mut s = TailSeekState::new();
        assert_eq!(s.seek, BottomSeek::Snap);
        assert_eq!(s.on_viewport_layout(700.0, true, false).cmd, ScrollCmd::None);
        let a1 = s.on_content_layout(4200.0, true, false);
        assert_eq!(a1.cmd, ScrollCmd::SnapToEnd);
        assert_eq!(a1.optimistic_y, Some(3500.0));

        // Platform reports initial jump to 3500.
        let (follow, a2) = s.on_scroll(3500.0, 4200.0, 700.0, true);
        assert!(follow);
        assert_eq!(a2.cmd, ScrollCmd::None);

        // Unculling measures bottom text for real -> content grows 4200 -> 4650,
        // and resize_anchor sends ScrollBy(+50) -> y = 3550 with ch = 4650.
        let (follow, a3) = s.on_scroll(3550.0, 4650.0, 700.0, true);
        assert!(follow, "resize_anchor ScrollBy must not clear follow_tail while snapping");
        assert_eq!(a3.cmd, ScrollCmd::SnapToEnd);
        assert_eq!(a3.optimistic_y, Some(3950.0));

        // Platform jumps to 3950; quiet settle timeout transitions Snap -> Idle.
        let (follow, _) = s.on_scroll(3950.0, 4650.0, 700.0, true);
        assert!(follow);
        let a4 = s.on_settle_timeout();
        assert_eq!(a4.cmd, ScrollCmd::None);
        assert_eq!(s.seek, BottomSeek::Idle);

        // Once settled in Idle, expanding a tool card does not yank the viewport.
        let a5 = s.on_content_layout(4900.0, true, false);
        assert_eq!(a5.cmd, ScrollCmd::None);
    }

    #[test]
    fn tail_seek_down_arrow_retargets_culled_growth_in_one_click() {
        let mut s = TailSeekState::new();
        s.on_viewport_layout(700.0, true, false);
        s.on_content_layout(4200.0, true, false);
        s.on_scroll(3500.0, 4200.0, 700.0, true);
        s.on_settle_timeout();
        assert_eq!(s.seek, BottomSeek::Idle);

        // User scrolls up to top.
        let (follow, _) = s.on_scroll(0.0, 4200.0, 700.0, true);
        assert!(!follow);

        // Clicks down-arrow button once.
        let a0 = s.start_animate_to_bottom();
        assert_eq!(a0.cmd, ScrollCmd::AnimateToEnd);
        assert_eq!(s.seek, BottomSeek::Animate);

        // First animation frames are far from max_y; must NOT clear follow_tail.
        let (follow, a1) = s.on_scroll(400.0, 4200.0, 700.0, true);
        assert!(follow);
        assert_eq!(a1.cmd, ScrollCmd::None);

        // Mid-animation, culled bottom text measures taller (4200 -> 4650): retargets!
        let a2 = s.on_content_layout(4650.0, true, false);
        assert_eq!(a2.cmd, ScrollCmd::AnimateToEnd);

        // If on_scroll_end still lands short (4500 vs new 4900), keeps animating!
        s.on_content_layout(4900.0, true, false);
        let a3 = s.on_scroll_end(3950.0);
        assert_eq!(a3.cmd, ScrollCmd::AnimateToEnd);

        // Final on_scroll_end arrives at 4200 (4900 - 700): enters Snap settle window.
        let a4 = s.on_scroll_end(4200.0);
        assert_eq!(s.seek, BottomSeek::Snap);
        assert_eq!(a4.arm_settle_ms, Some(BOTTOM_SEEK_SETTLE_MS));

        // Any final paced view growing 4900 -> 4980 right after arrival still snaps!
        let a5 = s.on_content_layout(4980.0, true, false);
        assert_eq!(a5.cmd, ScrollCmd::SnapToEnd);
        assert_eq!(a5.optimistic_y, Some(4280.0));
    }

    #[test]
    fn tail_seek_cancels_on_user_drag_or_upward_wheel_but_not_resize_anchor_shrink() {
        let mut s = TailSeekState::new();
        s.on_viewport_layout(700.0, true, false);
        s.on_content_layout(4200.0, true, false);
        s.on_scroll(3500.0, 4200.0, 700.0, true);

        // resize_anchor shifting y slightly upward while content height changed
        // (e.g. estimated block above shrank while one below grew) must NOT cancel Snap.
        let (follow, a) = s.on_scroll(3470.0, 4250.0, 700.0, true);
        assert!(follow);
        assert_eq!(s.seek, BottomSeek::Snap);
        assert_eq!(a.cmd, ScrollCmd::SnapToEnd);

        // Mouse wheel up with unchanged content height IMMEDIATELY cancels Snap & follow_tail.
        let (follow, a) = s.on_scroll(3400.0, 4250.0, 700.0, true);
        assert!(!follow);
        assert_eq!(s.seek, BottomSeek::Idle);
        assert!(a.cancel_timer);

        // Trackpad/scrollbar drag during Animate immediately cancels seek and clears follow_tail.
        let (follow, _) = s.on_scroll(0.0, 4250.0, 700.0, false);
        assert!(!follow);
        s.start_animate_to_bottom();
        let (follow, _) = s.on_scroll(1200.0, 4250.0, 700.0, true);
        assert!(follow);
        assert_eq!(s.seek, BottomSeek::Animate);
        let (follow, a) = s.on_scroll_drag_start(true);
        assert!(!follow);
        assert_eq!(s.seek, BottomSeek::Idle);
        assert!(a.cancel_timer);
    }

    #[test]
    fn agent_view_scrolls_to_true_bottom_on_tab_switch_and_single_down_arrow_click() {
        use nsh_core::{
            ApproxTextEngine, AttachmentAlignments, AttributedText, Command, Core, EventKind, EventPayload,
            MountItem, Op, PayloadValue, TextEngine, TextLayout,
            element::{JsEvent, Root, RustCall, RustOp, ToJs},
        };
        use crate::{collapse::Collapse, settings::Settings, state::AgentTab};

        /// Simulates real platform text metrics (taller than `nsh-core`'s
        /// `estimate_text` 1.2x heuristic used for culled offscreen text).
        #[derive(Clone, Copy)]
        struct TallerMeasuredTextEngine;

        impl TextEngine for TallerMeasuredTextEngine {
            type Prepared = <ApproxTextEngine as TextEngine>::Prepared;

            fn prepare(&self, text: &AttributedText) -> Self::Prepared {
                ApproxTextEngine.prepare(text)
            }

            fn prepare_aligned(&self, text: &AttributedText, alignments: &AttachmentAlignments) -> Self::Prepared {
                ApproxTextEngine.prepare_aligned(text, alignments)
            }

            fn first_baseline(&self, prepared: &Self::Prepared, max_width: Points) -> Option<Points> {
                ApproxTextEngine.first_baseline(prepared, max_width).map(|b| Points(b.0 * 1.45))
            }

            fn measure(&self, prepared: &Self::Prepared, max_width: Option<Points>) -> Size<Points> {
                let sz = ApproxTextEngine.measure(prepared, max_width);
                Size::new(sz.width, Points((sz.height.0 * 1.45).ceil()))
            }

            fn layout(&self, prepared: &Self::Prepared, size: Size<Points>) -> TextLayout {
                ApproxTextEngine.layout(prepared, size)
            }
        }

        const IDLE_TAB_ID: u64 = 999_901;
        const RUNNING_TAB_ID: u64 = 999_902;

        thread_local! {
            static ACTIVE_TAB: Cell<Option<Signal<u64>>> = const { Cell::new(None) };
        }

        fn make_long_live(tag: &str, status: AgentStatus, follow_tail: bool) -> LiveAgent {
            let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
                create_root(|| {
                    let mut list = Vec::new();
                    for i in 0..24 {
                        list.push(ThreadEntry {
                            key: next_key(),
                            kind: EntryKind::User {
                                text: signal(format!("[{tag}] User turn {i}: please inspect module {i} and explain the behavior in detail.")),
                                attachments: signal(Vec::new()),
                                animate_in: signal(None),
                            },
                        });
                        list.push(ThreadEntry {
                            key: next_key(),
                            kind: EntryKind::Assistant {
                                text: signal(format!(
                                    "[{tag}] Assistant reply {i}.\n\n[{tag}] Line two for turn {i} with enough prose to wrap across multiple lines in the transcript viewport so estimated culled text height differs meaningfully from real measured text height.\n\n[{tag}] Line three for turn {i} confirming the conclusion and final details."
                                )),
                                streaming: signal(false),
                            },
                        });
                    }
                    (
                        signal(list),
                        signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                        signal(Vec::new()),
                        signal(None),
                    )
                })
            });
            LiveAgent {
                owner,
                agent_name: owner.run(|| signal("Agent".into())),
                harness: "omp".into(),
                cwd: "/tmp".into(),
                client: Rc::new(RefCell::new(None)),
                generation: Rc::new(Cell::new(1)),
                entries,
                tool_calls: Rc::new(RefCell::new(HashMap::new())),
                permission: owner.run(|| signal(None)),
                permission_queue_len: owner.run(|| signal(0)),
                pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                question: owner.run(|| signal(None)),
                pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                pending_ask_input: Rc::new(RefCell::new(None)),
                turn_had_ask_tool: Rc::new(Cell::new(false)),
                turn_had_elicitation: Rc::new(Cell::new(false)),
                answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                turn_pr_refreshed: Rc::new(Cell::new(false)),
                last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                error: owner.run(|| signal(None)),
                composer_segments,
                attachments,
                queued_prompts: owner.run(|| signal(Vec::new())),
                prompt_nav: owner.run(|| signal(None)),
                supports_steering: owner.run(|| signal(false)),
                force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                submit_pulse: owner.run(|| signal((0, false))),
                pending_focus,
                next_image_num: Rc::new(Cell::new(1)),
                status: owner.run(|| signal(status)),
                model: owner.run(|| signal(None)),
                models: owner.run(|| signal(None)),
                modes: owner.run(|| signal(None)),
                usage: owner.run(|| signal(None)),
                applied_default_mode: Rc::new(Cell::new(false)),
                commands: owner.run(|| signal(Vec::new())),
                follow_tail: Rc::new(Cell::new(follow_tail)),
                started_at_ms: 0.0,
                wave_played: Rc::new(Cell::new(true)),
                active_todo: owner.run(|| signal(None)),
                active_todo_expanded: owner.run(|| signal(true)),
                superseded_todos: owner.run(|| signal(HashSet::new())),
                parked_walk: owner.run(|| signal(None)),
                paused_walk_badge: owner.run(|| signal(None)),
                parked_overlay: owner.run(|| signal(None)),
                parked_count: owner.run(|| signal(0)),
                pending_queue_clear: Rc::new(RefCell::new(None)),
                pending_reload: Rc::new(RefCell::new(None)),
                outage: OutageSignals::new(owner),
            }
        }

        #[component]
        fn TestHost() -> impl IntoElement {
            theme::provide();
            let shell = Shell {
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
                agents: signal(vec![
                    AgentTab {
                        id: IDLE_TAB_ID,
                        cwd: "/tmp".into(),
                        program: "omp".into(),
                        args: vec!["acp".into()],
                        label: "idle".into(),
                        command: "omp acp".into(),
                        status: AgentStatus::Idle,
                        session_id: None,
                        daemon_session_id: None,
                        model: None,
                        prompt: None,
                    },
                    AgentTab {
                        id: RUNNING_TAB_ID,
                        cwd: "/tmp".into(),
                        program: "omp".into(),
                        args: vec!["acp".into()],
                        label: "running".into(),
                        command: "omp acp".into(),
                        status: AgentStatus::Running,
                        session_id: None,
                        daemon_session_id: None,
                        model: None,
                        prompt: None,
                    },
                ]),
                changes: signal(Vec::new()),
                settings_tab: signal(None),
                columns: signal(HashMap::new()),
                statuses: signal(HashMap::new()),
                pr_refresh: signal(HashMap::new()),
                sidebar_open: signal(true),
                collapse: signal(Collapse::default()),
                collapse_tick: signal(0),
                panes_overlay: signal(false),
                focus_pending: signal(false),
                key_terminal: signal(None),
                run_id: signal(0),
            };
            provide_context(shell);

            SESSIONS.with(|s| {
                // Start IDLE_TAB with follow_tail=false to verify switching back to it
                // still lands at the bottom, and RUNNING_TAB with follow_tail=true + spinner.
                s.borrow_mut().insert(IDLE_TAB_ID, make_long_live("idle", AgentStatus::Idle, false));
                s.borrow_mut().insert(RUNNING_TAB_ID, make_long_live("running", AgentStatus::Running, true));
            });

            let active = signal(IDLE_TAB_ID);
            ACTIVE_TAB.with(|c| c.set(Some(active)));

            view().flex_1().child(each(
                move || vec![active.get()],
                |id| *id,
                move |id, _| agent_view().tab(id.get_untracked() as u32).group(0).flex_1().into_element(),
            ))
        }

        struct SimScroll {
            id: u32,
            y: f32,
            content_h: f32,
            viewport_h: f32,
            applied: u32,
            anim_target: Option<f32>,
            pressable_views: HashSet<u32>,
            view_sizes: HashMap<u32, Size<Points>>,
        }

        impl SimScroll {
            fn new() -> Self {
                Self {
                    id: 0,
                    y: 0.0,
                    content_h: 0.0,
                    viewport_h: 0.0,
                    applied: 0,
                    anim_target: None,
                    pressable_views: HashSet::new(),
                    view_sizes: HashMap::new(),
                }
            }

            fn down_arrow_btn(&self) -> Option<u32> {
                self.pressable_views.iter().copied().find(|id| {
                    self.view_sizes.get(id).is_some_and(|sz| {
                        (sz.width.0 - 30.0).abs() < 0.5 && (sz.height.0 - 30.0).abs() < 0.5
                    })
                })
            }

            fn max_y(&self) -> f32 {
                (self.content_h - self.viewport_h).max(0.0)
            }

            fn scroll_payload(&self) -> EventPayload {
                EventPayload::Map(vec![
                    ("offset", PayloadValue::Point(point(px(0.0), px(self.y)))),
                    ("contentSize", PayloadValue::Size(Size::new(px(720.0), px(self.content_h)))),
                    ("size", PayloadValue::Size(Size::new(px(720.0), px(self.viewport_h)))),
                    ("zoomScale", PayloadValue::Number(1.0)),
                ])
            }

            fn apply_batch(&mut self, batch: &nsh_core::MountBatch, core: &mut Core<TallerMeasuredTextEngine>) -> bool {
                let mut moved = false;
                for item in &batch.items {
                    match item {
                        MountItem::Create { id, kind: nsh_core::ViewKind::Scroll } => {
                            // The transcript scroll view is the first Scroll created per AgentView.
                            if self.id == 0 {
                                self.id = *id;
                            }
                        }
                        MountItem::Delete { id } => {
                            if *id == self.id {
                                self.id = 0;
                                self.y = 0.0;
                                self.content_h = 0.0;
                                self.viewport_h = 0.0;
                                self.applied = 0;
                                self.anim_target = None;
                            }
                            self.pressable_views.remove(id);
                            self.view_sizes.remove(id);
                        }
                        MountItem::Events { id, events } => {
                            if events.contains(EventKind::Press) {
                                self.pressable_views.insert(*id);
                            } else {
                                self.pressable_views.remove(id);
                            }
                        }
                        MountItem::Frame { id, frame } => {
                            self.view_sizes.insert(*id, frame.size);
                            if *id == self.id {
                                self.viewport_h = frame.size.height.0;
                            }
                        }
                        MountItem::ScrollContent { id, size } if *id == self.id => {
                            self.content_h = size.height.0;
                        }
                        MountItem::ScrollBy { id, dy, .. } if *id == self.id => {
                            self.applied += 1;
                            let max_y = self.max_y();
                            self.y = (self.y + dy.0).clamp(0.0, max_y);
                            if let Some(t) = self.anim_target.as_mut() {
                                *t = (*t + dy.0).clamp(0.0, max_y);
                            }
                            moved = true;
                        }
                        MountItem::Command { id, command: Command::ScrollTo { y, animated, .. } } if *id == self.id => {
                            self.applied += 1;
                            let target = y.0.clamp(0.0, self.max_y());
                            if *animated {
                                self.anim_target = Some(target);
                            } else {
                                self.anim_target = None;
                                self.y = target;
                                moved = true;
                            }
                        }
                        _ => {}
                    }
                }
                if moved && self.id != 0 {
                    core.set_scroll_offset(self.id, point(px(0.0), px(self.y)), self.applied);
                    let payload = self.scroll_payload();
                    let _ = core.component_event(self.id, EventKind::Scroll, &payload);
                }
                moved
            }

            fn pump(&mut self, core: &mut Core<TallerMeasuredTextEngine>) {
                let mut events = Vec::new();
                for _ in 0..40 {
                    core.begin_mount_turn();
                    let batch = core.commit();
                    let mut activity = false;
                    if let Some(ref b) = batch {
                        activity |= self.apply_batch(b, core);
                    }
                    events.clear();
                    core.take_events(&mut events);
                    for ev in events.drain(..) {
                        if let JsEvent::Event(id, kind, payload) = ev {
                            let _ = core.component_event(id, kind, &payload);
                            activity = true;
                        }
                    }
                    // Step an animated scroll in 3 frames, then emit ScrollEnd.
                    if let Some(target) = self.anim_target {
                        let next_y = if (target - self.y).abs() <= 1.0 {
                            self.anim_target = None;
                            target
                        } else {
                            self.y + (target - self.y) * 0.45
                        };
                        self.y = next_y;
                        core.set_scroll_offset(self.id, point(px(0.0), px(self.y)), self.applied);
                        let payload = self.scroll_payload();
                        let _ = core.component_event(self.id, EventKind::Scroll, &payload);
                        if self.anim_target.is_none() {
                            let end_payload = EventPayload::Scroll(point(px(0.0), px(self.y)));
                            let _ = core.component_event(self.id, EventKind::ScrollEnd, &end_payload);
                        }
                        activity = true;
                    }
                    if !activity && !core.has_paced_mounts() {
                        break;
                    }
                }
            }
        }

        let mut core = Core::new(TallerMeasuredTextEngine, Size::new(px(800.0), px(600.0)));
        core.mount_root(&Root::new::<TestHost>(|| ()));
        let mut sim = SimScroll::new();

        // 1. Opening IDLE tab: must land ALL the way at the real measured bottom
        //    even though culled bottom text expands when measured for real.
        let initial_batch = core.commit().expect("initial mount commits");
        sim.apply_batch(&initial_batch, &mut core);
        let initial_estimated_h = sim.content_h;
        sim.pump(&mut core);
        assert!(
            sim.content_h > initial_estimated_h + 20.0,
            "expected culled bottom text to grow when measured for real: initial={}, final={}",
            initial_estimated_h,
            sim.content_h
        );
        assert!(sim.content_h > sim.viewport_h * 2.0, "expected tall scrollable transcript, got ch={} vh={}", sim.content_h, sim.viewport_h);
        assert!(
            (sim.max_y() - sim.y).abs() <= 1.0,
            "idle tab switch must scroll all the way to the bottom: y={}, max_y={}, ch={}, vh={}",
            sim.y,
            sim.max_y(),
            sim.content_h,
            sim.viewport_h
        );
        assert!(sim.down_arrow_btn().is_none(), "down-arrow button must be hidden once settled at bottom");

        // 2. Scroll to top, append fresh never-measured messages far below the viewport,
        //    then click the down-arrow button ONCE: must retarget mid-animation and reach
        //    the true bottom in a single click.
        sim.y = 0.0;
        core.set_scroll_offset(sim.id, point(px(0.0), px(0.0)), sim.applied);
        let payload = sim.scroll_payload();
        let _ = core.component_event(sim.id, EventKind::Scroll, &payload);
        sim.pump(&mut core);
        core.apply(Op::Rust(RustOp {
            call: 10,
            run: RustCall::Op(Box::new(|_| {
                let live = SESSIONS
                    .with(|s| s.borrow().get(&IDLE_TAB_ID).cloned())
                    .expect("idle session");
                for i in 100..112 {
                    append_assistant(
                        &live,
                        format!(
                            "Fresh unmeasured reply {i}.\n\nExtra paragraph {i} long enough to wrap across multiple lines so its real measured height exceeds nsh-core's culled text estimate.\n\nClosing line for {i}."
                        ),
                    );
                }
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("append unmeasured replies");
        sim.pump(&mut core);
        let pre_click_estimated_h = sim.content_h;
        let btn = sim.down_arrow_btn().expect("down-arrow button should appear when scrolled to top");
        assert!(core.component_event(btn, EventKind::Press, &EventPayload::None));
        sim.pump(&mut core);
        assert!(
            sim.content_h > pre_click_estimated_h + 20.0,
            "expected newly appended culled text to grow during down-arrow scroll: pre={}, post={}",
            pre_click_estimated_h,
            sim.content_h
        );
        assert!(
            (sim.max_y() - sim.y).abs() <= 1.0,
            "single down-arrow click must scroll all the way to the bottom: y={}, max_y={}, ch={}, vh={}",
            sim.y,
            sim.max_y(),
            sim.content_h,
            sim.viewport_h
        );

        // 3. Switch to RUNNING tab (with spinner loader): must also land all the way at the bottom.
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(|_| {
                ACTIVE_TAB.with(|c| c.get().expect("active signal").set(RUNNING_TAB_ID));
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("switch tab");
        let switch_batch = core.commit().expect("tab switch commits");
        sim.apply_batch(&switch_batch, &mut core);
        let running_estimated_h = sim.content_h;
        sim.pump(&mut core);
        assert!(
            sim.content_h > running_estimated_h + 20.0,
            "expected running tab culled text to grow when measured: initial={}, final={}",
            running_estimated_h,
            sim.content_h
        );
        assert!(sim.content_h > sim.viewport_h * 2.0);
        assert!(
            (sim.max_y() - sim.y).abs() <= 1.0,
            "running tab switch with spinner must scroll all the way to the bottom: y={}, max_y={}, ch={}, vh={}",
            sim.y,
            sim.max_y(),
            sim.content_h,
            sim.viewport_h
        );

        // Clean up session state.
        let _ = core.apply(Op::Rust(RustOp {
            call: 2,
            run: RustCall::Op(Box::new(|_| {
                close(IDLE_TAB_ID);
                close(RUNNING_TAB_ID);
                ACTIVE_TAB.with(|c| c.set(None));
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }));
    }
}
