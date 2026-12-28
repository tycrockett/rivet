use super::*;

/// Prefix of Rivet's own composer commands (`@rivet/reload`), kept apart from
/// the harness's `/` slash commands so neither shadows the other.
pub(crate) const RIVET_COMMAND_PREFIX: &str = "@rivet/";

/// Rivet's own composer commands, typed as `@rivet/<name>`.
pub(super) fn rivet_commands(in_walk: bool) -> Vec<SlashCommand> {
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
        cmd(
            "tack",
            "Tack a planned split into a Rivet group, worktrees, and handoff notes",
            Some("[instructions]"),
        ),
        cmd("mcp", "Install, authenticate, toggle, and reconnect MCP servers", None),
        cmd("reload", "Restart session to reload MCP servers and agent config", None),
        cmd("resume", "Pick a saved session in this directory to resume", None),
        cmd("continue", "Resume the most recent other session in this directory", None),
    ];
    if in_walk {
        out.push(cmd("end", "End the active @rivet/q walk", None));
    }
    out
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SuggestionAction {
    InsertText,
    AttachFile(String),
    AttachChanges,
    AttachTerminal { term_id: u64, title: String },
    InsertSemanticBlock(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SlashSuggestion {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) hint: Option<String>,
    pub(super) insert: String,
    pub(super) action: SuggestionAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SlashMenu {
    pub(super) from: usize,
    pub(super) items: Vec<SlashSuggestion>,
}

pub(super) fn utf16_of(s: &str, byte: usize) -> u32 {
    s[..byte.min(s.len())].encode_utf16().count() as u32
}

pub(super) fn walk_shorthand_commands() -> Vec<SlashCommand> {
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

pub(super) fn collect_command_suggestions(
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
            action: SuggestionAction::InsertText,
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
pub(super) fn slash_suggestions(text: &str, caret_byte: usize, server_cmds: &[SlashCommand], in_walk: bool) -> Option<SlashMenu> {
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
pub(super) fn slash_menu_matches_exact(text: &str, caret_byte: usize, menu: &SlashMenu, item: &SlashSuggestion) -> bool {
    if item.action != SuggestionAction::InsertText {
        return false;
    }
    let at = caret_byte.min(text.len());
    let typed = text.get(menu.from.min(at)..at).unwrap_or("").trim();
    typed.eq_ignore_ascii_case(item.insert.trim_end())
}

/// Finds an `@<query>` mention token ending at `caret_byte` anywhere inside
/// `text` (provided `@` is at index 0 or immediately after whitespace so emails
/// like `user@example.com` never trigger).
pub(super) fn active_mention_token(text: &str, caret_byte: usize) -> Option<(usize, &str)> {
    let at = caret_byte.min(text.len());
    let before = &text[..at];
    let word_start = before
        .rfind(char::is_whitespace)
        .map(|i| i + before[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    let token = &before[word_start..];
    let query = token.strip_prefix('@')?;
    // Let leading `@rivet/...` stay handled by `slash_suggestions`.
    if word_start == 0 && query.to_ascii_lowercase().starts_with("rivet/") {
        return None;
    }
    Some((word_start, query))
}

/// Builds `@` context & workspace file mention suggestions (`@changes`,
/// `@terminal`, and fuzzy-matched workspace files via `crate::files::matches`).
pub(super) fn mention_suggestions(
    text: &str,
    caret_byte: usize,
    workspace_files: &[String],
    terminals: &[(u64, String)],
) -> Option<SlashMenu> {
    let (from, raw_query) = active_mention_token(text, caret_byte)?;
    let query = raw_query.trim();
    let q_lower = query.to_ascii_lowercase();
    let mut items: Vec<SlashSuggestion> = Vec::new();

    if q_lower.is_empty() || "changes".starts_with(&q_lower) || "diff".starts_with(&q_lower) {
        items.push(SlashSuggestion {
            name: "changes".into(),
            description: "Attach current git working-tree diff".into(),
            hint: Some("git diff".into()),
            insert: "@changes ".into(),
            action: SuggestionAction::AttachChanges,
        });
    }

    if !terminals.is_empty() && (q_lower.is_empty() || "terminal".starts_with(&q_lower) || "term".starts_with(&q_lower)) {
        for (idx, (term_id, title)) in terminals.iter().take(3).enumerate() {
            let clean = title.trim();
            let label = if clean.is_empty() {
                format!("terminal {}", idx + 1)
            } else {
                clean.to_owned()
            };
            items.push(SlashSuggestion {
                name: label.clone(),
                description: "Attach recent terminal scrollback".into(),
                hint: Some("terminal".into()),
                insert: format!("@terminal:{label} "),
                action: SuggestionAction::AttachTerminal { term_id: *term_id, title: label },
            });
        }
    }

    let file_query = q_lower.strip_prefix("file:").unwrap_or(query);
    let max_files = 12usize.saturating_sub(items.len()).max(4);
    for rel in crate::files::matches(file_query, workspace_files, max_files) {
        items.push(SlashSuggestion {
            name: rel.to_owned(),
            description: "Attach workspace file".into(),
            hint: Some("file".into()),
            insert: format!("@{rel} "),
            action: SuggestionAction::AttachFile(rel.to_owned()),
        });
    }

    items.truncate(12);
    (!items.is_empty()).then_some(SlashMenu { from, items })
}

/// Finds a `><query>` semantic block token ending at `caret_byte` anywhere
/// inside `text` (at index 0 or immediately after whitespace).
pub(super) fn active_semantic_token(text: &str, caret_byte: usize) -> Option<(usize, &str)> {
    let at = caret_byte.min(text.len());
    let before = &text[..at];
    let word_start = before
        .rfind(char::is_whitespace)
        .map(|i| i + before[i..].chars().next().map_or(1, char::len_utf8))
        .unwrap_or(0);
    let token = &before[word_start..];
    let query = token.strip_prefix('>')?;
    if query.starts_with(['>', '=', '/', '!', '?']) || query.contains('<') || query.contains('>') {
        return None;
    }
    Some((word_start, query))
}

/// Builds `>` semantic block autocomplete suggestions from configured and
/// auto-discovered skill/command blocks.
pub(super) fn semantic_suggestions(
    text: &str,
    caret_byte: usize,
    blocks: &[crate::semantic_blocks::ResolvedSemanticBlock],
) -> Option<SlashMenu> {
    if blocks.is_empty() {
        return None;
    }
    let (from, raw_query) = active_semantic_token(text, caret_byte)?;
    let q_lower = raw_query.to_ascii_lowercase();
    let mut exact = Vec::new();
    let mut prefix = Vec::new();
    let mut contains = Vec::new();

    for block in blocks {
        if !block.enabled {
            continue;
        }
        let tag_lower = block.tag.to_ascii_lowercase();
        let desc_lower = block.description.to_ascii_lowercase();
        let item = SlashSuggestion {
            name: block.tag.clone(),
            description: block.description.clone(),
            hint: Some(block.source.badge().to_owned()),
            insert: format!(">{} ", block.tag),
            action: SuggestionAction::InsertSemanticBlock(block.tag.clone()),
        };
        if q_lower.is_empty() {
            prefix.push(item);
        } else if tag_lower == q_lower {
            exact.push(item);
        } else if tag_lower.starts_with(&q_lower) {
            prefix.push(item);
        } else if tag_lower.contains(&q_lower) || desc_lower.contains(&q_lower) {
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


