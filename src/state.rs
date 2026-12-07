//! Run-state machine: consumes one timer observation per captured frame and
//! emits run lifecycle events.
//!
//! ```text
//! IDLE    -> RUNNING   timer above start_epsilon_ms and advancing with the
//!                      wall clock for start_confirmations readings (also
//!                      when joining a run already in progress)
//! RUNNING -> IDLE      via Finished  timer legible but frozen for
//!                                    stall_confirmations readings, at or
//!                                    above min_final_ms, and still so
//!                                    finish_hold_ms later (zero by then
//!                                    is a reset, the clock's value the
//!                                    run going on)
//!                      via Reset:
//!                        TooShort    frozen like a finish, but below
//!                                    min_final_ms (a stall, a pause, the
//!                                    pre-start "-5.00" read as 5.00)
//!                        Zeroed      reset_confirmations readings under
//!                                    reset_epsilon_ms, or frozen at the
//!                                    pre-start offset while the run was
//!                                    well past it
//!                        Disappeared OCR failed for illegible_reset_count
//!                                    frames while frames kept arriving
//!                                    (timer removed / runner quit)
//!                        Desync      desync_confirmations rejected readings
//!                                    in a row agree with each other: we
//!                                    missed a reset; the old run is closed
//!                                    and a new one Started on the new
//!                                    timeline
//!                                    (not when the new timeline would
//!                                    have begun before the last good
//!                                    reading: that is a lost leading
//!                                    digit, see IMPOSSIBLE_RESTART_MAX_MS)
//! RUNNING -> RUNNING   Resynced: the same self-consistent evidence, but on
//!                      mid-run values (at or above desync_restart_max_ms
//!                      and not under half the run's last good time): the
//!                      stream clock slipped; same run, new anchor
//! ```
//!
//! Two kinds of rejected reading never count as desync evidence: one
//! confusable glyph away from the expected value (`glyph_confusion`), and
//! the expected value with its leading digits dropped (`truncated_read`),
//! set aside for at most two consecutive frames and only when no reading
//! under six seconds has been seen in the last fifteen seconds; a real
//! restart always shows one.
//!
//! All timestamps are milliseconds on a monotonic clock supplied by the
//! caller, which keeps the machine fully deterministic for tests. Validation
//! of "did the timer advance by roughly the frame interval" is done against
//! *elapsed wall time*, not an assumed interval, so the machine self-heals
//! across stream drops and ad breaks: when frames resume, the timer has
//! advanced by exactly as much as the wall clock and the reading is accepted.

use serde::Deserialize;

use crate::sanity::Smoother;

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TrackerConfig {
    /// Timer values at or below this count as "at zero".
    pub start_epsilon_ms: i64,
    /// Consecutive advancing readings required to declare a run started.
    pub start_confirmations: usize,
    /// Minimum forward progress between two readings to count as advancing.
    pub min_advance_ms: i64,
    /// How far (delta vs elapsed wall time) two readings may disagree and
    /// still count as consistent advancement.
    pub advance_slack_ms: i64,
    /// Readings within this of the previous value count as "not advancing".
    pub stall_tolerance_ms: i64,
    /// Consecutive non-advancing (legible) readings to declare a finish.
    pub stall_confirmations: usize,
    /// Readings below this count as "returned to zero" while running.
    pub reset_epsilon_ms: i64,
    /// Consecutive near-zero readings required to declare a reset.
    pub reset_confirmations: usize,
    /// Consecutive illegible frames (stream still live!) to declare the timer
    /// gone and the run dead. Frames, not seconds: 180 is three minutes at
    /// 1 fps and 90 s at the live config's 2 fps. Keep it generous: mid-roll
    /// ads can blank the feed for a couple of minutes.
    pub illegible_reset_count: usize,
    /// Readings deviating from the expected value by more than this are
    /// misreads (unless near zero) and are skipped.
    pub max_jump_ms: i64,
    /// This many consecutive skipped-but-self-consistent readings trigger a
    /// desync re-sync (missed reset, timer edited, etc.).
    pub desync_confirmations: usize,
    /// A desync that re-syncs onto a timer BELOW this, or below half the
    /// run's last good time (a restart during an unreadable gap), is a real
    /// reset-and-restart (Reset+Started). Otherwise the readings are mid-run
    /// values — stream time slipped (CDN rewind, dropout) — so the tracker
    /// re-anchors silently and the same run continues.
    pub desync_restart_max_ms: i64,
    /// Readings kept for the smoothed "current time" estimate.
    pub smoothing_window: usize,
    /// A frozen timer below this is a reset, not a finish. Guards against
    /// e.g. LiveSplit's negative pre-start offset ("-5.00") being OCR'd as a
    /// constant "5.00" right after an early reset. Set to a bit under the
    /// fastest plausible completed run.
    pub min_final_ms: i64,
    /// LiveSplit's pre-start offset as it reads once the sign is lost
    /// ("-5.00" -> 5000). While a run is well past it, a reading at this
    /// value that is also frozen (unchanged from the previous frame, both
    /// within stall_tolerance_ms) is the reset screen, not a timer value.
    /// 0 disables.
    pub prestart_offset_ms: i64,
    /// How long a timer frozen at or above `min_final_ms` is watched before
    /// it is called a finish. The freeze alone is not one: a run abandoned
    /// mid-way stops for three seconds and goes to 0.00 (Gargoyle's Quest II
    /// on 2026-11-06, "finished 20:30.87" in split 3 of 7, filed as his
    /// best), and a video that hangs for five seconds comes back with the
    /// timer where the clock says it should be (the same game the day
    /// before: a finish at 1:17:38 and the last 24 seconds as a second
    /// row). Over 821 finishes on record the timer of a real one stood for
    /// nine seconds or more before the reset; of the 22 that stood under
    /// ten, every one was gone within 4.5. So the verdict waits this long
    /// past `stall_confirmations`: zero in that time is a reset at the
    /// frozen value, the clock's own value is the run going on, and
    /// anything else is the finish it looked like. 0 calls it at once.
    pub finish_hold_ms: i64,
}

impl Default for TrackerConfig {
    fn default() -> Self {
        Self {
            start_epsilon_ms: 500,
            start_confirmations: 3,
            min_advance_ms: 100,
            advance_slack_ms: 2000,
            stall_tolerance_ms: 150,
            stall_confirmations: 5,
            reset_epsilon_ms: 1500,
            reset_confirmations: 2,
            illegible_reset_count: 180,
            max_jump_ms: 5000,
            desync_confirmations: 3,
            desync_restart_max_ms: 90_000,
            smoothing_window: 5,
            min_final_ms: 60_000,
            prestart_offset_ms: 5_000,
            finish_hold_ms: 4_000,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Obs {
    /// A parsed timer reading, in milliseconds.
    Time(i64),
    /// OCR produced nothing parseable for this frame.
    Illegible,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResetReason {
    Zeroed,
    Disappeared,
    Desync,
    /// Timer froze below min_final_ms — too short to be a real finish.
    TooShort,
    /// A foreign run's timer froze and the pane, read once more while it
    /// stood, showed no split row at that value: the runner paused or
    /// stopped without finishing. Decided in app.rs, never by the state
    /// machine, which cannot see the rows.
    Paused,
}

impl ResetReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            ResetReason::Zeroed => "zeroed",
            ResetReason::Disappeared => "disappeared",
            ResetReason::Desync => "desync",
            ResetReason::TooShort => "tooshort",
            ResetReason::Paused => "paused",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// A run is underway; `timer_ms` is the current timer value, so the real
    /// start instant is `now - timer_ms` (also correct when we join mid-run).
    Started {
        timer_ms: i64,
    },
    Finished {
        final_ms: i64,
    },
    Reset {
        last_ms: i64,
        reason: ResetReason,
    },
    /// Stream time slipped (CDN rewind, dropout) and the tracker re-anchored
    /// onto the same run's new apparent timeline. Informational — no run
    /// starts or ends.
    Resynced {
        from_ms: i64,
        to_ms: i64,
    },
}

enum Phase {
    Idle {
        /// Consecutive advancing (wall_ms, timer_ms) candidates.
        chain: Vec<(i64, i64)>,
    },
    Running(Box<Run>),
}

struct Run {
    last_good_at: i64,
    last_good_ms: i64,
    /// Last accepted value; repeats of it feed finish detection.
    streak_value: i64,
    streak_repeats: usize,
    zeroish: usize,
    illegible: usize,
    /// Rejected readings; a self-consistent row of them means WE are the ones
    /// who are wrong (missed reset) and we re-sync.
    suspects: Vec<(i64, i64)>,
    smoother: Smoother,
    /// The previous raw reading, accepted or not: the pre-start offset is
    /// recognised by being frozen, a run at 0:05 by moving on to 0:06.
    last_raw: i64,
    /// When a reading under six seconds was last seen. A genuine restart
    /// always passes through one (the -5.00 countdown, the zero); a chain of
    /// small values with none in the last fifteen seconds is the current
    /// timer with its leading digits lost, not a new run.
    last_low_at: i64,
    /// Consecutive readings set aside as truncated. The OCR gets the leading
    /// digits back within a frame or two; a real new run that happened to
    /// start at the same phase would keep matching forever, so after two the
    /// readings go back through the normal desync logic — a quick restart
    /// still gets its run, two frames later.
    truncated_streak: u32,
    /// The value the run was first seen at, and when. A run picked up at ten
    /// minutes or more may be standing on a prepended digit (see
    /// [`prefixed_read`]): when that digit drops, the TRUE readings are the
    /// ones that look like a lost leading digit, and must be believed. For
    /// as long as a prepended digit is believed at all ([`PREFIXED_MAX_MS`]):
    /// a run that has held its ten minutes for longer than that is standing
    /// on a timer, not on a phantom "1".
    joined_ms: i64,
    joined_at: i64,
    /// The last good reading before the timer showed the pre-start offset
    /// while this run was still young. A run that dies in its first seconds
    /// and is restarted shows "-5.00" (read as 5.00) and then the countdown,
    /// which a young run cannot tell from its own timer passing 5 seconds
    /// until the next reading goes DOWN; when it does, this is where the run
    /// really died, not the 5.00.
    before_offset_ms: Option<i64>,
    /// A freeze that looks like a finish, being watched: when the freeze
    /// was confirmed and the value it stands at (`finish_hold_ms`).
    stopped: Option<(i64, i64)>,
    /// Readings in a row that stand still a fraction under the last
    /// accepted one (step 2b of `observe_running`).
    under: usize,
    /// Set once the timer has been seen to pass an hour on a pane that
    /// shows no hours digit (see [`Run::hour_carried`]).
    hour_carry: bool,
}

/// Is `v` the expected reading with its leading digits dropped? "1:56.71"
/// read as "6.71" or "56.71" keeps the low-order digits exactly, so `v`
/// equals the expected value modulo ten seconds or modulo one minute.
fn truncated_read(expected: i64, v: i64) -> bool {
    expected > v && ((v - expected % 60_000).abs() <= 300 || (v - expected % 10_000).abs() <= 300)
}

/// Is `v` the expected reading with what stands ahead of its minutes digit
/// outside the crop? "13:30" read as "3:30", "1:12:57" as "12:57" or
/// "2:57": short of the clock by a whole multiple of ten minutes, to within
/// `slack`. Another timer coming into the crop (the game's own, on a pane
/// that also shows the event's total) is short by whatever it is short by:
/// on an August marathon window a crop on a 1:12:57 total came to show a
/// 7:05 one, 1:05:52 behind.
fn lost_leading_digit(expected: i64, v: i64, slack: i64) -> bool {
    let short = expected - v;
    let k = (short + 300_000) / 600_000;
    k >= 1 && (short - k * 600_000).abs() <= slack
}

/// A reading that is the expected value with a digit PREPENDED: "0:38"
/// shown as "10:38", "1:04" as "11:04". The dual of [`truncated_read`].
///
/// This is a display artefact, not a desync, and LiveSplit really does it:
/// on 2026-09-10 his Monster Party timer showed value+10:00 in twenty-second
/// bursts, then dropped back — the crop for the frame after "0:37.85" reads
/// "10:38.35" in the same font, right-aligned, one glyph wider (see
/// docs/detection.md). Three such readings agree with each other and sit
/// ten minutes ahead of the clock, which is exactly what the desync branch
/// takes for a stream slip, so it re-anchored onto the phantom and every
/// true reading afterwards looked like a restart: two resets carrying an
/// eleven-minute "how far he got" and a 32:36 finish for a 22:37 run.
///
/// A prepended digit lands in the tens-of-minutes place under ten minutes
/// and in the hours place from ten to sixty, so the offset is a whole
/// multiple of 10:00 or 1:00:00 to within a frame. A CDN slip of exactly
/// that, to the second, is not a thing that happens.
fn prefixed_read(expected: i64, v: i64) -> bool {
    let over = v - expected;
    if over <= 0 {
        return false;
    }
    let place = if expected < 600_000 {
        600_000
    } else {
        3_600_000
    };
    let d = (over + place / 2) / place;
    (1..=9).contains(&d) && (over - d * place).abs() <= 1_500
}

/// How long the tracker keeps skipping prefixed readings before it lets the
/// desync logic have them after all. A burst measured twenty seconds; three
/// minutes without a single accepted reading is no longer a burst, and at
/// that point a value the clock really did jump to should win.
const PREFIXED_MAX_MS: i64 = 180_000;

/// How long a chain of small readings that could not have been reached since
/// the last good one is refused as a restart (see the desync branch). On
/// 2026-11-30 a re-probe put the crop 57 px right of the timer for nine
/// seconds, the "1" of "10:16" fell outside it, and "0:16.64, 0:17.14, ..."
/// closed a run seven seconds after its last good reading at 10:11 and
/// opened one already sixteen seconds old: a 12:14.8 finish recorded as a
/// reset at 10:16 and a phantom 2:14. Bounded like the prefixed burst: a
/// frame clock that is itself wrong (a live stream that skipped ahead) must
/// not hold a real new run off for ever.
const IMPOSSIBLE_RESTART_MAX_MS: i64 = 180_000;

/// How far under the last accepted reading a timer may stand and be taken
/// for stopped at the true value: a misread of the tenths or the last
/// second, not another time.
const UNDER_MAX_MS: i64 = 2_000;

/// Under this, what a stopped timer gives way to is the reset screen (zero,
/// or the negative offset the splits start at, read without its sign).
const RESET_SCREEN_MAX_MS: i64 = 10_000;

impl Run {
    fn seed(t: i64, v: i64, cfg: &TrackerConfig) -> Self {
        let mut smoother = Smoother::new(cfg.smoothing_window);
        smoother.push(t, v);
        Self {
            last_good_at: t,
            last_good_ms: v,
            streak_value: v,
            streak_repeats: 0,
            zeroish: 0,
            illegible: 0,
            suspects: Vec::new(),
            smoother,
            last_raw: v,
            // The run last read near zero when it started, `v` ago — also
            // right for a run joined mid-way, whose start we never saw.
            last_low_at: t - v,
            truncated_streak: 0,
            joined_ms: v,
            joined_at: t,
            before_offset_ms: None,
            hour_carry: false,
            stopped: None,
            under: 0,
        }
    }

    /// The reading with the hours a narrow pane cannot show put back. A
    /// pane sized for "59:59.77" has no room for "1:00:00.27": the hours
    /// digit falls outside the crop and the timer reads "00:00.27", which
    /// was filed as a reset at 59:59 and a new run, and the finish as a
    /// time an hour short (Gargoyle's Quest II on 2026-11-05: a 1:18:02
    /// filed as a reset at 59:59.77 and an 18:02.69 finish, far under his
    /// best of 36:42). The carry is taken up only at the crossing itself:
    /// the last good reading within ten seconds under a whole hour, and
    /// the new one where the clock should be, less whole hours, to within
    /// a second and a half. A reset there with a new run started in step
    /// with the old one to that margin is not a thing that happens. Once
    /// taken up it holds for the run: every later reading that does not
    /// fit as read is tried with the hours added, against the clock and
    /// against the frozen value of a finish. A reading that fits as read
    /// (a pane that does show the hours) is left alone.
    fn hour_carried(&mut self, expected: i64, v: i64, cfg: &TrackerConfig) -> i64 {
        const HOUR: i64 = 3_600_000;
        if (v - expected).abs() <= cfg.max_jump_ms
            || (v - self.streak_value).abs() <= cfg.stall_tolerance_ms
        {
            return v;
        }
        let to_hour = HOUR - self.last_good_ms.rem_euclid(HOUR);
        let crossing = self.last_good_ms >= HOUR - 10_000
            && to_hour <= 10_000
            && expected >= self.last_good_ms + to_hour - 1_500;
        if !self.hour_carry && !crossing {
            return v;
        }
        let hours = (expected - v + HOUR / 2).div_euclid(HOUR);
        let slack = if self.hour_carry {
            cfg.max_jump_ms
        } else {
            1_500
        };
        if hours >= 1 && (v + hours * HOUR - expected).abs() <= slack {
            self.hour_carry = true;
            return v + hours * HOUR;
        }
        if self.hour_carry {
            let hours = (self.streak_value - v + HOUR / 2).div_euclid(HOUR);
            if hours >= 1 && (v + hours * HOUR - self.streak_value).abs() <= cfg.stall_tolerance_ms
            {
                return v + hours * HOUR;
            }
        }
        v
    }

    /// Where the run really stood when it ended: a run that died in its
    /// first seconds and was restarted last "read" the pre-start offset (5.00
    /// for "-5.00"), which is the reset screen, not a time.
    fn death_ms(&self, cfg: &TrackerConfig, at: i64) -> i64 {
        match self.before_offset_ms {
            Some(b) if (at - cfg.prestart_offset_ms).abs() <= cfg.stall_tolerance_ms => b,
            _ => at,
        }
    }
}

pub struct Tracker {
    cfg: TrackerConfig,
    phase: Phase,
}

impl Tracker {
    pub fn new(cfg: TrackerConfig) -> Self {
        Self {
            cfg,
            phase: Phase::Idle { chain: Vec::new() },
        }
    }

    pub fn phase_name(&self) -> &'static str {
        match self.phase {
            Phase::Idle { .. } => "IDLE",
            Phase::Running(_) => "RUNNING",
        }
    }

    /// Best current estimate of the on-screen timer, projected to `now_ms`.
    /// NOTE: this keeps projecting through unreadable stretches by design —
    /// pair it with `accepted_age_ms` to tell a live value from a stale one.
    pub fn smoothed_now(&self, now_ms: i64) -> Option<i64> {
        match &self.phase {
            Phase::Running(run) => run.smoother.current(now_ms),
            Phase::Idle { .. } => None,
        }
    }

    /// How long ago the last reading was actually accepted (ms). Large values
    /// mean `smoothed_now` is a projection, not an observation.
    pub fn accepted_age_ms(&self, now_ms: i64) -> Option<i64> {
        match &self.phase {
            Phase::Running(run) => Some(now_ms - run.last_good_at),
            Phase::Idle { .. } => None,
        }
    }

    pub fn observe(&mut self, t: i64, obs: Obs) -> Vec<Event> {
        let mut events = Vec::new();
        let phase = std::mem::replace(&mut self.phase, Phase::Idle { chain: Vec::new() });
        self.phase = match phase {
            Phase::Idle { chain } => self.observe_idle(t, obs, chain, &mut events),
            Phase::Running(run) => self.observe_running(t, obs, run, &mut events),
        };
        events
    }

    fn observe_idle(
        &self,
        t: i64,
        obs: Obs,
        mut chain: Vec<(i64, i64)>,
        events: &mut Vec<Event>,
    ) -> Phase {
        let cfg = &self.cfg;
        match obs {
            Obs::Illegible => chain.clear(),
            Obs::Time(v) if v <= cfg.start_epsilon_ms => chain.clear(),
            Obs::Time(v) => {
                let extends = match chain.last() {
                    None => true,
                    Some(&(lt, lv)) => {
                        let delta = v - lv;
                        let elapsed = t - lt;
                        delta >= cfg.min_advance_ms
                            && (delta - elapsed).abs() <= cfg.advance_slack_ms
                    }
                };
                if !extends {
                    chain.clear();
                }
                chain.push((t, v));
                if chain.len() >= cfg.start_confirmations {
                    events.push(Event::Started { timer_ms: v });
                    return Phase::Running(Box::new(Run::seed(t, v, cfg)));
                }
            }
        }
        Phase::Idle { chain }
    }

    fn observe_running(
        &self,
        t: i64,
        obs: Obs,
        mut run: Box<Run>,
        events: &mut Vec<Event>,
    ) -> Phase {
        let cfg = &self.cfg;
        let v = match obs {
            Obs::Illegible => {
                if let Some((at, final_ms)) = run.stopped {
                    if t - at >= cfg.finish_hold_ms {
                        events.push(Event::Finished { final_ms });
                        return Phase::Idle { chain: Vec::new() };
                    }
                }
                run.illegible += 1;
                if run.illegible >= cfg.illegible_reset_count {
                    events.push(Event::Reset {
                        last_ms: run.last_good_ms,
                        reason: ResetReason::Disappeared,
                    });
                    return Phase::Idle { chain: Vec::new() };
                }
                return Phase::Running(run);
            }
            Obs::Time(v) => v,
        };
        run.illegible = 0;
        let last_raw = run.last_raw;
        run.last_raw = v;
        let expected = run.last_good_ms + (t - run.last_good_at);
        let v = run.hour_carried(expected, v, cfg);
        // A low reading — unless it is the running timer with its leading
        // digits lost, which is low only in appearance and must not count as
        // the countdown that would vouch for the next such fragment.
        if v < 6_000 && !truncated_read(expected, v) {
            run.last_low_at = t;
        }

        // 0. The pre-start countdown of the NEXT attempt, on a run that died
        //    in its first seconds: LiveSplit shows "-5.00", read as a bare
        //    5.00, then counts DOWN. A young run's own timer passes 5.00 too,
        //    so a reading at the offset is held rather than accepted, and
        //    the next reading decides: down means countdown (reset evidence,
        //    and the run died at the reading before the offset), up means
        //    the run goes on. Without this the countdown's 5.00 was accepted
        //    as a time, deaths under ten seconds were recorded at 5.0, and
        //    the attempt counter — already bumped for the new attempt — was
        //    read for the dying run.
        let young = run.last_good_ms < cfg.prestart_offset_ms + 5_000;
        let at_offset = cfg.prestart_offset_ms > 0
            && (v - cfg.prestart_offset_ms).abs() <= cfg.stall_tolerance_ms;
        let counting_down = cfg.prestart_offset_ms > 0
            && v < cfg.prestart_offset_ms
            && v > cfg.reset_epsilon_ms
            && last_raw <= cfg.prestart_offset_ms + cfg.stall_tolerance_ms
            && last_raw - v >= cfg.stall_tolerance_ms
            && run.before_offset_ms.is_some();
        if young && counting_down {
            run.zeroish += 1;
            run.suspects.clear();
            if run.zeroish >= cfg.reset_confirmations {
                events.push(Event::Reset {
                    last_ms: run.before_offset_ms.unwrap_or(run.last_good_ms),
                    reason: ResetReason::Zeroed,
                });
                return Phase::Idle { chain: Vec::new() };
            }
            return Phase::Running(run);
        }
        if young && at_offset && run.before_offset_ms.is_none() {
            // Held: neither accepted nor rejected. Repeats of it still count
            // toward a frozen timer below (a run parked on the reset screen
            // ends as TooShort, at the time it really died).
            run.before_offset_ms = Some(run.last_good_ms);
            run.streak_value = v;
            run.streak_repeats = 0;
            return Phase::Running(run);
        }
        if run.before_offset_ms.is_some() && v > cfg.prestart_offset_ms + cfg.stall_tolerance_ms {
            // The run went on past the offset after all.
            run.before_offset_ms = None;
        }

        // 1. Same value as last accepted reading: the timer is not advancing.
        //    Checked before the expected-window test, because a frozen timer
        //    drifts ever further from the wall-clock expectation.
        if (v - run.streak_value).abs() <= cfg.stall_tolerance_ms {
            run.streak_repeats += 1;
            run.zeroish = 0;
            run.suspects.clear();
            if run.streak_repeats >= cfg.stall_confirmations {
                if run.streak_value < cfg.min_final_ms {
                    events.push(Event::Reset {
                        last_ms: run.death_ms(cfg, run.streak_value),
                        reason: ResetReason::TooShort,
                    });
                } else {
                    // Watched, not called: see `finish_hold_ms`.
                    let (at, final_ms) = *run.stopped.get_or_insert((t, run.streak_value));
                    if t - at < cfg.finish_hold_ms {
                        return Phase::Running(run);
                    }
                    events.push(Event::Finished { final_ms });
                }
                return Phase::Idle { chain: Vec::new() };
            }
            return Phase::Running(run);
        }

        // 2. Advancing consistently with elapsed wall time: a good reading.
        let monotonic = v + cfg.stall_tolerance_ms >= run.last_good_ms;
        if monotonic && (v - expected).abs() <= cfg.max_jump_ms {
            run.last_good_at = t;
            run.last_good_ms = v;
            run.streak_value = v;
            run.streak_repeats = 0;
            run.zeroish = 0;
            run.suspects.clear();
            run.truncated_streak = 0;
            run.stopped = None;
            run.under = 0;
            run.smoother.push(t, v);
            return Phase::Running(run);
        }

        // 2b. Standing still a fraction UNDER the last accepted reading. That
        //     reading was a misread of its last digits, and the timer has
        //     stopped at the true value: neither the same as the baseline
        //     (step 1) nor at or past it (step 2), so until this it was a
        //     misread for as long as it stood, and the run went on to be
        //     closed as a reset when the pane changed. His Flintstones best
        //     of 2026-10-21: "17:37.91" read one frame before the timer
        //     stopped at 17:37.69, where it stood for 143 seconds. Enough
        //     of them and the value is the baseline, and the stall counts
        //     from where it began.
        //
        //     The same for a timer that stopped while it could not be read
        //     and is legible again standing short of the clock: at or past
        //     the baseline, so not under it, and too far behind the clock
        //     for step 2. New Ghostbusters II, 2026-10-28: unread from
        //     25:50.87, read again twenty seconds later at 25:52.81, where
        //     it had stopped and stood for four minutes. His best, filed as
        //     a reset at 25:50.
        let below = run.last_good_ms - v;
        let under = below > cfg.stall_tolerance_ms && below <= UNDER_MAX_MS;
        let short = below <= cfg.stall_tolerance_ms && expected - v > cfg.max_jump_ms;
        if (under || short)
            && v >= cfg.reset_epsilon_ms
            && (v - last_raw).abs() <= cfg.stall_tolerance_ms
        {
            run.under += 1;
            if run.under >= cfg.stall_confirmations {
                run.last_good_ms = v;
                run.streak_value = v;
                run.streak_repeats = run.under;
                run.under = 0;
                run.suspects.clear();
            }
            return Phase::Running(run);
        }
        run.under = 0;

        // 3. Timer back at ~zero: the runner reset. LiveSplit's pre-start
        //    offset ("-5.00", read as a bare 5.00) counts too when the run
        //    was well past it: it is the reset screen, not a timer value.
        let prestart = cfg.prestart_offset_ms > 0
            && (v - cfg.prestart_offset_ms).abs() <= cfg.stall_tolerance_ms
            && (v - last_raw).abs() <= cfg.stall_tolerance_ms
            && run.last_good_ms > cfg.prestart_offset_ms + 5_000;
        // A stopped timer under watch that gives way to a few seconds is the
        // reset screen whatever offset the splits start at: LiveSplit
        // stands at "-2.34" for one game and "-1.30" for another, neither
        // zero nor the configured offset, and the watch ran out on them as
        // on a misread (Monster Party 2026-10-28, stopped at 16:23.25 in
        // its last round for three seconds, filed as a finish). Not the
        // stopped value read with its leading digits lost, which is small
        // too.
        let gave_way = run
            .stopped
            .is_some_and(|(_, at)| v < RESET_SCREEN_MAX_MS && !truncated_read(at, v));
        if v < cfg.reset_epsilon_ms || prestart || gave_way {
            run.zeroish += 1;
            run.suspects.clear();
            if run.zeroish >= cfg.reset_confirmations {
                events.push(Event::Reset {
                    last_ms: run.death_ms(cfg, run.last_good_ms),
                    reason: ResetReason::Zeroed,
                });
                return Phase::Idle { chain: Vec::new() };
            }
            return Phase::Running(run);
        }

        // 4. A misread — usually a one-off, skipped. But if several rejected
        //    readings in a row agree with EACH OTHER, our baseline is what's
        //    wrong (missed a reset-and-restart, timer edit, long dropout):
        //    close out the old run and re-sync onto the new one.
        if let Some((at, final_ms)) = run.stopped {
            if t - at >= cfg.finish_hold_ms {
                events.push(Event::Finished { final_ms });
                return Phase::Idle { chain: Vec::new() };
            }
        }
        run.zeroish = 0;
        // A reading one confusable glyph away from the expected value (a red
        // "7:22" reading as "1:22" for frames on end) is OCR, not a desync;
        // it must not accumulate as evidence of one.
        if glyph_confusion(expected, v) {
            return Phase::Running(run);
        }
        // Likewise a digit gained, for as long as it plausibly is one.
        if prefixed_read(expected, v) && t - run.last_good_at < PREFIXED_MAX_MS {
            return Phase::Running(run);
        }
        // "1:56.71" with the "1:5" lost reads "6.71", the next frame "7.72":
        // valid times, advancing a second per second near zero — exactly what
        // a restart looks like, and three of them would fire a desync into a
        // phantom run. They carry the expected value's low digits, and no
        // countdown or zero preceded them; a real restart shows both.
        if truncated_read(expected, v) && t - run.last_low_at > 15_000 && run.truncated_streak < 2 {
            run.truncated_streak += 1;
            return Phase::Running(run);
        }
        run.suspects.push((t, v));
        if run.suspects.len() > cfg.desync_confirmations {
            run.suspects.remove(0);
        }
        if run.suspects.len() == cfg.desync_confirmations && consistent(&run.suspects, cfg) {
            let &(st, sv) = run.suspects.last().unwrap();
            // A new run: small values, or a value well below where the run
            // was (a timer never runs backwards by more than a rewind can
            // explain — half the run is a restart during an unreadable gap).
            if sv < cfg.desync_restart_max_ms || sv * 2 < run.last_good_ms {
                // But a timer that restarted since the last good reading
                // cannot yet show more than the time that has passed since
                // (his countdown only makes it show less). The start offset
                // and the advance slack are allowed on top: live frames
                // are stamped as they arrive, a segment at a time. A chain
                // that claims more than that is the running timer with a
                // leading digit lost, and the run goes on. Not yet for a run
                // first seen at ten minutes or more (the bot started, the
                // stream came back or the clock was resynced mid-run): for
                // the three minutes a prepended digit is believed, it may
                // itself stand on a digit too many, and these readings be
                // the truth. And of such a run more is asked afterwards:
                // it is as a rule an event's total, on a pane with other
                // timers a crop can come to show, so the chain has to be
                // the clock's own value short by whole tens of minutes
                // (`lost_leading_digit`), not merely too far along.
                let since = st - run.last_good_at;
                let on_a_timer = run.joined_ms < 600_000
                    || (st - run.joined_at >= PREFIXED_MAX_MS
                        && lost_leading_digit(run.last_good_ms + since, sv, cfg.advance_slack_ms));
                if on_a_timer
                    && since < IMPOSSIBLE_RESTART_MAX_MS
                    && sv > since + cfg.prestart_offset_ms + cfg.advance_slack_ms
                {
                    run.suspects.clear();
                    return Phase::Running(run);
                }
                // Small values: the runner really did reset and restart.
                events.push(Event::Reset {
                    last_ms: run.last_good_ms,
                    reason: ResetReason::Desync,
                });
                events.push(Event::Started { timer_ms: sv });
            } else {
                // Mid-run values: LiveSplit never jumps to these on its own —
                // the stream's clock slipped. Same run, new anchor.
                events.push(Event::Resynced {
                    from_ms: run.last_good_ms,
                    to_ms: sv,
                });
            }
            return Phase::Running(Box::new(Run::seed(st, sv, cfg)));
        }
        Phase::Running(run)
    }
}

/// True when `v` differs from `expected` (±1s of rounding) in exactly one
/// digit of its M:SS part and that digit pair is a known tesseract mix-up —
/// a single-glyph misread rather than a different value on screen.
fn glyph_confusion(expected: i64, v: i64) -> bool {
    const PAIRS: &[(char, char)] = &[
        ('1', '7'),
        ('7', '1'),
        ('2', '7'),
        ('7', '2'),
        ('1', '4'),
        ('4', '1'),
        ('3', '8'),
        ('8', '3'),
        ('0', '8'),
        ('8', '0'),
        ('6', '8'),
        ('8', '6'),
        ('5', '6'),
        ('6', '5'),
        ('0', '6'),
        ('6', '0'),
        ('4', '9'),
        ('9', '4'),
        ('3', '9'),
        ('9', '3'),
    ];
    // A reading under a minute against a clock past one is far likelier a
    // fast reset-and-restart than a 6→0 or 8→0 glyph error, and the cost of
    // getting that wrong is two runs merged into one: no suppression there.
    if v < 60_000 || expected < 60_000 {
        return false;
    }
    let mmss = |ms: i64| {
        let s = ms.max(0) / 1000;
        format!("{}:{:02}", s / 60, s % 60)
    };
    let b = mmss(v);
    [expected - 1000, expected, expected + 1000]
        .iter()
        .any(|&e| {
            let a = mmss(e);
            if a.len() != b.len() {
                return false;
            }
            let diffs: Vec<(char, char)> =
                a.chars().zip(b.chars()).filter(|(x, y)| x != y).collect();
            diffs.len() == 1 && PAIRS.contains(&diffs[0])
        })
}

fn consistent(readings: &[(i64, i64)], cfg: &TrackerConfig) -> bool {
    readings.windows(2).all(|w| {
        let (t0, v0) = w[0];
        let (t1, v1) = w[1];
        let delta = v1 - v0;
        let elapsed = t1 - t0;
        delta >= cfg.min_advance_ms && (delta - elapsed).abs() <= cfg.advance_slack_ms
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drives the tracker one reading per simulated second, like the 1 fps
    /// capture pipeline does.
    struct Sim {
        tr: Tracker,
        t: i64,
    }

    impl Sim {
        fn new(cfg: TrackerConfig) -> Self {
            Self {
                tr: Tracker::new(cfg),
                t: 0,
            }
        }

        fn time(&mut self, ms: i64) -> Vec<Event> {
            self.t += 1000;
            self.tr.observe(self.t, Obs::Time(ms))
        }

        fn illegible(&mut self) -> Vec<Event> {
            self.t += 1000;
            self.tr.observe(self.t, Obs::Illegible)
        }

        /// Feed an advancing timer from `from` to `to` inclusive, stepping 1s,
        /// asserting no events fire along the way.
        fn advance_quietly(&mut self, from: i64, to: i64) {
            let mut v = from;
            while v <= to {
                assert_eq!(self.time(v), vec![], "unexpected event at timer {v}");
                v += 1000;
            }
        }

        /// Get a run started and advanced to roughly `up_to`.
        fn start_run(&mut self, up_to: i64) {
            assert_eq!(self.time(0), vec![]);
            assert_eq!(self.time(1000), vec![]);
            assert_eq!(self.time(2000), vec![]);
            assert_eq!(self.time(3000), vec![Event::Started { timer_ms: 3000 }]);
            self.advance_quietly(4000, up_to);
        }
    }

    /// The defaults with the finish called at once, as these tests were
    /// written; the watch has its own tests at the end.
    fn cfg() -> TrackerConfig {
        TrackerConfig {
            finish_hold_ms: 0,
            ..TrackerConfig::default()
        }
    }

    #[test]
    fn starts_after_consistent_advance() {
        let mut s = Sim::new(cfg());
        assert_eq!(s.time(0), vec![]);
        assert_eq!(s.time(0), vec![]);
        assert_eq!(s.time(1000), vec![]);
        assert_eq!(s.time(2000), vec![]);
        assert_eq!(s.time(3000), vec![Event::Started { timer_ms: 3000 }]);
        assert_eq!(s.tr.phase_name(), "RUNNING");
    }

    #[test]
    fn frozen_timer_never_starts_a_run() {
        // e.g. bot launched while a finished time sits frozen on screen.
        let mut s = Sim::new(cfg());
        for _ in 0..20 {
            assert_eq!(s.time(1_234_500), vec![]);
        }
        assert_eq!(s.tr.phase_name(), "IDLE");
    }

    #[test]
    fn inconsistent_jumps_never_start_a_run() {
        let mut s = Sim::new(cfg());
        for v in [5000, 90_000, 12_000, 400_000, 33_000, 700_000] {
            assert_eq!(s.time(v), vec![]);
        }
        assert_eq!(s.tr.phase_name(), "IDLE");
    }

    #[test]
    fn joins_a_run_already_in_progress() {
        let mut s = Sim::new(cfg());
        assert_eq!(s.time(1_500_000), vec![]);
        assert_eq!(s.time(1_501_000), vec![]);
        assert_eq!(
            s.time(1_502_000),
            vec![Event::Started {
                timer_ms: 1_502_000
            }]
        );
    }

    #[test]
    fn finishes_when_timer_freezes() {
        let mut s = Sim::new(cfg());
        s.start_run(90_000);
        // Timer frozen at 90s: first 4 repeats are quiet, 5th declares it.
        for _ in 0..4 {
            assert_eq!(s.time(90_000), vec![]);
        }
        assert_eq!(s.time(90_000), vec![Event::Finished { final_ms: 90_000 }]);
        assert_eq!(s.tr.phase_name(), "IDLE");
    }

    #[test]
    fn finish_detection_survives_illegible_gaps() {
        // Legible frozen frames interleaved with illegible ones (overlay
        // flicker) still add up to a finish.
        let mut s = Sim::new(cfg());
        s.start_run(90_000);
        for i in 0..4 {
            assert_eq!(s.time(90_000), vec![], "repeat {i}");
            assert_eq!(s.illegible(), vec![]);
        }
        assert_eq!(s.time(90_000), vec![Event::Finished { final_ms: 90_000 }]);
    }

    #[test]
    fn pause_and_resume_is_not_a_finish() {
        let mut s = Sim::new(cfg());
        s.start_run(30_000);
        // Four frozen readings — one short of a finish — then it moves again.
        for _ in 0..4 {
            assert_eq!(s.time(30_000), vec![]);
        }
        // 5s of wall time passed while frozen; timer resumes from 31s and
        // stays within the expected window (30s+5s elapsed vs 31s read).
        assert_eq!(s.time(31_000), vec![]);
        s.advance_quietly(32_000, 40_000);
        assert_eq!(s.tr.phase_name(), "RUNNING");
    }

    #[test]
    fn short_freeze_is_a_reset_not_a_finish() {
        // Runner dies at ~5s and resets; LiveSplit's "-5.00" pre-start offset
        // OCRs as a constant "5.00" that would otherwise look like a finish.
        // The 5.00 itself is the reset screen as far as anyone can tell, so
        // the death is reported at the last reading that was certainly the
        // timer (4.0 s), not at the offset's value.
        let mut s = Sim::new(cfg());
        s.start_run(5000);
        for _ in 0..4 {
            assert_eq!(s.time(5000), vec![]);
        }
        assert_eq!(
            s.time(5000),
            vec![Event::Reset {
                last_ms: 4000,
                reason: ResetReason::TooShort
            }]
        );
        assert_eq!(s.tr.phase_name(), "IDLE");
    }

    #[test]
    fn resets_when_timer_returns_to_zero() {
        let mut s = Sim::new(cfg());
        s.start_run(45_000);
        assert_eq!(s.time(0), vec![]);
        assert_eq!(
            s.time(0),
            vec![Event::Reset {
                last_ms: 45_000,
                reason: ResetReason::Zeroed
            }]
        );
        assert_eq!(s.tr.phase_name(), "IDLE");
    }

    #[test]
    fn single_zero_misread_does_not_reset() {
        let mut s = Sim::new(cfg());
        s.start_run(45_000);
        assert_eq!(s.time(0), vec![]); // one bad frame
        s.advance_quietly(47_000, 55_000); // clock resumes exactly on schedule
        assert_eq!(s.tr.phase_name(), "RUNNING");
    }

    #[test]
    fn wild_misreads_are_skipped() {
        let mut s = Sim::new(cfg());
        s.start_run(90_000);
        assert_eq!(s.time(999_000), vec![]); // "99:00" style misread
        s.advance_quietly(92_000, 100_000);
        for _ in 0..4 {
            assert_eq!(s.time(100_000), vec![]);
        }
        assert_eq!(s.time(100_000), vec![Event::Finished { final_ms: 100_000 }]);
    }

    #[test]
    fn disappearance_is_a_dnf() {
        let mut c = cfg();
        c.illegible_reset_count = 6;
        let mut s = Sim::new(c);
        s.start_run(60_000);
        for _ in 0..5 {
            assert_eq!(s.illegible(), vec![]);
        }
        assert_eq!(
            s.illegible(),
            vec![Event::Reset {
                last_ms: 60_000,
                reason: ResetReason::Disappeared
            }]
        );
        assert_eq!(s.tr.phase_name(), "IDLE");
    }

    #[test]
    fn short_ocr_dropout_does_not_dnf() {
        let mut s = Sim::new(cfg());
        s.start_run(60_000);
        for _ in 0..30 {
            assert_eq!(s.illegible(), vec![]);
        }
        // 30s later the timer is legible again, exactly 30s further along.
        assert_eq!(s.time(91_000), vec![]);
        assert_eq!(s.tr.phase_name(), "RUNNING");
    }

    #[test]
    fn clock_slip_reanchors_without_phantom_runs() {
        // Stream time slipped (CDN rewind / dropout): readings land on a
        // consistent mid-run timeline. Same run — re-anchor, no Reset/Started.
        let mut s = Sim::new(cfg());
        s.start_run(60_000);
        assert_eq!(s.time(300_000), vec![]);
        assert_eq!(s.time(301_000), vec![]);
        assert_eq!(
            s.time(302_000),
            vec![Event::Resynced {
                from_ms: 60_000,
                to_ms: 302_000
            }]
        );
        assert_eq!(s.tr.phase_name(), "RUNNING");
        // ...and a backward slip (rewind) too.
        assert_eq!(s.time(150_000), vec![]);
        assert_eq!(s.time(151_000), vec![]);
        assert_eq!(
            s.time(152_000),
            vec![Event::Resynced {
                from_ms: 302_000,
                to_ms: 152_000
            }]
        );
        s.advance_quietly(153_000, 160_000);
    }

    #[test]
    fn fast_reset_and_restart_is_caught_via_desync() {
        // Runner resets and immediately restarts: we only catch one near-zero
        // frame, then the new run is already advancing.
        let mut s = Sim::new(cfg());
        s.start_run(60_000);
        assert_eq!(s.time(600), vec![]); // one zeroish frame
        assert_eq!(s.time(1600), vec![]);
        assert_eq!(s.time(2600), vec![]);
        let events = s.time(3600);
        assert_eq!(
            events,
            vec![
                Event::Reset {
                    last_ms: 60_000,
                    reason: ResetReason::Desync
                },
                Event::Started { timer_ms: 3600 },
            ]
        );
    }

    #[test]
    fn red_seven_read_as_one_is_not_a_desync() {
        // Past 7:00 with a red (behind-pace) timer the "7" reads as "1" for
        // frames on end: 7:22 → 1:22, 7:23 → 1:23 ... Those are one glyph
        // off the expected value and must not close the run.
        let mut s = Sim::new(cfg());
        s.start_run(440_000); // 7:20
        for v in [81_000, 82_000, 83_000, 84_000, 85_000, 86_000] {
            assert_eq!(s.time(v), vec![], "1:{} must be ignored", v / 1000 % 60);
        }
        assert_eq!(s.tr.phase_name(), "RUNNING");
        // Reading recovers; the same run continues without any event.
        s.advance_quietly(447_000, 460_000);
        // A genuine reset-and-restart is still caught: many glyphs differ.
        assert_eq!(s.time(2_000), vec![]);
        assert_eq!(s.time(3_000), vec![]);
        let ev = s.time(4_000);
        assert!(
            matches!(
                ev.first(),
                Some(Event::Reset {
                    reason: ResetReason::Desync,
                    ..
                })
            ),
            "{ev:?}"
        );
    }

    #[test]
    fn glyph_confusion_pairs() {
        assert!(glyph_confusion(442_000, 82_000)); // 7:22 vs 1:22
        assert!(glyph_confusion(442_600, 82_000)); // rounding slack
        assert!(glyph_confusion(82_000, 442_000)); // and the reverse
        assert!(!glyph_confusion(442_000, 4_000)); // 7:22 vs 0:04
        assert!(!glyph_confusion(442_000, 122_000)); // 7:22 vs 2:02: two glyphs
        assert!(!glyph_confusion(442_000, 262_000)); // 7:22 vs 4:22: not a known pair
                                                     // Under a minute is never a glyph confusion: 6:03 vs 0:03 is a restart.
        assert!(!glyph_confusion(363_000, 3_000));
        assert!(!glyph_confusion(483_000, 3_000)); // 8:03 vs 0:03
    }

    /// The real flips, from the frame log of 2026-09-10 (live and replay
    /// agree frame for frame): the value gains a leading digit and loses
    /// it again, and nothing else about it changes.
    #[test]
    fn a_prepended_digit_is_a_display_artefact() {
        assert!(prefixed_read(37_850, 638_350)); // 0:37.85 -> 10:38.35 next frame
        assert!(prefixed_read(21_370, 622_870)); // 0:21.37 -> 10:22.87
        assert!(prefixed_read(63_370, 664_860)); // 1:03.37 -> 11:04.86
        assert!(prefixed_read(63_370, 1_264_000)); // and a 2 would be 21:04
                                                   // Past ten minutes the digit lands in the hours place.
        assert!(prefixed_read(643_000, 4_243_000)); // 10:43 -> 1:10:43
                                                    // Not the same shape: dropped digits are truncated_read, backwards
                                                    // is never this, and a slip of some other size is a real desync.
        assert!(!prefixed_read(638_350, 37_850));
        assert!(!prefixed_read(37_850, 37_850));
        assert!(!prefixed_read(37_850, 400_000)); // +6:02: not a place value
        assert!(!prefixed_read(37_850, 637_850 + 5_000)); // 10:00 and five seconds
    }

    /// The whole episode in the state machine: a run under way, the display
    /// gaining a digit for twenty seconds, and losing it again. Nothing
    /// fires, and the smoothed clock never leaves the true one.
    #[test]
    fn a_prefixed_burst_neither_resyncs_nor_restarts() {
        let mut s = Sim::new(cfg());
        s.start_run(21_000);
        let mut v = 22_000;
        while v <= 41_000 {
            assert_eq!(s.time(v + 600_000), vec![], "prefixed reading at {v}");
            v += 1000;
        }
        let now = s.tr.smoothed_now(s.t).unwrap();
        assert!(
            (now - 41_000).abs() < 3_000,
            "smoothed {now} should sit near 0:41, not 10:41"
        );
        // The true value is accepted straight back; no restart, no resync.
        s.advance_quietly(42_000, 60_000);
        assert_eq!(s.tr.phase_name(), "RUNNING");
    }

    /// But not for ever. Past PREFIXED_MAX_MS without an accepted reading the
    /// desync logic gets them, and a value the clock really did jump to wins.
    #[test]
    fn a_prefix_that_never_drops_is_believed_after_the_bound() {
        let mut s = Sim::new(cfg());
        s.start_run(21_000);
        let mut fired = Vec::new();
        let mut v = 22_000;
        while v <= 22_000 + PREFIXED_MAX_MS + 10_000 {
            fired.extend(s.time(v + 600_000));
            v += 1000;
        }
        assert!(
            fired.iter().any(|e| matches!(e, Event::Resynced { .. })),
            "a prefix held for three minutes is a value the clock jumped to: {fired:?}"
        );
    }

    /// A run that STARTS while the digit is shown is anchored on the phantom,
    /// and when the digit drops the true readings look like a restart: Reset
    /// on the phantom, Started on the truth. That reset carries an impossible
    /// time and app.rs refuses to write it (`impossible_time`); the new run
    /// is right. Pinned so the residual is a known one.
    #[test]
    fn a_run_that_started_prefixed_restarts_when_the_digit_drops() {
        let mut s = Sim::new(cfg());
        let mut fired = Vec::new();
        for v in [605_000, 606_000, 607_000, 608_000] {
            fired.extend(s.time(v));
        }
        assert!(
            matches!(fired.as_slice(), [Event::Started { .. }]),
            "joined mid-run: {fired:?}"
        );
        s.advance_quietly(609_000, 620_000);
        // The first two dropped readings are set aside as truncated reads
        // (10:21 -> 0:21 IS a lost leading digit); the next three agree with
        // each other and fire the restart.
        let mut fired = Vec::new();
        for v in (21_000..=27_000).step_by(1000) {
            fired.extend(s.time(v));
        }
        assert!(
            matches!(
                fired.as_slice(),
                [
                    Event::Reset {
                        reason: ResetReason::Desync,
                        ..
                    },
                    Event::Started { .. }
                ]
            ),
            "{fired:?}"
        );
    }

    #[test]
    fn restart_after_a_long_unreadable_gap_is_a_reset_not_a_resync() {
        // Run at 7:00, feed dies for 2 minutes, runner resets and restarts;
        // readings resume at 1:40 — under half the run, so a new run, even
        // though 100 s is past desync_restart_max_ms.
        let mut s = Sim::new(cfg());
        s.start_run(420_000);
        for _ in 0..120 {
            assert_eq!(s.illegible(), vec![]);
        }
        assert_eq!(s.time(100_000), vec![]);
        assert_eq!(s.time(101_000), vec![]);
        let ev = s.time(102_000);
        assert!(
            matches!(
                ev.first(),
                Some(Event::Reset {
                    reason: ResetReason::Desync,
                    ..
                })
            ),
            "{ev:?}"
        );
        assert!(
            matches!(ev.get(1), Some(Event::Started { timer_ms: 102_000 })),
            "{ev:?}"
        );
        // A rewind of a minute on a 7-minute run is still a clock slip.
        let mut s = Sim::new(cfg());
        s.start_run(420_000);
        assert_eq!(s.time(360_000), vec![]);
        assert_eq!(s.time(361_000), vec![]);
        let ev = s.time(362_000);
        assert!(matches!(ev.first(), Some(Event::Resynced { .. })), "{ev:?}");
    }

    /// A run that dies at four seconds and is restarted: LiveSplit shows the
    /// pre-start "-5.00" (read as 5.00) for a moment, then counts down. The
    /// run must end where it died, the countdown must not be accepted as
    /// timer readings, and the new attempt must start on the way up.
    #[test]
    fn a_young_death_followed_by_the_countdown_ends_at_the_death() {
        let mut s = Sim::new(cfg());
        s.start_run(4_000);
        let died_at = s.t;
        // The reset screen: the offset, held rather than accepted.
        assert_eq!(s.time(5_000), vec![]);
        assert_eq!(s.time(5_000), vec![]);
        assert_eq!(
            s.tr.accepted_age_ms(s.t),
            Some(s.t - died_at),
            "the offset reading must not count as an accepted time"
        );
        // Counting down: reset evidence, and the death time is the 4.0 s
        // reading, not the 5.00.
        assert_eq!(s.time(4_500), vec![]);
        assert_eq!(
            s.time(4_000),
            vec![Event::Reset {
                last_ms: 4_000,
                reason: ResetReason::Zeroed,
            }]
        );
        assert_eq!(s.tr.phase_name(), "IDLE");
        // The countdown continues and the new attempt starts on the way up.
        for v in [3_500, 3_000, 2_500, 2_000, 1_500, 1_000, 500] {
            assert_eq!(s.time(v), vec![], "countdown value {v}");
        }
        assert_eq!(s.time(300), vec![]);
        assert_eq!(s.time(1_300), vec![]);
        assert_eq!(s.time(2_300), vec![]);
        assert_eq!(s.time(3_300), vec![Event::Started { timer_ms: 3_300 }]);
    }

    /// The same run parked on the reset screen (he waits before restarting):
    /// a frozen offset is TooShort, at the time it really died.
    #[test]
    fn a_young_run_parked_on_the_reset_screen_died_before_the_offset() {
        let mut s = Sim::new(cfg());
        s.start_run(4_000);
        // The first offset reading is held (it counts as the first sighting
        // of the frozen value); stall_confirmations repeats then end it.
        for _ in 0..5 {
            assert_eq!(s.time(5_000), vec![]);
        }
        assert_eq!(
            s.time(5_000),
            vec![Event::Reset {
                last_ms: 4_000,
                reason: ResetReason::TooShort,
            }]
        );
    }

    /// A run that simply passes five seconds is not disturbed by the hold:
    /// the offset-valued reading is skipped and the run goes on.
    #[test]
    fn a_run_passing_the_offset_value_goes_on() {
        let mut s = Sim::new(cfg());
        s.start_run(4_000);
        assert_eq!(s.time(5_000), vec![]);
        s.advance_quietly(6_000, 20_000);
        assert_eq!(s.tr.phase_name(), "RUNNING");
        assert_eq!(s.tr.accepted_age_ms(s.t), Some(0));
        // ...and a reset much later is reported where it happened.
        assert_eq!(s.time(200), vec![]);
        assert_eq!(
            s.time(200),
            vec![Event::Reset {
                last_ms: 20_000,
                reason: ResetReason::Zeroed,
            }]
        );
    }

    #[test]
    fn readings_with_the_leading_digits_lost_are_not_a_restart() {
        // Run at 1:53, one reading a second. The OCR drops the "1:5" for four
        // frames: 1:54.00 reads 4.00, then 5.00, 6.00, 7.00 — advancing near
        // zero like a new run, but each equals the expected time modulo ten
        // seconds, and nothing low preceded them. No desync, no phantom run.
        let mut s = Sim::new(cfg());
        s.start_run(113_000);
        for v in [4_000, 5_000, 6_000, 7_000] {
            assert_eq!(s.time(v), vec![], "fragment {v} must be ignored");
        }
        assert_eq!(s.tr.phase_name(), "RUNNING");
        // The real timer comes back and is simply accepted.
        assert_eq!(s.time(118_000), vec![]);
        // Dropped minutes only ("54.00" for 1:54.00) likewise.
        let mut s = Sim::new(cfg());
        s.start_run(113_000);
        for v in [54_000, 55_000, 56_000] {
            assert_eq!(s.time(v), vec![]);
        }
        assert_eq!(s.tr.phase_name(), "RUNNING");
        // A genuine restart passes through the countdown and the zero first;
        // the zero is what ends the old run, and the new one starts as usual.
        let mut s = Sim::new(cfg());
        s.start_run(113_000);
        assert_eq!(s.time(4_990), vec![]); // -4.99 read as 4.99: a low reading
        assert_eq!(s.time(500), vec![]); // ...through the zero
        let ev = s.time(800);
        assert!(
            matches!(
                ev.first(),
                Some(Event::Reset {
                    reason: ResetReason::Zeroed,
                    ..
                })
            ),
            "{ev:?}"
        );
        // And a new run that starts at the same phase as the old timeline —
        // matching it modulo ten seconds forever — is only set aside for a
        // few frames before the desync logic sees it for what it is.
        let mut s = Sim::new(cfg());
        s.start_run(113_000);
        let mut events = Vec::new();
        for v in [4_000, 5_000, 6_000, 7_000, 8_000, 9_000, 10_000, 11_000] {
            events.extend(s.time(v));
        }
        assert!(
            events.iter().any(|e| matches!(e, Event::Started { .. })),
            "a persistent lockstep chain must become a new run: {events:?}"
        );
    }

    #[test]
    fn prestart_offset_reads_as_a_reset_mid_run() {
        // LiveSplit shows -5.00 after a reset; OCR reads "5.00". Once it has
        // been seen frozen (the first 5.00 could still be a run at 0:05),
        // two such frames while the run was at 3:00 mean the runner reset.
        let mut s = Sim::new(cfg());
        s.start_run(180_000);
        assert_eq!(s.time(5_000), vec![]);
        assert_eq!(s.time(5_000), vec![]);
        let ev = s.time(5_000);
        assert!(
            matches!(
                ev.first(),
                Some(Event::Reset {
                    reason: ResetReason::Zeroed,
                    last_ms: 180_000
                })
            ),
            "{ev:?}"
        );
        // But 5.00 in the first seconds of a run is just the timer at 5s.
        let mut s = Sim::new(cfg());
        s.start_run(4_000);
        assert_eq!(s.time(5_000), vec![]);
        assert_eq!(s.time(6_000), vec![]);
        assert_eq!(s.tr.phase_name(), "RUNNING");
    }

    #[test]
    fn six_minute_fast_restart_is_still_a_reset() {
        // Runner dies at 6:00 and restarts so fast that the first reading of
        // the new run is already 0:03 — a 6/0 glyph pair, but under a minute.
        let mut s = Sim::new(cfg());
        s.start_run(360_000);
        assert_eq!(s.time(3_000), vec![]);
        assert_eq!(s.time(4_000), vec![]);
        let ev = s.time(5_000);
        assert!(
            matches!(
                ev.first(),
                Some(Event::Reset {
                    reason: ResetReason::Desync,
                    ..
                })
            ),
            "{ev:?}"
        );
        assert!(
            matches!(ev.get(1), Some(Event::Started { timer_ms: 5_000 })),
            "{ev:?}"
        );
    }

    #[test]
    fn random_noise_does_not_desync() {
        let mut s = Sim::new(cfg());
        s.start_run(30_000);
        // Mutually inconsistent garbage readings.
        for v in [500_000, 120_000, 750_000, 90_000] {
            assert_eq!(s.time(v), vec![]);
        }
        // Real timer still where the wall clock says it should be.
        s.advance_quietly(35_000, 45_000);
        assert_eq!(s.tr.phase_name(), "RUNNING");
    }

    #[test]
    fn full_session_two_runs() {
        let mut s = Sim::new(cfg());
        // Attempt 1: reset at 20s.
        s.start_run(20_000);
        assert_eq!(s.time(100), vec![]);
        assert_eq!(
            s.time(100),
            vec![Event::Reset {
                last_ms: 20_000,
                reason: ResetReason::Zeroed
            }]
        );
        // Attempt 2: finishes at 75s.
        assert_eq!(s.time(1000), vec![]);
        assert_eq!(s.time(2000), vec![]);
        assert_eq!(s.time(3000), vec![Event::Started { timer_ms: 3000 }]);
        s.advance_quietly(4000, 75_000);
        for _ in 0..4 {
            assert_eq!(s.time(75_000), vec![]);
        }
        assert_eq!(s.time(75_000), vec![Event::Finished { final_ms: 75_000 }]);
    }

    #[test]
    fn accepted_age_exposes_staleness() {
        let mut s = Sim::new(cfg());
        s.start_run(10_000);
        assert_eq!(s.tr.accepted_age_ms(s.t), Some(0));
        // Nothing readable for 30s: smoothed keeps projecting, age says so.
        for _ in 0..30 {
            s.illegible();
        }
        assert_eq!(s.tr.accepted_age_ms(s.t), Some(30_000));
        assert!(s.tr.smoothed_now(s.t).unwrap() >= 40_000);
        // Back to idle: no age.
        assert_eq!(s.time(0), vec![]);
        s.time(0);
        assert_eq!(s.tr.accepted_age_ms(s.t), None);
    }

    #[test]
    fn smoothed_time_tracks_running_timer() {
        let mut s = Sim::new(cfg());
        s.start_run(10_000);
        let now = s.t;
        let smoothed = s.tr.smoothed_now(now).unwrap();
        assert!((smoothed - 10_000).abs() <= 100, "smoothed={smoothed}");
        assert_eq!(s.tr.smoothed_now(now + 5000).unwrap(), smoothed + 5000);
    }

    #[test]
    fn a_pane_with_no_hours_digit_carries_the_hour() {
        // Gargoyle's Quest II, 2026-11-05, at 2 fps: the pane reads
        // "59:59.77" and then "00:00.21", "00:00.78", ... for the rest of a
        // run that finished at 1:18:02.69, shown as "18:02.69".
        const HOUR: i64 = 3_600_000;
        let mut tr = Tracker::new(cfg());
        let (mut t, mut ev) = (3_280_000, Vec::new());
        while t < 4_682_500 {
            let shown = if t + 500 >= HOUR {
                t + 500 - HOUR
            } else {
                t + 500
            };
            feed_2fps(&mut tr, &mut t, Obs::Time(shown), &mut ev);
        }
        assert_eq!(ev.len(), 1, "one run, no reset at the hour: {ev:?}");
        assert!(matches!(ev[0], Event::Started { .. }), "{ev:?}");
        assert!((tr.smoothed_now(t).unwrap() - t).abs() <= 100);
        // The finish freezes on the clipped value and is filed whole.
        for _ in 0..40 {
            feed_2fps(&mut tr, &mut t, Obs::Time(4_682_690 - HOUR), &mut ev);
            if ev.len() > 1 {
                break;
            }
        }
        assert_eq!(
            ev.last(),
            Some(&Event::Finished {
                final_ms: 4_682_690
            }),
            "{ev:?}"
        );
    }

    #[test]
    fn a_reset_near_the_hour_is_still_a_reset() {
        // He gives up at 59:55 and the timer sits at zero: nothing counts
        // on in step with the old clock, so nothing is carried.
        let mut tr = Tracker::new(cfg());
        let (mut t, mut ev) = (3_500_000, Vec::new());
        while t < 3_595_000 {
            let v = t + 500;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        for _ in 0..20 {
            feed_2fps(&mut tr, &mut t, Obs::Time(0), &mut ev);
        }
        assert!(
            matches!(
                ev.last(),
                Some(Event::Reset {
                    reason: ResetReason::Zeroed,
                    ..
                })
            ),
            "{ev:?}"
        );
        // And a new run started a few seconds later is a new run.
        let mut v = 0;
        for _ in 0..20 {
            v += 500;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        assert!(matches!(ev.last(), Some(Event::Started { .. })), "{ev:?}");
        assert!(tr.smoothed_now(t).unwrap() < 60_000);
    }

    /// Feeds `(t, obs)` at 2 fps like the live capture and collects events.
    fn feed_2fps(tr: &mut Tracker, t: &mut i64, obs: Obs, events: &mut Vec<Event>) {
        *t += 500;
        events.extend(tr.observe(*t, obs));
    }

    #[test]
    fn a_lost_leading_digit_after_a_short_gap_is_not_a_restart() {
        // 2026-11-30, attempt 97154, at 2 fps. The lock is let go at
        // 10:11.6; the probe is blind for 4.5 s and then settles 57 px to
        // the right of the timer, where the "1" of "10:16" is outside the
        // crop: twenty frames of 0:16.6, 0:17.1, ... before the re-anchor
        // puts it back. Two are set aside as truncated; the next three
        // agree with each other and used to close the run at 10:11 and
        // open one already 18 s old, seven seconds after the last good
        // reading. A timer cannot get to 0:18 in seven seconds.
        let mut tr = Tracker::new(cfg());
        let (mut t, mut ev) = (0, Vec::new());
        // The timer reads the clock: value == t.
        while t < 611_500 {
            let v = t + 500;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        for _ in 0..9 {
            feed_2fps(&mut tr, &mut t, Obs::Illegible, &mut ev);
        }
        for _ in 0..20 {
            let v = t + 500 - 600_000;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        assert_eq!(tr.phase_name(), "RUNNING");
        while t < 734_500 {
            let v = t + 500;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        for _ in 0..6 {
            feed_2fps(&mut tr, &mut t, Obs::Time(734_800), &mut ev);
        }
        assert!(
            matches!(
                ev.as_slice(),
                [Event::Started { .. }, Event::Finished { final_ms: 734_800 }]
            ),
            "one run, finished at 12:14.8: {ev:?}"
        );
    }

    #[test]
    fn an_impossible_restart_is_refused_for_three_minutes_and_no_longer() {
        // The same chain, but it never ends: whatever the frame clock says
        // about how long ago the last good reading was, a timer that keeps
        // advancing from small values for three minutes is a run, and it
        // gets its start — late, with the timer value that dates it right.
        let mut tr = Tracker::new(cfg());
        let (mut t, mut ev) = (0, Vec::new());
        while t < 611_500 {
            let v = t + 500;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        ev.clear();
        let mut frames = 0;
        while ev.is_empty() && frames < 1000 {
            let v = t + 500 - 600_000;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
            frames += 1;
        }
        assert!(
            (350..=370).contains(&frames),
            "held for about three minutes of frames, not {frames}"
        );
        assert!(
            matches!(
                ev.as_slice(),
                [
                    Event::Reset {
                        last_ms: 611_500,
                        reason: ResetReason::Desync
                    },
                    Event::Started { .. }
                ]
            ),
            "{ev:?}"
        );
        // And a restart there was time for is believed at once, as before:
        // 20 s unreadable, then a timer at 0:08.
        let mut tr = Tracker::new(cfg());
        let (mut t, mut ev) = (0, Vec::new());
        while t < 611_500 {
            let v = t + 500;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        ev.clear();
        for _ in 0..40 {
            feed_2fps(&mut tr, &mut t, Obs::Illegible, &mut ev);
        }
        for k in 0..3 {
            feed_2fps(&mut tr, &mut t, Obs::Time(8_000 + 500 * k), &mut ev);
        }
        assert!(
            matches!(
                ev.as_slice(),
                [Event::Reset { .. }, Event::Started { timer_ms: 9_000 }]
            ),
            "{ev:?}"
        );
    }

    #[test]
    fn a_run_joined_past_ten_minutes_is_held_to_the_same_once_it_has_stood() {
        // The bot is restarted (or the stream comes back, or the clock is
        // resynced) while the timer shows 10:05. For three minutes that
        // run may be standing on a prepended digit and a chain without it
        // is believed (`a_run_that_started_prefixed_restarts_when_the_digit_
        // drops`); after them it is a timer like any other, and the "1"
        // of "13:30" falling outside the crop is not a run 3:30 old begun
        // half a second ago.
        let mut tr = Tracker::new(cfg());
        let (mut t, mut ev) = (0, Vec::new());
        // The timer is 605 s ahead of the bot's clock.
        let ahead = 605_000;
        while t < 200_000 {
            let v = t + 500 + ahead;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        assert!(
            matches!(ev.as_slice(), [Event::Started { .. }]),
            "joined mid-run: {ev:?}"
        );
        for _ in 0..20 {
            let v = t + 500 + ahead - 600_000;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        while t < 300_000 {
            let v = t + 500 + ahead;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        for _ in 0..6 {
            feed_2fps(&mut tr, &mut t, Obs::Time(300_000 + ahead), &mut ev);
        }
        assert!(
            matches!(
                ev.as_slice(),
                [Event::Started { .. }, Event::Finished { final_ms: 905_000 }]
            ),
            "one run, finished at 15:05: {ev:?}"
        );

        // Another timer in the crop is not a lost digit. The August
        // marathon window a07: the event's total at 1:12:57, joined an
        // hour in and long stood, and then the crop shows a timer at
        // 7:05. That is a new timeline at once, as it always was.
        let mut tr = Tracker::new(cfg());
        let (mut t, mut ev) = (0, Vec::new());
        let total = 4_177_250;
        while t < 200_000 {
            let v = t + 500 + total;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        ev.clear();
        for _ in 0..5 {
            let v = t + 500 + 224_150;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        assert!(
            matches!(
                ev.as_slice(),
                [
                    Event::Reset {
                        reason: ResetReason::Desync,
                        ..
                    },
                    Event::Started { .. }
                ]
            ),
            "{ev:?}"
        );

        // The same loss inside the three minutes is still taken for the
        // digit dropping off a phantom: the old behaviour, kept.
        let mut tr = Tracker::new(cfg());
        let (mut t, mut ev) = (0, Vec::new());
        while t < 100_000 {
            let v = t + 500 + ahead;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        ev.clear();
        for _ in 0..20 {
            let v = t + 500 + ahead - 600_000;
            feed_2fps(&mut tr, &mut t, Obs::Time(v), &mut ev);
        }
        assert!(
            matches!(
                ev.as_slice(),
                [
                    Event::Reset {
                        reason: ResetReason::Desync,
                        ..
                    },
                    Event::Started { .. }
                ]
            ),
            "{ev:?}"
        );
    }

    fn held() -> TrackerConfig {
        TrackerConfig::default()
    }

    /// A finish is the timer standing still for the stall and the watch
    /// after it, and it is filed at the value it stood at.
    #[test]
    fn a_frozen_timer_is_a_finish_once_the_watch_runs_out() {
        let mut s = Sim::new(held());
        s.start_run(700_000);
        for _ in 0..8 {
            assert_eq!(s.time(700_000), vec![], "still watched");
        }
        assert_eq!(s.time(700_000), vec![Event::Finished { final_ms: 700_000 }]);
    }

    /// Gargoyle's Quest II, 2026-11-06: the timer stopped at 20:30.87 in
    /// split 3 of 7 for three seconds and went to 0.00. A reset where it
    /// stopped, not a finish.
    #[test]
    fn a_run_abandoned_at_a_stop_is_a_reset_where_it_stopped() {
        let mut s = Sim::new(held());
        s.start_run(1_230_000);
        for _ in 0..6 {
            assert_eq!(s.time(1_230_000), vec![]);
        }
        assert_eq!(s.time(0), vec![]);
        assert_eq!(
            s.time(0),
            vec![Event::Reset {
                last_ms: 1_230_000,
                reason: ResetReason::Zeroed
            }]
        );
    }

    /// Monster Party, 2026-10-28: stopped at 16:23.25 in the last round for
    /// three seconds, then the reset screen, which for these splits stands
    /// at "-2.34". Not zero, not the configured offset, and not a finish.
    #[test]
    fn a_stop_that_gives_way_to_the_start_offset_is_a_reset() {
        let mut s = Sim::new(held());
        s.start_run(983_000);
        for _ in 0..6 {
            assert_eq!(s.time(983_000), vec![]);
        }
        assert_eq!(s.time(2_340), vec![]);
        assert_eq!(
            s.time(2_340),
            vec![Event::Reset {
                last_ms: 983_000,
                reason: ResetReason::Zeroed
            }]
        );
        // The stopped value with its minutes lost is not that screen.
        let mut s = Sim::new(held());
        s.start_run(983_000);
        for _ in 0..6 {
            assert_eq!(s.time(983_000), vec![]);
        }
        assert_eq!(s.time(3_000), vec![]);
        assert_eq!(s.time(3_000), vec![]);
        assert_eq!(s.time(983_000), vec![Event::Finished { final_ms: 983_000 }]);
    }

    /// His Flintstones best, 2026-10-21: the reader gave "17:37.91" one
    /// frame before the timer stopped at 17:37.69, and the stopped value,
    /// under the last one accepted, was a misread for the 143 seconds it
    /// stood. The run was filed as a reset.
    #[test]
    fn a_timer_stopped_a_fraction_under_a_misread_is_a_finish() {
        let mut s = Sim::new(held());
        s.start_run(1_056_000);
        assert_eq!(s.time(1_057_910), vec![], "the misread, accepted");
        assert_eq!(s.time(1_057_570), vec![]);
        let mut events = Vec::new();
        for _ in 0..12 {
            events.extend(s.time(1_057_690));
        }
        assert_eq!(
            events,
            vec![Event::Finished {
                final_ms: 1_057_690
            }]
        );
    }

    /// New Ghostbusters II, 2026-10-28: the timer could not be read for
    /// twenty seconds around the finish and was legible again stopped at
    /// 25:52.81, two seconds past the last reading and well short of the
    /// clock.
    #[test]
    fn a_timer_found_stopped_after_a_gap_is_a_finish() {
        let mut s = Sim::new(held());
        s.start_run(1_550_000);
        for _ in 0..20 {
            assert_eq!(s.illegible(), vec![]);
        }
        let mut events = Vec::new();
        for _ in 0..12 {
            events.extend(s.time(1_552_810));
        }
        assert_eq!(
            events,
            vec![Event::Finished {
                final_ms: 1_552_810
            }]
        );
    }

    /// A running timer read low for a frame or two is still a misread.
    #[test]
    fn a_low_reading_or_two_on_a_running_timer_changes_nothing() {
        let mut s = Sim::new(held());
        s.start_run(700_000);
        assert_eq!(s.time(700_300), vec![]);
        assert_eq!(s.time(700_300), vec![]);
        s.advance_quietly(703_000, 720_000);
        assert_eq!(s.tr.phase_name(), "RUNNING");
    }

    /// The same game the day before: the video hung for five seconds at
    /// 1:17:38 and came back with the timer where the clock put it. One
    /// run, finished where it really finished.
    #[test]
    fn a_video_that_hangs_and_comes_back_is_the_run_going_on() {
        let mut s = Sim::new(held());
        s.start_run(700_000);
        for _ in 0..7 {
            assert_eq!(s.time(700_000), vec![]);
        }
        s.advance_quietly(708_000, 730_000);
        for _ in 0..8 {
            assert_eq!(s.time(730_000), vec![]);
        }
        assert_eq!(s.time(730_000), vec![Event::Finished { final_ms: 730_000 }]);
    }

    /// A finish with the pane gone before the watch ran out (a scene switch
    /// straight after the run) is still the finish.
    #[test]
    fn a_finish_is_kept_when_the_timer_goes_dark_under_the_watch() {
        let mut s = Sim::new(held());
        s.start_run(700_000);
        for _ in 0..6 {
            assert_eq!(s.time(700_000), vec![]);
        }
        assert_eq!(s.illegible(), vec![]);
        assert_eq!(s.illegible(), vec![]);
        assert_eq!(s.illegible(), vec![Event::Finished { final_ms: 700_000 }]);
    }
}
