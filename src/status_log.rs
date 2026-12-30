//! Status-toast severity and the ring buffer of recent messages shown by
//! the `:messages` overlay.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Severity {
    #[default]
    Info,
    Error,
}

impl Severity {
    /// Guess severity from wording, for the many `set_status` call sites
    /// that report failures without going through `set_error`.
    pub fn classify(msg: &str) -> Self {
        let lower = msg.to_ascii_lowercase();
        if lower.starts_with("error") || lower.contains("failed") {
            Severity::Error
        } else {
            Severity::Info
        }
    }

    /// How long the toast stays up. Errors linger so they get read.
    pub fn timeout(self) -> Duration {
        match self {
            Severity::Info => Duration::from_secs(3),
            Severity::Error => Duration::from_secs(8),
        }
    }
}

#[derive(Debug, Clone)]
pub struct LogEntry {
    pub at: Instant,
    pub severity: Severity,
    pub text: String,
}

/// Last `CAP` status messages, oldest first.
#[derive(Debug, Default)]
pub struct StatusLog {
    entries: VecDeque<LogEntry>,
}

impl StatusLog {
    pub const CAP: usize = 50;

    pub fn push(&mut self, severity: Severity, text: String) {
        if self.entries.len() == Self::CAP {
            self.entries.pop_front();
        }
        self.entries.push_back(LogEntry {
            at: Instant::now(),
            severity,
            text,
        });
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &LogEntry> {
        self.entries.iter()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Compact age like `5s`, `3m`, `2h` for the overlay's timestamp column.
pub fn fmt_age(d: Duration) -> String {
    let s = d.as_secs();
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else {
        format!("{}h", s / 3600)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_last_cap_in_order() {
        let mut log = StatusLog::default();
        for i in 0..(StatusLog::CAP + 7) {
            log.push(Severity::Info, format!("m{i}"));
        }
        assert_eq!(log.len(), StatusLog::CAP);
        let texts: Vec<&str> = log.iter().map(|e| e.text.as_str()).collect();
        assert_eq!(texts.first(), Some(&"m7"));
        assert_eq!(texts.last(), Some(&"m56"));
    }

    #[test]
    fn classify_and_timeouts() {
        assert_eq!(Severity::classify("Error: boom"), Severity::Error);
        assert_eq!(Severity::classify("play failed: x"), Severity::Error);
        assert_eq!(Severity::classify("queued: song"), Severity::Info);
        assert!(Severity::Error.timeout() > Severity::Info.timeout());
    }

    #[test]
    fn age_format() {
        assert_eq!(fmt_age(Duration::from_secs(5)), "5s");
        assert_eq!(fmt_age(Duration::from_secs(185)), "3m");
        assert_eq!(fmt_age(Duration::from_secs(7300)), "2h");
    }
}
