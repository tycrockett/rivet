use super::*;

pub(super) const BACKGROUND_BANNER_KEY: &str = "bg:running";
/// Share of the banner's width occupied by the sweeping top loader bar.
const BG_LOADER_SHARE: f32 = 0.33;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BackgroundJobKind {
    Command,
    Subagent,
    Workflow,
    Schedule,
    Swarm,
    Other,
}

impl BackgroundJobKind {
    fn from_protocol(kind: Option<&str>) -> Self {
        let Some(k) = kind.map(|s| s.trim().to_ascii_lowercase()) else {
            return Self::Other;
        };
        if k.contains("bash") || k.contains("shell") || k.contains("cmd") || k.contains("command") {
            Self::Command
        } else if k.contains("agent") || k.contains("subagent") || k.contains("teammate") {
            Self::Subagent
        } else if k.contains("workflow") {
            Self::Workflow
        } else if k.contains("schedule") || k.contains("timer") || k.contains("cron") {
            Self::Schedule
        } else if k.contains("swarm") {
            Self::Swarm
        } else {
            Self::Other
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct ActiveBackgroundJob {
    pub(super) id: String,
    pub(super) tool_call_id: Option<String>,
    pub(super) label: Option<String>,
    pub(super) kind: BackgroundJobKind,
    /// `true` for jobs backed by explicit harness start/end notifications
    /// (e.g. Claude `task_started` / `task_notification`), `false` for jobs
    /// inferred from background-launching tool calls in the current turn.
    pub(super) explicit: bool,
    pub(super) started_at_ms: f64,
}

#[derive(Clone, Copy)]
pub(super) struct OutageSignals {
    /// Active outage / overload / retry signal reported by this ACP session.
    pub(super) session_notice: Signal<Option<SessionOutageSignal>>,
    /// Wall-clock timestamp (`unix_ms`) of the last meaningful model/turn activity.
    pub(super) last_activity_ms: Signal<f64>,
    /// Elapsed silence in seconds once the stall threshold is crossed.
    pub(super) unresponsive_secs: Signal<Option<u64>>,
    /// Active background jobs (explicit harness notifications or inferred from
    /// background-launching tool calls in the current turn).
    pub(super) background_jobs: Signal<Vec<ActiveBackgroundJob>>,
    /// `true` while the session has an explicit background job running or is
    /// actively waiting on inferred background job(s) in the current turn.
    pub(super) background_waiting: Signal<bool>,
    /// Elapsed seconds for the active background job wait, updated on the
    /// status poll tick so the banner-loader text updates without restarting animations.
    pub(super) background_elapsed_secs: Signal<Option<u64>>,
    /// Key of the currently dismissed banner so it stays quiet until a different outage occurs.
    pub(super) dismissed_key: Signal<Option<String>>,
}

impl OutageSignals {
    pub(super) fn new(owner: Owner) -> Self {
        let now = nsh_core::time::unix_ms();
        owner.run(|| Self {
            session_notice: signal(None),
            last_activity_ms: signal(now),
            unresponsive_secs: signal(None),
            background_jobs: signal(Vec::new()),
            background_waiting: signal(false),
            background_elapsed_secs: signal(None),
            dismissed_key: signal(None),
        })
    }

    #[cfg(test)]
    pub(super) fn in_current_owner() -> Self {
        let now = nsh_core::time::unix_ms();
        Self {
            session_notice: signal(None),
            last_activity_ms: signal(now),
            unresponsive_secs: signal(None),
            background_jobs: signal(Vec::new()),
            background_waiting: signal(false),
            background_elapsed_secs: signal(None),
            dismissed_key: signal(None),
        }
    }
}

/// Resolved presentation model for the ACP outage / unresponsive-model banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct OutageBanner {
    pub(super) key: String,
    pub(super) severity: OutageSeverity,
    pub(super) title: String,
    pub(super) inline_status: Option<String>,
    pub(super) detail: Option<String>,
    pub(super) status_url: Option<String>,
    pub(super) can_stop: bool,
    pub(super) can_reload: bool,
}

/// Resolved presentation model for the "Background job running" banner-loader.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BackgroundJobBanner {
    pub(super) key: String,
    pub(super) title: String,
    pub(super) inline_status: Option<String>,
    pub(super) can_stop: bool,
}

pub(super) fn format_stall_duration(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else {
        let mins = secs / 60;
        let rem = secs % 60;
        if rem == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {rem}s")
        }
    }
}

/// Computes `(has_background_job, should_show_banner, elapsed_secs)` for the
/// current session state and active background job list.
pub(super) fn compute_background_job_state(
    status: AgentStatus,
    has_active_tool: bool,
    jobs: &[ActiveBackgroundJob],
    last_activity_ms: f64,
    now_ms: f64,
) -> (bool, bool, Option<u64>) {
    if status == AgentStatus::Exited || jobs.is_empty() {
        return (false, false, None);
    }
    let has_explicit = jobs.iter().any(|j| j.explicit);
    let has_bg_job = has_explicit || status == AgentStatus::Running;
    let should_show = if has_explicit {
        true
    } else {
        status == AgentStatus::Running
            && !has_active_tool
            && (now_ms - last_activity_ms).max(0.0) >= BACKGROUND_WAIT_DELAY_MS
    };
    let elapsed_secs = should_show.then(|| {
        let earliest = jobs
            .iter()
            .filter(|j| !has_explicit || j.explicit)
            .map(|j| j.started_at_ms)
            .fold(f64::INFINITY, f64::min);
        let base = if earliest.is_finite() { earliest } else { last_activity_ms };
        ((now_ms - base).max(0.0) / 1000.0).floor() as u64
    });
    (has_bg_job, should_show, elapsed_secs)
}

pub(super) fn compute_stall_secs(
    status: AgentStatus,
    has_active_tool: bool,
    has_background_job: bool,
    last_activity_ms: f64,
    now_ms: f64,
) -> Option<u64> {
    let threshold = match status {
        AgentStatus::Starting => STARTUP_STALL_THRESHOLD_MS,
        AgentStatus::Running if !has_active_tool && !has_background_job => MODEL_STALL_THRESHOLD_MS,
        _ => return None,
    };
    let elapsed_ms = (now_ms - last_activity_ms).max(0.0);
    if elapsed_ms < threshold {
        return None;
    }
    Some((elapsed_ms / 1000.0).floor() as u64)
}

/// Returns whether a user prompt submitted while `AgentStatus::Running`
/// should be dispatched immediately (via native steering when supported, or
/// interrupt+dispatch otherwise) instead of staying queued until the user
/// manually clicks "Steer" or "Force".
pub(super) fn should_auto_dispatch_on_background_job(
    status: AgentStatus,
    has_active_tool: bool,
    jobs: &[ActiveBackgroundJob],
    background_waiting: bool,
    last_activity_ms: f64,
) -> bool {
    if status != AgentStatus::Running || has_active_tool || jobs.is_empty() {
        return false;
    }
    if background_waiting || jobs.iter().any(|j| j.explicit) {
        return true;
    }
    // Immediately after a background-launching tool completes (before the short
    // banner delay elapses), nothing has streamed since the launch.
    jobs.iter().any(|j| !j.explicit && last_activity_ms <= j.started_at_ms + 50.0)
}

pub(super) fn can_auto_dispatch_background_prompt(live: &LiveAgent) -> bool {
    let status = live.status.get_untracked();
    let has_active_tool = has_active_tool_untracked(live);
    let background_waiting = live.outage.background_waiting.get_untracked();
    let last_activity_ms = live.outage.last_activity_ms.get_untracked();
    live.outage.background_jobs.with_untracked(|jobs| {
        should_auto_dispatch_on_background_job(
            status,
            has_active_tool,
            jobs,
            background_waiting,
            last_activity_ms,
        )
    })
}

pub(super) fn format_background_job_summary(
    jobs: &[ActiveBackgroundJob],
    elapsed_secs: Option<u64>,
) -> (String, Option<String>) {
    let has_explicit = jobs.iter().any(|j| j.explicit);
    let active: Vec<&ActiveBackgroundJob> = if has_explicit {
        jobs.iter().filter(|j| j.explicit).collect()
    } else {
        jobs.iter().collect()
    };
    let count = active.len().max(1);
    let base_title = if count == 1 {
        "Background job running".to_owned()
    } else {
        format!("{count} background jobs running")
    };
    let title = match elapsed_secs.filter(|&s| s > 0) {
        Some(secs) => format!("{base_title} ({})", format_stall_duration(secs)),
        None => base_title,
    };
    let labels: Vec<&str> = active
        .iter()
        .filter_map(|j| j.label.as_deref().map(str::trim).filter(|s| !s.is_empty()))
        .collect();
    let inline_status = match labels.as_slice() {
        [] => None,
        [only] => {
            if count > 1 {
                Some(format!("{only} + {} more", count - 1))
            } else {
                Some((*only).to_owned())
            }
        }
        [first, ..] => {
            let extra = count.saturating_sub(1);
            if extra > 0 {
                Some(format!("{first} + {extra} more"))
            } else {
                Some((*first).to_owned())
            }
        }
    };
    (title, inline_status)
}

pub(super) fn resolve_background_job_banner(
    status: AgentStatus,
    jobs: &[ActiveBackgroundJob],
    waiting: bool,
    elapsed_secs: Option<u64>,
    dismissed_key: Option<&str>,
) -> Option<BackgroundJobBanner> {
    if status == AgentStatus::Exited || jobs.is_empty() || !waiting {
        return None;
    }
    if dismissed_key == Some(BACKGROUND_BANNER_KEY) {
        return None;
    }
    let (title, inline_status) = format_background_job_summary(jobs, elapsed_secs);
    Some(BackgroundJobBanner {
        key: BACKGROUND_BANNER_KEY.to_owned(),
        title,
        inline_status,
        can_stop: status == AgentStatus::Running,
    })
}

pub(super) fn resolve_outage_banner(
    status: AgentStatus,
    provider: Option<Provider>,
    provider_state: &ProviderCheckState,
    fallback_incident: Option<&ProviderIncident>,
    session_notice: Option<&SessionOutageSignal>,
    unresponsive_secs: Option<u64>,
    checking_status: bool,
    dismissed_key: Option<&str>,
) -> Option<OutageBanner> {
    let active_incident = provider_state.incident().or(fallback_incident);
    let can_stop = status == AgentStatus::Running;
    let can_reload = matches!(status, AgentStatus::Starting | AgentStatus::Exited);

    let banner = if let Some(inc) = active_incident {
        let mut details = Vec::new();
        if let Some(sig) = session_notice {
            details.push(sig.title.clone());
        } else if let Some(secs) = unresponsive_secs {
            let dur = format_stall_duration(secs);
            if status == AgentStatus::Starting {
                details.push(format!("Session unresponsive for {dur}"));
            } else {
                details.push(format!("Model unresponsive for {dur}"));
            }
        }
        if let Some(d) = inc.detail.as_deref().filter(|s| !s.is_empty()) {
            details.push(d.to_owned());
        }
        let severity = match session_notice {
            Some(sig) => inc.severity.max(sig.kind.severity()),
            None => inc.severity,
        };
        OutageBanner {
            key: format!("incident:{}:{}", inc.provider.label(), inc.id),
            severity,
            title: format!("{}: {}", inc.provider.label(), inc.title),
            inline_status: None,
            detail: (!details.is_empty()).then(|| details.join(" · ")),
            status_url: Some(inc.url.clone()),
            can_stop: can_stop && (unresponsive_secs.is_some() || session_notice.is_some()),
            can_reload: can_reload && (unresponsive_secs.is_some() || session_notice.is_some()),
        }
    } else if let Some(sig) = session_notice {
        let mut detail = sig.detail.clone();
        if let Some(secs) = unresponsive_secs {
            let dur = format_stall_duration(secs);
            if !detail.is_empty() {
                detail = format!("No response for {dur} · {detail}");
            } else {
                detail = format!("No response for {dur}");
            }
        }
        OutageBanner {
            key: format!("session:{:?}:{}", sig.kind, sig.title),
            severity: sig.kind.severity(),
            title: sig.title.clone(),
            inline_status: None,
            detail: (!detail.is_empty()).then_some(detail),
            status_url: provider.map(|p| p.status_url().to_owned()),
            can_stop,
            can_reload,
        }
    } else if let Some(secs) = unresponsive_secs {
        let dur = format_stall_duration(secs);
        let severity = if secs >= STALL_MAJOR_SECS {
            OutageSeverity::Major
        } else {
            OutageSeverity::Degraded
        };
        let (key, title) = if status == AgentStatus::Starting {
            ("stall:starting".to_owned(), format!("Session not responding ({dur})"))
        } else {
            ("stall:running".to_owned(), format!("Model not responding ({dur})"))
        };
        let is_operational = matches!(provider_state, ProviderCheckState::Operational);
        let inline_status = if checking_status {
            Some(match provider {
                Some(p) => format!("Checking {} status…", p.label()),
                None => "Checking status…".to_owned(),
            })
        } else if is_operational {
            provider.map(|p| format!("{} operational", p.label()))
        } else {
            None
        };
        OutageBanner {
            key,
            severity,
            title,
            inline_status,
            detail: None,
            status_url: (!is_operational)
                .then(|| provider.map(|p| p.status_url().to_owned()))
                .flatten(),
            can_stop,
            can_reload,
        }
    } else {
        return None;
    };

    if dismissed_key == Some(banner.key.as_str()) {
        return None;
    }
    Some(banner)
}

pub(super) fn tab_provider(live: &LiveAgent) -> Option<Provider> {
    let model = live.model.get();
    let model_id = live.models.with(|m| {
        m.as_ref()
            .map(|sm| sm.current_id.clone())
            .filter(|s| !s.is_empty())
    });
    let agent_name = live.agent_name.get();
    outage::infer_provider(model.as_deref(), model_id.as_deref(), Some(&agent_name), &live.harness)
}

pub(super) fn tab_provider_untracked(live: &LiveAgent) -> Option<Provider> {
    let model = live.model.get_untracked();
    let model_id = live.models.with_untracked(|m| {
        m.as_ref()
            .map(|sm| sm.current_id.clone())
            .filter(|s| !s.is_empty())
    });
    let agent_name = live.agent_name.get_untracked();
    outage::infer_provider(model.as_deref(), model_id.as_deref(), Some(&agent_name), &live.harness)
}

pub(super) fn has_active_tool_untracked(live: &LiveAgent) -> bool {
    live.tool_calls
        .borrow()
        .values()
        .any(|t| matches!(t.status.get_untracked(), ToolStatus::Pending | ToolStatus::InProgress))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DetectedBackgroundJob {
    pub(super) id: String,
    pub(super) label: Option<String>,
    pub(super) kind: BackgroundJobKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum BackgroundJobCancellation {
    None,
    Ids(Vec<String>),
    AllOfKind(BackgroundJobKind),
}

fn canonical_tool_key(name: Option<&str>, title: &str) -> String {
    if let Some(n) = name.map(str::trim).filter(|s| !s.is_empty()) {
        return n.to_ascii_lowercase();
    }
    let trimmed = title.trim();
    if let Some((prefix, _)) = trimmed.split_once(':') {
        let p = prefix.trim();
        if !p.is_empty() {
            return p.to_ascii_lowercase();
        }
    }
    trimmed.to_ascii_lowercase()
}

fn extract_id_from_output(output: &str, keys: &[&str]) -> Option<String> {
    let lower = output.to_ascii_lowercase();
    for key in keys {
        let needle = key.to_ascii_lowercase();
        let mut start = 0usize;
        while let Some(rel) = lower[start..].find(&needle) {
            let after = start + rel + needle.len();
            let rest = &output[after..];
            let trimmed = rest.trim_start_matches(|c: char| matches!(c, ' ' | '\t' | ':' | '=' | '"' | '\'' | '`'));
            let token: String = trimmed
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | '/'))
                .collect();
            if token.len() >= 2 {
                return Some(token);
            }
            start = after;
        }
    }
    None
}

pub(super) fn output_indicates_process_exited(output: &str) -> bool {
    let head: String = output
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(3)
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    if head.is_empty() {
        return false;
    }
    head.contains("command exited with")
        || head.contains("exited with code")
        || head.contains("exited with status")
        || head.contains("process exited")
        || head.starts_with("exit code:")
}

pub(super) fn output_indicates_background_job(output: &str) -> bool {
    let trimmed = output.trim();
    if trimmed.is_empty() || output_indicates_process_exited(trimmed) {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("background task completed")
        || lower.contains("background job completed")
        || lower.contains("background task finished")
        || lower.contains("background job finished")
        || lower.contains("no background")
        || lower.contains("killed background")
    {
        return false;
    }
    const PHRASES: &[&str] = &[
        "running in the background",
        "running in background",
        "runs in the background",
        "runs in background",
        "continues in the background",
        "continuing in the background",
        "continue in the background",
        "continues running in the background",
        "continue running in the background",
        "continuing in background",
        "started in the background",
        "started in background",
        "launched in the background",
        "launched in background",
        "moved to the background",
        "moved to background",
        "sent to the background",
        "sent to background",
        "running as a background",
        "running asynchronously",
        "launched asynchronously",
        "asynchronously in the background",
        "async_launched",
        "\"isasync\":true",
        "\"isasync\": true",
        "command is still running",
        "process is still running",
        "task is still running",
        "workflow is still running",
    ];
    if PHRASES.iter().any(|p| lower.contains(p)) {
        return true;
    }
    if lower.contains("backgrounded") && !lower.contains("unbackgrounded") {
        return true;
    }
    if lower.contains("still running")
        && (lower.contains("background")
            || lower.contains("taskid")
            || lower.contains("task_id")
            || lower.contains("task id")
            || lower.contains("command_id")
            || lower.contains("manage_task"))
    {
        return true;
    }
    false
}

fn is_background_capable_tool(icon: ToolIcon, tool_key: &str) -> bool {
    matches!(icon, ToolIcon::Bash | ToolIcon::Task | ToolIcon::Eval)
        || matches!(
            tool_key,
            "run_command"
                | "bash"
                | "shell"
                | "sh"
                | "zsh"
                | "exec"
                | "execute"
                | "terminal"
                | "command"
                | "shell_command"
                | "invoke_subagent"
                | "run_workflow"
                | "agent"
                | "task"
                | "subagent"
                | "schedule"
                | "swarm"
        )
}

fn clean_background_label(candidate: Option<String>) -> Option<String> {
    let text = candidate?.trim().to_owned();
    if text.is_empty()
        || matches!(
            text.to_ascii_lowercase().as_str(),
            "shell command" | "subagent" | "subagent task" | "workflow" | "evaluate code" | "tool call"
        )
    {
        None
    } else {
        Some(text)
    }
}

pub(super) fn detect_tool_background_job(
    tool_id: &str,
    name: Option<&str>,
    kind: Option<&str>,
    title: &str,
    status: ToolStatus,
    raw_input: Option<&serde_json::Value>,
    output: &str,
) -> Option<DetectedBackgroundJob> {
    if status != ToolStatus::Completed {
        return None;
    }
    let tool_key = canonical_tool_key(name, title);
    let icon = ToolIcon::resolve(name, kind, title);
    let raw_obj = raw_input.and_then(serde_json::Value::as_object);

    // 1. Inherently asynchronous background-launching tools.
    if tool_key == "invoke_subagent" {
        let id = extract_id_from_output(output, &["conversationId", "conversation_id"])
            .unwrap_or_else(|| tool_id.to_owned());
        let summary = describe_subagent(name, title, raw_input);
        return Some(DetectedBackgroundJob {
            id,
            label: clean_background_label(Some(summary.role)),
            kind: BackgroundJobKind::Subagent,
        });
    }

    if tool_key == "schedule" {
        let is_standing_daemon = raw_obj.is_some_and(|m| json_bool(m, &["IsDaemon", "is_daemon"]));
        if is_standing_daemon {
            return None;
        }
        let id = extract_id_from_output(output, &["TaskId", "task_id", "taskId", "id"])
            .unwrap_or_else(|| tool_id.to_owned());
        let label = raw_obj
            .and_then(|m| json_str(m, &["Prompt", "prompt"]))
            .and_then(|p| collapse_prose_preview(p, 48))
            .or_else(|| Some("Scheduled task".to_owned()));
        return Some(DetectedBackgroundJob {
            id,
            label,
            kind: BackgroundJobKind::Schedule,
        });
    }

    if tool_key == "swarm" {
        let action = raw_obj.and_then(|m| json_str(m, &["action", "Action"])).unwrap_or("");
        if action.eq_ignore_ascii_case("add") {
            let worker_name = raw_obj
                .and_then(|m| json_str(m, &["name", "Name"]))
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned);
            let id = worker_name
                .as_ref()
                .map(|n| format!("swarm:{n}"))
                .unwrap_or_else(|| tool_id.to_owned());
            return Some(DetectedBackgroundJob {
                id,
                label: worker_name.or_else(|| Some("Swarm worker".to_owned())),
                kind: BackgroundJobKind::Swarm,
            });
        }
        return None;
    }

    if tool_key == "run_workflow" {
        let wait_ms = raw_obj
            .and_then(|m| m.get("WaitMsBeforeAsync").or_else(|| m.get("wait_ms_before_async")))
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        if wait_ms <= 0 || output_indicates_background_job(output) {
            let id = extract_id_from_output(output, &["TaskId", "task_id", "workflowId", "workflow_id"])
                .unwrap_or_else(|| tool_id.to_owned());
            let summary = describe_subagent(name, title, raw_input);
            return Some(DetectedBackgroundJob {
                id,
                label: clean_background_label(Some(summary.role)),
                kind: BackgroundJobKind::Workflow,
            });
        }
        return None;
    }

    if !is_background_capable_tool(icon, &tool_key) {
        return None;
    }

    // 2. Explicit background execution flags in tool input, or background output message.
    let explicit_flag = raw_obj.is_some_and(|m| {
        json_bool(
            m,
            &["run_in_background", "background", "IsDaemon", "is_daemon", "async", "run_async"],
        )
    });
    if !explicit_flag && !output_indicates_background_job(output) {
        return None;
    }

    let id = extract_id_from_output(
        output,
        &[
            "backgroundTaskId",
            "TaskId",
            "task_id",
            "taskId",
            "task id",
            "agentId",
            "conversationId",
            "command_id",
        ],
    )
    .unwrap_or_else(|| tool_id.to_owned());
    let job_kind = if icon.is_subagent() {
        BackgroundJobKind::Subagent
    } else {
        BackgroundJobKind::Command
    };
    let label = if icon.is_subagent() {
        clean_background_label(Some(describe_subagent(name, title, raw_input).role))
    } else {
        clean_background_label(Some(describe_job(icon, title, raw_input).headline))
    };
    Some(DetectedBackgroundJob { id, label, kind: job_kind })
}

pub(super) fn detect_tool_background_cancellation(
    name: Option<&str>,
    title: &str,
    status: ToolStatus,
    raw_input: Option<&serde_json::Value>,
    output: &str,
) -> BackgroundJobCancellation {
    if status != ToolStatus::Completed {
        return BackgroundJobCancellation::None;
    }
    let tool_key = canonical_tool_key(name, title);
    let raw_obj = raw_input.and_then(serde_json::Value::as_object);

    if tool_key == "manage_task" {
        let action = raw_obj.and_then(|m| json_str(m, &["Action", "action"])).unwrap_or("");
        let task_id = raw_obj
            .and_then(|m| json_str(m, &["TaskId", "task_id", "taskId"]))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        if action.eq_ignore_ascii_case("kill") {
            return match task_id {
                Some(id) => BackgroundJobCancellation::Ids(vec![id]),
                None => BackgroundJobCancellation::AllOfKind(BackgroundJobKind::Command),
            };
        }
        if action.eq_ignore_ascii_case("status") {
            let lower = output.to_ascii_lowercase();
            let done = lower.contains("exited")
                || lower.contains("completed")
                || lower.contains("finished")
                || lower.contains("killed")
                || lower.contains("failed");
            if done {
                if let Some(id) = task_id {
                    return BackgroundJobCancellation::Ids(vec![id]);
                }
            }
        }
        return BackgroundJobCancellation::None;
    }

    if tool_key == "manage_subagents" {
        let action = raw_obj.and_then(|m| json_str(m, &["Action", "action"])).unwrap_or("");
        if action.eq_ignore_ascii_case("kill_all") {
            return BackgroundJobCancellation::AllOfKind(BackgroundJobKind::Subagent);
        }
        if action.eq_ignore_ascii_case("kill") {
            let ids: Vec<String> = raw_obj
                .and_then(|m| m.get("ConversationIds").or_else(|| m.get("conversation_ids")))
                .and_then(serde_json::Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(serde_json::Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            return if ids.is_empty() {
                BackgroundJobCancellation::AllOfKind(BackgroundJobKind::Subagent)
            } else {
                BackgroundJobCancellation::Ids(ids)
            };
        }
        return BackgroundJobCancellation::None;
    }

    if tool_key == "swarm" {
        let action = raw_obj.and_then(|m| json_str(m, &["action", "Action"])).unwrap_or("");
        if action.eq_ignore_ascii_case("kill") {
            if let Some(worker) = raw_obj
                .and_then(|m| json_str(m, &["name", "Name"]))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return BackgroundJobCancellation::Ids(vec![format!("swarm:{worker}"), worker.to_owned()]);
            }
            return BackgroundJobCancellation::AllOfKind(BackgroundJobKind::Swarm);
        }
        return BackgroundJobCancellation::None;
    }

    if matches!(tool_key.as_str(), "taskstop" | "task_stop" | "killshell" | "kill_shell" | "stop_task" | "cancel_task") {
        let id = raw_obj
            .and_then(|m| json_str(m, &["task_id", "taskId", "shell_id", "shellId", "id"]))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        return match id {
            Some(id) => BackgroundJobCancellation::Ids(vec![id]),
            None => BackgroundJobCancellation::AllOfKind(BackgroundJobKind::Command),
        };
    }

    BackgroundJobCancellation::None
}

fn refresh_background_signals(live: &LiveAgent) {
    let st = live.status.get_untracked();
    let now = nsh_core::time::unix_ms();
    let active_tool = has_active_tool_untracked(live);
    let last_activity = live.outage.last_activity_ms.get_untracked();
    let jobs = live.outage.background_jobs.get_untracked();
    let (has_bg, waiting, elapsed) = compute_background_job_state(st, active_tool, &jobs, last_activity, now);
    if live.outage.background_waiting.get_untracked() != waiting {
        live.outage.background_waiting.set(waiting);
    }
    if live.outage.background_elapsed_secs.get_untracked() != elapsed {
        live.outage.background_elapsed_secs.set(elapsed);
    }
    if has_bg && live.outage.unresponsive_secs.get_untracked().is_some() {
        live.outage.unresponsive_secs.set(None);
    }
    if jobs.is_empty()
        && live
            .outage
            .dismissed_key
            .with_untracked(|k| k.as_deref() == Some(BACKGROUND_BANNER_KEY))
    {
        live.outage.dismissed_key.set(None);
    }
}

pub(super) fn apply_background_job_update(live: &LiveAgent, update: BackgroundJobUpdate) {
    let now = nsh_core::time::unix_ms();
    let fallback_label = update.tool_call_id.as_deref().and_then(|tc_id| {
        let tool = live.tool_calls.borrow().get(tc_id).copied()?;
        let name = tool.name.get_untracked();
        let kind = tool.kind.get_untracked();
        let title = tool.title.get_untracked();
        let icon = ToolIcon::resolve(name.as_deref(), kind.as_deref(), &title);
        tool.raw_input.with_untracked(|raw| {
            let candidate = if icon.is_subagent() {
                describe_subagent(name.as_deref(), &title, raw.as_ref()).role
            } else {
                describe_job(icon, &title, raw.as_ref()).headline
            };
            clean_background_label(Some(candidate))
        })
    });
    let resolved_label = clean_background_label(update.label).or(fallback_label);
    let resolved_kind = BackgroundJobKind::from_protocol(update.kind.as_deref());

    let was_empty = live.outage.background_jobs.with_untracked(Vec::is_empty);
    live.outage.background_jobs.update(|jobs| {
        if update.running {
            if let Some(existing) = jobs.iter_mut().find(|j| {
                j.id == update.id
                    || (update.tool_call_id.is_some() && j.tool_call_id == update.tool_call_id)
                    || update.tool_call_id.as_deref() == Some(j.id.as_str())
            }) {
                existing.id = update.id;
                if update.tool_call_id.is_some() {
                    existing.tool_call_id = update.tool_call_id;
                }
                if resolved_label.is_some() {
                    existing.label = resolved_label;
                }
                if resolved_kind != BackgroundJobKind::Other {
                    existing.kind = resolved_kind;
                }
                existing.explicit = true;
            } else {
                jobs.push(ActiveBackgroundJob {
                    id: update.id,
                    tool_call_id: update.tool_call_id,
                    label: resolved_label,
                    kind: resolved_kind,
                    explicit: true,
                    started_at_ms: now,
                });
            }
        } else {
            jobs.retain(|j| {
                j.id != update.id
                    && !(update.tool_call_id.is_some() && j.tool_call_id == update.tool_call_id)
                    && update.tool_call_id.as_deref() != Some(j.id.as_str())
            });
        }
    });
    if update.running && was_empty {
        if live
            .outage
            .dismissed_key
            .with_untracked(|k| k.as_deref() == Some(BACKGROUND_BANNER_KEY))
        {
            live.outage.dismissed_key.set(None);
        }
    }
    refresh_background_signals(live);
}

pub(super) fn observe_tool_for_background_jobs(live: &LiveAgent, tool_id: &str, tool: ToolSignals) {
    let status = tool.status.get_untracked();
    if status != ToolStatus::Completed {
        return;
    }
    let name = tool.name.get_untracked();
    let kind = tool.kind.get_untracked();
    let title = tool.title.get_untracked();
    let output = tool.output.get_untracked();

    let (detected, cancellation) = tool.raw_input.with_untracked(|raw| {
        let cancel = detect_tool_background_cancellation(name.as_deref(), &title, status, raw.as_ref(), &output);
        let det = if cancel == BackgroundJobCancellation::None {
            detect_tool_background_job(tool_id, name.as_deref(), kind.as_deref(), &title, status, raw.as_ref(), &output)
        } else {
            None
        };
        (det, cancel)
    });

    match cancellation {
        BackgroundJobCancellation::None => {}
        BackgroundJobCancellation::Ids(ids) => {
            live.outage.background_jobs.update(|jobs| {
                let before = jobs.len();
                jobs.retain(|j| {
                    !ids.iter().any(|id| id == &j.id || j.tool_call_id.as_deref() == Some(id.as_str()))
                });
                // If an inferred command job was keyed by tool_call_id rather than TaskId, drop the oldest matching inferred job.
                if jobs.len() == before {
                    if let Some(pos) = jobs.iter().position(|j| !j.explicit) {
                        jobs.remove(pos);
                    }
                }
            });
            refresh_background_signals(live);
            return;
        }
        BackgroundJobCancellation::AllOfKind(target_kind) => {
            live.outage.background_jobs.update(|jobs| {
                jobs.retain(|j| j.explicit || j.kind != target_kind);
            });
            refresh_background_signals(live);
            return;
        }
    }

    let Some(det) = detected else {
        return;
    };
    let now = nsh_core::time::unix_ms();
    let was_empty = live.outage.background_jobs.with_untracked(Vec::is_empty);
    live.outage.background_jobs.update(|jobs| {
        if let Some(existing) = jobs.iter_mut().find(|j| {
            j.id == det.id
                || j.tool_call_id.as_deref() == Some(tool_id)
                || j.id == tool_id
        }) {
            if existing.label.is_none() && det.label.is_some() {
                existing.label = det.label;
            }
            if existing.kind == BackgroundJobKind::Other {
                existing.kind = det.kind;
            }
        } else {
            jobs.push(ActiveBackgroundJob {
                id: det.id,
                tool_call_id: Some(tool_id.to_owned()),
                label: det.label,
                kind: det.kind,
                explicit: false,
                started_at_ms: now,
            });
        }
    });
    if was_empty
        && live
            .outage
            .dismissed_key
            .with_untracked(|k| k.as_deref() == Some(BACKGROUND_BANNER_KEY))
    {
        live.outage.dismissed_key.set(None);
    }
    refresh_background_signals(live);
}

pub(super) fn clear_inferred_background_jobs(live: &LiveAgent) {
    let changed = live.outage.background_jobs.with_untracked(|jobs| jobs.iter().any(|j| !j.explicit));
    if changed {
        live.outage.background_jobs.update(|jobs| jobs.retain(|j| j.explicit));
    }
    refresh_background_signals(live);
}

pub(super) fn clear_all_background_jobs(live: &LiveAgent) {
    if !live.outage.background_jobs.with_untracked(Vec::is_empty) {
        live.outage.background_jobs.set(Vec::new());
    }
    if live.outage.background_waiting.get_untracked() {
        live.outage.background_waiting.set(false);
    }
    if live.outage.background_elapsed_secs.get_untracked().is_some() {
        live.outage.background_elapsed_secs.set(None);
    }
    if live
        .outage
        .dismissed_key
        .with_untracked(|k| k.as_deref() == Some(BACKGROUND_BANNER_KEY))
    {
        live.outage.dismissed_key.set(None);
    }
}

pub(super) fn touch_model_activity(live: &LiveAgent, clear_notice: bool) {
    live.outage.last_activity_ms.set(nsh_core::time::unix_ms());
    if live.outage.unresponsive_secs.get_untracked().is_some() {
        live.outage.unresponsive_secs.set(None);
    }
    // Pause inferred-job wait banner immediately when the model resumes streaming
    // or starts a foreground tool; explicit background jobs remain visible until completion.
    let has_explicit = live
        .outage
        .background_jobs
        .with_untracked(|jobs| jobs.iter().any(|j| j.explicit));
    if !has_explicit && live.outage.background_waiting.get_untracked() {
        live.outage.background_waiting.set(false);
        live.outage.background_elapsed_secs.set(None);
    }
    if live
        .outage
        .dismissed_key
        .with_untracked(|k| k.as_deref().is_some_and(|s| s.starts_with("stall:")))
    {
        live.outage.dismissed_key.set(None);
    }
    if clear_notice && live.outage.session_notice.with_untracked(Option::is_some) {
        live.outage.session_notice.set(None);
    }
}

pub(super) fn record_session_outage(live: &LiveAgent, sig: SessionOutageSignal) {
    let next_key = format!("session:{:?}:{}", sig.kind, sig.title);
    if live
        .outage
        .dismissed_key
        .with_untracked(|k| k.as_deref().is_some_and(|s| s.starts_with("session:") && s != next_key))
    {
        live.outage.dismissed_key.set(None);
    }
    live.outage.session_notice.set(Some(sig));
    outage::trigger_refresh(tab_provider_untracked(live), false);
}

pub(super) fn outage_action_button(label: impl Into<SharedString>, on_press: impl Fn() + 'static) -> View {
    view()
        .flex_row()
        .items_center()
        .rounded(px(6.0))
        .px(px(8.0))
        .py(px(3.0))
        .bg(rgba(0xffffff14))
        .hover(|s| s.bg(rgba(0xffffff24)))
        .cursor_pointer()
        .on_press(on_press)
        .child(
            text(label.into())
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(FG)),
        )
}

/// Top indeterminate sweeping progress bar matching Rivet's hub card loader.
fn banner_top_loader() -> View {
    if reduce_motion() {
        return view()
            .absolute()
            .top_0()
            .left_0()
            .right_0()
            .h(px(2.0))
            .bg(move || Hsla::from(rgb(theme::current().vars.accent)).opacity(0.45));
    }
    let width = animated_value(0.0);
    let at = animated_value(-BG_LOADER_SHARE);
    let sweep = Animation::timing(&at, 1.0, Timing::new(1200.0, Easing::EaseInOut)).looped(None);
    let _ = sweep.start();
    cleanup(move || sweep.stop());
    view()
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .h(px(2.0))
        .on_layout(move |b: &Bounds<Points>| width.set(b.size.width.0))
        .child(
            view()
                .h_full()
                .w(relative(BG_LOADER_SHARE))
                .bg(move || Hsla::from(rgb(theme::current().vars.accent)).opacity(0.85))
                .bind_translate_x(&at.mul(&width)),
        )
}

/// Compact spinning ring indicator for the background-job banner-loader.
fn banner_spinner_indicator() -> View {
    if reduce_motion() {
        return view()
            .w(px(6.0))
            .h(px(6.0))
            .rounded_full()
            .bg(move || Hsla::from(rgb(theme::current().vars.accent)))
            .flex_shrink_0();
    }
    let angle = animated_value(0.0);
    let spin = Animation::timing(&angle, 360.0, Timing::new(850.0, Easing::Linear)).looped(None);
    let _ = spin.start();
    cleanup(move || spin.stop());
    view()
        .w(px(12.0))
        .h(px(12.0))
        .flex_shrink_0()
        .rounded_full()
        .border_2()
        .border_color(move || Hsla::from(rgb(theme::current().vars.fg)).opacity(0.16))
        .border_t_color(move || Hsla::from(rgb(theme::current().vars.accent)))
        .bind_rotate(&angle)
}

fn background_job_banner_loader(shell: Shell, id: u64, live: LiveAgent) -> View {
    let banner = computed(move || {
        let status = live.status.get();
        let jobs = live.outage.background_jobs.get();
        let waiting = live.outage.background_waiting.get();
        let elapsed = live.outage.background_elapsed_secs.get();
        resolve_background_job_banner(status, &jobs, waiting, elapsed, None)
    });

    let title_el: AnyElement =
        match TEXT_SHIMMER_SHADER.as_ref().filter(|_| !reduce_motion() && shaders_available()) {
            Some(program) => shader_effect()
                .flex_shrink_0()
                .source(program.clone())
                .uniform("highlight", move || {
                    Hsla::from(rgb(theme::current().vars.accent)).opacity(0.28)
                })
                .uniform("base_alpha", || 0.82_f32)
                .child(
                    text(move || banner.get().map(|b| b.title).unwrap_or_default())
                        .flex_shrink_0()
                        .number_of_lines(1)
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(rgb(FG)),
                )
                .into_element(),
            None => text(move || banner.get().map(|b| b.title).unwrap_or_default())
                .flex_shrink_0()
                .number_of_lines(1)
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(rgb(FG))
                .into_element(),
        };

    let inline_el = when(
        move || banner.with(|b| b.as_ref().and_then(|b| b.inline_status.as_ref()).is_some()),
        move || {
            text(move || {
                banner
                    .get()
                    .and_then(|b| b.inline_status)
                    .map(|s| format!("· {s}"))
                    .unwrap_or_default()
            })
            .min_w(px(0.0))
            .number_of_lines(1)
            .text_size(px(11.0))
            .text_color(muted())
        },
    );

    let stop_live = live.clone();
    let dismiss_sig = live.outage.dismissed_key;

    view()
        .relative()
        .overflow_hidden()
        .w_full()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .px(px(12.0))
        .py(px(7.0))
        .rounded(px(RADIUS))
        .bg(rgba(0x00000059))
        .child(banner_top_loader())
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(7.0))
                .flex_1()
                .min_w(px(0.0))
                .child(banner_spinner_indicator())
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(5.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(title_el)
                        .child(inline_el),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap(px(6.0))
                .flex_shrink_0()
                .child(when(
                    move || banner.with(|b| b.as_ref().is_some_and(|b| b.can_stop)),
                    move || {
                        let stop_live = stop_live.clone();
                        outage_action_button("Stop", move || {
                            cancel_turn(shell, id, &stop_live);
                        })
                    },
                ))
                .child(
                    text("×")
                        .px_1()
                        .text_size(px(12.0))
                        .text_color(faint())
                        .hover(|s| s.text_color(rgb(FG)))
                        .cursor_pointer()
                        .on_press(move || {
                            let key = banner
                                .with_untracked(|b| b.as_ref().map(|b| b.key.clone()))
                                .unwrap_or_else(|| BACKGROUND_BANNER_KEY.to_owned());
                            dismiss_sig.set(Some(key));
                        }),
                ),
        )
}

fn resolve_current_outage_banner(
    live: &LiveAgent,
    monitor: Option<&outage::OutageMonitor>,
) -> Option<OutageBanner> {
    let status = live.status.get();
    let provider = tab_provider(live);
    let (provider_state, fallback_incident, checking) = match monitor {
        Some(m) => match provider {
            Some(p) => (m.state_of(p), None, m.is_checking(Some(p))),
            None => {
                let fallback = m.active_incidents().into_iter().next();
                (ProviderCheckState::Unknown, fallback, m.is_checking(None))
            }
        },
        None => (ProviderCheckState::Unknown, None, false),
    };
    let session_notice = live.outage.session_notice.get();
    let unresponsive_secs = live.outage.unresponsive_secs.get();
    let dismissed = live.outage.dismissed_key.get();
    resolve_outage_banner(
        status,
        provider,
        &provider_state,
        fallback_incident.as_ref(),
        session_notice.as_ref(),
        unresponsive_secs,
        checking,
        dismissed.as_deref(),
    )
}

/// Surfaces active provider outages, overload/retry signals, and unresponsive
/// model stalls right above the ACP composer with direct recovery actions.
pub(super) fn outage_bar(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let monitor = outage::maybe_monitor();
    dynamic(move || {
        let banner = resolve_current_outage_banner(&live, monitor.as_ref())?;
        let dot_color = match banner.severity {
            OutageSeverity::Major => error_tone(),
            OutageSeverity::Degraded => warning(),
        };

        let mut actions = view().flex_row().items_center().gap(px(6.0)).flex_shrink_0();
        if let Some(url) = banner.status_url.clone() {
            actions = actions.child(
                text("Status ↗")
                    .px(px(4.0))
                    .text_size(px(10.5))
                    .text_color(muted())
                    .hover(|s| s.text_color(rgb(FG)))
                    .cursor_pointer()
                    .on_press(move || {
                        let _ = open_url(url.clone());
                    }),
            );
        }
        if banner.can_stop {
            let stop_live = live.clone();
            actions = actions.child(outage_action_button("Stop", move || {
                cancel_turn(shell, id, &stop_live);
            }));
        }
        if banner.can_reload {
            let reload_live = live.clone();
            actions = actions.child(outage_action_button("Reload", move || {
                reload_session(shell, id, &reload_live, None);
            }));
        }
        let dismiss_key = banner.key.clone();
        let dismiss_sig = live.outage.dismissed_key;
        actions = actions.child(
            text("×")
                .px_1()
                .text_size(px(12.0))
                .text_color(faint())
                .hover(|s| s.text_color(rgb(FG)))
                .cursor_pointer()
                .on_press(move || {
                    dismiss_sig.set(Some(dismiss_key.clone()));
                }),
        );

        let mut body = view().flex_1().min_w(px(0.0)).gap(px(1.0));
        if let Some(inline_status) = banner.inline_status {
            body = body.child(
                view()
                    .flex_row()
                    .items_center()
                    .gap(px(5.0))
                    .min_w(px(0.0))
                    .child(
                        text(banner.title)
                            .flex_shrink_0()
                            .number_of_lines(1)
                            .text_size(px(11.5))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(rgb(FG)),
                    )
                    .child(
                        text(format!("· {inline_status}"))
                            .min_w(px(0.0))
                            .number_of_lines(1)
                            .text_size(px(11.0))
                            .text_color(muted()),
                    ),
            );
        } else {
            body = body.child(
                text(banner.title)
                    .min_w(px(0.0))
                    .number_of_lines(1)
                    .text_size(px(11.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(rgb(FG)),
            );
        }

        if let Some(detail) = banner.detail {
            body = body.child(
                text(detail)
                    .min_w(px(0.0))
                    .number_of_lines(2)
                    .text_size(px(10.5))
                    .text_color(muted()),
            );
        }

        Some(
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
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(7.0))
                        .flex_1()
                        .min_w(px(0.0))
                        .child(view().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot_color).flex_shrink_0())
                        .child(body),
                )
                .child(actions),
        )
    })
}

/// Animated "Background job running" banner-loader shown above the ACP composer
/// instead of "Model not responding" when background jobs are active.
/// Mounted as its own `when(...)` sibling to [`outage_bar`] so it occupies zero
/// layout gap when hidden and keeps its loader animations running smoothly across
/// elapsed-second ticks.
pub(super) fn background_job_bar(shell: Shell, id: u64, live: LiveAgent) -> impl IntoElement {
    let monitor = outage::maybe_monitor();
    let show_live = live.clone();
    when(
        move || {
            if resolve_current_outage_banner(&show_live, monitor.as_ref()).is_some() {
                return false;
            }
            let status = show_live.status.get();
            let waiting = show_live.outage.background_waiting.get();
            let dismissed = show_live.outage.dismissed_key.get();
            show_live.outage.background_jobs.with(|jobs| {
                resolve_background_job_banner(status, jobs, waiting, None, dismissed.as_deref()).is_some()
            })
        },
        move || background_job_banner_loader(shell, id, live.clone()),
    )
}

pub(super) fn error_bar(error: Signal<Option<String>>, outage: OutageSignals) -> impl IntoElement {
    dynamic(move || {
        let msg = error.get()?;
        // Avoid showing the same provider outage twice when `outage_bar` is already displaying it.
        if let Some(sig) = outage.session_notice.get() {
            let session_key = format!("session:{:?}:{}", sig.kind, sig.title);
            let dismissed = outage
                .dismissed_key
                .with(|k| k.as_deref() == Some(session_key.as_str()));
            if !dismissed && outage::classify_error_text(&msg).is_some() {
                return None;
            }
        }
        Some(
            view()
                .w_full()
                .rounded(px(RADIUS))
                .px_3()
                .py_2()
                .bg(mix(0xf87171, 0x27272a, 0.3))
                .child(
                    text(msg)
                        .font_family(terminals::font_family())
                        .text_size(px(11.0))
                        .line_height(px(18.0))
                        .text_color(rgb(FG)),
                ),
        )
    })
}
