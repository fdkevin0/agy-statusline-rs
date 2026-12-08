//! Shared low-level formatting, width truncation, duration, and single-line text sanitization.

use std::fmt::Write as _;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::time::{SECS_PER_DAY, SECS_PER_HOUR};

fn write_with_commas(n: u64, out: &mut String) {
    if n >= 1_000 {
        write_with_commas(n / 1_000, out);
        let _ = write!(out, ",{:03}", n % 1_000);
    } else {
        let _ = write!(out, "{n}");
    }
}

/// Formats a non-negative token count into `out` with comma grouping and `K` (`1,000..999,500`),
/// `M` (`999,500..999,500,000`), or `B` (`>= 999,500,000`) suffix using symmetric boundary
/// promotion (`999_500 -> 1M`, `999_500_000 -> 1B`).
///
/// Writes directly into `out` without intermediate heap allocations.
///
/// # Examples
///
/// ```
/// use agy_statusline::sys::fmt::format_tokens;
///
/// let mut buf = String::new();
/// format_tokens(1_338_000_000, &mut buf);
/// assert_eq!(buf, "1.3B");
///
/// buf.clear();
/// format_tokens(1_234_567, &mut buf);
/// assert_eq!(buf, "1.2M");
///
/// buf.clear();
/// format_tokens(1_048_576, &mut buf);
/// assert_eq!(buf, "1M");
///
/// buf.clear();
/// format_tokens(1_500, &mut buf);
/// assert_eq!(buf, "1.5K");
///
/// buf.clear();
/// format_tokens(512_000, &mut buf);
/// assert_eq!(buf, "512K");
///
/// buf.clear();
/// format_tokens(800, &mut buf);
/// assert_eq!(buf, "800");
/// ```
pub fn format_tokens(value: u64, out: &mut String) {
    const SCALES: [(u64, u64, char); 3] = [
        (999_500_000, 1_000_000_000, 'B'),
        (999_500, 1_000_000, 'M'),
        (1_000, 1_000, 'K'),
    ];
    for (min, unit, suffix) in SCALES {
        if value >= min {
            if value < unit * 10 {
                let tenths = (value + unit / 20) / (unit / 10);
                let (whole, frac) = (tenths / 10, tenths % 10);
                let _ = if frac == 0 {
                    write!(out, "{whole}{suffix}")
                } else {
                    write!(out, "{whole}.{frac}{suffix}")
                };
            } else {
                write_with_commas(value.saturating_add(unit / 2) / unit, out);
                out.push(suffix);
            }
            return;
        }
    }
    let _ = write!(out, "{value}");
}

/// Formats a token count into a newly allocated compact string.
pub(crate) fn format_tokens_string(value: u64) -> String {
    let mut buf = String::with_capacity(8);
    format_tokens(value, &mut buf);
    buf
}

/// Formats a duration in seconds into a compact human-readable string (`45s`, `12m`, `3h10m`, `5d12h`).
pub(crate) fn format_duration_compact(secs: u64) -> String {
    let day = SECS_PER_DAY as u64;
    match secs {
        0..60 => format!("{secs}s"),
        60..SECS_PER_HOUR => format!("{}m", secs / 60),
        _ if secs < day => match (secs / SECS_PER_HOUR, (secs % SECS_PER_HOUR) / 60) {
            (h, 0) => format!("{h}h"),
            (h, m) => format!("{h}h{m}m"),
        },
        _ => match (secs / day, (secs % day) / SECS_PER_HOUR) {
            (d, 0) => format!("{d}d"),
            (d, h) => format!("{d}d{h}h"),
        },
    }
}

/// Truncates `s` to at most `max_cols` terminal display columns, appending `ellipsis` when truncated.
pub(crate) fn truncate_to_width(s: &str, max_cols: usize, ellipsis: &str) -> String {
    if s.width() <= max_cols {
        return s.to_string();
    }
    let ell_w = ellipsis.width();
    if max_cols == 0 {
        return String::new();
    }
    let mut out = String::new();
    let mut used = 0usize;
    let budget = if max_cols > ell_w {
        max_cols - ell_w
    } else {
        max_cols
    };
    for ch in s.chars() {
        let w = ch.width().unwrap_or(0);
        if used + w > budget {
            break;
        }
        out.push(ch);
        used += w;
    }
    if max_cols > ell_w {
        out.push_str(ellipsis);
    }
    out
}

/// Returns `raw` trimmed when non-empty.
pub(crate) fn trimmed_non_empty(raw: Option<&str>) -> Option<&str> {
    raw.map(str::trim).filter(|s| !s.is_empty())
}

/// Returns `true` when both optional strings are non-empty after trimming and differ ASCII case-insensitively.
pub(crate) fn ascii_values_conflict(a: Option<&str>, b: Option<&str>) -> bool {
    matches!(
        (trimmed_non_empty(a), trimmed_non_empty(b)),
        (Some(lhs), Some(rhs)) if !lhs.eq_ignore_ascii_case(rhs)
    )
}

/// Splits `raw` on non-ASCII-alphanumeric boundaries into lowercase non-empty tokens.
pub(crate) fn tokenize_alnum_lower(raw: &str) -> Vec<String> {
    raw.split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .map(str::to_ascii_lowercase)
        .collect()
}

/// Strips ANSI escapes and control characters, collapsing runs of whitespace into single spaces.
pub(crate) fn sanitize_inline_text(raw: &str) -> String {
    // Normalize non-CR/LF whitespace (`\t`, NEL, etc.) before `strip_ansi_escapes`,
    // whose VTE parser drops C0/C1 control characters other than `\n` and `\r`.
    let normalized: String = raw
        .chars()
        .map(|c| {
            if c.is_whitespace() && !matches!(c, ' ' | '\n' | '\r') {
                ' '
            } else {
                c
            }
        })
        .collect();
    let mut stripped = strip_ansi_escapes::strip_str(&normalized);
    stripped.retain(|c| c.is_whitespace() || !c.is_control());
    stripped.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_tokens_cases() {
        let mut s = String::new();
        format_tokens(0, &mut s);
        assert_eq!(s, "0");

        assert_eq!(format_tokens_string(999), "999");
        assert_eq!(format_tokens_string(1_000), "1K");
        assert_eq!(format_tokens_string(1_500), "1.5K");
        assert_eq!(format_tokens_string(1_950), "2K");
        assert_eq!(format_tokens_string(9_950), "10K");
        assert_eq!(format_tokens_string(10_499), "10K");
        assert_eq!(format_tokens_string(10_500), "11K");
        assert_eq!(format_tokens_string(512_000), "512K");
        assert_eq!(format_tokens_string(999_499), "999K");
        assert_eq!(format_tokens_string(999_500), "1M");
        assert_eq!(format_tokens_string(999_999), "1M");
        assert_eq!(format_tokens_string(1_000_000), "1M");
        assert_eq!(format_tokens_string(1_048_576), "1M");
        assert_eq!(format_tokens_string(1_234_567), "1.2M");
        assert_eq!(format_tokens_string(9_950_000), "10M");
        assert_eq!(format_tokens_string(2_000_000), "2M");
        assert_eq!(format_tokens_string(12_345_678), "12M");
        assert_eq!(format_tokens_string(999_499_999), "999M");
        assert_eq!(format_tokens_string(999_500_000), "1B");
        assert_eq!(format_tokens_string(999_999_999), "1B");
        assert_eq!(format_tokens_string(1_000_000_000), "1B");
        assert_eq!(format_tokens_string(1_338_000_000), "1.3B");
        assert_eq!(format_tokens_string(2_550_000_000), "2.6B");
        assert_eq!(format_tokens_string(9_950_000_000), "10B");
        assert_eq!(format_tokens_string(10_000_000_000), "10B");
        assert_eq!(format_tokens_string(1_234_500_000_000), "1,235B");
    }
}
