use super::*;

/// Live handle to an ACP or `rho --mode rpc` session, either running directly
/// as an in-process child (`Local`) or hosted inside `acpd` (`Daemon`) so it
/// outlives Rivet restarts.
///
/// Calling [`close`] always terminates the underlying child process. Dropping a
/// `Local` handle also terminates its child, whereas dropping a `Daemon` handle
/// only disconnects from `acpd` so the agent keeps running in the background.
pub struct AcpClient {
    pub(super) inner: ClientInner,
}

pub(super) enum ClientInner {
    Local(Arc<LocalClient>),
    Daemon(crate::acpd::DaemonHandle),
}


impl AcpClient {
    /// Canonical lowercase binary name of the resolved ACP executable
    /// (e.g. `"agy"` even when launched via a shell alias like `/r a`).
    pub fn resolved_harness(&self) -> &str {
        match &self.inner {
            ClientInner::Local(c) => &c.resolved_harness,
            ClientInner::Daemon(d) => d.resolved_harness(),
        }
    }

    /// Daemon session id when hosted inside `acpd`, or `None` for a direct local child.
    pub fn daemon_session_id(&self) -> Option<&str> {
        match &self.inner {
            ClientInner::Local(_) => None,
            ClientInner::Daemon(d) => Some(d.daemon_id()),
        }
    }

    pub fn is_daemon(&self) -> bool {
        matches!(self.inner, ClientInner::Daemon(_))
    }

    pub fn host(&self) -> crate::acpd::HostTarget {
        match &self.inner {
            ClientInner::Local(_) => crate::acpd::HostTarget::Local,
            ClientInner::Daemon(d) => d.host().clone(),
        }
    }

    /// Whether the underlying harness supports non-destructive mid-turn steering
    /// (`_session/steering` in ACP or `steer` in `rho --mode rpc`).
    pub fn supports_steering(&self) -> bool {
        match &self.inner {
            ClientInner::Local(c) => c.supports_steering(),
            ClientInner::Daemon(d) => d.supports_steering(),
        }
    }

    /// Refreshes cached steering capability from `acpd` after `initialize` completes.
    pub fn refresh_supports_steering(&self) -> bool {
        match &self.inner {
            ClientInner::Local(c) => c.supports_steering(),
            ClientInner::Daemon(d) => d.refresh_supports_steering(),
        }
    }

    /// Returns the full set of capabilities advertised by the harness.
    pub fn capabilities(&self) -> HarnessCapabilities {
        match &self.inner {
            ClientInner::Local(c) => c.capabilities(),
            ClientInner::Daemon(d) => d.capabilities(),
        }
    }

    /// Lists saved sessions for `cwd` over the live connection (with optional `cursor`).
    pub fn list_sessions(
        &self,
        cwd: &str,
        cursor: Option<&str>,
    ) -> Result<crate::acp_sessions::SessionListPage, String> {
        match &self.inner {
            ClientInner::Local(c) => c.list_sessions(cwd, cursor),
            ClientInner::Daemon(d) => d.list_sessions(cwd, cursor),
        }
    }

    /// Spawns `program` with `args` in `cwd` directly as a child of the current
    /// process (used by `acpd` itself and unit tests).
    #[cfg(test)]
    pub fn spawn(
        cwd: &str,
        program: &str,
        args: &[String],
        mcp_servers: Vec<McpServerConfig>,
        resume_session: Option<String>,
    ) -> Result<(Arc<Self>, EventReceiver), String> {
        Self::spawn_with_mode(cwd, program, args, mcp_servers, SessionStartMode::from_resume(resume_session))
    }

    pub fn spawn_with_mode(
        cwd: &str,
        program: &str,
        args: &[String],
        mcp_servers: Vec<McpServerConfig>,
        start_mode: SessionStartMode,
    ) -> Result<(Arc<Self>, EventReceiver), String> {
        let (local, rx) = LocalClient::spawn_with_mode(cwd, program, args, mcp_servers, start_mode)?;
        Ok((Arc::new(Self { inner: ClientInner::Local(local) }), rx))
    }

    /// Spawns a coding agent directly on an OpenSSH host over `ssh -T` as a child
    /// of the current process (used by local `acpd` and as fallback when an older
    /// `acpd` without SSH spawn support is still running).
    pub fn spawn_ssh_with_mode(
        ssh_host: &str,
        remote_cwd: &str,
        program: &str,
        args: &[String],
        start_mode: SessionStartMode,
    ) -> Result<(Arc<Self>, EventReceiver), String> {
        let (local, rx) = LocalClient::spawn_ssh_with_mode(ssh_host, remote_cwd, program, args, start_mode)?;
        Ok((Arc::new(Self { inner: ClientInner::Local(local) }), rx))
    }

    /// Spawns a coding agent on an OpenSSH host over `ssh -T`, hosted inside the
    /// local `acpd` daemon when available (so it survives Rivet restarts), or
    /// directly in-process if an older `acpd` without SSH spawn support is running.
    pub fn spawn_ssh_daemon_with_mode(
        ssh_host: &str,
        remote_cwd: &str,
        program: &str,
        args: &[String],
        command: &str,
        start_mode: SessionStartMode,
    ) -> Result<(Arc<Self>, EventReceiver), String> {
        match crate::acpd::DaemonHandle::spawn_ssh_with_mode(
            ssh_host,
            remote_cwd,
            program,
            args,
            command,
            start_mode.clone(),
        ) {
            Ok(Some((handle, rx))) => Ok((Arc::new(Self { inner: ClientInner::Daemon(handle) }), rx)),
            Ok(None) => Self::spawn_ssh_with_mode(ssh_host, remote_cwd, program, args, start_mode),
            Err(e) => Err(e),
        }
    }

    pub fn spawn_daemon_with_mode(
        cwd: &str,
        program: &str,
        args: &[String],
        command: &str,
        mcp_servers: Vec<McpServerConfig>,
        start_mode: SessionStartMode,
    ) -> Result<(Arc<Self>, EventReceiver), String> {
        Self::spawn_daemon_on_target(
            &crate::acpd::HostTarget::Local,
            cwd,
            program,
            args,
            command,
            mcp_servers,
            start_mode,
        )
    }

    pub fn spawn_daemon_on_target(
        target: &crate::acpd::HostTarget,
        cwd: &str,
        program: &str,
        args: &[String],
        command: &str,
        mcp_servers: Vec<McpServerConfig>,
        start_mode: SessionStartMode,
    ) -> Result<(Arc<Self>, EventReceiver), String> {
        let (handle, rx) = crate::acpd::DaemonHandle::spawn_on_target(
            target,
            cwd,
            program,
            args,
            command,
            mcp_servers,
            start_mode,
        )?;
        Ok((Arc::new(Self { inner: ClientInner::Daemon(handle) }), rx))
    }

    /// Reattaches to a live session already hosted inside `acpd`.
    pub fn attach_daemon(
        daemon_id: &str,
    ) -> Result<(Arc<Self>, crate::acpd::AttachedSession, EventReceiver), String> {
        Self::attach_daemon_on_target(&crate::acpd::HostTarget::Local, daemon_id)
    }

    /// Reattaches to a live session hosted inside `acpd` on `target`.
    pub fn attach_daemon_on_target(
        target: &crate::acpd::HostTarget,
        daemon_id: &str,
    ) -> Result<(Arc<Self>, crate::acpd::AttachedSession, EventReceiver), String> {
        let (handle, snapshot, rx) = crate::acpd::DaemonHandle::attach_on_target(target, daemon_id)?;
        Ok((Arc::new(Self { inner: ClientInner::Daemon(handle) }), snapshot, rx))
    }

    /// Sends one or more ACP content blocks along with the user's display text
    /// (recorded by `acpd` for instant replay on reattach).
    pub fn send_prompt(
        &self,
        display_text: &str,
        attachments: Option<Value>,
        blocks: &[PromptBlock],
    ) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(c) => c.send_prompt_blocks(blocks),
            ClientInner::Daemon(d) => d.send_prompt(display_text, attachments, blocks),
        }
    }

    /// Sends one or more ACP content blocks (text and optional images) to the active session.
    pub fn send_prompt_blocks(&self, blocks: &[PromptBlock]) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(c) => c.send_prompt_blocks(blocks),
            ClientInner::Daemon(d) => {
                let text = blocks
                    .iter()
                    .filter_map(|b| match b {
                        PromptBlock::Text(t) if !t.is_empty() => Some(t.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n\n");
                d.send_prompt(&text, None, blocks)
            }
        }
    }

    /// Enqueues a follow-up prompt in `acpd` so it auto-dispatches even while
    /// Rivet is closed. No-op for local clients (which manage their queue in UI).
    pub fn enqueue_prompt(&self, item: &crate::acpd::DaemonQueuedPrompt) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(_) => Ok(()),
            ClientInner::Daemon(d) => d.enqueue_prompt(item),
        }
    }

    /// Removes a previously queued follow-up prompt from `acpd`.
    pub fn remove_queued_prompt(&self, queued_id: u64) {
        if let ClientInner::Daemon(d) = &self.inner {
            d.remove_queued(queued_id);
        }
    }

    /// Removes a previously sent user prompt bubble from `acpd`'s replay buffer.
    pub fn remove_user_prompt(&self, rev_index: usize, text: &str) {
        if let ClientInner::Daemon(d) = &self.inner {
            d.remove_user_prompt(rev_index, text);
        }
    }

    /// Injects a mid-turn steering prompt (`_session/steering` for supporting ACP
    /// servers, or `steer` for `rho --mode rpc`) without cancelling the active turn.
    pub fn steer_prompt_blocks(&self, blocks: &[PromptBlock]) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(c) => c.steer_prompt_blocks(blocks),
            ClientInner::Daemon(_) => Err("Use force_queued_prompt on daemon-backed sessions".into()),
        }
    }

    /// Forces immediate dispatch of a queued prompt in `acpd` using either
    /// non-destructive mid-turn steering (`Steer`) or cancel-and-dispatch (`Interrupt`).
    pub fn force_queued_prompt(&self, queued_id: u64, mode: QueueForceMode) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(_) => Err("force_queued_prompt requires a daemon-backed session".into()),
            ClientInner::Daemon(d) => d.force_queued(queued_id, mode),
        }
    }

    /// Sends a `session/cancel` notification (or `abort` for `rho --mode rpc`) to interrupt an active turn.
    pub fn cancel(&self) {
        match &self.inner {
            ClientInner::Local(c) => c.cancel(),
            ClientInner::Daemon(d) => d.cancel(),
        }
    }

    /// Switches the active ACP session mode (`session/set_mode`, with automatic
    /// fallback to `session/set_config_option` if the server only implements config options).
    pub fn set_mode(&self, mode_id: &str) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(c) => c.set_mode(mode_id),
            ClientInner::Daemon(d) => d.set_mode(mode_id),
        }
    }

    /// Switches the active ACP session model (`session/set_config_option` for
    /// `configOptions`-backed models, or `session/set_model` / `rho` `set_model`).
    pub fn set_model(&self, config_id: Option<&str>, model_id: &str) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(c) => c.set_model(config_id, model_id),
            ClientInner::Daemon(d) => d.set_model(config_id, model_id),
        }
    }

    /// Updates any generic ACP `configOption` (such as `thought_level` / reasoning effort).
    pub fn set_config_option(&self, config_id: &str, value: &str) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(c) => c.set_config_option(config_id, value),
            ClientInner::Daemon(d) => d.set_config_option(config_id, value),
        }
    }

    /// Reconnects a named MCP server in place when the harness supports live MCP
    /// reconnection (e.g. Claude Code `stream-json` `mcp_reconnect`).
    pub fn reconnect_mcp(&self, server_name: &str) -> Result<(), String> {
        match &self.inner {
            ClientInner::Local(c) => c.reconnect_mcp(server_name),
            ClientInner::Daemon(d) => d.reconnect_mcp(server_name),
        }
    }

    /// Responds to an inbound `session/request_permission` (or `rho` approval) request from the agent.
    pub fn respond_permission(&self, request_id: Value, option_id: Option<&str>) {
        match &self.inner {
            ClientInner::Local(c) => c.respond_permission(request_id, option_id),
            ClientInner::Daemon(d) => d.respond_permission(request_id, option_id),
        }
    }

    /// Responds to an inbound `elicitation/create` request from the agent.
    pub fn respond_elicitation(&self, request_id: Value, action: &str, content: Option<Value>) {
        match &self.inner {
            ClientInner::Local(c) => c.respond_elicitation(request_id, action, content),
            ClientInner::Daemon(d) => d.respond_elicitation(request_id, action, content),
        }
    }

    /// Detaches from a daemon-backed session without terminating the agent.
    #[allow(dead_code)]
    pub fn detach(&self) {
        if let ClientInner::Daemon(d) = &self.inner {
            d.detach();
        }
    }

    /// Explicitly terminates the ACP subprocess (called when closing a local tab
    /// or explicitly killing a remote session).
    pub fn close(&self) {
        match &self.inner {
            ClientInner::Local(c) => c.close(),
            ClientInner::Daemon(d) => d.kill(),
        }
    }
}

impl Drop for AcpClient {
    fn drop(&mut self) {
        if let ClientInner::Local(c) = &self.inner {
            c.close();
        }
    }
}


