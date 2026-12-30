//! Minimal cross-run state file. Currently tracks just whether the now-
//! playing art is collapsed; expand as more bits of UI need to survive
//! restarts.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct AppState {
    /// Legacy flag from when the art panel had only big/collapsed. Still
    /// written (mirrors `art_layout == "collapsed"`) so an older binary
    /// keeps restoring the collapse; superseded by `art_layout` on load.
    #[serde(default)]
    pub art_collapsed: bool,
    /// Now-playing art layout: "expanded" | "collapsed" | "sidebar". When
    /// absent (state written by a pre-sidebar build), load falls back to
    /// `art_collapsed`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub art_layout: Option<String>,
    /// URIs the user has pinned. Sort routines surface these to the top
    /// of every browse view regardless of the active axis.
    #[serde(default)]
    pub pinned: Vec<String>,
    /// Queue, playback mode and navigation from the last run. Absent in
    /// state files from older builds, or when `[ui] restore_session` is off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<Session>,
}

/// Session bits restored at startup (see `crate::session`).
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    pub queue: Vec<SavedItem>,
    pub current: Option<usize>,
    pub volume: Option<u8>,
    pub shuffle: bool,
    /// "off" | "all" | "track".
    pub repeat: Option<String>,
    /// Source mode scheme, e.g. "spotify".
    pub mode: Option<String>,
    /// Active tab id, e.g. "albums".
    pub tab: Option<String>,
}

/// A queue entry on disk. `scheme` maps back to a registered source on load.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedItem {
    /// Queued with `a` ("play next"); see `Queue::is_manual`.
    #[serde(default)]
    pub manual: bool,
    pub scheme: String,
    pub uri: String,
    pub display: crate::types::ItemDisplay,
}

impl AppState {
    pub fn load(path: &Path) -> Self {
        load_json(path)
    }

    pub fn save(&self, path: &Path) {
        save_json(self, path);
    }
}

/// Load a JSON state file, defaulting when it is missing. A file that exists
/// but fails to parse is copied to `<name>.bad` first: the next save
/// overwrites the original, and the user's data must stay recoverable.
pub(crate) fn load_json<T: serde::de::DeserializeOwned + Default>(path: &Path) -> T {
    // Only a missing file means "no state yet". Any other read error (EIO,
    // EACCES, invalid UTF-8) goes through the backup branch, or the next
    // save would overwrite data we merely failed to read.
    let parsed = match std::fs::read_to_string(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return T::default(),
        Err(e) => Err(e.to_string()),
        Ok(s) => serde_json::from_str(&s).map_err(|e| e.to_string()),
    };
    match parsed {
        Ok(v) => v,
        Err(e) => {
            let bad = sibling(path, "bad");
            let kept = std::fs::copy(path, &bad).is_ok();
            tracing::warn!(
                "{} unreadable ({e}); using defaults, original {} {}",
                path.display(),
                if kept {
                    "kept at"
                } else {
                    "could NOT be copied to"
                },
                bad.display()
            );
            T::default()
        }
    }
}

/// Serialize to JSON and write atomically (see `write_atomic`). Errors are
/// logged, never fatal: state files are best-effort.
pub(crate) fn save_json<T: Serialize>(value: &T, path: &Path) {
    let res = serde_json::to_vec(value)
        .map_err(std::io::Error::from)
        .and_then(|bytes| write_atomic(path, &bytes));
    if let Err(e) = res {
        tracing::warn!("saving {} failed: {e}", path.display());
    }
}

/// Write to `<name>.tmp` in the same dir, then rename over `path`. A crash
/// mid-write leaves the old file intact instead of a truncated one.
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Per-pid tmp name: two live instances must not truncate each other's
    // half-written file. sync_all before rename so a power loss can't leave a
    // zero-length file in place of the old one.
    let tmp = sibling(path, &format!("tmp.{}", std::process::id()));
    let res = (|| {
        use std::io::Write;
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    res
}

/// `dir/name.ext` → `dir/name.ext.<suffix>`.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".");
    name.push(suffix);
    path.with_file_name(name)
}

/// Canonical path for the state file: `$XDG_DATA_HOME/fuga/state.json`.
pub fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("state.json")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("fuga-state-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn save_load_roundtrip_leaves_no_tmp() {
        let dir = tmpdir("rt");
        let p = state_path(&dir);
        let st = AppState {
            pinned: vec!["a.mp3".into(), "radio:Lofi".into()],
            ..Default::default()
        };
        st.save(&p);
        assert_eq!(AppState::load(&p).pinned, st.pinned);
        assert!(
            !dir.join(format!("state.json.tmp.{}", std::process::id()))
                .exists()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_file_is_preserved_as_bad() {
        let dir = tmpdir("bad");
        std::fs::create_dir_all(&dir).unwrap();
        let p = state_path(&dir);
        std::fs::write(&p, r#"{"pinned":["keep-me""#).unwrap();
        assert!(AppState::load(&p).pinned.is_empty());
        let bad = std::fs::read_to_string(dir.join("state.json.bad")).unwrap();
        assert!(bad.contains("keep-me"));
        // A save after the failed load must not touch the backup.
        AppState::default().save(&p);
        assert!(dir.join("state.json.bad").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
