use super::*;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum UsageKind {
    /// Authoritative context-window occupancy (ACP `usage_update`, explicit
    /// `used` / `contextUsed` / `contextTokens`, or `context_percent` + window).
    Context,
    /// Per-turn or per-call token metrics (`PromptResponse.usage` `totalTokens`
    /// or `input + output + cache + thought`). Used only as a fallback when no
    /// authoritative context-window update has been reported for the session.
    TurnFallback,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ParsedUsage {
    pub(super) used: Option<u64>,
    pub(super) size: Option<u64>,
    pub(super) kind: UsageKind,
}


pub(super) const CONTEXT_SIZE_KEYS: &[&str] = &[
    "size",
    "contextWindow",
    "context_window",
    "contextSize",
    "context_size",
    "contextWindowSize",
    "context_window_size",
    "maxContextTokens",
    "max_context_tokens",
    "contextLimit",
    "context_limit",
    "windowSize",
    "window_size",
];

pub(super) const EXPLICIT_CONTEXT_SIZE_KEYS: &[&str] = &[
    "contextWindow",
    "context_window",
    "contextSize",
    "context_size",
    "contextWindowSize",
    "context_window_size",
    "maxContextTokens",
    "max_context_tokens",
    "contextLimit",
    "context_limit",
    "windowSize",
    "window_size",
];

pub(super) const CONTEXT_USED_KEYS: &[&str] = &[
    "used",
    "usedTokens",
    "used_tokens",
    "contextUsed",
    "context_used",
    "contextTokens",
    "context_tokens",
];

pub(super) fn json_u64(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<u64> {
    for &key in keys {
        if let Some(v) = obj.get(key) {
            if let Some(n) = v.as_u64() {
                return Some(n);
            }
            if let Some(f) = v.as_f64() {
                if f.is_finite() && f >= 0.0 {
                    return Some(f.round() as u64);
                }
            }
        }
    }
    None
}

pub(super) fn json_f64(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<f64> {
    for &key in keys {
        if let Some(f) = obj.get(key).and_then(Value::as_f64) {
            if f.is_finite() && f >= 0.0 {
                return Some(f);
            }
        }
    }
    None
}

pub(super) fn extract_parsed_usage_from_obj(
    obj: &serde_json::Map<String, Value>,
    fallback_size: Option<u64>,
    allow_bare_size: bool,
) -> Option<ParsedUsage> {
    let size_keys = if allow_bare_size { CONTEXT_SIZE_KEYS } else { EXPLICIT_CONTEXT_SIZE_KEYS };
    let size = json_u64(obj, size_keys).filter(|&s| s > 0);
    if let Some(used) = json_u64(obj, CONTEXT_USED_KEYS) {
        return Some(ParsedUsage { used: Some(used), size, kind: UsageKind::Context });
    }
    if let Some(pct) = json_f64(obj, &["contextPercent", "context_percent"]) {
        if let Some(cap) = size.or(fallback_size) {
            let used = ((pct / 100.0) * cap as f64).round() as u64;
            return Some(ParsedUsage { used: Some(used), size: Some(cap), kind: UsageKind::Context });
        }
    }
    let total = json_u64(obj, &["totalTokens", "total_tokens"]);
    let fallback_used = total.or_else(|| {
        let input = json_u64(obj, &["inputTokens", "input_tokens", "promptTokens", "prompt_tokens", "input"]);
        let output = json_u64(obj, &["outputTokens", "output_tokens", "completionTokens", "completion_tokens", "output"]);
        let cached_read = json_u64(
            obj,
            &[
                "cachedReadTokens",
                "cached_read_tokens",
                "cacheReadTokens",
                "cache_read_tokens",
                "cacheReadInputTokens",
                "cache_read_input_tokens",
                "cacheRead",
                "cache_read",
            ],
        );
        let cached_write = json_u64(
            obj,
            &[
                "cachedWriteTokens",
                "cached_write_tokens",
                "cacheWriteTokens",
                "cache_write_tokens",
                "cacheCreationInputTokens",
                "cache_creation_input_tokens",
                "cacheWrite",
                "cache_write",
            ],
        );
        let thought = json_u64(obj, &["thoughtTokens", "thought_tokens", "reasoningTokens", "reasoning_tokens"]);
        if input.is_some() || output.is_some() || cached_read.is_some() || cached_write.is_some() || thought.is_some() {
            Some(
                input
                    .unwrap_or(0)
                    .saturating_add(output.unwrap_or(0))
                    .saturating_add(cached_read.unwrap_or(0))
                    .saturating_add(cached_write.unwrap_or(0))
                    .saturating_add(thought.unwrap_or(0)),
            )
        } else {
            None
        }
    });
    if let Some(used) = fallback_used {
        return Some(ParsedUsage { used: Some(used), size, kind: UsageKind::TurnFallback });
    }
    size.map(|s| ParsedUsage { used: None, size: Some(s), kind: UsageKind::Context })
}

pub(super) fn merge_parsed_usage(primary: Option<ParsedUsage>, secondary: Option<ParsedUsage>) -> Option<ParsedUsage> {
    match (primary, secondary) {
        (Some(p), Some(s)) => {
            // Prefer authoritative context occupancy over turn-level fallback.
            if p.kind == UsageKind::TurnFallback && s.kind == UsageKind::Context && s.used.is_some() {
                return Some(ParsedUsage {
                    used: s.used,
                    size: s.size.or(p.size),
                    kind: UsageKind::Context,
                });
            }
            if p.used.is_some() {
                Some(ParsedUsage {
                    used: p.used,
                    size: p.size.or(s.size),
                    kind: p.kind,
                })
            } else {
                Some(ParsedUsage {
                    used: s.used,
                    size: p.size.or(s.size),
                    kind: s.kind,
                })
            }
        }
        (Some(p), None) => Some(p),
        (None, Some(s)) => Some(s),
        (None, None) => None,
    }
}

pub(super) fn extract_nested_usage(
    value: &Value,
    extra_meta: Option<&Value>,
    fallback_size: Option<u64>,
) -> Option<ParsedUsage> {
    let mut out = None;
    if let Some(obj) = value.as_object() {
        if let Some(nested) = obj.get("usage").and_then(Value::as_object) {
            out = merge_parsed_usage(out, extract_parsed_usage_from_obj(nested, fallback_size, true));
        }
        if let Some(meta_usage) = obj.get("_meta").and_then(|m| m.get("usage")).and_then(Value::as_object) {
            out = merge_parsed_usage(out, extract_parsed_usage_from_obj(meta_usage, fallback_size, true));
        }
    }
    if let Some(meta_usage) = extra_meta.and_then(|m| m.get("usage")).and_then(Value::as_object) {
        out = merge_parsed_usage(out, extract_parsed_usage_from_obj(meta_usage, fallback_size, true));
    }
    out
}

pub(super) fn extract_usage_from_value(
    value: &Value,
    extra_meta: Option<&Value>,
    fallback_size: Option<u64>,
    prefer_top_level: bool,
    allow_bare_size_at_root: bool,
) -> Option<ParsedUsage> {
    let top = value
        .as_object()
        .and_then(|obj| extract_parsed_usage_from_obj(obj, fallback_size, allow_bare_size_at_root));
    let nested = extract_nested_usage(value, extra_meta, fallback_size);
    if prefer_top_level {
        merge_parsed_usage(top, nested)
    } else {
        merge_parsed_usage(nested, top)
    }
}

pub(super) fn extract_context_usage(value: &Value) -> Option<ContextUsage> {
    let parsed = extract_usage_from_value(value, None, None, true, true)?;
    match (parsed.used, parsed.size) {
        (Some(u), s) => Some(ContextUsage { used: u, size: s }),
        (None, Some(s)) => Some(ContextUsage { used: 0, size: Some(s) }),
        (None, None) => None,
    }
}


