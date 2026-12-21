use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct QuestionChoice {
    pub(super) value: String,
    pub(super) label: String,
    pub(super) description: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct QuestionItem {
    pub(super) key: String,
    pub(super) prompt: String,
    pub(super) description: Option<String>,
    pub(super) multi_select: bool,
    pub(super) is_boolean: bool,
    pub(super) required: bool,
    pub(super) options: Vec<QuestionChoice>,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum QuestionSource {
    Elicitation { request_id: serde_json::Value },
    ReplyPrompt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QuestionRow {
    Option { q_idx: usize, opt_idx: usize },
    Submit,
}

const URL_ELICIT_OPEN: &str = "__open_url";
const URL_ELICIT_ACCEPT: &str = "__accept_url";
const URL_ELICIT_DECLINE: &str = "__decline_url";

#[derive(Debug, Clone, PartialEq)]
pub(super) struct QuestionPrompt {
    pub(super) key: u64,
    pub(super) source: QuestionSource,
    pub(super) message: Option<String>,
    pub(super) url: Option<String>,
    pub(super) questions: Vec<QuestionItem>,
    pub(super) selected: Vec<Vec<usize>>,
    pub(super) cursor: usize,
}

impl QuestionPrompt {
    pub(super) fn new(source: QuestionSource, questions: Vec<QuestionItem>) -> Self {
        Self::with_message(source, None, questions)
    }

    pub(super) fn with_message(source: QuestionSource, message: Option<String>, questions: Vec<QuestionItem>) -> Self {
        let len = questions.len();
        Self { key: next_key(), source, message, url: None, questions, selected: vec![Vec::new(); len], cursor: 0 }
    }

    pub(super) fn from_elicitation(req: ElicitationRequest) -> Option<Self> {
        if let Some(url) = req.url.map(|u| u.trim().to_owned()).filter(|u| !u.is_empty()) {
            let prompt_text = if req.message.trim().is_empty() {
                "Authentication required".to_owned()
            } else {
                req.message.trim().to_owned()
            };
            let item = QuestionItem {
                key: "url_auth".into(),
                prompt: prompt_text,
                description: None,
                multi_select: false,
                is_boolean: false,
                required: true,
                options: vec![
                    QuestionChoice {
                        value: URL_ELICIT_OPEN.into(),
                        label: "Open in browser".into(),
                        description: Some(url.clone()),
                    },
                    QuestionChoice {
                        value: URL_ELICIT_ACCEPT.into(),
                        label: "Continue".into(),
                        description: Some("I completed authentication in the browser".into()),
                    },
                    QuestionChoice {
                        value: URL_ELICIT_DECLINE.into(),
                        label: "Cancel".into(),
                        description: None,
                    },
                ],
            };
            return Some(Self {
                key: next_key(),
                source: QuestionSource::Elicitation { request_id: req.request_id },
                message: None,
                url: Some(url),
                questions: vec![item],
                selected: vec![Vec::new()],
                cursor: 0,
            });
        }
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

    pub(super) fn is_elicitation(&self) -> bool {
        matches!(self.source, QuestionSource::Elicitation { .. })
    }

    pub(super) fn has_multi_select(&self) -> bool {
        self.questions.iter().any(|q| q.multi_select)
    }

    pub(super) fn option_row_count(&self) -> usize {
        self.questions.iter().map(|q| q.options.len()).sum()
    }

    pub(super) fn row_count(&self) -> usize {
        let opts = self.option_row_count();
        if self.has_multi_select() { opts + 1 } else { opts }
    }

    pub(super) fn row_at(&self, flat: usize) -> Option<QuestionRow> {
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

    pub(super) fn first_row_of(&self, q_idx: usize) -> usize {
        self.questions.iter().take(q_idx).map(|q| q.options.len()).sum()
    }

    pub(super) fn is_selected(&self, q_idx: usize, opt_idx: usize) -> bool {
        self.selected.get(q_idx).is_some_and(|picks| picks.contains(&opt_idx))
    }

    pub(super) fn all_required_answered(&self) -> bool {
        self.questions
            .iter()
            .enumerate()
            .all(|(i, q)| !q.required || !self.selected[i].is_empty())
    }

    pub(super) fn all_answered(&self) -> bool {
        self.questions.iter().enumerate().all(|(i, _)| !self.selected[i].is_empty())
    }

    pub(super) fn next_unanswered_question(&self, after_q: usize) -> Option<usize> {
        let n = self.questions.len();
        if n == 0 {
            return None;
        }
        ((after_q + 1)..n)
            .chain(0..=after_q)
            .find(|&i| self.selected[i].is_empty())
    }

    pub(super) fn move_cursor(&mut self, delta: isize) {
        let total = self.row_count();
        if total == 0 {
            return;
        }
        let next = (self.cursor as isize + delta).rem_euclid(total as isize) as usize;
        self.cursor = next;
    }

    pub(super) fn toggle_cursor(&mut self) {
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
    pub(super) fn activate_cursor(&mut self) -> bool {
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

    pub(super) fn activate_option(&mut self, q_idx: usize, opt_idx: usize) -> bool {
        self.cursor = self.first_row_of(q_idx) + opt_idx;
        self.activate_cursor()
    }

    pub(super) fn format_reply_text(&self) -> String {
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

    pub(super) fn build_elicitation_content(&self) -> serde_json::Value {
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


pub(super) fn is_ask_tool(name: Option<&str>, title: &str) -> bool {
    let matches_key = |s: &str| {
        matches!(
            s.trim().to_ascii_lowercase().as_str(),
            "ask" | "ask_user" | "ask_question" | "askuserquestion" | "ask_user_question"
        )
    };
    name.is_some_and(matches_key) || matches_key(title)
}

pub(super) fn mark_active_ask_tools_answered(live: &LiveAgent) {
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

pub(super) fn record_ask_tool_call(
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

pub(super) fn extract_turn_questions(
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

pub(super) fn parse_raw_option(v: &serde_json::Value) -> Option<QuestionChoice> {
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

pub(super) fn parse_raw_question_obj(idx: usize, obj: &serde_json::Map<String, serde_json::Value>) -> Option<QuestionItem> {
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

pub(super) fn parse_questions_from_raw_input(raw: &serde_json::Value) -> Option<Vec<QuestionItem>> {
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
pub(super) fn parse_markdown_option_line(line: &str, allow_numbered: bool) -> Option<(usize, String)> {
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

pub(super) fn clean_question_heading(line: &str) -> String {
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

pub(super) fn parse_questions_from_markdown(text: &str, allow_numbered: bool) -> Option<Vec<QuestionItem>> {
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

pub(super) fn move_question_cursor(live: &LiveAgent, delta: isize) {
    live.question.update(|q| {
        if let Some(prompt) = q.as_mut() {
            prompt.move_cursor(delta);
        }
    });
}

pub(super) fn set_question_cursor(live: &LiveAgent, flat: usize) {
    live.question.update(|q| {
        if let Some(prompt) = q.as_mut() {
            if flat < prompt.row_count() {
                prompt.cursor = flat;
            }
        }
    });
}

pub(super) fn toggle_question_cursor(live: &LiveAgent) {
    live.question.update(|q| {
        if let Some(prompt) = q.as_mut() {
            prompt.toggle_cursor();
        }
    });
}

pub(super) fn activate_question_cursor(shell: Shell, id: u64, live: &LiveAgent) {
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

pub(super) fn activate_question_option(shell: Shell, id: u64, live: &LiveAgent, q_idx: usize, opt_idx: usize) {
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

pub(super) fn submit_question_prompt(shell: Shell, id: u64, live: &LiveAgent) {
    let Some(prompt) = live.question.get_untracked() else {
        return;
    };
    if let Some(url) = prompt.url.as_deref() {
        let picked = prompt
            .questions
            .first()
            .and_then(|q| prompt.selected.first().and_then(|s| s.first()).and_then(|&i| q.options.get(i)))
            .map(|o| o.value.as_str());
        if picked == Some(URL_ELICIT_OPEN) {
            if let Err(err) = crate::mcp::oauth::open_browser(url) {
                live.error.set(Some(err));
            }
            live.question.update(|q| {
                if let Some(p) = q.as_mut() {
                    if let Some(sel) = p.selected.first_mut() {
                        sel.clear();
                    }
                    if p.row_count() > 1 {
                        p.cursor = 1;
                    }
                }
            });
            return;
        }
        let action = if picked == Some(URL_ELICIT_ACCEPT) { "accept" } else { "decline" };
        if let QuestionSource::Elicitation { request_id } = &prompt.source {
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
            if let Some(client) = live.client() {
                client.respond_elicitation(request_id.clone(), action, None);
            }
            sync_interactive_status(shell, id, live);
        }
        return;
    }
    live.turn_had_ask_tool.set(false);
    *live.pending_ask_input.borrow_mut() = None;
    match &prompt.source {
        QuestionSource::Elicitation { request_id } => {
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

pub(super) fn dismiss_question(shell: Shell, id: u64, live: &LiveAgent) {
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


/// Simple stacked option picker for ACP elicitations and `ask_question` prompts.
/// All questions are stacked inside one understated card navigated with ↑/↓ and Enter.
/// Tool-approval elicitations (e.g. `Allow tool: mcp__...`) are formatted with a
/// structured header, compact unified diff / fields preview, and pinned options.
pub(super) fn question_bar(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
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


