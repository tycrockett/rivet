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
    pub(super) badge: String,
    pub(super) title: String,
    pub(super) detail: Option<String>,
    pub(super) status_url: Option<String>,
    pub(super) refresh_provider: Option<Provider>,
    pub(super) can_stop: bool,
    pub(super) can_reload: bool,
    pub(super) checking: bool,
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
        let badge = match severity {
            OutageSeverity::Major => "OUTAGE",
            OutageSeverity::Degraded => "DEGRADED",
        };
        OutageBanner {
            key: format!("incident:{}:{}", inc.provider.label(), inc.id),
            severity,
            badge: badge.to_owned(),
            title: format!("{}: {}", inc.provider.label(), inc.title),
            detail: (!details.is_empty()).then(|| details.join(" · ")),
            status_url: Some(inc.url.clone()),
            refresh_provider: Some(inc.provider),
            can_stop: can_stop && (unresponsive_secs.is_some() || session_notice.is_some()),
            can_reload: can_reload && (unresponsive_secs.is_some() || session_notice.is_some()),
            checking: checking_status,
        }
    } else if let Some(sig) = session_notice {
        let badge = if sig.retrying {
            "RETRYING"
        } else if sig.kind.severity() == OutageSeverity::Major {
            "OUTAGE"
        } else {
            "DEGRADED"
        };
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
            badge: badge.to_owned(),
            title: sig.title.clone(),
            detail: (!detail.is_empty()).then_some(detail),
            status_url: provider.map(|p| p.status_url().to_owned()),
            refresh_provider: provider,
            can_stop,
            can_reload,
            checking: checking_status,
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
        let detail = if checking_status {
            match provider {
                Some(p) => format!("Checking {} status…", p.label()),
                None => "Checking provider status…".to_owned(),
            }
        } else if let Some(p) = provider {
            if matches!(provider_state, ProviderCheckState::Operational) {
                format!("{} status reports operational — request may be stuck or silently retrying.", p.label())
            } else {
                format!("No output received yet — check {} status or stop and retry.", p.label())
            }
        } else {
            "No output received yet — the model may be overloaded, rate-limited, or stuck.".to_owned()
        };
        OutageBanner {
            key,
            severity,
            badge: "UNRESPONSIVE".to_owned(),
            title,
            detail: Some(detail),
            status_url: provider.map(|p| p.status_url().to_owned()),
            refresh_provider: provider,
            can_stop,
            can_reload,
            checking: checking_status,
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


pub(super) fn outage_action_button(label: impl Into<SharedString>, tone: Rgba, on_press: impl Fn() + 'static) -> View {
    view()
        .flex_row()
        .items_center()
        .rounded_full()
        .px(px(8.0))
        .py(px(3.0))
        .bg(rgba(0xffffff1a))
        .hover(|s| s.bg(rgba(0xffffff2e)))
        .cursor_pointer()
        .on_press(on_press)
        .child(
            text(label.into())
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(tone),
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

        let (bg_color, accent_color) = match banner.severity {
            OutageSeverity::Major => (mix(0xf87171, 0x27272a, 0.24), error_tone()),
            OutageSeverity::Degraded => (mix(0xf59e0b, 0x27272a, 0.22), warning()),
        };

        let mut actions = view().flex_row().items_center().gap_1().flex_shrink_0();
        if banner.can_stop {
            let stop_live = live.clone();
            actions = actions.child(outage_action_button("Stop", rgb(FG), move || {
                cancel_turn(shell, id, &stop_live);
            }));
        }
        if banner.can_reload {
            let reload_live = live.clone();
            actions = actions.child(outage_action_button("Reload", rgb(FG), move || {
                reload_session(shell, id, &reload_live, None);
            }));
        }
        if let Some(url) = banner.status_url.clone() {
            actions = actions.child(outage_action_button("Status ↗", accent_color, move || {
                let _ = open_url(url.clone());
            }));
        }
        let refresh_provider = banner.refresh_provider;
        let refresh_label = if banner.checking { "Checking…" } else { "↻" };
        actions = actions.child(outage_action_button(refresh_label, muted(), move || {
            outage::trigger_refresh(refresh_provider, true);
        }));
        let dismiss_key = banner.key.clone();
        let dismiss_sig = live.outage.dismissed_key;
        actions = actions.child(outage_action_button("×", muted(), move || {
            dismiss_sig.set(Some(dismiss_key.clone()));
        }));

        let header = view()
            .w_full()
            .flex_row()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                view()
                    .flex_row()
                    .items_center()
                    .gap_2()
                    .flex_1()
                    .min_w(px(0.0))
                    .child(
                        view()
                            .flex_shrink_0()
                            .rounded_full()
                            .px(px(6.0))
                            .py(px(2.0))
                            .bg(Hsla::from(accent_color).opacity(0.22))
                            .child(
                                text(banner.badge)
                                    .text_size(px(9.5))
                                    .font_weight(FontWeight::BOLD)
                                    .text_color(accent_color),
                            ),
                    )
                    .child(
                        text(banner.title)
                            .min_w(px(0.0))
                            .number_of_lines(1)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(FG)),
                    ),
            )
            .child(actions);

        let mut card = view()
            .w_full()
            .flex_col()
            .gap_1()
            .rounded(px(RADIUS))
            .border_1()
            .border_color(Hsla::from(accent_color).opacity(0.45))
            .px_3()
            .py_2()
            .bg(bg_color)
            .child(header);

        if let Some(detail) = banner.detail {
            card = card.child(
                text(detail)
                    .font_family(terminals::font_family())
                    .number_of_lines(2)
                    .text_size(px(10.5))
                    .line_height(px(16.0))
                    .text_color(Hsla::from(rgb(FG)).opacity(0.8)),
            );
        }

        Some(card)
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


