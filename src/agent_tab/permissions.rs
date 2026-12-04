use super::*;

pub(super) fn has_pending_interaction(live: &LiveAgent) -> bool {
    !live.pending_permissions.borrow().is_empty() || !live.pending_elicitations.borrow().is_empty()
}

pub(super) fn sync_interactive_status(shell: Shell, id: u64, live: &LiveAgent) {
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

pub(super) fn sync_permission_signals(live: &LiveAgent) {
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

pub(super) fn enqueue_permission(shell: Shell, id: u64, live: &LiveAgent, req: PermissionRequest) {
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

pub(super) fn prune_permissions_for_tool(shell: Shell, id: u64, live: &LiveAgent, tool_call_id: &str) {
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

pub(super) fn clear_pending_permissions(live: &LiveAgent) {
    live.pending_permissions.borrow_mut().clear();
    sync_permission_signals(live);
}

pub(super) fn elicitation_request_id(prompt: &QuestionPrompt) -> Option<&serde_json::Value> {
    match &prompt.source {
        QuestionSource::Elicitation { request_id } => Some(request_id),
        QuestionSource::ReplyPrompt => None,
    }
}

pub(super) fn enqueue_elicitation(shell: Shell, id: u64, live: &LiveAgent, prompt: QuestionPrompt) {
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

pub(super) fn clear_pending_elicitations(live: &LiveAgent, clear_reply_prompt: bool) {
    live.pending_elicitations.borrow_mut().clear();
    if clear_reply_prompt
        || live
            .question
            .with_untracked(|q| q.as_ref().is_some_and(QuestionPrompt::is_elicitation))
    {
        live.question.set(None);
    }
}

pub(super) fn cancel_turn(shell: Shell, id: u64, live: &LiveAgent) {
    cancel_turn_inner(shell, id, live, false);
}

pub(super) fn cancel_turn_inner(shell: Shell, id: u64, live: &LiveAgent, preserve_force: bool) {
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

pub(super) fn answer_permission(shell: Shell, id: u64, live: &LiveAgent, option_id: Option<&str>) {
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


#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PermissionBadgeTone {
    Muted,
    Added,
    Removed,
    Danger,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PermissionBadge {
    pub(super) label: String,
    pub(super) tone: PermissionBadgeTone,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DiffRow {
    Context(String),
    Removed(String),
    Added(String),
    Separator(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PermissionBody {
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
pub(super) struct PermissionView {
    pub(super) icon: ToolIcon,
    pub(super) action_label: String,
    pub(super) target: Option<String>,
    pub(super) file_link: Option<(PathBuf, Option<u32>, Option<u32>)>,
    pub(super) badges: Vec<PermissionBadge>,
    pub(super) body: PermissionBody,
}

pub(super) fn shorten_path(raw: &str, cwd: &str) -> String {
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

pub(super) fn json_get_ci<'a>(map: &'a serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<&'a serde_json::Value> {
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

pub(super) fn json_str<'a>(map: &'a serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<&'a str> {
    json_get_ci(map, keys).and_then(serde_json::Value::as_str).filter(|s| !s.is_empty())
}

pub(super) fn json_str_any<'a>(map: &'a serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<&'a str> {
    json_get_ci(map, keys).and_then(serde_json::Value::as_str)
}

pub(super) fn json_bool(map: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> bool {
    json_get_ci(map, keys).and_then(serde_json::Value::as_bool).unwrap_or(false)
}

pub(super) fn json_u32(map: &serde_json::Map<String, serde_json::Value>, keys: &[&str]) -> Option<u32> {
    json_get_ci(map, keys).and_then(serde_json::Value::as_u64).and_then(|n| u32::try_from(n).ok())
}

pub(super) fn extract_raw_input_diffs_with_keys(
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

pub(super) fn extract_raw_input_diffs(map: &serde_json::Map<String, serde_json::Value>) -> Vec<PermissionDiff> {
    extract_raw_input_diffs_with_keys(map).0
}

pub(super) fn split_code_lines(s: &str) -> Vec<&str> {
    if s.is_empty() {
        return Vec::new();
    }
    let trimmed = s.strip_suffix('\n').unwrap_or(s);
    trimmed.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect()
}

/// Computes a compact unified line diff with 2 lines of surrounding context
/// and returns `(rows, total_added, total_removed)`.
pub(super) fn build_unified_diff(old: &str, new: &str) -> (Vec<DiffRow>, usize, usize) {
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

pub(super) fn clean_file_title(title: &str, cwd: &str) -> Option<String> {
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

pub(super) fn humanize_key(key: &str) -> String {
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

pub(super) fn truncate_preview_text(s: &str, max_lines: usize, max_chars: usize) -> String {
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

pub(super) fn format_field_value(v: &serde_json::Value, cwd: &str) -> Option<String> {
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

pub(super) fn plural_lines(n: usize) -> String {
    if n == 1 { "1 line".to_owned() } else { format!("{n} lines") }
}

pub(super) fn resolve_file_link(raw_path: Option<&str>, title: &str, cwd: &str, line: Option<u32>) -> Option<(PathBuf, Option<u32>, Option<u32>)> {
    if let Some(p) = raw_path {
        if let Some((abs, parsed_line, col)) = parse_file_target(p, cwd) {
            return Some((abs, line.or(parsed_line), col));
        }
    }
    extract_file_from_title(title, cwd).map(|(abs, parsed_line, col)| (abs, line.or(parsed_line), col))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedMcpTool {
    pub(super) server: Option<String>,
    pub(super) action: String,
    pub(super) raw: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ToolApprovalPrompt {
    pub(super) tool_name: String,
    pub(super) mcp: Option<ParsedMcpTool>,
    pub(super) icon: ToolIcon,
    pub(super) server_badge: Option<String>,
    pub(super) action_title: String,
    pub(super) target: Option<String>,
    pub(super) subtitle: Option<String>,
    pub(super) badges: Vec<PermissionBadge>,
    pub(super) meta_fields: Vec<(String, String)>,
    pub(super) detail_fields: Vec<(String, String)>,
    pub(super) diff_rows: Vec<DiffRow>,
    pub(super) fallback_text: Option<String>,
    pub(super) raw_text: String,
    pub(super) has_raw_body: bool,
}

impl ToolApprovalPrompt {
    pub(super) fn has_structured_body(&self) -> bool {
        !self.meta_fields.is_empty()
            || !self.diff_rows.is_empty()
            || !self.detail_fields.is_empty()
            || self.fallback_text.is_some()
    }
}

pub(super) fn humanize_server_name(raw: &str) -> String {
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

pub(super) fn strip_mcp_prefix(raw: &str) -> Option<&str> {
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

pub(super) fn parse_mcp_tool_name(raw: &str) -> Option<ParsedMcpTool> {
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

pub(super) fn split_json_prefix(s: &str) -> Option<(&str, &str)> {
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

pub(super) fn escape_relaxed_json_strings(s: &str) -> String {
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
pub(super) fn parse_relaxed_json_prefix(s: &str) -> Option<(serde_json::Value, String)> {
    let trimmed = s.trim();
    let (json_slice, trailing) = split_json_prefix(trimmed)?;
    let value = serde_json::from_str::<serde_json::Value>(json_slice)
        .or_else(|_| serde_json::from_str::<serde_json::Value>(&escape_relaxed_json_strings(json_slice)))
        .ok()?;
    Some((value, trailing.to_owned()))
}

pub(super) fn dedent_diff_pair(old: Option<&str>, new: &str) -> (Option<String>, String) {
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

pub(super) fn build_diff_rows_from_diffs(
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

pub(super) fn extract_mcp_target(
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

pub(super) fn split_mcp_fields(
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

pub(super) fn strip_ci_prefix<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len() && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

pub(super) fn clean_tool_token(raw: &str) -> &str {
    raw.trim()
        .trim_matches(|c| matches!(c, '`' | '"' | '\''))
        .trim_end_matches(|c| matches!(c, '?' | '.' | ':'))
        .trim_matches(|c| matches!(c, '`' | '"' | '\''))
}

pub(super) fn parse_tool_approval_header(text: &str) -> Option<(String, String)> {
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

pub(super) fn strip_arguments_label(body: &str) -> (&str, bool) {
    let trimmed = body.trim();
    const LABELS: &[&str] = &["arguments:", "args:", "input:", "parameters:", "params:"];
    for &label in LABELS {
        if let Some(after) = strip_ci_prefix(trimmed, label) {
            return (after.trim(), true);
        }
    }
    (trimmed, false)
}

pub(super) fn build_tool_approval_prompt(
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

pub(super) fn parse_tool_approval_prompt(text: &str, cwd: &str) -> Option<ToolApprovalPrompt> {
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

pub(super) fn extract_question_tool_approval(prompt: &QuestionPrompt, cwd: &str) -> Option<(ToolApprovalPrompt, bool)> {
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
pub(super) fn describe_permission(req: &PermissionRequest, cwd: &str) -> PermissionView {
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

pub(super) fn permission_option_hint(opt: &PermissionOption, all: &[PermissionOption]) -> Option<&'static str> {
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

pub(super) fn render_diff_rows(rows: &[DiffRow]) -> impl IntoElement {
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

pub(super) fn render_tool_approval_panel(approval: ToolApprovalPrompt) -> impl IntoElement {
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
pub(super) fn permission_bar(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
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


