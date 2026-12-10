use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ComposerPart {
    Text(String),
    Block { tag: String, args: String, content: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) enum SegmentSlot {
    Text,
    BlockTag,
    BlockArgs,
    BlockBody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(super) struct FocusTarget {
    pub(super) seg_id: u64,
    pub(super) slot: SegmentSlot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SemanticTrigger {
    pub(super) before: String,
    pub(super) tag: String,
    pub(super) after: String,
}

#[derive(Clone, PartialEq)]
pub(super) struct ComposerSegment {
    pub(super) id: u64,
    pub(super) kind: ComposerSegmentKind,
}

#[derive(Clone, PartialEq)]
pub(super) enum ComposerSegmentKind {
    Text { text: Signal<String> },
    Block {
        tag: Signal<String>,
        args: Signal<String>,
        content: Signal<String>,
    },
}

#[derive(Clone)]
pub(super) struct ActiveInput {
    pub(super) text: Signal<String>,
    pub(super) selection: Signal<(usize, usize)>,
    pub(super) force_sel: Signal<(u32, u32)>,
}

impl ComposerSegment {
    pub(super) fn new_text_in_current_owner(initial: String) -> Self {
        Self {
            id: next_key(),
            kind: ComposerSegmentKind::Text { text: signal(initial) },
        }
    }

    pub(super) fn new_text(owner: Owner, initial: String) -> Self {
        owner.run(|| Self::new_text_in_current_owner(initial))
    }

    pub(super) fn new_block(
        owner: Owner,
        tag: impl Into<String>,
        args: impl Into<String>,
        initial: String,
    ) -> Self {
        let tag = tag.into();
        let args = args.into();
        owner.run(|| Self {
            id: next_key(),
            kind: ComposerSegmentKind::Block {
                tag: signal(tag),
                args: signal(args),
                content: signal(initial),
            },
        })
    }

    pub(super) fn text_signal(&self) -> Signal<String> {
        match &self.kind {
            ComposerSegmentKind::Text { text } => *text,
            ComposerSegmentKind::Block { content, .. } => *content,
        }
    }

    pub(super) fn slot_signal(&self, slot: SegmentSlot) -> Option<Signal<String>> {
        match (&self.kind, slot) {
            (ComposerSegmentKind::Text { text }, SegmentSlot::Text) => Some(*text),
            (ComposerSegmentKind::Block { tag, .. }, SegmentSlot::BlockTag) => Some(*tag),
            (ComposerSegmentKind::Block { args, .. }, SegmentSlot::BlockArgs) => Some(*args),
            (ComposerSegmentKind::Block { content, .. }, SegmentSlot::BlockBody) => Some(*content),
            _ => None,
        }
    }

    pub(super) fn entry_slot_from_top(&self) -> SegmentSlot {
        match &self.kind {
            ComposerSegmentKind::Text { .. } => SegmentSlot::Text,
            ComposerSegmentKind::Block { .. } => SegmentSlot::BlockArgs,
        }
    }

    pub(super) fn entry_slot_from_bottom(&self) -> SegmentSlot {
        match &self.kind {
            ComposerSegmentKind::Text { .. } => SegmentSlot::Text,
            ComposerSegmentKind::Block { .. } => SegmentSlot::BlockBody,
        }
    }
}

/// Detects when typing a single space immediately after `><tag>` (at start of
/// input or preceded by whitespace) should transform `><tag> ` into a semantic
/// block card. Accepts any non-empty, valid XML tag name without whitespace or
/// angle brackets; ignores bare `> `, `>> `, `>= `, pastes, and deletions.
pub(super) fn detect_semantic_trigger(prev: &str, next: &str, caret_before: Option<usize>) -> Option<SemanticTrigger> {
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
    // When typing a space immediately before an existing space (e.g. `>orient` before ` world`),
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
    let tag = token.strip_prefix('>')?;
    if !is_valid_xml_semantic_tag(tag) || tag.starts_with('=') {
        return None;
    }
    Some(SemanticTrigger {
        before: next[..token_start].to_owned(),
        tag: tag.to_owned(),
        after: next[space_pos + 1..].to_owned(),
    })
}

/// Serializes interleaved ordinary text and semantic blocks into a standard
/// text prompt, rendering each block as `<tag>content</tag>` (or
/// `<tag args="...">content</tag>` when header args are present) in position.
pub(super) fn serialize_composer_parts(parts: &[ComposerPart]) -> String {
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
            ComposerPart::Block { tag, args, content } => {
                let clean_tag = tag.trim();
                if clean_tag.is_empty() {
                    if !content.is_empty() {
                        if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                            out.push('\n');
                        }
                        out.push_str(content);
                    }
                    prev_was_block = false;
                    continue;
                }
                if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                    out.push('\n');
                }
                out.push_str(&crate::semantic_blocks::format_open_tag(clean_tag, args));
                out.push_str(content);
                out.push_str("</");
                out.push_str(clean_tag);
                out.push('>');
                prev_was_block = true;
            }
        }
    }
    out.trim().to_owned()
}

pub(super) fn is_valid_xml_semantic_tag(tag: &str) -> bool {
    !tag.is_empty()
        && !tag.starts_with(['/', '!', '?'])
        && !tag.chars().any(|c| c.is_whitespace() || matches!(c, '<' | '>'))
}

/// Parses the interior of an opening semantic tag (`<tag>` or `<tag args="...">`).
/// Rejects arbitrary HTML attributes (e.g. `<div class="x">`) so ordinary HTML
/// snippets remain plain text.
pub(super) fn parse_open_semantic_tag(inner: &str) -> Option<(&str, String)> {
    if is_valid_xml_semantic_tag(inner) {
        return Some((inner, String::new()));
    }
    let split = inner.find(char::is_whitespace)?;
    let tag = &inner[..split];
    if !is_valid_xml_semantic_tag(tag) {
        return None;
    }
    let rest = inner[split..].trim();
    let after_eq = rest.strip_prefix("args=")?;
    let quoted = after_eq.strip_prefix('"')?.strip_suffix('"')?;
    if quoted.contains('"') {
        return None;
    }
    Some((tag, crate::semantic_blocks::unescape_xml_attr(quoted)))
}

pub(super) fn strip_outer_newlines(s: &str) -> &str {
    let s = s.strip_prefix("\r\n").or_else(|| s.strip_prefix('\n')).unwrap_or(s);
    s.strip_suffix("\r\n").or_else(|| s.strip_suffix('\n')).unwrap_or(s)
}

fn find_nested_open_tag(haystack: &str, tag: &str) -> Option<usize> {
    let mut offset = 0;
    let prefix = format!("<{tag}");
    while let Some(rel) = haystack[offset..].find(&prefix) {
        let start = offset + rel;
        let after = start + prefix.len();
        if let Some(rel_close) = haystack[after..].find('>') {
            let inner = &haystack[start + 1..after + rel_close];
            if parse_open_semantic_tag(inner).is_some_and(|(t, _)| t == tag) {
                return Some(after + rel_close + 1);
            }
        }
        offset = after;
    }
    None
}

pub(super) fn find_closing_tag(s: &str, after_open: usize, tag: &str) -> Option<(usize, usize)> {
    let close_pat = format!("</{tag}>");
    let mut pos = after_open;
    let mut depth = 1usize;
    while pos < s.len() {
        let next_close = s[pos..].find(&close_pat).map(|o| pos + o)?;
        if let Some(after_nested) = find_nested_open_tag(&s[pos..next_close], tag) {
            depth += 1;
            pos += after_nested;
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
pub(super) fn match_code_fence_open(s: &str, pos: usize) -> Option<(u8, usize, usize)> {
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

pub(super) fn skip_fenced_code_block(s: &str, after_open_line: usize, fence_ch: u8, fence_len: usize) -> usize {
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
pub(super) fn parse_semantic_parts(input: &str, skip_code: bool) -> Vec<ComposerPart> {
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
                let inner = &input[i + 1..close_angle];
                if let Some((tag, args)) = parse_open_semantic_tag(inner) {
                    if let Some((content_end, after_close)) = find_closing_tag(input, close_angle + 1, tag) {
                        if i > text_start {
                            raw.push(ComposerPart::Text(input[text_start..i].to_owned()));
                        }
                        let body = strip_outer_newlines(&input[close_angle + 1..content_end]);
                        raw.push(ComposerPart::Block {
                            tag: tag.to_owned(),
                            args,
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


pub(super) fn prepend_walk_focus_if_needed(live: &LiveAgent, text: String) -> String {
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

pub(super) fn send_draft(shell: Shell, id: u64, live: &LiveAgent) {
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


pub(super) fn set_mode(live: &LiveAgent, mode_id: &str) {
    let Some(client) = live.client() else {
        return;
    };
    match client.set_mode(mode_id) {
        Ok(()) => live.error.set(None),
        Err(e) => live.error.set(Some(e)),
    }
}

pub(super) fn set_model(live: &LiveAgent, config_id: Option<&str>, model_id: &str) {
    let Some(client) = live.client() else {
        return;
    };
    match client.set_model(config_id, model_id) {
        Ok(()) => live.error.set(None),
        Err(e) => live.error.set(Some(e)),
    }
}

pub(super) fn set_config_option(live: &LiveAgent, config_id: &str, value: &str) {
    let Some(client) = live.client() else {
        return;
    };
    match client.set_config_option(config_id, value) {
        Ok(()) => {
            live.error.set(None);
            live.config_options.update(|list| {
                if let Some(opt) = list.iter_mut().find(|o| o.id == config_id) {
                    opt.current_value = value.to_owned();
                }
            });
        }
        Err(e) => live.error.set(Some(e)),
    }
}

pub(super) fn filter_models<'a>(available: &'a [crate::acp::SessionModel], query: &str) -> Vec<&'a crate::acp::SessionModel> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return available.iter().collect();
    }
    available
        .iter()
        .filter(|m| {
            m.name.to_ascii_lowercase().contains(&q)
                || m.id.to_ascii_lowercase().contains(&q)
                || m.description
                    .as_deref()
                    .is_some_and(|d| d.to_ascii_lowercase().contains(&q))
        })
        .collect()
}

pub(super) fn next_cycled_mode_id(modes: &SessionModes) -> Option<String> {
    if modes.available.len() < 2 {
        return None;
    }
    let idx = modes
        .available
        .iter()
        .position(|m| m.id == modes.current_id)
        .unwrap_or(0);
    let next = (idx + 1) % modes.available.len();
    Some(modes.available[next].id.clone())
}

pub(super) fn mode_tone(mode_id: &str) -> Rgba {
    match mode_id {
        "auto" => success(),
        "accept-edits" | "accept_edits" => rgb(0x38bdf8),
        "plan" => warning(),
        _ => muted(),
    }
}

pub(super) fn friendly_agent_name(reported: Option<&str>, harness: &str) -> String {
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

pub(super) fn strip_agent_suffix(s: &str) -> &str {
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
pub(super) fn chip(icon: impl IntoReactive<SharedString>, label: impl IntoReactive<SharedString>, tone: impl Fn() -> Rgba + Copy + 'static) -> View {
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
pub(super) fn agent_chip_palette(name: &str) -> (u32, u32, u32) {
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
pub(super) fn agent_chip(agent_name: Signal<String>) -> View {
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
pub(super) fn prompt_preview(raw: &str) -> Option<String> {
    let display = if raw.contains("</") && raw.contains("<secret") {
        let parts = parse_semantic_parts(raw, false);
        parts
            .into_iter()
            .filter_map(|p| match p {
                ComposerPart::Text(t) => {
                    let s = t.trim();
                    (!s.is_empty()).then(|| s.to_owned())
                }
                ComposerPart::Block { tag, args, .. } if crate::secrets::is_secret_tag(&tag) => {
                    let label = args.trim();
                    Some(if label.is_empty() {
                        "🔒 secret".to_owned()
                    } else {
                        format!("🔒 {label}")
                    })
                }
                ComposerPart::Block { tag, args, content } => {
                    let body = content.trim();
                    if !body.is_empty() {
                        Some(body.to_owned())
                    } else if !args.trim().is_empty() {
                        Some(format!(">{tag} {}", args.trim()))
                    } else {
                        Some(format!(">{tag}"))
                    }
                }
            })
            .collect::<Vec<_>>()
            .join(" ")
    } else {
        raw.to_owned()
    };
    let collapsed = display.split_whitespace().collect::<Vec<_>>().join(" ");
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

pub(super) fn has_model_token(m: &str, token: &str) -> bool {
    m.split(|c: char| !c.is_ascii_alphanumeric()).any(|part| part == token)
}

/// Fallback context window size inferred from a reported model name or ID when
/// an ACP harness emits token usage without an explicit `size` / `contextWindow`.
pub(super) fn inferred_context_window(model: &str) -> Option<u64> {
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

pub(super) fn resolve_context_usage_with_model_id(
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
pub(super) fn resolve_context_usage(usage: Option<ContextUsage>, model: Option<&str>) -> (u64, Option<u64>, f64) {
    resolve_context_usage_with_model_id(usage, model, None)
}

pub(super) fn format_tokens(n: u64) -> String {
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

pub(super) fn format_context_chip_label(used: u64, size: Option<u64>, pct: f64) -> String {
    if size.is_some() {
        format!("{}%", (pct * 100.0).round() as u32)
    } else if used > 0 {
        format_tokens(used)
    } else {
        "0%".to_owned()
    }
}

pub(super) fn format_context_tooltip(used: u64, size: Option<u64>, pct: f64) -> String {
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

pub(super) fn context_usage_tone(used: u64, size: Option<u64>, pct: f64) -> Rgba {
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
pub(super) fn context_usage_chip(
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


pub(super) fn composer_snapshot(live: &LiveAgent) -> Vec<ComposerPart> {
    live.composer_segments.with_untracked(|segs| {
        segs.iter()
            .map(|seg| match &seg.kind {
                ComposerSegmentKind::Text { text } => ComposerPart::Text(text.get_untracked()),
                ComposerSegmentKind::Block { tag, args, content } => ComposerPart::Block {
                    tag: tag.get_untracked(),
                    args: args.get_untracked(),
                    content: content.get_untracked(),
                },
            })
            .collect()
    })
}

pub(super) fn serialize_composer(live: &LiveAgent) -> String {
    serialize_composer_parts(&composer_snapshot(live))
}

pub(super) fn composer_is_empty_untracked(live: &LiveAgent) -> bool {
    live.composer_segments.with_untracked(|segs| {
        segs.len() == 1
            && matches!(
                &segs[0].kind,
                ComposerSegmentKind::Text { text } if text.with_untracked(|t| t.trim().is_empty())
            )
    })
}

pub(super) fn composer_has_draft(segments: Signal<Vec<ComposerSegment>>, attachments: Signal<Vec<Attachment>>) -> bool {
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

pub(super) fn composer_strictly_empty(segments: Signal<Vec<ComposerSegment>>) -> bool {
    segments.with(|segs| {
        segs.len() == 1
            && matches!(
                &segs[0].kind,
                ComposerSegmentKind::Text { text } if text.with(String::is_empty)
            )
    })
}

pub(super) fn composer_single_plain_text(live: &LiveAgent) -> Option<String> {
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

pub(super) fn composer_contains_untracked(live: &LiveAgent, needle: &str) -> bool {
    live.composer_segments.with_untracked(|segs| {
        segs.iter()
            .any(|seg| seg.text_signal().with_untracked(|t| t.contains(needle)))
    })
}

pub(super) fn composer_trailing_text_signal(live: &LiveAgent) -> Option<(u64, Signal<String>)> {
    live.composer_segments.with_untracked(|segs| {
        segs.iter().rev().find_map(|seg| match &seg.kind {
            ComposerSegmentKind::Text { text } => Some((seg.id, *text)),
            ComposerSegmentKind::Block { .. } => None,
        })
    })
}

pub(super) fn request_slot_focus(live: &LiveAgent, seg_id: u64, slot: SegmentSlot, offset: Option<u32>) {
    live.pending_focus
        .set(Some((next_key(), FocusTarget { seg_id, slot }, offset)));
}

pub(super) fn request_segment_focus(live: &LiveAgent, seg_id: u64, offset: Option<u32>) {
    let slot = live
        .composer_segments
        .with_untracked(|segs| {
            segs.iter().find(|s| s.id == seg_id).map(|s| match s.kind {
                ComposerSegmentKind::Text { .. } => SegmentSlot::Text,
                ComposerSegmentKind::Block { .. } => {
                    if offset == Some(0) {
                        SegmentSlot::BlockArgs
                    } else {
                        SegmentSlot::BlockBody
                    }
                }
            })
        })
        .unwrap_or(SegmentSlot::Text);
    request_slot_focus(live, seg_id, slot, offset);
}

pub(super) fn clear_composer(live: &LiveAgent, focus: bool) {
    let mut keep_id = None;
    let owner = live.owner;
    batch(|| {
        let mut reset_text: Option<Signal<String>> = None;
        live.composer_segments.update(|segs| {
            if let Some(last) = segs.pop() {
                if let ComposerSegmentKind::Text { text } = last.kind {
                    reset_text = Some(text);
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
        if let Some(text) = reset_text {
            text.set(String::new());
        }
    });
    if focus {
        if let Some(id) = keep_id {
            request_segment_focus(live, id, Some(0));
        }
    }
}

pub(super) fn set_composer_plain_text(live: &LiveAgent, text_val: String, focus_end: bool) {
    let parts = parse_semantic_parts(&text_val, false);
    let has_blocks = parts.iter().any(|p| matches!(p, ComposerPart::Block { .. }));
    let owner = live.owner;
    if has_blocks {
        let mut next_segs = Vec::with_capacity(parts.len() + 1);
        for part in parts {
            match part {
                ComposerPart::Text(t) => next_segs.push(ComposerSegment::new_text(owner, t)),
                ComposerPart::Block { tag, args, content } => {
                    next_segs.push(ComposerSegment::new_block(owner, tag, args, content));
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
    batch(|| {
        let mut reuse_text: Option<(Signal<String>, String)> = None;
        let mut text_val = Some(text_val);
        live.composer_segments.update(|segs| {
            if let Some(last) = segs.pop() {
                if let ComposerSegmentKind::Text { text } = last.kind {
                    reuse_text = Some((text, text_val.take().unwrap_or_default()));
                    keep_id = Some(last.id);
                    segs.clear();
                    segs.push(last);
                    return;
                }
            }
            segs.clear();
            let fresh = ComposerSegment::new_text(owner, text_val.take().unwrap_or_default());
            keep_id = Some(fresh.id);
            segs.push(fresh);
        });
        if let Some((text, val)) = reuse_text {
            text.set(val);
        }
    });
    if focus_end {
        if let Some(id) = keep_id {
            request_segment_focus(live, id, Some(end_u16));
        }
    }
}

pub(super) fn transform_text_to_semantic_block(live: &LiveAgent, seg_id: u64, trigger: SemanticTrigger) {
    let block = ComposerSegment::new_block(live.owner, trigger.tag, String::new(), String::new());
    let block_id = block.id;
    let owner = live.owner;
    // Land the cursor right next to the header title so the user can add args
    // immediately (or press Enter/Down to drop into the block body, or Backspace/Left
    // to edit the tag name).
    request_slot_focus(live, block_id, SegmentSlot::BlockArgs, Some(0));
    let mut transformed = false;
    batch(|| {
        let mut update_text: Option<(Signal<String>, String)> = None;
        let mut parts = Some((trigger.before, trigger.after));
        let mut block = Some(block);
        live.composer_segments.update(|segs| {
            let Some(idx) = segs.iter().position(|s| s.id == seg_id) else {
                return;
            };
            let ComposerSegmentKind::Text { text } = segs[idx].kind else {
                return;
            };
            let Some((before, after)) = parts.take() else {
                return;
            };
            let Some(block) = block.take() else {
                return;
            };
            transformed = true;
            let is_last = idx + 1 == segs.len();
            if !before.is_empty() {
                update_text = Some((text, before));
                segs.insert(idx + 1, block);
                if !after.is_empty() || is_last {
                    segs.insert(idx + 2, ComposerSegment::new_text(owner, after));
                }
            } else if !after.is_empty() || is_last {
                update_text = Some((text, after));
                segs.insert(idx, block);
            } else {
                segs[idx] = block;
            }
        });
        if let Some((text, next_val)) = update_text {
            text.set(next_val);
        }
    });
    if !transformed {
        live.pending_focus.set(None);
    }
}

pub(super) fn remove_semantic_block(live: &LiveAgent, block_id: u64) {
    let mut focus_target: Option<(u64, SegmentSlot, Option<u32>)> = None;
    batch(|| {
        let mut merge_text: Option<(Signal<String>, String)> = None;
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
                    merge_text = Some((prev_sig, format!("{left}{right}")));
                    segs.drain(idx..=idx + 1);
                    focus_target = Some((prev_id, SegmentSlot::Text, Some(join_u16)));
                }
                _ => {
                    segs.remove(idx);
                    if let Some(prev) = idx.checked_sub(1).and_then(|p| segs.get(p)) {
                        focus_target = Some((prev.id, prev.entry_slot_from_bottom(), None));
                    } else if let Some(next) = segs.get(idx) {
                        focus_target = Some((next.id, next.entry_slot_from_top(), Some(0)));
                    }
                }
            }
        });
        if let Some((prev_sig, merged)) = merge_text {
            prev_sig.set(merged);
        }
    });
    if let Some((target_id, slot, offset)) = focus_target {
        request_slot_focus(live, target_id, slot, offset);
    }
    prune_removed_tags(live);
}

pub(super) fn prune_empty_text_segment(live: &LiveAgent, seg_id: u64) {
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

pub(super) fn focus_prev_from_empty_text(live: &LiveAgent, seg_id: u64) {
    let mut target: Option<(u64, SegmentSlot)> = None;
    live.composer_segments.update(|segs| {
        let Some(idx) = segs.iter().position(|s| s.id == seg_id) else {
            return;
        };
        let Some(prev_idx) = idx.checked_sub(1) else {
            return;
        };
        target = Some((segs[prev_idx].id, segs[prev_idx].entry_slot_from_bottom()));
        if idx + 1 < segs.len() {
            segs.remove(idx);
        }
    });
    if let Some((prev_id, slot)) = target {
        request_slot_focus(live, prev_id, slot, None);
    }
}

/// Returns `(at_top, at_bottom)` for a composer segment's current text, UTF-16 selection,
/// and optional visual caret geometry `(caret_y, caret_h, content_h, top_pad)`.
pub(super) fn caret_at_segment_edges(
    text: &str,
    selection: (usize, usize),
    visual: Option<(f32, f32, f32, f32)>,
) -> (bool, bool) {
    if selection.0 != selection.1 {
        return (false, false);
    }
    if text.is_empty() {
        return (true, true);
    }
    let caret_byte = byte_of(text, selection.0).min(text.len());
    let mut at_top = !text[..caret_byte].contains('\n');
    let mut at_bottom = !text[caret_byte..].contains('\n');
    if let Some((caret_y, caret_h, content_h, top_pad)) = visual {
        // Require `content_h >= caret_h * 1.85` (genuinely 2+ visual lines) so minor
        // line-metric differences between `nsh-core` and AppKit on a single-line input
        // never falsely clear `at_top` or `at_bottom` and block arrow-key navigation.
        if caret_h > 0.0 && content_h >= caret_h * 1.85 {
            if caret_y > top_pad + caret_h * 0.55 {
                at_top = false;
            }
            if (caret_y - top_pad) + caret_h < content_h - caret_h * 0.55 {
                at_bottom = false;
            }
        }
    }
    (at_top, at_bottom)
}

/// Handles pressing Up from the top line of composer focus target `target`:
/// - From `BlockBody`, moves up into the block's header (`BlockArgs`, end).
/// - Otherwise moves to the bottom of the previous segment when `idx > 0`.
/// - Highlights the bottom-most queued prompt when queued prompts are present.
/// - Otherwise, if segment 0 is a semantic block, inserts a leading empty text
///   segment above it and focuses it so the user can leave the block upward.
/// - Otherwise highlights the most recent sent user prompt in the transcript.
pub(super) fn navigate_composer_up_target(live: &LiveAgent, target: FocusTarget) -> bool {
    if target.slot == SegmentSlot::BlockBody {
        request_slot_focus(live, target.seg_id, SegmentSlot::BlockArgs, None);
        return true;
    }
    let seg_info = live.composer_segments.with_untracked(|segs| {
        let idx = segs.iter().position(|s| s.id == target.seg_id)?;
        let prev = idx.checked_sub(1).map(|p| (segs[p].id, segs[p].entry_slot_from_bottom()));
        let is_block = matches!(segs[idx].kind, ComposerSegmentKind::Block { .. });
        Some((idx, prev, is_block))
    });
    let Some((idx, prev, is_block)) = seg_info else {
        return false;
    };
    if let Some((prev_id, prev_slot)) = prev {
        request_slot_focus(live, prev_id, prev_slot, None);
        return true;
    }
    debug_assert_eq!(idx, 0);
    if !live.queued_prompts.with_untracked(Vec::is_empty) {
        return move_prompt_nav_vertical(live, -1);
    }
    if is_block {
        let leading = ComposerSegment::new_text(live.owner, String::new());
        let leading_id = leading.id;
        request_slot_focus(live, leading_id, SegmentSlot::Text, Some(0));
        live.composer_segments.update(|segs| {
            segs.insert(0, leading);
        });
        return true;
    }
    move_prompt_nav_vertical(live, -1)
}

#[cfg(test)]
pub(super) fn navigate_composer_up(live: &LiveAgent, focused_seg_id: u64) -> bool {
    let slot = live
        .composer_segments
        .with_untracked(|segs| {
            segs.iter().find(|s| s.id == focused_seg_id).map(|s| match s.kind {
                ComposerSegmentKind::Text { .. } => SegmentSlot::Text,
                ComposerSegmentKind::Block { .. } => SegmentSlot::BlockArgs,
            })
        })
        .unwrap_or(SegmentSlot::Text);
    navigate_composer_up_target(live, FocusTarget { seg_id: focused_seg_id, slot })
}

/// Handles pressing Down from the bottom line of composer focus target `target`:
/// - From `BlockTag` or `BlockArgs`, moves down into the block's body (`BlockBody`, start).
/// - Otherwise moves to the top of the next segment when `idx + 1 < len`.
/// - If the last segment is a semantic block with no trailing text segment, appends
///   a fresh text segment below it and focuses it so the user can leave the block downward.
pub(super) fn navigate_composer_down_target(live: &LiveAgent, target: FocusTarget) -> bool {
    if matches!(target.slot, SegmentSlot::BlockTag | SegmentSlot::BlockArgs) {
        request_slot_focus(live, target.seg_id, SegmentSlot::BlockBody, Some(0));
        return true;
    }
    let seg_info = live.composer_segments.with_untracked(|segs| {
        let idx = segs.iter().position(|s| s.id == target.seg_id)?;
        let next = segs.get(idx + 1).map(|s| (s.id, s.entry_slot_from_top()));
        let is_block = matches!(segs[idx].kind, ComposerSegmentKind::Block { .. });
        Some((next, is_block))
    });
    let Some((next, is_block)) = seg_info else {
        return false;
    };
    if let Some((next_id, next_slot)) = next {
        request_slot_focus(live, next_id, next_slot, Some(0));
        return true;
    }
    if is_block {
        let trailing = ComposerSegment::new_text(live.owner, String::new());
        let trailing_id = trailing.id;
        request_slot_focus(live, trailing_id, SegmentSlot::Text, Some(0));
        live.composer_segments.update(|segs| {
            segs.push(trailing);
        });
        return true;
    }
    false
}

#[cfg(test)]
pub(super) fn navigate_composer_down(live: &LiveAgent, focused_seg_id: u64) -> bool {
    let slot = live
        .composer_segments
        .with_untracked(|segs| {
            segs.iter().find(|s| s.id == focused_seg_id).map(|s| match s.kind {
                ComposerSegmentKind::Text { .. } => SegmentSlot::Text,
                ComposerSegmentKind::Block { .. } => SegmentSlot::BlockBody,
            })
        })
        .unwrap_or(SegmentSlot::Text);
    navigate_composer_down_target(live, FocusTarget { seg_id: focused_seg_id, slot })
}

/// Handles pressing Left from offset 0 of composer focus target `target`:
/// - `BlockBody` -> end of `BlockArgs`
/// - `BlockArgs` -> end of `BlockTag`
/// - `BlockTag` / `Text` -> end of the preceding segment's bottom slot
pub(super) fn navigate_composer_left_target(live: &LiveAgent, target: FocusTarget) -> bool {
    match target.slot {
        SegmentSlot::BlockBody => {
            request_slot_focus(live, target.seg_id, SegmentSlot::BlockArgs, None);
            return true;
        }
        SegmentSlot::BlockArgs => {
            request_slot_focus(live, target.seg_id, SegmentSlot::BlockTag, None);
            return true;
        }
        SegmentSlot::BlockTag | SegmentSlot::Text => {}
    }
    let prev = live.composer_segments.with_untracked(|segs| {
        let idx = segs.iter().position(|s| s.id == target.seg_id)?;
        idx.checked_sub(1).map(|p| (segs[p].id, segs[p].entry_slot_from_bottom()))
    });
    if let Some((prev_id, prev_slot)) = prev {
        request_slot_focus(live, prev_id, prev_slot, None);
        return true;
    }
    false
}

/// Handles pressing Right from the end of composer focus target `target`:
/// - `BlockTag` -> start of `BlockArgs`
/// - `BlockArgs` -> start of `BlockBody`
/// - `BlockBody` / `Text` -> start of the next segment's top slot
pub(super) fn navigate_composer_right_target(live: &LiveAgent, target: FocusTarget) -> bool {
    match target.slot {
        SegmentSlot::BlockTag => {
            request_slot_focus(live, target.seg_id, SegmentSlot::BlockArgs, Some(0));
            return true;
        }
        SegmentSlot::BlockArgs => {
            request_slot_focus(live, target.seg_id, SegmentSlot::BlockBody, Some(0));
            return true;
        }
        SegmentSlot::BlockBody | SegmentSlot::Text => {}
    }
    let next = live.composer_segments.with_untracked(|segs| {
        let idx = segs.iter().position(|s| s.id == target.seg_id)?;
        segs.get(idx + 1).map(|s| (s.id, s.entry_slot_from_top()))
    });
    if let Some((next_id, next_slot)) = next {
        request_slot_focus(live, next_id, next_slot, Some(0));
        return true;
    }
    false
}

/// Builds the ordered Tab focus cycle across all segments and block slots.
pub(super) fn composer_focus_order(segs: &[ComposerSegment]) -> Vec<FocusTarget> {
    let mut order = Vec::with_capacity(segs.len() * 2);
    for seg in segs {
        match seg.kind {
            ComposerSegmentKind::Text { .. } => {
                order.push(FocusTarget { seg_id: seg.id, slot: SegmentSlot::Text });
            }
            ComposerSegmentKind::Block { .. } => {
                order.push(FocusTarget { seg_id: seg.id, slot: SegmentSlot::BlockArgs });
                order.push(FocusTarget { seg_id: seg.id, slot: SegmentSlot::BlockBody });
            }
        }
    }
    order
}

/// Coordinates focusing the ACP composer's active/last-used/trailing input
/// when the ACP pane is clicked, its column becomes active, or the Rivet OS
/// window regains focus — without disturbing caret position or selection when
/// an input inside the composer already has focus.
#[derive(Clone)]
pub(super) struct ComposerFocus {
    pub(super) shell: Shell,
    pub(super) group: u64,
    pub(super) column_active: Memo<bool>,
    pub(super) hub: Option<crate::hub::Hub>,
    pub(super) focused_target: Signal<Option<FocusTarget>>,
    pub(super) requested_target: Rc<Cell<Option<FocusTarget>>>,
    pub(super) last_focused_target: Rc<Cell<Option<FocusTarget>>>,
    pub(super) target_refs: Rc<RefCell<HashMap<FocusTarget, ElementRef>>>,
    pub(super) segments: Signal<Vec<ComposerSegment>>,
    pub(super) pending_focus: Signal<Option<(u64, FocusTarget, Option<u32>)>>,
}

impl ComposerFocus {
    pub(super) fn new(
        shell: Shell,
        group: u64,
        column_active: Memo<bool>,
        hub: Option<crate::hub::Hub>,
        segments: Signal<Vec<ComposerSegment>>,
        pending_focus: Signal<Option<(u64, FocusTarget, Option<u32>)>>,
    ) -> Self {
        Self {
            shell,
            group,
            column_active,
            hub,
            focused_target: signal(None),
            requested_target: Rc::new(Cell::new(None)),
            last_focused_target: Rc::new(Cell::new(None)),
            target_refs: Rc::new(RefCell::new(HashMap::new())),
            segments,
            pending_focus,
        }
    }

    pub(super) fn register(&self, target: FocusTarget, input_ref: ElementRef) {
        self.target_refs.borrow_mut().insert(target, input_ref);
        let refs = self.target_refs.clone();
        let focused = self.focused_target;
        let requested = self.requested_target.clone();
        let last = self.last_focused_target.clone();
        cleanup(move || {
            refs.borrow_mut().remove(&target);
            if focused.try_get() == Some(Some(target)) {
                focused.try_set(None);
            }
            if requested.get() == Some(target) {
                requested.set(None);
            }
            if last.get() == Some(target) {
                last.set(None);
            }
        });
    }

    pub(super) fn clear_requested(&self) {
        self.requested_target.set(None);
    }

    pub(super) fn palette_focused(&self) -> bool {
        self.hub.is_some_and(|h| h.palette_focused.get_untracked())
    }

    pub(super) fn can_take_focus(&self) -> bool {
        self.column_active.get_untracked()
            && !self.shell.panes_overlay.get_untracked()
            && !self.palette_focused()
    }

    pub(super) fn note_requested(&self, target: FocusTarget) {
        if self.segments.with_untracked(|segs| segs.iter().any(|s| s.id == target.seg_id)) {
            self.requested_target.set(Some(target));
            self.last_focused_target.set(Some(target));
        }
    }

    pub(super) fn has_active_or_requested_focus(&self) -> bool {
        self.focused_target.get_untracked().is_some()
            || self.requested_target.get().is_some()
            || self.pending_focus.with_untracked(Option::is_some)
    }

    pub(super) fn on_target_focus(&self, target: FocusTarget) {
        self.requested_target.set(None);
        self.last_focused_target.set(Some(target));
        if !self.column_active.get_untracked() {
            self.shell.set_active_column(self.group);
        }
        if self.shell.focus_pending.get_untracked() {
            self.shell.focus_pending.set(false);
        }
    }

    pub(super) fn focus_target(&self, target: FocusTarget) {
        if !self.segments.with_untracked(|segs| segs.iter().any(|s| s.id == target.seg_id)) {
            return;
        }
        let was_active = self.column_active.get_untracked();
        let already_focused = self.focused_target.get_untracked() == Some(target);
        if already_focused {
            self.requested_target.set(None);
            self.last_focused_target.set(Some(target));
        } else {
            self.note_requested(target);
        }
        if !was_active {
            self.shell.set_active_column(self.group);
        }
        if self.shell.focus_pending.get_untracked() {
            self.shell.focus_pending.set(false);
        }
        if !was_active || !already_focused {
            let input_ref = self.target_refs.borrow().get(&target).copied();
            if let Some(input_ref) = input_ref {
                input_ref.focus();
            }
        }
    }

    pub(super) fn focus(&self) -> bool {
        let pending_target = self.pending_focus.with_untracked(|p| p.map(|(_, t, _)| t));
        let input_ref = {
            let refs = self.target_refs.borrow();
            let valid = |t: &FocusTarget| {
                refs.contains_key(t)
                    && self.segments.with_untracked(|segs| segs.iter().any(|s| s.id == t.seg_id))
            };
            if let Some(pt) = pending_target {
                refs.get(&pt).copied()
            } else {
                let target = self
                    .requested_target
                    .get()
                    .filter(valid)
                    .or_else(|| self.focused_target.get_untracked().filter(valid))
                    .or_else(|| self.last_focused_target.get().filter(valid))
                    .or_else(|| {
                        self.segments.with_untracked(|segs| {
                            segs.last().map(|s| FocusTarget {
                                seg_id: s.id,
                                slot: s.entry_slot_from_bottom(),
                            })
                        })
                    });
                target.and_then(|t| refs.get(&t).copied())
            }
        };
        if let Some(input_ref) = input_ref
            && input_ref.node().is_some()
        {
            input_ref.focus();
            return true;
        }
        false
    }
}

#[derive(Clone)]
pub(super) struct ComposerCtx {
    pub(super) shell: Shell,
    pub(super) id: u64,
    pub(super) live: LiveAgent,
    pub(super) composer_focus: ComposerFocus,
    pub(super) focused_target: Signal<Option<FocusTarget>>,
    pub(super) focused_selection: Signal<(usize, usize)>,
    pub(super) focused_visual: Signal<Option<(f32, f32, f32, f32)>>,
    pub(super) active_input: Rc<RefCell<Option<(FocusTarget, ActiveInput)>>>,
    pub(super) open: Memo<Option<SlashMenu>>,
    pub(super) sel: Signal<usize>,
    pub(super) dismissed: Signal<Option<usize>>,
    pub(super) mode_menu_open: Signal<bool>,
    pub(super) model_menu_open: Signal<bool>,
    pub(super) any_popover_open: Memo<bool>,
    pub(super) confirm_popover: Rc<dyn Fn()>,
    pub(super) permission_keys_active: Memo<bool>,
    pub(super) question_keys_active: Memo<bool>,
    pub(super) send_submit: Rc<dyn Fn()>,
    pub(super) accept_slash: Rc<dyn Fn(&SlashSuggestion)>,
    pub(super) handle_escape: Rc<dyn Fn()>,
    pub(super) semantic_blocks: Memo<Vec<crate::semantic_blocks::ResolvedSemanticBlock>>,
}

/// Sanitizes a native `CaretEvent` rect, guarding against AppKit's `visibleRect()`
/// fallback when `firstRectForCharacterRange` returns zero on an empty/unlaid-out range.
pub(super) fn sanitize_caret_bounds(c: &CaretEvent, font_size: f32) -> (f32, f32, f32) {
    let expected_h = (font_size * 1.45).max(12.0);
    let x = c.bounds.origin.x.0;
    let y = c.bounds.origin.y.0;
    let raw_h = c.bounds.size.height.0;
    let h = if raw_h <= 0.0 || raw_h > expected_h * 1.8 {
        expected_h
    } else {
        raw_h
    };
    (x, y, h)
}

/// Editable ordinary text segment inside the composer, preserving inline
/// `[Image #N]` / `[Note: ...]` / `[↗ ...]` pill rendering, Bolt block caret,
/// and `><tag> ` semantic block trigger detection.
pub(super) fn composer_text_segment(ctx: ComposerCtx, seg_id: u64, text_sig: Signal<String>) -> AnyElement {
    let target = FocusTarget { seg_id, slot: SegmentSlot::Text };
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
    let caret_at = signal((10.0_f32, 8.0_f32, (untracked(|| ctx.shell.font_size_tracked()) * 1.45).max(12.0)));
    let content_h = signal(0.0_f32);
    let force_sel = signal_with((0_u32, 0_u32), SignalEquals::Never);
    let input_ref = element_ref();
    ctx.composer_focus.register(target, input_ref);
    let composer_focus_on_focus = ctx.composer_focus.clone();
    let composer_focus_on_pending = ctx.composer_focus.clone();
    let composer_focus_on_down = ctx.composer_focus.clone();
    let composer_focus_on_press = ctx.composer_focus.clone();
    let has_blocks = move || segments.with(|s| s.len() > 1);
    let is_last = move || segments.with(|s| s.last().is_some_and(|last| last.id == seg_id));
    let height = signal(if segments.with_untracked(|s| s.len() > 1) { 36.0_f32 } else { 44.0_f32 });

    let use_overlay = computed(move || {
        if content_h.get() + 16.0 > 160.0 {
            return false;
        }
        let in_walk = parked_walk.with(Option::is_some);
        attachments.with(|list| {
            let links = link_tags_from_attachments(list);
            text_sig.with(|v| needs_tagged_overlay(v, &links, in_walk))
        })
    });

    let last_focus_seq = Rc::new(Cell::new(0_u64));
    let mount_focus = pending_focus.with_untracked(|p| match *p {
        Some((seq, t, offset)) if t == target => Some((seq, offset)),
        _ => None,
    });
    let auto_focus = if let Some((seq, offset)) = mount_focus {
        last_focus_seq.set(seq);
        pending_focus.set(None);
        let pos = offset.unwrap_or_else(|| text_sig.with_untracked(|t| utf16_of(t, t.len())));
        selection.set((pos as usize, pos as usize));
        force_sel.set((pos, pos));
        if ctx.composer_focus.can_take_focus() {
            ctx.composer_focus.note_requested(target);
            true
        } else {
            false
        }
    } else {
        false
    };

    {
        let last_focus_seq = last_focus_seq.clone();
        effect(move || {
            let Some((seq, t, offset)) = pending_focus.get() else {
                return;
            };
            if t != target || seq == last_focus_seq.get() {
                return;
            }
            last_focus_seq.set(seq);
            pending_focus.set(None);
            let pos = offset.unwrap_or_else(|| text_sig.with_untracked(|s| utf16_of(s, s.len())));
            selection.set((pos as usize, pos as usize));
            force_sel.set((pos, pos));
            if composer_focus_on_pending.can_take_focus() {
                composer_focus_on_pending.note_requested(target);
                input_ref.focus();
            }
        });
    }

    {
        let active_cleanup = ctx.active_input.clone();
        cleanup(move || {
            if active_cleanup.borrow().as_ref().is_some_and(|(t, _)| *t == target) {
                *active_cleanup.borrow_mut() = None;
            }
        });
    }

    let live_change = ctx.live.clone();
    let live_paste = ctx.live.clone();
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
    let focused_target = ctx.focused_target;
    let focused_selection = ctx.focused_selection;
    let focused_visual = ctx.focused_visual;
    let open = ctx.open;
    let sel = ctx.sel;
    let dismissed = ctx.dismissed;
    let mode_menu_open = ctx.mode_menu_open;
    let model_menu_open = ctx.model_menu_open;
    let any_popover_open = ctx.any_popover_open;
    let confirm_popover = ctx.confirm_popover.clone();
    let permission_keys_active = ctx.permission_keys_active;
    let question_keys_active = ctx.question_keys_active;

    view()
        .relative()
        .w_full()
        .overflow_hidden()
        .on_press_down(move |_: &PressEvent| composer_focus_on_down.note_requested(target))
        .on_press(move || composer_focus_on_press.focus_target(target))
        .child(when(move || use_overlay.get(), move || {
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
                    untracked(|| paint_tagged_text_composer(&v, sz, &links, in_walk))
                }))
        }))
        .child(block_caret(shell, text_sig, caret, caret_at, caret_focused, collapsed))
        .child(
            input()
                .element_ref(&input_ref)
                .multiline(true)
                .submit_behavior(SubmitBehavior::Submit)
                .paste_behavior(PasteBehavior::Report)
                .on_paste(move |ev: &PasteEvent| {
                    if prompt_nav.get_untracked().is_some() {
                        prompt_nav.set(None);
                    }
                    dismissed.set(None);
                    mode_menu_open.set(false);
                    model_menu_open.set(false);
                    sel.set(0);
                    let active = ActiveInput {
                        text: text_sig,
                        selection,
                        force_sel,
                    };
                    handle_paste_event(&live_paste, Some(&active), ev);
                    if focused_target.get_untracked() == Some(target) {
                        focused_selection.set(selection.get_untracked());
                    }
                })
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
                        focused_visual.set(None);
                        prune_removed_tags(&live_change);
                        return;
                    }
                    apply_link_aware_text_change(&live_change, text_sig, selection, force_sel, &prev, t, sel_before);
                    let cur_len = text_sig.with_untracked(|s| utf16_of(s, s.len()) as usize);
                    if cur_len == 0 {
                        let line_h = (untracked(|| shell.font_size_tracked()) * 1.45).max(12.0);
                        caret_at.set((10.0, 8.0, line_h));
                        selection.set((0, 0));
                        if focused_target.get_untracked() == Some(target) {
                            focused_selection.set((0, 0));
                            focused_visual.set(None);
                        }
                    } else {
                        let cur_sel = selection.get_untracked();
                        let clamped = (cur_sel.0.min(cur_len), cur_sel.1.min(cur_len));
                        if clamped != cur_sel {
                            selection.set(clamped);
                        }
                        if focused_target.get_untracked() == Some(target) {
                            focused_selection.set(clamped);
                        }
                    }
                })
                .on_submit(move |_: &str| {
                    if any_popover_open.get_untracked() {
                        confirm_popover();
                        return;
                    }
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
                    if permission_keys_active.get_untracked() {
                        activate_permission_cursor(shell, id, &live_submit);
                        return;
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
                    let cur_len = text_sig.with_untracked(|s| utf16_of(s, s.len()) as usize);
                    let cur_sel = selection.get_untracked();
                    let clamped = (cur_sel.0.min(cur_len), cur_sel.1.min(cur_len));
                    if clamped != cur_sel {
                        selection.set(clamped);
                    }
                    if cur_len == 0 {
                        let line_h = (untracked(|| shell.font_size_tracked()) * 1.45).max(12.0);
                        caret_at.set((10.0, 8.0, line_h));
                    }
                    focused_target.set(Some(target));
                    focused_selection.set(clamped);
                    focused_visual.set(None);
                    *active_on_focus.borrow_mut() = Some((
                        target,
                        ActiveInput {
                            text: text_sig,
                            selection,
                            force_sel,
                        },
                    ));
                    composer_focus_on_focus.on_target_focus(target);
                })
                .on_blur(move || {
                    focused.set(false);
                    if focused_target.get_untracked() == Some(target) {
                        focused_target.set(None);
                        focused_visual.set(None);
                    }
                    if active_on_blur.borrow().as_ref().is_some_and(|(t, _)| *t == target) {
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
                    if focused_target.get_untracked() == Some(target) {
                        focused_selection.set(range);
                    }
                    collapsed.set(s.start == s.end);
                    sel.set(0);
                })
                .selected_range(move || force_sel.get())
                .on_caret_move(move |c: &CaretEvent| {
                    let (x, y, h) = sanitize_caret_bounds(c, untracked(|| shell.font_size_tracked()));
                    caret_at.set((x, y, h));
                    if focused_target.get_untracked() == Some(target) {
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
                    if focused_target.get_untracked() == Some(target) {
                        focused_visual.update(|v| {
                            if let Some((_, _, ch, _)) = v {
                                *ch = s.height.0;
                            }
                        });
                    }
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
                            _ => "Continue typing or >tag…",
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
                .text_color(move || if use_overlay.get() { rgba(0xffffff00) } else { rgb(FG) })
                .font_family(terminals::font_family())
                .text_size(move || px(shell.font_size_tracked()))
                .px(px(10.0))
                .py(px(8.0))
                .w_full()
                .h(move || px(height.get())),
        )
        .into_element()
}

/// Editable semantic block card inside the composer (`><tag> ` → card with an
/// editable tag name, inline header args field, and multiline body).
/// Serialized client-side as `<tag>content</tag>` or `<tag args="...">content</tag>`,
/// and expanded on send when `tag` matches a configured or auto-discovered skill.
pub(super) fn composer_semantic_card(
    ctx: ComposerCtx,
    seg_id: u64,
    tag_sig: Signal<String>,
    args_sig: Signal<String>,
    content: Signal<String>,
) -> AnyElement {
    let tag_target = FocusTarget { seg_id, slot: SegmentSlot::BlockTag };
    let args_target = FocusTarget { seg_id, slot: SegmentSlot::BlockArgs };
    let body_target = FocusTarget { seg_id, slot: SegmentSlot::BlockBody };
    let attachments = ctx.live.attachments;
    let pending_focus = ctx.live.pending_focus;
    let prompt_nav = ctx.live.prompt_nav;
    let semantic_blocks = ctx.semantic_blocks;

    let matched_skill = computed(move || {
        let cur_tag = tag_sig.get();
        let trimmed = cur_tag.trim();
        if trimmed.is_empty() {
            return None;
        }
        semantic_blocks.with(|list| {
            list.iter()
                .find(|b| b.enabled && b.tag.eq_ignore_ascii_case(trimmed))
                .cloned()
        })
    });
    let is_secret = computed(move || crate::secrets::is_secret_tag(&tag_sig.get()));

    // Tag input state
    let tag_sel = signal((0_usize, 0_usize));
    let tag_force_sel = signal_with((0_u32, 0_u32), SignalEquals::Never);
    let tag_ref = element_ref();
    ctx.composer_focus.register(tag_target, tag_ref);

    // Args input state
    let args_sel = signal((0_usize, 0_usize));
    let args_force_sel = signal_with((0_u32, 0_u32), SignalEquals::Never);
    let args_ref = element_ref();
    ctx.composer_focus.register(args_target, args_ref);

    // Body input state
    let body_sel = signal((0_usize, 0_usize));
    let body_force_sel = signal_with((0_u32, 0_u32), SignalEquals::Never);
    let body_ref = element_ref();
    ctx.composer_focus.register(body_target, body_ref);
    let content_h = signal(0.0_f32);
    let height = signal(34.0_f32);

    let body_use_overlay = computed(move || {
        if content_h.get() + 12.0 > 140.0 {
            return false;
        }
        attachments.with(|list| {
            let links = link_tags_from_attachments(list);
            content.with(|v| needs_tagged_overlay(v, &links, false))
        })
    });

    let last_focus_seq = Rc::new(Cell::new(0_u64));
    let mount_focus = pending_focus.with_untracked(|p| match *p {
        Some((seq, t, offset)) if t.seg_id == seg_id => Some((seq, t.slot, offset)),
        _ => None,
    });
    let mut tag_auto_focus = false;
    let mut args_auto_focus = false;
    let mut body_auto_focus = false;
    if let Some((seq, slot, offset)) = mount_focus {
        last_focus_seq.set(seq);
        pending_focus.set(None);
        let allow_focus = ctx.composer_focus.can_take_focus();
        match slot {
            SegmentSlot::BlockTag => {
                let pos = offset.unwrap_or_else(|| tag_sig.with_untracked(|t| utf16_of(t, t.len())));
                tag_sel.set((pos as usize, pos as usize));
                tag_force_sel.set((pos, pos));
                if allow_focus {
                    ctx.composer_focus.note_requested(tag_target);
                    tag_auto_focus = true;
                }
            }
            SegmentSlot::BlockArgs => {
                let pos = offset.unwrap_or_else(|| args_sig.with_untracked(|t| utf16_of(t, t.len())));
                args_sel.set((pos as usize, pos as usize));
                args_force_sel.set((pos, pos));
                if allow_focus {
                    ctx.composer_focus.note_requested(args_target);
                    args_auto_focus = true;
                }
            }
            _ => {
                let pos = offset.unwrap_or_else(|| content.with_untracked(|t| utf16_of(t, t.len())));
                body_sel.set((pos as usize, pos as usize));
                body_force_sel.set((pos, pos));
                if allow_focus {
                    ctx.composer_focus.note_requested(body_target);
                    body_auto_focus = true;
                }
            }
        }
    }

    {
        let last_focus_seq = last_focus_seq.clone();
        let composer_focus_pending = ctx.composer_focus.clone();
        effect(move || {
            let Some((seq, t, offset)) = pending_focus.get() else {
                return;
            };
            if t.seg_id != seg_id || seq == last_focus_seq.get() {
                return;
            }
            last_focus_seq.set(seq);
            pending_focus.set(None);
            let allow_focus = composer_focus_pending.can_take_focus();
            match t.slot {
                SegmentSlot::BlockTag => {
                    let pos = offset.unwrap_or_else(|| tag_sig.with_untracked(|s| utf16_of(s, s.len())));
                    tag_sel.set((pos as usize, pos as usize));
                    tag_force_sel.set((pos, pos));
                    if allow_focus {
                        composer_focus_pending.note_requested(tag_target);
                        tag_ref.focus();
                    }
                }
                SegmentSlot::BlockArgs => {
                    let pos = offset.unwrap_or_else(|| args_sig.with_untracked(|s| utf16_of(s, s.len())));
                    args_sel.set((pos as usize, pos as usize));
                    args_force_sel.set((pos, pos));
                    if allow_focus {
                        composer_focus_pending.note_requested(args_target);
                        args_ref.focus();
                    }
                }
                _ => {
                    let pos = offset.unwrap_or_else(|| content.with_untracked(|s| utf16_of(s, s.len())));
                    body_sel.set((pos as usize, pos as usize));
                    body_force_sel.set((pos, pos));
                    if allow_focus {
                        composer_focus_pending.note_requested(body_target);
                        body_ref.focus();
                    }
                }
            }
        });
    }

    {
        let active_cleanup = ctx.active_input.clone();
        cleanup(move || {
            if active_cleanup.borrow().as_ref().is_some_and(|(t, _)| t.seg_id == seg_id) {
                *active_cleanup.borrow_mut() = None;
            }
        });
    }

    let composer_focus_on_down = ctx.composer_focus.clone();
    let composer_focus_on_card = ctx.composer_focus.clone();
    let composer_focus_tag_focus = ctx.composer_focus.clone();
    let composer_focus_args_focus = ctx.composer_focus.clone();
    let composer_focus_body_focus = ctx.composer_focus.clone();

    let live_tag_change = ctx.live.clone();
    let live_tag_paste = ctx.live.clone();
    let live_tag_submit = ctx.live.clone();
    let live_tag_key = ctx.live.clone();
    let live_args_paste = ctx.live.clone();
    let live_args_submit = ctx.live.clone();
    let live_args_key = ctx.live.clone();
    let live_body_change = ctx.live.clone();
    let live_body_paste = ctx.live.clone();
    let live_remove_btn = ctx.live.clone();
    let live_body_key = ctx.live.clone();
    let live_body_submit = ctx.live.clone();
    let active_on_tag_focus = ctx.active_input.clone();
    let active_on_tag_blur = ctx.active_input.clone();
    let active_on_args_focus = ctx.active_input.clone();
    let active_on_args_blur = ctx.active_input.clone();
    let active_on_body_focus = ctx.active_input.clone();
    let active_on_body_blur = ctx.active_input.clone();
    let send_submit = ctx.send_submit.clone();
    let handle_escape_tag = ctx.handle_escape.clone();
    let handle_escape_args = ctx.handle_escape.clone();
    let handle_escape_body = ctx.handle_escape.clone();
    let shell = ctx.shell;
    let id = ctx.id;
    let focused_target = ctx.focused_target;
    let focused_selection = ctx.focused_selection;
    let focused_visual = ctx.focused_visual;
    let mode_menu_open = ctx.mode_menu_open;
    let model_menu_open = ctx.model_menu_open;

    let tag_width = move || {
        let label = tag_sig.get();
        let sample = if label.is_empty() { "tag" } else { label.as_str() };
        let measured = measure_text(&format!("11px {}", terminals::font_family()), sample).0;
        (measured + 10.0).clamp(28.0, 220.0)
    };

    view()
        .w_full()
        .rounded(px(8.0))
        .overflow_hidden()
        .bg(rgb(SEMANTIC_CARD_BG))
        .border_1()
        .border_color(move || {
            if is_secret.get() {
                Hsla::from(warning()).opacity(0.45)
            } else {
                rgba(0x00000000).into()
            }
        })
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.0))
                .px(px(10.0))
                .pt(px(6.0))
                .pb(px(2.0))
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(when(
                            move || is_secret.get(),
                            || {
                                text("🔒")
                                    .text_size(px(11.0))
                                    .flex_shrink_0()
                            },
                        ))
                        .child(
                            input()
                                .element_ref(&tag_ref)
                                .multiline(false)
                                .submit_behavior(SubmitBehavior::Submit)
                                .paste_behavior(PasteBehavior::Report)
                                .on_paste(move |ev: &PasteEvent| {
                                    if prompt_nav.get_untracked().is_some() {
                                        prompt_nav.set(None);
                                    }
                                    mode_menu_open.set(false);
                                    model_menu_open.set(false);
                                    if !ev.files.is_empty() || !ev.uris.is_empty() {
                                        handle_paste_event(&live_tag_paste, None, ev);
                                        return;
                                    }
                                    let cleaned: String = ev
                                        .text
                                        .chars()
                                        .filter(|c| !c.is_whitespace() && !matches!(c, '<' | '>'))
                                        .collect();
                                    if !cleaned.is_empty() {
                                        let cur = tag_sel.get_untracked();
                                        insert_text_at_selection(tag_sig, cur, tag_sel, tag_force_sel, &cleaned);
                                        if focused_target.get_untracked() == Some(tag_target) {
                                            focused_selection.set(tag_sel.get_untracked());
                                        }
                                    }
                                })
                                .value(move || tag_sig.get())
                                .on_change(move |raw: &str| {
                                    if prompt_nav.get_untracked().is_some() {
                                        prompt_nav.set(None);
                                    }
                                    mode_menu_open.set(false);
                                    model_menu_open.set(false);
                                    let had_space = raw.contains(char::is_whitespace);
                                    let cleaned: String = raw
                                        .chars()
                                        .filter(|c| !c.is_whitespace() && !matches!(c, '<' | '>'))
                                        .collect();
                                    tag_sig.set(cleaned.clone());
                                    let len = utf16_of(&cleaned, cleaned.len()) as usize;
                                    let cur = tag_sel.get_untracked();
                                    let clamped = (cur.0.min(len), cur.1.min(len));
                                    tag_sel.set(clamped);
                                    if focused_target.get_untracked() == Some(tag_target) {
                                        focused_selection.set(clamped);
                                    }
                                    if had_space && !cleaned.is_empty() {
                                        request_slot_focus(&live_tag_change, seg_id, SegmentSlot::BlockArgs, Some(0));
                                    }
                                })
                                .on_submit(move |_: &str| {
                                    request_slot_focus(&live_tag_submit, seg_id, SegmentSlot::BlockBody, Some(0));
                                })
                                .on_focus(move || {
                                    if prompt_nav.get_untracked().is_some() {
                                        prompt_nav.set(None);
                                    }
                                    let len = tag_sig.with_untracked(|s| utf16_of(s, s.len()) as usize);
                                    let cur = tag_sel.get_untracked();
                                    let clamped = (cur.0.min(len), cur.1.min(len));
                                    tag_sel.set(clamped);
                                    focused_target.set(Some(tag_target));
                                    focused_selection.set(clamped);
                                    focused_visual.set(None);
                                    *active_on_tag_focus.borrow_mut() = Some((
                                        tag_target,
                                        ActiveInput {
                                            text: tag_sig,
                                            selection: tag_sel,
                                            force_sel: tag_force_sel,
                                        },
                                    ));
                                    composer_focus_tag_focus.on_target_focus(tag_target);
                                })
                                .on_blur(move || {
                                    if focused_target.get_untracked() == Some(tag_target) {
                                        focused_target.set(None);
                                        focused_visual.set(None);
                                    }
                                    if active_on_tag_blur.borrow().as_ref().is_some_and(|(t, _)| *t == tag_target) {
                                        *active_on_tag_blur.borrow_mut() = None;
                                    }
                                })
                                .on_selection_change(move |s: &Selection| {
                                    let range = (s.start as usize, s.end as usize);
                                    tag_sel.set(range);
                                    if focused_target.get_untracked() == Some(tag_target) {
                                        focused_selection.set(range);
                                    }
                                })
                                .selected_range(move || tag_force_sel.get())
                                .on_key_press(move |key: &str| match key {
                                    "Escape" => handle_escape_tag(),
                                    "Backspace" if tag_sig.with_untracked(String::is_empty) => {
                                        remove_semantic_block(&live_tag_key, seg_id);
                                    }
                                    _ => {}
                                })
                                .auto_focus(tag_auto_focus)
                                .auto_correct(false)
                                .auto_capitalize(AutoCapitalize::None)
                                .placeholder("tag")
                                .placeholder_color(rgba(0xffffff44))
                                .text_color(move || {
                                    if is_secret.get() {
                                        Hsla::from(warning())
                                    } else {
                                        Hsla::from(rgb(theme::current().vars.accent))
                                    }
                                })
                                .caret_color(move || if prompt_nav.get().is_some() { rgba(0xffffff00) } else { rgb(FG) })
                                .selection_color(rgba(0xffffff40))
                                .font_family(terminals::font_family())
                                .text_size(px(11.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .flex_shrink_0()
                                .w(move || px(tag_width()))
                                .h(px(18.0)),
                        )
                        .child(dynamic(move || {
                            let skill = matched_skill.get()?;
                            let secret_badge = skill.source == crate::semantic_blocks::SemanticBlockSource::BuiltIn
                                && crate::secrets::is_secret_tag(&skill.tag);
                            let badge = skill.source.badge();
                            let desc = skill.description.clone();
                            let mut pill = view()
                                .flex_shrink_0()
                                .rounded_full()
                                .px(px(6.0))
                                .py(px(1.0))
                                .bg(move || {
                                    if secret_badge {
                                        Hsla::from(warning()).opacity(0.20)
                                    } else {
                                        Hsla::from(rgb(theme::current().vars.accent)).opacity(0.18)
                                    }
                                })
                                .child(
                                    text(badge)
                                        .font_family(terminals::font_family())
                                        .text_size(px(9.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(move || {
                                            if secret_badge {
                                                Hsla::from(warning())
                                            } else {
                                                Hsla::from(rgb(theme::current().vars.accent))
                                            }
                                        }),
                                );
                            if !desc.is_empty() {
                                pill = pill.tooltip(
                                    view()
                                        .max_w(px(340.0))
                                        .px_2()
                                        .py_1()
                                        .rounded(px(4.0))
                                        .border_1()
                                        .border_color(move || Hsla::from(rgb(theme::current().vars.border)))
                                        .bg(move || Hsla::from(rgb(theme::current().vars.bg_widget)))
                                        .child(
                                            text(desc)
                                                .text_size(px(11.0))
                                                .text_color(move || Hsla::from(rgb(theme::current().vars.fg))),
                                        )
                                        .into_element(),
                                );
                            }
                            Some(pill.into_element())
                        }))
                        .child(
                            input()
                                .element_ref(&args_ref)
                                .multiline(false)
                                .submit_behavior(SubmitBehavior::Submit)
                                .paste_behavior(PasteBehavior::Report)
                                .on_paste(move |ev: &PasteEvent| {
                                    if prompt_nav.get_untracked().is_some() {
                                        prompt_nav.set(None);
                                    }
                                    mode_menu_open.set(false);
                                    model_menu_open.set(false);
                                    if !ev.files.is_empty() || !ev.uris.is_empty() {
                                        handle_paste_event(&live_args_paste, None, ev);
                                        return;
                                    }
                                    let flat = ev.text.replace("\r\n", " ").replace(['\n', '\r'], " ");
                                    if !flat.is_empty() {
                                        let cur = args_sel.get_untracked();
                                        insert_text_at_selection(args_sig, cur, args_sel, args_force_sel, &flat);
                                        if focused_target.get_untracked() == Some(args_target) {
                                            focused_selection.set(args_sel.get_untracked());
                                        }
                                    }
                                })
                                .value(move || args_sig.get())
                                .on_change(move |t: &str| {
                                    if prompt_nav.get_untracked().is_some() {
                                        prompt_nav.set(None);
                                    }
                                    mode_menu_open.set(false);
                                    model_menu_open.set(false);
                                    args_sig.set(t.to_owned());
                                    let len = utf16_of(t, t.len()) as usize;
                                    let cur = args_sel.get_untracked();
                                    let clamped = (cur.0.min(len), cur.1.min(len));
                                    args_sel.set(clamped);
                                    if focused_target.get_untracked() == Some(args_target) {
                                        focused_selection.set(clamped);
                                    }
                                })
                                .on_submit(move |_: &str| {
                                    // Enter from header args drops into the semantic block body.
                                    request_slot_focus(&live_args_submit, seg_id, SegmentSlot::BlockBody, Some(0));
                                })
                                .on_focus(move || {
                                    if prompt_nav.get_untracked().is_some() {
                                        prompt_nav.set(None);
                                    }
                                    let len = args_sig.with_untracked(|s| utf16_of(s, s.len()) as usize);
                                    let cur = args_sel.get_untracked();
                                    let clamped = (cur.0.min(len), cur.1.min(len));
                                    args_sel.set(clamped);
                                    focused_target.set(Some(args_target));
                                    focused_selection.set(clamped);
                                    focused_visual.set(None);
                                    *active_on_args_focus.borrow_mut() = Some((
                                        args_target,
                                        ActiveInput {
                                            text: args_sig,
                                            selection: args_sel,
                                            force_sel: args_force_sel,
                                        },
                                    ));
                                    composer_focus_args_focus.on_target_focus(args_target);
                                })
                                .on_blur(move || {
                                    if focused_target.get_untracked() == Some(args_target) {
                                        focused_target.set(None);
                                        focused_visual.set(None);
                                    }
                                    if active_on_args_blur.borrow().as_ref().is_some_and(|(t, _)| *t == args_target) {
                                        *active_on_args_blur.borrow_mut() = None;
                                    }
                                })
                                .on_selection_change(move |s: &Selection| {
                                    let range = (s.start as usize, s.end as usize);
                                    args_sel.set(range);
                                    if focused_target.get_untracked() == Some(args_target) {
                                        focused_selection.set(range);
                                    }
                                })
                                .selected_range(move || args_force_sel.get())
                                .on_key_press(move |key: &str| match key {
                                    "Escape" => handle_escape_args(),
                                    "Backspace" if args_sig.with_untracked(String::is_empty) => {
                                        // Backspace on empty header args jumps into the tag so it can be edited directly.
                                        request_slot_focus(&live_args_key, seg_id, SegmentSlot::BlockTag, None);
                                    }
                                    _ => {}
                                })
                                .auto_focus(args_auto_focus)
                                .auto_correct(false)
                                .auto_capitalize(AutoCapitalize::None)
                                .placeholder(move || {
                                    matched_skill
                                        .get()
                                        .and_then(|s| s.args_placeholder)
                                        .unwrap_or_else(|| "args…".to_owned())
                                })
                                .placeholder_color(rgba(0xffffff38))
                                .text_color(muted())
                                .caret_color(move || if prompt_nav.get().is_some() { rgba(0xffffff00) } else { rgb(FG) })
                                .selection_color(rgba(0xffffff40))
                                .font_family(terminals::font_family())
                                .text_size(px(11.0))
                                .flex_1()
                                .min_w(px(40.0))
                                .h(px(18.0)),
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
                .on_press_down(move |_: &PressEvent| composer_focus_on_down.note_requested(body_target))
                .on_press(move || composer_focus_on_card.focus_target(body_target))
                .child(when(move || body_use_overlay.get(), move || {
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
                            untracked(|| paint_tagged_text_composer(&v, sz, &links, false))
                        }))
                }))
                .child(
                    input()
                        .element_ref(&body_ref)
                        .multiline(true)
                        .submit_behavior(SubmitBehavior::Submit)
                        .paste_behavior(PasteBehavior::Report)
                        .on_paste(move |ev: &PasteEvent| {
                            if prompt_nav.get_untracked().is_some() {
                                prompt_nav.set(None);
                            }
                            mode_menu_open.set(false);
                            model_menu_open.set(false);
                            let active = ActiveInput {
                                text: content,
                                selection: body_sel,
                                force_sel: body_force_sel,
                            };
                            handle_paste_event(&live_body_paste, Some(&active), ev);
                            if focused_target.get_untracked() == Some(body_target) {
                                focused_selection.set(body_sel.get_untracked());
                            }
                        })
                        .value(move || content.get())
                        .on_change(move |t: &str| {
                            if prompt_nav.get_untracked().is_some() {
                                prompt_nav.set(None);
                            }
                            let prev = content.get_untracked();
                            let sel_before = body_sel.get_untracked();
                            mode_menu_open.set(false);
                            model_menu_open.set(false);
                            apply_link_aware_text_change(
                                &live_body_change,
                                content,
                                body_sel,
                                body_force_sel,
                                &prev,
                                t,
                                sel_before,
                            );
                            let cur_len = content.with_untracked(|s| utf16_of(s, s.len()) as usize);
                            let cur_sel = body_sel.get_untracked();
                            let clamped = (cur_sel.0.min(cur_len), cur_sel.1.min(cur_len));
                            if clamped != cur_sel {
                                body_sel.set(clamped);
                            }
                            if focused_target.get_untracked() == Some(body_target) {
                                focused_selection.set(clamped);
                                if cur_len == 0 {
                                    focused_visual.set(None);
                                }
                            }
                        })
                        .on_submit(move |_: &str| {
                            if prompt_nav.get_untracked().is_some() {
                                activate_prompt_nav(shell, id, &live_body_submit);
                                return;
                            }
                            send_submit();
                        })
                        .on_focus(move || {
                            if prompt_nav.get_untracked().is_some() {
                                prompt_nav.set(None);
                            }
                            let cur_len = content.with_untracked(|s| utf16_of(s, s.len()) as usize);
                            let cur_sel = body_sel.get_untracked();
                            let clamped = (cur_sel.0.min(cur_len), cur_sel.1.min(cur_len));
                            if clamped != cur_sel {
                                body_sel.set(clamped);
                            }
                            focused_target.set(Some(body_target));
                            focused_selection.set(clamped);
                            focused_visual.set(None);
                            *active_on_body_focus.borrow_mut() = Some((
                                body_target,
                                ActiveInput {
                                    text: content,
                                    selection: body_sel,
                                    force_sel: body_force_sel,
                                },
                            ));
                            composer_focus_body_focus.on_target_focus(body_target);
                        })
                        .on_blur(move || {
                            if focused_target.get_untracked() == Some(body_target) {
                                focused_target.set(None);
                                focused_visual.set(None);
                            }
                            if active_on_body_blur.borrow().as_ref().is_some_and(|(t, _)| *t == body_target) {
                                *active_on_body_blur.borrow_mut() = None;
                            }
                        })
                        .on_selection_change(move |s: &Selection| {
                            let range = (s.start as usize, s.end as usize);
                            body_sel.set(range);
                            if prompt_nav.get_untracked().is_some() {
                                prompt_nav.set(None);
                            }
                            if focused_target.get_untracked() == Some(body_target) {
                                focused_selection.set(range);
                            }
                        })
                        .selected_range(move || body_force_sel.get())
                        .on_caret_move(move |c: &CaretEvent| {
                            let (_, y, h) = sanitize_caret_bounds(c, untracked(|| shell.font_size_tracked()));
                            if focused_target.get_untracked() == Some(body_target) {
                                focused_visual.set(Some((y, h, content_h.get_untracked(), 2.0)));
                            }
                        })
                        .on_key_press(move |key: &str| match key {
                            "Escape" => handle_escape_body(),
                            "Backspace" if content.with_untracked(String::is_empty) => {
                                if args_sig.with_untracked(String::is_empty) {
                                    remove_semantic_block(&live_body_key, seg_id);
                                } else {
                                    request_slot_focus(&live_body_key, seg_id, SegmentSlot::BlockArgs, None);
                                }
                            }
                            _ => {}
                        })
                        .on_content_size_change(move |s: &Size<Points>| {
                            content_h.set(s.height.0);
                            if focused_target.get_untracked() == Some(body_target) {
                                focused_visual.update(|v| {
                                    if let Some((_, _, ch, _)) = v {
                                        *ch = s.height.0;
                                    }
                                });
                            }
                            height.set((s.height.0 + 12.0).clamp(34.0, 140.0));
                        })
                        .auto_focus(body_auto_focus)
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .placeholder(move || {
                            if let Some(custom) = matched_skill.get().and_then(|s| s.placeholder) {
                                return custom;
                            }
                            let t = tag_sig.get();
                            if t.trim().is_empty() {
                                "Write block…".to_owned()
                            } else {
                                format!("Write {}…", t.trim())
                            }
                        })
                        .placeholder_color(rgba(0xffffff55))
                        .text_color(move || if body_use_overlay.get() { rgba(0xffffff00) } else { rgb(FG) })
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
        .child(when(
            move || is_secret.get(),
            move || {
                view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(10.0))
                    .py(px(5.0))
                    .bg(Hsla::from(warning()).opacity(0.08))
                    .border_t_1()
                    .border_color(Hsla::from(warning()).opacity(0.20))
                    .child(
                        text("AI will know this secret exists, but will never see its value.")
                            .text_size(px(10.5))
                            .text_color(warning()),
                    )
                    .child(dynamic(move || {
                        let raw = content.get();
                        if raw.trim().is_empty() {
                            return None;
                        }
                        let kind = crate::secrets::detect_kind(&raw);
                        Some(
                            text(kind.badge())
                                .font_family(terminals::font_family())
                                .text_size(px(9.5))
                                .px(px(5.0))
                                .py(px(1.0))
                                .rounded(px(4.0))
                                .bg(Hsla::from(warning()).opacity(0.16))
                                .text_color(warning()),
                        )
                    }))
            },
        ))
        .into_element()
}


/// Dismissible config-change banner shown above the composer when `mcp.json` on
/// disk diverges from the MCP servers this ACP session was spawned with (#13).
pub(super) fn mcp_drift_banner(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let spawned_sig = live.spawned_mcp_servers;
    let dismissed_rev = live.mcp_drift_dismissed_rev;
    let status = live.status;
    let harness = live.harness.clone();
    dynamic(move || {
        if matches!(status.get(), AgentStatus::Starting | AgentStatus::Exited) {
            return None;
        }
        let rev = crate::mcp::config::tracked_rev();
        if dismissed_rev.get() == rev {
            return None;
        }
        let spawned = spawned_sig.get();
        let disk = mcp_servers_for_tab(id, &harness);
        if !crate::mcp::config::servers_differ(&spawned, &disk) {
            return None;
        }
        let live_reload = live.clone();
        Some(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .px(px(12.0))
                .py(px(7.0))
                .rounded(px(RADIUS))
                .bg(rgba(0x00000059))
                .border_1()
                .border_color(rgba(0xffffff14))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(7.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(view().w(px(6.0)).h(px(6.0)).rounded_full().bg(warning()).flex_shrink_0())
                        .child(
                            text("MCP config changed — reload session to apply")
                                .min_w(px(0.0))
                                .number_of_lines(1)
                                .text_size(px(11.5))
                                .text_color(muted()),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .flex_shrink_0()
                        .child(
                            view()
                                .px(px(8.0))
                                .py(px(3.0))
                                .rounded(px(6.0))
                                .bg(rgba(0xffffff14))
                                .hover(|s| s.bg(rgba(0xffffff24)))
                                .cursor_pointer()
                                .on_press(move || reload_session(shell, id, &live_reload, None))
                                .child(
                                    text("Reload")
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(rgb(FG)),
                                ),
                        )
                        .child(
                            text("×")
                                .px_1()
                                .text_size(px(12.0))
                                .text_color(faint())
                                .hover(|s| s.text_color(rgb(FG)))
                                .cursor_pointer()
                                .on_press(move || dismissed_rev.set(rev)),
                        ),
                ),
        )
    })
}

fn composer_popover_shell(composer_h: Signal<f32>, max_w: f32) -> View {
    view()
        .absolute()
        .bottom(move || px(composer_h.get() + 6.0))
        .left_0()
        .right_0()
        .max_w(px(max_w))
        .rounded(px(RADIUS))
        .overflow_hidden()
        .bg(move || ui_theme().popover)
        .border_1()
        .border_color(move || ui_theme().border)
}

fn popover_row_bg(idx: usize, active: bool, cursor: Signal<usize>) -> AdaptiveColor {
    if cursor.get() == idx {
        ui_theme().accent
    } else if active {
        rgba(0xffffff0d).into()
    } else {
        ui_theme().popover.opacity(0.0)
    }
}

fn popover_option_inner(
    idx: usize,
    active: bool,
    cursor: Signal<usize>,
    check_color: impl Fn() -> Rgba + 'static,
    name: String,
    desc: Option<String>,
) -> (Text, View) {
    let mut body = view()
        .flex_1()
        .min_w(px(0.0))
        .gap(px(2.0))
        .child(
            text(name)
                .text_xs()
                .font_weight(if active { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .text_color(move || if active || cursor.get() == idx { rgb(FG) } else { muted() }),
        );
    if let Some(d) = desc {
        body = body.child(text(d).text_size(px(10.0)).text_color(move || ui_theme().muted_foreground));
    }
    let check = text(if active { "✓" } else { " " })
        .w(px(12.0))
        .flex_shrink_0()
        .text_size(px(11.0))
        .font_weight(FontWeight::BOLD)
        .text_color(check_color);
    (check, body)
}

fn popover_option_row(
    idx: usize,
    active: bool,
    cursor: Signal<usize>,
    name: String,
    desc: Option<String>,
    on_pick: impl Fn() + 'static,
) -> View {
    let (check, body) = popover_option_inner(
        idx,
        active,
        cursor,
        move || rgb(theme::current().vars.accent),
        name,
        desc,
    );
    view()
        .w_full()
        .flex_row()
        .items_center()
        .gap_2()
        .px_3()
        .py(px(7.0))
        .cursor_pointer()
        .bg(move || popover_row_bg(idx, active, cursor))
        .on_mouse_enter(move |_: &_| cursor.set(idx))
        .on_press_down(on_pick)
        .child(check)
        .child(body)
}

fn selector_chip(
    glyph: &'static str,
    label: impl IntoReactive<SharedString>,
    tone: Rgba,
    is_open: impl Fn() -> bool + 'static,
    status: Signal<AgentStatus>,
    on_press: impl Fn() + 'static,
) -> View {
    let enabled = move || !matches!(status.get(), AgentStatus::Starting | AgentStatus::Exited);
    view()
        .flex_row()
        .items_center()
        .gap_1()
        .min_w(px(0.0))
        .rounded_full()
        .px_2()
        .py(px(4.0))
        .bg(move || if is_open() { rgba(0xffffff38) } else { rgba(0xffffff24) })
        .hover(|s| s.bg(rgba(0xffffff33)))
        .cursor_pointer()
        .opacity(move || if enabled() { 1.0_f32 } else { 0.5_f32 })
        .on_press(move || {
            if !matches!(status.get_untracked(), AgentStatus::Starting | AgentStatus::Exited) {
                on_press();
            }
        })
        .child(text(glyph).flex_shrink(0.0).text_size(px(10.0)).text_color(tone))
        .child(
            text(label)
                .min_w(px(0.0))
                .number_of_lines(1)
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(tone),
        )
}

pub(super) fn composer(
    shell: Shell,
    id: u64,
    live: LiveAgent,
    composer_focus: ComposerFocus,
) -> impl IntoElement {
    let composer_h = signal(88.0_f32);
    let focused_target = composer_focus.focused_target;
    let column_active = composer_focus.column_active;
    let focused_selection = signal((0_usize, 0_usize));
    let focused_visual = signal(None::<(f32, f32, f32, f32)>);
    let active_input: Rc<RefCell<Option<(FocusTarget, ActiveInput)>>> = Rc::new(RefCell::new(None));
    let sel = signal(0_usize);
    let dismissed = signal(None::<usize>);

    let agent_name = live.agent_name;
    let model = live.model;
    let models = live.models;
    let modes = live.modes;
    let config_options = live.config_options;
    let usage = live.usage;
    let mode_menu_open = signal(false);
    let model_menu_open = signal(false);
    let mcp_menu_open = signal(false);
    let active_config_menu: Signal<Option<String>> = signal(None);
    let popover_cursor = signal(0_usize);
    let model_filter = signal(String::new());
    let any_popover_open = computed(move || {
        mode_menu_open.get()
            || model_menu_open.get()
            || mcp_menu_open.get()
            || active_config_menu.with(Option::is_some)
    });
    let close_popovers = move || {
        mode_menu_open.set(false);
        model_menu_open.set(false);
        mcp_menu_open.set(false);
        active_config_menu.set(None);
        model_filter.set(String::new());
    };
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
    let cwd_for_semantic_blocks = live.cwd.clone();
    let branch_live = live.clone();
    let hub_ctx = use_context::<crate::hub::Hub>();
    let semantic_blocks = computed(move || {
        let _rev = crate::semantic_blocks::tracked_rev();
        crate::semantic_blocks::resolve_all(Some(&cwd_for_semantic_blocks), false)
    });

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

    let any_focused = computed(move || {
        focused_target.get().is_some()
            && column_active.get()
            && !hub_ctx.is_some_and(|h| h.palette_focused.get())
    });
    let has_blocks = computed(move || {
        segments.with(|segs| {
            segs.len() > 1 || segs.iter().any(|s| matches!(s.kind, ComposerSegmentKind::Block { .. }))
        })
    });

    // Lazily populated workspace file list for rich `@` file mentions (#10).
    let mention_files: Signal<Vec<String>> = signal(Vec::new());
    let mention_files_loaded = Rc::new(Cell::new(false));
    {
        let mention_cwd = live.cwd.clone();
        let loaded = mention_files_loaded.clone();
        effect(move || {
            if loaded.get() {
                return;
            }
            let cid = focused_target.get().filter(|t| t.slot == SegmentSlot::Text).map(|t| t.seg_id);
            let wants_mention = cid.is_some_and(|id_seg| {
                segments.with(|segs| {
                    segs.iter()
                        .find(|s| s.id == id_seg)
                        .and_then(|s| match &s.kind {
                            ComposerSegmentKind::Text { text } => Some(text.with(|t| t.contains('@'))),
                            ComposerSegmentKind::Block { .. } => None,
                        })
                        .unwrap_or(false)
                })
            });
            if wants_mention {
                loaded.set(true);
                let dir = mention_cwd.clone();
                if !crate::acpd::is_remote_workspace_key(&dir) {
                    spawn(async move {
                        let files = git::off_thread(move || crate::files::list(&dir)).await;
                        mention_files.set(files);
                    });
                }
            }
        });
    }

    let mention_cwd_for_menu = live.cwd.clone();
    let menu = computed(move || {
        let active_text = segments.with(|segs| {
            if let Some(target) = focused_target.get() {
                if target.slot != SegmentSlot::Text {
                    return None;
                }
                segs.iter().find(|s| s.id == target.seg_id).and_then(|s| match &s.kind {
                    ComposerSegmentKind::Text { text } => Some((segs.len() == 1, text.get())),
                    ComposerSegmentKind::Block { .. } => None,
                })
            } else if segs.len() == 1 {
                match &segs[0].kind {
                    ComposerSegmentKind::Text { text } => Some((true, text.get())),
                    ComposerSegmentKind::Block { .. } => None,
                }
            } else {
                None
            }
        })?;
        let (is_single_seg, v) = active_text;
        let at = byte_of(&v, focused_selection.get().0).min(v.len());
        let in_walk = parked_walk.with(Option::is_some);
        let slash = if is_single_seg {
            commands.with(|cmds| slash_suggestions(&v, at, cmds, in_walk))
        } else {
            None
        };
        let terms: Vec<(u64, String)> = shell
            .terms_of(&mention_cwd_for_menu)
            .into_iter()
            .map(|t| (t.id, t.title))
            .collect();
        let mentions = mention_files.with(|files| mention_suggestions(&v, at, files, &terms));
        let semantic = semantic_blocks.with(|blocks| semantic_suggestions(&v, at, blocks));
        match (slash, mentions, semantic) {
            (Some(mut s), Some(m), _) if s.from == m.from => {
                // Merge leading `@rivet/...` commands with `@changes`/`@terminal`/files.
                for it in m.items {
                    if !s.items.iter().any(|x| x.insert == it.insert) {
                        s.items.push(it);
                    }
                }
                s.items.truncate(12);
                Some(s)
            }
            (Some(s), _, _) => Some(s),
            (None, Some(m), _) => Some(m),
            (None, None, Some(sb)) => Some(sb),
            (None, None, None) => None,
        }
    });
    let open = computed(move || {
        let m = menu.get()?;
        (any_focused.get() && !m.items.is_empty() && dismissed.get() != Some(m.from)).then_some(m)
    });
    let permission = live.permission;
    let cwd_for_perm_keys = live.cwd.clone();
    let cwd_for_shift_esc = live.cwd.clone();
    let permission_keys_active = computed(move || {
        if !permission.with(Option::is_some)
            || open.get().is_some()
            || any_popover_open.get()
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
        shell.directory() == cwd_for_perm_keys && shell.shown(&cwd_for_perm_keys) == Some(id)
    });
    let question_keys_active = computed(move || {
        if !question.with(Option::is_some)
            || permission.with(Option::is_some)
            || open.get().is_some()
            || any_popover_open.get()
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
            || any_popover_open.get()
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
        let target = focused_target.get()?;
        let selection = focused_selection.get();
        let visual = focused_visual.get();
        segments.with(|segs| {
            let idx = segs.iter().position(|s| s.id == target.seg_id)?;
            let is_block = matches!(segs[idx].kind, ComposerSegmentKind::Block { .. });
            let sig = segs[idx].slot_signal(target.slot)?;
            let (at_top, at_bottom, at_start, at_end) = sig.with(|t| {
                let collapsed = selection.0 == selection.1;
                let (at_top, at_bottom) = match target.slot {
                    SegmentSlot::BlockTag | SegmentSlot::BlockArgs => (collapsed, collapsed),
                    SegmentSlot::Text | SegmentSlot::BlockBody => caret_at_segment_edges(t, selection, visual),
                };
                let caret_byte = byte_of(t, selection.0).min(t.len());
                (at_top, at_bottom, collapsed && caret_byte == 0, collapsed && caret_byte == t.len())
            });
            Some((target, idx, segs.len(), is_block, at_top, at_bottom, at_start, at_end))
        })
    });
    let nav_segment_edges = computed(move || {
        if !any_focused.get()
            || open.get().is_some()
            || any_popover_open.get()
            || permission_keys_active.get()
            || question_keys_active.get()
            || prompt_nav.get().is_some()
        {
            return None;
        }
        segment_edges.get()
    });
    let can_up_from_composer = computed(move || {
        let Some((target, idx, _, is_block, at_top, _, _, _)) = nav_segment_edges.get() else {
            return false;
        };
        if !at_top {
            return false;
        }
        target.slot == SegmentSlot::BlockBody
            || idx > 0
            || !queued.with(Vec::is_empty)
            || is_block
            || has_sent_prompts_tracked(entries)
    });
    let can_down_from_composer = computed(move || {
        let Some((target, idx, len, is_block, _, at_bottom, _, _)) = nav_segment_edges.get() else {
            return false;
        };
        at_bottom
            && (matches!(target.slot, SegmentSlot::BlockTag | SegmentSlot::BlockArgs)
                || idx + 1 < len
                || is_block)
    });
    let can_left_from_composer = computed(move || {
        let Some((target, idx, _, _, _, _, at_start, _)) = nav_segment_edges.get() else {
            return false;
        };
        at_start
            && (matches!(target.slot, SegmentSlot::BlockBody | SegmentSlot::BlockArgs) || idx > 0)
    });
    let can_right_from_composer = computed(move || {
        let Some((target, idx, len, _, _, _, _, at_end)) = nav_segment_edges.get() else {
            return false;
        };
        at_end
            && (matches!(target.slot, SegmentSlot::BlockTag | SegmentSlot::BlockArgs)
                || idx + 1 < len)
    });

    let accept_slash: Rc<dyn Fn(&SlashSuggestion)> = Rc::new({
        let live = live.clone();
        move |item: &SlashSuggestion| {
            let Some(m) = open.get_untracked() else {
                return;
            };
            let seg = segments.with_untracked(|segs| {
                let target_id = focused_target
                    .get_untracked()
                    .filter(|t| t.slot == SegmentSlot::Text)
                    .map(|t| t.seg_id);
                if let Some(cid) = target_id {
                    segs.iter().find(|s| s.id == cid).and_then(|s| match &s.kind {
                        ComposerSegmentKind::Text { text } => Some((s.id, *text)),
                        ComposerSegmentKind::Block { .. } => None,
                    })
                } else if segs.len() == 1 {
                    match &segs[0].kind {
                        ComposerSegmentKind::Text { text } => Some((segs[0].id, *text)),
                        ComposerSegmentKind::Block { .. } => None,
                    }
                } else {
                    None
                }
            });
            let Some((seg_id, text_sig)) = seg else {
                return;
            };
            let v = text_sig.get_untracked();
            let at = byte_of(&v, focused_selection.get_untracked().0).min(v.len());
            if let SuggestionAction::InsertSemanticBlock(tag) = &item.action {
                let trigger = SemanticTrigger {
                    before: v[..m.from.min(v.len())].to_owned(),
                    tag: tag.clone(),
                    after: v[at..].to_owned(),
                };
                dismissed.set(None);
                sel.set(0);
                transform_text_to_semantic_block(&live, seg_id, trigger);
                focused_visual.set(None);
                prune_removed_tags(&live);
                return;
            }
            let replacement = match &item.action {
                SuggestionAction::InsertText => item.insert.clone(),
                SuggestionAction::InsertSemanticBlock(_) => unreachable!(),
                SuggestionAction::AttachFile(rel) => {
                    let tag = attach_workspace_file(&live, Path::new(rel));
                    format!("{tag} ")
                }
                SuggestionAction::AttachChanges => {
                    let cwd = live.cwd.clone();
                    let diff_text = if crate::acpd::is_remote_workspace_key(&cwd) {
                        "(remote workspace diff not available locally)".to_owned()
                    } else {
                        git::git(&["diff", "HEAD"], &cwd)
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                            .or_else(|| git::git(&["diff"], &cwd).ok().filter(|s| !s.trim().is_empty()))
                            .or_else(|| git::git(&["status", "--short"], &cwd).ok())
                            .unwrap_or_else(|| "(no uncommitted changes)".to_owned())
                    };
                    let capped = crate::acp::cap_tool_output(diff_text, 64 * 1024);
                    let tag = attach_context_block(
                        &live,
                        "changes".into(),
                        "rivet://changes".into(),
                        Some("text/x-diff".into()),
                        capped,
                    );
                    format!("{tag} ")
                }
                SuggestionAction::AttachTerminal { term_id, title } => {
                    let raw = crate::state::terminal_text(*term_id).unwrap_or_default();
                    let lines: Vec<&str> = raw.lines().collect();
                    let tail = if lines.len() > 200 {
                        lines[lines.len() - 200..].join("\n")
                    } else {
                        raw
                    };
                    let capped = crate::acp::cap_tool_output(tail, 64 * 1024);
                    let tag = attach_context_block(
                        &live,
                        title.clone(),
                        format!("rivet://terminal/{term_id}"),
                        Some("text/plain".into()),
                        capped,
                    );
                    format!("{tag} ")
                }
            };
            let next = format!("{}{}{}", &v[..m.from], replacement, &v[at..]);
            let to = m.from + replacement.len();
            let units = utf16_of(&next, to);
            text_sig.set(next);
            dismissed.set(Some(m.from));
            sel.set(0);
            request_slot_focus(&live, seg_id, SegmentSlot::Text, Some(units));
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
            } else if any_popover_open.get_untracked() {
                close_popovers();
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
            } else if permission.with_untracked(Option::is_some) {
                decline_active_permission(shell, id, &esc_live);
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
    let drop_live = live.clone();
    let remove_live = live.clone();
    let mode_pick_live = live.clone();
    let model_pick_live = live.clone();
    let tab_live = live.clone();
    let shift_tab_live = live.clone();
    let nav_up_live = live.clone();
    let nav_down_live = live.clone();
    let nav_left_live = live.clone();
    let nav_right_live = live.clone();
    let qn_left_live = live.clone();
    let qn_right_live = live.clone();
    let qn_up_live = live.clone();
    let qn_down_live = live.clone();
    let qn_esc_live = live.clone();
    let qn_enter_live = live.clone();
    let confirm_popover: Rc<dyn Fn()> = {
        let live_confirm = live.clone();
        Rc::new(move || {
            let cur = popover_cursor.get_untracked();
            if model_menu_open.get_untracked() {
                let q = model_filter.get_untracked();
                let choice = models.with_untracked(|opt| {
                    let m = opt.as_ref()?;
                    let filtered = filter_models(&m.available, &q);
                    let item = filtered.get(cur.min(filtered.len().saturating_sub(1)))?;
                    let cid = (!m.config_id.is_empty()).then_some(m.config_id.clone());
                    Some((cid, item.id.clone()))
                });
                model_menu_open.set(false);
                model_filter.set(String::new());
                if let Some((cid, mid)) = choice {
                    set_model(&live_confirm, cid.as_deref(), &mid);
                }
            } else if mode_menu_open.get_untracked() {
                let choice = modes.with_untracked(|opt| {
                    let m = opt.as_ref()?;
                    m.available
                        .get(cur.min(m.available.len().saturating_sub(1)))
                        .map(|item| item.id.clone())
                });
                mode_menu_open.set(false);
                if let Some(mid) = choice {
                    set_mode(&live_confirm, &mid);
                }
            } else if let Some(cfg_id) = active_config_menu.get_untracked() {
                let choice = config_options.with_untracked(|list| {
                    let opt = list.iter().find(|o| o.id == cfg_id)?;
                    opt.options
                        .get(cur.min(opt.options.len().saturating_sub(1)))
                        .map(|c| c.value.clone())
                });
                active_config_menu.set(None);
                if let Some(val) = choice {
                    set_config_option(&live_confirm, &cfg_id, &val);
                }
            }
        })
    };
    let config_pick_live = live.clone();
    let cycle_mode_live = live.clone();
    let history_chip_live = live.clone();
    let mcp_popover_live = live.clone();
    let seg_ctx = ComposerCtx {
        shell,
        id,
        live: live.clone(),
        composer_focus,
        focused_target,
        focused_selection,
        focused_visual,
        active_input: active_input.clone(),
        open,
        sel,
        dismissed,
        mode_menu_open,
        model_menu_open,
        any_popover_open,
        confirm_popover: confirm_popover.clone(),
        permission_keys_active,
        question_keys_active,
        send_submit: send_submit.clone(),
        accept_slash,
        handle_escape,
        semantic_blocks,
    };
    let parked_header_live = live.clone();
    let parked_chip_live = live.clone();
    let resume_chip_live = live.clone();
    let dismiss_chip_live = live.clone();
    let stop_live = live.clone();

    let has_draft = computed(move || composer_has_draft(segments, attachments));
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
    let walk_button_action = computed(move || {
        walk_action.get().map(|action| match action {
            WalkDraftAction::Enqueue { .. } => WalkDraftAction::Enqueue { has_note: false },
            other => other,
        })
    });
    let is_busy = computed(move || matches!(status.get(), AgentStatus::Running | AgentStatus::Permission));
    let can_submit = computed(move || {
        if !has_draft.get() {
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
    });
    let primary_walk_button = computed(move || (!is_busy.get()).then(|| walk_button_action.get()).flatten());

    // Tab / Shift+Tab cycle keyboard focus between composer segments and block slots when semantic blocks exist.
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
            let cur = focused_target.get_untracked();
            if let Some(FocusTarget { seg_id, slot: SegmentSlot::BlockTag }) = cur {
                request_slot_focus(&live_next, seg_id, SegmentSlot::BlockArgs, Some(0));
                return;
            }
            let next_target = segments.with_untracked(|segs| {
                let order = composer_focus_order(segs);
                if order.len() < 2 {
                    return None;
                }
                let pos = cur.and_then(|t| order.iter().position(|x| *x == t)).unwrap_or(0);
                Some(order[(pos + 1) % order.len()])
            });
            if let Some(target) = next_target {
                request_slot_focus(&live_next, target.seg_id, target.slot, None);
            }
        });
        let live_prev = shift_tab_live.clone();
        on_key_with("shift+tab", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
            let cur = focused_target.get_untracked();
            if let Some(FocusTarget { seg_id, slot: SegmentSlot::BlockArgs }) = cur {
                request_slot_focus(&live_prev, seg_id, SegmentSlot::BlockTag, None);
                return;
            }
            let prev_target = segments.with_untracked(|segs| {
                let order = composer_focus_order(segs);
                if order.len() < 2 {
                    return None;
                }
                let pos = cur
                    .and_then(|t| {
                        let lookup = if t.slot == SegmentSlot::BlockTag {
                            FocusTarget { seg_id: t.seg_id, slot: SegmentSlot::BlockArgs }
                        } else {
                            t
                        };
                        order.iter().position(|x| *x == lookup)
                    })
                    .unwrap_or(0);
                Some(order[(pos + order.len() - 1) % order.len()])
            });
            if let Some(target) = prev_target {
                request_slot_focus(&live_prev, target.seg_id, target.slot, None);
            }
        });
    });

    // Up / Down / Left / Right arrows move across semantic blocks and their header/body slots
    // (and Up moves from the chat composer into queued and sent prompts).
    effect(move || {
        if !can_up_from_composer.get() {
            return;
        }
        let live_up = nav_up_live.clone();
        on_key_with("up", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            if let Some(target) = focused_target.get_untracked() {
                navigate_composer_up_target(&live_up, target);
            }
        });
    });
    effect(move || {
        if !can_down_from_composer.get() {
            return;
        }
        let live_down = nav_down_live.clone();
        on_key_with("down", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            if let Some(target) = focused_target.get_untracked() {
                navigate_composer_down_target(&live_down, target);
            }
        });
    });
    effect(move || {
        if !can_left_from_composer.get() {
            return;
        }
        let live_left = nav_left_live.clone();
        on_key_with("left", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            if let Some(target) = focused_target.get_untracked() {
                navigate_composer_left_target(&live_left, target);
            }
        });
    });
    effect(move || {
        if !can_right_from_composer.get() {
            return;
        }
        let live_right = nav_right_live.clone();
        on_key_with("right", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
            if let Some(target) = focused_target.get_untracked() {
                navigate_composer_right_target(&live_right, target);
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

    // Unified keyboard navigation (Up/Down/Enter/Escape) for Model, Mode, and
    // generic `configOptions` popovers (#8).
    {
        let confirm_enter = confirm_popover.clone();
        effect(move || {
            if !any_popover_open.get()
                || open.get().is_some()
                || !column_active.get()
                || hub_ctx.is_some_and(|h| h.palette_focused.get())
            {
                return;
            }
            let item_count = move || -> usize {
                if model_menu_open.get_untracked() {
                    let q = model_filter.get_untracked();
                    models.with_untracked(|opt| {
                        opt.as_ref().map_or(0, |m| filter_models(&m.available, &q).len())
                    })
                } else if mode_menu_open.get_untracked() {
                    modes.with_untracked(|opt| opt.as_ref().map_or(0, |m| m.available.len()))
                } else if let Some(cfg_id) = active_config_menu.get_untracked() {
                    config_options.with_untracked(|list| {
                        list.iter()
                            .find(|o| o.id == cfg_id)
                            .map_or(0, |o| o.options.len())
                    })
                } else {
                    0
                }
            };
            on_key_with("down", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
                let n = item_count();
                if n > 0 {
                    popover_cursor.update(|c| *c = (*c + 1) % n);
                }
            });
            on_key_with("up", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
                let n = item_count();
                if n > 0 {
                    popover_cursor.update(|c| *c = (*c + n - 1) % n);
                }
            });
            on_key_with("escape", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                close_popovers();
            });
            if !any_focused.get() {
                let confirm = confirm_enter.clone();
                on_key_with("enter", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                    confirm();
                });
            }
        });
    }

    // Shift+Tab cycles session modes when composer has no semantic blocks and no overlay is active (#8).
    {
        let cwd_for_mode_cycle = live.cwd.clone();
        effect(move || {
            let can_cycle = !has_blocks.get()
                && open.get().is_none()
                && !any_popover_open.get()
                && prompt_nav.get().is_none()
                && !permission_keys_active.get()
                && !question_keys_active.get()
                && !matches!(status.get(), AgentStatus::Starting | AgentStatus::Exited)
                && modes.with(|m| m.as_ref().is_some_and(|sm| sm.available.len() >= 2))
                && !shell.panes_overlay.get()
                && !hub_ctx.is_some_and(|h| h.palette_focused.get())
                && shell.directory() == cwd_for_mode_cycle
                && shell.shown(&cwd_for_mode_cycle) == Some(id);
            if !can_cycle {
                return;
            }
            let live_cycle = cycle_mode_live.clone();
            on_key_with("shift+tab", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                if let Some(next_id) = modes.with_untracked(|m| m.as_ref().and_then(next_cycled_mode_id)) {
                    set_mode(&live_cycle, &next_id);
                }
            });
        });
    }

    // Direct keyboard hotkeys for the active permission card (Up/Down/Enter/1–9/Esc)
    // when the composer is strictly empty, plus Shift+Esc to stop the whole turn.
    {
        let p_down_live = live.clone();
        let p_up_live = live.clone();
        let p_enter_live = live.clone();
        let p_esc_live = live.clone();
        let p_digit_live = live.clone();
        effect(move || {
            if !permission_keys_active.get() {
                return;
            }
            let live_down = p_down_live.clone();
            on_key_with("down", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
                move_permission_cursor(&live_down, 1);
            });
            let live_up = p_up_live.clone();
            on_key_with("up", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
                move_permission_cursor(&live_up, -1);
            });
            let live_esc = p_esc_live.clone();
            on_key_with("escape", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                decline_active_permission(shell, id, &live_esc);
            });
            if !any_focused.get() {
                let live_enter = p_enter_live.clone();
                on_key_with("enter", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                    activate_permission_cursor(shell, id, &live_enter);
                });
            }
            const DIGIT_KEYS: [&str; 9] = ["1", "2", "3", "4", "5", "6", "7", "8", "9"];
            for (idx, &key) in DIGIT_KEYS.iter().enumerate() {
                let digit = idx + 1;
                let live_d = p_digit_live.clone();
                on_key_with(key, KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                    pick_permission_by_digit(shell, id, &live_d, digit);
                });
            }
        });
    }
    {
        let shift_esc_live = live.clone();
        effect(move || {
            let active_here = matches!(status.get(), AgentStatus::Running | AgentStatus::Permission)
                && !shell.panes_overlay.get()
                && !hub_ctx.is_some_and(|h| h.palette_focused.get())
                && shell.directory() == cwd_for_shift_esc
                && shell.shown(&cwd_for_shift_esc) == Some(id);
            if !active_here {
                return;
            }
            let live_stop = shift_esc_live.clone();
            on_key_with("shift+escape", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                cancel_turn(shell, id, &live_stop);
            });
        });
    }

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
            let target = active_drop.borrow().as_ref().map(|(_, inp)| inp.clone());
            for uri in &ev.uris {
                attach_image_file_uri(&drop_live, target.as_ref(), uri);
            }
        })
        .child(dynamic(move || {
            let action = walk_button_action.get()?;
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
            let confirm_filter = confirm_popover.clone();
            let show_filter = models.with_untracked(|m| m.as_ref().is_some_and(|sm| sm.available.len() >= 8));
            composer_popover_shell(composer_h, 440.0)
                .child(when(move || show_filter, move || {
                    let confirm_sub = confirm_filter.clone();
                    let iref = element_ref();
                    spawn(async move {
                        next_frame().await;
                        if column_active.get_untracked()
                            && !shell.panes_overlay.get_untracked()
                            && !hub_ctx.is_some_and(|h| h.palette_focused.get_untracked())
                        {
                            iref.focus();
                        }
                    });
                    view()
                        .w_full()
                        .px_3()
                        .py(px(6.0))
                        .border_b_1()
                        .border_color(move || ui_theme().border)
                        .child(
                            nsh_base::input()
                                .element_ref(&iref)
                                .w_full()
                                .value(move || model_filter.get())
                                .placeholder("Filter models…")
                                .font_family(terminals::font_family())
                                .text_size(px(11.5))
                                .text_color(rgb(FG))
                                .on_change(move |next: &str| {
                                    model_filter.set(next.to_owned());
                                    popover_cursor.set(0);
                                })
                                .on_submit(move |_: &str| confirm_sub()),
                        )
                }))
                .child(
                    scroll()
                        .max_h(px(280.0))
                        .child(dynamic(move || {
                            let m = models.get()?;
                            let q = model_filter.get();
                            let cur = m.current_id.clone();
                            let config_id = (!m.config_id.is_empty()).then_some(m.config_id.clone());
                            let filtered = filter_models(&m.available, &q);
                            let mut col = view().w_full();
                            if filtered.is_empty() {
                                col = col.child(
                                    view()
                                        .w_full()
                                        .px_3()
                                        .py_2()
                                        .child(text("No matching models").text_xs().text_color(faint())),
                                );
                                return Some(col);
                            }
                            for (idx, opt) in filtered.into_iter().enumerate() {
                                let active = !cur.is_empty() && opt.id == cur;
                                let opt_id = opt.id.clone();
                                let cid = config_id.clone();
                                let live_opt = live_pick.clone();
                                col = col.child(popover_option_row(
                                    idx,
                                    active,
                                    popover_cursor,
                                    opt.name.clone(),
                                    opt.description.clone(),
                                    move || {
                                        model_menu_open.set(false);
                                        model_filter.set(String::new());
                                        set_model(&live_opt, cid.as_deref(), &opt_id);
                                    },
                                ));
                            }
                            Some(col)
                        })),
                )
        }))
        .child(when(move || mode_menu_open.get() && open.get().is_none(), move || {
            let live_pick = mode_pick_live.clone();
            composer_popover_shell(composer_h, 420.0)
                .child(dynamic(move || {
                    let m = modes.get()?;
                    let cur = m.current_id.clone();
                    let harness = live_pick.harness.clone();
                    let saved_default = shell.settings.with(|s| crate::acp::default_mode_for(s, &harness));
                    let mut col = view().w_full();
                    for (idx, opt) in m.available.into_iter().enumerate() {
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
                        let (check, body) = popover_option_inner(
                            idx,
                            active,
                            popover_cursor,
                            move || tone,
                            opt.name,
                            opt.description,
                        );
                        col = col.child(
                            view()
                                .w_full()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .px_3()
                                .py(px(7.0))
                                .bg(move || popover_row_bg(idx, active, popover_cursor))
                                .on_mouse_enter(move |_: &_| popover_cursor.set(idx))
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
                                        .child(check)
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
        .child(when(move || active_config_menu.with(Option::is_some) && open.get().is_none(), move || {
            let live_pick = config_pick_live.clone();
            composer_popover_shell(composer_h, 380.0)
                .child(
                    scroll().max_h(px(260.0)).child(dynamic(move || {
                        let cfg_id = active_config_menu.get()?;
                        let opt = config_options.with(|list| list.iter().find(|o| o.id == cfg_id).cloned())?;
                        let mut col = view().w_full();
                        col = col.child(
                            view()
                                .w_full()
                                .px_3()
                                .py(px(6.0))
                                .border_b_1()
                                .border_color(move || ui_theme().border)
                                .child(
                                    text(opt.name.clone())
                                        .text_size(px(10.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(faint()),
                                ),
                        );
                        for (idx, choice) in opt.options.into_iter().enumerate() {
                            let active = choice.value == opt.current_value;
                            let val = choice.value.clone();
                            let cid = opt.id.clone();
                            let live_opt = live_pick.clone();
                            col = col.child(popover_option_row(
                                idx,
                                active,
                                popover_cursor,
                                choice.name,
                                choice.description,
                                move || {
                                    active_config_menu.set(None);
                                    set_config_option(&live_opt, &cid, &val);
                                },
                            ));
                        }
                        Some(col)
                    })),
                )
        }))
        .child(when(move || mcp_menu_open.get() && open.get().is_none(), move || {
            let live_mcp = mcp_popover_live.clone();
            let harness_mcp = live_mcp.harness.clone();
            let spawned_sig = live_mcp.spawned_mcp_servers;
            composer_popover_shell(composer_h, 400.0)
                .child(dynamic(move || {
                    let _rev = crate::mcp::config::tracked_rev();
                    let spawned = spawned_sig.get();
                    let disk = mcp_servers_for_tab(id, &harness_mcp);
                    let has_drift = crate::mcp::config::servers_differ(&spawned, &disk);
                    let configured = crate::mcp::config::load();
                    let live_reload = live_mcp.clone();
                    let open_cwd = live_mcp.cwd.clone();
                    let mut col = view().w_full();
                    col = col.child(
                        view()
                            .w_full()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px_3()
                            .py(px(7.0))
                            .border_b_1()
                            .border_color(move || ui_theme().border)
                            .child(
                                text(format!("MCP servers ({} active)", spawned.len()))
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(rgb(FG)),
                            )
                            .child(
                                text("Open mcp.json")
                                    .text_size(px(10.0))
                                    .text_color(move || Hsla::from(rgb(theme::current().vars.info)))
                                    .cursor_pointer()
                                    .on_press(move || {
                                        mcp_menu_open.set(false);
                                        if let Ok(path) = crate::mcp::config::ensure_file() {
                                            shell.open_editable(
                                                open_cwd.clone(),
                                                path.to_string_lossy().into_owned(),
                                            );
                                        }
                                    }),
                            ),
                    );
                    // Built-in Rivet server row.
                    col = col.child(
                        view()
                            .w_full()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .px_3()
                            .py(px(6.0))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(view().w(px(6.0)).h(px(6.0)).rounded_full().bg(success()))
                                    .child(text("rivet").text_xs().font_weight(FontWeight::MEDIUM).text_color(rgb(FG)))
                                    .child(text("built-in").text_size(px(9.5)).text_color(faint())),
                            )
                            .child(text("http").font_family(terminals::font_family()).text_size(px(9.5)).text_color(faint())),
                    );
                    for entry in configured {
                        let name = entry.name.clone();
                        let name_toggle = entry.name.clone();
                        let name_cancel = entry.name.clone();
                        let entry_for_auth = entry.clone();
                        let entry_for_signout = entry.clone();
                        let enabled = entry.enabled;
                        let auth_status = crate::mcp::oauth::status_for(&entry);
                        let is_spawned = spawned.iter().any(|s| s.name() == entry.name);
                        let effective_enabled = enabled && !auth_status.is_gated();
                        let pending = effective_enabled != is_spawned;
                        let transport = entry.config.transport_label();
                        let dot_color = if !enabled {
                            faint()
                        } else {
                            match &auth_status {
                                crate::mcp::oauth::McpAuthStatus::NotRequired
                                | crate::mcp::oauth::McpAuthStatus::Authenticated => success(),
                                crate::mcp::oauth::McpAuthStatus::NeedsAuth
                                | crate::mcp::oauth::McpAuthStatus::Authenticating
                                | crate::mcp::oauth::McpAuthStatus::Expired => warning(),
                                crate::mcp::oauth::McpAuthStatus::Failed(_) => error_tone(),
                            }
                        };
                        let auth_badge: Option<(&'static str, Rgba)> = match &auth_status {
                            crate::mcp::oauth::McpAuthStatus::NeedsAuth => Some(("needs auth", warning())),
                            crate::mcp::oauth::McpAuthStatus::Authenticating => Some(("authenticating…", warning())),
                            crate::mcp::oauth::McpAuthStatus::Expired => Some(("auth expired", warning())),
                            crate::mcp::oauth::McpAuthStatus::Failed(_) => Some(("auth failed", error_tone())),
                            crate::mcp::oauth::McpAuthStatus::NotRequired
                            | crate::mcp::oauth::McpAuthStatus::Authenticated => None,
                        };
                        let auth_err = match &auth_status {
                            crate::mcp::oauth::McpAuthStatus::Failed(err) => Some(err.clone()),
                            _ => None,
                        };
                        let show_auth_btn = matches!(
                            auth_status,
                            crate::mcp::oauth::McpAuthStatus::NeedsAuth
                                | crate::mcp::oauth::McpAuthStatus::Expired
                                | crate::mcp::oauth::McpAuthStatus::Failed(_)
                        );
                        let show_cancel_btn = matches!(auth_status, crate::mcp::oauth::McpAuthStatus::Authenticating);
                        let show_signout_btn = matches!(auth_status, crate::mcp::oauth::McpAuthStatus::Authenticated);

                        let mut row_wrap = view().w_full();
                        row_wrap = row_wrap.child(
                            view()
                                .w_full()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap(px(8.0))
                                .px_3()
                                .py(px(6.0))
                                .hover(|s| s.bg(rgba(0xffffff0f)))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .cursor_pointer()
                                        .on_press_down(move || {
                                            let _ = crate::mcp::config::set_enabled(&name_toggle, !enabled);
                                        })
                                        .child(
                                            view()
                                                .w(px(6.0))
                                                .h(px(6.0))
                                                .rounded_full()
                                                .flex_shrink_0()
                                                .bg(dot_color),
                                        )
                                        .child(
                                            text(name)
                                                .min_w(px(0.0))
                                                .number_of_lines(1)
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if enabled { rgb(FG) } else { faint() }),
                                        )
                                        .child(when(move || auth_badge.is_some(), move || {
                                            let (label, tone) = auth_badge.unwrap();
                                            text(label).text_size(px(9.5)).text_color(tone)
                                        }))
                                        .child(when(move || auth_badge.is_none() && pending, move || {
                                            text("pending reload")
                                                .text_size(px(9.5))
                                                .text_color(warning())
                                        })),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .flex_shrink_0()
                                        .child(when(move || show_auth_btn, move || {
                                            let entry = entry_for_auth.clone();
                                            view()
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(rgba(0xffffff16))
                                                .hover(|s| s.bg(rgba(0xffffff28)))
                                                .cursor_pointer()
                                                .on_press_down(move || {
                                                    crate::mcp::oauth::start_auth(entry.clone());
                                                })
                                                .child(
                                                    text("Authenticate")
                                                        .text_size(px(9.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(rgb(FG)),
                                                )
                                        }))
                                        .child(when(move || show_cancel_btn, move || {
                                            let name = name_cancel.clone();
                                            view()
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(rgba(0xffffff16))
                                                .hover(|s| s.bg(rgba(0xffffff28)))
                                                .cursor_pointer()
                                                .on_press_down(move || {
                                                    crate::mcp::oauth::cancel_auth(&name);
                                                })
                                                .child(
                                                    text("Cancel")
                                                        .text_size(px(9.5))
                                                        .text_color(warning()),
                                                )
                                        }))
                                        .child(when(move || show_signout_btn, move || {
                                            let entry = entry_for_signout.clone();
                                            text("Sign out")
                                                .text_size(px(9.5))
                                                .text_color(faint())
                                                .hover(|s| s.text_color(rgb(FG)))
                                                .cursor_pointer()
                                                .on_press_down(move || {
                                                    crate::mcp::oauth::sign_out(&entry);
                                                })
                                        }))
                                        .child(
                                            text(transport)
                                                .font_family(terminals::font_family())
                                                .text_size(px(9.5))
                                                .text_color(faint()),
                                        ),
                                ),
                        );
                        if let Some(err) = auth_err {
                            row_wrap = row_wrap.child(
                                text(err)
                                    .px_3()
                                    .pb(px(4.0))
                                    .number_of_lines(2)
                                    .text_size(px(9.5))
                                    .text_color(error_tone()),
                            );
                        }
                        col = col.child(row_wrap);
                    }
                    if has_drift {
                        col = col.child(
                            view()
                                .w_full()
                                .border_t_1()
                                .border_color(move || ui_theme().border)
                                .px_3()
                                .py(px(6.0))
                                .child(
                                    view()
                                        .w_full()
                                        .items_center()
                                        .py(px(4.0))
                                        .rounded(px(6.0))
                                        .bg(rgba(0xffffff16))
                                        .hover(|s| s.bg(rgba(0xffffff24)))
                                        .cursor_pointer()
                                        .on_press_down(move || {
                                            mcp_menu_open.set(false);
                                            reload_session(shell, id, &live_reload, None);
                                        })
                                        .child(
                                            text("Reload session to apply MCP changes")
                                                .text_size(px(10.5))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(rgb(FG)),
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
                                    ComposerSegmentKind::Block { tag, args, content } => {
                                        composer_semantic_card(seg_ctx.clone(), seg.id, tag, args, content)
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
                                return Some(selector_chip(
                                    "◈",
                                    label,
                                    tone,
                                    move || model_menu_open.get(),
                                    status,
                                    move || {
                                        let opening = !model_menu_open.get_untracked();
                                        close_popovers();
                                        if opening {
                                            let cur_idx = models.with_untracked(|opt| {
                                                opt.as_ref().and_then(|m| {
                                                    m.available.iter().position(|x| x.id == m.current_id)
                                                })
                                            }).unwrap_or(0);
                                            popover_cursor.set(cur_idx);
                                        }
                                        model_menu_open.set(opening);
                                    },
                                ));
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
                            Some(selector_chip(
                                "◐",
                                label,
                                tone,
                                move || mode_menu_open.get(),
                                status,
                                move || {
                                    let opening = !mode_menu_open.get_untracked();
                                    close_popovers();
                                    if opening {
                                        let cur_idx = modes.with_untracked(|opt| {
                                            opt.as_ref().and_then(|m| {
                                                m.available.iter().position(|x| x.id == m.current_id)
                                            })
                                        }).unwrap_or(0);
                                        popover_cursor.set(cur_idx);
                                    }
                                    mode_menu_open.set(opening);
                                },
                            ))
                        }))
                        .child(each(
                            move || {
                                config_options.with(|list| {
                                    list.iter()
                                        .filter(|o| o.options.len() >= 2)
                                        .cloned()
                                        .collect::<Vec<_>>()
                                })
                            },
                            |o| o.id.clone(),
                            move |item, _| {
                                let cfg_id = item.get_untracked().id.clone();
                                let cfg_id_open = cfg_id.clone();
                                let cfg_id_click = cfg_id.clone();
                                let cfg_id_label = cfg_id;
                                selector_chip(
                                    "◇",
                                    move || {
                                        SharedString::from(config_options.with(|list| {
                                            list.iter()
                                                .find(|o| o.id == cfg_id_label)
                                                .map(|o| format!("{} ▾", o.current_name()))
                                                .unwrap_or_default()
                                        }))
                                    },
                                    muted(),
                                    move || active_config_menu.with(|c| c.as_deref() == Some(cfg_id_open.as_str())),
                                    status,
                                    move || {
                                        let opening = active_config_menu
                                            .with_untracked(|c| c.as_deref() != Some(cfg_id_click.as_str()));
                                        close_popovers();
                                        if opening {
                                            let cur_idx = config_options.with_untracked(|list| {
                                                list.iter().find(|o| o.id == cfg_id_click).and_then(|o| {
                                                    o.options.iter().position(|c| c.value == o.current_value)
                                                })
                                            }).unwrap_or(0);
                                            popover_cursor.set(cur_idx);
                                            active_config_menu.set(Some(cfg_id_click.clone()));
                                        }
                                    },
                                )
                            },
                        ))
                        .child(context_usage_chip(usage, model, models))
                        .child({
                            let spawned_sig = live.spawned_mcp_servers;
                            let harness_chip = live.harness.clone();
                            view()
                                .flex_row()
                                .items_center()
                                .gap(px(4.0))
                                .rounded_full()
                                .px_2()
                                .py(px(4.0))
                                .bg(move || if mcp_menu_open.get() { rgba(0xffffff38) } else { rgba(0xffffff14) })
                                .hover(|s| s.bg(rgba(0xffffff28)))
                                .cursor_pointer()
                                .on_press(move || {
                                    let opening = !mcp_menu_open.get_untracked();
                                    close_popovers();
                                    mcp_menu_open.set(opening);
                                })
                                .child(when(
                                    {
                                        let harness_dot = harness_chip.clone();
                                        move || {
                                            let _rev = crate::mcp::config::tracked_rev();
                                            let spawned = spawned_sig.get();
                                            let disk = mcp_servers_for_tab(id, &harness_dot);
                                            crate::mcp::config::servers_differ(&spawned, &disk)
                                        }
                                    },
                                    move || view().w(px(5.0)).h(px(5.0)).rounded_full().bg(warning()),
                                ))
                                .child(
                                    text(move || format!("MCP · {}", spawned_sig.with(Vec::len)))
                                        .number_of_lines(1)
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(muted()),
                                )
                        })
                        .child({
                            let live_hist = history_chip_live.clone();
                            view()
                                .flex_row()
                                .items_center()
                                .rounded_full()
                                .px_2()
                                .py(px(4.0))
                                .bg(move || {
                                    if parked_overlay.with(|o| matches!(o, Some(ParkedOverlay::Sessions { .. }))) {
                                        rgba(0xffffff38)
                                    } else {
                                        rgba(0xffffff14)
                                    }
                                })
                                .hover(|s| s.bg(rgba(0xffffff28)))
                                .cursor_pointer()
                                .on_press(move || {
                                    let is_open = parked_overlay
                                        .with_untracked(|o| matches!(o, Some(ParkedOverlay::Sessions { .. })));
                                    if is_open {
                                        parked_overlay.set(None);
                                    } else {
                                        pick_session(shell, id, &live_hist, false);
                                    }
                                })
                                .child(
                                    text("↺ History")
                                        .number_of_lines(1)
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(muted()),
                                )
                        })
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .rounded_full()
                                .px_2()
                                .py(px(4.0))
                                .bg(move || {
                                    if shell.agent_wide_layout_tracked() {
                                        rgba(0xffffff2c)
                                    } else {
                                        rgba(0xffffff14)
                                    }
                                })
                                .hover(|s| s.bg(rgba(0xffffff28)))
                                .cursor_pointer()
                                .on_press(move || {
                                    let next = !shell.agent_wide_layout();
                                    shell.update_settings(|s| {
                                        s.extra.insert("agentWideLayout".into(), next.into());
                                    });
                                })
                                .child(
                                    text(move || if shell.agent_wide_layout_tracked() { "↔ Wide" } else { "↔ 720" })
                                        .number_of_lines(1)
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(move || {
                                            if shell.agent_wide_layout_tracked() {
                                                rgb(FG).into()
                                            } else {
                                                muted()
                                            }
                                        }),
                                ),
                        )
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
                        .child(when(
                            move || is_busy.get() && has_draft.get(),
                            move || {
                                let queue_btn = queue_btn.clone();
                                let holder = view().flex_shrink_0().child(dynamic(move || {
                                    let queue_btn = queue_btn.clone();
                                    if let Some(action) = walk_button_action.get() {
                                        walk_action_button(action, queue_btn).into_element()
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
                                            .into_element()
                                    }
                                }));
                                if !reduce_motion() {
                                    let p = animated_value(0.0);
                                    let s = p.interpolate(&[0.0, 1.0], &[0.82, 1.0]);
                                    let _ = p.timing(1.0, 150.0, Easing::Bezier(0.16, 1.0, 0.3, 1.0));
                                    cleanup(move || p.stop());
                                    holder.bind_opacity(&p).bind_scale(&s)
                                } else {
                                    holder
                                }
                            },
                        ))
                        .child(dynamic(move || {
                            if let Some(action) = primary_walk_button.get() {
                                return walk_action_button(action, send_btn.clone())
                                    .bind_scale(&btn_scale)
                                    .into_element();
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
                                .bg(move || if is_busy.get() { error_tone() } else { rgb(FG) })
                                .opacity(move || if is_busy.get() || can_submit.get() { 1.0_f32 } else { 0.4_f32 })
                                .cursor_pointer()
                                .bind_scale(&btn_scale)
                                .on_press(move || {
                                    if is_busy.get_untracked() {
                                        cancel_turn(shell, id, &stop_live);
                                    } else if can_submit.get_untracked() {
                                        send_btn();
                                    }
                                })
                                .child(
                                    text(move || if is_busy.get() { "■" } else { "↑" })
                                        .text_size(move || if is_busy.get() { px(12.0) } else { px(16.0) })
                                        .font_weight(FontWeight::BOLD)
                                        .text_color(move || {
                                            if is_busy.get() {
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
pub(super) fn byte_of(s: &str, utf16: usize) -> usize {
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
pub(super) fn block_caret(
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


