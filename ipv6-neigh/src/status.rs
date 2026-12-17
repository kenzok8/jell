//! Local Unix-socket runtime status query: daemon listener task and CLI client.

use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use log::warn;
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio::time;

/// Number of snapshots that may wait for the daemon's main loop.
pub(crate) const REQUEST_QUEUE_CAPACITY: usize = 8;
/// Maximum number of status client connections served concurrently.
const MAX_CONCURRENT_CONNECTIONS: usize = 16;
const IO_TIMEOUT: Duration = Duration::from_secs(2);

/// One-shot responder supplied by a client connection to the main loop.
pub(crate) type StatusRequest = oneshot::Sender<Value>;

/// Removes a bound status socket file, but only while the path still refers to
/// the socket this daemon created.
struct SocketFileGuard {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl SocketFileGuard {
    fn new(path: &Path, metadata: &std::fs::Metadata) -> Self {
        Self {
            path: path.to_path_buf(),
            dev: metadata.dev(),
            ino: metadata.ino(),
        }
    }
}

impl Drop for SocketFileGuard {
    fn drop(&mut self) {
        let Ok(metadata) = std::fs::symlink_metadata(&self.path) else {
            return;
        };
        if metadata.file_type().is_socket()
            && metadata.dev() == self.dev
            && metadata.ino() == self.ino
        {
            // Best-effort cleanup: the socket may already be gone.
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Owns a running status accept task and the socket file it bound.
///
/// Dropping the guard aborts the accept task and cleans up the socket file.
pub(crate) struct ListenerGuard {
    task: JoinHandle<()>,
    _socket_file: SocketFileGuard,
}

impl ListenerGuard {
    /// Wait for the accept task to finish.
    ///
    /// # Errors
    ///
    /// Returns the join error if the accept task panicked or was cancelled.
    pub(crate) async fn wait(&mut self) -> Result<(), tokio::task::JoinError> {
        (&mut self.task).await
    }
}

impl Drop for ListenerGuard {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Remove a stale socket file left by an earlier run, then start accepting
/// status clients at `path`.
///
/// # Errors
///
/// Returns an error if the existing path is not a socket, if binding fails, or
/// if the new socket's permissions cannot be restricted to the owner.
pub(crate) async fn start_listener(
    path: &Path,
    requests: mpsc::Sender<StatusRequest>,
) -> anyhow::Result<ListenerGuard> {
    prepare_socket_path(path).await?;
    let listener = UnixListener::bind(path)
        .with_context(|| format!("failed to bind status socket {}", path.display()))?;
    // Record the newly created socket before any fallible setup so a failed
    // permissions update still removes it when the guard is dropped.
    let metadata = tokio::fs::symlink_metadata(path)
        .await
        .with_context(|| format!("failed to inspect new status socket {}", path.display()))?;
    let socket_file = SocketFileGuard::new(path, &metadata);
    tokio::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .await
        .with_context(|| {
            format!(
                "failed to set permissions on status socket {}",
                path.display()
            )
        })?;
    Ok(ListenerGuard {
        task: tokio::spawn(accept_loop(listener, requests)),
        _socket_file: socket_file,
    })
}

async fn prepare_socket_path(path: &Path) -> anyhow::Result<()> {
    match tokio::fs::symlink_metadata(path).await {
        Ok(metadata) if metadata.file_type().is_socket() => {
            tokio::fs::remove_file(path).await.with_context(|| {
                format!("failed to remove stale status socket {}", path.display())
            })?;
        }
        Ok(_) => anyhow::bail!(
            "status socket path {} exists and is not a socket",
            path.display()
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error)
                .with_context(|| format!("failed to inspect status socket {}", path.display()));
        }
    }
    Ok(())
}

async fn accept_loop(listener: UnixListener, requests: mpsc::Sender<StatusRequest>) {
    let permits = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    loop {
        match listener.accept().await {
            Ok((stream, _peer)) => {
                let Ok(permit) = Arc::clone(&permits).acquire_owned().await else {
                    warn!("status connection semaphore closed");
                    break;
                };
                let requests = requests.clone();
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(error) = serve_connection(stream, requests).await {
                        warn!("status client connection failed: {error}");
                    }
                });
            }
            Err(error) => {
                warn!("status socket accept failed: {error}");
                time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn serve_connection(
    mut stream: UnixStream,
    requests: mpsc::Sender<StatusRequest>,
) -> Result<(), String> {
    let (request_tx, request_rx) = oneshot::channel();
    time::timeout(IO_TIMEOUT, requests.send(request_tx))
        .await
        .map_err(|_| "status request queue timed out".to_owned())?
        .map_err(|_| "status request queue closed".to_owned())?;
    let snapshot = time::timeout(IO_TIMEOUT, request_rx)
        .await
        .map_err(|_| "status snapshot request timed out".to_owned())?
        .map_err(|_| "status snapshot request dropped".to_owned())?;
    let payload = serde_json::to_vec(&snapshot).map_err(|error| error.to_string())?;
    time::timeout(IO_TIMEOUT, stream.write_all(&payload))
        .await
        .map_err(|_| "status snapshot write timed out".to_owned())?
        .map_err(|error| error.to_string())?;
    time::timeout(IO_TIMEOUT, stream.shutdown())
        .await
        .map_err(|_| "status snapshot shutdown timed out".to_owned())?
        .map_err(|error| error.to_string())?;
    Ok(())
}

/// Connect to a running daemon's status socket and parse its JSON snapshot.
///
/// # Errors
///
/// Returns an error if the socket cannot be reached, read, or parsed.
pub(crate) async fn query(path: &Path) -> anyhow::Result<Value> {
    let connect = time::timeout(IO_TIMEOUT, UnixStream::connect(path))
        .await
        .with_context(|| format!("timed out connecting to status socket {}", path.display()))?;
    let mut stream = connect.with_context(|| {
        format!(
            "failed to connect to status socket {} (is ipv6-neigh running?)",
            path.display()
        )
    })?;
    let mut payload = Vec::new();
    time::timeout(IO_TIMEOUT, stream.read_to_end(&mut payload))
        .await
        .with_context(|| format!("timed out reading status snapshot from {}", path.display()))?
        .with_context(|| format!("failed to read status snapshot from {}", path.display()))?;
    if payload.is_empty() {
        anyhow::bail!("status socket {} closed without a response", path.display());
    }
    let snapshot = serde_json::from_slice(&payload)
        .with_context(|| format!("invalid JSON status snapshot from {}", path.display()))?;
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::PathBuf;

    fn temp_socket_path(tag: &str) -> PathBuf {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos());
        std::env::temp_dir()
            .join(format!("ipv6-neigh-{tag}-{}-{unique}", std::process::id()))
            .join("status.sock")
    }

    #[tokio::test]
    async fn socket_round_trip_delivers_snapshot_json() {
        let path = temp_socket_path("roundtrip");
        let dir = path
            .parent()
            .expect("socket path has a parent")
            .to_path_buf();
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let (requests, mut responses) = mpsc::channel(4);
        let listener = start_listener(&path, requests).await.unwrap();
        let daemon = tokio::spawn(async move {
            let Some(responder) = responses.recv().await else {
                return;
            };
            let _ = responder.send(json!({"ok": true, "registered": {"count": 0}}));
        });
        let snapshot = query(&path).await.unwrap();
        assert_eq!(snapshot["ok"], json!(true));
        assert_eq!(snapshot["registered"]["count"], json!(0));
        daemon.await.unwrap();
        drop(listener);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn stale_socket_is_replaced_but_regular_file_is_not_removed() {
        let path = temp_socket_path("stale");
        let dir = path
            .parent()
            .expect("socket path has a parent")
            .to_path_buf();
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let stale = std::os::unix::net::UnixListener::bind(&path).unwrap();
        drop(stale);
        assert!(
            tokio::fs::symlink_metadata(&path)
                .await
                .unwrap()
                .file_type()
                .is_socket()
        );
        let (requests, _responses) = mpsc::channel(1);
        let listener = start_listener(&path, requests).await.unwrap();
        assert!(
            tokio::fs::symlink_metadata(&path)
                .await
                .unwrap()
                .file_type()
                .is_socket()
        );
        drop(listener);
        let regular = dir.join("regular-file");
        tokio::fs::write(&regular, b"keep").await.unwrap();
        let (requests, _responses) = mpsc::channel(1);
        assert!(start_listener(&regular, requests).await.is_err());
        assert_eq!(tokio::fs::read(&regular).await.unwrap(), b"keep".to_vec());
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn new_socket_is_restricted_to_owner() {
        let path = temp_socket_path("permissions");
        let dir = path
            .parent()
            .expect("socket path has a parent")
            .to_path_buf();
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let (requests, _responses) = mpsc::channel(1);
        let listener = start_listener(&path, requests).await.unwrap();
        let mode = tokio::fs::symlink_metadata(&path)
            .await
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "status socket mode was {mode:#o}");
        drop(listener);
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn dropping_listener_removes_its_socket() {
        let path = temp_socket_path("cleanup");
        let dir = path
            .parent()
            .expect("socket path has a parent")
            .to_path_buf();
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let (requests, _responses) = mpsc::channel(1);
        let listener = start_listener(&path, requests).await.unwrap();
        assert!(
            tokio::fs::symlink_metadata(&path)
                .await
                .unwrap()
                .file_type()
                .is_socket()
        );

        drop(listener);

        assert!(
            matches!(
                tokio::fs::symlink_metadata(&path).await,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            ),
            "listener socket file should be removed on drop"
        );
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }

    #[tokio::test]
    async fn dropping_listener_keeps_externally_replaced_socket() {
        let path = temp_socket_path("replaced");
        let dir = path
            .parent()
            .expect("socket path has a parent")
            .to_path_buf();
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir).await.unwrap();
        let (requests, _responses) = mpsc::channel(1);
        let listener = start_listener(&path, requests).await.unwrap();

        // Simulate an external process replacing the socket at the same path.
        tokio::fs::remove_file(&path).await.unwrap();
        {
            let _replacement = std::os::unix::net::UnixListener::bind(&path).unwrap();

            drop(listener);

            assert!(
                tokio::fs::symlink_metadata(&path)
                    .await
                    .unwrap()
                    .file_type()
                    .is_socket(),
                "an externally replaced socket must not be removed"
            );
        }
        let _ = tokio::fs::remove_dir_all(&dir).await;
    }
}
