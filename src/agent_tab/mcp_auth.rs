use super::*;

/// Reactive per-session state for MCP authentication failures detected from
/// any harness's transcript, errors, or tool output.
#[derive(Clone, Copy)]
pub(super) struct McpAuthSignals {
    /// Active MCP auth failures detected in this session (deduped by lowercase server name).
    pub(super) pending: Signal<Vec<DetectedMcpAuth>>,
    /// Lowercase server keys explicitly dismissed by the user in this session.
    pub(super) dismissed: Signal<HashSet<String>>,
    /// Lowercase server keys currently running an in-session reauth command.
    pub(super) in_flight: Signal<HashSet<String>>,
    /// Lowercase server keys where an interactive harness terminal or external auth URL was opened.
    pub(super) awaiting_reload: Signal<HashSet<String>>,
}

impl McpAuthSignals {
    pub(super) fn new(owner: Owner) -> Self {
        owner.run(|| Self {
            pending: signal(Vec::new()),
            dismissed: signal(HashSet::new()),
            in_flight: signal(HashSet::new()),
            awaiting_reload: signal(HashSet::new()),
        })
    }

    #[cfg(test)]
    pub(super) fn in_current_owner() -> Self {
        Self {
            pending: signal(Vec::new()),
            dismissed: signal(HashSet::new()),
            in_flight: signal(HashSet::new()),
            awaiting_reload: signal(HashSet::new()),
        }
    }

    pub(super) fn clear(&self) {
        self.pending.set(Vec::new());
        self.dismissed.set(HashSet::new());
        self.in_flight.set(HashSet::new());
        self.awaiting_reload.set(HashSet::new());
    }
}

/// An MCP server authentication issue dynamically extracted from a harness
/// message, error, or failed tool result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DetectedMcpAuth {
    pub(super) server_name: String,
    pub(super) key: String,
    pub(super) reason: String,
    /// Slash command advertised in the harness message (e.g. `/mcp reauth benefits_internal`).
    pub(super) suggested_command: Option<String>,
    /// `resource_metadata` URL from `WWW-Authenticate: Bearer resource_metadata="..."`.
    pub(super) resource_metadata_url: Option<String>,
    /// Direct authorization/login URL included in the message (never `.well-known` metadata).
    pub(super) auth_url: Option<String>,
}

/// Harness-agnostic recovery action resolved dynamically from Rivet's config,
/// the harness's advertised commands, and the session's binary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum McpAuthRecovery {
    /// Server is configured in Rivet's `mcp.json` with native OAuth or `mcp-remote`.
    RivetOAuth(crate::mcp::config::ConfiguredMcpServer),
    /// Harness supports an in-session slash command (from the notice or `available_commands_update`).
    InSessionCommand { command: String },
    /// Notice provided a direct browser login URL.
    OpenUrl { url: String },
    /// Local CLI harness without an in-session ACP auth command: launch the
    /// harness interactively in a Rivet terminal so the user can authenticate.
    OpenHarnessTerminal { program_label: String, command: String },
}

/// Fast ASCII case-insensitive substring check without allocating.
pub(super) fn contains_ascii_ci(haystack: &str, needle: &str) -> bool {
    let n = needle.len();
    if n == 0 {
        return true;
    }
    let h = haystack.as_bytes();
    let nb = needle.as_bytes();
    if h.len() < n {
        return false;
    }
    h.windows(n).any(|w| w.eq_ignore_ascii_case(nb))
}

/// Cheap pre-filter before running the full parser on streamed assistant text.
pub(super) fn might_contain_mcp_auth_notice(text: &str) -> bool {
    contains_ascii_ci(text, "mcp")
        || (contains_ascii_ci(text, "www-authenticate") && contains_ascii_ci(text, "resource_metadata"))
}

/// Parses one or more MCP auth failures from arbitrary harness output.
pub(super) fn detect_mcp_auth_issues(text: &str) -> Vec<DetectedMcpAuth> {
    if !might_contain_mcp_auth_notice(text) {
        return Vec::new();
    }
    let mut out: Vec<DetectedMcpAuth> = Vec::new();
    for segment in split_mcp_segments(text) {
        if let Some(issue) = detect_single_mcp_auth_issue(segment) {
            merge_detected(&mut out, issue);
        }
    }
    out
}

fn split_mcp_segments(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let needle = b"mcp server";
    let mut starts = Vec::new();
    let mut i = 0;
    while i + needle.len() <= bytes.len() {
        if bytes[i..i + needle.len()].eq_ignore_ascii_case(needle) {
            let boundary_before = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if boundary_before {
                starts.push(i);
                i += needle.len();
                continue;
            }
        }
        i += 1;
    }
    if starts.len() < 2 {
        return vec![text];
    }
    let mut segs = Vec::with_capacity(starts.len());
    for (idx, &start) in starts.iter().enumerate() {
        let end = starts.get(idx + 1).copied().unwrap_or(text.len());
        segs.push(&text[start..end]);
    }
    segs
}

fn detect_single_mcp_auth_issue(text: &str) -> Option<DetectedMcpAuth> {
    let lower = text.to_ascii_lowercase();

    let has_mcp_context = lower.contains("mcp server")
        || lower.contains("mcp-server")
        || lower.contains("mcp_server")
        || lower.contains("mcp_oauth")
        || lower.contains("/mcp ")
        || lower.contains("(/mcp)")
        || (lower.contains("www-authenticate") && lower.contains("resource_metadata"))
        || (lower.contains("mcp") && (lower.contains("reauth") || lower.contains("reauthorize")));
    if !has_mcp_context {
        return None;
    }

    let has_auth_signal = lower.contains("401")
        || lower.contains("invalid_token")
        || lower.contains("unauthorized")
        || lower.contains("reauthoriz")
        || lower.contains("reauth")
        || lower.contains("requires authentication")
        || lower.contains("authentication failed")
        || lower.contains("authentication expired")
        || lower.contains("not authenticated")
        || lower.contains("needs auth")
        || lower.contains("token expired")
        || lower.contains("www-authenticate");
    if !has_auth_signal {
        return None;
    }

    // Require an explicit failure/action-needed cue so success confirmations like
    // "Reauthorized benefits_internal successfully" never re-trigger the banner.
    let has_failure_cue = lower.contains("401")
        || lower.contains("failed")
        || lower.contains("error")
        || lower.contains("expired")
        || lower.contains("unavailable")
        || lower.contains("requires authentication")
        || lower.contains("unauthorized")
        || lower.contains("invalid_token")
        || lower.contains("not authenticated")
        || lower.contains("needs auth")
        || lower.contains("until it is reauthorized");
    if !has_failure_cue {
        return None;
    }

    let suggested_command = extract_suggested_slash_command(text);
    let resource_metadata_url = extract_resource_metadata_url(text);
    let auth_url = extract_direct_auth_url(text, resource_metadata_url.as_deref());
    let server_name = extract_server_name(text, suggested_command.as_deref()).unwrap_or_else(|| "MCP".to_owned());
    let key = server_name.to_ascii_lowercase();
    let reason = build_short_reason(&lower);

    Some(DetectedMcpAuth {
        server_name,
        key,
        reason,
        suggested_command,
        resource_metadata_url,
        auth_url,
    })
}

fn build_short_reason(lower: &str) -> String {
    if lower.contains("401") && lower.contains("invalid_token") {
        "HTTP 401 · invalid_token".into()
    } else if lower.contains("401") {
        "HTTP 401 · unauthorized".into()
    } else if lower.contains("expired") {
        "Authentication expired".into()
    } else if lower.contains("invalid_token") {
        "Invalid token".into()
    } else {
        "Authentication required".into()
    }
}

fn is_server_name_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.' | ':')
}

fn extract_quoted_name(s: &str) -> Option<String> {
    let trimmed = s.trim_start();
    let quote = trimmed.chars().next().filter(|c| matches!(c, '"' | '\'' | '`'))?;
    let rest = &trimmed[quote.len_utf8()..];
    let end = rest.find(quote)?;
    let candidate = rest[..end].trim();
    if !candidate.is_empty() && candidate.len() <= 80 && candidate.chars().all(is_server_name_char) {
        Some(candidate.to_owned())
    } else {
        None
    }
}

fn extract_server_name(text: &str, suggested_command: Option<&str>) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    for marker in ["mcp server ", "mcp-server ", "mcp_server ", "server "] {
        let mut search_from = 0;
        while let Some(rel) = lower[search_from..].find(marker) {
            let after = search_from + rel + marker.len();
            if let Some(name) = extract_quoted_name(&text[after..]) {
                return Some(name);
            }
            search_from = after;
        }
    }
    if let Some(cmd) = suggested_command {
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        if parts.len() >= 3 {
            let candidate = parts[2];
            if !candidate.is_empty() && candidate.chars().all(is_server_name_char) {
                return Some(candidate.to_owned());
            }
        }
    }
    None
}

/// Extracts an explicit MCP auth slash command (e.g. `/mcp reauth benefits_internal`)
/// without matching URL paths like `https://example.com/mcp`.
fn extract_suggested_slash_command(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'/' {
            let valid_before = i == 0
                || matches!(
                    bytes[i - 1],
                    b' ' | b'\t' | b'\n' | b'\r' | b'(' | b'[' | b'`' | b'"' | b'\'' | b':'
                );
            if valid_before {
                let tail = &text[i..];
                if let Some(cmd) = parse_slash_command_at(tail, &text[..i]) {
                    return Some(cmd);
                }
            }
        }
        i += 1;
    }
    None
}

fn parse_slash_command_at(tail: &str, before: &str) -> Option<String> {
    let end = tail
        .find(|c: char| matches!(c, ')' | ']' | '`' | '"' | '\'' | '\n' | '\r' | ',' | ';'))
        .unwrap_or(tail.len());
    let slice = tail[..end].trim().trim_end_matches('.');
    let mut parts = slice.split_whitespace();
    let cmd = parts.next()?;
    if !cmd.starts_with('/') || cmd.len() < 2 {
        return None;
    }
    let cmd_name = &cmd[1..];
    if !cmd_name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ':')) {
        return None;
    }
    let cmd_lower = cmd_name.to_ascii_lowercase();
    let is_mcp_cmd = cmd_lower == "mcp" || cmd_lower.contains("mcp");

    let verb = parts.next();
    let target = parts.next();

    let is_auth_verb = verb.is_some_and(|v| {
        matches!(
            v.to_ascii_lowercase().as_str(),
            "reauth" | "auth" | "authenticate" | "login" | "oauth" | "reconnect"
        )
    });

    if is_mcp_cmd && is_auth_verb {
        let v = verb.unwrap();
        if let Some(t) = target.filter(|t| !t.is_empty() && t.chars().all(is_server_name_char)) {
            return Some(format!("{cmd} {v} {t}"));
        }
        return Some(format!("{cmd} {v}"));
    }

    // Bare `/mcp` only when clearly presented as a command cue (e.g. `(/mcp)`, `` `/mcp` ``, `run /mcp`).
    if is_mcp_cmd && verb.is_none() {
        let before_trim = before.trim_end();
        let cued = before.ends_with('(')
            || before.ends_with('`')
            || before_trim.to_ascii_lowercase().ends_with("run")
            || before_trim.to_ascii_lowercase().ends_with("use")
            || before_trim.to_ascii_lowercase().ends_with("type");
        if cued {
            return Some(cmd.to_owned());
        }
    }

    None
}

fn extract_resource_metadata_url(text: &str) -> Option<String> {
    let lower = text.to_ascii_lowercase();
    let pos = lower.find("resource_metadata=")?;
    let rest = text[pos + "resource_metadata=".len()..].trim_start();
    let rest = rest.strip_prefix('"').or_else(|| rest.strip_prefix('\'')).unwrap_or(rest);
    let url = take_http_url(rest)?;
    Some(url.to_owned())
}

fn extract_direct_auth_url(text: &str, resource_metadata_url: Option<&str>) -> Option<String> {
    let mut search = 0;
    while search < text.len() {
        let rest = &text[search..];
        let next = rest
            .find("https://")
            .into_iter()
            .chain(rest.find("http://"))
            .min();
        let Some(rel) = next else {
            break;
        };
        let start = search + rel;
        if let Some(url) = take_http_url(&text[start..]) {
            let lower_url = url.to_ascii_lowercase();
            let is_metadata = resource_metadata_url == Some(url) || lower_url.contains("/.well-known/");
            let looks_like_auth = lower_url.contains("/authorize")
                || lower_url.contains("/oauth")
                || lower_url.contains("/login")
                || lower_url.contains("/signin")
                || lower_url.contains("/device")
                || lower_url.contains("/auth");
            if !is_metadata && looks_like_auth {
                return Some(url.to_owned());
            }
            search = start + url.len();
        } else {
            search = start + 7;
        }
    }
    None
}

fn take_http_url(s: &str) -> Option<&str> {
    if !(s.starts_with("https://") || s.starts_with("http://")) {
        return None;
    }
    let end = s
        .find(|c: char| c.is_whitespace() || matches!(c, '"' | '\'' | '`' | ')' | ']' | '>' | ','))
        .unwrap_or(s.len());
    let url = s[..end].trim_end_matches('.');
    if url.len() > "http://".len() { Some(url) } else { None }
}

fn url_origin(url: &str) -> Option<&str> {
    let scheme_end = url.find("://")?;
    let after = &url[scheme_end + 3..];
    let host_end = after.find(['/', '?', '#']).unwrap_or(after.len());
    if host_end == 0 {
        return None;
    }
    Some(&url[..scheme_end + 3 + host_end])
}

/// Resolves the best recovery action for a detected MCP auth failure using only
/// dynamic runtime inputs (Rivet's `mcp.json`, the harness's advertised ACP
/// slash commands, the notice itself, and the active harness binary).
pub(super) fn resolve_mcp_auth_recovery(
    detected: &DetectedMcpAuth,
    configured: &[crate::mcp::config::ConfiguredMcpServer],
    auth_dir: &Path,
    available_commands: &[SlashCommand],
    harness_program: &str,
    is_remote: bool,
) -> Option<McpAuthRecovery> {
    // 1. Prefer Rivet's native OAuth / legacy `mcp-remote` flow if this server is managed by Rivet.
    let meta_origin = detected.resource_metadata_url.as_deref().and_then(url_origin);
    let matched_entry = configured.iter().find(|entry| {
        if entry.name.eq_ignore_ascii_case(&detected.server_name) {
            return true;
        }
        if let Some(origin) = meta_origin {
            let entry_url = match &entry.config {
                crate::acp::McpServerConfig::Http { url, .. }
                | crate::acp::McpServerConfig::Sse { url, .. } => Some(url.as_str()),
                crate::acp::McpServerConfig::Stdio { .. } => None,
            };
            if entry_url.and_then(url_origin).is_some_and(|o| o.eq_ignore_ascii_case(origin)) {
                return true;
            }
        }
        false
    });
    if let Some(entry) = matched_entry {
        if crate::mcp::oauth::status_for_in(auth_dir, entry) != crate::mcp::oauth::McpAuthStatus::NotRequired {
            return Some(McpAuthRecovery::RivetOAuth(entry.clone()));
        }
    }

    // 2. Use an in-session slash command advertised by the notice itself or via ACP `available_commands_update`.
    if let Some(cmd) = &detected.suggested_command {
        return Some(McpAuthRecovery::InSessionCommand { command: cmd.clone() });
    }
    if let Some(cmd) = available_commands.iter().find(|c| {
        let name = c.name.to_ascii_lowercase();
        let meta = format!("{} {}", c.description, c.hint.as_deref().unwrap_or("")).to_ascii_lowercase();
        (name == "mcp" || name.contains("mcp"))
            && (meta.contains("reauth") || meta.contains("auth") || meta.contains("login"))
    }) {
        let meta = format!("{} {}", cmd.description, cmd.hint.as_deref().unwrap_or("")).to_ascii_lowercase();
        let verb = if meta.contains("reauth") { "reauth" } else { "auth" };
        let command = if detected.server_name.eq_ignore_ascii_case("mcp") {
            format!("/{} {verb}", cmd.name)
        } else {
            format!("/{} {verb} {}", cmd.name, detected.server_name)
        };
        return Some(McpAuthRecovery::InSessionCommand { command });
    }

    // 3. Direct browser auth URL if the notice gave one.
    if let Some(url) = &detected.auth_url {
        return Some(McpAuthRecovery::OpenUrl { url: url.clone() });
    }

    // 4. Generic local fallback: open the active harness binary interactively in a Rivet terminal.
    if !is_remote {
        let prog = harness_program.trim();
        if !prog.is_empty() {
            let program_label = Path::new(prog)
                .file_name()
                .and_then(|s| s.to_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(prog)
                .to_owned();
            return Some(McpAuthRecovery::OpenHarnessTerminal {
                program_label,
                command: git::shell_quote(prog),
            });
        }
    }

    None
}

fn merge_detected(list: &mut Vec<DetectedMcpAuth>, incoming: DetectedMcpAuth) {
    if let Some(existing) = list.iter_mut().find(|e| e.key == incoming.key) {
        if incoming.suggested_command.is_some() {
            existing.suggested_command = incoming.suggested_command;
        }
        if incoming.resource_metadata_url.is_some() {
            existing.resource_metadata_url = incoming.resource_metadata_url;
        }
        if incoming.auth_url.is_some() {
            existing.auth_url = incoming.auth_url;
        }
        if !incoming.reason.is_empty() {
            existing.reason = incoming.reason;
        }
    } else {
        list.push(incoming);
    }
}

/// Scans `text` for MCP auth failures and updates `live.mcp_auth.pending`.
pub(super) fn record_mcp_auth_from_text(live: &LiveAgent, text: &str) {
    let detected = detect_mcp_auth_issues(text);
    if detected.is_empty() {
        return;
    }
    live.mcp_auth.pending.update(|list| {
        for item in detected {
            merge_detected(list, item);
        }
    });
}

/// Called after a clean turn completes (`TurnDone { error: None, .. }`): clears
/// any in-flight in-session reauth entries unless the just-finished assistant
/// message re-reported an auth failure for that same server.
pub(super) fn settle_in_flight_mcp_auth(live: &LiveAgent, latest_assistant_text: Option<&str>) {
    let in_flight: HashSet<String> = live.mcp_auth.in_flight.with_untracked(|s| s.clone());
    if in_flight.is_empty() {
        return;
    }
    let still_failing: HashSet<String> = latest_assistant_text
        .map(|t| detect_mcp_auth_issues(t).into_iter().map(|d| d.key).collect())
        .unwrap_or_default();

    let resolved: HashSet<String> = in_flight
        .into_iter()
        .filter(|k| !still_failing.contains(k))
        .collect();

    live.mcp_auth.in_flight.set(HashSet::new());
    if !resolved.is_empty() {
        live.mcp_auth.pending.update(|list| {
            list.retain(|item| !resolved.contains(&item.key));
        });
        live.mcp_auth.awaiting_reload.update(|s| {
            for k in &resolved {
                s.remove(k);
            }
        });
    }
}

pub(super) fn trigger_mcp_auth_recovery(
    shell: Shell,
    id: u64,
    live: &LiveAgent,
    server_key: &str,
    recovery: McpAuthRecovery,
) {
    match recovery {
        McpAuthRecovery::RivetOAuth(entry) => {
            crate::mcp::oauth::mark_expired_in(&crate::mcp::oauth::auth_dir(), &entry);
            crate::mcp::oauth::start_auth(entry);
        }
        McpAuthRecovery::InSessionCommand { command } => {
            live.mcp_auth.in_flight.update(|s| {
                s.insert(server_key.to_owned());
            });
            let res = match live.status.get_untracked() {
                AgentStatus::Idle => send_prompt_with_attachments(shell, id, &command, Vec::new()),
                AgentStatus::Starting | AgentStatus::Running | AgentStatus::Permission => {
                    enqueue_prompt(live, command, Vec::new());
                    Ok(())
                }
                AgentStatus::Exited => Err("Agent session has exited".into()),
            };
            if let Err(err) = res {
                live.mcp_auth.in_flight.update(|s| {
                    s.remove(server_key);
                });
                live.error.set(Some(err));
            }
        }
        McpAuthRecovery::OpenUrl { url } => {
            if let Err(err) = crate::mcp::oauth::open_browser(&url) {
                live.error.set(Some(err));
            } else {
                live.mcp_auth.awaiting_reload.update(|s| {
                    s.insert(server_key.to_owned());
                });
            }
        }
        McpAuthRecovery::OpenHarnessTerminal { command, .. } => {
            if let Err(err) = shell.run_in_terminal(live.cwd.clone(), &command) {
                live.error.set(Some(err));
            } else {
                live.mcp_auth.awaiting_reload.update(|s| {
                    s.insert(server_key.to_owned());
                });
            }
        }
    }
}

/// Dismissible banner shown above the composer when any MCP server reports an
/// authentication failure in this ACP session.
pub(super) fn mcp_auth_banner(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let is_remote = crate::acpd::is_remote_workspace_key(&live.cwd);
    let pending_sig = live.mcp_auth.pending;
    let dismissed_sig = live.mcp_auth.dismissed;
    let in_flight_sig = live.mcp_auth.in_flight;
    let awaiting_reload_sig = live.mcp_auth.awaiting_reload;
    let commands_sig = live.commands;
    let status_sig = live.status;

    dynamic(move || {
        if status_sig.get() == AgentStatus::Exited {
            return None;
        }
        let _rev = crate::mcp::config::tracked_rev();
        let pending = pending_sig.get();
        if pending.is_empty() {
            return None;
        }
        let dismissed = dismissed_sig.get();
        let in_flight = in_flight_sig.get();
        let awaiting_reload = awaiting_reload_sig.get();
        let commands = commands_sig.get();
        let configured = if is_remote {
            Vec::new()
        } else {
            crate::mcp::config::load()
        };
        let auth_dir = crate::mcp::oauth::auth_dir();
        let harness_program = shell
            .agent(id)
            .map(|a| a.program)
            .filter(|p| !p.trim().is_empty())
            .unwrap_or_else(|| live.harness.clone());

        let mut rows: Vec<AnyElement> = Vec::new();
        for item in pending {
            if dismissed.contains(&item.key) {
                continue;
            }
            let recovery = resolve_mcp_auth_recovery(
                &item,
                &configured,
                &auth_dir,
                &commands,
                &harness_program,
                is_remote,
            );
            // If this is a Rivet-managed OAuth server and it just finished authenticating,
            // hide this banner (the MCP drift banner takes over if a reload is needed).
            if let Some(McpAuthRecovery::RivetOAuth(entry)) = &recovery {
                if crate::mcp::oauth::status_for_in(&auth_dir, entry)
                    == crate::mcp::oauth::McpAuthStatus::Authenticated
                {
                    continue;
                }
            }

            let is_running = in_flight.contains(&item.key)
                || matches!(
                    &recovery,
                    Some(McpAuthRecovery::RivetOAuth(entry))
                        if crate::mcp::oauth::status_for_in(&auth_dir, entry)
                            == crate::mcp::oauth::McpAuthStatus::Authenticating
                );
            let needs_reload = awaiting_reload.contains(&item.key);

            let headline = format!("MCP \"{}\" requires authentication", item.server_name);
            let subline = match &recovery {
                Some(McpAuthRecovery::InSessionCommand { command }) if !needs_reload => {
                    format!("{} · {}", item.reason, command)
                }
                _ => item.reason.clone(),
            };

            let key_dismiss = item.key.clone();
            let mut actions = view().flex_row().items_center().gap(px(6.0)).flex_shrink_0();

            if is_running {
                actions = actions.child(
                    view()
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(6.0))
                        .bg(rgba(0xffffff0f))
                        .child(
                            text("Authenticating…")
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(muted()),
                        ),
                );
            } else if needs_reload {
                let live_reload = live.clone();
                actions = actions.child(
                    view()
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(6.0))
                        .bg(rgba(0xffffff14))
                        .hover(|s| s.bg(rgba(0xffffff24)))
                        .cursor_pointer()
                        .on_press(move || reload_session(shell, id, &live_reload, None))
                        .child(
                            text("Reload")
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(FG)),
                        ),
                );
            } else if let Some(rec) = recovery {
                let btn_label = match &rec {
                    McpAuthRecovery::RivetOAuth(_) => "Authenticate".to_owned(),
                    McpAuthRecovery::InSessionCommand { .. } => "Reauthorize".to_owned(),
                    McpAuthRecovery::OpenUrl { .. } => "Open Auth".to_owned(),
                    McpAuthRecovery::OpenHarnessTerminal { program_label, .. } => {
                        format!("Auth in {program_label}")
                    }
                };
                let live_act = live.clone();
                let key_act = item.key.clone();
                actions = actions.child(
                    view()
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(6.0))
                        .bg(rgba(0xffffff14))
                        .hover(|s| s.bg(rgba(0xffffff24)))
                        .cursor_pointer()
                        .on_press(move || {
                            trigger_mcp_auth_recovery(shell, id, &live_act, &key_act, rec.clone());
                        })
                        .child(
                            text(btn_label)
                                .text_size(px(10.5))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(rgb(FG)),
                        ),
                );
            }

            actions = actions.child(
                text("×")
                    .px_1()
                    .text_size(px(12.0))
                    .text_color(faint())
                    .hover(|s| s.text_color(rgb(FG)))
                    .cursor_pointer()
                    .on_press(move || {
                        dismissed_sig.update(|s| {
                            s.insert(key_dismiss.clone());
                        });
                    }),
            );

            rows.push(
                view()
                    .w_full()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .px(px(12.0))
                    .py(px(7.0))
                    .rounded(px(RADIUS))
                    .bg(rgba(0x00000059))
                    .border_1()
                    .border_color(rgba(0xffffff14))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap(px(7.0))
                            .flex_1()
                            .min_w(px(0.0))
                            .child(view().w(px(6.0)).h(px(6.0)).rounded_full().bg(warning()).flex_shrink_0())
                            .child(
                                view()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .gap(px(1.0))
                                    .child(
                                        text(headline)
                                            .min_w(px(0.0))
                                            .number_of_lines(1)
                                            .text_size(px(11.5))
                                            .font_weight(FontWeight::MEDIUM)
                                            .text_color(rgb(FG)),
                                    )
                                    .child(
                                        text(subline)
                                            .min_w(px(0.0))
                                            .number_of_lines(1)
                                            .text_size(px(10.5))
                                            .text_color(muted()),
                                    ),
                            ),
                    )
                    .child(actions)
                    .into_element(),
            );
        }

        if rows.is_empty() {
            return None;
        }
        let mut stack = view().w_full().gap(px(6.0));
        for row in rows {
            stack = stack.child(row);
        }
        Some(stack)
    })
}

/// Subcommands supported via `@rivet/mcp <request>` directly from ACP chat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum McpChatCommand {
    /// Natural-language MCP request routed to the active agent using Rivet's
    /// built-in `installMcpServer` / `listMcpServers` / `removeMcpServer` /
    /// `authenticateMcpServer` tools (e.g. `@rivet/mcp add the x mcp`).
    AskAgent { request: String },
    Add {
        name: String,
        target: String,
        options: crate::mcp::config::AddMcpServerOptions,
    },
    Remove { name: String },
    SetEnabled { name: String, enabled: bool },
    Auth { name: String },
    SignOut { name: String },
    Reconnect { name: String },
}

pub(super) fn infer_mcp_name_from_url(url: &str) -> Option<String> {
    let scheme_end = url.find("://")?;
    let after = &url[scheme_end + 3..];
    let host_port = after.split(['/', '?', '#']).next()?;
    let host = host_port.split(':').next()?.trim();
    if host.is_empty() {
        return None;
    }
    let labels: Vec<&str> = host.split('.').filter(|s| !s.is_empty()).collect();
    let picked = if labels.len() >= 3 && labels[0].eq_ignore_ascii_case("mcp") {
        labels[1]
    } else if !labels.is_empty() {
        labels[0]
    } else {
        return None;
    };
    let cleaned: String = picked
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '_' | '-') { c } else { '-' })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn is_direct_stdio_executable(token: &str) -> bool {
    token.starts_with('/')
        || token.starts_with("./")
        || token.starts_with("~/")
        || matches!(
            token.to_ascii_lowercase().as_str(),
            "npx"
                | "bunx"
                | "uvx"
                | "pnpm"
                | "yarn"
                | "npm"
                | "node"
                | "python"
                | "python3"
                | "docker"
                | "deno"
                | "go"
                | "cargo"
                | "mcp-remote"
        )
}

/// Parses `@rivet/mcp <args>` (everything after `@rivet/mcp`).
///
/// Exact single-server shortcuts (`auth <name>`, `remove <name>`, `enable`,
/// `disable`, `signout`, `reconnect`) and explicit URL/command installs run
/// immediately without an LLM round-trip; any natural-language request (like
/// `@rivet/mcp add the x mcp` or `@rivet/mcp install sentry`) is routed to the
/// active agent to resolve and install via Rivet's built-in MCP tools.
pub(super) fn parse_mcp_chat_command(rest: &str) -> Option<McpChatCommand> {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return None;
    }
    let tokens = crate::mcp::config::split_command(trimmed);
    let (sub, args) = tokens.split_first()?;
    let fallback = || Some(McpChatCommand::AskAgent { request: trimmed.to_owned() });
    match sub.to_ascii_lowercase().as_str() {
        "add" | "install" => {
            let mut opts = crate::mcp::config::AddMcpServerOptions::default();
            let mut positional: Vec<String> = Vec::new();
            let mut i = 0;
            let mut passthrough = false;
            while i < args.len() {
                let tok = &args[i];
                if !passthrough {
                    match tok.as_str() {
                        "--" => {
                            passthrough = true;
                            i += 1;
                            continue;
                        }
                        "--oauth" => {
                            opts.oauth = true;
                            i += 1;
                            continue;
                        }
                        "--sse" => {
                            opts.sse = true;
                            i += 1;
                            continue;
                        }
                        "--header" | "-H" => {
                            if let Some(val) = args.get(i + 1) {
                                if let Some((k, v)) = val.split_once(':') {
                                    opts.headers.push((k.trim().to_owned(), v.trim().to_owned()));
                                }
                                i += 2;
                                continue;
                            }
                        }
                        "--env" | "-e" => {
                            if let Some(val) = args.get(i + 1) {
                                if let Some((k, v)) = val.split_once('=') {
                                    opts.env.push((k.trim().to_owned(), v.to_owned()));
                                }
                                i += 2;
                                continue;
                            }
                        }
                        "--harness" | "--harnesses" => {
                            if let Some(val) = args.get(i + 1) {
                                for h in val.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                                    opts.harnesses.push(h.to_owned());
                                }
                                i += 2;
                                continue;
                            }
                        }
                        _ => {}
                    }
                }
                positional.push(tok.clone());
                i += 1;
            }
            if positional.len() == 1
                && (positional[0].starts_with("http://") || positional[0].starts_with("https://"))
            {
                let Some(inferred) = infer_mcp_name_from_url(&positional[0]) else {
                    return fallback();
                };
                return Some(McpChatCommand::Add {
                    name: inferred,
                    target: positional.remove(0),
                    options: opts,
                });
            }
            if positional.len() >= 2 {
                let target_head = &positional[1];
                let is_url = target_head.starts_with("http://") || target_head.starts_with("https://");
                let is_concrete_target =
                    (is_url && positional.len() == 2) || is_direct_stdio_executable(target_head);
                if is_concrete_target {
                    let name = positional.remove(0);
                    let target = if positional.len() == 1 {
                        positional.remove(0)
                    } else {
                        positional
                            .into_iter()
                            .map(|t| {
                                if t.chars().any(char::is_whitespace) {
                                    format!("\"{}\"", t.replace('"', "\\\""))
                                } else {
                                    t
                                }
                            })
                            .collect::<Vec<_>>()
                            .join(" ")
                    };
                    return Some(McpChatCommand::Add { name, target, options: opts });
                }
            }
            fallback()
        }
        "remove" | "rm" | "delete" | "uninstall" if args.len() == 1 => {
            let name = args[0].trim();
            if !name.is_empty() && name.chars().all(is_server_name_char) {
                Some(McpChatCommand::Remove { name: name.to_owned() })
            } else {
                fallback()
            }
        }
        "enable" if args.len() == 1 => {
            let name = args[0].trim();
            if !name.is_empty() && name.chars().all(is_server_name_char) {
                Some(McpChatCommand::SetEnabled { name: name.to_owned(), enabled: true })
            } else {
                fallback()
            }
        }
        "disable" if args.len() == 1 => {
            let name = args[0].trim();
            if !name.is_empty() && name.chars().all(is_server_name_char) {
                Some(McpChatCommand::SetEnabled { name: name.to_owned(), enabled: false })
            } else {
                fallback()
            }
        }
        "auth" | "login" | "reauth" | "authenticate" if args.len() == 1 => {
            let name = args[0].trim();
            if !name.is_empty() && name.chars().all(is_server_name_char) {
                Some(McpChatCommand::Auth { name: name.to_owned() })
            } else {
                fallback()
            }
        }
        "signout" | "logout" if args.len() == 1 => {
            let name = args[0].trim();
            if !name.is_empty() && name.chars().all(is_server_name_char) {
                Some(McpChatCommand::SignOut { name: name.to_owned() })
            } else {
                fallback()
            }
        }
        "reconnect" if args.len() == 1 => {
            let name = args[0].trim();
            if !name.is_empty() && name.chars().all(is_server_name_char) {
                Some(McpChatCommand::Reconnect { name: name.to_owned() })
            } else {
                fallback()
            }
        }
        _ => fallback(),
    }
}

pub(super) fn build_mcp_agent_prompt(request: &str) -> String {
    format!(
        "[Rivet MCP request] {request}\n\n\
        Use Rivet's built-in `rivet` MCP tools (`listMcpServers`, `installMcpServer`, `removeMcpServer`, `authenticateMcpServer`) to fulfill this request.\n\
        - If installing a server whose endpoint or package was not given, look up the official MCP server URL or stdio command first (prefer official remote HTTP/OAuth endpoints over local stdio when available), then call `installMcpServer`.\n\
        - If the server requires an API key/secret that is not handled by OAuth, check `listSecrets` or ask the user briefly before installing.\n\
        - After making changes, report concisely what was installed/updated and whether the user needs to finish browser sign-in or run `@rivet/reload`."
    )
}

/// Installs an MCP server into Rivet's `mcp.json`, optionally starting OAuth
/// right away or probing an HTTP/SSE URL in the background to auto-enable OAuth.
pub(super) fn install_mcp_from_chat(
    live: &LiveAgent,
    name: &str,
    target: &str,
    options: &crate::mcp::config::AddMcpServerOptions,
) -> Result<crate::mcp::config::ConfiguredMcpServer, String> {
    let entry = crate::mcp::config::add_server(name, target, options)?;
    if entry.oauth.is_some() {
        crate::mcp::oauth::start_auth(entry.clone());
    } else if let crate::acp::McpServerConfig::Http { url, headers, .. }
    | crate::acp::McpServerConfig::Sse { url, headers, .. } = &entry.config
    {
        let has_static_auth = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
        if !has_static_auth {
            let probe_url = url.clone();
            let probe_name = entry.name.clone();
            live.owner.run(|| {
                spawn(async move {
                    let needs_oauth =
                        git::off_thread(move || crate::mcp::oauth::probe_requires_oauth(&probe_url)).await;
                    if needs_oauth {
                        let _ = crate::mcp::config::set_oauth(&probe_name, true);
                    }
                });
            });
        }
    }
    Ok(entry)
}

/// Executes a `@rivet/mcp <subcmd> ...` command entered in the ACP composer.
pub(super) fn execute_mcp_chat_command(shell: Shell, id: u64, live: &LiveAgent, cmd: McpChatCommand) {
    match cmd {
        McpChatCommand::AskAgent { request } => {
            let prompt = build_mcp_agent_prompt(&request);
            let res = match live.status.get_untracked() {
                AgentStatus::Idle => send_prompt_with_attachments(shell, id, &prompt, Vec::new()),
                AgentStatus::Starting | AgentStatus::Running | AgentStatus::Permission => {
                    enqueue_prompt(live, prompt, Vec::new());
                    Ok(())
                }
                AgentStatus::Exited => Err("Agent session has exited".into()),
            };
            if let Err(err) = res {
                live.parked_overlay.set(Some(ParkedOverlay::Notice(err)));
            }
        }
        McpChatCommand::Add { name, target, options } => {
            match install_mcp_from_chat(live, &name, &target, &options) {
                Ok(_) => {
                    live.parked_overlay.set(Some(ParkedOverlay::Mcp));
                }
                Err(err) => {
                    live.parked_overlay.set(Some(ParkedOverlay::Notice(format!(
                        "Could not install MCP \"{name}\": {err}"
                    ))));
                }
            }
        }
        McpChatCommand::Remove { name } => {
            let found = crate::mcp::config::load()
                .into_iter()
                .find(|e| e.name.eq_ignore_ascii_case(&name));
            if let Some(entry) = found {
                crate::mcp::oauth::sign_out(&entry);
                match crate::mcp::config::remove(&entry.name) {
                    Ok(()) => live.parked_overlay.set(Some(ParkedOverlay::Mcp)),
                    Err(err) => live.parked_overlay.set(Some(ParkedOverlay::Notice(err))),
                }
            } else {
                live.parked_overlay.set(Some(ParkedOverlay::Notice(format!(
                    "MCP \"{name}\" is not configured in mcp.json."
                ))));
            }
        }
        McpChatCommand::SetEnabled { name, enabled } => {
            let found = crate::mcp::config::load()
                .into_iter()
                .find(|e| e.name.eq_ignore_ascii_case(&name));
            if let Some(entry) = found {
                match crate::mcp::config::set_enabled(&entry.name, enabled) {
                    Ok(()) => live.parked_overlay.set(Some(ParkedOverlay::Mcp)),
                    Err(err) => live.parked_overlay.set(Some(ParkedOverlay::Notice(err))),
                }
            } else {
                live.parked_overlay.set(Some(ParkedOverlay::Notice(format!(
                    "MCP \"{name}\" is not configured in mcp.json."
                ))));
            }
        }
        McpChatCommand::Auth { name } => {
            let found = crate::mcp::config::load()
                .into_iter()
                .find(|e| e.name.eq_ignore_ascii_case(&name));
            if let Some(mut entry) = found {
                if entry.oauth.is_none()
                    && matches!(
                        entry.config,
                        crate::acp::McpServerConfig::Http { .. } | crate::acp::McpServerConfig::Sse { .. }
                    )
                {
                    let _ = crate::mcp::config::set_oauth(&entry.name, true);
                    entry.oauth = Some(crate::mcp::oauth::McpOAuthConfig::default());
                }
                if crate::mcp::oauth::status_for(&entry) == crate::mcp::oauth::McpAuthStatus::NotRequired {
                    live.parked_overlay.set(Some(ParkedOverlay::Notice(format!(
                        "MCP \"{}\" does not use OAuth.",
                        entry.name
                    ))));
                } else {
                    crate::mcp::oauth::mark_expired_in(&crate::mcp::oauth::auth_dir(), &entry);
                    crate::mcp::oauth::start_auth(entry);
                    live.parked_overlay.set(Some(ParkedOverlay::Mcp));
                }
                return;
            }
            // Fall back to any harness-owned MCP auth failure detected in this session.
            let detected = live
                .mcp_auth
                .pending
                .with_untracked(|list| list.iter().find(|d| d.server_name.eq_ignore_ascii_case(&name)).cloned());
            if let Some(item) = detected {
                let is_remote = crate::acpd::is_remote_workspace_key(&live.cwd);
                let commands = live.commands.get_untracked();
                let harness_program = shell
                    .agent(id)
                    .map(|a| a.program)
                    .filter(|p| !p.trim().is_empty())
                    .unwrap_or_else(|| live.harness.clone());
                if let Some(rec) = resolve_mcp_auth_recovery(
                    &item,
                    &[],
                    &crate::mcp::oauth::auth_dir(),
                    &commands,
                    &harness_program,
                    is_remote,
                ) {
                    trigger_mcp_auth_recovery(shell, id, live, &item.key, rec);
                    return;
                }
            }
            live.parked_overlay.set(Some(ParkedOverlay::Notice(format!(
                "MCP \"{name}\" not found. Install it with @rivet/mcp add {name} <url|cmd>."
            ))));
        }
        McpChatCommand::SignOut { name } => {
            let found = crate::mcp::config::load()
                .into_iter()
                .find(|e| e.name.eq_ignore_ascii_case(&name));
            if let Some(entry) = found {
                crate::mcp::oauth::sign_out(&entry);
                live.parked_overlay.set(Some(ParkedOverlay::Mcp));
            } else {
                live.parked_overlay.set(Some(ParkedOverlay::Notice(format!(
                    "MCP \"{name}\" is not configured in mcp.json."
                ))));
            }
        }
        McpChatCommand::Reconnect { name } => {
            if let Some(client) = live.client() {
                let task_live = live.clone();
                let target = name.clone();
                live.owner.run(|| {
                    spawn(async move {
                        let can_live = git::off_thread({
                            let c = client.clone();
                            move || c.capabilities().mcp_reconnect
                        })
                        .await;
                        if can_live {
                            let res = git::off_thread(move || client.reconnect_mcp(&target)).await;
                            let notice = match res {
                                Ok(()) => format!("Reconnected MCP \"{name}\"."),
                                Err(err) => format!("Could not reconnect MCP \"{name}\": {err}"),
                            };
                            task_live.parked_overlay.set(Some(ParkedOverlay::Notice(notice)));
                        } else {
                            reload_session(shell, id, &task_live, None);
                        }
                    });
                });
            } else {
                reload_session(shell, id, live, None);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_mcp_auth_notices_and_ignores_success_or_url_paths() {
        let omp_notice = r#"MCP server "benefits_internal" failed to connect: HTTP 401: {"error": "invalid_token", "error_description": "Authentication failed."} [WWW-Authenticate: Bearer resource_metadata="https://benefits-internal-mcp-952583895036.us-west3.run.app/.well-known/oauth-protected-resource"]. Its tools are unavailable until it is reauthorized (/mcp reauth benefits_internal) or the client restarts the session."#;
        let detected = detect_mcp_auth_issues(omp_notice);
        assert_eq!(detected.len(), 1);
        assert_eq!(detected[0].server_name, "benefits_internal");
        assert_eq!(detected[0].reason, "HTTP 401 · invalid_token");
        assert_eq!(detected[0].suggested_command.as_deref(), Some("/mcp reauth benefits_internal"));
        assert_eq!(
            detected[0].resource_metadata_url.as_deref(),
            Some("https://benefits-internal-mcp-952583895036.us-west3.run.app/.well-known/oauth-protected-resource")
        );
        assert_eq!(detected[0].auth_url, None);

        let multi = concat!(
            "MCP server \"linear\" failed to connect: HTTP 401 unauthorized (/mcp reauth linear)\n",
            "MCP server \"slack\" authentication expired. Open https://slack.com/oauth/v2/authorize?client_id=123",
        );
        let two = detect_mcp_auth_issues(multi);
        assert_eq!(two.len(), 2);
        assert_eq!(two[0].server_name, "linear");
        assert_eq!(two[0].suggested_command.as_deref(), Some("/mcp reauth linear"));
        assert_eq!(two[1].server_name, "slack");
        assert_eq!(two[1].auth_url.as_deref(), Some("https://slack.com/oauth/v2/authorize?client_id=123"));

        assert!(detect_mcp_auth_issues("MCP server \"benefits_internal\" reauthorized successfully.").is_empty());
        let no_cmd = detect_mcp_auth_issues(
            "MCP server \"docs\" returned HTTP 401 from https://docs.example.com/mcp",
        );
        assert_eq!(no_cmd.len(), 1);
        assert_eq!(no_cmd[0].suggested_command, None);
    }

    #[test]
    fn resolves_mcp_auth_recovery_dynamically_across_harnesses() {
        let tmp = std::env::temp_dir().join(format!("rivet-mcp-auth-resolve-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let rivet_entry = crate::mcp::config::ConfiguredMcpServer {
            name: "benefits_internal".into(),
            enabled: true,
            harnesses: Vec::new(),
            oauth: Some(crate::mcp::oauth::McpOAuthConfig::default()),
            config: crate::acp::McpServerConfig::Http {
                name: "benefits_internal".into(),
                url: "https://benefits-internal-mcp-952583895036.us-west3.run.app/mcp".into(),
                headers: Vec::new(),
            },
        };
        let notice = detect_mcp_auth_issues(
            "MCP server \"benefits_internal\" failed to connect: HTTP 401 invalid_token [WWW-Authenticate: Bearer resource_metadata=\"https://benefits-internal-mcp-952583895036.us-west3.run.app/.well-known/oauth-protected-resource\"] (/mcp reauth benefits_internal)",
        )
        .pop()
        .unwrap();

        let r1 = resolve_mcp_auth_recovery(&notice, &[rivet_entry.clone()], &tmp, &[], "omp", false);
        assert_eq!(r1, Some(McpAuthRecovery::RivetOAuth(rivet_entry)));

        let r2 = resolve_mcp_auth_recovery(&notice, &[], &tmp, &[], "custom-agent", false);
        assert_eq!(
            r2,
            Some(McpAuthRecovery::InSessionCommand { command: "/mcp reauth benefits_internal".into() })
        );

        let bare = detect_mcp_auth_issues("MCP server \"linear\" requires authentication (HTTP 401)")
            .pop()
            .unwrap();
        let cmds = vec![SlashCommand {
            name: "mcp".into(),
            description: "Manage or reauth MCP servers".into(),
            hint: Some("reauth <server>".into()),
        }];
        let r2b = resolve_mcp_auth_recovery(&bare, &[], &tmp, &cmds, "any-acp", false);
        assert_eq!(
            r2b,
            Some(McpAuthRecovery::InSessionCommand { command: "/mcp reauth linear".into() })
        );

        let with_url = detect_mcp_auth_issues(
            "MCP server \"sentry\" authentication expired. Visit https://sentry.io/oauth/authorize?state=1",
        )
        .pop()
        .unwrap();
        let r3 = resolve_mcp_auth_recovery(&with_url, &[], &tmp, &[], "claude", false);
        assert_eq!(
            r3,
            Some(McpAuthRecovery::OpenUrl { url: "https://sentry.io/oauth/authorize?state=1".into() })
        );

        let r4 = resolve_mcp_auth_recovery(&bare, &[], &tmp, &[], "/usr/local/bin/claude", false);
        assert_eq!(
            r4,
            Some(McpAuthRecovery::OpenHarnessTerminal {
                program_label: "claude".into(),
                command: "'/usr/local/bin/claude'".into(),
            })
        );
        let r4_remote = resolve_mcp_auth_recovery(&bare, &[], &tmp, &[], "claude", true);
        assert_eq!(r4_remote, None);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn url_elicitation_builds_browser_auth_prompt() {
        let req = crate::acp::ElicitationRequest {
            request_id: serde_json::json!(99),
            message: "Sign in to benefits_internal".into(),
            fields: Vec::new(),
            url: Some("https://auth.example.com/authorize?client_id=abc".into()),
        };
        let prompt = QuestionPrompt::from_elicitation(req).expect("url prompt");
        assert_eq!(prompt.url.as_deref(), Some("https://auth.example.com/authorize?client_id=abc"));
        assert_eq!(prompt.questions.len(), 1);
        assert_eq!(prompt.questions[0].prompt, "Sign in to benefits_internal");
        assert_eq!(prompt.questions[0].options.len(), 3);
        assert_eq!(prompt.questions[0].options[0].label, "Open in browser");
        assert_eq!(prompt.questions[0].options[1].label, "Continue");
        assert_eq!(prompt.questions[0].options[2].label, "Cancel");
    }

    #[test]
    fn parses_rivet_mcp_chat_subcommands_for_http_stdio_and_lifecycle() {
        assert_eq!(
            parse_session_command(
                "@rivet/mcp add benefits_internal https://benefits-internal-mcp-952583895036.us-west3.run.app/mcp --oauth"
            ),
            Some(SessionCommand::McpAction(McpChatCommand::Add {
                name: "benefits_internal".into(),
                target: "https://benefits-internal-mcp-952583895036.us-west3.run.app/mcp".into(),
                options: crate::mcp::config::AddMcpServerOptions {
                    oauth: true,
                    ..Default::default()
                },
            }))
        );

        // Auto-infers name when only a URL is passed.
        assert_eq!(
            parse_session_command("@rivet/mcp add https://mcp.linear.app/mcp --oauth"),
            Some(SessionCommand::McpAction(McpChatCommand::Add {
                name: "linear".into(),
                target: "https://mcp.linear.app/mcp".into(),
                options: crate::mcp::config::AddMcpServerOptions {
                    oauth: true,
                    ..Default::default()
                },
            }))
        );

        // Preserves stdio command flags like `-y` while parsing Rivet flags `--env` and `--harness`.
        assert_eq!(
            parse_session_command(
                "@rivet/mcp add context7 npx -y @upstash/context7-mcp --env API_KEY=secret --harness omp,claude"
            ),
            Some(SessionCommand::McpAction(McpChatCommand::Add {
                name: "context7".into(),
                target: "npx -y @upstash/context7-mcp".into(),
                options: crate::mcp::config::AddMcpServerOptions {
                    env: vec![("API_KEY".into(), "secret".into())],
                    harnesses: vec!["omp".into(), "claude".into()],
                    ..Default::default()
                },
            }))
        );

        assert_eq!(
            parse_session_command(
                "@rivet/mcp add sentry https://mcp.sentry.dev/sse --sse --header \"Authorization: Bearer tok\""
            ),
            Some(SessionCommand::McpAction(McpChatCommand::Add {
                name: "sentry".into(),
                target: "https://mcp.sentry.dev/sse".into(),
                options: crate::mcp::config::AddMcpServerOptions {
                    sse: true,
                    headers: vec![("Authorization".into(), "Bearer tok".into())],
                    ..Default::default()
                },
            }))
        );

        assert_eq!(
            parse_session_command("@rivet/mcp rm benefits_internal"),
            Some(SessionCommand::McpAction(McpChatCommand::Remove {
                name: "benefits_internal".into(),
            }))
        );
        assert_eq!(
            parse_session_command("@rivet/mcp disable linear"),
            Some(SessionCommand::McpAction(McpChatCommand::SetEnabled {
                name: "linear".into(),
                enabled: false,
            }))
        );
        assert_eq!(
            parse_session_command("@rivet/mcp enable linear"),
            Some(SessionCommand::McpAction(McpChatCommand::SetEnabled {
                name: "linear".into(),
                enabled: true,
            }))
        );
        assert_eq!(
            parse_session_command("@rivet/mcp auth benefits_internal"),
            Some(SessionCommand::McpAction(McpChatCommand::Auth {
                name: "benefits_internal".into(),
            }))
        );
        assert_eq!(
            parse_session_command("@rivet/mcp signout benefits_internal"),
            Some(SessionCommand::McpAction(McpChatCommand::SignOut {
                name: "benefits_internal".into(),
            }))
        );
        assert_eq!(
            parse_session_command("@rivet/mcp reconnect linear"),
            Some(SessionCommand::McpAction(McpChatCommand::Reconnect {
                name: "linear".into(),
            }))
        );
        assert_eq!(
            parse_session_command("@rivet/mcp add the x mcp"),
            Some(SessionCommand::McpAction(McpChatCommand::AskAgent {
                request: "add the x mcp".into(),
            }))
        );
        assert_eq!(
            parse_session_command("@rivet/mcp install sentry"),
            Some(SessionCommand::McpAction(McpChatCommand::AskAgent {
                request: "install sentry".into(),
            }))
        );
        assert_eq!(
            parse_session_command("@rivet/mcp remove the linear mcp"),
            Some(SessionCommand::McpAction(McpChatCommand::AskAgent {
                request: "remove the linear mcp".into(),
            }))
        );
    }
}
