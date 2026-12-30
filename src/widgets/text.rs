//! Display-width-aware text helpers. Terminal cells, not chars: CJK and most
//! emoji take two cells, combining marks take zero.

use std::time::Duration;

use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// `m:ss` under an hour, `h:mm:ss` from an hour up (never `75:03`).
pub fn fmt_duration(d: Duration) -> String {
    let secs = d.as_secs();
    let (h, m, s) = (secs / 3600, secs / 60 % 60, secs % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

/// Display width of `s` in terminal cells.
pub fn width(s: &str) -> usize {
    UnicodeWidthStr::width(s)
}

/// Truncate `s` to fit in `w` cells. On overflow, keep as many leading chars
/// as fit in `w - 1` cells and append `…`, so the result never exceeds `w`.
pub fn truncate_to_width(s: &str, w: usize) -> String {
    if w == 0 {
        return String::new();
    }
    if width(s) <= w {
        return s.to_string();
    }
    let budget = w - 1;
    let mut used = 0;
    let mut out = String::new();
    for c in s.chars() {
        let cw = c.width().unwrap_or(0);
        if used + cw > budget {
            break;
        }
        used += cw;
        out.push(c);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ascii_fits_and_overflows() {
        assert_eq!(truncate_to_width("hello", 10), "hello");
        assert_eq!(truncate_to_width("hello world", 6), "hello…");
    }

    #[test]
    fn exact_fit_is_untouched() {
        assert_eq!(truncate_to_width("hello", 5), "hello");
        assert_eq!(truncate_to_width("日本語", 6), "日本語");
    }

    #[test]
    fn cjk_counts_two_cells() {
        let t = truncate_to_width("日本語の歌", 6);
        assert_eq!(t, "日本…");
        assert!(width(&t) <= 6);
        // Odd budget: a wide char that would straddle the edge is dropped.
        let t = truncate_to_width("日本語の歌", 4);
        assert_eq!(t, "日…");
        assert_eq!(width(&t), 3);
    }

    #[test]
    fn emoji_counts_two_cells() {
        let t = truncate_to_width("🎵🎵🎵 song", 5);
        assert_eq!(t, "🎵🎵…");
        assert_eq!(width(&t), 5);
    }

    #[test]
    fn duration_format() {
        let f = |s| fmt_duration(Duration::from_secs(s));
        assert_eq!(f(0), "0:00");
        assert_eq!(f(75), "1:15");
        assert_eq!(f(3599), "59:59");
        assert_eq!(f(3600), "1:00:00");
        assert_eq!(f(4503), "1:15:03");
        assert_eq!(f(36_000 + 61), "10:01:01");
    }

    #[test]
    fn tiny_widths() {
        assert_eq!(truncate_to_width("hello", 0), "");
        assert_eq!(truncate_to_width("hello", 1), "…");
        assert_eq!(truncate_to_width("h", 1), "h");
        assert_eq!(truncate_to_width("日", 1), "…");
        assert_eq!(truncate_to_width("", 0), "");
    }
}
