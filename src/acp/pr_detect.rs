use super::*;

/// Returns `true` if `text` contains a GitHub (or GitHub Enterprise) pull
/// request URL such as `https://github.com/owner/repo/pull/42`.
pub(crate) fn contains_github_pr_url(text: &str) -> bool {
    let mut rest = text;
    while let Some(pos) = rest.find("/pull/") {
        let before = &rest[..pos];
        let after = &rest[pos + "/pull/".len()..];
        let digits_len = after.bytes().take_while(u8::is_ascii_digit).count();
        let valid_num = digits_len > 0
            && after
                .as_bytes()
                .get(digits_len)
                .is_none_or(|b| !b.is_ascii_alphanumeric() && *b != b'_' && *b != b'-');
        if valid_num {
            let url_start = before
                .rfind(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | '<' | '>' | '(' | ')' | '[' | ']' | '`' | '{' | '}' | ',')
                })
                .map_or(0, |i| i + 1);
            let prefix = &before[url_start..];
            if let Some(after_scheme) = prefix.strip_prefix("https://").or_else(|| prefix.strip_prefix("http://")) {
                let mut segs = after_scheme.split('/');
                let host = segs.next().unwrap_or("");
                let owner = segs.next().unwrap_or("");
                let repo = segs.next().unwrap_or("");
                if !host.is_empty() && !owner.is_empty() && !repo.is_empty() && segs.next().is_none() {
                    return true;
                }
            }
        }
        rest = &rest[pos + "/pull/".len()..];
    }
    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ShellPrKind {
    None,
    ReadOnly,
    Mutates,
}

pub(super) fn split_shell_segments(input: &str) -> Vec<Vec<String>> {
    let mut segments: Vec<Vec<String>> = Vec::new();
    let mut words: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    let mut in_token = false;

    let flush_word = |words: &mut Vec<String>, cur: &mut String, in_token: &mut bool| {
        if *in_token {
            words.push(std::mem::take(cur));
            *in_token = false;
        }
    };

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
            ';' | '|' | '&' | '\n' if quote.is_none() => {
                flush_word(&mut words, &mut cur, &mut in_token);
                if !words.is_empty() {
                    segments.push(std::mem::take(&mut words));
                }
            }
            c if c.is_whitespace() && quote.is_none() => {
                flush_word(&mut words, &mut cur, &mut in_token);
            }
            _ => {
                cur.push(c);
                in_token = true;
            }
        }
    }
    flush_word(&mut words, &mut cur, &mut in_token);
    if !words.is_empty() {
        segments.push(words);
    }
    segments
}

pub(super) fn is_env_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_ascii_alphabetic() || c == '_')
        && chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

pub(super) fn api_path_targets_pulls(arg: &str) -> bool {
    let path = arg.split(['?', '#']).next().unwrap_or(arg).trim_end_matches('/');
    path.ends_with("/pulls")
}

pub(super) fn api_is_explicit_get(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "-X" || a == "--method" {
            if args.get(i + 1).is_some_and(|v| v.eq_ignore_ascii_case("GET")) {
                return true;
            }
            i += 2;
            continue;
        }
        if let Some(v) = a.strip_prefix("-X").filter(|s| !s.is_empty()).or_else(|| a.strip_prefix("--method=")) {
            if v.eq_ignore_ascii_case("GET") {
                return true;
            }
        }
        i += 1;
    }
    false
}

pub(super) fn classify_shell_pr_command_depth(cmd: &str, depth: u8) -> ShellPrKind {
    if depth > 3 {
        return ShellPrKind::None;
    }
    let mut saw_read_only = false;
    for seg in split_shell_segments(cmd) {
        let mut idx = 0;
        while idx < seg.len() {
            let w = seg[idx].as_str();
            if is_env_assignment(w) || matches!(w, "env" | "command" | "exec" | "nohup" | "time") {
                idx += 1;
                continue;
            }
            break;
        }
        let Some(prog) = seg.get(idx) else {
            continue;
        };
        let bin = harness_key(prog);
        let rest = &seg[idx + 1..];
        match bin.as_str() {
            "sh" | "bash" | "zsh" => {
                let mut i = 0;
                while i < rest.len() {
                    let a = rest[i].as_str();
                    if a.starts_with('-') && a.contains('c') && !a.starts_with("--") {
                        if let Some(script) = rest.get(i + 1) {
                            match classify_shell_pr_command_depth(script, depth + 1) {
                                ShellPrKind::Mutates => return ShellPrKind::Mutates,
                                ShellPrKind::ReadOnly => saw_read_only = true,
                                ShellPrKind::None => {}
                            }
                        }
                        break;
                    }
                    i += 1;
                }
            }
            "hub" => {
                if rest.iter().find(|a| !a.starts_with('-')).map(String::as_str) == Some("pull-request") {
                    return ShellPrKind::Mutates;
                }
            }
            "gh" => {
                let mut i = 0;
                while i < rest.len() {
                    let a = rest[i].as_str();
                    if a == "-R" || a == "--repo" {
                        i += 2;
                        continue;
                    }
                    if a.starts_with('-') {
                        i += 1;
                        continue;
                    }
                    break;
                }
                let Some(sub) = rest.get(i).map(String::as_str) else {
                    continue;
                };
                let sub_args = &rest[i + 1..];
                if sub == "pr" {
                    let mut j = 0;
                    while j < sub_args.len() {
                        let a = sub_args[j].as_str();
                        if a == "-R" || a == "--repo" {
                            j += 2;
                            continue;
                        }
                        if a.starts_with('-') {
                            j += 1;
                            continue;
                        }
                        break;
                    }
                    match sub_args.get(j).map(String::as_str) {
                        Some("create" | "ready" | "merge" | "close" | "reopen" | "edit") => {
                            return ShellPrKind::Mutates;
                        }
                        Some("view" | "list" | "status" | "checks" | "diff" | "checkout") => {
                            saw_read_only = true;
                        }
                        _ => {}
                    }
                } else if sub == "api" && sub_args.iter().any(|a| api_path_targets_pulls(a)) {
                    if api_is_explicit_get(sub_args) {
                        saw_read_only = true;
                    } else {
                        return ShellPrKind::Mutates;
                    }
                }
            }
            _ => {}
        }
    }
    if saw_read_only { ShellPrKind::ReadOnly } else { ShellPrKind::None }
}

/// Returns `true` if `cmd` invokes a PR-creating or PR-mutating CLI command
/// (`gh pr create`, `gh pr ready`, `gh pr merge`, `hub pull-request`, etc.).
#[cfg(test)]
pub(crate) fn command_mutates_pr(cmd: &str) -> bool {
    classify_shell_pr_command_depth(cmd, 0) == ShellPrKind::Mutates
}

pub(super) fn strip_command_title_prefix(title: &str) -> &str {
    let trimmed = title.trim();
    if let Some((prefix, rest)) = trimmed.split_once(':') {
        let p = prefix.trim().to_ascii_lowercase();
        if matches!(p.as_str(), "bash" | "sh" | "zsh" | "shell" | "run_command" | "execute" | "exec" | "run" | "running") {
            return rest.trim();
        }
    }
    for prefix in ["run ", "running ", "exec ", "execute "] {
        if trimmed.len() > prefix.len() && trimmed[..prefix.len()].eq_ignore_ascii_case(prefix) {
            return trimmed[prefix.len()..].trim();
        }
    }
    trimmed
}

pub(super) fn identifier_tokens(name: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut prev_lower = false;
    for c in name.chars() {
        if !c.is_ascii_alphanumeric() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            prev_lower = false;
            continue;
        }
        if c.is_ascii_uppercase() && prev_lower && !cur.is_empty() {
            tokens.push(std::mem::take(&mut cur));
        }
        prev_lower = c.is_ascii_lowercase() || c.is_ascii_digit();
        cur.push(c.to_ascii_lowercase());
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

pub(super) fn local_tool_segment(name: &str) -> &str {
    let tail = name.rsplit("__").next().unwrap_or(name);
    let tail = tail.rsplit(':').next().unwrap_or(tail);
    tail.rsplit('/').next().unwrap_or(tail)
}

/// Returns `true` if a tool's identifier names a PR creation or mutation tool
/// (e.g. `create_pull_request`, `mcp__github__create_pull_request`, `open_pr`).
pub(crate) fn is_pr_tool_name(name: &str) -> bool {
    let tokens = identifier_tokens(local_tool_segment(name));
    if tokens.is_empty() {
        return false;
    }
    if matches!(
        tokens[0].as_str(),
        "get" | "list" | "fetch" | "view" | "read" | "search" | "find" | "show" | "check" | "describe" | "lookup"
    ) {
        return false;
    }
    let has_verb = tokens.iter().any(|t| {
        matches!(
            t.as_str(),
            "create" | "open" | "submit" | "make" | "new" | "merge" | "close" | "reopen" | "update" | "edit" | "ready"
        )
    });
    if !has_verb {
        return false;
    }
    let has_pr_noun = tokens.iter().any(|t| matches!(t.as_str(), "pr" | "pullrequest" | "mergerequest"))
        || tokens.windows(2).any(|w| {
            matches!(
                (w[0].as_str(), w[1].as_str()),
                ("pull", "request" | "requests") | ("merge", "request" | "requests")
            )
        });
    has_pr_noun
}

pub(super) fn is_read_only_mcp_tool_name(name: &str) -> bool {
    let tokens = identifier_tokens(local_tool_segment(name));
    tokens.first().is_some_and(|t| {
        matches!(
            t.as_str(),
            "get" | "list" | "fetch" | "view" | "read" | "search" | "find" | "show" | "check" | "describe" | "lookup"
        )
    })
}

pub(super) fn extract_shell_commands(raw_input: Option<&Value>, title: &str) -> Vec<String> {
    let mut cmds = Vec::new();
    let stripped_title = strip_command_title_prefix(title);
    if !stripped_title.is_empty() {
        cmds.push(stripped_title.to_owned());
    }
    match raw_input {
        Some(Value::String(s)) if !s.trim().is_empty() => cmds.push(s.clone()),
        Some(Value::Object(map)) => {
            for key in ["CommandLine", "command", "cmd", "script", "bash", "shell", "input"] {
                if let Some(s) = map.get(key).and_then(Value::as_str).filter(|s| !s.trim().is_empty()) {
                    cmds.push(s.to_owned());
                }
            }
            if let Some(args) = map.get("args").and_then(Value::as_array) {
                let parts: Vec<&str> = args.iter().filter_map(Value::as_str).collect();
                if !parts.is_empty() {
                    let mut joined = String::new();
                    if let Some(prog) = map
                        .get("program")
                        .or_else(|| map.get("binary"))
                        .or_else(|| map.get("executable"))
                        .and_then(Value::as_str)
                    {
                        joined.push_str(prog);
                        joined.push(' ');
                    }
                    joined.push_str(&parts.join(" "));
                    cmds.push(joined);
                }
            }
        }
        _ => {}
    }
    cmds
}

/// Returns `true` when a completed ACP tool call appears to have created or
/// mutated a pull request (by tool name, shell command, or PR URL in output).
pub(crate) fn tool_indicates_pr_change(
    name: Option<&str>,
    kind: Option<&str>,
    title: &str,
    raw_input: Option<&Value>,
    output: &str,
) -> bool {
    if name.is_some_and(is_pr_tool_name) {
        return true;
    }
    let cmds = extract_shell_commands(raw_input, title);
    let mut saw_read_only_cmd = false;
    for cmd in &cmds {
        match classify_shell_pr_command_depth(cmd, 0) {
            ShellPrKind::Mutates => return true,
            ShellPrKind::ReadOnly => saw_read_only_cmd = true,
            ShellPrKind::None => {}
        }
    }
    if contains_github_pr_url(output) {
        let icon = crate::icons::ToolIcon::resolve(name, kind, title);
        let can_create_pr = matches!(
            icon,
            crate::icons::ToolIcon::Bash
                | crate::icons::ToolIcon::Eval
                | crate::icons::ToolIcon::Task
                | crate::icons::ToolIcon::Mcp
                | crate::icons::ToolIcon::Web
                | crate::icons::ToolIcon::Other
        );
        if !can_create_pr {
            return false;
        }
        if icon == crate::icons::ToolIcon::Mcp && name.is_some_and(is_read_only_mcp_tool_name) {
            return false;
        }
        if saw_read_only_cmd {
            return false;
        }
        return true;
    }
    false
}

/// Extracts an explicit working directory from a tool call's `rawInput`, if set.
pub(crate) fn tool_raw_input_cwd(raw_input: Option<&Value>) -> Option<String> {
    let map = raw_input?.as_object()?;
    for key in ["cwd", "Cwd", "workdir", "WorkDir", "working_directory", "workingDirectory", "directory"] {
        if let Some(raw) = map.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
            let clean = if raw.len() > 1 { raw.trim_end_matches('/') } else { raw };
            return Some(clean.to_owned());
        }
    }
    None
}


