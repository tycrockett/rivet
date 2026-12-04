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
pub(super) struct SlashSuggestion {
    pub(super) name: String,
    pub(super) description: String,
    pub(super) hint: Option<String>,
    pub(super) insert: String,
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
    let at = caret_byte.min(text.len());
    let typed = text.get(menu.from.min(at)..at).unwrap_or("").trim();
    typed.eq_ignore_ascii_case(item.insert.trim_end())
}


