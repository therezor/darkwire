//! The socket under a request or the live connection: TCP or Unix, never
//! blocking. The SDK's write queue drops its bytes on any error but EAGAIN,
//! and macOS answers a write mid-connect with ENOTCONN, so nothing is queued
//! until [`Sock::connected`] says the connect is through.

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, Socket, TcpKeepalive, Type};

/// Where the server is, as the user named it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A host and port over TCP.
    Tcp {
        /// A name or an address.
        host: String,
        /// The port.
        port: u16,
    },
    /// A Unix socket on this device.
    Unix(PathBuf),
}

/// The port `darkwire serve` listens on when told none.
pub const DEFAULT_PORT: u16 = 3000;

impl Target {
    /// Reads `http://host:port`, `host:port`, `host`, or an absolute path to
    /// a Unix socket. `None` for anything else, `https` included.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.starts_with('/') {
            return Some(Self::Unix(PathBuf::from(text)));
        }
        let rest = text.strip_prefix("http://").unwrap_or(text);
        if rest.contains("://") {
            return None;
        }
        let rest = rest.trim_end_matches('/');
        if rest.is_empty() || rest.contains('/') {
            return None;
        }
        let (host, port) = match rest.rsplit_once(':') {
            // A bracketed IPv6 literal, with or without a port.
            _ if rest.starts_with('[') => {
                let end = rest.find(']')?;
                let port = match &rest[end + 1..] {
                    "" => DEFAULT_PORT,
                    tail => tail.strip_prefix(':')?.parse().ok()?,
                };
                (rest[1..end].to_owned(), port)
            }
            // An IPv6 literal needs its brackets to carry a port.
            Some((host, _)) if host.contains(':') => return None,
            Some((host, port)) => (host.to_owned(), port.parse().ok()?),
            None => (rest.to_owned(), DEFAULT_PORT),
        };
        if host.is_empty() {
            return None;
        }
        Some(Self::Tcp { host, port })
    }

    /// The `Host` header to send.
    pub fn host_header(&self) -> String {
        match self {
            Self::Tcp { host, port } if host.contains(':') => format!("[{host}]:{port}"),
            Self::Tcp { host, port } => format!("{host}:{port}"),
            Self::Unix(_) => "localhost".to_owned(),
        }
    }

    /// The address, when it needs no lookup: an IP literal, or `localhost`.
    pub fn literal(&self) -> Option<SocketAddr> {
        let Self::Tcp { host, port } = self else {
            return None;
        };
        let ip = if host.eq_ignore_ascii_case("localhost") {
            IpAddr::V4(Ipv4Addr::LOCALHOST)
        } else {
            host.parse().ok()?
        };
        Some(SocketAddr::new(ip, *port))
    }
}

impl std::fmt::Display for Target {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Tcp { .. } => write!(f, "http://{}", self.host_header()),
            Self::Unix(path) => write!(f, "{}", path.display()),
        }
    }
}

/// Where to connect, once any name is looked up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Addr {
    /// An address over TCP.
    Tcp(SocketAddr),
    /// A Unix socket.
    Unix(PathBuf),
}

/// An open socket. Dropped, it shuts down at once, but its fd number stays
/// taken for [`PARKED`]: the SDK applies a page's writes and unwatches by fd
/// number after the page returns, and a socket opened in between would get
/// the number and the old socket's bytes.
pub struct Sock(Option<Inner>);

enum Inner {
    /// TCP, maybe still connecting.
    Tcp(Socket),
    /// A Unix socket, connected.
    Unix(UnixStream),
}

/// How long a dropped socket's fd stays taken. Far longer than one turn of
/// the loop; the socket is already shut down, so the server sees it close.
const PARKED: Duration = Duration::from_secs(1);

thread_local! {
    static PARK: RefCell<Vec<(Instant, Inner)>> = const { RefCell::new(Vec::new()) };
}

impl Drop for Sock {
    fn drop(&mut self) {
        let Some(inner) = self.0.take() else {
            return;
        };
        let _ = match &inner {
            Inner::Tcp(s) => s.shutdown(Shutdown::Both),
            Inner::Unix(s) => s.shutdown(Shutdown::Both),
        };
        // At thread exit the list is gone, and so is the loop it was for.
        let _ = PARK.try_with(|park| park.borrow_mut().push((Instant::now(), inner)));
    }
}

/// How a read ended.
#[derive(Debug)]
pub enum ReadEnd {
    /// Everything there was is read; more may come.
    Open,
    /// The other side closed.
    Eof,
    /// The socket failed.
    Failed(io::Error),
}

impl Sock {
    /// Starts a connect that does not block.
    pub fn open(addr: &Addr) -> io::Result<Self> {
        PARK.with_borrow_mut(|park| park.retain(|(at, _)| at.elapsed() < PARKED));
        let inner = match addr {
            Addr::Tcp(addr) => {
                let socket = Socket::new(
                    Domain::for_address(*addr),
                    Type::STREAM,
                    Some(Protocol::TCP),
                )?;
                socket.set_nonblocking(true)?;
                socket.set_tcp_nodelay(true)?;
                // The kernel finds a dead peer, so the app keeps no ping timer
                // and wakes for nothing while idle.
                let keepalive = TcpKeepalive::new()
                    .with_time(Duration::from_secs(30))
                    .with_interval(Duration::from_secs(10));
                socket.set_tcp_keepalive(&keepalive)?;
                #[cfg(target_os = "linux")]
                socket.set_tcp_user_timeout(Some(Duration::from_secs(30)))?;
                match socket.connect(&(*addr).into()) {
                    Ok(()) => {}
                    Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => {}
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => return Err(e),
                }
                Inner::Tcp(socket)
            }
            Addr::Unix(path) => {
                // A local socket answers at once, so a blocking connect is
                // fine; reads after it are not.
                let stream = UnixStream::connect(path)?;
                stream.set_nonblocking(true)?;
                Inner::Unix(stream)
            }
        };
        Ok(Self(Some(inner)))
    }

    /// The fd, for the SDK to watch.
    pub fn fd(&self) -> RawFd {
        match &self.0 {
            Some(Inner::Tcp(s)) => s.as_raw_fd(),
            Some(Inner::Unix(s)) => s.as_raw_fd(),
            None => -1,
        }
    }

    /// True once the connect is through; an error if it failed.
    pub fn connected(&self) -> io::Result<bool> {
        let Some(Inner::Tcp(socket)) = &self.0 else {
            return Ok(true);
        };
        if let Some(e) = socket.take_error()? {
            return Err(e);
        }
        match socket.peer_addr() {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotConnected => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Writes what fits now and drops the rest: for a last word just before
    /// the fd closes, which a queued write would miss.
    pub fn write_now(&mut self, bytes: &[u8]) {
        let _ = match &mut self.0 {
            Some(Inner::Tcp(s)) => s.write(bytes),
            Some(Inner::Unix(s)) => s.write(bytes),
            None => Ok(0),
        };
    }

    /// Reads all there is into `out`, up to `cap` bytes held.
    pub fn read_into(&mut self, out: &mut Vec<u8>, cap: usize) -> ReadEnd {
        let mut buf = [0u8; 16 * 1024];
        loop {
            if out.len() >= cap {
                return ReadEnd::Open;
            }
            let read = match &mut self.0 {
                Some(Inner::Tcp(s)) => s.read(&mut buf),
                Some(Inner::Unix(s)) => s.read(&mut buf),
                None => Ok(0),
            };
            match read {
                Ok(0) => return ReadEnd::Eof,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return ReadEnd::Open,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => {
                    // A refused connect shows as POLLERR; its error is here.
                    let pending = match &self.0 {
                        Some(Inner::Tcp(s)) => s.take_error().ok().flatten(),
                        _ => None,
                    };
                    return ReadEnd::Failed(pending.unwrap_or(e));
                }
            }
        }
    }
}
