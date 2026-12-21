//! Rivet's MCP server (streamable HTTP transport): the `rivet` server every
//! agent reaches at `http://127.0.0.1:41779/mcp`
//! (`~/.omp/agent/mcp.json`, `~/.claude.json`, `~/.codex/config.toml`). JSON-RPC over `POST /mcp`,
//! batches allowed, notifications answered 202; `GET` 405, `DELETE` 204.
//!
//! A listener thread takes connections, one thread each. `initialize` and
//! `tools/list` are answered there; a `tools/call` crosses to the engine
//! thread, which owns every signal and the PTY table, over a channel drained
//! by a task of the app ([`spawn_root`]), and its answer comes back on a
//! channel of its own, waited on for 10 s (120 s a command for the palette's
//! slow verbs).
//!
//! The tool schemas live in `tools.json`; only tools Rivet backs are listed.
//! `startAgents` starts whatever agent the user's `agentCommand` is,
//! `saveNote` saves a rivet note, and `tack` creates both a workspace tab
//! and a rivet note for it. The web tab tools (`browse`,
//! `getInspectedElement`) cover what Rivet's web tabs can do.
//!
//! A request carrying an `Origin` that is not this machine is refused: a web
//! page could otherwise post to it and type into terminals.

pub mod bridge;
pub mod config;
mod editor;
mod notes;
pub mod oauth;
mod remote;
mod secrets;
mod servers;
mod terminals;
mod web;
mod workspace;

use std::{
    io::{BufRead, BufReader, Write},
    net::{TcpListener, TcpStream},
    sync::mpsc,
    thread,
    time::Duration,
};

use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::{hub::engine::spawn_root, state::Shell};

/// Fixed, because `claude mcp add`, `codex mcp add` and omp's `mcp.json` store a literal URL.
pub const PORT: u16 = 41779;
/// How long to wait before binding the port again when another process holds it.
const RETRY: Duration = Duration::from_secs(5);
/// How long a tool call may take before its caller is told it timed out.
const TIMEOUT: Duration = Duration::from_secs(10);
/// The same, per command of a `runCommand` batch (or branch of `createWorktrees` / `tack`), at most ten.
const SLOW_TIMEOUT: Duration = Duration::from_secs(120);
/// A request body past this is refused rather than read.
const MAX_BODY: usize = 8 << 20;

const TOOLS_JSON: &str = include_str!("tools.json");

/// A tool's answer: its text, or an error the caller sees as `isError`.
pub type ToolResult = Result<String, String>;

/// Identity attached by Rivet when an ACP agent tab connects to Rivet's MCP server.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Caller {
    pub agent_tab_id: Option<u64>,
    pub acp_daemon_id: Option<String>,
}

/// HTTP MCP server config Rivet hands to an ACP agent tab in `session/new`.
pub fn acp_server_for_tab(tab_id: u64) -> crate::acp::McpServerConfig {
    crate::acp::McpServerConfig::Http {
        name: "rivet".into(),
        url: format!("http://127.0.0.1:{PORT}/mcp?tab={tab_id}"),
        headers: vec![("X-Rivet-Tab".into(), tab_id.to_string())],
    }
}
struct Call {
    name: String,
    args: Value,
    caller: Caller,
    reply: mpsc::SyncSender<ToolResult>,
}

/// Starts the server: the listener thread, and the engine-side task that
/// runs each tool call against `shell`.
pub fn start(shell: Shell) {
    let (tx, rx) = unbounded_channel();
    spawn_root(serve_calls(shell, rx));
    let spawned = thread::Builder::new().name("mcp-listen".into()).spawn(move || listen(tx));
    if let Err(e) = spawned {
        eprintln!("rivet: mcp: could not start the listener: {e}");
    }
}

/// Each call as a task of its own, so a slow `runCommand` holds up nothing.
async fn serve_calls(shell: Shell, mut rx: UnboundedReceiver<Call>) {
    while let Some(call) = rx.recv().await {
        spawn_root(async move {
            let result = dispatch(shell, call.caller, &call.name, &call.args).await;
            let _ = call.reply.send(result);
        });
    }
}

async fn dispatch(shell: Shell, caller: Caller, name: &str, args: &Value) -> ToolResult {
    if let Some(r) = workspace::call(shell, name, args).await {
        return r;
    }
    if let Some(r) = terminals::call(shell, name, args).await {
        return r;
    }
    if let Some(r) = editor::call(shell, name, args).await {
        return r;
    }
    if let Some(r) = notes::call(shell, caller.clone(), name, args).await {
        return r;
    }
    if let Some(r) = secrets::call(shell, caller, name, args).await {
        return r;
    }
    if let Some(r) = servers::call(name, args).await {
        return r;
    }
    if let Some(r) = remote::call(shell, name, args).await {
        return r;
    }
    if let Some(r) = web::call(shell, name, args).await {
        return r;
    }
    Err(format!("Unknown tool: {name}"))
}

fn listen(tx: UnboundedSender<Call>) {
    let listener = loop {
        match TcpListener::bind(("127.0.0.1", PORT)) {
            Ok(l) => break l,
            Err(e) => {
                eprintln!("rivet: mcp: port {PORT} unavailable ({e}); retrying");
                thread::sleep(RETRY);
            }
        }
    };
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let tx = tx.clone();
        let _ = thread::Builder::new().name("mcp-conn".into()).spawn(move || {
            if let Err(e) = connection(stream, &tx) {
                eprintln!("rivet: mcp: {e}");
            }
        });
    }
}

struct Request {
    method: String,
    path: String,
    origin: Option<String>,
    tab_id: Option<u64>,
    acp_daemon_id: Option<String>,
    body: Vec<u8>,
}

/// One request per connection, answered with `Connection: close`.
fn connection(stream: TcpStream, tx: &UnboundedSender<Call>) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(30)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut out = stream;
    let Some(req) = read_request(&mut reader)? else {
        return respond(&mut out, 400, "Bad Request", None);
    };
    if req.origin.as_deref().is_some_and(|o| !is_local_origin(o)) {
        return respond(&mut out, 403, "Forbidden", None);
    }
    let path = req.path.split('?').next().unwrap_or("");
    match (req.method.as_str(), path) {
        ("POST", "/mcp") => {}
        ("GET", "/mcp") => return respond(&mut out, 405, "Method Not Allowed", None),
        ("DELETE", "/mcp") => return respond(&mut out, 204, "No Content", None),
        _ => return respond(&mut out, 404, "Not Found", None),
    }
    let Ok(msg) = serde_json::from_slice::<Value>(&req.body) else {
        let err = json!({ "jsonrpc": "2.0", "id": null, "error": { "code": -32700, "message": "Parse error" } });
        return respond(&mut out, 400, "Bad Request", Some(&err));
    };
    let caller = Caller {
        agent_tab_id: req.tab_id.or_else(|| query_tab_id(&req.path)),
        acp_daemon_id: req.acp_daemon_id.or_else(|| query_param(&req.path, "acp")),
    };
    let reply = match msg {
        Value::Array(batch) => {
            let replies: Vec<Value> = batch.iter().filter_map(|m| handle(m, caller.clone(), tx)).collect();
            (!replies.is_empty()).then_some(Value::Array(replies))
        }
        m => handle(&m, caller, tx),
    };
    match reply {
        Some(body) => respond(&mut out, 200, "OK", Some(&body)),
        None => respond(&mut out, 202, "Accepted", None),
    }
}

fn read_request(reader: &mut impl BufRead) -> std::io::Result<Option<Request>> {
    let mut line = String::new();
    if reader.read_line(&mut line)? == 0 {
        return Ok(None);
    }
    let mut parts = line.split_whitespace();
    let (Some(method), Some(path)) = (parts.next(), parts.next()) else { return Ok(None) };
    let (method, path) = (method.to_owned(), path.to_owned());
    let (mut length, mut origin, mut tab_id, mut acp_daemon_id) = (0usize, None, None, None);
    loop {
        line.clear();
        if reader.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        let header = line.trim_end();
        if header.is_empty() {
            break;
        }
        let Some((key, value)) = header.split_once(':') else { continue };
        let value = value.trim();
        if key.eq_ignore_ascii_case("content-length") {
            length = value.parse().unwrap_or(0);
        } else if key.eq_ignore_ascii_case("origin") {
            origin = Some(value.to_owned());
        } else if key.eq_ignore_ascii_case("x-rivet-tab") {
            tab_id = value.parse::<u64>().ok();
        } else if key.eq_ignore_ascii_case("x-rivet-acp-session") && !value.is_empty() {
            acp_daemon_id = Some(value.to_owned());
        }
    }
    if length > MAX_BODY {
        return Ok(None);
    }
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;
    Ok(Some(Request { method, path, origin, tab_id, acp_daemon_id, body }))
}

fn query_param(path: &str, name: &str) -> Option<String> {
    let query = path.split_once('?')?.1;
    query
        .split('&')
        .find_map(|pair| pair.split_once('=').filter(|(k, v)| *k == name && !v.is_empty()).map(|(_, v)| v.to_owned()))
}

fn query_tab_id(path: &str) -> Option<u64> {
    query_param(path, "tab").and_then(|v| v.parse::<u64>().ok())
}

/// `http://localhost:…`, `http://127.0.0.1:…`, `http://[::1]:…`; a page
/// anywhere else gets nothing.
fn is_local_origin(origin: &str) -> bool {
    let host = origin.split_once("://").map_or(origin, |(_, rest)| rest);
    let host = host.split('/').next().unwrap_or("");
    let host = if host.starts_with('[') {
        host.split(']').next().map_or(host, |h| h.trim_start_matches('['))
    } else {
        host.split(':').next().unwrap_or(host)
    };
    matches!(host, "localhost" | "127.0.0.1" | "::1")
}

fn respond(out: &mut TcpStream, status: u16, reason: &str, body: Option<&Value>) -> std::io::Result<()> {
    let body = body.map(|b| b.to_string()).unwrap_or_default();
    let kind = if body.is_empty() { "" } else { "Content-Type: application/json\r\n" };
    write!(out, "HTTP/1.1 {status} {reason}\r\n{kind}Content-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())?;
    out.flush()
}

/// One JSON-RPC message: its response, or `None` for a notification.
fn handle(msg: &Value, caller: Caller, tx: &UnboundedSender<Call>) -> Option<Value> {
    let id = msg.get("id").filter(|id| !id.is_null())?.clone();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    let result = match msg.get("method").and_then(Value::as_str).unwrap_or("") {
        "initialize" => Ok(initialize(&params)),
        "tools/list" => Ok(tools_list()),
        "tools/call" => tool_call(&params, caller, tx).map(|r| match r {
            Ok(text) => json!({ "content": [{ "type": "text", "text": text }] }),
            Err(text) => json!({ "content": [{ "type": "text", "text": text }], "isError": true }),
        }),
        method => {
            return Some(json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32601, "message": format!("Method not found: {method}") } }));
        }
    };
    Some(match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err(message) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32603, "message": message } }),
    })
}

/// Echoes the client's version: a mismatched echo makes strict clients bail.
fn initialize(params: &Value) -> Value {
    let version = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("2024-11-05");
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "rivet", "version": env!("CARGO_PKG_VERSION") },
    })
}

fn tools_list() -> Value {
    let tools: Vec<Value> = serde_json::from_str(TOOLS_JSON).expect("tools.json is valid JSON");
    json!({ "tools": tools })
}

/// Hands a call to the engine thread and waits for its answer. The outer
/// `Err` is a JSON-RPC error (no engine, timed out); the inner one is the
/// tool's own.
fn tool_call(params: &Value, caller: Caller, tx: &UnboundedSender<Call>) -> Result<ToolResult, String> {
    let name = params.get("name").and_then(Value::as_str).ok_or("tools/call needs a name")?.to_owned();
    let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
    let timeout = if matches!(name.as_str(), "runCommand" | "createWorktrees" | "tack") {
        let batch = ["command", "branches"].iter().find_map(|k| args.get(k)?.as_array().map(Vec::len)).unwrap_or(1);
        SLOW_TIMEOUT * batch.clamp(1, 10) as u32
    } else if matches!(name.as_str(), "addRemoteMachine" | "testRemoteMachine") {
        Duration::from_secs(25)
    } else {
        TIMEOUT
    };
    let (reply, answer) = mpsc::sync_channel(1);
    tx.send(Call { name: name.clone(), args, caller, reply }).map_err(|_| "Rivet is shutting down".to_owned())?;
    answer.recv_timeout(timeout).map_err(|_| format!("{name} timed out after {}s", timeout.as_secs()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_origins() {
        assert!(is_local_origin("http://localhost:3000"));
        assert!(is_local_origin("http://127.0.0.1"));
        assert!(is_local_origin("http://[::1]:8080"));
        assert!(!is_local_origin("https://evil.example"));
        assert!(!is_local_origin("http://localhost.evil.example"));
        assert!(!is_local_origin("null"));
    }

    #[test]
    fn every_tool_is_listed_once_with_a_schema() {
        let tools: Vec<Value> = serde_json::from_str(TOOLS_JSON).unwrap();
        let mut names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        for tool in &tools {
            assert!(tool["description"].is_string() && tool["inputSchema"].is_object(), "{} lacks a description or schema", tool["name"]);
        }
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), tools.len());
    }

    #[test]
    fn parses_tab_id_from_query_string() {
        assert_eq!(query_tab_id("/mcp?tab=42"), Some(42));
        assert_eq!(query_tab_id("/mcp?foo=bar&tab=7&baz=1"), Some(7));
        assert_eq!(query_tab_id("/mcp"), None);
        assert_eq!(query_tab_id("/mcp?tab=abc"), None);
    }

    #[test]
    fn read_request_extracts_rivet_tab_header_and_query() {
        let raw = b"POST /mcp?tab=9 HTTP/1.1\r\nHost: 127.0.0.1:41779\r\nX-Rivet-Tab: 42\r\nContent-Length: 2\r\n\r\n{}";
        let mut cursor = std::io::Cursor::new(&raw[..]);
        let req = read_request(&mut cursor).unwrap().unwrap();
        assert_eq!(req.tab_id, Some(42));
        assert_eq!(query_tab_id(&req.path), Some(9));
    }
}
