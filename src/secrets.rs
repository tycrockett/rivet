//! Local `0600` secrets & SSH key vault for Rivet's built-in `>secret`
//! semantic block and blind MCP `useSecret` tool.
//!
//! Secret values are stored only in `secrets.json` inside Rivet's data
//! directory (mode `0600`). They are NEVER sent to ACP agents, NEVER placed
//! into `acpd` replay logs, and NEVER returned by MCP tool replies.

use std::{
    fs, io,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicU64, Ordering},
};

#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;

use nsh_core::prelude::*;
use serde::{Deserialize, Serialize};

use crate::settings;

pub const FILE: &str = "secrets.json";
pub const SECRET_TAG: &str = "secret";
const REDACTED_PREFIX: &str = "rivet-secret:";

static SECRETS_REV: AtomicU64 = AtomicU64::new(1);
static ID_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy)]
pub struct SecretsRev(pub Signal<u64>);

pub fn provide() {
    let rev = signal(SECRETS_REV.load(Ordering::Relaxed));
    provide_context(SecretsRev(rev));
}

fn bump_rev() {
    let next = SECRETS_REV.fetch_add(1, Ordering::Relaxed) + 1;
    if let Some(ctx) = use_context::<SecretsRev>() {
        ctx.0.set(next);
    }
}

pub fn tracked_rev() -> u64 {
    if let Some(ctx) = use_context::<SecretsRev>() {
        ctx.0.get()
    } else {
        SECRETS_REV.load(Ordering::Relaxed)
    }
}

/// Returns true when a semantic block tag refers to Rivet's built-in `>secret`.
pub fn is_secret_tag(tag: &str) -> bool {
    tag.trim().eq_ignore_ascii_case(SECRET_TAG)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretKind {
    Secret,
    SshPrivateKey,
    SshPublicKey,
}

impl SecretKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Secret => "secret",
            Self::SshPrivateKey => "ssh_private_key",
            Self::SshPublicKey => "ssh_public_key",
        }
    }

    pub fn from_str(s: &str) -> Self {
        match s {
            "ssh_private_key" => Self::SshPrivateKey,
            "ssh_public_key" => Self::SshPublicKey,
            _ => Self::Secret,
        }
    }

    pub fn badge(self) -> &'static str {
        match self {
            Self::Secret => "Secret",
            Self::SshPrivateKey => "SSH Key",
            Self::SshPublicKey => "SSH Pub",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredSecret {
    pub id: String,
    pub name: String,
    pub kind: SecretKind,
    pub value: String,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

/// Safe metadata view (omits raw `value` so it can be shared with the AI / UI).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SecretMeta {
    pub id: String,
    pub name: String,
    pub kind: SecretKind,
    pub char_len: usize,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
}

impl From<&StoredSecret> for SecretMeta {
    fn from(s: &StoredSecret) -> Self {
        Self {
            id: s.id.clone(),
            name: s.name.clone(),
            kind: s.kind,
            char_len: s.value.chars().count(),
            created_at_ms: s.created_at_ms,
            updated_at_ms: s.updated_at_ms,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct VaultFile {
    #[serde(default)]
    secrets: Vec<StoredSecret>,
}

pub fn vault_path() -> PathBuf {
    settings::data_dir().join(FILE)
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

fn new_secret_id() -> String {
    let seq = ID_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("sec_{:x}_{:x}", now_ms(), seq)
}

/// Classifies a pasted secret body (detecting PEM/OpenSSH private & public keys).
pub fn detect_kind(value: &str) -> SecretKind {
    let trimmed = value.trim();
    if trimmed.contains("-----BEGIN ") && trimmed.contains("PRIVATE KEY-----") {
        return SecretKind::SshPrivateKey;
    }
    if trimmed.starts_with("ssh-ed25519 ")
        || trimmed.starts_with("ssh-rsa ")
        || trimmed.starts_with("ecdsa-sha2-")
        || trimmed.starts_with("sk-ssh-")
    {
        return SecretKind::SshPublicKey;
    }
    SecretKind::Secret
}

/// Formats the scrubbed body stored inside `<secret args="...">...</secret>` in
/// Rivet's UI thread and `acpd` replay buffer (never contains the raw value).
pub fn format_redacted_body(id: &str, kind: SecretKind) -> String {
    format!("{REDACTED_PREFIX}{id}:{}", kind.as_str())
}

/// Parses a scrubbed secret body (`rivet-secret:<id>:<kind>`) back into `(id, kind)`.
pub fn parse_redacted_body(body: &str) -> Option<(String, SecretKind)> {
    let rest = body.trim().strip_prefix(REDACTED_PREFIX)?;
    let (id, kind_str) = rest.split_once(':')?;
    if id.is_empty() {
        return None;
    }
    Some((id.to_owned(), SecretKind::from_str(kind_str)))
}

/// Formats the safe wire notice sent to the AI in place of a `>secret` block.
/// Tells the AI the secret exists (name, id, kind) and how to apply it blindly
/// via Rivet's `useSecret` MCP tool, without ever exposing its value.
pub fn format_ai_notice(name: &str, id: &str, kind: SecretKind) -> String {
    match kind {
        SecretKind::SshPrivateKey => format!(
            "[Rivet secret \"{name}\" (id: {id}, type: ssh_private_key) was stored locally by the user — its value is hidden from you. Use the Rivet MCP tool `configureSshHost` (with `identitySecret: \"{name}\"`) to install it to ~/.ssh/ (mode 0600) and wire an SSH host entry, or `useSecret` with action `ssh_file`, `ssh_add`, `write_file`, or `paste_terminal` without reading its value.]"
        ),
        SecretKind::SshPublicKey => format!(
            "[Rivet secret \"{name}\" (id: {id}, type: ssh_public_key) was stored locally by the user — its value is hidden from you. Use the Rivet MCP tool `useSecret` with action `ssh_file`, `write_file`, or `paste_terminal` to apply it without reading its value.]"
        ),
        SecretKind::Secret => format!(
            "[Rivet secret \"{name}\" (id: {id}, type: secret) was stored locally by the user — its value is hidden from you. Use the Rivet MCP tool `useSecret` with action `env_file` (adds/updates KEY=VALUE in a .env file), `write_file`, or `paste_terminal` to apply it without reading its value.]"
        ),
    }
}

fn load_vault_from(path: &Path) -> VaultFile {
    let Ok(text) = fs::read_to_string(path) else {
        return VaultFile::default();
    };
    serde_json::from_str(&text).unwrap_or_default()
}

fn save_vault_to(path: &Path, vault: &VaultFile) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let bytes = serde_json::to_vec_pretty(vault).map_err(io::Error::other)?;
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    fs::write(&tmp, bytes)?;
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(&tmp, fs::Permissions::from_mode(0o600));
    }
    fs::rename(&tmp, path)?;
    #[cfg(unix)]
    {
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn auto_name(existing: &[StoredSecret], kind: SecretKind) -> String {
    let base = match kind {
        SecretKind::SshPrivateKey => "ssh_key",
        SecretKind::SshPublicKey => "ssh_pub",
        SecretKind::Secret => "secret",
    };
    if !existing.iter().any(|s| s.name.eq_ignore_ascii_case(base)) {
        return base.to_owned();
    }
    for n in 2..10_000 {
        let candidate = format!("{base}_{n}");
        if !existing.iter().any(|s| s.name.eq_ignore_ascii_case(&candidate)) {
            return candidate;
        }
    }
    format!("{base}_{}", now_ms())
}

pub fn save_secret_at(path: &Path, name_hint: Option<&str>, raw_value: &str) -> io::Result<StoredSecret> {
    let value = raw_value.trim_matches(|c| c == '\r' || c == '\n');
    if value.is_empty() {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "Secret value cannot be empty"));
    }
    let kind = detect_kind(value);
    let mut vault = load_vault_from(path);
    let now = now_ms();
    let trimmed_hint = name_hint.map(str::trim).filter(|s| !s.is_empty());

    let stored = if let Some(name) = trimmed_hint {
        if let Some(existing) = vault.secrets.iter_mut().find(|s| s.name == name) {
            existing.value = value.to_owned();
            existing.kind = kind;
            existing.updated_at_ms = now;
            existing.clone()
        } else {
            let entry = StoredSecret {
                id: new_secret_id(),
                name: name.to_owned(),
                kind,
                value: value.to_owned(),
                created_at_ms: now,
                updated_at_ms: now,
            };
            vault.secrets.push(entry.clone());
            entry
        }
    } else {
        let name = auto_name(&vault.secrets, kind);
        let entry = StoredSecret {
            id: new_secret_id(),
            name,
            kind,
            value: value.to_owned(),
            created_at_ms: now,
            updated_at_ms: now,
        };
        vault.secrets.push(entry.clone());
        entry
    };

    save_vault_to(path, &vault)?;
    Ok(stored)
}

/// Saves (or updates by exact name) a secret in Rivet's local `0600` vault.
pub fn save_secret(name_hint: Option<&str>, raw_value: &str) -> io::Result<StoredSecret> {
    let stored = save_secret_at(&vault_path(), name_hint, raw_value)?;
    bump_rev();
    Ok(stored)
}

pub fn get_by_id_or_name_at(path: &Path, query: &str) -> Option<StoredSecret> {
    let q = query.trim();
    if q.is_empty() {
        return None;
    }
    let vault = load_vault_from(path);
    vault
        .secrets
        .iter()
        .find(|s| s.id == q || s.name == q)
        .or_else(|| vault.secrets.iter().find(|s| s.name.eq_ignore_ascii_case(q)))
        .cloned()
}

pub fn get_by_id_or_name(query: &str) -> Option<StoredSecret> {
    get_by_id_or_name_at(&vault_path(), query)
}

pub fn list_metadata_at(path: &Path) -> Vec<SecretMeta> {
    let vault = load_vault_from(path);
    let mut list: Vec<SecretMeta> = vault.secrets.iter().map(SecretMeta::from).collect();
    list.sort_by(|a, b| b.updated_at_ms.cmp(&a.updated_at_ms).then_with(|| a.name.cmp(&b.name)));
    list
}

/// Lists stored secrets (metadata only — never values).
pub fn list_metadata() -> Vec<SecretMeta> {
    list_metadata_at(&vault_path())
}

pub fn delete_at(path: &Path, id_or_name: &str) -> io::Result<bool> {
    let q = id_or_name.trim();
    let mut vault = load_vault_from(path);
    let before = vault.secrets.len();
    vault.secrets.retain(|s| s.id != q && s.name != q);
    if vault.secrets.len() == before {
        return Ok(false);
    }
    save_vault_to(path, &vault)?;
    Ok(true)
}

pub fn delete(id_or_name: &str) -> io::Result<bool> {
    let removed = delete_at(&vault_path(), id_or_name)?;
    if removed {
        bump_rev();
    }
    Ok(removed)
}

/// Formats a value for a `.env` `KEY=VALUE` assignment safely.
fn format_env_value(val: &str) -> String {
    let needs_quotes = val.is_empty()
        || val.chars().any(|c| {
            c.is_whitespace() || matches!(c, '#' | '"' | '\'' | '$' | '\\' | '`' | '\n' | '\r')
        });
    if !needs_quotes {
        return val.to_owned();
    }
    let mut out = String::with_capacity(val.len() + 2);
    out.push('"');
    for c in val.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '$' => out.push_str("\\$"),
            _ => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Sanitizes an arbitrary secret name into a `.env`-safe uppercase identifier if needed.
pub fn default_env_key(name: &str) -> String {
    let trimmed = name.trim();
    if !trimmed.is_empty()
        && trimmed
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !trimmed.starts_with(|c: char| c.is_ascii_digit())
    {
        return trimmed.to_owned();
    }
    let mut key: String = trimmed
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c.to_ascii_uppercase() } else { '_' })
        .collect();
    while key.contains("__") {
        key = key.replace("__", "_");
    }
    let key = key.trim_matches('_').to_owned();
    if key.is_empty() || key.starts_with(|c: char| c.is_ascii_digit()) {
        format!("SECRET_{key}")
    } else {
        key
    }
}

/// Adds or updates `KEY=VALUE` inside `file_path` (e.g. `.env`), preserving all
/// existing lines and setting `0600` permissions on newly created files.
/// Never includes the secret value in the returned confirmation string.
pub fn write_to_env_file(secret: &StoredSecret, file_path: &Path, env_key: Option<&str>) -> Result<String, String> {
    let key = env_key
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| default_env_key(&secret.name));
    if key.is_empty()
        || key.starts_with(|c: char| c.is_ascii_digit())
        || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    {
        return Err(format!("Invalid env key `{key}`"));
    }

    let formatted = format_env_value(&secret.value);
    let assignment = format!("{key}={formatted}");
    let existing = fs::read_to_string(file_path).unwrap_or_default();
    let mut lines: Vec<String> = existing.lines().map(str::to_owned).collect();
    let mut replaced = false;
    for line in &mut lines {
        let trimmed = line.trim_start();
        let rest = trimmed.strip_prefix("export ").map(str::trim_start).unwrap_or(trimmed);
        if let Some(after_key) = rest.strip_prefix(&key) {
            if after_key.trim_start().starts_with('=') {
                let prefix = if trimmed.starts_with("export ") { "export " } else { "" };
                *line = format!("{prefix}{assignment}");
                replaced = true;
                break;
            }
        }
    }
    if !replaced {
        lines.push(assignment);
    }
    let mut out = lines.join("\n");
    out.push('\n');

    if let Some(parent) = file_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let existed = file_path.exists();
    fs::write(file_path, out).map_err(|e| format!("Could not write {}: {e}", file_path.display()))?;
    #[cfg(unix)]
    if !existed {
        let _ = fs::set_permissions(file_path, fs::Permissions::from_mode(0o600));
    }

    let verb = if replaced { "Updated" } else { "Added" };
    Ok(format!(
        "{verb} `{key}` in {} (value hidden)",
        crate::paths::tilde(&file_path.to_string_lossy())
    ))
}

fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .trim()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect();
    let cleaned = cleaned.trim_matches('.');
    if cleaned.is_empty() {
        "id_rivet".to_owned()
    } else {
        cleaned.to_owned()
    }
}

/// Installs an SSH key to `target_path` (defaults to `~/.ssh/<name>`) with
/// strict OpenSSH permissions (`0700` on `~/.ssh`, `0600` on private keys, `0644` on public keys).
pub fn install_ssh_key(secret: &StoredSecret, target_path: Option<&Path>) -> Result<String, String> {
    let dest = match target_path {
        Some(p) => p.to_path_buf(),
        None => {
            let home = dirs::home_dir().ok_or_else(|| "Home directory unavailable".to_owned())?;
            let fname = sanitize_filename(&secret.name);
            let fname = if secret.kind == SecretKind::SshPublicKey && !fname.ends_with(".pub") {
                format!("{fname}.pub")
            } else {
                fname
            };
            home.join(".ssh").join(fname)
        }
    };
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
        #[cfg(unix)]
        if parent.file_name().and_then(|n| n.to_str()) == Some(".ssh") {
            let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
        }
    }
    let mut content = secret.value.clone();
    if !content.ends_with('\n') {
        content.push('\n');
    }
    fs::write(&dest, content).map_err(|e| format!("Could not write {}: {e}", dest.display()))?;
    let mode = if secret.kind == SecretKind::SshPublicKey { 0o644 } else { 0o600 };
    #[cfg(unix)]
    fs::set_permissions(&dest, fs::Permissions::from_mode(mode))
        .map_err(|e| format!("Could not chmod {}: {e}", dest.display()))?;
    Ok(format!(
        "Installed {} to {} (mode {:04o}, value hidden)",
        secret.kind.badge(),
        crate::paths::tilde(&dest.to_string_lossy()),
        mode
    ))
}

/// Loads an SSH private key directly into `ssh-agent` via `ssh-add -` stdin
/// without writing the key to disk.
pub fn load_into_ssh_agent(secret: &StoredSecret) -> Result<String, String> {
    if secret.kind != SecretKind::SshPrivateKey {
        return Err(format!("Secret `{}` does not look like an SSH private key", secret.name));
    }
    let mut child = Command::new("ssh-add")
        .arg("-")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("Could not launch ssh-add: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let mut payload = secret.value.clone();
        if !payload.ends_with('\n') {
            payload.push('\n');
        }
        stdin
            .write_all(payload.as_bytes())
            .map_err(|e| format!("Failed sending key to ssh-add: {e}"))?;
    }
    let output = child.wait_with_output().map_err(|e| format!("ssh-add failed: {e}"))?;
    if !output.status.success() {
        let err = String::from_utf8_lossy(&output.stderr).trim().to_owned();
        return Err(if err.is_empty() {
            "ssh-add exited with an error".into()
        } else {
            format!("ssh-add failed: {err}")
        });
    }
    Ok(format!("Loaded `{}` into ssh-agent (value hidden)", secret.name))
}

/// Writes the raw secret value to `target_path` (ensuring parent dir exists and
/// applying `0600` permissions when `mode_0600` is true).
pub fn write_raw_file(secret: &StoredSecret, target_path: &Path, mode_0600: bool) -> Result<String, String> {
    if let Some(parent) = target_path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Could not create {}: {e}", parent.display()))?;
    }
    let mut content = secret.value.clone();
    if secret.kind != SecretKind::Secret && !content.ends_with('\n') {
        content.push('\n');
    }
    fs::write(target_path, content).map_err(|e| format!("Could not write {}: {e}", target_path.display()))?;
    #[cfg(unix)]
    if mode_0600 {
        let _ = fs::set_permissions(target_path, fs::Permissions::from_mode(0o600));
    }
    Ok(format!(
        "Wrote secret `{}` to {} (value hidden)",
        secret.name,
        crate::paths::tilde(&target_path.to_string_lossy())
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_vault(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("rivet-secrets-test-{label}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir.join(FILE)
    }

    #[test]
    fn saves_detects_kinds_auto_names_and_lists_without_values() {
        let vp = temp_vault("kinds");
        let s1 = save_secret_at(&vp, Some("STRIPE_KEY"), "sk_live_abc123").unwrap();
        assert_eq!(s1.name, "STRIPE_KEY");
        assert_eq!(s1.kind, SecretKind::Secret);

        let ssh_priv = "-----BEGIN OPENSSH PRIVATE KEY-----\nabcdef\n-----END OPENSSH PRIVATE KEY-----";
        let s2 = save_secret_at(&vp, None, ssh_priv).unwrap();
        assert_eq!(s2.name, "ssh_key");
        assert_eq!(s2.kind, SecretKind::SshPrivateKey);

        let s3 = save_secret_at(&vp, None, ssh_priv).unwrap();
        assert_eq!(s3.name, "ssh_key_2");

        let meta = list_metadata_at(&vp);
        assert_eq!(meta.len(), 3);
        let serialized = serde_json::to_string(&meta).unwrap();
        assert!(!serialized.contains("sk_live_abc123"));
        assert!(!serialized.contains("BEGIN OPENSSH"));

        assert!(delete_at(&vp, &s1.id).unwrap());
        assert!(get_by_id_or_name_at(&vp, "STRIPE_KEY").is_none());
        let _ = fs::remove_dir_all(vp.parent().unwrap());
    }

    #[test]
    fn writes_and_updates_env_file_without_leaking_value() {
        let vp = temp_vault("env");
        let env_path = vp.parent().unwrap().join(".env");
        fs::write(&env_path, "FOO=bar\nSTRIPE_KEY=old_val\n# comment\n").unwrap();

        let s = save_secret_at(&vp, Some("STRIPE_KEY"), "sk_live_super$ecret").unwrap();
        let msg = write_to_env_file(&s, &env_path, None).unwrap();
        assert!(msg.contains("Updated `STRIPE_KEY`"));
        assert!(!msg.contains("super"));

        let disk = fs::read_to_string(&env_path).unwrap();
        assert!(disk.contains("FOO=bar\n"));
        assert!(disk.contains("STRIPE_KEY=\"sk_live_super\\$ecret\"\n"));
        assert!(disk.contains("# comment\n"));

        let s2 = save_secret_at(&vp, Some("NEW_TOKEN"), "tok_123").unwrap();
        let msg2 = write_to_env_file(&s2, &env_path, None).unwrap();
        assert!(msg2.contains("Added `NEW_TOKEN`"));
        assert!(fs::read_to_string(&env_path).unwrap().contains("NEW_TOKEN=tok_123\n"));
        let _ = fs::remove_dir_all(vp.parent().unwrap());
    }

    #[test]
    fn installs_ssh_key_with_0600_and_trailing_newline() {
        let vp = temp_vault("ssh");
        let dest = vp.parent().unwrap().join("id_deploy");
        let key = "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----";
        let s = save_secret_at(&vp, Some("deploy"), key).unwrap();
        let msg = install_ssh_key(&s, Some(&dest)).unwrap();
        assert!(msg.contains("0600"));
        assert!(!msg.contains("BEGIN OPENSSH"));
        let disk = fs::read_to_string(&dest).unwrap();
        assert!(disk.ends_with('\n'));
        #[cfg(unix)]
        {
            let mode = fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        let _ = fs::remove_dir_all(vp.parent().unwrap());
    }

    #[test]
    fn redacted_body_round_trips() {
        let body = format_redacted_body("sec_abc_1", SecretKind::SshPrivateKey);
        assert_eq!(
            parse_redacted_body(&body),
            Some(("sec_abc_1".to_owned(), SecretKind::SshPrivateKey))
        );
        assert_eq!(parse_redacted_body("plain secret value"), None);
    }
}
