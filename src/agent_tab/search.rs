use nsh_base::input;
use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SearchMatch {
    pub(super) entry_key: u64,
    pub(super) turn_index: usize,
    pub(super) count: usize,
    pub(super) is_thought: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TurnTick {
    pub(super) turn_index: usize,
    pub(super) entry_key: u64,
    pub(super) preview: String,
    pub(super) has_error: bool,
    pub(super) has_edit: bool,
    pub(super) match_count: usize,
}

fn count_case_insensitive(haystack: &str, needle_lower: &str) -> usize {
    if needle_lower.is_empty() || haystack.is_empty() {
        return 0;
    }
    haystack.to_ascii_lowercase().matches(needle_lower).count()
}

/// Searches all transcript entries (`User`, `Assistant`, `Thought`, `ToolGroup`)
/// case-insensitively for `query`.
pub(super) fn find_transcript_matches(entries: &[ThreadEntry], query: &str) -> Vec<SearchMatch> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    let mut matches = Vec::new();
    let mut turn_index = 0usize;
    let mut seen_any_user = false;
    for entry in entries {
        if matches!(entry.kind, EntryKind::User { .. }) {
            if seen_any_user {
                turn_index += 1;
            }
            seen_any_user = true;
        }
        let (count, is_thought) = match &entry.kind {
            EntryKind::User { text, .. } => (text.with_untracked(|s| count_case_insensitive(s, &q)), false),
            EntryKind::Assistant { text, .. } => (text.with_untracked(|s| count_case_insensitive(s, &q)), false),
            EntryKind::Thought { text, .. } => (text.with_untracked(|s| count_case_insensitive(s, &q)), true),
            EntryKind::ToolGroup(group) => {
                let c = group.tools.with_untracked(|tools| {
                    tools
                        .iter()
                        .map(|t| {
                            t.title.with_untracked(|s| count_case_insensitive(s, &q))
                                + t.output.with_untracked(|s| count_case_insensitive(s, &q))
                        })
                        .sum::<usize>()
                });
                (c, false)
            }
        };
        if count > 0 {
            matches.push(SearchMatch {
                entry_key: entry.key,
                turn_index,
                count,
                is_thought,
            });
        }
    }
    matches
}

fn clean_turn_preview(raw: &str) -> String {
    let single = raw
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if single.chars().count() <= 68 {
        single
    } else {
        let mut out: String = single.chars().take(67).collect();
        out.push('…');
        out
    }
}

/// Groups transcript entries into turn ticks for the right-gutter outline rail.
pub(super) fn build_turn_outline(entries: &[ThreadEntry], matches: &[SearchMatch]) -> Vec<TurnTick> {
    let mut ticks: Vec<TurnTick> = Vec::new();
    for entry in entries {
        match &entry.kind {
            EntryKind::User { text, .. } => {
                let idx = ticks.len();
                let preview = text.with_untracked(|s| clean_turn_preview(s));
                ticks.push(TurnTick {
                    turn_index: idx,
                    entry_key: entry.key,
                    preview: if preview.is_empty() {
                        format!("Turn {}", idx + 1)
                    } else {
                        preview
                    },
                    has_error: false,
                    has_edit: false,
                    match_count: 0,
                });
            }
            EntryKind::Assistant { turn_meta, .. } => {
                if ticks.is_empty() {
                    ticks.push(TurnTick {
                        turn_index: 0,
                        entry_key: entry.key,
                        preview: "Assistant".to_owned(),
                        has_error: false,
                        has_edit: false,
                        match_count: 0,
                    });
                }
                if let Some(last) = ticks.last_mut() {
                    if turn_meta.with_untracked(|m| m.as_ref().is_some_and(|tm| !tm.edited_files.is_empty())) {
                        last.has_edit = true;
                    }
                }
            }
            EntryKind::Thought { .. } => {
                if ticks.is_empty() {
                    ticks.push(TurnTick {
                        turn_index: 0,
                        entry_key: entry.key,
                        preview: "Thought".to_owned(),
                        has_error: false,
                        has_edit: false,
                        match_count: 0,
                    });
                }
            }
            EntryKind::ToolGroup(group) => {
                if ticks.is_empty() {
                    ticks.push(TurnTick {
                        turn_index: 0,
                        entry_key: entry.key,
                        preview: "Tools".to_owned(),
                        has_error: false,
                        has_edit: false,
                        match_count: 0,
                    });
                }
                if let Some(last) = ticks.last_mut() {
                    group.tools.with_untracked(|tools| {
                        for t in tools {
                            if t.status.get_untracked() == ToolStatus::Failed {
                                last.has_error = true;
                            }
                            if matches!(tool_icon_untracked(*t), ToolIcon::Edit | ToolIcon::Write) {
                                last.has_edit = true;
                            }
                        }
                    });
                }
            }
        }
    }
    for m in matches {
        if let Some(tick) = ticks.get_mut(m.turn_index) {
            tick.match_count += m.count;
        }
    }
    ticks
}

/// Auto-expands a collapsed `EntryKind::Thought` when search jumps to it.
pub(super) fn expand_thought_if_matched(entries: Signal<Vec<ThreadEntry>>, entry_key: u64) {
    entries.with_untracked(|list| {
        if let Some(entry) = list.iter().find(|e| e.key == entry_key) {
            if let EntryKind::Thought { expanded, user_toggled, .. } = entry.kind {
                if !expanded.get_untracked() {
                    user_toggled.set(true);
                    expanded.set(true);
                }
            }
        }
    });
}

/// Floating top-right `Cmd+F` search bar over the transcript.
pub(super) fn transcript_find_bar(
    open: Signal<bool>,
    query: Signal<String>,
    active_idx: Signal<usize>,
    matches: Memo<Vec<SearchMatch>>,
    on_jump: Rc<dyn Fn(usize)>,
    on_close: Rc<dyn Fn()>,
) -> impl IntoElement {
    when(move || open.get(), move || {
        let iref = element_ref();
        let jump_submit = on_jump.clone();
        let jump_prev = on_jump.clone();
        let jump_next = on_jump.clone();
        let close_esc = on_close.clone();
        let close_btn = on_close.clone();

        // Focus the search box as soon as it mounts.
        spawn(async move {
            next_frame().await;
            iref.focus();
        });

        let step_match = {
            let jump = on_jump.clone();
            move |delta: isize| {
                let len = matches.with_untracked(Vec::len);
                if len == 0 {
                    return;
                }
                let cur = active_idx.get_untracked();
                let next = ((cur as isize + delta).rem_euclid(len as isize)) as usize;
                active_idx.set(next);
                jump(next);
            }
        };

        let step_next_key = step_match.clone();
        let step_prev_key = step_match.clone();
        let close_key = on_close.clone();
        effect(move || {
            if !open.get() {
                return;
            }
            let step_n = step_next_key.clone();
            let step_p = step_prev_key.clone();
            let close_k = close_key.clone();
            on_key_with("mod+g", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                step_n(1);
            });
            on_key_with("mod+shift+g", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                step_p(-1);
            });
            let step_p2 = step_prev_key.clone();
            on_key_with("shift+enter", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                step_p2(-1);
            });
            on_key_with("escape", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                close_k();
            });
        });

        view()
            .absolute()
            .top(px(10.0))
            .right(px(28.0))
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .px(px(10.0))
            .py(px(6.0))
            .rounded(px(9.0))
            .bg(rgba(0x0d0f14ee))
            .border_1()
            .border_color(rgba(0xffffff1f))
            .shadow_lg()
            .child(
                input()
                    .element_ref(&iref)
                    .w(px(200.0))
                    .value(move || query.get())
                    .placeholder("Find in transcript…")
                    .font_family(terminals::font_family())
                    .text_size(px(12.0))
                    .text_color(rgb(FG))
                    .on_change(move |next: &str| {
                        query.set(next.to_owned());
                        active_idx.set(0);
                    })
                    .on_submit(move |_: &str| {
                        let len = matches.with_untracked(Vec::len);
                        if len > 0 {
                            let next = (active_idx.get_untracked() + 1) % len;
                            active_idx.set(next);
                            jump_submit(next);
                        }
                    })
                    .on_key_press(move |key: &str| {
                        if key == "Escape" {
                            close_esc();
                        }
                    }),
            )
            .child(
                text(move || {
                    let q = query.get();
                    if q.trim().is_empty() {
                        return String::new();
                    }
                    let len = matches.with(Vec::len);
                    if len == 0 {
                        "0 / 0".to_owned()
                    } else {
                        let cur = active_idx.get().min(len - 1) + 1;
                        format!("{cur} / {len}")
                    }
                })
                .font_family(terminals::font_family())
                .text_size(px(10.0))
                .text_color(faint()),
            )
            .child(
                view()
                    .px(px(5.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .hover(|s| s.bg(rgba(0xffffff16)))
                    .cursor_pointer()
                    .on_press(move || {
                        let len = matches.with_untracked(Vec::len);
                        if len > 0 {
                            let cur = active_idx.get_untracked();
                            let prev = (cur + len - 1) % len;
                            active_idx.set(prev);
                            jump_prev(prev);
                        }
                    })
                    .child(text("↑").text_size(px(11.0)).text_color(muted())),
            )
            .child(
                view()
                    .px(px(5.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .hover(|s| s.bg(rgba(0xffffff16)))
                    .cursor_pointer()
                    .on_press(move || {
                        let len = matches.with_untracked(Vec::len);
                        if len > 0 {
                            let next = (active_idx.get_untracked() + 1) % len;
                            active_idx.set(next);
                            jump_next(next);
                        }
                    })
                    .child(text("↓").text_size(px(11.0)).text_color(muted())),
            )
            .child(
                view()
                    .px(px(5.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .hover(|s| s.bg(rgba(0xffffff16)))
                    .cursor_pointer()
                    .on_press(move || close_btn())
                    .child(text("×").text_size(px(12.0)).text_color(faint())),
            )
    })
}

/// Right-gutter vertical tick rail showing one tick per turn (with error, edit,
/// and search-match indicators) and a hover outline popover with click-to-jump.
pub(super) fn transcript_tick_rail(
    ticks: Memo<Vec<TurnTick>>,
    viewport_w: Signal<f32>,
    on_jump_entry: Rc<dyn Fn(u64)>,
) -> impl IntoElement {
    let hovered = signal(false);
    let visible = computed(move || viewport_w.get() >= 520.0 && ticks.with(|t| t.len() >= 2));

    when(move || visible.get(), move || {
        let jump_tick = on_jump_entry.clone();
        let jump_pop = on_jump_entry.clone();
        view()
            .absolute()
            .top(px(24.0))
            .bottom(px(24.0))
            .right(px(4.0))
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
            .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
            .child(when(move || hovered.get(), move || {
                let jump_pop = jump_pop.clone();
                view()
                    .w(px(240.0))
                    .max_h(px(360.0))
                    .rounded(px(9.0))
                    .bg(rgba(0x0d0f14f0))
                    .border_1()
                    .border_color(rgba(0xffffff18))
                    .shadow_lg()
                    .p(px(6.0))
                    .child(
                        scroll().max_h(px(344.0)).child(
                            view().w_full().gap(px(2.0)).child(each(
                                move || ticks.get(),
                                |t| (t.turn_index, t.entry_key),
                                move |item, _| {
                                    let tick = item.get_untracked();
                                    let target_key = tick.entry_key;
                                    let jump = jump_pop.clone();
                                    view()
                                        .w_full()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .px(px(7.0))
                                        .py(px(4.0))
                                        .rounded(px(6.0))
                                        .cursor_pointer()
                                        .hover(|s| s.bg(rgba(0xffffff14)))
                                        .on_press(move || {
                                            hovered.set(false);
                                            jump(target_key);
                                        })
                                        .child(
                                            text(format!("{}.", tick.turn_index + 1))
                                                .font_family(terminals::font_family())
                                                .text_size(px(10.0))
                                                .text_color(faint()),
                                        )
                                        .child(
                                            text(tick.preview)
                                                .flex_1()
                                                .min_w(px(0.0))
                                                .number_of_lines(1)
                                                .text_size(px(11.0))
                                                .text_color(muted()),
                                        )
                                        .child(when(
                                            move || tick.match_count > 0,
                                            move || {
                                                text(format!("{}", tick.match_count))
                                                    .font_family(terminals::font_family())
                                                    .text_size(px(9.0))
                                                    .text_color(warning())
                                            },
                                        ))
                                },
                            )),
                        ),
                    )
            }))
            .child(
                view()
                    .w(px(14.0))
                    .h_full()
                    .justify_center()
                    .items_center()
                    .gap(px(4.0))
                    .child(each(
                        move || ticks.get(),
                        |t| (t.turn_index, t.entry_key),
                        move |item, _| {
                            let tick = item.get_untracked();
                            let target_key = tick.entry_key;
                            let jump = jump_tick.clone();
                            let has_match = tick.match_count > 0;
                            let has_err = tick.has_error;
                            let has_edit = tick.has_edit;
                            view()
                                .w(px(if has_match { 10.0 } else { 7.0 }))
                                .h(px(if has_match { 4.0 } else { 3.0 }))
                                .rounded_full()
                                .cursor_pointer()
                                .bg(move || {
                                    if has_match {
                                        Hsla::from(warning())
                                    } else if has_err {
                                        Hsla::from(error_tone()).opacity(0.85)
                                    } else if has_edit {
                                        Hsla::from(rgb(theme::current().vars.info)).opacity(0.75)
                                    } else {
                                        Hsla::from(rgb(theme::current().vars.fg)).opacity(0.24)
                                    }
                                })
                                .hover(|s| s.bg(rgb(FG)))
                                .on_press(move || jump(target_key))
                        },
                    )),
            )
    })
}
