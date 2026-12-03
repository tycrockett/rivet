//! Branch-scoped parked queue (`@rivet/q`) storage, routing, and walk-list splitting.
//!
//! Shares `~/.claude/queue/<repo|_global>/<branch|_nobranch>.md` with the CLI `/q`
//! skill so Rivet ACP tabs and terminal Claude sessions stay in sync.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};

use crate::{agent_tab::RIVET_COMMAND_PREFIX, git};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParkedItem {
    pub description: String,
    pub context_ref: Option<String>,
    pub context_why: Option<String>,
    pub context_raw: Option<String>,
}

impl ParkedItem {
    pub fn display_context(&self) -> Option<String> {
        if let Some(raw) = self.context_raw.as_deref().filter(|s| !s.trim().is_empty()) {
            return Some(raw.to_owned());
        }
        match (self.context_ref.as_deref(), self.context_why.as_deref()) {
            (Some(r), Some(w)) => Some(format!("`{r}` — {w}")),
            (Some(r), None) => Some(format!("`{r}`")),
            (None, Some(w)) => Some(w.to_owned()),
            (None, None) => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QCommand {
    Walk { pasted: Option<String> },
    List,
    Plan,
    Clear,
    Resume,
    Add(String),
    WalkQueueCurrent,
    WalkSkip,
    WalkEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkDraftAction {
    Enqueue { has_note: bool },
    Skip { is_next: bool },
    Plan,
    End,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WalkAnswer {
    Queued(String),
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkItem {
    pub raw: String,
    pub answer: Option<WalkAnswer>,
}

pub const WALK_FOCUS_TAG: &str = "q-item";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WalkState {
    pub items: Vec<WalkItem>,
    pub cursor: usize,
    pub expanded: bool,
    pub queued_count: usize,
    /// True when the walk was started from pasted text (`@rivet/q\n...`) rather
    /// than the assistant's latest message already in conversation history.
    pub from_paste: bool,
    /// Cursor index whose `<q-item>` focus block was most recently sent to the
    /// agent, so follow-up turns on the same item do not repeat it.
    pub last_sent_cursor: Option<usize>,
}

impl WalkState {
    pub fn new(items: Vec<String>, from_paste: bool) -> Self {
        Self {
            items: items.into_iter().map(|raw| WalkItem { raw, answer: None }).collect(),
            cursor: 0,
            expanded: false,
            queued_count: 0,
            from_paste,
            last_sent_cursor: None,
        }
    }

    pub fn current(&self) -> Option<&WalkItem> {
        self.items.get(self.cursor)
    }

    pub fn has_unanswered(&self) -> bool {
        self.items.iter().any(|item| item.answer.is_none())
    }

    /// Returns `(current_1based, total)` when the walk still has unanswered items,
    /// for showing a compact `resume q · cur/total` pill while paused.
    pub fn badge_progress(&self) -> Option<(usize, usize)> {
        if self.items.is_empty() || !self.has_unanswered() {
            return None;
        }
        Some((self.cursor.min(self.items.len() - 1) + 1, self.items.len()))
    }

    fn normalized(mut self) -> Option<Self> {
        if self.items.is_empty() {
            return None;
        }
        self.cursor = self.cursor.min(self.items.len() - 1);
        if self.last_sent_cursor.is_some_and(|i| i >= self.items.len()) {
            self.last_sent_cursor = None;
        }
        Some(self)
    }

    /// Returns a `<q-item>...</q-item>` semantic block identifying the currently
    /// focused walk item if it has not already been sent for this cursor
    /// position, updating `last_sent_cursor`.
    pub fn take_focus_block(&mut self) -> Option<String> {
        if self.last_sent_cursor == Some(self.cursor) {
            return None;
        }
        let raw = self.items.get(self.cursor)?.raw.trim();
        if raw.is_empty() {
            return None;
        }
        let num = self.cursor + 1;
        let total = self.items.len();
        let body = if self.from_paste {
            if raw.contains('\n') {
                format!("{num}/{total}:\n{raw}")
            } else {
                format!("{num}/{total}: {raw}")
            }
        } else {
            let first_line = raw.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or(raw);
            let summary = truncate_one_line(first_line, 120);
            format!("{num}/{total}: {summary}")
        };
        let close_tag = format!("</{WALK_FOCUS_TAG}>");
        let safe_body = body.replace(&close_tag, &format!("&lt;/{WALK_FOCUS_TAG}&gt;"));
        self.last_sent_cursor = Some(self.cursor);
        Some(format!("<{WALK_FOCUS_TAG}>{safe_body}</{WALK_FOCUS_TAG}>"))
    }

    /// Records `answer` on the current item and advances `cursor`.
    /// Returns `Some(queued_count)` when advancing past the last item.
    pub fn record_and_advance(&mut self, answer: WalkAnswer) -> Option<usize> {
        if let Some(item) = self.items.get_mut(self.cursor) {
            let was_queued = matches!(item.answer, Some(WalkAnswer::Queued(_)));
            let now_queued = matches!(answer, WalkAnswer::Queued(_));
            if !was_queued && now_queued {
                self.queued_count += 1;
            } else if was_queued && !now_queued {
                self.queued_count = self.queued_count.saturating_sub(1);
            }
            item.answer = Some(answer);
        }
        if self.cursor + 1 < self.items.len() {
            self.cursor += 1;
            None
        } else {
            Some(self.queued_count)
        }
    }
}

#[cfg(test)]
thread_local! {
    static TEST_QUEUE_ROOT: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
    static TEST_WALK_STORE_PATH: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub fn set_test_queue_root(root: Option<PathBuf>) {
    TEST_QUEUE_ROOT.with(|cell| *cell.borrow_mut() = root);
}

#[cfg(test)]
pub fn set_test_walk_store_path(path: Option<PathBuf>) {
    TEST_WALK_STORE_PATH.with(|cell| *cell.borrow_mut() = path);
}

const WALK_STORE_FILE: &str = "parked-walks.json";
const WALK_STORE_VERSION: u32 = 1;
const MAX_SAVED_WALKS: usize = 64;

#[derive(Debug, Clone, Copy)]
pub struct WalkSessionKey<'a> {
    pub session_id: Option<&'a str>,
    pub daemon_session_id: Option<&'a str>,
    pub cwd: &'a str,
}

impl<'a> WalkSessionKey<'a> {
    fn sid(self) -> Option<&'a str> {
        self.session_id.filter(|s| !s.is_empty())
    }

    fn did(self) -> Option<&'a str> {
        self.daemon_session_id.filter(|s| !s.is_empty())
    }

    fn has_id(self) -> bool {
        self.sid().is_some() || self.did().is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedWalk {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daemon_session_id: Option<String>,
    pub cwd: String,
    pub active: bool,
    pub updated_at_ms: u64,
    pub state: WalkState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResumedWalk {
    pub state: WalkState,
    pub same_session: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct WalkStore {
    version: u32,
    walks: Vec<SavedWalk>,
}

impl Default for WalkStore {
    fn default() -> Self {
        Self {
            version: WALK_STORE_VERSION,
            walks: Vec::new(),
        }
    }
}

fn walk_store_path() -> Option<PathBuf> {
    #[cfg(test)]
    {
        if let Some(p) = TEST_WALK_STORE_PATH.with(|cell| cell.borrow().clone()) {
            return Some(p);
        }
        return TEST_QUEUE_ROOT.with(|cell| cell.borrow().as_ref().map(|root| root.join(WALK_STORE_FILE)));
    }
    #[cfg(not(test))]
    {
        Some(crate::settings::data_dir().join(WALK_STORE_FILE))
    }
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn read_walk_store(path: &Path) -> WalkStore {
    let Ok(text) = fs::read_to_string(path) else {
        return WalkStore::default();
    };
    let Ok(store) = serde_json::from_str::<WalkStore>(&text) else {
        return WalkStore::default();
    };
    if store.version != WALK_STORE_VERSION {
        return WalkStore::default();
    }
    store
}

fn write_walk_store(path: &Path, store: &WalkStore) {
    let write = path
        .parent()
        .map(fs::create_dir_all)
        .transpose()
        .and_then(|_| {
            let tmp = path.with_extension("json.tmp");
            fs::write(&tmp, serde_json::to_string_pretty(store).unwrap_or_default())?;
            fs::rename(&tmp, path)
        });
    if let Err(err) = write {
        eprintln!("rivet: could not save parked walk state: {err}");
    }
}

fn matches_session_strict(entry: &SavedWalk, key: WalkSessionKey<'_>) -> bool {
    let entry_sid = entry.session_id.as_deref().filter(|s| !s.is_empty());
    let entry_did = entry.daemon_session_id.as_deref().filter(|s| !s.is_empty());
    if let (Some(a), Some(b)) = (key.sid(), entry_sid) {
        return a == b;
    }
    if let (Some(a), Some(b)) = (key.did(), entry_did) {
        return a == b;
    }
    false
}

fn matches_session_or_unkeyed(entry: &SavedWalk, key: WalkSessionKey<'_>) -> bool {
    if key.has_id() {
        matches_session_strict(entry, key)
    } else {
        let entry_sid = entry.session_id.as_deref().filter(|s| !s.is_empty());
        let entry_did = entry.daemon_session_id.as_deref().filter(|s| !s.is_empty());
        entry_sid.is_none() && entry_did.is_none() && entry.cwd == key.cwd
    }
}

/// Persists `state` for the session identified by `key`.
/// `active = true` marks the walk for automatic restoration on Rivet restart;
/// `active = false` keeps it paused on disk so `@rivet/q resume` can reopen it.
pub fn save_walk(key: WalkSessionKey<'_>, state: &WalkState, active: bool) {
    let Some(path) = walk_store_path() else {
        return;
    };
    let Some(state) = state.clone().normalized() else {
        return;
    };
    let mut store = read_walk_store(&path);
    let mut merged_sid = key.sid().map(str::to_owned);
    let mut merged_did = key.did().map(str::to_owned);
    store.walks.retain(|entry| {
        if matches_session_or_unkeyed(entry, key) {
            if merged_sid.is_none() {
                merged_sid = entry.session_id.clone().filter(|s| !s.is_empty());
            }
            if merged_did.is_none() {
                merged_did = entry.daemon_session_id.clone().filter(|s| !s.is_empty());
            }
            false
        } else {
            true
        }
    });
    store.walks.insert(
        0,
        SavedWalk {
            session_id: merged_sid,
            daemon_session_id: merged_did,
            cwd: key.cwd.to_owned(),
            active,
            updated_at_ms: now_unix_ms(),
            state,
        },
    );
    store.walks.truncate(MAX_SAVED_WALKS);
    write_walk_store(&path, &store);
}

/// Loads the saved walk strictly matching `key`'s `session_id` or `daemon_session_id`.
/// Never falls back to another session in the same `cwd`.
pub fn load_session_walk(key: WalkSessionKey<'_>) -> Option<SavedWalk> {
    if !key.has_id() {
        return None;
    }
    let path = walk_store_path()?;
    let store = read_walk_store(&path);
    let mut found = store.walks.into_iter().find(|e| matches_session_strict(e, key))?;
    found.state = found.state.normalized()?;
    Some(found)
}

/// Backfills newly known `session_id` or updated `daemon_session_id` onto an existing
/// saved walk for this session without altering its `active` flag or walk state.
pub fn rebind_session_walk(key: WalkSessionKey<'_>) {
    if !key.has_id() {
        return;
    }
    let Some(path) = walk_store_path() else {
        return;
    };
    let mut store = read_walk_store(&path);
    let Some(pos) = store.walks.iter().position(|e| matches_session_strict(e, key)) else {
        return;
    };
    let mut changed = false;
    let entry = &mut store.walks[pos];
    if let Some(sid) = key.sid() {
        if entry.session_id.as_deref() != Some(sid) {
            entry.session_id = Some(sid.to_owned());
            changed = true;
        }
    }
    if let Some(did) = key.did() {
        if entry.daemon_session_id.as_deref() != Some(did) {
            entry.daemon_session_id = Some(did.to_owned());
            changed = true;
        }
    }
    if changed {
        let mut idx = 0;
        store.walks.retain(|e| {
            let keep = idx == pos || !matches_session_strict(e, key);
            idx += 1;
            keep
        });
        write_walk_store(&path, &store);
    }
}

/// Finds the best saved walk to resume for `key`: prefers this session's own saved walk,
/// falling back to the most recent saved walk in the same `cwd` that is not currently
/// active in another open tab (`excluded_active_sessions`).
pub fn load_resumable_walk(
    key: WalkSessionKey<'_>,
    excluded_active_sessions: &[(Option<String>, Option<String>)],
) -> Option<ResumedWalk> {
    let path = walk_store_path()?;
    let store = read_walk_store(&path);
    if let Some(entry) = store.walks.iter().find(|e| matches_session_or_unkeyed(e, key)) {
        if let Some(state) = entry.state.clone().normalized() {
            return Some(ResumedWalk {
                state,
                same_session: true,
            });
        }
    }
    let is_excluded = |entry: &SavedWalk| {
        excluded_active_sessions.iter().any(|(sid, did)| {
            let other = WalkSessionKey {
                session_id: sid.as_deref(),
                daemon_session_id: did.as_deref(),
                cwd: &entry.cwd,
            };
            other.has_id() && matches_session_strict(entry, other)
        })
    };
    let fallback = store
        .walks
        .into_iter()
        .find(|e| e.cwd == key.cwd && !is_excluded(e))?;
    let state = fallback.state.normalized()?;
    Some(ResumedWalk {
        state,
        same_session: false,
    })
}

/// Removes any persisted walk for `key` (e.g., when the user dismisses the paused walk pill).
pub fn delete_session_walk(key: WalkSessionKey<'_>) {
    let Some(path) = walk_store_path() else {
        return;
    };
    let mut store = read_walk_store(&path);
    let before = store.walks.len();
    store.walks.retain(|e| !matches_session_or_unkeyed(e, key));
    if store.walks.len() != before {
        write_walk_store(&path, &store);
    }
}

/// Resolves the branch-scoped queue file path matching `~/.claude/skills/q/SKILL.md`.
pub fn queue_file_for_cwd(cwd: &str) -> PathBuf {
    #[cfg(test)]
    let root = TEST_QUEUE_ROOT
        .with(|cell| cell.borrow().clone())
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".claude")
                .join("queue")
        });
    #[cfg(not(test))]
    let root = dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".claude")
        .join("queue");
    let repo = git::git(&["rev-parse", "--show-toplevel"], cwd)
        .ok()
        .and_then(|top| {
            Path::new(top.trim())
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        })
        .filter(|s| !s.is_empty());
    let branch = git::git(&["symbolic-ref", "--short", "HEAD"], cwd)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            git::git(&["rev-parse", "--short", "HEAD"], cwd)
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        });
    queue_file_in(&root, repo.as_deref(), branch.as_deref())
}

pub fn queue_file_in(root: &Path, repo: Option<&str>, branch: Option<&str>) -> PathBuf {
    let repo_dir = repo.filter(|s| !s.trim().is_empty()).unwrap_or("_global");
    let branch_slug = branch
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("_nobranch")
        .replace('/', "-");
    root.join(repo_dir).join(format!("{branch_slug}.md"))
}

pub fn read_items(path: &Path) -> Vec<ParkedItem> {
    let Ok(content) = fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_items(&content)
}

pub fn parse_items(content: &str) -> Vec<ParkedItem> {
    let mut items = Vec::new();
    let lines: Vec<&str> = content.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();
        if let Some(desc) = trimmed.strip_prefix("- [ ] ") {
            let description = desc.trim().to_owned();
            let mut context_raw = None;
            if i + 1 < lines.len() {
                let next = lines[i + 1];
                let is_indented = next.starts_with("  ") || next.starts_with('\t');
                let next_trimmed = next.trim();
                if is_indented && !next_trimmed.is_empty() && !next_trimmed.starts_with("- [") {
                    context_raw = Some(next_trimmed.to_owned());
                    i += 1;
                }
            }
            let (context_ref, context_why) = context_raw
                .as_deref()
                .map(parse_context_line)
                .unwrap_or((None, None));
            items.push(ParkedItem {
                description,
                context_ref,
                context_why,
                context_raw,
            });
        }
        i += 1;
    }
    items
}

fn parse_context_line(raw: &str) -> (Option<String>, Option<String>) {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('`') {
        if let Some(end) = rest.find('`') {
            let r = rest[..end].trim();
            let after = rest[end + 1..].trim();
            let why = after
                .strip_prefix('—')
                .or_else(|| after.strip_prefix("--"))
                .or_else(|| after.strip_prefix('-'))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let ctx_ref = (!r.is_empty()).then(|| r.to_owned());
            return (ctx_ref, why);
        }
    }
    (None, (!trimmed.is_empty()).then(|| trimmed.to_owned()))
}

pub fn append_item(path: &Path, description: &str, context: Option<&str>) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create queue dir: {e}"))?;
    }
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .map_err(|e| format!("open queue file: {e}"))?;
    writeln!(file, "- [ ] {}", description.trim()).map_err(|e| format!("write queue item: {e}"))?;
    if let Some(ctx) = context.map(str::trim).filter(|s| !s.is_empty()) {
        writeln!(file, "      {ctx}").map_err(|e| format!("write queue context: {e}"))?;
    }
    Ok(())
}

pub fn remove_item_at(path: &Path, index: usize) -> Result<Vec<ParkedItem>, String> {
    let mut items = read_items(path);
    if index >= items.len() {
        return Ok(items);
    }
    items.remove(index);
    write_items(path, &items)?;
    Ok(items)
}

pub fn write_items(path: &Path, items: &[ParkedItem]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create queue dir: {e}"))?;
    }
    let mut out = String::new();
    for item in items {
        out.push_str("- [ ] ");
        out.push_str(item.description.trim());
        out.push('\n');
        if let Some(ctx) = item.display_context() {
            out.push_str("      ");
            out.push_str(ctx.trim());
            out.push('\n');
        }
    }
    fs::write(path, out).map_err(|e| format!("write queue file: {e}"))
}

pub fn clear_file(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    fs::write(path, "").map_err(|e| format!("clear queue file: {e}"))
}

pub fn delete_file(path: &Path) -> Result<(), String> {
    if !path.exists() {
        return Ok(());
    }
    fs::remove_file(path).map_err(|e| format!("remove queue file: {e}"))
}

/// Parses composer text into a local `@rivet/q` or sticky-walk command, or returns `None`
/// so normal chat messages pass straight through to ACP.
pub fn parse_command(input: &str, in_walk: bool) -> Option<QCommand> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return None;
    }

    if in_walk {
        let lower = trimmed.to_ascii_lowercase();
        if matches!(lower.as_str(), "skip" | "next" | "@skip" | "@next") {
            return Some(QCommand::WalkSkip);
        }
        if lower == "@plan" {
            return Some(QCommand::Plan);
        }
        if lower == "@end" {
            return Some(QCommand::WalkEnd);
        }
        if let Some(after_at_q) = trimmed.strip_prefix("@q").or_else(|| trimmed.strip_prefix("@Q")) {
            if after_at_q.is_empty() || after_at_q.starts_with(char::is_whitespace) {
                let note = after_at_q.trim();
                return Some(if note.is_empty() {
                    QCommand::WalkQueueCurrent
                } else {
                    QCommand::Add(note.to_owned())
                });
            }
        }
        if let Some(rest) = lower.strip_prefix(RIVET_COMMAND_PREFIX) {
            if rest == "end" || rest == "end q" {
                return Some(QCommand::WalkEnd);
            }
        }
    }

    let after_q = trimmed.strip_prefix(RIVET_COMMAND_PREFIX)?.strip_prefix('q')?;
    if !after_q.is_empty() && !after_q.starts_with(char::is_whitespace) {
        return None;
    }

    if after_q.trim().is_empty() {
        return Some(QCommand::Walk { pasted: None });
    }

    // Text pasted on lines below `@rivet/q` starts a walk on that text directly.
    if let Some((first_line, rest)) = after_q.split_once('\n') {
        if first_line.trim().is_empty() && !rest.trim().is_empty() {
            return Some(QCommand::Walk {
                pasted: Some(rest.trim().to_owned()),
            });
        }
        let body = after_q.trim();
        if looks_like_pasted_list(body) {
            return Some(QCommand::Walk {
                pasted: Some(body.to_owned()),
            });
        }
    }

    let arg = after_q.trim();
    match arg {
        "list" => Some(QCommand::List),
        "plan" => Some(QCommand::Plan),
        "clear" => Some(QCommand::Clear),
        "resume" => Some(QCommand::Resume),
        _ => Some(QCommand::Add(arg.to_owned())),
    }
}

/// Returns the live walk action preview for composer text when in `@rivet/q` walk mode.
pub fn walk_draft_action(input: &str, in_walk: bool) -> Option<WalkDraftAction> {
    if !in_walk {
        return None;
    }
    match parse_command(input, true)? {
        QCommand::Add(_) => Some(WalkDraftAction::Enqueue { has_note: true }),
        QCommand::WalkQueueCurrent => Some(WalkDraftAction::Enqueue { has_note: false }),
        QCommand::WalkSkip => {
            let lower = input.trim().to_ascii_lowercase();
            Some(WalkDraftAction::Skip {
                is_next: matches!(lower.as_str(), "next" | "@next"),
            })
        }
        QCommand::Plan => Some(WalkDraftAction::Plan),
        QCommand::WalkEnd => Some(WalkDraftAction::End),
        _ => None,
    }
}

fn looks_like_pasted_list(body: &str) -> bool {
    let list_lines = body
        .lines()
        .filter(|l| strip_list_marker(l.trim_start()).is_some())
        .count();
    list_lines >= 2
}

/// Splits text into walk items on the boundary the text already uses:
/// bullets/numbered entries, blank-line paragraphs, or individual lines.
/// Never re-orders, dedupes, drops, or merges items.
pub fn split_walk_items(text: &str) -> Vec<String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let lines: Vec<&str> = trimmed.lines().collect();

    // 1. Bullet or numbered list items (respecting fenced code blocks).
    if let Some(items) = split_list_entries(&lines) {
        return items;
    }

    // 2. Blank-line paragraphs (respecting fenced code blocks).
    let paragraphs = split_paragraphs(&lines);
    if paragraphs.len() >= 2 {
        return paragraphs;
    }

    // 3. Individual non-empty lines.
    lines
        .into_iter()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(str::to_owned)
        .collect()
}

fn split_list_entries(lines: &[&str]) -> Option<Vec<String>> {
    let mut in_fence = false;
    let mut top_markers: Vec<(usize, usize)> = Vec::new();

    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let indent = line.len() - trimmed.len();
        if strip_list_marker(trimmed).is_some() {
            top_markers.push((idx, indent));
        }
    }

    if top_markers.len() < 2 {
        return None;
    }

    let min_indent = top_markers.iter().map(|&(_, ind)| ind).min().unwrap_or(0);
    let starts: Vec<usize> = top_markers
        .into_iter()
        .filter(|&(_, ind)| ind <= min_indent + 1)
        .map(|(idx, _)| idx)
        .collect();

    if starts.len() < 2 {
        return None;
    }

    let mut out = Vec::with_capacity(starts.len());
    for (k, &start) in starts.iter().enumerate() {
        let end = starts.get(k + 1).copied().unwrap_or(lines.len());
        let first_trimmed = lines[start].trim_start();
        let first_body = strip_list_marker(first_trimmed).unwrap_or(first_trimmed);
        let mut entry = first_body.trim_end().to_owned();
        let mut tail_lines: Vec<&str> = lines[start + 1..end].to_vec();
        while tail_lines.last().is_some_and(|l| l.trim().is_empty()) {
            tail_lines.pop();
        }
        // Stop before a trailing closing prose paragraph after a blank line on the last item.
        if k + 1 == starts.len() {
            if let Some(blank_pos) = tail_lines.iter().position(|l| l.trim().is_empty()) {
                let after = &tail_lines[blank_pos + 1..];
                let unindented_after = after
                    .first()
                    .is_some_and(|l| (l.len() - l.trim_start().len()) <= min_indent);
                if unindented_after {
                    tail_lines.truncate(blank_pos);
                }
            }
        }
        for cont in tail_lines {
            entry.push('\n');
            entry.push_str(cont.trim_end());
        }
        let cleaned = entry.trim().to_owned();
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
    }

    (out.len() >= 2).then_some(out)
}

fn split_paragraphs(lines: &[&str]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut in_fence = false;
    for &line in lines {
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
            in_fence = !in_fence;
        }
        if !in_fence && line.trim().is_empty() {
            if !cur.is_empty() {
                out.push(cur.join("\n").trim().to_owned());
                cur.clear();
            }
        } else {
            cur.push(line.trim_end());
        }
    }
    if !cur.is_empty() {
        out.push(cur.join("\n").trim().to_owned());
    }
    out.into_iter().filter(|p| !p.is_empty()).collect()
}

fn strip_list_marker(trimmed: &str) -> Option<&str> {
    // Markdown task list `- [ ] foo` or `- [x] foo`
    if let Some(rest) = trimmed
        .strip_prefix("- [ ] ")
        .or_else(|| trimmed.strip_prefix("- [x] "))
        .or_else(|| trimmed.strip_prefix("- [X] "))
    {
        return Some(rest);
    }
    // Bullet `- `, `* `, `• `
    if let Some(rest) = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("• "))
    {
        return Some(rest);
    }
    // Numbered `1. `, `12) `
    let digits = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits > 0 && digits <= 4 {
        let after = &trimmed[digits..];
        if let Some(rest) = after.strip_prefix(". ").or_else(|| after.strip_prefix(") ")) {
            return Some(rest);
        }
    }
    None
}

/// Harvests a real context line from the active walk item (if any) without
/// inventing or duplicating the description verbatim.
pub fn harvest_walk_context(description: &str, walk_item: Option<&str>) -> Option<String> {
    let item = walk_item?.trim();
    if item.is_empty() {
        return None;
    }
    let first_line = item.lines().next().unwrap_or(item).trim();
    let file_ref = extract_code_or_path_ref(item);
    let same_as_desc = first_line.eq_ignore_ascii_case(description.trim());
    match (file_ref, same_as_desc) {
        (Some(r), true) => Some(format!("`{r}`")),
        (Some(r), false) => {
            let short = truncate_one_line(first_line, 120);
            Some(format!("`{r}` — {short}"))
        }
        (None, true) => None,
        (None, false) => Some(truncate_one_line(first_line, 140)),
    }
}

/// Converts a raw walk item into a single-line queue description plus optional
/// context line when the user enqueues the current item directly via bare `@q`.
pub fn walk_item_to_entry(raw: &str) -> Option<(String, Option<String>)> {
    let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next()?;
    let rest: Vec<&str> = lines.collect();
    let file_ref = extract_code_or_path_ref(raw);
    let ctx = if rest.is_empty() {
        file_ref.map(|r| format!("`{r}`"))
    } else {
        let joined = rest.join(" ");
        match file_ref {
            Some(r) if !joined.starts_with('`') => {
                Some(format!("`{r}` — {}", truncate_one_line(&joined, 120)))
            }
            _ => Some(truncate_one_line(&joined, 140)),
        }
    };
    Some((first.to_owned(), ctx))
}

fn extract_code_or_path_ref(text: &str) -> Option<String> {
    // Prefer an explicit backticked token that looks like a file path or identifier.
    let mut rest = text;
    while let Some(start) = rest.find('`') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('`') else {
            break;
        };
        let token = after[..end].trim();
        if !token.is_empty() && token.len() <= 120 && !token.contains('\n') {
            return Some(token.to_owned());
        }
        rest = &after[end + 1..];
    }
    // Otherwise look for a `path/to/file.ext[:line]` token.
    for word in text.split_whitespace() {
        let clean = word.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']' | ',' | ';' | ':' | '"' | '\''));
        if clean.contains('/') && clean.contains('.') && clean.len() <= 120 {
            return Some(clean.to_owned());
        }
    }
    None
}

fn truncate_one_line(s: &str, max_chars: usize) -> String {
    let mut out: String = s.chars().take(max_chars).collect();
    if s.chars().count() > max_chars {
        out.push('…');
    }
    out
}

pub fn build_plan_prompt(items: &[ParkedItem], in_plan_mode: bool) -> String {
    let mut out = String::new();
    if in_plan_mode {
        out.push_str("Write one combined implementation plan covering every queued item below.\n");
    } else {
        out.push_str("Plan only — do not edit any files. Write one combined implementation plan covering every queued item below.\n");
    }
    out.push_str("Read the code each item names before planning it (context lines are pointers, not proof). Group items that touch the same code and call out any conflicts.\n\n");
    for (idx, item) in items.iter().enumerate() {
        out.push_str(&format!("{}. {}\n", idx + 1, item.description));
        if let Some(ctx) = item.display_context() {
            out.push_str(&format!("   {ctx}\n"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_file_path_matches_skill_conventions() {
        let root = Path::new("/tmp/q");
        assert_eq!(
            queue_file_in(root, Some("rivet"), Some("feature/sso")),
            PathBuf::from("/tmp/q/rivet/feature-sso.md")
        );
        assert_eq!(
            queue_file_in(root, None, None),
            PathBuf::from("/tmp/q/_global/_nobranch.md")
        );
    }

    #[test]
    fn command_routing_matches_reserved_set() {
        assert_eq!(parse_command("@rivet/q", false), Some(QCommand::Walk { pasted: None }));
        assert_eq!(parse_command("@rivet/q list", false), Some(QCommand::List));
        assert_eq!(parse_command("@rivet/q plan", false), Some(QCommand::Plan));
        assert_eq!(parse_command("@rivet/q clear", false), Some(QCommand::Clear));
        assert_eq!(parse_command("@rivet/q resume", false), Some(QCommand::Resume));
        assert_eq!(parse_command("@rivet/q resume", true), Some(QCommand::Resume));
        assert_eq!(
            parse_command("@rivet/q resume the polling loop", false),
            Some(QCommand::Add("resume the polling loop".into()))
        );
        assert_eq!(
            parse_command("@rivet/q clear the stale flags", false),
            Some(QCommand::Add("clear the stale flags".into()))
        );
        assert_eq!(
            parse_command("@rivet/q list endpoints in auth", false),
            Some(QCommand::Add("list endpoints in auth".into()))
        );
        assert_eq!(parse_command("@rivet/quit", false), None);
        assert_eq!(parse_command("/q harness skill", false), None);
        assert_eq!(parse_command("skip", false), None);
        assert_eq!(parse_command("skip", true), Some(QCommand::WalkSkip));
        assert_eq!(parse_command("next", true), Some(QCommand::WalkSkip));
        assert_eq!(parse_command("@skip", false), None);
        assert_eq!(parse_command("@next", false), None);
        assert_eq!(parse_command("@plan", false), None);
        assert_eq!(parse_command("@end", false), None);
        assert_eq!(parse_command("@q fix it", false), None);
        assert_eq!(parse_command("@q", false), None);
        assert_eq!(parse_command("@skip", true), Some(QCommand::WalkSkip));
        assert_eq!(parse_command("@NEXT", true), Some(QCommand::WalkSkip));
        assert_eq!(parse_command("@plan", true), Some(QCommand::Plan));
        assert_eq!(parse_command("@PLAN", true), Some(QCommand::Plan));
        assert_eq!(parse_command("@end", true), Some(QCommand::WalkEnd));
        assert_eq!(parse_command("@END", true), Some(QCommand::WalkEnd));
        assert_eq!(parse_command("@skipper", true), None);
        assert_eq!(parse_command("@next/router", true), None);
        assert_eq!(parse_command("@planner", true), None);
        assert_eq!(parse_command("@endpoint", true), None);
        assert_eq!(parse_command("@skip because fixed", true), None);
        assert_eq!(parse_command("@plan now", true), None);
        assert_eq!(parse_command("@end now", true), None);
        assert_eq!(parse_command("@q", true), Some(QCommand::WalkQueueCurrent));
        assert_eq!(parse_command("@q   ", true), Some(QCommand::WalkQueueCurrent));
        assert_eq!(
            parse_command("@q fix retry timestamp", true),
            Some(QCommand::Add("fix retry timestamp".into()))
        );
        assert_eq!(
            parse_command("@Q keep this", true),
            Some(QCommand::Add("keep this".into()))
        );
        assert_eq!(parse_command("@query", true), None);
        assert_eq!(parse_command("@rivet/end", true), Some(QCommand::WalkEnd));
        assert_eq!(parse_command("/end", true), None);
        assert_eq!(parse_command("why does retry skip?", true), None);

        assert_eq!(walk_draft_action("@q", false), None);
        assert_eq!(walk_draft_action("@q", true), Some(WalkDraftAction::Enqueue { has_note: false }));
        assert_eq!(
            walk_draft_action("@q fix it", true),
            Some(WalkDraftAction::Enqueue { has_note: true })
        );
        assert_eq!(
            walk_draft_action("@rivet/q fix it", true),
            Some(WalkDraftAction::Enqueue { has_note: true })
        );
        assert_eq!(walk_draft_action("@rivet/q", true), None);
        assert_eq!(walk_draft_action("@rivet/q list", true), None);
        assert_eq!(
            walk_draft_action("@skip", true),
            Some(WalkDraftAction::Skip { is_next: false })
        );
        assert_eq!(
            walk_draft_action("@next", true),
            Some(WalkDraftAction::Skip { is_next: true })
        );
        assert_eq!(
            walk_draft_action("next", true),
            Some(WalkDraftAction::Skip { is_next: true })
        );
        assert_eq!(walk_draft_action("@plan", true), Some(WalkDraftAction::Plan));
        assert_eq!(walk_draft_action("@rivet/q plan", true), Some(WalkDraftAction::Plan));
        assert_eq!(walk_draft_action("@plan", false), None);
        assert_eq!(walk_draft_action("@end", true), Some(WalkDraftAction::End));
        assert_eq!(walk_draft_action("@rivet/end", true), Some(WalkDraftAction::End));
        assert_eq!(walk_draft_action("@end", false), None);
        assert_eq!(walk_draft_action("normal question", true), None);

        assert_eq!(
            walk_item_to_entry("Fix retry in `src/retry.rs:42`\n  extra detail"),
            Some((
                "Fix retry in `src/retry.rs:42`".into(),
                Some("`src/retry.rs:42` — extra detail".into())
            ))
        );
        assert_eq!(
            walk_item_to_entry("Plain single line item"),
            Some(("Plain single line item".into(), None))
        );
    }

    #[test]
    fn pasted_text_after_q_starts_walk() {
        assert_eq!(
            parse_command("@rivet/q\n- first\n- second", false),
            Some(QCommand::Walk {
                pasted: Some("- first\n- second".into())
            })
        );
        assert_eq!(
            parse_command("@rivet/q 1. first\n2. second", false),
            Some(QCommand::Walk {
                pasted: Some("1. first\n2. second".into())
            })
        );
    }

    #[test]
    fn splits_bullets_paragraphs_and_lines_in_order() {
        let bullets = "Found 2 issues:\n- First bug\n  extra detail\n- Second bug\n\nWant me to fix?";
        assert_eq!(
            split_walk_items(bullets),
            vec!["First bug\n  extra detail".to_owned(), "Second bug".to_owned()]
        );

        let numbered = "1. Alpha\n2. Beta\n3. Gamma";
        assert_eq!(
            split_walk_items(numbered),
            vec!["Alpha".to_owned(), "Beta".to_owned(), "Gamma".to_owned()]
        );

        let paras = "First paragraph\nline two\n\nSecond paragraph";
        assert_eq!(
            split_walk_items(paras),
            vec!["First paragraph\nline two".to_owned(), "Second paragraph".to_owned()]
        );

        let lines = "one\ntwo\nthree";
        assert_eq!(
            split_walk_items(lines),
            vec!["one".to_owned(), "two".to_owned(), "three".to_owned()]
        );
    }

    #[test]
    fn parse_and_roundtrip_items() {
        let dir = std::env::temp_dir().join(format!("rivet-q-test-{}", std::process::id()));
        let file = dir.join("main.md");
        let _ = fs::remove_file(&file);
        append_item(&file, "fix retry timestamp", Some("`src/retry.rs:42` — skipped on retry")).unwrap();
        append_item(&file, "clean up stale flag", None).unwrap();

        let items = read_items(&file);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].description, "fix retry timestamp");
        assert_eq!(items[0].context_ref.as_deref(), Some("src/retry.rs:42"));
        assert_eq!(items[0].context_why.as_deref(), Some("skipped on retry"));
        assert_eq!(items[1].description, "clean up stale flag");
        assert_eq!(items[1].display_context(), None);

        let after_rm = remove_item_at(&file, 0).unwrap();
        assert_eq!(after_rm.len(), 1);
        assert_eq!(after_rm[0].description, "clean up stale flag");

        clear_file(&file).unwrap();
        assert!(read_items(&file).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn walk_state_tracks_answers_and_completion() {
        let mut walk = WalkState::new(vec!["A".into(), "B".into()], false);
        assert_eq!(walk.record_and_advance(WalkAnswer::Queued("fix A".into())), None);
        assert_eq!(walk.cursor, 1);
        assert_eq!(walk.items[0].answer, Some(WalkAnswer::Queued("fix A".into())));
        assert_eq!(walk.record_and_advance(WalkAnswer::Skipped), Some(1));
        assert_eq!(walk.items[1].answer, Some(WalkAnswer::Skipped));
    }

    #[test]
    fn walk_focus_block_dedupes_per_cursor_and_respects_source() {
        // Assistant-sourced walk sends a compact 1-line pointer once per cursor.
        let mut walk = WalkState::new(
            vec![
                "First bug in `src/retry.rs`\n  extra detail line".into(),
                "Second bug with </q-item> literal".into(),
            ],
            false,
        );
        assert_eq!(
            walk.take_focus_block().as_deref(),
            Some("<q-item>1/2: First bug in `src/retry.rs`</q-item>")
        );
        // Follow-up on the same item does not repeat the block.
        assert_eq!(walk.take_focus_block(), None);

        // Moving to item 1 sends item 1 and sanitizes any literal closing tag.
        walk.cursor = 1;
        assert_eq!(
            walk.take_focus_block().as_deref(),
            Some("<q-item>2/2: Second bug with &lt;/q-item&gt; literal</q-item>")
        );
        assert_eq!(walk.take_focus_block(), None);

        // Jumping back to item 0 re-anchors the agent to item 0.
        walk.cursor = 0;
        assert_eq!(
            walk.take_focus_block().as_deref(),
            Some("<q-item>1/2: First bug in `src/retry.rs`</q-item>")
        );

        // Pasted-text walk includes the full multiline item body since the agent hasn't seen it.
        let mut pasted = WalkState::new(
            vec!["Pasted title\n  extra context".into(), "Single line".into()],
            true,
        );
        assert_eq!(
            pasted.take_focus_block().as_deref(),
            Some("<q-item>1/2:\nPasted title\n  extra context</q-item>")
        );
        pasted.cursor = 1;
        assert_eq!(
            pasted.take_focus_block().as_deref(),
            Some("<q-item>2/2: Single line</q-item>")
        );
    }

    #[test]
    fn walk_store_persists_rebinds_and_resumes_with_cwd_fallback() {
        let tmp_dir = std::env::temp_dir().join(format!(
            "rivet-walk-store-test-{}-{}",
            std::process::id(),
            now_unix_ms()
        ));
        let store_path = tmp_dir.join("parked-walks.json");
        set_test_walk_store_path(Some(store_path.clone()));

        let mut walk = WalkState::new(vec!["Item A".into(), "Item B".into(), "Item C".into()], false);
        assert_eq!(walk.record_and_advance(WalkAnswer::Queued("fix A".into())), None);
        assert!(walk.take_focus_block().is_some());
        assert_eq!(walk.cursor, 1);
        assert_eq!(walk.last_sent_cursor, Some(1));

        // 1. Save with only daemon_session_id (before ACP Ready provides session_id).
        let before_ready = WalkSessionKey {
            session_id: None,
            daemon_session_id: Some("acp-1"),
            cwd: "/tmp/repo-a",
        };
        save_walk(before_ready, &walk, true);
        let loaded = load_session_walk(before_ready).expect("loaded by daemon_session_id");
        assert!(loaded.active);
        assert_eq!(loaded.state, walk);

        // 2. Rebind once Ready supplies session_id, then match after acpd restart (new daemon id).
        let after_ready = WalkSessionKey {
            session_id: Some("sess-1"),
            daemon_session_id: Some("acp-1"),
            cwd: "/tmp/repo-a",
        };
        rebind_session_walk(after_ready);
        let after_acpd_restart = WalkSessionKey {
            session_id: Some("sess-1"),
            daemon_session_id: Some("acp-99"),
            cwd: "/tmp/repo-a",
        };
        let restored = load_session_walk(after_acpd_restart).expect("loaded by session_id");
        assert!(restored.active);
        assert_eq!(restored.state.cursor, 1);
        assert_eq!(restored.state.items[0].answer, Some(WalkAnswer::Queued("fix A".into())));

        // 3. Another session in the same cwd does NOT auto-restore via strict load_session_walk.
        let other_tab = WalkSessionKey {
            session_id: Some("sess-2"),
            daemon_session_id: Some("acp-2"),
            cwd: "/tmp/repo-a",
        };
        assert!(load_session_walk(other_tab).is_none());

        // 4. Explicit resume skips walks active in other open tabs, but falls back once not excluded.
        let excluded = vec![(Some("sess-1".into()), Some("acp-1".into()))];
        assert!(load_resumable_walk(other_tab, &excluded).is_none());
        let fallback = load_resumable_walk(other_tab, &[]).expect("cwd fallback resume");
        assert!(!fallback.same_session);
        assert_eq!(fallback.state.cursor, 1);

        // 5. Same-session resume prefers the session's own walk.
        save_walk(after_ready, &walk, false);
        let same = load_resumable_walk(after_ready, &[]).expect("same session resume");
        assert!(same.same_session);
        assert_eq!(same.state.cursor, 1);
        assert!(!load_session_walk(after_ready).unwrap().active);

        // 6. Deleting removes only this session's entry.
        delete_session_walk(after_ready);
        assert!(load_session_walk(after_ready).is_none());
        assert!(load_resumable_walk(other_tab, &[]).is_none());

        set_test_walk_store_path(None);
        let _ = fs::remove_dir_all(&tmp_dir);
    }
}
