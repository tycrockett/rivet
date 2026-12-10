use std::time::Instant;

use crate::hub::engine::spawn_root;
use super::*;

pub(super) fn tool_glyph(status: ToolStatus) -> &'static str {
    match status {
        ToolStatus::Pending => "○",
        ToolStatus::InProgress => "◐",
        ToolStatus::Completed => "✓",
        ToolStatus::Failed => "✕",
        ToolStatus::Cancelled => "■",
    }
}

pub(super) fn tool_tone(status: ToolStatus) -> Rgba {
    match status {
        ToolStatus::Pending => faint(),
        ToolStatus::InProgress => rgb(FG),
        ToolStatus::Completed => success(),
        ToolStatus::Failed => error_tone(),
        ToolStatus::Cancelled => muted(),
    }
}

pub(super) fn format_duration_compact(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms}ms")
    } else if ms < 60_000 {
        format!("{:.1}s", ms as f64 / 1000.0)
    } else {
        let total_secs = ms / 1000;
        let mins = total_secs / 60;
        let secs = total_secs % 60;
        format!("{mins}m {secs}s")
    }
}

pub(super) fn format_tokens_compact(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub(super) fn thought_header_label(streaming: bool, expanded: bool, duration_ms: Option<u64>) -> String {
    let arrow = if expanded { "▾" } else { "▸" };
    if streaming {
        format!("{arrow} Thinking…")
    } else if let Some(ms) = duration_ms {
        format!("{arrow} Thought · {}", format_duration_compact(ms))
    } else {
        format!("{arrow} Thought")
    }
}

fn secret_action_btn(label: impl Into<SharedString>, on_press: impl Fn() + 'static) -> impl IntoElement {
    view()
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(5.0))
        .bg(rgba(0xffffff0f))
        .hover(|s| s.bg(rgba(0xffffff20)))
        .cursor_pointer()
        .on_press(on_press)
        .child(
            text(label.into())
                .font_family(terminals::font_family())
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(muted()),
        )
}

fn secret_thread_card(
    args: String,
    content: String,
    max_w: f32,
    secret_ctx: Option<(Shell, String)>,
) -> View {
    let parsed = crate::secrets::parse_redacted_body(&content);
    let (lookup_key, kind) = match parsed {
        Some((id, kind)) => (id, kind),
        None => {
            let k = if args.trim().is_empty() {
                crate::secrets::SecretKind::Secret
            } else {
                crate::secrets::get_by_id_or_name(args.trim())
                    .map_or(crate::secrets::SecretKind::Secret, |s| s.kind)
            };
            (args.trim().to_owned(), k)
        }
    };
    let display_name = if !args.trim().is_empty() {
        args.trim().to_owned()
    } else {
        kind.badge().to_owned()
    };

    let revealed = signal(false);
    let feedback = signal(None::<(String, bool)>);

    let header = view()
        .w_full()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .min_w(px(0.0))
                .flex_1()
                .child(text("🔒").text_size(px(11.0)).flex_shrink_0())
                .child(
                    text(display_name.clone())
                        .font_family(terminals::font_family())
                        .text_size(px(11.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .number_of_lines(1)
                        .text_color(warning()),
                )
                .child(
                    text(kind.badge())
                        .font_family(terminals::font_family())
                        .text_size(px(9.5))
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .bg(rgba(0xffffff12))
                        .text_color(muted()),
                ),
        )
        .child(
            text("Hidden from AI")
                .font_family(terminals::font_family())
                .text_size(px(9.5))
                .font_weight(FontWeight::MEDIUM)
                .px(px(6.0))
                .py(px(1.5))
                .rounded_full()
                .bg(Hsla::from(warning()).opacity(0.18))
                .text_color(warning())
                .flex_shrink_0(),
        );

    let value_row = {
        let key_for_peek = lookup_key.clone();
        let name_for_peek = display_name.clone();
        view().w_full().child(
            text(move || {
                if !revealed.get() {
                    return "••••••••••••••••".to_owned();
                }
                crate::secrets::get_by_id_or_name(&key_for_peek)
                    .or_else(|| crate::secrets::get_by_id_or_name(&name_for_peek))
                    .map(|s| s.value)
                    .unwrap_or_else(|| "(secret removed from vault)".to_owned())
            })
            .font_family(terminals::font_family())
            .text_size(px(11.5))
            .text_color(move || if revealed.get() { rgb(FG) } else { faint() }),
        )
    };

    let mut card = view()
        .max_w(px(max_w))
        .rounded(px(8.0))
        .overflow_hidden()
        .bg(rgb(SEMANTIC_CARD_BG))
        .border_1()
        .border_color(Hsla::from(warning()).opacity(0.40))
        .px(px(12.0))
        .py(px(8.0))
        .gap(px(6.0))
        .child(header)
        .child(value_row);

    if let Some((shell, cwd)) = secret_ctx {
        let lookup = move |key: &str, name: &str| {
            crate::secrets::get_by_id_or_name(key)
                .or_else(|| crate::secrets::get_by_id_or_name(name))
                .ok_or_else(|| "Secret not found in vault".to_owned())
        };

        let mut actions = view().flex_row().flex_wrap().items_center().gap(px(6.0));

        // Copy
        {
            let k = lookup_key.clone();
            let n = display_name.clone();
            actions = actions.child(secret_action_btn("Copy", move || match lookup(&k, &n) {
                Ok(s) => {
                    set_clipboard(s.value);
                    feedback.set(Some(("Copied to clipboard".into(), false)));
                }
                Err(e) => feedback.set(Some((e, true))),
            }));
        }

        // Paste to active terminal in this workspace (or any open terminal)
        {
            let k = lookup_key.clone();
            let n = display_name.clone();
            let paste_cwd = cwd.clone();
            actions = actions.child(secret_action_btn("Paste to Terminal", move || match lookup(&k, &n) {
                Ok(s) => {
                    let target_term = shell
                        .key_terminal
                        .get_untracked()
                        .or_else(|| {
                            shell
                                .shown(&paste_cwd)
                                .filter(|id| shell.terms.with_untracked(|ts| ts.iter().any(|t| t.id == *id)))
                        })
                        .or_else(|| {
                            shell
                                .terms
                                .with_untracked(|ts| ts.iter().find(|t| t.cwd == paste_cwd).map(|t| t.id))
                        });
                    if let Some(tid) = target_term {
                        crate::state::pty_write(tid, &s.value);
                        feedback.set(Some(("Pasted into terminal".into(), false)));
                    } else {
                        feedback.set(Some(("No open terminal in this workspace".into(), true)));
                    }
                }
                Err(e) => feedback.set(Some((e, true))),
            }));
        }

        // Context-specific action: SSH install / ssh-add vs .env write
        if kind == crate::secrets::SecretKind::SshPrivateKey {
            let k1 = lookup_key.clone();
            let n1 = display_name.clone();
            actions = actions.child(secret_action_btn("Save to ~/.ssh/", move || match lookup(&k1, &n1) {
                Ok(s) => match crate::secrets::install_ssh_key(&s, None) {
                    Ok(msg) => feedback.set(Some((msg, false))),
                    Err(e) => feedback.set(Some((e, true))),
                },
                Err(e) => feedback.set(Some((e, true))),
            }));
            let k2 = lookup_key.clone();
            let n2 = display_name.clone();
            actions = actions.child(secret_action_btn("ssh-add", move || match lookup(&k2, &n2) {
                Ok(s) => match crate::secrets::load_into_ssh_agent(&s) {
                    Ok(msg) => feedback.set(Some((msg, false))),
                    Err(e) => feedback.set(Some((e, true))),
                },
                Err(e) => feedback.set(Some((e, true))),
            }));
        } else if !crate::acpd::is_remote_workspace_key(&cwd) {
            let k = lookup_key.clone();
            let n = display_name.clone();
            let env_cwd = cwd.clone();
            actions = actions.child(secret_action_btn("Add to .env", move || match lookup(&k, &n) {
                Ok(s) => {
                    let env_path = Path::new(&env_cwd).join(".env");
                    match crate::secrets::write_to_env_file(&s, &env_path, None) {
                        Ok(msg) => {
                            shell.notify_file_modified(&env_cwd, &env_path.to_string_lossy());
                            feedback.set(Some((msg, false)));
                        }
                        Err(e) => feedback.set(Some((e, true))),
                    }
                }
                Err(e) => feedback.set(Some((e, true))),
            }));
        }

        // Reveal / Hide toggle
        actions = actions.child(
            view()
                .px(px(7.0))
                .py(px(2.0))
                .rounded(px(5.0))
                .bg(rgba(0xffffff0f))
                .hover(|s| s.bg(rgba(0xffffff20)))
                .cursor_pointer()
                .on_press(move || revealed.update(|r| *r = !*r))
                .child(
                    text(move || if revealed.get() { "Hide" } else { "Reveal" })
                        .font_family(terminals::font_family())
                        .text_size(px(10.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(muted()),
                ),
        );

        card = card.child(actions).child(dynamic(move || {
            let (msg, is_err) = feedback.get()?;
            Some(
                text(msg)
                    .text_size(px(10.5))
                    .text_color(if is_err { error_tone() } else { success() }),
            )
        }));
    }

    card
}

pub(super) fn semantic_text_card(
    tag: String,
    args: String,
    content: String,
    font_size: f32,
    max_lines: Option<u32>,
    links: &[(String, String)],
    on_open_link: Option<&Rc<dyn Fn(String)>>,
    max_w: f32,
    secret_ctx: Option<(Shell, String)>,
) -> View {
    if crate::secrets::is_secret_tag(&tag) {
        return secret_thread_card(args, content, max_w, secret_ctx);
    }
    let mut header = view()
        .w_full()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .min_w(px(0.0))
        .child(
            text(tag)
                .font_family(terminals::font_family())
                .text_size(px(11.0))
                .font_weight(FontWeight::SEMIBOLD)
                .flex_shrink_0()
                .number_of_lines(1)
                .text_color(move || Hsla::from(rgb(theme::current().vars.accent))),
        );
    let trimmed_args = args.trim();
    if !trimmed_args.is_empty() {
        header = header.child(
            text(trimmed_args.to_owned())
                .font_family(terminals::font_family())
                .text_size(px(11.0))
                .flex_1()
                .min_w(px(0.0))
                .number_of_lines(1)
                .text_color(muted()),
        );
    }
    let mut card = view()
        .max_w(px(max_w))
        .rounded(px(8.0))
        .overflow_hidden()
        .bg(rgb(SEMANTIC_CARD_BG))
        .px(px(12.0))
        .py(px(8.0))
        .gap(px(4.0))
        .child(header);
    if !content.is_empty() {
        card = card.child(paint_tagged_text(
            &content,
            font_size,
            Some(font_size * 1.55),
            max_lines,
            links,
            on_open_link,
        ));
    }
    card
}

pub(super) fn render_user_prompt_body(
    body: &str,
    font_size: f32,
    links: &[(String, String)],
    on_open_link: Option<&Rc<dyn Fn(String)>>,
    max_w: f32,
    secret_ctx: Option<(Shell, String)>,
) -> AnyElement {
    let parts = parse_semantic_parts(body, false);
    let has_blocks = parts.iter().any(|p| matches!(p, ComposerPart::Block { .. }));
    if !has_blocks {
        return view()
            .max_w(px(max_w))
            .rounded(px(RADIUS))
            .px(px(14.0))
            .py_2()
            .bg_linear_to_br()
            .gradient_from(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.11))))
            .gradient_to(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.03))))
            .child(paint_tagged_text(body, font_size, Some(font_size * 1.65), None, links, on_open_link))
            .into_element();
    }
    let mut col = view().items_end().gap(px(6.0));
    for part in parts {
        match part {
            ComposerPart::Text(txt) => {
                let trimmed = txt.trim();
                if !trimmed.is_empty() {
                    col = col.child(
                        view()
                            .max_w(px(max_w))
                            .rounded(px(RADIUS))
                            .px(px(14.0))
                            .py_2()
                            .bg_linear_to_br()
                            .gradient_from(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.11))))
                            .gradient_to(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.03))))
                            .child(paint_tagged_text(
                                trimmed,
                                font_size,
                                Some(font_size * 1.65),
                                None,
                                links,
                                on_open_link,
                            )),
                    );
                }
            }
            ComposerPart::Block { tag, args, content } => {
                col = col.child(semantic_text_card(
                    tag,
                    args,
                    content,
                    font_size,
                    None,
                    links,
                    on_open_link,
                    max_w,
                    secret_ctx.clone(),
                ));
            }
        }
    }
    col.into_element()
}

pub(super) fn linked_markdown_view(
    shell: Shell,
    md_cwd: String,
    click_cwd: String,
    path_cache_rev: Signal<u64>,
    is_streaming: impl Fn() -> bool + Copy + 'static,
    styles: impl Fn() -> TextViewStyles + 'static,
    markdown: impl Fn() -> String + 'static,
) -> AnyElement {
    warm_workspace_paths(&md_cwd, path_cache_rev);
    let memo = Rc::new(RefCell::new(LinkifyMemo::default()));
    text_view()
        .w_full()
        .markdown(move || {
            let _rev = path_cache_rev.get();
            let raw = markdown();
            Some(memo.borrow_mut().linkify_cached(&raw, &md_cwd, is_streaming(), path_cache_rev))
        })
        .styles(styles)
        .options(move || MarkdownOptions {
            streaming: is_streaming(),
            ..MarkdownOptions::default()
        })
        .selectable(true)
        .code_block_actions(vec![TextViewCodeAction::new("copy").with_label("Copy")])
        .on_link_press(move |ev: &TextViewLinkPressEvent| {
            handle_link_press(shell, &click_cwd, ev.url.as_ref());
        })
        .into_element()
}

pub(super) fn assistant_markdown_view(
    shell: Shell,
    md_cwd: String,
    click_cwd: String,
    streaming: Signal<bool>,
    path_cache_rev: Signal<u64>,
    markdown: impl Fn() -> String + 'static,
) -> AnyElement {
    linked_markdown_view(
        shell,
        md_cwd,
        click_cwd,
        path_cache_rev,
        move || streaming.get(),
        move || markdown_styles(),
        markdown,
    )
}

fn copy_hover_shadow() -> [nsh_core::BoxShadow; 2] {
    [
        nsh_core::BoxShadow {
            offset_x: Points(0.0),
            offset_y: Points(0.0),
            blur: Points(0.0),
            spread: Points(1.0),
            color: Hsla::from(rgba(0xffffff0b)).into(),
            inset: false,
        },
        nsh_core::BoxShadow {
            offset_x: Points(0.0),
            offset_y: Points(1.0),
            blur: Points(10.0),
            spread: Points(0.0),
            color: Hsla::from(rgba(0xffffff06)).into(),
            inset: false,
        },
    ]
}

pub(super) fn copy_icon_button_with(copied: Signal<bool>, on_copy: impl Fn() + 'static) -> View {
    view()
        .w(px(22.0))
        .h(px(22.0))
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .rounded(px(5.0))
        .bg(rgba(0xffffff0a))
        .hover(|s| s.bg(rgba(0xffffff18)))
        .cursor_pointer()
        .on_press(on_copy)
        .child(
            svg(move || ImageSrc::svg_markup(if copied.get() { icons::CHECK_SVG } else { icons::COPY_SVG }))
                .w(px(12.0))
                .h(px(12.0))
                .text_color(move || {
                    if copied.get() {
                        Hsla::from(rgb(theme::current().vars.success))
                    } else {
                        muted().into()
                    }
                }),
        )
}

fn copy_icon_button(source: Signal<String>, copied: Signal<bool>) -> View {
    copy_icon_button_with(copied, move || {
        let txt = source.get_untracked();
        if !txt.is_empty() {
            set_clipboard(txt);
            copied.set(true);
            set_timeout(Duration::from_millis(1200), move || copied.set(false));
        }
    })
}

/// Mounts a single thread entry once; all streaming/status updates flow
/// directly into leaf text/style signals without tearing down views.
pub(super) fn entry_row(
    shell: Shell,
    id: u64,
    live: LiveAgent,
    entry: ThreadEntry,
    sticky_prompt: Memo<Option<(u64, Signal<String>, Signal<Vec<Attachment>>)>>,
) -> AnyElement {
    let cwd = live.cwd.clone();
    let active_todo = live.active_todo;
    let superseded_todos = live.superseded_todos;
    let prompt_nav = live.prompt_nav;
    let size = move || shell.font_size_tracked();
    match entry.kind {
        // Right-aligned user bubble: dark with light diagonal gradient and inline tag pills,
        // with 40×40 rounded attachment squares outside and below the bubble.
        EntryKind::User { text: body, attachments, animate_in } => {
            let entry_key = entry.key;
            let submitted_at = animate_in.get_untracked();
            if submitted_at.is_some() {
                animate_in.set(None);
            }
            let animate = should_animate_prompt(submitted_at, nsh_core::time::unix_ms(), reduce_motion());
            let is_sel = move || matches!(prompt_nav.get(), Some(PromptNav::Sent { entry_key: k }) if k == entry_key);
            let hovered = signal(false);
            let copied = signal(false);
            let entries_sig = live.entries;
            let status_sig = live.status;
            let is_latest_user_and_idle = computed(move || {
                if status_sig.get() != AgentStatus::Idle {
                    return false;
                }
                entries_sig.with(|list| {
                    list.iter()
                        .rev()
                        .find(|e| matches!(e.kind, EntryKind::User { .. }))
                        .is_some_and(|e| e.key == entry_key)
                })
            });

            let open_link: Rc<dyn Fn(String)> = Rc::new({
                let cwd = cwd.clone();
                move |url: String| handle_link_press(shell, &cwd, &url)
            });

            let content = view()
                .items_end()
                .gap(px(6.0))
                .child(when(
                    move || !body.with(String::is_empty),
                    move || {
                        let open_link = open_link.clone();
                        let secret_cwd = cwd.clone();
                        dynamic(move || {
                            let t = body.get();
                            if t.is_empty() {
                                return None;
                            }
                            let links = attachments.with(|list| link_tags_from_attachments(list));
                            let mw = user_bubble_max_w(shell);
                            Some(render_user_prompt_body(
                                &t,
                                size(),
                                &links,
                                Some(&open_link),
                                mw,
                                Some((shell, secret_cwd.clone())),
                            ))
                        })
                    },
                ))
                .child(when(
                    move || attachments.with(|list| list.iter().any(Attachment::shows_in_strip)),
                    move || attachment_strip(attachments, None),
                ));

            let framed = view()
                .relative()
                .items_end()
                .rounded(px(RADIUS + 3.0))
                .p(px(2.0))
                .border_1()
                .border_color(move || {
                    if is_sel() {
                        Hsla::from(rgb(theme::current().vars.accent)).opacity(0.80)
                    } else {
                        rgba(0x00000000).into()
                    }
                })
                .bg(move || {
                    if is_sel() {
                        Hsla::from(rgb(theme::current().vars.accent)).opacity(0.10)
                    } else {
                        rgba(0x00000000).into()
                    }
                })
                .child(
                    view()
                        .absolute()
                        .top(px(-4.0))
                        .bottom(px(-2.0))
                        .left(px(-4.0))
                        .right(px(-4.0))
                        .rounded(px(RADIUS + 6.0))
                        .pointer_events(PointerEvents::None)
                        .group_hover(|s| s.shadow(copy_hover_shadow())),
                )
                .child(content);

            let bubble = if animate {
                let progress = animated_value(0.0);
                let scale = progress.interpolate(&[0.0, 1.0], &[PROMPT_ENTER_SCALE, 1.0]);
                let offset_y = progress.interpolate(&[0.0, 1.0], &[PROMPT_ENTER_OFFSET_Y, 0.0]);
                let _ = progress.timing(1.0, PROMPT_ENTER_MS, Easing::Bezier(0.16, 1.0, 0.3, 1.0));
                cleanup(move || progress.stop());
                framed
                    .bind_opacity(&progress)
                    .bind_scale(&scale)
                    .bind_translate_y(&offset_y)
            } else {
                framed
            };

            let footer_slot = view()
                .w_full()
                .h(px(22.0))
                .flex_row()
                .items_center()
                .justify_end()
                .gap(px(6.0))
                .child(when(is_sel, move || {
                    let live_edit = live.clone();
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .child(
                            text("↑↓ select · Esc")
                                .text_size(px(10.0))
                                .text_color(faint()),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .h(px(20.0))
                                .px_2()
                                .rounded_full()
                                .bg(move || Hsla::from(rgb(theme::current().vars.accent)))
                                .cursor_pointer()
                                .on_press(move || {
                                    live_edit.prompt_nav.set(None);
                                    pull_sent_prompt_to_draft(shell, id, &live_edit, entry_key);
                                })
                                .child(
                                    text("↵ Edit")
                                        .number_of_lines(1)
                                        .text_size(px(10.0))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(move || rgb(theme::current().xterm.background)),
                                ),
                        )
                }))
                .child(when(
                    move || !is_sel() && (hovered.get() || copied.get()),
                    move || {
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(4.0))
                            .child(copy_icon_button(body, copied))
                            .child(when(
                                move || is_latest_user_and_idle.get(),
                                move || {
                                    view()
                                        .h(px(22.0))
                                        .px(px(6.0))
                                        .rounded(px(5.0))
                                        .items_center()
                                        .justify_center()
                                        .bg(rgba(0xffffff0a))
                                        .hover(|s| s.bg(rgba(0xffffff18)))
                                        .cursor_pointer()
                                        .on_press(move || {
                                            let txt = body.get_untracked();
                                            let atts = attachments.get_untracked();
                                            let _ = send_prompt_with_attachments(shell, id, &txt, atts);
                                        })
                                        .child(text("Retry").text_size(px(10.0)).text_color(muted()))
                                },
                            ))
                    },
                ));

            view()
                .w_full()
                .items_end()
                .gap(px(2.0))
                .group()
                .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
                .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
                .opacity(move || {
                    if sticky_prompt.get().is_some_and(|(k, _, _)| k == entry_key) {
                        0.0_f32
                    } else {
                        1.0_f32
                    }
                })
                .child(bubble)
                .child(footer_slot)
                .into_element()
        }

        // Assistant response: streaming Markdown rendered natively via `nsh_base::text_view`,
        // with Rivet-themed inline code colors, clickable underlined file links,
        // settled TurnMeta summary footer, and hover per-message actions.
        EntryKind::Assistant { text: body, streaming, turn_meta } => {
            let path_cache_rev = live.path_cache_rev;
            let hovered = signal(false);
            let copied = signal(false);
            let meta_cwd = cwd.clone();
            let fork_live = live.clone();
            // Memoize `parse_semantic_parts` ONCE per text update so nested text
            // and semantic block views index into the cached Vec instead of
            // re-parsing 1 + 2N times per streamed chunk.
            let parsed_parts = computed(move || {
                body.with(|s| {
                    if !s.contains("</") {
                        return None;
                    }
                    let parts = parse_semantic_parts(s, true);
                    if !parts.iter().any(|p| matches!(p, ComposerPart::Block { .. })) {
                        return None;
                    }
                    Some(parts)
                })
            });
            let shape = computed(move || {
                parsed_parts.with(|opt| {
                    let Some(parts) = opt.as_ref() else {
                        return Vec::new();
                    };
                    parts
                        .iter()
                        .enumerate()
                        .map(|(idx, p)| match p {
                            ComposerPart::Text(_) => (idx, None),
                            ComposerPart::Block { tag, args, .. } => (idx, Some((tag.clone(), args.clone()))),
                        })
                        .collect::<Vec<_>>()
                })
            });
            let has_blocks = computed(move || parsed_parts.with(Option::is_some));
            view()
                .w_full()
                .gap(px(2.0))
                .group()
                .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
                .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
                .child(
                    view()
                        .relative()
                        .w_full()
                        .rounded(px(RADIUS))
                        .px(px(6.0))
                        .py(px(4.0))
                        .child(
                            view()
                                .absolute()
                                .top(px(-5.0))
                                .bottom(px(-2.0))
                                .left(px(-6.0))
                                .right(px(-6.0))
                                .rounded(px(RADIUS))
                                .pointer_events(PointerEvents::None)
                                .group_hover(|s| s.bg(rgba(0xffffff03)).shadow(copy_hover_shadow())),
                        )
                        .child(dynamic(move || {
                            if !has_blocks.get() {
                                let md_cwd = cwd.clone();
                                let click_cwd = cwd.clone();
                                return assistant_markdown_view(
                                    shell,
                                    md_cwd,
                                    click_cwd,
                                    streaming,
                                    path_cache_rev,
                                    move || body.get(),
                                );
                            }
                            let row_cwd = cwd.clone();
                            view()
                                .w_full()
                                .gap(px(8.0))
                                .child(each(
                                    move || shape.get(),
                                    |(idx, tag)| (*idx, tag.clone()),
                                    move |item, _| {
                                        let (idx, tag) = item.get_untracked();
                                        let md_cwd = row_cwd.clone();
                                        let click_cwd = row_cwd.clone();
                                        match tag {
                                            None => assistant_markdown_view(
                                                shell,
                                                md_cwd,
                                                click_cwd,
                                                streaming,
                                                path_cache_rev,
                                                move || {
                                                    parsed_parts.with(|opt| match opt.as_ref().and_then(|v| v.get(idx)) {
                                                        Some(ComposerPart::Text(t)) => t.clone(),
                                                        _ => String::new(),
                                                    })
                                                },
                                            ),
                                            Some((tag_name, tag_args)) => {
                                                let md_cwd_body = md_cwd.clone();
                                                let click_cwd_body = click_cwd.clone();
                                                let mut hdr = view()
                                                    .w_full()
                                                    .flex_row()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .min_w(px(0.0))
                                                    .child(
                                                        text(tag_name)
                                                            .font_family(terminals::font_family())
                                                            .text_size(px(11.0))
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .flex_shrink_0()
                                                            .number_of_lines(1)
                                                            .text_color(move || Hsla::from(rgb(theme::current().vars.accent))),
                                                    );
                                                let trimmed_args = tag_args.trim();
                                                if !trimmed_args.is_empty() {
                                                    hdr = hdr.child(
                                                        text(trimmed_args.to_owned())
                                                            .font_family(terminals::font_family())
                                                            .text_size(px(11.0))
                                                            .flex_1()
                                                            .min_w(px(0.0))
                                                            .number_of_lines(1)
                                                            .text_color(muted()),
                                                    );
                                                }
                                                view()
                                                    .w_full()
                                                    .rounded(px(8.0))
                                                    .overflow_hidden()
                                                    .bg(rgb(SEMANTIC_CARD_BG))
                                                    .px(px(12.0))
                                                    .py(px(8.0))
                                                    .gap(px(4.0))
                                                    .child(hdr)
                                                    .child(when(
                                                        move || {
                                                            parsed_parts.with(|opt| {
                                                                match opt.as_ref().and_then(|v| v.get(idx)) {
                                                                    Some(ComposerPart::Block { content, .. }) => !content.is_empty(),
                                                                    _ => false,
                                                                }
                                                            })
                                                        },
                                                        move || {
                                                            let md_cwd = md_cwd_body.clone();
                                                            let click_cwd = click_cwd_body.clone();
                                                            assistant_markdown_view(
                                                                shell,
                                                                md_cwd,
                                                                click_cwd,
                                                                streaming,
                                                                path_cache_rev,
                                                                move || {
                                                                    parsed_parts.with(|opt| {
                                                                        match opt.as_ref().and_then(|v| v.get(idx)) {
                                                                            Some(ComposerPart::Block { content, .. }) => content.clone(),
                                                                            _ => String::new(),
                                                                        }
                                                                    })
                                                                },
                                                            )
                                                        },
                                                    ))
                                                    .into_element()
                                            }
                                        }
                                    },
                                ))
                                .into_element()
                        })),
                )
                .child(
                    view()
                        .w_full()
                        .h(px(22.0))
                        .px(px(6.0))
                        .flex_row()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            view()
                                .flex_1()
                                .min_w(px(0.0))
                                .flex_row()
                                .items_center()
                                .gap(px(8.0))
                                .child(dynamic(move || {
                                    if streaming.get() {
                                        return None;
                                    }
                                    let m = turn_meta.get()?;
                                    let mut parts: Vec<String> = Vec::new();
                                    if let Some(ms) = m.duration_ms {
                                        parts.push(format_duration_compact(ms));
                                    }
                                    match (m.input_tokens, m.output_tokens) {
                                        (Some(inp), Some(out)) => {
                                            parts.push(format!(
                                                "{} in / {} out",
                                                format_tokens_compact(inp),
                                                format_tokens_compact(out)
                                            ));
                                        }
                                        (Some(inp), None) => parts.push(format!("{} in", format_tokens_compact(inp))),
                                        (None, Some(out)) => parts.push(format!("{} out", format_tokens_compact(out))),
                                        (None, None) => {}
                                    }
                                    if let Some(cost) = m.cost_usd {
                                        parts.push(format!("${cost:.3}"));
                                    }
                                    let mut left = view().flex_row().items_center().gap(px(8.0));
                                    if !parts.is_empty() {
                                        left = left.child(
                                            text(parts.join(" · "))
                                                .font_family(terminals::font_family())
                                                .text_size(px(10.0))
                                                .text_color(faint()),
                                        );
                                    }
                                    if !m.edited_files.is_empty() {
                                        let count = m.edited_files.len();
                                        let first_file = m.edited_files.first().cloned();
                                        let cwd_for_changes = meta_cwd.clone();
                                        let label = if count == 1 {
                                            "Edited 1 file".to_owned()
                                        } else {
                                            format!("Edited {count} files")
                                        };
                                        left = left.child(
                                            view()
                                                .px(px(6.0))
                                                .py(px(1.5))
                                                .rounded(px(5.0))
                                                .bg(rgba(0xffffff0a))
                                                .hover(|s| s.bg(rgba(0xffffff18)))
                                                .cursor_pointer()
                                                .on_press(move || {
                                                    shell.open_changes_file(cwd_for_changes.clone(), first_file.clone());
                                                })
                                                .child(
                                                    text(label)
                                                        .text_size(px(10.0))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(move || Hsla::from(rgb(theme::current().vars.info))),
                                                ),
                                        );
                                    }
                                    Some(left.into_element())
                                })),
                        )
                        .child(when(
                            move || !streaming.get() && (hovered.get() || copied.get()),
                            move || {
                                let can_fork = fork_live
                                    .client()
                                    .is_some_and(|c| c.capabilities().fork_session)
                                    && shell.agent(id).and_then(|a| a.session_id).is_some();
                                let mut actions = view()
                                    .flex_row()
                                    .items_center()
                                    .flex_shrink_0()
                                    .gap(px(4.0))
                                    .child(copy_icon_button(body, copied));
                                if can_fork {
                                    let live_for_fork = fork_live.clone();
                                    actions = actions.child(
                                        view()
                                            .h(px(22.0))
                                            .px(px(6.0))
                                            .rounded(px(5.0))
                                            .items_center()
                                            .justify_center()
                                            .bg(rgba(0xffffff0a))
                                            .hover(|s| s.bg(rgba(0xffffff18)))
                                            .cursor_pointer()
                                            .on_press(move || fork_session_tab(shell, id, &live_for_fork))
                                            .child(text("Fork").text_size(px(10.0)).text_color(muted())),
                                    );
                                }
                                actions
                            },
                        )),
                )
                .into_element()
        }

        // Thinking card: dark borderless card that collapses automatically once
        // streaming settles (`▸ Thought · 4.2s`) and toggles on click with no
        // extra UI chrome outside the card itself.
        EntryKind::Thought {
            text: body,
            streaming,
            expanded,
            user_toggled,
            duration_ms,
            ..
        } => {
            let path_cache_rev = live.path_cache_rev;
            let md_cwd = cwd.clone();
            let click_cwd = cwd;
            warm_workspace_paths(&md_cwd, path_cache_rev);
            view()
                .w_full()
                .px_3()
                .py(px(8.0))
                .rounded(px(RADIUS))
                .overflow_hidden()
                .bg(rgba(0x0000004d))
                .gap(px(6.0))
                .child(
                    view()
                        .w_full()
                        .flex_row()
                        .items_center()
                        .cursor_pointer()
                        .on_press(move || {
                            user_toggled.set(true);
                            expanded.update(|v| *v = !*v);
                        })
                        .child(
                            text(move || {
                                thought_header_label(streaming.get(), expanded.get(), duration_ms.get())
                            })
                            .text_size(px(11.0))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(faint())
                            .hover(|s| s.text_color(muted())),
                        ),
                )
                .child(when(move || expanded.get(), move || {
                    linked_markdown_view(
                        shell,
                        md_cwd.clone(),
                        click_cwd.clone(),
                        path_cache_rev,
                        move || streaming.get(),
                        move || thought_markdown_styles(shell),
                        move || body.get(),
                    )
                }))
                .into_element()
        }

        // Consecutive tool calls rendered as compact 52×52 square tiles (plus a
        // detail drawer) and full-width job cards for execution/subagent tools.
        EntryKind::ToolGroup(group) => tool_group_row(
            shell,
            cwd,
            group,
            active_todo,
            superseded_todos,
            live.path_cache_rev,
        ),
    }
}


/// Rivet-themed Markdown typography and part colors for `nsh_base::text_view`,
/// tracking `theme::current().vars` and `fontSize` live.
pub(super) fn markdown_parts(shell: Shell) -> TextViewParts {
    let color = |pick: fn(&theme::Vars) -> u32| move || Hsla::from(rgb(pick(&theme::current().vars)));
    let prose = move || shell.font_size_tracked() + 1.0;
    let code_size = move || shell.font_size_tracked();
    TextViewParts::new()
        .part(TextViewPart::Root, move |s| {
            s.font_family(terminals::font_family())
                .text_color(color(|v| v.fg))
                .text_size(move || px(prose()))
                .line_height(move || px(prose() * 1.6))
        })
        .part(TextViewPart::Heading, move |s| {
            s.text_color(color(|v| v.fg)).font_weight(FontWeight::SEMIBOLD)
        })
        .part(TextViewPart::Heading1, move |s| s.text_size(move || px(prose() + 6.0)))
        .part(TextViewPart::Heading2, move |s| s.text_size(move || px(prose() + 4.0)))
        .part(TextViewPart::Heading3, move |s| s.text_size(move || px(prose() + 2.0)))
        .part(TextViewPart::Heading4, move |s| s.text_size(move || px(prose() + 1.0)))
        .part(TextViewPart::Strong, move |s| s.text_color(color(|v| v.fg)).font_weight(FontWeight::SEMIBOLD))
        .part(TextViewPart::Code, move |s| {
            s.font_family(terminals::font_family())
                .text_size(move || px(code_size()))
                .bg(color(|v| v.bg_surface))
                .text_color(color(|v| v.accent))
                .px(px(4.0))
                .py(px(1.0))
                .rounded(px(4.0))
        })
        .part(TextViewPart::CodeBlock, move |s| {
            s.bg(color(|v| v.bg_widget))
                .border_1()
                .border_color(color(|v| v.border))
                .rounded(px(RADIUS))
        })
        .part(TextViewPart::CodeBlockCode, move |s| {
            s.font_family(terminals::font_family())
                .text_size(move || px(code_size()))
                .line_height(move || px(code_size() * terminals::CODE_LINE))
        })
        .part(TextViewPart::Blockquote, move |s| {
            s.border_l_color(color(|v| v.accent)).text_color(color(|v| v.fg_muted))
        })
        .part(TextViewPart::Link, move |s| s.text_color(color(|v| v.info)))
        .part(TextViewPart::Rule, move |s| s.border_t_color(color(|v| v.border)))
        .part(TextViewPart::TableHead, move |s| s.bg(color(|v| v.bg_surface)))
        .part(TextViewPart::TableRow, move |s| s.border_b_color(color(|v| v.border)))
        .part(TextViewPart::ListMarker, move |s| s.text_color(color(|v| v.fg_muted)))
}

/// Inline part styles applied directly over `TextView`'s defaults so backtick
/// code spans and file/web links always render in Rivet's active theme colors.
pub(super) fn markdown_styles() -> TextViewStyles {
    let v = theme::current().vars;
    let font = FontFamily::new(terminals::font_family());
    let root = ElementStyle::default().with(StyleKey::FontFamily, PropertyValue::FontFamily(Some(font.clone())));
    let code = ElementStyle::default()
        .with(StyleKey::FontFamily, PropertyValue::FontFamily(Some(font)))
        .with(StyleKey::Color, PropertyValue::Color(Some(rgb(v.accent).into())))
        .with(StyleKey::BackgroundColor, PropertyValue::Color(Some(rgb(v.bg_surface).into())))
        .with(StyleKey::BorderRadius, PropertyValue::Points(px(4.0)));

    let link = ElementStyle::default()
        .with(StyleKey::Color, PropertyValue::Color(Some(rgb(v.info).into())))
        .with(
            StyleKey::TextDecorationLine,
            PropertyValue::TextDecoration(Some(TextDecoration { underline: true, line_through: false })),
        )
        .with(StyleKey::Cursor, PropertyValue::Cursor(Cursor::Pointer));

    let mut styles = TextViewStyles::default();
    styles.root = Some(PartStyle(root));
    styles.code = Some(PartStyle(code));
    styles.link = Some(PartStyle(link));
    styles
}

fn body_markdown_styles(color: u32, sz: f32, italic: bool) -> TextViewStyles {
    let mut styles = markdown_styles();
    let mut root = ElementStyle::default()
        .with(StyleKey::FontFamily, PropertyValue::FontFamily(Some(FontFamily::new(terminals::font_family()))))
        .with(StyleKey::Color, PropertyValue::Color(Some(rgb(color).into())))
        .with(StyleKey::FontSize, PropertyValue::FontSize(Some(px(sz)), None));
    if italic {
        root = root.with(StyleKey::FontStyle, PropertyValue::OptBool(Some(true)));
    }
    styles.root = Some(PartStyle(root));
    styles
}

/// Muted Markdown styles for the Thinking card (uses `fg_muted` for prose while
/// keeping themed inline code and clickable underlined file links).
pub(super) fn thought_markdown_styles(shell: Shell) -> TextViewStyles {
    body_markdown_styles(theme::current().vars.fg_muted, shell.font_size_tracked(), true)
}

/// Compact Markdown styles for an expanded subagent card's response section.
pub(super) fn subagent_markdown_styles(shell: Shell) -> TextViewStyles {
    body_markdown_styles(theme::current().vars.fg, (shell.font_size_tracked() - 1.0).max(11.0), false)
}

pub(super) const FILE_SCHEME: &str = "rivet-file://";

pub(super) fn handle_link_press(shell: Shell, cwd: &str, url: &str) {
    if let Some((path, line, col)) = decode_file_url(url) {
        open_file_in_rivet(shell, cwd, &path, line, col);
        return;
    }
    if url.starts_with("http://") || url.starts_with("https://") {
        shell.open_web(cwd.to_owned(), url.to_owned());
        return;
    }
    if let Some((path, line, col)) = parse_file_target(url, cwd) {
        open_file_in_rivet(shell, cwd, &path, line, col);
    }
}

pub(super) fn open_file_in_rivet(shell: Shell, cwd: &str, path: &Path, line: Option<u32>, col: Option<u32>) {
    if crate::acpd::is_remote_workspace_key(cwd) {
        return;
    }
    let select = line.map(|l| {
        let pos = (l.saturating_sub(1), col.unwrap_or(1).saturating_sub(1));
        Select { anchor: pos, head: pos }
    });
    shell.open_editable_at(cwd.to_owned(), path.to_string_lossy().into_owned(), select);
}

pub(super) fn encode_file_url(path: &Path, line: Option<u32>, col: Option<u32>) -> String {
    let raw = path.to_string_lossy();
    let mut out = String::with_capacity(FILE_SCHEME.len() + raw.len() + 16);
    out.push_str(FILE_SCHEME);
    for b in raw.bytes() {
        match b {
            b'%' | b' ' | b'#' | b'?' | b'(' | b')' | b'[' | b']' => {
                out.push_str(&format!("%{b:02X}"));
            }
            _ => out.push(b as char),
        }
    }
    if let Some(l) = line {
        out.push_str(&format!("?line={l}"));
        if let Some(c) = col {
            out.push_str(&format!("&col={c}"));
        }
    }
    out
}

pub(super) fn decode_file_url(url: &str) -> Option<(PathBuf, Option<u32>, Option<u32>)> {
    let rest = url.strip_prefix(FILE_SCHEME)?;
    let (encoded_path, query) = rest.split_once('?').map_or((rest, ""), |(p, q)| (p, q));
    let path_str = percent_decode(encoded_path);
    let mut line = None;
    let mut col = None;
    for pair in query.split('&') {
        if let Some((k, v)) = pair.split_once('=') {
            match k {
                "line" => line = v.parse::<u32>().ok(),
                "col" => col = v.parse::<u32>().ok(),
                _ => {}
            }
        }
    }
    Some((PathBuf::from(path_str), line, col))
}

/// Splits optional `:line`, `:line:col`, `:line-end`, or `#Lline` off `raw`
/// and computes the resolved path and optional workspace-relative key WITHOUT
/// hitting the filesystem (`is_file()`).
pub(super) fn parse_file_target_parts(
    raw: &str,
    cwd: &str,
) -> Option<(PathBuf, Option<String>, Option<u32>, Option<u32>)> {
    let s = raw.trim().trim_matches(|c| matches!(c, '`' | '"' | '\''));
    if s.is_empty() || s.contains("://") && !s.starts_with("file://") || s.starts_with("mailto:") {
        return None;
    }
    let s = s.strip_prefix("file://").unwrap_or(s);
    let (s, hash_line) = match s.split_once("#L") {
        Some((p, rest)) => {
            let num = rest.split(|c: char| !c.is_ascii_digit()).next().and_then(|d| d.parse::<u32>().ok());
            (p, num)
        }
        None => (s, None),
    };

    let (path_part, line, col) = split_line_col(s);
    let line = line.or(hash_line);
    if path_part.is_empty() || path_part == "." || path_part == ".." {
        return None;
    }
    if !path_part.contains('/') && !path_part.contains('.') {
        return None;
    }
    let cwd_path = Path::new(cwd);
    let (candidate, rel_key) = if let Some(rest) = path_part.strip_prefix("~/") {
        let abs = dirs::home_dir()?.join(rest);
        let rel = abs.strip_prefix(cwd_path).ok().map(normalize_rel_path);
        (abs, rel)
    } else {
        let p = Path::new(path_part);
        if p.is_absolute() {
            let rel = p.strip_prefix(cwd_path).ok().map(normalize_rel_path);
            (p.to_path_buf(), rel)
        } else {
            let trimmed = path_part.trim_start_matches("./");
            let abs = cwd_path.join(trimmed);
            let rel = (!trimmed.starts_with("../") && trimmed != "..").then(|| trimmed.to_owned());
            (abs, rel)
        }
    };
    Some((candidate, rel_key, line, col))
}

fn normalize_rel_path(p: &Path) -> String {
    let s = p.to_string_lossy();
    s.trim_start_matches("./").to_owned()
}

/// Splits optional `:line`, `:line:col`, `:line-end`, or `#Lline` off `raw`
/// and resolves it against `cwd`, returning `Some` only if the file exists.
pub(super) fn parse_file_target(raw: &str, cwd: &str) -> Option<(PathBuf, Option<u32>, Option<u32>)> {
    let (candidate, _rel, line, col) = parse_file_target_parts(raw, cwd)?;
    candidate.is_file().then_some((candidate, line, col))
}

const WORKSPACE_PATH_TTL: Duration = Duration::from_secs(15);
const MAX_EXTRA_PATH_PROBES: usize = 64;

struct CachedWorkspacePaths {
    rel_files: Arc<HashSet<String>>,
    extra_files: Arc<HashMap<PathBuf, bool>>,
    probing: HashSet<PathBuf>,
    fetched_at: Instant,
    refreshing: bool,
    ready: bool,
    rev: u64,
}

impl Default for CachedWorkspacePaths {
    fn default() -> Self {
        Self {
            rel_files: Arc::new(HashSet::new()),
            extra_files: Arc::new(HashMap::new()),
            probing: HashSet::new(),
            fetched_at: Instant::now() - WORKSPACE_PATH_TTL,
            refreshing: false,
            ready: false,
            rev: 0,
        }
    }
}

#[derive(Clone)]
pub(super) struct WorkspacePathSnapshot {
    rel_files: Arc<HashSet<String>>,
    extra_files: Arc<HashMap<PathBuf, bool>>,
    ready: bool,
    rev: u64,
}

#[cfg(test)]
impl WorkspacePathSnapshot {
    pub(super) fn for_test(rel_files: impl IntoIterator<Item = &'static str>, rev: u64) -> Self {
        Self {
            rel_files: Arc::new(rel_files.into_iter().map(str::to_owned).collect()),
            extra_files: Arc::new(HashMap::new()),
            ready: true,
            rev,
        }
    }
}

impl Default for WorkspacePathSnapshot {
    fn default() -> Self {
        Self {
            rel_files: Arc::new(HashSet::new()),
            extra_files: Arc::new(HashMap::new()),
            ready: false,
            rev: 0,
        }
    }
}

fn workspace_path_cache() -> &'static std::sync::Mutex<HashMap<String, CachedWorkspacePaths>> {
    static CACHE: std::sync::OnceLock<std::sync::Mutex<HashMap<String, CachedWorkspacePaths>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(|| std::sync::Mutex::new(HashMap::new()))
}

fn snapshot_workspace_paths(cwd: &str) -> WorkspacePathSnapshot {
    let cache = workspace_path_cache().lock().unwrap_or_else(|e| e.into_inner());
    match cache.get(cwd) {
        Some(entry) => WorkspacePathSnapshot {
            rel_files: entry.rel_files.clone(),
            extra_files: entry.extra_files.clone(),
            ready: entry.ready,
            rev: entry.rev,
        },
        None => WorkspacePathSnapshot::default(),
    }
}

/// Ensures the workspace file index for `cwd` is populated off the UI thread.
/// Bumps `rev` when the background `crate::files::list` finishes.
pub(super) fn warm_workspace_paths(cwd: &str, rev: Signal<u64>) {
    if cwd.is_empty() {
        return;
    }
    let needs_fetch = {
        let mut cache = workspace_path_cache().lock().unwrap_or_else(|e| e.into_inner());
        let entry = cache.entry(cwd.to_owned()).or_default();
        if !entry.refreshing && (!entry.ready || entry.fetched_at.elapsed() >= WORKSPACE_PATH_TTL) {
            entry.refreshing = true;
            true
        } else {
            false
        }
    };
    if !needs_fetch {
        return;
    }
    let cwd_owned = cwd.to_owned();
    spawn_root(async move {
        let dir = cwd_owned.clone();
        let files = git::off_thread(move || crate::files::list(&dir)).await;
        let set: HashSet<String> = files.into_iter().collect();
        {
            let mut cache = workspace_path_cache().lock().unwrap_or_else(|e| e.into_inner());
            let entry = cache.entry(cwd_owned).or_default();
            entry.rel_files = Arc::new(set);
            entry.fetched_at = Instant::now();
            entry.refreshing = false;
            entry.ready = true;
            entry.rev = entry.rev.wrapping_add(1);
        }
        rev.update(|n| *n = n.wrapping_add(1));
    });
}

/// Marks `cwd`'s workspace path index stale (e.g. after `FileModified` or an
/// `Edit`/`Write` tool finishes) and triggers an asynchronous refresh.
pub(super) fn invalidate_workspace_paths(cwd: &str, rev: Signal<u64>) {
    if cwd.is_empty() {
        return;
    }
    {
        let mut cache = workspace_path_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = cache.get_mut(cwd) {
            entry.fetched_at = Instant::now() - WORKSPACE_PATH_TTL;
            entry.extra_files = Arc::new(HashMap::new());
            entry.probing.clear();
        }
    }
    warm_workspace_paths(cwd, rev);
}

fn queue_extra_path_probe(cwd: &str, candidate: PathBuf, rev: Signal<u64>) {
    let should_probe = {
        let mut cache = workspace_path_cache().lock().unwrap_or_else(|e| e.into_inner());
        let entry = cache.entry(cwd.to_owned()).or_default();
        if entry.extra_files.len() + entry.probing.len() >= MAX_EXTRA_PATH_PROBES
            || entry.extra_files.contains_key(&candidate)
            || !entry.probing.insert(candidate.clone())
        {
            false
        } else {
            true
        }
    };
    if !should_probe {
        return;
    }
    let cwd_owned = cwd.to_owned();
    spawn_root(async move {
        let check = candidate.clone();
        let exists = git::off_thread(move || check.is_file()).await;
        {
            let mut cache = workspace_path_cache().lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = cache.get_mut(&cwd_owned) {
                entry.probing.remove(&candidate);
                let mut next = (*entry.extra_files).clone();
                next.insert(candidate, exists);
                entry.extra_files = Arc::new(next);
                if exists {
                    entry.rev = entry.rev.wrapping_add(1);
                }
            }
        }
        if exists {
            rev.update(|n| *n = n.wrapping_add(1));
        }
    });
}

/// Resolves a candidate file reference strictly from `snap` (zero filesystem
/// syscalls on the UI thread). Uncached external/untracked paths are queued for
/// background verification.
pub(super) fn resolve_file_target_cached(
    raw: &str,
    cwd: &str,
    snap: &WorkspacePathSnapshot,
    probe_rev: Option<Signal<u64>>,
) -> Option<(PathBuf, Option<u32>, Option<u32>)> {
    let (candidate, rel_key, line, col) = parse_file_target_parts(raw, cwd)?;
    if let Some(ref rel) = rel_key {
        if snap.rel_files.contains(rel) {
            return Some((candidate, line, col));
        }
        if !snap.ready {
            return None;
        }
    }
    if let Some(&exists) = snap.extra_files.get(&candidate) {
        return exists.then_some((candidate, line, col));
    }
    if let Some(rev) = probe_rev {
        queue_extra_path_probe(cwd, candidate, rev);
    }
    None
}

/// Incremental, line-memoized file linkifier for streaming Markdown views.
/// Completed lines are linkified once (using the non-blocking workspace cache)
/// and cached; while `streaming == true`, the trailing incomplete line is
/// emitted verbatim until terminated by `\n` or stream completion.
#[derive(Default)]
pub(super) struct LinkifyMemo {
    last_input: String,
    last_rev: u64,
    last_streaming: bool,
    finalized_bytes: usize,
    prefix_out: String,
    fence_at_finalized: Option<(char, usize)>,
    last_output: SharedString,
}

impl LinkifyMemo {
    pub(super) fn linkify_cached(
        &mut self,
        markdown: &str,
        cwd: &str,
        streaming: bool,
        rev: Signal<u64>,
    ) -> SharedString {
        let snap = snapshot_workspace_paths(cwd);
        self.linkify_with_snapshot(markdown, cwd, streaming, &snap, Some(rev))
    }

    pub(super) fn linkify_with_snapshot(
        &mut self,
        markdown: &str,
        cwd: &str,
        streaming: bool,
        snap: &WorkspacePathSnapshot,
        probe_rev: Option<Signal<u64>>,
    ) -> SharedString {
        if cwd.is_empty() || markdown.is_empty() {
            self.last_input.clear();
            self.finalized_bytes = 0;
            self.prefix_out.clear();
            self.fence_at_finalized = None;
            self.last_rev = snap.rev;
            self.last_streaming = streaming;
            self.last_output = SharedString::from(markdown.to_owned());
            return self.last_output.clone();
        }
        if markdown == self.last_input && snap.rev == self.last_rev && streaming == self.last_streaming {
            return self.last_output.clone();
        }
        let prefix_valid = snap.rev == self.last_rev
            && self.finalized_bytes <= markdown.len()
            && self.finalized_bytes <= self.last_input.len()
            && markdown.as_bytes()[..self.finalized_bytes] == self.last_input.as_bytes()[..self.finalized_bytes];
        if !prefix_valid {
            self.finalized_bytes = 0;
            self.prefix_out.clear();
            self.fence_at_finalized = None;
        }

        let tail = &markdown[self.finalized_bytes..];
        let mut pending_incomplete: Option<&str> = None;
        for segment in tail.split_inclusive('\n') {
            if streaming && !segment.ends_with('\n') {
                pending_incomplete = Some(segment);
                break;
            }
            linkify_segment_with(segment, &mut self.fence_at_finalized, &mut self.prefix_out, |raw| {
                resolve_file_target_cached(raw, cwd, snap, probe_rev)
            });
            self.finalized_bytes += segment.len();
        }

        let out = match pending_incomplete {
            Some(rem) => {
                let mut combined = String::with_capacity(self.prefix_out.len() + rem.len());
                combined.push_str(&self.prefix_out);
                combined.push_str(rem);
                SharedString::from(combined)
            }
            None => SharedString::from(self.prefix_out.clone()),
        };

        self.last_input.clear();
        self.last_input.push_str(markdown);
        self.last_rev = snap.rev;
        self.last_streaming = streaming;
        self.last_output = out.clone();
        out
    }
}

pub(super) fn split_line_col(s: &str) -> (&str, Option<u32>, Option<u32>) {
    let Some((prefix, last)) = s.rsplit_once(':') else {
        return (s, None, None);
    };
    if let Some((start, _end)) = last.split_once('-') {
        if let Ok(line) = start.parse::<u32>() {
            return (prefix, Some(line), None);
        }
    }
    if let Ok(n) = last.parse::<u32>() {
        if let Some((p2, prev)) = prefix.rsplit_once(':') {
            if let Ok(line) = prev.parse::<u32>() {
                return (p2, Some(line), Some(n));
            }
        }
        return (prefix, Some(n), None);
    }
    (s, None, None)
}

pub(super) fn extract_file_from_title(title: &str, cwd: &str) -> Option<(PathBuf, Option<u32>, Option<u32>)> {
    for tok in title.split_whitespace().rev() {
        let cleaned = tok.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ';'));
        if let Some(found) = parse_file_target(cleaned, cwd) {
            return Some(found);
        }
    }
    None
}

/// Rewrites existing workspace file references (both `` `path` `` and bare `path`)
/// outside fenced code blocks and existing Markdown links into clickable
/// `rivet-file://` links so `TextView` renders them underlined and colored.
#[cfg(test)]
pub(super) fn linkify_files(markdown: &str, cwd: &str) -> String {
    if cwd.is_empty() || markdown.is_empty() {
        return markdown.to_owned();
    }
    let mut out = String::with_capacity(markdown.len() + 64);
    let mut fence: Option<(char, usize)> = None;

    for segment in markdown.split_inclusive('\n') {
        linkify_segment_with(segment, &mut fence, &mut out, |raw| parse_file_target(raw, cwd));
    }
    out
}

fn linkify_segment_with(
    segment: &str,
    fence: &mut Option<(char, usize)>,
    out: &mut String,
    resolve: impl Fn(&str) -> Option<(PathBuf, Option<u32>, Option<u32>)>,
) {
    let (line, nl) = match segment.strip_suffix('\n') {
        Some(l) => (l, "\n"),
        None => (segment, ""),
    };
    let trimmed = line.trim_start();
    if let Some((fc, flen)) = *fence {
        out.push_str(line);
        out.push_str(nl);
        let count = trimmed.chars().take_while(|c| *c == fc).count();
        if count >= flen && trimmed[count * fc.len_utf8()..].trim().is_empty() {
            *fence = None;
        }
        return;
    }
    if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
        let fc = trimmed.chars().next().unwrap();
        let count = trimmed.chars().take_while(|c| *c == fc).count();
        if count >= 3 {
            *fence = Some((fc, count));
            out.push_str(line);
            out.push_str(nl);
            return;
        }
    }
    linkify_line_with(line, out, resolve);
    out.push_str(nl);
}

fn linkify_line_with(
    line: &str,
    out: &mut String,
    resolve: impl Fn(&str) -> Option<(PathBuf, Option<u32>, Option<u32>)>,
) {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => {
                if let Some(close_bracket) = line[i + 1..].find(']') {
                    let after_bracket = i + 1 + close_bracket + 1;
                    if bytes.get(after_bracket) == Some(&b'(') {
                        if let Some(close_paren) = line[after_bracket + 1..].find(')') {
                            let end = after_bracket + 1 + close_paren + 1;
                            out.push_str(&line[i..end]);
                            i = end;
                            continue;
                        }
                    }
                }
                out.push('[');
                i += 1;
            }
            b'`' => {
                let ticks = bytes[i..].iter().take_while(|b| **b == b'`').count();
                let start = i + ticks;
                let needle = &line[i..start];
                if let Some(rel_end) = line[start..].find(needle) {
                    let end = start + rel_end;
                    let inner = &line[start..end];
                    if ticks == 1 {
                        if let Some((abs, l, c)) = resolve(inner) {
                            let url = encode_file_url(&abs, l, c);
                            out.push('[');
                            out.push_str(inner);
                            out.push_str("](");
                            out.push_str(&url);
                            out.push(')');
                            i = end + ticks;
                            continue;
                        }
                    }
                    out.push_str(&line[i..end + ticks]);
                    i = end + ticks;
                } else {
                    out.push_str(&line[i..]);
                    break;
                }
            }
            b if is_path_start(b, i.checked_sub(1).and_then(|p| bytes.get(p).copied())) => {
                let start = i;
                let mut end = i;
                while end < bytes.len() && is_path_byte(bytes[end]) {
                    end += 1;
                }
                let raw = &line[start..end];
                let core = raw.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ')' | ']' | '!' | '?' | ':'));
                let suffix = &raw[core.len()..];
                if !core.is_empty() && !core.contains("://") && !core.contains('@') {
                    if let Some((abs, l, c)) = resolve(core) {
                        let url = encode_file_url(&abs, l, c);
                        out.push('[');
                        out.push_str(core);
                        out.push_str("](");
                        out.push_str(&url);
                        out.push(')');
                        out.push_str(suffix);
                        i = end;
                        continue;
                    }
                }
                out.push_str(raw);
                i = end;
            }
            _ => {
                let ch = line[i..].chars().next().unwrap();
                out.push(ch);
                i += ch.len_utf8();
            }
        }
    }
}

pub(super) fn is_path_start(b: u8, prev: Option<u8>) -> bool {
    let ok_prev = match prev {
        None => true,
        Some(p) => matches!(p, b' ' | b'\t' | b'(' | b'[' | b'"' | b'\'' | b',' | b':' | b';'),
    };
    ok_prev && (b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'~' | b'_'))
}

pub(super) fn is_path_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-' | b':' | b'~' | b'#')
}


