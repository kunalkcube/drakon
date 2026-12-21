//! The context bar in the footer, and the slam it plays when the model shrinks its own context.
//!
//! At rest the bar sits in the footer, filled with the accent. When the model edits its context the bar moves up to
//! a stage between the activity line and the input, sliding to the left edge with its length unchanged (TRAVEL
//! frames). There "The model is editing its own context" shimmers behind a breathing diamond for a while (WAIT), the
//! slam plays, the result line holds (HOLD) and the bar slides back down; the result line then stays in the
//! scrollback exactly as it was on the stage.
//!
//! The slam follows a 30 fps keyframe plan: the edge pulls back a little (frames 16-30), slams back to the new level
//! with a light trail (30-44), and on impact (44) the number turns white, sparks fly above and below and the stage
//! shakes by a column, before a damped wobble settles it. Glow and scaling, which a terminal cannot draw, become
//! brighter cells and round font-dot sparks; backgrounds stay untouched so the effect works on any terminal colours.

use std::f64::consts::PI;
use std::time::Instant;

use ratatui::style::{Modifier, Style};

use crate::style::{Palette, Rgb};

pub const FPS: f64 = 30.0;
pub const ARM: f64 = 16.0;
pub const GO: f64 = 30.0;
pub const HIT: f64 = 44.0;
pub const END: f64 = 90.0;
/// Frames to move between the footer and the stage, each way.
pub const TRAVEL: f64 = 10.0;
/// Frames on the stage before the slam starts, and after it ends.
pub const WAIT: f64 = 60.0;
pub const HOLD: f64 = 45.0;
pub const TOTAL: f64 = 2.0 * TRAVEL + WAIT + END + HOLD;

/// Seconds: one pulse of the working dot; the shortest light sweep.
pub const BREATH: f64 = 2.6;
pub const SWEEP: f64 = 3.0;
/// Seconds: one breath of the diamond while the edit is under way.
pub const PULSE: f64 = 1.2;
/// Redraws a second while a slam plays.
pub const REFRESH: f64 = 60.0;
/// Sparks, the label, the bar, sparks.
pub const STAGE_ROWS: usize = 4;
pub const WHITE: Rgb = Rgb(255, 255, 255);

/// A plain RGB blend, clamped to 0..1 (the fallback where OKLCH leaves the sRGB gamut).
pub fn blend(a: Rgb, b: Rgb, t: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let mut out = [0u8; 3];
    for (i, slot) in out.iter_mut().enumerate() {
        let (u, v) = (a.channels()[i] as f64, b.channels()[i] as f64);
        *slot = (u + (v - u) * t).round_ties_even() as u8;
    }
    Rgb(out[0], out[1], out[2])
}

fn srgb_to_linear(v: f64) -> f64 {
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

fn linear_to_srgb(v: f64) -> f64 {
    if v <= 0.0031308 {
        12.92 * v
    } else {
        1.055 * v.max(0.0).powf(1.0 / 2.4) - 0.055
    }
}

/// A colour in OKLCH: lightness, chroma, hue in radians.
pub fn oklch(c: Rgb) -> (f64, f64, f64) {
    let [r, g, b] = c.channels().map(|v| srgb_to_linear(v as f64 / 255.0));
    let l = (0.4122214708 * r + 0.5363325363 * g + 0.0514459929 * b).cbrt();
    let m = (0.2119034982 * r + 0.6806995451 * g + 0.1073969566 * b).cbrt();
    let s = (0.0883024619 * r + 0.2817188376 * g + 0.6299787005 * b).cbrt();
    let big_l = 0.2104542553 * l + 0.7936177850 * m - 0.0040720468 * s;
    let a = 1.9779984951 * l - 2.4285922050 * m + 0.4505937099 * s;
    let bb = 0.0259040371 * l + 0.7827717662 * m - 0.8086757660 * s;
    (big_l, (a * a + bb * bb).sqrt(), bb.atan2(a))
}

/// OKLCH back to sRGB, or `None` where the terminal cannot show it.
pub fn hex(l: f64, c: f64, h: f64) -> Option<Rgb> {
    let (a, b) = (c * h.cos(), c * h.sin());
    let l_ = (l + 0.3963377774 * a + 0.2158037573 * b).powi(3);
    let m_ = (l - 0.1055613458 * a - 0.0638541728 * b).powi(3);
    let s_ = (l - 0.0894841775 * a - 1.2914855480 * b).powi(3);
    let rgb = [
        4.0767416621 * l_ - 3.3077115913 * m_ + 0.2309699292 * s_,
        -1.2684380046 * l_ + 2.6097574011 * m_ - 0.3413193965 * s_,
        -0.0041960863 * l_ - 0.7034186147 * m_ + 1.7076147010 * s_,
    ];
    if rgb.iter().any(|v| *v < -1e-4 || *v > 1.0 + 1e-4) {
        return None;
    }
    let mut out = [0u8; 3];
    for (slot, v) in out.iter_mut().zip(rgb) {
        let v = v.clamp(0.0, 1.0);
        *slot = (255.0 * linear_to_srgb(v)).round_ties_even().clamp(0.0, 255.0) as u8;
    }
    Some(Rgb(out[0], out[1], out[2]))
}

/// From `grey` (its lightness only) to `colour` along that colour's own hue, so every step in between is the same
/// colour, only greyer, never drifting toward yellow or blue the way a plain RGB blend does. `lift` moves the far
/// end's lightness; chroma is trimmed where the terminal's sRGB cannot show it.
pub fn tint(grey: Rgb, colour: Rgb, t: f64, lift: f64) -> Rgb {
    let t = t.clamp(0.0, 1.0);
    let l0 = oklch(grey).0;
    let (l1, c1, h) = oklch(colour);
    let big_l = l0 + (l1 + lift - l0) * t;
    let mut c = c1 * t;
    while c > 0.0 && hex(big_l, c, h).is_none() {
        c -= 0.005;
    }
    hex(big_l, c.max(0.0), h).unwrap_or_else(|| blend(grey, colour, t))
}

/// Colours for `n` letters with a band of light sweeping slowly along them: grey letters lit toward white on a dark
/// terminal, toward the text colour on a light one. No hue at all, so nothing in between can look muddy.
pub fn shimmer(n: usize, secs: f64, p: &Palette, dark: bool) -> Vec<Rgb> {
    let peak = if dark { WHITE } else { p.text };
    let period = SWEEP.max((n as f64 + 8.0) / 9.0);
    let centre = ((secs % period) / period) * (n as f64 + 8.0) - 4.0;
    (0..n)
        .map(|i| {
            let lit = (1.0 - (i as f64 - centre).abs() / 5.0).max(0.0).powf(1.2);
            blend(p.dim, peak, 0.9 * lit)
        })
        .collect()
}

/// What a flash of light heads for: white on a dark terminal; on a light one white would vanish, so the text.
pub fn hot(p: &Palette) -> Rgb {
    if p.is_dark() {
        WHITE
    } else {
        p.text
    }
}

pub fn ease(u: f64) -> f64 {
    let u = u.clamp(0.0, 1.0);
    u * u * (3.0 - 2.0 * u)
}

/// The kinds of bar: a thin line; a longer thin line; a solid bar in 1/8 cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MeterKind {
    #[default]
    Line,
    Wide,
    Block,
}

impl MeterKind {
    pub const ALL: [MeterKind; 3] = [MeterKind::Line, MeterKind::Wide, MeterKind::Block];

    pub const fn as_str(self) -> &'static str {
        match self {
            MeterKind::Line => "line",
            MeterKind::Wide => "wide",
            MeterKind::Block => "block",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.as_str() == name)
    }

    /// The 1/8 cell for a count of eighths (1..8): `▏▎▍▌▋▊▉█`.
    pub fn eighth(self, eighths: usize) -> char {
        PARTS.chars().nth(eighths.clamp(1, 8)).unwrap_or('█')
    }
}

pub const PARTS: &str = " ▏▎▍▌▋▊▉█";

/// One cell of the bar or the stage: a character with its colours, and whether it is bold.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub ch: char,
    pub fg: Option<Rgb>,
    pub bg: Option<Rgb>,
    pub bold: bool,
}

impl Cell {
    pub fn new(ch: char) -> Self {
        Self {
            ch,
            fg: None,
            bg: None,
            bold: false,
        }
    }

    pub fn fg(ch: char, fg: Rgb) -> Self {
        Self {
            ch,
            fg: Some(fg),
            bg: None,
            bold: false,
        }
    }

    pub fn with_bg(mut self, bg: Rgb) -> Self {
        self.bg = Some(bg);
        self
    }

    pub fn bold(mut self, bold: bool) -> Self {
        self.bold = bold;
        self
    }

    pub fn style(&self) -> Style {
        let mut style = Style::default();
        if let Some(fg) = self.fg {
            style = style.fg(fg.to_color());
        }
        if let Some(bg) = self.bg {
            style = style.bg(bg.to_color());
        }
        if self.bold {
            style = style.add_modifier(Modifier::BOLD);
        }
        style
    }
}

/// The lights a slam throws on the bar: heat whitens the fill toward its end, head the end itself, trail lights
/// cells behind a moving edge, glint the cells around it at impact.
#[derive(Clone, Copy, Debug, Default)]
pub struct Light {
    pub heat: f64,
    pub head: f64,
    pub trail: f64,
    pub glint: f64,
    pub afterglow: f64,
    pub freed: f64,
}

/// n cells filled to `pct` percent, plus the slam's light. A line ends on a whole cell; a block bar ends to an
/// eighth of a cell, its edge cell split between the fill (foreground of a partial block) and the track
/// (background).
pub fn bar(pct: f64, n: usize, p: &Palette, light: Light, kind: MeterKind) -> Vec<Cell> {
    if n == 0 {
        return Vec::new();
    }
    if kind == MeterKind::Block {
        return block_bar(pct, n, p, light);
    }
    let pct = if pct.is_finite() { pct.clamp(0.0, 100.0) } else { 0.0 };
    let ke = pct / 100.0 * n as f64;
    let ek = ((ke as usize).min(n - 1)) as i64;
    let fr = ke - ke.floor();
    let last = if fr >= 0.5 || ke >= n as f64 { ek } else { ek - 1 }.max(if pct >= 0.5 { 0 } else { -1 });
    let mut cells = Vec::with_capacity(n);
    for k in 0..n {
        let k_i = k as i64;
        if k_i <= last {
            let toward = ((k as f64 + 0.5) / ke.max(1.0)).min(1.0);
            let mut c = blend(p.accent, WHITE, light.heat * (0.2 + 0.65 * toward * toward));
            if k_i == last && light.head > 0.02 {
                c = blend(c, WHITE, light.head);
            }
            cells.push(Cell::fg('━', c));
            continue;
        }
        let mut c = p.rule;
        let d = k as f64 + 0.5 - ke;
        if light.trail > 0.5 && d < light.trail {
            c = blend(
                c,
                blend(p.accent, WHITE, 0.55 + light.heat * 0.4),
                (1.0 - d / light.trail).powf(1.1),
            );
        } else if light.afterglow > 0.0 && (k as f64) < light.freed {
            c = blend(
                c,
                p.accent,
                0.4 * light.afterglow * (1.0 - d / (2.0f64).max((light.freed - ke) * 0.7)).max(0.0),
            );
        }
        cells.push(Cell::fg('━', c));
    }
    if light.glint > 0.05 {
        for (k, cell) in cells.iter_mut().enumerate() {
            let g = light.glint * (1.0 - (k as f64 + 0.5 - ke).abs() / 4.0).max(0.0);
            if g > 0.05 {
                if let Some(fg) = cell.fg {
                    cell.fg = Some(blend(fg, WHITE, g));
                }
            }
        }
    }
    cells
}

fn block_bar(pct: f64, n: usize, p: &Palette, light: Light) -> Vec<Cell> {
    let pct = if pct.is_finite() { pct.clamp(0.0, 100.0) } else { 0.0 };
    let ke = (pct / 100.0 * n as f64).max(if pct > 0.25 { 1.0 / 8.0 } else { 0.0 });
    let edge = (ke.ceil() as i64 - 1).clamp(0, n as i64 - 1) as usize;
    let mut cells = Vec::with_capacity(n);
    for k in 0..n {
        let toward = ((k as f64 + 0.5) / ke.max(1.0)).min(1.0);
        let mut fill = blend(p.accent, WHITE, light.heat * (0.2 + 0.65 * toward * toward));
        if k == edge && light.head > 0.02 {
            fill = blend(fill, WHITE, light.head);
        }
        let g = light.glint * (1.0 - (k as f64 + 0.5 - ke).abs() / 4.0).max(0.0);
        if g > 0.05 {
            fill = blend(fill, WHITE, g);
        }
        let mut track = p.rule;
        let d = k as f64 + 0.5 - ke;
        if light.trail > 0.5 && d > 0.0 && d < light.trail {
            track = blend(
                track,
                blend(p.accent, WHITE, 0.55 + light.heat * 0.4),
                (1.0 - d / light.trail).powf(1.1),
            );
        } else if light.afterglow > 0.0 && (k as f64) < light.freed && d > 0.0 {
            track = blend(
                track,
                p.accent,
                0.4 * light.afterglow * (1.0 - d / (2.0f64).max((light.freed - ke) * 0.7)).max(0.0),
            );
        }
        let eighths = ((ke - k as f64).clamp(0.0, 1.0) * 8.0).round_ties_even() as usize;
        cells.push(if eighths >= 8 {
            Cell::fg('█', fill)
        } else if eighths == 0 {
            Cell::fg('█', track)
        } else {
            Cell::fg(MeterKind::Block.eighth(eighths), fill).with_bg(track)
        });
    }
    cells
}

/// A spark thrown by the impact: (columns per frame, rows per frame, life, delay).
#[derive(Clone, Copy, Debug)]
pub struct Spark {
    pub vx: f64,
    pub vy: f64,
    pub life: f64,
    pub delay: f64,
}

/// Python's `random.Random(seed)` (CPython's MT19937 with `init_by_array`), so the slam's sparks and the impact
/// shake land on the exact same cells as the Python implementation.
struct PyRandom {
    mt: [u32; 624],
    index: usize,
}

impl PyRandom {
    fn new(seed: i64) -> Self {
        let mut mt = [0u32; 624];
        mt[0] = 19650218;
        for i in 1..624 {
            let prev = mt[i - 1];
            mt[i] = (1812433253u64 * (prev ^ (prev >> 30)) as u64 + i as u64) as u32;
        }
        // CPython splits abs(seed) into 32-bit little-endian limbs for init_by_array.
        let mut n = seed.unsigned_abs();
        let mut key: Vec<u32> = Vec::new();
        loop {
            key.push((n & 0xffff_ffff) as u32);
            n >>= 32;
            if n == 0 {
                break;
            }
        }
        let mut i = 1usize;
        let mut j = 0usize;
        let mut k = 624usize.max(key.len());
        while k > 0 {
            let prev = mt[i - 1];
            mt[i] = ((mt[i] ^ ((prev ^ (prev >> 30)).wrapping_mul(1664525))) as u64 + key[j] as u64 + j as u64) as u32;
            i += 1;
            j += 1;
            if i >= 624 {
                mt[0] = mt[623];
                i = 1;
            }
            if j >= key.len() {
                j = 0;
            }
            k -= 1;
        }
        let mut k = 623usize;
        while k > 0 {
            let prev = mt[i - 1];
            mt[i] = ((mt[i] ^ ((prev ^ (prev >> 30)).wrapping_mul(1566083941))) as u64).wrapping_sub(i as u64) as u32;
            i += 1;
            if i >= 624 {
                mt[0] = mt[623];
                i = 1;
            }
            k -= 1;
        }
        mt[0] = 0x8000_0000;
        Self { mt, index: 624 }
    }

    fn next_u32(&mut self) -> u32 {
        if self.index >= 624 {
            for i in 0..624 {
                let y = (self.mt[i] & 0x8000_0000) | (self.mt[(i + 1) % 624] & 0x7fff_ffff);
                let mag = if y & 1 != 0 { 0x9908_b0df } else { 0 };
                self.mt[i] = self.mt[(i + 397) % 624] ^ (y >> 1) ^ mag;
            }
            self.index = 0;
        }
        let mut y = self.mt[self.index];
        self.index += 1;
        y ^= y >> 11;
        y ^= (y << 7) & 0x9d2c_5680;
        y ^= (y << 15) & 0xefc6_0000;
        y ^= y >> 18;
        y
    }

    fn next(&mut self) -> f64 {
        let a = (self.next_u32() >> 5) as f64;
        let b = (self.next_u32() >> 6) as f64;
        (a * 67108864.0 + b) * (1.0 / 9007199254740992.0)
    }
}

/// One context edit, from the share of the window in use before it to the share after (0..1). `note` follows the
/// label once it lands; `by_model` is false when the user edited it.
#[derive(Clone, Debug)]
pub struct Slam {
    pub a: f64,
    pub b: f64,
    pub note: String,
    pub doing: String,
    pub done_label: String,
    pub by_model: bool,
    t0: Instant,
    sparks: Vec<Spark>,
    top_speed: f64,
}

impl Slam {
    pub fn new(before: f64, after: f64, note: &str, by_model: bool) -> Self {
        Self::started(before, after, note, by_model, Instant::now())
    }

    pub fn started(before: f64, after: f64, note: &str, by_model: bool, t0: Instant) -> Self {
        let (doing, done_label) = if by_model {
            (
                "The model is editing its own context",
                "The model edited its own context",
            )
        } else {
            ("Loading your edited context", "You edited the context")
        };
        let mut rnd = PyRandom::new(44);
        let mut sparks = Vec::with_capacity(24);
        for _ in 0..24 {
            let ang = rnd.next() * 360.0 * PI / 180.0;
            let v = 0.5 + rnd.next() * 1.2;
            sparks.push(Spark {
                vx: ang.cos() * v * 1.3,
                vy: ang.sin() * v * 0.22,
                life: 14.0 + rnd.next() * 16.0,
                delay: rnd.next() * 3.0,
            });
        }
        let mut slam = Self {
            a: before.clamp(0.0, 1.0) * 100.0,
            b: after.clamp(0.0, 1.0) * 100.0,
            note: note.to_string(),
            doing: doing.to_string(),
            done_label: done_label.to_string(),
            by_model,
            t0,
            sparks,
            top_speed: 1.0,
        };
        let top = (GO as i64..=HIT as i64)
            .map(|f| (slam.edge(f as f64) - slam.edge(f as f64 - 1.0)).abs())
            .fold(0.0, f64::max);
        slam.top_speed = if top > 0.0 { top } else { 1.0 };
        slam
    }

    /// Frames since the bar started moving up: travel, wait, slam, hold and travel back.
    pub fn clock(&self, now: Instant) -> f64 {
        now.saturating_duration_since(self.t0).as_secs_f64() * FPS
    }

    pub fn done(&self, now: Instant) -> bool {
        self.clock(now) >= TOTAL
    }

    pub fn sparks(&self) -> &[Spark] {
        &self.sparks
    }

    /// The result line, cell for cell as the scrollback prints it once the stage closes.
    pub fn line(&self, p: &Palette) -> Vec<Cell> {
        let mut cells = vec![Cell::new(' '), Cell::fg('◆', p.text), Cell::new(' ')];
        for ch in self.done_label.chars() {
            cells.push(Cell::fg(ch, p.text).bold(true));
        }
        if !self.note.is_empty() {
            for ch in " · ".chars() {
                cells.push(Cell::fg(ch, p.dim));
            }
            for ch in self.note.chars() {
                cells.push(Cell::fg(ch, p.text));
            }
        }
        cells
    }

    /// Where the bar ends at slam frame f (travel excluded), in percent.
    pub fn edge(&self, f: f64) -> f64 {
        if f < ARM {
            return self.a;
        }
        let pull = (100.0 - self.a).min(2.5) / 2.0;
        if f < GO {
            return self.a + pull * (1.0 - (1.0 - (f - ARM) / (GO - ARM)).powi(3));
        }
        if f < HIT {
            return self.a + pull + (self.b - self.a - pull) * ((f - GO) / (HIT - GO)).powi(4);
        }
        let t = f - HIT;
        (self.b + 2.6 * (-t / 5.0).exp() * (t * 0.8).sin()).max(0.0)
    }
}

fn unit(frame: f64) -> f64 {
    // Python's `random.Random(int(f)).random()`: the shake must not flicker between draws.
    PyRandom::new(frame as i64).next()
}

/// The rows between the activity line and the input while a slam plays: sparks, the label, the bar, sparks.
/// `origin` is (column, cells) of the bar in the footer, where it travels from and back to.
pub fn stage(
    slam: &Slam,
    width: usize,
    p: &Palette,
    origin: (usize, usize),
    now: Instant,
    kind: MeterKind,
) -> Vec<Vec<Cell>> {
    stage_at(slam, width, p, origin, slam.clock(now), kind)
}

/// `stage`, at an explicit frame count (for a redraw at a chosen frame, and tests).
pub fn stage_at(
    slam: &Slam,
    width: usize,
    p: &Palette,
    origin: (usize, usize),
    g: f64,
    kind: MeterKind,
) -> Vec<Vec<Cell>> {
    let f = g - TRAVEL - WAIT;
    let mut rows = vec![vec![Cell::new(' '); width]; STAGE_ROWS];
    if width == 0 {
        return rows;
    }
    let (tx, tn) = (10usize, origin.1);
    let mut pct = slam.a;
    let (mut heat, mut head, mut trail, mut glint, mut afterglow) = (0.0, 0.0, 0.0, 0.0, 0.0);
    let mut hit = false;
    let mut x;
    let n;
    if g < TRAVEL {
        let u = ease(g / TRAVEL);
        x = (origin.0 as f64 + (tx as f64 - origin.0 as f64) * u).round_ties_even() as i64;
        n = (origin.1 as f64 + (tn as f64 - origin.1 as f64) * u)
            .round_ties_even()
            .max(4.0) as usize;
    } else if f < END + HOLD {
        x = tx as i64;
        n = tn;
        hit = f >= HIT;
        let ht = f - HIT;
        pct = slam.edge(f);
        let span = (slam.a / slam.b.max(0.1) - 1.0).max(0.01);
        let fade = if hit {
            (1.0 - ht / (END - HIT - 6.0)).max(0.0)
        } else {
            1.0
        };
        heat = if hit {
            fade * (-ht / 14.0).exp()
        } else if f < GO {
            0.12 * ((f - ARM) / (GO - ARM)).clamp(0.0, 1.0)
        } else {
            fade * ((slam.a / pct.max(slam.b).max(0.1) - 1.0) / span).max(0.12)
        };
        let speed = if hit {
            0.0
        } else {
            (slam.edge(f) - slam.edge(f - 1.0)).abs() / slam.top_speed
        };
        head = if hit {
            fade * (-ht / 5.0).exp()
        } else {
            0.3 * ((f - ARM) / (GO - ARM)).clamp(0.0, 1.0) + 0.7 * (speed * 1.5).min(1.0)
        };
        trail = (n as f64 * 0.5).min(speed * n as f64 * 0.6);
        glint = if hit && ht < 9.0 { (-ht / 2.2).exp() } else { 0.0 };
        afterglow = if !hit && f >= GO { 1.0 } else { 0.0 };
    } else {
        let u = ease((g - TRAVEL - WAIT - END - HOLD) / TRAVEL);
        pct = slam.b;
        x = (tx as f64 + (origin.0 as f64 - tx as f64) * u).round_ties_even() as i64;
        n = (tn as f64 + (origin.1 as f64 - tn as f64) * u)
            .round_ties_even()
            .max(4.0) as usize;
    }
    x = x.clamp(0, (width as i64 - n as i64 - 6).max(0));

    let label: Vec<Cell> = if f >= HIT {
        let mut label = slam.line(p);
        let flash = blend(p.text, hot(p), (-(f - HIT) / 4.0).exp());
        if label.len() > 1 {
            label[1] = Cell::fg('◆', flash).bold(f - HIT < 12.0);
        }
        label
    } else {
        let secs = g / FPS;
        let pulse = 0.5 - 0.5 * (2.0 * PI * secs / PULSE).cos();
        let glyph = ['◇', '◈', '◆'][((pulse * 3.0) as usize).min(2)];
        let mark = Cell::fg(glyph, blend(p.dim, hot(p), 0.2 + 0.8 * pulse)).bold(pulse > 0.66);
        let colours = shimmer(slam.doing.chars().count(), secs, p, p.is_dark());
        let mut label = vec![Cell::new(' '), mark, Cell::new(' ')];
        for (ch, colour) in slam.doing.chars().zip(colours) {
            label.push(Cell::fg(ch, colour));
        }
        label
    };
    for (i, cell) in label.iter().take(width).enumerate() {
        rows[1][i] = cell.clone();
    }
    if x >= 8 {
        for (i, ch) in "context".chars().enumerate() {
            if let Some(cell) = rows[2].get_mut((x - 8) as usize + i) {
                *cell = Cell::fg(ch, p.dim);
            }
        }
    }
    let light = Light {
        heat,
        head,
        trail,
        glint,
        afterglow,
        freed: slam.a / 100.0 * n as f64,
    };
    for (i, cell) in bar(pct, n, p, light, kind).into_iter().enumerate() {
        if let Some(slot) = rows[2].get_mut(x as usize + i) {
            *slot = cell;
        }
    }
    let number = format!("{:>3}%", pct.round_ties_even() as i64);
    for (i, ch) in number.chars().enumerate() {
        let at = x as usize + n + 1 + i;
        if at < width {
            rows[2][at] = Cell::fg(ch, blend(p.dim, hot(p), heat)).bold(heat > 0.3);
        }
    }

    if hit {
        // sparks: round font dots with a short fading tail
        let ht = f - HIT;
        let tip = x as f64 + slam.b / 100.0 * n as f64;
        let mut lit_at: std::collections::BTreeMap<(usize, usize), (f64, char)> = std::collections::BTreeMap::new();
        for spark in slam.sparks() {
            let lt = ht - spark.delay;
            if lt < 0.5 || lt > spark.life {
                continue;
            }
            for (back, dim) in [(0.0, 1.0), (1.0, 0.5), (2.0, 0.22)] {
                let u = lt - back;
                if u < 0.0 {
                    continue;
                }
                let k = (1.0 - 0.86f64.powf(u)) / 0.14;
                let sx = tip + spark.vx * k;
                let sy = 2.5 + spark.vy * k + 0.006 * u * u;
                let cx = sx as i64;
                let cy = sy.floor() as i64;
                if cx < 0 || cy < 0 || cy >= STAGE_ROWS as i64 || cx >= width as i64 {
                    continue;
                }
                let lit = (1.0 - lt / spark.life) * dim;
                let frac = sy - sy.floor();
                let glyph = if frac < 0.36 {
                    '˙'
                } else if frac < 0.64 {
                    '·'
                } else {
                    '.'
                };
                let at = (cx as usize, cy as usize);
                if lit > lit_at.get(&at).map(|v| v.0).unwrap_or(0.0) {
                    lit_at.insert(at, (lit, glyph));
                }
            }
        }
        let text_end = label.len() + 1;
        for ((cx, cy), (lit, glyph)) in lit_at {
            if rows[cy][cx].ch == ' ' && !(cy == 1 && cx < text_end) {
                // never between the label's words
                rows[cy][cx] = Cell::fg(
                    glyph,
                    blend(
                        blend(p.rule, p.accent, 0.4),
                        blend(p.accent, hot(p), lit),
                        0.3 + 0.7 * lit,
                    ),
                )
                .bold(lit > 0.7);
            }
        }
        if ht < 8.0 {
            // the impact shakes the stage by a column
            let shake = ((unit(f) - 0.5) * 3.2 * (-ht / 3.5).exp())
                .round_ties_even()
                .clamp(-1.0, 1.0) as i64;
            for row in rows.iter_mut() {
                if row.is_empty() {
                    continue;
                }
                if shake > 0 {
                    row.insert(0, Cell::new(' '));
                    row.pop();
                } else if shake < 0 {
                    row.remove(0);
                    row.push(Cell::new(' '));
                }
            }
        }
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn palette() -> Palette {
        Palette::dark()
    }

    fn blank() -> Light {
        Light::default()
    }

    #[test]
    fn keyframe_constants_match_the_python_plan() {
        assert_eq!((FPS, ARM, GO, HIT, END), (30.0, 16.0, 30.0, 44.0, 90.0));
        assert_eq!((TRAVEL, WAIT, HOLD), (10.0, 60.0, 45.0));
        assert_eq!(TOTAL, 2.0 * TRAVEL + WAIT + END + HOLD);
        assert_eq!(TOTAL, 215.0);
        assert_eq!(STAGE_ROWS, 4);
    }

    #[test]
    fn oklch_round_trips_through_srgb() {
        let (l, c, _) = oklch(WHITE);
        assert!((l - 1.0).abs() < 1e-3, "white is lightness 1: {l}");
        assert!(c.abs() < 1e-3);
        let (l, c, _) = oklch(Rgb(0, 0, 0));
        assert!(l.abs() < 1e-6 && c.abs() < 1e-6);
        let grey = Rgb(128, 128, 128);
        let (l, c, _) = oklch(grey);
        assert!((l - 0.59987).abs() < 1e-3, "mid grey lightness: {l}");
        assert!(c < 1e-6);
        for colour in [Rgb(0xA4, 0x8B, 0xFF), Rgb(0xFF, 0x4D, 0x8D), Rgb(0x5C, 0xC9, 0x8B)] {
            let (l, c, h) = oklch(colour);
            let back = hex(l, c, h).expect("in gamut");
            assert_eq!(back, colour, "round trip {colour:?}");
        }
    }

    #[test]
    fn hex_refuses_colours_a_terminal_cannot_show() {
        assert!(hex(0.5, 0.05, 0.0).is_some());
        assert!(hex(0.5, 5.0, 0.0).is_none());
        assert!(hex(0.2, 0.4, 3.0).is_none());
    }

    #[test]
    fn tint_walks_lightness_along_the_colours_hue() {
        let grey = Rgb(0x9C, 0x9C, 0xA1);
        let accent = Rgb(0xA4, 0x8B, 0xFF);
        let start = tint(grey, accent, 0.0, 0.0);
        let end = tint(grey, accent, 1.0, 0.0);
        assert!((oklch(end).0 - oklch(accent).0).abs() < 1e-2);
        // the start is the grey's lightness in the accent's hue, so its lightness is a hair off the grey's own
        assert!((oklch(start).0 - oklch(grey).0).abs() < 5e-3);
        let mid = tint(grey, accent, 0.5, 0.0);
        // every step in between is the same colour, only greyer: its hue stays the accent's
        let hue = oklch(accent).2;
        let mut diff = (oklch(mid).2 - hue).rem_euclid(2.0 * PI);
        if diff > PI {
            diff = 2.0 * PI - diff;
        }
        assert!(diff < 0.05, "hue drift: {diff}");
        assert!(oklch(mid).1 < oklch(accent).1);
        // lift moves the far end
        assert!(oklch(tint(grey, accent, 1.0, 0.2)).0 > oklch(end).0);
        // out of range values clamp
        assert_eq!(tint(grey, accent, -1.0, 0.0), start);
        assert_eq!(tint(grey, accent, 2.0, 0.0), end);
    }

    #[test]
    fn shimmer_is_a_band_sweeping_along_the_letters() {
        let p = palette();
        let a = shimmer(20, 0.0, &p, true);
        assert_eq!(a.len(), 20);
        let b = shimmer(20, 1.3, &p, true);
        assert_ne!(a, b);
        assert_eq!(a, shimmer(20, 0.0, &p, true), "deterministic in time");
        // the brightest letter is the band's centre, and it moves with time
        let brightest = |v: &[Rgb]| {
            let mut best = 0;
            for (i, c) in v.iter().enumerate() {
                if oklch(*c).0 > oklch(v[best]).0 {
                    best = i;
                }
            }
            best
        };
        let period = SWEEP.max(28.0 / 9.0);
        let at0 = brightest(&shimmer(20, 0.0, &p, true));
        let at_half = brightest(&shimmer(20, period / 2.0, &p, true));
        assert_ne!(at0, at_half);
        // every colour is between the dim grey and the peak: no hue appears
        for c in shimmer(20, 0.7, &p, true) {
            assert!(oklch(c).1 < 0.02, "no hue: {c:?}");
        }
        // on a light terminal the peak is the text colour, not white
        let light = Palette::light();
        let peaked = shimmer(20, 0.0, &light, false);
        let peak = peaked
            .iter()
            .copied()
            .max_by(|a, b| oklch(*a).0.partial_cmp(&oklch(*b).0).unwrap())
            .unwrap();
        // on paper the band darkens toward the ink: every letter is between the text colour and the dim grey
        let darkest = peaked
            .iter()
            .copied()
            .min_by(|a, b| oklch(*a).0.partial_cmp(&oklch(*b).0).unwrap())
            .unwrap();
        assert!(
            (oklch(light.text).0..=oklch(light.dim).0 + 1e-6).contains(&oklch(peak).0),
            "{peak:?}"
        );
        assert!(
            (oklch(light.text).0..=oklch(light.dim).0 + 1e-6).contains(&oklch(darkest).0),
            "{darkest:?}"
        );
        assert!(oklch(darkest).0 < oklch(light.dim).0, "the band is seen");
        // the band's centre is 90% lit; at time 0 the centre is off the left end, so nothing is fully lit
        assert!(
            peaked.iter().all(|c| *c != blend(light.dim, light.text, 0.9)),
            "{peak:?}"
        );
        // far from the band a letter is the plain dim grey: the band lights only the five letters around it
        let period = SWEEP.max(28.0 / 9.0);
        let far = shimmer(20, period * 0.5, &light, false);
        assert!(far.contains(&light.dim), "a letter away from the band");
        let centred = shimmer(20, period * 0.5 * 0.5, &light, false);
        assert!(
            centred
                .iter()
                .all(|c| (oklch(light.text).0..=oklch(light.dim).0 + 1e-6).contains(&oklch(*c).0)),
            "never past the light terminal's text colour"
        );
    }

    #[test]
    fn hot_and_dark_follow_the_palette() {
        assert!(palette().is_dark());
        assert!(!Palette::light().is_dark());
        assert_eq!(hot(&palette()), WHITE);
        assert_eq!(hot(&Palette::light()), Palette::light().text);
    }

    #[test]
    fn ease_is_smooth_and_clamped() {
        assert_eq!(ease(0.0), 0.0);
        assert_eq!(ease(0.5), 0.5);
        assert_eq!(ease(1.0), 1.0);
        assert_eq!(ease(-1.0), 0.0);
        assert_eq!(ease(2.0), 1.0);
        assert!(ease(0.25) < 0.25);
        assert!(ease(0.75) > 0.75);
    }

    #[test]
    fn meter_kind_parses_known_variants() {
        assert_eq!(MeterKind::parse("block"), Some(MeterKind::Block));
        assert_eq!(MeterKind::parse("nope"), None);
        assert_eq!(MeterKind::default(), MeterKind::Line);
    }

    #[test]
    fn eighth_blocks_run_from_a_sliver_to_a_full_cell() {
        let glyphs: Vec<char> = (1..=8).map(|e| MeterKind::Block.eighth(e)).collect();
        assert_eq!(glyphs, ['▏', '▎', '▍', '▌', '▋', '▊', '▉', '█']);
        assert_eq!(PARTS.chars().count(), 9);
        assert_eq!(MeterKind::Block.eighth(0), '▏');
        assert_eq!(MeterKind::Block.eighth(99), '█');
    }

    #[test]
    fn a_line_bar_ends_on_whole_cells() {
        let p = palette();
        let cells = bar(50.0, 10, &p, blank(), MeterKind::Line);
        assert_eq!(cells.len(), 10);
        assert!(cells.iter().all(|c| c.ch == '━'));
        // 50% of 10: five cells in the accent, five in the rule
        assert_eq!(cells[4].fg, Some(p.accent));
        assert_eq!(cells[5].fg, Some(p.rule));
        // any use at all shows one cell
        let cells = bar(1.0, 10, &p, blank(), MeterKind::Line);
        assert_eq!(cells[0].fg, Some(p.accent));
        assert_eq!(cells[1].fg, Some(p.rule));
        let empty = bar(0.0, 10, &p, blank(), MeterKind::Line);
        assert!(empty.iter().all(|c| c.fg == Some(p.rule)));
        let full = bar(100.0, 10, &p, blank(), MeterKind::Line);
        assert!(full.iter().all(|c| c.fg == Some(p.accent)));
        assert!(bar(50.0, 0, &p, blank(), MeterKind::Line).is_empty());
    }

    #[test]
    fn a_block_bar_splits_its_edge_cell_between_fill_and_track() {
        let p = palette();
        let cells = bar(45.0, 10, &p, blank(), MeterKind::Block);
        assert_eq!(cells.len(), 10);
        // 4.5 cells: four whole, then a half block with the track behind it
        assert_eq!(cells[3].ch, '█');
        assert_eq!(cells[3].bg, None);
        assert_eq!(cells[4].ch, '▌');
        assert_eq!(cells[4].bg, Some(p.rule));
        assert_eq!(cells[4].fg, Some(p.accent));
        assert_eq!(cells[5].ch, '█');
        assert_eq!(cells[5].fg, Some(p.rule));
        // a sliver for any use
        let cells = bar(1.0, 10, &p, blank(), MeterKind::Block);
        assert_eq!(cells[0].ch, '▏');
        // all track at nothing
        let cells = bar(0.0, 10, &p, blank(), MeterKind::Block);
        assert!(cells.iter().all(|c| c.fg == Some(p.rule) && c.ch == '█'));
        let cells = bar(100.0, 3, &p, blank(), MeterKind::Block);
        assert!(cells.iter().all(|c| c.fg == Some(p.accent)));
    }

    #[test]
    fn heat_head_trail_and_glint_only_brighten() {
        let p = palette();
        let plain = bar(40.0, 12, &p, blank(), MeterKind::Line);
        let hot_bar = bar(
            40.0,
            12,
            &p,
            Light {
                heat: 1.0,
                head: 1.0,
                trail: 3.0,
                glint: 1.0,
                afterglow: 1.0,
                freed: 4.8,
            },
            MeterKind::Line,
        );
        let lum = |c: &Cell| c.fg.map(|f| oklch(f).0).unwrap_or(0.0);
        let chroma = |c: &Cell| c.fg.map(|f| oklch(f).1).unwrap_or(0.0);
        for (a, b) in plain.iter().zip(&hot_bar) {
            // the light takes colour away (toward white) rather than adding it
            assert!(chroma(b) <= chroma(a) + 1e-6, "never more saturated: {a:?} -> {b:?}");
        }
        assert!(lum(&hot_bar[4]) > lum(&plain[4]), "the head is lit");
        assert!(lum(&hot_bar[0]) > lum(&plain[0]), "heat whitens the fill");
        // the trail lights cells that were only track
        assert!(lum(&hot_bar[5]) > lum(&plain[5]));
    }

    #[test]
    fn the_edge_follows_the_keyframe_plan() {
        let t0 = Instant::now();
        let slam = Slam::started(0.8, 0.2, "80K → 20K", true, t0);
        assert_eq!(slam.a, 80.0);
        assert_eq!(slam.b, 20.0);
        assert_eq!(slam.edge(0.0), 80.0);
        assert_eq!(slam.edge(ARM - 1.0), 80.0);
        // pull back to the arm, then slam to the new level
        let pull = (100.0f64 - 80.0).min(2.5) / 2.0;
        assert!((slam.edge(GO) - (80.0 + pull)).abs() < 1e-9);
        assert!((slam.edge(HIT) - 20.0).abs() < 1e-9);
        // the wobble decays around the new level and never goes below zero
        let mut max_excess = 0.0f64;
        for f in (HIT as i64..(HIT + 60.0) as i64).map(|f| f as f64) {
            let e = slam.edge(f);
            assert!(e >= 0.0);
            max_excess = max_excess.max(e - 20.0);
        }
        assert!(max_excess > 0.0 && max_excess <= 2.6 + 1e-9);
        assert!((slam.edge(HIT + 200.0) - 20.0).abs() < 1e-6);
        // arming only ever moves forward; the pull back is a step, then the slam goes one way
        let mut previous = 0.0;
        for f in 0..=(GO as i64) {
            let e = slam.edge(f as f64);
            assert!(e >= previous - 1e-9, "monotone while arming at {f}: {e} < {previous}");
            previous = e;
        }
        let mut previous = slam.edge(GO);
        for f in GO as i64..=(HIT as i64) {
            let e = slam.edge(f as f64);
            assert!(e <= previous + 1e-9, "monotone while slamming at {f}: {e} > {previous}");
            previous = e;
        }
    }

    #[test]
    fn a_slam_climbs_to_the_new_share_and_when_it_shrinks_the_pull_is_small() {
        let t0 = Instant::now();
        let grow = Slam::started(0.2, 0.7, "", true, t0);
        let pull = (100.0f64 - 20.0).min(2.5) / 2.0;
        assert!((grow.edge(GO) - (20.0 + pull)).abs() < 1e-9);
        assert!(grow.edge(HIT) > grow.edge(GO));
        let shrink = Slam::started(0.9, 0.1, "", true, t0);
        let pull = (100.0f64 - 90.0).min(2.5) / 2.0;
        assert!((shrink.edge(GO) - (90.0 + pull)).abs() < 1e-9);
        assert!((shrink.edge(HIT) - 10.0).abs() < 1e-9);
    }

    #[test]
    fn the_clock_runs_at_thirty_frames_a_second_and_ends_at_total() {
        let t0 = Instant::now();
        let slam = Slam::started(0.5, 0.4, "", true, t0);
        assert_eq!(slam.clock(t0), 0.0);
        assert!((slam.clock(t0 + Duration::from_secs(1)) - 30.0).abs() < 1e-6);
        assert!(!slam.done(t0 + Duration::from_secs(7)));
        assert!(slam.done(t0 + Duration::from_secs(8)));
        // saturating: a start after now reads zero, not a panic
        assert_eq!(slam.clock(t0 - Duration::from_secs(1)), 0.0);
    }

    #[test]
    fn labels_follow_who_edited_the_context() {
        let p = palette();
        let slam = Slam::new(0.5, 0.25, "48.2K → ≈9.6K tokens (-80%)", true);
        assert_eq!(slam.doing, "The model is editing its own context");
        assert_eq!(slam.done_label, "The model edited its own context");
        let text: String = slam.line(&p).iter().map(|c| c.ch).collect();
        assert_eq!(
            text,
            " ◆ The model edited its own context · 48.2K → ≈9.6K tokens (-80%)"
        );
        assert!(slam.line(&p)[3].bold);
        let mine = Slam::new(0.5, 0.25, "", false);
        assert_eq!(mine.doing, "Loading your edited context");
        let text: String = mine.line(&p).iter().map(|c| c.ch).collect();
        assert_eq!(text, " ◆ You edited the context");
    }

    #[test]
    fn shares_are_clamped_to_the_window() {
        let slam = Slam::new(1.5, -0.2, "", true);
        assert_eq!(slam.a, 100.0);
        assert_eq!(slam.b, 0.0);
    }

    #[test]
    fn the_stage_walks_through_its_phases() {
        let p = palette();
        let origin = (60usize, 24usize);
        let width = 100;
        let t0 = Instant::now();
        let slam = Slam::started(0.6, 0.3, "60K → 30K", true, t0);
        let at = |secs: f64| stage_at(&slam, width, &p, origin, secs * FPS, MeterKind::Line);
        // rising from the footer: the bar starts at its footer column and slides left
        let rising = at(0.0);
        assert_eq!(rising.len(), STAGE_ROWS);
        assert!(rising.iter().all(|row| row.len() == width));
        let row_text = |rows: &[Vec<Cell>], i: usize| -> String { rows[i].iter().map(|c| c.ch).collect::<String>() };
        let frame0 = row_text(&rising, 2);
        assert!(frame0.contains("context"), "{frame0:?}");
        let bar_col = |rows: &[Vec<Cell>]| -> usize { rows[2].iter().position(|c| c.ch == '━').unwrap_or(width) };
        let early = bar_col(&at(0.05));
        let later = bar_col(&at(0.3));
        assert!(later <= early, "slides left: {later} > {early}");
        // waiting on the stage: the label shimmers, the bar holds
        let waiting = at(TRAVEL / FPS + 0.5);
        assert!(row_text(&waiting, 1).contains("The model is editing its own context"));
        let hold = at(TRAVEL / FPS + 1.0);
        assert_eq!(bar_col(&waiting), bar_col(&hold));
        // the slam: at impact the label becomes the result and sparks fly
        let hit = at((TRAVEL + WAIT + HIT) / FPS);
        assert!(row_text(&hit, 1).contains("The model edited its own context"));
        let sparks = |rows: &[Vec<Cell>]| -> usize {
            rows.iter()
                .enumerate()
                .filter(|(i, row)| *i != 1 && row.iter().any(|c| "˙·.".contains(c.ch)))
                .count()
        };
        let mut seen = 0;
        for ht in 0..10 {
            seen = seen.max(sparks(&at((TRAVEL + WAIT + HIT + ht as f64) / FPS)));
        }
        assert!(seen > 0, "sparks above and below the bar");
        // the result line holds, then the bar goes back down to the footer
        let held = at((TRAVEL + WAIT + HIT + 10.0) / FPS);
        assert!(row_text(&held, 1).contains("The model edited its own context"));
        let back = at((TOTAL - 0.5) / FPS);
        assert!(
            bar_col(&back).abs_diff(origin.0) <= 2,
            "back at the footer: {}",
            bar_col(&back)
        );
        let n_back = back[2].iter().filter(|c| c.ch == '━').count();
        assert!(n_back >= origin.1, "with the footer's length again: {n_back}");
        // after the plan the stage closes: nothing is drawn past its end
        let after = at(TOTAL / FPS + 0.1);
        let n_after = after[2].iter().filter(|c| c.ch == '━').count();
        assert!(n_after <= origin.1, "no longer than the footer's bar: {n_after}");
    }

    #[test]
    fn the_stage_stays_inside_its_width() {
        let p = palette();
        let t0 = Instant::now();
        let slam = Slam::started(0.9, 0.95, "a long note that goes on", true, t0);
        for width in [20usize, 40, 72, 120] {
            for frame in (0..TOTAL as i64).step_by(3) {
                let rows = stage_at(
                    &slam,
                    width,
                    &p,
                    (width.saturating_sub(30), 24),
                    frame as f64,
                    MeterKind::Block,
                );
                assert_eq!(rows.len(), STAGE_ROWS);
                for row in &rows {
                    assert_eq!(row.len(), width);
                }
            }
        }
    }

    #[test]
    fn the_impact_shake_is_one_column_and_deterministic() {
        let p = palette();
        let t0 = Instant::now();
        let slam = Slam::started(0.5, 0.4, "", true, t0);
        let frame = TRAVEL + WAIT + HIT + 1.0;
        let a = stage_at(&slam, 80, &p, (50, 20), frame, MeterKind::Line);
        let b = stage_at(&slam, 80, &p, (50, 20), frame, MeterKind::Line);
        assert_eq!(a, b, "the same frame draws the same");
        let quiet = stage_at(&slam, 80, &p, (50, 20), TRAVEL + WAIT + HIT - 1.0, MeterKind::Line);
        let same_rows_except_shift = (0..STAGE_ROWS).any(|r| {
            let mut shifted = a[r].clone();
            if shifted[0].ch == ' ' && shifted[79] != quiet[r][79] {
                shifted.remove(0);
                shifted.push(Cell::new(' '));
            }
            shifted == quiet[r]
        });
        assert!(same_rows_except_shift, "a shake is a shift by one column");
    }

    #[test]
    fn cells_carry_ratatui_styles() {
        let c = Cell::fg('●', Rgb(1, 2, 3)).with_bg(Rgb(4, 5, 6)).bold(true);
        let style = c.style();
        assert_eq!(style.fg, Some(ratatui::style::Color::Rgb(1, 2, 3)));
        assert_eq!(style.bg, Some(ratatui::style::Color::Rgb(4, 5, 6)));
        assert!(style.add_modifier.contains(Modifier::BOLD));
        assert_eq!(Cell::new(' ').style(), Style::default());
    }

    #[test]
    fn mt19937_matches_python_random_seed() {
        let mut rnd = PyRandom::new(44);
        let first = rnd.next();
        assert!((first - 0.40853587925449375).abs() < 1e-15, "{first}");
        let second = rnd.next();
        assert!((second - 0.5419720091045962).abs() < 1e-15, "{second}");
        assert!((PyRandom::new(1).next() - 0.13436424411240122).abs() < 1e-15);
        assert!((PyRandom::new(0).next() - 0.8444218515250481).abs() < 1e-15);
        assert!(
            (unit(1.9) - 0.13436424411240122).abs() < 1e-15,
            "int(f) truncates as Python does"
        );
    }

    #[test]
    fn blend_is_clamped_and_rounded_like_python() {
        assert_eq!(blend(WHITE, Rgb(0, 0, 0), 0.0), WHITE);
        assert_eq!(blend(WHITE, Rgb(0, 0, 0), 1.0), Rgb(0, 0, 0));
        assert_eq!(blend(WHITE, Rgb(0, 0, 0), 2.0), Rgb(0, 0, 0));
        assert_eq!(blend(WHITE, Rgb(0, 0, 0), -1.0), WHITE);
        assert_eq!(blend(Rgb(255, 196, 46), Rgb(255, 138, 42), 0.5), Rgb(255, 167, 44));
        // ties round to even, as round() does in Python: 0.5 -> 0, 1.5 -> 2
        assert_eq!(blend(Rgb(0, 0, 0), Rgb(1, 3, 0), 0.5), Rgb(0, 2, 0));
    }

    #[test]
    fn stage_at_zero_width_never_panics_during_impact_shake() {
        let slam = Slam::new(0.85, 0.25, "compacted", true);
        for step in 0..200 {
            let rows = stage_at(&slam, 0, &palette(), (0, 12), step as f64 * 0.5, MeterKind::Wide);
            assert_eq!(rows.len(), STAGE_ROWS);
            assert!(rows.iter().all(Vec::is_empty));
        }
    }
}
