//! Parsing of OCR'd LiveSplit timer strings into milliseconds, and formatting back.
//!
//! All times in this crate are `i64` milliseconds.

/// Parse the main timer's text, repairing the one failure the LiveSplit timer
/// format produces systematically: the hundredths are drawn in a smaller
/// font, and at stream resolution their decimal point is a couple of pixels
/// that thresholding erases. "4.76" then reads as "476", "45.71" as "4571",
/// "3:06.12" as "3:06 12" and "34:37.95" as "34:3795". Every run starts in that sub-ten-second
/// range, so without this repair the first seconds of every attempt are
/// illegible and a quick reset is never seen at all. Two bare digits are NOT
/// repaired: they are the hundredths alone, which is also what a mid-run
/// "1:45.xx" degrades to when its big digits are lost, and reading them as
/// 0.45 twice in a row would reset a running run.
///
/// Only the timer uses this; split rows and reference times stay strict. The
/// tracker's own consistency checks (a reading must advance with the wall
/// clock) are what keep a repaired misread from becoming a run.
pub fn parse_timer_text(raw: &str) -> Option<i64> {
    let raw = without_stray_prefix(raw);
    if let Some(v) = parse_time(raw) {
        return Some(v);
    }
    let t = raw.trim();
    // "3:06 12" / "1 86": a gap where the point was.
    if let Some((head, tail)) = t.rsplit_once(' ') {
        if tail.len() == 2
            && tail.chars().all(|c| c.is_ascii_digit())
            && !head.contains('.')
            && head.chars().all(|c| c.is_ascii_digit() || c == ':')
            && head.chars().any(|c| c.is_ascii_digit())
        {
            return parse_time(&format!("{head}.{tail}"));
        }
    }
    // "34:3795" / "2:52:2609": the same erased point, with nothing left in
    // its place. The CLI OCR engine leaves the gap repaired above; the
    // in-process engine joins the two runs of digits. After a colon LiveSplit
    // always pads the seconds to two digits and always draws two hundredths,
    // so exactly four digits behind the last colon is that field pair and
    // nothing else. `parse_time` still has to accept the result, which is
    // what rejects "34:9995".
    if let Some((head, tail)) = t.rsplit_once(':') {
        if tail.len() == 4
            && tail.chars().all(|c| c.is_ascii_digit())
            && !head.is_empty()
            && head.chars().all(|c| c.is_ascii_digit() || c == ':')
        {
            return parse_time(&format!("{head}:{}.{}", &tail[..2], &tail[2..]));
        }
    }
    // Bare digits with no separator at all: seconds and hundredths. Three or
    // four of them only — two bare digits are the small hundredths alone,
    // which also appear when the big digits of a mid-run "1:45.xx" are lost,
    // and reading those as 0.45 twice in a row would reset a running run.
    if t.len() >= 3 && t.len() <= 4 && t.chars().all(|c| c.is_ascii_digit()) {
        return parse_time(&format!("{}.{}", &t[..t.len() - 2], &t[t.len() - 2..]));
    }
    None
}

/// The marathon total as tesseract reads it off the big clock at 480p, where
/// [`parse_timer_text`] declines: a lost tenths digit with its separator kept
/// ("15:08:", "15:05.", "3:55:28.") on a third of the read frames, the colon
/// read as a point ("15.16" for 15:16) on a tenth, bare digits ("1526") on a
/// few. The total is wanted to the second, and a total under a minute is not
/// a reading of anything, so the point in "15.16" can only have been the
/// colon. Only for the total: the tracked game's own timer runs from zero and
/// "15.16" is a time it does show.
pub fn parse_marathon_total(raw: &str) -> Option<i64> {
    let t = without_stray_prefix(raw).trim_end_matches(['.', ':']);
    if t.is_empty() {
        return None;
    }
    if let Some(v) = parse_time(t).filter(|v| *v >= 60_000) {
        return Some(v);
    }
    // "15.16", "1:23.45" with no colon where one has to be: two digits after
    // the point are the seconds, not the hundredths.
    if let Some((head, tail)) = t.rsplit_once('.') {
        if tail.len() == 2 && !head.contains('.') && !head.is_empty() {
            if let Some(v) = parse_time(&format!("{head}:{tail}")) {
                if v >= 60_000 {
                    return Some(v);
                }
            }
        }
    }
    // "341:4324", "406:39": the hour's colon lost, and with it sometimes
    // the point. Three digits before a colon are never minutes (LiveSplit
    // rolls to the hour), so on a total they are the hour and the
    // minutes: 3:41:43.24, 4:06:39. On 2026-12-11 the total stopped on
    // "341:4324" for the last 113 frames of the event, nothing read it,
    // and the last game (Uninvited, whose row the board never priced)
    // could not be filed from the total; 1,917 frames of December's six
    // marathons have this shape.
    if let Some((head, tail)) = t.split_once(':') {
        let digits = |s: &str| s.bytes().all(|b| b.is_ascii_digit());
        if head.len() == 3 && digits(head) && digits(tail) && matches!(tail.len(), 2 | 4) {
            let (h, mm) = head.split_at(1);
            let (ss, ff) = tail.split_at(2);
            let shaped = if ff.is_empty() {
                format!("{h}:{mm}:{ss}")
            } else {
                format!("{h}:{mm}:{ss}.{ff}")
            };
            return parse_time(&shaped);
        }
    }
    // Bare digits: "1526" for 15:26, "13108" for 1:31:08. Three alone are
    // not: "234" is 2:34 or a fragment of anything.
    if t.len() >= 4 && t.len() <= 5 && t.chars().all(|c| c.is_ascii_digit()) {
        let (head, ss) = t.split_at(t.len() - 2);
        let shaped = if head.len() > 2 {
            format!(
                "{}:{}:{ss}",
                &head[..head.len() - 2],
                &head[head.len() - 2..]
            )
        } else {
            format!("{head}:{ss}")
        };
        return parse_time(&shaped).filter(|v| *v >= 60_000);
    }
    None
}

/// A stray digit in front of a time that already has its hour ("7 4:24:11"):
/// something at the crop's edge read as a digit, and joined to the time it
/// makes a 74-hour reading the monotone clock then follows. The time is the
/// part with the colons.
fn without_stray_prefix(raw: &str) -> &str {
    let t = raw.trim();
    match t.split_once(' ') {
        Some((head, tail))
            if head.len() == 1
                && head.chars().all(|c| c.is_ascii_digit())
                && tail.matches(':').count() == 2 =>
        {
            tail.trim()
        }
        _ => t,
    }
}

/// Parse a timer string as produced by OCR into milliseconds.
///
/// Accepted shapes (OCR runs with a `0123456789:.` whitelist):
/// `H:MM:SS(.f)`, `MM:SS(.f)`, `M:SS(.f)`, `SS.f` — the fraction may be 1–3
/// digits. A bare number with neither a colon nor a fraction is rejected: it
/// is more likely a mangled read of a longer time than a real value.
pub fn parse_time(raw: &str) -> Option<i64> {
    let s: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    if s.is_empty()
        || !s
            .chars()
            .all(|c| c.is_ascii_digit() || c == ':' || c == '.')
    {
        return None;
    }
    let (main, frac) = match s.split_once('.') {
        Some((m, f)) => (m, Some(f)),
        None => (s.as_str(), None),
    };
    let frac_ms = match frac {
        None => 0,
        Some(f) => {
            if f.is_empty() || f.len() > 3 || !f.chars().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let v: i64 = f.parse().ok()?;
            v * 10i64.pow(3 - f.len() as u32)
        }
    };
    let parts: Vec<&str> = main.split(':').collect();
    if parts
        .iter()
        .any(|p| p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()))
    {
        return None;
    }
    let (h, m, sec): (i64, i64, i64) = match parts.as_slice() {
        [ss] => {
            // Bare seconds only make sense with a fraction ("42.3").
            if frac.is_none() || ss.len() > 2 {
                return None;
            }
            (0, 0, ss.parse().ok()?)
        }
        [mm, ss] => {
            // Seconds must be exactly two digits: "1:5" is a dropped-digit
            // misread of "1:05" or "1:5x", not a real display.
            // Minutes are two digits at most: LiveSplit rolls to H:MM:SS at
            // the hour. Three were let through as leniency, and what came
            // through was a digit glued on in front: "2 48:25.4" with its
            // first colon lost read as 248 minutes, "335:50.23" while the
            // clock stood at 35:50 (305 frames of the race corpus, none of
            // them a timer printing three-digit minutes). A narrow "1"
            // split off the minutes ("1 7:54.76", 17:54) still joins: that
            // is two digits.
            if ss.len() != 2 || mm.len() > 2 {
                return None;
            }
            (0, mm.parse().ok()?, ss.parse().ok()?)
        }
        [hh, mm, ss] => {
            if mm.len() != 2 || ss.len() != 2 || hh.len() > 2 {
                return None;
            }
            (hh.parse().ok()?, mm.parse().ok()?, ss.parse().ok()?)
        }
        _ => return None,
    };
    if sec >= 60 {
        return None;
    }
    // With an hours field, minutes must be a real 0-59. Without one they
    // are two digits (above), and 60-99 is let be: a reading, not a form
    // LiveSplit prints, but one the clock's own checks can weigh.
    if parts.len() == 3 && m >= 60 {
        return None;
    }
    // No timer this reads runs a day: a two-digit hour past 23 is a digit
    // glued on ("94:24:23").
    if h >= 24 {
        return None;
    }
    Some(((h * 60 + m) * 60 + sec) * 1000 + frac_ms)
}

/// Whether an OCR'd word is a time: it has a separator and parses (a
/// trailing '.' is tolerated). Bare digits are not, so an attempt counter
/// or a row label never passes.
pub fn time_shaped(text: &str) -> bool {
    let t = text.trim().trim_end_matches('.');
    t.contains([':', '.']) && parse_time(t).is_some()
}

/// Whether a time-shaped word carries a fraction ("0:47.3", "5.00"): a '.'
/// followed by a digit. "0:4" and "11:3" do not; nor does a trailing '.'.
pub fn has_fraction(text: &str) -> bool {
    text.trim()
        .split_once('.')
        .is_some_and(|(_, f)| f.chars().next().is_some_and(|c| c.is_ascii_digit()))
}

/// Parse LiveSplit's attempt counter: a bare integer, tolerating stray
/// whitelist punctuation OCR sometimes appends.
pub fn parse_counter(raw: &str) -> Option<i64> {
    let s: String = raw.chars().filter(|c| !c.is_whitespace()).collect();
    let s = s.trim_matches(|c| c == '.' || c == ':');
    if s.is_empty() || s.len() > 7 || !s.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Format milliseconds the way LiveSplit displays them: `H:MM:SS.t` past an
/// hour, `M:SS.t` below it.
pub fn format_ms(ms: i64) -> String {
    let neg = ms < 0;
    let ms = ms.abs();
    let tenths = (ms % 1000) / 100;
    let s = ms / 1000;
    let (h, m, sec) = (s / 3600, (s % 3600) / 60, s % 60);
    let body = if h > 0 {
        format!("{h}:{m:02}:{sec:02}.{tenths}")
    } else {
        format!("{m}:{sec:02}.{tenths}")
    };
    if neg {
        format!("-{body}")
    } else {
        body
    }
}

/// Format milliseconds the way a marathon board prints them: whole seconds,
/// `H:MM:SS` past an hour and `M:SS` below it. A board's split columns are
/// rounded to the second, so this is the form its own times are reported in.
pub fn format_ms_seconds(ms: i64) -> String {
    let s = ms / 1000;
    match s / 3600 {
        0 => format!("{}:{:02}", s / 60, s % 60),
        h => format!("{h}:{:02}:{:02}", (s / 60) % 60, s % 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_board_prints_whole_seconds() {
        assert_eq!(format_ms_seconds(0), "0:00");
        assert_eq!(format_ms_seconds(59_900), "0:59");
        assert_eq!(format_ms_seconds(11 * 60_000 + 53_000), "11:53");
        assert_eq!(
            format_ms_seconds(4 * 3_600_000 + 34 * 60_000 + 10_000),
            "4:34:10"
        );
    }

    #[test]
    fn parses_full_hms_with_fraction() {
        assert_eq!(
            parse_time("1:23:45.6"),
            Some(((3600 + 23 * 60 + 45) * 1000 + 600) as i64)
        );
        assert_eq!(
            parse_time("1:23:45.67"),
            Some((3600 + 23 * 60 + 45) * 1000 + 670)
        );
        assert_eq!(
            parse_time("1:23:45.678"),
            Some((3600 + 23 * 60 + 45) * 1000 + 678)
        );
    }

    #[test]
    fn parses_minutes_seconds() {
        assert_eq!(parse_time("12:34.5"), Some((12 * 60 + 34) * 1000 + 500));
        assert_eq!(parse_time("1:07"), Some(67_000));
        assert_eq!(parse_time("0:59.99"), Some(59_990));
        // Three-digit minutes are a digit glued on, never a print.
        assert_eq!(parse_time("123:45"), None);
        assert_eq!(parse_timer_text("2 48:25.4"), None);
        assert_eq!(parse_timer_text("335:50.23"), None);
        // The narrow 1 split off two-digit minutes still joins.
        assert_eq!(
            parse_timer_text("1 7:54.76"),
            Some((17 * 60 + 54) * 1000 + 760)
        );
    }

    #[test]
    fn parses_bare_seconds_only_with_fraction() {
        assert_eq!(parse_time("42.3"), Some(42_300));
        assert_eq!(parse_time("42"), None);
        assert_eq!(parse_time("7.25"), Some(7_250));
    }

    #[test]
    fn tolerates_ocr_whitespace() {
        assert_eq!(
            parse_time(" 1:23:45.6 \n"),
            Some((3600 + 23 * 60 + 45) * 1000 + 600)
        );
        assert_eq!(parse_time("1 : 07"), Some(67_000));
    }

    #[test]
    fn rejects_garbage() {
        for s in [
            "",
            ":",
            "::",
            "1:",
            ":30",
            "1:60",
            "1:5",
            "12:345",
            "1.2.3",
            "1:23:45:12",
            "abc",
            "1:2a",
            "12:34.",
            "12:34.5678",
            "1234:00",
            "99",
            "0:0",
        ] {
            assert_eq!(parse_time(s), None, "should reject {s:?}");
        }
    }

    #[test]
    fn rejects_out_of_range_fields() {
        assert_eq!(parse_time("1:60:00"), None);
        assert_eq!(parse_time("0:00:61"), None);
        assert_eq!(parse_time("600:00"), None);
    }

    #[test]
    fn parses_attempt_counter() {
        assert_eq!(parse_counter("96008"), Some(96008));
        assert_eq!(parse_counter(" 96034.\n"), Some(96034));
        assert_eq!(parse_counter("96:034"), None);
        assert_eq!(parse_counter(""), None);
        assert_eq!(parse_counter("12345678"), None);
    }

    #[test]
    fn time_shaped_words_have_a_separator_and_parse() {
        assert!(time_shaped("0:47.3") && time_shaped("11:35.1") && time_shaped("2.0"));
        assert!(time_shaped(" 1:03:20 ") && time_shaped("12:34."));
        assert!(!time_shaped("96326") && !time_shaped("0:4") && !time_shaped("241.9"));
        assert!(!time_shaped("8:38.6:") && !time_shaped("") && !time_shaped("Act"));
        assert!(has_fraction("0:47.3") && has_fraction("5.00"));
        assert!(!has_fraction("0:4") && !has_fraction("11:3") && !has_fraction("0:47."));
    }

    #[test]
    fn formats_round_trip() {
        assert_eq!(format_ms(0), "0:00.0");
        assert_eq!(format_ms(59_990), "0:59.9");
        assert_eq!(format_ms(67_000), "1:07.0");
        assert_eq!(format_ms(3_600_000), "1:00:00.0");
        assert_eq!(format_ms((3600 + 23 * 60 + 45) * 1000 + 678), "1:23:45.6");
    }
}

#[cfg(test)]
mod timer_text_tests {
    use super::*;

    #[test]
    fn repairs_the_missing_decimal_point_of_the_small_hundredths_font() {
        // Strict values pass straight through.
        assert_eq!(parse_timer_text("11:35.47"), Some(695_470));
        assert_eq!(parse_timer_text("7.66"), Some(7_660));
        // The point of the small fraction font lost to thresholding.
        assert_eq!(parse_timer_text("476"), Some(4_760));
        assert_eq!(parse_timer_text("4571"), Some(45_710));
        // Two bare digits are the hundredths alone — also what a mid-run
        // "1:45.xx" degrades to when its big digits are lost — so they are
        // NOT a near-zero reading.
        assert_eq!(parse_timer_text("45"), None);
        // A gap where the point was.
        assert_eq!(parse_timer_text("3:06 12"), Some(186_120));
        assert_eq!(parse_timer_text("1 86"), Some(1_860));
        // Not repairable: a lone digit, five digits (the attempt counter
        // shape), letters, a gap after a point (the strict parser already
        // ignores whitespace there and reads "1.2 34" as 1.234).
        assert_eq!(parse_timer_text("4"), None);
        assert_eq!(parse_timer_text("95958"), None);
        assert_eq!(parse_timer_text("4a6"), None);
        assert_eq!(parse_timer_text("1.2 34"), Some(1_234));
        assert_eq!(parse_timer_text(""), None);
    }

    /// The same erased point with no gap left behind, which is what the
    /// in-process OCR engine returns where the CLI leaves a space. Measured
    /// on a marathon board, whose total reads "34:3795" on nine frames in
    /// ten: without this the timer parsed on 8% of that broadcast.
    #[test]
    fn repairs_the_erased_point_with_no_gap_after_a_colon() {
        assert_eq!(parse_timer_text("34:3795"), Some(2_077_950));
        assert_eq!(parse_timer_text("2:52:2609"), Some(10_346_090));
        assert_eq!(parse_timer_text("1:0547"), Some(65_470));
        // Only four digits behind the last colon: after a colon LiveSplit
        // pads the seconds to two and always draws two hundredths, so three
        // or five digits there is a misread, not a lost point.
        assert_eq!(parse_timer_text("34:379"), None);
        assert_eq!(parse_timer_text("34:37955"), None);
        // The repair still has to produce a real time.
        assert_eq!(parse_timer_text("34:9995"), None);
        assert_eq!(parse_timer_text("34:6012"), None);
        // A value that already carries its point is never re-cut.
        assert_eq!(parse_timer_text("1:23:45.67"), Some(5_025_670));
    }
    /// The marathon total off the big clock at 480p: the tenths digit lost
    /// with its separator kept, the colon read as a point, bare digits — the
    /// shapes a third of a full run's frames came back as.
    #[test]
    fn the_marathon_total_forgives_a_lost_tenths_digit_and_a_colon_read_as_a_point() {
        let m = |s: &str| parse_marathon_total(s);
        assert_eq!(m("15:08:"), Some(15 * 60_000 + 8_000));
        assert_eq!(m("15:05."), Some(15 * 60_000 + 5_000));
        assert_eq!(m("3:55:28."), Some((3 * 3600 + 55 * 60 + 28) * 1000));
        assert_eq!(m("3:55:28.3"), Some((3 * 3600 + 55 * 60 + 28) * 1000 + 300));
        assert_eq!(
            m("15.16"),
            Some(15 * 60_000 + 16_000),
            "the colon read as a point"
        );
        assert_eq!(m("1526"), Some(15 * 60_000 + 26_000));
        assert_eq!(m("13108"), Some((3600 + 31 * 60 + 8) * 1000));
        // The hour's colon lost, with the point or without it.
        assert_eq!(m("341:4324"), Some((3 * 3600 + 41 * 60 + 43) * 1000 + 240));
        assert_eq!(m("406:39"), Some((4 * 3600 + 6 * 60 + 39) * 1000));
        assert_eq!(m("256:20.."), Some((2 * 3600 + 56 * 60 + 20) * 1000));
        // Minutes and seconds still have to be real ones.
        assert_eq!(m("375:20"), None);
        assert_eq!(m("341:432"), None);
        // A point for a colon is only ever repaired upwards: "5.16" is 5:16,
        // never the 5.16 s the game timer's parser would make of it.
        assert_eq!(m("5.16"), Some(5 * 60_000 + 16_000));
        // Under a minute is not a total; garbage stays garbage.
        assert_eq!(m("45.3"), None);
        assert_eq!(m("234"), None);
        assert_eq!(m("."), None);
        assert_eq!(
            m("19:1084"),
            None,
            "the timer parser's own repair is not repeated here"
        );
    }

    /// A stray digit in front of a time that has its hour is not the hour,
    /// and a two-digit hour past 23 is not a time.
    #[test]
    fn a_stray_digit_before_a_time_with_its_hour_is_not_the_hour() {
        let t = 4 * 3_600_000 + 24 * 60_000 + 11_000;
        assert_eq!(parse_timer_text("7 4:24:11"), Some(t));
        assert_eq!(parse_marathon_total("7 4:24:11..."), Some(t));
        assert_eq!(parse_time("74:24:11"), None);
        assert_eq!(parse_time("94:24:23.7"), None);
        // A gap where the point was is still that.
        assert_eq!(parse_timer_text("1 86"), Some(1_860));
    }
}
