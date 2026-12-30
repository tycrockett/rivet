use super::*;

/// Full-bleed GPU dot-wave loader rendered behind the ACP session while starting.
///
/// Uses a point-space dot lattice driven by interfering Gerstner-style swells
/// plus an upward ripple from the composer area. Both `uniforms.intensity`
/// (wave energy 0..1) and `uniforms.phase` (integrated wave clock in
/// centi-seconds) animate natively so the waves accelerate smoothly on start
/// and physically coast, flatten, cool in color, and dissolve on cooldown.
pub(super) const DOT_WAVE_WGSL: &str = r#"
struct Uniforms {
    fg: vec4f,
    accent: vec4f,
    info: vec4f,
    intensity: f32,
    phase: f32,
}

fn dot_wave_field(pos: vec2f, t: f32, origin: vec2f) -> vec4f {
    // Primary diagonal ocean swell (bottom-left -> top-right)
    let p1 = dot(pos, vec2f(0.88, -0.47)) * 0.024 - t * 2.4;
    let s1 = sin(p1);
    let c1 = cos(p1);

    // Secondary cross-swell creating organic interference crests
    let p2 = dot(pos, vec2f(0.38, 0.92)) * 0.019 - t * 1.65 + 1.2;
    let s2 = sin(p2);

    // Upward radial ripple originating near the bottom-center composer
    let p3 = length(pos - origin) * 0.027 - t * 2.9;
    let s3 = sin(p3);

    // Combined wave height in [-1, 1], plus orbital horizontal phase and tint phase
    let raw = 0.50 * s1 + 0.30 * s2 + 0.20 * s3;
    return vec4f(raw, c1, s2, s3);
}

fn shade(uv: vec2f) -> vec4f {
    let amp = clamp(uniforms.intensity, 0.0, 1.0);
    if (amp <= 0.001) {
        return vec4f(0.0);
    }

    let size = max(nsh.size, vec2f(1.0));
    let half_size = size * 0.5;
    let rel = uv * size - half_size;
    let origin = vec2f(0.0, half_size.y * 0.78);
    let max_dist = max(length(size), 1.0);

    let spacing = 22.0;
    let base_cell = round(rel / spacing);
    let aa = 0.8 / max(nsh.scale, 1.0);
    let t = uniforms.phase * 0.01;

    var accum_rgb = vec3f(0.0);
    var accum_a = 0.0;

    // 3x3 neighborhood guarantees displaced dots and crest halos never clip at cell edges.
    for (var oy: i32 = -1; oy <= 1; oy = oy + 1) {
        for (var ox: i32 = -1; ox <= 1; ox = ox + 1) {
            let cell = base_cell + vec2f(f32(ox), f32(oy));
            let anchor = cell * spacing;

            // Staggered warm-up / cooldown radiating from the bottom-center composer.
            let dist_norm = clamp(length(anchor - origin) / max_dist, 0.0, 1.0);
            let e = smoothstep(dist_norm * 0.45, dist_norm * 0.45 + 0.55, amp);
            if (e <= 0.001) {
                continue;
            }

            let w = dot_wave_field(anchor, t, origin);
            let raw = w.x;
            let c1 = w.y;
            let s2 = w.z;

            // Normalized [0, 1] wave height and sharpened crest curve
            let h = clamp(raw * 0.5 + 0.5, 0.0, 1.0);
            let crest = h * h;

            // Multi-stage physical emergence & dissolve:
            // 1. Calm dot lattice fades in softly first (dissolves last),
            // 2. Wave lift & swelling scale quadratically,
            // 3. Theme heat & luminous crest halos bloom last (subside first).
            let motion_amp = e * e;
            let heat_amp = smoothstep(0.18, 0.90, e);
            let halo_amp = motion_amp * e;
            let vis_amp = smoothstep(0.0, 0.72, e) * smoothstep(0.0, 0.25, amp);

            // Gerstner-style orbital dot motion: crests lift up and drift along the swell
            let disp = vec2f(c1 * 1.5 + s2 * 0.6, -raw * 4.8) * motion_amp;
            let center = anchor + disp;
            let d = length(rel - center);

            // Dot radius swells smoothly from fine pinpoints as crests roll past
            let r = mix(0.35, mix(1.05, 2.65, crest * motion_amp), smoothstep(0.0, 0.65, e));

            // Crisp Retina-sharp anti-aliased dot core
            let core = 1.0 - smoothstep(r - aa, r + aa, d);

            // Soft luminous halo around elevated crest dots
            let glow_sigma = r * 1.7 + 0.4;
            let halo = exp(-(d * d) / (2.0 * glow_sigma * glow_sigma)) * crest * 0.16 * halo_amp;

            // Theme-native palette: neutral fg in troughs, cooling from info/accent on crests
            let tint = mix(uniforms.info.rgb, uniforms.accent.rgb, smoothstep(-0.65, 0.65, s2));
            let col = mix(uniforms.fg.rgb, tint, smoothstep(0.10, 0.80, crest) * heat_amp);

            let alpha = core * mix(0.06, 0.44, crest * e) * vis_amp + halo;
            accum_rgb = accum_rgb + col * alpha;
            accum_a = accum_a + alpha;
        }
    }

    let out_a = clamp(accum_a, 0.0, 1.0);
    if (out_a <= 0.0001) {
        return vec4f(0.0);
    }
    return vec4f(accum_rgb / max(accum_a, 0.0001), out_a);
}
"#;

/// Wave clock speed while cruising (centi-seconds per real second).
pub(super) const WAVE_CRUISE_SPEED: f32 = 100.0;
/// Duration of smooth warm-up fade and acceleration from rest (ms).
pub(super) const WAVE_WARMUP_MS: f32 = 1000.0;
/// Duration of full-swell wave cruise between warm-up and cooldown (ms).
pub(super) const WAVE_HOLD_MS: f32 = 600.0;
/// Duration of smooth cooldown coast and dissolve back to stillness (ms).
pub(super) const WAVE_COOLDOWN_MS: f32 = 1400.0;
/// Total duration of the `/r` load dot-wave animation (3 seconds).
pub(super) const WAVE_TOTAL_MS: f32 = WAVE_WARMUP_MS + WAVE_HOLD_MS + WAVE_COOLDOWN_MS;
/// Post-mount beat before starting the animation clock so the view paints its
/// initial transparent frame before the wave emerges from zero.
pub(super) const WAVE_START_DELAY_MS: u64 = 32;

pub(super) static DOT_WAVE_SHADER: LazyLock<Option<Shader>> = LazyLock::new(|| match Shader::compile(DOT_WAVE_WGSL) {
    Ok(s) => Some(s),
    Err(err) => {
        eprintln!("rivet: failed to compile ACP dot-wave shader: {err}");
        None
    }
});

/// Returns true once when a newly loaded `/r` session mounts so the 3-second
/// dot-wave plays on load without replaying on later tab switches.
pub(super) fn should_play_load_wave(status: AgentStatus, wave_played: &Cell<bool>, started_at_ms: f64, now_ms: f64) -> bool {
    if wave_played.get() {
        return false;
    }
    wave_played.set(true);
    if status == AgentStatus::Exited {
        return false;
    }
    status == AgentStatus::Starting || (now_ms - started_at_ms).max(0.0) < WAVE_TOTAL_MS as f64
}

/// Computes a C¹ velocity-continuous timing segment transitioning `phase`
/// linearly in speed from `v0` to `v1` (centi-seconds/sec) over `duration_ms`.
pub(super) fn wave_phase_segment(v0: f32, v1: f32, duration_ms: f32) -> (f32, Easing) {
    let v_avg = 0.5 * (v0 + v1);
    let delta = v_avg * (duration_ms / 1000.0);
    let s0 = v0 / v_avg;
    let s1 = v1 / v_avg;
    let easing = Easing::Bezier(1.0 / 3.0, s0 / 3.0, 2.0 / 3.0, 1.0 - s1 / 3.0);
    (delta, easing)
}

/// Builds the synchronized 3-second load wave animation: smooth ease-in-out
/// intensity bloom, hold, and dissolve paired with C¹ continuous phase
/// acceleration, cruise, and deceleration back to rest.
pub(super) fn build_load_wave_animation(intensity: &AnimatedValue, phase: &AnimatedValue) -> Animation {
    let (warm_delta, warm_easing) = wave_phase_segment(0.0, WAVE_CRUISE_SPEED, WAVE_WARMUP_MS);
    let hold_delta = WAVE_CRUISE_SPEED * (WAVE_HOLD_MS / 1000.0);
    let (cool_delta, cool_easing) = wave_phase_segment(WAVE_CRUISE_SPEED, 0.0, WAVE_COOLDOWN_MS);

    let intensity_track = Animation::sequence([
        Animation::timing(intensity, 1.0, Timing::new(WAVE_WARMUP_MS, Easing::EaseInOut)),
        Animation::delay(WAVE_HOLD_MS),
        Animation::timing(intensity, 0.0, Timing::new(WAVE_COOLDOWN_MS, Easing::EaseInOut)),
    ]);

    let phase_track = Animation::sequence([
        Animation::timing(phase, warm_delta, Timing::new(WAVE_WARMUP_MS, warm_easing)),
        Animation::timing(phase, warm_delta + hold_delta, Timing::new(WAVE_HOLD_MS, Easing::Linear)),
        Animation::timing(
            phase,
            warm_delta + hold_delta + cool_delta,
            Timing::new(WAVE_COOLDOWN_MS, cool_easing),
        ),
    ]);

    Animation::parallel([intensity_track, phase_track])
}

/// Root container for an ACP agent tab with the full-background dot-wave loader.
///
/// Both `intensity` and `phase` animate together via native display-link
/// drivers over [`WAVE_TOTAL_MS`] (3 seconds), emerging smoothly from zero on
/// load, cruising, coasting to rest, and dropping to 0% GPU/CPU once settled.
pub(super) fn dot_wave_backdrop(play_on_mount: bool) -> ShaderView {
    let intensity = animated_value(0.0);
    let phase = animated_value(0.0);
    let wave_anim: Rc<RefCell<Option<Animation>>> = Rc::new(RefCell::new(None));
    let alive = Rc::new(Cell::new(true));

    {
        let wave_anim = wave_anim.clone();
        let alive = alive.clone();
        cleanup(move || {
            alive.set(false);
            if let Some(anim) = wave_anim.borrow_mut().take() {
                anim.stop();
            }
            intensity.stop();
            phase.stop();
        });
    }

    if play_on_mount {
        let wave_anim = wave_anim.clone();
        let alive = alive.clone();
        spawn(async move {
            // Wait a brief beat so the ShaderView mounts, lays out, and paints
            // its initial transparent frame before the animation clock starts.
            timer(Duration::from_millis(WAVE_START_DELAY_MS)).await;
            if !alive.get() {
                return;
            }
            let anim = build_load_wave_animation(&intensity, &phase);
            let end = anim.start();
            *wave_anim.borrow_mut() = Some(anim);
            if end.await && alive.get() {
                wave_anim.borrow_mut().take();
                intensity.set(0.0);
                phase.set(0.0);
            }
        });
    }

    let mut root = shader();
    if let Some(program) = DOT_WAVE_SHADER.as_ref() {
        root = root
            .source(program.clone())
            .uniform("fg", move || Hsla::from(rgb(theme::current().vars.fg)))
            .uniform("accent", move || Hsla::from(rgb(theme::current().vars.accent)))
            .uniform("info", move || Hsla::from(rgb(theme::current().vars.info)))
            .uniform("intensity", &intensity)
            .uniform("phase", &phase);
    }
    root
}

pub(super) const NARROW_LAYOUT_MAX_W: f32 = 720.0;
pub(super) const WIDE_LAYOUT_MAX_W: f32 = 1280.0;
pub(super) const NARROW_BUBBLE_MAX_W: f32 = 520.0;
pub(super) const WIDE_BUBBLE_MAX_W: f32 = 760.0;

pub(super) fn layout_max_w(shell: Shell) -> f32 {
    if shell.agent_wide_layout_tracked() {
        WIDE_LAYOUT_MAX_W
    } else {
        NARROW_LAYOUT_MAX_W
    }
}

pub(super) fn user_bubble_max_w(shell: Shell) -> f32 {
    if shell.agent_wide_layout_tracked() {
        WIDE_BUBBLE_MAX_W
    } else {
        NARROW_BUBBLE_MAX_W
    }
}

/// Resolves a concise live activity label for [`chat_spinner`] from harness
/// metadata with priority:
/// 1. Explicit `activity_status` (e.g. `"Compacting context…"`)
/// 2. Active `InProgress` tool title(s) in the current turn
/// 3. Active `in_progress` step from native ACP `plan` or parsed `active_todo`
/// 4. Phase fallback (`"Starting session…"`, `"Thinking…"`, `"Responding…"`)
pub(super) fn resolve_spinner_activity(
    status: AgentStatus,
    activity_status: Option<&str>,
    running_tools: &[String],
    plan_step: Option<&str>,
    todo_step: Option<&str>,
    tail_phase: Option<&str>,
) -> Option<String> {
    if let Some(act) = activity_status.map(str::trim).filter(|s| !s.is_empty()) {
        return Some(act.to_owned());
    }
    if let Some(first) = running_tools.first() {
        let label = first.trim();
        if !label.is_empty() {
            return Some(if running_tools.len() > 1 {
                format!("{label} + {} more", running_tools.len() - 1)
            } else {
                label.to_owned()
            });
        }
    }
    if let Some(step) = plan_step.or(todo_step).map(str::trim).filter(|s| !s.is_empty()) {
        return Some(step.to_owned());
    }
    if status == AgentStatus::Starting {
        return Some("Starting session…".to_owned());
    }
    tail_phase.map(str::to_owned).or_else(|| Some("Working…".to_owned()))
}

/// GPU text shimmer effect swept across [`chat_spinner`]'s activity label.
///
/// Reads rendered glyph coverage from `sample_content(uv)` (with the inner text
/// drawn at full opacity so anti-aliased edges stay exact), holds resting text
/// at `uniforms.base_alpha`, and glides a softly slanted specular sheen across
/// the text from left to right.
pub(super) const TEXT_SHIMMER_WGSL: &str = r#"
struct Uniforms {
    highlight: vec4f,
    base_alpha: f32,
}

fn shade(uv: vec2f) -> vec4f {
    let c = sample_content(uv);
    if (c.a <= 0.001) {
        return vec4f(0.0);
    }

    let size = max(nsh.size, vec2f(1.0));
    let pos = uv * size;

    // Slight forward slant (~19°) for a crisp specular glint sweeping left -> right.
    let x = pos.x - (pos.y - size.y * 0.5) * 0.35;

    // Soft highlight band width scales gently with label length.
    let band = clamp(size.x * 0.30, 26.0, 72.0);

    // 1.85s cycle: ~1.44s smooth travel across the text followed by a ~0.41s calm pause.
    let phase = fract(nsh.time / 1.85);
    let t = clamp(phase / 0.78, 0.0, 1.0);
    let eased = mix(t, t * t * (3.0 - 2.0 * t), 0.45);
    let center = mix(-band * 1.25, size.x + band * 1.25, eased);

    // C1-smooth bell with a gently sharpened specular core.
    let u = clamp(1.0 - abs(x - center) / band, 0.0, 1.0);
    let wide = u * u * (3.0 - 2.0 * u);
    let sheen = mix(wide, wide * wide, 0.35);

    let base_a = clamp(uniforms.base_alpha, 0.0, 1.0);
    let out_rgb = mix(c.rgb, uniforms.highlight.rgb, sheen * uniforms.highlight.a);
    let out_a = c.a * mix(base_a, 1.0, sheen);
    return vec4f(out_rgb, out_a);
}
"#;

pub(super) static TEXT_SHIMMER_SHADER: LazyLock<Option<Shader>> =
    LazyLock::new(|| match Shader::compile(TEXT_SHIMMER_WGSL) {
        Ok(s) => Some(s),
        Err(err) => {
            eprintln!("rivet: failed to compile ACP text-shimmer shader: {err}");
            None
        }
    });

/// Full-opacity base text color for the shimmered spinner label (resting
/// opacity is applied in [`TEXT_SHIMMER_WGSL`] so glyph coverage stays crisp).
fn shimmer_text_color(sev: Option<OutageSeverity>) -> Rgba {
    match sev {
        Some(OutageSeverity::Major) => error_tone(),
        Some(OutageSeverity::Degraded) => warning(),
        None => rgb(FG),
    }
}

/// Resting opacity outside the shimmer crest.
fn shimmer_base_alpha(sev: Option<OutageSeverity>) -> f32 {
    match sev {
        Some(OutageSeverity::Major) => 0.74,
        Some(OutageSeverity::Degraded) => 0.70,
        None => 0.52,
    }
}

/// Specular highlight color (RGB) and tint blend strength (alpha) at the crest.
fn shimmer_highlight(sev: Option<OutageSeverity>) -> Hsla {
    match sev {
        Some(OutageSeverity::Major | OutageSeverity::Degraded) => Hsla::from(rgb(FG)).opacity(0.65),
        None => Hsla::from(rgb(theme::current().vars.accent)).opacity(0.22),
    }
}

/// Spinning ring loader shown beneath the last chat entry while the ACP session
/// is starting or actively running a turn, showing what the harness is currently
/// working on (or an outage/stall warning when unresponsive).
pub(super) fn chat_spinner(live: LiveAgent) -> impl IntoElement {
    let status = live.status;
    let outage = live.outage;
    let activity_status = live.activity_status;
    let plan = live.plan;
    let active_todo = live.active_todo;
    let entries = live.entries;
    when(
        move || matches!(status.get(), AgentStatus::Starting | AgentStatus::Running),
        move || {
            let angle = animated_value(0.0);
            let spin = Animation::timing(&angle, 360.0, Timing::new(850.0, Easing::Linear)).looped(None);
            let _ = spin.start();
            cleanup(move || spin.stop());
            let hint = computed(move || {
                if let Some(sig) = outage.session_notice.get() {
                    return Some((sig.title, Some(sig.kind.severity())));
                }
                if let Some(secs) = outage.unresponsive_secs.get() {
                    let dur = format_stall_duration(secs);
                    let label = if status.get() == AgentStatus::Starting {
                        format!("Starting session · {dur}")
                    } else {
                        format!("Waiting on model · {dur}")
                    };
                    let sev = if secs >= STALL_MAJOR_SECS {
                        OutageSeverity::Major
                    } else {
                        OutageSeverity::Degraded
                    };
                    return Some((label, Some(sev)));
                }
                let st = status.get();
                let act = activity_status.get();
                // Inspect current turn entries (since the last User bubble) for running tools / tail phase.
                let (running_tools, tail_phase) = entries.with(|list| {
                    let mut tools = Vec::new();
                    let mut phase: Option<&'static str> = None;
                    for entry in list.iter().rev() {
                        match entry.kind {
                            EntryKind::User { .. } => break,
                            EntryKind::Thought { streaming, .. } => {
                                if phase.is_none() && streaming.get() {
                                    phase = Some("Thinking…");
                                }
                            }
                            EntryKind::Assistant { streaming, .. } => {
                                if phase.is_none() && streaming.get() {
                                    phase = Some("Responding…");
                                }
                            }
                            EntryKind::ToolGroup(g) => {
                                g.tools.with(|ts| {
                                    for t in ts {
                                        if matches!(t.status.get(), ToolStatus::InProgress | ToolStatus::Pending) {
                                            let title = t.title.get();
                                            let trimmed = title.trim();
                                            if !trimmed.is_empty() {
                                                tools.push(trimmed.to_owned());
                                            }
                                        }
                                    }
                                });
                            }
                        }
                    }
                    (tools, phase)
                });
                let plan_step = plan.with(|items| {
                    items
                        .iter()
                        .find(|p| p.status.eq_ignore_ascii_case("in_progress"))
                        .map(|p| p.content.clone())
                });
                let todo_step = active_todo.get().and_then(|tool| {
                    let snap = parse_todo_snapshot(&tool.output.get(), tool.raw_input.get().as_ref())?;
                    snap.active_item().map(|(_, item)| item.text.clone())
                });
                let bg_label = if running_tools.is_empty() && tail_phase.is_none() && outage.background_waiting.get() {
                    let jobs = outage.background_jobs.get();
                    if jobs.is_empty() {
                        None
                    } else {
                        let (title, inline) = format_background_job_summary(&jobs, None);
                        Some(match inline {
                            Some(lbl) => format!("{title} · {lbl}"),
                            None => format!("{title}…"),
                        })
                    }
                } else {
                    None
                };
                let label = resolve_spinner_activity(
                    st,
                    act.as_deref().or(bg_label.as_deref()),
                    &running_tools,
                    plan_step.as_deref(),
                    todo_step.as_deref(),
                    tail_phase,
                )?;
                Some((label, None))
            });
            let label_el: AnyElement =
                match TEXT_SHIMMER_SHADER.as_ref().filter(|_| !reduce_motion() && shaders_available()) {
                    Some(program) => {
                        // Wrap the text tightly with `flex_shrink(1.0)` so `nsh.size.x`
                        // matches the rendered label width (never sweeping across empty
                        // row space) while still shrinking & truncating long titles.
                        shader_effect()
                            .min_w(px(0.0))
                            .flex_shrink(1.0)
                            .source(program.clone())
                            .uniform("highlight", move || shimmer_highlight(hint.get().and_then(|(_, s)| s)))
                            .uniform("base_alpha", move || shimmer_base_alpha(hint.get().and_then(|(_, s)| s)))
                            .child(
                                text(move || hint.get().map(|(l, _)| l).unwrap_or_default())
                                    .min_w(px(0.0))
                                    .number_of_lines(1)
                                    .text_size(px(11.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(move || shimmer_text_color(hint.get().and_then(|(_, s)| s))),
                            )
                            .into_element()
                    }
                    None => text(move || hint.get().map(|(l, _)| l).unwrap_or_default())
                        .flex_1()
                        .min_w(px(0.0))
                        .number_of_lines(1)
                        .text_size(px(11.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(move || match hint.get().and_then(|(_, s)| s) {
                            Some(OutageSeverity::Major) => error_tone(),
                            Some(OutageSeverity::Degraded) => warning(),
                            None => muted(),
                        })
                        .into_element(),
                };
            view()
                .w_full()
                .flex_row()
                .items_center()
                .gap_2()
                .px_1()
                .py_1()
                .child(
                    view()
                        .w(px(16.0))
                        .h(px(16.0))
                        .flex_shrink(0.0)
                        .rounded_full()
                        .border_2()
                        .border_color(move || Hsla::from(rgb(theme::current().vars.fg)).opacity(0.16))
                        .border_t_color(move || match hint.get().and_then(|(_, s)| s) {
                            Some(OutageSeverity::Major) => Hsla::from(error_tone()),
                            Some(OutageSeverity::Degraded) => Hsla::from(warning()),
                            None => Hsla::from(rgb(theme::current().vars.accent)),
                        })
                        .bind_rotate(&angle),
                )
                .child(label_el)
        },
    )
}

/// Transcript virtualization constants: below `VIRTUALIZE_THRESHOLD` entries
/// every row mounts directly; for longer threads only entries near the visible
/// viewport (+ overscan) and the active tail remain mounted, while offscreen
/// entries are replaced by fixed-height spacers derived from measured/estimated
/// row heights.
pub(super) const VIRTUALIZE_THRESHOLD: usize = 64;
const VIRTUALIZE_OVERSCAN_PX: f32 = 1200.0;
const VIRTUALIZE_TAIL_PIN: usize = 12;
const VIRTUALIZE_SCROLL_BUCKET_PX: f32 = 240.0;
const VIRTUALIZE_ENTRY_GAP_PX: f32 = 12.0;

#[derive(Debug, Clone, PartialEq)]
pub(super) struct VirtualWindow {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) top_spacer: f32,
    pub(super) bottom_spacer: f32,
}

pub(super) fn virtual_scroll_bucket(scroll_y: f32) -> f32 {
    (scroll_y.max(0.0) / VIRTUALIZE_SCROLL_BUCKET_PX).floor() * VIRTUALIZE_SCROLL_BUCKET_PX
}

pub(super) fn estimate_entry_height(entry: &ThreadEntry) -> f32 {
    match &entry.kind {
        EntryKind::User { text, .. } => {
            let lines = (text.with_untracked(String::len) as f32 / 58.0).ceil().max(1.0);
            (28.0 + lines * 20.0).clamp(48.0, 320.0)
        }
        EntryKind::Assistant { text, .. } => {
            let len = text.with_untracked(String::len);
            let lines = (len as f32 / 86.0).ceil().max(1.0);
            (24.0 + lines * 20.0).clamp(48.0, 640.0)
        }
        EntryKind::Thought { text, .. } => {
            let lines = (text.with_untracked(String::len) as f32 / 86.0).ceil().max(1.0);
            (28.0 + lines * 18.0).clamp(40.0, 260.0)
        }
        EntryKind::ToolGroup(group) => {
            group.tools.with_untracked(|list| {
                let mut tiles = 0usize;
                let mut cards_h = 0.0_f32;
                for tool in list {
                    let ic = tool_icon_untracked(*tool);
                    if ic.is_edit() {
                        cards_h += if tool.expanded.get_untracked() { 220.0 } else { 44.0 };
                    } else if ic.is_job() || ic.is_todo() {
                        cards_h += 60.0;
                    } else {
                        tiles += 1;
                    }
                }
                let tile_rows = if tiles > 0 { ((tiles + 7) / 8) as f32 * 60.0 } else { 0.0 };
                (tile_rows + cards_h).clamp(56.0, 960.0)
            })
        }
    }
}

fn entry_height_or_est(entry: &ThreadEntry, measured: &HashMap<u64, f32>) -> f32 {
    measured
        .get(&entry.key)
        .copied()
        .filter(|h| *h > 1.0)
        .unwrap_or_else(|| estimate_entry_height(entry))
}

/// Computes the mounted slice `[start..end)` and top/bottom spacer heights for
/// `entries` at `(scroll_y, viewport_h)`. Always keeps the last
/// `VIRTUALIZE_TAIL_PIN` entries mounted when near the tail or streaming, and
/// preserves exact total height via measured/estimated spacers.
pub(super) fn compute_virtual_window(
    entries: &[ThreadEntry],
    measured: &HashMap<u64, f32>,
    scroll_y: f32,
    viewport_h: f32,
    pin_tail: bool,
) -> VirtualWindow {
    let heights: Vec<f32> = entries
        .iter()
        .map(|entry| entry_height_or_est(entry, measured))
        .collect();
    compute_virtual_window_from_heights(&heights, scroll_y, viewport_h, pin_tail)
}

pub(super) fn compute_virtual_window_from_heights(
    heights: &[f32],
    scroll_y: f32,
    viewport_h: f32,
    pin_tail: bool,
) -> VirtualWindow {
    let len = heights.len();
    if len < VIRTUALIZE_THRESHOLD || viewport_h <= 1.0 {
        return VirtualWindow { start: 0, end: len, top_spacer: 0.0, bottom_spacer: 0.0 };
    }

    let win_top = (scroll_y - VIRTUALIZE_OVERSCAN_PX).max(0.0);
    let win_bot = scroll_y + viewport_h + VIRTUALIZE_OVERSCAN_PX;

    let mut y = 16.0_f32; // matches `.pt_4()`
    let mut start = len;
    let mut end = 0usize;

    for (i, &h) in heights.iter().enumerate() {
        let row_top = y;
        let row_bot = y + h;
        if row_bot >= win_top && row_top <= win_bot {
            if start == len {
                start = i;
            }
            end = i + 1;
        }
        y = row_bot + VIRTUALIZE_ENTRY_GAP_PX;
    }

    if start >= end {
        // Fallback if scroll_y is past current estimates: mount the tail slice.
        start = len.saturating_sub(VIRTUALIZE_TAIL_PIN);
        end = len;
    } else if pin_tail && end + VIRTUALIZE_TAIL_PIN >= len {
        end = len;
    }

    // Also include the last `VIRTUALIZE_TAIL_PIN` entries when scrolled into the bottom third
    // so live streaming & sticky prompt transitions stay seamless.
    let tail_start = len.saturating_sub(VIRTUALIZE_TAIL_PIN);
    if pin_tail && start <= tail_start && end >= tail_start {
        end = len;
    }

    let top_spacer = if start > 0 {
        let sum_h: f32 = heights[..start].iter().sum();
        let gaps = (start as f32) * VIRTUALIZE_ENTRY_GAP_PX;
        // Subtract one gap because `.gap_3()` on the container adds a gap between
        // the top spacer itself and the first mounted row.
        (sum_h + gaps - VIRTUALIZE_ENTRY_GAP_PX).max(0.0)
    } else {
        0.0
    };

    let bottom_spacer = if end < len {
        let count = len - end;
        let sum_h: f32 = heights[end..].iter().sum();
        let gaps = (count as f32) * VIRTUALIZE_ENTRY_GAP_PX;
        (sum_h + gaps - VIRTUALIZE_ENTRY_GAP_PX).max(0.0)
    } else {
        0.0
    };

    VirtualWindow { start, end, top_spacer, bottom_spacer }
}

/// Returns the estimated or measured `(y, height)` of `target_key` inside the
/// transcript container (used by keyboard prompt navigation, search jump, and
/// tick rail when jumping to an offscreen unmounted entry).
pub(super) fn estimate_entry_offset(
    entries: &[ThreadEntry],
    measured: &HashMap<u64, f32>,
    target_key: u64,
) -> Option<(f32, f32)> {
    let keyed: Vec<(u64, f32)> = entries
        .iter()
        .map(|entry| (entry.key, entry_height_or_est(entry, measured)))
        .collect();
    estimate_keyed_offset(&keyed, target_key)
}

pub(super) fn estimate_keyed_offset(entries: &[(u64, f32)], target_key: u64) -> Option<(f32, f32)> {
    let mut y = 16.0_f32;
    for &(key, h) in entries {
        if key == target_key {
            return Some((y, h));
        }
        y += h + VIRTUALIZE_ENTRY_GAP_PX;
    }
    None
}

#[derive(Clone, Copy, PartialEq, Props)]
pub struct AgentViewProps {
    /// The Agent tab ([`crate::state::AgentTab::id`]).
    pub tab: Prop<u32>,
    /// The column showing it ([`crate::panes::Group::id`]).
    pub group: Prop<u32>,
}

/// The mounted view for an Agent tab. A component: `TextView` descendants adopt
/// the nearest ancestor component's owner, so `markdown_parts` must be provided
/// by a component rather than a plain function nested inside `resizable_panel`.
#[component]
pub fn AgentView(props: AgentViewProps) -> impl IntoElement {
    let shell = crate::state::shell();
    let id = u64::from(props.tab.get_untracked());
    let group = u64::from(props.group.get_untracked());
    let Some(live) = SESSIONS.with(|s| s.borrow().get(&id).cloned()) else {
        return view()
            .flex_1()
            .items_center()
            .justify_center()
            .bg(move || Hsla::from(rgb(theme::current().xterm.background)))
            .child(text("Agent session ended").text_size(px(12.0)).text_color(muted()))
            .into_element();
    };
    provide_context(markdown_parts(shell));

    let tab_cwd = live.cwd.clone();
    let column_active = computed(move || {
        let dir = shell.directory();
        if dir != tab_cwd {
            return false;
        }
        shell.columns.with(|c| {
            c.get(&dir)
                .is_some_and(|cols| cols.active_group == group && cols.shown_in(group) == Some(id))
        })
    });
    let hub_ctx = use_context::<crate::hub::Hub>();
    let palette_open = computed(move || hub_ctx.is_some_and(|h| h.palette.with(Option::is_some)));
    let search_open = signal(false);
    let composer_focus = ComposerFocus::new(
        shell,
        group,
        column_active,
        hub_ctx,
        live.composer_segments,
        live.pending_focus,
        live.last_focused_target.clone(),
    );

    // Focus the composer input when this column becomes active, when a tab/column
    // click requests focus (`focus_pending`) while no composer input is focused or
    // targeted, or when the palette / panes overlay closes over it — mirroring `TermView`.
    let was_ready = Cell::new(false);
    let was_open = Cell::new(palette_open.get_untracked());
    {
        let focus = composer_focus.clone();
        effect(move || {
            let ready = column_active.get() && !shell.panes_overlay.get();
            let pending = shell.focus_pending.get();
            let open = palette_open.get();
            let prev_ready = was_ready.replace(ready);
            let prev_open = was_open.replace(open);
            if !ready {
                focus.clear_requested();
            }
            if open && !prev_open {
                if pending {
                    untracked(|| shell.focus_pending.set(false));
                }
                return;
            }
            if ready && (!open || pending) {
                let became_ready = !prev_ready;
                let palette_closed = prev_open && !open;
                let palette_focused = hub_ctx.is_some_and(|h| h.palette_focused.get_untracked());
                let should_focus = !search_open.get_untracked()
                    && ((became_ready && !focus.has_active_or_requested_focus() && !palette_focused)
                        || palette_closed
                        || (pending && !focus.has_active_or_requested_focus()));
                if should_focus && !focus.focus() {
                    // On initial mount the composer input ref receives its NodeId once
                    // the returned element tree mounts; retry once after mount, re-checking
                    // live ownership so we never steal focus if the user switched columns
                    // or opened the Command Palette in the meantime.
                    let focus_retry = focus.clone();
                    let allow_over_palette = open && pending;
                    spawn(async move {
                        let open_now = palette_open.get_untracked();
                        let palette_focused_now = hub_ctx.is_some_and(|h| h.palette_focused.get_untracked());
                        let still_allowed = column_active.get_untracked()
                            && !shell.panes_overlay.get_untracked()
                            && !search_open.get_untracked()
                            && !focus_retry.has_active_or_requested_focus()
                            && ((!open_now && !palette_focused_now)
                                || allow_over_palette
                                || shell.focus_pending.get_untracked());
                        if still_allowed {
                            focus_retry.focus();
                        }
                    });
                }
                if pending {
                    untracked(|| shell.focus_pending.set(false));
                }
            }
        });
    }

    // Re-focus the composer input whenever the Rivet window regains OS focus
    // while this ACP tab is in the active column and neither the palette nor
    // in-transcript search owns focus.
    {
        let focus = composer_focus.clone();
        nsh_core::element::desktop::current_window().on_focus_change(move |focused| {
            if !focused {
                return;
            }
            let palette_open_now = palette_open.get_untracked();
            let palette_focused = hub_ctx.is_some_and(|h| h.palette_focused.get_untracked());
            if column_active.get_untracked()
                && !shell.panes_overlay.get_untracked()
                && !palette_open_now
                && !palette_focused
                && !search_open.get_untracked()
                && !focus.has_active_or_requested_focus()
            {
                focus.focus();
                shell.focus_pending.set(false);
            }
        });
    }


    // Empty-state "Recent sessions" panel (#12): lazily fetches saved sessions
    // once when an idle tab has an empty transcript.
    let recent_sessions: Signal<Option<Vec<SessionSummary>>> = signal(None);
    let recent_loaded = Rc::new(Cell::new(false));
    {
        let entries_empty = live.entries;
        let status_empty = live.status;
        let live_recent = live.clone();
        let loaded = recent_loaded.clone();
        effect(move || {
            if cfg!(test) || loaded.get() {
                return;
            }
            if status_empty.get() != AgentStatus::Idle || !entries_empty.with(Vec::is_empty) {
                return;
            }
            let Some(tab) = shell.agent(id) else {
                return;
            };
            loaded.set(true);
            let live_client = live_recent.client();
            let current_sid = tab.session_id.clone();
            let (cwd, program, args) = (tab.cwd, tab.program, tab.args);
            spawn(async move {
                let res = git::off_thread(move || {
                    crate::acp_sessions::list_sessions_page(live_client.as_deref(), &cwd, &program, &args, None)
                })
                .await;
                if let Ok(mut page) = res {
                    page.sessions.retain(|s| current_sid.as_deref() != Some(s.session_id.as_str()));
                    if !page.sessions.is_empty() {
                        recent_sessions.set(Some(page.sessions.into_iter().take(5).collect()));
                    }
                }
            });
        });
    }

    let (initial_follow, saved_scroll, initial_scroll_y, initial_viewport_h) = {
        let follow = live.follow_tail.get();
        let mem = live.scroll_memory.borrow();
        let saved = if follow { None } else { mem.saved };
        let effective_follow = follow || saved.is_none();
        let init_y = match saved {
            Some(s) => s.y.max(0.0),
            None if effective_follow => mem.last_y.max(0.0),
            None => 0.0,
        };
        (effective_follow, saved, init_y, mem.last_viewport_h)
    };
    live.follow_tail.set(initial_follow);

    let scroll_ref = element_ref();
    let scroll_y = signal(initial_scroll_y);
    let content_h = signal(0.0_f32);
    let viewport_h = signal(initial_viewport_h);
    let viewport_w = signal(0.0_f32);
    let tail_state = Rc::new(RefCell::new(TailSeekState::for_mount(initial_follow, saved_scroll)));
    let seek_gen = Rc::new(Cell::new(0_u64));
    let view_alive = Rc::new(Cell::new(true));
    {
        let alive = view_alive.clone();
        cleanup(move || alive.set(false));
    }
    let user_bounds: Signal<HashMap<u64, (f32, f32)>> = signal(HashMap::new());
    let entry_bounds: Rc<RefCell<HashMap<u64, (f32, f32)>>> = Rc::new(RefCell::new(HashMap::new()));
    let scroll_memory = live.scroll_memory.clone();

    // In-transcript Cmd+F search & right-gutter turn outline tick rail (#3).
    let search_query = signal(String::new());
    let search_active_idx = signal(0_usize);
    let search_matches = computed({
        let entries = live.entries;
        move || {
            if !search_open.get() {
                return Vec::new();
            }
            let q = search_query.get();
            if q.trim().is_empty() {
                return Vec::new();
            }
            entries.with(|list| find_transcript_matches(list, &q))
        }
    });
    let active_match_key = computed(move || {
        if !search_open.get() {
            return None;
        }
        search_matches.with(|list| {
            if list.is_empty() {
                None
            } else {
                Some(list[search_active_idx.get().min(list.len() - 1)].entry_key)
            }
        })
    });
    let turn_ticks = computed({
        let entries = live.entries;
        move || {
            let ms = search_matches.get();
            entries.with(|list| build_turn_outline(list, &ms))
        }
    });
    let jump_to_entry: Rc<dyn Fn(u64)> = {
        let entries = live.entries;
        let mem = scroll_memory.clone();
        let entry_bounds = entry_bounds.clone();
        let follow = live.follow_tail.clone();
        let tail_state = tail_state.clone();
        let seek_gen = seek_gen.clone();
        let alive = view_alive.clone();
        Rc::new(move |entry_key: u64| {
            expand_thought_if_matched(entries, entry_key);
            let target = entry_bounds
                .borrow()
                .get(&entry_key)
                .copied()
                .or_else(|| user_bounds.with_untracked(|m| m.get(&entry_key).copied()))
                .or_else(|| {
                    entries.with_untracked(|list| {
                        estimate_entry_offset(list, &mem.borrow().measured_heights, entry_key)
                    })
                });
            if let Some((y, _h)) = target {
                follow.set(false);
                let action = tail_state.borrow_mut().cancel();
                apply_tail_seek_action(action, scroll_ref, scroll_y, &tail_state, &seek_gen, &alive);
                let dest = (y - 56.0).max(0.0);
                {
                    let mut m = mem.borrow_mut();
                    m.last_y = dest;
                    m.saved = Some(SavedScroll {
                        y: dest,
                        anchor: Some(ScrollAnchor { key: entry_key, offset: dest - y }),
                    });
                }
                scroll_y.set(dest);
                scroll_ref.scroll_to(point(px(0.0), px(dest)), true);
            }
        })
    };
    let jump_to_match: Rc<dyn Fn(usize)> = {
        let jump_entry = jump_to_entry.clone();
        Rc::new(move |idx: usize| {
            let key = search_matches.with_untracked(|list| list.get(idx).map(|m| m.entry_key));
            if let Some(k) = key {
                jump_entry(k);
            }
        })
    };
    // Auto-jump to the first match whenever the search query updates.
    {
        let jump_first = jump_to_match.clone();
        effect(move || {
            if !search_open.get() {
                return;
            }
            let _q = search_query.get();
            if !search_matches.with_untracked(Vec::is_empty) {
                jump_first(0);
            }
        });
    }
    // Bind Cmd+F / Ctrl+F when this Agent tab is active.
    {
        let search_cwd = live.cwd.clone();
        effect(move || {
            let active_here = column_active.get()
                && !shell.panes_overlay.get()
                && !palette_open.get()
                && shell.directory() == search_cwd
                && shell.shown(&search_cwd) == Some(id);
            if !active_here {
                return;
            }
            on_key_with("mod+f", KeyOptions { when: When::Always, ..Default::default() }, move |_| {
                search_open.set(true);
            });
        });
    }
    let close_search: Rc<dyn Fn()> = {
        let focus = composer_focus.clone();
        Rc::new(move || {
            search_open.set(false);
            focus.focus();
        })
    };
    let scroll_bucket = computed(move || virtual_scroll_bucket(scroll_y.get()));
    let virtual_window = computed({
        let entries = live.entries;
        let status = live.status;
        let mem = scroll_memory.clone();
        move || {
            let bucket = scroll_bucket.get();
            let vh = viewport_h.get();
            let active = matches!(
                status.get(),
                AgentStatus::Starting | AgentStatus::Running | AgentStatus::Permission
            );
            entries.with(|list| {
                compute_virtual_window(list, &mem.borrow().measured_heights, bucket, vh, active)
            })
        }
    });
    let sticky_overlay_h: Signal<Option<(u64, f32)>> = signal(None);
    let sticky_state = computed({
        let entries = live.entries;
        let mem = scroll_memory.clone();
        move || {
            let sy = scroll_y.get();
            if sy <= 0.5 {
                return None;
            }
            let win = virtual_window.get();
            let oh = sticky_overlay_h.get();
            let prompts: Vec<(u64, f32, f32)> = entries.with(|list| {
                let mem_ref = mem.borrow();
                let measured = &mem_ref.measured_heights;
                let mut out = Vec::new();
                let mut est_y = 16.0_f32;
                user_bounds.with(|ub| {
                    for (idx, e) in list.iter().enumerate() {
                        let row_h = entry_height_or_est(e, measured);
                        if matches!(e.kind, EntryKind::User { .. }) {
                            let mounted = idx >= win.start && idx < win.end;
                            let (row_y, actual_row_h) = if mounted {
                                ub.get(&e.key).copied().unwrap_or((est_y, row_h))
                            } else {
                                (est_y, row_h)
                            };
                            if actual_row_h > 0.0 {
                                let bubble_y = row_y + USER_ROW_TOP_INSET;
                                let bubble_h = (actual_row_h - USER_ROW_CHROME_V).max(1.0);
                                out.push((e.key, bubble_y, bubble_h));
                            }
                        }
                        est_y += row_h + VIRTUALIZE_ENTRY_GAP_PX;
                    }
                });
                out
            });
            let active = resolve_sticky_prompt(sy, &prompts, None)?;
            let measured_oh = oh.and_then(|(k, h)| (k == active.key).then_some(h));
            if measured_oh.is_some() {
                resolve_sticky_prompt(sy, &prompts, measured_oh)
            } else {
                Some(active)
            }
        }
    });
    let sticky_prompt = computed({
        let entries = live.entries;
        move || {
            let key = sticky_state.get()?.key;
            entries.with(|list| {
                list.iter().find_map(|e| {
                    if e.key == key {
                        if let EntryKind::User { text, attachments, .. } = e.kind {
                            return Some((e.key, text, attachments));
                        }
                    }
                    None
                })
            })
        }
    });
    let sticky_top = computed(move || sticky_state.get().map_or(STICKY_TOP, |s| s.top));
    let show_scroll_down = computed(move || can_scroll_down(scroll_y.get(), content_h.get(), viewport_h.get()));
    let follow_on_viewport = live.follow_tail.clone();
    let follow_on_scroll = live.follow_tail.clone();
    let follow_on_drag = live.follow_tail.clone();
    let follow_on_content = live.follow_tail.clone();
    let status_on_viewport = live.status;
    let status_on_content = live.status;

    // Keep any keyboard-highlighted sent user prompt scrolled cleanly into view.
    {
        let prompt_nav = live.prompt_nav;
        let entries_on_nav = live.entries;
        let mem_on_nav = scroll_memory.clone();
        let follow_on_nav = live.follow_tail.clone();
        let tail_on_nav = tail_state.clone();
        let gen_on_nav = seek_gen.clone();
        let alive_on_nav = view_alive.clone();
        effect(move || {
            let Some(PromptNav::Sent { entry_key }) = prompt_nav.get() else {
                return;
            };
            let Some((y, h)) = user_bounds
                .with_untracked(|m| m.get(&entry_key).copied())
                .or_else(|| {
                    entries_on_nav.with_untracked(|list| {
                        estimate_entry_offset(list, &mem_on_nav.borrow().measured_heights, entry_key)
                    })
                })
            else {
                return;
            };
            let hidden_by_sticky = sticky_prompt
                .get_untracked()
                .is_some_and(|(k, _, _)| k == entry_key);
            if let Some(target_y) = prompt_nav_scroll_target(
                y,
                h,
                scroll_y.get_untracked(),
                viewport_h.get_untracked(),
                hidden_by_sticky,
            ) {
                follow_on_nav.set(false);
                let action = tail_on_nav.borrow_mut().cancel();
                apply_tail_seek_action(action, scroll_ref, scroll_y, &tail_on_nav, &gen_on_nav, &alive_on_nav);
                {
                    let mut m = mem_on_nav.borrow_mut();
                    m.last_y = target_y;
                    m.saved = Some(SavedScroll {
                        y: target_y,
                        anchor: Some(ScrollAnchor { key: entry_key, offset: target_y - y }),
                    });
                }
                scroll_ref.scroll_to(point(px(0.0), px(target_y)), true);
            }
        });
    }

    // Watch for an unresponsive model, slow session startup, or active
    // background-job wait while this tab is mounted. On the initial transition
    // into a stall, trigger an immediate provider status check.
    {
        let update_stall = {
            let live = live.clone();
            move || {
                let st = live.status.get_untracked();
                let now = nsh_core::time::unix_ms();
                let active_tool = has_active_tool_untracked(&live);
                let last_activity = live.outage.last_activity_ms.get_untracked();
                let bg_jobs = live.outage.background_jobs.get_untracked();
                let (has_bg_job, bg_waiting, bg_elapsed) =
                    compute_background_job_state(st, active_tool, &bg_jobs, last_activity, now);
                if live.outage.background_waiting.get_untracked() != bg_waiting {
                    live.outage.background_waiting.set(bg_waiting);
                }
                if live.outage.background_elapsed_secs.get_untracked() != bg_elapsed {
                    live.outage.background_elapsed_secs.set(bg_elapsed);
                }
                let next = compute_stall_secs(st, active_tool, has_bg_job, last_activity, now);
                let prev = live.outage.unresponsive_secs.get_untracked();
                if next != prev {
                    live.outage.unresponsive_secs.set(next);
                    if prev.is_none() && next.is_some() {
                        outage::trigger_refresh(tab_provider_untracked(&live), false);
                    }
                }
            }
        };
        update_stall();
        set_interval(Duration::from_secs(2), update_stall);
    }

    let play_wave = should_play_load_wave(
        live.status.get_untracked(),
        &live.wave_played,
        live.started_at_ms,
        nsh_core::time::unix_ms(),
    );

    // Keep the component root as a plain `Tag::View` so `nsh-core`'s
    // `Core::retag` (which omits `node.shader` when retagging a `View` host
    // into a `Shader`) does not drop the dot-wave shader layer and uniforms.
    let press_focus = composer_focus.clone();
    view()
        .flex_1()
        .min_h(px(0.0))
        .flex_col()
        .on_press(move |_: &PressEvent| {
            let was_active = column_active.get_untracked();
            if !was_active {
                shell.set_active_column(group);
            }
            if !search_open.get_untracked() && (!was_active || !press_focus.has_active_or_requested_focus()) {
                press_focus.focus();
            }
            if shell.focus_pending.get_untracked() {
                shell.focus_pending.set(false);
            }
        })
        .child(
            dot_wave_backdrop(play_wave)
                .flex_1()
                .min_h(px(0.0))
                .flex_col()
                .p_3()
                .bg(move || Hsla::from(rgb(theme::current().xterm.background)))
                .child(
                    view()
                        .relative()
                        .flex_1()
                        .min_h(px(0.0))
                        .flex_col()
                        .child(
                            scroll()
                                .element_ref(&scroll_ref)
                                .flex_1()
                                .min_h(px(0.0))
                                .on_layout({
                                    let tail_state = tail_state.clone();
                                    let seek_gen = seek_gen.clone();
                                    let alive = view_alive.clone();
                                    let scroll_memory = scroll_memory.clone();
                                    move |b: &Bounds<Points>| {
                                        let vh = b.size.height.0;
                                        if vh > 0.5 {
                                            scroll_memory.borrow_mut().last_viewport_h = vh;
                                        }
                                        if (viewport_h.get_untracked() - vh).abs() >= 0.5 {
                                            viewport_h.set(vh);
                                        }
                                        let vw = b.size.width.0;
                                        if (viewport_w.get_untracked() - vw).abs() >= 0.5 {
                                            viewport_w.set(vw);
                                        }
                                        let active = matches!(
                                            status_on_viewport.get_untracked(),
                                            AgentStatus::Starting
                                                | AgentStatus::Running
                                                | AgentStatus::Permission
                                        );
                                        let action = tail_state.borrow_mut().on_viewport_layout(
                                            vh,
                                            follow_on_viewport.get(),
                                            active,
                                        );
                                        apply_tail_seek_action(
                                            action,
                                            scroll_ref,
                                            scroll_y,
                                            &tail_state,
                                            &seek_gen,
                                            &alive,
                                        );
                                    }
                                })
                                .on_scroll({
                                    let tail_state = tail_state.clone();
                                    let seek_gen = seek_gen.clone();
                                    let alive = view_alive.clone();
                                    let scroll_memory = scroll_memory.clone();
                                    let entry_bounds = entry_bounds.clone();
                                    let entries = live.entries;
                                    move |ev: &ScrollEvent| {
                                        let y = ev.offset.y.0;
                                        let clamped = y.max(0.0);
                                        if (scroll_y.get_untracked() - clamped).abs() >= 0.5 {
                                            scroll_y.set(clamped);
                                        }
                                        let ch = ev.content_size.height.0;
                                        if ch > 0.5 && (content_h.get_untracked() - ch).abs() >= 0.5 {
                                            content_h.set(ch);
                                        }
                                        let vh = ev.size.height.0;
                                        if vh > 0.5 {
                                            scroll_memory.borrow_mut().last_viewport_h = vh;
                                            if (viewport_h.get_untracked() - vh).abs() >= 0.5 {
                                                viewport_h.set(vh);
                                            }
                                        }
                                        let (next, action) = tail_state.borrow_mut().on_scroll(
                                            y,
                                            ch,
                                            vh,
                                            follow_on_scroll.get(),
                                        );
                                        follow_on_scroll.set(next);
                                        let seek_now = tail_state.borrow().seek;
                                        if seek_now == BottomSeek::Idle {
                                            record_scroll_memory(&scroll_memory, entries, &entry_bounds, clamped, next);
                                        }
                                        let action_is_none = action.cmd == ScrollCmd::None;
                                        apply_tail_seek_action(
                                            action,
                                            scroll_ref,
                                            scroll_y,
                                            &tail_state,
                                            &seek_gen,
                                            &alive,
                                        );
                                        if action_is_none && tail_state.borrow().is_restoring() {
                                            refine_restore_target(
                                                &scroll_memory,
                                                entries,
                                                &entry_bounds,
                                                scroll_ref,
                                                scroll_y,
                                                &tail_state,
                                                &seek_gen,
                                                &alive,
                                            );
                                        }
                                    }
                                })
                                .on_scroll_drag_start({
                                    let tail_state = tail_state.clone();
                                    let seek_gen = seek_gen.clone();
                                    let alive = view_alive.clone();
                                    let scroll_memory = scroll_memory.clone();
                                    let entry_bounds = entry_bounds.clone();
                                    let entries = live.entries;
                                    move |_: &Point<Points>| {
                                        let (next, action) = tail_state
                                            .borrow_mut()
                                            .on_scroll_drag_start(follow_on_drag.get());
                                        follow_on_drag.set(next);
                                        let y = tail_state.borrow().actual_y.max(0.0);
                                        record_scroll_memory(&scroll_memory, entries, &entry_bounds, y, next);
                                        apply_tail_seek_action(
                                            action,
                                            scroll_ref,
                                            scroll_y,
                                            &tail_state,
                                            &seek_gen,
                                            &alive,
                                        );
                                    }
                                })
                                .on_scroll_drag_end({
                                    let tail_state = tail_state.clone();
                                    move |_: &Point<Points>| {
                                        tail_state.borrow_mut().on_scroll_drag_end();
                                    }
                                })
                                .on_scroll_end({
                                    let tail_state = tail_state.clone();
                                    let seek_gen = seek_gen.clone();
                                    let alive = view_alive.clone();
                                    let scroll_memory = scroll_memory.clone();
                                    let entry_bounds = entry_bounds.clone();
                                    let follow = live.follow_tail.clone();
                                    let entries = live.entries;
                                    move |offset: &Point<Points>| {
                                        let action = tail_state.borrow_mut().on_scroll_end(offset.y.0);
                                        if tail_state.borrow().seek == BottomSeek::Idle {
                                            record_scroll_memory(
                                                &scroll_memory,
                                                entries,
                                                &entry_bounds,
                                                offset.y.0.max(0.0),
                                                follow.get(),
                                            );
                                        }
                                        apply_tail_seek_action(
                                            action,
                                            scroll_ref,
                                            scroll_y,
                                            &tail_state,
                                            &seek_gen,
                                            &alive,
                                        );
                                    }
                                })
                                .child(
                                    view()
                                        .w_full()
                                        .max_w(move || px(layout_max_w(shell)))
                                        .self_center()
                                        .px_4()
                                        .pt_4()
                                        .pb_4()
                                        .gap_3()
                                        .on_layout({
                                            let tail_state = tail_state.clone();
                                            let seek_gen = seek_gen.clone();
                                            let alive = view_alive.clone();
                                            move |b: &Bounds<Points>| {
                                                let h = b.size.height.0;
                                                if (content_h.get_untracked() - h).abs() >= 0.5 {
                                                    content_h.set(h);
                                                }
                                                let active = matches!(
                                                    status_on_content.get_untracked(),
                                                    AgentStatus::Starting
                                                        | AgentStatus::Running
                                                        | AgentStatus::Permission
                                                );
                                                let action = tail_state.borrow_mut().on_content_layout(
                                                    h,
                                                    follow_on_content.get(),
                                                    active,
                                                );
                                                apply_tail_seek_action(
                                                    action,
                                                    scroll_ref,
                                                    scroll_y,
                                                    &tail_state,
                                                    &seek_gen,
                                                    &alive,
                                                );
                                            }
                                        })
                                        .child(when(
                                            move || virtual_window.with(|w| w.top_spacer > 0.5),
                                            move || {
                                                view()
                                                    .w_full()
                                                    .h(move || px(virtual_window.with(|w| w.top_spacer)))
                                            },
                                        ))
                                        .child(each(
                                            {
                                                let entries = live.entries;
                                                move || {
                                                    let win = virtual_window.get();
                                                    entries.with(|list| {
                                                        let start = win.start.min(list.len());
                                                        let end = win.end.min(list.len()).max(start);
                                                        list[start..end].to_vec()
                                                    })
                                                }
                                            },
                                            |e| e.key,
                                            {
                                                let live_entry = live.clone();
                                                let scroll_memory = scroll_memory.clone();
                                                let entry_bounds = entry_bounds.clone();
                                                let tail_state = tail_state.clone();
                                                let seek_gen = seek_gen.clone();
                                                let alive = view_alive.clone();
                                                move |entry, _| {
                                                    let item = entry.get_untracked();
                                                    let key = item.key;
                                                    let is_user = matches!(item.kind, EntryKind::User { .. });
                                                    let scroll_memory = scroll_memory.clone();
                                                    let entry_bounds = entry_bounds.clone();
                                                    let tail_state = tail_state.clone();
                                                    let seek_gen = seek_gen.clone();
                                                    let alive = alive.clone();
                                                    let entries = live_entry.entries;
                                                    {
                                                        let eb = entry_bounds.clone();
                                                        cleanup(move || {
                                                            eb.borrow_mut().remove(&key);
                                                        });
                                                    }
                                                    let is_search_hit = move || active_match_key.get() == Some(key);
                                                    view()
                                                        .w_full()
                                                        .rounded(px(RADIUS + 2.0))
                                                        .border_1()
                                                        .border_color(move || {
                                                            if is_search_hit() {
                                                                Hsla::from(warning()).opacity(0.65)
                                                            } else {
                                                                rgba(0x00000000).into()
                                                            }
                                                        })
                                                        .on_layout(move |b: &Bounds<Points>| {
                                                            let h = b.size.height.0;
                                                            if h > 1.0 {
                                                                {
                                                                    let mut mem = scroll_memory.borrow_mut();
                                                                    let same = mem
                                                                        .measured_heights
                                                                        .get(&key)
                                                                        .is_some_and(|prev| (*prev - h).abs() < 1.0);
                                                                    if !same {
                                                                        mem.measured_heights.insert(key, h);
                                                                    }
                                                                }
                                                                let next = (b.origin.y.0, h);
                                                                let bounds_changed = {
                                                                    let mut map = entry_bounds.borrow_mut();
                                                                    let same = map.get(&key).is_some_and(|&(py, ph)| {
                                                                        (py - next.0).abs() < 0.5
                                                                            && (ph - next.1).abs() < 0.5
                                                                    });
                                                                    if !same {
                                                                        map.insert(key, next);
                                                                    }
                                                                    !same
                                                                };
                                                                if is_user {
                                                                    let same_ub = user_bounds.with_untracked(|m| {
                                                                        m.get(&key).is_some_and(|&(py, ph)| {
                                                                            (py - next.0).abs() < 0.5
                                                                                && (ph - next.1).abs() < 0.5
                                                                        })
                                                                    });
                                                                    if !same_ub {
                                                                        user_bounds.update(|m| {
                                                                            m.insert(key, next);
                                                                        });
                                                                    }
                                                                }
                                                                if bounds_changed && tail_state.borrow().is_restoring() {
                                                                    refine_restore_target(
                                                                        &scroll_memory,
                                                                        entries,
                                                                        &entry_bounds,
                                                                        scroll_ref,
                                                                        scroll_y,
                                                                        &tail_state,
                                                                        &seek_gen,
                                                                        &alive,
                                                                    );
                                                                }
                                                            }
                                                        })
                                                        .child(entry_row(
                                                            shell,
                                                            id,
                                                            live_entry.clone(),
                                                            item,
                                                            sticky_prompt,
                                                        ))
                                                }
                                            },
                                        ))
                                        .child(when(
                                            move || virtual_window.with(|w| w.bottom_spacer > 0.5),
                                            move || {
                                                view()
                                                    .w_full()
                                                    .h(move || px(virtual_window.with(|w| w.bottom_spacer)))
                                            },
                                        ))
                                        .child(when(
                                            {
                                                let entries_sig = live.entries;
                                                let status_sig = live.status;
                                                move || {
                                                    status_sig.get() == AgentStatus::Idle
                                                        && entries_sig.with(Vec::is_empty)
                                                        && recent_sessions.with(|r| r.as_ref().is_some_and(|v| !v.is_empty()))
                                                }
                                            },
                                            {
                                                let live_empty = live.clone();
                                                move || {
                                                    let live_all = live_empty.clone();
                                                    let live_rows = live_empty.clone();
                                                    let items = recent_sessions.get().unwrap_or_default();
                                                    let now = nsh_core::time::unix_ms() as u64;
                                                    let mut card = view()
                                                        .w_full()
                                                        .mt(px(24.0))
                                                        .rounded(px(RADIUS))
                                                        .bg(rgba(0x00000040))
                                                        .px(px(14.0))
                                                        .py(px(12.0))
                                                        .gap(px(6.0))
                                                        .child(
                                                            view()
                                                                .w_full()
                                                                .flex_row()
                                                                .items_center()
                                                                .justify_between()
                                                                .child(
                                                                    text("Recent sessions")
                                                                        .text_size(px(11.5))
                                                                        .font_weight(FontWeight::MEDIUM)
                                                                        .text_color(faint()),
                                                                )
                                                                .child(
                                                                    text("View all…")
                                                                        .text_size(px(11.0))
                                                                        .text_color(muted())
                                                                        .hover(|s| s.text_color(rgb(FG)))
                                                                        .cursor_pointer()
                                                                        .on_press(move || pick_session(shell, id, &live_all, false)),
                                                                ),
                                                        );
                                                    for session in items {
                                                        let live_pick = live_rows.clone();
                                                        let sid = session.session_id.clone();
                                                        card = card.child(session_summary_row(
                                                            &session,
                                                            now,
                                                            None,
                                                            move || reload_session(shell, id, &live_pick, Some(sid.clone())),
                                                        ));
                                                    }
                                                    card
                                                }
                                            },
                                        ))
                                        .child(chat_spinner(live.clone())),
                                ),
                        )
                        .child(sticky_prompt_overlay(
                            shell,
                            sticky_prompt,
                            sticky_top,
                            sticky_overlay_h,
                            live.entries,
                            scroll_memory.clone(),
                            user_bounds,
                            scroll_ref,
                            live.follow_tail.clone(),
                            {
                                let tail_state = tail_state.clone();
                                let seek_gen = seek_gen.clone();
                                let alive = view_alive.clone();
                                Rc::new(move || {
                                    let action = tail_state.borrow_mut().cancel();
                                    apply_tail_seek_action(
                                        action,
                                        scroll_ref,
                                        scroll_y,
                                        &tail_state,
                                        &seek_gen,
                                        &alive,
                                    );
                                })
                            },
                        ))
                        .child(scroll_to_bottom_overlay(
                            show_scroll_down,
                            {
                                let follow = live.follow_tail.clone();
                                let scroll_memory = scroll_memory.clone();
                                let tail_state = tail_state.clone();
                                let seek_gen = seek_gen.clone();
                                let alive = view_alive.clone();
                                Rc::new(move || {
                                    follow.set(true);
                                    scroll_memory.borrow_mut().saved = None;
                                    let action = tail_state.borrow_mut().start_animate_to_bottom();
                                    apply_tail_seek_action(
                                        action,
                                        scroll_ref,
                                        scroll_y,
                                        &tail_state,
                                        &seek_gen,
                                        &alive,
                                    );
                                })
                            },
                        ))
                        .child(transcript_find_bar(
                            search_open,
                            search_query,
                            search_active_idx,
                            search_matches,
                            jump_to_match,
                            close_search,
                        ))
                        .child(transcript_tick_rail(
                            turn_ticks,
                            viewport_w,
                            jump_to_entry,
                        )),
                )
                .child(
                    view()
                        .w_full()
                        .max_w(move || px(layout_max_w(shell)))
                        .self_center()
                        .mt_1()
                        .gap_2()
                        .child(permission_bar(shell, id, live.clone()))
                        .child(question_bar(shell, id, live.clone()))
                        .child(mcp_drift_banner(shell, id, live.clone()))
                        .child(mcp_auth_banner(shell, id, live.clone()))
                        .child(outage_bar(shell, id, live.clone()))
                        .child(background_job_bar(shell, id, live.clone()))
                        .child(error_bar(live.error, live.outage))
                        .child(queued_prompt_bar(shell, id, live.clone()))
                        .child(composer(shell, id, live, composer_focus)),
                ),
        )
        .into_element()
}

pub(super) const TAIL_SLOP: f32 = 24.0;
pub(super) const SCROLL_DOWN_THRESHOLD: f32 = 4.0;
pub(super) const SCROLL_DOWN_ARROW_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M12 5v14"/><path d="m19 12-7 7-7-7"/></svg>"#;

/// Returns whether the chat transcript has remaining scrollable content below
/// the current viewport position.
pub(super) fn can_scroll_down(scroll_y: f32, content_h: f32, viewport_h: f32) -> bool {
    if viewport_h <= 0.5 || content_h <= 0.5 {
        return false;
    }
    let max_y = (content_h - viewport_h).max(0.0);
    max_y - scroll_y.max(0.0) > SCROLL_DOWN_THRESHOLD
}

/// Computes the target `scroll_y` needed to keep a keyboard-highlighted sent
/// user prompt at `[prompt_y, prompt_y + prompt_h]` comfortably inside the
/// viewport `[scroll_y, scroll_y + viewport_h]`, returning `None` when it is
/// already visible and not hidden behind the sticky prompt overlay.
pub(super) fn prompt_nav_scroll_target(
    prompt_y: f32,
    prompt_h: f32,
    scroll_y: f32,
    viewport_h: f32,
    hidden_by_sticky: bool,
) -> Option<f32> {
    if viewport_h <= 0.5 {
        return None;
    }
    let pad = 24.0_f32.min(viewport_h * 0.15);
    if hidden_by_sticky || prompt_y < scroll_y + pad {
        return Some((prompt_y - pad).max(0.0));
    }
    if prompt_h > viewport_h - 2.0 * pad {
        let target = (prompt_y - pad).max(0.0);
        return ((target - scroll_y).abs() >= 1.0).then_some(target);
    }
    if prompt_y + prompt_h > scroll_y + viewport_h - pad {
        return Some((prompt_y + prompt_h - viewport_h + pad).max(0.0));
    }
    None
}

pub(super) fn next_follow_tail(follow: bool, y: f32, prev_y: f32, content_h: f32, viewport_h: f32) -> bool {
    let max_y = (content_h - viewport_h).max(0.0);
    if max_y <= 0.5 {
        return true;
    }
    let scrolled_up = y < prev_y - 0.5;
    if scrolled_up && y < max_y - 1.0 {
        return false;
    }
    if max_y - y > TAIL_SLOP {
        false
    } else if !scrolled_up {
        true
    } else {
        follow
    }
}

/// Quiet duration (ms) with no further layout growth or snap re-issues before
/// a `BottomSeek::Snap` or `BottomSeek::Restore` concludes that culled content
/// has finished measuring and the transcript has settled.
pub(super) const BOTTOM_SEEK_SETTLE_MS: u64 = 220;
/// Fallback deadline (ms) for an animated scroll-to-bottom (`nsh`'s native
/// scroll animation is 300ms) in case `on_scroll_end` is delayed or omitted.
pub(super) const BOTTOM_SEEK_ANIMATE_TIMEOUT_MS: u64 = 450;
/// Safety cap on consecutive snap re-issues for an unchanged target.
pub(super) const BOTTOM_SEEK_MAX_REISSUES: u8 = 8;
/// Safety cap on approximate anchor-convergence hops while restoring a saved
/// non-tail scroll position across culled/virtualized layouts.
pub(super) const RESTORE_MAX_HOPS: u8 = 12;

/// Anchor capturing which transcript entry sat at the top of the scroll
/// viewport and how many points below that entry's top edge the viewport began.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ScrollAnchor {
    pub(super) key: u64,
    pub(super) offset: f32,
}

/// Persisted scroll position for an ACP session across view unmount/remount
/// (tab switches, worktree switches, and column moves).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct SavedScroll {
    pub(super) y: f32,
    pub(super) anchor: Option<ScrollAnchor>,
}

/// Per-session scroll memory held on [`LiveAgent`] so switching tabs or moving
/// columns restores the exact scroll position and virtualized row heights.
#[derive(Debug, Default)]
pub(super) struct ScrollMemory {
    /// Saved reading position when `follow_tail` is `false`.
    pub(super) saved: Option<SavedScroll>,
    /// Last known scroll offset (even when `follow_tail` is `true`) to seed
    /// `virtual_window` on remount.
    pub(super) last_y: f32,
    /// Last known scroll viewport height to avoid flashing all virtualized
    /// entries on tab remount.
    pub(super) last_viewport_h: f32,
    /// Measured entry heights (`ThreadEntry::key -> height`) persisted across
    /// tab switches so virtualized spacers stay accurate on remount.
    pub(super) measured_heights: HashMap<u64, f32>,
}

impl ScrollMemory {
    pub(super) fn reset_transcript(&mut self) {
        self.saved = None;
        self.last_y = 0.0;
        self.measured_heights.clear();
    }
}

/// Identifies the transcript entry sitting at the top of the scroll viewport
/// (`scroll_y`) and the offset `scroll_y - entry_top_y` within it.
///
/// Prefers currently mounted entries (`mounted_bounds`) so inaccurate height
/// estimates for culled offscreen entries above the viewport cannot pick the
/// wrong anchor, falling back to estimated offsets when no mounted entry
/// covers `scroll_y`.
pub(super) fn compute_scroll_anchor(
    entries: &[ThreadEntry],
    mounted_bounds: &HashMap<u64, (f32, f32)>,
    measured_heights: &HashMap<u64, f32>,
    scroll_y: f32,
) -> Option<ScrollAnchor> {
    if entries.is_empty() {
        return None;
    }
    let y_target = scroll_y.max(0.0);

    let mut prev_mounted_idx: Option<usize> = None;
    let mut last_mounted: Option<(usize, u64, f32)> = None;
    for (idx, entry) in entries.iter().enumerate() {
        let Some(&(ey, eh)) = mounted_bounds.get(&entry.key) else {
            continue;
        };
        let row_end = ey + eh + VIRTUALIZE_ENTRY_GAP_PX;
        if ey <= y_target && row_end > y_target {
            return Some(ScrollAnchor { key: entry.key, offset: y_target - ey });
        }
        if ey > y_target {
            if idx == 0 || prev_mounted_idx == Some(idx - 1) {
                return Some(ScrollAnchor { key: entry.key, offset: y_target - ey });
            }
            break;
        }
        prev_mounted_idx = Some(idx);
        last_mounted = Some((idx, entry.key, ey));
    }
    if let Some((idx, key, ey)) = last_mounted {
        if idx + 1 == entries.len() && ey <= y_target {
            return Some(ScrollAnchor { key, offset: y_target - ey });
        }
    }

    let mut est_y = 16.0_f32;
    let mut last: Option<(u64, f32)> = None;
    for entry in entries {
        let (ey, eh) = if let Some(&(my, mh)) = mounted_bounds.get(&entry.key) {
            (my, mh)
        } else {
            (est_y, entry_height_or_est(entry, measured_heights))
        };
        if ey + eh + VIRTUALIZE_ENTRY_GAP_PX > y_target {
            return Some(ScrollAnchor { key: entry.key, offset: y_target - ey });
        }
        last = Some((entry.key, ey));
        est_y = ey + eh + VIRTUALIZE_ENTRY_GAP_PX;
    }
    last.map(|(key, ey)| ScrollAnchor { key, offset: y_target - ey })
}

/// Resolves the scroll offset `y` for a [`SavedScroll`] against the current
/// mounted layout (`mounted_bounds`) and persisted `measured_heights`.
///
/// Returns `(target_y, anchor_exact)`:
/// - `anchor_exact == true` when the saved anchor entry itself is currently
///   laid out (or no anchor was recorded), meaning `target_y` is exact.
/// - `anchor_exact == false` when the anchor entry has not laid out yet and
///   `target_y` was extrapolated from the nearest mounted entry (or `saved.y`).
pub(super) fn resolve_restore_target(
    saved: SavedScroll,
    entries: &[ThreadEntry],
    mounted_bounds: &HashMap<u64, (f32, f32)>,
    measured_heights: &HashMap<u64, f32>,
) -> (f32, bool) {
    let Some(anchor) = saved.anchor else {
        return (saved.y.max(0.0), true);
    };
    if let Some(&(ey, _eh)) = mounted_bounds.get(&anchor.key) {
        return ((ey + anchor.offset).max(0.0), true);
    }
    let Some(idx_k) = entries.iter().position(|e| e.key == anchor.key) else {
        return (saved.y.max(0.0), true);
    };

    let nearest = entries
        .iter()
        .enumerate()
        .filter_map(|(idx, e)| mounted_bounds.get(&e.key).map(|&(y, h)| (idx, y, h)))
        .min_by_key(|(idx, _, _)| idx.abs_diff(idx_k));

    if let Some((idx_m, m_y, m_h)) = nearest {
        let est_entry_y = if idx_m < idx_k {
            let mut delta = m_h + VIRTUALIZE_ENTRY_GAP_PX;
            for e in &entries[(idx_m + 1)..idx_k] {
                delta += entry_height_or_est(e, measured_heights) + VIRTUALIZE_ENTRY_GAP_PX;
            }
            m_y + delta
        } else {
            let mut delta = 0.0_f32;
            for e in &entries[idx_k..idx_m] {
                delta += entry_height_or_est(e, measured_heights) + VIRTUALIZE_ENTRY_GAP_PX;
            }
            (m_y - delta).max(0.0)
        };
        return ((est_entry_y + anchor.offset).max(0.0), false);
    }

    (saved.y.max(0.0), false)
}

fn record_scroll_memory(
    scroll_memory: &Rc<RefCell<ScrollMemory>>,
    entries: Signal<Vec<ThreadEntry>>,
    entry_bounds: &Rc<RefCell<HashMap<u64, (f32, f32)>>>,
    y: f32,
    follow_tail: bool,
) {
    let clamped = y.max(0.0);
    let mut mem = scroll_memory.borrow_mut();
    mem.last_y = clamped;
    if follow_tail {
        mem.saved = None;
    } else {
        let anchor = entries.with_untracked(|list| {
            compute_scroll_anchor(list, &entry_bounds.borrow(), &mem.measured_heights, clamped)
        });
        mem.saved = Some(SavedScroll { y: clamped, anchor });
    }
}

#[allow(clippy::too_many_arguments)]
fn refine_restore_target(
    scroll_memory: &Rc<RefCell<ScrollMemory>>,
    entries: Signal<Vec<ThreadEntry>>,
    entry_bounds: &Rc<RefCell<HashMap<u64, (f32, f32)>>>,
    scroll_ref: ElementRef,
    scroll_y: Signal<f32>,
    tail_state: &Rc<RefCell<TailSeekState>>,
    seek_gen: &Rc<Cell<u64>>,
    alive: &Rc<Cell<bool>>,
) {
    let saved = scroll_memory.borrow().saved;
    let Some(saved) = saved else {
        return;
    };
    let (target_y, anchor_exact) = entries.with_untracked(|list| {
        let eb = entry_bounds.borrow();
        let mem = scroll_memory.borrow();
        resolve_restore_target(saved, list, &eb, &mem.measured_heights)
    });
    let action = tail_state.borrow_mut().on_restore_target(target_y, anchor_exact);
    apply_tail_seek_action(action, scroll_ref, scroll_y, tail_state, seek_gen, alive);
}

/// Programmatic scroll seek mode for an ACP transcript.
///
/// `nsh-core` culls offscreen scroll content and lays out culled text with
/// heuristic size estimates (`cull.rs` / `estimate_text`). A one-shot
/// `scroll_to_end` or `scroll_to` resolves against that estimated height; once
/// the viewport moves, culled nodes mount, measure for real (`measure_for_real`),
/// and shift surrounding content. Keeping a seek active until layout settles lets
/// tail-following tab switches, down-arrow clicks, and scrolled-up tab switches
/// all land cleanly at their exact destination.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum BottomSeek {
    Idle,
    /// Instant snap to bottom (initial mount / tab switch when following tail,
    /// large jump on prompt submit, or brief post-arrival settle after an
    /// animated seek).
    Snap,
    /// Animated scroll to bottom (down-arrow button click).
    Animate,
    /// Instant restore to a saved non-tail scroll position across tab/worktree
    /// switches, converging onto the saved viewport anchor as culled/virtualized
    /// entries finish laying out.
    Restore {
        target_y: f32,
        anchor_exact: bool,
        hops: u8,
        pending_snap: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum ScrollCmd {
    None,
    SnapToEnd,
    AnimateToEnd,
    SnapTo(f32),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct SeekAction {
    pub(super) cmd: ScrollCmd,
    pub(super) optimistic_y: Option<f32>,
    pub(super) arm_settle_ms: Option<u64>,
    pub(super) cancel_timer: bool,
}

impl SeekAction {
    pub(super) const fn none() -> Self {
        Self {
            cmd: ScrollCmd::None,
            optimistic_y: None,
            arm_settle_ms: None,
            cancel_timer: false,
        }
    }

    pub(super) const fn cancel_timer() -> Self {
        Self {
            cmd: ScrollCmd::None,
            optimistic_y: None,
            arm_settle_ms: None,
            cancel_timer: true,
        }
    }

    pub(super) const fn settle(ms: u64) -> Self {
        Self {
            cmd: ScrollCmd::None,
            optimistic_y: None,
            arm_settle_ms: Some(ms),
            cancel_timer: false,
        }
    }

    pub(super) const fn snap(max_y: f32) -> Self {
        Self {
            cmd: ScrollCmd::SnapToEnd,
            optimistic_y: Some(max_y),
            arm_settle_ms: Some(BOTTOM_SEEK_SETTLE_MS),
            cancel_timer: false,
        }
    }

    pub(super) const fn snap_to(y: f32) -> Self {
        Self {
            cmd: ScrollCmd::SnapTo(y),
            optimistic_y: Some(y),
            arm_settle_ms: Some(BOTTOM_SEEK_SETTLE_MS),
            cancel_timer: false,
        }
    }

    pub(super) const fn snap_unknown_vh() -> Self {
        Self {
            cmd: ScrollCmd::SnapToEnd,
            optimistic_y: None,
            arm_settle_ms: Some(BOTTOM_SEEK_SETTLE_MS),
            cancel_timer: false,
        }
    }

    pub(super) const fn snap_no_timer(max_y: f32) -> Self {
        Self {
            cmd: ScrollCmd::SnapToEnd,
            optimistic_y: Some(max_y),
            arm_settle_ms: None,
            cancel_timer: false,
        }
    }

    pub(super) const fn snap_no_timer_unknown_vh() -> Self {
        Self {
            cmd: ScrollCmd::SnapToEnd,
            optimistic_y: None,
            arm_settle_ms: None,
            cancel_timer: false,
        }
    }

    pub(super) const fn animate() -> Self {
        Self {
            cmd: ScrollCmd::AnimateToEnd,
            optimistic_y: None,
            arm_settle_ms: Some(BOTTOM_SEEK_ANIMATE_TIMEOUT_MS),
            cancel_timer: false,
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct TailSeekState {
    pub(super) seek: BottomSeek,
    pub(super) dragging: bool,
    pub(super) actual_y: f32,
    pub(super) last_scroll_ch: f32,
    pub(super) content_h: f32,
    pub(super) viewport_h: f32,
    pub(super) last_target_max_y: f32,
    pub(super) reissues: u8,
}

impl TailSeekState {
    pub(super) fn new() -> Self {
        Self {
            seek: BottomSeek::Snap,
            dragging: false,
            actual_y: 0.0,
            last_scroll_ch: 0.0,
            content_h: 0.0,
            viewport_h: 0.0,
            last_target_max_y: -1.0,
            reissues: 0,
        }
    }

    pub(super) fn for_mount(follow_tail: bool, saved: Option<SavedScroll>) -> Self {
        if follow_tail {
            return Self::new();
        }
        let Some(saved) = saved else {
            return Self::new();
        };
        let target_y = saved.y.max(0.0);
        if target_y <= 0.5 {
            // Saved at the top of the transcript; a fresh Scroll already mounts
            // at y = 0.0, so stay Idle without snapping to the bottom.
            return Self { seek: BottomSeek::Idle, ..Self::new() };
        }
        Self {
            seek: BottomSeek::Restore {
                target_y,
                anchor_exact: saved.anchor.is_none(),
                hops: 0,
                pending_snap: false,
            },
            ..Self::new()
        }
    }

    pub(super) fn is_restoring(&self) -> bool {
        matches!(self.seek, BottomSeek::Restore { .. })
    }

    pub(super) fn record_target(&mut self, max_y: f32) {
        if (max_y - self.last_target_max_y).abs() >= 0.5 {
            self.last_target_max_y = max_y;
            self.reissues = 1;
        } else {
            self.reissues = self.reissues.saturating_add(1);
        }
    }

    fn clamp_restore_target(&self, target_y: f32) -> f32 {
        let target = target_y.max(0.0);
        if self.viewport_h > 0.5 && self.content_h > 0.5 {
            target.min((self.content_h - self.viewport_h).max(0.0))
        } else {
            target
        }
    }

    fn issue_restore_snap(&mut self, target_y: f32, anchor_exact: bool, count_hop: bool) -> SeekAction {
        let BottomSeek::Restore { mut hops, pending_snap, .. } = self.seek else {
            return SeekAction::none();
        };
        if self.viewport_h <= 0.5 || self.content_h <= 0.5 {
            self.seek = BottomSeek::Restore { target_y, anchor_exact, hops, pending_snap };
            return SeekAction::none();
        }
        let clamped_target = self.clamp_restore_target(target_y);
        let actual = self.actual_y.max(0.0);
        let target_changed = (clamped_target - self.last_target_max_y).abs() >= 0.5;
        let needs_move = self.last_target_max_y < 0.0 || (clamped_target - actual).abs() > 0.5;
        if needs_move {
            if target_changed {
                if !count_hop || hops < RESTORE_MAX_HOPS {
                    if count_hop {
                        hops = hops.saturating_add(1);
                    }
                    self.record_target(clamped_target);
                    self.seek = BottomSeek::Restore {
                        target_y,
                        anchor_exact,
                        hops,
                        pending_snap: true,
                    };
                    return SeekAction::snap_to(clamped_target);
                }
            } else if self.reissues < BOTTOM_SEEK_MAX_REISSUES {
                self.record_target(clamped_target);
                self.seek = BottomSeek::Restore {
                    target_y,
                    anchor_exact,
                    hops,
                    pending_snap: true,
                };
                return SeekAction::snap_to(clamped_target);
            }
        }
        self.seek = BottomSeek::Restore {
            target_y,
            anchor_exact,
            hops,
            pending_snap: false,
        };
        SeekAction::settle(BOTTOM_SEEK_SETTLE_MS)
    }

    pub(super) fn on_restore_target(&mut self, target_y: f32, anchor_exact: bool) -> SeekAction {
        if self.dragging {
            return SeekAction::none();
        }
        let BottomSeek::Restore {
            target_y: prev_target,
            anchor_exact: prev_exact,
            hops,
            pending_snap,
        } = self.seek
        else {
            return SeekAction::none();
        };
        let changed = (target_y - prev_target).abs() >= 0.5 || (anchor_exact && !prev_exact);
        if !changed {
            return SeekAction::none();
        }
        // While an approximate search hop is already in flight, record the
        // refined estimate without spamming duplicate `SnapTo`s in the same
        // layout frame; an exact anchor hit always refines immediately.
        if !anchor_exact && pending_snap {
            self.seek = BottomSeek::Restore { target_y, anchor_exact, hops, pending_snap };
            return SeekAction::none();
        }
        let count_hop = !anchor_exact && self.last_target_max_y >= 0.0;
        self.issue_restore_snap(target_y, anchor_exact, count_hop)
    }

    pub(super) fn on_viewport_layout(&mut self, vh: f32, follow_tail: bool, _active_status: bool) -> SeekAction {
        let prev_vh = self.viewport_h;
        self.viewport_h = vh;
        if vh <= 0.5 || self.content_h <= 0.5 || self.dragging {
            return SeekAction::none();
        }
        let max_y = (self.content_h - vh).max(0.0);
        let shrank = prev_vh > 0.5 && vh < prev_vh - 0.5;
        match self.seek {
            BottomSeek::Snap => {
                if max_y > 0.5 && (prev_vh <= 0.5 || shrank || max_y - self.actual_y.max(0.0) > 0.5) {
                    if (max_y - self.last_target_max_y).abs() >= 0.5 || self.reissues < BOTTOM_SEEK_MAX_REISSUES {
                        self.record_target(max_y);
                        return SeekAction::snap(max_y);
                    }
                }
                SeekAction::settle(BOTTOM_SEEK_SETTLE_MS)
            }
            BottomSeek::Restore { target_y, anchor_exact, .. } => {
                self.issue_restore_snap(target_y, anchor_exact, false)
            }
            BottomSeek::Animate => {
                if shrank && max_y > self.last_target_max_y + 1.0 {
                    self.record_target(max_y);
                    return SeekAction::animate();
                }
                SeekAction::none()
            }
            BottomSeek::Idle => {
                if shrank && follow_tail && max_y > 0.5 {
                    self.seek = BottomSeek::Snap;
                    self.record_target(max_y);
                    return SeekAction::snap(max_y);
                }
                SeekAction::none()
            }
        }
    }

    pub(super) fn on_content_layout(&mut self, h: f32, follow_tail: bool, active_status: bool) -> SeekAction {
        let prev_h = self.content_h;
        self.content_h = h;
        if self.dragging {
            return SeekAction::none();
        }
        let vh = self.viewport_h;
        let max_y = if vh > 0.5 { (h - vh).max(0.0) } else { 0.0 };
        match self.seek {
            BottomSeek::Snap => {
                if vh <= 0.5 {
                    if prev_h <= 0.5 && h > 0.5 {
                        self.reissues = 0;
                        return SeekAction::snap_unknown_vh();
                    }
                    return SeekAction::settle(BOTTOM_SEEK_SETTLE_MS);
                }
                if max_y > 0.5 && (prev_h <= 0.5 || h > prev_h + 0.5 || max_y - self.actual_y.max(0.0) > 0.5) {
                    if (max_y - self.last_target_max_y).abs() >= 0.5 || self.reissues < BOTTOM_SEEK_MAX_REISSUES {
                        self.record_target(max_y);
                        return SeekAction::snap(max_y);
                    }
                }
                SeekAction::settle(BOTTOM_SEEK_SETTLE_MS)
            }
            BottomSeek::Restore { target_y, anchor_exact, hops, .. } => {
                if vh <= 0.5 {
                    if prev_h <= 0.5 && h > 0.5 && target_y > 0.5 {
                        self.reissues = 0;
                        self.seek = BottomSeek::Restore {
                            target_y,
                            anchor_exact,
                            hops,
                            pending_snap: true,
                        };
                        return SeekAction::snap_to(target_y);
                    }
                    return SeekAction::settle(BOTTOM_SEEK_SETTLE_MS);
                }
                self.issue_restore_snap(target_y, anchor_exact, false)
            }
            BottomSeek::Animate => {
                if vh > 0.5 && max_y > self.last_target_max_y + 4.0 {
                    self.record_target(max_y);
                    return SeekAction::animate();
                }
                SeekAction::none()
            }
            BottomSeek::Idle => {
                if h > prev_h + 0.5 && follow_tail && (prev_h <= 0.5 || active_status) {
                    let large_jump = vh > 0.5 && max_y - self.actual_y.max(0.0) > vh * 0.5;
                    if prev_h <= 0.5 || large_jump {
                        self.seek = BottomSeek::Snap;
                        if vh > 0.5 {
                            self.record_target(max_y);
                            return SeekAction::snap(max_y);
                        }
                        return SeekAction::snap_unknown_vh();
                    }
                    if vh > 0.5 {
                        return SeekAction::snap_no_timer(max_y);
                    }
                    return SeekAction::snap_no_timer_unknown_vh();
                }
                SeekAction::none()
            }
        }
    }

    pub(super) fn on_scroll(&mut self, y: f32, ch: f32, vh: f32, follow_tail: bool) -> (bool, SeekAction) {
        let clamped = y.max(0.0);
        let prev_y = self.actual_y;
        let prev_ch = self.last_scroll_ch;
        self.actual_y = y;
        self.last_scroll_ch = ch;
        if ch > 0.5 {
            self.content_h = ch;
        }
        if vh > 0.5 {
            self.viewport_h = vh;
        }
        let effective_ch = if ch > 0.5 { ch } else { self.content_h };
        let effective_vh = if vh > 0.5 { vh } else { self.viewport_h };
        let max_y = (effective_ch - effective_vh).max(0.0);

        match self.seek {
            BottomSeek::Idle => (next_follow_tail(follow_tail, y, prev_y, effective_ch, effective_vh), SeekAction::none()),
            BottomSeek::Snap => {
                // Detect a manual upward scroll (e.g. mouse wheel or PageUp)
                // without ScrollDragStart. Require stable content height so
                // `resize_anchor` shifting y upward when an estimated block
                // shrinks does not falsely abort the mount snap.
                let content_stable = prev_ch > 0.5 && (ch - prev_ch).abs() < 0.5;
                if y < prev_y - 0.5 && y < max_y - 1.0 && content_stable {
                    self.seek = BottomSeek::Idle;
                    return (false, SeekAction::cancel_timer());
                }
                if effective_vh > 0.5 && max_y - clamped > 0.5 {
                    let target_grew = max_y > self.last_target_max_y + 0.5;
                    if target_grew || self.reissues < BOTTOM_SEEK_MAX_REISSUES {
                        self.record_target(max_y);
                        return (true, SeekAction::snap(max_y));
                    }
                }
                (true, SeekAction::settle(BOTTOM_SEEK_SETTLE_MS))
            }
            BottomSeek::Restore { target_y, anchor_exact, hops, pending_snap } => {
                let clamped_target = self.clamp_restore_target(target_y);
                let content_stable = prev_ch > 0.5 && (ch - prev_ch).abs() < 0.5;
                let was_at_target = self.last_target_max_y >= 0.0
                    && (prev_y.max(0.0) - self.last_target_max_y).abs() <= 2.0;
                let moved_away = (y - prev_y).abs() > 0.5
                    && (clamped - clamped_target).abs() > 2.0
                    && (clamped - self.last_target_max_y).abs() > 2.0;
                if content_stable && was_at_target && moved_away {
                    self.seek = BottomSeek::Idle;
                    let next = next_follow_tail(false, y, prev_y, effective_ch, effective_vh);
                    return (next, SeekAction::cancel_timer());
                }
                self.seek = BottomSeek::Restore {
                    target_y,
                    anchor_exact,
                    hops,
                    pending_snap: false,
                };
                let action = self.issue_restore_snap(target_y, anchor_exact, !anchor_exact && pending_snap);
                (false, action)
            }
            BottomSeek::Animate => {
                let content_stable = prev_ch > 0.5 && (ch - prev_ch).abs() < 0.5;
                if y < prev_y - 0.5 && y < max_y - 1.0 && content_stable {
                    self.seek = BottomSeek::Idle;
                    return (false, SeekAction::cancel_timer());
                }
                if effective_vh > 0.5 && max_y > self.last_target_max_y + 4.0 {
                    self.record_target(max_y);
                    return (true, SeekAction::animate());
                }
                (true, SeekAction::none())
            }
        }
    }

    pub(super) fn on_scroll_drag_start(&mut self, follow_tail: bool) -> (bool, SeekAction) {
        self.dragging = true;
        let was_seeking = self.seek != BottomSeek::Idle;
        self.seek = BottomSeek::Idle;
        let next = if was_seeking && can_scroll_down(self.actual_y, self.content_h, self.viewport_h) {
            false
        } else {
            follow_tail
        };
        (next, SeekAction::cancel_timer())
    }

    pub(super) fn on_scroll_drag_end(&mut self) {
        self.dragging = false;
    }

    pub(super) fn on_scroll_end(&mut self, y: f32) -> SeekAction {
        self.dragging = false;
        self.actual_y = y;
        if self.seek != BottomSeek::Animate {
            return SeekAction::none();
        }
        let clamped = y.max(0.0);
        let max_y = if self.viewport_h > 0.5 {
            (self.content_h - self.viewport_h).max(0.0)
        } else {
            0.0
        };
        if self.viewport_h > 0.5 && max_y - clamped > SCROLL_DOWN_THRESHOLD {
            if (max_y - self.last_target_max_y).abs() >= 0.5 || self.reissues < BOTTOM_SEEK_MAX_REISSUES {
                self.record_target(max_y);
                return SeekAction::animate();
            }
        }
        // Arrived at the current bottom: keep a brief Snap settle window so any
        // newly unculled bottom content that finishes measuring right after
        // landing snaps cleanly to the final bottom.
        self.seek = BottomSeek::Snap;
        self.reissues = 0;
        if self.viewport_h > 0.5 && max_y - clamped > 0.5 {
            self.record_target(max_y);
            return SeekAction::snap(max_y);
        }
        SeekAction::settle(BOTTOM_SEEK_SETTLE_MS)
    }

    pub(super) fn start_animate_to_bottom(&mut self) -> SeekAction {
        self.dragging = false;
        self.seek = BottomSeek::Animate;
        let max_y = if self.viewport_h > 0.5 {
            (self.content_h - self.viewport_h).max(0.0)
        } else {
            0.0
        };
        self.last_target_max_y = max_y;
        self.reissues = 1;
        SeekAction::animate()
    }

    pub(super) fn cancel(&mut self) -> SeekAction {
        self.seek = BottomSeek::Idle;
        self.dragging = false;
        SeekAction::cancel_timer()
    }

    pub(super) fn on_settle_timeout(&mut self) -> SeekAction {
        if self.dragging {
            return SeekAction::none();
        }
        match self.seek {
            BottomSeek::Idle => SeekAction::none(),
            BottomSeek::Restore { target_y, anchor_exact, hops, .. } => {
                let clamped_target = self.clamp_restore_target(target_y);
                let clamped = self.actual_y.max(0.0);
                if self.viewport_h > 0.5 && self.content_h > 0.5 && (clamped_target - clamped).abs() > 0.5 {
                    let target_changed = (clamped_target - self.last_target_max_y).abs() >= 0.5;
                    if target_changed || self.reissues < BOTTOM_SEEK_MAX_REISSUES {
                        self.seek = BottomSeek::Restore {
                            target_y,
                            anchor_exact,
                            hops,
                            pending_snap: false,
                        };
                        return self.issue_restore_snap(target_y, anchor_exact, false);
                    }
                }
                self.seek = BottomSeek::Idle;
                SeekAction::none()
            }
            BottomSeek::Snap | BottomSeek::Animate => {
                let max_y = if self.viewport_h > 0.5 {
                    (self.content_h - self.viewport_h).max(0.0)
                } else {
                    0.0
                };
                let clamped = self.actual_y.max(0.0);
                if self.viewport_h > 0.5 && max_y - clamped > 0.5 {
                    let target_grew = max_y > self.last_target_max_y + 0.5;
                    if target_grew || self.reissues < BOTTOM_SEEK_MAX_REISSUES {
                        self.seek = BottomSeek::Snap;
                        self.record_target(max_y);
                        return SeekAction::snap(max_y);
                    }
                }
                self.seek = BottomSeek::Idle;
                SeekAction::none()
            }
        }
    }
}

pub(super) fn apply_tail_seek_action(
    action: SeekAction,
    scroll_ref: ElementRef,
    scroll_y: Signal<f32>,
    tail_state: &Rc<RefCell<TailSeekState>>,
    seek_gen: &Rc<Cell<u64>>,
    alive: &Rc<Cell<bool>>,
) {
    if let Some(y) = action.optimistic_y {
        if (scroll_y.get_untracked() - y).abs() >= 0.5 {
            scroll_y.set(y);
        }
    }
    match action.cmd {
        ScrollCmd::None => {}
        ScrollCmd::SnapToEnd => scroll_ref.scroll_to_end(false),
        ScrollCmd::AnimateToEnd => scroll_ref.scroll_to_end(true),
        ScrollCmd::SnapTo(y) => scroll_ref.scroll_to(point(px(0.0), px(y)), false),
    }
    if action.cancel_timer {
        seek_gen.set(seek_gen.get().wrapping_add(1));
    }
    if let Some(ms) = action.arm_settle_ms {
        let token = seek_gen.get().wrapping_add(1);
        seek_gen.set(token);
        let tail_state = tail_state.clone();
        let seek_gen = seek_gen.clone();
        let alive = alive.clone();
        spawn(async move {
            timer(Duration::from_millis(ms)).await;
            if !alive.get() || seek_gen.get() != token {
                return;
            }
            let next = tail_state.borrow_mut().on_settle_timeout();
            apply_tail_seek_action(next, scroll_ref, scroll_y, &tail_state, &seek_gen, &alive);
        });
    }
}

pub(super) const STICKY_TOP: f32 = 8.0;
pub(super) const STICKY_MAX_HEIGHT: f32 = 64.0;
pub(super) const STICKY_PUSH_GAP: f32 = 8.0;
/// Top inset from a user row's outer wrapper (`border_1`) through the bubble's
/// selection frame (`border_1` + `p(2)`) to the visual prompt bubble top.
pub(super) const USER_ROW_TOP_INSET: f32 = 4.0;
/// Total vertical non-bubble chrome inside a user row wrapper: wrapper top/bottom
/// border (2px) + selection frame top/bottom (6px) + gap (2px) + hover footer (22px).
pub(super) const USER_ROW_CHROME_V: f32 = 32.0;

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ActiveStickyPrompt {
    pub(super) key: u64,
    pub(super) top: f32,
}

/// Returns whether a user prompt (at `prompt_y`, bubble height `prompt_h` inside
/// the scroll content) has scrolled past the top sticky zone and should float.
pub(super) fn should_float_prompt(scroll_y: f32, prompt_y: f32, prompt_h: f32) -> bool {
    if prompt_h <= 0.0 || scroll_y <= 0.5 {
        return false;
    }
    let trigger_y = (prompt_y + (prompt_h - STICKY_MAX_HEIGHT).max(0.0) - STICKY_TOP).max(1.0);
    scroll_y >= trigger_y
}

/// Selects the active sticky prompt from all chronological user prompts
/// `(key, prompt_y, prompt_h)` at `scroll_y` and computes its viewport `top`
/// offset (smoothly pushed upward as the next prompt approaches the top zone).
pub(super) fn resolve_sticky_prompt(
    scroll_y: f32,
    prompts: &[(u64, f32, f32)],
    overlay_h: Option<f32>,
) -> Option<ActiveStickyPrompt> {
    if scroll_y <= 0.5 || prompts.is_empty() {
        return None;
    }
    let active_idx = prompts
        .iter()
        .rposition(|&(_, y, h)| should_float_prompt(scroll_y, y, h))?;
    let (key, _y, h) = prompts[active_idx];
    let sticky_h = overlay_h
        .filter(|oh| *oh > 1.0)
        .unwrap_or_else(|| h.min(STICKY_MAX_HEIGHT));
    let top = if let Some(&(_, next_y, _)) = prompts.get(active_idx + 1) {
        let next_viewport_y = next_y - scroll_y;
        STICKY_TOP.min(next_viewport_y - sticky_h - STICKY_PUSH_GAP)
    } else {
        STICKY_TOP
    };
    if top + sticky_h <= 0.0 {
        return None;
    }
    Some(ActiveStickyPrompt { key, top })
}

pub(super) fn sticky_prompt_overlay(
    shell: Shell,
    sticky: Memo<Option<(u64, Signal<String>, Signal<Vec<Attachment>>)>>,
    sticky_top: Memo<f32>,
    sticky_overlay_h: Signal<Option<(u64, f32)>>,
    entries: Signal<Vec<ThreadEntry>>,
    scroll_memory: Rc<RefCell<ScrollMemory>>,
    user_bounds: Signal<HashMap<u64, (f32, f32)>>,
    scroll_ref: ElementRef,
    follow_tail: Rc<Cell<bool>>,
    on_cancel_seek: Rc<dyn Fn()>,
) -> impl IntoElement {
    let size = move || shell.font_size_tracked();
    dynamic(move || {
        let Some((key, body, attachments)) = sticky.get() else {
            return None;
        };
        let has_text = !body.with(String::is_empty);
        let has_attachments = attachments.with(|list| list.iter().any(Attachment::shows_in_strip));
        if !has_text && !has_attachments {
            return None;
        }
        let follow = follow_tail.clone();
        let cancel_seek = on_cancel_seek.clone();
        let mem_jump = scroll_memory.clone();
        let jump_to_prompt = Rc::new(move || {
            follow.set(false);
            cancel_seek();
            let target_y = user_bounds
                .with_untracked(|m| m.get(&key).copied())
                .or_else(|| {
                    entries.with_untracked(|list| {
                        estimate_entry_offset(list, &mem_jump.borrow().measured_heights, key)
                    })
                })
                .map(|(y, _)| y);
            if let Some(y) = target_y {
                let dest = (y - 16.0).max(0.0);
                {
                    let mut m = mem_jump.borrow_mut();
                    m.last_y = dest;
                    m.saved = Some(SavedScroll {
                        y: dest,
                        anchor: Some(ScrollAnchor { key, offset: dest - y }),
                    });
                }
                scroll_ref.scroll_to(point(px(0.0), px(dest)), true);
            }
        });
        let content: AnyElement = if has_text {
            let jump = jump_to_prompt.clone();
            dynamic(move || {
                let t = body.get();
                if t.is_empty() {
                    return None;
                }
                let links = attachments.with(|list| link_tags_from_attachments(list));
                let jump_click = jump.clone();
                let parts = parse_semantic_parts(&t, false);
                let has_blocks = parts.iter().any(|p| matches!(p, ComposerPart::Block { .. }));
                if !has_blocks {
                    return Some(
                        view()
                            .max_w(move || px(user_bubble_max_w(shell)))
                            .rounded(px(RADIUS))
                            .px(px(14.0))
                            .py_2()
                            .bg_linear_to_br()
                            .gradient_from(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.11))))
                            .gradient_to(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.03))))
                            .shadow_lg()
                            .cursor_pointer()
                            .on_press(move || jump_click())
                            .child(paint_tagged_text(&t, size(), Some(size() * 1.65), Some(2), &links, None))
                            .into_element(),
                    );
                }
                let mut col = view()
                    .max_w(move || px(user_bubble_max_w(shell)))
                    .items_end()
                    .gap(px(4.0))
                    .cursor_pointer()
                    .on_press(move || jump_click());
                for part in parts.into_iter().take(2) {
                    match part {
                        ComposerPart::Text(txt) => {
                            let trimmed = txt.trim();
                            if !trimmed.is_empty() {
                                col = col.child(
                                    view()
                                        .max_w(move || px(user_bubble_max_w(shell)))
                                        .rounded(px(RADIUS))
                                        .px(px(14.0))
                                        .py_2()
                                        .bg_linear_to_br()
                                        .gradient_from(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.11))))
                                        .gradient_to(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.03))))
                                        .shadow_lg()
                                        .child(paint_tagged_text(
                                            trimmed,
                                            size(),
                                            Some(size() * 1.65),
                                            Some(1),
                                            &links,
                                            None,
                                        )),
                                );
                            }
                        }
                        ComposerPart::Block { tag, args, content } => {
                            col = col.child(
                                semantic_text_card(tag, args, content, size(), Some(1), &links, None, user_bubble_max_w(shell), None)
                                    .shadow_lg(),
                            );
                        }
                    }
                }
                Some(col.into_element())
            })
            .into_element()
        } else {
            let jump = jump_to_prompt.clone();
            attachment_strip(attachments, None)
                .cursor_pointer()
                .on_press(move || jump())
                .into_element()
        };
        Some(
            view()
                .absolute()
                .inset_0()
                .overflow_hidden()
                .pointer_events(PointerEvents::BoxNone)
                .child(
                    view()
                        .absolute()
                        .top(move || px(sticky_top.get()))
                        .left_0()
                        .right_0()
                        .items_center()
                        .pointer_events(PointerEvents::BoxNone)
                        .child(
                            view()
                                .w_full()
                                .max_w(move || px(layout_max_w(shell)))
                                .px_4()
                                .items_end()
                                .pointer_events(PointerEvents::BoxNone)
                                .on_layout(move |b: &Bounds<Points>| {
                                    let h = b.size.height.0;
                                    if h > 1.0 {
                                        let same = sticky_overlay_h.with_untracked(|cur| {
                                            cur.is_some_and(|(k, prev)| k == key && (prev - h).abs() < 0.5)
                                        });
                                        if !same {
                                            sticky_overlay_h.set(Some((key, h)));
                                        }
                                    }
                                })
                                .child(content),
                        ),
                ),
        )
    })
}

/// Floating circular down-arrow button centered horizontally at the bottom of
/// the chat viewport (just above the chat input) whenever there is remaining
/// space to scroll down.
pub(super) fn scroll_to_bottom_overlay(
    show: Memo<bool>,
    on_press_bottom: Rc<dyn Fn()>,
) -> impl IntoElement {
    when(move || show.get(), move || {
        let on_press_bottom = on_press_bottom.clone();
        view()
            .absolute()
            .bottom(px(8.0))
            .left_0()
            .right_0()
            .items_center()
            .pointer_events(PointerEvents::BoxNone)
            .child(
                view()
                    .w(px(30.0))
                    .h(px(30.0))
                    .rounded_full()
                    .items_center()
                    .justify_center()
                    .bg(move || Hsla::from(rgb(theme::lighten(theme::current().vars.bg, 0.08))).opacity(0.92))
                    .border_1()
                    .border_color(move || Hsla::from(rgb(theme::current().vars.fg)).opacity(0.16))
                    .shadow_lg()
                    .cursor_pointer()
                    .hover(|s| s.bg(rgba(0xffffff24)))
                    .on_press(move || on_press_bottom())
                    .child(
                        svg(ImageSrc::svg_markup(SCROLL_DOWN_ARROW_SVG))
                            .w(px(15.0))
                            .h(px(15.0))
                            .text_color(rgb(FG)),
                    ),
            )
    })
}


