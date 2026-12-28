//! The drawer and the stage share the playback timeline and highlight settings.
use super::*;
use rust_glass::{
    text::TextLayout,
    widgets::scroll::{scroll_offset, scroll_to, set_scroll_offset},
};
use rustify_core::readings::{self, LineReading};
use std::rc::Rc;
use sung::{look_of, looks, rest, rows, Row};

/// Kana above the words, in em of the line.
const RUBY: f32 = 0.42;
/// Lines are this much further apart where kana stand between them.
const RUBY_LEADING: f32 = 1.5;

/// The player tells its position 40 times a second, which light that moves over a letter shows.
/// This goes on evenly in between.
fn clock(ui: &mut Ui, pos: u64, playing: bool) -> u64 {
    let (id, time) = (ui.make_id("clock"), ui.ctx.time);
    let ms = match ui.ctx.try_get::<(f64, f64)>(id) {
        Some((ms, at)) if playing => steady(ms, (time - at) * 1000., pos as f64),
        _ => pos as f64,
    };
    ui.ctx.set(id, (ms, time));
    ms as u64
}
fn steady(shown: f64, passed: f64, told: f64) -> f64 {
    let off = told - shown - passed;
    if off.abs() > 250. { told } else { (shown + passed + off * 0.12).max(shown) }
}

/// A line with what stands above and below it.
struct Stack {
    main: Rc<TextLayout>,
    /// Where what stands below begins.
    base: f32,
    /// First and last byte, where it goes, and the kana.
    ruby: Vec<(usize, usize, Vec2, Rc<TextLayout>)>,
    latin: Option<Rc<TextLayout>>,
    height: f32,
}
impl Stack {
    fn new(ui: &mut Ui, words: &str, reading: Option<&LineReading>, show: [bool; 2], style: &TextStyle) -> Self {
        let size = style.size;
        let kana = reading.map_or(&[][..], |r| if show[0] { &r.ruby } else { &[] });
        let main = ui.layout_text(words, &if kana.is_empty() { *style } else { style.leading(RUBY_LEADING) });
        let small = TextStyle::new(size * RUBY).weight(Weight::Bold);
        let mut ruby = Vec::with_capacity(kana.len());
        for r in kana {
            let Some((a, b)) = main.span(r.start, r.end) else { continue };
            let l = ui.layout_text(&r.text, &small);
            let (_, top, height) = main.caret(r.start);
            ruby.push((r.start, r.end, vec2((a + b - l.size.x) * 0.5, top + height * 0.5 - size * 0.46 - l.size.y), l))
        }
        let below = TextStyle { size: (size * 0.52).max(12.), weight: Weight::Semibold, ..*style };
        let latin = reading.filter(|r| show[1] && !r.roman.is_empty()).map(|r| ui.layout_text(&r.roman, &below));
        // The last line has no kana below it that need room.
        let base = main.size.y.max(size) - if ruby.is_empty() { 0. } else { size * 0.24 };
        let height = base + latin.as_ref().map_or(0., |l| l.size.y);
        Self { main, base, ruby, latin, height }
    }
}

/// How much more each row below the active line lags on auto-scroll, in ms (from Mochy-Music).
const STAGGER_LAG_PER_ROW_MS: f32 = 55.;
const STAGGER_MAX_ROWS: usize = 9;

/// Follow-through for auto-scroll: rows below the active line trail behind and
/// chase their resting place on a critically damped spring, solved exactly so
/// any frame time stays stable.
#[derive(Clone, Debug, Default)]
struct LyricsStagger {
    lags: Vec<f32>,
    velocities: Vec<f32>,
    anchor: usize,
    last_scroll_y: Option<f32>,
    last_time: f64,
}
impl LyricsStagger {
    fn resize(&mut self, rows: usize) {
        if self.lags.len() != rows {
            self.lags.resize(rows, 0.);
            self.velocities.resize(rows, 0.);
        }
    }
    fn reset(&mut self) {
        self.lags.fill(0.);
        self.velocities.fill(0.);
    }
    fn lag_of(&self, row: usize) -> f32 {
        self.lags.get(row).copied().unwrap_or(0.)
    }
    fn hold_back_below(&mut self, anchor: usize, dy: f32) {
        self.anchor = anchor;
        for row in (anchor + 1)..self.lags.len() {
            self.lags[row] += dy;
        }
    }
    fn step(&mut self, dt: f32) -> bool {
        let dt = dt.clamp(0., 0.064);
        let mut moving = false;
        for row in 0..self.lags.len() {
            let lag = self.lags[row];
            let v = self.velocities[row];
            if lag == 0. && v == 0. {
                continue;
            }
            let k = row.saturating_sub(self.anchor).clamp(1, STAGGER_MAX_ROWS) as f32;
            let omega = 1000. / (STAGGER_LAG_PER_ROW_MS * k);
            let e = (-omega * dt).exp();
            let tmp = (v + omega * lag) * dt;
            let next_lag = (lag + tmp) * e;
            let next_v = (v - omega * tmp) * e;
            if next_lag.abs() < 0.3 && next_v.abs() < 4. {
                self.lags[row] = 0.;
                self.velocities[row] = 0.;
            } else {
                self.lags[row] = next_lag;
                self.velocities[row] = next_v;
                moving = true;
            }
        }
        moving
    }
}

/// Returns true when a secondary vocal line reads like a backing vocal / sub-lyric
/// rather than a separate duet singer (explicit flag or wrapped in parentheses/brackets).
fn is_sub_lyric(line: &lyrics::LyricLine) -> bool {
    if line.is_background {
        return true;
    }
    let t = line.words.trim();
    (t.starts_with('(') && t.ends_with(')')) || (t.starts_with('[') && t.ends_with(']'))
}

/// True when a line belongs to the second singer in a duet and should sit on the opposite side.
fn is_duet_voice(line: &lyrics::LyricLine, in_also: bool) -> bool {
    if is_sub_lyric(line) {
        return false;
    }
    matches!(line.agent.as_deref(), Some("v2")) || in_also
}

/// Soft radial blur simulation for off-focus lyrics lines (Mochy-Music BlurStageRadii).
/// `stage`: 0 = sharp, 1 = soft, 2 = deeper blur.
fn draw_soft_text(
    ui: &mut Ui,
    at: Vec2,
    layout: &Rc<TextLayout>,
    color: Color,
    scale: f32,
    origin: Vec2,
    stage: u8,
) {
    if stage == 0 {
        ui.painter().text_scaled(at, layout, color, scale, origin);
        return;
    }
    let (radius, offsets, halo_alpha, core_alpha): (f32, &[(f32, f32)], f32, f32) = if stage == 1 {
        (1.6, &[(1., 0.), (-1., 0.), (0., 1.), (0., -1.)], 0.16, 0.50)
    } else {
        (
            2.8,
            &[
                (1., 0.),
                (-1., 0.),
                (0., 1.),
                (0., -1.),
                (0.7, 0.7),
                (-0.7, -0.7),
            ],
            0.12,
            0.28,
        )
    };
    let halo = color.fade(halo_alpha);
    for &(dx, dy) in offsets {
        ui.painter()
            .text_scaled(at + vec2(dx * radius, dy * radius), layout, halo, scale, origin);
    }
    ui.painter()
        .text_scaled(at, layout, color.fade(core_alpha), scale, origin);
}

/// Subtle glow bloom behind the actively sung lyric line (Mochy-Music MochyLyrics glow).
fn draw_active_glow(
    ui: &mut Ui,
    at: Vec2,
    layout: &Rc<TextLayout>,
    color: Color,
    scale: f32,
    origin: Vec2,
    strength: f32,
) {
    if strength <= 0.02 {
        return;
    }
    let glow = color.fade(0.09 * strength);
    for &(dx, dy) in &[(1.8, 0.), (-1.8, 0.), (0., 1.8), (0., -1.8)] {
        ui.painter()
            .text_scaled(at + vec2(dx, dy), layout, glow, scale, origin);
    }
}

/// Three dots that light up one after the other until the singing goes on.
fn dots(ui: &mut Ui, at: Vec2, size: f32, part: f32, shown: f32, dim: Color, still: bool) {
    let r = size * 0.14;
    for k in 0..3 {
        let x = (part * 3. - k as f32).clamp(0., 1.);
        let hop = if still { 0. } else { (x * std::f32::consts::PI).sin() };
        let c = at + vec2((k as f32 - 1.) * size * 0.46, -hop * size * 0.14);
        let r = r * (1. + hop * 0.22) * shown;
        ui.painter().fill(Rect::from_center_size(c, Vec2::splat(r * 2.)), r, dim.lerp(WHITE, x * x * (3. - 2. * x)).fade(shown))
    }
}

/// A quiet switch below the lyrics.
fn chip(ui: &mut Ui, key: &str, a: Rect, label: &str, on: bool) -> bool {
    let (r, h) = hit(ui, key, a, label);
    let t = ui.ctx.animate_bool(r.id.with("on"), on, Tuning::SNAP).clamp(0., 1.);
    ui.painter().fill(a, a.height() * 0.5, Color::white(0.08 + 0.07 * h + 0.17 * t));
    center(ui, a, label, 12., Weight::Semibold, Color::white(0.62 + 0.38 * h.max(t)));
    r.clicked()
}

impl Desk {
    /// How the lines of a song are read, once that is worked out.
    fn readings(&mut self, uri: &str, l: &lyrics::Lyrics) -> Option<Arc<Vec<LineReading>>> {
        let (furigana, latin) = readings::wanted(l.lines.iter().map(|l| l.words.as_str()));
        if !(furigana && !self.extra.no_furigana || latin && self.extra.lyric_latin) {
            return None;
        }
        if let Some(found) = self.v.readings.get(uri) {
            return found.clone();
        }
        if self.v.readings.len() >= 60 {
            self.v.readings.clear()
        }
        self.v.readings.insert(uri.to_owned(), None);
        self.jobs.readings(uri.to_owned(), l.lines.iter().map(|l| l.words.clone()).collect());
        None
    }
    /// Who wrote the lyrics down, and how they can be read.
    fn verse_foot(&mut self, ui: &mut Ui, a: Rect, l: &lyrics::Lyrics, flat: bool) {
        let provider = l.provider_display_name.as_deref().or(l.provider.as_deref()).unwrap_or(tr("Lyrics"));
        let (furigana, latin) = readings::wanted(l.lines.iter().map(|l| l.words.as_str()));
        let chips = [(furigana, tr("Furigana"), &mut self.extra.no_furigana, false), (latin, tr("Romanization"), &mut self.extra.lyric_latin, true)];
        let chips: Vec<_> = chips.into_iter().filter(|c| c.0).map(|c| (c.1, ui.ctx.measure(c.1, 12., Weight::Semibold).x + 20., c.2, c.3)).collect();
        let taken = chips.iter().map(|c| c.1 + 6.).sum::<f32>();
        let (size, label_color, value_color) = if flat {
            (13., Color::white(0.55), Color::white(0.38))
        } else {
            (12., Color::white(0.55), MUTED)
        };
        let prefix = if flat { tr("Source") } else { "" };
        let prefix_w = if prefix.is_empty() { 0. } else { ui.ctx.measure(prefix, size, Weight::Medium).x + 8. };
        let provider_w = (ui.ctx.measure(provider, size, Weight::Medium).x + 2.).min((a.width() - taken - prefix_w - 12.).max(0.));
        let total_w = prefix_w + provider_w;
        let mut x = if flat { 6. } else { (a.width() - total_w - taken) * 0.5 };
        if !prefix.is_empty() {
            text(ui, sub(a, x, 0., prefix_w, a.height()), prefix, size, Weight::Medium, label_color);
            x += prefix_w;
        }
        text(ui, sub(a, x, 0., provider_w, a.height()), provider, size, Weight::Medium, value_color);
        x = if flat { a.width() - taken } else { x + provider_w };
        let mut pressed = false;
        for (label, w, flag, on) in chips {
            if chip(ui, label, sub(a, x + 6., a.height() * 0.5 - 12., w, 24.), label, *flag == on) {
                *flag ^= true;
                pressed = true
            }
            x += w + 6.
        }
        if pressed {
            self.save()
        }
    }
    pub fn verse(&mut self, ui: &mut Ui, a: Rect, song: &Track, pos: u64, big: bool) {
        let key = Route::Lyrics(song.uri.clone());
        if song.uri.starts_with("spotify:track:") {
            self.ensure(&key)
        }
        let page = self.pages.get(&key).cloned();
        let Some(Page::Lyrics(l)) = page.as_deref() else {
            if self.loading.contains_key(&key) {
                spinner(ui, a.center(), 1.);
                return;
            }
            center(ui, a, tr("Lyrics unavailable"), 21., Weight::Bold, WHITE);
            if song.uri.starts_with("spotify:track:")
                && pill(
                    ui,
                    "retry",
                    Rect::from_center_size(a.center() + vec2(0., 54.), vec2(112., 36.)),
                    tr("Retry"),
                    Some(Icon::Repeat),
                    false,
                )
            {
                self.reload(key)
            }
            return;
        };
        let found = self.readings(&song.uri, l);
        let show = [!self.extra.no_furigana, self.extra.lyric_latin];
        let synced = l.sync_type != "UNSYNCED";
        let playing = self.audio.is_playing();
        let width = a.width().min(1380.);
        // Mochy-style lyrics-only view: left-aligned with top-anchor scroll and cover-tinted hierarchy.
        let mochy = big;
        let flat = big && css::spotify();
        // Black text needs a cover that is bright enough, and the big player is dark at the bottom.
        let dark = self.v.expanded || self.cover_color(Some((&song.art, song.color))).luma() < 0.36;
        let size = if mochy {
            (width * 0.036).clamp(24., 46.)
        } else {
            20.
        } * [0.85, 1., 1.16][self.extra.lyric_size.min(2)];
        let centered = false;
        let wrap = width * if mochy { 0.88 } else { 0.90 };
        let style = TextStyle::new(size).weight(Weight::Bold).wrap(wrap).align(if centered {
            TextAlign::Center
        } else if l.is_rtl {
            TextAlign::Right
        } else {
            TextAlign::Left
        });
        let small_style = TextStyle { size: size * 0.70, weight: Weight::Semibold, ..style };
        let opp_align = if l.is_rtl { TextAlign::Left } else { TextAlign::Right };
        let duet_style = TextStyle { size: size * 0.90, weight: Weight::Bold, align: opp_align, ..style };
        let b = rect(a.center().x - width * 0.5, a.top(), width, a.height() - 34.);
        let done = ui.in_rect(("verse", &song.uri, big), b, |ui| {
            let now = clock(ui, pos, playing).saturating_add_signed(self.extra.offset as i64);
            let source = (Arc::as_ptr(page.as_ref().unwrap()) as usize, found.as_ref().map_or(0, |r| Arc::as_ptr(r) as usize));
            let id = ui.make_id(("metric", wrap.to_bits(), size.to_bits(), source, show, song.duration_ms));
            let pad = size * 0.78;
            let voice_gap = size * 0.24;
            let reading = |i: usize| found.as_ref().and_then(|r| r.get(i));
            // The rows and how high they are while they are shown.
            let laid: Rc<Vec<(Row, f32)>> = ui.ctx.try_get(id).unwrap_or_else(|| {
                let height = |r: &Row| match r.line {
                    Some(i) => {
                        let mut h = Stack::new(ui, &l.lines[i].words, reading(i), show, &style).height;
                        for (j, _) in &r.also {
                            let vstyle = if is_duet_voice(&l.lines[*j], true) { &duet_style } else { &small_style };
                            h += voice_gap + Stack::new(ui, &l.lines[*j].words, reading(*j), show, vstyle).height;
                        }
                        h
                    }
                    None => size * 1.28,
                };
                let heights: Vec<f32> = rows(l, song.duration_ms).iter().map(height).collect();
                let v = Rc::new(rows(l, song.duration_ms).into_iter().zip(heights).map(|(r, h)| (r, h + pad)).collect::<Vec<_>>());
                ui.ctx.set(id, v.clone());
                v
            });
            if laid.is_empty() {
                return false;
            }
            let active = if synced { laid.partition_point(|r| r.0.from <= now).checked_sub(1) } else { None };
            // Dots take no room before and after their time.
            let height = |n: usize| if laid[n].0.line.is_some() || active == Some(n) { laid[n].1 } else { 0. };
            let (lead, tail) = if synced {
                if mochy {
                    // Mochy LyricsScreen: active line rests near the top, leaving the previous line just above.
                    ((b.height() * 0.055).max(72.), b.height() * 0.55)
                } else {
                    ((b.height() - size - pad).max(0.) * 0.5, (b.height() - laid.last().unwrap().1).max(0.) * 0.5)
                }
            } else {
                (0., 0.)
            };
            let manual = ui.make_id("manual");
            if ui.ctx.input.scroll.y != 0. && ui.ctx.input.pointer.is_some_and(|p| b.contains(p)) {
                ui.ctx.set(manual, ui.ctx.time + 3.5)
            }
            let resume = ui.ctx.try_get::<f64>(manual).unwrap_or(0.);
            let n = active.unwrap_or(0);
            let last = ui.ctx.try_get::<usize>(id.with("last"));
            let follow = synced && ui.ctx.time >= resume && (last != Some(n) || resume > 0.);
            let stagger_id = id.with("stagger");
            let mut stagger = ui.ctx.try_get::<LyricsStagger>(stagger_id).unwrap_or_default();
            stagger.resize(laid.len());
            let cur_scroll_y = scroll_offset(ui, "lines").y;
            let dt = if stagger.last_time > 0. { (ui.ctx.time - stagger.last_time) as f32 } else { 0.016 };
            stagger.last_time = ui.ctx.time;
            let stagger_on = synced && !self.extra.reduce && last.is_some();
            let mut stagger_moving = false;
            if !stagger_on || ui.ctx.time < resume {
                stagger.reset();
            } else {
                if let Some(prev_y) = stagger.last_scroll_y {
                    let dy = cur_scroll_y - prev_y;
                    if dy.abs() > 0.1 {
                        stagger.hold_back_below(n, dy);
                    }
                }
                stagger_moving = stagger.step(dt);
            }
            stagger.last_scroll_y = Some(cur_scroll_y);
            let mode = if self.extra.reduce { LyricMode::Line } else { self.extra.lyric_mode };
            let tint = song.color.map(Color::hex).unwrap_or(accent_color()).lerp(WHITE, 0.80);
            let mut next = laid.get(active.map_or(0, |n| n + 1)).map(|r| r.0.from.saturating_sub(now).max(1));
            let mut wake = |ms: u64| next = Some(next.map_or(ms, |n| n.min(ms)));
            if stagger_moving {
                wake(if self.extra.eco { 33 } else { 8 });
            }
            let (top_fade, bottom_fade) = if mochy {
                ((b.height() * 0.10).min(size * 2.0), b.height() * 0.38)
            } else {
                let f = (b.height() * 0.22).min(size * 2.7);
                (f, f)
            };
            ScrollArea::new().id("lines").height(b.height()).fade(top_fade, bottom_fade).show(ui, |ui| {
                ui.spacing = 0.;
                ui.space(lead);
                for (n, (line, full)) in laid.iter().enumerate() {
                    let on = active == Some(n);
                    let lit = ui.ctx.animate_bool(id.with(("focus", n)), on, Tuning::new(0.42, 0.86)).clamp(0., 1.);
                    let lag = stagger.lag_of(n);
                    let r = row(ui, if line.line.is_some() { *full } else { full * lit });
                    let r = rect(r.left(), r.top() + lag, r.width(), r.height());
                    if !ui.clip.intersects(&r) {
                        continue;
                    }
                    let distance = ((r.center().y - b.center().y) / b.height()).abs();
                    let shade = |sung: bool, h: f32| {
                        if !synced {
                            WHITE
                        } else if mochy {
                            let base = if sung {
                                if dark { Color::white(0.38) } else { Color::black(0.45) }
                            } else {
                                if dark { Color::white(0.42) } else { Color::black(0.50) }
                            };
                            base.lerp(WHITE, h * 0.65)
                        } else {
                            tint.fade((0.43 - distance * 0.78).clamp(0.16, 0.43)).lerp(WHITE, h * 0.24)
                        }
                    };
                    // Lines grow from here.
                    let origin = vec2(
                        if centered {
                            b.center().x
                        } else if l.is_rtl {
                            b.right() - 8.
                        } else {
                            b.left() + 6.
                        },
                        r.center().y,
                    );
                    let Some(i) = line.line else {
                        if lit > 0.02 {
                            let side = if centered { 0. } else if l.is_rtl { -0.6 } else { 0.6 };
                            let part = now.saturating_sub(line.from) as f32 / (line.until - line.from).max(1) as f32;
                            dots(ui, origin + vec2(side * size, 0.), size, part, lit, shade(false, 0.), self.extra.reduce);
                            if on {
                                wake(if self.extra.reduce { 100 } else { 0 })
                            }
                        }
                        continue;
                    };
                    let voices = std::iter::once((i, &line.words, false))
                        .chain(line.also.iter().map(|(j, words)| (*j, words, true)));
                    let mut voice_y = r.top() + pad * 0.5;
                    let hold_sharp = ui.ctx.time < resume;
                    for (j, vwords, in_also) in voices {
                        let vline = &l.lines[j];
                        let is_duet = is_duet_voice(vline, in_also);
                        let is_sub = !is_duet && is_sub_lyric(vline);
                        let vstyle = if is_duet {
                            &duet_style
                        } else if is_sub {
                            &small_style
                        } else {
                            &style
                        };
                        let text = &vline.words;
                        let stack = Stack::new(ui, text, reading(j), show, vstyle);
                        let Stack { main, base, ruby, latin, height } = stack;
                        let vr = rect(r.left(), voice_y, r.width(), height);
                        voice_y += height + voice_gap;
                        let (response, h) = hit(ui, j, vr, text);
                        if response.clicked() && synced {
                            self.seek_active(vline.start_ms.saturating_add_signed(-(self.extra.offset as i64)));
                            ui.ctx.set(manual, 0.01f64)
                        }
                        let row_dist = active.map_or(0, |x| n.abs_diff(x));
                        let blur_stage = if !synced || !mochy || self.extra.reduce || hold_sharp || on {
                            0
                        } else if row_dist <= 1 {
                            0
                        } else if row_dist <= 3 {
                            1
                        } else {
                            2
                        };
                        let distance = ((vr.center().y - b.center().y) / b.height()).abs();
                        let shade = |sung: bool, h: f32| {
                            if !synced {
                                WHITE
                            } else if mochy {
                                let base = if sung {
                                    if dark { Color::white(0.38) } else { Color::black(0.45) }
                                } else {
                                    let dist = active.map_or(n, |x| n.saturating_sub(x));
                                    let a = match dist {
                                        0 => 1.0,
                                        1 => 0.56,
                                        2 => 0.42,
                                        3 => 0.30,
                                        _ => 0.20,
                                    };
                                    if dark { Color::white(a) } else { Color::black(a) }
                                };
                                base.lerp(WHITE, h * 0.65)
                            } else {
                                tint.fade((0.43 - distance * 0.78).clamp(0.16, 0.43)).lerp(WHITE, h * 0.24)
                            }
                        };
                        // Duet second singer sits on the opposite side; lead & sub-lyrics sit on the primary side.
                        let voice_rtl = if is_duet { !l.is_rtl } else { l.is_rtl };
                        let origin_x = if centered && !is_duet {
                            b.center().x
                        } else if voice_rtl {
                            b.right() - 8.
                        } else {
                            b.left() + 6.
                        };
                        let origin = vec2(origin_x, vr.center().y);
                        let left = |x: &TextLayout| origin.x - x.size.x * if centered && !is_duet { 0.5 } else if voice_rtl { 1. } else { 0. };
                        let at = vec2(left(&main), vr.center().y - height * 0.5);
                        let scale = 1. + if self.extra.reduce { 0. } else { lit * if mochy { 0.055 } else { 0.065 } };
                        let sub_dim = if is_sub { 0.78 } else { 1.0 };
                        let dim = shade(active.is_some_and(|x| n < x), h).fade(sub_dim);
                        let bright = dim.lerp(WHITE.fade(sub_dim), if on { 1. } else { lit.max(if flat { 0. } else { h * 0.5 }) });
                        // Active line soft glow bloom (Mochy-Music).
                        if on && !self.extra.reduce && mochy {
                            draw_active_glow(ui, at, &main, WHITE, scale, origin, lit * sub_dim);
                        }
                        // The last letters settle while the next line begins.
                        if synced && mode != LyricMode::Line && (on || lit > 0.01) {
                            let mut looks = looks(vwords, text, &main, now, voice_rtl, mode == LyricMode::Word);
                            if !on {
                                for l in &mut looks {
                                    (l.1.lift, l.1.grow) = (l.1.lift * lit, l.1.grow * lit)
                                }
                            }
                            ui.painter().text_sung(at, &main, [dim, bright], scale, origin, |byte| look_of(&looks, byte));
                            for (start, end, to, kana) in &ruby {
                                // Kana go with the kanji they stand over.
                                let word = &text[*start..*end];
                                let count = word.chars().count();
                                let below = |byte: usize| {
                                    let x = kana.span(byte, byte + 1).map_or(0., |s| (s.0 + s.1) * 0.5 / kana.size.x.max(1.));
                                    let n = ((x * count as f32) as usize).min(count - 1);
                                    start + word.char_indices().nth(n).map_or(0, |c| c.0)
                                };
                                ui.painter().text_sung(at + *to, kana, [dim, bright], scale, origin, |byte| look_of(&looks, below(byte)).beside(to.x, RUBY))
                            }
                            if let Some(ms) = rest(vwords, now).filter(|_| on) {
                                wake(ms)
                            }
                        } else {
                            draw_soft_text(ui, at, &main, bright, scale, origin, blur_stage);
                            for (_, _, to, kana) in &ruby {
                                draw_soft_text(ui, at + *to, kana, bright, scale, origin, blur_stage)
                            }
                        }
                        if let Some(l) = &latin {
                            draw_soft_text(ui, vec2(left(l), at.y + base), l, dim.lerp(WHITE, lit).fade(0.72 * sub_dim), scale, origin, blur_stage)
                        }
                    }
                }
                ui.space(tail);
            });
            if let Some(ms) = next.filter(|_| synced && playing) {
                ui.ctx.request_repaint_after(Duration::from_millis(ms.max(if self.extra.eco { 33 } else { 8 })))
            }
            if follow {
                let y = if mochy {
                    // Anchor active line right below top padding (Mochy LyricsScreen behavior).
                    (0..n).map(height).sum::<f32>().max(0.)
                } else {
                    (lead + (0..n).map(height).sum::<f32>() + (height(n) - b.height()) * 0.5).max(0.)
                };
                if last.is_none() {
                    set_scroll_offset(ui, "lines", vec2(0., y));
                    stagger.last_scroll_y = None;
                    ui.ctx.request_repaint()
                } else {
                    scroll_to(ui, "lines", vec2(0., y))
                }
                ui.ctx.set(id.with("last"), n);
                ui.ctx.set(manual, 0f64)
            }
            ui.ctx.set(stagger_id, stagger);
            true
        });
        if !done {
            center(ui, a, tr("Instrumental"), 22., Weight::Bold, MUTED);
            return;
        }
        self.verse_foot(ui, rect(b.left(), b.bottom() + 6., width, 26.), l, mochy || flat)
    }
}

#[test]
fn duet_and_sub_lyrics_are_told_apart() {
    let lead = lyrics::LyricLine { words: "I will follow the river".into(), ..Default::default() };
    let v2 = lyrics::LyricLine { words: "Follow the river home".into(), agent: Some("v2".into()), ..Default::default() };
    let bg = lyrics::LyricLine { words: "(Ooh, follow home)".into(), ..Default::default() };
    let bg_flag = lyrics::LyricLine { words: "echo".into(), is_background: true, ..Default::default() };
    assert!(!is_duet_voice(&lead, false));
    assert!(is_duet_voice(&v2, false));
    assert!(is_duet_voice(&lead, true));
    assert!(is_sub_lyric(&bg) && !is_duet_voice(&bg, true));
    assert!(is_sub_lyric(&bg_flag) && !is_duet_voice(&bg_flag, true));
}

#[test]
fn stagger_trails_rows_below_and_converges() {
    let mut s = LyricsStagger::default();
    s.resize(6);
    s.hold_back_below(1, 100.);
    assert_eq!(s.lag_of(0), 0.);
    assert_eq!(s.lag_of(1), 0.);
    assert_eq!(s.lag_of(2), 100.);
    assert_eq!(s.lag_of(5), 100.);
    assert!(s.step(0.05));
    // Further rows lag more than closer rows on the same step.
    assert!(s.lag_of(5) > s.lag_of(2) && s.lag_of(2) > 0.);
    for _ in 0..120 {
        s.step(0.016);
    }
    assert!(s.lags.iter().all(|&l| l == 0.), "{:?}", s.lags);
}

#[test]
fn the_clock_runs_evenly_and_jumps_with_a_seek() {
    // Told every 25 ms, shown every 7.
    let (mut shown, mut steps) = (1000f64, Vec::new());
    for n in 1..200 {
        let told = 1000. + ((n * 7) / 25 * 25) as f64;
        let next = steady(shown, 7., told);
        steps.push(next - shown);
        shown = next
    }
    assert!((shown - 2393.).abs() < 25., "{shown}");
    assert!(steps[20..].iter().all(|s| (4. ..10.).contains(s)), "{steps:?}");
    assert_eq!(steady(5000., 7., 90_000.), 90_000.);
    assert_eq!(steady(5000., 7., 4900.), 5000., "never backwards for a little");
}

#[test]
#[ignore = "requires a graphics adapter"]
fn render_lyric_progress() {
    struct Demo;
    impl App for Demo {
        fn update(&mut self, ctx: &mut Context, _: &FrameInfo) {
            let a = ctx.screen;
            ctx.background().fill(a, 0., Color::hex(0x191927));
            region(ctx, "steps", a, |ui| {
                let line = lyrics::LyricLine { words: "Rustify".into(), ..Default::default() };
                let words = sung::words(&line, 1000);
                let layout = ui.layout_text(&line.words, &TextStyle::new(44.).weight(Weight::Bold));
                for (i, ms) in [0, 250, 500, 2000].into_iter().enumerate() {
                    let p = vec2(236., 92. + 65. * i as f32);
                    let looks = looks(&words, &line.words, &layout, ms, false, false);
                    ui.painter().text_sung(p - layout.size * 0.5, &layout, [WHITE.fade(0.39), WHITE], 1., p, |byte| look_of(&looks, byte));
                }
            });
        }
    }
    let mut host = rust_glass::headless::Headless::new(472, 340, 1.).unwrap();
    host.settle(&mut Demo, 0.5);
    let frame = host.pixels();
    if let Some(path) = std::env::var_os("RUSTIFY_TEST_PREVIEW") {
        image::save_buffer(path, &frame, 472, 340, image::ColorType::Rgba8).unwrap();
    }
    let light = |y: usize| {
        frame[472 * 4 * y..472 * 4 * (y + 60)]
            .chunks_exact(4)
            .map(|p| p[0] as u64)
            .sum::<u64>()
    };
    assert!(light(62) < light(127) && light(127) < light(192) && light(192) < light(257));
}
