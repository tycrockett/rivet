use super::*;

/// Picks the byte length of the next progressive slice to reveal from buffered
/// Thinking card text on a single streaming tick (~30 fps).
///
/// Adapts smoothly to backlog size (minimum [`THOUGHT_MIN_CHARS_PER_TICK`] chars
/// per tick, scaling up gently on large bursts) and prefers breaking cleanly on
/// nearby whitespace so prose streams word-by-word like normal assistant output.
pub(super) fn next_thought_chunk_bytes(s: &str) -> usize {
    if s.is_empty() {
        return 0;
    }
    let total_chars = s.chars().count();
    let target_chars = total_chars.div_ceil(THOUGHT_BACKLOG_DIVISOR).max(THOUGHT_MIN_CHARS_PER_TICK);
    if target_chars >= total_chars {
        return s.len();
    }

    let mut iter = s.char_indices();
    let mut split_byte = s.len();
    let mut prev_ws = false;
    for _ in 0..target_chars {
        if let Some((idx, ch)) = iter.next() {
            split_byte = idx + ch.len_utf8();
            prev_ws = ch.is_whitespace();
        }
    }

    if !prev_ws {
        const WORD_LOOKAHEAD: usize = 5;
        let mut lookahead = s[split_byte..].char_indices();
        for _ in 0..WORD_LOOKAHEAD {
            let Some((rel, ch)) = lookahead.next() else {
                return s.len();
            };
            if ch.is_whitespace() {
                return if ch == '\n' {
                    split_byte + rel
                } else {
                    split_byte + rel + ch.len_utf8()
                };
            }
        }
    }

    split_byte
}

/// Returns how many milliseconds to wait before revealing the next square tool
/// tile so consecutive tools always enter 1 at a time, even when they arrive
/// in the same burst.
pub(super) fn tool_stagger_wait_ms(now_ms: f64, last_reveal_ms: f64) -> Option<u64> {
    if last_reveal_ms <= 0.0 {
        return None;
    }
    let elapsed = now_ms - last_reveal_ms;
    if elapsed >= TOOL_STAGGER_MS {
        None
    } else {
        Some((TOOL_STAGGER_MS - elapsed).ceil().clamp(1.0, TOOL_STAGGER_MS) as u64)
    }
}

/// Returns whether a newly mounted square tool tile should play its one-shot
/// entrance animation.
pub(super) fn should_animate_tool_tile(revealed_at_ms: Option<f64>, now_ms: f64, reduced_motion: bool) -> bool {
    if reduced_motion {
        return false;
    }
    let Some(ts) = revealed_at_ms else {
        return false;
    };
    (now_ms - ts).max(0.0) < TOOL_ENTER_FRESH_MS
}

/// Returns whether a newly submitted user prompt bubble (or queue card) should
/// play its one-shot entrance animation.
pub(super) fn should_animate_prompt(submitted_at_ms: Option<f64>, now_ms: f64, reduced_motion: bool) -> bool {
    if reduced_motion {
        return false;
    }
    let Some(ts) = submitted_at_ms else {
        return false;
    };
    (now_ms - ts).max(0.0) < PROMPT_ENTER_FRESH_MS
}

/// Formats a queued prompt into a clean single-line preview for the 1-line queue card.
pub(super) fn queued_prompt_preview(text: &str, attachments: &[Attachment]) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if !collapsed.is_empty() {
        return collapsed;
    }
    attachments
        .iter()
        .map(|a| a.tag.as_str())
        .collect::<Vec<_>>()
        .join(" ")
}

pub(super) enum QueuedItem {
    Thought(String),
    Text(String),
    User(String),
    Tool(ToolSignals),
    TurnDone {
        stop_reason: Option<String>,
        error: Option<String>,
    },
}

pub(super) struct StreamBatcher {
    pub(super) shell: Shell,
    pub(super) id: u64,
    pub(super) live: LiveAgent,
    pub(super) generation: u64,
    pub(super) queue: RefCell<VecDeque<QueuedItem>>,
    pub(super) last_text_flush_ms: Cell<f64>,
    pub(super) last_tool_reveal_ms: Cell<f64>,
    pub(super) tick_scheduled: Cell<bool>,
}

impl StreamBatcher {
    pub(super) fn new(shell: Shell, id: u64, live: LiveAgent, generation: u64) -> Rc<Self> {
        Rc::new(Self {
            shell,
            id,
            live,
            generation,
            queue: RefCell::new(VecDeque::new()),
            last_text_flush_ms: Cell::new(0.0),
            last_tool_reveal_ms: Cell::new(0.0),
            tick_scheduled: Cell::new(false),
        })
    }

    pub(super) fn is_current(&self) -> bool {
        self.live.generation.get() == self.generation && SESSIONS.with(|s| s.borrow().contains_key(&self.id))
    }

    pub(super) fn is_replaying(&self) -> bool {
        self.live.status.get_untracked() == AgentStatus::Starting
    }

    pub(super) fn push_thought(&self, chunk: String) {
        if chunk.is_empty() {
            return;
        }
        if self.is_replaying() && self.queue.borrow().is_empty() {
            append_thought(&self.live, chunk);
            return;
        }
        let mut q = self.queue.borrow_mut();
        if let Some(QueuedItem::Thought(buf)) = q.back_mut() {
            buf.push_str(&chunk);
        } else {
            q.push_back(QueuedItem::Thought(chunk));
        }
    }

    pub(super) fn push_text(&self, chunk: String) {
        if chunk.is_empty() {
            return;
        }
        if self.is_replaying() && self.queue.borrow().is_empty() {
            append_assistant(&self.live, chunk);
            return;
        }
        let mut q = self.queue.borrow_mut();
        if let Some(QueuedItem::Text(buf)) = q.back_mut() {
            buf.push_str(&chunk);
        } else {
            q.push_back(QueuedItem::Text(chunk));
        }
    }

    pub(super) fn push_user(&self, chunk: String) {
        if chunk.is_empty() {
            return;
        }
        if self.is_replaying() && self.queue.borrow().is_empty() {
            append_user(&self.live, chunk);
            return;
        }
        let mut q = self.queue.borrow_mut();
        if let Some(QueuedItem::User(buf)) = q.back_mut() {
            buf.push_str(&chunk);
        } else {
            q.push_back(QueuedItem::User(chunk));
        }
    }

    pub(super) fn push_tool(&self, tc: ToolCallData) {
        record_ask_tool_call(&self.live, &tc.id, tc.name.as_deref(), &tc.title, Some(tc.status), tc.raw_input.as_ref());
        let existing = self.live.tool_calls.borrow().get(&tc.id).copied();
        if let Some(tool) = existing {
            let was_edit = tool_icon_untracked(tool).is_edit();
            tool.title.set(tc.title);
            if tc.name.is_some() {
                tool.name.set(tc.name);
            }
            if tc.kind.is_some() {
                tool.kind.set(tc.kind);
            }
            update_tool_status(tool, tc.status);
            if !tc.output.is_empty() {
                tool.output.set(tc.output);
            }
            if tc.raw_input.is_some() {
                tool.raw_input.set(tc.raw_input);
            }
            if !tc.diffs.is_empty() {
                tool.diffs.set(tc.diffs);
            }
            if !tc.locations.is_empty() {
                tool.locations.set(tc.locations);
            }
            if !was_edit && tool_icon_untracked(tool).is_edit() {
                tool.expanded.set(true);
            }
            if !self.is_replaying() {
                observe_tool_for_background_jobs(&self.live, &tc.id, tool);
                maybe_refresh_pr_for_tool(self.shell, &self.live, &tc.id, tool);
                if !job_is_running(tc.status) {
                    prune_permissions_for_tool(self.shell, self.id, &self.live, &tc.id);
                }
            }
            return;
        }

        // Register immediately in `tool_calls` so `ToolCallUpdate` and
        // `PermissionRequest` stay live even while this tile waits its turn.
        let tc_id = tc.id.clone();
        let starts_expanded = ToolIcon::resolve(tc.name.as_deref(), tc.kind.as_deref(), &tc.title).is_edit();
        let tool = self.live.owner.run(|| ToolSignals {
            key: next_key(),
            title: signal(tc.title),
            name: signal(tc.name),
            kind: signal(tc.kind),
            status: signal(tc.status),
            output: signal(tc.output),
            raw_input: signal(tc.raw_input),
            diffs: signal(tc.diffs),
            locations: signal(tc.locations),
            expanded: signal(starts_expanded),
            animate_in: signal(None),
        });
        self.live.tool_calls.borrow_mut().insert(tc.id, tool);
        if !self.is_replaying() {
            observe_tool_for_background_jobs(&self.live, &tc_id, tool);
            maybe_refresh_pr_for_tool(self.shell, &self.live, &tc_id, tool);
        }

        if self.is_replaying() && self.queue.borrow().is_empty() {
            reveal_tool(&self.live, tool, None);
        } else {
            self.queue.borrow_mut().push_back(QueuedItem::Tool(tool));
        }
        if !self.is_replaying() && !job_is_running(tc.status) {
            prune_permissions_for_tool(self.shell, self.id, &self.live, &tc_id);
        }
    }

    pub(super) fn push_turn_done(&self, stop_reason: Option<String>, error: Option<String>) {
        if error.is_some() || is_cancelled_stop_reason(stop_reason.as_deref()) || self.queue.borrow().is_empty() {
            batch(|| {
                self.flush_all();
                apply_turn_done(self.shell, self.id, &self.live, stop_reason, error);
            });
        } else {
            self.queue.borrow_mut().push_back(QueuedItem::TurnDone { stop_reason, error });
        }
    }

    pub(super) fn flush_all(&self) {
        if !self.is_current() {
            self.queue.borrow_mut().clear();
            return;
        }
        batch(|| {
            while let Some(item) = self.queue.borrow_mut().pop_front() {
                match item {
                    QueuedItem::Thought(t) if !t.is_empty() => append_thought(&self.live, t),
                    QueuedItem::Text(t) if !t.is_empty() => append_assistant(&self.live, t),
                    QueuedItem::User(u) if !u.is_empty() => append_user(&self.live, u),
                    QueuedItem::Tool(tool) => reveal_tool(&self.live, tool, None),
                    QueuedItem::TurnDone { stop_reason, error } => {
                        apply_turn_done(self.shell, self.id, &self.live, stop_reason, error);
                    }
                    _ => {}
                }
            }
            let now = nsh_core::time::unix_ms();
            self.last_text_flush_ms.set(now);
            self.last_tool_reveal_ms.set(now);
        });
    }

    /// Advances the presentation queue at `now` and returns `Some(wait_ms)` if
    /// another tick is needed to finish streaming or staggering remaining items.
    pub(super) fn step(&self, now: f64) -> Option<u64> {
        batch(|| loop {
            let front_kind = {
                let q = self.queue.borrow();
                match q.front() {
                    None => return None,
                    Some(QueuedItem::Thought(_)) => 0,
                    Some(QueuedItem::Text(_)) => 1,
                    Some(QueuedItem::User(_)) => 2,
                    Some(QueuedItem::Tool(_)) => 3,
                    Some(QueuedItem::TurnDone { .. }) => 4,
                }
            };

            match front_kind {
                // Thinking card: stream progressively slice-by-slice at ~30 fps.
                0 => {
                    let elapsed = now - self.last_text_flush_ms.get();
                    if elapsed < STREAM_FLUSH_MS {
                        return Some((STREAM_FLUSH_MS - elapsed).ceil().clamp(1.0, STREAM_FLUSH_MS) as u64);
                    }
                    let (slice, more_in_front, has_next) = {
                        let mut q = self.queue.borrow_mut();
                        let Some(QueuedItem::Thought(buf)) = q.front_mut() else {
                            continue;
                        };
                        let take = next_thought_chunk_bytes(buf);
                        let slice: String = buf.drain(..take).collect();
                        let more = !buf.is_empty();
                        if !more {
                            q.pop_front();
                        }
                        (slice, more, !q.is_empty())
                    };
                    if !slice.is_empty() {
                        append_thought(&self.live, slice);
                        self.last_text_flush_ms.set(now);
                    }
                    if more_in_front || has_next {
                        return Some(STREAM_FLUSH_MS as u64);
                    }
                    return None;
                }

                // Assistant reply: flush coalesced chunks at ~30 fps.
                1 => {
                    let elapsed = now - self.last_text_flush_ms.get();
                    if elapsed < STREAM_FLUSH_MS {
                        return Some((STREAM_FLUSH_MS - elapsed).ceil().clamp(1.0, STREAM_FLUSH_MS) as u64);
                    }
                    let text = {
                        let mut q = self.queue.borrow_mut();
                        match q.pop_front() {
                            Some(QueuedItem::Text(t)) => t,
                            _ => continue,
                        }
                    };
                    if !text.is_empty() {
                        append_assistant(&self.live, text);
                        self.last_text_flush_ms.set(now);
                    }
                    if self.queue.borrow().is_empty() {
                        return None;
                    }
                }

                // User chunk: apply immediately in order.
                2 => {
                    let user = {
                        let mut q = self.queue.borrow_mut();
                        match q.pop_front() {
                            Some(QueuedItem::User(u)) => u,
                            _ => continue,
                        }
                    };
                    if !user.is_empty() {
                        append_user(&self.live, user);
                    }
                }

                // Square tool tile: reveal 1 at a time spaced by TOOL_STAGGER_MS.
                3 => {
                    if let Some(wait) = tool_stagger_wait_ms(now, self.last_tool_reveal_ms.get()) {
                        return Some(wait);
                    }
                    let (tool, next_is_tool, has_more) = {
                        let mut q = self.queue.borrow_mut();
                        let Some(QueuedItem::Tool(tool)) = q.pop_front() else {
                            continue;
                        };
                        let next_is_tool = matches!(q.front(), Some(QueuedItem::Tool(_)));
                        (tool, next_is_tool, !q.is_empty())
                    };
                    reveal_tool(&self.live, tool, Some(now));
                    self.last_tool_reveal_ms.set(now);
                    if next_is_tool {
                        return Some(TOOL_STAGGER_MS as u64);
                    }
                    if has_more {
                        return Some(STREAM_FLUSH_MS as u64);
                    }
                    return None;
                }

                // TurnDone: settle once preceding visual items have finished.
                _ => {
                    let Some(QueuedItem::TurnDone { stop_reason, error }) = self.queue.borrow_mut().pop_front() else {
                        continue;
                    };
                    apply_turn_done(self.shell, self.id, &self.live, stop_reason, error);
                }
            }
        })
    }

    pub(super) fn flush_or_schedule(self: &Rc<Self>) {
        if !self.is_current() || self.tick_scheduled.get() || self.queue.borrow().is_empty() {
            return;
        }
        let now = nsh_core::time::unix_ms();
        let Some(wait_ms) = self.step(now) else {
            return;
        };
        if self.tick_scheduled.replace(true) {
            return;
        }
        let this = self.clone();
        self.live.owner.run(|| {
            spawn(async move {
                timer(Duration::from_millis(wait_ms)).await;
                this.tick_scheduled.set(false);
                if this.is_current() {
                    this.flush_or_schedule();
                }
            });
        });
    }
}


pub(super) fn mcp_servers_for_tab(id: u64, program: &str) -> Vec<crate::acp::McpServerConfig> {
    #[cfg(test)]
    if let Some(path) = TEST_MCP_CONFIG_PATH.with(|p| p.borrow().clone()) {
        return crate::mcp::config::servers_for_tab_from(&path, id, program);
    }
    if cfg!(test) {
        vec![crate::mcp::acp_server_for_tab(id)]
    } else {
        crate::mcp::config::servers_for_tab(id, program)
    }
}

pub(super) fn configured_mcp_servers() -> Vec<crate::mcp::config::ConfiguredMcpServer> {
    #[cfg(test)]
    if let Some(path) = TEST_MCP_CONFIG_PATH.with(|p| p.borrow().clone()) {
        return crate::mcp::config::load_from(&path);
    }
    if cfg!(test) {
        Vec::new()
    } else {
        crate::mcp::config::load()
    }
}

pub(super) fn spawn_acp_client_with_mode(
    cwd: &str,
    program: &str,
    args: &[String],
    display: &str,
    mcp_servers: Vec<crate::acp::McpServerConfig>,
    start_mode: crate::acp::SessionStartMode,
) -> Result<(Arc<AcpClient>, crate::acp::EventReceiver), String> {
    if cfg!(test) {
        AcpClient::spawn_with_mode(cwd, program, args, mcp_servers, start_mode)
    } else {
        match AcpClient::spawn_daemon_with_mode(cwd, program, args, display, mcp_servers.clone(), start_mode.clone()) {
            Ok(pair) => Ok(pair),
            Err(e) => {
                eprintln!("rivet: acpd spawn failed ({e}); falling back to direct ACP subprocess");
                AcpClient::spawn_with_mode(cwd, program, args, mcp_servers, start_mode)
            }
        }
    }
}

pub(super) fn next_key() -> u64 {
    NEXT_KEY.with(|n| {
        let k = n.get();
        n.set(k + 1);
        k
    })
}

#[cfg(test)]
pub(super) fn start(
    shell: Shell,
    id: u64,
    cwd: String,
    program: String,
    args: Vec<String>,
    display: String,
    resume_session: Option<String>,
) {
    start_with_mode(
        shell,
        id,
        cwd,
        program,
        args,
        display,
        crate::acp::SessionStartMode::from_resume(resume_session),
    );
}

/// Starts an ACP subprocess for tab `id` (hosted in `acpd` so it persists
/// across Rivet restarts, falling back to a direct subprocess if the daemon is
/// unavailable) and wires its event stream into the tab's reactive state.
pub fn start_with_mode(
    shell: Shell,
    id: u64,
    cwd: String,
    program: String,
    args: Vec<String>,
    display: String,
    start_mode: crate::acp::SessionStartMode,
) {
    let started_at_ms = nsh_core::time::unix_ms();
    let mcp_servers = mcp_servers_for_tab(id, &program);
    let spawned_mcp_snapshot = mcp_servers.clone();
    match spawn_acp_client_with_mode(&cwd, &program, &args, &display, mcp_servers, start_mode) {
        Ok((client, rx)) => {
            if let Some(did) = client.daemon_session_id() {
                let did = did.to_owned();
                shell.update_agent(id, |a| a.daemon_session_id = Some(did));
            }
            let harness = client.resolved_harness().to_owned();
            let supports_steering = client.supports_steering();
            let live = LiveAgent::new(
                cwd,
                harness.clone(),
                friendly_agent_name(None, &harness),
                Some(client),
                supports_steering,
                spawned_mcp_snapshot,
                AgentStatus::Starting,
                started_at_ms,
                false,
                false,
            );
            SESSIONS.with(|s| s.borrow_mut().insert(id, live.clone()));
            restore_persisted_walk(shell, id, &live, false);
            refresh_parked_count_async(live.clone());
            spawn_event_loop(shell, id, live, 1, rx);
        }
        Err(msg) => {
            let harness = crate::acp::harness_key(&program);
            let live = LiveAgent::new(
                cwd,
                harness.clone(),
                friendly_agent_name(None, &harness),
                None,
                false,
                spawned_mcp_snapshot,
                AgentStatus::Exited,
                started_at_ms,
                true,
                false,
            );
            live.error.set(Some(msg));
            shell.update_agent(id, |a| a.status = AgentStatus::Exited);
            SESSIONS.with(|s| s.borrow_mut().insert(id, live.clone()));
            restore_persisted_walk(shell, id, &live, false);
        }
    }
}

/// Spawns a new, resumed, or forked coding agent session directly over plain
/// OpenSSH (`ssh -T`) asynchronously so the UI never blocks during handshake or spawn.
pub fn start_remote_with_mode(
    shell: Shell,
    id: u64,
    workspace_key: String,
    host: String,
    remote_cwd: String,
    spec: crate::acp::CommandSpec,
    start_mode: crate::acp::SessionStartMode,
) {
    let started_at_ms = nsh_core::time::unix_ms();
    let live = LiveAgent::new(
        workspace_key,
        spec.display.clone(),
        format!("Connecting to {host}…"),
        None,
        false,
        Vec::new(),
        AgentStatus::Starting,
        started_at_ms,
        false,
        false,
    );
    SESSIONS.with(|s| s.borrow_mut().insert(id, live.clone()));
    let task_live = live.clone();
    let expected_gen = live.generation.get();
    live.owner.run(|| {
        spawn(async move {
            let spawn_host = host.clone();
            let spawn_cwd = remote_cwd.clone();
            let program = spec.program.clone();
            let args = spec.args.clone();
            let display = spec.display.clone();
            let res = git::off_thread(move || {
                AcpClient::spawn_ssh_daemon_with_mode(
                    &spawn_host,
                    &spawn_cwd,
                    &program,
                    &args,
                    &display,
                    start_mode,
                )
            })
            .await;
            if task_live.generation.get() != expected_gen {
                if let Ok((client, _)) = res {
                    client.close();
                }
                return;
            }
            match res {
                Ok((client, rx)) => {
                    if let Some(did) = client.daemon_session_id() {
                        let did = did.to_owned();
                        shell.update_agent(id, |a| a.daemon_session_id = Some(did));
                    }
                    let harness = client.resolved_harness().to_owned();
                    let friendly = friendly_agent_name(None, &harness);
                    task_live.supports_steering.set(client.supports_steering());
                    task_live.agent_name.set(friendly.clone());
                    *task_live.client.borrow_mut() = Some(client);
                    shell.update_agent(id, |a| {
                        if !friendly.is_empty() {
                            a.label = friendly.clone();
                        }
                    });
                    spawn_event_loop(shell, id, task_live, expected_gen, rx);
                }
                Err(msg) => {
                    task_live.status.set(AgentStatus::Exited);
                    task_live.error.set(Some(msg));
                    shell.update_agent(id, |a| a.status = AgentStatus::Exited);
                }
            }
        });
    });
}

/// Reattaches tab `id` to a live session still running inside `acpd`, replaying
/// its buffered transcript and live status before resuming event streaming.
pub fn attach(
    shell: Shell,
    id: u64,
    client: Arc<AcpClient>,
    snapshot: AttachedSession,
    rx: crate::acp::EventReceiver,
) {
    let workspace_key = snapshot.cwd.clone();
    attach_with_workspace_key(shell, id, workspace_key, client, snapshot, rx);
}

/// Reattaches tab `id` to a live (local or remote) `acpd` session while binding
/// UI focus/workspace state to `workspace_key` (`remote://<host>/<path>` for remote tabs).
pub fn attach_with_workspace_key(
    shell: Shell,
    id: u64,
    workspace_key: String,
    client: Arc<AcpClient>,
    snapshot: AttachedSession,
    rx: crate::acp::EventReceiver,
) {
    let is_remote = crate::acpd::is_remote_workspace_key(&workspace_key);
    let harness = snapshot.resolved_harness.clone();
    let live = LiveAgent::new(
        workspace_key,
        harness.clone(),
        friendly_agent_name(snapshot.agent_name.as_deref(), &harness),
        Some(client),
        snapshot.supports_steering,
        if is_remote { Vec::new() } else { mcp_servers_for_tab(id, &snapshot.program) },
        AgentStatus::Starting,
        nsh_core::time::unix_ms(),
        true,
        snapshot.status != DaemonStatus::Starting,
    );

    if !is_remote {
        restore_persisted_walk(shell, id, &live, false);
        refresh_parked_count_async(live.clone());
    }

    reconcile_daemon_snapshot(shell, id, &live, snapshot, false);

    SESSIONS.with(|s| s.borrow_mut().insert(id, live.clone()));
    spawn_event_loop(shell, id, live, 1, rx);
}

/// Applies an authoritative `acpd` [`AttachedSession`] snapshot to `live`
/// (used both on initial tab attach and after automatic daemon reconnect).
pub(super) fn reconcile_daemon_snapshot(
    shell: Shell,
    id: u64,
    live: &LiveAgent,
    snapshot: AttachedSession,
    clear_existing: bool,
) {
    if clear_existing {
        live.entries.set(Vec::new());
        live.follow_tail.set(true);
        live.scroll_memory.borrow_mut().reset_transcript();
        live.tool_calls.borrow_mut().clear();
        live.answered_ask_tools.borrow_mut().clear();
        live.active_todo.set(None);
        live.superseded_todos.set(HashSet::new());
        clear_pending_permissions(live);
        clear_pending_elicitations(live, true);
        live.error.set(None);
    }

    live.model.set(snapshot.model.clone());
    live.models.set(snapshot.models.clone());
    live.modes.set(snapshot.modes.clone());
    live.config_options.set(snapshot.config_options.clone());
    live.plan.set(snapshot.plan.clone());
    live.commands.set(snapshot.commands.clone());
    let pending_permissions = snapshot.all_pending_permissions();
    let pending_elicitations = snapshot.all_pending_elicitations();
    live.usage.set(snapshot.usage);
    let restored_queue: Vec<QueuedPrompt> = snapshot
        .queued_prompts
        .into_iter()
        .map(|q| QueuedPrompt {
            id: q.id,
            text: q.text,
            attachments: deserialize_attachments(q.attachments),
            queued_at_ms: q.queued_at_ms,
        })
        .collect();
    live.queued_prompts.set(restored_queue);

    // Replay buffered conversation entries synchronously with no entrance animations.
    for item in snapshot.replay {
        match item {
            ReplayItem::UserPrompt { text, attachments } => {
                finish_assistant(live);
                clear_inferred_background_jobs(live);
                live.turn_had_ask_tool.set(false);
                live.turn_had_elicitation.set(false);
                *live.pending_ask_input.borrow_mut() = None;
                let parsed = deserialize_attachments(attachments);
                let (body, attached, animate_in) = live.owner.run(|| (signal(text), signal(parsed), signal(None)));
                live.entries.update(|list| {
                    list.push(ThreadEntry {
                        key: next_key(),
                        kind: EntryKind::User { text: body, attachments: attached, animate_in },
                    });
                });
            }
            ReplayItem::UserChunk { text } => append_user(live, text),
            ReplayItem::Thought { text } => append_thought(live, text),
            ReplayItem::Assistant { text } => append_assistant(live, text),
            ReplayItem::ToolCall { data: tc } => {
                if snapshot.status == DaemonStatus::Running
                    && tc.status == ToolStatus::Completed
                    && is_ask_tool(tc.name.as_deref(), &tc.title)
                {
                    live.answered_ask_tools.borrow_mut().insert(tc.id.clone());
                }
                apply_event(shell, id, live, AcpEvent::ToolCall(tc));
            }
            ReplayItem::TurnDone { stop_reason, error } => {
                finish_assistant(live);
                let cancelled = is_cancelled_stop_reason(stop_reason.as_deref());
                let terminal = if cancelled {
                    ToolStatus::Cancelled
                } else if error.is_some() {
                    ToolStatus::Failed
                } else {
                    ToolStatus::Completed
                };
                settle_running_tools(live, terminal);
                clear_inferred_background_jobs(live);
                live.turn_had_ask_tool.set(false);
                live.turn_had_elicitation.set(false);
                *live.pending_ask_input.borrow_mut() = None;
            }
        }
    }

    let final_status = match snapshot.status {
        DaemonStatus::Starting => AgentStatus::Starting,
        DaemonStatus::Idle => {
            finish_assistant(live);
            settle_running_tools(live, ToolStatus::Completed);
            clear_inferred_background_jobs(live);
            AgentStatus::Idle
        }
        DaemonStatus::Running => AgentStatus::Running,
        DaemonStatus::Permission => AgentStatus::Permission,
        DaemonStatus::Exited => {
            finish_assistant(live);
            settle_running_tools(live, ToolStatus::Failed);
            clear_all_background_jobs(live);
            AgentStatus::Exited
        }
    };
    live.status.set(final_status);
    if final_status != AgentStatus::Exited {
        for bg in snapshot.background_jobs {
            apply_background_job_update(live, bg);
        }
    }
    if let Some(err) = snapshot.last_error {
        record_mcp_auth_from_text(live, &err);
        live.error.set(Some(err));
    }
    if let Some(sig) = snapshot.last_outage {
        live.outage.session_notice.set(Some(sig));
    } else if let Some(sig) = live.error.with_untracked(|e| e.as_deref().and_then(outage::classify_error_text)) {
        live.outage.session_notice.set(Some(sig));
    }
    if final_status == AgentStatus::Exited && live.error.with_untracked(Option::is_none) {
        let detail = snapshot.exit_stderr.trim();
        if !detail.is_empty() {
            live.error.set(Some(format!("Process exited ({}) — {detail}", exit_label(snapshot.exit_code))));
        } else if snapshot.exit_code.is_some_and(|c| c != 0) {
            live.error.set(Some(format!("Process exited with status {}", exit_label(snapshot.exit_code))));
        }
    }
    for perm in pending_permissions {
        apply_event(shell, id, live, AcpEvent::PermissionRequest(perm));
    }
    for elic in pending_elicitations {
        apply_event(shell, id, live, AcpEvent::ElicitationRequest(elic));
    }

    let last_prompt = live.entries.with_untracked(|list| {
        list.iter().rev().find_map(|e| match e.kind {
            EntryKind::User { text, .. } => text.with_untracked(|s| prompt_preview(s)),
            _ => None,
        })
    });
    let daemon_id = snapshot.daemon_id;
    let acp_session_id = snapshot.acp_session_id;
    let title = snapshot.title;
    let agent_reported_name = snapshot.agent_name;
    let model_name = snapshot.model;
    shell.update_agent(id, |a| {
        a.status = final_status;
        a.daemon_session_id = Some(daemon_id);
        if acp_session_id.is_some() {
            a.session_id = acp_session_id;
        }
        a.model = model_name;
        if let Some(t) = title.filter(|s| !s.is_empty()) {
            a.label = t;
        } else if let Some(n) = agent_reported_name.filter(|s| !s.is_empty()) {
            a.label = n;
        }
        if last_prompt.is_some() {
            a.prompt = last_prompt;
        }
    });
}

pub(super) fn spawn_event_loop(
    shell: Shell,
    id: u64,
    live: LiveAgent,
    generation: u64,
    mut rx: crate::acp::EventReceiver,
) {
    let batcher = StreamBatcher::new(shell, id, live.clone(), generation);
    let owner = live.owner;
    owner.run(|| {
        spawn(async move {
            while let Some(first) = rx.recv().await {
                if !batcher.is_current() {
                    break;
                }
                // Coalesce all signal writes from one drained burst into a single reactive
                // flush so intermediate add -> keep -> remove transitions cannot queue
                // stale `Kept` patches in `nsh-core`'s `each()` reconciler before drain.
                let stale = batch(|| {
                    ingest_event(shell, id, &live, &batcher, first);
                    while let Ok(next) = rx.try_recv() {
                        if !batcher.is_current() {
                            return true;
                        }
                        ingest_event(shell, id, &live, &batcher, next);
                    }
                    batcher.flush_or_schedule();
                    false
                });
                if stale {
                    return;
                }
            }
            if batcher.is_current() {
                batcher.flush_all();
            }
        });
    });
}

/// Attempts to automatically reattach a daemon-backed tab after `acpd.sock` drops,
/// using exponential backoff before surfacing a reload notice if the session is gone.
pub(super) fn start_daemon_reconnect(shell: Shell, id: u64, live: &LiveAgent) {
    if live.status.get_untracked() == AgentStatus::Exited {
        return;
    }
    let Some((daemon_id, target)) = live
        .client()
        .and_then(|c| c.daemon_session_id().map(|did| (did.to_owned(), c.host())))
    else {
        return;
    };
    let expected_gen = live.generation.get();
    live.parked_overlay
        .set(Some(ParkedOverlay::Notice(if target.is_local() {
            "Reconnecting to agent daemon…".into()
        } else {
            format!("Reconnecting to {}…", target.display_name())
        })));
    let task_live = live.clone();
    live.owner.run(|| {
        spawn(async move {
            let delays_ms = [200u64, 400, 800, 1500, 2000];
            for delay in delays_ms {
                git::off_thread(move || std::thread::sleep(Duration::from_millis(delay))).await;
                if task_live.generation.get() != expected_gen
                    || task_live.status.get_untracked() == AgentStatus::Exited
                {
                    return;
                }
                let did = daemon_id.clone();
                let tgt = target.clone();
                let res = git::off_thread(move || AcpClient::attach_daemon_on_target(&tgt, &did)).await;
                if task_live.generation.get() != expected_gen {
                    return;
                }
                match res {
                    Ok((new_client, snapshot, new_rx)) => {
                        let next_gen = expected_gen + 1;
                        task_live.generation.set(next_gen);
                        *task_live.client.borrow_mut() = Some(new_client);
                        task_live.parked_overlay.set(None);
                        reconcile_daemon_snapshot(shell, id, &task_live, snapshot, true);
                        spawn_event_loop(shell, id, task_live, next_gen, new_rx);
                        return;
                    }
                    Err(e) if e.contains("no session") => {
                        task_live.parked_overlay.set(Some(ParkedOverlay::Notice(
                            "Agent daemon restarted — run @rivet/reload to resume this session.".into(),
                        )));
                        return;
                    }
                    Err(_) => {}
                }
            }
            if task_live.generation.get() == expected_gen {
                task_live.parked_overlay.set(Some(ParkedOverlay::Notice(
                    "Could not reconnect to agent daemon — run @rivet/reload to resume.".into(),
                )));
            }
        });
    });
}

/// Attaches a Rivet note to ACP tab `id`'s composer with an inline `[Note: <name>]`
/// tag (inserted into the active/last-focused semantic block body when inside a
/// non-secret block, otherwise the trailing text segment) and a 40×40 icon
/// attachment tile below the input.
pub fn attach_note(id: u64, name: &str, text: &str) -> bool {
    let Some(live) = SESSIONS.with(|s| s.borrow().get(&id).cloned()) else {
        return false;
    };
    attach_note_to_live(&live, name, text);
    true
}

pub(super) fn attach_note_to_live(live: &LiveAgent, name: &str, text: &str) {
    let name = name.trim();
    let name = if name.is_empty() { "note" } else { name };
    let tag = format!("[Note: {name}]");
    let content = text.trim_end().to_owned();
    let mut updated_existing = false;
    live.attachments.update(|list| {
        if let Some(existing) = list.iter_mut().find(|a| a.tag == tag) {
            existing.kind = AttachmentKind::Note { name: name.to_owned(), content: content.clone() };
            updated_existing = true;
        } else {
            list.push(Attachment {
                id: next_key(),
                tag: tag.clone(),
                kind: AttachmentKind::Note { name: name.to_owned(), content: content.clone() },
            });
        }
    });
    if !updated_existing || !composer_contains_untracked(live, &tag) {
        if let Some((seg_id, slot, target_sig)) = composer_note_target_signal(live) {
            target_sig.update(|d| insert_tag_at_end(d, &tag));
            request_slot_focus(live, seg_id, slot, None);
        }
    }
}

/// Programmatically sends `text` as a user prompt to ACP tab `id` (used by MCP).
/// If the agent is currently busy or starting, the prompt is queued FIFO and
/// dispatched automatically once the current turn finishes.
pub fn send_prompt(shell: Shell, id: u64, text: &str) -> Result<(), String> {
    let live = SESSIONS.with(|s| s.borrow().get(&id).cloned()).ok_or_else(|| "Agent session is closed".to_owned())?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("Prompt text is empty".into());
    }
    match live.status.get_untracked() {
        AgentStatus::Idle => send_prompt_with_attachments(shell, id, trimmed, Vec::new()),
        AgentStatus::Running if can_auto_dispatch_background_prompt(&live) => {
            dispatch_prompt_during_background_job(shell, id, &live, trimmed.to_owned(), Vec::new());
            Ok(())
        }
        AgentStatus::Starting | AgentStatus::Running | AgentStatus::Permission => {
            enqueue_prompt(&live, trimmed.to_owned(), Vec::new());
            Ok(())
        }
        AgentStatus::Exited => Err("Agent session has exited".into()),
    }
}

pub(super) fn enqueue_prompt(live: &LiveAgent, text: String, attachments: Vec<Attachment>) {
    let _ = enqueue_prompt_returning_id(live, text, attachments);
}

pub(super) fn enqueue_prompt_returning_id(
    live: &LiveAgent,
    text: String,
    attachments: Vec<Attachment>,
) -> Option<u64> {
    let raw_trimmed = text.trim();
    if raw_trimmed.is_empty() && attachments.is_empty() {
        return None;
    }
    let trimmed = match redact_secrets_in_prompt(raw_trimmed) {
        Ok(scrubbed) => scrubbed,
        Err(e) => {
            live.error.set(Some(e));
            return None;
        }
    };
    let blocks = build_prompt_blocks_for_cwd(&trimmed, &attachments, Some(&live.cwd));
    let attachments_json = serialize_attachments(&attachments);
    let queued_id = next_key();
    let queued_at_ms = nsh_core::time::unix_ms();
    let item = QueuedPrompt {
        id: queued_id,
        text: trimmed.clone(),
        attachments,
        queued_at_ms,
    };
    live.queued_prompts.update(|q| q.push(item));
    if let Some(client) = live.client() {
        if let Err(e) = client.enqueue_prompt(&DaemonQueuedPrompt {
            id: queued_id,
            text: trimmed,
            attachments: attachments_json,
            blocks,
            queued_at_ms,
        }) {
            live.queued_prompts.update(|q| q.retain(|i| i.id != queued_id));
            live.error.set(Some(e));
            return None;
        }
    }
    Some(queued_id)
}

/// Dispatches a user prompt immediately while the session is waiting on a
/// background job, using native steering when supported or interrupt+dispatch
/// otherwise so the user never has to click "Steer" or "Force".
pub(super) fn dispatch_prompt_during_background_job(
    shell: Shell,
    id: u64,
    live: &LiveAgent,
    text: String,
    attachments: Vec<Attachment>,
) -> bool {
    let mode = if live.supports_steering.get_untracked() {
        QueueForceMode::Steer
    } else {
        QueueForceMode::Interrupt
    };
    let Some(queued_id) = enqueue_prompt_returning_id(live, text, attachments) else {
        return false;
    };
    force_dispatch_queued(shell, id, live, queued_id, mode);
    true
}

pub(super) fn clear_nav_if_queued_removed(live: &LiveAgent, removed_id: u64) {
    if matches!(
        live.prompt_nav.get_untracked(),
        Some(PromptNav::Queued { queued_id, .. }) if queued_id == removed_id
    ) {
        live.prompt_nav.set(None);
    }
}

pub(super) fn remove_queued_prompt(live: &LiveAgent, queued_id: u64) {
    live.queued_prompts.update(|q| q.retain(|item| item.id != queued_id));
    clear_nav_if_queued_removed(live, queued_id);
    if let Some(client) = live.client() {
        client.remove_queued_prompt(queued_id);
    }
}


pub fn close(id: u64) {
    if let Some(live) = SESSIONS.with(|s| s.borrow_mut().remove(&id)) {
        live.generation.set(live.generation.get().wrapping_add(1));
        if let Some(client) = live.client.borrow_mut().take() {
            client.close();
        }
        live.owner.dispose();
    }
}


pub(super) fn ingest_event(shell: Shell, id: u64, live: &LiveAgent, batcher: &StreamBatcher, event: AcpEvent) {
    let is_non_empty_replay = match &event {
        AcpEvent::UserChunk(s) | AcpEvent::TextChunk(s) | AcpEvent::ThoughtChunk(s) => !s.is_empty(),
        AcpEvent::ToolCall(_) => true,
        _ => false,
    };
    if is_non_empty_replay {
        let should_clear = {
            let mut guard = live.pending_reload.borrow_mut();
            match guard.as_mut() {
                Some(pending) if !pending.cleared_entries => {
                    pending.cleared_entries = true;
                    true
                }
                _ => false,
            }
        };
        if should_clear {
            clear_transcript_for_reload(live);
        }
    }
    match &event {
        AcpEvent::TextChunk(s) | AcpEvent::ThoughtChunk(s) if !s.is_empty() => {
            touch_model_activity(live, true);
        }
        AcpEvent::ToolCall(_) | AcpEvent::ToolCallUpdate(_) => {
            touch_model_activity(live, true);
        }
        AcpEvent::PermissionRequest(_) | AcpEvent::ElicitationRequest(_) => {
            touch_model_activity(live, false);
        }
        AcpEvent::BackgroundJob(_) => {
            live.outage.last_activity_ms.set(nsh_core::time::unix_ms());
            if live.outage.unresponsive_secs.get_untracked().is_some() {
                live.outage.unresponsive_secs.set(None);
            }
        }
        _ => {}
    }
    match event {
        AcpEvent::TextChunk(chunk) => batcher.push_text(chunk),
        AcpEvent::ThoughtChunk(chunk) => batcher.push_thought(chunk),
        AcpEvent::UserChunk(chunk) => batcher.push_user(chunk),
        AcpEvent::ToolCall(tc) => batcher.push_tool(tc),
        AcpEvent::TurnDone { stop_reason, error } => batcher.push_turn_done(stop_reason, error),
        other @ (AcpEvent::Ready { .. }
        | AcpEvent::Exited { .. }
        | AcpEvent::DaemonDisconnected
        | AcpEvent::QueuedPromptDispatched { .. }
        | AcpEvent::SteerCompleted { .. }) => {
            batch(|| {
                batcher.flush_all();
                apply_event(shell, id, live, other);
            });
        }
        other => apply_event(shell, id, live, other),
    }
}

pub(super) fn tool_icon_untracked(tool: ToolSignals) -> ToolIcon {
    let name = tool.name.get_untracked();
    let kind = tool.kind.get_untracked();
    let title = tool.title.get_untracked();
    ToolIcon::resolve(name.as_deref(), kind.as_deref(), &title)
}

/// Returns whether a TODO tool call should remain anchored at the top of the
/// composer (true while it has open items or is still running, false once all
/// items are complete or the tool was cancelled without a live checklist).
pub(super) fn todo_snapshot_is_active(status: ToolStatus, snap: Option<&TodoSnapshot>) -> bool {
    if let Some(s) = snap {
        if s.all_complete() {
            return false;
        }
        return status != ToolStatus::Cancelled;
    }
    job_is_running(status)
}

pub(super) fn todo_tool_snapshot_untracked(tool: ToolSignals) -> Option<TodoSnapshot> {
    let out = tool.output.get_untracked();
    tool.raw_input.with_untracked(|raw| parse_todo_snapshot(&out, raw.as_ref()))
}

pub(super) fn is_todo_tool_anchored(tool: ToolSignals) -> bool {
    let status = tool.status.get();
    let out = tool.output.get();
    let snap = tool.raw_input.with(|raw| parse_todo_snapshot(&out, raw.as_ref()));
    todo_snapshot_is_active(status, snap.as_ref())
}

pub(super) fn is_todo_tool_anchored_untracked(tool: ToolSignals) -> bool {
    let status = tool.status.get_untracked();
    let snap = todo_tool_snapshot_untracked(tool);
    todo_snapshot_is_active(status, snap.as_ref())
}

pub(super) fn is_todo_hidden_inline(
    tool: ToolSignals,
    active_todo: Option<ToolSignals>,
    superseded_todos: Signal<HashSet<u64>>,
) -> bool {
    if !tool_icon_of(tool).is_todo() {
        return false;
    }
    if superseded_todos.with(|set| set.contains(&tool.key)) {
        return true;
    }
    active_todo == Some(tool) && is_todo_tool_anchored(tool)
}

/// Keeps the newest todo card focused, anchors it at the top of the composer
/// while incomplete, and marks superseded incomplete snapshots hidden inline
/// while preserving previously completed TODO cards in the transcript.
pub(super) fn focus_latest_todo_card(live: &LiveAgent, latest: ToolSignals) {
    if !tool_icon_untracked(latest).is_todo() {
        return;
    }
    let others: Vec<ToolSignals> = live
        .tool_calls
        .borrow()
        .values()
        .copied()
        .filter(|t| t.key != latest.key && tool_icon_untracked(*t).is_todo())
        .collect();
    for prev in &others {
        prev.expanded.set(false);
    }
    latest.expanded.set(true);

    // Don't let a failed/cancelled todo call with no parseable checklist clobber an active anchored todo.
    let latest_status = latest.status.get_untracked();
    let latest_snap = todo_tool_snapshot_untracked(latest);
    if matches!(latest_status, ToolStatus::Failed | ToolStatus::Cancelled) && latest_snap.is_none() {
        return;
    }

    let starting_fresh = match live.active_todo.get_untracked() {
        None => true,
        Some(prev) if prev.key != latest.key => {
            let prev_complete = todo_tool_snapshot_untracked(prev).is_some_and(|s| s.all_complete());
            if !prev_complete {
                live.superseded_todos.update(|set| {
                    set.insert(prev.key);
                });
            }
            prev_complete
        }
        Some(_) => false,
    };
    if starting_fresh {
        live.active_todo_expanded.set(true);
    }
    live.active_todo.set(Some(latest));
}

pub(super) fn reveal_tool(live: &LiveAgent, tool: ToolSignals, animate_at_ms: Option<f64>) {
    finish_assistant(live);
    tool.animate_in.set(animate_at_ms);
    focus_latest_todo_card(live, tool);
    let last_group = live.entries.with_untracked(|list| match list.last().map(|e| e.kind) {
        Some(EntryKind::ToolGroup(g)) => Some(g),
        _ => None,
    });
    if let Some(group) = last_group {
        group.tools.update(|t| t.push(tool));
    } else {
        let group = live.owner.run(|| ToolGroupSignals {
            tools: signal(vec![tool]),
            selected: signal(None),
        });
        live.entries.update(|list| {
            list.push(ThreadEntry { key: next_key(), kind: EntryKind::ToolGroup(group) });
        });
    }
}

pub(super) fn is_cancelled_stop_reason(stop_reason: Option<&str>) -> bool {
    matches!(stop_reason, Some("cancelled" | "canceled"))
}

pub(super) fn settle_running_tools(live: &LiveAgent, terminal: ToolStatus) -> Vec<(String, ToolSignals)> {
    let tools: Vec<(String, ToolSignals)> = live
        .tool_calls
        .borrow()
        .iter()
        .map(|(id, &tool)| (id.clone(), tool))
        .collect();
    let mut settled = Vec::new();
    for (id, tool) in tools {
        if job_is_running(tool.status.get_untracked()) {
            tool.status.set(terminal);
            settled.push((id, tool));
        }
    }
    settled
}

pub(super) fn maybe_refresh_pr_for_tool(shell: Shell, live: &LiveAgent, tool_id: &str, tool: ToolSignals) {
    if live.status.get_untracked() == AgentStatus::Starting {
        return;
    }
    if tool.status.get_untracked() != ToolStatus::Completed {
        return;
    }
    if live.pr_refreshed_tools.borrow().contains(tool_id) {
        return;
    }
    let name = tool.name.get_untracked();
    let kind = tool.kind.get_untracked();
    let title = tool.title.get_untracked();
    let raw_input = tool.raw_input.get_untracked();
    let output = tool.output.get_untracked();
    if !crate::acp::tool_indicates_pr_change(name.as_deref(), kind.as_deref(), &title, raw_input.as_ref(), &output) {
        return;
    }
    live.pr_refreshed_tools.borrow_mut().insert(tool_id.to_owned());
    live.turn_pr_refreshed.set(true);
    shell.refresh_pr(live.cwd.clone());
    if let Some(extra_cwd) = crate::acp::tool_raw_input_cwd(raw_input.as_ref()) {
        if extra_cwd != live.cwd && Path::new(&extra_cwd).is_dir() {
            shell.refresh_pr(extra_cwd);
        }
    }
}

pub(super) fn turn_assistant_mentions_pr_url(live: &LiveAgent) -> bool {
    live.entries.with_untracked(|list| {
        let start = list
            .iter()
            .rposition(|e| matches!(e.kind, EntryKind::User { .. }))
            .map_or(0, |idx| idx + 1);
        list[start..].iter().any(|e| match e.kind {
            EntryKind::Assistant { text, .. } => text.with_untracked(|s| crate::acp::contains_github_pr_url(s)),
            _ => false,
        })
    })
}

pub(super) fn update_tool_status(tool: ToolSignals, next: ToolStatus) {
    if tool.status.get_untracked() != ToolStatus::Cancelled || !job_is_running(next) {
        tool.status.set(next);
    }
}

pub(super) fn record_turn_edited_file(live: &LiveAgent, raw_path: &str) {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return;
    }
    let rel = Path::new(trimmed)
        .strip_prefix(&live.cwd)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| trimmed.trim_start_matches("./").to_owned());
    if rel.is_empty() {
        return;
    }
    let mut list = live.turn_edited_files.borrow_mut();
    if !list.iter().any(|p| p == &rel) {
        list.push(rel);
    }
}

/// Opens a new agent tab forked from tab `id`'s active ACP session when supported.
pub(super) fn fork_session_tab(shell: Shell, id: u64, live: &LiveAgent) {
    let Some(tab) = shell.agent(id) else {
        return;
    };
    let Some(sid) = tab.session_id.filter(|s| !s.is_empty()) else {
        live.error.set(Some("Cannot fork before the session is ready".into()));
        return;
    };
    if let Some((host, key_path)) = crate::acpd::parse_remote_workspace_key(&tab.cwd) {
        let remote_cwd = crate::remote::remote_path_from_key_path(key_path).to_owned();
        let spec = if tab.program.trim().is_empty() {
            let mut s = shell.remote_agent_spec(host);
            s.label = format!("{} (fork)", tab.label);
            s
        } else {
            crate::acp::CommandSpec {
                program: tab.program,
                args: tab.args,
                label: format!("{} (fork)", tab.label),
                display: tab.command,
            }
        };
        shell.open_remote_agent_with_mode(
            host.to_owned(),
            remote_cwd,
            spec,
            crate::acp::SessionStartMode::Fork(sid),
        );
        return;
    }
    let spec = crate::acp::CommandSpec {
        program: tab.program,
        args: tab.args,
        label: format!("{} (fork)", tab.label),
        display: tab.command,
    };
    shell.open_agent_with_mode(tab.cwd, spec, crate::acp::SessionStartMode::Fork(sid));
}

pub(super) fn apply_turn_done(shell: Shell, id: u64, live: &LiveAgent, stop_reason: Option<String>, error: Option<String>) {
    finish_assistant(live);
    clear_pending_permissions(live);
    clear_pending_elicitations(live, false);
    let had_ask = live.turn_had_ask_tool.replace(false);
    live.turn_had_elicitation.set(false);
    let raw_ask = live.pending_ask_input.borrow_mut().take();
    let cancelled = is_cancelled_stop_reason(stop_reason.as_deref());
    let had_error = error.is_some();
    let terminal_tool_status = if cancelled {
        ToolStatus::Cancelled
    } else if had_error {
        ToolStatus::Failed
    } else {
        ToolStatus::Completed
    };
    let settled = settle_running_tools(live, terminal_tool_status);
    let was_replaying = live.status.get_untracked() == AgentStatus::Starting;
    if !was_replaying && terminal_tool_status == ToolStatus::Completed {
        for (tool_id, tool) in settled {
            maybe_refresh_pr_for_tool(shell, live, &tool_id, tool);
        }
        if !live.turn_pr_refreshed.get() && turn_assistant_mentions_pr_url(live) {
            live.turn_pr_refreshed.set(true);
            shell.refresh_pr(live.cwd.clone());
        }
    }
    live.turn_pr_refreshed.set(false);
    live.activity_status.set(None);
    clear_inferred_background_jobs(live);

    // Stamp TurnMeta onto the turn's last settled Assistant row (duration, tokens/cost, edited files).
    let started = live.turn_started_at_ms.take();
    let turn_usage = live.last_turn_usage.borrow_mut().take();
    let edited_files = std::mem::take(&mut *live.turn_edited_files.borrow_mut());
    if !was_replaying {
        let wall_ms = started.map(|s| (nsh_core::time::unix_ms() - s).max(0.0) as u64);
        let duration_ms = turn_usage.and_then(|u| u.duration_ms).or(wall_ms).filter(|&ms| ms >= 100);
        let input_tokens = turn_usage.and_then(|u| u.input_tokens);
        let output_tokens = turn_usage.and_then(|u| u.output_tokens);
        let cost_usd = turn_usage.and_then(|u| u.cost_usd).filter(|&c| c > 0.0);
        if duration_ms.is_some()
            || input_tokens.is_some()
            || output_tokens.is_some()
            || cost_usd.is_some()
            || !edited_files.is_empty()
        {
            let target_meta = live.entries.with_untracked(|list| {
                for entry in list.iter().rev() {
                    match entry.kind {
                        EntryKind::Assistant { turn_meta, .. } => return Some(turn_meta),
                        EntryKind::User { .. } => return None,
                        _ => {}
                    }
                }
                None
            });
            if let Some(meta_sig) = target_meta {
                meta_sig.set(Some(TurnMeta {
                    duration_ms,
                    input_tokens,
                    output_tokens,
                    cost_usd,
                    edited_files,
                }));
            }
        }
    }
    let has_queued = !live.queued_prompts.with_untracked(Vec::is_empty);
    touch_model_activity(live, error.is_none());
    if let Some(msg) = error {
        record_mcp_auth_from_text(live, &msg);
        if let Some(sig) = outage::classify_error_text(&msg) {
            record_session_outage(live, sig);
        }
        live.error.set(Some(msg));
    } else if !cancelled {
        let latest_assistant_text = live.entries.with_untracked(|list| {
            for entry in list.iter().rev() {
                match entry.kind {
                    EntryKind::Assistant { text, .. } => return Some(text.get_untracked()),
                    EntryKind::User { .. } => return None,
                    _ => {}
                }
            }
            None
        });
        settle_in_flight_mcp_auth(live, latest_assistant_text.as_deref());
        if !has_queued && live.question.with_untracked(Option::is_none) {
            if let Some(questions) = extract_turn_questions(live, raw_ask.as_ref(), had_ask) {
                live.question.set(Some(QuestionPrompt::new(QuestionSource::ReplyPrompt, questions)));
            }
        }
    }
    if !was_replaying {
        if let Some(queue_path) = live.pending_queue_clear.borrow_mut().take() {
            if !had_error && !cancelled {
                if let Err(err) = parked_queue::delete_file(&queue_path) {
                    live.error.set(Some(err));
                }
                refresh_parked_count_async(live.clone());
            }
        }
    }
    if live.status.get_untracked() != AgentStatus::Exited {
        live.status.set(AgentStatus::Idle);
        shell.update_agent(id, |a| a.status = AgentStatus::Idle);
        let force = live.force_dispatch_on_cancel.replace(false);
        if (force || (!had_error && !cancelled))
            && live.local_steering_in_flight.borrow().is_empty()
            && !live.client().is_some_and(|c| c.is_daemon())
        {
            dispatch_next_queued(shell, id, live);
        }
    }
}

pub(super) fn finish_assistant(live: &LiveAgent) {
    let last_kind = live.entries.with_untracked(|list| list.last().map(|e| e.kind));
    match last_kind {
        Some(EntryKind::Assistant { text, streaming, .. }) => {
            if streaming.get_untracked() {
                streaming.set(false);
                let body = text.with_untracked(|s| might_contain_mcp_auth_notice(s).then(|| s.clone()));
                if let Some(body) = body {
                    record_mcp_auth_from_text(live, &body);
                }
            }
        }
        Some(EntryKind::Thought {
            streaming,
            started_at_ms,
            duration_ms,
            ..
        }) => {
            if streaming.get_untracked() {
                streaming.set(false);
            }
            if duration_ms.get_untracked().is_none() && started_at_ms > 0.0 {
                let elapsed = (nsh_core::time::unix_ms() - started_at_ms).max(0.0) as u64;
                if elapsed >= 100 {
                    duration_ms.set(Some(elapsed));
                }
            }
        }
        _ => {}
    }
}

pub(super) fn append_user(live: &LiveAgent, chunk: String) {
    let existing = live.entries.with_untracked(|list| match list.last().map(|e| e.kind) {
        Some(EntryKind::User { text, .. }) => Some(text),
        _ => None,
    });
    if let Some(text) = existing {
        text.update(|s| s.push_str(&chunk));
    } else {
        finish_assistant(live);
        let (text, attachments, animate_in) = live.owner.run(|| (signal(chunk), signal(Vec::new()), signal(None)));
        live.entries.update(|list| {
            list.push(ThreadEntry { key: next_key(), kind: EntryKind::User { text, attachments, animate_in } });
        });
    }
}

pub(super) fn append_assistant(live: &LiveAgent, chunk: String) {
    let existing = live.entries.with_untracked(|list| match list.last().map(|e| e.kind) {
        Some(EntryKind::Assistant { text, streaming, .. }) => Some((text, streaming)),
        _ => None,
    });
    let text_sig = if let Some((text, streaming)) = existing {
        if !streaming.get_untracked() {
            streaming.set(true);
        }
        text.update(|s| s.push_str(&chunk));
        text
    } else {
        finish_assistant(live);
        let (text, streaming, turn_meta) = live.owner.run(|| (signal(chunk), signal(true), signal(None)));
        live.entries.update(|list| {
            list.push(ThreadEntry {
                key: next_key(),
                kind: EntryKind::Assistant { text, streaming, turn_meta },
            });
        });
        text
    };
    let scan = text_sig.with_untracked(|s| {
        (s.len() <= 4096 && might_contain_mcp_auth_notice(s)).then(|| s.clone())
    });
    if let Some(body) = scan {
        record_mcp_auth_from_text(live, &body);
    }
}

pub(super) fn append_thought(live: &LiveAgent, chunk: String) {
    let existing = live.entries.with_untracked(|list| match list.last().map(|e| e.kind) {
        Some(EntryKind::Thought { text, streaming, .. }) => Some((text, streaming)),
        _ => None,
    });
    if let Some((text, streaming)) = existing {
        if !streaming.get_untracked() {
            streaming.set(true);
        }
        text.update(|s| s.push_str(&chunk));
    } else {
        finish_assistant(live);
        let started_at_ms = nsh_core::time::unix_ms();
        let (text, streaming, expanded, duration_ms) = live
            .owner
            .run(|| (signal(chunk), signal(true), signal(true), signal(None)));
        live.entries.update(|list| {
            list.push(ThreadEntry {
                key: next_key(),
                kind: EntryKind::Thought {
                    text,
                    streaming,
                    expanded,
                    started_at_ms,
                    duration_ms,
                },
            });
        });
    }
}

pub(super) fn clear_live_usage_size(live: &LiveAgent) {
    live.usage.update(|cur| {
        if let Some(u) = cur.as_mut() {
            u.size = None;
        }
    });
}

pub(super) fn apply_event(shell: Shell, id: u64, live: &LiveAgent, event: AcpEvent) {
    match event {
        AcpEvent::Ready { session_id, agent_name, model, models, modes } => {
            let pending_reload = live.pending_reload.borrow_mut().take();
            let reload_fresh_fallback = pending_reload
                .as_ref()
                .and_then(|p| p.previous_session_id.as_deref())
                .is_some_and(|prev| prev != session_id.as_str());
            if let Some(ref pending) = pending_reload {
                if reload_fresh_fallback {
                    if !pending.cleared_entries {
                        clear_transcript_for_reload(live);
                        shell.update_agent(id, |a| a.prompt = None);
                    }
                    if !pending.received_usage {
                        live.usage.set(None);
                    }
                }
            }
            finish_assistant(live);
            settle_running_tools(live, ToolStatus::Completed);
            clear_pending_permissions(live);
            clear_pending_elicitations(live, false);
            live.turn_had_ask_tool.set(false);
            live.turn_had_elicitation.set(false);
            live.turn_pr_refreshed.set(false);
            live.turn_started_at_ms.set(Some(nsh_core::time::unix_ms()));
            live.turn_edited_files.borrow_mut().clear();
            *live.last_turn_usage.borrow_mut() = None;
            *live.pending_ask_input.borrow_mut() = None;
            clear_all_background_jobs(live);
            touch_model_activity(live, true);
            live.status.set(AgentStatus::Idle);
            if let Some(client) = live.client() {
                live.supports_steering.set(client.refresh_supports_steering());
            }
            let prev_model = live.model.get_untracked();
            let prev_model_id = live.models.with_untracked(|cur| {
                cur.as_ref().map(|m| m.current_id.clone()).filter(|s| !s.is_empty())
            });
            let model_changed = (prev_model.as_deref().is_some() && model.as_deref().is_some() && prev_model != model)
                || (prev_model_id.as_deref().is_some()
                    && models
                        .as_ref()
                        .map(|m| m.current_id.as_str())
                        .filter(|s| !s.is_empty())
                        .is_some_and(|next_id| prev_model_id.as_deref() != Some(next_id)));
            if model_changed && !pending_reload.as_ref().is_some_and(|p| p.received_usage) {
                clear_live_usage_size(live);
            }
            live.model.set(model.clone());
            live.models.set(models.clone());
            live.modes.set(modes.clone());
            live.agent_name.set(friendly_agent_name(agent_name.as_deref(), &live.harness));
            if let Some(ref pending) = pending_reload {
                if let (Some(prev_mode), Some(m)) = (pending.previous_mode.as_deref(), modes.as_ref()) {
                    if let Some(opt) = m.available.iter().find(|o| o.id == prev_mode) {
                        if opt.id != m.current_id {
                            set_mode(live, &opt.id);
                        }
                    }
                }
                let n = pending.mcp_count;
                let noun = if n == 1 { "MCP server" } else { "MCP servers" };
                let notice = match (pending.resumed, reload_fresh_fallback) {
                    (true, false) => format!("Resumed session ({n} {noun})"),
                    (true, true) => format!("Could not resume; started a fresh session ({n} {noun})"),
                    (false, false) => format!("Reloaded session ({n} {noun})"),
                    (false, true) => format!("Reloaded as fresh session ({n} {noun})"),
                };
                live.parked_overlay.set(Some(ParkedOverlay::Notice(notice)));
            }
            if !live.applied_default_mode.replace(true) {
                if let Some(m) = modes.as_ref() {
                    let configured = shell.settings.with_untracked(|s| crate::acp::default_mode_for(s, &live.harness));
                    if let Some(target) = configured {
                        let matched = m
                            .available
                            .iter()
                            .find(|opt| opt.id == target)
                            .or_else(|| {
                                m.available.iter().find(|opt| {
                                    opt.id.eq_ignore_ascii_case(&target) || opt.name.eq_ignore_ascii_case(&target)
                                })
                            });
                        if let Some(opt) = matched {
                            if opt.id != m.current_id {
                                set_mode(live, &opt.id);
                            }
                        }
                    }
                }
            }
            let replayed_prompt = live.entries.with_untracked(|list| {
                list.iter().rev().find_map(|e| match e.kind {
                    EntryKind::User { text, .. } => text.with_untracked(|s| prompt_preview(s)),
                    _ => None,
                })
            });
            let prev_session_id = shell
                .agent(id)
                .and_then(|a| a.session_id)
                .filter(|s| !s.is_empty());
            let session_changed = reload_fresh_fallback
                || prev_session_id
                    .as_deref()
                    .is_some_and(|prev| prev != session_id.as_str());
            shell.update_agent(id, |a| {
                a.status = AgentStatus::Idle;
                a.session_id = Some(session_id);
                a.model = model;
                if let Some(name) = agent_name.filter(|n| !n.is_empty()) {
                    a.label = name;
                }
                if a.prompt.is_none() {
                    a.prompt = replayed_prompt;
                }
            });
            if live.parked_walk.with_untracked(Option::is_some) {
                if session_changed {
                    live.parked_walk.update(|w| {
                        if let Some(state) = w.as_mut() {
                            state.from_paste = true;
                            state.last_sent_cursor = None;
                        }
                    });
                }
                persist_active_walk(shell, id, live);
            } else {
                restore_persisted_walk(shell, id, live, false);
            }
            if !live.client().is_some_and(|c| c.is_daemon()) {
                dispatch_next_queued(shell, id, live);
            }
        }
        AcpEvent::Title(title) => {
            shell.update_agent(id, |a| a.label = title);
        }
        AcpEvent::Model(m) => {
            if live.model.with_untracked(|prev| prev.as_deref().is_some_and(|p| p != m)) {
                clear_live_usage_size(live);
            }
            live.model.set(Some(m.clone()));
            shell.update_agent(id, |a| a.model = Some(m));
        }
        AcpEvent::Models(m) => {
            let prev_id = live.models.with_untracked(|cur| {
                cur.as_ref().map(|sm| sm.current_id.clone()).filter(|s| !s.is_empty())
            });
            let display = m.current_name().map(str::to_owned);
            let id_changed = prev_id.as_deref().is_some_and(|p| !m.current_id.is_empty() && p != m.current_id);
            let name_changed = display
                .as_deref()
                .is_some_and(|next| live.model.with_untracked(|prev| prev.as_deref().is_some_and(|p| p != next)));
            if id_changed || name_changed {
                clear_live_usage_size(live);
            }
            live.models.set(Some(m));
            if let Some(name) = display {
                live.model.set(Some(name.clone()));
                shell.update_agent(id, |a| a.model = Some(name));
            }
        }
        AcpEvent::CurrentModel(model_id) => {
            let mut display = model_id.clone();
            let mut id_changed = false;
            live.models.update(|cur| {
                if let Some(m) = cur.as_mut() {
                    id_changed = !m.current_id.is_empty() && m.current_id != model_id;
                    m.current_id = model_id.clone();
                    if let Some(name) = m.current_name() {
                        display = name.to_owned();
                    }
                }
            });
            let name_changed = live.model.with_untracked(|prev| prev.as_deref().is_some_and(|p| p != display));
            if id_changed || name_changed {
                clear_live_usage_size(live);
            }
            live.model.set(Some(display.clone()));
            shell.update_agent(id, |a| a.model = Some(display));
        }
        AcpEvent::Modes(m) => {
            live.modes.set(Some(m));
        }
        AcpEvent::CurrentMode(mode_id) => {
            live.modes.update(|cur| {
                if let Some(m) = cur.as_mut() {
                    m.current_id = mode_id;
                }
            });
        }
        AcpEvent::ConfigOptions(opts) => {
            live.config_options.set(opts);
        }
        AcpEvent::Plan(entries) => {
            live.plan.set(entries);
        }
        AcpEvent::ActivityStatus(status) => {
            live.activity_status.set(status);
        }
        AcpEvent::BackgroundJob(update) => {
            apply_background_job_update(live, update);
        }
        AcpEvent::TurnUsage(u) => {
            *live.last_turn_usage.borrow_mut() = Some(u);
        }
        AcpEvent::AvailableCommands(cmds) => {
            live.commands.set(cmds);
        }
        AcpEvent::Usage(next) => {
            if let Some(pending) = live.pending_reload.borrow_mut().as_mut() {
                pending.received_usage = true;
            }
            live.usage.update(|cur| {
                let prev_size = cur.and_then(|u| u.size);
                *cur = Some(ContextUsage {
                    used: next.used,
                    size: next.size.or(prev_size),
                });
            });
        }
        AcpEvent::UserChunk(chunk) => append_user(live, chunk),
        AcpEvent::TextChunk(chunk) => {
            if !chunk.is_empty() {
                touch_model_activity(live, true);
            }
            append_assistant(live, chunk);
        }
        AcpEvent::ThoughtChunk(chunk) => {
            if !chunk.is_empty() {
                touch_model_activity(live, true);
            }
            append_thought(live, chunk);
        }
        AcpEvent::ToolCall(tc) => {
            touch_model_activity(live, true);
            record_ask_tool_call(live, &tc.id, tc.name.as_deref(), &tc.title, Some(tc.status), tc.raw_input.as_ref());
            let existing = live.tool_calls.borrow().get(&tc.id).copied();
            if let Some(tool) = existing {
                let was_todo = tool_icon_untracked(tool).is_todo();
                let was_edit = tool_icon_untracked(tool).is_edit();
                tool.title.set(tc.title);
                if tc.name.is_some() {
                    tool.name.set(tc.name);
                }
                if tc.kind.is_some() {
                    tool.kind.set(tc.kind);
                }
                update_tool_status(tool, tc.status);
                if !tc.output.is_empty() {
                    tool.output.set(tc.output);
                }
                if tc.raw_input.is_some() {
                    tool.raw_input.set(tc.raw_input);
                }
                if !tc.diffs.is_empty() {
                    tool.diffs.set(tc.diffs);
                }
                if !tc.locations.is_empty() {
                    tool.locations.set(tc.locations);
                }
                if !was_todo && tool_icon_untracked(tool).is_todo() {
                    focus_latest_todo_card(live, tool);
                }
                if !was_edit && tool_icon_untracked(tool).is_edit() {
                    tool.expanded.set(true);
                }
                maybe_refresh_pr_for_tool(shell, live, &tc.id, tool);
                observe_tool_for_background_jobs(live, &tc.id, tool);
                if !job_is_running(tc.status) {
                    prune_permissions_for_tool(shell, id, live, &tc.id);
                }
            } else {
                let tc_id = tc.id.clone();
                let starts_expanded = ToolIcon::resolve(tc.name.as_deref(), tc.kind.as_deref(), &tc.title).is_edit();
                let tool = live.owner.run(|| ToolSignals {
                    key: next_key(),
                    title: signal(tc.title),
                    name: signal(tc.name),
                    kind: signal(tc.kind),
                    status: signal(tc.status),
                    output: signal(tc.output),
                    raw_input: signal(tc.raw_input),
                    diffs: signal(tc.diffs),
                    locations: signal(tc.locations),
                    expanded: signal(starts_expanded),
                    animate_in: signal(None),
                });
                live.tool_calls.borrow_mut().insert(tc.id, tool);
                reveal_tool(live, tool, None);
                observe_tool_for_background_jobs(live, &tc_id, tool);
                maybe_refresh_pr_for_tool(shell, live, &tc_id, tool);
                if tc.status == ToolStatus::Failed {
                    let out = tool.output.with_untracked(|s| might_contain_mcp_auth_notice(s).then(|| s.clone()));
                    if let Some(out) = out {
                        record_mcp_auth_from_text(live, &out);
                    }
                }
                if !job_is_running(tc.status) {
                    prune_permissions_for_tool(shell, id, live, &tc_id);
                }
            }
        }
        AcpEvent::ToolCallUpdate(patch) => {
            let terminal_status = patch.status.is_some_and(|s| !job_is_running(s));
            if let Some(tool) = live.tool_calls.borrow().get(&patch.id).copied() {
                let was_todo = tool_icon_untracked(tool).is_todo();
                let was_edit = tool_icon_untracked(tool).is_edit();
                if let Some(t) = patch.title {
                    tool.title.set(t);
                }
                if patch.name.is_some() {
                    tool.name.set(patch.name);
                }
                if patch.kind.is_some() {
                    tool.kind.set(patch.kind);
                }
                if let Some(s) = patch.status {
                    update_tool_status(tool, s);
                }
                if let Some(out) = patch.output {
                    tool.output.set(out);
                }
                if !was_todo && tool_icon_untracked(tool).is_todo() {
                    focus_latest_todo_card(live, tool);
                }
                if !was_edit && tool_icon_untracked(tool).is_edit() {
                    tool.expanded.set(true);
                }
                let name = tool.name.get_untracked();
                let title = tool.title.get_untracked();
                let current_status = tool.status.get_untracked();
                record_ask_tool_call(
                    live,
                    &patch.id,
                    name.as_deref(),
                    &title,
                    Some(current_status),
                    patch.raw_input.as_ref(),
                );
                if patch.raw_input.is_some() {
                    tool.raw_input.set(patch.raw_input);
                }
                if let Some(diffs) = patch.diffs {
                    if !diffs.is_empty() {
                        tool.diffs.set(diffs);
                    }
                }
                if let Some(locs) = patch.locations {
                    if !locs.is_empty() {
                        tool.locations.set(locs);
                    }
                }
                maybe_refresh_pr_for_tool(shell, live, &patch.id, tool);
                observe_tool_for_background_jobs(live, &patch.id, tool);
            }
            if terminal_status {
                prune_permissions_for_tool(shell, id, live, &patch.id);
                if let Some(tool) = live.tool_calls.borrow().get(&patch.id).copied() {
                    if tool.status.get_untracked() == ToolStatus::Failed {
                        let out = tool.output.with_untracked(|s| might_contain_mcp_auth_notice(s).then(|| s.clone()));
                        if let Some(out) = out {
                            record_mcp_auth_from_text(live, &out);
                        }
                    }
                }
                if let Some(tool) = live.tool_calls.borrow().get(&patch.id).copied() {
                    if matches!(tool_icon_untracked(tool), ToolIcon::Edit | ToolIcon::Write) {
                        invalidate_workspace_paths(&live.cwd, live.path_cache_rev);
                        if tool.status.get_untracked() == ToolStatus::Completed {
                            let locs = tool.locations.get_untracked();
                            let diffs = tool.diffs.get_untracked();
                            let title = tool.title.get_untracked();
                            if let Some((path, _, _)) = tool.raw_input.with_untracked(|raw| {
                                resolve_tool_file_target(&locs, &diffs, raw.as_ref(), &title, &live.cwd)
                            }) {
                                record_turn_edited_file(live, &path.to_string_lossy());
                            }
                        }
                    }
                }
            }
        }
        AcpEvent::PermissionRequest(mut req) => {
            if let Some(tool) = req
                .tool_call_id
                .as_deref()
                .and_then(|tc_id| live.tool_calls.borrow().get(tc_id).copied())
            {
                if req.name.is_none() {
                    req.name = tool.name.get_untracked();
                }
                if req.kind.is_none() {
                    req.kind = tool.kind.get_untracked();
                }
                if req.title == "Permission requested" {
                    let t = tool.title.get_untracked();
                    if !t.is_empty() {
                        req.title = t;
                    }
                }
                if req.raw_input.is_some() && tool.raw_input.with_untracked(Option::is_none) {
                    tool.raw_input.set(req.raw_input.clone());
                } else if req.raw_input.is_none() {
                    req.raw_input = tool.raw_input.get_untracked();
                }
            }
            enqueue_permission(shell, id, live, req);
        }
        AcpEvent::ElicitationRequest(req) => {
            let fallback_id = req.request_id.clone();
            if let Some(prompt) = QuestionPrompt::from_elicitation(req) {
                live.turn_had_elicitation.set(true);
                mark_active_ask_tools_answered(live);
                enqueue_elicitation(shell, id, live, prompt);
            } else if let Some(client) = live.client() {
                client.respond_elicitation(fallback_id, "cancel", None);
            }
        }
        AcpEvent::TurnDone { stop_reason, error } => {
            apply_turn_done(shell, id, live, stop_reason, error);
        }
        AcpEvent::QueuedPromptDispatched { queued_id, text, attachments } => {
            live.queued_prompts.update(|q| q.retain(|item| item.id != queued_id));
            clear_nav_if_queued_removed(live, queued_id);
            live.error.set(None);
            clear_inferred_background_jobs(live);
            touch_model_activity(live, true);
            if live.pending_elicitations.borrow().is_empty() {
                live.question.set(None);
            }
            live.turn_had_ask_tool.set(false);
            live.turn_had_elicitation.set(false);
            live.turn_pr_refreshed.set(false);
            live.turn_started_at_ms.set(Some(nsh_core::time::unix_ms()));
            live.turn_edited_files.borrow_mut().clear();
            *live.last_turn_usage.borrow_mut() = None;
            *live.pending_ask_input.borrow_mut() = None;
            live.follow_tail.set(true);
            live.scroll_memory.borrow_mut().saved = None;
            finish_assistant(live);
            let preview = prompt_preview(&text);
            let parsed_attachments = deserialize_attachments(attachments);
            let (body, attached, animate_in) = live.owner.run(|| {
                (
                    signal(text),
                    signal(parsed_attachments),
                    signal(Some(nsh_core::time::unix_ms())),
                )
            });
            live.entries.update(|list| {
                list.push(ThreadEntry {
                    key: next_key(),
                    kind: EntryKind::User { text: body, attachments: attached, animate_in },
                });
            });
            let next_status = if has_pending_interaction(live) {
                AgentStatus::Permission
            } else {
                AgentStatus::Running
            };
            live.status.set(next_status);
            shell.update_agent(id, |a| {
                a.status = next_status;
                if preview.is_some() {
                    a.prompt = preview;
                }
            });
        }
        AcpEvent::OutageNotice(sig) => {
            record_session_outage(live, sig);
        }
        AcpEvent::Error(msg) => {
            record_mcp_auth_from_text(live, &msg);
            if let Some(sig) = outage::classify_error_text(&msg) {
                record_session_outage(live, sig);
            }
            live.error.set(Some(msg));
        }
        AcpEvent::SteerCompleted { prompt_required, error } => {
            let local_item = live.local_steering_in_flight.borrow_mut().pop_front();
            if let Some(msg) = error {
                if let Some(sig) = outage::classify_error_text(&msg) {
                    record_session_outage(live, sig);
                }
                live.error.set(Some(msg));
            } else if prompt_required {
                if let Some(client) = live.client() {
                    if client.is_daemon() {
                        if live.status.get_untracked() == AgentStatus::Idle {
                            touch_model_activity(live, true);
                            live.status.set(AgentStatus::Running);
                            shell.update_agent(id, |a| a.status = AgentStatus::Running);
                        }
                    } else if let Some(item) = local_item {
                        let blocks = build_prompt_blocks_for_cwd(&item.text, &item.attachments, Some(&live.cwd));
                        touch_model_activity(live, true);
                        live.status.set(AgentStatus::Running);
                        shell.update_agent(id, |a| a.status = AgentStatus::Running);
                        if let Err(e) = client.send_prompt_blocks(&blocks) {
                            live.status.set(AgentStatus::Idle);
                            shell.update_agent(id, |a| a.status = AgentStatus::Idle);
                            if let Some(sig) = outage::classify_error_text(&e) {
                                record_session_outage(live, sig);
                            }
                            live.error.set(Some(e));
                        }
                    }
                }
            }
        }
        AcpEvent::FileModified { path } => {
            record_turn_edited_file(live, &path);
            invalidate_workspace_paths(&live.cwd, live.path_cache_rev);
            if let Some(cwd) = shell.agents.with_untracked(|list| {
                list.iter().find(|a| a.id == id).map(|a| a.cwd.clone())
            }) {
                shell.notify_file_modified(&cwd, &path);
            }
        }
        AcpEvent::DaemonDisconnected => {
            start_daemon_reconnect(shell, id, live);
        }
        AcpEvent::Exited { code, stderr } => {
            if live.pending_reload.borrow_mut().take().is_some()
                && live
                    .parked_overlay
                    .with_untracked(|o| matches!(o, Some(ParkedOverlay::Notice(m)) if m == RELOADING_NOTICE || m == RESUMING_NOTICE))
            {
                live.parked_overlay.set(None);
            }
            let was_starting = live.status.get_untracked() == AgentStatus::Starting;
            finish_assistant(live);
            settle_running_tools(live, ToolStatus::Failed);
            clear_pending_permissions(live);
            clear_pending_elicitations(live, true);
            clear_all_background_jobs(live);
            live.outage.unresponsive_secs.set(None);
            live.status.set(AgentStatus::Exited);
            shell.update_agent(id, |a| a.status = AgentStatus::Exited);
            let detail = stderr.trim();
            if live.outage.session_notice.with_untracked(Option::is_none) {
                if let Some(sig) = outage::classify_error_text(detail) {
                    record_session_outage(live, sig);
                }
            }
            if !detail.is_empty() {
                live.error.set(Some(format!("Process exited ({}) — {detail}", exit_label(code))));
            } else if code.is_some_and(|c| c != 0) {
                live.error.set(Some(format!("Process exited with status {}", exit_label(code))));
            } else if was_starting {
                live.error.set(Some("Process exited before starting a session".into()));
            }
        }
    }
}

pub(super) fn exit_label(code: Option<i32>) -> String {
    code.map_or_else(|| "signal".to_owned(), |c| c.to_string())
}


pub(super) const RELOADING_NOTICE: &str = "Reloading session…";
pub(super) const RESUMING_NOTICE: &str = "Resuming session…";
pub(super) const LOADING_SESSIONS_NOTICE: &str = "Loading sessions…";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SessionCommand {
    Mcp,
    McpAction(McpChatCommand),
    Tack { instructions: Option<String> },
    Reload,
    Resume,
    Continue,
}

/// The rest of `text` after a leading `@rivet/` (ASCII case-insensitive).
pub(super) fn strip_rivet_prefix(text: &str) -> Option<&str> {
    let n = RIVET_COMMAND_PREFIX.len();
    text.get(..n).filter(|p| p.eq_ignore_ascii_case(RIVET_COMMAND_PREFIX))?;
    text.get(n..)
}

/// `@rivet/mcp` (or `@rivet/mcp <add|remove|enable|disable|auth|signout|reconnect> ...`),
/// `@rivet/tack [instructions]`, `@rivet/reload`, `@rivet/resume`, or `@rivet/continue`.
pub(super) fn parse_session_command(text: &str) -> Option<SessionCommand> {
    let rest = strip_rivet_prefix(text.trim())?;
    if rest.eq_ignore_ascii_case("mcp") {
        return Some(SessionCommand::Mcp);
    }
    if let Some(after_mcp) = rest
        .get(..3)
        .filter(|p| p.eq_ignore_ascii_case("mcp"))
        .and_then(|_| rest.get(3..))
        .filter(|tail| tail.starts_with(char::is_whitespace))
    {
        return parse_mcp_chat_command(after_mcp).map(SessionCommand::McpAction);
    }
    if rest.eq_ignore_ascii_case("tack") {
        return Some(SessionCommand::Tack { instructions: None });
    }
    if let Some(after_tack) = rest
        .get(..4)
        .filter(|p| p.eq_ignore_ascii_case("tack"))
        .and_then(|_| rest.get(4..))
        .filter(|tail| tail.starts_with(char::is_whitespace))
    {
        let instructions = after_tack.trim();
        return Some(SessionCommand::Tack {
            instructions: (!instructions.is_empty()).then(|| instructions.to_owned()),
        });
    }
    [
        ("reload", SessionCommand::Reload),
        ("resume", SessionCommand::Resume),
        ("continue", SessionCommand::Continue),
    ]
    .into_iter()
    .find_map(|(n, cmd)| rest.eq_ignore_ascii_case(n).then_some(cmd))
}

pub(super) fn build_tack_agent_prompt(cwd: Option<&str>, instructions: Option<&str>) -> String {
    let mut out = String::from("[Rivet tack] ");
    match instructions.map(str::trim).filter(|s| !s.is_empty()) {
        Some(extra) => {
            out.push_str(extra);
            out.push_str("\n\n");
        }
        None => {
            out.push_str("Tack the planned split from this conversation into a Rivet workspace group and worktrees.\n\n");
        }
    }
    out.push_str(
        "Turn the planned split already discussed in this conversation into a Rivet workspace group with one branch, worktree, workspace tab, and handoff note per piece:\n",
    );
    if let Some(dir) = cwd.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!("- Repo `cwd`: `{dir}`.\n"));
    }
    out.push_str(
        "- If there is no clear planned split in this conversation yet, stop and confirm the split with the user before creating anything.\n\
         - Pick a short kebab-case Rivet workspace `group` name for the split and identify the base `parent` branch (default to the repo's current branch unless the plan or user instructions specify a parent branch; if a new parent branch is requested, create it first before cutting sub-branches from it).\n\
         - Do NOT create Linear tickets or call external issue trackers by default — only do so if the user's instructions above ask for them. When asked for tickets (e.g. Linear), create the parent ticket and each sub-issue first (asking briefly only for required fields like team, project, or starting status if not already known), and include the resulting ticket IDs/URLs in the group name, branch names, group memory, and each tack's note.\n\
         - Use Rivet's built-in `rivet` MCP `tack` tool once per piece of the split (never raw `git worktree add` / `git checkout -b`) with `cwd`, `group`, `parent`, `branch`, `name`, `scope: \"group\"`, and `text`. Write each `text` as a concise, self-contained handoff prompt for the next agent session in that tab: goal, scope/out-of-scope, inherited assumptions/contracts, key files, dependency/merge order, and acceptance criteria.\n\
         - After the `tack` calls have created the group, call `saveGroupMemory` with that `group` to save the shared split overview (overall goal, architecture decisions, dependency/merge order, and branch/ticket map).\n\
         - Finish with a concise summary listing the group name, parent branch, each created branch/worktree/note (and any tickets created), and the recommended merge order.",
    );
    out
}

pub(super) fn execute_tack_command(
    shell: Shell,
    id: u64,
    live: &LiveAgent,
    instructions: Option<String>,
    attachments: Vec<Attachment>,
) {
    let status = live.status.get_untracked();
    if status == AgentStatus::Exited {
        live.parked_overlay.set(Some(ParkedOverlay::Notice(
            "Agent session has exited — run @rivet/reload to restart".into(),
        )));
        return;
    }
    if live
        .parked_overlay
        .with_untracked(|o| matches!(o, Some(ParkedOverlay::Notice(_))))
    {
        live.parked_overlay.set(None);
    }
    clear_composer(live, true);
    if !attachments.is_empty() {
        live.attachments.set(Vec::new());
        live.next_image_num.set(1);
    }
    let expanded = instructions.map(|s| expand_link_tags(&s, &attachments));
    let cwd = (!crate::acpd::is_remote_workspace_key(&live.cwd)).then_some(live.cwd.as_str());
    let prompt = build_tack_agent_prompt(cwd, expanded.as_deref());
    let auto_bg_dispatch = can_auto_dispatch_background_prompt(live);
    let direct_send = status == AgentStatus::Idle || auto_bg_dispatch;
    live.submit_pulse.update(|(n, direct)| {
        *n = n.wrapping_add(1);
        *direct = direct_send;
    });
    if status == AgentStatus::Idle {
        if let Err(err) = send_prompt_with_attachments(shell, id, &prompt, attachments) {
            live.parked_overlay.set(Some(ParkedOverlay::Notice(err)));
        }
    } else if auto_bg_dispatch {
        dispatch_prompt_during_background_job(shell, id, live, prompt, attachments);
    } else {
        enqueue_prompt(live, prompt, attachments);
    }
}

pub(super) fn clear_transcript_for_reload(live: &LiveAgent) {
    live.entries.set(Vec::new());
    live.follow_tail.set(true);
    live.scroll_memory.borrow_mut().reset_transcript();
    live.tool_calls.borrow_mut().clear();
    live.answered_ask_tools.borrow_mut().clear();
    live.pr_refreshed_tools.borrow_mut().clear();
    live.active_todo.set(None);
    live.active_todo_expanded.set(true);
    live.superseded_todos.set(HashSet::new());
}

/// Restarts the tab's ACP subprocess in place with freshly loaded `mcp.json`
/// servers (and any updated agent config), loading saved session `resume` when
/// given (`@rivet/resume`, `@rivet/continue`), else the current `session_id`,
/// when the harness supports `session/load`.
pub(super) fn reload_session(shell: Shell, id: u64, live: &LiveAgent, resume: Option<String>) {
    let resumed = resume.is_some();
    if let Some(sid) = resume {
        shell.update_agent(id, |a| {
            a.session_id = Some(sid);
            a.prompt = None;
        });
    }
    let Some(tab) = shell.agent(id) else {
        live.error.set(Some("Agent session metadata unavailable".into()));
        return;
    };
    let previous_mode = live
        .modes
        .with_untracked(|m| m.as_ref().map(|sm| sm.current_id.clone()));
    let generation = live.generation.get().wrapping_add(1);
    live.generation.set(generation);

    finish_assistant(live);
    settle_running_tools(live, ToolStatus::Cancelled);
    clear_pending_permissions(live);
    clear_pending_elicitations(live, true);
    live.turn_had_ask_tool.set(false);
    live.turn_had_elicitation.set(false);
    live.turn_pr_refreshed.set(false);
    *live.pending_ask_input.borrow_mut() = None;
    live.force_dispatch_on_cancel.set(false);
    live.local_steering_in_flight.borrow_mut().clear();
    live.error.set(None);
    clear_all_background_jobs(live);
    touch_model_activity(live, true);
    live.commands.set(Vec::new());
    let old_client = live.client.borrow_mut().take();
    let remote_target = crate::acpd::parse_remote_workspace_key(&tab.cwd).map(|(host, key_path)| {
        (host.to_owned(), crate::remote::remote_path_from_key_path(key_path).to_owned())
    });
    if let Some(old_client) = old_client {
        old_client.close();
    }

    let mcp_servers = if remote_target.is_some() {
        Vec::new()
    } else {
        mcp_servers_for_tab(id, &tab.program)
    };
    live.spawned_mcp_servers.set(mcp_servers.clone());
    live.mcp_drift_dismissed_rev.set(0);
    live.mcp_auth.clear();
    let mcp_count = mcp_servers.len();
    let resume_session = tab.session_id.filter(|s| !s.is_empty());

    live.status.set(AgentStatus::Starting);
    shell.update_agent(id, |a| {
        a.status = AgentStatus::Starting;
        a.daemon_session_id = None;
    });
    if resumed {
        // The resumed session replays its own transcript; nothing of this one carries over.
        clear_transcript_for_reload(live);
        live.usage.set(None);
        if remote_target.is_none() {
            restore_persisted_walk(shell, id, live, true);
        }
    }
    live.parked_overlay.set(Some(ParkedOverlay::Notice(
        if resumed { RESUMING_NOTICE } else { RELOADING_NOTICE }.into(),
    )));
    *live.pending_reload.borrow_mut() = Some(PendingReload {
        previous_session_id: resume_session.clone(),
        cleared_entries: resumed,
        received_usage: false,
        mcp_count,
        previous_mode,
        resumed,
    });

    if let Some((host, remote_cwd)) = remote_target {
        let task_live = live.clone();
        let spec = if tab.program.trim().is_empty() {
            shell.remote_agent_spec(&host)
        } else {
            crate::acp::CommandSpec {
                program: tab.program,
                args: tab.args,
                label: tab.label,
                display: tab.command,
            }
        };
        let start_mode = crate::acp::SessionStartMode::from_resume(resume_session);
        live.owner.run(|| {
            spawn(async move {
                let spawn_host = host.clone();
                let res = git::off_thread(move || {
                    AcpClient::spawn_ssh_daemon_with_mode(
                        &spawn_host,
                        &remote_cwd,
                        &spec.program,
                        &spec.args,
                        &spec.display,
                        start_mode,
                    )
                })
                .await;
                if task_live.generation.get() != generation {
                    if let Ok((client, _)) = res {
                        client.close();
                    }
                    return;
                }
                match res {
                    Ok((client, rx)) => {
                        if let Some(did) = client.daemon_session_id() {
                            let did = did.to_owned();
                            shell.update_agent(id, |a| a.daemon_session_id = Some(did));
                        }
                        let harness = client.resolved_harness().to_owned();
                        let friendly = friendly_agent_name(None, &harness);
                        task_live.supports_steering.set(client.supports_steering());
                        if !friendly.is_empty() {
                            task_live.agent_name.set(friendly.clone());
                            shell.update_agent(id, |a| a.label = friendly.clone());
                        }
                        if client.is_daemon() {
                            for item in task_live.queued_prompts.get_untracked() {
                                let blocks =
                                    build_prompt_blocks_for_cwd(&item.text, &item.attachments, Some(&task_live.cwd));
                                let attachments_json = serialize_attachments(&item.attachments);
                                let _ = client.enqueue_prompt(&DaemonQueuedPrompt {
                                    id: item.id,
                                    text: item.text,
                                    attachments: attachments_json,
                                    blocks,
                                    queued_at_ms: item.queued_at_ms,
                                });
                            }
                        }
                        *task_live.client.borrow_mut() = Some(client);
                        spawn_event_loop(shell, id, task_live, generation, rx);
                    }
                    Err(msg) => {
                        *task_live.pending_reload.borrow_mut() = None;
                        task_live.parked_overlay.set(None);
                        task_live.status.set(AgentStatus::Exited);
                        task_live.error.set(Some(msg));
                        shell.update_agent(id, |a| a.status = AgentStatus::Exited);
                    }
                }
            });
        });
        return;
    }

    match spawn_acp_client_with_mode(
        &tab.cwd,
        &tab.program,
        &tab.args,
        &tab.command,
        mcp_servers,
        crate::acp::SessionStartMode::from_resume(resume_session),
    ) {
        Ok((client, rx)) => {
            if let Some(did) = client.daemon_session_id() {
                let did = did.to_owned();
                shell.update_agent(id, |a| a.daemon_session_id = Some(did));
                if live.parked_walk.with_untracked(Option::is_some) {
                    persist_active_walk(shell, id, live);
                } else {
                    restore_persisted_walk(shell, id, live, false);
                }
            }
            live.supports_steering.set(client.supports_steering());
            if client.is_daemon() {
                for item in live.queued_prompts.get_untracked() {
                    let blocks = build_prompt_blocks_for_cwd(&item.text, &item.attachments, Some(&live.cwd));
                    let attachments_json = serialize_attachments(&item.attachments);
                    let _ = client.enqueue_prompt(&DaemonQueuedPrompt {
                        id: item.id,
                        text: item.text,
                        attachments: attachments_json,
                        blocks,
                        queued_at_ms: item.queued_at_ms,
                    });
                }
            }
            *live.client.borrow_mut() = Some(client);
            spawn_event_loop(shell, id, live.clone(), generation, rx);
        }
        Err(msg) => {
            *live.pending_reload.borrow_mut() = None;
            live.parked_overlay.set(None);
            live.status.set(AgentStatus::Exited);
            live.error.set(Some(msg));
            shell.update_agent(id, |a| a.status = AgentStatus::Exited);
        }
    }
}

/// Lists the harness's saved sessions for this tab's directory other than the
/// current one, then shows them as a picker (`@rivet/resume`) or, with
/// Filters saved sessions case-insensitively across title, last prompt, and session id.
pub(super) fn filter_sessions<'a>(items: &'a [SessionSummary], query: &str) -> Vec<&'a SessionSummary> {
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return items.iter().collect();
    }
    items
        .iter()
        .filter(|s| {
            s.title.as_deref().is_some_and(|t| t.to_ascii_lowercase().contains(&q))
                || s.last_prompt.as_deref().is_some_and(|p| p.to_ascii_lowercase().contains(&q))
                || s.session_id.to_ascii_lowercase().contains(&q)
        })
        .collect()
}

/// Formats compact session metadata (`"8 turns · 2h ago"`, `"1 turn · 5m ago"`, etc.).
pub(super) fn format_session_meta(session: &SessionSummary, now_ms: u64) -> String {
    let mut parts = Vec::new();
    if let Some(count) = session.message_count.filter(|&c| c > 0) {
        parts.push(if count == 1 {
            "1 turn".to_owned()
        } else {
            format!("{count} turns")
        });
    }
    if let Some(t) = session.updated_at_ms {
        parts.push(format!("{} ago", crate::sidebar::format_age(now_ms.saturating_sub(t))));
    }
    parts.join(" · ")
}

/// Lists saved sessions in this tab's directory and either opens a searchable
/// picker overlay (`@rivet/resume` / History chip) or, when `latest`, resumes
/// the newest (`@rivet/continue`).
pub(super) fn pick_session(shell: Shell, id: u64, live: &LiveAgent, latest: bool) {
    let Some(tab) = shell.agent(id) else {
        live.error.set(Some("Agent session metadata unavailable".into()));
        return;
    };
    live.parked_overlay
        .set(Some(ParkedOverlay::Notice(LOADING_SESSIONS_NOTICE.into())));
    let task_live = live.clone();
    live.owner.run(|| {
        spawn(async move {
            let (cwd, program, args) = (tab.cwd, tab.program, tab.args);
            let live_client = task_live.client();
            let listed = git::off_thread(move || {
                crate::acp_sessions::list_sessions_page(live_client.as_deref(), &cwd, &program, &args, None)
            })
            .await;
            // Dismissing the loading notice cancels the pick.
            let waiting = task_live
                .parked_overlay
                .with_untracked(|o| matches!(o, Some(ParkedOverlay::Notice(m)) if m == LOADING_SESSIONS_NOTICE));
            if !waiting {
                return;
            }
            let current = shell.agent(id).and_then(|a| a.session_id);
            let notice = |msg: String| task_live.parked_overlay.set(Some(ParkedOverlay::Notice(msg)));
            match listed {
                Err(e) => notice(e),
                Ok(mut page) => {
                    page.sessions.retain(|s| current.as_deref() != Some(s.session_id.as_str()));
                    if page.sessions.is_empty() {
                        notice("No other saved sessions in this directory.".into());
                    } else if latest {
                        reload_session(shell, id, &task_live, Some(page.sessions.swap_remove(0).session_id));
                    } else {
                        task_live.parked_overlay.set(Some(ParkedOverlay::Sessions {
                            items: page.sessions,
                            next_cursor: page.next_cursor,
                            loading_more: false,
                        }));
                    }
                }
            }
        });
    });
}

/// Fetches the next page of saved sessions using `cursor` and appends it to the
/// active `ParkedOverlay::Sessions` picker.
pub(super) fn load_more_sessions(shell: Shell, id: u64, live: &LiveAgent, cursor: String) {
    let Some(tab) = shell.agent(id) else {
        return;
    };
    live.parked_overlay.update(|o| {
        if let Some(ParkedOverlay::Sessions { loading_more, .. }) = o {
            *loading_more = true;
        }
    });
    let task_live = live.clone();
    live.owner.run(|| {
        spawn(async move {
            let (cwd, program, args) = (tab.cwd, tab.program, tab.args);
            let live_client = task_live.client();
            let listed = git::off_thread(move || {
                crate::acp_sessions::list_sessions_page(
                    live_client.as_deref(),
                    &cwd,
                    &program,
                    &args,
                    Some(&cursor),
                )
            })
            .await;
            let current = shell.agent(id).and_then(|a| a.session_id);
            task_live.parked_overlay.update(|o| {
                if let Some(ParkedOverlay::Sessions { items, next_cursor, loading_more }) = o {
                    *loading_more = false;
                    match listed {
                        Ok(page) => {
                            for s in page.sessions {
                                if current.as_deref() != Some(s.session_id.as_str())
                                    && !items.iter().any(|existing| existing.session_id == s.session_id)
                                {
                                    items.push(s);
                                }
                            }
                            *next_cursor = page.next_cursor;
                        }
                        Err(_) => {
                            *next_cursor = None;
                        }
                    }
                }
            });
        });
    });
}

pub(super) fn try_handle_session_command(shell: Shell, id: u64, live: &LiveAgent, attachments: &[Attachment]) -> bool {
    let Some(cmd) = composer_single_plain_text(live).and_then(|t| parse_session_command(&t)) else {
        return false;
    };
    match cmd {
        SessionCommand::Tack { instructions } => {
            execute_tack_command(shell, id, live, instructions, attachments.to_vec());
            true
        }
        other => {
            if !attachments.is_empty() {
                return false;
            }
            clear_composer(live, true);
            match other {
                SessionCommand::Mcp => {
                    live.parked_overlay.set(Some(ParkedOverlay::Mcp));
                }
                SessionCommand::McpAction(action) => {
                    execute_mcp_chat_command(shell, id, live, action);
                }
                SessionCommand::Reload => reload_session(shell, id, live, None),
                SessionCommand::Resume => pick_session(shell, id, live, false),
                SessionCommand::Continue => pick_session(shell, id, live, true),
                SessionCommand::Tack { .. } => unreachable!(),
            }
            true
        }
    }
}

/// Catches a mistyped `@rivet/…` command so it is not sent to the agent as a prompt.
pub(super) fn try_handle_unknown_rivet_command(live: &LiveAgent, has_attachments: bool) -> bool {
    if has_attachments {
        return false;
    }
    let Some(plain) = composer_single_plain_text(live) else {
        return false;
    };
    let Some(word) = plain.split_whitespace().next().filter(|w| strip_rivet_prefix(w).is_some()) else {
        return false;
    };
    let known = rivet_commands(live.parked_walk.with_untracked(Option::is_some))
        .iter()
        .map(|c| format!("{RIVET_COMMAND_PREFIX}{}", c.name))
        .collect::<Vec<_>>()
        .join(", ");
    live.parked_overlay.set(Some(ParkedOverlay::Notice(format!(
        "Unknown Rivet command {word}. Try {known}."
    ))));
    true
}


