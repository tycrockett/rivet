use super::*;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct QueuedPrompt {
    pub(super) id: u64,
    pub(super) text: String,
    pub(super) attachments: Vec<Attachment>,
    pub(super) queued_at_ms: f64,
}


/// Action selectable on a queued prompt row (via click or Left/Right + Enter).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum QueueAction {
    /// Pull the queued prompt back into the composer to edit (default on Up).
    Edit,
    /// Non-destructive mid-turn steer (`_session/steering` or `rho` `steer`).
    Steer,
    /// Cancel/interrupt the running turn and dispatch this queued prompt immediately.
    Force,
    /// Dispatch immediately while Idle.
    Send,
    /// Remove the queued prompt from the queue.
    Cancel,
}

/// Highlighted prompt target when navigating upward from the composer with arrow keys.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PromptNav {
    /// A queued prompt card above the composer (`action` defaults to `QueueAction::Edit`).
    Queued { queued_id: u64, action: QueueAction },
    /// A sent user prompt bubble in the chat transcript.
    Sent { entry_key: u64 },
}

pub(super) fn queue_actions_for(status: AgentStatus, supports_steering: bool) -> &'static [QueueAction] {
    match status {
        AgentStatus::Idle => &[QueueAction::Edit, QueueAction::Send, QueueAction::Cancel],
        AgentStatus::Running if supports_steering => {
            &[QueueAction::Edit, QueueAction::Steer, QueueAction::Force, QueueAction::Cancel]
        }
        AgentStatus::Running | AgentStatus::Permission => {
            &[QueueAction::Edit, QueueAction::Force, QueueAction::Cancel]
        }
        AgentStatus::Starting | AgentStatus::Exited => &[QueueAction::Edit, QueueAction::Cancel],
    }
}

pub(super) fn resolve_queue_action(action: QueueAction, status: AgentStatus, supports_steering: bool) -> QueueAction {
    let actions = queue_actions_for(status, supports_steering);
    if actions.contains(&action) {
        action
    } else {
        actions.first().copied().unwrap_or(QueueAction::Edit)
    }
}

pub(super) fn selected_queue_action(
    nav: Option<PromptNav>,
    queued_id: u64,
    status: AgentStatus,
    supports_steering: bool,
) -> Option<QueueAction> {
    match nav {
        Some(PromptNav::Queued { queued_id: qid, action }) if qid == queued_id => {
            Some(resolve_queue_action(action, status, supports_steering))
        }
        _ => None,
    }
}

/// Ordered list of selectable prompts from top (oldest sent prompt) to bottom
/// (newest queued prompt immediately above the composer).
pub(super) fn navigable_prompt_targets(live: &LiveAgent) -> Vec<PromptNav> {
    let mut targets = live.entries.with_untracked(|entries| {
        entries
            .iter()
            .filter_map(|e| match e.kind {
                EntryKind::User { text, attachments, .. }
                    if !text.with_untracked(String::is_empty)
                        || !attachments.with_untracked(Vec::is_empty) =>
                {
                    Some(PromptNav::Sent { entry_key: e.key })
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    });
    live.queued_prompts.with_untracked(|queued| {
        for item in queued {
            targets.push(PromptNav::Queued {
                queued_id: item.id,
                action: QueueAction::Edit,
            });
        }
    });
    targets
}

pub(super) fn has_sent_prompts_tracked(entries: Signal<Vec<ThreadEntry>>) -> bool {
    entries.with(|list| {
        list.iter().any(|e| match e.kind {
            EntryKind::User { text, attachments, .. } => {
                !text.with(String::is_empty) || !attachments.with(Vec::is_empty)
            }
            _ => false,
        })
    })
}

pub(super) fn prompt_nav_same_item(a: PromptNav, b: PromptNav) -> bool {
    match (a, b) {
        (PromptNav::Queued { queued_id: x, .. }, PromptNav::Queued { queued_id: y, .. }) => x == y,
        (PromptNav::Sent { entry_key: x }, PromptNav::Sent { entry_key: y }) => x == y,
        _ => false,
    }
}

/// Moves prompt selection up (`delta < 0`) or down (`delta > 0`) through the
/// vertical stack `[sent prompts (oldest..newest), queued prompts (front..back)]`.
/// Returns `true` if a prompt remains highlighted, or `false` if navigation exited
/// downward back into the composer.
pub(super) fn move_prompt_nav_vertical(live: &LiveAgent, delta: isize) -> bool {
    let targets = navigable_prompt_targets(live);
    if targets.is_empty() {
        live.prompt_nav.set(None);
        return false;
    }
    let Some(cur) = live.prompt_nav.get_untracked() else {
        if delta < 0 {
            if let Some(&last) = targets.last() {
                live.prompt_nav.set(Some(last));
                return true;
            }
        }
        return false;
    };
    let Some(pos) = targets.iter().position(|&t| prompt_nav_same_item(t, cur)) else {
        if delta < 0 {
            if let Some(&last) = targets.last() {
                live.prompt_nav.set(Some(last));
                return true;
            }
        }
        live.prompt_nav.set(None);
        return false;
    };
    if delta < 0 {
        let next_pos = pos.saturating_sub((-delta) as usize);
        if next_pos != pos {
            live.prompt_nav.set(Some(targets[next_pos]));
        }
        true
    } else if delta > 0 {
        let next_pos = pos.saturating_add(delta as usize);
        if next_pos < targets.len() {
            live.prompt_nav.set(Some(targets[next_pos]));
            true
        } else {
            live.prompt_nav.set(None);
            false
        }
    } else {
        true
    }
}

pub(super) fn move_queue_action(live: &LiveAgent, delta: isize) {
    let Some(PromptNav::Queued { queued_id, action }) = live.prompt_nav.get_untracked() else {
        return;
    };
    if !live.queued_prompts.with_untracked(|q| q.iter().any(|i| i.id == queued_id)) {
        live.prompt_nav.set(None);
        return;
    }
    let actions = queue_actions_for(live.status.get_untracked(), live.supports_steering.get_untracked());
    if actions.is_empty() {
        return;
    }
    let resolved = resolve_queue_action(action, live.status.get_untracked(), live.supports_steering.get_untracked());
    let cur = actions.iter().position(|&a| a == resolved).unwrap_or(0);
    let n = actions.len();
    let next = if delta >= 0 {
        (cur + delta as usize) % n
    } else {
        (cur + n - ((-delta) as usize % n)) % n
    };
    live.prompt_nav.set(Some(PromptNav::Queued {
        queued_id,
        action: actions[next],
    }));
}

pub(super) fn activate_prompt_nav(shell: Shell, id: u64, live: &LiveAgent) {
    let Some(nav) = live.prompt_nav.get_untracked() else {
        return;
    };
    match nav {
        PromptNav::Sent { entry_key } => {
            live.prompt_nav.set(None);
            pull_sent_prompt_to_draft(shell, id, live, entry_key);
        }
        PromptNav::Queued { queued_id, action } => {
            if !live.queued_prompts.with_untracked(|q| q.iter().any(|item| item.id == queued_id)) {
                live.prompt_nav.set(None);
                return;
            }
            let resolved = resolve_queue_action(
                action,
                live.status.get_untracked(),
                live.supports_steering.get_untracked(),
            );
            match resolved {
                QueueAction::Edit => {
                    live.prompt_nav.set(None);
                    pull_queued_prompt_to_draft(live, queued_id, true);
                }
                QueueAction::Steer => {
                    force_dispatch_queued(shell, id, live, queued_id, QueueForceMode::Steer);
                    live.prompt_nav.set(None);
                }
                QueueAction::Force => {
                    force_dispatch_queued(shell, id, live, queued_id, QueueForceMode::Interrupt);
                    live.prompt_nav.set(None);
                }
                QueueAction::Send => {
                    dispatch_queued_prompt(shell, id, live, Some(queued_id));
                    live.prompt_nav.set(None);
                }
                QueueAction::Cancel => {
                    let next_queued = live.queued_prompts.with_untracked(|q| {
                        let pos = q.iter().position(|item| item.id == queued_id)?;
                        if pos + 1 < q.len() {
                            Some(q[pos + 1].id)
                        } else if pos > 0 {
                            Some(q[pos - 1].id)
                        } else {
                            None
                        }
                    });
                    remove_queued_prompt(live, queued_id);
                    if let Some(next_id) = next_queued {
                        live.prompt_nav.set(Some(PromptNav::Queued {
                            queued_id: next_id,
                            action: QueueAction::Edit,
                        }));
                    } else {
                        live.prompt_nav.set(None);
                    }
                }
            }
        }
    }
}

pub(super) fn load_prompt_into_composer(live: &LiveAgent, text: String, attachments: Vec<Attachment>) {
    let next_img = attachments
        .iter()
        .filter(|a| matches!(a.kind, AttachmentKind::Image { .. }))
        .count() as u32
        + 1;
    set_composer_plain_text(live, text, true);
    live.attachments.set(attachments);
    live.next_image_num.set(next_img);
}

pub(super) fn pull_queued_prompt_to_draft(live: &LiveAgent, queued_id: u64, allow_replace: bool) -> bool {
    if !allow_replace {
        let composer_empty = composer_is_empty_untracked(live)
            && live.attachments.with_untracked(Vec::is_empty);
        if !composer_empty {
            return false;
        }
    }
    let mut pulled = None;
    live.queued_prompts.update(|q| {
        if let Some(pos) = q.iter().position(|item| item.id == queued_id) {
            pulled = Some(q.remove(pos));
        }
    });
    let Some(item) = pulled else {
        return false;
    };
    clear_nav_if_queued_removed(live, item.id);
    if let Some(client) = live.client() {
        client.remove_queued_prompt(item.id);
    }
    load_prompt_into_composer(live, item.text, item.attachments);
    true
}

pub(super) fn pull_sent_prompt_to_draft(shell: Shell, id: u64, live: &LiveAgent, entry_key: u64) -> bool {
    let mut found = None;
    live.entries.update(|entries| {
        let mut rev_index = 0usize;
        let mut target_pos = None;
        for (pos, e) in entries.iter().enumerate().rev() {
            if matches!(e.kind, EntryKind::User { .. }) {
                if e.key == entry_key {
                    target_pos = Some((pos, rev_index));
                    break;
                }
                rev_index += 1;
            }
        }
        let Some((pos, rev_idx)) = target_pos else {
            return;
        };
        let removed = entries.remove(pos);
        if let EntryKind::User { text, attachments, .. } = removed.kind {
            let body = text.get_untracked();
            let cloned_attachments = attachments
                .get_untracked()
                .into_iter()
                .map(|mut a| {
                    a.id = next_key();
                    a
                })
                .collect::<Vec<_>>();
            found = Some((rev_idx, body, cloned_attachments));
        }
    });
    let Some((rev_index, text, attachments)) = found else {
        return false;
    };
    if matches!(live.prompt_nav.get_untracked(), Some(PromptNav::Sent { entry_key: k }) if k == entry_key) {
        live.prompt_nav.set(None);
    }
    if let Some(client) = live.client() {
        client.remove_user_prompt(rev_index, &text);
    }
    let last_prompt = live.entries.with_untracked(|list| {
        list.iter().rev().find_map(|e| match e.kind {
            EntryKind::User { text, .. } => text.with_untracked(|s| prompt_preview(s)),
            _ => None,
        })
    });
    shell.update_agent(id, |a| a.prompt = last_prompt);
    load_prompt_into_composer(live, text, attachments);
    true
}

pub(super) fn dispatch_queued_prompt(shell: Shell, id: u64, live: &LiveAgent, queued_id: Option<u64>) -> bool {
    if live.status.get_untracked() != AgentStatus::Idle {
        return false;
    }
    if live.queued_prompts.with_untracked(Vec::is_empty) {
        return false;
    }
    let mut next = None;
    live.queued_prompts.update(|q| {
        let pos = match queued_id {
            Some(qid) => q.iter().position(|item| item.id == qid),
            None => (!q.is_empty()).then_some(0),
        };
        if let Some(pos) = pos {
            next = Some(q.remove(pos));
        }
    });
    let Some(item) = next else {
        return false;
    };
    clear_nav_if_queued_removed(live, item.id);
    if let Some(client) = live.client() {
        client.remove_queued_prompt(item.id);
    }
    send_prompt_with_attachments(shell, id, &item.text, item.attachments).is_ok()
}

pub(super) fn dispatch_next_queued(shell: Shell, id: u64, live: &LiveAgent) -> bool {
    dispatch_queued_prompt(shell, id, live, None)
}

/// Immediately pushes a queued prompt using the requested `mode`:
/// - `Idle`: dispatches it as a normal prompt.
/// - `QueueForceMode::Steer` while `Running` on a steering-capable harness (`omp acp`, `rho --mode rpc`):
///   injects it mid-turn via `_session/steering` / `steer` without aborting the turn.
/// - `QueueForceMode::Interrupt` (or `Permission` / non-steering harness like `agy acp`):
///   cancels the active turn / pending prompt and dispatches the queued prompt as
///   soon as the turn settles.
pub(super) fn force_dispatch_queued(shell: Shell, id: u64, live: &LiveAgent, queued_id: u64, mode: QueueForceMode) {
    let status = live.status.get_untracked();
    if matches!(status, AgentStatus::Starting | AgentStatus::Exited) {
        return;
    }
    let Some(client) = live.client() else {
        return;
    };
    if client.is_daemon() {
        let is_steer =
            mode == QueueForceMode::Steer && status == AgentStatus::Running && live.supports_steering.get_untracked();
        if !is_steer && matches!(status, AgentStatus::Running | AgentStatus::Permission) {
            settle_running_tools(live, ToolStatus::Cancelled);
            clear_pending_permissions(live);
            clear_pending_elicitations(live, true);
        }
        if let Err(e) = client.force_queued_prompt(queued_id, mode) {
            live.error.set(Some(e));
        }
        return;
    }

    // Local-client fallback (direct subprocess or tests).
    match status {
        AgentStatus::Idle => {
            let mut target = None;
            live.queued_prompts.update(|q| {
                let pos = if queued_id == 0 {
                    (!q.is_empty()).then_some(0)
                } else {
                    q.iter().position(|item| item.id == queued_id)
                };
                if let Some(pos) = pos {
                    target = Some(q.remove(pos));
                }
            });
            if let Some(item) = target {
                clear_nav_if_queued_removed(live, item.id);
                let _ = send_prompt_with_attachments(shell, id, &item.text, item.attachments);
            }
        }
        AgentStatus::Running if mode == QueueForceMode::Steer && client.supports_steering() => {
            let mut target = None;
            live.queued_prompts.update(|q| {
                let pos = if queued_id == 0 {
                    (!q.is_empty()).then_some(0)
                } else {
                    q.iter().position(|item| item.id == queued_id)
                };
                if let Some(pos) = pos {
                    target = Some(q.remove(pos));
                }
            });
            let Some(item) = target else { return };
            clear_nav_if_queued_removed(live, item.id);
            let blocks = build_prompt_blocks_for_cwd(&item.text, &item.attachments, Some(&live.cwd));
            live.error.set(None);
            live.follow_tail.set(true);
            finish_assistant(live);
            let preview = prompt_preview(&item.text);
            let (body, attached, animate_in) = live.owner.run(|| {
                (
                    signal(item.text.clone()),
                    signal(item.attachments.clone()),
                    signal(Some(nsh_core::time::unix_ms())),
                )
            });
            live.entries.update(|list| {
                list.push(ThreadEntry {
                    key: next_key(),
                    kind: EntryKind::User { text: body, attachments: attached, animate_in },
                });
            });
            if let Some(p) = preview {
                shell.update_agent(id, |a| a.prompt = Some(p));
            }
            live.local_steering_in_flight.borrow_mut().push_back(item);
            if let Err(e) = client.steer_prompt_blocks(&blocks) {
                live.local_steering_in_flight.borrow_mut().pop_back();
                live.error.set(Some(e));
            }
        }
        AgentStatus::Running | AgentStatus::Permission => {
            live.queued_prompts.update(|q| {
                if let Some(pos) = q.iter().position(|item| item.id == queued_id) {
                    if pos != 0 {
                        let moved = q.remove(pos);
                        q.insert(0, moved);
                    }
                }
            });
            live.force_dispatch_on_cancel.set(true);
            cancel_turn_inner(shell, id, live, true);
        }
        AgentStatus::Starting | AgentStatus::Exited => {}
    }
}

pub(super) fn send_prompt_with_attachments(shell: Shell, id: u64, text: &str, attachments: Vec<Attachment>) -> Result<(), String> {
    let live = SESSIONS.with(|s| s.borrow().get(&id).cloned()).ok_or_else(|| "Agent session is closed".to_owned())?;
    match live.status.get_untracked() {
        AgentStatus::Idle => {}
        AgentStatus::Starting => return Err("Agent session is still starting".into()),
        AgentStatus::Running => return Err("Agent session is currently busy".into()),
        AgentStatus::Permission => return Err("Agent session is waiting on a permission prompt".into()),
        AgentStatus::Exited => return Err("Agent session has exited".into()),
    }
    let raw_text = text.trim();
    if raw_text.is_empty() && attachments.is_empty() {
        return Err("Prompt text is empty".into());
    }
    let display_text = redact_secrets_in_prompt(raw_text)?;
    let client = live.client().ok_or_else(|| "Agent connection unavailable".to_owned())?;
    let blocks = build_prompt_blocks_for_cwd(&display_text, &attachments, Some(&live.cwd));
    let attachments_json = serialize_attachments(&attachments);
    live.error.set(None);
    touch_model_activity(&live, true);
    clear_pending_permissions(&live);
    clear_pending_elicitations(&live, true);
    live.turn_had_ask_tool.set(false);
    live.turn_had_elicitation.set(false);
    live.turn_pr_refreshed.set(false);
    live.turn_started_at_ms.set(Some(nsh_core::time::unix_ms()));
    live.turn_edited_files.borrow_mut().clear();
    *live.last_turn_usage.borrow_mut() = None;
    *live.pending_ask_input.borrow_mut() = None;
    live.follow_tail.set(true);
    finish_assistant(&live);
    let preview = prompt_preview(&display_text);
    let (body, attached, animate_in) = live.owner.run(|| {
        (
            signal(display_text.clone()),
            signal(attachments),
            signal(Some(nsh_core::time::unix_ms())),
        )
    });
    live.entries.update(|list| {
        list.push(ThreadEntry {
            key: next_key(),
            kind: EntryKind::User { text: body, attachments: attached, animate_in },
        });
    });
    live.status.set(AgentStatus::Running);
    shell.update_agent(id, |a| {
        a.status = AgentStatus::Running;
        if preview.is_some() {
            a.prompt = preview;
        }
    });
    if let Err(e) = client.send_prompt(&display_text, attachments_json, &blocks) {
        live.error.set(Some(e.clone()));
        live.status.set(AgentStatus::Idle);
        shell.update_agent(id, |a| a.status = AgentStatus::Idle);
        return Err(e);
    }
    Ok(())
}

/// Closes tab `id`'s ACP subprocess and drops its state.

pub(super) fn refresh_parked_count_async(live: LiveAgent) {
    let cwd = live.cwd.clone();
    let count_sig = live.parked_count;
    spawn(async move {
        let count = git::off_thread(move || {
            let path = parked_queue::queue_file_for_cwd(&cwd);
            parked_queue::read_items(&path).len()
        })
        .await;
        count_sig.set(count);
    });
}

pub(super) fn walk_session_ids(shell: Shell, id: u64) -> (Option<String>, Option<String>) {
    shell
        .agent(id)
        .map(|tab| (tab.session_id, tab.daemon_session_id))
        .unwrap_or((None, None))
}

pub(super) fn persist_active_walk(shell: Shell, id: u64, live: &LiveAgent) {
    let Some(state) = live.parked_walk.get_untracked() else {
        return;
    };
    let (sid, did) = walk_session_ids(shell, id);
    let key = WalkSessionKey {
        session_id: sid.as_deref(),
        daemon_session_id: did.as_deref(),
        cwd: &live.cwd,
    };
    parked_queue::save_walk(key, &state, true);
    live.paused_walk_badge.set(None);
}

pub(super) fn pause_active_walk(shell: Shell, id: u64, live: &LiveAgent) {
    let Some(state) = live.parked_walk.get_untracked() else {
        return;
    };
    let (sid, did) = walk_session_ids(shell, id);
    let key = WalkSessionKey {
        session_id: sid.as_deref(),
        daemon_session_id: did.as_deref(),
        cwd: &live.cwd,
    };
    parked_queue::save_walk(key, &state, false);
    live.parked_walk.set(None);
    live.paused_walk_badge.set(state.badge_progress());
}

/// Restores a persisted `@rivet/q` walk for tab `id`'s session.
/// When `replace_existing` is true (e.g., switching sessions via `@rivet/resume`),
/// replaces any open walk with the target session's active walk (or `None`).
pub(super) fn restore_persisted_walk(shell: Shell, id: u64, live: &LiveAgent, replace_existing: bool) {
    let (sid, did) = walk_session_ids(shell, id);
    let key = WalkSessionKey {
        session_id: sid.as_deref(),
        daemon_session_id: did.as_deref(),
        cwd: &live.cwd,
    };
    if !replace_existing && live.parked_walk.with_untracked(Option::is_some) {
        persist_active_walk(shell, id, live);
        return;
    }
    match parked_queue::load_session_walk(key) {
        Some(saved) if saved.active => {
            parked_queue::rebind_session_walk(key);
            live.parked_walk.set(Some(saved.state));
            live.paused_walk_badge.set(None);
        }
        Some(saved) => {
            parked_queue::rebind_session_walk(key);
            if replace_existing {
                live.parked_walk.set(None);
            }
            live.paused_walk_badge.set(saved.state.badge_progress());
        }
        None => {
            if replace_existing {
                live.parked_walk.set(None);
            }
            live.paused_walk_badge.set(None);
        }
    }
}

pub(super) fn other_active_walk_sessions(shell: Shell, id: u64) -> Vec<(Option<String>, Option<String>)> {
    let active_ids: Vec<u64> = SESSIONS.with(|s| {
        s.borrow()
            .iter()
            .filter_map(|(&tab_id, live)| {
                (tab_id != id && live.parked_walk.with_untracked(Option::is_some)).then_some(tab_id)
            })
            .collect()
    });
    if active_ids.is_empty() {
        return Vec::new();
    }
    shell.agents.with_untracked(|agents| {
        agents
            .iter()
            .filter(|a| active_ids.contains(&a.id))
            .map(|a| (a.session_id.clone(), a.daemon_session_id.clone()))
            .collect()
    })
}

pub(super) fn resume_parked_walk(shell: Shell, id: u64, live: &LiveAgent) {
    if live.parked_walk.with_untracked(Option::is_some) {
        live.parked_overlay.set(None);
        return;
    }
    let (sid, did) = walk_session_ids(shell, id);
    let key = WalkSessionKey {
        session_id: sid.as_deref(),
        daemon_session_id: did.as_deref(),
        cwd: &live.cwd,
    };
    let excluded = other_active_walk_sessions(shell, id);
    let Some(mut resumed) = parked_queue::load_resumable_walk(key, &excluded) else {
        live.parked_overlay
            .set(Some(ParkedOverlay::Notice("No walk to resume.".into())));
        return;
    };
    resumed.state.last_sent_cursor = None;
    if !resumed.same_session {
        resumed.state.from_paste = true;
    }
    if !resumed.state.has_unanswered() {
        resumed.state.expanded = true;
    }
    live.parked_overlay.set(None);
    live.paused_walk_badge.set(None);
    live.parked_walk.set(Some(resumed.state));
    persist_active_walk(shell, id, live);
}

pub(super) fn dismiss_paused_walk(shell: Shell, id: u64, live: &LiveAgent) {
    let (sid, did) = walk_session_ids(shell, id);
    let key = WalkSessionKey {
        session_id: sid.as_deref(),
        daemon_session_id: did.as_deref(),
        cwd: &live.cwd,
    };
    parked_queue::delete_session_walk(key);
    live.paused_walk_badge.set(None);
}

pub(super) fn latest_walk_source(live: &LiveAgent) -> Option<String> {
    live.entries.with_untracked(|entries| {
        entries
            .iter()
            .rev()
            .find_map(|e| match e.kind {
                EntryKind::Assistant { text, .. } => {
                    let t = text.get_untracked();
                    (!t.trim().is_empty()).then_some(t)
                }
                _ => None,
            })
            .or_else(|| {
                entries.iter().rev().find_map(|e| match e.kind {
                    EntryKind::User { text, .. } => {
                        let t = text.get_untracked();
                        (!t.trim().is_empty()).then_some(t)
                    }
                    _ => None,
                })
            })
    })
}

pub(super) fn open_parked_list(live: &LiveAgent) {
    let path = parked_queue::queue_file_for_cwd(&live.cwd);
    let items = parked_queue::read_items(&path);
    live.parked_count.set(items.len());
    if items.is_empty() {
        live.parked_overlay.set(Some(ParkedOverlay::Notice("Queue empty.".into())));
    } else {
        live.parked_overlay.set(Some(ParkedOverlay::List { items }));
    }
}

pub(super) fn toggle_parked_list(live: &LiveAgent) {
    let showing_list = live
        .parked_overlay
        .with_untracked(|o| matches!(o, Some(ParkedOverlay::List { .. })));
    if showing_list {
        live.parked_overlay.set(None);
    } else {
        open_parked_list(live);
    }
}

pub(super) fn remove_parked_item(live: &LiveAgent, index: usize) {
    let path = parked_queue::queue_file_for_cwd(&live.cwd);
    match parked_queue::remove_item_at(&path, index) {
        Ok(items) => {
            live.parked_count.set(items.len());
            if items.is_empty() {
                live.parked_overlay.set(None);
            } else {
                live.parked_overlay.set(Some(ParkedOverlay::List { items }));
            }
        }
        Err(err) => live.error.set(Some(err)),
    }
}

pub(super) fn confirm_clear_parked(live: &LiveAgent) {
    let path = parked_queue::queue_file_for_cwd(&live.cwd);
    match parked_queue::clear_file(&path) {
        Ok(()) => {
            live.parked_count.set(0);
            live.parked_overlay.set(Some(ParkedOverlay::Notice("Queue cleared.".into())));
        }
        Err(err) => live.error.set(Some(err)),
    }
}

pub(super) fn start_parked_plan(shell: Shell, id: u64, live: &LiveAgent) {
    pause_active_walk(shell, id, live);
    live.parked_overlay.set(None);
    if live.status.get_untracked() == AgentStatus::Exited {
        live.parked_overlay
            .set(Some(ParkedOverlay::Notice("Session exited — cannot plan queue.".into())));
        return;
    }
    let path = parked_queue::queue_file_for_cwd(&live.cwd);
    let items = parked_queue::read_items(&path);
    live.parked_count.set(items.len());
    if items.is_empty() {
        live.parked_overlay.set(Some(ParkedOverlay::Notice("Queue empty.".into())));
        return;
    }
    let plan_mode_id = live.modes.with_untracked(|m| {
        m.as_ref().and_then(|sm| {
            sm.available
                .iter()
                .find(|opt| opt.id.eq_ignore_ascii_case("plan") || opt.name.eq_ignore_ascii_case("plan"))
                .map(|opt| opt.id.clone())
        })
    });
    let in_plan_mode = if let Some(mode_id) = plan_mode_id {
        set_mode(live, &mode_id);
        true
    } else {
        false
    };
    let prompt = parked_queue::build_plan_prompt(&items, in_plan_mode);
    *live.pending_queue_clear.borrow_mut() = Some(path);
    let status = live.status.get_untracked();
    let direct_send = status == AgentStatus::Idle;
    live.submit_pulse.update(|(n, direct)| {
        *n = n.wrapping_add(1);
        *direct = direct_send;
    });
    if direct_send {
        if send_prompt_with_attachments(shell, id, &prompt, Vec::new()).is_err() {
            live.pending_queue_clear.borrow_mut().take();
        }
    } else {
        enqueue_prompt(live, prompt, Vec::new());
    }
}

pub(super) fn try_handle_parked_command(shell: Shell, id: u64, live: &LiveAgent, attachments: &[Attachment]) -> bool {
    if attachments.iter().any(Attachment::shows_in_strip) {
        return false;
    }
    let Some(plain) = composer_single_plain_text(live) else {
        return false;
    };
    let expanded = expand_link_tags(&plain, attachments);
    let in_walk = live.parked_walk.with_untracked(Option::is_some);
    let Some(cmd) = parked_queue::parse_command(&expanded, in_walk) else {
        return false;
    };
    clear_composer(live, true);
    if !attachments.is_empty() {
        live.attachments.set(Vec::new());
    }
    match cmd {
        QCommand::Walk { pasted } => {
            if pasted.is_none() && in_walk {
                live.parked_overlay.set(None);
                live.parked_walk.update(|w| {
                    if let Some(state) = w.as_mut() {
                        state.expanded = !state.expanded;
                    }
                });
                persist_active_walk(shell, id, live);
                return true;
            }
            let from_paste = pasted.is_some();
            let source = pasted.or_else(|| latest_walk_source(live));
            let items = source
                .as_deref()
                .map(parked_queue::split_walk_items)
                .unwrap_or_default();
            if items.is_empty() {
                open_parked_list(live);
            } else {
                live.parked_overlay.set(None);
                live.paused_walk_badge.set(None);
                live.parked_walk.set(Some(WalkState::new(items, from_paste)));
                persist_active_walk(shell, id, live);
            }
        }
        QCommand::List => {
            open_parked_list(live);
        }
        QCommand::Clear => {
            let path = parked_queue::queue_file_for_cwd(&live.cwd);
            let count = parked_queue::read_items(&path).len();
            live.parked_count.set(count);
            if count == 0 {
                live.parked_overlay.set(Some(ParkedOverlay::Notice("Queue empty.".into())));
            } else {
                live.parked_overlay.set(Some(ParkedOverlay::ConfirmClear { count }));
            }
        }
        QCommand::Resume => {
            resume_parked_walk(shell, id, live);
        }
        QCommand::Plan => {
            start_parked_plan(shell, id, live);
        }
        QCommand::Add(desc) => {
            let walk_item = live
                .parked_walk
                .with_untracked(|w| w.as_ref().and_then(|s| s.current().map(|i| i.raw.clone())));
            let ctx = parked_queue::harvest_walk_context(&desc, walk_item.as_deref());
            let path = parked_queue::queue_file_for_cwd(&live.cwd);
            if let Err(err) = parked_queue::append_item(&path, &desc, ctx.as_deref()) {
                live.error.set(Some(err));
                return true;
            }
            live.parked_count.set(parked_queue::read_items(&path).len());
            if in_walk {
                let mut done_count = None;
                live.parked_walk.update(|w| {
                    if let Some(state) = w.as_mut() {
                        done_count = state.record_and_advance(WalkAnswer::Queued(desc.clone()));
                    }
                });
                if let Some(n) = done_count {
                    pause_active_walk(shell, id, live);
                    live.parked_overlay
                        .set(Some(ParkedOverlay::Notice(format!("Done — {n} queued."))));
                } else {
                    persist_active_walk(shell, id, live);
                    live.parked_overlay.set(None);
                }
            } else {
                live.parked_overlay
                    .set(Some(ParkedOverlay::Notice(format!("Queued: {desc}"))));
            }
        }
        QCommand::WalkQueueCurrent => {
            let walk_item = live
                .parked_walk
                .with_untracked(|w| w.as_ref().and_then(|s| s.current().map(|i| i.raw.clone())));
            let Some((desc, ctx)) = walk_item.as_deref().and_then(parked_queue::walk_item_to_entry) else {
                return true;
            };
            let path = parked_queue::queue_file_for_cwd(&live.cwd);
            if let Err(err) = parked_queue::append_item(&path, &desc, ctx.as_deref()) {
                live.error.set(Some(err));
                return true;
            }
            live.parked_count.set(parked_queue::read_items(&path).len());
            let mut done_count = None;
            live.parked_walk.update(|w| {
                if let Some(state) = w.as_mut() {
                    done_count = state.record_and_advance(WalkAnswer::Queued(desc.clone()));
                }
            });
            if let Some(n) = done_count {
                pause_active_walk(shell, id, live);
                live.parked_overlay
                    .set(Some(ParkedOverlay::Notice(format!("Done — {n} queued."))));
            } else {
                persist_active_walk(shell, id, live);
                live.parked_overlay.set(None);
            }
        }
        QCommand::WalkSkip => {
            let mut done_count = None;
            live.parked_walk.update(|w| {
                if let Some(state) = w.as_mut() {
                    done_count = state.record_and_advance(WalkAnswer::Skipped);
                }
            });
            if let Some(n) = done_count {
                pause_active_walk(shell, id, live);
                live.parked_overlay
                    .set(Some(ParkedOverlay::Notice(format!("Done — {n} queued."))));
            } else {
                persist_active_walk(shell, id, live);
                live.parked_overlay.set(None);
            }
        }
        QCommand::WalkEnd => {
            pause_active_walk(shell, id, live);
            live.parked_overlay.set(None);
        }
    }
    true
}


/// Compact stack of 1-line cards above the composer showing queued prompts while
/// a turn (or startup) is running, matching the composer's width, radius, and
/// background. Each row is selectable with Up/Down (Enter pulls it into the
/// composer to edit; Left/Right cycles Edit / Steer / Force / Send / Cancel).
pub(super) fn queued_prompt_bar(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let queued = live.queued_prompts;
    let prompt_nav = live.prompt_nav;
    let status = live.status;
    let supports_steering = live.supports_steering;

    when(
        move || !queued.with(Vec::is_empty),
        move || {
            let live_row = live.clone();
            view().w_full().gap(px(6.0)).child(each(
                move || queued.get(),
                |item| item.id,
                move |item_sig, idx_sig| {
                    let initial = item_sig.get_untracked();
                    let item_id = initial.id;
                    let animate = should_animate_prompt(
                        Some(initial.queued_at_ms),
                        nsh_core::time::unix_ms(),
                        reduce_motion(),
                    );
                    let live_edit = live_row.clone();
                    let live_edit_btn = live_row.clone();
                    let live_send = live_row.clone();
                    let live_steer = live_row.clone();
                    let live_force = live_row.clone();
                    let live_remove = live_row.clone();
                    let selected = move || {
                        selected_queue_action(prompt_nav.get(), item_id, status.get(), supports_steering.get())
                    };
                    let row_selected = move || selected().is_some();

                    let card = view()
                        .relative()
                        .w_full()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .rounded(px(RADIUS))
                        .px_3()
                        .py(px(8.0))
                        .bg(rgba(0x00000059))
                        .border_1()
                        .border_color(move || {
                            if row_selected() {
                                Hsla::from(rgb(theme::current().vars.accent)).opacity(0.75)
                            } else {
                                rgba(0x00000000).into()
                            }
                        })
                        .overflow_hidden()
                        .child(
                            view()
                                .absolute()
                                .inset_0()
                                .rounded(px(RADIUS))
                                .bg(move || {
                                    if selected() == Some(QueueAction::Edit) {
                                        Hsla::from(rgb(theme::current().vars.accent)).opacity(0.11)
                                    } else {
                                        rgba(0x00000000).into()
                                    }
                                })
                                .pointer_events(PointerEvents::None),
                        )
                        .child(
                            view()
                                .flex_1()
                                .min_w(px(0.0))
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .cursor_pointer()
                                .on_press(move || {
                                    let was_selected = matches!(
                                        prompt_nav.get_untracked(),
                                        Some(PromptNav::Queued { queued_id, .. }) if queued_id == item_id
                                    );
                                    prompt_nav.set(None);
                                    pull_queued_prompt_to_draft(&live_edit, item_id, was_selected);
                                })
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .flex_shrink_0()
                                        .rounded_full()
                                        .px_2()
                                        .py(px(2.0))
                                        .bg(rgba(0xffffff24))
                                        .child(
                                            text("↳")
                                                .flex_shrink_0()
                                                .text_size(px(10.0))
                                                .text_color(move || Hsla::from(rgb(theme::current().vars.accent))),
                                        )
                                        .child(
                                            text(move || {
                                                let count = queued.with(Vec::len);
                                                if count <= 1 {
                                                    SharedString::from("Queued")
                                                } else {
                                                    let pos = idx_sig.get() + 1;
                                                    SharedString::from(format!("Queued · {pos}/{count}"))
                                                }
                                            })
                                            .number_of_lines(1)
                                            .text_size(px(10.0))
                                            .font_weight(FontWeight::MEDIUM)
                                            .tabular_nums()
                                            .text_color(muted()),
                                        ),
                                )
                                .child(
                                    text(move || {
                                        let item = item_sig.get();
                                        SharedString::from(queued_prompt_preview(&item.text, &item.attachments))
                                    })
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .number_of_lines(1)
                                    .font_family(terminals::font_family())
                                    .text_size(move || px(shell.font_size_tracked()))
                                    .text_color(rgb(FG)),
                                ),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_1()
                                .flex_shrink_0()
                                .child(when(row_selected, move || {
                                    let live_edit_btn = live_edit_btn.clone();
                                    let is_sel = move || selected() == Some(QueueAction::Edit);
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_1()
                                        .h(px(22.0))
                                        .px_2()
                                        .rounded_full()
                                        .bg(move || {
                                            if is_sel() {
                                                Hsla::from(rgb(theme::current().vars.accent))
                                            } else {
                                                rgba(0xffffff14).into()
                                            }
                                        })
                                        .hover(move |s| {
                                            if is_sel() {
                                                s.bg(Hsla::from(rgb(theme::current().vars.accent)))
                                            } else {
                                                s.bg(rgba(0xffffff24))
                                            }
                                        })
                                        .cursor_pointer()
                                        .on_press(move || {
                                            prompt_nav.set(None);
                                            pull_queued_prompt_to_draft(&live_edit_btn, item_id, true);
                                        })
                                        .child(
                                            text("↵ Edit")
                                                .number_of_lines(1)
                                                .text_size(px(10.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(move || {
                                                    if is_sel() {
                                                        Hsla::from(rgb(theme::current().xterm.background))
                                                    } else {
                                                        Hsla::from(rgb(FG))
                                                    }
                                                }),
                                        )
                                }))
                                .child(when(
                                    move || status.get() == AgentStatus::Idle,
                                    move || {
                                        let live_send = live_send.clone();
                                        let is_sel = move || selected() == Some(QueueAction::Send);
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .justify_center()
                                            .gap_1()
                                            .h(px(22.0))
                                            .px(move || if row_selected() { px(8.0) } else { px(0.0) })
                                            .min_w(px(22.0))
                                            .rounded_full()
                                            .bg(move || {
                                                if is_sel() {
                                                    Hsla::from(rgb(theme::current().vars.accent))
                                                } else {
                                                    Hsla::from(rgb(FG))
                                                }
                                            })
                                            .cursor_pointer()
                                            .on_press(move || {
                                                prompt_nav.set(None);
                                                dispatch_queued_prompt(shell, id, &live_send, Some(item_id));
                                            })
                                            .child(
                                                text(move || {
                                                    if row_selected() {
                                                        SharedString::from("↑ Send")
                                                    } else {
                                                        SharedString::from("↑")
                                                    }
                                                })
                                                .number_of_lines(1)
                                                .text_size(move || if row_selected() { px(10.0) } else { px(12.0) })
                                                .font_weight(FontWeight::BOLD)
                                                .text_color(move || rgb(theme::current().xterm.background)),
                                            )
                                    },
                                ))
                                .child(when(
                                    move || status.get() == AgentStatus::Running && supports_steering.get(),
                                    move || {
                                        let live_steer = live_steer.clone();
                                        let is_sel = move || selected() == Some(QueueAction::Steer);
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .h(px(22.0))
                                            .px_2()
                                            .rounded_full()
                                            .bg(move || {
                                                if is_sel() {
                                                    Hsla::from(rgb(theme::current().vars.accent))
                                                } else {
                                                    Hsla::from(rgb(theme::current().vars.accent)).opacity(0.20)
                                                }
                                            })
                                            .hover(move |s| {
                                                if is_sel() {
                                                    s.bg(Hsla::from(rgb(theme::current().vars.accent)))
                                                } else {
                                                    s.bg(Hsla::from(rgb(theme::current().vars.accent)).opacity(0.34))
                                                }
                                            })
                                            .cursor_pointer()
                                            .on_press(move || {
                                                prompt_nav.set(None);
                                                force_dispatch_queued(
                                                    shell,
                                                    id,
                                                    &live_steer,
                                                    item_id,
                                                    QueueForceMode::Steer,
                                                );
                                            })
                                            .child(
                                                text("↑")
                                                    .flex_shrink_0()
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(move || {
                                                        if is_sel() {
                                                            Hsla::from(rgb(theme::current().xterm.background))
                                                        } else {
                                                            Hsla::from(rgb(theme::current().vars.accent))
                                                        }
                                                    }),
                                            )
                                            .child(
                                                text("Steer")
                                                    .number_of_lines(1)
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(move || {
                                                        if is_sel() {
                                                            Hsla::from(rgb(theme::current().xterm.background))
                                                        } else {
                                                            Hsla::from(rgb(FG))
                                                        }
                                                    }),
                                            )
                                    },
                                ))
                                .child(when(
                                    move || matches!(status.get(), AgentStatus::Running | AgentStatus::Permission),
                                    move || {
                                        let live_force = live_force.clone();
                                        let is_sel = move || selected() == Some(QueueAction::Force);
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap_1()
                                            .h(px(22.0))
                                            .px_2()
                                            .rounded_full()
                                            .bg(move || {
                                                if is_sel() {
                                                    Hsla::from(rgb(FG))
                                                } else {
                                                    rgba(0xffffff1f).into()
                                                }
                                            })
                                            .hover(move |s| {
                                                if is_sel() {
                                                    s.bg(rgb(FG))
                                                } else {
                                                    s.bg(rgba(0xffffff33))
                                                }
                                            })
                                            .cursor_pointer()
                                            .on_press(move || {
                                                prompt_nav.set(None);
                                                force_dispatch_queued(
                                                    shell,
                                                    id,
                                                    &live_force,
                                                    item_id,
                                                    QueueForceMode::Interrupt,
                                                );
                                            })
                                            .child(
                                                text("↑")
                                                    .flex_shrink_0()
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::BOLD)
                                                    .text_color(move || {
                                                        if is_sel() {
                                                            Hsla::from(rgb(theme::current().xterm.background))
                                                        } else {
                                                            Hsla::from(rgb(FG))
                                                        }
                                                    }),
                                            )
                                            .child(
                                                text("Force")
                                                    .number_of_lines(1)
                                                    .text_size(px(10.0))
                                                    .font_weight(FontWeight::MEDIUM)
                                                    .text_color(move || {
                                                        if is_sel() {
                                                            Hsla::from(rgb(theme::current().xterm.background))
                                                        } else {
                                                            Hsla::from(rgb(FG))
                                                        }
                                                    }),
                                            )
                                    },
                                ))
                                .child({
                                    let is_sel = move || selected() == Some(QueueAction::Cancel);
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .justify_center()
                                        .gap_1()
                                        .h(px(22.0))
                                        .min_w(px(22.0))
                                        .px(move || if row_selected() { px(8.0) } else { px(0.0) })
                                        .rounded_full()
                                        .bg(move || {
                                            if is_sel() {
                                                error_tone()
                                            } else if row_selected() {
                                                rgba(0xffffff14).into()
                                            } else {
                                                rgba(0x00000000).into()
                                            }
                                        })
                                        .cursor_pointer()
                                        .hover(move |s| {
                                            if is_sel() {
                                                s.bg(error_tone())
                                            } else {
                                                s.bg(rgba(0xffffff1f))
                                            }
                                        })
                                        .on_press(move || {
                                            remove_queued_prompt(&live_remove, item_id);
                                        })
                                        .child(
                                            text(move || {
                                                if row_selected() {
                                                    SharedString::from("× Cancel")
                                                } else {
                                                    SharedString::from("×")
                                                }
                                            })
                                            .number_of_lines(1)
                                            .text_size(move || if row_selected() { px(10.0) } else { px(13.0) })
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(move || {
                                                if is_sel() {
                                                    Hsla::from(rgb(FG))
                                                } else {
                                                    muted().into()
                                                }
                                            }),
                                        )
                                }),
                        );

                    if animate {
                        let progress = animated_value(0.0);
                        let offset_y = progress.interpolate(&[0.0, 1.0], &[QUEUE_ENTER_OFFSET_Y, 0.0]);
                        let scale = progress.interpolate(&[0.0, 1.0], &[0.98, 1.0]);
                        let _ = progress.timing(1.0, QUEUE_ENTER_MS, Easing::Bezier(0.16, 1.0, 0.3, 1.0));
                        cleanup(move || progress.stop());
                        card.bind_opacity(&progress)
                            .bind_translate_y(&offset_y)
                            .bind_scale(&scale)
                    } else {
                        card
                    }
                },
            ))
        },
    )
}


pub(super) fn walk_action_badge(action: WalkDraftAction) -> View {
    let (label, tone) = match action {
        WalkDraftAction::Enqueue { has_note: true } => ("enqueue note", rgb(theme::current().vars.info)),
        WalkDraftAction::Enqueue { has_note: false } => ("enqueue as-is", rgb(theme::current().vars.info)),
        WalkDraftAction::Skip { is_next: true } => ("next", warning()),
        WalkDraftAction::Skip { is_next: false } => ("skip", warning()),
        WalkDraftAction::Plan => ("plan queue", success()),
        WalkDraftAction::End => ("end walk", muted()),
    };
    view()
        .flex_shrink_0()
        .rounded_full()
        .px_2()
        .py(px(2.0))
        .bg(Rgba { a: 0.18, ..tone })
        .border_1()
        .border_color(Rgba { a: 0.42, ..tone })
        .child(
            text(label)
                .text_size(px(10.0))
                .font_weight(FontWeight::MEDIUM)
                .text_color(tone),
        )
}

pub(super) fn walk_action_button(action: WalkDraftAction, on_submit: Rc<dyn Fn()>) -> View {
    match action {
        WalkDraftAction::End => view()
            .flex_shrink_0()
            .h(px(32.0))
            .px_3()
            .items_center()
            .justify_center()
            .rounded_full()
            .bg(rgba(0xffffff26))
            .border_1()
            .border_color(rgba(0xffffff3d))
            .cursor_pointer()
            .on_press(move || on_submit())
            .child(
                text("End walk")
                    .text_size(px(12.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(FG)),
            ),
        _ => {
            let (label, tone) = match action {
                WalkDraftAction::Enqueue { .. } => ("+ Enqueue", rgb(theme::current().vars.info)),
                WalkDraftAction::Skip { is_next: true } => ("Next →", warning()),
                WalkDraftAction::Skip { is_next: false } => ("Skip →", warning()),
                WalkDraftAction::Plan => ("Plan →", success()),
                WalkDraftAction::End => unreachable!(),
            };
            view()
                .flex_shrink_0()
                .h(px(32.0))
                .px_3()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(tone)
                .cursor_pointer()
                .on_press(move || on_submit())
                .child(
                    text(label)
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(move || rgb(theme::current().xterm.background)),
                )
        }
    }
}

pub(super) fn session_summary_row(
    session: &SessionSummary,
    now_ms: u64,
    cursor_highlight: Option<(Signal<usize>, usize)>,
    on_pick: impl Fn() + 'static,
) -> View {
    let title = session.title.clone().unwrap_or_else(|| {
        format!(
            "Untitled · {}",
            session.session_id.get(..8).unwrap_or(&session.session_id)
        )
    });
    let meta = format_session_meta(session, now_ms);
    let mut title_el = text(title).flex_1().min_w(px(0.0)).number_of_lines(1).text_size(px(12.5));
    let mut row = view()
        .w_full()
        .px(px(8.0))
        .py(px(6.0))
        .rounded(px(7.0))
        .gap(px(2.0))
        .cursor_pointer()
        .on_press(on_pick);
    if let Some((cursor, idx)) = cursor_highlight {
        title_el = title_el
            .font_weight(FontWeight::MEDIUM)
            .text_color(move || if cursor.get() == idx { rgb(FG) } else { muted() });
        row = row
            .bg(move || if cursor.get() == idx { rgba(0xffffff1a) } else { rgba(0x00000000) })
            .on_mouse_enter(move |_: &_| cursor.set(idx));
    } else {
        title_el = title_el.text_color(rgb(FG));
        row = row.hover(|s| s.bg(rgba(0xffffff12)));
    }
    row = row.child(
        view()
            .w_full()
            .flex_row()
            .items_baseline()
            .gap_2()
            .child(title_el)
            .child(
                text(meta)
                    .flex_shrink_0()
                    .font_family(terminals::font_family())
                    .text_size(px(10.5))
                    .text_color(faint()),
            ),
    );
    if let Some(ref p) = session.last_prompt {
        row = row.child(
            text(p.clone())
                .w_full()
                .number_of_lines(1)
                .text_size(px(11.0))
                .text_color(faint()),
        );
    }
    row
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum McpReconnectState {
    Reconnecting,
    Reconnected,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum McpPrimaryAction {
    Authenticate,
    CancelAuth,
    LiveReconnect,
    ReloadSession,
    Enable,
}

impl McpPrimaryAction {
    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Authenticate => "Authenticate",
            Self::CancelAuth => "Cancel auth",
            Self::LiveReconnect => "Reconnect",
            Self::ReloadSession => "Reload session",
            Self::Enable => "Enable",
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct McpOverlayItem {
    pub name: String,
    pub transport: &'static str,
    pub summary: String,
    pub builtin: bool,
    pub enabled: bool,
    pub matches_harness: bool,
    pub harnesses: Vec<String>,
    pub is_spawned: bool,
    pub pending_reload: bool,
    pub auth_status: crate::mcp::oauth::McpAuthStatus,
    pub entry: Option<crate::mcp::config::ConfiguredMcpServer>,
}

pub(super) fn build_mcp_overlay_items(
    configured: Vec<crate::mcp::config::ConfiguredMcpServer>,
    spawned: &[crate::acp::McpServerConfig],
    disk: &[crate::acp::McpServerConfig],
    harness: &str,
) -> Vec<McpOverlayItem> {
    let target_harness = crate::acp::harness_key(harness);
    let mut items = Vec::with_capacity(configured.len() + 1);
    items.push(McpOverlayItem {
        name: "rivet".into(),
        transport: "http",
        summary: "Built-in Rivet workspace, terminal & editor tools".into(),
        builtin: true,
        enabled: true,
        matches_harness: true,
        harnesses: Vec::new(),
        is_spawned: spawned.iter().any(|s| s.name() == "rivet"),
        pending_reload: false,
        auth_status: crate::mcp::oauth::McpAuthStatus::NotRequired,
        entry: None,
    });
    for entry in configured {
        let auth_status = crate::mcp::oauth::status_for(&entry);
        let matches_harness =
            entry.harnesses.is_empty() || entry.harnesses.iter().any(|h| h == &target_harness);
        let spawned_cfg = spawned.iter().find(|s| s.name() == entry.name);
        let disk_cfg = disk.iter().find(|s| s.name() == entry.name);
        let is_spawned = spawned_cfg.is_some();
        let pending_reload = spawned_cfg != disk_cfg;
        items.push(McpOverlayItem {
            name: entry.name.clone(),
            transport: entry.config.transport_label(),
            summary: entry.config.summary(),
            builtin: false,
            enabled: entry.enabled,
            matches_harness,
            harnesses: entry.harnesses.clone(),
            is_spawned,
            pending_reload,
            auth_status,
            entry: Some(entry),
        });
    }
    items
}

pub(super) fn filter_mcp_items<'a>(items: &'a [McpOverlayItem], query: &str) -> Vec<&'a McpOverlayItem> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return items.iter().collect();
    }
    items
        .iter()
        .filter(|item| {
            let auth_tag = match &item.auth_status {
                crate::mcp::oauth::McpAuthStatus::NotRequired => "",
                crate::mcp::oauth::McpAuthStatus::NeedsAuth => "needs auth",
                crate::mcp::oauth::McpAuthStatus::Authenticating => "authenticating",
                crate::mcp::oauth::McpAuthStatus::Authenticated => "authenticated",
                crate::mcp::oauth::McpAuthStatus::Expired => "auth expired",
                crate::mcp::oauth::McpAuthStatus::Failed(_) => "auth failed",
            };
            item.name.to_ascii_lowercase().contains(&q)
                || item.transport.to_ascii_lowercase().contains(&q)
                || item.summary.to_ascii_lowercase().contains(&q)
                || auth_tag.contains(&q)
                || (item.builtin && "built-in".contains(&q))
                || (!item.enabled && "disabled".contains(&q))
                || (item.pending_reload && "pending reload".contains(&q))
        })
        .collect()
}

pub(super) fn primary_mcp_action(item: &McpOverlayItem, supports_live_reconnect: bool) -> McpPrimaryAction {
    if !item.builtin && !item.enabled {
        return McpPrimaryAction::Enable;
    }
    match &item.auth_status {
        crate::mcp::oauth::McpAuthStatus::NeedsAuth
        | crate::mcp::oauth::McpAuthStatus::Expired
        | crate::mcp::oauth::McpAuthStatus::Failed(_) => McpPrimaryAction::Authenticate,
        crate::mcp::oauth::McpAuthStatus::Authenticating => McpPrimaryAction::CancelAuth,
        crate::mcp::oauth::McpAuthStatus::NotRequired | crate::mcp::oauth::McpAuthStatus::Authenticated => {
            if item.is_spawned && supports_live_reconnect && !item.pending_reload {
                McpPrimaryAction::LiveReconnect
            } else {
                McpPrimaryAction::ReloadSession
            }
        }
    }
}

fn trigger_live_mcp_reconnect(
    view_owner: Owner,
    live: &LiveAgent,
    server_name: String,
    reconnect_states: Signal<HashMap<String, McpReconnectState>>,
) {
    let Some(client) = live.client() else {
        reconnect_states.update(|m| {
            m.insert(server_name, McpReconnectState::Failed("Session is not running".into()));
        });
        return;
    };
    let already_running = reconnect_states.with_untracked(|m| {
        matches!(m.get(&server_name), Some(McpReconnectState::Reconnecting))
    });
    if already_running {
        return;
    }
    reconnect_states.update(|m| {
        m.insert(server_name.clone(), McpReconnectState::Reconnecting);
    });
    let name_task = server_name.clone();
    view_owner.run(|| {
        spawn(async move {
            let res = git::off_thread(move || client.reconnect_mcp(&name_task)).await;
            reconnect_states.update(|m| match res {
                Ok(()) => {
                    m.insert(server_name, McpReconnectState::Reconnected);
                }
                Err(err) => {
                    m.insert(server_name, McpReconnectState::Failed(err));
                }
            });
        });
    });
}

fn run_mcp_primary_action(
    shell: Shell,
    id: u64,
    view_owner: Owner,
    live: &LiveAgent,
    item: &McpOverlayItem,
    supports_live_reconnect: bool,
    reconnect_states: Signal<HashMap<String, McpReconnectState>>,
) {
    match primary_mcp_action(item, supports_live_reconnect) {
        McpPrimaryAction::Enable => {
            let _ = crate::mcp::config::set_enabled(&item.name, true);
        }
        McpPrimaryAction::Authenticate => {
            if let Some(entry) = item.entry.clone() {
                crate::mcp::oauth::start_auth(entry);
            }
        }
        McpPrimaryAction::CancelAuth => {
            crate::mcp::oauth::cancel_auth(&item.name);
        }
        McpPrimaryAction::LiveReconnect => {
            trigger_live_mcp_reconnect(view_owner, live, item.name.clone(), reconnect_states);
        }
        McpPrimaryAction::ReloadSession => {
            reload_session(shell, id, live, None);
        }
    }
}

/// Floating dark composer box + semantic block cards + inline attachments
/// + circular send/stop button + Bolt block caret matching `src/hub/palette/`.
pub(super) fn parked_queue_header(
    shell: Shell,
    id: u64,
    live: LiveAgent,
    walk_action: Memo<Option<WalkDraftAction>>,
) -> impl IntoElement {
    let walk_sig = live.parked_walk;
    let overlay_sig = live.parked_overlay;
    let cwd = live.cwd.clone();
    let hub_ctx = use_context::<crate::hub::Hub>();
    dynamic(move || {
        if let Some(overlay) = overlay_sig.get() {
            let el: AnyElement = match overlay {
                ParkedOverlay::Notice(msg) => view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .px(px(10.0))
                    .pt(px(6.0))
                    .pb(px(2.0))
                    .cursor_pointer()
                    .on_press(move || overlay_sig.set(None))
                    .child(
                        text(msg)
                            .flex_1()
                            .min_w(px(0.0))
                            .text_size(px(12.0))
                            .line_height(px(17.0))
                            .text_color(muted()),
                    )
                    .into_element(),
                ParkedOverlay::ConfirmClear { count } => {
                    let live_clear = live.clone();
                    let noun = if count == 1 { "item" } else { "items" };
                    view()
                        .w_full()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .gap_3()
                        .px(px(10.0))
                        .pt(px(6.0))
                        .pb(px(4.0))
                        .child(
                            text(format!("Clear {count} queued {noun}?"))
                                .flex_1()
                                .min_w(px(0.0))
                                .text_size(px(12.5))
                                .line_height(px(18.0))
                                .text_color(rgb(FG)),
                        )
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_3()
                                .flex_shrink_0()
                                .child(
                                    view()
                                        .cursor_pointer()
                                        .on_press(move || confirm_clear_parked(&live_clear))
                                        .child(
                                            text("clear")
                                                .text_size(px(12.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(error_tone()),
                                        ),
                                )
                                .child(
                                    view()
                                        .cursor_pointer()
                                        .on_press(move || overlay_sig.set(None))
                                        .child(text("cancel").text_size(px(12.0)).text_color(muted())),
                                ),
                        )
                        .into_element()
                }
                ParkedOverlay::List { items } => {
                    let live_plan = live.clone();
                    let live_resume = live.clone();
                    let can_resume_walk =
                        walk_sig.with(Option::is_none) && live.paused_walk_badge.with(Option::is_some);
                    let count = items.len();
                    let mut list = view().w_full().px(px(10.0)).pt(px(6.0)).pb(px(4.0)).gap(px(8.0));
                    let mut actions = view()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .flex_shrink_0();
                    if can_resume_walk {
                        actions = actions.child(
                            view()
                                .cursor_pointer()
                                .on_press(move || resume_parked_walk(shell, id, &live_resume))
                                .child(
                                    text("resume")
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(muted()),
                                ),
                        );
                    }
                    actions = actions
                        .child(
                            view()
                                .cursor_pointer()
                                .on_press(move || start_parked_plan(shell, id, &live_plan))
                                .child(
                                    text("plan")
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(muted()),
                                ),
                        )
                        .child(
                            view()
                                .cursor_pointer()
                                .on_press(move || {
                                    overlay_sig.set(Some(ParkedOverlay::ConfirmClear { count }))
                                })
                                .child(text("clear").text_size(px(11.5)).text_color(faint())),
                        )
                        .child(
                            view()
                                .cursor_pointer()
                                .on_press(move || overlay_sig.set(None))
                                .child(text("×").text_size(px(13.0)).text_color(faint())),
                        );
                    list = list.child(
                        view()
                            .w_full()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                text(format!("{count} queued"))
                                    .text_size(px(11.5))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(faint()),
                            )
                            .child(actions),
                    );
                    for (idx, item) in items.into_iter().enumerate() {
                        let live_rm = live.clone();
                        let mut item_col = view().w_full().gap(px(2.0)).child(
                            view()
                                .w_full()
                                .flex_row()
                                .items_baseline()
                                .gap_2()
                                .child(
                                    text(format!("{}.", idx + 1))
                                        .w(px(20.0))
                                        .flex_shrink_0()
                                        .text_size(px(11.5))
                                        .text_color(faint()),
                                )
                                .child(
                                    text(item.description.clone())
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .text_size(px(12.5))
                                        .line_height(px(18.0))
                                        .text_color(rgb(FG)),
                                )
                                .child(
                                    view()
                                        .flex_shrink_0()
                                        .px_1()
                                        .cursor_pointer()
                                        .on_press(move || remove_parked_item(&live_rm, idx))
                                        .child(text("×").text_size(px(12.0)).text_color(faint())),
                                ),
                        );
                        if let Some(ctx) = item.display_context() {
                            let target = item
                                .context_ref
                                .as_deref()
                                .and_then(|r| parse_file_target(r, &cwd));
                            if let Some((path, line, col)) = target {
                                let cwd_open = cwd.clone();
                                item_col = item_col.child(
                                    view()
                                        .w_full()
                                        .pl(px(28.0))
                                        .cursor_pointer()
                                        .on_press(move || open_file_in_rivet(shell, &cwd_open, &path, line, col))
                                        .child(
                                            text(ctx)
                                                .text_size(px(11.5))
                                                .line_height(px(16.0))
                                                .text_color(muted()),
                                        ),
                                );
                            } else {
                                item_col = item_col.child(
                                    view().w_full().pl(px(28.0)).child(
                                        text(ctx)
                                            .text_size(px(11.5))
                                            .line_height(px(16.0))
                                            .text_color(muted()),
                                    ),
                                );
                            }
                        }
                        list = list.child(item_col);
                    }
                    scroll().w_full().max_h(px(260.0)).child(list).into_element()
                }
                ParkedOverlay::Sessions { items, next_cursor, loading_more } => {
                    let filter_q = signal(String::new());
                    let cursor = signal(0_usize);
                    let iref = element_ref();
                    let cwd_focus = cwd.clone();
                    spawn(async move {
                        next_frame().await;
                        let active_here = shell.directory() == cwd_focus
                            && shell.shown(&cwd_focus) == Some(id)
                            && !shell.panes_overlay.get_untracked()
                            && !hub_ctx.is_some_and(|h| h.palette_focused.get_untracked());
                        if active_here {
                            iref.focus();
                        }
                    });

                    let items_for_keys = items.clone();
                    let cwd_keys = cwd.clone();
                    let live_enter = live.clone();
                    effect(move || {
                        let active_here = shell.directory() == cwd_keys
                            && shell.shown(&cwd_keys) == Some(id)
                            && !shell.panes_overlay.get()
                            && !hub_ctx.is_some_and(|h| h.palette_focused.get());
                        if !active_here {
                            return;
                        }
                        let items_down = items_for_keys.clone();
                        on_key_with("down", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
                            let q = filter_q.get_untracked();
                            let n = filter_sessions(&items_down, &q).len();
                            if n > 0 {
                                cursor.update(|c| *c = (*c + 1) % n);
                            }
                        });
                        let items_up = items_for_keys.clone();
                        on_key_with("up", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
                            let q = filter_q.get_untracked();
                            let n = filter_sessions(&items_up, &q).len();
                            if n > 0 {
                                cursor.update(|c| *c = (*c + n - 1) % n);
                            }
                        });
                        on_key_with("escape", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                            overlay_sig.set(None);
                        });
                    });

                    let items_submit = items.clone();
                    let items_list = items.clone();
                    let live_list = live.clone();
                    let live_more = live.clone();
                    let next_cur_btn = next_cursor.clone();

                    view()
                        .w_full()
                        .px(px(10.0))
                        .pt(px(8.0))
                        .pb(px(6.0))
                        .gap(px(6.0))
                        .child(
                            view()
                                .w_full()
                                .flex_row()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    text("Resume a session")
                                        .text_size(px(11.5))
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(faint()),
                                )
                                .child(
                                    view()
                                        .flex_shrink_0()
                                        .cursor_pointer()
                                        .on_press(move || overlay_sig.set(None))
                                        .child(text("×").text_size(px(13.0)).text_color(faint())),
                                ),
                        )
                        .child(
                            view()
                                .w_full()
                                .rounded(px(7.0))
                                .bg(rgba(0x00000038))
                                .border_1()
                                .border_color(rgba(0xffffff14))
                                .px(px(8.0))
                                .py(px(5.0))
                                .child(
                                    nsh_base::input()
                                        .element_ref(&iref)
                                        .w_full()
                                        .value(move || filter_q.get())
                                        .placeholder("Filter sessions…")
                                        .font_family(terminals::font_family())
                                        .text_size(px(11.5))
                                        .text_color(rgb(FG))
                                        .on_change(move |next: &str| {
                                            filter_q.set(next.to_owned());
                                            cursor.set(0);
                                        })
                                        .on_submit(move |_: &str| {
                                            let q = filter_q.get_untracked();
                                            let filtered = filter_sessions(&items_submit, &q);
                                            if let Some(pick) = filtered.get(cursor.get_untracked().min(filtered.len().saturating_sub(1))) {
                                                let sid = pick.session_id.clone();
                                                reload_session(shell, id, &live_enter, Some(sid));
                                            }
                                        })
                                        .on_key_press(move |key: &str| {
                                            if key == "Escape" {
                                                overlay_sig.set(None);
                                            }
                                        }),
                                ),
                        )
                        .child(
                            scroll().w_full().max_h(px(260.0)).child(dynamic(move || {
                                let now = nsh_core::time::unix_ms() as u64;
                                let q = filter_q.get();
                                let filtered = filter_sessions(&items_list, &q);
                                let mut col = view().w_full().gap(px(2.0));
                                if filtered.is_empty() {
                                    col = col.child(
                                        text("No matching sessions")
                                            .px(px(6.0))
                                            .py(px(6.0))
                                            .text_size(px(11.5))
                                            .text_color(faint()),
                                    );
                                    return col;
                                }
                                for (idx, session) in filtered.into_iter().enumerate() {
                                    let live_pick = live_list.clone();
                                    let sid = session.session_id.clone();
                                    col = col.child(session_summary_row(
                                        session,
                                        now,
                                        Some((cursor, idx)),
                                        move || reload_session(shell, id, &live_pick, Some(sid.clone())),
                                    ));
                                }
                                col
                            })),
                        )
                        .child(when(
                            move || next_cur_btn.is_some(),
                            move || {
                                let cur = next_cursor.clone().unwrap_or_default();
                                let live_btn = live_more.clone();
                                view()
                                    .w_full()
                                    .items_center()
                                    .pt(px(2.0))
                                    .child(
                                        view()
                                            .px(px(10.0))
                                            .py(px(4.0))
                                            .rounded(px(6.0))
                                            .bg(rgba(0xffffff0f))
                                            .hover(|s| s.bg(rgba(0xffffff1c)))
                                            .cursor_pointer()
                                            .on_press(move || {
                                                if !loading_more && !cur.is_empty() {
                                                    load_more_sessions(shell, id, &live_btn, cur.clone());
                                                }
                                            })
                                            .child(
                                                text(if loading_more { "Loading more…" } else { "Load more…" })
                                                    .text_size(px(10.5))
                                                    .text_color(muted()),
                                            ),
                                    )
                            },
                        ))
                        .into_element()
                }
                ParkedOverlay::Mcp => {
                    let filter_q = signal(String::new());
                    let cursor = signal(0_usize);
                    let reconnect_states: Signal<HashMap<String, McpReconnectState>> = signal(HashMap::new());
                    let add_open = signal(false);
                    let add_name = signal(String::new());
                    let add_target = signal(String::new());
                    let add_oauth = signal(false);
                    let add_sse = signal(false);
                    let add_err: Signal<Option<String>> = signal(None);
                    let add_name_ref = element_ref();
                    let view_owner = Owner::current();
                    let iref = element_ref();
                    let cwd_focus = cwd.clone();
                    spawn(async move {
                        next_frame().await;
                        let active_here = shell.directory() == cwd_focus
                            && shell.shown(&cwd_focus) == Some(id)
                            && !shell.panes_overlay.get_untracked()
                            && !hub_ctx.is_some_and(|h| h.palette_focused.get_untracked());
                        if active_here {
                            iref.focus();
                        }
                    });

                    let spawned_sig = live.spawned_mcp_servers;
                    let harness_mcp = live.harness.clone();
                    let status_sig = live.status;
                    let supports_live_sig = signal(false);
                    {
                        let live_caps = live.clone();
                        effect(move || {
                            let status_now = status_sig.get();
                            if status_now == AgentStatus::Exited {
                                supports_live_sig.set(false);
                                return;
                            }
                            let Some(client) = live_caps.client() else {
                                supports_live_sig.set(false);
                                return;
                            };
                            if !client.is_daemon() {
                                supports_live_sig.set(client.capabilities().mcp_reconnect);
                                return;
                            }
                            view_owner.run(|| {
                                spawn(async move {
                                    let supported =
                                        git::off_thread(move || client.capabilities().mcp_reconnect).await;
                                    supports_live_sig.set(supported);
                                });
                            });
                        });
                    }

                    let load_items_untracked = {
                        let harness_u = harness_mcp.clone();
                        move || {
                            let spawned = spawned_sig.get_untracked();
                            let disk = mcp_servers_for_tab(id, &harness_u);
                            let configured = configured_mcp_servers();
                            build_mcp_overlay_items(configured, &spawned, &disk, &harness_u)
                        }
                    };

                    let cwd_keys = cwd.clone();
                    let load_down = load_items_untracked.clone();
                    let load_up = load_items_untracked.clone();
                    effect(move || {
                        let active_here = shell.directory() == cwd_keys
                            && shell.shown(&cwd_keys) == Some(id)
                            && !shell.panes_overlay.get()
                            && !hub_ctx.is_some_and(|h| h.palette_focused.get());
                        if !active_here {
                            return;
                        }
                        let load_d = load_down.clone();
                        on_key_with("down", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
                            if add_open.get_untracked() {
                                return;
                            }
                            let q = filter_q.get_untracked();
                            let items = load_d();
                            let n = filter_mcp_items(&items, &q).len();
                            if n > 0 {
                                cursor.update(|c| *c = (*c + 1) % n);
                            }
                        });
                        let load_u = load_up.clone();
                        on_key_with("up", KeyOptions { when: When::Always, repeat: true, ..Default::default() }, move |_| {
                            if add_open.get_untracked() {
                                return;
                            }
                            let q = filter_q.get_untracked();
                            let items = load_u();
                            let n = filter_mcp_items(&items, &q).len();
                            if n > 0 {
                                cursor.update(|c| *c = (*c + n - 1) % n);
                            }
                        });
                        on_key_with("escape", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                            if add_open.get_untracked() {
                                add_open.set(false);
                                add_err.set(None);
                            } else {
                                overlay_sig.set(None);
                            }
                        });
                    });

                    let live_header = live.clone();
                    let live_submit = live.clone();
                    let live_list = live.clone();
                    let harness_header = harness_mcp.clone();
                    let harness_list = harness_mcp.clone();
                    let harness_footer = harness_mcp.clone();
                    let open_cwd = cwd.clone();

                    view()
                        .w_full()
                        .px(px(10.0))
                        .pt(px(8.0))
                        .pb(px(6.0))
                        .gap(px(6.0))
                        .child(dynamic(move || {
                            let _rev = crate::mcp::config::tracked_rev();
                            let spawned = spawned_sig.get();
                            let disk = mcp_servers_for_tab(id, &harness_header);
                            let has_drift = crate::mcp::config::servers_differ(&spawned, &disk);
                            let live_reload = live_header.clone();
                            let open_dir = open_cwd.clone();
                            Some(
                                view()
                                    .w_full()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap_2()
                                    .child(
                                        text(format!("MCP servers ({} active)", spawned.len()))
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(faint()),
                                    )
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.0))
                                            .flex_shrink_0()
                                            .child(
                                                view()
                                                    .px(px(7.0))
                                                    .py(px(2.0))
                                                    .rounded(px(4.0))
                                                    .bg(move || {
                                                        if add_open.get() {
                                                            rgba(0xffffff24)
                                                        } else {
                                                            rgba(0xffffff12)
                                                        }
                                                    })
                                                    .hover(|s| s.bg(rgba(0xffffff2c)))
                                                    .cursor_pointer()
                                                    .on_press(move || {
                                                        let next = !add_open.get_untracked();
                                                        add_open.set(next);
                                                        add_err.set(None);
                                                        if next {
                                                            spawn(async move {
                                                                next_frame().await;
                                                                add_name_ref.focus();
                                                            });
                                                        }
                                                    })
                                                    .child(
                                                        text("+ Add")
                                                            .text_size(px(10.0))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(rgb(FG)),
                                                    ),
                                            )
                                            .child(
                                                view()
                                                    .px(px(7.0))
                                                    .py(px(2.0))
                                                    .rounded(px(4.0))
                                                    .bg(if has_drift { rgba(0xffffff22) } else { rgba(0xffffff10) })
                                                    .hover(|s| s.bg(rgba(0xffffff2c)))
                                                    .cursor_pointer()
                                                    .on_press(move || {
                                                        reload_session(shell, id, &live_reload, None);
                                                    })
                                                    .child(
                                                        text(if has_drift { "Reload to apply" } else { "Reload session" })
                                                            .text_size(px(10.0))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(if has_drift { rgb(FG) } else { muted() }),
                                                    ),
                                            )
                                            .child(
                                                text("Open mcp.json")
                                                    .text_size(px(10.5))
                                                    .text_color(move || Hsla::from(rgb(theme::current().vars.info)))
                                                    .cursor_pointer()
                                                    .on_press(move || {
                                                        overlay_sig.set(None);
                                                        if let Ok(path) = crate::mcp::config::ensure_file() {
                                                            shell.open_editable(
                                                                open_dir.clone(),
                                                                path.to_string_lossy().into_owned(),
                                                            );
                                                        }
                                                    }),
                                            )
                                            .child(
                                                view()
                                                    .flex_shrink_0()
                                                    .cursor_pointer()
                                                    .on_press(move || overlay_sig.set(None))
                                                    .child(text("×").text_size(px(13.0)).text_color(faint())),
                                            ),
                                    ),
                            )
                        }))
                        .child({
                            let live_add = live.clone();
                            let submit_add: Rc<dyn Fn()> = Rc::new(move || {
                                let raw_target = add_target.get_untracked();
                                let target = raw_target.trim();
                                if target.is_empty() {
                                    add_err.set(Some("Enter an HTTP/SSE URL or stdio command.".into()));
                                    return;
                                }
                                let raw_name = add_name.get_untracked();
                                let name = raw_name.trim();
                                let resolved_name = if !name.is_empty() {
                                    name.to_owned()
                                } else if target.starts_with("http://") || target.starts_with("https://") {
                                    match infer_mcp_name_from_url(target) {
                                        Some(inferred) => inferred,
                                        None => {
                                            add_err.set(Some("Enter a server name.".into()));
                                            return;
                                        }
                                    }
                                } else {
                                    add_err.set(Some("Enter a server name.".into()));
                                    return;
                                };
                                let opts = crate::mcp::config::AddMcpServerOptions {
                                    oauth: add_oauth.get_untracked(),
                                    sse: add_sse.get_untracked(),
                                    ..Default::default()
                                };
                                match install_mcp_from_chat(&live_add, &resolved_name, target, &opts) {
                                    Ok(_) => {
                                        add_name.set(String::new());
                                        add_target.set(String::new());
                                        add_oauth.set(false);
                                        add_sse.set(false);
                                        add_err.set(None);
                                        add_open.set(false);
                                        filter_q.set(String::new());
                                    }
                                    Err(err) => {
                                        add_err.set(Some(err));
                                    }
                                }
                            });
                            dynamic(move || {
                                if !add_open.get() {
                                    return None;
                                }
                                let sub_name = submit_add.clone();
                                let sub_target = submit_add.clone();
                                let sub_btn = submit_add.clone();
                                let is_http = add_target.with(|t| {
                                    let s = t.trim();
                                    s.is_empty() || s.starts_with("http://") || s.starts_with("https://")
                                });
                                let mut card = view()
                                    .w_full()
                                    .rounded(px(7.0))
                                    .bg(rgba(0x00000044))
                                    .border_1()
                                    .border_color(rgba(0xffffff1a))
                                    .p(px(8.0))
                                    .gap(px(6.0))
                                    .child(
                                        view()
                                            .w_full()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                view()
                                                    .w(px(145.0))
                                                    .flex_shrink_0()
                                                    .rounded(px(6.0))
                                                    .bg(rgba(0x00000038))
                                                    .border_1()
                                                    .border_color(rgba(0xffffff14))
                                                    .px(px(7.0))
                                                    .py(px(4.0))
                                                    .child(
                                                        nsh_base::input()
                                                            .element_ref(&add_name_ref)
                                                            .w_full()
                                                            .value(move || add_name.get())
                                                            .placeholder("Name (auto for URL)")
                                                            .font_family(terminals::font_family())
                                                            .text_size(px(11.0))
                                                            .text_color(rgb(FG))
                                                            .on_change(move |next: &str| {
                                                                add_name.set(next.to_owned());
                                                                add_err.set(None);
                                                            })
                                                            .on_submit(move |_: &str| sub_name()),
                                                    ),
                                            )
                                            .child(
                                                view()
                                                    .flex_1()
                                                    .min_w(px(0.0))
                                                    .rounded(px(6.0))
                                                    .bg(rgba(0x00000038))
                                                    .border_1()
                                                    .border_color(rgba(0xffffff14))
                                                    .px(px(7.0))
                                                    .py(px(4.0))
                                                    .child(
                                                        nsh_base::input()
                                                            .w_full()
                                                            .value(move || add_target.get())
                                                            .placeholder("https://... or npx -y @pkg/mcp")
                                                            .font_family(terminals::font_family())
                                                            .text_size(px(11.0))
                                                            .text_color(rgb(FG))
                                                            .on_change(move |next: &str| {
                                                                add_target.set(next.to_owned());
                                                                add_err.set(None);
                                                            })
                                                            .on_submit(move |_: &str| sub_target()),
                                                    ),
                                            ),
                                    );

                                let mut opts_left = view().flex_row().items_center().gap(px(6.0));
                                if is_http {
                                    let oauth_on = add_oauth.get();
                                    let sse_on = add_sse.get();
                                    opts_left = opts_left
                                        .child(
                                            view()
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(if oauth_on { rgba(0xffffff24) } else { rgba(0xffffff0d) })
                                                .hover(|s| s.bg(rgba(0xffffff28)))
                                                .cursor_pointer()
                                                .on_press(move || add_oauth.update(|v| *v = !*v))
                                                .child(
                                                    text(if oauth_on { "✓ OAuth" } else { "OAuth" })
                                                        .text_size(px(10.0))
                                                        .text_color(if oauth_on { rgb(FG) } else { muted() }),
                                                ),
                                        )
                                        .child(
                                            view()
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(if sse_on { rgba(0xffffff24) } else { rgba(0xffffff0d) })
                                                .hover(|s| s.bg(rgba(0xffffff28)))
                                                .cursor_pointer()
                                                .on_press(move || add_sse.update(|v| *v = !*v))
                                                .child(
                                                    text(if sse_on { "✓ SSE" } else { "SSE" })
                                                        .text_size(px(10.0))
                                                        .text_color(if sse_on { rgb(FG) } else { muted() }),
                                                ),
                                        );
                                }

                                let bar = view()
                                    .w_full()
                                    .flex_row()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(8.0))
                                    .child(opts_left)
                                    .child(
                                        view()
                                            .flex_row()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(
                                                text("Cancel")
                                                    .text_size(px(10.0))
                                                    .text_color(faint())
                                                    .hover(|s| s.text_color(rgb(FG)))
                                                    .cursor_pointer()
                                                    .on_press(move || {
                                                        add_open.set(false);
                                                        add_err.set(None);
                                                    }),
                                            )
                                            .child(
                                                view()
                                                    .px(px(8.0))
                                                    .py(px(3.0))
                                                    .rounded(px(5.0))
                                                    .bg(rgba(0xffffff20))
                                                    .hover(|s| s.bg(rgba(0xffffff30)))
                                                    .cursor_pointer()
                                                    .on_press(move || sub_btn())
                                                    .child(
                                                        text("Install")
                                                            .text_size(px(10.5))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(rgb(FG)),
                                                    ),
                                            ),
                                    );
                                card = card.child(bar);
                                if let Some(err) = add_err.get() {
                                    card = card.child(
                                        text(err)
                                            .text_size(px(10.0))
                                            .text_color(error_tone()),
                                    );
                                }
                                Some(card)
                            })
                        })
                        .child(
                            view()
                                .w_full()
                                .rounded(px(7.0))
                                .bg(rgba(0x00000038))
                                .border_1()
                                .border_color(rgba(0xffffff14))
                                .px(px(8.0))
                                .py(px(5.0))
                                .child(
                                    nsh_base::input()
                                        .element_ref(&iref)
                                        .w_full()
                                        .value(move || filter_q.get())
                                        .placeholder("Filter MCP servers…")
                                        .font_family(terminals::font_family())
                                        .text_size(px(11.5))
                                        .text_color(rgb(FG))
                                        .on_change(move |next: &str| {
                                            filter_q.set(next.to_owned());
                                            cursor.set(0);
                                        })
                                        .on_submit({
                                            let load_sub = load_items_untracked.clone();
                                            move |_: &str| {
                                                let q = filter_q.get_untracked();
                                                let items = load_sub();
                                                let filtered = filter_mcp_items(&items, &q);
                                                let idx = cursor.get_untracked().min(filtered.len().saturating_sub(1));
                                                if let Some(pick) = filtered.get(idx) {
                                                    let supports_live = supports_live_sig.get_untracked()
                                                        && status_sig.get_untracked() != AgentStatus::Exited;
                                                    run_mcp_primary_action(
                                                        shell,
                                                        id,
                                                        view_owner,
                                                        &live_submit,
                                                        pick,
                                                        supports_live,
                                                        reconnect_states,
                                                    );
                                                }
                                            }
                                        })
                                        .on_key_press(move |key: &str| {
                                            if key == "Escape" {
                                                overlay_sig.set(None);
                                            }
                                        }),
                                ),
                        )
                        .child(
                            scroll().w_full().max_h(px(260.0)).child(dynamic(move || {
                                let _rev = crate::mcp::config::tracked_rev();
                                let spawned = spawned_sig.get();
                                let disk = mcp_servers_for_tab(id, &harness_list);
                                let configured = configured_mcp_servers();
                                let q = filter_q.get();
                                let status_now = status_sig.get();
                                let supports_live =
                                    supports_live_sig.get() && status_now != AgentStatus::Exited;
                                let states = reconnect_states.get();

                                let items = build_mcp_overlay_items(configured, &spawned, &disk, &harness_list);
                                let filtered = filter_mcp_items(&items, &q);
                                let mut col = view().w_full().gap(px(2.0));
                                if filtered.is_empty() {
                                    col = col.child(
                                        text("No matching MCP servers")
                                            .px(px(6.0))
                                            .py(px(6.0))
                                            .text_size(px(11.5))
                                            .text_color(faint()),
                                    );
                                    return col;
                                }
                                let clamped_cursor = cursor.get_untracked().min(filtered.len().saturating_sub(1));
                                if clamped_cursor != cursor.get_untracked() {
                                    cursor.set(clamped_cursor);
                                }

                                for (idx, item) in filtered.into_iter().enumerate() {
                                    let name = item.name.clone();
                                    let name_toggle = item.name.clone();
                                    let name_cancel = item.name.clone();
                                    let name_reconnect = item.name.clone();
                                    let entry_for_auth = item.entry.clone();
                                    let entry_for_signout = item.entry.clone();
                                    let entry_for_remove = item.entry.clone();
                                    let name_remove = item.name.clone();
                                    let builtin = item.builtin;
                                    let enabled = item.enabled;
                                    let matches_harness = item.matches_harness;
                                    let pending = item.pending_reload;
                                    let is_spawned = item.is_spawned;
                                    let reconnect_state = states.get(&item.name).cloned();
                                    let is_reconnecting =
                                        matches!(reconnect_state, Some(McpReconnectState::Reconnecting));
                                    let reconnect_err = match &reconnect_state {
                                        Some(McpReconnectState::Failed(err)) => Some(err.clone()),
                                        _ => None,
                                    };
                                    let auth_err = match &item.auth_status {
                                        crate::mcp::oauth::McpAuthStatus::Failed(err) => Some(err.clone()),
                                        _ => None,
                                    };
                                    let err_line = reconnect_err.or(auth_err);

                                    let dot_color = if !enabled || !matches_harness {
                                        faint()
                                    } else if matches!(reconnect_state, Some(McpReconnectState::Failed(_))) {
                                        error_tone()
                                    } else if is_reconnecting {
                                        warning()
                                    } else {
                                        match &item.auth_status {
                                            crate::mcp::oauth::McpAuthStatus::NotRequired
                                            | crate::mcp::oauth::McpAuthStatus::Authenticated => {
                                                if pending { warning() } else { success() }
                                            }
                                            crate::mcp::oauth::McpAuthStatus::NeedsAuth
                                            | crate::mcp::oauth::McpAuthStatus::Authenticating
                                            | crate::mcp::oauth::McpAuthStatus::Expired => warning(),
                                            crate::mcp::oauth::McpAuthStatus::Failed(_) => error_tone(),
                                        }
                                    };

                                    let status_badge: Option<(&'static str, Rgba)> = match &reconnect_state {
                                        Some(McpReconnectState::Reconnecting) => Some(("reconnecting…", warning())),
                                        Some(McpReconnectState::Reconnected) => Some(("reconnected", success())),
                                        Some(McpReconnectState::Failed(_)) => Some(("reconnect failed", error_tone())),
                                        None => match &item.auth_status {
                                            crate::mcp::oauth::McpAuthStatus::NeedsAuth => Some(("needs auth", warning())),
                                            crate::mcp::oauth::McpAuthStatus::Authenticating => Some(("authenticating…", warning())),
                                            crate::mcp::oauth::McpAuthStatus::Expired => Some(("auth expired", warning())),
                                            crate::mcp::oauth::McpAuthStatus::Failed(_) => Some(("auth failed", error_tone())),
                                            crate::mcp::oauth::McpAuthStatus::Authenticated => {
                                                if !enabled {
                                                    Some(("disabled", faint()))
                                                } else if !matches_harness {
                                                    Some(("other harness", faint()))
                                                } else if pending {
                                                    Some(("pending reload", warning()))
                                                } else {
                                                    Some(("authenticated", success()))
                                                }
                                            }
                                            crate::mcp::oauth::McpAuthStatus::NotRequired => {
                                                if !enabled {
                                                    Some(("disabled", faint()))
                                                } else if !matches_harness {
                                                    Some(("other harness", faint()))
                                                } else if pending {
                                                    Some(("pending reload", warning()))
                                                } else {
                                                    None
                                                }
                                            }
                                        },
                                    };

                                    let show_auth_btn = !builtin
                                        && matches!(
                                            item.auth_status,
                                            crate::mcp::oauth::McpAuthStatus::NeedsAuth
                                                | crate::mcp::oauth::McpAuthStatus::Expired
                                                | crate::mcp::oauth::McpAuthStatus::Failed(_)
                                        );
                                    let show_cancel_btn = !builtin
                                        && matches!(item.auth_status, crate::mcp::oauth::McpAuthStatus::Authenticating);
                                    let show_signout_btn = !builtin
                                        && matches!(item.auth_status, crate::mcp::oauth::McpAuthStatus::Authenticated);
                                    let show_enable_btn = !builtin && !enabled;
                                    let can_reconnect_or_reload = builtin
                                        || (enabled && matches_harness && !item.auth_status.is_gated());
                                    let use_live_reconnect =
                                        can_reconnect_or_reload && is_spawned && supports_live && !pending;

                                    let harness_tag = (!item.harnesses.is_empty())
                                        .then(|| format!("[{}]", item.harnesses.join(", ")));
                                    let subtitle = format!("{} · {}", item.transport, item.summary);

                                    let mut title_line = view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .min_w(px(0.0))
                                        .child(
                                            view()
                                                .w(px(6.0))
                                                .h(px(6.0))
                                                .rounded_full()
                                                .flex_shrink_0()
                                                .bg(dot_color),
                                        )
                                        .child(
                                            text(name)
                                                .min_w(px(0.0))
                                                .number_of_lines(1)
                                                .text_size(px(12.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(if enabled && matches_harness { rgb(FG) } else { faint() }),
                                        );
                                    if builtin {
                                        title_line = title_line.child(
                                            text("built-in").text_size(px(9.5)).text_color(faint()),
                                        );
                                    } else if let Some(htag) = harness_tag {
                                        title_line = title_line.child(
                                            text(htag).text_size(px(9.5)).text_color(faint()),
                                        );
                                    }
                                    if let Some((badge_label, badge_tone)) = status_badge {
                                        title_line = title_line.child(
                                            text(badge_label).text_size(px(9.5)).text_color(badge_tone),
                                        );
                                    }

                                    let mut left_col = view()
                                        .flex_1()
                                        .min_w(px(0.0))
                                        .gap(px(2.0))
                                        .cursor_pointer()
                                        .on_press_down(move || {
                                            cursor.set(idx);
                                            if !builtin {
                                                let _ = crate::mcp::config::set_enabled(&name_toggle, !enabled);
                                            }
                                        })
                                        .child(title_line)
                                        .child(
                                            text(subtitle)
                                                .pl(px(12.0))
                                                .number_of_lines(1)
                                                .font_family(terminals::font_family())
                                                .text_size(px(10.0))
                                                .text_color(faint()),
                                        );
                                    if let Some(err) = err_line {
                                        left_col = left_col.child(
                                            text(err)
                                                .pl(px(12.0))
                                                .number_of_lines(2)
                                                .text_size(px(10.0))
                                                .text_color(error_tone()),
                                        );
                                    }

                                    let mut actions = view()
                                        .flex_row()
                                        .items_center()
                                        .gap(px(6.0))
                                        .flex_shrink_0();
                                    if show_enable_btn {
                                        let name_en = item.name.clone();
                                        actions = actions.child(
                                            view()
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(rgba(0xffffff16))
                                                .hover(|s| s.bg(rgba(0xffffff28)))
                                                .cursor_pointer()
                                                .on_press_down(move || {
                                                    let _ = crate::mcp::config::set_enabled(&name_en, true);
                                                })
                                                .child(
                                                    text("Enable")
                                                        .text_size(px(9.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(rgb(FG)),
                                                ),
                                        );
                                    }
                                    if show_auth_btn {
                                        if let Some(entry) = entry_for_auth {
                                            actions = actions.child(
                                                view()
                                                    .px(px(6.0))
                                                    .py(px(2.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgba(0xffffff18))
                                                    .hover(|s| s.bg(rgba(0xffffff2c)))
                                                    .cursor_pointer()
                                                    .on_press_down(move || {
                                                        crate::mcp::oauth::start_auth(entry.clone());
                                                    })
                                                    .child(
                                                        text("Authenticate")
                                                            .text_size(px(9.5))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(rgb(FG)),
                                                    ),
                                            );
                                        }
                                    } else if show_cancel_btn {
                                        actions = actions.child(
                                            view()
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(rgba(0xffffff16))
                                                .hover(|s| s.bg(rgba(0xffffff28)))
                                                .cursor_pointer()
                                                .on_press_down(move || {
                                                    crate::mcp::oauth::cancel_auth(&name_cancel);
                                                })
                                                .child(
                                                    text("Cancel")
                                                        .text_size(px(9.5))
                                                        .text_color(warning()),
                                                ),
                                        );
                                    } else if show_signout_btn {
                                        if let Some(entry) = entry_for_signout {
                                            actions = actions.child(
                                                text("Sign out")
                                                    .text_size(px(9.5))
                                                    .text_color(faint())
                                                    .hover(|s| s.text_color(rgb(FG)))
                                                    .cursor_pointer()
                                                    .on_press_down(move || {
                                                        crate::mcp::oauth::sign_out(&entry);
                                                    }),
                                            );
                                        }
                                    }
                                    if can_reconnect_or_reload {
                                        if is_reconnecting {
                                            actions = actions.child(
                                                text("Reconnecting…")
                                                    .text_size(px(9.5))
                                                    .text_color(warning()),
                                            );
                                        } else if use_live_reconnect {
                                            let live_rec = live_list.clone();
                                            actions = actions.child(
                                                view()
                                                    .px(px(6.0))
                                                    .py(px(2.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgba(0xffffff16))
                                                    .hover(|s| s.bg(rgba(0xffffff28)))
                                                    .cursor_pointer()
                                                    .on_press_down(move || {
                                                        trigger_live_mcp_reconnect(
                                                            view_owner,
                                                            &live_rec,
                                                            name_reconnect.clone(),
                                                            reconnect_states,
                                                        );
                                                    })
                                                    .child(
                                                        text("Reconnect")
                                                            .text_size(px(9.5))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(rgb(FG)),
                                                    ),
                                            );
                                        } else {
                                            let live_rel = live_list.clone();
                                            actions = actions.child(
                                                view()
                                                    .px(px(6.0))
                                                    .py(px(2.0))
                                                    .rounded(px(4.0))
                                                    .bg(rgba(0xffffff16))
                                                    .hover(|s| s.bg(rgba(0xffffff28)))
                                                    .cursor_pointer()
                                                    .on_press_down(move || {
                                                        reload_session(shell, id, &live_rel, None);
                                                    })
                                                    .child(
                                                        text("Reload")
                                                            .text_size(px(9.5))
                                                            .font_weight(FontWeight::MEDIUM)
                                                            .text_color(rgb(FG)),
                                                    ),
                                            );
                                        }
                                    }
                                    if !builtin {
                                        actions = actions.child(
                                            text("×")
                                                .px(px(3.0))
                                                .text_size(px(11.5))
                                                .text_color(faint())
                                                .hover(|s| s.text_color(error_tone()))
                                                .cursor_pointer()
                                                .on_press_down(move || {
                                                    if let Some(entry) = &entry_for_remove {
                                                        crate::mcp::oauth::sign_out(entry);
                                                    }
                                                    let _ = crate::mcp::config::remove(&name_remove);
                                                }),
                                        );
                                    }

                                    let row = view()
                                        .w_full()
                                        .flex_row()
                                        .items_center()
                                        .justify_between()
                                        .gap(px(8.0))
                                        .px(px(8.0))
                                        .py(px(6.0))
                                        .rounded(px(7.0))
                                        .bg(move || {
                                            if cursor.get() == idx {
                                                rgba(0xffffff1a)
                                            } else {
                                                rgba(0x00000000)
                                            }
                                        })
                                        .on_mouse_enter(move |_: &_| cursor.set(idx))
                                        .child(left_col)
                                        .child(actions);
                                    col = col.child(row);
                                }
                                // Also surface any harness-owned MCP servers currently failing auth
                                // in this session so they can be reauthorized from `@rivet/mcp`.
                                let is_remote_list = crate::acpd::is_remote_workspace_key(&live_list.cwd);
                                let pending_harness_auth = live_list.mcp_auth.pending.get();
                                let in_flight_auth = live_list.mcp_auth.in_flight.get();
                                let awaiting_reload_auth = live_list.mcp_auth.awaiting_reload.get();
                                let cmds_list = live_list.commands.get();
                                let harness_prog = shell
                                    .agent(id)
                                    .map(|a| a.program)
                                    .filter(|p| !p.trim().is_empty())
                                    .unwrap_or_else(|| harness_list.clone());
                                let configured_names: HashSet<String> = items
                                    .iter()
                                    .map(|i| i.name.to_ascii_lowercase())
                                    .collect();
                                let q_lower = q.trim().to_ascii_lowercase();
                                for det in pending_harness_auth {
                                    if configured_names.contains(&det.key) {
                                        continue;
                                    }
                                    if !q_lower.is_empty()
                                        && !det.server_name.to_ascii_lowercase().contains(&q_lower)
                                        && !det.reason.to_ascii_lowercase().contains(&q_lower)
                                    {
                                        continue;
                                    }
                                    let rec = resolve_mcp_auth_recovery(
                                        &det,
                                        &[],
                                        &crate::mcp::oauth::auth_dir(),
                                        &cmds_list,
                                        &harness_prog,
                                        is_remote_list,
                                    );
                                    let running = in_flight_auth.contains(&det.key);
                                    let needs_rel = awaiting_reload_auth.contains(&det.key);
                                    let mut act_row = view().flex_row().items_center().gap(px(6.0)).flex_shrink_0();
                                    if running {
                                        act_row = act_row.child(
                                            text("Authenticating…")
                                                .text_size(px(9.5))
                                                .text_color(warning()),
                                        );
                                    } else if needs_rel {
                                        let live_r = live_list.clone();
                                        act_row = act_row.child(
                                            view()
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(rgba(0xffffff18))
                                                .hover(|s| s.bg(rgba(0xffffff2c)))
                                                .cursor_pointer()
                                                .on_press_down(move || reload_session(shell, id, &live_r, None))
                                                .child(
                                                    text("Reload")
                                                        .text_size(px(9.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(rgb(FG)),
                                                ),
                                        );
                                    } else if let Some(recovery) = rec {
                                        let label = match &recovery {
                                            McpAuthRecovery::RivetOAuth(_) => "Authenticate".to_owned(),
                                            McpAuthRecovery::InSessionCommand { .. } => "Reauthorize".to_owned(),
                                            McpAuthRecovery::OpenUrl { .. } => "Open Auth".to_owned(),
                                            McpAuthRecovery::OpenHarnessTerminal { program_label, .. } => {
                                                format!("Auth in {program_label}")
                                            }
                                        };
                                        let live_a = live_list.clone();
                                        let k = det.key.clone();
                                        act_row = act_row.child(
                                            view()
                                                .px(px(6.0))
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .bg(rgba(0xffffff18))
                                                .hover(|s| s.bg(rgba(0xffffff2c)))
                                                .cursor_pointer()
                                                .on_press_down(move || {
                                                    overlay_sig.set(None);
                                                    trigger_mcp_auth_recovery(shell, id, &live_a, &k, recovery.clone());
                                                })
                                                .child(
                                                    text(label)
                                                        .text_size(px(9.5))
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(rgb(FG)),
                                                ),
                                        );
                                    }
                                    col = col.child(
                                        view()
                                            .w_full()
                                            .flex_row()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(8.0))
                                            .px(px(8.0))
                                            .py(px(6.0))
                                            .rounded(px(7.0))
                                            .child(
                                                view()
                                                    .flex_1()
                                                    .min_w(px(0.0))
                                                    .gap(px(2.0))
                                                    .child(
                                                        view()
                                                            .flex_row()
                                                            .items_center()
                                                            .gap(px(6.0))
                                                            .child(view().w(px(6.0)).h(px(6.0)).rounded_full().bg(warning()).flex_shrink_0())
                                                            .child(
                                                                text(det.server_name)
                                                                    .text_size(px(11.5))
                                                                    .font_weight(FontWeight::MEDIUM)
                                                                    .text_color(rgb(FG)),
                                                            )
                                                            .child(
                                                                text("harness · needs auth")
                                                                    .text_size(px(9.5))
                                                                    .text_color(warning()),
                                                            ),
                                                    )
                                                    .child(
                                                        text(det.reason)
                                                            .text_size(px(10.0))
                                                            .text_color(faint())
                                                            .number_of_lines(1),
                                                    ),
                                            )
                                            .child(act_row),
                                    );
                                }
                                col
                            })),
                        )
                        .child(dynamic(move || {
                            let _rev = crate::mcp::config::tracked_rev();
                            let spawned = spawned_sig.get();
                            let disk = mcp_servers_for_tab(id, &harness_footer);
                            let configured = configured_mcp_servers();
                            let q = filter_q.get();
                            let cur = cursor.get();
                            let supports_live =
                                supports_live_sig.get() && status_sig.get() != AgentStatus::Exited;
                            let items = build_mcp_overlay_items(configured, &spawned, &disk, &harness_footer);
                            let filtered = filter_mcp_items(&items, &q);
                            let action_hint = filtered
                                .get(cur.min(filtered.len().saturating_sub(1)))
                                .map(|item| primary_mcp_action(item, supports_live).label());
                            let hint = match action_hint {
                                Some(act) => format!("↑↓ navigate · Enter: {act} · + Add or @rivet/mcp add <name> <url|cmd> · Esc close"),
                                None => "+ Add or @rivet/mcp add <name> <url|cmd> · Esc close".into(),
                            };
                            Some(
                                text(hint)
                                    .px(px(4.0))
                                    .text_size(px(10.0))
                                    .text_color(faint()),
                            )
                        }))
                        .into_element()
                }
            };
            return Some(el);
        }

        let walk = walk_sig.get()?;
        let total = walk.items.len();
        if total == 0 {
            return None;
        }
        let pending_action = walk_action.get();
        let dimming_skip = matches!(pending_action, Some(WalkDraftAction::Skip { .. }));

        if !walk.expanded {
            let idx = walk.cursor.min(total - 1);
            let item = &walk.items[idx];
            let mut header_row = view()
                .w_full()
                .flex_row()
                .items_baseline()
                .gap_2()
                .child(
                    text(format!("{}/{total}", idx + 1))
                        .flex_shrink_0()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(faint()),
                )
                .child(
                    text(item.raw.clone())
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(px(13.0))
                        .line_height(px(19.0))
                        .text_color(if dimming_skip { muted() } else { rgb(FG) }),
                );
            if let Some(action) = pending_action {
                header_row = header_row.child(walk_action_badge(action));
            }
            let live_expand = live.clone();
            let mut body = view()
                .w_full()
                .px(px(10.0))
                .pt(px(6.0))
                .pb(px(4.0))
                .gap(px(4.0))
                .cursor_pointer()
                .on_press(move || {
                    walk_sig.update(|w| {
                        if let Some(state) = w.as_mut() {
                            state.expanded = true;
                        }
                    });
                    persist_active_walk(shell, id, &live_expand);
                })
                .child(header_row);
            if let Some(ans) = item.answer.as_ref() {
                body = body.child(walk_answer_line(ans));
            }
            return Some(body.into_element());
        }

        let mut list = view().w_full().px(px(10.0)).pt(px(6.0)).pb(px(4.0)).gap(px(10.0));
        for (idx, item) in walk.items.iter().enumerate() {
            let is_current = idx == walk.cursor;
            let is_skipped = matches!(item.answer, Some(WalkAnswer::Skipped));
            let mut item_row = view()
                .w_full()
                .flex_row()
                .items_baseline()
                .gap_2()
                .child(
                    text(format!("{}/{total}", idx + 1))
                        .flex_shrink_0()
                        .text_size(px(11.5))
                        .font_weight(if is_current { FontWeight::BOLD } else { FontWeight::NORMAL })
                        .text_color(if is_current { muted() } else { faint() }),
                )
                .child(
                    text(item.raw.clone())
                        .flex_1()
                        .min_w(px(0.0))
                        .text_size(if is_current { px(13.0) } else { px(12.5) })
                        .line_height(if is_current { px(19.0) } else { px(18.0) })
                        .font_weight(if is_current { FontWeight::BOLD } else { FontWeight::NORMAL })
                        .text_color(if is_current {
                            if dimming_skip { muted() } else { rgb(FG) }
                        } else if is_skipped {
                            faint()
                        } else {
                            muted()
                        }),
                );
            if is_current {
                if let Some(action) = pending_action {
                    item_row = item_row.child(walk_action_badge(action));
                }
            }
            let live_click = live.clone();
            let mut row = view()
                .w_full()
                .gap(px(3.0))
                .cursor_pointer()
                .on_press(move || {
                    walk_sig.update(|w| {
                        if let Some(state) = w.as_mut() {
                            if state.cursor == idx {
                                state.expanded = false;
                            } else {
                                state.cursor = idx;
                            }
                        }
                    });
                    persist_active_walk(shell, id, &live_click);
                })
                .child(item_row);
            if let Some(ans) = item.answer.as_ref() {
                row = row.child(walk_answer_line(ans));
            }
            list = list.child(row);
        }
        Some(scroll().w_full().max_h(px(260.0)).child(list).into_element())
    })
}

pub(super) fn walk_answer_line(answer: &WalkAnswer) -> View {
    match answer {
        WalkAnswer::Queued(desc) => view().w_full().pl(px(28.0)).child(
            text(desc.clone())
                .text_size(px(12.0))
                .line_height(px(17.0))
                .text_color(muted()),
        ),
        WalkAnswer::Skipped => view().w_full().pl(px(28.0)).child(
            text("skipped")
                .text_size(px(11.5))
                .line_height(px(16.0))
                .text_color(faint()),
        ),
    }
}


