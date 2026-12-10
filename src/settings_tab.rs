//! The Settings tab (opened by `settings`), with the
//! settings this shell uses: Theme, Open in New Column, the agent command and its
//! harness, and the keybindings file.

use nsh_base::input;
use nsh_core::prelude::*;

use crate::{
    acp::{self, DEFAULT_ACP_COMMAND},
    hub::engine::{
        agents::Harness,
        fleet::{self, DEFAULT_AGENT_COMMAND},
    },
    keybindings,
    mcp,
    secrets,
    semantic_blocks,
    state::Shell,
    theme::{self, lighten},
};

fn color(c: u32) -> Hsla {
    rgb(c).into()
}

/// The tab's page: a heading per category, a row per setting.
pub fn settings_view(shell: Shell) -> AnyElement {
    let open_in_new_column = move || shell.opens_new_column_tracked();
    scroll()
        .flex_1()
        .bg(move || color(theme::current().vars.bg))
        .child(
            view()
                .p_6()
                .child(text("Settings").text_sm().font_weight(FontWeight::MEDIUM).mb_4().text_color(move || color(theme::current().vars.fg_muted)))
                .child(category("Appearance"))
                .child(theme_picker())
                .child(view().h(px(24.0)))
                .child(category("Editor"))
                .child(row(
                    "Open in New Column",
                    "Open new files, terminals and panels in a new column instead of the active one",
                    toggle(open_in_new_column, move || {
                        let on = !shell.opens_new_column();
                        shell.update_settings(|s| {
                            s.extra.insert("openInNewColumn".into(), on.into());
                        });
                    }),
                ))
                .child(view().h(px(24.0)))
                .child(category("Agents"))
                .child(row(
                    "Agent command",
                    "What startAgents and the hub type to start an agent session, before the prompt. Empty uses the default",
                    text_field(fleet::agent_command_setting(shell).unwrap_or_default(), format!("{DEFAULT_AGENT_COMMAND} (default)"), move |command| {
                        fleet::set_agent_command(shell, command)
                    }),
                ))
                .child(row(
                    "Agent harness",
                    "Which CLI the agent command starts. Headless hops and @app run on it, and its hops reopen through the agent command",
                    choice(&Harness::ALL.map(|h| (h, h.id())), move || shell.settings.with(fleet::agent_harness_of), move |h| fleet::set_agent_harness(shell, h)),
                ))
                .child(row(
                    "ACP command",
                    "Default command opened by /r with no arguments (shell aliases supported). Empty uses the default",
                    text_field(acp::default_command_setting(shell).unwrap_or_default(), format!("{DEFAULT_ACP_COMMAND} (default)"), move |command| {
                        acp::set_default_command(shell, command)
                    }),
                ))
                .child(row(
                    "Wide agent layout",
                    "Widen the ACP chat transcript and composer from 720pt to 1280pt",
                    toggle(move || shell.agent_wide_layout_tracked(), move || {
                        let on = !shell.agent_wide_layout();
                        shell.update_settings(|s| {
                            s.extra.insert("agentWideLayout".into(), on.into());
                        });
                    }),
                ))
                .child(acp_args_editor(shell))
                .child(acp_modes_editor(shell))
                .child(acp_mcp_editor(shell))
                .child(acp_semantic_blocks_editor(shell))
                .child(view().h(px(24.0)))
                .child(category("Secrets"))
                .child(secrets_editor(shell))
                .child(view().h(px(24.0)))
                .child(category("Keybindings"))
                .child(row(
                    "Keybindings",
                    "Customize keyboard shortcuts (read at launch)",
                    button("Open keybindings.json", move || match keybindings::ensure_file() {
                        Ok(path) => shell.open_editable(shell.directory(), path.to_string_lossy().into_owned()),
                        Err(e) => eprintln!("rivet: could not write {}: {e}", keybindings::FILE),
                    }),
                )),
        )
        .into_element()
}

fn category(label: &'static str) -> impl IntoElement {
    text(label.to_uppercase())
        .text_xs()
        .font_weight(FontWeight::MEDIUM)
        .letter_spacing(px(0.6))
        .mb_2()
        .text_color(move || color(theme::current().vars.fg_muted).opacity(0.7))
}

/// A setting: its label and description at the left, its control at the
/// right, within a narrow column.
fn row(label: &'static str, description: &'static str, control: impl IntoElement) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .gap_4()
        .max_w(px(448.0))
        .py_2()
        .child(
            view()
                .flex_1()
                .min_w(px(0.0))
                .child(text(label).text_xs().font_weight(FontWeight::MEDIUM).text_color(move || color(theme::current().vars.fg)))
                .child(text(description).text_xs().mt(px(2.0)).text_color(move || color(theme::current().vars.fg_muted).opacity(0.7))),
        )
        .child(control)
}

/// A boolean setting: a 32×18 track, the accent when on, a 12pt
/// knob that slides.
fn toggle(on: impl Fn() -> bool + Clone + 'static, flip: impl Fn() + 'static) -> impl IntoElement {
    let knob = on.clone();
    view()
        .relative()
        .flex_shrink(0.0)
        .w(px(32.0))
        .h(px(18.0))
        .rounded(px(9.0))
        .border_1()
        .border_color(move || color(theme::current().vars.border))
        .bg(move || {
            let v = theme::current().vars;
            color(if on() { v.accent } else { lighten(v.bg, 0.08) })
        })
        .on_press(flip)
        .child(
            view()
                .absolute()
                .top(px(2.0))
                .left(move || px(if knob() { 15.0 } else { 2.0 }))
                .w(px(12.0))
                .h(px(12.0))
                .rounded_full()
                .bg(move || color(theme::current().vars.fg)),
        )
}

fn button(label: &'static str, on_press: impl Fn() + 'static) -> impl IntoElement {
    view()
        .flex_shrink(0.0)
        .px_3()
        .py_1()
        .rounded(px(4.0))
        .border_1()
        .border_color(move || color(theme::current().vars.border))
        .bg(move || color(theme::current().vars.bg_widget))
        .hover(|s| s.bg(move || color(theme::current().vars.bg_hover)))
        .on_press(on_press)
        .child(text(label).text_xs().text_color(move || color(theme::current().vars.fg)))
}

/// One of a few values: a row of segments, the current one in the accent.
fn choice<T: Copy + PartialEq + 'static>(options: &[(T, &'static str)], current: impl Fn() -> T + Clone + 'static, pick: impl Fn(T) + Clone + 'static) -> impl IntoElement {
    let mut segments = view().flex_row().flex_shrink(0.0).gap_1();
    for &(value, label) in options {
        let (current, pick) = (current.clone(), pick.clone());
        segments = segments.child(
            view()
                .px_2()
                .py_1()
                .rounded(px(4.0))
                .border_1()
                .border_color(move || color(theme::current().vars.border))
                .bg(move || {
                    let v = theme::current().vars;
                    color(if current() == value { v.accent } else { v.bg_widget })
                })
                .hover(|s| s.bg(move || color(theme::current().vars.bg_hover)))
                .on_press(move || pick(value))
                .child(text(label).text_xs().text_color(move || color(theme::current().vars.fg))),
        );
    }
    segments
}

/// A text setting: a one-line field, `placeholder` while empty. What
/// is typed is saved on Enter, when the field loses focus, and when the
/// tab closes; Escape puts back what was saved.
fn text_field(value: String, placeholder: String, save: impl Fn(&str) + 'static) -> impl IntoElement {
    let saved = signal(value.clone());
    let draft = signal(value);
    let save = std::rc::Rc::new(move || {
        let text = draft.get_untracked();
        if text != saved.get_untracked() {
            save(&text);
            saved.set(text);
        }
    });
    let (on_submit, on_blur) = (save.clone(), save.clone());
    cleanup(move || save());
    input()
        .value(move || draft.get())
        .on_change(move |t: &str| draft.set(t.to_owned()))
        .submit_behavior(SubmitBehavior::Submit)
        .on_submit(move |_: &str| on_submit())
        .on_blur(move || on_blur())
        .on_key_press(move |key: &str| {
            if key == "Escape" {
                draft.set(saved.get_untracked());
            }
        })
        .auto_correct(false)
        .auto_capitalize(AutoCapitalize::None)
        .placeholder(placeholder)
        .placeholder_color(move || color(theme::current().vars.fg_muted))
        .text_color(move || color(theme::current().vars.fg))
        .text_size(px(12.0))
        .flex_shrink(0.0)
        .w(px(160.0))
        .px_2()
        .py_1()
        .rounded(px(4.0))
        .border_1()
        .border_color(move || color(theme::current().vars.border))
        .bg(move || color(theme::current().vars.bg_widget))
}

/// Per-harness launch arguments editor (`settings.acpArgs`).
fn acp_args_editor(shell: Shell) -> impl IntoElement {
    harness_map_editor(
        shell,
        "ACP launch args",
        "Arguments passed when opening a harness with /r <name> (e.g. rho → --mode rpc). Unset harnesses auto-detect acp vs --mode rpc",
        "harness (e.g. rho)",
        "args (e.g. --mode rpc)",
        "args",
        acp::default_args_of,
        acp::set_default_args,
    )
}

/// Per-harness default ACP modes editor (`settings.acpModes`).
fn acp_modes_editor(shell: Shell) -> impl IntoElement {
    harness_map_editor(
        shell,
        "ACP default modes",
        "Mode applied automatically when each ACP harness opens (e.g. agy → auto). Also configurable from the mode picker in any ACP tab",
        "harness (e.g. agy)",
        "mode (e.g. auto)",
        "mode",
        acp::default_modes_of,
        acp::set_default_mode,
    )
}

/// ACP MCP servers editor (`mcp.json`): quick-add stdio commands or HTTP URLs,
/// toggle or remove entries, or open `mcp.json` directly for env/headers/SSE.
fn acp_mcp_editor(shell: Shell) -> impl IntoElement {
    let rev = signal(0_u64);
    let new_name = signal(String::new());
    let new_target = signal(String::new());
    let err_msg = signal(None::<String>);

    let add_entry = std::rc::Rc::new(move || {
        let name = new_name.get_untracked();
        let target = new_target.get_untracked();
        if name.trim().is_empty() || target.trim().is_empty() {
            return;
        }
        match mcp::config::add_quick(&name, &target) {
            Ok(()) => {
                new_name.set(String::new());
                new_target.set(String::new());
                err_msg.set(None);
                rev.update(|n| *n += 1);
            }
            Err(e) => err_msg.set(Some(e)),
        }
    });
    let add_on_submit = add_entry.clone();
    let add_on_press = add_entry.clone();

    view()
        .max_w(px(448.0))
        .py_2()
        .gap_2()
        .child(
            view()
                .flex_row()
                .items_start()
                .justify_between()
                .gap_3()
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text("ACP MCP servers")
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(move || color(theme::current().vars.fg)),
                        )
                        .child(
                            text("MCP servers passed to ACP agents on session start (stdio command or HTTP/SSE URL). OAuth servers stay inactive until you click Authenticate; open mcp.json for oauth, env, headers, or harness filters")
                                .text_xs()
                                .mt(px(2.0))
                                .text_color(move || color(theme::current().vars.fg_muted).opacity(0.7)),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink(0.0)
                        .child(button("↻", move || {
                            err_msg.set(None);
                            rev.update(|n| *n += 1);
                        }))
                        .child(button("Open mcp.json", move || match mcp::config::ensure_file() {
                            Ok(path) => shell.open_editable(shell.directory(), path.to_string_lossy().into_owned()),
                            Err(e) => err_msg.set(Some(format!("Could not open {}: {e}", mcp::config::FILE))),
                        })),
                ),
        )
        .child(dynamic(move || {
            let _ = rev.get();
            let _ = mcp::config::tracked_rev();
            let servers = mcp::config::load();
            if servers.is_empty() {
                return None;
            }
            let mut list = view().gap_1();
            for entry in servers {
                let name_toggle = entry.name.clone();
                let name_del = entry.name.clone();
                let name_cancel = entry.name.clone();
                let entry_for_auth = entry.clone();
                let entry_for_signout = entry.clone();
                let enabled = entry.enabled;
                let auth_status = mcp::oauth::status_for(&entry);
                let transport = entry.config.transport_label();
                let summary = entry.config.summary();
                let harness_note = (!entry.harnesses.is_empty()).then(|| format!(" [{}]", entry.harnesses.join(", ")));
                let auth_err = match &auth_status {
                    mcp::oauth::McpAuthStatus::Failed(err) => Some(err.clone()),
                    _ => None,
                };
                let auth_badge: Option<(&'static str, fn() -> u32)> = match &auth_status {
                    mcp::oauth::McpAuthStatus::Authenticated => Some(("· authenticated", || theme::current().vars.success)),
                    mcp::oauth::McpAuthStatus::NeedsAuth => Some(("· needs auth", || theme::current().vars.accent)),
                    mcp::oauth::McpAuthStatus::Authenticating => Some(("· authenticating…", || theme::current().vars.info)),
                    mcp::oauth::McpAuthStatus::Expired => Some(("· auth expired", || theme::current().vars.accent)),
                    mcp::oauth::McpAuthStatus::Failed(_) => Some(("· auth failed", || theme::current().vars.error)),
                    mcp::oauth::McpAuthStatus::NotRequired => None,
                };
                let show_auth_btn = matches!(
                    auth_status,
                    mcp::oauth::McpAuthStatus::NeedsAuth
                        | mcp::oauth::McpAuthStatus::Expired
                        | mcp::oauth::McpAuthStatus::Failed(_)
                );
                let show_cancel_btn = matches!(auth_status, mcp::oauth::McpAuthStatus::Authenticating);
                let show_signout_btn = matches!(auth_status, mcp::oauth::McpAuthStatus::Authenticated);

                let mut info_col = view()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                text(entry.name)
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(move || color(theme::current().vars.fg)),
                            )
                            .child(
                                text(format!(
                                    "{transport}{}",
                                    harness_note.as_deref().unwrap_or("")
                                ))
                                .text_size(px(10.0))
                                .text_color(move || color(theme::current().vars.fg_muted).opacity(0.75)),
                            )
                            .child(when(move || auth_badge.is_some(), move || {
                                let (label, color_fn) = auth_badge.unwrap();
                                text(label)
                                    .text_size(px(10.0))
                                    .text_color(move || color(color_fn()))
                            })),
                    )
                    .child(
                        text(summary)
                            .number_of_lines(1)
                            .text_size(px(11.0))
                            .text_color(move || color(theme::current().vars.fg_muted).opacity(0.75)),
                    );
                if let Some(err) = auth_err {
                    info_col = info_col.child(
                        text(err)
                            .number_of_lines(2)
                            .text_size(px(10.0))
                            .text_color(move || color(theme::current().vars.error)),
                    );
                }

                let mut actions = view().flex_row().items_center().gap_1().flex_shrink(0.0);
                if show_auth_btn {
                    actions = actions.child(button("Authenticate", move || {
                        err_msg.set(None);
                        mcp::oauth::start_auth(entry_for_auth.clone());
                        rev.update(|n| *n += 1);
                    }));
                } else if show_cancel_btn {
                    actions = actions.child(button("Cancel", move || {
                        mcp::oauth::cancel_auth(&name_cancel);
                        rev.update(|n| *n += 1);
                    }));
                } else if show_signout_btn {
                    actions = actions.child(button("Sign out", move || {
                        mcp::oauth::sign_out(&entry_for_signout);
                        rev.update(|n| *n += 1);
                    }));
                }
                actions = actions.child(button("×", move || match mcp::config::remove(&name_del) {
                    Ok(()) => {
                        err_msg.set(None);
                        rev.update(|n| *n += 1);
                    }
                    Err(e) => err_msg.set(Some(e)),
                }));

                list = list.child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .py(px(2.0))
                        .child(toggle(
                            move || enabled,
                            move || match mcp::config::set_enabled(&name_toggle, !enabled) {
                                Ok(()) => {
                                    err_msg.set(None);
                                    rev.update(|n| *n += 1);
                                }
                                Err(e) => err_msg.set(Some(e)),
                            },
                        ))
                        .child(info_col)
                        .child(actions),
                );
            }
            Some(list)
        }))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    input()
                        .value(move || new_name.get())
                        .on_change(move |t: &str| new_name.set(t.to_owned()))
                        .submit_behavior(SubmitBehavior::Submit)
                        .on_submit({
                            let add = add_entry;
                            move |_: &str| add()
                        })
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .placeholder("name (e.g. context7)")
                        .placeholder_color(move || color(theme::current().vars.fg_muted))
                        .text_color(move || color(theme::current().vars.fg))
                        .text_size(px(12.0))
                        .w(px(130.0))
                        .flex_shrink(0.0)
                        .px_2()
                        .py_1()
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(move || color(theme::current().vars.border))
                        .bg(move || color(theme::current().vars.bg_widget)),
                )
                .child(
                    input()
                        .value(move || new_target.get())
                        .on_change(move |t: &str| new_target.set(t.to_owned()))
                        .submit_behavior(SubmitBehavior::Submit)
                        .on_submit(move |_: &str| add_on_submit())
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .placeholder("command or https://... URL")
                        .placeholder_color(move || color(theme::current().vars.fg_muted))
                        .text_color(move || color(theme::current().vars.fg))
                        .text_size(px(12.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .px_2()
                        .py_1()
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(move || color(theme::current().vars.border))
                        .bg(move || color(theme::current().vars.bg_widget)),
                )
                .child(button("Add", move || add_on_press())),
        )
        .child(dynamic(move || {
            let msg = err_msg.get()?;
            Some(text(msg).text_xs().text_color(move || color(theme::current().vars.error)))
        }))
}

/// ACP semantic blocks editor (`semantic_blocks.json`): quick-add inline prompts
/// or skill `.md` file pointers, manage auto-discovery scan directories, toggle
/// discovered or custom blocks, or open `semantic_blocks.json` directly.
fn acp_semantic_blocks_editor(shell: Shell) -> impl IntoElement {
    let rev = signal(0_u64);
    let new_tag = signal(String::new());
    let new_target = signal(String::new());
    let new_dir = signal(String::new());
    let err_msg = signal(None::<String>);

    let add_entry = std::rc::Rc::new(move || {
        let tag = new_tag.get_untracked();
        let target = new_target.get_untracked();
        if tag.trim().is_empty() || target.trim().is_empty() {
            return;
        }
        match semantic_blocks::add_quick(&tag, &target) {
            Ok(()) => {
                new_tag.set(String::new());
                new_target.set(String::new());
                err_msg.set(None);
                rev.update(|n| *n += 1);
            }
            Err(e) => err_msg.set(Some(e)),
        }
    });
    let add_on_submit = add_entry.clone();
    let add_on_press = add_entry.clone();

    let add_dir = std::rc::Rc::new(move || {
        let dir = new_dir.get_untracked();
        if dir.trim().is_empty() {
            return;
        }
        match semantic_blocks::add_scan_dir(&dir) {
            Ok(()) => {
                new_dir.set(String::new());
                err_msg.set(None);
                rev.update(|n| *n += 1);
            }
            Err(e) => err_msg.set(Some(e)),
        }
    });
    let add_dir_submit = add_dir.clone();
    let add_dir_press = add_dir.clone();

    view()
        .max_w(px(448.0))
        .py_2()
        .gap_2()
        .child(
            view()
                .flex_row()
                .items_start()
                .justify_between()
                .gap_3()
                .child(
                    view()
                        .flex_1()
                        .min_w(px(0.0))
                        .child(
                            text("ACP semantic blocks")
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(move || color(theme::current().vars.fg)),
                        )
                        .child(
                            text("Predefined >tag skill blocks (inline prompt, skill .md file, or auto-discovered from scan dirs). Open semantic_blocks.json for templates and placeholders")
                                .text_xs()
                                .mt(px(2.0))
                                .text_color(move || color(theme::current().vars.fg_muted).opacity(0.7)),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_1()
                        .flex_shrink(0.0)
                        .child(button("↻", move || {
                            err_msg.set(None);
                            rev.update(|n| *n += 1);
                        }))
                        .child(button("Open semantic_blocks.json", move || match semantic_blocks::ensure_file() {
                            Ok(path) => shell.open_editable(shell.directory(), path.to_string_lossy().into_owned()),
                            Err(e) => err_msg.set(Some(format!("Could not open {}: {e}", semantic_blocks::FILE))),
                        })),
                ),
        )
        .child(dynamic(move || {
            let _ = rev.get();
            let _ = semantic_blocks::tracked_rev();
            let dir = shell.directory();
            let blocks = semantic_blocks::resolve_all(Some(&dir), true);
            if blocks.is_empty() {
                return None;
            }
            let mut list = view().gap_1();
            for entry in blocks {
                let tag_toggle = entry.tag.clone();
                let tag_del = entry.tag.clone();
                let enabled = entry.enabled;
                let badge = entry.source.badge();
                let summary = if !entry.description.is_empty() {
                    entry.description.clone()
                } else if let Some(ref f) = entry.file {
                    f.to_string_lossy().into_owned()
                } else {
                    entry.prompt.clone().unwrap_or_default()
                };
                let is_builtin = entry.source == semantic_blocks::SemanticBlockSource::BuiltIn;
                let mut row_el = view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .py(px(2.0));
                if is_builtin {
                    row_el = row_el.child(
                        view()
                            .w(px(32.0))
                            .items_center()
                            .justify_center()
                            .child(text("🔒").text_xs()),
                    );
                } else {
                    row_el = row_el.child(toggle(
                        move || enabled,
                        move || match semantic_blocks::set_enabled(&tag_toggle, !enabled) {
                            Ok(()) => {
                                err_msg.set(None);
                                rev.update(|n| *n += 1);
                            }
                            Err(e) => err_msg.set(Some(e)),
                        },
                    ));
                }
                row_el = row_el.child(
                        view()
                            .flex_1()
                            .min_w(px(0.0))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        text(format!(">{}", entry.tag))
                                            .text_xs()
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(move || color(theme::current().vars.fg)),
                                    )
                                    .child(
                                        text(badge)
                                            .text_size(px(10.0))
                                            .text_color(move || color(theme::current().vars.fg_muted).opacity(0.75)),
                                    ),
                            )
                            .child(
                                text(summary)
                                    .number_of_lines(1)
                                    .text_size(px(11.0))
                                    .text_color(move || color(theme::current().vars.fg_muted).opacity(0.75)),
                            ),
                    );
                if entry.is_custom {
                    row_el = row_el.child(button("×", move || match semantic_blocks::remove_block(&tag_del) {
                        Ok(()) => {
                            err_msg.set(None);
                            rev.update(|n| *n += 1);
                        }
                        Err(e) => err_msg.set(Some(e)),
                    }));
                }
                list = list.child(row_el);
            }
            Some(list)
        }))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    input()
                        .value(move || new_tag.get())
                        .on_change(move |t: &str| new_tag.set(t.to_owned()))
                        .submit_behavior(SubmitBehavior::Submit)
                        .on_submit({
                            let add = add_entry;
                            move |_: &str| add()
                        })
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .placeholder("tag (e.g. orient)")
                        .placeholder_color(move || color(theme::current().vars.fg_muted))
                        .text_color(move || color(theme::current().vars.fg))
                        .text_size(px(12.0))
                        .w(px(120.0))
                        .flex_shrink(0.0)
                        .px_2()
                        .py_1()
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(move || color(theme::current().vars.border))
                        .bg(move || color(theme::current().vars.bg_widget)),
                )
                .child(
                    input()
                        .value(move || new_target.get())
                        .on_change(move |t: &str| new_target.set(t.to_owned()))
                        .submit_behavior(SubmitBehavior::Submit)
                        .on_submit(move |_: &str| add_on_submit())
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .placeholder("inline prompt or path to .md skill")
                        .placeholder_color(move || color(theme::current().vars.fg_muted))
                        .text_color(move || color(theme::current().vars.fg))
                        .text_size(px(12.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .px_2()
                        .py_1()
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(move || color(theme::current().vars.border))
                        .bg(move || color(theme::current().vars.bg_widget)),
                )
                .child(button("Add", move || add_on_press())),
        )
        .child(
            text("Skill scan directories")
                .text_size(px(11.0))
                .font_weight(FontWeight::MEDIUM)
                .mt(px(4.0))
                .text_color(move || color(theme::current().vars.fg_muted)),
        )
        .child(dynamic(move || {
            let _ = rev.get();
            let _ = semantic_blocks::tracked_rev();
            let dirs = semantic_blocks::load_config().effective_scan_dirs();
            if dirs.is_empty() {
                return None;
            }
            let mut list = view().gap_1();
            for dir_path in dirs {
                let del_dir = dir_path.clone();
                list = list.child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_2()
                        .child(
                            text(dir_path)
                                .flex_1()
                                .min_w(px(0.0))
                                .number_of_lines(1)
                                .text_size(px(11.0))
                                .text_color(move || color(theme::current().vars.fg_muted).opacity(0.85)),
                        )
                        .child(button("×", move || match semantic_blocks::remove_scan_dir(&del_dir) {
                            Ok(()) => {
                                err_msg.set(None);
                                rev.update(|n| *n += 1);
                            }
                            Err(e) => err_msg.set(Some(e)),
                        })),
                );
            }
            Some(list)
        }))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    input()
                        .value(move || new_dir.get())
                        .on_change(move |t: &str| new_dir.set(t.to_owned()))
                        .submit_behavior(SubmitBehavior::Submit)
                        .on_submit(move |_: &str| add_dir_submit())
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .placeholder("Add scan dir (e.g. ~/.claude/commands)")
                        .placeholder_color(move || color(theme::current().vars.fg_muted))
                        .text_color(move || color(theme::current().vars.fg))
                        .text_size(px(12.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .px_2()
                        .py_1()
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(move || color(theme::current().vars.border))
                        .bg(move || color(theme::current().vars.bg_widget)),
                )
                .child(button("Add", move || add_dir_press())),
        )
        .child(dynamic(move || {
            let msg = err_msg.get()?;
            Some(text(msg).text_xs().text_color(move || color(theme::current().vars.error)))
        }))
}

/// Shared key→value editor for per-harness Settings maps (`acpArgs`, `acpModes`).
#[allow(clippy::too_many_arguments)]
fn harness_map_editor(
    shell: Shell,
    title: &'static str,
    description: &'static str,
    harness_placeholder: &'static str,
    value_placeholder: &'static str,
    field_placeholder: &'static str,
    read: fn(&crate::settings::Settings) -> std::collections::BTreeMap<String, String>,
    write: fn(Shell, &str, Option<&str>),
) -> impl IntoElement {
    let new_harness = signal(String::new());
    let new_value = signal(String::new());
    let add_entry = std::rc::Rc::new(move || {
        let h = new_harness.get_untracked();
        let v = new_value.get_untracked();
        if !h.trim().is_empty() && !v.trim().is_empty() {
            write(shell, &h, Some(&v));
            new_harness.set(String::new());
            new_value.set(String::new());
        }
    });
    let add_on_submit = add_entry.clone();
    let add_on_press = add_entry.clone();

    view()
        .max_w(px(448.0))
        .py_2()
        .gap_2()
        .child(
            view()
                .child(text(title).text_xs().font_weight(FontWeight::MEDIUM).text_color(move || color(theme::current().vars.fg)))
                .child(
                    text(description)
                        .text_xs()
                        .mt(px(2.0))
                        .text_color(move || color(theme::current().vars.fg_muted).opacity(0.7)),
                ),
        )
        .child(dynamic(move || {
            let entries = shell.settings.with(read);
            if entries.is_empty() {
                return None;
            }
            let mut list = view().gap_1();
            for (harness, value) in entries {
                let h_save = harness.clone();
                let h_del = harness.clone();
                list = list.child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            text(harness)
                                .flex_1()
                                .min_w(px(0.0))
                                .text_xs()
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(move || color(theme::current().vars.fg)),
                        )
                        .child(text_field(value, field_placeholder.into(), move |next| {
                            write(shell, &h_save, Some(next));
                        }))
                        .child(button("×", move || {
                            write(shell, &h_del, None);
                        })),
                );
            }
            Some(list)
        }))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    input()
                        .value(move || new_harness.get())
                        .on_change(move |t: &str| new_harness.set(t.to_owned()))
                        .submit_behavior(SubmitBehavior::Submit)
                        .on_submit({
                            let add = add_entry;
                            move |_: &str| add()
                        })
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .placeholder(harness_placeholder)
                        .placeholder_color(move || color(theme::current().vars.fg_muted))
                        .text_color(move || color(theme::current().vars.fg))
                        .text_size(px(12.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .px_2()
                        .py_1()
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(move || color(theme::current().vars.border))
                        .bg(move || color(theme::current().vars.bg_widget)),
                )
                .child(
                    input()
                        .value(move || new_value.get())
                        .on_change(move |t: &str| new_value.set(t.to_owned()))
                        .submit_behavior(SubmitBehavior::Submit)
                        .on_submit(move |_: &str| add_on_submit())
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .placeholder(value_placeholder)
                        .placeholder_color(move || color(theme::current().vars.fg_muted))
                        .text_color(move || color(theme::current().vars.fg))
                        .text_size(px(12.0))
                        .w(px(140.0))
                        .flex_shrink(0.0)
                        .px_2()
                        .py_1()
                        .rounded(px(4.0))
                        .border_1()
                        .border_color(move || color(theme::current().vars.border))
                        .bg(move || color(theme::current().vars.bg_widget)),
                )
                .child(button("Add", move || add_on_press())),
        )
}

/// Theme selector: swatch chips for every built-in theme, saved to `theme.json`
/// and applied live across the entire window.
fn secrets_editor(shell: Shell) -> impl IntoElement {
    let name_draft = signal(String::new());
    let val_draft = signal(String::new());
    let status_msg = signal(None::<(String, bool)>);

    let add_secret = move || {
        let name = name_draft.get_untracked();
        let val = val_draft.get_untracked();
        let hint = (!name.trim().is_empty()).then_some(name.trim());
        match secrets::save_secret(hint, &val) {
            Ok(stored) => {
                name_draft.set(String::new());
                val_draft.set(String::new());
                status_msg.set(Some((format!("Saved `{}` (hidden from AI)", stored.name), false)));
            }
            Err(e) => status_msg.set(Some((e.to_string(), true))),
        }
    };

    view()
        .max_w(px(560.0))
        .py_2()
        .gap_2()
        .child(
            view()
                .child(text("Stored secrets & SSH keys").text_sm().text_color(move || color(theme::current().vars.fg)))
                .child(
                    text("Stored locally (mode 0600) via >secret blocks or here. The AI can apply them via useSecret (e.g. .env or ~/.ssh/) without seeing their values.")
                        .text_xs()
                        .text_color(move || color(theme::current().vars.fg_muted).opacity(0.75)),
                ),
        )
        .child(dynamic(move || {
            let _ = secrets::tracked_rev();
            let list = secrets::list_metadata();
            if list.is_empty() {
                return Some(
                    text("No secrets stored yet. Type >secret in an ACP tab or add one below.")
                        .text_xs()
                        .text_color(move || color(theme::current().vars.fg_muted).opacity(0.7))
                        .into_element(),
                );
            }
            let mut rows = view().gap_1();
            for meta in list {
                let id_copy = meta.id.clone();
                let id_paste = meta.id.clone();
                let id_del = meta.id.clone();
                let name_lbl = meta.name.clone();
                let name_del = meta.name.clone();
                let kind_badge = meta.kind.badge();
                rows = rows.child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .py(px(2.0))
                        .child(text("🔒").text_xs())
                        .child(
                            view()
                                .flex_1()
                                .min_w(px(0.0))
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(
                                    text(name_lbl)
                                        .text_xs()
                                        .font_weight(FontWeight::MEDIUM)
                                        .number_of_lines(1)
                                        .text_color(move || color(theme::current().vars.fg)),
                                )
                                .child(
                                    text(kind_badge)
                                        .text_size(px(10.0))
                                        .px(px(5.0))
                                        .py(px(1.0))
                                        .rounded(px(4.0))
                                        .bg(move || color(theme::current().vars.fg).opacity(0.08))
                                        .text_color(move || color(theme::current().vars.fg_muted)),
                                )
                                .child(
                                    text("••••••••")
                                        .text_xs()
                                        .text_color(move || color(theme::current().vars.fg_muted).opacity(0.6)),
                                ),
                        )
                        .child(button("Copy", move || {
                            if let Some(s) = secrets::get_by_id_or_name(&id_copy) {
                                set_clipboard(s.value);
                                status_msg.set(Some((format!("Copied `{}`", s.name), false)));
                            }
                        }))
                        .child(button("Paste", move || {
                            if let Some(s) = secrets::get_by_id_or_name(&id_paste) {
                                let cwd = shell.directory_untracked();
                                let tid = shell.key_terminal.get_untracked().or_else(|| {
                                    shell.terms.with_untracked(|ts| {
                                        ts.iter()
                                            .find(|t| t.cwd == cwd)
                                            .or_else(|| ts.first())
                                            .map(|t| t.id)
                                    })
                                });
                                if let Some(tid) = tid {
                                    crate::state::pty_write(tid, &s.value);
                                    status_msg.set(Some((format!("Pasted `{}` into terminal", s.name), false)));
                                } else {
                                    status_msg.set(Some(("No open terminal to paste into".into(), true)));
                                }
                            }
                        }))
                        .child(button("×", move || match secrets::delete(&id_del) {
                            Ok(true) => status_msg.set(Some((format!("Removed `{name_del}`"), false))),
                            Ok(false) => {}
                            Err(e) => status_msg.set(Some((e.to_string(), true))),
                        })),
                );
            }
            Some(rows.into_element())
        }))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    input()
                        .value(move || name_draft.get())
                        .on_change(move |t: &str| name_draft.set(t.to_owned()))
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .placeholder("name (optional)")
                        .placeholder_color(move || color(theme::current().vars.fg_muted))
                        .text_color(move || color(theme::current().vars.fg))
                        .caret_color(move || color(theme::current().vars.accent))
                        .text_xs()
                        .font_family("Menlo")
                        .w(px(140.0))
                        .px_2()
                        .py_1()
                        .rounded(px(6.0))
                        .bg(move || color(theme::current().vars.bg_widget))
                        .border_1()
                        .border_color(move || color(theme::current().vars.border)),
                )
                .child(
                    input()
                        .value(move || val_draft.get())
                        .on_change(move |t: &str| val_draft.set(t.to_owned()))
                        .submit_behavior(SubmitBehavior::Submit)
                        .on_submit({
                            let add = add_secret;
                            move |_: &str| add()
                        })
                        .auto_correct(false)
                        .auto_capitalize(AutoCapitalize::None)
                        .placeholder("secret value or SSH key")
                        .placeholder_color(move || color(theme::current().vars.fg_muted))
                        .text_color(move || color(theme::current().vars.fg))
                        .caret_color(move || color(theme::current().vars.accent))
                        .text_xs()
                        .font_family("Menlo")
                        .flex_1()
                        .min_w(px(0.0))
                        .px_2()
                        .py_1()
                        .rounded(px(6.0))
                        .bg(move || color(theme::current().vars.bg_widget))
                        .border_1()
                        .border_color(move || color(theme::current().vars.border)),
                )
                .child(button("Save", add_secret)),
        )
        .child(dynamic(move || {
            let (msg, is_err) = status_msg.get()?;
            Some(
                text(msg)
                    .text_xs()
                    .text_color(if is_err { rgb(0xf87171) } else { rgb(0x98c379) }),
            )
        }))
}

fn theme_picker() -> impl IntoElement {
    let mut grid = view().flex_row().flex_wrap().gap(px(6.0)).mt_2().max_w(px(448.0));
    for item in theme::available() {
        let id = item.id;
        let (t_bg, t_accent, t_fg) = (item.bg, item.accent, item.fg);
        grid = grid.child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .px_2()
                .py_1()
                .rounded(px(4.0))
                .border_1()
                .border_color(move || {
                    let v = theme::current().vars;
                    color(if theme::current_id() == id { v.accent } else { v.border })
                })
                .bg(move || {
                    let v = theme::current().vars;
                    color(if theme::current_id() == id { v.bg_hover } else { v.bg_widget })
                })
                .hover(|s| s.bg(move || color(theme::current().vars.bg_hover)))
                .on_press(move || {
                    if let Err(e) = theme::apply(id) {
                        eprintln!("rivet: could not save theme.json: {e}");
                    }
                })
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(2.0))
                        .px(px(3.0))
                        .py(px(2.0))
                        .rounded(px(3.0))
                        .bg(color(t_bg))
                        .border_1()
                        .border_color(move || color(theme::current().vars.border))
                        .child(view().w(px(6.0)).h(px(6.0)).rounded_full().bg(color(t_accent)))
                        .child(view().w(px(6.0)).h(px(6.0)).rounded_full().bg(color(t_fg))),
                )
                .child(text(item.name).text_xs().text_color(move || color(theme::current().vars.fg))),
        );
    }
    view()
        .max_w(px(448.0))
        .py_2()
        .child(text("Theme").text_xs().font_weight(FontWeight::MEDIUM).text_color(move || color(theme::current().vars.fg)))
        .child(text("Color scheme for terminals and chrome").text_xs().mt(px(2.0)).text_color(move || color(theme::current().vars.fg_muted).opacity(0.7)))
        .child(grid)
}
