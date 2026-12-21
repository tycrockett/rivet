//! Provider outage detection, status-page monitoring, and ACP error/stderr
//! classification for Rivet ACP tabs.
//!
//! Combines three signals so unresponsive or failing models surface clearly:
//! 1. **Live provider status pages** (Anthropic, OpenAI, Google Cloud/Gemini)
//!    polled lazily while ACP tabs exist, plus on-demand refresh on stall/error.
//! 2. **Live ACP error & stderr classification** (529 overloaded, 502/503/504
//!    unavailable, 429 rate-limited, connection timeouts/resets, active retries).
//! 3. **Per-tab model inference** so each ACP tab highlights incidents matching
//!    its active model or harness.

use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    process::Command,
    time::Duration,
};

use nsh_core::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{git, state::Shell};

/// Cooldown between automatic on-demand status refreshes for the same provider.
const REFRESH_COOLDOWN_MS: f64 = 15_000.0;
/// Background poll cadence when a provider is currently operational or unknown.
const POLL_NORMAL_MS: f64 = 120_000.0;
/// Background poll cadence while a provider has an active outage (faster recovery detection).
const POLL_OUTAGE_MS: f64 = 60_000.0;
/// Maximum display length for extracted single-line incident/error detail text.
const MAX_DETAIL_CHARS: usize = 220;

/// Major LLM providers whose public status pages Rivet monitors for ACP tabs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Provider {
    Anthropic,
    OpenAi,
    Google,
}

impl Provider {
    pub const ALL: &'static [Provider] = &[Provider::Anthropic, Provider::OpenAi, Provider::Google];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Anthropic => "Anthropic",
            Self::OpenAi => "OpenAI",
            Self::Google => "Google",
        }
    }

    pub const fn status_url(self) -> &'static str {
        match self {
            Self::Anthropic => "https://status.claude.com",
            Self::OpenAi => "https://status.openai.com",
            Self::Google => "https://status.cloud.google.com",
        }
    }

    const fn api_url(self) -> &'static str {
        match self {
            Self::Anthropic => "https://status.claude.com/api/v2/summary.json",
            Self::OpenAi => "https://status.openai.com/api/v2/summary.json",
            Self::Google => "https://status.cloud.google.com/incidents.json",
        }
    }
}

/// Severity level for an active provider incident or session outage banner.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutageSeverity {
    Degraded,
    Major,
}

/// An active incident reported by a provider's public status page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderIncident {
    pub provider: Provider,
    /// Stable identifier used to track user dismissal for this specific incident.
    pub id: String,
    pub severity: OutageSeverity,
    pub title: String,
    pub detail: Option<String>,
    pub url: String,
}

/// Latest checked state of a provider's status page.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum ProviderCheckState {
    #[default]
    Unknown,
    Operational,
    Outage(ProviderIncident),
}

impl ProviderCheckState {
    pub fn incident(&self) -> Option<&ProviderIncident> {
        match self {
            Self::Outage(inc) => Some(inc),
            Self::Unknown | Self::Operational => None,
        }
    }
}

/// Category of outage/unavailability detected from an ACP session's error or stderr stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionOutageKind {
    Overloaded,
    ServiceUnavailable,
    RateLimited,
    ConnectionFailed,
    Retrying,
}

impl SessionOutageKind {
    pub const fn severity(self) -> OutageSeverity {
        match self {
            Self::Overloaded | Self::ServiceUnavailable | Self::ConnectionFailed => OutageSeverity::Major,
            Self::RateLimited | Self::Retrying => OutageSeverity::Degraded,
        }
    }
}

/// Structured outage/retry signal extracted from an ACP error, RPC notification, or stderr line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOutageSignal {
    pub kind: SessionOutageKind,
    pub title: String,
    pub detail: String,
    pub retrying: bool,
}

/// Infers the active LLM provider for an ACP tab.
///
/// Model name/ID takes precedence over the harness name so multi-provider
/// harnesses (`omp`, `rho`, `opencode`, `goose`, `agy`) map to whichever model
/// is currently selected.
pub fn infer_provider(
    model: Option<&str>,
    model_id: Option<&str>,
    agent_name: Option<&str>,
    harness: &str,
) -> Option<Provider> {
    for candidate in [model_id, model].into_iter().flatten() {
        if let Some(p) = provider_from_model(candidate) {
            return Some(p);
        }
    }
    for candidate in [agent_name, Some(harness)].into_iter().flatten() {
        if let Some(p) = provider_from_harness(candidate) {
            return Some(p);
        }
    }
    None
}

fn provider_from_model(raw: &str) -> Option<Provider> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if s.contains("claude")
        || s.contains("anthropic")
        || has_token(&s, "sonnet")
        || has_token(&s, "opus")
        || has_token(&s, "haiku")
    {
        return Some(Provider::Anthropic);
    }
    if s.contains("openai")
        || s.contains("chatgpt")
        || s.contains("codex")
        || has_token(&s, "gpt")
        || s.contains("gpt-")
        || s.contains("gpt4")
        || s.contains("gpt5")
        || has_token(&s, "o1")
        || has_token(&s, "o3")
        || has_token(&s, "o4")
    {
        return Some(Provider::OpenAi);
    }
    if s.contains("gemini")
        || s.contains("google")
        || s.contains("vertex")
        || s.contains("gemma")
        || has_token(&s, "palm")
    {
        return Some(Provider::Google);
    }
    None
}

fn provider_from_harness(raw: &str) -> Option<Provider> {
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return None;
    }
    if s.contains("claude") || s.contains("anthropic") {
        return Some(Provider::Anthropic);
    }
    if s.contains("codex") || s.contains("openai") {
        return Some(Provider::OpenAi);
    }
    if s.contains("gemini") || s == "agy" || s.contains("antigravity") {
        return Some(Provider::Google);
    }
    None
}

fn has_token(haystack: &str, token: &str) -> bool {
    let bytes = haystack.as_bytes();
    let tlen = token.len();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(token) {
        let abs = start + pos;
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right_idx = abs + tlen;
        let right_ok = right_idx >= bytes.len() || !bytes[right_idx].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn has_http_status(haystack: &str, code: &str) -> bool {
    if !has_token(haystack, code) {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(pos) = haystack[start..].find(code) {
        let abs = start + pos;
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right_idx = abs + code.len();
        let right_ok = right_idx >= bytes.len() || !bytes[right_idx].is_ascii_alphanumeric();
        if left_ok && right_ok {
            // Reject line/column/port/file:line numbers (e.g. `Line 503: syntax error`, `foo.rs:503`).
            let before = haystack[..abs].trim_end();
            let prev_word = before
                .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                .next()
                .unwrap_or("");
            let is_line_or_port = matches!(prev_word, "line" | "col" | "column" | "port" | "pid" | "byte" | "offset")
                || before.ends_with(".rs:")
                || before.ends_with(".ts:")
                || before.ends_with(".js:")
                || before.ends_with(".py:");
            if !is_line_or_port {
                let mut cs = abs.saturating_sub(32);
                while cs > 0 && !haystack.is_char_boundary(cs) {
                    cs -= 1;
                }
                let mut ce = (right_idx + 36).min(haystack.len());
                while ce < haystack.len() && !haystack.is_char_boundary(ce) {
                    ce += 1;
                }
                let window = &haystack[cs..ce];
                if window.contains("http")
                    || window.contains("status")
                    || window.contains("api error")
                    || window.contains("api_error")
                    || window.contains("error code")
                    || window.contains("error:")
                    || window.contains("overload")
                    || window.contains("unavailable")
                    || window.contains("gateway")
                    || window.contains("rate")
                    || window.contains("limit")
                    || window.contains("too many")
                    || window.contains("server")
                    || window.contains("retry")
                    || window.contains("response")
                    || window.contains("upstream")
                    || window.contains("request")
                {
                    return true;
                }
            }
        }
        start = abs + 1;
    }
    false
}

fn strip_ansi(s: &str) -> String {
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

fn compact_detail(raw: &str) -> String {
    let cleaned = strip_ansi(raw);
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= MAX_DETAIL_CHARS {
        return collapsed;
    }
    let mut out: String = collapsed.chars().take(MAX_DETAIL_CHARS.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Classifies an ACP error message (`TurnDone.error`, `AcpEvent::Error`, RPC error)
/// to see whether it represents a provider outage, overload, rate limit, or
/// connection/retry failure.
pub fn classify_error_text(raw: &str) -> Option<SessionOutageSignal> {
    let detail = compact_detail(raw);
    if detail.is_empty() {
        return None;
    }
    let lower = detail.to_ascii_lowercase();
    // MCP server auth/connection notices are not LLM provider outages.
    if lower.contains("mcp server")
        || lower.contains("mcp-server")
        || lower.contains("mcp_oauth")
        || lower.contains("/mcp reauth")
        || (lower.contains("www-authenticate") && lower.contains("resource_metadata"))
    {
        return None;
    }
    let retrying = lower.contains("retrying")
        || lower.contains("retry attempt")
        || lower.contains("will retry")
        || lower.contains("backing off")
        || lower.contains("backoff");

    // 1. Overloaded / capacity (HTTP 529, Anthropic overloaded_error, high demand)
    if lower.contains("overloaded_error")
        || lower.contains("overloaded")
        || lower.contains("high demand")
        || lower.contains("at capacity")
        || lower.contains("temporarily overloaded")
        || has_http_status(&lower, "529")
    {
        let title = if retrying {
            "Model overloaded (529) — retrying".to_owned()
        } else {
            "Model overloaded (529)".to_owned()
        };
        return Some(SessionOutageSignal {
            kind: SessionOutageKind::Overloaded,
            title,
            detail,
            retrying,
        });
    }

    // 2. Service unavailable / 5xx gateway / outage
    let code_5xx = ["503", "502", "504", "500"].into_iter().find(|c| has_http_status(&lower, c));
    if code_5xx.is_some()
        || lower.contains("service unavailable")
        || lower.contains("bad gateway")
        || lower.contains("gateway timeout")
        || lower.contains("internal server error")
        || lower.contains("api_error")
        || lower.contains("service outage")
        || lower.contains("temporary outage")
        || lower.contains("upstream error")
        || lower.contains("upstream connect error")
        || lower.contains("model is currently unavailable")
        || lower.contains("server had an error")
    {
        let base = match code_5xx {
            Some(c) => format!("Provider service error ({c})"),
            None => "Provider service unavailable".to_owned(),
        };
        let title = if retrying { format!("{base} — retrying") } else { base };
        return Some(SessionOutageSignal {
            kind: SessionOutageKind::ServiceUnavailable,
            title,
            detail,
            retrying,
        });
    }

    // 3. Rate limit / quota exhausted (HTTP 429)
    if has_http_status(&lower, "429")
        || lower.contains("rate_limit")
        || lower.contains("rate limit")
        || lower.contains("too many requests")
        || lower.contains("resource_exhausted")
        || lower.contains("resource exhausted")
        || lower.contains("quota exceeded")
    {
        let title = if retrying {
            "Rate limited (429) — retrying".to_owned()
        } else {
            "Rate limited (429)".to_owned()
        };
        return Some(SessionOutageSignal {
            kind: SessionOutageKind::RateLimited,
            title,
            detail,
            retrying,
        });
    }

    // 4. Network / stream / timeout failures
    if lower.contains("econnreset")
        || lower.contains("econnrefused")
        || lower.contains("etimedout")
        || lower.contains("enotfound")
        || lower.contains("eai_again")
        || lower.contains("socket hang up")
        || lower.contains("connection reset")
        || lower.contains("connection refused")
        || lower.contains("connection timed out")
        || lower.contains("request timed out")
        || lower.contains("stream disconnected")
        || lower.contains("stream closed unexpectedly")
        || lower.contains("premature close")
        || lower.contains("fetch failed")
        || lower.contains("network error")
        || lower.contains("failed to connect")
        || lower.contains("tls handshake")
    {
        let title = if retrying {
            "Connection interrupted — retrying".to_owned()
        } else {
            "Model connection interrupted".to_owned()
        };
        return Some(SessionOutageSignal {
            kind: SessionOutageKind::ConnectionFailed,
            title,
            detail,
            retrying,
        });
    }

    // 5. Explicit retry/backoff notice with API/request/model/attempt context
    if retrying
        && (lower.contains("api")
            || lower.contains("request")
            || lower.contains("model")
            || lower.contains("provider")
            || lower.contains("attempt")
            || lower.contains("in "))
    {
        return Some(SessionOutageSignal {
            kind: SessionOutageKind::Retrying,
            title: "Retrying model request".to_owned(),
            detail,
            retrying: true,
        });
    }

    None
}

/// Stricter classifier for raw subprocess `stderr` lines so routine runtime
/// warnings (deprecations, stack trace frames, debug banners) never trigger
/// false outage alerts.
pub fn classify_stderr_line(raw: &str) -> Option<SessionOutageSignal> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    // Skip JS/Rust/Python stack trace frames and common benign runtime warnings.
    if trimmed.starts_with("at ") || trimmed.starts_with("    at ") {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();
    if lower.contains("deprecationwarning") || lower.contains("experimentalwarning") {
        return None;
    }
    classify_error_text(trimmed)
}

/// Parses an Atlassian Statuspage v2 / incident.io `/api/v2/summary.json` body.
pub fn parse_statuspage_summary(provider: Provider, body: &str) -> Option<ProviderCheckState> {
    let json: Value = serde_json::from_str(body).ok()?;
    let page_url = json
        .get("page")
        .and_then(|p| p.get("url"))
        .and_then(Value::as_str)
        .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
        .unwrap_or_else(|| provider.status_url());

    // 1. Prefer active unresolved incidents (highest impact first).
    if let Some(incidents) = json.get("incidents").and_then(Value::as_array) {
        let mut best: Option<(u8, ProviderIncident)> = None;
        for inc in incidents {
            let status = inc
                .get("status")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if matches!(status.as_str(), "resolved" | "postmortem" | "completed") {
                continue;
            }
            let name = inc
                .get("name")
                .and_then(Value::as_str)
                .map(compact_detail)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| format!("{} service issue", provider.label()));
            let impact = inc
                .get("impact")
                .and_then(Value::as_str)
                .unwrap_or("minor")
                .to_ascii_lowercase();
            let (rank, severity) = match impact.as_str() {
                "critical" => (4, OutageSeverity::Major),
                "major" => (3, OutageSeverity::Major),
                "minor" => (2, OutageSeverity::Degraded),
                "maintenance" => (1, OutageSeverity::Degraded),
                _ => (1, OutageSeverity::Degraded),
            };
            let id = inc
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| name.clone());
            let detail = inc
                .get("incident_updates")
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(|u| u.get("body"))
                .and_then(Value::as_str)
                .map(compact_detail)
                .filter(|s| !s.is_empty());
            let url = inc
                .get("shortlink")
                .and_then(Value::as_str)
                .filter(|u| u.starts_with("https://") || u.starts_with("http://"))
                .unwrap_or(page_url)
                .to_owned();
            let candidate = ProviderIncident { provider, id, severity, title: name, detail, url };
            if best.as_ref().is_none_or(|(best_rank, _)| rank > *best_rank) {
                best = Some((rank, candidate));
            }
        }
        if let Some((_, incident)) = best {
            return Some(ProviderCheckState::Outage(incident));
        }
    }

    // 2. Check top-level status indicator / degraded components even if `incidents` is empty.
    let indicator = json
        .get("status")
        .and_then(|s| s.get("indicator"))
        .and_then(Value::as_str)
        .unwrap_or("none")
        .to_ascii_lowercase();
    let description = json
        .get("status")
        .and_then(|s| s.get("description"))
        .and_then(Value::as_str)
        .map(compact_detail)
        .filter(|s| !s.is_empty());

    let degraded_components: Vec<(String, String)> = json
        .get("components")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|c| {
                    let st = c.get("status")?.as_str()?.to_ascii_lowercase();
                    if st == "operational" || st.is_empty() {
                        return None;
                    }
                    let name = c.get("name")?.as_str()?.trim().to_owned();
                    (!name.is_empty()).then_some((name, st))
                })
                .collect()
        })
        .unwrap_or_default();

    if indicator != "none" && !indicator.is_empty() {
        let severity = match indicator.as_str() {
            "critical" | "major" => OutageSeverity::Major,
            _ => OutageSeverity::Degraded,
        };
        let title = description.unwrap_or_else(|| format!("{} service disruption", provider.label()));
        let detail = (!degraded_components.is_empty()).then(|| {
            let names: Vec<&str> = degraded_components.iter().take(3).map(|(n, _)| n.as_str()).collect();
            format!("Affected: {}", names.join(", "))
        });
        return Some(ProviderCheckState::Outage(ProviderIncident {
            provider,
            id: format!("status:{indicator}:{title}"),
            severity,
            title,
            detail,
            url: page_url.to_owned(),
        }));
    }

    if !degraded_components.is_empty() {
        let has_major = degraded_components.iter().any(|(_, st)| st == "major_outage");
        let names: Vec<&str> = degraded_components.iter().take(3).map(|(n, _)| n.as_str()).collect();
        let title = format!("{} component disruption", provider.label());
        return Some(ProviderCheckState::Outage(ProviderIncident {
            provider,
            id: format!("components:{}", names.join(",")),
            severity: if has_major { OutageSeverity::Major } else { OutageSeverity::Degraded },
            title,
            detail: Some(format!("Affected: {}", names.join(", "))),
            url: page_url.to_owned(),
        }));
    }

    Some(ProviderCheckState::Operational)
}

/// Parses Google Cloud Service Health `https://status.cloud.google.com/incidents.json`.
///
/// Filters to active incidents (`end` null/absent) affecting AI/Gemini/Vertex
/// or core identity/API services so unrelated cloud database/storage notices
/// don't create false alarms in Gemini ACP tabs.
pub fn parse_google_cloud_incidents(body: &str) -> Option<ProviderCheckState> {
    let items = serde_json::from_str::<Value>(body).ok()?.as_array()?.clone();
    let mut best: Option<(u8, ProviderIncident)> = None;

    for inc in items {
        let ended = inc
            .get("end")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        if ended {
            continue;
        }
        let desc = inc
            .get("external_desc")
            .and_then(Value::as_str)
            .map(compact_detail)
            .unwrap_or_default();
        let products: Vec<String> = inc
            .get("affected_products")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| p.get("title").and_then(Value::as_str).map(str::trim))
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();

        let matches_ai = products.iter().any(|p| is_google_ai_product(p)) || is_google_ai_product(&desc);
        if !matches_ai {
            continue;
        }

        let impact = inc
            .get("status_impact")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_uppercase();
        let sev_str = inc
            .get("severity")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let (rank, severity) = if impact == "SERVICE_OUTAGE" || sev_str == "high" {
            (3, OutageSeverity::Major)
        } else if impact == "SERVICE_DISRUPTION" || sev_str == "medium" {
            (2, OutageSeverity::Degraded)
        } else {
            (1, OutageSeverity::Degraded)
        };

        let title = if !desc.is_empty() {
            desc
        } else if !products.is_empty() {
            format!("{} disruption", products[0])
        } else {
            "Google AI service disruption".to_owned()
        };
        let id = inc
            .get("id")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| title.clone());
        let detail = inc
            .get("most_recent_update")
            .and_then(|u| u.get("text"))
            .and_then(Value::as_str)
            .map(compact_detail)
            .filter(|s| !s.is_empty())
            .or_else(|| (!products.is_empty()).then(|| format!("Affected: {}", products.join(", "))));
        let url = inc
            .get("uri")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|u| !u.is_empty())
            .map(|uri| {
                if uri.starts_with("https://") || uri.starts_with("http://") {
                    uri.to_owned()
                } else {
                    format!("{}/{}", Provider::Google.status_url(), uri.trim_start_matches('/'))
                }
            })
            .unwrap_or_else(|| Provider::Google.status_url().to_owned());

        let candidate = ProviderIncident {
            provider: Provider::Google,
            id,
            severity,
            title,
            detail,
            url,
        };
        if best.as_ref().is_none_or(|(best_rank, _)| rank > *best_rank) {
            best = Some((rank, candidate));
        }
    }

    match best {
        Some((_, inc)) => Some(ProviderCheckState::Outage(inc)),
        None => Some(ProviderCheckState::Operational),
    }
}

fn is_google_ai_product(raw: &str) -> bool {
    let s = raw.to_ascii_lowercase();
    s.contains("gemini")
        || s.contains("vertex")
        || s.contains("generative")
        || s.contains("ai studio")
        || s.contains("ai platform")
        || s.contains("antigravity")
        || s.contains("model garden")
        || s.contains("cloud identity")
        || s.contains("global networking")
}

/// Fetches and parses a provider's public status page via `curl`.
///
/// Returns `None` on network/timeout/parse failure so callers can retain any
/// previously known state without panicking or flashing false errors offline.
pub fn fetch_provider_status(provider: Provider) -> Option<ProviderCheckState> {
    let out = Command::new("curl")
        .args([
            "-fsSL",
            "--max-time",
            "6",
            "--connect-timeout",
            "4",
            "-H",
            "Accept: application/json",
            "-A",
            "rivet",
            provider.api_url(),
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let body = String::from_utf8(out.stdout).ok()?;
    match provider {
        Provider::Anthropic | Provider::OpenAi => parse_statuspage_summary(provider, &body),
        Provider::Google => parse_google_cloud_incidents(&body),
    }
}

thread_local! {
    static ACTIVE_MONITOR: Cell<Option<OutageMonitor>> = const { Cell::new(None) };
}

/// Shared app-level provider status poller.
#[derive(Clone, Copy)]
pub struct OutageMonitor {
    owner: Owner,
    pub statuses: Signal<HashMap<Provider, ProviderCheckState>>,
    pub checking: Signal<HashSet<Provider>>,
    last_checked_ms: Signal<HashMap<Provider, f64>>,
}

/// Creates, provides, and starts the shared provider status monitor for Rivet.
///
/// No network calls occur until at least one ACP tab is open.
pub fn provide(shell: Shell) -> OutageMonitor {
    let monitor = OutageMonitor {
        owner: Owner::current(),
        statuses: signal(HashMap::new()),
        checking: signal(HashSet::new()),
        last_checked_ms: signal(HashMap::new()),
    };
    provide_context(monitor);
    ACTIVE_MONITOR.with(|c| c.set(Some(monitor)));
    cleanup(|| {
        ACTIVE_MONITOR.with(|c| c.set(None));
    });

    // Fetch once as soon as the first ACP tab appears.
    let seeded = Cell::new(false);
    effect(move || {
        let has_agents = shell.agents.with(|a| !a.is_empty());
        if has_agents && !seeded.replace(true) {
            untracked(|| monitor.refresh_all(false));
        }
    });

    // Periodic refresh while any ACP tab is open (60s during an outage, 120s otherwise).
    set_interval(Duration::from_secs(60), move || {
        if shell.agents.with_untracked(Vec::is_empty) {
            return;
        }
        let now = nsh_core::time::unix_ms();
        for &provider in Provider::ALL {
            let has_outage = monitor
                .statuses
                .with_untracked(|m| m.get(&provider).and_then(ProviderCheckState::incident).is_some());
            let ttl = if has_outage { POLL_OUTAGE_MS } else { POLL_NORMAL_MS };
            let last = monitor
                .last_checked_ms
                .with_untracked(|m| m.get(&provider).copied().unwrap_or(0.0));
            if now - last >= ttl {
                monitor.refresh(provider, false);
            }
        }
    });

    monitor
}

/// Returns the shared [`OutageMonitor`] if mounted (gracefully `None` in headless tests).
pub fn maybe_monitor() -> Option<OutageMonitor> {
    use_context::<OutageMonitor>().or_else(|| ACTIVE_MONITOR.with(Cell::get))
}

/// Triggers an on-demand refresh for a specific provider (or all providers if `None`).
pub fn trigger_refresh(provider: Option<Provider>, force: bool) {
    let Some(monitor) = maybe_monitor() else {
        return;
    };
    match provider {
        Some(p) => monitor.refresh(p, force),
        None => monitor.refresh_all(force),
    }
}

impl OutageMonitor {
    pub fn refresh_all(self, force: bool) {
        for &p in Provider::ALL {
            self.refresh(p, force);
        }
    }

    pub fn refresh(self, provider: Provider, force: bool) {
        if self.checking.with_untracked(|c| c.contains(&provider)) {
            return;
        }
        let now = nsh_core::time::unix_ms();
        if !force {
            let last = self
                .last_checked_ms
                .with_untracked(|m| m.get(&provider).copied().unwrap_or(0.0));
            if now - last < REFRESH_COOLDOWN_MS {
                return;
            }
        }
        self.checking.update(|c| {
            c.insert(provider);
        });
        self.owner.run(|| {
            spawn(async move {
                let result = git::off_thread(move || fetch_provider_status(provider)).await;
                let checked_at = nsh_core::time::unix_ms();
                self.last_checked_ms.update(|m| {
                    m.insert(provider, checked_at);
                });
                if let Some(state) = result {
                    self.statuses.update(|m| {
                        m.insert(provider, state);
                    });
                }
                self.checking.update(|c| {
                    c.remove(&provider);
                });
            });
        });
    }

    /// Reads the tracked status for `provider` (reactively).
    pub fn state_of(self, provider: Provider) -> ProviderCheckState {
        self.statuses
            .with(|m| m.get(&provider).cloned().unwrap_or(ProviderCheckState::Unknown))
    }

    /// Returns any active incidents across all tracked providers (reactively),
    /// ordered with major outages first.
    pub fn active_incidents(self) -> Vec<ProviderIncident> {
        self.statuses.with(|m| {
            let mut out: Vec<ProviderIncident> = m
                .values()
                .filter_map(ProviderCheckState::incident)
                .cloned()
                .collect();
            out.sort_by(|a, b| b.severity.cmp(&a.severity).then_with(|| a.provider.label().cmp(b.provider.label())));
            out
        })
    }

    pub fn is_checking(self, provider: Option<Provider>) -> bool {
        self.checking.with(|c| match provider {
            Some(p) => c.contains(&p),
            None => !c.is_empty(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn infers_provider_from_model_before_harness() {
        assert_eq!(
            infer_provider(Some("Claude Sonnet 4.6"), Some("anthropic/claude-sonnet-4-6"), Some("Oh My Pi"), "omp"),
            Some(Provider::Anthropic)
        );
        assert_eq!(
            infer_provider(Some("GPT-5.4"), Some("openai/gpt-5.4"), Some("Oh My Pi"), "omp"),
            Some(Provider::OpenAi)
        );
        assert_eq!(
            infer_provider(Some("o3-mini"), None, Some("Rho"), "rho"),
            Some(Provider::OpenAi)
        );
        assert_eq!(
            infer_provider(Some("Gemini 2.5 Pro"), Some("google/gemini-2.5-pro"), Some("Antigravity"), "agy"),
            Some(Provider::Google)
        );
        // Multi-provider harness with Claude selected overrides Antigravity default.
        assert_eq!(
            infer_provider(Some("Claude Opus 4.6"), None, Some("Antigravity"), "agy"),
            Some(Provider::Anthropic)
        );
        // Falls back to harness when no model is known yet.
        assert_eq!(infer_provider(None, None, Some("Claude"), "claude-code-acp"), Some(Provider::Anthropic));
        assert_eq!(infer_provider(None, None, Some("Codex"), "codex-acp"), Some(Provider::OpenAi));
        assert_eq!(infer_provider(None, None, Some("Antigravity"), "agy"), Some(Provider::Google));
        // Unknown generic harness without a model returns None.
        assert_eq!(infer_provider(None, None, Some("Oh My Pi"), "omp"), None);
        // Avoids false token matches on `o1`/`o3`/`o4` inside normal words.
        assert_eq!(infer_provider(Some("repo1-custom"), None, Some("Custom"), "custom"), None);
    }

    #[test]
    fn parses_statuspage_summary_operational_and_active_incidents() {
        let ok_body = r#"{
            "page": { "url": "https://status.claude.com" },
            "status": { "indicator": "none", "description": "All Systems Operational" },
            "incidents": [],
            "components": [
                { "name": "Claude API", "status": "operational" }
            ]
        }"#;
        assert_eq!(
            parse_statuspage_summary(Provider::Anthropic, ok_body),
            Some(ProviderCheckState::Operational)
        );

        let incident_body = r#"{
            "page": { "url": "https://status.claude.com" },
            "status": { "indicator": "major", "description": "Partial System Outage" },
            "incidents": [
                {
                    "id": "inc_resolved",
                    "name": "Old incident",
                    "status": "resolved",
                    "impact": "critical",
                    "shortlink": "https://stspg.io/old"
                },
                {
                    "id": "inc_live",
                    "name": "Elevated errors on Claude API",
                    "status": "investigating",
                    "impact": "major",
                    "shortlink": "https://stspg.io/live",
                    "incident_updates": [
                        { "body": "We are investigating elevated 529 errors across API requests." }
                    ]
                }
            ]
        }"#;
        assert_eq!(
            parse_statuspage_summary(Provider::Anthropic, incident_body),
            Some(ProviderCheckState::Outage(ProviderIncident {
                provider: Provider::Anthropic,
                id: "inc_live".into(),
                severity: OutageSeverity::Major,
                title: "Elevated errors on Claude API".into(),
                detail: Some("We are investigating elevated 529 errors across API requests.".into()),
                url: "https://stspg.io/live".into(),
            }))
        );
    }

    #[test]
    fn parses_statuspage_degraded_component_fallback() {
        let body = r#"{
            "page": { "url": "https://status.openai.com" },
            "status": { "indicator": "minor", "description": "Partially Degraded Service" },
            "incidents": [],
            "components": [
                { "name": "API", "status": "degraded_performance" },
                { "name": "ChatGPT", "status": "operational" }
            ]
        }"#;
        let parsed = parse_statuspage_summary(Provider::OpenAi, body).unwrap();
        let inc = parsed.incident().expect("expected outage");
        assert_eq!(inc.provider, Provider::OpenAi);
        assert_eq!(inc.severity, OutageSeverity::Degraded);
        assert_eq!(inc.title, "Partially Degraded Service");
        assert_eq!(inc.detail.as_deref(), Some("Affected: API"));
        assert_eq!(inc.url, "https://status.openai.com");
    }

    #[test]
    fn parses_google_cloud_incidents_and_filters_to_ai_services() {
        let body = r#"[
            {
                "id": "inc_bq",
                "external_desc": "BigQuery latency in europe-west1",
                "uri": "incidents/bq",
                "end": null,
                "severity": "high",
                "status_impact": "SERVICE_OUTAGE",
                "affected_products": [{ "title": "Google BigQuery" }]
            },
            {
                "id": "inc_old_gemini",
                "external_desc": "Resolved Gemini issue",
                "uri": "incidents/old",
                "end": "2026-12-01T00:00:00Z",
                "severity": "high",
                "status_impact": "SERVICE_OUTAGE",
                "affected_products": [{ "title": "Vertex AI" }]
            },
            {
                "id": "inc_gemini",
                "external_desc": "Elevated 503 errors on Gemini API",
                "uri": "incidents/gem123",
                "end": null,
                "severity": "high",
                "status_impact": "SERVICE_OUTAGE",
                "affected_products": [{ "title": "Vertex AI" }],
                "most_recent_update": { "text": "Engineering is mitigating elevated error rates." }
            }
        ]"#;
        assert_eq!(
            parse_google_cloud_incidents(body),
            Some(ProviderCheckState::Outage(ProviderIncident {
                provider: Provider::Google,
                id: "inc_gemini".into(),
                severity: OutageSeverity::Major,
                title: "Elevated 503 errors on Gemini API".into(),
                detail: Some("Engineering is mitigating elevated error rates.".into()),
                url: "https://status.cloud.google.com/incidents/gem123".into(),
            }))
        );

        let unrelated_only = r#"[{
            "id": "inc_bq",
            "external_desc": "BigQuery latency",
            "end": null,
            "affected_products": [{ "title": "Google BigQuery" }]
        }]"#;
        assert_eq!(parse_google_cloud_incidents(unrelated_only), Some(ProviderCheckState::Operational));
    }

    #[test]
    fn classifies_outage_errors_and_avoids_stderr_false_positives() {
        let overloaded = classify_error_text("API Error: 529 {\"type\":\"overloaded_error\",\"message\":\"Overloaded\"}")
            .expect("should classify 529");
        assert_eq!(overloaded.kind, SessionOutageKind::Overloaded);
        assert_eq!(overloaded.title, "Model overloaded (529)");

        let retry_503 = classify_stderr_line("\x1b[33mWARN\x1b[0m HTTP 503 Service Unavailable, retrying in 4s...")
            .expect("should classify 503 retry");
        assert_eq!(retry_503.kind, SessionOutageKind::ServiceUnavailable);
        assert!(retry_503.retrying);
        assert_eq!(retry_503.title, "Provider service error (503) — retrying");

        let rate = classify_error_text("429 Too Many Requests: rate limit exceeded").expect("should classify 429");
        assert_eq!(rate.kind, SessionOutageKind::RateLimited);

        let conn = classify_error_text("TypeError: fetch failed (ECONNRESET)").expect("should classify network error");
        assert_eq!(conn.kind, SessionOutageKind::ConnectionFailed);

        // Normal errors / stderr noise should NOT classify as provider outages.
        assert_eq!(classify_error_text("File not found: src/foo.rs"), None);
        assert_eq!(classify_error_text("Line 503: syntax error"), None);
        assert_eq!(
            classify_error_text(
                "MCP server \"benefits_internal\" failed to connect: HTTP 401: {\"error\": \"invalid_token\"} [WWW-Authenticate: Bearer resource_metadata=\"https://benefits-internal-mcp-952583895036.us-west3.run.app/.well-known/oauth-protected-resource\"]. Its tools are unavailable until it is reauthorized (/mcp reauth benefits_internal) or the client restarts the session."
            ),
            None
        );
        assert_eq!(classify_stderr_line("    at handleRequest (/app/index.js:503:12)"), None);
        assert_eq!(
            classify_stderr_line("(node:1234) [DEP0040] DeprecationWarning: punycode"),
            None
        );
    }
}
