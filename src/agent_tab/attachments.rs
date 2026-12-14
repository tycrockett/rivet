use super::*;

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) struct Attachment {
    pub(super) id: u64,
    pub(super) tag: String,
    pub(super) kind: AttachmentKind,
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) enum AttachmentKind {
    Image {
        preview_url: String,
        mime_type: String,
        data: String,
    },
    Note {
        name: String,
        content: String,
    },
    Link {
        url: String,
    },
    File {
        path: String,
        display: String,
        is_dir: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    Context {
        label: String,
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
        text: String,
    },
}

impl Attachment {
    pub(super) fn shows_in_strip(&self) -> bool {
        !matches!(self.kind, AttachmentKind::Link { .. })
    }
}

pub(super) fn link_tags_from_attachments(attachments: &[Attachment]) -> Vec<(String, String)> {
    attachments
        .iter()
        .filter_map(|a| match &a.kind {
            AttachmentKind::Link { url } => Some((a.tag.clone(), url.clone())),
            _ => None,
        })
        .collect()
}

pub(super) fn serialize_attachments(attachments: &[Attachment]) -> Option<serde_json::Value> {
    if attachments.is_empty() {
        return None;
    }
    serde_json::to_value(attachments).ok()
}

pub(super) fn deserialize_attachments(value: Option<serde_json::Value>) -> Vec<Attachment> {
    value
        .and_then(|v| serde_json::from_value::<Vec<Attachment>>(v).ok())
        .unwrap_or_default()
}


/// Horizontal row of 40×40px rounded attachment squares (images fill the square;
/// Rivet notes show a centered note icon). When `on_remove` is `Some` (composer),
/// tiles are left-aligned inside a padded row with a compact `×` corner button;
/// when `None` (sent prompt), tiles are right-aligned below the user bubble.
pub(super) fn attachment_strip(attachments: Signal<Vec<Attachment>>, on_remove: Option<Rc<dyn Fn(u64)>>) -> View {
    let strip = if on_remove.is_some() {
        view().w_full().flex_row().flex_wrap().gap_2().px_2()
    } else {
        view().max_w(px(520.0)).flex_row().flex_wrap().justify_end().gap_2()
    };
    strip
        .child(each(
            move || attachments.with(|list| list.iter().filter(|a| a.shows_in_strip()).cloned().collect::<Vec<_>>()),
            |a| a.id,
            move |item, _| {
                let att = item.get_untracked();
                let att_id = att.id;
                let remove_cb = on_remove.clone();
                let mut tile = match att.kind {
                    AttachmentKind::Image { preview_url, .. } => view()
                        .relative()
                        .w(px(40.0))
                        .h(px(40.0))
                        .rounded(px(8.0))
                        .overflow_hidden()
                        .child(
                            image(preview_url)
                                .w(px(40.0))
                                .h(px(40.0))
                                .object_fit(ResizeMode::Cover),
                        ),
                    AttachmentKind::Note { .. } => view()
                        .relative()
                        .w(px(40.0))
                        .h(px(40.0))
                        .rounded(px(8.0))
                        .overflow_hidden()
                        .bg(move || panel())
                        .items_center()
                        .justify_center()
                        .child(
                            svg(ImageSrc::svg_markup(icons::NOTE_SVG))
                                .w(px(20.0))
                                .h(px(20.0))
                                .text_color(move || Hsla::from(rgb(theme::current().vars.accent))),
                        ),
                    AttachmentKind::File { .. } | AttachmentKind::Context { .. } => {
                        let (glyph, label_text, tinted) = match att.kind {
                            AttachmentKind::File { display, is_dir, .. } => {
                                (if is_dir { "📁" } else { "📄" }, display, false)
                            }
                            AttachmentKind::Context { label, .. } => ("◈", label, true),
                            _ => unreachable!(),
                        };
                        let pad_r = if remove_cb.is_some() { 22.0 } else { 10.0 };
                        let mut icon = text(glyph).text_size(px(11.0)).flex_shrink_0();
                        if tinted {
                            icon = icon
                                .text_size(px(10.5))
                                .text_color(move || Hsla::from(rgb(theme::current().vars.info)));
                        }
                        view()
                            .relative()
                            .h(px(32.0))
                            .max_w(px(220.0))
                            .flex_row()
                            .items_center()
                            .gap(px(5.0))
                            .pl(px(9.0))
                            .pr(px(pad_r))
                            .rounded(px(8.0))
                            .bg(move || panel())
                            .border_1()
                            .border_color(rgba(0xffffff14))
                            .child(icon)
                            .child(
                                text(label_text)
                                    .min_w(px(0.0))
                                    .number_of_lines(1)
                                    .font_family(terminals::font_family())
                                    .text_size(px(10.5))
                                    .text_color(rgb(FG)),
                            )
                    }
                    AttachmentKind::Link { .. } => view(),
                };
                if let Some(cb) = remove_cb {
                    tile = tile.child(
                        view()
                            .absolute()
                            .top(px(2.0))
                            .right(px(2.0))
                            .w(px(14.0))
                            .h(px(14.0))
                            .rounded_full()
                            .items_center()
                            .justify_center()
                            .bg(rgba(0x000000bf))
                            .hover(|s| s.bg(rgba(0x000000e6)))
                            .cursor_pointer()
                            .on_press(move || cb(att_id))
                            .child(text("×").text_size(px(9.0)).font_weight(FontWeight::BOLD).text_color(rgb(FG))),
                    );
                }
                tile
            },
        ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommandSpanTone {
    Harness,
    Rivet,
    WalkSkip,
    WalkPlan,
    WalkEnd,
}

/// Byte range of a leading command token, the harness's `/command` or Rivet's
/// own `@rivet/command`, and whether it is Rivet's.
#[cfg(test)]
pub(super) fn leading_command_span(body: &str) -> Option<(usize, usize, bool)> {
    leading_command_span_in(body, false).map(|(s, e, tone)| (s, e, tone != CommandSpanTone::Harness))
}

/// Byte range and visual tone of a leading command token in `body`.
/// In `@rivet/q` walk mode, also recognizes the short `@q`, `@skip`, `@next`,
/// `@plan`, and `@end` prefixes.
pub(super) fn leading_command_span_in(body: &str, in_walk: bool) -> Option<(usize, usize, CommandSpanTone)> {
    let lead = body.len() - body.trim_start_matches([' ', '\t']).len();
    let token = &body[lead..];
    if in_walk {
        if let Some(after_q) = token.strip_prefix("@q").or_else(|| token.strip_prefix("@Q")) {
            if after_q.is_empty() || after_q.starts_with(char::is_whitespace) {
                return Some((lead, lead + 2, CommandSpanTone::Rivet));
            }
        }
        let word_end = token.find(char::is_whitespace).unwrap_or(token.len());
        let word = &token[..word_end];
        if token[word_end..].trim().is_empty() {
            if word.eq_ignore_ascii_case("@skip") || word.eq_ignore_ascii_case("@next") {
                return Some((lead, lead + word_end, CommandSpanTone::WalkSkip));
            }
            if word.eq_ignore_ascii_case("@plan") {
                return Some((lead, lead + word_end, CommandSpanTone::WalkPlan));
            }
            if word.eq_ignore_ascii_case("@end") {
                return Some((lead, lead + word_end, CommandSpanTone::WalkEnd));
            }
        }
    }
    let (prefix_len, rest, tone) = match token.strip_prefix('/') {
        Some(rest) => (1, rest, CommandSpanTone::Harness),
        None => (RIVET_COMMAND_PREFIX.len(), strip_rivet_prefix(token)?, CommandSpanTone::Rivet),
    };
    let cmd_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
    (cmd_len > 0).then_some((lead, lead + prefix_len + cmd_len, tone))
}

/// Returns whether `body` contains any leading command highlight or styled
/// inline attachment/link chip that requires the tagged text backdrop over
/// `input()`. Plain text returns `false` so the native `NSTextView` can paint
/// its own text directly with zero cursor/wrap/scroll drift.
pub(super) fn needs_tagged_overlay(body: &str, links: &[(String, String)], in_walk: bool) -> bool {
    if body.is_empty() {
        return false;
    }
    if leading_command_span_in(body, in_walk).is_some() {
        return true;
    }
    let mut pos = 0;
    while let Some(rel) = body[pos..].find('[') {
        let start = pos + rel;
        if let Some(close) = body[start + 1..].find(']') {
            let end = start + 1 + close + 1;
            let tok = &body[start..end];
            if tok.starts_with("[Image #")
                || tok.starts_with("[Note: ")
                || tok.starts_with("[File: ")
                || tok.starts_with("[Context: ")
                || links.iter().any(|(tag, _)| tag == tok)
            {
                return true;
            }
        }
        pos = start + 1;
    }
    false
}

/// Paints a user message with `[Image #N]`, `[Note: ...]`, and inline link chip
/// (`[↗ ...]`) tags styled as subtle themed pills. Pass `line_height: None` in
/// the composer backdrop so it matches multiline `input()`'s natural line
/// metrics on macOS.
pub(super) fn paint_tagged_text(
    body: &str,
    font_size: f32,
    line_height: Option<f32>,
    max_lines: Option<u32>,
    links: &[(String, String)],
    on_open_link: Option<&Rc<dyn Fn(String)>>,
) -> AnyElement {
    paint_tagged_text_in(body, font_size, line_height, max_lines, links, on_open_link, false)
}

/// Composer-backdrop variant of [`paint_tagged_text_in`] that keeps `FontWeight::NORMAL`
/// on pills and command highlights so every monospace glyph has the exact same
/// advance width as the underlying native `NSTextView` (preventing caret drift).
pub(super) fn paint_tagged_text_composer(
    body: &str,
    font_size: f32,
    links: &[(String, String)],
    in_walk: bool,
) -> AnyElement {
    paint_tagged_text_impl(body, font_size, None, None, links, None, in_walk, false)
}

pub(super) fn paint_tagged_text_in(
    body: &str,
    font_size: f32,
    line_height: Option<f32>,
    max_lines: Option<u32>,
    links: &[(String, String)],
    on_open_link: Option<&Rc<dyn Fn(String)>>,
    in_walk: bool,
) -> AnyElement {
    paint_tagged_text_impl(body, font_size, line_height, max_lines, links, on_open_link, in_walk, true)
}

#[allow(clippy::too_many_arguments)]
fn paint_tagged_text_impl(
    body: &str,
    font_size: f32,
    line_height: Option<f32>,
    max_lines: Option<u32>,
    links: &[(String, String)],
    on_open_link: Option<&Rc<dyn Fn(String)>>,
    in_walk: bool,
    bold_pills: bool,
) -> AnyElement {
    let v = theme::current().vars;
    let mut out = text("")
        .font_family(terminals::font_family())
        .text_size(px(font_size))
        .text_color(rgb(FG));
    if let Some(lh) = line_height {
        out = out.line_height(px(lh));
    }
    if let Some(lines) = max_lines {
        out = out.number_of_lines(lines);
    }
    let mut pos = 0;
    // Highlight a leading command token in the composer and sent user bubbles:
    // the harness's `/command` in accent, Rivet's `@rivet/command` / walk `@q` in info,
    // and walk `@skip` / `@next` in warning.
    if let Some((lead, end, tone)) = leading_command_span_in(body, in_walk) {
        if lead > 0 {
            out = out.child(body[..lead].to_owned());
        }
        let c = match tone {
            CommandSpanTone::Harness => rgb(v.accent),
            CommandSpanTone::Rivet => rgb(v.info),
            CommandSpanTone::WalkSkip => warning(),
            CommandSpanTone::WalkPlan => success(),
            CommandSpanTone::WalkEnd => muted(),
        };
        let mut span = text(body[lead..end].to_owned())
            .text_color(c)
            .bg(Rgba { a: 0.20, ..c })
            .rounded(px(5.0));
        if bold_pills {
            span = span.font_weight(FontWeight::MEDIUM);
        }
        out = out.child(span);
        pos = end;
    }
    while let Some(rel) = body[pos..].find('[') {
        let start = pos + rel;
        if let Some(close) = body[start + 1..].find(']') {
            let end = start + 1 + close + 1;
            let tok = &body[start..end];
            let link_url = links
                .iter()
                .find(|(tag, _)| tag == tok)
                .map(|(_, url)| url.as_str());
            let pill_tone = if tok.starts_with("[Image #") {
                Some((v.info, 0.24_f32))
            } else if tok.starts_with("[Note: ") {
                Some((v.accent, 0.24_f32))
            } else if tok.starts_with("[File: ") || tok.starts_with("[Context: ") {
                Some((v.info, 0.22_f32))
            } else if link_url.is_some() {
                Some((v.info, 0.20_f32))
            } else {
                None
            };
            if let Some((hex, alpha)) = pill_tone {
                if start > pos {
                    out = out.child(body[pos..start].to_owned());
                }
                let c = rgb(hex);
                let mut pill = text(tok.to_owned())
                    .text_color(c)
                    .bg(Rgba { a: alpha, ..c })
                    .rounded(px(5.0));
                if bold_pills {
                    pill = pill.font_weight(FontWeight::MEDIUM);
                }
                if let (Some(url), Some(open)) = (link_url, on_open_link) {
                    let open = open.clone();
                    let target = url.to_owned();
                    let tip = url.to_owned();
                    pill = pill
                        .cursor_pointer()
                        .tooltip(
                            view()
                                .max_w(px(420.0))
                                .px_2()
                                .py_1()
                                .rounded(px(4.0))
                                .border_1()
                                .border_color(move || Hsla::from(rgb(theme::current().vars.border)))
                                .bg(move || Hsla::from(rgb(theme::current().vars.bg_widget)))
                                .child(
                                    text(tip)
                                        .text_size(px(11.0))
                                        .text_color(move || Hsla::from(rgb(theme::current().vars.fg))),
                                )
                                .into_element(),
                        )
                        .on_press(move || open(target.clone()));
                }
                out = out.child(pill);
                pos = end;
                continue;
            }
        }
        out = out.child(body[pos..=start].to_owned());
        pos = start + 1;
    }
    if pos < body.len() {
        out = out.child(body[pos..].to_owned());
    }
    out.into_element()
}

pub(super) fn handle_paste_event(live: &LiveAgent, active: Option<&ActiveInput>, ev: &PasteEvent) {
    let mut attached_any = false;
    for file in &ev.files {
        if file.data.is_empty() {
            continue;
        }
        let mime = if file.mime.starts_with("image/") {
            file.mime.as_str()
        } else if let Some(sniffed) = nsh_clip::image_mime(&file.data) {
            sniffed
        } else {
            continue;
        };
        let preview_url = nsh_clip::data_uri(mime, &file.data);
        if let Some((mime_owned, data)) = parse_data_uri(&preview_url) {
            attach_image(live, active, preview_url, mime_owned, data);
            attached_any = true;
        }
    }
    if attached_any {
        return;
    }
    for uri in &ev.uris {
        if attach_image_file_uri(live, active, uri) {
            attached_any = true;
        }
    }
    if attached_any {
        return;
    }
    if !ev.text.is_empty() {
        paste_text_into_composer(live, active, &ev.text);
    }
}

fn paste_target_text_segment(live: &LiveAgent, active: Option<&ActiveInput>) -> Option<(u64, Signal<String>)> {
    match active {
        Some(inp) => live.composer_segments.with_untracked(|segs| {
            segs.iter().find_map(|seg| match seg.kind {
                ComposerSegmentKind::Text { text } if text == inp.text => Some((seg.id, text)),
                _ => None,
            })
        }),
        None => composer_trailing_text_signal(live),
    }
}

fn is_secret_block_body_input(live: &LiveAgent, text_sig: Signal<String>) -> bool {
    live.composer_segments.with_untracked(|segs| {
        segs.iter().any(|seg| match &seg.kind {
            ComposerSegmentKind::Block { tag, content, .. } if *content == text_sig => {
                tag.with_untracked(|t| crate::secrets::is_secret_tag(t))
            }
            _ => false,
        })
    })
}

pub(super) fn chipify_links_in_parts(live: &LiveAgent, parts: Vec<ComposerPart>) -> Vec<ComposerPart> {
    parts
        .into_iter()
        .map(|part| match part {
            ComposerPart::Text(t) => ComposerPart::Text(chipify_links_in_text(live, &t).0),
            ComposerPart::Block { tag, args, content } => {
                let content = if crate::secrets::is_secret_tag(&tag) {
                    content
                } else {
                    chipify_links_in_text(live, &content).0
                };
                ComposerPart::Block { tag, args, content }
            }
        })
        .collect()
}

pub(super) fn paste_text_into_composer(live: &LiveAgent, active: Option<&ActiveInput>, pasted: &str) {
    let is_secret_body = active.is_some_and(|inp| is_secret_block_body_input(live, inp.text));
    if !is_secret_body {
        if let Some(url) = standalone_url(pasted) {
            let tag = register_link_attachment(live, url);
            if let Some(inp) = active {
                let sel = inp.selection.get_untracked();
                let (start, end) = (sel.0.min(sel.1), sel.0.max(sel.1));
                let mut new_pos = start;
                inp.text.update(|d| {
                    let a = byte_of(d, start).min(d.len());
                    let b = byte_of(d, end).min(d.len());
                    let add_space = d[b..].is_empty()
                        && !d[..a].ends_with(|c: char| matches!(c, '(' | '[' | '{' | '<' | '"' | '\''));
                    let insert = if add_space { format!("{tag} ") } else { tag.clone() };
                    d.replace_range(a..b, &insert);
                    new_pos = start + insert.encode_utf16().count();
                });
                inp.selection.set((new_pos, new_pos));
                inp.force_sel.set((new_pos as u32, new_pos as u32));
            } else if let Some((_, trailing)) = composer_trailing_text_signal(live) {
                trailing.update(|d| insert_tag_at_end(d, &tag));
            }
            prune_removed_tags(live);
            return;
        }
    }
    if pasted.contains("</") {
        if let Some((seg_id, text_sig)) = paste_target_text_segment(live, active) {
            let parts = parse_semantic_parts(pasted, true);
            if parts.iter().any(|p| matches!(p, ComposerPart::Block { .. })) {
                let existing = text_sig.get_untracked();
                let (a, b) = if let Some(inp) = active {
                    let sel = inp.selection.get_untracked();
                    let (start, end) = (sel.0.min(sel.1), sel.0.max(sel.1));
                    (
                        byte_of(&existing, start).min(existing.len()),
                        byte_of(&existing, end).min(existing.len()),
                    )
                } else {
                    (existing.len(), existing.len())
                };
                let before = existing[..a].to_owned();
                let after = existing[b..].to_owned();
                let parts = chipify_links_in_parts(live, parts);
                if splice_semantic_parts_into_text_segment(live, seg_id, active, &before, parts, &after, true) {
                    prune_removed_tags(live);
                    return;
                }
            }
        }
    }
    let chipified = if is_secret_body {
        pasted.to_owned()
    } else {
        chipify_links_in_text(live, pasted).0
    };
    if let Some(inp) = active {
        let sel = inp.selection.get_untracked();
        insert_text_at_selection(inp.text, sel, inp.selection, inp.force_sel, &chipified);
    } else if let Some((_, trailing)) = composer_trailing_text_signal(live) {
        trailing.update(|d| d.push_str(&chipified));
    }
    prune_removed_tags(live);
}

pub(super) fn apply_link_aware_text_change(
    live: &LiveAgent,
    text_sig: Signal<String>,
    selection: Signal<(usize, usize)>,
    force_sel: Signal<(u32, u32)>,
    prev: &str,
    next: &str,
    sel_before: (usize, usize),
) {
    let caret_before = (sel_before.0 == sel_before.1).then(|| byte_of(prev, sel_before.0));
    if let Some(caret) = caret_before {
        let deleted = live
            .attachments
            .with_untracked(|list| detect_atomic_link_delete(prev, next, Some(caret), list));
        if let Some((rewritten, new_caret)) = deleted {
            let pos = utf16_of(&rewritten, new_caret);
            text_sig.set(rewritten);
            selection.set((pos as usize, pos as usize));
            force_sel.set((pos, pos));
            prune_removed_tags(live);
            return;
        }
    }
    if let Some(trigger) = detect_typed_link_trigger(prev, next, caret_before) {
        let tag = register_link_attachment(live, &trigger.url);
        let rewritten = format!("{}{}{}", &next[..trigger.url_start], tag, &next[trigger.url_end..]);
        let new_caret = trigger.url_start + tag.len() + (trigger.caret_after_ws - trigger.url_end);
        let pos = utf16_of(&rewritten, new_caret);
        text_sig.set(rewritten);
        selection.set((pos as usize, pos as usize));
        force_sel.set((pos, pos));
        prune_removed_tags(live);
        return;
    }
    if let Some((ins_start, ins_end)) = detect_pasted_links_edit(prev, next) {
        let inserted = &next[ins_start..ins_end];
        let (chipified, changed) = if let Some(url) = standalone_url(inserted) {
            let tag = register_link_attachment(live, url);
            let before = &next[..ins_start];
            let after = &next[ins_end..];
            let add_space =
                after.is_empty() && !before.ends_with(|c: char| matches!(c, '(' | '[' | '{' | '<' | '"' | '\''));
            let snippet = if add_space { format!("{tag} ") } else { tag };
            (snippet, true)
        } else {
            chipify_links_in_text(live, inserted)
        };
        if changed {
            let rewritten = format!("{}{}{}", &next[..ins_start], chipified, &next[ins_end..]);
            let new_caret = ins_start + chipified.len();
            let pos = utf16_of(&rewritten, new_caret);
            text_sig.set(rewritten);
            selection.set((pos as usize, pos as usize));
            force_sel.set((pos, pos));
            prune_removed_tags(live);
            return;
        }
    }
    text_sig.set(next.to_owned());
    prune_removed_tags(live);
}

pub(super) fn attach_image(
    live: &LiveAgent,
    active: Option<&ActiveInput>,
    preview_url: String,
    mime_type: String,
    data: String,
) {
    let num = live.next_image_num.get();
    live.next_image_num.set(num + 1);
    let tag = format!("[Image #{num}]");
    live.attachments.update(|list| {
        list.push(Attachment {
            id: next_key(),
            tag: tag.clone(),
            kind: AttachmentKind::Image { preview_url, mime_type, data },
        });
    });
    let snippet = format!("{tag} ");
    if let Some(inp) = active {
        let sel = inp.selection.get_untracked();
        insert_text_at_selection(inp.text, sel, inp.selection, inp.force_sel, &snippet);
    } else if let Some((_, trailing)) = composer_trailing_text_signal(live) {
        trailing.update(|d| insert_tag_at_end(d, &tag));
    }
}

fn guess_mime_type(path: &Path) -> Option<String> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    let mime = match ext.as_str() {
        "rs" => "text/x-rust",
        "ts" | "tsx" => "text/typescript",
        "js" | "jsx" | "mjs" | "cjs" => "text/javascript",
        "py" => "text/x-python",
        "go" => "text/x-go",
        "json" => "application/json",
        "toml" => "application/toml",
        "yaml" | "yml" => "application/yaml",
        "md" | "markdown" => "text/markdown",
        "html" | "htm" => "text/html",
        "css" => "text/css",
        "sh" | "zsh" | "bash" => "text/x-shellscript",
        "pdf" => "application/pdf",
        "txt" | "log" => "text/plain",
        _ => return None,
    };
    Some(mime.to_owned())
}

pub(super) fn attach_workspace_file(live: &LiveAgent, path: &Path) -> String {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        Path::new(&live.cwd).join(path)
    };
    let is_dir = abs.is_dir();
    let display = abs
        .strip_prefix(&live.cwd)
        .ok()
        .map(|p| p.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| abs.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| abs.to_string_lossy().into_owned());
    let tag = format!("[File: {display}]");
    let abs_str = abs.to_string_lossy().into_owned();
    let mime_type = (!is_dir).then(|| guess_mime_type(&abs)).flatten();
    live.attachments.update(|list| {
        if !list.iter().any(|a| a.tag == tag) {
            list.push(Attachment {
                id: next_key(),
                tag: tag.clone(),
                kind: AttachmentKind::File {
                    path: abs_str,
                    display,
                    is_dir,
                    mime_type,
                },
            });
        }
    });
    tag
}

pub(super) fn attach_context_block(
    live: &LiveAgent,
    label: String,
    uri: String,
    mime_type: Option<String>,
    text: String,
) -> String {
    let tag = format!("[Context: {label}]");
    live.attachments.update(|list| {
        if let Some(existing) = list.iter_mut().find(|a| a.tag == tag) {
            existing.kind = AttachmentKind::Context { label, uri, mime_type, text };
        } else {
            list.push(Attachment {
                id: next_key(),
                tag: tag.clone(),
                kind: AttachmentKind::Context { label, uri, mime_type, text },
            });
        }
    });
    tag
}

pub(super) fn attach_image_file_uri(live: &LiveAgent, active: Option<&ActiveInput>, uri: &str) -> bool {
    let path_str = uri.strip_prefix("file://").unwrap_or(uri);
    let decoded = percent_decode(path_str);
    let path = PathBuf::from(&decoded);
    let Ok(meta) = std::fs::metadata(&path) else { return false };

    let tag = if meta.is_file() {
        if let Ok(bytes) = std::fs::read(&path) {
            if let Some(mime) = nsh_clip::image_mime(&bytes) {
                let preview_url = nsh_clip::data_uri(mime, &bytes);
                if let Some((mime_owned, data)) = parse_data_uri(&preview_url) {
                    let num = live.next_image_num.get();
                    live.next_image_num.set(num + 1);
                    let tag = format!("[Image #{num}]");
                    live.attachments.update(|list| {
                        list.push(Attachment {
                            id: next_key(),
                            tag: tag.clone(),
                            kind: AttachmentKind::Image { preview_url, mime_type: mime_owned, data },
                        });
                    });
                    tag
                } else {
                    attach_workspace_file(live, &path)
                }
            } else {
                attach_workspace_file(live, &path)
            }
        } else {
            attach_workspace_file(live, &path)
        }
    } else if meta.is_dir() {
        attach_workspace_file(live, &path)
    } else {
        return false;
    };

    if let Some(inp) = active {
        let sel = inp.selection.get_untracked();
        let (start, end) = (sel.0.min(sel.1), sel.0.max(sel.1));
        let mut new_pos = start;
        inp.text.update(|d| {
            let a = byte_of(d, start).min(d.len());
            let b = byte_of(d, end).min(d.len());
            let lead = if a > 0 && !d[..a].ends_with(char::is_whitespace) { " " } else { "" };
            let insert = format!("{lead}{tag} ");
            d.replace_range(a..b, &insert);
            new_pos = start + insert.encode_utf16().count();
        });
        inp.selection.set((new_pos, new_pos));
        inp.force_sel.set((new_pos as u32, new_pos as u32));
    } else if let Some((_, trailing)) = composer_trailing_text_signal(live) {
        trailing.update(|d| insert_tag_at_end(d, &tag));
    }
    true
}

pub(super) fn insert_text_at_selection(
    target: Signal<String>,
    sel: (usize, usize),
    selection: Signal<(usize, usize)>,
    force_sel: Signal<(u32, u32)>,
    insert: &str,
) {
    let (start, end) = (sel.0.min(sel.1), sel.0.max(sel.1));
    let mut new_pos = start;
    target.update(|d| {
        let a = byte_of(d, start).min(d.len());
        let b = byte_of(d, end).min(d.len());
        d.replace_range(a..b, insert);
        new_pos = start + insert.encode_utf16().count();
    });
    selection.set((new_pos, new_pos));
    force_sel.set((new_pos as u32, new_pos as u32));
}

pub(super) fn insert_tag_at_end(draft: &mut String, tag: &str) {
    if !draft.is_empty() && !draft.ends_with(char::is_whitespace) {
        draft.push(' ');
    }
    draft.push_str(tag);
    draft.push(' ');
}

pub(super) fn remove_attachment(live: &LiveAgent, att_id: u64) {
    let mut removed_tag = None;
    live.attachments.update(|list| {
        if let Some(pos) = list.iter().position(|a| a.id == att_id) {
            removed_tag = Some(list.remove(pos).tag);
        }
    });
    if let Some(tag) = removed_tag {
        live.composer_segments.with_untracked(|segs| {
            for seg in segs {
                let sig = seg.text_signal();
                if sig.with_untracked(|d| d.contains(&tag)) {
                    sig.update(|d| remove_tag_from_draft(d, &tag));
                }
            }
        });
    }
}

pub(super) fn prune_removed_tags(live: &LiveAgent) {
    let stale = live
        .attachments
        .with_untracked(|list| list.iter().any(|a| !composer_contains_untracked(live, &a.tag)));
    if stale {
        live.attachments
            .update(|list| list.retain(|a| composer_contains_untracked(live, &a.tag)));
    }
}

pub(super) fn remove_tag_from_draft(draft: &mut String, tag: &str) {
    if let Some(at) = draft.find(tag) {
        let mut end = at + tag.len();
        if draft[end..].starts_with(' ') {
            end += 1;
        }
        let mut start = at;
        if start > 0 && end == draft.len() && draft[..start].ends_with(' ') {
            start -= 1;
        }
        draft.replace_range(start..end, "");
    }
}

pub(super) fn parse_data_uri(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(',')?;
    let mime = meta.strip_suffix(";base64")?;
    (!mime.is_empty() && !data.is_empty()).then(|| (mime.to_owned(), data.to_owned()))
}

pub(super) fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TypedLinkTrigger {
    pub(super) url_start: usize,
    pub(super) url_end: usize,
    pub(super) url: String,
    pub(super) caret_after_ws: usize,
}

pub(super) fn has_http_scheme_prefix(s: &str) -> Option<usize> {
    let b = s.as_bytes();
    if b.len() >= 8 && b[..8].eq_ignore_ascii_case(b"https://") {
        Some(8)
    } else if b.len() >= 7 && b[..7].eq_ignore_ascii_case(b"http://") {
        Some(7)
    } else {
        None
    }
}

pub(super) fn contains_http_scheme(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i + 7 <= bytes.len() {
        if (bytes[i] == b'h' || bytes[i] == b'H') && has_http_scheme_prefix(&s[i..]).is_some() {
            return true;
        }
        i += 1;
    }
    false
}

pub(super) fn is_url_stop_char(c: char) -> bool {
    c.is_whitespace() || c.is_control() || matches!(c, '<' | '>' | '"' | '\'' | '`' | '{' | '}' | '|' | '\\' | '^')
}

pub(super) fn is_valid_url_authority(authority: &str) -> bool {
    if authority.is_empty() {
        return false;
    }
    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    if host_port.is_empty() {
        return false;
    }
    let host = if host_port.starts_with('[') {
        let Some(end) = host_port.find(']') else {
            return false;
        };
        let rest = &host_port[end + 1..];
        if !rest.is_empty() {
            let Some(port) = rest.strip_prefix(':') else {
                return false;
            };
            if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                return false;
            }
        }
        &host_port[1..end]
    } else {
        match host_port.rsplit_once(':') {
            Some((h, port)) if !h.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()) => h,
            Some((_, _)) => return false,
            None => host_port,
        }
    };
    !host.is_empty()
        && !host.starts_with('.')
        && !host.ends_with('.')
        && host.bytes().any(|b| b.is_ascii_alphanumeric())
        && host
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'_'))
}

/// Scans an `http://` or `https://` URL starting at `start` in `s`, trimming
/// trailing sentence punctuation and unmatched closing brackets/parens.
/// Returns the end byte offset in `s` when valid.
pub(super) fn extract_url_end(s: &str, start: usize) -> Option<usize> {
    let slice = &s[start..];
    let scheme_len = has_http_scheme_prefix(slice)?;
    let mut rel_end = scheme_len;
    for (i, c) in slice[scheme_len..].char_indices() {
        if is_url_stop_char(c) {
            break;
        }
        rel_end = scheme_len + i + c.len_utf8();
    }
    let mut cand = &slice[..rel_end];
    loop {
        let before = cand.len();
        cand = cand.trim_end_matches(|c: char| matches!(c, '.' | ',' | ';' | ':' | '!' | '?'));
        if cand.ends_with(')') {
            let opens = cand.bytes().filter(|&b| b == b'(').count();
            let closes = cand.bytes().filter(|&b| b == b')').count();
            if closes > opens {
                cand = &cand[..cand.len() - 1];
            }
        }
        if cand.ends_with(']') {
            let opens = cand.bytes().filter(|&b| b == b'[').count();
            let closes = cand.bytes().filter(|&b| b == b']').count();
            if closes > opens {
                cand = &cand[..cand.len() - 1];
            }
        }
        if cand.len() == before {
            break;
        }
    }
    if cand.len() <= scheme_len {
        return None;
    }
    let after_scheme = &cand[scheme_len..];
    let auth_end = after_scheme.find(['/', '?', '#']).unwrap_or(after_scheme.len());
    if !is_valid_url_authority(&after_scheme[..auth_end]) {
        return None;
    }
    Some(start + cand.len())
}

/// Returns the trimmed URL when `s` consists solely of a single standalone `http(s)://` URL.
pub(super) fn standalone_url(s: &str) -> Option<&str> {
    let trimmed = s.trim();
    let end = extract_url_end(trimmed, 0)?;
    (end == trimmed.len()).then_some(trimmed)
}

pub(super) fn is_url_preceding_boundary(s: &str, start: usize) -> bool {
    if start == 0 {
        return true;
    }
    if s[..start].ends_with("](") {
        return false;
    }
    let Some(prev) = s[..start].chars().next_back() else {
        return true;
    };
    prev.is_whitespace() || matches!(prev, '(' | '[' | '<' | '"' | '\'' | ',' | ';' | ':')
}

/// Finds non-overlapping `http(s)://` URL byte ranges in `s`, skipping fenced
/// code blocks, inline backtick spans, and Markdown inline links (`](url)`).
pub(super) fn find_urls_in_text(s: &str) -> Vec<(usize, usize)> {
    if !contains_http_scheme(s) {
        return Vec::new();
    }
    let bytes = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let after_open = i + ticks;
            let fence = &s[i..after_open];
            if let Some(rel_close) = s[after_open..].find(fence) {
                i = after_open + rel_close + ticks;
            } else {
                break;
            }
            continue;
        }
        if (bytes[i] == b'h' || bytes[i] == b'H')
            && has_http_scheme_prefix(&s[i..]).is_some()
            && is_url_preceding_boundary(s, i)
        {
            if let Some(end) = extract_url_end(s, i) {
                out.push((i, end));
                i = end;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }
    out
}

pub(super) fn truncate_chars_ellipsis(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_owned();
    }
    if max_chars <= 1 {
        return "…".into();
    }
    let mut out: String = s.chars().take(max_chars - 1).collect();
    out.push('…');
    out
}

/// Formats a compact, readable inline chip label for an `http(s)://` URL.
pub(super) fn format_link_chip_label(url: &str) -> String {
    const MAX_LABEL: usize = 32;
    let Some((scheme, rest)) = url.split_once("://") else {
        return truncate_chars_ellipsis(url, MAX_LABEL);
    };
    let is_https = scheme.eq_ignore_ascii_case("https");
    let is_http = scheme.eq_ignore_ascii_case("http");
    let auth_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, tail) = (&rest[..auth_end], &rest[auth_end..]);
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    let path = &tail[..path_end];

    let host_port = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let (raw_host, port) = if host_port.starts_with('[') {
        if let Some(close) = host_port.find(']') {
            let p = host_port[close + 1..].strip_prefix(':');
            (&host_port[..=close], p)
        } else {
            (host_port, None)
        }
    } else {
        match host_port.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() && !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (h, Some(p)),
            _ => (host_port, None),
        }
    };
    let host_lower = raw_host.to_ascii_lowercase();
    let host = host_lower.strip_prefix("www.").unwrap_or(&host_lower);
    let keep_port = port.filter(|&p| !((is_http && p == "80") || (is_https && p == "443")));
    let host_display = match keep_port {
        Some(p) => format!("{host}:{p}"),
        None => host.to_owned(),
    };

    // GitHub PRs: `https://github.com/org/repo/pull/42...` -> `PR #42`
    if let Some(at) = path.find("/pull/") {
        let after = &path[at + 6..];
        let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
        let rest_after = &after[digits.len()..];
        if !digits.is_empty() && (rest_after.is_empty() || rest_after.starts_with('/')) {
            return format!("PR #{digits}");
        }
    }

    // GitHub Issues: `https://github.com/org/repo/issues/42...` -> `Issue #42`
    if (host == "github.com" || host.starts_with("github.")) && path.contains("/issues/") {
        if let Some(at) = path.find("/issues/") {
            let after = &path[at + 8..];
            let digits: String = after.chars().take_while(char::is_ascii_digit).collect();
            let rest_after = &after[digits.len()..];
            if !digits.is_empty() && (rest_after.is_empty() || rest_after.starts_with('/')) {
                return format!("Issue #{digits}");
            }
        }
    }

    // Linear Issues: `https://linear.app/<ws>/issue/ENG-42/...` -> `ENG-42`
    if host == "linear.app" {
        if let Some(at) = path.find("/issue/") {
            let after = &path[at + 7..];
            let key = after.split('/').next().unwrap_or("");
            if let Some((prefix, num)) = key.split_once('-') {
                if !prefix.is_empty()
                    && prefix.bytes().all(|b| b.is_ascii_alphanumeric())
                    && !num.is_empty()
                    && num.bytes().all(|b| b.is_ascii_digit())
                {
                    return key.to_ascii_uppercase();
                }
            }
        }
    }

    let trimmed_path = path.trim_end_matches('/');
    let raw_label = if trimmed_path.is_empty() {
        host_display
    } else if host_display.chars().count() + trimmed_path.chars().count() <= MAX_LABEL {
        format!("{host_display}{trimmed_path}")
    } else {
        let segs: Vec<&str> = trimmed_path.split('/').filter(|s| !s.is_empty()).collect();
        match segs.as_slice() {
            [] => host_display,
            [only] => format!("{host_display}/{only}"),
            [.., last] => format!("{host_display}/…/{last}"),
        }
    };
    let clean: String = raw_label
        .chars()
        .filter(|c| !matches!(c, '[' | ']' | '\n' | '\r' | '\t'))
        .collect();
    truncate_chars_ellipsis(&clean, MAX_LABEL)
}

/// Registers (or reuses) an `AttachmentKind::Link` for `url` and returns its
/// unique inline chip token (e.g. `[↗ PR #42]` or `[↗ docs.rs/…/text]`).
pub(super) fn register_link_attachment(live: &LiveAgent, url: &str) -> String {
    let mut assigned = String::new();
    live.attachments.update(|list| {
        if let Some(existing) = list.iter().find(|a| matches!(&a.kind, AttachmentKind::Link { url: u } if u == url)) {
            assigned = existing.tag.clone();
            return;
        }
        let base_label = format_link_chip_label(url);
        let mut candidate = format!("[↗ {base_label}]");
        let mut suffix = 2_u32;
        while list.iter().any(|a| a.tag == candidate) {
            candidate = format!("[↗ {base_label} #{suffix}]");
            suffix += 1;
        }
        assigned = candidate.clone();
        list.push(Attachment {
            id: next_key(),
            tag: candidate,
            kind: AttachmentKind::Link { url: url.to_owned() },
        });
    });
    assigned
}

/// Replaces all eligible `http(s)://` URLs in `text` with registered link chip
/// tokens. Returns `(transformed, changed)`.
pub(super) fn chipify_links_in_text(live: &LiveAgent, text: &str) -> (String, bool) {
    let spans = find_urls_in_text(text);
    if spans.is_empty() {
        return (text.to_owned(), false);
    }
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    for (start, end) in spans {
        out.push_str(&text[pos..start]);
        let tag = register_link_attachment(live, &text[start..end]);
        out.push_str(&tag);
        pos = end;
    }
    out.push_str(&text[pos..]);
    (out, true)
}

/// Detects when typing whitespace (` `, `\n`, or `\t`) immediately after an
/// `http(s)://` URL should convert that URL into an inline link chip.
pub(super) fn detect_typed_link_trigger(prev: &str, next: &str, caret_before: Option<usize>) -> Option<TypedLinkTrigger> {
    let prefix = prev
        .char_indices()
        .zip(next.chars())
        .take_while(|((_, a), b)| a == b)
        .last()
        .map_or(0, |((i, c), _)| i + c.len_utf8());
    let prev_rest = &prev[prefix..];
    let next_rest = &next[prefix..];
    let suffix = prev_rest
        .chars()
        .rev()
        .zip(next_rest.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    if prefix + suffix > next.len() {
        return None;
    }
    let inserted = &next[prefix..next.len() - suffix];
    if !matches!(inserted, " " | "\n" | "\t") {
        return None;
    }
    let ws_byte = inserted.as_bytes()[0];
    let mut ws_pos = prefix;
    if let Some(c) = caret_before {
        let mut run_start = prefix;
        while run_start > 0 && next.as_bytes()[run_start - 1] == ws_byte {
            run_start -= 1;
        }
        if c >= run_start && c <= prefix {
            ws_pos = c;
        }
    }
    let head = &next[..ws_pos];
    let token_start = head
        .rfind(char::is_whitespace)
        .map_or(0, |i| i + head[i..].chars().next().map_or(1, char::len_utf8));
    let token = &head[token_start..];
    if token.is_empty() || !contains_http_scheme(token) {
        return None;
    }
    // Allow leading opening delimiters like `(https://...)`, `[https://...]`, `"https://..."`.
    let mut url_rel = 0;
    for (i, c) in token.char_indices() {
        if matches!(c, '(' | '[' | '<' | '"' | '\'') {
            url_rel = i + c.len_utf8();
        } else {
            break;
        }
    }
    let url_start = token_start + url_rel;
    if !is_url_preceding_boundary(next, url_start) {
        return None;
    }
    let url_end = extract_url_end(next, url_start)?;
    let trailing = &next[url_end..ws_pos];
    if !trailing
        .chars()
        .all(|c| matches!(c, '.' | ',' | ';' | ':' | '!' | '?' | ')' | ']' | '}' | '>' | '"' | '\''))
    {
        return None;
    }
    Some(TypedLinkTrigger {
        url_start,
        url_end,
        url: next[url_start..url_end].to_owned(),
        caret_after_ws: ws_pos + inserted.len(),
    })
}

/// Detects a multi-character insertion in `on_change` (e.g. native Edit -> Paste
/// bypassing Cmd+V) that contains an `http(s)://` URL. Returns the byte range
/// `(prefix, end)` of the inserted slice in `next`.
pub(super) fn detect_pasted_links_edit(prev: &str, next: &str) -> Option<(usize, usize)> {
    if next.len() <= prev.len() {
        return None;
    }
    let prefix = prev
        .char_indices()
        .zip(next.chars())
        .take_while(|((_, a), b)| a == b)
        .last()
        .map_or(0, |((i, c), _)| i + c.len_utf8());
    let prev_rest = &prev[prefix..];
    let next_rest = &next[prefix..];
    let suffix = prev_rest
        .chars()
        .rev()
        .zip(next_rest.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    let ins_end = next.len().saturating_sub(suffix);
    if ins_end <= prefix {
        return None;
    }
    let inserted = &next[prefix..ins_end];
    if inserted.chars().count() < 8 || !contains_http_scheme(inserted) {
        return None;
    }
    Some((prefix, ins_end))
}

/// If `next` deleted a single character inside an existing inline link chip in
/// `prev` (e.g. Backspace at the end of `[↗ PR #42]`), removes the entire chip
/// atomically and returns `(rewritten, new_caret_byte)`.
pub(super) fn detect_atomic_link_delete(
    prev: &str,
    next: &str,
    caret_before: Option<usize>,
    attachments: &[Attachment],
) -> Option<(String, usize)> {
    if next.len() >= prev.len() {
        return None;
    }
    let has_links = attachments.iter().any(|a| matches!(a.kind, AttachmentKind::Link { .. }));
    if !has_links {
        return None;
    }
    let prefix = prev
        .char_indices()
        .zip(next.chars())
        .take_while(|((_, a), b)| a == b)
        .last()
        .map_or(0, |((i, c), _)| i + c.len_utf8());
    let prev_rest = &prev[prefix..];
    let next_rest = &next[prefix..];
    let suffix = prev_rest
        .chars()
        .rev()
        .zip(next_rest.chars().rev())
        .take_while(|(a, b)| a == b)
        .map(|(c, _)| c.len_utf8())
        .sum::<usize>();
    if prefix + suffix != next.len() {
        return None;
    }
    let mut del_start = prefix;
    let mut del_end = prev.len() - suffix;
    let deleted = &prev[del_start..del_end];
    if deleted.chars().count() != 1 {
        return None;
    }
    // Disambiguate deleting one of several repeated chars using pre-edit caret.
    if let Some(c) = caret_before.filter(|&c| c <= prev.len() && prev.is_char_boundary(c)) {
        if c > 0 {
            if let Some(ch) = prev[..c].chars().next_back() {
                let b_start = c - ch.len_utf8();
                if &prev[b_start..c] == deleted && format!("{}{}", &prev[..b_start], &prev[c..]) == next {
                    del_start = b_start;
                    del_end = c;
                }
            }
        }
        if !(del_start <= c && c <= del_end) && c < prev.len() {
            if let Some(ch) = prev[c..].chars().next() {
                let f_end = c + ch.len_utf8();
                if &prev[c..f_end] == deleted && format!("{}{}", &prev[..c], &prev[f_end..]) == next {
                    del_start = c;
                    del_end = f_end;
                }
            }
        }
    }

    for att in attachments {
        if !matches!(att.kind, AttachmentKind::Link { .. }) || att.tag.is_empty() {
            continue;
        }
        let mut search = 0;
        while let Some(rel) = prev[search..].find(&att.tag) {
            let start = search + rel;
            let end = start + att.tag.len();
            if del_start >= start && del_end <= end {
                let mut remove_end = end;
                if prev[remove_end..].starts_with(' ') && (start == 0 || prev[..start].ends_with(' ')) {
                    remove_end += 1;
                }
                let rewritten = format!("{}{}", &prev[..start], &prev[remove_end..]);
                return Some((rewritten, start));
            }
            search = end;
        }
    }
    None
}

/// Replaces inline link chip tokens (`[↗ ...]`) with their full URLs in a
/// single pass so prompts sent to the agent carry the exact original links.
pub(super) fn expand_link_tags(text: &str, attachments: &[Attachment]) -> String {
    let links: HashMap<&str, &str> = attachments
        .iter()
        .filter_map(|a| match &a.kind {
            AttachmentKind::Link { url } => Some((a.tag.as_str(), url.as_str())),
            _ => None,
        })
        .collect();
    if links.is_empty() {
        return text.to_owned();
    }
    let mut out = String::with_capacity(text.len() + 64);
    let mut pos = 0;
    while let Some(rel) = text[pos..].find('[') {
        let start = pos + rel;
        if let Some(close) = text[start + 1..].find(']') {
            let end = start + 1 + close + 1;
            let tok = &text[start..end];
            if let Some(url) = links.get(tok) {
                out.push_str(&text[pos..start]);
                out.push_str(url);
                pos = end;
                continue;
            }
        }
        out.push_str(&text[pos..=start]);
        pos = start + 1;
    }
    out.push_str(&text[pos..]);
    out
}

/// Intercepts any `<secret ...>VALUE</secret>` semantic blocks in `raw` before
/// the prompt is stored in the UI thread, queued in `acpd`, or sent to the AI.
///
/// Saves each secret into Rivet's local `0600` vault and returns a scrubbed
/// `display_text` whose `<secret>` bodies contain only `rivet-secret:<id>:<kind>`
/// references — never the raw secret value.
pub(super) fn redact_secrets_in_prompt(raw: &str) -> Result<String, String> {
    redact_secrets_in_prompt_at(raw, &crate::secrets::vault_path(), true)
}

pub(super) fn redact_secrets_in_prompt_at(
    raw: &str,
    vault_path: &std::path::Path,
    use_default_vault: bool,
) -> Result<String, String> {
    if !raw.contains("</") {
        return Ok(raw.to_owned());
    }
    let parts = parse_semantic_parts(raw, false);
    let has_secret = parts
        .iter()
        .any(|p| matches!(p, ComposerPart::Block { tag, .. } if crate::secrets::is_secret_tag(tag)));
    if !has_secret {
        return Ok(raw.to_owned());
    }
    let mut scrubbed: Vec<ComposerPart> = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            ComposerPart::Block { tag, args, content } if crate::secrets::is_secret_tag(&tag) => {
                if crate::secrets::parse_redacted_body(&content).is_some() {
                    scrubbed.push(ComposerPart::Block { tag, args, content });
                    continue;
                }
                let trimmed_val = content.trim_matches(|c| c == '\r' || c == '\n');
                if trimmed_val.is_empty() {
                    return Err("Secret block value cannot be empty".into());
                }
                let name_hint = (!args.trim().is_empty()).then_some(args.trim());
                let stored = if use_default_vault {
                    crate::secrets::save_secret(name_hint, trimmed_val)
                } else {
                    crate::secrets::save_secret_at(vault_path, name_hint, trimmed_val)
                }
                .map_err(|e| format!("Could not save secret: {e}"))?;
                scrubbed.push(ComposerPart::Block {
                    tag: crate::secrets::SECRET_TAG.to_owned(),
                    args: stored.name.clone(),
                    content: crate::secrets::format_redacted_body(&stored.id, stored.kind),
                });
            }
            other => scrubbed.push(other),
        }
    }
    Ok(serialize_composer_parts(&scrubbed))
}

/// Expands any configured/discovered skill-backed semantic blocks (`<tag>` or
/// `<tag args="...">`) into their wire instructions and replaces `<secret>`
/// blocks with AI-safe notices (never exposing secret values), while leaving
/// plain ad-hoc XML semantic tags untouched.
pub(super) fn expand_semantic_blocks_in_text(text: &str, cwd: Option<&str>) -> String {
    if !text.contains("</") {
        return text.to_owned();
    }
    let parts = parse_semantic_parts(text, false);
    if !parts.iter().any(|p| matches!(p, ComposerPart::Block { .. })) {
        return text.to_owned();
    }
    let resolved = crate::semantic_blocks::resolve_all(cwd, false);
    let mut any_expanded = false;
    let mut rendered_parts: Vec<(bool, String)> = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            ComposerPart::Text(t) => rendered_parts.push((false, t)),
            ComposerPart::Block { tag, args, content } => {
                if crate::secrets::is_secret_tag(&tag) {
                    any_expanded = true;
                    let (id, kind, name) = if let Some((id, kind)) = crate::secrets::parse_redacted_body(&content) {
                        let name = if args.trim().is_empty() { id.clone() } else { args.trim().to_owned() };
                        (id, kind, name)
                    } else {
                        // Defense-in-depth: never let raw secret text reach the AI even if a
                        // caller bypassed `redact_secrets_in_prompt`.
                        let kind = crate::secrets::detect_kind(&content);
                        let name = if args.trim().is_empty() {
                            kind.badge().to_owned()
                        } else {
                            args.trim().to_owned()
                        };
                        ("redacted".to_owned(), kind, name)
                    };
                    rendered_parts.push((true, crate::secrets::format_ai_notice(&name, &id, kind)));
                    continue;
                }
                let matched = resolved
                    .iter()
                    .find(|b| b.tag.eq_ignore_ascii_case(&tag) && b.has_skill_instructions());
                if let Some(block) = matched.and_then(|b| crate::semantic_blocks::expand_block_wire(b, &args, &content)) {
                    any_expanded = true;
                    rendered_parts.push((true, block));
                } else {
                    let open = crate::semantic_blocks::format_open_tag(&tag, &args);
                    rendered_parts.push((true, format!("{open}{content}</{tag}>")));
                }
            }
        }
    }
    if !any_expanded {
        return text.to_owned();
    }
    let mut out = String::new();
    let mut prev_was_block = false;
    for (is_block, chunk) in rendered_parts {
        if chunk.is_empty() {
            continue;
        }
        if is_block {
            if !out.is_empty() && !out.ends_with(char::is_whitespace) {
                out.push('\n');
            }
            out.push_str(&chunk);
            prev_was_block = true;
        } else {
            if prev_was_block && !out.is_empty() && !chunk.starts_with(char::is_whitespace) {
                out.push('\n');
            }
            out.push_str(&chunk);
            prev_was_block = false;
        }
    }
    out.trim().to_owned()
}

/// Expands link chips, skill-backed semantic blocks, and note attachments into
/// the text prompt and appends image/resource content blocks.
#[cfg(test)]
pub(super) fn build_prompt_blocks(draft: &str, attachments: &[Attachment]) -> Vec<PromptBlock> {
    build_prompt_blocks_for_cwd(draft, attachments, None)
}

pub(super) fn build_prompt_blocks_for_cwd(
    draft: &str,
    attachments: &[Attachment],
    cwd: Option<&str>,
) -> Vec<PromptBlock> {
    let mut text = expand_link_tags(draft.trim(), attachments);
    text = expand_semantic_blocks_in_text(&text, cwd);
    let mut extra_notes = Vec::new();
    for att in attachments {
        if let AttachmentKind::Note { name, content } = &att.kind {
            if text == att.tag {
                text = content.clone();
            } else {
                extra_notes.push(format!("<rivet-note name=\"{name}\">\n{content}\n</rivet-note>"));
            }
        }
    }
    if !extra_notes.is_empty() {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text.push_str(&extra_notes.join("\n\n"));
    }
    let mut blocks = Vec::new();
    if !text.is_empty() {
        blocks.push(PromptBlock::Text(text));
    }
    for att in attachments {
        match &att.kind {
            AttachmentKind::Image { mime_type, data, .. } => {
                blocks.push(PromptBlock::Image {
                    mime_type: mime_type.clone(),
                    data: data.clone(),
                });
            }
            AttachmentKind::File { path, display, is_dir, mime_type } => {
                blocks.push(PromptBlock::ResourceLink {
                    uri: format!("file://{path}"),
                    name: display.clone(),
                    title: None,
                    description: (*is_dir).then(|| "directory".to_owned()),
                    mime_type: mime_type.clone(),
                });
            }
            AttachmentKind::Context { uri, mime_type, text, .. } => {
                blocks.push(PromptBlock::Resource {
                    uri: uri.clone(),
                    mime_type: mime_type.clone(),
                    text: Some(text.clone()),
                    blob: None,
                });
            }
            AttachmentKind::Note { .. } | AttachmentKind::Link { .. } => {}
        }
    }
    blocks
}

#[cfg(test)]
mod secret_redaction_tests {
    use super::*;

    #[test]
    fn redacts_secret_blocks_for_display_and_hides_value_from_ai_wire() {
        let dir = std::env::temp_dir().join(format!("rivet-redact-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let vp = dir.join(crate::secrets::FILE);

        let raw = "Add this to .env\n<secret args=\"STRIPE_KEY\">sk_live_top_secret_999</secret>";
        let scrubbed = redact_secrets_in_prompt_at(raw, &vp, false).unwrap();

        // Scrubbed display text must NEVER contain the raw secret value.
        assert!(!scrubbed.contains("sk_live_top_secret_999"));
        assert!(scrubbed.contains("STRIPE_KEY"));
        assert!(scrubbed.contains("rivet-secret:"));

        // Vault must hold the raw value locally.
        let stored = crate::secrets::get_by_id_or_name_at(&vp, "STRIPE_KEY").unwrap();
        assert_eq!(stored.value, "sk_live_top_secret_999");

        // Wire text sent to the AI mentions the secret name & useSecret, NEVER its value.
        let wire = expand_semantic_blocks_in_text(&scrubbed, None);
        assert!(wire.contains("Add this to .env"));
        assert!(wire.contains("STRIPE_KEY"));
        assert!(wire.contains("useSecret"));
        assert!(!wire.contains("sk_live_top_secret_999"));

        // Defense-in-depth: even unredacted raw `<secret>` never leaks through wire expansion.
        let raw_wire = expand_semantic_blocks_in_text(raw, None);
        assert!(!raw_wire.contains("sk_live_top_secret_999"));
        assert!(raw_wire.contains("STRIPE_KEY"));

        // Sidebar prompt preview also hides the secret token.
        let preview = prompt_preview(&scrubbed).unwrap();
        assert!(!preview.contains("sk_live_top_secret_999"));
        assert!(!preview.contains("rivet-secret:"));
        assert!(preview.contains("STRIPE_KEY"));

        let _ = std::fs::remove_dir_all(&dir);
    }
}


