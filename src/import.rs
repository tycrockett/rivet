//! A one-time import from the Electron Bolt app, the only code in Rivet
//! that names it. Rivet keeps all its data in its own folder
//! ([`settings::data_dir`]); the first run copies what Bolt left in its own
//! folder into Rivet's layout, never overwriting a file Rivet already has
//! and never touching Bolt's copy, then writes a marker so it does not run
//! again.

use std::path::Path;

use crate::settings;

/// Written in the data directory once the import ran.
const MARKER: &str = "bolt-import.done";

/// How group prompts opened before Rivet named itself in them: Rivet's old
/// member mark and home lead, and the Electron Bolt's home lead. A worktree
/// may still hold one, so `group_memory` rewrites and deletes those as its
/// own.
pub(crate) const OLD_MEMBER_MARK: &str = "<!-- Bolt group member prompt: rewritten by Bolt, deleted when this tab leaves the group -->";
pub(crate) const OLD_SESSION_LEADS: [&str; 2] =
    ["You are a group session for the Bolt workspace group", "You are the group session for the Bolt workspace group"];

/// Runs before the settings are loaded: moves this app's old data
/// directory into place, renames its old script commands file and palette
/// keybinding, and does the one-time import from the Electron Bolt's data
/// directory.
pub fn import_legacy_data() {
    adopt_legacy_data_dir();
    let dst = settings::data_dir();
    rename_old_commands_file(&dst);
    if let Some(base) = dirs::data_dir() {
        import_from(&base.join("Bolt"), &dst);
    }
    rename_palette_binding(&dst.join("keybindings.json"));
}

/// The palette's command id used to be `bolt.palette`: a keybindings file
/// still naming it would leave ⌘; unbound, so it is renamed in place.
fn rename_palette_binding(path: &Path) {
    let Ok(text) = std::fs::read_to_string(path) else { return };
    if text.contains("\"bolt.palette\"")
        && let Err(e) = std::fs::write(path, text.replace("\"bolt.palette\"", "\"rivet.palette\""))
    {
        eprintln!("rivet: could not rename the palette binding in {}: {e}", path.display());
    }
}

/// Moves the data directory of this app's old name (`Bolt Native`) to
/// `Rivet` the first time Rivet runs without `$RIVET_DATA_DIR`, so its
/// settings, hub thread and saved terminals carry over. The old daemon's
/// link (`bolt-ptyd`) is dropped; a live daemon keeps its open file.
fn adopt_legacy_data_dir() {
    if std::env::var_os("RIVET_DATA_DIR").is_some() {
        return;
    }
    let Some(base) = dirs::data_dir() else { return };
    let (old, new) = (base.join("Bolt Native"), base.join("Rivet"));
    if new.exists() || !old.is_dir() {
        return;
    }
    match std::fs::rename(&old, &new) {
        Ok(()) => {
            let _ = std::fs::remove_file(new.join("bolt-ptyd"));
        }
        Err(e) => eprintln!("rivet: could not move {} to {}: {e}", old.display(), new.display()),
    }
}

/// The script commands file used to be `bolt-commands.json`: renamed once
/// when `commands.json` does not exist yet.
fn rename_old_commands_file(dir: &Path) {
    let (old, new) = (dir.join("bolt-commands.json"), dir.join("commands.json"));
    if old.is_file()
        && !new.exists()
        && let Err(e) = std::fs::rename(&old, &new)
    {
        eprintln!("rivet: could not rename {} to {}: {e}", old.display(), new.display());
    }
}

/// Copies Bolt's data from `src` (its data directory) into Rivet's layout
/// in `dst`, unless `dst` has the marker. A source file that is missing is
/// skipped; an I/O error is reported, the rest still copies, and the marker
/// is left unwritten so the next launch tries again (never over what this
/// one copied).
fn import_from(src: &Path, dst: &Path) {
    if dst.join(MARKER).exists() {
        return;
    }
    let mut ok = true;
    for (from, to) in [
        ("settings.json", "settings.json"),
        ("bolt-commands.json", "commands.json"),
        ("theme.json", "theme.json"),
        ("left-pane-width.json", "left-pane-width.json"),
        ("workspace-collapse.json", "workspace-collapse.json"),
        ("repo-config.json", "repo-config.json"),
        ("keybindings.json", "keybindings.json"),
    ] {
        ok &= copy_file(&src.join(from), &dst.join(to));
    }
    ok &= copy_files(&src.join("bolt-notes"), &dst.join("notes"), Some("md"));
    ok &= copy_files(&src.join("notes"), &dst.join("directory-notes"), Some("md"));
    if let Ok(groups) = std::fs::read_dir(src.join("group-sessions")) {
        for group in groups.filter_map(Result::ok) {
            let name = group.file_name();
            if name.to_string_lossy().starts_with("group-") {
                for kind in ["memories", "notes"] {
                    ok &= copy_files(&group.path().join(kind), &dst.join("groups").join(&name).join(kind), None);
                }
            }
        }
    }
    if !ok {
        return;
    }
    let marked = std::fs::create_dir_all(dst).and_then(|()| std::fs::write(dst.join(MARKER), ""));
    if let Err(e) = marked {
        eprintln!("rivet: could not write {}: {e}", dst.join(MARKER).display());
    }
}

/// Copies the file `from` to `to` unless `to` exists or `from` is not a
/// file; false only when the copy failed.
fn copy_file(from: &Path, to: &Path) -> bool {
    if !from.is_file() || to.exists() {
        return true;
    }
    let copied = match to.parent() {
        Some(dir) => std::fs::create_dir_all(dir),
        None => Ok(()),
    }
    .and_then(|()| std::fs::copy(from, to));
    if let Err(e) = &copied {
        eprintln!("rivet: could not copy {} to {}: {e}", from.display(), to.display());
    }
    copied.is_ok()
}

/// Copies the files of `from` (those with extension `ext`, when given) into
/// `to`; false when any copy failed.
fn copy_files(from: &Path, to: &Path, ext: Option<&str>) -> bool {
    let Ok(entries) = std::fs::read_dir(from) else { return true };
    let mut ok = true;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if ext.is_none_or(|e| path.extension().is_some_and(|x| x == e)) {
            ok &= copy_file(&path, &to.join(entry.file_name()));
        }
    }
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap()
    }

    #[test]
    fn the_import_copies_into_rivets_layout_once_and_never_overwrites() {
        let root = std::env::temp_dir().join(format!("rivet-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let (src, dst) = (root.join("src"), root.join("dst"));
        write(&src.join("settings.json"), "from the source");
        write(&src.join("bolt-commands.json"), "commands");
        write(&src.join("keybindings.json"), r#"[{"key":"cmd+;","command":"bolt.palette"}]"#);
        write(&src.join("theme.json"), "theme");
        write(&src.join("left-pane-width.json"), "width");
        write(&src.join("workspace-collapse.json"), "collapse");
        write(&src.join("repo-config.json"), "repos");
        write(&src.join("bolt-notes/a.md"), "note");
        write(&src.join("bolt-notes/skip.txt"), "not a note");
        write(&src.join("notes/_w_x.md"), "directory note");
        write(&src.join("group-sessions/group-1/memories/m.md"), "memory");
        write(&src.join("group-sessions/group-1/notes/n.md"), "group note");
        write(&src.join("group-sessions/-w-home/memories/old.md"), "legacy layout");
        write(&dst.join("settings.json"), "already here");

        import_from(&src, &dst);
        rename_palette_binding(&dst.join("keybindings.json"));
        assert_eq!(read(&dst.join("settings.json")), "already here");
        assert_eq!(read(&dst.join("commands.json")), "commands");
        assert_eq!(read(&dst.join("keybindings.json")), r#"[{"key":"cmd+;","command":"rivet.palette"}]"#);
        assert_eq!(read(&dst.join("theme.json")), "theme");
        assert_eq!(read(&dst.join("left-pane-width.json")), "width");
        assert_eq!(read(&dst.join("workspace-collapse.json")), "collapse");
        assert_eq!(read(&dst.join("repo-config.json")), "repos");
        assert_eq!(read(&dst.join("notes/a.md")), "note");
        assert!(!dst.join("notes/skip.txt").exists());
        assert_eq!(read(&dst.join("directory-notes/_w_x.md")), "directory note");
        assert_eq!(read(&dst.join("groups/group-1/memories/m.md")), "memory");
        assert_eq!(read(&dst.join("groups/group-1/notes/n.md")), "group note");
        assert!(!dst.join("groups/-w-home").exists());
        assert!(dst.join(MARKER).exists());
        assert!(src.join("settings.json").exists(), "the source is copied, not moved");

        // Once the marker exists nothing is copied, even what is new or deleted.
        write(&src.join("bolt-notes/b.md"), "later note");
        std::fs::remove_file(dst.join("commands.json")).unwrap();
        import_from(&src, &dst);
        assert!(!dst.join("notes/b.md").exists());
        assert!(!dst.join("commands.json").exists());
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_old_commands_file_is_renamed_unless_the_new_one_exists() {
        let dir = std::env::temp_dir().join(format!("rivet-import-cmds-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        write(&dir.join("bolt-commands.json"), "old");
        rename_old_commands_file(&dir);
        assert_eq!(read(&dir.join("commands.json")), "old");
        assert!(!dir.join("bolt-commands.json").exists());
        write(&dir.join("bolt-commands.json"), "newer");
        rename_old_commands_file(&dir);
        assert_eq!(read(&dir.join("commands.json")), "old");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
