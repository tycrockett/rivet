//! Rivet's terminal view: `nsh-base`'s virtualized terminal renderer extended
//! with inline Kitty graphics bands per row so images scroll, clip, resize,
//! and clear in lockstep with the grid.

use std::{
    cell::{Cell, RefCell},
    collections::HashMap,
    rc::Rc,
    time::Duration,
};

use nsh_base::{
    TerminalColor, TerminalEmulator, TerminalEmulatorEvent, TerminalLine, TerminalModes,
    TerminalRun, TerminalSize, TerminalStyle, input, theme,
};
use nsh_core::{
    element::measure_text,
    prelude::*,
    time::{Instant, now},
};
use unicode_width::UnicodeWidthChar;

use crate::{
    kitty::{RowImage, TermEmulator},
    state,
    theme::{self, Xterm},
};

/// Props of [`KittyTerminal`].
#[derive(Clone, Copy, PartialEq, Props)]
pub struct KittyTerminalProps {
    pub term_id: Prop<u64>,
    pub font_family: Prop<Option<SharedString>>,
    #[prop(default = Points(12.0))]
    pub font_size: Prop<Points>,
    #[prop(default = Points(14.0))]
    pub line_height: Prop<Points>,
    #[prop(default = 5000)]
    pub scrollback: Prop<u32>,
    pub accessibility_label: Prop<Option<SharedString>>,
}

/// Events emitted by [`KittyTerminal`].
#[derive(Debug, Clone, PartialEq, Event)]
pub enum KittyTermEvent {
    #[args(data)]
    Data(SharedString),
    #[args(cols, rows)]
    Resize(u32, u32),
    #[args(title)]
    TitleChange(SharedString),
    Bell,
}

/// The methods exposed on a mounted [`KittyTerminal`] component ref.
pub struct TermViewApi {
    term: Term,
}

#[methods]
impl TermViewApi {
    /// Feeds `data` (program output) into the terminal emulator and repaints.
    pub fn write(&self, data: String) {
        self.term.write(data.as_bytes());
    }

    /// Gives the terminal keyboard focus.
    pub fn focus(&self) {
        self.term.sink.focus();
    }
}

#[derive(Clone)]
struct Term {
    id: u64,
    emu: Rc<RefCell<TermEmulator>>,
    size: Rc<Cell<Option<TerminalSize>>>,
    pending: Rc<Cell<Option<(TerminalSize, Instant)>>>,
    rev: Signal<u64>,
    gfx_rev: Signal<u64>,
    cx: Scope<KittyTermEvent>,
    sink: ElementRef,
    focused: Signal<bool>,
    composition: Signal<Option<String>>,
    rows_frame: Signal<Bounds<Points>>,
    sink_text: Rc<RefCell<SinkText>>,
}

#[derive(Debug, Default)]
struct SinkText {
    sent: String,
    composing: bool,
    pending: Option<String>,
}

impl SinkText {
    fn changed(&mut self, text: &str) -> String {
        if self.composing {
            self.pending = Some(text.to_owned());
            return String::new();
        }
        self.commit(text)
    }

    fn composed(&mut self, composing: bool) -> String {
        self.composing = composing;
        if composing {
            return String::new();
        }
        match self.pending.take() {
            Some(text) => self.commit(&text),
            None => String::new(),
        }
    }

    fn commit(&mut self, text: &str) -> String {
        let shared: usize = self
            .sent
            .chars()
            .zip(text.chars())
            .take_while(|(a, b)| a == b)
            .map(|(a, _)| a.len_utf8())
            .sum();
        let typed = text[shared..].to_owned();
        text.clone_into(&mut self.sent);
        typed
    }
}

impl Term {
    fn write(&self, bytes: &[u8]) {
        let (events, bracketed, gfx) = {
            let mut emu = self.emu.borrow_mut();
            if !bytes.is_empty() {
                emu.feed(bytes);
            }
            (emu.take_events(), emu.modes().bracketed_paste, emu.graphics_rev())
        };
        state::set_bracketed(self.id, bracketed);
        self.rev.update(|r| *r += 1);
        if self.gfx_rev.get_untracked() != gfx {
            self.gfx_rev.set(gfx);
        }
        for event in events {
            match event {
                TerminalEmulatorEvent::Title(t) => self.cx.emit(KittyTermEvent::TitleChange(t.into())),
                TerminalEmulatorEvent::Bell => self.cx.emit(KittyTermEvent::Bell),
                TerminalEmulatorEvent::Reply(bytes) => self.send(&String::from_utf8_lossy(&bytes)),
                _ => {}
            }
        }
    }

    fn send(&self, data: &str) {
        if !data.is_empty() {
            self.cx.emit(KittyTermEvent::Data(data.to_owned().into()));
        }
    }

    fn resize(&self, size: TerminalSize) {
        if self.size.get().is_none() {
            return self.apply_size(size);
        }
        if self.size.get() == Some(size) {
            self.pending.set(None);
            return;
        }
        let at = now() + RESIZE_SETTLE;
        if self.pending.replace(Some((size, at))).is_none() {
            self.resize_after(RESIZE_SETTLE);
        }
    }

    fn resize_after(&self, delay: Duration) {
        let term = self.clone();
        set_timeout(delay, move || {
            let Some((size, at)) = term.pending.get() else {
                return;
            };
            let left = at.saturating_duration_since(now());
            if left.is_zero() {
                term.pending.set(None);
                term.apply_size(size);
            } else {
                term.resize_after(left);
            }
        });
    }

    fn apply_size(&self, size: TerminalSize) {
        if self.size.get() == Some(size) {
            return;
        }
        self.size.set(Some(size));
        self.emu.borrow_mut().resize(size);
        self.rev.update(|r| *r += 1);
        self.cx.emit(KittyTermEvent::Resize(size.cols as u32, size.rows as u32));
    }

    fn sink_changed(&self, text: &str) {
        let typed = self.sink_text.borrow_mut().changed(text);
        self.send(&typed);
    }

    fn sink_composed(&self, c: &Composition) {
        self.composition.set(c.composing.then(|| c.text.clone()));
        let typed = self.sink_text.borrow_mut().composed(c.composing);
        self.send(&typed);
    }

    fn paste(&self, text: &str) {
        let text = text.replace("\r\n", "\r").replace('\n', "\r");
        match self.emu.borrow().modes().bracketed_paste {
            true => self.send(&format!("\x1b[200~{text}\x1b[201~")),
            false => self.send(&text),
        }
    }

    fn bind_keys(&self) {
        let term = self.clone();
        effect(move || {
            if !term.focused.get() {
                return;
            }
            for (keys, bytes) in key_bindings(apple_keys()) {
                let term = term.clone();
                on_key_with(
                    keys,
                    KeyOptions {
                        when: nsh_core::keymap::When::Always,
                        repeat: true,
                        for_focus: true,
                        ..Default::default()
                    },
                    move |_| {
                        let modes = term.emu.borrow().modes();
                        term.send(&bytes.encode(modes));
                    },
                );
            }
        });
    }

    fn themed_line(&self, index: usize) -> TerminalLine {
        let xterm = theme::current().xterm;
        let fg = xterm.foreground;
        let mut line = self.emu.borrow().line(index);
        for run in &mut line.runs {
            let style = &mut run.style;
            style.fg = Some(map_color(
                &xterm,
                style.fg.unwrap_or(TerminalColor::Rgb((fg >> 16) as u8, (fg >> 8) as u8, fg as u8)),
            ));
            style.bg = style.bg.map(|c| map_color(&xterm, c));
        }
        line
    }
}

const RESIZE_SETTLE: Duration = Duration::from_millis(80);

fn map_color(xterm: &Xterm, c: TerminalColor) -> TerminalColor {
    match c {
        TerminalColor::Indexed(n) if n < 16 => {
            let v = xterm.ansi[n as usize];
            TerminalColor::Rgb((v >> 16) as u8, (v >> 8) as u8, v as u8)
        }
        other => other,
    }
}

fn font_css(family: &str, size: Points) -> String {
    let families = nsh_core::css_font_families(family);
    format!("{}px {}", size.0, if families.is_empty() { "monospace" } else { &families })
}

fn font_family(family: Option<SharedString>) -> SharedString {
    family.or_else(|| theme().font_mono.clone()).unwrap_or_else(|| "monospace".into())
}

#[component(methods = TermViewApi)]
pub fn KittyTerminal(props: KittyTerminalProps, cx: Scope<KittyTermEvent>) -> impl IntoElement {
    let id = props.term_id.get_untracked();
    let size = TerminalSize::default();
    let scrollback = props.scrollback.get_untracked() as usize;
    let emu = state::emulator(id, size, scrollback);
    let initial_gfx = emu.borrow().graphics_rev();
    let term = Term {
        id,
        emu,
        size: Rc::new(Cell::new(None)),
        pending: Rc::new(Cell::new(None)),
        rev: signal(0),
        gfx_rev: signal(initial_gfx),
        cx,
        sink: element_ref(),
        focused: signal(false),
        composition: signal(None),
        rows_frame: signal(Bounds::default()),
        sink_text: Rc::default(),
    };
    cx.methods(TermViewApi { term: term.clone() });
    term.bind_keys();

    let family = move || font_family(props.font_family.get());
    let font = computed(move || font_css(&family(), props.font_size.get()));
    let cell_width = computed(move || {
        let css = font_css(&family(), props.font_size.get());
        measure_text(&css, "0000000000") / 10.0
    });
    let lh = move || props.line_height.get();

    // Keep the emulator's cell dimensions in sync with font/zoom changes.
    let cell_emu = term.emu.clone();
    effect(move || {
        let cw = cell_width.get().0;
        let ch = props.line_height.get().0;
        cell_emu.borrow_mut().set_cell_size(cw, ch);
    });

    let count = {
        let term = term.clone();
        move || {
            term.rev.get();
            term.emu.borrow().line_count()
        }
    };
    let row_term = term.clone();
    let rows = virtual_list(count, move |at| row(row_term.clone(), props, font, cell_width, at))
        .alignment(ListAlignment::Bottom)
        .estimated_item_size(props.line_height.get_untracked());

    let (layout_term, press_term) = (term.clone(), term.clone());
    view()
        .overflow_hidden()
        .font_family(family)
        .text_size(move || Length::from(props.font_size.get()))
        .text_color(move || theme().foreground)
        .on_press(move |_: &PressEvent| press_term.sink.focus())
        .child(
            rows.selectable(true)
                .flex_1()
                .min_h(px(0.0))
                .on_layout(move |b: &Bounds<Points>| {
                    if layout_term.rows_frame.get_untracked() != *b {
                        layout_term.rows_frame.set(*b);
                    }
                    let (cw, lh) = (cell_width.get_untracked(), props.line_height.get_untracked());
                    if cw.0 <= 0.0 || lh.0 <= 0.0 {
                        return;
                    }
                    let cols = (b.size.width.0 / cw.0).floor().clamp(1.0, u16::MAX as f32) as u16;
                    let rows = (b.size.height.0 / lh.0).floor().clamp(1.0, u16::MAX as f32) as u16;
                    layout_term.resize(TerminalSize::new(cols, rows));
                }),
        )
        .child(sink(term, props, cell_width, lh))
}

fn image_layer(
    images: Memo<Vec<RowImage>>,
    cell_width: Memo<Points>,
    line_height: Prop<Points>,
    behind: bool,
) -> impl IntoElement {
    let has_any = move || {
        images.with(|list| list.iter().any(|img| if behind { img.z_index < 0 } else { img.z_index >= 0 }))
    };
    when(has_any, move || {
        dynamic(move || {
            let items: Vec<RowImage> = images
                .get()
                .into_iter()
                .filter(|img| if behind { img.z_index < 0 } else { img.z_index >= 0 })
                .collect();
        let cw = cell_width.get().0;
        let lh = line_height.get().0;
        let bands: Vec<AnyElement> = items
            .into_iter()
            .map(|img| {
                let x = cw * img.col as f32;
                let w = cw * img.cols as f32;
                let full_h = lh * img.total_rows as f32;
                let top = -(img.row_offset as f32 * lh);
                view()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(px(x))
                    .w(px(w))
                    .overflow_hidden()
                    .pointer_events(PointerEvents::None)
                    .child(
                        image(img.src)
                            .absolute()
                            .left_0()
                            .top(px(top))
                            .w(px(w))
                            .h(px(full_h))
                            .object_fit(ResizeMode::Contain)
                            .object_top_left(),
                    )
                    .into_element()
            })
            .collect();
        view()
            .absolute()
            .top_0()
            .bottom_0()
            .left_0()
            .right_0()
            .pointer_events(PointerEvents::None)
            .children(bands)
            .into_element()
        })
    })
}

fn row(
    term: Term,
    props: KittyTerminalProps,
    font: Memo<String>,
    cell_width: Memo<Points>,
    at: Position,
) -> impl IntoElement {
    let line = {
        let term = term.clone();
        computed(move || {
            term.rev.get();
            term.themed_line(at.index())
        })
    };
    let row_images = {
        let term = term.clone();
        computed(move || {
            term.gfx_rev.get();
            term.emu.borrow().row_images(at.index())
        })
    };
    let caret = {
        let term = term.clone();
        computed(move || {
            term.rev.get();
            let emu = term.emu.borrow();
            let first_screen = emu
                .line_count()
                .checked_sub(term.size.get().unwrap_or_default().rows as usize)?;
            let at_cursor = emu.cursor_position();
            (at.index() == first_screen + at_cursor.row as usize).then_some(at_cursor.col)
        })
    };
    let composition = term.composition;
    let composing = computed(move || {
        caret.get()?;
        composition.get().filter(|text| !text.is_empty())
    });
    let cursor = computed(move || {
        if composition.with(Option::is_some) {
            return None;
        }
        term.rev.get();
        let emu = term.emu.borrow();
        let rows = term.size.get().unwrap_or_default().rows;
        let first_screen = emu.line_count().checked_sub(rows as usize)?;
        let cursor = emu.cursor()?;
        (at.index() == first_screen + cursor.row as usize).then_some(cursor.col)
    });
    let backgrounds = line;
    view()
        .h(move || Length::from(props.line_height.get()))
        .justify_center()
        // 1. Cell backgrounds
        .child(dynamic(move || {
            let cw = cell_width.get();
            let mut col = 0usize;
            let mut boxes = Vec::new();
            for run in backgrounds.get().runs {
                let cols = text_width(&run.text);
                if let (_, Some(bg)) = colors(run.style) {
                    boxes.push(
                        view()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left(Length::from(cw * col as f32))
                            .w(Length::from(cw * cols as f32))
                            .bg(bg)
                            .into_element(),
                    );
                }
                col += cols;
            }
            view()
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .right_0()
                .pointer_events(PointerEvents::None)
                .children(boxes)
        }))
        // 2. Kitty images behind text (z < 0)
        .child(image_layer(row_images, cell_width, props.line_height, true))
        // 3. Text runs
        .child(dynamic(move || {
            let cw = cell_width.get().0;
            let font = font.get();
            let line = line.get();
            let parts = segments(&line, cw, |g| advance(&font, g));
            if parts.is_empty() {
                return text("").select_text().into_element();
            }
            view()
                .absolute()
                .top_0()
                .bottom_0()
                .left_0()
                .right_0()
                .justify_center()
                .children(
                    parts
                        .into_iter()
                        .enumerate()
                        .map(|(i, part)| {
                            text("")
                                .select_text()
                                .when(i > 0, |t| t.continues_text(true))
                                .absolute()
                                .left(px(part.x))
                                .when(part.spacing != 0.0, |t| t.letter_spacing(px(part.spacing)))
                                .children(part.runs.into_iter().map(run_view).collect::<Vec<_>>())
                                .into_element()
                        })
                        .collect::<Vec<_>>(),
                )
                .into_element()
        }))
        // 4. Kitty images in front of text (z >= 0)
        .child(image_layer(row_images, cell_width, props.line_height, false))
        // 5. IME composition
        .child(when(
            move || composing.with(Option::is_some),
            move || {
                view()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(move || Length::from(cell_width.get() * caret.get().unwrap_or(0) as f32))
                    .justify_center()
                    .bg(move || theme().background)
                    .pointer_events(PointerEvents::None)
                    .child(text(move || SharedString::from(composing.get().unwrap_or_default())).underline())
            },
        ))
        // 6. Block cursor
        .child(when(
            move || cursor.get().is_some(),
            move || {
                view()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .left(move || Length::from(cell_width.get() * cursor.get().unwrap_or(0) as f32))
                    .w(move || Length::from(cell_width.get()))
                    .pointer_events(PointerEvents::None)
                    .bg(move || Hsla::from(rgb(theme::current().xterm.cursor)))
            },
        ))
}

#[derive(Debug, PartialEq)]
struct Segment {
    x: f32,
    spacing: f32,
    runs: Vec<TerminalRun>,
}

fn segments(line: &TerminalLine, cell: f32, mut advance: impl FnMut(&str) -> f32) -> Vec<Segment> {
    #[derive(PartialEq, Clone, Copy)]
    enum Kind {
        Narrow,
        Wide(i32),
    }
    let mut out: Vec<(Kind, bool, Segment)> = Vec::new();
    let mut col = 0usize;
    for run in &line.runs {
        let mut cells: Vec<&str> = Vec::new();
        let mut start = 0;
        for (i, c) in run.text.char_indices() {
            if i > start && c.width().unwrap_or(0) > 0 {
                cells.push(&run.text[start..i]);
                start = i;
            }
        }
        if start < run.text.len() {
            cells.push(&run.text[start..]);
        }
        for g in cells {
            let width = text_width(g);
            let kind = match width >= 2 {
                true => Kind::Wide((advance(g) * 100.0).round() as i32),
                false => Kind::Narrow,
            };
            let open = matches!(out.last(), Some((k, closed, _)) if *k == kind && !closed);
            if !open {
                let (x, spacing) = match kind {
                    Kind::Narrow => (cell * col as f32, 0.0),
                    Kind::Wide(adv) => {
                        let spacing = 2.0 * cell - adv as f32 / 100.0;
                        (cell * col as f32 + spacing / 2.0, spacing)
                    }
                };
                out.push((kind, false, Segment { x, spacing, runs: Vec::new() }));
            }
            let (_, closed, segment) = out.last_mut().expect("a segment");
            match segment.runs.last_mut() {
                Some(last) if last.style == run.style => last.text.push_str(g),
                _ => segment.runs.push(TerminalRun::new(g, run.style)),
            }
            *closed = kind != Kind::Narrow && g.ends_with('\u{200D}');
            col += width;
        }
    }
    out.into_iter().map(|(_, _, segment)| segment).collect()
}

thread_local! {
    static ADVANCES: RefCell<HashMap<(String, String), f32>> = RefCell::new(HashMap::new());
}

fn advance(font: &str, grapheme: &str) -> f32 {
    let key = (font.to_owned(), grapheme.to_owned());
    if let Some(width) = ADVANCES.with_borrow(|a| a.get(&key).copied()) {
        return width;
    }
    let width = measure_text(font, grapheme).0;
    ADVANCES.with_borrow_mut(|a| a.insert(key, width));
    width
}

fn text_width(text: &str) -> usize {
    text.chars().map(|c| c.width().unwrap_or(0)).sum()
}

fn colors(s: TerminalStyle) -> (Option<AdaptiveColor>, Option<AdaptiveColor>) {
    let (fg, bg) = (
        s.fg.map(|c| AdaptiveColor::from(term_color(c))),
        s.bg.map(|c| AdaptiveColor::from(term_color(c))),
    );
    if !s.inverse {
        return (fg, bg);
    }
    let theme = theme();
    (Some(bg.unwrap_or(theme.background)), Some(fg.unwrap_or(theme.foreground)))
}

fn run_view(run: TerminalRun) -> AnyElement {
    let s = run.style;
    let mut el = text(run.text);
    if let (Some(fg), _) = colors(s) {
        el = el.text_color(fg);
    }
    if s.bold {
        el = el.font_weight(FontWeight::BOLD);
    }
    if s.italic {
        el = el.italic();
    }
    if s.underline {
        el = el.underline();
    }
    if s.strikethrough {
        el = el.line_through();
    }
    if s.dim || s.hidden {
        el = el.opacity(if s.hidden { 0.0 } else { 0.6 });
    }
    el.into_element()
}

const ANSI: [u32; 16] = [
    0x000000, 0xcd3131, 0x0dbc79, 0xe5e510, 0x2472c8, 0xbc3fbc, 0x11a8cd, 0xe5e5e5, 0x666666,
    0xf14c4c, 0x23d18b, 0xf5f543, 0x3b8eea, 0xd670d6, 0x29b8db, 0xffffff,
];

fn term_color(c: TerminalColor) -> Hsla {
    let hex = match c {
        TerminalColor::Rgb(r, g, b) => (r as u32) << 16 | (g as u32) << 8 | b as u32,
        TerminalColor::Indexed(n) => indexed(n),
    };
    rgb(hex).into()
}

fn indexed(n: u8) -> u32 {
    match n {
        0..=15 => ANSI[n as usize],
        16..=231 => {
            let n = n - 16;
            let level = |v: u8| if v == 0 { 0 } else { 55 + v as u32 * 40 };
            level(n / 36) << 16 | level(n / 6 % 6) << 8 | level(n % 6)
        }
        _ => {
            let v = 8 + (n - 232) as u32 * 10;
            v << 16 | v << 8 | v
        }
    }
}

fn sink(
    term: Term,
    props: KittyTerminalProps,
    cell_width: Memo<Points>,
    lh: impl Fn() -> Points + 'static,
) -> impl IntoElement {
    let (change, compose, paste, focus, blur) =
        (term.clone(), term.clone(), term.clone(), term.clone(), term.clone());
    let place = {
        let term = term.clone();
        computed(move || {
            term.rev.get();
            let at = term.emu.borrow().cursor_position();
            let frame = term.rows_frame.get();
            let lh = props.line_height.get();
            let rows = term.size.get().unwrap_or_default().rows as f32;
            let above = (frame.size.height - lh * rows).max(Points(0.0));
            point(frame.origin.x + cell_width.get() * at.col as f32, frame.origin.y + above + lh * at.row as f32)
        })
    };
    input()
        .element_ref(&term.sink)
        .absolute()
        .left(move || Length::from(place.get().x))
        .top(move || Length::from(place.get().y))
        .w(px(1.0))
        .h(move || Length::from(lh()))
        .pointer_events(PointerEvents::None)
        .p_0()
        .border(px(0.0))
        .bg(AdaptiveColor::TRANSPARENT)
        .text_color(AdaptiveColor::TRANSPARENT)
        .opacity(0.02)
        .caret(false)
        .auto_correct(false)
        .auto_capitalize(AutoCapitalize::None)
        .paste_behavior(PasteBehavior::Report)
        .value(String::new())
        .label(move || props.accessibility_label.get().unwrap_or_default())
        .on_change(move |text: &str| change.sink_changed(text))
        .on_composition_change(move |c: &Composition| compose.sink_composed(c))
        .on_paste(move |p: &PasteEvent| paste.paste(&p.text))
        .on_focus(move || focus.focused.set(true))
        .on_blur(move || blur.focused.set(false))
}

#[derive(Debug, Clone, Copy)]
enum KeyBytes {
    Fixed(&'static str),
    Cursor(char),
}

impl KeyBytes {
    fn encode(self, modes: TerminalModes) -> String {
        match self {
            KeyBytes::Fixed(s) => s.to_owned(),
            KeyBytes::Cursor(c) if modes.application_cursor => format!("\x1bO{c}"),
            KeyBytes::Cursor(c) => format!("\x1b[{c}"),
        }
    }
}

const CTRL: [&str; 26] = [
    "\x01", "\x02", "\x03", "\x04", "\x05", "\x06", "\x07", "\x08", "\x09", "\x0a", "\x0b", "\x0c",
    "\x0d", "\x0e", "\x0f", "\x10", "\x11", "\x12", "\x13", "\x14", "\x15", "\x16", "\x17", "\x18",
    "\x19", "\x1a",
];

const CTRL_KEYS: [&str; 26] = [
    "ctrl+a", "ctrl+b", "ctrl+c", "ctrl+d", "ctrl+e", "ctrl+f", "ctrl+g", "ctrl+h", "ctrl+i",
    "ctrl+j", "ctrl+k", "ctrl+l", "ctrl+m", "ctrl+n", "ctrl+o", "ctrl+p", "ctrl+q", "ctrl+r",
    "ctrl+s", "ctrl+t", "ctrl+u", "ctrl+v", "ctrl+w", "ctrl+x", "ctrl+y", "ctrl+z",
];

const APPLE_LINE_EDITING: [(&str, &str); 3] = [
    ("cmd+backspace", "\x15"),
    ("cmd+left", "\x01"),
    ("cmd+right", "\x05"),
];

fn key_bindings(apple: bool) -> Vec<(&'static str, KeyBytes)> {
    use KeyBytes::*;
    let mut out = vec![
        ("enter", Fixed("\r")),
        ("backspace", Fixed("\x7f")),
        ("tab", Fixed("\t")),
        ("shift+tab", Fixed("\x1b[Z")),
        ("escape", Fixed("\x1b")),
        ("up", Cursor('A')),
        ("down", Cursor('B')),
        ("right", Cursor('C')),
        ("left", Cursor('D')),
        ("home", Cursor('H')),
        ("end", Cursor('F')),
        ("delete", Fixed("\x1b[3~")),
        ("pageup", Fixed("\x1b[5~")),
        ("pagedown", Fixed("\x1b[6~")),
        ("alt+left", Fixed("\x1bb")),
        ("alt+right", Fixed("\x1bf")),
        ("alt+backspace", Fixed("\x1b\x7f")),
    ];
    for (keys, bytes) in CTRL_KEYS.iter().zip(CTRL) {
        if !apple && *keys == "ctrl+q" {
            continue;
        }
        out.push((keys, Fixed(bytes)));
    }
    if apple {
        out.extend(APPLE_LINE_EDITING.iter().map(|&(keys, bytes)| (keys, Fixed(bytes))));
    }
    out
}
