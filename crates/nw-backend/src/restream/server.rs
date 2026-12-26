//! The RTSP listener: accepts connections (at most [`MAX_CONNECTIONS`]),
//! runs each in its own task ([`super::session`]) and counts clients per
//! stream for the status.
//!
//! Isolation: everything a connection does stays in its task. An accept
//! error is logged and the loop goes on; a stalled or misbehaving client
//! ends its own connection only; stopping the server ends every connection
//! at once. Nothing here touches a camera pipeline: sources are reached
//! only through their bounded fanouts.

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::BoxFuture;
use serde::Serialize;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::auth::Authenticator;
use super::config::RestreamAccess;
use super::source::MediaSource;

/// Most RTSP connections at once.
pub const MAX_CONNECTIONS: usize = 32;
/// A session with no sign of its client for this long ends.
pub const SESSION_TIMEOUT: Duration = Duration::from_secs(60);
/// A connection that sends no request this long after it opened ends.
pub const READ_TIMEOUT: Duration = Duration::from_secs(30);
/// A write to a client that takes longer ends its connection (a stalled
/// client).
pub const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Most UDP port pairs one connection may hold.
pub const MAX_UDP_PAIRS: usize = 4;

/// What a path leads to.
pub struct Found {
    /// The stream's own path, the same whatever alias reached it
    /// (`/cameras/<slug>[/sub]`, `/views/<path>`).
    pub key: String,
    /// Its name, for the SDP and the status.
    pub name: String,
    /// `camera` or `view`.
    pub kind: &'static str,
    /// Its own login; `None`: the server's.
    pub access: Option<RestreamAccess>,
    pub source: Arc<dyn MediaSource>,
}

/// Looks up the stream of a request path.
pub trait Directory: Send + Sync {
    fn find<'a>(&'a self, path: &'a str) -> BoxFuture<'a, Option<Found>>;
}

/// The server's limits.
#[derive(Debug, Clone, Copy)]
pub struct Options {
    pub max_connections: usize,
    pub session_timeout: Duration,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            max_connections: MAX_CONNECTIONS,
            session_timeout: SESSION_TIMEOUT,
            read_timeout: READ_TIMEOUT,
            write_timeout: WRITE_TIMEOUT,
        }
    }
}

/// Clients of one stream now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct StreamClients {
    pub key: String,
    pub name: String,
    pub kind: &'static str,
    pub clients: usize,
}

/// What every connection of a server shares.
pub struct Shared {
    pub directory: Arc<dyn Directory>,
    pub access: RestreamAccess,
    pub auth: Authenticator,
    pub options: Options,
    pub stop: CancellationToken,
    connections: AtomicUsize,
    clients: Mutex<BTreeMap<String, StreamClients>>,
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|p| p.into_inner())
}

impl Shared {
    /// Count a client of `found` until the returned guard drops.
    pub fn count(self: &Arc<Self>, found: &Found) -> ClientCount {
        let mut clients = lock(&self.clients);
        let entry = clients
            .entry(found.key.clone())
            .or_insert_with(|| StreamClients {
                key: found.key.clone(),
                name: found.name.clone(),
                kind: found.kind,
                clients: 0,
            });
        entry.clients += 1;
        ClientCount {
            shared: Arc::clone(self),
            key: found.key.clone(),
        }
    }
}

/// One counted client; dropping it uncounts.
pub struct ClientCount {
    shared: Arc<Shared>,
    key: String,
}

impl Drop for ClientCount {
    fn drop(&mut self) {
        let mut clients = lock(&self.shared.clients);
        if let Some(entry) = clients.get_mut(&self.key) {
            entry.clients = entry.clients.saturating_sub(1);
            if entry.clients == 0 {
                clients.remove(&self.key);
            }
        }
    }
}

/// One open connection; dropping it uncounts.
struct ConnectionSlot(Arc<Shared>);

impl Drop for ConnectionSlot {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

/// A listening socket on `address`, reusable at once after a restart.
pub fn bind(address: SocketAddr) -> io::Result<TcpListener> {
    let domain = socket2::Domain::for_address(address);
    let socket = socket2::Socket::new(domain, socket2::Type::STREAM, Some(socket2::Protocol::TCP))?;
    #[cfg(not(windows))]
    socket.set_reuse_address(true)?;
    if address.is_ipv6() {
        // `::` should not also take the IPv4 port: `0.0.0.0` is its own setting.
        let _ = socket.set_only_v6(true);
    }
    socket.set_nonblocking(true)?;
    socket.bind(&address.into())?;
    socket.listen(128)?;
    TcpListener::from_std(socket.into())
}

/// A running RTSP server. Dropping it stops it.
pub struct Server {
    shared: Arc<Shared>,
    local_addr: SocketAddr,
    task: Option<JoinHandle<()>>,
}

impl Server {
    /// Serve `listener`'s connections from `directory`, with `access`.
    pub fn start(
        listener: TcpListener,
        directory: Arc<dyn Directory>,
        access: RestreamAccess,
        options: Options,
    ) -> io::Result<Self> {
        let local_addr = listener.local_addr()?;
        let shared = Arc::new(Shared {
            directory,
            access,
            auth: Authenticator::new(),
            options,
            stop: CancellationToken::new(),
            connections: AtomicUsize::new(0),
            clients: Mutex::new(BTreeMap::new()),
        });
        let task = tokio::spawn(accept_loop(listener, Arc::clone(&shared)));
        Ok(Self {
            shared,
            local_addr,
            task: Some(task),
        })
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Open connections now.
    pub fn connections(&self) -> usize {
        self.shared.connections.load(Ordering::SeqCst)
    }

    /// Streams with clients, by path.
    pub fn streams(&self) -> Vec<StreamClients> {
        lock(&self.shared.clients).values().cloned().collect()
    }

    pub fn total_clients(&self) -> usize {
        lock(&self.shared.clients)
            .values()
            .map(|stream| stream.clients)
            .sum()
    }

    /// Stop listening and end every connection; waits up to a second for
    /// the listener to close.
    pub async fn stop(mut self) {
        self.shared.stop.cancel();
        if let Some(task) = self.task.take() {
            let _ = tokio::time::timeout(Duration::from_secs(1), task).await;
        }
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stop.cancel();
    }
}

async fn accept_loop(listener: TcpListener, shared: Arc<Shared>) {
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = shared.stop.cancelled() => break,
        };
        let (stream, peer) = match accepted {
            Ok(accepted) => accepted,
            Err(error) => {
                // Out of file descriptors and the like: wait, go on.
                tracing::debug!(%error, "Restreaming could not accept a connection");
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let previous = shared.connections.fetch_add(1, Ordering::SeqCst);
        let slot = ConnectionSlot(Arc::clone(&shared));
        if previous >= shared.options.max_connections {
            tokio::spawn(refuse(stream, slot, shared.options.write_timeout));
            continue;
        }
        let connection_shared = Arc::clone(&shared);
        tokio::spawn(async move {
            let _slot = slot;
            super::session::serve(stream, peer, connection_shared).await;
        });
    }
    tracing::debug!("Restreaming listener stopped");
}

/// Tell a client over the connection limit to come back later.
async fn refuse(mut stream: TcpStream, slot: ConnectionSlot, limit: Duration) {
    use tokio::io::AsyncWriteExt;
    let reply = super::protocol::Response::new(503)
        .header("Retry-After", "10")
        .to_bytes(None);
    let _ = tokio::time::timeout(limit, stream.write_all(&reply)).await;
    let _ = tokio::time::timeout(limit, stream.shutdown()).await;
    drop(slot);
}
