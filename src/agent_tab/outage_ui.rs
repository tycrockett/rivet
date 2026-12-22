use super::*;

#[derive(Clone, Copy)]
pub(super) struct OutageSignals {
    /// Active outage / overload / retry signal reported by this ACP session.
    pub(super) session_notice: Signal<Option<SessionOutageSignal>>,
    /// Wall-clock timestamp (`unix_ms`) of the last meaningful model/turn activity.
    pub(super) last_activity_ms: Signal<f64>,
    /// Elapsed silence in seconds once the stall threshold is crossed.
    pub(super) unresponsive_secs: Signal<Option<u64>>,
    /// Key of the currently dismissed banner so it stays quiet until a different outage occurs.
    pub(super) dismissed_key: Signal<Option<String>>,
}

impl OutageSignals {
    pub(super) fn new(owner: Owner) -> Self {
        let now = nsh_core::time::unix_ms();
        owner.run(|| Self {
            session_notice: signal(None),
            last_activity_ms: signal(now),
            unresponsive_secs: signal(None),
            dismissed_key: signal(None),
        })
    }

    #[cfg(test)]
    pub(super) fn in_current_owner() -> Self {
        let now = nsh_core::time::unix_ms();
        Self {
            session_notice: signal(None),
            last_activity_ms: signal(now),
            unresponsive_secs: signal(None),
            dismissed_key: signal(None),
        }
    }
}

/// Resolved presentation model for the ACP outage / unresponsive-model banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OutageBanner {
    pub(super) key: String,
    pub(super) severity: OutageSeverity,
    pub(super) title: String,
    pub(super) inline_status: Option<String>,
    pub(super) detail: Option<String>,
    pub(super) status_url: Option<String>,
    pub(super) can_stop: bool,
    pub(super) can_reload: bool,
}

pub(super) fn format_stall_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem}s")
        }
    }
}

pub(super) fn compute_stall_secs(
    status: AgentStatus,
    has_active_tool: bool,
    last_activity_ms: f64,
    now_ms: f64,
) -> Option<u64> {
    let threshold = match status {
        AgentStatus::Starting => STARTUP_STALL_THRESHOLD_MS,
        AgentStatus::Running if !has_active_tool => MODEL_STALL_THRESHOLD_MS,
        _ => return None,
    };
    let elapsed_ms = (now_ms - last_activity_ms).max(0.0);
    if elapsed_ms < threshold {
        return None;
    }
    Some((elapsed_ms / 1000.0).floor() as u64)
}

pub(super) fn resolve_outage_banner(
    status: AgentStatus,
    provider: Option<Provider>,
    provider_state: &ProviderCheckState,
    fallback_incident: Option<&ProviderIncident>,
    session_notice: Option<&SessionOutageSignal>,
    unresponsive_secs: Option<u64>,
    checking_status: bool,
    dismissed_key: Option<&str>,
) -> Option<OutageBanner> {
    let active_incident = provider_state.incident().or(fallback_incident);
    let can_stop = status == AgentStatus::Running;
    let can_reload = matches!(status, AgentStatus::Starting | AgentStatus::Exited);

    let banner = if let Some(inc) = active_incident {
        let mut details = Vec::new();
        if let Some(sig) = session_notice {
            details.push(sig.title.clone());
        } else if let Some(secs) = unresponsive_secs {
            let dur = format_stall_duration(secs);
            if status == AgentStatus::Starting {
                details.push(format!("Session unresponsive for {dur}"));
            } else {
                details.push(format!("Model unresponsive for {dur}"));
            }
        }
        if let Some(d) = inc.detail.as_deref().filter(|s| !s.is_empty()) {
            details.push(d.to_owned());
        }
        let severity = match session_notice {
            Some(sig) => inc.severity.max(sig.kind.severity()),
            None => inc.severity,
        };
        OutageBanner {
            key: format!("incident:{}:{}", inc.provider.label(), inc.id),
            severity,
            title: format!("{}: {}", inc.provider.label(), inc.title),
            inline_status: None,
            detail: (!details.is_empty()).then(|| details.join(" · ")),
            status_url: Some(inc.url.clone()),
            can_stop: can_stop && (unresponsive_secs.is_some() || session_notice.is_some()),
            can_reload: can_reload && (unresponsive_secs.is_some() || session_notice.is_some()),
        }
    } else if let Some(sig) = session_notice {
        let mut detail = sig.detail.clone();
        if let Some(secs) = unresponsive_secs {
            let dur = format_stall_duration(secs);
            if !detail.is_empty() {
                detail = format!("No response for {dur} · {detail}");
            } else {
                detail = format!("No response for {dur}");
            }
        }
        OutageBanner {
            key: format!("session:{:?}:{}", sig.kind, sig.title),
            severity: sig.kind.severity(),
            title: sig.title.clone(),
            inline_status: None,
            detail: (!detail.is_empty()).then_some(detail),
            status_url: provider.map(|p| p.status_url().to_owned()),
            can_stop,
            can_reload,
        }
    } else if let Some(secs) = unresponsive_secs {
        let dur = format_stall_duration(secs);
        let severity = if secs >= STALL_MAJOR_SECS {
            OutageSeverity::Major
        } else {
            OutageSeverity::Degraded
        };
        let (key, title) = if status == AgentStatus::Starting {
            ("stall:starting".to_owned(), format!("Session not responding ({dur})"))
        } else {
            ("stall:running".to_owned(), format!("Model not responding ({dur})"))
        };
        let is_operational = matches!(provider_state, ProviderCheckState::Operational);
        let inline_status = if checking_status {
            Some(match provider {
                Some(p) => format!("Checking {} status…", p.label()),
                None => "Checking status…".to_owned(),
            })
        } else if is_operational {
            provider.map(|p| format!("{} operational", p.label()))
        } else {
            None
        };
        OutageBanner {
            key,
            severity,
            title,
            inline_status,
            detail: None,
            status_url: (!is_operational)
                .then(|| provider.map(|p| p.status_url().to_owned()))
                .flatten(),
            can_stop,
            can_reload,
        }
    } else {
        return None;
    };

    if dismissed_key == Some(banner.key.as_str()) {
        return None;
    }
    Some(banner)
}

pub(super) fn tab_provider(live: &LiveAgent) -> Option<Provider> {
    let model = live.model.get();
    let model_id = live.models.with(|m| {
        m.as_ref()
            .map(|sm| sm.current_id.clone())
            .filter(|s| !s.is_empty())
    });
    let agent_name = live.agent_name.get();
    outage::infer_provider(model.as_deref(), model_id.as_deref(), Some(&agent_name), &live.harness)
}

pub(super) fn tab_provider_untracked(live: &LiveAgent) -> Option<Provider> {
    let model = live.model.get_untracked();
    let model_id = live.models.with_untracked(|m| {
        m.as_ref()
            .map(|sm| sm.current_id.clone())
            .filter(|s| !s.is_empty())
    });
    let agent_name = live.agent_name.get_untracked();
    outage::infer_provider(model.as_deref(), model_id.as_deref(), Some(&agent_name), &live.harness)
}

pub(super) fn has_active_tool_untracked(live: &LiveAgent) -> bool {
    live.tool_calls
        .borrow()
        .values()
        .any(|t| matches!(t.status.get_untracked(), ToolStatus::Pending | ToolStatus::InProgress))
}

pub(super) fn touch_model_activity(live: &LiveAgent, clear_notice: bool) {
    live.outage.last_activity_ms.set(nsh_core::time::unix_ms());
    if live.outage.unresponsive_secs.get_untracked().is_some() {
        live.outage.unresponsive_secs.set(None);
    }
    if live
        .outage
        .dismissed_key
        .with_untracked(|k| k.as_deref().is_some_and(|s| s.starts_with("stall:")))
    {
        live.outage.dismissed_key.set(None);
    }
    if clear_notice && live.outage.session_notice.with_untracked(Option::is_some) {
        live.outage.session_notice.set(None);
    }
}

pub(super) fn record_session_outage(live: &LiveAgent, sig: SessionOutageSignal) {
    let next_key = format!("session:{:?}:{}", sig.kind, sig.title);
    if live
        .outage
        .dismissed_key
        .with_untracked(|k| k.as_deref().is_some_and(|s| s.starts_with("session:") && s != next_key))
    {
        live.outage.dismissed_key.set(None);
    }
    live.outage.session_notice.set(Some(sig));
    outage::trigger_refresh(tab_provider_untracked(live), false);
}


pub(super) fn outage_action_button(label: impl Into<SharedString>, on_press: impl Fn() + 'static) -> View {
    view()
        .flex_row()
        .items_center()
        .rounded(px(6.0))
        .px(px(8.0))
        .py(px(3.0))
        .bg(rgba(0xffffff14))
        .hover(|s| s.bg(rgba(0xffffff24)))
        .cursor_pointer()
        .on_press(on_press)
        .child(
            text(label.into())
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(FG)),
        )
}

/// Surfaces active provider outages, overload/retry signals, and unresponsive
/// model stalls right above the ACP composer with direct recovery actions.
pub(super) fn outage_bar(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let monitor = outage::maybe_monitor();
    dynamic(move || {
        let status = live.status.get();
        let provider = tab_provider(&live);
        let (provider_state, fallback_incident, checking) = match monitor {
            Some(m) => match provider {
                Some(p) => (m.state_of(p), None, m.is_checking(Some(p))),
                None => {
                    let fallback = m.active_incidents().into_iter().next();
                    (ProviderCheckState::Unknown, fallback, m.is_checking(None))
                }
            },
            None => (ProviderCheckState::Unknown, None, false),
        };
        let session_notice = live.outage.session_notice.get();
        let unresponsive_secs = live.outage.unresponsive_secs.get();
        let dismissed = live.outage.dismissed_key.get();

        let banner = resolve_outage_banner(
            status,
            provider,
            &provider_state,
            fallback_incident.as_ref(),
            session_notice.as_ref(),
            unresponsive_secs,
            checking,
            dismissed.as_deref(),
        )?;

        let dot_color = match banner.severity {
            OutageSeverity::Major => error_tone(),
            OutageSeverity::Degraded => warning(),
        };

        let mut actions = view().flex_row().items_center().gap(px(6.0)).flex_shrink_0();
        if let Some(url) = banner.status_url.clone() {
            actions = actions.child(
                text("Status ↗")
                    .px(px(4.0))
                    .text_size(px(10.5))
                    .text_color(muted())
                    .hover(|s| s.text_color(rgb(FG)))
                    .cursor_pointer()
                    .on_press(move || {
                        let _ = open_url(url.clone());
                    }),
            );
        }
        if banner.can_stop {
            let stop_live = live.clone();
            actions = actions.child(outage_action_button("Stop", move || {
                cancel_turn(shell, id, &stop_live);
            }));
        }
        if banner.can_reload {
            let reload_live = live.clone();
            actions = actions.child(outage_action_button("Reload", move || {
                reload_session(shell, id, &reload_live, None);
            }));
        }
        let dismiss_key = banner.key.clone();
        let dismiss_sig = live.outage.dismissed_key;
        actions = actions.child(
            text("×")
                .px_1()
                .text_size(px(12.0))
                .text_color(faint())
                .hover(|s| s.text_color(rgb(FG)))
                .cursor_pointer()
                .on_press(move || {
                    dismiss_sig.set(Some(dismiss_key.clone()));
                }),
        );

        let mut body = view().flex_1().min_w(px(0.0)).gap(px(1.0));
        if let Some(inline_status) = banner.inline_status {
            body = body.child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .min_w(px(0.0))
                    .child(
                        text(banner.title)
                            .flex_shrink_0()
                            .number_of_lines(1)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(FG)),
                    )
                    .child(
                        text(format!("· {inline_status}"))
                            .min_w(px(0.0))
                            .number_of_lines(1)
                            .text_size(px(11.0))
                            .text_color(muted()),
                    ),
            );
        } else {
            body = body.child(
                text(banner.title)
                    .min_w(px(0.0))
                    .number_of_lines(1)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(FG)),
            );
        }

        if let Some(detail) = banner.detail {
            body = body.child(
                text(detail)
                    .min_w(px(0.0))
                    .number_of_lines(2)
                    .text_size(px(10.5))
                    .text_color(muted()),
            );
        }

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
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(7.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(view().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot_color).flex_shrink_0())
                        .child(body),
                )
                .child(actions),
        )
    })
}

pub(super) fn error_bar(error: Signal<Option<String>>, outage: OutageSignals) -> impl IntoElement {
    dynamic(move || {
        let msg = error.get()?;
        // Avoid showing the same provider outage twice when `outage_bar` is already displaying it.
        if let Some(sig) = outage.session_notice.get() {
            let session_key = format!("session:{:?}:{}", sig.kind, sig.title);
            let dismissed = outage
                .dismissed_key
                .with(|k| k.as_deref() == Some(session_key.as_str()));
            if !dismissed && outage::classify_error_text(&msg).is_some() {
                return None;
            }
        }
        Some(
            view()
                .w_full()
                .rounded(px(RADIUS))
                .px_3()
                .py_2()
                .bg(mix(0xf87171, 0x27272a, 0.3))
                .child(
                    text(msg)
                        .font_family(terminals::font_family())
                        .text_size(px(11.0))
                        .line_height(px(18.0))
                        .text_color(rgb(FG)),
                ),
        )
    })
}


