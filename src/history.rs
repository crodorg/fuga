//! Recently-played history: a capped, newest-first record of every playback
//! start (tracks and stations alike), persisted to
//! `$XDG_DATA_HOME/fuga/history.json` and browsed via the History tab.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::types::ItemDisplay;

/// Newest-first cap. Oldest entries drop off the end.
pub const HISTORY_CAP: usize = 500;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Source scheme ("local", "spotify", ...). Stored per entry because
    /// local URIs carry no scheme prefix.
    pub scheme: String,
    pub uri: String,
    pub display: ItemDisplay,
    /// Unix seconds of the (latest) playback start.
    pub at: u64,
}

/// Newest-first list of playback starts. `record` dedups consecutive repeats
/// of the same URI (a track on repeat, a station retuned) by refreshing the
/// timestamp instead of stacking entries.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct History {
    pub entries: Vec<HistoryEntry>,
}

impl History {
    pub fn load(path: &Path) -> Self {
        crate::app_state::load_json(path)
    }

    pub fn save(&self, path: &Path) {
        crate::app_state::save_json(self, path);
    }

    pub fn record(&mut self, scheme: &str, uri: &str, display: &ItemDisplay, at: u64) {
        if let Some(head) = self.entries.first_mut() {
            if head.uri == uri && head.scheme == scheme {
                head.at = at;
                return;
            }
        }
        self.entries.insert(
            0,
            HistoryEntry {
                scheme: scheme.to_string(),
                uri: uri.to_string(),
                display: display.clone(),
                at,
            },
        );
        self.entries.truncate(HISTORY_CAP);
    }
}

/// Canonical path for the history file: `$XDG_DATA_HOME/fuga/history.json`.
pub fn history_path(data_dir: &Path) -> PathBuf {
    data_dir.join("history.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disp(title: &str) -> ItemDisplay {
        ItemDisplay {
            title: title.into(),
            ..Default::default()
        }
    }

    #[test]
    fn records_newest_first() {
        let mut h = History::default();
        h.record("local", "a.mp3", &disp("A"), 1);
        h.record("radio", "radio:Lofi", &disp("Lofi"), 2);
        assert_eq!(h.entries.len(), 2);
        assert_eq!(h.entries[0].uri, "radio:Lofi");
        assert_eq!(h.entries[1].uri, "a.mp3");
    }

    #[test]
    fn dedups_consecutive_same_uri_refreshing_timestamp() {
        let mut h = History::default();
        h.record("local", "a.mp3", &disp("A"), 1);
        h.record("local", "a.mp3", &disp("A"), 5);
        assert_eq!(h.entries.len(), 1);
        assert_eq!(h.entries[0].at, 5);
        // Non-consecutive repeats DO stack (A, B, A = 3 entries).
        h.record("local", "b.mp3", &disp("B"), 6);
        h.record("local", "a.mp3", &disp("A"), 7);
        assert_eq!(h.entries.len(), 3);
    }

    #[test]
    fn same_uri_different_scheme_is_not_a_dup() {
        let mut h = History::default();
        h.record("local", "x", &disp("X"), 1);
        h.record("radio", "x", &disp("X"), 2);
        assert_eq!(h.entries.len(), 2);
    }

    #[test]
    fn caps_at_500_dropping_oldest() {
        let mut h = History::default();
        for i in 0..(HISTORY_CAP + 10) {
            h.record("local", &format!("t{i}.mp3"), &disp("T"), i as u64);
        }
        assert_eq!(h.entries.len(), HISTORY_CAP);
        // Newest survives at the head; the very first records dropped.
        assert_eq!(h.entries[0].uri, format!("t{}.mp3", HISTORY_CAP + 9));
        assert!(h.entries.iter().all(|e| e.uri != "t0.mp3"));
    }

    #[test]
    fn json_roundtrip() {
        let mut h = History::default();
        h.record("spotify", "spotify:track:123", &disp("Song"), 42);
        let s = serde_json::to_string(&h).unwrap();
        let back: History = serde_json::from_str(&s).unwrap();
        assert_eq!(back.entries.len(), 1);
        assert_eq!(back.entries[0].scheme, "spotify");
        assert_eq!(back.entries[0].at, 42);
    }

    #[test]
    fn load_missing_or_garbage_file_yields_empty() {
        let dir = std::env::temp_dir().join("fuga-history-test");
        let _ = std::fs::remove_dir_all(&dir);
        let p = history_path(&dir);
        assert!(History::load(&p).entries.is_empty());
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&p, "not json").unwrap();
        assert!(History::load(&p).entries.is_empty());
        let bad = dir.join("history.json.bad");
        assert_eq!(std::fs::read_to_string(bad).unwrap(), "not json");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("fuga-history-rt-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let p = history_path(&dir);
        let mut h = History::default();
        h.record("local", "a.mp3", &disp("A"), 7);
        h.save(&p);
        let back = History::load(&p);
        assert_eq!(back.entries.len(), 1);
        assert_eq!(back.entries[0].at, 7);
        assert!(
            !dir.join(format!("history.json.tmp.{}", std::process::id()))
                .exists()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
