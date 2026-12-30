use super::*;

#[test]
fn linkifies_backtick_and_bare_workspace_files_and_skips_code_blocks() {
    let cwd = env!("CARGO_MANIFEST_DIR");
    let md = "Updated `src/agent_tab/mod.rs:42` and Cargo.toml, kept `not_a_file` inline.\n```rust\n// Cargo.toml inside fence\n```\n";
    let linked = linkify_files(md, cwd);
    assert!(linked.contains("[src/agent_tab/mod.rs:42](rivet-file://"), "got: {linked}");
    assert!(linked.contains("?line=42)"), "got: {linked}");
    assert!(linked.contains("[Cargo.toml](rivet-file://"), "got: {linked}");
    assert!(linked.contains("kept `not_a_file` inline"), "got: {linked}");
    assert!(linked.contains("// Cargo.toml inside fence"), "got: {linked}");
    assert!(!linked.contains("// [Cargo.toml]"), "got: {linked}");
}

#[test]
fn roundtrips_encoded_file_urls_with_spaces_and_line_col() {
    let p = PathBuf::from("/tmp/my folder/file (1).rs");
    let url = encode_file_url(&p, Some(12), Some(4));
    assert_eq!(decode_file_url(&url), Some((p, Some(12), Some(4))));
}

#[test]
fn parses_data_uri_and_removes_tags_cleanly() {
    assert_eq!(
        parse_data_uri("data:image/png;base64,iVBORw=="),
        Some(("image/png".into(), "iVBORw==".into()))
    );
    assert_eq!(parse_data_uri("https://example.com/a.png"), None);

    let mut d = "Look at [Image #1] please".to_owned();
    remove_tag_from_draft(&mut d, "[Image #1]");
    assert_eq!(d, "Look at please");

    let mut d2 = "hello".to_owned();
    insert_tag_at_end(&mut d2, "[Note: handoff]");
    assert_eq!(d2, "hello [Note: handoff] ");
    remove_tag_from_draft(&mut d2, "[Note: handoff]");
    assert_eq!(d2, "hello");
}

#[test]
fn builds_prompt_blocks_for_notes_and_images() {
    let note = Attachment {
        id: 1,
        tag: "[Note: design]".into(),
        kind: AttachmentKind::Note { name: "design".into(), content: "Design details here".into() },
    };
    let img = Attachment {
        id: 2,
        tag: "[Image #1]".into(),
        kind: AttachmentKind::Image {
            preview_url: "data:image/png;base64,AAAA".into(),
            mime_type: "image/png".into(),
            data: "AAAA".into(),
        },
    };
    let blocks = build_prompt_blocks("Review [Note: design] and [Image #1]", &[note.clone(), img]);
    assert_eq!(blocks.len(), 2);
    assert!(matches!(&blocks[0], PromptBlock::Text(t) if t.contains("Design details here")));
    assert!(matches!(&blocks[1], PromptBlock::Image { mime_type, data } if mime_type == "image/png" && data == "AAAA"));

    // Standalone note expands verbatim.
    let solo = build_prompt_blocks("[Note: design]", &[note]);
    assert_eq!(solo, vec![PromptBlock::Text("Design details here".into())]);
}

#[test]
fn slash_autocomplete_ranks_exact_then_prefix_then_contains_and_stops_at_space() {
    let cmds = vec![
        SlashCommand { name: "model".into(), description: "Show current model".into(), hint: None },
        SlashCommand { name: "modelpreset".into(), description: "Manage model presets".into(), hint: Some("[name]".into()) },
        SlashCommand { name: "switch".into(), description: "Switch model for session".into(), hint: Some("[model]".into()) },
    ];
    let m = slash_suggestions("/mo", 3, &cmds, false).unwrap();
    assert_eq!(m.from, 0);
    assert_eq!(m.items.iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), vec!["model", "modelpreset", "switch"]);
    assert_eq!(m.items[0].insert, "/model");
    assert_eq!(m.items[1].insert, "/modelpreset ");

    let exact = slash_suggestions("/model", 6, &cmds, false).unwrap();
    assert_eq!(exact.items[0].name, "model");

    // Once a space follows the command name, autocomplete closes.
    assert!(slash_suggestions("/model foo", 10, &cmds, false).is_none());
    assert!(slash_suggestions("hello /model", 12, &cmds, false).is_none());
}

#[test]
fn follow_tail_clears_on_scroll_up_and_resumes_at_bottom() {
    // Small upward nudge from the bottom immediately disengages auto-scroll.
    assert!(!next_follow_tail(true, 395.0, 400.0, 1000.0, 600.0));
    // Staying at the top keeps auto-scroll off.
    assert!(!next_follow_tail(false, 0.0, 0.0, 1000.0, 600.0));
    // Jumping away from the bottom (e.g. scrollbar click before prev_y updated) disengages.
    assert!(!next_follow_tail(true, 100.0, 0.0, 1000.0, 600.0));
    // Scrolling back down to within TAIL_SLOP of bottom re-engages.
    assert!(next_follow_tail(false, 385.0, 350.0, 1000.0, 600.0));
    // Rubber-band overscroll past bottom springing back to max_y preserves follow_tail.
    assert!(next_follow_tail(true, 410.0, 425.0, 1000.0, 600.0));
    assert!(next_follow_tail(true, 400.0, 410.0, 1000.0, 600.0));
    // Content shorter than viewport stays pinned.
    assert!(next_follow_tail(false, 0.0, 0.0, 400.0, 600.0));
}

#[test]
fn scroll_to_bottom_shows_only_when_scrollable_below() {
    // Unmeasured viewport or content never shows the button.
    assert!(!can_scroll_down(0.0, 0.0, 600.0));
    assert!(!can_scroll_down(0.0, 1000.0, 0.0));
    // Content that fits inside the viewport has nothing to scroll down to.
    assert!(!can_scroll_down(0.0, 400.0, 600.0));
    assert!(!can_scroll_down(0.0, 600.0, 600.0));
    // Sitting at or within sub-pixel threshold of the bottom hides the button.
    assert!(!can_scroll_down(400.0, 1000.0, 600.0));
    assert!(!can_scroll_down(397.0, 1000.0, 600.0));
    assert!(!can_scroll_down(410.0, 1000.0, 600.0));
    // Any meaningful scrollable space below shows the button.
    assert!(can_scroll_down(395.0, 1000.0, 600.0));
    assert!(can_scroll_down(0.0, 1000.0, 600.0));
}

#[test]
fn sticky_prompt_floats_only_after_scrolling_past_last_prompt() {
    // Short first prompt at top padding (y=16, h=38): does not float at scroll 0 or before reaching STICKY_TOP.
    assert!(!should_float_prompt(0.0, 16.0, 38.0));
    assert!(!should_float_prompt(7.5, 16.0, 38.0));
    // Latches seamlessly once scrolled to y - STICKY_TOP (8px) and stays floating beyond it.
    assert!(should_float_prompt(8.0, 16.0, 38.0));
    assert!(should_float_prompt(450.0, 16.0, 38.0));

    // Later prompt further down the thread (y=900, h=38): scrolling above it never floats it.
    assert!(!should_float_prompt(400.0, 900.0, 38.0));
    assert!(!should_float_prompt(891.5, 900.0, 38.0));
    assert!(should_float_prompt(892.0, 900.0, 38.0));
    assert!(should_float_prompt(1400.0, 900.0, 38.0));

    // Tall multi-line prompt (y=900, h=200): lets user read through the full prompt before floating.
    assert!(!should_float_prompt(950.0, 900.0, 200.0));
    assert!(!should_float_prompt(1027.0, 900.0, 200.0));
    assert!(should_float_prompt(1028.0, 900.0, 200.0));

    // Unmeasured prompt never floats.
    assert!(!should_float_prompt(500.0, 16.0, 0.0));
}

#[test]
fn resolve_sticky_prompt_tracks_active_turn_handoff_and_scroll_up() {
    // Three chronological prompts: P1 (y=20, h=40), P2 (y=900, h=40), P3 (y=1900, h=40).
    let prompts = [(1, 20.0, 40.0), (2, 900.0, 40.0), (3, 1900.0, 40.0)];

    // At top of thread: nothing floats.
    assert_eq!(resolve_sticky_prompt(0.0, &prompts, None), None);
    assert_eq!(resolve_sticky_prompt(11.5, &prompts, None), None);

    // Scrolling past P1 sticks P1 at STICKY_TOP.
    assert_eq!(
        resolve_sticky_prompt(12.0, &prompts, None),
        Some(ActiveStickyPrompt { key: 1, top: STICKY_TOP })
    );
    assert_eq!(
        resolve_sticky_prompt(500.0, &prompts, None),
        Some(ActiveStickyPrompt { key: 1, top: STICKY_TOP })
    );

    // Approaching P2 smoothly pushes P1 upward while maintaining STICKY_PUSH_GAP (8px) above P2.
    assert_eq!(
        resolve_sticky_prompt(844.0, &prompts, None),
        Some(ActiveStickyPrompt { key: 1, top: STICKY_TOP })
    );
    assert_eq!(
        resolve_sticky_prompt(860.0, &prompts, None),
        Some(ActiveStickyPrompt { key: 1, top: -8.0 })
    );

    // Reaching P2's trigger hands off cleanly to P2 at STICKY_TOP.
    assert_eq!(
        resolve_sticky_prompt(892.0, &prompts, None),
        Some(ActiveStickyPrompt { key: 2, top: STICKY_TOP })
    );
    assert_eq!(
        resolve_sticky_prompt(1400.0, &prompts, None),
        Some(ActiveStickyPrompt { key: 2, top: STICKY_TOP })
    );

    // Scrolling down into P3 sticks P3.
    assert_eq!(
        resolve_sticky_prompt(2400.0, &prompts, None),
        Some(ActiveStickyPrompt { key: 3, top: STICKY_TOP })
    );

    // Scrolling UP past the last prompt (P3) brings P2 back as sticky, then P1.
    assert_eq!(
        resolve_sticky_prompt(1850.0, &prompts, None),
        Some(ActiveStickyPrompt { key: 2, top: 2.0 })
    );
    assert_eq!(
        resolve_sticky_prompt(1400.0, &prompts, None),
        Some(ActiveStickyPrompt { key: 2, top: STICKY_TOP })
    );
    assert_eq!(
        resolve_sticky_prompt(400.0, &prompts, None),
        Some(ActiveStickyPrompt { key: 1, top: STICKY_TOP })
    );

    // Tall next prompt (h=200): P1 pushes completely offscreen and hides while user reads tall P2.
    let tall = [(1, 20.0, 40.0), (2, 900.0, 200.0)];
    assert_eq!(resolve_sticky_prompt(892.0, &tall, None), None);
    assert_eq!(resolve_sticky_prompt(950.0, &tall, None), None);
    assert_eq!(
        resolve_sticky_prompt(1028.0, &tall, None),
        Some(ActiveStickyPrompt { key: 2, top: STICKY_TOP })
    );

    // Newly submitted P4 near the bottom (y=2600) while scrolled at y=2050:
    // P4 stays inline (does not prematurely float); P3 stays sticky until scrolled past P4.
    let with_new = [(1, 20.0, 40.0), (2, 900.0, 40.0), (3, 1900.0, 40.0), (4, 2600.0, 40.0)];
    assert_eq!(
        resolve_sticky_prompt(2050.0, &with_new, None),
        Some(ActiveStickyPrompt { key: 3, top: STICKY_TOP })
    );
    assert_eq!(
        resolve_sticky_prompt(2592.0, &with_new, None),
        Some(ActiveStickyPrompt { key: 4, top: STICKY_TOP })
    );
}

#[test]
fn dot_wave_shader_compiles_with_expected_uniforms_and_active_states() {
    let compiled = Shader::compile(DOT_WAVE_WGSL).expect("dot-wave WGSL should compile and validate");
    assert!(!compiled.animated(), "dot-wave clock should be driven by animated phase uniform for cooldown");

    let names: Vec<&str> = compiled.uniforms().iter().map(|u| u.name.as_ref()).collect();
    assert_eq!(names, vec!["fg", "accent", "info", "intensity", "phase"]);

    let mut warnings = Vec::new();
    let values = vec![
        (Arc::from("fg"), nsh_core::shader::UniformValue::from(Hsla::from(rgb(0xd8ddf0)))),
        (Arc::from("accent"), nsh_core::shader::UniformValue::from(Hsla::from(rgb(0x5b61ee)))),
        (Arc::from("info"), nsh_core::shader::UniformValue::from(Hsla::from(rgb(0x6fa17b)))),
        (Arc::from("intensity"), nsh_core::shader::UniformValue::from(1.0_f32)),
        (Arc::from("phase"), nsh_core::shader::UniformValue::from(123.4_f32)),
    ];
    let _layer = nsh_core::shader::ShaderLayer::new(compiled, &values, &mut warnings);
    assert!(warnings.is_empty(), "unexpected uniform warnings: {warnings:?}");

    // Total load animation lasts exactly 3 seconds.
    assert!((WAVE_TOTAL_MS - 3000.0).abs() < 0.01);

    // Warm-up accelerates from 0 to WAVE_CRUISE_SPEED with C1 continuity.
    let (warm_delta, warm_easing) = wave_phase_segment(0.0, WAVE_CRUISE_SPEED, WAVE_WARMUP_MS);
    assert!((warm_delta - 0.5 * WAVE_CRUISE_SPEED * (WAVE_WARMUP_MS / 1000.0)).abs() < 0.01);
    assert!(matches!(warm_easing, Easing::Bezier(_, y1, _, y2) if y1.abs() < 0.001 && (y2 - 1.0 / 3.0).abs() < 0.001));

    // Cooldown decelerates from WAVE_CRUISE_SPEED to 0 with C1 continuity.
    let (cool_delta, cool_easing) = wave_phase_segment(WAVE_CRUISE_SPEED, 0.0, WAVE_COOLDOWN_MS);
    assert!((cool_delta - 0.5 * WAVE_CRUISE_SPEED * (WAVE_COOLDOWN_MS / 1000.0)).abs() < 0.01);
    assert!(matches!(cool_easing, Easing::Bezier(_, y1, _, y2) if (y1 - 2.0 / 3.0).abs() < 0.001 && (y2 - 1.0).abs() < 0.001));

    // Plays once on initial load, even if ACP already reached Idle right after start.
    let played = Cell::new(false);
    assert!(should_play_load_wave(AgentStatus::Starting, &played, 1000.0, 1020.0));
    assert!(!should_play_load_wave(AgentStatus::Starting, &played, 1000.0, 1050.0));

    let fast_ready = Cell::new(false);
    assert!(should_play_load_wave(AgentStatus::Idle, &fast_ready, 1000.0, 1100.0));
    assert!(!should_play_load_wave(AgentStatus::Idle, &fast_ready, 1000.0, 1150.0));

    // Does not play for stale background tabs or failed spawns.
    let stale = Cell::new(false);
    assert!(!should_play_load_wave(AgentStatus::Idle, &stale, 1000.0, 10_000.0));
    let exited = Cell::new(false);
    assert!(!should_play_load_wave(AgentStatus::Exited, &exited, 1000.0, 1010.0));
}

#[test]
fn resolves_friendly_agent_names_from_harness_and_acp_info() {
    assert_eq!(friendly_agent_name(None, "agy"), "Antigravity");
    assert_eq!(friendly_agent_name(Some("Antigravity ACP Server"), "agy"), "Antigravity");
    assert_eq!(friendly_agent_name(None, "omp"), "Oh My Pi");
    assert_eq!(friendly_agent_name(Some("omp"), "omp"), "Oh My Pi");
    assert_eq!(friendly_agent_name(Some("Claude Code"), "claude-code-acp"), "Claude");
    assert_eq!(friendly_agent_name(None, "opencode"), "OpenCode");
    assert_eq!(friendly_agent_name(Some("Custom Bot ACP Server"), "custom"), "Custom Bot");
    assert_eq!(friendly_agent_name(None, "myagent-acp"), "Myagent");

    assert_ne!(agent_chip_palette("Antigravity"), agent_chip_palette("Oh My Pi"));
    assert_ne!(agent_chip_palette("Oh My Pi"), agent_chip_palette("Claude"));
    assert_eq!(agent_chip_palette("Custom Bot"), agent_chip_palette("custom bot"));
}

fn make_perm(
    title: &str,
    name: Option<&str>,
    kind: Option<&str>,
    diffs: Vec<PermissionDiff>,
    raw_input: Option<serde_json::Value>,
) -> PermissionRequest {
    let detail = raw_input.as_ref().and_then(|v| serde_json::to_string_pretty(v).ok());
    PermissionRequest {
        request_id: serde_json::json!(1),
        tool_call_id: None,
        title: title.into(),
        name: name.map(str::to_owned),
        kind: kind.map(str::to_owned),
        locations: Vec::new(),
        diffs,
        raw_input,
        detail,
        options: vec![
            PermissionOption { option_id: "allow".into(), name: "Allow".into(), kind: "allow_once".into() },
            PermissionOption { option_id: "deny".into(), name: "Deny".into(), kind: "reject_once".into() },
        ],
    }
}

#[test]
fn describes_edit_file_permission_as_clean_diff_instead_of_raw_json() {
    let cwd = "/Users/crockettty/.p/rivet";
    let req = make_perm(
        "File src/agent_tab.rs",
        None,
        None,
        Vec::new(),
        Some(serde_json::json!({
            "Path": "/Users/crockettty/.p/rivet/src/agent_tab.rs",
            "Target": "fn foo() {\n    let x = 1;\n    println!(\"{x}\");\n}",
            "Replacement": "fn foo() {\n    let x = 2;\n    let y = 3;\n    println!(\"{x} {y}\");\n}"
        })),
    );
    let vm = describe_permission(&req, cwd);
    assert_eq!(vm.action_label, "Edit file");
    assert_eq!(vm.target.as_deref(), Some("src/agent_tab.rs"));
    assert_eq!(
        vm.badges,
        vec![
            PermissionBadge { label: "+3".into(), tone: PermissionBadgeTone::Added },
            PermissionBadge { label: "-2".into(), tone: PermissionBadgeTone::Removed },
        ]
    );
    let PermissionBody::Diff(rows) = vm.body else {
        panic!("expected Diff body, got {:?}", vm.body);
    };
    assert!(rows.contains(&DiffRow::Context("fn foo() {".into())));
    assert!(rows.contains(&DiffRow::Removed("    let x = 1;".into())));
    assert!(rows.contains(&DiffRow::Added("    let x = 2;".into())));
    assert!(rows.contains(&DiffRow::Added("    let y = 3;".into())));
}

#[test]
fn describes_run_command_permission_with_summary_and_sandbox_warning() {
    let cwd = "/Users/crockettty/.p/rivet";
    let req = make_perm(
        "run_command",
        Some("run_command"),
        Some("execute"),
        Vec::new(),
        Some(serde_json::json!({
            "CommandLine": "cargo test --lib",
            "toolSummary": "Unit test execution",
            "BypassSandbox": true,
            "WaitMsBeforeAsync": 5000
        })),
    );
    let vm = describe_permission(&req, cwd);
    assert_eq!(vm.action_label, "Run command");
    assert_eq!(vm.target.as_deref(), Some("Unit test execution"));
    assert_eq!(
        vm.badges,
        vec![PermissionBadge { label: "Outside sandbox".into(), tone: PermissionBadgeTone::Danger }]
    );
    assert_eq!(
        vm.body,
        PermissionBody::Command { command: "cargo test --lib".into(), cwd: None }
    );
}

#[test]
fn describes_write_read_and_generic_permissions_cleanly() {
    let cwd = "/repo";

    // Write / append file
    let write_req = make_perm(
        "File notes.md",
        Some("write_file"),
        Some("edit"),
        Vec::new(),
        Some(serde_json::json!({
            "Path": "/repo/notes.md",
            "Content": "line 1\nline 2\n",
            "Append": true
        })),
    );
    let write_vm = describe_permission(&write_req, cwd);
    assert_eq!(write_vm.action_label, "Append to file");
    assert_eq!(write_vm.target.as_deref(), Some("notes.md"));
    assert_eq!(
        write_vm.badges,
        vec![PermissionBadge { label: "2 lines".into(), tone: PermissionBadgeTone::Muted }]
    );
    assert_eq!(
        write_vm.body,
        PermissionBody::FilePreview {
            lines: vec!["line 1".into(), "line 2".into()],
            total_lines: 2,
            is_addition: true,
        }
    );

    // Read file has compact header and no noisy JSON body
    let read_req = make_perm(
        "File src/lib.rs",
        Some("read_file"),
        Some("read"),
        Vec::new(),
        Some(serde_json::json!({
            "Path": "/repo/src/lib.rs",
            "StartLine": 10,
            "EndLine": 50
        })),
    );
    let read_vm = describe_permission(&read_req, cwd);
    assert_eq!(read_vm.action_label, "Read file");
    assert_eq!(read_vm.target.as_deref(), Some("src/lib.rs"));
    assert_eq!(
        read_vm.badges,
        vec![PermissionBadge { label: "lines 10–50".into(), tone: PermissionBadgeTone::Muted }]
    );
    assert_eq!(read_vm.body, PermissionBody::None);

    // Generic MCP tool renders clean key-value fields
    let mcp_req = make_perm(
        "mcp__rivet__notes_save",
        Some("mcp__rivet__notes_save"),
        None,
        Vec::new(),
        Some(serde_json::json!({
            "noteName": "todo",
            "content": "first line\nsecond line"
        })),
    );
    let mcp_vm = describe_permission(&mcp_req, cwd);
    assert_eq!(mcp_vm.action_label, "MCP tool");
    assert_eq!(mcp_vm.target.as_deref(), Some("Rivet · Notes save"));
    assert_eq!(
        mcp_vm.body,
        PermissionBody::Fields(vec![
            ("Note name".into(), "todo".into()),
            ("Content".into(), "first line\nsecond line".into()),
        ])
    );
}

#[test]
fn parses_mcp_tool_names_across_delimiter_conventions() {
    let linear_single = parse_mcp_tool_name("mcp__linear_save_issue").expect("parsed");
    assert_eq!(linear_single.server.as_deref(), Some("Linear"));
    assert_eq!(linear_single.action, "Save issue");

    let linear_double = parse_mcp_tool_name("mcp__linear__save_issue").expect("parsed");
    assert_eq!(linear_double.server.as_deref(), Some("Linear"));
    assert_eq!(linear_double.action, "Save issue");

    let slack_dedup = parse_mcp_tool_name("mcp_slack_slack_read_channel").expect("parsed");
    assert_eq!(slack_dedup.server.as_deref(), Some("Slack"));
    assert_eq!(slack_dedup.action, "Read channel");

    let github = parse_mcp_tool_name("mcp__github__create_pull_request").expect("parsed");
    assert_eq!(github.server.as_deref(), Some("GitHub"));
    assert_eq!(github.action, "Create pull request");

    let gdrive = parse_mcp_tool_name("mcp:google-drive:upload_file").expect("parsed");
    assert_eq!(gdrive.server.as_deref(), Some("Google Drive"));
    assert_eq!(gdrive.action, "Upload file");

    let bare = parse_mcp_tool_name("mcp__list_issues").expect("parsed");
    assert_eq!(bare.server, None);
    assert_eq!(bare.action, "List issues");

    assert!(parse_mcp_tool_name("run_command").is_none());
}

#[test]
fn parses_mcp_question_with_relaxed_multiline_json_patch_into_clean_diff() {
    let message = concat!(
        "Allow tool: mcp__linear_save_issue\n",
        "Arguments:\n",
        "{\n",
        "  \"id\": \"MEM-1596\",\n",
        "  \"patch\": [\n",
        "    {\n",
        "      \"op\": \"replace\",\n",
        "      \"old_string\": \"\n",
        "      - [ ] `buf build` and `cargo check` succeed with generated Protobuf + ProtoJSON types for both packages.\n",
        "      - [ ] Contracts contain zero vendor-specific fields (no service IDs) and distinguish `INCONCLUSIVE`/`UNSPECIFIED` from `CLEAN`/`UNLOCKED`.\n",
        "      - [ ] All `Re-orient` checks still pass after the change.\n",
        "      \",\n",
        "      \"new_string\": \"\n",
        "      - [x] `buf build` and `cargo check` succeed with generated Protobuf + ProtoJSON types for both packages.\n",
        "      - [x] Contracts contain zero vendor-specific fields (no service IDs) and distinguish `INCONCLUSIVE`/`UNSPECIFIED` from `CLEAN`/`UNLOCKED`.\n",
        "      - [x] All `Re-orient` checks still pass after the change.\n",
        "      \"\n",
        "    }\n",
        "  ]\n",
        "}"
    );
    let req = crate::acp::ElicitationRequest {
        request_id: serde_json::json!(42),
        message: message.into(),
        fields: vec![crate::acp::ElicitationField {
            key: "allow".into(),
            label: "".into(),
            description: None,
            required: true,
            kind: ElicitationFieldKind::Boolean,
        }],
        url: None,
    };
    let prompt = QuestionPrompt::from_elicitation(req).expect("prompt");
    let (approval, suppress_first_prompt) =
        extract_question_tool_approval(&prompt, "/Users/crockettty/.p/rivet").expect("tool approval");

    assert!(suppress_first_prompt);
    assert_eq!(approval.icon, ToolIcon::Mcp);
    assert_eq!(approval.server_badge.as_deref(), Some("Linear"));
    assert_eq!(approval.action_title, "Save issue");
    assert_eq!(approval.target.as_deref(), Some("MEM-1596"));
    assert_eq!(
        approval.badges,
        vec![
            PermissionBadge { label: "+3".into(), tone: PermissionBadgeTone::Added },
            PermissionBadge { label: "-3".into(), tone: PermissionBadgeTone::Removed },
        ]
    );
    assert!(approval.meta_fields.is_empty());
    assert!(approval.detail_fields.is_empty());
    assert!(approval.fallback_text.is_none());
    assert_eq!(
        approval.diff_rows,
        vec![
            DiffRow::Removed(
                "- [ ] `buf build` and `cargo check` succeed with generated Protobuf + ProtoJSON types for both packages."
                    .into(),
            ),
            DiffRow::Removed(
                "- [ ] Contracts contain zero vendor-specific fields (no service IDs) and distinguish `INCONCLUSIVE`/`UNSPECIFIED` from `CLEAN`/`UNLOCKED`."
                    .into(),
            ),
            DiffRow::Removed("- [ ] All `Re-orient` checks still pass after the change.".into()),
            DiffRow::Added(
                "- [x] `buf build` and `cargo check` succeed with generated Protobuf + ProtoJSON types for both packages."
                    .into(),
            ),
            DiffRow::Added(
                "- [x] Contracts contain zero vendor-specific fields (no service IDs) and distinguish `INCONCLUSIVE`/`UNSPECIFIED` from `CLEAN`/`UNLOCKED`."
                    .into(),
            ),
            DiffRow::Added("- [x] All `Re-orient` checks still pass after the change.".into()),
        ]
    );
}

#[test]
fn parses_mcp_question_with_titled_field_metadata_and_fallback() {
    let req = crate::acp::ElicitationRequest {
        request_id: serde_json::json!(43),
        message: "Allow tool: mcp__slack_slack_send_message\nArguments:\n{\"channel\":\"#deployments\",\"thread_ts\":\"1733172000.000100\",\"toolSummary\":\"Post staging rollout notice\",\"text\":\"Rolling out v2.4.0 now.\\nWatch error rates.\"}"
            .into(),
        fields: vec![crate::acp::ElicitationField {
            key: "decision".into(),
            label: "Allow this tool call?".into(),
            description: None,
            required: true,
            kind: ElicitationFieldKind::Boolean,
        }],
        url: None,
    };
    let prompt = QuestionPrompt::from_elicitation(req).expect("prompt");
    let (approval, suppress_first_prompt) =
        extract_question_tool_approval(&prompt, "/repo").expect("tool approval");

    assert!(!suppress_first_prompt);
    assert_eq!(approval.server_badge.as_deref(), Some("Slack"));
    assert_eq!(approval.action_title, "Send message");
    assert_eq!(approval.target.as_deref(), Some("#deployments"));
    assert_eq!(approval.subtitle.as_deref(), Some("Post staging rollout notice"));
    assert_eq!(approval.meta_fields, vec![("Thread ts".into(), "1733172000.000100".into())]);
    assert_eq!(
        approval.detail_fields,
        vec![("Text".into(), "Rolling out v2.4.0 now.\nWatch error rates.".into())]
    );

    // Truncated / non-JSON arguments still render a clean MCP header with fallback preview.
    let truncated = parse_tool_approval_prompt(
        "Allow tool: mcp__linear_save_issue\nArguments:\n{\"id\":\"MEM-1596\",\"body\":\"unterminated...",
        "/repo",
    )
    .expect("fallback approval");
    assert_eq!(truncated.server_badge.as_deref(), Some("Linear"));
    assert_eq!(truncated.action_title, "Save issue");
    assert!(truncated.fallback_text.as_deref().is_some_and(|s| s.contains("MEM-1596")));

    // Regular prose questions are untouched.
    let ordinary = crate::acp::ElicitationRequest {
        request_id: serde_json::json!(44),
        message: "Allow running the migration script?".into(),
        fields: vec![crate::acp::ElicitationField {
            key: "value".into(),
            label: "".into(),
            description: None,
            required: true,
            kind: ElicitationFieldKind::Boolean,
        }],
        url: None,
    };
    let ordinary_prompt = QuestionPrompt::from_elicitation(ordinary).expect("prompt");
    assert!(extract_question_tool_approval(&ordinary_prompt, "/repo").is_none());
}

#[test]
fn describes_mcp_permission_with_patch_and_query_without_mislabeling() {
    let cwd = "/repo";

    // MCP patch permission keeps MCP identity, shows diff + extra metadata fields.
    let patch_req = make_perm(
        "mcp__linear_save_issue",
        Some("mcp__linear_save_issue"),
        None,
        Vec::new(),
        Some(serde_json::json!({
            "id": "MEM-1596",
            "state": "In Progress",
            "patch": [
                {
                    "op": "replace",
                    "old_string": "- [ ] check builds",
                    "new_string": "- [x] check builds"
                }
            ]
        })),
    );
    let patch_vm = describe_permission(&patch_req, cwd);
    assert_eq!(patch_vm.icon, ToolIcon::Mcp);
    assert_eq!(patch_vm.action_label, "MCP tool");
    assert_eq!(patch_vm.target.as_deref(), Some("Linear · Save issue · MEM-1596"));
    assert_eq!(
        patch_vm.badges,
        vec![
            PermissionBadge { label: "+1".into(), tone: PermissionBadgeTone::Added },
            PermissionBadge { label: "-1".into(), tone: PermissionBadgeTone::Removed },
        ]
    );
    assert_eq!(
        patch_vm.body,
        PermissionBody::DiffWithFields {
            fields: vec![("State".into(), "In Progress".into())],
            rows: vec![
                DiffRow::Removed("- [ ] check builds".into()),
                DiffRow::Added("- [x] check builds".into()),
            ],
        }
    );

    // MCP search tool with `query` is NOT mislabeled as Web search.
    let query_req = make_perm(
        "mcp__linear_list_issues",
        Some("mcp__linear_list_issues"),
        None,
        Vec::new(),
        Some(serde_json::json!({
            "query": "protobuf",
            "team": "MEM"
        })),
    );
    let query_vm = describe_permission(&query_req, cwd);
    assert_eq!(query_vm.icon, ToolIcon::Mcp);
    assert_eq!(query_vm.action_label, "MCP tool");
    assert_eq!(query_vm.target.as_deref(), Some("Linear · List issues"));

    // Text-embedded `"Allow tool: ..."` permission request without `raw_input` also parses cleanly.
    let text_req = PermissionRequest {
        request_id: serde_json::json!(99),
        tool_call_id: None,
        title: "Permission requested".into(),
        name: None,
        kind: None,
        locations: Vec::new(),
        diffs: Vec::new(),
        raw_input: None,
        detail: Some(
            "Allow tool: mcp__linear_save_issue\nArguments:\n{\"id\":\"MEM-1596\",\"patch\":[{\"op\":\"replace\",\"old_string\":\"a\",\"new_string\":\"b\"}]}"
                .into(),
        ),
        options: Vec::new(),
    };
    let text_vm = describe_permission(&text_req, cwd);
    assert_eq!(text_vm.icon, ToolIcon::Mcp);
    assert_eq!(text_vm.action_label, "MCP tool");
    assert_eq!(text_vm.target.as_deref(), Some("Linear · Save issue · MEM-1596"));
    assert_eq!(
        text_vm.body,
        PermissionBody::Diff(vec![DiffRow::Removed("a".into()), DiffRow::Added("b".into())])
    );
}

#[test]
fn unified_diff_collapses_distant_unchanged_lines() {
    let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk\n";
    let new = "a\nB\nc\nd\ne\nf\ng\nh\ni\nJ\nk\n";
    let (rows, added, removed) = build_unified_diff(old, new);
    assert_eq!(added, 2);
    assert_eq!(removed, 2);
    assert!(rows.contains(&DiffRow::Separator("···".into())));
    assert!(!rows.contains(&DiffRow::Context("f".into())));
}

#[test]
fn thought_streaming_slices_utf8_and_word_boundaries_progressively() {
    assert_eq!(next_thought_chunk_bytes(""), 0);
    assert_eq!(next_thought_chunk_bytes("short"), 5);

    // Prose snaps cleanly to nearby whitespace and reconstructs identically.
    let prose = "Checking `src/agent_tab.rs` — let's inspect the thinking card and tool tiles…\nNext line here.";
    let mut remaining = prose;
    let mut rebuilt = String::new();
    let mut ticks = 0;
    while !remaining.is_empty() {
        let n = next_thought_chunk_bytes(remaining);
        assert!(n > 0 && n <= remaining.len());
        assert!(remaining.is_char_boundary(n));
        rebuilt.push_str(&remaining[..n]);
        remaining = &remaining[n..];
        ticks += 1;
    }
    assert_eq!(rebuilt, prose);
    assert!(ticks >= 5, "expected multi-tick streaming, got {ticks} ticks");

    // Long unspaced strings still advance cleanly without hanging.
    let long_token = "a".repeat(200);
    let first = next_thought_chunk_bytes(&long_token);
    assert!(first >= THOUGHT_MIN_CHARS_PER_TICK && first < long_token.len());

    // Large bursts adaptively catch up faster than the base rate.
    let burst = "word ".repeat(300);
    let burst_first = next_thought_chunk_bytes(&burst);
    assert!(burst_first > THOUGHT_MIN_CHARS_PER_TICK * 2);
}

#[test]
fn tool_stagger_spaces_simultaneous_and_rapid_tools_one_at_a_time() {
    // First tool ever enters immediately.
    assert_eq!(tool_stagger_wait_ms(1000.0, 0.0), None);
    // Simultaneous tool landing at the same timestamp waits full stagger interval.
    assert_eq!(tool_stagger_wait_ms(1000.0, 1000.0), Some(TOOL_STAGGER_MS as u64));
    // Tool landing 35 ms later waits the remaining 75 ms.
    assert_eq!(tool_stagger_wait_ms(1035.0, 1000.0), Some(75));
    // Sub-millisecond early timer wakeup still waits 1 ms instead of 0.
    assert_eq!(tool_stagger_wait_ms(1000.0 + TOOL_STAGGER_MS - 0.3, 1000.0), Some(1));
    // Once the interval has elapsed, the next tool enters immediately.
    assert_eq!(tool_stagger_wait_ms(1000.0 + TOOL_STAGGER_MS, 1000.0), None);
}

#[test]
fn tool_tile_entrance_animation_runs_only_for_fresh_live_tiles() {
    assert!(should_animate_tool_tile(Some(1000.0), 1016.0, false));
    assert!(!should_animate_tool_tile(Some(1000.0), 1000.0 + TOOL_ENTER_FRESH_MS, false));
    assert!(!should_animate_tool_tile(None, 1016.0, false));
    assert!(!should_animate_tool_tile(Some(1000.0), 1016.0, true));
}

#[test]
fn resolves_and_formats_context_usage_chip_and_tooltip() {
    assert_eq!(format_tokens(0), "0");
    assert_eq!(format_tokens(950), "950");
    assert_eq!(format_tokens(53_000), "53k");
    assert_eq!(format_tokens(53_400), "53.4k");
    assert_eq!(format_tokens(200_000), "200k");
    assert_eq!(format_tokens(1_000_000), "1M");

    // Explicit ACP usage_update (used + size) takes precedence over model fallback.
    let (used, size, pct) = resolve_context_usage(
        Some(ContextUsage { used: 53_000, size: Some(200_000) }),
        Some("gemini-2.5-pro"),
    );
    assert_eq!((used, size), (53_000, Some(200_000)));
    assert!((pct - 0.265).abs() < 0.001);
    assert_eq!(format_context_chip_label(used, size, pct), "27%");
    assert_eq!(format_context_tooltip(used, size, pct), "Context: 53k / 200k tokens (27%)");

    // Missing size falls back to inferred model window when known.
    let (used, size, pct) = resolve_context_usage(
        Some(ContextUsage { used: 100_000, size: None }),
        Some("claude-sonnet-4-5"),
    );
    assert_eq!((used, size), (100_000, Some(200_000)));
    assert_eq!(format_context_chip_label(used, size, pct), "50%");

    // Unknown model with no size shows formatted token count cleanly.
    let (used, size, pct) = resolve_context_usage(
        Some(ContextUsage { used: 12_400, size: None }),
        Some("custom-local-model"),
    );
    assert_eq!((used, size), (12_400, None));
    assert_eq!(format_context_chip_label(used, size, pct), "12.4k");
    assert_eq!(format_context_tooltip(used, size, pct), "Context: 12.4k tokens used");

    // Model window inference handles gpt-4o (128k), gpt-5.4 (1M), raw model_id `[1m]`,
    // and avoids false positives like `pro1` / `nano4` matching `o1` / `o4`.
    assert_eq!(inferred_context_window("gpt-4o"), Some(128_000));
    assert_eq!(inferred_context_window("gpt-5.4"), Some(1_000_000));
    assert_eq!(inferred_context_window("o3-mini"), Some(200_000));
    assert_eq!(inferred_context_window("custom-pro1"), None);
    assert_eq!(inferred_context_window("local-nano4"), None);
    let (used, size, pct) = resolve_context_usage_with_model_id(
        Some(ContextUsage { used: 100_000, size: None }),
        Some("Opus 4.6"),
        Some("claude-opus-4-6[1m]"),
    );
    assert_eq!((used, size), (100_000, Some(1_000_000)));
    assert_eq!(format_context_chip_label(used, size, pct), "10%");

    // Empty initial state renders 0%.
    let (used, size, pct) = resolve_context_usage(None, None);
    assert_eq!(format_context_chip_label(used, size, pct), "0%");
    assert_eq!(format_context_tooltip(used, size, pct), "Context usage: 0%");

    // Prompt preview collapses newlines and truncates cleanly.
    assert_eq!(prompt_preview("   \n  "), None);
    assert_eq!(prompt_preview("fix  the\nlayout"), Some("fix the layout".into()));
    let long = "x".repeat(100);
    let preview = prompt_preview(&long).unwrap();
    assert_eq!(preview.chars().count(), 80);
    assert!(preview.ends_with('…'));
}

#[test]
fn context_usage_chip_updates_bar_label_and_tooltip_reactively() {
    use nsh_core::{
        ApproxTextEngine, Core, MountItem, Op,
        element::{Root, RustCall, RustOp, ToJs},
    };

    thread_local! {
        static TEST_USAGE: Cell<Option<Signal<Option<ContextUsage>>>> = const { Cell::new(None) };
        static TEST_MODEL: Cell<Option<Signal<Option<String>>>> = const { Cell::new(None) };
        static TEST_MODELS: Cell<Option<Signal<Option<SessionModels>>>> = const { Cell::new(None) };
    }

    #[component]
    fn ChipHost() -> impl IntoElement {
        theme::provide();
        let usage = signal(None::<ContextUsage>);
        let model = signal(Some("claude-sonnet-4-5".to_owned()));
        let models = signal(None::<SessionModels>);
        TEST_USAGE.with(|c| c.set(Some(usage)));
        TEST_MODEL.with(|c| c.set(Some(model)));
        TEST_MODELS.with(|c| c.set(Some(models)));
        view().child(context_usage_chip(usage, model, models))
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(px(400.0), px(120.0)));
    core.mount_root(&Root::new::<ChipHost>(|| ()));
    let batch1 = core.commit().expect("initial mount");
    let texts1: Vec<String> = batch1
        .items
        .iter()
        .filter_map(|i| match i {
            MountItem::Text { text, .. } => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    assert!(texts1.iter().any(|t| t == "0%"), "expected initial 0%, got {texts1:?}");

    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            TEST_USAGE.with(|c| c.get().unwrap().set(Some(ContextUsage { used: 100_000, size: Some(200_000) })));
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("update usage");
    let batch2 = core.commit().expect("after usage update");
    let texts2: Vec<String> = batch2
        .items
        .iter()
        .filter_map(|i| match i {
            MountItem::Text { text, .. } => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    let frames2: Vec<(f32, f32)> = batch2
        .items
        .iter()
        .filter_map(|i| match i {
            MountItem::Frame { frame, .. } if (frame.size.height.0 - 4.0).abs() < 0.5 => {
                Some((frame.size.width.0, frame.size.height.0))
            }
            _ => None,
        })
        .collect();
    assert!(texts2.iter().any(|t| t == "50%"), "expected 50% label, got {texts2:?}");
    assert!(
        frames2.iter().any(|(w, _)| (*w - 18.0).abs() < 0.5),
        "expected 18px fill width (50% of 36px), got {frames2:?}"
    );

    // Switching to a 1M model (clearing stale explicit size) immediately recomputes the chip to 10%.
    core.apply(Op::Rust(RustOp {
        call: 2,
        run: RustCall::Op(Box::new(|_| {
            TEST_USAGE.with(|c| c.get().unwrap().set(Some(ContextUsage { used: 100_000, size: None })));
            TEST_MODEL.with(|c| c.get().unwrap().set(Some("Opus 4.6".into())));
            TEST_MODELS.with(|c| {
                c.get().unwrap().set(Some(SessionModels {
                    config_id: String::new(),
                    current_id: "claude-opus-4-6[1m]".into(),
                    available: vec![],
                }))
            });
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("switch model");
    let batch3 = core.commit().expect("after model switch");
    let texts3: Vec<String> = batch3
        .items
        .iter()
        .filter_map(|i| match i {
            MountItem::Text { text, .. } => Some(text.text.clone()),
            _ => None,
        })
        .collect();
    assert!(texts3.iter().any(|t| t == "10%"), "expected 10% label after 1M switch, got {texts3:?}");
}

#[test]
fn parses_bracketed_markdown_questions_and_ignores_plain_text() {
    let md = "\
Before implementing the full-width running job card, a few quick design questions:

Which tool calls should use the full-width card?

- [1] (Recommended) Execution & subagent jobs (Bash/shell, Task/subagent, Eval)
- [2] Any tool call while it is Pending or InProgress
- [3] Only shell commands (Bash / run_command / execute)
- [4] Execution, subagent, Web, and MCP tools

What should happen once the job completes or fails?

- [1] (Recommended) Collapse back into a normal 52×52 square tile
- [2] Stay a full-width card (stop loader and show done/failed state)

Which loader style do you want on the card?

- [1] (Recommended) Sweeping top bar (matching Rivet palette job cards)
- [2] Inline spinning ring (matching the ACP chat spinner)
- [3] Both (sweeping top bar + small inline spinner)
";
    let qs = parse_questions_from_markdown(md, false).expect("parsed 3 questions");
    assert_eq!(qs.len(), 3);
    assert_eq!(qs[0].prompt, "Which tool calls should use the full-width card?");
    assert_eq!(qs[0].options.len(), 4);
    assert_eq!(qs[0].options[0].label, "(Recommended) Execution & subagent jobs (Bash/shell, Task/subagent, Eval)");
    assert_eq!(qs[1].prompt, "What should happen once the job completes or fails?");
    assert_eq!(qs[1].options.len(), 2);
    assert_eq!(qs[2].prompt, "Which loader style do you want on the card?");
    assert_eq!(qs[2].options.len(), 3);

    // Plain prose & code blocks should not produce a question picker.
    assert_eq!(parse_questions_from_markdown("Here is a summary:\n- item one\n- item two", false), None);
    assert_eq!(
        parse_questions_from_markdown("Example:\n```\n- [1] foo\n- [2] bar\n```", false),
        None
    );
}

#[test]
fn parses_ask_question_raw_input_and_drives_stacked_arrow_enter_flow() {
    let raw = serde_json::json!({
        "questions": [
            {
                "question": "Which card scope?",
                "is_multi_select": false,
                "options": ["Exec & subagents", "All tools"]
            },
            {
                "question": "After completion?",
                "is_multi_select": false,
                "options": ["Collapse to tile", "Stay full-width"]
            }
        ]
    });
    let qs = parse_questions_from_raw_input(&raw).expect("parsed rawInput");
    let mut prompt = QuestionPrompt::new(QuestionSource::ReplyPrompt, qs);
    assert_eq!(prompt.row_count(), 4);
    assert_eq!(prompt.cursor, 0);

    // Wrap upward from 0 to last option, then back down to option 1 of Q1.
    prompt.move_cursor(-1);
    assert_eq!(prompt.cursor, 3);
    prompt.move_cursor(2);
    assert_eq!(prompt.cursor, 1);

    // Enter on Q1 option 1 selects it and advances cursor to Q2 option 0 (index 2).
    assert!(!prompt.activate_cursor());
    assert_eq!(prompt.selected[0], vec![1]);
    assert_eq!(prompt.cursor, 2);

    // Move down to Q2 option 1 and hit Enter -> all questions answered, submits immediately.
    prompt.move_cursor(1);
    assert!(prompt.activate_cursor());
    assert_eq!(prompt.selected[1], vec![1]);
    assert_eq!(
        prompt.format_reply_text(),
        "1. Which card scope? — All tools\n2. After completion? — Stay full-width"
    );
}

#[test]
fn multi_select_and_boolean_elicitation_toggles_and_builds_json_content() {
    let req = crate::acp::ElicitationRequest {
        request_id: serde_json::json!(42),
        message: "Pick options".into(),
        fields: vec![
            crate::acp::ElicitationField {
                key: "loaders".into(),
                label: "Which loaders?".into(),
                description: None,
                required: true,
                kind: ElicitationFieldKind::MultiSelect(vec![
                    crate::acp::ElicitationOption { value: "bar".into(), label: "Top bar".into(), description: None },
                    crate::acp::ElicitationOption { value: "ring".into(), label: "Spinner".into(), description: None },
                ]),
            },
            crate::acp::ElicitationField {
                key: "collapse".into(),
                label: "Collapse when done?".into(),
                description: None,
                required: true,
                kind: ElicitationFieldKind::Boolean,
            },
        ],
        url: None,
    };
    let mut prompt = QuestionPrompt::from_elicitation(req).expect("prompt");
    assert!(prompt.has_multi_select());
    assert_eq!(prompt.row_count(), 5); // 2 + 2 + Submit

    // Toggle both multi-select options with Enter, then pick "No" for boolean.
    assert!(!prompt.activate_cursor()); // toggles "bar"
    prompt.move_cursor(1);
    assert!(!prompt.activate_cursor()); // toggles "ring"
    prompt.move_cursor(2); // "No" (index 3)
    assert!(!prompt.activate_cursor()); // selects No, jumps to Submit (index 4)
    assert_eq!(prompt.cursor, 4);
    assert!(prompt.activate_cursor()); // submits!

    assert_eq!(
        prompt.build_elicitation_content(),
        serde_json::json!({
            "loaders": ["bar", "ring"],
            "collapse": false
        })
    );
    assert_eq!(prompt.message.as_deref(), Some("Pick options"));
}

#[test]
fn single_untitled_boolean_elicitation_promotes_message_over_raw_key() {
    let req = crate::acp::ElicitationRequest {
        request_id: serde_json::json!(7),
        message: "Allow running the migration script?".into(),
        fields: vec![crate::acp::ElicitationField {
            key: "value".into(),
            label: "".into(),
            description: Some("Applies pending SQL migrations.".into()),
            required: true,
            kind: ElicitationFieldKind::Boolean,
        }],
        url: None,
    };
    let prompt = QuestionPrompt::from_elicitation(req).expect("prompt");
    assert_eq!(prompt.message, None);
    assert_eq!(prompt.questions.len(), 1);
    assert_eq!(prompt.questions[0].key, "value");
    assert_eq!(prompt.questions[0].prompt, "Allow running the migration script?");
    assert_eq!(prompt.questions[0].description.as_deref(), Some("Applies pending SQL migrations."));

    // Also handles legacy daemon snapshots where `label` fell back to the raw key (`"value"`).
    let legacy_req = crate::acp::ElicitationRequest {
        request_id: serde_json::json!(8),
        message: "Continue with deploy?".into(),
        fields: vec![crate::acp::ElicitationField {
            key: "value".into(),
            label: "value".into(),
            description: None,
            required: true,
            kind: ElicitationFieldKind::Boolean,
        }],
        url: None,
    };
    let legacy_prompt = QuestionPrompt::from_elicitation(legacy_req).expect("prompt");
    assert_eq!(legacy_prompt.message, None);
    assert_eq!(legacy_prompt.questions[0].prompt, "Continue with deploy?");

    // When message is empty, promotes field description over raw key.
    let desc_only_req = crate::acp::ElicitationRequest {
        request_id: serde_json::json!(9),
        message: "".into(),
        fields: vec![crate::acp::ElicitationField {
            key: "value".into(),
            label: "".into(),
            description: Some("Delete temporary files?".into()),
            required: true,
            kind: ElicitationFieldKind::Boolean,
        }],
        url: None,
    };
    let desc_prompt = QuestionPrompt::from_elicitation(desc_only_req).expect("prompt");
    assert_eq!(desc_prompt.message, None);
    assert_eq!(desc_prompt.questions[0].prompt, "Delete temporary files?");
    assert_eq!(desc_prompt.questions[0].description, None);

    // Deduplicates when top-level message matches the single field's explicit title.
    let dup_req = crate::acp::ElicitationRequest {
        request_id: serde_json::json!(10),
        message: "Collapse when done?".into(),
        fields: vec![crate::acp::ElicitationField {
            key: "collapse".into(),
            label: "Collapse when done?".into(),
            description: None,
            required: true,
            kind: ElicitationFieldKind::Boolean,
        }],
        url: None,
    };
    let dup_prompt = QuestionPrompt::from_elicitation(dup_req).expect("prompt");
    assert_eq!(dup_prompt.message, None);
    assert_eq!(dup_prompt.questions[0].prompt, "Collapse when done?");
}

#[test]
fn describes_job_cards_cleanly_for_bash_task_and_eval() {
    assert!(job_is_running(ToolStatus::Pending));
    assert!(job_is_running(ToolStatus::InProgress));
    assert!(!job_is_running(ToolStatus::Completed));
    assert!(!job_is_running(ToolStatus::Failed));
    assert!(!job_is_running(ToolStatus::Cancelled));

    // Bash with both summary and command shows summary + concise command detail.
    let bash_raw = serde_json::json!({
        "toolSummary": "Unit test execution",
        "CommandLine": "cargo test --lib\necho done"
    });
    assert_eq!(
        describe_job(ToolIcon::Bash, "run_command", Some(&bash_raw)),
        JobSummary {
            headline: "Unit test execution".into(),
            detail: Some("cargo test --lib".into()),
            headline_mono: false,
        }
    );
    assert_eq!(
        job_full_input(ToolIcon::Bash, Some(&bash_raw)).as_deref(),
        Some("cargo test --lib\necho done")
    );

    // Bash with command matching title avoids duplicate detail and uses mono headline.
    let cmd_only = serde_json::json!({ "command": "cargo test --lib" });
    assert_eq!(
        describe_job(ToolIcon::Bash, "Run cargo test --lib", Some(&cmd_only)),
        JobSummary {
            headline: "cargo test --lib".into(),
            detail: None,
            headline_mono: true,
        }
    );
    assert_eq!(job_full_input(ToolIcon::Bash, Some(&cmd_only)), None);

    // Bash with only a colon-prefixed title cleans the prefix.
    assert_eq!(
        describe_job(ToolIcon::Bash, "bash: git status", None),
        JobSummary {
            headline: "git status".into(),
            detail: None,
            headline_mono: true,
        }
    );

    // Generic title without raw input falls back cleanly.
    assert_eq!(
        describe_job(ToolIcon::Bash, "run_command", None),
        JobSummary {
            headline: "Shell command".into(),
            detail: None,
            headline_mono: false,
        }
    );

    // Task subagent shows role and prompt snippet.
    let task_raw = serde_json::json!({
        "Role": "Codebase Researcher",
        "Prompt": "Find all ACP tool rendering paths"
    });
    assert_eq!(
        describe_job(ToolIcon::Task, "invoke_subagent", Some(&task_raw)),
        JobSummary {
            headline: "Codebase Researcher".into(),
            detail: Some("Find all ACP tool rendering paths".into()),
            headline_mono: false,
        }
    );

    // Eval falls back to code snippet in monospace.
    let eval_raw = serde_json::json!({ "code": "sum(range(10))" });
    assert_eq!(
        describe_job(ToolIcon::Eval, "eval", Some(&eval_raw)),
        JobSummary {
            headline: "sum(range(10))".into(),
            detail: None,
            headline_mono: true,
        }
    );
}

#[test]
fn describes_subagent_cards_with_identity_metadata_and_previews() {
    // Antigravity invoke_subagent with explicit model and branch workspace.
    let agy_raw = serde_json::json!({
        "TypeName": "research",
        "Role": "Codebase Researcher",
        "Model": "flash",
        "Workspace": "branch",
        "Prompt": "Find all ACP tool rendering paths\nand inspect icons."
    });
    let agy = describe_subagent(Some("invoke_subagent"), "invoke_subagent", Some(&agy_raw));
    assert_eq!(agy.role, "Codebase Researcher");
    assert_eq!(agy.badge.as_deref(), Some("research"));
    assert_eq!(agy.model.as_deref(), Some("flash"));
    assert_eq!(agy.workspace.as_deref(), Some("branch"));
    assert_eq!(agy.brief.as_deref(), Some("Find all ACP tool rendering paths and inspect icons."));
    assert!(subagent_show_full_brief(&agy));

    // Inherit/default metadata values are omitted so pills stay signal-rich.
    let claude_raw = serde_json::json!({
        "subagent_type": "Explore",
        "description": "Audit auth middleware",
        "model": "inherit",
        "isolation": "worktree",
        "prompt": "Trace token verification"
    });
    let claude = describe_subagent(Some("Agent"), "Agent", Some(&claude_raw));
    assert_eq!(claude.role, "Audit auth middleware");
    assert_eq!(claude.badge.as_deref(), Some("Explore"));
    assert_eq!(claude.model, None);
    assert_eq!(claude.workspace.as_deref(), Some("worktree"));
    assert_eq!(claude.brief.as_deref(), Some("Trace token verification"));
    assert!(!subagent_show_full_brief(&claude));

    // Workflow tool gets workflow badge and clean fallback.
    let wf_raw = serde_json::json!({ "Description": "Fan out lint fixes" });
    let wf = describe_subagent(Some("run_workflow"), "run_workflow", Some(&wf_raw));
    assert_eq!(wf.role, "Fan out lint fixes");
    assert_eq!(wf.badge.as_deref(), Some("workflow"));
    assert_eq!(wf.brief, None);

    // Title-only subagent strips prefix and defaults badge to subagent.
    let titled = describe_subagent(Some("subagent"), "Subagent: Review PR diff", None);
    assert_eq!(titled.role, "Review PR diff");
    assert_eq!(titled.badge.as_deref(), Some("subagent"));

    // Generic fallback roles omit the redundant matching badge pill.
    let generic_sub = describe_subagent(Some("wait"), "wait", None);
    assert_eq!(generic_sub.role, "Subagent");
    assert_eq!(generic_sub.badge, None);

    let generic_wf = describe_subagent(Some("run_workflow"), "run_workflow", None);
    assert_eq!(generic_wf.role, "Workflow");
    assert_eq!(generic_wf.badge, None);

    // Output preview strips Markdown headings, fences, and emphasis.
    let md = "```\nignored\n```\n## Summary\n- Found **3** files in `src/agent_tab.rs`\nMore detail";
    assert_eq!(
        subagent_output_preview(md).as_deref(),
        Some("Summary · Found 3 files in src/agent_tab.rs")
    );
    assert_eq!(subagent_output_preview("   \n\n"), None);

    // Distinct palettes across subagent specializations and agent-native status labels.
    assert_ne!(
        subagent_palette("research", "Codebase Researcher"),
        subagent_palette("review", "Code Reviewer")
    );
    assert_ne!(
        subagent_palette("plan", "Architect"),
        subagent_palette("debug", "Bug Hunter")
    );
    assert_eq!(subagent_status_label(ToolStatus::Pending), "Queued");
    assert_eq!(subagent_status_label(ToolStatus::InProgress), "Working");
    assert_eq!(subagent_status_label(ToolStatus::Completed), "Done");
    assert_eq!(subagent_status_label(ToolStatus::Failed), "Failed");
    assert_eq!(subagent_status_label(ToolStatus::Cancelled), "Stopped");
}

#[test]
fn prompt_entrance_animation_runs_only_for_fresh_live_submissions() {
    assert!(should_animate_prompt(Some(1000.0), 1016.0, false));
    assert!(!should_animate_prompt(Some(1000.0), 1000.0 + PROMPT_ENTER_FRESH_MS, false));
    assert!(!should_animate_prompt(None, 1016.0, false));
    assert!(!should_animate_prompt(Some(1000.0), 1016.0, true));
}

#[test]
fn queued_prompt_preview_collapses_lines_and_falls_back_to_attachments() {
    assert_eq!(
        queued_prompt_preview("  first line\n\tsecond   line  ", &[]),
        "first line second line"
    );
    let img = Attachment {
        id: 1,
        tag: "[Image #1]".into(),
        kind: AttachmentKind::Image {
            preview_url: "data:image/png;base64,AAAA".into(),
            mime_type: "image/png".into(),
            data: "AAAA".into(),
        },
    };
    let note = Attachment {
        id: 2,
        tag: "[Note: spec]".into(),
        kind: AttachmentKind::Note { name: "spec".into(), content: "body".into() },
    };
    assert_eq!(queued_prompt_preview("   \n ", &[img, note]), "[Image #1] [Note: spec]");
}

#[test]
fn thread_entries_survive_view_unmount_and_remount_across_workspace_switches() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    use crate::{collapse::Collapse, settings::Settings};

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    let mut call_id = 0_u32;
    let mut run_in_core = |core: &mut Core<ApproxTextEngine>, f: Box<dyn FnOnce()>| {
        call_id += 1;
        let f = RefCell::new(Some(f));
        let done = Rc::new(Cell::new(false));
        let done_inner = done.clone();
        core.apply(Op::Rust(RustOp {
            call: call_id,
            run: RustCall::Op(Box::new(move |_| {
                (f.borrow_mut().take().unwrap())();
                done_inner.set(true);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("rust op executes cleanly");
        assert!(done.get(), "closure panicked inside reactive runtime");
    };

    let app_owner_cell = Rc::new(Cell::new(Owner::detached()));
    let shell_cell: Rc<Cell<Option<Shell>>> = Rc::new(Cell::new(None));
    let tab_id = 999_001;

    {
        let app_owner_cell = app_owner_cell.clone();
        let shell_cell = shell_cell.clone();
        run_in_core(
            &mut core,
            Box::new(move || {
                let (app_owner, shell) = create_root(|| Shell {
                    settings: signal(Settings {
                        directory: "/tmp".into(),
                        home: "/tmp".into(),
                        tabs: Vec::new(),
                        pinned: Vec::new(),
                        groups: Vec::new(),
                        group_ids: Default::default(),
                        bookmarks: Default::default(),
                        commands: Default::default(),
                        extra: Default::default(),
                    }),
                    terms: signal(Vec::new()),
                    docs: signal(Vec::new()),
                    webs: signal(Vec::new()),
                    agents: signal(Vec::new()),
                    changes: signal(Vec::new()),
                    settings_tab: signal(None),
                    columns: signal(HashMap::new()),
                    statuses: signal(HashMap::new()),
                    pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                });
                app_owner_cell.set(app_owner);
                shell_cell.set(Some(shell));

                // Start the session inside a transient UI owner (e.g. notes strip) and then
                // dispose that owner to simulate switching away from the workspace immediately.
                let mock_script = r#"
                    while IFS= read -r line; do
                        case "$line" in
                            *'"method":"initialize"'*)
                                printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"mock-acp"}}}'
                                ;;
                            *'"method":"session/new"'*)
                                printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_test"}}'
                                ;;
                            *'"method":"session/prompt"'*)
                                printf '%s\n' '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
                                ;;
                        esac
                    done
                "#;
                let (transient_owner, ()) = create_root(|| {
                    start(
                        shell,
                        tab_id,
                        "/tmp".into(),
                        "/bin/sh".into(),
                        vec!["-c".into(), mock_script.into()],
                        "mock acp".into(),
                        None,
                    );
                });
                transient_owner.dispose();
            }),
        );
    }

    // Let the mock ACP handshake finish so the session reaches `Idle`.
    let ready = Rc::new(Cell::new(false));
    for _ in 0..100 {
        core.run_component_tasks();
        let ready_check = ready.clone();
        run_in_core(
            &mut core,
            Box::new(move || {
                let live = SESSIONS
                    .with(|s| s.borrow().get(&tab_id).cloned())
                    .expect("session registered");
                if live.status.get_untracked() == AgentStatus::Idle {
                    ready_check.set(true);
                }
            }),
        );
        if ready.get() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(ready.get(), "mock ACP session should reach Idle even after caller owner was disposed");

    let app_owner = app_owner_cell.get();
    let shell = shell_cell.get().expect("shell initialized");
    run_in_core(
        &mut core,
        Box::new(move || {
            let live = SESSIONS
                .with(|s| s.borrow().get(&tab_id).cloned())
                .expect("session registered");
            assert!(live.owner.is_live(), "session owner must outlive caller owner");

            // Mount #1 (Workspace A): submit first prompt and stream reply/thought/tool
            // while running under the mounted view's owner.
            let (view_owner_1, ()) = create_root(|| {
                send_prompt_with_attachments(shell, tab_id, "first prompt", Vec::new())
                    .expect("first prompt sends");
                append_thought(&live, "thinking...".into());
                append_assistant(&live, "first answer".into());
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::ToolCall(ToolCallData {
                        id: "tc_1".into(),
                        title: "Read Cargo.toml".into(),
                        name: Some("read".into()),
                        kind: Some("read".into()),
                        status: ToolStatus::Completed,
                        output: "ok".into(),
                        raw_input: None,
                        diffs: Vec::new(),
                        locations: Vec::new(),
                    }),
                );
                live.status.set(AgentStatus::Idle);
            });

            // Switch to Workspace B: view #1 unmounts and disposes its owner.
            view_owner_1.dispose();

            // Switch back to Workspace A (Mount #2): every thread entry signal must still
            // be live and readable, and sending a second prompt must also survive another switch.
            let (view_owner_2, ()) = create_root(|| {
                let entries = live.entries.get();
                assert_eq!(entries.len(), 4);
                match entries[0].kind {
                    EntryKind::User { text, attachments, animate_in } => {
                        assert_eq!(text.get(), "first prompt");
                        assert!(attachments.get().is_empty());
                        assert!(animate_in.get_untracked().is_some());
                        animate_in.set(None);
                    }
                    _ => panic!("expected first entry to be user prompt"),
                }
                match entries[1].kind {
                    EntryKind::Thought { text, streaming, expanded, .. } => {
                        assert_eq!(text.get(), "thinking...");
                        assert!(!streaming.get());
                        assert!(expanded.get(), "settled thought should remain open by default");
                    }
                    _ => panic!("expected second entry to be thought"),
                }
                match entries[2].kind {
                    EntryKind::Assistant { text, streaming, .. } => {
                        assert_eq!(text.get(), "first answer");
                        assert!(!streaming.get());
                    }
                    _ => panic!("expected third entry to be assistant"),
                }
                match entries[3].kind {
                    EntryKind::ToolGroup(group) => {
                        let tools = group.tools.get();
                        assert_eq!(tools.len(), 1);
                        assert_eq!(tools[0].title.get(), "Read Cargo.toml");
                        assert_eq!(group.selected.get(), None);
                    }
                    _ => panic!("expected fourth entry to be tool group"),
                }

                // Send a second prompt while mounted in view #2.
                send_prompt_with_attachments(shell, tab_id, "second prompt", Vec::new())
                    .expect("second prompt sends");
            });

            // Switch away and back again (Mount #3): both prompts remain intact.
            view_owner_2.dispose();
            let (view_owner_3, ()) = create_root(|| {
                let user_texts: Vec<String> = live
                    .entries
                    .get()
                    .into_iter()
                    .filter_map(|e| match e.kind {
                        EntryKind::User { text, .. } => Some(text.get()),
                        _ => None,
                    })
                    .collect();
                assert_eq!(user_texts, vec!["first prompt", "second prompt"]);
            });
            view_owner_3.dispose();

            let session_owner = live.owner;
            close(tab_id);
            assert!(!session_owner.is_live(), "closing session disposes its owner");
            app_owner.dispose();
        }),
    );
}

#[test]
fn cancelling_or_ending_turn_stops_loading_tool_cards() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    use crate::{collapse::Collapse, settings::Settings};

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    let mut call_id = 0_u32;
    let mut run_in_core = |core: &mut Core<ApproxTextEngine>, f: Box<dyn FnOnce()>| {
        call_id += 1;
        let f = RefCell::new(Some(f));
        let done = Rc::new(Cell::new(false));
        let done_inner = done.clone();
        core.apply(Op::Rust(RustOp {
            call: call_id,
            run: RustCall::Op(Box::new(move |_| {
                (f.borrow_mut().take().unwrap())();
                done_inner.set(true);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("rust op executes cleanly");
        assert!(done.get(), "closure panicked inside reactive runtime");
    };

    let tab_id = 999_002;
    run_in_core(
        &mut core,
        Box::new(move || {
            let (app_owner, shell) = create_root(|| Shell {
                settings: signal(Settings {
                    directory: "/tmp".into(),
                    home: "/tmp".into(),
                    tabs: Vec::new(),
                    pinned: Vec::new(),
                    groups: Vec::new(),
                    group_ids: Default::default(),
                    bookmarks: Default::default(),
                    commands: Default::default(),
                    extra: Default::default(),
                }),
                terms: signal(Vec::new()),
                docs: signal(Vec::new()),
                webs: signal(Vec::new()),
                agents: signal(Vec::new()),
                changes: signal(Vec::new()),
                settings_tab: signal(None),
                columns: signal(HashMap::new()),
                statuses: signal(HashMap::new()),
                pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
                sidebar_open: signal(true),
                collapse: signal(Collapse::default()),
                collapse_tick: signal(0),
                panes_overlay: signal(false),
                focus_pending: signal(false),
                key_terminal: signal(None),
                run_id: signal(0),
            });

            // Start a session whose command exits cleanly; we'll drive live events directly.
            start(
                shell,
                tab_id,
                "/tmp".into(),
                "/bin/sh".into(),
                vec!["-c".into(), "cat >/dev/null".into()],
                "mock acp".into(),
                None,
            );
            let live = SESSIONS
                .with(|s| s.borrow().get(&tab_id).cloned())
                .expect("session registered");
            live.status.set(AgentStatus::Running);

            // Emit one completed tool, one in-progress bash card, and one pending tool.
            for (id, name, status) in [
                ("tc_done", "read", ToolStatus::Completed),
                ("tc_run", "bash", ToolStatus::InProgress),
                ("tc_wait", "bash", ToolStatus::Pending),
            ] {
                apply_event(
                    shell,
                    tab_id,
                    &live,
                    AcpEvent::ToolCall(ToolCallData {
                        id: id.into(),
                        title: id.into(),
                        name: Some(name.into()),
                        kind: None,
                        status,
                        output: String::new(),
                        raw_input: None,
                        diffs: Vec::new(),
                        locations: Vec::new(),
                    }),
                );
            }

            // Clicking stop immediately settles running/pending tools to Cancelled without touching Completed.
            cancel_turn(shell, tab_id, &live);
            let status_of = |id: &str| {
                live.tool_calls
                    .borrow()
                    .get(id)
                    .copied()
                    .expect("tool present")
                    .status
                    .get_untracked()
            };
            assert_eq!(status_of("tc_done"), ToolStatus::Completed);
            assert_eq!(status_of("tc_run"), ToolStatus::Cancelled);
            assert_eq!(status_of("tc_wait"), ToolStatus::Cancelled);
            assert!(!job_is_running(status_of("tc_run")));

            // A late in-flight InProgress update must not restart the loader, though partial output still lands.
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::ToolCallUpdate(crate::acp::ToolCallPatch {
                    id: "tc_run".into(),
                    title: None,
                    name: None,
                    kind: None,
                    status: Some(ToolStatus::InProgress),
                    output: Some("partial stdout".into()),
                    raw_input: None,
                    diffs: None,
                    locations: None,
                }),
            );
            assert_eq!(status_of("tc_run"), ToolStatus::Cancelled);
            assert_eq!(
                live.tool_calls.borrow().get("tc_run").unwrap().output.get_untracked(),
                "partial stdout"
            );

            // A subsequent terminal status update (e.g. Failed) is still accepted.
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::ToolCallUpdate(crate::acp::ToolCallPatch {
                    id: "tc_run".into(),
                    title: None,
                    name: None,
                    kind: None,
                    status: Some(ToolStatus::Failed),
                    output: None,
                    raw_input: None,
                    diffs: None,
                    locations: None,
                }),
            );
            assert_eq!(status_of("tc_run"), ToolStatus::Failed);

            // Server-side TurnDone { stop_reason: cancelled } also settles any running tool.
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::ToolCall(ToolCallData {
                    id: "tc_server_cancel".into(),
                    title: "sleep 30".into(),
                    name: Some("bash".into()),
                    kind: None,
                    status: ToolStatus::InProgress,
                    output: String::new(),
                    raw_input: None,
                    diffs: Vec::new(),
                    locations: Vec::new(),
                }),
            );
            apply_turn_done(shell, tab_id, &live, Some("cancelled".into()), None);
            assert_eq!(status_of("tc_server_cancel"), ToolStatus::Cancelled);

            // Turn error and process exit settle any remaining running tool to Failed.
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::ToolCall(ToolCallData {
                    id: "tc_err".into(),
                    title: "cargo test".into(),
                    name: Some("bash".into()),
                    kind: None,
                    status: ToolStatus::InProgress,
                    output: String::new(),
                    raw_input: None,
                    diffs: Vec::new(),
                    locations: Vec::new(),
                }),
            );
            apply_turn_done(shell, tab_id, &live, None, Some("boom".into()));
            assert_eq!(status_of("tc_err"), ToolStatus::Failed);

            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::ToolCall(ToolCallData {
                    id: "tc_exit".into(),
                    title: "cargo build".into(),
                    name: Some("bash".into()),
                    kind: None,
                    status: ToolStatus::InProgress,
                    output: String::new(),
                    raw_input: None,
                    diffs: Vec::new(),
                    locations: Vec::new(),
                }),
            );
            apply_event(shell, tab_id, &live, AcpEvent::Exited { code: Some(1), stderr: String::new() });
            assert_eq!(status_of("tc_exit"), ToolStatus::Failed);

            close(tab_id);
            app_owner.dispose();
        }),
    );
}

#[test]
fn reattach_restores_transcript_pending_permission_queue_and_streams_live() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    use crate::{collapse::Collapse, settings::Settings, state::AgentTab};

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    let mut call_id = 0_u32;
    let mut run_in_core = |core: &mut Core<ApproxTextEngine>, f: Box<dyn FnOnce()>| {
        call_id += 1;
        let f = RefCell::new(Some(f));
        let done = Rc::new(Cell::new(false));
        let done_inner = done.clone();
        core.apply(Op::Rust(RustOp {
            call: call_id,
            run: RustCall::Op(Box::new(move |_| {
                (f.borrow_mut().take().unwrap())();
                done_inner.set(true);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("rust op executes cleanly");
        assert!(done.get(), "closure panicked inside reactive runtime");
    };

    let tab_id: u64 = 999_889;
    let app_owner_cell: Rc<Cell<Owner>> = Rc::new(Cell::new(Owner::detached()));
    let shell_cell: Rc<Cell<Option<Shell>>> = Rc::new(Cell::new(None));

    let (tx, rx) = tokio::sync::mpsc::channel::<AcpEvent>(64);
    let mock_script = "while IFS= read -r _; do :; done";
    let (client, _local_rx) =
        AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), mock_script.into()], Vec::new(), None).unwrap();

    let snapshot = AttachedSession {
        daemon_id: "acp-42-1".into(),
        cwd: "/tmp".into(),
        program: "omp".into(),
        args: vec!["acp".into()],
        command: "omp acp".into(),
        resolved_harness: "omp".into(),
        acp_session_id: Some("sess_live_42".into()),
        agent_name: Some("Oh My Pi".into()),
        title: Some("Fix persistence".into()),
        model: Some("claude-opus".into()),
        models: None,
        modes: None,
        config_options: Vec::new(),
        plan: Vec::new(),
        commands: Vec::new(),
        usage: Some(ContextUsage { used: 12_000, size: Some(200_000) }),
        status: DaemonStatus::Permission,
        last_error: None,
        last_outage: None,
        background_jobs: Vec::new(),
        exit_code: None,
        exit_stderr: String::new(),
        pending_permission: Some(PermissionRequest {
            request_id: serde_json::json!(7),
            tool_call_id: Some("tc_1".into()),
            title: "Permission requested".into(),
            name: None,
            kind: None,
            locations: Vec::new(),
            diffs: Vec::new(),
            raw_input: None,
            detail: None,
            options: vec![PermissionOption {
                option_id: "allow".into(),
                name: "Allow".into(),
                kind: "allow_once".into(),
            }],
        }),
        pending_permissions: Vec::new(),
        pending_elicitation: None,
        pending_elicitations: Vec::new(),
        supports_steering: false,
        queued_prompts: vec![DaemonQueuedPrompt {
            id: 501,
            text: "follow up".into(),
            attachments: None,
            blocks: vec![PromptBlock::Text("follow up".into())],
            queued_at_ms: 1.0,
        }],
        replay: vec![
            ReplayItem::UserPrompt { text: "make acp persist".into(), attachments: None },
            ReplayItem::Thought { text: "designing acpd".into() },
            ReplayItem::ToolCall {
                data: ToolCallData {
                    id: "tc_1".into(),
                    title: "Edit src/acpd.rs".into(),
                    name: Some("edit".into()),
                    kind: Some("edit".into()),
                    status: ToolStatus::InProgress,
                    output: String::new(),
                    raw_input: None,
                    diffs: Vec::new(),
                    locations: Vec::new(),
                },
            },
            ReplayItem::Assistant { text: "Working on it".into() },
        ],
    };

    {
        let app_owner_cell = app_owner_cell.clone();
        let shell_cell = shell_cell.clone();
        let client = client.clone();
        run_in_core(
            &mut core,
            Box::new(move || {
                let (app_owner, shell) = create_root(|| Shell {
                    settings: signal(Settings {
                        directory: "/tmp".into(),
                        home: "/tmp".into(),
                        tabs: Vec::new(),
                        pinned: Vec::new(),
                        groups: Vec::new(),
                        group_ids: Default::default(),
                        bookmarks: Default::default(),
                        commands: Default::default(),
                        extra: Default::default(),
                    }),
                    terms: signal(Vec::new()),
                    docs: signal(Vec::new()),
                    webs: signal(Vec::new()),
                    agents: signal(vec![AgentTab {
                        id: tab_id,
                        cwd: "/tmp".into(),
                        program: "omp".into(),
                        args: vec!["acp".into()],
                        label: "omp".into(),
                        command: "omp acp".into(),
                        status: AgentStatus::Starting,
                        session_id: None,
                        daemon_session_id: Some("acp-42-1".into()),
                        model: None,
                        prompt: None,
                    }]),
                    changes: signal(Vec::new()),
                    settings_tab: signal(None),
                    columns: signal(HashMap::new()),
                    statuses: signal(HashMap::new()),
                    pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                });
                app_owner_cell.set(app_owner);
                shell_cell.set(Some(shell));

                attach(shell, tab_id, client, snapshot, rx);

                let live = SESSIONS.with(|s| s.borrow().get(&tab_id).cloned()).expect("attached");
                assert_eq!(live.status.get_untracked(), AgentStatus::Permission);
                assert_eq!(live.entries.get_untracked().len(), 4);
                assert_eq!(live.queued_prompts.get_untracked().len(), 1);
                assert_eq!(live.queued_prompts.get_untracked()[0].text, "follow up");
                let perm = live.permission.get_untracked().expect("permission restored");
                assert_eq!(perm.title, "Edit src/acpd.rs");
                assert_eq!(perm.name.as_deref(), Some("edit"));

                let tab = shell.agent(tab_id).expect("tab exists");
                assert_eq!(tab.session_id.as_deref(), Some("sess_live_42"));
                assert_eq!(tab.daemon_session_id.as_deref(), Some("acp-42-1"));
                assert_eq!(tab.label, "Fix persistence");
                assert_eq!(tab.prompt.as_deref(), Some("make acp persist"));
                assert_eq!(tab.status, AgentStatus::Permission);
            }),
        );
    }

    // Stream a live completion + daemon-dispatched queued prompt after reattach.
    tx.try_send(AcpEvent::TextChunk(" — all done!".into())).unwrap();
    tx.try_send(AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None }).unwrap();
    tx.try_send(AcpEvent::QueuedPromptDispatched {
        queued_id: 501,
        text: "follow up".into(),
        attachments: None,
    })
    .unwrap();

    for _ in 0..20 {
        core.run_component_tasks();
        std::thread::sleep(Duration::from_millis(10));
    }

    let app_owner = app_owner_cell.get();
    let shell = shell_cell.get().unwrap();
    run_in_core(
        &mut core,
        Box::new(move || {
            let live = SESSIONS.with(|s| s.borrow().get(&tab_id).cloned()).expect("attached");
            assert_eq!(live.status.get_untracked(), AgentStatus::Running);
            assert!(live.queued_prompts.get_untracked().is_empty());
            assert!(live.permission.get_untracked().is_none());
            assert_eq!(shell.agent(tab_id).unwrap().prompt.as_deref(), Some("follow up"));
            close(tab_id);
            app_owner.dispose();
        }),
    );
}

#[test]
fn detects_dynamic_semantic_tag_triggers_and_ignores_non_triggers() {
    // Arbitrary dynamic tags: numeric, words, punctuation, Unicode.
    assert_eq!(
        detect_semantic_trigger(">1", ">1 ", Some(2)),
        Some(SemanticTrigger {
            before: String::new(),
            tag: "1".into(),
            after: String::new(),
        })
    );
    assert_eq!(
        detect_semantic_trigger(">orient", ">orient ", Some(7)),
        Some(SemanticTrigger {
            before: String::new(),
            tag: "orient".into(),
            after: String::new(),
        })
    );
    assert_eq!(
        detect_semantic_trigger(">role", ">role ", Some(5)),
        Some(SemanticTrigger {
            before: String::new(),
            tag: "role".into(),
            after: String::new(),
        })
    );
    assert_eq!(
        detect_semantic_trigger(">-foo", ">-foo ", Some(5)),
        Some(SemanticTrigger {
            before: String::new(),
            tag: "-foo".into(),
            after: String::new(),
        })
    );
    assert_eq!(
        detect_semantic_trigger(">_foo", ">_foo ", Some(5)),
        Some(SemanticTrigger {
            before: String::new(),
            tag: "_foo".into(),
            after: String::new(),
        })
    );
    assert_eq!(
        detect_semantic_trigger(">step.1", ">step.1 ", Some(7)),
        Some(SemanticTrigger {
            before: String::new(),
            tag: "step.1".into(),
            after: String::new(),
        })
    );

    // Surrounding text and newlines.
    assert_eq!(
        detect_semantic_trigger("Intro\n>system-prompt_2\nOutro", "Intro\n>system-prompt_2 \nOutro", Some(22)),
        Some(SemanticTrigger {
            before: "Intro\n".into(),
            tag: "system-prompt_2".into(),
            after: "\nOutro".into(),
        })
    );

    // Trigger after ordinary text and multi-byte UTF-8.
    assert_eq!(
        detect_semantic_trigger("café >contexté", "café >context é", Some(14)),
        Some(SemanticTrigger {
            before: "café ".into(),
            tag: "context".into(),
            after: "é".into(),
        })
    );

    // Trigger when typing space right before an existing space (disambiguated by caret).
    assert_eq!(
        detect_semantic_trigger("Hello >orient world", "Hello >orient  world", Some(13)),
        Some(SemanticTrigger {
            before: "Hello ".into(),
            tag: "orient".into(),
            after: " world".into(),
        })
    );

    // Non-triggers: bare `>`, nested `>>`, `>=`, legacy `$tag`, no leading whitespace boundary, paste, backspace, extra space.
    assert_eq!(detect_semantic_trigger(">", "> ", Some(1)), None);
    assert_eq!(detect_semantic_trigger(">>", ">> ", Some(2)), None);
    assert_eq!(detect_semantic_trigger(">=", ">= ", Some(2)), None);
    assert_eq!(detect_semantic_trigger("$orient", "$orient ", Some(7)), None);
    assert_eq!(detect_semantic_trigger("foo>orient", "foo>orient ", Some(10)), None);
    assert_eq!(detect_semantic_trigger("foo>1", "foo>1 ", Some(5)), None);
    assert_eq!(detect_semantic_trigger("", "echo >HOME is set", Some(0)), None);
    assert_eq!(detect_semantic_trigger(">orient x", ">orient ", Some(9)), None);
    assert_eq!(detect_semantic_trigger(">orient ", ">orient  ", Some(8)), None);
}

#[test]
fn serializes_semantic_blocks_preserving_position_and_multiline_content() {
    // Example from spec: single role card.
    assert_eq!(
        serialize_composer_parts(&[
            ComposerPart::Block {
                tag: "role".into(),
                args: String::new(),
                content: "You are a senior engineer.".into(),
            },
            ComposerPart::Text(String::new()),
        ]),
        "<role>You are a senior engineer.</role>"
    );

    // Header args serialize cleanly as an XML attribute and omit when empty.
    assert_eq!(
        serialize_composer_parts(&[ComposerPart::Block {
            tag: "orient".into(),
            args: "src/acp --deep".into(),
            content: "focus on composer".into(),
        }]),
        "<orient args=\"src/acp --deep\">focus on composer</orient>"
    );

    // Multiline block content + ordinary text before and after.
    assert_eq!(
        serialize_composer_parts(&[
            ComposerPart::Text("Follow these instructions:\n".into()),
            ComposerPart::Block {
                tag: "role".into(),
                args: String::new(),
                content: "You are a senior engineer.\nBe concise.".into(),
            },
            ComposerPart::Text("Now review the diff.".into()),
        ]),
        "Follow these instructions:\n<role>You are a senior engineer.\nBe concise.</role>\nNow review the diff."
    );

    // Multiple blocks interleaved with ordinary text.
    assert_eq!(
        serialize_composer_parts(&[
            ComposerPart::Block {
                tag: "role".into(),
                args: String::new(),
                content: "Reviewer".into(),
            },
            ComposerPart::Block {
                tag: "context".into(),
                args: String::new(),
                content: "Rust GUI".into(),
            },
            ComposerPart::Text(" and also ".into()),
            ComposerPart::Block {
                tag: "task".into(),
                args: String::new(),
                content: "Find edge cases".into(),
            },
            ComposerPart::Text(" please.".into()),
        ]),
        "<role>Reviewer</role>\n<context>Rust GUI</context> and also <task>Find edge cases</task> please."
    );

    // Inline surrounding text without trailing whitespace separates cleanly.
    assert_eq!(
        serialize_composer_parts(&[
            ComposerPart::Text("Intro".into()),
            ComposerPart::Block {
                tag: "focus".into(),
                args: String::new(),
                content: "performance".into(),
            },
            ComposerPart::Text("Outro".into()),
        ]),
        "Intro\n<focus>performance</focus>\nOutro"
    );

    // Plain text only.
    assert_eq!(
        serialize_composer_parts(&[ComposerPart::Text("  hello world  ".into())]),
        "hello world"
    );
}

#[test]
fn parses_xml_semantic_cards_in_prompts_and_markdown_output() {
    // Single card, args attribute, and arbitrary numeric/word tags.
    assert_eq!(
        parse_semantic_parts("<1>First step</1>\n<orient args=\"src/acp\">Check layout</orient>", false),
        vec![
            ComposerPart::Block { tag: "1".into(), args: String::new(), content: "First step".into() },
            ComposerPart::Block { tag: "orient".into(), args: "src/acp".into(), content: "Check layout".into() },
        ]
    );

    // Escaped quotes inside args round-trip cleanly.
    let serialized = serialize_composer_parts(&[ComposerPart::Block {
        tag: "orient".into(),
        args: "target=\"composer\" & args".into(),
        content: "Body".into(),
    }]);
    assert_eq!(
        parse_semantic_parts(&serialized, false),
        vec![ComposerPart::Block {
            tag: "orient".into(),
            args: "target=\"composer\" & args".into(),
            content: "Body".into(),
        }]
    );

    // Strips single outer wrapper newlines inside tags and separator newlines around blocks.
    assert_eq!(
        parse_semantic_parts("Intro\n<orient>\nLine 1\nLine 2\n</orient>\nOutro", true),
        vec![
            ComposerPart::Text("Intro".into()),
            ComposerPart::Block { tag: "orient".into(), args: String::new(), content: "Line 1\nLine 2".into() },
            ComposerPart::Text("Outro".into()),
        ]
    );

    // Ignores tags inside inline backticks and fenced code blocks for Markdown output.
    let md = "Use `<role>text</role>` or:\n```xml\n<1>inside fence</1>\n```\n<summary>Real card</summary>";
    assert_eq!(
        parse_semantic_parts(md, true),
        vec![
            ComposerPart::Text("Use `<role>text</role>` or:\n```xml\n<1>inside fence</1>\n```".into()),
            ComposerPart::Block { tag: "summary".into(), args: String::new(), content: "Real card".into() },
        ]
    );

    // Leaves unclosed tags, generics, and HTML-with-attributes untouched.
    assert_eq!(
        parse_semantic_parts("Vec<String> and <div class=\"x\">ok</div> and <orient>streaming", true),
        vec![ComposerPart::Text(
            "Vec<String> and <div class=\"x\">ok</div> and <orient>streaming".into()
        )]
    );

    // Nested same-name tags stay balanced.
    assert_eq!(
        parse_semantic_parts("<box>a <box>b</box> c</box>", false),
        vec![ComposerPart::Block { tag: "box".into(), args: String::new(), content: "a <box>b</box> c".into() }]
    );
}

#[test]
fn semantic_block_lifecycle_splits_merges_prunes_and_clears_cleanly() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    let run_in_core = |core: &mut Core<ApproxTextEngine>, f: Box<dyn FnOnce()>| {
        let f = RefCell::new(Some(f));
        let done = Rc::new(Cell::new(false));
        let done_inner = done.clone();
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(move |_| {
                (f.borrow_mut().take().unwrap())();
                done_inner.set(true);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("rust op executes cleanly");
        assert!(done.get(), "closure panicked inside reactive runtime");
    };
    run_in_core(
        &mut core,
        Box::new(|| {
            let (owner, (composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
                create_root(|| {
                    (
                        signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                        signal(Vec::new()),
                        signal(None),
                    )
                })
            });
            let live = LiveAgent {
                owner,
                agent_name: owner.run(|| signal("Agent".into())),
                harness: "omp".into(),
                cwd: "/tmp".into(),
                client: Rc::new(RefCell::new(None)),
                generation: Rc::new(Cell::new(1)),
                entries: owner.run(|| signal(Vec::new())),
                tool_calls: Rc::new(RefCell::new(HashMap::new())),
                permission: owner.run(|| signal(None)),
                permission_queue_len: owner.run(|| signal(0)),
                permission_queue: owner.run(|| signal(Vec::new())),
                permission_cursor: owner.run(|| signal(0)),
                pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                question: owner.run(|| signal(None)),
                pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                pending_ask_input: Rc::new(RefCell::new(None)),
                turn_had_ask_tool: Rc::new(Cell::new(false)),
                turn_had_elicitation: Rc::new(Cell::new(false)),
                answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                turn_pr_refreshed: Rc::new(Cell::new(false)),
                last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                error: owner.run(|| signal(None)),
                composer_segments,
                attachments,
                queued_prompts: owner.run(|| signal(Vec::new())),
                prompt_nav: owner.run(|| signal(None)),
                supports_steering: owner.run(|| signal(false)),
                force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                submit_pulse: owner.run(|| signal((0, false))),
                pending_focus,
                last_focused_target: Rc::new(Cell::new(None)),
                next_image_num: Rc::new(Cell::new(1)),
                status: owner.run(|| signal(AgentStatus::Idle)),
                model: owner.run(|| signal(None)),
                models: owner.run(|| signal(None)),
                modes: owner.run(|| signal(None)),
                config_options: owner.run(|| signal(Vec::new())),
                plan: owner.run(|| signal(Vec::new())),
                activity_status: owner.run(|| signal(None)),
                last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
                usage: owner.run(|| signal(None)),
                applied_default_mode: Rc::new(Cell::new(false)),
                commands: owner.run(|| signal(Vec::new())),
                follow_tail: Rc::new(Cell::new(true)),
                scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
                started_at_ms: 0.0,
                wave_played: Rc::new(Cell::new(true)),
                active_todo: owner.run(|| signal(None)),
                active_todo_expanded: owner.run(|| signal(true)),
                superseded_todos: owner.run(|| signal(HashSet::new())),
                parked_walk: owner.run(|| signal(None)),
                paused_walk_badge: owner.run(|| signal(None)),
                parked_overlay: owner.run(|| signal(None)),
                parked_count: owner.run(|| signal(0)),
                pending_queue_clear: Rc::new(RefCell::new(None)),
                pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
                outage: OutageSignals::new(owner),
                mcp_auth: McpAuthSignals::new(owner),
            };

            // 1. Typing `>role ` at start creates [Block(role), Text("")], focusing role's header args.
            let initial_id = live.composer_segments.with_untracked(|s| s[0].id);
            let trig = detect_semantic_trigger(">role", ">role ", Some(5)).unwrap();
            transform_text_to_semantic_block(&live, initial_id, trig);
            let role_id = live.composer_segments.with_untracked(|s| {
                assert_eq!(s.len(), 2);
                assert!(matches!(&s[0].kind, ComposerSegmentKind::Block { tag, .. } if tag.get_untracked() == "role"));
                assert!(matches!(&s[1].kind, ComposerSegmentKind::Text { .. }));
                s[0].id
            });
            assert_eq!(
                live.pending_focus.get_untracked().map(|(_, t, off)| (t, off)),
                Some((FocusTarget { seg_id: role_id, slot: SegmentSlot::BlockArgs }, Some(0)))
            );
            live.composer_segments.with_untracked(|s| s[0].text_signal().set("You are a senior engineer.".into()));
            assert_eq!(serialize_composer(&live), "<role>You are a senior engineer.</role>");

            // Editing the tag name & adding header args works in-place without deleting the block.
            live.composer_segments.with_untracked(|s| {
                s[0].slot_signal(SegmentSlot::BlockTag).unwrap().set("persona".into());
                s[0].slot_signal(SegmentSlot::BlockArgs).unwrap().set("--concise".into());
            });
            assert_eq!(
                serialize_composer(&live),
                "<persona args=\"--concise\">You are a senior engineer.</persona>"
            );
            live.composer_segments.with_untracked(|s| {
                s[0].slot_signal(SegmentSlot::BlockTag).unwrap().set("role".into());
                s[0].slot_signal(SegmentSlot::BlockArgs).unwrap().set(String::new());
            });

            // 2. Typing `Hello >task world` in the trailing text splits around the new block.
            let trailing_id = live.composer_segments.with_untracked(|s| s[1].id);
            let trig2 = detect_semantic_trigger("Hello >taskworld", "Hello >task world", Some(11)).unwrap();
            transform_text_to_semantic_block(&live, trailing_id, trig2);
            let task_id = live.composer_segments.with_untracked(|s| {
                assert_eq!(s.len(), 4);
                assert!(matches!(&s[1].kind, ComposerSegmentKind::Text { .. }));
                assert!(matches!(&s[2].kind, ComposerSegmentKind::Block { tag, .. } if tag.get_untracked() == "task"));
                assert!(matches!(&s[3].kind, ComposerSegmentKind::Text { .. }));
                s[2].text_signal().set("Fix bug\nAdd test".into());
                s[2].id
            });
            assert_eq!(
                serialize_composer(&live),
                "<role>You are a senior engineer.</role>\nHello <task>Fix bug\nAdd test</task>\nworld"
            );

            // 3. Removing `task` merges `Hello ` and `world` back together and places caret at join.
            remove_semantic_block(&live, task_id);
            let merged_text_id = live.composer_segments.with_untracked(|s| {
                assert_eq!(s.len(), 2);
                assert_eq!(s[1].text_signal().get_untracked(), "Hello world");
                s[1].id
            });
            assert_eq!(
                live.pending_focus.get_untracked().map(|(_, t, off)| (t, off)),
                Some((FocusTarget { seg_id: merged_text_id, slot: SegmentSlot::Text }, Some(6)))
            );

            // 4. Pruning an empty non-trailing text segment removes it, while trailing stays.
            let t0_id = live.composer_segments.with_untracked(|s| s[1].id);
            let trig3 = detect_semantic_trigger("Hello world>notes", "Hello world>notes ", Some(17));
            assert!(trig3.is_none());
            let trig3 = detect_semantic_trigger("Hello >notes", "Hello >notes ", Some(12)).unwrap();
            transform_text_to_semantic_block(&live, t0_id, trig3);
            let (mid_text_id, notes_id, end_text_id) = live.composer_segments.with_untracked(|s| {
                assert_eq!(s.len(), 4);
                (s[1].id, s[2].id, s[3].id)
            });
            // Backspace in empty trailing text moves focus to preceding block without dropping trailing text.
            focus_prev_from_empty_text(&live, end_text_id);
            assert_eq!(
                live.pending_focus.get_untracked().map(|(_, t, off)| (t, off)),
                Some((FocusTarget { seg_id: notes_id, slot: SegmentSlot::BlockBody }, None))
            );
            assert_eq!(live.composer_segments.with_untracked(Vec::len), 4);

            // Clearing middle text and blurring prunes the empty middle text segment.
            live.composer_segments.with_untracked(|s| s[1].text_signal().set(String::new()));
            prune_empty_text_segment(&live, mid_text_id);
            assert_eq!(live.composer_segments.with_untracked(Vec::len), 3);
            prune_empty_text_segment(&live, end_text_id);
            assert_eq!(live.composer_segments.with_untracked(Vec::len), 3);

            // 5. Removing blocks restores the single plain text segment.
            remove_semantic_block(&live, notes_id);
            remove_semantic_block(&live, role_id);
            live.composer_segments.with_untracked(|s| {
                assert_eq!(s.len(), 1);
                assert_eq!(s[0].text_signal().get_untracked(), "");
            });

            // 6. Pulling back serialized semantic text restores editable cards (including args), and clearing resets cleanly.
            set_composer_plain_text(&live, "<1 args=\"a b\">First</1>\nHello".into(), true);
            live.composer_segments.with_untracked(|s| {
                assert_eq!(s.len(), 2);
                assert!(matches!(
                    &s[0].kind,
                    ComposerSegmentKind::Block { tag, args, content }
                        if tag.get_untracked() == "1"
                            && args.get_untracked() == "a b"
                            && content.get_untracked() == "First"
                ));
                assert_eq!(s[1].text_signal().get_untracked(), "Hello");
            });
            set_composer_plain_text(&live, "Hello world".into(), true);
            assert_eq!(composer_single_plain_text(&live).as_deref(), Some("Hello world"));
            clear_composer(&live, true);
            assert!(composer_is_empty_untracked(&live));
            assert_eq!(serialize_composer(&live), "");
            owner.dispose();
        }),
    );
}

#[test]
fn acp_pr_creation_triggers_shell_pr_refresh() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    use crate::{collapse::Collapse, settings::Settings};

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("tokio runtime");
    let _rt_guard = rt.enter();

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    let call_id = Cell::new(0_u32);
    let run_in_core = |core: &mut Core<ApproxTextEngine>, f: Box<dyn FnOnce()>| {
        let next_id = call_id.get() + 1;
        call_id.set(next_id);
        let f = RefCell::new(Some(f));
        let done = Rc::new(Cell::new(false));
        let done_inner = done.clone();
        core.apply(Op::Rust(RustOp {
            call: next_id,
            run: RustCall::Op(Box::new(move |_| {
                (f.borrow_mut().take().unwrap())();
                done_inner.set(true);
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("rust op executes cleanly");
        assert!(done.get(), "closure panicked inside reactive runtime");
    };

    let tab_id = 999_004;
    let shell_cell = Rc::new(Cell::new(None::<Shell>));
    let app_owner_cell = Rc::new(Cell::new(None::<Owner>));
    let live_cell = Rc::new(RefCell::new(None::<LiveAgent>));

    let wait_pr_seq = |core: &mut Core<ApproxTextEngine>, shell: Shell, expected: u64| {
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            core.run_component_tasks();
            let seq = Rc::new(Cell::new(0_u64));
            let seq_in = seq.clone();
            run_in_core(
                core,
                Box::new(move || {
                    seq_in.set(shell.pr_refresh.with_untracked(|m| m.get("/tmp").copied().unwrap_or(0)));
                }),
            );
            if seq.get() >= expected {
                return seq.get();
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for pr_refresh >= {expected}");
            std::thread::sleep(Duration::from_millis(15));
        }
    };

    {
        let (shell_cell, app_owner_cell, live_cell) = (shell_cell.clone(), app_owner_cell.clone(), live_cell.clone());
        run_in_core(
            &mut core,
            Box::new(move || {
                let (app_owner, shell) = create_root(|| Shell {
                    settings: signal(Settings {
                        directory: "/tmp".into(),
                        home: "/tmp".into(),
                        tabs: Vec::new(),
                        pinned: Vec::new(),
                        groups: Vec::new(),
                        group_ids: Default::default(),
                        bookmarks: Default::default(),
                        commands: Default::default(),
                        extra: Default::default(),
                    }),
                    terms: signal(Vec::new()),
                    docs: signal(Vec::new()),
                    webs: signal(Vec::new()),
                    agents: signal(Vec::new()),
                    changes: signal(Vec::new()),
                    settings_tab: signal(None),
                    columns: signal(HashMap::new()),
                    statuses: signal(HashMap::new()),
                    pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                });
                app_owner_cell.set(Some(app_owner));
                shell_cell.set(Some(shell));

                start(
                    shell,
                    tab_id,
                    "/tmp".into(),
                    "/bin/sh".into(),
                    vec!["-c".into(), "cat >/dev/null".into()],
                    "mock acp".into(),
                    None,
                );
                let live = SESSIONS
                    .with(|s| s.borrow().get(&tab_id).cloned())
                    .expect("session registered");

                app_owner.run(|| {
                    // 1. Replay while Starting must NOT trigger a PR refresh.
                    apply_event(
                        shell,
                        tab_id,
                        &live,
                        AcpEvent::ToolCall(ToolCallData {
                            id: "tc_replay".into(),
                            title: "gh pr create --fill".into(),
                            name: Some("bash".into()),
                            kind: Some("execute".into()),
                            status: ToolStatus::Completed,
                            output: "https://github.com/acme/rivet/pull/1\n".into(),
                            raw_input: Some(serde_json::json!({"command": "gh pr create --fill"})),
                            diffs: Vec::new(),
                            locations: Vec::new(),
                        }),
                    );
                    assert_eq!(shell.pr_refresh.with_untracked(|m| m.get("/tmp").copied().unwrap_or(0)), 0);

                    // 2. Live session: in-progress `gh pr create` does not trigger until Completed.
                    live.status.set(AgentStatus::Running);
                    apply_event(
                        shell,
                        tab_id,
                        &live,
                        AcpEvent::ToolCall(ToolCallData {
                            id: "tc_pr_1".into(),
                            title: "Create PR".into(),
                            name: Some("bash".into()),
                            kind: Some("execute".into()),
                            status: ToolStatus::InProgress,
                            output: String::new(),
                            raw_input: Some(serde_json::json!({"command": "gh pr create --fill"})),
                            diffs: Vec::new(),
                            locations: Vec::new(),
                        }),
                    );
                    assert!(!live.turn_pr_refreshed.get());

                    // 3. Completing `gh pr create` triggers a PR refresh immediately.
                    apply_event(
                        shell,
                        tab_id,
                        &live,
                        AcpEvent::ToolCallUpdate(crate::acp::ToolCallPatch {
                            id: "tc_pr_1".into(),
                            title: None,
                            name: None,
                            kind: None,
                            status: Some(ToolStatus::Completed),
                            output: Some("https://github.com/acme/rivet/pull/42\n".into()),
                            raw_input: None,
                            diffs: None,
                            locations: None,
                        }),
                    );
                    assert!(live.turn_pr_refreshed.get());
                });
                *live_cell.borrow_mut() = Some(live);
            }),
        );
    }

    let shell = shell_cell.get().expect("shell created");
    assert_eq!(wait_pr_seq(&mut core, shell, 1), 1);

    // 4. Read tool printing a PR URL must not refresh, while assistant text
    //    mentioning a PR URL on a new turn's TurnDone triggers a refresh.
    {
        let live = live_cell.borrow().clone().expect("live session");
        let app_owner = app_owner_cell.get().expect("app owner");
        run_in_core(
            &mut core,
            Box::new(move || {
                app_owner.run(|| {
                    apply_event(
                        shell,
                        tab_id,
                        &live,
                        AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None },
                    );
                    live.status.set(AgentStatus::Running);
                    append_user(&live, "open another PR".into());
                    apply_event(
                        shell,
                        tab_id,
                        &live,
                        AcpEvent::ToolCall(ToolCallData {
                            id: "tc_read".into(),
                            title: "Read src/web.rs".into(),
                            name: Some("read_file".into()),
                            kind: Some("read".into()),
                            status: ToolStatus::Completed,
                            output: "https://github.com/acme/rivet/pull/42/files".into(),
                            raw_input: None,
                            diffs: Vec::new(),
                            locations: Vec::new(),
                        }),
                    );
                    assert!(!live.turn_pr_refreshed.get());

                    append_assistant(&live, "Opened PR https://github.com/acme/rivet/pull/43".into());
                    apply_event(
                        shell,
                        tab_id,
                        &live,
                        AcpEvent::TurnDone { stop_reason: Some("end_turn".into()), error: None },
                    );
                });
            }),
        );
    }
    assert_eq!(wait_pr_seq(&mut core, shell, 2), 2);

    // Clean up.
    run_in_core(
        &mut core,
        Box::new(move || {
            close(tab_id);
            if let Some(owner) = app_owner_cell.take() {
                owner.dispose();
            }
        }),
    );
}

#[test]
fn agent_view_component_preserves_markdown_parts_for_live_streamed_replies() {
    use nsh_base::{h_resizable, resizable_panel};
    use nsh_core::{
        ApproxTextEngine, Core, MountItem, Op,
        element::{Root, RustCall, RustOp, ToJs},
    };
    use crate::{collapse::Collapse, settings::Settings, state::AgentTab};

    const TEST_TAB_ID: u64 = 999_891;

    thread_local! {
        static TEST_LIVE: RefCell<Option<LiveAgent>> = const { RefCell::new(None) };
        static TEST_FONT: Cell<f32> = const { Cell::new(0.0) };
    }

    #[component]
    fn TestHost() -> impl IntoElement {
        theme::provide();
        let shell = Shell {
            settings: signal(Settings {
                directory: "/tmp".into(),
                home: "/tmp".into(),
                tabs: Vec::new(),
                pinned: Vec::new(),
                groups: Vec::new(),
                group_ids: Default::default(),
                bookmarks: Default::default(),
                commands: Default::default(),
                extra: Default::default(),
            }),
            terms: signal(Vec::new()),
            docs: signal(Vec::new()),
            webs: signal(Vec::new()),
            agents: signal(vec![AgentTab {
                id: TEST_TAB_ID,
                cwd: "/tmp".into(),
                program: "omp".into(),
                args: vec!["acp".into()],
                label: "omp".into(),
                command: "omp acp".into(),
                status: AgentStatus::Idle,
                session_id: None,
                daemon_session_id: None,
                model: None,
                prompt: None,
            }]),
            changes: signal(Vec::new()),
            settings_tab: signal(None),
            columns: signal(HashMap::new()),
            statuses: signal(HashMap::new()),
            pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
            sidebar_open: signal(true),
            collapse: signal(Collapse::default()),
            collapse_tick: signal(0),
            panes_overlay: signal(false),
            focus_pending: signal(false),
            key_terminal: signal(None),
            run_id: signal(0),
        };
        provide_context(shell);
        TEST_FONT.with(|f| f.set(shell.font_size_tracked()));

        let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
            create_root(|| {
                let initial = vec![ThreadEntry {
                    key: next_key(),
                    kind: EntryKind::Assistant {
                        text: signal("First reply with `alpha`".into()),
                        streaming: signal(false),
                            turn_meta: signal(None),
                    },
                }];
                (
                    signal(initial),
                    signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                    signal(Vec::new()),
                    signal(None),
                )
            })
        });
        let live = LiveAgent {
            owner,
            agent_name: owner.run(|| signal("Agent".into())),
            harness: "omp".into(),
            cwd: "/tmp".into(),
            client: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(1)),
            entries,
            tool_calls: Rc::new(RefCell::new(HashMap::new())),
            permission: owner.run(|| signal(None)),
            permission_queue_len: owner.run(|| signal(0)),
                permission_queue: owner.run(|| signal(Vec::new())),
                permission_cursor: owner.run(|| signal(0)),
            pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
            question: owner.run(|| signal(None)),
            pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
            pending_ask_input: Rc::new(RefCell::new(None)),
            turn_had_ask_tool: Rc::new(Cell::new(false)),
            turn_had_elicitation: Rc::new(Cell::new(false)),
            answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
            pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
            turn_pr_refreshed: Rc::new(Cell::new(false)),
            last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
            error: owner.run(|| signal(None)),
            composer_segments,
            attachments,
            queued_prompts: owner.run(|| signal(Vec::new())),
            prompt_nav: owner.run(|| signal(None)),
            supports_steering: owner.run(|| signal(false)),
            force_dispatch_on_cancel: Rc::new(Cell::new(false)),
            local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
            submit_pulse: owner.run(|| signal((0, false))),
            pending_focus,
            last_focused_target: Rc::new(Cell::new(None)),
            next_image_num: Rc::new(Cell::new(1)),
            status: owner.run(|| signal(AgentStatus::Idle)),
            model: owner.run(|| signal(None)),
            models: owner.run(|| signal(None)),
            modes: owner.run(|| signal(None)),
            config_options: owner.run(|| signal(Vec::new())),
            plan: owner.run(|| signal(Vec::new())),
            activity_status: owner.run(|| signal(None)),
            last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
            usage: owner.run(|| signal(None)),
            applied_default_mode: Rc::new(Cell::new(false)),
            commands: owner.run(|| signal(Vec::new())),
            follow_tail: Rc::new(Cell::new(true)),
            scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
            started_at_ms: 0.0,
            wave_played: Rc::new(Cell::new(true)),
            active_todo: owner.run(|| signal(None)),
            active_todo_expanded: owner.run(|| signal(true)),
            superseded_todos: owner.run(|| signal(HashSet::new())),
            parked_walk: owner.run(|| signal(None)),
            paused_walk_badge: owner.run(|| signal(None)),
            parked_overlay: owner.run(|| signal(None)),
            parked_count: owner.run(|| signal(0)),
            pending_queue_clear: Rc::new(RefCell::new(None)),
            pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
            outage: OutageSignals::new(owner),
            mcp_auth: McpAuthSignals::new(owner),
        };
        SESSIONS.with(|s| s.borrow_mut().insert(TEST_TAB_ID, live.clone()));
        TEST_LIVE.with(|c| *c.borrow_mut() = Some(live));

        view().flex_1().child(
            h_resizable().flex_1().child(
                resizable_panel()
                    .min_size(px(300.0))
                    .child(each(
                        move || vec![TEST_TAB_ID],
                        |id| *id,
                        move |id, _| agent_view().tab(id.get_untracked() as u32).group(0).flex_1().into_element(),
                    )),
            ),
        )
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    core.mount_root(&Root::new::<TestHost>(|| ()));
    let batch1 = core.commit().expect("initial mount commits");

    let base_font = TEST_FONT.with(Cell::get);
    let expected_prose = base_font + 1.0;
    let expected_code = base_font;

    let find_text_sizes = |items: &[MountItem], needle: &str| -> (String, Vec<f32>) {
        items
            .iter()
            .find_map(|item| match item {
                MountItem::Text { text, .. } if text.text.contains(needle) => {
                    Some((text.text.clone(), text.spans.iter().map(|s| s.style.font_size.0).collect()))
                }
                _ => None,
            })
            .unwrap_or_else(|| panic!("expected mounted text containing {needle:?}"))
    };

    let (first_text, first_sizes) = find_text_sizes(&batch1.items, "First reply");
    assert_eq!(first_sizes, vec![expected_prose, expected_code]);
    assert!(first_text.contains('\u{fffc}'), "initial inline code should keep markdown_parts padding");

    // Append a user turn and a brand-new live-streamed assistant reply after
    // ResizablePanel has already rendered (so a new TextView component mounts).
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let live = TEST_LIVE.with(|c| c.borrow().clone().expect("live"));
            append_user(&live, "follow up".into());
            append_assistant(&live, "Second reply with `beta`".into());
            assert_eq!(live.entries.get_untracked().len(), 3);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("append_assistant succeeds");
    let batch2 = core.commit().expect("live reply commits");

    let (second_text, second_sizes) = find_text_sizes(&batch2.items, "Second reply");
    assert_eq!(
        second_sizes,
        vec![expected_prose, expected_code],
        "live-streamed reply must inherit AgentView's markdown_parts instead of TextView's 15pt/13pt defaults"
    );
    assert!(
        second_text.contains('\u{fffc}'),
        "live-streamed inline code should keep markdown_parts padding"
    );

    // Clean up session state.
    let _ = core.apply(Op::Rust(RustOp {
        call: 2,
        run: RustCall::Op(Box::new(|_| {
            close(TEST_TAB_ID);
            TEST_LIVE.with(|c| c.borrow_mut().take());
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
}

#[test]
fn agent_view_component_mounts_dot_wave_shader_with_full_bounds() {
    use nsh_core::{
        ApproxTextEngine, Core, MountItem, Op,
        element::{Root, RustCall, RustOp, ToJs},
    };
    use crate::{collapse::Collapse, settings::Settings, state::AgentTab};

    const TEST_TAB_ID: u64 = 999_892;

    thread_local! {
        static WAVE_PLAYED: RefCell<Option<Rc<Cell<bool>>>> = const { RefCell::new(None) };
    }

    #[component]
    fn TestHost() -> impl IntoElement {
        theme::provide();
        let shell = Shell {
            settings: signal(Settings {
                directory: "/tmp".into(),
                home: "/tmp".into(),
                tabs: Vec::new(),
                pinned: Vec::new(),
                groups: Vec::new(),
                group_ids: Default::default(),
                bookmarks: Default::default(),
                commands: Default::default(),
                extra: Default::default(),
            }),
            terms: signal(Vec::new()),
            docs: signal(Vec::new()),
            webs: signal(Vec::new()),
            agents: signal(vec![AgentTab {
                id: TEST_TAB_ID,
                cwd: "/tmp".into(),
                program: "omp".into(),
                args: vec!["acp".into()],
                label: "omp".into(),
                command: "omp acp".into(),
                status: AgentStatus::Starting,
                session_id: None,
                daemon_session_id: None,
                model: None,
                prompt: None,
            }]),
            changes: signal(Vec::new()),
            settings_tab: signal(None),
            columns: signal(HashMap::new()),
            statuses: signal(HashMap::new()),
            pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
            sidebar_open: signal(true),
            collapse: signal(Collapse::default()),
            collapse_tick: signal(0),
            panes_overlay: signal(false),
            focus_pending: signal(false),
            key_terminal: signal(None),
            run_id: signal(0),
        };
        provide_context(shell);

        let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
            create_root(|| {
                (
                    signal(Vec::new()),
                    signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                    signal(Vec::new()),
                    signal(None),
                )
            })
        });
        let wave_played = Rc::new(Cell::new(false));
        WAVE_PLAYED.with(|w| *w.borrow_mut() = Some(wave_played.clone()));
        let live = LiveAgent {
            owner,
            agent_name: owner.run(|| signal("Agent".into())),
            harness: "omp".into(),
            cwd: "/tmp".into(),
            client: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(1)),
            entries,
            tool_calls: Rc::new(RefCell::new(HashMap::new())),
            permission: owner.run(|| signal(None)),
            permission_queue_len: owner.run(|| signal(0)),
                permission_queue: owner.run(|| signal(Vec::new())),
                permission_cursor: owner.run(|| signal(0)),
            pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
            question: owner.run(|| signal(None)),
            pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
            pending_ask_input: Rc::new(RefCell::new(None)),
            turn_had_ask_tool: Rc::new(Cell::new(false)),
            turn_had_elicitation: Rc::new(Cell::new(false)),
            answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
            pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
            turn_pr_refreshed: Rc::new(Cell::new(false)),
            last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
            error: owner.run(|| signal(None)),
            composer_segments,
            attachments,
            queued_prompts: owner.run(|| signal(Vec::new())),
            prompt_nav: owner.run(|| signal(None)),
            supports_steering: owner.run(|| signal(false)),
            force_dispatch_on_cancel: Rc::new(Cell::new(false)),
            local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
            submit_pulse: owner.run(|| signal((0, false))),
            pending_focus,
            last_focused_target: Rc::new(Cell::new(None)),
            next_image_num: Rc::new(Cell::new(1)),
            status: owner.run(|| signal(AgentStatus::Starting)),
            model: owner.run(|| signal(None)),
            models: owner.run(|| signal(None)),
            modes: owner.run(|| signal(None)),
            config_options: owner.run(|| signal(Vec::new())),
            plan: owner.run(|| signal(Vec::new())),
            activity_status: owner.run(|| signal(None)),
            last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
            usage: owner.run(|| signal(None)),
            applied_default_mode: Rc::new(Cell::new(false)),
            commands: owner.run(|| signal(Vec::new())),
            follow_tail: Rc::new(Cell::new(true)),
            scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
            started_at_ms: nsh_core::time::unix_ms(),
            wave_played,
            active_todo: owner.run(|| signal(None)),
            active_todo_expanded: owner.run(|| signal(false)),
            superseded_todos: owner.run(|| signal(HashSet::new())),
            parked_walk: owner.run(|| signal(None)),
            paused_walk_badge: owner.run(|| signal(None)),
            parked_overlay: owner.run(|| signal(None)),
            parked_count: owner.run(|| signal(0)),
            pending_queue_clear: Rc::new(RefCell::new(None)),
            pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
            outage: OutageSignals::new(owner),
            mcp_auth: McpAuthSignals::new(owner),
        };
        SESSIONS.with(|s| s.borrow_mut().insert(TEST_TAB_ID, live));

        view().flex_1().child(agent_view().tab(TEST_TAB_ID as u32).group(0).flex_1())
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    core.mount_root(&Root::new::<TestHost>(|| ()));
    let batch = core.commit().expect("initial mount commits");

    let shader_id = batch
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Shader { id, layer: Some(_) } => Some(*id),
            _ => None,
        })
        .expect("AgentView must emit a mounted MountItem::Shader layer for the dot-wave backdrop");

    let shader_frame = batch
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Frame { id, frame } if *id == shader_id => Some(*frame),
            _ => None,
        })
        .expect("dot-wave ShaderView must receive a layout frame");
    assert!(
        (shader_frame.size.width.0 - 800.0).abs() < 1.0 && (shader_frame.size.height.0 - 600.0).abs() < 1.0,
        "dot-wave ShaderView should fill the AgentView container, got {:?}",
        shader_frame.size
    );
    assert!(
        WAVE_PLAYED.with(|w| w.borrow().as_ref().is_some_and(|flag| flag.get())),
        "initial mount of a starting ACP session should trigger the one-shot load wave"
    );

    let _ = core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            close(TEST_TAB_ID);
            WAVE_PLAYED.with(|w| w.borrow_mut().take());
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
}

#[test]
fn agent_view_focuses_composer_on_click_column_activation_and_window_focus() {
    use nsh_core::{
        ApproxTextEngine, Command, Core, EventKind, EventPayload, MountItem, Op,
        desktop::{WindowMode, WindowPlacement, WindowState},
        element::{Environment, Root, RustCall, RustOp, ToJs},
        platform::Os,
    };
    use crate::{collapse::Collapse, panes::Columns, settings::Settings, state::AgentTab};

    const TEST_TAB_ID: u64 = 999_893;
    const OTHER_TAB_ID: u64 = 999_894;

    thread_local! {
        static TEST_SHELL: RefCell<Option<Shell>> = const { RefCell::new(None) };
        static TEST_GROUPS: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
    }

    #[component]
    fn TestHost() -> impl IntoElement {
        theme::provide();
        let mut cols = Columns::default();
        cols.add(OTHER_TAB_ID, true);
        let other_group = cols.active_group;
        cols.add(TEST_TAB_ID, true);
        let acp_group = cols.active_group;
        // Start with the non-ACP column active so the ACP tab mounts inactive.
        cols.active_group = other_group;
        TEST_GROUPS.with(|g| g.set((other_group, acp_group)));

        let mut columns = HashMap::new();
        columns.insert("/tmp".to_owned(), cols);
        let shell = Shell {
            settings: signal(Settings {
                directory: "/tmp".into(),
                home: "/tmp".into(),
                tabs: Vec::new(),
                pinned: Vec::new(),
                groups: Vec::new(),
                group_ids: Default::default(),
                bookmarks: Default::default(),
                commands: Default::default(),
                extra: Default::default(),
            }),
            terms: signal(Vec::new()),
            docs: signal(Vec::new()),
            webs: signal(Vec::new()),
            agents: signal(vec![AgentTab {
                id: TEST_TAB_ID,
                cwd: "/tmp".into(),
                program: "omp".into(),
                args: vec!["acp".into()],
                label: "omp".into(),
                command: "omp acp".into(),
                status: AgentStatus::Idle,
                session_id: None,
                daemon_session_id: None,
                model: None,
                prompt: None,
            }]),
            changes: signal(Vec::new()),
            settings_tab: signal(None),
            columns: signal(columns),
            statuses: signal(HashMap::new()),
            pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
            sidebar_open: signal(true),
            collapse: signal(Collapse::default()),
            collapse_tick: signal(0),
            panes_overlay: signal(false),
            focus_pending: signal(false),
            key_terminal: signal(None),
            run_id: signal(0),
        };
        provide_context(shell);
        TEST_SHELL.with(|s| *s.borrow_mut() = Some(shell));

        let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
            create_root(|| {
                let block = ComposerSegment::new_block(Owner::current(), "role", String::new(), "reviewer".into());
                let text = ComposerSegment::new_text_in_current_owner("check this".into());
                (
                    signal(Vec::new()),
                    signal(vec![block, text]),
                    signal(Vec::new()),
                    signal(None),
                )
            })
        });
        let live = LiveAgent {
            owner,
            agent_name: owner.run(|| signal("Agent".into())),
            harness: "omp".into(),
            cwd: "/tmp".into(),
            client: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(1)),
            entries,
            tool_calls: Rc::new(RefCell::new(HashMap::new())),
            permission: owner.run(|| signal(None)),
            permission_queue_len: owner.run(|| signal(0)),
                permission_queue: owner.run(|| signal(Vec::new())),
                permission_cursor: owner.run(|| signal(0)),
            pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
            question: owner.run(|| signal(None)),
            pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
            pending_ask_input: Rc::new(RefCell::new(None)),
            turn_had_ask_tool: Rc::new(Cell::new(false)),
            turn_had_elicitation: Rc::new(Cell::new(false)),
            answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
            pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
            turn_pr_refreshed: Rc::new(Cell::new(false)),
            last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
            error: owner.run(|| signal(None)),
            composer_segments,
            attachments,
            queued_prompts: owner.run(|| signal(Vec::new())),
            prompt_nav: owner.run(|| signal(None)),
            supports_steering: owner.run(|| signal(false)),
            force_dispatch_on_cancel: Rc::new(Cell::new(false)),
            local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
            submit_pulse: owner.run(|| signal((0, false))),
            pending_focus,
            last_focused_target: Rc::new(Cell::new(None)),
            next_image_num: Rc::new(Cell::new(1)),
            status: owner.run(|| signal(AgentStatus::Idle)),
            model: owner.run(|| signal(None)),
            models: owner.run(|| signal(None)),
            modes: owner.run(|| signal(None)),
            config_options: owner.run(|| signal(Vec::new())),
            plan: owner.run(|| signal(Vec::new())),
            activity_status: owner.run(|| signal(None)),
            last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
            usage: owner.run(|| signal(None)),
            applied_default_mode: Rc::new(Cell::new(false)),
            commands: owner.run(|| signal(Vec::new())),
            follow_tail: Rc::new(Cell::new(true)),
            scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
            started_at_ms: 0.0,
            wave_played: Rc::new(Cell::new(true)),
            active_todo: owner.run(|| signal(None)),
            active_todo_expanded: owner.run(|| signal(false)),
            superseded_todos: owner.run(|| signal(HashSet::new())),
            parked_walk: owner.run(|| signal(None)),
            paused_walk_badge: owner.run(|| signal(None)),
            parked_overlay: owner.run(|| signal(None)),
            parked_count: owner.run(|| signal(0)),
            pending_queue_clear: Rc::new(RefCell::new(None)),
            pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
            outage: OutageSignals::new(owner),
            mcp_auth: McpAuthSignals::new(owner),
        };
        SESSIONS.with(|s| s.borrow_mut().insert(TEST_TAB_ID, live));

        view().flex_1().child(agent_view().tab(TEST_TAB_ID as u32).group(acp_group as u32).flex_1())
    }

    let set_window_focused = |core: &mut Core<ApproxTextEngine>, focused: bool| {
        let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(800.0), px(600.0)));
        let mut state = WindowState::new(bounds, WindowPlacement::new(WindowMode::Normal, bounds));
        state.focused = focused;
        core.set_environment(Environment {
            os: Os::MacOs,
            window_state: Some(state),
            ..Default::default()
        });
    };

    let focused_inputs = |batch: Option<&nsh_core::MountBatch>| -> Vec<u32> {
        batch
            .into_iter()
            .flat_map(|b| b.items.iter())
            .filter_map(|item| match item {
                MountItem::Command { id, command: Command::Focus } => Some(*id),
                _ => None,
            })
            .collect()
    };

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    set_window_focused(&mut core, true);
    core.mount_root(&Root::new::<TestHost>(|| ()));
    let batch1 = core.commit().expect("initial mount commits");

    let (other_group, acp_group) = TEST_GROUPS.with(Cell::get);
    let input_ids: Vec<u32> = batch1
        .items
        .iter()
        .filter_map(|item| match item {
            MountItem::Create { id, kind: nsh_core::ViewKind::Input } => Some(*id),
            _ => None,
        })
        .collect();
    assert_eq!(input_ids.len(), 4, "expected semantic block tag/args/body inputs + trailing text input");
    let block_input_id = batch1
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Input { id, config } if config.placeholder == "Write role…" => Some(*id),
            _ => None,
        })
        .expect("semantic block body input should mount");
    let text_input_id = batch1
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Input { id, config } if config.placeholder == "Continue typing or >tag…" => Some(*id),
            _ => None,
        })
        .expect("trailing text input should mount");

    // TestHost mounts a root view under ROOT_ID, and AgentView is its single child.
    let host_view_id = batch1
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Insert { parent, child, .. } if *parent == nsh_core::ROOT_ID => Some(*child),
            _ => None,
        })
        .expect("TestHost root view should be inserted under ROOT_ID");
    let agent_root_id = batch1
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Insert { parent, child, .. } if *parent == host_view_id => Some(*child),
            _ => None,
        })
        .expect("AgentView root should be inserted under TestHost root");

    // 1. Inactive ACP column must not steal focus on mount or OS window refocus.
    assert!(focused_inputs(Some(&batch1)).is_empty(), "inactive ACP tab should not emit Focus on mount");
    set_window_focused(&mut core, false);
    let _ = core.commit();
    set_window_focused(&mut core, true);
    let batch_inactive_win = core.commit();
    assert!(
        focused_inputs(batch_inactive_win.as_ref()).is_empty(),
        "OS window focus must not steal focus when another column is active"
    );

    // 2. Clicking the ACP view activates its column and focuses the trailing composer input.
    assert!(core.component_event(agent_root_id, EventKind::Press, &EventPayload::None));
    let batch_click = core.commit();
    assert!(
        focused_inputs(batch_click.as_ref()).contains(&text_input_id),
        "clicking AgentView should focus the composer input, got {:?}",
        focused_inputs(batch_click.as_ref())
    );
    let _ = core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(move |_| {
            let shell = TEST_SHELL.with(|s| s.borrow().expect("shell"));
            assert_eq!(
                shell.columns.with_untracked(|c| c.get("/tmp").map(|cols| cols.active_group)),
                Some(acp_group),
                "clicking AgentView should activate its column"
            );
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));

    // 3. Regaining OS window focus while ACP column is active focuses the composer input.
    set_window_focused(&mut core, false);
    let _ = core.commit();
    set_window_focused(&mut core, true);
    let batch_win_focus = core.commit();
    assert!(
        focused_inputs(batch_win_focus.as_ref()).contains(&text_input_id),
        "regaining OS window focus should focus the composer input, got {:?}",
        focused_inputs(batch_win_focus.as_ref())
    );

    // 4. Focusing and blurring the semantic block card remembers it as the refocus target.
    assert!(core.component_event(block_input_id, EventKind::Focus, &EventPayload::None));
    let _ = core.commit();
    assert!(core.component_event(block_input_id, EventKind::Blur, &EventPayload::None));
    let _ = core.commit();
    set_window_focused(&mut core, false);
    let _ = core.commit();
    set_window_focused(&mut core, true);
    let batch_block_refocus = core.commit();
    assert!(
        focused_inputs(batch_block_refocus.as_ref()).contains(&block_input_id),
        "regaining focus should restore focus to the last focused semantic block input, got {:?}",
        focused_inputs(batch_block_refocus.as_ref())
    );

    // 5. While panes_overlay is open, OS window focus must not steal focus; closing it restores focus.
    let _ = core.apply(Op::Rust(RustOp {
        call: 2,
        run: RustCall::Op(Box::new(|_| {
            let shell = TEST_SHELL.with(|s| s.borrow().expect("shell"));
            shell.panes_overlay.set(true);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
    let _ = core.commit();
    set_window_focused(&mut core, false);
    let _ = core.commit();
    set_window_focused(&mut core, true);
    let batch_overlay_win = core.commit();
    assert!(
        focused_inputs(batch_overlay_win.as_ref()).is_empty(),
        "OS window focus must not focus composer while panes overlay is open"
    );
    let _ = core.apply(Op::Rust(RustOp {
        call: 3,
        run: RustCall::Op(Box::new(|_| {
            let shell = TEST_SHELL.with(|s| s.borrow().expect("shell"));
            shell.panes_overlay.set(false);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
    let batch_overlay_close = core.commit();
    assert!(
        focused_inputs(batch_overlay_close.as_ref()).contains(&block_input_id),
        "closing panes overlay should focus the composer input"
    );

    // 6. Switching away to another column and back via focus_column focuses the composer input.
    let _ = core.apply(Op::Rust(RustOp {
        call: 4,
        run: RustCall::Op(Box::new(move |_| {
            let shell = TEST_SHELL.with(|s| s.borrow().expect("shell"));
            shell.focus_column(other_group);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
    let _ = core.commit();
    let _ = core.apply(Op::Rust(RustOp {
        call: 5,
        run: RustCall::Op(Box::new(move |_| {
            let shell = TEST_SHELL.with(|s| s.borrow().expect("shell"));
            shell.focus_column(acp_group);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
    let batch_col_focus = core.commit();
    assert!(
        focused_inputs(batch_col_focus.as_ref()).contains(&block_input_id),
        "activating ACP column should focus the composer input"
    );

    // Clean up session state.
    let _ = core.apply(Op::Rust(RustOp {
        call: 6,
        run: RustCall::Op(Box::new(|_| {
            close(TEST_TAB_ID);
            TEST_SHELL.with(|s| s.borrow_mut().take());
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
}

#[test]
fn parses_omp_phased_todo_output_without_duplicating_remaining_items() {
    let output = "\
Remaining items (3):
  - Run pytest, ruff, pyright for ticket-to-gherkin, uat-restate, uat-telemetry [in_progress] (Verify & Push)
  - Run repo checks (check-agent-docs, check-repo-guards, check-doc-drift, ripwire) [pending] (Verify & Push)
  - Commit, push, and reply on thread #4761488187 [pending] (Verify & Push)
Overall: 2/5 done, 3 open.
Active phase 2/2 \"Verify & Push\" (0/3).
  Implement:
- [X] Fetch `state` and `team.states` together on every `post.snapshot()` page (deleting `_state_selection`/`_next_state`/`_workflow_state`)
- [X] Add regression test for team move between comment pages and update page-2 snapshot test mocks
  Verify & Push:
- [ ] Run pytest, ruff, pyright for ticket-to-gherkin, uat-restate, uat-telemetry
- [ ] Run repo checks (check-agent-docs, check-repo-guards, check-doc-drift, ripwire)
- [ ] Commit, push, and reply on thread #4761488187";

    let snap = parse_todo_snapshot(output, None).expect("parsed OMP todo snapshot");
    assert_eq!(snap.phases.len(), 2);
    assert_eq!(snap.phases[0].title.as_deref(), Some("Implement"));
    assert_eq!(snap.phases[0].items.len(), 2);
    assert_eq!(snap.phases[0].items[0].status, TodoStatus::Completed);
    assert_eq!(snap.phases[0].items[1].status, TodoStatus::Completed);

    assert_eq!(snap.phases[1].title.as_deref(), Some("Verify & Push"));
    assert_eq!(snap.phases[1].items.len(), 3);
    // Cross-referenced `[in_progress]` from `Remaining items` upgrades `[ ]` -> `InProgress`.
    assert_eq!(snap.phases[1].items[0].status, TodoStatus::InProgress);
    assert_eq!(snap.phases[1].items[1].status, TodoStatus::Pending);
    assert!(snap.phases[1].items[1].text.contains("(check-agent-docs, check-repo-guards, check-doc-drift, ripwire)"));
    assert_eq!(snap.phases[1].items[2].status, TodoStatus::Pending);

    assert_eq!(snap.active_phase_index, Some(1));
    assert_eq!(snap.active_phase_title(), Some("Verify & Push"));
    assert_eq!(snap.overall_done, 2);
    assert_eq!(snap.overall_total, 5);
    assert_eq!(snap.overall_open, 3);
    assert_eq!(snap.footer_summary(), "2 of 5 done · 3 open · phase 2/2");

    // Also backfills a trailing phase whose body was truncated before its items.
    let truncated = "\
Remaining items (2):
  - Run pytest [in_progress] (Verify & Push)
  - Commit and push [pending] (Verify & Push)
Overall: 1/3 done, 2 open.
Active phase 2/2 \"Verify & Push\" (0/2).
  Implement:
- [X] Update snapshot fetch
  Verify & Push:";
    let snap_trunc = parse_todo_snapshot(truncated, None).expect("parsed truncated OMP todo");
    assert_eq!(snap_trunc.phases.len(), 2);
    assert_eq!(snap_trunc.phases[1].items.len(), 2);
    assert_eq!(snap_trunc.phases[1].items[0].status, TodoStatus::InProgress);
    assert_eq!(snap_trunc.phases[1].items[1].status, TodoStatus::Pending);
}

#[test]
fn parses_structured_json_todo_inputs_and_flat_checklists() {
    // Claude Code `TodoWrite` rawInput when output is a plain confirmation string.
    let claude_input = serde_json::json!({
        "todos": [
            { "content": "Inspect question card", "status": "completed" },
            { "content": "Design todo card", "status": "in_progress", "notes": "Match 15px radio rings" },
            { "content": "Run cargo test", "status": "pending" }
        ]
    });
    let snap = parse_todo_snapshot("Todos have been modified successfully.", Some(&claude_input))
        .expect("falls back to TodoWrite rawInput");
    assert_eq!(snap.phases.len(), 1);
    assert_eq!(snap.phases[0].title, None);
    assert_eq!(snap.phases[0].items.len(), 3);
    assert_eq!(snap.phases[0].items[0].status, TodoStatus::Completed);
    assert_eq!(snap.phases[0].items[1].status, TodoStatus::InProgress);
    assert_eq!(snap.phases[0].items[1].details.as_deref(), Some("Match 15px radio rings"));
    assert_eq!(snap.overall_done, 1);
    assert_eq!(snap.overall_total, 3);
    assert_eq!(snap.overall_open, 2);
    assert_eq!(snap.footer_summary(), "1 of 3 done · 2 open");

    // Codex `update_plan` rawInput with explanation.
    let codex_input = serde_json::json!({
        "explanation": "Focusing on parser coverage next",
        "plan": [
            { "step": "Add parser", "status": "completed" },
            { "step": "Add unit tests", "status": "completed" }
        ]
    });
    let plan = parse_todo_snapshot("", Some(&codex_input)).expect("parses Codex plan");
    assert!(plan.all_complete());
    assert_eq!(plan.summary_note.as_deref(), Some("Focusing on parser coverage next"));
    assert_eq!(plan.footer_summary(), "2 of 2 done · all complete");

    // OMP `todo_write` replace ops rawInput while tool is still running.
    let omp_ops = serde_json::json!({
        "ops": [
            {
                "op": "replace",
                "phases": [
                    {
                        "name": "Build",
                        "tasks": [
                            { "content": "Wire card", "status": "in_progress" },
                            { "content": "Verify tests", "status": "pending" }
                        ]
                    }
                ]
            }
        ]
    });
    let omp = parse_todo_snapshot("", Some(&omp_ops)).expect("parses OMP ops");
    assert_eq!(omp.phases[0].title.as_deref(), Some("Build"));
    assert_eq!(omp.active_item().map(|(_, i)| i.text.as_str()), Some("Wire card"));

    // Plain markdown checklist with parenthetical status.
    let md = "- [x] Done step\n- [ ] Active step (in_progress)\n- [-] Skipped step\n";
    let flat = parse_todo_snapshot(md, None).expect("parses markdown checklist");
    assert_eq!(flat.phases[0].items[0].status, TodoStatus::Completed);
    assert_eq!(flat.phases[0].items[1].status, TodoStatus::InProgress);
    assert_eq!(flat.phases[0].items[1].text, "Active step");
    assert_eq!(flat.phases[0].items[2].status, TodoStatus::Cancelled);
}

#[test]
fn latest_todo_card_expands_and_auto_collapses_previous_snapshots() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let owner = Owner::detached();
            let live = LiveAgent {
                owner,
                agent_name: owner.run(|| signal("Agent".into())),
                harness: "omp".into(),
                cwd: "/tmp".into(),
                client: Rc::new(RefCell::new(None)),
                generation: Rc::new(Cell::new(1)),
                entries: owner.run(|| signal(Vec::new())),
                tool_calls: Rc::new(RefCell::new(HashMap::new())),
                permission: owner.run(|| signal(None)),
                permission_queue_len: owner.run(|| signal(0)),
                permission_queue: owner.run(|| signal(Vec::new())),
                permission_cursor: owner.run(|| signal(0)),
                pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                question: owner.run(|| signal(None)),
                pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                pending_ask_input: Rc::new(RefCell::new(None)),
                turn_had_ask_tool: Rc::new(Cell::new(false)),
                turn_had_elicitation: Rc::new(Cell::new(false)),
                answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                turn_pr_refreshed: Rc::new(Cell::new(false)),
                last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                error: owner.run(|| signal(None)),
                composer_segments: owner.run(|| signal(Vec::new())),
                attachments: owner.run(|| signal(Vec::new())),
                queued_prompts: owner.run(|| signal(Vec::new())),
                prompt_nav: owner.run(|| signal(None)),
                supports_steering: owner.run(|| signal(false)),
                force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                submit_pulse: owner.run(|| signal((0, false))),
                pending_focus: owner.run(|| signal(None)),
                last_focused_target: Rc::new(Cell::new(None)),
                next_image_num: Rc::new(Cell::new(1)),
                status: owner.run(|| signal(AgentStatus::Running)),
                model: owner.run(|| signal(None)),
                models: owner.run(|| signal(None)),
                modes: owner.run(|| signal(None)),
                config_options: owner.run(|| signal(Vec::new())),
                plan: owner.run(|| signal(Vec::new())),
                activity_status: owner.run(|| signal(None)),
                last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
                usage: owner.run(|| signal(None)),
                applied_default_mode: Rc::new(Cell::new(false)),
                commands: owner.run(|| signal(Vec::new())),
                follow_tail: Rc::new(Cell::new(true)),
                scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
                started_at_ms: 0.0,
                wave_played: Rc::new(Cell::new(true)),
                active_todo: owner.run(|| signal(None)),
                active_todo_expanded: owner.run(|| signal(true)),
                superseded_todos: owner.run(|| signal(HashSet::new())),
                parked_walk: owner.run(|| signal(None)),
                paused_walk_badge: owner.run(|| signal(None)),
                parked_overlay: owner.run(|| signal(None)),
                parked_count: owner.run(|| signal(0)),
                pending_queue_clear: Rc::new(RefCell::new(None)),
                pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
                outage: OutageSignals::new(owner),
                mcp_auth: McpAuthSignals::new(owner),
            };

            let mk_tool = |name: &str| {
                owner.run(|| ToolSignals {
                    key: next_key(),
                    title: signal(name.to_owned()),
                    name: signal(Some(name.to_owned())),
                    kind: signal(None),
                    status: signal(ToolStatus::Completed),
                    output: signal(String::new()),
                    raw_input: signal(None),
                    diffs: signal(Vec::new()),
                    locations: signal(Vec::new()),
                    expanded: signal(false),
                    animate_in: signal(None),
                })
            };

            let todo1 = mk_tool("todo");
            live.tool_calls.borrow_mut().insert("tc_1".into(), todo1);
            reveal_tool(&live, todo1, None);
            assert!(todo1.expanded.get_untracked(), "first todo card opens expanded");

            let subagent = mk_tool("task");
            live.tool_calls.borrow_mut().insert("tc_2".into(), subagent);
            reveal_tool(&live, subagent, None);
            assert!(!subagent.expanded.get_untracked(), "non-todo cards keep default collapsed state");
            assert!(todo1.expanded.get_untracked(), "non-todo tools do not collapse active todo card");

            let todo2 = mk_tool("todo_write");
            live.tool_calls.borrow_mut().insert("tc_3".into(), todo2);
            reveal_tool(&live, todo2, None);
            assert!(!todo1.expanded.get_untracked(), "older todo card auto-collapses on newer todo");
            assert!(todo2.expanded.get_untracked(), "newest todo card opens expanded");
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("todo lifecycle test passes");
}

#[test]
fn todo_card_anchors_at_composer_until_completed_and_preserves_finished_cards() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let owner = Owner::detached();
            let live = LiveAgent {
                owner,
                agent_name: owner.run(|| signal("Agent".into())),
                harness: "omp".into(),
                cwd: "/tmp".into(),
                client: Rc::new(RefCell::new(None)),
                generation: Rc::new(Cell::new(1)),
                entries: owner.run(|| signal(Vec::new())),
                tool_calls: Rc::new(RefCell::new(HashMap::new())),
                permission: owner.run(|| signal(None)),
                permission_queue_len: owner.run(|| signal(0)),
                permission_queue: owner.run(|| signal(Vec::new())),
                permission_cursor: owner.run(|| signal(0)),
                pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                question: owner.run(|| signal(None)),
                pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                pending_ask_input: Rc::new(RefCell::new(None)),
                turn_had_ask_tool: Rc::new(Cell::new(false)),
                turn_had_elicitation: Rc::new(Cell::new(false)),
                answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                turn_pr_refreshed: Rc::new(Cell::new(false)),
                last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                error: owner.run(|| signal(None)),
                composer_segments: owner.run(|| signal(Vec::new())),
                attachments: owner.run(|| signal(Vec::new())),
                queued_prompts: owner.run(|| signal(Vec::new())),
                prompt_nav: owner.run(|| signal(None)),
                supports_steering: owner.run(|| signal(false)),
                force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                submit_pulse: owner.run(|| signal((0, false))),
                pending_focus: owner.run(|| signal(None)),
                last_focused_target: Rc::new(Cell::new(None)),
                next_image_num: Rc::new(Cell::new(1)),
                status: owner.run(|| signal(AgentStatus::Running)),
                model: owner.run(|| signal(None)),
                models: owner.run(|| signal(None)),
                modes: owner.run(|| signal(None)),
                config_options: owner.run(|| signal(Vec::new())),
                plan: owner.run(|| signal(Vec::new())),
                activity_status: owner.run(|| signal(None)),
                last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
                usage: owner.run(|| signal(None)),
                applied_default_mode: Rc::new(Cell::new(false)),
                commands: owner.run(|| signal(Vec::new())),
                follow_tail: Rc::new(Cell::new(true)),
                scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
                started_at_ms: 0.0,
                wave_played: Rc::new(Cell::new(true)),
                active_todo: owner.run(|| signal(None)),
                active_todo_expanded: owner.run(|| signal(true)),
                superseded_todos: owner.run(|| signal(HashSet::new())),
                parked_walk: owner.run(|| signal(None)),
                paused_walk_badge: owner.run(|| signal(None)),
                parked_overlay: owner.run(|| signal(None)),
                parked_count: owner.run(|| signal(0)),
                pending_queue_clear: Rc::new(RefCell::new(None)),
                pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
                outage: OutageSignals::new(owner),
                mcp_auth: McpAuthSignals::new(owner),
            };

            let mk_todo = |status: ToolStatus, out: &str| {
                owner.run(|| ToolSignals {
                    key: next_key(),
                    title: signal("todo_write".to_owned()),
                    name: signal(Some("todo_write".to_owned())),
                    kind: signal(None),
                    status: signal(status),
                    output: signal(out.to_owned()),
                    raw_input: signal(None),
                    diffs: signal(Vec::new()),
                    locations: signal(Vec::new()),
                    expanded: signal(false),
                    animate_in: signal(None),
                })
            };

            // 1. First incomplete todo anchors in composer (open by default) and hides inline.
            let todo1 = mk_todo(ToolStatus::Completed, "- [~] Build parser\n- [ ] Add tests");
            live.tool_calls.borrow_mut().insert("tc_1".into(), todo1);
            reveal_tool(&live, todo1, None);
            assert_eq!(live.active_todo.get_untracked().map(|t| t.key), Some(todo1.key));
            assert!(live.active_todo_expanded.get_untracked());
            assert!(is_todo_tool_anchored_untracked(todo1));
            assert!(is_todo_hidden_inline(todo1, live.active_todo.get_untracked(), live.superseded_todos));

            // 2. Updated incomplete todo supersedes #1, stays anchored, and preserves user collapse.
            live.active_todo_expanded.set(false);
            let todo2 = mk_todo(ToolStatus::Completed, "- [x] Build parser\n- [~] Add tests");
            live.tool_calls.borrow_mut().insert("tc_2".into(), todo2);
            reveal_tool(&live, todo2, None);
            assert_eq!(live.active_todo.get_untracked().map(|t| t.key), Some(todo2.key));
            assert!(!live.active_todo_expanded.get_untracked());
            assert!(is_todo_hidden_inline(todo1, live.active_todo.get_untracked(), live.superseded_todos));
            assert!(is_todo_hidden_inline(todo2, live.active_todo.get_untracked(), live.superseded_todos));

            // 3. A failed todo call without a snapshot must not clobber active #2.
            let failed = mk_todo(ToolStatus::Failed, "invalid schema");
            live.tool_calls.borrow_mut().insert("tc_err".into(), failed);
            reveal_tool(&live, failed, None);
            assert_eq!(live.active_todo.get_untracked().map(|t| t.key), Some(todo2.key));

            // 4. Completing all items unanchors #3 from the composer and reveals it inline.
            let todo3 = mk_todo(ToolStatus::Completed, "- [x] Build parser\n- [x] Add tests");
            live.tool_calls.borrow_mut().insert("tc_3".into(), todo3);
            reveal_tool(&live, todo3, None);
            assert_eq!(live.active_todo.get_untracked().map(|t| t.key), Some(todo3.key));
            assert!(!is_todo_tool_anchored_untracked(todo3));
            assert!(is_todo_hidden_inline(todo2, live.active_todo.get_untracked(), live.superseded_todos));
            assert!(!is_todo_hidden_inline(todo3, live.active_todo.get_untracked(), live.superseded_todos));

            // 5. Starting a fresh todo later keeps completed #3 visible inline and reopens #4 expanded.
            let todo4 = mk_todo(ToolStatus::Completed, "- [~] Ship release\n- [ ] Announce");
            live.tool_calls.borrow_mut().insert("tc_4".into(), todo4);
            reveal_tool(&live, todo4, None);
            assert_eq!(live.active_todo.get_untracked().map(|t| t.key), Some(todo4.key));
            assert!(live.active_todo_expanded.get_untracked());
            assert!(is_todo_tool_anchored_untracked(todo4));
            assert!(!is_todo_hidden_inline(todo3, live.active_todo.get_untracked(), live.superseded_todos));
            assert!(is_todo_hidden_inline(todo4, live.active_todo.get_untracked(), live.superseded_todos));

            // 6. Manually dismissing #4 unanchors it and reveals it inline.
            live.active_todo.set(None);
            assert!(!is_todo_hidden_inline(todo4, live.active_todo.get_untracked(), live.superseded_todos));

            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("anchored todo lifecycle test passes");
}

#[test]
fn answered_elicitation_does_not_reopen_same_question_after_ask_tool_completion() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let owner = Owner::detached();
            let shell = owner.run(|| Shell {
                settings: signal(crate::settings::Settings {
                    directory: "/tmp".into(),
                    home: "/tmp".into(),
                    tabs: Vec::new(),
                    pinned: Vec::new(),
                    groups: Vec::new(),
                    group_ids: Default::default(),
                    bookmarks: Default::default(),
                    commands: Default::default(),
                    extra: Default::default(),
                }),
                terms: signal(Vec::new()),
                docs: signal(Vec::new()),
                webs: signal(Vec::new()),
                agents: signal(Vec::new()),
                changes: signal(Vec::new()),
                settings_tab: signal(None),
                columns: signal(HashMap::new()),
                statuses: signal(HashMap::new()),
                pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
                sidebar_open: signal(true),
                collapse: signal(crate::collapse::Collapse::default()),
                collapse_tick: signal(0),
                panes_overlay: signal(false),
                focus_pending: signal(false),
                key_terminal: signal(None),
                run_id: signal(0),
            });
            let tab_id = 9901;
            let live = LiveAgent {
                owner,
                agent_name: owner.run(|| signal("Agent".into())),
                harness: "omp".into(),
                cwd: "/tmp".into(),
                client: Rc::new(RefCell::new(None)),
                generation: Rc::new(Cell::new(1)),
                entries: owner.run(|| signal(Vec::new())),
                tool_calls: Rc::new(RefCell::new(HashMap::new())),
                permission: owner.run(|| signal(None)),
                permission_queue_len: owner.run(|| signal(0)),
                permission_queue: owner.run(|| signal(Vec::new())),
                permission_cursor: owner.run(|| signal(0)),
                pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                question: owner.run(|| signal(None)),
                pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                pending_ask_input: Rc::new(RefCell::new(None)),
                turn_had_ask_tool: Rc::new(Cell::new(false)),
                turn_had_elicitation: Rc::new(Cell::new(false)),
                answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                turn_pr_refreshed: Rc::new(Cell::new(false)),
                last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                error: owner.run(|| signal(None)),
                composer_segments: owner.run(|| signal(Vec::new())),
                attachments: owner.run(|| signal(Vec::new())),
                queued_prompts: owner.run(|| signal(Vec::new())),
                prompt_nav: owner.run(|| signal(None)),
                supports_steering: owner.run(|| signal(false)),
                force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                submit_pulse: owner.run(|| signal((0, false))),
                pending_focus: owner.run(|| signal(None)),
                last_focused_target: Rc::new(Cell::new(None)),
                next_image_num: Rc::new(Cell::new(1)),
                status: owner.run(|| signal(AgentStatus::Running)),
                model: owner.run(|| signal(None)),
                models: owner.run(|| signal(None)),
                modes: owner.run(|| signal(None)),
                config_options: owner.run(|| signal(Vec::new())),
                plan: owner.run(|| signal(Vec::new())),
                activity_status: owner.run(|| signal(None)),
                last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
                usage: owner.run(|| signal(None)),
                applied_default_mode: Rc::new(Cell::new(false)),
                commands: owner.run(|| signal(Vec::new())),
                follow_tail: Rc::new(Cell::new(true)),
                scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
                started_at_ms: 0.0,
                wave_played: Rc::new(Cell::new(true)),
                active_todo: owner.run(|| signal(None)),
                active_todo_expanded: owner.run(|| signal(true)),
                superseded_todos: owner.run(|| signal(HashSet::new())),
                parked_walk: owner.run(|| signal(None)),
                paused_walk_badge: owner.run(|| signal(None)),
                parked_overlay: owner.run(|| signal(None)),
                parked_count: owner.run(|| signal(0)),
                pending_queue_clear: Rc::new(RefCell::new(None)),
                pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
                outage: OutageSignals::new(owner),
                mcp_auth: McpAuthSignals::new(owner),
            };

            let raw_ask_input = serde_json::json!({
                "questions": [{
                    "question": "Where should the TODO card live?",
                    "options": ["Full-width card", "Detail drawer"]
                }]
            });

            // 1. Agent starts `ask` tool with rawInput.
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::ToolCall(ToolCallData {
                    id: "tc_ask_1".into(),
                    title: "ask".into(),
                    name: Some("ask".into()),
                    kind: None,
                    status: ToolStatus::InProgress,
                    output: String::new(),
                    raw_input: Some(raw_ask_input.clone()),
                    diffs: Vec::new(),
                    locations: Vec::new(),
                }),
            );

            // 2. Agent sends interactive ACP elicitation -> question card appears once.
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::ElicitationRequest(crate::acp::ElicitationRequest {
                    request_id: serde_json::json!(101),
                    message: "Where should the TODO card live?".into(),
                    fields: vec![crate::acp::ElicitationField {
                        key: "placement".into(),
                        label: "Where should the TODO card live?".into(),
                        description: None,
                        required: true,
                        kind: ElicitationFieldKind::SingleSelect(vec![
                            crate::acp::ElicitationOption {
                                value: "card".into(),
                                label: "Full-width card".into(),
                                description: None,
                            },
                            crate::acp::ElicitationOption {
                                value: "drawer".into(),
                                label: "Detail drawer".into(),
                                description: None,
                            },
                        ]),
                    }],
                    url: None,
                }),
            );
            assert!(live.question.with_untracked(Option::is_some));

            // 3. User answers the elicitation card.
            activate_question_option(shell, tab_id, &live, 0, 0);
            assert!(live.question.with_untracked(Option::is_none));

            // 4. Agent finishes `ask` tool call and echoes `rawInput` on completion.
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::ToolCallUpdate(crate::acp::ToolCallPatch {
                    id: "tc_ask_1".into(),
                    title: None,
                    name: Some("ask".into()),
                    kind: None,
                    status: Some(ToolStatus::Completed),
                    output: Some("Answered: Full-width card".into()),
                    raw_input: Some(raw_ask_input.clone()),
                    diffs: None,
                    locations: None,
                }),
            );

            // 5. Agent emits a normal numbered summary and ends the turn.
            append_assistant(&live, "Done! Summary:\n1. Added card\n2. Added tests".into());
            apply_turn_done(shell, tab_id, &live, Some("end_turn".into()), None);
            assert!(
                live.question.with_untracked(Option::is_none),
                "completed ask tool after answered elicitation must not reopen the question card"
            );

            // 6. On a subsequent turn WITHOUT elicitation, non-interactive `ask_question` still works.
            live.status.set(AgentStatus::Running);
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::ToolCall(ToolCallData {
                    id: "tc_ask_2".into(),
                    title: "ask_question".into(),
                    name: Some("ask_question".into()),
                    kind: None,
                    status: ToolStatus::Completed,
                    output: String::new(),
                    raw_input: Some(raw_ask_input),
                    diffs: Vec::new(),
                    locations: Vec::new(),
                }),
            );
            apply_turn_done(shell, tab_id, &live, Some("end_turn".into()), None);
            assert!(
                live.question.with_untracked(Option::is_some),
                "non-elicitation ask tool fallback still opens ReplyPrompt once"
            );

            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("elicitation deduplication test passes");
}

#[test]
fn caret_edge_detection_handles_newlines_selection_and_soft_wrap() {
    assert_eq!(caret_at_segment_edges("", (0, 0), None), (true, true));
    assert_eq!(caret_at_segment_edges("hello", (2, 2), None), (true, true));
    assert_eq!(caret_at_segment_edges("hello", (1, 4), None), (false, false));
    assert_eq!(caret_at_segment_edges("line1\nline2\nline3", (3, 3), None), (true, false));
    assert_eq!(caret_at_segment_edges("line1\nline2\nline3", (8, 8), None), (false, false));
    assert_eq!(caret_at_segment_edges("line1\nline2\nline3", (14, 14), None), (false, true));
    // Soft-wrapped 2-line single paragraph (content_h = 36, line_h = 18, top_pad = 8):
    // visual line 0 (y = 8) is top-only; visual line 1 (y = 26) is bottom-only.
    assert_eq!(caret_at_segment_edges("wrapped text", (2, 2), Some((8.0, 18.0, 36.0, 8.0))), (true, false));
    assert_eq!(caret_at_segment_edges("wrapped text", (10, 10), Some((26.0, 18.0, 36.0, 8.0))), (false, true));
}

#[test]
fn keyboard_navigation_moves_across_semantic_blocks_and_queue_bar_actions() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let owner = Owner::detached();
            let shell = owner.run(|| Shell {
                settings: signal(crate::settings::Settings {
                    directory: "/tmp".into(),
                    home: "/tmp".into(),
                    tabs: Vec::new(),
                    pinned: Vec::new(),
                    groups: Vec::new(),
                    group_ids: Default::default(),
                    bookmarks: Default::default(),
                    commands: Default::default(),
                    extra: Default::default(),
                }),
                terms: signal(Vec::new()),
                docs: signal(Vec::new()),
                webs: signal(Vec::new()),
                agents: signal(Vec::new()),
                changes: signal(Vec::new()),
                settings_tab: signal(None),
                columns: signal(HashMap::new()),
                statuses: signal(HashMap::new()),
                pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
                sidebar_open: signal(true),
                collapse: signal(crate::collapse::Collapse::default()),
                collapse_tick: signal(0),
                panes_overlay: signal(false),
                focus_pending: signal(false),
                key_terminal: signal(None),
                run_id: signal(0),
            });
            let live = owner.run(|| {
                let text0 = ComposerSegment::new_text(owner, "intro".into());
                let block = ComposerSegment::new_block(owner, "role", String::new(), "reviewer".into());
                let text1 = ComposerSegment::new_text(owner, String::new());
                LiveAgent {
                    owner,
                    agent_name: signal("omp".into()),
                    harness: "omp".into(),
                    cwd: "/tmp".into(),
                    client: Rc::new(RefCell::new(None)),
                    generation: Rc::new(Cell::new(1)),
                    entries: signal(Vec::new()),
                    tool_calls: Rc::new(RefCell::new(HashMap::new())),
                    permission: signal(None),
                    permission_queue_len: signal(0),
                permission_queue: signal(Vec::new()),
                permission_cursor: signal(0),
                    pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                    question: signal(None),
                    pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                    pending_ask_input: Rc::new(RefCell::new(None)),
                    turn_had_ask_tool: Rc::new(Cell::new(false)),
                    turn_had_elicitation: Rc::new(Cell::new(false)),
                    answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                    pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                    turn_pr_refreshed: Rc::new(Cell::new(false)),
                    last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                    error: signal(None),
                    composer_segments: signal(vec![text0, block, text1]),
                    attachments: signal(Vec::new()),
                    queued_prompts: signal(Vec::new()),
                    prompt_nav: signal(None),
                    supports_steering: signal(true),
                    force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                    local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                    submit_pulse: signal((0, false)),
                    pending_focus: signal(None),
                    last_focused_target: Rc::new(Cell::new(None)),
                    next_image_num: Rc::new(Cell::new(1)),
                    status: signal(AgentStatus::Running),
                    model: signal(None),
                    models: signal(None),
                    modes: signal(None),
                    config_options: signal(Vec::new()),
                    plan: signal(Vec::new()),
                    activity_status: signal(None),
                    last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
                    usage: signal(None),
                    applied_default_mode: Rc::new(Cell::new(false)),
                    commands: signal(Vec::new()),
                    follow_tail: Rc::new(Cell::new(true)),
                    scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
                    started_at_ms: 0.0,
                    wave_played: Rc::new(Cell::new(true)),
                    active_todo: signal(None),
                    active_todo_expanded: signal(true),
                    superseded_todos: signal(HashSet::new()),
                    parked_walk: signal(None),
                    paused_walk_badge: signal(None),
                    parked_overlay: signal(None),
                    parked_count: signal(0),
                    pending_queue_clear: Rc::new(RefCell::new(None)),
                    pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
                    outage: OutageSignals::in_current_owner(),
                    mcp_auth: McpAuthSignals::in_current_owner(),
                }
            });

            let (id0, id1, id2) = live
                .composer_segments
                .with_untracked(|s| (s[0].id, s[1].id, s[2].id));

            // 1. Down from intro text moves INTO semantic block header args (caret at start).
            assert!(navigate_composer_down(&live, id0));
            assert!(matches!(
                live.pending_focus.get_untracked(),
                Some((_, FocusTarget { seg_id, slot: SegmentSlot::BlockArgs }, Some(0))) if seg_id == id1
            ));

            // 1b. Down from header args drops INTO block body; Left from args moves to editable tag.
            assert!(navigate_composer_down_target(
                &live,
                FocusTarget { seg_id: id1, slot: SegmentSlot::BlockArgs }
            ));
            assert!(matches!(
                live.pending_focus.get_untracked(),
                Some((_, FocusTarget { seg_id, slot: SegmentSlot::BlockBody }, Some(0))) if seg_id == id1
            ));
            assert!(navigate_composer_left_target(
                &live,
                FocusTarget { seg_id: id1, slot: SegmentSlot::BlockArgs }
            ));
            assert!(matches!(
                live.pending_focus.get_untracked(),
                Some((_, FocusTarget { seg_id, slot: SegmentSlot::BlockTag }, None)) if seg_id == id1
            ));
            assert!(navigate_composer_right_target(
                &live,
                FocusTarget { seg_id: id1, slot: SegmentSlot::BlockTag }
            ));
            assert!(matches!(
                live.pending_focus.get_untracked(),
                Some((_, FocusTarget { seg_id, slot: SegmentSlot::BlockArgs }, Some(0))) if seg_id == id1
            ));

            // 2. Down from semantic block body leaves block into trailing text (caret at start).
            assert!(navigate_composer_down(&live, id1));
            assert!(matches!(
                live.pending_focus.get_untracked(),
                Some((_, FocusTarget { seg_id, slot: SegmentSlot::Text }, Some(0))) if seg_id == id2
            ));

            // 3. Up from trailing text moves back INTO semantic block body (caret at end).
            assert!(navigate_composer_up(&live, id2));
            assert!(matches!(
                live.pending_focus.get_untracked(),
                Some((_, FocusTarget { seg_id, slot: SegmentSlot::BlockBody }, None)) if seg_id == id1
            ));

            // 3b. Up from semantic block body moves into header args; Up from header args moves into intro text.
            assert!(navigate_composer_up_target(
                &live,
                FocusTarget { seg_id: id1, slot: SegmentSlot::BlockBody }
            ));
            assert!(matches!(
                live.pending_focus.get_untracked(),
                Some((_, FocusTarget { seg_id, slot: SegmentSlot::BlockArgs }, None)) if seg_id == id1
            ));

            // 4. Up from semantic block header leaves block into intro text (caret at end).
            assert!(navigate_composer_up(&live, id1));
            assert!(matches!(
                live.pending_focus.get_untracked(),
                Some((_, FocusTarget { seg_id, slot: SegmentSlot::Text }, None)) if seg_id == id0
            ));

            // 5. Up from segment 0 with no queued or sent prompts does nothing.
            assert!(!navigate_composer_up(&live, id0));
            assert_eq!(live.prompt_nav.get_untracked(), None);

            // 6. Enqueue two prompts; Up from segment 0 highlights the newest (bottom-most)
            //    queued prompt with Edit selected by default so Enter edits it.
            enqueue_prompt(&live, "first queued".into(), Vec::new());
            enqueue_prompt(&live, "second queued".into(), Vec::new());
            let (q0, q1) = live.queued_prompts.with_untracked(|q| (q[0].id, q[1].id));
            assert!(navigate_composer_up(&live, id0));
            assert_eq!(
                live.prompt_nav.get_untracked(),
                Some(PromptNav::Queued { queued_id: q1, action: QueueAction::Edit })
            );
            assert_eq!(
                selected_queue_action(live.prompt_nav.get_untracked(), q1, AgentStatus::Running, true),
                Some(QueueAction::Edit)
            );

            // 7. Right cycles Edit -> Steer -> Force -> Cancel -> Edit; Left reverses.
            move_queue_action(&live, 1);
            assert_eq!(
                selected_queue_action(live.prompt_nav.get_untracked(), q1, AgentStatus::Running, true),
                Some(QueueAction::Steer)
            );
            move_queue_action(&live, 1);
            assert_eq!(
                selected_queue_action(live.prompt_nav.get_untracked(), q1, AgentStatus::Running, true),
                Some(QueueAction::Force)
            );
            move_queue_action(&live, 1);
            assert_eq!(
                selected_queue_action(live.prompt_nav.get_untracked(), q1, AgentStatus::Running, true),
                Some(QueueAction::Cancel)
            );
            move_queue_action(&live, -1);
            assert_eq!(
                selected_queue_action(live.prompt_nav.get_untracked(), q1, AgentStatus::Running, true),
                Some(QueueAction::Force)
            );

            // 8. Without steering (e.g. agy), actions are [Edit, Force, Cancel]; Idle is [Edit, Send, Cancel].
            assert_eq!(
                queue_actions_for(AgentStatus::Running, false),
                &[QueueAction::Edit, QueueAction::Force, QueueAction::Cancel]
            );
            assert_eq!(
                queue_actions_for(AgentStatus::Idle, true),
                &[QueueAction::Edit, QueueAction::Send, QueueAction::Cancel]
            );

            // 9. Activating Cancel removes the highlighted queued item and moves prompt_nav
            //    to the remaining queued item (defaulting to Edit); cancelling the last item
            //    clears prompt_nav back to None.
            move_queue_action(&live, 1); // back to Cancel on q1
            activate_prompt_nav(shell, 1, &live);
            assert_eq!(live.queued_prompts.with_untracked(Vec::len), 1);
            assert_eq!(
                live.prompt_nav.get_untracked(),
                Some(PromptNav::Queued { queued_id: q0, action: QueueAction::Edit })
            );
            move_queue_action(&live, -1); // wraps from Edit to Cancel on q0
            activate_prompt_nav(shell, 1, &live);
            assert!(live.queued_prompts.with_untracked(Vec::is_empty));
            assert_eq!(live.prompt_nav.get_untracked(), None);

            // 10. Semantic block at index 0 with no queue inserts a leading text segment on Up.
            live.composer_segments.update(|s| {
                s.remove(0);
            });
            assert!(navigate_composer_up(&live, id1));
            assert_eq!(live.composer_segments.with_untracked(Vec::len), 3);
            assert!(matches!(
                live.composer_segments.with_untracked(|s| s[0].kind.clone()),
                ComposerSegmentKind::Text { .. }
            ));

            // 11. Full vertical prompt navigation: queued prompts (bottom-to-top) ->
            //     sent user prompts in the transcript (newest-to-oldest) -> Enter edits.
            let (u0_key, u1_key) = owner.run(|| {
                let k0 = next_key();
                let k1 = next_key();
                let note_att = Attachment {
                    id: next_key(),
                    tag: "[Note: spec]".into(),
                    kind: AttachmentKind::Note {
                        name: "spec".into(),
                        content: "details".into(),
                    },
                };
                live.entries.set(vec![
                    ThreadEntry {
                        key: k0,
                        kind: EntryKind::User {
                            text: signal("first sent <ctx>alpha</ctx>".into()),
                            attachments: signal(vec![note_att]),
                            animate_in: signal(None),
                        },
                    },
                    ThreadEntry {
                        key: next_key(),
                        kind: EntryKind::Assistant {
                            text: signal("assistant reply".into()),
                            streaming: signal(false),
                            turn_meta: signal(None),
                        },
                    },
                    ThreadEntry {
                        key: k1,
                        kind: EntryKind::User {
                            text: signal("second sent".into()),
                            attachments: signal(Vec::new()),
                            animate_in: signal(None),
                        },
                    },
                ]);
                (k0, k1)
            });
            enqueue_prompt(&live, "queued one".into(), Vec::new());
            enqueue_prompt(&live, "queued two".into(), Vec::new());
            let (qa, qb) = live.queued_prompts.with_untracked(|q| (q[0].id, q[1].id));

            let leading_id = live.composer_segments.with_untracked(|s| s[0].id);
            // Up from composer enters bottom-most queued prompt (qb) with Edit selected.
            assert!(navigate_composer_up(&live, leading_id));
            assert_eq!(
                live.prompt_nav.get_untracked(),
                Some(PromptNav::Queued { queued_id: qb, action: QueueAction::Edit })
            );
            // Up -> qa -> u1 -> u0 -> stays clamped at u0.
            assert!(move_prompt_nav_vertical(&live, -1));
            assert_eq!(
                live.prompt_nav.get_untracked(),
                Some(PromptNav::Queued { queued_id: qa, action: QueueAction::Edit })
            );
            assert!(move_prompt_nav_vertical(&live, -1));
            assert_eq!(live.prompt_nav.get_untracked(), Some(PromptNav::Sent { entry_key: u1_key }));
            assert!(move_prompt_nav_vertical(&live, -1));
            assert_eq!(live.prompt_nav.get_untracked(), Some(PromptNav::Sent { entry_key: u0_key }));
            assert!(move_prompt_nav_vertical(&live, -1));
            assert_eq!(live.prompt_nav.get_untracked(), Some(PromptNav::Sent { entry_key: u0_key }));

            // Removing an unrelated queued prompt does NOT clear our sent-prompt highlight.
            remove_queued_prompt(&live, qa);
            assert_eq!(live.prompt_nav.get_untracked(), Some(PromptNav::Sent { entry_key: u0_key }));

            // Hitting Enter on highlighted sent prompt u0 pulls its text, semantic blocks,
            // and cloned attachments into the composer for editing and removes its chat bubble.
            activate_prompt_nav(shell, 1, &live);
            assert_eq!(live.prompt_nav.get_untracked(), None);
            assert_eq!(
                serialize_composer_parts(&composer_snapshot(&live)),
                "first sent <ctx>alpha</ctx>"
            );
            assert_eq!(live.attachments.with_untracked(Vec::len), 1);
            assert_eq!(live.entries.with_untracked(Vec::len), 2);
            assert!(live.entries.with_untracked(|es| es.iter().all(|e| e.key != u0_key)));

            // Re-enter Up from composer -> hits remaining queued prompt qb;
            // hitting Enter pulls qb out of the queue into the composer (replacing draft).
            let top_seg = live.composer_segments.with_untracked(|s| s[0].id);
            assert!(navigate_composer_up(&live, top_seg));
            assert_eq!(
                live.prompt_nav.get_untracked(),
                Some(PromptNav::Queued { queued_id: qb, action: QueueAction::Edit })
            );
            activate_prompt_nav(shell, 1, &live);
            assert_eq!(live.prompt_nav.get_untracked(), None);
            assert!(live.queued_prompts.with_untracked(Vec::is_empty));
            assert_eq!(serialize_composer_parts(&composer_snapshot(&live)), "queued two");
            assert!(live.attachments.with_untracked(Vec::is_empty));

            // Up now lands on u1 and stays clamped there (u0 was removed); Down exits back to composer.
            let top_seg = live.composer_segments.with_untracked(|s| s[0].id);
            assert!(navigate_composer_up(&live, top_seg));
            assert_eq!(live.prompt_nav.get_untracked(), Some(PromptNav::Sent { entry_key: u1_key }));
            assert!(move_prompt_nav_vertical(&live, -1));
            assert_eq!(live.prompt_nav.get_untracked(), Some(PromptNav::Sent { entry_key: u1_key }));
            assert!(!move_prompt_nav_vertical(&live, 1));
            assert_eq!(live.prompt_nav.get_untracked(), None);

            // Editing the last remaining sent prompt u1 removes its chat bubble as well,
            // leaving only the assistant entry and no navigable prompts left.
            let top_seg = live.composer_segments.with_untracked(|s| s[0].id);
            assert!(navigate_composer_up(&live, top_seg));
            assert_eq!(live.prompt_nav.get_untracked(), Some(PromptNav::Sent { entry_key: u1_key }));
            activate_prompt_nav(shell, 1, &live);
            assert_eq!(live.prompt_nav.get_untracked(), None);
            assert_eq!(serialize_composer_parts(&composer_snapshot(&live)), "second sent");
            assert_eq!(live.entries.with_untracked(Vec::len), 1);
            let top_seg = live.composer_segments.with_untracked(|s| s[0].id);
            assert!(!navigate_composer_up(&live, top_seg));

            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("keyboard navigation test passes");
}

#[test]
fn prompt_nav_scroll_target_keeps_highlighted_prompt_in_view() {
    // Already comfortably visible: no scroll needed.
    assert_eq!(prompt_nav_scroll_target(120.0, 48.0, 50.0, 400.0, false), None);
    // Above viewport: scrolls up to prompt_y - pad.
    assert_eq!(prompt_nav_scroll_target(40.0, 48.0, 200.0, 400.0, false), Some(16.0));
    // Near top edge: clamps to 0.
    assert_eq!(prompt_nav_scroll_target(10.0, 48.0, 200.0, 400.0, false), Some(0.0));
    // Hidden behind sticky prompt overlay: scrolls up to un-float the real bubble.
    assert_eq!(prompt_nav_scroll_target(300.0, 48.0, 310.0, 400.0, true), Some(276.0));
    // Below viewport: scrolls down so bottom edge sits pad above viewport bottom.
    assert_eq!(prompt_nav_scroll_target(520.0, 60.0, 100.0, 400.0, false), Some(204.0));
}

#[test]
fn parked_q_strict_walk_keeps_plain_questions_live_and_records_answers() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };

    let tmp_root = std::env::temp_dir().join(format!("rivet-agent-q-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_root);
    let tmp_root_run = tmp_root.clone();

    let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(move |_| {
            parked_queue::set_test_queue_root(Some(tmp_root_run.clone()));
            let owner = Owner::detached();
            let shell = owner.run(|| Shell {
                settings: signal(crate::settings::Settings {
                    directory: "/tmp".into(),
                    home: "/tmp".into(),
                    tabs: Vec::new(),
                    pinned: Vec::new(),
                    groups: Vec::new(),
                    group_ids: Default::default(),
                    bookmarks: Default::default(),
                    commands: Default::default(),
                    extra: Default::default(),
                }),
                terms: signal(Vec::new()),
                docs: signal(Vec::new()),
                webs: signal(Vec::new()),
                agents: signal(Vec::new()),
                changes: signal(Vec::new()),
                settings_tab: signal(None),
                columns: signal(HashMap::new()),
                statuses: signal(HashMap::new()),
                pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
                sidebar_open: signal(true),
                collapse: signal(crate::collapse::Collapse::default()),
                collapse_tick: signal(0),
                panes_overlay: signal(false),
                focus_pending: signal(false),
                key_terminal: signal(None),
                run_id: signal(0),
            });
            let live = owner.run(|| {
                let assistant_text = signal(
                    "Found 2 issues:\n- `src/retry.rs:42` skips timestamp write\n- stale flag in `src/flags.rs:10`"
                        .to_owned(),
                );
                LiveAgent {
                    owner,
                    agent_name: signal("Claude".into()),
                    harness: "claude".into(),
                    cwd: "/tmp".into(),
                    client: Rc::new(RefCell::new(None)),
                    generation: Rc::new(Cell::new(1)),
                    entries: signal(vec![ThreadEntry {
                        key: 1,
                        kind: EntryKind::Assistant {
                            text: assistant_text,
                            streaming: signal(false),
                            turn_meta: signal(None),
                        },
                    }]),
                    tool_calls: Rc::new(RefCell::new(HashMap::new())),
                    permission: signal(None),
                    permission_queue_len: signal(0),
                permission_queue: signal(Vec::new()),
                permission_cursor: signal(0),
                    pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                    question: signal(None),
                    pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                    pending_ask_input: Rc::new(RefCell::new(None)),
                    turn_had_ask_tool: Rc::new(Cell::new(false)),
                    turn_had_elicitation: Rc::new(Cell::new(false)),
                    answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                    pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                    turn_pr_refreshed: Rc::new(Cell::new(false)),
                    last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                    error: signal(None),
                    composer_segments: signal(vec![ComposerSegment::new_text(owner, String::new())]),
                    attachments: signal(Vec::new()),
                    queued_prompts: signal(Vec::new()),
                    prompt_nav: signal(None),
                    supports_steering: signal(false),
                    force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                    local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                    submit_pulse: signal((0, true)),
                    pending_focus: signal(None),
                    last_focused_target: Rc::new(Cell::new(None)),
                    next_image_num: Rc::new(Cell::new(1)),
                    status: signal(AgentStatus::Idle),
                    model: signal(None),
                    models: signal(None),
                    modes: signal(None),
                    config_options: signal(Vec::new()),
                    plan: signal(Vec::new()),
                    activity_status: signal(None),
                    last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
                    usage: signal(None),
                    applied_default_mode: Rc::new(Cell::new(false)),
                    commands: signal(Vec::new()),
                    follow_tail: Rc::new(Cell::new(true)),
                    scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
                    started_at_ms: 0.0,
                    wave_played: Rc::new(Cell::new(true)),
                    active_todo: signal(None),
                    active_todo_expanded: signal(true),
                    superseded_todos: signal(HashSet::new()),
                    parked_walk: signal(None),
                    paused_walk_badge: signal(None),
                    parked_overlay: signal(None),
                    parked_count: signal(0),
                    pending_queue_clear: Rc::new(RefCell::new(None)),
                    pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
                    outage: OutageSignals::in_current_owner(),
                    mcp_auth: McpAuthSignals::in_current_owner(),
                }
            });

            // 1. Bare `@rivet/q` splits the latest assistant list into a collapsed 1-at-a-time walk.
            set_composer_plain_text(&live, "@rivet/q".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            let walk = live.parked_walk.get_untracked().expect("walk started");
            assert_eq!(walk.items.len(), 2);
            assert_eq!(walk.cursor, 0);
            assert!(!walk.expanded);

            // 2. Strict mode: plain follow-up question passes through to ACP without moving cursor,
            //    auto-prepending a `<q-item>` semantic block once per cursor while leaving slash commands alone.
            set_composer_plain_text(&live, "why does retry skip the timestamp?".into(), false);
            assert!(!try_handle_parked_command(shell, 1, &live, &[]));
            assert_eq!(live.parked_walk.get_untracked().unwrap().cursor, 0);
            assert_eq!(prepend_walk_focus_if_needed(&live, "/compact".into()), "/compact");
            let first_sent = prepend_walk_focus_if_needed(&live, "why does retry skip the timestamp?".into());
            assert_eq!(
                first_sent,
                "<q-item>1/2: `src/retry.rs:42` skips timestamp write</q-item>\nwhy does retry skip the timestamp?"
            );
            assert_eq!(
                parse_semantic_parts(&first_sent, false),
                vec![
                    ComposerPart::Block {
                        tag: "q-item".into(),
                        args: String::new(),
                        content: "1/2: `src/retry.rs:42` skips timestamp write".into(),
                    },
                    ComposerPart::Text("\nwhy does retry skip the timestamp?".into()),
                ]
            );
            assert_eq!(
                prepend_walk_focus_if_needed(&live, "and on restart?".into()),
                "and on restart?"
            );

            // 3. `@rivet/q <note>` queues the item, records the answer under item 0, and advances to item 1.
            set_composer_plain_text(&live, "@rivet/q write timestamp on retry".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            assert_eq!(live.parked_count.get_untracked(), 1);
            let walk = live.parked_walk.get_untracked().expect("walk still active");
            assert_eq!(walk.cursor, 1);
            assert_eq!(
                walk.items[0].answer,
                Some(WalkAnswer::Queued("write timestamp on retry".into()))
            );
            // Advancing to item 1 emits item 1's `<q-item>` block on the next submission,
            // unless the draft already contains a `<q-item>` block (e.g., prompt pullback).
            assert_eq!(
                prepend_walk_focus_if_needed(&live, "<q-item>custom</q-item>\nquestion".into()),
                "<q-item>custom</q-item>\nquestion"
            );
            assert_eq!(
                prepend_walk_focus_if_needed(&live, "is this flag still read?".into()),
                "<q-item>2/2: stale flag in `src/flags.rs:10`</q-item>\nis this flag still read?"
            );

            // 4. `skip` marks item 1 skipped and finishes the walk with a summary notice.
            set_composer_plain_text(&live, "skip".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            assert!(live.parked_walk.get_untracked().is_none());
            assert_eq!(
                live.parked_overlay.get_untracked(),
                Some(ParkedOverlay::Notice("Done — 1 queued.".into()))
            );

            // 5. `@rivet/q list` loads the persisted item and `@rivet/q clear` asks confirmation before truncating.
            set_composer_plain_text(&live, "@rivet/q list".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            assert!(matches!(
                live.parked_overlay.get_untracked(),
                Some(ParkedOverlay::List { ref items }) if items.len() == 1
            ));
            set_composer_plain_text(&live, "@rivet/q clear".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            assert_eq!(
                live.parked_overlay.get_untracked(),
                Some(ParkedOverlay::ConfirmClear { count: 1 })
            );
            confirm_clear_parked(&live);
            assert_eq!(live.parked_count.get_untracked(), 0);

            // 6. Walk shorthands: bare `@q` enqueues current item as-is, `@q <note>` queues note, `@next` / `@skip` advance.
            set_composer_plain_text(&live, "@rivet/q\n- Fix retry in `src/retry.rs:42`\n- Clean up stale flag\n- Drop old cache".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            assert_eq!(live.parked_walk.get_untracked().unwrap().items.len(), 3);

            set_composer_plain_text(&live, "@q".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            assert_eq!(live.parked_count.get_untracked(), 1);
            let walk = live.parked_walk.get_untracked().expect("walk on item 1");
            assert_eq!(walk.cursor, 1);
            assert_eq!(
                walk.items[0].answer,
                Some(WalkAnswer::Queued("Fix retry in `src/retry.rs:42`".into()))
            );

            set_composer_plain_text(&live, "@next".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            let walk = live.parked_walk.get_untracked().expect("walk on item 2");
            assert_eq!(walk.cursor, 2);
            assert_eq!(walk.items[1].answer, Some(WalkAnswer::Skipped));

            set_composer_plain_text(&live, "@q drop legacy cache key".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            assert!(live.parked_walk.get_untracked().is_none());
            assert_eq!(live.parked_count.get_untracked(), 2);
            assert_eq!(
                live.parked_overlay.get_untracked(),
                Some(ParkedOverlay::Notice("Done — 2 queued.".into()))
            );

            // `@end` closes the walk early without clearing queued items.
            set_composer_plain_text(&live, "@rivet/q\nOnly one item".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            set_composer_plain_text(&live, "@end".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            assert!(live.parked_walk.get_untracked().is_none());
            assert_eq!(live.parked_count.get_untracked(), 2);

            // `@plan` ends the walk and queues the combined plan prompt (or notices if session exited).
            set_composer_plain_text(&live, "@rivet/q\nOnly one item".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            set_composer_plain_text(&live, "@plan".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            assert!(live.parked_walk.get_untracked().is_none());

            // `@skip` finishes a 1-item walk cleanly.
            set_composer_plain_text(&live, "@rivet/q\nOnly one item".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            set_composer_plain_text(&live, "@skip".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            assert!(live.parked_walk.get_untracked().is_none());
            assert_eq!(
                live.parked_overlay.get_untracked(),
                Some(ParkedOverlay::Notice("Done — 0 queued.".into()))
            );

            parked_queue::set_test_queue_root(None);
            let _ = std::fs::remove_dir_all(&tmp_root_run);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("parked q strict walk test passes");
}

#[test]
fn parked_q_walk_persists_across_restart_and_resumes_after_exit() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };

    let tmp_root = std::env::temp_dir().join(format!(
        "rivet-agent-q-persist-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&tmp_root);
    let tmp_root_run = tmp_root.clone();

    let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(move |_| {
            parked_queue::set_test_queue_root(Some(tmp_root_run.clone()));
            let owner = Owner::detached();
            let make_live = |cwd: &str| {
                owner.run(|| LiveAgent {
                    owner,
                    agent_name: signal("Claude".into()),
                    harness: "claude".into(),
                    cwd: cwd.into(),
                    client: Rc::new(RefCell::new(None)),
                    generation: Rc::new(Cell::new(1)),
                    entries: signal(vec![ThreadEntry {
                        key: 1,
                        kind: EntryKind::Assistant {
                            text: signal(
                                "- Fix retry in `src/retry.rs:42`\n- Drop stale flag\n- Clean up old cache".into(),
                            ),
                            streaming: signal(false),
                            turn_meta: signal(None),
                        },
                    }]),
                    tool_calls: Rc::new(RefCell::new(HashMap::new())),
                    permission: signal(None),
                    permission_queue_len: signal(0),
                permission_queue: signal(Vec::new()),
                permission_cursor: signal(0),
                    pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                    question: signal(None),
                    pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                    pending_ask_input: Rc::new(RefCell::new(None)),
                    turn_had_ask_tool: Rc::new(Cell::new(false)),
                    turn_had_elicitation: Rc::new(Cell::new(false)),
                    answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                    pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                    turn_pr_refreshed: Rc::new(Cell::new(false)),
                    last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                    error: signal(None),
                    composer_segments: signal(vec![ComposerSegment::new_text(owner, String::new())]),
                    attachments: signal(Vec::new()),
                    queued_prompts: signal(Vec::new()),
                    prompt_nav: signal(None),
                    supports_steering: signal(false),
                    force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                    local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                    submit_pulse: signal((0, true)),
                    pending_focus: signal(None),
                    last_focused_target: Rc::new(Cell::new(None)),
                    next_image_num: Rc::new(Cell::new(1)),
                    status: signal(AgentStatus::Idle),
                    model: signal(None),
                    models: signal(None),
                    modes: signal(None),
                    config_options: signal(Vec::new()),
                    plan: signal(Vec::new()),
                    activity_status: signal(None),
                    last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
                    usage: signal(None),
                    applied_default_mode: Rc::new(Cell::new(false)),
                    commands: signal(Vec::new()),
                    follow_tail: Rc::new(Cell::new(true)),
                    scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
                    started_at_ms: 0.0,
                    wave_played: Rc::new(Cell::new(true)),
                    active_todo: signal(None),
                    active_todo_expanded: signal(true),
                    superseded_todos: signal(HashSet::new()),
                    parked_walk: signal(None),
                    paused_walk_badge: signal(None),
                    parked_overlay: signal(None),
                    parked_count: signal(0),
                    pending_queue_clear: Rc::new(RefCell::new(None)),
                    pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
                    outage: OutageSignals::in_current_owner(),
                    mcp_auth: McpAuthSignals::in_current_owner(),
                })
            };
            let shell = owner.run(|| Shell {
                settings: signal(crate::settings::Settings {
                    directory: "/tmp".into(),
                    home: "/tmp".into(),
                    tabs: Vec::new(),
                    pinned: Vec::new(),
                    groups: Vec::new(),
                    group_ids: Default::default(),
                    bookmarks: Default::default(),
                    commands: Default::default(),
                    extra: Default::default(),
                }),
                terms: signal(Vec::new()),
                docs: signal(Vec::new()),
                webs: signal(Vec::new()),
                agents: signal(vec![crate::state::AgentTab {
                    id: 1,
                    cwd: "/tmp/persist-repo".into(),
                    program: "claude".into(),
                    args: Vec::new(),
                    label: "Claude".into(),
                    command: "claude".into(),
                    status: AgentStatus::Idle,
                    session_id: Some("sess-persist-1".into()),
                    daemon_session_id: Some("acp-persist-1".into()),
                    model: None,
                    prompt: None,
                }]),
                changes: signal(Vec::new()),
                settings_tab: signal(None),
                columns: signal(HashMap::new()),
                statuses: signal(HashMap::new()),
                pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
                sidebar_open: signal(true),
                collapse: signal(crate::collapse::Collapse::default()),
                collapse_tick: signal(0),
                panes_overlay: signal(false),
                focus_pending: signal(false),
                key_terminal: signal(None),
                run_id: signal(0),
            });

            let live = make_live("/tmp/persist-repo");

            // 1. Start a walk, queue item 0, advance to item 1, and mark item 1 focus sent.
            set_composer_plain_text(&live, "@rivet/q".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            set_composer_plain_text(&live, "@q write retry timestamp".into(), false);
            assert!(try_handle_parked_command(shell, 1, &live, &[]));
            let _ = prepend_walk_focus_if_needed(&live, "is this flag still used?".into());
            persist_active_walk(shell, 1, &live);

            // 2. Simulate a Rivet restart (brand new LiveAgent) while walk is active:
            //    auto-restores exact cursor, answers, and last_sent_cursor.
            let restarted = make_live("/tmp/persist-repo");
            restore_persisted_walk(shell, 1, &restarted, false);
            let restored_walk = restarted.parked_walk.get_untracked().expect("walk auto-restored");
            assert_eq!(restored_walk.cursor, 1);
            assert_eq!(restored_walk.items.len(), 3);
            assert_eq!(
                restored_walk.items[0].answer,
                Some(WalkAnswer::Queued("write retry timestamp".into()))
            );
            assert_eq!(restored_walk.last_sent_cursor, Some(1));
            assert_eq!(restarted.paused_walk_badge.get_untracked(), None);

            // 3. Exit with `@end`: pauses walk on disk and shows `resume q · 2/3` badge.
            set_composer_plain_text(&restarted, "@end".into(), false);
            assert!(try_handle_parked_command(shell, 1, &restarted, &[]));
            assert!(restarted.parked_walk.get_untracked().is_none());
            assert_eq!(restarted.paused_walk_badge.get_untracked(), Some((2, 3)));

            // 4. Restarting while paused does NOT auto-open walk, but restores the resume badge.
            let restarted_paused = make_live("/tmp/persist-repo");
            restore_persisted_walk(shell, 1, &restarted_paused, false);
            assert!(restarted_paused.parked_walk.get_untracked().is_none());
            assert_eq!(restarted_paused.paused_walk_badge.get_untracked(), Some((2, 3)));

            // 5. `@rivet/q resume` brings it back at item 2/3 and clears `last_sent_cursor`
            //    so the next message re-anchors `<q-item>`.
            set_composer_plain_text(&restarted_paused, "@rivet/q resume".into(), false);
            assert!(try_handle_parked_command(shell, 1, &restarted_paused, &[]));
            let resumed = restarted_paused.parked_walk.get_untracked().expect("walk resumed");
            assert_eq!(resumed.cursor, 1);
            assert_eq!(resumed.last_sent_cursor, None);
            assert!(!resumed.from_paste);
            assert_eq!(restarted_paused.paused_walk_badge.get_untracked(), None);

            // 6. Fresh-session Ready fallback keeps the active walk open and flips `from_paste = true`.
            apply_event(
                shell,
                1,
                &restarted_paused,
                AcpEvent::Ready {
                    session_id: "sess-fresh-fallback".into(),
                    agent_name: Some("Claude".into()),
                    model: None,
                    models: None,
                    modes: None,
                },
            );
            let after_fallback = restarted_paused
                .parked_walk
                .get_untracked()
                .expect("walk survives fresh session fallback");
            assert!(after_fallback.from_paste);
            assert_eq!(after_fallback.cursor, 1);

            // 7. Finish the remaining items: badge stays None, yet `@rivet/q resume` still
            //    reopens the completed walk expanded so the user can revisit any item.
            set_composer_plain_text(&restarted_paused, "@skip".into(), false);
            assert!(try_handle_parked_command(shell, 1, &restarted_paused, &[]));
            set_composer_plain_text(&restarted_paused, "@skip".into(), false);
            assert!(try_handle_parked_command(shell, 1, &restarted_paused, &[]));
            assert!(restarted_paused.parked_walk.get_untracked().is_none());
            assert_eq!(restarted_paused.paused_walk_badge.get_untracked(), None);

            set_composer_plain_text(&restarted_paused, "@rivet/q resume".into(), false);
            assert!(try_handle_parked_command(shell, 1, &restarted_paused, &[]));
            let reopened = restarted_paused
                .parked_walk
                .get_untracked()
                .expect("completed walk reopened");
            assert!(reopened.expanded);
            assert_eq!(reopened.items.len(), 3);

            // 8. Pause then dismiss removes the saved walk so `@rivet/q resume` reports none.
            set_composer_plain_text(&restarted_paused, "@end".into(), false);
            assert!(try_handle_parked_command(shell, 1, &restarted_paused, &[]));
            dismiss_paused_walk(shell, 1, &restarted_paused);
            // Also remove the pre-fallback entry so cwd fallback finds nothing.
            parked_queue::delete_session_walk(WalkSessionKey {
                session_id: Some("sess-persist-1"),
                daemon_session_id: Some("acp-persist-1"),
                cwd: "/tmp/persist-repo",
            });
            set_composer_plain_text(&restarted_paused, "@rivet/q resume".into(), false);
            assert!(try_handle_parked_command(shell, 1, &restarted_paused, &[]));
            assert!(restarted_paused.parked_walk.get_untracked().is_none());
            assert_eq!(
                restarted_paused.parked_overlay.get_untracked(),
                Some(ParkedOverlay::Notice("No walk to resume.".into()))
            );

            parked_queue::set_test_queue_root(None);
            let _ = std::fs::remove_dir_all(&tmp_root_run);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("parked q persistence and resume test passes");
}

#[test]
fn concurrent_permissions_queue_fifo_and_prune_on_tool_completion() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };

    let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let owner = Owner::detached();
            let tab_id = 91_u64;
            let shell = owner.run(|| Shell {
                settings: signal(crate::settings::Settings {
                    directory: "/tmp".into(),
                    home: "/tmp".into(),
                    tabs: Vec::new(),
                    pinned: Vec::new(),
                    groups: Vec::new(),
                    group_ids: Default::default(),
                    bookmarks: Default::default(),
                    commands: Default::default(),
                    extra: Default::default(),
                }),
                terms: signal(Vec::new()),
                docs: signal(Vec::new()),
                webs: signal(Vec::new()),
                agents: signal(vec![crate::state::AgentTab {
                    id: tab_id,
                    cwd: "/tmp".into(),
                    program: "omp".into(),
                    args: vec!["acp".into()],
                    label: "omp".into(),
                    command: "omp acp".into(),
                    status: AgentStatus::Running,
                    session_id: None,
                    daemon_session_id: None,
                    model: None,
                    prompt: None,
                }]),
                changes: signal(Vec::new()),
                settings_tab: signal(None),
                columns: signal(HashMap::new()),
                statuses: signal(HashMap::new()),
                pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
                sidebar_open: signal(true),
                collapse: signal(crate::collapse::Collapse::default()),
                collapse_tick: signal(0),
                panes_overlay: signal(false),
                focus_pending: signal(false),
                key_terminal: signal(None),
                run_id: signal(0),
            });
            let live = owner.run(|| LiveAgent {
                owner,
                agent_name: signal("omp".into()),
                harness: "omp".into(),
                cwd: "/tmp".into(),
                client: Rc::new(RefCell::new(None)),
                generation: Rc::new(Cell::new(1)),
                entries: signal(Vec::new()),
                tool_calls: Rc::new(RefCell::new(HashMap::new())),
                permission: signal(None),
                permission_queue_len: signal(0),
                permission_queue: signal(Vec::new()),
                permission_cursor: signal(0),
                pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                question: signal(None),
                pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                pending_ask_input: Rc::new(RefCell::new(None)),
                turn_had_ask_tool: Rc::new(Cell::new(false)),
                turn_had_elicitation: Rc::new(Cell::new(false)),
                answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                turn_pr_refreshed: Rc::new(Cell::new(false)),
                last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                error: signal(None),
                composer_segments: signal(vec![ComposerSegment::new_text(owner, String::new())]),
                attachments: signal(Vec::new()),
                queued_prompts: signal(Vec::new()),
                prompt_nav: signal(None),
                supports_steering: signal(false),
                force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                submit_pulse: signal((0, true)),
                pending_focus: signal(None),
                last_focused_target: Rc::new(Cell::new(None)),
                next_image_num: Rc::new(Cell::new(1)),
                status: signal(AgentStatus::Running),
                model: signal(None),
                models: signal(None),
                modes: signal(None),
                config_options: signal(Vec::new()),
                plan: signal(Vec::new()),
                activity_status: signal(None),
                last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
                usage: signal(None),
                applied_default_mode: Rc::new(Cell::new(false)),
                commands: signal(Vec::new()),
                follow_tail: Rc::new(Cell::new(true)),
                scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
                started_at_ms: 0.0,
                wave_played: Rc::new(Cell::new(true)),
                active_todo: signal(None),
                active_todo_expanded: signal(true),
                superseded_todos: signal(HashSet::new()),
                parked_walk: signal(None),
                paused_walk_badge: signal(None),
                parked_overlay: signal(None),
                parked_count: signal(0),
                pending_queue_clear: Rc::new(RefCell::new(None)),
                pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
                outage: OutageSignals::in_current_owner(),
                mcp_auth: McpAuthSignals::in_current_owner(),
            });

            let mk_perm = |id: u64, tc_id: &str, title: &str| PermissionRequest {
                request_id: serde_json::json!(id),
                tool_call_id: Some(tc_id.into()),
                title: title.into(),
                name: Some("bash".into()),
                kind: Some("execute".into()),
                locations: Vec::new(),
                diffs: Vec::new(),
                raw_input: None,
                detail: None,
                options: vec![PermissionOption {
                    option_id: "allow".into(),
                    name: "Allow".into(),
                    kind: "allow_once".into(),
                }],
            };

            // Three concurrent permission requests arrive back-to-back.
            apply_event(shell, tab_id, &live, AcpEvent::PermissionRequest(mk_perm(1, "tc_1", "cmd 1")));
            apply_event(shell, tab_id, &live, AcpEvent::PermissionRequest(mk_perm(2, "tc_2", "cmd 2")));
            apply_event(shell, tab_id, &live, AcpEvent::PermissionRequest(mk_perm(3, "tc_3", "cmd 3")));

            assert_eq!(live.status.get_untracked(), AgentStatus::Permission);
            assert_eq!(shell.agent(tab_id).unwrap().status, AgentStatus::Permission);
            assert_eq!(live.permission_queue_len.get_untracked(), 3);
            assert_eq!(live.permission.get_untracked().unwrap().request_id, serde_json::json!(1));

            // Superseded tool call #2 finishes as Failed -> pruned from queue without clobbering #1 or #3.
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::ToolCallUpdate(crate::acp::ToolCallPatch {
                    id: "tc_2".into(),
                    title: None,
                    name: None,
                    kind: None,
                    status: Some(ToolStatus::Failed),
                    output: Some("Permission request superseded by user steering".into()),
                    raw_input: None,
                    diffs: None,
                    locations: None,
                }),
            );
            assert_eq!(live.permission_queue_len.get_untracked(), 2);
            assert_eq!(live.permission.get_untracked().unwrap().request_id, serde_json::json!(1));
            assert_eq!(live.status.get_untracked(), AgentStatus::Permission);

            // Answering #1 advances straight to #3 and stays in Permission status.
            answer_permission(shell, tab_id, &live, Some("allow"));
            assert_eq!(live.permission_queue_len.get_untracked(), 1);
            assert_eq!(live.permission.get_untracked().unwrap().request_id, serde_json::json!(3));
            assert_eq!(live.status.get_untracked(), AgentStatus::Permission);
            assert_eq!(shell.agent(tab_id).unwrap().status, AgentStatus::Permission);

            // Answering #3 drains the queue and returns to Running.
            answer_permission(shell, tab_id, &live, Some("allow"));
            assert_eq!(live.permission_queue_len.get_untracked(), 0);
            assert!(live.permission.get_untracked().is_none());
            assert_eq!(live.status.get_untracked(), AgentStatus::Running);
            assert_eq!(shell.agent(tab_id).unwrap().status, AgentStatus::Running);

            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("concurrent permissions queue test passes");
}

#[test]
fn mixed_permission_and_parallel_elicitations_stay_in_permission_until_all_answered() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };

    let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let owner = Owner::detached();
            let tab_id = 92_u64;
            let shell = owner.run(|| Shell {
                settings: signal(crate::settings::Settings {
                    directory: "/tmp".into(),
                    home: "/tmp".into(),
                    tabs: Vec::new(),
                    pinned: Vec::new(),
                    groups: Vec::new(),
                    group_ids: Default::default(),
                    bookmarks: Default::default(),
                    commands: Default::default(),
                    extra: Default::default(),
                }),
                terms: signal(Vec::new()),
                docs: signal(Vec::new()),
                webs: signal(Vec::new()),
                agents: signal(vec![crate::state::AgentTab {
                    id: tab_id,
                    cwd: "/tmp".into(),
                    program: "omp".into(),
                    args: vec!["acp".into()],
                    label: "omp".into(),
                    command: "omp acp".into(),
                    status: AgentStatus::Running,
                    session_id: None,
                    daemon_session_id: None,
                    model: None,
                    prompt: None,
                }]),
                changes: signal(Vec::new()),
                settings_tab: signal(None),
                columns: signal(HashMap::new()),
                statuses: signal(HashMap::new()),
                pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
                sidebar_open: signal(true),
                collapse: signal(crate::collapse::Collapse::default()),
                collapse_tick: signal(0),
                panes_overlay: signal(false),
                focus_pending: signal(false),
                key_terminal: signal(None),
                run_id: signal(0),
            });
            let live = owner.run(|| LiveAgent {
                owner,
                agent_name: signal("omp".into()),
                harness: "omp".into(),
                cwd: "/tmp".into(),
                client: Rc::new(RefCell::new(None)),
                generation: Rc::new(Cell::new(1)),
                entries: signal(Vec::new()),
                tool_calls: Rc::new(RefCell::new(HashMap::new())),
                permission: signal(None),
                permission_queue_len: signal(0),
                permission_queue: signal(Vec::new()),
                permission_cursor: signal(0),
                pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                question: signal(None),
                pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                pending_ask_input: Rc::new(RefCell::new(None)),
                turn_had_ask_tool: Rc::new(Cell::new(false)),
                turn_had_elicitation: Rc::new(Cell::new(false)),
                answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                turn_pr_refreshed: Rc::new(Cell::new(false)),
                last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                error: signal(None),
                composer_segments: signal(vec![ComposerSegment::new_text(owner, String::new())]),
                attachments: signal(Vec::new()),
                queued_prompts: signal(Vec::new()),
                prompt_nav: signal(None),
                supports_steering: signal(false),
                force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                submit_pulse: signal((0, true)),
                pending_focus: signal(None),
                last_focused_target: Rc::new(Cell::new(None)),
                next_image_num: Rc::new(Cell::new(1)),
                status: signal(AgentStatus::Running),
                model: signal(None),
                models: signal(None),
                modes: signal(None),
                config_options: signal(Vec::new()),
                plan: signal(Vec::new()),
                activity_status: signal(None),
                last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
                usage: signal(None),
                applied_default_mode: Rc::new(Cell::new(false)),
                commands: signal(Vec::new()),
                follow_tail: Rc::new(Cell::new(true)),
                scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
                started_at_ms: 0.0,
                wave_played: Rc::new(Cell::new(true)),
                active_todo: signal(None),
                active_todo_expanded: signal(true),
                superseded_todos: signal(HashSet::new()),
                parked_walk: signal(None),
                paused_walk_badge: signal(None),
                parked_overlay: signal(None),
                parked_count: signal(0),
                pending_queue_clear: Rc::new(RefCell::new(None)),
                pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
                outage: OutageSignals::in_current_owner(),
                mcp_auth: McpAuthSignals::in_current_owner(),
            });

            let mk_elic = |id: u64, msg: &str| crate::acp::ElicitationRequest {
                request_id: serde_json::json!(id),
                message: msg.into(),
                fields: vec![crate::acp::ElicitationField {
                    key: "confirm".into(),
                    label: msg.into(),
                    description: None,
                    required: true,
                    kind: ElicitationFieldKind::Boolean,
                }],
                url: None,
            };

            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::PermissionRequest(PermissionRequest {
                    request_id: serde_json::json!(10),
                    tool_call_id: Some("tc_p".into()),
                    title: "run cmd".into(),
                    name: Some("bash".into()),
                    kind: Some("execute".into()),
                    locations: Vec::new(),
                    diffs: Vec::new(),
                    raw_input: None,
                    detail: None,
                    options: vec![PermissionOption {
                        option_id: "allow".into(),
                        name: "Allow".into(),
                        kind: "allow_once".into(),
                    }],
                }),
            );
            apply_event(shell, tab_id, &live, AcpEvent::ElicitationRequest(mk_elic(20, "First?")));
            apply_event(shell, tab_id, &live, AcpEvent::ElicitationRequest(mk_elic(21, "Second?")));

            // Answering the permission must keep Permission status while elicitations remain.
            answer_permission(shell, tab_id, &live, Some("allow"));
            assert!(live.permission.get_untracked().is_none());
            assert_eq!(live.status.get_untracked(), AgentStatus::Permission);
            assert_eq!(
                live.question.get_untracked().unwrap().source,
                QuestionSource::Elicitation { request_id: serde_json::json!(20) }
            );

            // Submitting elicitation 20 advances to elicitation 21 and stays in Permission status.
            submit_question_prompt(shell, tab_id, &live);
            assert_eq!(live.status.get_untracked(), AgentStatus::Permission);
            assert_eq!(
                live.question.get_untracked().unwrap().source,
                QuestionSource::Elicitation { request_id: serde_json::json!(21) }
            );

            // Dismissing elicitation 21 drains the last pending interaction -> Running.
            dismiss_question(shell, tab_id, &live);
            assert!(live.question.get_untracked().is_none());
            assert_eq!(live.status.get_untracked(), AgentStatus::Running);
            assert_eq!(shell.agent(tab_id).unwrap().status, AgentStatus::Running);

            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("mixed permission and parallel elicitations test passes");
}

#[test]
fn rivet_commands_parse_and_autocomplete_apart_from_harness_slash_commands() {
    assert_eq!(parse_session_command("@rivet/mcp"), Some(SessionCommand::Mcp));
    assert_eq!(parse_session_command("  @RIVET/MCP \n"), Some(SessionCommand::Mcp));
    assert_eq!(parse_session_command("@rivet/reload"), Some(SessionCommand::Reload));
    assert_eq!(parse_session_command("  @RIVET/Resume \n"), Some(SessionCommand::Resume));
    assert_eq!(parse_session_command("@rivet/continue"), Some(SessionCommand::Continue));
    assert_eq!(
        parse_session_command("@rivet/mcp add the x mcp"),
        Some(SessionCommand::McpAction(McpChatCommand::AskAgent {
            request: "add the x mcp".into(),
        }))
    );
    assert_eq!(parse_session_command("@rivet/tack"), Some(SessionCommand::Tack { instructions: None }));
    assert_eq!(parse_session_command("  @RIVET/TACK \n"), Some(SessionCommand::Tack { instructions: None }));
    assert_eq!(
        parse_session_command("@rivet/tack create the linear tickets"),
        Some(SessionCommand::Tack {
            instructions: Some("create the linear tickets".into()),
        })
    );
    assert_eq!(parse_session_command("@rivet/tackle"), None);
    assert_eq!(parse_session_command("@rivet/reload now"), None);
    assert_eq!(parse_session_command("/reload"), None);
    assert_eq!(parse_session_command("please @rivet/reload"), None);

    let server = vec![SlashCommand {
        name: "reload".into(),
        description: "server reload".into(),
        hint: None,
    }];
    // `/` lists only the harness's own commands.
    let slash = slash_suggestions("/rel", 4, &server, false).expect("harness /reload");
    assert_eq!(slash.items.iter().map(|i| i.insert.as_str()).collect::<Vec<_>>(), ["/reload"]);
    assert!(slash_suggestions("/q", 2, &server, false).is_none());

    // `@`, `@riv`, and `@rivet/` list Rivet's commands; `@rivet/res` narrows them.
    for typed in ["@", "@riv", "@rivet/"] {
        let m = slash_suggestions(typed, typed.len(), &server, false).expect(typed);
        assert!(m.items.iter().all(|i| i.insert.starts_with("@rivet/")), "{typed}");
        assert!(m.items.iter().any(|i| i.name == "mcp"), "{typed}");
        assert!(m.items.iter().any(|i| i.name == "tack"), "{typed}");
        assert!(m.items.iter().any(|i| i.name == "resume"), "{typed}");
        assert!(!m.items.iter().any(|i| i.name == "end"), "{typed}");
    }
    let mcp_menu = slash_suggestions("@rivet/m", 8, &server, false).unwrap();
    assert_eq!(mcp_menu.items[0].insert, "@rivet/mcp");
    let exact_mcp = slash_suggestions("@rivet/mcp", 10, &server, false).unwrap();
    assert!(slash_menu_matches_exact("@rivet/mcp", 10, &exact_mcp, &exact_mcp.items[0]));
    let m = slash_suggestions("@rivet/res", 10, &server, false).unwrap();
    assert_eq!(m.items[0].insert, "@rivet/resume");
    assert!(!slash_menu_matches_exact("@rivet/res", 10, &m, &m.items[0]));
    let exact_resume = slash_suggestions("@rivet/resume", 13, &server, false).unwrap();
    assert!(slash_menu_matches_exact("@rivet/resume", 13, &exact_resume, &exact_resume.items[0]));
    let padded_resume = slash_suggestions("  @rivet/resume", 15, &server, false).unwrap();
    assert!(slash_menu_matches_exact("  @rivet/resume", 15, &padded_resume, &padded_resume.items[0]));
    let exact_q = slash_suggestions("@rivet/q", 8, &server, false).unwrap();
    assert_eq!(exact_q.items[0].insert, "@rivet/q ");
    assert!(slash_menu_matches_exact("@rivet/q", 8, &exact_q, &exact_q.items[0]));
    let exact_tack = slash_suggestions("@rivet/tack", 11, &server, false).unwrap();
    assert_eq!(exact_tack.items[0].insert, "@rivet/tack ");
    assert!(slash_menu_matches_exact("@rivet/tack", 11, &exact_tack, &exact_tack.items[0]));
    assert!(!slash_menu_matches_exact("/rel", 4, &slash, &slash.items[0]));
    let exact_slash = slash_suggestions("/reload", 7, &server, false).unwrap();
    assert!(slash_menu_matches_exact("/reload", 7, &exact_slash, &exact_slash.items[0]));
    let walk = slash_suggestions("@rivet/", 7, &server, true).unwrap();
    assert!(walk.items.iter().any(|i| i.name == "end"));
    let walk_at = slash_suggestions("@", 1, &server, true).unwrap();
    assert_eq!(
        walk_at.items.iter().take(5).map(|i| i.insert.as_str()).collect::<Vec<_>>(),
        ["@q ", "@skip", "@next", "@plan", "@end"]
    );
    let walk_q = slash_suggestions("@q", 2, &server, true).unwrap();
    assert_eq!(walk_q.items.iter().map(|i| i.insert.as_str()).collect::<Vec<_>>(), ["@q "]);
    assert!(slash_menu_matches_exact("@q", 2, &walk_q, &walk_q.items[0]));
    let walk_skip = slash_suggestions("@sk", 3, &server, true).unwrap();
    assert_eq!(walk_skip.items.iter().map(|i| i.insert.as_str()).collect::<Vec<_>>(), ["@skip"]);
    let walk_next = slash_suggestions("@ne", 3, &server, true).unwrap();
    assert_eq!(walk_next.items.iter().map(|i| i.insert.as_str()).collect::<Vec<_>>(), ["@next"]);
    let walk_plan = slash_suggestions("@pl", 3, &server, true).unwrap();
    assert_eq!(walk_plan.items.iter().map(|i| i.insert.as_str()).collect::<Vec<_>>(), ["@plan"]);
    let walk_end = slash_suggestions("@en", 3, &server, true).unwrap();
    assert_eq!(walk_end.items.iter().map(|i| i.insert.as_str()).collect::<Vec<_>>(), ["@end"]);
    assert!(slash_suggestions("@note", 5, &server, true).is_none());
    assert!(slash_suggestions("@q", 2, &server, false).is_none());
    assert!(slash_suggestions("@skip", 5, &server, false).is_none());
    assert!(slash_suggestions("@next", 5, &server, false).is_none());
    assert!(slash_suggestions("@plan", 5, &server, false).is_none());
    assert!(slash_suggestions("@end", 4, &server, false).is_none());
    assert!(slash_suggestions("@alice", 6, &server, false).is_none());
}

#[test]
fn tack_prompt_omits_linear_by_default_and_forwards_custom_instructions() {
    let bare = build_tack_agent_prompt(Some("/repo/rivet"), None);
    assert!(bare.starts_with("[Rivet tack] Tack the planned split"));
    assert!(bare.contains("- Repo `cwd`: `/repo/rivet`."));
    assert!(bare.contains("Do NOT create Linear tickets"));
    assert!(bare.contains("`tack` tool"));
    assert!(bare.contains("`saveGroupMemory`"));

    let with_linear = build_tack_agent_prompt(None, Some("  create the linear tickets  "));
    assert!(with_linear.starts_with("[Rivet tack] create the linear tickets\n\n"));
    assert!(!with_linear.contains("Repo `cwd`:"));
    assert!(with_linear.contains("parent ticket and each sub-issue"));
}

#[test]
fn leading_command_span_marks_harness_and_rivet_commands() {
    assert_eq!(leading_command_span("/model gpt"), Some((0, 6, false)));
    assert_eq!(leading_command_span("  @rivet/q fix retry"), Some((2, 10, true)));
    assert_eq!(leading_command_span("@RIVET/resume"), Some((0, 13, true)));
    assert_eq!(leading_command_span("@rivet/"), None);
    assert_eq!(leading_command_span("/"), None);
    assert_eq!(leading_command_span("@alice hi"), None);
    assert_eq!(leading_command_span("ask @rivet/reload"), None);
    assert_eq!(leading_command_span_in("@q fix retry", false), None);
    assert_eq!(leading_command_span_in("@q fix retry", true), Some((0, 2, CommandSpanTone::Rivet)));
    assert_eq!(leading_command_span_in("  @Q", true), Some((2, 4, CommandSpanTone::Rivet)));
    assert_eq!(leading_command_span_in("@query", true), None);
    assert_eq!(leading_command_span_in("@skip", true), Some((0, 5, CommandSpanTone::WalkSkip)));
    assert_eq!(leading_command_span_in("@next", true), Some((0, 5, CommandSpanTone::WalkSkip)));
    assert_eq!(leading_command_span_in("@plan", true), Some((0, 5, CommandSpanTone::WalkPlan)));
    assert_eq!(leading_command_span_in("@end", true), Some((0, 4, CommandSpanTone::WalkEnd)));
    assert_eq!(leading_command_span_in("@skip extra", true), None);
    assert_eq!(leading_command_span_in("@plan extra", true), None);
    assert_eq!(leading_command_span_in("@end extra", true), None);
    assert_eq!(leading_command_span_in("@skip", false), None);
    assert_eq!(leading_command_span_in("@plan", false), None);
    assert_eq!(leading_command_span_in("@end", false), None);
}

#[test]
fn reload_command_restarts_session_with_updated_mcp_json_and_replays_without_duplicates() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };

    let tmp_dir = std::env::temp_dir().join(format!("rivet-agent-reload-test-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp_dir);
    std::fs::create_dir_all(&tmp_dir).unwrap();
    let mcp_path = tmp_dir.join("mcp.json");
    let log_path = tmp_dir.join("acp.log");
    std::fs::write(&mcp_path, "{\n  \"mcpServers\": {}\n}\n").unwrap();

    let script = format!(
        r#"
log="{log}"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1,"agentInfo":{{"name":"mock-acp","title":"Mock ACP","version":"0.1"}},"agentCapabilities":{{"loadSession":true,"mcpCapabilities":{{"http":true}}}}}}}}'
  ;;
*'"method":"session/new"'*)
  printf '%s\n' "$line" >> "$log"
  printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"sess_reload_1"}}}}'
  ;;
*'"method":"session/load"'*)
  printf '%s\n' "$line" >> "$log"
  printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"user_message_chunk","content":{{"type":"text","text":"replayed question"}}}}}}}}'
  printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"replayed answer"}}}}}}}}'
  printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{}}}}'
  ;;
  esac
done
"#,
        log = log_path.display()
    );

    let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
    let tab_id: u64 = 99210;
    let shell_holder: Rc<RefCell<Option<Shell>>> = Rc::new(RefCell::new(None));
    let owner_holder: Rc<RefCell<Option<Owner>>> = Rc::new(RefCell::new(None));

    let mcp_path_start = mcp_path.clone();
    let script_start = script.clone();
    let shell_out = shell_holder.clone();
    let owner_out = owner_holder.clone();
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(move |_| {
            TEST_MCP_CONFIG_PATH.with(|p| *p.borrow_mut() = Some(mcp_path_start));
            let owner = Owner::detached();
            let shell = owner.run(|| Shell {
                settings: signal(crate::settings::Settings {
                    directory: "/tmp".into(),
                    home: "/tmp".into(),
                    tabs: Vec::new(),
                    pinned: Vec::new(),
                    groups: Vec::new(),
                    group_ids: std::collections::BTreeMap::new(),
                    bookmarks: std::collections::BTreeMap::new(),
                    commands: std::collections::BTreeMap::new(),
                    extra: serde_json::Map::new(),
                }),
                terms: signal(Vec::new()),
                docs: signal(Vec::new()),
                webs: signal(Vec::new()),
                agents: signal(vec![crate::state::AgentTab {
                    id: tab_id,
                    cwd: "/tmp".into(),
                    program: "/bin/sh".into(),
                    args: vec!["-c".into(), script_start.clone()],
                    label: "mock".into(),
                    command: "mock".into(),
                    status: AgentStatus::Starting,
                    session_id: None,
                    daemon_session_id: None,
                    model: None,
                    prompt: None,
                }]),
                changes: signal(Vec::new()),
                settings_tab: signal(None),
                columns: signal(std::collections::HashMap::new()),
                statuses: signal(std::collections::HashMap::new()),
                pr_refresh: signal(std::collections::HashMap::new()),
            file_refresh: signal(std::collections::HashMap::new()),
            changes_refresh: signal(std::collections::HashMap::new()),
                sidebar_open: signal(false),
                collapse: signal(crate::collapse::Collapse::default()),
                collapse_tick: signal(0),
                panes_overlay: signal(false),
                focus_pending: signal(false),
                key_terminal: signal(None),
                run_id: signal(0),
            });
            start(
                shell,
                tab_id,
                "/tmp".into(),
                "/bin/sh".into(),
                vec!["-c".into(), script_start],
                "mock".into(),
                None,
            );
            *shell_out.borrow_mut() = Some(shell);
            *owner_out.borrow_mut() = Some(owner);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("starts mock ACP tab");

    let wait_idle = |core: &mut Core<ApproxTextEngine>, call_base: u32| {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        let mut n = 0_u32;
        loop {
            core.run_component_tasks();
            let ready = Rc::new(Cell::new(false));
            let ready_out = ready.clone();
            core.apply(Op::Rust(RustOp {
                call: call_base + n,
                run: RustCall::Op(Box::new(move |_| {
                    let st = SESSIONS.with(|s| {
                        s.borrow()
                            .get(&tab_id)
                            .map(|l| l.status.get_untracked())
                    });
                    ready_out.set(st == Some(AgentStatus::Idle));
                    Ok(Box::new(()) as Box<dyn ToJs>)
                })),
            }))
            .unwrap();
            if ready.get() {
                return;
            }
            assert!(std::time::Instant::now() < deadline, "timed out waiting for Idle");
            std::thread::sleep(std::time::Duration::from_millis(15));
            n += 1;
        }
    };

    wait_idle(&mut core, 100);

    // Verify initial session/new saw only built-in rivet (not context7).
    let first_log = std::fs::read_to_string(&log_path).unwrap();
    assert!(first_log.contains("\"method\":\"session/new\""), "got: {first_log}");
    assert!(!first_log.contains("context7"), "got: {first_log}");

    // Add a new MCP server to mcp.json, seed an existing transcript entry, and run `@rivet/reload`.
    std::fs::write(
        &mcp_path,
        r#"{
  "mcpServers": {
"context7": {
  "command": "npx",
  "args": ["-y", "@upstash/context7-mcp"]
}
  }
}"#,
    )
    .unwrap();

    let shell_for_reload = shell_holder.borrow().unwrap();
    core.apply(Op::Rust(RustOp {
        call: 500,
        run: RustCall::Op(Box::new(move |_| {
            let live = SESSIONS.with(|s| s.borrow().get(&tab_id).cloned()).unwrap();
            append_user(&live, "old stale prompt".into());
            append_assistant(&live, "old stale reply".into());
            assert_eq!(live.entries.with_untracked(Vec::len), 2);
            // `@rivet/mcp` opens the MCP overlay in place without sending a prompt.
            set_composer_plain_text(&live, "@rivet/mcp".into(), false);
            send_draft(shell_for_reload, tab_id, &live);
            assert!(composer_strictly_empty(live.composer_segments));
            assert_eq!(live.parked_overlay.get_untracked(), Some(ParkedOverlay::Mcp));
            assert_eq!(live.entries.with_untracked(Vec::len), 2);

            set_composer_plain_text(&live, "@rivet/reload".into(), false);
            send_draft(shell_for_reload, tab_id, &live);
            assert!(composer_strictly_empty(live.composer_segments));
            assert_eq!(live.status.get_untracked(), AgentStatus::Starting);
            assert_eq!(
                live.parked_overlay.get_untracked(),
                Some(ParkedOverlay::Notice("Reloading session…".into()))
            );
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("triggers @rivet/reload");

    wait_idle(&mut core, 600);

    // Verify reloaded session used session/load with the new MCP server and replaced entries cleanly.
    let full_log = std::fs::read_to_string(&log_path).unwrap();
    let lines: Vec<&str> = full_log.lines().collect();
    assert_eq!(lines.len(), 2, "expected session/new then session/load, got: {full_log}");
    assert!(lines[1].contains("\"method\":\"session/load\""), "got: {}", lines[1]);
    assert!(lines[1].contains("\"sessionId\":\"sess_reload_1\""), "got: {}", lines[1]);
    assert!(lines[1].contains("\"name\":\"context7\""), "got: {}", lines[1]);

    core.apply(Op::Rust(RustOp {
        call: 900,
        run: RustCall::Op(Box::new(move |_| {
            let live = SESSIONS.with(|s| s.borrow().get(&tab_id).cloned()).unwrap();
            let entries: Vec<String> = live.entries.with_untracked(|list| {
                list.iter()
                    .map(|e| match e.kind {
                        EntryKind::User { text, .. } => format!("U:{}", text.get_untracked()),
                        EntryKind::Assistant { text, .. } => format!("A:{}", text.get_untracked()),
                        _ => "OTHER".into(),
                    })
                    .collect()
            });
            assert_eq!(entries, vec!["U:replayed question", "A:replayed answer"]);
            assert_eq!(
                live.parked_overlay.get_untracked(),
                Some(ParkedOverlay::Notice("Reloaded session (2 MCP servers)".into()))
            );
            close(tab_id);
            TEST_MCP_CONFIG_PATH.with(|p| *p.borrow_mut() = None);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("verifies reload state");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn mcp_overlay_items_filtering_and_primary_actions() {
    use crate::acp::McpServerConfig;
    use crate::mcp::config::ConfiguredMcpServer;
    use crate::mcp::oauth::{McpAuthStatus, McpOAuthConfig};

    let rivet_cfg = McpServerConfig::Http {
        name: "rivet".into(),
        url: "http://127.0.0.1:41779/mcp?tab=1".into(),
        headers: Vec::new(),
    };
    let linear_old = McpServerConfig::Http {
        name: "linear".into(),
        url: "https://mcp.linear.app/mcp".into(),
        headers: vec![("Authorization".into(), "Bearer old".into())],
    };
    let linear_new = McpServerConfig::Http {
        name: "linear".into(),
        url: "https://mcp.linear.app/mcp".into(),
        headers: vec![("Authorization".into(), "Bearer new".into())],
    };
    let context7_cfg = McpServerConfig::Stdio {
        name: "context7".into(),
        command: "npx".into(),
        args: vec!["-y".into(), "@upstash/context7-mcp".into()],
        env: Vec::new(),
    };
    let disabled_cfg = McpServerConfig::Stdio {
        name: "postgres".into(),
        command: "pg-mcp".into(),
        args: Vec::new(),
        env: Vec::new(),
    };
    let other_harness_cfg = McpServerConfig::Http {
        name: "omp-only".into(),
        url: "https://omp.example/mcp".into(),
        headers: Vec::new(),
    };

    let configured = vec![
        ConfiguredMcpServer {
            name: "context7".into(),
            enabled: true,
            harnesses: Vec::new(),
            oauth: None,
            config: context7_cfg.clone(),
        },
        ConfiguredMcpServer {
            name: "linear".into(),
            enabled: true,
            harnesses: Vec::new(),
            oauth: Some(McpOAuthConfig::default()),
            config: McpServerConfig::Http {
                name: "linear".into(),
                url: "https://mcp.linear.app/mcp".into(),
                headers: Vec::new(),
            },
        },
        ConfiguredMcpServer {
            name: "omp-only".into(),
            enabled: true,
            harnesses: vec!["omp".into()],
            oauth: None,
            config: other_harness_cfg,
        },
        ConfiguredMcpServer {
            name: "postgres".into(),
            enabled: false,
            harnesses: Vec::new(),
            oauth: None,
            config: disabled_cfg,
        },
    ];

    let spawned = vec![rivet_cfg.clone(), context7_cfg.clone(), linear_old];
    let disk = vec![rivet_cfg, context7_cfg, linear_new];
    let items = build_mcp_overlay_items(configured, &spawned, &disk, "claude");

    assert_eq!(items.len(), 5);
    assert_eq!(items[0].name, "rivet");
    assert!(items[0].builtin);
    assert!(!items[0].pending_reload);

    let ctx7 = items.iter().find(|i| i.name == "context7").unwrap();
    assert!(ctx7.is_spawned);
    assert!(!ctx7.pending_reload);
    assert_eq!(primary_mcp_action(ctx7, true), McpPrimaryAction::LiveReconnect);
    assert_eq!(primary_mcp_action(ctx7, false), McpPrimaryAction::ReloadSession);

    // Token rotation causes spawned != disk -> pending_reload == true.
    let linear = items.iter().find(|i| i.name == "linear").unwrap();
    assert!(linear.is_spawned);
    assert!(linear.pending_reload);
    // In tests with no cached token, linear's auth_status is NeedsAuth -> Authenticate.
    assert_eq!(linear.auth_status, McpAuthStatus::NeedsAuth);
    assert_eq!(primary_mcp_action(linear, true), McpPrimaryAction::Authenticate);

    // Harness-excluded server is neither spawned nor on disk -> not pending reload.
    let omp_only = items.iter().find(|i| i.name == "omp-only").unwrap();
    assert!(!omp_only.matches_harness);
    assert!(!omp_only.pending_reload);

    let pg = items.iter().find(|i| i.name == "postgres").unwrap();
    assert!(!pg.enabled);
    assert_eq!(primary_mcp_action(pg, true), McpPrimaryAction::Enable);

    // Verify authenticated + pending_reload falls back to ReloadSession even on Claude.
    let mut authed_pending = linear.clone();
    authed_pending.auth_status = McpAuthStatus::Authenticated;
    assert_eq!(primary_mcp_action(&authed_pending, true), McpPrimaryAction::ReloadSession);
    authed_pending.pending_reload = false;
    assert_eq!(primary_mcp_action(&authed_pending, true), McpPrimaryAction::LiveReconnect);

    let mut authing = linear.clone();
    authing.auth_status = McpAuthStatus::Authenticating;
    assert_eq!(primary_mcp_action(&authing, true), McpPrimaryAction::CancelAuth);

    // Filter matching across name, transport, summary, disabled, built-in, and auth status.
    assert_eq!(filter_mcp_items(&items, "ctx").len(), 0);
    assert_eq!(filter_mcp_items(&items, "upstash").iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["context7"]);
    assert_eq!(filter_mcp_items(&items, "disabled").iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["postgres"]);
    assert_eq!(filter_mcp_items(&items, "built-in").iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["rivet"]);
    assert_eq!(filter_mcp_items(&items, "needs auth").iter().map(|i| i.name.as_str()).collect::<Vec<_>>(), ["linear"]);
}

#[test]
fn reload_preserves_entries_on_silent_resume_and_clears_on_fresh_fallback() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };

    let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(600.0)));
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let owner = Owner::detached();
            let tab_id = 99211;
            let shell = owner.run(|| Shell {
                settings: signal(crate::settings::Settings {
                    directory: "/tmp".into(),
                    home: "/tmp".into(),
                    tabs: Vec::new(),
                    pinned: Vec::new(),
                    groups: Vec::new(),
                    group_ids: std::collections::BTreeMap::new(),
                    bookmarks: std::collections::BTreeMap::new(),
                    commands: std::collections::BTreeMap::new(),
                    extra: serde_json::Map::new(),
                }),
                terms: signal(Vec::new()),
                docs: signal(Vec::new()),
                webs: signal(Vec::new()),
                agents: signal(vec![crate::state::AgentTab {
                    id: tab_id,
                    cwd: "/tmp".into(),
                    program: "mock".into(),
                    args: Vec::new(),
                    label: "mock".into(),
                    command: "mock".into(),
                    status: AgentStatus::Starting,
                    session_id: Some("sess_a".into()),
                    daemon_session_id: None,
                    model: None,
                    prompt: Some("keep me".into()),
                }]),
                changes: signal(Vec::new()),
                settings_tab: signal(None),
                columns: signal(std::collections::HashMap::new()),
                statuses: signal(std::collections::HashMap::new()),
                pr_refresh: signal(std::collections::HashMap::new()),
            file_refresh: signal(std::collections::HashMap::new()),
            changes_refresh: signal(std::collections::HashMap::new()),
                sidebar_open: signal(false),
                collapse: signal(crate::collapse::Collapse::default()),
                collapse_tick: signal(0),
                panes_overlay: signal(false),
                focus_pending: signal(false),
                key_terminal: signal(None),
                run_id: signal(0),
            });
            let live = owner.run(|| LiveAgent {
                owner,
                agent_name: signal("Mock".into()),
                harness: "mock".into(),
                cwd: "/tmp".into(),
                client: Rc::new(RefCell::new(None)),
                generation: Rc::new(Cell::new(1)),
                entries: signal(Vec::new()),
                tool_calls: Rc::new(RefCell::new(HashMap::new())),
                permission: signal(None),
                permission_queue_len: signal(0),
                permission_queue: signal(Vec::new()),
                permission_cursor: signal(0),
                pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                question: signal(None),
                pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                pending_ask_input: Rc::new(RefCell::new(None)),
                turn_had_ask_tool: Rc::new(Cell::new(false)),
                turn_had_elicitation: Rc::new(Cell::new(false)),
                answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                turn_pr_refreshed: Rc::new(Cell::new(false)),
                last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                error: signal(None),
                composer_segments: signal(vec![ComposerSegment::new_text(owner, String::new())]),
                attachments: signal(Vec::new()),
                queued_prompts: signal(Vec::new()),
                prompt_nav: signal(None),
                supports_steering: signal(false),
                force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                submit_pulse: signal((0, false)),
                pending_focus: signal(None),
                last_focused_target: Rc::new(Cell::new(None)),
                next_image_num: Rc::new(Cell::new(1)),
                status: signal(AgentStatus::Starting),
                model: signal(None),
                models: signal(None),
                modes: signal(None),
                config_options: signal(Vec::new()),
                plan: signal(Vec::new()),
                activity_status: signal(None),
                last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
                usage: signal(Some(ContextUsage { used: 1200, size: Some(10000) })),
                applied_default_mode: Rc::new(Cell::new(true)),
                commands: signal(Vec::new()),
                follow_tail: Rc::new(Cell::new(true)),
                scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
                started_at_ms: 0.0,
                wave_played: Rc::new(Cell::new(true)),
                active_todo: signal(None),
                active_todo_expanded: signal(true),
                superseded_todos: signal(HashSet::new()),
                parked_walk: signal(None),
                paused_walk_badge: signal(None),
                parked_overlay: signal(None),
                parked_count: signal(0),
                pending_queue_clear: Rc::new(RefCell::new(None)),
                pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
                outage: OutageSignals::in_current_owner(),
                mcp_auth: McpAuthSignals::in_current_owner(),
            });

            // 1. Silent session/load (same session_id, zero replay chunks) keeps existing entries.
            append_user(&live, "kept prompt".into());
            *live.pending_reload.borrow_mut() = Some(PendingReload {
                previous_session_id: Some("sess_a".into()),
                cleared_entries: false,
                received_usage: false,
                mcp_count: 1,
                previous_mode: None,
                resumed: false,
            });
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::Ready {
                    session_id: "sess_a".into(),
                    agent_name: None,
                    model: None,
                    models: None,
                    modes: None,
                },
            );
            assert_eq!(live.entries.with_untracked(Vec::len), 1);
            assert_eq!(
                live.parked_overlay.get_untracked(),
                Some(ParkedOverlay::Notice("Reloaded session (1 MCP server)".into()))
            );

            // 2. Fresh-session fallback (different session_id) clears stale entries and usage.
            *live.pending_reload.borrow_mut() = Some(PendingReload {
                previous_session_id: Some("sess_a".into()),
                cleared_entries: false,
                received_usage: false,
                mcp_count: 3,
                previous_mode: None,
                resumed: false,
            });
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::Ready {
                    session_id: "sess_b".into(),
                    agent_name: None,
                    model: None,
                    models: None,
                    modes: None,
                },
            );
            assert_eq!(live.entries.with_untracked(Vec::len), 0);
            assert!(live.usage.get_untracked().is_none());
            assert_eq!(
                live.parked_overlay.get_untracked(),
                Some(ParkedOverlay::Notice("Reloaded as fresh session (3 MCP servers)".into()))
            );

            // 3. Fresh-session fallback preserves fresh usage emitted just before Ready.
            live.usage.set(Some(ContextUsage { used: 99_000, size: Some(200_000) }));
            *live.pending_reload.borrow_mut() = Some(PendingReload {
                previous_session_id: Some("sess_b".into()),
                cleared_entries: false,
                received_usage: false,
                mcp_count: 1,
                previous_mode: None,
                resumed: false,
            });
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::Usage(ContextUsage { used: 0, size: Some(1_000_000) }),
            );
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::Ready {
                    session_id: "sess_c".into(),
                    agent_name: None,
                    model: Some("gemini-2.5-pro".into()),
                    models: None,
                    modes: None,
                },
            );
            assert_eq!(live.usage.get_untracked(), Some(ContextUsage { used: 0, size: Some(1_000_000) }));

            // 4. Switching to a different model clears stale explicit context window size while keeping used.
            apply_event(
                shell,
                tab_id,
                &live,
                AcpEvent::Usage(ContextUsage { used: 80_000, size: Some(1_000_000) }),
            );
            apply_event(shell, tab_id, &live, AcpEvent::Model("claude-sonnet-4-5".into()));
            assert_eq!(live.usage.get_untracked(), Some(ContextUsage { used: 80_000, size: None }));

            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("reload resume/fallback semantics test passes");
}

#[test]
fn format_link_chip_label_summarizes_common_urls() {
    assert_eq!(
        format_link_chip_label("https://github.com/acme/rivet/pull/42/files?w=1#diff-abc"),
        "PR #42"
    );
    assert_eq!(
        format_link_chip_label("https://github.com/acme/rivet/issues/108#issuecomment-1"),
        "Issue #108"
    );
    assert_eq!(
        format_link_chip_label("https://linear.app/acme/issue/ENG-42/inline-link-chips"),
        "ENG-42"
    );
    assert_eq!(
        format_link_chip_label("http://localhost:3000/api/v1"),
        "localhost:3000/api/v1"
    );
    assert_eq!(
        format_link_chip_label("https://www.Example.com:443/docs/"),
        "example.com/docs"
    );
    assert_eq!(format_link_chip_label("https://docs.rs/"), "docs.rs");
    assert_eq!(
        format_link_chip_label("https://docs.rs/nsh-core/0.6.1/nsh_core/element/struct.Text.html"),
        "docs.rs/…/struct.Text.html"
    );
    let long_label = format_link_chip_label(
        "https://example.org/a/b/c/super-long-article-slug-that-exceeds-thirty-two-characters",
    );
    assert!(long_label.chars().count() <= 32, "too long: {long_label}");
    assert!(long_label.ends_with('…'), "expected ellipsis: {long_label}");
}

#[test]
fn find_urls_in_text_handles_boundaries_punctuation_and_code() {
    let s = "Check (https://github.com/acme/rivet/pull/42), https://en.wikipedia.org/wiki/Rust_(programming_language). Skip [PR](https://github.com/acme/rivet/pull/9) and `https://code.example.com` and https://.";
    let urls: Vec<&str> = find_urls_in_text(s).into_iter().map(|(a, b)| &s[a..b]).collect();
    assert_eq!(
        urls,
        vec![
            "https://github.com/acme/rivet/pull/42",
            "https://en.wikipedia.org/wiki/Rust_(programming_language)",
        ]
    );
    assert_eq!(
        standalone_url("  https://example.com/path?a=1#b  "),
        Some("https://example.com/path?a=1#b")
    );
    assert_eq!(standalone_url("see https://example.com"), None);
    assert_eq!(standalone_url("https://"), None);
}

#[test]
fn detect_typed_link_trigger_on_whitespace_and_skips_partial_typing() {
    // Still typing characters inside URL -> no trigger.
    assert_eq!(
        detect_typed_link_trigger("https://example.co", "https://example.com", Some(18)),
        None
    );
    // Typing space finishes URL.
    let t = detect_typed_link_trigger("see https://example.com/a", "see https://example.com/a ", Some(25))
        .expect("space triggers link chip");
    assert_eq!(t.url, "https://example.com/a");
    assert_eq!((t.url_start, t.url_end, t.caret_after_ws), (4, 25, 26));

    // Typing newline after parenthesized URL with trailing period trims punctuation cleanly.
    let t2 = detect_typed_link_trigger(
        "see (https://example.com/a).",
        "see (https://example.com/a).\n",
        Some(28),
    )
    .expect("newline triggers link chip");
    assert_eq!(t2.url, "https://example.com/a");
    assert_eq!((t2.url_start, t2.url_end, t2.caret_after_ws), (5, 26, 29));

    // Typing space before an existing space disambiguates with caret_before.
    let t3 = detect_typed_link_trigger(
        "https://example.com world",
        "https://example.com  world",
        Some(19),
    )
    .expect("space before existing space triggers link chip");
    assert_eq!(t3.url, "https://example.com");
    assert_eq!((t3.url_start, t3.url_end, t3.caret_after_ws), (0, 19, 20));

    // Markdown link syntax is preserved.
    assert_eq!(
        detect_typed_link_trigger("[doc](https://example.com)", "[doc](https://example.com) ", Some(26)),
        None
    );
}

#[test]
fn detect_atomic_link_delete_removes_whole_chip_on_single_char_delete() {
    let att = Attachment {
        id: 1,
        tag: "[↗ PR #42]".into(),
        kind: AttachmentKind::Link {
            url: "https://github.com/acme/rivet/pull/42".into(),
        },
    };
    // Backspace at end of chip surrounded by spaces removes chip + collapses duplicate space.
    let prev = "check [↗ PR #42] please";
    let next = "check [↗ PR #42 please";
    let caret = "check [↗ PR #42]".len();
    assert_eq!(
        detect_atomic_link_delete(prev, next, Some(caret), &[att.clone()]),
        Some(("check please".to_owned(), 6))
    );
    // Backspace at end of chip at end of draft leaves preceding space intact.
    let prev2 = "check [↗ PR #42]";
    let next2 = "check [↗ PR #42";
    assert_eq!(
        detect_atomic_link_delete(prev2, next2, Some(prev2.len()), &[att.clone()]),
        Some(("check ".to_owned(), 6))
    );
    // Normal backspace outside chip does not trigger atomic delete.
    assert_eq!(
        detect_atomic_link_delete("check [↗ PR #42] ok", "check [↗ PR #42] o", Some(19), &[att]),
        None
    );
}

#[test]
fn expand_link_tags_and_build_prompt_blocks_round_trip() {
    let link1 = Attachment {
        id: 1,
        tag: "[↗ PR #42]".into(),
        kind: AttachmentKind::Link {
            url: "https://github.com/acme/rivet/pull/42".into(),
        },
    };
    let link2 = Attachment {
        id: 2,
        tag: "[↗ ENG-9]".into(),
        kind: AttachmentKind::Link {
            url: "https://linear.app/acme/issue/ENG-9/chips".into(),
        },
    };
    let note = Attachment {
        id: 3,
        tag: "[Note: spec]".into(),
        kind: AttachmentKind::Note {
            name: "spec".into(),
            content: "Spec details".into(),
        },
    };
    assert!(!link1.shows_in_strip());
    assert!(note.shows_in_strip());

    let attachments = vec![link1.clone(), link2.clone(), note.clone()];
    let serialized = serialize_attachments(&attachments);
    assert_eq!(deserialize_attachments(serialized), attachments);

    let blocks = build_prompt_blocks(
        "Compare [↗ PR #42] with [↗ ENG-9] and [↗ PR #42] using [Note: spec]",
        &attachments,
    );
    assert_eq!(blocks.len(), 1);
    match &blocks[0] {
        PromptBlock::Text(t) => {
            assert!(
                t.starts_with(
                    "Compare https://github.com/acme/rivet/pull/42 with https://linear.app/acme/issue/ENG-9/chips and https://github.com/acme/rivet/pull/42 using [Note: spec]"
                ),
                "got: {t}"
            );
            assert!(t.contains("<rivet-note name=\"spec\">\nSpec details\n</rivet-note>"));
        }
        other => panic!("expected Text block, got {other:?}"),
    }
}

#[test]
fn composer_link_chip_paste_type_dedupe_and_backspace_flow() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{Root, RustCall, RustOp, ToJs},
    };

    #[component]
    fn DummyHost() -> impl IntoElement {
        view()
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(px(400.0), px(200.0)));
    core.mount_root(&Root::new::<DummyHost>(|| ()));
    core.commit().expect("mount");

    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let owner = Owner::detached();
            let (live, text_sig, selection, force_sel) = owner.run(|| {
                let seg = ComposerSegment::new_text_in_current_owner(String::new());
                let text_sig = seg.text_signal();
                let selection = signal((0_usize, 0_usize));
                let force_sel = signal_with((0_u32, 0_u32), SignalEquals::Never);
                let live = LiveAgent {
                    owner,
                    agent_name: signal("Claude".into()),
                    harness: "claude".into(),
                    cwd: "/tmp".into(),
                    client: Rc::new(RefCell::new(None)),
                    generation: Rc::new(Cell::new(1)),
                    entries: signal(Vec::new()),
                    tool_calls: Rc::new(RefCell::new(HashMap::new())),
                    permission: signal(None),
                    permission_queue_len: signal(0),
                permission_queue: signal(Vec::new()),
                permission_cursor: signal(0),
                    pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                    question: signal(None),
                    pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                    pending_ask_input: Rc::new(RefCell::new(None)),
                    turn_had_ask_tool: Rc::new(Cell::new(false)),
                    turn_had_elicitation: Rc::new(Cell::new(false)),
                    answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                    pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                    turn_pr_refreshed: Rc::new(Cell::new(false)),
                    last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                    error: signal(None),
                    composer_segments: signal(vec![seg]),
                    attachments: signal(Vec::new()),
                    queued_prompts: signal(Vec::new()),
                    prompt_nav: signal(None),
                    supports_steering: signal(false),
                    force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                    local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                    submit_pulse: signal((0, true)),
                    pending_focus: signal(None),
                    last_focused_target: Rc::new(Cell::new(None)),
                    next_image_num: Rc::new(Cell::new(1)),
                    status: signal(AgentStatus::Idle),
                    model: signal(None),
                    models: signal(None),
                    modes: signal(None),
                    config_options: signal(Vec::new()),
                    plan: signal(Vec::new()),
                    activity_status: signal(None),
                    last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
                    usage: signal(None),
                    applied_default_mode: Rc::new(Cell::new(false)),
                    commands: signal(Vec::new()),
                    follow_tail: Rc::new(Cell::new(true)),
                    scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
                    started_at_ms: 0.0,
                    wave_played: Rc::new(Cell::new(true)),
                    active_todo: signal(None),
                    active_todo_expanded: signal(true),
                    superseded_todos: signal(HashSet::new()),
                    parked_walk: signal(None),
                    paused_walk_badge: signal(None),
                    parked_overlay: signal(None),
                    parked_count: signal(0),
                    pending_queue_clear: Rc::new(RefCell::new(None)),
                    pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
                    outage: OutageSignals::in_current_owner(),
                    mcp_auth: McpAuthSignals::in_current_owner(),
                };
                (live, text_sig, selection, force_sel)
            });
            let active = ActiveInput {
                text: text_sig,
                selection,
                force_sel,
            };

            // 1. Pasting a standalone URL creates an inline chip with trailing space and no strip tile.
            paste_text_into_composer(&live, Some(&active), "https://github.com/acme/rivet/pull/42");
            assert_eq!(text_sig.get_untracked(), "[↗ PR #42] ");
            assert_eq!(live.attachments.with_untracked(Vec::len), 1);
            assert!(!live.attachments.with_untracked(|l| l.iter().any(Attachment::shows_in_strip)));

            // 2. Pasting a different URL with the same label disambiguates to #2.
            paste_text_into_composer(&live, Some(&active), "https://github.com/other/repo/pull/42");
            assert_eq!(text_sig.get_untracked(), "[↗ PR #42] [↗ PR #42 #2] ");
            assert_eq!(live.attachments.with_untracked(Vec::len), 2);

            // 3. Typing a URL + space converts it inline via apply_link_aware_text_change.
            let prev = text_sig.get_untracked();
            let typed = format!("{prev}https://docs.rs/tokio");
            let caret_u16 = utf16_of(&typed, typed.len()) as usize;
            text_sig.set(typed.clone());
            selection.set((caret_u16, caret_u16));
            apply_link_aware_text_change(
                &live,
                text_sig,
                selection,
                force_sel,
                &typed,
                &format!("{typed} "),
                (caret_u16, caret_u16),
            );
            assert_eq!(
                text_sig.get_untracked(),
                "[↗ PR #42] [↗ PR #42 #2] [↗ docs.rs/tokio] "
            );
            assert_eq!(live.attachments.with_untracked(Vec::len), 3);

            // 4. Backspacing the trailing space then backspacing the chip removes the whole chip & prunes attachment.
            let before_bs = "[↗ PR #42] [↗ PR #42 #2] [↗ docs.rs/tokio]";
            let after_bs = "[↗ PR #42] [↗ PR #42 #2] [↗ docs.rs/tokio";
            let end_u16 = utf16_of(before_bs, before_bs.len()) as usize;
            text_sig.set(before_bs.to_owned());
            selection.set((end_u16, end_u16));
            apply_link_aware_text_change(
                &live,
                text_sig,
                selection,
                force_sel,
                before_bs,
                after_bs,
                (end_u16, end_u16),
            );
            assert_eq!(text_sig.get_untracked(), "[↗ PR #42] [↗ PR #42 #2] ");
            assert_eq!(live.attachments.with_untracked(Vec::len), 2);

            // 5. Expanding prompt blocks recovers both original full URLs.
            let blocks = build_prompt_blocks(&serialize_composer(&live), &live.attachments.get_untracked());
            assert_eq!(
                blocks,
                vec![PromptBlock::Text(
                    "https://github.com/acme/rivet/pull/42 https://github.com/other/repo/pull/42".into()
                )]
            );

            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("composer link chip flow passes");
}

#[test]
fn paint_tagged_text_renders_link_chip_pills_and_leaves_unknown_brackets_plain() {
    use nsh_core::{ApproxTextEngine, Core, MountItem, element::Root};

    #[component]
    fn LinkPillHost() -> impl IntoElement {
        theme::provide();
        let links = vec![(
            "[↗ PR #42]".to_owned(),
            "https://github.com/acme/rivet/pull/42".to_owned(),
        )];
        let opened: Rc<dyn Fn(String)> = Rc::new(|_| {});
        view().child(paint_tagged_text(
            "Review [↗ PR #42] and [not a link]",
            13.0,
            Some(20.0),
            None,
            &links,
            Some(&opened),
        ))
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(px(480.0), px(120.0)));
    core.mount_root(&Root::new::<LinkPillHost>(|| ()));
    let batch = core.commit().expect("mount paint_tagged_text");
    let texts: Vec<_> = batch
        .items
        .iter()
        .filter_map(|i| match i {
            MountItem::Text { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    let combined = texts.iter().find(|t| t.text.contains("[↗ PR #42]")).expect("text mounted");
    assert!(combined.text.contains("[not a link]"));
    let pill_span = combined
        .spans
        .iter()
        .find(|s| {
            let a = byte_of(&combined.text, s.start as usize);
            let b = byte_of(&combined.text, s.end as usize);
            &combined.text[a..b] == "[↗ PR #42]"
        })
        .expect("link chip span");
    assert!(pill_span.style.background.is_some(), "link chip should have pill background");
    assert!(!combined.links.is_empty(), "link chip should be pressable");
    let plain_span = combined
        .spans
        .iter()
        .find(|s| {
            let a = byte_of(&combined.text, s.start as usize);
            let b = byte_of(&combined.text, s.end as usize);
            combined.text[a..b].contains("[not a link]")
        })
        .expect("plain bracket span");
    assert!(plain_span.style.background.is_none(), "unknown bracket should stay plain");
}

#[test]
fn stall_detection_ignores_idle_active_tools_and_background_jobs_and_flags_silent_models() {
    assert_eq!(compute_stall_secs(AgentStatus::Idle, false, false, 0.0, 100_000.0), None);
    assert_eq!(compute_stall_secs(AgentStatus::Permission, false, false, 0.0, 100_000.0), None);
    assert_eq!(compute_stall_secs(AgentStatus::Exited, false, false, 0.0, 100_000.0), None);
    // Running tool calls (e.g. long bash/test command) must not trigger a model stall.
    assert_eq!(compute_stall_secs(AgentStatus::Running, true, false, 0.0, 100_000.0), None);
    // Active background jobs (subagents, background commands, workflows) must not trigger a model stall.
    assert_eq!(compute_stall_secs(AgentStatus::Running, false, true, 0.0, 100_000.0), None);
    // Below thresholds: no stall yet.
    assert_eq!(compute_stall_secs(AgentStatus::Running, false, false, 10_000.0, 34_999.0), None);
    assert_eq!(compute_stall_secs(AgentStatus::Starting, false, false, 10_000.0, 29_999.0), None);
    // At/above thresholds: reports elapsed silent seconds.
    assert_eq!(compute_stall_secs(AgentStatus::Running, false, false, 10_000.0, 42_500.0), Some(32));
    assert_eq!(compute_stall_secs(AgentStatus::Starting, false, false, 10_000.0, 31_000.0), Some(21));
}

#[test]
fn background_job_detection_handles_commands_subagents_workflows_and_cancellations() {
    // 1. Synchronous command that exited must NOT be flagged as a background job,
    // even if stdout happens to contain the words "running in background".
    let sync_out = "Command exited with code 0.\n\nCommand output:\n./src/foo.rs:10: running in background";
    assert_eq!(
        detect_tool_background_job(
            "tc_sync",
            Some("run_command"),
            Some("execute"),
            "run_command",
            ToolStatus::Completed,
            Some(&serde_json::json!({"CommandLine": "rg background src/", "toolSummary": "Search"})),
            sync_out,
        ),
        None
    );

    // 2. run_command backgrounded after WaitMsBeforeAsync is detected with TaskId & summary label.
    let bg_cmd = detect_tool_background_job(
        "tc_bg_cmd",
        Some("run_command"),
        Some("execute"),
        "run_command",
        ToolStatus::Completed,
        Some(&serde_json::json!({"CommandLine": "cargo test", "toolSummary": "Unit test execution"})),
        "Tool is running as a background task with task id: conv-1/task-42\nTask logs are available at: /tmp/task-42.log",
    )
    .expect("backgrounded run_command");
    assert_eq!(bg_cmd.id, "conv-1/task-42");
    assert_eq!(bg_cmd.label.as_deref(), Some("Unit test execution"));
    assert_eq!(bg_cmd.kind, BackgroundJobKind::Command);

    // 3. Antigravity invoke_subagent always launches in the background.
    let bg_sub = detect_tool_background_job(
        "tc_sub",
        Some("invoke_subagent"),
        Some("task"),
        "invoke_subagent",
        ToolStatus::Completed,
        Some(&serde_json::json!({"TypeName": "research", "Role": "Codebase Researcher", "Prompt": "Scan src/"})),
        "Subagent launched (conversationId: conv-abc-123).",
    )
    .expect("invoke_subagent background job");
    assert_eq!(bg_sub.id, "conv-abc-123");
    assert_eq!(bg_sub.label.as_deref(), Some("Codebase Researcher"));
    assert_eq!(bg_sub.kind, BackgroundJobKind::Subagent);

    // 4. Bash with explicit run_in_background flag is detected even with terse output.
    let bg_bash = detect_tool_background_job(
        "tc_bash",
        Some("Bash"),
        Some("execute"),
        "Bash",
        ToolStatus::Completed,
        Some(&serde_json::json!({"command": "npm run dev", "run_in_background": true})),
        "Started.",
    )
    .expect("run_in_background bash");
    assert_eq!(bg_bash.id, "tc_bash");
    assert_eq!(bg_bash.label.as_deref(), Some("npm run dev"));
    assert_eq!(bg_bash.kind, BackgroundJobKind::Command);

    // 5. Read-only tools containing background phrases in file content must NEVER trigger.
    assert_eq!(
        detect_tool_background_job(
            "tc_read",
            Some("read_file"),
            Some("read"),
            "Read outage_ui.rs",
            ToolStatus::Completed,
            Some(&serde_json::json!({"Path": "/src/outage_ui.rs"})),
            "Command is still running in the background",
        ),
        None
    );

    // 6. Failed or still-running tools do not register completed background launches.
    assert_eq!(
        detect_tool_background_job(
            "tc_fail",
            Some("invoke_subagent"),
            Some("task"),
            "invoke_subagent",
            ToolStatus::Failed,
            Some(&serde_json::json!({"Role": "Broken"})),
            "Failed to spawn",
        ),
        None
    );

    // 7. Standing daemon schedule does not count as an active turn background job,
    // while a one-shot timer schedule does.
    assert_eq!(
        detect_tool_background_job(
            "tc_cron",
            Some("schedule"),
            None,
            "schedule",
            ToolStatus::Completed,
            Some(&serde_json::json!({"CronExpression": "*/5 * * * *", "IsDaemon": true, "Prompt": "Poll"})),
            "Scheduled.",
        ),
        None
    );
    let timer = detect_tool_background_job(
        "tc_timer",
        Some("schedule"),
        None,
        "schedule",
        ToolStatus::Completed,
        Some(&serde_json::json!({"DurationSeconds": 30, "Prompt": "Check deploy status"})),
        "Timer scheduled (TaskId: timer-7).",
    )
    .expect("one-shot timer schedule");
    assert_eq!(timer.id, "timer-7");
    assert_eq!(timer.kind, BackgroundJobKind::Schedule);

    // 8. Cancellation tools resolve matching task/subagent IDs.
    assert_eq!(
        detect_tool_background_cancellation(
            Some("manage_task"),
            "manage_task",
            ToolStatus::Completed,
            Some(&serde_json::json!({"Action": "kill", "TaskId": "task-42"})),
            "Killed.",
        ),
        BackgroundJobCancellation::Ids(vec!["task-42".into()])
    );
    assert_eq!(
        detect_tool_background_cancellation(
            Some("manage_subagents"),
            "manage_subagents",
            ToolStatus::Completed,
            Some(&serde_json::json!({"Action": "kill_all"})),
            "Killed all.",
        ),
        BackgroundJobCancellation::AllOfKind(BackgroundJobKind::Subagent)
    );
}

#[test]
fn background_job_banner_replaces_model_stall_and_formats_multiple_jobs() {
    let inferred = vec![ActiveBackgroundJob {
        id: "task-1".into(),
        tool_call_id: Some("tc_1".into()),
        label: Some("Unit test execution".into()),
        kind: BackgroundJobKind::Command,
        explicit: false,
        started_at_ms: 10_000.0,
    }];

    // Inferred job suppresses stall immediately, waits briefly before showing banner to avoid flicker,
    // and shows banner-loader once the session is waiting silently.
    let (has_bg, waiting_early, elapsed_early) =
        compute_background_job_state(AgentStatus::Running, false, &inferred, 10_000.0, 10_800.0);
    assert!(has_bg);
    assert!(!waiting_early);
    assert_eq!(elapsed_early, None);

    let (has_bg, waiting, elapsed) =
        compute_background_job_state(AgentStatus::Running, false, &inferred, 10_000.0, 42_500.0);
    assert!(has_bg);
    assert!(waiting);
    assert_eq!(elapsed, Some(32));
    assert_eq!(compute_stall_secs(AgentStatus::Running, false, has_bg, 10_000.0, 42_500.0), None);

    let banner = resolve_background_job_banner(AgentStatus::Running, &inferred, waiting, elapsed, None)
        .expect("background job banner");
    assert_eq!(banner.key, BACKGROUND_BANNER_KEY);
    assert_eq!(banner.title, "Background job running (32s)");
    assert_eq!(banner.inline_status.as_deref(), Some("Unit test execution"));
    assert!(banner.can_stop);

    // Dismissing hides it.
    assert_eq!(
        resolve_background_job_banner(
            AgentStatus::Running,
            &inferred,
            waiting,
            elapsed,
            Some(BACKGROUND_BANNER_KEY),
        ),
        None
    );

    // Explicit jobs (e.g. Claude task_started) show immediately with 0ms delay, even when Idle.
    let explicit_multi = vec![
        ActiveBackgroundJob {
            id: "b1".into(),
            tool_call_id: Some("tu_1".into()),
            label: Some("Codebase Researcher".into()),
            kind: BackgroundJobKind::Subagent,
            explicit: true,
            started_at_ms: 20_000.0,
        },
        ActiveBackgroundJob {
            id: "b2".into(),
            tool_call_id: Some("tu_2".into()),
            label: Some("Test Runner".into()),
            kind: BackgroundJobKind::Command,
            explicit: true,
            started_at_ms: 25_000.0,
        },
    ];
    let (has_bg_exp, waiting_exp, elapsed_exp) =
        compute_background_job_state(AgentStatus::Idle, false, &explicit_multi, 25_000.0, 25_200.0);
    assert!(has_bg_exp);
    assert!(waiting_exp);
    assert_eq!(elapsed_exp, Some(5));
    let multi_banner =
        resolve_background_job_banner(AgentStatus::Idle, &explicit_multi, waiting_exp, elapsed_exp, None)
            .expect("multi explicit banner");
    assert_eq!(multi_banner.title, "2 background jobs running (5s)");
    assert_eq!(multi_banner.inline_status.as_deref(), Some("Codebase Researcher + 1 more"));
    assert!(!multi_banner.can_stop);
}

#[test]
fn background_job_auto_dispatches_messages_without_manual_force_or_steer() {
    let inferred = vec![ActiveBackgroundJob {
        id: "task-1".into(),
        tool_call_id: Some("tc_1".into()),
        label: Some("Unit test execution".into()),
        kind: BackgroundJobKind::Command,
        explicit: false,
        started_at_ms: 10_000.0,
    }];
    let explicit = vec![ActiveBackgroundJob {
        id: "bg_1".into(),
        tool_call_id: Some("tu_1".into()),
        label: Some("Run tests".into()),
        kind: BackgroundJobKind::Command,
        explicit: true,
        started_at_ms: 10_000.0,
    }];

    // No background jobs -> normal queueing.
    assert!(!should_auto_dispatch_on_background_job(AgentStatus::Running, false, &[], false, 10_000.0));
    // Active foreground tool or permission prompt -> do not auto-dispatch.
    assert!(!should_auto_dispatch_on_background_job(AgentStatus::Running, true, &inferred, true, 10_000.0));
    assert!(!should_auto_dispatch_on_background_job(AgentStatus::Running, true, &explicit, true, 10_000.0));
    assert!(!should_auto_dispatch_on_background_job(AgentStatus::Permission, false, &inferred, true, 10_000.0));
    assert!(!should_auto_dispatch_on_background_job(AgentStatus::Idle, false, &explicit, true, 10_000.0));
    // Immediately after inferred launch (nothing streamed since) -> auto-dispatch!
    assert!(should_auto_dispatch_on_background_job(AgentStatus::Running, false, &inferred, false, 10_020.0));
    // Once waiting quietly (banner visible) -> auto-dispatch!
    assert!(should_auto_dispatch_on_background_job(AgentStatus::Running, false, &inferred, true, 12_000.0));
    // Once model wakes up and streams new tokens (waiting=false, last_activity > started_at) -> normal queueing!
    assert!(!should_auto_dispatch_on_background_job(AgentStatus::Running, false, &inferred, false, 45_000.0));
    // Explicit background job while Running with no foreground tool -> auto-dispatch!
    assert!(should_auto_dispatch_on_background_job(AgentStatus::Running, false, &explicit, false, 20_000.0));

    // End-to-end: submitting while waiting on a background job dispatches immediately
    // via steering on steering-capable harnesses, and via interrupt+dispatch on non-steering harnesses.
    let steer_script = r#"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"omp"},"_meta":{"steering":{"supported":true}}}}'
  ;;
*'"method":"session/new"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_bg_steer"}}'
  ;;
*'"method":"_session/steering"'*)
  req_id=$(printf '%s\n' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  printf '{"jsonrpc":"2.0","id":%s,"result":{"outcome":"injected","queue":"steering"}}\n' "$req_id"
  ;;
  esac
done
"#;
    let (steer_client, mut steer_rx) =
        AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), steer_script.into()], Vec::new(), None)
            .expect("spawn steering mock");
    let rt = tokio::runtime::Runtime::new().unwrap();
    let ready = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), steer_rx.recv()).await }).unwrap();
    assert!(matches!(ready, Some(AcpEvent::Ready { .. })));

    let non_steer_script = r#"
while IFS= read -r line; do
  case "$line" in
*'"method":"initialize"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentInfo":{"name":"agy"}}}'
  ;;
*'"method":"session/new"'*)
  printf '%s\n' '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess_bg_agy"}}'
  ;;
  esac
done
"#;
    let (agy_client, mut agy_rx) =
        AcpClient::spawn("/tmp", "/bin/sh", &["-c".into(), non_steer_script.into()], Vec::new(), None)
            .expect("spawn agy mock");
    let ready2 = rt.block_on(async { tokio::time::timeout(Duration::from_secs(2), agy_rx.recv()).await }).unwrap();
    assert!(matches!(ready2, Some(AcpEvent::Ready { .. })));

    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    let steer_c = steer_client.clone();
    let agy_c = agy_client.clone();
    let ran = Rc::new(Cell::new(false));
    let ran_inner = ran.clone();
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(move |_| {
            let root = create_root(|| {
                let shell = Shell {
                    settings: signal(crate::settings::Settings {
                        directory: "/tmp".into(),
                        home: "/tmp".into(),
                        tabs: Vec::new(),
                        pinned: Vec::new(),
                        groups: Vec::new(),
                        group_ids: Default::default(),
                        bookmarks: Default::default(),
                        commands: Default::default(),
                        extra: Default::default(),
                    }),
                    terms: signal(Vec::new()),
                    docs: signal(Vec::new()),
                    webs: signal(Vec::new()),
                    agents: signal(Vec::new()),
                    changes: signal(Vec::new()),
                    settings_tab: signal(None),
                    columns: signal(HashMap::new()),
                    statuses: signal(HashMap::new()),
                    pr_refresh: signal(HashMap::new()),
                    file_refresh: signal(HashMap::new()),
                    changes_refresh: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(crate::collapse::Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                };
                let live = LiveAgent::new(
                    "/tmp".into(),
                    "omp".into(),
                    "Oh My Pi".into(),
                    Some(steer_c.clone()),
                    true,
                    Vec::new(),
                    AgentStatus::Running,
                    0.0,
                    true,
                    false,
                );
                apply_background_job_update(
                    &live,
                    BackgroundJobUpdate {
                        id: "bg_steer_1".into(),
                        tool_call_id: None,
                        label: Some("Unit tests".into()),
                        kind: Some("local_bash".into()),
                        running: true,
                    },
                );
                assert!(can_auto_dispatch_background_prompt(&live));
                set_composer_plain_text(&live, "also check foo.rs".into(), false);
                send_draft(shell, 901, &live);
                // Should NOT stay stuck in queued_prompts waiting for manual Steer click.
                assert!(live.queued_prompts.with_untracked(Vec::is_empty));
                assert_eq!(live.submit_pulse.get_untracked().1, true);
                assert_eq!(live.local_steering_in_flight.borrow().len(), 1);
                assert_eq!(live.local_steering_in_flight.borrow()[0].text, "also check foo.rs");

                // Non-steering harness (e.g. agy) sets force_dispatch_on_cancel automatically without manual Force click.
                let non_steer_live = LiveAgent::new(
                    "/tmp".into(),
                    "agy".into(),
                    "Antigravity".into(),
                    Some(agy_c.clone()),
                    false,
                    Vec::new(),
                    AgentStatus::Running,
                    0.0,
                    true,
                    false,
                );
                apply_event(
                    shell,
                    902,
                    &non_steer_live,
                    AcpEvent::ToolCall(ToolCallData {
                        id: "tc_bg_agy".into(),
                        title: "run_command".into(),
                        name: Some("run_command".into()),
                        kind: Some("execute".into()),
                        status: ToolStatus::Completed,
                        output: "Tool is running as a background task with task id: conv-1/task-9".into(),
                        raw_input: Some(serde_json::json!({"CommandLine": "cargo test", "toolSummary": "Tests"})),
                        diffs: Vec::new(),
                        locations: Vec::new(),
                    }),
                );
                assert!(can_auto_dispatch_background_prompt(&non_steer_live));
                set_composer_plain_text(&non_steer_live, "stop waiting and do this".into(), false);
                send_draft(shell, 902, &non_steer_live);
                assert_eq!(non_steer_live.submit_pulse.get_untracked().1, true);
                assert!(non_steer_live.force_dispatch_on_cancel.get());
                live.owner.dispose();
                non_steer_live.owner.dispose();
            });
            root.0.dispose();
            ran_inner.set(true);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("rust op executes cleanly");
    assert!(ran.get());
    agy_client.close();
    steer_client.close();
}

#[test]
fn outage_banner_merges_provider_incidents_session_errors_stalls_and_dismissals() {
    let incident = ProviderIncident {
        provider: Provider::Anthropic,
        id: "inc_529".into(),
        severity: OutageSeverity::Major,
        title: "Elevated errors on Claude API".into(),
        detail: Some("Investigating 529 errors.".into()),
        url: "https://status.claude.com/incidents/inc_529".into(),
    };
    let state_outage = ProviderCheckState::Outage(incident.clone());

    // 1. Confirmed provider outage combined with stall shows merged detail and Stop action.
    let merged = resolve_outage_banner(
        AgentStatus::Running,
        Some(Provider::Anthropic),
        &state_outage,
        None,
        None,
        Some(35),
        false,
        None,
    )
    .expect("merged banner");
    assert_eq!(merged.severity, OutageSeverity::Major);
    assert_eq!(merged.title, "Anthropic: Elevated errors on Claude API");
    assert_eq!(merged.inline_status, None);
    assert!(merged.detail.as_deref().unwrap().contains("Model unresponsive for 35s"));
    assert!(merged.detail.as_deref().unwrap().contains("Investigating 529 errors."));
    assert!(merged.can_stop);
    assert_eq!(merged.status_url.as_deref(), Some("https://status.claude.com/incidents/inc_529"));

    // Dismissing that specific incident hides it, while a different incident ID still shows.
    assert_eq!(
        resolve_outage_banner(
            AgentStatus::Running,
            Some(Provider::Anthropic),
            &state_outage,
            None,
            None,
            Some(35),
            false,
            Some(&merged.key),
        ),
        None
    );

    // 2. Live session retry signal without a status-page outage yet.
    let retry_sig = outage::classify_error_text("HTTP 529 overloaded_error — retrying in 5s").unwrap();
    let retrying = resolve_outage_banner(
        AgentStatus::Running,
        Some(Provider::Anthropic),
        &ProviderCheckState::Operational,
        None,
        Some(&retry_sig),
        None,
        false,
        None,
    )
    .expect("retrying banner");
    assert_eq!(retrying.severity, OutageSeverity::Major);
    assert!(retrying.can_stop);
    assert_eq!(retrying.status_url.as_deref(), Some("https://status.claude.com"));

    // 3. Unresponsive model alone: Degraded at 30s, escalates to Major at 65s.
    let stall_30 = resolve_outage_banner(
        AgentStatus::Running,
        Some(Provider::OpenAi),
        &ProviderCheckState::Operational,
        None,
        None,
        Some(30),
        false,
        None,
    )
    .expect("stall 30s");
    assert_eq!(stall_30.severity, OutageSeverity::Degraded);
    assert_eq!(stall_30.title, "Model not responding (30s)");
    assert_eq!(stall_30.inline_status.as_deref(), Some("OpenAI operational"));
    assert_eq!(stall_30.detail, None);
    assert_eq!(stall_30.status_url, None);
    assert!(stall_30.can_stop);
    assert!(!stall_30.can_reload);

    let stall_65 = resolve_outage_banner(
        AgentStatus::Starting,
        Some(Provider::Google),
        &ProviderCheckState::Unknown,
        None,
        None,
        Some(65),
        true,
        None,
    )
    .expect("stall 65s");
    assert_eq!(stall_65.severity, OutageSeverity::Major);
    assert_eq!(stall_65.title, "Session not responding (1m 5s)");
    assert_eq!(stall_65.inline_status.as_deref(), Some("Checking Google status…"));
    assert_eq!(stall_65.detail, None);
    assert_eq!(stall_65.status_url.as_deref(), Some("https://status.cloud.google.com"));
    assert!(stall_65.can_reload);
    assert!(!stall_65.can_stop);
}

#[test]
fn tail_seek_mount_follows_culled_growth_when_idle_and_running() {
    // 1. Idle session ("just sitting"): initial mount layout uses estimated height (4200),
    //    jumps to 3500, then culled bottom views measure taller (4650) and resize_anchor
    //    nudges y to 3550. Must keep snapping to the true bottom (3950), then settle to Idle.
    let mut s = TailSeekState::new();
    assert_eq!(s.seek, BottomSeek::Snap);
    assert_eq!(s.on_viewport_layout(700.0, true, false).cmd, ScrollCmd::None);
    let a1 = s.on_content_layout(4200.0, true, false);
    assert_eq!(a1.cmd, ScrollCmd::SnapToEnd);
    assert_eq!(a1.optimistic_y, Some(3500.0));

    // Platform reports initial jump to 3500.
    let (follow, a2) = s.on_scroll(3500.0, 4200.0, 700.0, true);
    assert!(follow);
    assert_eq!(a2.cmd, ScrollCmd::None);

    // Unculling measures bottom text for real -> content grows 4200 -> 4650,
    // and resize_anchor sends ScrollBy(+50) -> y = 3550 with ch = 4650.
    let (follow, a3) = s.on_scroll(3550.0, 4650.0, 700.0, true);
    assert!(follow, "resize_anchor ScrollBy must not clear follow_tail while snapping");
    assert_eq!(a3.cmd, ScrollCmd::SnapToEnd);
    assert_eq!(a3.optimistic_y, Some(3950.0));

    // Platform jumps to 3950; quiet settle timeout transitions Snap -> Idle.
    let (follow, _) = s.on_scroll(3950.0, 4650.0, 700.0, true);
    assert!(follow);
    let a4 = s.on_settle_timeout();
    assert_eq!(a4.cmd, ScrollCmd::None);
    assert_eq!(s.seek, BottomSeek::Idle);

    // Once settled in Idle, expanding a tool card does not yank the viewport.
    let a5 = s.on_content_layout(4900.0, true, false);
    assert_eq!(a5.cmd, ScrollCmd::None);
}

#[test]
fn tail_seek_down_arrow_retargets_culled_growth_in_one_click() {
    let mut s = TailSeekState::new();
    s.on_viewport_layout(700.0, true, false);
    s.on_content_layout(4200.0, true, false);
    s.on_scroll(3500.0, 4200.0, 700.0, true);
    s.on_settle_timeout();
    assert_eq!(s.seek, BottomSeek::Idle);

    // User scrolls up to top.
    let (follow, _) = s.on_scroll(0.0, 4200.0, 700.0, true);
    assert!(!follow);

    // Clicks down-arrow button once.
    let a0 = s.start_animate_to_bottom();
    assert_eq!(a0.cmd, ScrollCmd::AnimateToEnd);
    assert_eq!(s.seek, BottomSeek::Animate);

    // First animation frames are far from max_y; must NOT clear follow_tail.
    let (follow, a1) = s.on_scroll(400.0, 4200.0, 700.0, true);
    assert!(follow);
    assert_eq!(a1.cmd, ScrollCmd::None);

    // Mid-animation, culled bottom text measures taller (4200 -> 4650): retargets!
    let a2 = s.on_content_layout(4650.0, true, false);
    assert_eq!(a2.cmd, ScrollCmd::AnimateToEnd);

    // If on_scroll_end still lands short (4500 vs new 4900), keeps animating!
    s.on_content_layout(4900.0, true, false);
    let a3 = s.on_scroll_end(3950.0);
    assert_eq!(a3.cmd, ScrollCmd::AnimateToEnd);

    // Final on_scroll_end arrives at 4200 (4900 - 700): enters Snap settle window.
    let a4 = s.on_scroll_end(4200.0);
    assert_eq!(s.seek, BottomSeek::Snap);
    assert_eq!(a4.arm_settle_ms, Some(BOTTOM_SEEK_SETTLE_MS));

    // Any final paced view growing 4900 -> 4980 right after arrival still snaps!
    let a5 = s.on_content_layout(4980.0, true, false);
    assert_eq!(a5.cmd, ScrollCmd::SnapToEnd);
    assert_eq!(a5.optimistic_y, Some(4280.0));
}

#[test]
fn tail_seek_cancels_on_user_drag_or_upward_wheel_but_not_resize_anchor_shrink() {
    let mut s = TailSeekState::new();
    s.on_viewport_layout(700.0, true, false);
    s.on_content_layout(4200.0, true, false);
    s.on_scroll(3500.0, 4200.0, 700.0, true);

    // resize_anchor shifting y slightly upward while content height changed
    // (e.g. estimated block above shrank while one below grew) must NOT cancel Snap.
    let (follow, a) = s.on_scroll(3470.0, 4250.0, 700.0, true);
    assert!(follow);
    assert_eq!(s.seek, BottomSeek::Snap);
    assert_eq!(a.cmd, ScrollCmd::SnapToEnd);

    // Mouse wheel up with unchanged content height IMMEDIATELY cancels Snap & follow_tail.
    let (follow, a) = s.on_scroll(3400.0, 4250.0, 700.0, true);
    assert!(!follow);
    assert_eq!(s.seek, BottomSeek::Idle);
    assert!(a.cancel_timer);

    // Trackpad/scrollbar drag during Animate immediately cancels seek and clears follow_tail.
    let (follow, _) = s.on_scroll(0.0, 4250.0, 700.0, false);
    assert!(!follow);
    s.start_animate_to_bottom();
    let (follow, _) = s.on_scroll(1200.0, 4250.0, 700.0, true);
    assert!(follow);
    assert_eq!(s.seek, BottomSeek::Animate);
    let (follow, a) = s.on_scroll_drag_start(true);
    assert!(!follow);
    assert_eq!(s.seek, BottomSeek::Idle);
    assert!(a.cancel_timer);
}

#[test]
fn agent_view_scrolls_to_true_bottom_on_tab_switch_and_single_down_arrow_click() {
    use nsh_core::{
        ApproxTextEngine, AttachmentAlignments, AttributedText, Command, Core, EventKind, EventPayload,
        MountItem, Op, PayloadValue, TextEngine, TextLayout,
        element::{JsEvent, Root, RustCall, RustOp, ToJs},
    };
    use crate::{collapse::Collapse, settings::Settings, state::AgentTab};

    /// Simulates real platform text metrics (taller than `nsh-core`'s
    /// `estimate_text` 1.2x heuristic used for culled offscreen text).
    #[derive(Clone, Copy)]
    struct TallerMeasuredTextEngine;

    impl TextEngine for TallerMeasuredTextEngine {
        type Prepared = <ApproxTextEngine as TextEngine>::Prepared;

        fn prepare(&self, text: &AttributedText) -> Self::Prepared {
            ApproxTextEngine.prepare(text)
        }

        fn prepare_aligned(&self, text: &AttributedText, alignments: &AttachmentAlignments) -> Self::Prepared {
            ApproxTextEngine.prepare_aligned(text, alignments)
        }

        fn first_baseline(&self, prepared: &Self::Prepared, max_width: Points) -> Option<Points> {
            ApproxTextEngine.first_baseline(prepared, max_width).map(|b| Points(b.0 * 1.45))
        }

        fn measure(&self, prepared: &Self::Prepared, max_width: Option<Points>) -> Size<Points> {
            let sz = ApproxTextEngine.measure(prepared, max_width);
            Size::new(sz.width, Points((sz.height.0 * 1.45).ceil()))
        }

        fn layout(&self, prepared: &Self::Prepared, size: Size<Points>) -> TextLayout {
            ApproxTextEngine.layout(prepared, size)
        }
    }

    const IDLE_TAB_ID: u64 = 999_901;
    const RUNNING_TAB_ID: u64 = 999_902;

    thread_local! {
        static ACTIVE_TAB: Cell<Option<Signal<u64>>> = const { Cell::new(None) };
    }

    fn make_long_live(tag: &str, status: AgentStatus, follow_tail: bool) -> LiveAgent {
        let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
            create_root(|| {
                let mut list = Vec::new();
                for i in 0..24 {
                    list.push(ThreadEntry {
                        key: next_key(),
                        kind: EntryKind::User {
                            text: signal(format!("[{tag}] User turn {i}: please inspect module {i} and explain the behavior in detail.")),
                            attachments: signal(Vec::new()),
                            animate_in: signal(None),
                        },
                    });
                    list.push(ThreadEntry {
                        key: next_key(),
                        kind: EntryKind::Assistant {
                            text: signal(format!(
                                "[{tag}] Assistant reply {i}.\n\n[{tag}] Line two for turn {i} with enough prose to wrap across multiple lines in the transcript viewport so estimated culled text height differs meaningfully from real measured text height.\n\n[{tag}] Line three for turn {i} confirming the conclusion and final details."
                            )),
                            streaming: signal(false),
                            turn_meta: signal(None),
                        },
                    });
                }
                (
                    signal(list),
                    signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                    signal(Vec::new()),
                    signal(None),
                )
            })
        });
        LiveAgent {
            owner,
            agent_name: owner.run(|| signal("Agent".into())),
            harness: "omp".into(),
            cwd: "/tmp".into(),
            client: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(1)),
            entries,
            tool_calls: Rc::new(RefCell::new(HashMap::new())),
            permission: owner.run(|| signal(None)),
            permission_queue_len: owner.run(|| signal(0)),
                permission_queue: owner.run(|| signal(Vec::new())),
                permission_cursor: owner.run(|| signal(0)),
            pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
            question: owner.run(|| signal(None)),
            pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
            pending_ask_input: Rc::new(RefCell::new(None)),
            turn_had_ask_tool: Rc::new(Cell::new(false)),
            turn_had_elicitation: Rc::new(Cell::new(false)),
            answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
            pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
            turn_pr_refreshed: Rc::new(Cell::new(false)),
            last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
            error: owner.run(|| signal(None)),
            composer_segments,
            attachments,
            queued_prompts: owner.run(|| signal(Vec::new())),
            prompt_nav: owner.run(|| signal(None)),
            supports_steering: owner.run(|| signal(false)),
            force_dispatch_on_cancel: Rc::new(Cell::new(false)),
            local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
            submit_pulse: owner.run(|| signal((0, false))),
            pending_focus,
            last_focused_target: Rc::new(Cell::new(None)),
            next_image_num: Rc::new(Cell::new(1)),
            status: owner.run(|| signal(status)),
            model: owner.run(|| signal(None)),
            models: owner.run(|| signal(None)),
            modes: owner.run(|| signal(None)),
            config_options: owner.run(|| signal(Vec::new())),
            plan: owner.run(|| signal(Vec::new())),
            activity_status: owner.run(|| signal(None)),
            last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
            usage: owner.run(|| signal(None)),
            applied_default_mode: Rc::new(Cell::new(false)),
            commands: owner.run(|| signal(Vec::new())),
            follow_tail: Rc::new(Cell::new(follow_tail)),
            scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
            started_at_ms: 0.0,
            wave_played: Rc::new(Cell::new(true)),
            active_todo: owner.run(|| signal(None)),
            active_todo_expanded: owner.run(|| signal(true)),
            superseded_todos: owner.run(|| signal(HashSet::new())),
            parked_walk: owner.run(|| signal(None)),
            paused_walk_badge: owner.run(|| signal(None)),
            parked_overlay: owner.run(|| signal(None)),
            parked_count: owner.run(|| signal(0)),
            pending_queue_clear: Rc::new(RefCell::new(None)),
            pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
            outage: OutageSignals::new(owner),
            mcp_auth: McpAuthSignals::new(owner),
        }
    }

    #[component]
    fn TestHost() -> impl IntoElement {
        theme::provide();
        let shell = Shell {
            settings: signal(Settings {
                directory: "/tmp".into(),
                home: "/tmp".into(),
                tabs: Vec::new(),
                pinned: Vec::new(),
                groups: Vec::new(),
                group_ids: Default::default(),
                bookmarks: Default::default(),
                commands: Default::default(),
                extra: Default::default(),
            }),
            terms: signal(Vec::new()),
            docs: signal(Vec::new()),
            webs: signal(Vec::new()),
            agents: signal(vec![
                AgentTab {
                    id: IDLE_TAB_ID,
                    cwd: "/tmp".into(),
                    program: "omp".into(),
                    args: vec!["acp".into()],
                    label: "idle".into(),
                    command: "omp acp".into(),
                    status: AgentStatus::Idle,
                    session_id: None,
                    daemon_session_id: None,
                    model: None,
                    prompt: None,
                },
                AgentTab {
                    id: RUNNING_TAB_ID,
                    cwd: "/tmp".into(),
                    program: "omp".into(),
                    args: vec!["acp".into()],
                    label: "running".into(),
                    command: "omp acp".into(),
                    status: AgentStatus::Running,
                    session_id: None,
                    daemon_session_id: None,
                    model: None,
                    prompt: None,
                },
            ]),
            changes: signal(Vec::new()),
            settings_tab: signal(None),
            columns: signal(HashMap::new()),
            statuses: signal(HashMap::new()),
            pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
            sidebar_open: signal(true),
            collapse: signal(Collapse::default()),
            collapse_tick: signal(0),
            panes_overlay: signal(false),
            focus_pending: signal(false),
            key_terminal: signal(None),
            run_id: signal(0),
        };
        provide_context(shell);

        SESSIONS.with(|s| {
            // Start IDLE_TAB with follow_tail=false to verify switching back to it
            // still lands at the bottom, and RUNNING_TAB with follow_tail=true + spinner.
            s.borrow_mut().insert(IDLE_TAB_ID, make_long_live("idle", AgentStatus::Idle, false));
            s.borrow_mut().insert(RUNNING_TAB_ID, make_long_live("running", AgentStatus::Running, true));
        });

        let active = signal(IDLE_TAB_ID);
        ACTIVE_TAB.with(|c| c.set(Some(active)));

        view().flex_1().child(each(
            move || vec![active.get()],
            |id| *id,
            move |id, _| agent_view().tab(id.get_untracked() as u32).group(0).flex_1().into_element(),
        ))
    }

    struct SimScroll {
        id: u32,
        y: f32,
        content_h: f32,
        viewport_h: f32,
        applied: u32,
        anim_target: Option<f32>,
        pressable_views: HashSet<u32>,
        view_sizes: HashMap<u32, Size<Points>>,
    }

    impl SimScroll {
        fn new() -> Self {
            Self {
                id: 0,
                y: 0.0,
                content_h: 0.0,
                viewport_h: 0.0,
                applied: 0,
                anim_target: None,
                pressable_views: HashSet::new(),
                view_sizes: HashMap::new(),
            }
        }

        fn down_arrow_btn(&self) -> Option<u32> {
            self.pressable_views.iter().copied().find(|id| {
                self.view_sizes.get(id).is_some_and(|sz| {
                    (sz.width.0 - 30.0).abs() < 0.5 && (sz.height.0 - 30.0).abs() < 0.5
                })
            })
        }

        fn max_y(&self) -> f32 {
            (self.content_h - self.viewport_h).max(0.0)
        }

        fn scroll_payload(&self) -> EventPayload {
            EventPayload::Map(vec![
                ("offset", PayloadValue::Point(point(px(0.0), px(self.y)))),
                ("contentSize", PayloadValue::Size(Size::new(px(720.0), px(self.content_h)))),
                ("size", PayloadValue::Size(Size::new(px(720.0), px(self.viewport_h)))),
                ("zoomScale", PayloadValue::Number(1.0)),
            ])
        }

        fn apply_batch(&mut self, batch: &nsh_core::MountBatch, core: &mut Core<TallerMeasuredTextEngine>) -> bool {
            let mut moved = false;
            for item in &batch.items {
                match item {
                    MountItem::Create { id, kind: nsh_core::ViewKind::Scroll } => {
                        // The transcript scroll view is the first Scroll created per AgentView.
                        if self.id == 0 {
                            self.id = *id;
                        }
                    }
                    MountItem::Delete { id } => {
                        if *id == self.id {
                            self.id = 0;
                            self.y = 0.0;
                            self.content_h = 0.0;
                            self.viewport_h = 0.0;
                            self.applied = 0;
                            self.anim_target = None;
                        }
                        self.pressable_views.remove(id);
                        self.view_sizes.remove(id);
                    }
                    MountItem::Events { id, events } => {
                        if events.contains(EventKind::Press) {
                            self.pressable_views.insert(*id);
                        } else {
                            self.pressable_views.remove(id);
                        }
                    }
                    MountItem::Frame { id, frame } => {
                        self.view_sizes.insert(*id, frame.size);
                        if *id == self.id {
                            self.viewport_h = frame.size.height.0;
                        }
                    }
                    MountItem::ScrollContent { id, size } if *id == self.id => {
                        self.content_h = size.height.0;
                    }
                    MountItem::ScrollBy { id, dy, .. } if *id == self.id => {
                        self.applied += 1;
                        let max_y = self.max_y();
                        self.y = (self.y + dy.0).clamp(0.0, max_y);
                        if let Some(t) = self.anim_target.as_mut() {
                            *t = (*t + dy.0).clamp(0.0, max_y);
                        }
                        moved = true;
                    }
                    MountItem::Command { id, command: Command::ScrollTo { y, animated, .. } } if *id == self.id => {
                        self.applied += 1;
                        let target = y.0.clamp(0.0, self.max_y());
                        if *animated {
                            self.anim_target = Some(target);
                        } else {
                            self.anim_target = None;
                            self.y = target;
                            moved = true;
                        }
                    }
                    _ => {}
                }
            }
            if moved && self.id != 0 {
                core.set_scroll_offset(self.id, point(px(0.0), px(self.y)), self.applied);
                let payload = self.scroll_payload();
                let _ = core.component_event(self.id, EventKind::Scroll, &payload);
            }
            moved
        }

        fn pump(&mut self, core: &mut Core<TallerMeasuredTextEngine>) {
            let mut events = Vec::new();
            for _ in 0..40 {
                core.begin_mount_turn();
                let batch = core.commit();
                let mut activity = false;
                if let Some(ref b) = batch {
                    activity |= self.apply_batch(b, core);
                }
                events.clear();
                core.take_events(&mut events);
                for ev in events.drain(..) {
                    if let JsEvent::Event(id, kind, payload) = ev {
                        let _ = core.component_event(id, kind, &payload);
                        activity = true;
                    }
                }
                // Step an animated scroll in 3 frames, then emit ScrollEnd.
                if let Some(target) = self.anim_target {
                    let next_y = if (target - self.y).abs() <= 1.0 {
                        self.anim_target = None;
                        target
                    } else {
                        self.y + (target - self.y) * 0.45
                    };
                    self.y = next_y;
                    core.set_scroll_offset(self.id, point(px(0.0), px(self.y)), self.applied);
                    let payload = self.scroll_payload();
                    let _ = core.component_event(self.id, EventKind::Scroll, &payload);
                    if self.anim_target.is_none() {
                        let end_payload = EventPayload::Scroll(point(px(0.0), px(self.y)));
                        let _ = core.component_event(self.id, EventKind::ScrollEnd, &end_payload);
                    }
                    activity = true;
                }
                if !activity && !core.has_paced_mounts() {
                    break;
                }
            }
        }
    }

    let mut core = Core::new(TallerMeasuredTextEngine, Size::new(px(800.0), px(600.0)));
    core.mount_root(&Root::new::<TestHost>(|| ()));
    let mut sim = SimScroll::new();

    // 1. Opening IDLE tab: must land ALL the way at the real measured bottom
    //    even though culled bottom text expands when measured for real.
    let initial_batch = core.commit().expect("initial mount commits");
    sim.apply_batch(&initial_batch, &mut core);
    let initial_estimated_h = sim.content_h;
    sim.pump(&mut core);
    assert!(
        sim.content_h > initial_estimated_h + 20.0,
        "expected culled bottom text to grow when measured for real: initial={}, final={}",
        initial_estimated_h,
        sim.content_h
    );
    assert!(sim.content_h > sim.viewport_h * 2.0, "expected tall scrollable transcript, got ch={} vh={}", sim.content_h, sim.viewport_h);
    assert!(
        (sim.max_y() - sim.y).abs() <= 1.0,
        "idle tab switch must scroll all the way to the bottom: y={}, max_y={}, ch={}, vh={}",
        sim.y,
        sim.max_y(),
        sim.content_h,
        sim.viewport_h
    );
    assert!(sim.down_arrow_btn().is_none(), "down-arrow button must be hidden once settled at bottom");

    // 2. Scroll to top, append fresh never-measured messages far below the viewport,
    //    then click the down-arrow button ONCE: must retarget mid-animation and reach
    //    the true bottom in a single click.
    sim.y = 0.0;
    core.set_scroll_offset(sim.id, point(px(0.0), px(0.0)), sim.applied);
    let payload = sim.scroll_payload();
    let _ = core.component_event(sim.id, EventKind::Scroll, &payload);
    sim.pump(&mut core);
    core.apply(Op::Rust(RustOp {
        call: 10,
        run: RustCall::Op(Box::new(|_| {
            let live = SESSIONS
                .with(|s| s.borrow().get(&IDLE_TAB_ID).cloned())
                .expect("idle session");
            for i in 100..112 {
                append_assistant(
                    &live,
                    format!(
                        "Fresh unmeasured reply {i}.\n\nExtra paragraph {i} long enough to wrap across multiple lines so its real measured height exceeds nsh-core's culled text estimate.\n\nClosing line for {i}."
                    ),
                );
            }
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("append unmeasured replies");
    sim.pump(&mut core);
    let pre_click_estimated_h = sim.content_h;
    let btn = sim.down_arrow_btn().expect("down-arrow button should appear when scrolled to top");
    assert!(core.component_event(btn, EventKind::Press, &EventPayload::None));
    sim.pump(&mut core);
    assert!(
        sim.content_h > pre_click_estimated_h + 20.0,
        "expected newly appended culled text to grow during down-arrow scroll: pre={}, post={}",
        pre_click_estimated_h,
        sim.content_h
    );
    assert!(
        (sim.max_y() - sim.y).abs() <= 1.0,
        "single down-arrow click must scroll all the way to the bottom: y={}, max_y={}, ch={}, vh={}",
        sim.y,
        sim.max_y(),
        sim.content_h,
        sim.viewport_h
    );

    // 3. Switch to RUNNING tab (with spinner loader): must also land all the way at the bottom.
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            ACTIVE_TAB.with(|c| c.get().expect("active signal").set(RUNNING_TAB_ID));
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("switch tab");
    let switch_batch = core.commit().expect("tab switch commits");
    sim.apply_batch(&switch_batch, &mut core);
    let running_estimated_h = sim.content_h;
    sim.pump(&mut core);
    assert!(
        sim.content_h > running_estimated_h + 20.0,
        "expected running tab culled text to grow when measured: initial={}, final={}",
        running_estimated_h,
        sim.content_h
    );
    assert!(sim.content_h > sim.viewport_h * 2.0);
    assert!(
        (sim.max_y() - sim.y).abs() <= 1.0,
        "running tab switch with spinner must scroll all the way to the bottom: y={}, max_y={}, ch={}, vh={}",
        sim.y,
        sim.max_y(),
        sim.content_h,
        sim.viewport_h
    );

    // Clean up session state.
    let _ = core.apply(Op::Rust(RustOp {
        call: 2,
        run: RustCall::Op(Box::new(|_| {
            close(IDLE_TAB_ID);
            close(RUNNING_TAB_ID);
            ACTIVE_TAB.with(|c| c.set(None));
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
}

#[test]
fn scroll_anchor_and_tail_seek_restore_handle_mid_top_culled_and_user_cancel() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let (_owner, entries) = Owner::detached().run(|| {
                create_root(|| {
                    (1_u64..=10)
                        .map(|k| ThreadEntry {
                            key: k,
                            kind: EntryKind::Assistant {
                                text: signal(format!("Entry {k}")),
                                streaming: signal(false),
                                turn_meta: signal(None),
                            },
                        })
                        .collect::<Vec<_>>()
                })
            });

            // Mounted entries 4..=7 around scroll_y = 630; even if offscreen estimates
            // for 1..=3 differ wildly, compute_scroll_anchor picks mounted entry 5.
            let mut mounted = HashMap::new();
            mounted.insert(4, (450.0, 140.0)); // 450..602 (with 12px gap)
            mounted.insert(5, (602.0, 150.0)); // 602..764
            mounted.insert(6, (764.0, 120.0));
            let mut measured = HashMap::new();
            for k in 1_u64..=10 {
                measured.insert(k, 140.0);
            }

            let anchor = compute_scroll_anchor(&entries, &mounted, &measured, 630.0).expect("anchor");
            assert_eq!(anchor, ScrollAnchor { key: 5, offset: 28.0 });

            // Direct hit when entry 5 is mounted at a shifted origin (e.g. culled entries
            // above shrank on remount): resolves exact origin + offset.
            let mut shifted_mounted = HashMap::new();
            shifted_mounted.insert(5, (480.0, 150.0));
            let saved = SavedScroll { y: 630.0, anchor: Some(anchor) };
            assert_eq!(
                resolve_restore_target(saved, &entries, &shifted_mounted, &measured),
                (508.0, true)
            );

            // Extrapolation when entry 5 is not mounted yet, using nearest mounted entry 8:
            let mut far_mounted = HashMap::new();
            far_mounted.insert(8, (1100.0, 140.0));
            let (extrap_y, exact) = resolve_restore_target(saved, &entries, &far_mounted, &measured);
            assert!(!exact);
            // 3 entries (5, 6, 7) * (140 + 12) = 456 above entry 8 -> 1100 - 456 + 28 = 672
            assert!((extrap_y - 672.0).abs() < 0.5, "got {extrap_y}");

            // Top-of-transcript saved scroll (y = 0.0, follow_tail = false) mounts Idle at y = 0.
            let top_saved = SavedScroll { y: 0.0, anchor: Some(ScrollAnchor { key: 1, offset: -16.0 }) };
            let mut top_state = TailSeekState::for_mount(false, Some(top_saved));
            assert_eq!(top_state.seek, BottomSeek::Idle);
            assert_eq!(top_state.on_viewport_layout(600.0, false, false).cmd, ScrollCmd::None);
            assert_eq!(top_state.on_content_layout(4000.0, false, false).cmd, ScrollCmd::None);

            // Mid-transcript restore clamps to initial estimated max_y, then advances when
            // culled content grows, refines on exact anchor hit, and cancels on user wheel.
            let mut s = TailSeekState::for_mount(false, Some(SavedScroll { y: 2400.0, anchor: Some(anchor) }));
            assert!(s.is_restoring());
            assert_eq!(s.on_viewport_layout(600.0, false, false).cmd, ScrollCmd::None);
            // Initial estimated content height 2200 -> max_y = 1600, so SnapTo clamps to 1600.
            let a1 = s.on_content_layout(2200.0, false, false);
            assert_eq!(a1.cmd, ScrollCmd::SnapTo(1600.0));
            let (follow, a2) = s.on_scroll(1600.0, 2200.0, 600.0, false);
            assert!(!follow);
            assert_eq!(a2.cmd, ScrollCmd::None);
            // Culled content expands to 3600 -> max_y = 3000 -> advances to full 2400.
            let a3 = s.on_content_layout(3600.0, false, false);
            assert_eq!(a3.cmd, ScrollCmd::SnapTo(2400.0));
            let (follow, _) = s.on_scroll(2400.0, 3600.0, 600.0, false);
            assert!(!follow);
            // Exact anchor hit refines to 2180.
            let a4 = s.on_restore_target(2180.0, true);
            assert_eq!(a4.cmd, ScrollCmd::SnapTo(2180.0));
            let (follow, _) = s.on_scroll(2180.0, 3600.0, 600.0, false);
            assert!(!follow);
            // Manual wheel scroll while content height is stable cancels Restore immediately.
            let (follow, a5) = s.on_scroll(2050.0, 3600.0, 600.0, false);
            assert!(!follow);
            assert_eq!(s.seek, BottomSeek::Idle);
            assert!(a5.cancel_timer);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("test runs in core");
}

#[test]
fn agent_view_preserves_scroll_position_across_tab_switches() {
    use nsh_core::{
        ApproxTextEngine, AttachmentAlignments, AttributedText, Command, Core, EventKind, EventPayload,
        MountItem, Op, PayloadValue, TextEngine, TextLayout,
        element::{JsEvent, Root, RustCall, RustOp, ToJs},
    };
    use crate::{collapse::Collapse, settings::Settings, state::AgentTab};

    #[derive(Clone, Copy)]
    struct TallerMeasuredTextEngine;

    impl TextEngine for TallerMeasuredTextEngine {
        type Prepared = <ApproxTextEngine as TextEngine>::Prepared;

        fn prepare(&self, text: &AttributedText) -> Self::Prepared {
            ApproxTextEngine.prepare(text)
        }

        fn prepare_aligned(&self, text: &AttributedText, alignments: &AttachmentAlignments) -> Self::Prepared {
            ApproxTextEngine.prepare_aligned(text, alignments)
        }

        fn first_baseline(&self, prepared: &Self::Prepared, max_width: Points) -> Option<Points> {
            ApproxTextEngine.first_baseline(prepared, max_width).map(|b| Points(b.0 * 1.45))
        }

        fn measure(&self, prepared: &Self::Prepared, max_width: Option<Points>) -> Size<Points> {
            let sz = ApproxTextEngine.measure(prepared, max_width);
            Size::new(sz.width, Points((sz.height.0 * 1.45).ceil()))
        }

        fn layout(&self, prepared: &Self::Prepared, size: Size<Points>) -> TextLayout {
            ApproxTextEngine.layout(prepared, size)
        }
    }

    const TAB_A: u64 = 999_911;
    const TAB_B: u64 = 999_912;
    const TAB_VIRTUAL: u64 = 999_913;

    thread_local! {
        static ACTIVE_TAB_PRESERVE: Cell<Option<Signal<u64>>> = const { Cell::new(None) };
    }

    fn make_live(tag: &str, turns: usize) -> LiveAgent {
        let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
            create_root(|| {
                let mut list = Vec::new();
                for i in 0..turns {
                    list.push(ThreadEntry {
                        key: next_key(),
                        kind: EntryKind::User {
                            text: signal(format!("[{tag}] User turn {i}: inspect module {i}.")),
                            attachments: signal(Vec::new()),
                            animate_in: signal(None),
                        },
                    });
                    list.push(ThreadEntry {
                        key: next_key(),
                        kind: EntryKind::Assistant {
                            text: signal(format!(
                                "[{tag}] Assistant reply {i}.\n\n[{tag}] Detailed paragraph for turn {i} that wraps across multiple lines so real measured height differs substantially from culled height estimates.\n\n[{tag}] Conclusion for turn {i}."
                            )),
                            streaming: signal(false),
                            turn_meta: signal(None),
                        },
                    });
                }
                (
                    signal(list),
                    signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                    signal(Vec::new()),
                    signal(None),
                )
            })
        });
        LiveAgent {
            owner,
            agent_name: owner.run(|| signal("Agent".into())),
            harness: "omp".into(),
            cwd: "/tmp".into(),
            client: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(1)),
            entries,
            tool_calls: Rc::new(RefCell::new(HashMap::new())),
            permission: owner.run(|| signal(None)),
            permission_queue_len: owner.run(|| signal(0)),
            permission_queue: owner.run(|| signal(Vec::new())),
            permission_cursor: owner.run(|| signal(0)),
            pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
            question: owner.run(|| signal(None)),
            pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
            pending_ask_input: Rc::new(RefCell::new(None)),
            turn_had_ask_tool: Rc::new(Cell::new(false)),
            turn_had_elicitation: Rc::new(Cell::new(false)),
            answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
            pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
            turn_pr_refreshed: Rc::new(Cell::new(false)),
            last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
            error: owner.run(|| signal(None)),
            composer_segments,
            attachments,
            queued_prompts: owner.run(|| signal(Vec::new())),
            prompt_nav: owner.run(|| signal(None)),
            supports_steering: owner.run(|| signal(false)),
            force_dispatch_on_cancel: Rc::new(Cell::new(false)),
            local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
            submit_pulse: owner.run(|| signal((0, false))),
            pending_focus,
            last_focused_target: Rc::new(Cell::new(None)),
            next_image_num: Rc::new(Cell::new(1)),
            status: owner.run(|| signal(AgentStatus::Idle)),
            model: owner.run(|| signal(None)),
            models: owner.run(|| signal(None)),
            modes: owner.run(|| signal(None)),
            config_options: owner.run(|| signal(Vec::new())),
            plan: owner.run(|| signal(Vec::new())),
            activity_status: owner.run(|| signal(None)),
            last_turn_usage: Rc::new(RefCell::new(None)),
            turn_started_at_ms: Rc::new(Cell::new(None)),
            turn_edited_files: Rc::new(RefCell::new(Vec::new())),
            path_cache_rev: owner.run(|| signal(0)),
            usage: owner.run(|| signal(None)),
            applied_default_mode: Rc::new(Cell::new(false)),
            commands: owner.run(|| signal(Vec::new())),
            follow_tail: Rc::new(Cell::new(true)),
            scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
            started_at_ms: 0.0,
            wave_played: Rc::new(Cell::new(true)),
            active_todo: owner.run(|| signal(None)),
            active_todo_expanded: owner.run(|| signal(true)),
            superseded_todos: owner.run(|| signal(HashSet::new())),
            parked_walk: owner.run(|| signal(None)),
            paused_walk_badge: owner.run(|| signal(None)),
            parked_overlay: owner.run(|| signal(None)),
            parked_count: owner.run(|| signal(0)),
            pending_queue_clear: Rc::new(RefCell::new(None)),
            pending_reload: Rc::new(RefCell::new(None)),
            spawned_mcp_servers: owner.run(|| signal(Vec::new())),
            mcp_drift_dismissed_rev: owner.run(|| signal(0)),
            outage: OutageSignals::new(owner),
            mcp_auth: McpAuthSignals::new(owner),
        }
    }

    #[component]
    fn TestPreserveHost() -> impl IntoElement {
        theme::provide();
        let make_tab = |id: u64, label: &str| AgentTab {
            id,
            cwd: "/tmp".into(),
            program: "omp".into(),
            args: vec!["acp".into()],
            label: label.into(),
            command: "omp acp".into(),
            status: AgentStatus::Idle,
            session_id: None,
            daemon_session_id: None,
            model: None,
            prompt: None,
        };
        let shell = Shell {
            settings: signal(Settings {
                directory: "/tmp".into(),
                home: "/tmp".into(),
                tabs: Vec::new(),
                pinned: Vec::new(),
                groups: Vec::new(),
                group_ids: Default::default(),
                bookmarks: Default::default(),
                commands: Default::default(),
                extra: Default::default(),
            }),
            terms: signal(Vec::new()),
            docs: signal(Vec::new()),
            webs: signal(Vec::new()),
            agents: signal(vec![
                make_tab(TAB_A, "tab-a"),
                make_tab(TAB_B, "tab-b"),
                make_tab(TAB_VIRTUAL, "tab-virtual"),
            ]),
            changes: signal(Vec::new()),
            settings_tab: signal(None),
            columns: signal(HashMap::new()),
            statuses: signal(HashMap::new()),
            pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
            sidebar_open: signal(true),
            collapse: signal(Collapse::default()),
            collapse_tick: signal(0),
            panes_overlay: signal(false),
            focus_pending: signal(false),
            key_terminal: signal(None),
            run_id: signal(0),
        };
        provide_context(shell);

        SESSIONS.with(|s| {
            s.borrow_mut().insert(TAB_A, make_live("a", 24));
            s.borrow_mut().insert(TAB_B, make_live("b", 12));
            s.borrow_mut().insert(TAB_VIRTUAL, make_live("virt", 40)); // 80 entries >= VIRTUALIZE_THRESHOLD
        });

        let active = signal(TAB_A);
        ACTIVE_TAB_PRESERVE.with(|c| c.set(Some(active)));

        view().flex_1().child(each(
            move || vec![active.get()],
            |id| *id,
            move |id, _| agent_view().tab(id.get_untracked() as u32).group(0).flex_1().into_element(),
        ))
    }

    struct SimScroll {
        id: u32,
        y: f32,
        content_h: f32,
        viewport_h: f32,
        applied: u32,
        anim_target: Option<f32>,
        pressable_views: HashSet<u32>,
        view_sizes: HashMap<u32, Size<Points>>,
    }

    impl SimScroll {
        fn new() -> Self {
            Self {
                id: 0,
                y: 0.0,
                content_h: 0.0,
                viewport_h: 0.0,
                applied: 0,
                anim_target: None,
                pressable_views: HashSet::new(),
                view_sizes: HashMap::new(),
            }
        }

        fn down_arrow_btn(&self) -> Option<u32> {
            self.pressable_views.iter().copied().find(|id| {
                self.view_sizes.get(id).is_some_and(|sz| {
                    (sz.width.0 - 30.0).abs() < 0.5 && (sz.height.0 - 30.0).abs() < 0.5
                })
            })
        }

        fn max_y(&self) -> f32 {
            (self.content_h - self.viewport_h).max(0.0)
        }

        fn scroll_payload(&self) -> EventPayload {
            EventPayload::Map(vec![
                ("offset", PayloadValue::Point(point(px(0.0), px(self.y)))),
                ("contentSize", PayloadValue::Size(Size::new(px(720.0), px(self.content_h)))),
                ("size", PayloadValue::Size(Size::new(px(720.0), px(self.viewport_h)))),
                ("zoomScale", PayloadValue::Number(1.0)),
            ])
        }

        fn user_scroll_to(&mut self, core: &mut Core<TallerMeasuredTextEngine>, target_y: f32) {
            // Simulate a user drag/wheel scroll so any active seek cancels cleanly.
            let _ = core.component_event(
                self.id,
                EventKind::ScrollDragStart,
                &EventPayload::Scroll(point(px(0.0), px(self.y))),
            );
            self.y = target_y.clamp(0.0, self.max_y());
            core.set_scroll_offset(self.id, point(px(0.0), px(self.y)), self.applied);
            let payload = self.scroll_payload();
            let _ = core.component_event(self.id, EventKind::Scroll, &payload);
            let _ = core.component_event(
                self.id,
                EventKind::ScrollDragEnd,
                &EventPayload::Scroll(point(px(0.0), px(self.y))),
            );
            let _ = core.component_event(
                self.id,
                EventKind::ScrollEnd,
                &EventPayload::Scroll(point(px(0.0), px(self.y))),
            );
            self.pump(core);
        }

        fn apply_batch(&mut self, batch: &nsh_core::MountBatch, core: &mut Core<TallerMeasuredTextEngine>) -> bool {
            let mut moved = false;
            for item in &batch.items {
                match item {
                    MountItem::Create { id, kind: nsh_core::ViewKind::Scroll } => {
                        if self.id == 0 {
                            self.id = *id;
                        }
                    }
                    MountItem::Delete { id } => {
                        if *id == self.id {
                            self.id = 0;
                            self.y = 0.0;
                            self.content_h = 0.0;
                            self.viewport_h = 0.0;
                            self.applied = 0;
                            self.anim_target = None;
                        }
                        self.pressable_views.remove(id);
                        self.view_sizes.remove(id);
                    }
                    MountItem::Events { id, events } => {
                        if events.contains(EventKind::Press) {
                            self.pressable_views.insert(*id);
                        } else {
                            self.pressable_views.remove(id);
                        }
                    }
                    MountItem::Frame { id, frame } => {
                        self.view_sizes.insert(*id, frame.size);
                        if *id == self.id {
                            self.viewport_h = frame.size.height.0;
                        }
                    }
                    MountItem::ScrollContent { id, size } if *id == self.id => {
                        self.content_h = size.height.0;
                    }
                    MountItem::ScrollBy { id, dy, .. } if *id == self.id => {
                        self.applied += 1;
                        let max_y = self.max_y();
                        self.y = (self.y + dy.0).clamp(0.0, max_y);
                        if let Some(t) = self.anim_target.as_mut() {
                            *t = (*t + dy.0).clamp(0.0, max_y);
                        }
                        moved = true;
                    }
                    MountItem::Command { id, command: Command::ScrollTo { y, animated, .. } } if *id == self.id => {
                        self.applied += 1;
                        let target = y.0.clamp(0.0, self.max_y());
                        if *animated {
                            self.anim_target = Some(target);
                        } else {
                            self.anim_target = None;
                            self.y = target;
                            moved = true;
                        }
                    }
                    _ => {}
                }
            }
            if moved && self.id != 0 {
                core.set_scroll_offset(self.id, point(px(0.0), px(self.y)), self.applied);
                let payload = self.scroll_payload();
                let _ = core.component_event(self.id, EventKind::Scroll, &payload);
            }
            moved
        }

        fn pump(&mut self, core: &mut Core<TallerMeasuredTextEngine>) {
            let mut events = Vec::new();
            for _ in 0..50 {
                core.begin_mount_turn();
                let batch = core.commit();
                let mut activity = false;
                if let Some(ref b) = batch {
                    activity |= self.apply_batch(b, core);
                }
                events.clear();
                core.take_events(&mut events);
                for ev in events.drain(..) {
                    if let JsEvent::Event(id, kind, payload) = ev {
                        let _ = core.component_event(id, kind, &payload);
                        activity = true;
                    }
                }
                if let Some(target) = self.anim_target {
                    let next_y = if (target - self.y).abs() <= 1.0 {
                        self.anim_target = None;
                        target
                    } else {
                        self.y + (target - self.y) * 0.45
                    };
                    self.y = next_y;
                    core.set_scroll_offset(self.id, point(px(0.0), px(self.y)), self.applied);
                    let payload = self.scroll_payload();
                    let _ = core.component_event(self.id, EventKind::Scroll, &payload);
                    if self.anim_target.is_none() {
                        let end_payload = EventPayload::Scroll(point(px(0.0), px(self.y)));
                        let _ = core.component_event(self.id, EventKind::ScrollEnd, &end_payload);
                    }
                    activity = true;
                }
                if !activity && !core.has_paced_mounts() {
                    break;
                }
            }
        }
    }

    let switch_to = |core: &mut Core<TallerMeasuredTextEngine>, sim: &mut SimScroll, tab_id: u64, call: u32| {
        core.apply(Op::Rust(RustOp {
            call,
            run: RustCall::Op(Box::new(move |_| {
                ACTIVE_TAB_PRESERVE.with(|c| c.get().expect("active signal").set(tab_id));
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("switch tab");
        if let Some(batch) = core.commit() {
            sim.apply_batch(&batch, core);
        }
        sim.pump(core);
    };

    let mut core = Core::new(TallerMeasuredTextEngine, Size::new(px(800.0), px(600.0)));
    core.mount_root(&Root::new::<TestPreserveHost>(|| ()));
    let mut sim = SimScroll::new();
    let initial_batch = core.commit().expect("initial mount");
    sim.apply_batch(&initial_batch, &mut core);
    sim.pump(&mut core);

    // 1. Tab A initially lands at the bottom.
    assert!((sim.max_y() - sim.y).abs() <= 1.0, "initial mount should land at bottom: y={} max_y={}", sim.y, sim.max_y());

    // 2. Scroll Tab A up to the middle, switch to Tab B, and switch back to Tab A.
    //    First scroll through the top so entries above our reading position are
    //    measured for real (the hardest culling case on remount).
    sim.user_scroll_to(&mut core, 0.0);
    let mid_y = (sim.max_y() * 0.45).round();
    sim.user_scroll_to(&mut core, mid_y);
    let saved_before_switch = SESSIONS.with(|s| {
        let live = s.borrow().get(&TAB_A).cloned().expect("tab A");
        assert!(!live.follow_tail.get(), "scrolling up should clear follow_tail");
        live.scroll_memory.borrow().saved.expect("saved scroll should be recorded")
    });
    assert!(
        (saved_before_switch.y - sim.y).abs() <= 2.0,
        "saved_before_switch.y={} vs sim.y={} (requested mid_y={})",
        saved_before_switch.y,
        sim.y,
        mid_y
    );
    assert!(sim.down_arrow_btn().is_some(), "down-arrow should be visible when scrolled up");

    switch_to(&mut core, &mut sim, TAB_B, 10);
    assert!((sim.max_y() - sim.y).abs() <= 1.0, "Tab B should land at its bottom");

    switch_to(&mut core, &mut sim, TAB_A, 11);
    let follow_after = SESSIONS.with(|s| s.borrow().get(&TAB_A).unwrap().follow_tail.get());
    assert!(!follow_after, "returning to scrolled-up Tab A must keep follow_tail=false");
    assert!(
        sim.y > 100.0 && sim.y < sim.max_y() - 100.0,
        "returning to scrolled-up Tab A must not jump to top or bottom: y={}, max_y={}",
        sim.y,
        sim.max_y()
    );
    assert!(sim.down_arrow_btn().is_some(), "down-arrow must remain visible after restoring mid-transcript");
    let restored_y_first = sim.y;
    // Trigger an Idle save at the exact restored y without moving to verify the
    // viewport is anchored to the exact same entry + pixel offset.
    sim.user_scroll_to(&mut core, restored_y_first);
    let saved_after_switch = SESSIONS.with(|s| {
        s.borrow()
            .get(&TAB_A)
            .unwrap()
            .scroll_memory
            .borrow()
            .saved
            .expect("saved after switch")
    });
    let before_anchor = saved_before_switch.anchor.expect("anchor before switch");
    let after_anchor = saved_after_switch.anchor.expect("anchor after switch");
    assert_eq!(
        after_anchor.key, before_anchor.key,
        "returning to Tab A must land on the exact same anchor entry: before={:?} after={:?}",
        before_anchor, after_anchor
    );
    assert!(
        (after_anchor.offset - before_anchor.offset).abs() <= 2.0,
        "returning to Tab A must land at the same offset within the anchor entry: before={:?} after={:?}",
        before_anchor, after_anchor
    );

    // 2b. Mouse-wheel scroll up (EventKind::Scroll without ScrollDragStart) also
    //     persists and restores cleanly across tab switches.
    let wheel_y = (sim.y - 220.0).max(40.0);
    sim.y = wheel_y;
    core.set_scroll_offset(sim.id, point(px(0.0), px(sim.y)), sim.applied);
    let wheel_payload = sim.scroll_payload();
    let _ = core.component_event(sim.id, EventKind::Scroll, &wheel_payload);
    sim.pump(&mut core);
    let wheel_saved = SESSIONS.with(|s| {
        s.borrow()
            .get(&TAB_A)
            .unwrap()
            .scroll_memory
            .borrow()
            .saved
            .expect("wheel saved scroll")
    });
    switch_to(&mut core, &mut sim, TAB_B, 24);
    switch_to(&mut core, &mut sim, TAB_A, 25);
    let restored_y_first = sim.y;
    sim.user_scroll_to(&mut core, restored_y_first);
    let wheel_after = SESSIONS.with(|s| {
        s.borrow()
            .get(&TAB_A)
            .unwrap()
            .scroll_memory
            .borrow()
            .saved
            .expect("wheel saved after switch")
    });
    let wheel_before_anchor = wheel_saved.anchor.expect("wheel before anchor");
    let wheel_after_anchor = wheel_after.anchor.expect("wheel after anchor");
    assert_eq!(
        wheel_after_anchor.key, wheel_before_anchor.key,
        "wheel-scrolled position must restore exact anchor entry: before={:?} after={:?}",
        wheel_before_anchor, wheel_after_anchor
    );
    assert!(
        (wheel_after_anchor.offset - wheel_before_anchor.offset).abs() <= 2.0,
        "wheel-scrolled position must restore exact offset within anchor entry: before={:?} after={:?}",
        wheel_before_anchor, wheel_after_anchor
    );

    // 3. Switch away, stream new replies into Tab A while unmounted, and switch back:
    //    must remain at the user's reading position instead of jumping to the new bottom.
    switch_to(&mut core, &mut sim, TAB_B, 12);
    core.apply(Op::Rust(RustOp {
        call: 13,
        run: RustCall::Op(Box::new(|_| {
            let live = SESSIONS.with(|s| s.borrow().get(&TAB_A).cloned().unwrap());
            for i in 200..208 {
                append_assistant(
                    &live,
                    format!("Background reply {i}.\n\nMore prose for {i} so content grows significantly."),
                );
            }
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("append replies while unmounted");
    switch_to(&mut core, &mut sim, TAB_A, 14);
    assert!(
        (sim.y - restored_y_first).abs() <= 2.0,
        "background replies while away must not move scrolled-up reading position: before={}, after={}, max_y={}",
        restored_y_first,
        sim.y,
        sim.max_y()
    );
    assert!(sim.down_arrow_btn().is_some());

    // 4. Scroll Tab A all the way to the very top (y = 0), switch to Tab B and back:
    //    must stay at y = 0 (not snap to bottom).
    sim.user_scroll_to(&mut core, 0.0);
    assert!(sim.y <= 0.5);
    switch_to(&mut core, &mut sim, TAB_B, 15);
    switch_to(&mut core, &mut sim, TAB_A, 16);
    assert!(
        sim.y <= 0.5,
        "returning to Tab A scrolled to top must stay at y=0, got y={}, max_y={}",
        sim.y,
        sim.max_y()
    );
    assert!(sim.down_arrow_btn().is_some());

    // 5. Click down-arrow once -> reaches bottom & re-enables follow_tail;
    //    switch away, append more replies, switch back -> lands at new bottom.
    let btn = sim.down_arrow_btn().expect("down-arrow button");
    assert!(core.component_event(btn, EventKind::Press, &EventPayload::None));
    sim.pump(&mut core);
    assert!((sim.max_y() - sim.y).abs() <= 1.0, "down-arrow click must reach bottom");
    assert!(SESSIONS.with(|s| s.borrow().get(&TAB_A).unwrap().follow_tail.get()));
    switch_to(&mut core, &mut sim, TAB_B, 17);
    core.apply(Op::Rust(RustOp {
        call: 18,
        run: RustCall::Op(Box::new(|_| {
            let live = SESSIONS.with(|s| s.borrow().get(&TAB_A).cloned().unwrap());
            for i in 300..306 {
                append_assistant(&live, format!("Tail reply {i}.\n\nExtra tail content {i}."));
            }
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("append tail replies");
    switch_to(&mut core, &mut sim, TAB_A, 19);
    assert!(
        (sim.max_y() - sim.y).abs() <= 1.0,
        "tab left at bottom must follow new replies to true bottom: y={}, max_y={}",
        sim.y,
        sim.max_y()
    );
    assert!(sim.down_arrow_btn().is_none());

    // 6. Virtualized session (80 entries >= VIRTUALIZE_THRESHOLD): scroll to middle,
    //    switch to Tab B and back -> must restore the exact mid-transcript offset.
    switch_to(&mut core, &mut sim, TAB_VIRTUAL, 20);
    assert!((sim.max_y() - sim.y).abs() <= 1.0, "virtualized tab initially lands at bottom");
    let virt_mid = (sim.max_y() * 0.5).round();
    sim.user_scroll_to(&mut core, virt_mid);
    let virt_y_before = sim.y;
    assert!(virt_y_before > 500.0 && virt_y_before < sim.max_y() - 500.0);
    switch_to(&mut core, &mut sim, TAB_B, 21);
    switch_to(&mut core, &mut sim, TAB_VIRTUAL, 22);
    assert!(
        (sim.y - virt_y_before).abs() <= 2.0,
        "virtualized tab switch must restore exact scroll offset: before={}, after={}, max_y={}",
        virt_y_before,
        sim.y,
        sim.max_y()
    );
    assert!(!SESSIONS.with(|s| s.borrow().get(&TAB_VIRTUAL).unwrap().follow_tail.get()));
    assert!(sim.down_arrow_btn().is_some());

    // Clean up session state.
    let _ = core.apply(Op::Rust(RustOp {
        call: 23,
        run: RustCall::Op(Box::new(|_| {
            close(TAB_A);
            close(TAB_B);
            close(TAB_VIRTUAL);
            ACTIVE_TAB_PRESERVE.with(|c| c.set(None));
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
}

#[test]
fn composer_submit_buttons_do_not_remount_while_typing() {
    use nsh_core::{
        ApproxTextEngine, Core, EventKind, MountItem, Op,
        element::{Root, RustCall, RustOp, ToJs},
    };
    use crate::{collapse::Collapse, settings::Settings};

    thread_local! {
        static LIVE: RefCell<Option<LiveAgent>> = const { RefCell::new(None) };
    }

    #[component]
    fn TestComposerHost() -> impl IntoElement {
        theme::provide();
        let shell = Shell {
            settings: signal(Settings {
                directory: "/tmp".into(),
                home: "/tmp".into(),
                tabs: Vec::new(),
                pinned: Vec::new(),
                groups: Vec::new(),
                group_ids: Default::default(),
                bookmarks: Default::default(),
                commands: Default::default(),
                extra: Default::default(),
            }),
            terms: signal(Vec::new()),
            docs: signal(Vec::new()),
            webs: signal(Vec::new()),
            agents: signal(Vec::new()),
            changes: signal(Vec::new()),
            settings_tab: signal(None),
            columns: signal(HashMap::new()),
            statuses: signal(HashMap::new()),
            pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
            sidebar_open: signal(true),
            collapse: signal(Collapse::default()),
            collapse_tick: signal(0),
            panes_overlay: signal(false),
            focus_pending: signal(false),
            key_terminal: signal(None),
            run_id: signal(0),
        };
        provide_context(shell);

        let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
            create_root(|| {
                (
                    signal(Vec::new()),
                    signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                    signal(Vec::new()),
                    signal(None),
                )
            })
        });
        let live = LiveAgent {
            owner,
            agent_name: owner.run(|| signal("Agent".into())),
            harness: "omp".into(),
            cwd: "/tmp".into(),
            client: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(1)),
            entries,
            tool_calls: Rc::new(RefCell::new(HashMap::new())),
            permission: owner.run(|| signal(None)),
            permission_queue_len: owner.run(|| signal(0)),
                permission_queue: owner.run(|| signal(Vec::new())),
                permission_cursor: owner.run(|| signal(0)),
            pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
            question: owner.run(|| signal(None)),
            pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
            pending_ask_input: Rc::new(RefCell::new(None)),
            turn_had_ask_tool: Rc::new(Cell::new(false)),
            turn_had_elicitation: Rc::new(Cell::new(false)),
            answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
            pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
            turn_pr_refreshed: Rc::new(Cell::new(false)),
            last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
            error: owner.run(|| signal(None)),
            composer_segments,
            attachments,
            queued_prompts: owner.run(|| signal(Vec::new())),
            prompt_nav: owner.run(|| signal(None)),
            supports_steering: owner.run(|| signal(false)),
            force_dispatch_on_cancel: Rc::new(Cell::new(false)),
            local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
            submit_pulse: owner.run(|| signal((0, false))),
            pending_focus,
            last_focused_target: Rc::new(Cell::new(None)),
            next_image_num: Rc::new(Cell::new(1)),
            status: owner.run(|| signal(AgentStatus::Running)),
            model: owner.run(|| signal(None)),
            models: owner.run(|| signal(None)),
            modes: owner.run(|| signal(None)),
            config_options: owner.run(|| signal(Vec::new())),
            plan: owner.run(|| signal(Vec::new())),
            activity_status: owner.run(|| signal(None)),
            last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
            usage: owner.run(|| signal(None)),
            applied_default_mode: Rc::new(Cell::new(false)),
            commands: owner.run(|| signal(Vec::new())),
            follow_tail: Rc::new(Cell::new(true)),
            scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
            started_at_ms: 0.0,
            wave_played: Rc::new(Cell::new(true)),
            active_todo: owner.run(|| signal(None)),
            active_todo_expanded: owner.run(|| signal(true)),
            superseded_todos: owner.run(|| signal(HashSet::new())),
            parked_walk: owner.run(|| signal(None)),
            paused_walk_badge: owner.run(|| signal(None)),
            parked_overlay: owner.run(|| signal(None)),
            parked_count: owner.run(|| signal(0)),
            pending_queue_clear: Rc::new(RefCell::new(None)),
            pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
            outage: OutageSignals::new(owner),
            mcp_auth: McpAuthSignals::new(owner),
        };
        LIVE.with(|slot| *slot.borrow_mut() = Some(live.clone()));

        let composer_focus = ComposerFocus::new(shell, 0, computed(|| true), None, live.composer_segments, live.pending_focus, live.last_focused_target.clone());
        view()
            .w_full()
            .child(composer(shell, 999_903, live, composer_focus))
    }

    #[derive(Default)]
    struct ButtonTracker {
        pressable: HashSet<u32>,
        sizes: HashMap<u32, Size<Points>>,
        parents: HashMap<u32, u32>,
    }

    impl ButtonTracker {
        fn apply(&mut self, batch: &nsh_core::MountBatch) -> Vec<u32> {
            let mut deleted = Vec::new();
            for item in &batch.items {
                match item {
                    MountItem::Insert { child, parent, .. } => {
                        self.parents.insert(*child, *parent);
                    }
                    MountItem::Delete { id } => {
                        deleted.push(*id);
                        self.pressable.remove(id);
                        self.sizes.remove(id);
                        self.parents.remove(id);
                    }
                    MountItem::Events { id, events } => {
                        if events.contains(EventKind::Press) {
                            self.pressable.insert(*id);
                        } else {
                            self.pressable.remove(id);
                        }
                    }
                    MountItem::Frame { id, frame } => {
                        self.sizes.insert(*id, frame.size);
                    }
                    _ => {}
                }
            }
            deleted
        }
        fn buttons_32h(&self) -> Vec<u32> {
            let mut ids: Vec<u32> = self
                .pressable
                .iter()
                .copied()
                .filter(|id| self.sizes.get(id).is_some_and(|sz| (sz.height.0 - 32.0).abs() < 0.5))
                .collect();
            ids.sort_unstable();
            ids
        }
    }

    fn set_text(core: &mut Core<ApproxTextEngine>, next: &str) {
        let owned = next.to_owned();
        core.apply(Op::Rust(RustOp {
            call: 1,
            run: RustCall::Op(Box::new(move |_| {
                LIVE.with(|slot| {
                    let live = slot.borrow().as_ref().expect("live").clone();
                    let seg = live.composer_segments.with_untracked(|segs| segs[0].text_signal());
                    seg.set(owned);
                });
                Ok(Box::new(()) as Box<dyn ToJs>)
            })),
        }))
        .expect("set composer text");
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    core.mount_root(&Root::new::<TestComposerHost>(|| ()));
    let mut tracker = ButtonTracker::default();
    tracker.apply(&core.commit().expect("initial mount"));

    // Initially busy with empty draft: only the primary stop button is mounted.
    let initial_btns = tracker.buttons_32h();
    assert_eq!(initial_btns.len(), 1, "expected only primary button initially");
    let primary_id = initial_btns[0];

    // First non-empty character mounts the queue submit button once.
    set_text(&mut core, "h");
    let deleted = tracker.apply(&core.commit().expect("first char"));
    assert!(!deleted.contains(&primary_id), "primary button should not remount on first char");
    let btns = tracker.buttons_32h();
    assert_eq!(btns.len(), 2, "expected queue submit + primary stop button while busy with draft");
    let queue_id = btns.into_iter().find(|&id| id != primary_id).expect("queue button id");
    let queue_holder_id = *tracker.parents.get(&queue_id).expect("queue button holder id");

    // Subsequent keystrokes while busy must NOT unmount/remount either button or the animated holder.
    for draft in ["he", "hel", "hell", "hello", "hello world"] {
        set_text(&mut core, draft);
        if let Some(batch) = core.commit() {
            let deleted = tracker.apply(&batch);
            assert!(
                !deleted.contains(&queue_holder_id),
                "queue submit button holder remounted while typing {draft:?}"
            );
            assert!(
                !deleted.contains(&queue_id),
                "queue submit button remounted while typing {draft:?}"
            );
            assert!(
                !deleted.contains(&primary_id),
                "primary button remounted while typing {draft:?}"
            );
        }
        assert_eq!(
            tracker.buttons_32h(),
            {
                let mut expected = vec![primary_id, queue_id];
                expected.sort_unstable();
                expected
            },
            "button IDs changed while typing {draft:?}"
        );
    }

    // Entering a parked walk and typing `@q` then a note keeps the `+ Enqueue` button stable.
    core.apply(Op::Rust(RustOp {
        call: 2,
        run: RustCall::Op(Box::new(|_| {
            LIVE.with(|slot| {
                let live = slot.borrow().as_ref().expect("live").clone();
                live.parked_walk.set(Some(WalkState::new(
                    vec!["Follow up on retry".into()],
                    false,
                )));
            });
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("enter walk");
    if let Some(batch) = core.commit() {
        tracker.apply(&batch);
    }

    set_text(&mut core, "@q");
    tracker.apply(&core.commit().expect("type @q"));
    let enqueue_id = tracker
        .buttons_32h()
        .into_iter()
        .find(|&id| id != primary_id)
        .expect("+ Enqueue button id");
    for draft in ["@q ", "@q f", "@q fi", "@q fix"] {
        set_text(&mut core, draft);
        if let Some(batch) = core.commit() {
            let deleted = tracker.apply(&batch);
            assert!(
                !deleted.contains(&enqueue_id),
                "+ Enqueue button remounted while typing {draft:?}"
            );
        }
    }

    // Clearing walk and toggling Running -> Idle -> typing -> Running keeps primary button mounted.
    core.apply(Op::Rust(RustOp {
        call: 3,
        run: RustCall::Op(Box::new(|_| {
            LIVE.with(|slot| {
                let live = slot.borrow().as_ref().expect("live").clone();
                live.parked_walk.set(None);
                live.status.set(AgentStatus::Idle);
            });
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("go idle");
    if let Some(batch) = core.commit() {
        let deleted = tracker.apply(&batch);
        assert!(!deleted.contains(&primary_id), "primary button should survive Running -> Idle");
    }
    for draft in ["", "a", "ab", "abc"] {
        set_text(&mut core, draft);
        if let Some(batch) = core.commit() {
            let deleted = tracker.apply(&batch);
            assert!(
                !deleted.contains(&primary_id),
                "primary button remounted while idle typing {draft:?}"
            );
        }
    }
    core.apply(Op::Rust(RustOp {
        call: 4,
        run: RustCall::Op(Box::new(|_| {
            LIVE.with(|slot| {
                let live = slot.borrow().as_ref().expect("live").clone();
                live.status.set(AgentStatus::Running);
            });
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("go running");
    if let Some(batch) = core.commit() {
        let deleted = tracker.apply(&batch);
        assert!(!deleted.contains(&primary_id), "primary button should survive Idle -> Running");
    }

    // Triggering a semantic block (`>ctx `) while busy keeps the submit and stop buttons mounted
    // without panicking or dipping `has_draft` to false mid-update.
    set_text(&mut core, ">ctx");
    if let Some(batch) = core.commit() {
        tracker.apply(&batch);
    }
    let busy_queue_id = tracker
        .buttons_32h()
        .into_iter()
        .find(|&id| id != primary_id)
        .expect("busy queue button id");
    core.apply(Op::Rust(RustOp {
        call: 5,
        run: RustCall::Op(Box::new(|_| {
            LIVE.with(|slot| {
                let live = slot.borrow().as_ref().expect("live").clone();
                let seg_id = live.composer_segments.with_untracked(|segs| segs[0].id);
                let trigger = detect_semantic_trigger(">ctx", ">ctx ", Some(4)).expect("semantic trigger");
                transform_text_to_semantic_block(&live, seg_id, trigger);
            });
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("transform semantic block");
    if let Some(batch) = core.commit() {
        let deleted = tracker.apply(&batch);
        assert!(
            !deleted.contains(&busy_queue_id),
            "queue submit button remounted on semantic block trigger"
        );
        assert!(
            !deleted.contains(&primary_id),
            "primary stop button remounted on semantic block trigger"
        );
    }
    // Clearing composer resets cleanly without panicking when observers track segments + text.
    core.apply(Op::Rust(RustOp {
        call: 6,
        run: RustCall::Op(Box::new(|_| {
            LIVE.with(|slot| {
                let live = slot.borrow().as_ref().expect("live").clone();
                clear_composer(&live, false);
            });
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("clear composer");
    if let Some(batch) = core.commit() {
        tracker.apply(&batch);
    }
    assert_eq!(
        tracker.buttons_32h(),
        vec![primary_id],
        "clearing composer while busy leaves only the stop button"
    );

    let _ = core.apply(Op::Rust(RustOp {
        call: 7,
        run: RustCall::Op(Box::new(|_| {
            LIVE.with(|slot| {
                if let Some(live) = slot.borrow_mut().take() {
                    live.owner.dispose();
                }
            });
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
}

#[test]
fn semantic_block_create_type_click_and_arrow_navigation() {
    use nsh_core::{
        ApproxTextEngine, Command, Core, EventKind, EventPayload, MountItem, Op, PayloadValue,
        desktop::{WindowMode, WindowPlacement, WindowState},
        element::{Environment, Root, RustCall, RustOp, ToJs},
        keymap::{Key, Keymap, Keystroke, Modifiers},
        platform::Os,
    };
    use crate::{collapse::Collapse, panes::Columns, settings::Settings, state::AgentTab};

    const TEST_TAB_ID: u64 = 999_904;

    thread_local! {
        static LIVE: RefCell<Option<LiveAgent>> = const { RefCell::new(None) };
    }

    #[component]
    fn TestSemanticHost() -> impl IntoElement {
        theme::provide();
        let mut cols = Columns::default();
        cols.add(TEST_TAB_ID, true);
        let acp_group = cols.active_group;
        let mut columns = HashMap::new();
        columns.insert("/tmp".to_owned(), cols);
        let shell = Shell {
            settings: signal(Settings {
                directory: "/tmp".into(),
                home: "/tmp".into(),
                tabs: Vec::new(),
                pinned: Vec::new(),
                groups: Vec::new(),
                group_ids: Default::default(),
                bookmarks: Default::default(),
                commands: Default::default(),
                extra: Default::default(),
            }),
            terms: signal(Vec::new()),
            docs: signal(Vec::new()),
            webs: signal(Vec::new()),
            agents: signal(vec![AgentTab {
                id: TEST_TAB_ID,
                cwd: "/tmp".into(),
                program: "omp".into(),
                args: vec!["acp".into()],
                label: "omp".into(),
                command: "omp acp".into(),
                status: AgentStatus::Idle,
                session_id: None,
                daemon_session_id: None,
                model: None,
                prompt: None,
            }]),
            changes: signal(Vec::new()),
            settings_tab: signal(None),
            columns: signal(columns),
            statuses: signal(HashMap::new()),
            pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
            sidebar_open: signal(true),
            collapse: signal(Collapse::default()),
            collapse_tick: signal(0),
            panes_overlay: signal(false),
            focus_pending: signal(false),
            key_terminal: signal(None),
            run_id: signal(0),
        };
        provide_context(shell);

        let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
            create_root(|| {
                (
                    signal(Vec::new()),
                    signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                    signal(Vec::new()),
                    signal(None),
                )
            })
        });
        let live = LiveAgent {
            owner,
            agent_name: owner.run(|| signal("Agent".into())),
            harness: "omp".into(),
            cwd: "/tmp".into(),
            client: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(1)),
            entries,
            tool_calls: Rc::new(RefCell::new(HashMap::new())),
            permission: owner.run(|| signal(None)),
            permission_queue_len: owner.run(|| signal(0)),
                permission_queue: owner.run(|| signal(Vec::new())),
                permission_cursor: owner.run(|| signal(0)),
            pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
            question: owner.run(|| signal(None)),
            pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
            pending_ask_input: Rc::new(RefCell::new(None)),
            turn_had_ask_tool: Rc::new(Cell::new(false)),
            turn_had_elicitation: Rc::new(Cell::new(false)),
            answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
            pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
            turn_pr_refreshed: Rc::new(Cell::new(false)),
            last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
            error: owner.run(|| signal(None)),
            composer_segments,
            attachments,
            queued_prompts: owner.run(|| signal(Vec::new())),
            prompt_nav: owner.run(|| signal(None)),
            supports_steering: owner.run(|| signal(false)),
            force_dispatch_on_cancel: Rc::new(Cell::new(false)),
            local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
            submit_pulse: owner.run(|| signal((0, false))),
            pending_focus,
            last_focused_target: Rc::new(Cell::new(None)),
            next_image_num: Rc::new(Cell::new(1)),
            status: owner.run(|| signal(AgentStatus::Idle)),
            model: owner.run(|| signal(None)),
            models: owner.run(|| signal(None)),
            modes: owner.run(|| signal(None)),
            config_options: owner.run(|| signal(Vec::new())),
            plan: owner.run(|| signal(Vec::new())),
            activity_status: owner.run(|| signal(None)),
            last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: owner.run(|| signal(0)),
            usage: owner.run(|| signal(None)),
            applied_default_mode: Rc::new(Cell::new(false)),
            commands: owner.run(|| signal(Vec::new())),
            follow_tail: Rc::new(Cell::new(true)),
            scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
            started_at_ms: 0.0,
            wave_played: Rc::new(Cell::new(true)),
            active_todo: owner.run(|| signal(None)),
            active_todo_expanded: owner.run(|| signal(false)),
            superseded_todos: owner.run(|| signal(HashSet::new())),
            parked_walk: owner.run(|| signal(None)),
            paused_walk_badge: owner.run(|| signal(None)),
            parked_overlay: owner.run(|| signal(None)),
            parked_count: owner.run(|| signal(0)),
            pending_queue_clear: Rc::new(RefCell::new(None)),
            pending_reload: Rc::new(RefCell::new(None)),
                spawned_mcp_servers: owner.run(|| signal(Vec::new())),
                mcp_drift_dismissed_rev: owner.run(|| signal(0)),
            outage: OutageSignals::new(owner),
            mcp_auth: McpAuthSignals::new(owner),
        };
        LIVE.with(|slot| *slot.borrow_mut() = Some(live.clone()));
        SESSIONS.with(|s| s.borrow_mut().insert(TEST_TAB_ID, live));

        view()
            .flex_1()
            .on_press_down(move |_: &PressEvent| shell.focus_column(acp_group))
            .on_mouse_up(move |_: &MouseEvent| shell.focus_column(acp_group))
            .child(agent_view().tab(TEST_TAB_ID as u32).group(acp_group as u32).flex_1())
    }

    let focus_cmds = |batch: Option<&nsh_core::MountBatch>| -> Vec<u32> {
        batch
            .into_iter()
            .flat_map(|b| b.items.iter())
            .filter_map(|item| match item {
                MountItem::Command { id, command: Command::Focus } => Some(*id),
                _ => None,
            })
            .collect()
    };
    let update_keymap = |batch: Option<&nsh_core::MountBatch>, km: &mut Option<std::sync::Arc<Keymap>>| {
        if let Some(b) = batch {
            for item in &b.items {
                if let MountItem::Keymap(next) = item {
                    *km = Some(next.clone());
                }
            }
        }
    };
    let dispatch_key = |core: &mut Core<ApproxTextEngine>, km: &Option<std::sync::Arc<Keymap>>, key: Key| -> bool {
        let Some(km) = km.as_ref() else {
            return false;
        };
        let Some(id) = km.find(Keystroke { modifiers: Modifiers::default(), key }, true, false).fired() else {
            return false;
        };
        core.component_event(nsh_core::ROOT_ID, EventKind::KeyCommand, &EventPayload::Value(PayloadValue::Number(id as f64)))
    };

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(800.0), px(600.0)));
    let mut state = WindowState::new(bounds, WindowPlacement::new(WindowMode::Normal, bounds));
    state.focused = true;
    core.set_environment(Environment { os: Os::MacOs, window_state: Some(state), ..Default::default() });
    core.mount_root(&Root::new::<TestSemanticHost>(|| ()));
    let batch1 = core.commit().expect("initial mount");
    let mut keymap = None;
    update_keymap(Some(&batch1), &mut keymap);

    let column_id = batch1
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Insert { parent, child, .. } if *parent == nsh_core::ROOT_ID => Some(*child),
            _ => None,
        })
        .expect("column_id");
    let agent_root_id = batch1
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Insert { parent, child, .. } if *parent == column_id => Some(*child),
            _ => None,
        })
        .expect("agent_root_id");
    let text_input_id = batch1
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Create { id, kind: nsh_core::ViewKind::Input } => Some(*id),
            _ => None,
        })
        .expect("initial text input");

    // 1. Focus initial text input, simulate a multi-line caret geometry, and type `>ctx `.
    core.component_event(text_input_id, EventKind::Focus, &EventPayload::None);
    core.component_event(
        text_input_id,
        EventKind::ContentSizeChange,
        &EventPayload::Map(vec![
            ("width", nsh_core::PayloadValue::Number(400.0)),
            ("height", nsh_core::PayloadValue::Number(40.0)),
        ]),
    );
    core.component_event(
        text_input_id,
        EventKind::CaretMove,
        &EventPayload::Map(vec![(
            "bounds",
            PayloadValue::Bounds(Bounds::new(point(px(10.0), px(28.0)), size(px(2.0), px(18.0)))),
        )]),
    );
    let b = core.commit();
    update_keymap(b.as_ref(), &mut keymap);

    core.input_changed(text_input_id, ">ctx", 1);
    core.component_event(text_input_id, EventKind::ChangeText, &EventPayload::Text { text: ">ctx".into(), count: 1 });
    core.component_event(
        text_input_id,
        EventKind::SelectionChange,
        &EventPayload::Map(vec![
            ("start", nsh_core::PayloadValue::Number(4.0)),
            ("end", nsh_core::PayloadValue::Number(4.0)),
        ]),
    );
    let b = core.commit();
    update_keymap(b.as_ref(), &mut keymap);

    core.input_changed(text_input_id, ">ctx ", 2);
    core.component_event(text_input_id, EventKind::ChangeText, &EventPayload::Text { text: ">ctx ".into(), count: 2 });
    let batch_create = core.commit().expect("after >ctx trigger");
    update_keymap(Some(&batch_create), &mut keymap);

    let mut tag_input_id = None;
    let mut args_input_id = None;
    let mut args_auto_focus = false;
    let mut block_input_id = None;
    let mut block_layout = None;
    let mut remove_btn_id = None;
    let mut body_press_id = None;
    for item in &batch_create.items {
        match item {
            MountItem::Input { id, config } if config.placeholder == "tag" => {
                tag_input_id = Some(*id);
            }
            MountItem::Input { id, config } if config.placeholder == "args…" => {
                args_input_id = Some(*id);
                args_auto_focus = config.auto_focus;
            }
            MountItem::Input { id, config } if config.placeholder == "Write ctx…" => {
                block_input_id = Some(*id);
            }
            MountItem::Events { id, events }
                if events.contains(EventKind::Press) && events.contains(EventKind::PressDown) =>
            {
                body_press_id = Some(*id);
            }
            MountItem::Events { id, events }
                if events.contains(EventKind::Press) && !events.contains(EventKind::PressDown) =>
            {
                remove_btn_id = Some(*id);
            }
            _ => {}
        }
    }
    let tag_input_id = tag_input_id.expect("semantic block tag input should mount");
    let args_input_id = args_input_id.expect("semantic block header args input should mount");
    let block_input_id = block_input_id.expect("semantic block body input should mount");
    for item in &batch_create.items {
        if let MountItem::Frame { id, frame } = item
            && *id == block_input_id
        {
            block_layout = Some(*frame);
        }
    }
    assert!(
        args_auto_focus,
        "newly created semantic block should auto-focus its header args input right next to the tag"
    );
    let block_bounds = block_layout.expect("semantic block input should have layout bounds");
    assert!(
        block_bounds.size.width.0 > 0.0 && block_bounds.size.height.0 > 0.0,
        "semantic block input should have non-zero size, got {block_bounds:?}"
    );
    let create_focus = focus_cmds(Some(&batch_create));
    assert!(
        !create_focus.contains(&text_input_id),
        "creating >ctx semantic block must not refocus the trailing text input, got {create_focus:?}"
    );
    let remove_btn_id = remove_btn_id.expect("remove button should mount");
    let body_press_id = body_press_id.expect("semantic card body pressable should mount");

    // 2a. Header args receives focus on creation; typing args and pressing Enter moves into body.
    core.component_event(text_input_id, EventKind::Blur, &EventPayload::None);
    core.component_event(args_input_id, EventKind::Focus, &EventPayload::None);
    let b = core.commit();
    update_keymap(b.as_ref(), &mut keymap);
    core.input_changed(args_input_id, "--deep", 1);
    core.component_event(
        args_input_id,
        EventKind::ChangeText,
        &EventPayload::Text { text: "--deep".into(), count: 1 },
    );
    core.component_event(
        args_input_id,
        EventKind::SubmitEditing,
        &EventPayload::Text { text: "--deep".into(), count: 1 },
    );
    let b_enter_body = core.commit();
    update_keymap(b_enter_body.as_ref(), &mut keymap);
    assert_eq!(
        focus_cmds(b_enter_body.as_ref()),
        vec![block_input_id],
        "Enter from header args should move focus into the semantic block body"
    );

    // 2b. Editing the tag name updates the serialized tag in-place without deleting the block.
    core.component_event(args_input_id, EventKind::Blur, &EventPayload::None);
    core.component_event(tag_input_id, EventKind::Focus, &EventPayload::None);
    let b = core.commit();
    update_keymap(b.as_ref(), &mut keymap);
    core.input_changed(tag_input_id, "orient", 1);
    core.component_event(
        tag_input_id,
        EventKind::ChangeText,
        &EventPayload::Text { text: "orient".into(), count: 1 },
    );
    let b = core.commit();
    update_keymap(b.as_ref(), &mut keymap);

    // 2c. Typing into the semantic block updates its content and serializes as <orient args="--deep">…</orient>.
    core.component_event(tag_input_id, EventKind::Blur, &EventPayload::None);
    core.component_event(block_input_id, EventKind::Focus, &EventPayload::None);
    let b = core.commit();
    update_keymap(b.as_ref(), &mut keymap);
    core.input_changed(block_input_id, "hello block", 1);
    core.component_event(
        block_input_id,
        EventKind::ChangeText,
        &EventPayload::Text { text: "hello block".into(), count: 1 },
    );
    core.component_event(
        block_input_id,
        EventKind::SelectionChange,
        &EventPayload::Map(vec![
            ("start", nsh_core::PayloadValue::Number(11.0)),
            ("end", nsh_core::PayloadValue::Number(11.0)),
        ]),
    );
    let b = core.commit();
    update_keymap(b.as_ref(), &mut keymap);
    let _ = core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            LIVE.with(|slot| {
                let live = slot.borrow().as_ref().expect("live").clone();
                assert_eq!(serialize_composer(&live), "<orient args=\"--deep\">hello block</orient>");
            });
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));

    // 3. Arrow Down and Arrow Right from the end of the semantic block move into the trailing text input.
    assert!(dispatch_key(&mut core, &keymap, Key::Down), "Down should be bound at bottom of block");
    let b_down = core.commit();
    update_keymap(b_down.as_ref(), &mut keymap);
    assert_eq!(
        focus_cmds(b_down.as_ref()),
        vec![text_input_id],
        "Down from semantic block should focus trailing text input"
    );
    assert!(dispatch_key(&mut core, &keymap, Key::Right), "Right should be bound at end of block");
    let b_right = core.commit();
    update_keymap(b_right.as_ref(), &mut keymap);
    assert_eq!(
        focus_cmds(b_right.as_ref()),
        vec![text_input_id],
        "Right at end of semantic block should focus trailing text input"
    );

    // 4. Move OS focus to trailing empty text input; Arrow Up and Arrow Left enter the semantic block.
    core.component_event(block_input_id, EventKind::Blur, &EventPayload::None);
    core.component_event(text_input_id, EventKind::Focus, &EventPayload::None);
    core.component_event(
        text_input_id,
        EventKind::SelectionChange,
        &EventPayload::Map(vec![
            ("start", PayloadValue::Number(0.0)),
            ("end", PayloadValue::Number(0.0)),
        ]),
    );
    let b = core.commit();
    update_keymap(b.as_ref(), &mut keymap);

    assert!(dispatch_key(&mut core, &keymap, Key::Up), "Up should be bound in trailing text input");
    let b_up = core.commit();
    update_keymap(b_up.as_ref(), &mut keymap);
    assert_eq!(
        focus_cmds(b_up.as_ref()),
        vec![block_input_id],
        "Up from trailing text input should focus semantic block body"
    );
    assert!(dispatch_key(&mut core, &keymap, Key::Left), "Left should be bound at offset 0");
    let b_left = core.commit();
    update_keymap(b_left.as_ref(), &mut keymap);
    assert_eq!(
        focus_cmds(b_left.as_ref()),
        vec![block_input_id],
        "Left at offset 0 of trailing text input should focus semantic block body"
    );

    // 5. Clicking the semantic card body inside a column must focus the block
    //    without `column`'s focus_column or `AgentView`'s on_press stealing focus back to `text_input_id`.
    let mouse = nsh_core::MouseEvent::released(
        point(px(20.0), px(20.0)),
        point(px(20.0), px(20.0)),
        Modifiers::default(),
        nsh_core::MouseButton::Left,
    );
    core.component_event(body_press_id, EventKind::PressDown, &EventPayload::None);
    core.component_event(column_id, EventKind::PressDown, &EventPayload::None);
    core.component_event(column_id, EventKind::MouseUp, &EventPayload::Mouse(mouse));
    core.component_event(body_press_id, EventKind::Press, &EventPayload::None);
    core.component_event(agent_root_id, EventKind::Press, &EventPayload::None);
    let b_click = core.commit();
    let click_focus = focus_cmds(b_click.as_ref());
    assert_eq!(
        click_focus,
        vec![block_input_id],
        "clicking semantic card body inside column should focus only the semantic block, got {click_focus:?}"
    );

    // 6. Clicking the card's remove `×` button removes the block and focuses the remaining text input.
    core.component_event(remove_btn_id, EventKind::Press, &EventPayload::None);
    core.component_event(agent_root_id, EventKind::Press, &EventPayload::None);
    let b_remove = core.commit();
    assert_eq!(
        focus_cmds(b_remove.as_ref()),
        vec![text_input_id],
        "removing semantic block should focus the remaining text input"
    );

    // Clean up.
    let _ = core.apply(Op::Rust(RustOp {
        call: 2,
        run: RustCall::Op(Box::new(|_| {
            close(TEST_TAB_ID);
            LIVE.with(|slot| {
                if let Some(live) = slot.borrow_mut().take() {
                    live.owner.dispose();
                }
            });
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
}


#[test]
fn linkify_memo_resolves_from_snapshot_without_disk_io_and_defers_streaming_tail_line() {
    // Use a nonexistent workspace root so any accidental `is_file()` syscall would fail!
    let fake_cwd = "/nonexistent-rivet-test-workspace-c8";
    let snap = WorkspacePathSnapshot::for_test(["src/app.rs", "Cargo.toml"], 1);
    let mut memo = LinkifyMemo::default();

    // Streaming chunk 1: line 1 complete, line 2 incomplete (no trailing newline).
    let chunk1 = "See `src/app.rs:12`.\nAlso check `Cargo.toml`";
    let out1 = memo.linkify_with_snapshot(chunk1, fake_cwd, true, &snap, None);
    assert!(
        out1.contains("[src/app.rs:12](rivet-file://"),
        "completed line should linkify from snapshot without disk I/O: {out1}"
    );
    assert!(
        out1.ends_with("Also check `Cargo.toml`"),
        "trailing incomplete line should be deferred verbatim while streaming: {out1}"
    );

    // Streaming chunk 2: line 2 finishes with newline + fenced code block begins.
    let chunk2 = "See `src/app.rs:12`.\nAlso check `Cargo.toml`\n```\nsrc/app.rs\n";
    let out2 = memo.linkify_with_snapshot(chunk2, fake_cwd, true, &snap, None);
    assert!(
        out2.contains("[Cargo.toml](rivet-file://"),
        "newly completed line should now linkify: {out2}"
    );
    assert!(
        out2.ends_with("```\nsrc/app.rs\n"),
        "fenced code block should remain unlinked across incremental chunks: {out2}"
    );

    // Settled (`streaming = false`): closing fence + final line without newline linkifies.
    let chunk3 = "See `src/app.rs:12`.\nAlso check `Cargo.toml`\n```\nsrc/app.rs\n```\nFinal src/app.rs";
    let out3 = memo.linkify_with_snapshot(chunk3, fake_cwd, false, &snap, None);
    assert!(
        out3.contains("Final [src/app.rs](rivet-file://"),
        "final line should linkify once streaming ends: {out3}"
    );
    assert!(
        !out3.contains("```\n[src/app.rs]"),
        "code inside fence must stay plain: {out3}"
    );

    // Cache hit when called again with identical inputs.
    let out3_again = memo.linkify_with_snapshot(chunk3, fake_cwd, false, &snap, None);
    assert_eq!(out3_again, out3);
}


#[test]
fn virtual_window_mounts_only_visible_slice_with_accurate_spacers_and_offsets() {
    let heights = vec![100.0_f32; 200];

    // Small slice below VIRTUALIZE_THRESHOLD mounts everything with zero spacers.
    let small = compute_virtual_window_from_heights(&heights[..10], 0.0, 600.0, false);
    assert_eq!((small.start, small.end), (0, 10));
    assert_eq!(small.top_spacer, 0.0);
    assert_eq!(small.bottom_spacer, 0.0);

    // Near top (scroll_y = 0, viewport_h = 600): mounts top slice only, bottom_spacer > 0.
    let top_win = compute_virtual_window_from_heights(&heights, 0.0, 600.0, false);
    assert_eq!(top_win.start, 0);
    assert!(top_win.end < 30, "expected small mounted window at top, got {}..{}", top_win.start, top_win.end);
    assert_eq!(top_win.top_spacer, 0.0);
    assert!(top_win.bottom_spacer > 15_000.0);

    // Middle of transcript (scroll_y = 11_200, around entry 100): both spacers > 0, small mounted count.
    let mid_win = compute_virtual_window_from_heights(&heights, 11_200.0, 600.0, false);
    assert!(mid_win.start > 70 && mid_win.end < 130, "mid window out of range: {}..{}", mid_win.start, mid_win.end);
    assert!(mid_win.top_spacer > 7_000.0);
    assert!(mid_win.bottom_spacer > 7_000.0);

    // Near bottom with pin_tail = true: mounts through the last entry with 0 bottom spacer.
    let bot_win = compute_virtual_window_from_heights(&heights, 21_500.0, 600.0, true);
    assert_eq!(bot_win.end, 200);
    assert_eq!(bot_win.bottom_spacer, 0.0);
    assert!(bot_win.top_spacer > 18_000.0);

    // Offscreen offset lookup matches exact measured cumulative position (16px top padding + idx * 112px).
    let keyed: Vec<(u64, f32)> = (1..=200_u64).map(|k| (k, 100.0_f32)).collect();
    let (y100, h100) = estimate_keyed_offset(&keyed, 101).expect("offset for entry 101");
    assert!((y100 - (16.0 + 100.0 * 112.0)).abs() < 0.01);
    assert!((h100 - 100.0).abs() < 0.01);
}


#[test]
fn tool_drawer_resolves_structured_diffs_write_previews_and_locations() {
    // 1. Structured diffs from ToolCallData take precedence over raw_input.
    let proto_diff = vec![crate::acp::ToolDiff {
        path: Some("src/lib.rs".into()),
        old_text: Some("let a = 1;".into()),
        new_text: "let a = 2;".into(),
    }];
    let resolved = resolve_tool_diffs(ToolIcon::Edit, &proto_diff, None);
    assert_eq!(resolved, proto_diff);

    // 2. Write tool without explicit diffs falls back to raw_input content as full '+' diff.
    let write_input = serde_json::json!({
        "file_path": "src/new_mod.rs",
        "content": "pub fn hi() {}\n",
    });
    let write_diffs = resolve_tool_diffs(ToolIcon::Write, &[], Some(&write_input));
    assert_eq!(write_diffs.len(), 1);
    assert_eq!(write_diffs[0].path.as_deref(), Some("src/new_mod.rs"));
    assert_eq!(write_diffs[0].old_text, None);
    assert_eq!(write_diffs[0].new_text, "pub fn hi() {}\n");

    // 3. Structured `locations[0]` resolves clickable file target + line even when title lacks path.
    let locs = vec![crate::acp::ToolLocation { path: "src/lib.rs".into(), line: Some(42) }];
    let target = resolve_tool_file_target(&locs, &[], None, "Edit", "/repo").expect("file target");
    assert_eq!(target.0, PathBuf::from("/repo/src/lib.rs"));
    assert_eq!(target.1, Some(42));
}

#[test]
fn inline_edit_diff_helpers_resolve_language_rows_and_counts() {
    assert_eq!(
        diff_language_for_path(Some("/repo/src/agent_tab/tools.rs"), None).as_deref(),
        Some("tools.rs")
    );
    assert_eq!(
        diff_language_for_path(None, Some(Path::new("/repo/Cargo.toml"))).as_deref(),
        Some("Cargo.toml")
    );
    assert_eq!(diff_language_for_path(Some(""), None), None);

    assert_eq!(estimate_inline_diff_rows("", "", DiffLayout::Unified), 0);
    assert_eq!(estimate_inline_diff_rows("", "a\nb\nc\n", DiffLayout::Unified), 3);
    assert_eq!(estimate_inline_diff_rows("a\nb\n", "", DiffLayout::Split), 2);
    let unified_rows = estimate_inline_diff_rows("a\nb\nc\n", "a\nB\nc\n", DiffLayout::Unified);
    let split_rows = estimate_inline_diff_rows("a\nb\nc\n", "a\nB\nc\n", DiffLayout::Split);
    assert_eq!(unified_rows, 4);
    assert_eq!(split_rows, 3);

    let diffs = vec![
        crate::acp::ToolDiff {
            path: Some("src/a.rs".into()),
            old_text: Some("let x = 1;\nlet y = 2;\n".into()),
            new_text: "let x = 1;\nlet y = 3;\nlet z = 4;\n".into(),
        },
        crate::acp::ToolDiff {
            path: Some("src/b.rs".into()),
            old_text: None,
            new_text: "pub fn b() {}\n".into(),
        },
    ];
    assert_eq!(summarize_edit_diff_counts(&diffs), (3, 1));
}

#[test]
fn edit_tool_calls_start_expanded_inline_and_non_edits_stay_collapsed() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    use crate::{collapse::Collapse, settings::Settings};

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    let _ = core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let (owner, (shell, live)) = create_root(|| {
                let shell = Shell {
                    settings: signal(Settings {
                        directory: "/repo".into(),
                        home: "/tmp".into(),
                        tabs: Vec::new(),
                        pinned: Vec::new(),
                        groups: Vec::new(),
                        group_ids: Default::default(),
                        bookmarks: Default::default(),
                        commands: Default::default(),
                        extra: Default::default(),
                    }),
                    terms: signal(Vec::new()),
                    docs: signal(Vec::new()),
                    webs: signal(Vec::new()),
                    agents: signal(Vec::new()),
                    changes: signal(Vec::new()),
                    settings_tab: signal(None),
                    columns: signal(HashMap::new()),
                    statuses: signal(HashMap::new()),
                    pr_refresh: signal(HashMap::new()),
                    file_refresh: signal(HashMap::new()),
                    changes_refresh: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                };
                let live = LiveAgent::new(
                    "/repo".into(),
                    "claude".into(),
                    "Claude".into(),
                    None,
                    false,
                    Vec::new(),
                    AgentStatus::Running,
                    0.0,
                    true,
                    true,
                );
                (shell, live)
            });

            apply_event(
                shell,
                1,
                &live,
                AcpEvent::ToolCall(ToolCallData {
                    id: "edit-1".into(),
                    title: "Edit src/lib.rs".into(),
                    name: Some("Edit".into()),
                    kind: Some("edit".into()),
                    status: ToolStatus::InProgress,
                    output: String::new(),
                    raw_input: Some(serde_json::json!({
                        "file_path": "/repo/src/lib.rs",
                        "old_string": "let a = 1;",
                        "new_string": "let a = 2;",
                    })),
                    diffs: Vec::new(),
                    locations: Vec::new(),
                }),
            );
            apply_event(
                shell,
                1,
                &live,
                AcpEvent::ToolCall(ToolCallData {
                    id: "read-1".into(),
                    title: "Read src/lib.rs".into(),
                    name: Some("Read".into()),
                    kind: Some("read".into()),
                    status: ToolStatus::Completed,
                    output: String::new(),
                    raw_input: None,
                    diffs: Vec::new(),
                    locations: Vec::new(),
                }),
            );
            // Late classification via ToolCallUpdate promotes a generic tool to expanded when it becomes an edit.
            apply_event(
                shell,
                1,
                &live,
                AcpEvent::ToolCall(ToolCallData {
                    id: "late-edit".into(),
                    title: "Tool call".into(),
                    name: None,
                    kind: None,
                    status: ToolStatus::Pending,
                    output: String::new(),
                    raw_input: None,
                    diffs: Vec::new(),
                    locations: Vec::new(),
                }),
            );

            let edit_tool = *live.tool_calls.borrow().get("edit-1").expect("edit tool");
            let read_tool = *live.tool_calls.borrow().get("read-1").expect("read tool");
            let late_tool = *live.tool_calls.borrow().get("late-edit").expect("late tool");
            assert!(edit_tool.expanded.get_untracked(), "edit tool cards start expanded inline");
            assert!(!read_tool.expanded.get_untracked(), "read tools remain collapsed");
            assert!(!late_tool.expanded.get_untracked(), "unclassified tools start collapsed");

            apply_event(
                shell,
                1,
                &live,
                AcpEvent::ToolCallUpdate(crate::acp::ToolCallPatch {
                    id: "late-edit".into(),
                    title: Some("Write src/new.rs".into()),
                    name: Some("Write".into()),
                    kind: Some("edit".into()),
                    status: Some(ToolStatus::Completed),
                    output: None,
                    raw_input: None,
                    diffs: Some(vec![crate::acp::ToolDiff {
                        path: Some("src/new.rs".into()),
                        old_text: None,
                        new_text: "fn main() {}\n".into(),
                    }]),
                    locations: None,
                }),
            );
            assert!(
                late_tool.expanded.get_untracked(),
                "tool reclassified as Write/Edit expands inline automatically"
            );

            // Also verify StreamBatcher::push_tool initializes edit expanded and updates diffs on existing tools.
            let batcher = StreamBatcher::new(shell, 1, live.clone(), 1);
            batcher.push_tool(ToolCallData {
                id: "stream-edit".into(),
                title: "Edit src/main.rs".into(),
                name: Some("Edit".into()),
                kind: Some("edit".into()),
                status: ToolStatus::InProgress,
                output: String::new(),
                raw_input: None,
                diffs: Vec::new(),
                locations: Vec::new(),
            });
            let stream_tool = *live.tool_calls.borrow().get("stream-edit").expect("stream edit tool");
            assert!(stream_tool.expanded.get_untracked(), "streamed edit starts expanded");
            assert!(stream_tool.diffs.with_untracked(Vec::is_empty));

            batcher.push_tool(ToolCallData {
                id: "stream-edit".into(),
                title: "Edit src/main.rs".into(),
                name: Some("Edit".into()),
                kind: Some("edit".into()),
                status: ToolStatus::Completed,
                output: String::new(),
                raw_input: None,
                diffs: vec![crate::acp::ToolDiff {
                    path: Some("src/main.rs".into()),
                    old_text: Some("old".into()),
                    new_text: "new".into(),
                }],
                locations: vec![crate::acp::ToolLocation { path: "src/main.rs".into(), line: Some(10) }],
            });
            assert_eq!(stream_tool.diffs.with_untracked(Vec::len), 1);
            assert_eq!(stream_tool.locations.with_untracked(Vec::len), 1);

            live.owner.dispose();
            owner.dispose();
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
}


#[test]
fn spinner_activity_prioritizes_harness_status_then_running_tools_then_plan_then_phase() {
    // 1. Explicit harness activity status wins over everything.
    assert_eq!(
        resolve_spinner_activity(
            AgentStatus::Running,
            Some("Compacting context…"),
            &["Read src/acp.rs".into()],
            Some("Update plan"),
            Some("Check tests"),
            Some("Thinking…"),
        ),
        Some("Compacting context…".into())
    );

    // 2. Active running tools beat plan/todo/phase, summarizing multiple concurrent tools.
    assert_eq!(
        resolve_spinner_activity(
            AgentStatus::Running,
            None,
            &["Reading src/acp.rs".into(), "Reading src/acpd.rs".into(), "Reading Cargo.toml".into()],
            Some("Update plan"),
            None,
            Some("Thinking…"),
        ),
        Some("Reading src/acp.rs + 2 more".into())
    );

    // 3. Active plan or todo step beats generic phase fallback.
    assert_eq!(
        resolve_spinner_activity(
            AgentStatus::Running,
            None,
            &[],
            Some("Refactor transport"),
            Some("Todo step"),
            Some("Responding…"),
        ),
        Some("Refactor transport".into())
    );
    assert_eq!(
        resolve_spinner_activity(
            AgentStatus::Running,
            None,
            &[],
            None,
            Some("Run cargo test"),
            Some("Thinking…"),
        ),
        Some("Run cargo test".into())
    );

    // 4. Phase fallbacks when no status/tool/plan/todo is active.
    assert_eq!(
        resolve_spinner_activity(AgentStatus::Starting, None, &[], None, None, None),
        Some("Starting session…".into())
    );
    assert_eq!(
        resolve_spinner_activity(AgentStatus::Running, None, &[], None, None, Some("Thinking…")),
        Some("Thinking…".into())
    );
}

#[test]
fn text_shimmer_shader_compiles_with_content_input_and_uniforms() {
    use nsh_core::shader::{ShaderInput, ShaderLayer, UniformValue};

    let compiled = Shader::compile(TEXT_SHIMMER_WGSL).expect("text-shimmer WGSL should compile and validate");
    assert!(compiled.animated(), "text shimmer should read nsh.time for continuous sweep");
    assert!(
        compiled.inputs().contains(ShaderInput::Content),
        "text shimmer should sample its child text via sample_content(uv)"
    );

    let names: Vec<&str> = compiled.uniforms().iter().map(|u| u.name.as_ref()).collect();
    assert_eq!(names, vec!["highlight", "base_alpha"]);

    let mut warnings = Vec::new();
    let values = vec![
        (Arc::from("highlight"), UniformValue::from(Hsla::from(rgb(0x5b61ee)).opacity(0.22))),
        (Arc::from("base_alpha"), UniformValue::from(0.52_f32)),
    ];
    let _layer = ShaderLayer::new(compiled, &values, &mut warnings);
    assert!(warnings.is_empty(), "unexpected uniform warnings: {warnings:?}");
}

#[test]
fn chat_spinner_mounts_text_shimmer_effect_and_tracks_label_bounds() {
    use nsh_core::{
        ApproxTextEngine, Core, MountItem, Op,
        element::{Root, RustCall, RustOp, ToJs},
        shader::ShaderRole,
    };

    thread_local! {
        static ACTIVITY: RefCell<Option<Signal<Option<String>>>> = const { RefCell::new(None) };
    }

    #[component]
    fn TestSpinnerHost() -> impl IntoElement {
        theme::provide();
        let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
            create_root(|| {
                (
                    signal(Vec::new()),
                    signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                    signal(Vec::new()),
                    signal(None),
                )
            })
        });
        let activity_status = owner.run(|| signal(None));
        ACTIVITY.with(|slot| *slot.borrow_mut() = Some(activity_status));
        let live = LiveAgent {
            owner,
            agent_name: owner.run(|| signal("Agent".into())),
            harness: "omp".into(),
            cwd: "/tmp".into(),
            client: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(1)),
            entries,
            tool_calls: Rc::new(RefCell::new(HashMap::new())),
            permission: owner.run(|| signal(None)),
            permission_queue_len: owner.run(|| signal(0)),
            permission_queue: owner.run(|| signal(Vec::new())),
            permission_cursor: owner.run(|| signal(0)),
            pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
            question: owner.run(|| signal(None)),
            pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
            pending_ask_input: Rc::new(RefCell::new(None)),
            turn_had_ask_tool: Rc::new(Cell::new(false)),
            turn_had_elicitation: Rc::new(Cell::new(false)),
            answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
            pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
            turn_pr_refreshed: Rc::new(Cell::new(false)),
            last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
            error: owner.run(|| signal(None)),
            composer_segments,
            attachments,
            queued_prompts: owner.run(|| signal(Vec::new())),
            prompt_nav: owner.run(|| signal(None)),
            supports_steering: owner.run(|| signal(false)),
            force_dispatch_on_cancel: Rc::new(Cell::new(false)),
            local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
            submit_pulse: owner.run(|| signal((0, false))),
            pending_focus,
            last_focused_target: Rc::new(Cell::new(None)),
            next_image_num: Rc::new(Cell::new(1)),
            status: owner.run(|| signal(AgentStatus::Starting)),
            model: owner.run(|| signal(None)),
            models: owner.run(|| signal(None)),
            modes: owner.run(|| signal(None)),
            config_options: owner.run(|| signal(Vec::new())),
            plan: owner.run(|| signal(Vec::new())),
            activity_status,
            last_turn_usage: Rc::new(RefCell::new(None)),
            turn_started_at_ms: Rc::new(Cell::new(None)),
            turn_edited_files: Rc::new(RefCell::new(Vec::new())),
            path_cache_rev: owner.run(|| signal(0)),
            usage: owner.run(|| signal(None)),
            applied_default_mode: Rc::new(Cell::new(false)),
            commands: owner.run(|| signal(Vec::new())),
            follow_tail: Rc::new(Cell::new(true)),
            scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
            started_at_ms: nsh_core::time::unix_ms(),
            wave_played: Rc::new(Cell::new(true)),
            active_todo: owner.run(|| signal(None)),
            active_todo_expanded: owner.run(|| signal(false)),
            superseded_todos: owner.run(|| signal(HashSet::new())),
            parked_walk: owner.run(|| signal(None)),
            paused_walk_badge: owner.run(|| signal(None)),
            parked_overlay: owner.run(|| signal(None)),
            parked_count: owner.run(|| signal(0)),
            pending_queue_clear: Rc::new(RefCell::new(None)),
            pending_reload: Rc::new(RefCell::new(None)),
            spawned_mcp_servers: owner.run(|| signal(Vec::new())),
            mcp_drift_dismissed_rev: owner.run(|| signal(0)),
            outage: OutageSignals::new(owner),
            mcp_auth: McpAuthSignals::new(owner),
        };
        view().w(px(400.0)).child(chat_spinner(live))
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(px(400.0), px(100.0)));
    core.mount_root(&Root::new::<TestSpinnerHost>(|| ()));
    let batch = core.commit().expect("initial spinner mount commits");

    let shimmer_id = batch
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Shader { id, layer: Some(layer) } if layer.role == ShaderRole::Effect => Some(*id),
            _ => None,
        })
        .expect("chat_spinner must mount a ShaderRole::Effect layer for the text shimmer");

    let initial_frame = batch
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Frame { id, frame } if *id == shimmer_id => Some(*frame),
            _ => None,
        })
        .expect("shimmer ShaderEffect must receive a layout frame");
    assert!(
        initial_frame.size.width.0 > 20.0 && initial_frame.size.width.0 < 250.0,
        "shimmer box should tightly wrap short label width instead of filling 400pt row, got {:?}",
        initial_frame.size
    );

    // Updating the activity label to a long string must refresh the captured
    // content texture in place and clamp to the row width without overflowing.
    let _ = core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            ACTIVITY.with(|slot| {
                if let Some(sig) = *slot.borrow() {
                    sig.set(Some(
                        "Inspecting a very long workspace tool activity title that exceeds the four hundred point row width by a wide margin…".into(),
                    ));
                }
            });
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
    let update = core.commit().expect("label update commits");
    assert!(
        update.items.iter().any(|item| matches!(item, MountItem::ShaderInput { id } if *id == shimmer_id)),
        "updating spinner label should invalidate ShaderEffect content input"
    );
    let long_frame = update
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Frame { id, frame } if *id == shimmer_id => Some(*frame),
            _ => None,
        })
        .expect("shimmer ShaderEffect must resize on long label");
    assert!(
        long_frame.size.width.0 > initial_frame.size.width.0 && long_frame.size.width.0 <= 380.0,
        "long shimmer label should expand and clamp inside the 400pt row, got {:?}",
        long_frame.size
    );

    ACTIVITY.with(|slot| slot.borrow_mut().take());
}

#[test]
fn thought_header_and_compact_formatters_render_cleanly() {
    assert_eq!(thought_header_label(true, true, None), "▾ Thinking…");
    assert_eq!(thought_header_label(false, false, Some(4200)), "▸ Thought · 4.2s");
    assert_eq!(thought_header_label(false, true, Some(65_000)), "▾ Thought · 1m 5s");
    assert_eq!(thought_header_label(false, false, None), "▸ Thought");
    assert_eq!(format_tokens_compact(480), "480");
    assert_eq!(format_tokens_compact(1_250), "1.2k");
    assert_eq!(format_tokens_compact(1_500_000), "1.5M");
}


#[test]
fn transcript_search_matches_all_entry_kinds_builds_tick_outline_and_expands_thoughts() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    let _ = core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let (owner, entries_sig) = create_root(|| {
                let thought_expanded = signal(false);
                let tool = ToolSignals {
                    key: 99,
                    title: signal("Edit src/search.rs".into()),
                    name: signal(Some("Edit".into())),
                    kind: signal(Some("edit".into())),
                    status: signal(ToolStatus::Failed),
                    output: signal("needle inside tool output".into()),
                    raw_input: signal(None),
                    diffs: signal(Vec::new()),
                    locations: signal(Vec::new()),
                    expanded: signal(false),
                    animate_in: signal(None),
                };
                let list = vec![
                    ThreadEntry {
                        key: 10,
                        kind: EntryKind::User {
                            text: signal("First turn prompt".into()),
                            attachments: signal(Vec::new()),
                            animate_in: signal(None),
                        },
                    },
                    ThreadEntry {
                        key: 11,
                        kind: EntryKind::Thought {
                            text: signal("Hidden NEEDLE inside thought".into()),
                            streaming: signal(false),
                            expanded: thought_expanded,
                            started_at_ms: 0.0,
                            duration_ms: signal(Some(1200)),
                        },
                    },
                    ThreadEntry {
                        key: 12,
                        kind: EntryKind::ToolGroup(ToolGroupSignals {
                            tools: signal(vec![tool]),
                            selected: signal(None),
                        }),
                    },
                    ThreadEntry {
                        key: 20,
                        kind: EntryKind::User {
                            text: signal("Second turn prompt".into()),
                            attachments: signal(Vec::new()),
                            animate_in: signal(None),
                        },
                    },
                    ThreadEntry {
                        key: 21,
                        kind: EntryKind::Assistant {
                            text: signal("Needle appears twice: needle.".into()),
                            streaming: signal(false),
                            turn_meta: signal(None),
                        },
                    },
                ];
                signal(list)
            });

            let matches = entries_sig.with_untracked(|list| find_transcript_matches(list, "needle"));
            assert_eq!(matches.len(), 3);
            assert_eq!(matches[0].entry_key, 11);
            assert!(matches[0].is_thought);
            assert_eq!(matches[0].turn_index, 0);
            assert_eq!(matches[1].entry_key, 12);
            assert_eq!(matches[1].turn_index, 0);
            assert_eq!(matches[2].entry_key, 21);
            assert_eq!(matches[2].count, 2);
            assert_eq!(matches[2].turn_index, 1);

            let ticks = entries_sig.with_untracked(|list| build_turn_outline(list, &matches));
            assert_eq!(ticks.len(), 2);
            assert!(ticks[0].has_error && ticks[0].has_edit && ticks[0].match_count == 2);
            assert!(!ticks[1].has_error && ticks[1].match_count == 2);

            // Jumping to a collapsed thought match auto-expands it.
            expand_thought_if_matched(entries_sig, 11);
            entries_sig.with_untracked(|list| match list[1].kind {
                EntryKind::Thought { expanded, .. } => {
                    assert!(expanded.get_untracked());
                }
                _ => panic!("expected Thought"),
            });

            owner.dispose();
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
}


#[test]
fn permission_hotkeys_decline_only_active_and_batch_respects_danger_guard() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    use crate::{collapse::Collapse, settings::Settings};

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    let _ = core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let (owner, (shell, live)) = create_root(|| {
                let shell = Shell {
                    settings: signal(Settings {
                        directory: "/tmp".into(),
                        home: "/tmp".into(),
                        tabs: Vec::new(),
                        pinned: Vec::new(),
                        groups: Vec::new(),
                        group_ids: Default::default(),
                        bookmarks: Default::default(),
                        commands: Default::default(),
                        extra: Default::default(),
                    }),
                    terms: signal(Vec::new()),
                    docs: signal(Vec::new()),
                    webs: signal(Vec::new()),
                    agents: signal(Vec::new()),
                    changes: signal(Vec::new()),
                    settings_tab: signal(None),
                    columns: signal(HashMap::new()),
                    statuses: signal(HashMap::new()),
                    pr_refresh: signal(HashMap::new()),
                    file_refresh: signal(HashMap::new()),
                    changes_refresh: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                };
                let live = LiveAgent::new(
                    "/tmp".into(),
                    "omp".into(),
                    "Agent".into(),
                    None,
                    false,
                    Vec::new(),
                    AgentStatus::Running,
                    0.0,
                    true,
                    false,
                );
                (shell, live)
            });

            let mk_perm = |id: u64, title: &str, name: &str, raw_input: serde_json::Value| PermissionRequest {
                request_id: serde_json::json!(id),
                tool_call_id: Some(format!("tc_{id}")),
                title: title.into(),
                name: Some(name.into()),
                kind: None,
                locations: Vec::new(),
                diffs: Vec::new(),
                raw_input: Some(raw_input),
                detail: None,
                options: vec![
                    PermissionOption { option_id: "allow_once".into(), name: "Allow once".into(), kind: "allow_once".into() },
                    PermissionOption { option_id: "reject".into(), name: "Reject".into(), kind: "reject_once".into() },
                ],
            };

            // Enqueue 3 permissions: 1 safe read, 1 dangerous unsandboxed bash, 1 safe edit.
            enqueue_permission(shell, 1, &live, mk_perm(1, "Read Cargo.toml", "read_file", serde_json::json!({"path": "Cargo.toml"})));
            enqueue_permission(shell, 1, &live, mk_perm(2, "Run command", "run_command", serde_json::json!({"command": "rm -rf /tmp/x", "bypass_sandbox": true})));
            enqueue_permission(shell, 1, &live, mk_perm(3, "Edit src/lib.rs", "edit_file", serde_json::json!({"path": "src/lib.rs", "old_string": "a", "new_string": "b"})));
            assert_eq!(live.permission_queue_len.get_untracked(), 3);
            assert_eq!(live.permission_queue.with_untracked(Vec::len), 3);

            // Cursor wraps cleanly with Up/Down.
            assert_eq!(live.permission_cursor.get_untracked(), 0);
            move_permission_cursor(&live, 1);
            assert_eq!(live.permission_cursor.get_untracked(), 1);
            move_permission_cursor(&live, 1);
            assert_eq!(live.permission_cursor.get_untracked(), 0);

            // Escape (`decline_active_permission`) declines ONLY the front request (id=1),
            // leaving 2 queued and stamping debounce without cancelling the turn.
            decline_active_permission(shell, 1, &live);
            assert_eq!(live.permission_queue_len.get_untracked(), 2);
            assert_eq!(live.permission.with_untracked(|p| p.as_ref().map(|r| r.request_id.clone())), Some(serde_json::json!(2)));

            // Batch allow WITHOUT `include_dangerous` approves safe #3 and retains dangerous #2!
            let approved_safe = answer_all_permissions(shell, 1, &live, true, false);
            assert_eq!(approved_safe, 1);
            assert_eq!(live.permission_queue_len.get_untracked(), 1);
            assert_eq!(live.permission.with_untracked(|p| p.as_ref().map(|r| r.request_id.clone())), Some(serde_json::json!(2)));

            // Direct digit hotkey `1` picks option 0 on the remaining dangerous request.
            assert!(pick_permission_by_digit(shell, 1, &live, 1));
            assert_eq!(live.permission_queue_len.get_untracked(), 0);

            live.owner.dispose();
            owner.dispose();
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
}


#[test]
fn popover_model_filter_and_shift_tab_mode_cycling_work_cleanly() {
    let models = vec![
        crate::acp::SessionModel {
            id: "claude-sonnet-4".into(),
            name: "Claude Sonnet 4".into(),
            description: Some("Fast everyday coding".into()),
        },
        crate::acp::SessionModel {
            id: "claude-opus-4".into(),
            name: "Claude Opus 4".into(),
            description: Some("Deep reasoning model".into()),
        },
        crate::acp::SessionModel {
            id: "gpt-5".into(),
            name: "GPT-5".into(),
            description: None,
        },
    ];
    assert_eq!(filter_models(&models, "").len(), 3);
    assert_eq!(filter_models(&models, "opus").len(), 1);
    assert_eq!(filter_models(&models, "opus")[0].id, "claude-opus-4");
    assert_eq!(filter_models(&models, "reasoning").len(), 1);
    assert_eq!(filter_models(&models, "zzz").len(), 0);

    let modes = SessionModes {
        current_id: "plan".into(),
        available: vec![
            crate::acp::SessionMode { id: "default".into(), name: "Default".into(), description: None },
            crate::acp::SessionMode { id: "plan".into(), name: "Plan".into(), description: None },
            crate::acp::SessionMode { id: "auto".into(), name: "Auto".into(), description: None },
        ],
    };
    assert_eq!(next_cycled_mode_id(&modes).as_deref(), Some("auto"));
    let wrapped = SessionModes { current_id: "auto".into(), available: modes.available };
    assert_eq!(next_cycled_mode_id(&wrapped).as_deref(), Some("default"));
}


#[test]
fn rich_mentions_and_non_image_file_attachments_build_resource_blocks() {
    let files = vec![
        "src/lib.rs".into(),
        "src/agent_tab/composer.rs".into(),
        "Cargo.toml".into(),
    ];
    let terms = vec![(42_u64, "cargo test".into())];

    // Mid-sentence `@comp` matches workspace file.
    let m1 = mention_suggestions("Please inspect @comp", "Please inspect @comp".len(), &files, &terms)
        .expect("file mention menu");
    assert_eq!(m1.from, "Please inspect ".len());
    assert!(m1.items.iter().any(|it| it.action == SuggestionAction::AttachFile("src/agent_tab/composer.rs".into())));

    // `@cha` matches `@changes`, `@term` matches open terminal.
    let m2 = mention_suggestions("Check @cha", "Check @cha".len(), &files, &terms).expect("changes menu");
    assert!(m2.items.iter().any(|it| it.action == SuggestionAction::AttachChanges));
    let m3 = mention_suggestions("Look at @term", "Look at @term".len(), &files, &terms).expect("terminal menu");
    assert!(m3.items.iter().any(|it| matches!(it.action, SuggestionAction::AttachTerminal { term_id: 42, .. })));

    // Emails do NOT trigger mention autocomplete.
    assert!(mention_suggestions("mail foo@bar.com", "mail foo@bar.com".len(), &files, &terms).is_none());

    // File + Context attachments serialize into ACP ResourceLink and Resource blocks.
    let atts = vec![
        Attachment {
            id: 1,
            tag: "[File: src/lib.rs]".into(),
            kind: AttachmentKind::File {
                path: "/repo/src/lib.rs".into(),
                display: "src/lib.rs".into(),
                is_dir: false,
                mime_type: Some("text/x-rust".into()),
            },
        },
        Attachment {
            id: 2,
            tag: "[Context: changes]".into(),
            kind: AttachmentKind::Context {
                label: "changes".into(),
                uri: "rivet://changes".into(),
                mime_type: Some("text/x-diff".into()),
                text: "+fn ok() {}".into(),
            },
        },
    ];
    let blocks = build_prompt_blocks("Check [File: src/lib.rs] [Context: changes]", &atts);
    assert_eq!(blocks.len(), 3);
    assert!(matches!(&blocks[0], PromptBlock::Text(_)));
    assert!(matches!(
        &blocks[1],
        PromptBlock::ResourceLink { uri, name, mime_type, .. }
            if uri == "file:///repo/src/lib.rs" && name == "src/lib.rs" && mime_type.as_deref() == Some("text/x-rust")
    ));
    assert!(matches!(
        &blocks[2],
        PromptBlock::Resource { uri, text, .. }
            if uri == "rivet://changes" && text.as_deref() == Some("+fn ok() {}")
    ));
}


#[test]
fn session_picker_filters_by_title_prompt_and_id_and_formats_meta() {
    let now = 1_700_000_000_000_u64;
    let items = vec![
        SessionSummary {
            session_id: "sess_alpha_1".into(),
            title: Some("Refactor acpd locking".into()),
            updated_at_ms: Some(now - 120_000),
            message_count: Some(6),
            last_prompt: Some("Switch to RwLock".into()),
        },
        SessionSummary {
            session_id: "sess_beta_2".into(),
            title: None,
            updated_at_ms: Some(now - 3_600_000),
            message_count: Some(1),
            last_prompt: Some("Add Cmd+F transcript search".into()),
        },
    ];
    assert_eq!(filter_sessions(&items, "").len(), 2);
    assert_eq!(filter_sessions(&items, "rwlock").len(), 1);
    assert_eq!(filter_sessions(&items, "rwlock")[0].session_id, "sess_alpha_1");
    assert_eq!(filter_sessions(&items, "cmd+f").len(), 1);
    assert_eq!(filter_sessions(&items, "cmd+f")[0].session_id, "sess_beta_2");
    assert_eq!(filter_sessions(&items, "beta_2").len(), 1);
    assert_eq!(filter_sessions(&items, "nonexistent").len(), 0);

    let meta1 = format_session_meta(&items[0], now);
    assert!(meta1.contains("6 turns") && meta1.contains("ago"), "got: {meta1}");
    let meta2 = format_session_meta(&items[1], now);
    assert!(meta2.contains("1 turn") && meta2.contains("ago"), "got: {meta2}");
}


#[test]
fn mcp_servers_differ_detects_added_removed_and_changed_servers_ignoring_builtin_rivet() {
    let rivet_a = crate::acp::McpServerConfig::Http {
        name: "rivet".into(),
        url: "http://127.0.0.1:1000/mcp?tab=1".into(),
        headers: Vec::new(),
    };
    let rivet_b = crate::acp::McpServerConfig::Http {
        name: "rivet".into(),
        url: "http://127.0.0.1:2000/mcp?tab=2".into(),
        headers: Vec::new(),
    };
    let linear = crate::acp::McpServerConfig::Http {
        name: "linear".into(),
        url: "https://mcp.linear.app/mcp".into(),
        headers: Vec::new(),
    };
    let fs_srv = crate::acp::McpServerConfig::Stdio {
        name: "fs".into(),
        command: "npx".into(),
        args: vec!["-y".into(), "mcp-fs".into()],
        env: Vec::new(),
    };

    // Different built-in rivet URLs alone do NOT constitute user config drift.
    assert!(!crate::mcp::config::servers_differ(&[rivet_a.clone(), linear.clone()], &[rivet_b.clone(), linear.clone()]));
    // Adding a server triggers drift.
    assert!(crate::mcp::config::servers_differ(&[rivet_a.clone(), linear.clone()], &[rivet_a.clone(), linear.clone(), fs_srv.clone()]));
    // Order-independent when identical.
    assert!(!crate::mcp::config::servers_differ(&[rivet_a.clone(), linear.clone(), fs_srv.clone()], &[rivet_b, fs_srv, linear]));

    let before = crate::mcp::config::revision();
    crate::mcp::config::bump_revision();
    assert!(crate::mcp::config::revision() > before);
}

#[test]
fn semantic_block_autocomplete_matches_anywhere_and_skips_non_triggers() {
    let blocks = vec![
        crate::semantic_blocks::ResolvedSemanticBlock {
            tag: "orient".into(),
            description: "Inspect repo layout and git status".into(),
            placeholder: None,
            args_placeholder: None,
            prompt: Some("Run git status".into()),
            file: None,
            source: crate::semantic_blocks::SemanticBlockSource::Inline,
            enabled: true,
            is_custom: true,
        },
        crate::semantic_blocks::ResolvedSemanticBlock {
            tag: "review".into(),
            description: "Code review checklist".into(),
            placeholder: None,
            args_placeholder: None,
            prompt: None,
            file: None,
            source: crate::semantic_blocks::SemanticBlockSource::TagOnly,
            enabled: true,
            is_custom: true,
        },
    ];

    let menu = semantic_suggestions(">or", 3, &blocks).expect("matches >or");
    assert_eq!(menu.from, 0);
    assert_eq!(menu.items.len(), 1);
    assert_eq!(menu.items[0].name, "orient");
    assert_eq!(menu.items[0].action, SuggestionAction::InsertSemanticBlock("orient".into()));

    // Works mid-prompt after whitespace so multiple blocks can be stacked.
    let mid = semantic_suggestions("Intro >re", 9, &blocks).expect("matches mid-prompt >re");
    assert_eq!(mid.from, 6);
    assert_eq!(mid.items[0].name, "review");

    // Ignores comparison operators and double arrows.
    assert!(semantic_suggestions(">=", 2, &blocks).is_none());
    assert!(semantic_suggestions(">>", 2, &blocks).is_none());
    assert!(semantic_suggestions("foo>or", 6, &blocks).is_none());
}

#[test]
fn build_prompt_blocks_expands_workspace_discovered_skill_blocks_and_preserves_freeform() {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("rivet-ws-skills-{nanos}"));
    std::fs::create_dir_all(dir.join(".claude/skills/orient")).unwrap();
    std::fs::write(
        dir.join(".claude/skills/orient/SKILL.md"),
        "---\nname: orient\ndescription: Orient quickly\n---\nInspect git status and summarize {{args}}.",
    )
    .unwrap();

    let draft = "<orient args=\"src/agent_tab\">focus on composer</orient>\n<notes>keep brief</notes>";
    let blocks = build_prompt_blocks_for_cwd(draft, &[], Some(dir.to_str().unwrap()));
    assert_eq!(blocks.len(), 1);
    let PromptBlock::Text(wire) = &blocks[0] else {
        panic!("expected text prompt block");
    };
    assert!(wire.contains("<orient args=\"src/agent_tab\">"));
    assert!(wire.contains("Inspect git status and summarize src/agent_tab."));
    assert!(wire.contains("focus on composer"));
    assert!(wire.contains("<notes>keep brief</notes>"));

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn composer_overlay_and_edge_detection_avoid_caret_drift_and_single_line_arrow_lockout() {
    // Plain typing renders natively (no duplicate overlay).
    assert!(!needs_tagged_overlay("hello world", &[], false));
    assert!(!needs_tagged_overlay("Vec<String> [not a chip]", &[], false));
    // Commands and registered chips enable the monospace overlay.
    assert!(needs_tagged_overlay("/compact", &[], false));
    assert!(needs_tagged_overlay("see [File: src/lib.rs]", &[], false));
    assert!(needs_tagged_overlay(
        "check [↗ github.com]",
        &[("[↗ github.com]".into(), "https://github.com".into())],
        false
    ));

    // Single-line input where nsh-core content_h slightly exceeds AppKit caret_h (20 vs 12)
    // must still report (true, true) so Up/Down arrow keys can enter adjacent semantic blocks.
    assert_eq!(
        caret_at_segment_edges("single line", (11, 11), Some((8.0, 12.0, 20.0, 8.0))),
        (true, true)
    );
}

#[test]
fn multi_column_acp_tabs_never_steal_focus_from_each_other_or_palette() {
    use nsh_core::{
        ApproxTextEngine, Command, Core, EventKind, EventPayload, MountItem, Op,
        desktop::{WindowMode, WindowPlacement, WindowState},
        element::{Environment, Root, RustCall, RustOp, ToJs},
        keymap::{Key, Keymap, Keystroke, Modifiers},
        platform::Os,
    };
    use crate::{
        collapse::Collapse,
        hub::{Hub, PaletteOpen},
        panes::Columns,
        settings::Settings,
        state::AgentTab,
    };

    const TAB_A: u64 = 999_881;
    const TAB_B: u64 = 999_882;
    const OTHER_WS_TAB: u64 = 999_883;

    thread_local! {
        static TEST_SHELL: RefCell<Option<Shell>> = const { RefCell::new(None) };
        static TEST_HUB: RefCell<Option<Hub>> = const { RefCell::new(None) };
        static TEST_GROUPS: Cell<(u64, u64)> = const { Cell::new((0, 0)) };
        static LIVE_A: RefCell<Option<LiveAgent>> = const { RefCell::new(None) };
        static LIVE_B: RefCell<Option<LiveAgent>> = const { RefCell::new(None) };
    }

    fn make_live(cwd: &str, initial: &str) -> LiveAgent {
        let init = initial.to_owned();
        let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
            create_root(|| {
                let text = ComposerSegment::new_text_in_current_owner(init);
                (
                    signal(Vec::new()),
                    signal(vec![text]),
                    signal(Vec::new()),
                    signal(None),
                )
            })
        });
        LiveAgent {
            owner,
            agent_name: owner.run(|| signal("Agent".into())),
            harness: "omp".into(),
            cwd: cwd.into(),
            client: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(1)),
            entries,
            tool_calls: Rc::new(RefCell::new(HashMap::new())),
            permission: owner.run(|| signal(None)),
            permission_queue_len: owner.run(|| signal(0)),
            permission_queue: owner.run(|| signal(Vec::new())),
            permission_cursor: owner.run(|| signal(0)),
            pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
            question: owner.run(|| signal(None)),
            pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
            pending_ask_input: Rc::new(RefCell::new(None)),
            turn_had_ask_tool: Rc::new(Cell::new(false)),
            turn_had_elicitation: Rc::new(Cell::new(false)),
            answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
            pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
            turn_pr_refreshed: Rc::new(Cell::new(false)),
            last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
            error: owner.run(|| signal(None)),
            composer_segments,
            attachments,
            queued_prompts: owner.run(|| signal(Vec::new())),
            prompt_nav: owner.run(|| signal(None)),
            supports_steering: owner.run(|| signal(false)),
            force_dispatch_on_cancel: Rc::new(Cell::new(false)),
            local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
            submit_pulse: owner.run(|| signal((0, false))),
            pending_focus,
            last_focused_target: Rc::new(Cell::new(None)),
            next_image_num: Rc::new(Cell::new(1)),
            status: owner.run(|| signal(AgentStatus::Idle)),
            model: owner.run(|| signal(None)),
            models: owner.run(|| signal(None)),
            modes: owner.run(|| signal(None)),
            config_options: owner.run(|| signal(Vec::new())),
            plan: owner.run(|| signal(Vec::new())),
            activity_status: owner.run(|| signal(None)),
            last_turn_usage: Rc::new(RefCell::new(None)),
            turn_started_at_ms: Rc::new(Cell::new(None)),
            turn_edited_files: Rc::new(RefCell::new(Vec::new())),
            path_cache_rev: owner.run(|| signal(0)),
            usage: owner.run(|| signal(None)),
            applied_default_mode: Rc::new(Cell::new(false)),
            commands: owner.run(|| signal(Vec::new())),
            follow_tail: Rc::new(Cell::new(true)),
            scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
            started_at_ms: 0.0,
            wave_played: Rc::new(Cell::new(true)),
            active_todo: owner.run(|| signal(None)),
            active_todo_expanded: owner.run(|| signal(false)),
            superseded_todos: owner.run(|| signal(HashSet::new())),
            parked_walk: owner.run(|| signal(None)),
            paused_walk_badge: owner.run(|| signal(None)),
            parked_overlay: owner.run(|| signal(None)),
            parked_count: owner.run(|| signal(0)),
            pending_queue_clear: Rc::new(RefCell::new(None)),
            pending_reload: Rc::new(RefCell::new(None)),
            spawned_mcp_servers: owner.run(|| signal(Vec::new())),
            mcp_drift_dismissed_rev: owner.run(|| signal(0)),
            outage: OutageSignals::new(owner),
            mcp_auth: McpAuthSignals::new(owner),
        }
    }

    #[component]
    fn MultiAcpHost() -> impl IntoElement {
        theme::provide();
        let mut cols = Columns::default();
        cols.add(TAB_A, true);
        let group_a = cols.active_group;
        cols.add(TAB_B, true);
        let group_b = cols.active_group;
        cols.active_group = group_a;
        TEST_GROUPS.with(|g| g.set((group_a, group_b)));

        let mut other_cols = Columns::default();
        other_cols.add(OTHER_WS_TAB, true);

        let mut columns = HashMap::new();
        columns.insert("/tmp/ws-main".to_owned(), cols);
        columns.insert("/tmp/ws-other".to_owned(), other_cols);
        let make_tab = |id: u64, cwd: &str| AgentTab {
            id,
            cwd: cwd.into(),
            program: "omp".into(),
            args: vec!["acp".into()],
            label: format!("omp-{id}"),
            command: "omp acp".into(),
            status: AgentStatus::Idle,
            session_id: None,
            daemon_session_id: None,
            model: None,
            prompt: None,
        };
        let shell = Shell {
            settings: signal(Settings {
                directory: "/tmp/ws-main".into(),
                home: "/tmp".into(),
                tabs: Vec::new(),
                pinned: Vec::new(),
                groups: Vec::new(),
                group_ids: Default::default(),
                bookmarks: Default::default(),
                commands: Default::default(),
                extra: Default::default(),
            }),
            terms: signal(Vec::new()),
            docs: signal(Vec::new()),
            webs: signal(Vec::new()),
            agents: signal(vec![
                make_tab(TAB_A, "/tmp/ws-main"),
                make_tab(TAB_B, "/tmp/ws-main"),
                make_tab(OTHER_WS_TAB, "/tmp/ws-other"),
            ]),
            changes: signal(Vec::new()),
            settings_tab: signal(None),
            columns: signal(columns),
            statuses: signal(HashMap::new()),
            pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
            sidebar_open: signal(true),
            collapse: signal(Collapse::default()),
            collapse_tick: signal(0),
            panes_overlay: signal(false),
            focus_pending: signal(false),
            key_terminal: signal(None),
            run_id: signal(0),
        };
        provide_context(shell);
        TEST_SHELL.with(|s| *s.borrow_mut() = Some(shell));

        let hub = Hub {
            shell,
            thread: signal(Vec::new()),
            palette: signal(None),
            palette_input: element_ref(),
            palette_focused: signal(false),
            commands: signal(Vec::new()),
            navigating: signal(false),
        };
        provide_context(hub);
        TEST_HUB.with(|h| *h.borrow_mut() = Some(hub));

        let live_a = make_live("/tmp/ws-main", "init-a");
        let live_b = make_live("/tmp/ws-main", "init-b");
        LIVE_A.with(|s| *s.borrow_mut() = Some(live_a.clone()));
        LIVE_B.with(|s| *s.borrow_mut() = Some(live_b.clone()));
        SESSIONS.with(|s| {
            let mut m = s.borrow_mut();
            m.insert(TAB_A, live_a);
            m.insert(TAB_B, live_b);
        });

        view()
            .flex_1()
            .flex_row()
            .child(agent_view().tab(TAB_A as u32).group(group_a as u32).flex_1())
            .child(agent_view().tab(TAB_B as u32).group(group_b as u32).flex_1())
    }

    let set_window_focused = |core: &mut Core<ApproxTextEngine>, focused: bool| {
        let bounds = Bounds::new(point(px(0.0), px(0.0)), size(px(1200.0), px(700.0)));
        let mut state = WindowState::new(bounds, WindowPlacement::new(WindowMode::Normal, bounds));
        state.focused = focused;
        core.set_environment(Environment {
            os: Os::MacOs,
            window_state: Some(state),
            ..Default::default()
        });
    };
    let focus_cmds = |batch: Option<&nsh_core::MountBatch>| -> Vec<u32> {
        batch
            .into_iter()
            .flat_map(|b| b.items.iter())
            .filter_map(|item| match item {
                MountItem::Command { id, command: Command::Focus } => Some(*id),
                _ => None,
            })
            .collect()
    };
    let update_keymap = |batch: Option<&nsh_core::MountBatch>, km: &mut Option<std::sync::Arc<Keymap>>| {
        if let Some(b) = batch {
            for item in &b.items {
                if let MountItem::Keymap(next) = item {
                    *km = Some(next.clone());
                }
            }
        }
    };

    let mut core = Core::new(ApproxTextEngine, Size::new(px(1200.0), px(700.0)));
    set_window_focused(&mut core, true);
    core.mount_root(&Root::new::<MultiAcpHost>(|| ()));
    let batch1 = core.commit().expect("initial mount");
    let mut keymap = None;
    update_keymap(Some(&batch1), &mut keymap);

    let (_group_a, group_b) = TEST_GROUPS.with(Cell::get);
    let input_configs: Vec<(u32, bool, nsh_core::PasteBehavior)> = batch1
        .items
        .iter()
        .filter_map(|item| match item {
            MountItem::Input { id, config } => Some((*id, config.auto_focus, config.paste_behavior)),
            _ => None,
        })
        .collect();
    assert_eq!(input_configs.len(), 2, "expected one composer input per ACP column");
    let input_a = batch1
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::InputValue { id, text, .. } if text == "init-a" => Some(*id),
            _ => None,
        })
        .expect("input_a");
    let input_b = batch1
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::InputValue { id, text, .. } if text == "init-b" => Some(*id),
            _ => None,
        })
        .expect("input_b");
    assert!(
        input_configs.iter().all(|(_, af, _)| !*af),
        "composer inputs must not arm uncancellable delayed auto_focus on mount"
    );
    assert!(
        input_configs.iter().all(|(_, _, pb)| *pb == nsh_core::PasteBehavior::Report),
        "composer inputs must use PasteBehavior::Report for direct per-input paste"
    );
    core.run_component_tasks();
    let batch_mount_focus = core.commit();
    assert_eq!(
        focus_cmds(batch_mount_focus.as_ref()),
        vec![input_a],
        "only the active column's ACP composer should receive Focus after mount"
    );

    // Focusing Tab B's input activates column B without bouncing focus back to Tab A.
    core.component_event(input_a, EventKind::Focus, &EventPayload::None);
    let b_focus_a = core.commit();
    update_keymap(b_focus_a.as_ref(), &mut keymap);
    assert!(
        keymap
            .as_ref()
            .and_then(|km| km.find(Keystroke { modifiers: Modifiers { cmd: true, ..Default::default() }, key: Key::Char('v') }, true, false).fired())
            .is_none(),
        "focused ACP composer must not bind a global cmd+v shortcut"
    );

    core.component_event(input_a, EventKind::Blur, &EventPayload::None);
    core.component_event(input_b, EventKind::Focus, &EventPayload::None);
    let b_switch = core.commit();
    update_keymap(b_switch.as_ref(), &mut keymap);
    assert!(
        focus_cmds(b_switch.as_ref()).is_empty(),
        "switching focus natively to Tab B must not bounce Focus back to Tab A or re-emit Focus, got {:?}",
        focus_cmds(b_switch.as_ref())
    );

    // Programmatic pending_focus on inactive Tab A (e.g. clear_composer) must NOT steal focus from Tab B.
    let _ = core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(move |_| {
            let shell = TEST_SHELL.with(|s| s.borrow().expect("shell"));
            assert_eq!(
                shell.columns.with_untracked(|c| c.get("/tmp/ws-main").map(|cols| cols.active_group)),
                Some(group_b),
                "focusing Tab B should make column B active"
            );
            assert!(!shell.focus_pending.get_untracked(), "focus_pending must stay cleared");
            let live_a = LIVE_A.with(|s| s.borrow().clone().expect("live_a"));
            clear_composer(&live_a, true);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
    let b_bg_clear = core.commit();
    assert!(
        focus_cmds(b_bg_clear.as_ref()).is_empty(),
        "pending_focus on inactive Tab A must not steal focus from active Tab B, got {:?}",
        focus_cmds(b_bg_clear.as_ref())
    );

    // Opening Command Palette + OS window refocus + showing a tab in another workspace must NEVER steal focus.
    core.component_event(input_b, EventKind::Blur, &EventPayload::None);
    let _ = core.apply(Op::Rust(RustOp {
        call: 2,
        run: RustCall::Op(Box::new(|_| {
            let hub = TEST_HUB.with(|h| h.borrow().expect("hub"));
            let shell = TEST_SHELL.with(|s| s.borrow().expect("shell"));
            hub.palette.set(Some(PaletteOpen { n: 1, self_: None }));
            hub.palette_focused.set(true);
            // Showing a tab in another workspace must not set focus_pending in the current workspace.
            shell.show(OTHER_WS_TAB);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
    let b_palette = core.commit();
    assert!(
        focus_cmds(b_palette.as_ref()).is_empty(),
        "opening Command Palette or showing another workspace's tab must not steal focus, got {:?}",
        focus_cmds(b_palette.as_ref())
    );

    // Even if palette_focused momentarily drops while palette stays open, OS refocus must not steal focus.
    let _ = core.apply(Op::Rust(RustOp {
        call: 3,
        run: RustCall::Op(Box::new(|_| {
            let hub = TEST_HUB.with(|h| h.borrow().expect("hub"));
            hub.palette_focused.set(false);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
    let _ = core.commit();
    set_window_focused(&mut core, false);
    let _ = core.commit();
    set_window_focused(&mut core, true);
    let b_win_palette = core.commit();
    assert!(
        focus_cmds(b_win_palette.as_ref()).is_empty(),
        "OS window refocus while Command Palette is open must not steal focus to ACP, got {:?}",
        focus_cmds(b_win_palette.as_ref())
    );

    // Direct per-input EventKind::Paste works independently in both ACP tabs for text, URLs, and images.
    let paste_a = nsh_core::PasteEvent::new("hello in tab A");
    assert!(core.component_event(input_a, EventKind::Paste, &EventPayload::Paste(Box::new(paste_a))));
    let _ = core.commit();

    let paste_b_url = nsh_core::PasteEvent::new("https://github.com/acme/rivet/pull/77");
    assert!(core.component_event(input_b, EventKind::Paste, &EventPayload::Paste(Box::new(paste_b_url))));
    let _ = core.commit();

    // 1x1 valid PNG bytes for image paste test.
    let tiny_png: Vec<u8> = vec![
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
        0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
        0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
        0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
        0x42, 0x60, 0x82,
    ];
    let mut paste_b_img = nsh_core::PasteEvent::new("");
    paste_b_img.files.push(nsh_core::PastedFile::image(tiny_png));
    assert!(core.component_event(input_b, EventKind::Paste, &EventPayload::Paste(Box::new(paste_b_img))));
    let _ = core.commit();

    let _ = core.apply(Op::Rust(RustOp {
        call: 4,
        run: RustCall::Op(Box::new(|_| {
            let live_a = LIVE_A.with(|s| s.borrow().clone().expect("live_a"));
            let live_b = LIVE_B.with(|s| s.borrow().clone().expect("live_b"));
            assert!(serialize_composer(&live_a).contains("hello in tab A"));
            assert!(live_a.attachments.with_untracked(Vec::is_empty));
            let text_b = serialize_composer(&live_b);
            assert!(text_b.contains("[↗ "), "expected link chip in tab B, got {text_b:?}");
            assert!(text_b.contains("[Image #1]"), "expected image chip in tab B, got {text_b:?}");
            assert!(
                live_b.attachments.with_untracked(|list| list.iter().any(|a| matches!(a.kind, AttachmentKind::Image { .. }))),
                "tab B should have an image attachment"
            );
            close(TAB_A);
            close(TAB_B);
            TEST_SHELL.with(|s| s.borrow_mut().take());
            TEST_HUB.with(|h| h.borrow_mut().take());
            LIVE_A.with(|s| s.borrow_mut().take());
            LIVE_B.with(|s| s.borrow_mut().take());
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
}

#[test]
fn agent_view_sticky_prompt_tracks_real_layout_submission_and_scroll_up() {
    use nsh_core::{
        ApproxTextEngine, Command, Core, EventKind, EventPayload, MountItem, Op, PayloadValue, Size,
        element::{JsEvent, Root, RustCall, RustOp, ToJs},
    };
    use crate::{
        collapse::Collapse,
        hub::Hub,
        panes::Columns,
        settings::Settings,
        state::AgentTab,
    };

    const TAB_ID: u64 = 999_884;
    const P1: &str = "STICKY_TEST_PROMPT_ONE";
    const P2: &str = "STICKY_TEST_PROMPT_TWO";
    const P3: &str = "STICKY_TEST_PROMPT_THREE";
    const P4: &str = "STICKY_TEST_PROMPT_FOUR";

    thread_local! {
        static TEST_LIVE: RefCell<Option<LiveAgent>> = const { RefCell::new(None) };
        static TEST_GROUP: Cell<u64> = const { Cell::new(0) };
    }

    fn push_user(live: &LiveAgent, body: &str) {
        let (text, attachments, animate_in) = live.owner.run(|| {
            (signal(body.to_owned()), signal(Vec::new()), signal(None))
        });
        live.entries.update(|list| {
            list.push(ThreadEntry {
                key: next_key(),
                kind: EntryKind::User { text, attachments, animate_in },
            });
        });
    }

    fn push_long_assistant(live: &LiveAgent, label: &str) {
        let body: String = (0..45)
            .map(|i| format!("{label} paragraph line {i} with enough content to push the transcript vertically."))
            .collect::<Vec<_>>()
            .join("\n\n");
        let (text, streaming, turn_meta) = live.owner.run(|| {
            (signal(body), signal(false), signal(None))
        });
        live.entries.update(|list| {
            list.push(ThreadEntry {
                key: next_key(),
                kind: EntryKind::Assistant { text, streaming, turn_meta },
            });
        });
    }

    #[component]
    fn StickyTestHost() -> impl IntoElement {
        theme::provide();
        let mut cols = Columns::default();
        cols.add(TAB_ID, true);
        let group_id = cols.active_group;
        TEST_GROUP.with(|g| g.set(group_id));

        let shell = Shell {
            settings: signal(Settings {
                directory: "/tmp/ws-sticky".into(),
                home: "/tmp".into(),
                tabs: Vec::new(),
                pinned: Vec::new(),
                groups: Vec::new(),
                group_ids: Default::default(),
                bookmarks: Default::default(),
                commands: Default::default(),
                extra: Default::default(),
            }),
            terms: signal(Vec::new()),
            docs: signal(Vec::new()),
            webs: signal(Vec::new()),
            agents: signal(vec![AgentTab {
                id: TAB_ID,
                cwd: "/tmp/ws-sticky".into(),
                program: "omp".into(),
                args: vec!["acp".into()],
                label: "omp-sticky".into(),
                command: "omp acp".into(),
                status: AgentStatus::Idle,
                session_id: None,
                daemon_session_id: None,
                model: None,
                prompt: None,
            }]),
            changes: signal(Vec::new()),
            settings_tab: signal(None),
            columns: signal(HashMap::from([("/tmp/ws-sticky".into(), cols)])),
            statuses: signal(HashMap::new()),
            pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
            sidebar_open: signal(false),
            collapse: signal(Collapse::default()),
            collapse_tick: signal(0),
            panes_overlay: signal(false),
            focus_pending: signal(false),
            key_terminal: signal(None),
            run_id: signal(0),
        };
        provide_context(shell);
        provide_context(Hub {
            shell,
            thread: signal(Vec::new()),
            palette: signal(None),
            palette_input: element_ref(),
            palette_focused: signal(false),
            commands: signal(Vec::new()),
            navigating: signal(false),
        });

        let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
            create_root(|| {
                let seg = ComposerSegment::new_text_in_current_owner(String::new());
                (signal(Vec::new()), signal(vec![seg]), signal(Vec::new()), signal(None))
            })
        });
        let live = LiveAgent {
            owner,
            agent_name: owner.run(|| signal("Agent".into())),
            harness: "omp".into(),
            cwd: "/tmp/ws-sticky".into(),
            client: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(1)),
            entries,
            tool_calls: Rc::new(RefCell::new(HashMap::new())),
            permission: owner.run(|| signal(None)),
            permission_queue_len: owner.run(|| signal(0)),
            permission_queue: owner.run(|| signal(Vec::new())),
            permission_cursor: owner.run(|| signal(0)),
            pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
            question: owner.run(|| signal(None)),
            pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
            pending_ask_input: Rc::new(RefCell::new(None)),
            turn_had_ask_tool: Rc::new(Cell::new(false)),
            turn_had_elicitation: Rc::new(Cell::new(false)),
            answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
            pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
            turn_pr_refreshed: Rc::new(Cell::new(false)),
            last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
            error: owner.run(|| signal(None)),
            composer_segments,
            attachments,
            queued_prompts: owner.run(|| signal(Vec::new())),
            prompt_nav: owner.run(|| signal(None)),
            supports_steering: owner.run(|| signal(false)),
            force_dispatch_on_cancel: Rc::new(Cell::new(false)),
            local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
            submit_pulse: owner.run(|| signal((0, false))),
            pending_focus,
            last_focused_target: Rc::new(Cell::new(None)),
            next_image_num: Rc::new(Cell::new(1)),
            status: owner.run(|| signal(AgentStatus::Idle)),
            model: owner.run(|| signal(None)),
            models: owner.run(|| signal(None)),
            modes: owner.run(|| signal(None)),
            config_options: owner.run(|| signal(Vec::new())),
            plan: owner.run(|| signal(Vec::new())),
            activity_status: owner.run(|| signal(None)),
            last_turn_usage: Rc::new(RefCell::new(None)),
            turn_started_at_ms: Rc::new(Cell::new(None)),
            turn_edited_files: Rc::new(RefCell::new(Vec::new())),
            path_cache_rev: owner.run(|| signal(0)),
            usage: owner.run(|| signal(None)),
            applied_default_mode: Rc::new(Cell::new(false)),
            commands: owner.run(|| signal(Vec::new())),
            follow_tail: Rc::new(Cell::new(true)),
            scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
            started_at_ms: 0.0,
            wave_played: Rc::new(Cell::new(true)),
            active_todo: owner.run(|| signal(None)),
            active_todo_expanded: owner.run(|| signal(false)),
            superseded_todos: owner.run(|| signal(HashSet::new())),
            parked_walk: owner.run(|| signal(None)),
            paused_walk_badge: owner.run(|| signal(None)),
            parked_overlay: owner.run(|| signal(None)),
            parked_count: owner.run(|| signal(0)),
            pending_queue_clear: Rc::new(RefCell::new(None)),
            pending_reload: Rc::new(RefCell::new(None)),
            spawned_mcp_servers: owner.run(|| signal(Vec::new())),
            mcp_drift_dismissed_rev: owner.run(|| signal(0)),
            outage: OutageSignals::new(owner),
            mcp_auth: McpAuthSignals::new(owner),
        };
        push_user(&live, P1);
        push_long_assistant(&live, "RESP_1");
        push_user(&live, P2);
        push_long_assistant(&live, "RESP_2");
        push_user(&live, P3);
        push_long_assistant(&live, "RESP_3");

        TEST_LIVE.with(|s| *s.borrow_mut() = Some(live.clone()));
        SESSIONS.with(|s| {
            s.borrow_mut().insert(TAB_ID, live);
        });

        view()
            .flex_1()
            .flex_col()
            .child(agent_view().tab(TAB_ID as u32).group(group_id as u32).flex_1())
    }

    struct StickySim {
        scroll_id: u32,
        y: f32,
        content_h: f32,
        viewport_h: f32,
        applied: u32,
        parents: HashMap<u32, u32>,
        texts: HashMap<u32, String>,
    }

    impl StickySim {
        fn new() -> Self {
            Self {
                scroll_id: 0,
                y: 0.0,
                content_h: 0.0,
                viewport_h: 0.0,
                applied: 0,
                parents: HashMap::new(),
                texts: HashMap::new(),
            }
        }

        fn max_y(&self) -> f32 {
            (self.content_h - self.viewport_h).max(0.0)
        }

        fn is_inside_scroll(&self, mut id: u32) -> bool {
            while let Some(&p) = self.parents.get(&id) {
                if p == self.scroll_id {
                    return true;
                }
                id = p;
            }
            false
        }

        fn scroll_payload(&self) -> EventPayload {
            EventPayload::Map(vec![
                ("offset", PayloadValue::Point(point(px(0.0), px(self.y)))),
                ("contentSize", PayloadValue::Size(Size::new(px(760.0), px(self.content_h)))),
                ("size", PayloadValue::Size(Size::new(px(760.0), px(self.viewport_h)))),
                ("zoomScale", PayloadValue::Number(1.0)),
            ])
        }

        fn apply_batch(&mut self, batch: &nsh_core::MountBatch, core: &mut Core<ApproxTextEngine>) -> bool {
            let mut moved = false;
            for item in &batch.items {
                match item {
                    MountItem::Create { id, kind: nsh_core::ViewKind::Scroll } => {
                        if self.scroll_id == 0 {
                            self.scroll_id = *id;
                        }
                    }
                    MountItem::Insert { parent, child, .. } => {
                        self.parents.insert(*child, *parent);
                    }
                    MountItem::Delete { id } => {
                        self.parents.remove(id);
                        self.texts.remove(id);
                    }
                    MountItem::Text { id, text, .. } => {
                        self.texts.insert(*id, text.text.clone());
                    }
                    MountItem::Frame { id, frame } if *id == self.scroll_id => {
                        self.viewport_h = frame.size.height.0;
                    }
                    MountItem::ScrollContent { id, size } if *id == self.scroll_id => {
                        self.content_h = size.height.0;
                    }
                    MountItem::ScrollBy { id, dy, .. } if *id == self.scroll_id => {
                        self.applied += 1;
                        self.y = (self.y + dy.0).clamp(0.0, self.max_y());
                        moved = true;
                    }
                    MountItem::Command { id, command: Command::ScrollTo { y, .. } } if *id == self.scroll_id => {
                        self.applied += 1;
                        self.y = y.0.clamp(0.0, self.max_y());
                        moved = true;
                    }
                    _ => {}
                }
            }
            if moved && self.scroll_id != 0 {
                core.set_scroll_offset(self.scroll_id, point(px(0.0), px(self.y)), self.applied);
                let payload = self.scroll_payload();
                let _ = core.component_event(self.scroll_id, EventKind::Scroll, &payload);
            }
            moved
        }

        fn pump(&mut self, core: &mut Core<ApproxTextEngine>) {
            let mut events = Vec::new();
            for _ in 0..40 {
                core.begin_mount_turn();
                let batch = core.commit();
                let mut activity = false;
                if let Some(ref b) = batch {
                    activity |= self.apply_batch(b, core);
                }
                events.clear();
                core.take_events(&mut events);
                for ev in events.drain(..) {
                    if let JsEvent::Event(id, kind, payload) = ev {
                        let _ = core.component_event(id, kind, &payload);
                        activity = true;
                    }
                }
                if !activity && !core.has_paced_mounts() {
                    break;
                }
            }
        }

        fn scroll_to(&mut self, core: &mut Core<ApproxTextEngine>, target_y: f32) {
            self.applied += 1;
            self.y = target_y.clamp(0.0, self.max_y());
            core.set_scroll_offset(self.scroll_id, point(px(0.0), px(self.y)), self.applied);
            let payload = self.scroll_payload();
            let _ = core.component_event(self.scroll_id, EventKind::Scroll, &payload);
            self.pump(core);
        }

        /// A prompt is floating in the sticky overlay iff its text node is mounted
        /// outside the transcript scroll view (inside `sticky_prompt_overlay`).
        fn is_sticky(&self, needle: &str) -> bool {
            self.texts
                .iter()
                .any(|(&id, t)| t.as_str() == needle && !self.is_inside_scroll(id))
        }

        fn is_inline_visible(&self, needle: &str) -> bool {
            self.texts
                .iter()
                .any(|(&id, t)| t.as_str() == needle && self.is_inside_scroll(id))
        }
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    core.mount_root(&Root::new::<StickyTestHost>(|| ()));
    let mut sim = StickySim::new();
    let initial = core.commit().expect("initial mount");
    sim.apply_batch(&initial, &mut core);
    sim.pump(&mut core);
    assert!(sim.content_h > 2500.0, "expected tall 3-turn transcript, got {}", sim.content_h);

    // At the bottom of Turn 3: P3 is sticky; P1 and P2 are not.
    assert!(sim.is_sticky(P3), "expected P3 to stick at bottom (y={}, ch={})", sim.y, sim.content_h);
    assert!(!sim.is_sticky(P1));
    assert!(!sim.is_sticky(P2));

    // Submitting P4 at the bottom must NOT float P4 at the top right;
    // P4 sits inline at the bottom while P3 stays sticky for Turn 3's tail.
    let _ = core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let live = TEST_LIVE.with(|s| s.borrow().clone().expect("live"));
            live.follow_tail.set(true);
            live.status.set(AgentStatus::Running);
            push_user(&live, P4);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
    sim.pump(&mut core);
    assert!(
        sim.is_inline_visible(P4) && !sim.is_sticky(P4),
        "newly submitted P4 at the bottom must sit inline and NOT float at top right (y={}, ch={})",
        sim.y,
        sim.content_h
    );
    assert!(sim.is_sticky(P3), "P3 should remain sticky while P4 is still visible at the bottom");

    // Once Turn 4's response scrolls past P4, P4 sticks at the top!
    let _ = core.apply(Op::Rust(RustOp {
        call: 2,
        run: RustCall::Op(Box::new(|_| {
            let live = TEST_LIVE.with(|s| s.borrow().clone().expect("live"));
            push_long_assistant(&live, "RESP_4");
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
    sim.pump(&mut core);
    assert!(sim.is_sticky(P4), "P4 should stick once scrolled past it (y={}, ch={})", sim.y, sim.content_h);
    assert!(!sim.is_sticky(P3));

    // Scrolling UP past the last prompt (P4) into Turn 3 makes P3 sticky.
    let mid_turn_3 = sim.content_h * 0.62;
    sim.scroll_to(&mut core, mid_turn_3);
    assert!(sim.is_sticky(P3), "scrolling up past P4 into Turn 3 should stick P3 (y={mid_turn_3})");
    assert!(!sim.is_sticky(P4));

    // Scrolling further UP past P3 into Turn 2 makes P2 sticky.
    let mid_turn_2 = sim.content_h * 0.37;
    sim.scroll_to(&mut core, mid_turn_2);
    assert!(sim.is_sticky(P2), "scrolling up past P3 into Turn 2 should stick P2 (y={mid_turn_2})");
    assert!(!sim.is_sticky(P3));

    // Scrolling further UP past P2 into Turn 1 makes P1 sticky.
    let mid_turn_1 = sim.content_h * 0.12;
    sim.scroll_to(&mut core, mid_turn_1);
    assert!(sim.is_sticky(P1), "scrolling up past P2 into Turn 1 should stick P1 (y={mid_turn_1})");
    assert!(!sim.is_sticky(P2));

    // Scrolling all the way to the top un-sticks P1.
    sim.scroll_to(&mut core, 0.0);
    assert!(!sim.is_sticky(P1) && !sim.is_sticky(P2) && !sim.is_sticky(P3) && !sim.is_sticky(P4));

    let _ = core.apply(Op::Rust(RustOp {
        call: 3,
        run: RustCall::Op(Box::new(|_| {
            close(TAB_ID);
            TEST_LIVE.with(|s| s.borrow_mut().take());
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
}

#[test]
fn paste_semantic_blocks_splits_preserves_links_protects_secrets_and_handles_edge_cases() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    let f = RefCell::new(Some(Box::new(|| {
        let (owner, (live, text_sig, selection, force_sel)) = Owner::detached().run(|| {
            create_root(|| {
                let text_seg = ComposerSegment::new_text_in_current_owner(String::new());
                let text_sig = text_seg.text_signal();
                let selection = signal((0_usize, 0_usize));
                let force_sel = signal_with((0_u32, 0_u32), SignalEquals::Never);
                let live = LiveAgent {
                    owner: Owner::current(),
                    agent_name: signal("Agent".into()),
                    harness: "omp".into(),
                    cwd: "/tmp".into(),
                    client: Rc::new(RefCell::new(None)),
                    generation: Rc::new(Cell::new(1)),
                    entries: signal(Vec::new()),
                    tool_calls: Rc::new(RefCell::new(HashMap::new())),
                    permission: signal(None),
                    permission_queue_len: signal(0),
                    permission_queue: signal(Vec::new()),
                    permission_cursor: signal(0),
                    pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                    question: signal(None),
                    pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                    pending_ask_input: Rc::new(RefCell::new(None)),
                    turn_had_ask_tool: Rc::new(Cell::new(false)),
                    turn_had_elicitation: Rc::new(Cell::new(false)),
                    answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                    pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                    turn_pr_refreshed: Rc::new(Cell::new(false)),
                    last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                    error: signal(None),
                    composer_segments: signal(vec![text_seg]),
                    attachments: signal(Vec::new()),
                    queued_prompts: signal(Vec::new()),
                    prompt_nav: signal(None),
                    supports_steering: signal(false),
                    force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                    local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                    submit_pulse: signal((0, false)),
                    pending_focus: signal(None),
                    last_focused_target: Rc::new(Cell::new(None)),
                    next_image_num: Rc::new(Cell::new(1)),
                    status: signal(AgentStatus::Idle),
                    model: signal(None),
                    models: signal(None),
                    modes: signal(None),
                    config_options: signal(Vec::new()),
                    plan: signal(Vec::new()),
                    activity_status: signal(None),
                    last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: signal(0),
                    usage: signal(None),
                    applied_default_mode: Rc::new(Cell::new(false)),
                    commands: signal(Vec::new()),
                    follow_tail: Rc::new(Cell::new(true)),
                    scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
                    started_at_ms: 0.0,
                    wave_played: Rc::new(Cell::new(true)),
                    active_todo: signal(None),
                    active_todo_expanded: signal(false),
                    superseded_todos: signal(HashSet::new()),
                    parked_walk: signal(None),
                    paused_walk_badge: signal(None),
                    parked_overlay: signal(None),
                    parked_count: signal(0),
                    pending_queue_clear: Rc::new(RefCell::new(None)),
                    pending_reload: Rc::new(RefCell::new(None)),
                    spawned_mcp_servers: signal(Vec::new()),
                    mcp_drift_dismissed_rev: signal(0),
                    outage: OutageSignals::in_current_owner(),
                    mcp_auth: McpAuthSignals::in_current_owner(),
                };
                (live, text_sig, selection, force_sel)
            })
        });

        let active = ActiveInput { text: text_sig, selection, force_sel };

        // 1. Pasting a batch of semantic blocks into an empty composer turns each into an editable card
        //    plus a trailing empty text segment, chipifying normal URLs but never <secret> bodies or args.
        let batch1 = concat!(
            "\n<role>You are a Rust engineer.</role>\n",
            "<orient args=\"https://example.com/spec\">Review https://github.com/acme/rivet/pull/42</orient>\n\n",
            "<task>\nLine 1\n```xml\n<inner>keep</inner>\n```\nLine 2\n</task>\n",
            "<secret args=\"DB_URL\">https://user:pass@db.internal/prod</secret>\n",
        );
        paste_text_into_composer(&live, Some(&active), batch1);
        assert_eq!(
            composer_snapshot(&live),
            vec![
                ComposerPart::Block {
                    tag: "role".into(),
                    args: String::new(),
                    content: "You are a Rust engineer.".into(),
                },
                ComposerPart::Block {
                    tag: "orient".into(),
                    args: "https://example.com/spec".into(),
                    content: "Review [↗ PR #42]".into(),
                },
                ComposerPart::Block {
                    tag: "task".into(),
                    args: String::new(),
                    content: "Line 1\n```xml\n<inner>keep</inner>\n```\nLine 2".into(),
                },
                ComposerPart::Block {
                    tag: "secret".into(),
                    args: "DB_URL".into(),
                    content: "https://user:pass@db.internal/prod".into(),
                },
                ComposerPart::Text(String::new()),
            ]
        );
        // Only the PR URL inside <orient> should be a link attachment — never the secret URL or args URL.
        assert_eq!(live.attachments.with_untracked(Vec::len), 1);
        // Trailing text segment was reused and stays focused at offset 0.
        let trailing_id = live.composer_segments.with_untracked(|s| s.last().unwrap().id);
        assert_eq!(
            live.pending_focus.get_untracked().map(|(_, t, off)| (t, off)),
            Some((FocusTarget { seg_id: trailing_id, slot: SegmentSlot::Text }, Some(0)))
        );

        // 2. Immediately pasting a second batch into the trailing text segment stacks more cards cleanly.
        paste_text_into_composer(&live, Some(&active), "<1>Step one</1><2>Step two</2>");
        assert_eq!(live.composer_segments.with_untracked(Vec::len), 7);
        assert!(matches!(
            &composer_snapshot(&live)[4],
            ComposerPart::Block { tag, content, .. } if tag == "1" && content == "Step one"
        ));
        assert!(matches!(
            &composer_snapshot(&live)[5],
            ComposerPart::Block { tag, content, .. } if tag == "2" && content == "Step two"
        ));
        assert_eq!(composer_snapshot(&live)[6], ComposerPart::Text(String::new()));

        // 3. Pasting XML inside an existing BlockBody keeps it inside that block's body (no split),
        //    and pasting a URL inside a <secret> block body does NOT register a link attachment.
        let secret_body_sig = live.composer_segments.with_untracked(|s| s[3].text_signal());
        let sec_sel = owner.run(|| signal((0_usize, 0_usize)));
        let sec_force = owner.run(|| signal_with((0_u32, 0_u32), SignalEquals::Never));
        let secret_active = ActiveInput { text: secret_body_sig, selection: sec_sel, force_sel: sec_force };
        paste_text_into_composer(&live, Some(&secret_active), "https://secret.example.com/tok ");
        assert_eq!(live.attachments.with_untracked(Vec::len), 1);
        assert!(secret_body_sig.get_untracked().starts_with("https://secret.example.com/tok "));

        let role_body_sig = live.composer_segments.with_untracked(|s| s[0].text_signal());
        let role_len = utf16_of(&role_body_sig.get_untracked(), role_body_sig.get_untracked().len()) as usize;
        let role_sel = owner.run(|| signal((role_len, role_len)));
        let role_force = owner.run(|| signal_with((0_u32, 0_u32), SignalEquals::Never));
        let role_active = ActiveInput { text: role_body_sig, selection: role_sel, force_sel: role_force };
        paste_text_into_composer(&live, Some(&role_active), " <note>inline</note>");
        assert_eq!(live.composer_segments.with_untracked(Vec::len), 7);
        assert_eq!(role_body_sig.get_untracked(), "You are a Rust engineer. <note>inline</note>");

        // 4. Pasting in the middle of existing text (replacing a selection) splits cleanly and sets caret.
        clear_composer(&live, false);
        let seg0_sig = live.composer_segments.with_untracked(|s| s[0].text_signal());
        seg0_sig.set("Hello REPLACE world".into());
        let mid_sel = owner.run(|| signal((6_usize, 13_usize)));
        let mid_force = owner.run(|| signal_with((0_u32, 0_u32), SignalEquals::Never));
        let mid_active = ActiveInput { text: seg0_sig, selection: mid_sel, force_sel: mid_force };
        paste_text_into_composer(&live, Some(&mid_active), "start\n<ctx>middle</ctx>\nend");
        assert_eq!(
            composer_snapshot(&live),
            vec![
                ComposerPart::Text("Hello start".into()),
                ComposerPart::Block { tag: "ctx".into(), args: String::new(), content: "middle".into() },
                ComposerPart::Text("end world".into()),
            ]
        );
        let tail_id = live.composer_segments.with_untracked(|s| s[2].id);
        assert_eq!(
            live.pending_focus.get_untracked().map(|(_, t, off)| (t, off)),
            Some((FocusTarget { seg_id: tail_id, slot: SegmentSlot::Text }, Some(3)))
        );

        // 5. Pasting XML inside markdown fenced code blocks or inline backticks remains plain text.
        clear_composer(&live, false);
        let plain_sig = live.composer_segments.with_untracked(|s| s[0].text_signal());
        let plain_sel = owner.run(|| signal((0_usize, 0_usize)));
        let plain_force = owner.run(|| signal_with((0_u32, 0_u32), SignalEquals::Never));
        let plain_active = ActiveInput { text: plain_sig, selection: plain_sel, force_sel: plain_force };
        let code_snippet = "Use `<role>text</role>` or:\n```xml\n<dependency>foo</dependency>\n```";
        paste_text_into_composer(&live, Some(&plain_active), code_snippet);
        assert_eq!(composer_single_plain_text(&live).as_deref(), Some(code_snippet));

        // 6. Native Edit -> Paste detector finds multi-char XML insertions and ignores single-char typing.
        assert_eq!(detect_pasted_semantic_edit("<role>hi</role", "<role>hi</role>"), None);
        assert_eq!(
            detect_pasted_semantic_edit("Intro  Outro", "Intro <a/><a>hi</a> Outro"),
            Some((6, 19))
        );

        owner.dispose();
    }) as Box<dyn FnOnce()>));
    let done = Rc::new(Cell::new(false));
    let done_inner = done.clone();
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(move |_| {
            (f.borrow_mut().take().unwrap())();
            done_inner.set(true);
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("rust op executes cleanly");
    assert!(done.get());
}

#[test]
fn paste_many_semantic_blocks_displays_all_cards_in_composer_ui() {
    use nsh_core::{
        ApproxTextEngine, Core, EventKind, EventPayload, MountItem, Op,
        element::{Root, RustCall, RustOp, ToJs},
    };
    use crate::{collapse::Collapse, panes::Columns, settings::Settings, state::AgentTab};

    const TEST_TAB_ID: u64 = 999_912;

    thread_local! {
        static LIVE: RefCell<Option<LiveAgent>> = const { RefCell::new(None) };
    }

    #[component]
    fn TestPasteBlocksHost() -> impl IntoElement {
        theme::provide();
        let mut cols = Columns::default();
        cols.add(TEST_TAB_ID, true);
        let acp_group = cols.active_group;
        let mut columns = HashMap::new();
        columns.insert("/tmp".to_owned(), cols);
        let shell = Shell {
            settings: signal(Settings {
                directory: "/tmp".into(),
                home: "/tmp".into(),
                tabs: Vec::new(),
                pinned: Vec::new(),
                groups: Vec::new(),
                group_ids: Default::default(),
                bookmarks: Default::default(),
                commands: Default::default(),
                extra: Default::default(),
            }),
            terms: signal(Vec::new()),
            docs: signal(Vec::new()),
            webs: signal(Vec::new()),
            agents: signal(vec![AgentTab {
                id: TEST_TAB_ID,
                cwd: "/tmp".into(),
                program: "omp".into(),
                args: vec!["acp".into()],
                label: "omp".into(),
                command: "omp acp".into(),
                status: AgentStatus::Idle,
                session_id: None,
                daemon_session_id: None,
                model: None,
                prompt: None,
            }]),
            changes: signal(Vec::new()),
            settings_tab: signal(None),
            columns: signal(columns),
            statuses: signal(HashMap::new()),
            pr_refresh: signal(HashMap::new()),
            file_refresh: signal(HashMap::new()),
            changes_refresh: signal(HashMap::new()),
            sidebar_open: signal(true),
            collapse: signal(Collapse::default()),
            collapse_tick: signal(0),
            panes_overlay: signal(false),
            focus_pending: signal(false),
            key_terminal: signal(None),
            run_id: signal(0),
        };
        provide_context(shell);

        let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
            create_root(|| {
                (
                    signal(Vec::new()),
                    signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                    signal(Vec::new()),
                    signal(None),
                )
            })
        });
        let live = LiveAgent {
            owner,
            agent_name: owner.run(|| signal("Agent".into())),
            harness: "omp".into(),
            cwd: "/tmp".into(),
            client: Rc::new(RefCell::new(None)),
            generation: Rc::new(Cell::new(1)),
            entries,
            tool_calls: Rc::new(RefCell::new(HashMap::new())),
            permission: owner.run(|| signal(None)),
            permission_queue_len: owner.run(|| signal(0)),
            permission_queue: owner.run(|| signal(Vec::new())),
            permission_cursor: owner.run(|| signal(0)),
            pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
            question: owner.run(|| signal(None)),
            pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
            pending_ask_input: Rc::new(RefCell::new(None)),
            turn_had_ask_tool: Rc::new(Cell::new(false)),
            turn_had_elicitation: Rc::new(Cell::new(false)),
            answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
            pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
            turn_pr_refreshed: Rc::new(Cell::new(false)),
            last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
            error: owner.run(|| signal(None)),
            composer_segments,
            attachments,
            queued_prompts: owner.run(|| signal(Vec::new())),
            prompt_nav: owner.run(|| signal(None)),
            supports_steering: owner.run(|| signal(false)),
            force_dispatch_on_cancel: Rc::new(Cell::new(false)),
            local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
            submit_pulse: owner.run(|| signal((0, false))),
            pending_focus,
            last_focused_target: Rc::new(Cell::new(None)),
            next_image_num: Rc::new(Cell::new(1)),
            status: owner.run(|| signal(AgentStatus::Idle)),
            model: owner.run(|| signal(None)),
            models: owner.run(|| signal(None)),
            modes: owner.run(|| signal(None)),
            config_options: owner.run(|| signal(Vec::new())),
            plan: owner.run(|| signal(Vec::new())),
            activity_status: owner.run(|| signal(None)),
            last_turn_usage: Rc::new(RefCell::new(None)),
            turn_started_at_ms: Rc::new(Cell::new(None)),
            turn_edited_files: Rc::new(RefCell::new(Vec::new())),
            path_cache_rev: owner.run(|| signal(0)),
            usage: owner.run(|| signal(None)),
            applied_default_mode: Rc::new(Cell::new(false)),
            commands: owner.run(|| signal(Vec::new())),
            follow_tail: Rc::new(Cell::new(true)),
            scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
            started_at_ms: 0.0,
            wave_played: Rc::new(Cell::new(true)),
            active_todo: owner.run(|| signal(None)),
            active_todo_expanded: owner.run(|| signal(false)),
            superseded_todos: owner.run(|| signal(HashSet::new())),
            parked_walk: owner.run(|| signal(None)),
            paused_walk_badge: owner.run(|| signal(None)),
            parked_overlay: owner.run(|| signal(None)),
            parked_count: owner.run(|| signal(0)),
            pending_queue_clear: Rc::new(RefCell::new(None)),
            pending_reload: Rc::new(RefCell::new(None)),
            spawned_mcp_servers: owner.run(|| signal(Vec::new())),
            mcp_drift_dismissed_rev: owner.run(|| signal(0)),
            outage: OutageSignals::new(owner),
            mcp_auth: McpAuthSignals::new(owner),
        };
        LIVE.with(|slot| *slot.borrow_mut() = Some(live.clone()));
        SESSIONS.with(|s| s.borrow_mut().insert(TEST_TAB_ID, live));

        view()
            .flex_1()
            .child(agent_view().tab(TEST_TAB_ID as u32).group(acp_group as u32).flex_1())
    }

    let mut core = Core::new(ApproxTextEngine, Size::new(px(900.0), px(760.0)));
    core.mount_root(&Root::new::<TestPasteBlocksHost>(|| ()));
    let batch1 = core.commit().expect("initial mount batch");
    let text_input_id = batch1
        .items
        .iter()
        .find_map(|item| match item {
            MountItem::Create { id, kind: nsh_core::ViewKind::Input } => Some(*id),
            _ => None,
        })
        .expect("composer text input mounts");
    assert!(core.component_event(text_input_id, EventKind::Focus, &EventPayload::None));
    let _ = core.commit();

    // 1. Paste 6 semantic blocks via EventKind::Paste (Cmd+V).
    let pasted = concat!(
        "<role>Senior Rust engineer</role>\n",
        "<orient args=\"src/agent_tab\">Check composer and attachments</orient>\n",
        "<context>\nLine 1\nLine 2\nLine 3\nLine 4\n</context>\n",
        "<task>Parse semantic blocks on paste</task>\n",
        "<secret args=\"STRIPE_KEY\">sk_live_test_999</secret>\n",
        "<notes>Keep tests fast</notes>",
    );
    let ev = nsh_core::PasteEvent::new(pasted);
    assert!(core.component_event(text_input_id, EventKind::Paste, &EventPayload::Paste(Box::new(ev))));
    let batch2 = core.commit().expect("paste mount batch");

    let mut tag_ids: Vec<u32> = Vec::new();
    let mut body_ids: Vec<u32> = Vec::new();
    let mut input_values: HashMap<u32, String> = HashMap::new();
    let mut layouts: HashMap<u32, nsh_core::Bounds<Points>> = HashMap::new();
    let mut parents: HashMap<u32, u32> = HashMap::new();
    for item in batch1.items.iter().chain(batch2.items.iter()) {
        match item {
            MountItem::Insert { parent, child, .. } => {
                parents.insert(*child, *parent);
            }
            MountItem::Frame { id, frame } => {
                layouts.insert(*id, *frame);
            }
            _ => {}
        }
    }
    for item in &batch2.items {
        match item {
            MountItem::Input { id, config } => {
                if config.placeholder == "tag" {
                    tag_ids.push(*id);
                } else if config.multiline && *id != text_input_id {
                    body_ids.push(*id);
                }
            }
            MountItem::InputValue { id, text, .. } => {
                input_values.insert(*id, text.clone());
            }
            _ => {}
        }
    }
    let abs_y = |mut id: u32| -> f32 {
        let mut y = 0.0_f32;
        while let Some(b) = layouts.get(&id) {
            y += b.origin.y.0;
            let Some(&p) = parents.get(&id) else { break };
            id = p;
        }
        y
    };
    let mut tag_with_y: Vec<(f32, &str)> = tag_ids
        .iter()
        .map(|id| {
            let y = abs_y(*id);
            let name = input_values.get(id).map(String::as_str).unwrap_or("");
            (y, name)
        })
        .collect();
    tag_with_y.sort_by(|a, b| a.0.total_cmp(&b.0));
    let tag_names: Vec<&str> = tag_with_y.iter().map(|(_, name)| *name).collect();
    assert_eq!(tag_names, vec!["role", "orient", "context", "task", "secret", "notes"]);
    assert!(
        tag_with_y.windows(2).all(|w| w[1].0 > w[0].0),
        "pasted semantic cards should stack top-to-bottom without overlapping, got {tag_with_y:?}"
    );
    assert_eq!(body_ids.len(), 6, "all 6 semantic block bodies should mount");

    // Every mounted card body must have non-zero height and multiline <context> must start taller than 1-line <role>.
    let mut role_h = 0.0_f32;
    let mut context_h = 0.0_f32;
    for id in &body_ids {
        let body = input_values.get(id).map(String::as_str).unwrap_or("");
        let bounds = layouts.get(id).expect("mounted semantic card body should have layout bounds");
        assert!(bounds.size.width.0 > 0.0 && bounds.size.height.0 >= 34.0, "body {body:?} collapsed: {bounds:?}");
        if body == "Senior Rust engineer" {
            role_h = bounds.size.height.0;
        }
        if body.contains("Line 4") {
            context_h = bounds.size.height.0;
        }
    }
    assert!(context_h > role_h, "multiline pasted card ({context_h}) should mount taller than 1-line card ({role_h})");

    // 2. Native Edit -> Paste fallback (EventKind::ChangeText on the trailing text input) also mounts cards.
    let extra_paste = "<extra args=\"v2\">Added via Edit->Paste</extra>";
    core.input_changed(text_input_id, extra_paste, 1);
    assert!(core.component_event(
        text_input_id,
        EventKind::ChangeText,
        &EventPayload::Text { text: extra_paste.into(), count: 1 },
    ));
    let batch3 = core.commit().expect("native paste mount batch");
    let extra_tag_ids: HashSet<u32> = batch3
        .items
        .iter()
        .filter_map(|item| match item {
            MountItem::Input { id, config } if config.placeholder == "tag" => Some(*id),
            _ => None,
        })
        .collect();
    let added_extra = batch3.items.iter().any(|item| {
        matches!(
            item,
            MountItem::InputValue { id, text, .. } if extra_tag_ids.contains(id) && text == "extra"
        )
    });
    assert!(added_extra, "native Edit->Paste fallback should mount <extra> card in composer UI");

    let _ = core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(|_| {
            let live = LIVE.with(|s| s.borrow().clone().expect("live"));
            assert_eq!(
                serialize_composer(&live),
                concat!(
                    "<role>Senior Rust engineer</role>\n",
                    "<orient args=\"src/agent_tab\">Check composer and attachments</orient>\n",
                    "<context>Line 1\nLine 2\nLine 3\nLine 4</context>\n",
                    "<task>Parse semantic blocks on paste</task>\n",
                    "<secret args=\"STRIPE_KEY\">sk_live_test_999</secret>\n",
                    "<notes>Keep tests fast</notes>\n",
                    "<extra args=\"v2\">Added via Edit->Paste</extra>",
                )
            );
            close(TEST_TAB_ID);
            LIVE.with(|s| s.borrow_mut().take());
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }));
}

#[test]
fn stream_batcher_and_event_loop_coalesce_burst_updates() {
    use crate::{collapse::Collapse, settings::Settings, state::AgentTab};
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    const TAB_ID: u64 = 99_424;

    thread_local! {
        static TEST_STATE: RefCell<Option<(Owner, LiveAgent, Shell, Rc<StreamBatcher>, Rc<Cell<usize>>)>> =
            const { RefCell::new(None) };
        static TEST_RX: RefCell<Option<crate::acp::EventReceiver>> = const { RefCell::new(None) };
    }

    let make_todo = |id: &str, status: ToolStatus, content: &str| ToolCallData {
        id: id.into(),
        title: "TodoWrite".into(),
        name: Some("TodoWrite".into()),
        kind: None,
        status,
        output: "Todos have been modified successfully.".into(),
        raw_input: Some(serde_json::json!({
            "todos": [{ "content": content, "status": "in_progress" }]
        })),
        diffs: Vec::new(),
        locations: Vec::new(),
    };
    let make_read = |id: &str| ToolCallData {
        id: id.into(),
        title: "Read Cargo.toml".into(),
        name: Some("read".into()),
        kind: Some("read".into()),
        status: ToolStatus::Completed,
        output: "ok".into(),
        raw_input: None,
        diffs: Vec::new(),
        locations: Vec::new(),
    };

    #[component]
    fn BurstEachHost() -> impl IntoElement {
        let (owner, (shell, live)) = Owner::detached().run(|| {
            create_root(|| {
                let shell = Shell {
                    settings: signal(Settings {
                        directory: "/tmp".into(),
                        home: "/tmp".into(),
                        tabs: Vec::new(),
                        pinned: Vec::new(),
                        groups: Vec::new(),
                        group_ids: Default::default(),
                        bookmarks: Default::default(),
                        commands: Default::default(),
                        extra: Default::default(),
                    }),
                    terms: signal(Vec::new()),
                    docs: signal(Vec::new()),
                    webs: signal(Vec::new()),
                    agents: signal(vec![AgentTab {
                        id: TAB_ID,
                        cwd: "/tmp".into(),
                        program: "omp".into(),
                        args: vec!["acp".into()],
                        label: "omp".into(),
                        command: "omp acp".into(),
                        status: AgentStatus::Running,
                        session_id: None,
                        daemon_session_id: None,
                        model: None,
                        prompt: None,
                    }]),
                    changes: signal(Vec::new()),
                    settings_tab: signal(None),
                    columns: signal(HashMap::new()),
                    statuses: signal(HashMap::new()),
                    pr_refresh: signal(HashMap::new()),
                    file_refresh: signal(HashMap::new()),
                    changes_refresh: signal(HashMap::new()),
                    sidebar_open: signal(true),
                    collapse: signal(Collapse::default()),
                    collapse_tick: signal(0),
                    panes_overlay: signal(false),
                    focus_pending: signal(false),
                    key_terminal: signal(None),
                    run_id: signal(0),
                };
                let live = LiveAgent {
                    owner: Owner::current(),
                    agent_name: signal("Agent".into()),
                    harness: "omp".into(),
                    cwd: "/tmp".into(),
                    client: Rc::new(RefCell::new(None)),
                    generation: Rc::new(Cell::new(1)),
                    entries: signal(Vec::new()),
                    tool_calls: Rc::new(RefCell::new(HashMap::new())),
                    permission: signal(None),
                    permission_queue_len: signal(0),
                    permission_queue: signal(Vec::new()),
                    permission_cursor: signal(0),
                    pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
                    question: signal(None),
                    pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
                    pending_ask_input: Rc::new(RefCell::new(None)),
                    turn_had_ask_tool: Rc::new(Cell::new(false)),
                    turn_had_elicitation: Rc::new(Cell::new(false)),
                    answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
                    pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
                    turn_pr_refreshed: Rc::new(Cell::new(false)),
                    last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
                    error: signal(None),
                    composer_segments: signal(vec![ComposerSegment::new_text_in_current_owner(String::new())]),
                    attachments: signal(Vec::new()),
                    queued_prompts: signal(Vec::new()),
                    prompt_nav: signal(None),
                    supports_steering: signal(false),
                    force_dispatch_on_cancel: Rc::new(Cell::new(false)),
                    local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
                    submit_pulse: signal((0, false)),
                    pending_focus: signal(None),
                    last_focused_target: Rc::new(Cell::new(None)),
                    next_image_num: Rc::new(Cell::new(1)),
                    status: signal(AgentStatus::Running),
                    model: signal(None),
                    models: signal(None),
                    modes: signal(None),
                    config_options: signal(Vec::new()),
                    plan: signal(Vec::new()),
                    activity_status: signal(None),
                    last_turn_usage: Rc::new(RefCell::new(None)),
                    turn_started_at_ms: Rc::new(Cell::new(None)),
                    turn_edited_files: Rc::new(RefCell::new(Vec::new())),
                    path_cache_rev: signal(0),
                    usage: signal(None),
                    applied_default_mode: Rc::new(Cell::new(false)),
                    commands: signal(Vec::new()),
                    follow_tail: Rc::new(Cell::new(true)),
                    scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
                    started_at_ms: 0.0,
                    wave_played: Rc::new(Cell::new(true)),
                    active_todo: signal(None),
                    active_todo_expanded: signal(false),
                    superseded_todos: signal(HashSet::new()),
                    parked_walk: signal(None),
                    paused_walk_badge: signal(None),
                    parked_overlay: signal(None),
                    parked_count: signal(0),
                    pending_queue_clear: Rc::new(RefCell::new(None)),
                    pending_reload: Rc::new(RefCell::new(None)),
                    spawned_mcp_servers: signal(Vec::new()),
                    mcp_drift_dismissed_rev: signal(0),
                    outage: OutageSignals::in_current_owner(),
                    mcp_auth: McpAuthSignals::in_current_owner(),
                };
                (shell, live)
            })
        });

        let batcher = StreamBatcher::new(shell, TAB_ID, live.clone(), 1);
        let each_runs = Rc::new(Cell::new(0_usize));
        let each_runs_view = each_runs.clone();
        let entries_sig = live.entries;
        let active_todo = live.active_todo;
        let superseded_todos = live.superseded_todos;

        SESSIONS.with(|s| s.borrow_mut().insert(TAB_ID, live.clone()));
        TEST_STATE.with(|s| {
            *s.borrow_mut() = Some((owner, live, shell, batcher, each_runs));
        });

        // Mirrors the `each()` regions in `scroll.rs` and `tools.rs`: every unbatched
        // signal write re-runs this `each()`'s `render_effect` immediately and queues a
        // `Patch::Region`.
        view().child(each(
            move || {
                each_runs_view.set(each_runs_view.get() + 1);
                let active = active_todo.get();
                entries_sig.with(|list| {
                    let mut out = Vec::new();
                    for entry in list {
                        out.push(entry.key);
                        if let EntryKind::ToolGroup(group) = &entry.kind {
                            group.tools.with(|tools| {
                                for t in tools {
                                    if !is_todo_hidden_inline(*t, active, superseded_todos) {
                                        out.push(t.key);
                                    }
                                }
                            });
                        }
                    }
                    out
                })
            },
            |k| *k,
            move |k, _| text(move || format!("{}", k.get())),
        ))
    }

    let (tx, rx) = tokio::sync::mpsc::channel(32);
    TEST_RX.with(|slot| *slot.borrow_mut() = Some(rx));

    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    core.mount_root(&nsh_core::element::Root::new::<BurstEachHost>(|| ()));
    let _ = core.commit();

    // 1. `StreamBatcher::flush_all` coalesces a 5-item burst (including TodoWrite #1 -> Read ->
    //    TodoWrite #2 superseding TodoWrite #1 inline) into a single `each()` update.
    let step1 = Rc::new(RefCell::new(None::<(usize, usize, bool, bool)>));
    let step1_out = step1.clone();
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(move |_| {
            TEST_STATE.with(|s| {
                let guard = s.borrow();
                let (_, live, _, batcher, each_runs) = guard.as_ref().expect("state");
                each_runs.set(0);

                batcher.push_user("Run plan".into());
                batcher.push_tool(make_todo("todo_1", ToolStatus::Completed, "Step 1"));
                batcher.push_tool(make_read("read_1"));
                batcher.push_tool(make_todo("todo_2", ToolStatus::Completed, "Step 2"));
                batcher.push_text("All done.".into());
                batcher.flush_all();

                let todo1_key = live.tool_calls.borrow().get("todo_1").expect("todo_1").key;
                let todo2_key = live.tool_calls.borrow().get("todo_2").expect("todo_2").key;
                *step1_out.borrow_mut() = Some((
                    each_runs.get(),
                    live.entries.with_untracked(Vec::len),
                    live.superseded_todos.with_untracked(|set| set.contains(&todo1_key)),
                    live.active_todo.get_untracked().map(|t| t.key) == Some(todo2_key),
                ));
            });
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .unwrap();
    let _ = core.commit();
    let (runs1, entries1, todo1_superseded, todo2_active) =
        step1.borrow_mut().take().expect("step 1 ran");
    assert_eq!(
        runs1, 1,
        "StreamBatcher::flush_all should coalesce a multi-item burst into one each() update"
    );
    assert_eq!(entries1, 3);
    assert!(todo1_superseded);
    assert!(todo2_active);

    // 2. `StreamBatcher::step` coalesces consecutive immediate items (`User` + `Text` + `TurnDone`).
    let step2 = Rc::new(RefCell::new(None::<(Option<u64>, usize, AgentStatus, usize)>));
    let step2_out = step2.clone();
    core.apply(Op::Rust(RustOp {
        call: 2,
        run: RustCall::Op(Box::new(move |_| {
            TEST_STATE.with(|s| {
                let guard = s.borrow();
                let (_, live, shell, batcher, each_runs) = guard.as_ref().expect("state");
                each_runs.set(0);

                batcher.push_user("Next".into());
                batcher.push_text("Reply".into());
                batcher.push_turn_done(Some("end_turn".into()), None);
                let wait = batcher.step(nsh_core::time::unix_ms() + 10_000.0);
                *step2_out.borrow_mut() = Some((
                    wait,
                    each_runs.get(),
                    live.status.get_untracked(),
                    live.entries.with_untracked(Vec::len),
                ));

                // Arm `spawn_event_loop` for step 3.
                each_runs.set(0);
                let rx = TEST_RX.with(|slot| slot.borrow_mut().take().expect("rx"));
                spawn_event_loop(*shell, TAB_ID, live.clone(), 1, rx);
            });
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .unwrap();
    let _ = core.commit();
    let (wait2, runs2, status2, entries2) = step2.borrow_mut().take().expect("step 2 ran");
    assert_eq!(wait2, None);
    assert_eq!(
        runs2, 1,
        "StreamBatcher::step should coalesce consecutive items into one each() update"
    );
    assert_eq!(status2, AgentStatus::Idle);
    assert_eq!(entries2, 5);

    // 3. `spawn_event_loop` coalesces a burst drained via `try_recv()` (add -> keep -> supersede
    //    + `Ready` flush) into a single `each()` update before `drain_views()`.
    tx.try_send(AcpEvent::ToolCall(make_todo("todo_3", ToolStatus::Completed, "Step 3"))).unwrap();
    tx.try_send(AcpEvent::ToolCall(make_read("read_2"))).unwrap();
    tx.try_send(AcpEvent::ToolCall(make_todo("todo_4", ToolStatus::Completed, "Step 4"))).unwrap();
    tx.try_send(AcpEvent::Ready {
        agent_name: Some("Agent".into()),
        session_id: "sess_1".into(),
        model: None,
        models: None,
        modes: None,
    })
    .unwrap();
    drop(tx);
    core.run_component_tasks();
    let _ = core.commit();

    let step3 = Rc::new(RefCell::new(None::<(usize, bool, bool)>));
    let step3_out = step3.clone();
    core.apply(Op::Rust(RustOp {
        call: 3,
        run: RustCall::Op(Box::new(move |_| {
            TEST_STATE.with(|s| {
                let (owner, live, _, _, each_runs) = s.borrow_mut().take().expect("state");
                let todo3_key = live.tool_calls.borrow().get("todo_3").expect("todo_3").key;
                let todo4_key = live.tool_calls.borrow().get("todo_4").expect("todo_4").key;
                *step3_out.borrow_mut() = Some((
                    each_runs.get(),
                    live.superseded_todos.with_untracked(|set| set.contains(&todo3_key)),
                    live.active_todo.get_untracked().map(|t| t.key) == Some(todo4_key),
                ));
                close(TAB_ID);
                owner.dispose();
            });
            Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .unwrap();
    let (runs3, todo3_superseded, todo4_active) =
        step3.borrow_mut().take().expect("step 3 ran");
    assert_eq!(
        runs3, 1,
        "spawn_event_loop should coalesce a drained try_recv() burst into one each() update"
    );
    assert!(todo3_superseded);
    assert!(todo4_active);
}

#[test]
fn attach_note_inserts_into_focused_semantic_block_body_and_skips_secret_blocks() {
    use nsh_core::{
        ApproxTextEngine, Core, Op,
        element::{RustCall, RustOp, ToJs},
    };
    let mut core = Core::new(ApproxTextEngine, Size::new(px(800.0), px(600.0)));
    let done = Rc::new(Cell::new(false));
    let done_inner = done.clone();
    core.apply(Op::Rust(RustOp {
        call: 1,
        run: RustCall::Op(Box::new(move |_| {
    let (owner, (entries, composer_segments, attachments, pending_focus)) = Owner::detached().run(|| {
        create_root(|| {
            let kit = ComposerSegment::new_block(Owner::current(), "kit", "pull", String::new());
            let trailing = ComposerSegment::new_text_in_current_owner(String::new());
            (
                signal(Vec::new()),
                signal(vec![kit, trailing]),
                signal(Vec::new()),
                signal(None),
            )
        })
    });
    let live = LiveAgent {
        owner,
        agent_name: owner.run(|| signal("Agent".into())),
        harness: "omp".into(),
        cwd: "/tmp/demo".into(),
        client: Rc::new(RefCell::new(None)),
        generation: Rc::new(Cell::new(1)),
        entries,
        tool_calls: Rc::new(RefCell::new(HashMap::new())),
        permission: owner.run(|| signal(None)),
        permission_queue_len: owner.run(|| signal(0)),
        permission_queue: owner.run(|| signal(Vec::new())),
        permission_cursor: owner.run(|| signal(0)),
        pending_permissions: Rc::new(RefCell::new(VecDeque::new())),
        question: owner.run(|| signal(None)),
        pending_elicitations: Rc::new(RefCell::new(VecDeque::new())),
        pending_ask_input: Rc::new(RefCell::new(None)),
        turn_had_ask_tool: Rc::new(Cell::new(false)),
        turn_had_elicitation: Rc::new(Cell::new(false)),
        answered_ask_tools: Rc::new(RefCell::new(HashSet::new())),
        pr_refreshed_tools: Rc::new(RefCell::new(HashSet::new())),
        turn_pr_refreshed: Rc::new(Cell::new(false)),
        last_question_dismiss_ms: Rc::new(Cell::new(0.0)),
        error: owner.run(|| signal(None)),
        composer_segments,
        attachments,
        queued_prompts: owner.run(|| signal(Vec::new())),
        prompt_nav: owner.run(|| signal(None)),
        supports_steering: owner.run(|| signal(false)),
        force_dispatch_on_cancel: Rc::new(Cell::new(false)),
        local_steering_in_flight: Rc::new(RefCell::new(VecDeque::new())),
        submit_pulse: owner.run(|| signal((0, false))),
        pending_focus,
        last_focused_target: Rc::new(Cell::new(None)),
        next_image_num: Rc::new(Cell::new(1)),
        status: owner.run(|| signal(AgentStatus::Idle)),
        model: owner.run(|| signal(None)),
        models: owner.run(|| signal(None)),
        modes: owner.run(|| signal(None)),
        config_options: owner.run(|| signal(Vec::new())),
        plan: owner.run(|| signal(Vec::new())),
        activity_status: owner.run(|| signal(None)),
        last_turn_usage: Rc::new(RefCell::new(None)),
        turn_started_at_ms: Rc::new(Cell::new(None)),
        turn_edited_files: Rc::new(RefCell::new(Vec::new())),
        path_cache_rev: owner.run(|| signal(0)),
        usage: owner.run(|| signal(None)),
        applied_default_mode: Rc::new(Cell::new(false)),
        commands: owner.run(|| signal(Vec::new())),
        follow_tail: Rc::new(Cell::new(true)),
        scroll_memory: Rc::new(RefCell::new(ScrollMemory::default())),
        started_at_ms: 0.0,
        wave_played: Rc::new(Cell::new(true)),
        active_todo: owner.run(|| signal(None)),
        active_todo_expanded: owner.run(|| signal(false)),
        superseded_todos: owner.run(|| signal(HashSet::new())),
        parked_walk: owner.run(|| signal(None)),
        paused_walk_badge: owner.run(|| signal(None)),
        parked_overlay: owner.run(|| signal(None)),
        parked_count: owner.run(|| signal(0)),
        pending_queue_clear: Rc::new(RefCell::new(None)),
        pending_reload: Rc::new(RefCell::new(None)),
        spawned_mcp_servers: owner.run(|| signal(Vec::new())),
        mcp_drift_dismissed_rev: owner.run(|| signal(0)),
        outage: OutageSignals::new(owner),
        mcp_auth: McpAuthSignals::new(owner),
    };

    let (kit_id, trailing_id) = live
        .composer_segments
        .with_untracked(|segs| (segs[0].id, segs[1].id));

    // 1. Focused in the semantic block's args (or body) -> inserts into the block body, not trailing text.
    live.last_focused_target
        .set(Some(FocusTarget { seg_id: kit_id, slot: SegmentSlot::BlockArgs }));
    attach_note_to_live(&live, "auth-refactor", "## Goal\nMigrate auth");

    let parts = composer_snapshot(&live);
    assert_eq!(
        parts,
        vec![
            ComposerPart::Block {
                tag: "kit".into(),
                args: "pull".into(),
                content: "[Note: auth-refactor] ".into(),
            },
            ComposerPart::Text(String::new()),
        ]
    );
    assert!(matches!(
        live.pending_focus.get_untracked(),
        Some((_, FocusTarget { seg_id, slot: SegmentSlot::BlockBody }, None)) if seg_id == kit_id
    ));

    // Wire prompt carries both the block reference and the `<rivet-note>` payload.
    let serialized = serialize_composer_parts(&parts);
    let atts = live.attachments.get_untracked();
    let wire = build_prompt_blocks(&serialized, &atts);
    assert!(matches!(
        &wire[..],
        [PromptBlock::Text(t)]
            if t.contains("<kit args=\"pull\">")
                && t.contains("[Note: auth-refactor]")
                && t.contains("<rivet-note name=\"auth-refactor\">\n## Goal\nMigrate auth\n</rivet-note>")
    ));

    // 2. Focused in a `<secret>` block -> falls back to trailing text instead of the secret body.
    let secret = ComposerSegment::new_block(owner, "secret", "API_KEY", String::new());
    let secret_id = secret.id;
    live.composer_segments.update(|segs| segs.insert(1, secret));
    live.last_focused_target
        .set(Some(FocusTarget { seg_id: secret_id, slot: SegmentSlot::BlockBody }));
    attach_note_to_live(&live, "fallback-note", "Fallback body");

    let parts2 = composer_snapshot(&live);
    assert_eq!(
        parts2,
        vec![
            ComposerPart::Block {
                tag: "kit".into(),
                args: "pull".into(),
                content: "[Note: auth-refactor] ".into(),
            },
            ComposerPart::Block {
                tag: "secret".into(),
                args: "API_KEY".into(),
                content: String::new(),
            },
            ComposerPart::Text("[Note: fallback-note] ".into()),
        ]
    );
    assert!(matches!(
        live.pending_focus.get_untracked(),
        Some((_, FocusTarget { seg_id, slot: SegmentSlot::Text }, None)) if seg_id == trailing_id
    ));

    owner.dispose();
    done_inner.set(true);
    Ok(Box::new(()) as Box<dyn ToJs>)
        })),
    }))
    .expect("rust op executes cleanly");
    assert!(done.get(), "closure panicked inside reactive runtime");
}
