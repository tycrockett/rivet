//! Inline Lucide-style 24×24 SVG icons for ACP tool cards (`stroke="currentColor"`).
//!
//! Rendered via `nsh_core::svg(ImageSrc::svg_markup(...))`, which inherits the
//! element's `.text_color(...)` natively so every icon follows Rivet's active theme.

use crate::theme::Vars;

/// Visual category for an ACP tool call's square tile icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolIcon {
    Read,
    Edit,
    Write,
    Delete,
    Move,
    Grep,
    Glob,
    Bash,
    Eval,
    Web,
    Task,
    Todo,
    Ask,
    Lsp,
    Think,
    SwitchMode,
    Mcp,
    Other,
}

impl ToolIcon {
    /// Picks the best icon from ACP tool `name` first, then ACP `kind`, then a
    /// lightweight title heuristic for agents that omit `name` and `kind`.
    pub fn resolve(name: Option<&str>, kind: Option<&str>, title: &str) -> Self {
        if let Some(raw) = name.map(str::trim).filter(|s| !s.is_empty()) {
            let lower = raw.to_ascii_lowercase();
            if lower.starts_with("mcp__") || lower.starts_with("mcp_") || lower.starts_with("mcp:") {
                return Self::Mcp;
            }
            match lower.as_str() {
                "read" | "read_file" | "view" | "cat" => return Self::Read,
                "edit" | "edit_file" | "multiedit" | "multi_edit" | "notebookedit" | "notebook_edit"
                | "patch" | "apply_patch" | "ast_edit" | "str_replace" | "replace_file_content"
                | "multi_replace_file_content" => return Self::Edit,
                "write" | "write_file" | "write_to_file" | "create_file" => return Self::Write,
                "delete" | "delete_file" | "remove" | "rm" => return Self::Delete,
                "move" | "rename" | "mv" => return Self::Move,
                "grep" | "ast_grep" | "search" | "ripgrep" | "rg" => return Self::Grep,
                "glob" | "find" | "find_files" | "list_files" | "ls" => return Self::Glob,
                "bash" | "shell" | "sh" | "zsh" | "run_command" | "execute" | "exec" | "command" | "shell_command"
                | "terminal" => return Self::Bash,
                "eval" | "python" | "debug" | "code" => return Self::Eval,
                "web_search" | "web_fetch" | "fetch" | "github" | "gitlab" | "browser" => return Self::Web,
                "task" | "subagent" | "sub_agent" | "agent" | "wait" | "wait_agent" | "spawn_agent"
                | "invoke_subagent" | "run_workflow" | "dispatch" | "delegate" | "agent_task" => return Self::Task,
                "todo" | "todowrite" | "todo_write" | "todoread" | "todo_read" | "plan" | "update_plan"
                | "update_steps" => return Self::Todo,
                "ask" | "ask_user" | "ask_question" | "askuserquestion" => return Self::Ask,
                "lsp" | "diagnostics" | "references" => return Self::Lsp,
                "think" | "checkpoint" | "rewind" | "retain" | "recall" | "reflect" | "learn" | "memory_edit" => {
                    return Self::Think;
                }
                "switch_mode" | "mode" => return Self::SwitchMode,
                _ => {}
            }
        }

        if let Some(k) = kind.map(str::trim).filter(|s| !s.is_empty()) {
            match k.to_ascii_lowercase().as_str() {
                "read" => return Self::Read,
                "edit" => return Self::Edit,
                "delete" => return Self::Delete,
                "move" => return Self::Move,
                "search" => return Self::Grep,
                "execute" => return Self::Bash,
                "think" => return Self::Think,
                "fetch" => return Self::Web,
                "task" | "subagent" | "sub_agent" | "agent" => return Self::Task,
                "todo" | "plan" => return Self::Todo,
                "switch_mode" => return Self::SwitchMode,
                _ => {}
            }
        }

        // Title fallback when an agent sends only human-readable titles.
        let lead = title.split_whitespace().next().unwrap_or("").to_ascii_lowercase();
        match lead.as_str() {
            "read" | "reading" => Self::Read,
            "edit" | "editing" | "update" | "updating" | "patch" => Self::Edit,
            "write" | "writing" | "create" | "creating" => Self::Write,
            "delete" | "deleting" | "remove" => Self::Delete,
            "move" | "moving" | "rename" => Self::Move,
            "grep" | "search" | "searching" => Self::Grep,
            "glob" | "find" | "finding" | "list" | "listing" => Self::Glob,
            "bash" | "run" | "running" | "exec" | "execute" => Self::Bash,
            "eval" => Self::Eval,
            "fetch" | "fetching" | "web" => Self::Web,
            "task" | "agent" | "subagent" | "sub-agent" | "workflow" | "delegate" | "delegating" => Self::Task,
            "todo" | "plan" => Self::Todo,
            "ask" => Self::Ask,
            "lsp" => Self::Lsp,
            _ => Self::Other,
        }
    }

    /// Whether this tool represents an execution or subagent job that renders as
    /// a full-width card instead of a compact square tile.
    pub fn is_job(self) -> bool {
        matches!(self, Self::Bash | Self::Task | Self::Eval)
    }

    /// Whether this tool delegates work to a subagent/workflow and should render
    /// with the dedicated subagent card treatment instead of an execution card.
    pub fn is_subagent(self) -> bool {
        matches!(self, Self::Task)
    }

    /// Whether this tool manages a todo list or plan and should render as a
    /// dedicated full-width collapsible checklist card.
    pub fn is_todo(self) -> bool {
        matches!(self, Self::Todo)
    }

    /// Whether this tool edits or writes a file and should render inline with
    /// a live diff card instead of hiding behind a compact square tile.
    pub fn is_edit(self) -> bool {
        matches!(self, Self::Edit | Self::Write)
    }

    /// Short human label fallback for a compact tile when the title is empty.
    pub fn short_name(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Write => "write",
            Self::Delete => "delete",
            Self::Move => "move",
            Self::Grep => "grep",
            Self::Glob => "glob",
            Self::Bash => "bash",
            Self::Eval => "eval",
            Self::Web => "web",
            Self::Task => "task",
            Self::Todo => "todo",
            Self::Ask => "ask",
            Self::Lsp => "lsp",
            Self::Think => "think",
            Self::SwitchMode => "mode",
            Self::Mcp => "mcp",
            Self::Other => "tool",
        }
    }

    /// Theme color accent for this icon category.
    pub fn color(self, v: &Vars) -> u32 {
        match self {
            Self::Read | Self::Glob => v.info,
            Self::Edit | Self::Write | Self::Move => v.accent,
            Self::Delete => v.error,
            Self::Grep | Self::Web | Self::Lsp => v.info,
            Self::Bash | Self::Eval => v.success,
            Self::Task | Self::Mcp | Self::SwitchMode => v.accent,
            Self::Todo | Self::Ask | Self::Think | Self::Other => v.fg,
        }
    }

    /// Inline 24×24 SVG markup using `stroke="currentColor"`.
    pub fn svg(self) -> &'static str {
        match self {
            Self::Read => SVG_READ,
            Self::Edit => SVG_EDIT,
            Self::Write => SVG_WRITE,
            Self::Delete => SVG_DELETE,
            Self::Move => SVG_MOVE,
            Self::Grep => SVG_GREP,
            Self::Glob => SVG_GLOB,
            Self::Bash => SVG_BASH,
            Self::Eval => SVG_EVAL,
            Self::Web => SVG_WEB,
            Self::Task => SVG_TASK,
            Self::Todo => SVG_TODO,
            Self::Ask => SVG_ASK,
            Self::Lsp => SVG_LSP,
            Self::Think => SVG_THINK,
            Self::SwitchMode => SVG_SWITCH_MODE,
            Self::Mcp => SVG_MCP,
            Self::Other => SVG_OTHER,
        }
    }
}

/// Condenses a verbose tool title (e.g. `"Reading src/agent_tab.rs"` or
/// `"bash: cargo test --lib"`) into a compact label that fits under an 88px tile.
pub fn tile_label(icon: ToolIcon, name: Option<&str>, title: &str) -> String {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return name.unwrap_or_else(|| icon.short_name()).to_owned();
    }
    // Look for a path-like token to show its filename (e.g. `src/agent_tab.rs` -> `agent_tab.rs`).
    if matches!(icon, ToolIcon::Read | ToolIcon::Edit | ToolIcon::Write | ToolIcon::Delete | ToolIcon::Move) {
        if let Some(tok) = trimmed
            .split_whitespace()
            .rev()
            .map(|t| t.trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '(' | ')' | ',' | ':')))
            .find(|t| t.contains('/') || t.contains('.'))
        {
            let clean = tok.split(':').next().unwrap_or(tok);
            if let Some(base) = clean.rsplit('/').next().filter(|s| !s.is_empty()) {
                return base.to_owned();
            }
        }
    }
    // Strip a redundant leading tool verb (`"grep foo"` -> `"foo"`, `"bash: ls"` -> `"ls"`).
    if let Some((first, rest)) = trimmed.split_once(|c: char| c.is_whitespace() || c == ':') {
        let f = first.trim_end_matches(':').to_ascii_lowercase();
        let rest = rest.trim_start_matches([':', ' ']);
        if !rest.is_empty() && matches!(f.as_str(), "read" | "reading" | "edit" | "editing" | "write" | "writing" | "grep" | "glob" | "find" | "bash" | "run" | "running" | "eval" | "web_search" | "task") {
            return rest.to_owned();
        }
    }
    trimmed.to_owned()
}

// FileText
const SVG_READ: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M10 9H8"/><path d="M16 13H8"/><path d="M16 17H8"/></svg>"#;

// SquarePen
const SVG_EDIT: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2v-7"/><path d="M18.375 2.625a1 1 0 0 1 3 3l-9.013 9.014a2 2 0 0 1-.853.505l-2.873.84a.5.5 0 0 1-.62-.62l.84-2.873a2 2 0 0 1 .506-.852z"/></svg>"#;

// FilePlus
const SVG_WRITE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7Z"/><path d="M14 2v4a2 2 0 0 0 2 2h4"/><path d="M9 15h6"/><path d="M12 18v-6"/></svg>"#;

// Trash2
const SVG_DELETE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M3 6h18"/><path d="M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6"/><path d="M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2"/><line x1="10" x2="10" y1="11" y2="17"/><line x1="14" x2="14" y1="11" y2="17"/></svg>"#;

// FolderInput
const SVG_MOVE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M2 9V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.69.9l.81 1.2a2 2 0 0 0 1.67.9H20a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H4a2 2 0 0 1-2-2v-1"/><path d="M2 13h10"/><path d="m9 16 3-3-3-3"/></svg>"#;

// Search
const SVG_GREP: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="8"/><path d="m21 21-4.3-4.3"/></svg>"#;

// FolderSearch
const SVG_GLOB: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M10.7 20H4a2 2 0 0 1-2-2V5a2 2 0 0 1 2-2h3.9a2 2 0 0 1 1.69.9l.81 1.2a2 2 0 0 0 1.67.9H20a2 2 0 0 1 2 2v4.1"/><path d="m21 21-1.9-1.9"/><circle cx="17" cy="17" r="3"/></svg>"#;

// SquareTerminal
const SVG_BASH: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><rect width="18" height="18" x="3" y="3" rx="2"/><path d="m7 11 2-2-2-2"/><path d="M11 13h4"/></svg>"#;

// CodeXml
const SVG_EVAL: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="m18 16 4-4-4-4"/><path d="m6 8-4 4 4 4"/><path d="m14.5 4-5 16"/></svg>"#;

// Globe
const SVG_WEB: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="10"/><path d="M12 2a14.5 14.5 0 0 0 0 20 14.5 14.5 0 0 0 0-20"/><path d="M2 12h20"/></svg>"#;

// Bot
const SVG_TASK: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M12 8V4H8"/><rect width="16" height="12" x="4" y="8" rx="2"/><path d="M2 14h2"/><path d="M20 14h2"/><path d="M15 13v2"/><path d="M9 13v2"/></svg>"#;

// ListChecks
const SVG_TODO: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="m3 17 2 2 4-4"/><path d="m3 7 2 2 4-4"/><path d="M13 6h8"/><path d="M13 12h8"/><path d="M13 18h8"/></svg>"#;

// MessageCircleQuestion
const SVG_ASK: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M7.9 20A9 9 0 1 0 4 16.1L2 22Z"/><path d="M9.09 9a3 3 0 0 1 5.83 1c0 2-3 3-3 3"/><path d="M12 17h.01"/></svg>"#;

// Braces
const SVG_LSP: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M8 3H7a2 2 0 0 0-2 2v5a2 2 0 0 1-2 2 2 2 0 0 1 2 2v5c0 1.1.9 2 2 2h1"/><path d="M16 21h1a2 2 0 0 0 2-2v-5c0-1.1.9-2 2-2a2 2 0 0 1-2-2V5a2 2 0 0 0-2-2h-1"/></svg>"#;

// Sparkles
const SVG_THINK: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M9.937 15.5A2 2 0 0 0 8.5 14.063l-6.135-1.582a.5.5 0 0 1 0-.962L8.5 9.936A2 2 0 0 0 9.937 8.5l1.582-6.135a.5.5 0 0 1 .963 0L14.063 8.5A2 2 0 0 0 15.5 9.937l6.135 1.581a.5.5 0 0 1 0 .964L15.5 14.063a2 2 0 0 0-1.437 1.437l-1.582 6.135a.5.5 0 0 1-.963 0z"/><path d="M20 3v4"/><path d="M22 5h-4"/></svg>"#;

/// Lucide `StickyNote` SVG for Rivet note attachment squares in the composer.
pub const NOTE_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M16 3H5a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h14a2 2 0 0 0 2-2V8Z"/><path d="M15 3v4a2 2 0 0 0 2 2h4"/></svg>"#;

/// Lucide `Copy` SVG for message and drawer copy icon buttons.
pub const COPY_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><rect width="14" height="14" x="8" y="8" rx="2" ry="2"/><path d="M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2"/></svg>"#;

/// Lucide `Check` SVG shown briefly after copying to clipboard.
pub const CHECK_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M20 6 9 17l-5-5"/></svg>"#;

/// Lucide `Laptop` SVG for the Local workspace sidebar tab icon.
pub const LAPTOP_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M18 5a2 2 0 0 1 2 2v8.526a2 2 0 0 0 .212.897l1.068 2.127a1 1 0 0 1-.9 1.45H3.62a1 1 0 0 1-.9-1.45l1.068-2.127A2 2 0 0 0 4 15.526V7a2 2 0 0 1 2-2z"/><path d="M20.054 15.987H3.946"/></svg>"#;

/// Lucide `Server` SVG for the Remote machines sidebar tab icon.
pub const SERVER_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><rect width="20" height="8" x="2" y="2" rx="2" ry="2"/><rect width="20" height="8" x="2" y="14" rx="2" ry="2"/><line x1="6" x2="6.01" y1="6" y2="6"/><line x1="6" x2="6.01" y1="18" y2="18"/></svg>"#;

// SlidersHorizontal
const SVG_SWITCH_MODE: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><line x1="21" x2="14" y1="4" y2="4"/><line x1="10" x2="3" y1="4" y2="4"/><line x1="21" x2="12" y1="12" y2="12"/><line x1="8" x2="3" y1="12" y2="12"/><line x1="21" x2="16" y1="20" y2="20"/><line x1="12" x2="3" y1="20" y2="20"/><line x1="14" x2="14" y1="2" y2="6"/><line x1="8" x2="8" y1="10" y2="14"/><line x1="16" x2="16" y1="18" y2="22"/></svg>"#;

// Plug
const SVG_MCP: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M12 22v-5"/><path d="M9 8V2"/><path d="M15 8V2"/><path d="M18 8v5a4 4 0 0 1-4 4h-4a4 4 0 0 1-4-4V8Z"/></svg>"#;

// Wrench
const SVG_OTHER: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76z"/></svg>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_by_name_then_kind_then_title() {
        assert_eq!(ToolIcon::resolve(Some("read"), Some("other"), ""), ToolIcon::Read);
        assert_eq!(ToolIcon::resolve(Some("mcp__rivet_savenote"), Some("other"), ""), ToolIcon::Mcp);
        assert_eq!(ToolIcon::resolve(Some("glob"), Some("search"), ""), ToolIcon::Glob);
        assert_eq!(ToolIcon::resolve(Some("grep"), Some("search"), ""), ToolIcon::Grep);
        assert_eq!(ToolIcon::resolve(None, Some("execute"), "something"), ToolIcon::Bash);
        assert_eq!(ToolIcon::resolve(None, None, "Read src/lib.rs"), ToolIcon::Read);
        assert_eq!(ToolIcon::resolve(None, None, "unknown"), ToolIcon::Other);
    }

    #[test]
    fn condenses_tile_labels() {
        assert_eq!(tile_label(ToolIcon::Read, Some("read"), "Reading src/agent_tab.rs:10-40"), "agent_tab.rs");
        assert_eq!(tile_label(ToolIcon::Bash, Some("bash"), "bash: cargo test --lib"), "cargo test --lib");
        assert_eq!(tile_label(ToolIcon::Grep, Some("grep"), "grep block_caret"), "block_caret");
    }

    #[test]
    fn classifies_execution_and_subagent_tools_as_jobs() {
        assert!(ToolIcon::Bash.is_job());
        assert!(ToolIcon::Task.is_job());
        assert!(ToolIcon::Eval.is_job());
        assert!(!ToolIcon::Read.is_job());
        assert!(!ToolIcon::Edit.is_job());
        assert!(!ToolIcon::Grep.is_job());
        assert!(!ToolIcon::Web.is_job());
        assert!(!ToolIcon::Mcp.is_job());

        assert!(ToolIcon::Task.is_subagent());
        assert!(!ToolIcon::Bash.is_subagent());
        assert!(!ToolIcon::Eval.is_subagent());
        assert!(!ToolIcon::Read.is_subagent());

        assert_eq!(ToolIcon::resolve(Some("invoke_subagent"), None, ""), ToolIcon::Task);
        assert_eq!(ToolIcon::resolve(Some("spawn_agent"), None, ""), ToolIcon::Task);
        assert_eq!(ToolIcon::resolve(Some("run_workflow"), None, ""), ToolIcon::Task);
        assert_eq!(ToolIcon::resolve(None, Some("subagent"), "Explore auth"), ToolIcon::Task);
        assert_eq!(ToolIcon::resolve(Some("shell_command"), None, ""), ToolIcon::Bash);

        assert!(ToolIcon::Todo.is_todo());
        assert!(!ToolIcon::Bash.is_todo());
        assert!(!ToolIcon::Read.is_todo());
        assert_eq!(ToolIcon::resolve(Some("todo"), None, ""), ToolIcon::Todo);
        assert_eq!(ToolIcon::resolve(Some("todo_write"), None, ""), ToolIcon::Todo);
        assert_eq!(ToolIcon::resolve(Some("TodoWrite"), None, ""), ToolIcon::Todo);
        assert_eq!(ToolIcon::resolve(Some("update_plan"), None, ""), ToolIcon::Todo);
        assert_eq!(ToolIcon::resolve(Some("update_steps"), None, ""), ToolIcon::Todo);
        assert_eq!(ToolIcon::resolve(None, Some("plan"), "Update plan"), ToolIcon::Todo);

        assert!(ToolIcon::Edit.is_edit());
        assert!(ToolIcon::Write.is_edit());
        assert!(!ToolIcon::Read.is_edit());
        assert!(!ToolIcon::Bash.is_edit());
        assert!(!ToolIcon::Task.is_edit());
        assert_eq!(ToolIcon::resolve(Some("Edit"), None, ""), ToolIcon::Edit);
        assert_eq!(ToolIcon::resolve(Some("MultiEdit"), None, ""), ToolIcon::Edit);
        assert_eq!(ToolIcon::resolve(Some("NotebookEdit"), None, ""), ToolIcon::Edit);
        assert_eq!(ToolIcon::resolve(Some("apply_patch"), None, ""), ToolIcon::Edit);
        assert_eq!(ToolIcon::resolve(Some("write_to_file"), None, ""), ToolIcon::Write);
    }
}
