//! The socket under a request or the live connection: TCP, TLS over TCP, or
//! Unix, never blocking. The SDK's write queue drops its bytes on any error
//! but EAGAIN, and macOS answers a write mid-connect with ENOTCONN, so
//! nothing is queued until [`Sock::connected`] says the connect is through.

use std::cell::RefCell;
use std::io::{self, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Shutdown, SocketAddr};
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use gh0st_app::{Cx, Watch};
use rustls::ClientConnection;
use rustls_pki_types::ServerName;
use socket2::{Domain, Protocol, Socket, TcpKeepalive, Type};

use super::tls::{Tls, TlsFailure};

/// Where the server is, as the user named it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Target {
    /// A host and port over TCP.
    Tcp {
        /// A name or an address.
        host: String,
        /// The port.
        port: u16,
        /// Named with `https://`: the name its certificate must carry.
        tls: Option<ServerName<'static>>,
    },
    /// A Unix socket on this device.
    Unix(PathBuf),
}

/// The port `darkwire serve` listens on when told none.
pub const DEFAULT_PORT: u16 = 3000;

/// The port for `https://` when it names none.
pub const HTTPS_PORT: u16 = 443;

impl Target {
    /// Reads `https://host`, `http://host:port`, `host:port`, `host`, or an
    /// absolute path to a Unix socket. `None` for anything else. Without a
    /// scheme it is plain HTTP; without a port, 443 for `https` and
    /// [`DEFAULT_PORT`] otherwise.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        if text.starts_with('/') {
            return Some(Self::Unix(PathBuf::from(text)));
        }
        let (rest, secure) = match text.strip_prefix("https://") {
            Some(rest) => (rest, true),
            None => (text.strip_prefix("http://").unwrap_or(text), false),
        };
        let default = if secure { HTTPS_PORT } else { DEFAULT_PORT };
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
                    "" => default,
                    tail => tail.strip_prefix(':')?.parse().ok()?,
                };
                (rest[1..end].to_owned(), port)
            }
            // An IPv6 literal needs its brackets to carry a port.
            Some((host, _)) if host.contains(':') => return None,
            Some((host, port)) => (host.to_owned(), port.parse().ok()?),
            None => (rest.to_owned(), default),
        };
        if host.is_empty() {
            return None;
        }
        let tls = if secure {
            Some(ServerName::try_from(host.clone()).ok()?)
        } else {
            None
        };
        Some(Self::Tcp { host, port, tls })
    }

    /// The `Host` header to send. The port is left out only where `https`
    /// implies it, as a browser does.
    pub fn host_header(&self) -> String {
        match self {
            Self::Tcp { host, port, tls } => {
                let host = if host.contains(':') {
                    format!("[{host}]")
                } else {
                    host.clone()
                };
                if tls.is_some() && *port == HTTPS_PORT {
                    host
                } else {
                    format!("{host}:{port}")
                }
            }
            Self::Unix(_) => "localhost".to_owned(),
        }
    }

    /// The address, when it needs no lookup: an IP literal, or `localhost`.
    pub fn literal(&self) -> Option<SocketAddr> {
        let Self::Tcp { host, port, .. } = self else {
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
            Self::Tcp { tls: None, .. } => write!(f, "http://{}", self.host_header()),
            Self::Tcp { tls: Some(_), .. } => write!(f, "https://{}", self.host_header()),
            Self::Unix(path) => write!(f, "{}", path.display()),
        }
    }
}

/// Where to connect, once any name is looked up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Addr {
    /// An address over TCP.
    Tcp(SocketAddr),
    /// An address over TCP, through TLS.
    Tls(SocketAddr, Tls),
    /// A Unix socket.
    Unix(PathBuf),
}

impl Addr {
    /// Whether it crosses the network, where a proxy may sit.
    pub fn crosses_network(&self) -> bool {
        !matches!(self, Self::Unix(_))
    }
}

/// An open socket. Dropped, it shuts down at once, but its fd number stays
/// taken for [`PARKED`]: the SDK applies a page's writes and unwatches by fd
/// number after the page returns, and a socket opened in between would get
/// the number and the old socket's bytes.
pub struct Sock {
    inner: Option<Inner>,
    /// The TLS session, for an [`Addr::Tls`].
    tls: Option<Box<ClientConnection>>,
}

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
        let Some(inner) = self.inner.take() else {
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
    /// The TLS session failed: a certificate refused, or the server's
    /// bytes not TLS.
    Tls(TlsFailure),
}

impl Read for Inner {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.read(buf),
            Self::Unix(s) => s.read(buf),
        }
    }
}

impl Write for Inner {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Tcp(s) => s.write(buf),
            Self::Unix(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Inner {
    /// What failed: a refused connect shows as POLLERR, and its error is
    /// the socket's, not the read's.
    fn failure(&self, e: io::Error) -> io::Error {
        match self {
            Self::Tcp(s) => s.take_error().ok().flatten().unwrap_or(e),
            Self::Unix(_) => e,
        }
    }
}

/// A TCP socket with its connect started.
fn tcp(addr: SocketAddr) -> io::Result<Socket> {
    let socket = Socket::new(Domain::for_address(addr), Type::STREAM, Some(Protocol::TCP))?;
    socket.set_nonblocking(true)?;
    socket.set_tcp_nodelay(true)?;
    // The kernel finds a dead peer, so the app keeps no ping timer and wakes
    // for nothing while idle.
    let keepalive = TcpKeepalive::new()
        .with_time(Duration::from_secs(30))
        .with_interval(Duration::from_secs(10));
    socket.set_tcp_keepalive(&keepalive)?;
    #[cfg(target_os = "linux")]
    socket.set_tcp_user_timeout(Some(Duration::from_secs(30)))?;
    match socket.connect(&addr.into()) {
        Ok(()) => {}
        Err(e) if e.raw_os_error() == Some(libc::EINPROGRESS) => {}
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
        Err(e) => return Err(e),
    }
    Ok(socket)
}

impl Sock {
    /// Starts a connect that does not block.
    pub fn open(addr: &Addr) -> io::Result<Self> {
        PARK.with_borrow_mut(|park| park.retain(|(at, _)| at.elapsed() < PARKED));
        let (inner, tls) = match addr {
            Addr::Tcp(addr) => (Inner::Tcp(tcp(*addr)?), None),
            Addr::Tls(addr, tls) => {
                let mut session = ClientConnection::new(tls.config.clone(), tls.name.clone())
                    .map_err(io::Error::other)?;
                // The request goes in before the handshake ends, and may be
                // as large as a request may be.
                session.set_buffer_limit(None);
                (Inner::Tcp(tcp(*addr)?), Some(Box::new(session)))
            }
            Addr::Unix(path) => {
                // A local socket answers at once, so a blocking connect is
                // fine; reads after it are not.
                let stream = UnixStream::connect(path)?;
                stream.set_nonblocking(true)?;
                (Inner::Unix(stream), None)
            }
        };
        Ok(Self {
            inner: Some(inner),
            tls,
        })
    }

    /// The fd, for the SDK to watch.
    pub fn fd(&self) -> RawFd {
        match &self.inner {
            Some(Inner::Tcp(s)) => s.as_raw_fd(),
            Some(Inner::Unix(s)) => s.as_raw_fd(),
            None => -1,
        }
    }

    /// True once the connect is through; an error if it failed.
    pub fn connected(&self) -> io::Result<bool> {
        let Some(Inner::Tcp(socket)) = &self.inner else {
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

    /// Queues `bytes` for the server on `watch`, sealed first over TLS.
    pub fn send(&mut self, cx: &mut Cx, watch: Watch, bytes: &[u8]) {
        let Some(session) = &mut self.tls else {
            cx.write(watch, bytes);
            return;
        };
        // The buffer has no limit, so this takes every byte.
        let _ = session.writer().write_all(bytes);
        self.flush(cx, watch);
    }

    /// Queues what the TLS session has to send.
    fn flush(&mut self, cx: &mut Cx, watch: Watch) {
        let Some(session) = &mut self.tls else {
            return;
        };
        let mut out = Vec::new();
        while session.wants_write() {
            match session.write_tls(&mut out) {
                Ok(n) if n > 0 => {}
                _ => break,
            }
        }
        if !out.is_empty() {
            cx.write(watch, &out);
        }
    }

    /// Writes what fits now and drops the rest: for a last word just before
    /// the fd closes, which a queued write would miss.
    pub fn write_now(&mut self, bytes: &[u8]) {
        let Some(inner) = &mut self.inner else {
            return;
        };
        let Some(session) = &mut self.tls else {
            let _ = inner.write(bytes);
            return;
        };
        let _ = session.writer().write_all(bytes);
        while session.wants_write() {
            match session.write_tls(inner) {
                Ok(n) if n > 0 => {}
                _ => break,
            }
        }
    }

    /// Reads all there is into `out`, up to `cap` bytes held. Over TLS, what
    /// the read gives the session to send (its next handshake flight, the
    /// request held for it) is queued on `watch`.
    pub fn read_into(
        &mut self,
        cx: &mut Cx,
        watch: Watch,
        out: &mut Vec<u8>,
        cap: usize,
    ) -> ReadEnd {
        if self.tls.is_none() {
            return self.read_plain(out, cap);
        }
        let end = self.read_sealed(out, cap);
        self.flush(cx, watch);
        end
    }

    fn read_plain(&mut self, out: &mut Vec<u8>, cap: usize) -> ReadEnd {
        let Some(inner) = &mut self.inner else {
            return ReadEnd::Eof;
        };
        let mut buf = [0u8; 16 * 1024];
        loop {
            if out.len() >= cap {
                return ReadEnd::Open;
            }
            match inner.read(&mut buf) {
                Ok(0) => return ReadEnd::Eof,
                Ok(n) => out.extend_from_slice(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return ReadEnd::Open,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return ReadEnd::Failed(inner.failure(e)),
            }
        }
    }

    fn read_sealed(&mut self, out: &mut Vec<u8>, cap: usize) -> ReadEnd {
        let (Some(inner), Some(session)) = (&mut self.inner, &mut self.tls) else {
            return ReadEnd::Eof;
        };
        loop {
            // Each pass takes all the session opened, so stopping here leaves
            // nothing held in it: the fd wakes only for bytes still unread.
            if out.len() >= cap {
                return ReadEnd::Open;
            }
            // At the end of the stream, the reader below says how it ended.
            match session.read_tls(inner) {
                Ok(_) => {}
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return ReadEnd::Open,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => return ReadEnd::Failed(inner.failure(e)),
            }
            if let Err(e) = session.process_new_packets() {
                return ReadEnd::Tls(TlsFailure::of(&e));
            }
            // Keeps what it read when it stops on an error.
            match session.reader().read_to_end(out) {
                // The server said it is done.
                Ok(_) => return ReadEnd::Eof,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                // Closed without saying so: the HTTP reader judges whether
                // the answer is whole.
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return ReadEnd::Eof,
                Err(e) => return ReadEnd::Failed(e),
            }
        }
    }
}
