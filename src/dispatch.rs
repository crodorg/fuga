use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow};

use crate::history::History;
use crate::queue::{Queue, QueuedItem, RepeatMode};
use crate::source::MusicSource;

pub struct Dispatcher {
    sources: HashMap<&'static str, Arc<dyn MusicSource>>,
    active_scheme: Option<&'static str>,
    /// Recently-played record + its file path. `None` until `enable_history`
    /// (tests and callers that don't care skip it).
    history: Option<(History, std::path::PathBuf)>,
    /// Play generation: bumped by every `start_play` and every `stop`. A
    /// spawned play whose generation is no longer current is superseded.
    generation: Arc<AtomicU64>,
    /// Serializes the audible part of a play (stop prev + play) across
    /// spawned plays and holds the scheme that is actually sounding. It can
    /// run ahead of `active_scheme`, which the event loop sets on PlayStarted.
    sounding: Arc<tokio::sync::Mutex<Option<&'static str>>>,
    /// Generation of the play still loading (set by `start_play`, cleared
    /// by `finish_play`, `clear_pending` or `stop`).
    pending: Option<u64>,
}

/// Upper bound on one source's `play` call, so a hung source cannot hold
/// the `sounding` lock forever.
const PLAY_TIMEOUT: Duration = Duration::from_secs(10);

/// True when a play started at `mine` is still the newest one. Pure so the
/// supersede rule is unit-testable.
pub fn is_current(mine: u64, current: u64) -> bool {
    mine == current
}

/// Outcome of a spawned play future.
#[derive(Debug, PartialEq, Eq)]
pub enum PlayOutcome {
    /// The source is playing the item.
    Started,
    /// A newer play (or a stop) took over before this one reached the
    /// source; nothing was played.
    Superseded,
}

impl Dispatcher {
    pub fn new() -> Self {
        Self {
            sources: HashMap::new(),
            active_scheme: None,
            history: None,
            generation: Arc::new(AtomicU64::new(0)),
            sounding: Arc::new(tokio::sync::Mutex::new(None)),
            pending: None,
        }
    }

    /// Load (or start) the recently-played history persisted at `path`.
    /// Every successful `play` records into it from then on.
    pub fn enable_history(&mut self, path: std::path::PathBuf) {
        self.history = Some((History::load(&path), path));
    }

    pub fn history(&self) -> Option<&History> {
        self.history.as_ref().map(|(h, _)| h)
    }

    pub fn register(&mut self, source: Arc<dyn MusicSource>) {
        self.sources.insert(source.scheme(), source);
    }

    pub fn get(&self, scheme: &str) -> Option<&Arc<dyn MusicSource>> {
        self.sources.get(scheme)
    }

    pub fn schemes(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.sources.keys().copied()
    }

    pub fn active_scheme(&self) -> Option<&'static str> {
        self.active_scheme
    }

    /// The scheme that actually sounds: the routing truth for pause,
    /// resume, seek, volume and the status poll. `None` while a play holds
    /// the lock in its audible step; callers treat that as loading.
    pub fn sounding_scheme(&self) -> Option<&'static str> {
        self.sounding.try_lock().ok().and_then(|g| *g)
    }

    /// The source behind `sounding_scheme`.
    pub fn sounding_source(&self) -> Option<Arc<dyn MusicSource>> {
        self.sounding_scheme()
            .and_then(|s| self.sources.get(s))
            .cloned()
    }

    /// Generation of a play still loading, if any.
    pub fn pending(&self) -> Option<u64> {
        self.pending
    }

    /// A play at `generation` failed; it no longer loads.
    pub fn clear_pending(&mut self, generation: u64) {
        if self.pending == Some(generation) {
            self.pending = None;
        }
    }

    /// Current play generation (see `start_play`).
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    /// Begin playing `item` without blocking the caller. Bumps the play
    /// generation and returns it with a `'static` future that does the slow
    /// work (resolve, stop the previous source on a scheme change, play).
    /// The caller spawns the future and calls `finish_play` with the
    /// generation once it reports `Started`.
    ///
    /// Guarantee: the audible step runs under the `sounding` lock and only
    /// if the generation is still current once the lock is held. A play
    /// superseded during its resolve never touches a source. A play
    /// superseded after its check finishes first; the newer play then waits
    /// for the lock and replaces or stops it. So the last generation to win
    /// the lock decides what sounds, and that is the newest one.
    pub fn start_play(
        &mut self,
        item: &QueuedItem,
        volume: u8,
    ) -> Result<(
        u64,
        impl Future<Output = Result<PlayOutcome>> + Send + 'static,
    )> {
        let next = self
            .sources
            .get(item.source_scheme)
            .ok_or_else(|| anyhow!("unknown source scheme: {}", item.source_scheme))?
            .clone();
        let mine = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
        self.pending = Some(mine);
        let generation = self.generation.clone();
        let sounding = self.sounding.clone();
        let sources = self.sources.clone();
        let scheme = item.source_scheme;
        let uri = item.uri.clone();
        let fut = async move {
            if !is_current(mine, generation.load(Ordering::SeqCst)) {
                return Ok(PlayOutcome::Superseded);
            }
            let playable = next.resolve(&uri).await?;
            let mut guard = sounding.lock().await;
            if !is_current(mine, generation.load(Ordering::SeqCst)) {
                return Ok(PlayOutcome::Superseded);
            }
            // Stop must complete (or time-out internally) before next.play to
            // avoid double audio when sources share an output device.
            if let Some(prev_scheme) = *guard {
                if prev_scheme != scheme {
                    if let Some(prev) = sources.get(prev_scheme) {
                        // A failed stop keeps the guard: the previous source
                        // may still sound, so starting the next one would
                        // play both. Fail this play instead.
                        prev.stop()
                            .await
                            .map_err(|e| e.context(format!("stop {prev_scheme}")))?;
                    }
                    *guard = None;
                }
            }
            let played = match tokio::time::timeout(PLAY_TIMEOUT, next.play(&playable)).await {
                Ok(r) => r,
                Err(_) => Err(anyhow!("{scheme}: play timed out")),
            };
            if let Err(e) = played {
                // Best-effort: a half-started play must not keep sounding.
                let _ = next.stop().await;
                *guard = None;
                return Err(e);
            }
            *guard = Some(scheme);
            // Cross-source volume consistency: re-assert the master volume on each play.
            let _ = next.set_volume(volume).await;
            Ok(PlayOutcome::Started)
        };
        Ok((mine, fut))
    }

    /// Apply a started play on the event loop: set the active scheme and
    /// record history. Returns false (and changes nothing) for a stale
    /// generation.
    pub fn finish_play(&mut self, generation: u64, item: &QueuedItem) -> bool {
        if !is_current(generation, self.generation()) {
            return false;
        }
        self.pending = None;
        self.active_scheme = Some(item.source_scheme);
        if let Some((h, path)) = self.history.as_mut() {
            let at = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0);
            h.record(item.source_scheme, &item.uri, &item.display, at);
            h.save(path);
        }
        true
    }

    /// Play the given queued item inline (awaits resolve + play). Stops any
    /// prior source if scheme changed. The UI uses `start_play` instead.
    pub async fn play(&mut self, item: &QueuedItem, volume: u8) -> Result<()> {
        let (generation, fut) = self.start_play(item, volume)?;
        if fut.await? == PlayOutcome::Started {
            self.finish_play(generation, item);
        }
        Ok(())
    }

    /// Pause what sounds. A no-op while a play is loading.
    pub async fn pause(&self) -> Result<()> {
        if self.pending.is_some() {
            return Ok(());
        }
        if let Some(s) = self.sounding_source() {
            s.pause().await?;
        }
        Ok(())
    }

    /// Resume what sounds. A no-op while a play is loading.
    pub async fn resume(&self) -> Result<()> {
        if self.pending.is_some() {
            return Ok(());
        }
        if let Some(s) = self.sounding_source() {
            s.resume().await?;
        }
        Ok(())
    }

    /// Stop playback. Also supersedes any in-flight `start_play`, and waits
    /// for one already inside its audible step so it cannot start after this.
    /// A failed stop keeps the sounding scheme, so a retry targets it again.
    pub async fn stop(&mut self) -> Result<()> {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.pending = None;
        let mut guard = self.sounding.lock().await;
        let scheme = (*guard).or(self.active_scheme);
        if let Some(s) = scheme.and_then(|s| self.sources.get(s)) {
            s.stop().await?;
        }
        *guard = None;
        self.active_scheme = None;
        Ok(())
    }

    pub async fn advance(&mut self, queue: &mut Queue, volume: u8) -> Result<()> {
        if let Some(item) = queue.advance().cloned() {
            self.play(&item, volume).await?;
        }
        Ok(())
    }

    /// Advance honoring the repeat setting. Shuffle lives in the queue order
    /// itself (see `Queue::shuffle_upcoming`), so it needs no flag here.
    pub async fn advance_with(
        &mut self,
        queue: &mut Queue,
        repeat: RepeatMode,
        volume: u8,
    ) -> Result<()> {
        if let Some(item) = queue.advance_with(repeat).cloned() {
            self.play(&item, volume).await?;
        }
        Ok(())
    }

    /// Step back one item; `repeat = All` wraps from the first to the last.
    pub async fn previous(
        &mut self,
        queue: &mut Queue,
        repeat: RepeatMode,
        volume: u8,
    ) -> Result<()> {
        if let Some(item) = queue.back(repeat).cloned() {
            self.play(&item, volume).await?;
        }
        Ok(())
    }
}

impl Default for Dispatcher {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_newest_generation_is_current() {
        assert!(is_current(3, 3));
        assert!(!is_current(2, 3));
        assert!(!is_current(1, 3));
    }

    #[test]
    fn start_play_unknown_scheme_errors_without_bump() {
        let mut d = Dispatcher::new();
        assert_eq!(d.generation(), 0);
        // Unknown scheme: no bump, error.
        let qi = QueuedItem {
            source_scheme: "nope",
            uri: "x".into(),
            display: Default::default(),
        };
        assert!(d.start_play(&qi, 50).is_err());
        assert_eq!(d.generation(), 0);
    }

    #[tokio::test]
    async fn stop_bumps_generation_so_finish_is_stale() {
        let mut d = Dispatcher::new();
        let qi = QueuedItem {
            source_scheme: "nope",
            uri: "x".into(),
            display: Default::default(),
        };
        let g = d.generation();
        assert!(d.finish_play(g, &qi));
        assert_eq!(d.active_scheme(), Some("nope"));
        d.stop().await.unwrap();
        assert!(!d.finish_play(g, &qi));
        assert_eq!(d.active_scheme(), None);
    }

    use crate::types::{Entry, Item, Playable};
    use std::sync::atomic::AtomicBool;

    /// Minimal source: `stop` fails while `fail_stop` is set.
    struct Fake {
        scheme: &'static str,
        fail_stop: AtomicBool,
    }

    #[async_trait::async_trait]
    impl MusicSource for Fake {
        fn scheme(&self) -> &'static str {
            self.scheme
        }
        fn display_name(&self) -> &'static str {
            self.scheme
        }
        async fn search(&self, _query: &str) -> Result<Vec<Item>> {
            Ok(vec![])
        }
        async fn browse(&self, _path: &str) -> Result<Vec<Entry>> {
            Ok(vec![])
        }
        async fn resolve(&self, uri: &str) -> Result<Playable> {
            Ok(Playable::Url(uri.into()))
        }
        async fn play(&self, _playable: &Playable) -> Result<()> {
            Ok(())
        }
        async fn stop(&self) -> Result<()> {
            if self.fail_stop.load(Ordering::SeqCst) {
                return Err(anyhow!("stop failed"));
            }
            Ok(())
        }
    }

    fn fake(d: &mut Dispatcher, scheme: &'static str, fail_stop: bool) -> Arc<Fake> {
        let f = Arc::new(Fake {
            scheme,
            fail_stop: AtomicBool::new(fail_stop),
        });
        d.register(f.clone());
        f
    }

    fn item(scheme: &'static str) -> QueuedItem {
        QueuedItem {
            source_scheme: scheme,
            uri: "x".into(),
            display: Default::default(),
        }
    }

    #[tokio::test]
    async fn stop_keeps_sounding_on_stop_error() {
        let mut d = Dispatcher::new();
        let f = fake(&mut d, "a", true);
        d.play(&item("a"), 50).await.unwrap();
        assert_eq!(d.sounding_scheme(), Some("a"));
        assert!(d.stop().await.is_err());
        assert_eq!(d.sounding_scheme(), Some("a"));
        f.fail_stop.store(false, Ordering::SeqCst);
        d.stop().await.unwrap();
        assert_eq!(d.sounding_scheme(), None);
    }

    #[tokio::test]
    async fn failed_cross_scheme_stop_fails_the_play() {
        let mut d = Dispatcher::new();
        fake(&mut d, "a", true);
        fake(&mut d, "b", false);
        d.play(&item("a"), 50).await.unwrap();
        assert!(d.play(&item("b"), 50).await.is_err());
        assert_eq!(d.sounding_scheme(), Some("a"));
    }

    #[tokio::test]
    async fn pending_set_by_start_cleared_by_finish_fail_and_stop() {
        let mut d = Dispatcher::new();
        fake(&mut d, "a", false);
        let (g, _fut) = d.start_play(&item("a"), 50).unwrap();
        assert_eq!(d.pending(), Some(g));
        assert!(d.finish_play(g, &item("a")));
        assert_eq!(d.pending(), None);

        let (g1, _f1) = d.start_play(&item("a"), 50).unwrap();
        let (g2, _f2) = d.start_play(&item("a"), 50).unwrap();
        d.clear_pending(g1); // stale failure: keeps the newer load
        assert_eq!(d.pending(), Some(g2));
        d.clear_pending(g2);
        assert_eq!(d.pending(), None);

        let _ = d.start_play(&item("a"), 50).unwrap();
        d.stop().await.unwrap();
        assert_eq!(d.pending(), None);
    }

    #[tokio::test]
    async fn sounding_scheme_is_none_while_locked() {
        let mut d = Dispatcher::new();
        fake(&mut d, "a", false);
        d.play(&item("a"), 50).await.unwrap();
        assert_eq!(d.sounding_scheme(), Some("a"));
        let held = d.sounding.clone();
        let _g = held.lock().await;
        assert_eq!(d.sounding_scheme(), None);
        assert!(d.sounding_source().is_none());
    }
}
