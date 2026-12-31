//! The terminals of the current workspace, in columns (the editor
//! groups): each column a tab bar over a framed box (`TermGraphSplit`) that
//! shows its active terminal, with the rivet notes strip under it. Columns
//! are dragged wider and narrower, and rearranged from the pane overlay
//! (⌘'). Only the shown terminals are mounted; every terminal keeps its
//! emulator in the shell state, so one shown again, or moved to another
//! column, comes back with its screen and scrollback. Web pages cannot be
//! kept that way: they live in a layer over the row (`web.rs`), laid over
//! the column that shows them.

use std::{
    cell::{Cell, RefCell},
    path::Path,
    rc::Rc,
};

use nsh_base::{h_resizable, resizable_panel, tab, tabs};
use nsh_core::prelude::*;

use crate::{
    changes,
    hints::{self, Opts},
    hub::{self, Hub, HubEntry, next_id},
    notes,
    panes::{Columns, ROWS},
    state::{self, Doc, Shell, Term, Web, shell},
    term_view::{KittyTermEvent, KittyTerminal, TermViewApi, kitty_terminal},
    theme,
    viewer,
    web::{self, Layer},
};

fn color(c: u32) -> Hsla {
    rgb(c).into()
}

/// The current workspace's columns, or none.
fn current(shell: Shell) -> Columns {
    let dir = shell.directory();
    shell.columns.with(|c| c.get(&dir).cloned().unwrap_or_default())
}

/// The active-column bar: one blue bar in the gap
/// under the active column, centered and at most 250 wide, sliding between
/// columns, shown while the focus is in a column.
#[derive(Clone, Copy)]
struct ActiveBar {
    /// The columns' row, which the bar's offset is from.
    row: ElementRef,
    /// The active column's left edge in the row, and its width.
    at: Signal<Option<(f32, f32)>>,
}

thread_local! {
    /// Each mounted column's view, by a key of its own: when the row is made
    /// again, a column's old and new views may both be registered for a while.
    static COLUMN_VIEWS: RefCell<Vec<(u64, u64, ElementRef)>> = const { RefCell::new(Vec::new()) };
    static NEXT_VIEW: Cell<u64> = const { Cell::new(1) };
}

impl ActiveBar {
    /// Measures the active column against the row. A column's layout event
    /// fires only when its own frame changes, so every column's event
    /// re-measures the active one: a neighbour's resize moves it without
    /// resizing it.
    fn measure(self, shell: Shell) {
        let active = current(shell).active_group;
        let Some(col) = COLUMN_VIEWS.with(|c| c.borrow().iter().rev().find(|(_, g, _)| *g == active).map(|(.., r)| *r)) else {
            self.at.set(None);
            return;
        };
        spawn(async move {
            let (Some(c), Some(r)) = (col.measure().await, self.row.measure().await) else { return };
            let next = Some((c.page.x.0 - r.page.x.0, c.frame.size.width.0));
            if self.at.get_untracked() != next {
                self.at.set(next);
            }
        });
    }

    fn view(self) -> impl IntoElement {
        let width = move || self.at.get().map_or(0.0, |(_, w)| w.min(250.0));
        view()
            .absolute()
            .left_0()
            .bottom(px(4.0))
            .h(px(4.0))
            .rounded_full()
            // Fixed: the theme's info color is yellow in some themes.
            .bg(color(0x3b82f6))
            .pointer_events(nsh_core::PointerEvents::None)
            .w(move || px(width()))
            .translate_x(move || {
                let (x, w) = self.at.get().unwrap_or_default();
                px(x + (w - width()) / 2.0)
            })
            .opacity(0.0)
            .group_focus_within_named("columns", |s| s.opacity(1.0))
            .transition_all()
            .duration(150.0)
            .ease_out()
    }
}

pub fn terminals() -> impl IntoElement {
    let shell = shell();
    let hub = hub::hub();
    // The columns' ids, keyed: a column that comes or goes leaves the
    // others mounted, so their terminals keep their scroll. Widths reach the
    // panels' sizes without it, so a drag, S and Z leave them mounted too.
    let layout = computed(move || current(shell).groups.iter().map(|g| g.id).collect::<Vec<_>>());
    let row_width = signal(0.0_f32);
    let bar = ActiveBar { row: element_ref(), at: signal(None) };
    let layer = Layer::new(bar.row);
    // Another column taking the focus moves the bar without a layout.
    effect(move || bar.measure(shell));
    // Columns coming, going or reordering move the pages with them.
    effect(move || {
        current(shell);
        layer.measure();
    });
    // A local workspace with no tabs keeps the palette open, to go somewhere or
    // start something: closing it opens it again. Remote workspaces show their
    // own empty-state launcher instead.
    effect(move || {
        let is_remote = crate::acpd::is_remote_workspace_key(&shell.directory());
        if !is_remote && layout.with(Vec::is_empty) && hub.palette.with(Option::is_none) {
            untracked(|| hub.toggle_palette());
        }
    });
    view()
        .flex_1()
        .bg(move || nsh_base::theme().sidebar)
        .group_named("columns")
        .element_ref(&bar.row)
        .on_layout(move |b: &Bounds<Points>| {
            row_width.set(b.size.width.0);
            bar.measure(shell);
            layer.measure();
        })
        .child(
            h_resizable()
                .flex_1()
                .handle_accessibility_label("Resize the column")
                .on_resize(move |sizes: &Vec<Points>| {
                    let widths: Vec<f32> = sizes.iter().map(|s| s.0).collect();
                    shell.set_column_widths(&widths);
                })
                // The group orders its panels by where they are laid out,
                // so one inserted between two lands between them.
                .child(each(move || layout.get(), |id| *id, move |id, _| {
                    let id = id.get_untracked();
                    let joins = move || {
                        let ids = layout.get();
                        let at = ids.iter().position(|g| *g == id).unwrap_or(0);
                        (at > 0, at + 1 < ids.len())
                    };
                    let width = computed(move || {
                        current(shell).groups.iter().find(|g| g.id == id).map_or(0.0, |g| g.width)
                    });
                    resizable_panel()
                        .min_size(px(160.0))
                        .size(move || {
                            let width = width.get();
                            (width > 0.0).then(|| px(width * row_width.get()))
                        })
                        .child(column(shell, hub, id, joins, bar, layer))
                })),
        )
        // A workspace with no tabs shows nothing here (for local, the palette stays
        // open beside it; for remote, show a clean empty-state ACP launcher).
        .child(when(move || layout.with(Vec::is_empty), move || {
            dynamic(move || {
                let dir = shell.directory();
                if let Some((host, key_path)) = crate::acpd::parse_remote_workspace_key(&dir) {
                    let host = host.to_owned();
                    let remote_path = crate::remote::remote_path_from_key_path(key_path).to_owned();
                    let host_for_term = host.clone();
                    let path_for_term = remote_path.clone();
                    let host_for_agent = host.clone();
                    let path_for_agent = remote_path.clone();
                    let tab_name = if remote_path == "~" {
                        "Home".to_owned()
                    } else {
                        crate::settings::tab_name_for(&remote_path)
                    };
                    view()
                        .absolute()
                        .inset_0()
                        .window_drag(true)
                        .items_center()
                        .justify_center()
                        .child(
                            view()
                                .p_6()
                                .rounded(px(12.0))
                                .bg(move || color(theme::current().vars.bg_surface))
                                .gap_3()
                                .items_center()
                                .max_w(px(440.0))
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            text(host.clone())
                                                .px_2()
                                                .py(px(2.0))
                                                .rounded(px(4.0))
                                                .text_xs()
                                                .font_weight(FontWeight::MEDIUM)
                                                .bg(move || color(theme::current().vars.accent).opacity(0.18))
                                                .text_color(move || color(theme::current().vars.accent)),
                                        )
                                        .child(
                                            text(tab_name.clone())
                                                .text_sm()
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(move || color(theme::current().vars.fg)),
                                        ),
                                )
                                .child(
                                    text(remote_path.clone())
                                        .text_xs()
                                        .font_family("Menlo")
                                        .text_color(move || color(theme::current().vars.fg_muted)),
                                )
                                .child(
                                    text("Open an interactive OpenSSH terminal or launch a coding agent directly over SSH.")
                                        .text_xs()
                                        .text_center()
                                        .text_color(move || color(theme::current().vars.fg_muted)),
                                )
                                .child(
                                    view()
                                        .flex_row()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            view()
                                                .px_3()
                                                .py(px(6.0))
                                                .rounded(px(6.0))
                                                .bg(move || color(theme::current().vars.accent))
                                                .hover(move |s| s.opacity(0.9))
                                                .on_press(move || {
                                                    let _ = shell.open_remote_terminal(
                                                        host_for_term.clone(),
                                                        path_for_term.clone(),
                                                    );
                                                })
                                                .child(
                                                    text(">_ SSH Terminal")
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(move || color(theme::current().xterm.background)),
                                                ),
                                        )
                                        .child(
                                            view()
                                                .px_3()
                                                .py(px(6.0))
                                                .rounded(px(6.0))
                                                .bg(Hsla::from(rgb(0xffffff)).opacity(0.08))
                                                .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.14)))
                                                .on_press(move || {
                                                    let spec = shell.remote_agent_spec(&host_for_agent);
                                                    shell.open_remote_agent(
                                                        host_for_agent.clone(),
                                                        path_for_agent.clone(),
                                                        spec,
                                                    );
                                                })
                                                .child(
                                                    text("+ New Agent Session")
                                                        .text_xs()
                                                        .font_weight(FontWeight::MEDIUM)
                                                        .text_color(move || color(theme::current().vars.fg)),
                                                ),
                                        ),
                                ),
                        )
                        .into_element()
                } else if crate::acpd::is_remote_workspace_key(&dir) {
                    view()
                        .absolute()
                        .inset_0()
                        .window_drag(true)
                        .items_center()
                        .justify_center()
                        .child(
                            view()
                                .p_6()
                                .rounded(px(12.0))
                                .bg(move || color(theme::current().vars.bg_surface))
                                .gap_2()
                                .items_center()
                                .max_w(px(380.0))
                                .child(
                                    text("Remote Machines")
                                        .text_sm()
                                        .font_weight(FontWeight::MEDIUM)
                                        .text_color(move || color(theme::current().vars.fg)),
                                )
                                .child(
                                    text("Add an OpenSSH host in the Remote sidebar to open remote terminals and coding agents.")
                                        .text_xs()
                                        .text_center()
                                        .text_color(move || color(theme::current().vars.fg_muted)),
                                ),
                        )
                        .into_element()
                } else {
                    view().absolute().inset_0().window_drag(true).into_element()
                }
            })
        }))
        .child(layer.view(shell))
        .child(bar.view())
        .child(panes_overlay(shell))
}

/// A column's tab: a terminal, a file, a web page, the Changes or the
/// Settings tab.
#[derive(Debug, Clone, PartialEq)]
enum TabItem {
    Term(Term),
    Doc(Doc),
    Web(Web),
    Agent(crate::state::AgentTab),
    Changes(u64),
    Settings(u64),
}

impl TabItem {
    fn id(&self) -> u64 {
        match self {
            TabItem::Term(t) => t.id,
            TabItem::Doc(d) => d.id,
            TabItem::Web(w) => w.id,
            TabItem::Agent(a) => a.id,
            TabItem::Changes(id) | TabItem::Settings(id) => *id,
        }
    }

    fn label(&self) -> String {
        match self {
            TabItem::Term(t) if t.title.trim().is_empty() => format!("shell {}", t.id),
            TabItem::Term(t) => crate::paths::tilde(&t.title),
            // The diff tab label (`Diff: <file name>`).
            TabItem::Doc(d) => {
                let name = Path::new(&d.path).file_name().map_or_else(|| d.path.clone(), |n| n.to_string_lossy().into_owned());
                if d.proposal.is_some() { format!("Diff: {name}") } else { name }
            }
            TabItem::Web(w) => web::label(&w.url),
            TabItem::Agent(a) => a.label.clone(),
            TabItem::Changes(_) => "Changes".into(),
            TabItem::Settings(_) => "Settings".into(),
        }
    }
}

/// One column: its tabs, its shown terminal or file, the notes strip under
/// a terminal. `joins` (left, right): that edge borders another column,
/// whose padding is the other half of the gap; it changes as columns come
/// and go beside it.
fn column(
    shell: Shell,
    hub: Hub,
    group: u64,
    joins: impl Fn() -> (bool, bool) + Copy + 'static,
    bar: ActiveBar,
    layer: Layer,
) -> impl IntoElement {
    let left = move || if joins().0 { 6.0 } else { 12.0 };
    let right = move || if joins().1 { 6.0 } else { 12.0 };
    let items = move || {
        let cols = current(shell);
        let ids = cols.groups.iter().find(|g| g.id == group).map(|g| g.tabs.clone()).unwrap_or_default();
        let (terms, docs, webs, agents) = (shell.terms.get(), shell.docs.get(), shell.webs.get(), shell.agents.get());
        let changes = shell.changes.with(|c| c.iter().map(|c| c.id).collect::<Vec<_>>());
        let settings = shell.settings_tab.with(|s| s.as_ref().map(|(id, _)| *id));
        ids.iter()
            .filter_map(|id| {
                terms
                    .iter()
                    .find(|t| t.id == *id)
                    .map(|t| TabItem::Term(t.clone()))
                    .or_else(|| docs.iter().find(|d| d.id == *id).map(|d| TabItem::Doc(d.clone())))
                    .or_else(|| webs.iter().find(|w| w.id == *id).map(|w| TabItem::Web(w.clone())))
                    .or_else(|| agents.iter().find(|a| a.id == *id).map(|a| TabItem::Agent(a.clone())))
                    .or_else(|| changes.contains(id).then_some(TabItem::Changes(*id)))
                    .or_else(|| (settings == Some(*id)).then_some(TabItem::Settings(*id)))
            })
            .collect::<Vec<TabItem>>()
    };
    let shown = computed(move || current(shell).shown_in(group));
    let active = computed(move || current(shell).active_group == group);
    let view_ref = element_ref();
    let key = NEXT_VIEW.with(|n| n.replace(n.get() + 1));
    COLUMN_VIEWS.with(|c| c.borrow_mut().push((key, group, view_ref)));
    cleanup(move || COLUMN_VIEWS.with(|c| c.borrow_mut().retain(|(k, ..)| *k != key)));
    let column = view()
        .flex_1()
        .on_press_down(move |_: &PressEvent| shell.focus_column(group));
    hints::hint(column, "editor-column", Opts { center: true, ..Opts::default() }, None, move || shell.focus_column(group))
        .child(
            view()
                // Measured for the active-column bar: as wide as the column,
                // and not the column itself, whose ref the hint takes.
                .element_ref(&view_ref)
                .on_layout(move |_: &Bounds<Points>| {
                    bar.measure(shell);
                    layer.measure();
                })
                .flex_row()
                .items_center()
                .h(px(36.0))
                // The first column's row clears the traffic lights when the
                // strip that holds them is hidden.
                .pl(move || {
                    let lights = if !joins().0 && !shell.sidebar_open.get() { nsh_core::element::desktop::title_bar().left.0 } else { 0.0 };
                    px(left() - 4.0 + lights)
                })
                .pr(move || px(right() - 4.0))
                .gap_1()
                // The tab rows are the window's top edge: they move it.
                .window_drag(true)
                .child(
                    tabs()
                        .flex_row()
                        .gap_1()
                        .flex_1()
                        .indicator_style(move |s| {
                            s.bottom_0().h(px(2.0)).bg(move || {
                                let v = theme::current().vars;
                                color(if active.get() { v.accent } else { v.fg_muted })
                            })
                        })
                        .child(each(items, TabItem::id, move |item, _| item_tab(shell, item, shown))),
                )
                .child(hints::hint(
                    text("+")
                        .px_2()
                        .text_color(move || color(theme::current().vars.fg_muted))
                        .hover(move |s| s.text_color(move || color(theme::current().vars.fg)))
                        .on_press(move || {
                            shell.focus_column(group);
                            open_here(hub);
                        }),
                    "editor-tabs",
                    Opts::default(),
                    None,
                    move || {
                        shell.focus_column(group);
                        open_here(hub);
                    },
                )),
        )
        .child(
            view()
                .flex_1()
                .pl(move || px(left()))
                .pr(move || px(right()))
                .pb_3()
                .gap_2()
                .child(hints::hint(
                    view()
                        .flex_1()
                        .rounded(px(12.0))
                        .overflow_hidden()
                        .bg(move || color(theme::current().xterm.background))
                        // The frame: `1px solid color-mix(in srgb,
                        // var(--theme-fg) 9%, transparent)`.
                        .border_1()
                        .border_color(move || color(theme::current().vars.fg).opacity(0.09))
                        .child(each(move || shown.get().into_iter().collect::<Vec<_>>(), |id| *id, move |id, _| {
                            let id = id.get_untracked();
                            if shell.terms.with_untracked(|t| t.iter().any(|t| t.id == id)) {
                                term_view().term(id as u32).group(group as u32).flex_1().into_element()
                            } else if shell.changes.with_untracked(|c| c.iter().any(|c| c.id == id)) {
                                changes::changes_view().tab(id as u32).flex_1().into_element()
                            } else if shell.webs.with_untracked(|w| w.iter().any(|w| w.id == id)) {
                                web::tab_view(shell, layer, id, active.get_untracked()).into_element()
                            } else if shell.agents.with_untracked(|a| a.iter().any(|a| a.id == id)) {
                                crate::agent_tab::agent_view().tab(id as u32).group(group as u32).flex_1().into_element()
                            } else if shell.settings_tab.with_untracked(|s| s.as_ref().is_some_and(|(s, _)| *s == id)) {
                                crate::settings_tab::settings_view(shell)
                            } else {
                                viewer::doc_view().doc(id as u32).flex_1().into_element()
                            }
                        })),
                    "editor-view",
                    Opts::default(),
                    None,
                    move || shell.focus_column(group),
                ))
                .child(dynamic(move || {
                    let id = shown.get()?;
                    if let Some(t) = shell.terms.with_untracked(|ts| ts.iter().find(|t| t.id == id).cloned()) {
                        return Some(notes::strip(shell, id, Some(t.session_id), t.cwd));
                    }
                    let a = shell.agents.with_untracked(|ag| ag.iter().find(|a| a.id == id).cloned())?;
                    if a.is_remote() {
                        return None;
                    }
                    Some(notes::strip(shell, id, None, a.cwd))
                })),
        )
}

/// The pane overlay (`PaneOverlay`, ⌘'): the column actions and their
/// keys; a key runs its action and the panel stays up so actions chain;
/// Escape closes it. Actions that cannot run are dimmed.
fn panes_overlay(shell: Shell) -> impl IntoElement {
    when(shell.panes_overlay, move || {
        on_key_with("escape", KeyOptions { when: nsh_core::keymap::When::Always, ..Default::default() }, move |_| {
            shell.panes_overlay.set(false)
        });
        for row in ROWS {
            for (key, _, action) in row.iter() {
                let action = *action;
                on_key_with(&key.to_lowercase(), KeyOptions { when: nsh_core::keymap::When::Always, ..Default::default() }, move |_| {
                    shell.pane_action(action);
                });
            }
        }
        view().absolute().inset_0().items_center().justify_center().child(
            view()
                .min_w(px(380.0))
                .p(px(16.0))
                .rounded(px(10.0))
                .bg(move || color(theme::current().vars.bg_widget))
                .gap(px(6.0))
                .child(text("PANES").text_size(px(10.0)).text_color(move || color(theme::current().vars.fg_muted)).mb(px(6.0)))
                .child(
                    ROWS.iter()
                        .map(|row| {
                            view().flex_row().gap_2().child(
                                row.iter()
                                    .map(|(key, label, action)| {
                                        let action = *action;
                                        let enabled = move || current(shell).is_available(action);
                                        view()
                                            .flex_1()
                                            .flex_row()
                                            .items_center()
                                            .gap_2()
                                            .px(px(6.0))
                                            .py_1()
                                            .rounded(px(4.0))
                                            .bg(move || color(theme::lighten(theme::current().vars.bg, 0.04)))
                                            .opacity(move || if enabled() { 1.0_f32 } else { 0.25 })
                                            .child(
                                                text(*key)
                                                    .w(px(18.0))
                                                    .text_center()
                                                    .rounded(px(3.0))
                                                    .bg(move || {
                                                        let lighter = theme::lighten(theme::current().vars.bg, 0.04);
                                                        color(theme::lighten(lighter, 0.08))
                                                    })
                                                    .font_family("Menlo")
                                                    .text_size(px(11.0))
                                                    .text_color(move || color(theme::current().vars.fg)),
                                            )
                                            .child(
                                                text(*label)
                                                    .font_family("Menlo")
                                                    .text_size(px(12.0))
                                                    .text_color(move || color(theme::current().vars.fg)),
                                            )
                                    })
                                    .collect::<Vec<_>>(),
                            )
                        })
                        .collect::<Vec<_>>(),
                ),
        )
    })
}

/// Line height over font size: xterm's 14 over 12, Monaco's 18 over 12;
/// both keep their ratio as ⌘+ / ⌘- change the size.
const TERMINAL_LINE: f32 = 14.0 / 12.0;
pub(crate) const CODE_LINE: f32 = 18.0 / 12.0;

/// xterm's font: JetBrains Mono when installed, else what Chromium's
/// `monospace` falls back to on macOS, Menlo.
pub(crate) fn font_family() -> &'static str {
    let installed = [dirs::font_dir(), Some("/Library/Fonts".into())].into_iter().flatten().any(|d| {
        std::fs::read_dir(Path::new(&d))
            .map(|r| r.filter_map(Result::ok).any(|e| e.file_name().to_string_lossy().starts_with("JetBrainsMono")))
            .unwrap_or(false)
    });
    if installed { "JetBrains Mono" } else { "Menlo" }
}


/// A new terminal in the current local workspace's active column, or a new
/// OpenSSH terminal when the active workspace is a remote folder.
pub fn open_here(hub: Hub) {
    let dir = hub.shell.directory_untracked();
    if let Some((host, key_path)) = crate::acpd::parse_remote_workspace_key(&dir) {
        let remote_path = crate::remote::remote_path_from_key_path(key_path).to_owned();
        if let Err(e) = hub.shell.open_remote_terminal(host.to_owned(), remote_path) {
            hub.post(HubEntry::Say { id: next_id(), from: "rivet".into(), text: e, error: true, to: None });
            if hub.palette.with_untracked(Option::is_none) {
                hub.toggle_palette();
            }
        }
        return;
    }
    if let Err(e) = hub.shell.open_terminal(dir) {
        hub.post(HubEntry::Say { id: next_id(), from: "rivet".into(), text: e, error: true, to: None });
        if hub.palette.with_untracked(Option::is_none) {
            hub.toggle_palette();
        }
    }
}

fn item_tab(shell: Shell, item: ReadSignal<TabItem>, shown: Memo<Option<u64>>) -> impl IntoElement {
    use nsh_core::element::desktop::{MenuItem, popup_menu};

    let initial = item.get_untracked();
    let id = initial.id();
    let remote_host = match &initial {
        TabItem::Agent(a) => a.remote_host().map(str::to_owned),
        TabItem::Term(t) => t.remote_host().map(str::to_owned),
        _ => None,
    };
    let selected = move || shown.get() == Some(id);
    // The cap is the tab's, the label shrinking inside it: a cap on the
    // label alone clips its text, but the tab is still laid out as wide as
    // the whole label, and the underline spans that empty width.
    let mut tab = tab()
        .selected(selected)
        .on_press(move |_: &()| shell.show(id))
        .flex_row()
        .items_center()
        .gap_2()
        .px_3()
        .py_1()
        .max_w(px(280.0));
    if let Some(host) = remote_host.clone() {
        let host_for_menu = host.clone();
        tab = tab
            .on_context_menu(move |_: &ContextMenuEvent| {
                let _ = popup_menu(vec![
                    MenuItem::new(format!("Close SSH session ({host_for_menu})"))
                        .destructive(true)
                        .on_select(move || shell.close_tab(id)),
                ]);
            })
            .child(
                text(host)
                    .px(px(5.0))
                    .py(px(1.0))
                    .rounded(px(4.0))
                    .text_size(px(10.0))
                    .font_weight(FontWeight::MEDIUM)
                    .bg(move || color(theme::current().vars.accent).opacity(0.18))
                    .text_color(move || color(theme::current().vars.accent)),
            );
    }
    let tab = tab
        .child(
            text(move || item.get().label())
                .text_sm()
                .number_of_lines(1)
                .flex_shrink(1.0)
                .min_w(px(0.0))
                .text_color(move || {
                    let v = theme::current().vars;
                    color(if selected() { v.fg } else { v.fg_muted })
                }),
        )
        .child(hints::hint(
            text("×").text_sm().text_color(move || color(theme::current().vars.fg_muted)).on_press(move || shell.close_tab(id)),
            "row-controls",
            Opts::default(),
            None,
            move || shell.close_tab(id),
        ));
    hints::hint(tab, "editor-tabs", Opts { primary: true, ..Opts::default() }, None, move || shell.show(id))
}

#[derive(Clone, Copy, PartialEq, Props)]
pub struct TermViewProps {
    /// The terminal ([`Term::id`]).
    pub term: Prop<u32>,
    /// The column showing it ([`crate::panes::Group::id`]).
    pub group: Prop<u32>,
}

/// One shown terminal, wired to its PTY: the program's output reaches it
/// through the ref (the shell state writes to whichever view is mounted),
/// keys go out through `onData`, the cell size through `onResize`. A
/// component: a terminal's view is made under the component that places
/// it, so the emulator factory has to be provided by one.
#[component]
pub fn TermView(props: TermViewProps) -> impl IntoElement {
    let (shell, hub) = (shell(), hub::hub());
    let id = u64::from(props.term.get_untracked());
    let group = u64::from(props.group.get_untracked());
    let column_active = computed(move || current(shell).active_group == group);
    let tref = component_ref::<KittyTerminal>();
    let mounted = signal(false);
    // Not a signal: cleanup runs once the owner's signals are gone.
    let token = Rc::new(Cell::new(None::<u64>));
    let set = token.clone();
    spawn(async move {
        while tref.api::<TermViewApi>().is_none() {
            next_frame().await;
        }
        set.set(Some(state::set_view(id, tref)));
        mounted.set(true);
    });
    cleanup(move || {
        if let Some(t) = token.get() {
            state::clear_view(id, t);
        }
    });
    // The terminal with the keyboard focus (`terminal.sendText`'s target):
    // the focus coming into this view or leaving it, or the view going.
    let release = move || {
        if shell.key_terminal.try_get() == Some(Some(id)) {
            shell.key_terminal.try_set(None);
        }
    };
    let focus_ref = element_ref();
    focus_ref.on_focus_in(move || {
        shell.key_terminal.set(Some(id));
        shell.set_active_column(group);
    });
    focus_ref.on_focus_out(release);
    cleanup(release);
    // The active column's terminal takes the keys when it shows, when its
    // column becomes active, and when the palette or the pane overlay
    // closes over it. While the palette is open only a tab or column
    // chosen since (`focus_pending`) moves them; its opening never does.
    let palette_open = computed(move || hub.palette.with(Option::is_some));
    let was_open = Cell::new(palette_open.get_untracked());
    effect(move || {
        let ready = mounted.get() && column_active.get() && !shell.panes_overlay.get();
        let pending = shell.focus_pending.get();
        let open = palette_open.get();
        if open && !was_open.replace(open) {
            untracked(|| shell.focus_pending.set(false));
            return;
        }
        if ready
            && (!open || pending)
            && let Some(api) = tref.api::<TermViewApi>()
        {
            api.focus();
            untracked(|| shell.focus_pending.set(false));
        }
    });
    view().element_ref(&focus_ref).flex_1().child(
        kitty_terminal()
            .component_ref(&tref)
            .term_id(id)
            .accessibility_label("Shell")
            .font_family(font_family())
            .font_size(move || Points(shell.font_size_tracked()))
            .line_height(move || Points((shell.font_size_tracked() * TERMINAL_LINE).round()))
            .scrollback(state::SCROLLBACK as u32)
            .on_data(move |data: &SharedString| state::pty_write(id, data))
            .on_resize(move |e: &KittyTermEvent| {
                if let &KittyTermEvent::Resize(cols, rows) = e {
                    state::pty_resize(id, cols, rows);
                }
            })
            .on_title_change(move |title: &SharedString| shell.set_title(id, title.to_string()))
            .flex_1()
            .p_2(),
    )
}
