//! The Rivet palette: ⌘; opens a
//! frame right of the strip, beside the terminals, with the thread and the
//! input; the line typed is read by [`Env::plan`], which says what sending
//! it will do.

mod cards;
mod editor;
mod finder;

use std::{cell::RefCell, collections::HashMap, future::Future, rc::Rc};

use nsh_core::prelude::*;
use std::time::Duration;

use self::{
    cards::{FG, FINDER_TONE, mix, muted},
    editor::{Editor, Item, editor},
};
use crate::{
    commands::{self, REGISTRY, help, is_nav},
    hub::{
        ComposeSelf, Hub, HubEntry, HubTarget, JobStatus, ME, PaletteOpen, TargetKind, engine, finder_matches, hub, next_id,
        parse_post, targets as hub_targets,
    },
    state::Shell,
    theme,
};

/// How many of the thread's last entries show (`SHOWN`).
const SHOWN: usize = 60;

/// The palette's corners, its panels' and its cards': the terminal box's.
pub(super) const RADIUS: f32 = 12.0;

/// Runs `f` under no owner, so closing the palette does not end it.
fn spawn_detached(f: impl Future<Output = ()> + 'static) {
    Owner::detached().run(|| {
        spawn(f);
    });
}

/// The palette while open, filling the panel right of the strip that
/// holds it (`lib.rs`); nothing while closed. `PaletteOpen::n` remakes it.
pub fn palette() -> impl IntoElement {
    let hub = hub();
    dynamic(move || {
        let open = hub.palette.get();
        untracked(|| open.map(|o| frame(hub, o)).into_iter().collect::<Vec<AnyElement>>())
    })
}

/// What the typed line does when sent (`plan`).
struct Plan {
    say: String,
    send: Option<Rc<dyn Fn()>>,
    echo: bool,
    keyword: Option<String>,
    note: Option<String>,
}

impl Plan {
    fn says(say: impl Into<String>) -> Plan {
        Plan { say: say.into(), send: None, echo: false, keyword: None, note: None }
    }

    fn sends(say: impl Into<String>, send: impl Fn() + 'static) -> Plan {
        Plan { say: say.into(), send: Some(Rc::new(send)), echo: false, keyword: None, note: None }
    }

    fn echoed(mut self) -> Plan {
        self.echo = true;
        self
    }
}

struct Env {
    hub: Hub,
    shell: Shell,
    self_: Option<ComposeSelf>,
    text: Signal<String>,
    folders: Signal<Vec<String>>,
    targets: Memo<Vec<HubTarget>>,
    handles: Memo<Vec<String>>,
    self_path: Memo<Option<String>>,
    registry: Vec<String>,
    /// The echoed result card the run in flight settles (`pending`).
    pending: RefCell<Option<String>>,
    input_ref: ElementRef,
}

fn json(s: &str) -> String {
    serde_json::to_string(s).unwrap_or_default()
}

/// `^[/@#:]`.
fn starts_prefixed(s: &str) -> bool {
    s.starts_with(['/', '@', '#', ':'])
}

impl Env {
    fn open_finder(&self) -> Option<(String, u32)> {
        self.hub.thread.with(|t| {
            t.iter().rev().find_map(|e| match e {
                HubEntry::Finder { id, n, done: false } => Some((id.clone(), *n)),
                _ => None,
            })
        })
    }

    /// What the open finder filters its folders by (`finderQuery`).
    fn finder_query(&self, text: &str) -> String {
        if self.open_finder().is_none() || starts_prefixed(text) {
            return String::new();
        }
        finder::query(text)
    }

    /// Tab in the finder completes the folder being typed (`completeFolder`).
    fn complete_folder(&self) -> bool {
        if self.open_finder().is_none() {
            return false;
        }
        if !starts_prefixed(&self.text.get_untracked()) {
            finder::complete(self.text, &self.folders.get_untracked());
        }
        true
    }

    /// Runs a line for the palette: the command, settled onto the card the
    /// echo posted (`runOrClose`, with the run's results).
    fn run_or_close(self: &Rc<Self>, cmd: String) {
        let nav = is_nav(&cmd);
        let id = self.pending.borrow_mut().take();
        let hub = self.hub;
        let shell = self.shell;
        let non_result = commands::is_non_result(&cmd);
        if non_result && !nav {
            hub.palette.set(None);
        }
        spawn_detached(async move {
            let outputs = if nav { hub.navigate_in_palette(commands::run(shell, cmd, None)).await } else { commands::run(shell, cmd, None).await };
            if let Some(id) = id {
                hub.settle_result(&id, if non_result { Vec::new() } else { outputs });
            }
        });
    }

    /// Runs lines in turn without closing the palette (`navigateInPalette`),
    /// then `after`.
    fn navigate(&self, cmds: Vec<String>, after: Option<Rc<dyn Fn()>>) {
        let (hub, shell) = (self.hub, self.shell);
        spawn_detached(async move {
            hub.navigate_in_palette(async {
                for c in cmds {
                    commands::run(shell, c, None).await;
                }
            })
            .await;
            if let Some(after) = after {
                after();
            }
        });
    }

    fn bump_finder(hub: Hub, id: String) -> Rc<dyn Fn()> {
        Rc::new(move || {
            hub.patch(&id, |e| {
                if let HubEntry::Finder { n, .. } = e {
                    *n += 1;
                }
            })
        })
    }

    /// The finder's lines (`plan`'s finder branch).
    fn finder_plan(self: &Rc<Self>, t: &str, id: &str) -> Plan {
        if t.is_empty() {
            return Plan::says(format!("finder · {} · exit", finder::HELP));
        }
        if t == "exit" || t == "q" {
            let hub = self.hub;
            return Plan::sends("closes the finder", move || hub.close_finders());
        }
        let env = self.clone();
        let bump = Env::bump_finder(self.hub, id.to_owned());
        finder::plan(self.shell, t, move |cmds| {
            let (env, bump) = (env.clone(), bump.clone());
            Rc::new(move || env.navigate(cmds.clone(), Some(bump.clone())))
        })
    }

    /// Reads the typed line (`plan`): what it says it does, and what
    /// sending it does.
    fn plan(self: &Rc<Self>, text: &str) -> Plan {
        let t = text.trim();
        let hub = self.hub;
        let open_choice = hub.thread.with(|th| {
            th.iter().rev().find_map(|e| match e {
                HubEntry::Choice { id, title, options, done: false, .. } => Some((id.clone(), title.clone(), options.clone())),
                _ => None,
            })
        });
        if let Some((id, title, options)) = open_choice {
            if let Some(o) = options.iter().find(|o| o.key.to_lowercase() == t.to_lowercase()) {
                let key = o.key.clone();
                return Plan::sends(format!("picks {}", o.label), move || hub.pick_choice(&id, key.clone()));
            }
            if t.is_empty() {
                let keys: Vec<&str> = options.iter().map(|o| o.key.as_str()).collect();
                return Plan::says(format!("{title} · type {}", keys.join(" / ")));
            }
        }
        if let (Some((fid, _)), false) = (self.open_finder(), starts_prefixed(t)) {
            return self.finder_plan(t, &fid);
        }
        if t.is_empty() {
            return Plan::says("/command · @handle message · #script · :keyword · shell");
        }
        let self_ = self.self_.clone();
        if let Some(rest) = t.strip_prefix(':') {
            let line = match &self_ {
                Some(s) => format!("@{} {rest}", s.handle),
                None => rest.to_owned(),
            };
            let commands = hub.commands.get();
            let handles = self.handles.get();
            let Some(m) = engine::match_command(&line, &commands, &handles) else {
                return Plan::says(format!("no command :{}", rest.split_whitespace().next().unwrap_or("")));
            };
            let slots: Vec<String> = m
                .command
                .targets
                .iter()
                .map(|s| format!("{s}={}", m.bound.get(s).map_or("?".to_owned(), |h| format!("@{h}"))))
                .collect();
            let rest = rest.to_owned();
            let mut plan = Plan::sends(format!("runs {} · {}", m.command.keyword, slots.join(" ")), move || match &self_ {
                Some(s) => engine::compose_send(hub, rest.clone(), s.clone()),
                None => engine::submit_rivet(hub, rest.clone()),
            })
            .echoed();
            plan.keyword = Some(m.command.keyword.clone());
            return plan;
        }
        if engine::is_script(t) {
            let (nodes, errors) = engine::check_script(t);
            if let Some(e) = errors.first() {
                return Plan::says(format!("line {}: {}", e.line, e.message));
            }
            let tag = self.this_tag();
            let say = format!("script · {nodes} node{}{}", if nodes == 1 { "" } else { "s" }, if tag.is_empty() { String::new() } else { format!(" · {tag}") });
            let t = t.to_owned();
            return Plan::sends(say, move || match &self_ {
                Some(s) => engine::compose_send(hub, t.clone(), s.clone()),
                None => engine::submit_rivet(hub, t.clone()),
            });
        }
        if t == "@app" || t.strip_prefix("@app").is_some_and(|r| r.starts_with(char::is_whitespace)) {
            let ask = t["@app".len()..].trim().to_owned();
            if ask.is_empty() {
                return Plan::says("say what @app should do");
            }
            let handles = self.handles.get();
            let to = parse_post(&ask, &handles).to;
            let forks = to.as_ref().and_then(|to| {
                self.targets.with(|ts| ts.iter().find(|t| &t.handle == to).and_then(|t| t.members.first().and_then(|m| m.session_id.clone())))
            });
            let harness = engine::fleet::agent_harness(hub.shell).id();
            let say = match (&forks, &to) {
                (Some(_), Some(to)) => format!("forks @{to}'s agent to do it"),
                (None, Some(to)) => format!("asks a new {harness} in @{to} to do it"),
                _ => format!("asks a new {harness} to do it"),
            };
            return Plan::sends(say, move || engine::chat_app(hub, ask.clone())).echoed();
        }
        if let Some(plan) = self.group_plan(t) {
            return plan;
        }
        if t.starts_with('@') {
            let handles = self.handles.get();
            let post = parse_post(t, &handles);
            if post.to.is_none() {
                return Plan::says("address it with @handle");
            }
            let tos: Vec<String> = post.tos.iter().map(|h| format!("@{h}")).collect();
            let t = t.to_owned();
            return Plan::sends(format!("to {}", tos.join(", ")), move || engine::submit_rivet(hub, t.clone()));
        }
        if let Some(rest) = t.strip_prefix('/') {
            let word = rest.split_whitespace().next().unwrap_or("");
            if word.is_empty() {
                return Plan::says("name a command");
            }
            // Running jobs stay: their Cancel and Continue live on the card.
            if rest == "clear" {
                let env = self.clone();
                return Plan::sends("clears the thread", move || {
                    env.hub.thread.update(|xs| xs.retain(|e| matches!(e, HubEntry::Job { status: JobStatus::Running, .. })));
                    let (shell, hub) = (env.shell, env.hub);
                    let _ = hub;
                    spawn_detached(async move {
                        commands::run(shell, "clear".into(), None).await;
                    });
                });
            }
            if let Some(arg) = rest.strip_prefix("finder").filter(|r| r.is_empty() || r.starts_with(char::is_whitespace)) {
                let env = self.clone();
                let open = move || {
                    env.hub.close_finders();
                    env.hub.post(HubEntry::Finder { id: next_id(), n: 0, done: false });
                };
                let want = arg.trim();
                if want.is_empty() {
                    return Plan::sends("opens the finder", open);
                }
                let current_dir = self.shell.directory_untracked();
                let marks = if let Some((host, _)) = crate::acpd::parse_remote_workspace_key(&current_dir) {
                    let host = host.to_owned();
                    self.shell.settings.with_untracked(|s| {
                        s.remotes()
                            .into_iter()
                            .find(|m| m.host == host)
                            .map(|m| m.bookmarks)
                            .unwrap_or_default()
                    })
                } else {
                    self.shell.settings.with_untracked(|s| s.bookmarks.clone())
                };
                let names: Vec<String> = {
                    let mut n: Vec<String> = marks.keys().cloned().collect();
                    n.sort_by(|a, b| a.to_lowercase().cmp(&b.to_lowercase()).then(a.cmp(b)));
                    n
                };
                let name = if names.iter().any(|n| n == want) { Some(want.to_owned()) } else { finder_matches(&names, want).into_iter().next() };
                let Some(name) = name else {
                    return Plan::says(format!("no bookmark {want}"));
                };
                let path = marks[&name].clone();
                let env = self.clone();
                return Plan::sends(format!("opens the finder at {name} · {path}"), move || {
                    open();
                    env.navigate(vec![format!("cd {} --absolute", json(&path))], None);
                });
            }
            // Navigation runs in the finder; outside it `/cd` says where.
            if is_nav(word) && self.open_finder().is_none() {
                return Plan::says(format!("/{word} runs in the finder · /finder opens it"));
            }
            let env = self.clone();
            if word == "help" {
                let target = rest["help".len()..].trim();
                let say = if target.is_empty() {
                    "shows commands by category".to_owned()
                } else {
                    format!("shows help for {target}")
                };
                let rest = rest.to_owned();
                return Plan::sends(say, move || env.run_or_close(rest.clone())).echoed();
            }
            if commands::canonical(word) == "rivet" {
                let parsed = commands::parse(rest);
                let current_dir = self.shell.directory_untracked();
                let say = if let Some((host, _)) = crate::acpd::parse_remote_workspace_key(&current_dir) {
                    let spec = if parsed.args.is_empty() {
                        self.shell.remote_agent_spec(host)
                    } else if parsed.args.len() == 1 {
                        crate::remote::remote_command_spec_for_agent(&parsed.args[0])
                    } else {
                        crate::acp::CommandSpec {
                            program: parsed.args[0].clone(),
                            args: parsed.args[1..].to_vec(),
                            label: crate::acp::harness_key(&parsed.args[0]),
                            display: parsed.args.join(" "),
                        }
                    };
                    format!("opens {} on {host}", spec.display)
                } else {
                    let spec = self.shell.settings.with_untracked(|s| crate::acp::parse_command_with_settings(&parsed.args, s));
                    format!("opens {}", spec.display)
                };
                let rest = rest.to_owned();
                return Plan::sends(say, move || env.run_or_close(rest.clone())).echoed();
            }
            if self.registry.iter().any(|r| r == word) {
                let rest = rest.to_owned();
                return Plan::sends(format!("runs {word}"), move || env.run_or_close(rest.clone())).echoed();
            }
            let custom = self.shell.settings.with_untracked(|s| s.commands.contains_key(&format!("/{word}")));
            if custom {
                let t = t.to_owned();
                return Plan::sends(format!("runs /{word}"), move || env.run_or_close(t.clone())).echoed();
            }
            return Plan::says(format!("no command /{word}"));
        }
        let env = self.clone();
        let line = format!(":{t}");
        let mut plan = Plan::sends("types into a terminal", move || env.run_or_close(line.clone())).echoed();
        plan.note = Some("sent to the terminal".into());
        plan
    }

    /// Handles `@group …` (active tab's group) and `@<group-handle> home|all …`
    /// (any named `TargetKind::Group`).
    fn group_plan(&self, t: &str) -> Option<Plan> {
        let after = t.strip_prefix('@')?;
        let (head, rest) = match after.find(char::is_whitespace) {
            Some(i) => (&after[..i], &after[i..]),
            None => (after, ""),
        };
        let head_lower = head.to_lowercase();
        let cmd = if head_lower == "group" {
            self.shell.settings.with(|s| parse_group_command(s, rest))
        } else {
            let group = self.targets.with(|ts| {
                ts.iter()
                    .find(|tgt| tgt.kind == TargetKind::Group && tgt.handle == head_lower)
                    .map(|tgt| tgt.label.clone())
            })?;
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                GroupCommand::Usage(group)
            } else {
                let sub = trimmed.split_whitespace().next().unwrap_or("");
                if sub.eq_ignore_ascii_case("home") || sub.eq_ignore_ascii_case("all") {
                    self.shell.settings.with(|s| parse_group_subcommand(s, group, rest))
                } else {
                    return None;
                }
            }
        };
        let hub = self.hub;
        Some(match cmd {
            GroupCommand::NotInGroup => Plan::says("this tab is not in a group"),
            GroupCommand::Usage(group) => Plan::says(format!("{group} · home [o|<message>] | all <message>")),
            GroupCommand::OpenHome { group, path } => {
                let say = if path.is_some() { format!("opens {group}'s home") } else { format!("creates & opens {group}'s home") };
                Plan::sends(say, move || engine::open_or_create_group_home(hub, group.clone(), None))
            }
            GroupCommand::PostHome { group, path, body } => {
                let say = if path.is_some() { format!("to {group}'s home") } else { format!("creates {group}'s home & sends") };
                let t = t.to_owned();
                Plan::sends(say, move || engine::open_or_create_group_home(hub, group.clone(), Some((t.clone(), body.clone()))))
            }
            GroupCommand::AllUsage(group) => Plan::says(format!("say what to send to all in {group}")),
            GroupCommand::NoMembers(group) => Plan::says(format!("{group} has no member tabs")),
            GroupCommand::PostAll { group, paths, body } => {
                let n = paths.len();
                let t = t.to_owned();
                Plan::sends(format!("to {n} {} in {group}", if n == 1 { "workspace" } else { "workspaces" }), move || {
                    engine::submit_to_paths(hub, t.clone(), body.clone(), paths.clone());
                })
            }
        })
    }

    /// `{this}=@handle path`.
    fn this_tag(&self) -> String {
        match &self.self_ {
            None => String::new(),
            Some(s) => match self.self_path.get() {
                Some(p) => format!("{{this}}=@{} {p}", s.handle),
                None => format!("{{this}}=@{}", s.handle),
            },
        }
    }

    /// Sends the typed line: the echo, then what the plan does.
    fn send(self: &Rc<Self>) {
        let text = self.text.get_untracked();
        let plan = self.plan(&text);
        let Some(send) = plan.send else {
            return;
        };
        if plan.echo {
            let t = text.trim().to_owned();
            let id = next_id();
            let to = self.self_.as_ref().filter(|_| !t.starts_with('@')).map(|s| s.handle.clone());
            self.hub.post(HubEntry::Say { id: next_id(), from: ME.into(), text: t.clone(), error: false, to });
            self.hub.post(HubEntry::Result { id: id.clone(), cmd: t, items: Vec::new(), done: false, note: plan.note });
            *self.pending.borrow_mut() = Some(id);
        }
        send();
        // A send that closes the palette disposes its signals with it.
        if self.text.try_set(String::new()) {
            self.input_ref.focus();
        }
    }
}

/// The send arrow's color: the current tab's `color`, else zinc.
fn frame_color(shell: Shell) -> u32 {
    shell.settings.with_untracked(|s| {
        s.tabs
            .iter()
            .chain(&s.pinned)
            .find(|t| t.path == s.directory)
            .and_then(|t| t.color.as_deref())
            .and_then(|c| c.strip_prefix('#'))
            .filter(|c| c.len() == 6)
            .and_then(|c| u32::from_str_radix(c, 16).ok())
            .unwrap_or(0x3f3f46)
    })
}

/// The slash menu: the registry then custom commands, the order `/`
/// resolves in (`menu`).
fn slash_menu(shell: Shell) -> (Vec<String>, Vec<Item>) {
    let registry: Vec<String> = REGISTRY
        .iter()
        .map(|c| c.name.to_owned())
        .chain(["r".to_owned(), "git".to_owned()])
        .collect();
    let mut seen: Vec<String> = Vec::new();
    let mut out: Vec<Item> = Vec::new();
    let mut add = |keyword: String, hint: String| {
        if keyword.is_empty() || seen.contains(&keyword) {
            return;
        }
        seen.push(keyword.clone());
        out.push(Item { keyword, hint });
    };
    // Navigation runs in the finder, so `/` does not offer it.
    for name in registry.iter().filter(|n| !is_nav(n)) {
        add(name.clone(), help::description(name).to_owned());
    }
    add("finder".into(), "Browse folders, change directory, add tabs · /finder <bookmark> opens there".into());
    for (k, v) in shell.settings.with_untracked(|s| s.commands.clone()) {
        add(k.trim_start_matches('/').to_owned(), v);
    }
    (registry, out)
}

fn frame(hub: Hub, open: PaletteOpen) -> AnyElement {
    let shell = hub.shell;
    let self_ = open.self_;
    let typed = signal(String::new());
    let folders = signal(Vec::<String>::new());
    let input_ref = hub.palette_input;
    // The frame going takes the focus with it, with no blur to say so.
    cleanup(move || {
        hub.palette_focused.try_set(false);
    });
    let targets = computed(move || hub_targets(shell));
    let handles = computed(move || targets.with(|ts| ts.iter().map(|t| t.handle.clone()).collect::<Vec<_>>()));
    let handle_of = computed(move || {
        targets.with(|ts| {
            let mut m = HashMap::new();
            for t in ts {
                for mem in &t.members {
                    if let Some(s) = &mem.session_id {
                        m.insert(s.clone(), t.handle.clone());
                    }
                }
            }
            m
        })
    });
    let self_path = {
        let self_ = self_.clone();
        computed(move || {
            let s = self_.as_ref()?;
            let cwd = targets.with(|ts| {
                let t = ts.iter().find(|t| t.handle == s.handle)?;
                t.members
                    .iter()
                    .find(|m| m.session_id.is_some() && m.session_id == s.session_id)
                    .map(|m| m.cwd.clone())
                    .or_else(|| t.path.clone())
                    .or_else(|| t.members.first().map(|m| m.cwd.clone()))
            })?;
            Some(crate::paths::tilde(&cwd))
        })
    };
    let (registry, menu) = slash_menu(shell);
    let env = Rc::new(Env { hub, shell, self_: self_.clone(), text: typed, folders, targets, handles, self_path, registry, pending: RefCell::new(None), input_ref });

    let scripts = computed(move || {
        hub.commands.with(|cs| {
            cs.iter()
                .map(|c| {
                    let slots: Vec<String> = c.targets.iter().skip(1).map(|s| format!("@{s}")).collect();
                    let hint = [c.name.clone(), slots.join(" ")].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" · ");
                    Item { keyword: c.keyword.clone(), hint }
                })
                .collect::<Vec<_>>()
        })
    });

    // The workspace's files for `/open`'s menu: listed off the engine
    // thread the first time the line asks, once per opening, so files made
    // since the last opening are there.
    let files = signal(Rc::new(Vec::<String>::new()));
    let listing = std::cell::Cell::new(false);
    effect(move || {
        if listing.get() || !typed.with(|t| t.starts_with("/open ")) {
            return;
        }
        listing.set(true);
        let dir = shell.directory_untracked();
        if crate::acpd::is_remote_workspace_key(&dir) {
            return;
        }
        spawn(async move {
            let listed = crate::git::off_thread(move || crate::files::list(&dir)).await;
            files.set(Rc::new(listed));
        });
    });

    // What the finder filters by follows the line.
    let query = computed({
        let env = env.clone();
        move || env.finder_query(&typed.get())
    });

    // The plan, as the line says it: re-read on every keystroke and on
    // anything the thread opens or closes.
    let said = computed({
        let env = env.clone();
        move || {
            let t = typed.get();
            let plan = env.plan(&t);
            let say = {
                let tag = env.this_tag();
                if !tag.is_empty() && t.contains("{this}") && !plan.say.contains("{this}") { format!("{} · {tag}", plan.say) } else { plan.say.clone() }
            };
            (say, plan.send.is_some(), plan.keyword)
        }
    });
    // `^\s*:?keyword(?=\s|$)`: the keyword the plan found, as the line starts with it.
    let lead = computed(move || {
        let (_, _, keyword) = said.get();
        let Some(kw) = keyword else {
            return 0;
        };
        let t = typed.get();
        let head = t.trim_start();
        let skip = t.len() - head.len();
        let body = head.strip_prefix(':').unwrap_or(head);
        let colon = head.len() - body.len();
        match body.strip_prefix(kw.as_str()) {
            Some(rest) if rest.is_empty() || rest.starts_with(char::is_whitespace) => skip + colon + kw.len(),
            _ => 0,
        }
    });

    let now = signal(unix_now());
    let running = computed(move || hub.thread.with(|t| t.iter().any(|e| matches!(e, HubEntry::Job { status: JobStatus::Running, .. }))));
    effect(move || {
        if !running.get() {
            return;
        }
        let ticker = spawn(async move {
            loop {
                timer(Duration::from_secs(1)).await;
                now.set(unix_now());
            }
        });
        cleanup(move || ticker.cancel());
    });

    // The thread's last entries; an open finder sits on the input instead.
    let open = |e: &HubEntry| matches!(e, HubEntry::Finder { done: false, .. });
    let shown = move || hub.thread.with(|t| t[t.len().saturating_sub(SHOWN)..].iter().filter(|e| !open(e)).cloned().collect::<Vec<_>>());
    let empty = move || hub.thread.with(|t| t.iter().all(open));

    // The user's latest line sits at the top of the log: its
    // position is learned from its layout. Until the log has scrolled there
    // on opening it stays hidden: its first frame would show it scrolled
    // elsewhere, and the rows would seem to blink in.
    let log_ref = element_ref();
    let positions = signal(HashMap::<String, f32>::new());
    let viewport = signal(0.0_f32);
    let wanted = signal(None::<(String, bool)>);
    let placed = signal(false);
    // Shown regardless after a moment, should the row never lay out.
    let reveal = set_timeout(Duration::from_millis(250), move || placed.set(true));
    cleanup(move || reveal.cancel());
    let pinned: Rc<RefCell<Option<String>>> = Rc::new(RefCell::new(None));
    effect(move || {
        let mine = hub.thread.with(|t| {
            t.iter().rev().find_map(|e| match e {
                HubEntry::Say { id, from, .. } if from == ME => Some(id.clone()),
                _ => None,
            })
        });
        let Some(mine) = mine else {
            untracked(|| placed.set(true));
            return;
        };
        let mut p = pinned.borrow_mut();
        if p.as_deref() == Some(mine.as_str()) {
            return;
        }
        let opening = p.is_none();
        *p = Some(mine.clone());
        untracked(|| wanted.set(Some((mine, !opening))));
    });
    effect(move || {
        let Some((id, animated)) = wanted.get() else {
            return;
        };
        let Some(y) = positions.with(|p| p.get(&id).copied()) else {
            return;
        };
        log_ref.scroll_to(point(px(0.0), px((y - 16.0).max(0.0))), animated);
        untracked(|| {
            wanted.set(None);
            placed.set(true);
        });
    });

    let env_row = env.clone();
    let rows = each(shown, |e| e.id().to_owned(), move |entry, _| {
        let id = entry.get_untracked().id().to_owned();
        let env = env_row.clone();
        let kind = move || entry.get();
        view()
            .on_layout(move |b: &Bounds<Points>| {
                let y = b.origin.y.0;
                positions.update(|p| {
                    p.insert(id.clone(), y);
                });
            })
            .child(dynamic(move || {
                let e = kind();
                let env = env.clone();
                untracked(|| row(&env, handle_of, now, &e))
            }))
    });

    let color = frame_color(shell);
    let close = move || hub.palette.set(None);
    // While a finder is open the line goes to it: the finder sits on top of
    // the input, both framed in the finder's color. Made again for each
    // bump (`n`), which re-reads the folders.
    let finder_n = {
        let env = env.clone();
        computed(move || env.open_finder().map(|(_, n)| n))
    };
    let in_finder = computed(move || finder_n.get().is_some());
    let placeholder = computed(move || {
        if in_finder.get() { "folder name, cd <path>, .. or exit" } else { "/command, @handle message, #script, :keyword, or a shell command" }
    });
    let finder = {
        let env = env.clone();
        dynamic(move || {
            let open = finder_n.get().is_some();
            let env = env.clone();
            untracked(move || {
                if !open {
                    return view().into_element();
                }
                let go: Rc<dyn Fn(Vec<String>)> = Rc::new(move |cmds| env.navigate(cmds, None));
                cards::finder_panel(shell, query, folders, go)
            })
        })
    };

    let send_env: Rc<dyn Fn()> = {
        let env = env.clone();
        Rc::new(move || env.send())
    };
    let tab_env = env.clone();
    // The input's box lights up as the focus arrives, then fades.
    let glow = animated_value(0.0);
    effect(move || {
        if hub.palette_focused.get() {
            glow.set(1.0);
            let _ = glow.timing(0.0, 900.0, Easing::EaseOut);
        }
    });
    view()
        .absolute()
        // The column's right edge meets the first terminal column's 12px
        // padding; its top clears the traffic lights while the strip that
        // holds them is hidden.
        .top(move || if shell.sidebar_open.get() { px(8.0) } else { nsh_core::element::desktop::title_bar().top })
        .left(px(8.0))
        .right_0()
        .bottom(px(12.0))
        .flex_col()
        .p_3()
        .rounded(px(RADIUS))
        .bg(move || Hsla::from(rgb(theme::current().xterm.background)))
        // The terminal box's frame: `var(--theme-fg)` at 9%.
        .border_1()
        .border_color(move || Hsla::from(rgb(theme::current().vars.fg)).opacity(0.09))
        // Nothing drawn past the frame, however narrow the strip is dragged.
        .overflow_hidden()
        .child(
            // The directory it speaks from: the terminal's when it speaks as
            // one, else the workspace's; cut to fit beside the close button.
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .px_2()
                .pb_2()
                .min_w(px(0.0))
                .child(
                    text(move || self_path.get().unwrap_or_else(|| crate::paths::tilde(&shell.directory())))
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(15.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(FG)),
                )
                .child(
                    view()
                        .flex_shrink(0.0)
                        .px_2()
                        .py(px(2.0))
                        .rounded_full()
                        .hover(|s| s.bg(rgba(0xffffff33)))
                        .on_press(close)
                        .child(text("×").text_size(px(14.0)).font_weight(FontWeight::BOLD).text_color(rgb(FG))),
                ),
        )
        .child(
            scroll()
                .element_ref(&log_ref)
                .flex_1()
                .min_h(px(0.0))
                .opacity(move || if placed.get() { 1.0_f32 } else { 0.0 })
                .on_layout(move |b: &Bounds<Points>| viewport.set(b.size.height.0))
                .child(
                    view()
                        .w_full()
                        .max_w(px(720.0))
                        .self_center()
                        .px_4()
                        .pt_4()
                        .pb(move || px(viewport.get()))
                        .gap_3()
                        .child(when(empty, || {
                            text("/ runs a command, @handle posts to a terminal, # runs a script, : types into a terminal.")
                                .text_size(px(12.0))
                                .line_height(px(20.0))
                                .text_color(rgba(0xffffffb3))
                        }))
                        .child(rows),
                ),
        )
        .child(
            view()
                .relative()
                .mt_2()
                .gap_2()
                .rounded(px(RADIUS))
                .px_2()
                .pt_2()
                .pb(px(10.0))
                .bg(move || if in_finder.get() { mix(FINDER_TONE, 0x000000, 0.25).opacity(0.6) } else { rgba(0x00000059) })
                .border_1()
                .border_color(move || if in_finder.get() { rgb(FINDER_TONE).opacity(0.7) } else { rgba(0x00000000) })
                .child(
                    view()
                        .absolute()
                        .inset_0()
                        .rounded(px(RADIUS))
                        .bg(rgb(FINDER_TONE).opacity(0.3))
                        .bind_opacity(&glow)
                        .pointer_events(PointerEvents::None),
                )
                .child(finder)
                .child(editor(Editor {
                    value: typed,
                    commands: menu,
                    scripts,
                    targets,
                    files,
                    on_enter: send_env.clone(),
                    on_tab: Rc::new(move || tab_env.complete_folder()),
                    close: Rc::new(close),
                    input_ref,
                    lead,
                    focused: hub.palette_focused,
                    placeholder,
                }))
                .child(send_row(move || said.get().0, move || said.get().1, typed, send_env, rgb(color))),
        )
        .into_element()
}

/// Under the input: what sending the line does, and the send button,
/// faded while the line sends nothing.
fn send_row(
    say: impl Fn() -> String + 'static,
    can_send: impl Fn() -> bool + Copy + 'static,
    typed: Signal<String>,
    send: Rc<dyn Fn()>,
    arrow: Rgba,
) -> impl IntoElement {
    view()
        .flex_row()
        .items_center()
        .gap_2()
        .px_2()
        .child(
            text(move || crate::paths::tilde(&say()))
                .flex_1()
                .min_w(px(0.0))
                .number_of_lines(1)
                .text_size(px(11.0))
                .text_color(move || if can_send() || typed.get().trim().is_empty() { rgba(0xffffffb3) } else { rgb(0xfecdd3) }),
        )
        .child(
            view()
                .w(px(32.0))
                .h(px(32.0))
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(rgb(FG))
                .opacity(move || if can_send() { 1.0_f32 } else { 0.4_f32 })
                .on_press(move || {
                    if can_send() {
                        send();
                    }
                })
                .child(text("↑").text_size(px(16.0)).font_weight(FontWeight::BOLD).text_color(arrow)),
        )
}

fn unix_now() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_millis() as f64)
}

/// One entry of the thread as its card.
fn row(env: &Rc<Env>, handle_of: Memo<HashMap<String, String>>, now: Signal<f64>, e: &HubEntry) -> AnyElement {
    let hub = env.hub;
    match e {
        HubEntry::Job { .. } => cards::job_card(hub, e, now),
        HubEntry::Result { .. } => {
            let shell = env.shell;
            let run: Rc<dyn Fn(String)> = Rc::new(move |cmd| {
                spawn_detached(async move {
                    commands::run(shell, cmd, None).await;
                })
            });
            cards::result_card(shell, e, run)
        }
        HubEntry::Choice { .. } => cards::choice_card(hub, e),
        HubEntry::Finder { .. } => cards::finder_card(hub.shell),
        HubEntry::Spawn { handle, cwd, session_id, .. } => {
            let (cwd, session) = (cwd.clone(), session_id.clone());
            view()
                .flex_row()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap(px(6.0))
                        .min_w(px(0.0))
                        .px_3()
                        .py_1()
                        .rounded_full()
                        .bg(rgba(0xffffff1f))
                        .hover(|s| s.bg(rgba(0xffffff33)))
                        .on_press(move || engine::reveal_member(hub, &cwd, Some(&session)))
                        .child(text("⌨").flex_shrink(0.0).text_size(px(11.0)).text_color(muted()))
                        .child(
                            text("started a terminal in ")
                                .min_w(px(0.0))
                                .number_of_lines(1)
                                .text_size(px(11.0))
                                .text_color(muted())
                                .child(text(format!("@{handle}")).font_weight(FontWeight::MEDIUM).text_color(rgb(FG)))
                                .child(" — open it"),
                        ),
                )
                .into_element()
        }
        HubEntry::Say { from, .. } | HubEntry::Ask { from, .. } => {
            let handle = handle_of.with(|m| m.get(from).cloned());
            cards::post_card(e, handle)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum GroupCommand {
    NotInGroup,
    Usage(String),
    OpenHome { group: String, path: Option<String> },
    PostHome { group: String, path: Option<String>, body: String },
    AllUsage(String),
    NoMembers(String),
    PostAll { group: String, paths: Vec<String>, body: String },
}

/// Parses `@group <rest>` against the active tab's group in `s`.
fn parse_group_command(s: &crate::settings::Settings, rest: &str) -> GroupCommand {
    let Some(group) = crate::notes::group_at(s, &s.directory) else {
        return GroupCommand::NotInGroup;
    };
    parse_group_subcommand(s, group, rest)
}

/// Parses `home …` / `all …` for an already-resolved `group` name.
fn parse_group_subcommand(s: &crate::settings::Settings, group: String, rest: &str) -> GroupCommand {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return GroupCommand::Usage(group);
    }
    let (sub, tail) = match trimmed.find(char::is_whitespace) {
        Some(i) => (&trimmed[..i], trimmed[i..].trim()),
        None => (trimmed, ""),
    };
    match sub.to_lowercase().as_str() {
        "home" => {
            let path = crate::workspace::group_home(s, &group).map(|h| h.path.clone());
            if tail.is_empty() || tail.eq_ignore_ascii_case("o") {
                GroupCommand::OpenHome { group, path }
            } else {
                GroupCommand::PostHome { group, path, body: tail.to_owned() }
            }
        }
        "all" => {
            if tail.is_empty() {
                return GroupCommand::AllUsage(group);
            }
            let mut paths = Vec::new();
            for t in s.pinned.iter().chain(&s.tabs) {
                if !t.home && crate::workspace::group_key(t, &s.groups) == Some(group.as_str()) && !paths.contains(&t.path) {
                    paths.push(t.path.clone());
                }
            }
            if paths.is_empty() {
                GroupCommand::NoMembers(group)
            } else {
                GroupCommand::PostAll { group, paths, body: tail.to_owned() }
            }
        }
        _ => GroupCommand::Usage(group),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{Settings, Tab};

    fn tab(name: &str, path: &str, group: Option<&str>, home: bool) -> Tab {
        Tab { hidden: home, home, group: group.map(str::to_owned), ..Tab::new(name, path) }
    }

    fn sample() -> Settings {
        Settings {
            directory: "/w/child-a".into(),
            home: "/".into(),
            groups: vec!["feat".into(), "solo".into()],
            pinned: vec![tab("pinned-b", "/w/pinned-b", Some("feat"), false)],
            tabs: vec![
                tab("feat-home", "/w/feat-home", Some("feat"), true),
                tab("child-a", "/w/child-a", Some("feat"), false),
                tab("solo-home", "/w/solo-home", Some("solo"), true),
                tab("loose", "/w/loose", None, false),
            ],
            group_ids: Default::default(),
            bookmarks: Default::default(),
            commands: Default::default(),
            extra: Default::default(),
        }
    }

    #[test]
    fn group_home_o_opens_home_from_any_child_or_subdir() {
        let mut s = sample();
        assert_eq!(parse_group_command(&s, " home"), GroupCommand::OpenHome { group: "feat".into(), path: Some("/w/feat-home".into()) });
        assert_eq!(parse_group_command(&s, " home o"), GroupCommand::OpenHome { group: "feat".into(), path: Some("/w/feat-home".into()) });
        s.directory = "/w/pinned-b".into();
        assert_eq!(parse_group_command(&s, " HOME O"), GroupCommand::OpenHome { group: "feat".into(), path: Some("/w/feat-home".into()) });
        s.directory = "/w/child-a/nested/dir".into();
        assert_eq!(parse_group_command(&s, " home o"), GroupCommand::OpenHome { group: "feat".into(), path: Some("/w/feat-home".into()) });
    }

    #[test]
    fn group_home_message_targets_home() {
        let s = sample();
        assert_eq!(
            parse_group_command(&s, " home sync branches"),
            GroupCommand::PostHome { group: "feat".into(), path: Some("/w/feat-home".into()), body: "sync branches".into() }
        );
    }

    #[test]
    fn group_all_broadcasts_to_non_home_members_only() {
        let mut s = sample();
        assert_eq!(
            parse_group_command(&s, " all git status"),
            GroupCommand::PostAll {
                group: "feat".into(),
                paths: vec!["/w/pinned-b".into(), "/w/child-a".into()],
                body: "git status".into(),
            }
        );
        // Works from the home tab itself without targeting the home.
        s.directory = "/w/feat-home".into();
        assert_eq!(
            parse_group_command(&s, " all run tests"),
            GroupCommand::PostAll {
                group: "feat".into(),
                paths: vec!["/w/pinned-b".into(), "/w/child-a".into()],
                body: "run tests".into(),
            }
        );
        assert_eq!(parse_group_command(&s, " all"), GroupCommand::AllUsage("feat".into()));
    }

    #[test]
    fn group_command_handles_missing_group_home_or_members() {
        let mut s = sample();
        assert_eq!(parse_group_command(&s, ""), GroupCommand::Usage("feat".into()));
        assert_eq!(parse_group_command(&s, " bogus"), GroupCommand::Usage("feat".into()));

        s.directory = "/w/loose".into();
        assert_eq!(parse_group_command(&s, " home o"), GroupCommand::NotInGroup);

        s.directory = "/w/solo-home".into();
        assert_eq!(parse_group_command(&s, " all hi"), GroupCommand::NoMembers("solo".into()));

        s.tabs.retain(|t| !t.home);
        s.directory = "/w/child-a".into();
        assert_eq!(parse_group_command(&s, " home"), GroupCommand::OpenHome { group: "feat".into(), path: None });
        assert_eq!(parse_group_command(&s, " home o"), GroupCommand::OpenHome { group: "feat".into(), path: None });
        assert_eq!(
            parse_group_command(&s, " home sync"),
            GroupCommand::PostHome { group: "feat".into(), path: None, body: "sync".into() }
        );
    }

    #[test]
    fn named_group_subcommand_works_from_any_directory() {
        let mut s = sample();
        s.directory = "/w/loose".into();
        assert_eq!(
            parse_group_subcommand(&s, "feat".into(), " home o"),
            GroupCommand::OpenHome { group: "feat".into(), path: Some("/w/feat-home".into()) }
        );
        assert_eq!(
            parse_group_subcommand(&s, "feat".into(), " home"),
            GroupCommand::OpenHome { group: "feat".into(), path: Some("/w/feat-home".into()) }
        );
        assert_eq!(
            parse_group_subcommand(&s, "feat".into(), " all check"),
            GroupCommand::PostAll {
                group: "feat".into(),
                paths: vec!["/w/pinned-b".into(), "/w/child-a".into()],
                body: "check".into(),
            }
        );
    }
}
