//! The main run mode: capture -> preprocess -> timer read -> state machine
//! -> DB/chat.
//!
//! ffmpeg delivers one union crop per frame: every layout's rectangles plus
//! the drift margin (see `regions`). The timer is read from the brightest
//! channel, by the glyph reader (`glyph.rs`) when `[timer] reader =
//! "glyph"`, with tesseract taking the frames it declines; a read that does
//! not parse is retried at each `[timer] retry_thresholds` value. A timer
//! crop identical to the previous frame's reuses that reading instead of
//! paying for OCR. `parse_timer_text` turns the text into an `Obs` for
//! `state::Tracker`, whose events `handle_event` turns into rows and chat.
//!
//! Layouts: every `[[layouts]]` timer rectangle, and a grid of pixel offsets
//! around each, is a `Candidate`. While unlocked they are probed (outside a
//! run, a fully static union skips the probe, at most three frames in a
//! row); the first to read consistently on five looks (ten to switch layouts
//! once one has locked) becomes the lock. A lock is dropped when the timer
//! is dark for `layout_search.dark_frames_search` frames, parses under 40%
//! of 60 read frames, or reads with its digits against the crop edge ten
//! times in a row. While locked, the digits' ink extent (`ink_extent`) is
//! compared with where the calibrated crop puts them; eight seconds of
//! agreeing shifts, spanning at least three different final digits,
//! re-anchor the layout in place.
//!
//! At each lock of a layout with a splits rectangle, one pane pass
//! (`measure_pane`) measures the split rows' pitch and the counter and Sum
//! of Best rectangles (`pane_geometry`) and reads the pane's title and
//! reference rows (`pane_readings`); those rows are read again every 60 s.
//! A season best read there becomes the record to beat, and with
//! `game.require_title_match` two consecutive readings of another game's
//! title suspend recording until the tracked game's title is read again.
//! The same two passes feed the board reader (`board.rs`), which in shadow
//! mode (`game.follow_title = "log"`) logs the game it would file the
//! board under and the rows it read (`shadow_board`).
//! The splits column is read every `splits.read_every_secs` during a run
//! (`splits.rs`); the attempt counter every 2 s, while the timer is reading
//! cleanly, until the run has a number (`counter.rs`). Capture health is
//! flushed to the session row every minute.

use anyhow::{Context, Result};
use image::{GrayImage, Luma, RgbImage};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{mpsc, RwLock};
use tracing::{debug, error, info, warn};

use crate::board::{self, game_matches, Board};
use crate::config::Config;
use crate::db::{self, NewRun};
use crate::identity;
use crate::lock::{Judge, Lock, LockCfg, LockState, Unlock};
use crate::marathon;
use crate::ocr::{self, OcrEngine, PreprocessCfg};
use crate::sanity;
use crate::state::{Event, Obs, Tracker};
use crate::timeparse::{
    format_ms, has_fraction, parse_marathon_total, parse_time, parse_timer_text, time_shaped,
};
use crate::{capture, chat, util};
use sqlx::SqlitePool;

/// State shared with the chat task.
pub struct Shared {
    /// (game, category) currently being tracked.
    pub game: RwLock<(String, String)>,
    pub status: RwLock<Status>,
    /// Act boundaries for the death chart (name, cumulative end_ms).
    pub acts: Vec<(String, Option<i64>)>,
    /// Splits recorded so far in the run currently in progress.
    pub current_splits: RwLock<Vec<crate::splits::RecordedSplit>>,
    /// What the tracked best is called ("PB", "season best", ...).
    pub record_label: String,
    /// Best known time from before tracking started; a "NEW record"
    /// announcement must beat this too. Replaced at runtime when the layout
    /// itself advertises the streamer's season best.
    pub baseline_best_ms: RwLock<Option<i64>>,
    /// The configured game and where its season in force began
    /// (`game.seasons`): that game's record counts from there.
    pub season: Option<(String, i64)>,
}

impl Shared {
    /// Since when the record of `game` counts: the start of the season for
    /// the configured game, all time for any other.
    pub fn record_since(&self, game: &str) -> i64 {
        match &self.season {
            Some((g, start)) if g == game => *start,
            _ => 0,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Status {
    pub phase: String,
    pub smoothed_ms: Option<i64>,
    /// ms since a reading was last actually accepted; large = smoothed_ms is
    /// a projection (death screen, menu, ad break), not an observation.
    pub read_age_ms: Option<i64>,
    pub last_ocr: Option<String>,
    pub updated_unix_ms: i64,
    /// Share of this session's frames whose timer OCR parsed.
    pub parse_pct: Option<f64>,
    /// Locked layout and pixel offset, or "probing".
    pub layout: String,
}

struct CurrentRun {
    game: String,
    category: String,
    attempt_number: i64,
    started_unix_ms: i64,
    session_id: Option<i64>,
    ls_attempt: Option<i64>,
    /// The (game, category) whose counter `ls_attempt` was read off: a run
    /// keeps its number only when it closes under that game.
    ls_attempt_for: Option<(String, String)>,
    splits: Vec<crate::splits::RecordedSplit>,
    /// The target this run has had: set when it starts under one, refreshed on
    /// every frame the pane names a board while it is under way.
    ///
    /// A run BEGINS as the tracked game whatever the board says (`game` above
    /// is `Shared.game`; the target is applied when it closes), and a target
    /// is dropped by any pane pass that convicts without naming — one reading
    /// in five on a damaged header. Without this, a run that started as Die
    /// Hard, lost its target to one such pass and was then closed by the
    /// illegible timeout would have been filed as a Ninja Gaiden reset. It
    /// never was, because the next pass usually re-named the board inside
    /// the 90 s window; "usually" is not a rule, and it was found by reading
    /// the code, not by a wrong row. The close uses the pane's current target
    /// when there is one and this otherwise.
    foreign: Option<ForeignRun>,
    /// Set while the run is open if the gate convicts the board and nothing
    /// names it. From then on no name may adopt the run: the board it was
    /// on could not be identified, and a name that turns up later belongs
    /// to whatever he switched to. Such a run is dropped at its close.
    orphaned: bool,
}

/// The ffmpeg-side crop and the sub-rectangles inside it. ffmpeg always
/// delivers one union crop covering every layout's timer, splits, counter
/// and Sum of Best rectangles, padded by `layout_search.drift_px + step_px`
/// so offset probes and the fine drift stay inside it (see `regions`); the
/// timer and the optional splits, counter and SoB rectangles are cut from
/// it in Rust, relative to the union.
#[derive(Debug, Clone)]
pub struct Regions {
    pub union: (u32, u32, u32, u32), // x, y, w, h in canvas coords
    pub timer: (u32, u32, u32, u32), // relative to union
    pub splits: Option<(u32, u32, u32, u32)>, // relative to union
    pub counter: Option<(u32, u32, u32, u32)>, // relative to union
    pub sob: Option<(u32, u32, u32, u32)>, // relative to union
}

pub(crate) type R = (u32, u32, u32, u32);

/// Absolute canvas rectangles for one layout: layout 0 is the base config
/// sections; alternates override rectangles they specify and inherit the rest.
pub(crate) struct LayoutRects {
    pub(crate) name: String,
    pub(crate) timer: R,
    pub(crate) splits: Option<R>,
    pub(crate) counter: Option<R>,
    pub(crate) sob: Option<R>,
}

pub(crate) fn layout_rects(cfg: &Config) -> Vec<LayoutRects> {
    let t = &cfg.timer;
    let s = &cfg.splits;
    let c = &cfg.attempts_counter;
    let b = &cfg.lifetime_sob;
    let base = LayoutRects {
        name: "default".into(),
        timer: (t.crop_x, t.crop_y, t.crop_w, t.crop_h),
        splits: s
            .enabled
            .then_some((s.crop_x, s.crop_y, s.crop_w, s.crop_h)),
        counter: c
            .enabled
            .then_some((c.crop_x, c.crop_y, c.crop_w, c.crop_h)),
        sob: b
            .enabled
            .then_some((b.crop_x, b.crop_y, b.crop_w, b.crop_h)),
    };
    let rect = |r: crate::config::Rect| (r.crop_x, r.crop_y, r.crop_w, r.crop_h);
    let mut all = vec![base];
    for l in &cfg.layouts {
        let base = &all[0];
        all.push(LayoutRects {
            name: l.name.clone(),
            timer: rect(l.timer),
            splits: base.splits.map(|d| l.splits.map(rect).unwrap_or(d)),
            counter: base
                .counter
                .map(|d| l.attempts_counter.map(rect).unwrap_or(d)),
            sob: base.sob.map(|d| l.lifetime_sob.map(rect).unwrap_or(d)),
        });
    }
    all
}

/// One `Regions` per layout, all relative to a single union crop that covers
/// every layout — ffmpeg delivers that union once per frame.
pub fn regions(cfg: &Config) -> Vec<Regions> {
    let layouts = layout_rects(cfg);
    let rects: Vec<R> = layouts
        .iter()
        .flat_map(|l| {
            std::iter::once(l.timer)
                .chain(l.splits)
                .chain(l.counter)
                .chain(l.sob)
        })
        .collect();
    // Pad the union by the drift-search margin plus one grid step (clamped to
    // the canvas) so offset probes, and the fine correction that follows a
    // grid lock, stay inside the decoded frame.
    let pad = cfg.layout_search.drift_px + cfg.layout_search.step_px;
    let (cw, chh) = (cfg.stream.canvas_w, cfg.stream.canvas_h);
    let ux = rects.iter().map(|r| r.0).min().unwrap().saturating_sub(pad);
    let uy = rects.iter().map(|r| r.1).min().unwrap().saturating_sub(pad);
    let uw = (rects.iter().map(|r| r.0 + r.2).max().unwrap() + pad).min(cw) - ux;
    let uh = (rects.iter().map(|r| r.1 + r.3).max().unwrap() + pad).min(chh) - uy;
    let rel = |r: R| (r.0 - ux, r.1 - uy, r.2, r.3);
    layouts
        .iter()
        .map(|l| Regions {
            union: (ux, uy, uw, uh),
            timer: rel(l.timer),
            splits: l.splits.map(rel),
            counter: l.counter.map(rel),
            sob: l.sob.map(rel),
        })
        .collect()
}

/// Names of the configured layouts, index-aligned with `regions()`.
pub fn layout_names(cfg: &Config) -> Vec<String> {
    layout_rects(cfg).into_iter().map(|l| l.name).collect()
}

/// Luma grayscale, as ffmpeg's "gray" output would be: LiveSplit's blue
/// highlight row stays dark, so the splits column and the pane analysis
/// read white-on-blue text.
fn to_luma(rgb: &RgbImage) -> GrayImage {
    image::imageops::grayscale(rgb)
}

/// Brightest-channel grayscale for the timer, counter and Sum of Best: a red
/// "behind pace" timer is pure red, which luma turns into a dim ~76/255 that
/// erodes glyphs (a 7 reading as 1) or drops under the threshold entirely.
/// The brightest channel keeps every LiveSplit timer colour at full strength.
fn to_bright(rgb: &RgbImage) -> GrayImage {
    let (w, h) = rgb.dimensions();
    GrayImage::from_fn(w, h, |x, y| {
        let p = rgb.get_pixel(x, y).0;
        Luma([p[0].max(p[1]).max(p[2])])
    })
}

/// Did anything inside `rect` change between two frames? Compression noise
/// nudges pixels by a few levels; a digit changing moves hundreds of pixels
/// by a lot. Counts pixels that moved more than 30 levels and calls the
/// region changed once they exceed 0.1% of its area (at least 20 pixels).
/// OCR is the expensive step of a frame: the tesseract CLI engine pays
/// ~50-150ms of process startup per call, and even the in-process engine
/// (`leptess-ocr`, what `ocr.engine = "auto"` picks when compiled in) costs
/// far more than this pixel diff. OCR-ing a crop that is pixel-for-pixel
/// the same as the last one is the most expensive way to learn nothing.
fn region_changed(prev: &GrayImage, cur: &GrayImage, (x, y, w, h): R) -> bool {
    if prev.dimensions() != cur.dimensions() {
        return true;
    }
    let limit = ((w as usize * h as usize) / 1000).max(20);
    let mut moved = 0usize;
    for yy in y..y + h {
        for xx in x..x + w {
            let a = prev.get_pixel(xx, yy).0[0] as i16;
            let b = cur.get_pixel(xx, yy).0[0] as i16;
            if (a - b).abs() > 30 {
                moved += 1;
                if moved > limit {
                    return true;
                }
            }
        }
    }
    false
}

/// One rectangle moved by a pixel offset, or None if it would leave the union.
/// A processed crop (ink black on white) cut short of the pane's right
/// border: the counter and the reference rows sit against the pane's edge,
/// and a crop wide enough to keep their last digit through a few pixels of
/// window drift reaches the border line and the game beyond it, which
/// tesseract reads as a trailing "1". Columns inked over most of the crop's
/// height, contiguous from the right edge inwards, are that border (and its
/// anti-aliased shadow); the crop ends where they begin. A crop that is all
/// border, or has none, is returned as it is.
fn trim_at_border(proc: &GrayImage) -> GrayImage {
    let (w, h) = proc.dimensions();
    if w < 4 || h == 0 {
        return proc.clone();
    }
    let ink = |x: u32| (0..h).filter(|&y| proc.get_pixel(x, y).0[0] == 0).count() as u32;
    let mut end = w;
    // Bright game pixels past the border threshold to ink too, so the run
    // may start at the very edge; a real digit column is never inked over
    // more than ~70% of a crop that has margins above and below it.
    while end > 0 && ink(end - 1) * 100 > h * 80 {
        end -= 1;
    }
    if end == w {
        return proc.clone();
    }
    // The border's anti-aliased inner edge, then a pixel of white margin so
    // the last digit does not touch the crop edge.
    while end > 0 && ink(end - 1) * 100 > h * 55 {
        end -= 1;
    }
    let end = end.saturating_sub(1).max(1);
    if end * 4 < w {
        return proc.clone(); // hardly anything left: not a border after all
    }
    image::imageops::crop_imm(proc, 0, 0, end, h).to_image()
}

/// Is this a split worth recording? `Ok(Some(name))` with the act's name,
/// `Ok(None)` for an act that is never taken from the column (the final
/// act: its split IS the finish, written by the finish handler; the column
/// can only offer a misread of the comparison row for it, which would pass
/// every bound and become an impossible gold), `Err(why)` for a value that
/// fails a plausibility check:
/// - a split far below the act's configured boundary is a misread column
///   (wrong row, wrong pane), not a segment nobody has ever run: an act
///   cannot end before 90% of the previous act's (PB-padded) boundary, the
///   first act before 60% of its own;
/// - a split happened in the past: it cannot be later than the timer;
/// - it must come after the previous act's split.
fn vet_split(
    acts: &[(String, Option<i64>)],
    existing: &[crate::splits::RecordedSplit],
    idx: usize,
    cum: i64,
    now: Option<i64>,
) -> Result<Option<String>, String> {
    if existing.iter().any(|s| s.act_index == idx) {
        return Ok(None);
    }
    if idx + 1 == acts.len() {
        return Ok(None);
    }
    let act_name = acts
        .get(idx)
        .map(|a| a.0.clone())
        .unwrap_or_else(|| format!("Act {}", idx + 1));
    let floor = match idx {
        0 => acts.first().and_then(|a| a.1).map(|end| end * 6 / 10),
        k => acts.get(k - 1).and_then(|a| a.1).map(|end| end * 9 / 10),
    };
    if let Some(floor) = floor.filter(|&f| cum < f) {
        return Err(format!(
            "{act_name} at {} (below {} — misread column?)",
            format_ms(cum),
            format_ms(floor)
        ));
    }
    if let Some(now) = now.filter(|&n| cum > n + 5_000) {
        return Err(format!(
            "{act_name} at {} while the timer reads {}",
            format_ms(cum),
            format_ms(now)
        ));
    }
    let prev_cum = existing
        .iter()
        .filter(|s| s.act_index < idx)
        .map(|s| s.cumulative_ms)
        .max();
    if let Some(p) = prev_cum.filter(|&p| cum <= p) {
        return Err(format!(
            "{act_name} at {} is not after the previous act ({})",
            format_ms(cum),
            format_ms(p)
        ));
    }
    Ok(Some(act_name))
}

/// The component-wise median of a few points (at least one).
fn median_point(pts: &[(i32, i32)]) -> (i32, i32) {
    let mut xs: Vec<i32> = pts.iter().map(|p| p.0).collect();
    let mut ys: Vec<i32> = pts.iter().map(|p| p.1).collect();
    xs.sort_unstable();
    ys.sort_unstable();
    (xs[xs.len() / 2], ys[ys.len() / 2])
}

fn move_rect(r: R, dx: i32, dy: i32, uw: u32, uh: u32) -> Option<R> {
    let x = r.0 as i64 + dx as i64;
    let y = r.1 as i64 + dy as i64;
    let inside = x >= 0 && y >= 0 && x + r.2 as i64 <= uw as i64 && y + r.3 as i64 <= uh as i64;
    inside.then_some((x as u32, y as u32, r.2, r.3))
}

/// Can this reading anchor a drift measurement? The narrow "1" glyph ends
/// ~9px short of the other digits, so a reading whose last real digit is a
/// 1 is skipped — and tesseract likes to append a phantom third fraction
/// digit ("1:00.815"), which would otherwise hide that trailing 1.
fn drift_measurable(text: &str) -> bool {
    match text.rsplit_once('.') {
        Some((_, frac)) => frac.len() == 2 && !frac.ends_with('1'),
        None => !text.ends_with('1'),
    }
}

/// Every rectangle of a layout moved by a pixel offset (the LiveSplit window
/// nudged), or None if any of them would leave the union crop.
fn shifted(reg: &Regions, (dx, dy): (i32, i32)) -> Option<Regions> {
    let (_, _, uw, uh) = reg.union;
    let sh = |r: R| -> Option<R> {
        let x = r.0 as i64 + dx as i64;
        let y = r.1 as i64 + dy as i64;
        let inside = x >= 0 && y >= 0 && x + r.2 as i64 <= uw as i64 && y + r.3 as i64 <= uh as i64;
        inside.then_some((x as u32, y as u32, r.2, r.3))
    };
    let opt = |r: Option<R>| -> Option<Option<R>> {
        match r {
            Some(r) => sh(r).map(Some),
            None => Some(None),
        }
    };
    Some(Regions {
        union: reg.union,
        timer: sh(reg.timer)?,
        splits: opt(reg.splits)?,
        counter: opt(reg.counter)?,
        sob: opt(reg.sob)?,
    })
}

/// Offsets to probe around each layout, nearest first, origin excluded.
fn drift_offsets(cfg: &crate::config::LayoutSearchCfg) -> Vec<(i32, i32)> {
    let max = cfg.drift_px as i32;
    let step = cfg.step_px.max(1) as i32;
    let axis: Vec<i32> = (-(max / step)..=(max / step)).map(|k| k * step).collect();
    let mut offs: Vec<(i32, i32)> = axis
        .iter()
        .flat_map(|&dx| axis.iter().map(move |&dy| (dx, dy)))
        .filter(|&o| o != (0, 0))
        .collect();
    offs.sort_by_key(|&(dx, dy)| (dx.abs().max(dy.abs()), dx * dx + dy * dy));
    offs
}

/// Extent of the digit ink inside a processed (ink = black) timer crop, in
/// un-upscaled crop pixels (see `ink_extent`). LiveSplit right-aligns the
/// timer, so the ink's right edge and vertical centre (`cy`) stay put while
/// the window does; a consistent shift of them means the window moved.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Ink {
    left: i32,
    right: i32,
    top: i32,
    bottom: i32,
}

impl Ink {
    fn cy(&self) -> i32 {
        (self.top + self.bottom) / 2
    }

    /// Digits against the crop boundary: the position is wrong even when
    /// the text parses (a "10:05" reading as "0:05", the top third of every
    /// glyph missing). Such a crop must never be locked or trusted.
    fn clipped(&self, crop_w: u32, crop_h: u32) -> bool {
        self.left <= 1
            || self.top <= 1
            || self.right >= crop_w as i32 - 1
            || self.bottom >= crop_h as i32 - 2
    }

    /// Clipped at the left edge and at no other: the one clipping a read
    /// can survive whole. LiveSplit right-aligns the timer, so a glyph
    /// gained on the left (9:59 becoming 10:00) grows into that edge, and
    /// what is lost there is a leading digit or nothing: ten seconds at
    /// the least, which the run's clock sees. Ink against the right edge
    /// is the fraction going ("12:14" parses, and is within a second of
    /// 12:14.8), and against the top or bottom the crop has slipped off
    /// the row: neither is told apart from the truth by the value.
    fn clipped_left_only(&self, crop_w: u32, crop_h: u32) -> bool {
        self.left <= 1
            && self.top > 1
            && self.right < crop_w as i32 - 1
            && self.bottom < crop_h as i32 - 2
    }
}

/// A probe candidate's preprocessed (upscaled, thresholded) crop, built on
/// first use. The probe used to build it, and its PNG, for every candidate
/// of every probe frame (about 17 a frame), though only tesseract (the PNG)
/// and the ink measure of a reading that parsed (the image) ever look at it;
/// cnn, the geometry-free reader and the glyph reader take the raw crop.
/// (2026-12-16, review of the 1.0-1.4 s probe frame.) What it builds is
/// exactly what was built before, from the same crop and settings, so every
/// reading and ink measure is unchanged; only the candidates that need
/// neither skip the work.
struct LazyProc<'a> {
    crop: &'a GrayImage,
    pre: &'a ocr::PreprocessCfg,
    proc: std::cell::OnceCell<GrayImage>,
}

impl<'a> LazyProc<'a> {
    fn new(crop: &'a GrayImage, pre: &'a ocr::PreprocessCfg) -> Self {
        Self {
            crop,
            pre,
            proc: std::cell::OnceCell::new(),
        }
    }

    fn get(&self) -> &GrayImage {
        self.proc
            .get_or_init(|| ocr::preprocess(self.crop, self.pre))
    }

    fn png(&self) -> Result<Vec<u8>> {
        ocr::to_png(self.get())
    }
}

#[cfg(test)]
fn ink_anchor(proc: &GrayImage, bbox: Option<R>, upscale: u32) -> Option<(i32, i32)> {
    ink_extent(proc, bbox.map(|b| b.0), upscale).map(|e| (e.right, e.cy()))
}

/// Border-aware ink extent. Columns from the first full-height column on
/// (the pane border) are ignored, and the border's anti-aliased inner edge
/// is walked over, since counting it as digits moved the right edge from
/// frame to frame. The vertical extent is the digit band: the run of
/// consecutive inked rows (bridging at most one source pixel) with the most
/// ink, bands too thin to be digits (separator lines) dropped unless nothing
/// else remains, so a line or the row of text under the timer cannot stretch
/// the extent to the crop edge. The horizontal extent comes from that band's
/// columns alone. `text_left` is where the reader found the text (the left
/// edge of tesseract's word box or of the glyph reader's leftmost glyph) and
/// only starts the search; the reader's box is NOT used as the extent, since
/// tesseract's folds the border in and spans the whole crop height.
fn ink_extent(proc: &GrayImage, text_left: Option<u32>, upscale: u32) -> Option<Ink> {
    let up = upscale.max(1);
    let (w, h) = proc.dimensions();
    let mut cols = vec![0u32; w as usize];
    for (x, _, p) in proc.enumerate_pixels() {
        if p.0[0] == 0 {
            cols[x as usize] += 1;
        }
    }
    let start = text_left.unwrap_or(0).min(w) as usize;
    let border = cols[start..]
        .iter()
        .position(|&c| c >= h * 95 / 100)
        .map(|i| start + i);
    // The border's anti-aliased inner edge — a few source pixels of
    // partial-height ink contiguous with it — is inked over more than half
    // the crop in some frames and less in others, as the stream's
    // compression renders it. Counted as digit columns when it is, the
    // ink's right edge moved by the edge's width from frame to frame,
    // enough to re-anchor the layout back and forth. Walk in over it: no
    // digit column is inked over half the crop where a digit ends the
    // timer (the small hundredths digits are about half as tall as the
    // crop's band).
    let end = border.map_or(w as usize, |b| {
        let mut e = b;
        while e > start && cols[e - 1] * 100 > h * 55 {
            e -= 1;
        }
        e.saturating_sub(up as usize)
    });
    let min = 3 * up;
    let digit_col = |x: usize| x >= start && x < end && cols[x] >= min && cols[x] <= h * 9 / 10;
    let n_digit_cols = (start..end).filter(|&x| digit_col(x)).count() as u32;
    if n_digit_cols == 0 {
        return None;
    }
    let mut rows = vec![0u32; h as usize];
    for (x, y, p) in proc.enumerate_pixels() {
        if p.0[0] == 0 && digit_col(x as usize) {
            rows[y as usize] += 1;
        }
    }
    // The crop holds more than digits: a separator line (a thin, full-width
    // band of ink) and the top of the text row under the timer poking in at
    // the bottom. Neither is part of the digits' extent — taking every inked
    // row would put "the digits" against the crop edge and read as clipped
    // whenever a neighbour is in view. So take the rows as bands of
    // consecutive inked rows (bridging gaps of a couple of source pixels),
    // drop bands too thin to be digits, and keep the one with the most ink:
    // the digits dwarf everything else in the crop.
    let inked = |y: usize| rows[y] >= min;
    let mut bands: Vec<(usize, usize, u64)> = Vec::new(); // (top, bottom, ink)
    let mut y = 0usize;
    while y < h as usize {
        if !inked(y) {
            y += 1;
            continue;
        }
        let top = y;
        // Digits are vertically solid (the colon's gap is covered by the
        // digits beside it), so a band only bridges a single source pixel:
        // any wider gap is the padding before a neighbouring component.
        let (mut ink, mut gap, mut bottom) = (0u64, 0usize, y);
        while y < h as usize && gap <= up as usize {
            if inked(y) {
                ink += rows[y] as u64;
                bottom = y;
                gap = 0;
            } else {
                gap += 1;
            }
            y += 1;
        }
        bands.push((top, bottom, ink));
    }
    let thin = 3 * up as usize; // a separator line: at most ~3 source pixels
    let (top_y, bottom_y, _) = bands
        .iter()
        .filter(|b| b.1 - b.0 + 1 > thin)
        .max_by_key(|b| b.2)
        .or_else(|| bands.iter().max_by_key(|b| b.2))
        .copied()?;
    // Horizontal extent from the digit band only, so text on another row
    // cannot widen it either.
    let mut band_cols = vec![0u32; w as usize];
    for (x, yy, p) in proc.enumerate_pixels() {
        let yy = yy as usize;
        if p.0[0] == 0 && yy >= top_y && yy <= bottom_y && digit_col(x as usize) {
            band_cols[x as usize] += 1;
        }
    }
    let band_min = up; // a digit's thinnest stroke, one source pixel
    let right = (start..end).rev().find(|&x| band_cols[x] >= band_min)? as f32;
    let left = (start..end).find(|&x| band_cols[x] >= band_min)? as f32;
    let top = top_y as f32;
    let bottom = bottom_y as f32;
    let up = up as f32;
    Some(Ink {
        left: (left / up).round() as i32,
        right: ((right + 1.0) / up).round() as i32,
        top: (top / up).round() as i32,
        bottom: ((bottom + 1.0) / up).round() as i32,
    })
}

/// Pane geometry measured from the frame itself, relative to the timer
/// rectangle's top-left corner: where the splits column and the attempt
/// counter really are. The streamer resizes the LiveSplit window between
/// days, which changes the row pitch — something no translation of the
/// configured rectangles can follow.
#[derive(Debug, Clone, Copy, PartialEq)]
struct PaneGeometry {
    /// Splits column: (dx, dy, w, h) from the timer's top-left.
    splits: (i32, i32, u32, u32),
    /// Attempt counter, same convention.
    counter: Option<(i32, i32, u32, u32)>,
    /// "Sum of Best" row's time, same convention.
    sob: Option<(i32, i32, u32, u32)>,
    rows_read: usize,
    pitch: u32,
}

impl PaneGeometry {
    /// A timer-relative rectangle in union coordinates, or None when it would
    /// fall outside the decoded crop.
    fn place_rect(regs: &Regions, (dx, dy, w, h): (i32, i32, u32, u32)) -> Option<R> {
        let (_, _, uw, uh) = regs.union;
        let x = regs.timer.0 as i64 + dx as i64;
        let y = regs.timer.1 as i64 + dy as i64;
        let inside = x >= 0 && y >= 0 && x + w as i64 <= uw as i64 && y + h as i64 <= uh as i64;
        inside.then_some((x as u32, y as u32, w, h))
    }

    /// Whether two measurements place the same pane: the row pitch within
    /// 2 px, the column's right edge and the block's top within 6 px. The
    /// column's left edge and width are left out on purpose: they follow the
    /// widest row that was read, and the widest row ("11:39.2", the last
    /// act's) is unreadable while it is the current one, so on one and the
    /// same pane they swing by some 20 px between a run and idle. The block's
    /// height is pitch times acts and follows the pitch; the Sum of Best row
    /// does not count, its label is read or missed frame by frame.
    fn same_pane(&self, other: &PaneGeometry) -> bool {
        let right = |s: (i32, i32, u32, u32)| s.0 as i64 + s.2 as i64;
        (self.pitch as i64 - other.pitch as i64).abs() <= 2
            && (right(self.splits) - right(other.splits)).abs() <= 6
            && (self.splits.1 - other.splits.1).abs() <= 6
    }

    /// The same pane, with the counter found in both within 6 px or in
    /// neither.
    fn agrees(&self, other: &PaneGeometry) -> bool {
        self.same_pane(other)
            && match (self.counter, other.counter) {
                (Some(a), Some(b)) => {
                    (a.0 - b.0).abs() <= 6
                        && (a.1 - b.1).abs() <= 6
                        && (a.2 as i64 - b.2 as i64).abs() <= 6
                }
                (None, None) => true,
                _ => false,
            }
    }

    /// A measurement that did not find the attempt counter describes the
    /// pane incompletely — the frame was cropped, covered or mid-transition
    /// — and is re-measured on a short cadence until one finds it.
    fn provisional(&self) -> bool {
        self.counter.is_none()
    }

    /// Rebuild `regs`' splits/counter rectangles from the geometry (union
    /// coordinates, clamped to the union).
    fn apply(&self, regs: &mut Regions) {
        let snapshot = regs.clone();
        let place = |r: (i32, i32, u32, u32)| Self::place_rect(&snapshot, r);
        if let Some(r) = place(self.splits) {
            regs.splits = Some(r);
        }
        if let Some(r) = self.counter.and_then(place) {
            regs.counter = Some(r);
        }
        if let Some(r) = self.sob.and_then(place) {
            regs.sob = Some(r);
        }
    }
}

/// What a labelled time on the layout means. LiveSplit panes carry a row of
/// reference times under the timer — the streamer's own record-keeping, which
/// is more authoritative than anything in our config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    /// "Sum of Best Segments".
    SumOfBest,
    /// The current season/year's best, labelled with a year ("2026: 11:35.1").
    SeasonBest,
    /// "PB:" — the lifetime personal best.
    LifetimePb,
    /// "WR is 11:32.183 by ..." — the world record.
    WorldRecord,
}

impl RefKind {
    fn setting_key(self) -> &'static str {
        match self {
            RefKind::SumOfBest => "ls_sob_ms",
            RefKind::SeasonBest => "ls_season_best_ms",
            RefKind::LifetimePb => "ls_pb_ms",
            RefKind::WorldRecord => "ls_wr_ms",
        }
    }

    fn describe(self) -> &'static str {
        match self {
            RefKind::SumOfBest => "sum of best",
            RefKind::SeasonBest => "season best",
            RefKind::LifetimePb => "lifetime PB",
            RefKind::WorldRecord => "world record",
        }
    }

    /// Classify a row's label text (lowercased words joined by spaces).
    fn classify(label: &str) -> Option<Self> {
        if label.contains("sob")
            || (label.contains("best") && (label.contains("sum") || label.contains("segment")))
        {
            return Some(RefKind::SumOfBest);
        }
        if label.contains("wr") || label.contains("world record") {
            return Some(RefKind::WorldRecord);
        }
        if label.contains("pb") || label.contains("personal") {
            return Some(RefKind::LifetimePb);
        }
        // A bare year ("2026:") is how this streamer labels the season best.
        if label.split_whitespace().any(|w| {
            let w = w.trim_end_matches(':');
            w.len() == 4 && w.chars().all(|c| c.is_ascii_digit()) && w.starts_with("20")
        }) || label.contains("season")
        {
            return Some(RefKind::SeasonBest);
        }
        None
    }
}

/// A rectangle relative to the timer's top-left: (dx, dy, w, h).
type RelRect = (i32, i32, u32, u32);

/// What the pane says about itself: the game it is timing and the reference
/// times printed under the timer. Read at every layout lock and again every
/// 60 s while locked, so a misread title or a beaten reference is picked up
/// without waiting for a relock.
#[derive(Debug, Clone, Default)]
struct PaneReadings {
    /// Title row text ("Ninja Gaiden (NES)") and the category under it.
    game: Option<String>,
    category: Option<String>,
    /// Labelled reference times, with the rectangle each was read from
    /// (relative to the timer, like `PaneGeometry`) so they can be re-read.
    refs: Vec<(RefKind, i64, RelRect)>,
}

/// Read the pane's own words: the game title above the split rows
/// (`board::title_lines`, shared with the board reader so the two agree on
/// the pane's name), and the labelled reference times below the timer. A
/// line may hold several label/value pairs ("Today: 11:48.8  2026: 11:35.1
/// PB: 11:33.9"), so each time takes the words between it and the previous
/// time on its line. `splits_top` (1x) is where the split rows begin;
/// nothing at or below it is a title line.
fn pane_readings(
    words: &[ocr::Word],
    letters: &[ocr::Word],
    scale: u32,
    timer: R,
    splits_top: i64,
) -> PaneReadings {
    let sc = scale.max(1);
    let band_x0 = timer.0.saturating_sub(timer.2) as i64;
    let band_x1 = (timer.0 + timer.2 * 2) as i64;
    let scaled = |w: &ocr::Word| -> (R, String) {
        (
            (w.x / sc, w.y / sc, w.w.max(1) / sc, w.h.max(1) / sc),
            w.text.trim().to_string(),
        )
    };
    let in_band = |r: &R| (r.0 + r.2) as i64 > band_x0 && (r.0 as i64) < band_x1;

    // Below the timer: every word from either pass (a time is trustworthy at
    // low confidence; a stray glyph merged in drags tesseract's score down).
    let below: Vec<(R, String)> = letters
        .iter()
        .chain(words.iter())
        .filter(|w| w.conf >= 10.0 && !w.text.trim().is_empty())
        .map(scaled)
        .filter(|(r, _)| {
            r.1 as i64 >= (timer.1 + timer.3) as i64 - 4 && in_band(r) && r.3 < timer.3
        })
        .collect();
    // Both passes see the same words; keep one box per position.
    let mut seen: Vec<R> = Vec::new();
    let below: Vec<(R, String)> = below
        .into_iter()
        .filter(|(r, _)| {
            let dup = seen.iter().any(|s| {
                (s.0 as i64 - r.0 as i64).abs() <= 4 && (s.1 as i64 - r.1 as i64).abs() <= 4
            });
            if !dup {
                seen.push(*r);
            }
            !dup
        })
        .collect();

    let mut refs = Vec::new();
    for line in board::into_lines(below) {
        let mut label = String::new();
        for (r, text) in line {
            match parse_time(text.trim_end_matches('.')).filter(|_| time_shaped(&text)) {
                Some(ms) => {
                    if let Some(kind) = RefKind::classify(&label) {
                        refs.push((
                            kind,
                            ms,
                            (
                                (r.0 as i64 - 14 - timer.0 as i64) as i32,
                                (r.1 as i64 - 8 - timer.1 as i64) as i32,
                                r.2 + 28,
                                r.3 + 16,
                            ),
                        ));
                    }
                    label.clear();
                }
                None => {
                    if !label.is_empty() {
                        label.push(' ');
                    }
                    label.push_str(&text.to_lowercase());
                }
            }
        }
    }
    // Keep the first reading of each kind (leftmost on the topmost line).
    refs.dedup_by_key(|(k, _, _)| *k);

    // Above the split rows: the title lines.
    let (game, category) = board::title_lines(letters, scale, timer, splits_top);
    PaneReadings {
        game,
        category,
        refs,
    }
}

/// Derive the pane geometry from the split rows visible above the timer:
/// time-shaped words grouped into rows, the right-aligned column that at
/// least two of them share (LiveSplit's cumulative column, which must read
/// as one: uniform format, never decreasing), median row pitch. The column
/// block spans `acts` rows
/// up from the last act's row: the lowest row read, unless that sits more
/// than a row and a half above the timer, in which case the anchor moves
/// down by whole rows (the rows beneath went unread). The column gets two
/// digits of headroom on the left. A bare integer above the block is the
/// attempt counter. Below the timer, a time whose row label (from the
/// `letters` pass) says "Sum of Best" is the SoB row. None when fewer than
/// two rows read or the pitch is implausible.
fn pane_geometry(
    words: &[ocr::Word],
    letters: &[ocr::Word],
    scale: u32,
    timer: R,
    acts: u32,
) -> Option<PaneGeometry> {
    let sc = scale.max(1);
    let band_x0 = timer.0.saturating_sub(timer.2 / 2) as i64;
    let band_x1 = (timer.0 + timer.2 + timer.2 / 2) as i64;
    let boxes: Vec<(R, &ocr::Word)> = words
        .iter()
        .filter(|w| w.conf >= 30.0)
        .map(|w| ((w.x / sc, w.y / sc, w.w.max(1) / sc, w.h.max(1) / sc), w))
        .collect();
    let cy = |r: R| r.1 as i64 + r.3 as i64 / 2;
    let mut above: Vec<(R, &ocr::Word)> = boxes
        .iter()
        .filter(|(r, w)| {
            time_shaped(&w.text)
                && r.1 + r.3 <= timer.1 + 4
                && (r.0 + r.2) as i64 > band_x0
                && (r.0 as i64) < band_x1
                && r.3 >= 10
                && r.3 < timer.3
        })
        .map(|(r, w)| (*r, *w))
        .collect();
    // The timer's own digits reach above its crop when the crop rests low,
    // and the highlighted row's cells merge into one tall box: both stand
    // far taller than a split row. Drop boxes over 1.6x the median height.
    let mut heights: Vec<u32> = above.iter().map(|(r, _)| r.3).collect();
    heights.sort_unstable();
    if let Some(&med) = heights.get(heights.len() / 2) {
        above.retain(|(r, _)| r.3 as u64 * 10 <= med as u64 * 16);
    }
    above.sort_by_key(|(r, _)| cy(*r));
    let mut rows: Vec<Vec<(R, &ocr::Word)>> = Vec::new();
    for (r, w) in above {
        match rows.last_mut() {
            Some(row) if (cy(row[0].0) - cy(r)).abs() <= (r.3 as i64 / 2).max(4) => {
                row.push((r, w))
            }
            _ => rows.push(vec![(r, w)]),
        }
    }
    if rows.len() < 2 {
        return None;
    }
    // The cumulative column is right-aligned, so its right edge is the
    // rightmost edge that at least two words share (within 12 px); a lone
    // word further right — a merged cell, a stray read — is not a column.
    // The column's cells are the words on that edge, one per row at most; a
    // row whose cell went unread (highlighted, blank) has none and stays out
    // of the checks below, and a row where only the segment time was read
    // cannot widen the column leftwards.
    fn edge(r: &R) -> i64 {
        (r.0 + r.2) as i64
    }
    /// The row's cell on the column's right edge, if one was read.
    fn cell_of<'a>(row: &[(R, &'a ocr::Word)], right_edge: i64) -> Option<(R, &'a ocr::Word)> {
        row.iter()
            .filter(|(r, _)| edge(r) <= right_edge && right_edge - edge(r) <= 12)
            .max_by_key(|(r, _)| edge(r))
            .copied()
    }
    let mut edges: Vec<i64> = rows.iter().flatten().map(|(r, _)| edge(r)).collect();
    edges.sort_unstable_by(|a, b| b.cmp(a));
    let right_edge = edges
        .iter()
        .copied()
        .find(|&e| edges.iter().filter(|&&o| o <= e && e - o <= 12).count() >= 2)?;
    let col_words: Vec<(R, &ocr::Word)> = rows
        .iter()
        .filter_map(|row| cell_of(row, right_edge))
        .collect();
    if col_words.len() < 2 {
        return None;
    }
    // LiveSplit formats its time columns uniformly. The delta column has its
    // own accuracy and is left out: it shows tenths of a second with no
    // colon ("0.2"; the digits whitelist drops its sign), where a time in a
    // column has minutes. So a cell with no fraction on a row where a
    // colon-bearing time has one, or a column with fractions on some rows
    // and not others, is clipped or misread, not a pane. On one opening
    // scene the pane was drawn larger than the crop and the cumulative
    // column survived as "0:4", "2:4", "11:3" beside the full segment
    // column; those still parse as times, and the geometry taken from them
    // (wrong pitch, no counter) held for a whole day. Say nothing here and
    // let a later frame describe the pane.
    let column_fraction = |w: &ocr::Word| w.text.contains(':') && has_fraction(&w.text);
    let right_clipped = rows.iter().any(|row| {
        cell_of(row, right_edge).is_some_and(|(_, cell)| {
            !has_fraction(&cell.text) && row.iter().any(|(_, w)| column_fraction(w))
        })
    });
    if right_clipped {
        return None;
    }
    let fractions = col_words
        .iter()
        .filter(|(_, w)| has_fraction(&w.text))
        .count();
    if fractions != 0 && fractions != col_words.len() {
        return None;
    }
    // The cumulative column never decreases down the pane: comparison times
    // are running totals, and a run's own totals replace them from the top.
    // A column that dips is the segment column (0:47.3, 1:53.5, 1:22.9 …)
    // standing in for a cumulative column that was cropped off the frame —
    // what the opening scene showed, with its clipped right column reading
    // as nothing at all.
    let values: Vec<i64> = col_words
        .iter()
        .filter_map(|(_, w)| parse_time(w.text.trim().trim_end_matches('.')))
        .collect();
    if values.windows(2).any(|p| p[1] < p[0]) {
        return None;
    }
    let row_cy: Vec<i64> = rows.iter().map(|row| cy(row[0].0)).collect();
    let mut gaps: Vec<i64> = row_cy.windows(2).map(|w| w[1] - w[0]).collect();
    gaps.sort_unstable();
    let pitch = gaps[gaps.len() / 2];
    if !(24..=80).contains(&pitch) {
        return None;
    }
    let aligned: Vec<R> = col_words.iter().map(|(r, _)| *r).collect();
    // Room for one more digit on the left than the widest value read: the
    // rows read at lock time may all be sub-10-minute, and "11:35.1" is a
    // digit wider than "8:38.6" — clipped, it reads as "1:35.1".
    // Two digits of headroom: sparse-mode OCR drops a glyph that touches the
    // crop edge, and the rows read at lock time may all be narrower than the
    // widest value the column will show.
    let digit_w = aligned.iter().map(|r| r.2 / 6).max().unwrap_or(12) as i64;
    let left = aligned.iter().map(|r| r.0).min()? as i64 - 8 - 2 * digit_w;
    let right = right_edge + 8;
    // The last act's row sits directly above the timer. If the lowest row
    // that was read is more than a row and a half above the timer crop, the
    // rows below it went unread (highlighted row, a blank comparison) and
    // the block must be anchored lower — otherwise every act reads the row
    // above it and the golds fill with impossible segments.
    let mut last_cy = *row_cy.last()?;
    while timer.1 as i64 - last_cy > pitch * 3 / 2 {
        last_cy += pitch;
    }
    let bottom = last_cy + pitch / 2;
    let top = bottom - pitch * acts.max(1) as i64;
    let splits = (
        (left - timer.0 as i64) as i32,
        (top - timer.1 as i64) as i32,
        (right - left).max(1) as u32,
        (bottom - top) as u32,
    );
    let counter = boxes
        .iter()
        .filter(|(r, w)| {
            let t = w.text.trim();
            t.len() >= 3
                && t.chars().all(|c| c.is_ascii_digit())
                && (r.1 + r.3) as i64 <= top + 4
                && (r.0 + r.2) as i64 > band_x0
                && (r.0 as i64) < band_x1
                && r.3 < timer.3
        })
        .map(|(r, _)| *r)
        .max_by_key(|r| r.1)
        .map(|r| {
            // Right-aligned number: generous headroom on the left so a
            // leading digit never sits on the crop edge (96621 -> 6621),
            // and as much on the right so a few pixels of window drift
            // under the re-anchor threshold cannot cut the last digit
            // (96410 -> 9641, for a whole afternoon). The pane's border,
            // which that headroom reaches, is trimmed off before OCR
            // (`trim_at_border`).
            (
                r.0 as i64 - 30 - timer.0 as i64,
                r.1 as i64 - 6 - timer.1 as i64,
                r.2 as i64 + 60,
                r.3 as i64 + 12,
            )
        })
        .map(|(dx, dy, w, h)| (dx as i32, dy as i32, w as u32, h as u32));

    // Rows below the timer: label each time with the letter words on its
    // line to the left; the one that reads "Sum of Best" is the SoB.
    let labels: Vec<(R, &ocr::Word)> = letters
        .iter()
        .filter(|w| w.conf >= 30.0 && !time_shaped(&w.text))
        .map(|w| ((w.x / sc, w.y / sc, w.w.max(1) / sc, w.h.max(1) / sc), w))
        .collect();
    // Times below the timer may come from either pass: a shape that parses
    // as a time is trustworthy even at low confidence (a stray glyph merged
    // into the word drags tesseract's score down).
    let below_src: Vec<(R, &ocr::Word)> = words
        .iter()
        .chain(letters.iter())
        .filter(|w| w.conf >= 10.0 && time_shaped(&w.text))
        .map(|w| ((w.x / sc, w.y / sc, w.w.max(1) / sc, w.h.max(1) / sc), w))
        .collect();
    let below: Vec<(R, String)> = below_src
        .iter()
        .filter(|(r, _)| {
            r.1 as i64 >= (timer.1 + timer.3) as i64 - 4
                && (r.0 + r.2) as i64 > band_x0
                && (r.0 as i64) < band_x1
                && r.3 >= 10
                && r.3 < timer.3
        })
        .map(|(r, _)| {
            let label: String = labels
                .iter()
                .filter(|(b, _)| {
                    (cy(*b) - cy(*r)).abs() <= (r.3 as i64).max(6)
                        && (b.0 + b.2) as i64 <= r.0 as i64 + 4
                        && b.0 as i64 + 700 >= r.0 as i64
                })
                .map(|(_, w)| w.text.to_lowercase())
                .collect::<Vec<_>>()
                .join(" ");
            (*r, label)
        })
        .collect();
    if !letters.is_empty() {
        debug!(
            "pane rows below the timer: {:?}",
            below
                .iter()
                .map(|(r, l)| format!("y={} {l:?}", r.1))
                .collect::<Vec<_>>()
        );
    }
    let sob = below
        .iter()
        .find(|(_, label)| {
            (label.contains("best") && (label.contains("sum") || label.contains("segment")))
                || label.contains("sob")
        })
        .map(|(r, _)| {
            (
                (r.0 as i64 - 14 - timer.0 as i64) as i32,
                (r.1 as i64 - 8 - timer.1 as i64) as i32,
                r.2 + 28,
                r.3 + 16,
            )
        });
    Some(PaneGeometry {
        splits,
        counter,
        sob,
        rows_read: rows.len(),
        pitch: pitch as u32,
    })
}

/// Measure the pane from the current union crop: two sparse-text OCR passes
/// over the same 2x image, one with a digits whitelist (the split rows, the
/// counter, the times under the timer) and one unrestricted and best-effort
/// (the row labels and the title). Returns the geometry (`pane_geometry`,
/// None when it cannot be derived), the pane's own readings
/// (`pane_readings`) and the board (`board::read_board`: every row with
/// its name and cells, whatever game it belongs to).
/// The pane pass's upscale: the words `measure_pane` returns are in these
/// pixels, `PANE_UP` times the crop's.
pub(crate) const PANE_UP: u32 = 2;

/// How far, on either axis, a layout may sit from where its crops were
/// drawn and still compete for a lock. Re-anchors of a pane that moved run
/// to about 30 px; a layout explaining a timer beyond this is one whose
/// shifted crop landed on another layout's timer.
const DISPLACED_PX: i32 = 40;

/// The board probe: one OCR of the pane, read as a board against every
/// layout's timer rectangle, and the layout whose reading has the most rows
/// and classifies as a board-mode board. None where no layout's does, or
/// where the best reading has under three rows
/// (`layout_search.board_probe_min_rows`): the pane is one image and
/// every layout sees the same title, and `classify` takes a title alone as
/// enough to start a marathon — so a title cannot pick a layout, and the
/// first cut of this locked the race board to a layout whose timer sat
/// above every one of its rows. The rows pick the layout: they are read
/// only above the timer rectangle, so the rectangle that stands under them
/// is the one that reads them.
/// A configuration with one layout has nothing to pick, and the marathon
/// replay asks for one row: an Arcathlon board has no row at all until the
/// first game is finished (the reader finds rows by their times) and one
/// until the second is, and waiting for three took the board up as the
/// second game finished, with the first on it for minutes already and so
/// "finished before the bot looked" (`probe_takes`).
/// The pane binarises differently per theme: at his Ninja Gaiden pane's
/// `[splits] threshold` (150) the race board reads one to four rows a pass,
/// and at the 100 that reads the race board at ten, the Ninja Gaiden pane's
/// title reads as noise and the gate convicts its own board. So the probe
/// tries the configured threshold and then these, and the threshold that
/// found the board is what the pane pass reads at while the lock it granted
/// stands.
const BOARD_PROBE_THRESHOLDS: [u8; 1] = [100];

async fn probe_boards(
    ocr_engine: &mut OcrEngine,
    union_img: &GrayImage,
    regs: &[Regions],
    cfg: &Config,
    current: Option<&marathon::Marathon>,
    pre: &PreprocessCfg,
    at_ms: i64,
) -> Result<Option<(usize, Board, u8)>> {
    // Every threshold, and the best reading wins — by rows WITH NAMES first,
    // then rows: at 150 the race board gives eight rows off their time cells
    // with names the reader cannot make out, and a tracker that files rows
    // by name can do nothing with that; at 100 it gives ten, named. The
    // first threshold to clear three rows was taken at first, and it was 150.
    let score = |b: &Board| {
        (
            b.rows.iter().filter(|r| r.name.is_some()).count(),
            b.rows.len(),
        )
    };
    let mut best: Option<(usize, Board, u8)> = None;
    for threshold in std::iter::once(pre.threshold)
        .chain(BOARD_PROBE_THRESHOLDS.iter().copied())
        .filter(|t| *t == pre.threshold || !BOARD_PROBE_THRESHOLDS.contains(&pre.threshold))
    {
        if let Some((li, board)) = probe_boards_at(
            ocr_engine, union_img, regs, cfg, current, pre, threshold, at_ms,
        )
        .await?
        {
            if best
                .as_ref()
                .is_none_or(|(_, b, _)| score(&board) > score(b))
            {
                best = Some((li, board, threshold));
            }
        }
    }
    Ok(best)
}

#[allow(clippy::too_many_arguments)]
async fn probe_boards_at(
    ocr_engine: &mut OcrEngine,
    union_img: &GrayImage,
    regs: &[Regions],
    cfg: &Config,
    current: Option<&marathon::Marathon>,
    pre: &PreprocessCfg,
    threshold: u8,
    at_ms: i64,
) -> Result<Option<(usize, Board)>> {
    let pre2 = PreprocessCfg {
        upscale: PANE_UP,
        threshold,
        invert: pre.invert,
        auto_threshold: false,
    };
    let proc = ocr::preprocess(union_img, &pre2);
    debug!("pane pass at threshold {}", pre2.threshold);
    let png = ocr::to_png(&proc)?;
    let words = ocr_engine
        .recognize_words(&png, Some("0123456789:."), 11)
        .await?;
    let letters = ocr_engine
        .recognize_words(&png, None, 11)
        .await
        .unwrap_or_default();
    let mut best: Option<(usize, Board)> = None;
    for (li, r) in regs.iter().enumerate() {
        let board = board::read_board(&words, &letters, PANE_UP, r.timer);
        debug!(
            "board probe at {threshold}: layout {li} timer {:?}: {} rows, title {:?}, {}",
            r.timer,
            board.rows.len(),
            board.title,
            match marathon::classify_at(&board, cfg, current, at_ms) {
                marathon::Verdict::Board(a) => format!("board-mode {:?}", a.name),
                marathon::Verdict::Other => "other".to_string(),
                marathon::Verdict::Silent => "silent".to_string(),
            }
        );
        if !probe_takes(&board, cfg, current, at_ms) {
            continue;
        }
        if best
            .as_ref()
            .is_none_or(|(_, b)| board.rows.len() > b.rows.len())
        {
            best = Some((li, board));
        }
    }
    Ok(best)
}

/// Is this reading of the pane, against one layout's timer rectangle, a
/// board the probe may lock that layout on? One that classifies as a board
/// tracked by its rows and has the rows to say which layout it belongs to:
/// `layout_search.board_probe_min_rows`, three unless the configuration has
/// nothing to pick between and says so (see `probe_boards`).
fn probe_takes(
    board: &Board,
    cfg: &Config,
    current: Option<&marathon::Marathon>,
    at_ms: i64,
) -> bool {
    board.rows.len() >= cfg.layout_search.board_probe_min_rows as usize
        && matches!(
            marathon::classify_at(board, cfg, current, at_ms),
            marathon::Verdict::Board(_)
        )
}

/// The rectangle a layout's pane pass reads: its own crops' bounding box
/// with a small margin, inside the decoded union. The union is every
/// layout's crops together, and what lies in it beyond THIS pane — the
/// game screen's edge to the right, the sprites under the timer — bends
/// tesseract's page analysis over the whole image: read off the union, a
/// row's cumulative "2:01:07" came back "01:07" with the "2" filed in the
/// name column, and the same rows read clean off the pane alone.
pub(crate) fn pane_rect(regs: &Regions, union_w: u32, union_h: u32) -> R {
    const MARGIN: u32 = 12;
    // The header (the game's title and its category) sits above the
    // highest crop, and a measurement that places the rows one line low
    // pulls the top edge down with them: with the margin alone the title
    // was cut off for an hour on 2026-10-21 (the rows and counter still
    // read, the category line read as the title, nothing named the pane).
    // Room for a line of header above the crops, whatever the rows say.
    const HEADROOM: u32 = 36;
    let rects = std::iter::once(regs.timer)
        .chain(regs.splits)
        .chain(regs.counter)
        .chain(regs.sob);
    let (mut x0, mut y0, mut x1, mut y1) = (u32::MAX, u32::MAX, 0u32, 0u32);
    for r in rects {
        x0 = x0.min(r.0);
        y0 = y0.min(r.1);
        x1 = x1.max(r.0 + r.2);
        y1 = y1.max(r.1 + r.3);
    }
    let x0 = x0.saturating_sub(MARGIN);
    let y0 = y0.saturating_sub(MARGIN + HEADROOM);
    let x1 = (x1 + MARGIN).min(union_w);
    let y1 = (y1 + MARGIN).min(union_h);
    (
        x0,
        y0,
        x1.saturating_sub(x0).max(1),
        y1.saturating_sub(y0).max(1),
    )
}

/// The strip of the pane that holds its header alone, when the header is
/// worth reading a second time off that strip, in the union's pixels.
///
/// LiveSplit's title component is two lines, the game over the category,
/// with the attempt counter at the right of the second. So a counter the
/// pass placed says where the header starts: one line above it, and no
/// higher. `pane_rect` keeps more than that above the crops (a line of
/// headroom, for a measurement that sits low), and on a scene that draws
/// something there the page analysis bends over it. From 2026-12-14 he
/// ran Ninja Gaiden inside the marathon's scene, which sets a row of
/// sprites on the pane's top edge: the rows and the counter read as ever,
/// the header came back as nothing, as "al en", as "Rg ae", the gate held
/// the header against the board, and all but one run a day went
/// unrecorded. The same pixels with the sprites cropped off read
/// "Ninja Gaiden (NES)" ["Any%"] every time.
///
/// Asked for only when the first reading is in doubt: a word read above
/// where the header starts, or a header short of its two lines (`named`
/// false). A pane with nothing above it and both lines read costs no
/// second pass. The strip ends where the counter does: the counter is
/// right-aligned to the pane's edge, and that scene stands one more sprite
/// against the edge beside it, which read as "ae" and "ey" on the ends of
/// both lines. `counter` is the counter's rectangle (union pixels, 1x);
/// `letters` are the pass's words at `scale`.
fn header_strip(
    counter: Option<R>,
    pane: R,
    splits_top: i64,
    letters: &[ocr::Word],
    scale: u32,
    named: bool,
) -> Option<R> {
    let (counter_x, counter_top, counter_w, counter_h) = counter?;
    let counter_top = counter_top as i64;
    // The counter's rectangle is padded a few pixels past its digits.
    let right = (counter_x + counter_w).saturating_sub(6);
    // The title's line: its caps stand about half a counter rectangle
    // above the counter's top (13 px of 31 on both of his scenes), and
    // the pane's own edge a few pixels over that.
    let top = counter_top - (counter_h as i64 * 3 / 5).max(12);
    let sc = scale.max(1);
    let stray = letters
        .iter()
        .filter(|w| w.text.chars().any(char::is_alphanumeric))
        .any(|w| {
            let above = ((w.y + w.h) / sc) as i64 <= top;
            let beside = w.x / sc >= right && ((w.y + w.h) / sc) as i64 <= splits_top;
            above || beside
        });
    if named && !stray {
        return None;
    }
    let top = top.max(pane.1 as i64);
    let bottom = splits_top.min((pane.1 + pane.3) as i64);
    // Two lines of header or there is nothing to read.
    let right = right.min(pane.0 + pane.2);
    // From the counter leftward, not from the pane rectangle's own left
    // edge: that edge follows whichever layout's crops the probe locked,
    // and on 2026-12-14 it locked one whose crops begin 40 px inside the
    // pane ("ya Gaiden (NES)", three passes running). The header is
    // centred over a pane some 530 px wide that ends at the counter.
    let left = right.saturating_sub(520).min(pane.0);
    (bottom - top >= 24 && right > left + 40)
        .then(|| (left, top as u32, right - left, (bottom - top) as u32))
}

async fn measure_pane(
    ocr_engine: &mut OcrEngine,
    union_img: &GrayImage,
    pane: R,
    timer: R,
    acts: u32,
    pre: &PreprocessCfg,
) -> Result<(Option<PaneGeometry>, PaneReadings, Board, Vec<ocr::Word>)> {
    const UP: u32 = PANE_UP;
    let pre2 = PreprocessCfg {
        upscale: UP,
        threshold: pre.threshold,
        invert: pre.invert,
        auto_threshold: false,
    };
    // Only the pane (see `pane_rect`); the words come back in the union's
    // pixels, so everything downstream is as it was.
    let sub = image::imageops::crop_imm(union_img, pane.0, pane.1, pane.2, pane.3).to_image();
    let proc = ocr::preprocess(&sub, &pre2);
    debug!(
        "pane pass at threshold {} over {}x{} at {},{}",
        pre2.threshold, pane.2, pane.3, pane.0, pane.1
    );
    let png = ocr::to_png(&proc)?;
    let shift = |mut w: ocr::Word| {
        w.x += pane.0 * UP;
        w.y += pane.1 * UP;
        w
    };
    let words: Vec<ocr::Word> = ocr_engine
        .recognize_words(&png, Some("0123456789:."), 11)
        .await?
        .into_iter()
        .map(shift)
        .collect();
    // The letters pass reads the pane's own words: the row labels that name
    // each reference time, and the game title. One extra call per lock.
    let letters: Vec<ocr::Word> = ocr_engine
        .recognize_words(&png, None, 11)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(shift)
        .collect();
    // NG_DUMP_PANE=1 saves what this pass saw (debugging a layout).
    if std::env::var_os("NG_DUMP_PANE").is_some() {
        let _ = std::fs::create_dir_all("calibration");
        let _ = proc.save("calibration/pane.png");
        debug!(
            "pane words (2x px): {:?}",
            words
                .iter()
                .map(|w| format!("{}@{},{} {}x{}", w.text, w.x, w.y, w.w, w.h))
                .collect::<Vec<_>>()
        );
        debug!(
            "pane letters (2x px): {:?}",
            letters
                .iter()
                .map(|w| format!("{}@{},{}", w.text, w.x, w.y))
                .collect::<Vec<_>>()
        );
    }
    let geom = pane_geometry(&words, &letters, UP, timer, acts);
    let (mut board, spans) = board::read_board_spans(&words, &letters, UP, timer);
    if let Some(net) = crate::textnet::shadow() {
        crate::textnet::shadow_pass(net, union_img, &board, &spans);
    }
    if !board.rows.is_empty() {
        debug!(
            "board: {:?} [{:?}], counter {:?}, rows {:?}",
            board.title,
            board.subtitle,
            board.counter,
            board
                .rows
                .iter()
                .map(|r| format!("y={} {:?} {:?}", r.y, r.name, r.cells))
                .collect::<Vec<_>>()
        );
    }
    // Title lines sit above the split rows: above the geometry's block when
    // there is one, and above the first row the board reader found (the
    // block is anchored from the bottom over `acts` rows, so on a pane with
    // more rows than acts it starts too low and the rows above it would
    // pass for title lines). Without either, above the timer.
    // Only a row that looks like one may raise the boundary: a stray word
    // that happens to parse as a time (the digits pass emits fragments like
    // "4.6" over title text, at confidence 0) forms a one-cell, nameless
    // row, and letting that stand would push the title out of its own lines.
    let splits_top = [
        geom.map(|g| timer.1 as i64 + g.splits.1 as i64),
        board
            .rows
            .iter()
            .find(|r| r.cells.len() >= 2 || r.name.is_some())
            .map(|r| r.y),
    ]
    .into_iter()
    .flatten()
    .min()
    .unwrap_or(timer.1 as i64);
    let mut readings = pane_readings(&words, &letters, UP, timer, splits_top);
    // The header again, off its own strip, when something above the pane
    // got into the first reading of it (see `header_strip`).
    let counter = geom.and_then(|g| g.counter).and_then(|c| {
        let (x, y) = (timer.0 as i64 + c.0 as i64, timer.1 as i64 + c.1 as i64);
        (x >= 0 && y >= 0).then_some((x as u32, y as u32, c.2, c.3))
    });
    let named = board.title.is_some() && board.subtitle.is_some();
    if let Some(strip) = header_strip(counter, pane, splits_top, &letters, UP, named) {
        let sub =
            image::imageops::crop_imm(union_img, strip.0, strip.1, strip.2, strip.3).to_image();
        let png = ocr::to_png(&ocr::preprocess(&sub, &pre2))?;
        let again: Vec<ocr::Word> = ocr_engine
            .recognize_words(&png, None, 11)
            .await
            .unwrap_or_default()
            .into_iter()
            .map(|mut w| {
                w.x += strip.0 * UP;
                w.y += strip.1 * UP;
                w
            })
            .collect();
        if let (Some(title), sub) = board::title_lines(&again, UP, timer, splits_top) {
            let sub = sub.or(board.subtitle.take());
            debug!(
                "header re-read off its own strip at {},{} {}x{}: {:?} [{:?}] (the pane pass had {:?})",
                strip.0, strip.1, strip.2, strip.3, title, sub, board.title
            );
            readings.game = Some(title.clone());
            readings.category = sub.clone();
            board.title = Some(title);
            board.subtitle = sub;
        }
    }
    Ok((geom, readings, board, words))
}

/// Reference times the pane advertises, tracked until they are stable enough
/// to persist: two consecutive sightings for a new value, three to replace an
/// established one. Callers run `sane_reference` first, since these rows are
/// static text and a misread repeats identically. Once confirmed, a value is
/// the streamer's own record-keeping — better than anything in our config.
#[derive(Default)]
struct RefTracker {
    /// (kind, value, consecutive sightings).
    pending: Vec<(RefKind, i64, usize)>,
    /// What has been written to settings this run.
    recorded: Vec<(RefKind, i64)>,
}

impl RefTracker {
    /// Count one sighting; true when it is newly confirmed and differs from
    /// what is already stored. A first value needs two sightings; replacing
    /// an established one needs three, since these rows change rarely and a
    /// stuck misread would otherwise overwrite a good value.
    fn observe(&mut self, kind: RefKind, ms: i64) -> bool {
        match self.pending.iter_mut().find(|(k, _, _)| *k == kind) {
            Some(slot) if slot.1 == ms => slot.2 += 1,
            Some(slot) => *slot = (kind, ms, 1),
            None => self.pending.push((kind, ms, 1)),
        }
        let need = match self.get(kind) {
            Some(prev) if prev != ms => 3,
            _ => 2,
        };
        let confirmed = self
            .pending
            .iter()
            .any(|(k, v, n)| *k == kind && *v == ms && *n >= need);
        confirmed && !self.recorded.iter().any(|(k, v)| *k == kind && *v == ms)
    }

    fn mark(&mut self, kind: RefKind, ms: i64) {
        self.recorded.retain(|(k, _)| *k != kind);
        self.recorded.push((kind, ms));
    }

    fn get(&self, kind: RefKind) -> Option<i64> {
        self.recorded
            .iter()
            .find(|(k, _)| *k == kind)
            .map(|(_, v)| *v)
    }
}

/// Is this reference time believable? These rows are static text, so a
/// misread repeats identically on every re-read and "seen twice" proves
/// nothing on its own. The real evidence is that the four values stand in a
/// fixed order — world record <= lifetime PB <= season best, and a sum of
/// best segments is faster than any run that contains them — so each new
/// value is checked against the ones already confirmed.
fn sane_reference(kind: RefKind, ms: i64, refs: &RefTracker, cfg: &Config) -> bool {
    let floor = cfg.detection.min_final_ms.max(1);
    // A sum of best is faster than any completed run and may fall below the
    // "shortest plausible finish" floor as segments improve.
    let low = if kind == RefKind::SumOfBest {
        floor / 2
    } else {
        floor
    };
    if ms < low || ms > floor * 3 {
        return false;
    }
    let known = |k: RefKind| refs.get(k);
    let at_most = |other: Option<i64>| other.is_none_or(|o| ms <= o);
    let at_least = |other: Option<i64>| other.is_none_or(|o| ms >= o);
    match kind {
        // Faster than every real run, but not absurdly so.
        RefKind::SumOfBest => {
            let bound = known(RefKind::SeasonBest).or(known(RefKind::LifetimePb));
            at_most(bound) && bound.is_none_or(|b| ms >= b / 2)
        }
        RefKind::SeasonBest => at_least(known(RefKind::LifetimePb).or(known(RefKind::WorldRecord))),
        RefKind::LifetimePb => {
            at_least(known(RefKind::WorldRecord)) && at_most(known(RefKind::SeasonBest))
        }
        RefKind::WorldRecord => at_most(known(RefKind::LifetimePb).or(known(RefKind::SeasonBest))),
    }
}

/// Apply a freshly read pane: log the header when what it says changes,
/// and put the board to [`identity::Fingerprint`] to decide whether the
/// pane is still timing the game this deployment tracks.
///
/// The verdict used to come from the header alone and was off by default,
/// which is how a Big 20 broadcast of Die Hard came to be recorded as
/// Ninja Gaiden attempts 3138 and 3139. It now takes two of the board's
/// four signals (see `identity`), so it is safe enough to leave on, and
/// `game.require_title_match` survives as the strict setting.
///
/// The header is taken from the board the pane reader measured, and only
/// then from `readings`, which reads the same lines through the rectangle
/// the config describes. The two agree on his Ninja Gaiden layout and part
/// company on any other: replayed against the Big 20 broadcast, the
/// measured board read "Die Hard (NES)" on every pass while the configured
/// rectangle — anchored above where that pane's rows actually start — read
/// no header at all, and a signal that cannot see the header cannot use it.
/// Whether this frame's timer reading reaches the state machine: the pane is
/// the tracked game's, or a named target is standing, or the open run was
/// filed under one already — and never while a marathon board holds the
/// timer as its running total.
fn timer_feeds(
    identity_ok: bool,
    target: bool,
    run_named: bool,
    marathon: bool,
    board_lock: bool,
) -> bool {
    (identity_ok || target || run_named) && !marathon && !board_lock
}

/// What withholds this frame's timer from the state machine, named: `None`
/// exactly when `timer_feeds` says it feeds (a test holds the two to each
/// other). The first hold in force is named, the boards before the gate,
/// because a board withholds the timer whatever the gate says.
///
/// For the observation log's `held_by` and the "recording resumed" line.
/// On 2026-12-14 the gate resumed at 23:41:28 while an untracked event
/// board held the timer until 23:53:39; the obs log showed twelve minutes
/// of clean readings at phase IDLE and said nothing of why, and the board
/// log's counter went 97571 to 97575 over attempts nobody saw.
fn feed_hold(
    identity_ok: bool,
    target: bool,
    run_named: bool,
    marathon: bool,
    untracked: bool,
    board_lock: bool,
) -> Option<&'static str> {
    if marathon {
        Some("a marathon board")
    } else if untracked {
        Some("an event board")
    } else if board_lock {
        Some("the board lock")
    } else if !(identity_ok || target || run_named) {
        Some("the identity gate")
    } else {
        None
    }
}

/// The holds on the timer other than the gate, for the gate's own
/// "recording resumed" line: what will still withhold the timer once the
/// gate has let it through.
fn board_hold(marathon: bool, untracked: bool, board_lock: bool) -> Option<&'static str> {
    feed_hold(true, false, false, marathon, untracked, board_lock)
}

/// Header passes running that read as another game before a closing run
/// with nothing to file it under is dropped (`close_would_fabricate`'s
/// `foreign_pane`).
/// How often an unbroken stretch of probing says it is still going.
const PROBING_HEARTBEAT_MS: i64 = 10 * 60_000;

/// The minutes probing has gone on, when it is time to say so again. The
/// probe logs when it starts ("timer dark for 30 frames") and when it locks,
/// and nothing between: on a marathon day the log went quiet for hours
/// with no way to tell a bot that was searching from one that was stuck.
/// `since` is (when probing began, when it was last said), in stream time.
fn probing_heartbeat(since: &mut Option<(i64, i64)>, t: i64) -> Option<i64> {
    let (began, said) = since.get_or_insert((t, t));
    if t - *said < PROBING_HEARTBEAT_MS {
        return None;
    }
    *said = t;
    Some((t - *began) / 60_000)
}

/// Why the probe took one layout that fits the timer over the one it
/// found first, in the words of the log line: what actually separated the
/// two under the score (named, rows, tightness; tightness before rows on a
/// pane that names another game), or that the first was shunned.
/// `offered` is each fit's (layout, named, rows, pane area).
fn takeover_reason(
    offered: &[(usize, bool, usize, u64)],
    winner: usize,
    loser: usize,
    foreign: bool,
    loser_shunned: bool,
) -> &'static str {
    let of = |li: usize| offered.iter().find(|o| o.0 == li).copied();
    let (Some(w), Some(l)) = (of(winner), of(loser)) else {
        return "the layout found first does not fit the pane";
    };
    if loser_shunned {
        "the layout found first was let go for naming nothing"
    } else if w.1 && !l.1 {
        if foreign {
            "its pane names the other game"
        } else {
            "its pane names the board"
        }
    } else if foreign && w.3 != l.3 {
        "the pane names another game: the tightest fit"
    } else if w.2 > l.2 {
        "its splits column reads more rows"
    } else {
        "its pane is the tighter fit"
    }
}

const FOREIGN_PANE_PASSES: u32 = 2;

/// Does a header the gate holds against the tracked game read as ANOTHER
/// game's name? Not a fragment of this one's, and not a category line
/// standing where the title should be: "Any% Boy" is the tracked game's
/// own second line with the first one lost, and names no game at all. On
/// 2026-12-15 two such readings, minutes apart with good ones between
/// (the count is cleared only by a header read FOR the game, and most of
/// his passes that day read neither), dropped an 11:43.9 finish of run
/// 97581 while the gate itself was clear. Dragon Warrior II, the case
/// the count exists for, reads as a name.
fn header_names_another(title: &str, cfg: &Config) -> bool {
    !board::title_is_fragment_of(title, &cfg.game.name)
        && !identity::looks_like_tracked_name(title, cfg)
        && !board::reads_as_category(title)
}

/// The log line for a change in `pane_other_passes`, or `None` when it did
/// not change in a way that matters: an increment up to the threshold, and
/// a clear from a standing count. Past the threshold the count still rises
/// but decides nothing new, so a foreign pane all afternoon says so once.
///
/// Until 2026-12-16 the count was never logged. On 2026-12-15 an 11:43.92
/// Ninja Gaiden finish was dropped at 23:52:27 because "Any% Boy" (his
/// category line read as the title, 23:47:32) and "sss NES) we" (23:50:37)
/// had each counted as another game's header, across null-title passes
/// that neither count nor clear; the log showed the first and nothing said
/// it was 1 of 2.
fn other_passes_note(
    before: u32,
    after: u32,
    title: Option<&str>,
    gate_ok: bool,
) -> Option<String> {
    if after > before && after <= FOREIGN_PANE_PASSES {
        Some(format!(
            "layout header {:?} reads as another game: {after}/{FOREIGN_PANE_PASSES} toward dropping a closing run nothing names (gate {})",
            title.unwrap_or(""),
            if gate_ok { "clear" } else { "convicted" }
        ))
    } else if after == 0 && before > 0 {
        Some(format!(
            "layout header {:?} reads as the tracked game; the other-game count ({before}) is cleared",
            title.unwrap_or("")
        ))
    } else {
        None
    }
}

/// Why a run was dropped rather than written: which input of
/// `close_would_fabricate` fired, or which board took the timer from it.
///
/// Until 2026-12-16 every drop at the close was recorded as "gate
/// convicted, board unnamed" whichever input fired. On 2026-12-15 the gate
/// had not convicted (one convicting pass at 23:42:27, none after) and the
/// 11:43.92 finish dropped at 23:52:27 went for `foreign_pane`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DropCause {
    /// The gate convicted while the run was open and nothing named the board.
    Orphaned,
    /// The gate stands convicted and nothing names the board.
    GateConvicted,
    /// No pass has acquitted the pane this session yet.
    GateNotYetClear,
    /// The header read as another game on passes running; the gate may be clear.
    ForeignPane { passes: u32 },
    /// An event board nobody tracks took the timer while the run was open.
    EventBoard,
    /// A marathon tracked by its rows took the timer while the run was open.
    Marathon,
}

impl DropCause {
    /// The cause at the close, in `close_would_fabricate`'s order: orphaned
    /// first, then the gate, then the foreign header. Only meaningful when
    /// that function said to drop.
    fn at_close(gate_ok: bool, gate_cleared_once: bool, other_passes: u32, orphaned: bool) -> Self {
        if orphaned {
            DropCause::Orphaned
        } else if !gate_ok {
            DropCause::GateConvicted
        } else if !gate_cleared_once {
            DropCause::GateNotYetClear
        } else {
            DropCause::ForeignPane {
                passes: other_passes,
            }
        }
    }

    /// The machine-readable label (`cause=` in the DROPPED detail).
    fn label(&self) -> &'static str {
        match self {
            DropCause::Orphaned => "orphaned",
            DropCause::GateConvicted => "gate-convicted",
            DropCause::GateNotYetClear => "gate-not-yet-clear",
            DropCause::ForeignPane { .. } => "foreign-pane",
            DropCause::EventBoard => "event-board",
            DropCause::Marathon => "marathon",
        }
    }

    /// The same, said for a person reading the log.
    fn describe(&self) -> String {
        match self {
            DropCause::Orphaned => {
                "the gate convicted the board while the run was open and nothing named it".into()
            }
            DropCause::GateConvicted => "the gate stands convicted and nothing names the board".into(),
            DropCause::GateNotYetClear => {
                "no pass has acquitted the pane this session and nothing names it".into()
            }
            DropCause::ForeignPane { passes } => format!(
                "the header read as another game on {passes} passes running (the gate did not convict) and nothing names it"
            ),
            DropCause::EventBoard => "an event board nobody tracks took the timer".into(),
            DropCause::Marathon => "a marathon board tracked by its rows took the timer".into(),
        }
    }
}

/// What a dropped run was, as `key=value` pairs: how it would have closed
/// (a finish or a reset, and at what time), or the timer it was dropped at
/// when nothing closed it; the bot's attempt number, the LiveSplit counter
/// it carried (or the last one read within two minutes, marked so), and the
/// splits it had. A drop used to record none of this, and the 12-15 finish
/// was found only by joining the transitions table to the obs log by time.
fn drop_facts(
    ev: Option<&Event>,
    open_ms: Option<i64>,
    run: &CurrentRun,
    counter_seen: Option<i64>,
) -> String {
    let mut parts = Vec::new();
    match ev {
        Some(Event::Finished { final_ms }) => parts.push(format!(
            "finish final_ms={final_ms} ({})",
            format_ms(*final_ms)
        )),
        Some(Event::Reset { last_ms, reason }) => parts.push(format!(
            "reset last_ms={last_ms} ({}) reason={}",
            format_ms(*last_ms),
            reason.as_str()
        )),
        _ => match open_ms {
            Some(ms) => parts.push(format!("open timer_ms={ms} ({})", format_ms(ms))),
            None => parts.push("open timer unknown".to_string()),
        },
    }
    parts.push(format!("attempt=#{}", run.attempt_number));
    match (run.ls_attempt, counter_seen) {
        (Some(n), _) => parts.push(format!("ls_attempt={n}")),
        (None, Some(n)) => parts.push(format!("counter_seen={n}")),
        (None, None) => {}
    }
    parts.push(format!("splits={}", run.splits.len()));
    parts.join(" ")
}

/// The DROPPED transition's detail. The old fixed text stays first, so a
/// query for it still finds every drop; the cause and the facts follow.
fn drop_detail(cause: DropCause, facts: &str) -> String {
    format!(
        "gate convicted, board unnamed; cause={} {facts}",
        cause.label()
    )
}

/// The games a damaged header may be read as under `follow_title = "any"`:
/// the rosters, the curated list, the `[[games]]` boards (which a reading
/// is refused as) and the database's well-evidenced names. See `known`.
async fn known_games(pool: &sqlx::SqlitePool, cfg: &Config) -> crate::known::Known {
    let mut known =
        crate::known::Known::shipped().with_aliases(cfg.games.iter().map(|a| a.name.as_str()));
    let shipped = known.len();
    let admitted = known.admit(
        db::game_evidence(pool, &cfg.game.name, &cfg.game.category)
            .await
            .unwrap_or_default(),
    );
    if matches!(cfg.game.follow_title, crate::config::FollowTitle::Any) {
        info!("known games: {shipped} shipped, {admitted} more from the database");
    }
    known
}

#[allow(clippy::too_many_arguments)]
fn apply_identity(
    readings: &PaneReadings,
    board_read: &Board,
    cfg: &Config,
    fp: &identity::Fingerprint,
    vote: &mut identity::TitleVote,
    other_passes: &mut u32,
    pane_game: &mut Option<String>,
    id: &mut identity::Identity,
    foreign: &mut Option<ForeignRun>,
    last_shape: &mut Option<String>,
    seen_shapes: &mut std::collections::HashSet<String>,
    health: &mut db::SessionHealth,
    at_ms: i64,
    held: Option<&'static str>,
) -> bool {
    let title = board_read.title.as_deref().or(readings.game.as_deref());
    let category = board_read
        .subtitle
        .as_deref()
        .or(readings.category.as_deref());
    // Read the pane BEFORE recording the title, so the title event can carry
    // the canonical name the reading worked out. Nothing below depends on
    // the order the other way round.
    // Under `any`, a header the rosters cannot place names its game once it
    // has read the same way on enough passes (`identity::TitleVote`).
    let voted = match cfg.game.follow_title {
        crate::config::FollowTitle::Any => {
            vote.observe(title, category, board_read.rows.len(), cfg, at_ms)
        }
        _ => None,
    };
    let mut reading = fp.read_voted(title, category, board_read, voted.as_ref());
    // The roster's answer against the vote's: the roster matcher forgives a
    // clipped header ("ible Dragon Il" is Double Dragon II), and it forgave
    // "Dragon Il", one damaged read of a Dragon Warrior II header that had
    // read as that on every other pass, the same way. A header the vote has
    // settled on names that game; a roster match for a game of another fold
    // on one pass is a clipped read of it, and the vote's name stands.
    // Only where this read is a clipped form of the settled name (its stem
    // within the settled one, the sequel equal): a header that reads as a
    // roster game whole is a switch to that game, and the roster wins.
    let settled = match cfg.game.follow_title {
        crate::config::FollowTitle::Any => voted.clone().or_else(|| vote.settled()),
        _ => None,
    };
    if let (Some((g, cat)), Some(named), Some(t)) =
        (settled.as_ref(), reading.named.as_deref(), title)
    {
        let (ts, tq) = crate::roster::fold_title(t);
        let (gs, gq) = crate::roster::fold_title(g);
        let clipped =
            tq == gq && !ts.is_empty() && (gs.contains(&ts) || board::edit_close(&gs, &ts));
        if clipped && crate::roster::fold_title(named) != (gs, gq) {
            reading.named = Some(g.clone());
            reading.named_category = cat.clone();
        }
    }
    // And the pane's memory against the roster's: a reading that is a piece
    // of several known games ("Quest": Fester's Quest, Gargoyle's Quest II)
    // is the one of them this pane was named minutes ago, not the one the
    // roster matcher reaches first.
    if matches!(cfg.game.follow_title, crate::config::FollowTitle::Any) {
        if let (Some(named), Some(t)) = (reading.named.as_deref(), title) {
            if let Some((g, cat)) = vote.remembered(t, at_ms).filter(|(g, _)| g != named) {
                reading.named = Some(g);
                reading.named_category = cat;
            }
        }
    }
    // A runs-mode [[games]] entry the title names pins the spelling: the
    // pane never reads "Crystalis" whole at 480p ("rystalis", "Cc stalis"),
    // and an entry `name = "Crystalis", match = ["stalis"]` files every
    // reading under the one name, with the entry's category or the line read.
    if matches!(cfg.game.follow_title, crate::config::FollowTitle::Any) {
        if let Some(a) = title.and_then(|t| board::runs_alias_for(t, cfg)) {
            if !game_matches(&a.name, &cfg.game.name) {
                reading.named = Some(a.name.clone());
                reading.named_category =
                    a.category.clone().or_else(|| category.map(str::to_string));
                if !reading.against.contains(&identity::Signal::NamedAnother) {
                    reading.against.push(identity::Signal::NamedAnother);
                }
            }
        }
    }
    // Continuity with the rosters: a pane they named ten minutes ago and now
    // read as a damaged form of that name ("Mayor vvorid" after "Kid Klown
    // in Night Mayor World") is still that pane; the matcher cannot place
    // the fragment and the vote would mint a game of it.
    if let Some(t) = title {
        match (
            reading.named.as_deref(),
            crate::roster::canonical_foreign(t),
        ) {
            (Some(named), Some((g, _))) if named == g => {
                vote.saw_roster(named, reading.named_category.as_deref(), category, at_ms);
            }
            (None, _) => {
                if let Some((g, c)) = vote.continuity_beside(t, &cfg.game.name, at_ms) {
                    vote.refresh_roster(at_ms);
                    reading.named = Some(g);
                    reading.named_category = c;
                    if !reading.against.contains(&identity::Signal::NamedAnother) {
                        reading.against.push(identity::Signal::NamedAnother);
                    }
                }
            }
            _ => {}
        }
    }
    // After the race, a run of one of its games on a practice pane is his
    // own game, not practice for the race: filed under the line read under
    // the header ("Any%"; Mega Man 6's full game beside the race's "Beat X4
    // Password Start" task) in the goal's own spelling when that line IS the
    // race's goal ("Any% All O3ses" is "Any% All Bosses"; until 2026-12-09 such
    // a run stayed under the race, and one grind of Uninvited lay split between
    // "Big 20 #23" and the "Any%" a damaged read let through), and under
    // `other_category` when no line has read within
    // the vote's memory. The roster says the race's date; before it, as
    // before.
    //
    // And under `any`, a game whose roster gives it no category at all (an
    // Arcathlon's: the event has none to give) is filed under that line too,
    // `other_category` only when none has read. Kid Icarus was not on a
    // roster until Arcathlon #10 was, the vote named it and filed 43 runs
    // under the "Any%" his pane prints; on the roster without this, the next
    // one would have gone under "Other", a second history of the same runs.
    if let Some(g) = reading.named.clone() {
        let goal = crate::roster::race_goal_of(&g).filter(|_| crate::roster::race_over(at_ms));
        let bare = reading.named_category.is_none()
            && matches!(cfg.game.follow_title, crate::config::FollowTitle::Any);
        if goal.is_some() || bare {
            let line = category
                .map(identity::display_category)
                .filter(|l| l.chars().filter(|c| c.is_alphabetic()).count() >= 3)
                .map(|l| vote.file_category(&g, &l, at_ms))
                .or_else(|| vote.line_of(&g, at_ms).map(str::to_string));
            // A game with no category from its roster: what the passes so
            // far agree the line is, before this pass's own reading of it.
            let line = match goal {
                None => vote.tallied_category(&g).or(line),
                Some(_) => line,
            };
            reading.named_category = match (line, goal) {
                (Some(l), Some(goal)) if identity::same_category(&l, &goal) => Some(goal),
                (Some(l), _) => Some(l),
                (None, Some(_)) => Some(cfg.game.other_category.clone()),
                (None, None) => None,
            };
        }
    }
    // The header reads as another game: not this one, and not a fragment of
    // it. Counted over passes running, for `close_would_fabricate`.
    let header_other = reading.against.contains(&identity::Signal::Header)
        && title.is_some_and(|t| header_names_another(t, cfg));
    let other_before = *other_passes;
    if header_other {
        *other_passes += 1;
    } else if reading.for_it.contains(&identity::Signal::Header) {
        *other_passes = 0;
    }
    if let Some(note) = other_passes_note(other_before, *other_passes, title, id.ok()) {
        info!("{note}");
    }
    // A change of title is a change of what it says, not of how tesseract
    // spelled it this minute: "(NES" and "(NES)" flipping every read filled
    // the session's event list (thousands of "title" events a day against
    // its cap of 400). The first read of a session always records.
    if let Some(name) = title {
        let changed = pane_game.as_deref().map(board::normalise_title).as_deref()
            != Some(board::normalise_title(name).as_str());
        if changed {
            info!(
                "layout title: {name:?}{}{}",
                category.map(|c| format!(" [{c}]")).unwrap_or_default(),
                if game_matches(name, &cfg.game.name) {
                    ""
                } else {
                    " — NOT the tracked game"
                }
            );
            // The RAW reading stays in `d` — the identity report counts
            // spellings and one session producing fifty-one of them is worth
            // seeing — with the canonical name beside it in `c` for anything
            // showing this to a person.
            //
            // This is what the live panel on the site needs. It shows the
            // last title read, and a single bad spelling is all it takes:
            // the header came back "Stee! Leg:on" and the page said so,
            // while the tracker was recording runs under Steel Legion from
            // its other passes. Canonicalising the raw string at report time
            // cannot fix that — the roster matcher forgives one edit per
            // five characters and that spelling is two out at nine — but the
            // tracker already knew, and now it says so.
            match (&reading.named, game_matches(name, &cfg.game.name)) {
                (Some(c), _) => health.event_named(at_ms, "title", name.to_string(), c),
                (None, true) => {
                    health.event_named(at_ms, "title", name.to_string(), &cfg.game.name)
                }
                (None, false) => health.event(at_ms, "title", name.to_string()),
            }
            *pane_game = Some(name.to_string());
        }
    }
    // Did the pane name anything: the tracked game (whole, a fragment or a
    // damaged read of it), a game the rosters or the vote named, an alias?
    // The lock's judge of a layout that explains the timer and nothing
    // else (`lock::LockState::pane_named`).
    let named = reading.named.is_some()
        || title.is_some_and(|t| {
            game_matches(t, &cfg.game.name)
                || board::title_is_fragment_of(t, &cfg.game.name)
                || identity::looks_like_tracked_name(t, cfg)
                || board::names_an_alias(t, cfg)
        });
    let verdict = id.verdict(&reading);
    // What the pass actually saw, once per distinct shape rather than once
    // a minute. Without this the only thing the log ever showed was the
    // transitions, so a pass that disagreed without convicting — a board
    // whose category is the same generic "Any%" and whose rows and counter
    // are illegible — left no trace at all, which is the one shape that can
    // quietly record another game as this one.
    // The board is part of the shape. Without it a twenty-game day collapses
    // to a handful of distinct readings, and the log cannot say WHICH game
    // was undecided — which is the only question worth asking of that
    // bucket. With it, the cap at 400 events is the limit instead, so the
    // name is normalised: 21 spellings of one game must not be 21 shapes.
    let board = reading
        .named
        .as_deref()
        .or(title)
        .map(board::normalise_title)
        .unwrap_or_default();
    let shape = format!("{}: {} [{board}]", verdict.label(), reading.describe());
    if !seen_shapes.contains(&shape) {
        // One event per DISTINCT shape, not per change. Two shapes can
        // alternate pass to pass — a board whose category reads on some
        // frames and not others gives "header against; category for" and
        // "header against" by turns — and logging each flip put ~340
        // events on a broadcast against a cap of 400, crowding out the
        // layout and title events. There are at most a dozen shapes, and
        // the tally carries how often each came up.
        health.event(at_ms, "identity", shape.clone());
        seen_shapes.insert(shape.clone());
    }
    let shape_changed = last_shape.as_deref() != Some(shape.as_str());
    if shape_changed {
        // The log keeps the timeline the events no longer carry.
        if verdict == identity::Verdict::Undecided {
            info!(
                "layout identity undecided on {:?}: {} — not enough to suspend",
                title.unwrap_or("an unreadable board"),
                reading.describe()
            );
        } else if verdict != identity::Verdict::Convicting {
            debug!("layout identity {shape} on {title:?}");
        }
        *last_shape = Some(shape);
    }
    let conviction_before = id.conviction();
    let changed = id.observe(&reading);
    // A convicting pass is one of the two that suspend, and until
    // 2026-12-16 it was logged at debug: the pass at 23:42:27 on 12-15 that
    // convicted "NES) NN" left a session event and nothing in live.log.
    // Said at info when its evidence changes shape or the count moves (the
    // count is capped at the threshold, so a board convicting all afternoon
    // says so once).
    if verdict == identity::Verdict::Convicting
        && (shape_changed || id.conviction() != conviction_before)
    {
        let (n, need) = id.conviction();
        info!(
            "layout identity convicting on {:?}: {} — {n}/{need} toward suspending",
            title.unwrap_or("an unreadable board"),
            reading.describe()
        );
    }
    // Where a run would go if one closed now. Only under `track`, only when
    // the board NAMES a game we hold a roster for, and only once the gate
    // has actually convicted — a damaged reading of Ninja Gaiden names
    // nothing, so it leaves the target clear and the run stays the tracked
    // game's.
    //
    // AFTER `observe`, not before. `id.ok()` is the standing verdict, and
    // the pass that convicts only moves it inside `observe`; reading it a
    // line earlier makes the target one pass late — the first foreign run
    // would still be filed as Ninja Gaiden, which is the exact defect this
    // exists to remove. Its own test caught that.
    *foreign = match (cfg.game.follow_title, reading.named.as_deref()) {
        (crate::config::FollowTitle::Track | crate::config::FollowTitle::Any, Some(g))
            if !id.ok() =>
        {
            Some(ForeignRun {
                game: g.to_string(),
                // The roster that named the game says what its runs are filed
                // under — "Big 20 #23" for the race he is practising for — so
                // that the twenty games of a race and an Arcathlon game he is
                // grinding on his own do not land in one undifferentiated
                // bucket. `game.other_category` is the fallback for a rostered
                // game whose event names none.
                category: reading
                    .named_category
                    .clone()
                    .unwrap_or_else(|| cfg.game.other_category.clone()),
                min_final_ms: cfg.game.other_min_final_ms,
            })
        }
        _ => None,
    };
    let Some(ok) = changed else {
        return named;
    };
    let what = title.unwrap_or("another game");
    if ok {
        // The gate is one of the holds on the timer, not all of them
        // (`feed_hold`): on 2026-12-14 this line said "recording resumed" at
        // 23:41:28 and an untracked event board went on withholding every
        // frame until 23:53:39, with nothing in between saying why. The hold
        // named is the one standing before this pass; a board let go by the
        // same pass says so on the next line ("event board gone").
        info!(
            "layout is timing {:?} again; recording resumed{}",
            cfg.game.name,
            held.map(|h| format!(" as far as the gate goes; the timer is still held by {h}"))
                .unwrap_or_default()
        );
        health.event(at_ms, "resumed", what.to_string());
        vote.clear();
    } else {
        warn!(
            "layout is timing {what:?}, not {:?} ({} disagree); recording suspended",
            cfg.game.name,
            reading.describe_against()
        );
        health.event(
            at_ms,
            "suspended",
            format!("{what} ({})", reading.describe_against()),
        );
    }
    named
}

/// Shadow mode of the board reader (`game.follow_title = "log"`): say what
/// it would do with the board — the (game, category) its runs would be
/// filed under (`board::canonical_key`) and the rows it read — once per
/// distinct board, as a `layout snapshot:` log line and a `layout` session
/// event. A board is news only when its key changes or a name appears that
/// the last snapshot under that key did not carry
/// (`board::Snapshot::is_news_against`), so the once-a-minute re-reads of
/// one pane record one event; the running row losing its label, a "???" row
/// read differently, the counter ticking over do not. Nothing recorded
/// changes.
fn shadow_board(
    board: &Board,
    cfg: &Config,
    last: &mut Option<board::Snapshot>,
    health: &mut db::SessionHealth,
    at_ms: i64,
) {
    if !board::Snapshot::wanted(board, cfg) {
        return;
    }
    let snap = board::Snapshot::of(board, cfg);
    if !snap.is_news_against(last.as_ref()) {
        return;
    }
    info!(
        "layout snapshot: {:?} -> would track {:?}; {}{}",
        board.title,
        snap.key,
        snap.describe(),
        board
            .counter
            .as_deref()
            .map(|c| format!("; counter {c}"))
            .unwrap_or_default()
    );
    health.event(at_ms, "layout", snap.json());
    *last = Some(snap);
}

/// The marathon total for a pane pass: the timer as last BELIEVED, when it
/// was believed in the last half minute — `last` comes from
/// [`sanity::Monotone`], which drops readings the clock could not have made.
/// None is no opinion, and the board's own arithmetic speaks for a
/// completion where the timer cannot, so a stale or missing reading costs
/// only the check.
fn marathon_total(last: Option<(i64, i64)>, t: i64) -> Option<i64> {
    last.filter(|(_, seen)| t - seen <= 30_000).map(|(v, _)| v)
}

/// Append the board as read to `debug.board_log`: one line per pane pass,
/// empty boards included. A pane pass happens about once a minute, so this
/// stays small, and it is the record that says what the tracker saw on a
/// board that went unreadable for a while.
fn log_board(path: &Option<String>, board: &Board, t_ms: i64, at_ms: i64) {
    let Some(path) = path else { return };
    let line = serde_json::json!({
        "t_ms": t_ms,
        "at_ms": at_ms,
        "title": board.title,
        "subtitle": board.subtitle,
        "counter": board.counter,
        "rows": board.rows.iter().map(|r| serde_json::json!({
            "name": r.name,
            "cells": r.cells,
            "y": r.y,
        })).collect::<Vec<_>>(),
    });
    if let Err(e) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| {
            use std::io::Write;
            writeln!(f, "{line}")
        })
    {
        debug!("board log write failed: {e:#}");
    }
}

/// Consecutive pane passes reading somebody else's board before a marathon
/// is let go. One garbled title must not end an event; a scene the runner
/// switched to for good will read the same way every minute.
pub(crate) const MARATHON_LET_GO: u32 = 3;

/// Consecutive pane passes reading a marathon board before an event is
/// taken up, the mirror of [`MARATHON_LET_GO`] and for the same reason: a
/// verdict is evidence from one frame, not a fact about the day. An event
/// started on a stray reading suspends the timer and files his acts as
/// games.
///
/// It is the second line of defence, not the first. What his run board
/// reads as is settled by the column its rows are read over — eleven
/// minutes, where a marathon of ten NES games runs for hours — because a
/// count of agreeing passes was never going to hold on its own: on VOD
/// 2855279442 his Ninja Gaiden pane read as a marathon board on three
/// passes running inside the first minute of the broadcast, took an event
/// up, filed five acts as finished games, and cost the day all ten of its
/// real ones.
pub(crate) const MARATHON_TAKE_UP: u32 = 3;

/// What carries a board-tracked event across a stream drop or a restart of
/// the bot. Rebuilt from the database alone, a tracker takes whatever a row
/// shows on its first passes for that row's comparison: a game finished in
/// the gap, or still settling when it came, was never filed, every row under
/// it waited behind it, and the close at the drop filed the game in progress
/// at the time its segment had reached (`audit --disrupt`: a two-minute drop
/// cost a row at one pass in five, a 30-second reconnect that kept the
/// tracker at one in six hundred). So the tracker is kept instead: set aside
/// when the stream goes offline and taken up again when its board returns,
/// and saved after every pass, so a restarted bot carries on from where the
/// last one was. `marathon::replay_disrupted` models the same, and the audit
/// measures it.
struct MarathonKeep {
    /// When a new run of the event was last taken to begin under the tracker
    /// in force: what was filed before it is the previous run's, and a
    /// tracker taken up after is not seeded with it (`marathon::this_run`).
    run_floor_ms: i64,
    /// Where the tracker is saved after every pass, on a live stream: beside
    /// the database. A recording replays from the start and saves nothing.
    path: Option<std::path::PathBuf>,
    /// The tracker as of the last pass, and when (broadcast wall-clock ms):
    /// what a take-up carries on with, when it is this board's and recent.
    checkpoint: Option<(marathon::Marathon, i64)>,
    /// A marathon just ended having recorded nothing: the board-granted lock
    /// is dropped at the next tick instead of held (`LockState::drop_board`).
    stillborn: bool,
    /// The tracker set aside when the stream went offline.
    aside: Option<Aside>,
    /// Consecutive passes of this event's board that did not match the
    /// tracker set aside: three end it, as three start or end any event.
    aside_refused: u32,
    /// A failed save is said once, not every pass.
    save_failed: bool,
}

struct Aside {
    tracker: marathon::Marathon,
    /// When the stream went (broadcast wall-clock ms): the close, if the
    /// board never returns, is filed as of then.
    since_ms: i64,
    /// When the grace runs out.
    deadline: tokio::time::Instant,
    session_id: Option<i64>,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct Checkpoint {
    saved_at_ms: i64,
    tracker: marathon::Marathon,
}

impl MarathonKeep {
    fn new(cfg: &Config, live: bool) -> Self {
        let path =
            live.then(|| std::path::PathBuf::from(format!("{}.marathon.json", cfg.database.path)));
        // A restarted bot carries on from the last one's tracker, if it is
        // recent enough to be the same event; the take-up decides whether
        // it is this board's.
        let checkpoint = path.as_ref().and_then(|p| {
            let text = std::fs::read_to_string(p).ok()?;
            match serde_json::from_str::<Checkpoint>(&text) {
                Ok(c) if util::unix_ms() - c.saved_at_ms <= marathon::CHECKPOINT_RESUME_MS => {
                    info!(
                        "marathon checkpoint from {} s ago ({}): carried on with if its board is up",
                        (util::unix_ms() - c.saved_at_ms) / 1000,
                        c.tracker.describe()
                    );
                    Some((c.tracker, c.saved_at_ms))
                }
                Ok(_) => None,
                Err(e) => {
                    warn!("marathon checkpoint {} unreadable, not used: {e}", p.display());
                    None
                }
            }
        });
        Self {
            path,
            checkpoint,
            stillborn: false,
            aside: None,
            aside_refused: 0,
            run_floor_ms: i64::MIN,
            save_failed: false,
        }
    }

    fn save(&mut self, m: &marathon::Marathon, at_ms: i64) {
        self.checkpoint = Some((m.clone(), at_ms));
        let Some(path) = &self.path else { return };
        let tmp = path.with_extension("json.tmp");
        let wrote = serde_json::to_vec(&Checkpoint {
            saved_at_ms: at_ms,
            tracker: m.clone(),
        })
        .map_err(anyhow::Error::from)
        .and_then(|b| std::fs::write(&tmp, b).map_err(anyhow::Error::from))
        .and_then(|_| std::fs::rename(&tmp, path).map_err(anyhow::Error::from));
        match wrote {
            Ok(()) => self.save_failed = false,
            Err(e) if !self.save_failed => {
                warn!(
                    "could not save the marathon checkpoint to {}: {e:#}",
                    path.display()
                );
                self.save_failed = true;
            }
            Err(_) => {}
        }
    }

    /// Set a tracker aside, with a clean count of the passes that refuse
    /// it. The count used to be reset only inside `take_up`, so an aside
    /// that ended by its deadline after two refusals left the next one a
    /// single bad pass from being closed, where three are asked.
    fn set_aside(&mut self, a: Aside) {
        self.aside_refused = 0;
        self.aside = Some(a);
    }

    /// The tracker set aside, taken to be closed: its count goes with it.
    fn end_aside(&mut self) -> Option<Aside> {
        self.aside_refused = 0;
        self.aside.take()
    }

    /// The tracker to carry on with on this board, if any: the one set aside,
    /// else the last checkpoint when recent. One set aside that is plainly
    /// not this board's, or did not match three passes running, is over and
    /// comes back to be closed; one that did not match this pass is waited
    /// on (`Some(true)` in the last place: no new tracker this pass).
    fn take_up(
        &mut self,
        alias: &str,
        board: &Board,
        total_ms: Option<i64>,
        at_ms: i64,
    ) -> (Option<marathon::Marathon>, Option<Aside>, bool) {
        let verdict = self
            .aside
            .as_ref()
            .map(|a| a.tracker.resume_verdict(alias, board, total_ms));
        if verdict == Some(marathon::Resume::NotYet) {
            self.aside_refused += 1;
            if self.aside_refused < MARATHON_TAKE_UP {
                return (None, None, true);
            }
        }
        self.aside_refused = 0;
        match self.aside.take() {
            Some(a) if verdict == Some(marathon::Resume::Carry) => (Some(a.tracker), None, false),
            Some(a) => (None, Some(a), false),
            None => (
                self.checkpoint
                    .as_ref()
                    .filter(|(m, saved)| {
                        at_ms - saved <= marathon::CHECKPOINT_RESUME_MS
                            && m.resumable(alias, board, total_ms)
                    })
                    .map(|(m, _)| m.clone()),
                None,
                false,
            ),
        }
    }
}

/// How far back a restarted bot looks for the completions it already
/// recorded of the event it is picking up. Longer than his longest marathon
/// (5h20m) and shorter than the gap to the next day's.
const MARATHON_RECONCILE_MS: i64 = 8 * 60 * 60 * 1000;

/// How long after a lock switch a close the fabrication rule would drop is
/// held instead, while nothing has named the pane since the switch: the
/// first Pac-Mania of 2026-10-19 closed two and a half minutes after the
/// switch, with the new layout's passes still reading nothing, and the
/// very next pass named it.
const HELD_CLOSE_WINDOW_MS: i64 = 5 * 60 * 1000;

/// How long such a close waits for that pane pass before it goes through
/// as it came.
const HELD_CLOSE_MS: i64 = 90 * 1000;

/// How near the run's smoothed clock a clipped timer read has to be for the
/// lock to take it as the timer read whole (`LockState::timer_clipped`). A
/// digit lost to the crop edge moves the value by ten seconds at the least;
/// the clock follows accepted readings to within a frame.
const CLIPPED_AGREES_MS: i64 = 1_000;

/// Is the pane's slow re-read due on this frame?
///
/// While a layout holds the lock, and also while a marathon is in force
/// with none holding it. A marathon ends when the board that replaces its
/// own has been read `MARATHON_LET_GO` times, and only a pane pass reads
/// it. Under a lock the board granted the passes never stop, since the
/// timer does not judge that lock; under one the TIMER holds, the event's
/// end takes the total off the screen, the lock goes dark, and with the
/// pass tied to the lock nothing read a board again: the marathon stayed in
/// force to the end of the broadcast and the last game, finished on the
/// pass before, was never filed (2026-12-18 replayed with a crop that read
/// its total: nine of ten, "held by a marathon board" for 45 minutes). The
/// pass reads where the last lock stood, which is where the board was.
fn pane_read_due(locked: bool, marathon_active: bool, since_ms: i64, every_ms: i64) -> bool {
    (locked || marathon_active) && since_ms >= every_ms
}

/// How often the layouts are probed while an event board nobody tracks
/// holds the timer and no layout holds the lock.
const HELD_PROBE_EVERY_MS: i64 = 10_000;

/// Does this frame's probe wait, an event board holding the timer?
///
/// Under such a board nothing is recorded whatever the probe finds: a lock
/// is worth having only for the cheap frames it gives and for the pane pass
/// that sees the board go. And the probe is at its dearest there. Every
/// layout's crop and an offset of each lie over rows of times, each has a
/// digit band, so none is skipped as empty and tesseract reads two or three
/// a frame: about 0.76 s of work a frame against seven frames a second of
/// stream. On a day the total takes no lock (2026-12-22: the pane sits
/// where no crop holds it whole) that is the whole marathon: the live bot
/// spent 5,858 s of a 6,500 s session probing (31,229 tesseract calls), and
/// the nightly self-audit of the same broadcast ran at 0.45 frames a second
/// and was not done in seven hours. A probe of that scene is some eleven
/// tesseract calls, so one every two seconds was tried and is still most of
/// a core; and a lock taken under the board lasts about ten seconds before
/// the total clips or goes dark again, so it is not worth chasing. One
/// probe every ten seconds finds the tracked game's timer within the half
/// minute after the event, and the board itself is watched by the pane
/// pass, which keeps its cadence under a board in force with or without a
/// lock (`pane_read_due`). Not while a run is open: its timer is being
/// looked for on every frame for a reason.
fn held_probe_waits(board_held: bool, running: bool, since_ms: i64) -> bool {
    board_held && !running && since_ms < HELD_PROBE_EVERY_MS
}

/// Track a board whose `[[games]]` entry asks for `mode = "board"`: the rows
/// are different games run back to back, and a row that gains a time is a
/// finished run of that game (see [`crate::marathon`]). Returns whether a
/// marathon board is in force, which is what stops the run state machine
/// being driven by a timer that is a marathon total.
#[allow(clippy::too_many_arguments)]
async fn track_marathon(
    board: &Board,
    cfg: &Config,
    pool: &SqlitePool,
    state: &mut Option<marathon::Marathon>,
    tag: &mut Option<String>,
    misses: &mut u32,
    hits: &mut u32,
    session_id: Option<i64>,
    health: &mut db::SessionHealth,
    at_ms: i64,
    total_ms: Option<i64>,
    watched_from_ms: Option<i64>,
    keep: &mut MarathonKeep,
) -> bool {
    // The tracker set aside for a drop counts as the one in force for
    // recognising its board back: see the verdict.
    let held = state
        .as_ref()
        .or_else(|| keep.aside.as_ref().map(|a| &a.tracker));
    match marathon::classify_at(board, cfg, held, at_ms) {
        marathon::Verdict::Silent => {}
        marathon::Verdict::Other => {
            *misses += 1;
            *hits = 0;
            // Somebody else's board, but not yet often enough to believe it.
            // The marathon stays in force — and with it the suspension of the
            // timer — while this board's rows are left alone.
            if *misses < MARATHON_LET_GO {
                return state.is_some();
            }
            if let Some(mut m) = state.take() {
                // A finish the board showed on the last pass before it
                // went has had the only pass it will get.
                let late = m.last_pass_finish("another board has taken its place");
                let unmatched = m.unmatched();
                file_completions(pool, session_id, health, at_ms, unmatched, late).await;
                info!("marathon over: {}", m.describe());
                health.event(at_ms, "marathon", format!("{} ended", m.category()));
                if m.recorded_count() == 0 {
                    keep.stillborn = true;
                }
            }
            // The tag stays: it names the BROADCAST, and the event ending
            // does not unname it. What clears it is the broadcast ending
            // (the `StreamOffline` arm), where the next session wants its
            // own. Keeping it is also what stops a tracker rebuilt over the
            // same day — which happens when a stretch of another board reads
            // as a marathon — from writing "Arcathlon" over "Arcathlon #2".
            return false;
        }
        marathon::Verdict::Board(alias) => {
            *misses = 0;
            // A new run of the event under the tracker in force: it is
            // closed as of the moment the new run was first seen, and the
            // board is taken up again below the way a restarted bot takes
            // it up, seeded from what the database has filed.
            if let Some(m) = state.as_mut().filter(|m| m.category() == alias.name) {
                if m.new_run_under(at_ms, total_ms) {
                    let mut m = state.take().expect("checked");
                    let since = m.new_run_since().unwrap_or(at_ms);
                    keep.run_floor_ms = since;
                    let late = m.close(since);
                    let unmatched = m.unmatched();
                    file_completions(pool, session_id, health, since, unmatched, late).await;
                    info!(
                        "marathon over: a new run of it has begun (the clock went back behind what it filed): {}",
                        m.describe()
                    );
                    health.event(at_ms, "marathon", format!("{} ended", m.category()));
                    *hits = 0;
                }
            }
            if state.is_none() {
                let (resumed, over, waiting) = keep.take_up(&alias.name, board, total_ms, at_ms);
                if waiting {
                    return false;
                }
                if let Some(a) = over {
                    let mut m = a.tracker;
                    let late = m.close(a.since_ms);
                    let unmatched = m.unmatched();
                    file_completions(pool, a.session_id, health, a.since_ms, unmatched, late).await;
                    info!(
                        "marathon set aside is over (another board, or a new run): {}",
                        m.describe()
                    );
                }
                if let Some(mut m) = resumed {
                    let filed = marathon::this_run(
                        &db::marathon_filed(pool, &alias.name, at_ms - MARATHON_RECONCILE_MS)
                            .await
                            .unwrap_or_default(),
                        keep.run_floor_ms,
                        alias.rosters.any_ordered(),
                    );
                    let seen: Vec<i64> = filed.iter().map(|f| f.0).collect();
                    m.resume(alias.rosters.clone(), &seen);
                    m.filed_as(&filed);
                    info!(
                        "marathon board: {:?} -> carrying on with the tracker it had: {}",
                        board.title,
                        m.describe()
                    );
                    health.event(at_ms, "marathon", format!("{} resumed", alias.name));
                    *state = Some(m);
                    *hits = 0;
                }
            }
            // A tracker is rebuilt when the event changes — and when the
            // BOARD does under it. `disowns` is the second case: the same
            // event by title and configuration, but not one of the rows the
            // tracker settled on is on screen any more, so its slots,
            // names and baselines belong to a board that is gone. Rebuilt
            // the way one is started, on three passes agreeing, and seeded
            // from the database so nothing already recorded is recorded
            // again.
            if state
                .as_ref()
                .is_none_or(|m| m.category() != alias.name || m.disowns(board))
            {
                // An event is taken up on several passes agreeing, the way
                // it is let go. One pass of a run board whose labels came
                // back damaged reads as a marathon board, and starting an
                // event on it suspends the timer and files acts as games.
                *hits += 1;
                if *hits < MARATHON_TAKE_UP {
                    return state.is_some();
                }
                if let Some(old) = state.take() {
                    info!(
                        "marathon board replaced under {:?}: not one of its rows is on screen \
                         any more, so the tracker is rebuilt ({})",
                        old.category(),
                        old.describe()
                    );
                    health.event(
                        at_ms,
                        "marathon",
                        format!("{} board replaced", old.category()),
                    );
                }
                let mut m = marathon::Marathon::new(alias.name.clone(), alias.rosters.clone());
                // What a previous run of the bot over this same broadcast
                // already recorded, so a restart mid-event does not record
                // the finished games again.
                match db::marathon_filed(pool, &alias.name, at_ms - MARATHON_RECONCILE_MS).await {
                    Ok(filed) => {
                        let filed = marathon::this_run(
                            &filed,
                            keep.run_floor_ms,
                            alias.rosters.any_ordered(),
                        );
                        let seen: Vec<i64> = filed.iter().map(|f| f.0).collect();
                        if !seen.is_empty() {
                            info!(
                                "marathon {:?}: {} completion(s) already recorded for this broadcast",
                                alias.name,
                                seen.len()
                            );
                        }
                        m.seed(&seen);
                        m.filed_as(&filed);
                    }
                    Err(e) => warn!(
                        "could not reconcile {:?} against the database: {e:#}",
                        alias.name
                    ),
                }
                // Half his own best per game, from everything recorded, as the
                // least a completion of it can plausibly take: a row read
                // short of that is a misread and is not filed (see
                // `Marathon::set_floors`). Games he has never finished have
                // no floor and every completion of them stands.
                match db::summaries(pool).await {
                    Ok(sums) => {
                        let mut floors: std::collections::HashMap<String, i64> =
                            std::collections::HashMap::new();
                        for s in &sums {
                            if let Some(b) = s.best_ms {
                                let f = floors.entry(s.game.clone()).or_insert(b / 2);
                                *f = (*f).min(b / 2);
                            }
                        }
                        debug!(
                            "marathon {:?}: plausibility floors for {} game(s) from his own bests",
                            alias.name,
                            floors.len()
                        );
                        m.set_floors(floors);
                    }
                    Err(e) => warn!("could not read his bests for the plausibility floors: {e:#}"),
                }
                info!(
                    "marathon board: {:?} -> tracking every row as a run of its own game, category {:?}",
                    board.title, alias.name
                );
                health.event(at_ms, "marathon", format!("{} started", alias.name));
                *state = Some(m);
            } else {
                // The board is this tracker's. The passes that would replace
                // it have to run CONSECUTIVELY, like the passes that start or
                // end an event: on the race board one pass in five or six
                // comes back with its names damaged past matching — the
                // highlighted row, a scroll under way — and counted across
                // the good passes between them, three such passes rebuilt
                // the tracker every minute of the first live run, with
                // nothing ever recorded.
                *hits = 0;
            }
        }
    }
    let Some(m) = state.as_mut() else {
        return false;
    };
    // Where the clock this session follows began: a session that has watched
    // the total since zero has watched every game on the board finish,
    // however late it first reads the rows.
    m.watched_from(watched_from_ms);
    let completions = m.observe(board, at_ms, total_ms);
    keep.save(m, at_ms);
    let unmatched = m.unmatched();
    // Name the broadcast after the event it turned out to be.
    if let Some(id) = session_id {
        let want = m.tag();
        if retags(tag.as_deref(), &want, m.recorded_count()) {
            match db::set_session_tag(pool, id, &want).await {
                Ok(()) => *tag = Some(want),
                Err(e) => warn!("could not tag session #{id}: {e:#}"),
            }
        }
    }
    file_completions(pool, session_id, health, at_ms, unmatched, completions).await;
    true
}

/// Whether a marathon tracker that would tag its session `want` may replace
/// the session's tag `current`, given how many rows it has recorded.
///
/// Two rules. A tracker that has not read the event's number yet must not
/// take it off the session: "Arcathlon" over "Arcathlon #2" loses which event
/// the broadcast was, and only a rebuilt tracker ever asks for the shorter
/// name. And a tracker that has recorded nothing may name an untagged session
/// but not rename a tagged one. On 2026-12-14 (VOD 2958712162, replayed into
/// arcathlon-db at 05:30 the next morning) he ran Arcathlon #1, whose board
/// reads "Arcathion" with no number, and all ten of its rows were recorded.
/// At the end of the broadcast he loaded the next event's splits: the board
/// read "Arcathion #2" on four passes, the tracker found none of its rows on
/// screen and was rebuilt (`marathon board replaced under "Arcathlon"`,
/// arcathlon-db/log-2958712162.txt line 482), and the rebuilt tracker, holding
/// nothing, retagged the session "Arcathlon #2". The import landed it as
/// session 358 with roster #1's ten games under #2's name, the same tag as
/// the real #2 on 12-15 (session 360). That board's rows were not blank: each
/// carried his comparison times, and the tracker rightly filed none of them
/// (0 of 10 recorded over those four passes, replayed from the board log), so
/// the count is what tells the two trackers apart, not an empty board.
/// A tracker earns the right to rename the broadcast by filing a game of the
/// event it names.
fn retags(current: Option<&str>, want: &str, recorded: usize) -> bool {
    let Some(current) = current else {
        return true;
    };
    let loses_the_number = current.len() > want.len() && current.starts_with(want);
    current != want && !loses_the_number && recorded > 0
}

/// One pane pass for [`marathon::Untracked`]: is an event board up that no
/// entry tracks by its rows? Said in the log and the session's events when
/// one is taken up and when it is let go, because for as long as it stands
/// the timer records nothing. A marathon being tracked is not asked.
///
/// `own_latest` is the tracked game's latest attempt number
/// ([`tracked_latest`]): a pass showing that game's own counter reads as its
/// pane, whatever its header reads (`marathon::sighting_with_counter`).
fn watch_untracked(
    board: &Board,
    cfg: &Config,
    tracked: bool,
    own_latest: Option<i64>,
    watch: &mut marathon::Untracked,
    health: &mut db::SessionHealth,
    at_ms: i64,
) {
    if tracked {
        watch.clear();
        return;
    }
    match watch.observe(marathon::sighting_with_counter(
        board, cfg, at_ms, own_latest,
    )) {
        Some(true) => {
            info!(
                "event board {:?}: a marathon nothing here tracks by its rows; its timer is the event's total and records nothing until the board goes",
                board.title.as_deref().or(board.subtitle.as_deref())
            );
            health.event(at_ms, "event", "untracked event board up".to_string());
        }
        Some(false) => {
            info!("event board gone; the timer records again");
            health.event(at_ms, "event", "untracked event board gone".to_string());
        }
        None => {}
    }
}

/// The tracked game's latest attempt number: what its counter tracker last
/// believed, or, before it has read one this session, the highest recorded
/// for the game when the session began (`floor`).
fn tracked_latest(
    counters: &std::collections::HashMap<(String, String), crate::counter::CounterTracker>,
    cfg: &Config,
    floor: Option<i64>,
) -> Option<i64> {
    counters
        .get(&(cfg.game.name.clone(), cfg.game.category.clone()))
        .and_then(|c| c.last())
        .or(floor)
}

/// File what a pass, or the broadcast's end, returned: a run each, said in the
/// log, counted in the session's health events, and checked against the
/// previous run's time for the game.
async fn file_completions(
    pool: &SqlitePool,
    session_id: Option<i64>,
    health: &mut db::SessionHealth,
    at_ms: i64,
    unmatched: u32,
    completions: Vec<marathon::Completion>,
) {
    for c in completions {
        let number = db::next_attempt_number(pool, &c.game, &c.category)
            .await
            .unwrap_or(1);
        let run = NewRun {
            game: &c.game,
            category: &c.category,
            attempt_number: number,
            started_at_ms: c.started_at_ms,
            ended_at_ms: c.ended_at_ms,
            outcome: db::OUTCOME_FINISHED,
            reset_reason: None,
            final_time_ms: Some(c.segment_ms),
            // The marathon total this row ended at: the completion's identity
            // when a restart has to reconcile against what is recorded.
            last_timer_ms: Some(c.cumulative_ms),
            session_id,
            ls_attempt: None,
        };
        match db::insert_run(pool, run).await {
            Ok(_) => info!(
                "marathon row {}: {}{} finished in {}{}{} (total {})",
                c.slot + 1,
                c.game,
                // The board's own spelling, where the roster gave the run a
                // different one: the line has to say what was on screen or it
                // cannot be checked against the board log.
                match &c.as_read {
                    Some(read) => format!(" (the row reads {read:?})"),
                    None => String::new(),
                },
                format_ms(c.segment_ms),
                if c.segment_derived {
                    ", from the cumulative column (its own segment column disagreed)"
                } else {
                    ""
                },
                if c.backfilled {
                    " (filed from the row below: its own cumulative column never settled)"
                } else {
                    ""
                },
                format_ms(c.cumulative_ms)
            ),
            Err(e) => warn!("failed to record {:?}: {e:#}", c.game),
        }
        health.event(
            at_ms,
            "marathon",
            format!("{} {}", c.game, format_ms(c.segment_ms)),
        );
        // The previous run-through's time for this game, to the millisecond.
        // A comparison filed as a finish looks exactly like this — the board
        // prints the previous run's times on the rows not yet reached — and
        // seven rows of one day did before anything said so. A real repeat
        // to the second happens too, and is worth a look either way.
        match db::previous_time(pool, &c.game, &c.category, c.started_at_ms - 3_600_000).await {
            Ok(Some((prev, when))) if prev == c.segment_ms => {
                warn!(
                    "marathon row {}: {} {} is the previous run's time to the second ({}): a comparison filed as a finish?",
                    c.slot + 1,
                    c.game,
                    format_ms(c.segment_ms),
                    util::date_of_ms(when)
                );
                health.event(
                    at_ms,
                    "echo",
                    format!("{} {}", c.game, format_ms(c.segment_ms)),
                );
            }
            Ok(_) => {}
            Err(e) => debug!("could not look up the previous run of {:?}: {e:#}", c.game),
        }
        // A row no roster name fits is recorded under the reading, which
        // starts a history of its own on the site. Said in the log and
        // counted in the session's health events, with the running total, so
        // a roster that has gone stale — a new event, a renamed row — shows
        // up as something rather than as nothing.
        if c.unmatched {
            warn!(
                "marathon row {}: no roster game matches {:?}; recorded under the name as read \
                 ({unmatched} so far this event)",
                c.slot + 1,
                c.game
            );
            health.event(
                at_ms,
                "marathon",
                format!("{unmatched} unmatched, latest {:?}", c.game),
            );
        }
    }
}

use crate::db::SEASON_BEST_AT_KEY;

/// Persist a confirmed reference time and, for the season best, adopt it as
/// the record to beat.
async fn record_reference(
    pool: &SqlitePool,
    shared: &Shared,
    refs: &mut RefTracker,
    health: &mut db::SessionHealth,
    at_ms: i64,
    kind: RefKind,
    ms: i64,
) {
    info!("layout {}: {}", kind.describe(), format_ms(ms));
    if let Err(e) = db::set_setting(pool, kind.setting_key(), &ms.to_string()).await {
        warn!("failed to store {}: {e:#}", kind.describe());
        return;
    }
    // When it was read, so a later season can tell it is not its own.
    match kind {
        RefKind::SeasonBest => {
            let _ = db::set_setting(pool, SEASON_BEST_AT_KEY, &util::unix_ms().to_string()).await;
        }
        RefKind::SumOfBest => {
            let _ = db::set_setting(pool, db::SOB_AT_KEY, &util::unix_ms().to_string()).await;
        }
        _ => {}
    }
    refs.mark(kind, ms);
    health.event(
        at_ms,
        "reference",
        format!("{} {}", kind.describe(), format_ms(ms)),
    );
    if kind == RefKind::SeasonBest {
        // His comparison column IS the season best; it outranks the
        // configured baseline, which only exists because we could not read it.
        let mut b = shared.baseline_best_ms.write().await;
        if *b != Some(ms) {
            info!(
                "{} to beat is now {} (from the layout)",
                shared.record_label,
                format_ms(ms)
            );
            *b = Some(ms);
        }
    }
}

/// OCR the splits column as `rows` equal-height rows: one parsed time (or
/// None) per act row. One tesseract call for the whole column (psm 6, a
/// single uniform block, with word boxes); each word lands in the row its
/// centre falls in, and a row's words joined in x order are its value, since
/// sparse mode splits "2:41.0" at the colon and "41.0" parses on its own.
/// Falls back to one call per row when no row of the column pass parsed.
async fn read_splits_rows(
    ocr_engine: &mut OcrEngine,
    union_img: &GrayImage,
    (sx, sy, sw, sh): R,
    rows: u32,
    pre: &PreprocessCfg,
) -> Result<Vec<Option<i64>>> {
    let panel = image::imageops::crop_imm(union_img, sx, sy, sw, sh).to_image();
    let rows = rows.max(1);
    let row_h = (sh / rows).max(1);
    let proc = ocr::preprocess(&panel, pre);
    let up = pre.upscale.max(1);
    let words = match ocr_engine
        .recognize_words(&ocr::to_png(&proc)?, Some("0123456789:."), 6)
        .await
    {
        Ok(w) => w,
        Err(e) => {
            warn!("splits ocr failed: {e:#}");
            Vec::new()
        }
    };
    // Sparse mode likes to split "2:41.0" at the colon into "2:" and
    // "41.0" — and "41.0" parses as a time on its own. The crop is the
    // cumulative column alone, so a row's words joined in x order are its
    // one value.
    let mut per_row: Vec<Vec<&ocr::Word>> = vec![Vec::new(); rows as usize];
    for w in &words {
        let cy = (w.y + w.h / 2) / up;
        let row = (cy / row_h) as usize;
        if row < rows as usize {
            per_row[row].push(w);
        }
    }
    let mut values: Vec<Option<i64>> = vec![None; rows as usize];
    for (row, ws) in per_row.iter_mut().enumerate() {
        ws.sort_by_key(|w| w.x);
        let joined: String = ws
            .iter()
            .map(|w| w.text.trim())
            .collect::<Vec<_>>()
            .concat();
        values[row] = parse_time(joined.trim_end_matches('.'));
    }
    if values.iter().all(|v| v.is_none()) {
        // The block pass read nothing usable (no words, or only junk); pay
        // the per-row calls rather than lose the read.
        for (i, slot) in values.iter_mut().enumerate() {
            let row = image::imageops::crop_imm(&panel, 0, i as u32 * row_h, sw, row_h).to_image();
            let rp = ocr::preprocess(&row, pre);
            if let Ok(txt) = ocr_engine.recognize(&ocr::to_png(&rp)?).await {
                *slot = parse_time(txt.trim());
            }
        }
    }
    Ok(values)
}

/// Does the candidate at `ci`, holding its streak on one unchanging value,
/// have to wait? It does while a candidate of another layout reads like a
/// timer (`Candidate::live`).
fn yields_to_a_live_timer(cands: &[Candidate], ci: usize, t: i64) -> bool {
    let layout = cands[ci].layout;
    cands.iter().any(|c| c.layout != layout && c.live(t))
}

/// A timer between attempts shows 0.00 or a start offset of a few seconds;
/// an unchanging value under this is a timer at rest, one at or over it a
/// frozen finish or some other time the pane prints.
const AT_REST_BELOW_MS: i64 = 10_000;

/// One position where a timer might be: a layout plus a pixel offset.
struct Candidate {
    layout: usize,
    off: (i32, i32),
    regs: Regions,
    streak: u32,
    /// Last parsed value and the frame time it was seen at.
    last: Option<(i64, i64)>,
    /// Has the value changed within the current streak?
    moved: bool,
}

impl Candidate {
    /// A real timer's readings are consistent between looks: frozen, or
    /// advancing by roughly the elapsed time. Garbage jumps around.
    fn observe(&mut self, v: Option<i64>, t: i64) -> bool {
        let consistent = match (v, self.last) {
            (Some(v), Some((p, pt))) => {
                let elapsed = (t - pt).max(0);
                (v - p).abs() <= 5000 || (v - p - elapsed).abs() <= 5000
            }
            (Some(_), None) => true,
            _ => false,
        };
        let changed = matches!((v, self.last), (Some(v), Some((p, _))) if v != p);
        let fresh = self.last.is_none();
        self.last = v.map(|v| (v, t));
        if consistent {
            self.streak += 1;
            self.moved = !fresh && (self.moved || changed);
        } else {
            self.streak = 0;
            self.moved = false;
        }
        consistent
    }

    /// A streak on one unchanging value of ten seconds or more: not a timer
    /// at rest, which shows 0.00 or its start offset (his counts down from
    /// -5.00 and sits at "5.00" between attempts). A timer reads
    /// like this when it is paused or finished; so does any other time the
    /// pane prints. On 2026-11-30 the marathon layout's crop lay over the
    /// "Sum of Best Segments" row of the Ninja Gaiden pane that followed the
    /// marathon, read 11:31.5 five times and took the lock, while the layout
    /// holding the real timer at rest was still five looks short of the ten
    /// a switch needs. A lock that parses is never judged again, so eleven
    /// attempts went by unseen.
    fn stuck(&self) -> bool {
        self.streak > 0 && !self.moved && self.last.is_some_and(|(v, _)| v >= AT_REST_BELOW_MS)
    }

    /// Reading like a timer right now: at rest, or changing, on at least
    /// two looks running, the last of them within five seconds of `t`.
    fn live(&self, t: i64) -> bool {
        self.streak >= 2 && !self.stuck() && self.last.is_some_and(|(_, lt)| t - lt <= 5000)
    }
}

pub fn capture_cfg(cfg: &Config) -> capture::CaptureCfg {
    let s = &cfg.stream;
    let (ux, uy, uw, uh) = regions(cfg)[0].union;
    capture::CaptureCfg {
        channel: s.channel.clone(),
        quality: s.quality.clone(),
        source: s.source,
        streamlink_extra_args: s.streamlink_extra_args.clone(),
        filter: format!(
            "fps={},scale={}:{}:flags=bicubic,crop={uw}:{uh}:{ux}:{uy}",
            s.fps, s.canvas_w, s.canvas_h
        ),
        // Colour is needed: the timer is converted with the brightest channel
        // (red timers stay bright), the splits column with luma.
        pix_fmt: "rgb24".into(),
        title_filter: s.title_filter.clone(),
        vod_id: s.vod_id.clone(),
        input: s.input.clone(),
        start_secs: s.start_secs,
        frame_len: (uw * uh * 3) as usize,
        frame_timeout_secs: s.frame_timeout_secs,
        offline_poll_secs: s.offline_poll_secs,
        restart_delay_secs: s.restart_delay_secs,
        active_window: s.active_window().ok().flatten(),
        quiet_poll_secs: s.quiet_poll_secs,
    }
}

/// Load the tracked game/category: a `!setgame` persisted in the DB wins over
/// the config file.
pub async fn load_game(pool: &sqlx::SqlitePool, cfg: &Config) -> Result<(String, String)> {
    let game = db::get_setting(pool, "game")
        .await?
        .unwrap_or_else(|| cfg.game.name.clone());
    let category = db::get_setting(pool, "category")
        .await?
        .unwrap_or_else(|| cfg.game.category.clone());
    Ok((game, category))
}

/// The reader and cost counters the session-close line reports, reset when
/// a session opens. Until 2026-12-16 they were declared once per process and
/// never reset, so every close line after the first reported the bot's
/// lifetime totals: sessions #353-#359 of one process (pid 380992) read cnn
/// 1893, 6313, 12678, 14216, 17493 and "skipped" 30891 on a 12044-frame
/// session, and `scripts/daily-summary.sh`, which sums the glyph pair over
/// the day's close lines, reported those totals as the day's.
#[derive(Debug, Default, Clone, PartialEq)]
struct SessionCounters {
    ocr_skipped: u64,
    cnn_hits: u64,
    cnn_declines: u64,
    glyph_hits: u64,
    glyph_declines: u64,
    /// `ocr::tesseract_calls()` when the session opened: the engine's count
    /// is per process, the line's per session.
    tesseract_base: u64,
    /// Wall time spent in the probing branch (no lock held, the frame not
    /// skipped as static): the candidates, the board probe and the work of
    /// granting a lock. What the review of the Arcathlon days (2026-12-16)
    /// needed and could only infer from obs timestamps.
    probing: std::time::Duration,
}

impl SessionCounters {
    fn opened(tesseract_now: u64) -> Self {
        Self {
            tesseract_base: tesseract_now,
            ..Self::default()
        }
    }

    /// The two cost counters as both lines that end a session word them.
    fn cost(&self, tesseract_now: u64) -> String {
        format!(
            "{} tesseract calls, {} s probing",
            tesseract_now.saturating_sub(self.tesseract_base),
            self.probing.as_secs(),
        )
    }
}

/// The line a session that ends with its input (a VOD replay, a backfill,
/// a SIGTERM) logs instead of the close line. It carries the cost counters
/// too: a replay is where the probe's cost is measured, and its one session
/// never goes through the stream-offline close. It does not say "closed (",
/// so `scripts/daily-summary.sh` goes on not counting it.
fn session_ending_line(id: i64, c: &SessionCounters, tesseract_now: u64, identity: &str) -> String {
    format!(
        "session #{id} ending: identity {identity}; {}",
        c.cost(tesseract_now)
    )
}

/// The session-close line. Its wording up to the identity tally is what
/// `scripts/daily-summary.sh` greps ("glyph reader N read / M declined"), so
/// the counters added on 2026-12-16 go after it rather than among the rest.
fn session_close_line(
    id: i64,
    health: &db::SessionHealth,
    c: &SessionCounters,
    tesseract_now: u64,
    identity: &str,
) -> String {
    format!(
        "session #{id} closed ({} of {} frames read, {} layout events, {} OCR passes skipped as static, cnn reader {} read / {} declined, glyph reader {} read / {} declined; identity {}; {})",
        health.parsed,
        health.frames,
        health.events.len(),
        c.ocr_skipped,
        c.cnn_hits,
        c.cnn_declines,
        c.glyph_hits,
        c.glyph_declines,
        identity,
        c.cost(tesseract_now),
    )
}

pub async fn run(cfg: Config) -> Result<()> {
    let pool = db::open(&cfg.database.path)
        .await
        .with_context(|| format!("opening database {}", cfg.database.path))?;
    let (game, category) = load_game(&pool, &cfg).await?;
    info!(
        "tracking {game} [{category}] on twitch.tv/{}",
        cfg.stream.channel
    );

    let season_start = cfg.game.season_start_ms(util::unix_ms());
    let shared = Arc::new(Shared {
        game: RwLock::new((game, category)),
        status: RwLock::new(Status {
            phase: "IDLE".into(),
            ..Default::default()
        }),
        acts: cfg.game.act_list(),
        current_splits: RwLock::new(Vec::new()),
        record_label: cfg.game.record_label.clone(),
        // A configured season is tracked from its first day: nothing from
        // before it stands in as the time to beat.
        baseline_best_ms: RwLock::new(match season_start {
            Some(_) => None,
            None => cfg.game.baseline_best_ms(),
        }),
        season: season_start.map(|s| (cfg.game.name.clone(), s)),
    });

    let mut ocr_engine = OcrEngine::from_config(&cfg.ocr)?;
    let pre = PreprocessCfg::from(&cfg.timer);
    // The purpose-built digit reader for the timer, when configured; it
    // declines frames it is unsure of, which then go to tesseract as before.
    // One learned reader per layout (index 0 the base layout, then
    // `[[layouts]]` in order): the base weights, or the layout's own where
    // its timer is drawn differently.
    let cnn_readers: Vec<Option<crate::cnn::CnnReader>> = if cfg.timer.reader == "cnn" {
        let mut readers = Vec::with_capacity(cfg.layouts.len() + 1);
        let mut paths = vec![cfg.timer.cnn_weights.clone()];
        paths.extend(cfg.layouts.iter().map(|l| {
            l.cnn_weights
                .clone()
                .unwrap_or_else(|| cfg.timer.cnn_weights.clone())
        }));
        for (i, p) in paths.iter().enumerate() {
            let path = std::path::Path::new(p);
            let r = crate::cnn::CnnReader::load(path).with_context(|| {
                format!("timer.reader = \"cnn\" needs weights at {}", path.display())
            })?;
            if i == 0 || cfg.layouts[i - 1].cnn_weights.is_some() {
                info!(
                    "timer reader: learned net from {} ({})",
                    path.display(),
                    if i == 0 {
                        "base layout"
                    } else {
                        cfg.layouts[i - 1].name.as_str()
                    }
                );
            }
            readers.push(Some(r));
        }
        readers
    } else {
        (0..=cfg.layouts.len()).map(|_| None).collect()
    };
    let cnn_reader = cnn_readers[0].as_ref();
    // With the learned reader in front, the glyph reader is the second
    // opinion where its templates exist, and tesseract the last.
    let glyph_optional =
        cnn_reader.is_some() && std::path::Path::new(&cfg.timer.glyph_templates).exists();
    let glyph_reader = match cfg.timer.reader.as_str() {
        "glyph" | "cnn" if cfg.timer.reader == "glyph" || glyph_optional => {
            let path = std::path::Path::new(&cfg.timer.glyph_templates);
            let gr =
                crate::glyph::GlyphReader::load(path, cfg.timer.threshold).with_context(|| {
                    format!(
                        "timer.reader = \"glyph\" needs templates at {}",
                        path.display()
                    )
                })?;
            info!("timer reader: glyph templates from {}", path.display());
            Some(gr)
        }
        "tesseract" | "cnn" => None,
        other => anyhow::bail!("unknown timer.reader {other:?} (tesseract | glyph | cnn)"),
    };
    let mut tracker = Tracker::new(cfg.detection.clone());

    let (frame_tx, mut frame_rx) = mpsc::channel::<capture::CaptureEvent>(4);
    let cap = capture_cfg(&cfg);
    // A capture failure must surface as a non-zero exit with the session left
    // open, so a backfill chain sees the failure and the importer never takes
    // a truncated day for a complete one.
    let capture_error: Arc<std::sync::Mutex<Option<String>>> =
        Arc::new(std::sync::Mutex::new(None));
    let capture_error_w = capture_error.clone();
    tokio::spawn(async move {
        if let Err(e) = capture::capture_loop(cap, frame_tx).await {
            error!("capture loop died: {e:#}");
            *capture_error_w.lock().unwrap() = Some(format!("{e:#}"));
        }
    });

    let (announce_tx, announce_rx) = mpsc::unbounded_channel::<String>();
    if cfg.chat.enabled {
        let chat_channel = if cfg.chat.channel.trim().is_empty() {
            cfg.stream.channel.clone()
        } else {
            cfg.chat
                .channel
                .trim()
                .trim_start_matches('#')
                .to_ascii_lowercase()
        };
        let ctx = chat::ChatCtx {
            cfg: cfg.chat.clone(),
            channel: chat_channel,
            pool: pool.clone(),
            shared: shared.clone(),
        };
        tokio::spawn(async move {
            if let Err(e) = chat::run_chat(ctx, announce_rx).await {
                error!("chat task died: {e:#}");
            }
        });
    }
    let announce = cfg.chat.enabled && cfg.chat.announce;

    // Layouts: probe every layout's timer until one parses consistently, lock
    // to it, and re-probe if the locked layout's timer goes dark for a while
    // (scene switch mid-stream). Lock immediately if there's only one.
    // The geometry-free reader, when its weights are shipped: it finds a
    // timer in a pane no layout fits and reads crops the slot reader
    // declines. Without the file there is neither, as before.
    let any_reader = {
        let p = std::path::Path::new(&cfg.timer.any_weights);
        if p.exists() {
            match crate::gread::AnyReader::load(p) {
                Ok(r) => {
                    info!(
                        "timer reader: geometry-free net from {} (finds a timer no layout fits; reads what the slot reader declines)",
                        p.display()
                    );
                    Some(r)
                }
                Err(e) => {
                    warn!("geometry-free reader {} not loaded: {e:#}", p.display());
                    None
                }
            }
        } else {
            None
        }
    };
    let mut regs = regions(&cfg);
    let mut layout_names = layout_names(&cfg);
    // One layout more than the config has: "found", whose timer crop the
    // geometry-free finder places at run time on a pane no configured
    // layout fits (the week after the Big 20: Dragon Warrior II, Crystalis).
    // Until it is placed its crop is empty and it competes for nothing.
    // It inherits the base layout's other rectangles: they shape the pane
    // the header and rows are read from (`pane_rect` is their union), and
    // three days read right with them. What is NOT taken from them is a
    // counter reading: the inherited counter rectangle fell on a Dragon
    // Warrior II split row and read the "-6:57" delta as attempt 6, and
    // "16" where the pane said 1. See the counter pass.
    let found_layout = regs.len();
    regs.push(Regions {
        timer: (0, 0, 0, 0),
        ..regs[0].clone()
    });
    layout_names.push("found".to_string());
    let (uw, uh) = (regs[0].union.2, regs[0].union.3);
    // Probe candidates: each layout at its configured position, then at every
    // drift offset. Configured positions are read on every probe frame; the
    // offsets take turns (one per layout per frame), and any offset that has
    // parsed once is read every frame until it locks or fails.
    let offsets = drift_offsets(&cfg.layout_search);
    let mut cands: Vec<Candidate> = Vec::new();
    for (i, r) in regs.iter().enumerate() {
        cands.push(Candidate {
            layout: i,
            off: (0, 0),
            regs: r.clone(),
            streak: 0,
            last: None,
            moved: false,
        });
        // The found layout sits where the finder puts it and nowhere else.
        if i == found_layout {
            continue;
        }
        for &off in &offsets {
            if let Some(sr) = shifted(r, off) {
                cands.push(Candidate {
                    layout: i,
                    off,
                    regs: sr,
                    streak: 0,
                    last: None,
                    moved: false,
                });
            }
        }
    }
    // Where the finder last saw a timer, and on how many looks running.
    let mut found_last: Option<((u32, u32), u32)> = None;
    let mut active_layout: usize = 0;
    let mut active_regs: Regions = regs[0].clone();
    let mut active_off: (i32, i32) = (0, 0);
    // The layout lock: which layout holds it and by what right, and the
    // judges that let it go. One candidate (a single layout with no drift
    // search) is locked from the start and never let go.
    let mut lock = LockState::new(
        LockCfg::with_dark_frames(cfg.layout_search.dark_frames_search),
        cands.len(),
    );
    let mut probe_rr: usize = 0;
    // Fine drift while locked: where the digits SHOULD sit inside each
    // layout's timer crop — right edge at ~94% of the width, vertically
    // centred, which is how every calibrated crop places them. Learning the
    // anchor from the first lock instead would enshrine a bad lock: digits
    // clipped at the crop edge would be "corrected" back to the edge, the
    // timer would keep going dark, and the layout probe would thrash.
    // The anchor must always describe the CURRENT timer crop: it is recomputed
    // whenever the crop changes shape (a lock restores the configured crop, a
    // growth enlarges it, a re-anchor keeps the grown one). A stale anchor
    // from a taller crop, measured against the configured one, reads as a
    // fabricated drift of several pixels on every frame.
    let anchor_of = |r: R| -> (i32, i32) {
        (
            (r.2 as f32 * 0.94).round() as i32,
            (r.3 as f32 * 0.47).round() as i32,
        )
    };
    let mut anchors: Vec<Option<(i32, i32)>> = regs
        .iter()
        .map(|r| {
            Some((
                (r.timer.2 as f32 * 0.94).round() as i32,
                (r.timer.3 as f32 * 0.47).round() as i32,
            ))
        })
        .collect();
    // (dx, dy, last glyph of the reading it came from)
    let mut drift_hits: Vec<(i32, i32, char)> = Vec::new();
    // Eight seconds of agreeing measurements before a re-anchor, whatever the
    // frame rate: counted in frames, 2 fps re-anchored twice as eagerly and
    // churned (19 lock events in 40 minutes against 2 at 1 fps).
    let drift_hits_needed = (8 * cfg.stream.fps.max(1)) as usize;
    let mut drift_warned = false;
    // Previous frame (brightest-channel union) and what the timer read on it:
    // an unchanged timer crop reuses the reading instead of paying for OCR,
    // and a fully static union skips the probe entirely.
    let mut prev_bright: Option<GrayImage> = None;
    let mut last_text = String::new();
    // Static skips, reader hits and declines, tesseract calls and probing
    // time for the open session (see `SessionCounters`).
    let mut session_counts = SessionCounters::opened(ocr::tesseract_calls());
    // Wall time of the timer read path per non-static frame, reported every
    // 600 frames when NG_TIMING is set (a replay is the place to read it).
    let (mut frame_cost_ns, mut frame_cost_n) = (0u128, 0u32);
    // Frames the glyph reader read, and frames it left to tesseract, over a
    // window reset every few hundred frames to notice a theme or font the
    // templates do not cover (the session's totals are in `session_counts`).
    let (mut glyph_win_hits, mut glyph_win_declines) = (0u64, 0u64);
    // Consecutive probe frames skipped as static; capped so a frozen timer
    // is still found.
    let mut static_probe_skips: u32 = 0;
    // When the layouts were last probed, for the slow watch kept under an
    // event board (`held_probe_waits`).
    let mut last_held_probe_t: i64 = i64::MIN / 2;
    // Lock quality: reads judged per 60 frames, and consecutive reads whose
    // glyphs touched the crop edge.
    // The splits column as of its last read, and what it said: while the
    // column hasn't changed the previous values are fed again (the tracker
    // still gets its confirmations) without another six OCR calls.
    let mut last_splits_crop: Option<GrayImage> = None;
    let mut last_splits_values: Vec<Option<i64>> = Vec::new();
    // Splits/counter rectangles measured from the frame at the last lock, or
    // adopted since from the periodic pane read; and a measurement that
    // disagreed with it once, waiting for a second that agrees with it.
    let mut pane_geom: Option<PaneGeometry> = None;
    let mut geom_pending: Option<PaneGeometry> = None;
    // Pane reads taken on the short cadence since the geometry was last
    // settled: a layout with no counter to find must not pay for two OCR
    // passes every 10 s all day.
    let mut provisional_reads: u32 = 0;
    // The same rectangles in union coordinates, plus where the digits were
    // (absolute) when first measured after that lock: a re-anchor moves them
    // by the digits' real displacement, never by our crop correction.
    let mut geom_abs: Option<(Option<R>, Option<R>, Option<R>)> = None;
    let mut geom_ink_abs: Option<(i32, i32)> = None;
    // The frames that establish `geom_ink_abs`: the ink's right edge sits a
    // few pixels left or right depending on the final digit, so one frame
    // is a poor reference and the median of several is taken instead.
    let mut geom_ink_samples: Vec<(i32, i32)> = Vec::new();
    // Capture health for the open session, flushed to its row every minute.
    let mut health = db::SessionHealth::default();
    let mut last_health_flush_t: i64 = i64::MIN / 2;
    let fine_drift = cfg.layout_search.drift_px > 0;
    let epoch = Instant::now();
    let mut current: Option<CurrentRun> = None;
    let mut splits_tracker: Option<crate::splits::SplitsTracker> = None;
    let mut last_splits_read_t: i64 = i64::MIN / 2;
    let splits_every_ms = (cfg.splits.read_every_secs * 1000) as i64;
    let pre_splits = ocr::PreprocessCfg {
        upscale: cfg.timer.upscale,
        threshold: cfg.splits.threshold,
        invert: cfg.splits.invert,
        auto_threshold: false,
    };
    let pre_counter = ocr::PreprocessCfg {
        upscale: cfg.timer.upscale,
        threshold: cfg.attempts_counter.threshold,
        invert: cfg.attempts_counter.invert,
        auto_threshold: false,
    };
    // The run loop's latest adopted counter for the TRACKED game and when:
    // what the identity gate falls back to when the pane pass cannot see the
    // counter (`with_counter`).
    let mut last_counter_seen: Option<(i64, i64)> = None;
    // Which attempt-counter reading to believe (see counter.rs), one tracker
    // per (game, category): every splits file has its own counter, and a
    // practice game's numbers are a sequence of their own. Seeded on first
    // use with the highest number already recorded for that game.
    let mut counters: std::collections::HashMap<(String, String), crate::counter::CounterTracker> =
        std::collections::HashMap::new();
    let mut last_counter_read_t: i64 = i64::MIN / 2;
    // Reference times the layout advertises (Sum of Best, season best, PB,
    // WR), seeded with what a previous run already persisted so a restart
    // does not re-announce them.
    let mut refs = RefTracker::default();
    for kind in [
        RefKind::SumOfBest,
        RefKind::SeasonBest,
        RefKind::LifetimePb,
        RefKind::WorldRecord,
    ] {
        if let Some(v) = db::get_setting(&pool, kind.setting_key())
            .await?
            .and_then(|s| s.parse::<i64>().ok())
        {
            refs.mark(kind, v);
            // Marking it recorded stops the value being re-announced, but the
            // record to beat has to be adopted here too: re-sighting an
            // already-stored value never fires again, so without this the
            // layout's season best would silently revert to the config value
            // on every restart.
            // Not one read before the season in force began: he resets
            // his splits with the season, and that row was the last one's.
            if kind == RefKind::SeasonBest {
                let read_at = db::get_setting(&pool, SEASON_BEST_AT_KEY)
                    .await?
                    .and_then(|s| s.parse::<i64>().ok());
                if db::season_reading_stands(read_at, season_start) {
                    info!(
                        "{} to beat is {} (read from the layout previously)",
                        cfg.game.record_label,
                        format_ms(v)
                    );
                    *shared.baseline_best_ms.write().await = Some(v);
                } else {
                    info!(
                        "{} {} was read from the layout before this season began; the time to beat is the best finish since",
                        cfg.game.record_label,
                        format_ms(v)
                    );
                }
            }
        }
    }
    let mut last_sob_read_t: i64 = i64::MIN / 2;
    // What the unnamed-pane judge remembers across locks: when it last let
    // one go, the layout it shunned, whether the lock in force is its own
    // choice, and when the pane last named anything (`lock::Judge`).
    let mut judge = Judge::default();
    // Since when no layout has held the timer, and when that was last said.
    let mut probing_since: Option<(i64, i64)> = None;
    // The attempt counter as the pane pass last read it off the header line,
    // and when. The counter crop is read every two seconds at the crop's
    // upscale and the header line once a minute at the pane's; where the two
    // disagree within two minutes the crop is the one that moved (a re-lock
    // twelve pixels up read Kid Klown's 14 as 44 on nine attempts while the
    // header line read 14 through 28 on two hundred passes).
    let mut last_header_counter: Option<(i64, i64)> = None;
    // The game the layout says it is timing, and whether runs may be
    // recorded from it. The verdict comes from the board (see `identity`),
    // fingerprinted against the configured game and the highest attempt
    // that game has already been seen at — its counter cannot go back
    // below that without being another splits file.
    let mut pane_game: Option<String> = None;
    let tracked_floor = db::max_ls_attempt(&pool, &cfg.game.name, &cfg.game.category).await?;
    let fingerprint = identity::Fingerprint::of(&cfg, tracked_floor);
    let mut pane_identity = identity::Identity::new(&cfg);
    // Where a run goes when the pane is timing something else, with
    // `follow_title = "track"`. Set by `apply_identity` on every pane pass
    // and read when a run CLOSES, so a run is filed under whatever the
    // board said last rather than whatever it said 1.5 s after the timer
    // started moving.
    let mut foreign_target: Option<ForeignRun> = None;
    // Passes running on which the header read as another game (not this
    // one, nor a fragment of it): what keeps a run closing under such a
    // header from being filed as the tracked game.
    let mut pane_other_passes: u32 = 0;
    // The header readings a game no roster lists is named from, under
    // `follow_title = "any"`.
    let mut title_vote = identity::TitleVote::default();
    title_vote.know_categories(db::known_categories(&pool).await.unwrap_or_default());
    title_vote.know_games(known_games(&pool, &cfg).await);
    // The last identity reading logged, so a verdict is reported when it
    // changes rather than once a minute for hours.
    let mut pane_identity_shape: Option<String> = None;
    // Every distinct reading this session has produced, so each is
    // recorded once however often it recurs.
    let mut pane_identity_seen: std::collections::HashSet<String> = Default::default();
    // The board reader's last snapshot, in shadow mode.
    let mut last_board_snapshot: Option<board::Snapshot> = None;
    // A foreign run's frozen timer, held with the frame time it froze at
    // until the next pane pass decides whether it finished or paused (see
    // the freeze block ahead of the event loop).
    let mut held_freeze: Option<(Event, i64)> = None;
    // A close the fabrication rule would drop, arriving within a minute and
    // a half of a lock switch and before the new layout's first pane pass:
    // held for one forced pane pass, which names the pane the run was on,
    // and re-injected. The run in progress at every change of game — the
    // first Pac-Mania of 2026-10-19, 10:21 — closed nineteen seconds after
    // the judge switched layouts and was dropped as unfilable.
    let mut held_close: Option<(Event, i64)> = None;
    let mut last_lock_switch_t: i64 = i64::MIN / 2;
    // The marathon in progress, when the board is one a `[[games]]` entry
    // asks to track by completions, the tag its session was given, and how
    // many consecutive pane passes read a board belonging to another game.
    // The title goes unread on plenty of passes and that is not evidence of a
    // change, so only a board that reads as somebody else ends a marathon.
    let mut marathon: Option<marathon::Marathon> = None;
    let mut marathon_tag: Option<String> = None;
    let mut not_marathon: u32 = 0;
    // And how many consecutive passes have read the board of an event not
    // yet being tracked: an event is taken up on several agreeing, the way
    // it is let go.
    let mut marathon_hits: u32 = 0;
    // An event board no entry tracks by its rows (an Arcathlon, live): the
    // timer is fed nothing while one is up, exactly as under a tracked one,
    // and nothing is recorded at all. See `marathon::sighting`.
    let mut untracked = marathon::Untracked::default();
    // While a marathon board is up the timer is the event's running total: it
    // never resets and finishing a game does not happen to it, so the run
    // state machine is fed nothing and records nothing. The board does the
    // recording.
    let mut marathon_active = false;
    // The marathon total as last read, and when: the completion cross-check
    // wants the timer itself, since the state machine is fed nothing while a
    // marathon board is up and its smoothed clock stops. Only readings the
    // clock could have made get in — see `sanity::Monotone`, and the
    // broadcasts where a dead timer went on being parsed into numbers that
    // vetoed every completion left in the day.
    let mut last_timer_seen: Option<(i64, i64)> = None;
    let mut timer_clock = sanity::Monotone::new();

    // Recorded sources (vod/file) may decode much faster than realtime, so
    // the state machine is ticked by frame index instead of wall clock —
    // detection becomes deterministic and independent of processing speed.
    let recorded = cfg.stream.source.is_recorded();
    let mut marathon_keep = MarathonKeep::new(&cfg, !recorded);
    let frame_interval_ms = 1000 / cfg.stream.fps as i64;
    let mut frame_idx: i64 = 0;

    // Base timestamp for logging recorded runs on the original broadcast
    // timeline: config wins, else Twitch's createdAt for VODs, else the
    // analysis clock.
    let time_base: Option<i64> = if recorded {
        match cfg.stream.recorded_start_ms()? {
            Some(ms) => Some(ms),
            None if cfg.stream.source == crate::config::SourceKind::Vod => {
                let http = reqwest::Client::new();
                match crate::twitch_hls::vod_created_at(&http, &cfg.stream.vod_id).await {
                    Ok(Some(ms)) => {
                        info!("vod broadcast started {}", util::datetime_of_ms(ms));
                        Some(ms)
                    }
                    // Without the broadcast start every run of the VOD would
                    // be dated today, and an import would then replace
                    // today's live data with it. Refuse rather than guess.
                    Ok(None) => anyhow::bail!(
                        "vod {} has no createdAt; set stream.recorded_start",
                        cfg.stream.vod_id
                    ),
                    Err(e) => {
                        return Err(e.context("fetching the vod's broadcast start time"));
                    }
                }
            }
            None => None,
        }
    } else {
        None
    };
    // Frame 0 is `start_secs` into the recording when seeking.
    let time_base = time_base.map(|b| b + (cfg.stream.start_secs * 1000.0) as i64);

    let mut obs_log = match &cfg.debug.obs_log {
        Some(path) => Some(std::io::BufWriter::new(
            std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(path)
                .with_context(|| format!("opening debug.obs_log {path}"))?,
        )),
        None => None,
    };
    // Not a buffered writer: a pane pass is a once-a-minute event and the
    // point of the file is to be readable while the bot runs.
    crate::textnet::set_canvas(cfg.stream.canvas_w);
    let board_log = cfg.debug.board_log.clone();
    if let Some(path) = &board_log {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .with_context(|| format!("opening debug.board_log {path}"))?;
    }

    // One sessions row per broadcast: opened on the first frame, closed when
    // the channel goes offline (or on shutdown/end of input).
    let mut session_id: Option<i64> = None;
    // A live session's VOD is looked up when the session opens; Twitch creates
    // the archive a little after a stream starts, so a miss is retried at this
    // frame time, a few times.
    let mut session_vod_retry: Option<(i64, u32)> = None;
    let session_label = match cfg.stream.source {
        crate::config::SourceKind::Vod => format!("vod {}", cfg.stream.vod_id),
        crate::config::SourceKind::File => cfg.stream.input.clone(),
        _ => cfg.stream.channel.clone(),
    };
    let session_source = match cfg.stream.source {
        crate::config::SourceKind::Hls => "hls",
        crate::config::SourceKind::Streamlink => "streamlink",
        crate::config::SourceKind::Vod => "vod",
        crate::config::SourceKind::File => "file",
    };
    let mut last_t: i64 = 0;

    // Sessions from a previous process that never closed (crash, SIGKILL)
    // would otherwise stay "live" forever — the site's live-deploy gate and
    // the importer both key on that.
    match db::close_stale_sessions(&pool).await {
        Ok(0) => {}
        Ok(n) => info!("closed {n} stale session(s) left open by an earlier process"),
        Err(e) => warn!("could not close stale sessions: {e:#}"),
    }

    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    // The supervisor and the idle-restart helper stop the bot with SIGTERM;
    // it must shut down as cleanly as on Ctrl-C (session closed, health
    // flushed), not vanish mid-write.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .context("installing SIGTERM handler")?;
    let mut sighup = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
        .context("installing SIGHUP handler")?;
    loop {
        let aside_due = marathon_keep.aside.as_ref().map(|a| a.deadline);
        let event = tokio::select! {
            _ = async move {
                match aside_due {
                    Some(d) => tokio::time::sleep_until(d).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                // The board never came back: the event set aside is closed
                // as the broadcast's end, a finish on its last pass filed.
                if let Some(a) = marathon_keep.end_aside() {
                    let mut m = a.tracker;
                    let late = m.close(a.since_ms);
                    let unmatched = m.unmatched();
                    file_completions(&pool, a.session_id, &mut health, a.since_ms, unmatched, late).await;
                    info!(
                        "marathon set aside {} min ago and its board never came back: closed ({})",
                        marathon::ASIDE_GRACE_MS / 60_000,
                        m.describe()
                    );
                }
                continue;
            }
            _ = &mut ctrl_c => {
                info!("shutting down");
                break;
            }
            _ = sigterm.recv() => {
                info!("SIGTERM: shutting down");
                break;
            }
            _ = sighup.recv() => {
                info!("SIGHUP: shutting down");
                break;
            }
            maybe = frame_rx.recv() => match maybe {
                Some(ev) => ev,
                None => break,
            },
        };
        let raw = match event {
            capture::CaptureEvent::Frame(raw) => raw,
            capture::CaptureEvent::StreamOffline => {
                let wall_now = time_base.map(|b| b + last_t).unwrap_or_else(util::unix_ms);
                // Broadcast is over: a run still in progress is a DNF.
                if current.is_some() {
                    let last_ms = tracker.smoothed_now(last_t).unwrap_or(0);
                    let ev = Event::Reset {
                        last_ms,
                        reason: crate::state::ResetReason::Disappeared,
                    };
                    if close_would_fabricate(
                        pane_identity.ok() && pane_identity.tally().clear > 0,
                        pane_other_passes >= FOREIGN_PANE_PASSES,
                        current.as_ref().is_some_and(|c| c.orphaned),
                        current.as_ref().and_then(|c| c.foreign.as_ref()),
                        &ev,
                    ) {
                        // What was dropped and why, after the old text
                        // (kept first for anything that greps it). No
                        // transition here, as before: the log line only.
                        let cause = DropCause::at_close(
                            pane_identity.ok(),
                            pane_identity.tally().clear > 0,
                            pane_other_passes,
                            current.as_ref().is_some_and(|c| c.orphaned),
                        );
                        let facts = current.as_ref().map(|run| {
                            drop_facts(
                                Some(&ev),
                                None,
                                run,
                                last_counter_seen
                                    .filter(|&(_, at)| last_t - at <= 120_000)
                                    .map(|(v, _)| v),
                            )
                        });
                        warn!(
                            "dropping the run open at stream end: the gate had convicted the board and nothing names it; cause: {}; {}",
                            cause.describe(),
                            facts.unwrap_or_default()
                        );
                        current = None;
                    } else if let Err(e) = handle_event(
                        &pool,
                        &shared,
                        &announce_tx,
                        announce,
                        &mut current,
                        // Same rule as the frame loop: a run the gate has
                        // convicted with nothing to file it under is dropped,
                        // not written as the tracked game's.
                        //
                        // The stream ended: whatever board was up is gone. No
                        // current target, so the close uses the one the run has
                        // carried — a Die Hard attempt cut off by the stream
                        // ending is a Die Hard reset, not a Ninja Gaiden one.
                        None,
                        ev,
                        wall_now,
                    )
                    .await
                    {
                        warn!("failed to record end-of-stream reset: {e:#}");
                    }
                    tracker = Tracker::new(cfg.detection.clone());
                }
                // A marathon belongs to the broadcast it was run in. Left in
                // force it outlives the stream, and since it suspends the
                // timer the NEXT broadcast records nothing until three pane
                // passes read somebody else's board — minutes of a Ninja
                // Gaiden morning thrown away, and if the next day is another
                // marathon its slots, names and baselines are laid over the
                // new board. A stream that only blipped re-establishes the
                // event from `db::marathon_filed` when the board comes back,
                // which is what that reconcile is for, and the new session
                // gets its own tag.
                if let Some(m) = marathon.take() {
                    // Not closed yet: a stream that only dropped comes back
                    // to the same board, and the tracker carries on with it
                    // (`MarathonKeep`). Closed only if the board does not
                    // return within the grace, when a finish on its last
                    // pass, with no second one coming, is filed.
                    info!(
                        "marathon set aside with the broadcast, for {} min: {}",
                        marathon::ASIDE_GRACE_MS / 60_000,
                        m.describe()
                    );
                    marathon_keep.set_aside(Aside {
                        tracker: m,
                        since_ms: wall_now,
                        deadline: tokio::time::Instant::now()
                            + std::time::Duration::from_millis(marathon::ASIDE_GRACE_MS as u64),
                        session_id,
                    });
                }
                marathon_tag = None;
                not_marathon = 0;
                marathon_hits = 0;
                marathon_active = false;
                untracked.clear();
                // The judge starts fresh if the stream stays gone a quarter
                // hour (`Judge::resume`, on the next frame).
                judge.offline(last_t);
                // The next broadcast's timer is a different clock; holding
                // this one's last reading would cost the new one the few
                // frames it takes to be believed.
                last_timer_seen = None;
                timer_clock = sanity::Monotone::new();
                if let Some(id) = session_id.take() {
                    // The tally goes in with the events, not only in the
                    // log: reading how often each shape came up across a
                    // week of broadcasts is the whole point of counting
                    // them, and the log rotates.
                    health.event(wall_now, "identity-tally", pane_identity.tally().describe());
                    if let Err(e) = db::update_session_health(&pool, id, &health).await {
                        warn!("failed to update session health: {e:#}");
                    }
                    if let Err(e) = db::close_session(&pool, id, wall_now).await {
                        warn!("failed to close session {id}: {e:#}");
                    } else {
                        info!(
                            "{}",
                            session_close_line(
                                id,
                                &health,
                                &session_counts,
                                ocr::tesseract_calls(),
                                &pane_identity.tally().describe(),
                            )
                        );
                    }
                }
                continue;
            }
        };

        let Some(union_rgb) = RgbImage::from_raw(uw, uh, raw) else {
            warn!("dropped a frame with unexpected size");
            continue;
        };
        // Two grayscales of the same crop: luma for the splits column and
        // pane analysis, brightest channel for the timer/counter/SoB.
        let union_img = to_luma(&union_rgb);
        let union_bright = to_bright(&union_rgb);
        let t = if recorded {
            frame_idx * frame_interval_ms
        } else {
            epoch.elapsed().as_millis() as i64
        };
        frame_idx += 1;
        judge.resume(t);
        // OCR the timer. When locked, only the active position is read; while
        // probing, candidate positions are read too and the first to parse
        // consistently on five looks becomes the active position.
        let mut text = String::new();
        let mut ink: Option<(i32, i32)> = None;
        let mut frame_static = false;
        // The fallback threshold that rescued this frame's read, if any.
        let mut retry_thr: Option<u8> = None;
        // Which reader produced this frame's text ("" when none ran: a
        // static frame repeats the last reading).
        let mut reader_used = "";
        // An OCR failure must not be cached as "the reading": forget the
        // previous frame so the next one is read again.
        let mut ocr_failed = false;
        let running = tracker.phase_name() == "RUNNING";
        if lock.locked() {
            let r = active_regs.timer;
            if prev_bright
                .as_ref()
                .is_some_and(|p| !region_changed(p, &union_bright, r))
            {
                // Same pixels as last frame: same reading, no OCR.
                text = last_text.clone();
                frame_static = true;
                session_counts.ocr_skipped += 1;
            } else {
                let g = image::imageops::crop_imm(&union_bright, r.0, r.1, r.2, r.3).to_image();
                // The learned reader takes the luma crop, as it was trained
                // (ffmpeg's gray): the brightest channel, which suits
                // tesseract on a white timer, flattens the race total's navy
                // on light blue, and on a September 24 replay left 120-310
                // frames in ten minutes to tesseract that luma leaves 15-43.
                let g_luma = image::imageops::crop_imm(&union_img, r.0, r.1, r.2, r.3).to_image();
                let frame_t0 = std::time::Instant::now();
                // NG_DUMP_TIMER=1: save the raw timer crop every 25 frames (for
                // threshold tuning against real pixels) and log what Otsu
                // would have chosen for it. NG_DUMP_TIMER=all: every frame —
                // the training corpus for the glyph reader, labelled by the
                // observation log written for the same frame.
                let dump = std::env::var("NG_DUMP_TIMER").ok();
                if dump
                    .as_deref()
                    .is_some_and(|v| v == "all" || frame_idx % 25 == 0)
                {
                    // Beside the observation log when there is one, so a
                    // replay directory is a corpus as it stands and parallel
                    // replays do not overwrite each other's frames.
                    let dir = cfg
                        .debug
                        .obs_log
                        .as_deref()
                        .and_then(|p| std::path::Path::new(p).parent())
                        .filter(|d| !d.as_os_str().is_empty())
                        .map(|d| d.join("calibration"))
                        .unwrap_or_else(|| "calibration".into());
                    let _ = std::fs::create_dir_all(&dir);
                    let _ = g.save(dir.join(format!("timer-{frame_idx}.png")));
                    // And the luma crop the learned readers are given, which
                    // is not the brightest-channel one tesseract gets: what a
                    // net declined is looked at in the pixels it saw.
                    if dump.as_deref() == Some("all") {
                        let _ = g_luma.save(dir.join(format!("luma-{frame_idx}.png")));
                    }
                    debug!(
                        "timer crop {frame_idx} dumped; otsu would pick {:?}, configured {}",
                        ocr::otsu_threshold(&g),
                        pre.threshold
                    );
                }
                // The glyph reader gets the raw crop first; tesseract only
                // sees the frames it declines — or reads as something the
                // parser will not take, which counts as a decline. Its boxes
                // are in crop pixels, tesseract's in the upscaled image, so
                // scale to match.
                // The learned reader first; the glyph reader only sees the
                // frames it declines, and tesseract those the glyph reader
                // declines in turn.
                let cnn_reader = cnn_readers.get(active_layout).and_then(|r| r.as_ref());
                let cnn_hit = cnn_reader
                    .and_then(|r| r.read(&g_luma))
                    .filter(|rd| parse_timer_text(&rd.text).is_some());
                if cnn_reader.is_some() {
                    if cnn_hit.is_some() {
                        session_counts.cnn_hits += 1;
                    } else {
                        session_counts.cnn_declines += 1;
                    }
                }
                // Which of the geometry-free reader and the glyph templates reads
                // first depends on whose pane this is. The templates are cut
                // from this streamer's own configured panes and read them
                // best; on a found pane (Dragon Warrior II's font) they read
                // resets that never were, so there the geometry-free reader
                // goes first. The other way round on a configured pane, the
                // geometry-free reader read Excitebike's 11.89 as 17.39 once
                // in a thousand frames, and each one was a desync reset and a
                // run filed twice.
                let read_any = || {
                    any_reader
                        .as_ref()
                        .and_then(|r| r.read(&g_luma).or_else(|| r.read(&g)))
                        .filter(|rd| parse_timer_text(&rd.text).is_some())
                };
                let read_glyph = || {
                    glyph_reader
                        .as_ref()
                        .and_then(|gr| gr.read(&g))
                        .filter(|rd| parse_timer_text(&rd.text).is_some())
                };
                let any_first = active_layout == found_layout;
                let (any_hit, glyph_hit) = if cnn_hit.is_some() {
                    (None, None)
                } else if any_first {
                    let a = read_any();
                    let gl = if a.is_some() { None } else { read_glyph() };
                    (a, gl)
                } else {
                    let gl = read_glyph();
                    let a = if gl.is_some() { None } else { read_any() };
                    (a, gl)
                };
                if glyph_reader.is_some() && cnn_hit.is_none() && any_hit.is_none() {
                    if glyph_hit.is_some() {
                        session_counts.glyph_hits += 1;
                        glyph_win_hits += 1;
                    } else {
                        session_counts.glyph_declines += 1;
                        glyph_win_declines += 1;
                    }
                    if glyph_win_hits + glyph_win_declines >= 600 {
                        if glyph_win_declines > glyph_win_hits {
                            // Under a lock the board holds the timer is the
                            // marathon total, H:MM:SS in a font the templates
                            // were never cut for, and the tracker does not
                            // read it: a fact for the debug log, not a
                            // warning every five minutes for five hours.
                            if lock.is_board() {
                                debug!(
                                    "glyph reader declined {} of the last {} timer frames under the board's lock",
                                    glyph_win_declines,
                                    glyph_win_hits + glyph_win_declines
                                );
                            } else {
                                warn!(
                                    "glyph reader declined {} of the last {} timer frames (tesseract read them): a theme or font the templates do not cover? see README on retraining",
                                    glyph_win_declines,
                                    glyph_win_hits + glyph_win_declines
                                );
                            }
                        }
                        glyph_win_hits = 0;
                        glyph_win_declines = 0;
                    }
                }
                let ocr_result = match (&cnn_hit, &any_hit, &glyph_hit) {
                    (Some(rd), _, _) => {
                        reader_used = "cnn";
                        let up = pre.upscale.max(1);
                        let (x, y, w, h) = rd.ink;
                        Ok((rd.text.clone(), Some((x * up, y * up, w * up, h * up))))
                    }
                    (None, Some(rd), _) => {
                        reader_used = "any";
                        let up = pre.upscale.max(1);
                        let (x, y, w, h) = rd.ink;
                        Ok((rd.text.clone(), Some((x * up, y * up, w * up, h * up))))
                    }
                    (None, None, Some(rd)) => {
                        reader_used = "glyph";
                        let up = pre.upscale.max(1);
                        let x0 = rd.boxes.iter().map(|b| b.x).min().unwrap_or(0);
                        let y0 = rd.boxes.iter().map(|b| b.y).min().unwrap_or(0);
                        let x1 = rd.boxes.iter().map(|b| b.x + b.w).max().unwrap_or(0);
                        let y1 = rd.boxes.iter().map(|b| b.y + b.h).max().unwrap_or(0);
                        Ok((
                            rd.text.clone(),
                            Some((x0 * up, y0 * up, (x1 - x0) * up, (y1 - y0) * up)),
                        ))
                    }
                    (None, None, None) => {
                        {
                            reader_used = "tess";
                            // The upscaled, thresholded image is tesseract's, and
                            // is built only when tesseract reads: the glyph reader
                            // took the raw crop, and the ink edge below is measured
                            // at the crop's own scale.
                            ocr_engine
                                .recognize_boxed(&ocr::to_png(&ocr::preprocess(&g, &pre))?)
                                .await
                        }
                    }
                };
                // Where the run's clock puts the timer on this frame (`t` is
                // the text inside the match).
                let clock_now = tracker.smoothed_now(t);
                match ocr_result {
                    Ok((t, bbox)) => {
                        let mut bbox = bbox;
                        text = t.trim().to_string();
                        // A read that did not parse gets a second chance at
                        // each fallback threshold: the themes want different
                        // cutoffs (60 for one, 75 for the other), and this
                        // pays for the extra OCR only on frames that failed.
                        if parse_timer_text(&text).is_none() {
                            for &th in &cfg.timer.retry_thresholds {
                                let alt = ocr::PreprocessCfg {
                                    threshold: th,
                                    auto_threshold: false,
                                    ..pre.clone()
                                };
                                let proc2 = ocr::preprocess(&g, &alt);
                                if let Ok((t2, b2)) =
                                    ocr_engine.recognize_boxed(&ocr::to_png(&proc2)?).await
                                {
                                    let t2 = t2.trim().to_string();
                                    if parse_timer_text(&t2).is_some() {
                                        text = t2;
                                        bbox = b2;
                                        retry_thr = Some(th);
                                        break;
                                    }
                                }
                            }
                        }
                        last_text = text.clone();
                        // A trailing "1" is a narrow glyph: its ink ends ~9px
                        // short of the other digits' right edge, and at 2 fps the
                        // hundredths digit repeats for many frames, which would
                        // read as a consistent shift. Measure on other digits.
                        // Measured at the crop's own scale: the same threshold
                        // as tesseract's image without the 4x resample that
                        // only tesseract needs — sixteen times fewer pixels
                        // for the one thing computed on every frame. Boxes
                        // from tesseract are in its upscaled image.
                        let proc1 = ocr::preprocess(
                            &g,
                            &ocr::PreprocessCfg {
                                upscale: 1,
                                ..pre.clone()
                            },
                        );
                        let ext = ink_extent(&proc1, bbox.map(|b| b.0 / pre.upscale.max(1)), 1);
                        frame_cost_ns += frame_t0.elapsed().as_nanos();
                        frame_cost_n += 1;
                        if frame_cost_n >= 600 {
                            if std::env::var_os("NG_TIMING").is_some() {
                                info!(
                                    "timer path: {:.2} ms per read frame over {} frames",
                                    frame_cost_ns as f64 / frame_cost_n as f64 / 1e6,
                                    frame_cost_n
                                );
                            }
                            frame_cost_ns = 0;
                            frame_cost_n = 0;
                        }
                        let legible = parse_timer_text(&text).is_some();
                        if fine_drift && legible && drift_measurable(&text) {
                            ink = ext.map(|e| (e.right, e.cy()));
                        }
                        // Digits against the crop edge: the position is wrong
                        // even if the text parsed. Count it against the lock —
                        // unless the value is the one the run's clock expects
                        // and the position has proved itself, which the lock
                        // decides (`LockState::timer_clipped`): a digit cut
                        // off by the edge is a different number, and this is
                        // not one. Only at the left edge, though, where what
                        // the edge takes is a leading digit: at the right
                        // it takes the fraction, and "12:14" for 12:14.8
                        // agrees with any clock (`Ink::clipped_left_only`).
                        let agrees = ext.is_some_and(|e| e.clipped_left_only(r.2, r.3))
                            && parse_timer_text(&text)
                                .zip(clock_now)
                                .is_some_and(|(v, s)| (v - s).abs() <= CLIPPED_AGREES_MS);
                        lock.timer_clipped(
                            legible,
                            ext.is_some_and(|e| e.clipped(r.2, r.3)),
                            agrees,
                        );
                        // No automatic enlargement of the crop around tall
                        // digits: a taller crop takes in the row of text
                        // under the timer, and tesseract then drops the small
                        // hundredths ("3." for 3.45) on frame after frame.
                        // Measured on Jul 29: the grown crop lost two runs the
                        // configured one caught. Clipped locks are handled by
                        // the digit-band extent and the poor-lock re-probe.
                    }
                    Err(e) => {
                        warn!("ocr failed: {e:#}");
                        ocr_failed = true;
                    }
                }
            }
        } else if held_probe_waits(untracked.in_force(), running, t - last_held_probe_t) {
            // An event board holds the timer and no layout holds the lock:
            // the probe keeps a slow watch (see `held_probe_waits`). Counted
            // and logged as the unchanged frame's skip is.
            frame_static = true;
            session_counts.ocr_skipped += 1;
        } else if !running
            && static_probe_skips < 3
            && prev_bright
                .as_ref()
                .is_some_and(|p| !region_changed(p, &union_bright, (0, 0, uw, uh)))
        {
            // Nothing on screen changed since the last probe. Skip it — but
            // not indefinitely: a frozen timer (idle at -5.00, or a finish
            // that happened during an ad) is static too and must still be
            // found, so the probe runs at least every fourth frame, and every
            // frame while a run is in progress.
            frame_static = true;
            session_counts.ocr_skipped += 1;
            static_probe_skips += 1;
        } else {
            let probe_t0 = Instant::now();
            static_probe_skips = 0;
            last_held_probe_t = t;
            let mut to_read: Vec<usize> = Vec::new();
            for (ci, c) in cands.iter().enumerate() {
                let base = c.off == (0, 0) && c.regs.timer.2 > 0;
                let active = c.layout == active_layout && c.off == active_off && c.regs.timer.2 > 0;
                let hot = !base && c.streak > 0;
                if base || active || hot {
                    to_read.push(ci);
                }
            }
            // Offset candidates take turns: one per layout per frame, two for
            // the layout that was active — a nudge of the same scene is far
            // likelier than a scene switch, and layouts whose timers overlap
            // would otherwise race to explain the same digits.
            let n_off = offsets.len().max(1);
            let turn = probe_rr % n_off;
            probe_rr = probe_rr.wrapping_add(1);
            for li in 0..regs.len() {
                let favoured = lock.ever_locked() && li == active_layout;
                let turns = if favoured {
                    [Some(turn), Some((turn + n_off / 2) % n_off)]
                } else {
                    [Some(turn), None]
                };
                for tn in turns.into_iter().flatten() {
                    let pick = cands
                        .iter()
                        .enumerate()
                        .filter(|(_, c)| c.layout == li && c.off != (0, 0))
                        .nth(tn)
                        .map(|(ci, _)| ci);
                    if let Some(ci) = pick {
                        if !to_read.contains(&ci) {
                            to_read.push(ci);
                        }
                    }
                }
            }
            let mut winner: Option<(usize, String)> = None;
            // The centre line of the winner's digits, in the union's pixels:
            // what a competing layout's crop has to hold.
            let mut winner_cy: Option<i32> = None;
            // A candidate that reached its streak on one unchanging value:
            // it wins only if no other layout reads like a timer (below).
            let mut stuck_winner: Option<(usize, String, Option<i32>)> = None;
            // Lock by board. A marathon board is tracked by its rows, not its
            // timer, and on the race board the timer's digits sit where no
            // crop holds them without cutting a digit or taking the logo
            // beside them in — the probe below refuses both, correctly, and
            // would never lock. So while unlocked, and only where this
            // configuration tracks some board by its rows, the pane is read
            // once every ten seconds and scored against every layout
            // (`probe_boards`); the layout it names twice running is granted
            // the lock through the same path a timer does.
            // And while the TIMER holds the lock too, at a third the cadence: the
            // default crop lies over this board's time cells and locks on them
            // as a timer, and a board probe that waited for the layout to be
            // free never ran. A Ninja Gaiden pane never classifies as a
            // board, so on his days this costs two OCR calls a half-minute.
            let has_board_alias = cfg
                .games
                .iter()
                .any(|a| a.mode == crate::config::GameMode::Board);
            if lock.board_probe_due(has_board_alias) {
                match probe_boards(
                    &mut ocr_engine,
                    &union_img,
                    &regs,
                    &cfg,
                    marathon.as_ref(),
                    &pre_splits,
                    time_base.map(|b| b + t).unwrap_or_else(util::unix_ms),
                )
                .await
                {
                    Ok(found) => {
                        let hit = found.as_ref().map(|(li, _, thr)| (*li, *thr));
                        if let Some((li, thr)) = lock.board_probe(hit) {
                            if let Some(ci) =
                                cands.iter().position(|c| c.layout == li && c.off == (0, 0))
                            {
                                let (title, rows) = found
                                    .as_ref()
                                    .map(|(_, b, _)| (b.title.clone(), b.rows.len()))
                                    .unwrap_or_default();
                                info!(
                                    "layout {:?}: its pane reads as a board tracked by its rows ({:?}, {} rows); locking on the board, not the timer",
                                    layout_names[li], title, rows
                                );
                                winner = Some((ci, "board".to_string()));
                                lock.grant_board(li, thr, t);
                            }
                        }
                    }
                    Err(e) => warn!("board probe failed: {e:#}"),
                }
            }
            // While the lock is the board's, the timer candidates do not
            // compete: this board's timer reads whole seconds where it reads
            // at all, and a streak of those re-anchored the layout every
            // minute, whose grant re-read the pane at the configured
            // threshold — one to four rows of noise — and the tracker
            // disowned its board on them. The board probe above is the only
            // thing that may re-grant.
            let to_read: Vec<usize> = if lock.timer_candidates_compete() {
                to_read
            } else {
                Vec::new()
            };
            for ci in to_read {
                let c = &mut cands[ci];
                let crop = c.regs.timer;
                let g = image::imageops::crop_imm(&union_bright, crop.0, crop.1, crop.2, crop.3)
                    .to_image();
                // Built only for tesseract and for the ink of a reading that
                // parsed (`LazyProc`).
                let proc = LazyProc::new(&g, &pre);
                let g_luma = image::imageops::crop_imm(&union_img, crop.0, crop.1, crop.2, crop.3)
                    .to_image();
                let cnn = cnn_readers
                    .get(c.layout)
                    .and_then(|r| r.as_ref())
                    .and_then(|r| r.read(&g_luma))
                    .filter(|rd| parse_time(&rd.text).is_some());
                // The geometry-free reader after the slot net: it cuts the
                // crop by its own ink, so it reads a crop the finder placed
                // (which has no slots) and one of a layout's whose digits sit
                // where the slots do not expect them.
                let any = if cnn.is_some() {
                    None
                } else {
                    any_reader
                        .as_ref()
                        .and_then(|r| r.read(&g_luma).or_else(|| r.read(&g)))
                };
                let glyph = if cnn.is_some() || any.is_some() {
                    None
                } else {
                    glyph_reader.as_ref().map(|gr| gr.read_diag(&g))
                };
                let (rd, bbox) = if let Some(rd) = cnn {
                    reader_used = "cnn";
                    (rd.text, Some((rd.ink.0 * pre.upscale.max(1), 0, 0, 0)))
                } else if let Some(rd) = any {
                    reader_used = "any";
                    (rd.text, Some((rd.ink.0 * pre.upscale.max(1), 0, 0, 0)))
                } else {
                    match glyph {
                        Some(Ok(r)) if parse_time(&r.text).is_some() => {
                            reader_used = "glyph";
                            // Only the box's left edge matters here: it is where
                            // the ink search below starts.
                            let up = pre.upscale.max(1);
                            let x0 = r.boxes.iter().map(|b| b.x).min().unwrap_or(0);
                            (r.text, Some((x0 * up, 0, 0, 0)))
                        }
                        // Nothing glyph-shaped at this position — no digit band,
                        // or ink in a hundred pieces: the timer is not here, and
                        // tesseract would only confirm it at a hundred times the
                        // cost. A probe frame tries a dozen positions, and the
                        // stretches with no timer on screen are long; with
                        // tesseract at every one of them the bot fell behind the
                        // stream. (Light digits on dark only: on an inverted
                        // theme the reader sees the background as ink.)
                        Some(Err(crate::glyph::Decline::Segmentation(_))) if pre.invert => {
                            (String::new(), None)
                        }
                        // Nor where the geometry-free reader finds no digit band
                        // in the crop, in either channel: it was trained on six
                        // channels' timers, and tesseract at every candidate
                        // position is what makes a probing replay crawl.
                        _ if any_reader
                            .as_ref()
                            .is_some_and(|r| !r.has_band(&g_luma) && !r.has_band(&g)) =>
                        {
                            (String::new(), None)
                        }
                        _ => {
                            reader_used = "tess";
                            match ocr_engine.recognize_boxed(&proc.png()?).await {
                                Ok((t, b)) => (t.trim().to_string(), b),
                                Err(_) => (String::new(), None),
                            }
                        }
                    }
                };
                // A reading whose digits touch the crop edge is a clipped
                // position: it may parse, but it can't be the lock.
                let clipped = parse_time(&rd).is_some()
                    && ink_extent(proc.get(), bbox.map(|b| b.0), pre.upscale)
                        .is_some_and(|e| e.clipped(crop.2, crop.3));
                let v = if clipped { None } else { parse_time(&rd) };
                // Switching scenes needs a longer streak than re-finding the
                // same scene, so an overlapping rectangle of another layout
                // can't win merely by being tried first.
                let need = lock.need(c.layout, active_layout);
                if c.observe(v, t) && c.streak >= need {
                    let cy = ink_extent(proc.get(), bbox.map(|b| b.0), pre.upscale)
                        .map(|e| crop.1 as i32 + e.cy());
                    if c.stuck() {
                        if stuck_winner.is_none() {
                            stuck_winner = Some((ci, rd.clone(), cy));
                        }
                    } else if winner.is_none() {
                        winner = Some((ci, rd.clone()));
                        winner_cy = cy;
                    }
                }
                if c.layout == active_layout && c.off == active_off {
                    text = rd;
                }
            }
            // An unchanging value takes the lock only where no other layout
            // reads like a timer: a frozen finish with nothing beside it
            // locks as it always did, a printed time beside a timer at rest
            // or running waits for that timer to win or to go away.
            if winner.is_none() {
                if let Some((ci, rd, cy)) = stuck_winner {
                    let waits = yields_to_a_live_timer(&cands, ci, t);
                    debug!(
                        "an unchanging {rd:?} on {:?} {}; other positions: {}",
                        layout_names[cands[ci].layout],
                        if waits { "waits" } else { "takes the lock" },
                        cands
                            .iter()
                            .filter(|c| c.layout != cands[ci].layout && c.last.is_some())
                            .map(|c| format!(
                                "{}{:?} {:?} x{}{}",
                                layout_names[c.layout],
                                c.off,
                                c.last.map(|l| l.0),
                                c.streak,
                                if c.moved { " moved" } else { "" }
                            ))
                            .collect::<Vec<_>>()
                            .join(", ")
                    );
                    if !waits {
                        winner = Some((ci, rd));
                        winner_cy = cy;
                    }
                }
            }
            // No configured crop read a timer on this probe, and nothing holds
            // the lock: look for one anywhere in the capture, geometry-free.
            // Every fourth probe frame, and placed only once two looks agree
            // on where it is, so a time cell in a split row read once does
            // not become the timer. What it places is layout "found", a
            // candidate like any other: it has to read consistently over the
            // same streak before it takes the lock.
            if winner.is_none() && !lock.locked() && probe_rr.is_multiple_of(4) {
                // On the brightest channel, not luma: LiveSplit colours the
                // timer red behind pace and green ahead, and a red timer has
                // almost no luma against the pane (Crystalis at 2:10:27, red,
                // was found only when the next run's white 0.91 appeared).
                if let Some(f) = any_reader.as_ref().and_then(|r| r.find(&union_bright)) {
                    let centre = (f.ink.0 + f.ink.2 / 2, f.ink.1 + f.ink.3 / 2);
                    let near = |c: (u32, u32)| {
                        (c.0 as i32 - centre.0 as i32).abs() <= 12
                            && (c.1 as i32 - centre.1 as i32).abs() <= 12
                    };
                    let looks = match found_last {
                        Some((c, k)) if near(c) => k + 1,
                        _ => 1,
                    };
                    found_last = Some((centre, looks));
                    let crop = crate::gread::crop_around(f.ink, (uw, uh));
                    if looks >= 2 && regs[found_layout].timer != crop {
                        info!(
                            "timer found by the geometry-free reader at {:?} in the capture, reading {:?}: offered as layout \"found\"",
                            crop, f.text
                        );
                        regs[found_layout].timer = crop;
                        // The pane to read the header and rows from is
                        // everything above the timer: a found pane sits where
                        // no configured splits crop does, and the Ninja Gaiden
                        // layout's inherited rectangles clipped Crystalis's header
                        // to "rystalis" on most passes.
                        let above = (0, 0, uw, crop.1.max(1));
                        regs[found_layout].splits = Some(above);
                        if let Some(c) = cands.iter_mut().find(|c| c.layout == found_layout) {
                            c.regs.timer = crop;
                            c.regs.splits = Some(above);
                            c.streak = 0;
                            c.last = None;
                        }
                    }
                }
            }
            if let Some((ci, winner_text)) = winner {
                text = winner_text;
                // The lock frame's reading is what a static next frame reuses.
                last_text = text.clone();
                lock.reset_judges();
                let (mut new_layout, mut new_off, mut new_regs) =
                    (cands[ci].layout, cands[ci].off, cands[ci].regs.clone());
                // Layouts whose timer rectangles overlap can both explain the
                // same digits, but their splits columns sit differently: put
                // every layout's timer where the winner's is and keep the one
                // whose column reads most like times (ties keep the winner).
                // Not for a lock the board granted: the board probe chose the
                // layout by the rows its pane reads, and putting the other
                // layouts' timers where this one's is installed one of THEM,
                // whose crops bound another pane — the reads that followed
                // had no title and no names.
                // And before the count of rows, whether the layout's pane names
                // the board: a layout whose header crop reads the board's name
                // (the tracked game's, or one the rosters know) over one that
                // reads a column of times under a header it cannot see — a run
                // on a board nothing names is dropped at close, so the layout
                // that reads the most rows but not the name records nothing.
                if regs.len() > 1 && new_regs.splits.is_some() && !lock.is_board() {
                    let rows = shared.acts.len().max(1) as u32;
                    let win_t = new_regs.timer;
                    // Every layout that fits, read first and scored after: what
                    // the frame is decides the order of the scores.
                    struct Fit {
                        li: usize,
                        off: (i32, i32),
                        sr: Regions,
                        n: usize,
                        named: bool,
                        foreign: bool,
                        area: u64,
                    }
                    let mut fits: Vec<Fit> = Vec::new();
                    for (li, r) in regs.iter().enumerate() {
                        // Where this layout's own timer reads, when its probe
                        // candidate has one: two layouts' timers can sit far
                        // apart on the canvas, and putting a layout's timer
                        // where the winner's is then puts its pane off the
                        // board, where it reads nothing.
                        let own = cands
                            .iter()
                            .filter(|c| c.layout == li && c.streak > 0)
                            .max_by_key(|c| c.streak);
                        let (off, sr) = match own {
                            Some(c) => (c.off, c.regs.clone()),
                            None => {
                                let off = (
                                    (win_t.0 as i64 - r.timer.0 as i64) as i32,
                                    (win_t.1 as i64 - r.timer.1 as i64) as i32,
                                );
                                let Some(sr) = shifted(r, off) else { continue };
                                (off, sr)
                            }
                        };
                        // A layout far from where its crops were drawn is not
                        // this pane's layout, whatever its shifted crops happen
                        // to read: the practice layout's timer crop, 47 px up,
                        // sits on Ninja Gaiden's timer, explains it, names the
                        // board through its pane and holds the lock for the
                        // two seconds it takes to go dark, at every lock.
                        if off.0.abs() > DISPLACED_PX || off.1.abs() > DISPLACED_PX {
                            debug!(
                                "layout {:?} at {:+},{:+}: displaced; not a candidate",
                                layout_names[li], off.0, off.1
                            );
                            continue;
                        }
                        // And its timer crop has to be drawn around the digits:
                        // the winner's ink line in the crop's middle half. A
                        // crop that merely overlaps the digits is another
                        // pane's layout (the race board's crop over the
                        // practice pane, a split row's time in it), and the
                        // pane read that names the board is no tie-break
                        // when the drawn-for layout reads the title as
                        // "Moon C stal" and the other as "C rystal".
                        if let Some(cy) = winner_cy {
                            let (ty, th) = (sr.timer.1 as i32, sr.timer.3 as i32);
                            if cy < ty + th / 4 || cy > ty + th - th / 4 {
                                debug!(
                                    "layout {:?} at {:+},{:+}: the digits sit outside its crop's middle half; not a candidate",
                                    layout_names[li], off.0, off.1
                                );
                                continue;
                            }
                        }
                        let Some(splits_rect) = sr.splits else {
                            continue;
                        };
                        let n = read_splits_rows(
                            &mut ocr_engine,
                            &union_img,
                            splits_rect,
                            rows,
                            &pre_splits,
                        )
                        .await?
                        .iter()
                        .filter(|v| v.is_some())
                        .count();
                        let (named, reading_named, reading_for, reading_against) = {
                            let (_, _, board, _) = measure_pane(
                                &mut ocr_engine,
                                &union_img,
                                splits_rect,
                                sr.timer,
                                rows,
                                &pre_splits,
                            )
                            .await?;
                            let reading = fingerprint.read(
                                board.title.as_deref(),
                                board.subtitle.as_deref(),
                                &board,
                            );
                            // Naming the TRACKED game counts only with rows read:
                            // a wide pane over its header names it from any
                            // layout, and the one that also reads its column
                            // is the one drawn for it.
                            (
                                reading.named.is_some() || (!reading.for_it.is_empty() && n > 0),
                                reading.named.clone(),
                                reading.for_it.len(),
                                reading.against.len(),
                            )
                        };
                        debug!(
                            "layout {:?} at {:+},{:+}: {n}/{rows} split rows read, names the board: {named} (named {:?}, {} for, {} against)",
                            layout_names[li], off.0, off.1, reading_named, reading_for, reading_against
                        );
                        // Among layouts that name the board and read the same
                        // rows, the tightest pane: crops drawn for THIS pane
                        // enclose it closely, and a wider board's crops that
                        // happen to cover it take in what lies beside it,
                        // where the title then reads as a fragment on every
                        // later pass ("ystal": nothing to file under).
                        let (_, _, pw, ph) = pane_rect(&sr, union_img.width(), union_img.height());
                        fits.push(Fit {
                            li,
                            off,
                            sr,
                            n,
                            named,
                            foreign: reading_named.is_some(),
                            area: pw as u64 * ph as u64,
                        });
                    }
                    // A frame that names another game, through any layout's
                    // pane, is a foreign pane, and the count of the tracked
                    // game's act rows read on it says nothing (a Ninja Gaiden
                    // layout reads five "rows" of a Moon Crystal board): there
                    // the tightest pane wins among those that name it, the
                    // rows only after. On the tracked game's own pane the rows
                    // decide, as they always have.
                    let foreign = fits.iter().any(|f| f.foreign);
                    let shunned = judge.shunned(t);
                    let score = |f: &Fit| {
                        if Some(f.li) == shunned {
                            (false, 0, 0)
                        } else if foreign {
                            (f.named, u64::MAX - f.area, f.n as u64)
                        } else {
                            (f.named, f.n as u64, u64::MAX - f.area)
                        }
                    };
                    // What each fit offered, for the line below: the choice was
                    // logged by its winner alone, with a reason picked by branch
                    // ("its splits column reads more rows" also when the rows
                    // tied and the tighter pane won, or the loser was shunned).
                    let offered: Vec<(usize, bool, usize, u64)> =
                        fits.iter().map(|f| (f.li, f.named, f.n, f.area)).collect();
                    let mut best: Option<(bool, u64, u64)> = None;
                    let mut choice = (new_layout, new_off, new_regs.clone());
                    for f in fits {
                        let s = score(&f);
                        let better = match best {
                            None => true,
                            Some(b) => s > b || (s == b && f.li == new_layout),
                        };
                        if better {
                            best = Some(s);
                            choice = (f.li, f.off, f.sr);
                        }
                    }
                    if choice.0 != new_layout {
                        let reason = takeover_reason(
                            &offered,
                            choice.0,
                            new_layout,
                            foreign,
                            shunned == Some(new_layout),
                        );
                        let fits_said = offered
                            .iter()
                            .map(|&(li, named, n, area)| {
                                format!(
                                    "{} {} {n} row(s) {area} px{}",
                                    layout_names[li],
                                    if named { "named" } else { "unnamed" },
                                    if shunned == Some(li) { " shunned" } else { "" }
                                )
                            })
                            .collect::<Vec<_>>()
                            .join("; ");
                        info!(
                            "layout {:?} explains the timer too, and {reason}; taking it over {:?} ({fits_said})",
                            layout_names[choice.0], layout_names[new_layout]
                        );
                    }
                    (new_layout, new_off, new_regs) = choice;
                }
                // Measure where the split rows and counter really are; the
                // configured rectangles are only the fallback.
                if new_regs.splits.is_some() {
                    // At the board probe's threshold for a lock the board granted.
                    let pre_grant = match lock.board() {
                        Some((_, th)) => PreprocessCfg {
                            upscale: pre_splits.upscale,
                            threshold: th,
                            invert: pre_splits.invert,
                            auto_threshold: pre_splits.auto_threshold,
                        },
                        _ => PreprocessCfg {
                            upscale: pre_splits.upscale,
                            threshold: pre_splits.threshold,
                            invert: pre_splits.invert,
                            auto_threshold: pre_splits.auto_threshold,
                        },
                    };
                    let acts = shared.acts.len().max(1) as u32;
                    match measure_pane(
                        &mut ocr_engine,
                        &union_img,
                        pane_rect(&new_regs, union_img.width(), union_img.height()),
                        new_regs.timer,
                        acts,
                        &pre_grant,
                    )
                    .await
                    {
                        Ok((geom, readings, board, _)) => {
                            let at_ms = time_base.map(|b| b + t).unwrap_or_else(util::unix_ms);
                            // What the pane says it is timing, and whether
                            // that is still this deployment's game.
                            let board = with_counter(board, last_counter_seen, t);
                            apply_identity(
                                &readings,
                                &board,
                                &cfg,
                                &fingerprint,
                                &mut title_vote,
                                &mut pane_other_passes,
                                &mut pane_game,
                                &mut pane_identity,
                                &mut foreign_target,
                                &mut pane_identity_shape,
                                &mut pane_identity_seen,
                                &mut health,
                                at_ms,
                                board_hold(marathon_active, untracked.in_force(), lock.is_board()),
                            );
                            shadow_board(
                                &board,
                                &cfg,
                                &mut last_board_snapshot,
                                &mut health,
                                at_ms,
                            );
                            log_board(&board_log, &board, t, at_ms);
                            marathon_active = track_marathon(
                                &board,
                                &cfg,
                                &pool,
                                &mut marathon,
                                &mut marathon_tag,
                                &mut not_marathon,
                                &mut marathon_hits,
                                session_id,
                                &mut health,
                                at_ms,
                                marathon_total(last_timer_seen, t),
                                timer_clock.since(),
                                &mut marathon_keep,
                            )
                            .await;
                            watch_untracked(
                                &board,
                                &cfg,
                                marathon_active,
                                tracked_latest(&counters, &cfg, tracked_floor),
                                &mut untracked,
                                &mut health,
                                at_ms,
                            );
                            // Reference times printed under the timer.
                            // Only off the tracked game's own board. These rows
                            // are its PB, Sum of Best and season best, they are
                            // persisted as GLOBAL settings, and they are
                            // published as this game's records and adopted as
                            // the mark to beat. Another game's board carries its
                            // own, and nothing downstream could tell them apart.
                            for (kind, ms, _) in &readings.refs {
                                if pane_identity.ok()
                                    && sane_reference(*kind, *ms, &refs, &cfg)
                                    && refs.observe(*kind, *ms)
                                {
                                    record_reference(
                                        &pool,
                                        &shared,
                                        &mut refs,
                                        &mut health,
                                        at_ms,
                                        *kind,
                                        *ms,
                                    )
                                    .await;
                                }
                            }
                            if let Some(g) =
                                geom.filter(|_| !lock.is_board() && cfg.layout_search.measure_pane)
                            {
                                g.apply(&mut new_regs);
                                let (ux, uy) = (new_regs.union.0, new_regs.union.1);
                                let s = new_regs.splits.unwrap();
                                let at = |r: Option<R>, measured: bool, what: &str| match r {
                                    Some(c) if measured => {
                                        format!(
                                            ", {what} at {},{} {}x{}",
                                            ux + c.0,
                                            uy + c.1,
                                            c.2,
                                            c.3
                                        )
                                    }
                                    _ => String::new(),
                                };
                                info!(
                                "pane geometry: {}/{acts} split rows read, pitch {}px; splits at {},{} {}x{} (canvas){}{}",
                                g.rows_read, g.pitch, ux + s.0, uy + s.1, s.2, s.3,
                                at(new_regs.counter, g.counter.is_some(), "counter"),
                                at(new_regs.sob, g.sob.is_some(), "SoB"),
                            );
                                pane_geom = Some(g);
                                geom_pending = None;
                                provisional_reads = 0;
                                geom_abs = Some((new_regs.splits, new_regs.counter, new_regs.sob));
                                geom_ink_abs = None;
                                geom_ink_samples.clear();
                                health.event(
                                    time_base.map(|b| b + t).unwrap_or_else(util::unix_ms),
                                    "geometry",
                                    format!("{}/{acts} rows, pitch {}px", g.rows_read, g.pitch),
                                );
                            } else {
                                debug!(
                                    "pane geometry not measurable here; using configured rectangles"
                                );
                                pane_geom = None;
                                geom_pending = None;
                                provisional_reads = 0;
                                geom_abs = None;
                                geom_ink_abs = None;
                                geom_ink_samples.clear();
                            }
                        }
                        Err(e) => warn!("pane geometry pass failed: {e:#}"),
                    }
                }
                let name = &layout_names[new_layout];
                let at = time_base.map(|b| b + t).unwrap_or_else(util::unix_ms);
                let geom_note = match pane_geom {
                    Some(g) => format!("; pitch {}px, {} rows", g.pitch, g.rows_read),
                    None => String::new(),
                };
                health.relocks += 1;
                if new_layout != active_layout {
                    info!(
                        "layout switched to {name:?} (offset {:+},{:+})",
                        new_off.0, new_off.1
                    );
                    health.event(
                        at,
                        "switch",
                        format!("{name} {:+},{:+}{geom_note}", new_off.0, new_off.1),
                    );
                    // The column is about to be read from a different crop:
                    // the run continues, but its comparison baseline must be
                    // re-learned or the new crop's values all look like splits.
                    if let Some(st) = splits_tracker.as_mut() {
                        st.rebaseline();
                    }
                } else if new_off != active_off {
                    info!(
                        "layout {name:?} re-anchored: LiveSplit moved {:+},{:+} px (was {:+},{:+})",
                        new_off.0, new_off.1, active_off.0, active_off.1
                    );
                    health.event(
                        at,
                        "relock",
                        format!("{name} {:+},{:+}{geom_note}", new_off.0, new_off.1),
                    );
                } else {
                    info!(
                        "layout locked: {name:?} (offset {:+},{:+})",
                        new_off.0, new_off.1
                    );
                    health.event(
                        at,
                        "lock",
                        format!("{name} {:+},{:+}{geom_note}", new_off.0, new_off.1),
                    );
                }
                if new_layout != active_layout {
                    last_lock_switch_t = t;
                    // A run orphaned under the old layout was orphaned by that
                    // layout's crops on this pane (a garbage header convicted
                    // the gate with nothing named); the new layout's passes
                    // judge the pane afresh, and the run takes the name they
                    // give it. The first Pac-Mania of 2026-10-19 was named two
                    // seconds after the switch and dropped anyway.
                    if let Some(cr) = current.as_mut() {
                        if cr.orphaned {
                            info!("the run open across the layout switch may yet be named by the new layout's pane");
                            cr.orphaned = false;
                        }
                    }
                }
                active_layout = new_layout;
                active_off = new_off;
                active_regs = new_regs;
                lock.grant_timer(new_layout, new_off);
                drift_hits.clear();
                drift_warned = false;
                // A lock installs the configured crop again: the anchor must
                // describe that crop, not whatever the previous lock had.
                anchors[new_layout] = Some(anchor_of(active_regs.timer));
                for c in cands.iter_mut() {
                    c.streak = 0;
                    c.last = None;
                }
            }
            session_counts.probing += probe_t0.elapsed();
            if lock.locked() {
                probing_since = None;
            } else if let Some(mins) = probing_heartbeat(&mut probing_since, t) {
                info!(
                    "still probing: {mins} min with no layout holding the timer ({} s of probing work this session)",
                    session_counts.probing.as_secs()
                );
            }
        }
        prev_bright = if ocr_failed {
            None
        } else {
            Some(union_bright.clone())
        };
        // A reading rescued at a fallback threshold is trusted only where it
        // agrees with the running clock. Rescued fragments ("772" for
        // 1:57.72) are legible enough to parse and, three in a row, to look
        // like a restart; a genuine restart is read at the primary threshold
        // on the very next frame anyway.
        // With a marathon in force the timer is its total, wanted to the
        // second and read off a big clock at 480p that loses its tenths
        // digit or its colon on a third of the frames: those readings are
        // taken too (`parse_marathon_total`). The monotone clock still
        // judges every value against the run.
        let parsed = parse_timer_text(&text)
            .or_else(|| marathon.as_ref().and_then(|_| parse_marathon_total(&text)))
            .filter(|&v| {
                retry_thr.is_none()
                    || tracker
                        .smoothed_now(t)
                        .is_none_or(|s| (v - s).abs() <= cfg.detection.max_jump_ms)
            });
        if let Some(v) = parsed.and_then(|v| timer_clock.push(t, v)) {
            last_timer_seen = Some((v, t));
        }
        // The lock's judges: a timer-granted lock is let go dark, poor or
        // clipped (see `lock::LockState::timer_read`); a board-granted one
        // is never judged by the timer.
        if let Some(why) = lock.timer_read(parsed.is_some(), frame_static) {
            match why {
                Unlock::Dark { frames } => {
                    info!("timer dark for {frames} frames; probing layouts and offsets")
                }
                Unlock::Poor {
                    parsed,
                    frames,
                    clipped,
                } => info!(
                    "locked position reads poorly ({parsed}/{frames} parsed, {clipped} clipped in a row); probing layouts and offsets"
                ),
                Unlock::NoMarathon | Unlock::Unnamed { .. } => {}
            }
        }
        // Fine drift: a nudge too small to break the timer still misaligns the
        // splits/counter crops, so re-anchor on a consistent shift of the ink.
        if let (true, Some(m)) = (lock.locked(), ink) {
            if geom_ink_abs.is_none() {
                geom_ink_samples.push((
                    active_regs.timer.0 as i32 + m.0,
                    active_regs.timer.1 as i32 + m.1,
                ));
                if geom_ink_samples.len() >= 8 {
                    geom_ink_abs = Some(median_point(&geom_ink_samples));
                    geom_ink_samples.clear();
                }
            }
            match anchors[active_layout] {
                None => {}
                Some(a) => {
                    let d = (m.0 - a.0, m.1 - a.1);
                    // Digits differ in width by a few pixels, so the ink's
                    // right edge depends on the last glyph shown; and at 1-2
                    // fps the hundredths digit repeats for many frames. Eight
                    // hits that all end in the same digit are one measurement
                    // repeated, not eight — a re-anchor needs hits spanning at
                    // least three different final digits.
                    let last_glyph = last_text.chars().last().unwrap_or(' ');
                    let near_last = drift_hits
                        .last()
                        .is_none_or(|l| (l.0 - d.0).abs() <= 2 && (l.1 - d.1).abs() <= 2);
                    if d.0.abs() < 4 && d.1.abs() < 4 {
                        drift_hits.clear();
                    } else if near_last {
                        drift_hits.push((d.0, d.1, last_glyph));
                    } else {
                        drift_hits = vec![(d.0, d.1, last_glyph)];
                    }
                    let distinct_glyphs = {
                        let mut g: Vec<char> = drift_hits.iter().map(|h| h.2).collect();
                        g.sort_unstable();
                        g.dedup();
                        g.len()
                    };
                    if drift_hits.len() >= drift_hits_needed && distinct_glyphs >= 3 {
                        let mut xs: Vec<i32> = drift_hits.iter().map(|h| h.0).collect();
                        let mut ys: Vec<i32> = drift_hits.iter().map(|h| h.1).collect();
                        xs.sort_unstable();
                        ys.sort_unstable();
                        let d = (xs[xs.len() / 2], ys[ys.len() / 2]);
                        let new_off = (active_off.0 + d.0, active_off.1 + d.1);
                        match shifted(&regs[active_layout], new_off) {
                            Some(mut nr) => {
                                // Keep the crop as it is now (possibly grown
                                // around tall digits), just moved by the
                                // measured drift; rebuilding it from the
                                // configured height would undo the growth and
                                // leave the anchor describing a crop that no
                                // longer exists.
                                if let Some(tr) =
                                    move_rect(active_regs.timer, d.0, d.1, nr.union.2, nr.union.3)
                                {
                                    nr.timer = tr;
                                }
                                anchors[active_layout] = Some(anchor_of(nr.timer));
                                lock.unproved();
                                info!(
                                    "layout {:?} re-anchored: LiveSplit moved {:+},{:+} px (now {:+},{:+} from configured)",
                                    layout_names[active_layout], d.0, d.1, new_off.0, new_off.1
                                );
                                // The pane geometry was measured on the
                                // frame, in union coordinates. It moves only
                                // by how far the digits have ACTUALLY moved
                                // since that measurement — not by the
                                // correction to our own crop placement, which
                                // says nothing about the window. Both ends
                                // of that comparison are medians: the drift
                                // hits' here, several frames' at the
                                // reference. One frame each was off by the
                                // final digit's width, and a 6 px error moved
                                // the counter crop off its last digit for the
                                // rest of a day.
                                if let Some((gs, gc, gb)) = geom_abs {
                                    let now_abs = (
                                        active_regs.timer.0 as i32 + a.0 + d.0,
                                        active_regs.timer.1 as i32 + a.1 + d.1,
                                    );
                                    // No reference yet (the lock was moments
                                    // ago): this correction is our own crop
                                    // placement, and the rectangles measured
                                    // on the frame are right where they are.
                                    let (mx, my) = match geom_ink_abs {
                                        Some(r) => (now_abs.0 - r.0, now_abs.1 - r.1),
                                        None => (0, 0),
                                    };
                                    geom_ink_samples.clear();
                                    let (uw2, uh2) = (nr.union.2, nr.union.3);
                                    if let Some(s) = gs.and_then(|r| move_rect(r, mx, my, uw2, uh2))
                                    {
                                        nr.splits = Some(s);
                                    }
                                    if let Some(c) = gc.and_then(|r| move_rect(r, mx, my, uw2, uh2))
                                    {
                                        nr.counter = Some(c);
                                    }
                                    if let Some(b) = gb.and_then(|r| move_rect(r, mx, my, uw2, uh2))
                                    {
                                        nr.sob = Some(b);
                                    }
                                    if mx != 0 || my != 0 {
                                        geom_abs = Some((nr.splits, nr.counter, nr.sob));
                                    }
                                    geom_ink_abs = Some(now_abs);
                                    // The timer-relative copy that the periodic
                                    // re-measurement compares against must
                                    // follow the timer, or the next read
                                    // disagrees with it by exactly this
                                    // correction and re-adopts the same pane.
                                    // A counter or SoB it never had stays
                                    // absent: the configured fallback in `nr`
                                    // is not a measurement.
                                    if let Some(g) = pane_geom.as_mut() {
                                        let (tx, ty) = (nr.timer.0 as i32, nr.timer.1 as i32);
                                        let rel =
                                            |r: R| (r.0 as i32 - tx, r.1 as i32 - ty, r.2, r.3);
                                        if let Some(s) = nr.splits.map(rel) {
                                            g.splits = s;
                                            g.counter = g.counter.and(nr.counter.map(rel));
                                            g.sob = g.sob.and(nr.sob.map(rel));
                                        }
                                    }
                                } else if let Some(g) = pane_geom {
                                    g.apply(&mut nr);
                                }
                                health.relocks += 1;
                                health.event(
                                    time_base.map(|b| b + t).unwrap_or_else(util::unix_ms),
                                    "drift",
                                    format!(
                                        "{:+},{:+} px (now {:+},{:+})",
                                        d.0, d.1, new_off.0, new_off.1
                                    ),
                                );
                                active_off = new_off;
                                active_regs = nr;
                                if let Some(st) = splits_tracker.as_mut() {
                                    st.rebaseline();
                                }
                            }
                            None => {
                                if !drift_warned {
                                    warn!(
                                        "LiveSplit moved {:+},{:+} px, beyond layout_search.drift_px; crops stay put",
                                        d.0, d.1
                                    );
                                    drift_warned = true;
                                }
                            }
                        }
                        drift_hits.clear();
                    }
                }
            }
        }
        let reg = &active_regs;
        // The layout is timing a different game (a marathon broadcast moving
        // on to the next one): read on so the title is re-checked at the next
        // lock, but record nothing.
        //
        // Unless `follow_title = "track"` and the board NAMES a game we hold
        // a roster for. Then the timer feeds through as normal and the run is
        // retargeted to that game when it CLOSES (`ForeignRun`). The named
        // test is what keeps this narrow: a suspension with no name — a
        // header we cannot place, a category that merely disagrees — still
        // records nothing, exactly as it does under "log". So `track` never
        // widens what gets recorded beyond boards we can identify, and the
        // wrong-game fabrication it replaces is impossible either way.
        //
        // A run that already knows its game is timed to its close whether or
        // not the pass in between could name the board: the tall pane's
        // header reads as "Moon Ur etal" one minute in sixty, and a target
        // dropped for that minute turned every reset in it into a desync a
        // minute late, with the run's death filed at the last reading before
        // the pass. Nothing starts on that account: a new run still needs the
        // pane's standing verdict or a named target.
        let run_named = current
            .as_ref()
            .is_some_and(|c| c.foreign.is_some() && !c.orphaned);
        let fed = timer_feeds(
            pane_identity.ok(),
            foreign_target.is_some(),
            run_named,
            marathon_active || untracked.in_force(),
            lock.is_board(),
        );
        // The same inputs, named, for the observation log (`held_by`).
        let held_by = feed_hold(
            pane_identity.ok(),
            foreign_target.is_some(),
            run_named,
            marathon_active,
            untracked.in_force(),
            lock.is_board(),
        );
        let obs = if fed {
            parsed.map(Obs::Time).unwrap_or(Obs::Illegible)
        } else {
            Obs::Illegible
        };
        last_t = t;
        health.frames += 1;
        if parsed.is_some() {
            health.parsed += 1;
        }
        if !lock.locked() {
            health.probing += 1;
        }

        if session_id.is_none() {
            let started = time_base.map(|b| b + t).unwrap_or_else(util::unix_ms);
            // The broadcast's VOD: a VOD source knows it; a live session asks
            // Twitch for the archive of the current stream.
            let vod: Option<(String, i64)> = match cfg.stream.source {
                crate::config::SourceKind::Vod => time_base.map(|b| (cfg.stream.vod_id.clone(), b)),
                crate::config::SourceKind::Hls | crate::config::SourceKind::Streamlink => {
                    match crate::twitch_hls::live_archive(
                        &reqwest::Client::new(),
                        &cfg.stream.channel,
                    )
                    .await
                    {
                        Ok(Some(v)) => Some(v),
                        Ok(None) => {
                            session_vod_retry = Some((t + 120_000, 0));
                            None
                        }
                        Err(e) => {
                            debug!("archive lookup failed: {e:#}");
                            session_vod_retry = Some((t + 120_000, 0));
                            None
                        }
                    }
                }
                _ => None,
            };
            match db::open_session(
                &pool,
                started,
                session_source,
                &session_label,
                cfg.stream.session_tag.as_deref(),
                vod.as_ref().map(|(id, at)| (id.as_str(), *at)),
            )
            .await
            {
                Ok(id) => {
                    info!("session #{id} opened ({session_source}: {session_label})");
                    // What is known is read again with every broadcast: a
                    // game that earned its name yesterday, or a row put
                    // right by hand, is known today without a restart.
                    title_vote
                        .know_categories(db::known_categories(&pool).await.unwrap_or_default());
                    title_vote.know_games(known_games(&pool, &cfg).await);
                    if let Some((vid, _)) = &vod {
                        info!("broadcast vod: {vid}");
                    }
                    session_id = Some(id);
                    health = db::SessionHealth::default();
                    // The close line's counters are this session's, like the
                    // health beside them (see `SessionCounters`).
                    session_counts = SessionCounters::opened(ocr::tesseract_calls());
                    last_health_flush_t = t;
                }
                Err(e) => warn!("failed to open session: {e:#}"),
            }
        }
        debug!(
            "frame #{frame_idx} @{t}ms ocr={text:?} parsed={:?} phase={}",
            parsed,
            tracker.phase_name()
        );
        let events = tracker.observe(t, obs);
        // A run began, ended or was re-anchored: the clock a clipped read
        // would be held to is no longer the one this position's clean
        // reads built (`LockState::unproved`).
        if !events.is_empty() {
            lock.unproved();
        }
        // A marathon board is up. The timer is the event's running total, the
        // state machine has been fed nothing since the board was recognised,
        // and the only event it has left in it is the tail of whatever was on
        // screen before — an attempt he abandoned by switching scenes. Drop
        // it, and the run with it: the board records this broadcast.
        //
        // The same on an event board nobody tracks (`marathon::sighting`):
        // the timer is its total there too, and nothing on it is a run.
        let mut events = if marathon_active || untracked.in_force() {
            // Said once, on the frame the run is let go (it is `None`
            // after): until 2026-12-16 this drop left no line and no
            // transition at all. The log line only, as the review asked;
            // the run is the tail of an attempt from before the board.
            if let Some(run) = current.as_ref() {
                let cause = if marathon_active {
                    DropCause::Marathon
                } else {
                    DropCause::EventBoard
                };
                let closing = events
                    .iter()
                    .find(|e| matches!(e, Event::Reset { .. } | Event::Finished { .. }));
                let facts = drop_facts(
                    closing,
                    tracker.smoothed_now(t),
                    run,
                    last_counter_seen
                        .filter(|&(_, at)| t - at <= 120_000)
                        .map(|(v, _)| v),
                );
                warn!(
                    "dropping the run open when the board took the timer: cause: {}; {facts}",
                    cause.describe()
                );
            }
            current = None;
            Vec::new()
        } else {
            events
        };

        // Splits panel pass: only while a run is in progress, on a slow
        // cadence (splits change at most once per act).
        //
        // Not while the pane is showing another game. The act rectangles are
        // measured from `shared.acts`, which is the TRACKED game's six, and
        // a foreign board has its own row count — Die Hard four, Crisis
        // Force three. Slicing a three-row board into six reads whatever
        // sits under the missing rows and vets it against Ninja Gaiden's
        // floors, and a value that clears them lands as a gold: there is a
        // window a few seconds wide where a foreign row beats the record
        // and is published as this game's best segment.
        let mut splits_values: Option<Vec<Option<i64>>> = None;
        if let (Some(st), Some(splits_rect)) = (
            splits_tracker.as_mut().filter(|_| pane_identity.ok()),
            reg.splits,
        ) {
            if t - last_splits_read_t >= splits_every_ms {
                last_splits_read_t = t;
                let rows = shared.acts.len().max(1) as u32;
                let (sx, sy, sw, sh) = splits_rect;
                let crop = image::imageops::crop_imm(&union_img, sx, sy, sw, sh).to_image();
                let unchanged = last_splits_crop
                    .as_ref()
                    .is_some_and(|p| !region_changed(p, &crop, (0, 0, sw, sh)))
                    && last_splits_values.len() == rows as usize;
                let values = if unchanged {
                    // Column unchanged since the last read: same values, no
                    // OCR — the tracker still gets its confirmation.
                    session_counts.ocr_skipped += 1;
                    last_splits_values.clone()
                } else {
                    let v = read_splits_rows(
                        &mut ocr_engine,
                        &union_img,
                        splits_rect,
                        rows,
                        &pre_splits,
                    )
                    .await?;
                    // Only a read that produced something is worth replaying
                    // on static frames; an empty read is retried next time.
                    if v.iter().any(|x| x.is_some()) {
                        last_splits_crop = Some(crop);
                        last_splits_values = v.clone();
                    } else {
                        last_splits_crop = None;
                        last_splits_values.clear();
                    }
                    v
                };
                // A split is only believable while the timer is actually being
                // read: a projected timer can't bound it, and after a dark
                // stretch the column may be showing the comparison again.
                let timer_fresh = tracker.accepted_age_ms(t).is_some_and(|a| a <= 5_000);
                for (idx, cum) in st.observe(&values, tracker.smoothed_now(t)) {
                    if !timer_fresh {
                        debug!(
                            "split candidate act {idx} at {} ignored: timer not read recently",
                            format_ms(cum)
                        );
                        continue;
                    }
                    let existing: &[crate::splits::RecordedSplit] = current
                        .as_ref()
                        .map(|cr| cr.splits.as_slice())
                        .unwrap_or(&[]);
                    let act_name = match vet_split(
                        &shared.acts,
                        existing,
                        idx,
                        cum,
                        tracker.smoothed_now(t),
                    ) {
                        Ok(Some(name)) => name,
                        Ok(None) => continue,
                        Err(why) => {
                            warn!("ignoring implausible split: {why}");
                            continue;
                        }
                    };
                    info!("split: {act_name} done at {}", format_ms(cum));
                    let rs = crate::splits::RecordedSplit {
                        act_index: idx,
                        act_name,
                        cumulative_ms: cum,
                    };
                    if let Some(cr) = current.as_mut() {
                        cr.splits.push(rs.clone());
                    }
                    shared.current_splits.write().await.push(rs);
                }
                splits_values = Some(values);
            }
        }

        if let Some(w) = obs_log.as_mut() {
            use std::io::Write;
            let mut line = serde_json::json!({
                "unix_ms": util::unix_ms(),
                "frame": frame_idx,
                "t_ms": t,
                "ocr": text,
                "parsed_ms": parsed,
                "phase": tracker.phase_name(),
                "smoothed_ms": tracker.smoothed_now(t),
                "events": events.iter().map(|e| format!("{e:?}")).collect::<Vec<_>>(),
                "layout": if lock.locked() { layout_names[active_layout].as_str() } else { "probing" },
                "offset": [active_off.0, active_off.1],
                "ink": ink.map(|(r, cy)| vec![r, cy]),
                "anchor": anchors[active_layout].map(|(r, cy)| vec![r, cy]),
                "static": frame_static,
                "retry": retry_thr,
                "reader": reader_used,
                // Whether this frame's reading reached the state machine, and
                // if not, what withheld it (`feed_hold`). New keys only.
                "fed": fed,
                "held_by": held_by,
            });
            if let Some(v) = &splits_values {
                line["splits"] = serde_json::json!(v);
            }
            // Flush per line so `tail -f` shows frames as they happen.
            if let Err(e) = writeln!(w, "{line}").and_then(|_| w.flush()) {
                warn!("obs_log write failed: {e}");
            }
        }

        // LiveSplit attempt-counter pass: only while a run needs one, on the
        // slow cadence; requires two matching reads before it's trusted.
        // Read into the tracker of the game the run is filed under: the
        // tracked game when the pane is its own, the target when the run is
        // foreign. A foreign board's counter is that game's sequence and
        // never reaches the tracked game's tracker. A run the gate could not
        // name is not read (it is dropped at close).
        // On a found pane the counter rectangle is the base layout's, which
        // is no place on this pane: read it only once the pane re-measure
        // has found a counter there. The attempt counter LiveSplit prints on
        // the header line still reaches the run through the board reader.
        let counter_rect = reg.counter.filter(|_| {
            active_layout != found_layout || pane_geom.as_ref().is_some_and(|g| g.counter.is_some())
        });
        if let (Some((cx, cy, cw2, ch2)), Some(cr)) = (
            counter_rect,
            current
                .as_mut()
                .filter(|c| !c.orphaned && (pane_identity.ok() || c.foreign.is_some())),
        ) {
            let key = match cr.foreign.as_ref() {
                Some(f) => (f.game.clone(), f.category.clone()),
                None => (cr.game.clone(), cr.category.clone()),
            };
            let tracked = cr.foreign.is_none();
            // Read fast (every 2s) until the run's number is captured — short
            // runs are the ones that used to slip through without one.
            // LiveSplit bumps the counter the instant the runner restarts,
            // a few seconds before we notice the old run ended; only read it
            // while the timer itself is being read cleanly, so a dying run
            // can't take its successor's number.
            let timer_fresh = tracker.accepted_age_ms(t).is_some_and(|a| a <= 3_000);
            if cr.ls_attempt.is_none() && timer_fresh && t - last_counter_read_t >= 2000 {
                last_counter_read_t = t;
                // Off luma, not the brightest channel: the brightest channel is
                // for a timer LiveSplit colours by pace, and the attempt
                // counter is small grey text that read on 6 of 13 attempts of
                // a 480p Ninja Gaiden window off the brightest channel and on
                // all 13 off luma (the seven short unnumbered attempts were
                // then not filed).
                let cimg = image::imageops::crop_imm(&union_img, cx, cy, cw2, ch2).to_image();
                let cp = trim_at_border(&ocr::preprocess(&cimg, &pre_counter));
                if std::env::var_os("NG_DUMP_PANE").is_some() {
                    let _ = cp.save("calibration/counter.png");
                }
                if let Ok(txt) = ocr_engine.recognize(&ocr::to_png(&cp)?).await {
                    debug!("counter ocr: {:?} (crop {cx},{cy} {cw2}x{ch2})", txt.trim());
                    // On a foreign pane only: there the crop is inherited geometry
                    // and the header line the surer read. On the tracked
                    // game's own pane the crop is the calibrated reader, and
                    // deferring to the header line there cost six of thirteen
                    // attempts their number on a 480p Ninja Gaiden window.
                    let header_disagrees = |v: i64| {
                        !tracked
                            && last_header_counter
                                .is_some_and(|(hv, ht)| t - ht <= 120_000 && hv != v)
                    };
                    if let Some(v) = crate::timeparse::parse_counter(txt.trim())
                        .filter(|v| !header_disagrees(*v))
                    {
                        observe_counter(
                            &mut counters,
                            &pool,
                            &key,
                            tracked,
                            v,
                            t,
                            cr,
                            &mut health,
                            &mut last_counter_seen,
                            session_id,
                            time_base,
                        )
                        .await?;
                    }
                }
            }
        }

        // Re-read the pane's own words on a slow cadence: the reference rows
        // (static text that changes only when the streamer beats one) and the
        // title. The title MUST be re-read here and not only at a lock —
        // relocking is driven by the timer going dark or reading poorly, and
        // a suppressed run leaves the timer parsing perfectly, so a single
        // misread title would otherwise turn recording off for the rest of
        // the broadcast with nothing able to turn it back on.
        //
        // The same pass measures the geometry again, because the lock's
        // measurement can be wrong for the day: one morning the bot locked
        // on the opening scene, where the pane is drawn larger and cropped,
        // ten seconds before the gameplay scene came up, and the row pitch
        // and missing counter from that frame held all day (75 runs, none
        // numbered, no splits). A geometry without the counter, or none at
        // all, is provisional and re-read every 10 s; a change is adopted
        // once two consecutive measurements agree with each other and not
        // with the one in force, so a single odd frame changes nothing.
        // The short cadence gives up after five minutes of reads (a layout
        // with no counter to find) and the minute cadence takes over.
        let mut passed_pane: Option<Vec<ocr::Word>> = None;
        let settled = pane_geom.is_some_and(|g| !g.provisional());
        let pane_read_every = if settled || provisional_reads >= 30 {
            60_000
        } else {
            10_000
        };
        let mut adopt: Option<PaneGeometry> = None;
        if pane_read_due(
            lock.locked(),
            marathon_active || untracked.in_force(),
            t - last_sob_read_t,
            pane_read_every,
        ) {
            last_sob_read_t = t;
            if !settled {
                provisional_reads += 1;
            }
            let acts = shared.acts.len().max(1) as u32;
            // At the threshold the board probe found the board at, while the
            // lock it granted stands; the configured one otherwise.
            let pre_pane = match lock.board() {
                Some((_, th)) => PreprocessCfg {
                    upscale: pre_splits.upscale,
                    threshold: th,
                    invert: pre_splits.invert,
                    auto_threshold: pre_splits.auto_threshold,
                },
                _ => PreprocessCfg {
                    upscale: pre_splits.upscale,
                    threshold: pre_splits.threshold,
                    invert: pre_splits.invert,
                    auto_threshold: pre_splits.auto_threshold,
                },
            };
            match measure_pane(
                &mut ocr_engine,
                &union_img,
                pane_rect(&active_regs, union_img.width(), union_img.height()),
                active_regs.timer,
                acts,
                &pre_pane,
            )
            .await
            {
                Ok((geom, readings, board, pane_words)) => {
                    passed_pane = Some(pane_words.clone());
                    if let Some(g) =
                        geom.filter(|_| !lock.is_board() && cfg.layout_search.measure_pane)
                    {
                        // Nothing new: the pane in force, read again (a lost
                        // counter — covered, or its row unread — is not
                        // news either). With the same pitch, a frame that
                        // read fewer rows than the measurement in force
                        // cannot improve on it: the block's anchoring
                        // depends on the rows read, so such a frame can
                        // only move it. What is news: another pane, or the
                        // counter found at last.
                        let gains_counter =
                            g.counter.is_some() && pane_geom.is_none_or(|c| c.counter.is_none());
                        let same = pane_geom.is_some_and(|c| c.same_pane(&g));
                        let fewer_rows = pane_geom.is_some_and(|c| {
                            (c.pitch as i64 - g.pitch as i64).abs() <= 2
                                && g.rows_read < c.rows_read
                        });
                        if (same || fewer_rows) && !gains_counter {
                            geom_pending = None;
                        } else if geom_pending.is_some_and(|p| p.agrees(&g)) {
                            adopt = Some(g);
                            geom_pending = None;
                        } else {
                            geom_pending = Some(g);
                        }
                    }
                    let at_ms = time_base.map(|b| b + t).unwrap_or_else(util::unix_ms);
                    // The header's own counter, read with the pane's words:
                    // a second source for the run's number, at the pane
                    // cadence, for a board whose counter crop reads nothing.
                    // Only while the timer is being accepted, as the crop
                    // read is: a restart the state machine has not yet seen
                    // leaves the run open with the counter already bumped.
                    let timer_fresh = tracker.accepted_age_ms(t).is_some_and(|a| a <= 3_000);
                    if let (Some(v), Some(cr)) = (
                        board
                            .counter
                            .as_deref()
                            .and_then(crate::timeparse::parse_counter),
                        current.as_mut().filter(|c| {
                            timer_fresh
                                && c.ls_attempt.is_none()
                                && !c.orphaned
                                && (pane_identity.ok() || c.foreign.is_some())
                        }),
                    ) {
                        let key = match cr.foreign.as_ref() {
                            Some(f) => (f.game.clone(), f.category.clone()),
                            None => (cr.game.clone(), cr.category.clone()),
                        };
                        let tracked = cr.foreign.is_none();
                        observe_counter(
                            &mut counters,
                            &pool,
                            &key,
                            tracked,
                            v,
                            t,
                            cr,
                            &mut health,
                            &mut last_counter_seen,
                            session_id,
                            time_base,
                        )
                        .await?;
                    }
                    let board = with_counter(board, last_counter_seen, t);
                    if let Some(v) = board
                        .counter
                        .as_deref()
                        .and_then(crate::timeparse::parse_counter)
                    {
                        last_header_counter = Some((v, t));
                    }
                    let named = apply_identity(
                        &readings,
                        &board,
                        &cfg,
                        &fingerprint,
                        &mut title_vote,
                        &mut pane_other_passes,
                        &mut pane_game,
                        &mut pane_identity,
                        &mut foreign_target,
                        &mut pane_identity_shape,
                        &mut pane_identity_seen,
                        &mut health,
                        at_ms,
                        board_hold(marathon_active, untracked.in_force(), lock.is_board()),
                    );
                    // A layout that explains the timer and whose pane names
                    // nothing three passes running is let go, so the probe's
                    // choice among the layouts that fit the timer (the one
                    // whose pane names the board wins) is made again with a
                    // pane that can be read. Once per quarter hour. Which
                    // passes count, and when the judge may sit, is
                    // `lock::Judge`.
                    let run_named = current.as_ref().is_some_and(|c| c.foreign.is_some());
                    let against = judge.against(board.title.is_some(), run_named, t);
                    // While the judge's own choice holds the lock, say what the
                    // judge sees on every pass: the state is rare and what it
                    // does next is what decides whether a game gets recorded.
                    if let Some(chosen) = judge.chosen_at() {
                        info!(
                            "judge: on {:?} chosen {}s ago: title {}, named {named}, against {against}, run named {run_named}, last named {}s ago, unnamed since {:?}s, shunned {:?}",
                            layout_names[active_layout],
                            (t - chosen) / 1000,
                            board.title.as_deref().map(|s| format!("{s:?}")).unwrap_or_else(|| "none".into()),
                            (t - judge.last_named_at()).clamp(0, 99_999_999) / 1000,
                            judge.unnamed_since().map(|s| (t - s) / 1000),
                            judge.shun().map(|l| layout_names[l].clone()),
                        );
                    }
                    if named {
                        judge.named(t);
                        lock.pane_named(true);
                    } else if against {
                        let verdict = judge.unnamed(active_layout, t);
                        if verdict.lifted {
                            info!(
                                "layout {:?} names nothing either; the layout let go before it may compete again",
                                layout_names[active_layout]
                            );
                        }
                        if let Some(Unlock::Unnamed { passes }) = lock.pane_named(verdict.hold) {
                            info!(
                                "layout {:?} explains the timer but its pane named nothing on {passes} passes; probing layouts again",
                                layout_names[active_layout]
                            );
                            health.event(at_ms, "unnamed", layout_names[active_layout].clone());
                            judge.released(active_layout, t);
                        }
                    }
                    shadow_board(&board, &cfg, &mut last_board_snapshot, &mut health, at_ms);
                    log_board(&board_log, &board, t, at_ms);
                    marathon_active = track_marathon(
                        &board,
                        &cfg,
                        &pool,
                        &mut marathon,
                        &mut marathon_tag,
                        &mut not_marathon,
                        &mut marathon_hits,
                        session_id,
                        &mut health,
                        at_ms,
                        marathon_total(last_timer_seen, t),
                        timer_clock.since(),
                        &mut marathon_keep,
                    )
                    .await;
                    watch_untracked(
                        &board,
                        &cfg,
                        marathon_active,
                        tracked_latest(&counters, &cfg, tracked_floor),
                        &mut untracked,
                        &mut health,
                        at_ms,
                    );
                    // Tracked game only — see the note at the other reference
                    // loop; these persist as this game's global records.
                    for (kind, ms, _) in &readings.refs {
                        if pane_identity.ok()
                            && sane_reference(*kind, *ms, &refs, &cfg)
                            && refs.observe(*kind, *ms)
                        {
                            record_reference(
                                &pool,
                                &shared,
                                &mut refs,
                                &mut health,
                                at_ms,
                                *kind,
                                *ms,
                            )
                            .await;
                        }
                    }
                    // A configured Sum of Best crop still covers layouts whose
                    // rows the pane pass cannot label.
                    //
                    // Tracked game only, and this one matters most: the guard
                    // is `refs.is_empty()`, which is exactly what a foreign
                    // board produces, so without the identity test this
                    // fallback fires PRECISELY when the pane is showing
                    // something else — OCRing another game's rows and storing
                    // the result as this game's Sum of Best.
                    if pane_identity.ok() && readings.refs.is_empty() {
                        if let Some((bx, by, bw2, bh2)) = reg.sob {
                            let bimg =
                                image::imageops::crop_imm(&union_img, bx, by, bw2, bh2).to_image();
                            let bp = trim_at_border(&ocr::preprocess(&bimg, &pre_counter));
                            if let Ok(txt) = ocr_engine.recognize(&ocr::to_png(&bp)?).await {
                                if let Some(v) = parse_time(txt.trim())
                                    .filter(|&v| sane_reference(RefKind::SumOfBest, v, &refs, &cfg))
                                {
                                    if refs.observe(RefKind::SumOfBest, v) {
                                        record_reference(
                                            &pool,
                                            &shared,
                                            &mut refs,
                                            &mut health,
                                            at_ms,
                                            RefKind::SumOfBest,
                                            v,
                                        )
                                        .await;
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) => warn!("pane re-read failed: {e:#}"),
            }
        }
        if let Some(g) = adopt {
            let acts = shared.acts.len().max(1) as u32;
            let mut nr = active_regs.clone();
            g.apply(&mut nr);
            let was = match pane_geom {
                Some(c) => format!(
                    "pitch {}px, counter {}",
                    c.pitch,
                    if c.counter.is_some() {
                        "found"
                    } else {
                        "missing"
                    }
                ),
                None => "configured rectangles".to_string(),
            };
            info!(
                "pane geometry re-measured: {}/{acts} split rows read, pitch {}px, counter {} (was {was}); rectangles rebuilt",
                g.rows_read,
                g.pitch,
                if g.counter.is_some() { "found" } else { "missing" },
            );
            pane_geom = Some(g);
            provisional_reads = 0;
            geom_abs = Some((nr.splits, nr.counter, nr.sob));
            geom_ink_abs = None;
            geom_ink_samples.clear();
            active_regs = nr;
            // The column moved: what was read from the old rectangle says
            // nothing about the new one.
            last_splits_crop = None;
            last_splits_values.clear();
            if let Some(st) = splits_tracker.as_mut() {
                st.rebaseline();
            }
            health.event(
                time_base.map(|b| b + t).unwrap_or_else(util::unix_ms),
                "geometry",
                format!(
                    "re-measured: {}/{acts} rows, pitch {}px",
                    g.rows_read, g.pitch
                ),
            );
        }

        {
            let mut st = shared.status.write().await;
            st.phase = tracker.phase_name().to_string();
            st.smoothed_ms = tracker.smoothed_now(t);
            st.read_age_ms = tracker.accepted_age_ms(t);
            st.last_ocr = (!text.is_empty()).then_some(text);
            st.updated_unix_ms = util::unix_ms();
            st.parse_pct =
                (health.frames > 0).then(|| health.parsed as f64 * 100.0 / health.frames as f64);
            // The lock as the status shows it: the layout and offset, and by
            // what right it holds — a board-granted lock says so, with the
            // threshold its pane reads at.
            st.layout = match lock.lock() {
                Lock::Probing => "probing".to_string(),
                Lock::Timer { .. } => format!(
                    "{} {:+},{:+}",
                    layout_names[active_layout], active_off.0, active_off.1
                ),
                Lock::Board { threshold, .. } => format!(
                    "{} {:+},{:+} (board, threshold {threshold})",
                    layout_names[active_layout], active_off.0, active_off.1
                ),
            };
        }

        let wall_now = time_base.map(|b| b + t).unwrap_or_else(util::unix_ms);
        if let Some(id) = session_id {
            if t - last_health_flush_t >= 60_000 {
                last_health_flush_t = t;
                if let Err(e) = db::update_session_health(&pool, id, &health).await {
                    warn!("failed to update session health: {e:#}");
                }
            }
            if let Some((at, tries)) = session_vod_retry.filter(|(at, _)| t >= *at) {
                session_vod_retry = None;
                match crate::twitch_hls::live_archive(&reqwest::Client::new(), &cfg.stream.channel)
                    .await
                {
                    Ok(Some((vid, created))) => {
                        if let Err(e) = db::set_session_vod(&pool, id, &vid, created).await {
                            warn!("failed to record the broadcast vod: {e:#}");
                        } else {
                            info!("broadcast vod: {vid}");
                        }
                    }
                    // Up to ten tries over twenty minutes; a broadcast Twitch
                    // is not archiving has no VOD to find.
                    _ if tries < 9 => session_vod_retry = Some((at + 120_000, tries + 1)),
                    _ => debug!("no archive found for this broadcast"),
                }
            }
        }
        // The run's identity is the FIRST board named while it is open, and it
        // is fixed the moment it is known. A pane pass that cannot name the
        // board drops `foreign_target`; the run keeps what it had. A board
        // change before the close is the runner switching games — the run
        // belongs to the game it was on, not to the one that follows, which
        // "the pane's current target wins" got backwards. And a run open while
        // the gate convicts a board nothing names is orphaned: its board could
        // not be identified, and no later name may adopt it. See
        // `CurrentRun::foreign`, `CurrentRun::orphaned`.
        // A lock the board granted is the marathon's: when none is in force
        // five minutes after the grant — the event ended, or the pane stopped
        // reading as one before a tracker was ever taken up — the timer's
        // rules apply again and the probe resumes.
        if std::mem::take(&mut marathon_keep.stillborn) && lock.drop_board() {
            info!("the marathon on the board-granted lock recorded nothing; probing layouts again now");
        }
        if let Some(Unlock::NoMarathon) = lock.tick(t, marathon_active) {
            info!("no marathon in force on the board-granted lock; probing layouts again");
        }
        // A close held for the pane pass forced for it (see `held_close`):
        // back into this frame's events once a pass has happened, or when
        // the hold runs out, to be decided by the ordinary rule below with
        // whatever the pass named.
        if let Some((ev, since)) = held_close.as_ref() {
            if passed_pane.is_some() || t - since > HELD_CLOSE_MS {
                let ev = ev.clone();
                held_close = None;
                events.insert(0, ev);
            }
        }
        // A freeze held from the last frame, decided by the pane pass forced
        // for it — or let through as it came when no pass happened within
        // FREEZE_HOLD_MS (the layout lost its lock in the same moment),
        // which is the old behaviour and says so in the log.
        let mut freeze_judged = false;
        if let Some((ev, since)) = held_freeze.as_ref() {
            let (last_ms, was_finish) = match ev {
                Event::Reset { last_ms, .. } => (*last_ms, false),
                Event::Finished { final_ms } => (*final_ms, true),
                _ => (0, false),
            };
            let verdict = match (&passed_pane, t - since > FREEZE_HOLD_MS) {
                (Some(w), _) => {
                    let t = active_regs.timer;
                    let scaled = (t.0 * PANE_UP, t.1 * PANE_UP, t.2 * PANE_UP, t.3 * PANE_UP);
                    Some(freeze_confirmed(w, scaled, last_ms))
                }
                (None, true) => Some(Frozen::Unreadable),
                (None, false) => None,
            };
            if let Some(v) = verdict {
                held_freeze = None;
                freeze_judged = true;
                // What goes through is never the TooShort reset it came in
                // as — the hold block below would only hold it again — but
                // the finish it was found to be, or a reset that says paused.
                let decided = match v {
                    Frozen::Finished(final_ms) if final_ms == last_ms => {
                        info!(
                            "timer frozen at {}: the rows of its pane bear it out (one shows it, or none is over it) — a finish",
                            format_ms(last_ms)
                        );
                        Event::Finished { final_ms }
                    }
                    Frozen::Finished(final_ms) => {
                        info!(
                            "timer frozen at {}: a split row reads {} — a finish, the timer had dropped its leading digit",
                            format_ms(last_ms),
                            format_ms(final_ms)
                        );
                        Event::Finished { final_ms }
                    }
                    Frozen::Paused => {
                        info!(
                            "timer frozen at {}: no split row shows it — paused, not finished",
                            format_ms(last_ms)
                        );
                        Event::Reset {
                            last_ms,
                            reason: crate::state::ResetReason::Paused,
                        }
                    }
                    // A finish over the floor that the pane could not
                    // gainsay stays the finish it was.
                    Frozen::Unreadable if was_finish => Event::Finished { final_ms: last_ms },
                    Frozen::Unreadable => {
                        // Nothing on the pane to judge by: a finish, unless the
                        // value is a fifth or more under his best for the game,
                        // which no finish is and a pause before a reset often
                        // is (Excitebike frozen at 5:49 against a best of 8:50,
                        // reset four seconds later, filed as his best).
                        let target = current
                            .as_ref()
                            .and_then(|c| c.foreign.as_ref())
                            .or(foreign_target.as_ref());
                        let best = match target {
                            Some(f) => db::personal_best(&pool, &f.game, &f.category)
                                .await
                                .ok()
                                .flatten()
                                .and_then(|r| r.final_time_ms),
                            None => None,
                        };
                        match best {
                            Some(b) if last_ms * 5 < b * 4 => {
                                warn!(
                                    "timer frozen at {} and the pane could not be read; a fifth under his best of {} — a pause, not a finish",
                                    format_ms(last_ms),
                                    format_ms(b)
                                );
                                Event::Reset {
                                    last_ms,
                                    reason: crate::state::ResetReason::Paused,
                                }
                            }
                            _ => {
                                warn!(
                                    "timer frozen at {} and the pane could not be read; taking it as a finish",
                                    format_ms(last_ms)
                                );
                                Event::Finished { final_ms: last_ms }
                            }
                        }
                    }
                };
                events.insert(0, decided);
            }
        }
        if let Some(cr) = current.as_mut() {
            match (
                cr.foreign.is_some(),
                foreign_target.as_ref(),
                pane_identity.ok(),
            ) {
                (false, Some(f), _) if !cr.orphaned => cr.foreign = Some(f.clone()),
                (false, None, false) => cr.orphaned = true,
                // A better spelling of the same game, or the vote's game over a
                // roster's fragment match: see `run_follows_naming`.
                (true, Some(f), _)
                    if cr
                        .foreign
                        .as_ref()
                        .is_some_and(|g| run_follows_naming(g, f)) =>
                {
                    // The attempt counter read so far was read off THIS pane,
                    // whatever the pane was called then: it goes with the run
                    // (Dragon Warrior II's counter read once, early, under
                    // the roster's Double Dragon II, and the pane never showed
                    // it again).
                    if let Some(g) = cr.foreign.as_ref() {
                        let old = (g.game.clone(), g.category.clone());
                        let new = (f.game.clone(), f.category.clone());
                        if old != new {
                            if let Some(t) = counters.remove(&old) {
                                counters.entry(new.clone()).or_insert(t);
                            }
                            // And the number already read is this pane's
                            // too: it stays with the run under its new name
                            // rather than being dropped at close as read
                            // off another game's counter.
                            if cr.ls_attempt_for.as_ref() == Some(&old) {
                                cr.ls_attempt_for = Some(new);
                            }
                        }
                    }
                    cr.foreign = Some(f.clone())
                }
                _ => {}
            }
        }
        for ev in events {
            // A foreign run's timer frozen under the tracked game's floor is a
            // finish OR a pause, and this frame cannot tell them apart; the
            // pane can, by whether a split row carries the frozen value.
            // Hold it, force a pane pass on the next frame, decide there.
            if let Event::Reset {
                last_ms,
                reason: crate::state::ResetReason::TooShort,
            } = &ev
            {
                let target = current
                    .as_ref()
                    .and_then(|c| c.foreign.as_ref())
                    .or(foreign_target.as_ref());
                if held_freeze.is_none() && target.is_some_and(|f| *last_ms >= f.min_final_ms) {
                    held_freeze = Some((ev.clone(), t));
                    last_sob_read_t = i64::MIN / 2;
                    continue;
                }
            }
            // A foreign run's timer stopped OVER the tracked game's floor is
            // the same question, and the state machine answers it "finished"
            // unasked: the floor is Ninja Gaiden's eleven minutes and says
            // nothing about a game of forty. Faxanadu, 2026-12-07: abandoned
            // in split 3 of 7 with the timer stopped at 11:23.30, filed as a
            // finish and his best, where the two before it, stopped at 10:48
            // and 9:13, went to the pane and were pauses. The pane is asked
            // here too, and only its "paused" overturns the finish.
            if let Event::Finished { .. } = &ev {
                let foreign = current
                    .as_ref()
                    .and_then(|c| c.foreign.as_ref())
                    .or(foreign_target.as_ref())
                    .is_some();
                if foreign && !freeze_judged && held_freeze.is_none() {
                    held_freeze = Some((ev.clone(), t));
                    last_sob_read_t = i64::MIN / 2;
                    continue;
                }
            }
            // Not the tracked game's, and not anyone else's either: drop it.
            // See `close_would_fabricate`.
            let would_drop = close_would_fabricate(
                pane_identity.ok() && pane_identity.tally().clear > 0,
                pane_other_passes >= FOREIGN_PANE_PASSES,
                current.as_ref().is_some_and(|c| c.orphaned),
                current
                    .as_ref()
                    .and_then(|c| c.foreign.as_ref())
                    .or(foreign_target.as_ref()),
                &ev,
            );
            if would_drop
                && held_close.is_none()
                && t - last_lock_switch_t <= HELD_CLOSE_WINDOW_MS
                && judge.last_named_at() < last_lock_switch_t
            {
                info!(
                    "a run closing just after the lock switched layouts, nothing naming it yet: holding it for a pane pass"
                );
                held_close = Some((ev.clone(), t));
                last_sob_read_t = i64::MIN / 2;
                continue;
            }
            if would_drop {
                // The old wording first, for anything that greps it; then
                // which input fired and what the run was.
                let cause = DropCause::at_close(
                    pane_identity.ok(),
                    pane_identity.tally().clear > 0,
                    pane_other_passes,
                    current.as_ref().is_some_and(|c| c.orphaned),
                );
                let facts = current
                    .as_ref()
                    .map(|run| {
                        drop_facts(
                            Some(&ev),
                            None,
                            run,
                            last_counter_seen
                                .filter(|&(_, at)| t - at <= 120_000)
                                .map(|(v, _)| v),
                        )
                    })
                    .unwrap_or_else(|| "no run open".to_string());
                warn!(
                    "dropping a run closing on a board the gate could not name: \
                     not {:?}, and nothing to file it under; cause: {}; {facts}",
                    cfg.game.name,
                    cause.describe()
                );
                if let Err(e) = db::log_transition(
                    &pool,
                    wall_now,
                    "RUNNING",
                    "DROPPED",
                    &cfg.game.name,
                    &cfg.game.category,
                    &drop_detail(cause, &facts),
                )
                .await
                {
                    warn!("failed to record the drop: {e:#}");
                }
                current = None;
                continue;
            }
            // Splits tracker follows the run lifecycle: fresh baseline per
            // run, dropped when the run ends.
            match &ev {
                Event::Started { .. } => {
                    for c in counters.values_mut() {
                        c.reset_run();
                    }
                    if cfg.splits.enabled {
                        splits_tracker = Some(crate::splits::SplitsTracker::new(
                            shared.acts.len(),
                            cfg.splits.tolerance_ms,
                            cfg.splits.confirmations,
                        ));
                        last_splits_read_t = i64::MIN / 2;
                    }
                    shared.current_splits.write().await.clear();
                }
                Event::Finished { .. } | Event::Reset { .. } => {
                    // Acts whose actual time tied the comparison never show
                    // as a change; a later act would have backfilled them,
                    // and at the run's end nothing else will. Take what the
                    // column settled on, bounded by where the run ended (a
                    // finish, or where a zeroed reset says it died — a desync
                    // or a vanished timer bounds nothing).
                    let end = match &ev {
                        Event::Finished { final_ms } => Some(*final_ms),
                        Event::Reset {
                            last_ms,
                            reason: crate::state::ResetReason::Zeroed,
                        } => Some(*last_ms),
                        _ => None,
                    };
                    if let (Some(end), Some(st), Some(cr)) =
                        (end, splits_tracker.as_mut(), current.as_mut())
                    {
                        for (idx, cum) in st.drain_stable(end) {
                            match vet_split(&shared.acts, &cr.splits, idx, cum, Some(end)) {
                                Ok(Some(act_name)) => {
                                    info!(
                                        "split: {act_name} done at {} (tied its comparison; recorded at the run's end)",
                                        format_ms(cum)
                                    );
                                    cr.splits.push(crate::splits::RecordedSplit {
                                        act_index: idx,
                                        act_name,
                                        cumulative_ms: cum,
                                    });
                                }
                                Ok(None) => {}
                                Err(why) => debug!("tied split not recorded: {why}"),
                            }
                        }
                    }
                    splits_tracker = None;
                    shared.current_splits.write().await.clear();
                }
                // Same run continues on a slipped clock: keep splits state.
                Event::Resynced { .. } => {}
            }
            if let Err(e) = handle_event(
                &pool,
                &shared,
                &announce_tx,
                announce,
                &mut current,
                foreign_target.as_ref(),
                ev,
                wall_now,
            )
            .await
            {
                // Don't let a transient DB hiccup kill the tracker.
                warn!("failed to record event: {e:#}");
            }
        }
        if let (Some(cr), Some(sid)) = (current.as_mut(), session_id) {
            if cr.session_id.is_none() {
                cr.session_id = Some(sid);
            }
        }
    }
    // Shutdown or end of input: close the session; a run still in progress
    // on a LIVE stream is simply not recorded (it's still happening).
    let capture_failed = capture_error.lock().unwrap().clone();
    if let Some(id) = session_id.take() {
        let wall_now = time_base.map(|b| b + last_t).unwrap_or_else(util::unix_ms);
        // The recording ran out with a marathon in force — a VOD replay,
        // a backfill — and it gets the close the stream-offline path gives
        // one, so a finish on the board's last pass is filed here too.
        // On a live stream it is not closed: the bot is being restarted, the
        // event goes on, and the next one carries on from the checkpoint.
        // Closing filed the game in progress at whatever its segment had
        // reached, and the real finish after the restart as a second run.
        if let Some(m) = marathon.take().filter(|_| !recorded) {
            info!("marathon left to its checkpoint: {}", m.describe());
        }
        if let Some(a) = marathon_keep.aside.take().filter(|_| !recorded) {
            info!(
                "marathon set aside, left to its checkpoint: {}",
                a.tracker.describe()
            );
        }
        let ended = marathon
            .take()
            .into_iter()
            .chain(marathon_keep.aside.take().map(|a| a.tracker));
        for mut m in ended {
            let late = m.close(wall_now);
            let unmatched = m.unmatched();
            file_completions(&pool, Some(id), &mut health, wall_now, unmatched, late).await;
            info!(
                "marathon set aside with the recording's end: {}",
                m.describe()
            );
        }
        // The tally goes in here too, not only on the stream-offline path.
        // A live broadcast ends by going offline; a VOD replay and every
        // backfill end by running out of input and came through here, so
        // the tally was written for exactly the sessions nobody inspects
        // by hand and missing from every one it is easy to check. That is
        // backwards, and it made `scripts/identity-report.sh` print a
        // blank "passes:" line for all of them.
        health.event(wall_now, "identity-tally", pane_identity.tally().describe());
        if let Err(e) = db::update_session_health(&pool, id, &health).await {
            warn!("failed to update session health: {e:#}");
        }
        info!(
            "{}",
            session_ending_line(
                id,
                &session_counts,
                ocr::tesseract_calls(),
                &pane_identity.tally().describe(),
            )
        );
        if capture_failed.is_some() {
            warn!("session #{id} left open: the capture did not complete");
        } else if let Err(e) = db::close_session(&pool, id, wall_now).await {
            warn!("failed to close session {id}: {e:#}");
        }
    }
    if let Some(e) = capture_failed {
        anyhow::bail!("capture failed: {e}");
    }
    Ok(())
}

/// Where a run goes when the pane is timing a game this deployment does
/// not track, under `follow_title = "track"`.
///
/// Resolved when the run CLOSES, never when it starts. `Event::Started`
/// fires about 1.5 s into a run and the pane header is re-read once a
/// minute, so a target chosen at the start belongs to whatever was on
/// screen up to a minute earlier — which is how, on a twenty-game day,
/// an attempt of the next game gets filed under the last one. Deciding
/// at close can lose a run to a late switch; it cannot misfile one.
#[derive(Debug, Clone)]
struct ForeignRun {
    game: String,
    category: String,
    /// The floor that decides finish from death for THIS run, since the
    /// configured `min_final_ms` belongs to the tracked game.
    min_final_ms: i64,
}

/// Does an open run named `old` take a later naming `new`?
///
/// The same game named again with a better spelling or its category read
/// right: a title vote names a game on its third pass with whatever
/// spellings those three had ("rystalis [io Wild Warp]") and keeps
/// improving while the run is open; the run carries the game it was named
/// for and its spelling follows. Never another game of the vote's: a target
/// for a different fold is the board he switched to.
///
/// One exception, the other way round. The rosters forgive a fragment: a
/// Dragon Warrior II header read "Dragon Il" at the start of a run named
/// Double Dragon II, and the vote could not yet say otherwise because the
/// pane's rows did not read for the first half hour. A run named by a
/// roster takes a game the vote names later when the two share a word of
/// four letters (the fragment the roster matched) and their numerals agree:
/// three whole readings of a header outrank one fragment of it. It cannot
/// run the other way: the game taken is one no roster names.
///
/// And a run named for a spelling nobody knows takes a known game named
/// later when that spelling is a damaged read of it by the terms the pane's
/// memory uses (`Known::still`): on a pane first read at its worst the vote
/// has minted "sta Mano s Za Nu Dashl" by the third minute, and the
/// dictionary places Celeste Mario's Zap n Dash only once the header has
/// read well three times.
fn run_follows_naming(old: &ForeignRun, new: &ForeignRun) -> bool {
    if old.game == new.game && old.category == new.category {
        return false;
    }
    let known = crate::known::shipped();
    if let Some(i) = known.named(&new.game) {
        if known.named(&old.game).is_none()
            && crate::roster::canonical_foreign(&old.game).is_none()
            && known.still(&old.game, i)
        {
            return true;
        }
    }
    // The vote's own join rule: the stem within a fifth of its length in
    // edits ("rystalis" to "Crystalis"), the sequel number equal.
    let (os, oq) = crate::roster::fold_title(&old.game);
    let (ns, nq) = crate::roster::fold_title(&new.game);
    if oq == nq && (os == ns || board::edit_close(&os, &ns)) {
        return true;
    }
    let words = |g: &str| -> Vec<String> {
        board::normalise_title(g)
            .split(' ')
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    };
    let numeral = |w: &str| {
        w.chars().all(|c| c.is_ascii_digit()) || w.chars().all(|c| matches!(c, 'i' | 'v' | 'x'))
    };
    let (ow, nw) = (words(&old.game), words(&new.game));
    let shared = ow
        .iter()
        .any(|w| w.chars().count() >= 4 && !numeral(w) && nw.contains(w));
    let numerals_agree = ow.iter().find(|w| numeral(w)) == nw.iter().find(|w| numeral(w));
    shared
        && numerals_agree
        && crate::roster::canonical_foreign(&old.game).is_some()
        && crate::roster::canonical_foreign(&new.game).is_none()
}

/// One parsed reading of a game's attempt counter, off the counter crop or
/// off the pane's header, into that game's tracker; what it decides goes on
/// the run. `tracked` says the reading is the tracked game's, whose latest
/// number the identity gate also remembers (`with_counter`).
#[allow(clippy::too_many_arguments)]
async fn observe_counter(
    counters: &mut std::collections::HashMap<(String, String), crate::counter::CounterTracker>,
    pool: &sqlx::SqlitePool,
    key: &(String, String),
    tracked: bool,
    v: i64,
    t: i64,
    cr: &mut CurrentRun,
    health: &mut db::SessionHealth,
    last_counter_seen: &mut Option<(i64, i64)>,
    session_id: Option<i64>,
    time_base: Option<i64>,
) -> Result<()> {
    use crate::counter::CounterEvent;
    if !counters.contains_key(key) {
        let seed = db::max_ls_attempt(pool, &key.0, &key.1).await?;
        counters.insert(key.clone(), crate::counter::CounterTracker::new(seed));
    }
    let counter = counters.get_mut(key).expect("inserted above");
    let whose = if tracked {
        String::new()
    } else {
        format!(" ({})", key.0)
    };
    let at = time_base.map(|b| b + t).unwrap_or_else(util::unix_ms);
    match counter.observe(v, t) {
        CounterEvent::Ignore => {}
        CounterEvent::Adopt(v) => {
            if tracked {
                *last_counter_seen = Some((v, t));
            }
            info!("livesplit attempt counter: {v}{whose}");
            health.counter_reads += 1;
            cr.ls_attempt = Some(v);
            cr.ls_attempt_for = Some(key.clone());
        }
        CounterEvent::Rebase(v) => {
            if tracked {
                *last_counter_seen = Some((v, t));
            }
            warn!("attempt counter{whose} restarted at {v} (a new splits file?); numbering follows it");
            health.event(at, "counter", format!("restarted at {v}"));
            health.counter_reads += 1;
            cr.ls_attempt = Some(v);
            cr.ls_attempt_for = Some(key.clone());
        }
        CounterEvent::Revert { bogus, to } => {
            warn!(
                "attempt counter{whose} {bogus} was a misread (two runs in a row read lower, ending at {to}); reverting"
            );
            if let Some(sid) = session_id {
                match db::clear_ls_attempt(pool, sid, &key.0, &key.1, bogus).await {
                    Ok(n) if n > 0 => info!("cleared run number {bogus} from {n} run(s)"),
                    Ok(_) => {}
                    Err(e) => warn!("failed to clear run number {bogus}: {e:#}"),
                }
            }
            health.event(at, "counter", format!("{bogus} was a misread; now {to}"));
            health.counter_reads += 1;
            cr.ls_attempt = Some(to);
            cr.ls_attempt_for = Some(key.clone());
        }
    }
    Ok(())
}

/// The LiveSplit number a run keeps when it closes under `game`/`category`:
/// only one read off that game's own counter. A run whose target changed
/// after its number was adopted drops it, whatever the sequence.
fn numbered_as(
    ls_attempt: Option<i64>,
    adopted_for: Option<&(String, String)>,
    game: &str,
    category: &str,
) -> Option<i64> {
    ls_attempt.filter(|_| adopted_for.is_some_and(|(g, c)| g == game && c == category))
}

/// How far a recorded time may exceed the run's own wall-clock lifetime
/// before it is refused.
///
/// A run's start is BACK-DATED by the timer value at the moment it started
/// (`started_unix_ms = now - timer_ms`), so for any healthy run the timer at
/// the end and the elapsed wall clock are the same number. A timer showing
/// MORE time than the run has existed for is not a slow reading or a
/// dropout — a dropout makes the lifetime longer, not shorter — it is a
/// clock that has been inflated.
///
/// Measured across all 3541 runs in the reference database: the largest
/// legitimate overshoot is **2.3 s** (Ninja Gaiden, 3137 runs), and the
/// three rows this exists to prevent overshoot by **596-599 s**. Thirty
/// seconds sits thirteen times above the worst honest case and twenty times
/// below the defect.
const IMPOSSIBLE_OVERSHOOT_MS: i64 = 30_000;

/// `Some(overshoot)` when the value cannot be what the timer showed.
fn impossible_time(value_ms: i64, started_unix_ms: i64, now: i64) -> Option<i64> {
    let over = value_ms - (now - started_unix_ms);
    (over > IMPOSSIBLE_OVERSHOOT_MS).then_some(over)
}

/// Whether closing this run now would write a row for a game the gate has
/// decided is NOT on screen.
///
/// The gate suspends after two convicting passes. A run can start in the
/// window between the first and the second — the timer is still fed until
/// suspension — and it starts as the tracked game, because that is what
/// `Shared.game` is. If the board names a game, the target is set at
/// suspension and the run carries it to its close. If the board names
/// NOTHING (a one-row Mini Putt pane whose title row reads "Traditional"),
/// there is no target to carry, the feed goes illegible, and three minutes
/// later the run closes as `disappeared` — and would be filed as a Ninja
/// Gaiden reset with Mini Putt's attempt counter on it. That is the
/// wrong-data defect this whole gate exists to prevent, one step removed.
///
/// So: convicted, and nothing to file it under, means the row is not
/// written. The cost is a real run of the tracked game lost when his own
/// header misreads twice in a row, which a replay recovers; a fabricated
/// row cannot be told from a real one afterwards.
/// The board as the pane pass read it, with the attempt counter filled in
/// from the run loop's own read when the pass could not see one.
///
/// The identity gate takes its Counter signal from the board pass, and on a
/// one-row pane that pass sees no counter at all — while the run loop, two
/// seconds earlier, read "6" off the same screen and logged it. Without
/// this the gate had one signal against a Mini Putt board (a header reading
/// "Traditional") and stayed undecided; a 4:43 Mini Putt run was filed as a
/// Ninja Gaiden reset. With it, 6 against a floor of 94 000 is the second
/// signal, the gate convicts, and the run is orphaned and dropped. Only a
/// read from the last two minutes counts, and only when the pass saw
/// nothing: a board that reads its own counter is believed over a memory.
fn with_counter(mut board: Board, seen: Option<(i64, i64)>, t: i64) -> Board {
    if board.counter.is_none() {
        if let Some((v, _)) = seen.filter(|&(_, at)| t - at <= 120_000) {
            board.counter = Some(v.to_string());
        }
    }
    board
}

fn close_would_fabricate(
    gate_ok: bool,
    foreign_pane: bool,
    orphaned: bool,
    target: Option<&ForeignRun>,
    ev: &Event,
) -> bool {
    let closing = matches!(ev, Event::Reset { .. } | Event::Finished { .. });
    // `gate_ok` is also false until the gate has acquitted the pane once this
    // session: a run begins as the tracked game, and a bot started cold under
    // another game's pane whose header reads nothing for ten minutes (the
    // Uninvited pane, 2026-10-20) filed two of its attempts as Ninja Gaiden.
    // On the tracked game's own pane the first pass acquits.
    // `foreign_pane`: the header has read as another game, not a fragment of
    // this one, on two passes running, whether or not the gate has convicted.
    // Dragon Warrior II's "Any%" line matches the tracked game's, so the gate
    // stayed undecided for a day, and a run closing then was filed as Ninja
    // Gaiden: a run of a game nobody has named yet is dropped, not invented.
    closing && (orphaned || ((!gate_ok || foreign_pane) && target.is_none()))
}

/// The log line for a finish of another game. Not the tracked game's
/// "NEW season best": that label, the milestones and the season are Ninja
/// Gaiden's, and the first time ever recorded for a game is not a record of
/// anything. Shared by the two paths a foreign finish arrives on — the
/// finish event, and the reset the state machine calls a frozen timer under
/// the tracked game's floor — which had drifted apart in wording.
fn foreign_finish_line(game: &str, category: &str, final_ms: i64, prior: Option<i64>) -> String {
    match prior {
        Some(b) if final_ms < b => format!(
            "{game} finished in {} — best recorded (was {}) [{category}]",
            format_ms(final_ms),
            format_ms(b)
        ),
        Some(b) => format!(
            "{game} finished in {} [{category}] (best recorded is {})",
            format_ms(final_ms),
            format_ms(b)
        ),
        None => format!(
            "{game} finished in {} [{category}] — the first time recorded for it",
            format_ms(final_ms)
        ),
    }
}

/// How long a foreign run's frozen timer is held for a pane pass before it
/// goes through undecided. A pass is forced on the very next frame; only a
/// layout that lost its lock in the same moment gets this far.
const FREEZE_HOLD_MS: i64 = 5_000;

/// Whether the pane, read while the timer stands frozen at `last_ms`, shows
/// that value in a split row. LiveSplit writes the final split's cumulative
/// time into its row when the run ends, so a finished board carries the
/// timer's value in a row; a paused timer leaves the row it was in blank,
/// and every row it did fill reads earlier than the timer.
///
/// Decided from the pass's raw words, not `read_board`'s rows: that reader
/// keeps only rows above the timer crop, and on a short board the final
/// row sits inside it — the crops show "11:21.2" directly over the timer's
/// own "11:21.21". A row's digits stand about a third as tall as the
/// timer's, so everything under a quarter of the crop's height is a row
/// and the rest is the timer reading itself, which is the frozen value by
/// definition and proves nothing. The rows print tenths where the timer
/// has hundredths.
///
/// The pane can also correct the timer. The glyph reader reads the timer
/// from its own crop, and a crop that has drifted off the digits reads
/// "3:14.54" for a timer at 13:14.54; the pane pass reads the same digits
/// whole, as the tallest time-shaped word on the pane. When that reading
/// and a row agree with each other and not with the frozen value, the run
/// ended at THEIR value — two reads of the pane against one clipped crop.
/// A step rule ("the row is the frozen value plus ten minutes") was the
/// first cut and is wrong: a paused Crisis Force board had its PB row,
/// 11:18.4, exactly ten minutes over the paused timer at 1:18.44.
///
/// `Unreadable` when no row-sized time is on the pane at all — a pane that
/// could not be read, not one that disagrees.
fn freeze_confirmed(words: &[ocr::Word], timer: R, last_ms: i64) -> Frozen {
    // `timer` is the timer's rectangle in the words' frame: the words in it
    // are the timer's own reading, every other time-shaped word a row. Told
    // apart by height before, a quarter of the timer crop, which a larger
    // pane's rows exceed: its final row carrying the frozen value was then
    // counted as the timer and a finish went down as a pause.
    let inside = |w: &ocr::Word| {
        let (cx, cy) = (w.x + w.w / 2, w.y + w.h / 2);
        cx >= timer.0 && cx < timer.0 + timer.2 && cy >= timer.1 && cy < timer.1 + timer.3
    };
    let times = |own: bool| {
        words
            .iter()
            .filter(move |w| inside(w) == own)
            .filter_map(|w| crate::timeparse::parse_time(&w.text))
    };
    let rows: Vec<i64> = times(false).collect();
    // A finished run's time is the largest on its pane: every row is a
    // split he has passed, and the sum of best and the record are under
    // it. A row over the value is the comparison of a split not reached,
    // and then a row AT the value is a comparison too. The Flintstones,
    // 2026-10-21: stopped at 5:24.50 in split 4 of 8, whose comparison was
    // 5:24.6, and filed as a finish 69% under his best.
    let beyond = |v: i64| rows.iter().any(|&ms| ms > v + 1_000);
    if !beyond(last_ms) && rows.iter().any(|&ms| (ms - last_ms).abs() <= 150) {
        return Frozen::Finished(last_ms);
    }
    // The pane's own reading of the timer, where a row agrees with it and
    // it is not far UNDER the frozen value: lost digits only ever read low,
    // so the truth is the frozen value or more (a second of slack is a
    // misread hundredth, five seconds the bound).
    let whole = times(true).find(|&t| {
        (t - last_ms).abs() > 150
            && t + 5_000 >= last_ms
            && !beyond(t)
            && rows.iter().any(|&r| (r - t).abs() <= 300)
    });
    // Rows read and none at the value. With a row over it, or nothing near
    // it, that is a pause. With every row under it and one at half of it or
    // more, the value is the largest time on the pane, which is what a
    // finish looks like when its own row was not read: a best is written
    // in gold, the reader's worst colour (Uninvited, 2026-10-29: his 10:58
    // over rows 1:36.0, 3:27.1 and 7:39.6, filed as a pause).
    let largest = !beyond(last_ms) && rows.iter().any(|&ms| ms * 2 >= last_ms);
    match (whole, !rows.is_empty()) {
        (Some(ms), _) => Frozen::Finished(ms),
        (None, true) if largest => Frozen::Finished(last_ms),
        (None, true) => Frozen::Paused,
        (None, false) => Frozen::Unreadable,
    }
}

/// What the pane says about a frozen timer: see `freeze_confirmed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Frozen {
    /// The run ended, at this value — the timer's, or a row's where the
    /// timer had dropped its leading digit.
    Finished(i64),
    /// Rows read and none carries the timer: paused, not finished.
    Paused,
    /// Nothing row-sized read on the pane.
    Unreadable,
}

#[allow(clippy::too_many_arguments)]
async fn handle_event(
    pool: &sqlx::SqlitePool,
    shared: &Arc<Shared>,
    announce_tx: &mpsc::UnboundedSender<String>,
    announce: bool,
    current: &mut Option<CurrentRun>,
    foreign: Option<&ForeignRun>,
    ev: Event,
    now: i64,
) -> Result<()> {
    match ev {
        Event::Started { timer_ms } => {
            let (game, category) = shared.game.read().await.clone();
            let attempt_number = db::next_attempt_number(pool, &game, &category).await?;
            // What it is filed as here is provisional under `track`: the
            // target is resolved again when the run closes. Say so in the
            // log, or a Die Hard attempt reads as a Ninja Gaiden one for as
            // long as it lasts and only the closing line corrects it.
            match foreign {
                Some(f) => info!(
                    "run started: {} [{}] (pane is not {game}; number assigned at close) (timer at {})",
                    f.game,
                    f.category,
                    format_ms(timer_ms)
                ),
                None => info!(
                    "run started: {game} [{category}] attempt #{attempt_number} (timer at {})",
                    format_ms(timer_ms)
                ),
            }
            db::log_transition(
                pool,
                now,
                "IDLE",
                "RUNNING",
                &game,
                &category,
                &format!("timer_ms={timer_ms}"),
            )
            .await?;
            *current = Some(CurrentRun {
                game,
                category,
                attempt_number,
                // The timer already shows `timer_ms`, so the run actually
                // began that long ago (also correct when joining mid-run).
                started_unix_ms: now - timer_ms,
                session_id: None, // patched in by the frame loop
                ls_attempt: None,
                ls_attempt_for: None,
                splits: Vec::new(),
                foreign: foreign.cloned(),
                orphaned: false,
            });
        }
        Event::Finished { final_ms } => {
            let Some(mut run) = current.take() else {
                warn!("finish event with no run in progress; ignoring");
                return Ok(());
            };
            // The board the run was on — carried from the first pass that named
            // one — else the pane's current target, for a run that never had one.
            let target = run.foreign.clone().or_else(|| foreign.cloned());
            let target = target.as_ref();
            // A finish is the value that gets published as a record, so it is
            // the one place an inflated clock does lasting damage. On
            // 2026-09-10 a Monster Party run that lasted 22:37 was recorded
            // as a 32:36 FINISH and became that game's best on the site,
            // because the tracker's baseline was ten minutes ahead after a
            // burst of desync restarts. Refuse rather than guess: a dropped
            // run can be recovered by replaying the VOD, a fabricated record
            // cannot be told from a real one afterwards.
            // Named as it will be FILED, not as it started: under `track` the
            // run began as the tracked game and is retargeted below, and the
            // first refusals logged "Ninja Gaiden" for Monster Party rows.
            let (named_game, named_cat) = target
                .map(|f| (f.game.as_str(), f.category.as_str()))
                .unwrap_or((run.game.as_str(), run.category.as_str()));
            if let Some(over) = impossible_time(final_ms, run.started_unix_ms, now) {
                warn!(
                    "refusing a {} finish of {}: the run has only existed for {}, \
                     so the timer is {} ahead of what it can be (clock inflated; \
                     the run is dropped, not guessed at)",
                    named_game,
                    format_ms(final_ms),
                    format_ms(now - run.started_unix_ms),
                    format_ms(over),
                );
                db::log_transition(
                    pool,
                    now,
                    "RUNNING",
                    "DROPPED",
                    named_game,
                    named_cat,
                    &format!("final_ms={final_ms} overshoot_ms={over}"),
                )
                .await?;
                return Ok(());
            }
            // Same retarget as the Reset arm: game, category and attempt
            // number resolved NOW, the LiveSplit number only if it was read
            // off this game's counter, no splits.
            if let Some(f) = target {
                run.game = f.game.clone();
                run.category = f.category.clone();
                run.ls_attempt = numbered_as(
                    run.ls_attempt,
                    run.ls_attempt_for.as_ref(),
                    &run.game,
                    &run.category,
                );
                run.splits.clear();
                run.attempt_number =
                    db::next_attempt_number(pool, &run.game, &run.category).await?;
            }
            // The final act's split IS the finish; the run usually ends
            // before the slow splits cadence can confirm the row change, and
            // the finish time outranks whatever the column said for that row.
            //
            // Never on a foreign run: `shared.acts` is the TRACKED game's six
            // acts, and splicing its last one onto a Die Hard finish invents
            // an "Act 6" the board never showed. The retarget above empties
            // the splits, so the `is_empty` guard already covers this — it is
            // named anyway, because that is the guard being right by accident
            // and any edit that reorders the two would ship the bug.
            let n_acts = shared.acts.len();
            if target.is_none() && n_acts > 0 && !run.splits.is_empty() {
                run.splits.retain(|s| s.act_index != n_acts - 1);
                run.splits.push(crate::splits::RecordedSplit {
                    act_index: n_acts - 1,
                    act_name: shared.acts[n_acts - 1].0.clone(),
                    cumulative_ms: final_ms,
                });
            }
            let tracked_best = db::personal_best_since(
                pool,
                &run.game,
                &run.category,
                shared.record_since(&run.game),
            )
            .await?
            .and_then(|r| r.final_time_ms);
            // The record to beat includes any pre-tracking baseline, so we
            // never announce a "record" the runner has already beaten.
            //
            // The baseline is the TRACKED game's, and only its own runs may
            // be measured against it. Ninja Gaiden's is about 11:35 and every
            // Big 20 goal is minutes; folding it in would make each of the
            // five Die Hard finishes in replays/diehard a "new record",
            // announced in his channel. A foreign game's record is whatever
            // it has done under its own name, and nothing before that.
            let baseline = match target {
                Some(_) => None,
                None => *shared.baseline_best_ms.read().await,
            };
            let prior_pb = match (tracked_best, baseline) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (a, b) => a.or(b),
            };
            let is_pb = prior_pb.map(|b| final_ms < b).unwrap_or(true);
            let run_id = db::insert_run(
                pool,
                NewRun {
                    game: &run.game,
                    category: &run.category,
                    attempt_number: run.attempt_number,
                    started_at_ms: run.started_unix_ms,
                    ended_at_ms: now,
                    outcome: db::OUTCOME_FINISHED,
                    reset_reason: None,
                    final_time_ms: Some(final_ms),
                    last_timer_ms: Some(final_ms),
                    session_id: run.session_id,
                    ls_attempt: run.ls_attempt,
                },
            )
            .await?;
            if !run.splits.is_empty() {
                db::insert_splits(pool, run_id, &run.splits).await?;
            }
            db::log_transition(
                pool,
                now,
                "RUNNING",
                "FINISHED",
                &run.game,
                &run.category,
                &format!("final_ms={final_ms}"),
            )
            .await?;
            let label = &shared.record_label;
            // His own LiveSplit counter is the run's identity when we have it;
            // the chat replies name runs by the same rule.
            let run_no = db::run_no(run.ls_attempt, run.attempt_number);
            // A foreign run gets its own sentence. `record_label` is "season
            // best", which is the tracked game's word — he resets his Ninja
            // Gaiden splits every season and nothing of the sort is true of
            // a Big 20 game — and calling the FIRST time ever recorded for a
            // game a "NEW season best" is two wrong claims in four words.
            // The first live one said exactly that about Kid Klown. It never
            // reached chat, which is suppressed below, but the log is the
            // surface this gets debugged from and it should not lie either.
            let msg = if let Some(f) = target {
                foreign_finish_line(&run.game, &f.category, final_ms, prior_pb)
            } else if is_pb {
                format!(
                    "Run finished in {} — NEW {label} for {} [{}]! ({run_no})",
                    format_ms(final_ms),
                    run.game,
                    run.category,
                )
            } else {
                format!(
                    "Run finished in {} ({} [{}], {run_no}; {label} is {})",
                    format_ms(final_ms),
                    run.game,
                    run.category,
                    format_ms(prior_pb.unwrap_or(0))
                )
            };
            info!("{msg}");
            // A foreign run is recorded, not announced. `record_label` is
            // the tracked game's word for its record ("season best"), the
            // milestone rules and the season are its own, and the chat
            // replies answer questions about it — so the bot has nothing
            // true to say in his channel about a Die Hard time yet. It goes
            // in the log and the database; talking about it is a separate
            // decision from recording it.
            if announce && target.is_none() {
                let _ = announce_tx.send(msg);
            }
        }
        Event::Resynced { from_ms, to_ms } => {
            let (game, category) = shared.game.read().await.clone();
            info!(
                "stream clock slipped: re-anchored {} -> {} (same run continues)",
                format_ms(from_ms),
                format_ms(to_ms)
            );
            db::log_transition(
                pool,
                now,
                "RUNNING",
                "RUNNING",
                &game,
                &category,
                &format!("resync from_ms={from_ms} to_ms={to_ms}"),
            )
            .await?;
        }
        Event::Reset { last_ms, reason } => {
            let Some(mut run) = current.take() else {
                warn!("reset event with no run in progress; ignoring");
                return Ok(());
            };
            let target = run.foreign.clone().or_else(|| foreign.cloned());
            let target = target.as_ref();
            // Same impossibility test as the finish, and for the same
            // reason one step down: `last_timer_ms` is how far he got, it
            // draws the death chart, and the three rows that started this
            // were two resets and a finish. A reset does less damage than a
            // fabricated record, which is why this only warns about the
            // finish by name — but a death eleven minutes into a game he
            // has never survived two minutes of is still a lie.
            // Named as it will be FILED, not as it started: under `track` the
            // run began as the tracked game and is retargeted below, and the
            // first refusals logged "Ninja Gaiden" for Monster Party rows.
            let (named_game, named_cat) = target
                .map(|f| (f.game.as_str(), f.category.as_str()))
                .unwrap_or((run.game.as_str(), run.category.as_str()));
            if let Some(over) = impossible_time(last_ms, run.started_unix_ms, now) {
                warn!(
                    "refusing a {} reset at {}: the run has only existed for {}, \
                     so the timer is {} ahead of what it can be",
                    named_game,
                    format_ms(last_ms),
                    format_ms(now - run.started_unix_ms),
                    format_ms(over),
                );
                db::log_transition(
                    pool,
                    now,
                    "RUNNING",
                    "DROPPED",
                    named_game,
                    named_cat,
                    &format!(
                        "last_ms={last_ms} overshoot_ms={over} reason={}",
                        reason.as_str()
                    ),
                )
                .await?;
                return Ok(());
            }
            // A foreign run's completion arrives here, not at Finished:
            // the state machine calls a frozen timer under `min_final_ms`
            // too short to be a finish, and that floor is 11 minutes
            // because a Ninja Gaiden run is 11:35. Every Big 20 goal is
            // shorter, so under the tracked game's floor a Die Hard WIN
            // is written as a Ninja Gaiden death — replays/diehard holds
            // five of exactly that, and it is the default for a foreign
            // run rather than an edge case.
            if let Some(f) = target {
                run.game = f.game.clone();
                run.category = f.category.clone();
                // The LiveSplit number stays only if it was read off THIS
                // game's counter: each splits file is its own sequence.
                run.ls_attempt = numbered_as(
                    run.ls_attempt,
                    run.ls_attempt_for.as_ref(),
                    &run.game,
                    &run.category,
                );
                // The acts are the tracked game's six. Whatever was
                // collected off another board is not this game's splits.
                run.splits.clear();
                run.attempt_number =
                    db::next_attempt_number(pool, &run.game, &run.category).await?;
                if reason == crate::state::ResetReason::TooShort && last_ms >= f.min_final_ms {
                    let prior = db::personal_best_since(
                        pool,
                        &run.game,
                        &run.category,
                        shared.record_since(&run.game),
                    )
                    .await?
                    .and_then(|r| r.final_time_ms);
                    info!(
                        "{}",
                        foreign_finish_line(&run.game, &f.category, last_ms, prior)
                    );
                    let run_id = db::insert_run(
                        pool,
                        NewRun {
                            game: &run.game,
                            category: &run.category,
                            attempt_number: run.attempt_number,
                            started_at_ms: run.started_unix_ms,
                            ended_at_ms: now,
                            outcome: db::OUTCOME_FINISHED,
                            reset_reason: None,
                            final_time_ms: Some(last_ms),
                            last_timer_ms: Some(last_ms),
                            session_id: run.session_id,
                            ls_attempt: run.ls_attempt,
                        },
                    )
                    .await?;
                    // The transitions table is the third instrumentation
                    // layer and is read by hand when a run looks wrong; a
                    // path that inserts a run without one leaves that run
                    // with no trace of how it was decided.
                    db::log_transition(
                        pool,
                        now,
                        "RUNNING",
                        "FINISHED",
                        &run.game,
                        &run.category,
                        &format!("final_ms={last_ms} (retargeted; {} floor)", f.min_final_ms),
                    )
                    .await?;
                    debug!("recorded foreign finish as run {run_id}");
                    return Ok(());
                }
            }
            let run_id = db::insert_run(
                pool,
                NewRun {
                    game: &run.game,
                    category: &run.category,
                    attempt_number: run.attempt_number,
                    started_at_ms: run.started_unix_ms,
                    ended_at_ms: now,
                    outcome: db::OUTCOME_RESET,
                    reset_reason: Some(reason.as_str()),
                    final_time_ms: None,
                    last_timer_ms: Some(last_ms),
                    session_id: run.session_id,
                    ls_attempt: run.ls_attempt,
                },
            )
            .await?;
            // Splits of dead runs still feed gold-segment stats.
            if !run.splits.is_empty() {
                db::insert_splits(pool, run_id, &run.splits).await?;
            }
            db::log_transition(
                pool,
                now,
                "RUNNING",
                "RESET",
                &run.game,
                &run.category,
                &format!("last_ms={last_ms} reason={}", reason.as_str()),
            )
            .await?;
            info!(
                "run reset at {} ({}) — attempt #{}",
                format_ms(last_ms),
                reason.as_str(),
                run.attempt_number
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::LayoutSearchCfg;

    /// 2026-12-14: a tracker rebuilt on the next event's board at the end of
    /// the broadcast, with nothing recorded, must not rename a session whose
    /// ten games belong to the event before it. Once it files a game it may,
    /// and an untagged session is named by the first tracker that asks.
    #[test]
    fn a_tracker_that_has_recorded_nothing_does_not_rename_the_session() {
        // What happened that day, and what it would take to rename.
        assert!(!retags(Some("Arcathlon"), "Arcathlon #2", 0));
        assert!(retags(Some("Arcathlon"), "Arcathlon #2", 1));
        // An untagged session is named on the first pass, recorded or not.
        assert!(retags(None, "Arcathlon", 0));
        assert!(retags(None, "Arcathlon #2", 0));
        // The number is never taken off, however much the tracker recorded.
        assert!(!retags(Some("Arcathlon #2"), "Arcathlon", 0));
        assert!(!retags(Some("Arcathlon #2"), "Arcathlon", 10));
        // Nothing to write when the tag is already the one wanted.
        assert!(!retags(Some("Arcathlon #2"), "Arcathlon #2", 3));
        // Another number from a tracker with a game filed: its event.
        assert!(retags(Some("Arcathlon #1"), "Arcathlon #2", 2));
        assert!(!retags(Some("Arcathlon #1"), "Arcathlon #2", 0));
    }

    /// The close line keeps the wording `scripts/daily-summary.sh` greps,
    /// reports a session's counters from where they were reset rather than
    /// the process's totals, and carries the tesseract calls and probing
    /// seconds after the identity tally.
    #[test]
    fn the_session_close_line_counts_from_the_session_open() {
        let health = db::SessionHealth {
            frames: 30281,
            parsed: 8330,
            events: vec![serde_json::json!({}); 3],
            ..Default::default()
        };
        // A process that had already made 5000 tesseract calls opens a
        // session, which then makes 1234 more.
        let mut c = SessionCounters::opened(5000);
        c.ocr_skipped = 17;
        c.cnn_hits = 3277;
        c.cnn_declines = 977;
        c.glyph_hits = 900;
        c.glyph_declines = 77;
        c.probing = std::time::Duration::from_millis(3_725_900);
        let line = session_close_line(359, &health, &c, 6234, "466 clear, 238 convicting");
        assert_eq!(
            line,
            "session #359 closed (8330 of 30281 frames read, 3 layout events, 17 OCR passes skipped as static, cnn reader 3277 read / 977 declined, glyph reader 900 read / 77 declined; identity 466 clear, 238 convicting; 1234 tesseract calls, 3725 s probing)"
        );
        // daily-summary.sh: `grep -oE 'glyph reader [0-9]+ read / [0-9]+ declined'`.
        assert!(line.contains("glyph reader 900 read / 77 declined;"));
        // A reset session starts from nothing but the engine's running count.
        let reopened = SessionCounters::opened(6234);
        assert_eq!(
            reopened,
            SessionCounters {
                tesseract_base: 6234,
                ..Default::default()
            }
        );
        assert!(
            session_close_line(360, &db::SessionHealth::default(), &reopened, 6234, "").ends_with(
                "glyph reader 0 read / 0 declined; identity ; 0 tesseract calls, 0 s probing)"
            )
        );
        // A replay's session ends with its input and logs the other line:
        // the same two counters, and not the wording the summary greps.
        let ending = session_ending_line(359, &c, 6234, "466 clear, 238 convicting");
        assert_eq!(
            ending,
            "session #359 ending: identity 466 clear, 238 convicting; 1234 tesseract calls, 3725 s probing"
        );
        assert!(!ending.contains("closed ("));
    }

    /// The probe's lazily built crop is the one it used to build eagerly:
    /// the same pixels and the same PNG, and nothing built until asked.
    #[test]
    fn lazy_probe_image_is_the_eager_one_built_on_demand() {
        let crop = GrayImage::from_fn(40, 12, |x, y| image::Luma([((x * 7 + y * 13) % 256) as u8]));
        let pre = ocr::PreprocessCfg {
            upscale: 4,
            threshold: 120,
            invert: true,
            auto_threshold: true,
        };
        let lazy = LazyProc::new(&crop, &pre);
        assert!(lazy.proc.get().is_none(), "built before it was asked for");
        let eager = ocr::preprocess(&crop, &pre);
        assert_eq!(lazy.get(), &eager);
        assert_eq!(lazy.png().unwrap(), ocr::to_png(&eager).unwrap());
        assert_eq!(lazy.get().dimensions(), (160, 48));
    }
    /// The pane rectangle keeps a line of headroom above its highest crop:
    /// the header lives there, and a measurement that places the rows a
    /// line low must not pull the top edge down over it.
    #[test]
    fn pane_rect_keeps_a_line_of_headroom_above_the_crops() {
        let regs = Regions {
            union: (0, 0, 800, 700),
            timer: (220, 206, 340, 162),
            splits: Some((390, 70, 150, 216)),
            counter: Some((465, 56, 90, 50)),
            sob: None,
        };
        let (x, y, w, h) = pane_rect(&regs, 800, 700);
        assert_eq!((x, y), (220 - 12, 56 - 12 - 36));
        assert_eq!((x + w, y + h), (220 + 340 + 12, 206 + 162 + 12));
        // Rows and counter measured 12 px low: the header is still inside.
        let low = Regions {
            splits: Some((390, 82, 150, 216)),
            counter: Some((465, 68, 90, 50)),
            ..regs
        };
        assert!(pane_rect(&low, 800, 700).1 <= 56 - 12);
    }

    /// Probing says it is still going every ten minutes, counted from
    /// where it began, and not before.
    #[test]
    fn probing_speaks_up_every_ten_minutes() {
        let mut since = None;
        assert_eq!(probing_heartbeat(&mut since, 1_000), None);
        assert_eq!(probing_heartbeat(&mut since, 599_000), None);
        assert_eq!(probing_heartbeat(&mut since, 601_000), Some(10));
        assert_eq!(probing_heartbeat(&mut since, 900_000), None);
        assert_eq!(probing_heartbeat(&mut since, 1_201_000), Some(20));
        // A lock in between starts the count again.
        since = None;
        assert_eq!(probing_heartbeat(&mut since, 1_300_000), None);
    }

    /// The takeover line gives the reason that separated the two fits.
    #[test]
    fn the_takeover_reason_is_what_separated_the_fits() {
        // (layout, named, rows, area)
        let fits = [
            (0, false, 5, 900),
            (1, false, 6, 900),
            (2, true, 5, 900),
            (3, false, 5, 700),
        ];
        assert_eq!(
            takeover_reason(&fits, 1, 0, false, false),
            "its splits column reads more rows"
        );
        assert_eq!(
            takeover_reason(&fits, 2, 1, false, false),
            "its pane names the board"
        );
        assert_eq!(
            takeover_reason(&fits, 3, 0, false, false),
            "its pane is the tighter fit"
        );
        assert_eq!(
            takeover_reason(&fits, 3, 0, true, false),
            "the pane names another game: the tightest fit"
        );
        assert_eq!(
            takeover_reason(&fits, 0, 1, false, true),
            "the layout found first was let go for naming nothing"
        );
    }

    /// A category line read where the title should be names no game, so it
    /// is not counted toward dropping a closing run; another game's name is.
    #[test]
    fn a_category_line_for_a_title_is_not_another_game() {
        let mut cfg = Config::for_test_with_min_final(1);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.category = "Any%".into();
        // 2026-12-15, between two good reads of his own header.
        for t in ["Any% Boy", "Any% By", "Any% ay"] {
            assert!(!header_names_another(t, &cfg), "{t}");
        }
        assert!(!header_names_another("inja Gaiden", &cfg));
        assert!(header_names_another("Dragon Warrior II", &cfg));
        assert!(header_names_another("Kid Klown", &cfg));
    }

    /// The header is read again off its own strip only when the pane pass's
    /// reading of it is in doubt, and the strip starts one line above the
    /// counter: under whatever a scene draws on the pane's top edge.
    #[test]
    fn the_header_strip_starts_a_line_above_the_counter_and_only_when_in_doubt() {
        let word = |text: &str, y: u32| ocr::Word {
            x: 500,
            y: y * 2,
            w: 80,
            h: 32,
            conf: 12.0,
            text: text.into(),
        };
        // His pane inside the marathon scene, 2026-12-15: pane rectangle
        // from y=411, sprites to y=440, title at 449, counter rectangle
        // at 462 (31 high), first row at 500.
        let pane = (213, 411, 414, 546);
        let counter = Some((486, 462, 131, 31));
        let title = word("Gaiden", 449);
        let sprite = word("Rg", 418);
        // Both lines read and nothing above them: no second pass.
        assert_eq!(
            header_strip(counter, pane, 500, std::slice::from_ref(&title), 2, true),
            None
        );
        // A word where the sprites are: the strip, clear of them.
        let strip = header_strip(counter, pane, 500, &[sprite, title.clone()], 2, true);
        assert_eq!(strip, Some((91, 444, 520, 56)));
        // So is a word beside the counter, past the pane's edge.
        let beside = ocr::Word {
            x: 615 * 2,
            ..word("ae", 452)
        };
        assert_eq!(
            header_strip(counter, pane, 500, &[beside, title.clone()], 2, true),
            strip
        );
        // A header short of a line is re-read too, stray word or none.
        assert_eq!(header_strip(counter, pane, 500, &[title], 2, false), strip);
        // No counter placed, nothing to go by; and no room, nothing to read.
        assert_eq!(header_strip(None, pane, 500, &[], 2, false), None);
        assert_eq!(header_strip(counter, pane, 460, &[], 2, false), None);
    }

    fn regs() -> Regions {
        Regions {
            union: (0, 0, 500, 300),
            timer: (40, 40, 100, 50),
            splits: Some((200, 20, 60, 200)),
            counter: None,
            sob: Some((10, 250, 80, 30)),
        }
    }

    #[test]
    fn drift_offsets_nearest_first_without_origin() {
        let offs = drift_offsets(&LayoutSearchCfg {
            drift_px: 24,
            step_px: 12,
            dark_frames_search: 30,
            ..Default::default()
        });
        assert_eq!(offs.len(), 24);
        assert!(!offs.contains(&(0, 0)));
        // First ring (Chebyshev distance 12) precedes the second (24); axis
        // neighbours come before diagonals within a ring.
        assert_eq!(offs[0].0.abs().max(offs[0].1.abs()), 12);
        assert!(offs[..8].iter().all(|&(x, y)| x.abs().max(y.abs()) == 12));
        assert!(offs[8..].iter().all(|&(x, y)| x.abs().max(y.abs()) == 24));
        assert!(offs[..4].iter().all(|&(x, y)| x == 0 || y == 0));
        assert!(drift_offsets(&LayoutSearchCfg {
            drift_px: 0,
            step_px: 12,
            dark_frames_search: 30,
            ..Default::default()
        })
        .is_empty());
    }

    #[test]
    fn shifted_moves_every_rect_or_nothing() {
        let r = regs();
        let s = shifted(&r, (12, -12)).unwrap();
        assert_eq!(s.timer, (52, 28, 100, 50));
        assert_eq!(s.splits, Some((212, 8, 60, 200)));
        assert_eq!(s.sob, Some((22, 238, 80, 30)));
        assert_eq!(s.counter, None);
        // The SoB row sits 20px above the bottom edge: +24 down leaves the union.
        assert!(shifted(&r, (0, 24)).is_none());
        // The SoB row starts at x=10: -12 left leaves the union.
        assert!(shifted(&r, (-12, 0)).is_none());
    }

    fn word(x: u32, y: u32, w: u32, h: u32, text: &str) -> ocr::Word {
        ocr::Word {
            x,
            y,
            w,
            h,
            conf: 90.0,
            text: text.into(),
        }
    }

    #[test]
    fn pane_readings_from_a_real_layout() {
        // The bottom of this streamer's pane, as tesseract reports it at 2x:
        //   Previous Segment          -0.0
        //   Sum of Best Segments   11:31.7
        //   Today: 11:48.8  2026: 11:35.1  PB: 11:33.9
        //   World Record: 11:32.183 by TheRetroRunner
        // and above the splits: "Ninja Gaiden (NES)" / "Any%" + the counter.
        let timer = (60, 400, 300, 90);
        let letters: Vec<ocr::Word> = [
            (156, 49, 120, 22, "Ninja"),
            (282, 49, 130, 22, "Gaiden"),
            (458, 54, 100, 22, "(NES)"),
            (307, 113, 80, 20, "Any%"),
            (746, 112, 90, 20, "96454"),
            (60, 936, 140, 20, "Previous"),
            (210, 936, 140, 20, "Segment"),
            (60, 1018, 70, 20, "Sum"),
            (140, 1018, 30, 20, "of"),
            (180, 1018, 70, 20, "Best"),
            (260, 1018, 150, 20, "Segments"),
            (681, 1017, 130, 20, "11:31.7"),
            (0, 1101, 90, 20, "Today:"),
            (100, 1101, 130, 20, "11:48.8"),
            (256, 1101, 90, 20, "2026:"),
            (400, 1100, 130, 20, "11:35.1"),
            (605, 1100, 50, 20, "PB:"),
            (702, 1101, 130, 20, "11:33.9"),
            (0, 1180, 90, 20, "World"),
            (100, 1180, 110, 20, "Record:"),
            (230, 1180, 160, 20, "11:32.183"),
            (410, 1180, 40, 20, "by"),
        ]
        .iter()
        .map(|&(x, y, w, h, t)| ocr::Word {
            x,
            y,
            w,
            h,
            conf: 90.0,
            text: t.into(),
        })
        .collect();
        let r = pane_readings(&[], &letters, 2, timer, 300);
        assert_eq!(r.game.as_deref(), Some("Ninja Gaiden (NES)"));
        assert_eq!(r.category.as_deref(), Some("Any%"));
        let val = |k: RefKind| {
            r.refs
                .iter()
                .find(|(kk, _, _)| *kk == k)
                .map(|(_, v, _)| *v)
        };
        // Each time takes the labels between it and the previous time on its
        // line, so the three-column row does not smear its labels.
        assert_eq!(val(RefKind::SumOfBest), Some(691_700));
        assert_eq!(val(RefKind::SeasonBest), Some(695_100));
        assert_eq!(val(RefKind::LifetimePb), Some(693_900));
        assert_eq!(val(RefKind::WorldRecord), Some(692_183));
        // "Today:" is not a reference — it changes every run.
        assert_eq!(r.refs.len(), 4);
    }

    #[test]
    fn title_is_the_line_with_the_most_letters_not_the_topmost() {
        // A themed layout has artwork above the pane that OCR renders as
        // stray syllables; they must not become the game name.
        let timer = (60, 400, 300, 90);
        let letters: Vec<ocr::Word> = [
            (200, 10, 40, 18, "eos"),
            (150, 49, 120, 22, "Ninja"),
            (282, 49, 130, 22, "Gaiden"),
            (458, 54, 100, 22, "(NES)"),
            (307, 113, 80, 20, "Any%"),
        ]
        .iter()
        .map(|&(x, y, w, h, t)| ocr::Word {
            x,
            y,
            w,
            h,
            conf: 90.0,
            text: t.into(),
        })
        .collect();
        let r = pane_readings(&[], &letters, 2, timer, 300);
        assert_eq!(r.game.as_deref(), Some("Ninja Gaiden (NES)"));
        assert_eq!(r.category.as_deref(), Some("Any%"));
    }

    /// One header reading against a board that says nothing else, so the
    /// header is the only signal in play. Returns whether recording is
    /// still allowed afterwards.
    fn feed_header(
        title: Option<&str>,
        cfg: &Config,
        fp: &identity::Fingerprint,
        game: &mut Option<String>,
        id: &mut identity::Identity,
        health: &mut db::SessionHealth,
    ) -> bool {
        let readings = PaneReadings {
            game: title.map(str::to_string),
            category: None,
            refs: Vec::new(),
        };
        apply_identity(
            &readings,
            &Board::default(),
            cfg,
            fp,
            &mut identity::TitleVote::default(),
            &mut 0,
            game,
            id,
            &mut None,
            &mut None,
            &mut Default::default(),
            health,
            0,
            None,
        );
        id.ok()
    }

    /// The same, reporting where a run would be FILED after the reading
    /// rather than whether one may be recorded at all. `None` means the
    /// tracked game (or nothing, if the gate has also suspended).
    fn feed_header_target(
        title: Option<&str>,
        cfg: &Config,
        fp: &identity::Fingerprint,
        id: &mut identity::Identity,
        foreign: &mut Option<ForeignRun>,
    ) -> Option<String> {
        feed_pane_target(
            title,
            None,
            0,
            cfg,
            fp,
            id,
            foreign,
            &mut identity::TitleVote::default(),
        )
    }

    /// The same with the header's second line, the pane's row count and a
    /// title vote carried across passes: what `follow_title = "any"` files
    /// a run under.
    #[allow(clippy::too_many_arguments)]
    fn feed_pane_target(
        title: Option<&str>,
        subtitle: Option<&str>,
        rows: usize,
        cfg: &Config,
        fp: &identity::Fingerprint,
        id: &mut identity::Identity,
        foreign: &mut Option<ForeignRun>,
        vote: &mut identity::TitleVote,
    ) -> Option<String> {
        let readings = PaneReadings {
            game: title.map(str::to_string),
            category: subtitle.map(str::to_string),
            refs: Vec::new(),
        };
        let board = Board {
            title: title.map(str::to_string),
            subtitle: subtitle.map(str::to_string),
            counter: None,
            rows: (0..rows)
                .map(|i| board::BoardRow {
                    name: Some(format!("Split {i}")),
                    cells: vec!["1:00".into()],
                    y: 0,
                })
                .collect(),
        };
        apply_identity(
            &readings,
            &board,
            cfg,
            fp,
            vote,
            &mut 0,
            &mut None,
            id,
            foreign,
            &mut None,
            &mut Default::default(),
            &mut db::SessionHealth::default(),
            0,
            None,
        );
        foreign.as_ref().map(|f| f.game.clone())
    }

    /// `follow_title = "any"` files a run under a game no roster lists, once
    /// its header has read as that game on three passes: the week after
    /// the Big 20 was Dragon Warrior II and Crystalis, on no list, and none
    /// of it was recorded. The spelling is the one read most, with the
    /// sequel the readings agree on printed as a numeral; the category is
    /// the line under the header.
    /// After the race, a run of one of its games on a practice pane is
    /// filed under the line read under the header, in the goal's spelling
    /// when that line is the race's goal; under `other_category` when no
    /// line has read; and before the race's date, under the race as before.
    #[test]
    fn after_the_race_a_practice_run_is_filed_under_the_panes_own_line() {
        let mut cfg = Config::for_test_with_min_final(1);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.category = "Any%".into();
        cfg.game.follow_title = crate::config::FollowTitle::Any;
        cfg.game.other_category = "Other".into();
        let fp = identity::Fingerprint::of(&cfg, None);
        let day = |m: u32, d: u32, h: u32| {
            chrono::NaiveDate::from_ymd_opt(2026, m, d)
                .unwrap()
                .and_hms_opt(h, 0, 0)
                .unwrap()
                .and_utc()
                .timestamp_millis()
        };
        // One pass of a Mega Man 6 pane through the gate given.
        let pass = |vote: &mut identity::TitleVote,
                    id: &mut identity::Identity,
                    foreign: &mut Option<ForeignRun>,
                    sub: Option<&str>,
                    at_ms: i64| {
            let readings = PaneReadings {
                game: Some("Mega Man 6".into()),
                category: sub.map(str::to_string),
                refs: Vec::new(),
            };
            let board = Board {
                title: Some("Mega Man 6".into()),
                subtitle: sub.map(str::to_string),
                counter: None,
                rows: (0..8)
                    .map(|i| board::BoardRow {
                        name: Some(format!("Stage {i}")),
                        cells: vec!["1:00".into()],
                        y: 0,
                    })
                    .collect(),
            };
            apply_identity(
                &readings,
                &board,
                &cfg,
                &fp,
                vote,
                &mut 0,
                &mut None,
                id,
                foreign,
                &mut None,
                &mut Default::default(),
                &mut db::SessionHealth::default(),
                at_ms,
                None,
            );
            foreign.as_ref().map(|f| f.category.clone())
        };
        // The gate convicts on two passes running: a case is two passes on
        // one fresh gate.
        let case = |sub: Option<&str>, at_ms: i64| {
            let mut vote = identity::TitleVote::default();
            let mut id = identity::Identity::new(&cfg);
            let mut foreign = None;
            pass(&mut vote, &mut id, &mut foreign, sub, at_ms);
            pass(&mut vote, &mut id, &mut foreign, sub, at_ms + 10_000)
        };
        let big20 = Some("Big 20 #23".to_string());
        assert_eq!(case(Some("Any%"), day(10, 1, 20)), big20);
        assert_eq!(case(Some("Any%"), day(10, 21, 17)), Some("Any%".into()));
        assert_eq!(
            case(Some("Beat X4 Password Start"), day(10, 21, 17)),
            Some("Beat X4 Password Start".into())
        );
        // A fragment of the goal is the goal: Pac-Mania's pane reads "Loop".
        assert!(identity::same_category(
            "Loop",
            "From Sandbox to End Loop 1"
        ));
        assert!(identity::same_category("Any% All O3ses", "Any% All Bosses"));
        assert!(!identity::same_category("Any%", "Watch us dance / Round 5"));
        assert!(!identity::same_category("JP Any%", "Beat Stage 3"));
        assert_eq!(case(None, day(10, 21, 17)), Some("Other".into()));
        // A line read on an earlier pass holds through passes that read none.
        let mut vote = identity::TitleVote::default();
        let mut id = identity::Identity::new(&cfg);
        let mut foreign = None;
        let t = day(10, 21, 17);
        pass(&mut vote, &mut id, &mut foreign, Some("Any%"), t);
        pass(&mut vote, &mut id, &mut foreign, Some("Any%"), t + 10_000);
        assert_eq!(
            foreign.as_ref().map(|f| f.category.clone()),
            Some("Any%".into())
        );
        assert_eq!(
            pass(&mut vote, &mut id, &mut foreign, None, t + 70_000),
            Some("Any%".into())
        );
    }

    /// A game a roster names without a category (an Arcathlon's game: the
    /// event has none to give) is filed, under `any`, under the line read
    /// under its header, and under `other_category` only when no line has
    /// read. Kid Icarus went onto a roster with Arcathlon #10, after 43 runs
    /// the vote had filed under the "Any%" his pane prints; the roster's
    /// name must not move the next one to "Other". Under `track` it is
    /// `other_category`, as it always was.
    #[test]
    fn a_roster_game_without_a_category_is_filed_under_the_panes_line() {
        let mut cfg = Config::for_test_with_min_final(1);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.category = "Any%".into();
        cfg.game.other_category = "Other".into();
        let case = |cfg: &Config, title: &str, sub: Option<&str>| {
            let fp = identity::Fingerprint::of(cfg, None);
            let mut vote = identity::TitleVote::default();
            let mut id = identity::Identity::new(cfg);
            let mut foreign = None;
            for _ in 0..2 {
                feed_pane_target(
                    Some(title),
                    sub,
                    6,
                    cfg,
                    &fp,
                    &mut id,
                    &mut foreign,
                    &mut vote,
                );
            }
            foreign.map(|f| (f.game, f.category))
        };
        let filed = |g: &str, c: &str| Some((g.to_string(), c.to_string()));
        cfg.game.follow_title = crate::config::FollowTitle::Any;
        assert_eq!(
            case(&cfg, "Kid Icarus", Some("Any%")),
            filed("Kid Icarus", "Any%")
        );
        // The clipped header is the same game, by the roster.
        assert_eq!(
            case(&cfg, "ster\u{2019}s Quest", Some("NTSC Glitchless")),
            filed("Fester's Quest", "NTSC Glitchless")
        );
        assert_eq!(case(&cfg, "Kid Icarus", None), filed("Kid Icarus", "Other"));
        // A race game keeps the race's rule (the race's category before its
        // date; `feed_pane_target` reads at time zero).
        assert_eq!(
            case(&cfg, "Mega Man 6", Some("Any%")),
            filed("Mega Man 6", "Big 20 #23")
        );
        cfg.game.follow_title = crate::config::FollowTitle::Track;
        assert_eq!(
            case(&cfg, "Kid Icarus", Some("Any%")),
            filed("Kid Icarus", "Other")
        );
    }

    /// A runs-mode `[[games]]` entry pins what a title the pane never reads
    /// whole is filed as: tesseract read Crystalis's header as "rystalis" and
    /// "Cc stalis" at 480p, and `name = "Crystalis", match = ["stalis"]` files
    /// both under Crystalis, with the category read under the header. The
    /// entry names a game, not the tracked one, so the pass convicts.
    #[test]
    fn any_files_a_title_a_runs_alias_names_under_the_alias() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.category = "Any%".into();
        cfg.game.follow_title = crate::config::FollowTitle::Any;
        cfg.game.other_category = "Other".into();
        cfg.games.push(crate::config::GameAlias {
            name: "Crystalis".into(),
            category: None,
            r#match: vec!["stalis".into()],
            mode: crate::config::GameMode::Runs,
            roster: None,
            rosters: Default::default(),
        });
        let fp = identity::Fingerprint::of(&cfg, None);
        let mut id = identity::Identity::new(&cfg);
        let mut foreign = None;
        let mut vote = identity::TitleVote::default();
        let mut feed = |t: &str| {
            feed_pane_target(
                Some(t),
                Some("Any% No Wild Warp"),
                8,
                &cfg,
                &fp,
                &mut id,
                &mut foreign,
                &mut vote,
            );
            foreign
                .as_ref()
                .map(|f| (f.game.clone(), f.category.clone()))
        };
        let cry = Some(("Crystalis".to_string(), "Any% No Wild Warp".to_string()));
        assert_eq!(feed("rystalis"), None);
        assert_eq!(feed("Cc stalis"), cry);
        assert_eq!(feed("rystalis"), cry);
    }

    #[test]
    fn any_files_a_run_under_a_title_read_the_same_way_three_times() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.category = "Any%".into();
        cfg.game.follow_title = crate::config::FollowTitle::Any;
        cfg.game.other_category = "Other".into();
        let fp = identity::Fingerprint::of(&cfg, None);
        let mut id = identity::Identity::new(&cfg);
        let mut foreign = None;
        let mut vote = identity::TitleVote::default();
        let mut feed = |t: &str, sub: Option<&str>| {
            feed_pane_target(Some(t), sub, 8, &cfg, &fp, &mut id, &mut foreign, &mut vote);
            foreign
                .as_ref()
                .map(|f| (f.game.clone(), f.category.clone()))
        };
        let dw2 = Some(("Dragon Warrior II".to_string(), "Any%".to_string()));
        // Two readings name nothing yet; the gate has only the header.
        assert_eq!(feed("Dragon Warrior Il", Some("Any%")), None);
        assert_eq!(feed("Dragon Warnor II", Some("Any%")), None);
        // The third names it: header plus name convict this pass, and the
        // gate wants two convicting passes in a row before it suspends.
        assert_eq!(feed("Dragon Warrior II", Some("Any%")), None);
        // The fourth, misread differently, is the same game and files under
        // it, spelled as read most ("Dragon Warrior" two of four, the
        // numeral II) with the line under the header as its category.
        assert_eq!(feed("ragon Warrtor Il", Some("Any%")), dw2);
        // Crystalis, with its own category line.
        let mut vote2 = identity::TitleVote::default();
        let mut id2 = identity::Identity::new(&cfg);
        let mut foreign2 = None;
        for _ in 0..2 {
            feed_pane_target(
                Some("Crystalis"),
                Some("Any% No Wild Warp"),
                8,
                &cfg,
                &fp,
                &mut id2,
                &mut foreign2,
                &mut vote2,
            );
        }
        assert_eq!(
            feed_pane_target(
                Some("Crystalis"),
                Some("Any% No Wild Warp"),
                8,
                &cfg,
                &fp,
                &mut id2,
                &mut foreign2,
                &mut vote2
            )
            .as_deref(),
            Some("Crystalis")
        );
        assert_eq!(
            foreign2.as_ref().map(|f| f.category.as_str()),
            Some("Any% No Wild Warp")
        );
    }

    /// What `any` must never name: a damaged reading of the tracked game,
    /// a fragment of it, a category read as a title over a one-row pane
    /// (Mini Putt's "Traditional"), the race board, a game a roster names
    /// (that goes the roster path, under the roster's spelling and
    /// category). None of these becomes a game however often it reads.
    #[test]
    fn any_never_names_the_tracked_game_a_category_or_a_board() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.category = "Any%".into();
        cfg.game.follow_title = crate::config::FollowTitle::Any;
        cfg.games.push(
            toml::from_str(
                "name = \"Big 20 #23 run\"\nmatch = [\"practice run\", \"race\"]\nmode = \"board\"\n",
            )
                .expect("an alias"),
        );
        let fp = identity::Fingerprint::of(&cfg, None);
        for (title, sub, rows) in [
            ("Nlnja Galden (NE5)", Some("Any%"), 6),
            ("Ninja Gasden (NES)", None, 6),
            ("Nin Gaid", None, 6),
            ("Traditional", None, 1),
            ("Any% No Wild Warp", None, 8),
            ("Practice Run", Some("Game Total"), 9),
            ("Warp", Some("Any%"), 8),
        ] {
            let mut id = identity::Identity::new(&cfg);
            let mut foreign = None;
            let mut vote = identity::TitleVote::default();
            for _ in 0..5 {
                feed_pane_target(
                    Some(title),
                    sub,
                    rows,
                    &cfg,
                    &fp,
                    &mut id,
                    &mut foreign,
                    &mut vote,
                );
            }
            assert_eq!(
                foreign.as_ref().map(|f| f.game.clone()),
                None,
                "{title:?} became a game"
            );
        }
        // A rostered game is named by the roster, from the first convicting
        // passes and under its category, not by the vote.
        let mut id = identity::Identity::new(&cfg);
        let mut foreign = None;
        let mut vote = identity::TitleVote::default();
        feed_pane_target(
            Some("Double Dragon II: The Revenge"),
            Some("Beat Game Normal"),
            8,
            &cfg,
            &fp,
            &mut id,
            &mut foreign,
            &mut vote,
        );
        let got = feed_pane_target(
            Some("Double Dragon II: The Revenge"),
            Some("Beat Game Normal"),
            8,
            &cfg,
            &fp,
            &mut id,
            &mut foreign,
            &mut vote,
        );
        assert_eq!(got.as_deref(), Some("Double Dragon II: The Revenge"));
        assert_eq!(
            foreign.as_ref().map(|f| f.category.as_str()),
            Some("Big 20 #23")
        );
    }

    /// A run named Double Dragon II by the roster's reading of "Dragon Il"
    /// takes Dragon Warrior II when the vote names it later; a run named by
    /// the vote keeps its game against a later roster name, or another of
    /// the vote's, and follows a better spelling of its own.
    #[test]
    fn a_run_named_by_a_roster_fragment_follows_the_vote() {
        let f = |game: &str, category: &str| ForeignRun {
            game: game.into(),
            category: category.into(),
            min_final_ms: 1,
        };
        let ddii = f("Double Dragon II: The Revenge", "Big 20 #23");
        let dw2 = f("Dragon Warrior II", "Any%");
        assert!(run_follows_naming(&ddii, &dw2));
        assert!(!run_follows_naming(&dw2, &ddii));
        assert!(!run_follows_naming(&ddii, &f("Dragon Warrior III", "Any%")));
        assert!(!run_follows_naming(&dw2, &f("Crystalis", "Any%")));
        assert!(run_follows_naming(
            &f("rystalis", "io Wild Warp"),
            &f("Crystalis", "Any% No Wild Warp")
        ));
        assert!(!run_follows_naming(&dw2, &dw2));
        // A spelling nobody knows takes the known game it is a damaged
        // read of, named later; never another, and never back.
        let celeste = f("Celeste Mario's Zap n Dash", "Glitchless Deluxe");
        let minted = f("sta Mano s Za Nu Dashl", "Ghitchhess Ce xQ fl");
        assert!(run_follows_naming(&minted, &celeste));
        assert!(run_follows_naming(
            &f("asta Mano s Za if Dashl", "Celuxe"),
            &celeste
        ));
        assert!(!run_follows_naming(&celeste, &minted));
        assert!(!run_follows_naming(&minted, &f("Kid Icarus", "Any%")));
        assert!(!run_follows_naming(&f("Bubble Bobble", "Any%"), &celeste));
        assert!(!run_follows_naming(&f("Uninvited", "Any%"), &celeste));
    }

    /// One damaged read of a Dragon Warrior II header, "Dragon Il", names
    /// Double Dragon II through the roster's forgiveness of clipped headers,
    /// and under `track` a run closing then was filed under the race. With
    /// the vote settled on Dragon Warrior II, the vote's name stands over a
    /// roster match for a game of another fold.
    #[test]
    fn a_settled_vote_outranks_a_roster_match_for_another_game() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.category = "Any%".into();
        cfg.game.follow_title = crate::config::FollowTitle::Any;
        let fp = identity::Fingerprint::of(&cfg, None);
        let mut id = identity::Identity::new(&cfg);
        let mut foreign = None;
        let mut vote = identity::TitleVote::default();
        for t in [
            "Dragon Warrior II",
            "Dragon Warrior Il",
            "Dragon Warrior II",
            "Dragon Warnor II",
        ] {
            feed_pane_target(
                Some(t),
                Some("Any%"),
                8,
                &cfg,
                &fp,
                &mut id,
                &mut foreign,
                &mut vote,
            );
        }
        assert_eq!(
            foreign.as_ref().map(|f| f.game.as_str()),
            Some("Dragon Warrior II")
        );
        let got = feed_pane_target(
            Some("Dragon Il"),
            Some("Any%"),
            8,
            &cfg,
            &fp,
            &mut id,
            &mut foreign,
            &mut vote,
        );
        assert_eq!(
            got.as_deref(),
            Some("Dragon Warrior II"),
            "a clipped read named the race's game"
        );
    }

    /// The timer keeps feeding a run filed under a named game through a pass
    /// that cannot name the board, and nothing else opens on that account.
    #[test]
    fn a_named_run_is_timed_through_a_pass_that_names_nothing() {
        // The tracked game's own pane, and a standing target, each feed.
        assert!(timer_feeds(true, false, false, false, false));
        assert!(timer_feeds(false, true, false, false, false));
        // The target dropped by an unreadable pass: the open run goes on.
        assert!(timer_feeds(false, false, true, false, false));
        // No run open and nothing named: nothing may start.
        assert!(!timer_feeds(false, false, false, false, false));
        // A marathon board or a board-held lock owns the timer regardless.
        assert!(!timer_feeds(true, true, true, true, false));
        assert!(!timer_feeds(true, true, true, false, true));
    }

    /// `follow_title = "track"` files a run under the game the BOARD names,
    /// and only then. The three cases that decide whether this is safe:
    ///
    ///   a named other game  -> that game, so the run is recorded correctly
    ///   an unnamed disagreement -> nothing, exactly as "log" behaves, so a
    ///                              header we cannot place records no run
    ///   the tracked game    -> nothing, so normal capture is untouched
    ///
    /// The middle one is the whole safety argument: `track` widens capture
    /// only to boards the rosters can identify, never to "something is
    /// wrong here". A misread of the tracked game's own header names no
    /// game, so it cannot produce a foreign run.
    #[test]
    fn track_files_a_run_only_under_a_board_it_can_name() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.follow_title = crate::config::FollowTitle::Track;
        cfg.game.other_category = "Other".into();
        let fp = identity::Fingerprint::of(&cfg, None);
        let mut id = identity::Identity::new(&cfg);
        let mut foreign = None;
        let feed = |t: Option<&str>, id: &mut identity::Identity, f: &mut Option<ForeignRun>| {
            feed_header_target(t, &cfg, &fp, id, f)
        };

        // A game on a shipped roster: the header names it and recognising
        // it is the second signal, so two passes convict and the target is
        // that game.
        assert_eq!(feed(Some("Die Hard"), &mut id, &mut foreign), None);
        assert_eq!(
            feed(Some("Die Hard"), &mut id, &mut foreign).as_deref(),
            Some("Die Hard"),
            "a convicted board that names a known game is where the run goes"
        );

        // A game on no roster. The gate never convicts on a lone header, so
        // nothing is recorded — and even if it did, there is no name to file
        // a run under.
        let mut id = identity::Identity::new(&cfg);
        let mut foreign = None;
        for _ in 0..4 {
            assert_eq!(
                feed(Some("Some Game Nobody Listed"), &mut id, &mut foreign),
                None,
                "an unnamed board records nothing under track, as under log"
            );
        }

        // The tracked game's own header, misread. It names no other game,
        // so the target stays clear and its runs stay its own.
        let mut id = identity::Identity::new(&cfg);
        let mut foreign = None;
        for _ in 0..4 {
            assert_eq!(
                feed(Some("Nlnja Galden (NE5)"), &mut id, &mut foreign),
                None
            );
        }
    }

    /// A run is filed under the category the ROSTER that named the game
    /// gives, not one value for every board the deployment ever sees.
    ///
    /// The twenty games of the race he is preparing for go under "Big 20
    /// #23" — that is what those runs have in common, and the pane says
    /// which GAME it is timing and never which category of it. A game named
    /// by an Arcathlon roster instead has no category of its own and falls
    /// back to `game.other_category`, so an Arcathlon game he grinds alone
    /// does not land in the race's pile.
    #[test]
    fn a_run_is_filed_under_the_category_of_the_event_that_names_it() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.follow_title = crate::config::FollowTitle::Track;
        cfg.game.other_category = "Other".into();
        let fp = identity::Fingerprint::of(&cfg, None);
        let target = |title: &str| {
            let mut id = identity::Identity::new(&cfg);
            let mut f = None;
            for _ in 0..2 {
                feed_header_target(Some(title), &cfg, &fp, &mut id, &mut f);
            }
            f.map(|f| (f.game, f.category))
        };
        assert_eq!(
            target("Die Hard"),
            Some(("Die Hard".into(), "Big 20 #23".into())),
            "a race game carries the race"
        );
        assert_eq!(
            target("Kiown in Night Mayor World"),
            Some(("Kid Klown in Night Mayor World".into(), "Big 20 #23".into())),
            "and so does one whose header the pane mangled"
        );
        // Astyanax is an Arcathlon game and is on no race list. Its event
        // names no category, so the config's fallback applies.
        assert_eq!(
            target("Astyanax"),
            Some(("Astyanax".into(), "Other".into())),
            "an Arcathlon game is not practice for the race"
        );
    }

    /// And it clears. A target left standing from the last board would file
    /// the tracked game's next run under it — the same wrong-game defect in
    /// the other direction — so the reading that restores the verdict must
    /// also drop the target.
    #[test]
    fn track_drops_its_target_when_the_tracked_game_returns() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.follow_title = crate::config::FollowTitle::Track;
        let fp = identity::Fingerprint::of(&cfg, None);
        let mut id = identity::Identity::new(&cfg);
        let mut foreign = None;
        for _ in 0..2 {
            feed_header_target(Some("Die Hard"), &cfg, &fp, &mut id, &mut foreign);
        }
        assert!(foreign.is_some(), "convicted on Die Hard");
        assert_eq!(
            feed_header_target(Some("Ninja Gaiden (NES)"), &cfg, &fp, &mut id, &mut foreign),
            None,
            "his own board is back; the next run is Ninja Gaiden's"
        );
        assert!(id.ok());
    }

    /// Under "log" — what the deployment runs — the target is never set at
    /// all, so a board that convicts still records nothing. Enabling the
    /// recording is a config change, not a build.
    #[test]
    fn log_mode_never_files_a_foreign_run() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.follow_title = crate::config::FollowTitle::Log;
        let fp = identity::Fingerprint::of(&cfg, None);
        let mut id = identity::Identity::new(&cfg);
        let mut foreign = None;
        for _ in 0..4 {
            assert_eq!(
                feed_header_target(Some("Die Hard"), &cfg, &fp, &mut id, &mut foreign),
                None
            );
        }
        assert!(!id.ok(), "still suspended, just not retargeted");
    }

    /// A run closes in one of two places and BOTH have to retarget, which is
    /// the part a replay cannot prove on its own: on `replays/diehard` every
    /// Die Hard win arrives as `Event::Reset { TooShort }`, because a two
    /// minute finish is under Ninja Gaiden's eleven-minute floor, so the
    /// `Event::Finished` arm is never reached there. A Big 20 game long
    /// enough to clear that floor would reach it, and there is no such
    /// window in the corpus. So it is exercised here instead, against a
    /// real database, together with everything the retarget must NOT carry
    /// across from the tracked game.
    /// The first foreign run recorded live said "Run finished in 22:54.3 —
    /// NEW season best for Kid Klown in Night Mayor World [Other]!". Both
    /// halves were wrong: "season best" is the TRACKED game's word for its
    /// record (he resets his Ninja Gaiden splits every season and nothing
    /// of the sort is true of a Big 20 game), and it was the first time
    /// ever recorded for that game, not a new anything. It never reached
    /// chat — that is suppressed for a foreign run — but the log is what
    /// this gets debugged from and it must not claim things either.
    #[tokio::test]
    async fn a_foreign_finish_does_not_claim_the_tracked_games_record() {
        let dir = tempfile::tempdir().unwrap();
        let pool = db::open(dir.path().join("t.db").to_str().unwrap())
            .await
            .unwrap();
        let shared = Arc::new(Shared {
            game: RwLock::new(("Ninja Gaiden (NES)".into(), "Any%".into())),
            status: RwLock::new(Status::default()),
            acts: Vec::new(),
            current_splits: RwLock::new(Vec::new()),
            record_label: "season best".into(),
            baseline_best_ms: RwLock::new(Some(695_100)),
            season: None,
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let foreign = ForeignRun {
            game: "Kid Klown in Night Mayor World".into(),
            category: "Other".into(),
            min_final_ms: 30_000,
        };
        let close = |ms: i64| {
            let mut current = Some(CurrentRun {
                game: "Ninja Gaiden (NES)".into(),
                category: "Any%".into(),
                attempt_number: 1,
                started_unix_ms: 0,
                session_id: None,
                foreign: None,
                orphaned: false,
                ls_attempt: None,
                ls_attempt_for: None,
                splits: Vec::new(),
            });
            let (pool, shared, tx, foreign) = (&pool, &shared, &tx, &foreign);
            async move {
                handle_event(
                    pool,
                    shared,
                    tx,
                    true,
                    &mut current,
                    Some(foreign),
                    Event::Finished { final_ms: ms },
                    ms,
                )
                .await
                .unwrap();
            }
        };
        close(1_374_380).await;
        close(1_300_000).await;
        assert!(
            rx.try_recv().is_err(),
            "nothing about another game reaches his channel"
        );
        // Nothing may carry the tracked game's record word, and the first
        // one may not be called a record at all.
        let msgs = db::recent_runs(&pool, "Kid Klown in Night Mayor World", "Other", 10)
            .await
            .unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(
            msgs[0].final_time_ms,
            Some(1_300_000),
            "the faster is newer"
        );
        // The wording itself is built in `handle_event`; assert on what the
        // wording is DERIVED from, which is what actually went wrong: the
        // tracked game's baseline must not be the mark a foreign run beats.
        // 22:54 is faster than Ninja Gaiden's 11:35 baseline in neither
        // direction that matters — it is slower — and under the old code
        // the min() of the two still made it the number to print.
        assert_eq!(
            *shared.baseline_best_ms.read().await,
            Some(695_100),
            "the tracked game's baseline is untouched"
        );
    }

    /// The `TempDir` comes back with the pool and MUST be held by the
    /// caller: dropping it deletes the directory the database lives in, and
    /// a later query on that pool then fails with "unable to open database
    /// file". Locally it passed anyway — an already-open inode survives its
    /// directory — and CI failed on the first run. `db::tests::test_pool`
    /// returns the guard for the same reason.
    /// A timer cannot show more time than the run it belongs to has
    /// existed for. The start is back-dated by the timer value at the
    /// moment the run started, so for a healthy run the two are the same
    /// number; a dropout makes the lifetime LONGER, never shorter.
    ///
    /// The numbers are the ones this was measured on. Across all 3541 runs
    /// in the reference database the largest honest overshoot is 2.3 s
    /// (Ninja Gaiden, 3137 of them); the three rows that prompted this
    /// overshoot by 596-599 s, after a burst of desync restarts left the
    /// tracker's baseline ten minutes ahead of the pixels.
    #[test]
    fn a_timer_cannot_show_more_time_than_the_run_has_existed_for() {
        // Healthy: the finish equals the lifetime, which is the normal case
        // and the reason the test is cheap.
        assert_eq!(impossible_time(695_100, 1_000_000, 1_695_100), None);
        // The worst honest overshoot ever recorded, and an order of
        // magnitude of room above it.
        assert_eq!(impossible_time(697_400, 1_000_000, 1_695_100), None, "2.3s");
        assert_eq!(impossible_time(725_000, 1_000_000, 1_695_100), None, "30s");
        // A dropout lengthens the lifetime; it can never trip this.
        assert_eq!(impossible_time(695_100, 1_000_000, 2_000_000), None);
        // And the three real rows. Monster Party attempt #8: a run that
        // lasted 22:37 recorded as a 32:36 finish, which became that game's
        // best on the public page.
        assert_eq!(
            impossible_time(1_956_660, 0, 1_357_446),
            Some(599_214),
            "the fabricated finish"
        );
        assert_eq!(impossible_time(643_350, 0, 47_403), Some(595_947));
        assert_eq!(impossible_time(669_360, 0, 77_461), Some(591_899));
    }

    /// And the tracker refuses to write one. Dropping a run is recoverable
    /// by replaying the VOD; a fabricated record cannot be told from a real
    /// one afterwards, which is the whole asymmetry.
    #[tokio::test]
    async fn an_impossible_finish_is_dropped_rather_than_recorded() {
        // `foreign_close` starts its run at 1_000_000 and closes it at
        // 1_200_000, so the run has existed for 200 s. A finish ten minutes
        // beyond that is the shape of the defect.
        const LIFETIME: i64 = 200_000;
        let (_dir, _pool, rows) = foreign_close(Event::Finished {
            final_ms: LIFETIME + 600_000,
        })
        .await;
        assert!(rows.is_empty(), "nothing is written");

        // The same for a reset, whose last_timer_ms draws the death chart.
        let (_dir, _pool, rows) = foreign_close(Event::Reset {
            last_ms: LIFETIME + 600_000,
            reason: crate::state::ResetReason::Zeroed,
        })
        .await;
        assert!(rows.is_empty());

        // A run at exactly its own lifetime is the ordinary case and is
        // recorded, so the guard cannot quietly eat good data.
        let (_dir, _pool, rows) = foreign_close(Event::Finished { final_ms: LIFETIME }).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].final_time_ms, Some(LIFETIME));
    }

    /// A run that lost its target mid-run is still filed under it; a board
    /// named LATER, while the run is still open, does not take it — the run
    /// was on the first board, and the later name is the game he switched
    /// to; and a run that never had one is the tracked game's.
    #[tokio::test]
    async fn a_run_keeps_the_target_it_had_when_the_pane_cannot_name_the_board() {
        let dir = tempfile::tempdir().unwrap();
        let pool = db::open(dir.path().join("t.db").to_str().unwrap())
            .await
            .unwrap();
        let shared = Arc::new(Shared {
            game: RwLock::new(("Ninja Gaiden (NES)".into(), "Any%".into())),
            status: RwLock::new(Status::default()),
            acts: Vec::new(),
            current_splits: RwLock::new(Vec::new()),
            record_label: "season best".into(),
            baseline_best_ms: RwLock::new(None),
            season: None,
        });
        let (tx, _rx) = mpsc::unbounded_channel();
        let target = |game: &str| ForeignRun {
            game: game.into(),
            category: "Big 20 #23".into(),
            min_final_ms: 30_000,
        };
        let run = |carried: Option<ForeignRun>| CurrentRun {
            game: "Ninja Gaiden (NES)".into(),
            category: "Any%".into(),
            attempt_number: 1,
            started_unix_ms: 1_000_000,
            session_id: None,
            ls_attempt: None,
            ls_attempt_for: None,
            splits: Vec::new(),
            foreign: carried,
            orphaned: false,
        };
        let reset = || Event::Reset {
            last_ms: 90_000,
            reason: crate::state::ResetReason::Zeroed,
        };
        // Started under a target records it on the run.
        let mut current = None;
        let die_hard = target("Die Hard");
        handle_event(
            &pool,
            &shared,
            &tx,
            false,
            &mut current,
            Some(&die_hard),
            Event::Started { timer_ms: 1_600 },
            1_001_600,
        )
        .await
        .unwrap();
        assert_eq!(
            current
                .as_ref()
                .and_then(|c| c.foreign.as_ref())
                .map(|f| f.game.as_str()),
            Some("Die Hard")
        );
        // Target cleared by an unnamed pass, run closed with none: the carried one.
        let mut current = Some(run(Some(target("Die Hard"))));
        handle_event(
            &pool,
            &shared,
            &tx,
            false,
            &mut current,
            None,
            reset(),
            1_090_000,
        )
        .await
        .unwrap();
        // The pane names a different board by the close: the run was on the
        // first one, and stays there.
        let mut current = Some(run(Some(target("Die Hard"))));
        let kid = target("Kid Klown in Night Mayor World");
        handle_event(
            &pool,
            &shared,
            &tx,
            false,
            &mut current,
            Some(&kid),
            reset(),
            1_090_000,
        )
        .await
        .unwrap();
        // Never had one: the tracked game's own.
        let mut current = Some(run(None));
        handle_event(
            &pool,
            &shared,
            &tx,
            false,
            &mut current,
            None,
            reset(),
            1_090_000,
        )
        .await
        .unwrap();
        let n = |g: &str, c: &str| {
            let pool = &pool;
            let (g, c) = (g.to_string(), c.to_string());
            async move { db::recent_runs(pool, &g, &c, 10).await.unwrap().len() }
        };
        assert_eq!(
            n("Die Hard", "Big 20 #23").await,
            2,
            "the carried board, both times"
        );
        assert_eq!(
            n("Kid Klown in Night Mayor World", "Big 20 #23").await,
            0,
            "a board named after the run began does not take it"
        );
        assert_eq!(n("Ninja Gaiden (NES)", "Any%").await, 1, "no target at all");
    }

    /// `feed_hold` names a hold exactly when `timer_feeds` withholds, over
    /// every combination of the inputs (the boards split in two for the
    /// name), and a board is named before the gate: the 2026-12-14 hold was
    /// an event board standing after the gate had resumed.
    #[test]
    fn the_named_hold_agrees_with_the_feed() {
        for bits in 0u32..64 {
            let b = |i: u32| bits & (1 << i) != 0;
            let (ok, target, named, marathon, untracked, lock) =
                (b(0), b(1), b(2), b(3), b(4), b(5));
            let fed = timer_feeds(ok, target, named, marathon || untracked, lock);
            let held = feed_hold(ok, target, named, marathon, untracked, lock);
            assert_eq!(fed, held.is_none(), "inputs {bits:06b}: held {held:?}");
        }
        assert_eq!(
            feed_hold(true, false, false, false, true, false),
            Some("an event board")
        );
        assert_eq!(
            feed_hold(false, false, false, false, true, false),
            Some("an event board"),
            "the board before the gate"
        );
        assert_eq!(
            feed_hold(false, false, false, false, false, false),
            Some("the identity gate")
        );
        assert_eq!(board_hold(false, false, false), None);
        assert_eq!(board_hold(true, true, true), Some("a marathon board"));
        assert_eq!(board_hold(false, false, true), Some("the board lock"));
    }

    /// The pane is re-read on its cadence under a lock, and under a marathon
    /// in force when the lock has gone: that pass is the only thing that
    /// can see the board that ends it.
    #[test]
    fn the_pane_is_read_without_a_lock_while_a_marathon_is_in_force() {
        assert!(pane_read_due(true, false, 60_000, 60_000));
        assert!(pane_read_due(false, true, 60_000, 60_000));
        assert!(
            !pane_read_due(false, false, 600_000, 60_000),
            "probing, no marathon"
        );
        assert!(!pane_read_due(true, true, 59_999, 60_000), "not yet");
    }

    /// Under an event board the probe runs once in two seconds, and on every
    /// frame again the moment the board goes or a run is open.
    #[test]
    fn the_probe_keeps_a_slow_watch_under_an_event_board() {
        assert!(held_probe_waits(true, false, 0));
        assert!(held_probe_waits(true, false, HELD_PROBE_EVERY_MS - 1));
        // And the board is watched meanwhile: the pane pass is due on its
        // cadence under a board in force, lock or no lock.
        assert!(pane_read_due(false, true, 60_000, 60_000));
        assert!(!held_probe_waits(true, false, HELD_PROBE_EVERY_MS), "due");
        assert!(!held_probe_waits(false, false, 0), "no board: every frame");
        assert!(!held_probe_waits(true, true, 0), "a run is open");
    }

    /// The other-game count is said when it moves toward the drop and when
    /// it clears, not on every pass of a foreign pane past the threshold, and
    /// not on a pass that leaves it standing (a null title).
    #[test]
    fn the_other_game_count_is_said_on_change_only() {
        let one = other_passes_note(0, 1, Some("Any% Boy"), true).expect("1/2");
        assert!(one.contains("\"Any% Boy\""), "{one}");
        assert!(one.contains("1/2 toward dropping"), "{one}");
        assert!(one.contains("gate clear"), "{one}");
        let two = other_passes_note(1, 2, Some("sss NES) we"), true).expect("2/2");
        assert!(two.contains("2/2"), "{two}");
        assert_eq!(other_passes_note(2, 3, Some("Die Hard"), false), None);
        assert_eq!(other_passes_note(1, 1, None, true), None, "null title");
        let cleared = other_passes_note(2, 0, Some("Ninja Gaiden (NES)"), true).expect("clear");
        assert!(cleared.contains("cleared"), "{cleared}");
        assert_eq!(
            other_passes_note(0, 0, Some("Ninja Gaiden (NES)"), true),
            None
        );
    }

    /// A drop says which input fired and what the run was. The 2026-12-15
    /// 23:52:27 drop, as it should have been recorded: the gate clear, the
    /// header read as another game twice, an 11:43.92 finish with five
    /// splits and his counter on it. The old detail text stays first.
    #[test]
    fn a_drop_records_its_cause_and_the_run() {
        // `close_would_fabricate`'s order: orphaned, then the gate, then the
        // foreign header.
        assert_eq!(
            DropCause::at_close(true, true, 2, true),
            DropCause::Orphaned
        );
        assert_eq!(
            DropCause::at_close(false, true, 2, false),
            DropCause::GateConvicted
        );
        assert_eq!(
            DropCause::at_close(true, false, 0, false),
            DropCause::GateNotYetClear
        );
        assert_eq!(
            DropCause::at_close(true, true, 2, false),
            DropCause::ForeignPane { passes: 2 }
        );
        assert!(DropCause::ForeignPane { passes: 2 }
            .describe()
            .contains("did not convict"));

        let split = |i: usize| crate::splits::RecordedSplit {
            act_index: i,
            act_name: format!("Act {}", i + 1),
            cumulative_ms: 100_000 * (i as i64 + 1),
        };
        let run = CurrentRun {
            game: "Ninja Gaiden (NES)".into(),
            category: "Any%".into(),
            attempt_number: 3617,
            started_unix_ms: 1_000_000,
            session_id: Some(359),
            ls_attempt: Some(97_581),
            ls_attempt_for: None,
            splits: (0..5).map(split).collect(),
            foreign: None,
            orphaned: false,
        };
        let finish = Event::Finished { final_ms: 703_920 };
        let facts = drop_facts(Some(&finish), None, &run, Some(97_580));
        assert_eq!(
            facts,
            "finish final_ms=703920 (11:43.9) attempt=#3617 ls_attempt=97581 splits=5"
        );
        let detail = drop_detail(DropCause::ForeignPane { passes: 2 }, &facts);
        assert!(
            detail.starts_with("gate convicted, board unnamed;"),
            "{detail}"
        );
        assert!(
            detail.contains("cause=foreign-pane finish final_ms=703920"),
            "{detail}"
        );

        // A reset says its reason; no counter on the run falls back to the
        // last one read, marked as such; a run let go open says its timer.
        let bare = CurrentRun {
            ls_attempt: None,
            splits: Vec::new(),
            ..run
        };
        let reset = Event::Reset {
            last_ms: 90_000,
            reason: crate::state::ResetReason::Disappeared,
        };
        assert_eq!(
            drop_facts(Some(&reset), None, &bare, Some(97_571)),
            "reset last_ms=90000 (1:30.0) reason=disappeared attempt=#3617 counter_seen=97571 splits=0"
        );
        assert_eq!(
            drop_facts(None, Some(629_000), &bare, None),
            "open timer_ms=629000 (10:29.0) attempt=#3617 splits=0"
        );
    }

    /// The four corners of the rule. Convicted with nothing to file under
    /// is the only combination that drops; a target of either kind, or a
    /// gate that has not convicted, writes the row as before; and a start
    /// is never dropped, since it writes nothing.
    #[test]
    fn a_close_is_dropped_only_when_convicted_and_unnamed() {
        let reset = Event::Reset {
            last_ms: 90_000,
            reason: crate::state::ResetReason::Zeroed,
        };
        let finish = Event::Finished { final_ms: 90_000 };
        let start = Event::Started { timer_ms: 1_600 };
        let target = ForeignRun {
            game: "Die Hard".into(),
            category: "Big 20 #23".into(),
            min_final_ms: 30_000,
        };
        assert!(close_would_fabricate(false, false, false, None, &reset));
        // A header reading as another game on two passes, nothing naming it
        // yet, the gate undecided: a close is dropped, not filed as this game.
        assert!(close_would_fabricate(true, true, false, None, &reset));
        assert!(!close_would_fabricate(
            true,
            true,
            false,
            Some(&target),
            &reset
        ));
        assert!(close_would_fabricate(false, false, false, None, &finish));
        assert!(
            !close_would_fabricate(false, false, false, Some(&target), &reset),
            "named: filed under it"
        );
        assert!(
            !close_would_fabricate(true, false, false, None, &reset),
            "the tracked game's own run"
        );
        assert!(
            !close_would_fabricate(false, false, false, None, &start),
            "a start writes nothing"
        );
        // Orphaned: convicted while open with nothing naming the board. A name
        // that turns up afterwards is the next game, and does not adopt it.
        assert!(close_would_fabricate(
            false,
            false,
            true,
            Some(&target),
            &reset
        ));
        assert!(
            close_would_fabricate(true, false, true, None, &finish),
            "even if the gate has since cleared"
        );
    }

    /// The gate believes a board that reads its own counter; the run loop's
    /// read fills in only where the pass saw nothing, and only while fresh.
    #[test]
    fn the_run_loops_counter_fills_in_only_where_the_pass_saw_none() {
        let blank = || Board::default();
        assert_eq!(with_counter(blank(), None, 10_000).counter, None);
        assert_eq!(
            with_counter(blank(), Some((6, 9_000)), 10_000)
                .counter
                .as_deref(),
            Some("6")
        );
        assert_eq!(
            with_counter(blank(), Some((6, 0)), 130_000).counter,
            None,
            "two minutes old"
        );
        let mut seen = blank();
        seen.counter = Some("94154".into());
        assert_eq!(
            with_counter(seen, Some((6, 9_000)), 10_000)
                .counter
                .as_deref(),
            Some("94154")
        );
    }

    async fn foreign_close(ev: Event) -> (tempfile::TempDir, sqlx::SqlitePool, Vec<db::RunRow>) {
        let dir = tempfile::tempdir().unwrap();
        let pool = db::open(dir.path().join("t.db").to_str().unwrap())
            .await
            .unwrap();
        let shared = Arc::new(Shared {
            game: RwLock::new(("Ninja Gaiden (NES)".into(), "Any%".into())),
            status: RwLock::new(Status::default()),
            acts: vec![("Act 6".into(), Some(695_000))],
            current_splits: RwLock::new(Vec::new()),
            record_label: "season best".into(),
            // Ninja Gaiden's, and the thing a foreign finish must not be
            // measured against.
            baseline_best_ms: RwLock::new(Some(695_100)),
            season: None,
        });
        let (tx, mut rx) = mpsc::unbounded_channel();
        let foreign = ForeignRun {
            game: "Die Hard".into(),
            category: "Other".into(),
            min_final_ms: 30_000,
        };
        let mut current = Some(CurrentRun {
            game: "Ninja Gaiden (NES)".into(),
            category: "Any%".into(),
            attempt_number: 3137,
            started_unix_ms: 1_000_000,
            session_id: None,
            // Both of these belong to the tracked game and neither may
            // survive the retarget: the number is his Ninja Gaiden counter,
            // and the split is an act of a game this run is not.
            foreign: None,
            orphaned: false,
            ls_attempt: Some(94_200),
            ls_attempt_for: Some(("Ninja Gaiden (NES)".into(), "Any%".into())),
            splits: vec![crate::splits::RecordedSplit {
                act_index: 0,
                act_name: "Act 6".into(),
                cumulative_ms: 60_000,
            }],
        });
        handle_event(
            &pool,
            &shared,
            &tx,
            true,
            &mut current,
            Some(&foreign),
            ev,
            1_200_000,
        )
        .await
        .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "a foreign run is recorded, not announced in his channel"
        );
        let rows = db::recent_runs(&pool, "Die Hard", "Other", 10)
            .await
            .unwrap();
        (dir, pool, rows)
    }

    #[tokio::test]
    async fn a_foreign_finish_keeps_nothing_of_the_tracked_game() {
        let (_dir, pool, rows) = foreign_close(Event::Finished { final_ms: 200_000 }).await;
        assert_eq!(rows.len(), 1);
        let r = &rows[0];
        assert_eq!(r.game, "Die Hard");
        assert_eq!(r.category, "Other");
        assert_eq!(r.final_time_ms, Some(200_000));
        assert_eq!(
            r.attempt_number, 1,
            "Die Hard's first attempt, not Ninja Gaiden's 3137th"
        );
        assert_eq!(r.ls_attempt, None, "his counter is the tracked game's");
        let splits = db::run_splits(&pool, r.id).await.unwrap();
        assert!(
            splits.is_empty(),
            "the acts are Ninja Gaiden's six; this board has none of them"
        );
    }

    /// And the path the replay DOES exercise: a frozen timer under the
    /// tracked game's floor is a death for Ninja Gaiden and a win for a two
    /// minute game. Same retarget, plus the reclassification.
    #[tokio::test]
    async fn a_short_foreign_run_that_froze_is_a_finish_not_a_death() {
        let (_dir, _pool, rows) = foreign_close(Event::Reset {
            last_ms: 142_250,
            reason: crate::state::ResetReason::TooShort,
        })
        .await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].game, "Die Hard");
        assert_eq!(rows[0].outcome, db::OUTCOME_FINISHED);
        assert_eq!(rows[0].final_time_ms, Some(142_250));
        assert_eq!(rows[0].ls_attempt, None);
    }

    /// The floor still means something: below it, a frozen timer is a death
    /// on any board. Thirty seconds is not a Big 20 run either.
    #[tokio::test]
    async fn a_foreign_run_under_its_own_floor_is_still_a_death() {
        let (_dir, _pool, rows) = foreign_close(Event::Reset {
            last_ms: 12_000,
            reason: crate::state::ResetReason::TooShort,
        })
        .await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].game, "Die Hard", "still filed under the board");
        assert_eq!(rows[0].outcome, db::OUTCOME_RESET);
        assert_eq!(rows[0].final_time_ms, None);
    }

    #[test]
    fn title_events_record_a_change_of_title_not_of_spelling() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        let fp = identity::Fingerprint::of(&cfg, None);
        let mut id = identity::Identity::new(&cfg);
        let mut game = None;
        let mut health = db::SessionHealth::default();
        let titles = |h: &db::SessionHealth| {
            h.events
                .iter()
                .filter(|e| e["k"] == "title")
                .map(|e| e["d"].as_str().unwrap().to_string())
                .collect::<Vec<_>>()
        };
        // The first read of a session records; the minute-by-minute flip of
        // a closing bracket does not.
        for s in [
            "Ninja Gaiden (NES",
            "Ninja Gaiden (NES)",
            "Ninja Gaiden (NES",
            "NINJA GAIDEN (NES)",
        ] {
            feed_header(Some(s), &cfg, &fp, &mut game, &mut id, &mut health);
        }
        assert_eq!(titles(&health), ["Ninja Gaiden (NES"]);
        // A real change does, and so does the way back.
        feed_header(Some("Astyanax"), &cfg, &fp, &mut game, &mut id, &mut health);
        feed_header(
            Some("Ninja Gaiden (NES)"),
            &cfg,
            &fp,
            &mut game,
            &mut id,
            &mut health,
        );
        assert_eq!(
            titles(&health),
            ["Ninja Gaiden (NES", "Astyanax", "Ninja Gaiden (NES)"]
        );
    }

    #[test]
    fn shadow_board_speaks_once_per_distinct_board_and_only_in_log_mode() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        let row = |n: &str| board::BoardRow {
            name: Some(n.into()),
            cells: vec!["0:47.5".into(), "0:47.5".into()],
            y: 10,
        };
        let mut b = Board {
            title: Some("Ninja Gaiden (NES".into()),
            subtitle: Some("Any%".into()),
            counter: Some("96326".into()),
            rows: vec![row("Act 1"), row("Act 2")],
        };
        let mut last = None;
        let mut health = db::SessionHealth::default();
        // Off: nothing.
        shadow_board(&b, &cfg, &mut last, &mut health, 0);
        assert!(health.events.is_empty() && last.is_none());
        cfg.game.follow_title = crate::config::FollowTitle::Log;
        shadow_board(&b, &cfg, &mut last, &mut health, 0);
        assert_eq!(health.events.len(), 1);
        assert_eq!(health.events[0]["k"], "layout");
        assert_eq!(
            health.events[0]["d"],
            r#"{"key":["Ninja Gaiden (NES)","Any%"],"names":["Act 1","Act 2"],"rows":2}"#
        );
        // The same pane a minute later, spelled differently, counter moved on.
        b.title = Some("Ninja Gaiden (NES)".into());
        b.counter = Some("96327".into());
        shadow_board(&b, &cfg, &mut last, &mut health, 60_000);
        assert_eq!(health.events.len(), 1);
        // A row whose name reads like the others', or like nothing: the
        // same board. A new name on the board: another snapshot.
        b.rows.push(row("Act 3"));
        b.rows.push(row("22?"));
        shadow_board(&b, &cfg, &mut last, &mut health, 90_000);
        assert_eq!(health.events.len(), 1);
        b.rows.push(row("Bonus"));
        shadow_board(&b, &cfg, &mut last, &mut health, 120_000);
        assert_eq!(health.events.len(), 2);
        // An unreadable pane says nothing and forgets nothing.
        shadow_board(&Board::default(), &cfg, &mut last, &mut health, 180_000);
        shadow_board(&b, &cfg, &mut last, &mut health, 240_000);
        assert_eq!(health.events.len(), 2);
    }

    #[test]
    fn reference_kinds_from_labels() {
        assert_eq!(
            RefKind::classify("sum of best segments"),
            Some(RefKind::SumOfBest)
        );
        assert_eq!(RefKind::classify("2026:"), Some(RefKind::SeasonBest));
        assert_eq!(RefKind::classify("season best"), Some(RefKind::SeasonBest));
        assert_eq!(RefKind::classify("pb:"), Some(RefKind::LifetimePb));
        assert_eq!(
            RefKind::classify("world record:"),
            Some(RefKind::WorldRecord)
        );
        assert_eq!(RefKind::classify("today:"), None);
        assert_eq!(RefKind::classify("previous segment"), None);
        assert_eq!(RefKind::classify(""), None);
    }

    #[test]
    fn reference_tracker_needs_two_sightings() {
        let mut t = RefTracker::default();
        assert!(
            !t.observe(RefKind::SeasonBest, 695_100),
            "one sighting is not enough"
        );
        assert!(t.observe(RefKind::SeasonBest, 695_100), "second confirms");
        t.mark(RefKind::SeasonBest, 695_100);
        assert!(!t.observe(RefKind::SeasonBest, 695_100), "already stored");
        assert_eq!(t.get(RefKind::SeasonBest), Some(695_100));
        // Replacing an established value needs three: these rows change
        // rarely, and a misread that sticks would otherwise overwrite a
        // perfectly good number on its second appearance.
        assert!(!t.observe(RefKind::SeasonBest, 694_000));
        assert!(!t.observe(RefKind::SeasonBest, 694_000));
        assert!(t.observe(RefKind::SeasonBest, 694_000));
    }

    #[test]
    fn reference_values_must_respect_their_ordering() {
        let cfg = Config::for_test_with_min_final(660_000);
        let mut refs = RefTracker::default();
        // Nothing known yet: only the coarse band applies.
        assert!(sane_reference(RefKind::SeasonBest, 695_100, &refs, &cfg));
        assert!(
            !sane_reference(RefKind::SeasonBest, 600_000, &refs, &cfg),
            "faster than any run"
        );
        assert!(
            !sane_reference(RefKind::SeasonBest, 2_000_000, &refs, &cfg),
            "absurdly slow"
        );
        refs.mark(RefKind::SeasonBest, 695_100);
        refs.mark(RefKind::WorldRecord, 692_183);
        // A 1 read as a 7 turns 11:35.1 into 17:35.1: inside the old band,
        // but it cannot be a PB when the season best is 11:35.1.
        assert!(!sane_reference(RefKind::LifetimePb, 1_055_100, &refs, &cfg));
        assert!(sane_reference(RefKind::LifetimePb, 693_933, &refs, &cfg));
        // A PB faster than the world record is a misread, not a record.
        assert!(!sane_reference(RefKind::LifetimePb, 690_000, &refs, &cfg));
        // A sum of best is faster than the run it belongs to, and may drop
        // below the "shortest plausible finish" floor as segments improve.
        assert!(sane_reference(RefKind::SumOfBest, 691_700, &refs, &cfg));
        assert!(
            !sane_reference(RefKind::SumOfBest, 700_000, &refs, &cfg),
            "slower than the record"
        );
        assert!(
            !sane_reference(RefKind::SumOfBest, 300_000, &refs, &cfg),
            "impossibly fast"
        );
    }

    #[test]
    fn strict_title_gate_needs_two_misreads_and_recovers() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.require_title_match = true;
        let fp = identity::Fingerprint::of(&cfg, None);
        let mut id = identity::Identity::new(&cfg);
        let mut game = None;
        let mut health = db::SessionHealth::default();
        let mut feed = |t: Option<&str>, id: &mut identity::Identity| {
            feed_header(t, &cfg, &fp, &mut game, id, &mut health)
        };
        // One garbled read must not suspend a six-hour broadcast.
        let bad = Some("Nlnja Galden (NE5)");
        assert!(feed(bad, &mut id), "a single misread is tolerated");
        assert!(!feed(bad, &mut id), "a second disagreeing read suspends");
        // An unreadable title leaves the verdict alone...
        assert!(!feed(None, &mut id));
        // ...and one good read brings it straight back.
        assert!(
            feed(Some("Ninja Gaiden (NES)"), &mut id),
            "recording resumes as soon as the title reads right"
        );
    }

    /// Left lenient — the deployed setting — a header disagreeing is one
    /// signal and never suspends on its own. The board has to corroborate
    /// it, which is what `identity` is for.
    ///
    /// The name matters here: it must be a game on NO shipped roster.
    /// "Super Mario Bros." used to stand in and stopped working once
    /// `identity` learned the game lists, because recognising the other
    /// game IS the corroborating second signal — which is the point of
    /// that feature, not a problem with this test.
    #[test]
    fn a_lone_disagreeing_header_does_not_suspend_recording() {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        let fp = identity::Fingerprint::of(&cfg, None);
        let mut id = identity::Identity::new(&cfg);
        let mut game = None;
        let mut health = db::SessionHealth::default();
        for _ in 0..4 {
            assert!(feed_header(
                Some("Some Game Nobody Listed"),
                &cfg,
                &fp,
                &mut game,
                &mut id,
                &mut health,
            ));
        }
    }

    #[test]
    fn only_a_clip_at_the_left_edge_alone_can_be_forgiven() {
        // A 100x25 crop. The "1" of 10:00 on the left edge, the rest clear:
        // the value says whether the digit was lost.
        let ink = |left, right, top, bottom| Ink {
            left,
            right,
            top,
            bottom,
        };
        let grown = ink(0, 90, 6, 18);
        assert!(grown.clipped(100, 25) && grown.clipped_left_only(100, 25));
        // The fraction against the right edge ("12:14" for 12:14.8 is
        // within a second of the clock), or the row slipping off the top
        // or bottom: clipped, and the value cannot vouch for it. Nor when
        // the left edge is touched as well.
        for e in [
            ink(20, 99, 6, 18),
            ink(20, 90, 1, 18),
            ink(20, 90, 6, 23),
            ink(0, 99, 6, 18),
            ink(0, 90, 0, 18),
            ink(0, 90, 6, 24),
        ] {
            assert!(e.clipped(100, 25), "{e:?}");
            assert!(!e.clipped_left_only(100, 25), "{e:?}");
        }
        // Clear of every edge is not clipped at all.
        assert!(!ink(10, 90, 6, 18).clipped_left_only(100, 25));
    }

    #[test]
    fn ink_extent_is_the_digit_band_not_every_inked_row() {
        // 4x-upscaled crop, 100x25 source: digits occupy rows 5..15 (40..60
        // upscaled) across columns 40..120; a separator line runs the full
        // width at the bottom (row 96..97); the top of a neighbouring text
        // row pokes in at the very top (rows 0..3, a few columns). Only the
        // digits count, so the extent is not "clipped".
        let (w, h) = (400u32, 100u32);
        let mut img = GrayImage::from_pixel(w, h, image::Luma([255]));
        for y in 40..60 {
            for x in 40..120 {
                img.put_pixel(x, y, image::Luma([0]));
            }
        }
        for y in 96..98 {
            for x in 0..w {
                img.put_pixel(x, y, image::Luma([0]));
            }
        }
        for y in 0..4 {
            for x in 60..90 {
                img.put_pixel(x, y, image::Luma([0]));
            }
        }
        let e = ink_extent(&img, None, 4).unwrap();
        assert_eq!(
            (e.left, e.right, e.top, e.bottom),
            (10, 30, 10, 15),
            "{e:?}"
        );
        assert!(!e.clipped(100, 25));
        // The same digits touching the top edge ARE clipped.
        let mut cut = GrayImage::from_pixel(w, h, image::Luma([255]));
        for y in 0..20 {
            for x in 40..120 {
                cut.put_pixel(x, y, image::Luma([0]));
            }
        }
        assert!(ink_extent(&cut, None, 4).unwrap().clipped(100, 25));
    }

    #[test]
    fn the_pane_border_is_trimmed_off_a_counter_crop() {
        // Ink black on white: five digit-ish columns of ink in the middle,
        // the pane's border (full height, anti-aliased inner edge) and the
        // game beyond it filling the right quarter.
        let (w, h) = (120u32, 30u32);
        let mut img = GrayImage::from_pixel(w, h, image::Luma([255]));
        for x in 40..80 {
            for y in 8..22 {
                if (x / 8) % 2 == 0 {
                    img.put_pixel(x, y, image::Luma([0]));
                }
            }
        }
        for y in 0..h {
            for x in 96..w {
                img.put_pixel(x, y, image::Luma([0]));
            }
            if y >= 3 && y < h - 3 {
                img.put_pixel(94, y, image::Luma([0]));
                img.put_pixel(95, y, image::Luma([0]));
            }
        }
        let t = trim_at_border(&img);
        assert!(t.width() >= 88 && t.width() <= 93, "width {}", t.width());
        assert_eq!(t.height(), h);
        // No border: untouched. All border: untouched too.
        let plain = GrayImage::from_pixel(w, h, image::Luma([255]));
        assert_eq!(trim_at_border(&plain).width(), w);
        let dark = GrayImage::from_pixel(w, h, image::Luma([0]));
        assert_eq!(trim_at_border(&dark).width(), w);
    }

    #[test]
    fn pane_geometry_from_split_rows() {
        // Union-relative, scale 1. Timer at (60, 400, 300, 90); six rows of
        // 45px above it with delta + cumulative columns, counter on top.
        let timer = (60, 400, 300, 90);
        let mut words = vec![word(330, 60, 60, 20, "96454")];
        for i in 0..6u32 {
            let y = 100 + i * 45;
            words.push(word(180, y, 50, 20, "+0.2"));
            words.push(word(260, y, 70, 20, &format!("{}:47.6", i + 1)));
        }
        // Noise: the timer itself, an integer far to the right, a tiny time.
        words.push(word(120, 410, 220, 70, "1:41.26"));
        words.push(word(900, 60, 60, 20, "12345"));
        words.push(word(270, 380, 20, 6, "0.1"));
        // Below the timer: a "Previous Segment" row and the Sum of Best row.
        words.push(word(300, 520, 60, 20, "0.3"));
        words.push(word(290, 560, 70, 20, "11:31.7"));
        let letters = vec![
            word(60, 520, 90, 20, "Previous"),
            word(160, 520, 90, 20, "Segment"),
            word(60, 560, 50, 20, "Sum"),
            word(115, 560, 30, 20, "of"),
            word(150, 560, 50, 20, "Best"),
            word(205, 560, 80, 20, "Segments"),
        ];
        let g = pane_geometry(&words, &letters, 1, timer, 6).expect("geometry");
        assert_eq!(
            g.sob,
            Some((290 - 14 - 60, 560 - 8 - 400, 70 + 28, 20 + 16))
        );
        assert_eq!(pane_geometry(&words, &[], 1, timer, 6).unwrap().sob, None);
        assert_eq!(g.pitch, 45);
        assert_eq!(g.rows_read, 6);
        // Column spans the cumulative words (260..330) with 8px margins plus
        // two digits' width (2 x 70/6 = 22px) of headroom on the left.
        assert_eq!(g.splits.0, 260 - 8 - 22 - 60);
        assert_eq!(g.splits.2, 338 - (260 - 8 - 22));
        // Block: bottom = last row centre (335) + 22 = 357; top = 357 - 270 = 87.
        assert_eq!(g.splits.3, 270);
        assert_eq!(g.splits.1, 87 - 400);
        let c = g.counter.expect("counter");
        assert_eq!(
            (c.0, c.1, c.2, c.3),
            (330 - 30 - 60, 60 - 6 - 400, 60 + 60, 32)
        );
        // One row is not enough; an absurd pitch is rejected.
        assert!(pane_geometry(&words[..2], &[], 1, timer, 6).is_none());
        let far = vec![
            word(260, 100, 70, 20, "0:47.6"),
            word(260, 300, 70, 20, "2:44.2"),
        ];
        assert!(pane_geometry(&far, &[], 1, timer, 6).is_none());
    }

    /// July 14: the bot locked on the opening scene, where the pane overflows
    /// the crop and the cumulative column survives as "1:4", "2:4" beside
    /// the full segment column. Those parse as times, but a row whose
    /// rightmost time lacks the fraction its neighbour has is clipped, and a
    /// column mixing formats across rows is no better. Uniform columns —
    /// tenths everywhere, or whole seconds everywhere — measure, and the
    /// delta column (tenths, no colon, its sign lost to the whitelist) never
    /// counts.
    #[test]
    fn a_clipped_or_mixed_column_is_not_a_geometry() {
        let timer = (60, 400, 300, 90);
        // His six segments and their running totals, as the pane shows them.
        let segments = ["0:47.3", "1:53.5", "1:22.9", "2:11.7", "2:26.4", "2:57.2"];
        let totals = ["0:47.3", "2:40.9", "4:03.8", "6:15.5", "8:42.0", "11:39.2"];
        let rows = |right: &[&str], right_w: u32| -> Vec<ocr::Word> {
            let mut words = vec![word(330, 60, 60, 20, "94120")];
            for (i, seg) in segments.iter().enumerate() {
                let y = 100 + i as u32 * 45;
                words.push(word(160, y, 100, 20, seg));
                words.push(word(300, y, right_w, 20, right[i]));
            }
            words
        };
        // The opening scene: the totals column cropped to its first glyphs.
        let clipped = rows(&["0:4", "2:4", "4:0", "6:1", "8:4", "11:3"], 40);
        assert!(pane_geometry(&clipped, &[], 1, timer, 6).is_none());
        // The segment column alone (the totals cropped away entirely) dips
        // at Act 3 and is not a cumulative column either.
        let mut alone = vec![word(330, 60, 60, 20, "94120")];
        for (i, seg) in segments.iter().enumerate() {
            alone.push(word(160, 100 + i as u32 * 45, 100, 20, seg));
        }
        assert!(pane_geometry(&alone, &[], 1, timer, 6).is_none());
        // The gameplay scene measures.
        let full = rows(&totals, 100);
        let g = pane_geometry(&full, &[], 1, timer, 6).expect("a clean pane measures");
        assert_eq!(g.rows_read, 6);
        assert!(g.counter.is_some());
        // Fractions on some rows of the column and not others.
        let mixed = rows(
            &["0:47.3", "2:40", "4:03.8", "6:15", "8:42.0", "11:39"],
            100,
        );
        assert!(pane_geometry(&mixed, &[], 1, timer, 6).is_none());
        // A board timed to the second, with a delta column in tenths (the
        // digits pass drops its sign).
        let mut whole = Vec::new();
        for (i, total) in ["21:48", "26:12", "1:29:33", "1:45:16", "1:58:25", "2:26:44"]
            .iter()
            .enumerate()
        {
            let y = 100 + i as u32 * 45;
            whole.push(word(180, y, 50, 20, "21.2"));
            whole.push(word(300, y, 60, 20, total));
        }
        assert!(pane_geometry(&whole, &[], 1, timer, 6).is_some());
        assert!(has_fraction("0:47.3") && has_fraction("5.00"));
        assert!(!has_fraction("0:4") && !has_fraction("11:3") && !has_fraction("0:47."));
    }

    /// A mid-run frame (Sep 1 at lock): the timer's digits reach above its
    /// crop as one huge "1:35.12", the highlighted row and its neighbours
    /// merge into tall boxes, and two rows keep only their segment time.
    /// The column is still found on the edge the readable cells share, the
    /// leak and the merged boxes are dropped by height, and the pane
    /// measures with the right edge of the cumulative column.
    #[test]
    fn a_mid_run_frame_with_the_timer_leaking_in_still_measures() {
        let timer = (60, 376, 300, 90);
        let mut words = vec![word(368, 57, 71, 20, "96318")];
        let seg = ["0:47.4", "1:53.5", "1:21.2", "2:11.8", "2:24.5", "2:56.4"];
        for (i, s) in seg.iter().enumerate() {
            words.push(word(181, 95 + i as u32 * 48, 92, 25, s));
        }
        words.push(word(349, 95, 92, 25, "0:47.4"));
        words.push(word(350, 144, 90, 25, "2:41.0"));
        words.push(word(349, 191, 111, 37, "4:02.2"));
        words.push(word(350, 221, 117, 45, "6:14.0"));
        words.push(word(349, 270, 127, 67, "8:38.6"));
        words.push(word(333, 320, 150, 59, "1:35.12"));
        let g = pane_geometry(&words, &[], 1, timer, 6).expect("the pane measures");
        assert_eq!(g.rows_read, 6);
        assert_eq!(g.pitch, 48);
        // Right edge of the cumulative column (441) plus the margin, not the
        // timer's (483) or the merged cells' (476).
        assert_eq!(g.splits.0 + g.splits.2 as i32, 441 + 8 - 60);
        assert!(g.counter.is_some());
    }

    /// Two measurements of the same pane differ by a pixel or two; a
    /// different pitch, a moved column or a lost counter is another pane.
    #[test]
    fn geometry_agreement_has_tolerances() {
        let g = PaneGeometry {
            splits: (10, -300, 120, 270),
            counter: Some((40, -340, 100, 32)),
            sob: None,
            rows_read: 6,
            pitch: 45,
        };
        let mut near = g;
        near.pitch = 47;
        near.splits = (15, -305, 120, 282);
        near.counter = Some((44, -338, 104, 32));
        near.sob = Some((0, 0, 1, 1));
        near.rows_read = 5;
        assert!(g.agrees(&near) && near.agrees(&g));
        // The same pane read during a run, the widest row unreadable: the
        // column's left edge and width change, its right edge does not.
        let mut narrower = g;
        narrower.splits = (30, -300, 100, 270);
        assert!(g.agrees(&narrower) && g.same_pane(&narrower));
        let mut far = g;
        far.pitch = 54;
        assert!(!g.agrees(&far) && !g.same_pane(&far));
        let mut moved = g;
        moved.splits.0 += 9;
        assert!(!g.agrees(&moved));
        let mut lower = g;
        lower.splits.1 += 9;
        assert!(!g.same_pane(&lower));
        let mut lost = g;
        lost.counter = None;
        assert!(!g.agrees(&lost) && g.same_pane(&lost));
        assert!(lost.provisional() && !g.provisional());
    }

    #[test]
    fn region_changed_ignores_noise_but_sees_a_digit() {
        let a = GrayImage::from_pixel(400, 100, image::Luma([20]));
        // Compression noise: every pixel wobbles by a few levels.
        let noisy = GrayImage::from_fn(400, 100, |x, y| image::Luma([20 + ((x + y) % 7) as u8]));
        assert!(!region_changed(&a, &noisy, (0, 0, 400, 100)));
        // A hundredths digit flipping: a 20x40 block goes bright.
        let mut digit = a.clone();
        for y in 30..70 {
            for x in 360..380 {
                digit.put_pixel(x, y, image::Luma([255]));
            }
        }
        assert!(region_changed(&a, &digit, (0, 0, 400, 100)));
        // ...but not if the rectangle we care about excludes it.
        assert!(!region_changed(&a, &digit, (0, 0, 300, 100)));
        // Different dimensions can't be compared: treat as changed.
        let small = GrayImage::from_pixel(10, 10, image::Luma([20]));
        assert!(region_changed(&a, &small, (0, 0, 10, 10)));
    }

    #[test]
    fn ink_anchor_ignores_pane_border() {
        // 4x-upscaled 100x25 crop: digits occupy x 40..120 (crop px 10..30),
        // y 20..60 (crop px 5..15); a full-height border at x 140..146.
        let (w, h) = (400u32, 100u32);
        let mut img = GrayImage::from_pixel(w, h, image::Luma([255]));
        for y in 20..60 {
            for x in 40..120 {
                img.put_pixel(x, y, image::Luma([0]));
            }
        }
        for y in 0..h {
            for x in 140..146 {
                img.put_pixel(x, y, image::Luma([0]));
            }
        }
        // Blur next to the border must not count as digits either.
        for y in 0..h {
            img.put_pixel(138, y, image::Luma([0]));
        }
        // The word box only tells us where the text starts; the extent comes
        // from the border-aware ink columns (the border here is excluded).
        assert_eq!(ink_anchor(&img, Some((40, 0, 106, 100)), 4), Some((30, 10)));
        assert_eq!(ink_anchor(&img, None, 4), Some((30, 10)));
        let e = ink_extent(&img, None, 4).unwrap();
        assert_eq!((e.left, e.right, e.top, e.bottom), (10, 30, 5, 15));
        assert!(!e.clipped(100, 25));
        // Digits cut by the top of the crop read as clipped.
        let mut cut = GrayImage::from_pixel(w, h, image::Luma([255]));
        for y in 0..40 {
            for x in 40..120 {
                cut.put_pixel(x, y, image::Luma([0]));
            }
        }
        assert!(ink_extent(&cut, None, 4).unwrap().clipped(100, 25));
        // No digits at all -> nothing to anchor on.
        let blank = GrayImage::from_pixel(w, h, image::Luma([255]));
        assert_eq!(ink_anchor(&blank, None, 4), None);
    }

    #[test]
    fn candidate_accepts_frozen_or_advancing_readings() {
        let mut c = Candidate {
            layout: 0,
            off: (0, 0),
            regs: regs(),
            streak: 0,
            last: None,
            moved: false,
        };
        assert!(c.observe(Some(10_000), 0));
        assert!(c.observe(Some(10_500), 500)); // advancing with the clock
        assert!(c.observe(Some(22_400), 12_500)); // advanced ~12s after a 12s gap
        assert!(c.observe(Some(22_400), 25_000)); // frozen (paused / pre-start)
        assert_eq!(c.streak, 4);
        assert!(!c.observe(Some(500_000), 13_000)); // garbage jump
        assert_eq!(c.streak, 0);
        assert!(!c.observe(None, 13_500));
    }
    /// A printed time (the Sum of Best row under another layout's crop)
    /// does not take the lock from a timer at rest or one that is running;
    /// alone on screen, a frozen value still locks.
    #[test]
    fn an_unchanging_value_waits_for_a_layout_that_reads_like_a_timer() {
        let cand = |layout| Candidate {
            layout,
            off: (0, 0),
            regs: regs(),
            streak: 0,
            last: None,
            moved: false,
        };
        let mut cands = vec![cand(0), cand(1)];
        // Layout 1 over the Sum of Best row, layout 0 on the idle timer.
        for i in 0..5 {
            cands[1].observe(Some(691_500), i * 500);
            // His idle timer sits at its start offset, read as 5.00.
            cands[0].observe(Some(5000), i * 500);
        }
        assert!(cands[1].stuck());
        assert!(!cands[0].stuck() && cands[0].live(2000));
        assert!(yields_to_a_live_timer(&cands, 1, 2000));
        assert!(!yields_to_a_live_timer(&cands, 0, 2000));
        // The same against a running timer.
        cands[0] = cand(0);
        for i in 0..3 {
            cands[0].observe(Some(4000 + i * 500), 2500 + i * 500);
        }
        assert!(cands[0].live(3500));
        assert!(yields_to_a_live_timer(&cands, 1, 3500));
        // The other layout reads nothing, or another frozen value, or read
        // long ago: the frozen value is the only timer there is.
        cands[0].observe(None, 4000);
        assert!(!yields_to_a_live_timer(&cands, 1, 4000));
        cands[0] = cand(0);
        for i in 0..3 {
            cands[0].observe(Some(47_600), 4500 + i * 500);
        }
        assert!(!yields_to_a_live_timer(&cands, 1, 5500));
        cands[0] = cand(0);
        cands[0].observe(Some(0), 6000);
        cands[0].observe(Some(0), 6500);
        assert!(yields_to_a_live_timer(&cands, 1, 7000));
        assert!(!yields_to_a_live_timer(&cands, 1, 20_000));
        // A value that moved and then froze (a finish) is not stuck.
        let mut c = cand(0);
        c.observe(Some(700_000), 0);
        c.observe(Some(700_500), 500);
        c.observe(Some(700_500), 1000);
        assert!(!c.stuck());
    }
    /// The pane at a frozen timer: a finished board has the value in a
    /// split row (11:21.2 over a timer at 11:21.21), a paused one has only
    /// the comparison times it was chasing (11:18.4 over 1:18.44), and a
    /// pane with no time in any row decides nothing.
    #[test]
    fn a_frozen_timer_is_a_finish_only_where_a_split_row_shows_it() {
        let w = |y: u32, h: u32, text: &str| ocr::Word {
            x: 300,
            y,
            w: 90,
            h,
            conf: 80.0,
            text: text.into(),
        };
        // The timer's rectangle in the words' frame: the rows sit above it.
        let crop = (0, 100, 1000, 200);
        // Crisis Force, finished: the final row carries the run, over the
        // timer reading the same value.
        let done = [
            w(20, 40, "1:04.6"),
            w(20, 40, "1:04.6"),
            w(60, 40, "5:11.9"),
            w(60, 40, "11:21.2"),
            w(120, 110, "11:21.21"),
        ];
        assert_eq!(
            freeze_confirmed(&done, crop, 681_210),
            Frozen::Finished(681_210)
        );
        // The same board paused at 1:18.44 in the second segment: the rows
        // show the comparison, and the timer's own word does not count.
        let paused = [
            w(20, 40, "1:04.6"),
            w(20, 40, "1:04.6"),
            w(60, 40, "4:53.4"),
            w(60, 40, "11:18.4"),
            w(120, 110, "1:18.44"),
        ];
        assert_eq!(freeze_confirmed(&paused, crop, 78_440), Frozen::Paused);
        // Stopped where the comparison of the split under way happens to
        // stand: the rows after it are still to come, so it is no finish.
        let midway = [
            w(20, 40, "4:08.8"),
            w(20, 40, "5:24.6"),
            w(60, 40, "7:16.8"),
            w(60, 40, "18:16.8"),
            w(120, 110, "5:24.50"),
        ];
        assert_eq!(freeze_confirmed(&midway, crop, 324_500), Frozen::Paused);
        // Faxanadu, stopped at 11:23.30 in split 3 of 7: over the tracked
        // game's floor, so the state machine had called it a finish, and
        // the pane is asked all the same.
        let third = [
            w(20, 40, "4:48.6"),
            w(40, 40, "9:54.3"),
            w(60, 40, "17:28.6"),
            w(80, 40, "41:36.9"),
            w(120, 110, "11:23.30"),
        ];
        assert_eq!(freeze_confirmed(&third, crop, 683_300), Frozen::Paused);
        // Uninvited, a best: the final row is gold and was not read, and
        // the timer stands over every row that was.
        let gold = [
            w(20, 40, "1:36.0"),
            w(20, 40, "3:27.1"),
            w(60, 40, "7:39.6"),
            w(120, 110, "10:58.93"),
        ];
        assert_eq!(
            freeze_confirmed(&gold, crop, 658_930),
            Frozen::Finished(658_930)
        );
        // A row a tenth off is the finish. A second off, the pane's own timer
        // and its final row still agree with each other: the run ended at
        // their value, and the frozen reading was the one that was off.
        assert_eq!(
            freeze_confirmed(&done, crop, 681_300),
            Frozen::Finished(681_300)
        );
        assert_eq!(
            freeze_confirmed(&done, crop, 682_400),
            Frozen::Finished(681_210)
        );
        // Uninvited, the glyph reader's crop clipped to "3:14.54" while the
        // pane reads the timer whole and its final row agrees: the run
        // ended at the pane's value.
        let clipped = [
            w(20, 40, "5:11.9"),
            w(20, 40, "13:14.5"),
            w(120, 110, "13:14.54"),
        ];
        assert_eq!(
            freeze_confirmed(&clipped, crop, 194_540),
            Frozen::Finished(794_540)
        );
        // The same disagreement with no row behind the pane's timer is the
        // paused case with a bad crop, not a finish.
        let alone = [w(20, 40, "5:11.9"), w(120, 110, "13:14.54")];
        assert_eq!(freeze_confirmed(&alone, crop, 194_540), Frozen::Paused);
        // Only the timer legible, reading the frozen value: it decides
        // nothing, however exactly it matches.
        assert_eq!(
            freeze_confirmed(&[w(120, 110, "1:18.44")], crop, 78_440),
            Frozen::Unreadable
        );
        assert_eq!(freeze_confirmed(&[], crop, 78_440), Frozen::Unreadable);
        // A timer whose digits dropped can only have read LOW: a pane
        // reading far under the frozen value corrects nothing. Mini Putt on
        // 2026-10-30 in the self-audit, frozen at 1:36.2 with the pane read
        // "0:00.0" twice over: "finished in 0:00.0, the best recorded".
        let zero = [w(20, 40, "0:00.0"), w(120, 110, "0:00.00")];
        assert_eq!(freeze_confirmed(&zero, crop, 96_200), Frozen::Paused);
    }

    /// A LiveSplit number belongs to the counter it was read off: a run that
    /// closes under another game drops it.
    #[test]
    fn a_number_is_kept_only_under_the_game_whose_counter_it_came_from() {
        let moon = ("Moon Crystal".to_string(), "Big 20 #23".to_string());
        assert_eq!(
            numbered_as(Some(51), Some(&moon), "Moon Crystal", "Big 20 #23"),
            Some(51)
        );
        assert_eq!(
            numbered_as(Some(51), Some(&moon), "Jaws", "Big 20 #23"),
            None
        );
        assert_eq!(
            numbered_as(Some(51), None, "Moon Crystal", "Big 20 #23"),
            None
        );
        assert_eq!(
            numbered_as(None, Some(&moon), "Moon Crystal", "Big 20 #23"),
            None
        );
    }
}

#[cfg(test)]
mod keep_tests {
    use super::*;
    use crate::board::BoardRow;

    fn board(names: &[&str]) -> Board {
        Board {
            title: Some("Big 20 #23".into()),
            subtitle: None,
            counter: None,
            rows: names
                .iter()
                .map(|n| BoardRow {
                    name: Some(n.to_string()),
                    cells: vec!["1:00".into(), "1:00".into()],
                    y: 0,
                })
                .collect(),
        }
    }

    fn cfg_in(dir: &std::path::Path) -> Config {
        let mut cfg = Config::for_test_with_min_final(0);
        cfg.database.path = dir.join("live.db").display().to_string();
        cfg
    }

    /// A tracker saved by one bot is what the next one starts with, when it
    /// is recent: the restart that used to rebuild the race from the
    /// database alone.
    #[test]
    fn a_saved_tracker_is_read_back_by_the_next_bot() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_in(dir.path());
        let mut keep = MarathonKeep::new(&cfg, true);
        assert!(keep.checkpoint.is_none());
        let m = marathon::Marathon::new("Big 20 #23 run".into(), Arc::default());
        keep.save(&m, util::unix_ms());
        let path = dir.path().join("live.db.marathon.json");
        assert!(path.exists(), "saved beside the database");

        let mut next = MarathonKeep::new(&cfg, true);
        let (resumed, over, waiting) = next.take_up(
            "Big 20 #23 run",
            &board(&["Die Hard"]),
            Some(60_000),
            util::unix_ms(),
        );
        assert!(resumed.is_some() && over.is_none() && !waiting);
        // Another event's board does not take it.
        let mut other = MarathonKeep::new(&cfg, true);
        let (resumed, _, _) = other.take_up(
            "Arcathlon",
            &board(&["Die Hard"]),
            Some(60_000),
            util::unix_ms(),
        );
        assert!(resumed.is_none());
    }

    /// One left from an earlier broadcast is not carried on with, and a
    /// recording neither reads nor writes one.
    #[test]
    fn an_old_checkpoint_or_a_recording_starts_afresh() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_in(dir.path());
        let mut keep = MarathonKeep::new(&cfg, true);
        let m = marathon::Marathon::new("Big 20 #23 run".into(), Arc::default());
        keep.save(
            &m,
            util::unix_ms() - marathon::CHECKPOINT_RESUME_MS - 60_000,
        );
        assert!(MarathonKeep::new(&cfg, true).checkpoint.is_none());

        let other = tempfile::tempdir().unwrap();
        let cfg = cfg_in(other.path());
        let mut replay = MarathonKeep::new(&cfg, false);
        replay.save(&m, util::unix_ms());
        assert!(!other.path().join("live.db.marathon.json").exists());
    }

    /// A tracker set aside at a drop waits out passes that do not match it
    /// — names damaged, the window mid-scroll — and is let go on the third,
    /// as any event is; another event's board ends it at once.
    #[test]
    fn a_tracker_set_aside_waits_out_a_bad_pass() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = cfg_in(dir.path());
        let rosters = Arc::default();
        let mut m = marathon::Marathon::new("Big 20 #23 run".into(), rosters);
        // A tracker that has settled on three rows' names.
        let ours = board(&["Die Hard", "Pac-Mania", "Crisis Force"]);
        for t in 0..4 {
            m.observe(&ours, t * 60_000, Some(t * 60_000));
        }
        let set_aside = |m: &marathon::Marathon| Aside {
            tracker: m.clone(),
            since_ms: 0,
            deadline: tokio::time::Instant::now(),
            session_id: None,
        };
        let theirs = board(&["Zelda", "Metroid", "Kid Icarus"]);
        let mut keep = MarathonKeep::new(&cfg, false);
        keep.aside = Some(set_aside(&m));
        for _ in 0..MARATHON_TAKE_UP - 1 {
            let (r, o, waiting) = keep.take_up("Big 20 #23 run", &theirs, None, 0);
            assert!(r.is_none() && o.is_none() && waiting, "waited on");
        }
        let (r, o, waiting) = keep.take_up("Big 20 #23 run", &theirs, None, 0);
        assert!(
            r.is_none() && o.is_some() && !waiting,
            "let go on the third"
        );

        keep.aside = Some(set_aside(&m));
        let (_, _, waiting) = keep.take_up("Big 20 #23 run", &theirs, None, 0);
        assert!(waiting);
        let (r, _, _) = keep.take_up("Big 20 #23 run", &ours, None, 0);
        assert!(r.is_some(), "and carried on with when its board is back");

        keep.aside = Some(set_aside(&m));
        let (r, o, _) = keep.take_up("Arcathlon", &ours, None, 0);
        assert!(r.is_none() && o.is_some(), "another event ends it at once");

        // An aside that ends by its deadline after two refusals leaves
        // nothing behind: the next one is waited on for its own three.
        keep.set_aside(set_aside(&m));
        for _ in 0..MARATHON_TAKE_UP - 1 {
            let (_, _, waiting) = keep.take_up("Big 20 #23 run", &theirs, None, 0);
            assert!(waiting);
        }
        assert!(keep.end_aside().is_some());
        keep.set_aside(set_aside(&m));
        for _ in 0..MARATHON_TAKE_UP - 1 {
            let (r, o, waiting) = keep.take_up("Big 20 #23 run", &theirs, None, 0);
            assert!(r.is_none() && o.is_none() && waiting, "its own count");
        }
    }
}

#[cfg(test)]
mod known_games_tests {
    use super::*;

    fn cfg() -> Config {
        let mut cfg = Config::for_test_with_min_final(1);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.game.category = "Any%".into();
        cfg.game.follow_title = crate::config::FollowTitle::Any;
        cfg.game.other_category = "Other".into();
        cfg
    }

    fn noon(month: u32, day: u32) -> i64 {
        chrono::NaiveDate::from_ymd_opt(2026, month, day)
            .unwrap()
            .and_hms_opt(17, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp_millis()
    }

    /// Pane passes a minute apart from `t0` through one gate and one vote:
    /// what a run closing after each would be filed under, "game /
    /// category". The gate convicts on its second pass, so the first is
    /// always None.
    fn filed(t0: i64, rows: usize, passes: &[(&str, Option<&str>)]) -> Vec<Option<String>> {
        let cfg = cfg();
        let fp = identity::Fingerprint::of(&cfg, None);
        let mut vote = identity::TitleVote::default();
        vote.know_games(crate::known::Known::shipped().with_aliases(["Arcathlon"].into_iter()));
        vote.know_categories(vec![("Any%".into(), 3000)]);
        let mut id = identity::Identity::new(&cfg);
        let mut foreign: Option<ForeignRun> = None;
        let mut filed = Vec::new();
        for (i, (title, sub)) in passes.iter().enumerate() {
            let readings = PaneReadings {
                game: Some(title.to_string()),
                category: sub.map(str::to_string),
                refs: Vec::new(),
            };
            let board = Board {
                title: Some(title.to_string()),
                subtitle: sub.map(str::to_string),
                counter: None,
                rows: (0..rows)
                    .map(|i| board::BoardRow {
                        name: Some(format!("Stage {i}")),
                        cells: vec!["1:00".into()],
                        y: 0,
                    })
                    .collect(),
            };
            apply_identity(
                &readings,
                &board,
                &cfg,
                &fp,
                &mut vote,
                &mut 0,
                &mut None,
                &mut id,
                &mut foreign,
                &mut None,
                &mut Default::default(),
                &mut db::SessionHealth::default(),
                t0 + i as i64 * 60_000,
                None,
            );
            filed.push(
                foreign
                    .as_ref()
                    .map(|f| format!("{} / {}", f.game, f.category)),
            );
        }
        filed
    }

    /// Through the gate: a pane of a game the dictionary knows is filed
    /// under the dictionary's spelling and the game's own category, however
    /// the header and the line read — the roster's clean reads, the vote's
    /// damaged ones and the pane's memory between them giving one answer.
    #[test]
    fn a_damaged_header_of_a_known_game_is_filed_under_its_name() {
        // 2026-10-27 17:00 UTC: after the race.
        let run = |passes: &[(&str, Option<&str>)]| filed(noon(10, 27), 3, passes);
        // Celeste Mario's Zap n Dash, as 2026-10-27 read it: the header
        // clean twice (the roster names it), then never again.
        let celeste = Some("Celeste Mario's Zap n Dash / Glitchless Deluxe".to_string());
        let filed = run(&[
            ("Celeste Mario's Zap Dash!", Some("Glitchless (Deluxe)")),
            ("Celeste Mario's Zap Dash!", Some("Glitchless (Deluxe)")),
            ("te Mano s Za if Dashl", Some("Celuxe")),
            ("sto Maro s Za if", Some("alitchtess Celuxe gf")),
            ("to Za fu Dashl", Some("slitchiess Celuxe gf")),
            ("asta Mano s Za if Dashl", Some("shitchtass De uxe fq")),
            ("te Mano s Za if Dashl", Some("Oeluxe")),
        ]);
        assert_eq!(filed[1..], vec![celeste; 6][..], "{filed:?}");
        // R.C. Pro-Am, whose clean header has no word of four letters (an
        // Arcathlon's roster names it, with no category): its own category
        // from the line, and its category line read as the title is still
        // it.
        let rc = Some("R.C. Pro-Am / Any% One Loop 24 Tracks".to_string());
        let filed = run(&[
            ("R.C. Pro-Am", Some("One Loop (24 Tracks)")),
            ("RC. Pro-Am", Some("ny% One Loop (24 Tracks)")),
            ("RC ProAn", Some("Any% One Loop (24 Tracks)")),
            ("One 000 274 Tracks", None),
            ("R.C. Pro-Am", Some("ys One loop 274 Tracks WW")),
        ]);
        assert_eq!(filed[1..], vec![rc; 4][..], "{filed:?}");
    }

    /// A game an Arcathlon lists (the event gives its games no category)
    /// that the curated list gives categories, practised alone on his pane
    /// after Arcathlon #10 went onto the rosters: the dictionary's spelling
    /// and the game's own category from the pass the gate convicts on,
    /// whether the header reads clean (the roster's road), clipped or
    /// letter-damaged (the roster's still, or the vote's), and never
    /// `other_category` once a line has read.
    #[test]
    fn a_game_an_arcathlon_lists_is_filed_under_its_own_category() {
        let run = |passes: &[(&str, Option<&str>)]| filed(noon(11, 3), 6, passes);
        let some = |s: &str| Some(s.to_string());
        let all = |filed: &[Option<String>], from: usize, want: &str| {
            for (i, f) in filed.iter().enumerate().skip(from) {
                assert_eq!(f.as_deref(), Some(want), "pass {i} of {filed:?}");
            }
        };
        // The headers and lines the vote's own tests named, each from the
        // gate's second pass.
        let rc = "R.C. Pro-Am / Any% One Loop 24 Tracks";
        let sub = Some("One Loop (24 Tracks)");
        let f = run(&[("R.C. Pro-Am", sub), ("RC. Pro-Am", sub), ("RC ProAn", sub)]);
        all(&f, 1, rc);
        // Never read clean at all.
        all(&run(&[("RC ProAn", sub); 4]), 1, rc);
        let fq = "Fester's Quest / NTSC Glitchless";
        let f = run(&[
            ("Foster's Quast", Some("NTSC Giitchless is")),
            ("Fosters Quast", Some("NISC Glitchlass 2d")),
            ("Fustur s Quast", Some("NTSC Gittchiess")),
            ("Foster s Quast", Some("NTSC Giitchless is")),
        ]);
        all(&f, 1, fq);
        let gq = "Gargoyle's Quest II / Any%";
        let f = run(&[
            ("Sargoyle\u{2019}s Quest Il", Some("Any%o")),
            ("Quest II", Some("Any% c")),
            ("Gargoyle s Quest", Some("An y%o 1")),
            ("Guargayle s Quust II", Some("Any %")),
        ]);
        all(&f, 1, gq);
        // The pane's memory: pieces and weak readings after a clean header,
        // with the line and without it.
        let sub = Some("NTSC Glitchless");
        let f = run(&[
            ("Fester's Quest", sub),
            ("Fester's Quest", sub),
            ("Quest", sub),
            ("Quast", None),
            ("ers Quest", sub),
            ("ers Quest", None),
            ("Fastur 5s Quust", None),
        ]);
        all(&f, 1, fq);
        // "Quest" is a piece of two of the event's games, and the matcher
        // answers Fester's Quest: on a pane named Gargoyle's Quest II it is
        // Gargoyle's Quest II, and so is what follows it.
        let f = run(&[
            ("Gargoyle's Quest II", Some("Any%")),
            ("Gargoyle's Quest II", Some("Any%")),
            ("Quest", Some("Any%")),
            ("Gargoyle s Quest", None),
            ("Quast", None),
            ("Quest II", Some("Any% c")),
        ]);
        all(&f, 1, gq);
        // A header the matcher cannot place, never read clean: the vote's,
        // on its third pass. The line stops reading and the category stays.
        let ki = "Kid Icarus / Any%";
        let f = run(&[
            ("Kus Icarus", Some("Any%")),
            ("Kus Icarus", Some("Any% c")),
            ("Kus Icarus", Some("Any%")),
            ("Kus Icarus", None),
            ("Kod boarus", None),
            ("Kus Icarus", None),
            ("Kus Icarus", None),
            ("Kus Icarus", None),
            ("Kus Icarus", None),
        ]);
        assert_eq!(f[..2], [None, None], "{f:?}");
        all(&f, 2, ki);
        // A line read once holds through passes that read none, by either
        // road; one nobody has met, read on the pass a run closes on, does
        // not displace it, and read first it is all there is.
        let f = run(&[
            ("Kid Icarus", Some("ott")),
            ("Kid Icarus", Some("ott")),
            ("Kid Icarus", Some("Any% c")),
            ("Kid Icarus", Some("2h")),
            ("Kid Icarus", None),
            ("Kus Icarus", Some("Ary")),
            ("Kod boarus", None),
        ]);
        assert_eq!(f[1], some("Kid Icarus / ott"), "{f:?}");
        all(&f, 2, ki);
        let f = run(&[
            ("R.C. Pro-Am", Some("Any% One Loop (24 Tracks)")),
            ("R.C. Pro-Am", Some("ott")),
            ("RC ProAn", Some("ott")),
            ("R.C. Pro-Am", None),
        ]);
        all(&f, 1, rc);
        // The line misread one way pass after pass under a header the
        // matcher reads clean, as 2026-11-05 had it: outvoted, as it is
        // under a damaged header.
        let mut passes = vec![("Gargoyle's Quest II", Some("Any%")); 6];
        passes.extend([("Gargoyle's Quest II", Some("Ary")); 4]);
        passes.extend([
            ("Gargoyle's Quest II", Some("Ary is")),
            ("Gargoyle's Quest II", Some("Ary%")),
            ("Gargoyle s Quest", Some("Ary% H")),
            ("Gargoyle's Quest II", None),
        ]);
        all(&run(&passes), 1, gq);
        let mut passes = vec![("Fester's Quest", Some("NTSC Glitchless")); 4];
        passes.extend([
            ("Fester's Quest", Some("NISC Ghitchlass")),
            ("Fester's Quest", Some("11SC Ghichnless")),
            ("Fester's Quest", Some("Any%")),
        ]);
        all(&run(&passes), 1, fq);
        // No line read at all: `other_category`, as the roster's own test
        // has it, until one reads.
        let f = run(&[
            ("Kid Icarus", None),
            ("Kid Icarus", None),
            ("Kid Icarus", Some("Any%")),
            ("Kid Icarus", None),
        ]);
        assert_eq!(f[1], some("Kid Icarus / Other"), "{f:?}");
        all(&f, 2, ki);
        // The line under one game's header is not the next game's.
        let f = run(&[
            ("Fester's Quest", sub),
            ("Fester's Quest", sub),
            ("Kid Icarus", None),
            ("Kid Icarus", Some("Any%")),
        ]);
        assert_eq!(f[1..], [some(fq), some("Kid Icarus / Other"), some(ki)]);
        // A game of the event the curated list gives no category: the line
        // as the pane prints it.
        let f = run(&[
            ("California Raisins", Some("Any%")),
            ("California Raisins", Some("Any%")),
            ("ifornia Raisins", None),
        ]);
        all(&f, 1, "California Raisins / Any%");
        // Four of the ten are the race's too, and keep the race's rules:
        // the race's category before its date, the pane's line after, the
        // game's own spelling of it.
        let mp = [("Mini Putt", Some("Tradrional")), ("ini Putt", None)];
        let f = filed(noon(10, 1), 6, &[mp[0], mp[0], mp[1]]);
        all(&f, 1, "Mini Putt / Big 20 #23");
        let f = run(&[mp[0], mp[0], mp[1]]);
        all(&f, 1, "Mini Putt / Traditional");
        let f = run(&[
            ("Monster Party", Some("Any%")),
            ("Monster Party", Some("Ary")),
            ("onster Party", None),
        ]);
        all(&f, 1, "Monster Party / Any%");
        // Moon Crystal's goal in the race IS "Any%": its own line all the same.
        let f = run(&[
            ("Moon Crystal", Some("Any%")),
            ("Moon Crystal", Some("Ary")),
            ("oon Crystal", None),
        ]);
        all(&f, 1, "Moon Crystal / Any%");
    }
}

#[cfg(test)]
mod board_probe_tests {
    use super::*;
    use crate::board::BoardRow;
    use crate::config::{GameAlias, GameMode};

    /// The marathon replay's configuration, as far as the probe reads it: one
    /// entry tracked by its rows, matched on the event's title.
    fn cfg(min_rows: Option<u32>) -> Config {
        let mut cfg = Config::for_test_with_min_final(660_000);
        cfg.game.name = "Ninja Gaiden (NES)".into();
        cfg.games = vec![GameAlias {
            name: "Arcathlon".into(),
            category: Some("10 games".into()),
            r#match: vec!["arcath".into(), "randomized".into()],
            mode: GameMode::Board,
            roster: None,
            rosters: Arc::default(),
        }];
        if let Some(n) = min_rows {
            cfg.layout_search.board_probe_min_rows = n;
        }
        cfg
    }

    fn pane(title: &str, rows: &[(&str, &[&str])]) -> Board {
        Board {
            title: Some(title.into()),
            subtitle: None,
            counter: None,
            rows: rows
                .iter()
                .map(|(name, cells)| BoardRow {
                    name: Some(name.to_string()),
                    cells: cells.iter().map(|c| c.to_string()).collect(),
                    y: 0,
                })
                .collect(),
        }
    }

    /// The pane of 2927773950 as the probe read it in the minutes after the
    /// first game finished: the event's title and the one row that has a
    /// time. Three rows are asked by default and the probe passes it by —
    /// for thirteen minutes on that broadcast, until the second game finished
    /// and the first was no longer new. Told that one row will do, the probe
    /// takes the board on that pane; the same board with its rows filled in
    /// is taken either way.
    #[test]
    fn the_probe_takes_a_board_with_one_row_only_where_told_to() {
        let first_row = pane("Arcathion #5", &[("Castlevania Ill", &["40:06", "40:06"])]);
        assert!(!probe_takes(&first_row, &cfg(None), None, 0));
        assert!(probe_takes(&first_row, &cfg(Some(1)), None, 0));
        let three = pane(
            "Arcathion #5",
            &[
                ("Castlevania Ill", &["40:06", "40:06"]),
                ("Duck Tales", &["8:40", "48:47"]),
                ("Joumey to Silius", &[]),
            ],
        );
        assert!(probe_takes(&three, &cfg(None), None, 0));
        assert!(probe_takes(&three, &cfg(Some(1)), None, 0));
    }

    /// One row is still a row of a board the configuration tracks. While the
    /// first game is being played the reader finds no row and takes a game's
    /// name for the title, and a pane with a row under a title that is no
    /// event's is somebody's run: neither takes the lock at any setting.
    #[test]
    fn one_row_is_not_enough_without_the_board() {
        let playing = pane("Shatterhand", &[]);
        assert!(!probe_takes(&playing, &cfg(Some(1)), None, 0));
        let untitled = pane("Arcathion #5", &[]);
        assert!(!probe_takes(&untitled, &cfg(Some(1)), None, 0));
        let a_run = pane("Kid Icarus", &[("1-1", &["0:45", "0:45"])]);
        assert!(!probe_takes(&a_run, &cfg(Some(1)), None, 0));
    }
}
