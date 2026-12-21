//! Native, user-initiated OAuth 2.1 (PKCE) authentication for MCP servers, plus
//! auth-state gating for legacy `mcp-remote` stdio entries.
//!
//! Rivet **never** opens a browser automatically on agent session startup or
//! token expiry. Unauthenticated OAuth servers are withheld from ACP agents
//! until the user explicitly clicks **Authenticate** on that server in the UI.

use std::{
    collections::{BTreeMap, HashMap},
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex, OnceLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{
    acp::McpServerConfig,
    mcp::config::{ConfiguredMcpServer, bump_revision},
    settings,
};

const AUTH_DIR_NAME: &str = "mcp-auth";
const AUTH_TIMEOUT: Duration = Duration::from_secs(180);
const REFRESH_SKEW_SECS: u64 = 60;

/// Optional `"oauth"` block on an HTTP or SSE entry in `mcp.json`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct McpOAuthConfig {
    pub client_id: Option<String>,
    pub client_secret: Option<String>,
    pub callback_port: Option<u16>,
    pub callback_path: Option<String>,
    pub redirect_uri: Option<String>,
    pub scopes: Vec<String>,
    pub authorization_server: Option<String>,
    pub authorize_params: BTreeMap<String, String>,
    pub skip_resource_parameter: bool,
}

/// High-level auth state displayed per MCP server in Settings and the composer
/// MCP popover.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpAuthStatus {
    /// Server does not use OAuth (plain stdio, HTTP without `oauth`, or
    /// `mcp-remote` with a static `Authorization` header).
    NotRequired,
    /// Server requires OAuth and has no cached token yet.
    NeedsAuth,
    /// User clicked Authenticate and the browser OAuth flow is in progress.
    Authenticating,
    /// Server has a cached access token (or refresh token) ready to use.
    Authenticated,
    /// Access token expired and could not be silently refreshed.
    Expired,
    /// The last user-initiated authentication attempt failed.
    Failed(String),
}

impl McpAuthStatus {
    pub fn is_gated(&self) -> bool {
        matches!(self, Self::NeedsAuth | Self::Authenticating | Self::Expired | Self::Failed(_))
    }
}

/// Persisted OAuth state for one native HTTP/SSE OAuth MCP server.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct StoredOAuthState {
    pub server_url: String,
    pub access_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_endpoint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorization_server: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<String>,
    #[serde(default)]
    pub refresh_failed: bool,
}

#[derive(Debug, Clone)]
enum AuthTarget {
    Native {
        server_name: String,
        url: String,
        oauth: McpOAuthConfig,
    },
    LegacyMcpRemote {
        token_path: PathBuf,
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    },
}

#[derive(Debug, Clone)]
enum FlowState {
    Running { cancel: Arc<AtomicBool> },
    Failed(String),
}

static FLOWS: OnceLock<Mutex<HashMap<String, FlowState>>> = OnceLock::new();
static TMP_SEQ: AtomicU64 = AtomicU64::new(1);

fn flows() -> &'static Mutex<HashMap<String, FlowState>> {
    FLOWS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Directory holding Rivet's native MCP OAuth token files (`<data_dir>/mcp-auth`).
pub fn auth_dir() -> PathBuf {
    settings::data_dir().join(AUTH_DIR_NAME)
}

/// Deterministic storage key for a native OAuth server entry.
pub fn server_storage_key(url: &str, oauth: &McpOAuthConfig) -> String {
    let mut material = String::from(url.trim());
    material.push('|');
    if let Some(id) = oauth.client_id.as_deref() {
        material.push_str(id.trim());
    }
    material.push('|');
    if let Some(auth_srv) = oauth.authorization_server.as_deref() {
        material.push_str(auth_srv.trim());
    }
    hex_lower(&sha256(material.as_bytes()))
}

/// Path to the persisted token file for a native OAuth server.
pub fn token_path_in(dir: &Path, url: &str, oauth: &McpOAuthConfig) -> PathBuf {
    dir.join(format!("{}.json", server_storage_key(url, oauth)))
}

/// Parses an optional `"oauth"` value from an `mcp.json` server object.
/// Accepts `"oauth": true` or `"oauth": { ... }`.
pub(crate) fn parse_oauth_config(val: Option<&Value>) -> Option<McpOAuthConfig> {
    let v = val?;
    match v {
        Value::Bool(true) => Some(McpOAuthConfig::default()),
        Value::Bool(false) | Value::Null => None,
        Value::Object(obj) => {
            let str_opt = |keys: &[&str]| -> Option<String> {
                keys.iter().find_map(|k| {
                    obj.get(*k)
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                })
            };
            let client_id = str_opt(&["clientId", "client_id"]);
            let client_secret = str_opt(&["clientSecret", "client_secret"]);
            let callback_port = obj
                .get("callbackPort")
                .or_else(|| obj.get("callback_port"))
                .and_then(Value::as_u64)
                .and_then(|n| u16::try_from(n).ok());
            let callback_path = str_opt(&["callbackPath", "callback_path"]);
            let redirect_uri = str_opt(&["redirectUri", "redirect_uri"]);
            let authorization_server = str_opt(&["authorizationServer", "authorization_server"]);
            let skip_resource_parameter = obj
                .get("skipResourceParameter")
                .or_else(|| obj.get("skip_resource_parameter"))
                .and_then(Value::as_bool)
                .unwrap_or(false);

            let scopes = if let Some(arr) = obj.get("scopes").and_then(Value::as_array) {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect()
            } else if let Some(s) = str_opt(&["scope", "scopes"]) {
                s.split_whitespace().map(str::to_owned).collect()
            } else {
                Vec::new()
            };

            let mut authorize_params = BTreeMap::new();
            if let Some(params) = obj
                .get("authorizeParams")
                .or_else(|| obj.get("authorize_params"))
                .and_then(Value::as_object)
            {
                for (k, v) in params {
                    if let Some(s) = v.as_str() {
                        authorize_params.insert(k.clone(), s.to_owned());
                    }
                }
            }

            Some(McpOAuthConfig {
                client_id,
                client_secret,
                callback_port,
                callback_path,
                redirect_uri,
                scopes,
                authorization_server,
                authorize_params,
                skip_resource_parameter,
            })
        }
        _ => None,
    }
}

/// Identifies whether a configured MCP server uses native Rivet OAuth or legacy
/// interactive `mcp-remote` OAuth.
fn classify_server(entry: &ConfiguredMcpServer) -> Option<AuthTarget> {
    if let Some(oauth) = &entry.oauth {
        let url = match &entry.config {
            McpServerConfig::Http { url, .. } | McpServerConfig::Sse { url, .. } => url.clone(),
            McpServerConfig::Stdio { .. } => return None,
        };
        return Some(AuthTarget::Native {
            server_name: entry.name.clone(),
            url,
            oauth: oauth.clone(),
        });
    }
    if let McpServerConfig::Stdio { command, args, env, .. } = &entry.config {
        if let Some(token_path) = legacy_mcp_remote_token_path(command, args, env) {
            return Some(AuthTarget::LegacyMcpRemote {
                token_path,
                command: command.clone(),
                args: args.clone(),
                env: env.clone(),
            });
        }
    }
    None
}

/// Returns whether a server is a legacy `mcp-remote` stdio command without a
/// static `Authorization` header, and if so returns its `mcp-remote` token path.
pub(crate) fn legacy_mcp_remote_token_path(
    command: &str,
    args: &[String],
    env: &[(String, String)],
) -> Option<PathBuf> {
    let cmd_base = Path::new(command)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(command);

    let after_remote: &[String] = if cmd_base == "mcp-remote" {
        args
    } else if matches!(cmd_base, "npx" | "npm" | "bunx" | "pnpm" | "yarn") {
        let idx = args.iter().position(|a| a == "mcp-remote" || a.starts_with("mcp-remote@"))?;
        &args[idx + 1..]
    } else {
        return None;
    };

    // Parse positional URL and relevant flags matching `mcp-remote`'s `getServerUrlHash`.
    let mut server_url: Option<String> = None;
    let mut authorize_resource: Option<String> = None;
    let mut client_metadata_url: Option<String> = None;
    let mut token_endpoint: Option<String> = None;
    let mut authorization_server: Option<String> = None;
    let mut headers: BTreeMap<String, String> = BTreeMap::new();
    let mut authorize_params: BTreeMap<String, String> = BTreeMap::new();
    let mut has_static_auth = false;

    let mut i = 0;
    while i < after_remote.len() {
        let arg = &after_remote[i];
        match arg.as_str() {
            "--header" => {
                if let Some(val) = after_remote.get(i + 1) {
                    if let Some((k, v)) = val.split_once(':') {
                        let key = k.trim();
                        if key.eq_ignore_ascii_case("authorization") {
                            has_static_auth = true;
                        }
                        headers.insert(key.to_owned(), v.trim().to_owned());
                    }
                    i += 2;
                    continue;
                }
            }
            "--resource" => {
                if let Some(val) = after_remote.get(i + 1) {
                    authorize_resource = Some(val.clone());
                    i += 2;
                    continue;
                }
            }
            "--client-metadata-url" => {
                if let Some(val) = after_remote.get(i + 1) {
                    client_metadata_url = Some(val.clone());
                    i += 2;
                    continue;
                }
            }
            "--token-endpoint" => {
                if let Some(val) = after_remote.get(i + 1) {
                    token_endpoint = Some(val.clone());
                    i += 2;
                    continue;
                }
            }
            "--authorization-server" => {
                if let Some(val) = after_remote.get(i + 1) {
                    authorization_server = Some(val.clone());
                    i += 2;
                    continue;
                }
            }
            "--authorize-params" => {
                if let Some(val) = after_remote.get(i + 1) {
                    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(val) {
                        for (k, v) in map {
                            if let Some(s) = v.as_str() {
                                authorize_params.insert(k, s.to_owned());
                            }
                        }
                    }
                    i += 2;
                    continue;
                }
            }
            "--no-oauth" => return None,
            "--host" | "--callback-path" | "--static-oauth-client-info" | "--static-oauth-client-metadata"
            | "--transport" | "--auth-timeout" | "--auth-success-url" | "--bind-host" => {
                i += 2;
                continue;
            }
            _ if arg.starts_with("--") => {
                i += 1;
                continue;
            }
            _ => {
                if server_url.is_none() && (arg.starts_with("http://") || arg.starts_with("https://")) {
                    server_url = Some(arg.clone());
                }
            }
        }
        i += 1;
    }

    if has_static_auth {
        return None;
    }
    let server_url = server_url?;
    let hash = mcp_remote_server_hash(
        &server_url,
        authorize_resource.as_deref(),
        &headers,
        &authorize_params,
        client_metadata_url.as_deref(),
        token_endpoint.as_deref(),
        authorization_server.as_deref(),
    );

    let base_dir = env
        .iter()
        .find(|(k, _)| k == "MCP_REMOTE_CONFIG_DIR")
        .map(|(_, v)| PathBuf::from(v))
        .or_else(|| std::env::var_os("MCP_REMOTE_CONFIG_DIR").map(PathBuf::from))
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_else(std::env::temp_dir).join(".mcp-auth"));

    Some(base_dir.join("mcp-remote-v1").join(format!("{hash}_tokens.json")))
}

/// Computes `mcp-remote`'s `getServerUrlHash` (MD5 of `|`-joined components).
pub(crate) fn mcp_remote_server_hash(
    server_url: &str,
    authorize_resource: Option<&str>,
    headers: &BTreeMap<String, String>,
    authorize_params: &BTreeMap<String, String>,
    client_metadata_url: Option<&str>,
    token_endpoint: Option<&str>,
    authorization_server: Option<&str>,
) -> String {
    let mut parts = vec![server_url.to_owned()];
    if let Some(res) = authorize_resource.filter(|s| !s.is_empty()) {
        parts.push(res.to_owned());
    }
    if !authorize_params.is_empty() {
        if let Ok(s) = serde_json::to_string(authorize_params) {
            parts.push(s);
        }
    }
    if !headers.is_empty() {
        if let Ok(s) = serde_json::to_string(headers) {
            parts.push(s);
        }
    }
    if let Some(u) = client_metadata_url.filter(|s| !s.is_empty()) {
        parts.push(u.to_owned());
    }
    if let Some(t) = token_endpoint.filter(|s| !s.is_empty()) {
        parts.push(t.to_owned());
    }
    if let Some(a) = authorization_server.filter(|s| !s.is_empty()) {
        parts.push(format!("authorization-server={a}"));
    }
    hex_lower(&md5(parts.join("|").as_bytes()))
}

/// Returns the current [`McpAuthStatus`] for a configured server entry using
/// Rivet's default auth directory.
pub fn status_for(entry: &ConfiguredMcpServer) -> McpAuthStatus {
    status_for_in(&auth_dir(), entry)
}

/// Returns the current [`McpAuthStatus`] for a configured server entry using
/// the given native auth directory.
pub fn status_for_in(dir: &Path, entry: &ConfiguredMcpServer) -> McpAuthStatus {
    let Some(target) = classify_server(entry) else {
        return McpAuthStatus::NotRequired;
    };

    if let Ok(map) = flows().lock() {
        if let Some(flow) = map.get(&entry.name) {
            match flow {
                FlowState::Running { .. } => return McpAuthStatus::Authenticating,
                FlowState::Failed(err) => return McpAuthStatus::Failed(err.clone()),
            }
        }
    }

    match target {
        AuthTarget::Native { url, oauth, .. } => {
            let path = token_path_in(dir, &url, &oauth);
            let Some(stored) = read_stored_state(&path) else {
                return McpAuthStatus::NeedsAuth;
            };
            if stored.refresh_failed {
                return McpAuthStatus::Expired;
            }
            if stored.access_token.is_empty() {
                return McpAuthStatus::NeedsAuth;
            }
            if is_expired(&stored, 0) && stored.refresh_token.is_none() {
                return McpAuthStatus::Expired;
            }
            McpAuthStatus::Authenticated
        }
        AuthTarget::LegacyMcpRemote { token_path, .. } => {
            if legacy_token_exists(&token_path) {
                McpAuthStatus::Authenticated
            } else {
                McpAuthStatus::NeedsAuth
            }
        }
    }
}

/// Reads an access token for `entry` from disk without ever opening a browser.
/// Returns `Some(token)` if a non-expired token exists or can be silently
/// refreshed; returns `None` if authentication is required or failed.
pub fn resolve_access_token_in(dir: &Path, entry: &ConfiguredMcpServer) -> Option<String> {
    let AuthTarget::Native { url, oauth, .. } = classify_server(entry)? else {
        return None;
    };
    let path = token_path_in(dir, &url, &oauth);
    let stored = read_stored_state(&path)?;
    if stored.refresh_failed || stored.access_token.is_empty() {
        return None;
    }
    if !is_expired(&stored, REFRESH_SKEW_SECS) {
        return Some(stored.access_token);
    }
    // Attempt silent refresh only; never open a browser.
    refresh_stored_token(&path, &stored).ok().map(|s| s.access_token)
}

/// Non-blocking check used when building `servers_for_tab`: reads the cached
/// token from disk without network I/O or browser launches.
pub fn cached_access_token_in(dir: &Path, entry: &ConfiguredMcpServer) -> Option<String> {
    let AuthTarget::Native { url, oauth, .. } = classify_server(entry)? else {
        return None;
    };
    let path = token_path_in(dir, &url, &oauth);
    let stored = read_stored_state(&path)?;
    if stored.refresh_failed || stored.access_token.is_empty() {
        return None;
    }
    if is_expired(&stored, 0) && stored.refresh_token.is_none() {
        return None;
    }
    Some(stored.access_token)
}

/// Attempts one silent token refresh (e.g. after receiving HTTP 401 from an
/// MCP server). Marks the stored token as failed/expired if refresh fails,
/// and **never** opens a browser.
pub fn force_refresh_in(dir: &Path, entry: &ConfiguredMcpServer) -> Result<String, String> {
    let AuthTarget::Native { url, oauth, .. } = classify_server(entry).ok_or("Server does not use native OAuth")? else {
        return Err("Server does not use native OAuth".into());
    };
    let path = token_path_in(dir, &url, &oauth);
    let stored = read_stored_state(&path).ok_or("No cached OAuth token")?;
    refresh_stored_token(&path, &stored).map(|s| s.access_token)
}

/// Marks a native OAuth server's stored token as expired/needing re-auth (never
/// opening a browser).
pub fn mark_expired_in(dir: &Path, entry: &ConfiguredMcpServer) {
    let Some(AuthTarget::Native { url, oauth, .. }) = classify_server(entry) else {
        return;
    };
    let path = token_path_in(dir, &url, &oauth);
    if let Some(mut stored) = read_stored_state(&path) {
        stored.refresh_failed = true;
        let _ = write_stored_state(&path, &stored);
        bump_revision();
    }
}

/// Starts an explicit, user-initiated OAuth flow for one MCP server on a
/// background thread. This is the **only** place in Rivet that opens a browser
/// for MCP authentication.
pub fn start_auth(entry: ConfiguredMcpServer) {
    start_auth_in(auth_dir(), entry);
}

pub fn start_auth_in(dir: PathBuf, entry: ConfiguredMcpServer) {
    let Some(target) = classify_server(&entry) else {
        return;
    };
    let cancel = Arc::new(AtomicBool::new(false));
    {
        let Ok(mut map) = flows().lock() else { return };
        if matches!(map.get(&entry.name), Some(FlowState::Running { .. })) {
            return;
        }
        map.insert(entry.name.clone(), FlowState::Running { cancel: cancel.clone() });
    }
    bump_revision();

    let name = entry.name.clone();
    let _ = thread::Builder::new().name(format!("mcp-oauth-{name}")).spawn(move || {
        let result = match target {
            AuthTarget::Native { server_name, url, oauth } => {
                run_native_oauth_flow(&dir, &server_name, &url, &oauth, &cancel, open_browser)
            }
            AuthTarget::LegacyMcpRemote { token_path, command, args, env, .. } => {
                run_legacy_mcp_remote_auth(&token_path, &command, &args, &env, &cancel)
            }
        };
        if let Ok(mut map) = flows().lock() {
            match result {
                Ok(()) => {
                    map.remove(&name);
                }
                Err(e) if cancel.load(Ordering::Relaxed) => {
                    let _ = e;
                    map.remove(&name);
                }
                Err(e) => {
                    map.insert(name.clone(), FlowState::Failed(e));
                }
            }
        }
        bump_revision();
    });
}

/// Cancels an in-flight OAuth flow (or clears a failed state) for `server_name`.
pub fn cancel_auth(server_name: &str) {
    if let Ok(mut map) = flows().lock() {
        if let Some(FlowState::Running { cancel }) = map.remove(server_name) {
            cancel.store(true, Ordering::Relaxed);
        }
    }
    bump_revision();
}

/// Removes cached OAuth tokens for `entry` and clears any error/in-flight state.
pub fn sign_out(entry: &ConfiguredMcpServer) {
    sign_out_in(&auth_dir(), entry);
}

pub fn sign_out_in(dir: &Path, entry: &ConfiguredMcpServer) {
    cancel_auth(&entry.name);
    let Some(target) = classify_server(entry) else {
        return;
    };
    match target {
        AuthTarget::Native { url, oauth, .. } => {
            let _ = fs::remove_file(token_path_in(dir, &url, &oauth));
        }
        AuthTarget::LegacyMcpRemote { token_path, .. } => {
            let _ = fs::remove_file(token_path);
        }
    }
    bump_revision();
}

fn legacy_token_exists(path: &Path) -> bool {
    let Ok(raw) = fs::read_to_string(path) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    val.get("access_token")
        .and_then(Value::as_str)
        .is_some_and(|s| !s.is_empty())
}

fn run_legacy_mcp_remote_auth(
    token_path: &Path,
    command: &str,
    args: &[String],
    env: &[(String, String)],
    cancel: &AtomicBool,
) -> Result<(), String> {
    let mut cmd = Command::new(command);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().map_err(|e| format!("Could not start {command}: {e}"))?;
    let deadline = Instant::now() + AUTH_TIMEOUT;
    let res = loop {
        if cancel.load(Ordering::Relaxed) {
            break Err("Authentication canceled".into());
        }
        if legacy_token_exists(token_path) {
            break Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            if legacy_token_exists(token_path) {
                break Ok(());
            }
            break Err(format!("{command} exited before completing sign-in ({status})"));
        }
        if Instant::now() >= deadline {
            break Err("Timed out waiting for browser sign-in".into());
        }
        thread::sleep(Duration::from_millis(200));
    };
    let _ = child.kill();
    let _ = child.wait();
    res
}

// ---------------------------------------------------------------------------
// Native OAuth 2.1 + MCP Discovery + PKCE flow
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct DiscoveredOAuth {
    authorization_server: String,
    authorization_endpoint: String,
    token_endpoint: String,
    registration_endpoint: Option<String>,
    resource: Option<String>,
    scopes_supported: Vec<String>,
}

pub(crate) fn run_native_oauth_flow(
    dir: &Path,
    server_name: &str,
    server_url: &str,
    oauth: &McpOAuthConfig,
    cancel: &AtomicBool,
    open_fn: impl FnOnce(&str) -> Result<(), String>,
) -> Result<(), String> {
    let discovered = discover_oauth(server_url, oauth)?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Authentication canceled".into());
    }

    let (listener, callback_path, redirect_uri) = bind_callback_listener(oauth)?;

    let existing = read_stored_state(&token_path_in(dir, server_url, oauth));
    let static_redirect = oauth.callback_port.is_some() || oauth.redirect_uri.is_some();
    let (client_id, client_secret) = if let Some(id) = oauth.client_id.clone() {
        (id, oauth.client_secret.clone())
    } else if (static_redirect || discovered.registration_endpoint.is_none())
        && existing.as_ref().and_then(|s| s.client_id.as_ref()).is_some()
    {
        let stored = existing.unwrap();
        (stored.client_id.unwrap(), stored.client_secret)
    } else if let Some(reg_ep) = discovered.registration_endpoint.as_deref() {
        register_dynamic_client(reg_ep, &redirect_uri)?
    } else {
        return Err("No clientId configured and server does not advertise dynamic client registration".into());
    };

    let verifier_bytes = random_bytes(32).map_err(|e| format!("Could not generate PKCE verifier: {e}"))?;
    let code_verifier = URL_SAFE_NO_PAD.encode(&verifier_bytes);
    let code_challenge = URL_SAFE_NO_PAD.encode(sha256(code_verifier.as_bytes()));
    let state_bytes = random_bytes(24).map_err(|e| format!("Could not generate OAuth state: {e}"))?;
    let state = URL_SAFE_NO_PAD.encode(&state_bytes);

    let scope = if !oauth.scopes.is_empty() {
        Some(oauth.scopes.join(" "))
    } else if !discovered.scopes_supported.is_empty() {
        Some(discovered.scopes_supported.join(" "))
    } else {
        None
    };

    let resource = if oauth.skip_resource_parameter {
        None
    } else {
        discovered.resource.clone()
    };

    let mut params: Vec<(String, String)> = vec![
        ("response_type".into(), "code".into()),
        ("client_id".into(), client_id.clone()),
        ("redirect_uri".into(), redirect_uri.clone()),
        ("code_challenge".into(), code_challenge),
        ("code_challenge_method".into(), "S256".into()),
        ("state".into(), state.clone()),
    ];
    if let Some(ref sc) = scope {
        params.push(("scope".into(), sc.clone()));
        if sc.split_whitespace().any(|s| s == "offline_access") && !oauth.authorize_params.contains_key("prompt") {
            params.push(("prompt".into(), "consent".into()));
        }
    }
    if let Some(ref res) = resource {
        params.push(("resource".into(), res.clone()));
    }
    for (k, v) in &oauth.authorize_params {
        params.push((k.clone(), v.clone()));
    }

    let auth_url = append_query_params(&discovered.authorization_endpoint, &params);
    open_fn(&auth_url)?;

    let code = wait_for_oauth_callback(&listener, &callback_path, &state, server_name, cancel)?;

    let mut token_params: Vec<(&str, String)> = vec![
        ("grant_type", "authorization_code".into()),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("code_verifier", code_verifier),
        ("client_id", client_id.clone()),
    ];
    if let Some(ref secret) = client_secret {
        token_params.push(("client_secret", secret.clone()));
    }
    if let Some(ref res) = resource {
        token_params.push(("resource", res.clone()));
    }

    let form_body = encode_form(&token_params);
    let resp = http_request(
        "POST",
        &discovered.token_endpoint,
        &[
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Accept", "application/json"),
        ],
        Some(form_body.as_bytes()),
        Duration::from_secs(20),
    )?;
    if !(200..300).contains(&resp.status) {
        return Err(format_oauth_http_error("Token exchange failed", &resp));
    }

    let token_json: Value = serde_json::from_slice(&resp.body)
        .map_err(|e| format!("Invalid token JSON from authorization server: {e}"))?;
    if let Some(err) = token_json.get("error").and_then(Value::as_str) {
        let desc = token_json.get("error_description").and_then(Value::as_str).unwrap_or("");
        return Err(if desc.is_empty() { format!("OAuth error: {err}") } else { format!("OAuth error: {err}: {desc}") });
    }
    let access_token = token_json
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("Authorization server response missing access_token")?
        .to_owned();
    let refresh_token = token_json
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let token_type = token_json
        .get("token_type")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let granted_scope = token_json
        .get("scope")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or(scope);
    let expires_at = token_json
        .get("expires_in")
        .and_then(Value::as_u64)
        .map(|secs| now_epoch_secs().saturating_add(secs));

    let stored = StoredOAuthState {
        server_url: server_url.to_owned(),
        access_token,
        token_type,
        refresh_token,
        expires_at,
        scope: granted_scope,
        client_id: Some(client_id),
        client_secret,
        token_endpoint: Some(discovered.token_endpoint),
        authorization_server: Some(discovered.authorization_server),
        resource,
        refresh_failed: false,
    };
    let path = token_path_in(dir, server_url, oauth);
    write_stored_state(&path, &stored)?;
    Ok(())
}

fn discover_oauth(server_url: &str, oauth: &McpOAuthConfig) -> Result<DiscoveredOAuth, String> {
    let (origin, path) = split_origin_and_path(server_url)
        .ok_or_else(|| format!("Invalid MCP server URL: {server_url}"))?;

    let mut resource_auth_server: Option<String> = None;
    let mut resource_indicator: Option<String> = None;
    let mut resource_scopes: Vec<String> = Vec::new();

    if oauth.authorization_server.is_none() {
        let mut prm_urls = Vec::new();
        let trimmed_path = path.trim_end_matches('/');
        if !trimmed_path.is_empty() && trimmed_path != "/" {
            prm_urls.push(format!("{origin}/.well-known/oauth-protected-resource{trimmed_path}"));
        }
        prm_urls.push(format!("{origin}/.well-known/oauth-protected-resource"));

        for prm_url in prm_urls {
            if let Ok(Some(meta)) = fetch_json_if_ok(&prm_url) {
                resource_indicator = meta
                    .get("resource")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                resource_auth_server = meta
                    .get("authorization_servers")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                if let Some(arr) = meta.get("scopes_supported").and_then(Value::as_array) {
                    resource_scopes = arr.iter().filter_map(Value::as_str).map(str::to_owned).collect();
                }
                break;
            }
        }
    }

    let auth_server = oauth
        .authorization_server
        .clone()
        .or(resource_auth_server)
        .unwrap_or_else(|| origin.clone());

    let (as_origin, as_path) = split_origin_and_path(&auth_server)
        .ok_or_else(|| format!("Invalid authorization server URL: {auth_server}"))?;
    let as_trimmed = as_path.trim_end_matches('/');
    let mut as_urls = Vec::new();
    if !as_trimmed.is_empty() && as_trimmed != "/" {
        as_urls.push(format!("{as_origin}/.well-known/oauth-authorization-server{as_trimmed}"));
        as_urls.push(format!("{as_origin}/.well-known/openid-configuration{as_trimmed}"));
        as_urls.push(format!("{as_origin}{as_trimmed}/.well-known/openid-configuration"));
    } else {
        as_urls.push(format!("{as_origin}/.well-known/oauth-authorization-server"));
        as_urls.push(format!("{as_origin}/.well-known/openid-configuration"));
    }

    let mut as_meta = None;
    for url in as_urls {
        if let Ok(Some(meta)) = fetch_json_if_ok(&url) {
            as_meta = Some(meta);
            break;
        }
    }

    let base_as = auth_server.trim_end_matches('/');
    let authorization_endpoint = as_meta
        .as_ref()
        .and_then(|m| m.get("authorization_endpoint"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{base_as}/authorize"));
    let token_endpoint = as_meta
        .as_ref()
        .and_then(|m| m.get("token_endpoint"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .unwrap_or_else(|| format!("{base_as}/token"));
    let registration_endpoint = as_meta
        .as_ref()
        .and_then(|m| m.get("registration_endpoint"))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let as_scopes: Vec<String> = as_meta
        .as_ref()
        .and_then(|m| m.get("scopes_supported"))
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();

    let scopes_supported = if !resource_scopes.is_empty() {
        resource_scopes
    } else {
        as_scopes
    };

    Ok(DiscoveredOAuth {
        authorization_server: auth_server,
        authorization_endpoint,
        token_endpoint,
        registration_endpoint,
        resource: resource_indicator.or_else(|| Some(server_url.to_owned())),
        scopes_supported,
    })
}

/// Lightweight non-interactive check (run off-thread) that returns `true` when
/// an HTTP/SSE MCP server advertises OAuth via Protected Resource Metadata
/// (RFC 9728) or an HTTP 401 `WWW-Authenticate: Bearer` challenge.
pub fn probe_requires_oauth(server_url: &str) -> bool {
    let Some((origin, path)) = split_origin_and_path(server_url) else {
        return false;
    };
    let timeout = Duration::from_secs(3);
    let trimmed_path = path.trim_end_matches('/');
    let mut prm_urls = Vec::new();
    if !trimmed_path.is_empty() && trimmed_path != "/" {
        prm_urls.push(format!("{origin}/.well-known/oauth-protected-resource{trimmed_path}"));
    }
    prm_urls.push(format!("{origin}/.well-known/oauth-protected-resource"));
    for prm_url in prm_urls {
        if let Ok(resp) = http_request("GET", &prm_url, &[("Accept", "application/json")], None, timeout) {
            if (200..300).contains(&resp.status) {
                if let Ok(meta) = serde_json::from_slice::<Value>(&resp.body) {
                    if meta
                        .get("authorization_servers")
                        .and_then(Value::as_array)
                        .is_some_and(|a| !a.is_empty())
                    {
                        return true;
                    }
                }
            }
        }
    }
    let probe_body = br#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"rivet-probe","version":"0.1.0"}}}"#;
    if let Ok(resp) = http_request(
        "POST",
        server_url,
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
        ],
        Some(probe_body),
        timeout,
    ) {
        if resp.status == 401 {
            if resp
                .header("www-authenticate")
                .is_some_and(|h| h.to_ascii_lowercase().contains("bearer"))
            {
                return true;
            }
        }
    }
    false
}

fn register_dynamic_client(registration_endpoint: &str, redirect_uri: &str) -> Result<(String, Option<String>), String> {
    let payload = json!({
        "client_name": "Rivet",
        "redirect_uris": [redirect_uri],
        "grant_types": ["authorization_code", "refresh_token"],
        "response_types": ["code"],
        "token_endpoint_auth_method": "none",
    });
    let body = serde_json::to_vec(&payload).map_err(|e| format!("Could not encode client registration: {e}"))?;
    let resp = http_request(
        "POST",
        registration_endpoint,
        &[
            ("Content-Type", "application/json"),
            ("Accept", "application/json"),
        ],
        Some(&body),
        Duration::from_secs(20),
    )?;
    if !(200..300).contains(&resp.status) {
        return Err(format_oauth_http_error("Dynamic client registration failed", &resp));
    }
    let val: Value = serde_json::from_slice(&resp.body)
        .map_err(|e| format!("Invalid client registration response: {e}"))?;
    let client_id = val
        .get("client_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("Client registration response missing client_id")?
        .to_owned();
    let client_secret = val
        .get("client_secret")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    Ok((client_id, client_secret))
}

fn bind_callback_listener(oauth: &McpOAuthConfig) -> Result<(TcpListener, String, String), String> {
    let raw_path = oauth.callback_path.as_deref().unwrap_or("/callback");
    let callback_path = if raw_path.starts_with('/') {
        raw_path.to_owned()
    } else {
        format!("/{raw_path}")
    };
    let port = oauth
        .callback_port
        .or_else(|| oauth.redirect_uri.as_deref().and_then(extract_port))
        .unwrap_or(0);
    let listener = TcpListener::bind(("127.0.0.1", port))
        .map_err(|e| format!("Could not bind OAuth callback port {port}: {e}"))?;
    let actual_port = listener
        .local_addr()
        .map_err(|e| format!("Could not read callback port: {e}"))?
        .port();
    listener
        .set_nonblocking(true)
        .map_err(|e| format!("Could not configure callback listener: {e}"))?;
    let redirect_uri = oauth
        .redirect_uri
        .clone()
        .unwrap_or_else(|| format!("http://localhost:{actual_port}{callback_path}"));
    Ok((listener, callback_path, redirect_uri))
}

fn wait_for_oauth_callback(
    listener: &TcpListener,
    expected_path: &str,
    expected_state: &str,
    server_name: &str,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let deadline = Instant::now() + AUTH_TIMEOUT;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err("Authentication canceled".into());
        }
        if Instant::now() >= deadline {
            return Err("Timed out waiting for OAuth callback".into());
        }
        match listener.accept() {
            Ok((mut stream, _)) => {
                let _ = stream.set_nonblocking(false);
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                if let Some(result) = handle_callback_connection(&mut stream, expected_path, expected_state, server_name) {
                    return result;
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_millis(80));
            }
            Err(e) => return Err(format!("OAuth callback listener error: {e}")),
        }
    }
}

fn handle_callback_connection(
    stream: &mut TcpStream,
    expected_path: &str,
    expected_state: &str,
    server_name: &str,
) -> Option<Result<String, String>> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).ok()? == 0 {
        return None;
    }
    let target = request_line.split_whitespace().nth(1)?;
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    if path != expected_path {
        let _ = write_http_html(stream, 404, "Not Found", "Not found");
        return None;
    }

    let params = parse_query_params(query);
    if let Some(err) = params.get("error") {
        let desc = params.get("error_description").map(String::as_str).unwrap_or("");
        let msg = if desc.is_empty() {
            format!("Authorization denied: {err}")
        } else {
            format!("Authorization denied: {err} ({desc})")
        };
        let _ = write_http_html(stream, 400, "Bad Request", &format!("Authentication failed: {}", html_escape(&msg)));
        return Some(Err(msg));
    }

    let state = params.get("state").map(String::as_str).unwrap_or("");
    if state != expected_state {
        let _ = write_http_html(stream, 400, "Bad Request", "Invalid OAuth state parameter. Please try again from Rivet.");
        return Some(Err("OAuth state mismatch".into()));
    }

    let Some(code) = params.get("code").filter(|s| !s.is_empty()) else {
        let _ = write_http_html(stream, 400, "Bad Request", "Missing authorization code.");
        return Some(Err("OAuth callback missing authorization code".into()));
    };

    let _ = write_http_html(
        stream,
        200,
        "OK",
        &format!(
            "Authenticated <strong>{}</strong>. You can close this tab and return to Rivet.",
            html_escape(server_name)
        ),
    );
    Some(Ok(code.clone()))
}

fn write_http_html(stream: &mut TcpStream, status: u16, reason: &str, body_inner: &str) -> io::Result<()> {
    let html = format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Rivet MCP Auth</title>\
        <style>body{{font-family:-apple-system,BlinkMacSystemFont,sans-serif;background:#141416;color:#ececef;\
        display:flex;align-items:center;justify-content:center;height:100vh;margin:0;}}\
        .card{{background:#1e1e22;border:1px solid #303038;border-radius:10px;padding:24px 28px;max-width:420px;line-height:1.5;}}</style>\
        </head><body><div class=\"card\">{body_inner}</div></body></html>"
    );
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{html}",
        html.len()
    )?;
    stream.flush()
}

fn refresh_stored_token(path: &Path, stored: &StoredOAuthState) -> Result<StoredOAuthState, String> {
    let refresh_token = stored
        .refresh_token
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            let mut expired = stored.clone();
            expired.refresh_failed = true;
            let _ = write_stored_state(path, &expired);
            bump_revision();
            "No refresh token available".to_owned()
        })?;
    let token_endpoint = stored
        .token_endpoint
        .as_deref()
        .filter(|s| !s.is_empty())
        .ok_or("Missing token_endpoint for token refresh")?;

    let mut params: Vec<(&str, String)> = vec![
        ("grant_type", "refresh_token".into()),
        ("refresh_token", refresh_token.to_owned()),
    ];
    if let Some(ref cid) = stored.client_id {
        params.push(("client_id", cid.clone()));
    }
    if let Some(ref secret) = stored.client_secret {
        params.push(("client_secret", secret.clone()));
    }
    if let Some(ref res) = stored.resource {
        params.push(("resource", res.clone()));
    }

    let form = encode_form(&params);
    let resp = http_request(
        "POST",
        token_endpoint,
        &[
            ("Content-Type", "application/x-www-form-urlencoded"),
            ("Accept", "application/json"),
        ],
        Some(form.as_bytes()),
        Duration::from_secs(15),
    );
    let resp = match resp {
        Ok(r) => r,
        Err(e) => return Err(e),
    };
    if !(200..300).contains(&resp.status) {
        if (400..500).contains(&resp.status) {
            let mut failed = stored.clone();
            failed.refresh_failed = true;
            let _ = write_stored_state(path, &failed);
            bump_revision();
        }
        return Err(format_oauth_http_error("Token refresh failed", &resp));
    }

    let val: Value = serde_json::from_slice(&resp.body)
        .map_err(|e| format!("Invalid refresh JSON: {e}"))?;
    let access_token = val
        .get("access_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("Refresh response missing access_token")?
        .to_owned();
    let new_refresh = val
        .get("refresh_token")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| stored.refresh_token.clone());
    let expires_at = val
        .get("expires_in")
        .and_then(Value::as_u64)
        .map(|secs| now_epoch_secs().saturating_add(secs));
    let token_type = val
        .get("token_type")
        .and_then(Value::as_str)
        .map(str::to_owned)
        .or_else(|| stored.token_type.clone());

    let updated = StoredOAuthState {
        access_token,
        refresh_token: new_refresh,
        expires_at,
        token_type,
        refresh_failed: false,
        ..stored.clone()
    };
    write_stored_state(path, &updated)?;
    Ok(updated)
}

// ---------------------------------------------------------------------------
// Token file persistence
// ---------------------------------------------------------------------------

pub(crate) fn read_stored_state(path: &Path) -> Option<StoredOAuthState> {
    let text = fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

pub(crate) fn write_stored_state(path: &Path, state: &StoredOAuthState) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create mcp-auth dir: {e}"))?;
    }
    let json = serde_json::to_string_pretty(state).map_err(|e| format!("Could not serialize OAuth state: {e}"))?;
    let tmp = path.with_extension(format!("tmp.{}", TMP_SEQ.fetch_add(1, Ordering::Relaxed)));
    fs::write(&tmp, format!("{json}\n")).map_err(|e| format!("Could not write OAuth state: {e}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path).map_err(|e| format!("Could not save OAuth state: {e}"))?;
    Ok(())
}

fn is_expired(state: &StoredOAuthState, skew_secs: u64) -> bool {
    let Some(exp) = state.expires_at else {
        return false;
    };
    now_epoch_secs().saturating_add(skew_secs) >= exp
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// HTTP client (uses `curl`, passing headers via 0600 temp config + body on stdin
// so tokens/secrets never appear in `ps` command lines)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub(crate) struct HttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl HttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .rev()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

struct TempFileGuard(PathBuf);
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub(crate) fn http_request(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<HttpResponse, String> {
    if let Some(rest) = url.strip_prefix("http://") {
        return http_request_plain(method, rest, headers, body, timeout);
    }
    let mut cmd = Command::new("curl");
    cmd.arg("-sS")
        .arg("-i")
        .arg("--max-time")
        .arg(timeout.as_secs().max(1).to_string())
        .arg("-X")
        .arg(method);

    // Keep sensitive headers (like Authorization) out of argv by writing them
    // into a 0600 temp curl config file removed on drop.
    let _cfg_guard = if !headers.is_empty() {
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let cfg_path = std::env::temp_dir().join(format!("rivet-curl-{}-{seq}.cfg", std::process::id()));
        let mut cfg = String::new();
        for (k, v) in headers {
            let escaped = format!("{k}: {v}").replace('\\', "\\\\").replace('"', "\\\"");
            cfg.push_str(&format!("header = \"{escaped}\"\n"));
        }
        fs::write(&cfg_path, cfg).map_err(|e| format!("Could not prepare HTTP request: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&cfg_path, fs::Permissions::from_mode(0o600));
        }
        cmd.arg("-K").arg(&cfg_path);
        Some(TempFileGuard(cfg_path))
    } else {
        None
    };

    if body.is_some() {
        cmd.arg("--data-binary").arg("@-");
        cmd.stdin(Stdio::piped());
    } else {
        cmd.stdin(Stdio::null());
    }
    cmd.arg(url).stdout(Stdio::piped()).stderr(Stdio::piped());

    let mut child = cmd.spawn().map_err(|e| format!("Could not run curl: {e}"))?;
    if let Some(bytes) = body {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(bytes);
        }
    }
    let output = child.wait_with_output().map_err(|e| format!("HTTP request failed: {e}"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if stderr.is_empty() {
            format!("HTTP request failed ({})", output.status)
        } else {
            stderr
        });
    }
    parse_http_response(&output.stdout)
}

fn http_request_plain(
    method: &str,
    without_scheme: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> Result<HttpResponse, String> {
    let (authority, path_and_query) = match without_scheme.find('/') {
        Some(idx) => (&without_scheme[..idx], &without_scheme[idx..]),
        None => (without_scheme, "/"),
    };
    let addr = if authority.contains(':') {
        authority.to_owned()
    } else {
        format!("{authority}:80")
    };
    let mut stream = TcpStream::connect(&addr).map_err(|e| format!("Could not connect to {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(timeout));
    let _ = stream.set_write_timeout(Some(timeout));

    let body_bytes = body.unwrap_or(&[]);
    let mut req = format!("{method} {path_and_query} HTTP/1.1\r\nHost: {authority}\r\nConnection: close\r\n");
    for (k, v) in headers {
        if k.eq_ignore_ascii_case("host") || k.eq_ignore_ascii_case("connection") || k.eq_ignore_ascii_case("content-length") {
            continue;
        }
        req.push_str(&format!("{k}: {v}\r\n"));
    }
    if body.is_some() {
        req.push_str(&format!("Content-Length: {}\r\n", body_bytes.len()));
    }
    req.push_str("\r\n");
    let mut wire = req.into_bytes();
    wire.extend_from_slice(body_bytes);
    stream.write_all(&wire).map_err(|e| format!("HTTP write failed: {e}"))?;
    stream.flush().map_err(|e| format!("HTTP flush failed: {e}"))?;

    let mut raw = Vec::new();
    match stream.read_to_end(&mut raw) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::ConnectionReset && !raw.is_empty() => {}
        Err(e) => return Err(format!("HTTP read failed: {e}")),
    }
    let mut resp = parse_http_response(&raw)?;
    if resp
        .header("transfer-encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    {
        resp.body = decode_chunked_body(&resp.body);
    }
    Ok(resp)
}

fn decode_chunked_body(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut pos = 0;
    while pos < raw.len() {
        let Some(rel_end) = raw[pos..].windows(2).position(|w| w == b"\r\n") else {
            break;
        };
        let size_str = String::from_utf8_lossy(&raw[pos..pos + rel_end]);
        let size_hex = size_str.split(';').next().unwrap_or("").trim();
        let Ok(chunk_len) = usize::from_str_radix(size_hex, 16) else {
            break;
        };
        pos += rel_end + 2;
        if chunk_len == 0 || pos + chunk_len > raw.len() {
            break;
        }
        out.extend_from_slice(&raw[pos..pos + chunk_len]);
        pos += chunk_len;
        if raw.get(pos..pos + 2) == Some(b"\r\n") {
            pos += 2;
        }
    }
    out
}

fn fetch_json_if_ok(url: &str) -> Result<Option<Value>, String> {
    let resp = http_request("GET", url, &[("Accept", "application/json")], None, Duration::from_secs(10))?;
    if !(200..300).contains(&resp.status) {
        return Ok(None);
    }
    Ok(serde_json::from_slice(&resp.body).ok())
}

pub(crate) fn parse_http_response(raw: &[u8]) -> Result<HttpResponse, String> {
    let mut slice = raw;
    loop {
        let (sep_pos, sep_len) = find_header_end(slice)
            .ok_or("Malformed HTTP response from server")?;
        let head = &slice[..sep_pos];
        let rest = &slice[sep_pos + sep_len..];
        let head_str = String::from_utf8_lossy(head);
        let mut lines = head_str.lines();
        let status_line = lines.next().ok_or("Empty HTTP status line")?;
        let status = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse::<u16>().ok())
            .ok_or_else(|| format!("Invalid HTTP status line: {status_line}"))?;
        // Skip intermediate 1xx responses (e.g., `100 Continue`) or proxy `200 Connection established`.
        if (100..200).contains(&status) && rest.starts_with(b"HTTP/") {
            slice = rest;
            continue;
        }
        let mut headers = Vec::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                headers.push((k.trim().to_owned(), v.trim().to_owned()));
            }
        }
        return Ok(HttpResponse {
            status,
            headers,
            body: rest.to_vec(),
        });
    }
}

fn find_header_end(buf: &[u8]) -> Option<(usize, usize)> {
    for i in 0..buf.len() {
        if i + 4 <= buf.len() && &buf[i..i + 4] == b"\r\n\r\n" {
            return Some((i, 4));
        }
        if i + 2 <= buf.len() && &buf[i..i + 2] == b"\n\n" {
            return Some((i, 2));
        }
    }
    None
}

fn format_oauth_http_error(prefix: &str, resp: &HttpResponse) -> String {
    if let Ok(val) = serde_json::from_slice::<Value>(&resp.body) {
        if let Some(err) = val.get("error").and_then(Value::as_str) {
            let desc = val.get("error_description").and_then(Value::as_str).unwrap_or("");
            return if desc.is_empty() {
                format!("{prefix} (HTTP {}): {err}", resp.status)
            } else {
                format!("{prefix} (HTTP {}): {err}: {desc}", resp.status)
            };
        }
    }
    format!("{prefix} (HTTP {})", resp.status)
}

// ---------------------------------------------------------------------------
// Browser opener (called ONLY from explicit user-initiated `start_auth`)
// ---------------------------------------------------------------------------

pub(crate) fn open_browser(url: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let status = Command::new("open").arg(url).status();
    #[cfg(target_os = "linux")]
    let status = Command::new("xdg-open").arg(url).status();
    #[cfg(target_os = "windows")]
    let status = Command::new("cmd").args(["/C", "start", "", url]).status();
    match status {
        Ok(s) if s.success() => Ok(()),
        Ok(s) => Err(format!("Browser opener exited with {s}")),
        Err(e) => Err(format!("Could not open browser: {e}")),
    }
}

// ---------------------------------------------------------------------------
// URL / query helpers
// ---------------------------------------------------------------------------

fn split_origin_and_path(url: &str) -> Option<(String, String)> {
    let scheme_end = url.find("://")?;
    let after_scheme = &url[scheme_end + 3..];
    let authority_end = after_scheme.find(['/', '?', '#']).unwrap_or(after_scheme.len());
    if authority_end == 0 {
        return None;
    }
    let origin = url[..scheme_end + 3 + authority_end].to_owned();
    let rest = &after_scheme[authority_end..];
    let path_end = rest.find(['?', '#']).unwrap_or(rest.len());
    let path = rest[..path_end].to_owned();
    Some((origin, path))
}

fn extract_port(url: &str) -> Option<u16> {
    let scheme_end = url.find("://")?;
    let after_scheme = &url[scheme_end + 3..];
    let authority = after_scheme.split(['/', '?', '#']).next()?;
    let (_, port_str) = authority.rsplit_once(':')?;
    port_str.parse::<u16>().ok()
}

fn append_query_params(base: &str, params: &[(String, String)]) -> String {
    let mut out = base.to_owned();
    let mut sep = if base.contains('?') { '&' } else { '?' };
    for (k, v) in params {
        out.push(sep);
        out.push_str(&percent_encode(k));
        out.push('=');
        out.push_str(&percent_encode(v));
        sep = '&';
    }
    out
}

fn encode_form(params: &[(&str, String)]) -> String {
    params
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => out.push(b as char),
            _ => {
                out.push('%');
                out.push(hex_nibble(b >> 4));
                out.push(hex_nibble(b & 0x0f));
            }
        }
    }
    out
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'+' {
            out.push(b' ');
            i += 1;
        } else if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (from_hex(bytes[i + 1]), from_hex(bytes[i + 2])) {
                out.push((hi << 4) | lo);
                i += 3;
                continue;
            }
            out.push(bytes[i]);
            i += 1;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query_params(query: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        out.insert(percent_decode(k), percent_decode(v));
    }
    out
}

fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn hex_nibble(n: u8) -> char {
    match n {
        0..=9 => (b'0' + n) as char,
        10..=15 => (b'A' + (n - 10)) as char,
        _ => '0',
    }
}

fn from_hex(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn random_bytes(len: usize) -> io::Result<Vec<u8>> {
    let mut buf = vec![0u8; len];
    #[cfg(unix)]
    {
        let mut f = fs::File::open("/dev/urandom")?;
        f.read_exact(&mut buf)?;
        return Ok(buf);
    }
    #[cfg(not(unix))]
    {
        // Fallback mixing time + pid + counter (only compiled on non-Unix).
        let mut seed = now_epoch_secs() ^ (std::process::id() as u64).rotate_left(17);
        for chunk in buf.chunks_mut(8) {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            let b = seed.to_le_bytes();
            chunk.copy_from_slice(&b[..chunk.len()]);
        }
        Ok(buf)
    }
}

// ---------------------------------------------------------------------------
// Zero-dependency SHA-256 (FIPS 180-4) and MD5 (RFC 1321)
// ---------------------------------------------------------------------------

pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((data.len() + 9 + 63) & !63);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let temp1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let temp2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(temp1);
            d = c;
            c = b;
            b = a;
            a = temp1.wrapping_add(temp2);
        }
        let delta = [a, b, c, d, e, f, g, hh];
        for i in 0..8 {
            h[i] = h[i].wrapping_add(delta[i]);
        }
    }
    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

pub(crate) fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20, 5, 9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];
    let mut a0: u32 = 0x67452301;
    let mut b0: u32 = 0xefcdab89;
    let mut c0: u32 = 0x98badcfe;
    let mut d0: u32 = 0x10325476;

    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut msg = Vec::with_capacity((data.len() + 9 + 63) & !63);
    msg.extend_from_slice(data);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let temp = d;
            d = c;
            c = b;
            let sum = a.wrapping_add(f).wrapping_add(K[i]).wrapping_add(m[g]);
            b = b.wrapping_add(sum.rotate_left(S[i]));
            a = temp;
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }
    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha256_and_md5_match_standard_vectors() {
        assert_eq!(
            hex_lower(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex_lower(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(hex_lower(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex_lower(&md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        // Matches `mcp-remote`'s actual hash for Slack's MCP endpoint.
        assert_eq!(
            mcp_remote_server_hash(
                "https://mcp.slack.com/mcp",
                None,
                &BTreeMap::new(),
                &BTreeMap::new(),
                None,
                None,
                None,
            ),
            "aef6a20279ec66a509a476857ba1634a"
        );
    }

    #[test]
    fn detects_legacy_mcp_remote_with_and_without_static_auth() {
        let env = vec![("MCP_REMOTE_CONFIG_DIR".into(), "/tmp/test-mcp-auth".into())];
        let slack_args: Vec<String> = vec![
            "-y",
            "mcp-remote",
            "https://mcp.slack.com/mcp",
            "3118",
            "--host",
            "localhost",
            "--callback-path",
            "/callback",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let path = legacy_mcp_remote_token_path("npx", &slack_args, &env).unwrap();
        assert_eq!(
            path,
            PathBuf::from("/tmp/test-mcp-auth/mcp-remote-v1/aef6a20279ec66a509a476857ba1634a_tokens.json")
        );

        let linear_args: Vec<String> = vec![
            "-y",
            "mcp-remote",
            "https://mcp.linear.app/mcp",
            "--header",
            "Authorization:Bearer tok",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        assert!(legacy_mcp_remote_token_path("npx", &linear_args, &env).is_none());
    }

    #[test]
    fn native_oauth_flow_discovers_exchanges_and_refreshes_against_local_server() {
        let mock = TcpListener::bind("127.0.0.1:0").unwrap();
        let mock_port = mock.local_addr().unwrap().port();
        let origin = format!("http://127.0.0.1:{mock_port}");

        let origin_srv = origin.clone();
        let server_thread = thread::spawn(move || {
            for _ in 0..4 {
                let Ok((mut stream, _)) = mock.accept() else { break };
                let mut buf = [0u8; 4096];
                let n = stream.read(&mut buf).unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]);
                let first_line = req.lines().next().unwrap_or("");
                let target = first_line.split_whitespace().nth(1).unwrap_or("/");
                let body_part = req.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or("");

                let (status, json_body) = if target.contains("oauth-protected-resource") {
                    (
                        200,
                        json!({
                            "resource": format!("{origin_srv}/mcp"),
                            "authorization_servers": [origin_srv],
                            "scopes_supported": ["channels:read", "chat:write"]
                        }),
                    )
                } else if target.contains("oauth-authorization-server") {
                    (
                        200,
                        json!({
                            "issuer": origin_srv,
                            "authorization_endpoint": format!("{origin_srv}/authorize"),
                            "token_endpoint": format!("{origin_srv}/token"),
                            "response_types_supported": ["code"],
                            "code_challenge_methods_supported": ["S256"]
                        }),
                    )
                } else if target == "/token" && body_part.contains("grant_type=authorization_code") {
                    assert!(body_part.contains("code=test_auth_code"));
                    assert!(body_part.contains("client_id=test_client"));
                    assert!(body_part.contains("code_verifier="));
                    (
                        200,
                        json!({
                            "access_token": "tok_initial_123",
                            "refresh_token": "ref_456",
                            "token_type": "Bearer",
                            "expires_in": 3600
                        }),
                    )
                } else if target == "/token" && body_part.contains("grant_type=refresh_token") {
                    assert!(body_part.contains("refresh_token=ref_456"));
                    (
                        200,
                        json!({
                            "access_token": "tok_refreshed_789",
                            "refresh_token": "ref_999",
                            "token_type": "Bearer",
                            "expires_in": 3600
                        }),
                    )
                } else {
                    (404, json!({ "error": "not_found" }))
                };

                let payload = json_body.to_string();
                let _ = write!(
                    stream,
                    "HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
            }
        });

        let auth_dir = std::env::temp_dir().join(format!("rivet-oauth-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&auth_dir);
        let oauth = McpOAuthConfig {
            client_id: Some("test_client".into()),
            callback_path: Some("/callback".into()),
            ..Default::default()
        };
        let server_url = format!("{origin}/mcp");
        let cancel = AtomicBool::new(false);

        run_native_oauth_flow(&auth_dir, "slack", &server_url, &oauth, &cancel, |auth_url| {
            // Parse redirect_uri + state from the generated authorize URL and simulate browser redirect.
            let (_, query) = auth_url.split_once('?').expect("query params");
            let params = parse_query_params(query);
            assert_eq!(params.get("client_id").map(String::as_str), Some("test_client"));
            assert_eq!(params.get("code_challenge_method").map(String::as_str), Some("S256"));
            assert_eq!(params.get("scope").map(String::as_str), Some("channels:read chat:write"));
            let redirect_uri = params.get("redirect_uri").unwrap().clone();
            let state = params.get("state").unwrap().clone();
            thread::spawn(move || {
                let callback_url = format!("{redirect_uri}?code=test_auth_code&state={state}");
                let _ = http_request("GET", &callback_url, &[], None, Duration::from_secs(5));
            });
            Ok(())
        })
        .expect("OAuth flow should succeed");

        let entry = ConfiguredMcpServer {
            name: "slack".into(),
            enabled: true,
            harnesses: Vec::new(),
            oauth: Some(oauth.clone()),
            config: McpServerConfig::Http {
                name: "slack".into(),
                url: server_url.clone(),
                headers: Vec::new(),
            },
        };
        assert_eq!(status_for_in(&auth_dir, &entry), McpAuthStatus::Authenticated);
        assert_eq!(resolve_access_token_in(&auth_dir, &entry).as_deref(), Some("tok_initial_123"));

        // Force a silent refresh and verify new token is stored without opening any browser.
        let refreshed = force_refresh_in(&auth_dir, &entry).expect("silent refresh");
        assert_eq!(refreshed, "tok_refreshed_789");
        assert_eq!(resolve_access_token_in(&auth_dir, &entry).as_deref(), Some("tok_refreshed_789"));

        // Sign out clears stored state -> back to NeedsAuth.
        sign_out_in(&auth_dir, &entry);
        assert_eq!(status_for_in(&auth_dir, &entry), McpAuthStatus::NeedsAuth);

        let _ = server_thread.join();
        let _ = fs::remove_dir_all(&auth_dir);
    }
}
