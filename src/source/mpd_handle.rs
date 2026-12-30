//! Swappable MPD connection shared by every MPD-backed source (local, radio,
//! somafm, youtube) plus the supervisor task that reconnects with backoff.
//!
//! The sources hold an [`MpdHandle`] instead of a bare `Client`. While MPD is
//! down the handle is empty and every call fails fast with [`OFFLINE`]; the
//! supervisor swaps a fresh client in once MPD answers again and tells the app
//! loop through an [`MpdLink`] channel.

use std::sync::{Arc, RwLock};
use std::time::Duration;

use anyhow::{Context, Result};
use mpd_client::client::{Client, ConnectionEvent, ConnectionEvents, Subsystem};
use mpd_client::commands;
use tokio::net::TcpStream;
use tokio::sync::mpsc::UnboundedSender;

/// Error text for any MPD call made while disconnected.
pub const OFFLINE: &str = "MPD offline (is mpd running?)";

const BACKOFF_START: Duration = Duration::from_secs(1);
const BACKOFF_CAP: Duration = Duration::from_secs(30);

/// Cheap-clone handle to the current MPD client, or none while offline.
#[derive(Clone, Default)]
pub struct MpdHandle {
    inner: Arc<RwLock<Option<Client>>>,
}

impl MpdHandle {
    pub fn new(client: Option<Client>) -> Self {
        Self {
            inner: Arc::new(RwLock::new(client)),
        }
    }

    /// The live client, or an `OFFLINE` error. `Client` is a cheap clone.
    pub fn get(&self) -> Result<Client> {
        self.read().ok_or_else(|| anyhow::anyhow!(OFFLINE))
    }

    pub fn is_online(&self) -> bool {
        self.read().is_some()
    }

    fn read(&self) -> Option<Client> {
        // A poisoned lock still holds a valid Option<Client>.
        match self.inner.read() {
            Ok(g) => g.clone(),
            Err(p) => p.into_inner().clone(),
        }
    }

    fn set(&self, client: Option<Client>) {
        match self.inner.write() {
            Ok(mut g) => *g = client,
            Err(p) => *p.into_inner() = client,
        }
    }
}

/// Connection parameters, kept so the supervisor can redial.
#[derive(Clone)]
pub struct MpdAddr {
    pub host: String,
    pub port: u16,
    pub password: Option<String>,
}

/// Dial MPD once and run the handshake.
pub async fn dial(addr: &MpdAddr) -> Result<(Client, ConnectionEvents)> {
    let stream = TcpStream::connect((addr.host.as_str(), addr.port))
        .await
        .with_context(|| format!("connecting to MPD at {}:{}", addr.host, addr.port))?;
    let (client, events) = Client::connect_with_password_opt(stream, addr.password.as_deref())
        .await
        .map_err(|e| anyhow::anyhow!("MPD handshake failed: {e:?}"))?;
    // fuga feeds MPD a one-song playlist per track and advances on
    // Playing->Stopped. repeat/single/random would loop that song and
    // stall the queue, so force them off on every (re)connect. Consume is
    // harmless.
    let modes = client
        .command_list((
            commands::SetRepeat(false),
            commands::SetRandom(false),
            commands::SetSingle(commands::SingleMode::Disabled),
        ))
        .await;
    match modes {
        Ok(_) => tracing::debug!("mpd: repeat/random/single set to 0"),
        Err(e) => tracing::warn!("mpd: could not reset playback modes: {e:?}"),
    }
    Ok((client, events))
}

/// What the supervisor reports to the app loop.
#[derive(Debug)]
pub enum MpdLink {
    /// The `player` subsystem changed.
    PlayerChanged,
    /// The connection dropped; the handle is now empty.
    Lost(String),
    /// A fresh client is live in the handle.
    Reconnected,
}

/// Delay before reconnect attempt `attempt` (0-based): 1s, 2s, 4s … capped at 30s.
pub fn backoff(attempt: u32) -> Duration {
    BACKOFF_START
        .checked_mul(1u32 << attempt.min(5))
        .unwrap_or(BACKOFF_CAP)
        .min(BACKOFF_CAP)
}

/// Own the MPD event stream for the process lifetime. Forwards player
/// changes, and on loss empties the handle and redials with backoff.
/// `events` is `None` when the startup connect failed.
pub fn spawn_supervisor(
    handle: MpdHandle,
    addr: MpdAddr,
    mut events: Option<ConnectionEvents>,
    tx: UnboundedSender<MpdLink>,
) {
    tokio::spawn(async move {
        loop {
            if let Some(mut ev) = events.take() {
                let reason = loop {
                    match ev.next().await {
                        Some(ConnectionEvent::SubsystemChange(Subsystem::Player)) => {
                            if tx.send(MpdLink::PlayerChanged).is_err() {
                                return;
                            }
                        }
                        Some(ConnectionEvent::SubsystemChange(_)) => {}
                        Some(ConnectionEvent::ConnectionClosed(e)) => break format!("{e:?}"),
                        None => break "stream ended".to_owned(),
                    }
                };
                tracing::warn!("MPD connection lost: {reason}");
                handle.set(None);
                if tx.send(MpdLink::Lost(reason)).is_err() {
                    return;
                }
            }
            let mut attempt = 0u32;
            let (client, ev) = loop {
                tokio::time::sleep(backoff(attempt)).await;
                if tx.is_closed() {
                    return;
                }
                match dial(&addr).await {
                    Ok(pair) => break pair,
                    Err(e) => tracing::debug!("MPD reconnect attempt {attempt}: {e:#}"),
                }
                attempt = attempt.saturating_add(1);
            };
            tracing::info!("MPD reconnected");
            handle.set(Some(client));
            events = Some(ev);
            if tx.send(MpdLink::Reconnected).is_err() {
                return;
            }
        }
    });
}

/// How the app reacts to an MPD `error` seen in a status poll.
#[derive(Debug, PartialEq, Eq)]
pub enum MpdErrorAction {
    /// Error predates anything fuga played (first poll): clear it quietly.
    ClearSilently,
    /// A play of ours failed: clear, count it, and skip or halt.
    PlayFailure,
}

/// Map an MPD status error to an action. `had_playback` is false on the
/// first poll, before fuga observed any state of its own.
pub fn error_action(error: Option<&str>, had_playback: bool) -> Option<MpdErrorAction> {
    error.map(|_| {
        if had_playback {
            MpdErrorAction::PlayFailure
        } else {
            MpdErrorAction::ClearSilently
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_then_caps() {
        let secs: Vec<u64> = (0..9).map(|a| backoff(a).as_secs()).collect();
        assert_eq!(secs, vec![1, 2, 4, 8, 16, 30, 30, 30, 30]);
        assert_eq!(backoff(u32::MAX), BACKOFF_CAP);
    }

    #[test]
    fn empty_handle_reports_offline() {
        let h = MpdHandle::new(None);
        assert!(!h.is_online());
        assert_eq!(h.get().unwrap_err().to_string(), OFFLINE);
    }

    #[test]
    fn error_maps_to_action() {
        assert_eq!(error_action(None, true), None);
        assert_eq!(
            error_action(Some("404"), false),
            Some(MpdErrorAction::ClearSilently)
        );
        assert_eq!(
            error_action(Some("404"), true),
            Some(MpdErrorAction::PlayFailure)
        );
    }
}
