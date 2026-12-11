//! The sockets a server answers on: TCP, a Unix socket, or both.
//!
//! A Unix socket's peer is a process on this machine, and the kernel says
//! which user runs it. That is decided once, when the connection is accepted,
//! and travels with every request on it as [`UnixPeer`].

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::extract::connect_info::Connected;
use axum::serve::{IncomingStream, Listener};
use darkwire_core::{ErrorKind, Result, WireError};
use tokio::net::{TcpListener, UnixListener, UnixStream};

/// Who is on the other end of a Unix socket connection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnixPeer {
    /// The peer's user, as the kernel reported it at connect.
    pub uid: Option<u32>,
}

impl UnixPeer {
    /// The key the login throttle and the rate limits count this peer under.
    pub fn client(&self) -> String {
        self.uid
            .map_or_else(|| "unix".to_owned(), |uid| format!("unix:{uid}"))
    }
}

/// A Unix listener that names each connection's peer.
pub struct UnixAcceptor {
    listener: UnixListener,
}

impl Listener for UnixAcceptor {
    type Io = UnixStream;
    type Addr = UnixPeer;

    async fn accept(&mut self) -> (UnixStream, UnixPeer) {
        loop {
            match self.listener.accept().await {
                Ok((stream, _)) => {
                    let uid = stream.peer_cred().ok().map(|cred| cred.uid());
                    return (stream, UnixPeer { uid });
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
        Ok(UnixPeer { uid: None })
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
}

impl UnixSocket {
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
        let unix = self.unix.map(|socket| {
            (
                UnixAcceptor {
                    listener: socket.listener,
                },
                socket.owned,
            )
        });
        (self.tcp, unix)
    }
}
