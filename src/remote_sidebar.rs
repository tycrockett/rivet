//! The "Remote" tab in the workspace sidebar: lists configured OpenSSH machines
//! (discovered from `~/.ssh/config` or added manually), their remote folders,
//! one-click interactive SSH terminals, and direct SSH coding agent sessions —
//! with no Rivet installation required on the remote host.

use std::collections::HashSet;

use nsh_base::{input, theme};
use nsh_core::{
    element::desktop::{MenuItem, popup_menu},
    prelude::*,
};

use crate::{
    remote::{MachineStatus, RemoteHostInfo, RemoteState, remote_state, workspace_key},
    settings::{RemoteMachine, normalize_tab_path, tab_name_for},
    sidebar::{CARD_ACTIVE, CARD_HOVER, CARD_REST, agent_pulse_color, agent_status_color, badge, card_tone, pulsing},
    state::{AgentTab, Shell, Term},
};

fn color(c: u32) -> Hsla {
    rgb(c).into()
}

/// Renders the Remote tab contents inside the sidebar scroll view.
pub fn remote_strip(shell: Shell) -> impl IntoElement {
    let remote = remote_state();
    let collapsed = signal(HashSet::<String>::new());
    let add_open = signal(false);
    let action_err = signal(None::<String>);

    view()
        .py_2()
        .child(header_bar(shell, remote, add_open))
        .child(add_machine_panel(shell, remote, add_open))
        .child(dynamic(move || {
            let err = action_err.get()?;
            Some(
                view()
                    .mx_2()
                    .mb_2()
                    .px_2()
                    .py(px(6.0))
                    .rounded_md()
                    .bg(color(0xf87171).opacity(0.14))
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(text(err).flex_1().text_xs().text_color(color(0xf87171)))
                    .child(
                        text("×")
                            .text_xs()
                            .px_1()
                            .text_color(color(0xf87171))
                            .on_press(move || action_err.set(None)),
                    ),
            )
        }))
        .child(dynamic(move || {
            let machines = shell.settings.with(|s| s.remotes());
            if machines.is_empty() {
                return view()
                    .px_3()
                    .py_3()
                    .child(
                        text("Add an OpenSSH host above (user@host or ~/.ssh/config alias) to open remote terminals and coding agents over SSH.")
                            .text_xs()
                            .text_color(move || theme().muted_foreground),
                    )
                    .into_element();
            }
            let sections: Vec<AnyElement> = machines
                .into_iter()
                .map(|m| machine_section(shell, remote, m, collapsed, action_err).into_element())
                .collect();
            view().children(sections).into_element()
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

fn open_term_with_err(shell: Shell, host: String, path: String, action_err: Signal<Option<String>>) {
    action_err.set(None);
    if let Err(e) = shell.open_remote_terminal(host, path) {
        action_err.set(Some(e));
    }
}

fn open_agent_for(shell: Shell, host: String, path: String) {
    let spec = shell.remote_agent_spec(&host);
    shell.open_remote_agent(host, path, spec);
}

fn machine_section(
    shell: Shell,
    remote: RemoteState,
    machine: RemoteMachine,
    collapsed: Signal<HashSet<String>>,
    action_err: Signal<Option<String>>,
) -> impl IntoElement {
    let host = machine.host.clone();
    let display = machine.display_name().to_owned();
    let add_folder_open = signal(false);
    let is_collapsed = {
        let host = host.clone();
        move || collapsed.with(|s| s.contains(&host))
    };
    let toggle_collapse = {
        let host = host.clone();
        move || {
            collapsed.update(|s| {
                if !s.remove(&host) {
                    s.insert(host.clone());
                }
            });
        }
    };
    let status = {
        let host = host.clone();
        move || remote.status_of(&host)
    };
    let refresh_machine = machine.clone();
    let menu_machine = machine.clone();
    let body_machine = machine.clone();
    let term_host = host.clone();

    view()
        .mb_1()
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .px_3()
                .pt_2()
                .pb_1()
                .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.04)))
                .on_press(toggle_collapse)
                .on_context_menu(move |_: &ContextMenuEvent| {
                    let m_refresh = menu_machine.clone();
                    let host_term = menu_machine.host.clone();
                    let host_agent = menu_machine.host.clone();
                    let host_remove = menu_machine.host.clone();
                    let home = remote
                        .host_info_of(&menu_machine.host)
                        .map(|i| i.home)
                        .unwrap_or_else(|| "~".to_owned());
                    let home_for_agent = home.clone();
                    let _ = popup_menu(vec![
                        MenuItem::new("Open SSH Terminal (~)").on_select(move || {
                            open_term_with_err(shell, host_term.clone(), home.clone(), action_err);
                        }),
                        MenuItem::new("New Agent Session (~)").on_select(move || {
                            open_agent_for(shell, host_agent.clone(), home_for_agent.clone());
                        }),
                        MenuItem::new("Add Folder…").on_select(move || {
                            add_folder_open.set(true);
                        }),
                        MenuItem::separator(),
                        MenuItem::new("Refresh").on_select(move || remote.refresh_machine(m_refresh.clone())),
                        MenuItem::separator(),
                        MenuItem::new("Remove Machine")
                            .destructive(true)
                            .on_select(move || remote.remove_machine(shell, &host_remove)),
                    ]);
                })
                .child(
                    text({
                        let is_collapsed = is_collapsed.clone();
                        move || if is_collapsed() { "▸" } else { "▾" }
                    })
                    .text_xs()
                    .text_color(move || theme().muted_foreground),
                )
                .child(
                    view()
                        .w(px(7.0))
                        .h(px(7.0))
                        .rounded_full()
                        .flex_shrink(0.0)
                        .bg({
                            let status = status.clone();
                            move || match status() {
                                MachineStatus::Online(_) => color(0x98c379),
                                MachineStatus::Loading => color(0xe5c07b),
                                MachineStatus::Error(_) => color(0xf87171),
                                MachineStatus::Idle => color(crate::theme::current().vars.fg_muted),
                            }
                        }),
                )
                .child(
                    text(display)
                        .flex_1()
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .number_of_lines(1)
                        .text_color(move || theme().sidebar_foreground),
                )
                .child(
                    view()
                        .px(px(5.0))
                        .py(px(1.0))
                        .rounded(px(4.0))
                        .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.10)))
                        .on_press(move || {
                            let home = remote
                                .host_info_of(&term_host)
                                .map(|i| i.home)
                                .unwrap_or_else(|| "~".to_owned());
                            open_term_with_err(shell, term_host.clone(), home, action_err);
                        })
                        .child(
                            text(">_")
                                .text_size(px(10.0))
                                .font_family("Menlo")
                                .text_color(move || theme().muted_foreground),
                        ),
                )
                .child(
                    view()
                        .px(px(4.0))
                        .rounded(px(4.0))
                        .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.08)))
                        .on_press(move || remote.refresh_machine(refresh_machine.clone()))
                        .child(text("↻").text_xs().text_color(move || theme().muted_foreground)),
                ),
        )
        .child(when(move || !is_collapsed(), move || {
            let machine = body_machine.clone();
            dynamic(move || {
                let machine = machine.clone();
                let st = remote.status_of(&machine.host);
                let host_info: Option<RemoteHostInfo> = match &st {
                    MachineStatus::Online(info) => Some(info.clone()),
                    _ => None,
                };
                let home_path = host_info
                    .as_ref()
                    .map(|i| i.home.clone())
                    .unwrap_or_else(|| "~".to_owned());

                let mut body = view();

                // Status header / probe info / error banner
                match st {
                    MachineStatus::Idle | MachineStatus::Loading => {
                        body = body.child(
                            view().px_4().pb_1().child(
                                text("Checking OpenSSH…")
                                    .text_size(px(10.5))
                                    .text_color(move || theme().muted_foreground),
                            ),
                        );
                    }
                    MachineStatus::Online(ref info) => {
                        let summary = if info.agents.is_empty() {
                            if info.os.is_empty() {
                                "OpenSSH ready".to_owned()
                            } else {
                                format!("{} · OpenSSH ready", info.os)
                            }
                        } else if info.os.is_empty() {
                            format!("agents: {}", info.agents.join(", "))
                        } else {
                            format!("{} · {}", info.os, info.agents.join(", "))
                        };
                        body = body.child(
                            view().px_4().pb_1().child(
                                text(summary)
                                    .text_size(px(10.0))
                                    .number_of_lines(1)
                                    .text_color(move || theme().muted_foreground),
                            ),
                        );
                    }
                    MachineStatus::Error(msg) => {
                        let retry_machine = machine.clone();
                        let ssh_host = machine.host.clone();
                        body = body.child(
                            view()
                                .mx_2()
                                .mb_1()
                                .p_2()
                                .rounded_md()
                                .bg(color(0xf87171).opacity(0.10))
                                .gap_1()
                                .child(text(msg).text_xs().text_color(color(0xf87171)))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .child(
                                            view()
                                                .px_2()
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(Hsla::from(rgb(0xffffff)).opacity(0.08))
                                                .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.15)))
                                                .on_press(move || remote.refresh_machine(retry_machine.clone()))
                                                .child(
                                                    text("Retry")
                                                        .text_xs()
                                                        .text_color(move || theme().sidebar_foreground),
                                                ),
                                        )
                                        .child(
                                            view()
                                                .px_2()
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(move || color(crate::theme::current().vars.accent).opacity(0.20))
                                                .hover(|s| s.opacity(0.9))
                                                .on_press(move || {
                                                    open_term_with_err(
                                                        shell,
                                                        ssh_host.clone(),
                                                        "~".to_owned(),
                                                        action_err,
                                                    );
                                                })
                                                .child(
                                                    text("Open SSH Terminal")
                                                        .text_xs()
                                                        .text_color(move || theme().sidebar_foreground),
                                                ),
                                        ),
                                ),
                        );
                    }
                }

                // Workspace folder list: always Home + any saved paths (deduplicated).
                let mut folders: Vec<(String, bool)> = vec![(home_path.clone(), true)];
                let mut seen: HashSet<String> = HashSet::from([normalize_tab_path(&home_path).to_owned()]);
                for p in &machine.paths {
                    let norm = normalize_tab_path(p).to_owned();
                    if !norm.is_empty() && seen.insert(norm.clone()) {
                        folders.push((norm, false));
                    }
                }
                for (path, is_home) in folders {
                    body = body.child(remote_folder_row(
                        shell,
                        remote,
                        machine.clone(),
                        path,
                        is_home,
                        action_err,
                    ));
                }

                // Add folder panel or compact trigger
                body = body.child(add_folder_section(
                    shell,
                    remote,
                    machine.clone(),
                    host_info,
                    add_folder_open,
                ));

                body.into_element()
            })
        }))
}

fn add_folder_section(
    shell: Shell,
    remote: RemoteState,
    machine: RemoteMachine,
    host_info: Option<RemoteHostInfo>,
    open: Signal<bool>,
) -> impl IntoElement {
    let draft = signal(String::new());
    let err = signal(None::<String>);
    let host_submit = machine.host.clone();
    let host_pills = machine.host.clone();
    let saved_paths: HashSet<String> = machine
        .paths
        .iter()
        .map(|p| normalize_tab_path(p).to_owned())
        .collect();
    let home_dirs: Vec<String> = host_info
        .map(|i| {
            i.home_dirs
                .into_iter()
                .filter(|d| !saved_paths.contains(normalize_tab_path(d)))
                .take(10)
                .collect()
        })
        .unwrap_or_default();

    let submit = move || {
        let raw = draft.get_untracked();
        match remote.add_path(shell, &host_submit, &raw) {
            Ok(_) => {
                draft.set(String::new());
                err.set(None);
                open.set(false);
            }
            Err(e) => err.set(Some(e)),
        }
    };

    dynamic(move || {
        if !open.get() {
            return view()
                .mx_2()
                .mb_1()
                .px_2()
                .py(px(3.0))
                .rounded(px(4.0))
                .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.05)))
                .on_press(move || open.set(true))
                .child(
                    text("+ Add folder…")
                        .text_size(px(11.0))
                        .text_color(move || theme().muted_foreground),
                )
                .into_element();
        }
        let submit = submit.clone();
        let submit_btn = submit.clone();
        let pills: Vec<AnyElement> = home_dirs
            .iter()
            .map(|dir| {
                let d = dir.clone();
                let label = tab_name_for(dir);
                let h = host_pills.clone();
                view()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded(px(4.0))
                    .bg(Hsla::from(rgb(0xffffff)).opacity(0.06))
                    .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.14)))
                    .on_press(move || {
                        let _ = remote.add_path(shell, &h, &d);
                    })
                    .child(text(label).text_size(px(10.5)).text_color(move || theme().sidebar_foreground))
                    .into_element()
            })
            .collect();

        view()
            .mx_2()
            .mb_1()
            .p_2()
            .rounded_md()
            .bg(move || card_tone(CARD_REST))
            .gap_1()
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
                            .py(px(3.0))
                            .rounded(px(4.0))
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
                            .placeholder("~/project or /path/to/dir")
                            .placeholder_color(move || color(crate::theme::current().vars.fg_muted))
                            .text_color(move || color(crate::theme::current().vars.fg)),
                    )
                    .child(
                        view()
                            .px_2()
                            .py(px(3.0))
                            .rounded(px(4.0))
                            .bg(move || color(crate::theme::current().vars.accent))
                            .hover(|s| s.opacity(0.9))
                            .on_press(move || submit_btn())
                            .child(
                                text("Add")
                                    .text_xs()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(move || color(crate::theme::current().xterm.background)),
                            ),
                    )
                    .child(
                        view()
                            .px_1()
                            .py(px(3.0))
                            .on_press(move || open.set(false))
                            .child(text("×").text_xs().text_color(move || theme().muted_foreground)),
                    ),
            )
            .child(dynamic(move || {
                err.get().map(|e| text(e).text_xs().text_color(color(0xf87171)))
            }))
            .when(!pills.is_empty(), |v| {
                v.child(
                    view()
                        .gap_1()
                        .child(
                            text("Folders in ~")
                                .text_size(px(10.0))
                                .text_color(move || theme().muted_foreground),
                        )
                        .child(view().flex_row().flex_wrap().gap_1().children(pills)),
                )
            })
            .into_element()
    })
}

fn remote_folder_row(
    shell: Shell,
    remote: RemoteState,
    machine: RemoteMachine,
    remote_path: String,
    is_home: bool,
    action_err: Signal<Option<String>>,
) -> impl IntoElement {
    let key = workspace_key(&machine.host, &remote_path);
    let active = {
        let key = key.clone();
        move || shell.directory() == key
    };
    let select_key = key.clone();
    let term_host = machine.host.clone();
    let term_path = remote_path.clone();
    let agent_host = machine.host.clone();
    let agent_path = remote_path.clone();
    let menu_host = machine.host.clone();
    let menu_path = remote_path.clone();
    let menu_key = key.clone();
    let chips_key = key.clone();

    let display_name = if is_home {
        "Home".to_owned()
    } else {
        tab_name_for(&remote_path)
    };
    let short_path = shorten_remote_path(&remote_path);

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
        .on_press(move || shell.select_remote_workspace(select_key.clone()))
        .on_context_menu(move |_: &ContextMenuEvent| {
            let h_term = menu_host.clone();
            let p_term = menu_path.clone();
            let h_agent = menu_host.clone();
            let p_agent = menu_path.clone();
            let h_rem = menu_host.clone();
            let p_rem = menu_path.clone();
            let k = menu_key.clone();
            let mut items = vec![
                MenuItem::new("Open Remote Workspace").on_select(move || shell.select_remote_workspace(k.clone())),
                MenuItem::new("Open SSH Terminal").on_select(move || {
                    open_term_with_err(shell, h_term.clone(), p_term.clone(), action_err);
                }),
                MenuItem::new("New Agent Session").on_select(move || {
                    open_agent_for(shell, h_agent.clone(), p_agent.clone());
                }),
            ];
            if !is_home {
                items.push(MenuItem::separator());
                items.push(
                    MenuItem::new("Remove Folder")
                        .destructive(true)
                        .on_select(move || remote.remove_path(shell, &h_rem, &p_rem)),
                );
            }
            let _ = popup_menu(items);
        })
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_1()
                .px_2()
                .h(px(20.0))
                .child(
                    text(display_name)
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
                .child(
                    view()
                        .px(px(4.0))
                        .h(px(18.0))
                        .items_center()
                        .justify_center()
                        .rounded(px(4.0))
                        .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.12)))
                        .on_press(move || {
                            open_term_with_err(shell, term_host.clone(), term_path.clone(), action_err);
                        })
                        .child(
                            text(">_")
                                .text_size(px(10.0))
                                .font_family("Menlo")
                                .text_color(move || theme().sidebar_foreground),
                        ),
                )
                .child(
                    view()
                        .w(px(18.0))
                        .h(px(18.0))
                        .items_center()
                        .justify_center()
                        .rounded(px(4.0))
                        .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.12)))
                        .on_press(move || {
                            open_agent_for(shell, agent_host.clone(), agent_path.clone());
                        })
                        .child(
                            text("+")
                                .text_size(px(13.0))
                                .line_height(px(18.0))
                                .text_color(move || theme().sidebar_foreground),
                        ),
                ),
        )
        .child(
            view().px_2().pt(px(1.0)).child(
                text(short_path)
                    .text_size(px(10.5))
                    .number_of_lines(1)
                    .text_color(move || theme().muted_foreground),
            ),
        )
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
    for prefix in ["/Users/", "/home/"] {
        if let Some(rest) = path.strip_prefix(prefix) {
            if let Some(slash) = rest.find('/') {
                return format!("~{}", &rest[slash..]);
            }
            return "~".to_owned();
        }
    }
    path.to_owned()
}
