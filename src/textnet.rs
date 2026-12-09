//! The learned text reader for the pane's words (row names, the header):
//! a small convolutional net with CTC decoding, trained by the `timer-ocr`
//! project (`text ...`), whose `src/text/net.rs` and the reading half of
//! `src/text/data.rs` this file is a copy of (keep them in step; the
//! contract is its `models-text/TEXT_CONTRACT.md`). Plain arithmetic: no
//! ML runtime.
//!
//! Shadow only in this version: with `NG_TEXT_SHADOW=<text_ocr.json>` set,
//! every pane pass also reads each board row's name column and the band
//! above the first row with it and appends what it read, beside what
//! tesseract read, to `NG_TEXT_SHADOW_LOG` (default `text-shadow.jsonl`).
//! Nothing recorded depends on it.

use anyhow::{bail, Result};
use image::GrayImage;
use serde::Deserialize;
use std::path::Path;

/// The net's input height: a band centred on the line, in the stream's
/// 852x480 pixels.
pub const H: usize = 20;
/// Columns of a crop's own background appended on the right before the
/// net runs: more than its layers reach.
pub const RPAD: usize = 32;

/// One convolution: weights `[out][inp][kh][kw]` row-major, zero padding
/// `ph` rows and `pw` columns each side, dilation `dh`, `dw`, stride 1.
#[derive(Debug, Clone, Deserialize)]
pub struct Conv {
    pub out: usize,
    pub inp: usize,
    pub kh: usize,
    pub kw: usize,
    pub ph: usize,
    pub pw: usize,
    pub dh: usize,
    pub dw: usize,
    pub w: Vec<f32>,
    pub b: Vec<f32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TextWeights {
    /// What each class after the blank (class 0) writes.
    pub chars: String,
    /// Input rows (native 852x480 pixels).
    pub h: usize,
    /// b1, b2 (each followed by a 2x1 max pool), b3, b4: conv then ReLU.
    pub stem: Vec<Conv>,
    /// Temporal convolutions, each conv then ReLU; from the second on
    /// added to their input.
    pub temporal: Vec<Conv>,
    /// The 1x1 classifier, no activation.
    pub out: Conv,
}

/// A feature map: `c` channels of `h` by `w`.
#[derive(Debug, Clone)]
pub struct Map {
    pub c: usize,
    pub h: usize,
    pub w: usize,
    pub v: Vec<f32>,
}

impl Conv {
    pub fn apply(&self, x: &Map, relu: bool) -> Map {
        assert_eq!(x.c, self.inp, "channels in");
        let oh = x.h + 2 * self.ph - self.dh * (self.kh - 1);
        let ow = x.w + 2 * self.pw - self.dw * (self.kw - 1);
        let mut v = vec![0.0f32; self.out * oh * ow];
        for o in 0..self.out {
            let dst = &mut v[o * oh * ow..(o + 1) * oh * ow];
            dst.iter_mut().for_each(|d| *d = self.b[o]);
            for i in 0..self.inp {
                let src = &x.v[i * x.h * x.w..(i + 1) * x.h * x.w];
                for ky in 0..self.kh {
                    for kx in 0..self.kw {
                        let wt = self.w[((o * self.inp + i) * self.kh + ky) * self.kw + kx];
                        if wt == 0.0 {
                            continue;
                        }
                        // Output column ox reads input column
                        // ox + kx*dw - pw; only the in-range span.
                        let off_x = (kx * self.dw) as isize - self.pw as isize;
                        let x_lo = (-off_x).max(0) as usize;
                        let x_hi = ((x.w as isize - off_x).min(ow as isize)).max(0) as usize;
                        if x_lo >= x_hi {
                            continue;
                        }
                        for oy in 0..oh {
                            let iy = oy as isize + (ky * self.dh) as isize - self.ph as isize;
                            if iy < 0 || iy >= x.h as isize {
                                continue;
                            }
                            let srow = &src[iy as usize * x.w..(iy as usize + 1) * x.w];
                            let drow = &mut dst[oy * ow..(oy + 1) * ow];
                            let s0 = (x_lo as isize + off_x) as usize;
                            for (d, s) in drow[x_lo..x_hi]
                                .iter_mut()
                                .zip(&srow[s0..s0 + (x_hi - x_lo)])
                            {
                                *d += wt * s;
                            }
                        }
                    }
                }
            }
        }
        if relu {
            v.iter_mut().for_each(|a| *a = a.max(0.0));
        }
        Map {
            c: self.out,
            h: oh,
            w: ow,
            v,
        }
    }
}

/// 2x1 max pool, stride 2x1 (an odd last row is dropped, as burn does).
pub fn pool_rows(x: &Map) -> Map {
    let oh = x.h / 2;
    let mut v = Vec::with_capacity(x.c * oh * x.w);
    for c in 0..x.c {
        for oy in 0..oh {
            let a = &x.v[(c * x.h + 2 * oy) * x.w..(c * x.h + 2 * oy + 1) * x.w];
            let b = &x.v[(c * x.h + 2 * oy + 1) * x.w..(c * x.h + 2 * oy + 2) * x.w];
            v.extend(a.iter().zip(b).map(|(p, q)| p.max(*q)));
        }
    }
    Map {
        c: x.c,
        h: oh,
        w: x.w,
        v,
    }
}

impl TextWeights {
    pub fn load(path: &Path) -> Result<Self> {
        let w: Self = serde_json::from_str(&std::fs::read_to_string(path)?)?;
        if w.stem.len() != 4 {
            bail!("{}: expected four stem convolutions", path.display());
        }
        Ok(w)
    }

    /// Logits `[classes][w]` for a normalised `h` x `w` crop.
    /// The crop is followed by `RPAD` columns of its background (median)
    /// and only its own `w` columns of logits are kept.
    pub fn logits(&self, px: &[f32], w: usize) -> Map {
        let bg = background(px);
        let pw = w + RPAD;
        let mut v = Vec::with_capacity(self.h * pw);
        for y in 0..self.h {
            v.extend_from_slice(&px[y * w..(y + 1) * w]);
            v.extend(std::iter::repeat_n(bg, RPAD));
        }
        let mut x = Map {
            c: 1,
            h: self.h,
            w: pw,
            v,
        };
        for (i, c) in self.stem.iter().enumerate() {
            x = c.apply(&x, true);
            if i < 2 {
                x = pool_rows(&x);
            }
        }
        for (i, c) in self.temporal.iter().enumerate() {
            let y = c.apply(&x, true);
            x = if i == 0 {
                y
            } else {
                Map {
                    v: x.v.iter().zip(&y.v).map(|(a, b)| a + b).collect(),
                    ..y
                }
            };
        }
        let o = self.out.apply(&x, false);
        let mut v = Vec::with_capacity(o.c * w);
        for k in 0..o.c {
            v.extend_from_slice(&o.v[k * pw..k * pw + w]);
        }
        Map { c: o.c, h: 1, w, v }
    }

    /// Per-column class probabilities.
    pub fn probs(&self, px: &[f32], w: usize) -> Vec<Vec<f32>> {
        let l = self.logits(px, w);
        (0..l.w)
            .map(|t| {
                let col: Vec<f32> = (0..l.c).map(|k| l.v[k * l.w + t]).collect();
                let m = col.iter().cloned().fold(f32::MIN, f32::max);
                let e: Vec<f32> = col.iter().map(|v| (v - m).exp()).collect();
                let s: f32 = e.iter().sum();
                e.into_iter().map(|v| v / s).collect()
            })
            .collect()
    }

    /// Read a raw grey crop `H` rows by `w` columns: the text and the
    /// lowest per-character probability.
    pub fn read(&self, raw: &[u8], w: usize) -> (String, f32) {
        assert_eq!(raw.len(), H * w, "crop size");
        greedy(&self.chars, &self.probs(&normalise(raw), w))
    }
}

/// Best-path decoding: the most likely class per step, repeats merged,
/// blanks dropped; with the lowest per-character probability as the
/// confidence (1.0 for an empty reading).
pub fn greedy(chars_of: &str, probs: &[Vec<f32>]) -> (String, f32) {
    let chars: Vec<char> = chars_of.chars().collect();
    let mut out = String::new();
    let mut conf = 1.0f32;
    let mut prev = 0usize;
    let mut run_best = 0.0f32;
    for p in probs {
        let (k, v) = p.iter().enumerate().fold(
            (0, f32::MIN),
            |b, (i, v)| if *v > b.1 { (i, *v) } else { b },
        );
        if k != prev {
            if prev != 0 {
                conf = conf.min(run_best);
            }
            if k != 0 {
                out.push(chars[k - 1]);
            }
            run_best = v;
        } else {
            run_best = run_best.max(v);
        }
        prev = k;
    }
    if prev != 0 {
        conf = conf.min(run_best);
    }
    // A label never starts or ends in a space; the pane border at a crop's
    // left edge sometimes reads as one.
    (out.trim().to_string(), conf)
}

/// Cut `x0..x1` by `rows` rows centred on `cy` out of a region image,
/// replicating the edge where it runs off.
pub fn cut(img: &GrayImage, x0: i32, x1: i32, cy: f32, rows: usize) -> Vec<u8> {
    let (iw, ih) = (img.width() as i32, img.height() as i32);
    let top = cy.round() as i32 - (rows as i32) / 2;
    let mut v = Vec::with_capacity(rows * (x1 - x0).max(0) as usize);
    for y in top..top + rows as i32 {
        for x in x0..x1 {
            v.push(
                img.get_pixel(x.clamp(0, iw - 1) as u32, y.clamp(0, ih - 1) as u32)
                    .0[0],
            );
        }
    }
    v
}

/// The input as the net sees it: light ink on a dark ground (a crop whose
/// median is bright is turned over), stretched so the 2nd and 98th
/// percentiles are 0 and 1. A crop with almost no contrast is only scaled.
pub fn normalise(px: &[u8]) -> Vec<f32> {
    if px.is_empty() {
        return vec![];
    }
    let mut s = px.to_vec();
    s.sort_unstable();
    let med = s[s.len() / 2];
    let flip = med > 128;
    let at = |q: f32| s[((s.len() - 1) as f32 * q).round() as usize] as f32;
    let (mut lo, mut hi) = (at(0.02), at(0.98));
    if flip {
        (lo, hi) = (255.0 - hi, 255.0 - lo);
    }
    let span = hi - lo;
    px.iter()
        .map(|p| {
            let v = if flip { 255.0 - *p as f32 } else { *p as f32 };
            if span < 24.0 {
                v / 255.0
            } else {
                ((v - lo) / span).clamp(0.0, 1.0)
            }
        })
        .collect()
}

/// A crop's background, for padding a batch: its median.
pub fn background(px: &[f32]) -> f32 {
    let mut s = px.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    s.get(s.len() / 2).copied().unwrap_or(0.0)
}

/// The weights named by `NG_TEXT_SHADOW`, loaded once; None when it is not
/// set or the file does not load (said once).
pub fn shadow() -> Option<&'static TextWeights> {
    static NET: std::sync::OnceLock<Option<TextWeights>> = std::sync::OnceLock::new();
    NET.get_or_init(|| {
        let path = std::env::var("NG_TEXT_SHADOW").ok()?;
        match TextWeights::load(Path::new(&path)) {
            Ok(w) => Some(w),
            Err(e) => {
                tracing::warn!("NG_TEXT_SHADOW {path}: {e:#}");
                None
            }
        }
    })
    .as_ref()
}

/// One pane pass read both ways, appended to the shadow log: per board row
/// tesseract's name and the net's reading of the row's name column, and
/// the distinct things the net read in the band above the first row.
/// The canvas width the bot's crops are in, told once at startup: the net
/// reads the stream's own 852x480 pixels, and the canvas is that scaled up.
static CANVAS_W: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1920);
pub fn set_canvas(w: u32) {
    CANVAS_W.store(w.max(1), std::sync::atomic::Ordering::Relaxed);
}

pub fn shadow_pass(
    net: &TextWeights,
    img: &GrayImage,
    board: &crate::board::Board,
    spans: &crate::board::NameSpans,
) {
    // Down to the net's pixels: the image, and every coordinate with it.
    let k = 852.0 / CANVAS_W.load(std::sync::atomic::Ordering::Relaxed) as f32;
    let small = image::imageops::resize(
        img,
        ((img.width() as f32 * k).round() as u32).max(1),
        ((img.height() as f32 * k).round() as u32).max(1),
        image::imageops::FilterType::CatmullRom,
    );
    let img = &small;
    let s = |v: i64| v as f32 * k;
    let Some(left) = spans.left else { return };
    let x0 = (s(left) - 2.0).round() as i32;
    let rows: Vec<serde_json::Value> = board
        .rows
        .iter()
        .zip(&spans.rows)
        .map(|(r, (cy, limit))| {
            let x1 = (s(*limit) - 2.0).round() as i32;
            let (text, conf) = if x1 - x0 >= 8 {
                net.read(&cut(img, x0, x1, s(*cy), H), (x1 - x0) as usize)
            } else {
                (String::new(), 0.0)
            };
            serde_json::json!({
                "y": r.y, "cy": cy, "x0": x0, "x1": x1,
                "tess": r.name, "net": text, "conf": (conf * 100.0).round() / 100.0,
                "cells": r.cells,
            })
        })
        .collect();
    // The header by reading: every band centre from 10 to 44 px above the
    // first row, across the board's width; runs of the same reading are one
    // line, kept at its most confident.
    let mut header: Vec<(String, f32, f32)> = Vec::new();
    if let (Some((first, _)), Some(right)) = (spans.rows.first(), spans.right) {
        let x1 = ((s(right) + 2.0).round() as i32).min(img.width() as i32);
        let first = s(*first);
        if x1 - x0 >= 8 {
            for d in 10..=44 {
                let cy = first - d as f32;
                if cy < 10.0 {
                    break;
                }
                let (text, conf) = net.read(&cut(img, x0, x1, cy, H), (x1 - x0) as usize);
                if text.chars().count() < 3 {
                    continue;
                }
                match header.last_mut() {
                    Some(h) if h.0 == text => {
                        if conf > h.1 {
                            h.1 = conf;
                            h.2 = cy;
                        }
                    }
                    _ => header.push((text, conf, cy)),
                }
            }
        }
    }
    let line = serde_json::json!({
        "title": board.title,
        "subtitle": board.subtitle,
        "rows": rows,
        "header": header.iter().filter(|h| h.1 >= 0.5).map(|(t, c, cy)| serde_json::json!({
            "net": t, "conf": (c * 100.0).round() / 100.0, "cy": cy,
        })).collect::<Vec<_>>(),
    });
    let path = std::env::var("NG_TEXT_SHADOW_LOG").unwrap_or_else(|_| "text-shadow.jsonl".into());
    let _ = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| {
            use std::io::Write;
            writeln!(f, "{line}")
        });
}

#[cfg(test)]
mod tests {
    /// The CTC decode: repeats collapse, blanks separate, the confidence
    /// is the weakest character's, and the border's stray space is cut.
    #[test]
    fn greedy_collapses_repeats_and_drops_blanks() {
        let p = |k: usize, v: f32| {
            let mut row = vec![0.0f32; 4];
            row[k] = v;
            row
        };
        // classes: 0 blank, then ' ', 'a', 'b'
        let probs = vec![
            p(1, 0.9),
            p(2, 0.8),
            p(2, 0.95),
            p(0, 0.9),
            p(2, 0.6),
            p(3, 0.7),
        ];
        let (text, conf) = super::greedy(" ab", &probs);
        assert_eq!(text, "aab");
        assert!((conf - 0.6).abs() < 1e-6);
    }

    /// Scratch for judging the reader before anything uses it: score
    /// shadow logs of an Arcathlon day against the event's roster, whose
    /// rows stand in a fixed order, so the truth of a ten-row board is the
    /// roster by position and nobody's reading.
    ///
    ///   NG_TEXT_SHADOW_EVAL="a.jsonl b.jsonl" NG_TEXT_EVENT="#6" cargo test \
    ///     --release scores_a_shadow_log -- --ignored --nocapture
    #[test]
    #[ignore]
    fn scores_a_shadow_log() {
        let (Ok(paths), Ok(event)) = (
            std::env::var("NG_TEXT_SHADOW_EVAL"),
            std::env::var("NG_TEXT_EVENT"),
        ) else {
            return;
        };
        let rosters = crate::roster::Rosters::bundled().unwrap();
        let e = rosters.event_by_name(&event).expect("event");
        let truth: Vec<String> = rosters
            .lineup(e)
            .iter()
            .map(|(n, _)| n.to_string())
            .collect();
        let want = crate::board::normalise_title(&format!("Arcathlon {event}"));
        // right, wrong (another name), none
        let mut tally: std::collections::BTreeMap<&str, [u32; 3]> = Default::default();
        let mut exact = [0u32; 2];
        let (mut boards, mut rows_n, mut other) = (0u32, 0u32, 0u32);
        let mut head = [0u32; 3]; // tesseract, net best, net any
        let mut wrongs: std::collections::BTreeMap<String, u32> = Default::default();
        let mut others: std::collections::BTreeMap<String, u32> = Default::default();
        for path in paths.split_whitespace() {
            let text = std::fs::read_to_string(path).unwrap();
            for line in text.lines() {
                let v: serde_json::Value = serde_json::from_str(line).unwrap();
                let rows = v["rows"].as_array().cloned().unwrap_or_default();
                let col = |k: &str| -> Vec<Option<String>> {
                    rows.iter()
                        .map(|r| r[k].as_str().map(str::to_string).filter(|s| !s.is_empty()))
                        .collect()
                };
                let (tess, net) = (col("tess"), col("net"));
                let place = |names: &[Option<String>]| -> Vec<Option<String>> {
                    let reads: Vec<Option<&str>> = names.iter().map(|n| n.as_deref()).collect();
                    rosters
                        .assign(Some(e), &reads)
                        .into_iter()
                        .map(|n| n.map(str::to_string))
                        .collect()
                };
                let (pt, pn) = (place(&tess), place(&net));
                let hits = |p: &[Option<String>]| {
                    p.iter()
                        .zip(&truth)
                        .filter(|(a, b)| a.as_deref() == Some(b.as_str()))
                        .count()
                };
                if rows.len() != truth.len() || hits(&pt).max(hits(&pn)) < 5 {
                    other += 1;
                    let best = v["header"]
                        .as_array()
                        .and_then(|h| {
                            h.iter().max_by(|a, b| {
                                a["conf"]
                                    .as_f64()
                                    .unwrap_or(0.0)
                                    .total_cmp(&b["conf"].as_f64().unwrap_or(0.0))
                            })
                        })
                        .map(|h| h["net"].as_str().unwrap_or("").to_string())
                        .unwrap_or_default();
                    let key = format!(
                        "{:?} / {:?} | net {:?}",
                        v["title"].as_str().unwrap_or(""),
                        v["subtitle"].as_str().unwrap_or(""),
                        best
                    );
                    *others.entry(key).or_insert(0) += 1;
                    continue;
                }
                boards += 1;
                let is = |s: &str| crate::board::normalise_title(s) == want;
                head[0] += u32::from(v["title"].as_str().is_some_and(is));
                let cands: Vec<(String, f64)> = v["header"]
                    .as_array()
                    .map(|h| {
                        h.iter()
                            .map(|c| {
                                (
                                    c["net"].as_str().unwrap_or("").to_string(),
                                    c["conf"].as_f64().unwrap_or(0.0),
                                )
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                let best = cands.iter().max_by(|a, b| a.1.total_cmp(&b.1));
                head[1] += u32::from(best.is_some_and(|b| is(&b.0)));
                head[2] += u32::from(cands.iter().any(|c| is(&c.0)));
                for i in 0..truth.len() {
                    rows_n += 1;
                    let t = truth[i].as_str();
                    exact[0] += u32::from(tess[i].as_deref() == Some(t));
                    exact[1] += u32::from(net[i].as_deref() == Some(t));
                    let first = pt[i].clone().or(pn[i].clone());
                    let second = pn[i].clone().or(pt[i].clone());
                    for (k, p) in [
                        ("tesseract", &pt[i]),
                        ("net", &pn[i]),
                        ("tesseract, else net", &first),
                        ("net, else tesseract", &second),
                    ] {
                        let slot = match p.as_deref() {
                            Some(n) if n == t => 0,
                            Some(_) => 1,
                            None => 2,
                        };
                        tally.entry(k).or_default()[slot] += 1;
                    }
                    if pn[i].as_deref().is_some_and(|n| n != t) {
                        let key = format!("{t} <- net {:?} (tesseract {:?})", net[i], tess[i]);
                        *wrongs.entry(key).or_insert(0) += 1;
                    }
                }
            }
        }
        println!("{boards} boards of {event}, {rows_n} rows; {other} other passes");
        let pct = |n: u32, d: u32| 100.0 * n as f64 / d.max(1) as f64;
        println!(
            "exact as read: tesseract {:.1}%  net {:.1}%",
            pct(exact[0], rows_n),
            pct(exact[1], rows_n)
        );
        println!("placed on the roster (right / another game / nothing):");
        for (k, c) in &tally {
            println!(
                "  {k:22} {:5.1}%  {:5.2}%  {:5.1}%",
                pct(c[0], rows_n),
                pct(c[1], rows_n),
                pct(c[2], rows_n)
            );
        }
        println!(
            "header read as the event: tesseract {:.1}%  net's most confident {:.1}%  any net line {:.1}%",
            pct(head[0], boards),
            pct(head[1], boards),
            pct(head[2], boards)
        );
        let mut w: Vec<_> = wrongs.into_iter().collect();
        w.sort_by_key(|a| std::cmp::Reverse(a.1));
        for (k, n) in w.iter().take(25) {
            println!("  wrong x{n}: {k}");
        }
        let mut o: Vec<_> = others.into_iter().collect();
        o.sort_by_key(|a| std::cmp::Reverse(a.1));
        for (k, n) in o.iter().take(40) {
            println!("  other x{n}: {k}");
        }
    }
}
