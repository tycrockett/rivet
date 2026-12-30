use super::*;

#[test]
fn parses_rivet_command_variants() {
    let acp_only = |_: &str| Some(vec!["acp".to_owned()]);
    let def = parse_command_inner(&[], None, &BTreeMap::new(), acp_only);
    assert_eq!(def.program, "omp");
    assert_eq!(def.args, vec!["acp"]);
    assert_eq!(def.label, "omp");
    assert_eq!(def.display, "omp acp");

    let omp = parse_command_inner(&["omp".into()], None, &BTreeMap::new(), acp_only);
    assert_eq!(omp.program, "omp");
    assert_eq!(omp.args, vec!["acp"]);
    assert_eq!(omp.label, "omp");
    assert_eq!(omp.display, "omp acp");

    let goose = parse_command_inner(&["goose".into()], None, &BTreeMap::new(), acp_only);
    assert_eq!(goose.program, "goose");
    assert_eq!(goose.args, vec!["acp"]);
    assert_eq!(goose.label, "goose");
    assert_eq!(goose.display, "goose acp");

    let rpc_probe = |bin: &str| match harness_key(bin).as_str() {
        "custom-rpc" => Some(vec!["--mode".to_owned(), "rpc".to_owned()]),
        "rho" | "agy" => Some(vec!["acp".to_owned()]),
        _ => None,
    };
    let single = parse_command_inner(&["custom-rpc".into()], None, &BTreeMap::new(), rpc_probe);
    assert_eq!(single.program, "custom-rpc");
    assert_eq!(single.args, vec!["--mode", "rpc"]);
    assert_eq!(single.label, "custom-rpc");
    assert_eq!(single.display, "custom-rpc --mode rpc");

    let rpc_flags = parse_command_inner(&["custom-rpc".into(), "--no-permission".into()], None, &BTreeMap::new(), rpc_probe);
    assert_eq!(rpc_flags.program, "custom-rpc");
    assert_eq!(rpc_flags.args, vec!["--mode", "rpc", "--no-permission"]);
    assert_eq!(rpc_flags.display, "custom-rpc --mode rpc --no-permission");

    // Known ACP harness with flags prepends `acp` automatically.
    let acp_flags = parse_command_inner(&["rho".into(), "--model".into(), "gemini/pro".into()], None, &BTreeMap::new(), rpc_probe);
    assert_eq!(acp_flags.program, "rho");
    assert_eq!(acp_flags.args, vec!["acp", "--model", "gemini/pro"]);
    assert_eq!(acp_flags.display, "rho acp --model gemini/pro");

    // Unknown / stdio-only binary with flags passes flags verbatim without injecting `acp`.
    let stdio_flags = parse_command_inner(&["claude-code-acp".into(), "--stdio".into()], None, &BTreeMap::new(), rpc_probe);
    assert_eq!(stdio_flags.program, "claude-code-acp");
    assert_eq!(stdio_flags.args, vec!["--stdio"]);
    assert_eq!(stdio_flags.display, "claude-code-acp --stdio");

    let explicit = parse_command_inner(&["/usr/local/bin/rho".into(), "acp".into(), "--t3code".into()], None, &BTreeMap::new(), rpc_probe);
    assert_eq!(explicit.program, "/usr/local/bin/rho");
    assert_eq!(explicit.args, vec!["acp", "--t3code"]);
    assert_eq!(explicit.label, "rho");
    assert_eq!(explicit.display, "rho acp --t3code");
}

#[test]
fn detects_default_args_from_help_and_settings_acp_args() {
    // omp-style help lists both rpc and acp under --mode → prefers acp.
    let omp_help = "FLAGS\n  --mode=<value>   Output mode: text (default), json, rpc, acp, or rpc-ui\n";
    assert_eq!(detect_default_args_from_help(omp_help), vec!["acp"]);

    // rho-style multi-line clap help lists --mode with interactive/rpc/json and no acp → --mode rpc.
    let rho_help = "Options:\n      --mode <MODE>\n          Execution mode: interactive, rpc, or json [default: interactive]\n";
    assert_eq!(detect_default_args_from_help(rho_help), vec!["--mode", "rpc"]);

    // Subcommand-based ACP CLI → acp.
    let goose_help = "Commands:\n  acp    Start ACP server\n";
    assert_eq!(detect_default_args_from_help(goose_help), vec!["acp"]);

    // Unknown / empty help → fallback acp.
    assert_eq!(detect_default_args_from_help(""), vec!["acp"]);

    // settings.acpArgs overrides auto-detection for any harness name.
    let mut settings: Settings = serde_json::from_value(json!({})).unwrap();
    settings.extra.insert(
        ACP_ARGS_KEY.into(),
        json!({
            "AGY": "acp --sandbox",
            "/usr/local/bin/mycli": " --mode rpc --no-permission ",
            "blank": "   ",
        }),
    );
    let parsed = default_args_of(&settings);
    assert_eq!(parsed.get("agy").map(String::as_str), Some("acp --sandbox"));
    assert_eq!(parsed.get("mycli").map(String::as_str), Some("--mode rpc --no-permission"));
    assert!(!parsed.contains_key("blank"));

    let spec = parse_command_with_settings(&["agy".into()], &settings);
    assert_eq!(spec.args, vec!["acp", "--sandbox"]);
    assert_eq!(spec.display, "agy acp --sandbox");

    let rpc_spec = parse_command_with_settings(&["mycli".into()], &settings);
    assert_eq!(rpc_spec.args, vec!["--mode", "rpc", "--no-permission"]);

    let rpc_extra = parse_command_with_settings(&["mycli".into(), "--smol".into()], &settings);
    assert_eq!(rpc_extra.args, vec!["--mode", "rpc", "--no-permission", "--smol"]);

    // End-to-end --help probe on a real executable script (not named rho).
    let dir = std::env::temp_dir().join(format!("rivet-help-probe-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let script = dir.join("custom-agent");
    std::fs::write(
        &script,
        "#!/bin/sh\necho 'Options:'\necho '  --mode <MODE>'\necho '      Execution mode: interactive, rpc, or json'\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }
    let empty: Settings = serde_json::from_value(json!({})).unwrap();
    let probed = parse_command_with_settings(&[script.to_str().unwrap().into()], &empty);
    assert_eq!(probed.args, vec!["--mode", "rpc"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parses_session_update_variants() {
    let chunk = parse_session_update(Some(&json!({
        "sessionId": "s1",
        "update": {
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "hello" }
        }
    })));
    assert_eq!(chunk, Some(AcpEvent::TextChunk("hello".into())));

    let thought = parse_session_update(Some(&json!({
        "sessionId": "s1",
        "update": {
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": "hmm" }
        }
    })));
    assert_eq!(thought, Some(AcpEvent::ThoughtChunk("hmm".into())));

    let call = parse_session_update(Some(&json!({
        "sessionId": "s1",
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "tc1",
            "title": "Read README.md",
            "name": "read",
            "kind": "read",
            "status": "in_progress"
        }
    })));
    assert_eq!(
        call,
        Some(AcpEvent::ToolCall(ToolCallData {
            id: "tc1".into(),
            title: "Read README.md".into(),
            name: Some("read".into()),
            kind: Some("read".into()),
            status: ToolStatus::InProgress,
            output: String::new(),
            raw_input: None,
            diffs: Vec::new(),
            locations: Vec::new(),
        }))
    );

    let patch = parse_session_update(Some(&json!({
        "sessionId": "s1",
        "update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc1",
            "status": "completed",
            "content": [{ "type": "content", "content": { "type": "text", "text": "ok" } }]
        }
    })));
    assert_eq!(
        patch,
        Some(AcpEvent::ToolCallUpdate(ToolCallPatch {
            id: "tc1".into(),
            title: None,
            name: None,
            kind: None,
            status: Some(ToolStatus::Completed),
            output: Some("ok".into()),
            raw_input: None,
            diffs: None,
            locations: None,
        }))
    );
}

#[test]
fn parses_permission_request() {
    let req = parse_permission_request(
        json!(5),
        Some(&json!({
            "sessionId": "s1",
            "toolCall": { "toolCallId": "c1", "title": "Run cargo test", "rawInput": { "cmd": "cargo test" } },
            "options": [
                { "optionId": "allow-once", "name": "Allow once", "kind": "allow_once" },
                { "optionId": "reject-once", "name": "Reject", "kind": "reject_once" }
            ]
        })),
    )
    .unwrap();
    assert_eq!(req.request_id, json!(5));
    assert_eq!(req.title, "Run cargo test");
    assert_eq!(req.options.len(), 2);
    assert_eq!(req.options[0].option_id, "allow-once");
}

#[test]
fn extracts_model_name_from_config_options() {
    let opts = json!([
        { "id": "mode", "category": "mode", "currentValue": "default" },
        {
            "id": "model",
            "category": "model",
            "currentValue": "google/gemini-4-neon",
            "options": [
                { "value": "google/gemini-4-neon", "name": "Gemini 4 Neon" }
            ]
        }
    ]);
    assert_eq!(extract_model_from_config_options(Some(&opts)), Some("Gemini 4 Neon".into()));
}

#[test]
fn roundtrips_initialize_session_prompt_and_permission_over_stdio() {
    // Minimal mock ACP agent over stdio: handles initialize, session/new,
    // session/prompt (emitting thought, tool_call, permission request,
    // tool_call_update, text chunk, and prompt result).
    let script = r#"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-acp","title":"Mock ACP","version":"0.1"},"agentCapabilities":{"mcpCapabilities":{"http":true},"promptCapabilities":{"image":true}}}}'
  ;;
*'"method":"session/new"'*'"url":"http://127.0.0.1:41779/mcp?tab=7"'*'"name":"X-Rivet-Tab"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_1","configOptions":[{"id":"model","category":"model","currentValue":"m1","options":[{"value":"m1","name":"Mock Model"}]}]}}'
  ;;
*'"method":"session/prompt"'*'"type":"image"'*'"mimeType":"image/png"'*)
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_1","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"thinking..."}}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_1","update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","title":"Run ls","name":"bash","kind":"execute","status":"pending"}}}'
  printf '%s\n' '{"jsonrpc":"2.0","id":99,"method":"session/request_permission","params":{"sessionId":"sess_1","toolCall":{"toolCallId":"tc_1","title":"Run ls"},"options":[{"optionId":"allow","name":"Allow","kind":"allow_once"}]}}'
  ;;
*'"id":99'*'"optionId":"allow"'*)
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_1","update":{"sessionUpdate":"tool_call_update","toolCallId":"tc_1","status":"completed","content":[{"type":"content","content":{"type":"text","text":"Cargo.toml"}}]}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"All set."}}}}'
  printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
  ;;
  esac
done
"#;
    let mcp = McpServerConfig::Http {
        name: "rivet".into(),
        url: "http://127.0.0.1:41779/mcp?tab=7".into(),
        headers: vec![("X-Rivet-Tab".into(), "7".into())],
    };
    let (client, mut rx) = AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), script.into()], vec![mcp], None).unwrap();
    let next = |rx: &mut EventReceiver| {
        for _ in 0..200 {
            if let Ok(ev) = rx.try_recv() {
                return ev;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("timed out waiting for ACP event");
    };

    assert_eq!(
        next(&mut rx),
        AcpEvent::Ready {
            session_id: "sess_1".into(),
            agent_name: Some("Mock ACP".into()),
            model: Some("Mock Model".into()),
            models: Some(SessionModels {
                config_id: "model".into(),
                current_id: "m1".into(),
                available: vec![SessionModel {
                    id: "m1".into(),
                    name: "Mock Model".into(),
                    description: None,
                }],
            }),
            modes: None,
        }
    );

    client
        .send_prompt_blocks(&[
            PromptBlock::Text("hello".into()),
            PromptBlock::Image { mime_type: "image/png".into(), data: "AAAA".into() },
        ])
        .unwrap();
    assert_eq!(next(&mut rx), AcpEvent::ThoughtChunk("thinking...".into()));
    assert!(matches!(next(&mut rx), AcpEvent::ToolCall(tc) if tc.id == "tc_1" && tc.status == ToolStatus::Pending));

    let AcpEvent::PermissionRequest(req) = next(&mut rx) else {
        panic!("expected permission request");
    };
    assert_eq!(req.request_id, json!(99));
    client.respond_permission(req.request_id, Some("allow"));

    assert!(matches!(
        next(&mut rx),
        AcpEvent::ToolCallUpdate(p) if p.id == "tc_1" && p.status == Some(ToolStatus::Completed) && p.output.as_deref() == Some("Cargo.toml")
    ));
    assert_eq!(next(&mut rx), AcpEvent::TextChunk("All set.".into()));
    assert_eq!(
        next(&mut rx),
        AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None }
    );

    client.close();
}

#[test]
fn loads_existing_session_replays_history_and_falls_back_on_error() {
    let next = |rx: &mut EventReceiver| {
        for _ in 0..200 {
            if let Ok(ev) = rx.try_recv() {
                return ev;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("timed out waiting for ACP event");
    };

    // 1. Successful session/load replays user & agent chunks, then emits Ready.
    let replay_script = r#"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock","title":"Mock"},"agentCapabilities":{"loadSession":true}}}'
  ;;
*'"method":"session/load"'*'"sessionId":"sess_saved"'*)
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_saved","update":{"sessionUpdate":"user_message_chunk","content":{"type":"text","text":"prior question"}}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_saved","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"prior answer"}}}}'
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"configOptions":[{"id":"model","category":"model","currentValue":"m2","options":[{"value":"m2","name":"Restored Model"}]}]}}'
  ;;
  esac
done
"#;
    let (client, mut rx) = AcpClient::spawn(
        "/tmp",
        "/bin/sh",
        &["-c".into(), replay_script.into()],
        Vec::new(),
        Some("sess_saved".into()),
    )
    .unwrap();
    assert_eq!(next(&mut rx), AcpEvent::UserChunk("prior question".into()));
    assert_eq!(next(&mut rx), AcpEvent::TextChunk("prior answer".into()));
    assert_eq!(
        next(&mut rx),
        AcpEvent::Ready {
            session_id: "sess_saved".into(),
            agent_name: Some("Mock".into()),
            model: Some("Restored Model".into()),
            models: Some(SessionModels {
                config_id: "model".into(),
                current_id: "m2".into(),
                available: vec![SessionModel {
                    id: "m2".into(),
                    name: "Restored Model".into(),
                    description: None,
                }],
            }),
            modes: None,
        }
    );
    client.close();

    // 2. Failed session/load automatically falls back to session/new.
    let fallback_script = r#"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock"},"agentCapabilities":{"loadSession":true}}}'
  ;;
*'"method":"session/load"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-32002,"message":"Session not found"}}'
  ;;
*'"method":"session/new"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"sessionId":"sess_fresh"}}'
  ;;
  esac
done
"#;
    let (client2, mut rx2) = AcpClient::spawn(
        "/tmp",
        "/bin/sh",
        &["-c".into(), fallback_script.into()],
        Vec::new(),
        Some("sess_missing".into()),
    )
    .unwrap();
    assert_eq!(
        next(&mut rx2),
        AcpEvent::Ready {
            session_id: "sess_fresh".into(),
            agent_name: Some("mock".into()),
            model: None,
            models: None,
            modes: None,
        }
    );
    client2.close();
}

#[test]
fn parses_available_commands_update() {
    let ev = parse_session_update(Some(&json!({
        "sessionId": "s1",
        "update": {
            "sessionUpdate": "available_commands_update",
            "availableCommands": [
                { "name": "switch", "description": "Switch model", "input": { "hint": "[model]" } },
                { "name": "fast", "description": "Toggle fast service" }
            ]
        }
    })));
    assert_eq!(
        ev,
        Some(AcpEvent::AvailableCommands(vec![
            SlashCommand { name: "switch".into(), description: "Switch model".into(), hint: Some("[model]".into()) },
            SlashCommand { name: "fast".into(), description: "Toggle fast service".into(), hint: None },
        ]))
    );
}

#[test]
fn extracts_modes_from_modes_or_config_options_and_updates() {
    let from_modes = extract_modes(&json!({
        "modes": {
            "currentModeId": "default",
            "availableModes": [
                { "id": "default", "name": "Default", "description": "Ask first" },
                { "id": "auto", "name": "Auto", "description": "Approve safe commands" }
            ]
        }
    }))
    .unwrap();
    assert_eq!(from_modes.current_id, "default");
    assert_eq!(from_modes.current_name(), "Default");
    assert_eq!(from_modes.available.len(), 2);
    assert_eq!(from_modes.available[1].description.as_deref(), Some("Approve safe commands"));

    let from_config = extract_modes(&json!({
        "configOptions": [
            {
                "id": "mode",
                "category": "mode",
                "currentValue": "plan",
                "options": [
                    { "value": "default", "name": "Default" },
                    { "value": "plan", "name": "Plan", "description": "Read-only" }
                ]
            }
        ]
    }))
    .unwrap();
    assert_eq!(from_config.current_id, "plan");
    assert_eq!(from_config.current_name(), "Plan");

    let ev = parse_session_update(Some(&json!({
        "sessionId": "s1",
        "update": { "sessionUpdate": "current_mode_update", "currentModeId": "auto" }
    })));
    assert_eq!(ev, Some(AcpEvent::CurrentMode("auto".into())));

    let updates = parse_session_updates(Some(&json!({
        "sessionId": "s1",
        "update": {
            "sessionUpdate": "config_option_update",
            "configOptions": [
                { "id": "model", "category": "model", "currentValue": "m1", "options": [{ "value": "m1", "name": "Model 1" }] },
                { "id": "mode", "category": "mode", "currentValue": "auto", "options": [{ "value": "default", "name": "Default" }, { "value": "auto", "name": "Auto" }] }
            ]
        }
    })));
    assert_eq!(updates.len(), 3);
    assert_eq!(updates[0], AcpEvent::Model("Model 1".into()));
    assert!(matches!(&updates[1], AcpEvent::Models(m) if m.current_id == "m1" && m.available.len() == 1));
    assert!(matches!(&updates[2], AcpEvent::Modes(m) if m.current_id == "auto" && m.available.len() == 2));
}

#[test]
fn switches_mode_and_falls_back_to_set_config_option() {
    let next = |rx: &mut EventReceiver| {
        for _ in 0..200 {
            if let Ok(ev) = rx.try_recv() {
                return ev;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("timed out waiting for ACP event");
    };

    // Agent that rejects session/set_mode with -32601 and handles session/set_config_option.
    let script = r#"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock"}}}'
  ;;
*'"method":"session/new"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s1","modes":{"currentModeId":"default","availableModes":[{"id":"default","name":"Default"},{"id":"auto","name":"Auto"}]}}}'
  ;;
*'"method":"session/set_mode"'*'"modeId":"auto"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":3,"error":{"code":-32601,"message":"Method not found"}}'
  ;;
*'"method":"session/set_config_option"'*'"configId":"mode"'*'"value":"auto"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{"configOptions":[{"id":"mode","category":"mode","currentValue":"auto","options":[{"value":"default","name":"Default"},{"value":"auto","name":"Auto"}]}]}}'
  ;;
  esac
done
"#;
    let (client, mut rx) = AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), script.into()], Vec::new(), None).unwrap();
    let AcpEvent::Ready { modes: Some(modes), .. } = next(&mut rx) else {
        panic!("expected Ready with modes");
    };
    assert_eq!(modes.current_id, "default");

    client.set_mode("auto").unwrap();
    let AcpEvent::Modes(updated) = next(&mut rx) else {
        panic!("expected Modes update from fallback");
    };
    assert_eq!(updated.current_id, "auto");
    client.close();
}

#[test]
fn parses_default_acp_command_and_alias_expansions() {
    let single_def = parse_command_with_default(&[], Some("agy"));
    assert_eq!(single_def.program, "agy");
    assert_eq!(single_def.args, vec!["acp"]);
    assert_eq!(single_def.display, "agy acp");

    let multi_def = parse_command_with_default(&[], Some("agy acp --sandbox"));
    assert_eq!(multi_def.program, "agy");
    assert_eq!(multi_def.args, vec!["acp", "--sandbox"]);
    assert_eq!(multi_def.display, "agy acp --sandbox");

    let override_def = parse_command_with_default(&["goose".into()], Some("agy acp"));
    assert_eq!(override_def.program, "goose");
    assert_eq!(override_def.args, vec!["acp"]);

    assert_eq!(split_shell_words("FOO=1 'my bin' --flag \"hello world\""), vec!["FOO=1", "my bin", "--flag", "hello world"]);

    let (env, prog, args) = parse_alias_expansion("DEBUG=1 agy --sandbox").unwrap();
    assert_eq!(env, vec![("DEBUG".into(), "1".into())]);
    assert_eq!(prog, "agy");
    assert_eq!(args, vec!["--sandbox"]);
    assert_eq!(merge_alias_args(&args, &["acp".into()]), vec!["acp", "--sandbox"]);
    assert_eq!(merge_alias_args(&["acp".into(), "--sandbox".into()], &["acp".into()]), vec!["acp", "--sandbox"]);
    assert_eq!(merge_alias_args(&["@pkg/agent".into()], &["acp".into()]), vec!["@pkg/agent", "acp"]);

    let lookup = parse_shell_lookup("welcome banner\n__RIVET_ALIAS__omp --model foo\n__RIVET_ENV_PATH__/opt/bin:/usr/bin\n");
    assert_eq!(lookup.alias.as_deref(), Some("omp --model foo"));
    assert_eq!(lookup.env_path.as_deref(), Some("/opt/bin:/usr/bin"));
}

#[test]
fn reads_per_harness_default_modes_from_settings() {
    let mut s: Settings = serde_json::from_value(json!({})).unwrap();
    s.extra.insert(
        ACP_MODES_KEY.into(),
        json!({
            "AGY": "auto",
            "/usr/local/bin/omp": "plan",
            "empty": "   "
        }),
    );
    let modes = default_modes_of(&s);
    assert_eq!(modes.get("agy").map(String::as_str), Some("auto"));
    assert_eq!(modes.get("omp").map(String::as_str), Some("plan"));
    assert!(!modes.contains_key("empty"));
    assert_eq!(default_mode_for(&s, "/opt/homebrew/bin/agy").as_deref(), Some("auto"));
    assert_eq!(default_mode_for(&s, "goose"), None);
}

#[test]
fn parses_structured_permission_request_fields() {
    let params = json!({
        "toolCall": {
            "toolCallId": "tc_42",
            "title": "File src/agent_tab.rs",
            "name": "edit_file",
            "kind": "edit",
            "locations": [{"path": "/repo/src/agent_tab.rs", "line": 12}],
            "content": [
                {"type": "diff", "path": "/repo/src/agent_tab.rs", "oldText": "let a = 1;", "newText": "let a = 2;"}
            ],
            "rawInput": {
                "Path": "/repo/src/agent_tab.rs",
                "Target": "let a = 1;",
                "Replacement": "let a = 2;"
            }
        },
        "options": [
            {"optionId": "allow_once", "name": "Allow", "kind": "allow_once"},
            {"optionId": "reject_once", "name": "Deny", "kind": "reject_once"}
        ]
    });
    let req = parse_permission_request(json!(7), Some(&params)).expect("parsed");
    assert_eq!(req.tool_call_id.as_deref(), Some("tc_42"));
    assert_eq!(req.name.as_deref(), Some("edit_file"));
    assert_eq!(req.kind.as_deref(), Some("edit"));
    assert_eq!(req.locations, vec!["/repo/src/agent_tab.rs"]);
    assert_eq!(
        req.diffs,
        vec![PermissionDiff {
            path: Some("/repo/src/agent_tab.rs".into()),
            old_text: Some("let a = 1;".into()),
            new_text: "let a = 2;".into(),
        }]
    );
    assert!(req.raw_input.is_some());
    assert_eq!(req.options.len(), 2);
}

#[test]
fn parses_usage_update_and_nested_usage_blocks() {
    let std_update = parse_session_update(Some(&json!({
        "sessionId": "s1",
        "update": {
            "sessionUpdate": "usage_update",
            "used": 53000,
            "size": 200000
        }
    })));
    assert_eq!(std_update, Some(AcpEvent::Usage(ContextUsage { used: 53_000, size: Some(200_000) })));

    let prompt_usage = extract_context_usage(&json!({
        "stopReason": "end_turn",
        "usage": {
            "inputTokens": 35000,
            "outputTokens": 12000,
            "totalTokens": 47000,
            "contextWindow": 1000000
        }
    }));
    assert_eq!(prompt_usage, Some(ContextUsage { used: 47_000, size: Some(1_000_000) }));

    let summed_usage = extract_context_usage(&json!({
        "_meta": {
            "usage": {
                "inputTokens": 10000,
                "cachedReadTokens": 5000,
                "outputTokens": 2500
            }
        }
    }));
    assert_eq!(summed_usage, Some(ContextUsage { used: 17_500, size: None }));

    // Arbitrary non-usage updates with unrelated top-level `size` must not produce usage events.
    let unrelated = parse_session_updates(Some(&json!({
        "sessionId": "s1",
        "update": {
            "sessionUpdate": "session_info_update",
            "title": "Fix layout",
            "size": 999
        }
    })));
    assert_eq!(unrelated, vec![AcpEvent::Title("Fix layout".into())]);

    // Top-level `used` & `size` on `usage_update` take precedence over auxiliary `_meta.usage`.
    let top_wins = parse_session_updates(Some(&json!({
        "sessionId": "s1",
        "update": {
            "sessionUpdate": "usage_update",
            "used": 53000,
            "size": 200000,
            "_meta": {
                "usage": {
                    "inputTokens": 1200,
                    "outputTokens": 300
                }
            }
        }
    })));
    assert_eq!(top_wins, vec![AcpEvent::Usage(ContextUsage { used: 53_000, size: Some(200_000) })]);

    // `maxTokens` / `max_tokens` / `limit` (max output tokens / rate limits) must never be read as context window size.
    let max_output = extract_context_usage(&json!({
        "usage": {
            "inputTokens": 4000,
            "outputTokens": 1000,
            "maxTokens": 8192,
            "limit": 16384
        }
    }));
    assert_eq!(max_output, Some(ContextUsage { used: 5_000, size: None }));

    // Anthropic / Pi / OMP cache token aliases and thoughtTokens are counted in fallback mode.
    let anthropic_raw = extract_context_usage(&json!({
        "usage": {
            "input_tokens": 120,
            "cache_read_input_tokens": 85000,
            "cache_creation_input_tokens": 5000,
            "output_tokens": 600,
            "thought_tokens": 280
        }
    }));
    assert_eq!(anthropic_raw, Some(ContextUsage { used: 91_000, size: None }));

    // Tool call updates carrying subagent/tool usage must never overwrite parent session context usage.
    let tool_update = parse_session_updates(Some(&json!({
        "sessionId": "s1",
        "update": {
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc_subagent",
            "status": "completed",
            "_meta": {
                "usage": {
                    "totalTokens": 3200
                }
            }
        }
    })));
    assert_eq!(tool_update.len(), 1);
    assert!(matches!(tool_update[0], AcpEvent::ToolCallUpdate(_)));
}

#[test]
fn prompt_response_turn_usage_does_not_clobber_authoritative_usage_update() {
    let dir = std::env::temp_dir().join(format!("rivet-acp-usage-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let script = dir.join("mock-usage-acp.sh");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-usage"}}}'
  ;;
*'"method":"session/new"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_u1"}}'
  ;;
*'"method":"session/prompt"'*'"text":"multi-tool"'*)
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_u1","update":{"sessionUpdate":"usage_update","used":48000,"size":200000}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_u1","update":{"sessionUpdate":"tool_call","toolCallId":"tc_1","title":"Subagent","status":"completed","_meta":{"usage":{"totalTokens":3000}}}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_u1","update":{"sessionUpdate":"usage_update","used":62000,"size":200000}}}'
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_u1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Done."},"_meta":{"usage":{"outputTokens":15}}}}}'
  printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn","usage":{"totalTokens":380000,"inputTokens":360000,"outputTokens":20000,"cachedReadTokens":320000}}}'
  exit 0
  ;;
  esac
done
"#;
    std::fs::write(&script, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }

    let (client, mut rx) = AcpClient::spawn(
        dir.to_str().unwrap(),
        script.to_str().unwrap(),
        &[],
        Vec::new(),
        None,
    )
    .expect("spawn mock usage ACP");

    let next = |rx: &mut EventReceiver| {
        let start = std::time::Instant::now();
        loop {
            if let Ok(ev) = rx.try_recv() {
                return ev;
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(3), "timed out waiting for ACP event");
            thread::sleep(std::time::Duration::from_millis(10));
        }
    };

    assert!(matches!(next(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "sess_u1"));
    client.send_prompt_blocks(&[PromptBlock::Text("multi-tool".into())]).unwrap();

    assert_eq!(next(&mut rx), AcpEvent::Usage(ContextUsage { used: 48_000, size: Some(200_000) }));
    assert!(matches!(next(&mut rx), AcpEvent::ToolCall(tc) if tc.id == "tc_1"));
    assert_eq!(next(&mut rx), AcpEvent::Usage(ContextUsage { used: 62_000, size: Some(200_000) }));
    assert_eq!(next(&mut rx), AcpEvent::TextChunk("Done.".into()));
    // PromptResponse's 380k cumulative turn total MUST NOT emit a bogus AcpEvent::Usage before TurnDone.
    assert_eq!(next(&mut rx), AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None });

    client.close();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn size_only_and_zero_fallback_updates_do_not_wipe_used_and_rho_uses_cached_window() {
    let mut acp_state = ReadState::new();
    // Initial fallback turn usage (agent without usage_update).
    let u1 = acp_state.apply_parsed_usage(
        ParsedUsage { used: Some(24_000), size: Some(200_000), kind: UsageKind::TurnFallback },
        false,
        false,
    );
    assert_eq!(u1, Some(ContextUsage { used: 24_000, size: Some(200_000) }));
    // A cancelled/empty turn reporting 0 fallback tokens must not wipe the 24k reading.
    let u2 = acp_state.apply_parsed_usage(
        ParsedUsage { used: Some(0), size: None, kind: UsageKind::TurnFallback },
        false,
        false,
    );
    assert_eq!(u2, None);
    // A size-only update must preserve `used` instead of resetting it to 0.
    let u3 = acp_state.apply_parsed_usage(
        ParsedUsage { used: None, size: Some(1_000_000), kind: UsageKind::Context },
        false,
        false,
    );
    assert_eq!(u3, Some(ContextUsage { used: 24_000, size: Some(1_000_000) }));

    // Rho RPC: caches context_window from session_start, uses it for percent-only usage_update,
    // and prefers exact token counts over rounded context_percent when both are present.
    let mut rho_state = RhoReadState::default();
    let start_usage = extract_rho_usage(&json!({"type": "session_start", "context_window": 200000}), &mut rho_state, true);
    assert_eq!(start_usage, Some(ContextUsage { used: 0, size: Some(200_000) }));
    let pct_only = extract_rho_usage(&json!({"type": "usage_update", "context_percent": 31.5}), &mut rho_state, false);
    assert_eq!(pct_only, Some(ContextUsage { used: 63_000, size: Some(200_000) }));
    let exact_beats_pct = extract_rho_usage(
        &json!({"type": "usage_update", "used": 64_123, "context_percent": 32.0}),
        &mut rho_state,
        false,
    );
    assert_eq!(exact_beats_pct, Some(ContextUsage { used: 64_123, size: Some(200_000) }));
}

#[test]
fn parses_elicitation_form_request() {
    let params = json!({
        "sessionId": "s1",
        "mode": "form",
        "message": "A few quick design questions:",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "cards": {
                    "type": "string",
                    "title": "Which tool calls should use the full-width card?",
                    "oneOf": [
                        { "const": "exec", "title": "(Recommended) Execution & subagent jobs" },
                        { "const": "all", "title": "Any tool call" }
                    ]
                },
                "features": {
                    "type": "array",
                    "title": "Which loaders do you want?",
                    "items": {
                        "anyOf": [
                            { "const": "bar", "title": "Sweeping top bar" },
                            { "const": "ring", "title": "Inline spinning ring" }
                        ]
                    }
                },
                "collapse": {
                    "type": "boolean",
                    "title": "Collapse when done?"
                }
            },
            "required": ["cards", "collapse"]
        }
    });
    let req = parse_elicitation_request(json!(12), Some(&params)).expect("parsed");
    assert_eq!(req.request_id, json!(12));
    assert_eq!(req.message, "A few quick design questions:");
    assert_eq!(req.fields.len(), 3);
    assert_eq!(req.fields[0].key, "cards");
    assert!(req.fields[0].required);
    assert_eq!(
        req.fields[0].kind,
        ElicitationFieldKind::SingleSelect(vec![
            ElicitationOption { value: "exec".into(), label: "(Recommended) Execution & subagent jobs".into(), description: None },
            ElicitationOption { value: "all".into(), label: "Any tool call".into(), description: None },
        ])
    );
    assert_eq!(req.fields[1].key, "features");
    assert!(!req.fields[1].required);
    assert!(matches!(req.fields[1].kind, ElicitationFieldKind::MultiSelect(ref v) if v.len() == 2));
    assert_eq!(req.fields[2].kind, ElicitationFieldKind::Boolean);

    // Untitled schema fields leave `label` empty so the UI can promote `message`/`description`.
    let untitled = json!({
        "sessionId": "s1",
        "mode": "form",
        "message": "Allow running the migration script?",
        "requestedSchema": {
            "type": "object",
            "properties": {
                "value": { "type": "boolean" }
            },
            "required": ["value"]
        }
    });
    let untitled_req = parse_elicitation_request(json!(14), Some(&untitled)).expect("parsed");
    assert_eq!(untitled_req.message, "Allow running the migration script?");
    assert_eq!(untitled_req.fields.len(), 1);
    assert_eq!(untitled_req.fields[0].key, "value");
    assert_eq!(untitled_req.fields[0].label, "");
    assert_eq!(untitled_req.fields[0].kind, ElicitationFieldKind::Boolean);

    // URL mode accepts valid http(s) URLs and rejects invalid/non-http schemes or unknown modes.
    let url_req = parse_elicitation_request(
        json!(13),
        Some(&json!({ "mode": "url", "message": "Authorize MCP server", "url": "https://auth.example.com/oauth" })),
    )
    .expect("url elicitation");
    assert_eq!(url_req.message, "Authorize MCP server");
    assert_eq!(url_req.url.as_deref(), Some("https://auth.example.com/oauth"));
    assert!(url_req.fields.is_empty());
    assert!(parse_elicitation_request(json!(15), Some(&json!({ "mode": "url", "url": "javascript:alert(1)" }))).is_err());
    assert!(parse_elicitation_request(json!(16), Some(&json!({ "mode": "url" }))).is_err());
    assert!(parse_elicitation_request(json!(17), Some(&json!({ "mode": "other" }))).is_err());
}

#[test]
fn roundtrips_elicitation_form_over_stdio() {
    let dir = std::env::temp_dir().join(format!("rivet-acp-elicit-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let script = dir.join("mock-elicit-acp.sh");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*'"elicitation"'*'"form"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-acp"}}}'
  ;;
*'"method":"session/new"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_e1"}}'
  ;;
*'"method":"session/prompt"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":55,"method":"elicitation/create","params":{"sessionId":"sess_e1","mode":"form","message":"Pick style","requestedSchema":{"type":"object","properties":{"style":{"type":"string","title":"Loader style?","oneOf":[{"const":"bar","title":"Top bar"},{"const":"ring","title":"Spinner"}]}},"required":["style"]}}}'
  ;;
*'"id":55'*'"action":"accept"'*'"style":"bar"'*)
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_e1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Using top bar."}}}}'
  printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
  exit 0
  ;;
  esac
done
"#;
    std::fs::write(&script, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }

    let (client, mut rx) = AcpClient::spawn(
        dir.to_str().unwrap(),
        script.to_str().unwrap(),
        &[],
        Vec::new(),
        None,
    )
    .expect("spawn mock elicitation ACP");

    let next = |rx: &mut EventReceiver| {
        let start = std::time::Instant::now();
        loop {
            if let Ok(ev) = rx.try_recv() {
                return ev;
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(3), "timed out waiting for ACP event");
            thread::sleep(std::time::Duration::from_millis(10));
        }
    };

    assert!(matches!(next(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "sess_e1"));
    client.send_prompt_blocks(&[PromptBlock::Text("build card".into())]).unwrap();

    let AcpEvent::ElicitationRequest(req) = next(&mut rx) else {
        panic!("expected elicitation request");
    };
    assert_eq!(req.request_id, json!(55));
    assert_eq!(req.fields.len(), 1);
    client.respond_elicitation(req.request_id, "accept", Some(json!({ "style": "bar" })));

    assert_eq!(next(&mut rx), AcpEvent::TextChunk("Using top bar.".into()));
    assert!(matches!(next(&mut rx), AcpEvent::TurnDone { stop_reason: Some(r), error: None } if r == "end_turn"));

    client.close();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn merges_rpc_alias_args_with_detected_default() {
    let rpc_default = vec!["--mode".to_owned(), "rpc".to_owned()];
    assert_eq!(
        merge_alias_args_with_default(&rpc_default, &["--smol".into()], &["acp".into()]),
        vec!["--mode", "rpc", "--smol"]
    );
    assert_eq!(
        merge_alias_args_with_default(&rpc_default, &["--mode".into(), "rpc".into(), "--smol".into()], &["acp".into()]),
        vec!["--mode", "rpc", "--smol"]
    );
    assert_eq!(
        merge_alias_args_with_default(&rpc_default, &["acp".into(), "--sandbox".into()], &["acp".into()]),
        vec!["acp", "--sandbox"]
    );
}

#[test]
fn roundtrips_rho_rpc_session_prompt_tools_permission_and_resume_over_stdio() {
    let dir = std::env::temp_dir().join(format!("rivet-rho-rpc-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let script = dir.join("mock-rpc-agent");
    let body = r#"#!/bin/sh
# Must be invoked with --mode rpc
if [ "$1" != "--mode" ] || [ "$2" != "rpc" ]; then
  echo "expected --mode rpc, got: $*" >&2
  exit 2
fi
printf '%s\n' '{"type":"session_start","session_id":"rho_s1","model":"claude-sonnet-4","provider":"anthropic"}'
while IFS= read -r line; do
  case "$line" in
*'"type":"resume_session"'*'"session_id":"rho_saved"'*)
  printf '%s\n' '{"id":"resume-1","type":"response","command":"resume_session","success":true,"data":{"session_id":"rho_saved","model":"claude-opus-4","context_percent":12.5,"context_window":200000,"messages":[{"role":"user","content":"old q"},{"role":"assistant","content":"old a"}]}}'
  ;;
*'"type":"prompt"'*'"message":"list files"'*)
  printf '%s\n' '{"id":"1","type":"response","command":"prompt","success":true}'
  printf '%s\n' '{"type":"status_changed","status":"busy"}'
  printf '%s\n' '{"type":"reasoning_chunk","content":"checking files"}'
  printf '%s\n' '{"type":"tool_call_start","call_id":"uuid-123","tool":"bash","arguments":{"command":"ls"}}'
  printf '%s\n' '{"type":"tool_approval_request","approval_id":"appr-1","tool":"bash","arguments":{"body":"Tool: bash\n\n\u001b[2mls\u001b[0m"},"description":"Tool: bash\n\n\u001b[2mls\u001b[0m"}'
  ;;
*'"type":"tool_response"'*'"approval_id":"appr-1"'*'"decision":"allow"'*)
  printf '%s\n' '{"type":"response","command":"tool_response","success":true}'
  printf '%s\n' '{"type":"tool_call_result","call_id":"bash","tool":"bash","output":"Cargo.toml","is_error":false,"duration_ms":12}'
  printf '%s\n' '{"type":"text_chunk","content":"Found Cargo.toml."}'
  printf '%s\n' '{"type":"status_changed","status":"idle"}'
  printf '%s\n' '{"type":"usage_update","context_percent":25.0,"context_window":200000}'
  ;;
*'"type":"prompt"'*'"message":"slow task"'*)
  printf '%s\n' '{"id":"2","type":"response","command":"prompt","success":true}'
  printf '%s\n' '{"type":"status_changed","status":"busy"}'
  printf '%s\n' '{"type":"text_chunk","content":"working..."}'
  ;;
*'"type":"abort"'*)
  printf '%s\n' '{"type":"status_changed","status":"idle"}'
  printf '%s\n' '{"type":"response","command":"abort","success":true}'
  exit 0
  ;;
  esac
done
"#;
    std::fs::write(&script, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }

    let next = |rx: &mut EventReceiver| {
        let start = std::time::Instant::now();
        loop {
            if let Ok(ev) = rx.try_recv() {
                return ev;
            }
            assert!(start.elapsed() < std::time::Duration::from_secs(3), "timed out waiting for rho RPC event");
            thread::sleep(std::time::Duration::from_millis(10));
        }
    };

    // 1. Fresh session: Ready -> prompt -> thought -> tool start -> approval -> tool result (matched by tool name) -> text -> TurnDone -> Usage -> cancel.
    let (client, mut rx) = AcpClient::spawn(
        dir.to_str().unwrap(),
        script.to_str().unwrap(),
        &["--mode".into(), "rpc".into()],
        Vec::new(),
        None,
    )
    .expect("spawn mock rho RPC");

    assert_eq!(
        next(&mut rx),
        AcpEvent::Ready {
            session_id: "rho_s1".into(),
            agent_name: None,
            model: Some("claude-sonnet-4".into()),
            models: None,
            modes: None,
        }
    );

    client
        .send_prompt_blocks(&[PromptBlock::Text("list files".into())])
        .expect("send rho prompt");

    assert_eq!(next(&mut rx), AcpEvent::ThoughtChunk("checking files".into()));
    let AcpEvent::ToolCall(tc) = next(&mut rx) else {
        panic!("expected tool call start");
    };
    assert_eq!(tc.id, "uuid-123");
    assert_eq!(tc.name.as_deref(), Some("bash"));
    assert_eq!(tc.status, ToolStatus::InProgress);

    let AcpEvent::PermissionRequest(perm) = next(&mut rx) else {
        panic!("expected permission request");
    };
    assert_eq!(perm.request_id, json!("appr-1"));
    assert_eq!(perm.detail.as_deref(), Some("Tool: bash\n\nls"));
    client.respond_permission(perm.request_id, Some("allow"));

    let AcpEvent::ToolCallUpdate(patch) = next(&mut rx) else {
        panic!("expected tool call update matched to uuid-123");
    };
    assert_eq!(patch.id, "uuid-123");
    assert_eq!(patch.status, Some(ToolStatus::Completed));
    assert_eq!(patch.output.as_deref(), Some("Cargo.toml"));

    assert_eq!(next(&mut rx), AcpEvent::TextChunk("Found Cargo.toml.".into()));
    assert_eq!(
        next(&mut rx),
        AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None }
    );
    assert_eq!(
        next(&mut rx),
        AcpEvent::Usage(ContextUsage { used: 50_000, size: Some(200_000) })
    );

    // Cancel flow.
    client
        .send_prompt_blocks(&[PromptBlock::Text("slow task".into())])
        .expect("send second prompt");
    assert_eq!(next(&mut rx), AcpEvent::TextChunk("working...".into()));
    client.cancel();
    assert_eq!(
        next(&mut rx),
        AcpEvent::TurnDone { stop_reason: Some("cancelled".into()), error: None }
    );
    client.close();

    // 2. Resume session replays messages and usage before emitting Ready.
    let (client2, mut rx2) = AcpClient::spawn(
        dir.to_str().unwrap(),
        script.to_str().unwrap(),
        &["--mode".into(), "rpc".into()],
        Vec::new(),
        Some("rho_saved".into()),
    )
    .expect("spawn resumed mock rho RPC");

    assert_eq!(next(&mut rx2), AcpEvent::UserChunk("old q".into()));
    assert_eq!(next(&mut rx2), AcpEvent::TextChunk("old a".into()));
    assert_eq!(
        next(&mut rx2),
        AcpEvent::Usage(ContextUsage { used: 25_000, size: Some(200_000) })
    );
    assert_eq!(
        next(&mut rx2),
        AcpEvent::Ready {
            session_id: "rho_saved".into(),
            agent_name: None,
            model: Some("claude-opus-4".into()),
            models: None,
            modes: None,
        }
    );
    client2.close();

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn parses_cancelled_and_error_tool_statuses_and_marks_acp_cancel_stop_reason() {
    assert_eq!(ToolStatus::from_str("cancelled"), ToolStatus::Cancelled);
    assert_eq!(ToolStatus::from_str("canceled"), ToolStatus::Cancelled);
    assert_eq!(ToolStatus::from_str("aborted"), ToolStatus::Cancelled);
    assert_eq!(ToolStatus::from_str("stopped"), ToolStatus::Cancelled);
    assert_eq!(ToolStatus::from_str("error"), ToolStatus::Failed);
    assert_eq!(ToolStatus::Cancelled.label(), "cancelled");

    assert_eq!(
        parse_session_update(Some(&json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc_abort",
                "status": "cancelled"
            }
        }))),
        Some(AcpEvent::ToolCallUpdate(ToolCallPatch {
            id: "tc_abort".into(),
            title: None,
            name: None,
            kind: None,
            status: Some(ToolStatus::Cancelled),
            output: None,
            raw_input: None,
            diffs: None,
            locations: None,
        }))
    );

    let dir = std::env::temp_dir().join(format!("rivet-acp-cancel-test-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let script = dir.join("mock-acp-cancel.sh");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-acp"}}}'
  ;;
*'"method":"session/new"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_cancel"}}'
  ;;
*'"method":"session/prompt"'*)
  printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess_cancel","update":{"sessionUpdate":"tool_call","toolCallId":"tc_slow","title":"sleep 60","kind":"execute","status":"in_progress"}}}'
  ;;
*'"method":"session/cancel"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
  exit 0
  ;;
  esac
done
"#;
    std::fs::write(&script, body).expect("write mock cancel script");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).expect("chmod");
    }

    let (client, mut rx) = AcpClient::spawn(dir.to_str().unwrap(), script.to_str().unwrap(), &[], Vec::new(), None)
        .expect("spawn mock acp cancel");

    let next = |rx: &mut EventReceiver| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Ok(ev) = rx.try_recv() {
                return ev;
            }
            assert!(Instant::now() < deadline, "timed out waiting for AcpEvent");
            thread::sleep(Duration::from_millis(10));
        }
    };

    assert!(matches!(next(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "sess_cancel"));
    client
        .send_prompt_blocks(&[PromptBlock::Text("run slow".into())])
        .expect("send prompt");
    assert!(matches!(next(&mut rx), AcpEvent::ToolCall(tc) if tc.id == "tc_slow" && tc.status == ToolStatus::InProgress));
    client.cancel();
    assert_eq!(
        next(&mut rx),
        AcpEvent::TurnDone { stop_reason: Some("cancelled".into()), error: None }
    );
    client.close();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn detects_github_pr_urls() {
    assert!(contains_github_pr_url("https://github.com/acme/rivet/pull/42"));
    assert!(contains_github_pr_url("Created PR: https://github.com/acme/rivet/pull/42\n"));
    assert!(contains_github_pr_url("[PR #42](https://github.com/acme/rivet/pull/42)"));
    assert!(contains_github_pr_url(r#"{"html_url":"https://github.com/acme/rivet/pull/99"}"#));
    assert!(contains_github_pr_url("https://github.enterprise.local/org-1/repo.rs/pull/7/files"));
    assert!(contains_github_pr_url("See https://github.com/a/b/pull/12."));

    assert!(!contains_github_pr_url("https://github.com/acme/rivet/pull/new/feat-branch"));
    assert!(!contains_github_pr_url("https://github.com/acme/rivet/pulls"));
    assert!(!contains_github_pr_url("https://github.com/acme/rivet/issues/42"));
    assert!(!contains_github_pr_url("https://github.com/pull/42"));
    assert!(!contains_github_pr_url("/pull/42"));
    assert!(!contains_github_pr_url("https://github.com/acme/rivet/pull/42-foo"));
}

#[test]
fn detects_pr_mutating_shell_commands() {
    assert!(command_mutates_pr("gh pr create --fill"));
    assert!(command_mutates_pr("git push -u origin feat && gh pr create --title \"Fix; bug\" --body \"a && b\""));
    assert!(command_mutates_pr("/opt/homebrew/bin/gh -R acme/rivet pr create --draft"));
    assert!(command_mutates_pr("GH_TOKEN= gh --repo acme/rivet pr create"));
    assert!(command_mutates_pr("bash -c 'gh pr create --fill'"));
    assert!(command_mutates_pr("gh pr ready 42"));
    assert!(command_mutates_pr("gh pr merge 42 --squash"));
    assert!(command_mutates_pr("hub pull-request -m 'Hello'"));
    assert!(command_mutates_pr("gh api repos/acme/rivet/pulls -f title=hi -f head=feat -f base=main"));

    assert!(!command_mutates_pr("gh pr view --json url"));
    assert!(!command_mutates_pr("gh pr list"));
    assert!(!command_mutates_pr("gh pr checks"));
    assert!(!command_mutates_pr("gh api -X GET repos/acme/rivet/pulls"));
    assert!(!command_mutates_pr("gh api --method=GET repos/acme/rivet/pulls"));
    assert!(!command_mutates_pr("echo \"gh pr create\""));
    assert!(!command_mutates_pr("git commit -m \"support gh pr create\""));
    assert!(!command_mutates_pr("git push -u origin feat"));
}

#[test]
fn detects_pr_tool_names_and_completed_tool_calls() {
    assert!(is_pr_tool_name("create_pull_request"));
    assert!(is_pr_tool_name("mcp__github__create_pull_request"));
    assert!(is_pr_tool_name("github:createPullRequest"));
    assert!(is_pr_tool_name("open_pr"));
    assert!(is_pr_tool_name("merge_pull_request"));

    assert!(!is_pr_tool_name("get_pull_request"));
    assert!(!is_pr_tool_name("mcp__github__list_pull_requests"));
    assert!(!is_pr_tool_name("create_project"));
    assert!(!is_pr_tool_name("create_prompt"));
    assert!(!is_pr_tool_name("git_pull"));

    // Bash running gh pr create with or without URL in stdout.
    assert!(tool_indicates_pr_change(
        Some("bash"),
        Some("execute"),
        "Run command",
        Some(&json!({"command": "gh pr create --fill"})),
        "",
    ));
    assert!(tool_indicates_pr_change(
        Some("bash"),
        Some("execute"),
        "bash: gh pr create --draft",
        None,
        "",
    ));
    // Custom script / curl whose stdout prints a GitHub PR URL.
    assert!(tool_indicates_pr_change(
        Some("bash"),
        Some("execute"),
        "Create PR via script",
        Some(&json!({"command": "./scripts/open-pr.sh"})),
        "Opened https://github.com/acme/rivet/pull/101\n",
    ));
    // Subagent returning a created PR URL.
    assert!(tool_indicates_pr_change(
        Some("invoke_subagent"),
        Some("task"),
        "Open PR",
        None,
        "Done! Created https://github.com/acme/rivet/pull/102",
    ));
    // Read-only file/grep tools and read-only gh/MCP PR queries should not trigger.
    assert!(!tool_indicates_pr_change(
        Some("read_file"),
        Some("read"),
        "Read src/web.rs",
        None,
        "assert_eq!(label(\"https://github.com/o/r/pull/42/files\"), \"PR #42\");",
    ));
    assert!(!tool_indicates_pr_change(
        Some("grep"),
        Some("search"),
        "grep /pull/",
        None,
        "src/web.rs:707: https://github.com/o/r/pull/42/files",
    ));
    assert!(!tool_indicates_pr_change(
        Some("bash"),
        Some("execute"),
        "Check PR",
        Some(&json!({"command": "gh pr view --json url"})),
        r#"{"url":"https://github.com/acme/rivet/pull/42"}"#,
    ));
    assert!(!tool_indicates_pr_change(
        Some("mcp__github__get_pull_request"),
        Some("other"),
        "Get PR",
        None,
        r#"{"html_url":"https://github.com/acme/rivet/pull/42"}"#,
    ));
    // `git push` printing GitHub's "Create a pull request" /pull/new/ banner must not trigger.
    assert!(!tool_indicates_pr_change(
        Some("bash"),
        Some("execute"),
        "git push",
        Some(&json!({"command": "git push -u origin feat"})),
        "remote: Create a pull request for 'feat' on GitHub by visiting:\nremote:   https://github.com/acme/rivet/pull/new/feat\n",
    ));
}

fn next_steer_event(rx: &mut EventReceiver) -> AcpEvent {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match rx.try_recv() {
            Ok(ev) => return ev,
            Err(_) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            Err(e) => panic!("timed out waiting for ACP event: {e}"),
        }
    }
}

#[test]
fn acp_steering_detects_capability_and_handles_injected_and_prompt_required() {
    let script = r#"
        while IFS= read -r line; do
            case "$line" in
                *'"method":"initialize"'*)
                    printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"omp","version":"19.4.1"},"agentCapabilities":{"loadSession":true},"_meta":{"steering":{"supported":true}}}}'
                    ;;
                *'"method":"session/new"'*)
                    printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_steer"}}'
                    ;;
                *'"method":"_session/steering"'*'"text":"steer now"'*)
                    req_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                    case "$line" in
                        *'"idleBehavior":"promptRequired"'*)
                            printf '{"jsonrpc":"2.0","id":%s,"result":{"outcome":"injected","queue":"steering"}}\n' "$req_id"
                            ;;
                        *)
                            printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32602,"message":"missing idleBehavior"}}\n' "$req_id"
                            ;;
                    esac
                    ;;
                *'"method":"_session/steering"'*'"text":"late steer"'*)
                    req_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
                    printf '{"jsonrpc":"2.0","id":%s,"result":{"outcome":"promptRequired","queue":"steering"}}\n' "$req_id"
                    ;;
            esac
        done
    "#;

    let (client, mut rx) = AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), script.into()], Vec::new(), None)
        .expect("spawn mock steering ACP");
    assert!(matches!(next_steer_event(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "sess_steer"));
    assert!(client.supports_steering());

    client
        .steer_prompt_blocks(&[PromptBlock::Text("steer now".into())])
        .expect("send steer");
    assert_eq!(next_steer_event(&mut rx), AcpEvent::SteerCompleted { prompt_required: false, error: None });

    client
        .steer_prompt_blocks(&[PromptBlock::Text("late steer".into())])
        .expect("send late steer");
    assert_eq!(next_steer_event(&mut rx), AcpEvent::SteerCompleted { prompt_required: true, error: None });

    client.close();
}

#[test]
fn rho_rpc_supports_steering_and_signals_prompt_required_when_idle() {
    let dir = std::env::temp_dir().join(format!("rivet-rho-steer-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("rho");
    let body = r#"#!/bin/sh
printf '%s\n' '{"type":"session_start","session_id":"rho_steer_1","model":"m1"}'
while IFS= read -r line; do
  case "$line" in
*'"type":"prompt"'*)
  printf '%s\n' '{"type":"turn_start"}'
  printf '%s\n' '{"type":"status_changed","status":"busy"}'
  ;;
*'"type":"steer"'*'"message":"mid-turn"'*)
  printf '%s\n' '{"id":"2","type":"response","command":"steer","success":true}'
  printf '%s\n' '{"type":"turn_end","stop_reason":"end_turn"}'
  printf '%s\n' '{"type":"status_changed","status":"idle"}'
  ;;
*'"type":"steer"'*'"message":"when-idle"'*)
  printf '%s\n' '{"id":"3","type":"response","command":"steer","success":true}'
  ;;
  esac
done
"#;
    std::fs::write(&script, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let (client, mut rx) = AcpClient::spawn(
        dir.to_str().unwrap(),
        script.to_str().unwrap(),
        &["--mode".into(), "rpc".into()],
        Vec::new(),
        None,
    )
    .expect("spawn mock rho");
    assert!(matches!(next_steer_event(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "rho_steer_1"));
    assert!(client.supports_steering());

    client
        .send_prompt_blocks(&[PromptBlock::Text("start".into())])
        .expect("send prompt");
    client
        .steer_prompt_blocks(&[PromptBlock::Text("mid-turn".into())])
        .expect("send steer mid-turn");
    assert_eq!(next_steer_event(&mut rx), AcpEvent::SteerCompleted { prompt_required: false, error: None });
    assert_eq!(next_steer_event(&mut rx), AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None });

    client
        .steer_prompt_blocks(&[PromptBlock::Text("when-idle".into())])
        .expect("send steer when idle");
    assert_eq!(next_steer_event(&mut rx), AcpEvent::SteerCompleted { prompt_required: true, error: None });

    client.close();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn filters_mcp_servers_by_agent_capabilities_and_serializes_stdio_http_sse() {
    let script = r#"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"mcpCapabilities":{"http":true,"sse":false}}}}'
  ;;
*'"method":"session/new"'*)
  if printf '%s' "$line" | grep -q '"name":"context7"' \
    && printf '%s' "$line" | grep -q '"command":"npx"' \
    && printf '%s' "$line" | grep -q '"name":"API_KEY"' \
    && printf '%s' "$line" | grep -q '"name":"linear"' \
    && printf '%s' "$line" | grep -q '"type":"http"' \
    && ! printf '%s' "$line" | grep -q '"name":"legacy-sse"'; then
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_mcp_ok"}}'
  else
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"unexpected mcpServers payload"}}'
  fi
  ;;
  esac
done
"#;
    let servers = vec![
        McpServerConfig::Stdio {
            name: "context7".into(),
            command: "npx".into(),
            args: vec!["-y".into(), "@upstash/context7-mcp".into()],
            env: vec![("API_KEY".into(), "secret".into())],
        },
        McpServerConfig::Http {
            name: "linear".into(),
            url: "https://mcp.linear.app/mcp".into(),
            headers: vec![("Authorization".into(), "Bearer tok".into())],
        },
        McpServerConfig::Sse {
            name: "legacy-sse".into(),
            url: "https://example.com/sse".into(),
            headers: Vec::new(),
        },
    ];
    let (client, mut rx) =
        AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), script.into()], servers, None).unwrap();
    assert!(matches!(next_steer_event(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "sess_mcp_ok"));
    client.close();
}

#[test]
fn bridges_user_http_mcp_servers_to_stdio_when_agent_lacks_http_capability() {
    let script = r#"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"stdio-only","version":"0.1"},"agentCapabilities":{}}}'
  ;;
*'"method":"session/new"'*)
  if printf '%s' "$line" | grep -q '"name":"slack"' \
    && printf '%s' "$line" | grep -q '"--mcp-http-bridge"' \
    && ! printf '%s' "$line" | grep -q '"name":"rivet"' \
    && ! printf '%s' "$line" | grep -q '"type":"http"'; then
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_bridge_ok"}}'
  else
    printf '%s\n' '{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"unexpected bridged mcpServers payload"}}'
  fi
  ;;
  esac
done
"#;
    let servers = vec![
        McpServerConfig::Http {
            name: "rivet".into(),
            url: "http://127.0.0.1:41779/mcp?tab=1".into(),
            headers: Vec::new(),
        },
        McpServerConfig::Http {
            name: "slack".into(),
            url: "https://mcp.slack.com/mcp".into(),
            headers: vec![("Authorization".into(), "Bearer tok".into())],
        },
    ];
    let (client, mut rx) =
        AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), script.into()], servers, None).unwrap();
    assert!(matches!(next_steer_event(&mut rx), AcpEvent::Ready { session_id, .. } if session_id == "sess_bridge_ok"));
    client.close();
}

#[test]
fn parses_login_shell_env_output_and_filters_transient_vars() {
    let mut raw = Vec::new();
    raw.extend_from_slice(b"Last login: noisy zsh startup banner\n");
    raw.extend_from_slice(SHELL_ENV_SENTINEL);
    raw.extend_from_slice(b"GEMINI_API_KEY=gk_123\0");
    raw.extend_from_slice(b"RHO_MODEL=gemini/gemini-2.5-pro\0");
    raw.extend_from_slice(b"MULTILINE=line1\nline2=val\0");
    raw.extend_from_slice(b"PATH=/opt/homebrew/bin:/usr/bin\0");
    raw.extend_from_slice(b"PWD=/tmp\0");
    raw.extend_from_slice(b"SHLVL=2\0");
    raw.extend_from_slice(b"TERM_SESSION_ID=abc\0");
    raw.extend_from_slice(b"NO_EQUALS\0");
    raw.extend_from_slice(b"=EMPTY_KEY\0");

    let parsed = parse_shell_env_output(&raw);
    assert_eq!(parsed.get("GEMINI_API_KEY").map(String::as_str), Some("gk_123"));
    assert_eq!(parsed.get("RHO_MODEL").map(String::as_str), Some("gemini/gemini-2.5-pro"));
    assert_eq!(parsed.get("MULTILINE").map(String::as_str), Some("line1\nline2=val"));
    assert_eq!(parsed.get("PATH").map(String::as_str), Some("/opt/homebrew/bin:/usr/bin"));
    assert!(!parsed.contains_key("PWD"));
    assert!(!parsed.contains_key("SHLVL"));
    assert!(!parsed.contains_key("TERM_SESSION_ID"));

    assert!(parse_shell_env_output(b"no sentinel here").is_empty());
}

#[test]
fn extracts_models_and_switches_via_config_option_and_set_model_fallback() {
    // Grouped configOptions with empty currentValue (e.g. unconfigured rho acp).
    let grouped = json!({
        "configOptions": [{
            "id": "default_model",
            "category": "model",
            "currentValue": "",
            "options": [
                {
                    "group": "Gemini",
                    "options": [
                        { "value": "gemini/pro", "name": "Gemini Pro", "description": "Reasoning" },
                        { "value": "gemini/flash", "name": "Gemini Flash" }
                    ]
                }
            ]
        }]
    });
    let extracted = extract_models(&grouped).expect("extract grouped models");
    assert_eq!(extracted.config_id, "default_model");
    assert_eq!(extracted.current_id, "");
    assert_eq!(extracted.current_name(), None);
    assert_eq!(extracted.available.len(), 2);
    assert_eq!(extracted.available[0].description.as_deref(), Some("Reasoning"));

    // models.availableModels shape (non-configOptions ACP extension).
    let models_block = json!({
        "models": {
            "currentModelId": "claude-sonnet-4",
            "availableModels": [
                { "modelId": "claude-sonnet-4", "name": "Claude Sonnet 4" },
                { "modelId": "claude-opus-4", "name": "Claude Opus 4" }
            ]
        }
    });
    let extracted_legacy = extract_models(&models_block).expect("extract models block");
    assert_eq!(extracted_legacy.config_id, "");
    assert_eq!(extracted_legacy.current_name(), Some("Claude Sonnet 4"));
    assert_eq!(extracted_legacy.available.len(), 2);

    // End-to-end stdio switching: session/set_config_option updates Models + Model,
    // and -32601 on session/set_config_option falls back to session/set_model.
    let script = r#"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"rho"}}}'
  ;;
*'"method":"session/new"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_m","configOptions":[{"id":"model","category":"model","currentValue":"m1","options":[{"value":"m1","name":"Model One"},{"value":"m2","name":"Model Two"}]}]}}'
  ;;
*'"method":"session/set_config_option"'*'"configId":"model"'*'"value":"m2"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"configOptions":[{"id":"model","category":"model","currentValue":"m2","options":[{"value":"m1","name":"Model One"},{"value":"m2","name":"Model Two"}]}]}}'
  ;;
*'"method":"session/set_config_option"'*'"configId":"model"'*'"value":"m1"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":4,"error":{"code":-32601,"message":"not supported"}}'
  ;;
*'"method":"session/set_model"'*'"modelId":"m1"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":5,"result":{}}'
  ;;
  esac
done
"#;
    let (client, mut rx) = AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), script.into()], Vec::new(), None).unwrap();
    let AcpEvent::Ready { models: Some(models), model: Some(model), .. } = next_steer_event(&mut rx) else {
        panic!("expected Ready with models");
    };
    assert_eq!(model, "Model One");
    assert_eq!(models.config_id, "model");
    assert_eq!(models.available.len(), 2);

    client.set_model(Some("model"), "m2").unwrap();
    assert_eq!(next_steer_event(&mut rx), AcpEvent::Model("Model Two".into()));
    let AcpEvent::Models(updated) = next_steer_event(&mut rx) else {
        panic!("expected Models update");
    };
    assert_eq!(updated.current_id, "m2");

    // Fallback when set_config_option returns -32601 -> session/set_model.
    client.set_model(Some("model"), "m1").unwrap();
    assert_eq!(next_steer_event(&mut rx), AcpEvent::CurrentModel("m1".into()));

    client.close();
}

#[test]
fn streams_live_stderr_outage_notice_while_session_stays_alive() {
    let script = r#"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"omp"}}}'
  ;;
*'"method":"session/new"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_outage"}}'
  ;;
*'"method":"session/prompt"'*)
  printf '%s\n' 'HTTP 529 overloaded_error: Overloaded, retrying in 4s...' >&2
  printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
  ;;
  esac
done
"#;
    let (client, mut rx) = AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), script.into()], Vec::new(), None).unwrap();
    assert!(matches!(next_steer_event(&mut rx), AcpEvent::Ready { .. }));

    client
        .send_prompt("hello", None, &[PromptBlock::Text("hello".into())])
        .unwrap();
    let mut saw_outage = false;
    let mut saw_done = false;
    while !(saw_outage && saw_done) {
        match next_steer_event(&mut rx) {
            AcpEvent::OutageNotice(sig) => {
                assert_eq!(sig.kind, crate::outage::SessionOutageKind::Overloaded);
                assert!(sig.retrying);
                saw_outage = true;
            }
            AcpEvent::TurnDone { error: None, .. } => {
                saw_done = true;
            }
            _ => {}
        }
    }
    assert!(saw_outage, "expected live OutageNotice from stderr before exit");
    assert!(saw_done, "expected TurnDone to follow");

    let parsed = parse_session_update(Some(&json!({
        "update": {
            "sessionUpdate": "retry",
            "message": "503 Service Unavailable"
        }
    })));
    assert!(matches!(
        parsed,
        Some(AcpEvent::OutageNotice(sig)) if sig.kind == crate::outage::SessionOutageKind::ServiceUnavailable
    ));

    client.close();
}

#[test]
fn detects_claude_stream_json_command_flags_help_and_aliases() {
    let claude_help = "Options:\n  --input-format <format>  \"text\" or \"stream-json\"\n  --output-format <format> \"text\", \"json\", or \"stream-json\"\n";
    assert_eq!(detect_default_args_from_help(claude_help), claude_stream_json_default_args());
    assert!(is_claude_stream_json_invocation(&claude_stream_json_default_args()));

    let claude_probe = |bin: &str| match harness_key(bin).as_str() {
        "claude" => Some(claude_stream_json_default_args()),
        _ => None,
    };
    let bare = parse_command_inner(&["claude".into()], None, &BTreeMap::new(), claude_probe);
    assert_eq!(bare.program, "claude");
    assert_eq!(bare.args, claude_stream_json_default_args());
    assert_eq!(bare.label, "claude");
    assert_eq!(bare.display, "claude stream-json");

    let with_flags = parse_command_inner(
        &["claude".into(), "--model".into(), "opus".into()],
        None,
        &BTreeMap::new(),
        claude_probe,
    );
    let mut expected_args = claude_stream_json_default_args();
    expected_args.extend(["--model".into(), "opus".into()]);
    assert_eq!(with_flags.args, expected_args);
    assert_eq!(with_flags.display, "claude stream-json --model opus");

    // Explicit --input-format/--output-format flags are preserved verbatim.
    let explicit = parse_command_inner(
        &[
            "claude".into(),
            "--print".into(),
            "--input-format=stream-json".into(),
            "--output-format=stream-json".into(),
        ],
        None,
        &BTreeMap::new(),
        claude_probe,
    );
    assert!(is_claude_stream_json_invocation(&explicit.args));
    assert_eq!(explicit.args.len(), 3);

    // Shell alias like `alias c="claude --dangerously-skip-permissions"` merges cleanly.
    let merged = merge_alias_args_with_default(
        &claude_stream_json_default_args(),
        &["--dangerously-skip-permissions".into()],
        &["acp".into()],
    );
    let mut expected_alias = claude_stream_json_default_args();
    expected_alias.push("--dangerously-skip-permissions".into());
    assert_eq!(merged, expected_alias);

    // ACP wrappers named claude-code-acp are NOT treated as Claude CLI stream-json.
    let wrapper = parse_command_inner(
        &["claude-code-acp".into(), "--stdio".into()],
        None,
        &BTreeMap::new(),
        claude_probe,
    );
    assert!(!is_claude_stream_json_invocation(&wrapper.args));
    assert_eq!(wrapper.args, vec!["--stdio"]);
}

#[test]
fn roundtrips_claude_stream_json_init_tools_permissions_elicitation_and_resume() {
    let dir = std::env::temp_dir().join(format!("rivet-claude-stream-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("mock-claude");
    let body = r#"#!/bin/sh
args_joined="$*"
while IFS= read -r line; do
  case "$line" in
*'"subtype":"initialize"'*)
  req_id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"commands":[{"name":"compact","description":"Compact history","argumentHint":"[instructions]"}],"models":[{"value":"default","resolvedModel":"claude-opus-5-5","displayName":"Default (recommended)","description":"Opus 5.5"},{"value":"sonnet","resolvedModel":"claude-sonnet-5-5","displayName":"Sonnet 5.5"}],"current_permission_mode":"plan"}}}\n' "$req_id"
  ;;
*'"subtype":"set_permission_mode"'*'"mode":"auto"'*)
  req_id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"mode":"auto"}}}\n' "$req_id"
  ;;
*'"subtype":"set_model"'*'"model":"sonnet"'*)
  req_id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"model":"claude-sonnet-5-5"}}}\n' "$req_id"
  ;;
*'"type":"user"'*'"text":"edit and ask"'*)
  printf '%s\n' '{"type":"system","subtype":"init","session_id":"sess-claude-1","model":"claude-sonnet-5-5","permissionMode":"auto"}'
  printf '%s\n' '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"message_start","message":{"model":"claude-sonnet-5-5","usage":{"input_tokens":10,"cache_creation_input_tokens":100,"cache_read_input_tokens":400}}}}'
  printf '%s\n' '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"plan..."}}}'
  printf '%s\n' '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_start","content_block":{"type":"tool_use","id":"toolu_edit1","name":"Edit","input":{}}}}'
  printf '%s\n' '{"type":"assistant","parent_tool_use_id":null,"message":{"model":"claude-sonnet-5-5","content":[{"type":"thinking","thinking":"plan..."},{"type":"tool_use","id":"toolu_edit1","name":"Edit","input":{"file_path":"src/main.rs","old_string":"a","new_string":"b"}}]}}'
  printf '%s\n' '{"type":"control_request","request_id":"perm-1","request":{"subtype":"can_use_tool","tool_name":"Edit","display_name":"Edit","tool_use_id":"toolu_edit1","input":{"file_path":"src/main.rs","old_string":"a","new_string":"b"},"description":"Update main.rs","permission_suggestions":[{"type":"addRules","behavior":"allow"}]}}'
  ;;
*'"request_id":"perm-1"'*'"behavior":"allow"'*'"updatedPermissions"'*)
  printf '%s\n' '{"type":"user","parent_tool_use_id":null,"message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_edit1","content":"Edited src/main.rs","is_error":false}]}}'
  printf '%s\n' '{"type":"control_request","request_id":"ask-1","request":{"subtype":"can_use_tool","tool_name":"AskUserQuestion","input":{"questions":[{"question":"Which target?","header":"Target","multiSelect":false,"options":[{"label":"Debug","description":"Fast"},{"label":"Release","description":"Optimized"}]}]}}}'
  ;;
*'"request_id":"ask-1"'*'"behavior":"allow"'*'"Which target?":"Release"'*)
  printf '%s\n' '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"All "}}}'
  printf '%s\n' '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"done"}}}'
  printf '%s\n' '{"type":"assistant","parent_tool_use_id":null,"message":{"model":"claude-sonnet-5-5","content":[{"type":"text","text":"All done"}]}}'
  printf '{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"sess-claude-1","usage":{"iterations":[{"input_tokens":20,"cache_creation_input_tokens":0,"cache_read_input_tokens":600}]},"modelUsage":{"claude-sonnet-5-5":{"contextWindow":200000}}}\n'
  ;;
*'"type":"user"'*'"text":"cancel me"'*)
  printf '%s\n' '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"working..."}}}'
  ;;
*'"subtype":"interrupt"'*)
  req_id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$req_id"
  printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn","session_id":"sess-claude-1"}'
  ;;
  esac
done
"#;
    std::fs::write(&script, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let servers = vec![McpServerConfig::Stdio {
        name: "rivet".into(),
        command: "rivet-mcp".into(),
        args: vec!["--stdio".into()],
        env: Vec::new(),
    }];
    let (client, mut rx) = AcpClient::spawn(
        dir.to_str().unwrap(),
        script.to_str().unwrap(),
        &claude_stream_json_default_args(),
        servers,
        Some("sess-claude-1".into()),
    )
    .expect("spawn mock claude");

    let AcpEvent::AvailableCommands(cmds) = next_steer_event(&mut rx) else {
        panic!("expected AvailableCommands before Ready");
    };
    assert_eq!(cmds.len(), 1);
    assert_eq!(cmds[0].name, "compact");

    let AcpEvent::Ready { session_id, agent_name, model, models, modes } = next_steer_event(&mut rx) else {
        panic!("expected Ready");
    };
    assert_eq!(session_id, "sess-claude-1");
    assert_eq!(agent_name.as_deref(), Some("Claude Code"));
    assert_eq!(model.as_deref(), Some("claude-opus-5-5"));
    let models = models.expect("models");
    assert_eq!(models.current_id, "default");
    assert_eq!(models.available.len(), 2);
    let modes = modes.expect("modes");
    assert_eq!(modes.current_id, "plan");
    assert!(modes.available.iter().any(|m| m.id == "auto"));

    client.set_mode("auto").expect("set_mode");
    assert_eq!(next_steer_event(&mut rx), AcpEvent::CurrentMode("auto".into()));

    client.set_model(None, "sonnet").expect("set_model");
    assert_eq!(next_steer_event(&mut rx), AcpEvent::CurrentModel("sonnet".into()));

    client
        .send_prompt_blocks(&[
            PromptBlock::Text("edit and ask".into()),
            PromptBlock::Image { mime_type: "image/png".into(), data: "AAAA".into() },
        ])
        .expect("send prompt");

    let mut text = String::new();
    let mut thoughts = String::new();
    let mut saw_perm = false;
    let mut saw_elic = false;
    let mut saw_tool_done = false;
    let mut final_usage = None;
    loop {
        match next_steer_event(&mut rx) {
            AcpEvent::TextChunk(c) => text.push_str(&c),
            AcpEvent::ThoughtChunk(c) => thoughts.push_str(&c),
            AcpEvent::PermissionRequest(req) => {
                assert_eq!(req.name.as_deref(), Some("Edit"));
                assert_eq!(req.locations, vec!["src/main.rs"]);
                assert_eq!(req.diffs.len(), 1);
                assert_eq!(req.diffs[0].old_text.as_deref(), Some("a"));
                assert_eq!(req.diffs[0].new_text, "b");
                assert!(req.options.iter().any(|o| o.option_id == "always"));
                saw_perm = true;
                client.respond_permission(req.request_id, Some("always"));
            }
            AcpEvent::ElicitationRequest(req) => {
                assert_eq!(req.fields.len(), 1);
                assert_eq!(req.fields[0].label, "Which target?");
                saw_elic = true;
                client.respond_elicitation(
                    req.request_id,
                    "accept",
                    Some(json!({ req.fields[0].key.clone(): "Release" })),
                );
            }
            AcpEvent::ToolCallUpdate(patch) if patch.status == Some(ToolStatus::Completed) => {
                assert_eq!(patch.id, "toolu_edit1");
                assert_eq!(patch.output.as_deref(), Some("Edited src/main.rs"));
                saw_tool_done = true;
            }
            AcpEvent::Usage(u) => final_usage = Some(u),
            AcpEvent::TurnDone { stop_reason, error } => {
                assert_eq!(stop_reason.as_deref(), Some("end_turn"));
                assert_eq!(error, None);
                break;
            }
            _ => {}
        }
    }
    assert!(saw_perm);
    assert!(saw_elic);
    assert!(saw_tool_done);
    assert_eq!(thoughts, "plan...");
    assert_eq!(text, "All done");
    assert_eq!(final_usage, Some(ContextUsage { used: 620, size: Some(200_000) }));

    // Cancel interrupts active turn and marks stop_reason as cancelled.
    client.send_prompt_blocks(&[PromptBlock::Text("cancel me".into())]).unwrap();
    assert_eq!(next_steer_event(&mut rx), AcpEvent::TextChunk("working...".into()));
    client.cancel();
    assert_eq!(
        next_steer_event(&mut rx),
        AcpEvent::TurnDone { stop_reason: Some("cancelled".into()), error: None }
    );

    client.close();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn preserves_structured_tool_diffs_old_text_and_locations_plus_claude_multiedit() {
    let update = json!({
        "update": {
            "sessionUpdate": "tool_call",
            "toolCallId": "tc_diff",
            "name": "edit_file",
            "title": "Edit src/lib.rs",
            "kind": "edit",
            "status": "completed",
            "locations": [{ "path": "src/lib.rs", "line": 42 }],
            "content": [{
                "type": "diff",
                "path": "src/lib.rs",
                "oldText": "let x = 1;",
                "newText": "let x = 2;"
            }]
        }
    });
    match parse_session_update(Some(&update)) {
        Some(AcpEvent::ToolCall(tc)) => {
            assert_eq!(tc.locations, vec![ToolLocation { path: "src/lib.rs".into(), line: Some(42) }]);
            assert_eq!(
                tc.diffs,
                vec![ToolDiff {
                    path: Some("src/lib.rs".into()),
                    old_text: Some("let x = 1;".into()),
                    new_text: "let x = 2;".into(),
                }]
            );
        }
        other => panic!("expected ToolCall, got {other:?}"),
    }

    // Claude MultiEdit input extraction
    let multi = json!({
        "file_path": "/repo/src/main.rs",
        "edits": [
            { "old_string": "foo", "new_string": "bar" },
            { "old_string": "baz", "new_string": "qux" }
        ]
    });
    let (diffs, locs) = extract_input_diffs_and_locations("MultiEdit", Some(&multi));
    assert_eq!(locs, vec![ToolLocation { path: "/repo/src/main.rs".into(), line: None }]);
    assert_eq!(diffs.len(), 2);
    assert_eq!(diffs[0].old_text.as_deref(), Some("foo"));
    assert_eq!(diffs[1].new_text, "qux");
}

#[test]
fn parses_acp_plan_generic_config_options_and_activity_status() {
    let plan_update = json!({
        "update": {
            "sessionUpdate": "plan",
            "entries": [
                { "content": "Inspect code", "priority": "high", "status": "completed" },
                { "content": "Write patch", "status": "in_progress" }
            ]
        }
    });
    assert_eq!(
        parse_session_update(Some(&plan_update)),
        Some(AcpEvent::Plan(vec![
            PlanEntry { content: "Inspect code".into(), priority: Some("high".into()), status: "completed".into() },
            PlanEntry { content: "Write patch".into(), priority: None, status: "in_progress".into() },
        ]))
    );

    let cfg_update = json!({
        "update": {
            "sessionUpdate": "config_option_update",
            "configOptions": [
                {
                    "id": "thought_level",
                    "name": "Reasoning",
                    "category": "thought_level",
                    "currentValue": "high",
                    "options": [
                        { "value": "low", "name": "Low" },
                        { "value": "high", "name": "High" }
                    ]
                }
            ]
        }
    });
    let evs = parse_session_updates(Some(&cfg_update));
    assert!(evs.iter().any(|e| matches!(
        e,
        AcpEvent::ConfigOptions(opts) if opts.len() == 1 && opts[0].id == "thought_level" && opts[0].current_name() == "High"
    )));

    let status_update = json!({
        "update": {
            "sessionUpdate": "status_update",
            "status": "Indexing workspace…"
        }
    });
    assert_eq!(
        parse_session_update(Some(&status_update)),
        Some(AcpEvent::ActivityStatus(Some("Indexing workspace…".into())))
    );
}

#[test]
fn supports_session_fork_live_list_sessions_and_resource_prompt_blocks() {
    let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-fork"},"agentCapabilities":{"loadSession":true,"promptCapabilities":{"image":true,"embeddedContext":true},"sessionCapabilities":{"list":{},"fork":{},"resume":{}}}}}' ;;
    *'"method":"session/fork"'*'"sessionId":"orig_1"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"forked_2"}}' ;;
    *'"method":"session/list"'*'"cursor":"c1"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"sessions":[{"sessionId":"s2","title":"Page 2","updatedAt":"2026-12-03T17:29:36.462Z"}]}}' ;;
    *'"method":"session/prompt"'*'"type":"resource_link"'*'"type":"resource"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"got resources"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","id":4,"result":{"stopReason":"end_turn"}}' ;;
  esac
done
"#;
    let (client, mut rx) = AcpClient::spawn_with_mode(
        "/tmp",
        "/bin/sh",
        &["-c".into(), script.into()],
        Vec::new(),
        SessionStartMode::Fork("orig_1".into()),
    )
    .expect("spawn fork");
    match next_steer_event(&mut rx) {
        AcpEvent::Ready { session_id, .. } => assert_eq!(session_id, "forked_2"),
        other => panic!("expected Ready with forked_2, got {other:?}"),
    }
    let caps = client.capabilities();
    assert!(caps.fork_session && caps.resume_session && caps.list_sessions && caps.embedded_context);

    // Live session/list with cursor without spawning a second subprocess!
    let page = client.list_sessions("/tmp", Some("c1")).expect("live list_sessions");
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(page.sessions[0].session_id, "s2");
    assert_eq!(page.next_cursor, None);

    // Send ResourceLink + Resource blocks natively.
    client
        .send_prompt(
            "check",
            None,
            &[
                PromptBlock::Text("check".into()),
                PromptBlock::ResourceLink {
                    uri: "file:///tmp/a.rs".into(),
                    name: "a.rs".into(),
                    title: None,
                    description: None,
                    mime_type: Some("text/x-rust".into()),
                },
                PromptBlock::Resource {
                    uri: "rivet://diff".into(),
                    mime_type: Some("text/x-diff".into()),
                    text: Some("+let x = 1;".into()),
                    blob: None,
                },
            ],
        )
        .expect("send resource prompt");
    assert_eq!(next_steer_event(&mut rx), AcpEvent::TextChunk("got resources".into()));
    assert_eq!(
        next_steer_event(&mut rx),
        AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None }
    );
    client.close();
}

#[test]
fn handles_headless_fs_and_terminal_capabilities_without_deadlocking_read_loop() {
    let dir = std::env::temp_dir().join(format!(
        "rivet_acp_host_caps_{}_{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let cwd = dir.to_string_lossy().into_owned();

    let py = r#"
import json, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def recv():
    line = sys.stdin.readline()
    if not line:
        sys.exit(0)
    return json.loads(line)

def recv_by_id(expected):
    pending = {}
    while True:
        msg = recv()
        if "id" in msg and msg["id"] == expected:
            return msg
        pending[msg.get("id")] = msg

# 1. Initialize & check advertised fs + terminal capabilities
init = recv()
caps = init["params"]["clientCapabilities"]
assert caps["fs"]["readTextFile"] is True, caps
assert caps["fs"]["writeTextFile"] is True, caps
assert caps["terminal"] is True, caps
send({"jsonrpc": "2.0", "id": init["id"], "result": {"protocolVersion": 1, "agentCapabilities": {}}})

# 2. session/new
snew = recv()
send({"jsonrpc": "2.0", "id": snew["id"], "result": {"sessionId": "sess_caps"}})

# 3. Wait for prompt
prompt = recv()
assert prompt["method"] == "session/prompt"

# 4. fs/write_text_file + fs/read_text_file (with line & limit)
send({"jsonrpc": "2.0", "id": 100, "method": "fs/write_text_file", "params": {"path": "sub/hello.txt", "content": "L1\nL2\nL3\nL4\n"}})
wresp = recv()
assert wresp["id"] == 100 and "result" in wresp, wresp

send({"jsonrpc": "2.0", "id": 101, "method": "fs/read_text_file", "params": {"path": "sub/hello.txt", "line": 2, "limit": 2}})
rresp = recv()
assert rresp["id"] == 101 and rresp["result"]["content"] == "L2\nL3\n", rresp

# 5. terminal/create + concurrent terminal/wait_for_exit AND terminal/output (proves read_loop doesn't block!)
send({"jsonrpc": "2.0", "id": 200, "method": "terminal/create", "params": {
    "command": "/bin/sh",
    "args": ["-c", "echo first; sleep 0.25; echo second"],
}})
cresp = recv()
tid1 = cresp["result"]["terminalId"]

# Send wait_for_exit first, then immediately send terminal/output + fs/read_text_file before wait_for_exit finishes!
send({"jsonrpc": "2.0", "id": 201, "method": "terminal/wait_for_exit", "params": {"terminalId": tid1}})
send({"jsonrpc": "2.0", "id": 202, "method": "terminal/output", "params": {"terminalId": tid1}})

got = {}
while 201 not in got or 202 not in got:
    m = recv()
    got[m["id"]] = m
assert got[201]["result"]["exitCode"] == 0, got[201]

send({"jsonrpc": "2.0", "id": 203, "method": "terminal/output", "params": {"terminalId": tid1}})
oresp = recv()
assert "first" in oresp["result"]["output"] and "second" in oresp["result"]["output"], oresp
assert oresp["result"]["exitStatus"]["exitCode"] == 0, oresp
assert oresp["result"]["truncated"] is False, oresp

send({"jsonrpc": "2.0", "id": 204, "method": "terminal/release", "params": {"terminalId": tid1}})
assert recv()["id"] == 204

# 6. Long-running terminal killed via terminal/kill while wait_for_exit is pending
send({"jsonrpc": "2.0", "id": 300, "method": "terminal/create", "params": {
    "command": "/bin/sh",
    "args": ["-c", "sleep 30"],
}})
tid2 = recv()["result"]["terminalId"]
send({"jsonrpc": "2.0", "id": 301, "method": "terminal/wait_for_exit", "params": {"terminalId": tid2}})
send({"jsonrpc": "2.0", "id": 302, "method": "terminal/kill", "params": {"terminalId": tid2}})
got2 = {}
while 301 not in got2 or 302 not in got2:
    m = recv()
    got2[m["id"]] = m
assert got2[301]["result"]["signal"] in ("SIGTERM", "SIGKILL"), got2[301]
send({"jsonrpc": "2.0", "id": 303, "method": "terminal/release", "params": {"terminalId": tid2}})
assert recv()["id"] == 303

send({"jsonrpc": "2.0", "method": "session/update", "params": {"update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "caps ok"}}}})
send({"jsonrpc": "2.0", "id": prompt["id"], "result": {"stopReason": "end_turn"}})
"#;

    let (client, mut rx) = AcpClient::spawn_with_mode(
        &cwd,
        "python3",
        &["-u".into(), "-c".into(), py.into()],
        Vec::new(),
        SessionStartMode::New,
    )
    .expect("spawn python mock acp");

    match next_steer_event(&mut rx) {
        AcpEvent::Ready { session_id, .. } => assert_eq!(session_id, "sess_caps"),
        other => panic!("expected Ready, got {other:?}"),
    }

    client
        .send_prompt("exercise host caps", None, &[PromptBlock::Text("exercise host caps".into())])
        .expect("send prompt");

    let mut saw_file_modified = None;
    let mut saw_text = String::new();
    loop {
        match next_steer_event(&mut rx) {
            AcpEvent::FileModified { path } => saw_file_modified = Some(path),
            AcpEvent::TextChunk(s) => saw_text.push_str(&s),
            AcpEvent::TurnDone { stop_reason, error } => {
                assert_eq!(stop_reason.as_deref(), Some("end_turn"));
                assert_eq!(error, None);
                break;
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }
    assert_eq!(saw_text, "caps ok");
    let expected_path = dir.join("sub/hello.txt");
    assert_eq!(saw_file_modified.as_deref(), Some(expected_path.to_string_lossy().as_ref()));
    assert_eq!(std::fs::read_to_string(&expected_path).unwrap(), "L1\nL2\nL3\nL4\n");

    client.close();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn claude_stream_json_supports_live_mcp_reconnect_and_reports_errors() {
    let dir = std::env::temp_dir().join(format!("rivet-claude-mcp-reconnect-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let script = dir.join("mock-claude");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
*'"subtype":"initialize"'*)
  req_id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"commands":[],"models":[],"current_permission_mode":"default"}}}\n' "$req_id"
  ;;
*'"subtype":"mcp_reconnect"'*'"serverName":"linear"'*)
  req_id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$req_id"
  ;;
*'"subtype":"mcp_reconnect"'*'"serverName":"broken"'*)
  req_id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  printf '{"type":"control_response","response":{"subtype":"error","request_id":"%s","error":"server unreachable"}}\n' "$req_id"
  ;;
  esac
done
"#;
    std::fs::write(&script, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let (client, mut rx) = AcpClient::spawn(
        dir.to_str().unwrap(),
        script.to_str().unwrap(),
        &claude_stream_json_default_args(),
        Vec::new(),
        Some("sess-mcp-rec".into()),
    )
    .expect("spawn mock claude");

    assert!(client.capabilities().mcp_reconnect);
    assert!(matches!(next_steer_event(&mut rx), AcpEvent::Ready { .. }));

    client.reconnect_mcp("linear").expect("linear reconnect succeeds");
    let err = client.reconnect_mcp("broken").expect_err("broken reconnect fails");
    assert_eq!(err, "server unreachable");

    client.close();
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn acp_harness_reports_no_live_mcp_reconnect_capability() {
    let script = r#"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-acp","version":"0.1"},"agentCapabilities":{}}}'
  ;;
*'"method":"session/new"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_no_mcp_rec"}}'
  ;;
  esac
done
"#;
    let (client, mut rx) = AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), script.into()], Vec::new(), None)
        .expect("spawn mock acp");
    assert!(matches!(next_steer_event(&mut rx), AcpEvent::Ready { .. }));
    assert!(!client.capabilities().mcp_reconnect);
    let err = client.reconnect_mcp("linear").expect_err("acp does not support live reconnect");
    assert!(err.contains("does not support live MCP reconnect"), "got: {err}");
    client.close();
}

#[test]
fn acp_session_update_parses_background_job_lifecycle() {
    let started = json!({
        "update": {
            "sessionUpdate": "task_started",
            "taskId": "bg_1",
            "toolCallId": "tc_1",
            "description": "Running cargo test",
            "taskType": "local_bash"
        }
    });
    assert_eq!(
        parse_session_update(Some(&started)),
        Some(AcpEvent::BackgroundJob(BackgroundJobUpdate {
            id: "bg_1".into(),
            tool_call_id: Some("tc_1".into()),
            label: Some("Running cargo test".into()),
            kind: Some("local_bash".into()),
            running: true,
        }))
    );

    let done = json!({
        "update": {
            "sessionUpdate": "task_notification",
            "taskId": "bg_1",
            "toolCallId": "tc_1",
            "status": "completed",
            "summary": "All 42 tests passed"
        }
    });
    assert_eq!(
        parse_session_update(Some(&done)),
        Some(AcpEvent::BackgroundJob(BackgroundJobUpdate {
            id: "bg_1".into(),
            tool_call_id: Some("tc_1".into()),
            label: Some("All 42 tests passed".into()),
            kind: None,
            running: false,
        }))
    );
}

#[test]
fn claude_stream_json_emits_background_job_events_for_tasks() {
    let dir = std::env::temp_dir().join(format!("rivet-claude-bg-jobs-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let script = dir.join("mock-claude");
    let body = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
*'"subtype":"initialize"'*)
  req_id=$(printf '%s\n' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  printf '{"type":"control_response","response":{"subtype":"success","request_id":"%s","response":{"commands":[],"models":[],"current_permission_mode":"default"}}}\n' "$req_id"
  printf '{"type":"system","subtype":"init","session_id":"sess-bg","model":"claude-sonnet-4-6"}\n'
  ;;
*'"type":"user"'*)
  printf '{"type":"system","subtype":"task_started","task_id":"bg_task_1","tool_use_id":"tu_1","description":"Run cargo test","task_type":"local_bash"}\n'
  printf '{"type":"system","subtype":"task_progress","task_id":"bg_task_1","tool_use_id":"tu_1","description":"Running unit tests"}\n'
  printf '{"type":"system","subtype":"task_notification","task_id":"bg_task_1","tool_use_id":"tu_1","status":"completed","summary":"42 passed"}\n'
  printf '{"type":"result","subtype":"success","is_error":false,"stop_reason":"end_turn"}\n'
  ;;
  esac
done
"#;
    std::fs::write(&script, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let (client, mut rx) = AcpClient::spawn(
        dir.to_str().unwrap(),
        script.to_str().unwrap(),
        &claude_stream_json_default_args(),
        Vec::new(),
        None,
    )
    .expect("spawn mock claude");

    assert!(matches!(next_steer_event(&mut rx), AcpEvent::Ready { .. }));
    client
        .send_prompt(
            "run tests in background",
            None,
            &[PromptBlock::Text("run tests in background".into())],
        )
        .unwrap();

    let mut bg_events = Vec::new();
    loop {
        match next_steer_event(&mut rx) {
            AcpEvent::BackgroundJob(ev) => bg_events.push(ev),
            AcpEvent::TurnDone { .. } => break,
            _ => {}
        }
    }
    assert_eq!(bg_events.len(), 3);
    assert_eq!(bg_events[0].id, "bg_task_1");
    assert!(bg_events[0].running);
    assert_eq!(bg_events[0].label.as_deref(), Some("Run cargo test"));
    assert_eq!(bg_events[1].label.as_deref(), Some("Running unit tests"));
    assert!(bg_events[1].running);
    assert!(!bg_events[2].running);

    client.close();
    let _ = std::fs::remove_dir_all(&dir);
}
