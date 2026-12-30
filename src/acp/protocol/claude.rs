use crate::acp::*;

pub(in crate::acp) struct ClaudeAdapter {
    controls: Mutex<HashMap<String, ClaudeControlKind>>,
    mcp_waiters: Mutex<HashMap<String, std_mpsc::Sender<Result<(), String>>>>,
    approvals: Mutex<HashMap<String, PendingClaudeToolApproval>>,
    turn_active: AtomicBool,
    read_state: Mutex<ClaudeReadState>,
}

impl ClaudeAdapter {
    pub(in crate::acp) fn new(initial_sid: Option<String>, requested_model: Option<String>) -> Self {
        Self {
            controls: Mutex::new(HashMap::new()),
            mcp_waiters: Mutex::new(HashMap::new()),
            approvals: Mutex::new(HashMap::new()),
            turn_active: AtomicBool::new(false),
            read_state: Mutex::new(ClaudeReadState {
                session_id: initial_sid,
                requested_model,
                ..Default::default()
            }),
        }
    }

    fn send_control_request(&self, client: &LocalClient, kind: ClaudeControlKind, request: Value) -> Result<(), String> {
        let req_id = format!("ctrl-{}", client.next_id.fetch_add(1, Ordering::Relaxed));
        self.controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_id.clone(), kind);
        let res = client.send_json(&json!({
            "type": "control_request",
            "request_id": req_id,
            "request": request,
        }));
        if res.is_err() {
            self.controls.lock().unwrap_or_else(|e| e.into_inner()).remove(&req_id);
        }
        res
    }
}

impl HarnessAdapter for ClaudeAdapter {
    fn on_spawn(&self, client: &LocalClient) -> Result<(), String> {
        self.send_control_request(client, ClaudeControlKind::Initialize, json!({ "subtype": "initialize" }))
    }

    fn send_prompt_blocks(&self, client: &LocalClient, blocks: &[PromptBlock]) -> Result<(), String> {
        if client.session_id.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return Err("Session is not ready yet".to_owned());
        }
        let content: Vec<Value> = blocks
            .iter()
            .filter_map(|b| match b {
                PromptBlock::Text(t) => (!t.is_empty()).then(|| json!({ "type": "text", "text": t })),
                PromptBlock::Image { mime_type, data } => Some(json!({
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": mime_type,
                        "data": data,
                    }
                })),
                PromptBlock::ResourceLink { .. } | PromptBlock::Resource { .. } => {
                    b.to_fallback_text().map(|t| json!({ "type": "text", "text": t }))
                }
            })
            .collect();
        if content.is_empty() {
            return Err("Prompt has no sendable content".into());
        }
        client.cancel_requested.store(false, Ordering::Relaxed);
        self.turn_active.store(true, Ordering::Relaxed);
        let res = client.send_json(&json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": content,
            }
        }));
        if res.is_err() {
            self.turn_active.store(false, Ordering::Relaxed);
        }
        res
    }

    fn steer_prompt_blocks(&self, _client: &LocalClient, _blocks: &[PromptBlock]) -> Result<(), String> {
        Err("Agent does not support mid-turn steering".into())
    }

    fn cancel(&self, client: &LocalClient) {
        let _ = self.send_control_request(client, ClaudeControlKind::Interrupt, json!({ "subtype": "interrupt" }));
    }

    fn set_mode(&self, client: &LocalClient, mode_id: &str) -> Result<(), String> {
        if client.session_id.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return Err("Session is not ready yet".to_owned());
        }
        self.send_control_request(
            client,
            ClaudeControlKind::SetPermissionMode(mode_id.to_owned()),
            json!({
                "subtype": "set_permission_mode",
                "mode": mode_id,
            }),
        )
    }

    fn set_model(&self, client: &LocalClient, _config_id: Option<&str>, model_id: &str) -> Result<(), String> {
        if client.session_id.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return Err("Session is not ready yet".to_owned());
        }
        self.send_control_request(
            client,
            ClaudeControlKind::SetModel(model_id.to_owned()),
            json!({
                "subtype": "set_model",
                "model": model_id,
            }),
        )
    }

    fn set_config_option(&self, _client: &LocalClient, _config_id: &str, _value: &str) -> Result<(), String> {
        Err("Generic config options are not supported in Claude stream-json mode".into())
    }

    fn respond_permission(&self, client: &LocalClient, request_id: Value, option_id: Option<&str>) {
        if let Some(req_id) = request_id.as_str() {
            let stored = self.approvals.lock().unwrap_or_else(|e| e.into_inner()).remove(req_id);
            let (input, suggestions) = match stored {
                Some(PendingClaudeToolApproval::Permission { input, permission_suggestions }) => {
                    (input, permission_suggestions)
                }
                Some(PendingClaudeToolApproval::AskUserQuestion { input, .. }) => (input, None),
                None => (json!({}), None),
            };
            let body = match option_id {
                Some("allow") => json!({
                    "behavior": "allow",
                    "updatedInput": input,
                }),
                Some("always") => {
                    let mut map = serde_json::Map::new();
                    map.insert("behavior".into(), json!("allow"));
                    map.insert("updatedInput".into(), input);
                    if let Some(perms) = suggestions {
                        map.insert("updatedPermissions".into(), perms);
                    }
                    Value::Object(map)
                }
                _ => json!({
                    "behavior": "deny",
                    "message": "Permission denied by user",
                }),
            };
            let _ = client.send_json(&json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": req_id,
                    "response": body,
                }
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
        if let Some(req_id) = request_id.as_str() {
            let stored = self.approvals.lock().unwrap_or_else(|e| e.into_inner()).remove(req_id);
            let body = if action == "accept" {
                let (mut input, question_keys) = match stored {
                    Some(PendingClaudeToolApproval::AskUserQuestion { input, question_keys }) => {
                        (input, question_keys)
                    }
                    Some(PendingClaudeToolApproval::Permission { input, .. }) => (input, Vec::new()),
                    None => (json!({}), Vec::new()),
                };
                let mut answers = serde_json::Map::new();
                if let Some(obj) = content.as_ref().and_then(Value::as_object) {
                    for (field_key, question_text) in &question_keys {
                        if let Some(val) = obj.get(field_key) {
                            let formatted = match val {
                                Value::String(s) => s.clone(),
                                Value::Array(arr) => arr
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .collect::<Vec<_>>()
                                    .join(", "),
                                Value::Bool(b) => if *b { "Yes".into() } else { "No".into() },
                                other => other.to_string(),
                            };
                            answers.insert(question_text.clone(), Value::String(formatted));
                        }
                    }
                }
                if let Some(map) = input.as_object_mut() {
                    map.insert("answers".into(), Value::Object(answers));
                }
                json!({
                    "behavior": "allow",
                    "updatedInput": input,
                })
            } else {
                json!({
                    "behavior": "deny",
                    "message": "User dismissed question",
                })
            };
            let _ = client.send_json(&json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": req_id,
                    "response": body,
                }
            }));
        }
    }

    fn list_sessions(
        &self,
        _client: &LocalClient,
        cwd: &str,
        cursor: Option<&str>,
    ) -> Result<crate::acp_sessions::SessionListPage, String> {
        crate::acp_sessions::list_claude_sessions(cwd, cursor)
    }

    fn reconnect_mcp(&self, client: &LocalClient, server_name: &str) -> Result<(), String> {
        if client.session_id.lock().unwrap_or_else(|e| e.into_inner()).is_none() {
            return Err("Session is not ready yet".to_owned());
        }
        let server_name = server_name.trim();
        if server_name.is_empty() {
            return Err("MCP server name is required".to_owned());
        }
        let req_id = format!("ctrl-{}", client.next_id.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = std_mpsc::channel();
        self.controls
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_id.clone(), ClaudeControlKind::McpReconnect(server_name.to_owned()));
        self.mcp_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(req_id.clone(), tx);
        let send_res = client.send_json(&json!({
            "type": "control_request",
            "request_id": req_id,
            "request": {
                "subtype": "mcp_reconnect",
                "serverName": server_name,
            },
        }));
        if let Err(e) = send_res {
            self.controls.lock().unwrap_or_else(|e| e.into_inner()).remove(&req_id);
            self.mcp_waiters.lock().unwrap_or_else(|e| e.into_inner()).remove(&req_id);
            return Err(e);
        }
        match rx.recv_timeout(Duration::from_secs(12)) {
            Ok(res) => res,
            Err(_) => {
                self.controls.lock().unwrap_or_else(|e| e.into_inner()).remove(&req_id);
                self.mcp_waiters.lock().unwrap_or_else(|e| e.into_inner()).remove(&req_id);
                Err(format!("Reconnecting {server_name} timed out"))
            }
        }
    }

    fn handle_message(&self, client: &LocalClient, msg: &Value, tx: &EventSender) {
        let mut state = self.read_state.lock().unwrap_or_else(|e| e.into_inner());
        handle_claude_stream_message(self, client, msg, &mut state, tx);
    }

    fn on_close(&self) {
        let waiters: Vec<_> = self
            .mcp_waiters
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .collect();
        for (_, waiter) in waiters {
            let _ = waiter.send(Err("Agent session closed".to_owned()));
        }
    }
}

#[derive(Debug, Clone)]
pub(in crate::acp) enum ClaudeControlKind {
    Initialize,
    SetPermissionMode(String),
    SetModel(String),
    McpReconnect(String),
    Interrupt,
}

#[derive(Debug, Clone)]
pub(in crate::acp) enum PendingClaudeToolApproval {
    Permission {
        input: Value,
        permission_suggestions: Option<Value>,
    },
    AskUserQuestion {
        input: Value,
        question_keys: Vec<(String, String)>,
    },
}


#[derive(Default)]
pub(in crate::acp) struct ClaudeReadState {
    pub(in crate::acp) ready_sent: bool,
    pub(in crate::acp) session_id: Option<String>,
    pub(in crate::acp) requested_model: Option<String>,
    pub(in crate::acp) current_model: Option<String>,
    pub(in crate::acp) context_window: Option<u64>,
    pub(in crate::acp) last_used: Option<u64>,
    pub(in crate::acp) saw_stream_events_this_turn: bool,
    pub(in crate::acp) seen_tool_ids: HashSet<String>,
    pub(in crate::acp) has_activity_status: bool,
}

pub(in crate::acp) fn generate_uuid_v4() -> String {
    let mut bytes = [0u8; 16];
    let mut filled = false;
    #[cfg(unix)]
    {
        if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
            if f.read_exact(&mut bytes).is_ok() {
                filled = true;
            }
        }
    }
    if !filled {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        static COUNTER: AtomicU64 = AtomicU64::new(1);
        let mut h1 = RandomState::new().build_hasher();
        h1.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        if let Ok(d) = SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
            h1.write_u128(d.as_nanos());
        }
        let a = h1.finish().to_le_bytes();
        let mut h2 = RandomState::new().build_hasher();
        h2.write_u64(std::process::id() as u64);
        h2.write_u64(COUNTER.fetch_add(1, Ordering::Relaxed));
        let b = h2.finish().to_le_bytes();
        bytes[..8].copy_from_slice(&a);
        bytes[8..].copy_from_slice(&b);
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3],
        bytes[4], bytes[5],
        bytes[6], bytes[7],
        bytes[8], bytes[9],
        bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    )
}

pub(in crate::acp) fn claude_transcript_path(session_id: &str, cwd: &str) -> PathBuf {
    let dir: String = cwd.chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    dirs::home_dir()
        .unwrap_or_default()
        .join(".claude")
        .join("projects")
        .join(dir)
        .join(format!("{session_id}.jsonl"))
}

pub(in crate::acp) fn find_flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    let prefix = format!("{flag}=");
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(v) = arg.strip_prefix(&prefix) {
            return Some(v);
        }
        if arg == flag {
            return iter.next().map(String::as_str);
        }
    }
    None
}

pub(in crate::acp) fn has_any_flag(args: &[String], flags: &[&str]) -> bool {
    args.iter().any(|a| {
        flags.iter().any(|f| {
            a == f || (f.starts_with("--") && a.starts_with(&format!("{f}=")))
        })
    })
}

pub(in crate::acp) fn claude_mcp_config_json(servers: &[McpServerConfig]) -> String {
    let mut map = serde_json::Map::new();
    for srv in servers {
        match srv {
            McpServerConfig::Stdio { name, command, args, env } => {
                let mut entry = serde_json::Map::new();
                entry.insert("command".into(), json!(command));
                if !args.is_empty() {
                    entry.insert("args".into(), json!(args));
                }
                if !env.is_empty() {
                    let env_obj: serde_json::Map<String, Value> =
                        env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
                    entry.insert("env".into(), Value::Object(env_obj));
                }
                map.insert(name.clone(), Value::Object(entry));
            }
            McpServerConfig::Http { name, url, headers } => {
                let mut entry = serde_json::Map::new();
                entry.insert("type".into(), json!("http"));
                entry.insert("url".into(), json!(url));
                if !headers.is_empty() {
                    let hdr_obj: serde_json::Map<String, Value> =
                        headers.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
                    entry.insert("headers".into(), Value::Object(hdr_obj));
                }
                map.insert(name.clone(), Value::Object(entry));
            }
            McpServerConfig::Sse { name, url, headers } => {
                let mut entry = serde_json::Map::new();
                entry.insert("type".into(), json!("sse"));
                entry.insert("url".into(), json!(url));
                if !headers.is_empty() {
                    let hdr_obj: serde_json::Map<String, Value> =
                        headers.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
                    entry.insert("headers".into(), Value::Object(hdr_obj));
                }
                map.insert(name.clone(), Value::Object(entry));
            }
        }
    }
    json!({ "mcpServers": Value::Object(map) }).to_string()
}

pub(in crate::acp) fn prepare_claude_spawn_args(
    bin: &Path,
    args: &[String],
    cwd: &str,
    mcp_servers: &[McpServerConfig],
    resume_session: Option<&str>,
) -> (Vec<String>, Option<String>, Option<String>) {
    prepare_claude_spawn_args_for(bin, args, cwd, mcp_servers, resume_session, false)
}

pub(in crate::acp) fn prepare_claude_spawn_args_for(
    bin: &Path,
    args: &[String],
    cwd: &str,
    mcp_servers: &[McpServerConfig],
    resume_session: Option<&str>,
    remote_ssh: bool,
) -> (Vec<String>, Option<String>, Option<String>) {
    let mut out = args.to_vec();
    if !has_any_flag(&out, &["--print", "-p"]) {
        out.push("--print".to_owned());
    }
    if !has_any_flag(&out, &["--verbose"]) {
        out.push("--verbose".to_owned());
    }
    let mut initial_session_id = find_flag_value(&out, "--session-id")
        .or_else(|| find_flag_value(&out, "--resume"))
        .or_else(|| find_flag_value(&out, "-r"))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    if !has_any_flag(&out, &["--resume", "-r", "--continue", "-c", "--session-id"]) {
        let resume_candidate = resume_session.map(str::trim).filter(|s| !s.is_empty());
        let can_resume = resume_candidate.is_some_and(|sid| {
            remote_ssh || harness_key(&bin.to_string_lossy()) != "claude" || claude_transcript_path(sid, cwd).is_file()
        });
        if let (true, Some(sid)) = (can_resume, resume_candidate) {
            out.push("--resume".to_owned());
            out.push(sid.to_owned());
            initial_session_id = Some(sid.to_owned());
        } else {
            let sid = generate_uuid_v4();
            out.push("--session-id".to_owned());
            out.push(sid.clone());
            initial_session_id = Some(sid);
        }
    }
    if !remote_ssh && !mcp_servers.is_empty() && !has_any_flag(&out, &["--mcp-config"]) {
        out.push("--mcp-config".to_owned());
        out.push(claude_mcp_config_json(mcp_servers));
    }
    let requested_model = find_flag_value(&out, "--model")
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    (out, initial_session_id, requested_model)
}


pub(in crate::acp) fn normalize_claude_mode(mode: &str) -> &str {
    match mode.trim() {
        "" | "manual" => "default",
        other => other,
    }
}

pub(in crate::acp) fn claude_session_modes(current_id: &str) -> SessionModes {
    let normalized = normalize_claude_mode(current_id);
    let mut available = vec![
        SessionMode {
            id: "default".into(),
            name: "Ask".into(),
            description: Some("Ask before edits and shell commands".into()),
        },
        SessionMode {
            id: "acceptEdits".into(),
            name: "Accept edits".into(),
            description: Some("Auto-approve file edits, ask for shell commands".into()),
        },
        SessionMode {
            id: "auto".into(),
            name: "Auto".into(),
            description: Some("Auto-approve safe actions".into()),
        },
        SessionMode {
            id: "plan".into(),
            name: "Plan".into(),
            description: Some("Read-only planning mode".into()),
        },
        SessionMode {
            id: "dontAsk".into(),
            name: "Don't ask".into(),
            description: Some("Deny actions not pre-approved".into()),
        },
        SessionMode {
            id: "bypassPermissions".into(),
            name: "Bypass".into(),
            description: Some("Bypass all permission prompts".into()),
        },
    ];
    if !available.iter().any(|m| m.id == normalized) {
        available.push(SessionMode {
            id: normalized.to_owned(),
            name: normalized.to_owned(),
            description: None,
        });
    }
    SessionModes { current_id: normalized.to_owned(), available }
}

pub(in crate::acp) fn parse_claude_commands(arr: &[Value]) -> Vec<SlashCommand> {
    let mut out = Vec::new();
    for item in arr {
        let Some(name) = item.get("name").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_owned();
        let hint = item
            .get("argumentHint")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        out.push(SlashCommand { name: name.to_owned(), description, hint });
    }
    out
}

pub(in crate::acp) fn parse_claude_models(arr: &[Value], requested_model: Option<&str>) -> (Option<String>, Option<SessionModels>) {
    let mut available = Vec::new();
    let mut resolved_by_id: Vec<(String, Option<String>)> = Vec::new();
    for item in arr {
        let Some(value) = item.get("value").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let resolved = item
            .get("resolvedModel")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let name = item
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| resolved.clone())
            .unwrap_or_else(|| value.to_owned());
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        resolved_by_id.push((value.to_owned(), resolved));
        available.push(SessionModel { id: value.to_owned(), name, description });
    }
    if available.is_empty() {
        return (requested_model.map(str::to_owned), None);
    }
    let matched_idx = requested_model
        .and_then(|req| {
            resolved_by_id.iter().position(|(id, res)| {
                id.eq_ignore_ascii_case(req) || res.as_deref().is_some_and(|r| r.eq_ignore_ascii_case(req))
            })
        })
        .or_else(|| available.iter().position(|m| m.id == "default"))
        .unwrap_or(0);
    let current_id = available[matched_idx].id.clone();
    let display_model = resolved_by_id[matched_idx]
        .1
        .clone()
        .or_else(|| requested_model.map(str::to_owned))
        .or_else(|| Some(available[matched_idx].name.clone()));
    (
        display_model,
        Some(SessionModels { config_id: String::new(), current_id, available }),
    )
}

pub(in crate::acp) fn claude_tool_kind(name: &str) -> Option<String> {
    let kind = match name {
        "Read" => "read",
        "Edit" | "MultiEdit" | "Write" | "NotebookEdit" => "edit",
        "Glob" | "Grep" => "search",
        "Bash" => "execute",
        "WebFetch" | "WebSearch" => "fetch",
        "Agent" | "Task" => "task",
        "TodoWrite" | "TodoRead" => "todo",
        "EnterPlanMode" | "ExitPlanMode" => "switch_mode",
        _ => return None,
    };
    Some(kind.to_owned())
}

pub(in crate::acp) fn claude_tool_title(name: &str, input: Option<&Value>) -> String {
    let obj = input.and_then(Value::as_object);
    let str_field = |k: &str| {
        obj.and_then(|m| m.get(k))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    match name {
        "Read" | "Edit" | "MultiEdit" | "Write" => {
            if let Some(path) = str_field("file_path").or_else(|| str_field("path")) {
                return format!("{name} {path}");
            }
        }
        "NotebookEdit" => {
            if let Some(path) = str_field("notebook_path").or_else(|| str_field("file_path")) {
                return format!("Edit {path}");
            }
        }
        "Bash" => {
            if let Some(desc) = str_field("description") {
                return desc.to_owned();
            }
            if let Some(cmd) = str_field("command") {
                let first_line = cmd.lines().next().unwrap_or(cmd).trim();
                if !first_line.is_empty() {
                    return first_line.to_owned();
                }
            }
        }
        "Grep" | "Glob" => {
            if let Some(pat) = str_field("pattern") {
                return format!("{name} {pat}");
            }
        }
        "WebFetch" => {
            if let Some(url) = str_field("url") {
                return format!("Fetch {url}");
            }
        }
        "WebSearch" => {
            if let Some(q) = str_field("query") {
                return format!("Search {q}");
            }
        }
        "Agent" | "Task" => {
            if let Some(desc) = str_field("description") {
                return desc.to_owned();
            }
        }
        _ => {}
    }
    name.to_owned()
}

pub(in crate::acp) fn extract_claude_message_usage(usage: &Value) -> Option<u64> {
    let obj = usage.as_object()?;
    let input = obj.get("input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cache_create = obj.get("cache_creation_input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let cache_read = obj.get("cache_read_input_tokens").and_then(Value::as_u64).unwrap_or(0);
    let total = input.saturating_add(cache_create).saturating_add(cache_read);
    (total > 0).then_some(total)
}

pub(in crate::acp) fn extract_claude_context_window(msg: &Value) -> Option<u64> {
    let model_usage = msg.get("modelUsage").and_then(Value::as_object)?;
    model_usage
        .values()
        .filter_map(|v| v.get("contextWindow").and_then(Value::as_u64))
        .filter(|&w| w > 0)
        .max()
}

pub(in crate::acp) fn extract_claude_tool_result_text(block: &Value, tool_use_result: Option<&Value>) -> String {
    let raw = extract_claude_tool_result_text_raw(block, tool_use_result);
    cap_tool_output(raw, MAX_TOOL_OUTPUT_BYTES)
}

fn claude_async_tool_result_job(tool_use_id: &str, tool_use_result: Option<&Value>) -> Option<BackgroundJobUpdate> {
    let obj = tool_use_result?.as_object()?;
    let is_async = obj.get("isAsync").and_then(Value::as_bool) == Some(true)
        || obj.get("backgrounded").and_then(Value::as_bool) == Some(true)
        || obj
            .get("status")
            .and_then(Value::as_str)
            .is_some_and(|s| s.eq_ignore_ascii_case("async_launched") || s.eq_ignore_ascii_case("backgrounded"))
        || obj
            .get("backgroundTaskId")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
    if !is_async {
        return None;
    }
    let id = obj
        .get("backgroundTaskId")
        .or_else(|| obj.get("agentId"))
        .or_else(|| obj.get("taskId"))
        .or_else(|| obj.get("task_id"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(tool_use_id)
        .to_owned();
    let label = obj
        .get("description")
        .or_else(|| obj.get("summary"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Some(BackgroundJobUpdate {
        id,
        tool_call_id: Some(tool_use_id.to_owned()),
        label,
        kind: None,
        running: true,
    })
}

fn extract_claude_tool_result_text_raw(block: &Value, tool_use_result: Option<&Value>) -> String {
    if let Some(content) = block.get("content") {
        if let Some(s) = content.as_str() {
            if !s.is_empty() {
                return s.to_owned();
            }
        } else if let Some(arr) = content.as_array() {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(|item| {
                    if item.get("type").and_then(Value::as_str) == Some("text") {
                        item.get("text").and_then(Value::as_str)
                    } else {
                        item.as_str()
                    }
                })
                .filter(|s| !s.is_empty())
                .collect();
            if !parts.is_empty() {
                return parts.join("\n");
            }
        }
    }
    if let Some(res) = tool_use_result {
        if let Some(s) = res.as_str() {
            return s.to_owned();
        }
        if let Some(obj) = res.as_object() {
            let stdout = obj.get("stdout").and_then(Value::as_str).unwrap_or("");
            let stderr = obj.get("stderr").and_then(Value::as_str).unwrap_or("");
            match (stdout.is_empty(), stderr.is_empty()) {
                (false, true) => return stdout.to_owned(),
                (true, false) => return stderr.to_owned(),
                (false, false) => return format!("{stdout}\n{stderr}"),
                (true, true) => {}
            }
        }
    }
    String::new()
}

pub(in crate::acp) fn parse_claude_ask_user_question(
    request_id: &str,
    input: &Value,
) -> Option<(ElicitationRequest, Vec<(String, String)>)> {
    let questions = input.get("questions").and_then(Value::as_array)?;
    if questions.is_empty() {
        return None;
    }
    let mut fields = Vec::new();
    let mut question_keys = Vec::new();
    for (idx, q) in questions.iter().enumerate() {
        let Some(q_text) = q.get("question").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) else {
            continue;
        };
        let Some(raw_opts) = q.get("options").and_then(Value::as_array) else {
            continue;
        };
        let options: Vec<ElicitationOption> = raw_opts
            .iter()
            .filter_map(|o| {
                let label = o.get("label").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())?;
                let description = o
                    .get("description")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                Some(ElicitationOption {
                    value: label.to_owned(),
                    label: label.to_owned(),
                    description,
                })
            })
            .collect();
        if options.is_empty() {
            continue;
        }
        let multi = q.get("multiSelect").and_then(Value::as_bool).unwrap_or(false);
        let key = format!("q{idx}");
        let header = q.get("header").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
        let (label, description) = if let Some(h) = header {
            if h == q_text {
                (q_text.to_owned(), None)
            } else {
                (q_text.to_owned(), Some(h.to_owned()))
            }
        } else {
            (q_text.to_owned(), None)
        };
        question_keys.push((key.clone(), q_text.to_owned()));
        fields.push(ElicitationField {
            key,
            label,
            description,
            required: true,
            kind: if multi {
                ElicitationFieldKind::MultiSelect(options)
            } else {
                ElicitationFieldKind::SingleSelect(options)
            },
        });
    }
    if fields.is_empty() {
        return None;
    }
    Some((
        ElicitationRequest {
            request_id: Value::String(request_id.to_owned()),
            message: String::new(),
            fields,
            url: None,
        },
        question_keys,
    ))
}

pub(in crate::acp) fn build_claude_permission_request(request_id: &str, req: &Value) -> (PermissionRequest, PendingClaudeToolApproval) {
    let tool_name = req
        .get("tool_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("tool")
        .to_owned();
    let display_name = req
        .get("display_name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&tool_name);
    let input = req.get("input").cloned().unwrap_or_else(|| json!({}));
    let tool_use_id = req
        .get("tool_use_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let detail = req
        .get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let permission_suggestions = req
        .get("permission_suggestions")
        .filter(|v| v.as_array().is_some_and(|a| !a.is_empty()))
        .cloned();

    let mut locations = Vec::new();
    let mut diffs = Vec::new();
    if let Some(obj) = input.as_object() {
        if let Some(path) = obj
            .get("file_path")
            .or_else(|| obj.get("notebook_path"))
            .or_else(|| obj.get("path"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            locations.push(path.to_owned());
        }
        if tool_name == "Edit" {
            if let Some(new_str) = obj.get("new_string").and_then(Value::as_str) {
                diffs.push(PermissionDiff {
                    path: locations.first().cloned(),
                    old_text: obj.get("old_string").and_then(Value::as_str).map(str::to_owned),
                    new_text: new_str.to_owned(),
                });
            }
        } else if tool_name == "Write" {
            if let Some(content) = obj.get("content").and_then(Value::as_str) {
                diffs.push(PermissionDiff {
                    path: locations.first().cloned(),
                    old_text: None,
                    new_text: content.to_owned(),
                });
            }
        }
    }

    let mut options = vec![PermissionOption {
        option_id: "allow".into(),
        name: "Allow once".into(),
        kind: "allow_once".into(),
    }];
    if permission_suggestions.is_some() {
        options.push(PermissionOption {
            option_id: "always".into(),
            name: "Always allow".into(),
            kind: "allow_always".into(),
        });
    }
    options.push(PermissionOption {
        option_id: "deny".into(),
        name: "Deny".into(),
        kind: "reject_once".into(),
    });

    let title = claude_tool_title(display_name, Some(&input));
    let perm = PermissionRequest {
        request_id: Value::String(request_id.to_owned()),
        tool_call_id: tool_use_id,
        title,
        name: Some(tool_name.clone()),
        kind: claude_tool_kind(&tool_name),
        locations,
        diffs,
        raw_input: Some(input.clone()),
        detail,
        options,
    };
    let stored = PendingClaudeToolApproval::Permission { input, permission_suggestions };
    (perm, stored)
}

pub(in crate::acp) fn handle_claude_stream_message(
    adapter: &ClaudeAdapter,
    client: &LocalClient,
    msg: &Value,
    state: &mut ClaudeReadState,
    tx: &EventSender,
) {
    if let Some(sid) = msg.get("session_id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        if state.session_id.as_deref() != Some(sid) {
            state.session_id = Some(sid.to_owned());
            if state.ready_sent {
                *client.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.to_owned());
            }
        }
    }
    let Some(kind) = msg.get("type").and_then(Value::as_str) else {
        return;
    };
    match kind {
        "control_response" => {
            let Some(resp) = msg.get("response") else {
                return;
            };
            let Some(req_id) = resp.get("request_id").and_then(Value::as_str) else {
                return;
            };
            let Some(ctrl) = adapter.controls.lock().unwrap_or_else(|e| e.into_inner()).remove(req_id) else {
                return;
            };
            let is_success = resp.get("subtype").and_then(Value::as_str) != Some("error");
            let inner = resp.get("response");
            match ctrl {
                ClaudeControlKind::Initialize => {
                    if !is_success {
                        let err = resp
                            .get("error")
                            .and_then(Value::as_str)
                            .unwrap_or("Claude Code initialization failed")
                            .to_owned();
                        let _ = tx.send(AcpEvent::Error(err));
                        return;
                    }
                    let commands = inner
                        .and_then(|r| r.get("commands"))
                        .and_then(Value::as_array)
                        .map(|a| parse_claude_commands(a))
                        .unwrap_or_default();
                    let (model, models) = inner
                        .and_then(|r| r.get("models"))
                        .and_then(Value::as_array)
                        .map(|a| parse_claude_models(a, state.requested_model.as_deref()))
                        .unwrap_or_else(|| (state.requested_model.clone(), None));
                    let mode_id = inner
                        .and_then(|r| r.get("current_permission_mode"))
                        .and_then(Value::as_str)
                        .unwrap_or("default");
                    let modes = Some(claude_session_modes(mode_id));
                    let sid = state.session_id.clone().unwrap_or_else(|| "claude".to_owned());
                    state.session_id = Some(sid.clone());
                    state.current_model = model.clone();
                    state.ready_sent = true;
                    *client.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.clone());
                    if !commands.is_empty() {
                        let _ = tx.send(AcpEvent::AvailableCommands(commands));
                    }
                    let _ = tx.send(AcpEvent::Ready {
                        session_id: sid,
                        agent_name: Some("Claude Code".into()),
                        model,
                        models,
                        modes,
                    });
                }
                ClaudeControlKind::SetPermissionMode(requested) => {
                    if is_success {
                        let mode = inner
                            .and_then(|r| r.get("mode"))
                            .and_then(Value::as_str)
                            .map(normalize_claude_mode)
                            .unwrap_or_else(|| normalize_claude_mode(&requested));
                        let _ = tx.send(AcpEvent::CurrentMode(mode.to_owned()));
                    } else if let Some(err) = resp.get("error").and_then(Value::as_str) {
                        let _ = tx.send(AcpEvent::Error(err.to_owned()));
                    }
                }
                ClaudeControlKind::SetModel(requested) => {
                    if is_success {
                        state.context_window = None;
                        if let Some(resolved) = inner
                            .and_then(|r| r.get("model"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            state.current_model = Some(resolved.to_owned());
                        }
                        let _ = tx.send(AcpEvent::CurrentModel(requested));
                    } else if let Some(err) = resp.get("error").and_then(Value::as_str) {
                        let _ = tx.send(AcpEvent::Error(err.to_owned()));
                    }
                }
                ClaudeControlKind::McpReconnect(server_name) => {
                    let result = if is_success {
                        Ok(())
                    } else {
                        let err = resp
                            .get("error")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                            .unwrap_or_else(|| format!("Failed to reconnect {server_name}"));
                        Err(err)
                    };
                    if let Some(waiter) = adapter
                        .mcp_waiters
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(req_id)
                    {
                        let _ = waiter.send(result);
                    }
                }
                ClaudeControlKind::Interrupt => {}
            }
        }
        "control_request" => {
            let Some(req_id) = msg.get("request_id").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                return;
            };
            let Some(req) = msg.get("request") else {
                return;
            };
            let subtype = req.get("subtype").and_then(Value::as_str).unwrap_or("");
            if subtype == "can_use_tool" {
                let tool_name = req.get("tool_name").and_then(Value::as_str).unwrap_or("");
                let input = req.get("input").cloned().unwrap_or_else(|| json!({}));
                if tool_name == "AskUserQuestion" {
                    if let Some((elic, question_keys)) = parse_claude_ask_user_question(req_id, &input) {
                        adapter.approvals.lock().unwrap_or_else(|e| e.into_inner()).insert(
                            req_id.to_owned(),
                            PendingClaudeToolApproval::AskUserQuestion { input, question_keys },
                        );
                        let _ = tx.send(AcpEvent::ElicitationRequest(elic));
                        return;
                    }
                }
                let (perm, stored) = build_claude_permission_request(req_id, req);
                adapter
                    .approvals
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(req_id.to_owned(), stored);
                let _ = tx.send(AcpEvent::PermissionRequest(perm));
            } else {
                let _ = client.send_json(&json!({
                    "type": "control_response",
                    "response": {
                        "subtype": "error",
                        "request_id": req_id,
                        "error": format!("Unsupported control request: {subtype}"),
                    }
                }));
            }
        }
        "system" => {
            let subtype = msg.get("subtype").and_then(Value::as_str).unwrap_or("");
            match subtype {
                "init" => {
                    let model = msg
                        .get("model")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let mode = msg
                        .get("permissionMode")
                        .and_then(Value::as_str)
                        .map(normalize_claude_mode);
                    if !state.ready_sent {
                        let sid = state.session_id.clone().unwrap_or_else(|| "claude".to_owned());
                        state.session_id = Some(sid.clone());
                        state.current_model = model.clone();
                        state.ready_sent = true;
                        *client.session_id.lock().unwrap_or_else(|e| e.into_inner()) = Some(sid.clone());
                        let _ = tx.send(AcpEvent::Ready {
                            session_id: sid,
                            agent_name: Some("Claude Code".into()),
                            model,
                            models: None,
                            modes: mode.map(claude_session_modes),
                        });
                    } else {
                        if let Some(m) = model {
                            if state.current_model.as_deref() != Some(m.as_str()) {
                                state.current_model = Some(m.clone());
                                let _ = tx.send(AcpEvent::Model(m));
                            }
                        }
                        if let Some(pm) = mode {
                            let _ = tx.send(AcpEvent::CurrentMode(pm.to_owned()));
                        }
                    }
                }
                "status" => {
                    if let Some(pm) = msg.get("permissionMode").and_then(Value::as_str) {
                        let _ = tx.send(AcpEvent::CurrentMode(normalize_claude_mode(pm).to_owned()));
                    }
                    if let Some(st) = msg.get("status") {
                        let activity = st.as_str().map(str::trim).filter(|s| !s.is_empty()).map(|s| {
                            if s.eq_ignore_ascii_case("compacting") {
                                "Compacting context…".to_owned()
                            } else {
                                s.to_owned()
                            }
                        });
                        state.has_activity_status = activity.is_some();
                        let _ = tx.send(AcpEvent::ActivityStatus(activity));
                    }
                }
                "commands_changed" => {
                    if let Some(cmds) = msg.get("commands").and_then(Value::as_array) {
                        let parsed = parse_claude_commands(cmds);
                        if !parsed.is_empty() {
                            let _ = tx.send(AcpEvent::AvailableCommands(parsed));
                        }
                    }
                }
                "task_started" | "task_progress" => {
                    let tool_call_id = msg
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let id = msg
                        .get("task_id")
                        .or_else(|| msg.get("id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| tool_call_id.clone());
                    if let Some(id) = id {
                        let label = msg
                            .get("description")
                            .or_else(|| msg.get("title"))
                            .or_else(|| msg.get("summary"))
                            .or_else(|| msg.get("last_tool_name"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let kind = msg
                            .get("task_type")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let _ = tx.send(AcpEvent::BackgroundJob(BackgroundJobUpdate {
                            id,
                            tool_call_id,
                            label,
                            kind,
                            running: true,
                        }));
                    }
                }
                "task_notification" => {
                    let tool_call_id = msg
                        .get("tool_use_id")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    let id = msg
                        .get("task_id")
                        .or_else(|| msg.get("id"))
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .or_else(|| tool_call_id.clone());
                    if let Some(id) = id {
                        let status = msg
                            .get("status")
                            .and_then(Value::as_str)
                            .map(|s| s.trim().to_ascii_lowercase());
                        let running = matches!(
                            status.as_deref(),
                            Some("running" | "in_progress" | "started" | "pending")
                        );
                        let label = msg
                            .get("summary")
                            .or_else(|| msg.get("description"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned);
                        let _ = tx.send(AcpEvent::BackgroundJob(BackgroundJobUpdate {
                            id,
                            tool_call_id,
                            label,
                            kind: None,
                            running,
                        }));
                    }
                }
                "api_retry" => {
                    let raw = msg
                        .get("error")
                        .or_else(|| msg.get("message"))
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
                _ => {}
            }
        }
        "stream_event" => {
            // Skip nested subagent streaming events so they do not interleave into the parent reply.
            if msg.get("parent_tool_use_id").and_then(Value::as_str).is_some() {
                return;
            }
            let Some(ev) = msg.get("event") else {
                return;
            };
            state.saw_stream_events_this_turn = true;
            adapter.turn_active.store(true, Ordering::Relaxed);
            match ev.get("type").and_then(Value::as_str).unwrap_or("") {
                "message_start" => {
                    if let Some(message) = ev.get("message") {
                        if let Some(m) = message
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                        {
                            if state.current_model.as_deref() != Some(m) {
                                state.current_model = Some(m.to_owned());
                                let _ = tx.send(AcpEvent::Model(m.to_owned()));
                            }
                        }
                        if let Some(used) = message.get("usage").and_then(extract_claude_message_usage) {
                            state.last_used = Some(used);
                            let _ = tx.send(AcpEvent::Usage(ContextUsage { used, size: state.context_window }));
                        }
                    }
                }
                "content_block_start" => {
                    if let Some(cb) = ev.get("content_block") {
                        if cb.get("type").and_then(Value::as_str) == Some("tool_use") {
                            let id = cb.get("id").and_then(Value::as_str).unwrap_or("").trim().to_owned();
                            let name = cb
                                .get("name")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                                .unwrap_or("tool")
                                .to_owned();
                            if !id.is_empty() && state.seen_tool_ids.insert(id.clone()) {
                                let _ = tx.send(AcpEvent::ToolCall(ToolCallData {
                                    id,
                                    title: name.clone(),
                                    name: Some(name.clone()),
                                    kind: claude_tool_kind(&name),
                                    status: ToolStatus::InProgress,
                                    output: String::new(),
                                    raw_input: None,
                                    diffs: Vec::new(),
                                    locations: Vec::new(),
                                }));
                            }
                        }
                    }
                }
                "content_block_delta" => {
                    if let Some(delta) = ev.get("delta") {
                        match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                            "text_delta" => {
                                if let Some(text) = delta.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                                    let _ = tx.send(AcpEvent::TextChunk(text.to_owned()));
                                }
                            }
                            "thinking_delta" => {
                                if let Some(thinking) =
                                    delta.get("thinking").and_then(Value::as_str).filter(|s| !s.is_empty())
                                {
                                    let _ = tx.send(AcpEvent::ThoughtChunk(thinking.to_owned()));
                                }
                            }
                            _ => {}
                        }
                    }
                }
                "message_delta" => {
                    if let Some(used) = ev.get("usage").and_then(extract_claude_message_usage) {
                        state.last_used = Some(used);
                        let _ = tx.send(AcpEvent::Usage(ContextUsage { used, size: state.context_window }));
                    }
                }
                _ => {}
            }
        }
        "assistant" => {
            if msg.get("parent_tool_use_id").and_then(Value::as_str).is_some() {
                return;
            }
            if let Some(err) = msg.get("error").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
                if let Some(sig) = crate::outage::classify_error_text(err) {
                    let _ = tx.send(AcpEvent::OutageNotice(sig));
                }
            }
            let Some(message) = msg.get("message") else {
                return;
            };
            if let Some(m) = message
                .get("model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                if state.current_model.as_deref() != Some(m) {
                    state.current_model = Some(m.to_owned());
                    let _ = tx.send(AcpEvent::Model(m.to_owned()));
                }
            }
            if let Some(used) = message.get("usage").and_then(extract_claude_message_usage) {
                state.last_used = Some(used);
                let _ = tx.send(AcpEvent::Usage(ContextUsage { used, size: state.context_window }));
            }
            let Some(content) = message.get("content").and_then(Value::as_array) else {
                return;
            };
            for block in content {
                match block.get("type").and_then(Value::as_str).unwrap_or("") {
                    "tool_use" => {
                        let id = block.get("id").and_then(Value::as_str).unwrap_or("").trim().to_owned();
                        if id.is_empty() {
                            continue;
                        }
                        let name = block
                            .get("name")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .unwrap_or("tool")
                            .to_owned();
                        let input = block.get("input").filter(|v| !v.is_null()).cloned();
                        let title = claude_tool_title(&name, input.as_ref());
                        let kind = claude_tool_kind(&name);
                        let (diffs, locations) = extract_input_diffs_and_locations(&name, input.as_ref());
                        if state.seen_tool_ids.insert(id.clone()) {
                            let _ = tx.send(AcpEvent::ToolCall(ToolCallData {
                                id,
                                title,
                                name: Some(name),
                                kind,
                                status: ToolStatus::InProgress,
                                output: String::new(),
                                raw_input: input,
                                diffs,
                                locations,
                            }));
                        } else {
                            let _ = tx.send(AcpEvent::ToolCallUpdate(ToolCallPatch {
                                id,
                                title: Some(title),
                                name: Some(name),
                                kind,
                                status: None,
                                output: None,
                                raw_input: input,
                                diffs: (!diffs.is_empty()).then_some(diffs),
                                locations: (!locations.is_empty()).then_some(locations),
                            }));
                        }
                    }
                    "text" if !state.saw_stream_events_this_turn => {
                        if let Some(text) = block.get("text").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            let _ = tx.send(AcpEvent::TextChunk(text.to_owned()));
                        }
                    }
                    "thinking" if !state.saw_stream_events_this_turn => {
                        if let Some(thinking) = block.get("thinking").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                            let _ = tx.send(AcpEvent::ThoughtChunk(thinking.to_owned()));
                        }
                    }
                    _ => {}
                }
            }
        }
        "user" => {
            if msg.get("parent_tool_use_id").and_then(Value::as_str).is_some() {
                return;
            }
            let tool_use_result = msg.get("tool_use_result");
            let Some(content) = msg.get("message").and_then(|m| m.get("content")).and_then(Value::as_array) else {
                return;
            };
            for block in content {
                if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let Some(id) = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let is_error = block.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                let output = extract_claude_tool_result_text(block, tool_use_result);
                if !is_error {
                    if let Some(bg) = claude_async_tool_result_job(id, tool_use_result) {
                        let _ = tx.send(AcpEvent::BackgroundJob(bg));
                    }
                }
                let _ = tx.send(AcpEvent::ToolCallUpdate(ToolCallPatch {
                    id: id.to_owned(),
                    title: None,
                    name: None,
                    kind: None,
                    status: Some(if is_error { ToolStatus::Failed } else { ToolStatus::Completed }),
                    output: Some(output),
                    raw_input: None,
                    diffs: None,
                    locations: None,
                }));
            }
        }
        "rate_limit_event" => {
            if let Some(info) = msg.get("rate_limit_info") {
                let status = info.get("status").and_then(Value::as_str).unwrap_or("");
                if !status.is_empty() && status != "allowed" {
                    let rate_type = info.get("rateLimitType").and_then(Value::as_str).unwrap_or("rate limit");
                    let detail = format!("Claude Code rate limit ({rate_type}): {status}");
                    let sig = crate::outage::classify_error_text(&detail).unwrap_or(crate::outage::SessionOutageSignal {
                        kind: crate::outage::SessionOutageKind::RateLimited,
                        title: "Rate limited".to_owned(),
                        detail,
                        retrying: false,
                    });
                    let _ = tx.send(AcpEvent::OutageNotice(sig));
                }
            }
        }
        "result" => {
            let new_win = extract_claude_context_window(msg);
            if let Some(win) = new_win {
                state.context_window = Some(win);
            }
            let last_iter_used = msg
                .get("usage")
                .and_then(|u| u.get("iterations"))
                .and_then(Value::as_array)
                .and_then(|arr| arr.last())
                .and_then(extract_claude_message_usage);
            if last_iter_used.is_some() || new_win.is_some() {
                if let Some(used) = last_iter_used.or(state.last_used) {
                    state.last_used = Some(used);
                    let _ = tx.send(AcpEvent::Usage(ContextUsage { used, size: state.context_window }));
                }
            }
            let turn_usage = TurnUsage {
                input_tokens: msg.pointer("/usage/input_tokens").and_then(Value::as_u64),
                output_tokens: msg.pointer("/usage/output_tokens").and_then(Value::as_u64),
                cached_read_tokens: msg.pointer("/usage/cache_read_input_tokens").and_then(Value::as_u64),
                cost_usd: msg.get("total_cost_usd").and_then(Value::as_f64),
                duration_ms: msg.get("duration_ms").and_then(Value::as_u64),
            };
            if turn_usage.input_tokens.is_some()
                || turn_usage.output_tokens.is_some()
                || turn_usage.cost_usd.is_some()
                || turn_usage.duration_ms.is_some()
            {
                let _ = tx.send(AcpEvent::TurnUsage(turn_usage));
            }
            if state.has_activity_status {
                state.has_activity_status = false;
                let _ = tx.send(AcpEvent::ActivityStatus(None));
            }
            let is_error = msg.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            let stop_reason = msg
                .get("stop_reason")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let cancelled = client.cancel_requested.swap(false, Ordering::Relaxed);
            let was_active = adapter.turn_active.swap(false, Ordering::Relaxed);
            state.saw_stream_events_this_turn = false;
            if is_error {
                let err_msg = msg
                    .get("errors")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                    .filter(|s| !s.is_empty())
                    .or_else(|| {
                        msg.get("result")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty())
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| {
                        msg.get("subtype")
                            .and_then(Value::as_str)
                            .unwrap_or("Claude Code error")
                            .to_owned()
                    });
                if was_active {
                    let effective_stop = if cancelled { Some("cancelled".into()) } else { stop_reason };
                    let _ = tx.send(AcpEvent::TurnDone {
                        stop_reason: effective_stop,
                        error: Some(err_msg),
                    });
                } else {
                    let _ = tx.send(AcpEvent::Error(err_msg));
                }
            } else if was_active {
                let effective_stop = if cancelled {
                    Some("cancelled".into())
                } else {
                    stop_reason.or_else(|| Some("end_turn".into()))
                };
                let _ = tx.send(AcpEvent::TurnDone { stop_reason: effective_stop, error: None });
            }
        }
        _ => {}
    }
}


