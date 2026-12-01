//! The `saveNote` and `tack` tools: `saveNote` writes a rivet note (a `.md`
//! in [`notes::notes_dir`] or, with `scope` "group", in the caller's group's
//! notes folder), signs it with the caller's handle and repo, and nudges the
//! notes strip to re-read it. `tack` always creates both a workspace tab
//! (branch + worktree + tab) and a rivet note targeted at that new tab.

use std::path::PathBuf;

use serde_json::{Value, json};

use super::{Caller, ToolResult};
use crate::{
    git,
    hub::{
        self, TargetKind,
        engine::{
            self,
            script::{add_workspace_tabs, cut_branches},
        },
    },
    notes,
    state::Shell,
};
/// The file name for a note name: one path segment, always
/// `.md`. A name that already exists is replaced, which is how a note is
/// edited.
fn note_file_name(name: &str) -> Option<String> {
    let base = name.len().checked_sub(3).and_then(|i| name.get(i..)).filter(|ext| ext.eq_ignore_ascii_case(".md")).map_or(name, |_| &name[..name.len() - 3]);
    let spaced: String = base.chars().map(|c| if matches!(c, '/' | '\\' | ':') || c < ' ' { ' ' } else { c }).collect();
    let collapsed = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    let base: String = collapsed.trim_start_matches('.').chars().take(80).collect();
    let base = base.trim();
    (!base.is_empty()).then(|| format!("{base}.md"))
}

/// Re-signing an edited note replaces its old signature rather than
/// stacking a second one.
fn sign_note(text: &str, from: Option<&str>) -> String {
    let (body, _) = notes::split_signature(text.trim_end());
    match from {
        Some(from) => format!("{}\n\n— from {from}\n", body.trim_end()),
        None => format!("{}\n", body.trim_end()),
    }
}

/// Prepends `@handle` when the note body does not already mention that
/// workspace or one of its terminals, so the strip highlights it there.
fn ensure_mention(text: &str, handle: &str) -> String {
    let (body, _) = notes::split_signature(text.trim_end());
    let prefix = format!("{handle}/");
    if notes::mentions(body).iter().any(|m| m == handle || m.starts_with(&prefix)) {
        return text.to_owned();
    }
    format!("@{handle}\n\n{}", text.trim_start())
}

fn validate_scope(scope: Option<&str>) -> Result<Option<&str>, String> {
    match scope.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some("global") => Ok(Some("global")),
        Some("group") => Ok(Some("group")),
        Some(other) => Err(format!("scope is \"global\" or \"group\", not \"{other}\".")),
    }
}

fn trim_slash(s: &str) -> &str {
    let t = s.trim().trim_end_matches('/');
    if t.is_empty() && s.trim().starts_with('/') { "/" } else { t }
}

/// The terminal the caller runs in: its agent session id
/// when it sent one, else the one agent terminal at or above its cwd, the
/// streaming one when several are.
fn caller_terminal(shell: Shell, args: &Value) -> Option<String> {
    let terms = shell.terms.get_untracked();
    let claimed = args.get("sessionId").and_then(Value::as_str).map(str::trim).unwrap_or("");
    if !claimed.is_empty() {
        if let Some(t) = terms.iter().find(|t| engine::terminal_status(t.id).agent_session_id.as_deref() == Some(claimed)) {
            return Some(t.session_id.clone());
        }
    }
    let cwd = trim_slash(args.get("cwd").and_then(Value::as_str).unwrap_or(""));
    let agents: Vec<(&crate::state::Term, engine::TermStatus)> = terms
        .iter()
        .map(|t| (t, engine::terminal_status(t.id)))
        .filter(|(_, s)| s.agent_pid.is_some())
        .collect();
    let here: Vec<&(&crate::state::Term, engine::TermStatus)> = agents
        .iter()
        .filter(|(t, _)| {
            let tcwd = trim_slash(&t.cwd);
            !cwd.is_empty() && !tcwd.is_empty() && (cwd == tcwd || cwd.starts_with(&format!("{tcwd}/")))
        })
        .collect();
    let streaming = |v: &[&(&crate::state::Term, engine::TermStatus)]| -> Vec<String> {
        v.iter().filter(|(_, s)| s.status == "agent").map(|(t, _)| t.session_id.clone()).collect()
    };
    if here.len() == 1 {
        return Some(here[0].0.session_id.clone());
    }
    let s = streaming(&here);
    if s.len() == 1 {
        return s.into_iter().next();
    }
    if here.is_empty() {
        let all: Vec<&(&crate::state::Term, engine::TermStatus)> = agents.iter().collect();
        let s = streaming(&all);
        if s.len() == 1 {
            return s.into_iter().next();
        }
    }
    None
}

/// `@handle · repo (branch)`, whatever of it can be found.
async fn note_signature(shell: Shell, term: Option<&str>, cwd: Option<String>) -> Option<String> {
    let handle = term.and_then(|id| {
        hub::targets(shell)
            .into_iter()
            .find(|t| t.kind == TargetKind::Terminal && t.members[0].session_id.as_deref() == Some(id))
            .map(|t| t.handle)
    });
    let (repo, branch) = match cwd {
        Some(cwd) => git::off_thread(move || (git::repo_name(&cwd), git::current_branch(&cwd).unwrap_or_default())).await,
        None => (None, String::new()),
    };
    let place = repo.map(|r| if branch.is_empty() { r } else { format!("{r} ({branch})") });
    let parts: Vec<String> = [handle.map(|h| format!("@{h}")), place].into_iter().flatten().collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// The folder a note goes in, and its group when that is a group's:
/// `scope` "group" is the caller's group, "global" the shared folder. Left
/// out, a note the caller's group already has by that name is edited in
/// place; anything else is global.
fn note_folder(scope: Option<&str>, group: Option<(String, PathBuf)>, global: PathBuf, file_name: &str) -> Result<(PathBuf, Option<String>), String> {
    match (validate_scope(scope)?, group) {
        (Some("group"), Some((g, dir))) => Ok((dir, Some(g))),
        (Some("group"), None) => Err("scope \"group\" needs your terminal to be in a tab of a Rivet group, and it is in none. Save it without scope.".into()),
        (Some("global"), _) => Ok((global, None)),
        (None, Some((g, dir))) if dir.join(file_name).is_file() => Ok((dir, Some(g))),
        (None, _) => Ok((global, None)),
        (Some(_), _) => unreachable!("validate_scope only allows global or group"),
    }
}

/// Picks the workspace group a `tack` tab joins: an explicit `group` wins,
/// else `scope` "group" inherits the caller's group so the note shows in
/// the new tab.
fn resolve_tack_group(group: Option<String>, scope: Option<&str>, caller_group: Option<String>) -> Result<Option<String>, String> {
    let scope = validate_scope(scope)?;
    let effective = group.or_else(|| if scope == Some("group") { caller_group } else { None });
    if scope == Some("group") && effective.is_none() {
        return Err("scope \"group\" needs either a group parameter or your terminal to be in a tab of a Rivet group.".into());
    }
    Ok(effective)
}

struct SavedNote {
    file_name: String,
    path: PathBuf,
    saved_in: Option<String>,
    from: Option<String>,
    known: Vec<String>,
    unknown: Vec<String>,
}

async fn write_note(
    shell: Shell,
    file_name: String,
    text: String,
    given_cwd: String,
    term: Option<String>,
    term_cwd: Option<String>,
    scope: Option<&str>,
    group: Option<(String, PathBuf)>,
) -> Result<SavedNote, String> {
    let (dir, saved_in) = note_folder(scope, group, notes::notes_dir(), &file_name)?;
    let from = note_signature(shell, term.as_deref(), if given_cwd.is_empty() { term_cwd } else { Some(given_cwd) }).await;
    let signed = sign_note(&text, from.as_deref());
    let path = dir.join(&file_name);
    let written = {
        let path = path.clone();
        git::off_thread(move || {
            std::fs::create_dir_all(path.parent().expect("a note has a folder")).map_err(|e| e.to_string())?;
            std::fs::write(&path, signed).map_err(|e| e.to_string())
        })
        .await
    };
    if let Err(e) = written {
        return Err(format!("Could not save {file_name}: {e}"));
    }
    notes::refresh();
    // Mentions resolve when a strip renders, so one that matches nothing open today is kept, just reported.
    let live: Vec<String> = hub::targets(shell).into_iter().filter(|t| t.kind != TargetKind::Group).map(|t| t.handle).collect();
    let mentions = notes::mentions(notes::split_signature(&text).0);
    let known: Vec<String> = mentions.iter().filter(|m| live.contains(m)).map(|m| format!("@{m}")).collect();
    let unknown: Vec<String> = mentions.iter().filter(|m| !live.contains(m)).map(|m| format!("@{m}")).collect();
    Ok(SavedNote { file_name, path, saved_in, from, known, unknown })
}

pub async fn call(shell: Shell, caller: Caller, name: &str, args: &Value) -> Option<ToolResult> {
    match name {
        "saveNote" => Some(save_note(shell, caller, args).await),
        "tack" => Some(tack(shell, caller, args).await),
        "listNotes" => Some(list_notes(shell, caller, args).await),
        "readNote" => Some(read_note(shell, caller, args).await),
        "listGroupMemories" => Some(list_group_memories(shell, caller, args).await),
        "saveGroupMemory" => Some(save_group_memory(shell, caller, args).await),
        _ => None,
    }
}

/// Resolves the effective cwd for a tool call: explicit `cwd` arg, else the
/// calling ACP agent tab's workspace directory (if any).
fn caller_cwd(shell: Shell, caller: Caller, args: &Value) -> String {
    let given = trim_slash(args.get("cwd").and_then(Value::as_str).unwrap_or(""));
    if !given.is_empty() {
        return given.to_owned();
    }
    caller
        .agent_tab_id
        .and_then(|id| shell.agent(id))
        .map(|a| trim_slash(&a.cwd).to_owned())
        .unwrap_or_default()
}

/// Resolves a group name from explicit `group` arg, else from caller cwd / ACP tab.
fn resolve_group(shell: Shell, caller: Caller, args: &Value, fallback_cwd: &str) -> Option<String> {
    let explicit = args.get("group").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    if let Some(g) = explicit {
        return Some(g.to_owned());
    }
    let cwd = if !fallback_cwd.is_empty() {
        fallback_cwd.to_owned()
    } else {
        caller_cwd(shell, caller, args)
    };
    if cwd.is_empty() {
        return None;
    }
    shell.settings.with_untracked(|s| notes::group_at(s, &cwd))
}

async fn save_note(shell: Shell, caller: Caller, args: &Value) -> ToolResult {
    let Some(file_name) = args.get("name").and_then(Value::as_str).and_then(note_file_name) else {
        return Err("name is required.".into());
    };
    let text = match args.get("text").and_then(Value::as_str) {
        Some(t) if !t.trim().is_empty() => t.to_owned(),
        _ => return Err("text is required.".into()),
    };
    let agent_tab = caller.agent_tab_id.and_then(|id| shell.agent(id));
    let term = if agent_tab.is_some() { None } else { caller_terminal(shell, args) };
    let given = caller_cwd(shell, caller, args);
    let term_cwd = agent_tab
        .as_ref()
        .map(|a| a.cwd.clone())
        .or_else(|| term.as_ref().and_then(|id| shell.terms.get_untracked().into_iter().find(|t| &t.session_id == id).map(|t| t.cwd)));
    // The strip picks a tab's group from its cwd, so that one decides here too.
    let group = shell.settings.with_untracked(|s| {
        let g = notes::group_at(s, term_cwd.as_deref().unwrap_or(&given))?;
        let dir = notes::group_notes_dir(s, &g)?;
        Some((g, dir))
    });
    let group_name = group.as_ref().map(|(g, _)| g.clone());
    let saved = write_note(shell, file_name, text, given, term, term_cwd, args.get("scope").and_then(Value::as_str), group).await?;
    let scope = match (&saved.saved_in, &group_name) {
        (Some(g), _) => format!("for the terminals of group {g}"),
        (None, Some(g)) => format!("for every terminal (scope \"group\" keeps it to group {g})"),
        (None, None) => "for every terminal".to_owned(),
    };
    let mut out = format!(
        "Saved rivet note {} {scope} ({}), {}.",
        saved.file_name,
        saved.path.display(),
        match &saved.from {
            Some(f) => format!("signed \"— from {f}\""),
            None => "unsigned: pass your cwd so Rivet can tell where it came from".into(),
        }
    );
    if !saved.known.is_empty() {
        out.push_str(&format!(" Highlighted for {}.", saved.known.join(", ")));
    }
    if !saved.unknown.is_empty() {
        out.push_str(&format!(" No open terminal or workspace answers to {}; getWorkspaceTabs lists the handles.", saved.unknown.join(", ")));
    }
    Ok(out)
}

async fn list_notes(shell: Shell, caller: Caller, args: &Value) -> ToolResult {
    let scope = args.get("scope").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    if let Some(s) = scope {
        if !matches!(s, "all" | "global" | "group") {
            return Err(format!("Unknown scope {s:?}; expected \"all\", \"global\" or \"group\"."));
        }
    }
    let group = resolve_group(shell, caller, args, "");
    let group_dir = group.as_ref().and_then(|g| shell.settings.with_untracked(|s| notes::group_notes_dir(s, g)));
    if scope == Some("group") && group_dir.is_none() {
        return Err("scope \"group\" needs your workspace to be in a Rivet group (or pass group).".into());
    }
    let include_global = scope != Some("group");
    let include_group = scope != Some("global");
    let global_dir = notes::notes_dir();
    let group_name = group.clone();
    let items = git::off_thread(move || {
        let mut rows: Vec<(f64, Value)> = Vec::new();
        if include_global {
            for (name, path, mtime) in notes::md_files(&global_dir) {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                let mentions = notes::mentions(notes::split_signature(&text).0);
                rows.push((
                    mtime,
                    json!({
                        "name": name,
                        "scope": "global",
                        "group": Value::Null,
                        "path": path.to_string_lossy(),
                        "mentions": mentions,
                    }),
                ));
            }
        }
        if include_group {
            if let (Some(g), Some(dir)) = (group_name, group_dir) {
                for (name, path, mtime) in notes::md_files(&dir) {
                    let text = std::fs::read_to_string(&path).unwrap_or_default();
                    let mentions = notes::mentions(notes::split_signature(&text).0);
                    rows.push((
                        mtime,
                        json!({
                            "name": name,
                            "scope": "group",
                            "group": g,
                            "path": path.to_string_lossy(),
                            "mentions": mentions,
                        }),
                    ));
                }
            }
        }
        rows.sort_by(|a, b| b.0.total_cmp(&a.0));
        rows.into_iter().map(|(_, v)| v).collect::<Vec<_>>()
    })
    .await;
    Ok(json!({ "group": group, "notes": items }).to_string())
}

async fn read_note(shell: Shell, caller: Caller, args: &Value) -> ToolResult {
    let Some(file_name) = args.get("name").and_then(Value::as_str).and_then(note_file_name) else {
        return Err("name is required.".into());
    };
    let scope = validate_scope(args.get("scope").and_then(Value::as_str))?;
    let group = resolve_group(shell, caller, args, "");
    let group_dir = group.as_ref().and_then(|g| shell.settings.with_untracked(|s| notes::group_notes_dir(s, g)));
    let global_path = notes::notes_dir().join(&file_name);
    let group_path = group_dir.map(|d| d.join(&file_name));

    let chosen = match scope {
        Some("group") => {
            let Some(p) = group_path else {
                return Err("scope \"group\" needs your workspace to be in a Rivet group (or pass group).".into());
            };
            (p, "group", group)
        }
        Some("global") => (global_path, "global", None),
        None => {
            if let Some(p) = group_path.filter(|p| p.is_file()) {
                (p, "group", group)
            } else {
                (global_path, "global", None)
            }
        }
        Some(_) => unreachable!(),
    };
    let (path, resolved_scope, resolved_group) = chosen;
    let read_path = path.clone();
    let text = git::off_thread(move || std::fs::read_to_string(&read_path).map_err(|e| e.to_string())).await.map_err(|_| {
        format!("Note {file_name} not found in {resolved_scope} notes.")
    })?;
    Ok(json!({
        "name": file_name,
        "scope": resolved_scope,
        "group": resolved_group,
        "path": path.to_string_lossy(),
        "text": text,
    })
    .to_string())
}

async fn list_group_memories(shell: Shell, caller: Caller, args: &Value) -> ToolResult {
    let Some(group) = resolve_group(shell, caller, args, "") else {
        return Err("Workspace is not in a Rivet group; pass group or cwd of a grouped workspace.".into());
    };
    let Some(dir) = shell.settings.with_untracked(|s| notes::memories_dir(s, &group)) else {
        return Err(format!("No Rivet group named {group}."));
    };
    let dir_clone = dir.clone();
    let memories = git::off_thread(move || {
        notes::md_files(&dir_clone)
            .into_iter()
            .map(|(name, path, _)| {
                let text = std::fs::read_to_string(&path).unwrap_or_default();
                json!({
                    "name": name,
                    "path": path.to_string_lossy(),
                    "text": text,
                })
            })
            .collect::<Vec<_>>()
    })
    .await;
    Ok(json!({
        "group": group,
        "dir": dir.to_string_lossy(),
        "memories": memories,
    })
    .to_string())
}

async fn save_group_memory(shell: Shell, caller: Caller, args: &Value) -> ToolResult {
    let Some(file_name) = args.get("name").and_then(Value::as_str).and_then(note_file_name) else {
        return Err("name is required.".into());
    };
    let text = match args.get("text").and_then(Value::as_str) {
        Some(t) if !t.trim().is_empty() => t.to_owned(),
        _ => return Err("text is required.".into()),
    };
    let Some(group) = resolve_group(shell, caller, args, "") else {
        return Err("Workspace is not in a Rivet group; pass group or cwd of a grouped workspace.".into());
    };
    let Some(dir) = shell.settings.with_untracked(|s| notes::memories_dir(s, &group)) else {
        return Err(format!("No Rivet group named {group}."));
    };
    let path = dir.join(&file_name);
    let write_path = path.clone();
    git::off_thread(move || {
        std::fs::create_dir_all(write_path.parent().expect("a memory has a folder")).map_err(|e| e.to_string())?;
        std::fs::write(&write_path, text).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Could not save memory {file_name}: {e}"))?;
    notes::refresh();
    Ok(json!({
        "group": group,
        "name": file_name,
        "path": path.to_string_lossy(),
    })
    .to_string())
}

/// `tack`: always creates both a workspace tab (branch + worktree + tab,
/// leaving the user where they are) and a rivet note targeted at that tab.
async fn tack(shell: Shell, caller: Caller, args: &Value) -> ToolResult {
    let cwd = caller_cwd(shell, caller, args);
    if cwd.is_empty() {
        return Err("cwd is required: it is the repo the branch is cut from.".into());
    }
    let opt_str = |k: &str| args.get(k).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned);
    let Some(branch) = opt_str("branch") else {
        return Err("branch is required, e.g. \"fix-login-timeout\".".into());
    };
    let text = match args.get("text").and_then(Value::as_str) {
        Some(t) if !t.trim().is_empty() => t.to_owned(),
        _ => return Err("text is required.".into()),
    };
    let raw_name = opt_str("name").unwrap_or_else(|| branch.clone());
    let Some(file_name) = note_file_name(&raw_name) else {
        return Err("name is invalid.".into());
    };
    let scope = validate_scope(args.get("scope").and_then(Value::as_str))?;
    let parent = opt_str("parent");
    let group = opt_str("group");
    let agent_tab = caller.agent_tab_id.and_then(|id| shell.agent(id));
    let term = if agent_tab.is_some() { None } else { caller_terminal(shell, args) };
    let term_cwd = agent_tab
        .as_ref()
        .map(|a| a.cwd.clone())
        .or_else(|| term.as_ref().and_then(|id| shell.terms.get_untracked().into_iter().find(|t| &t.session_id == id).map(|t| t.cwd)));
    let caller_group = shell.settings.with_untracked(|s| notes::group_at(s, term_cwd.as_deref().unwrap_or(&cwd)));
    let effective_group = resolve_tack_group(group, scope, caller_group)?;
    let home = shell.settings.get_untracked().home;
    let (dir, b, p) = (cwd.clone(), branch, parent);
    let (cuts, failure) = git::off_thread(move || cut_branches(&dir, &[b], p.as_deref(), &home)).await;
    if let Some(failure) = failure {
        return Err(failure);
    }
    let Some(cut) = cuts.into_iter().next() else {
        return Err("No worktree was created.".into());
    };
    add_workspace_tabs(shell, std::slice::from_ref(&cut.path), effective_group.as_deref());

    let handle = hub::targets(shell)
        .into_iter()
        .find(|t| t.kind == TargetKind::Workspace && t.path.as_deref() == Some(cut.path.as_str()))
        .map(|t| t.handle);
    let body = match &handle {
        Some(h) => ensure_mention(&text, h),
        None => text,
    };
    let (actual_tab_group, note_group) = shell.settings.with_untracked(|s| {
        let actual = notes::group_at(s, &cut.path);
        let note_g = actual.clone().or_else(|| effective_group.clone()).and_then(|g| notes::group_notes_dir(s, &g).map(|dir| (g, dir)));
        (actual, note_g)
    });
    let saved = write_note(shell, file_name, body, cwd, term, term_cwd, scope, note_group)
        .await
        .map_err(|e| format!("{e} (workspace tab created at {})", cut.path))?;

    let mut tab = json!({
        "branch": cut.branch,
        "path": cut.path,
        "handle": handle.as_ref().map(|h| format!("@{h}")),
        "existed": cut.existed,
        "group": actual_tab_group,
    });
    if !cut.setup_failed.is_empty() {
        tab["setupFailed"] = json!(cut.setup_failed);
    }
    let mut note = json!({
        "name": saved.file_name,
        "path": saved.path.to_string_lossy(),
        "scope": if saved.saved_in.is_some() { "group" } else { "global" },
        "group": saved.saved_in,
        "signed": saved.from.as_ref().map(|f| format!("— from {f}")),
        "highlightedFor": saved.known,
    });
    if !saved.unknown.is_empty() {
        note["unknownMentions"] = json!(saved.unknown);
    }
    Ok(json!({ "tab": tab, "note": note }).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_is_global_unless_asked_for_the_group_or_already_there() {
        let dir = std::env::temp_dir().join(format!("rivet-note-folder-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Kept.md"), "in the group").unwrap();
        let group = || Some(("web".to_owned(), dir.clone()));
        let global = PathBuf::from("/global");
        let at = |scope, group, name| note_folder(scope, group, global.clone(), name);

        assert_eq!(at(None, group(), "New.md").unwrap(), (global.clone(), None));
        assert_eq!(at(None, group(), "Kept.md").unwrap(), (dir.clone(), Some("web".to_owned())));
        assert_eq!(at(Some("group"), group(), "New.md").unwrap(), (dir.clone(), Some("web".to_owned())));
        assert_eq!(at(Some("global"), group(), "Kept.md").unwrap(), (global.clone(), None));
        assert!(at(Some("group"), None, "New.md").is_err());
        assert!(at(Some("team"), group(), "New.md").is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn ensure_mention_adds_workspace_handle_once() {
        assert_eq!(ensure_mention("fix the race", "fix-oauth"), "@fix-oauth\n\nfix the race");
        assert_eq!(ensure_mention("ask @Fix-OAuth to check", "fix-oauth"), "ask @Fix-OAuth to check");
        assert_eq!(ensure_mention("for @fix-oauth/a1b2", "fix-oauth"), "for @fix-oauth/a1b2");
        assert_eq!(ensure_mention("see @fix-oauth-2 first", "fix-oauth"), "@fix-oauth\n\nsee @fix-oauth-2 first");
        assert_eq!(
            ensure_mention("fix it\n\n— from @fix-oauth · repo (main)", "fix-oauth"),
            "@fix-oauth\n\nfix it\n\n— from @fix-oauth · repo (main)"
        );
    }

    #[test]
    fn tack_group_follows_explicit_group_or_group_scope() {
        assert_eq!(resolve_tack_group(None, None, Some("web".into())).unwrap(), None);
        assert_eq!(resolve_tack_group(Some("auth".into()), None, Some("web".into())).unwrap(), Some("auth".into()));
        assert_eq!(resolve_tack_group(None, Some("group"), Some("web".into())).unwrap(), Some("web".into()));
        assert_eq!(resolve_tack_group(Some("auth".into()), Some("group"), Some("web".into())).unwrap(), Some("auth".into()));
        assert!(resolve_tack_group(None, Some("group"), None).is_err());
        assert!(resolve_tack_group(None, Some("team"), Some("web".into())).is_err());
    }
}
