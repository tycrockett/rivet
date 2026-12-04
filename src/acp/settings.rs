use super::*;

/// Normalizes a binary path or harness name to a canonical lowercase key
/// used for per-harness settings such as `acpModes`.
pub fn harness_key(program: &str) -> String {
    let trimmed = program.trim();
    Path::new(trimmed)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| trimmed.to_owned())
        .to_lowercase()
}

/// `settings.acpCommand` as configured by the user, or `None` when unset/blank.
pub fn default_command_of(s: &Settings) -> Option<String> {
    s.extra
        .get(ACP_COMMAND_KEY)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_owned)
}

pub fn default_command_setting(shell: Shell) -> Option<String> {
    shell.settings.with_untracked(default_command_of)
}

/// Persists `settings.acpCommand` (blank removes it, restoring the `omp acp` default).
pub fn set_default_command(shell: Shell, command: &str) {
    let command = command.trim();
    if default_command_setting(shell).as_deref().unwrap_or("") == command {
        return;
    }
    shell.update_settings(|s| {
        if command.is_empty() {
            s.extra.remove(ACP_COMMAND_KEY);
        } else {
            s.extra.insert(ACP_COMMAND_KEY.into(), command.into());
        }
    });
}

/// Configured per-harness launch arguments (`settings.acpArgs`), keyed by
/// lowercase binary name (e.g. `"rho" => "--mode rpc"`, `"agy" => "acp --sandbox"`).
pub fn default_args_of(s: &Settings) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(map) = s.extra.get(ACP_ARGS_KEY).and_then(Value::as_object) else {
        return out;
    };
    for (k, v) in map {
        let key = harness_key(k);
        let Some(args) = v.as_str().map(str::trim).filter(|a| !a.is_empty()) else {
            continue;
        };
        if !key.is_empty() {
            out.insert(key, args.to_owned());
        }
    }
    out
}

/// Sets or clears (`None` / blank) the default launch arguments for `harness` in `settings.acpArgs`.
pub fn set_default_args(shell: Shell, harness: &str, args: Option<&str>) {
    let key = harness_key(harness);
    if key.is_empty() {
        return;
    }
    let cleaned = args.map(str::trim).filter(|a| !a.is_empty()).map(str::to_owned);
    shell.update_settings(|s| {
        let mut all = default_args_of(s);
        match &cleaned {
            Some(a) => {
                all.insert(key.clone(), a.clone());
            }
            None => {
                all.remove(&key);
            }
        }
        if all.is_empty() {
            s.extra.remove(ACP_ARGS_KEY);
        } else {
            let obj = all.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
            s.extra.insert(ACP_ARGS_KEY.into(), Value::Object(obj));
        }
    });
}

/// Configured per-harness default ACP modes (`settings.acpModes`), keyed by
/// lowercase binary name (e.g. `"agy" => "auto"`).
pub fn default_modes_of(s: &Settings) -> BTreeMap<String, String> {
    let mut out = BTreeMap::new();
    let Some(map) = s.extra.get(ACP_MODES_KEY).and_then(Value::as_object) else {
        return out;
    };
    for (k, v) in map {
        let key = harness_key(k);
        let Some(mode) = v.as_str().map(str::trim).filter(|m| !m.is_empty()) else {
            continue;
        };
        if !key.is_empty() {
            out.insert(key, mode.to_owned());
        }
    }
    out
}

pub fn default_mode_for(s: &Settings, harness: &str) -> Option<String> {
    let key = harness_key(harness);
    if key.is_empty() {
        return None;
    }
    default_modes_of(s).remove(&key)
}

/// Sets or clears (`None` / blank) the default ACP mode for `harness` in `settings.acpModes`.
pub fn set_default_mode(shell: Shell, harness: &str, mode_id: Option<&str>) {
    let key = harness_key(harness);
    if key.is_empty() {
        return;
    }
    let cleaned = mode_id.map(str::trim).filter(|m| !m.is_empty()).map(str::to_owned);
    shell.update_settings(|s| {
        let mut modes = default_modes_of(s);
        match &cleaned {
            Some(m) => {
                modes.insert(key.clone(), m.clone());
            }
            None => {
                modes.remove(&key);
            }
        }
        if modes.is_empty() {
            s.extra.remove(ACP_MODES_KEY);
        } else {
            let obj = modes.into_iter().map(|(k, v)| (k, Value::String(v))).collect();
            s.extra.insert(ACP_MODES_KEY.into(), Value::Object(obj));
        }
    });
}

/// Splits a shell-style command string on whitespace, honoring single/double
/// quotes and backslash escapes without altering short flags.
pub fn split_shell_words(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    let mut in_token = false;
    while let Some(c) = chars.next() {
        match c {
            '\\' if quote != Some('\'') => {
                if let Some(next) = chars.next() {
                    cur.push(next);
                    in_token = true;
                }
            }
            '\'' | '"' => match quote {
                None => {
                    quote = Some(c);
                    in_token = true;
                }
                Some(q) if q == c => quote = None,
                Some(_) => {
                    cur.push(c);
                    in_token = true;
                }
            },
            c if c.is_whitespace() && quote.is_none() => {
                if in_token {
                    out.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            _ => {
                cur.push(c);
                in_token = true;
            }
        }
    }
    if in_token {
        out.push(cur);
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Protocol {
    Acp,
    RhoRpc,
    ClaudeStreamJson,
}

pub(super) const CLAUDE_STREAM_JSON_ARGS: &[&str] = &[
    "--print",
    "--input-format",
    "stream-json",
    "--output-format",
    "stream-json",
    "--verbose",
    "--include-partial-messages",
    "--permission-prompt-tool",
    "stdio",
];

pub(super) fn claude_stream_json_default_args() -> Vec<String> {
    CLAUDE_STREAM_JSON_ARGS.iter().map(|s| (*s).to_owned()).collect()
}

pub(super) fn has_mode_flag(args: &[String]) -> bool {
    args.iter().any(|a| a == "--mode" || a.starts_with("--mode="))
}

pub(super) fn is_rpc_mode_invocation(args: &[String]) -> bool {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if arg == "--mode=rpc" {
            return true;
        }
        if arg == "--mode" && iter.next().map(String::as_str) == Some("rpc") {
            return true;
        }
    }
    false
}

pub(super) fn has_flag_value(args: &[String], flag: &str, value: &str) -> bool {
    let prefix = format!("{flag}=");
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        if let Some(v) = arg.strip_prefix(&prefix) {
            if v == value {
                return true;
            }
        } else if arg == flag && iter.next().map(String::as_str) == Some(value) {
            return true;
        }
    }
    false
}

pub(super) fn has_claude_format_flag(args: &[String]) -> bool {
    args.iter().any(|a| {
        a == "--input-format"
            || a.starts_with("--input-format=")
            || a == "--output-format"
            || a.starts_with("--output-format=")
    })
}

pub(super) fn is_claude_stream_json_invocation(args: &[String]) -> bool {
    has_flag_value(args, "--input-format", "stream-json") && has_flag_value(args, "--output-format", "stream-json")
}

pub(super) fn help_has_claude_stream_json(help: &str) -> bool {
    help.contains("--input-format") && help.contains("--output-format") && help.contains("stream-json")
}

pub(super) fn has_word_ci(haystack: &str, needle: &str) -> bool {
    haystack
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '-')
        .any(|w| w.eq_ignore_ascii_case(needle))
}

pub(super) fn help_has_acp_support(help: &str) -> bool {
    let lines: Vec<&str> = help.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if let Some(first) = trimmed.split_whitespace().next() {
            if first.trim_end_matches([',', ':']) == "acp" {
                return true;
            }
        }
        if trimmed.contains("--mode") {
            let window = lines[i..lines.len().min(i + 3)].join(" ");
            if has_word_ci(&window, "acp") {
                return true;
            }
        }
    }
    false
}

pub(super) fn help_has_rpc_mode(help: &str) -> bool {
    let lines: Vec<&str> = help.lines().collect();
    for (i, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.contains("--mode") {
            let window = lines[i..lines.len().min(i + 3)].join(" ");
            if has_word_ci(&window, "rpc") {
                return true;
            }
        }
    }
    false
}

/// Infers default agent launch args from `<bin> --help`: prefers `acp` when the
/// binary advertises an `acp` subcommand or `--mode acp`, then Claude Code's
/// bidirectional `stream-json` SDK protocol (`--input-format` + `--output-format`
/// `stream-json`), then `--mode rpc` if `--mode` lists `rpc`, returning `None`
/// when `--help` does not advertise any (callers fall back to `["acp"]` for bare `<bin>`).
pub(super) fn detect_default_args_from_help_opt(help: &str) -> Option<Vec<String>> {
    if help_has_acp_support(help) {
        Some(vec!["acp".to_owned()])
    } else if help_has_claude_stream_json(help) {
        Some(claude_stream_json_default_args())
    } else if help_has_rpc_mode(help) {
        Some(vec!["--mode".to_owned(), "rpc".to_owned()])
    } else {
        None
    }
}

#[cfg(test)]
pub(super) fn detect_default_args_from_help(help: &str) -> Vec<String> {
    detect_default_args_from_help_opt(help).unwrap_or_else(|| vec!["acp".to_owned()])
}


/// Resolves `/rivet` / `/r` arguments using both `settings.acpCommand` and
/// per-harness `settings.acpArgs`, falling back to `--help` auto-detection
/// (`acp` vs `--mode rpc`) when a harness has no explicit override.
pub fn parse_command_with_settings(args: &[String], settings: &Settings) -> CommandSpec {
    let default_cmd = default_command_of(settings);
    let harness_args = default_args_of(settings);
    parse_command_inner(args, default_cmd.as_deref(), &harness_args, detect_default_args_for_program)
}

/// Resolves `/rivet` / `/r` arguments into an agent invocation:
/// - empty → `default_cmd` (or `omp acp` when unset)
/// - single word `<bin>` → configured `acpArgs` or auto-detected (`acp` / `--mode rpc`)
/// - `<bin> --flags...` when `bin` has configured `acpArgs` or known `--help` mode → `<default_args...> --flags...`
/// - multiple words `<bin> <args...>` → verbatim
#[cfg(test)]
pub fn parse_command_with_default(args: &[String], default_cmd: Option<&str>) -> CommandSpec {
    parse_command_inner(args, default_cmd, &BTreeMap::new(), detect_default_args_for_program)
}

pub(super) fn parse_command_inner(
    args: &[String],
    default_cmd: Option<&str>,
    harness_args: &BTreeMap<String, String>,
    probe: impl Fn(&str) -> Option<Vec<String>>,
) -> CommandSpec {
    let fallback_words: Vec<String>;
    let effective: &[String] = if args.is_empty() {
        fallback_words = default_cmd.map(split_shell_words).unwrap_or_default();
        &fallback_words
    } else {
        args
    };
    let resolve_known_default_args = |bin: &str| -> Option<Vec<String>> {
        let key = harness_key(bin);
        if let Some(configured) = harness_args.get(&key) {
            let words = split_shell_words(configured);
            if !words.is_empty() {
                return Some(words);
            }
        }
        probe(bin)
    };
    let (program, cmd_args) = match effective {
        [] => ("omp".to_owned(), vec!["acp".to_owned()]),
        [bin] => (bin.clone(), resolve_known_default_args(bin).unwrap_or_else(|| vec!["acp".to_owned()])),
        [bin, rest @ ..]
            if rest.first().is_some_and(|a| a.starts_with('-'))
                && !has_mode_flag(rest)
                && !has_claude_format_flag(rest) =>
        {
            if let Some(mut full) = resolve_known_default_args(bin) {
                full.extend_from_slice(rest);
                (bin.clone(), full)
            } else {
                (bin.clone(), rest.to_vec())
            }
        }
        [bin, rest @ ..] => (bin.clone(), rest.to_vec()),
    };
    let label = Path::new(&program)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| program.clone());
    let display = if cmd_args.is_empty() {
        label.clone()
    } else if cmd_args.len() >= CLAUDE_STREAM_JSON_ARGS.len()
        && cmd_args[..CLAUDE_STREAM_JSON_ARGS.len()]
            .iter()
            .map(String::as_str)
            .eq(CLAUDE_STREAM_JSON_ARGS.iter().copied())
    {
        let extra = &cmd_args[CLAUDE_STREAM_JSON_ARGS.len()..];
        if extra.is_empty() {
            format!("{label} stream-json")
        } else {
            format!("{label} stream-json {}", extra.join(" "))
        }
    } else {
        format!("{label} {}", cmd_args.join(" "))
    };
    CommandSpec { program, args: cmd_args, label, display }
}

