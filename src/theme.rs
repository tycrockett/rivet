//! Rivet's editor theme: the Monaco theme the user picked (`theme.json`),
//! and what is derived from it — the terminal's xterm colors and the
//! `--theme-*` values the terminal frame and notes strip are drawn with.
//! The theme files are compiled in.

use std::{cell::RefCell, collections::HashMap, fs, io, path::Path, sync::LazyLock};

use nsh_core::prelude::*;
use serde::{Deserialize, Serialize};
use crate::settings;

pub const DEFAULT_ID: &str = "forge-pi";
const FORGE_PI: &str = include_str!("../themes/Forge Pi.json");

const THEMES: &[(&str, &str, &str)] = &[
    ("forge-pi", "Forge Pi", FORGE_PI),
    ("dark", "Dark", DARK),
    ("dracula", "Dracula", include_str!("../themes/Dracula.json")),
    ("monokai", "Monokai", include_str!("../themes/Monokai.json")),
    ("night-owl", "Night Owl", include_str!("../themes/Night Owl.json")),
    ("github-dark", "GitHub Dark", include_str!("../themes/GitHub Dark.json")),
    ("solarized-dark", "Solarized Dark", include_str!("../themes/Solarized-dark.json")),
    ("nord", "Nord", include_str!("../themes/Nord.json")),
    ("oceanic-next", "Oceanic Next", include_str!("../themes/Oceanic Next.json")),
    ("tomorrow-night", "Tomorrow Night", include_str!("../themes/Tomorrow-Night.json")),
    ("cobalt2", "Cobalt2", include_str!("../themes/Cobalt2.json")),
    ("monokai-bright", "Monokai Bright", include_str!("../themes/Monokai Bright.json")),
    ("atom-one-dark", "Atom One Dark", include_str!("../themes/Atom One Dark.json")),
];

/// Legacy `dark` theme, which has no JSON file.
const DARK: &str = r##"{
  "rules": [
    { "token": "comment", "foreground": "6b7280" },
    { "token": "keyword", "foreground": "67e8f9" },
    { "token": "string", "foreground": "86efac" },
    { "token": "number", "foreground": "fbbf24" },
    { "token": "type", "foreground": "a78bfa" }
  ],
  "colors": {
    "editor.background": "#0c0c0f",
    "editor.foreground": "#e4e4e7",
    "editorCursor.foreground": "#00ffff",
    "editor.selectionBackground": "#164e63",
    "editor.lineHighlightBackground": "#18181b",
    "editorWidget.background": "#18181b",
    "editorWidget.border": "#3f3f46",
    "input.background": "#27272a"
  }
}"##;

#[derive(Deserialize, Default)]
struct Rule {
    token: Option<String>,
    foreground: Option<String>,
}

#[derive(Deserialize, Default)]
struct MonacoTheme {
    #[serde(default)]
    colors: HashMap<String, String>,
    #[serde(default)]
    rules: Vec<Rule>,
}

/// An xterm theme (`ITheme`): the 16 ANSI colors in xterm's order (black,
/// red, green, yellow, blue, magenta, cyan, white, then the bright ones).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Xterm {
    pub background: u32,
    pub foreground: u32,
    pub cursor: u32,
    pub selection: u32,
    pub ansi: [u32; 16],
}

/// The `--theme-*` values the chrome is drawn with.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Vars {
    pub bg: u32,
    pub bg_surface: u32,
    pub bg_hover: u32,
    pub bg_widget: u32,
    pub border: u32,
    pub fg: u32,
    pub fg_muted: u32,
    pub fg_faint: u32,
    pub accent: u32,
    pub info: u32,
    pub success: u32,
    pub error: u32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Theme {
    pub xterm: Xterm,
    pub vars: Vars,
}

impl Theme {
    /// The surface everything but the terminal box is drawn on: the
    /// terminal canvas (`--tx-canvas`, the background 12% toward black), so
    /// the box, in the editor background, stands out in the same tint.
    pub fn chrome(&self) -> u32 {
        mix(self.vars.bg, 0.88, 0x000000)
    }

    /// NSH's design tokens (shadcn's `cssVars`) in this theme's colors, so
    /// the strip, the tab bar and the palette's NSH parts follow the editor
    /// theme.
    pub fn tokens_json(&self) -> String {
        let v = &self.vars;
        let chrome = self.chrome();
        let pairs: [(&str, u32); 22] = [
            ("background", chrome),
            ("foreground", v.fg),
            ("card", v.bg_widget),
            ("card-foreground", v.fg),
            ("popover", v.bg_widget),
            ("popover-foreground", v.fg),
            ("primary", v.accent),
            ("primary-foreground", v.bg),
            ("secondary", v.bg_surface),
            ("secondary-foreground", v.fg),
            ("muted", v.bg_surface),
            ("muted-foreground", v.fg_muted),
            ("accent", v.bg_hover),
            ("accent-foreground", v.fg),
            ("destructive", v.error),
            ("border", v.border),
            ("input", v.border),
            ("ring", v.accent),
            ("sidebar", chrome),
            ("sidebar-foreground", v.fg),
            ("sidebar-accent", v.bg_surface),
            ("sidebar-accent-foreground", v.fg),
        ];
        let mut vars: serde_json::Map<String, serde_json::Value> =
            pairs.iter().map(|(k, c)| ((*k).to_owned(), format!("#{c:06x}").into())).collect();
        vars.insert("sidebar-border".into(), format!("#{:06x}", v.border).into());
        vars.insert("sidebar-primary".into(), format!("#{:06x}", v.accent).into());
        vars.insert("sidebar-ring".into(), format!("#{:06x}", v.accent).into());
        serde_json::json!({ "cssVars": { "theme": vars } }).to_string()
    }
}

fn hex(c: &str) -> Option<u32> {
    let h = c.trim_start_matches('#');
    u32::from_str_radix(h.get(..6)?, 16).ok()
}

fn channels(c: u32) -> [u32; 3] {
    [(c >> 16) & 0xff, (c >> 8) & 0xff, c & 0xff]
}

fn join([r, g, b]: [u32; 3]) -> u32 {
    (r << 16) | (g << 8) | b
}

/// Toward white by `amount` (`lighten`).
pub fn lighten(c: u32, amount: f32) -> u32 {
    join(channels(c).map(|v| (v as f32 + (255.0 - v as f32) * amount).round().min(255.0) as u32))
}

/// `color-mix(in srgb, a p, b)`.
pub fn mix(a: u32, p: f32, b: u32) -> u32 {
    let (a, b) = (channels(a), channels(b));
    join([0, 1, 2].map(|i| (a[i] as f32 * p + b[i] as f32 * (1.0 - p)).round() as u32))
}

fn build(theme: &MonacoTheme) -> Theme {
    let color = |key: &str| theme.colors.get(key).and_then(|c| hex(c));
    // The last rule naming a token wins.
    let mut tokens: HashMap<&str, u32> = HashMap::new();
    for r in &theme.rules {
        if let (Some(t), Some(f)) = (r.token.as_deref(), r.foreground.as_deref().and_then(hex)) {
            tokens.insert(t, f);
        }
    }
    let token = |names: &[&str], fallback: u32| names.iter().find_map(|n| tokens.get(n).copied()).unwrap_or(fallback);

    // monacoToXtermTheme
    let bg = color("editor.background").unwrap_or(0x1a1b2e);
    let fg = color("editor.foreground").unwrap_or(0xa9b1d6);
    let red = token(&["invalid", "invalid.illegal"], 0xf7768e);
    let green = token(&["string", "string.quoted"], 0x9ece6a);
    let yellow = token(&["constant.numeric", "number"], 0xe0af68);
    let blue = token(&["entity.name.function", "support.function", "keyword"], 0x7aa2f7);
    let magenta = token(&["constant.language", "type", "storage.type"], 0xbb9af7);
    let cyan = token(&["entity.name.tag", "keyword.control", "keyword"], 0x7dcfff);
    let bright_black = token(&["comment"], 0x6b7280);
    let xterm = Xterm {
        background: bg,
        foreground: fg,
        cursor: color("editorCursor.foreground").unwrap_or(fg),
        selection: color("editor.selectionBackground").unwrap_or(0x33467c),
        ansi: [bg, red, green, yellow, blue, magenta, cyan, fg, bright_black, red, green, yellow, blue, magenta, cyan, fg],
    };

    // applyThemeCssVars
    let bg = color("editor.background").unwrap_or(0x0c0c0f);
    let accent = color("editorCursor.foreground").unwrap_or(0x00ffff);
    let added = color("editorGutter.addedBackground");
    let deleted = color("editorGutter.deletedBackground").unwrap_or(0xef4444);
    let modified = color("editorGutter.modifiedBackground").unwrap_or(0x3b82f6);
    let vars = Vars {
        bg,
        bg_surface: lighten(bg, 0.06),
        bg_hover: lighten(bg, 0.1),
        bg_widget: color("editorWidget.background").unwrap_or_else(|| lighten(bg, 0.04)),
        border: color("editorWidget.border").unwrap_or_else(|| lighten(bg, 0.15)),
        fg: color("editor.foreground").unwrap_or(0xe4e4e7),
        fg_muted: lighten(bg, 0.45),
        fg_faint: lighten(bg, 0.3),
        accent,
        info: color("editorInfo.foreground").unwrap_or(modified),
        success: added.unwrap_or_else(|| token(&["string"], 0x16a34a)),
        error: color("editorError.foreground").unwrap_or(deleted),
    };
    Theme { xterm, vars }
}

#[derive(Deserialize, Serialize)]
struct Choice {
    theme: Option<String>,
}

/// One selectable theme for the Settings UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemeSummary {
    pub id: &'static str,
    pub name: &'static str,
    pub bg: u32,
    pub accent: u32,
    pub fg: u32,
}

fn read_id_from(path: &Path) -> String {
    let raw = (|| {
        let text = fs::read_to_string(path).ok()?;
        serde_json::from_str::<Choice>(&text).ok()?.theme
    })()
    .unwrap_or_else(|| DEFAULT_ID.into());
    if THEMES.iter().any(|(id, _, _)| *id == raw) { raw } else { DEFAULT_ID.into() }
}

fn save_to(path: &Path, id: &str) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let body = serde_json::to_vec_pretty(&Choice { theme: Some(id.to_owned()) }).map_err(io::Error::other)?;
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    fs::write(&tmp, body)?;
    fs::rename(tmp, path)
}

fn load(key: &str) -> Theme {
    build(&serde_json::from_str(resolve(key)).unwrap_or_default())
}

fn apply_nsh_tokens(t: &Theme) {
    match nsh_base::tokens_of(Some(&t.tokens_json())) {
        Ok(tokens) => set_tokens(tokens),
        Err(e) => eprintln!("rivet: the editor theme's tokens: {e}"),
    }
}

struct LiveTheme {
    id: Signal<String>,
    theme: Signal<Theme>,
}

thread_local! {
    static LIVE: RefCell<Option<LiveTheme>> = const { RefCell::new(None) };
}

/// Initializes the reactive theme signal and NSH tokens at app startup.
pub fn provide() {
    let id = saved_id();
    let initial = load(&id);
    apply_nsh_tokens(&initial);
    LIVE.with(|l| {
        *l.borrow_mut() = Some(LiveTheme { id: signal(id), theme: signal(initial) });
    });
}

/// The active theme, tracked reactively inside UI closures/memos.
pub fn current() -> Theme {
    LIVE.with(|l| l.borrow().as_ref().map(|t| t.theme.get()))
        .unwrap_or_else(|| load(&saved_id()))
}

/// The active theme id, tracked reactively inside UI closures/memos.
pub fn current_id() -> String {
    LIVE.with(|l| l.borrow().as_ref().map(|t| t.id.get())).unwrap_or_else(saved_id)
}

/// The theme id currently saved in `theme.json`, else `forge-pi`.
pub fn saved_id() -> String {
    read_id_from(&settings::data_dir().join("theme.json"))
}

/// Saves `id` to `theme.json` and switches the live theme immediately.
pub fn apply(id: &str) -> io::Result<()> {
    let canonical = if THEMES.iter().any(|(k, _, _)| *k == id) { id } else { DEFAULT_ID };
    save_to(&settings::data_dir().join("theme.json"), canonical)?;
    let next = load(canonical);
    apply_nsh_tokens(&next);
    LIVE.with(|l| {
        if let Some(live) = l.borrow().as_ref() {
            live.id.set(canonical.to_owned());
            live.theme.set(next);
        }
    });
    Ok(())
}

/// Every built-in theme with preview swatch colors derived from its JSON.
pub fn available() -> &'static [ThemeSummary] {
    static ALL: LazyLock<Vec<ThemeSummary>> = LazyLock::new(|| {
        THEMES
            .iter()
            .map(|&(id, name, json)| {
                let t = build(&serde_json::from_str(json).unwrap_or_default());
                ThemeSummary { id, name, bg: t.vars.bg, accent: t.vars.accent, fg: t.vars.fg }
            })
            .collect()
    });
    &ALL
}

fn resolve(key: &str) -> &'static str {
    THEMES.iter().find(|(k, _, _)| *k == key).map_or(FORGE_PI, |(_, _, j)| j)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atom_one_dark_maps_to_the_xterm_theme() {
        let (_, _, json) = THEMES.iter().find(|(k, _, _)| *k == "atom-one-dark").unwrap();
        let t = build(&serde_json::from_str(json).unwrap());
        assert_eq!(t.xterm.background, 0x1e2127);
        assert_eq!(t.xterm.foreground, 0xabb2bf);
        assert_eq!(t.xterm.cursor, 0x528bff);
        // red has no `invalid` rule: xterm's fallback; blue and cyan fall to `keyword`.
        assert_eq!(t.xterm.ansi[1], 0xf7768e);
        assert_eq!(t.xterm.ansi[2], 0x98c379);
        assert_eq!(t.xterm.ansi[4], 0xc678dd);
        assert_eq!(t.xterm.ansi[8], 0x5c6370);
        assert_eq!(t.vars.bg_surface, lighten(0x1e2127, 0.06));
    }

    #[test]
    fn forge_pi_maps_to_expected_palette() {
        let (_, _, json) = THEMES.iter().find(|(k, _, _)| *k == "forge-pi").unwrap();
        let t = build(&serde_json::from_str(json).unwrap());
        assert_eq!(t.xterm.background, 0x14171d);
        assert_eq!(t.xterm.foreground, 0xd8ddf0);
        assert_eq!(t.xterm.cursor, 0x5b61ee);
        assert_eq!(t.vars.accent, 0x5b61ee);
        assert_eq!(t.vars.info, 0x6fa17b);
        assert_eq!(t.vars.success, 0x6fa17b);
        assert_eq!(t.chrome(), 0x12141a);
        assert_eq!(t.xterm.ansi[1], 0xcf5967);
        assert_eq!(t.xterm.ansi[2], 0x6fa17b);
        assert_eq!(t.xterm.ansi[3], 0xc4923e);
        assert_eq!(t.xterm.ansi[4], 0x5b61ee);
        assert_eq!(t.xterm.ansi[5], 0x8f7ee8);
        assert_eq!(t.xterm.ansi[6], 0x659780);
    }

    #[test]
    fn unknown_theme_falls_back_to_forge_pi_while_dark_stays_selectable() {
        assert_eq!(resolve("nonexistent"), FORGE_PI);
        assert_eq!(resolve("forge-pi"), FORGE_PI);
        assert_eq!(resolve("dark"), DARK);
    }

    #[test]
    fn save_and_read_theme_round_trips_and_catalog_includes_all() {
        let path = std::env::temp_dir().join(format!("rivet-theme-test-{}.json", std::process::id()));
        let _ = fs::remove_file(&path);
        assert_eq!(read_id_from(&path), DEFAULT_ID);
        save_to(&path, "nord").unwrap();
        assert_eq!(read_id_from(&path), "nord");
        let _ = fs::remove_file(&path);

        let all = available();
        assert_eq!(all.len(), THEMES.len());
        assert_eq!(all[0].id, "forge-pi");
        assert_eq!(all[0].accent, 0x5b61ee);
    }
}
