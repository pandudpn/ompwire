//! Shared formatting helpers: time and the tool-trace clip used by every surface.
//!
//! Telegram HTML helpers live in `tg_html.rs`; nothing here knows a platform.

use chrono::{DateTime, Local, NaiveDateTime, TimeZone, Utc};
use chrono_tz::Asia::Jakarta;
use regex::Regex;
use std::sync::LazyLock;

/// Keep a tool trace readable: clip long lines, keep the first N lines.
pub const TOOL_OUTPUT_LINES: usize = 8;
pub const TOOL_LINE_WIDTH: usize = 120;

/// Compact, human duration: 8s, 4m 12s, 2h 05m, 3d 04h.
pub fn uptime(seconds: f64) -> String {
    let total = if seconds.is_finite() {
        seconds.trunc() as i64
    } else {
        0
    }
    .max(0);
    let (days, rem) = (total / 86_400, total % 86_400);
    let (hours, rem) = (rem / 3_600, rem % 3_600);
    let (minutes, secs) = (rem / 60, rem % 60);
    if days > 0 {
        return format!("{days}d {hours:02}h");
    }
    if hours > 0 {
        return format!("{hours}h {minutes:02}m");
    }
    if minutes > 0 {
        return format!("{minutes}m {secs:02}s");
    }
    format!("{secs}s")
}

/// `16:03:22 WIB`.
pub fn now_wib() -> String {
    Utc::now()
        .with_timezone(&Jakarta)
        .format("%H:%M:%S WIB")
        .to_string()
}

/// An ISO UTC timestamp from omp's transcript as a WIB clock time; today drops the date.
pub fn wib_time(iso: &str) -> String {
    let Some(moment) = parse_iso(iso) else {
        return "?".into();
    };
    let moment = moment.with_timezone(&Jakarta);
    let today = Utc::now().with_timezone(&Jakarta).date_naive();
    if moment.date_naive() == today {
        return moment.format("%H:%M WIB").to_string();
    }
    moment.format("%d %b %H:%M WIB").to_string()
}

/// Python's `datetime.fromisoformat` on the timestamps omp writes: RFC 3339, or a naive value
/// the caller's clock means (Python's `astimezone` treats a naive datetime as local time).
fn parse_iso(iso: &str) -> Option<DateTime<Utc>> {
    let text = iso.trim();
    if text.is_empty() {
        return None;
    }
    if let Ok(parsed) = DateTime::parse_from_rfc3339(text) {
        return Some(parsed.with_timezone(&Utc));
    }
    // `fromisoformat` accepts a space instead of `T` and a numeric offset without the colon.
    let normalised = text.replacen(' ', "T", 1);
    if let Ok(parsed) = DateTime::parse_from_rfc3339(&normalised) {
        return Some(parsed.with_timezone(&Utc));
    }
    for format in ["%Y-%m-%dT%H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(naive) = NaiveDateTime::parse_from_str(&normalised, format) {
            return Local
                .from_local_datetime(&naive)
                .earliest()
                .map(|moment| moment.with_timezone(&Utc));
        }
    }
    None
}

/// A token count a person can read at a glance: 940, 58.6k, 1.05M. `None` is unknown ("?").
pub fn tokens(count: Option<i64>) -> String {
    let Some(n) = count else {
        return "?".into();
    };
    if n.abs() < 1_000 {
        return n.to_string();
    }
    let mut value = n as f64 / 1_000.0;
    for unit in ["k", "M"] {
        let text = fixed(value);
        if text.parse::<f64>().map(f64::abs).unwrap_or(f64::INFINITY) < 1_000.0 {
            return format!("{}{unit}", trim_zeros(&text));
        }
        value /= 1_000.0;
    }
    format!("{}G", trim_zeros(&fixed(value)))
}

/// `f"{value:.2f}"` under ten, `f"{value:.1f}"` above it.
fn fixed(value: f64) -> String {
    if value.abs() < 10.0 {
        format!("{value:.2}")
    } else {
        format!("{value:.1}")
    }
}

/// Python's `text.rstrip('0').rstrip('.')`.
fn trim_zeros(text: &str) -> String {
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

static RAW_TOKENS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"Tokens: (\d+) -> (\d+) \(saved (\d+)\)").unwrap());

/// omp reports a compaction as "Tokens: 94611 -> 58555 (saved 36056)"; raw counts of that size are
/// not readable in a chat, so they are rewritten with the same units as everything else.
pub fn humanize_token_report(text: &str) -> String {
    RAW_TOKENS
        .replace_all(text, |caps: &regex::Captures<'_>| {
            let before = caps[1].parse::<i64>().ok();
            let after = caps[2].parse::<i64>().ok();
            let saved = caps[3].parse::<i64>().ok();
            format!(
                "Tokens: {} → {} (saved {})",
                tokens(before),
                tokens(after),
                tokens(saved)
            )
        })
        .into_owned()
}

/// Keep a tool trace readable: clip long lines, keep the first `lines` lines, count the rest.
pub fn clip(text: &str, lines: usize, width: usize) -> String {
    let mut parts: Vec<String> = splitlines(text)
        .into_iter()
        .map(|line| {
            if line.chars().count() <= width {
                line
            } else {
                let kept: String = line.chars().take(width).collect();
                format!("{kept}…")
            }
        })
        .collect();
    if parts.len() > lines {
        let dropped = parts.len() - lines;
        parts.truncate(lines);
        parts.push(format!("… +{dropped} more line(s)"));
    }
    parts.join("\n")
}

/// Python's `str.splitlines()`: a final newline does not produce an empty last line, and `\r\n`
/// is one break rather than two.
fn splitlines(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut current = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\n' => {
                out.push(std::mem::take(&mut current));
                // a trailing newline ends the last line; it does not add an empty one
                if chars.peek().is_none() {
                    return out;
                }
            }
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(std::mem::take(&mut current));
                if chars.peek().is_none() {
                    return out;
                }
            }
            other => current.push(other),
        }
    }
    if !current.is_empty() || out.is_empty() {
        out.push(current);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_short_duration_reads_as_seconds() {
        assert_eq!(uptime(8.0), "8s");
    }

    #[test]
    fn minutes_pad_the_seconds() {
        assert_eq!(uptime(252.0), "4m 12s");
    }

    #[test]
    fn hours_pad_the_minutes() {
        assert_eq!(uptime(7500.0), "2h 05m");
    }

    #[test]
    fn days_pad_the_hours() {
        assert_eq!(uptime(3.0 * 86_400.0 + 4.0 * 3_600.0), "3d 04h");
    }

    #[test]
    fn a_negative_duration_is_zero_not_a_crash() {
        assert_eq!(uptime(-5.0), "0s");
    }

    #[test]
    fn token_counts_read_like_a_person_wrote_them() {
        let counts: [Option<i64>; 7] = [
            Some(0),
            Some(940),
            Some(1_234),
            Some(58_555),
            Some(94_611),
            Some(1_048_576),
            None,
        ];
        let shown: Vec<String> = counts.into_iter().map(tokens).collect();
        assert_eq!(shown, ["0", "940", "1.23k", "58.6k", "94.6k", "1.05M", "?"]);
    }

    #[test]
    fn a_count_that_rounds_to_a_thousand_moves_up_a_unit() {
        let counts: [Option<i64>; 5] = [
            Some(999_949),
            Some(999_950),
            Some(999_999),
            Some(999_950_000),
            Some(-999_999),
        ];
        let shown: Vec<String> = counts.into_iter().map(tokens).collect();
        assert_eq!(shown, ["999.9k", "1M", "1M", "1G", "-1M"]);
    }

    #[test]
    fn a_compaction_report_is_humanized() {
        assert_eq!(
            humanize_token_report("Compaction complete. Tokens: 94611 -> 58555 (saved 36056)."),
            "Compaction complete. Tokens: 94.6k → 58.6k (saved 36.1k)."
        );
    }

    #[test]
    fn a_tool_trace_keeps_the_first_lines_and_counts_the_rest() {
        let text = (0..12)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let clipped = clip(&text, TOOL_OUTPUT_LINES, TOOL_LINE_WIDTH);
        assert!(clipped.contains("line 0") && clipped.contains("line 7"));
        assert!(!clipped.contains("line 8"));
        assert!(clipped.contains("… +4 more line(s)"));
    }

    #[test]
    fn a_long_line_is_clipped_with_an_ellipsis() {
        let text = "x".repeat(TOOL_LINE_WIDTH + 20);
        let clipped = clip(&text, TOOL_OUTPUT_LINES, TOOL_LINE_WIDTH);
        assert!(clipped.ends_with('…'));
        assert!(!clipped.contains(&text));
    }

    #[test]
    fn a_trailing_newline_does_not_add_an_empty_line() {
        assert_eq!(clip("a\nb\n", TOOL_OUTPUT_LINES, TOOL_LINE_WIDTH), "a\nb");
    }

    #[test]
    fn a_timestamp_is_read_in_wib() {
        let today = Utc::now()
            .with_timezone(&Jakarta)
            .format("%Y-%m-%d")
            .to_string();
        assert_eq!(wib_time(&format!("{today}T01:02:03.000Z")), "08:02 WIB");
        assert_eq!(wib_time("not a timestamp"), "?");
        assert_eq!(wib_time(""), "?");
    }

    #[test]
    fn an_older_timestamp_keeps_its_date() {
        assert_eq!(wib_time("2020-01-02T01:02:03Z"), "02 Jan 08:02 WIB");
    }

    #[test]
    fn now_wib_is_a_clock_time() {
        let text = now_wib();
        assert!(text.ends_with(" WIB"), "{text}");
        assert_eq!(text.len(), "00:00:00 WIB".len());
    }
}
