use crate::acp::*;

pub(in crate::acp) struct RhoAdapter {
    resume_session: Mutex<Option<String>>,
    read_state: Mutex<RhoReadState>,
}

impl RhoAdapter {
    pub(in crate::acp) fn new(resume_session: Option<String>) -> Self {
        Self {
            resume_session: Mutex::new(resume_session),
            read_state: Mutex::new(RhoReadState::default()),
        }
    }
}

impl HarnessAdapter for RhoAdapter {
    fn on_spawn(&self, _client: &LocalClient) -> Result<(), String> {
        // `rho --mode rpc` emits `session_start` on its own.
        Ok(())
    }

    fn send_prompt_blocks(&self, client: &LocalClient, blocks: &[PromptBlock]) -> Result<(), String> {
        if client.session_id.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return Err("Session is not ready yet".to_owned());
        }
        let text = blocks
            .iter()
            .filter_map(PromptBlock::to_fallback_text)
            .collect::<Vec<_>>()
            .join("\n\n");
        if text.is_empty() {
            return Err("Prompt has no sendable content".into());
        }
        client.cancel_requested.store(false, Ordering::Relaxed);
        let id = client.next_id.fetch_add(1, Ordering::Relaxed);
        client.send_json(&json!({
            "id": id.to_string(),
            "type": "prompt",
            "message": text,
        }))
    }

    fn steer_prompt_blocks(&self, client: &LocalClient, blocks: &[PromptBlock]) -> Result<(), String> {
        if client.session_id.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return Err("Session is not ready yet".to_owned());
        }
        let text = blocks
            .iter()
            .filter_map(PromptBlock::to_fallback_text)
            .collect::<Vec<_>>()
            .join("\n\n");
        if text.is_empty() {
            return Err("Prompt has no sendable content".into());
        }
        let id = client.next_id.fetch_add(1, Ordering::Relaxed);
        client.send_json(&json!({
            "id": id.to_string(),
            "type": "steer",
            "message": text,
        }))
    }

    fn cancel(&self, client: &LocalClient) {
        let _ = client.send_json(&json!({ "type": "abort" }));
    }

    fn set_mode(&self, _client: &LocalClient, _mode_id: &str) -> Result<(), String> {
        Err("Session modes are not supported in rho RPC mode".into())
    }

    fn set_model(&self, client: &LocalClient, _config_id: Option<&str>, model_id: &str) -> Result<(), String> {
        if client.session_id.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return Err("Session is not ready yet".to_owned());
        }
        let id = client.next_id.fetch_add(1, Ordering::Relaxed);
        client.send_json(&json!({
            "id": id.to_string(),
            "type": "set_model",
            "model": model_id,
        }))
    }

    fn set_config_option(&self, _client: &LocalClient, _config_id: &str, _value: &str) -> Result<(), String> {
        Err("Generic config options are not supported in rho RPC mode".into())
    }

    fn respond_permission(&self, client: &LocalClient, request_id: Value, option_id: Option<&str>) {
        if let Some(approval_id) = request_id.as_str() {
            let decision = option_id.unwrap_or("deny");
            let _ = client.send_json(&json!({
                "type": "tool_response",
                "approval_id": approval_id,
                "decision": decision,
            }));
        }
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
        _client: &LocalClient,
        _cwd: &str,
        _cursor: Option<&str>,
    ) -> Result<crate::acp_sessions::SessionListPage, String> {
        Err("This agent does not support listing sessions in rho RPC mode".into())
    }

    fn handle_message(&self, client: &LocalClient, msg: &Value, tx: &EventSender) {
        let mut resume = self.resume_session.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = self.read_state.lock().unwrap_or_else(|e| e.into_inner());
        handle_rho_rpc_message(client, &mut resume, msg, &mut state, tx);
    }
}

#[derive(Default)]
pub(in crate::acp) struct RhoReadState {
    pub(in crate::acp) ready_sent: bool,
    pub(in crate::acp) pending_resume_id: Option<String>,
    pub(in crate::acp) fallback_session: Option<(String, Option<String>)>,
    pub(in crate::acp) turn_active: bool,
    pub(in crate::acp) pending_stop_reason: Option<String>,
    pub(in crate::acp) in_flight_tools: HashMap<String, VecDeque<String>>,
    pub(in crate::acp) in_flight_ids: HashSet<String>,
    pub(in crate::acp) synthetic_tool_seq: u64,
    pub(in crate::acp) context_window: Option<u64>,
    pub(in crate::acp) last_used: Option<u64>,
}

impl RhoReadState {
    pub(in crate::acp) fn next_tool_id(&mut self) -> String {
        self.synthetic_tool_seq += 1;
        format!("rho-tool-{}", self.synthetic_tool_seq)
    }

    pub(in crate::acp) fn record_tool_start(&mut self, tool: &str, call_id: String) {
        self.in_flight_ids.insert(call_id.clone());
        self.in_flight_tools.entry(tool.to_owned()).or_default().push_back(call_id);
    }

    pub(in crate::acp) fn take_tool_id(&mut self, raw_call_id: &str, tool: &str) -> Option<String> {
        if !raw_call_id.is_empty() && self.in_flight_ids.remove(raw_call_id) {
            if let Some(q) = self.in_flight_tools.get_mut(tool) {
                if let Some(pos) = q.iter().position(|id| id == raw_call_id) {
                    q.remove(pos);
                }
            } else {
                for q in self.in_flight_tools.values_mut() {
                    if let Some(pos) = q.iter().position(|id| id == raw_call_id) {
                        q.remove(pos);
                        break;
                    }
                }
            }
            return Some(raw_call_id.to_owned());
        }
        let id = self.in_flight_tools.get_mut(tool).and_then(VecDeque::pop_front)?;
        self.in_flight_ids.remove(&id);
        Some(id)
    }
}


pub(in crate::acp) fn extract_rho_usage(value: &Value, state: &mut RhoReadState, allow_size_only_zero: bool) -> Option<ContextUsage> {
    let parsed = extract_usage_from_value(value, None, state.context_window, true, true)?;
    if let Some(size) = parsed.size {
        state.context_window = Some(size);
    }
    let effective_size = parsed.size.or(state.context_window);
    if let Some(used) = parsed.used {
        state.last_used = Some(used);
        return Some(ContextUsage { used, size: effective_size });
    }
    if let Some(size) = parsed.size {
        if let Some(used) = state.last_used {
            return Some(ContextUsage { used, size: Some(size) });
        }
        if allow_size_only_zero {
            state.last_used = Some(0);
            return Some(ContextUsage { used: 0, size: Some(size) });
        }
    }
    None
}

pub(in crate::acp) fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if ('@'..='~').contains(&next) {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

pub(in crate::acp) fn handle_rho_rpc_message(
    client: &LocalClient,
    resume_session: &mut Option<String>,
    msg: &Value,
    state: &mut RhoReadState,
    tx: &EventSender,
) {
    let Some(kind) = msg.get("type").and_then(Value::as_str) else {
        return;
    };
    match kind {
        "session_start" => {
            let session_id = msg.get("session_id").and_then(Value::as_str).unwrap_or("").trim().to_owned();
            let model = msg
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            if !state.ready_sent {
                let effective_sid = if session_id.is_empty() { "rho".to_owned() } else { session_id };
                *client.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(effective_sid.clone());
                if let Some(target_sid) = resume_session.take().filter(|s| !s.is_empty() && s != &effective_sid) {
                    let req_id = format!("resume-{}", client.next_id.fetch_add(1, Ordering::Relaxed));
                    if client
                        .send_json(&json!({
                            "id": req_id,
                            "type": "resume_session",
                            "session_id": target_sid,
                        }))
                        .is_ok()
                    {
                        state.fallback_session = Some((effective_sid, model));
                        state.pending_resume_id = Some(req_id);
                        return;
                    }
                }
                state.ready_sent = true;
                if let Some(usage) = extract_rho_usage(msg, state, true) {
                    let _ = tx.send(AcpEvent::Usage(usage));
                }
                let _ = tx.send(AcpEvent::Ready {
                    session_id: effective_sid,
                    agent_name: None,
                    model,
                    models: None,
                    modes: None,
                });
            } else {
                if let Some(m) = model {
                    let _ = tx.send(AcpEvent::Model(m));
                }
                if let Some(usage) = extract_rho_usage(msg, state, false) {
                    let _ = tx.send(AcpEvent::Usage(usage));
                }
            }
        }
        "response" => {
            let command = msg.get("command").and_then(Value::as_str).unwrap_or("");
            let success = msg.get("success").and_then(Value::as_bool).unwrap_or(false);
            let req_id = msg.get("id").and_then(Value::as_str);
            if command == "resume_session" && state.pending_resume_id.is_some() && state.pending_resume_id.as_deref() == req_id {
                state.pending_resume_id = None;
                state.ready_sent = true;
                let (fallback_sid, fallback_model) = state.fallback_session.take().unwrap_or_else(|| ("rho".into(), None));
                if success {
                    let data = msg.get("data");
                    if let Some(messages) = data.and_then(|d| d.get("messages")).and_then(Value::as_array) {
                        for entry in messages {
                            let role = entry.get("role").and_then(Value::as_str).unwrap_or("");
                            match role {
                                "user" => {
                                    if let Some(c) = entry.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                        let _ = tx.send(AcpEvent::UserChunk(c.to_owned()));
                                    }
                                }
                                "assistant" => {
                                    if let Some(c) = entry.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                        let _ = tx.send(AcpEvent::TextChunk(c.to_owned()));
                                    }
                                }
                                "tool" => {
                                    let tool = entry.get("tool").and_then(Value::as_str).unwrap_or("tool").to_owned();
                                    let output = entry.get("output").and_then(Value::as_str).unwrap_or("").to_owned();
                                    let is_error = entry.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                                    let raw_input = entry.get("arguments").filter(|v| !v.is_null()).cloned();
                                    let (diffs, locations) =
                                        extract_input_diffs_and_locations(&tool, raw_input.as_ref());
                                    let _ = tx.send(AcpEvent::ToolCall(ToolCallData {
                                        id: state.next_tool_id(),
                                        title: tool.clone(),
                                        name: Some(tool),
                                        kind: None,
                                        status: if is_error { ToolStatus::Failed } else { ToolStatus::Completed },
                                        output: cap_tool_output(output, MAX_TOOL_OUTPUT_BYTES),
                                        raw_input,
                                        diffs,
                                        locations,
                                    }));
                                }
                                _ => {}
                            }
                        }
                    }
                    let sid = data
                        .and_then(|d| d.get("session_id"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or(fallback_sid);
                    let model = data
                        .and_then(|d| d.get("model"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or(fallback_model);
                    *client.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.clone());
                    state.context_window = None;
                    state.last_used = None;
                    if let Some(usage) = data.and_then(|d| extract_rho_usage(d, state, true)) {
                        let _ = tx.send(AcpEvent::Usage(usage));
                    }
                    let _ = tx.send(AcpEvent::Ready {
                        session_id: sid,
                        agent_name: None,
                        model,
                        models: None,
                        modes: None,
                    });
                } else {
                    let _ = tx.send(AcpEvent::Ready {
                        session_id: fallback_sid,
                        agent_name: None,
                        model: fallback_model,
                        models: None,
                        modes: None,
                    });
                }
                return;
            }
            if command == "steer" {
                if success {
                    let _ = tx.send(AcpEvent::SteerCompleted {
                        prompt_required: !state.turn_active,
                        error: None,
                    });
                } else {
                    let message = msg
                        .get("error")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .unwrap_or("Rho RPC steer failed")
                        .to_owned();
                    let _ = tx.send(AcpEvent::SteerCompleted {
                        prompt_required: false,
                        error: Some(message),
                    });
                }
                return;
            }
            if command == "set_model" && success {
                state.context_window = None;
                if let Some(m) = msg
                    .get("data")
                    .and_then(|d| d.get("model"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    let _ = tx.send(AcpEvent::Model(m.to_owned()));
                }
                if let Some(usage) = msg.get("data").and_then(|d| extract_rho_usage(d, state, false)) {
                    let _ = tx.send(AcpEvent::Usage(usage));
                }
                return;
            }
            if !success {
                let message = msg
                    .get("error")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Rho RPC request failed")
                    .to_owned();
                if command == "prompt" {
                    state.turn_active = false;
                    state.pending_stop_reason = None;
                    let _ = tx.send(AcpEvent::TurnDone { stop_reason: None, error: Some(message) });
                } else {
                    let _ = tx.send(AcpEvent::Error(message));
                }
            }
        }
        "text_chunk" => {
            if let Some(content) = msg.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                let _ = tx.send(AcpEvent::TextChunk(content.to_owned()));
            }
        }
        "reasoning_chunk" => {
            if let Some(content) = msg.get("content").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                let _ = tx.send(AcpEvent::ThoughtChunk(content.to_owned()));
            }
        }
        "tool_call_start" => {
            let tool = msg.get("tool").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("tool").to_owned();
            let call_id = msg
                .get("call_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| state.next_tool_id());
            let raw_input = msg.get("arguments").filter(|v| !v.is_null()).cloned();
            let (diffs, locations) = extract_input_diffs_and_locations(&tool, raw_input.as_ref());
            state.record_tool_start(&tool, call_id.clone());
            let _ = tx.send(AcpEvent::ToolCall(ToolCallData {
                id: call_id,
                title: tool.clone(),
                name: Some(tool),
                kind: None,
                status: ToolStatus::InProgress,
                output: String::new(),
                raw_input,
                diffs,
                locations,
            }));
        }
        "tool_call_result" => {
            let raw_call_id = msg.get("call_id").and_then(Value::as_str).unwrap_or("");
            let tool = msg.get("tool").and_then(Value::as_str).filter(|s| !s.is_empty()).unwrap_or("tool").to_owned();
            let output = cap_tool_output(
                msg.get("output").and_then(Value::as_str).unwrap_or("").to_owned(),
                MAX_TOOL_OUTPUT_BYTES,
            );
            let is_error = msg.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            let status = if is_error { ToolStatus::Failed } else { ToolStatus::Completed };
            if let Some(id) = state.take_tool_id(raw_call_id, &tool) {
                let _ = tx.send(AcpEvent::ToolCallUpdate(ToolCallPatch {
                    id,
                    title: None,
                    name: Some(tool),
                    kind: None,
                    status: Some(status),
                    output: Some(output),
                    raw_input: None,
                    diffs: None,
                    locations: None,
                }));
            } else {
                let _ = tx.send(AcpEvent::ToolCall(ToolCallData {
                    id: state.next_tool_id(),
                    title: tool.clone(),
                    name: Some(tool),
                    kind: None,
                    status,
                    output,
                    raw_input: None,
                    diffs: Vec::new(),
                    locations: Vec::new(),
                }));
            }
        }
        "tool_approval_request" | "approval_required" => {
            let Some(approval_id) = msg.get("approval_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                return;
            };
            let title = msg
                .get("tool")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Permission requested")
                .to_owned();
            let arguments = msg.get("arguments").filter(|v| !v.is_null()).cloned();
            let detail = msg
                .get("description")
                .and_then(Value::as_str)
                .or_else(|| arguments.as_ref().and_then(|a| a.get("body")).and_then(Value::as_str))
                .map(strip_ansi)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty());
            let options = vec![
                PermissionOption { option_id: "allow".into(), name: "Allow once".into(), kind: "allow_once".into() },
                PermissionOption { option_id: "always".into(), name: "Always allow".into(), kind: "allow_always".into() },
                PermissionOption { option_id: "deny".into(), name: "Deny".into(), kind: "reject_once".into() },
            ];
            let _ = tx.send(AcpEvent::PermissionRequest(PermissionRequest {
                request_id: Value::String(approval_id.to_owned()),
                tool_call_id: None,
                title,
                name: None,
                kind: None,
                locations: Vec::new(),
                diffs: Vec::new(),
                raw_input: None,
                detail,
                options,
            }));
        }
        "turn_start" => {
            state.turn_active = true;
            state.pending_stop_reason = None;
        }
        "turn_end" => {
            state.pending_stop_reason = msg.get("stop_reason").and_then(Value::as_str).map(str::to_owned);
            if let Some(usage) = extract_rho_usage(msg, state, false) {
                let _ = tx.send(AcpEvent::Usage(usage));
            }
        }
        "status_changed" => match msg.get("status").and_then(Value::as_str).unwrap_or("") {
            "busy" => {
                state.turn_active = true;
            }
            "idle" if state.turn_active => {
                state.turn_active = false;
                state.in_flight_tools.clear();
                state.in_flight_ids.clear();
                let cancelled = client.cancel_requested.swap(false, Ordering::Relaxed);
                let stop_reason = if cancelled {
                    Some("cancelled".into())
                } else {
                    state.pending_stop_reason.take().or_else(|| Some("end_turn".into()))
                };
                let _ = tx.send(AcpEvent::TurnDone { stop_reason, error: None });
            }
            _ => {}
        },
        "auto_compaction_start" => {
            let _ = tx.send(AcpEvent::ActivityStatus(Some("Compacting context…".into())));
        }
        "usage_update" | "compaction" | "context_compacted" | "auto_compaction_end" => {
            if !matches!(msg.get("type").and_then(Value::as_str), Some("usage_update")) {
                let _ = tx.send(AcpEvent::ActivityStatus(None));
            }
            if let Some(usage) = extract_rho_usage(msg, state, false) {
                let _ = tx.send(AcpEvent::Usage(usage));
            }
        }
        "retry" | "auto_retry_start" | "api_retry" => {
            let raw = msg
                .get("error")
                .or_else(|| msg.get("message"))
                .or_else(|| msg.get("reason"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("Retrying model request");
            let mut sig = crate::outage::classify_error_text(raw).unwrap_or_else(|| {
                crate::outage::SessionOutageSignal {
                    kind: crate::outage::SessionOutageKind::Retrying,
                    title: "Retrying model request".to_owned(),
                    detail: raw.to_owned(),
                    retrying: true,
                }
            });
            sig.retrying = true;
            if !sig.title.to_ascii_lowercase().contains("retry") {
                sig.title.push_str(" — retrying");
            }
            let _ = tx.send(AcpEvent::OutageNotice(sig));
        }
        "warning" | "notice" => {
            if let Some(raw) = msg
                .get("message")
                .or_else(|| msg.get("error"))
                .and_then(Value::as_str)
            {
                if let Some(sig) = crate::outage::classify_error_text(raw) {
                    let _ = tx.send(AcpEvent::OutageNotice(sig));
                }
            }
        }
        "error" => {
            let message = msg
                .get("message")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or("Rho RPC error")
                .to_owned();
            let _ = tx.send(AcpEvent::Error(message));
        }
        _ => {}
    }
}


