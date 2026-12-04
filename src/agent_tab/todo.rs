use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TodoStatus {
    Completed,
    InProgress,
    Pending,
    Cancelled,
    Blocked,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TodoItem {
    pub(super) text: String,
    pub(super) details: Option<String>,
    pub(super) status: TodoStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TodoPhase {
    pub(super) title: Option<String>,
    pub(super) items: Vec<TodoItem>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TodoSnapshot {
    pub(super) phases: Vec<TodoPhase>,
    pub(super) active_phase_index: Option<usize>,
    pub(super) overall_done: usize,
    pub(super) overall_total: usize,
    pub(super) overall_open: usize,
    pub(super) summary_note: Option<String>,
}

impl TodoSnapshot {
    pub(super) fn all_complete(&self) -> bool {
        self.overall_total > 0 && self.overall_open == 0
    }

    pub(super) fn active_item(&self) -> Option<(Option<&str>, &TodoItem)> {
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

    pub(super) fn active_phase_title(&self) -> Option<&str> {
        self.active_phase_index
            .and_then(|idx| self.phases.get(idx))
            .and_then(|p| p.title.as_deref())
    }

    pub(super) fn footer_summary(&self) -> String {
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

pub(super) fn parse_todo_status(raw: &str) -> Option<TodoStatus> {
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

pub(super) fn strip_todo_bullet(s: &str) -> Option<&str> {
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

pub(super) fn strip_trailing_status_bracket(s: &str) -> Option<(&str, TodoStatus)> {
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
pub(super) fn parse_remaining_todo_line(line: &str) -> Option<(Option<String>, TodoItem)> {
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

pub(super) fn strip_trailing_status_paren(s: &str) -> Option<(&str, TodoStatus)> {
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

pub(super) fn parse_checkbox_todo_line(line: &str) -> Option<TodoItem> {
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

pub(super) fn parse_overall_counts(line: &str) -> Option<(usize, usize, usize)> {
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

pub(super) fn parse_active_phase_name(line: &str) -> Option<String> {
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

pub(super) fn is_todo_metadata_line(trimmed: &str) -> bool {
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

pub(super) fn parse_phase_heading_line(line: &str) -> Option<String> {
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

pub(super) fn normalize_todo_match_key(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_ascii_lowercase()
}

pub(super) fn finalize_todo_snapshot(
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

pub(super) fn parse_todo_text(text: &str) -> Option<TodoSnapshot> {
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

pub(super) fn parse_todo_item_value(val: &serde_json::Value) -> Option<(Option<String>, TodoItem)> {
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

pub(super) fn parse_todo_array(arr: &[serde_json::Value]) -> Vec<TodoPhase> {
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

pub(super) fn parse_todo_phases_array(arr: &[serde_json::Value]) -> Vec<TodoPhase> {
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

pub(super) fn parse_todo_json(val: &serde_json::Value) -> Option<TodoSnapshot> {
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

pub(super) fn parse_todo_snapshot(output: &str, raw_input: Option<&serde_json::Value>) -> Option<TodoSnapshot> {
    parse_todo_text(output).or_else(|| raw_input.and_then(parse_todo_json))
}

pub(super) fn todo_card_title(name: Option<&str>, title: &str) -> &'static str {
    let probe = name.unwrap_or(title).trim().to_ascii_lowercase();
    if probe.contains("plan") {
        "Plan"
    } else {
        "Todo"
    }
}

pub(super) fn render_todo_snapshot_body(snap: &TodoSnapshot, compact: bool) -> AnyElement {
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
pub(super) fn tool_todo_card(tool: ToolSignals) -> impl IntoElement {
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


/// Active incomplete TODO checklist anchored at the top of the composer as a
/// borderless top extension (matching `@rivet/q`'s `parked_queue_header`). Stays
/// pinned across streaming output and collapses/expands on click, then unanchors
/// automatically once all items are complete.
pub(super) fn active_todo_header(live: LiveAgent) -> impl IntoElement {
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


