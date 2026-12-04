use crate::acp::*;

pub(in crate::acp) struct AcpAdapter {
    cwd: String,
    mcp_servers: Vec<McpServerConfig>,
    start_mode: Mutex<SessionStartMode>,
    pending: Mutex<HashMap<u64, PendingMethod>>,
    list_waiters: Mutex<HashMap<u64, std_mpsc::Sender<Result<crate::acp_sessions::SessionListPage, String>>>>,
    read_state: Mutex<ReadState>,
    terminals: crate::acp::host_caps::TerminalManager,
}

impl AcpAdapter {
    pub(in crate::acp) fn new(cwd: String, mcp_servers: Vec<McpServerConfig>, start_mode: SessionStartMode) -> Self {
        Self {
            cwd,
            mcp_servers,
            start_mode: Mutex::new(start_mode),
            pending: Mutex::new(HashMap::new()),
            list_waiters: Mutex::new(HashMap::new()),
            read_state: Mutex::new(ReadState::new()),
            terminals: crate::acp::host_caps::TerminalManager::new(),
        }
    }

    pub(in crate::acp) fn send_request(
        &self,
        client: &LocalClient,
        kind: PendingMethod,
        method: &str,
        params: Value,
    ) -> Result<(), String> {
        self.send_request_id(client, kind, method, params).map(|_| ())
    }

    fn send_request_id(
        &self,
        client: &LocalClient,
        kind: PendingMethod,
        method: &str,
        params: Value,
    ) -> Result<u64, String> {
        let id = client.next_id.fetch_add(1, Ordering::Relaxed);
        self.pending.lock().unwrap_or_else(|e| e.into_inner()).insert(id, kind);
        let res = client.send_json(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        if res.is_err() {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id);
        }
        res.map(|()| id)
    }

    fn send_initialize(&self, client: &LocalClient) -> Result<(), String> {
        self.send_request(
            client,
            PendingMethod::Initialize,
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "clientCapabilities": {
                    "fs": {
                        "readTextFile": true,
                        "writeTextFile": true
                    },
                    "terminal": true,
                    "elicitation": {
                        "form": {}
                    }
                },
                "clientInfo": {
                    "name": "rivet",
                    "title": "Rivet",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )
    }

    pub(in crate::acp) fn send_session_new(
        &self,
        client: &LocalClient,
        cwd: &str,
        mcp_servers: &[&McpServerConfig],
    ) -> Result<(), String> {
        let mcp_servers: Vec<Value> = mcp_servers.iter().map(|s| s.to_json()).collect();
        self.send_request(
            client,
            PendingMethod::SessionNew,
            "session/new",
            json!({
                "cwd": cwd,
                "mcpServers": mcp_servers,
            }),
        )
    }

    pub(in crate::acp) fn send_session_load(
        &self,
        client: &LocalClient,
        cwd: &str,
        session_id: String,
        mcp_servers: &[&McpServerConfig],
    ) -> Result<(), String> {
        let mcp_servers: Vec<Value> = mcp_servers.iter().map(|s| s.to_json()).collect();
        self.send_request(
            client,
            PendingMethod::SessionLoad(session_id.clone()),
            "session/load",
            json!({
                "sessionId": session_id,
                "cwd": cwd,
                "mcpServers": mcp_servers,
            }),
        )
    }

    pub(in crate::acp) fn send_session_resume(
        &self,
        client: &LocalClient,
        cwd: &str,
        session_id: String,
        mcp_servers: &[&McpServerConfig],
    ) -> Result<(), String> {
        let mcp_servers: Vec<Value> = mcp_servers.iter().map(|s| s.to_json()).collect();
        self.send_request(
            client,
            PendingMethod::SessionResume(session_id.clone()),
            "session/resume",
            json!({
                "sessionId": session_id,
                "cwd": cwd,
                "mcpServers": mcp_servers,
            }),
        )
    }

    pub(in crate::acp) fn send_session_fork(
        &self,
        client: &LocalClient,
        cwd: &str,
        session_id: String,
        mcp_servers: &[&McpServerConfig],
    ) -> Result<(), String> {
        let mcp_servers: Vec<Value> = mcp_servers.iter().map(|s| s.to_json()).collect();
        self.send_request(
            client,
            PendingMethod::SessionFork(session_id.clone()),
            "session/fork",
            json!({
                "sessionId": session_id,
                "cwd": cwd,
                "mcpServers": mcp_servers,
            }),
        )
    }

    pub(in crate::acp) fn send_set_model(
        &self,
        client: &LocalClient,
        model_id: &str,
        allow_fallback: bool,
    ) -> Result<(), String> {
        let session_id = client
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "Session is not ready yet".to_owned())?;
        self.send_request(
            client,
            PendingMethod::SessionSetModel {
                model_id: model_id.to_owned(),
                allow_fallback,
            },
            "session/set_model",
            json!({
                "sessionId": session_id,
                "modelId": model_id,
            }),
        )
    }

    pub(in crate::acp) fn send_set_config_option(
        &self,
        client: &LocalClient,
        config_id: &str,
        value: &str,
        allow_fallback: bool,
    ) -> Result<(), String> {
        let session_id = client
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "Session is not ready yet".to_owned())?;
        self.send_request(
            client,
            PendingMethod::SessionSetConfigOption {
                config_id: config_id.to_owned(),
                value: value.to_owned(),
                allow_fallback,
            },
            "session/set_config_option",
            json!({
                "sessionId": session_id,
                "configId": config_id,
                "value": value,
            }),
        )
    }

    fn respond_invalid_params(&self, client: &LocalClient, request_id: Value, message: &str) {
        let _ = client.send_json(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {
                "code": -32602,
                "message": message,
            },
        }));
    }

    fn respond_method_not_found(&self, client: &LocalClient, request_id: Value, method: &str) {
        let _ = client.send_json(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "error": {
                "code": -32601,
                "message": format!("Method not supported by Rivet ACP client: {method}"),
            },
        }));
    }
}

fn encode_acp_prompt_blocks(blocks: &[PromptBlock], caps: HarnessCapabilities) -> Vec<Value> {
    blocks
        .iter()
        .filter_map(|b| match b {
            PromptBlock::Text(t) => (!t.is_empty()).then(|| json!({ "type": "text", "text": t })),
            PromptBlock::Image { mime_type, data } if caps.images => Some(json!({
                "type": "image",
                "mimeType": mime_type,
                "data": data,
            })),
            PromptBlock::Image { .. } => None,
            PromptBlock::ResourceLink { uri, name, title, description, mime_type } => {
                let mut obj = serde_json::Map::new();
                obj.insert("type".into(), json!("resource_link"));
                obj.insert("uri".into(), json!(uri));
                obj.insert("name".into(), json!(name));
                if let Some(t) = title {
                    obj.insert("title".into(), json!(t));
                }
                if let Some(d) = description {
                    obj.insert("description".into(), json!(d));
                }
                if let Some(m) = mime_type {
                    obj.insert("mimeType".into(), json!(m));
                }
                Some(Value::Object(obj))
            }
            PromptBlock::Resource { uri, mime_type, text, blob } if caps.embedded_context => {
                let mut res = serde_json::Map::new();
                res.insert("uri".into(), json!(uri));
                if let Some(m) = mime_type {
                    res.insert("mimeType".into(), json!(m));
                }
                if let Some(t) = text {
                    res.insert("text".into(), json!(t));
                }
                if let Some(b) = blob {
                    res.insert("blob".into(), json!(b));
                }
                Some(json!({ "type": "resource", "resource": Value::Object(res) }))
            }
            PromptBlock::Resource { .. } => b
                .to_fallback_text()
                .map(|t| json!({ "type": "text", "text": t })),
        })
        .collect()
}

impl HarnessAdapter for AcpAdapter {
    fn on_spawn(&self, client: &LocalClient) -> Result<(), String> {
        self.send_initialize(client)
    }

    fn send_prompt_blocks(&self, client: &LocalClient, blocks: &[PromptBlock]) -> Result<(), String> {
        let session_id = client
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "Session is not ready yet".to_owned())?;
        let prompt = encode_acp_prompt_blocks(blocks, client.capabilities());
        if prompt.is_empty() {
            return Err("Prompt has no sendable content".into());
        }
        client.cancel_requested.store(false, Ordering::Relaxed);
        self.send_request(
            client,
            PendingMethod::SessionPrompt,
            "session/prompt",
            json!({
                "sessionId": session_id,
                "prompt": prompt,
            }),
        )
    }

    fn steer_prompt_blocks(&self, client: &LocalClient, blocks: &[PromptBlock]) -> Result<(), String> {
        let session_id = client
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "Session is not ready yet".to_owned())?;
        if !client.supports_steering.load(Ordering::Relaxed) {
            return Err("Agent does not support mid-turn steering".into());
        }
        let prompt = encode_acp_prompt_blocks(blocks, client.capabilities());
        if prompt.is_empty() {
            return Err("Prompt has no sendable content".into());
        }
        self.send_request(
            client,
            PendingMethod::SessionSteering,
            "_session/steering",
            json!({
                "sessionId": session_id,
                "prompt": prompt,
                "_meta": {
                    "steering": {
                        "idleBehavior": "promptRequired"
                    }
                }
            }),
        )
    }

    fn cancel(&self, client: &LocalClient) {
        let Some(session_id) = client.session_id.lock().unwrap_or_else(|e| e.into_inner()).clone() else {
            return;
        };
        let _ = client.send_json(&json!({
            "jsonrpc": "2.0",
            "method": "session/cancel",
            "params": { "sessionId": session_id },
        }));
    }

    fn set_mode(&self, client: &LocalClient, mode_id: &str) -> Result<(), String> {
        let session_id = client
            .session_id
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
            .ok_or_else(|| "Session is not ready yet".to_owned())?;
        self.send_request(
            client,
            PendingMethod::SessionSetMode(mode_id.to_owned()),
            "session/set_mode",
            json!({
                "sessionId": session_id,
                "modeId": mode_id,
            }),
        )
    }

    fn set_model(&self, client: &LocalClient, config_id: Option<&str>, model_id: &str) -> Result<(), String> {
        if client.session_id.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return Err("Session is not ready yet".to_owned());
        }
        if let Some(cid) = config_id.map(str::trim).filter(|s| !s.is_empty()) {
            self.send_set_config_option(client, cid, model_id, true)
        } else {
            self.send_set_model(client, model_id, true)
        }
    }

    fn set_config_option(&self, client: &LocalClient, config_id: &str, value: &str) -> Result<(), String> {
        if client.session_id.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return Err("Session is not ready yet".to_owned());
        }
        self.send_set_config_option(client, config_id, value, false)
    }

    fn respond_permission(&self, client: &LocalClient, request_id: Value, option_id: Option<&str>) {
        let outcome = match option_id {
            Some(id) => json!({ "outcome": "selected", "optionId": id }),
            None => json!({ "outcome": "cancelled" }),
        };
        let _ = client.send_json(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": { "outcome": outcome },
        }));
    }

    fn respond_elicitation(
        &self,
        client: &LocalClient,
        request_id: Value,
        action: &str,
        content: Option<Value>,
    ) {
        let mut result = serde_json::Map::new();
        result.insert("action".into(), json!(action));
        if let Some(c) = content {
            result.insert("content".into(), c);
        }
        let _ = client.send_json(&json!({
            "jsonrpc": "2.0",
            "id": request_id,
            "result": Value::Object(result),
        }));
    }

    fn list_sessions(
        &self,
        client: &LocalClient,
        cwd: &str,
        cursor: Option<&str>,
    ) -> Result<crate::acp_sessions::SessionListPage, String> {
        let caps = client.capabilities();
        if !caps.list_sessions {
            return Err("This agent does not support listing sessions".into());
        }
        let mut params = json!({ "cwd": cwd });
        if let Some(c) = cursor.filter(|s| !s.is_empty()) {
            params["cursor"] = Value::String(c.to_owned());
        }
        let (tx, rx) = std_mpsc::channel();
        let req_id = client.next_id.fetch_add(1, Ordering::Relaxed);
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_id, PendingMethod::SessionList);
        self.list_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_id, tx);
        let send_res = client.send_json(&json!({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "session/list",
            "params": params,
        }));
        if let Err(e) = send_res {
            self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&req_id);
            self.list_waiters.lock().unwrap_or_else(|e| e.into_inner()).remove(&req_id);
            return Err(e);
        }
        match rx.recv_timeout(Duration::from_secs(15)) {
            Ok(res) => res,
            Err(_) => {
                self.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&req_id);
                self.list_waiters.lock().unwrap_or_else(|e| e.into_inner()).remove(&req_id);
                Err("session/list timed out".into())
            }
        }
    }

    fn handle_message(&self, client: &LocalClient, msg: &Value, tx: &EventSender) {
        let mut start_mode = self.start_mode.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = self.read_state.lock().unwrap_or_else(|e| e.into_inner());
        handle_message(self, client, &self.cwd, &self.mcp_servers, &mut start_mode, msg, &mut state, tx);
    }

    fn on_close(&self) {
        self.terminals.kill_all();
    }
}

pub(in crate::acp) struct ReadState {
    pub(in crate::acp) agent_name: Option<String>,
    pub(in crate::acp) supports_http_mcp: bool,
    pub(in crate::acp) supports_sse_mcp: bool,
    pub(in crate::acp) current_model: Option<String>,
    pub(in crate::acp) has_authoritative_usage: bool,
    pub(in crate::acp) last_usage: Option<ContextUsage>,
}

impl ReadState {
    pub(in crate::acp) fn new() -> Self {
        Self {
            agent_name: None,
            supports_http_mcp: false,
            supports_sse_mcp: false,
            current_model: None,
            has_authoritative_usage: false,
            last_usage: None,
        }
    }

    pub(in crate::acp) fn reset_session_usage(&mut self) {
        self.current_model = None;
        self.has_authoritative_usage = false;
        self.last_usage = None;
    }

    pub(in crate::acp) fn note_model(&mut self, next: Option<&str>) {
        let Some(next) = next.map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        if self.current_model.as_deref().is_some_and(|prev| prev != next) {
            if let Some(u) = self.last_usage.as_mut() {
                u.size = None;
            }
        }
        self.current_model = Some(next.to_owned());
    }

    pub(in crate::acp) fn apply_parsed_usage(
        &mut self,
        parsed: ParsedUsage,
        allow_size_only_zero: bool,
        allow_fallback_zero: bool,
    ) -> Option<ContextUsage> {
        let prev_used = self.last_usage.map(|u| u.used);
        let prev_size = self.last_usage.and_then(|u| u.size);
        let effective_size = parsed.size.or(prev_size);

        match parsed.kind {
            UsageKind::Context => {
                if let Some(used) = parsed.used {
                    self.has_authoritative_usage = true;
                    let next = ContextUsage { used, size: effective_size };
                    self.last_usage = Some(next);
                    Some(next)
                } else if let Some(size) = parsed.size {
                    if let Some(used) = prev_used {
                        let next = ContextUsage { used, size: Some(size) };
                        self.last_usage = Some(next);
                        Some(next)
                    } else if allow_size_only_zero {
                        let next = ContextUsage { used: 0, size: Some(size) };
                        self.last_usage = Some(next);
                        Some(next)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
            UsageKind::TurnFallback => {
                if self.has_authoritative_usage {
                    // Never let cumulative per-turn or per-call billable tokens clobber
                    // an authoritative context-window reading. Only adopt a newly learned
                    // window size while preserving the real `used` count.
                    if let (Some(used), None, Some(size)) = (prev_used, prev_size, parsed.size) {
                        let next = ContextUsage { used, size: Some(size) };
                        self.last_usage = Some(next);
                        return Some(next);
                    }
                    return None;
                }
                if let Some(used) = parsed.used {
                    if used == 0 && !allow_fallback_zero && prev_used.is_some_and(|u| u > 0) {
                        if let (Some(prev_u), None, Some(size)) = (prev_used, prev_size, parsed.size) {
                            let next = ContextUsage { used: prev_u, size: Some(size) };
                            self.last_usage = Some(next);
                            return Some(next);
                        }
                        return None;
                    }
                    let next = ContextUsage { used, size: effective_size };
                    self.last_usage = Some(next);
                    Some(next)
                } else if let Some(size) = parsed.size {
                    if let Some(used) = prev_used {
                        let next = ContextUsage { used, size: Some(size) };
                        self.last_usage = Some(next);
                        Some(next)
                    } else if allow_size_only_zero {
                        let next = ContextUsage { used: 0, size: Some(size) };
                        self.last_usage = Some(next);
                        Some(next)
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        }
    }

    pub(in crate::acp) fn filter_mcp_servers<'a>(&self, servers: &'a [McpServerConfig]) -> Vec<&'a McpServerConfig> {
        servers
            .iter()
            .filter(|s| match s {
                McpServerConfig::Stdio { .. } => true,
                McpServerConfig::Http { .. } => self.supports_http_mcp,
                McpServerConfig::Sse { .. } => self.supports_sse_mcp,
            })
            .collect()
    }
}


pub(in crate::acp) fn handle_message(
    adapter: &AcpAdapter,
    client: &LocalClient,
    cwd: &str,
    mcp_servers: &[McpServerConfig],
    start_mode: &mut SessionStartMode,
    msg: &Value,
    state: &mut ReadState,
    tx: &EventSender,
) {
    let has_method = msg.get("method").and_then(Value::as_str);
    let has_id = msg.get("id").filter(|v| !v.is_null());

    // 1. Inbound request from agent (has both method and id).
    if let (Some(method), Some(id)) = (has_method, has_id) {
        if method == "session/request_permission" {
            if let Some(req) = parse_permission_request(id.clone(), msg.get("params")) {
                let _ = tx.send(AcpEvent::PermissionRequest(req));
                return;
            }
        }
        if method == "elicitation/create" {
            match parse_elicitation_request(id.clone(), msg.get("params")) {
                Ok(req) => {
                    let _ = tx.send(AcpEvent::ElicitationRequest(req));
                }
                Err(reason) => {
                    adapter.respond_invalid_params(client, id.clone(), reason);
                }
            }
            return;
        }
        if method == "terminal/wait_for_exit" {
            adapter.terminals.wait_for_exit_async(client, id.clone(), msg.get("params"));
            return;
        }
        let host_result = match method {
            "fs/read_text_file" => Some(crate::acp::host_caps::handle_fs_read_text_file(cwd, msg.get("params"))),
            "fs/write_text_file" => Some(crate::acp::host_caps::handle_fs_write_text_file(cwd, msg.get("params"), tx)),
            "terminal/create" => Some(adapter.terminals.create(cwd, msg.get("params"))),
            "terminal/output" => Some(adapter.terminals.output(msg.get("params"))),
            "terminal/kill" => Some(adapter.terminals.kill(msg.get("params"))),
            "terminal/release" => Some(adapter.terminals.release(msg.get("params"))),
            _ => None,
        };
        if let Some(res) = host_result {
            match res {
                Ok(result) => {
                    let _ = client.send_json(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result,
                    }));
                }
                Err((code, message)) => {
                    let _ = client.send_json(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": code, "message": message },
                    }));
                }
            }
            return;
        }
        adapter.respond_method_not_found(client, id.clone(), method);
        return;
    }

    // 2. Inbound notification from agent (method, no id).
    if let Some(method) = has_method {
        if method == "session/update" {
            for event in parse_session_updates_with_state(msg.get("params"), state) {
                let _ = tx.send(event);
            }
        } else if matches!(method, "$/logMessage" | "notifications/message" | "window/logMessage" | "session/error") {
            let text = msg
                .get("params")
                .and_then(|p| {
                    p.get("message")
                        .or_else(|| p.get("data"))
                        .or_else(|| p.get("error"))
                        .and_then(Value::as_str)
                });
            if let Some(raw) = text {
                if let Some(sig) = crate::outage::classify_error_text(raw) {
                    let _ = tx.send(AcpEvent::OutageNotice(sig));
                }
            }
        }
        return;
    }

    // 3. Response to one of our requests (id, no method).
    let Some(id) = has_id.and_then(Value::as_u64) else {
        return;
    };
    let Some(kind) = adapter.pending.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) else {
        return;
    };

    if let Some(err) = msg.get("error") {
        let code = err.get("code").and_then(Value::as_i64);
        let message = err.get("message").and_then(Value::as_str).unwrap_or("ACP request failed").to_owned();
        match kind {
            PendingMethod::SessionPrompt => {
                let cancelled = client.cancel_requested.swap(false, Ordering::Relaxed);
                let stop_reason = cancelled.then(|| "cancelled".to_owned());
                let _ = tx.send(AcpEvent::TurnDone { stop_reason, error: Some(message) });
            }
            PendingMethod::SessionSteering => {
                let _ = tx.send(AcpEvent::SteerCompleted {
                    prompt_required: false,
                    error: Some(message),
                });
            }
            PendingMethod::SessionLoad(_) | PendingMethod::SessionResume(_) | PendingMethod::SessionFork(_) => {
                // Stored/forked session may no longer exist on disk; fall back to a fresh session.
                state.reset_session_usage();
                let servers = state.filter_mcp_servers(mcp_servers);
                if let Err(e) = adapter.send_session_new(client, cwd, &servers) {
                    let _ = tx.send(AcpEvent::Error(e));
                }
            }
            PendingMethod::SessionList => {
                if let Some(waiter) = adapter.list_waiters.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) {
                    let _ = waiter.send(Err(message));
                }
            }
            PendingMethod::SessionSetMode(mode_id) if code == Some(-32601) => {
                if let Err(e) = adapter.send_set_config_option(client, "mode", &mode_id, false) {
                    let _ = tx.send(AcpEvent::Error(e));
                }
            }
            PendingMethod::SessionSetModel { model_id, allow_fallback: true } if code == Some(-32601) => {
                if let Err(e) = adapter.send_set_config_option(client, "model", &model_id, false) {
                    let _ = tx.send(AcpEvent::Error(e));
                }
            }
            PendingMethod::SessionSetConfigOption { config_id, value, allow_fallback: true }
                if code == Some(-32601) && config_id.eq_ignore_ascii_case("model") =>
            {
                if let Err(e) = adapter.send_set_model(client, &value, false) {
                    let _ = tx.send(AcpEvent::Error(e));
                }
            }
            PendingMethod::Initialize
            | PendingMethod::SessionNew
            | PendingMethod::SessionSetMode(_)
            | PendingMethod::SessionSetModel { .. }
            | PendingMethod::SessionSetConfigOption { .. } => {
                let _ = tx.send(AcpEvent::Error(message));
            }
        }
        return;
    }

    let result = msg.get("result").unwrap_or(&Value::Null);
    match kind {
        PendingMethod::Initialize => {
            state.agent_name = result
                .get("agentInfo")
                .and_then(|i| i.get("title").or_else(|| i.get("name")))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let caps = result.get("agentCapabilities");
            state.supports_http_mcp = caps
                .and_then(|c| c.get("mcpCapabilities"))
                .and_then(|m| m.get("http"))
                .and_then(Value::as_bool)
                == Some(true);
            state.supports_sse_mcp = caps
                .and_then(|c| c.get("mcpCapabilities"))
                .and_then(|m| m.get("sse"))
                .and_then(Value::as_bool)
                == Some(true);
            let supports_images = caps
                .and_then(|c| c.get("promptCapabilities"))
                .and_then(|p| p.get("image"))
                .and_then(Value::as_bool)
                == Some(true);
            let supports_embedded_context = caps
                .and_then(|c| c.get("promptCapabilities"))
                .and_then(|p| p.get("embeddedContext"))
                .and_then(Value::as_bool)
                == Some(true);
            client.supports_images.store(supports_images, Ordering::Relaxed);
            let supports_steering = result
                .get("_meta")
                .or_else(|| caps.and_then(|c| c.get("_meta")))
                .and_then(|m| m.get("steering"))
                .and_then(|s| s.get("supported"))
                .and_then(Value::as_bool)
                == Some(true);
            client.supports_steering.store(supports_steering, Ordering::Relaxed);
            let supports_load = caps.and_then(|c| c.get("loadSession")).and_then(Value::as_bool) == Some(true);
            let session_caps = caps.and_then(|c| c.get("sessionCapabilities"));
            let supports_list = session_caps.and_then(|s| s.get("list")).is_some_and(|v| !v.is_null() && v != &Value::Bool(false));
            let supports_fork = session_caps.and_then(|s| s.get("fork")).is_some_and(|v| !v.is_null() && v != &Value::Bool(false));
            let supports_resume = session_caps.and_then(|s| s.get("resume")).is_some_and(|v| !v.is_null() && v != &Value::Bool(false));
            *client.capabilities.lock().unwrap_or_else(|e| e.into_inner()) = HarnessCapabilities {
                images: supports_images,
                embedded_context: supports_embedded_context,
                steering: supports_steering,
                load_session: supports_load,
                list_sessions: supports_list,
                fork_session: supports_fork,
                resume_session: supports_resume,
            };
            let servers = state.filter_mcp_servers(mcp_servers);
            let mode = std::mem::take(start_mode);
            let start = match mode {
                SessionStartMode::Fork(sid) if supports_fork && !sid.is_empty() => {
                    adapter.send_session_fork(client, cwd, sid, &servers)
                }
                SessionStartMode::Resume(sid) if supports_resume && !sid.is_empty() => {
                    adapter.send_session_resume(client, cwd, sid, &servers)
                }
                SessionStartMode::Resume(sid) | SessionStartMode::Load(sid) if supports_load && !sid.is_empty() => {
                    adapter.send_session_load(client, cwd, sid, &servers)
                }
                _ => adapter.send_session_new(client, cwd, &servers),
            };
            if let Err(e) = start {
                let _ = tx.send(AcpEvent::Error(e));
            }
        }
        PendingMethod::SessionNew => {
            if let Some(sid) = result.get("sessionId").and_then(Value::as_str).map(str::to_owned) {
                *client.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.clone());
                let models = extract_models(result);
                let model = extract_model_from_config_options(result.get("configOptions"))
                    .or_else(|| models.as_ref().and_then(|m| m.current_name().map(str::to_owned)));
                let modes = extract_modes(result);
                state.note_model(model.as_deref());
                if let Some(parsed) = extract_usage_from_value(result, None, state.last_usage.and_then(|u| u.size), false, false) {
                    if let Some(usage) = state.apply_parsed_usage(parsed, true, true) {
                        let _ = tx.send(AcpEvent::Usage(usage));
                    }
                }
                let _ = tx.send(AcpEvent::Ready {
                    session_id: sid,
                    agent_name: state.agent_name.clone(),
                    model,
                    models,
                    modes,
                });
                let cfg_opts: Vec<SessionConfigOption> = parse_config_options(result.get("configOptions"))
                    .into_iter()
                    .filter(|o| !o.is_model_or_mode())
                    .collect();
                if !cfg_opts.is_empty() {
                    let _ = tx.send(AcpEvent::ConfigOptions(cfg_opts));
                }
            } else {
                let _ = tx.send(AcpEvent::Error("session/new returned no sessionId".into()));
            }
        }
        PendingMethod::SessionLoad(sid) | PendingMethod::SessionResume(sid) | PendingMethod::SessionFork(sid) => {
            let resolved_sid = result
                .get("sessionId")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or(sid);
            *client.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(resolved_sid.clone());
            let models = extract_models(result);
            let model = extract_model_from_config_options(result.get("configOptions"))
                .or_else(|| models.as_ref().and_then(|m| m.current_name().map(str::to_owned)));
            let modes = extract_modes(result);
            state.note_model(model.as_deref());
            if let Some(parsed) = extract_usage_from_value(result, None, state.last_usage.and_then(|u| u.size), false, false) {
                if let Some(usage) = state.apply_parsed_usage(parsed, true, false) {
                    let _ = tx.send(AcpEvent::Usage(usage));
                }
            }
            let _ = tx.send(AcpEvent::Ready {
                session_id: resolved_sid,
                agent_name: state.agent_name.clone(),
                model,
                models,
                modes,
            });
            let cfg_opts: Vec<SessionConfigOption> = parse_config_options(result.get("configOptions"))
                .into_iter()
                .filter(|o| !o.is_model_or_mode())
                .collect();
            if !cfg_opts.is_empty() {
                let _ = tx.send(AcpEvent::ConfigOptions(cfg_opts));
            }
        }
        PendingMethod::SessionList => {
            let page = crate::acp_sessions::parse_session_list_page(result);
            if let Some(waiter) = adapter.list_waiters.lock().unwrap_or_else(|e| e.into_inner()).remove(&id) {
                let _ = waiter.send(Ok(page));
            }
        }
        PendingMethod::SessionPrompt => {
            if let Some(parsed) = extract_usage_from_value(result, None, state.last_usage.and_then(|u| u.size), false, false) {
                if let Some(usage) = state.apply_parsed_usage(parsed, false, false) {
                    let _ = tx.send(AcpEvent::Usage(usage));
                }
            }
            let cancelled = client.cancel_requested.swap(false, Ordering::Relaxed);
            let stop_reason = if cancelled {
                Some("cancelled".to_owned())
            } else {
                result.get("stopReason").and_then(Value::as_str).map(str::to_owned)
            };
            let _ = tx.send(AcpEvent::TurnDone { stop_reason, error: None });
        }
        PendingMethod::SessionSteering => {
            let outcome = result.get("outcome").and_then(Value::as_str).unwrap_or("");
            match outcome {
                "promptRequired" => {
                    let _ = tx.send(AcpEvent::SteerCompleted {
                        prompt_required: true,
                        error: None,
                    });
                }
                "failed" => {
                    let msg = result
                        .get("message")
                        .or_else(|| result.get("error"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Mid-turn steering failed")
                        .to_owned();
                    let _ = tx.send(AcpEvent::SteerCompleted {
                        prompt_required: false,
                        error: Some(msg),
                    });
                }
                _ => {
                    let _ = tx.send(AcpEvent::SteerCompleted {
                        prompt_required: false,
                        error: None,
                    });
                }
            }
        }
        PendingMethod::SessionSetMode(mode_id) => {
            let _ = tx.send(AcpEvent::CurrentMode(mode_id));
        }
        PendingMethod::SessionSetModel { model_id, .. } => {
            if let Some(models) = extract_models(result) {
                if let Some(name) = models.current_name().map(str::to_owned) {
                    state.note_model(Some(&name));
                    let _ = tx.send(AcpEvent::Model(name));
                } else {
                    state.note_model(Some(&models.current_id));
                }
                let _ = tx.send(AcpEvent::Models(models));
            } else {
                state.note_model(Some(&model_id));
                let _ = tx.send(AcpEvent::CurrentModel(model_id));
            }
            if let Some(parsed) = extract_usage_from_value(result, None, state.last_usage.and_then(|u| u.size), false, false) {
                if let Some(usage) = state.apply_parsed_usage(parsed, false, false) {
                    let _ = tx.send(AcpEvent::Usage(usage));
                }
            }
        }
        PendingMethod::SessionSetConfigOption { config_id, value, .. } => {
            let mut emitted_specific = false;
            let cfg_opts: Vec<SessionConfigOption> = parse_config_options(result.get("configOptions"))
                .into_iter()
                .filter(|o| !o.is_model_or_mode())
                .collect();
            if !cfg_opts.is_empty() {
                let _ = tx.send(AcpEvent::ConfigOptions(cfg_opts));
                emitted_specific = true;
            }
            if let Some(modes) = extract_modes_from_config_options(result.get("configOptions")) {
                let _ = tx.send(AcpEvent::Modes(modes));
                emitted_specific = true;
            }
            if let Some(models) = extract_models_from_config_options(result.get("configOptions")) {
                if let Some(name) = models.current_name().map(str::to_owned) {
                    state.note_model(Some(&name));
                    let _ = tx.send(AcpEvent::Model(name));
                } else {
                    state.note_model(Some(&models.current_id));
                }
                let _ = tx.send(AcpEvent::Models(models));
                emitted_specific = true;
            } else if let Some(model) = extract_model_from_config_options(result.get("configOptions")) {
                state.note_model(Some(&model));
                let _ = tx.send(AcpEvent::Model(model));
                emitted_specific = true;
            }
            if !emitted_specific {
                if config_id.eq_ignore_ascii_case("mode") {
                    let _ = tx.send(AcpEvent::CurrentMode(value));
                } else if config_id.eq_ignore_ascii_case("model") {
                    state.note_model(Some(&value));
                    let _ = tx.send(AcpEvent::CurrentModel(value));
                }
            }
            if let Some(parsed) = extract_usage_from_value(result, None, state.last_usage.and_then(|u| u.size), false, false) {
                if let Some(usage) = state.apply_parsed_usage(parsed, false, false) {
                    let _ = tx.send(AcpEvent::Usage(usage));
                }
            }
        }
    }
}

pub(in crate::acp) fn parse_session_updates_with_state(params: Option<&Value>, state: &mut ReadState) -> Vec<AcpEvent> {
    let Some(update) = params.and_then(|p| p.get("update")) else {
        return Vec::new();
    };
    let kind = update.get("sessionUpdate").and_then(Value::as_str).unwrap_or("");
    let params_meta = params.and_then(|p| p.get("_meta"));
    if kind == "config_option_update" {
        let mut out = Vec::new();
        let opts = update.get("configOptions");
        let parsed_opts: Vec<SessionConfigOption> = parse_config_options(opts)
            .into_iter()
            .filter(|o| !o.is_model_or_mode())
            .collect();
        if !parsed_opts.is_empty() {
            out.push(AcpEvent::ConfigOptions(parsed_opts));
        }
        if let Some(model) = extract_model_from_config_options(opts) {
            state.note_model(Some(&model));
            out.push(AcpEvent::Model(model));
        }
        if let Some(models) = extract_models_from_config_options(opts) {
            if let Some(name) = models.current_name() {
                state.note_model(Some(name));
            }
            out.push(AcpEvent::Models(models));
        }
        if let Some(modes) = extract_modes_from_config_options(opts) {
            out.push(AcpEvent::Modes(modes));
        }
        if let Some(parsed) = extract_nested_usage(update, params_meta, state.last_usage.and_then(|u| u.size)) {
            if let Some(usage) = state.apply_parsed_usage(parsed, false, false) {
                out.push(AcpEvent::Usage(usage));
            }
        }
        return out;
    }
    if matches!(kind, "usage_update" | "context_usage_update" | "session_usage_update") {
        let fallback_size = state.last_usage.and_then(|u| u.size);
        let Some(mut parsed) = extract_usage_from_value(update, params_meta, fallback_size, true, true) else {
            return Vec::new();
        };
        parsed.kind = UsageKind::Context;
        return state
            .apply_parsed_usage(parsed, true, true)
            .map(AcpEvent::Usage)
            .into_iter()
            .collect();
    }
    let mut out: Vec<AcpEvent> = parse_session_update(params).into_iter().collect();
    // Never extract parent session context usage from tool_call / tool_call_update
    // notifications — those may carry subagent or tool-local token counts.
    if !matches!(kind, "tool_call" | "tool_call_update") && !matches!(out.first(), Some(AcpEvent::Usage(_))) {
        let fallback_size = state.last_usage.and_then(|u| u.size);
        if let Some(parsed) = extract_nested_usage(update, params_meta, fallback_size) {
            if let Some(usage) = state.apply_parsed_usage(parsed, false, false) {
                out.push(AcpEvent::Usage(usage));
            }
        }
    }
    out
}

#[cfg(test)]
pub(in crate::acp) fn parse_session_updates(params: Option<&Value>) -> Vec<AcpEvent> {
    let mut state = ReadState::new();
    parse_session_updates_with_state(params, &mut state)
}


pub(in crate::acp) fn parse_session_update(params: Option<&Value>) -> Option<AcpEvent> {
    let update = params?.get("update")?;
    let kind = update.get("sessionUpdate")?.as_str()?;
    match kind {
        "user_message_chunk" => extract_content_text(update.get("content")).map(AcpEvent::UserChunk),
        "agent_message_chunk" => extract_content_text(update.get("content")).map(AcpEvent::TextChunk),
        "agent_thought_chunk" => extract_content_text(update.get("content")).map(AcpEvent::ThoughtChunk),
        "tool_call" => {
            let id = update.get("toolCallId")?.as_str()?.to_owned();
            let name = update.get("name").and_then(Value::as_str).map(str::to_owned);
            let title = update
                .get("title")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| name.clone())
                .unwrap_or_else(|| "Tool call".to_owned());
            let tool_kind = update.get("kind").and_then(Value::as_str).map(str::to_owned);
            let status = update.get("status").and_then(Value::as_str).map_or(ToolStatus::Pending, ToolStatus::from_str);
            let (output, diffs) = extract_tool_content_and_diffs(update.get("content"), update.get("rawOutput"));
            let locations = extract_tool_locations(update.get("locations"));
            let raw_input = update.get("rawInput").filter(|v| !v.is_null()).cloned();
            Some(AcpEvent::ToolCall(ToolCallData {
                id,
                title,
                name,
                kind: tool_kind,
                status,
                output,
                raw_input,
                diffs,
                locations,
            }))
        }
        "tool_call_update" => {
            let id = update.get("toolCallId")?.as_str()?.to_owned();
            let title = update.get("title").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
            let name = update.get("name").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
            let tool_kind = update.get("kind").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
            let status = update.get("status").and_then(Value::as_str).map(ToolStatus::from_str);
            let (output_str, diffs_vec) = extract_tool_content_and_diffs(update.get("content"), update.get("rawOutput"));
            let output = (!output_str.is_empty()).then_some(output_str);
            let diffs = (!diffs_vec.is_empty()).then_some(diffs_vec);
            let locations_vec = extract_tool_locations(update.get("locations"));
            let locations = (!locations_vec.is_empty()).then_some(locations_vec);
            let raw_input = update.get("rawInput").filter(|v| !v.is_null()).cloned();
            Some(AcpEvent::ToolCallUpdate(ToolCallPatch {
                id,
                title,
                name,
                kind: tool_kind,
                status,
                output,
                raw_input,
                diffs,
                locations,
            }))
        }
        "plan" => {
            let entries = parse_plan_entries(update.get("entries"));
            Some(AcpEvent::Plan(entries))
        }
        "session_info_update" => update.get("title").and_then(Value::as_str).filter(|s| !s.is_empty()).map(|t| AcpEvent::Title(t.to_owned())),
        "current_mode_update" => update
            .get("currentModeId")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(|id| AcpEvent::CurrentMode(id.to_owned())),
        "config_option_update" => extract_model_from_config_options(update.get("configOptions")).map(AcpEvent::Model),
        "available_commands_update" => {
            let cmds = update
                .get("availableCommands")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| {
                            let name = c.get("name")?.as_str()?.trim();
                            if name.is_empty() {
                                return None;
                            }
                            let description = c.get("description").and_then(Value::as_str).unwrap_or("").trim().to_owned();
                            let hint = c
                                .get("input")
                                .and_then(|i| i.get("hint"))
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .map(str::to_owned);
                            Some(SlashCommand { name: name.to_owned(), description, hint })
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            Some(AcpEvent::AvailableCommands(cmds))
        }
        "usage_update" | "context_usage_update" | "session_usage_update" => {
            extract_context_usage(update).map(AcpEvent::Usage)
        }
        "retry" | "api_retry" | "error" | "warning" | "status_update" => {
            let raw = update
                .get("message")
                .or_else(|| update.get("error"))
                .or_else(|| update.get("reason"))
                .or_else(|| update.get("status"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .or_else(|| extract_content_text(update.get("content")));
            let is_retry = matches!(kind, "retry" | "api_retry");
            if let Some(sig) = raw.as_deref().and_then(crate::outage::classify_error_text).or_else(|| {
                is_retry.then(|| crate::outage::SessionOutageSignal {
                    kind: crate::outage::SessionOutageKind::Retrying,
                    title: "Retrying model request".to_owned(),
                    detail: raw.clone().unwrap_or_else(|| "Agent is retrying the model request".to_owned()),
                    retrying: true,
                })
            }) {
                return Some(AcpEvent::OutageNotice(sig));
            }
            if kind == "status_update" {
                return Some(AcpEvent::ActivityStatus(raw));
            }
            None
        }
        _ => None,
    }
}

pub(in crate::acp) fn parse_permission_request(request_id: Value, params: Option<&Value>) -> Option<PermissionRequest> {
    let params = params?;
    let tool = params.get("toolCall");
    let tool_call_id = tool.and_then(|t| t.get("toolCallId")).and_then(Value::as_str).map(str::to_owned);
    let name = tool
        .and_then(|t| t.get("name"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let kind = tool
        .and_then(|t| t.get("kind"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let title = tool
        .and_then(|t| t.get("title").or_else(|| t.get("name")))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .unwrap_or("Permission requested")
        .to_owned();
    let locations = tool
        .and_then(|t| t.get("locations"))
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|loc| loc.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let mut diffs = Vec::new();
    let mut content_texts = Vec::new();
    if let Some(arr) = tool.and_then(|t| t.get("content")).and_then(Value::as_array) {
        for item in arr {
            match item.get("type").and_then(Value::as_str) {
                Some("diff") => {
                    let path = item.get("path").and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
                    let old_text = item.get("oldText").and_then(Value::as_str).map(str::to_owned);
                    let new_text = item.get("newText").and_then(Value::as_str).unwrap_or("").to_owned();
                    diffs.push(PermissionDiff { path, old_text, new_text });
                }
                Some("content") => {
                    if let Some(text) = extract_content_text(item.get("content")) {
                        content_texts.push(text);
                    }
                }
                _ => {
                    if let Some(text) = extract_content_text(Some(item)) {
                        content_texts.push(text);
                    }
                }
            }
        }
    }
    let raw_input = tool.and_then(|t| t.get("rawInput")).filter(|v| !v.is_null()).cloned();
    let detail = raw_input
        .as_ref()
        .map(|v| serde_json::to_string_pretty(v).unwrap_or_default())
        .filter(|s| !s.is_empty())
        .or_else(|| (!content_texts.is_empty()).then(|| content_texts.join("\n")));
    let options = params
        .get("options")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|o| {
                    Some(PermissionOption {
                        option_id: o.get("optionId")?.as_str()?.to_owned(),
                        name: o.get("name")?.as_str()?.to_owned(),
                        kind: o.get("kind").and_then(Value::as_str).unwrap_or("").to_owned(),
                    })
                })
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    Some(PermissionRequest {
        request_id,
        tool_call_id,
        title,
        name,
        kind,
        locations,
        diffs,
        raw_input,
        detail,
        options,
    })
}

pub(in crate::acp) fn parse_schema_options(schema: &Value) -> Vec<ElicitationOption> {
    if let Some(arr) = schema.get("oneOf").or_else(|| schema.get("anyOf")).and_then(Value::as_array) {
        let opts: Vec<ElicitationOption> = arr
            .iter()
            .filter_map(|item| {
                let value = item.get("const").and_then(Value::as_str)?.to_owned();
                let label = item
                    .get("title")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.clone());
                let description = item
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                Some(ElicitationOption { value, label, description })
            })
            .collect();
        if !opts.is_empty() {
            return opts;
        }
    }
    if let Some(arr) = schema.get("enum").and_then(Value::as_array) {
        let names = schema.get("enumNames").and_then(Value::as_array);
        return arr
            .iter()
            .enumerate()
            .filter_map(|(i, v)| {
                let value = v.as_str()?.to_owned();
                let label = names
                    .and_then(|ns| ns.get(i))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.clone());
                Some(ElicitationOption { value, label, description: None })
            })
            .collect();
    }
    Vec::new()
}

pub(in crate::acp) fn parse_elicitation_request(request_id: Value, params: Option<&Value>) -> Result<ElicitationRequest, &'static str> {
    let Some(params) = params else {
        return Err("Missing elicitation params");
    };
    let mode = params.get("mode").and_then(Value::as_str).unwrap_or("form");
    if mode != "form" {
        return Err("Only form elicitation mode is supported");
    }
    let message = params
        .get("message")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let Some(schema) = params.get("requestedSchema") else {
        return Err("Missing requestedSchema");
    };
    let Some(props) = schema.get("properties").and_then(Value::as_object) else {
        return Err("Missing requestedSchema.properties");
    };
    let required: std::collections::HashSet<&str> = schema
        .get("required")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();

    let mut fields = Vec::new();
    for (key, prop) in props {
        let is_req = required.contains(key.as_str());
        let label = prop
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_default();
        let description = prop
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let prop_type = prop.get("type").and_then(Value::as_str);

        let kind = match prop_type {
            Some("boolean") => Some(ElicitationFieldKind::Boolean),
            Some("array") => {
                let opts = prop.get("items").map(parse_schema_options).unwrap_or_default();
                (!opts.is_empty()).then_some(ElicitationFieldKind::MultiSelect(opts))
            }
            Some("string") | None => {
                let opts = parse_schema_options(prop);
                (!opts.is_empty()).then_some(ElicitationFieldKind::SingleSelect(opts))
            }
            _ => None,
        };

        if let Some(kind) = kind {
            fields.push(ElicitationField { key: key.clone(), label, description, required: is_req, kind });
        } else if is_req {
            return Err("Unsupported required field type in requestedSchema");
        }
    }

    if fields.is_empty() {
        return Err("No selectable fields in requestedSchema");
    }

    Ok(ElicitationRequest { request_id, message, fields })
}

pub(in crate::acp) fn extract_content_text(content: Option<&Value>) -> Option<String> {
    let content = content?;
    if let Some(s) = content.as_str() {
        return (!s.is_empty()).then(|| s.to_owned());
    }
    if content.get("type").and_then(Value::as_str) == Some("text") {
        let text = content.get("text").and_then(Value::as_str)?;
        return (!text.is_empty()).then(|| text.to_owned());
    }
    None
}

pub(in crate::acp) fn extract_tool_locations(locations: Option<&Value>) -> Vec<ToolLocation> {
    locations
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|item| {
                    let path = item
                        .get("path")
                        .and_then(Value::as_str)
                        .or_else(|| item.as_str())
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?
                        .to_owned();
                    let line = item.get("line").and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
                    Some(ToolLocation { path, line })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(in crate::acp) fn extract_tool_content_and_diffs(
    content: Option<&Value>,
    raw_output: Option<&Value>,
) -> (String, Vec<ToolDiff>) {
    let mut parts = Vec::new();
    let mut diffs = Vec::new();
    if let Some(arr) = content.and_then(Value::as_array) {
        for item in arr {
            match item.get("type").and_then(Value::as_str) {
                Some("content") => {
                    if let Some(text) = extract_content_text(item.get("content")) {
                        parts.push(text);
                    }
                }
                Some("diff") => {
                    let path = item.get("path").and_then(Value::as_str).map(str::to_owned);
                    let old_text = item.get("oldText").and_then(Value::as_str).map(str::to_owned);
                    let new_text = item.get("newText").and_then(Value::as_str).unwrap_or("").to_owned();
                    let label = path.as_deref().unwrap_or("(file)");
                    parts.push(format!("diff: {label}\n{new_text}"));
                    diffs.push(ToolDiff { path, old_text, new_text });
                }
                _ => {
                    if let Some(text) = extract_content_text(Some(item)) {
                        parts.push(text);
                    }
                }
            }
        }
    }
    if parts.is_empty() {
        if let Some(raw) = raw_output.filter(|v| !v.is_null()) {
            if let Some(s) = raw.as_str() {
                if !s.is_empty() {
                    parts.push(s.to_owned());
                }
            } else if let Ok(s) = serde_json::to_string_pretty(raw) {
                parts.push(s);
            }
        }
    }
    (cap_tool_output(parts.join("\n"), MAX_TOOL_OUTPUT_BYTES), diffs)
}

pub(in crate::acp) fn parse_plan_entries(entries: Option<&Value>) -> Vec<PlanEntry> {
    entries
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|e| {
                    let content = e
                        .get("content")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())?
                        .to_owned();
                    let priority = e
                        .get("priority")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let status = e
                        .get("status")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("pending")
                        .to_owned();
                    Some(PlanEntry { content, priority, status })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub(in crate::acp) fn parse_config_options(options: Option<&Value>) -> Vec<SessionConfigOption> {
    let Some(arr) = options.and_then(Value::as_array) else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|opt| {
            let id = opt.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?.to_owned();
            let name = opt
                .get("name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&id)
                .to_owned();
            let description = opt
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let category = opt
                .get("category")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let current_value = opt
                .get("currentValue")
                .and_then(Value::as_str)
                .map(str::trim)
                .unwrap_or("")
                .to_owned();
            let mut choices = Vec::new();
            let mut push_choice = |v: &Value| {
                let Some(val) = v.get("value").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
                    return;
                };
                let cname = v
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or(val)
                    .to_owned();
                let cdesc = v
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                choices.push(SessionConfigChoice { value: val.to_owned(), name: cname, description: cdesc });
            };
            if let Some(items) = opt.get("options").and_then(Value::as_array) {
                for item in items {
                    if let Some(sub) = item.get("options").and_then(Value::as_array) {
                        for s in sub {
                            push_choice(s);
                        }
                    } else {
                        push_choice(item);
                    }
                }
            }
            if choices.is_empty() {
                return None;
            }
            Some(SessionConfigOption { id, name, description, category, current_value, options: choices })
        })
        .collect()
}

pub(in crate::acp) fn extract_model_from_config_options(options: Option<&Value>) -> Option<String> {
    let arr = options?.as_array()?;
    let opt = arr
        .iter()
        .find(|o| o.get("category").and_then(Value::as_str) == Some("model") || o.get("id").and_then(Value::as_str) == Some("model"))?;
    let current = opt.get("currentValue").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
    // Prefer the human-readable option name if present (searching grouped options too), else the raw id.
    fn find_name<'a>(items: &'a [Value], current: &str) -> Option<&'a str> {
        for item in items {
            if let Some(sub) = item.get("options").and_then(Value::as_array) {
                for s in sub {
                    if s.get("value").and_then(Value::as_str) == Some(current) {
                        if let Some(n) = s.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()) {
                            return Some(n);
                        }
                    }
                }
            } else if item.get("value").and_then(Value::as_str) == Some(current) {
                if let Some(n) = item.get("name").and_then(Value::as_str).filter(|name| !name.is_empty()) {
                    return Some(n);
                }
            }
        }
        None
    }
    let name = opt.get("options").and_then(Value::as_array).and_then(|opts| find_name(opts, current));
    Some(name.unwrap_or(current).to_owned())
}

pub(in crate::acp) fn extract_models(result: &Value) -> Option<SessionModels> {
    if let Some(models) = extract_models_from_config_options(result.get("configOptions")) {
        return Some(models);
    }
    let models = result.get("models")?;
    let current_id = models
        .get("currentModelId")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let available: Vec<SessionModel> = models
        .get("availableModels")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|m| {
                    let id = m
                        .get("modelId")
                        .or_else(|| m.get("id"))
                        .and_then(Value::as_str)?
                        .trim();
                    if id.is_empty() {
                        return None;
                    }
                    let name = m
                        .get("name")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .unwrap_or(id)
                        .to_owned();
                    let description = m
                        .get("description")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    Some(SessionModel { id: id.to_owned(), name, description })
                })
                .collect()
        })
        .unwrap_or_default();
    if available.is_empty() {
        return None;
    }
    Some(SessionModels { config_id: String::new(), current_id, available })
}

pub(in crate::acp) fn extract_models_from_config_options(options: Option<&Value>) -> Option<SessionModels> {
    let arr = options?.as_array()?;
    let opt = arr
        .iter()
        .find(|o| o.get("category").and_then(Value::as_str) == Some("model") || o.get("id").and_then(Value::as_str) == Some("model"))?;
    let config_id = opt
        .get("id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("model")
        .to_owned();
    let current_id = opt
        .get("currentValue")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_owned();
    let mut available = Vec::new();
    let mut push_item = |item: &Value| {
        let Some(id) = item.get("value").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_owned();
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        available.push(SessionModel { id: id.to_owned(), name, description });
    };
    if let Some(opts) = opt.get("options").and_then(Value::as_array) {
        for item in opts {
            if let Some(group_opts) = item.get("options").and_then(Value::as_array) {
                for sub in group_opts {
                    push_item(sub);
                }
            } else {
                push_item(item);
            }
        }
    }
    if available.is_empty() {
        return None;
    }
    Some(SessionModels { config_id, current_id, available })
}

pub(in crate::acp) fn extract_modes(result: &Value) -> Option<SessionModes> {
    if let Some(modes) = result.get("modes") {
        let current_id = modes.get("currentModeId").and_then(Value::as_str).filter(|s| !s.is_empty());
        let available: Vec<SessionMode> = modes
            .get("availableModes")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|m| {
                        let id = m.get("id")?.as_str()?.trim();
                        if id.is_empty() {
                            return None;
                        }
                        let name = m
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(id)
                            .to_owned();
                        let description = m
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        Some(SessionMode { id: id.to_owned(), name, description })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if let Some(current_id) = current_id {
            if !available.is_empty() {
                return Some(SessionModes { current_id: current_id.to_owned(), available });
            }
        }
    }
    extract_modes_from_config_options(result.get("configOptions"))
}

pub(in crate::acp) fn extract_modes_from_config_options(options: Option<&Value>) -> Option<SessionModes> {
    let arr = options?.as_array()?;
    let opt = arr
        .iter()
        .find(|o| o.get("category").and_then(Value::as_str) == Some("mode") || o.get("id").and_then(Value::as_str) == Some("mode"))?;
    let current_id = opt.get("currentValue").and_then(Value::as_str).filter(|s| !s.is_empty())?;
    let mut available = Vec::new();
    let mut push_item = |item: &Value| {
        let Some(id) = item.get("value").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            return;
        };
        let name = item
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(id)
            .to_owned();
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        available.push(SessionMode { id: id.to_owned(), name, description });
    };
    if let Some(opts) = opt.get("options").and_then(Value::as_array) {
        for item in opts {
            if let Some(group_opts) = item.get("options").and_then(Value::as_array) {
                for sub in group_opts {
                    push_item(sub);
                }
            } else {
                push_item(item);
            }
        }
    }
    if available.is_empty() {
        return None;
    }
    Some(SessionModes { current_id: current_id.to_owned(), available })
}


