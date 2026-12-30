//! Session restore: queue, volume, shuffle/repeat, source mode and tab
//! survive a restart via `AppState::session`. Restore never auto-plays;
//! Space on the restored current item starts it (see `App::toggle_pause`).

use std::hash::{Hash, Hasher};

use crate::app::App;
use crate::app_state::{SavedItem, Session};
use crate::queue::{Queue, QueuedItem, RepeatMode};
use crate::types::{Category, SourceMode};

fn repeat_token(r: RepeatMode) -> &'static str {
    match r {
        RepeatMode::Off => "off",
        RepeatMode::All => "all",
        RepeatMode::Track => "track",
    }
}

fn repeat_from_token(s: &str) -> RepeatMode {
    match s {
        "all" => RepeatMode::All,
        "track" => RepeatMode::Track,
        _ => RepeatMode::Off,
    }
}

/// Capture the live session for the state file.
pub fn snapshot(app: &App) -> Session {
    let queue = app
        .queue
        .items()
        .iter()
        .enumerate()
        .map(|(i, q)| SavedItem {
            manual: app.queue.is_manual(i),
            scheme: q.source_scheme.to_string(),
            uri: q.uri.clone(),
            display: q.display.clone(),
        })
        .collect();
    Session {
        queue,
        current: app.queue.current_index(),
        volume: Some(app.master_volume),
        shuffle: app.shuffle,
        repeat: Some(repeat_token(app.repeat).to_string()),
        mode: Some(app.active_source.scheme().to_string()),
        tab: app.tabs.get(app.active_tab_idx).map(|c| c.id().to_string()),
    }
}

/// Cheap change detector: the run loop saves when this moves.
pub fn fingerprint(app: &App) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    app.queue.len().hash(&mut h);
    app.queue.current_index().hash(&mut h);
    app.queue.manual_count().hash(&mut h);
    app.queue.current().map(|q| q.uri.as_str()).hash(&mut h);
    app.master_volume.hash(&mut h);
    app.shuffle.hash(&mut h);
    repeat_token(app.repeat).hash(&mut h);
    app.active_source.scheme().hash(&mut h);
    app.active_tab_idx.hash(&mut h);
    h.finish()
}

/// Rebuild the queue, keeping only items whose scheme is in `schemes`.
/// `current` shifts to account for dropped items; a dropped current item
/// leaves no current. Manual flags travel with their items.
pub fn rebuild_queue(s: &Session, schemes: &[&'static str]) -> Queue {
    let mut items = Vec::with_capacity(s.queue.len());
    let mut current = None;
    for (i, it) in s.queue.iter().enumerate() {
        let Some(scheme) = schemes.iter().copied().find(|k| *k == it.scheme) else {
            continue;
        };
        if s.current == Some(i) {
            current = Some(items.len());
        }
        let item = QueuedItem {
            source_scheme: scheme,
            uri: it.uri.clone(),
            display: it.display.clone(),
        };
        items.push((item, it.manual));
    }
    Queue::from_saved(items, current)
}

/// Apply a saved session at startup. Nothing plays.
pub async fn restore(app: &mut App, s: Session) {
    let schemes: Vec<&'static str> = app.dispatcher.schemes().collect();
    app.queue = rebuild_queue(&s, &schemes);
    if let Some(v) = s.volume {
        app.master_volume = v.min(100);
    }
    app.shuffle = s.shuffle;
    if let Some(r) = s.repeat.as_deref() {
        app.repeat = repeat_from_token(r);
    }
    if let Some(mode) = s.mode.as_deref().and_then(SourceMode::from_scheme) {
        if app.dispatcher.get(mode.scheme()).is_some() {
            app.set_mode(mode).await;
        }
    }
    if let Some(cat) = s.tab.as_deref().and_then(Category::from_id) {
        if let Some(idx) = app.tabs.iter().position(|c| *c == cat) {
            app.active_tab_idx = idx;
        }
    }
    app.session_fp = fingerprint(app);
}

/// Save the state file when the session changed since the last save.
pub fn save_if_changed(app: &mut App) {
    if !app.restore_session {
        return;
    }
    let fp = fingerprint(app);
    if fp != app.session_fp {
        app.session_fp = fp;
        app.persist_state();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::AppState;
    use crate::types::ItemDisplay;

    fn tmp_path(tag: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!("fuga-session-{tag}-{}.json", std::process::id()))
    }

    fn saved(scheme: &str, uri: &str) -> SavedItem {
        SavedItem {
            manual: false,
            scheme: scheme.into(),
            uri: uri.into(),
            display: ItemDisplay {
                title: uri.into(),
                duration: Some(std::time::Duration::from_secs(61)),
                ..Default::default()
            },
        }
    }

    fn session() -> Session {
        Session {
            queue: vec![
                saved("local", "a"),
                saved("spotify", "spotify:track:b"),
                SavedItem {
                    manual: true,
                    ..saved("local", "c")
                },
            ],
            current: Some(0),
            volume: Some(42),
            shuffle: true,
            repeat: Some("track".into()),
            mode: Some("spotify".into()),
            tab: Some("albums".into()),
        }
    }

    #[test]
    fn app_state_round_trips_session() {
        let path = tmp_path("roundtrip");
        AppState {
            pinned: vec!["x".into()],
            session: Some(session()),
            ..Default::default()
        }
        .save(&path);
        let back = AppState::load(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(back.pinned, vec!["x".to_string()]);
        let s = back.session.expect("session");
        assert_eq!(s.queue.len(), 3);
        assert_eq!(s.queue[1].uri, "spotify:track:b");
        assert_eq!(
            s.queue[0].display.duration,
            Some(std::time::Duration::from_secs(61))
        );
        assert_eq!(s.current, Some(0));
        assert!(s.queue[2].manual);
        assert_eq!(s.volume, Some(42));
        assert!(s.shuffle);
        assert_eq!(s.repeat.as_deref(), Some("track"));
        assert_eq!(s.mode.as_deref(), Some("spotify"));
        assert_eq!(s.tab.as_deref(), Some("albums"));
    }

    #[test]
    fn old_format_state_still_loads() {
        let path = tmp_path("oldformat");
        std::fs::write(&path, r#"{"art_layout":"sidebar","pinned":["p"]}"#).unwrap();
        let s = AppState::load(&path);
        let _ = std::fs::remove_file(&path);
        assert_eq!(s.art_layout.as_deref(), Some("sidebar"));
        assert_eq!(s.pinned, vec!["p".to_string()]);
        assert!(s.session.is_none());
    }

    #[test]
    fn rebuild_drops_unregistered_sources_and_shifts_indices() {
        let q = rebuild_queue(&session(), &["local"]);
        let uris: Vec<&str> = q.items().iter().map(|i| i.uri.as_str()).collect();
        assert_eq!(uris, vec!["a", "c"]);
        assert_eq!(q.current_index(), Some(0));
        assert!(q.is_manual(1));
        assert_eq!(q.manual_count(), 1);
        assert_eq!(q.items()[0].source_scheme, "local");
    }

    #[test]
    fn rebuild_with_dropped_current_has_no_current() {
        let mut s = session();
        s.current = Some(1);
        let q = rebuild_queue(&s, &["local"]);
        assert_eq!(q.current_index(), None);
    }

    #[test]
    fn queue_from_saved_clamps_bad_current() {
        let entries = |n: usize| -> Vec<(QueuedItem, bool)> {
            (0..n)
                .map(|i| {
                    let item = QueuedItem {
                        source_scheme: "local",
                        uri: format!("u{i}"),
                        display: ItemDisplay::default(),
                    };
                    (item, i == 1)
                })
                .collect()
        };
        let q = Queue::from_saved(entries(2), Some(7));
        assert_eq!(q.current_index(), None);
        assert!(q.is_manual(1));
        let q = Queue::from_saved(entries(2), Some(0));
        assert_eq!(q.current_index(), Some(0));
        assert_eq!(q.manual_count(), 1);
        let q = Queue::from_saved(Vec::new(), Some(0));
        assert_eq!(q.current_index(), None);
    }

    #[test]
    fn repeat_tokens_round_trip() {
        for r in [RepeatMode::Off, RepeatMode::All, RepeatMode::Track] {
            assert_eq!(repeat_from_token(repeat_token(r)), r);
        }
    }
}
