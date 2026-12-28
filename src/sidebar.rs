//! The workspace strip: pinned rows, then each
//! group's rows, then the ungrouped ones, each with its git dot, its ports
//! and ⌘N (× to close on hover), and under a row the chips of its
//! terminals, with what each is doing, and of its open PR. Pinned and the
//! groups collapse from their headers and through ⌘0 ([`crate::collapse`]);
//! rows and group headings move by dragging ([`crate::drag`]).

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::Path,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use nsh_base::theme;
use nsh_core::{
    TouchEvent, TouchPhase,
    element::desktop::{MenuItem, popup_menu},
    prelude::*,
};

use crate::{
    changes,
    collapse::{Collapse, Step},
    commands,
    drag::{self, Item},
    git,
    group_memory,
    hints::{self, Opts},
    hub::{self, ChoiceOption, Hub, engine::TermStatus},
    notes, ports,
    prs::{self, Badge, Pr},
    settings::{Settings, Tab},
    state::{AgentStatus, AgentTab, Shell, shell},
    workspace::{self, Action, bucket_by_group, group_home, numbered_rows},
};

/// What the strip shows that changes on its own clock, polled while it
/// lives: each terminal's status (`terminalStatusAtom`), each workspace's
/// listening ports (`usePorts`) and open PR (`useTabPrs`, cached with the
/// branch it was asked for).
#[derive(Clone, Copy)]
struct Live {
    terms: Signal<HashMap<u64, TermStatus>>,
    ports: Signal<HashMap<String, Vec<String>>>,
    prs: Signal<HashMap<String, (String, Option<Pr>)>>,
}

impl Live {
    #[allow(clippy::too_many_arguments)]
    fn fetch_pr(
        self,
        owner: Owner,
        asking: Rc<RefCell<HashSet<String>>>,
        reask: Rc<RefCell<HashMap<String, (String, bool)>>>,
        path: String,
        branch: String,
        force: bool,
        retry_once: bool,
    ) {
        if !asking.borrow_mut().insert(path.clone()) {
            if force {
                reask.borrow_mut().insert(path, (branch, retry_once));
            }
            return;
        }
        owner.run(|| {
            spawn(async move {
                let mut next = (branch, retry_once);
                let mut retry_branch: Option<String> = None;
                loop {
                    let (branch, retry) = next;
                    let dir = path.clone();
                    let pr = git::off_thread(move || prs::fetch(&dir)).await;
                    let found = pr.is_some();
                    self.prs.update(|m| {
                        m.insert(path.clone(), (branch.clone(), pr));
                    });
                    if let Some(again) = reask.borrow_mut().remove(&path) {
                        retry_branch = None;
                        next = again;
                    } else {
                        if !found && retry {
                            retry_branch = Some(branch);
                        }
                        break;
                    }
                }
                asking.borrow_mut().remove(&path);
                if let Some(branch) = retry_branch {
                    owner.run(|| {
                        set_timeout(Duration::from_secs(2), move || {
                            self.fetch_pr(owner, asking.clone(), reask.clone(), path.clone(), branch.clone(), false, false);
                        });
                    });
                }
            });
        });
    }

    fn start(shell: Shell) -> Live {
        let owner = Owner::current();
        let live = Live { terms: signal(HashMap::new()), ports: signal(HashMap::new()), prs: signal(HashMap::new()) };
        let poll_terms = move || {
            let next: HashMap<u64, TermStatus> =
                shell.terms.with_untracked(|t| t.iter().map(|t| (t.id, hub::engine::terminal_status(t.id))).collect());
            if live.terms.with_untracked(|m| *m != next) {
                live.terms.set(next);
            }
        };
        poll_terms();
        set_interval(Duration::from_secs(1), poll_terms);
        live.scan_ports();
        set_interval(Duration::from_secs(30), move || live.scan_ports());

        // Asked again when a branch moves (or first shows), on explicit PR
        // refresh signals (e.g. an ACP session creating a PR), and on timers.
        let asking: Rc<RefCell<HashSet<String>>> = Rc::default();
        let reask: Rc<RefCell<HashMap<String, (String, bool)>>> = Rc::default();
        let remote = move || -> Vec<(String, String)> {
            shell.statuses.with_untracked(|m| {
                m.iter()
                    .filter(|(p, s)| s.has_remote || live.prs.with_untracked(|prs| prs.get(*p).is_some_and(|(_, pr)| pr.is_some())))
                    .map(|(p, s)| (p.clone(), s.branch.clone()))
                    .collect()
            })
        };
        {
            let (asking, reask) = (asking.clone(), reask.clone());
            let seen_pr: RefCell<HashMap<String, u64>> = RefCell::default();
            effect(move || {
                shell.statuses.with(|_| ());
                let forced_paths: Vec<String> = shell.pr_refresh.with(|m| {
                    let mut seen = seen_pr.borrow_mut();
                    let mut out = Vec::new();
                    for (path, &seq) in m {
                        if seen.get(path).copied().unwrap_or(0) != seq {
                            seen.insert(path.clone(), seq);
                            out.push(path.clone());
                        }
                    }
                    out
                });
                untracked(|| {
                    let mut forced_set = HashSet::new();
                    for path in forced_paths {
                        if let Some(branch) = shell.statuses.with_untracked(|m| m.get(&path).map(|s| s.branch.clone())) {
                            forced_set.insert(path.clone());
                            live.fetch_pr(owner, asking.clone(), reask.clone(), path, branch, true, true);
                        }
                    }
                    for (path, branch) in remote() {
                        if !forced_set.contains(&path)
                            && live.prs.with_untracked(|m| m.get(&path).map(|(b, _)| b) != Some(&branch))
                        {
                            live.fetch_pr(owner, asking.clone(), reask.clone(), path, branch, false, false);
                        }
                    }
                });
            });
        }
        {
            let (asking, reask) = (asking.clone(), reask.clone());
            set_interval(Duration::from_secs(15), move || {
                for (path, branch) in remote() {
                    if live.prs.with_untracked(|m| m.get(&path).is_some_and(|(_, pr)| pr.as_ref().is_some_and(Pr::running))) {
                        live.fetch_pr(owner, asking.clone(), reask.clone(), path, branch, false, false);
                    }
                }
            });
        }
        set_interval(Duration::from_secs(300), move || {
            for (path, branch) in remote() {
                live.fetch_pr(owner, asking.clone(), reask.clone(), path, branch, false, false);
            }
        });
        live
    }

    fn scan_ports(self) {
        spawn(async move {
            let found = git::off_thread(ports::scan).await;
            if self.ports.with_untracked(|m| *m != found) {
                self.ports.set(found);
            }
        });
    }

    /// The terminals and ACP agents of `paths`, summed up for a collapsed
    /// heading (`termSummary`): how many, the busiest status (agent, working,
    /// idle), and whether one waits for the user.
    fn summary(self, shell: Shell, paths: &[String]) -> Option<(usize, String, bool)> {
        let ids: Vec<u64> = shell.terms.with(|t| t.iter().filter(|t| paths.contains(&t.cwd)).map(|t| t.id).collect());
        let agent_statuses: Vec<AgentStatus> =
            shell.agents.with(|a| a.iter().filter(|a| paths.contains(&a.cwd)).map(|a| a.status).collect());
        let total = ids.len() + agent_statuses.len();
        if total == 0 {
            return None;
        }
        self.terms.with(|m| {
            let of = |s: &str| ids.iter().any(|id| m.get(id).is_some_and(|t| t.status == s));
            let has_agent = of("agent") || agent_statuses.iter().any(|&s| s == AgentStatus::Running);
            let has_working = of("working") || agent_statuses.iter().any(|&s| s == AgentStatus::Starting);
            let waiting = ids.iter().any(|id| m.get(id).is_some_and(|t| t.needs_input))
                || agent_statuses.iter().any(|&s| s == AgentStatus::Permission);
            let status = if has_agent { "agent" } else if has_working { "working" } else { "idle" };
            Some((total, status.to_owned(), waiting))
        })
    }
}

/// A terminal's color (`termBg`; `WAITING_CYAN` while it waits for you).
fn status_color(status: &str, needs_input: bool) -> Hsla {
    let hex = if needs_input {
        WAITING_CYAN
    } else {
        match status {
            "agent" => PULSE,
            "working" => crate::theme::current().vars.accent,
            _ => 0xe5c07b,
        }
    };
    rgb(hex).into()
}

/// An ACP agent tab's badge color, matching [`status_color`] for terminals
/// running agents like `omp`.
pub(crate) fn agent_status_color(status: AgentStatus) -> Hsla {
    let hex = match status {
        AgentStatus::Permission => WAITING_CYAN,
        AgentStatus::Running => PULSE,
        AgentStatus::Starting => crate::theme::current().vars.accent,
        AgentStatus::Idle => 0xe5c07b,
        AgentStatus::Exited => crate::theme::current().vars.fg_faint,
    };
    rgb(hex).into()
}

/// Pulse-dot color around an ACP agent chip's badge while active or awaiting
/// permission.
pub(crate) fn agent_pulse_color(status: AgentStatus) -> Option<u32> {
    match status {
        AgentStatus::Permission => Some(WAITING_CYAN),
        AgentStatus::Running => Some(PULSE),
        AgentStatus::Starting | AgentStatus::Idle | AgentStatus::Exited => None,
    }
}

/// The 12pt square a terminal chip or a collapsed heading leads with, in
/// `color`, with `glyph` cut out in the background color.
pub(crate) fn badge(color: impl Fn() -> Hsla + 'static, glyph: &'static str) -> View {
    view()
        .w(px(12.0))
        .h(px(12.0))
        .flex_shrink(0.0)
        .rounded(px(3.0))
        .items_center()
        .justify_center()
        .bg(color)
        .child(
            text(glyph)
                .text_size(px(9.0))
                .line_height(px(12.0))
                .font_weight(FontWeight::BOLD)
                .text_color(move || Hsla::from(rgb(crate::theme::current().xterm.background))),
        )
}

/// The color of a terminal waiting for the user, and the color its dots
/// have otherwise (`--theme-success`).
const WAITING_CYAN: u32 = 0x39c5cf;
const PULSE: u32 = 0x98c379;

/// `PulseDots`' dot (3px), the gap between it and the square, the room
/// between dots, and the animated values a ring's dots share.
const DOT: f32 = 3.0;
const GAP: f32 = DOT / 4.0;
const SPACE: f32 = 2.5;
const CHANNELS: usize = 8;

/// The top left corners of `PulseDots`' ring around a `w` × `h` square with
/// corner radius `r` (`sizedRing`): dots along each rounded corner and each
/// side, `GAP` out from the edge.
fn ring(w: f32, h: f32, r: f32) -> Vec<(f32, f32)> {
    use std::f32::consts::FRAC_PI_2;
    let mut dots = Vec::new();
    let mut dot = |x: f32, y: f32| dots.push((x - DOT / 2.0, y - DOT / 2.0));
    let arc = ((FRAC_PI_2 * (r + GAP) / SPACE).round().max(1.0)) as usize;
    for (cx, cy, sx, sy) in [(r, r, -1.0, -1.0), (w - r, r, 1.0, -1.0), (w - r, h - r, 1.0, 1.0), (r, h - r, -1.0, 1.0)] {
        for k in 0..=arc {
            let a = k as f32 / arc as f32 * FRAC_PI_2;
            dot(cx + sx * (r + GAP) * a.cos(), cy + sy * (r + GAP) * a.sin());
        }
    }
    // Top, bottom, left, right.
    for side in 0..4 {
        let len = if side < 2 { w - 2.0 * r } else { h - 2.0 * r };
        let n = (len / SPACE).round().max(1.0) as usize;
        for k in 1..n {
            let t = k as f32 / n as f32;
            let (x, y) = match side {
                0 => (r + t * (w - 2.0 * r), -GAP),
                1 => (r + t * (w - 2.0 * r), h + GAP),
                2 => (-GAP, r + t * (h - 2.0 * r)),
                _ => (w + GAP, r + t * (h - 2.0 * r)),
            };
            dot(x, y);
        }
    }
    dots
}

/// A number in 0..1 (the dots' random timings; nothing worth a seed).
fn random() -> f32 {
    use std::hash::{BuildHasher, RandomState};
    (RandomState::new().hash_one(0u8) >> 40) as f32 / (1u64 << 24) as f32
}

/// One dot's twinkle (`pulseDot`: opacity 0.3, up to 1 and back, `ease-in-out`,
/// over 1.2 to 2.4 s) on the animation graph, which plays it natively with no
/// engine work per frame. A dot could start at a random phase with a
/// negative `animation-delay`; here it starts at a random opacity on its way
/// up, which is as good as a phase once the periods differ. It stops with the
/// owner (a loop outlives the value it moves otherwise).
fn twinkle() -> AnimatedValue {
    let period = 1200.0 + 1200.0 * random();
    let from = 0.3 + 0.7 * random();
    let value = animated_value(from);
    let leg = move |to: f32, ms: f32| Animation::timing(&value, to, Timing::new(ms.max(1.0), Easing::EaseInOut).frame_rate(30.0));
    let cycle = Animation::sequence([leg(0.3, period / 2.0), leg(1.0, period / 2.0)]).looped(None).reset_before_iteration(false);
    let run = Animation::sequence([leg(1.0, period / 2.0 * (1.0 - from) / 0.7), cycle]);
    let _ = run.start();
    cleanup(move || run.stop());
    value
}

/// A ring around a badge, `color` dots twinkling over it, each
/// bound to one of a few shared [`twinkle`]s. The dots do not burst
/// outwards when the pulse ends, and a waiting badge fires no sparks
/// (each would need its own run of animated values per spark).
fn pulse_dots(color: u32) -> View {
    let channels: Vec<AnimatedValue> = (0..CHANNELS).map(|_| twinkle()).collect();
    let dots: Vec<AnyElement> = ring(12.0, 12.0, 3.0)
        .into_iter()
        .enumerate()
        .map(|(i, (x, y))| {
            view()
                .absolute()
                .left(px(x))
                .top(px(y))
                .w(px(DOT))
                .h(px(DOT))
                .rounded_full()
                .bg(rgb(color))
                .bind_opacity(&channels[i % CHANNELS])
                .into_element()
        })
        .collect();
    view().absolute().top_0().left_0().w(px(12.0)).h(px(12.0)).pointer_events(nsh_core::PointerEvents::None).children(dots)
}

/// `badge`, ringed by [`pulse_dots`] of the color `pulse` gives while it
/// gives one (the terminal is an agent, or waits for the user).
pub(crate) fn pulsing(badge: View, pulse: impl Fn() -> Option<u32> + 'static) -> View {
    // A memo: the dots are made again when they start, stop or change
    // color, not each time what `pulse` reads is written.
    let pulse = computed(pulse);
    badge.relative().child(dynamic(move || pulse.get().map(pulse_dots)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SidebarTab {
    Local,
    Remote,
}

/// The strip; it is drawn again when the settings change (a `cd`, a pin).
/// It fills its panel, whose width the user drags (`lib.rs`).
pub fn sidebar() -> impl IntoElement {
    let shell = shell();
    let hub = hub::hub();
    let active_tab = signal(SidebarTab::Local);
    let remote_refreshed_once = std::rc::Rc::new(std::cell::Cell::new(false));
    let switch_to_remote = {
        let refreshed = remote_refreshed_once.clone();
        move || {
            active_tab.set(SidebarTab::Remote);
            if !refreshed.replace(true) {
                if let Some(remote) = crate::remote::try_remote_state() {
                    remote.refresh_all(shell);
                }
            }
        }
    };

    // The terminal's background (the editor theme's); rounded like the terminal box on the side it faces.
    view()
        .flex_1()
        .bg(move || Hsla::from(rgb(crate::theme::current().xterm.background)))
        .rounded_r(px(12.0))
        .overflow_hidden()
        // The hidden title bar's room: the traffic lights sit on the left,
        // the ⌘0 cycle's dots sit right of them, and the Local/Remote icon
        // switcher sits on the right edge of the side panel.
        .child(
            view()
                .h(move || nsh_core::element::desktop::title_bar().top)
                .window_drag(true)
                .flex_row()
                .items_center()
                .pl(move || px(nsh_core::element::desktop::title_bar().left.0 + 8.0))
                .pr_2()
                .child(view().flex_1().flex_row().items_center().child(cycle_dots(shell)))
                .child(sidebar_tab_bar(active_tab, switch_to_remote)),
        )
        // The list.
        .child({
            // The rows with terminals, as a set: the strip is drawn again
            // when one gains or loses its first terminal, not on every
            // title change.
            let chipped = computed(move || shell.chipped_paths());
            let live = Live::start(shell);
            // Rows scrolled out of the list get no ⌘⏎ label.
            let list = element_ref();
            scroll().element_ref(&list).flex_1().child(dynamic(move || match active_tab.get() {
                SidebarTab::Local => view()
                    .py_2()
                    .child(dynamic(move || {
                        let s = shell.settings.get();
                        let c = shell.collapse.get();
                        chipped.with(|chipped| strip(hub, live, &s, &c, chipped, list))
                    }))
                    .into_element(),
                SidebarTab::Remote => crate::remote_sidebar::remote_strip(shell).into_element(),
            }))
        })
        .child(footer(shell))
}

fn sidebar_tab_bar(
    active_tab: Signal<SidebarTab>,
    on_remote: impl Fn() + Clone + 'static,
) -> impl IntoElement {
    use nsh_core::element::ImageSrc;

    let tab_btn = move |svg_markup: &'static str, tip: &'static str, which: SidebarTab, on_click: Box<dyn Fn()>| {
        let is_active = move || active_tab.get() == which;
        view()
            .w(px(26.0))
            .h(px(22.0))
            .rounded(px(5.0))
            .items_center()
            .justify_center()
            .cursor_pointer()
            .window_drag(false)
            .bg(move || {
                if is_active() {
                    card_tone(CARD_ACTIVE)
                } else {
                    Hsla::from(rgb(0x000000)).opacity(0.0)
                }
            })
            .hover(move |s| {
                s.bg(move || {
                    if is_active() {
                        card_tone(CARD_ACTIVE)
                    } else {
                        card_tone(CARD_REST)
                    }
                })
            })
            .tooltip(
                view()
                    .px_2()
                    .py_1()
                    .rounded(px(4.0))
                    .border_1()
                    .border_color(move || Hsla::from(rgb(crate::theme::current().vars.border)))
                    .bg(move || Hsla::from(rgb(crate::theme::current().vars.bg_widget)))
                    .child(
                        text(tip)
                            .text_xs()
                            .text_color(move || Hsla::from(rgb(crate::theme::current().vars.fg))),
                    )
                    .into_element(),
            )
            .on_press(move || on_click())
            .child(
                svg(ImageSrc::svg_markup(svg_markup))
                    .w(px(13.0))
                    .h(px(13.0))
                    .text_color(move || {
                        if is_active() {
                            theme().sidebar_accent_foreground
                        } else {
                            theme().muted_foreground
                        }
                    }),
            )
    };

    view()
        .p(px(2.0))
        .rounded(px(7.0))
        .bg(move || card_tone(0.04))
        .flex_row()
        .items_center()
        .gap(px(2.0))
        .window_drag(false)
        .child(tab_btn(
            crate::icons::LAPTOP_SVG,
            "Local workspaces",
            SidebarTab::Local,
            Box::new(move || active_tab.set(SidebarTab::Local)),
        ))
        .child(tab_btn(
            crate::icons::SERVER_SVG,
            "Remote machines",
            SidebarTab::Remote,
            Box::new(on_remote),
        ))
}

/// The ⌘0 cycle's dots (`CycleDots`): one per step, the accent one sliding
/// from the step it left to the step it is at. They show on each ⌘0 or
/// header click and fade a second later.
fn cycle_dots(shell: Shell) -> impl IntoElement {
    const DOT: f32 = 10.0;
    const GAP: f32 = 3.0;
    let shown = signal(false);
    let x = animated_value(0.0);
    let fade = animated_value(1.0);
    let last = std::rc::Rc::new(std::cell::Cell::new(None::<u8>));
    effect(move || {
        let tick = shell.collapse_tick.get();
        let step = untracked(|| shell.collapse.with(|c| c.cycle_step(&shell.strip())));
        let from = last.replace(Some(step));
        if tick == 0 {
            return;
        }
        // From the step it left, so the first press moves too.
        x.set(f32::from(from.unwrap_or(step)) * (DOT + GAP));
        let _ = x.spring(f32::from(step) * (DOT + GAP), Spring::default());
        fade.set(1.0);
        shown.set(true);
        // A later press restarts the clock: only the last one's timers act.
        set_timeout(std::time::Duration::from_millis(1000), move || {
            if shell.collapse_tick.get_untracked() == tick {
                let _ = fade.timing(0.0, 300.0, Easing::EaseOut);
            }
        });
        set_timeout(std::time::Duration::from_millis(1300), move || {
            if shell.collapse_tick.get_untracked() == tick {
                shown.set(false);
            }
        });
    });
    when(shown, move || {
        let dots = (0..4)
            .map(|_| {
                view()
                    .w(px(DOT))
                    .h(px(DOT))
                    .rounded_full()
                    .bg(move || {
                        let v = crate::theme::current().vars;
                        Hsla::from(rgb(crate::theme::mix(v.fg_muted, 0.6, v.bg)))
                    })
                    .into_element()
            })
            .collect::<Vec<_>>();
        view()
            .bind_opacity(&fade)
            .rounded_full()
            .px_1()
            .py(px(2.0))
            .bg(move || Hsla::from(rgb(crate::theme::current().vars.bg_surface)))
            .child(
                view()
                    .relative()
                    .flex_row()
                    .items_center()
                    .gap(px(GAP))
                    .h(px(DOT))
                    .children(dots)
                    .child(
                        view()
                            .absolute()
                            .top_0()
                            .left_0()
                            .w(px(DOT))
                            .h(px(DOT))
                            .rounded_full()
                            .bg(move || Hsla::from(rgb(crate::theme::current().vars.accent)))
                            .bind_translate_x(&x),
                    ),
            )
    })
}

fn strip(hub: Hub, live: Live, s: &Settings, c: &Collapse, chipped: &HashSet<String>, list: ElementRef) -> Vec<AnyElement> {
    let shell = hub.shell;
    let has = |path: &str| chipped.contains(path);
    let numbers: Vec<String> = numbered_rows(s, c, has).iter().map(|t| t.path.clone()).collect();
    let number = |tab: &Tab| numbers.iter().position(|p| *p == tab.path).map(|i| i + 2).filter(|n| *n <= 9);
    let mut out = Vec::new();

    let pinned: Vec<&Tab> = s.pinned.iter().filter(|t| !t.hidden).collect();
    if !pinned.is_empty() {
        let pinned_chips = pinned.iter().any(|t| has(&t.path));
        // Only what the collapse hid: a surviving row shows its own chips.
        let hidden: Vec<String> = pinned.iter().filter(|t| !c.pinned_shown(has(&t.path))).map(|t| t.path.clone()).collect();
        let locked = c.pinned_locked;
        out.push(section(
            "sidebar-chrome",
            list,
            if c.pinned_collapsed { "▸ Pinned" } else { "▾ Pinned" }.to_owned(),
            c.pinned_collapsed.then(|| summary(live, shell, hidden)),
            move || shell.change_collapse(|c| c.toggle_pinned(pinned_chips, true)),
            move || vec![lock_item(locked, move || shell.collapse.update(|c| c.pinned_locked = !c.pinned_locked))],
        ));
        out.extend(
            pinned
                .iter()
                .filter(|t| c.pinned_shown(has(&t.path)))
                .map(|t| row(hub, live, t, number(t), Item::Pinned(t.path.clone()), list)),
        );
    }
    let visible: Vec<Tab> = s.tabs.iter().filter(|t| !t.hidden).cloned().collect();
    let (groups, ungrouped) = bucket_by_group(&visible, &s.groups);
    // Empty groups too, so they can be dropped onto and removed.
    for bucket in groups {
        let name = bucket.name.clone();
        let home = group_home(s, &name);
        let has_chips = home.is_some_and(|h| has(&h.path)) || bucket.rows.iter().any(|t| has(&t.path));
        let has_home = home.is_some();
        let collapsed = c.group_step(&name) != Step::Open;
        // The session's terminals too: the strip draws no session row.
        let hidden: Vec<String> = bucket
            .rows
            .iter()
            .filter(|t| !c.row_shown(&name, has(&t.path)))
            .map(|t| t.path.clone())
            .chain(home.map(|h| h.path.clone()))
            .collect();
        let (press_name, menu_name, locked) = (name.clone(), name.clone(), c.is_locked(&name));
        let heading = section(
            "workspace-group",
            list,
            format!("{} {name}", if collapsed { "▸" } else { "▾" }),
            collapsed.then(|| summary(live, shell, hidden)),
            move || shell.change_collapse(|c| c.toggle_group(&press_name, has_chips, has_home, true)),
            move || {
                let (lock_name, remove_name) = (menu_name.clone(), menu_name.clone());
                vec![
                    lock_item(locked, move || shell.collapse.update(|c| c.toggle_group_lock(&lock_name))),
                    MenuItem::new("Remove Group…").destructive(true).on_select(move || request_remove_group(hub, remove_name.clone())),
                ]
            },
        );
        out.push(draggable(shell, heading, Item::Header(Some(name.clone()))));
        out.extend(bucket.rows.iter().filter(|t| c.row_shown(&name, has(&t.path))).map(|t| {
            let item = Item::Row { path: t.path.clone(), group: Some(name.clone()) };
            row(hub, live, t, number(t), item, list)
        }));
    }
    if !ungrouped.is_empty() {
        out.push(drag::slot(heading("Tabs"), Item::Header(None), None).into_element());
        out.extend(ungrouped.iter().map(|t| row(hub, live, t, number(t), Item::Row { path: t.path.clone(), group: None }, list)));
    }
    out
}

/// A collapsed heading's terminal badge (`StatusBadge`), for the terminals
/// of the rows it hides.
fn summary(live: Live, shell: Shell, paths: Vec<String>) -> AnyElement {
    // A memo: the badge (and its dots' phases) is made again when what it
    // shows changes, not on every poll of the terminals.
    let state = computed(move || live.summary(shell, &paths).map(|(_, status, waiting)| (status, waiting)));
    dynamic(move || {
        let (status, waiting) = state.get()?;
        let pulse = (status == "agent" || waiting).then_some(if waiting { WAITING_CYAN } else { PULSE });
        Some(pulsing(badge(move || status_color(&status, waiting), "›"), move || pulse))
    })
    .into_element()
}

/// What a drag of one card keeps between its events.
#[derive(Default)]
struct Held {
    /// The pointer's place (page y) when it went down, and how far it has
    /// moved since: the card's pan translation, which a pan reports only at
    /// its ends.
    down: f32,
    by: f32,
    /// The strip as measured a moment after the pan began: the rows aside
    /// of it slide out of the way meanwhile ([`drag::Session`]).
    session: Option<drag::Session>,
    /// A pan is going on (not yet let go).
    live: bool,
}

/// Makes `el` draggable up and down (a draggable card): it follows
/// the pointer while the rows it would pass slide out of the way, and where
/// it is let go decides where `item` lands ([`drag::drop_at`]); it settles
/// there, then the settings take the new order.
///
/// A pan reports only its start and end, and moves `dy` natively between
/// them. Where it is meanwhile comes from the touches of the pointer, which
/// the card hears as the platform reports them (on macOS each drag event,
/// `report(Move)` in `nsh-platform-macos`'s `input.rs`, in a pan too).
fn draggable(shell: Shell, el: AnyElement, item: Item) -> AnyElement {
    let dy = animated_value(0.0);
    // The pointer holds it (a little see-through), until it settles (over
    // the rows it passes).
    let held = signal(false);
    let lifted = signal(false);
    let state = Rc::new(RefCell::new(Held::default()));
    let (touch_state, start_state, end_state) = (state.clone(), state.clone(), state);
    let (started, dropped) = (item.clone(), item.clone());
    let wrapper = view()
        .pan_values(None, Some(&dy))
        .z_index(move || if lifted.get() { 10 } else { 0 })
        .opacity(move || if held.get() { 0.85_f32 } else { 1.0 })
        .on_touch(move |e: &TouchEvent| {
            let Some(p) = e.points.iter().find(|p| p.changed) else { return };
            let y = p.page.y.0;
            let mut h = touch_state.borrow_mut();
            match e.phase {
                TouchPhase::Start => {
                    h.down = y;
                    h.by = 0.0;
                }
                TouchPhase::Move => {
                    let by = y - h.down;
                    h.by = by;
                    if let Some(session) = h.session.as_mut() {
                        session.moved(by);
                    }
                }
                _ => {}
            }
        })
        .on_pan_start(move |_: &PanEvent| {
            held.set(true);
            lifted.set(true);
            {
                let mut h = start_state.borrow_mut();
                h.live = true;
                h.session = None;
            }
            let (state, item) = (start_state.clone(), started.clone());
            spawn(async move {
                let slots = drag::measure().await;
                let mut h = state.borrow_mut();
                if !h.live {
                    return;
                }
                h.session = drag::Session::start(slots, &item);
                let by = h.by;
                if let Some(session) = h.session.as_mut() {
                    session.moved(by);
                }
            });
        })
        .on_pan_end(move |e: &PanEvent| {
            held.set(false);
            let by = e.translation.y.0;
            let session = {
                let mut h = end_state.borrow_mut();
                h.live = false;
                h.session.take()
            };
            let item = dropped.clone();
            // Detached: a strip drawn again while the card settles (a
            // terminal's chip came or went) must not lose the drop.
            Owner::detached().run(|| {
                spawn(async move {
                    // Let go before the strip was measured: measure it now.
                    let session = match session {
                        Some(s) => Some(s),
                        None => drag::Session::start(drag::measure().await, &item),
                    };
                    let Some(mut session) = session else {
                        drag::settle(dy, 0.0).await;
                        lifted.try_set(false);
                        return;
                    };
                    let (drop, to) = session.release(by);
                    drag::settle(dy, to).await;
                    lifted.try_set(false);
                    let Some(drop) = drop else { return };
                    let key = match &item {
                        Item::Pinned(p) | Item::Row { path: p, .. } | Item::Header(Some(p)) => p.clone(),
                        Item::Header(None) => return,
                    };
                    let mut s = shell.settings.get_untracked();
                    if workspace::apply_drop(&mut s, &key, &drop) {
                        // The strip is drawn again at the order it showed.
                        shell.set_settings(s);
                    } else {
                        // Nothing to change after all: everything back.
                        session.cancel();
                        drag::settle(dy, 0.0).await;
                    }
                });
            });
        })
        .child(el);
    drag::slot(wrapper, item, Some(&dy)).into_element()
}

/// A section's heading: a click moves its collapse one step, the context
/// menu shows `menu` (locking it against ⌘0, removing a group). Hovered, it
/// takes the rows' hover background; its text sits where a plain heading's
/// does, and collapsed, the badge of what it hides sits at its end. ⌘⏎
/// labels it under `group`.
fn section(
    group: &'static str,
    list: ElementRef,
    label: String,
    badge: Option<AnyElement>,
    on_press: impl Fn() + Clone + 'static,
    menu: impl Fn() -> Vec<MenuItem> + 'static,
) -> AnyElement {
    let heading = view()
        .mx_2()
        .mt_2()
        .px_1()
        .py_1()
        .flex_row()
        .items_center()
        .rounded_md()
        .hover(|s| s.bg(move || theme().sidebar_accent.opacity(0.6)))
        .on_press(on_press.clone())
        .on_context_menu(move |_: &ContextMenuEvent| {
            let _ = popup_menu(menu());
        })
        .child(heading_text(label).flex_1())
        .when_some(badge, |v, b| v.child(b));
    hints::hint(heading, group, Opts::default(), Some(list), on_press).into_element()
}

fn lock_item(locked: bool, on_lock: impl Fn() + 'static) -> MenuItem {
    MenuItem::new(if locked { "Unlock" } else { "Lock" }).on_select(on_lock)
}

fn heading(label: impl Into<SharedString>) -> View {
    view().px_3().pt_3().pb_1().child(heading_text(label))
}

fn heading_text(label: impl Into<SharedString>) -> Text {
    text(label.into())
        .text_xs()
        .font_weight(FontWeight::SEMIBOLD)
        .number_of_lines(1)
        .text_color(move || theme().muted_foreground)
}

/// How far a tab card is lightened from the strip's background: every card
/// alike at rest (pinned and grouped too), lighter hovered, lightest active.
pub(crate) const CARD_REST: f32 = 0.07;
pub(crate) const CARD_HOVER: f32 = 0.11;
pub(crate) const CARD_ACTIVE: f32 = 0.16;

pub(crate) fn card_tone(amount: f32) -> Hsla {
    rgb(crate::theme::lighten(crate::theme::current().xterm.background, amount)).into()
}

/// One tab: its dot, its name, its ports, its ⌘N (× while hovered or
/// active), and under them the chips of its terminals and PR, all one card:
/// a click on it goes there (`cd <path> --absolute`), a right click opens its menu, a drag moves it; a
/// chip's own click shows its terminal.
fn row(hub: Hub, live: Live, tab: &Tab, number: Option<usize>, item: Item, list: ElementRef) -> AnyElement {
    let shell = hub.shell;
    let path = tab.path.clone();
    let pinned = matches!(item, Item::Pinned(_));
    let active = {
        let path = path.clone();
        move || shell.directory() == path
    };
    let hovered = signal(false);
    let show_close = {
        let active = active.clone();
        move || hovered.get() || active()
    };
    let (go_path, menu_path, dot_path, chips_path) = (path.clone(), path.clone(), path.clone(), path.clone());
    let accent = tab.color.as_deref().and_then(parse_hex);
    let hint_path = path.clone();
    let go = move || commands::submit(shell, format!("cd {hint_path} --absolute"));
    let card = view()
        .mx_2()
        .mb_1()
        .py(px(6.0))
        .rounded_md()
        .bg({
            let active = active.clone();
            move || card_tone(if active() { CARD_ACTIVE } else { CARD_REST })
        })
        .hover({
            let active = active.clone();
            move |s| s.bg(move || card_tone(if active() { CARD_ACTIVE } else { CARD_HOVER }))
        })
        .on_mouse_enter(move |_: &MouseEvent| hovered.set(true))
        .on_mouse_leave(move |_: &MouseEvent| hovered.set(false))
        .on_press(move || commands::submit(shell, format!("cd {go_path} --absolute")))
        .on_context_menu(move |_: &ContextMenuEvent| tab_menu(hub, menu_path.clone(), pinned))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .px_2()
                .h(px(20.0))
                .child(status_dot(shell, dot_path))
                .when_some(accent, |v, color| v.child(view().w(px(3.0)).h(px(14.0)).rounded_full().bg(color)))
                .child(
                    text(tab.name.clone())
                        .flex_1()
                        .text_sm()
                        .number_of_lines(1)
                        .text_color({
                            let active = active.clone();
                            move || if active() { theme().sidebar_accent_foreground } else { theme().sidebar_foreground }
                        }),
                )
                .when(tab.accept_remote, |v| {
                    v.child(
                        text("remote")
                            .px(px(5.0))
                            .py(px(1.0))
                            .rounded(px(4.0))
                            .text_size(px(9.5))
                            .font_weight(FontWeight::MEDIUM)
                            .bg(move || Hsla::from(rgb(crate::theme::current().vars.accent)).opacity(0.18))
                            .text_color(move || Hsla::from(rgb(crate::theme::current().vars.accent))),
                    )
                })
                .child(port_pill(live, path.clone()))
                .child(close_or_number(hub, path.clone(), number, show_close)),
        )
        .child(subtext(shell, tab, if accent.is_some() { 35.0 } else { 24.0 }))
        .child(chips(shell, live, chips_path, list));
    let card = hints::hint(card, "workspaces", Opts { primary: true, ..Opts::default() }, Some(list), go).into_element();
    draggable(shell, card, item)
}

/// The row's ⌘N, and over it the × that closes the row (asking as ⇧⌘X does), shown while the row is hovered or active.
/// Both stay mounted and trade opacity: swapping the × in
/// and out under the pointer lost the click to the row.
fn close_or_number(hub: Hub, path: String, number: Option<usize>, show_close: impl Fn() -> bool + Clone + 'static) -> impl IntoElement {
    let hide_number = show_close.clone();
    // At least the ×'s 18pt, wider when ⌘N needs it: a fixed 18 wrapped it.
    view()
        .relative()
        .min_w(px(18.0))
        .h(px(18.0))
        .flex_shrink(0.0)
        .items_center()
        .justify_center()
        .when_some(number, |v, n| {
            v.child(
                text(format!("⌘{n}"))
                    .text_xs()
                    .number_of_lines(1)
                    .text_color(move || theme().muted_foreground)
                    .opacity(move || if hide_number() { 0.0_f32 } else { 1.0 }),
            )
        })
        .child(
            view()
                .absolute()
                .top_0()
                .right_0()
                .w(px(18.0))
                .h(px(18.0))
                .items_center()
                .justify_center()
                .rounded(px(4.0))
                .opacity(move || if show_close() { 1.0_f32 } else { 0.0 })
                .hover(|s| s.bg(Hsla::from(rgb(0xffffff)).opacity(0.08)))
                .on_press(move || request_close_tab(hub, path.clone()))
                .child(text("×").text_size(px(14.0)).line_height(px(18.0)).text_color(move || theme().sidebar_foreground)),
        )
}

/// The row's listening ports (a port pill): the first, and how many
/// more; a click lists them to kill.
fn port_pill(live: Live, path: String) -> impl IntoElement {
    dynamic(move || {
        let ports = live.ports.with(|m| m.get(&path).cloned())?;
        let first = ports.first()?.clone();
        let label = if ports.len() > 1 { format!("{first}+{}", ports.len() - 1) } else { first };
        let pill = view()
            .flex_row()
            .items_center()
            .gap(px(4.0))
            .flex_shrink(0.0)
            .rounded_full()
            .pl(px(4.0))
            .pr(px(6.0))
            .py(px(2.0))
            .bg(Hsla::from(rgb(0x000000)).opacity(0.35))
            .on_press(move || port_menu(live, ports.clone()))
            .child(view().w(px(6.0)).h(px(6.0)).rounded_full().bg(rgb(0x22c55e)))
            .child(text(label).text_size(px(10.0)).line_height(px(12.0)).text_color(move || theme().muted_foreground));
        Some(pill)
    })
}

/// The port pill's menu: a click kills what listens on that port.
fn port_menu(live: Live, open: Vec<String>) {
    let items = open
        .into_iter()
        .map(|port| {
            MenuItem::new(format!("Kill port {port}")).on_select(move || {
                let port = port.clone();
                spawn(async move {
                    git::off_thread(move || ports::kill(&port)).await;
                    live.scan_ports();
                });
            })
        })
        .collect();
    let _ = popup_menu(items);
}

/// The dimmed line under a row's name (`renderRow`'s second line): its
/// repo, a worktree's mark, its branch when the name and repo don't
/// already say it, and how long ago its folder was made. `indent` lines it
/// up under the name.
fn subtext(shell: Shell, tab: &Tab, indent: f32) -> impl IntoElement {
    let (path, name) = (tab.path.clone(), tab.name.clone());
    // Birth time where the file system keeps one, else the last change.
    let created = std::fs::metadata(&path).ok().and_then(|m| m.created().or_else(|_| m.modified()).ok());
    let age = created.and_then(|t| t.elapsed().ok()).map(|d| format_age(d.as_millis() as u64));
    let faint = move || theme().muted_foreground.opacity(0.6);
    dynamic(move || {
        let status = shell.statuses.with(|m| m.get(&path).cloned());
        let repo = status.as_ref().and_then(|s| s.repo.clone());
        let worktree = status.as_ref().is_some_and(|s| s.worktree);
        let branch = status.as_ref().map(|s| s.branch.clone()).filter(|b| {
            !b.is_empty() && (worktree || (*b != name && Some(b) != repo.as_ref()))
        });
        if status.is_none() && age.is_none() {
            return None;
        }
        let small = |t: String| text(t).text_size(px(10.0)).line_height(px(14.0)).text_color(faint);
        let mut line = view().flex_row().items_center().gap(px(6.0)).min_w(px(0.0)).pl(px(indent)).pr_1().pb_1();
        if let Some(repo) = repo.clone() {
            line = line.child(small(repo).number_of_lines(1).flex_shrink(1.0).min_w(px(0.0)));
        }
        if branch.is_some() || worktree {
            line = line.child(small("·".into()).flex_shrink(0.0));
        }
        if worktree {
            line = line.child(text("⎇").text_size(px(10.0)).line_height(px(14.0)).flex_shrink(0.0).text_color(rgb(0xfbbf24)));
        }
        if let Some(branch) = branch.clone() {
            // The tail (`-1423`, `/fix`) stays whole; the head is what cuts.
            let (head, tail) = split_branch(&branch);
            line = line.child(
                view()
                    .flex_row()
                    .min_w(px(0.0))
                    .flex_shrink(100.0)
                    .child(small(head).number_of_lines(1).min_w(px(0.0)).flex_shrink(1.0))
                    .child(small(tail).flex_shrink(0.0)),
            );
        }
        if let Some(age) = age.clone() {
            let lead = if repo.is_some() || branch.is_some() || worktree { "· " } else { "" };
            line = line.child(small(format!("{lead}{age}")).flex_shrink(0.0));
        }
        Some(line)
    })
}

/// A branch as a head that may be cut and a tail kept whole (`splitBranch`):
/// from the last `-` or `/` when what follows is 3–16 characters.
fn split_branch(b: &str) -> (String, String) {
    match b.rfind(['-', '/']).filter(|i| *i > 0) {
        Some(i) if (3..=16).contains(&b[i..].chars().count()) => (b[..i].to_owned(), b[i..].to_owned()),
        _ => (b.to_owned(), String::new()),
    }
}

/// How long ago: `45s`, `12m`, `3h 5m`,
/// `2d 4h`, `5mo 9d`, `1y 2mo` (months of 30 days, years of 12 months).
pub(crate) fn format_age(ms: u64) -> String {
    let sec = ms / 1000;
    if sec < 60 {
        return format!("{sec}s");
    }
    let min = sec / 60;
    if min < 60 {
        return format!("{min}m");
    }
    let pair = |big: u64, a: &str, small: u64, b: &str| if small > 0 { format!("{big}{a} {small}{b}") } else { format!("{big}{a}") };
    let hr = min / 60;
    if hr < 24 {
        return pair(hr, "h", min % 60, "m");
    }
    let day = hr / 24;
    if day < 30 {
        return pair(day, "d", hr % 24, "h");
    }
    let mon = day / 30;
    if mon < 12 {
        return pair(mon, "mo", day % 30, "d");
    }
    pair(mon / 12, "y", mon % 12, "mo")
}

/// The dot left of the name (`BranchStatusIndicator`): red on a conflict,
/// green with a remote, amber without; filled when clean, a ring when
/// dirty; none outside git.
fn status_dot(shell: Shell, path: String) -> impl IntoElement {
    let status = move || shell.statuses.with(|m| m.get(&path).cloned());
    let color = {
        let status = status.clone();
        move || match status() {
            Some(s) if s.conflict => rgb(0xef4444),
            Some(s) if s.has_remote => rgb(0x22c55e),
            Some(_) => rgb(0xf59e0b),
            None => rgb(0x000000),
        }
    };
    let (fill, ring, shown) = (color.clone(), color, status.clone());
    view()
        .w(px(8.0))
        .h(px(8.0))
        .rounded_full()
        .border_2()
        .border_color(move || Hsla::from(ring()))
        .bg(move || {
            let c: Hsla = fill().into();
            if status().is_some_and(|s| s.dirty) { c.opacity(0.0) } else { c }
        })
        .opacity(move || if shown().is_some() { 1.0_f32 } else { 0.0 })
}

/// A chip per terminal and `/r` ACP agent tab open in `path`, led by its
/// status square (`TerminalChip`), then the PR chip; a chip's click shows it.
fn chips(shell: Shell, live: Live, path: String, list: ElementRef) -> impl IntoElement {
    let agent_path = path.clone();
    let pr_path = path.clone();
    let items = move || shell.terms_of(&path);
    let agent_items = move || shell.agents_of(&agent_path);
    // Inside the row's card (its 8pt margin), lined up under the name.
    view()
        .pl(px(22.0))
        .pr_2()
        .child(each(items, |t| t.id, move |term, _| {
            let id = term.get_untracked().id;
            let cwd = term.get_untracked().cwd;
            // Shown in its column (a chip dot is the active column's).
            let shown = move || shell.shown(&cwd) == Some(id);
            let go = term.get_untracked().cwd;
            let open = move || {
                shell.show(id);
                commands::submit(shell, format!("cd {go} --absolute"));
            };
            let info = move || live.terms.with(|m| m.get(&id).cloned()).unwrap_or_default();
            // Its label shrinks and ends in "…" in the card, as the repo line
            // above it does: unshrinkable, a long title runs past the card.
            let chip = view()
                .flex_row()
                .items_center()
                .gap_1()
                .h(px(20.0))
                .min_w(px(0.0))
                .on_press(open.clone())
                .child(pulsing(
                    badge(
                        move || {
                            let i = info();
                            status_color(&i.status, i.needs_input)
                        },
                        "›",
                    ),
                    move || {
                        let i = info();
                        (i.status == "agent" || i.needs_input).then_some(if i.needs_input { WAITING_CYAN } else { PULSE })
                    },
                ))
                .child(
                    // Its title and what its agent says; else what it is doing.
                    text(move || {
                        let (t, i) = (term.get(), info());
                        let shown = chip_label(&t.title, &i.label);
                        if !shown.is_empty() {
                            shown
                        } else if i.status == "agent" {
                            format!("{} working", i.agent.as_deref().unwrap_or("agent"))
                        } else if i.status == "working" {
                            "working".into()
                        } else {
                            "idle".into()
                        }
                    })
                    .text_xs()
                    .number_of_lines(1)
                    .flex_shrink(1.0)
                    .min_w(px(0.0))
                    .text_color(move || if shown() { theme().sidebar_foreground } else { theme().muted_foreground }),
                );
            hints::hint(chip, "workspaces", Opts::default(), Some(list), open)
        }))
        .child(each(agent_items, |a| a.id, move |agent, _| {
            let id = agent.get_untracked().id;
            let cwd = agent.get_untracked().cwd;
            let shown = move || shell.shown(&cwd) == Some(id);
            let go = agent.get_untracked().cwd;
            let open = move || {
                shell.show(id);
                commands::submit(shell, format!("cd {go} --absolute"));
            };
            let chip = view()
                .flex_row()
                .items_center()
                .gap_1()
                .h(px(20.0))
                .min_w(px(0.0))
                .on_press(open.clone())
                .child(pulsing(
                    badge(move || agent_status_color(agent.get().status), "◈"),
                    move || agent_pulse_color(agent.get().status),
                ))
                .child(
                    text(move || agent_chip_label(&agent.get()))
                        .text_xs()
                        .number_of_lines(1)
                        .flex_shrink(1.0)
                        .min_w(px(0.0))
                        .text_color(move || if shown() { theme().sidebar_foreground } else { theme().muted_foreground }),
                );
            hints::hint(chip, "workspaces", Opts::default(), Some(list), open)
        }))
        .child(pr_chip(live, pr_path))
}

/// The workspace's open PR (`renderPr`): its checks' color, number and
/// title. Only shown: a PR has no tab to go to.
fn pr_chip(live: Live, path: String) -> impl IntoElement {
    dynamic(move || {
        let pr = live.prs.with(|m| m.get(&path).and_then(|(_, pr)| pr.clone()))?;
        let color = match pr.badge() {
            Badge::Failed => crate::theme::current().vars.error,
            Badge::Running => 0xe5c07b,
            Badge::Approved => 0x3fb950,
            Badge::Idle => 0x238636,
        };
        let chip = view()
            .flex_row()
            .items_center()
            .gap_1()
            .h(px(20.0))
            .min_w(px(0.0))
            .child(badge(move || rgb(color).into(), "#"))
            .child(
                text(format!("#{} {}", pr.number, pr.title))
                    .text_xs()
                    .number_of_lines(1)
                    .flex_shrink(1.0)
                    .min_w(px(0.0))
                    .text_color(move || theme().muted_foreground),
            );
        Some(chip)
    })
}

/// Copyable git identifiers for a workspace tab: its checked-out branch name
/// (excluding detached HEAD) and, for a linked worktree, its worktree name
/// when it differs from the branch name (or when HEAD is detached).
fn tab_copy_names(path: &str, status: Option<&git::BranchStatus>) -> (Option<String>, Option<String>) {
    let branch = status
        .map(|s| s.branch.trim())
        .filter(|b| !b.is_empty() && *b != "(detached)")
        .map(str::to_owned);
    let is_worktree = status.map(|s| s.worktree).unwrap_or_else(|| Path::new(path).join(".git").is_file());
    let worktree = is_worktree
        .then(|| worktree_name(path, status.and_then(|s| s.repo.as_deref())))
        .flatten()
        .filter(|wt| branch.as_deref() != Some(wt.as_str()));
    (branch, worktree)
}

/// The name of a linked worktree at `path`: its path relative to
/// `/.worktrees/<repo>/` when under Rivet's worktree root, else its directory
/// leaf name.
fn worktree_name(path: &str, repo: Option<&str>) -> Option<String> {
    let normalized = crate::settings::normalize_tab_path(path);
    if let Some(repo) = repo.filter(|r| !r.is_empty()) {
        let marker = format!("/.worktrees/{repo}/");
        if let Some((_, rel)) = normalized.split_once(&marker) {
            let rel = rel.trim_matches('/');
            if !rel.is_empty() {
                return Some(rel.to_owned());
            }
        }
    }
    Path::new(normalized)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|n| !n.is_empty())
        .map(str::to_owned)
}

/// The right-click menu (Pin / Unpin, Hide, Copy Branch/Worktree Name) plus
/// the ⌘; overlay's moves and group cycling, applied to the clicked tab, and
/// Close.
fn tab_menu(hub: Hub, path: String, pinned: bool) {
    let shell = hub.shell;
    let mut at = shell.settings.get_untracked();
    at.directory = path.clone();
    let act = move |action: Action| {
        let path = path.clone();
        move || {
            let mut at = shell.settings.get_untracked();
            at.directory = path.clone();
            let (tabs, pinned) = workspace::apply(&at, action);
            shell.update_settings(|s| {
                s.tabs = tabs;
                s.pinned = pinned;
            });
        }
    };
    let close_path = at.directory.clone();
    let remote_path = at.directory.clone();
    let accepts_remote = at.accepts_remote(&remote_path);
    let status = shell.statuses.with_untracked(|m| m.get(&at.directory).cloned());
    let (branch, worktree) = tab_copy_names(&at.directory, status.as_ref());
    let mut items = vec![
        MenuItem::new(if pinned { "Unpin" } else { "Pin" }).on_select(act(Action::Pin)),
        MenuItem::new("Hide").on_select(act(Action::Hide)),
        MenuItem::new(if accepts_remote { "Disable Remote Access" } else { "Accept Remote" }).on_select(move || {
            let p = remote_path.clone();
            shell.update_settings(|s| {
                s.set_tab_accept_remote(&p, !accepts_remote);
            });
        }),
    ];
    if branch.is_some() || worktree.is_some() {
        items.push(MenuItem::separator());
        if let Some(branch) = branch {
            items.push(MenuItem::new("Copy Branch Name").on_select(move || set_clipboard(branch.clone())));
        }
        if let Some(worktree) = worktree {
            items.push(MenuItem::new("Copy Worktree Name").on_select(move || set_clipboard(worktree.clone())));
        }
    }
    items.extend([
        MenuItem::separator(),
        MenuItem::new("Move Up")
            .disabled(!workspace::is_available(&at, Action::MoveUp))
            .on_select(act(Action::MoveUp)),
        MenuItem::new("Move Down")
            .disabled(!workspace::is_available(&at, Action::MoveDown))
            .on_select(act(Action::MoveDown)),
        MenuItem::new("Next Group")
            .disabled(!workspace::is_available(&at, Action::Group))
            .on_select(act(Action::Group)),
        MenuItem::separator(),
        MenuItem::new("Close…").on_select(move || request_close_tab(hub, close_path.clone())),
    ]);
    let _ = popup_menu(items);
}

/// The close-tab choice in the palette: `a` closes
/// the tab, kills its terminals and deletes its worktree and branch; `s`
/// closes the tab and keeps its files and terminals; `d` cancels.
pub fn request_close_tab(hub: Hub, path: String) {
    let shell = hub.shell;
    let name = shell.settings.with_untracked(|s| {
        s.pinned.iter().chain(&s.tabs).find(|t| t.path == path).map(|t| t.name.clone())
    });
    let Some(name) = name else { return };
    let option = |key: &str, label: &str, hint: &str, tone: &str| ChoiceOption {
        key: key.into(),
        label: label.into(),
        hint: Some(hint.into()),
        tone: Some(tone.into()),
    };
    hub.ask_choice(
        "Close tab".into(),
        Some(name),
        vec![
            option("a", "Close all", "Close the tab, its files & terminals, and delete its worktree & branch", "var(--theme-error)"),
            option("s", "Close tab", "Remove the tab but keep its files & terminals", "var(--theme-accent)"),
            option("d", "Cancel", "Keep the tab", "var(--theme-fg-muted)"),
        ],
        move |key| match key.as_deref() {
            Some("a") => close_tab_all(shell, path),
            Some("s") => drop_tab(shell, &path),
            _ => {}
        },
    );
}

fn remove_group_hint(tabs: usize, has_home: bool, memories: usize, notes: usize) -> String {
    let count = |n: usize, one: &str, many: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {many}") };
    let mut parts = Vec::new();
    if tabs > 0 {
        parts.push(format!("ungroup its {}", count(tabs, "tab", "tabs")));
    }
    if has_home {
        parts.push("close its home (the worktree stays)".to_owned());
    }
    match (memories > 0, notes > 0) {
        (true, true) => parts.push(format!("delete its {} and {}", count(memories, "memory", "memories"), count(notes, "note", "notes"))),
        (true, false) => parts.push(format!("delete its {}", count(memories, "memory", "memories"))),
        (false, true) => parts.push(format!("delete its {}", count(notes, "note", "notes"))),
        (false, false) => {}
    }
    if parts.is_empty() { "It has no tabs, notes or memories".to_owned() } else { format!("Remove it, {}", parts.join(", ")) }
}

fn remove_group_worktrees_hint(
    worktree_tabs: usize,
    other_tabs: usize,
    home_is_worktree: bool,
    has_non_worktree_home: bool,
    memories: usize,
    notes: usize,
) -> String {
    let count = |n: usize, one: &str, many: &str| if n == 1 { format!("1 {one}") } else { format!("{n} {many}") };
    let mut parts = Vec::new();
    let total_worktrees = worktree_tabs + usize::from(home_is_worktree);
    if worktree_tabs == 0 && home_is_worktree {
        parts.push("close & delete its home worktree & branch".to_owned());
    } else if total_worktrees == 1 {
        parts.push("close & delete its 1 worktree & branch".to_owned());
    } else if total_worktrees > 1 {
        parts.push(format!("close & delete its {total_worktrees} worktrees & branches"));
    }
    if other_tabs > 0 {
        parts.push(format!("ungroup its {}", count(other_tabs, "other tab", "other tabs")));
    }
    if has_non_worktree_home {
        parts.push("close its home".to_owned());
    }
    match (memories > 0, notes > 0) {
        (true, true) => parts.push(format!("delete its {} and {}", count(memories, "memory", "memories"), count(notes, "note", "notes"))),
        (true, false) => parts.push(format!("delete its {}", count(memories, "memory", "memories"))),
        (false, true) => parts.push(format!("delete its {}", count(notes, "note", "notes"))),
        (false, false) => {}
    }
    format!("Remove it, {}", parts.join(", "))
}

#[derive(Clone)]
struct WorktreeTarget {
    tab: Tab,
    pinned: bool,
}

fn is_worktree_hint(statuses: &HashMap<String, git::BranchStatus>, path: &str) -> bool {
    statuses.get(path).map(|s| s.worktree).unwrap_or_else(|| Path::new(path).join(".git").is_file())
}

fn is_same_or_inside(dir: &str, root: &str) -> bool {
    let dir = crate::settings::normalize_tab_path(dir);
    let root = crate::settings::normalize_tab_path(root);
    dir == root || dir.strip_prefix(root).is_some_and(|rest| rest.starts_with('/'))
}

/// Removes a linked git worktree and its checked-out branch (if any).
/// Returns `Ok(true)` if the worktree was deleted (or already absent),
/// `Ok(false)` if `path` is not a linked worktree, or `Err` on git failure.
fn delete_worktree(path: &str) -> git::Result<bool> {
    if !Path::new(path).exists() {
        return Ok(true);
    }
    let Ok(ctx) = git::worktree_context(path) else {
        return Ok(false);
    };
    if !ctx.is_worktree {
        return Ok(false);
    }
    let branch = git::show_current_branch(path)?;
    if branch.is_empty() {
        if git::git(&["worktree", "remove", "--force", path], &ctx.main_repo_path).is_err() {
            git::git(&["worktree", "prune"], &ctx.main_repo_path)?;
        }
        Ok(true)
    } else {
        git::delete_worktree_and_branch(&ctx.main_repo_path, path, &branch)?;
        Ok(true)
    }
}

/// Asks, then removes group `name`: optionally closing its worktree tabs and
/// deleting all worktrees (including its home) and branches within the group,
/// or only removing the group so its tabs stay ungrouped and worktrees stay on
/// disk. Its memories and group notes are deleted either way.
fn request_remove_group(hub: Hub, name: String) {
    let shell = hub.shell;
    let statuses = shell.statuses.get_untracked();
    let (home, mem_dir, notes_dir, tabs, worktree_targets, worktree_tabs, home_is_worktree) = shell.settings.with_untracked(|s| {
        let home_tab = group_home(s, &name).cloned();
        let home_is_worktree = home_tab.as_ref().is_some_and(|h| is_worktree_hint(&statuses, &h.path));
        let mut seen = HashSet::new();
        let mut targets = Vec::new();
        let mut tabs = 0usize;
        let mut worktree_tabs = 0usize;
        for (tab, pinned) in s.tabs.iter().map(|t| (t, false)).chain(s.pinned.iter().map(|t| (t, true))) {
            if tab.home || tab.group.as_deref() != Some(name.as_str()) {
                continue;
            }
            tabs += 1;
            if is_worktree_hint(&statuses, &tab.path) {
                worktree_tabs += 1;
                if seen.insert(tab.path.clone()) {
                    targets.push(WorktreeTarget { tab: tab.clone(), pinned });
                }
            }
        }
        if let Some(h) = &home_tab
            && home_is_worktree
            && seen.insert(h.path.clone())
        {
            targets.push(WorktreeTarget { tab: h.clone(), pinned: false });
        }
        (
            home_tab.map(|t| t.path),
            notes::memories_dir(s, &name),
            notes::group_notes_dir(s, &name),
            tabs,
            targets,
            worktree_tabs,
            home_is_worktree,
        )
    });
    let memories = mem_dir.as_deref().map_or(0, |d| notes::md_files(d).len());
    let group_notes = notes_dir.as_deref().map_or(0, |d| notes::md_files(d).len());
    let hint = remove_group_hint(tabs, home.is_some(), memories, group_notes);
    let has_worktrees = !worktree_targets.is_empty();
    let option = |key: &str, label: &str, hint: &str, tone: &str| ChoiceOption {
        key: key.into(),
        label: label.into(),
        hint: Some(hint.into()),
        tone: Some(tone.into()),
    };
    let options = if has_worktrees {
        let worktrees_hint = remove_group_worktrees_hint(
            worktree_tabs,
            tabs.saturating_sub(worktree_tabs),
            home_is_worktree,
            home.is_some() && !home_is_worktree,
            memories,
            group_notes,
        );
        vec![
            option("a", "Remove group & worktrees", &worktrees_hint, "var(--theme-error)"),
            option("s", "Remove group", &hint, "var(--theme-accent)"),
            option("d", "Cancel", "Keep the group", "var(--theme-fg-muted)"),
        ]
    } else {
        vec![
            option("a", "Remove group", &hint, "var(--theme-error)"),
            option("d", "Cancel", "Keep the group", "var(--theme-fg-muted)"),
        ]
    };
    hub.ask_choice(
        "Remove group".into(),
        Some(name.clone()),
        options,
        move |key| {
            let delete_worktrees = match (has_worktrees, key.as_deref()) {
                (true, Some("a")) => true,
                (true, Some("s")) | (false, Some("a")) => false,
                _ => return,
            };
            let mut to_delete = Vec::new();
            if delete_worktrees {
                let mut new_dir = None;
                shell.update_settings(|s| {
                    to_delete = worktree_targets
                        .iter()
                        .filter(|wt| {
                            let list = if wt.pinned { &s.pinned } else { &s.tabs };
                            list.iter().any(|t| t.path == wt.tab.path && t.group.as_deref() == Some(name.as_str()))
                        })
                        .cloned()
                        .collect();
                    let drop_paths: Vec<String> = to_delete.iter().map(|wt| wt.tab.path.clone()).collect();
                    s.remove_group_dropping(&name, &drop_paths);
                    if drop_paths.iter().any(|p| is_same_or_inside(&s.directory, p)) {
                        let fallback = workspace::flat_visible(s)
                            .first()
                            .map(|t| t.path.clone())
                            .filter(|p| !p.is_empty())
                            .unwrap_or_else(|| s.home.clone());
                        if !fallback.is_empty() && fallback != s.directory {
                            s.directory = fallback.clone();
                            new_dir = Some(fallback);
                        }
                    }
                });
                if let Some(dir) = new_dir {
                    shell.refresh_status(dir);
                }
                for wt in &to_delete {
                    for id in shell.tabs_of(&wt.tab.path) {
                        shell.close_tab(id);
                    }
                }
            } else {
                shell.update_settings(|s| s.remove_group(&name));
            }
            if let Some(home) = home {
                group_memory::clear_home(&home);
            }
            if let Some(folder) = mem_dir.as_deref().and_then(std::path::Path::parent)
                && let Err(e) = std::fs::remove_dir_all(folder)
                && e.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("rivet: group {name}: notes and memories not deleted: {e}");
            }
            notes::refresh();
            if !to_delete.is_empty() {
                let group_name = name.clone();
                spawn(async move {
                    let paths: Vec<String> = to_delete.iter().map(|wt| wt.tab.path.clone()).collect();
                    let outcomes = git::off_thread(move || {
                        paths.into_iter().map(|p| {
                            let res = delete_worktree(&p);
                            (p, res)
                        }).collect::<Vec<_>>()
                    })
                    .await;
                    let mut restore = Vec::new();
                    for (wt, (path, outcome)) in to_delete.into_iter().zip(outcomes) {
                        match outcome {
                            Ok(true) => {}
                            Ok(false) => {
                                if !wt.tab.home {
                                    restore.push(wt);
                                }
                            }
                            Err(e) => {
                                eprintln!("rivet: remove group {group_name}: worktree delete failed for {path}: {e}");
                                if !wt.tab.home {
                                    restore.push(wt);
                                }
                            }
                        }
                        shell.refresh_status(path);
                    }
                    if !restore.is_empty() {
                        shell.update_settings(|s| {
                            for mut wt in restore {
                                wt.tab.group = None;
                                let list = if wt.pinned { &mut s.pinned } else { &mut s.tabs };
                                if !list.iter().any(|t| t.path == wt.tab.path) {
                                    list.push(wt.tab);
                                }
                            }
                        });
                    }
                });
            }
        },
    );
}

fn drop_tab(shell: Shell, path: &str) {
    shell.update_settings(|s| {
        s.tabs.retain(|t| t.path != path);
        s.pinned.retain(|t| t.path != path);
    });
}

/// `closeTabAll` + `deleteTabWorktree`: the tab and its columns' tabs go,
/// then a worktree's checkout and branch; a failed delete puts the tab
/// back.
fn close_tab_all(shell: Shell, path: String) {
    let removed = shell.settings.with_untracked(|s| (s.tabs.clone(), s.pinned.clone()));
    drop_tab(shell, &path);
    for id in shell.tabs_of(&path) {
        shell.close_tab(id);
    }
    spawn(async move {
        let at = path.clone();
        let deleted = git::off_thread(move || -> git::Result<()> {
            let Ok(ctx) = git::worktree_context(&at) else { return Ok(()) };
            if !ctx.is_worktree {
                return Ok(());
            }
            let branch = git::current_branch(&at)?;
            git::delete_worktree_and_branch(&ctx.main_repo_path, &at, &branch)
        })
        .await;
        if let Err(e) = deleted {
            eprintln!("rivet: close all: worktree delete failed: {e}");
            shell.update_settings(|s| (s.tabs, s.pinned) = removed);
        }
        shell.refresh_status(path);
    });
}

/// A terminal chip's text: its title, then what its agent's label adds. The
/// label (`session title · last prompt`) repeats the session title omp ends
/// the terminal's title with (`π > title`), so that part goes; a prompt that
/// merely appears inside the title stays.
fn chip_label(title: &str, label: &str) -> String {
    let title = title.trim();
    let mut parts: Vec<&str> = vec![title];
    parts.extend(label.split(" · ").map(str::trim).filter(|p| !title.ends_with(p)));
    parts.retain(|p| !p.is_empty());
    crate::paths::tilde(&parts.join(" · "))
}

/// Label for a `/r` ACP agent workspace chip, mirroring `omp` terminal chips:
/// `<title/agent> · <latest prompt>` (or live status when no prompt has been
/// sent yet).
fn agent_chip_label(agent: &AgentTab) -> String {
    let prompt = agent.prompt.as_deref().unwrap_or("");
    let base = chip_label(&agent.label, prompt);
    if !prompt.trim().is_empty() {
        return base;
    }
    let suffix = match agent.status {
        AgentStatus::Starting => Some("starting"),
        AgentStatus::Running => Some("working"),
        AgentStatus::Permission => Some("waiting"),
        AgentStatus::Exited => Some("exited"),
        AgentStatus::Idle => None,
    };
    match (base.is_empty(), suffix) {
        (true, Some(s)) => s.to_owned(),
        (true, None) => "idle".to_owned(),
        (false, Some(s)) => format!("{base} · {s}"),
        (false, None) => base,
    }
}

/// The strip's foot: the current directory's `branch · repo`, and at its
/// right the lines its branch changed ([`loc_badge`]).
fn footer(shell: Shell) -> impl IntoElement {
    let counts = loc_counts(shell);
    view()
        .flex_row()
        .items_center()
        .gap_2()
        .px_3()
        .py_2()
        .child(
            text(move || {
                let dir = shell.directory();
                if let Some((host, remote_path)) = crate::acpd::parse_remote_workspace_key(&dir) {
                    return format!("{host} · {remote_path}");
                }
                match shell.statuses.with(|m| m.get(&dir).cloned()) {
                    Some(s) => format!("{} · {}", s.branch, s.repo.unwrap_or_default()),
                    None => crate::paths::tilde(&dir),
                }
            })
            .flex_1()
            .text_xs()
            .number_of_lines(1)
            .text_color(move || theme().muted_foreground),
        )
        .child({
            // `Some(None)` while the directory's first count runs; a memo, so
            // the spinner isn't made again on every status read.
            let shown = computed(move || {
                let dir = shell.directory();
                shell.statuses.with(|m| m.contains_key(&dir)).then(|| {
                    counts.with(|c| c.as_ref().filter(|(d, _)| *d == dir).map(|(_, loc)| loc.clone()))
                })
            });
            dynamic(move || shown.get().and_then(loc_badge))
        })
}

/// How often the footer looks for a new directory or branch to count and
/// at whether the watcher saw a change (a flag; no git), and how often it
/// looks at the working tree and HEAD when the directory couldn't be
/// watched.
const LOC_TICK: Duration = Duration::from_millis(250);
const LOC_POLL: Duration = Duration::from_secs(2);

/// The current directory's footer git metrics: changed lines and unpushed
/// commit count.
#[derive(Debug, Clone, PartialEq)]
struct FooterStats {
    loc: git::Loc,
    unpushed: u32,
}

/// The current directory's line counts (`useGitStatus`' `locStats`) and
/// unpushed commit count, with the directory they were counted for. Counted
/// again when the directory or its branch changes, and when its working tree,
/// HEAD, or refs do: a file watcher ([`watch`]) flags each change, looked at
/// every [`LOC_TICK`]; a directory it can't watch is looked at every
/// [`LOC_POLL`] instead. A directory that isn't a repo is never counted. The
/// counts of the directory left stay until the new one's land, which the
/// footer shows as counting.
fn loc_counts(shell: Shell) -> Signal<Option<(String, FooterStats)>> {
    let counts = signal(None::<(String, FooterStats)>);
    let task = spawn(async move {
        // The directory, its branch, what its tree and HEAD looked like, and
        // how many commits were unpushed at the last count.
        let mut seen: Option<(String, String, String, u32)> = None;
        let mut looked: Option<Instant> = None;
        // The directory watched, and its watcher (none when watching failed).
        let mut watching: Option<(String, Option<notify::RecommendedWatcher>)> = None;
        let changed = Arc::new(AtomicBool::new(false));
        loop {
            let dir = shell.directory_untracked();
            if let Some(branch) = shell.statuses.with_untracked(|m| m.get(&dir).map(|s| s.branch.clone())) {
                if watching.as_ref().is_none_or(|(d, _)| *d != dir) {
                    drop(watching.take());
                    let (at, flag) = (dir.clone(), changed.clone());
                    watching = Some((dir.clone(), git::off_thread(move || watch(&at, flag)).await));
                }
                let watched = watching.as_ref().is_some_and(|(_, w)| w.is_some());
                let moved = seen.as_ref().is_none_or(|(d, b, _, _)| *d != dir || *b != branch);
                let touched = changed.swap(false, Ordering::Relaxed);
                if moved || touched || (!watched && looked.is_none_or(|t| t.elapsed() >= LOC_POLL)) {
                    looked = Some(Instant::now());
                    let at = dir.clone();
                    let (print, unpushed) = git::off_thread(move || {
                        let head = git::git(&["rev-parse", "HEAD"], &at).unwrap_or_default();
                        let unpushed = git::unpushed_commits(&at);
                        (changes::fingerprint(&at) + &head, unpushed)
                    })
                    .await;
                    let now = Some((dir.clone(), branch, print, unpushed));
                    if now != seen {
                        seen = now;
                        let at = dir.clone();
                        let loc = git::off_thread(move || git::loc_stats(&at)).await;
                        counts.set(Some((dir, FooterStats { loc, unpushed })));
                    }
                }
            }
            timer(LOC_TICK).await;
        }
    });
    cleanup(move || task.cancel());
    counts
}

/// Watches `dir` and everything under it, and its git directories where
/// they live elsewhere (a linked worktree's), raising `changed` on each
/// event that can move its line counts: anything in the working tree, and
/// in a git directory the index, HEAD and refs (a stage, commit or
/// checkout). The rest of git's files and reads are left out, so the
/// counting's own git calls don't keep raising it. None when the watch
/// can't be set up.
fn watch(dir: &str, changed: Arc<AtomicBool>) -> Option<notify::RecommendedWatcher> {
    use notify::Watcher;
    let counts = |path: &Path| {
        let mut parts = path.components().map(|c| c.as_os_str());
        if !parts.by_ref().any(|p| p == ".git") {
            return true;
        }
        let named = path.file_name().is_some_and(|n| n == "index" || n == "HEAD" || n == "packed-refs");
        named || parts.any(|p| p == "refs")
    };
    let mut watcher = notify::recommended_watcher(move |event: notify::Result<notify::Event>| {
        let Ok(event) = event else { return };
        if event.need_rescan() || (!event.kind.is_access() && (event.paths.is_empty() || event.paths.iter().any(|p| counts(p)))) {
            changed.store(true, Ordering::Relaxed);
        }
    })
    .ok()?;
    let root = Path::new(dir);
    watcher.watch(root, notify::RecursiveMode::Recursive).ok()?;
    let git_dirs = git::git(&["rev-parse", "--path-format=absolute", "--git-dir", "--git-common-dir"], dir).unwrap_or_default();
    for git_dir in git_dirs.lines().map(Path::new).filter(|d| !d.starts_with(root)) {
        watcher.watch(git_dir, notify::RecursiveMode::Recursive).ok()?;
    }
    Some(watcher)
}

fn loc_tooltip(loc: &git::Loc, unpushed: u32) -> String {
    let mut parts = Vec::new();
    if !loc.is_empty() {
        let (_, both) = loc.lead();
        let (c, u) = (loc.committed, loc.uncommitted);
        let base = loc.base.as_deref().unwrap_or_default();
        parts.push(match (both, c != (0, 0)) {
            (true, _) => format!("Since {base}: +{} / -{} · Uncommitted: +{} / -{}", c.0, c.1, u.0, u.1),
            (false, true) => format!("+{} / -{} since {base}", c.0, c.1),
            (false, false) => format!("Uncommitted: +{} / -{}", u.0, u.1),
        });
    }
    match unpushed {
        0 => {}
        1 => parts.push("1 unpushed commit".into()),
        n => parts.push(format!("{n} unpushed commits")),
    }
    parts.join(" · ")
}

/// `SidebarFooter`'s line count: an optional red dot when there are unpushed
/// commits, followed by `+added / -deleted` since the branch's base, the
/// uncommitted in parentheses after each when there are both, else only the
/// uncommitted; nothing when no line changed and nothing is unpushed, a
/// spinner (`None`) while counting.
fn loc_badge(stats: Option<FooterStats>) -> Option<AnyElement> {
    let v = crate::theme::current().vars;
    let Some(FooterStats { loc, unpushed }) = stats else {
        return Some(spinner(v.fg_faint, v.fg_muted).tooltip(crate::pr_bar::tip("Counting changed lines…")).into_element());
    };
    if loc.is_empty() && unpushed == 0 {
        return None;
    }
    let tip = loc_tooltip(&loc, unpushed);
    let mut row = view().flex_row().items_center().gap_1().flex_shrink(0.0);
    if unpushed > 0 {
        let mut dot = view().w(px(6.0)).h(px(6.0)).rounded_full().flex_shrink(0.0).bg(rgb(v.error));
        if !loc.is_empty() {
            dot = dot.mr(px(2.0));
        }
        row = row.child(dot);
    }
    if !loc.is_empty() {
        let ((main_add, main_del), both) = loc.lead();
        let u = loc.uncommitted;
        let num = |t: String, c: u32| text(t).font_family("ui-monospace").text_size(px(12.0)).tabular_nums().text_color(rgb(c));
        row = row.child(num(format!("+{main_add}"), v.success));
        if both {
            row = row.child(num(format!("(+{})", u.0), v.fg_faint));
        }
        row = row.child(num("/".into(), v.fg_faint)).child(num(format!("-{main_del}"), v.error));
        if both {
            row = row.child(num(format!("(-{})", u.1), v.fg_faint));
        }
    }
    Some(row.tooltip(crate::pr_bar::tip(&tip)).into_element())
}

/// `SpinnerIcon` with `animate-spin`: a ring, one quarter bright, turning
/// once a second until it goes.
pub(crate) fn spinner(ring: u32, quarter: u32) -> View {
    let angle = animated_value(0.0);
    let spin = Animation::timing(&angle, 360.0, Timing::new(1000.0, Easing::Linear)).looped(None);
    let _ = spin.start();
    cleanup(move || spin.stop());
    view()
        .w(px(12.0))
        .h(px(12.0))
        .flex_shrink(0.0)
        .rounded_full()
        .border_2()
        .border_color(rgb(ring))
        .border_t_color(rgb(quarter))
        .bind_rotate(&angle)
}

fn parse_hex(s: &str) -> Option<Rgba> {
    let hex = s.strip_prefix('#')?;
    (hex.len() == 6).then(|| u32::from_str_radix(hex, 16).ok().map(rgb)).flatten()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_ring_circles_a_12pt_square() {
        let dots = ring(12.0, 12.0, 3.0);
        // Three on each corner's arc, one on the middle of each side.
        assert_eq!(dots.len(), 16);
        // Every dot's middle is `GAP` out from the rounded square's edge.
        for (x, y) in dots {
            let (cx, cy) = (x + DOT / 2.0 - 6.0, y + DOT / 2.0 - 6.0);
            let outside = (cx.abs() - 3.0).max(0.0).hypot((cy.abs() - 3.0).max(0.0)) - 3.0;
            assert!((outside - GAP).abs() < 0.01, "({cx}, {cy}) is {outside} out");
        }
    }

    #[test]
    fn a_chip_shows_the_session_title_once() {
        let title = "π > 🐚 NSH: Fix strip layout";
        assert_eq!(chip_label(title, "🐚 NSH: Fix strip layout · fix the overflow"), "π > 🐚 NSH: Fix strip layout · fix the overflow");
        assert_eq!(chip_label(title, "🐚 NSH: Fix strip layout"), title);
        assert_eq!(chip_label("", "a · b"), "a · b");
        assert_eq!(chip_label("zsh", ""), "zsh");
        assert_eq!(chip_label("π > fix the build", "fix the build · fix"), "π > fix the build · fix");
        assert_eq!(chip_label("", ""), "");
    }

    #[test]
    fn remove_group_hint_names_both_memories_and_notes() {
        assert_eq!(remove_group_hint(0, false, 0, 0), "It has no tabs, notes or memories");
        assert_eq!(remove_group_hint(2, false, 1, 0), "Remove it, ungroup its 2 tabs, delete its 1 memory");
        assert_eq!(remove_group_hint(0, true, 0, 2), "Remove it, close its home (the worktree stays), delete its 2 notes");
        assert_eq!(remove_group_hint(1, false, 3, 1), "Remove it, ungroup its 1 tab, delete its 3 memories and 1 note");
    }

    #[test]
    fn remove_group_worktrees_hint_covers_worktrees_home_other_tabs_and_notes() {
        assert_eq!(
            remove_group_worktrees_hint(1, 0, false, false, 0, 0),
            "Remove it, close & delete its 1 worktree & branch"
        );
        assert_eq!(
            remove_group_worktrees_hint(0, 0, true, false, 0, 2),
            "Remove it, close & delete its home worktree & branch, delete its 2 notes"
        );
        assert_eq!(
            remove_group_worktrees_hint(2, 1, true, false, 1, 2),
            "Remove it, close & delete its 3 worktrees & branches, ungroup its 1 other tab, delete its 1 memory and 2 notes"
        );
        assert_eq!(
            remove_group_worktrees_hint(2, 2, false, true, 0, 0),
            "Remove it, close & delete its 2 worktrees & branches, ungroup its 2 other tabs, close its home"
        );
    }

    #[test]
    fn is_same_or_inside_checks_path_boundaries() {
        assert!(is_same_or_inside("/w/wt", "/w/wt"));
        assert!(is_same_or_inside("/w/wt/", "/w/wt"));
        assert!(is_same_or_inside("/w/wt/src/lib.rs", "/w/wt"));
        assert!(!is_same_or_inside("/w/wt2", "/w/wt"));
        assert!(!is_same_or_inside("/w", "/w/wt"));
    }

    #[test]
    fn delete_worktree_removes_linked_worktrees_and_preserves_main_repo() {
        let base = std::env::temp_dir().join(format!("rivet-remove-group-wt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let main_repo = base.join("repo");
        let wt_branch = base.join("wt-feat");
        let wt_detached = base.join("wt-detached");
        std::fs::create_dir_all(&main_repo).unwrap();
        let main = main_repo.to_str().unwrap();

        git::git(&["init", "-b", "main"], main).unwrap();
        git::git(&["config", "user.email", "test@example.com"], main).unwrap();
        git::git(&["config", "user.name", "Test"], main).unwrap();
        std::fs::write(main_repo.join("README.md"), "hi\n").unwrap();
        git::git(&["add", "README.md"], main).unwrap();
        git::git(&["commit", "-m", "init"], main).unwrap();

        git::git(&["worktree", "add", "-b", "feat", wt_branch.to_str().unwrap()], main).unwrap();
        git::git(&["worktree", "add", "--detach", wt_detached.to_str().unwrap()], main).unwrap();

        // Main checkout must never be deleted.
        assert_eq!(delete_worktree(main), Ok(false));
        assert!(main_repo.is_dir());

        // Branch worktree is removed along with its branch.
        assert_eq!(delete_worktree(wt_branch.to_str().unwrap()), Ok(true));
        assert!(!wt_branch.exists());
        assert!(!git::branches(main).unwrap().iter().any(|b| b == "feat"));

        // Detached-HEAD worktree is also removed cleanly.
        assert_eq!(delete_worktree(wt_detached.to_str().unwrap()), Ok(true));
        assert!(!wt_detached.exists());

        // Already-missing path returns Ok(true).
        assert_eq!(delete_worktree(wt_branch.to_str().unwrap()), Ok(true));

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn agent_workspace_chip_mirrors_omp_chip_label_and_pulse() {
        let mut a = AgentTab {
            id: 1,
            cwd: "/repo".into(),
            program: "omp".into(),
            args: vec!["acp".into()],
            label: "Oh My Pi".into(),
            command: "omp acp".into(),
            status: AgentStatus::Starting,
            session_id: None,
            daemon_session_id: None,
            model: None,
            prompt: None,
        };
        assert_eq!(agent_chip_label(&a), "Oh My Pi · starting");
        assert_eq!(agent_pulse_color(a.status), None);

        a.status = AgentStatus::Idle;
        assert_eq!(agent_chip_label(&a), "Oh My Pi");
        assert_eq!(agent_pulse_color(a.status), None);

        a.status = AgentStatus::Running;
        assert_eq!(agent_chip_label(&a), "Oh My Pi · working");
        assert_eq!(agent_pulse_color(a.status), Some(PULSE));

        a.prompt = Some("add context usage progress bar".into());
        assert_eq!(agent_chip_label(&a), "Oh My Pi · add context usage progress bar");

        a.status = AgentStatus::Permission;
        assert_eq!(agent_pulse_color(a.status), Some(WAITING_CYAN));

        a.status = AgentStatus::Exited;
        a.prompt = None;
        assert_eq!(agent_chip_label(&a), "Oh My Pi · exited");
        assert_eq!(agent_pulse_color(a.status), None);
    }

    #[test]
    fn loc_tooltip_includes_unpushed_commit_counts() {
        let empty = git::Loc::default();
        assert_eq!(loc_tooltip(&empty, 1), "1 unpushed commit");
        assert_eq!(loc_tooltip(&empty, 3), "3 unpushed commits");

        let committed = git::Loc {
            committed: (12, 4),
            uncommitted: (0, 0),
            base: Some("origin/main".into()),
        };
        assert_eq!(loc_tooltip(&committed, 0), "+12 / -4 since origin/main");
        assert_eq!(loc_tooltip(&committed, 2), "+12 / -4 since origin/main · 2 unpushed commits");

        let both = git::Loc {
            committed: (12, 4),
            uncommitted: (3, 1),
            base: Some("origin/main".into()),
        };
        assert_eq!(
            loc_tooltip(&both, 1),
            "Since origin/main: +12 / -4 · Uncommitted: +3 / -1 · 1 unpushed commit"
        );
    }

    #[test]
    fn tab_copy_names_offers_worktree_only_when_linked_and_different() {
        let main_checkout = git::BranchStatus {
            branch: "feat/foo".into(),
            repo: Some("rivet".into()),
            worktree: false,
            ..Default::default()
        };
        assert_eq!(
            tab_copy_names("/Users/me/.p/rivet", Some(&main_checkout)),
            (Some("feat/foo".into()), None)
        );

        // Linked worktree whose name matches its branch: only branch.
        let matching_wt = git::BranchStatus {
            branch: "fix-bug".into(),
            repo: Some("rivet".into()),
            worktree: true,
            ..Default::default()
        };
        assert_eq!(
            tab_copy_names("/Users/me/.worktrees/rivet/fix-bug", Some(&matching_wt)),
            (Some("fix-bug".into()), None)
        );

        // Slashed branch under Rivet's worktree root matches its relative path: only branch.
        let slashed_matching = git::BranchStatus {
            branch: "feat/auth".into(),
            repo: Some("rivet".into()),
            worktree: true,
            ..Default::default()
        };
        assert_eq!(
            tab_copy_names("/Users/me/.worktrees/rivet/feat/auth/", Some(&slashed_matching)),
            (Some("feat/auth".into()), None)
        );

        // Linked worktree switched to a different branch: both branch and worktree.
        let diverged_wt = git::BranchStatus {
            branch: "feat/other".into(),
            repo: Some("rivet".into()),
            worktree: true,
            ..Default::default()
        };
        assert_eq!(
            tab_copy_names("/Users/me/.worktrees/rivet/fix-bug", Some(&diverged_wt)),
            (Some("feat/other".into()), Some("fix-bug".into()))
        );
        assert_eq!(
            tab_copy_names("/Users/me/.worktrees/rivet/feat/auth", Some(&diverged_wt)),
            (Some("feat/other".into()), Some("feat/auth".into()))
        );

        // Linked worktree outside ~/.worktrees/<repo> falls back to folder leaf name.
        assert_eq!(
            tab_copy_names("/Users/me/custom-wt/my-wt", Some(&diverged_wt)),
            (Some("feat/other".into()), Some("my-wt".into()))
        );

        // Detached HEAD in a linked worktree: only worktree name.
        let detached_wt = git::BranchStatus {
            branch: "(detached)".into(),
            repo: Some("rivet".into()),
            worktree: true,
            ..Default::default()
        };
        assert_eq!(
            tab_copy_names("/Users/me/.worktrees/rivet/wt-detached", Some(&detached_wt)),
            (None, Some("wt-detached".into()))
        );

        // Detached HEAD in main checkout or non-git directory: nothing.
        let detached_main = git::BranchStatus {
            branch: "(detached)".into(),
            repo: Some("rivet".into()),
            worktree: false,
            ..Default::default()
        };
        assert_eq!(tab_copy_names("/Users/me/.p/rivet", Some(&detached_main)), (None, None));
        assert_eq!(tab_copy_names("/nonexistent/non-git-dir", None), (None, None));
    }
}
