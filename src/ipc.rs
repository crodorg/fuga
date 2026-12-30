//! Unix-socket control plane. The TUI binds a socket; `fuga <cmd>` invocations
//! connect, send a line, and read a one-line reply. Commands:
//!
//!   play <uri>      Push to queue, play immediately
//!   next            Advance queue
//!   prev            Previous track
//!   pause           Toggle pause
//!   stop            Stop current source
//!   vol <0..100>    Set master volume
//!   status          One-line "title | artist | elapsed/duration | scheme"
//!
//! Errors are reported as `err: <message>` so a script can detect failure
//! with `=~ ^err:`.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use anyhow::{Context, Result};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

pub fn socket_path() -> PathBuf {
    // Prefer $XDG_RUNTIME_DIR, but only when it actually points at a real
    // directory. Some environments export it as `/run/user/UID`, which doesn't
    // exist on macOS — using it there makes the bind fail and (since client and
    // server must agree on the path) breaks the control plane. Fall back to
    // /tmp so both ends resolve the same usable socket.
    if let Ok(rt) = std::env::var("XDG_RUNTIME_DIR") {
        let dir = PathBuf::from(rt);
        if dir.is_dir() {
            return dir.join("fuga.sock");
        }
    }
    let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
    PathBuf::from(format!("/tmp/fuga-{user}.sock"))
}

/// Socket paths in try order: the primary, then the `/tmp` fallback. Server
/// and client walk the same list so they always meet.
fn socket_paths() -> Vec<PathBuf> {
    let primary = socket_path();
    let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
    let fallback = PathBuf::from(format!("/tmp/fuga-{user}.sock"));
    let mut paths = vec![primary];
    if !paths.contains(&fallback) {
        paths.push(fallback);
    }
    paths
}

/// True when something accepts connections at `path`, i.e. another fuga is
/// live there. A leftover file from a crashed run refuses the connect.
fn socket_in_use(path: &Path) -> bool {
    std::os::unix::net::UnixStream::connect(path).is_ok()
}

fn my_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() }
}

/// True when a file exists at `path` and another user owns it. The `/tmp`
/// fallback sits in a world-writable dir: a squatter's socket must never be
/// trusted by the client or mistaken for a live fuga by the server.
fn foreign_owned(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).is_ok_and(|m| m.uid() != my_uid())
}

/// (path, dev, inode) of the socket this process bound, so shutdown removes
/// it only while it is still ours.
static BOUND: OnceLock<(PathBuf, u64, u64)> = OnceLock::new();

/// Remove the control socket on clean exit, but only if the file at the path
/// is still the one this process bound (same dev + inode).
pub fn remove_socket() {
    use std::os::unix::fs::MetadataExt;
    let Some((path, dev, ino)) = BOUND.get() else {
        return;
    };
    if let Ok(m) = std::fs::symlink_metadata(path) {
        if m.dev() == *dev && m.ino() == *ino {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Bind the control socket, trying the primary path then a `/tmp` fallback.
/// The primary (`$XDG_RUNTIME_DIR/fuga.sock`) can be unusable when the env var
/// points at a dir that doesn't exist on this OS (e.g. `/run/user/UID` on
/// macOS); falling back keeps `fuga <cmd>` working. Returns `None` if both
/// fail, or at once if another fuga is live on a path: unlinking its socket
/// would orphan it, and binding the fallback would split the control plane.
/// Caller MUST keep the request sender alive on `None` (see `serve`).
fn bind_socket() -> Option<UnixListener> {
    for path in socket_paths() {
        if foreign_owned(&path) {
            tracing::warn!("ipc: {} is owned by another user; skipping", path.display());
            continue;
        }
        if socket_in_use(&path) {
            tracing::error!(
                "ipc: another fuga is live on {}; this instance has no control socket",
                path.display()
            );
            return None;
        }
        let _ = std::fs::remove_file(&path); // stale-socket cleanup
        match UnixListener::bind(&path) {
            Ok(listener) => {
                // Restrict the control socket to the owner so no other local
                // user can connect and drive playback / trigger a yt-dlp run.
                // The XDG_RUNTIME_DIR path already sits in a 0700 per-user dir;
                // the /tmp fallback is world-writable, so tighten the socket.
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
                }
                {
                    use std::os::unix::fs::MetadataExt;
                    if let Ok(m) = std::fs::metadata(&path) {
                        let _ = BOUND.set((path.clone(), m.dev(), m.ino()));
                    }
                }
                tracing::info!("ipc listening on {}", path.display());
                return Some(listener);
            }
            Err(e) => tracing::warn!("ipc bind {} failed: {e}", path.display()),
        }
    }
    None
}

/// Commands wired into the TUI event loop. The reply slot lets the socket
/// reader synchronously hand back a result line.
pub struct IpcRequest {
    pub line: String,
    pub reply: oneshot::Sender<String>,
}

pub async fn serve(tx: UnboundedSender<IpcRequest>) -> Result<()> {
    let listener = match bind_socket() {
        Some(l) => l,
        None => {
            // Couldn't bind anywhere. Park forever HOLDING `tx` rather than
            // returning (which drops the sender, closes the receiver, and
            // busy-spins the main select! loop). The control plane is simply
            // unavailable; the TUI keeps working.
            tracing::error!("ipc: could not bind a control socket; `fuga <cmd>` disabled");
            let _keep = tx;
            std::future::pending::<()>().await;
            return Ok(());
        }
    };
    loop {
        let (stream, _addr) = match listener.accept().await {
            Ok(s) => s,
            Err(e) => {
                tracing::warn!("ipc accept: {e}");
                continue;
            }
        };
        // Only our own uid may drive playback. This also closes the window
        // between bind and the 0600 chmod on the /tmp fallback.
        match stream.peer_cred() {
            Ok(c) if c.uid() == my_uid() => {}
            other => {
                tracing::warn!("ipc: rejected peer {other:?}");
                continue;
            }
        }
        let tx = tx.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_client(stream, tx).await {
                tracing::debug!("ipc client: {e}");
            }
        });
    }
}

async fn handle_client(stream: UnixStream, tx: UnboundedSender<IpcRequest>) -> Result<()> {
    let (r, mut w) = stream.into_split();
    let mut reader = BufReader::new(r);
    let mut line = String::new();
    let n = reader.read_line(&mut line).await.context("read")?;
    if n == 0 {
        return Ok(());
    }
    let (rep_tx, rep_rx) = oneshot::channel();
    tx.send(IpcRequest {
        line: line.trim().to_string(),
        reply: rep_tx,
    })
    .map_err(|_| anyhow::anyhow!("ipc channel closed"))?;
    let reply = rep_rx
        .await
        .map_err(|_| anyhow::anyhow!("reply channel dropped"))?;
    w.write_all(reply.as_bytes()).await?;
    w.write_all(b"\n").await?;
    Ok(())
}

/// Client side: send one command, print response, exit.
pub async fn client_send(cmd: &str) -> Result<String> {
    // Mirror bind_socket: the server may sit on the /tmp fallback.
    let mut stream = None;
    let mut first_err = None;
    for path in socket_paths() {
        if foreign_owned(&path) {
            first_err.get_or_insert(anyhow::anyhow!(
                "{} is owned by another user",
                path.display()
            ));
            continue;
        }
        match UnixStream::connect(&path).await {
            Ok(s) if s.peer_cred().is_ok_and(|c| c.uid() == my_uid()) => {
                stream = Some(s);
                break;
            }
            Ok(_) => {
                first_err
                    .get_or_insert(anyhow::anyhow!("{}: peer is another user", path.display()));
            }
            Err(e) => {
                let e = anyhow::Error::new(e).context(format!("connect {}", path.display()));
                first_err.get_or_insert(e);
            }
        }
    }
    let Some(stream) = stream else {
        return Err(first_err.unwrap_or_else(|| anyhow::anyhow!("no socket path")));
    };
    let (r, mut w) = stream.into_split();
    w.write_all(cmd.as_bytes()).await?;
    w.write_all(b"\n").await?;
    drop(w);
    // Bound the reply: a hung or chatty server must not hang a status-bar poll.
    let mut reader = BufReader::new(r.take(64 * 1024));
    let mut line = String::new();
    tokio::time::timeout(
        std::time::Duration::from_secs(5),
        reader.read_line(&mut line),
    )
    .await
    .context("timed out waiting for fuga")??;
    Ok(line.trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn live_socket_is_detected_and_not_clobbered() {
        let dir = std::env::temp_dir().join(format!("fuga-ipc-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("fuga.sock");

        // A live listener: in use, and the check leaves it reachable.
        let listener = std::os::unix::net::UnixListener::bind(&path).unwrap();
        assert!(socket_in_use(&path));
        assert!(path.exists());
        assert!(std::os::unix::net::UnixStream::connect(&path).is_ok());

        // Listener gone, file left behind: stale, not in use.
        drop(listener);
        assert!(path.exists());
        assert!(!socket_in_use(&path));
        // No file at all: not in use.
        std::fs::remove_file(&path).unwrap();
        assert!(!socket_in_use(&path));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
