//! Group memories (`groupSessionStore`'s prompt half, wired in `App`): the
//! memories live as files in the group's folder (`notes::memories_dir`),
//! and an agent session saves them because Rivet keeps the group's prompt
//! where each harness reads instructions from its worktree ([`Slot`]) in
//! every group home (the group session's instructions) and in every other
//! tab of a group (the member prompt), excluded from git. A group needs no
//! home for this: Rivet cannot start group sessions, but groups and
//! membership change here, so the prompts are rewritten when they do and
//! stale member prompts removed.

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use nsh_core::prelude::{cleanup, effect, signal, spawn, timer};

use crate::{
    git,
    hub::engine::agents::codex_home,
    import,
    notes::{self, groups_root, md_files, memories_dir},
    state::Shell,
    workspace::{group_home, group_key},
};

/// Where a harness reads an addition to its instructions from the worktree
/// it starts in.
#[derive(Clone, Copy)]
enum Slot {
    /// omp appends `.omp/APPEND_SYSTEM.md` to its system prompt on every
    /// start, resume included.
    Omp,
    /// Claude Code loads `.claude/rules/*.md` at launch beside `CLAUDE.md`,
    /// and unlike a `CLAUDE.local.md` they leave an `AGENTS.md` read.
    Claude,
    /// Codex takes `developer_instructions` from a trusted project's
    /// `.codex/config.toml`.
    Codex,
}

impl Slot {
    const ALL: [Slot; 3] = [Slot::Omp, Slot::Claude, Slot::Codex];

    /// The file, from the worktree's root.
    fn file(self) -> &'static str {
        match self {
            Slot::Omp => ".omp/APPEND_SYSTEM.md",
            Slot::Claude => ".claude/rules/rivet-group.md",
            Slot::Codex => ".codex/config.toml",
        }
    }

    /// The file's content for `prompt`. Codex's opens with the prompt's
    /// first line as a comment, so [`Slot::head`] can tell whose it is, and
    /// keeps the user's own `developer_instructions` ahead of the prompt,
    /// since the project's value replaces theirs; an edit of theirs lands
    /// at the next rewrite.
    fn render(self, prompt: &str) -> String {
        match self {
            Slot::Omp | Slot::Claude => prompt.to_owned(),
            Slot::Codex => {
                let value = match codex_user_instructions() {
                    Some(own) => format!("{own}\n\n{prompt}"),
                    None => prompt.to_owned(),
                };
                // A JSON string is a TOML basic string.
                format!("# {}\ndeveloper_instructions = {}\n", prompt.lines().next().unwrap_or_default(), serde_json::Value::from(value))
            }
        }
    }

    /// How the prompt in a file of this slot starts.
    fn head(self, content: &str) -> &str {
        match self {
            Slot::Omp | Slot::Claude => content,
            Slot::Codex => content.strip_prefix("# ").unwrap_or_default(),
        }
    }
}

/// `developer_instructions` from the user's codex config.
fn codex_user_instructions() -> Option<String> {
    let text = std::fs::read_to_string(codex_home().join("config.toml")).ok()?;
    let config: toml::Table = text.parse().ok()?;
    config.get("developer_instructions")?.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

/// A member's prompt opens with this line. Only a member prompt that carries
/// it is rewritten or deleted, so a worktree's own instructions are never
/// touched.
const MEMBER_MARK: &str = "<!-- Rivet group member prompt: rewritten by Rivet, deleted when this tab leaves the group -->";

/// How the group session's prompt opens: what a home's prompt is known by.
const SESSION_LEAD: &str = "You are a group session for the Rivet workspace group";

fn is_member_prompt(head: &str) -> bool {
    head.starts_with(MEMBER_MARK) || head.starts_with(import::OLD_MEMBER_MARK)
}

fn is_home_prompt(head: &str) -> bool {
    head.starts_with(SESSION_LEAD) || import::OLD_SESSION_LEADS.iter().any(|lead| head.starts_with(lead))
}

struct Member {
    group: String,
    /// The group's home, when it has one.
    home: Option<String>,
    path: String,
    dir: PathBuf,
}

#[derive(Default)]
struct SyncState {
    ran: u64,
    /// Last written memories snapshot per group.
    memories: HashMap<String, Vec<(String, String)>>,
    /// Last written home path per group.
    homes: HashMap<String, String>,
    /// Last written `(group, home)` per member worktree path.
    members: HashMap<String, (String, Option<String>)>,
    /// Non-member paths already cleared since startup or leaving a group.
    cleared: HashSet<String>,
}

/// One writer at a time, in the order the changes came (`memberSync`'s
/// chain): tracks the generation and what was last written so a stale run
/// leaves newer state alone and memory edits only rewrite affected groups.
static WRITES: Mutex<Option<SyncState>> = Mutex::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);

const WATCH_TICK: Duration = Duration::from_millis(500);
const FALLBACK_POLL: Duration = Duration::from_secs(3);

/// Each memory's name and body, newest edit first (`readMemories`).
fn read_memories(dir: &Path) -> (String, Vec<(String, String)>) {
    let memories = md_files(dir)
        .into_iter()
        .map(|(name, path, _)| (name, std::fs::read_to_string(path).unwrap_or_default()))
        .collect();
    (dir.to_string_lossy().into_owned(), memories)
}

/// Shared by the home's prompt and every member's (`groupMemoriesSection`).
/// The memories are a snapshot from the last time the prompt was written;
/// several sessions share the folder, so it is the authority.
fn memories_section(dir: &str, memories: &[(String, String)]) -> String {
    let snapshot = if memories.is_empty() {
        "It was empty when this prompt was written.".to_owned()
    } else {
        let list: Vec<String> = memories.iter().map(|(n, b)| format!("## {n}\n{}", b.trim())).collect();
        format!("A snapshot of it, which may be behind the folder:\n\n{}", list.join("\n\n"))
    };
    [
        "# Group memories".to_owned(),
        format!("{dir} is this group's memory. It outlives your session, every session of this group is given it, and it is deleted when the group is. Facts about this group go there, not in any global or per-repo memory."),
        "Save a memory when you learn something a later session of this group would need: a decision and why, a convention, which member owns what, the state of the sync, anything the user asks you to remember. Each memory is its own file in that folder: the file name is a short title the user sees on a tile in Rivet (a few words, ending in .md, no slashes), and the body is the memory, a few lines at most. Create the folder if it does not exist. Update a memory by editing its file, forget one by deleting it. Other sessions write there too: list the folder and read a file before relying on it, and never overwrite a file another session wrote without reading it first.".to_owned(),
        snapshot,
    ]
    .join("\n\n")
}

/// The group session's instructions. Names the home
/// path rather than leaning on the group name alone: a rename moves the
/// tab's group, and the path is how it finds itself. Membership is
/// described by rule, not listed, since it changes without this file being
/// rewritten.
fn session_prompt(group: &str, path: &str, branch: &str, repo: &str, dir: &str, memories: &[(String, String)], files: &str) -> String {
    let lead = [
        format!("{SESSION_LEAD} \"{group}\". Your worktree is {path}, on the group branch {branch} of the repo {repo}. Other sessions of this group may be running in the same worktree."),
        format!("The group's other workspace tabs are worktrees for slices of the same work. Membership changes, so read it fresh with the Rivet MCP tool getWorkspaceTabs: your group is the one whose tab with groupHome true has the path {path}, and every other tab in that group is a member. Each member lists its mainRepoPath, branch, ahead/behind, dirty state and terminals."),
        "A group can span repos, and its members are of two kinds, which you tell apart by mainRepoPath:".to_owned(),
        format!("Branch members have mainRepoPath {repo}, the same repo as you. You write the shared code on the group branch and keep their branches in sync with it: merge the group branch into branch members that fall behind, and bring a branch member's work into the group branch when the user asks, resolving conflicts yourself."),
        "Outside members have any other mainRepoPath. There is no shared branch with them: never merge, rebase or cherry-pick between repos. Coordinate them instead: follow their status through getWorkspaceTabs, edit files in an outside member's worktree path when the user asks, and talk to their terminals with sendToTerminals. The contracts shared between the repos (API types, request and response shapes, error codes) are yours to keep consistent: a change on one side of one is not done until the other side matches.".to_owned(),
        "Shape the group with Rivet's tools: createWorktrees with that group adds tabs, setTabGroup moves tabs in or out, closeTabs closes tabs (their worktrees stay on disk).".to_owned(),
        format!("A member whose terminal is working or agent has another session in it: ask before committing, merging or checking out there, and before sending its terminal anything. Never push unless the user asks. Never commit {files}."),
    ]
    .join(" ");
    [lead, memories_section(dir, memories)].join("\n\n")
}

/// A member is not the group session: it gets the memories, and is told the
/// group branch and the syncing belong to the home, when the group has one.
fn member_prompt(group: &str, path: &str, home: Option<&str>, dir: &str, memories: &[(String, String)], files: &str) -> String {
    let role = match home {
        Some(home) => format!("The group's session runs in its home worktree {home}; the group branch, merging between members and keeping them in sync are its job, not yours, unless the user asks."),
        None => "Its other workspace tabs are the other slices.".to_owned(),
    };
    [
        MEMBER_MARK.to_owned(),
        format!("You are working in a member of the Rivet workspace group \"{group}\": your worktree {path} is one slice of the group's work. {role} Never commit {files}."),
        memories_section(dir, memories),
    ]
    .join("\n\n")
}

/// Whether `slot` takes the group's prompt in worktree `path`: not when the
/// worktree tracks that file, or has one `ours` does not know for Rivet's.
fn check_slot(path: &str, slot: Slot, ours: fn(&str) -> bool) -> Result<(), String> {
    let file = slot.file();
    if !git::git(&["ls-files", "--", file], path)?.trim().is_empty() {
        return Err(format!("{path} tracks its own {file}; the group's would overwrite it"));
    }
    if std::fs::read_to_string(format!("{path}/{file}")).is_ok_and(|c| !ours(slot.head(&c))) {
        return Err(format!("{path} has its own {file}; not replacing it with the group's"));
    }
    Ok(())
}

/// The repo's `info/exclude`, which every worktree of it shares.
fn exclude_file(path: &str) -> Result<String, String> {
    let raw = git::git(&["rev-parse", "--git-path", "info/exclude"], path)?;
    let raw = raw.trim();
    Ok(if raw.starts_with('/') { raw.to_owned() } else { format!("{path}/{raw}") })
}

/// Writes the prompt into `slot`, excluded from git (`writeOmpPrompt`).
/// The pattern hides the file in every worktree of the repo, so it is
/// dropped again once no worktree holds a prompt of Rivet's there
/// ([`release_exclude`]).
fn write_prompt(path: &str, slot: Slot, prompt: &str) -> Result<(), String> {
    let exclude = exclude_file(path)?;
    let current = std::fs::read_to_string(&exclude).unwrap_or_default();
    let pattern = format!("/{}", slot.file());
    if !current.lines().any(|l| l == pattern) {
        if let Some(dir) = Path::new(&exclude).parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let sep = if !current.is_empty() && !current.ends_with('\n') { "\n" } else { "" };
        std::fs::write(&exclude, format!("{current}{sep}{pattern}\n")).map_err(|e| e.to_string())?;
    }
    let target = Path::new(path).join(slot.file());
    if let Some(dir) = target.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    std::fs::write(target, slot.render(prompt)).map_err(|e| e.to_string())
}

/// The prompt `build` makes, given the files it lands in, in every slot
/// that takes it; each slot's failure stands alone.
fn write_prompts(path: &str, ours: fn(&str) -> bool, build: impl Fn(&str) -> String) -> Result<(), String> {
    let mut errors = Vec::new();
    let slots: Vec<Slot> = Slot::ALL.into_iter().filter(|s| check_slot(path, *s, ours).map_err(|e| errors.push(e)).is_ok()).collect();
    if !slots.is_empty() {
        let prompt = build(&slots.iter().map(|s| s.file()).collect::<Vec<_>>().join(", "));
        errors.extend(slots.into_iter().filter_map(|slot| write_prompt(path, slot, &prompt).err()));
    }
    if errors.is_empty() { Ok(()) } else { Err(errors.join("; ")) }
}

/// Drops `slot`'s exclude pattern once no worktree of `path`'s repo holds a
/// prompt of Rivet's there, so a file of the user's own by that name shows
/// in git again.
fn release_exclude(path: &str, slot: Slot) {
    let Ok(worktrees) = git::git(&["worktree", "list", "--porcelain"], path) else { return };
    let held = worktrees.lines().filter_map(|l| l.strip_prefix("worktree ")).any(|w| {
        std::fs::read_to_string(Path::new(w).join(slot.file())).is_ok_and(|c| {
            let head = slot.head(&c);
            is_home_prompt(head) || is_member_prompt(head)
        })
    });
    let Ok(exclude) = exclude_file(path) else { return };
    let Ok(current) = std::fs::read_to_string(&exclude) else { return };
    let pattern = format!("/{}", slot.file());
    if held || !current.lines().any(|l| l == pattern) {
        return;
    }
    let kept: String = current.lines().filter(|l| *l != pattern).map(|l| format!("{l}\n")).collect();
    let _ = std::fs::write(&exclude, kept);
}

/// Deletes each slot's prompt that `ours` knows, the directories that
/// leaves empty, and the exclude no worktree needs anymore
/// (`removeOmpPrompt`).
fn remove_prompts(path: &str, ours: fn(&str) -> bool) {
    for slot in Slot::ALL {
        let target = Path::new(path).join(slot.file());
        if !std::fs::read_to_string(&target).is_ok_and(|c| ours(slot.head(&c))) {
            continue;
        }
        let _ = std::fs::remove_file(&target);
        let mut dir = target.parent();
        while let Some(d) = dir.filter(|d| *d != Path::new(path)) {
            if std::fs::remove_dir(d).is_err() {
                break;
            }
            dir = d.parent();
        }
        release_exclude(path, slot);
    }
}

/// The home's instructions with a fresh memories snapshot (`refreshGroupHome`).
/// A member prompt there is the tab's from before it became the home.
fn refresh_home(group: &str, path: &str, dir: &str, memories: &[(String, String)]) -> Result<(), String> {
    let branch = git::current_branch(path)?;
    let repo = git::worktree_context(path)?.main_repo_path;
    write_prompts(path, |h| is_home_prompt(h) || is_member_prompt(h), |files| session_prompt(group, path, &branch, &repo, dir, memories, files))
}

/// Writes the group session's prompt for a newly created home worktree,
/// reading its current memories from `dir` so instructions are on disk before
/// the home's first terminal starts.
pub(crate) fn write_home_prompt(group: &str, path: &str, dir: &Path) -> Result<(), String> {
    let (dir_str, memories) = read_memories(dir);
    refresh_home(group, path, &dir_str, &memories)
}

fn write_member(m: &Member, dir: &str, memories: &[(String, String)]) -> Result<(), String> {
    write_prompts(&m.path, is_member_prompt, |files| member_prompt(&m.group, &m.path, m.home.as_deref(), dir, memories, files))
}

fn clear_member(path: &str) {
    remove_prompts(path, is_member_prompt);
}

/// Deletes the group session's prompt from the home of a removed group, so
/// an agent there no longer takes itself for one.
pub fn clear_home(path: &str) {
    remove_prompts(path, is_home_prompt);
}

fn is_memory_path(root: &Path, path: &Path) -> bool {
    let rel = path.strip_prefix(root).unwrap_or(path);
    !rel.components().any(|c| c.as_os_str() == "notes")
}

/// Watches `root` (`groups/`) for edits outside `notes/`, raising `changed`
/// so group prompt snapshots and the notes strip pick up memory changes.
fn watch_memories(root: &Path, changed: Arc<AtomicBool>) -> Option<notify::RecommendedWatcher> {
    use notify::Watcher;
    std::fs::create_dir_all(root).ok()?;
    let canonical = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let Ok(event) = event else { return };
        let relevant = event.need_rescan()
            || (!event.kind.is_access()
                && (event.paths.is_empty() || event.paths.iter().any(|p| is_memory_path(&canonical, p))));
        if relevant {
            changed.store(true, Ordering::Relaxed);
        }
    })
    .ok()?;
    watcher.watch(root, notify::RecursiveMode::Recursive).ok()?;
    Some(watcher)
}

fn sync_groups(state: &mut SyncState, generation: u64, homes: &[(String, String, PathBuf)], members: &[Member], others: &[String]) {
    if generation < state.ran {
        return;
    }
    state.ran = generation;

    let mut current: HashMap<String, (String, Vec<(String, String)>)> = HashMap::new();
    for (group, _, dir) in homes {
        current.entry(group.clone()).or_insert_with(|| read_memories(dir));
    }
    for m in members {
        current.entry(m.group.clone()).or_insert_with(|| read_memories(&m.dir));
    }

    let mem_changed = |group: &str| {
        current.get(group).is_some_and(|(_, mems)| state.memories.get(group) != Some(mems))
    };

    for (group, path, _) in homes {
        if state.homes.get(group).map(String::as_str) != Some(path.as_str()) || mem_changed(group) {
            let (dir, memories) = &current[group];
            if let Err(e) = refresh_home(group, path, dir, memories) {
                eprintln!("rivet: group home {path}: instructions not written: {e}");
            }
            state.homes.insert(group.clone(), path.clone());
        }
    }
    let home_groups: HashSet<&str> = homes.iter().map(|(g, ..)| g.as_str()).collect();
    state.homes.retain(|g, _| home_groups.contains(g.as_str()));

    for m in members {
        let key = (m.group.clone(), m.home.clone());
        if state.members.get(&m.path) != Some(&key) || mem_changed(&m.group) {
            let (dir, memories) = &current[&m.group];
            if let Err(e) = write_member(m, dir, memories) {
                eprintln!("rivet: group member {}: memories prompt not written: {e}", m.path);
            }
            state.members.insert(m.path.clone(), key);
            state.cleared.remove(&m.path);
        }
    }
    let member_paths: HashSet<&str> = members.iter().map(|m| m.path.as_str()).collect();
    state.members.retain(|p, _| member_paths.contains(p.as_str()));

    state.memories = current.into_iter().map(|(g, (_, mems))| (g, mems)).collect();

    for p in others {
        if state.cleared.insert(p.clone()) {
            clear_member(p);
        }
    }
    let other_set: HashSet<&str> = others.iter().map(String::as_str).collect();
    state.cleared.retain(|p| other_set.contains(p.as_str()));
}

/// Keeps every group home's and member's prompt current: reruns on load, a
/// new home, a rename, a membership change (pinned tabs included), and any
/// change to a group's memory files on disk.
pub fn provide(shell: Shell) {
    let memory_tick = signal(0_u32);
    let watch_task = spawn(async move {
        let changed = Arc::new(AtomicBool::new(false));
        let mut watcher: Option<notify::RecommendedWatcher> = None;
        let mut looked: Option<Instant> = None;
        loop {
            let has_groups = shell.settings.with_untracked(|s| !s.groups.is_empty());
            if has_groups {
                if watcher.is_none() {
                    let (root, flag) = (groups_root(), changed.clone());
                    watcher = git::off_thread(move || watch_memories(&root, flag)).await;
                }
                let touched = changed.swap(false, Ordering::Relaxed);
                let poll = watcher.is_none() && looked.is_none_or(|t| t.elapsed() >= FALLBACK_POLL);
                if touched || poll {
                    looked = Some(Instant::now());
                    memory_tick.update(|n| *n += 1);
                    notes::refresh();
                }
            } else if watcher.is_some() {
                watcher = None;
                changed.store(false, Ordering::Relaxed);
            }
            timer(WATCH_TICK).await;
        }
    });
    cleanup(move || watch_task.cancel());

    let last = Rc::new(RefCell::new((None::<String>, None::<String>, Vec::<String>::new(), 0_u32)));
    effect(move || {
        let s = shell.settings.get();
        let tick = memory_tick.get();
        let homes: Vec<(String, String, PathBuf)> = s
            .groups
            .iter()
            .filter_map(|g| group_home(&s, g).and_then(|t| Some((g.clone(), t.path.clone(), memories_dir(&s, g)?))))
            .collect();
        let members: Vec<Member> = s
            .tabs
            .iter()
            .chain(&s.pinned)
            .filter(|t| !t.home)
            .filter_map(|t| {
                let group = group_key(t, &s.groups)?;
                let home = homes.iter().find(|(g, ..)| g == group).map(|h| h.1.clone());
                Some(Member { group: group.to_owned(), home, path: t.path.clone(), dir: memories_dir(&s, group)? })
            })
            .collect();
        let home_key = homes.iter().map(|(g, p, _)| format!("{g}\0{p}")).collect::<Vec<_>>().join("\n");
        let member_key = members.iter().map(|m| format!("{}\0{}\0{}", m.group, m.home.as_deref().unwrap_or_default(), m.path)).collect::<Vec<_>>().join("\n");
        let mut last = last.borrow_mut();
        let homes_changed = last.0.as_deref() != Some(&home_key);
        let members_changed = last.1.as_deref() != Some(&member_key);
        let tick_changed = last.3 != tick;
        if !homes_changed && !members_changed && (!tick_changed || (homes.is_empty() && members.is_empty())) {
            last.3 = tick;
            return;
        }
        // Paths that must not carry a member prompt: every other tab, and
        // every member that stopped being one.
        let member_paths: Vec<String> = members.iter().map(|m| m.path.clone()).collect();
        let mut others: Vec<String> = last.2.clone();
        others.extend(s.tabs.iter().chain(&s.pinned).map(|t| t.path.clone()));
        others.sort();
        others.dedup();
        others.retain(|p| !member_paths.contains(p));
        last.2 = member_paths;
        if homes_changed {
            last.0 = Some(home_key);
        }
        if members_changed {
            last.1 = Some(member_key);
        }
        last.3 = tick;
        let generation = GENERATION.fetch_add(1, Ordering::SeqCst) + 1;
        spawn(async move {
            git::off_thread(move || {
                let mut guard = WRITES.lock().unwrap_or_else(|e| e.into_inner());
                let state = guard.get_or_insert_with(SyncState::default);
                sync_groups(state, generation, &homes, &members, &others);
            })
            .await;
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_slot_knows_its_own_prompts_back() {
        let member = member_prompt("g", "/w", None, "/m", &[("a.md".into(), "say \"hi\"\n".into())], ".omp/APPEND_SYSTEM.md");
        let home = session_prompt("g", "/w", "b", "/r", "/m", &[], ".omp/APPEND_SYSTEM.md");
        for slot in Slot::ALL {
            assert!(is_member_prompt(slot.head(&slot.render(&member))), "{}", slot.file());
            assert!(is_home_prompt(slot.head(&slot.render(&home))), "{}", slot.file());
            assert!(!is_member_prompt(slot.head("model = \"o3\"\n")), "{}", slot.file());
        }
    }

    #[test]
    fn memory_path_filter_skips_group_notes_only() {
        let root = Path::new("/tmp/notes/Rivet/groups");
        assert!(is_memory_path(root, &root.join("group-1/memories/decision.md")));
        assert!(is_memory_path(root, &root.join("group-1/memories")));
        assert!(!is_memory_path(root, &root.join("group-1/notes/handoff.md")));
    }

    #[test]
    fn sync_rewrites_member_prompts_when_memories_change_and_clears_on_leave() {
        let base = std::env::temp_dir().join(format!("rivet-group-mem-sync-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let mem_dir = base.join("memories");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&mem_dir).unwrap();
        let repo_str = repo.to_string_lossy().into_owned();
        git::git(&["init", "-q"], &repo_str).unwrap();

        let member = Member { group: "g".into(), home: None, path: repo_str.clone(), dir: mem_dir.clone() };
        let mut state = SyncState::default();

        sync_groups(&mut state, 1, &[], std::slice::from_ref(&member), &[]);
        let omp = repo.join(Slot::Omp.file());
        assert!(std::fs::read_to_string(&omp).unwrap().contains("It was empty when this prompt was written."));

        std::fs::write(mem_dir.join("API contract.md"), "Use v2 endpoint.\n").unwrap();
        sync_groups(&mut state, 2, &[], std::slice::from_ref(&member), &[]);
        let body = std::fs::read_to_string(&omp).unwrap();
        assert!(body.contains("## API contract\nUse v2 endpoint."));

        std::fs::write(mem_dir.join("API contract.md"), "Use v3 endpoint.\n").unwrap();
        sync_groups(&mut state, 3, &[], std::slice::from_ref(&member), &[]);
        assert!(std::fs::read_to_string(&omp).unwrap().contains("Use v3 endpoint."));

        // Stale generation is ignored.
        std::fs::write(mem_dir.join("API contract.md"), "Stale.\n").unwrap();
        sync_groups(&mut state, 2, &[], std::slice::from_ref(&member), &[]);
        assert!(std::fs::read_to_string(&omp).unwrap().contains("Use v3 endpoint."));

        // Leaving the group clears member prompts.
        sync_groups(&mut state, 4, &[], &[], std::slice::from_ref(&repo_str));
        assert!(!omp.exists());

        let _ = std::fs::remove_dir_all(&base);
    }
}
