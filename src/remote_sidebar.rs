//! The "Remote" tab in the workspace sidebar: machine switcher at the top and
//! saved folder tabs underneath, operating 1:1 with the Local sidebar and driven
//! from the command palette (`/finder`, `/tab`, `/r`, `/term`, git verbs, etc.).

use std::collections::HashSet;

use nsh_base::{input, theme};
use nsh_core::{
    element::desktop::{MenuItem, popup_menu},
    prelude::*,
};

use crate::{
    remote::{MachineStatus, RemoteState, remote_state, workspace_key},
    settings::{RemoteMachine, RemoteTab, normalize_tab_path, tab_name_for},
    sidebar::{
        CARD_ACTIVE, CARD_HOVER, CARD_REST, agent_pulse_color, agent_status_color, badge, card_tone,
        pulsing, split_branch, status_dot,
    },
    state::{AgentTab, Shell, Term},
};

fn color(c: u32) -> Hsla {
    rgb(c).into()
}

/// Renders the Remote tab contents inside the sidebar scroll view.
pub fn remote_strip(shell: Shell) -> impl IntoElement {
    let remote = remote_state();
    let add_open = signal(false);

    view()
        .py_2()
        .child(header_bar(shell, remote, add_open))
        .child(add_machine_panel(shell, remote, add_open))
        .child(dynamic(move || {
            let machines = shell.settings.with(|s| s.remotes());
            if machines.is_empty() {
                return view()
                    .px_3()
                    .py_3()
                    .child(
                        text("Add an OpenSSH host above (user@host or ~/.ssh/config alias), then use the command palette (/finder, /tab, /r, /term) just like local workspaces.")
                            .text_xs()
                            .text_color(move || theme().muted_foreground),
                    )
                    .into_element();
            }

            let active_host = remote
                .active_host()
                .filter(|h| machines.iter().any(|m| &m.host == h))
                .unwrap_or_else(|| machines[0].host.clone());

            let active_machine = machines
                .iter()
                .find(|m| m.host == active_host)
                .cloned()
                .unwrap_or_else(|| machines[0].clone());

            view()
                .child(machine_switcher(shell, remote, machines, active_host))
                .child(active_machine_status(remote, active_machine.clone()))
                .child(machine_tabs_list(shell, remote, active_machine))
                .into_element()
        }))
}

fn header_bar(shell: Shell, remote: RemoteState, add_open: Signal<bool>) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .px_3()
        .pb_1()
        .child(
            text("MACHINES")
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .letter_spacing(px(0.6))
                .text_color(move || theme().muted_foreground),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .child(
                    view()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.08)))
                        .on_press(move || remote.refresh_all(shell))
                        .child(text("↻").text_xs().text_color(move || theme().muted_foreground)),
                )
                .child(
                    view()
                        .px(px(6.0))
                        .py(px(2.0))
                        .rounded(px(4.0))
                        .bg(move || {
                            if add_open.get() {
                                color(crate::theme::current().vars.accent).opacity(0.2)
                            } else {
                                Hsla::from(rgb(0xffffff)).opacity(0.06)
                            }
                        })
                        .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.12)))
                        .on_press(move || {
                            let next = !add_open.get_untracked();
                            add_open.set(next);
                            if next {
                                remote.discover_suggestions();
                            }
                        })
                        .child(
                            text(move || if add_open.get() { "Done" } else { "+ Add" })
                                .text_xs()
                                .text_color(move || theme().sidebar_foreground),
                        ),
                ),
        )
}

fn add_machine_panel(shell: Shell, remote: RemoteState, add_open: Signal<bool>) -> impl IntoElement {
    let draft = signal(String::new());
    let err = signal(None::<String>);
    let visible = move || add_open.get() || shell.settings.with(|s| s.remotes().is_empty());

    let submit = move || {
        let raw = draft.get_untracked();
        match remote.add_machine(shell, raw, None, None) {
            Ok(()) => {
                draft.set(String::new());
                err.set(None);
                add_open.set(false);
            }
            Err(e) => err.set(Some(e)),
        }
    };

    when(visible, move || {
        view()
            .mx_2()
            .mb_2()
            .p_2()
            .rounded_md()
            .bg(move || card_tone(CARD_REST))
            .gap_2()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_1()
                    .child(
                        input()
                            .flex_1()
                            .min_w(px(0.0))
                            .px_2()
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .bg(move || color(crate::theme::current().xterm.background))
                            .border_1()
                            .border_color(move || color(crate::theme::current().vars.fg).opacity(0.12))
                            .text_xs()
                            .value(move || draft.get())
                            .on_change(move |t: &str| {
                                draft.set(t.to_owned());
                                if err.with_untracked(Option::is_some) {
                                    err.set(None);
                                }
                            })
                            .submit_behavior(SubmitBehavior::Submit)
                            .on_submit(move |_: &str| submit())
                            .auto_correct(false)
                            .auto_capitalize(AutoCapitalize::None)
                            .placeholder("user@host or ssh alias")
                            .placeholder_color(move || color(crate::theme::current().vars.fg_muted))
                            .text_color(move || color(crate::theme::current().vars.fg)),
                    )
                    .child(
                        view()
                            .px_2()
                            .py(px(4.0))
                            .rounded(px(5.0))
                            .bg(move || color(crate::theme::current().vars.accent))
                            .hover(|s| s.opacity(0.9))
                            .on_press(move || submit())
                            .child(
                                text("Add")
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(move || color(crate::theme::current().xterm.background)),
                            ),
                    ),
            )
            .child(dynamic(move || {
                err.get().map(|e| text(e).text_xs().text_color(color(0xf87171)))
            }))
            .child(dynamic(move || {
                let existing: HashSet<String> =
                    shell.settings.with(|s| s.remotes().into_iter().map(|m| m.host).collect());
                let ssh = remote.ssh_suggestions.get();

                let mut pills: Vec<AnyElement> = Vec::new();
                for alias in ssh.into_iter().take(12) {
                    if existing.contains(&alias) {
                        continue;
                    }
                    let host = alias.clone();
                    pills.push(
                        view()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(Hsla::from(rgb(0xffffff)).opacity(0.06))
                            .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.14)))
                            .on_press(move || {
                                let _ = remote.add_machine(shell, host.clone(), None, None);
                                remote.select_machine(shell, &host);
                                add_open.set(false);
                            })
                            .child(text(alias).text_size(px(11.0)).text_color(move || theme().sidebar_foreground))
                            .into_element(),
                    );
                }
                if pills.is_empty() {
                    return None;
                }
                Some(
                    view()
                        .gap_1()
                        .child(
                            text("From ~/.ssh/config")
                                .text_size(px(10.0))
                                .text_color(move || theme().muted_foreground),
                        )
                        .child(view().flex_row().flex_wrap().gap_1().children(pills)),
                )
            }))
    })
}

fn machine_switcher(
    shell: Shell,
    remote: RemoteState,
    machines: Vec<RemoteMachine>,
    active_host: String,
) -> impl IntoElement {
    let pills: Vec<AnyElement> = machines
        .into_iter()
        .map(|machine| {
            let host = machine.host.clone();
            let display = machine.display_name().to_owned();
            let selected = host == active_host;
            let select_host = host.clone();
            let menu_machine = machine.clone();
            let status_host = host.clone();
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .px_2()
                .py(px(4.0))
                .rounded(px(6.0))
                .bg(move || {
                    if selected {
                        color(crate::theme::current().vars.accent).opacity(0.18)
                    } else {
                        card_tone(CARD_REST)
                    }
                })
                .hover(move |s| {
                    s.bg(move || {
                        if selected {
                            color(crate::theme::current().vars.accent).opacity(0.24)
                        } else {
                            card_tone(CARD_HOVER)
                        }
                    })
                })
                .on_press(move || remote.select_machine(shell, &select_host))
                .on_context_menu(move |_: &ContextMenuEvent| {
                    let m_refresh = menu_machine.clone();
                    let host_remove = menu_machine.host.clone();
                    let _ = popup_menu(vec![
                        MenuItem::new("Refresh").on_select(move || remote.refresh_machine(m_refresh.clone())),
                        MenuItem::separator(),
                        MenuItem::new("Remove Machine")
                            .destructive(true)
                            .on_select(move || remote.remove_machine(shell, &host_remove)),
                    ]);
                })
                .child(
                    view()
                        .w(px(7.0))
                        .h(px(7.0))
                        .rounded_full()
                        .flex_shrink(0.0)
                        .bg(move || match remote.status_of(&status_host) {
                            MachineStatus::Online(_) => color(0x98c379),
                            MachineStatus::Loading => color(0xe5c07b),
                            MachineStatus::Error(_) => color(0xf87171),
                            MachineStatus::Idle => color(crate::theme::current().vars.fg_muted),
                        }),
                )
                .child(
                    text(display)
                        .text_xs()
                        .font_weight(if selected { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                        .number_of_lines(1)
                        .text_color(move || {
                            if selected {
                                theme().sidebar_accent_foreground
                            } else {
                                theme().sidebar_foreground
                            }
                        }),
                )
                .into_element()
        })
        .collect();

    view().px_2().pb_2().flex_row().flex_wrap().gap_1().children(pills)
}

fn active_machine_status(remote: RemoteState, machine: RemoteMachine) -> impl IntoElement {
    dynamic(move || match remote.status_of(&machine.host) {
        MachineStatus::Idle | MachineStatus::Loading => Some(
            view().px_3().pb_2().child(
                text("Checking OpenSSH…")
                    .text_size(px(10.5))
                    .text_color(move || theme().muted_foreground),
            ),
        ),
        MachineStatus::Online(info) => {
            let summary = if info.agents.is_empty() {
                if info.os.is_empty() {
                    "OpenSSH ready".to_owned()
                } else {
                    format!("{} · OpenSSH ready", info.os)
                }
            } else if info.os.is_empty() {
                info.agents.join(", ")
            } else {
                format!("{} · {}", info.os, info.agents.join(", "))
            };
            Some(
                view().px_3().pb_2().child(
                    text(summary)
                        .text_size(px(10.0))
                        .number_of_lines(1)
                        .text_color(move || theme().muted_foreground),
                ),
            )
        }
        MachineStatus::Error(msg) => {
            let retry_machine = machine.clone();
            Some(
                view()
                    .mx_2()
                    .mb_2()
                    .p_2()
                    .rounded_md()
                    .bg(color(0xf87171).opacity(0.10))
                    .gap_1()
                    .child(text(msg).text_xs().text_color(color(0xf87171)))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(
                                view()
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(Hsla::from(rgb(0xffffff)).opacity(0.08))
                                    .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.15)))
                                    .on_press(move || remote.refresh_machine(retry_machine.clone()))
                                    .child(text("Retry").text_xs().text_color(move || theme().sidebar_foreground)),
                            )
                            .child(
                                text("or run /term in the palette")
                                    .text_size(px(10.0))
                                    .text_color(move || theme().muted_foreground),
                            ),
                    ),
            )
        }
    })
}

fn machine_tabs_list(shell: Shell, remote: RemoteState, machine: RemoteMachine) -> impl IntoElement {
    let host = machine.host.clone();
    let saved_tabs = machine.all_tabs();
    let pinned: Vec<RemoteTab> = saved_tabs.iter().filter(|t| t.pinned).cloned().collect();
    let regular: Vec<RemoteTab> = saved_tabs.iter().filter(|t| !t.pinned).cloned().collect();
    let saved_keys: HashSet<String> = saved_tabs
        .iter()
        .map(|t| workspace_key(&host, &t.path))
        .collect();

    // Collect any unsaved remote directories on this host that currently have live
    // terminals or agents open so those tabs stay reachable in the sidebar.
    let active_unsaved_keys: Vec<String> = {
        let mut keys = Vec::new();
        let mut seen = saved_keys;
        let host_prefix = format!("{}{host}/", crate::acpd::REMOTE_WORKSPACE_PREFIX);
        shell.terms.with(|terms| {
            for t in terms {
                if t.cwd.starts_with(&host_prefix) && seen.insert(t.cwd.clone()) {
                    keys.push(t.cwd.clone());
                }
            }
        });
        shell.agents.with(|agents| {
            for a in agents {
                if a.cwd.starts_with(&host_prefix) && seen.insert(a.cwd.clone()) {
                    keys.push(a.cwd.clone());
                }
            }
        });
        keys
    };

    let mut out = view();

    let has_pinned = !pinned.is_empty();
    if has_pinned {
        out = out.child(section_label("PINNED"));
        for tab in pinned {
            out = out.child(remote_tab_row(shell, remote, host.clone(), tab, true));
        }
    }

    if !regular.is_empty() {
        if has_pinned {
            out = out.child(section_label("WORKSPACES"));
        }
        for tab in regular {
            out = out.child(remote_tab_row(shell, remote, host.clone(), tab, true));
        }
    }

    if !active_unsaved_keys.is_empty() {
        out = out.child(section_label("ACTIVE"));
        for key in active_unsaved_keys {
            let remote_path = crate::acpd::parse_remote_workspace_key(&key)
                .map(|(_, p)| crate::remote::remote_path_from_key_path(p).to_owned())
                .unwrap_or_else(|| "~".to_owned());
            let name = if remote_path == "~" {
                "Home".to_owned()
            } else {
                tab_name_for(&remote_path)
            };
            out = out.child(remote_tab_row(
                shell,
                remote,
                host.clone(),
                RemoteTab::new(name, remote_path),
                false,
            ));
        }
    }

    if saved_tabs.is_empty() {
        out = out.child(
            view().px_3().py_2().child(
                text("Use /finder in the command palette to browse folders and /tab to pin them here.")
                    .text_xs()
                    .text_color(move || theme().muted_foreground),
            ),
        );
    }

    out
}

fn section_label(label: &'static str) -> impl IntoElement {
    view().px_3().pt_1().pb_1().child(
        text(label)
            .text_size(px(10.0))
            .font_weight(FontWeight::SEMIBOLD)
            .letter_spacing(px(0.6))
            .text_color(move || theme().muted_foreground),
    )
}

fn remote_tab_row(
    shell: Shell,
    remote: RemoteState,
    host: String,
    tab: RemoteTab,
    is_saved: bool,
) -> impl IntoElement {
    let key = workspace_key(&host, &tab.path);
    let active = {
        let key = key.clone();
        move || shell.directory() == key
    };
    let hovered = signal(false);
    let show_close = {
        let active = active.clone();
        move || hovered.get() || active()
    };

    let select_key = key.clone();
    let dot_key = key.clone();
    let subtext_key = key.clone();
    let chips_key = key.clone();
    let close_host = host.clone();
    let close_path = tab.path.clone();
    let menu_host = host.clone();
    let menu_path = tab.path.clone();
    let tab_name = tab.name.clone();
    let tab_pinned = tab.pinned;
    let short_path = shorten_remote_path(&tab.path);

    view()
        .mx_2()
        .mb_1()
        .py(px(6.0))
        .rounded_md()
        .bg({
            let active = active.clone();
            move || card_tone(if active() { CARD_ACTIVE } else { CARD_REST })
        })
        .hover({
            let active = active.clone();
            move |s| s.bg(move || card_tone(if active() { CARD_ACTIVE } else { CARD_HOVER }))
        })
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
        .on_press(move || {
            shell.select_remote_workspace(select_key.clone());
            shell.refresh_status(select_key.clone());
        })
        .on_context_menu(move |_: &ContextMenuEvent| {
            let h = menu_host.clone();
            let p = menu_path.clone();
            if is_saved {
                let h_pin = h.clone();
                let p_pin = p.clone();
                let _ = popup_menu(vec![
                    MenuItem::new(if tab_pinned { "Unpin" } else { "Pin" }).on_select(move || {
                        remote.set_tab_pinned(shell, &h_pin, &p_pin, !tab_pinned);
                    }),
                    MenuItem::separator(),
                    MenuItem::new("Remove Tab")
                        .destructive(true)
                        .on_select(move || {
                            remote.remove_tab(shell, &h, &p);
                        }),
                ]);
            } else {
                let _ = popup_menu(vec![MenuItem::new("Add to Tabs").on_select(move || {
                    shell.update_settings(|cfg| {
                        let mut remotes = cfg.remotes();
                        if let Some(m) = remotes.iter_mut().find(|m| m.host == h) {
                            m.upsert_tab(&p, None);
                        }
                        cfg.set_remotes(remotes);
                    });
                })]);
            }
        })
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .px_2()
                .h(px(20.0))
                .child(status_dot(shell, dot_key))
                .child(
                    text(tab.name.clone())
                        .flex_1()
                        .text_sm()
                        .number_of_lines(1)
                        .text_color({
                            let active = active.clone();
                            move || {
                                if active() {
                                    theme().sidebar_accent_foreground
                                } else {
                                    theme().sidebar_foreground
                                }
                            }
                        }),
                )
                .when(is_saved, |v| {
                    v.child(
                        view()
                            .w(px(18.0))
                            .h(px(18.0))
                            .flex_shrink(0.0)
                            .items_center()
                            .justify_center()
                            .rounded(px(4.0))
                            .opacity(move || if show_close() { 1.0_f32 } else { 0.0 })
                            .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.08)))
                            .on_press(move || {
                                remote.remove_tab(shell, &close_host, &close_path);
                            })
                            .child(
                                text("×")
                                    .text_size(px(14.0))
                                    .line_height(px(18.0))
                                    .text_color(move || theme().sidebar_foreground),
                            ),
                    )
                }),
        )
        .child(remote_subtext(shell, subtext_key, tab_name, short_path))
        .child(dynamic(move || {
            let terms: Vec<Term> = shell.terms_of(&chips_key);
            let agents: Vec<AgentTab> = shell.agents_of(&chips_key);
            if terms.is_empty() && agents.is_empty() {
                return None;
            }
            let mut chips: Vec<AnyElement> = Vec::with_capacity(terms.len() + agents.len());
            for t in terms {
                chips.push(remote_term_chip(shell, chips_key.clone(), t).into_element());
            }
            for a in agents {
                chips.push(remote_agent_chip(shell, chips_key.clone(), a).into_element());
            }
            Some(view().px_2().pt_1().gap(px(4.0)).children(chips))
        }))
}

fn remote_subtext(shell: Shell, workspace_key: String, name: String, short_path: String) -> impl IntoElement {
    let faint = move || theme().muted_foreground.opacity(0.6);
    dynamic(move || {
        let status = shell.statuses.with(|m| m.get(&workspace_key).cloned());
        let repo = status.as_ref().and_then(|s| s.repo.clone());
        let worktree = status.as_ref().is_some_and(|s| s.worktree);
        let branch = status.as_ref().map(|s| s.branch.clone()).filter(|b| {
            !b.is_empty() && (worktree || (*b != name && Some(b) != repo.as_ref()))
        });
        let small = |t: String| text(t).text_size(px(10.0)).line_height(px(14.0)).text_color(faint);
        if status.is_none() {
            return view()
                .pl(px(24.0))
                .pr_2()
                .pb(px(1.0))
                .child(small(short_path.clone()).number_of_lines(1));
        }
        let mut line = view()
            .flex_row()
            .items_center()
            .gap(px(6.0))
            .min_w(px(0.0))
            .pl(px(24.0))
            .pr_1()
            .pb(px(1.0));
        if let Some(repo) = repo {
            line = line.child(small(repo).number_of_lines(1).flex_shrink(1.0).min_w(px(0.0)));
        }
        if branch.is_some() || worktree {
            line = line.child(small("·".into()).flex_shrink(0.0));
        }
        if worktree {
            line = line.child(
                text("⎇")
                    .text_size(px(10.0))
                    .line_height(px(14.0))
                    .flex_shrink(0.0)
                    .text_color(rgb(0xfbbf24)),
            );
        }
        if let Some(branch) = branch {
            let (head, tail) = split_branch(&branch);
            line = line.child(
                view()
                    .flex_row()
                    .min_w(px(0.0))
                    .flex_shrink(100.0)
                    .child(small(head).number_of_lines(1).min_w(px(0.0)).flex_shrink(1.0))
                    .child(small(tail).flex_shrink(0.0)),
            );
        }
        line
    })
}

fn remote_term_chip(shell: Shell, workspace_key: String, term: Term) -> impl IntoElement {
    let id = term.id;
    let label = if term.title.trim().is_empty() {
        "ssh".to_owned()
    } else {
        term.title
    };
    let select_key = workspace_key.clone();
    view()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(6.0))
        .py(px(3.0))
        .rounded(px(5.0))
        .bg(Hsla::from(rgb(0xffffff)).opacity(0.04))
        .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.10)))
        .on_press(move || {
            shell.select_remote_workspace(select_key.clone());
            shell.show(id);
        })
        .on_context_menu(move |_: &ContextMenuEvent| {
            let _ = popup_menu(vec![
                MenuItem::new("Close SSH Terminal")
                    .destructive(true)
                    .on_select(move || shell.close_tab(id)),
            ]);
        })
        .child(badge(|| color(0x61afef), ">"))
        .child(
            text(label)
                .flex_1()
                .text_xs()
                .number_of_lines(1)
                .text_color(move || theme().sidebar_foreground),
        )
}

fn remote_agent_chip(shell: Shell, workspace_key: String, agent: AgentTab) -> impl IntoElement {
    let id = agent.id;
    let status = agent.status;
    let label = if agent.label.trim().is_empty() {
        if !agent.program.is_empty() {
            agent.program.clone()
        } else {
            "agent".to_owned()
        }
    } else {
        agent.label.clone()
    };
    let select_key = workspace_key.clone();
    view()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(6.0))
        .py(px(3.0))
        .rounded(px(5.0))
        .bg(move || color(crate::theme::current().vars.accent).opacity(0.12))
        .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.12)))
        .on_press(move || {
            shell.select_remote_workspace(select_key.clone());
            shell.show(id);
        })
        .on_context_menu(move |_: &ContextMenuEvent| {
            let _ = popup_menu(vec![
                MenuItem::new("Close Agent Session")
                    .destructive(true)
                    .on_select(move || shell.close_tab(id)),
            ]);
        })
        .child(pulsing(
            badge(move || agent_status_color(status), "A"),
            move || agent_pulse_color(status),
        ))
        .child(
            text(label)
                .flex_1()
                .text_xs()
                .number_of_lines(1)
                .text_color(move || theme().sidebar_foreground),
        )
        .when_some(agent.model, |v, model| {
            v.child(
                text(model)
                    .text_size(px(10.0))
                    .number_of_lines(1)
                    .text_color(move || theme().muted_foreground),
            )
        })
}

/// Shortens `/Users/<name>/...` or `/home/<name>/...` on a remote host to `~/...`
/// for display without assuming the remote username matches the local user.
fn shorten_remote_path(path: &str) -> String {
    let p = normalize_tab_path(path);
    for prefix in ["/Users/", "/home/"] {
        if let Some(rest) = p.strip_prefix(prefix) {
            if let Some(slash) = rest.find('/') {
                return format!("~{}", &rest[slash..]);
            }
            return "~".to_owned();
        }
    }
    p.to_owned()
}
