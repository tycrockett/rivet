//! Rivet notes: `.md` files in the `notes` folder of Rivet's data
//! directory, shared by every terminal and written by agents through the
//! `saveNote` tool. A group also has notes of
//! its own, in its folder beside its memories, which only the terminals in
//! its tabs show; a note moves between the two from its menu. Under an
//! agent's terminal a strip shows one tile per note, newest edit first, a
//! group's in the info color; a note that @mentions this terminal or its
//! workspace is outlined and moved to the front. A terminal in one of a
//! group's tabs, its home included, also gets that group's memories, as one
//! tile with a count. Tiles that do not fit the row go behind a ⋯ tile.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    time::Duration,
};

use nsh_core::{
    element::{
        desktop::{MenuItem, popup_menu},
        measure_text,
    },
    prelude::*,
};

use crate::{
    git,
    hub::{self, TargetKind, engine},
    settings::{self, Settings},
    state::{self, Shell},
    theme::{self, mix},
    workspace::group_key,
};

#[derive(Debug, Clone, PartialEq)]
pub struct Note {
    pub name: String,
    pub path: String,
    mtime: f64,
    pub mentions: Vec<String>,
    /// The signature's `@handle · repo (branch)`: who wrote it.
    pub from: Option<String>,
    /// The group whose folder holds it; None for a note every terminal shows.
    pub group: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Memory {
    pub name: String,
    pub path: String,
    mtime: f64,
}

#[derive(Clone, Copy)]
pub struct Notes {
    pub notes: Signal<Vec<Note>>,
    /// Each group's memories, by the group's name.
    pub memories: Signal<HashMap<String, Vec<Memory>>>,
    /// Each group's own notes, by the group's name.
    pub group_notes: Signal<HashMap<String, Vec<Note>>>,
    /// Terminals running an agent: the only ones that show the strip.
    pub agents: Signal<Vec<u64>>,
    /// Bumped to re-read the folders now rather than at the next 3s poll
    /// (`refreshNotesAtom` after `saveNote`).
    tick: Signal<u32>,
}

thread_local! {
    static PROVIDED: std::cell::Cell<Option<Notes>> = const { std::cell::Cell::new(None) };
}

/// Re-reads the notes now, from code with no UI context (the MCP tools).
pub fn refresh() {
    if let Some(n) = PROVIDED.with(|p| p.get()) {
        n.tick.update(|t| *t += 1);
    }
}

pub fn notes_dir() -> PathBuf {
    settings::data_dir().join("notes")
}

/// A group's memory folder: `groups/group-<id>/memories`, from the group's id in settings,
/// so a rename keeps it and a home doesn't change it. None only for a
/// group with no id, which settings that went through `load` or
/// `set_settings` never have.
pub fn memories_dir(s: &Settings, group: &str) -> Option<PathBuf> {
    Some(id_dir(&groups_root(), s.group_ids.get(group)?))
}

/// A group's notes folder: `groups/group-<id>/notes`, beside its
/// memories and keyed the same way.
pub fn group_notes_dir(s: &Settings, group: &str) -> Option<PathBuf> {
    Some(group_root(&groups_root(), s.group_ids.get(group)?).join("notes"))
}

/// The group of the deepest tab holding `cwd`, so a home nested under a
/// member still wins.
pub fn group_at(s: &Settings, cwd: &str) -> Option<String> {
    let owner = s
        .tabs
        .iter()
        .chain(&s.pinned)
        .filter(|t| cwd == t.path || cwd.starts_with(&format!("{}/", t.path)))
        .max_by_key(|t| t.path.len())?;
    group_key(owner, &s.groups).map(str::to_owned)
}

pub(crate) fn groups_root() -> PathBuf {
    settings::data_dir().join("groups")
}

fn group_root(root: &Path, id: &str) -> PathBuf {
    root.join(format!("group-{id}"))
}

fn id_dir(root: &Path, id: &str) -> PathBuf {
    group_root(root, id).join("memories")
}

/// The @handles in a note: `@backend` or `@backend/k3f9`,
/// lowercased, not an email's `a@b` nor a path's `…/@scope`.
pub fn mentions(text: &str) -> Vec<String> {
    let segment = |s: &str| -> usize {
        let mut chars = s.char_indices();
        match chars.next() {
            Some((_, c)) if c.is_ascii_alphanumeric() => {}
            _ => return 0,
        }
        s.char_indices()
            .find(|(_, c)| !(c.is_ascii_alphanumeric() || *c == '-'))
            .map_or(s.len(), |(i, _)| i)
    };
    let mut out: Vec<String> = Vec::new();
    for (at, _) in text.match_indices('@') {
        let before = text[..at].chars().next_back();
        if before.is_some_and(|c| c.is_alphanumeric() || c == '_' || matches!(c, '.' | '@' | '/')) {
            continue;
        }
        let rest = &text[at + 1..];
        let first = segment(rest);
        if first == 0 {
            continue;
        }
        let mut len = first;
        if let Some(tail) = rest[first..].strip_prefix('/') {
            let second = segment(tail);
            if second > 0 {
                len += 1 + second;
            }
        }
        let h = rest[..len].to_lowercase();
        if !out.contains(&h) {
            out.push(h);
        }
    }
    out
}

/// The note without its last-line signature, and who signed it
/// (`splitSignature`: `\n*— from (.+?)\s*$`).
pub fn split_signature(text: &str) -> (&str, Option<String>) {
    let trimmed = text.trim_end();
    if let Some(at) = trimmed.rfind("— from ") {
        let from = &trimmed[at + "— from ".len()..];
        if !from.is_empty() && !from.contains('\n') {
            let body = trimmed[..at].trim_end_matches('\n');
            return (body, Some(from.to_owned()));
        }
    }
    (text, None)
}

fn mtime(path: &std::path::Path) -> Option<f64> {
    let meta = std::fs::metadata(path).ok().filter(|m| m.is_file())?;
    let t = meta.modified().ok()?.duration_since(std::time::UNIX_EPOCH).ok()?;
    Some(t.as_secs_f64() * 1000.0)
}

pub fn md_files(dir: &std::path::Path) -> Vec<(String, PathBuf, f64)> {
    let Ok(entries) = std::fs::read_dir(dir) else { return Vec::new() };
    let mut out: Vec<(String, PathBuf, f64)> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let stem = name.strip_suffix(".md").filter(|_| !name.starts_with('.'))?.to_owned();
            let path = e.path();
            mtime(&path).map(|m| (stem, path, m))
        })
        .collect();
    out.sort_by(|a, b| b.2.total_cmp(&a.2));
    out
}

/// The notes in `dir`, newest edit first; a file's text is read again only
/// when its mtime changed (`refreshNotesAtom`).
fn read_notes(dir: &Path, group: Option<&str>, prev: &[Note]) -> Vec<Note> {
    let group = group.map(str::to_owned);
    md_files(dir)
        .into_iter()
        .map(|(name, path, m)| {
            let path = path.to_string_lossy().into_owned();
            if let Some(hit) = prev.iter().find(|n| n.path == path && n.mtime == m) {
                // A renamed group keeps its folder, so only the name can be stale.
                return Note { group: group.clone(), ..hit.clone() };
            }
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let (body, from) = split_signature(&text);
            Note { name, mentions: mentions(body), path, mtime: m, from, group: group.clone() }
        })
        .collect()
}

/// Makes the notes state and keeps it current: terminal agents every 1.5s,
/// the notes, group notes and memories every 3s while an agent runs.
pub fn provide(shell: Shell) -> Notes {
    let tick = signal(0_u32);
    let notes = Notes { notes: signal(Vec::new()), memories: signal(HashMap::new()), group_notes: signal(HashMap::new()), agents: signal(Vec::new()), tick };
    provide_context(notes);
    PROVIDED.with(|p| p.set(Some(notes)));
    set_interval(Duration::from_millis(1500), move || {
        let ids: Vec<u64> = shell.terms.with_untracked(|t| t.iter().map(|t| t.id).collect());
        let agents: Vec<u64> = ids.into_iter().filter(|id| engine::terminal_status(*id).agent.is_some()).collect();
        notes.agents.set(agents);
    });
    set_interval(Duration::from_millis(3000), move || tick.update(|n| *n += 1));
    effect(move || {
        tick.get();
        if notes.agents.with(Vec::is_empty) && shell.agents.with(Vec::is_empty) {
            return;
        }
        let prev = notes.notes.get_untracked();
        let prev_group: Vec<Note> = notes.group_notes.with_untracked(|m| m.values().flatten().cloned().collect());
        let dirs: Vec<(String, PathBuf, PathBuf)> =
            shell.settings.with_untracked(|s| s.groups.iter().filter_map(|g| Some((g.clone(), memories_dir(s, g)?, group_notes_dir(s, g)?))).collect());
        spawn(async move {
            let (next, memories, group_notes) = git::off_thread(move || {
                let mut memories: HashMap<String, Vec<Memory>> = HashMap::new();
                let mut group_notes: HashMap<String, Vec<Note>> = HashMap::new();
                for (group, mem_dir, note_dir) in dirs {
                    let list = md_files(&mem_dir)
                        .into_iter()
                        .map(|(name, path, m)| Memory { name, path: path.to_string_lossy().into_owned(), mtime: m })
                        .collect();
                    group_notes.insert(group.clone(), read_notes(&note_dir, Some(&group), &prev_group));
                    memories.insert(group, list);
                }
                (read_notes(&notes_dir(), None, &prev), memories, group_notes)
            })
            .await;
            notes.notes.set(next);
            notes.memories.set(memories);
            notes.group_notes.set(group_notes);
        });
    });
    notes
}

pub fn notes() -> Notes {
    use_context::<Notes>().expect("notes are provided by App")
}

const TILE_GAP: f32 = 6.0;
const MORE_WIDTH: f32 = 24.0;
const TILE_MAX: f32 = 180.0;
const AGENT_START_TIMEOUT_MS: f64 = 30_000.0;
const AGENT_READY_CHECK_MS: u64 = 250;

#[derive(Clone, PartialEq)]
enum Item {
    Note(Note, bool),
    Memories,
}

fn color(c: u32) -> Hsla {
    rgb(c).into()
}

/// The strip under terminal or ACP agent tab `id`, whose session runs in `cwd`.
/// `session_id` is `Some` for a PTY terminal and `None` for a native ACP agent tab.
pub fn strip(shell: Shell, id: u64, session_id: Option<String>, cwd: String) -> impl IntoElement {
    let state = notes();
    let width = signal(0.0_f32);
    let is_acp = session_id.is_none();
    let is_agent = move || is_acp || state.agents.with(|o| o.contains(&id));
    let group = {
        let cwd = cwd.clone();
        move || shell.settings.with(|s| group_at(s, &cwd))
    };
    let group_memories = {
        let group = group.clone();
        move || -> Vec<Memory> { group().and_then(|g| state.memories.with(|m| m.get(&g).cloned())).unwrap_or_default() }
    };
    let items = {
        let (group, group_memories, cwd_match) = (group.clone(), group_memories.clone(), cwd.clone());
        move || -> Vec<Item> {
            let handle = if let Some(sid) = session_id.as_deref() {
                hub::targets(shell)
                    .into_iter()
                    .find(|t| t.kind == TargetKind::Terminal && t.members[0].session_id.as_deref() == Some(sid))
                    .map(|t| t.handle)
            } else {
                hub::targets(shell)
                    .into_iter()
                    .find(|t| t.kind == TargetKind::Workspace && t.path.as_deref() == Some(cwd_match.as_str()))
                    .map(|t| t.handle)
            };
            let mine = |m: &[String]| {
                handle.as_ref().is_some_and(|h| m.contains(h) || m.iter().any(|x| Some(x.as_str()) == h.split('/').next()))
            };
            let mut all = state.notes.get();
            if let Some(g) = group() {
                all.extend(state.group_notes.with(|m| m.get(&g).cloned()).unwrap_or_default());
                all.sort_by(|a, b| b.mtime.total_cmp(&a.mtime));
            }
            let (hits, rest): (Vec<Note>, Vec<Note>) = all.into_iter().partition(|n| mine(&n.mentions));
            let mut out: Vec<Item> = hits.into_iter().map(|n| Item::Note(n, true)).collect();
            if !group_memories().is_empty() {
                out.push(Item::Memories);
            }
            out.extend(rest.into_iter().map(|n| Item::Note(n, false)));
            out
        }
    };
    let font = "11px system-ui".to_owned();
    // How many tiles fit the row beside the ⋯, from their widths.
    let shown = {
        let items = items.clone();
        move || -> usize {
            let room = width.get();
            let widths: Vec<f32> = items()
                .iter()
                .map(|it| match it {
                    Item::Note(n, _) => (measure_text(&font, &n.name).0 + 16.0).min(TILE_MAX),
                    Item::Memories => 24.0,
                })
                .collect();
            let total: f32 = widths.iter().enumerate().map(|(i, w)| w + if i > 0 { TILE_GAP } else { 0.0 }).sum();
            if total <= room {
                return widths.len();
            }
            let mut used = MORE_WIDTH;
            let mut k = 0;
            while k < widths.len() && used + TILE_GAP + widths[k] <= room {
                used += TILE_GAP + widths[k];
                k += 1;
            }
            k
        }
    };
    let visible = {
        let items = items.clone();
        move || is_agent() && !items().is_empty()
    };
    let row_items = items.clone();
    view()
        .h(px(24.0))
        .flex_row()
        .gap(px(TILE_GAP))
        .overflow_hidden()
        .on_layout(move |b: &Bounds<Points>| width.set(b.size.width.0))
        .app_class(move || Some(SharedString::from(if visible() { "flex" } else { "hidden" })))
        .child(dynamic(move || {
            let v = theme::current().vars;
            let (surface, fg, accent, info) = (v.bg_surface, v.fg, v.accent, v.info);
            let tile_bg = move |on: bool| if on { mix(accent, 0.18, surface) } else { surface };
            let all = row_items();
            let n = shown();
            let cwd = cwd.clone();
            let gm = group_memories.clone();
            let here = group();
            let mut tiles: Vec<AnyElement> = all
                .iter()
                .take(n)
                .map(|it| match it {
                    Item::Note(note, hit) => {
                        let (picked, hit) = (note.clone(), *hit);
                        let (cwd, here) = (cwd.clone(), here.clone());
                        text(note.name.clone())
                            .h(px(24.0))
                            .px_2()
                            .max_w(px(TILE_MAX))
                            .rounded(px(4.0))
                            .number_of_lines(1)
                            .text_size(px(11.0))
                            .line_height(px(24.0))
                            .bg(color(tile_bg(hit)))
                            .text_color(color(if note.group.is_some() { info } else { fg }))
                            .when(hit, |t| t.border_1().border_color(color(accent)))
                            .hover(move |s| s.bg(color(tile_bg(true))))
                            .on_press(move || note_menu(shell, id, &cwd, &picked, here.as_deref()))
                            .into_element()
                    }
                    Item::Memories => {
                        let gm = gm.clone();
                        let cwd = cwd.clone();
                        let count = gm().len();
                        view()
                            .w(px(24.0))
                            .h(px(24.0))
                            .rounded(px(4.0))
                            .items_center()
                            .justify_center()
                            .bg(color(surface))
                            .hover(move |s| s.bg(color(tile_bg(true))))
                            .on_press(move || memories_menu(shell, &cwd, gm()))
                            .child(text("◈").text_size(px(13.0)).text_color(color(info)))
                            .child(
                                text(count.to_string())
                                    .absolute()
                                    .top(px(1.0))
                                    .right(px(1.0))
                                    .px(px(2.0))
                                    .rounded_full()
                                    .text_size(px(8.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .bg(color(info))
                                    .text_color(color(surface)),
                            )
                            .into_element()
                    }
                })
                .collect();
            if n < all.len() {
                let hidden: Vec<Item> = all[n..].to_vec();
                let cwd = cwd.clone();
                let gm = gm.clone();
                let here = here.clone();
                tiles.push(
                    text("⋯")
                        .w(px(MORE_WIDTH))
                        .h(px(24.0))
                        .rounded(px(4.0))
                        .text_center()
                        .line_height(px(24.0))
                        .bg(color(surface))
                        .text_color(color(fg))
                        .hover(move |s| s.bg(color(tile_bg(true))))
                        .on_press(move || more_menu(shell, id, &cwd, &hidden, gm(), here.as_deref()))
                        .into_element(),
                );
            }
            tiles
        }))
}

/// A note's actions (the bubble's): inject and remove, inject, inject into
/// a new agent, open, move it between global and the group of terminal
/// `id`'s tab (`group`), remove.
fn note_actions(shell: Shell, id: u64, cwd: &str, note: &Note, group: Option<&str>) -> Vec<MenuItem> {
    let path = note.path.as_str();
    let (p1, p2, p3, p4, p5, p6) = (path.to_owned(), path.to_owned(), path.to_owned(), path.to_owned(), path.to_owned(), path.to_owned());
    let (cwd_new, cwd_open) = (cwd.to_owned(), cwd.to_owned());
    let mut items = vec![
        MenuItem::new("Inject and remove").on_select(move || {
            if inject(shell, id, &p1) {
                remove(&p1);
            }
        }),
        MenuItem::new("Inject").on_select(move || {
            inject(shell, id, &p2);
        }),
        MenuItem::new("Inject into new agent").on_select(move || inject_into_new_agent(shell, id, &cwd_new, &p3)),
        MenuItem::new("Open").on_select(move || shell.open_editable(cwd_open.clone(), p4.clone())),
    ];
    let target = match (&note.group, group) {
        (Some(_), _) => Some(("Move to global".to_owned(), notes_dir())),
        (None, Some(g)) => shell.settings.with_untracked(|s| group_notes_dir(s, g)).map(|dir| (format!("Move to group {g}"), dir)),
        (None, None) => None,
    };
    if let Some((label, dir)) = target {
        items.push(MenuItem::new(label).on_select(move || move_note(&p6, &dir)));
    }
    items.push(MenuItem::new("Remove").destructive(true).on_select(move || remove(&p5)));
    items
}

fn note_menu(shell: Shell, id: u64, cwd: &str, note: &Note, group: Option<&str>) {
    let _ = popup_menu(note_actions(shell, id, cwd, note, group));
}

fn memories_menu(shell: Shell, cwd: &str, memories: Vec<Memory>) {
    let _ = popup_menu(memory_items(shell, cwd, memories));
}

fn memory_items(shell: Shell, cwd: &str, memories: Vec<Memory>) -> Vec<MenuItem> {
    memories
        .into_iter()
        .map(|m| {
            let cwd = cwd.to_owned();
            let path = m.path;
            MenuItem::new(m.name).on_select(move || shell.open_editable(cwd.clone(), path.clone()))
        })
        .collect()
}

/// The ⋯ tile's list: a hidden note opens its actions, the memories their
/// files.
fn more_menu(shell: Shell, id: u64, cwd: &str, hidden: &[Item], memories: Vec<Memory>, group: Option<&str>) {
    let mut items = Vec::new();
    for it in hidden {
        match it {
            Item::Note(n, _) => items.push(MenuItem::submenu(n.name.clone(), note_actions(shell, id, cwd, n, group))),
            Item::Memories => items.extend(memory_items(shell, cwd, memories.clone())),
        }
    }
    let _ = popup_menu(items);
}

/// Pastes the note into terminal `id`'s prompt (or attaches it to ACP tab `id`'s composer) without submitting it.
fn inject(shell: Shell, id: u64, path: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(path) else { return false };
    if shell.agent(id).is_some() {
        let name = Path::new(path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "note".into());
        return crate::agent_tab::attach_note(id, &name, &text);
    }
    state::paste(id, text.trim_end());
    state::focus_terminal(id);
    true
}

/// Moves a note into `dir`, the global folder or a group's, never over a
/// note by that name there.
fn move_note(path: &str, dir: &Path) {
    let from = Path::new(path);
    let Some(name) = from.file_name() else { return };
    let to = dir.join(name);
    if to.exists() {
        eprintln!("rivet: note {path} not moved: {} has a note by that name", dir.display());
        return;
    }
    if let Err(e) = std::fs::create_dir_all(dir).and_then(|()| std::fs::rename(from, &to)) {
        eprintln!("rivet: note {path} not moved to {}: {e}", dir.display());
        return;
    }
    refresh();
}

fn remove(path: &str) {
    if let Err(e) = std::fs::remove_file(path) {
        eprintln!("rivet: could not remove note {path}: {e}");
        return;
    }
    refresh();
}

/// A fresh terminal here running the agent terminal `like` runs (its
/// harness through [`engine::fleet::start_command`], another CLI by name),
/// and the note pasted once the agent is up: the status names an agent and
/// the program turned bracketed paste on (the shell turns it off to run a
/// command, so it being on again means the agent's editor asked for it).
fn inject_into_new_agent(shell: Shell, like: u64, cwd: &str, path: &str) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    let text = text.trim_end().to_owned();
    if let Some(agent) = shell.agent(like) {
        let name = Path::new(path).file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "note".into());
        let spec = crate::acp::CommandSpec {
            program: agent.program,
            args: agent.args,
            label: agent.label,
            display: agent.command,
        };
        let new_id = shell.open_agent(cwd.to_owned(), spec);
        crate::agent_tab::attach_note(new_id, &name, &text);
        return;
    }
    let status = engine::terminal_status(like);
    let command = match (status.harness(), status.agent) {
        (Some(h), _) => engine::fleet::start_command(shell, h),
        (None, Some(other)) => other,
        (None, None) => engine::fleet::agent_command(shell),
    };
    let Ok(new) = shell.open_terminal(cwd.to_owned()) else { return };
    state::pty_write(new, &format!("{command}\r"));
    let started = nsh_core::time::unix_ms();
    spawn(async move {
        while nsh_core::time::unix_ms() - started <= AGENT_START_TIMEOUT_MS {
            timer(Duration::from_millis(AGENT_READY_CHECK_MS)).await;
            if engine::terminal_status(new).agent.is_some() && state::bracketed(new) {
                state::paste(new, &text);
                state::focus_terminal(new);
                return;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mentions_skip_emails_and_scoped_paths() {
        let text = "ask @Backend/k3f9 and @web, not a@b.com or node_modules/@scope/pkg; @web again";
        assert_eq!(mentions(text), ["backend/k3f9", "web"]);
    }

    #[test]
    fn signature_is_the_last_line() {
        let (body, from) = split_signature("do the thing\n\n— from @api · backend (main)\n");
        assert_eq!(body, "do the thing");
        assert_eq!(from.as_deref(), Some("@api · backend (main)"));
        assert_eq!(split_signature("no signature").1, None);
    }

    #[test]
    fn a_group_keeps_its_memories_through_a_rename_and_a_new_home() {
        let mut s: Settings = serde_json::from_str(r#"{"groups": ["a", "b"]}"#).unwrap();
        s.assign_group_ids();
        let a = memories_dir(&s, "a").unwrap();
        assert_ne!(a, memories_dir(&s, "b").unwrap());
        s.rename_group("a", "c");
        assert!(!s.assign_group_ids());
        assert_eq!(memories_dir(&s, "c").unwrap(), a);
        s.tabs.push(settings::Tab { hidden: true, home: true, group: Some("c".into()), ..settings::Tab::new("home", "/w/c home") });
        assert_eq!(memories_dir(&s, "c").unwrap(), a);
    }

    #[test]
    fn group_at_finds_pinned_tabs_and_deepest_match() {
        let s: Settings = serde_json::from_str(
            r#"{"groups":["g","h"],"tabs":[{"name":"root","path":"/w","group":"g"}],"pinned":[{"name":"sub","path":"/w/sub","group":"h"}]}"#,
        )
        .unwrap();
        assert_eq!(group_at(&s, "/w/other").as_deref(), Some("g"));
        assert_eq!(group_at(&s, "/w/sub").as_deref(), Some("h"));
        assert_eq!(group_at(&s, "/w/sub/deep").as_deref(), Some("h"));
    }
}
