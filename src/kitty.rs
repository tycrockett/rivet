//! Kitty graphics protocol (APC G) parser, image store, and placement tracker.
//!
//! Covers the subset used by `omp`, `kitten icat`, `viu`, `chafa`, and `yazi`:
//! - `a=q` capability queries (replying `\x1b_Gi=<id>;OK\x1b\\` in exact stream order)
//! - `a=t` (transmit), `a=T` (transmit + display), `a=p` (put), `a=d` (delete)
//! - Formats `f=100` (PNG), `f=32` (RGBA), `f=24` (RGB)
//! - Media `t=d` (direct base64), `t=f` (file), `t=t` (temp file, removed after load)
//! - Compression `o=z` (zlib) and chunked transfers (`m=1` … `m=0`)
//! - Sizing (`c`, `r`), cursor movement (`C=0`/`C=1`), quietness (`q=0`/`1`/`2`), z-index (`z`)
//! - Scrollback anchoring, `ED 2`/`ED 3`/`RIS` cleanup, and alternate-screen isolation.

use std::{
    collections::{HashMap, VecDeque},
    io::Read,
    path::{Path, PathBuf},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use flate2::read::ZlibDecoder;
use nsh_base::{TerminalEmulator, TerminalEmulatorEvent, TerminalSize, VtEmulator};
use nsh_core::{element::ImageSrc, prelude::SharedString};

/// Cap on a single APC payload (or accumulated chunked transfer): 64 MiB.
const MAX_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Cap on decoded pixel buffer size (256 MiB, e.g. 8192×8192 RGBA).
const MAX_DECODED_BYTES: usize = 256 * 1024 * 1024;
/// Max stored images per terminal before evicting oldest.
const MAX_IMAGES: usize = 64;
/// Max total raw payload bytes cached per terminal.
const MAX_CACHE_BYTES: usize = 64 * 1024 * 1024;
/// Max active placements per screen layer.
const MAX_PLACEMENTS: usize = 256;

/// One transmitted image held in memory, ready to render by `nsh-core::image()`.
#[derive(Clone)]
pub struct StoredImage {
    pub id: u32,
    pub src: ImageSrc,
    pub width: u32,
    pub height: u32,
    bytes_len: usize,
}

/// One placed image anchored to an absolute line index in the terminal's
/// `0..line_count()` buffer (`scrollback + screen`).
#[derive(Clone, Debug, PartialEq)]
pub struct Placement {
    pub key: u64,
    pub image_id: u32,
    pub placement_id: u32,
    pub src: ImageSrc,
    /// Top visible line in `0..line_count()` (0 = oldest scrollback line).
    pub abs_row: usize,
    /// Left column (0-based).
    pub col: usize,
    /// Width in terminal cells.
    pub cols: usize,
    /// Remaining visible height in terminal cells.
    pub rows: usize,
    /// Original total height in cells (for rendering bands after top crop).
    pub total_rows: usize,
    /// Rows already evicted off the top of scrollback.
    pub top_crop: usize,
    /// Kitty z-index (`< 0` behind text, `>= 0` in front of text).
    pub z_index: i32,
}

/// Slice of a [`Placement`] intersecting a specific terminal row `abs_row`.
#[derive(Clone, Debug, PartialEq)]
pub struct RowImage {
    pub key: u64,
    pub src: ImageSrc,
    pub col: usize,
    pub cols: usize,
    /// Original total rows of the image (determines rendered image height).
    pub total_rows: usize,
    /// 0-based row index within the original image (`0..total_rows`).
    pub row_offset: usize,
    pub z_index: i32,
}

/// Parsed Kitty control parameters (`k=v,k=v,...`).
#[derive(Debug, Default, Clone)]
struct Params {
    action: Option<char>,
    quiet: u8,
    format: Option<u32>,
    medium: Option<char>,
    compression: Option<char>,
    more: bool,
    image_id: u32,
    image_number: u32,
    placement_id: u32,
    width: u32,
    height: u32,
    cols: Option<u32>,
    rows: Option<u32>,
    x: Option<u32>,
    y: Option<u32>,
    z: i32,
    no_cursor_move: bool,
    delete: Option<char>,
}

impl Params {
    fn parse(raw: &[u8]) -> Self {
        let mut p = Self::default();
        let Ok(s) = std::str::from_utf8(raw) else {
            return p;
        };
        for pair in s.split(',') {
            let Some((k, v)) = pair.split_once('=') else {
                continue;
            };
            match k {
                "a" => p.action = v.chars().next(),
                "q" => p.quiet = v.parse().unwrap_or(0),
                "f" => p.format = v.parse().ok(),
                "t" => p.medium = v.chars().next(),
                "o" => p.compression = v.chars().next(),
                "m" => p.more = v == "1",
                "i" => p.image_id = v.parse().unwrap_or(0),
                "I" => p.image_number = v.parse().unwrap_or(0),
                "p" => p.placement_id = v.parse().unwrap_or(0),
                "s" => p.width = v.parse().unwrap_or(0),
                "v" => p.height = v.parse().unwrap_or(0),
                "c" => p.cols = v.parse::<u32>().ok().filter(|&n| n > 0),
                "r" => p.rows = v.parse::<u32>().ok().filter(|&n| n > 0),
                "x" => p.x = v.parse().ok(),
                "y" => p.y = v.parse().ok(),
                "z" => p.z = v.parse().unwrap_or(0),
                "C" => p.no_cursor_move = v == "1",
                "d" => p.delete = v.chars().next(),
                _ => {}
            }
        }
        p
    }
}

/// In-progress multi-chunk transfer (`m=1` ... `m=0`).
struct PendingTransfer {
    params: Params,
    payload: Vec<u8>,
    overflowed: bool,
}

/// Streaming byte scanner splitting `ESC _ G ... (ESC \ | BEL)` out of raw PTY output.
#[derive(Default)]
struct ApcScanner {
    state: ScanState,
    buf: Vec<u8>,
    overflowed: bool,
}

#[derive(Default, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    #[default]
    Normal,
    Esc,
    ApcStart,
    Kitty,
    KittyEsc,
}

enum ScanItem {
    Text(Vec<u8>),
    Kitty(Vec<u8>),
}

impl ApcScanner {
    fn feed(&mut self, bytes: &[u8]) -> Vec<ScanItem> {
        let mut out: Vec<ScanItem> = Vec::new();
        let mut text = Vec::new();
        let flush_text = |out: &mut Vec<ScanItem>, text: &mut Vec<u8>| {
            if !text.is_empty() {
                out.push(ScanItem::Text(std::mem::take(text)));
            }
        };

        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            match self.state {
                ScanState::Normal => {
                    if b == 0x1b {
                        self.state = ScanState::Esc;
                    } else {
                        text.push(b);
                    }
                    i += 1;
                }
                ScanState::Esc => {
                    if b == b'_' {
                        self.state = ScanState::ApcStart;
                        i += 1;
                    } else {
                        text.push(0x1b);
                        self.state = ScanState::Normal;
                        // Re-process `b` in Normal state.
                    }
                }
                ScanState::ApcStart => {
                    if b == b'G' {
                        flush_text(&mut out, &mut text);
                        self.buf.clear();
                        self.overflowed = false;
                        self.state = ScanState::Kitty;
                        i += 1;
                    } else {
                        text.push(0x1b);
                        text.push(b'_');
                        self.state = ScanState::Normal;
                        // Re-process `b` in Normal state.
                    }
                }
                ScanState::Kitty => {
                    if b == 0x07 {
                        if !self.overflowed {
                            out.push(ScanItem::Kitty(std::mem::take(&mut self.buf)));
                        } else {
                            self.buf.clear();
                            self.overflowed = false;
                        }
                        self.state = ScanState::Normal;
                    } else if b == 0x1b {
                        self.state = ScanState::KittyEsc;
                    } else if !self.overflowed {
                        if self.buf.len() < MAX_PAYLOAD_BYTES {
                            self.buf.push(b);
                        } else {
                            self.overflowed = true;
                            self.buf.clear();
                        }
                    }
                    i += 1;
                }
                ScanState::KittyEsc => {
                    if b == b'\\' {
                        if !self.overflowed {
                            out.push(ScanItem::Kitty(std::mem::take(&mut self.buf)));
                        } else {
                            self.buf.clear();
                            self.overflowed = false;
                        }
                        self.state = ScanState::Normal;
                        i += 1;
                    } else if b == 0x1b {
                        // Stay in KittyEsc (previous ESC was stray inside APC).
                        i += 1;
                    } else {
                        // Interrupted APC: drop partial graphics sequence and resume Normal at `ESC b`.
                        self.buf.clear();
                        self.overflowed = false;
                        text.push(0x1b);
                        self.state = ScanState::Normal;
                    }
                }
            }
        }
        flush_text(&mut out, &mut text);
        out
    }
}

/// Lightweight scanner over non-APC terminal bytes to detect screen clears,
/// scrollback wipes, full resets, and alternate-screen transitions in exact order.
#[derive(Default)]
struct ControlScanner {
    tail: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ControlEvent {
    Reset,
    ClearScreen,
    ClearScrollback,
    EnterAltScreen,
    LeaveAltScreen,
    QueryCellSize,
    QueryWindowSize,
}

enum ControlOp {
    Bytes(Vec<u8>),
    Event(ControlEvent),
}

impl ControlScanner {
    /// Splits `input` into byte spans and control events so `VtEmulator` and
    /// Kitty placements stay synchronized at every clear/reset/alt-screen boundary.
    fn scan(&mut self, input: &[u8]) -> Vec<ControlOp> {
        let mut owned;
        let data: &[u8] = if self.tail.is_empty() {
            input
        } else {
            owned = std::mem::take(&mut self.tail);
            owned.extend_from_slice(input);
            &owned
        };

        let mut out = Vec::new();
        let mut cursor = 0;
        let mut i = 0;
        while i < data.len() {
            if data[i] != 0x1b {
                i += 1;
                continue;
            }
            if i + 1 >= data.len() {
                if cursor < i {
                    out.push(ControlOp::Bytes(data[cursor..i].to_vec()));
                }
                self.tail.extend_from_slice(&data[i..]);
                return out;
            }
            match data[i + 1] {
                b'c' => {
                    let end = i + 2;
                    out.push(ControlOp::Bytes(data[cursor..end].to_vec()));
                    out.push(ControlOp::Event(ControlEvent::Reset));
                    cursor = end;
                    i = end;
                }
                b'[' => {
                    let mut j = i + 2;
                    while j < data.len() && !(0x40..=0x7e).contains(&data[j]) {
                        if j - i > 64 {
                            break;
                        }
                        j += 1;
                    }
                    if j >= data.len() {
                        if data.len() - i <= 64 {
                            if cursor < i {
                                out.push(ControlOp::Bytes(data[cursor..i].to_vec()));
                            }
                            self.tail.extend_from_slice(&data[i..]);
                            return out;
                        }
                        i += 1;
                        continue;
                    }
                    let final_byte = data[j];
                    let params = &data[i + 2..j];
                    let end = j + 1;
                    let ev = match final_byte {
                        b'J' => match params {
                            b"2" => Some(ControlEvent::ClearScreen),
                            b"3" => Some(ControlEvent::ClearScrollback),
                            _ => None,
                        },
                        b'h' | b'l' if params.starts_with(b"?") => {
                            let is_alt = std::str::from_utf8(&params[1..]).ok().is_some_and(|s| {
                                s.split(';').any(|p| matches!(p, "47" | "1047" | "1049"))
                            });
                            if is_alt {
                                Some(if final_byte == b'h' {
                                    ControlEvent::EnterAltScreen
                                } else {
                                    ControlEvent::LeaveAltScreen
                                })
                            } else {
                                None
                            }
                        }
                        b't' => match params {
                            b"16" => Some(ControlEvent::QueryCellSize),
                            b"14" => Some(ControlEvent::QueryWindowSize),
                            _ => None,
                        },
                        _ => None,
                    };
                    if let Some(ev) = ev {
                        out.push(ControlOp::Bytes(data[cursor..end].to_vec()));
                        out.push(ControlOp::Event(ev));
                        cursor = end;
                    }
                    i = end;
                }
                _ => {
                    i += 1;
                }
            }
        }
        if cursor < data.len() {
            out.push(ControlOp::Bytes(data[cursor..].to_vec()));
        }
        out
    }
}

/// Complete terminal emulator combining `nsh_base::VtEmulator` with Kitty
/// graphics protocol support. Shared across mounts of a terminal tab.
pub struct TermEmulator {
    vt: VtEmulator,
    size: TerminalSize,
    max_scrollback: usize,
    /// Current logical cell size `(width, height)` in points (for auto-sizing).
    cell_px: (f32, f32),
    scanner: ApcScanner,
    ctrl: ControlScanner,
    pending: Option<PendingTransfer>,
    images: HashMap<u32, StoredImage>,
    image_order: VecDeque<u32>,
    cache_bytes: usize,
    next_image_id: u32,
    next_placement_key: u64,
    primary_placements: Vec<Placement>,
    alt_placements: Vec<Placement>,
    in_alt_screen: bool,
    events: Vec<TerminalEmulatorEvent>,
    /// Bumped whenever placements change (so views can detect image updates).
    graphics_rev: u64,
}

impl TermEmulator {
    pub fn new(size: TerminalSize, max_scrollback: usize) -> Self {
        let size = TerminalSize::new(size.cols.max(1), size.rows.max(1));
        Self {
            vt: VtEmulator::new(size, max_scrollback),
            size,
            max_scrollback,
            cell_px: (7.2, 14.0),
            scanner: ApcScanner::default(),
            ctrl: ControlScanner::default(),
            pending: None,
            images: HashMap::new(),
            image_order: VecDeque::new(),
            cache_bytes: 0,
            next_image_id: 1,
            next_placement_key: 1,
            primary_placements: Vec::new(),
            alt_placements: Vec::new(),
            in_alt_screen: false,
            events: Vec::new(),
            graphics_rev: 0,
        }
    }

    /// Updates the cell dimensions (in points) used to size images when `c` or
    /// `r` is omitted.
    pub fn set_cell_size(&mut self, width: f32, height: f32) {
        if width > 0.0 && height > 0.0 {
            self.cell_px = (width, height);
        }
    }

    pub fn graphics_rev(&self) -> u64 {
        self.graphics_rev
    }

    /// Active placements for the currently displayed screen (primary or alt).
    pub fn placements(&self) -> &[Placement] {
        if self.in_alt_screen {
            &self.alt_placements
        } else {
            &self.primary_placements
        }
    }

    fn placements_mut(&mut self) -> &mut Vec<Placement> {
        if self.in_alt_screen {
            &mut self.alt_placements
        } else {
            &mut self.primary_placements
        }
    }

    /// Image bands intersecting absolute line `abs_row`, sorted by `(z_index, key)`.
    pub fn row_images(&self, abs_row: usize) -> Vec<RowImage> {
        let mut out: Vec<RowImage> = self
            .placements()
            .iter()
            .filter(|p| abs_row >= p.abs_row && abs_row < p.abs_row + p.rows)
            .map(|p| RowImage {
                key: p.key,
                src: p.src.clone(),
                col: p.col,
                cols: p.cols,
                total_rows: p.total_rows,
                row_offset: p.top_crop + (abs_row - p.abs_row),
                z_index: p.z_index,
            })
            .collect();
        out.sort_by_key(|r| (r.z_index, r.key));
        out
    }

    fn scrollback_len(&self) -> usize {
        self.vt.line_count().saturating_sub(self.size.rows as usize)
    }

    fn drain_vt_events(&mut self) {
        self.events.extend(self.vt.take_events());
    }

    /// Feeds non-APC bytes to `VtEmulator` while tracking scrollback evictions
    /// (at cap) and screen/scrollback clear or alt-screen boundaries.
    fn feed_text(&mut self, bytes: &[u8]) {
        let ops = self.ctrl.scan(bytes);
        let mut old_scrollback = self.scrollback_len();
        for op in ops {
            match op {
                ControlOp::Bytes(b) => {
                    old_scrollback = self.scrollback_len();
                    self.feed_vt_bytes(&b);
                }
                ControlOp::Event(ev) => self.apply_control(ev, old_scrollback),
            }
        }
    }

    fn feed_vt_bytes(&mut self, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        // Only pay per-LF tracking when primary placements exist and this chunk
        // can actually reach or exceed `max_scrollback`.
        let may_evict = !self.in_alt_screen
            && self.max_scrollback > 0
            && !self.primary_placements.is_empty()
            && {
                let lfs = bytes.iter().filter(|&&b| matches!(b, 0x0a..=0x0c)).count();
                lfs > 0 && self.scrollback_len() + lfs > self.max_scrollback
            };

        if !may_evict {
            self.vt.feed(bytes);
            self.drain_vt_events();
            return;
        }

        let mut start = 0;
        let mut evicted = 0usize;
        let bottom = self.size.rows.saturating_sub(1);
        for (idx, &b) in bytes.iter().enumerate() {
            if matches!(b, 0x0a..=0x0c) {
                if start < idx {
                    self.vt.feed(&bytes[start..idx]);
                }
                let at_cap = self.scrollback_len() >= self.max_scrollback;
                let was_bottom = self.vt.cursor_position().row >= bottom;
                self.vt.feed(&bytes[idx..=idx]);
                if at_cap && was_bottom {
                    evicted += 1;
                }
                start = idx + 1;
            }
        }
        if start < bytes.len() {
            self.vt.feed(&bytes[start..]);
        }
        self.drain_vt_events();
        if evicted > 0 {
            self.shift_primary_up(evicted);
        }
    }

    fn shift_primary_up(&mut self, lines: usize) {
        if lines == 0 || self.primary_placements.is_empty() {
            return;
        }
        self.primary_placements.retain_mut(|p| {
            if p.abs_row + p.rows <= lines {
                return false;
            }
            if p.abs_row >= lines {
                p.abs_row -= lines;
            } else {
                let cut = lines - p.abs_row;
                p.abs_row = 0;
                p.top_crop += cut;
                p.rows = p.rows.saturating_sub(cut);
            }
            p.rows > 0
        });
        self.graphics_rev += 1;
    }

    fn apply_control(&mut self, ev: ControlEvent, old_scrollback: usize) {
        match ev {
            ControlEvent::Reset => {
                self.images.clear();
                self.image_order.clear();
                self.cache_bytes = 0;
                self.primary_placements.clear();
                self.alt_placements.clear();
                self.in_alt_screen = false;
                self.pending = None;
                self.graphics_rev += 1;
            }
            ControlEvent::ClearScreen => {
                let first_screen = self.scrollback_len();
                let before = self.placements().len();
                self.placements_mut()
                    .retain(|p| p.abs_row + p.rows <= first_screen);
                if self.placements().len() != before {
                    self.graphics_rev += 1;
                }
            }
            ControlEvent::ClearScrollback => {
                // `VtEmulator` already ran `scrollback.clear()`, removing `old_scrollback`
                // lines above the screen: shift surviving screen placements down by that amount.
                self.shift_primary_up(old_scrollback);
            }
            ControlEvent::EnterAltScreen => {
                if !self.in_alt_screen {
                    self.in_alt_screen = true;
                    self.alt_placements.clear();
                    self.graphics_rev += 1;
                }
            }
            ControlEvent::LeaveAltScreen => {
                if self.in_alt_screen {
                    self.in_alt_screen = false;
                    self.alt_placements.clear();
                    self.graphics_rev += 1;
                }
            }
            ControlEvent::QueryCellSize => {
                let w = self.cell_px.0.round().max(1.0) as u32;
                let h = self.cell_px.1.round().max(1.0) as u32;
                self.events.push(TerminalEmulatorEvent::Reply(format!("\x1b[6;{h};{w}t").into_bytes()));
            }
            ControlEvent::QueryWindowSize => {
                let w = (self.cell_px.0 * self.size.cols as f32).round().max(1.0) as u32;
                let h = (self.cell_px.1 * self.size.rows as f32).round().max(1.0) as u32;
                self.events.push(TerminalEmulatorEvent::Reply(format!("\x1b[4;{h};{w}t").into_bytes()));
            }
        }
    }

    /// Handles one complete `APC G <control>;<payload> ST` command.
    fn handle_kitty(&mut self, raw: &[u8]) {
        let (ctrl_bytes, payload_bytes) = match raw.iter().position(|&b| b == b';') {
            Some(pos) => (&raw[..pos], &raw[pos + 1..]),
            None => (raw, &[][..]),
        };
        let params = Params::parse(ctrl_bytes);

        // Non-chunked standalone commands (`a=q`, `a=d`, `a=p`) can arrive anytime.
        if !params.more
            && self.pending.is_none()
            && matches!(params.action, Some('q') | Some('d') | Some('p'))
        {
            match params.action {
                Some('q') => self.handle_query(&params, payload_bytes),
                Some('d') => self.handle_delete(&params),
                Some('p') => self.handle_put(&params),
                _ => {}
            }
            return;
        }

        // Allow `a=q` or `a=d` even while a chunked transfer is open.
        if matches!(params.action, Some('q')) {
            self.handle_query(&params, payload_bytes);
            return;
        }
        if matches!(params.action, Some('d')) {
            self.handle_delete(&params);
            return;
        }

        // Chunked transfer accumulation (`m=1` ... `m=0`).
        if let Some(mut transfer) = self.pending.take() {
            if !transfer.overflowed {
                if transfer.payload.len() + payload_bytes.len() <= MAX_PAYLOAD_BYTES {
                    transfer.payload.extend_from_slice(payload_bytes);
                } else {
                    transfer.overflowed = true;
                    transfer.payload.clear();
                }
            }
            if params.more {
                self.pending = Some(transfer);
                return;
            }
            if transfer.overflowed {
                self.reply_error(&transfer.params, "ENOMEM:payload too large");
                return;
            }
            let p = transfer.params;
            let payload = transfer.payload;
            self.execute_transmit(&p, &payload);
            return;
        }

        if params.more {
            let mut payload = Vec::with_capacity(payload_bytes.len());
            let overflowed = payload_bytes.len() > MAX_PAYLOAD_BYTES;
            if !overflowed {
                payload.extend_from_slice(payload_bytes);
            }
            self.pending = Some(PendingTransfer { params, payload, overflowed });
            return;
        }

        self.execute_transmit(&params, payload_bytes);
    }

    fn handle_query(&mut self, p: &Params, payload: &[u8]) {
        // Validate format & medium without storing or displaying anything.
        let fmt = p.format.unwrap_or(32);
        let medium = p.medium.unwrap_or('d');
        if !matches!(fmt, 24 | 32 | 100) {
            self.reply_error(p, "EINVAL:unsupported format");
            return;
        }
        if !matches!(medium, 'd' | 'f' | 't') {
            self.reply_error(p, "ENOTSUP:unsupported medium");
            return;
        }
        if medium == 'd' && fmt != 100 && (p.width == 0 || p.height == 0) && !payload.is_empty() {
            self.reply_error(p, "EINVAL:missing dimensions");
            return;
        }
        self.reply_ok(p, p.image_id, true);
    }

    fn execute_transmit(&mut self, p: &Params, payload: &[u8]) {
        let action = p.action.unwrap_or('T');
        if !matches!(action, 't' | 'T') {
            return;
        }

        let decoded = match decode_image(p, payload) {
            Ok(img) => img,
            Err(msg) => {
                self.reply_error(p, &msg);
                return;
            }
        };

        let id = if p.image_id != 0 {
            p.image_id
        } else {
            let id = self.next_image_id;
            self.next_image_id = self.next_image_id.wrapping_add(1).max(1);
            id
        };

        self.store_image(StoredImage {
            id,
            src: decoded.src,
            width: decoded.width,
            height: decoded.height,
            bytes_len: decoded.bytes_len,
        });

        if action == 'T' {
            self.place_image(id, p);
        }
        self.reply_ok(p, id, false);
    }

    fn handle_put(&mut self, p: &Params) {
        if !self.images.contains_key(&p.image_id) {
            self.reply_error(p, "ENOENT:image not found");
            return;
        }
        self.place_image(p.image_id, p);
        self.reply_ok(p, p.image_id, false);
    }

    fn store_image(&mut self, img: StoredImage) {
        let id = img.id;
        if let Some(old) = self.images.remove(&id) {
            self.cache_bytes = self.cache_bytes.saturating_sub(old.bytes_len);
            self.image_order.retain(|&x| x != id);
        }
        self.cache_bytes += img.bytes_len;
        self.images.insert(id, img);
        self.image_order.push_back(id);

        while (self.images.len() > MAX_IMAGES || self.cache_bytes > MAX_CACHE_BYTES)
            && self.image_order.len() > 1
        {
            if let Some(oldest) = self.image_order.pop_front()
                && let Some(removed) = self.images.remove(&oldest)
            {
                self.cache_bytes = self.cache_bytes.saturating_sub(removed.bytes_len);
            }
        }
    }

    fn place_image(&mut self, image_id: u32, p: &Params) {
        let Some(img) = self.images.get(&image_id).cloned() else {
            return;
        };

        let (cols, rows) = self.compute_cell_span(img.width, img.height, p.cols, p.rows);
        let cur = self.vt.cursor_position();
        let abs_row = self.scrollback_len() + cur.row as usize;
        let col = cur.col as usize;

        // Replace existing placement with the same `(image_id, placement_id)` when `p != 0`.
        if p.placement_id != 0 {
            self.placements_mut()
                .retain(|pl| !(pl.image_id == image_id && pl.placement_id == p.placement_id));
        }

        let key = self.next_placement_key;
        self.next_placement_key += 1;

        let placement = Placement {
            key,
            image_id,
            placement_id: p.placement_id,
            src: img.src,
            abs_row,
            col,
            cols,
            rows,
            total_rows: rows,
            top_crop: 0,
            z_index: p.z,
        };
        let list = self.placements_mut();
        list.push(placement);
        if list.len() > MAX_PLACEMENTS {
            let excess = list.len() - MAX_PLACEMENTS;
            list.drain(..excess);
        }
        self.graphics_rev += 1;

        // Cursor movement per Kitty spec (`C=0` moves cursor, `C=1` leaves it in place).
        if !p.no_cursor_move {
            if rows > 1 {
                let nls = vec![b'\n'; rows - 1];
                self.feed_vt_bytes(&nls);
            }
            let target_col = col + cols;
            if target_col >= self.size.cols as usize {
                self.feed_vt_bytes(b"\r\n");
            } else {
                let move_col = format!("\x1b[{}G", target_col + 1);
                self.feed_vt_bytes(move_col.as_bytes());
            }
        }
    }

    fn compute_cell_span(
        &self,
        img_w: u32,
        img_h: u32,
        req_cols: Option<u32>,
        req_rows: Option<u32>,
    ) -> (usize, usize) {
        let (cw, ch) = self.cell_px;
        let w = img_w.max(1) as f32;
        let h = img_h.max(1) as f32;
        let max_cols = self.size.cols.max(1) as usize;
        let max_rows = (self.size.rows.max(1) as usize).saturating_mul(4).max(64);

        let (cols, rows) = match (req_cols, req_rows) {
            (Some(c), Some(r)) => (c as usize, r as usize),
            (Some(c), None) => {
                let c = c as usize;
                let r = ((c as f32 * cw) * (h / w) / ch).ceil().max(1.0) as usize;
                (c, r)
            }
            (None, Some(r)) => {
                let r = r as usize;
                let c = ((r as f32 * ch) * (w / h) / cw).ceil().max(1.0) as usize;
                (c, r)
            }
            (None, None) => {
                let mut c = (w / cw).ceil().max(1.0);
                let mut r = (h / ch).ceil().max(1.0);
                if c > max_cols as f32 {
                    let scale = max_cols as f32 / c;
                    c = max_cols as f32;
                    r = (r * scale).ceil().max(1.0);
                }
                (c as usize, r as usize)
            }
        };

        (cols.clamp(1, max_cols), rows.clamp(1, max_rows))
    }

    fn handle_delete(&mut self, p: &Params) {
        let selector = p.delete.unwrap_or('a');
        let free_data = selector.is_ascii_uppercase();
        let first_screen = self.scrollback_len();
        let screen_end = first_screen + self.size.rows as usize;
        let cur = self.vt.cursor_position();
        let cur_abs_row = first_screen + cur.row as usize;
        let cur_col = cur.col as usize;

        let mut removed_ids: Vec<u32> = Vec::new();
        let before = self.placements().len();

        match selector.to_ascii_lowercase() {
            'a' => {
                self.placements_mut().retain(|pl| {
                    let hit = free_data || (pl.abs_row + pl.rows > first_screen && pl.abs_row < screen_end);
                    if hit {
                        removed_ids.push(pl.image_id);
                    }
                    !hit
                });
                if free_data {
                    self.images.clear();
                    self.image_order.clear();
                    self.cache_bytes = 0;
                }
            }
            'i' => {
                self.placements_mut().retain(|pl| {
                    let id_match = pl.image_id == p.image_id;
                    let pid_match = p.placement_id == 0 || pl.placement_id == p.placement_id;
                    let hit = id_match && pid_match;
                    if hit {
                        removed_ids.push(pl.image_id);
                    }
                    !hit
                });
                if free_data && p.placement_id == 0 {
                    removed_ids.push(p.image_id);
                }
            }
            'c' => {
                self.placements_mut().retain(|pl| {
                    let hit = cur_abs_row >= pl.abs_row
                        && cur_abs_row < pl.abs_row + pl.rows
                        && cur_col >= pl.col
                        && cur_col < pl.col + pl.cols;
                    if hit {
                        removed_ids.push(pl.image_id);
                    }
                    !hit
                });
            }
            'p' => {
                let x = p.x.unwrap_or(1).saturating_sub(1) as usize;
                let y = first_screen + p.y.unwrap_or(1).saturating_sub(1) as usize;
                self.placements_mut().retain(|pl| {
                    let hit = y >= pl.abs_row
                        && y < pl.abs_row + pl.rows
                        && x >= pl.col
                        && x < pl.col + pl.cols;
                    if hit {
                        removed_ids.push(pl.image_id);
                    }
                    !hit
                });
            }
            'x' => {
                let x = p.x.unwrap_or(1).saturating_sub(1) as usize;
                self.placements_mut().retain(|pl| {
                    let hit = x >= pl.col && x < pl.col + pl.cols;
                    if hit {
                        removed_ids.push(pl.image_id);
                    }
                    !hit
                });
            }
            'y' => {
                let y = first_screen + p.y.unwrap_or(1).saturating_sub(1) as usize;
                self.placements_mut().retain(|pl| {
                    let hit = y >= pl.abs_row && y < pl.abs_row + pl.rows;
                    if hit {
                        removed_ids.push(pl.image_id);
                    }
                    !hit
                });
            }
            'z' => {
                let z = p.z;
                self.placements_mut().retain(|pl| {
                    let hit = pl.z_index == z;
                    if hit {
                        removed_ids.push(pl.image_id);
                    }
                    !hit
                });
            }
            'r' => {
                let lo = p.x.unwrap_or(0);
                let hi = p.y.unwrap_or(0);
                self.placements_mut().retain(|pl| {
                    let hit = pl.image_id >= lo && pl.image_id <= hi;
                    if hit {
                        removed_ids.push(pl.image_id);
                    }
                    !hit
                });
            }
            _ => {}
        }

        if free_data {
            for id in removed_ids {
                let still_used = self.primary_placements.iter().any(|pl| pl.image_id == id)
                    || self.alt_placements.iter().any(|pl| pl.image_id == id);
                if !still_used && let Some(old) = self.images.remove(&id) {
                    self.cache_bytes = self.cache_bytes.saturating_sub(old.bytes_len);
                    self.image_order.retain(|&x| x != id);
                }
            }
        }

        if self.placements().len() != before {
            self.graphics_rev += 1;
        }
    }

    fn reply_ok(&mut self, p: &Params, id: u32, force_query: bool) {
        if p.quiet >= 1 {
            return;
        }
        if !force_query && p.image_id == 0 && p.image_number == 0 {
            return;
        }
        let reply = format_reply(p, id, "OK");
        self.events.push(TerminalEmulatorEvent::Reply(reply.into_bytes()));
    }

    fn reply_error(&mut self, p: &Params, err: &str) {
        if p.quiet >= 2 {
            return;
        }
        let reply = format_reply(p, p.image_id, err);
        self.events.push(TerminalEmulatorEvent::Reply(reply.into_bytes()));
    }
}

impl TerminalEmulator for TermEmulator {
    fn feed(&mut self, bytes: &[u8]) {
        for item in self.scanner.feed(bytes) {
            match item {
                ScanItem::Text(t) => self.feed_text(&t),
                ScanItem::Kitty(k) => self.handle_kitty(&k),
            }
        }
    }

    fn resize(&mut self, size: TerminalSize) {
        let size = TerminalSize::new(size.cols.max(1), size.rows.max(1));
        self.size = size;
        self.vt.resize(size);
    }

    fn line_count(&self) -> usize {
        self.vt.line_count()
    }

    fn line(&self, index: usize) -> nsh_base::TerminalLine {
        self.vt.line(index)
    }

    fn cursor(&self) -> Option<nsh_base::TerminalCursor> {
        self.vt.cursor()
    }

    fn cursor_position(&self) -> nsh_base::TerminalCursor {
        self.vt.cursor_position()
    }

    fn take_events(&mut self) -> Vec<TerminalEmulatorEvent> {
        self.drain_vt_events();
        std::mem::take(&mut self.events)
    }

    fn modes(&self) -> nsh_base::TerminalModes {
        self.vt.modes()
    }
}

fn format_reply(p: &Params, id: u32, msg: &str) -> String {
    let mut parts = Vec::new();
    if id != 0 {
        parts.push(format!("i={id}"));
    } else if p.image_number != 0 {
        parts.push(format!("I={}", p.image_number));
    }
    if p.placement_id != 0 {
        parts.push(format!("p={}", p.placement_id));
    }
    if parts.is_empty() {
        format!("\x1b_G;{msg}\x1b\\")
    } else {
        format!("\x1b_G{};{msg}\x1b\\", parts.join(","))
    }
}

struct DecodedImage {
    src: ImageSrc,
    width: u32,
    height: u32,
    bytes_len: usize,
}

fn decode_image(p: &Params, payload: &[u8]) -> Result<DecodedImage, String> {
    let format = p.format.unwrap_or(32);
    let medium = p.medium.unwrap_or('d');
    let compressed = p.compression == Some('z');

    // Fast path: direct uncompressed PNG (`t=d, f=100, o!=z`).
    // Keep the base64 payload directly as a `data:image/png;base64,...` URI and
    // only decode the first 36 bytes to verify PNG header + read IHDR dimensions.
    if medium == 'd' && format == 100 && !compressed {
        let cleaned = clean_base64(payload);
        let head_len = cleaned.len().min(48);
        let head = B64
            .decode(&cleaned[..head_len - (head_len % 4)])
            .map_err(|_| "EINVAL:invalid base64".to_owned())?;
        let (width, height) = png_dimensions(&head).ok_or_else(|| "EINVAL:invalid PNG".to_owned())?;
        let mut uri = String::with_capacity(22 + cleaned.len());
        uri.push_str("data:image/png;base64,");
        uri.push_str(std::str::from_utf8(&cleaned).map_err(|_| "EINVAL:invalid base64".to_owned())?);
        let bytes_len = cleaned.len() * 3 / 4;
        return Ok(DecodedImage { src: ImageSrc::from(SharedString::from(uri)), width, height, bytes_len });
    }

    let raw = match medium {
        'd' => {
            let cleaned = clean_base64(payload);
            B64.decode(&cleaned).map_err(|_| "EINVAL:invalid base64".to_owned())?
        }
        'f' | 't' => {
            let cleaned = clean_base64(payload);
            let path_bytes = B64.decode(&cleaned).map_err(|_| "EINVAL:invalid base64 path".to_owned())?;
            let path_str = std::str::from_utf8(&path_bytes).map_err(|_| "EINVAL:invalid UTF-8 path".to_owned())?;
            let path = PathBuf::from(path_str);
            let meta = std::fs::metadata(&path).map_err(|e| format!("ENOENT:{e}"))?;
            if !meta.is_file() {
                return Err("EINVAL:not a regular file".into());
            }
            if meta.len() as usize > MAX_PAYLOAD_BYTES {
                return Err("ENOMEM:file too large".into());
            }
            let bytes = std::fs::read(&path).map_err(|e| format!("EIO:{e}"))?;
            if medium == 't' && is_kitty_temp_file(&path) {
                let _ = std::fs::remove_file(&path);
            }
            bytes
        }
        _ => return Err("ENOTSUP:unsupported transmission medium".into()),
    };

    let data = if compressed {
        let mut dec = ZlibDecoder::new(raw.as_slice()).take(MAX_DECODED_BYTES as u64 + 1);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).map_err(|_| "EINVAL:invalid zlib data".to_owned())?;
        if out.len() > MAX_DECODED_BYTES {
            return Err("ENOMEM:decompressed image too large".into());
        }
        out
    } else {
        raw
    };

    match format {
        100 => {
            let (width, height) = png_dimensions(&data).ok_or_else(|| "EINVAL:invalid PNG".to_owned())?;
            let bytes_len = data.len();
            let mut uri = String::with_capacity(22 + data.len() * 4 / 3 + 4);
            uri.push_str("data:image/png;base64,");
            B64.encode_string(&data, &mut uri);
            Ok(DecodedImage { src: ImageSrc::from(SharedString::from(uri)), width, height, bytes_len })
        }
        32 => {
            let (width, height) = (p.width, p.height);
            let expected = (width as usize).checked_mul(height as usize).and_then(|n| n.checked_mul(4));
            if width == 0 || height == 0 || expected != Some(data.len()) || data.len() > MAX_DECODED_BYTES {
                return Err("EINVAL:RGBA byte length mismatch".into());
            }
            let bytes_len = data.len();
            Ok(DecodedImage { src: ImageSrc::rgba(width, height, data), width, height, bytes_len })
        }
        24 => {
            let (width, height) = (p.width, p.height);
            let expected = (width as usize).checked_mul(height as usize).and_then(|n| n.checked_mul(3));
            let rgba_len = (width as usize).checked_mul(height as usize).and_then(|n| n.checked_mul(4));
            if width == 0
                || height == 0
                || expected != Some(data.len())
                || rgba_len.is_none_or(|l| l > MAX_DECODED_BYTES)
            {
                return Err("EINVAL:RGB byte length mismatch".into());
            }
            let mut rgba = Vec::with_capacity(rgba_len.unwrap());
            for px in data.chunks_exact(3) {
                rgba.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            let bytes_len = rgba.len();
            Ok(DecodedImage { src: ImageSrc::rgba(width, height, rgba), width, height, bytes_len })
        }
        _ => Err("EINVAL:unsupported format".into()),
    }
}

fn clean_base64(input: &[u8]) -> Vec<u8> {
    input.iter().copied().filter(|b| !b.is_ascii_whitespace()).collect()
}

/// Reads `(width, height)` from a PNG header + IHDR chunk (first 24 bytes).
fn png_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    const SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
    if data.len() < 24 || data[..8] != SIG || &data[12..16] != b"IHDR" {
        return None;
    }
    let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    (w > 0 && h > 0).then_some((w, h))
}

/// Per Kitty spec: only remove `t=t` files that contain `tty-graphics-protocol`
/// and reside inside `/tmp`, `/dev/shm`, or the OS temp directory.
fn is_kitty_temp_file(path: &Path) -> bool {
    let Some(name) = path.to_str() else {
        return false;
    };
    if !name.contains("tty-graphics-protocol") {
        return false;
    }
    let tmp = std::env::temp_dir();
    path.starts_with("/tmp")
        || path.starts_with("/private/tmp")
        || path.starts_with("/dev/shm")
        || path.starts_with(&tmp)
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::{Compression, write::ZlibEncoder};

    use super::*;

    /// Minimal PNG header + IHDR (width x height, 8-bit RGBA).
    fn tiny_png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a]);
        out.extend_from_slice(&13u32.to_be_bytes());
        out.extend_from_slice(b"IHDR");
        out.extend_from_slice(&w.to_be_bytes());
        out.extend_from_slice(&h.to_be_bytes());
        out.extend_from_slice(&[8, 6, 0, 0, 0]);
        out.extend_from_slice(&0u32.to_be_bytes());
        out
    }

    #[test]
    fn query_replies_ok_in_stream_order_before_da1() {
        let mut emu = TermEmulator::new(TerminalSize::new(80, 24), 100);
        // Exact omp probe sequence: Kitty query followed immediately by DA1.
        emu.feed(b"\x1b_Gi=31,s=1,v=1,a=q,t=d,f=24;AAAA\x1b\\\x1b[c");
        let events = emu.take_events();
        assert_eq!(events.len(), 2);
        assert_eq!(events[0], TerminalEmulatorEvent::Reply(b"\x1b_Gi=31;OK\x1b\\".to_vec()));
        assert_eq!(events[1], TerminalEmulatorEvent::Reply(b"\x1b[?62;22c".to_vec()));
        assert!(emu.placements().is_empty());
    }

    #[test]
    fn chunked_png_split_across_reads_places_and_moves_cursor() {
        let mut emu = TermEmulator::new(TerminalSize::new(80, 24), 100);
        let b64 = B64.encode(tiny_png(100, 50));
        let mid = b64.len() / 2;
        let seq = format!(
            "hi\r\n\x1b_Ga=T,f=100,i=7,c=10,r=3,m=1;{}\x1b\\\x1b_Gm=0;{}\x1b\\after",
            &b64[..mid],
            &b64[mid..]
        );
        for chunk in seq.as_bytes().chunks(5) {
            emu.feed(chunk);
        }
        let events = emu.take_events();
        assert_eq!(events, vec![TerminalEmulatorEvent::Reply(b"\x1b_Gi=7;OK\x1b\\".to_vec())]);
        assert_eq!(emu.placements().len(), 1);
        let p = &emu.placements()[0];
        assert_eq!((p.image_id, p.abs_row, p.col, p.cols, p.rows), (7, 1, 0, 10, 3));
        assert_eq!(emu.cursor_position().row, 3);
        assert_eq!(emu.cursor_position().col, 15);
        assert!(emu.line(3).text().contains("after"));
        assert_eq!(emu.row_images(1).len(), 1);
        assert_eq!(emu.row_images(1)[0].row_offset, 0);
        assert_eq!(emu.row_images(3)[0].row_offset, 2);
        assert!(emu.row_images(4).is_empty());
    }

    #[test]
    fn quiet_flag_suppresses_ok_and_errors() {
        let mut emu = TermEmulator::new(TerminalSize::new(80, 24), 100);
        let b64 = B64.encode(tiny_png(10, 10));
        emu.feed(format!("\x1b_Ga=T,f=100,i=1,q=1,c=4,r=2;{b64}\x1b\\").as_bytes());
        assert!(emu.take_events().is_empty());
        assert_eq!(emu.placements().len(), 1);

        emu.feed(b"\x1b_Ga=T,f=100,i=2,q=2;bm90LXBuZw==\x1b\\");
        assert!(emu.take_events().is_empty());
        emu.feed(b"\x1b_Ga=T,f=100,i=3,q=1;bm90LXBuZw==\x1b\\");
        assert!(matches!(
            emu.take_events().as_slice(),
            [TerminalEmulatorEvent::Reply(r)] if r.starts_with(b"\x1b_Gi=3;EINVAL")
        ));
    }

    #[test]
    fn rgb_rgba_zlib_put_and_delete() {
        let mut emu = TermEmulator::new(TerminalSize::new(80, 24), 100);
        // 2x2 RGB zlib-compressed
        let rgb = vec![255u8, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 0];
        let mut enc = ZlibEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(&rgb).unwrap();
        let compressed = enc.finish().unwrap();
        let b64 = B64.encode(&compressed);
        emu.feed(format!("\x1b_Ga=T,f=24,o=z,s=2,v=2,i=10,C=1,c=5,r=2;{b64}\x1b\\").as_bytes());
        assert_eq!(emu.placements().len(), 1);
        assert_eq!((emu.cursor_position().col, emu.cursor_position().row), (0, 0));

        // Lowercase `d=i` removes placement but keeps stored image for `a=p`.
        emu.feed(b"\x1b_Ga=d,d=i,i=10\x1b\\");
        assert!(emu.placements().is_empty());
        emu.feed(b"\x1b_Ga=p,i=10,c=6,r=2,C=1\x1b\\");
        assert_eq!(emu.placements().len(), 1);
        assert_eq!(emu.placements()[0].cols, 6);

        // Uppercase `d=I` frees stored data so subsequent `a=p` returns ENOENT.
        emu.feed(b"\x1b_Ga=d,d=I,i=10\x1b\\");
        assert!(emu.placements().is_empty());
        let _ = emu.take_events();
        emu.feed(b"\x1b_Ga=p,i=10\x1b\\");
        assert!(matches!(
            emu.take_events().as_slice(),
            [TerminalEmulatorEvent::Reply(r)] if r.starts_with(b"\x1b_Gi=10;ENOENT")
        ));
    }

    #[test]
    fn alt_screen_and_clear_screen_isolate_placements() {
        let mut emu = TermEmulator::new(TerminalSize::new(80, 10), 100);
        let b64 = B64.encode(tiny_png(20, 20));
        emu.feed(format!("\x1b_Ga=T,f=100,i=1,c=4,r=2,C=1;{b64}\x1b\\").as_bytes());
        assert_eq!(emu.placements().len(), 1);

        emu.feed(b"\x1b[?1049h");
        assert!(emu.placements().is_empty());
        emu.feed(format!("\x1b_Ga=T,f=100,i=2,c=4,r=2,C=1;{b64}\x1b\\").as_bytes());
        assert_eq!(emu.placements().len(), 1);

        emu.feed(b"\x1b[?1049l");
        assert_eq!(emu.placements().len(), 1);
        assert_eq!(emu.placements()[0].image_id, 1);

        emu.feed(b"\x1b[2J");
        assert!(emu.placements().is_empty());
    }

    #[test]
    fn scrollback_cap_and_ed3_shift_placements_accurately() {
        let mut emu = TermEmulator::new(TerminalSize::new(40, 4), 5);
        let b64 = B64.encode(tiny_png(20, 20));
        // Push 4 lines into scrollback (1 below cap).
        emu.feed(b"\n\n\n\n\n\n\n");
        assert_eq!(emu.line_count(), 8);
        // Place 2-row image at row 0 of screen (abs_row = 4) with C=1.
        emu.feed(b"\x1b[H");
        emu.feed(format!("\x1b_Ga=T,f=100,i=1,c=4,r=2,C=1;{b64}\x1b\\").as_bytes());
        assert_eq!(emu.placements()[0].abs_row, 4);
        // Move to bottom and emit 3 newlines: 1st fills cap (sb=5), 2nd & 3rd evict 2 lines.
        emu.feed(b"\x1b[4;1H\n\n\n");
        assert_eq!(emu.line_count(), 9);
        assert_eq!(emu.placements()[0].abs_row, 2);

        // Now place an image on screen row 1 (abs_row = 6) and run ED 3 (clear scrollback).
        emu.feed(b"\x1b[2;1H");
        emu.feed(format!("\x1b_Ga=T,f=100,i=2,c=4,r=2,C=1;{b64}\x1b\\").as_bytes());
        assert_eq!(emu.placements()[1].abs_row, 6);
        emu.feed(b"\x1b[3J");
        // Image 1 was in scrollback (abs_row 2..4 <= 5) -> dropped; image 2 shifts 6 -> 1.
        assert_eq!(emu.placements().len(), 1);
        assert_eq!(emu.placements()[0].image_id, 2);
        assert_eq!(emu.placements()[0].abs_row, 1);
    }

    #[test]
    fn file_and_temp_file_mediums_load_and_cleanup() {
        let dir = std::env::temp_dir();
        let path = dir.join(format!("tty-graphics-protocol-rivet-test-{}.png", std::process::id()));
        std::fs::write(&path, tiny_png(16, 16)).unwrap();
        let b64_path = B64.encode(path.to_str().unwrap().as_bytes());

        let mut emu = TermEmulator::new(TerminalSize::new(80, 24), 100);
        emu.feed(format!("\x1b_Ga=T,f=100,t=t,i=9,c=4,r=2,C=1;{b64_path}\x1b\\").as_bytes());
        assert_eq!(emu.placements().len(), 1);
        assert!(!path.exists(), "temp file with tty-graphics-protocol should be deleted");
    }

    #[test]
    fn xtwinops_cell_and_window_pixel_queries_reply_in_order() {
        let mut emu = TermEmulator::new(TerminalSize::new(100, 30), 100);
        emu.set_cell_size(8.0, 16.0);
        emu.feed(b"\x1b[16t\x1b[14t");
        assert_eq!(
            emu.take_events(),
            vec![
                TerminalEmulatorEvent::Reply(b"\x1b[6;16;8t".to_vec()),
                TerminalEmulatorEvent::Reply(b"\x1b[4;480;800t".to_vec()),
            ]
        );
    }
}
