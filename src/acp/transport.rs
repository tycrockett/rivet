use super::*;
use super::protocol::{acp::AcpAdapter, claude::ClaudeAdapter, rho::RhoAdapter};

pub(super) struct LocalClient {
    pub(super) writer: Mutex<Option<std_mpsc::Sender<String>>>,
    pub(super) next_id: AtomicU64,
    pub(super) session_id: Arc<Mutex<Option<String>>>,
    pub(super) supports_images: AtomicBool,
    pub(super) supports_steering: AtomicBool,
    pub(super) capabilities: Mutex<HarnessCapabilities>,
    pub(super) resolved_harness: String,
    pub(super) cancel_requested: AtomicBool,
    pub(super) child: Arc<Mutex<Option<Child>>>,
    pub(super) closed: AtomicBool,
    pub(super) adapter: Arc<dyn HarnessAdapter>,
}

impl LocalClient {
    pub(super) fn spawn_with_mode(
        cwd: &str,
        program: &str,
        args: &[String],
        mcp_servers: Vec<McpServerConfig>,
        start_mode: SessionStartMode,
    ) -> Result<(Arc<Self>, EventReceiver), String> {
        let resolved = resolve_invocation(program, args);
        let resolved_harness = harness_key(&resolved.bin.to_string_lossy());
        let protocol = protocol_of(&resolved.args);
        let initial_caps = match protocol {
            Protocol::ClaudeStreamJson => HarnessCapabilities {
                images: true,
                embedded_context: false,
                steering: false,
                load_session: true,
                list_sessions: true,
                fork_session: true,
                resume_session: true,
                mcp_reconnect: true,
            },
            Protocol::RhoRpc => HarnessCapabilities {
                steering: true,
                load_session: true,
                resume_session: true,
                ..Default::default()
            },
            Protocol::Acp => HarnessCapabilities::default(),
        };
        let (spawn_args, adapter): (Vec<String>, Arc<dyn HarnessAdapter>) = match protocol {
            Protocol::ClaudeStreamJson => {
                let is_fork = matches!(start_mode, SessionStartMode::Fork(_));
                let (mut spawn_args, initial_sid, requested_model) = prepare_claude_spawn_args(
                    &resolved.bin,
                    &resolved.args,
                    cwd,
                    &mcp_servers,
                    start_mode.session_id(),
                );
                if is_fork && !spawn_args.iter().any(|a| a == "--fork-session") {
                    spawn_args.push("--fork-session".to_owned());
                }
                (spawn_args, Arc::new(ClaudeAdapter::new(initial_sid, requested_model)))
            }
            Protocol::RhoRpc => (
                resolved.args.clone(),
                Arc::new(RhoAdapter::new(start_mode.session_id().map(str::to_owned))),
            ),
            Protocol::Acp => (
                resolved.args.clone(),
                Arc::new(AcpAdapter::new(cwd.to_owned(), mcp_servers, start_mode)),
            ),
        };
        let mut cmd = harness_command(&resolved, &spawn_args, cwd, protocol);
        let child = cmd.spawn().map_err(|e| format!("Could not start `{program}`: {e}"))?;
        Self::attach_child(child, resolved_harness, initial_caps, adapter)
    }

    /// Spawns a coding agent directly on an OpenSSH remote host over `ssh -T`
    /// (without requiring Rivet to be installed on the remote machine).
    pub(super) fn spawn_ssh_with_mode(
        ssh_host: &str,
        remote_cwd: &str,
        program: &str,
        args: &[String],
        start_mode: SessionStartMode,
    ) -> Result<(Arc<Self>, EventReceiver), String> {
        let resolved_harness = harness_key(program);
        let effective_args: Vec<String> = if args.is_empty() {
            match resolved_harness.as_str() {
                "claude" => claude_stream_json_default_args(),
                "rho" => vec!["--mode".to_owned(), "rpc".to_owned()],
                _ => vec!["acp".to_owned()],
            }
        } else {
            args.to_vec()
        };
        let protocol = protocol_of(&effective_args);
        let initial_caps = match protocol {
            Protocol::ClaudeStreamJson => HarnessCapabilities {
                images: true,
                embedded_context: false,
                steering: false,
                load_session: true,
                list_sessions: false,
                fork_session: true,
                resume_session: true,
                mcp_reconnect: false,
            },
            Protocol::RhoRpc => HarnessCapabilities {
                steering: true,
                load_session: true,
                resume_session: true,
                ..Default::default()
            },
            Protocol::Acp => HarnessCapabilities::default(),
        };
        let (spawn_args, adapter): (Vec<String>, Arc<dyn HarnessAdapter>) = match protocol {
            Protocol::ClaudeStreamJson => {
                let is_fork = matches!(start_mode, SessionStartMode::Fork(_));
                let (mut spawn_args, initial_sid, requested_model) = prepare_claude_spawn_args_for(
                    Path::new(program),
                    &effective_args,
                    remote_cwd,
                    &[],
                    start_mode.session_id(),
                    true,
                );
                if is_fork && !spawn_args.iter().any(|a| a == "--fork-session") {
                    spawn_args.push("--fork-session".to_owned());
                }
                (spawn_args, Arc::new(ClaudeAdapter::new(initial_sid, requested_model)))
            }
            Protocol::RhoRpc => (
                effective_args,
                Arc::new(RhoAdapter::new(start_mode.session_id().map(str::to_owned))),
            ),
            Protocol::Acp => (
                effective_args,
                Arc::new(AcpAdapter::new_with_remote(remote_cwd.to_owned(), Vec::new(), start_mode, true)),
            ),
        };
        let mut cmd = crate::remote::ssh_agent_command(ssh_host, remote_cwd, program, &spawn_args)?;
        let child = cmd
            .spawn()
            .map_err(|e| format!("Could not launch SSH to `{ssh_host}` for `{program}`: {e}"))?;
        Self::attach_child(child, resolved_harness, initial_caps, adapter)
    }

    fn attach_child(
        mut child: Child,
        resolved_harness: String,
        initial_caps: HarnessCapabilities,
        adapter: Arc<dyn HarnessAdapter>,
    ) -> Result<(Arc<Self>, EventReceiver), String> {
        let stdin = child.stdin.take().ok_or_else(|| "ACP child stdin unavailable".to_owned())?;
        let stdout = child.stdout.take().ok_or_else(|| "ACP child stdout unavailable".to_owned())?;
        let stderr = child.stderr.take().ok_or_else(|| "ACP child stderr unavailable".to_owned())?;

        let (write_tx, write_rx) = std_mpsc::channel::<String>();
        let (event_tx, event_rx) = event_channel();

        let client = Arc::new(Self {
            writer: Mutex::new(Some(write_tx)),
            next_id: AtomicU64::new(1),
            session_id: Arc::new(Mutex::new(None)),
            supports_images: AtomicBool::new(initial_caps.images),
            supports_steering: AtomicBool::new(initial_caps.steering),
            capabilities: Mutex::new(initial_caps),
            resolved_harness,
            cancel_requested: AtomicBool::new(false),
            child: Arc::new(Mutex::new(Some(child))),
            closed: AtomicBool::new(false),
            adapter,
        });

        // Dedicated writer thread so UI calls never block on a full pipe.
        thread::spawn(move || {
            let mut stdin = stdin;
            while let Ok(line) = write_rx.recv() {
                if stdin.write_all(line.as_bytes()).is_err() || stdin.write_all(b"\n").is_err() || stdin.flush().is_err() {
                    break;
                }
            }
        });

        // Capture the tail of stderr so startup/protocol failures surface clearly,
        // and emit real-time outage/retry notices while the subprocess is still alive.
        let stderr_tail: Arc<Mutex<VecDeque<String>>> = Arc::new(Mutex::new(VecDeque::with_capacity(STDERR_TAIL_LINES)));
        let stderr_buf = stderr_tail.clone();
        let stderr_tx = event_tx.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            let mut last_notice: Option<crate::outage::SessionOutageSignal> = None;
            for line in reader.lines().map_while(Result::ok) {
                if let Some(sig) = crate::outage::classify_stderr_line(&line) {
                    if last_notice.as_ref() != Some(&sig) {
                        last_notice = Some(sig.clone());
                        let _ = stderr_tx.try_send(AcpEvent::OutageNotice(sig));
                    }
                }
                let mut q = stderr_buf.lock().unwrap_or_else(|e| e.into_inner());
                if q.len() >= STDERR_TAIL_LINES {
                    q.pop_front();
                }
                q.push_back(line);
            }
        });

        // Stdout JSON-RPC / JSON-lines reader thread.
        let reader_client = client.clone();
        thread::spawn(move || {
            read_loop(reader_client, stdout, event_tx, stderr_tail);
        });
        client.adapter.on_spawn(&client)?;

        Ok((client, event_rx))
    }

    pub(super) fn send_prompt_blocks(&self, blocks: &[PromptBlock]) -> Result<(), String> {
        self.adapter.send_prompt_blocks(self, blocks)
    }

    pub(super) fn supports_steering(&self) -> bool {
        self.supports_steering.load(Ordering::Relaxed)
    }

    pub(super) fn capabilities(&self) -> HarnessCapabilities {
        *self.capabilities.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn list_sessions(
        &self,
        cwd: &str,
        cursor: Option<&str>,
    ) -> Result<crate::acp_sessions::SessionListPage, String> {
        self.adapter.list_sessions(self, cwd, cursor)
    }

    pub(super) fn reconnect_mcp(&self, server_name: &str) -> Result<(), String> {
        self.adapter.reconnect_mcp(self, server_name)
    }

    pub(super) fn steer_prompt_blocks(&self, blocks: &[PromptBlock]) -> Result<(), String> {
        self.adapter.steer_prompt_blocks(self, blocks)
    }

    pub(super) fn cancel(&self) {
        self.cancel_requested.store(true, Ordering::Relaxed);
        self.adapter.cancel(self);
    }

    pub(super) fn set_mode(&self, mode_id: &str) -> Result<(), String> {
        self.adapter.set_mode(self, mode_id)
    }

    pub(super) fn set_model(&self, config_id: Option<&str>, model_id: &str) -> Result<(), String> {
        self.adapter.set_model(self, config_id, model_id)
    }

    pub(super) fn set_config_option(&self, config_id: &str, value: &str) -> Result<(), String> {
        self.adapter.set_config_option(self, config_id, value)
    }

    pub(super) fn respond_permission(&self, request_id: Value, option_id: Option<&str>) {
        self.adapter.respond_permission(self, request_id, option_id);
    }

    pub(super) fn respond_elicitation(&self, request_id: Value, action: &str, content: Option<Value>) {
        self.adapter.respond_elicitation(self, request_id, action, content);
    }

    pub(super) fn send_json(&self, value: &Value) -> Result<(), String> {
        let line = serde_json::to_string(value).map_err(|e| e.to_string())?;
        let guard = self.writer.lock().unwrap_or_else(|e| e.into_inner());
        let tx = guard.as_ref().ok_or_else(|| "ACP connection is closed".to_owned())?;
        tx.send(line).map_err(|_| "ACP process stdin closed".to_owned())
    }

    /// Closes stdin and kills the child process (and its process group). Safe to call multiple times.
    pub(super) fn close(&self) {
        if self.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        self.adapter.on_close();
        // Dropping the sender closes stdin on the writer thread.
        self.writer.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(mut child) = self.child.lock().unwrap_or_else(|e| e.into_inner()).take() {
            #[cfg(unix)]
            {
                let pid = child.id() as libc::pid_t;
                if pid > 0 {
                    // SAFETY: child was spawned with `setpgid(0, 0)`, so `pid` is its process group.
                    unsafe {
                        libc::killpg(pid, libc::SIGTERM);
                    }
                }
            }
            let _ = child.kill();
            #[cfg(unix)]
            {
                let pid = child.id() as libc::pid_t;
                if pid > 0 {
                    // SAFETY: child has not been waited yet, so its pid/pgid cannot have been reused.
                    unsafe {
                        libc::killpg(pid, libc::SIGKILL);
                    }
                }
            }
            let _ = child.wait();
        }
    }
}

fn read_loop(
    client: Arc<LocalClient>,
    stdout: std::process::ChildStdout,
    tx: EventSender,
    stderr_tail: Arc<Mutex<VecDeque<String>>>,
) {
    let reader = BufReader::new(stdout);
    for line in reader.lines() {
        let Ok(line) = line else {
            break;
        };
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        client.adapter.handle_message(&client, &msg, &tx);
    }
    let code = client
        .child
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
        .and_then(|mut c| c.wait().ok())
        .and_then(|s| s.code());
    // Give stderr reader a brief moment to flush remaining lines on fast exit.
    thread::sleep(std::time::Duration::from_millis(20));
    let stderr = stderr_tail
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .cloned()
        .collect::<Vec<_>>()
        .join("\n");
    let _ = tx.send(AcpEvent::Exited { code, stderr });
}
