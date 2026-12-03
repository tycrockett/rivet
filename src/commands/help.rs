//! Command help metadata and lookup: the single source of truth for
//! `/help`, `/help <command>`, the `/` menu hints, and `#run`'s verb and
//! flag completions.

use std::collections::BTreeMap;

use super::rich::{HelpDetail, HelpFlag, HelpGroup, HelpItem, HelpOverview};

/// Where a command runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Availability {
    /// Available directly in the Rivet palette.
    Available,
    /// Runs only inside `/finder` (`cd`, `..`, `mkdir`).
    FinderOnly,
    /// Listed in the legacy registry, not ported to Rivet.
    Unavailable,
}

/// Static documentation for one command or palette prefix.
#[derive(Debug, Clone, Copy)]
pub struct HelpEntry {
    pub name: &'static str,
    pub category: &'static str,
    pub summary: &'static str,
    pub usage: &'static [&'static str],
    pub flags: &'static [(&'static str, &'static str)],
    /// Short flag tokens offered by `#run <cmd> -…` completion.
    pub completion_flags: &'static [&'static str],
    pub examples: &'static [&'static str],
    pub notes: &'static str,
    pub availability: Availability,
    /// Whether this entry uses a leading `/` when invoked in the palette.
    pub slash: bool,
    /// Whether `#run` in scripts can invoke this entry.
    pub script_runnable: bool,
}

/// Categories in display order for `/help`.
pub const CATEGORIES: &[&str] = &[
    "Workspace & Views",
    "Shell & Palette",
    "Palette Prefixes",
    "Git · Branches & Worktrees",
    "Git · Commits & Remotes",
    "Git · Stash",
];

pub const ENTRIES: &[HelpEntry] = &[
    // ── Git · Branches & Worktrees ──
    HelpEntry {
        name: "new",
        category: "Git · Branches & Worktrees",
        summary: "Create a branch, a worktree, or both",
        usage: &[
            "/new <branch>",
            "/new <branch> -b [--parent <ref>]",
            "/new [branch] -w",
            "/new <branch> -bw [--parent <ref>]",
        ],
        flags: &[
            ("-b, --branch", "Create a new branch"),
            ("-w, --worktree", "Create a worktree at ~/.worktrees/<repo>/<branch>"),
            ("-bw", "Create both branch and worktree (default when naming a branch)"),
            ("--parent <ref>", "Base branch to cut from (defaults to the default branch)"),
        ],
        completion_flags: &["-b", "-w", "-bw", "--parent"],
        examples: &["/new feat-auth", "/new feat-auth -b", "/new feat-auth --parent main", "/new -w"],
        notes: "With no flags, /new <branch> creates both a branch and a worktree and opens a tab for it. /new -w with no name moves the current branch into a worktree.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "go",
        category: "Git · Branches & Worktrees",
        summary: "Switch to a branch",
        usage: &["/go <branch> [--here]", "/go --default"],
        flags: &[
            ("--default", "Print the repository's default branch"),
            ("--here", "Check out the branch here instead of switching to its worktree"),
        ],
        completion_flags: &["--default", "--here"],
        examples: &["/go main", "/go feat-auth --here", "/go --default"],
        notes: "If the target branch has a worktree, /go moves Rivet to that worktree unless --here is passed.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "list",
        category: "Git · Branches & Worktrees",
        summary: "List branches (click a branch to switch)",
        usage: &["/list"],
        flags: &[
            ("-b, --branch", "List branches (default)"),
            ("-c, --commit", "Not available in Rivet"),
            ("-s, --stash", "Not available in Rivet"),
        ],
        completion_flags: &["-b", "-c", "-s"],
        examples: &["/list"],
        notes: "Shows each branch's worktree badge, last commit, and whether origin has it. Click any branch row to run /go on it.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "delete",
        category: "Git · Branches & Worktrees",
        summary: "Delete a branch (and worktree) or drop a stash",
        usage: &["/delete [branch] [-r] [-v]", "/delete -s [index]"],
        flags: &[
            ("-b", "Delete a branch (default; omit branch to delete the current one)"),
            ("-r, --remote", "Delete the branch on origin instead of locally"),
            ("-v, --verify", "Fetch first and abort if the branch still exists on origin"),
            ("-s, --stash", "Drop a stash by index (default 0)"),
        ],
        completion_flags: &["-b", "-s", "-r", "-v"],
        examples: &["/delete old-branch", "/delete -v", "/delete old-branch -r", "/delete -s 0"],
        notes: "Deleting a worktree branch closes its workspace tab and removes the worktree before deleting the branch.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "rename",
        category: "Git · Branches & Worktrees",
        summary: "Rename the current branch and its worktree",
        usage: &["/rename <new-name>"],
        flags: &[],
        completion_flags: &[],
        examples: &["/rename feat-login-v2"],
        notes: "Also updates the remote branch on origin (if pushed) and moves the worktree directory and tab.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "prune",
        category: "Git · Branches & Worktrees",
        summary: "Delete local branches with no remote",
        usage: &["/prune"],
        flags: &[],
        completion_flags: &[],
        examples: &["/prune"],
        notes: "Runs git fetch -p first, then deletes local branches (excluding the default branch) that have no matching origin branch.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "trace",
        category: "Git · Branches & Worktrees",
        summary: "Show ancestor branches and their distance",
        usage: &["/trace"],
        flags: &[],
        completion_flags: &[],
        examples: &["/trace"],
        notes: "Lists branches whose tip is an ancestor of HEAD, nearest first.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    // ── Git · Commits & Remotes ──
    HelpEntry {
        name: "commit",
        category: "Git · Commits & Remotes",
        summary: "Stage, commit, and push",
        usage: &[
            "/commit \"<message>\" [-p] [-f]",
            "/commit <path> \"<message>\" [-p] [-f]",
            "/commit pop [hash|path]",
        ],
        flags: &[
            ("-p, --push", "Push after committing (also pushes automatically if upstream exists)"),
            ("-f, --force", "Force-push using --force-with-lease"),
            ("--ai", "Not available in Rivet"),
        ],
        completion_flags: &["--ai", "-p", "-f"],
        examples: &[
            "/commit \"Fix help output\"",
            "/commit src/ \"Update palette\" -p",
            "/commit pop",
        ],
        notes: "Stages `.` (or `<path>`), commits with the message, and pushes if `-p` is set or the branch already tracks origin.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "amend",
        category: "Git · Commits & Remotes",
        summary: "Rewrite a commit message",
        usage: &["/amend \"<message>\"", "/amend --hash <sha> \"<message>\""],
        flags: &[("--hash <sha>", "Reword a specific earlier commit via rebase")],
        completion_flags: &["--hash"],
        examples: &["/amend \"Clarify error message\"", "/amend --hash a1b2c3d \"Better subject\""],
        notes: "",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "commit pop",
        category: "Git · Commits & Remotes",
        summary: "Undo the last commit, drop a commit, or restore a file",
        usage: &["/commit pop", "/commit pop <hash>", "/commit pop <file>"],
        flags: &[],
        completion_flags: &[],
        examples: &["/commit pop", "/commit pop a1b2c3d", "/commit pop src/main.rs"],
        notes: "With no argument, resets HEAD~ keeping changes in the working tree. With a commit hash, drops that commit from history. With a file path, restores it from the default branch (or removes it if new).",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "push",
        category: "Git · Commits & Remotes",
        summary: "Push the current branch",
        usage: &["/push [-f]"],
        flags: &[("-f, --force", "Force-push with --force-with-lease")],
        completion_flags: &["-f"],
        examples: &["/push", "/push -f"],
        notes: "Sets the upstream tracking branch automatically when pushing a new branch.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "fetch",
        category: "Git · Commits & Remotes",
        summary: "Fetch and report remote status",
        usage: &["/fetch"],
        flags: &[],
        completion_flags: &[],
        examples: &["/fetch"],
        notes: "Runs git fetch -p and checks whether origin still has the current branch.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "merge",
        category: "Git · Commits & Remotes",
        summary: "Merge a branch into the current one",
        usage: &["/merge <branch>"],
        flags: &[],
        completion_flags: &[],
        examples: &["/merge main"],
        notes: "Lists conflicted files as clickable links (opening in Helix) if the merge hits conflicts.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "sync",
        category: "Git · Commits & Remotes",
        summary: "Pull the default branch and merge it in",
        usage: &["/sync [branch]"],
        flags: &[],
        completion_flags: &[],
        examples: &["/sync", "/sync release"],
        notes: "Pulls origin/<branch> (defaults to the repo's default branch) where it is checked out, then merges it into the current branch.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "status",
        category: "Git · Commits & Remotes",
        summary: "Show working tree status and diffs",
        usage: &["/status [--all]", "/status --show[=<hash|path>]"],
        flags: &[
            ("--all", "Include diff stats since the default branch merge-base"),
            ("-s, --show [hash|path]", "Print the working tree diff, a commit diff, or a file's diff"),
        ],
        completion_flags: &["--all", "--show"],
        examples: &["/status", "/status --all", "/status --show", "/status --show=src/lib.rs"],
        notes: "Click any file in the status card to open it in Helix.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "reset",
        category: "Git · Commits & Remotes",
        summary: "Discard all uncommitted work",
        usage: &["/reset --hard [branch]"],
        flags: &[("--hard", "Required confirmation flag; runs git reset --hard and git clean -fd")],
        completion_flags: &["--hard"],
        examples: &["/reset --hard", "/reset --hard main"],
        notes: "Pass a branch name to reset back to where the current branch forked from origin/<branch>.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "open",
        category: "Git · Commits & Remotes",
        summary: "Open the branch's PR/compare page or open a file in Helix",
        usage: &["/open [--browser]", "/open <path>[:line[:column]]"],
        flags: &[("--browser", "Open the PR or compare page in the system browser instead of a web tab")],
        completion_flags: &["--browser"],
        examples: &["/open", "/open --browser", "/open src/lib.rs:42"],
        notes: "Typing /open followed by a space autocompletes workspace files fuzzily. Paths open in Helix (hx) in a new terminal.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    // ── Git · Stash ──
    HelpEntry {
        name: "stash",
        category: "Git · Stash",
        summary: "Stash working tree changes (including untracked files)",
        usage: &["/stash"],
        flags: &[],
        completion_flags: &[],
        examples: &["/stash"],
        notes: "Runs git stash -u.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "apply",
        category: "Git · Stash",
        summary: "Apply the latest stash",
        usage: &["/apply"],
        flags: &[],
        completion_flags: &[],
        examples: &["/apply"],
        notes: "Keeps the stash entry after applying.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "pop",
        category: "Git · Stash",
        summary: "Pop a stash by index",
        usage: &["/pop [index]"],
        flags: &[],
        completion_flags: &[],
        examples: &["/pop", "/pop 1"],
        notes: "Defaults to stash@{0} when no index is given.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "show",
        category: "Git · Stash",
        summary: "Show a stash as a diff",
        usage: &["/show [index]"],
        flags: &[],
        completion_flags: &[],
        examples: &["/show", "/show 1"],
        notes: "Defaults to stash@{0} when no index is given.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    // ── Workspace & Views ──
    HelpEntry {
        name: "finder",
        category: "Workspace & Views",
        summary: "Browse folders, change directory, add tabs, and jump to bookmarks",
        usage: &["/finder", "/finder <bookmark>"],
        flags: &[],
        completion_flags: &[],
        examples: &["/finder", "/finder rivet"],
        notes: "Inside the finder, type a folder name, cd <path>, .., ~, mkdir <name>, tab [<folder>], bm <name>, bm add|rm <name>, or exit.",
        availability: Availability::Available,
        slash: true,
        script_runnable: false,
    },
    HelpEntry {
        name: "diff",
        category: "Workspace & Views",
        summary: "Review file changes in a Changes tab",
        usage: &["/diff", "/diff --commit <hash>", "/diff --since <hash>"],
        flags: &[
            ("-c, --commit <hash>", "Show changes for a single commit"),
            ("-s, --since <hash>", "Show changes across <hash>..HEAD"),
        ],
        completion_flags: &["--commit <hash>", "--since <hash>"],
        examples: &["/diff", "/diff --commit HEAD~1", "/diff --since main"],
        notes: "With no flags, opens the working tree diff (or the branch diff when the working tree is clean).",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "tab",
        category: "Workspace & Views",
        summary: "Manage workspace tabs and groups",
        usage: &[
            "/tab [--name <name>] [--path <path>]",
            "/tab rm",
            "/tab group <name>",
            "/tab group --name <new-name>",
            "/tab add <group>",
            "/tab ungroup",
        ],
        flags: &[
            ("--name <name>", "Set or rename a tab's or group's name"),
            ("--path <path>", "Rename the tab at a specific path"),
        ],
        completion_flags: &["--name", "--path"],
        examples: &["/tab", "/tab --name api", "/tab group auth", "/tab add auth", "/tab rm"],
        notes: "Running /tab adds the current directory as a tab (or renames it when --name is given). /tab session is not available in Rivet.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "bm",
        category: "Workspace & Views",
        summary: "Manage directory bookmarks",
        usage: &["/bm add <name>", "/bm list", "/bm rm <name>"],
        flags: &[],
        completion_flags: &[],
        examples: &["/bm add rivet", "/bm list", "/bm rm rivet"],
        notes: "Use /finder <bookmark> to jump to a bookmark. Bare /bm and /bm go are not available in Rivet.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "terminal",
        category: "Workspace & Views",
        summary: "Open an interactive terminal or list orphaned terminals",
        usage: &["/terminal", "/terminal -o"],
        flags: &[("-o, --orphan", "List terminals whose directory is gone or has no workspace tab")],
        completion_flags: &["-o", "--orphan"],
        examples: &["/terminal", "/terminal -o"],
        notes: "",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "browser",
        category: "Workspace & Views",
        summary: "Open a browser tab, optionally at a URL",
        usage: &["/browser [url]", "/browser <url> -o"],
        flags: &[("-o, --open", "Open the URL in the system browser instead of a web tab")],
        completion_flags: &["-o"],
        examples: &["/browser", "/browser localhost:3000", "/browser https://github.com -o"],
        notes: "",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "rivet",
        category: "Workspace & Views",
        summary: "Open a native ACP agent tab (shortcut: /r; uses Settings → ACP command)",
        usage: &["/rivet", "/r", "/rivet <agent>", "/r <agent>", "/rivet <command> [args…]"],
        flags: &[],
        completion_flags: &[],
        examples: &["/rivet", "/r", "/r agy", "/r claude", "/r o", "/rivet agy acp --sandbox"],
        notes: "Shortcut: `/r`. With no arguments runs the ACP command from Settings (default `omp acp`). A single word `<bin>` auto-detects its protocol from `--help` (`acp`, Claude Code `stream-json`, or `--mode rpc`) and resolves zsh/bash aliases if not on PATH; multiple arguments run verbatim (or append flags to the detected launch args).",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "notes",
        category: "Workspace & Views",
        summary: "Open or manage project notes for this directory",
        usage: &["/notes", "/notes --list", "/notes clear"],
        flags: &[("--list", "List all saved directory notes")],
        completion_flags: &["--list"],
        examples: &["/notes", "/notes --list", "/notes clear"],
        notes: "Notes are stored in directory-notes/ inside Rivet's data directory.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "settings",
        category: "Workspace & Views",
        summary: "Open the Settings tab",
        usage: &["/settings"],
        flags: &[],
        completion_flags: &[],
        examples: &["/settings"],
        notes: "settings set and settings list are not available in Rivet.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    // ── Shell & Palette ──
    HelpEntry {
        name: "ls",
        category: "Shell & Palette",
        summary: "List directory contents",
        usage: &["/ls"],
        flags: &[],
        completion_flags: &[],
        examples: &["/ls"],
        notes: "Click a directory in the listing to cd into it.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "pwd",
        category: "Shell & Palette",
        summary: "Print working directory",
        usage: &["/pwd"],
        flags: &[],
        completion_flags: &[],
        examples: &["/pwd"],
        notes: "",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "git",
        category: "Shell & Palette",
        summary: "Pass any command straight through to git",
        usage: &["/git <args…>"],
        flags: &[],
        completion_flags: &[],
        examples: &["/git log -n 5 --oneline", "/git diff --stat"],
        notes: "",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "clear",
        category: "Shell & Palette",
        summary: "Clear results, keep the Rivet palette open",
        usage: &["/clear"],
        flags: &[],
        completion_flags: &[],
        examples: &["/clear"],
        notes: "Running jobs stay visible so you can still Cancel or Continue them.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "close",
        category: "Shell & Palette",
        summary: "Close the Rivet palette",
        usage: &["/close"],
        flags: &[],
        completion_flags: &[],
        examples: &["/close"],
        notes: "",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "exit",
        category: "Shell & Palette",
        summary: "Quit Rivet",
        usage: &["/exit"],
        flags: &[],
        completion_flags: &[],
        examples: &["/exit"],
        notes: "Running PTY daemon terminals survive app exit and reattach on next launch.",
        availability: Availability::Available,
        slash: true,
        script_runnable: false,
    },
    HelpEntry {
        name: "help",
        category: "Shell & Palette",
        summary: "Browse commands by category or inspect a command",
        usage: &["/help", "/help <command>", "/help <category>"],
        flags: &[],
        completion_flags: &[],
        examples: &["/help", "/help new", "/help commit pop", "/help git"],
        notes: "Click any command in /help to view its usage, flags, and examples.",
        availability: Availability::Available,
        slash: true,
        script_runnable: true,
    },
    // ── Palette Prefixes ──
    HelpEntry {
        name: "@handle",
        category: "Palette Prefixes",
        summary: "Post a message to a workspace, terminal, or group",
        usage: &["@<handle> <message>", "@<handle1> @<handle2> <message>"],
        flags: &[],
        completion_flags: &[],
        examples: &["@rivet run the test suite", "@rivet/ab12 check the diff"],
        notes: "Type @ to autocomplete workspace, terminal, and group handles.",
        availability: Availability::Available,
        slash: false,
        script_runnable: false,
    },
    HelpEntry {
        name: "@group",
        category: "Palette Prefixes",
        summary: "Open a group's home or broadcast to all its workspaces",
        usage: &[
            "@group home [o]",
            "@group home <message>",
            "@group all <message>",
            "@<group-handle> home [o|<message>]",
            "@<group-handle> all <message>",
        ],
        flags: &[],
        completion_flags: &[],
        examples: &["@group home", "@group home sync branches", "@group all run cargo test"],
        notes: "@group targets the active tab's group; @<group-handle> works from any workspace. Opening a missing group home creates it automatically.",
        availability: Availability::Available,
        slash: false,
        script_runnable: false,
    },
    HelpEntry {
        name: "@app",
        category: "Palette Prefixes",
        summary: "Ask an agent to drive Rivet",
        usage: &["@app <request>", "@app @<handle> <request>"],
        flags: &[],
        completion_flags: &[],
        examples: &["@app create worktrees for auth-api and auth-ui"],
        notes: "Uses your configured Agent harness (Settings -> Agent harness) with Rivet's MCP tools.",
        availability: Availability::Available,
        slash: false,
        script_runnable: false,
    },
    HelpEntry {
        name: "#script",
        category: "Palette Prefixes",
        summary: "Run an inline multi-step hub script",
        usage: &["#ask [{t1}] \"<question>\" [as $var[:type]]", "#run [{t1}] <command>"],
        flags: &[],
        completion_flags: &[],
        examples: &["#run fetch\n#run status"],
        notes: "Supported nodes: #ask, #send, #read, #create, #for-each, #if, #else, #alert, #set, #run. Type # at line start to autocomplete.",
        availability: Availability::Available,
        slash: false,
        script_runnable: false,
    },
    HelpEntry {
        name: ":keyword",
        category: "Palette Prefixes",
        summary: "Run a saved script command by keyword",
        usage: &[":<keyword> [@targets…] [input]"],
        flags: &[],
        completion_flags: &[],
        examples: &[":review @rivet"],
        notes: "Saved script commands come from commands.json in Rivet's data directory. Typing a bare line with no prefix sends it to a new terminal (append *N to launch N terminals).",
        availability: Availability::Available,
        slash: false,
        script_runnable: false,
    },
    // ── Finder-only navigation commands ──
    HelpEntry {
        name: "cd",
        category: "Workspace & Views",
        summary: "Change directory (runs inside /finder)",
        usage: &["cd <path>", "cd", "cd <path> --absolute"],
        flags: &[("--absolute", "Treat path as absolute instead of relative")],
        completion_flags: &[],
        examples: &["/finder", "cd src"],
        notes: "Navigation commands run inside /finder. Open the finder with /finder first.",
        availability: Availability::FinderOnly,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "..",
        category: "Workspace & Views",
        summary: "Go to parent directory (runs inside /finder)",
        usage: &[".."],
        flags: &[],
        completion_flags: &[],
        examples: &["/finder", ".."],
        notes: "Navigation commands run inside /finder. Open the finder with /finder first.",
        availability: Availability::FinderOnly,
        slash: true,
        script_runnable: true,
    },
    HelpEntry {
        name: "mkdir",
        category: "Workspace & Views",
        summary: "Create directory (runs inside /finder)",
        usage: &["mkdir <name>"],
        flags: &[],
        completion_flags: &[],
        examples: &["/finder", "mkdir scratch"],
        notes: "Navigation commands run inside /finder. Open the finder with /finder first.",
        availability: Availability::FinderOnly,
        slash: true,
        script_runnable: true,
    },
    // ── Legacy / unported entries kept for menu descriptions & clear `/help <name>` answers ──
    HelpEntry {
        name: "repo",
        category: "Workspace & Views",
        summary: "Repo config: files symlinked into new worktrees, post-create commands",
        usage: &[],
        flags: &[],
        completion_flags: &[],
        examples: &[],
        notes: "Not available as a command in Rivet.",
        availability: Availability::Unavailable,
        slash: true,
        script_runnable: false,
    },
    HelpEntry {
        name: "ports",
        category: "Workspace & Views",
        summary: "View and kill ports",
        usage: &[],
        flags: &[],
        completion_flags: &[],
        examples: &[],
        notes: "Not available as a command in Rivet — click port pills directly in the workspace sidebar to kill them.",
        availability: Availability::Unavailable,
        slash: true,
        script_runnable: false,
    },
    HelpEntry {
        name: "todo",
        category: "Workspace & Views",
        summary: "Manage todo items",
        usage: &[],
        flags: &[],
        completion_flags: &[],
        examples: &[],
        notes: "Not available in Rivet.",
        availability: Availability::Unavailable,
        slash: true,
        script_runnable: false,
    },
    HelpEntry {
        name: "edit",
        category: "Workspace & Views",
        summary: "Open file in editor",
        usage: &[],
        flags: &[],
        completion_flags: &[],
        examples: &[],
        notes: "Not available in Rivet — use /open <path>[:line[:column]] to open files in Helix.",
        availability: Availability::Unavailable,
        slash: true,
        script_runnable: false,
    },
    HelpEntry {
        name: "snippets",
        category: "Workspace & Views",
        summary: "Manage snippets",
        usage: &[],
        flags: &[],
        completion_flags: &[],
        examples: &[],
        notes: "Not available in Rivet.",
        availability: Availability::Unavailable,
        slash: true,
        script_runnable: false,
    },
    HelpEntry {
        name: "app",
        category: "Workspace & Views",
        summary: "Ask a new agent to drive Rivet: @app [@handle] <request>",
        usage: &["@app [@handle] <request>"],
        flags: &[],
        completion_flags: &[],
        examples: &["@app list open PRs"],
        notes: "Use @app <request> instead of /app in Rivet.",
        availability: Availability::Unavailable,
        slash: true,
        script_runnable: false,
    },
    HelpEntry {
        name: "board",
        category: "Workspace & Views",
        summary: "Open a shared notes board",
        usage: &[],
        flags: &[],
        completion_flags: &[],
        examples: &[],
        notes: "Not available in Rivet.",
        availability: Availability::Unavailable,
        slash: true,
        script_runnable: false,
    },
];

/// A command's 1-line description (for the `/` menu and completions).
pub fn description(name: &str) -> &'static str {
    let canonical = super::canonical(name);
    ENTRIES.iter().find(|e| e.name == canonical).map_or("", |e| e.summary)
}

/// Entries usable after `#run` in scripts.
pub fn script_entries() -> impl Iterator<Item = &'static HelpEntry> {
    ENTRIES.iter().filter(|e| e.script_runnable)
}

/// What `/help` or `/help <args…>` resolves to.
#[derive(Debug, Clone, PartialEq)]
pub enum HelpQuery {
    Overview(HelpOverview),
    Detail(HelpDetail),
    NotFound { query: String, suggestions: Vec<String> },
}

fn entry_display_name(e: &HelpEntry) -> String {
    if e.slash { format!("/{}", e.name) } else { e.name.to_owned() }
}

fn entry_to_detail(e: &HelpEntry) -> HelpDetail {
    let status = match e.availability {
        Availability::Available => None,
        Availability::FinderOnly => Some("finder only".into()),
        Availability::Unavailable => Some("not in Rivet".into()),
    };
    HelpDetail {
        name: entry_display_name(e),
        category: e.category.to_owned(),
        summary: e.summary.to_owned(),
        status,
        usage: e.usage.iter().map(|s| (*s).to_owned()).collect(),
        flags: e.flags.iter().map(|(f, d)| HelpFlag { flag: (*f).to_owned(), description: (*d).to_owned() }).collect(),
        examples: e.examples.iter().map(|s| (*s).to_owned()).collect(),
        notes: (!e.notes.is_empty()).then(|| e.notes.to_owned()),
    }
}

fn custom_to_detail(key: &str, shell_cmd: &str) -> HelpDetail {
    let slash_name = if key.starts_with('/') { key.to_owned() } else { format!("/{key}") };
    HelpDetail {
        name: slash_name.clone(),
        category: "Custom Commands".into(),
        summary: format!("Runs shell command: {shell_cmd}"),
        status: Some("custom".into()),
        usage: vec![format!("{slash_name} [args…]")],
        flags: Vec::new(),
        examples: vec![slash_name],
        notes: Some("Defined under `commands` in settings.json.".into()),
    }
}

fn build_overview(custom: &BTreeMap<String, String>, filter: Option<&str>) -> HelpOverview {
    let filter_lower = filter.map(str::to_lowercase);
    let mut groups = Vec::new();
    for &cat in CATEGORIES {
        if let Some(f) = &filter_lower {
            if !cat.to_lowercase().contains(f.as_str()) {
                continue;
            }
        }
        let items: Vec<HelpItem> = ENTRIES
            .iter()
            .filter(|e| e.category == cat && e.availability == Availability::Available)
            .map(|e| HelpItem {
                name: entry_display_name(e),
                summary: e.summary.to_owned(),
                detail: entry_to_detail(e),
            })
            .collect();
        if !items.is_empty() {
            groups.push(HelpGroup { title: cat.to_owned(), items });
        }
    }
    if !custom.is_empty() && filter_lower.as_deref().is_none_or(|f| "custom commands".contains(f)) {
        let items = custom
            .iter()
            .map(|(k, v)| {
                let detail = custom_to_detail(k, v);
                HelpItem { name: detail.name.clone(), summary: v.clone(), detail }
            })
            .collect();
        groups.push(HelpGroup { title: "Custom Commands".into(), items });
    }
    HelpOverview {
        title: match filter {
            Some(f) => format!("Help · {f}"),
            None => "Commands".into(),
        },
        groups,
        footer: "Click a command for usage & flags, or run /help <command>. Plain text runs in a new terminal (*N for N terminals).".into(),
    }
}

/// Resolves `/help` (empty `args`) or `/help <command|category>`.
pub fn resolve(args: &[String], custom: &BTreeMap<String, String>) -> HelpQuery {
    let raw = args.join(" ").trim().to_owned();
    if raw.is_empty() {
        return HelpQuery::Overview(build_overview(custom, None));
    }

    let lower = raw.to_lowercase();
    let stripped = lower.strip_prefix('/').unwrap_or(&lower);

    // 1. Exact command match (handles `commit`, `/commit`, `commit pop`, `@group`, `#script`, `:keyword`, etc.).
    let canonical = super::canonical(stripped);
    if let Some(entry) = ENTRIES.iter().find(|e| {
        let name = e.name.to_lowercase();
        name == lower || name == stripped || name == canonical
    }) {
        return HelpQuery::Detail(entry_to_detail(entry));
    }

    // 2. Exact custom command match (`/b` or `b`).
    if let Some((k, v)) = custom.iter().find(|(k, _)| {
        let kl = k.to_lowercase();
        kl == lower || kl.trim_start_matches('/') == stripped
    }) {
        return HelpQuery::Detail(custom_to_detail(k, v));
    }

    // 3. Common prefix aliases (`@` -> `@handle`, `#` -> `#script`, `:` -> `:keyword`).
    let alias = match stripped {
        "@" | "handle" | "handles" => Some("@handle"),
        "group" | "groups" => Some("@group"),
        "#" | "script" | "scripts" => Some("#script"),
        ":" | "keyword" | "keywords" => Some(":keyword"),
        _ => None,
    };
    if let Some(target) = alias
        && let Some(entry) = ENTRIES.iter().find(|e| e.name == target)
    {
        return HelpQuery::Detail(entry_to_detail(entry));
    }

    // 4. Category filter (e.g. `/help git`, `/help stash`, `/help workspace`, `/help custom`).
    let overview = build_overview(custom, Some(stripped));
    if !overview.groups.is_empty() {
        return HelpQuery::Overview(overview);
    }

    // 5. Fuzzy / substring suggestions across available commands + custom commands.
    let mut suggestions: Vec<String> = ENTRIES
        .iter()
        .filter(|e| e.availability == Availability::Available)
        .filter(|e| e.name.to_lowercase().contains(stripped) || e.summary.to_lowercase().contains(stripped))
        .map(entry_display_name)
        .collect();
    for k in custom.keys() {
        if k.to_lowercase().contains(stripped) {
            suggestions.push(if k.starts_with('/') { k.clone() } else { format!("/{k}") });
        }
    }
    suggestions.truncate(6);
    HelpQuery::NotFound { query: raw, suggestions }
}

/// Plain-text rendering of a `HelpOverview` (for text readers, MCP, and logs).
pub fn render_overview_text(o: &HelpOverview) -> String {
    let mut lines = Vec::new();
    for g in &o.groups {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        lines.push(format!("{}:", g.title));
        for item in &g.items {
            lines.push(format!("  {} — {}", item.name, item.summary));
        }
    }
    if !o.footer.is_empty() {
        lines.push(String::new());
        lines.push(o.footer.clone());
    }
    lines.join("\n")
}

/// Plain-text rendering of a `HelpDetail` (for text readers, MCP, and logs).
pub fn render_detail_text(d: &HelpDetail) -> String {
    let mut lines = Vec::new();
    let header = match &d.status {
        Some(s) => format!("{} ({s}) — {}", d.name, d.summary),
        None => format!("{} — {}", d.name, d.summary),
    };
    lines.push(header);
    if !d.usage.is_empty() {
        lines.push(format!("Usage: {}", d.usage.join(" | ")));
    }
    if !d.flags.is_empty() {
        lines.push("Flags:".into());
        for f in &d.flags {
            lines.push(format!("  {}  {}", f.flag, f.description));
        }
    }
    if !d.examples.is_empty() {
        lines.push(format!("Examples: {}", d.examples.join(" · ")));
    }
    if let Some(notes) = &d.notes {
        lines.push(notes.clone());
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom() -> BTreeMap<String, String> {
        BTreeMap::from([("/code".into(), "code .".into()), ("/b".into(), "cargo build".into())])
    }

    #[test]
    fn empty_help_returns_categorized_overview_including_custom_and_excluding_unavailable() {
        let HelpQuery::Overview(o) = resolve(&[], &custom()) else {
            panic!("expected overview");
        };
        let titles: Vec<&str> = o.groups.iter().map(|g| g.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "Workspace & Views",
                "Shell & Palette",
                "Palette Prefixes",
                "Git · Branches & Worktrees",
                "Git · Commits & Remotes",
                "Git · Stash",
                "Custom Commands",
            ]
        );
        let all_names: Vec<&str> = o.groups.iter().flat_map(|g| g.items.iter().map(|i| i.name.as_str())).collect();
        assert!(all_names.contains(&"/commit"));
        assert!(all_names.contains(&"/finder"));
        assert!(all_names.contains(&"/code"));
        assert!(all_names.contains(&"@group"));
        assert!(!all_names.contains(&"/cd"));
        assert!(!all_names.contains(&"/repo"));
    }

    #[test]
    fn help_command_matches_with_or_without_slash_multiword_custom_and_prefixes() {
        let c = custom();
        match resolve(&["commit".into()], &c) {
            HelpQuery::Detail(d) => {
                assert_eq!(d.name, "/commit");
                assert!(!d.usage.is_empty());
                assert!(!d.flags.is_empty());
            }
            other => panic!("expected detail, got {other:?}"),
        }
        match resolve(&["/new".into()], &c) {
            HelpQuery::Detail(d) => assert_eq!(d.name, "/new"),
            other => panic!("expected detail, got {other:?}"),
        }
        match resolve(&["commit".into(), "pop".into()], &c) {
            HelpQuery::Detail(d) => assert_eq!(d.name, "/commit pop"),
            other => panic!("expected detail, got {other:?}"),
        }
        match resolve(&["b".into()], &c) {
            HelpQuery::Detail(d) => {
                assert_eq!(d.name, "/b");
                assert_eq!(d.status.as_deref(), Some("custom"));
            }
            other => panic!("expected custom detail, got {other:?}"),
        }
        match resolve(&["@group".into()], &c) {
            HelpQuery::Detail(d) => assert_eq!(d.name, "@group"),
            other => panic!("expected @group detail, got {other:?}"),
        }
        match resolve(&["cd".into()], &c) {
            HelpQuery::Detail(d) => assert_eq!(d.status.as_deref(), Some("finder only")),
            other => panic!("expected finder-only detail, got {other:?}"),
        }
        match resolve(&["r".into()], &c) {
            HelpQuery::Detail(d) => assert_eq!(d.name, "/rivet"),
            other => panic!("expected rivet detail for /r shortcut, got {other:?}"),
        }
        match resolve(&["/r".into()], &c) {
            HelpQuery::Detail(d) => assert_eq!(d.name, "/rivet"),
            other => panic!("expected rivet detail for /r shortcut, got {other:?}"),
        }
        assert_eq!(description("r"), description("rivet"));
    }

    #[test]
    fn help_category_filters_overview_and_unknown_suggests_matches() {
        let c = custom();
        match resolve(&["stash".into()], &c) {
            // Exact command `stash` wins over category name `Git · Stash`.
            HelpQuery::Detail(d) => assert_eq!(d.name, "/stash"),
            other => panic!("expected stash detail, got {other:?}"),
        }
        match resolve(&["branches".into()], &c) {
            HelpQuery::Overview(o) => {
                assert_eq!(o.groups.len(), 1);
                assert_eq!(o.groups[0].title, "Git · Branches & Worktrees");
            }
            other => panic!("expected filtered overview, got {other:?}"),
        }
        match resolve(&["worktree".into()], &c) {
            HelpQuery::Overview(o) => assert_eq!(o.groups[0].title, "Git · Branches & Worktrees"),
            other => panic!("expected filtered overview, got {other:?}"),
        }
        match resolve(&["zzznope".into()], &c) {
            HelpQuery::NotFound { query, suggestions } => {
                assert_eq!(query, "zzznope");
                assert!(suggestions.is_empty());
            }
            other => panic!("expected not found, got {other:?}"),
        }
    }

    #[test]
    fn every_registry_command_has_a_help_entry() {
        for cmd in crate::commands::REGISTRY {
            assert!(
                ENTRIES.iter().any(|e| e.name == cmd.name),
                "missing help entry for registry command `{}`",
                cmd.name
            );
        }
    }
}
