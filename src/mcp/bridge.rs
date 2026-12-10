//! Built-in stdio-to-Streamable-HTTP MCP bridge (`rvt-acpd --mcp-http-bridge`).
//!
//! Used automatically when an ACP agent (such as `agy acp`) does not advertise
//! `mcpCapabilities.http: true`. Unlike `mcp-remote`, this bridge **never**
//! opens a browser on missing or expired OAuth tokens — it reads and silently
//! refreshes tokens from Rivet's `mcp-auth` store, returning a clean JSON-RPC
//! error instructing the user to click **Authenticate** in Rivet if re-auth is
//! required.

use std::{
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    time::Duration,
};

use serde_json::{Value, json};

use crate::{
    acp::McpServerConfig,
    mcp::{
        config::{self, ConfiguredMcpServer},
        oauth::{self, HttpResponse},
    },
};

const BRIDGE_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Returns a `Stdio` command config that launches this Rivet binary as a
/// stdio-to-HTTP bridge for `server` when the target ACP agent lacks native
/// HTTP MCP support.
pub fn stdio_bridge_config(server: &McpServerConfig) -> Option<McpServerConfig> {
    let McpServerConfig::Http { name, url, headers } = server else {
        return None;
    };
    if name == "rivet" {
        return None;
    }
    let bin = bridge_binary()?;
    let mut args = vec!["--mcp-http-bridge".into(), name.clone(), "--url".into(), url.clone()];
    // Pass non-Authorization static headers in case the entry isn't in the
    // default `mcp.json` (e.g., custom test config); when the server is
    // present in `mcp.json`, the bridge reads fresh headers + live OAuth
    // tokens directly from disk on every request.
    for (k, v) in headers {
        if !k.eq_ignore_ascii_case("authorization") {
            args.push("--header".into());
            args.push(format!("{k}:{v}"));
        }
    }
    Some(McpServerConfig::Stdio {
        name: name.clone(),
        command: bin.to_string_lossy().into_owned(),
        args,
        env: Vec::new(),
    })
}

fn bridge_binary() -> Option<PathBuf> {
    let link = crate::settings::data_dir().join("rvt-acpd");
    if link.is_file() {
        return Some(link);
    }
    std::env::current_exe().ok()
}

/// CLI entrypoint for `--mcp-http-bridge <name> [--url <url>] [--header K:V] [--config <path>] [--auth-dir <dir>]`.
pub fn run_cli(args: &[String]) -> io::Result<()> {
    let parsed = parse_cli_args(args)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    let stdin = io::stdin();
    let stdout = io::stdout();
    run_stdio_loop(&parsed, stdin.lock(), stdout.lock())
}

#[derive(Debug, Clone)]
pub(crate) struct BridgeArgs {
    pub name: String,
    pub fallback_url: Option<String>,
    pub fallback_headers: Vec<(String, String)>,
    pub config_path: PathBuf,
    pub auth_dir: PathBuf,
}

fn parse_cli_args(args: &[String]) -> Result<BridgeArgs, String> {
    let mut name: Option<String> = None;
    let mut fallback_url: Option<String> = None;
    let mut fallback_headers = Vec::new();
    let mut config_path: Option<PathBuf> = None;
    let mut auth_dir: Option<PathBuf> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--url" => {
                fallback_url = args.get(i + 1).cloned();
                i += 2;
            }
            "--header" => {
                if let Some(val) = args.get(i + 1) {
                    if let Some((k, v)) = val.split_once(':') {
                        fallback_headers.push((k.trim().to_owned(), v.trim().to_owned()));
                    }
                }
                i += 2;
            }
            "--config" => {
                config_path = args.get(i + 1).map(PathBuf::from);
                i += 2;
            }
            "--auth-dir" => {
                auth_dir = args.get(i + 1).map(PathBuf::from);
                i += 2;
            }
            other if !other.starts_with("--") && name.is_none() => {
                name = Some(other.to_owned());
                i += 1;
            }
            _ => {
                i += 1;
            }
        }
    }

    let name = name.ok_or("Missing MCP server name for --mcp-http-bridge")?;
    let config_path = config_path.unwrap_or_else(config::path);
    let auth_dir = auth_dir.unwrap_or_else(oauth::auth_dir);
    Ok(BridgeArgs {
        name,
        fallback_url,
        fallback_headers,
        config_path,
        auth_dir,
    })
}

pub(crate) fn run_stdio_loop(
    args: &BridgeArgs,
    mut input: impl BufRead,
    mut output: impl Write,
) -> io::Result<()> {
    let mut session_id: Option<String> = None;
    let mut line = String::new();
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let req_id = msg.get("id").filter(|v| !v.is_null()).cloned();

        let entry = config::load_by_name_from(&args.config_path, &args.name);
        let Some((url, base_headers, oauth_entry)) = resolve_target(args, entry) else {
            if let Some(id) = req_id {
                write_rpc_error(
                    &mut output,
                    id,
                    -32001,
                    &format!("MCP server '{}' is not configured as an HTTP server in mcp.json.", args.name),
                )?;
            }
            continue;
        };

        let resp = match send_bridged_request(
            &url,
            &base_headers,
            oauth_entry.as_ref(),
            &args.auth_dir,
            session_id.as_deref(),
            trimmed.as_bytes(),
        ) {
            Ok(r) => r,
            Err(err_msg) => {
                if let Some(id) = req_id {
                    write_rpc_error(&mut output, id, -32001, &err_msg)?;
                }
                continue;
            }
        };

        if let Some(sid) = resp.header("mcp-session-id").filter(|s| !s.is_empty()) {
            session_id = Some(sid.to_owned());
        }

        if resp.status == 202 || resp.status == 204 || resp.body.is_empty() {
            continue;
        }

        if !(200..300).contains(&resp.status) {
            if let Some(id) = req_id {
                let msg = if resp.status == 401 {
                    format!(
                        "MCP server '{}' requires authentication (HTTP 401). Click Authenticate in Rivet's MCP menu.",
                        args.name
                    )
                } else {
                    format!("MCP server '{}' returned HTTP {}", args.name, resp.status)
                };
                write_rpc_error(&mut output, id, -32001, &msg)?;
            }
            continue;
        }

        let content_type = resp.header("content-type").unwrap_or("");
        if content_type.to_ascii_lowercase().contains("text/event-stream") {
            for event_json in extract_sse_data_lines(&resp.body) {
                writeln!(output, "{event_json}")?;
            }
            output.flush()?;
        } else if let Ok(val) = serde_json::from_slice::<Value>(&resp.body) {
            match val {
                Value::Array(items) => {
                    for item in items {
                        writeln!(output, "{item}")?;
                    }
                }
                single => {
                    writeln!(output, "{single}")?;
                }
            }
            output.flush()?;
        }
    }
    Ok(())
}

fn resolve_target(
    args: &BridgeArgs,
    entry: Option<ConfiguredMcpServer>,
) -> Option<(String, Vec<(String, String)>, Option<ConfiguredMcpServer>)> {
    if let Some(e) = entry {
        if let McpServerConfig::Http { url, headers, .. } = &e.config {
            let url = url.clone();
            let headers = headers.clone();
            let oauth_entry = e.oauth.is_some().then_some(e);
            return Some((url, headers, oauth_entry));
        }
    }
    args.fallback_url
        .as_ref()
        .map(|u| (u.clone(), args.fallback_headers.clone(), None))
}

fn send_bridged_request(
    url: &str,
    base_headers: &[(String, String)],
    oauth_entry: Option<&ConfiguredMcpServer>,
    auth_dir: &Path,
    session_id: Option<&str>,
    body: &[u8],
) -> Result<HttpResponse, String> {
    let token = if let Some(entry) = oauth_entry {
        let Some(tok) = oauth::resolve_access_token_in(auth_dir, entry) else {
            return Err(format!(
                "MCP server '{}' requires authentication. Click Authenticate in Rivet's MCP menu.",
                entry.name
            ));
        };
        Some(tok)
    } else {
        None
    };

    let resp = post_mcp_json(url, base_headers, token.as_deref(), session_id, body)?;

    // On 401 for an OAuth-managed server, attempt ONE silent refresh (never
    // opening a browser). If refresh fails, mark the token expired so Rivet's
    // UI prompts the user to re-authenticate manually.
    if resp.status == 401 {
        if let Some(entry) = oauth_entry {
            match oauth::force_refresh_in(auth_dir, entry) {
                Ok(new_tok) => {
                    return post_mcp_json(url, base_headers, Some(&new_tok), session_id, body);
                }
                Err(_) => {
                    oauth::mark_expired_in(auth_dir, entry);
                    return Err(format!(
                        "MCP server '{}' authentication expired. Click Authenticate in Rivet's MCP menu.",
                        entry.name
                    ));
                }
            }
        }
    }

    Ok(resp)
}

fn post_mcp_json(
    url: &str,
    base_headers: &[(String, String)],
    bearer_token: Option<&str>,
    session_id: Option<&str>,
    body: &[u8],
) -> Result<HttpResponse, String> {
    let mut owned_headers: Vec<(String, String)> = vec![
        ("Content-Type".into(), "application/json".into()),
        ("Accept".into(), "application/json, text/event-stream".into()),
    ];
    for (k, v) in base_headers {
        if bearer_token.is_some() && k.eq_ignore_ascii_case("authorization") {
            continue;
        }
        owned_headers.push((k.clone(), v.clone()));
    }
    if let Some(tok) = bearer_token {
        owned_headers.push(("Authorization".into(), format!("Bearer {tok}")));
    }
    if let Some(sid) = session_id {
        owned_headers.push(("Mcp-Session-Id".into(), sid.to_owned()));
    }
    let header_refs: Vec<(&str, &str)> = owned_headers
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    oauth::http_request("POST", url, &header_refs, Some(body), BRIDGE_REQUEST_TIMEOUT)
}

fn write_rpc_error(output: &mut impl Write, id: Value, code: i64, message: &str) -> io::Result<()> {
    let err = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message },
    });
    writeln!(output, "{err}")?;
    output.flush()
}

pub(crate) fn extract_sse_data_lines(body: &[u8]) -> Vec<String> {
    let text = String::from_utf8_lossy(body);
    let mut out = Vec::new();
    let mut event_data = Vec::new();
    for raw_line in text.lines() {
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() {
            if !event_data.is_empty() {
                let joined = event_data.join("\n");
                if let Ok(val) = serde_json::from_str::<Value>(&joined) {
                    out.push(val.to_string());
                }
                event_data.clear();
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("data:") {
            event_data.push(rest.trim_start().to_owned());
        }
    }
    if !event_data.is_empty() {
        let joined = event_data.join("\n");
        if let Ok(val) = serde_json::from_str::<Value>(&joined) {
            out.push(val.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs,
        io::{Cursor, Read},
        net::TcpListener,
        thread,
    };

    #[test]
    fn extracts_sse_json_events_into_compact_lines() {
        let sse = b"event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"ok\":true}}\n\ndata: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{}}\n\n";
        let lines = extract_sse_data_lines(sse);
        assert_eq!(lines.len(), 2);
        assert!(lines[0].contains("\"id\":1"));
        assert!(lines[1].contains("\"id\":2"));
    }

    #[test]
    fn bridge_forwards_json_and_refreshes_on_401_without_browser() {
        let mock = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = mock.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{port}");
        let mcp_url = format!("{origin}/mcp");
        let token_url = format!("{origin}/token");

        let srv = thread::spawn(move || {
            for _ in 0..3 {
                let Ok((mut stream, _)) = mock.accept() else { break };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let target = req.lines().next().and_then(|l| l.split_whitespace().nth(1)).unwrap_or("/");
                if target == "/mcp" && req.contains("Bearer expired_tok") {
                    let _ = write!(
                        stream,
                        "HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                } else if target == "/token" {
                    let body = r#"{"access_token":"fresh_tok","refresh_token":"ref_2","expires_in":3600}"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                } else if target == "/mcp" && req.contains("Bearer fresh_tok") {
                    let body = r#"{"jsonrpc":"2.0","id":1,"result":{"tools":[]}}"#;
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nMcp-Session-Id: sess-1\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            }
        });

        let dir = std::env::temp_dir().join(format!("rivet-bridge-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("mcp.json");
        let auth_dir = dir.join("mcp-auth");
        fs::write(
            &cfg_path,
            serde_json::to_string_pretty(&json!({
                "mcpServers": {
                    "slack": {
                        "type": "http",
                        "url": mcp_url,
                        "oauth": { "clientId": "cid" }
                    }
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let oauth_cfg = oauth::McpOAuthConfig { client_id: Some("cid".into()), ..Default::default() };
        let stored = oauth::StoredOAuthState {
            server_url: mcp_url.clone(),
            access_token: "expired_tok".into(),
            token_type: Some("Bearer".into()),
            refresh_token: Some("ref_1".into()),
            expires_at: Some(u64::MAX / 2),
            scope: None,
            client_id: Some("cid".into()),
            client_secret: None,
            token_endpoint: Some(token_url),
            authorization_server: Some(origin),
            resource: None,
            refresh_failed: false,
        };
        oauth::write_stored_state(&oauth::token_path_in(&auth_dir, &mcp_url, &oauth_cfg), &stored).unwrap();

        let bridge_args = BridgeArgs {
            name: "slack".into(),
            fallback_url: None,
            fallback_headers: Vec::new(),
            config_path: cfg_path,
            auth_dir,
        };
        let input = Cursor::new(b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"tools/list\"}\n");
        let mut out = Vec::new();
        run_stdio_loop(&bridge_args, input, &mut out).unwrap();

        let out_str = String::from_utf8(out).unwrap();
        assert!(out_str.contains("\"tools\":[]"), "unexpected bridge output: {out_str}");

        let _ = srv.join();
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bridge_returns_auth_required_error_when_unauthenticated() {
        let dir = std::env::temp_dir().join(format!("rivet-bridge-unauth-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let cfg_path = dir.join("mcp.json");
        let auth_dir = dir.join("mcp-auth");
        fs::write(
            &cfg_path,
            r#"{"mcpServers":{"slack":{"type":"http","url":"http://127.0.0.1:9/mcp","oauth":true}}}"#,
        )
        .unwrap();

        let bridge_args = BridgeArgs {
            name: "slack".into(),
            fallback_url: None,
            fallback_headers: Vec::new(),
            config_path: cfg_path,
            auth_dir,
        };
        let input = Cursor::new(b"{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"initialize\"}\n");
        let mut out = Vec::new();
        run_stdio_loop(&bridge_args, input, &mut out).unwrap();

        let out_str = String::from_utf8(out).unwrap();
        assert!(out_str.contains("\"id\":7"));
        assert!(out_str.contains("requires authentication"));

        let _ = fs::remove_dir_all(&dir);
    }
}
