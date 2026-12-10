//! User-configured and auto-discovered skill-like semantic blocks for ACP tabs.
//!
//! Configured in `semantic_blocks.json` under Rivet's data directory alongside
//! `mcp.json`. Each block can be:
//! - a freeform inline prompt template (`prompt`),
//! - a pointer to an existing skill/command markdown file (`file`),
//! - both, or a plain predefined tag with custom description/placeholders,
//! - or auto-discovered from configured skill/command directories (`scanDirs`)
//!   and workspace-local skill/command directories.

use std::{
    collections::{BTreeMap, HashSet},
    fs, io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nsh_core::prelude::*;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::settings;

pub const FILE: &str = "semantic_blocks.json";

/// Default global directories scanned for `<name>/SKILL.md` and `<name>.md`
/// skills/commands when `scanDirs` is omitted from `semantic_blocks.json`.
pub const DEFAULT_SCAN_DIRS: &[&str] = &[
    "~/.gemini/config/skills",
    "~/.claude/skills",
    "~/.claude/commands",
    "~/.codex/skills",
    "~/.agents/skills",
    "~/.omp/agent/skills",
    "~/.omp/agent/commands",
];

/// Workspace-relative directories scanned automatically for the active tab's `cwd`.
pub const WORKSPACE_SCAN_DIRS: &[&str] = &[
    ".claude/skills",
    ".claude/commands",
    ".gemini/skills",
    ".agents/skills",
    ".codex/skills",
    ".omp/skills",
];

static SEMANTIC_BLOCKS_ATOM_REV: AtomicU64 = AtomicU64::new(1);

/// Reactive context signal bumped whenever `semantic_blocks.json` changes on disk
/// or via Rivet's own config helpers.
#[derive(Clone, Copy)]
pub struct SemanticBlocksRev(pub Signal<u64>);

pub fn bump_revision() {
    SEMANTIC_BLOCKS_ATOM_REV.fetch_add(1, Ordering::Relaxed);
}

pub fn revision() -> u64 {
    SEMANTIC_BLOCKS_ATOM_REV.load(Ordering::Relaxed)
}

pub fn tracked_rev() -> u64 {
    if let Some(ctx) = use_context::<SemanticBlocksRev>() {
        ctx.0.get()
    } else {
        revision()
    }
}

fn is_config_event(event: &notify::Event) -> bool {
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
                .is_some_and(|n| n == FILE || n == "semantic_blocks.json.tmp")
        })
}

/// Starts a `NonRecursive` `notify` watcher on `settings::data_dir()` and
/// provides [`SemanticBlocksRev`] so Settings and open Agent tabs react to live
/// `semantic_blocks.json` edits.
pub fn provide() {
    let rev = signal(SEMANTIC_BLOCKS_ATOM_REV.load(Ordering::Relaxed));
    provide_context(SemanticBlocksRev(rev));
    if cfg!(test) {
        return;
    }
    spawn(async move {
        use notify::Watcher;
        let dir = settings::data_dir();
        let _ = fs::create_dir_all(&dir);
        let watched_rev = Arc::new(AtomicU64::new(SEMANTIC_BLOCKS_ATOM_REV.load(Ordering::Relaxed)));
        let cb_rev = watched_rev.clone();
        let _watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(ev) = res else { return };
            if is_config_event(&ev) {
                let next = SEMANTIC_BLOCKS_ATOM_REV.fetch_add(1, Ordering::Relaxed) + 1;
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
            let cur = SEMANTIC_BLOCKS_ATOM_REV
                .load(Ordering::Relaxed)
                .max(watched_rev.load(Ordering::Relaxed));
            if cur != last_seen {
                last_seen = cur;
                rev.set(cur);
            }
        }
    });
}

fn default_true() -> bool {
    true
}

fn is_true(b: &bool) -> bool {
    *b
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SemanticBlockConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default, rename = "argsPlaceholder", skip_serializing_if = "Option::is_none")]
    pub args_placeholder: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    #[serde(default = "default_true", skip_serializing_if = "is_true")]
    pub enabled: bool,
}

impl Default for SemanticBlockConfig {
    fn default() -> Self {
        Self {
            description: None,
            placeholder: None,
            args_placeholder: None,
            prompt: None,
            file: None,
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SemanticBlocksFile {
    /// Directories to scan for `<name>/SKILL.md` and `<name>.md` files.
    /// When `None`, [`DEFAULT_SCAN_DIRS`] is used.
    #[serde(default, rename = "scanDirs", skip_serializing_if = "Option::is_none")]
    pub scan_dirs: Option<Vec<String>>,
    /// Explicitly configured semantic block definitions keyed by tag name.
    #[serde(default)]
    pub blocks: BTreeMap<String, SemanticBlockConfig>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl SemanticBlocksFile {
    pub fn effective_scan_dirs(&self) -> Vec<String> {
        match &self.scan_dirs {
            Some(dirs) => dirs.clone(),
            None => DEFAULT_SCAN_DIRS.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SemanticBlockSource {
    BuiltIn,
    Inline,
    File,
    Discovered { dir: PathBuf },
    TagOnly,
}

impl SemanticBlockSource {
    pub fn badge(&self) -> &'static str {
        match self {
            Self::BuiltIn => "hidden from AI",
            Self::Inline => "prompt",
            Self::File => "file",
            Self::Discovered { .. } => "skill",
            Self::TagOnly => "tag",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSemanticBlock {
    pub tag: String,
    pub description: String,
    pub placeholder: Option<String>,
    pub args_placeholder: Option<String>,
    pub prompt: Option<String>,
    pub file: Option<PathBuf>,
    pub source: SemanticBlockSource,
    pub enabled: bool,
    /// True when defined explicitly in `semantic_blocks.json` (`blocks`), false when purely auto-discovered.
    pub is_custom: bool,
}

impl ResolvedSemanticBlock {
    pub fn has_skill_instructions(&self) -> bool {
        self.prompt.as_deref().is_some_and(|p| !p.trim().is_empty()) || self.file.is_some()
    }
}

pub fn config_path() -> PathBuf {
    settings::data_dir().join(FILE)
}

pub fn is_valid_tag_name(tag: &str) -> bool {
    !tag.is_empty()
        && !tag.starts_with(['/', '!', '?', '='])
        && !tag.chars().any(|c| c.is_whitespace() || matches!(c, '<' | '>'))
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("~/") {
        if let Some(home) = dirs::home_dir() {
            return home.join(rest);
        }
    } else if trimmed == "~" {
        if let Some(home) = dirs::home_dir() {
            return home;
        }
    }
    PathBuf::from(trimmed)
}

fn resolve_file_path(raw: &str, cwd: Option<&str>) -> PathBuf {
    let p = expand_tilde(raw);
    if p.is_absolute() {
        p
    } else if let Some(dir) = cwd.filter(|d| !d.trim().is_empty()) {
        Path::new(dir).join(p)
    } else {
        p
    }
}

pub fn load_config() -> SemanticBlocksFile {
    load_config_from(&config_path())
}

pub fn load_config_from(path: &Path) -> SemanticBlocksFile {
    let Ok(raw) = fs::read_to_string(path) else {
        return SemanticBlocksFile::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_config(cfg: &SemanticBlocksFile) -> io::Result<()> {
    save_config_to(&config_path(), cfg)
}

pub fn save_config_to(path: &Path, cfg: &SemanticBlocksFile) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let bytes = serde_json::to_vec_pretty(cfg).map_err(io::Error::other)?;
    fs::write(&tmp, bytes)?;
    fs::rename(tmp, path)?;
    bump_revision();
    Ok(())
}

/// Ensures `semantic_blocks.json` exists on disk with sensible defaults so
/// "Open semantic_blocks.json" opens a ready-to-edit file.
pub fn ensure_file() -> io::Result<PathBuf> {
    let path = config_path();
    if !path.exists() {
        let starter = SemanticBlocksFile {
            scan_dirs: Some(DEFAULT_SCAN_DIRS.iter().map(|s| (*s).to_owned()).collect()),
            blocks: BTreeMap::new(),
            extra: Map::new(),
        };
        save_config_to(&path, &starter)?;
    }
    Ok(path)
}

/// Parses optional YAML frontmatter (`--- ... ---`) from a skill/command markdown
/// file, returning `(name, description, body)`.
pub fn parse_markdown_skill(raw: &str) -> (Option<String>, Option<String>, String) {
    let normalized = raw.replace("\r\n", "\n");
    let trimmed_start = normalized.trim_start_matches('\u{feff}');
    let Some(after_open) = trimmed_start.strip_prefix("---\n") else {
        return (None, None, normalized.trim().to_owned());
    };
    let mut frontmatter_end = None;
    let mut pos = 0;
    for line in after_open.split_inclusive('\n') {
        let clean = line.trim_end_matches('\n').trim();
        if clean == "---" || clean == "..." {
            frontmatter_end = Some((pos, pos + line.len()));
            break;
        }
        pos += line.len();
    }
    let Some((fm_end, body_start)) = frontmatter_end else {
        return (None, None, normalized.trim().to_owned());
    };
    let fm = &after_open[..fm_end];
    let body = after_open[body_start..].trim().to_owned();

    let mut name = None;
    let mut description = None;
    let lines: Vec<&str> = fm.lines().collect();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if !line.starts_with([' ', '\t']) {
            if let Some((k, v)) = line.split_once(':') {
                let key = k.trim().to_ascii_lowercase();
                let val_raw = v.trim();
                let val = if matches!(val_raw, "|" | ">" | "|-" | ">-") {
                    let mut collected = Vec::new();
                    i += 1;
                    while i < lines.len()
                        && (lines[i].starts_with([' ', '\t']) || lines[i].trim().is_empty())
                    {
                        collected.push(lines[i].trim());
                        i += 1;
                    }
                    i = i.saturating_sub(1);
                    collected.join(" ").trim().to_owned()
                } else {
                    unquote_yaml_scalar(val_raw)
                };
                if !val.is_empty() {
                    if key == "name" {
                        name = Some(val);
                    } else if key == "description" {
                        description = Some(val);
                    }
                }
            }
        }
        i += 1;
    }
    (name, description, body)
}

fn unquote_yaml_scalar(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        s[1..s.len() - 1].trim().to_owned()
    } else {
        s.to_owned()
    }
}

fn first_summary_line(body: &str) -> String {
    for line in body.lines() {
        let trimmed = line.trim().trim_start_matches('#').trim();
        if !trimmed.is_empty() {
            let mut out: String = trimmed.chars().take(100).collect();
            if trimmed.chars().count() > 100 {
                out.push('…');
            }
            return out;
        }
    }
    String::new()
}

/// Scans a single directory for:
/// - `<dir>/<subname>/SKILL.md` (or `skill.md`)
/// - `<dir>/<name>.md` (excluding `README.md`)
pub fn scan_skill_dir(dir: &Path) -> Vec<ResolvedSemanticBlock> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            let skill_file = ["SKILL.md", "skill.md"]
                .iter()
                .map(|name| path.join(name))
                .find(|p| p.is_file());
            let Some(skill_file) = skill_file else {
                continue;
            };
            let fallback_tag = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .trim()
                .to_owned();
            if let Some(block) = load_discovered_file(dir, &skill_file, &fallback_tag) {
                found.push(block);
            }
        } else if path.is_file()
            && path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("md"))
        {
            let stem = path
                .file_stem()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .trim();
            if stem.is_empty() || stem.eq_ignore_ascii_case("readme") {
                continue;
            }
            if let Some(block) = load_discovered_file(dir, &path, stem) {
                found.push(block);
            }
        }
    }
    found.sort_by(|a, b| a.tag.cmp(&b.tag));
    found
}

fn load_discovered_file(dir: &Path, file: &Path, fallback_tag: &str) -> Option<ResolvedSemanticBlock> {
    let raw = fs::read_to_string(file).ok()?;
    let (fm_name, fm_desc, body) = parse_markdown_skill(&raw);
    let candidate = fm_name
        .as_deref()
        .map(str::trim)
        .filter(|s| is_valid_tag_name(s))
        .unwrap_or(fallback_tag);
    if !is_valid_tag_name(candidate) {
        return None;
    }
    let description = fm_desc
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| first_summary_line(&body));
    Some(ResolvedSemanticBlock {
        tag: candidate.to_owned(),
        description,
        placeholder: None,
        args_placeholder: None,
        prompt: None,
        file: Some(file.to_path_buf()),
        source: SemanticBlockSource::Discovered { dir: dir.to_path_buf() },
        enabled: true,
        is_custom: false,
    })
}

/// Rivet's built-in semantic blocks (always available in the `>` picker).
pub fn builtin_blocks() -> Vec<ResolvedSemanticBlock> {
    vec![ResolvedSemanticBlock {
        tag: crate::secrets::SECRET_TAG.to_owned(),
        description: "Store a secret or SSH key locally in Rivet. The AI knows it exists and can apply it via useSecret, but never sees its value.".to_owned(),
        placeholder: Some("Paste secret or SSH key (hidden from AI)…".to_owned()),
        args_placeholder: Some("name (optional — e.g. STRIPE_KEY, or blank for SSH)".to_owned()),
        prompt: None,
        file: None,
        source: SemanticBlockSource::BuiltIn,
        enabled: true,
        is_custom: false,
    }]
}

/// Resolves all built-in, configured, and auto-discovered semantic blocks (including
/// disabled ones when `include_disabled` is true, e.g. for the Settings tab).
pub fn resolve_all(cwd: Option<&str>, include_disabled: bool) -> Vec<ResolvedSemanticBlock> {
    let mut blocks = resolve_from_config(&load_config(), cwd, include_disabled);
    for builtin in builtin_blocks() {
        blocks.retain(|b| !b.tag.eq_ignore_ascii_case(&builtin.tag));
        blocks.insert(0, builtin);
    }
    blocks
}

pub fn resolve_from_config(
    cfg: &SemanticBlocksFile,
    cwd: Option<&str>,
    include_disabled: bool,
) -> Vec<ResolvedSemanticBlock> {
    let mut by_tag: BTreeMap<String, ResolvedSemanticBlock> = BTreeMap::new();
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();

    // 1. Scan configured global directories first.
    for raw_dir in cfg.effective_scan_dirs() {
        let dir = expand_tilde(&raw_dir);
        if dir.as_os_str().is_empty() || !seen_dirs.insert(dir.clone()) {
            continue;
        }
        for block in scan_skill_dir(&dir) {
            by_tag.entry(block.tag.to_ascii_lowercase()).or_insert(block);
        }
    }

    // 2. Scan workspace-local skill/command directories (take precedence over global).
    if let Some(cwd_str) = cwd.filter(|s| !s.trim().is_empty()) {
        let root = Path::new(cwd_str);
        for rel in WORKSPACE_SCAN_DIRS {
            let dir = root.join(rel);
            if !seen_dirs.insert(dir.clone()) {
                continue;
            }
            for block in scan_skill_dir(&dir) {
                by_tag.insert(block.tag.to_ascii_lowercase(), block);
            }
        }
    }

    // 3. Apply explicit `blocks` entries from `semantic_blocks.json` (highest precedence).
    for (raw_tag, entry) in &cfg.blocks {
        let tag = raw_tag.trim();
        if !is_valid_tag_name(tag) {
            continue;
        }
        let key = tag.to_ascii_lowercase();
        let existing = by_tag.remove(&key);

        let explicit_prompt = entry
            .prompt
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned);
        let explicit_file = entry
            .file
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|f| resolve_file_path(f, cwd));

        let file = explicit_file.or_else(|| existing.as_ref().and_then(|e| e.file.clone()));
        let mut description = entry
            .description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| existing.as_ref().map(|e| e.description.clone()).filter(|d| !d.is_empty()))
            .unwrap_or_default();

        if description.is_empty() {
            if let Some(ref fpath) = file {
                if let Ok(raw) = fs::read_to_string(fpath) {
                    let (_, fm_desc, body) = parse_markdown_skill(&raw);
                    description = fm_desc.unwrap_or_else(|| first_summary_line(&body));
                }
            } else if let Some(ref p) = explicit_prompt {
                description = first_summary_line(p);
            }
        }

        let source = if explicit_prompt.is_some() {
            SemanticBlockSource::Inline
        } else if entry.file.as_deref().is_some_and(|s| !s.trim().is_empty()) {
            SemanticBlockSource::File
        } else if let Some(prev) = existing {
            prev.source
        } else {
            SemanticBlockSource::TagOnly
        };

        by_tag.insert(
            key,
            ResolvedSemanticBlock {
                tag: tag.to_owned(),
                description,
                placeholder: entry.placeholder.clone(),
                args_placeholder: entry.args_placeholder.clone(),
                prompt: explicit_prompt,
                file,
                source,
                enabled: entry.enabled,
                is_custom: true,
            },
        );
    }

    by_tag
        .into_values()
        .filter(|b| include_disabled || b.enabled)
        .collect()
}

/// Reads the effective instruction text for `block` (combining `file` body and
/// inline `prompt` if both are present). Returns `None` for plain tag-only blocks.
pub fn load_instructions(block: &ResolvedSemanticBlock) -> Option<String> {
    let file_body = block.file.as_ref().and_then(|path| {
        let raw = fs::read_to_string(path).ok()?;
        let (_, _, body) = parse_markdown_skill(&raw);
        let trimmed = body.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_owned())
    });
    let inline = block
        .prompt
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    match (file_body, inline) {
        (Some(f), Some(i)) => Some(format!("{f}\n\n{i}")),
        (Some(f), None) => Some(f),
        (None, Some(i)) => Some(i),
        (None, None) => None,
    }
}

pub fn escape_xml_attr(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '"' => out.push_str("&quot;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(c),
        }
    }
    out
}

pub fn unescape_xml_attr(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

/// Formats an opening XML semantic tag with an optional `args="..."` attribute.
pub fn format_open_tag(tag: &str, args: &str) -> String {
    let trimmed_args = args.trim();
    if trimmed_args.is_empty() {
        format!("<{tag}>")
    } else {
        format!("<{tag} args=\"{}\">", escape_xml_attr(trimmed_args))
    }
}

/// Expands a skill-backed semantic block into the wire prompt sent to the ACP
/// harness. Returns `None` if `block` has no instructions (plain tag-only block).
pub fn expand_block_wire(block: &ResolvedSemanticBlock, args: &str, content: &str) -> Option<String> {
    let instructions = load_instructions(block)?;
    let trimmed_args = args.trim();
    let trimmed_content = content.trim();
    let has_args_var = instructions.contains("{{args}}");
    let has_content_var = instructions.contains("{{content}}") || instructions.contains("{{input}}");

    let open = format_open_tag(&block.tag, trimmed_args);
    let close = format!("</{}>", block.tag);

    if has_args_var || has_content_var {
        let mut rendered = instructions
            .replace("{{args}}", trimmed_args)
            .replace("{{content}}", trimmed_content)
            .replace("{{input}}", trimmed_content);
        if !has_content_var && !trimmed_content.is_empty() {
            rendered.push_str("\n\n");
            rendered.push_str(trimmed_content);
        }
        return Some(format!("{open}\n{}\n{close}", rendered.trim()));
    }

    let mut out = String::new();
    out.push_str(&open);
    out.push_str("\n<instructions>\n");
    out.push_str(instructions.trim());
    out.push_str("\n</instructions>");
    if !trimmed_content.is_empty() {
        out.push('\n');
        out.push_str(trimmed_content);
    }
    out.push('\n');
    out.push_str(&close);
    Some(out)
}

/// Quick-adds or updates a semantic block in `semantic_blocks.json`.
/// If `target` looks like a path to an existing file (or starts with `~/`, `/`, `./`, `../`,
/// or ends with `.md`), it is stored under `file`; otherwise as an inline `prompt`.
pub fn add_quick(tag: &str, target: &str) -> Result<(), String> {
    let tag = tag.trim();
    let target = target.trim();
    if !is_valid_tag_name(tag) {
        return Err("Tag must be a valid XML name (no spaces, <, >, or leading /, !, ?, =)".into());
    }
    if target.is_empty() {
        return Err("Provide an inline prompt or path to a skill/command .md file".into());
    }
    let looks_like_file = target.starts_with("~/")
        || target.starts_with('/')
        || target.starts_with("./")
        || target.starts_with("../")
        || (!target.contains('\n') && target.ends_with(".md"))
        || (!target.contains('\n') && expand_tilde(target).is_file());

    let mut cfg = load_config();
    let entry = cfg.blocks.entry(tag.to_owned()).or_default();
    entry.enabled = true;
    if looks_like_file {
        entry.file = Some(target.to_owned());
        entry.prompt = None;
    } else {
        entry.prompt = Some(target.to_owned());
        entry.file = None;
    }
    save_config(&cfg).map_err(|e| format!("Could not save {FILE}: {e}"))
}

pub fn set_enabled(tag: &str, enabled: bool) -> Result<(), String> {
    let tag = tag.trim();
    if !is_valid_tag_name(tag) {
        return Err("Invalid tag name".into());
    }
    let mut cfg = load_config();
    let entry = cfg.blocks.entry(tag.to_owned()).or_default();
    entry.enabled = enabled;
    save_config(&cfg).map_err(|e| format!("Could not save {FILE}: {e}"))
}

pub fn remove_block(tag: &str) -> Result<(), String> {
    let mut cfg = load_config();
    cfg.blocks.remove(tag.trim());
    save_config(&cfg).map_err(|e| format!("Could not save {FILE}: {e}"))
}

pub fn add_scan_dir(dir: &str) -> Result<(), String> {
    let dir = dir.trim();
    if dir.is_empty() {
        return Err("Directory path cannot be empty".into());
    }
    let mut cfg = load_config();
    let mut dirs = cfg.effective_scan_dirs();
    if !dirs.iter().any(|d| d == dir) {
        dirs.push(dir.to_owned());
    }
    cfg.scan_dirs = Some(dirs);
    save_config(&cfg).map_err(|e| format!("Could not save {FILE}: {e}"))
}

pub fn remove_scan_dir(dir: &str) -> Result<(), String> {
    let dir = dir.trim();
    let mut cfg = load_config();
    let mut dirs = cfg.effective_scan_dirs();
    dirs.retain(|d| d != dir);
    cfg.scan_dirs = Some(dirs);
    save_config(&cfg).map_err(|e| format!("Could not save {FILE}: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("rivet-sb-{label}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn parses_yaml_frontmatter_and_strips_it_from_body() {
        let raw = "---\nname: orient\ndescription: \"Orient to the repo\"\n---\n\n# Orient\nCheck git status.\n";
        let (name, desc, body) = parse_markdown_skill(raw);
        assert_eq!(name.as_deref(), Some("orient"));
        assert_eq!(desc.as_deref(), Some("Orient to the repo"));
        assert_eq!(body, "# Orient\nCheck git status.");
    }

    #[test]
    fn discovers_skill_dirs_and_flat_command_markdown_files() {
        let root = temp_dir("discover");
        fs::create_dir_all(root.join("orient")).unwrap();
        fs::write(
            root.join("orient/SKILL.md"),
            "---\nname: orient\ndescription: Inspect git and workspace\n---\nRun git status and summarize.",
        )
        .unwrap();
        fs::write(
            root.join("review.md"),
            "# Review\nReview all changed files carefully.",
        )
        .unwrap();
        fs::write(root.join("README.md"), "# Ignore me").unwrap();

        let cfg = SemanticBlocksFile {
            scan_dirs: Some(vec![root.to_string_lossy().into_owned()]),
            blocks: BTreeMap::new(),
            extra: Map::new(),
        };
        let resolved = resolve_from_config(&cfg, None, false);
        assert_eq!(resolved.len(), 2);
        assert_eq!(resolved[0].tag, "orient");
        assert_eq!(resolved[0].description, "Inspect git and workspace");
        assert_eq!(resolved[1].tag, "review");
        assert_eq!(resolved[1].description, "Review");

        let expanded = expand_block_wire(&resolved[0], "src/acp", "focus on composer").unwrap();
        assert_eq!(
            expanded,
            "<orient args=\"src/acp\">\n<instructions>\nRun git status and summarize.\n</instructions>\nfocus on composer\n</orient>"
        );

        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn inline_templates_substitute_args_and_content_and_respect_overrides() {
        let root = temp_dir("override");
        fs::write(root.join("orient.md"), "Discovered body").unwrap();

        let mut blocks = BTreeMap::new();
        blocks.insert(
            "orient".into(),
            SemanticBlockConfig {
                description: Some("Custom orient".into()),
                prompt: Some("Orient around {{args}}.\nFocus: {{content}}".into()),
                ..Default::default()
            },
        );
        blocks.insert(
            "disabled-tag".into(),
            SemanticBlockConfig {
                prompt: Some("Should not show".into()),
                enabled: false,
                ..Default::default()
            },
        );
        let cfg = SemanticBlocksFile {
            scan_dirs: Some(vec![root.to_string_lossy().into_owned()]),
            blocks,
            extra: Map::new(),
        };
        let enabled = resolve_from_config(&cfg, None, false);
        assert_eq!(enabled.len(), 1);
        assert_eq!(enabled[0].tag, "orient");
        assert_eq!(enabled[0].source, SemanticBlockSource::Inline);

        let wire = expand_block_wire(&enabled[0], "--deep", "composer.rs").unwrap();
        assert!(wire.starts_with("<orient args=\"--deep\">\n"));
        assert!(wire.contains("Orient around --deep.\nFocus: composer.rs"));
        assert!(wire.ends_with("\n</orient>"));

        let _ = fs::remove_dir_all(root);
    }
}
