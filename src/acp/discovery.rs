use super::*;

pub(super) fn probe_help_output(bin: &Path) -> Option<String> {
    let mut child = Command::new(bin)
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let err_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stderr {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let out = out_thread.join().unwrap_or_default();
    let err = err_thread.join().unwrap_or_default();
    let mut text = String::from_utf8_lossy(&out).into_owned();
    if !err.is_empty() {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(&String::from_utf8_lossy(&err));
    }
    Some(text)
}

pub(super) fn probe_binary_default_args_opt(bin: &Path) -> Option<Vec<String>> {
    static CACHE: OnceLock<Mutex<HashMap<(PathBuf, Option<SystemTime>), Option<Vec<String>>>>> = OnceLock::new();
    let mtime = std::fs::metadata(bin).and_then(|m| m.modified()).ok();
    let key = (bin.to_path_buf(), mtime);
    let cache = CACHE.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(cached) = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&key) {
        return cached.clone();
    }
    let detected = probe_help_output(bin).and_then(|help| detect_default_args_from_help_opt(&help));
    cache.lock().unwrap_or_else(|e| e.into_inner()).insert(key, detected.clone());
    detected
}

pub(super) fn probe_binary_default_args(bin: &Path) -> Vec<String> {
    if let Some(detected) = probe_binary_default_args_opt(bin) {
        return detected;
    }
    if harness_key(&bin.to_string_lossy()) == "claude" {
        return claude_stream_json_default_args();
    }
    vec!["acp".to_owned()]
}

pub(super) fn detect_default_args_for_program(program: &str) -> Option<Vec<String>> {
    if let Some(detected) = find_binary(program, None).and_then(|bin| probe_binary_default_args_opt(&bin)) {
        return Some(detected);
    }
    if harness_key(program) == "claude" {
        return Some(claude_stream_json_default_args());
    }
    None
}


pub(super) fn protocol_of(args: &[String]) -> Protocol {
    if is_claude_stream_json_invocation(args) {
        Protocol::ClaudeStreamJson
    } else if is_rpc_mode_invocation(args) {
        Protocol::RhoRpc
    } else {
        Protocol::Acp
    }
}

pub(crate) fn is_claude_harness(program: &str, args: &[String]) -> bool {
    let resolved = resolve_invocation(program, args);
    protocol_of(&resolved.args) == Protocol::ClaudeStreamJson || harness_key(program) == "claude"
}

/// `resolved.bin` + `args` in `cwd` with piped stdio, the user's login-shell
/// environment, and its own process group.
pub(super) fn harness_command(resolved: &ResolvedInvocation, args: &[String], cwd: &str, protocol: Protocol) -> Command {
    let shell_env = login_shell_env();
    let extra_path = resolved.shell_path.as_deref().or_else(|| shell_env.get("PATH").map(String::as_str));
    let mut cmd = Command::new(&resolved.bin);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in shell_env {
        if k == "PATH" || std::env::var_os(k).is_some() {
            continue;
        }
        if protocol == Protocol::ClaudeStreamJson && matches!(k.as_str(), "CLAUDECODE" | "CLAUDE_CODE_ENTRYPOINT") {
            continue;
        }
        cmd.env(k, v);
    }
    cmd.env("PATH", path_for(&resolved.bin, extra_path));
    if protocol == Protocol::ClaudeStreamJson {
        // Avoid Claude Code refusing to start when Rivet itself was launched inside a Claude Code terminal.
        cmd.env_remove("CLAUDECODE");
        cmd.env_remove("CLAUDE_CODE_ENTRYPOINT");
    }
    for (k, v) in &resolved.env {
        cmd.env(k, v);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // Put the child in its own process group so explicit tab close can
        // terminate it along with any tool subshells it spawned.
        // SAFETY: `setpgid` is async-signal-safe and touches no memory.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setpgid(0, 0) == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
    cmd
}

/// Spawns a separate, session-less instance of the ACP harness `program args`
/// in `cwd` (stdin/stdout piped, stderr discarded) for one-off requests such as
/// `session/list`. Errors for `rho --mode rpc` and Claude stream-json harnesses,
/// which do not speak ACP.
pub(crate) fn spawn_acp_probe(cwd: &str, program: &str, args: &[String]) -> Result<Child, String> {
    let resolved = resolve_invocation(program, args);
    let protocol = protocol_of(&resolved.args);
    if protocol != Protocol::Acp {
        let harness = harness_key(&resolved.bin.to_string_lossy());
        return Err(format!("`{harness}` is not running over ACP, so Rivet cannot list its sessions"));
    }
    harness_command(&resolved, &resolved.args, cwd, protocol)
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("Could not start `{program}`: {e}"))
}


#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ResolvedInvocation {
    pub(super) bin: PathBuf,
    pub(super) args: Vec<String>,
    pub(super) env: Vec<(String, String)>,
    pub(super) shell_path: Option<String>,
}

/// Resolves `program` + `args`: first checks direct paths / `PATH` / standard
/// install directories; if a bare name is not found, asks the user's interactive
/// shell (`zsh` / `bash`) whether it's an alias or lives on the shell's `PATH`.
pub(super) fn resolve_invocation(program: &str, args: &[String]) -> ResolvedInvocation {
    if let Some(bin) = find_binary(program, None) {
        return ResolvedInvocation { bin, args: args.to_vec(), env: Vec::new(), shell_path: None };
    }
    let Some(lookup) = lookup_in_shell(program) else {
        return ResolvedInvocation { bin: PathBuf::from(program), args: args.to_vec(), env: Vec::new(), shell_path: None };
    };
    if let Some(alias) = lookup.alias {
        if let Some((env, expanded_prog, expanded_args)) = parse_alias_expansion(&alias) {
            let bin = find_binary(&expanded_prog, lookup.env_path.as_deref()).unwrap_or_else(|| PathBuf::from(&expanded_prog));
            let default_args = if args.first().map(String::as_str) == Some("acp")
                && !expanded_args.iter().any(|a| a == "acp")
                && !has_mode_flag(&expanded_args)
                && !has_claude_format_flag(&expanded_args)
            {
                probe_binary_default_args(&bin)
            } else {
                vec!["acp".to_owned()]
            };
            let merged = merge_alias_args_with_default(&default_args, &expanded_args, args);
            return ResolvedInvocation { bin, args: merged, env, shell_path: lookup.env_path };
        }
    }
    if let Some(path) = lookup.bin_path {
        return ResolvedInvocation { bin: PathBuf::from(path), args: args.to_vec(), env: Vec::new(), shell_path: lookup.env_path };
    }
    ResolvedInvocation { bin: PathBuf::from(program), args: args.to_vec(), env: Vec::new(), shell_path: lookup.env_path }
}

/// Splits an alias body into optional leading `KEY=VAL` env pairs, the target
/// program, and its trailing arguments.
pub(super) fn parse_alias_expansion(alias: &str) -> Option<(Vec<(String, String)>, String, Vec<String>)> {
    let words = split_shell_words(alias);
    let mut env = Vec::new();
    let mut iter = words.into_iter().peekable();
    while let Some(w) = iter.peek() {
        if let Some((k, v)) = w.split_once('=') {
            if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') && !k.starts_with(|c: char| c.is_ascii_digit()) {
                env.push((k.to_owned(), v.to_owned()));
                iter.next();
                continue;
            }
        }
        break;
    }
    let prog = iter.next()?;
    let rest: Vec<String> = iter.collect();
    Some((env, prog, rest))
}

/// Combines arguments from an expanded shell alias with the args passed to `/r`.
pub(super) fn merge_alias_args(expanded: &[String], original: &[String]) -> Vec<String> {
    if original.first().map(String::as_str) == Some("acp") {
        if expanded.iter().any(|a| a == "acp") {
            let mut out = expanded.to_vec();
            out.extend_from_slice(&original[1..]);
            return out;
        }
        if expanded.first().is_some_and(|a| a.starts_with('-')) {
            let mut out = vec!["acp".to_owned()];
            out.extend_from_slice(expanded);
            out.extend_from_slice(&original[1..]);
            return out;
        }
    }
    let mut out = expanded.to_vec();
    out.extend_from_slice(original);
    out
}

/// Like [`merge_alias_args`], but translates the synthesized `acp` arg into
/// `default_args` (e.g. `["--mode", "rpc"]` or Claude `stream-json` flags) when
/// the resolved binary uses a non-ACP protocol and the alias does not already
/// select a mode, format, or `acp`.
pub(super) fn merge_alias_args_with_default(default_args: &[String], expanded: &[String], original: &[String]) -> Vec<String> {
    if (is_rpc_mode_invocation(default_args) || is_claude_stream_json_invocation(default_args))
        && original.first().map(String::as_str) == Some("acp")
    {
        if expanded.iter().any(|a| a == "acp")
            || has_mode_flag(expanded)
            || has_claude_format_flag(expanded)
        {
            let mut out = expanded.to_vec();
            out.extend_from_slice(&original[1..]);
            return out;
        }
        let mut out = default_args.to_vec();
        out.extend_from_slice(expanded);
        out.extend_from_slice(&original[1..]);
        return out;
    }
    merge_alias_args(expanded, original)
}

#[derive(Debug, Default)]
pub(super) struct ShellLookup {
    pub(super) alias: Option<String>,
    pub(super) bin_path: Option<String>,
    pub(super) env_path: Option<String>,
}

pub(super) fn lookup_in_shell(program: &str) -> Option<ShellLookup> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_owned());
    let shell_name = Path::new(&shell).file_name().and_then(|s| s.to_str()).unwrap_or("");
    let script = match shell_name {
        "zsh" => {
            r#"if (( ${+aliases[$1]} )); then print -r -- "__RIVET_ALIAS__${aliases[$1]}"; elif p=$(whence -p -- "$1" 2>/dev/null); then print -r -- "__RIVET_PATH__$p"; fi; print -r -- "__RIVET_ENV_PATH__$PATH""#
        }
        "bash" => {
            r#"if [[ -n "${BASH_ALIASES[$1]+x}" ]]; then printf '__RIVET_ALIAS__%s\n' "${BASH_ALIASES[$1]}"; elif p=$(type -P -- "$1" 2>/dev/null); then printf '__RIVET_PATH__%s\n' "$p"; fi; printf '__RIVET_ENV_PATH__%s\n' "$PATH""#
        }
        _ => return None,
    };
    let output = Command::new(&shell)
        .args(["-ic", script, "--", program])
        .env("SHELL_SESSIONS_DISABLE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    Some(parse_shell_lookup(&stdout))
}

pub(super) fn parse_shell_lookup(stdout: &str) -> ShellLookup {
    let mut out = ShellLookup::default();
    for line in stdout.lines() {
        if let Some(a) = line.strip_prefix("__RIVET_ALIAS__") {
            if !a.trim().is_empty() {
                out.alias = Some(a.to_owned());
            }
        } else if let Some(p) = line.strip_prefix("__RIVET_PATH__") {
            if !p.trim().is_empty() {
                out.bin_path = Some(p.trim().to_owned());
            }
        } else if let Some(p) = line.strip_prefix("__RIVET_ENV_PATH__") {
            if !p.trim().is_empty() {
                out.env_path = Some(p.trim().to_owned());
            }
        }
    }
    out
}

pub(super) const SHELL_ENV_SENTINEL: &[u8] = b"__RIVET_ENV_BEGIN__\0";
pub(super) const SHELL_ENV_TIMEOUT: Duration = Duration::from_secs(2);
pub(super) const SHELL_ENV_IGNORED: &[&str] = &[
    "PWD",
    "OLDPWD",
    "SHLVL",
    "_",
    "TERM",
    "TERM_PROGRAM",
    "TERM_PROGRAM_VERSION",
    "TERM_SESSION_ID",
    "SHELL_SESSIONS_DISABLE",
];

/// Cached environment from the user's interactive login shell, so ACP agents
/// spawned from a Finder/Dock-launched Rivet still see API keys, `RHO_MODEL`,
/// and custom `PATH` entries exported in `~/.zshrc` / `~/.bash_profile`.
pub(super) fn login_shell_env() -> &'static HashMap<String, String> {
    static CACHE: OnceLock<HashMap<String, String>> = OnceLock::new();
    CACHE.get_or_init(|| {
        if cfg!(test) {
            HashMap::new()
        } else {
            probe_login_shell_env().unwrap_or_default()
        }
    })
}

pub(super) fn probe_login_shell_env() -> Option<HashMap<String, String>> {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".to_owned());
    let shell_name = Path::new(&shell).file_name().and_then(|s| s.to_str()).unwrap_or("");
    let (flag, script) = match shell_name {
        "zsh" | "bash" => ("-ilc", "printf '__RIVET_ENV_BEGIN__\\0'; env -0"),
        "fish" => ("-lc", "printf '__RIVET_ENV_BEGIN__\\0'; env -0"),
        _ => return None,
    };
    let mut child = Command::new(&shell)
        .args([flag, script])
        .env("SHELL_SESSIONS_DISABLE", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take();
    let out_thread = thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut s) = stdout {
            let _ = s.read_to_end(&mut buf);
        }
        buf
    });
    let deadline = Instant::now() + SHELL_ENV_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
    let bytes = out_thread.join().ok()?;
    Some(parse_shell_env_output(&bytes))
}

pub(super) fn parse_shell_env_output(bytes: &[u8]) -> HashMap<String, String> {
    let Some(pos) = bytes.windows(SHELL_ENV_SENTINEL.len()).position(|w| w == SHELL_ENV_SENTINEL) else {
        return HashMap::new();
    };
    let payload = &bytes[pos + SHELL_ENV_SENTINEL.len()..];
    let mut out = HashMap::new();
    for entry in payload.split(|&b| b == 0) {
        if entry.is_empty() {
            continue;
        }
        let Ok(text) = std::str::from_utf8(entry) else {
            continue;
        };
        let Some((k, v)) = text.split_once('=') else {
            continue;
        };
        if k.is_empty() || SHELL_ENV_IGNORED.contains(&k) {
            continue;
        }
        out.insert(k.to_owned(), v.to_owned());
    }
    out
}

/// Resolves a binary name against `PATH`, optional interactive-shell `PATH`,
/// and common user install prefixes when launched from Finder with launchd's
/// minimal `PATH`. Returns `None` if a bare name was not found on disk.
pub(super) fn find_binary(program: &str, extra_path: Option<&str>) -> Option<PathBuf> {
    let p = PathBuf::from(program);
    if p.components().count() > 1 {
        return Some(p);
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            let candidate = dir.join(program);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let fallback_path = extra_path.or_else(|| login_shell_env().get("PATH").map(String::as_str));
    if let Some(path) = fallback_path {
        for dir in std::env::split_paths(path) {
            let candidate = dir.join(program);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    let home = dirs::home_dir().unwrap_or_default();
    for dir in [
        home.join(".bun/bin"),
        home.join(".cargo/bin"),
        home.join(".local/bin"),
        home.join(".claude/local"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ] {
        let candidate = dir.join(program);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

pub(super) fn path_for(bin: &Path, extra_path: Option<&str>) -> OsString {
    let home = dirs::home_dir().unwrap_or_default();
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut push = |dir: PathBuf| {
        if !dir.as_os_str().is_empty() && seen.insert(dir.clone()) {
            dirs.push(dir);
        }
    };
    if let Some(parent) = bin.parent() {
        push(parent.to_path_buf());
    }
    if let Some(path) = extra_path {
        for dir in std::env::split_paths(path) {
            push(dir);
        }
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            push(dir);
        }
    }
    for dir in [
        home.join(".bun/bin"),
        home.join(".cargo/bin"),
        home.join(".local/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
    ] {
        push(dir);
    }
    std::env::join_paths(dirs).unwrap_or_default()
}


