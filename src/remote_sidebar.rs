//! The "Remote" tab in the workspace sidebar: lists configured SSH machines,
//! each machine's `acceptRemote: true` workspace tabs, live ACP session chips
//! to attach to, and one-click `+` spawning of new remote ACP sessions.

use std::collections::HashSet;

use nsh_base::{input, theme};
use nsh_core::{
    element::desktop::{MenuItem, popup_menu},
    prelude::*,
};

use crate::{
    acp::AcpClient,
    acpd::{self, DaemonStatus, HostTarget, RemoteTabSummary, SessionSummary},
    git,
    remote::{MachineStatus, RemoteState, remote_state},
    settings::RemoteMachine,
    sidebar::{CARD_ACTIVE, CARD_HOVER, CARD_REST, agent_pulse_color, agent_status_color, badge, card_tone, pulsing},
    state::{AgentStatus, Shell},
};

fn daemon_to_agent_status(s: DaemonStatus) -> AgentStatus {
    match s {
        DaemonStatus::Starting => AgentStatus::Starting,
        DaemonStatus::Idle => AgentStatus::Idle,
        DaemonStatus::Running => AgentStatus::Running,
        DaemonStatus::Permission => AgentStatus::Permission,
        DaemonStatus::Exited => AgentStatus::Exited,
    }
}

fn color(c: u32) -> Hsla {
    rgb(c).into()
}

/// Renders the Remote tab contents inside the sidebar scroll view.
pub fn remote_strip(shell: Shell) -> impl IntoElement {
    let remote = remote_state();
    let collapsed = signal(HashSet::<String>::new());
    let add_open = signal(false);
    let attach_err = signal(None::<String>);

    view()
        .py_2()
        .child(header_bar(shell, remote, add_open))
        .child(add_machine_panel(shell, remote, add_open))
        .child(dynamic(move || {
            let err = attach_err.get()?;
            Some(
                view()
                    .mx_2()
                    .mb_2()
                    .px_2()
                    .py(px(6.0))
                    .rounded_md()
                    .bg(color(0xf87171).opacity(0.14))
                    .border_1()
                    .border_color(color(0xf87171).opacity(0.35))
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .child(
                        text(err)
                            .flex_1()
                            .text_xs()
                            .text_color(color(0xf87171)),
                    )
                    .child(
                        text("×")
                            .text_xs()
                            .px_1()
                            .text_color(color(0xf87171))
                            .on_press(move || attach_err.set(None)),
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
                        text("Add an SSH host above (or pick one discovered from ~/.ssh/config / Tailscale) to browse its Accept Remote tabs.")
                            .text_xs()
                            .text_color(move || theme().muted_foreground),
                    )
                    .into_element();
            }
            let sections: Vec<AnyElement> = machines
                .into_iter()
                .map(|m| machine_section(shell, remote, m, collapsed, attach_err).into_element())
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
            .border_1()
            .border_color(move || color(crate::theme::current().vars.fg).opacity(0.08))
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
                let ts = remote.tailscale_suggestions.get();

                let mut pills: Vec<AnyElement> = Vec::new();
                for peer in ts.into_iter().take(6) {
                    if existing.contains(&peer.host) {
                        continue;
                    }
                    let host = peer.host.clone();
                    let label = peer.label.clone();
                    let online = peer.online;
                    pills.push(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .px(px(6.0))
                            .py(px(2.0))
                            .rounded(px(4.0))
                            .bg(Hsla::from(rgb(0xffffff)).opacity(0.06))
                            .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.14)))
                            .on_press(move || {
                                let _ = remote.add_machine(shell, host.clone(), Some(label.clone()), None);
                                add_open.set(false);
                            })
                            .child(
                                view()
                                    .w(px(6.0))
                                    .h(px(6.0))
                                    .rounded_full()
                                    .bg(move || {
                                        if online {
                                            color(0x98c379)
                                        } else {
                                            color(crate::theme::current().vars.fg_muted)
                                        }
                                    }),
                            )
                            .child(text(peer.label).text_size(px(11.0)).text_color(move || theme().sidebar_foreground))
                            .into_element(),
                    );
                }
                for alias in ssh.into_iter().take(8) {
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
                            text("Discovered hosts")
                                .text_size(px(10.0))
                                .text_color(move || theme().muted_foreground),
                        )
                        .child(view().flex_row().flex_wrap().gap_1().children(pills)),
                )
            }))
    })
}

fn machine_section(
    shell: Shell,
    remote: RemoteState,
    machine: RemoteMachine,
    collapsed: Signal<HashSet<String>>,
    attach_err: Signal<Option<String>>,
) -> impl IntoElement {
    let host = machine.host.clone();
    let display = machine.display_name().to_owned();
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
                    let m_disconnect = menu_machine.clone();
                    let host_remove = menu_machine.host.clone();
                    let _ = popup_menu(vec![
                        MenuItem::new("Refresh").on_select(move || remote.refresh_machine(m_refresh.clone())),
                        MenuItem::new("Reconnect SSH").on_select(move || {
                            acpd::disconnect_target(&HostTarget::ssh(
                                m_disconnect.host.clone(),
                                m_disconnect.remote_bin.clone(),
                            ));
                            remote.refresh_machine(m_disconnect.clone());
                        }),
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
                match remote.status_of(&machine.host) {
                    MachineStatus::Idle | MachineStatus::Loading => view()
                        .px_4()
                        .py_1()
                        .child(
                            text("Connecting over SSH…")
                                .text_xs()
                                .text_color(move || theme().muted_foreground),
                        )
                        .into_element(),
                    MachineStatus::Error(msg) => {
                        let retry_machine = machine.clone();
                        view()
                            .mx_2()
                            .mb_1()
                            .p_2()
                            .rounded_md()
                            .bg(color(0xf87171).opacity(0.10))
                            .border_1()
                            .border_color(color(0xf87171).opacity(0.25))
                            .gap_1()
                            .child(
                                text(msg)
                                    .text_xs()
                                    .text_color(color(0xf87171)),
                            )
                            .child(
                                view()
                                    .self_start()
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(Hsla::from(rgb(0xffffff)).opacity(0.08))
                                    .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.15)))
                                    .on_press(move || {
                                        acpd::disconnect_target(&HostTarget::ssh(
                                            retry_machine.host.clone(),
                                            retry_machine.remote_bin.clone(),
                                        ));
                                        remote.refresh_machine(retry_machine.clone());
                                    })
                                    .child(text("Retry").text_xs().text_color(move || theme().sidebar_foreground)),
                            )
                            .into_element()
                    }
                    MachineStatus::Online(snapshot) => {
                        if snapshot.tabs.is_empty() {
                            return view()
                                .px_4()
                                .py_1()
                                .child(
                                    text("No Accept Remote tabs on this machine. Right-click a workspace tab there → Accept Remote.")
                                        .text_xs()
                                        .text_color(move || theme().muted_foreground),
                                )
                                .into_element();
                        }
                        let rows: Vec<AnyElement> = snapshot
                            .tabs
                            .into_iter()
                            .map(|tab| remote_tab_row(shell, remote, machine.clone(), tab, attach_err).into_element())
                            .collect();
                        view().children(rows).into_element()
                    }
                }
            })
        }))
}

fn remote_tab_row(
    shell: Shell,
    remote: RemoteState,
    machine: RemoteMachine,
    tab: RemoteTabSummary,
    attach_err: Signal<Option<String>>,
) -> impl IntoElement {
    let target = HostTarget::ssh(machine.host.clone(), machine.remote_bin.clone());
    let workspace_key = target.workspace_key(&tab.path);
    let active = {
        let key = workspace_key.clone();
        move || shell.directory() == key
    };
    let select_key = workspace_key.clone();
    let spawn_target = target.clone();
    let spawn_path = tab.path.clone();
    let spawn_name = tab.name.clone();
    let menu_target = target.clone();
    let menu_path = tab.path.clone();
    let menu_name = tab.name.clone();
    let menu_key = workspace_key.clone();

    let session_chips: Vec<AnyElement> = tab
        .sessions
        .iter()
        .filter(|s| s.alive || s.status != DaemonStatus::Exited)
        .map(|s| {
            remote_session_chip(
                shell,
                remote,
                machine.clone(),
                target.clone(),
                workspace_key.clone(),
                s.clone(),
                attach_err,
            )
            .into_element()
        })
        .collect();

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
        .on_press(move || shell.select_remote_workspace(select_key.clone()))
        .on_context_menu(move |_: &ContextMenuEvent| {
            let t = menu_target.clone();
            let p = menu_path.clone();
            let n = menu_name.clone();
            let k = menu_key.clone();
            let _ = popup_menu(vec![
                MenuItem::new("Open Remote Workspace").on_select(move || shell.select_remote_workspace(k.clone())),
                MenuItem::new("New ACP Session").on_select(move || {
                    shell.open_remote_agent(t.clone(), p.clone(), n.clone());
                }),
            ]);
        })
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .px_2()
                .h(px(20.0))
                .child(
                    text(tab.name.clone())
                        .flex_1()
                        .text_sm()
                        .number_of_lines(1)
                        .text_color({
                            let active = active.clone();
                            move || if active() { theme().sidebar_accent_foreground } else { theme().sidebar_foreground }
                        }),
                )
                .when_some(tab.group.clone(), |v, g| {
                    v.child(
                        text(g)
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .text_size(px(10.0))
                            .bg(Hsla::from(rgb(0xffffff)).opacity(0.06))
                            .text_color(move || theme().muted_foreground),
                    )
                })
                .child(
                    view()
                        .w(px(18.0))
                        .h(px(18.0))
                        .items_center()
                        .justify_center()
                        .rounded(px(4.0))
                        .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.12)))
                        .on_press(move || {
                            shell.open_remote_agent(spawn_target.clone(), spawn_path.clone(), spawn_name.clone());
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
        .when(!session_chips.is_empty(), |v| {
            v.child(view().px_2().pt_1().gap(px(4.0)).children(session_chips))
        })
}

fn remote_session_chip(
    shell: Shell,
    remote: RemoteState,
    machine: RemoteMachine,
    target: HostTarget,
    workspace_key: String,
    session: SessionSummary,
    attach_err: Signal<Option<String>>,
) -> impl IntoElement {
    let status = daemon_to_agent_status(session.status);
    let label = session
        .title
        .clone()
        .or_else(|| session.agent_name.clone())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            if !session.resolved_harness.is_empty() {
                session.resolved_harness.clone()
            } else if !session.program.is_empty() {
                session.program.clone()
            } else {
                "agent".to_owned()
            }
        });
    let daemon_id = session.daemon_id.clone();
    let attached_locally = {
        let key = workspace_key.clone();
        let did = daemon_id.clone();
        move || {
            shell.agents.with(|a| {
                a.iter()
                    .any(|t| t.cwd == key && t.daemon_session_id.as_deref() == Some(did.as_str()))
            })
        }
    };

    let attach_click = {
        let target = target.clone();
        let key = workspace_key.clone();
        let did = daemon_id.clone();
        let fallback_label = label.clone();
        move || {
            attach_err.set(None);
            if let Some(existing) = shell.find_attached_remote_agent(&key, &did) {
                shell.select_remote_workspace(key.clone());
                shell.show(existing);
                return;
            }
            let target = target.clone();
            let did = did.clone();
            let key = key.clone();
            let fallback = fallback_label.clone();
            spawn(async move {
                let res = git::off_thread(move || AcpClient::attach_daemon_on_target(&target, &did)).await;
                match res {
                    Ok((client, snapshot, rx)) => {
                        shell.adopt_attached_remote_agent(key, client, snapshot, rx, fallback);
                    }
                    Err(e) => {
                        attach_err.set(Some(e));
                    }
                }
            });
        }
    };

    let menu_attach = attach_click.clone();
    let menu_target = target.clone();
    let menu_did = daemon_id.clone();
    let menu_key = workspace_key.clone();
    let menu_machine = machine.clone();

    view()
        .flex_row()
        .items_center()
        .gap(px(6.0))
        .px(px(6.0))
        .py(px(3.0))
        .rounded(px(5.0))
        .bg(move || {
            if attached_locally() {
                color(crate::theme::current().vars.accent).opacity(0.16)
            } else {
                Hsla::from(rgb(0xffffff)).opacity(0.04)
            }
        })
        .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.10)))
        .on_press(attach_click)
        .on_context_menu(move |_: &ContextMenuEvent| {
            let do_attach = menu_attach.clone();
            let kill_target = menu_target.clone();
            let kill_did = menu_did.clone();
            let kill_key = menu_key.clone();
            let refresh_m = menu_machine.clone();
            let _ = popup_menu(vec![
                MenuItem::new("Attach Session").on_select(do_attach),
                MenuItem::separator(),
                MenuItem::new("Kill Remote Session")
                    .destructive(true)
                    .on_select(move || {
                        if let Some(local_id) = shell.find_attached_remote_agent(&kill_key, &kill_did) {
                            shell.kill_agent_tab(local_id);
                        } else {
                            let t = kill_target.clone();
                            let d = kill_did.clone();
                            let m = refresh_m.clone();
                            spawn(async move {
                                let _ = git::off_thread(move || {
                                    if let Ok((client, _, _)) = AcpClient::attach_daemon_on_target(&t, &d) {
                                        client.close();
                                    }
                                })
                                .await;
                                remote.refresh_machine(m);
                            });
                            return;
                        }
                        remote.refresh_machine(refresh_m.clone());
                    }),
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
        .when_some(session.model.clone(), |v, model| {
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
