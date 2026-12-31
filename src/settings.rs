//! Rivet's `settings.json`: the workspace tabs, the current directory,
//! bookmarks and `/custom` commands. Fields this app does not know are
//! kept as they were.

use std::{
    collections::BTreeMap,
    fs, io,
    path::{Path, PathBuf},
};

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// A workspace tab.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Tab {
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub hidden: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub home: bool,
    /// Opt-in flag allowing remote Rivet instances (over SSH) to view live ACP
    /// sessions and spawn new ACP sessions in this workspace tab.
    #[serde(default, rename = "acceptRemote", skip_serializing_if = "is_false")]
    pub accept_remote: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A saved folder tab on a remote OpenSSH machine (managed via `/tab` and `/finder`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteTab {
    pub name: String,
    pub path: String,
    #[serde(default, skip_serializing_if = "is_false")]
    pub pinned: bool,
}

impl RemoteTab {
    pub fn new(name: impl Into<String>, path: impl Into<String>) -> Self {
        Self { name: name.into(), path: path.into(), pinned: false }
    }
}

/// A remote machine reachable over plain OpenSSH, saved in `settings.json` under `remotes`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteMachine {
    /// SSH host alias (from `~/.ssh/config`) or `user@host`.
    pub host: String,
    /// Optional friendly display name shown in the Remote sidebar tab.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Named folder tabs saved on this remote machine (managed via `/tab` and `/finder`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tabs: Vec<RemoteTab>,
    /// Legacy bare-path list kept for backwards compatibility; folded into [`Self::all_tabs`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub paths: Vec<String>,
    /// Per-machine `/bm` bookmarks (`name -> remote path`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub bookmarks: BTreeMap<String, String>,
    /// Optional override for the agent command to launch over SSH (e.g. `"claude"` or `"omp acp"`).
    #[serde(default, rename = "agentCommand", skip_serializing_if = "Option::is_none")]
    pub agent_command: Option<String>,
    /// Legacy field kept for backwards-compatible deserialization of older configs.
    #[serde(default, rename = "remoteBin", skip_serializing_if = "Option::is_none")]
    pub remote_bin: Option<String>,
}

impl RemoteMachine {
    pub fn display_name(&self) -> &str {
        self.label.as_deref().map(str::trim).filter(|s| !s.is_empty()).unwrap_or(&self.host)
    }

    /// Returns all saved tabs for this machine (migrating any legacy `paths` on read),
    /// deduplicated by normalized path with pinned tabs first.
    pub fn all_tabs(&self) -> Vec<RemoteTab> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for t in self.tabs.iter().filter(|t| t.pinned).chain(self.tabs.iter().filter(|t| !t.pinned)) {
            let norm = normalize_tab_path(&t.path).to_owned();
            if !norm.is_empty() && seen.insert(norm.clone()) {
                out.push(RemoteTab { name: t.name.clone(), path: norm, pinned: t.pinned });
            }
        }
        for p in &self.paths {
            let norm = normalize_tab_path(p).to_owned();
            if !norm.is_empty() && seen.insert(norm.clone()) {
                let name = if norm == "~" { "Home".to_owned() } else { tab_name_for(&norm) };
                out.push(RemoteTab::new(name, norm));
            }
        }
        out
    }

    /// Normalizes legacy `paths` into `tabs` before mutating.
    fn materialize_legacy_paths(&mut self) {
        if self.paths.is_empty() {
            return;
        }
        let legacy = std::mem::take(&mut self.paths);
        for p in legacy {
            let norm = normalize_tab_path(&p).to_owned();
            if !norm.is_empty() && !self.tabs.iter().any(|t| normalize_tab_path(&t.path) == norm) {
                let name = if norm == "~" { "Home".to_owned() } else { tab_name_for(&norm) };
                self.tabs.push(RemoteTab::new(name, norm));
            }
        }
    }

    pub fn has_tab(&self, path: &str) -> bool {
        let norm = normalize_tab_path(path);
        self.tabs.iter().any(|t| normalize_tab_path(&t.path) == norm)
            || self.paths.iter().any(|p| normalize_tab_path(p) == norm)
    }

    /// Adds a tab for `path` (or renames an existing one when `name` is given).
    /// Returns `(tab, already_existed)`.
    pub fn upsert_tab(&mut self, path: &str, name: Option<String>) -> (RemoteTab, bool) {
        self.materialize_legacy_paths();
        let norm = normalize_tab_path(path).to_owned();
        if let Some(existing) = self.tabs.iter_mut().find(|t| normalize_tab_path(&t.path) == norm) {
            if let Some(new_name) = name.filter(|s| !s.trim().is_empty()) {
                existing.name = new_name;
            }
            return (existing.clone(), true);
        }
        let label = name
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| if norm == "~" { "Home".to_owned() } else { tab_name_for(&norm) });
        let tab = RemoteTab::new(label, norm);
        self.tabs.push(tab.clone());
        (tab, false)
    }

    pub fn remove_tab(&mut self, path: &str) -> bool {
        self.materialize_legacy_paths();
        let norm = normalize_tab_path(path);
        let before = self.tabs.len();
        self.tabs.retain(|t| normalize_tab_path(&t.path) != norm);
        self.tabs.len() != before
    }

    pub fn set_tab_pinned(&mut self, path: &str, pinned: bool) -> bool {
        self.materialize_legacy_paths();
        let norm = normalize_tab_path(path);
        if let Some(t) = self.tabs.iter_mut().find(|t| normalize_tab_path(&t.path) == norm) {
            t.pinned = pinned;
            return true;
        }
        false
    }
}

fn is_false(b: &bool) -> bool {
    !*b
}

impl Tab {
    pub fn new(name: impl Into<String>, path: impl Into<String>) -> Self {
        Tab {
            name: name.into(),
            path: path.into(),
            color: None,
            hidden: false,
            group: None,
            home: false,
            accept_remote: false,
            extra: Map::new(),
        }
    }
}

/// Legacy settings store tabs as bare path strings (`normalizeTab`).
#[derive(Deserialize)]
#[serde(untagged)]
enum TabOrPath {
    Tab(Tab),
    Path(String),
}

fn tabs<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Vec<Tab>, D::Error> {
    let raw: Option<Vec<TabOrPath>> = Option::deserialize(d)?;
    Ok(raw
        .unwrap_or_default()
        .into_iter()
        .map(|t| match t {
            TabOrPath::Tab(tab) => tab,
            TabOrPath::Path(path) => {
                Tab::new(path.rsplit('/').next().unwrap_or(&path).to_owned(), path)
            }
        })
        .collect())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Settings {
    #[serde(default)]
    pub directory: String,
    #[serde(default)]
    pub home: String,
    #[serde(default, deserialize_with = "tabs")]
    pub tabs: Vec<Tab>,
    #[serde(default, deserialize_with = "tabs")]
    pub pinned: Vec<Tab>,
    #[serde(default)]
    pub groups: Vec<String>,
    /// Each group's id, by its name: what names the group's memory folder,
    /// so a rename keeps it (`assign_group_ids`).
    #[serde(default, rename = "groupIds", skip_serializing_if = "BTreeMap::is_empty")]
    pub group_ids: BTreeMap<String, String>,
    #[serde(default)]
    pub bookmarks: BTreeMap<String, String>,
    #[serde(default)]
    pub commands: BTreeMap<String, String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Settings {
    /// Gives every group an id and drops the ids of groups that are gone,
    /// returning whether any changed. Runs on load and on every settings
    /// write, so a group made anywhere has one; a rename carries its id
    /// over itself.
    pub fn assign_group_ids(&mut self) -> bool {
        let before = self.group_ids.len();
        self.group_ids.retain(|name, _| self.groups.contains(name));
        let mut changed = self.group_ids.len() != before;
        for g in &self.groups {
            if !self.group_ids.contains_key(g) {
                self.group_ids.insert(g.clone(), new_group_id());
                changed = true;
            }
        }
        changed
    }

    /// Renames group `old` to `new`, its tabs and its id with it, so its
    /// memory folder stays its own.
    pub fn rename_group(&mut self, old: &str, new: &str) {
        for g in &mut self.groups {
            if g == old {
                new.clone_into(g);
            }
        }
        for t in self.tabs.iter_mut().chain(&mut self.pinned) {
            if t.group.as_deref() == Some(old) {
                t.group = Some(new.to_owned());
            }
        }
        if let Some(id) = self.group_ids.remove(old) {
            self.group_ids.insert(new.to_owned(), id);
        }
    }

    /// Removes group `name`: its tabs stay, ungrouped, and its home leaves
    /// the strip (its worktree stays on disk).
    pub fn remove_group(&mut self, name: &str) {
        self.groups.retain(|g| g != name);
        self.tabs.retain(|t| !(t.home && t.group.as_deref() == Some(name)));
        for t in self.tabs.iter_mut().chain(&mut self.pinned) {
            if t.group.as_deref() == Some(name) {
                t.group = None;
            }
        }
        self.group_ids.remove(name);
    }

    /// Removes group `name` and drops any tabs in `drop_paths` belonging to it
    /// (e.g. its worktrees); remaining tabs stay, ungrouped, and its home
    /// leaves the strip.
    pub fn remove_group_dropping(&mut self, name: &str, drop_paths: &[String]) {
        self.tabs.retain(|t| !(t.group.as_deref() == Some(name) && drop_paths.contains(&t.path)));
        self.pinned.retain(|t| !(t.group.as_deref() == Some(name) && drop_paths.contains(&t.path)));
        self.remove_group(name);
    }

    /// Configured remote machines saved under `settings.extra["remotes"]`.
    pub fn remotes(&self) -> Vec<RemoteMachine> {
        self.extra
            .get("remotes")
            .and_then(|v| serde_json::from_value::<Vec<RemoteMachine>>(v.clone()).ok())
            .unwrap_or_default()
    }

    /// Persists the list of configured remote machines in `settings.extra["remotes"]`.
    pub fn set_remotes(&mut self, remotes: Vec<RemoteMachine>) {
        if remotes.is_empty() {
            self.extra.remove("remotes");
        } else if let Ok(v) = serde_json::to_value(&remotes) {
            self.extra.insert("remotes".into(), v);
        }
    }

    /// Returns all non-hidden workspace tabs (`pinned` first, then `tabs`) that
    /// explicitly opt in to remote access via `acceptRemote: true`, along with
    /// whether each tab is pinned.
    pub fn remote_eligible_tabs(&self) -> Vec<(&Tab, bool)> {
        let mut out = Vec::new();
        let mut seen = std::collections::HashSet::new();
        for (tab, pinned) in self
            .pinned
            .iter()
            .map(|t| (t, true))
            .chain(self.tabs.iter().map(|t| (t, false)))
        {
            if tab.hidden || !tab.accept_remote {
                continue;
            }
            let norm = normalize_tab_path(&tab.path);
            if seen.insert(norm.to_owned()) {
                out.push((tab, pinned));
            }
        }
        out
    }

    /// Returns true if `cwd` matches a workspace tab with `acceptRemote: true`.
    pub fn accepts_remote(&self, cwd: &str) -> bool {
        let target = normalize_tab_path(cwd);
        self.pinned
            .iter()
            .chain(&self.tabs)
            .any(|t| !t.hidden && t.accept_remote && normalize_tab_path(&t.path) == target)
    }

    /// Toggles `acceptRemote` on the tab matching `path` (in `pinned` or `tabs`).
    /// Returns the updated value if a matching tab was found.
    #[allow(dead_code)]
    pub fn set_tab_accept_remote(&mut self, path: &str, accept: bool) -> Option<bool> {
        let target = normalize_tab_path(path);
        let mut found = false;
        for t in self.pinned.iter_mut().chain(&mut self.tabs) {
            if normalize_tab_path(&t.path) == target {
                t.accept_remote = accept;
                found = true;
            }
        }
        found.then_some(accept)
    }
}

/// Trims trailing `/` (except for `"/"` itself) so tab paths compare cleanly.
pub fn normalize_tab_path(path: &str) -> &str {
    let trimmed = path.trim();
    if trimmed == "/" {
        "/"
    } else {
        trimmed.trim_end_matches('/')
    }
}

/// Unique on this machine: the time in nanoseconds, then a counter for ids
/// made in the same nanosecond.
fn new_group_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    format!("{nanos:x}-{:x}", COUNT.fetch_add(1, Ordering::Relaxed))
}

/// The tab name a directory gets: its leaf, without a `<project>--` prefix.
pub fn tab_name_for(path: &str) -> String {
    let leaf = path.rsplit('/').next().filter(|s| !s.is_empty()).unwrap_or(path);
    leaf.rsplit("--").next().unwrap_or(leaf).to_owned()
}

/// Where this app keeps its data: `$RIVET_DATA_DIR`, else the platform's
/// data directory under `Rivet`.
pub fn data_dir() -> PathBuf {
    std::env::var_os("RIVET_DATA_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| dirs::data_dir().unwrap_or_else(std::env::temp_dir).join("Rivet"))
}

fn settings_path() -> PathBuf {
    data_dir().join("settings.json")
}

fn home() -> String {
    dirs::home_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into())
}

fn read(path: &Path) -> io::Result<Settings> {
    let text = fs::read_to_string(path)?;
    serde_json::from_str(&text).map_err(io::Error::other)
}

/// Loads our settings. A path in both `pinned` and `tabs` stays pinned.
pub fn load() -> Settings {
    let mut settings = read(&settings_path()).unwrap_or_else(|_| Settings {
        directory: String::new(),
        home: String::new(),
        tabs: Vec::new(),
        pinned: Vec::new(),
        groups: Vec::new(),
        group_ids: BTreeMap::new(),
        bookmarks: BTreeMap::new(),
        commands: BTreeMap::new(),
        extra: Map::new(),
    });
    if settings.home.is_empty() {
        settings.home = home();
    }
    if settings.directory.is_empty() || !Path::new(&settings.directory).is_dir() {
        settings.directory = settings.home.clone();
    }
    let pinned: Vec<String> = settings.pinned.iter().map(|t| t.path.clone()).collect();
    settings.tabs.retain(|t| !pinned.contains(&t.path));
    // An id made here but never written would be a new one next launch,
    // and the group's memories would stay behind in the old folder.
    if settings.assign_group_ids()
        && let Err(e) = save(&settings)
    {
        eprintln!("rivet: could not save settings: {e}");
    }
    settings
}

/// Writes `settings` atomically: a temporary file renamed over the old one.
pub fn save(settings: &Settings) -> io::Result<()> {
    let path = settings_path();
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    fs::write(&tmp, serde_json::to_vec_pretty(settings).map_err(io::Error::other)?)?;
    fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_unknown_fields_and_reads_legacy_string_tabs() {
        let json = r##"{"directory":"/a","home":"/h","tabs":["/x/y",{"name":"n","path":"/p","color":"#fff","lane":1}],"minimap":true}"##;
        let s: Settings = serde_json::from_str(json).unwrap();
        assert_eq!(s.tabs[0].name, "y");
        assert_eq!(s.tabs[0].path, "/x/y");
        let out = serde_json::to_value(&s).unwrap();
        assert_eq!(out["minimap"], Value::Bool(true));
        assert_eq!(out["tabs"][1]["lane"], 1);
        assert!(out["tabs"][0].get("hidden").is_none());
    }

    #[test]
    fn tab_names_drop_the_project_prefix() {
        assert_eq!(tab_name_for("/w/backend/mem-1389--08-metabase-view"), "08-metabase-view");
        assert_eq!(tab_name_for("/w/builder"), "builder");
    }

    #[test]
    fn removing_a_group_ungroups_its_tabs_and_drops_its_home_and_id() {
        let json = r#"{"groups":["g","h"],"tabs":[
            {"name":"home","path":"/w/home","group":"g","hidden":true,"home":true},
            {"name":"a","path":"/w/a","group":"g"},
            {"name":"b","path":"/w/b","group":"h"}],
            "pinned":[{"name":"p","path":"/w/p","group":"g"}]}"#;
        let mut s: Settings = serde_json::from_str(json).unwrap();
        s.assign_group_ids();
        let h = s.group_ids["h"].clone();
        s.remove_group("g");
        assert_eq!(s.groups, ["h"]);
        let tabs: Vec<(&str, Option<&str>)> = s.tabs.iter().chain(&s.pinned).map(|t| (t.path.as_str(), t.group.as_deref())).collect();
        assert_eq!(tabs, [("/w/a", None), ("/w/b", Some("h")), ("/w/p", None)]);
        assert!(!s.assign_group_ids());
        assert_eq!(s.group_ids.keys().collect::<Vec<_>>(), ["h"]);
        assert_eq!(s.group_ids["h"], h);
    }

    #[test]
    fn removing_a_group_dropping_worktrees_drops_only_matching_group_tabs() {
        let json = r#"{"groups":["g","h"],"tabs":[
            {"name":"home","path":"/w/home","group":"g","hidden":true,"home":true},
            {"name":"wt1","path":"/w/wt1","group":"g"},
            {"name":"main","path":"/w/main","group":"g"},
            {"name":"other","path":"/w/other","group":"h"}],
            "pinned":[
                {"name":"pwt","path":"/w/pwt","group":"g"},
                {"name":"pmain","path":"/w/pmain","group":"g"}]}"#;
        let mut s: Settings = serde_json::from_str(json).unwrap();
        s.assign_group_ids();
        s.remove_group_dropping("g", &["/w/wt1".into(), "/w/pwt".into(), "/w/other".into()]);
        assert_eq!(s.groups, ["h"]);
        let tabs: Vec<(&str, Option<&str>)> =
            s.tabs.iter().chain(&s.pinned).map(|t| (t.path.as_str(), t.group.as_deref())).collect();
        assert_eq!(tabs, [("/w/main", None), ("/w/other", Some("h")), ("/w/pmain", None)]);
        assert_eq!(s.group_ids.keys().collect::<Vec<_>>(), ["h"]);
    }

    #[test]
    fn renaming_a_group_updates_pinned_tabs_too() {
        let json = r#"{"groups":["g"],"tabs":[{"name":"a","path":"/w/a","group":"g"}],"pinned":[{"name":"p","path":"/w/p","group":"g"}]}"#;
        let mut s: Settings = serde_json::from_str(json).unwrap();
        s.assign_group_ids();
        let id = s.group_ids["g"].clone();
        s.rename_group("g", "new");
        assert_eq!(s.groups, ["new"]);
        assert_eq!(s.tabs[0].group.as_deref(), Some("new"));
        assert_eq!(s.pinned[0].group.as_deref(), Some("new"));
        assert_eq!(s.group_ids.get("new"), Some(&id));
    }

    #[test]
    fn accept_remote_and_remotes_round_trip_and_filter() {
        let json = r#"{
            "directory": "/w/a",
            "home": "/w",
            "pinned": [{"name": "p", "path": "/w/p", "acceptRemote": true}],
            "tabs": [
                {"name": "a", "path": "/w/a/", "acceptRemote": true},
                {"name": "b", "path": "/w/b"},
                {"name": "h", "path": "/w/h", "hidden": true, "acceptRemote": true}
            ],
            "remotes": [
                {"host": "mac-mini", "label": "Mac Mini"},
                {"host": "ty@devbox.ts.net", "remoteBin": "/opt/bin/rivet"}
            ]
        }"#;
        let mut s: Settings = serde_json::from_str(json).unwrap();
        assert!(s.accepts_remote("/w/p"));
        assert!(s.accepts_remote("/w/a"));
        assert!(s.accepts_remote("/w/a/"));
        assert!(!s.accepts_remote("/w/b"));
        assert!(!s.accepts_remote("/w/h"));
        assert!(!s.accepts_remote("/tmp"));

        let eligible: Vec<(&str, bool)> = s
            .remote_eligible_tabs()
            .into_iter()
            .map(|(t, pinned)| (t.name.as_str(), pinned))
            .collect();
        assert_eq!(eligible, vec![("p", true), ("a", false)]);

        assert_eq!(s.set_tab_accept_remote("/w/b", true), Some(true));
        assert!(s.accepts_remote("/w/b"));
        assert_eq!(s.set_tab_accept_remote("/w/b", false), Some(false));
        assert!(!s.accepts_remote("/w/b"));

        let remotes = s.remotes();
        assert_eq!(remotes.len(), 2);
        assert_eq!(remotes[0].display_name(), "Mac Mini");
        assert_eq!(remotes[1].display_name(), "ty@devbox.ts.net");
        assert_eq!(remotes[1].remote_bin.as_deref(), Some("/opt/bin/rivet"));

        let out = serde_json::to_value(&s).unwrap();
        assert_eq!(out["pinned"][0]["acceptRemote"], Value::Bool(true));
        assert!(out["tabs"][1].get("acceptRemote").is_none());
    }

    #[test]
    fn remote_machine_tabs_migrate_legacy_paths_and_support_pin_rename_remove() {
        let mut m: RemoteMachine = serde_json::from_str(
            r#"{"host":"devbox","paths":["/home/ty/alpha/","/home/ty/beta"]}"#,
        )
        .unwrap();
        let initial_owned: Vec<(String, String)> = m.all_tabs().into_iter().map(|t| (t.name, t.path)).collect();
        assert_eq!(
            initial_owned,
            vec![
                ("alpha".to_owned(), "/home/ty/alpha".to_owned()),
                ("beta".to_owned(), "/home/ty/beta".to_owned()),
            ]
        );
        assert!(m.has_tab("/home/ty/alpha"));
        let (renamed, existed) = m.upsert_tab("/home/ty/alpha", Some("Alpha App".into()));
        assert!(existed);
        assert_eq!(renamed.name, "Alpha App");
        assert!(m.paths.is_empty());
        assert!(m.set_tab_pinned("/home/ty/beta", true));
        let ordered: Vec<(String, bool)> = m.all_tabs().into_iter().map(|t| (t.name, t.pinned)).collect();
        assert_eq!(ordered, vec![("beta".to_owned(), true), ("Alpha App".to_owned(), false)]);
        assert!(m.remove_tab("/home/ty/beta"));
        assert!(!m.has_tab("/home/ty/beta"));
    }
}
