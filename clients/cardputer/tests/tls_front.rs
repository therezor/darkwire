//! A TLS front for a test server: a certificate from a CA of its own, made
//! at the start, and the plaintext passed to a port behind it.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair, date_time_ymd};
use rustls::{NamedGroup, ServerConfig, ServerConnection};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

/// The front.
pub struct Front {
    /// Where it listens, on 127.0.0.1.
    pub port: u16,
    /// Its CA, which signed its certificate.
    pub ca: CertificateDer<'static>,
    ended: Arc<AtomicUsize>,
    groups: Arc<Mutex<Vec<NamedGroup>>>,
}

impl Front {
    /// Before `to`, with a certificate for `localhost` and 127.0.0.1.
    pub fn start(to: u16) -> Self {
        Self::with(to, &["localhost", "127.0.0.1"], false, false)
    }

    /// Before `to`, with a certificate for `names` alone.
    pub fn named(to: u16, names: &[&str]) -> Self {
        Self::with(to, names, false, false)
    }

    /// Before `to`, with a certificate that ran out in 2001.
    pub fn expired(to: u16) -> Self {
        Self::with(to, &["localhost", "127.0.0.1"], true, false)
    }

    /// As [`Front::start`], but it hangs up without TLS's goodbye.
    pub fn abrupt(to: u16) -> Self {
        Self::with(to, &["localhost"], false, true)
    }

    fn with(to: u16, names: &[&str], expired: bool, abrupt: bool) -> Self {
        let mut ca = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(ca, KeyPair::generate().unwrap()).unwrap();
        let key = KeyPair::generate().unwrap();
        let mut leaf =
            CertificateParams::new(names.iter().map(ToString::to_string).collect::<Vec<_>>())
                .unwrap();
        if expired {
            leaf.not_before = date_time_ymd(2000, 1, 1);
            leaf.not_after = date_time_ymd(2001, 1, 1);
        }
        let leaf = leaf.signed_by(&key, &ca).unwrap();
        let config = Arc::new(
            ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![leaf.der().clone()],
                    PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
                )
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let ended = Arc::new(AtomicUsize::new(0));
        let count = ended.clone();
        let groups = Arc::new(Mutex::new(Vec::new()));
        let heard = groups.clone();
        thread::spawn(move || {
            for client in listener.incoming().flatten() {
                let config = config.clone();
                let count = count.clone();
                let heard = heard.clone();
                thread::spawn(move || {
                    pass(client, config, to, abrupt, &heard);
                    count.fetch_add(1, Ordering::SeqCst);
                });
            }
        });
        Self {
            port,
            ca: ca.der().clone(),
            ended,
            groups,
        }
    }

    /// The key exchange each finished handshake used.
    pub fn groups(&self) -> Vec<NamedGroup> {
        self.groups.lock().unwrap().clone()
    }

    /// How many connections it has seen to their end.
    pub fn ended(&self) -> usize {
        self.ended.load(Ordering::SeqCst)
    }
}

fn quiet(e: &std::io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut)
}

/// Opens TLS from `client` and passes bytes both ways to `to` until either
/// side closes. When `to` closes, says so in TLS unless `abrupt`.
fn pass(
    mut client: TcpStream,
    config: Arc<ServerConfig>,
    to: u16,
    abrupt: bool,
    groups: &Mutex<Vec<NamedGroup>>,
) {
    let Ok(mut behind) = TcpStream::connect(("127.0.0.1", to)) else {
        return;
    };
    let mut session = ServerConnection::new(config).unwrap();
    let wait = Some(Duration::from_millis(1));
    client.set_read_timeout(wait).unwrap();
    behind.set_read_timeout(wait).unwrap();
    let mut buf = vec![0u8; 16 * 1024];
    let mut shook = false;
    loop {
        match session.read_tls(&mut client) {
            Ok(0) => break,
            Ok(_) => {
                if session.process_new_packets().is_err() {
                    // Its alert says why.
                    let _ = session.write_tls(&mut client);
                    break;
                }
                if !shook && !session.is_handshaking() {
                    shook = true;
                    if let Some(group) = session.negotiated_key_exchange_group() {
                        groups.lock().unwrap().push(group.name());
                    }
                }
            }
            Err(e) if quiet(&e) => {}
            Err(_) => break,
        }
        loop {
            match session.reader().read(&mut buf) {
                Ok(0) => return,
                Ok(n) => {
                    if behind.write_all(&buf[..n]).is_err() {
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        let done = match behind.read(&mut buf) {
            Ok(0) => {
                if !abrupt {
                    session.send_close_notify();
                }
                true
            }
            Ok(n) => {
                session.writer().write_all(&buf[..n]).unwrap();
                false
            }
            Err(e) if quiet(&e) => false,
            Err(_) => true,
        };
        while session.wants_write() {
            if session.write_tls(&mut client).is_err() {
                return;
            }
        }
        if done {
            break;
        }
    }
    let _ = behind.shutdown(Shutdown::Both);
    let _ = client.shutdown(Shutdown::Both);
}
