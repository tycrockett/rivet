use super::*;

pub(super) fn tool_icon_of(tool: ToolSignals) -> ToolIcon {
    let name = tool.name.get();
    let kind = tool.kind.get();
    let title = tool.title.get();
    ToolIcon::resolve(name.as_deref(), kind.as_deref(), &title)
}

pub(super) fn job_is_running(status: ToolStatus) -> bool {
    matches!(status, ToolStatus::Pending | ToolStatus::InProgress)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct JobSummary {
    pub(super) headline: String,
    pub(super) detail: Option<String>,
    pub(super) headline_mono: bool,
}

pub(super) fn single_line_summary(s: &str) -> Option<String> {
    s.lines().map(str::trim).find(|l| !l.is_empty()).map(str::to_owned)
}

pub(super) fn is_generic_job_title(s: &str) -> bool {
    matches!(
        s.trim().to_ascii_lowercase().as_str(),
        "" | "tool call"
            | "bash"
            | "shell"
            | "sh"
            | "zsh"
            | "run_command"
            | "run command"
            | "execute"
            | "exec"
            | "terminal"
            | "command"
            | "shell_command"
            | "task"
            | "subagent"
            | "agent"
            | "wait"
            | "invoke_subagent"
            | "run_workflow"
            | "dispatch"
            | "delegate"
            | "eval"
            | "python"
            | "code"
            | "debug"
    )
}

pub(super) fn clean_job_title(title: &str) -> (Option<String>, bool) {
    let Some(first) = single_line_summary(title) else {
        return (None, false);
    };
    let mut cleaned = first.as_str();
    let mut code_prefix = false;
    if let Some((prefix, rest)) = cleaned.split_once(':') {
        let p = prefix.trim().to_ascii_lowercase();
        let rest = rest.trim();
        if !rest.is_empty() {
            if matches!(p.as_str(), "bash" | "sh" | "zsh" | "shell" | "run_command" | "execute" | "exec" | "eval" | "python" | "code") {
                cleaned = rest;
                code_prefix = true;
            } else if matches!(p.as_str(), "run" | "running" | "task" | "subagent" | "agent") {
                cleaned = rest;
            }
        }
    }
    if is_generic_job_title(cleaned) {
        (None, false)
    } else {
        (Some(cleaned.to_owned()), code_prefix)
    }
}

pub(super) fn title_matches_command(title: &str, command: &str) -> bool {
    if title.eq_ignore_ascii_case(command) {
        return true;
    }
    for prefix in ["run ", "running ", "exec ", "execute "] {
        if title.len() > prefix.len()
            && title[..prefix.len()].eq_ignore_ascii_case(prefix)
            && title[prefix.len()..].trim().eq_ignore_ascii_case(command)
        {
            return true;
        }
    }
    false
}

/// Builds a concise, human-friendly summary for a full-width job card from the
/// tool's icon category, ACP title, and optional `rawInput` JSON payload.
pub(super) fn describe_job(icon: ToolIcon, title: &str, raw_input: Option<&serde_json::Value>) -> JobSummary {
    let raw_obj = raw_input.and_then(serde_json::Value::as_object);
    let (clean_title, code_prefix) = clean_job_title(title);

    match icon {
        ToolIcon::Bash => {
            let summary = raw_obj
                .and_then(|m| json_str(m, &["toolSummary", "description", "summary"]))
                .and_then(single_line_summary);
            let command = raw_obj
                .and_then(|m| json_str(m, &["CommandLine", "command", "cmd", "script"]))
                .and_then(single_line_summary);
            if let Some(headline) = summary {
                let detail = command.filter(|c| !c.eq_ignore_ascii_case(&headline));
                JobSummary { headline, detail, headline_mono: false }
            } else if let (Some(t), Some(c)) = (clean_title.as_ref(), command.as_ref()) {
                if title_matches_command(t, c) {
                    JobSummary { headline: c.clone(), detail: None, headline_mono: true }
                } else {
                    JobSummary { headline: t.clone(), detail: Some(c.clone()), headline_mono: false }
                }
            } else if let Some(c) = command {
                JobSummary { headline: c, detail: None, headline_mono: true }
            } else if let Some(t) = clean_title {
                JobSummary { headline: t, detail: None, headline_mono: code_prefix }
            } else {
                JobSummary { headline: "Shell command".to_owned(), detail: None, headline_mono: false }
            }
        }
        ToolIcon::Task => {
            let role = raw_obj
                .and_then(|m| json_str(m, &["Role", "role", "description", "toolSummary", "summary", "subagent_type", "TypeName", "name"]))
                .and_then(single_line_summary);
            let prompt = raw_obj
                .and_then(|m| json_str(m, &["Prompt", "prompt", "task", "instructions"]))
                .and_then(single_line_summary);
            if let Some(headline) = role {
                let detail = prompt.filter(|p| !p.eq_ignore_ascii_case(&headline));
                JobSummary { headline, detail, headline_mono: false }
            } else if let Some(headline) = clean_title {
                let detail = prompt.filter(|p| !p.eq_ignore_ascii_case(&headline));
                JobSummary { headline, detail, headline_mono: false }
            } else if let Some(headline) = prompt {
                JobSummary { headline, detail: None, headline_mono: false }
            } else {
                JobSummary { headline: "Subagent task".to_owned(), detail: None, headline_mono: false }
            }
        }
        _ => {
            let summary = raw_obj
                .and_then(|m| json_str(m, &["toolSummary", "description", "summary"]))
                .and_then(single_line_summary);
            let code = raw_obj
                .and_then(|m| json_str(m, &["code", "expression", "script", "source"]))
                .and_then(single_line_summary);
            if let Some(headline) = summary {
                let detail = code.filter(|c| !c.eq_ignore_ascii_case(&headline));
                JobSummary { headline, detail, headline_mono: false }
            } else if let Some(headline) = clean_title {
                let detail = code.filter(|c| !c.eq_ignore_ascii_case(&headline));
                JobSummary { headline, detail, headline_mono: code_prefix }
            } else if let Some(headline) = code {
                JobSummary { headline, detail: None, headline_mono: true }
            } else {
                JobSummary { headline: "Evaluate code".to_owned(), detail: None, headline_mono: false }
            }
        }
    }
}

/// Returns the full raw command/code/prompt for a job card's expanded drawer
/// when it was multi-line or long enough to be truncated in the collapsed header.
pub(super) fn job_full_input(icon: ToolIcon, raw_input: Option<&serde_json::Value>) -> Option<String> {
    let raw_obj = raw_input?.as_object()?;
    let keys: &[&str] = match icon {
        ToolIcon::Bash => &["CommandLine", "command", "cmd", "script"],
        ToolIcon::Task => &["Prompt", "prompt", "task", "instructions"],
        _ => &["code", "expression", "script", "source"],
    };
    let full = json_str(raw_obj, keys)?.trim();
    if full.contains('\n') || full.chars().count() > 80 {
        Some(full.to_owned())
    } else {
        None
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SubagentSummary {
    /// Human-readable role or job title (e.g. "Codebase Researcher", "Explore auth flow").
    pub(super) role: String,
    /// Kind/type pill shown next to the role (e.g. "research", "Explore", "workflow", "subagent").
    pub(super) badge: String,
    /// Optional explicit model override (omits "inherit"/"default").
    pub(super) model: Option<String>,
    /// Optional workspace/isolation mode (omits "inherit"/"default").
    pub(super) workspace: Option<String>,
    /// Natural-language brief preview shown in the card body (proportional font).
    pub(super) brief: Option<String>,
    /// Full prompt/instructions text for the expanded drawer.
    pub(super) full_prompt: Option<String>,
}

pub(super) fn collapse_prose_preview(raw: &str, max_chars: usize) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    if collapsed.chars().count() <= max_chars {
        Some(collapsed)
    } else {
        let mut out: String = collapsed.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        Some(out)
    }
}

pub(super) fn non_default_meta(raw: Option<&str>) -> Option<String> {
    let trimmed = raw?.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("inherit")
        || trimmed.eq_ignore_ascii_case("default")
        || trimmed.eq_ignore_ascii_case("auto")
    {
        None
    } else {
        Some(trimmed.to_owned())
    }
}

/// Extracts structured identity, metadata pills, and natural-language brief for
/// a delegated subagent/workflow card from ACP tool metadata and `rawInput`.
pub(super) fn describe_subagent(
    name: Option<&str>,
    title: &str,
    raw_input: Option<&serde_json::Value>,
) -> SubagentSummary {
    let raw_obj = raw_input.and_then(serde_json::Value::as_object);
    let (clean_title, _) = clean_job_title(title);
    let is_workflow = name
        .map(|n| n.trim().eq_ignore_ascii_case("run_workflow"))
        .unwrap_or(false)
        || title.trim().to_ascii_lowercase().starts_with("workflow");

    let agent_type = raw_obj
        .and_then(|m| json_str(m, &["subagent_type", "TypeName", "agent_type", "agent", "type"]))
        .and_then(single_line_summary);

    let role_field = raw_obj
        .and_then(|m| json_str(m, &["Role", "role", "description", "toolSummary", "summary", "title", "name"]))
        .and_then(single_line_summary)
        .filter(|s| !is_generic_job_title(s));

    let full_prompt = raw_obj
        .and_then(|m| json_str(m, &["Prompt", "prompt", "task", "instructions", "context"]))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    let role = role_field
        .or(clean_title)
        .or_else(|| agent_type.clone())
        .unwrap_or_else(|| if is_workflow { "Workflow".to_owned() } else { "Subagent".to_owned() });

    let badge = match agent_type {
        Some(kind) if !kind.eq_ignore_ascii_case(&role) => kind,
        _ if is_workflow => "workflow".to_owned(),
        _ => "subagent".to_owned(),
    };

    let model = non_default_meta(raw_obj.and_then(|m| json_str(m, &["Model", "model"])));
    let workspace = non_default_meta(raw_obj.and_then(|m| json_str(m, &["Workspace", "workspace", "isolation"])));

    let brief = full_prompt
        .as_deref()
        .and_then(|p| collapse_prose_preview(p, 200))
        .filter(|b| !b.eq_ignore_ascii_case(&role));

    SubagentSummary { role, badge, model, workspace, brief, full_prompt }
}

pub(super) fn subagent_show_full_brief(summary: &SubagentSummary) -> bool {
    let Some(full) = summary.full_prompt.as_deref() else {
        return false;
    };
    if full.eq_ignore_ascii_case(&summary.role) {
        return false;
    }
    full.contains('\n') || full.chars().count() > 110
}

/// Condenses a subagent's Markdown/prose output into a clean 1-line excerpt for
/// the collapsed card footer, stripping leading Markdown markers and fenced blocks.
pub(super) fn subagent_output_preview(output: &str) -> Option<String> {
    let mut parts = Vec::new();
    let mut len = 0usize;
    let mut in_fence = false;
    for raw_line in output.lines() {
        let trimmed = raw_line.trim();
        if trimmed.starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if in_fence {
            continue;
        }
        let stripped = trimmed
            .trim_start_matches(['#', '>', '-', '*', '+'])
            .trim();
        if stripped.is_empty() {
            continue;
        }
        let cleaned = stripped.replace("**", "").replace('`', "");
        let cleaned = cleaned.trim();
        if cleaned.is_empty() {
            continue;
        }
        len += cleaned.chars().count();
        parts.push(cleaned.to_owned());
        if len >= 140 || parts.len() >= 2 {
            break;
        }
    }
    if parts.is_empty() {
        return None;
    }
    collapse_prose_preview(&parts.join(" · "), 140)
}

/// Returns `(primary_hex, secondary_hex, label_hex)` for a subagent card based
/// on its kind badge and role so delegated agents stand apart from flat neutral
/// execution cards and sibling subagents remain visually distinct.
pub(super) fn subagent_palette(badge: &str, role: &str) -> (u32, u32, u32) {
    let probe = format!("{} {}", badge.trim(), role.trim()).to_ascii_lowercase();
    if probe.contains("research")
        || probe.contains("explore")
        || probe.contains("search")
        || probe.contains("scout")
    {
        (0x38bdf8, 0x6366f1, 0xe0f2fe)
    } else if probe.contains("plan") || probe.contains("architect") || probe.contains("design") {
        (0xa78bfa, 0xd946ef, 0xf3e8ff)
    } else if probe.contains("review")
        || probe.contains("audit")
        || probe.contains("verify")
        || probe.contains("test")
        || probe.contains("qa")
    {
        (0x2dd4bf, 0x10b981, 0xccfbf1)
    } else if probe.contains("debug") || probe.contains("fix") || probe.contains("bug") {
        (0xfb7185, 0xf59e0b, 0xffe4e6)
    } else if probe.contains("workflow") || probe.contains("swarm") || probe.contains("orchestrat") {
        (0x60a5fa, 0x8b5cf6, 0xdbeafe)
    } else {
        (0x818cf8, 0xa855f7, 0xe0e7ff)
    }
}

pub(super) fn subagent_status_label(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Pending => "Queued",
        ToolStatus::InProgress => "Working",
        ToolStatus::Completed => "Done",
        ToolStatus::Failed => "Failed",
        ToolStatus::Cancelled => "Stopped",
    }
}

/// Circular tinted bot avatar badge with a concentric orbital spinner ring while
/// the subagent is active.
pub(super) fn subagent_avatar(palette: Memo<(u32, u32, u32)>, status: Signal<ToolStatus>) -> View {
    view()
        .relative()
        .w(px(30.0))
        .h(px(30.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .child(
            view()
                .w(px(26.0))
                .h(px(26.0))
                .rounded_full()
                .items_center()
                .justify_center()
                .border_1()
                .bg_linear_to_br()
                .gradient_from(move || {
                    if status.get() == ToolStatus::Failed {
                        Hsla::from(error_tone()).opacity(0.28)
                    } else {
                        Hsla::from(rgb(palette.get().0)).opacity(0.28)
                    }
                })
                .gradient_to(move || {
                    if status.get() == ToolStatus::Failed {
                        Hsla::from(error_tone()).opacity(0.10)
                    } else {
                        Hsla::from(rgb(palette.get().1)).opacity(0.14)
                    }
                })
                .border_color(move || {
                    if status.get() == ToolStatus::Failed {
                        Hsla::from(error_tone()).opacity(0.55)
                    } else if job_is_running(status.get()) {
                        Hsla::from(rgb(palette.get().0)).opacity(0.18)
                    } else {
                        Hsla::from(rgb(palette.get().0)).opacity(0.42)
                    }
                })
                .child(
                    svg(ImageSrc::svg_markup(ToolIcon::Task.svg()))
                        .w(px(14.0))
                        .h(px(14.0))
                        .text_color(move || {
                            if status.get() == ToolStatus::Failed {
                                Hsla::from(error_tone())
                            } else {
                                Hsla::from(rgb(palette.get().2))
                            }
                        }),
                ),
        )
        .child(when(
            move || job_is_running(status.get()),
            move || {
                if reduce_motion() {
                    return view()
                        .absolute()
                        .inset_0()
                        .rounded_full()
                        .border_2()
                        .border_color(move || Hsla::from(rgb(palette.get().0)).opacity(0.55));
                }
                let angle = animated_value(0.0);
                let spin = Animation::timing(&angle, 360.0, Timing::new(950.0, Easing::Linear)).looped(None);
                let _ = spin.start();
                cleanup(move || spin.stop());
                view()
                    .absolute()
                    .inset_0()
                    .rounded_full()
                    .border_2()
                    .border_color(move || Hsla::from(rgb(palette.get().0)).opacity(0.16))
                    .border_t_color(move || Hsla::from(rgb(palette.get().0)))
                    .bind_rotate(&angle)
            },
        ))
}


pub(super) fn tool_group_row(
    shell: Shell,
    cwd: String,
    group: ToolGroupSignals,
    active_todo: Signal<Option<ToolSignals>>,
    superseded_todos: Signal<HashSet<u64>>,
    path_cache_rev: Signal<u64>,
) -> AnyElement {
    let has_visible = computed(move || {
        let active = active_todo.get();
        group
            .tools
            .with(|list| list.iter().copied().any(|t| !is_todo_hidden_inline(t, active, superseded_todos)))
    });
    when(move || has_visible.get(), move || {
        let item_cwd = cwd.clone();
        let drawer_cwd = cwd.clone();
        view()
            .w_full()
            .gap_2()
            .child(
                view()
                    .w_full()
                    .flex_row()
                    .flex_wrap()
                    .gap_2()
                    .child(each(
                        move || {
                            let active = active_todo.get();
                            group.tools.with(|list| {
                                list.iter()
                                    .copied()
                                    .filter(|t| !is_todo_hidden_inline(*t, active, superseded_todos))
                                    .collect::<Vec<_>>()
                            })
                        },
                        |t| t.key,
                        move |item, _| {
                            tool_item(shell, item_cwd.clone(), item.get_untracked(), group.selected, path_cache_rev)
                        },
                    )),
            )
            .child(dynamic(move || {
                let sel_key = group.selected.get()?;
                let tool = group.tools.with_untracked(|list| list.iter().find(|t| t.key == sel_key).copied())?;
                let ic = tool_icon_of(tool);
                if ic.is_job() || ic.is_todo() {
                    return None;
                }
                Some(tool_detail_drawer(shell, drawer_cwd.clone(), tool, group.selected))
            }))
    })
    .into_element()
}

pub(super) fn tool_item(
    shell: Shell,
    cwd: String,
    tool: ToolSignals,
    selected: Signal<Option<u64>>,
    path_cache_rev: Signal<u64>,
) -> impl IntoElement {
    let icon = computed(move || tool_icon_of(tool));
    dynamic(move || {
        let ic = icon.get();
        if ic.is_subagent() {
            tool_subagent_card(shell, cwd.clone(), tool, path_cache_rev).into_element()
        } else if ic.is_todo() {
            tool_todo_card(tool).into_element()
        } else if ic.is_job() {
            tool_job_card(tool, selected).into_element()
        } else {
            tool_tile(tool, selected).into_element()
        }
    })
}

/// Dedicated card for delegated subagents and workflows, visually distinct from
/// flat shell/eval execution cards via a tinted gradient surface, 3px left
/// branch rail, circular bot avatar with orbital activity ring, identity/model
/// metadata pills, proportional prose brief, collapsed reply preview, and
/// native Markdown output drawer with clickable file links.
pub(super) fn tool_subagent_card(
    shell: Shell,
    cwd: String,
    tool: ToolSignals,
    path_cache_rev: Signal<u64>,
) -> impl IntoElement {
    let is_expanded = move || tool.expanded.get();
    let toggle = move || tool.expanded.update(|open| *open = !*open);

    let summary = computed(move || {
        let name = tool.name.get();
        let title = tool.title.get();
        tool.raw_input.with(|raw| describe_subagent(name.as_deref(), &title, raw.as_ref()))
    });
    let palette = computed(move || {
        let vm = summary.get();
        subagent_palette(&vm.badge, &vm.role)
    });

    let revealed_at = tool.animate_in.get_untracked();
    if revealed_at.is_some() {
        tool.animate_in.set(None);
    }
    let animate = should_animate_tool_tile(revealed_at, nsh_core::time::unix_ms(), reduce_motion());

    let md_cwd = cwd.clone();
    let click_cwd = cwd;

    let card = view()
        .relative()
        .w_full()
        .flex_shrink_0()
        .rounded(px(RADIUS))
        .overflow_hidden()
        .border_1()
        .border_color(move || {
            let status = tool.status.get();
            if status == ToolStatus::Failed {
                Hsla::from(error_tone()).opacity(0.45)
            } else {
                let (primary, _, _) = palette.get();
                let alpha = if job_is_running(status) {
                    0.38
                } else if is_expanded() {
                    0.34
                } else {
                    0.22
                };
                Hsla::from(rgb(primary)).opacity(alpha)
            }
        })
        .bg_linear_to_br()
        .gradient_from(move || {
            let base = theme::current().vars.bg_widget;
            if tool.status.get() == ToolStatus::Failed {
                Hsla::from(rgb(theme::mix(0xf87171, 0.14, base)))
            } else {
                let (primary, _, _) = palette.get();
                let pct = if is_expanded() { 0.15 } else { 0.11 };
                Hsla::from(rgb(theme::mix(primary, pct, base)))
            }
        })
        .gradient_to(move || {
            let base = theme::current().vars.bg_widget;
            if tool.status.get() == ToolStatus::Failed {
                Hsla::from(rgb(theme::mix(0xf87171, 0.05, base)))
            } else {
                let (_, secondary, _) = palette.get();
                let pct = if is_expanded() { 0.06 } else { 0.04 };
                Hsla::from(rgb(theme::mix(secondary, pct, base)))
            }
        })
        // 3px left vertical branch rail signaling a delegated child agent thread.
        .child(
            view()
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .w(px(3.0))
                .bg(move || {
                    let status = tool.status.get();
                    if status == ToolStatus::Failed {
                        Hsla::from(error_tone()).opacity(0.9)
                    } else {
                        let (primary, _, _) = palette.get();
                        let alpha = if job_is_running(status) {
                            0.95
                        } else if status == ToolStatus::Cancelled {
                            0.35
                        } else {
                            0.6
                        };
                        Hsla::from(rgb(primary)).opacity(alpha)
                    }
                }),
        )
        // Main clickable header: circular bot avatar + identity/pills/brief + status/chevron.
        .child(
            view()
                .w_full()
                .flex_row()
                .items_start()
                .gap(px(10.0))
                .pl(px(14.0))
                .pr_3()
                .py(px(11.0))
                .cursor_pointer()
                .hover(|s| s.bg(rgba(0xffffff08)))
                .on_press(toggle)
                .child(subagent_avatar(palette, tool.status))
                .child(
                    view().flex_1().min_w(px(0.0)).child(dynamic(move || {
                        let vm = summary.get();
                        let (primary, _, label_hex) = palette.get();

                        let mut id_row = view()
                            .w_full()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                text(vm.role)
                                    .number_of_lines(1)
                                    .text_size(px(12.5))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(FG)),
                            )
                            .child(
                                view()
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .px(px(7.0))
                                    .py(px(1.5))
                                    .bg(Hsla::from(rgb(primary)).opacity(0.22))
                                    .child(
                                        text(vm.badge)
                                            .uppercase()
                                            .text_size(px(9.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(Hsla::from(rgb(label_hex))),
                                    ),
                            );

                        if let Some(model) = vm.model {
                            id_row = id_row.child(
                                view()
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .bg(rgba(0xffffff12))
                                    .child(
                                        text(model)
                                            .font_family(terminals::font_family())
                                            .text_size(px(9.5))
                                            .text_color(muted()),
                                    ),
                            );
                        }

                        if let Some(workspace) = vm.workspace {
                            id_row = id_row.child(
                                view()
                                    .flex_shrink_0()
                                    .rounded_full()
                                    .px(px(6.0))
                                    .py(px(1.5))
                                    .bg(rgba(0xffffff12))
                                    .child(
                                        text(workspace)
                                            .font_family(terminals::font_family())
                                            .text_size(px(9.5))
                                            .text_color(faint()),
                                    ),
                            );
                        }

                        let mut col = view().w_full().min_w(px(0.0)).gap(px(4.0)).child(id_row);
                        if let Some(brief) = vm.brief {
                            col = col.child(
                                text(brief)
                                    .w_full()
                                    .number_of_lines(2)
                                    .text_size(px(11.0))
                                    .line_height(px(16.0))
                                    .text_color(muted()),
                            );
                        }
                        col
                    })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .flex_shrink_0()
                        .pt(px(2.0))
                        .child(chip(
                            move || SharedString::from(tool_glyph(tool.status.get())),
                            move || SharedString::from(subagent_status_label(tool.status.get())),
                            move || tool_tone(tool.status.get()),
                        ))
                        .child(
                            text(move || if is_expanded() { "▾" } else { "▸" })
                                .text_size(px(11.0))
                                .text_color(faint()),
                        ),
                ),
        )
        // Collapsed 1-line reply preview strip when the subagent has emitted output.
        .child(dynamic(move || {
            if is_expanded() {
                return None;
            }
            let preview = tool.output.with(|out| subagent_output_preview(out))?;
            let (_, _, label_hex) = palette.get();
            Some(
                view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .gap(px(6.0))
                    .border_t_1()
                    .border_color(rgba(0xffffff12))
                    .bg(rgba(0x00000024))
                    .pl(px(14.0))
                    .pr_3()
                    .py(px(7.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(rgba(0x00000038)))
                    .on_press(toggle)
                    .child(
                        text("↳")
                            .flex_shrink_0()
                            .text_size(px(11.0))
                            .text_color(Hsla::from(rgb(label_hex)).opacity(0.85)),
                    )
                    .child(
                        text(preview)
                            .flex_1()
                            .min_w(px(0.0))
                            .number_of_lines(1)
                            .text_size(px(11.0))
                            .text_color(muted()),
                    )
                    .child(
                        text("Read")
                            .flex_shrink_0()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(faint()),
                    ),
            )
        }))
        // Expanded drawer: optional full BRIEF well + native Markdown RESPONSE.
        .child(when(is_expanded, move || {
            let md_cwd = md_cwd.clone();
            let click_cwd = click_cwd.clone();
            let has_output = computed(move || !tool.output.with(String::is_empty));
            view()
                .w_full()
                .child(dynamic(move || {
                    let vm = summary.get();
                    if !subagent_show_full_brief(&vm) {
                        return None;
                    }
                    let full = vm.full_prompt?;
                    Some(
                        view()
                            .w_full()
                            .border_t_1()
                            .border_color(rgba(0xffffff14))
                            .bg(rgba(0x00000028))
                            .pl(px(14.0))
                            .pr_3()
                            .py_2()
                            .gap(px(4.0))
                            .child(
                                text("BRIEF")
                                    .text_size(px(9.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(faint()),
                            )
                            .child(
                                scroll().max_h(px(130.0)).child(
                                    text(full)
                                        .w_full()
                                        .text_size(px(11.0))
                                        .line_height(px(17.0))
                                        .text_color(muted()),
                                ),
                            ),
                    )
                }))
                .child(dynamic(move || {
                    if !has_output.get() {
                        let empty_label = match tool.status.get() {
                            ToolStatus::Pending => "Waiting for subagent to start…",
                            ToolStatus::InProgress => "Subagent is working…",
                            ToolStatus::Cancelled => "Subagent stopped",
                            ToolStatus::Completed | ToolStatus::Failed => "No response returned",
                        };
                        Some(
                            view()
                                .w_full()
                                .border_t_1()
                                .border_color(rgba(0xffffff14))
                                .pl(px(14.0))
                                .pr_3()
                                .py_2()
                                .child(text(empty_label).italic().text_size(px(11.0)).text_color(faint()))
                                .into_element(),
                        )
                    } else {
                        let link_cwd = md_cwd.clone();
                        let press_cwd = click_cwd.clone();
                        Some(
                            view()
                                .w_full()
                                .border_t_1()
                                .border_color(rgba(0xffffff14))
                                .bg(rgba(0x0000001c))
                                .pl(px(14.0))
                                .pr_3()
                                .py_2()
                                .gap(px(4.0))
                                .child(
                                    text("RESPONSE")
                                        .text_size(px(9.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(faint()),
                                )
                                .child(
                                    scroll().max_h(px(320.0)).child({
                                        warm_workspace_paths(&link_cwd, path_cache_rev);
                                        let memo = Rc::new(RefCell::new(LinkifyMemo::default()));
                                        text_view()
                                            .w_full()
                                            .markdown(move || {
                                                let _rev = path_cache_rev.get();
                                                let is_streaming = job_is_running(tool.status.get());
                                                let raw = tool.output.get();
                                                Some(memo.borrow_mut().linkify_cached(
                                                    &raw,
                                                    &link_cwd,
                                                    is_streaming,
                                                    path_cache_rev,
                                                ))
                                            })
                                            .styles(move || subagent_markdown_styles(shell))
                                            .options(move || MarkdownOptions {
                                                streaming: job_is_running(tool.status.get()),
                                                ..MarkdownOptions::default()
                                            })
                                            .selectable(true)
                                            .code_block_actions(vec![
                                                TextViewCodeAction::new("copy").with_label("Copy"),
                                            ])
                                            .on_link_press(move |ev: &TextViewLinkPressEvent| {
                                                handle_link_press(shell, &press_cwd, ev.url.as_ref());
                                            })
                                    }),
                                )
                                .into_element(),
                        )
                    }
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

pub(super) fn tool_job_card(tool: ToolSignals, selected: Signal<Option<u64>>) -> impl IntoElement {
    let is_selected = move || selected.get() == Some(tool.key);
    let icon = move || tool_icon_of(tool);
    let summary = computed(move || {
        let ic = tool_icon_of(tool);
        let title = tool.title.get();
        tool.raw_input.with(|raw| describe_job(ic, &title, raw.as_ref()))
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
        .bg(move || {
            if is_selected() {
                AdaptiveColor::from(rgba(0xffffff1a))
            } else {
                panel()
            }
        })
        .child(
            view()
                .w_full()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .px_3()
                .py(px(10.0))
                .cursor_pointer()
                .hover(|s| s.bg(rgba(0xffffff0a)))
                .on_press(move || {
                    selected.update(|cur| {
                        *cur = if *cur == Some(tool.key) { None } else { Some(tool.key) };
                    });
                })
                .child(
                    svg(move || ImageSrc::svg_markup(icon().svg()))
                        .w(px(18.0))
                        .h(px(18.0))
                        .flex_shrink_0()
                        .text_color(move || Hsla::from(rgb(icon().color(&theme::current().vars)))),
                )
                .child(
                    view().flex_1().min_w(px(0.0)).child(dynamic(move || {
                        let vm = summary.get();
                        let mut headline = text(vm.headline)
                            .w_full()
                            .number_of_lines(1)
                            .text_size(px(12.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(FG));
                        if vm.headline_mono {
                            headline = headline.font_family(terminals::font_family());
                        }
                        let mut col = view().w_full().min_w(px(0.0)).gap(px(2.0)).child(headline);
                        if let Some(detail) = vm.detail {
                            col = col.child(
                                text(detail)
                                    .w_full()
                                    .number_of_lines(1)
                                    .font_family(terminals::font_family())
                                    .text_size(px(10.5))
                                    .text_color(faint()),
                            );
                        }
                        col
                    })),
                )
                .child(
                    chip(
                        move || SharedString::from(tool_glyph(tool.status.get())),
                        move || SharedString::from(tool.status.get().label()),
                        move || tool_tone(tool.status.get()),
                    )
                    .flex_shrink_0(),
                ),
        )
        .child(when(is_selected, move || {
            view()
                .w_full()
                .child(dynamic(move || {
                    let ic = tool_icon_of(tool);
                    let full = tool.raw_input.with(|raw| job_full_input(ic, raw.as_ref()))?;
                    Some(
                        scroll()
                            .max_h(px(120.0))
                            .border_t_1()
                            .border_color(line())
                            .px_3()
                            .py_2()
                            .child(
                                text(full)
                                    .font_family(terminals::font_family())
                                    .text_size(px(11.0))
                                    .line_height(px(17.0))
                                    .text_color(rgb(FG)),
                            ),
                    )
                }))
                .child(dynamic(move || {
                    let out = tool.output.get();
                    if out.is_empty() {
                        let empty_label = match tool.status.get() {
                            ToolStatus::Pending | ToolStatus::InProgress => "Running…",
                            ToolStatus::Cancelled => "Cancelled",
                            ToolStatus::Completed | ToolStatus::Failed => "No output",
                        };
                        Some(
                            view()
                                .border_t_1()
                                .border_color(line())
                                .px_3()
                                .py_2()
                                .child(text(empty_label).text_size(px(11.0)).text_color(faint()))
                                .into_element(),
                        )
                    } else {
                        Some(
                            scroll()
                                .max_h(px(260.0))
                                .border_t_1()
                                .border_color(line())
                                .px_3()
                                .py_2()
                                .child(
                                    text(out)
                                        .font_family(terminals::font_family())
                                        .text_size(px(11.0))
                                        .line_height(px(18.0))
                                        .text_color(muted()),
                                )
                                .into_element(),
                        )
                    }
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

pub(super) fn tool_tile(tool: ToolSignals, selected: Signal<Option<u64>>) -> impl IntoElement {
    let is_selected = move || selected.get() == Some(tool.key);
    let icon = move || tool_icon_of(tool);
    let label = move || {
        let ic = tool_icon_of(tool);
        let name = tool.name.get();
        let title = tool.title.get();
        icons::tile_label(ic, name.as_deref(), &title)
    };
    let revealed_at = tool.animate_in.get_untracked();
    if revealed_at.is_some() {
        tool.animate_in.set(None);
    }
    let animate = should_animate_tool_tile(revealed_at, nsh_core::time::unix_ms(), reduce_motion());

    let tile = view()
        .relative()
        .w(px(52.0))
        .h(px(52.0))
        .rounded(px(8.0))
        .bg(move || {
            if is_selected() {
                AdaptiveColor::from(rgba(0xffffff1a))
            } else {
                panel()
            }
        })
        .items_center()
        .justify_center()
        .gap(px(3.0))
        .px(px(4.0))
        .py(px(5.0))
        .hover(|s| s.bg(rgba(0xffffff14)))
        .on_press(move || {
            selected.update(|cur| {
                *cur = if *cur == Some(tool.key) { None } else { Some(tool.key) };
            });
        })
        .child(
            text(move || match tool.status.get() {
                ToolStatus::Completed => "",
                other => tool_glyph(other),
            })
            .absolute()
            .top(px(3.0))
            .right(px(4.0))
            .text_size(px(9.0))
            .text_color(move || tool_tone(tool.status.get())),
        )
        .child(
            svg(move || ImageSrc::svg_markup(icon().svg()))
                .w(px(20.0))
                .h(px(20.0))
                .text_color(move || Hsla::from(rgb(icon().color(&theme::current().vars)))),
        )
        .child(
            text(label)
                .w_full()
                .text_center()
                .number_of_lines(1)
                .font_family(terminals::font_family())
                .text_size(px(9.0))
                .text_color(muted()),
        );

    if animate {
        let progress = animated_value(0.0);
        let scale = progress.interpolate(&[0.0, 1.0], &[TOOL_ENTER_SCALE, 1.0]);
        let offset_y = progress.interpolate(&[0.0, 1.0], &[TOOL_ENTER_OFFSET_Y, 0.0]);
        let _ = progress.timing(1.0, TOOL_ENTER_MS, Easing::Bezier(0.16, 1.0, 0.3, 1.0));
        cleanup(move || progress.stop());
        tile.bind_opacity(&progress)
            .bind_scale(&scale)
            .bind_translate_y(&offset_y)
    } else {
        tile
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum DrawerViewTab {
    Diff,
    Input,
    Output,
}

/// Resolves structured diffs for a tool drawer, preferring protocol-provided
/// `ToolCallData.diffs`, then `raw_input` edit diffs, then `Write` content.
pub(super) fn resolve_tool_diffs(
    icon: ToolIcon,
    diffs: &[ToolDiff],
    raw_input: Option<&serde_json::Value>,
) -> Vec<ToolDiff> {
    if !diffs.is_empty() {
        return diffs.to_vec();
    }
    let Some(map) = raw_input.and_then(serde_json::Value::as_object) else {
        return Vec::new();
    };
    let parsed = extract_raw_input_diffs(map);
    if !parsed.is_empty() {
        return parsed;
    }
    if icon == ToolIcon::Write {
        let content = map
            .get("content")
            .or_else(|| map.get("CodeContent"))
            .or_else(|| map.get("text"))
            .and_then(serde_json::Value::as_str);
        if let Some(text) = content {
            let path = map
                .get("file_path")
                .or_else(|| map.get("path"))
                .or_else(|| map.get("TargetFile"))
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned);
            return vec![ToolDiff { path, old_text: None, new_text: text.to_owned() }];
        }
    }
    Vec::new()
}

/// Resolves the best clickable file target for a tool call, preferring
/// structured `locations[0]`, then `diffs[0].path`, then `raw_input`, then title.
pub(super) fn resolve_tool_file_target(
    locations: &[crate::acp::ToolLocation],
    diffs: &[ToolDiff],
    raw_input: Option<&serde_json::Value>,
    title: &str,
    cwd: &str,
) -> Option<(PathBuf, Option<u32>, Option<u32>)> {
    if let Some(loc) = locations.first() {
        let p = Path::new(&loc.path);
        let abs = if p.is_absolute() { p.to_path_buf() } else { Path::new(cwd).join(p) };
        return Some((abs, loc.line, None));
    }
    if let Some(path) = diffs.first().and_then(|d| d.path.as_deref()) {
        let p = Path::new(path);
        let abs = if p.is_absolute() { p.to_path_buf() } else { Path::new(cwd).join(p) };
        return Some((abs, None, None));
    }
    if let Some(map) = raw_input.and_then(serde_json::Value::as_object) {
        if let Some(path) = map
            .get("file_path")
            .or_else(|| map.get("path"))
            .or_else(|| map.get("TargetFile"))
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let p = Path::new(path.trim());
            let abs = if p.is_absolute() { p.to_path_buf() } else { Path::new(cwd).join(p) };
            return Some((abs, None, None));
        }
    }
    extract_file_from_title(title, cwd)
}

fn format_diff_rows_plain(rows: &[DiffRow]) -> String {
    let mut out = String::new();
    for r in rows {
        match r {
            DiffRow::Context(l) => {
                out.push_str("  ");
                out.push_str(l);
                out.push('\n');
            }
            DiffRow::Added(l) => {
                out.push_str("+ ");
                out.push_str(l);
                out.push('\n');
            }
            DiffRow::Removed(l) => {
                out.push_str("- ");
                out.push_str(l);
                out.push('\n');
            }
            DiffRow::Separator(s) => {
                out.push_str(s);
                out.push('\n');
            }
        }
    }
    out
}

fn drawer_tab_pill(
    label: &'static str,
    tab: DrawerViewTab,
    active_tab: Signal<DrawerViewTab>,
    user_picked: Rc<Cell<bool>>,
) -> impl IntoElement {
    let is_active = move || active_tab.get() == tab;
    view()
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(5.0))
        .cursor_pointer()
        .bg(move || if is_active() { rgba(0xffffff1a) } else { rgba(0x00000000) })
        .hover(|s| s.bg(rgba(0xffffff14)))
        .on_press(move || {
            user_picked.set(true);
            active_tab.set(tab);
        })
        .child(
            text(label)
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(move || if is_active() { rgb(FG).into() } else { muted() }),
        )
}

pub(super) fn tool_detail_drawer(shell: Shell, cwd: String, tool: ToolSignals, selected: Signal<Option<u64>>) -> impl IntoElement {
    let icon = computed(move || tool_icon_of(tool));
    let resolved_diffs = computed(move || {
        let ic = icon.get();
        let d = tool.diffs.get();
        tool.raw_input.with(|raw| resolve_tool_diffs(ic, &d, raw.as_ref()))
    });
    let has_diffs = computed(move || !resolved_diffs.with(Vec::is_empty));
    let has_input = computed(move || tool.raw_input.with(Option::is_some));
    let active_tab = signal(if has_diffs.get_untracked() {
        DrawerViewTab::Diff
    } else {
        DrawerViewTab::Output
    });
    // If diffs arrive after the drawer is already opened (streaming tool update),
    // automatically promote to the Diff view unless the user switched tabs.
    let user_picked_tab = Rc::new(Cell::new(false));
    {
        let user_picked = user_picked_tab.clone();
        effect(move || {
            if has_diffs.get() && !user_picked.get() {
                active_tab.set(DrawerViewTab::Diff);
            }
        });
    }
    let copied = signal(false);
    let title_cwd = cwd.clone();
    let changes_cwd = cwd.clone();

    let tab_pill_up1 = user_picked_tab.clone();
    let tab_pill_up2 = user_picked_tab.clone();
    let tab_pill_up3 = user_picked_tab.clone();

    view()
        .w_full()
        .rounded(px(RADIUS))
        .overflow_hidden()
        .bg(move || panel())
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .px_3()
                .py(px(8.0))
                .gap_2()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            svg(move || ImageSrc::svg_markup(icon.get().svg()))
                                .w(px(16.0))
                                .h(px(16.0))
                                .flex_shrink_0()
                                .text_color(move || Hsla::from(rgb(icon.get().color(&theme::current().vars)))),
                        )
                        .child(dynamic(move || {
                            let t = tool.title.get();
                            let locs = tool.locations.get();
                            let diffs = resolved_diffs.get();
                            let target = tool.raw_input.with(|raw| {
                                resolve_tool_file_target(&locs, &diffs, raw.as_ref(), &t, &title_cwd)
                            });
                            if let Some((abs, line, col)) = target {
                                let open_cwd = title_cwd.clone();
                                Some(
                                    text(t)
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .number_of_lines(1)
                                        .font_family(terminals::font_family())
                                        .text_size(px(11.0))
                                        .underline()
                                        .cursor_pointer()
                                        .text_color(move || Hsla::from(rgb(theme::current().vars.info)))
                                        .on_press(move || open_file_in_rivet(shell, &open_cwd, &abs, line, col))
                                        .into_element(),
                                )
                            } else {
                                Some(
                                    text(t)
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .number_of_lines(1)
                                        .font_family(terminals::font_family())
                                        .text_size(px(11.0))
                                        .text_color(rgb(FG))
                                        .into_element(),
                                )
                            }
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .flex_shrink_0()
                        .child(when(
                            move || matches!(icon.get(), ToolIcon::Edit | ToolIcon::Write),
                            move || {
                                let cwd = changes_cwd.clone();
                                view()
                                    .px(px(7.0))
                                    .py(px(2.0))
                                    .rounded(px(5.0))
                                    .bg(rgba(0xffffff0f))
                                    .hover(|s| s.bg(rgba(0xffffff1a)))
                                    .cursor_pointer()
                                    .on_press(move || {
                                        let locs = tool.locations.get_untracked();
                                        let diffs = resolved_diffs.get_untracked();
                                        let title = tool.title.get_untracked();
                                        let target_path = tool.raw_input.with_untracked(|raw| {
                                            resolve_tool_file_target(&locs, &diffs, raw.as_ref(), &title, &cwd)
                                                .map(|(p, _, _)| p.to_string_lossy().into_owned())
                                        });
                                        shell.open_changes_file(cwd.clone(), target_path);
                                    })
                                    .child(
                                        text("Review in Changes")
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(move || Hsla::from(rgb(theme::current().vars.info))),
                                    )
                            },
                        ))
                        .child(when(
                            move || has_diffs.get() || has_input.get(),
                            move || {
                                let up1 = tab_pill_up1.clone();
                                let up2 = tab_pill_up2.clone();
                                let up3 = tab_pill_up3.clone();
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(2.0))
                                    .rounded(px(6.0))
                                    .bg(rgba(0x00000033))
                                    .p(px(2.0))
                                    .child(when(move || has_diffs.get(), {
                                        let up = up1.clone();
                                        move || drawer_tab_pill("Diff", DrawerViewTab::Diff, active_tab, up.clone())
                                    }))
                                    .child(drawer_tab_pill("Output", DrawerViewTab::Output, active_tab, up2.clone()))
                                    .child(when(move || has_input.get(), {
                                        let up = up3.clone();
                                        move || drawer_tab_pill("Input", DrawerViewTab::Input, active_tab, up.clone())
                                    }))
                            },
                        ))
                        .child(
                            view()
                                .px(px(6.0))
                                .py(px(2.0))
                                .rounded(px(5.0))
                                .bg(rgba(0xffffff0a))
                                .hover(|s| s.bg(rgba(0xffffff16)))
                                .cursor_pointer()
                                .on_press(move || {
                                    let text_to_copy = match active_tab.get_untracked() {
                                        DrawerViewTab::Diff => {
                                            let diffs = resolved_diffs.get_untracked();
                                            let (rows, _, _) = build_diff_rows_from_diffs(&diffs, 2000, false);
                                            format_diff_rows_plain(&rows)
                                        }
                                        DrawerViewTab::Input => tool
                                            .raw_input
                                            .with_untracked(|v| {
                                                v.as_ref()
                                                    .and_then(|val| serde_json::to_string_pretty(val).ok())
                                                    .unwrap_or_default()
                                            }),
                                        DrawerViewTab::Output => tool.output.get_untracked(),
                                    };
                                    if !text_to_copy.is_empty() {
                                        set_clipboard(text_to_copy);
                                        copied.set(true);
                                        set_timeout(Duration::from_millis(1200), move || copied.set(false));
                                    }
                                })
                                .child(
                                    text(move || if copied.get() { "Copied" } else { "Copy" })
                                        .text_size(px(10.0))
                                        .text_color(move || {
                                            if copied.get() {
                                                Hsla::from(rgb(theme::current().vars.success))
                                            } else {
                                                muted().into()
                                            }
                                        }),
                                ),
                        )
                        .child(chip(
                            move || SharedString::from(tool_glyph(tool.status.get())),
                            move || SharedString::from(tool.status.get().label()),
                            move || tool_tone(tool.status.get()),
                        ))
                        .child(
                            text("×")
                                .px_1()
                                .text_size(px(13.0))
                                .text_color(faint())
                                .hover(|s| s.text_color(rgb(FG)))
                                .on_press(move || selected.set(None)),
                        ),
                ),
        )
        .child(dynamic(move || {
            let tab = active_tab.get();
            match tab {
                DrawerViewTab::Diff => {
                    let diffs = resolved_diffs.get();
                    if diffs.is_empty() {
                        return Some(
                            view()
                                .border_t_1()
                                .border_color(line())
                                .px_3()
                                .py_2()
                                .child(text("No diff available").text_size(px(11.0)).text_color(faint()))
                                .into_element(),
                        );
                    }
                    let (rows, added, removed) = build_diff_rows_from_diffs(&diffs, 240, false);
                    Some(
                        view()
                            .border_t_1()
                            .border_color(line())
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap(px(8.0))
                                    .px_3()
                                    .py(px(4.0))
                                    .bg(rgba(0x00000024))
                                    .child(
                                        text(format!("+{added}"))
                                            .font_family(terminals::font_family())
                                            .text_size(px(10.0))
                                            .text_color(move || Hsla::from(rgb(theme::current().vars.success))),
                                    )
                                    .child(
                                        text(format!("-{removed}"))
                                            .font_family(terminals::font_family())
                                            .text_size(px(10.0))
                                            .text_color(move || Hsla::from(rgb(theme::current().vars.error))),
                                    ),
                            )
                            .child(
                                scroll()
                                    .max_h(px(320.0))
                                    .px_3()
                                    .py_2()
                                    .child(render_diff_rows(&rows)),
                            )
                            .into_element(),
                    )
                }
                DrawerViewTab::Input => {
                    let pretty = tool.raw_input.with(|v| {
                        v.as_ref()
                            .and_then(|val| serde_json::to_string_pretty(val).ok())
                            .unwrap_or_default()
                    });
                    if pretty.is_empty() {
                        Some(
                            view()
                                .border_t_1()
                                .border_color(line())
                                .px_3()
                                .py_2()
                                .child(text("No input").text_size(px(11.0)).text_color(faint()))
                                .into_element(),
                        )
                    } else {
                        Some(
                            scroll()
                                .max_h(px(260.0))
                                .border_t_1()
                                .border_color(line())
                                .px_3()
                                .py_2()
                                .child(
                                    text(pretty)
                                        .font_family(terminals::font_family())
                                        .text_size(px(11.0))
                                        .line_height(px(18.0))
                                        .text_color(muted()),
                                )
                                .into_element(),
                        )
                    }
                }
                DrawerViewTab::Output => {
                    let out = tool.output.get();
                    if out.is_empty() {
                        Some(
                            view()
                                .border_t_1()
                                .border_color(line())
                                .px_3()
                                .py_2()
                                .child(text("No output").text_size(px(11.0)).text_color(faint()))
                                .into_element(),
                        )
                    } else {
                        Some(
                            scroll()
                                .max_h(px(260.0))
                                .border_t_1()
                                .border_color(line())
                                .px_3()
                                .py_2()
                                .child(
                                    text(out)
                                        .font_family(terminals::font_family())
                                        .text_size(px(11.0))
                                        .line_height(px(18.0))
                                        .text_color(muted()),
                                )
                                .into_element(),
                        )
                    }
                }
            }
        }))
}


