//! Frame preprocessing and the tesseract backends. When `[timer] reader =
//! "glyph"` the timer's digits go first to the glyph reader (`glyph.rs`);
//! tesseract reads the frames it declines, and the splits, counter and pane
//! crops.
//!
//! Engines, chosen by `ocr.engine`:
//! - `cli`: invokes the `tesseract` binary per call via stdin/stdout. No
//!   build-time dependencies; ~50-150ms per call, most of it process
//!   startup.
//! - `leptess` (cargo feature `leptess-ocr`): in-process libtesseract, run on
//!   a dedicated OS thread so the FFI handle never has to cross await points.
//!   Faster overall (the startup cost is paid once) and what the production
//!   build uses.
//! - `auto` (the default): `leptess` when compiled in and its language data
//!   loads, else `cli` with a warning.

use anyhow::{bail, Context, Result};
use image::{imageops, GrayImage};
use std::process::Stdio;
use tokio::io::AsyncWriteExt;

use crate::config::OcrCfg;

pub const WHITELIST: &str = "0123456789:.";

#[derive(Debug, Clone)]
pub struct PreprocessCfg {
    pub upscale: u32,
    pub threshold: u8,
    pub invert: bool,
    /// Pick the threshold from the crop itself (Otsu) instead of `threshold`,
    /// which then only bounds it. Different LiveSplit themes render the timer
    /// at different brightnesses, and a fixed value that suits one sits on a
    /// cliff for another.
    pub auto_threshold: bool,
}

impl From<&crate::config::TimerCfg> for PreprocessCfg {
    fn from(t: &crate::config::TimerCfg) -> Self {
        Self {
            upscale: t.upscale,
            threshold: t.threshold,
            invert: t.invert,
            auto_threshold: t.auto_threshold,
        }
    }
}

/// Otsu's threshold: the gray level that best separates the crop's two
/// populations (background and digits), maximizing between-class variance.
/// Returns None when the crop has no second population to separate (blank,
/// or all one shade).
pub fn otsu_threshold(gray: &GrayImage) -> Option<u8> {
    let mut hist = [0u64; 256];
    for p in gray.pixels() {
        hist[p.0[0] as usize] += 1;
    }
    let total: u64 = hist.iter().sum();
    if total == 0 {
        return None;
    }
    let sum_all: u64 = hist.iter().enumerate().map(|(i, &c)| i as u64 * c).sum();
    let (mut w_b, mut sum_b) = (0u64, 0u64);
    let mut best = (0.0f64, 0usize);
    for (t, &count) in hist.iter().enumerate() {
        w_b += count;
        if w_b == 0 {
            continue;
        }
        let w_f = total - w_b;
        if w_f == 0 {
            break;
        }
        sum_b += t as u64 * count;
        let m_b = sum_b as f64 / w_b as f64;
        let m_f = (sum_all - sum_b) as f64 / w_f as f64;
        let between = w_b as f64 * w_f as f64 * (m_b - m_f) * (m_b - m_f);
        if between > best.0 {
            best = (between, t);
        }
    }
    // No spread at all between the two classes: nothing to separate.
    (best.0 > 0.0).then_some(best.1 as u8)
}

/// Upscale, threshold to pure black/white, and orient as dark-text-on-light,
/// which is what tesseract is happiest with.
pub fn preprocess(gray: &GrayImage, cfg: &PreprocessCfg) -> GrayImage {
    let up = cfg.upscale.max(1);
    // The automatic threshold is taken on the source pixels (before the
    // resampler blurs the edges into a third population) and kept within a
    // sane band: a crop with no digits in it would otherwise "separate" noise.
    let threshold = if cfg.auto_threshold {
        otsu_threshold(gray)
            .map(|t| t.clamp(30, 200))
            .unwrap_or(cfg.threshold)
    } else {
        cfg.threshold
    };
    let mut img = if up > 1 {
        imageops::resize(
            gray,
            gray.width() * up,
            gray.height() * up,
            imageops::FilterType::CatmullRom,
        )
    } else {
        gray.clone()
    };
    for px in img.pixels_mut() {
        let lit = px.0[0] > threshold;
        // With invert=true, bright source pixels (digits on a dark LiveSplit
        // background) come out black on white.
        px.0[0] = if lit ^ cfg.invert { 255 } else { 0 };
    }
    img
}

pub fn to_png(img: &GrayImage) -> Result<Vec<u8>> {
    let mut buf = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageLuma8(img.clone())
        .write_to(&mut buf, image::ImageFormat::Png)
        .context("encoding png")?;
    Ok(buf.into_inner())
}

/// One word from a tesseract TSV pass, box in image pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct Word {
    pub x: u32,
    pub y: u32,
    pub w: u32,
    pub h: u32,
    pub conf: f32,
    pub text: String,
}

/// Parse tesseract's TSV output (level 5 rows are words):
/// `level page block par line word left top width height conf text`.
pub fn parse_tsv(tsv: &str) -> Vec<Word> {
    tsv.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split('\t').collect();
            if f.len() < 12 || f[0] != "5" {
                return None;
            }
            let text = f[11].trim();
            if text.is_empty() {
                return None;
            }
            Some(Word {
                x: f[6].parse().ok()?,
                y: f[7].parse().ok()?,
                w: f[8].parse().ok()?,
                h: f[9].parse().ok()?,
                conf: f[10].parse().unwrap_or(-1.0),
                text: text.to_string(),
            })
        })
        .collect()
}

/// Every recognition this process has asked of an `OcrEngine` (timer
/// fallback, probe candidates, board probes, pane, splits and counter
/// passes alike), counted where the engine is called. The session-close
/// line reports the difference over a session. Added 2026-12-16: the
/// review of the Arcathlon probe cost could not say how many tesseract
/// calls a probe frame makes, because nothing counted them, and every
/// proposed cut to the probe was an argument without that number.
static TESSERACT_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The running total of `OcrEngine` recognitions in this process.
pub fn tesseract_calls() -> u64 {
    TESSERACT_CALLS.load(std::sync::atomic::Ordering::Relaxed)
}

fn count_tesseract_call() {
    TESSERACT_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
}

pub enum OcrEngine {
    Cli(CliOcr),
    #[cfg(feature = "leptess-ocr")]
    Leptess(leptess_worker::LeptessWorker),
}

impl OcrEngine {
    pub fn from_config(cfg: &OcrCfg) -> Result<Self> {
        match cfg.engine.as_str() {
            "cli" => Ok(Self::Cli(CliOcr::new(cfg)?)),
            "leptess" => {
                #[cfg(feature = "leptess-ocr")]
                {
                    Ok(Self::Leptess(leptess_worker::LeptessWorker::spawn(cfg)?))
                }
                #[cfg(not(feature = "leptess-ocr"))]
                {
                    bail!(
                        "this binary was built without the `leptess-ocr` feature; \
                         rebuild with `cargo build --features leptess-ocr` or set \
                         ocr.engine = \"cli\""
                    )
                }
            }
            "auto" => {
                // Prefer the in-process engine when compiled in, but a
                // missing tessdata path or library must not take the bot
                // down: fall back to the CLI with a warning.
                #[cfg(feature = "leptess-ocr")]
                {
                    match leptess_worker::LeptessWorker::spawn(cfg) {
                        Ok(w) => Ok(Self::Leptess(w)),
                        Err(e) => {
                            tracing::warn!(
                                "in-process OCR unavailable ({e:#}); falling back to the tesseract CLI"
                            );
                            Ok(Self::Cli(CliOcr::new(cfg)?))
                        }
                    }
                }
                #[cfg(not(feature = "leptess-ocr"))]
                {
                    Ok(Self::Cli(CliOcr::new(cfg)?))
                }
            }
            other => bail!("unknown ocr.engine {other:?}"),
        }
    }

    pub async fn recognize(&mut self, png: &[u8]) -> Result<String> {
        count_tesseract_call();
        match self {
            Self::Cli(c) => c.recognize(png).await,
            #[cfg(feature = "leptess-ocr")]
            Self::Leptess(l) => l.recognize(png).await,
        }
    }

    /// Word boxes for a whole image in page segmentation mode `psm` (see
    /// `CliOcr::recognize_words`). Both engines report them; the in-process
    /// engine through its TSV output.
    pub async fn recognize_words(
        &mut self,
        png: &[u8],
        whitelist: Option<&str>,
        psm: u32,
    ) -> Result<Vec<Word>> {
        count_tesseract_call();
        match self {
            Self::Cli(c) => c.recognize_words(png, whitelist, psm).await,
            #[cfg(feature = "leptess-ocr")]
            Self::Leptess(l) => Ok(parse_tsv(
                &l.recognize_words_tsv(png, whitelist, psm).await?,
            )),
        }
    }

    /// Like `recognize`, plus the bounding box of the recognized text in
    /// image pixels (x, y, w, h) when the engine can report one.
    pub async fn recognize_boxed(
        &mut self,
        png: &[u8],
    ) -> Result<(String, Option<(u32, u32, u32, u32)>)> {
        count_tesseract_call();
        match self {
            Self::Cli(c) => c.recognize_boxed(png).await,
            #[cfg(feature = "leptess-ocr")]
            Self::Leptess(l) => Ok(words_to_line(&parse_tsv(&l.recognize_tsv(png).await?))),
        }
    }
}

/// Union of word boxes; the text is the words joined like tesseract's plain
/// output would be.
pub fn words_to_line(words: &[Word]) -> (String, Option<(u32, u32, u32, u32)>) {
    let text = words
        .iter()
        .map(|w| w.text.as_str())
        .collect::<Vec<_>>()
        .join(" ");
    let x = words.iter().map(|w| w.x).min();
    let y = words.iter().map(|w| w.y).min();
    let right = words.iter().map(|w| w.x + w.w).max();
    let bottom = words.iter().map(|w| w.y + w.h).max();
    let bbox = match (x, y, right, bottom) {
        (Some(x), Some(y), Some(r), Some(b)) => Some((x, y, r - x, b - y)),
        _ => None,
    };
    (text, bbox)
}

pub struct CliOcr {
    cmd: String,
    lang: String,
}

impl CliOcr {
    pub fn new(cfg: &OcrCfg) -> Result<Self> {
        let out = std::process::Command::new(&cfg.tesseract_cmd)
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .with_context(|| {
                format!(
                    "cannot execute {:?} — install tesseract (Gentoo: `emerge app-text/tesseract`) \
                     or build with `--features leptess-ocr`",
                    cfg.tesseract_cmd
                )
            })?;
        if !out.success() {
            bail!("{:?} --version exited with {out}", cfg.tesseract_cmd);
        }
        Ok(Self {
            cmd: cfg.tesseract_cmd.clone(),
            lang: cfg.lang.clone(),
        })
    }

    pub async fn recognize(&self, png: &[u8]) -> Result<String> {
        // A wedged tesseract must not freeze the whole pipeline: bound the
        // call and let kill_on_drop reap the child.
        tokio::time::timeout(
            std::time::Duration::from_secs(15),
            self.recognize_inner(png, false),
        )
        .await
        .map_err(|_| anyhow::anyhow!("tesseract timed out after 15s"))?
        .map(|out| out.trim().to_string())
    }

    /// Single-line read that also returns where the text sits in the image
    /// (TSV output in the same call — no second pass).
    pub async fn recognize_boxed(
        &self,
        png: &[u8],
    ) -> Result<(String, Option<(u32, u32, u32, u32)>)> {
        let tsv = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            self.recognize_inner(png, true),
        )
        .await
        .map_err(|_| anyhow::anyhow!("tesseract timed out after 15s"))??;
        Ok(words_to_line(&parse_tsv(&tsv)))
    }

    /// Word-box pass over a whole image (TSV output) in page segmentation
    /// mode `psm`: 11 (sparse text anywhere) for `locate` and `measure_pane`,
    /// 6 (one uniform block of lines) for the splits column. Every word
    /// tesseract finds, with its bounding box in image pixels; `whitelist`
    /// restricts glyphs.
    pub async fn recognize_words(
        &self,
        png: &[u8],
        whitelist: Option<&str>,
        psm: u32,
    ) -> Result<Vec<Word>> {
        // psm 11 = sparse text anywhere (whole frames / the pane); psm 6 =
        // one uniform block of lines (a column of split times).
        let psm = psm.to_string();
        let mut args: Vec<String> = [
            "stdin", "stdout", "--dpi", "96", "--psm", &psm, "-l", &self.lang,
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        if let Some(w) = whitelist {
            args.push("-c".into());
            args.push(format!("tessedit_char_whitelist={w}"));
        }
        args.push("tsv".into());
        let mut child = tokio::process::Command::new(&self.cmd)
            .args(&args)
            .env("OMP_THREAD_LIMIT", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("spawning tesseract")?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(png).await?;
        drop(stdin);
        let out = tokio::time::timeout(
            std::time::Duration::from_secs(120),
            child.wait_with_output(),
        )
        .await
        .map_err(|_| anyhow::anyhow!("tesseract timed out after 120s"))??;
        if !out.status.success() {
            bail!("tesseract exited with {}", out.status);
        }
        Ok(parse_tsv(&String::from_utf8_lossy(&out.stdout)))
    }

    async fn recognize_inner(&self, png: &[u8], tsv: bool) -> Result<String> {
        let mut cmd = tokio::process::Command::new(&self.cmd);
        cmd.args([
            "stdin",
            "stdout",
            "--dpi",
            "96",
            "--psm",
            "7", // single text line
            "-l",
            &self.lang,
            "-c",
            &format!("tessedit_char_whitelist={WHITELIST}"),
        ]);
        if tsv {
            cmd.arg("tsv");
        }
        let mut child = cmd
            // One thread per call: on small crops OpenMP's fan-out costs more
            // than it saves, and several workers share the cores anyway.
            .env("OMP_THREAD_LIMIT", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .context("spawning tesseract")?;
        let mut stdin = child.stdin.take().expect("piped stdin");
        stdin.write_all(png).await?;
        drop(stdin);
        let out = child.wait_with_output().await?;
        if !out.status.success() {
            bail!("tesseract exited with {}", out.status);
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

#[cfg(feature = "leptess-ocr")]
pub mod leptess_worker {
    //! LepTess holds raw FFI pointers, so instead of arguing with `Send`
    //! bounds we give it its own OS thread and talk to it over channels.

    use anyhow::{anyhow, Result};
    use tokio::sync::{mpsc, oneshot};

    use super::WHITELIST;
    use crate::config::OcrCfg;

    /// One OCR request: the image, which glyphs to allow (None = any), the
    /// page segmentation mode, and whether to return TSV (word boxes) instead
    /// of plain text.
    pub struct Req {
        pub png: Vec<u8>,
        pub whitelist: Option<String>,
        pub psm: u32,
        pub tsv: bool,
    }

    type Job = (Req, oneshot::Sender<Result<String>>);

    pub struct LeptessWorker {
        tx: mpsc::Sender<Job>,
    }

    impl LeptessWorker {
        pub fn spawn(cfg: &OcrCfg) -> Result<Self> {
            let (tx, mut rx) = mpsc::channel::<Job>(2);
            let datapath = cfg.tessdata_path.clone();
            let lang = cfg.lang.clone();
            let (init_tx, init_rx) = std::sync::mpsc::channel::<Result<()>>();
            std::thread::Builder::new()
                .name("leptess-ocr".into())
                .spawn(move || {
                    let mut lt = match init(datapath.as_deref(), &lang) {
                        Ok(lt) => {
                            let _ = init_tx.send(Ok(()));
                            lt
                        }
                        Err(e) => {
                            let _ = init_tx.send(Err(e));
                            return;
                        }
                    };
                    let mut state = (String::new(), 0u32);
                    while let Some((req, reply)) = rx.blocking_recv() {
                        let res = recognize_one(&mut lt, &mut state, &req);
                        let _ = reply.send(res);
                    }
                })
                .expect("spawning ocr thread");
            init_rx
                .recv()
                .map_err(|_| anyhow!("leptess init thread died"))??;
            Ok(Self { tx })
        }

        async fn request(&mut self, req: Req) -> Result<String> {
            let (otx, orx) = oneshot::channel();
            self.tx
                .send((req, otx))
                .await
                .map_err(|_| anyhow!("leptess worker is gone"))?;
            orx.await
                .map_err(|_| anyhow!("leptess worker dropped the job"))?
        }

        /// Single-line digits read (the timer and its kin).
        pub async fn recognize(&mut self, png: &[u8]) -> Result<String> {
            self.request(Req {
                png: png.to_vec(),
                whitelist: Some(WHITELIST.to_string()),
                psm: 7,
                tsv: false,
            })
            .await
        }

        /// Single-line digits read with word boxes (TSV).
        pub async fn recognize_tsv(&mut self, png: &[u8]) -> Result<String> {
            self.request(Req {
                png: png.to_vec(),
                whitelist: Some(WHITELIST.to_string()),
                psm: 7,
                tsv: true,
            })
            .await
        }

        /// Word boxes for a whole crop in the given segmentation mode.
        pub async fn recognize_words_tsv(
            &mut self,
            png: &[u8],
            whitelist: Option<&str>,
            psm: u32,
        ) -> Result<String> {
            self.request(Req {
                png: png.to_vec(),
                whitelist: whitelist.map(str::to_string),
                psm,
                tsv: true,
            })
            .await
        }
    }

    fn init(datapath: Option<&str>, lang: &str) -> Result<leptess::LepTess> {
        let mut lt = leptess::LepTess::new(datapath, lang)
            .map_err(|e| anyhow!("initializing tesseract: {e}"))?;
        lt.set_variable(leptess::Variable::TesseditCharWhitelist, WHITELIST)
            .map_err(|e| anyhow!("setting whitelist: {e}"))?;
        lt.set_variable(leptess::Variable::TesseditPagesegMode, "7")
            .map_err(|e| anyhow!("setting psm: {e}"))?;
        // libtesseract chats on stderr ("Detected 3 diacritics", leptonica
        // warnings on tiny crops) at every other frame; that is noise in the
        // bot's log, not diagnostics. Send it to the void. Best effort: an
        // engine build without the variable just stays chatty.
        let _ = lt.set_variable(leptess::Variable::DebugFile, "/dev/null");
        Ok(lt)
    }

    /// Run one request; `state` remembers the whitelist/psm currently set so
    /// they are only re-applied when a request differs (variables persist
    /// across images on one engine).
    fn recognize_one(
        lt: &mut leptess::LepTess,
        state: &mut (String, u32),
        req: &Req,
    ) -> Result<String> {
        let wl = req.whitelist.clone().unwrap_or_default();
        if state.0 != wl {
            lt.set_variable(leptess::Variable::TesseditCharWhitelist, &wl)
                .map_err(|e| anyhow!("setting whitelist: {e}"))?;
            state.0 = wl;
        }
        if state.1 != req.psm {
            lt.set_variable(leptess::Variable::TesseditPagesegMode, &req.psm.to_string())
                .map_err(|e| anyhow!("setting psm: {e}"))?;
            state.1 = req.psm;
        }
        lt.set_image_from_mem(&req.png)
            .map_err(|e| anyhow!("loading image: {e}"))?;
        lt.set_source_resolution(96);
        if req.tsv {
            lt.get_tsv_text(0).map_err(|e| anyhow!("ocr tsv: {e}"))
        } else {
            lt.get_utf8_text().map_err(|e| anyhow!("ocr: {e}"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::Luma;

    #[test]
    fn threshold_and_invert() {
        let mut img = GrayImage::new(2, 2);
        img.put_pixel(0, 0, Luma([0]));
        img.put_pixel(1, 0, Luma([255]));
        img.put_pixel(0, 1, Luma([100]));
        img.put_pixel(1, 1, Luma([200]));
        let cfg = PreprocessCfg {
            upscale: 1,
            threshold: 140,
            invert: true,
            auto_threshold: false,
        };
        let out = preprocess(&img, &cfg);
        // Bright pixels (digits) -> black; dark background -> white.
        assert_eq!(out.get_pixel(0, 0).0[0], 255);
        assert_eq!(out.get_pixel(1, 0).0[0], 0);
        assert_eq!(out.get_pixel(0, 1).0[0], 255);
        assert_eq!(out.get_pixel(1, 1).0[0], 0);

        let cfg = PreprocessCfg {
            invert: false,
            ..cfg
        };
        let out = preprocess(&img, &cfg);
        assert_eq!(out.get_pixel(0, 0).0[0], 0);
        assert_eq!(out.get_pixel(1, 0).0[0], 255);
    }

    #[test]
    fn upscale_multiplies_dimensions() {
        let img = GrayImage::new(10, 4);
        let cfg = PreprocessCfg {
            upscale: 4,
            threshold: 128,
            invert: true,
            auto_threshold: false,
        };
        let out = preprocess(&img, &cfg);
        assert_eq!((out.width(), out.height()), (40, 16));
    }

    #[test]
    fn png_roundtrip() {
        let img = GrayImage::new(8, 8);
        let png = to_png(&img).unwrap();
        let back = image::load_from_memory(&png).unwrap();
        assert_eq!((back.width(), back.height()), (8, 8));
    }

    #[test]
    fn tsv_words_and_line_box() {
        let tsv = "level\tpage_num\tblock_num\tpar_num\tline_num\tword_num\tleft\ttop\twidth\theight\tconf\ttext\n\
                   1\t1\t0\t0\t0\t0\t0\t0\t1560\t400\t-1\t\n\
                   4\t1\t1\t1\t1\t0\t600\t80\t900\t300\t-1\t\n\
                   5\t1\t1\t1\t1\t1\t600\t80\t700\t300\t96.5\t1:41\n\
                   5\t1\t1\t1\t1\t2\t1320\t150\t180\t230\t91.0\t.26\n\
                   5\t1\t1\t1\t1\t3\t1500\t80\t10\t300\t0\t\n";
        let words = parse_tsv(tsv);
        assert_eq!(words.len(), 2, "only level-5 rows with text");
        assert_eq!(words[0].text, "1:41");
        assert_eq!(
            (words[1].x, words[1].y, words[1].w, words[1].h),
            (1320, 150, 180, 230)
        );
        let (text, bbox) = words_to_line(&words);
        assert_eq!(text, "1:41 .26");
        assert_eq!(bbox, Some((600, 80, 900, 300)));
        assert_eq!(words_to_line(&[]), (String::new(), None));
    }
}

#[cfg(test)]
mod otsu_tests {
    use super::*;

    #[test]
    fn otsu_splits_two_populations_and_declines_a_flat_crop() {
        // Dark background (~40) with bright digits (~180): the threshold
        // lands between the two populations, wherever exactly they sit.
        let mut img = GrayImage::from_pixel(100, 40, image::Luma([40]));
        for y in 10..30 {
            for x in 20..60 {
                img.put_pixel(x, y, image::Luma([180]));
            }
        }
        let t = otsu_threshold(&img).unwrap();
        assert!(
            (40..180).contains(&t),
            "threshold {t} should fall between the populations"
        );
        // Dimmer digits (a different theme): the threshold follows them down.
        let mut dim = GrayImage::from_pixel(100, 40, image::Luma([20]));
        for y in 10..30 {
            for x in 20..60 {
                dim.put_pixel(x, y, image::Luma([90]));
            }
        }
        let t2 = otsu_threshold(&dim).unwrap();
        assert!((20..90).contains(&t2) && t2 < t, "dim digits: {t2} vs {t}");
        // Nothing to separate.
        assert_eq!(
            otsu_threshold(&GrayImage::from_pixel(50, 20, image::Luma([77]))),
            None
        );
        // preprocess with auto_threshold reads dim digits that a fixed 140
        // would erase entirely.
        let auto = PreprocessCfg {
            upscale: 1,
            threshold: 140,
            invert: true,
            auto_threshold: true,
        };
        let fixed = PreprocessCfg {
            upscale: 1,
            threshold: 140,
            invert: true,
            auto_threshold: false,
        };
        let ink = |img: &GrayImage| img.pixels().filter(|p| p.0[0] == 0).count();
        assert_eq!(
            ink(&preprocess(&dim, &fixed)),
            0,
            "fixed 140 sees no digits"
        );
        assert_eq!(
            ink(&preprocess(&dim, &auto)),
            40 * 20,
            "auto finds the digit block"
        );
    }
}
