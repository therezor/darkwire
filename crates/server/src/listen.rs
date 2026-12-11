//! The sockets a server answers on: TCP, a Unix socket, or both.
//!
//! A Unix socket's peer is a process on this machine, and the kernel says
//! which user and process it is. Who it is, and whether `server.localTrust`
//! trusts it, is decided once, when the connection is accepted, and travels
//! with every request on it as [`UnixPeer`].

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::extract::connect_info::Connected;
use axum::serve::{IncomingStream, Listener};
use darkwire_core::{ErrorKind, Result, WireError};
use darkwire_protocol::config::LocalTrustConfig;
use tokio::net::{TcpListener, UnixListener, UnixStream};

/// Who is on the other end of a Unix socket connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnixPeer {
    /// The peer's user, as the kernel reported it at connect.
    pub uid: Option<u32>,
    /// Whether `server.localTrust` names it: it needs no credential.
    pub trusted: bool,
}

impl UnixPeer {
    /// The key the login throttle and the rate limits count this peer under.
    pub fn client(&self) -> String {
        self.uid
            .map_or_else(|| "unix".to_owned(), |uid| format!("unix:{uid}"))
    }
}

/// `server.localTrust`, ready to judge a peer.
#[derive(Debug, Clone)]
pub struct LocalTrust {
    config: LocalTrustConfig,
    /// Where `<pid>/cgroup` is read: `/proc`, or a test's folder.
    proc_root: PathBuf,
}

impl LocalTrust {
    /// The rule, reading each peer's cgroup under `proc_root`.
    pub fn new(config: LocalTrustConfig, proc_root: PathBuf) -> LocalTrust {
        LocalTrust { config, proc_root }
    }

    /// Whether the process `pid`, run by `uid`, is the trusted client.
    ///
    /// The cgroup is read after the connect, so a peer that exits and whose
    /// pid is reused in between would be judged by the new process. Linux can
    /// close that gap with a pidfd from the socket, which takes `unsafe` here.
    pub async fn trusts(&self, uid: Option<u32>, pid: Option<i32>) -> bool {
        if uid.map(u64::from) != Some(self.config.uid) {
            return false;
        }
        let Some(pid) = pid else {
            return false;
        };
        let file = self.proc_root.join(pid.to_string()).join("cgroup");
        tokio::fs::read_to_string(file)
            .await
            .is_ok_and(|body| self.trusts_cgroup(&body))
    }

    /// The rule on a `/proc/<pid>/cgroup` body: the unified (`0::`) path has
    /// `cgroup` right under the first of `under`.
    pub fn trusts_cgroup(&self, body: &str) -> bool {
        let Some(path) = body.lines().find_map(|line| line.strip_prefix("0::")) else {
            return false;
        };
        let segments: Vec<&str> = path.split('/').collect();
        let Some(at) = segments
            .iter()
            .position(|segment| self.config.under.iter().any(|unit| unit == segment))
        else {
            return false;
        };
        segments.get(at + 1) == Some(&self.config.cgroup.as_str())
    }
}

/// A Unix listener that names each connection's peer.
pub struct UnixAcceptor {
    listener: UnixListener,
    trust: Option<LocalTrust>,
}

impl Listener for UnixAcceptor {
    type Io = UnixStream;
    type Addr = UnixPeer;

    async fn accept(&mut self) -> (UnixStream, UnixPeer) {
        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => {
                    let cred = stream.peer_cred().ok();
                    let uid = cred.map(|cred| cred.uid());
                    let trusted = match &self.trust {
                        Some(trust) => trust.trusts(uid, cred.and_then(|cred| cred.pid())).await,
                        None => false,
                    };
                    return (stream, UnixPeer { uid, trusted });
                }
                Err(error) if is_connection_error(&error) => {}
                // Out of descriptors, most likely: waiting lets some close.
                Err(error) => {
                    tracing::error!(%error, "the Unix socket could not accept");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                }
            }
        }
    }

    fn local_addr(&self) -> io::Result<UnixPeer> {
        Ok(UnixPeer {
            uid: None,
            trusted: false,
        })
    }
}

impl Connected<IncomingStream<'_, UnixAcceptor>> for UnixPeer {
    fn connect_info(stream: IncomingStream<'_, UnixAcceptor>) -> Self {
        stream.remote_addr().clone()
    }
}

fn is_connection_error(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
    )
}

/// A Unix socket to serve on.
pub struct UnixSocket {
    listener: UnixListener,
    /// Removed on the way down. Only a path this process bound.
    owned: Option<PathBuf>,
    trust: Option<LocalTrust>,
}

impl UnixSocket {
    /// Trusts the peer `trust` names, with no credential.
    #[must_use]
    pub fn trusting(mut self, trust: LocalTrust) -> UnixSocket {
        self.trust = Some(trust);
        self
    }

    /// The acceptor axum serves, and the path to remove when it stops.
    pub fn into_acceptor(self) -> (UnixAcceptor, Option<PathBuf>) {
        (
            UnixAcceptor {
                listener: self.listener,
                trust: self.trust,
            },
            self.owned,
        )
    }

    /// Binds `path`.
    ///
    /// A socket file nothing answers on is left from a server that stopped
    /// without removing it, and is replaced. One that answers belongs to a
    /// server still running, and anything that is not a socket is not this
    /// server's to remove: both are refused.
    ///
    /// # Errors
    ///
    /// A server answers on `path`, something other than a socket is there, or
    /// the bind fails.
    pub async fn bind(path: &Path) -> Result<UnixSocket> {
        use std::os::unix::fs::FileTypeExt;

        match std::fs::symlink_metadata(path) {
            Ok(meta) if meta.file_type().is_socket() => {
                if UnixStream::connect(path).await.is_ok() {
                    return Err(socket_error(path, "A server is already listening on"));
                }
                std::fs::remove_file(path).map_err(|error| bind_error(path, error))?;
            }
            Ok(_) => return Err(socket_error(path, "Something other than a socket is at")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(bind_error(path, error)),
        }
        let listener = UnixListener::bind(path).map_err(|error| bind_error(path, error))?;
        Ok(UnixSocket {
            listener,
            owned: Some(path.to_path_buf()),
            trust: None,
        })
    }
}

fn socket_error(path: &Path, what: &str) -> WireError {
    WireError::new(
        ErrorKind::Config,
        format!(
            "{what} {}. Choose another server.listen.unix.",
            path.display()
        ),
    )
    .with_detail("path", path.to_string_lossy())
}

fn bind_error(path: &Path, error: io::Error) -> WireError {
    WireError::new(
        ErrorKind::Internal,
        format!("Could not listen on {}", path.display()),
    )
    .with_detail("path", path.to_string_lossy())
    .with_source(error)
}

/// What a server answers on. At least one of the two.
#[derive(Default)]
pub struct Listeners {
    /// `server.host` and `server.port`.
    pub tcp: Option<TcpListener>,
    /// `server.listen.unix`.
    pub unix: Option<UnixSocket>,
}

impl Listeners {
    /// Binds `address` for TCP.
    ///
    /// # Errors
    ///
    /// The address cannot be bound.
    pub async fn bind_tcp(address: SocketAddr) -> Result<TcpListener> {
        TcpListener::bind(address).await.map_err(|error| {
            WireError::new(
                ErrorKind::Storage,
                format!("Could not bind the listener: {error}"),
            )
            .with_detail("address", address.to_string())
        })
    }

    /// The TCP address that was bound, when there is one.
    ///
    /// # Errors
    ///
    /// The bound address cannot be read back.
    pub fn tcp_address(&self) -> Result<Option<SocketAddr>> {
        self.tcp
            .as_ref()
            .map(|listener| {
                listener.local_addr().map_err(|error| {
                    WireError::new(ErrorKind::Internal, "Could not read the bound address")
                        .with_source(error)
                })
            })
            .transpose()
    }

    /// Splits off the Unix side as an acceptor, with the path to remove when
    /// it stops.
    pub(crate) fn into_parts(
        self,
    ) -> (Option<TcpListener>, Option<(UnixAcceptor, Option<PathBuf>)>) {
        (self.tcp, self.unix.map(UnixSocket::into_acceptor))
    }
}
