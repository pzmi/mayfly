//! The socket the two roles of a split `mayflyd` meet on (plan §3.3, LNK-01, ADR 0094):
//! `<state_dir>/link.sock` ([`crate::paths::link_socket`]), opened by `--role control`, connected
//! to by `--role data`. What crosses it is `mayfly_adapter_link`'s; this module decides who may.
//!
//! **Who.** The socket is opened as the operator's is ([`Listener`]): `0600`, in a directory
//! private to the daemon's user, only a stale one of the same user replaced. Each end then reads
//! the other's uid from the connection (`SO_PEERCRED` on Linux, `getpeereid` on macOS, through
//! tokio's `peer_cred`) and goes on only with its own effective uid: the control plane, because a
//! data plane is handed JIT configs; the data plane, because a control plane's directives delete
//! VMs. A peer that is not lets the connection go, unread and unanswered. Pinned by
//! `tests/link_socket.rs`.
//!
//! **One data plane at a time.** The control plane serves one connection until it ends, then
//! takes the next; a connection waiting meanwhile is not read. Two data planes of one state
//! directory are excluded before that, by its data-plane lock ([`crate::state_dir`]).
//!
//! **No run for a peer that cannot be served.** A hello is awaited for at most
//! [`HELLO_DEADLINE`], and its host, version and epoch floor are judged, before anything is
//! journaled: a connection that says nothing, says it for another host, speaks no common major or
//! reports a floor no epoch can be above leaves no `HostRun` record behind. Connections are
//! greeted one at a time, so a peer of this user that connects and says nothing holds the next
//! one back for up to that deadline.

use std::io;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mayfly_adapter_link::ControlPlaneLink;
use mayfly_adapter_link::uds::UdsWire;
use mayfly_domain::HostId;
use mayfly_protocol::{
    HandshakeRefusal, HandshakeRefused, HandshakeResponder, Hello, LaunchConfigSource, LinkError,
    SUPPORTED, Welcome, negotiate,
};
use tokio::net::UnixStream;

use crate::operator::server::{BindError, Listener, Operators};

/// How long a connected data plane may take to say hello, which it does at once.
pub const HELLO_DEADLINE: Duration = Duration::from_secs(10);

/// How long the control plane waits after an `accept` error before accepting again.
const ACCEPT_BACKOFF: Duration = Duration::from_millis(100);

/// Whether the other end of `stream` runs as `peers`' uid.
fn admitted(stream: &UnixStream, peers: Operators) -> bool {
    stream
        .peer_cred()
        .is_ok_and(|credentials| peers.allows(credentials.uid()))
}

/// The control plane's listening end; its file is removed when it is dropped.
#[derive(Debug)]
pub struct LinkListener {
    listener: Listener,
    peers: Operators,
}

impl LinkListener {
    /// Opens the socket at `path` for data planes of this user.
    ///
    /// # Errors
    /// [`BindError`].
    pub fn bind(path: &Path) -> Result<Self, BindError> {
        Self::bind_for(path, Operators::this_user())
    }

    /// Opens it for `peers` (a test names another uid to see a data plane refused).
    ///
    /// # Errors
    /// [`BindError`].
    pub fn bind_for(path: &Path, peers: Operators) -> Result<Self, BindError> {
        Ok(Self {
            listener: Listener::bind(path)?,
            peers,
        })
    }

    /// The next connection of an admitted peer. Cancel-safe.
    pub async fn accept(&self) -> UdsWire {
        loop {
            match self.listener.accept().await {
                Ok(stream) if admitted(&stream, self.peers) => return UdsWire::new(stream),
                Ok(_) => tracing::warn!("data_plane_peer_refused"),
                Err(_) => {
                    tracing::warn!("data_plane_accept_failed");
                    tokio::time::sleep(ACCEPT_BACKOFF).await;
                }
            }
        }
    }

    /// The next data plane of `host` that says a hello this build can answer, its launches'
    /// configs taken from `broker`. Cancel-safe: a connection given up is a closed one, and the
    /// data plane connects again.
    pub async fn greet(&self, host: &HostId, broker: Arc<dyn LaunchConfigSource>) -> Greeted {
        loop {
            let mut link = ControlPlaneLink::new(self.accept().await, SUPPORTED.to_vec())
                .with_launch_configs(broker.clone());
            let hello = match tokio::time::timeout(HELLO_DEADLINE, link.next_hello()).await {
                Ok(Ok(hello)) => hello,
                Ok(Err(_)) | Err(_) => {
                    tracing::warn!("data_plane_said_no_hello");
                    continue;
                }
            };
            if hello.host_id != *host {
                tracing::error!("data_plane_of_another_host");
                continue;
            }
            if hello.epoch_floor.next().is_none() {
                // no session can be entered above it; `HostRun` would refuse the mint, which is
                // a start-up failure, not this peer's
                tracing::error!("data_plane_epoch_floor_exhausted");
                continue;
            }
            if negotiate(&hello.supported, SUPPORTED).is_err() {
                tracing::error!("data_plane_version_refused");
                let refused = HandshakeRefused {
                    reason: HandshakeRefusal::UnsupportedVersion {
                        supported: SUPPORTED.to_vec(),
                    },
                };
                let _ = tokio::time::timeout(HELLO_DEADLINE, link.refuse(refused)).await;
                continue;
            }
            return Greeted {
                hello: Some(hello),
                link,
            };
        }
    }
}

/// A link whose first hello was read already: [`HandshakeResponder::next_hello`] answers it
/// first, so start-up judges and journals it as it would one it read itself.
pub struct Greeted {
    hello: Option<Hello>,
    /// The link.
    pub link: ControlPlaneLink<UdsWire>,
}

impl HandshakeResponder for Greeted {
    async fn next_hello(&mut self) -> Result<Hello, LinkError> {
        match self.hello.take() {
            Some(hello) => Ok(hello),
            None => self.link.next_hello().await,
        }
    }

    async fn welcome(&mut self, welcome: Welcome) -> Result<(), LinkError> {
        self.link.welcome(welcome).await
    }

    async fn refuse(&mut self, refused: HandshakeRefused) -> Result<(), LinkError> {
        self.link.refuse(refused).await
    }
}

/// Connects to the control plane's socket at `path`, whose process must run as `peers`' uid.
///
/// # Errors
/// `PermissionDenied` when the directory is not private to this user or the process answering is
/// another user's; the connect's own error otherwise (nothing listens yet, for one).
pub async fn connect(path: &Path, peers: Operators) -> io::Result<UdsWire> {
    let refused = |why: &str| io::Error::new(io::ErrorKind::PermissionDenied, why.to_owned());
    path.parent()
        .is_some_and(|dir| mayfly_adapter_tart::verify::check_private(dir).is_ok())
        .then_some(())
        .ok_or_else(|| refused("the link socket's directory is not private to this user"))?;
    let stream = UnixStream::connect(path).await?;
    if admitted(&stream, peers) {
        Ok(UdsWire::new(stream))
    } else {
        Err(refused("the process on the link socket is another user's"))
    }
}
