//! Built-in Rivet MCP server management tools (`listMcpServers`,
//! `installMcpServer`, `removeMcpServer`, `authenticateMcpServer`).
//!
//! Lets any ACP agent install, inspect, authenticate, and remove MCP servers
//! in Rivet's `mcp.json` on the user's behalf when they ask in chat (e.g.
//! `@rivet/mcp add the x mcp`).

use std::path::Path;

use serde_json::{Map, Value, json};

use crate::{
    acp::McpServerConfig,
    git,
    mcp::{
        ToolResult,
        config::{self, AddMcpServerOptions, ConfiguredMcpServer},
        oauth::{self, McpAuthStatus},
    },
};

pub async fn call(name: &str, args: &Value) -> Option<ToolResult> {
    match name {
        "listMcpServers" => Some(list_mcp_servers()),
        "installMcpServer" => Some(install_mcp_server(args).await),
        "removeMcpServer" => Some(remove_mcp_server(args)),
        "authenticateMcpServer" => Some(authenticate_mcp_server(args)),
        _ => None,
    }
}

fn auth_status_label(status: &McpAuthStatus) -> &'static str {
    match status {
        McpAuthStatus::NotRequired => "not_required",
        McpAuthStatus::NeedsAuth => "needs_auth",
        McpAuthStatus::Authenticating => "authenticating",
        McpAuthStatus::Authenticated => "authenticated",
        McpAuthStatus::Expired => "expired",
        McpAuthStatus::Failed(_) => "failed",
    }
}

fn describe_server(entry: &ConfiguredMcpServer, auth_dir: &Path) -> Value {
    let status = oauth::status_for_in(auth_dir, entry);
    let auth_error = match &status {
        McpAuthStatus::Failed(err) => Some(err.clone()),
        _ => None,
    };
    let mut obj = Map::new();
    obj.insert("name".into(), Value::String(entry.name.clone()));
    obj.insert("enabled".into(), Value::Bool(entry.enabled));
    obj.insert("transport".into(), Value::String(entry.config.transport_label().into()));
    obj.insert("oauth".into(), Value::Bool(entry.oauth.is_some()));
    obj.insert("authStatus".into(), Value::String(auth_status_label(&status).into()));
    if let Some(err) = auth_error {
        obj.insert("authError".into(), Value::String(err));
    }
    if !entry.harnesses.is_empty() {
        obj.insert(
            "harnesses".into(),
            Value::Array(entry.harnesses.iter().cloned().map(Value::String).collect()),
        );
    }
    match &entry.config {
        McpServerConfig::Http { url, headers, .. } | McpServerConfig::Sse { url, headers, .. } => {
            obj.insert("url".into(), Value::String(url.clone()));
            if !headers.is_empty() {
                // Expose only header names — never leak static tokens/secrets.
                obj.insert(
                    "headerKeys".into(),
                    Value::Array(headers.iter().map(|(k, _)| Value::String(k.clone())).collect()),
                );
            }
        }
        McpServerConfig::Stdio { command, args, env, .. } => {
            obj.insert("command".into(), Value::String(command.clone()));
            if !args.is_empty() {
                obj.insert("args".into(), Value::Array(args.iter().cloned().map(Value::String).collect()));
            }
            if !env.is_empty() {
                // Expose only env var names — never leak secret values.
                obj.insert(
                    "envKeys".into(),
                    Value::Array(env.iter().map(|(k, _)| Value::String(k.clone())).collect()),
                );
            }
        }
    }
    Value::Object(obj)
}

fn list_mcp_servers() -> ToolResult {
    list_mcp_servers_in(&config::path(), &oauth::auth_dir())
}

fn list_mcp_servers_in(config_path: &Path, auth_dir: &Path) -> ToolResult {
    let entries = config::load_from(config_path);
    let items: Vec<Value> = entries.iter().map(|e| describe_server(e, auth_dir)).collect();
    serde_json::to_string_pretty(&json!({
        "configPath": config_path.to_string_lossy(),
        "servers": items,
    }))
    .map_err(|e| e.to_string())
}

fn parse_string_map(val: Option<&Value>) -> Vec<(String, String)> {
    let Some(obj) = val.and_then(Value::as_object) else {
        return Vec::new();
    };
    obj.iter()
        .filter_map(|(k, v)| {
            let key = k.trim();
            if key.is_empty() {
                return None;
            }
            let s = match v {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                Value::Bool(b) => b.to_string(),
                _ => return None,
            };
            Some((key.to_owned(), s))
        })
        .collect()
}

fn build_stdio_target(command: &str, extra_args: &[String]) -> String {
    if extra_args.is_empty() {
        return command.trim().to_owned();
    }
    let mut parts = vec![quote_if_needed(command.trim())];
    for a in extra_args {
        parts.push(quote_if_needed(a));
    }
    parts.join(" ")
}

fn quote_if_needed(token: &str) -> String {
    if token.is_empty() || token.chars().any(|c| c.is_whitespace() || matches!(c, '"' | '\'')) {
        format!("\"{}\"", token.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        token.to_owned()
    }
}

async fn install_mcp_server(args: &Value) -> ToolResult {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required string parameter `name`".to_owned())?;

    let url = args
        .get("url")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let command = args
        .get("command")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let (target, is_http) = match (url, command) {
        (Some(u), _) => {
            if !(u.starts_with("http://") || u.starts_with("https://")) {
                return Err("`url` must start with http:// or https://".into());
            }
            (u.to_owned(), true)
        }
        (None, Some(cmd)) => {
            let extra_args: Vec<String> = args
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect())
                .unwrap_or_default();
            (build_stdio_target(cmd, &extra_args), false)
        }
        (None, None) => {
            return Err("Provide either `url` (for HTTP/SSE MCP) or `command` (for stdio MCP)".into());
        }
    };

    let transport = args
        .get("transport")
        .and_then(Value::as_str)
        .map(|s| s.trim().to_ascii_lowercase());
    let sse = transport.as_deref() == Some("sse");
    let headers = parse_string_map(args.get("headers"));
    let env = parse_string_map(args.get("env"));
    let harnesses: Vec<String> = args
        .get("harnesses")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let has_static_auth = headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization"));
    let explicit_oauth = args.get("oauth");
    let mut oauth_flag = false;
    let mut oauth_config = None;
    let mut auto_detected_oauth = false;

    if is_http {
        match explicit_oauth {
            Some(Value::Bool(true)) => oauth_flag = true,
            Some(Value::Bool(false)) => {}
            Some(v @ Value::Object(_)) => oauth_config = Some(v.clone()),
            _ if !has_static_auth => {
                let probe_url = target.clone();
                if git::off_thread(move || oauth::probe_requires_oauth(&probe_url)).await {
                    oauth_flag = true;
                    auto_detected_oauth = true;
                }
            }
            _ => {}
        }
    }

    let opts = AddMcpServerOptions {
        oauth: oauth_flag,
        oauth_config,
        sse,
        headers,
        env,
        harnesses,
    };
    let entry = config::add_server(name, &target, &opts)?;

    let should_start_auth = args.get("startAuth").and_then(Value::as_bool).unwrap_or(true);
    let mut auth_started = false;
    if should_start_auth && oauth::status_for(&entry).is_gated() {
        oauth::start_auth(entry.clone());
        auth_started = true;
    }

    let next_step = if auth_started {
        "Browser authentication was started. Once the user completes sign-in, run `@rivet/reload` (or click Reload) to load the server's tools into this session."
    } else if oauth::status_for(&entry).is_gated() {
        "Server requires authentication. Call `authenticateMcpServer` or have the user click Authenticate in `@rivet/mcp`, then run `@rivet/reload`."
    } else {
        "Server installed in Rivet's mcp.json. Tell the user to run `@rivet/reload` (or click Reload) to activate its tools in this session."
    };

    serde_json::to_string_pretty(&json!({
        "installed": entry.name,
        "transport": entry.config.transport_label(),
        "oauth": entry.oauth.is_some(),
        "autoDetectedOauth": auto_detected_oauth,
        "authStarted": auth_started,
        "nextStep": next_step,
    }))
    .map_err(|e| e.to_string())
}

fn remove_mcp_server(args: &Value) -> ToolResult {
    remove_mcp_server_in(&config::path(), &oauth::auth_dir(), args)
}

fn remove_mcp_server_in(config_path: &Path, auth_dir: &Path, args: &Value) -> ToolResult {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required string parameter `name`".to_owned())?;
    let entry = config::load_from(config_path)
        .into_iter()
        .find(|e| e.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| format!("No MCP server named `{name}` in mcp.json"))?;
    oauth::sign_out_in(auth_dir, &entry);
    config::remove_at(config_path, &entry.name)?;
    serde_json::to_string_pretty(&json!({
        "removed": entry.name,
        "nextStep": "Run `@rivet/reload` to drop its tools from the active session.",
    }))
    .map_err(|e| e.to_string())
}

fn authenticate_mcp_server(args: &Value) -> ToolResult {
    let name = args
        .get("name")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| "Missing required string parameter `name`".to_owned())?;
    let mut entry = config::load()
        .into_iter()
        .find(|e| e.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| format!("No MCP server named `{name}` in mcp.json"))?;
    if entry.oauth.is_none()
        && matches!(entry.config, McpServerConfig::Http { .. } | McpServerConfig::Sse { .. })
    {
        config::set_oauth(&entry.name, true)?;
        entry.oauth = Some(oauth::McpOAuthConfig::default());
    }
    if oauth::status_for(&entry) == McpAuthStatus::NotRequired {
        return Err(format!("MCP server `{}` does not use OAuth", entry.name));
    }
    oauth::mark_expired_in(&oauth::auth_dir(), &entry);
    oauth::start_auth(entry.clone());
    serde_json::to_string_pretty(&json!({
        "authenticating": entry.name,
        "nextStep": "Browser authentication started. Once sign-in completes, run `@rivet/reload` to load the server's tools.",
    }))
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn lists_and_removes_mcp_servers_without_leaking_secret_values() {
        let dir = std::env::temp_dir().join(format!("rivet-mcp-tools-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg = dir.join("mcp.json");
        let auth_dir = dir.join("mcp-auth");

        config::add_server_at(
            &cfg,
            "linear",
            "https://mcp.linear.app/mcp",
            &AddMcpServerOptions {
                headers: vec![("Authorization".into(), "Bearer super-secret-token".into())],
                ..Default::default()
            },
        )
        .unwrap();
        config::add_server_at(
            &cfg,
            "context7",
            "npx -y @upstash/context7-mcp",
            &AddMcpServerOptions {
                env: vec![("API_KEY".into(), "my-secret-env".into())],
                ..Default::default()
            },
        )
        .unwrap();

        let listed = list_mcp_servers_in(&cfg, &auth_dir).expect("list");
        assert!(listed.contains("\"linear\""));
        assert!(listed.contains("\"context7\""));
        assert!(listed.contains("\"Authorization\""));
        assert!(listed.contains("\"API_KEY\""));
        assert!(!listed.contains("super-secret-token"));
        assert!(!listed.contains("my-secret-env"));

        let removed = remove_mcp_server_in(&cfg, &auth_dir, &json!({ "name": "LINEAR" })).expect("remove");
        assert!(removed.contains("\"removed\": \"linear\""));
        assert!(config::load_by_name_from(&cfg, "linear").is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn builds_stdio_target_with_quoted_args() {
        assert_eq!(
            build_stdio_target("npx", &["-y".into(), "@upstash/context7-mcp".into()]),
            "npx -y @upstash/context7-mcp"
        );
        assert_eq!(
            build_stdio_target("node", &["/path with spaces/server.js".into()]),
            "node \"/path with spaces/server.js\""
        );
    }
}
