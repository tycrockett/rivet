//! User-configured MCP servers passed to ACP agents on `session/new` and
//! `session/load`, stored in `mcp.json` under Rivet's data directory in the
//! standard `{ "mcpServers": { "<name>": { ... } } }` format.

use std::{
    collections::HashSet,
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nsh_core::prelude::*;
use serde_json::{Map, Value};

use crate::{
    acp::{McpServerConfig, harness_key},
    mcp::oauth::{self, McpOAuthConfig},
    settings,
};

pub const FILE: &str = "mcp.json";

static MCP_CONFIG_ATOM_REV: AtomicU64 = AtomicU64::new(1);

/// Reactive context signal bumped whenever `mcp.json` changes on disk or via
/// Rivet's own config helpers.
#[derive(Clone, Copy)]
pub struct McpConfigRev(pub Signal<u64>);

/// Bumps the global MCP config revision immediately (called after local saves).
pub fn bump_revision() {
    MCP_CONFIG_ATOM_REV.fetch_add(1, Ordering::Relaxed);
}

/// Returns the current atomic MCP config revision without requiring a reactive context.
pub fn revision() -> u64 {
    MCP_CONFIG_ATOM_REV.load(Ordering::Relaxed)
}

/// Reads the current reactive MCP config revision (subscribing the caller when
/// inside the app reactive context).
pub fn tracked_rev() -> u64 {
    if let Some(ctx) = use_context::<McpConfigRev>() {
        ctx.0.get()
    } else {
        revision()
    }
}

fn is_mcp_config_event(event: &notify::Event) -> bool {
    if event.need_rescan() {
        return true;
    }
    if event.kind.is_access() {
        return false;
    }
    event.paths.is_empty()
        || event.paths.iter().any(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == FILE || n == "mcp.json.tmp")
        })
}

/// Starts a `NonRecursive` `notify` watcher on `settings::data_dir()` and
/// provides [`McpConfigRev`] so Settings and open Agent tabs react to live
/// `mcp.json` changes (including atomic rename saves).
pub fn provide() {
    let rev = signal(MCP_CONFIG_ATOM_REV.load(Ordering::Relaxed));
    provide_context(McpConfigRev(rev));
    if cfg!(test) {
        return;
    }
    spawn(async move {
        use notify::Watcher;
        let dir = settings::data_dir();
        let _ = fs::create_dir_all(&dir);
        let watched_rev = Arc::new(AtomicU64::new(MCP_CONFIG_ATOM_REV.load(Ordering::Relaxed)));
        let cb_rev = watched_rev.clone();
        let _watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(ev) = res else { return };
            if is_mcp_config_event(&ev) {
                let next = MCP_CONFIG_ATOM_REV.fetch_add(1, Ordering::Relaxed) + 1;
                cb_rev.store(next, Ordering::Relaxed);
            }
        })
        .and_then(|mut w| {
            w.watch(&dir, notify::RecursiveMode::NonRecursive)?;
            Ok(w)
        })
        .ok();
        let mut last_seen = rev.get_untracked();
        loop {
            timer(Duration::from_millis(500)).await;
            let cur = MCP_CONFIG_ATOM_REV.load(Ordering::Relaxed).max(watched_rev.load(Ordering::Relaxed));
            if cur != last_seen {
                last_seen = cur;
                rev.set(cur);
            }
        }
    });
}

/// Returns whether the effective MCP server list on disk differs from the
/// servers a running ACP session was spawned with.
pub fn servers_differ(spawned: &[McpServerConfig], current: &[McpServerConfig]) -> bool {
    let normalize = |list: &[McpServerConfig]| -> Vec<McpServerConfig> {
        let mut out: Vec<McpServerConfig> = list
            .iter()
            .filter(|s| s.name() != "rivet")
            .cloned()
            .collect();
        out.sort_by(|a, b| a.name().cmp(b.name()));
        out
    };
    normalize(spawned) != normalize(current)
}

/// One configured MCP server entry read from `mcp.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfiguredMcpServer {
    pub name: String,
    pub enabled: bool,
    pub harnesses: Vec<String>,
    pub oauth: Option<McpOAuthConfig>,
    pub config: McpServerConfig,
}

/// Path to Rivet's ACP MCP config file (`<data_dir>/mcp.json`).
pub fn path() -> PathBuf {
    settings::data_dir().join(FILE)
}

/// Ensures `mcp.json` exists with a valid starter object so the Settings tab
/// can open it directly in Rivet's editor.
pub fn ensure_file() -> io::Result<PathBuf> {
    let p = path();
    if !p.exists() {
        if let Some(parent) = p.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(&p, "{\n  \"mcpServers\": {}\n}\n")?;
    }
    Ok(p)
}

/// Loads all valid MCP server entries from Rivet's `mcp.json`.
pub fn load() -> Vec<ConfiguredMcpServer> {
    load_from(&path())
}

pub(crate) fn load_by_name_from(config_path: &Path, name: &str) -> Option<ConfiguredMcpServer> {
    load_from(config_path).into_iter().find(|e| e.name == name)
}

/// Builds the full list of ACP MCP servers for tab `tab_id` running `harness`:
/// Rivet's built-in `rivet` HTTP server first, followed by enabled servers from
/// `mcp.json` matching `harness` (skipping any duplicate `"rivet"` entry and
/// withholding any OAuth / `mcp-remote` server that has not been authenticated
/// by the user yet).
pub fn servers_for_tab(tab_id: u64, harness: &str) -> Vec<McpServerConfig> {
    servers_for_tab_with_auth_dir(&path(), &oauth::auth_dir(), tab_id, harness)
}

#[cfg(test)]
pub(crate) fn servers_for_tab_from(config_path: &Path, tab_id: u64, harness: &str) -> Vec<McpServerConfig> {
    let auth_dir = config_path
        .parent()
        .map(|p| p.join("mcp-auth"))
        .unwrap_or_else(oauth::auth_dir);
    servers_for_tab_with_auth_dir(config_path, &auth_dir, tab_id, harness)
}

pub(crate) fn servers_for_tab_with_auth_dir(
    config_path: &Path,
    auth_dir: &Path,
    tab_id: u64,
    harness: &str,
) -> Vec<McpServerConfig> {
    let target_harness = harness_key(harness);
    let mut out = vec![super::acp_server_for_tab(tab_id)];
    let mut seen: HashSet<String> = HashSet::from(["rivet".to_owned()]);
    for entry in load_from(config_path) {
        if !entry.enabled {
            continue;
        }
        if !entry.harnesses.is_empty() && !entry.harnesses.iter().any(|h| h == &target_harness) {
            continue;
        }
        // Never hand an unauthenticated OAuth (or legacy interactive `mcp-remote`)
        // server to an agent: the user must explicitly authenticate it first.
        let mut cfg = entry.config.clone();
        if entry.oauth.is_some() {
            let Some(token) = oauth::cached_access_token_in(auth_dir, &entry) else {
                continue;
            };
            inject_bearer_header(&mut cfg, &token);
        } else if oauth::status_for_in(auth_dir, &entry).is_gated() {
            continue;
        }
        if seen.insert(entry.name) {
            out.push(cfg);
        }
    }
    out
}

fn inject_bearer_header(config: &mut McpServerConfig, token: &str) {
    let headers = match config {
        McpServerConfig::Http { headers, .. } | McpServerConfig::Sse { headers, .. } => headers,
        McpServerConfig::Stdio { .. } => return,
    };
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case("authorization"));
    headers.push(("Authorization".into(), format!("Bearer {token}")));
}

pub(crate) fn load_from(config_path: &Path) -> Vec<ConfiguredMcpServer> {
    let Ok(text) = fs::read_to_string(config_path) else {
        return Vec::new();
    };
    parse_mcp_json(&text)
}

pub(crate) fn parse_mcp_json(text: &str) -> Vec<ConfiguredMcpServer> {
    let Ok(root) = serde_json::from_str::<Value>(text) else {
        return Vec::new();
    };
    let Some(map) = root.get("mcpServers").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (raw_name, val) in map {
        if let Some(entry) = parse_entry(raw_name, val) {
            out.push(entry);
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

fn parse_entry(raw_name: &str, val: &Value) -> Option<ConfiguredMcpServer> {
    let name = raw_name.trim();
    if name.is_empty() {
        return None;
    }
    let obj = val.as_object()?;
    let disabled = obj.get("disabled").and_then(Value::as_bool) == Some(true);
    let enabled = !disabled && obj.get("enabled").and_then(Value::as_bool).unwrap_or(true);
    let harnesses: Vec<String> = obj
        .get("harnesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(harness_key)
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let transport = obj
        .get("type")
        .or_else(|| obj.get("transport"))
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());

    let (config, oauth) = if let Some(url) = obj.get("url").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty()) {
        let headers = parse_pairs(obj.get("headers"));
        let oauth = oauth::parse_oauth_config(obj.get("oauth"));
        let cfg = if transport.as_deref() == Some("sse") {
            McpServerConfig::Sse { name: name.to_owned(), url: url.to_owned(), headers }
        } else {
            McpServerConfig::Http { name: name.to_owned(), url: url.to_owned(), headers }
        };
        (cfg, oauth)
    } else if let Some(command) = obj
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let args: Vec<String> = obj
            .get("args")
            .and_then(Value::as_array)
            .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect())
            .unwrap_or_default();
        let env = parse_pairs(obj.get("env"));
        (
            McpServerConfig::Stdio {
                name: name.to_owned(),
                command: command.to_owned(),
                args,
                env,
            },
            None,
        )
    } else {
        return None;
    };

    Some(ConfiguredMcpServer {
        name: name.to_owned(),
        enabled,
        harnesses,
        oauth,
        config,
    })
}

/// Parses `env` or `headers` from either a JSON object (`{ "K": "V" }`) or an
/// ACP array (`[{ "name": "K", "value": "V" }]`).
fn parse_pairs(value: Option<&Value>) -> Vec<(String, String)> {
    let Some(v) = value else {
        return Vec::new();
    };
    if let Some(obj) = v.as_object() {
        let mut pairs: Vec<(String, String)> = obj
            .iter()
            .filter_map(|(k, val)| {
                let key = k.trim();
                if key.is_empty() {
                    return None;
                }
                let s = match val {
                    Value::String(s) => s.clone(),
                    Value::Number(n) => n.to_string(),
                    Value::Bool(b) => b.to_string(),
                    _ => return None,
                };
                Some((key.to_owned(), s))
            })
            .collect();
        pairs.sort_by(|a, b| a.0.cmp(&b.0));
        return pairs;
    }
    if let Some(arr) = v.as_array() {
        return arr
            .iter()
            .filter_map(|item| {
                let key = item.get("name")?.as_str()?.trim();
                let val = item.get("value")?.as_str()?;
                (!key.is_empty()).then(|| (key.to_owned(), val.to_owned()))
            })
            .collect();
    }
    Vec::new()
}

fn read_root_object(config_path: &Path) -> Result<Map<String, Value>, String> {
    if !config_path.exists() {
        return Ok(Map::new());
    }
    let text = fs::read_to_string(config_path).map_err(|e| format!("Could not read {FILE}: {e}"))?;
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    let val: Value = serde_json::from_str(&text).map_err(|e| format!("Invalid JSON in {FILE}: {e}"))?;
    val.as_object()
        .cloned()
        .ok_or_else(|| format!("{FILE} root must be a JSON object"))
}

fn write_root_object(config_path: &Path, root: &Map<String, Value>) -> Result<(), String> {
    if let Some(parent) = config_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create config dir: {e}"))?;
    }
    let mut text = serde_json::to_string_pretty(&Value::Object(root.clone()))
        .map_err(|e| format!("Could not serialize {FILE}: {e}"))?;
    text.push('\n');
    let tmp = config_path.with_extension("json.tmp");
    fs::write(&tmp, text).map_err(|e| format!("Could not write {FILE}: {e}"))?;
    fs::rename(&tmp, config_path).map_err(|e| format!("Could not save {FILE}: {e}"))?;
    bump_revision();
    Ok(())
}

fn update_servers(
    config_path: &Path,
    f: impl FnOnce(&mut Map<String, Value>) -> Result<(), String>,
) -> Result<(), String> {
    let mut root = read_root_object(config_path)?;
    let entry = root.entry("mcpServers").or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    let map = entry.as_object_mut().expect("ensured object");
    f(map)?;
    write_root_object(config_path, &root)
}

/// Splits a shell-style command string into `(command, args)`, honoring single
/// and double quotes and backslash escapes.
pub fn split_command(input: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut quote: Option<char> = None;
    let mut chars = input.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some('\'') => {
                if c == '\'' {
                    quote = None;
                } else {
                    cur.push(c);
                }
            }
            Some('"') => {
                if c == '"' {
                    quote = None;
                } else if c == '\\' {
                    if let Some(&next) = chars.peek() {
                        if matches!(next, '"' | '\\' | '$' | '`') {
                            cur.push(chars.next().unwrap());
                        } else {
                            cur.push(c);
                        }
                    } else {
                        cur.push(c);
                    }
                } else {
                    cur.push(c);
                }
            }
            Some(_) => unreachable!(),
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    in_token = true;
                }
                '\\' => {
                    in_token = true;
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if in_token {
                        out.push(std::mem::take(&mut cur));
                        in_token = false;
                    }
                }
                _ => {
                    cur.push(c);
                    in_token = true;
                }
            },
        }
    }
    if in_token {
        out.push(cur);
    }
    out
}

/// Options when installing or updating an MCP server in `mcp.json`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AddMcpServerOptions {
    pub oauth: bool,
    pub oauth_config: Option<Value>,
    pub sse: bool,
    pub headers: Vec<(String, String)>,
    pub env: Vec<(String, String)>,
    pub harnesses: Vec<String>,
}

/// Installs or replaces an MCP server in `mcp.json` with optional OAuth, SSE,
/// headers, env vars, and harness restrictions, returning the parsed entry.
pub fn add_server(name: &str, target: &str, opts: &AddMcpServerOptions) -> Result<ConfiguredMcpServer, String> {
    add_server_at(&path(), name, target, opts)
}

pub(crate) fn add_server_at(
    config_path: &Path,
    name: &str,
    target: &str,
    opts: &AddMcpServerOptions,
) -> Result<ConfiguredMcpServer, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Server name is required".into());
    }
    if name.eq_ignore_ascii_case("rivet") {
        return Err("\"rivet\" is reserved for Rivet's built-in MCP server".into());
    }
    let target = target.trim();
    if target.is_empty() {
        return Err("Command or URL is required".into());
    }
    let mut obj = Map::new();
    if target.starts_with("http://") || target.starts_with("https://") {
        obj.insert("type".into(), Value::String(if opts.sse { "sse" } else { "http" }.into()));
        obj.insert("url".into(), Value::String(target.to_owned()));
        if !opts.headers.is_empty() {
            let mut hmap = Map::new();
            for (k, v) in &opts.headers {
                let key = k.trim();
                if !key.is_empty() {
                    hmap.insert(key.to_owned(), Value::String(v.clone()));
                }
            }
            if !hmap.is_empty() {
                obj.insert("headers".into(), Value::Object(hmap));
            }
        }
        if let Some(cfg) = &opts.oauth_config {
            obj.insert("oauth".into(), cfg.clone());
        } else if opts.oauth {
            obj.insert("oauth".into(), Value::Bool(true));
        }
    } else {
        let parts = split_command(target);
        let Some((cmd, args)) = parts.split_first() else {
            return Err("Command is empty".into());
        };
        obj.insert("command".into(), Value::String(cmd.clone()));
        if !args.is_empty() {
            obj.insert(
                "args".into(),
                Value::Array(args.iter().cloned().map(Value::String).collect()),
            );
        }
        if !opts.env.is_empty() {
            let mut emap = Map::new();
            for (k, v) in &opts.env {
                let key = k.trim();
                if !key.is_empty() {
                    emap.insert(key.to_owned(), Value::String(v.clone()));
                }
            }
            if !emap.is_empty() {
                obj.insert("env".into(), Value::Object(emap));
            }
        }
    }
    let harnesses: Vec<Value> = opts
        .harnesses
        .iter()
        .map(|h| harness_key(h))
        .filter(|h| !h.is_empty())
        .map(Value::String)
        .collect();
    if !harnesses.is_empty() {
        obj.insert("harnesses".into(), Value::Array(harnesses));
    }

    let val = Value::Object(obj);
    let parsed = parse_entry(name, &val).ok_or_else(|| "Invalid MCP server configuration".to_owned())?;
    update_servers(config_path, |map| {
        map.insert(name.to_owned(), val);
        Ok(())
    })?;
    Ok(parsed)
}

/// Quick-adds or replaces a server in `mcp.json` from a name and either an
/// HTTP/HTTPS URL or a stdio command line (e.g. `npx -y @upstash/context7-mcp`).
pub fn add_quick(name: &str, target: &str) -> Result<(), String> {
    add_quick_at(&path(), name, target)
}

fn add_quick_at(config_path: &Path, name: &str, target: &str) -> Result<(), String> {
    add_server_at(config_path, name, target, &AddMcpServerOptions::default()).map(|_| ())
}

/// Enables or disables Rivet-managed OAuth (`"oauth": true`) on an HTTP/SSE
/// server in `mcp.json` without discarding its other fields.
pub fn set_oauth(name: &str, enabled: bool) -> Result<(), String> {
    set_oauth_at(&path(), name, enabled)
}

pub(crate) fn set_oauth_at(config_path: &Path, name: &str, enabled: bool) -> Result<(), String> {
    update_servers(config_path, |map| {
        let Some(obj) = map.get_mut(name).and_then(Value::as_object_mut) else {
            return Ok(());
        };
        if obj.get("url").and_then(Value::as_str).is_none() {
            return Ok(());
        }
        if enabled {
            // Preserve an explicit `"oauth": false` or object config if already set.
            if !obj.contains_key("oauth") {
                obj.insert("oauth".into(), Value::Bool(true));
            }
        } else {
            obj.remove("oauth");
        }
        Ok(())
    })
}

/// Silently refreshes the `Authorization: Bearer` header of a Rivet-managed
/// HTTP/SSE OAuth server before passing it to an ACP agent on a background
/// thread. Returns `None` if the token expired and silent refresh failed.
pub(crate) fn refresh_http_bearer_if_oauth(mut server: McpServerConfig) -> Option<McpServerConfig> {
    let (name, url, has_bearer) = match &server {
        McpServerConfig::Http { name, url, headers } | McpServerConfig::Sse { name, url, headers } => (
            name.clone(),
            url.clone(),
            headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization")),
        ),
        McpServerConfig::Stdio { .. } => return Some(server),
    };
    if name == "rivet" || !has_bearer {
        return Some(server);
    }
    let Some(entry) = load_by_name_from(&path(), &name) else {
        return Some(server);
    };
    if entry.oauth.is_none() {
        return Some(server);
    }
    let entry_url = match &entry.config {
        McpServerConfig::Http { url, .. } | McpServerConfig::Sse { url, .. } => url.as_str(),
        McpServerConfig::Stdio { .. } => return Some(server),
    };
    if entry_url != url {
        return Some(server);
    }
    let fresh = oauth::resolve_access_token_in(&oauth::auth_dir(), &entry)?;
    inject_bearer_header(&mut server, &fresh);
    Some(server)
}

/// Enables or disables a configured server in `mcp.json` without losing its
/// env/headers/args.
pub fn set_enabled(name: &str, enabled: bool) -> Result<(), String> {
    set_enabled_at(&path(), name, enabled)
}

fn set_enabled_at(config_path: &Path, name: &str, enabled: bool) -> Result<(), String> {
    update_servers(config_path, |map| {
        if let Some(obj) = map.get_mut(name).and_then(Value::as_object_mut) {
            if enabled {
                obj.remove("disabled");
                obj.remove("enabled");
            } else {
                obj.insert("disabled".into(), Value::Bool(true));
                obj.remove("enabled");
            }
        }
        Ok(())
    })
}

/// Removes a configured server from `mcp.json`.
pub fn remove(name: &str) -> Result<(), String> {
    remove_at(&path(), name)
}

pub(crate) fn remove_at(config_path: &Path, name: &str) -> Result<(), String> {
    update_servers(config_path, |map| {
        map.remove(name);
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_config(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rivet-mcp-cfg-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join(FILE)
    }

    #[test]
    fn parses_stdio_http_and_sse_servers_with_object_and_array_maps() {
        let raw = r#"{
            "mcpServers": {
                "context7": {
                    "command": "npx",
                    "args": ["-y", "@upstash/context7-mcp"],
                    "env": { "API_KEY": "secret", "PORT": 8080 }
                },
                "linear": {
                    "type": "http",
                    "url": "https://mcp.linear.app/mcp",
                    "headers": { "Authorization": "Bearer tok" },
                    "harnesses": ["omp", "agy"]
                },
                "legacy": {
                    "type": "sse",
                    "url": "https://example.com/sse",
                    "headers": [{ "name": "X-Key", "value": "abc" }],
                    "disabled": true
                }
            }
        }"#;
        let servers = parse_mcp_json(raw);
        assert_eq!(servers.len(), 3);
        assert_eq!(servers[0].name, "context7");
        assert!(servers[0].enabled);
        assert_eq!(
            servers[0].config,
            McpServerConfig::Stdio {
                name: "context7".into(),
                command: "npx".into(),
                args: vec!["-y".into(), "@upstash/context7-mcp".into()],
                env: vec![("API_KEY".into(), "secret".into()), ("PORT".into(), "8080".into())],
            }
        );

        assert_eq!(servers[1].name, "legacy");
        assert!(!servers[1].enabled);
        assert_eq!(
            servers[1].config,
            McpServerConfig::Sse {
                name: "legacy".into(),
                url: "https://example.com/sse".into(),
                headers: vec![("X-Key".into(), "abc".into())],
            }
        );

        assert_eq!(servers[2].name, "linear");
        assert!(servers[2].enabled);
        assert_eq!(servers[2].harnesses, vec!["omp".to_owned(), "agy".to_owned()]);
        assert_eq!(
            servers[2].config,
            McpServerConfig::Http {
                name: "linear".into(),
                url: "https://mcp.linear.app/mcp".into(),
                headers: vec![("Authorization".into(), "Bearer tok".into())],
            }
        );
    }

    #[test]
    fn servers_for_tab_prepends_rivet_filters_disabled_and_harnesses_and_dedups_rivet() {
        let p = temp_config("for-tab");
        fs::write(
            &p,
            r#"{
                "mcpServers": {
                    "rivet": { "type": "http", "url": "http://127.0.0.1:9999/mcp" },
                    "global": { "command": "npx", "args": ["-y", "pkg"] },
                    "omp_only": { "type": "http", "url": "https://omp.test/mcp", "harnesses": ["omp"] },
                    "off": { "command": "node", "args": ["off.js"], "disabled": true }
                }
            }"#,
        )
        .unwrap();

        let for_omp = servers_for_tab_from(&p, 7, "omp");
        let names_omp: Vec<&str> = for_omp.iter().map(McpServerConfig::name).collect();
        assert_eq!(names_omp, vec!["rivet", "global", "omp_only"]);
        assert!(matches!(&for_omp[0], McpServerConfig::Http { url, .. } if url.contains("41779")));

        let for_agy = servers_for_tab_from(&p, 7, "agy");
        let names_agy: Vec<&str> = for_agy.iter().map(McpServerConfig::name).collect();
        assert_eq!(names_agy, vec!["rivet", "global"]);

        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn quick_add_toggle_and_remove_preserve_other_entries() {
        let p = temp_config("crud");
        add_quick_at(&p, "context7", "npx -y \"@upstash/context7-mcp\"").unwrap();
        add_quick_at(&p, "linear", "https://mcp.linear.app/mcp").unwrap();
        assert!(add_quick_at(&p, "rivet", "https://nope").is_err());

        let loaded = load_from(&p);
        assert_eq!(loaded.len(), 2);
        assert_eq!(
            loaded[0].config,
            McpServerConfig::Stdio {
                name: "context7".into(),
                command: "npx".into(),
                args: vec!["-y".into(), "@upstash/context7-mcp".into()],
                env: Vec::new(),
            }
        );
        assert_eq!(
            loaded[1].config,
            McpServerConfig::Http {
                name: "linear".into(),
                url: "https://mcp.linear.app/mcp".into(),
                headers: Vec::new(),
            }
        );

        set_enabled_at(&p, "context7", false).unwrap();
        assert!(!load_from(&p)[0].enabled);
        set_enabled_at(&p, "context7", true).unwrap();
        assert!(load_from(&p)[0].enabled);

        remove_at(&p, "context7").unwrap();
        let remaining = load_from(&p);
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].name, "linear");

        let _ = fs::remove_dir_all(p.parent().unwrap());
    }

    #[test]
    fn oauth_and_legacy_mcp_remote_servers_are_gated_until_authenticated() {
        let p = temp_config("oauth-gate");
        let root_dir = p.parent().unwrap();
        let auth_dir = root_dir.join("mcp-auth");
        let legacy_dir = root_dir.join("legacy-mcp-auth");
        fs::write(
            &p,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "slack_native": {
                        "type": "http",
                        "url": "https://mcp.slack.com/mcp",
                        "oauth": {
                            "clientId": "1601185624273.8899143856786",
                            "callbackPort": 3118,
                            "callbackPath": "/callback"
                        }
                    },
                    "slack_legacy": {
                        "command": "npx",
                        "args": ["-y", "mcp-remote", "https://mcp.slack.com/mcp", "3118"],
                        "env": { "MCP_REMOTE_CONFIG_DIR": legacy_dir.to_string_lossy() }
                    },
                    "linear_static": {
                        "command": "npx",
                        "args": ["-y", "mcp-remote", "https://mcp.linear.app/mcp", "--header", "Authorization:Bearer tok"]
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let parsed = load_from(&p);
        let slack_native = parsed.iter().find(|e| e.name == "slack_native").unwrap();
        assert_eq!(
            slack_native.oauth.as_ref().and_then(|o| o.client_id.as_deref()),
            Some("1601185624273.8899143856786")
        );
        assert_eq!(slack_native.oauth.as_ref().and_then(|o| o.callback_port), Some(3118));

        // Before authentication, BOTH slack_native and slack_legacy are withheld;
        // linear_static (static Authorization header) passes through.
        let before = servers_for_tab_with_auth_dir(&p, &auth_dir, 1, "agy");
        let before_names: Vec<&str> = before.iter().map(McpServerConfig::name).collect();
        assert_eq!(before_names, vec!["rivet", "linear_static"]);

        // Save a cached token for slack_native -> now included with Bearer header.
        let oauth_cfg = slack_native.oauth.as_ref().unwrap();
        let stored = oauth::StoredOAuthState {
            server_url: "https://mcp.slack.com/mcp".into(),
            access_token: "xoxe.xoxp-test-token".into(),
            token_type: Some("Bearer".into()),
            refresh_token: None,
            expires_at: None,
            scope: None,
            client_id: oauth_cfg.client_id.clone(),
            client_secret: None,
            token_endpoint: None,
            authorization_server: None,
            resource: None,
            refresh_failed: false,
        };
        oauth::write_stored_state(
            &oauth::token_path_in(&auth_dir, "https://mcp.slack.com/mcp", oauth_cfg),
            &stored,
        )
        .unwrap();

        let after = servers_for_tab_with_auth_dir(&p, &auth_dir, 1, "agy");
        let after_names: Vec<&str> = after.iter().map(McpServerConfig::name).collect();
        assert_eq!(after_names, vec!["rivet", "linear_static", "slack_native"]);
        let slack_cfg = after.iter().find(|s| s.name() == "slack_native").unwrap();
        assert_eq!(
            slack_cfg,
            &McpServerConfig::Http {
                name: "slack_native".into(),
                url: "https://mcp.slack.com/mcp".into(),
                headers: vec![("Authorization".into(), "Bearer xoxe.xoxp-test-token".into())],
            }
        );

        let _ = fs::remove_dir_all(root_dir);
    }

    #[test]
    fn add_server_and_set_oauth_persist_options_and_preserve_explicit_false() {
        let p = temp_config("add-server-opts");
        let entry = add_server_at(
            &p,
            "benefits_internal",
            "https://benefits-internal-mcp.example.com/mcp",
            &AddMcpServerOptions {
                oauth: true,
                oauth_config: None,
                sse: false,
                headers: vec![("X-Team".into(), "core".into())],
                env: Vec::new(),
                harnesses: vec!["omp".into(), "claude".into()],
            },
        )
        .expect("add http oauth server");
        assert!(entry.oauth.is_some());
        assert_eq!(entry.harnesses, vec!["omp".to_owned(), "claude".to_owned()]);

        let stdio = add_server_at(
            &p,
            "context7",
            "npx -y @upstash/context7-mcp",
            &AddMcpServerOptions {
                env: vec![("API_KEY".into(), "abc".into())],
                ..Default::default()
            },
        )
        .expect("add stdio server");
        assert!(stdio.oauth.is_none());

        add_server_at(
            &p,
            "plain_http",
            "https://docs.example.com/mcp",
            &AddMcpServerOptions::default(),
        )
        .expect("add plain http");
        set_oauth_at(&p, "plain_http", true).expect("enable oauth");
        let reloaded = load_by_name_from(&p, "plain_http").expect("reloaded");
        assert!(reloaded.oauth.is_some());

        set_oauth_at(&p, "plain_http", false).expect("disable oauth");
        let reloaded = load_by_name_from(&p, "plain_http").expect("reloaded");
        assert!(reloaded.oauth.is_none());

        let _ = fs::remove_dir_all(p.parent().unwrap());
    }
}
