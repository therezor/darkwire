use std::io::Read;
use std::net::{SocketAddr, TcpListener};
use std::path::PathBuf;
use std::time::Duration;

use darkwire_cardputer::net::sock::{Addr, DEFAULT_PORT, HTTPS_PORT, Sock, Target};
use rustls_pki_types::ServerName;

fn tcp(host: &str, port: u16) -> Target {
    Target::Tcp {
        host: host.into(),
        port,
        tls: None,
    }
}

fn https(host: &str, port: u16) -> Target {
    Target::Tcp {
        host: host.into(),
        port,
        tls: Some(ServerName::try_from(host.to_owned()).unwrap()),
    }
}

#[test]
fn an_address_is_a_url_a_host_and_port_or_a_path() {
    assert_eq!(
        Target::parse("http://10.0.0.2:4000/"),
        Some(tcp("10.0.0.2", 4000))
    );
    assert_eq!(
        Target::parse(" pi.local "),
        Some(tcp("pi.local", DEFAULT_PORT))
    );
    assert_eq!(Target::parse("[fe80::1]:8080"), Some(tcp("fe80::1", 8080)));
    assert_eq!(
        Target::parse("http://[::1]"),
        Some(tcp("::1", DEFAULT_PORT))
    );
    assert_eq!(
        Target::parse("https://ai.example.com"),
        Some(https("ai.example.com", HTTPS_PORT))
    );
    assert_eq!(
        Target::parse("https://10.0.0.2:8443/"),
        Some(https("10.0.0.2", 8443))
    );
    assert_eq!(
        Target::parse("https://[::1]"),
        Some(https("::1", HTTPS_PORT))
    );
    assert_eq!(
        Target::parse("/run/darkwire/darkwire.sock"),
        Some(Target::Unix(PathBuf::from("/run/darkwire/darkwire.sock")))
    );
}

#[test]
fn what_the_app_cannot_dial_is_refused() {
    for text in [
        "ws://example.com",
        "https://",
        "https://bad name",
        "https://http://x",
        "example.com/path",
        "",
        "http://",
        ":3000",
        "host:port",
        "host:70000",
        "::1",
        "[::1",
        "[::1]x",
    ] {
        assert_eq!(Target::parse(text), None, "{text:?}");
    }
}

#[test]
fn a_literal_needs_no_lookup_and_a_name_does() {
    let at = |s: &str| Target::parse(s).unwrap().literal();
    assert_eq!(
        at("127.0.0.1:9"),
        Some("127.0.0.1:9".parse::<SocketAddr>().unwrap())
    );
    assert_eq!(
        at("[::1]:9"),
        Some("[::1]:9".parse::<SocketAddr>().unwrap())
    );
    assert_eq!(
        at("LocalHost:9"),
        Some("127.0.0.1:9".parse::<SocketAddr>().unwrap())
    );
    assert_eq!(at("pi.local"), None);
    assert_eq!(at("/tmp/x.sock"), None);
}

#[test]
fn it_reads_back_as_typed_and_names_its_host() {
    let v6 = Target::parse("[::1]:9").unwrap();
    assert_eq!(v6.host_header(), "[::1]:9");
    assert_eq!(v6.to_string(), "http://[::1]:9");
    assert_eq!(Target::parse("pi:1").unwrap().to_string(), "http://pi:1");
    let secure = Target::parse("https://ai.example.com").unwrap();
    assert_eq!(secure.host_header(), "ai.example.com");
    assert_eq!(secure.to_string(), "https://ai.example.com");
    assert_eq!(Target::parse(&secure.to_string()), Some(secure));
    let other = Target::parse("https://[::1]:8443").unwrap();
    assert_eq!(other.host_header(), "[::1]:8443");
    assert_eq!(other.to_string(), "https://[::1]:8443");
    assert_eq!(Target::parse(&other.to_string()), Some(other));
    // Only https leaves its port out.
    let plain = Target::parse("http://pi:443").unwrap();
    assert_eq!(plain.host_header(), "pi:443");
    assert_eq!(Target::parse(&plain.to_string()), Some(plain));
    let unix = Target::parse("/tmp/x.sock").unwrap();
    assert_eq!(unix.host_header(), "localhost");
    assert_eq!(unix.to_string(), "/tmp/x.sock");
}

#[test]
fn a_dropped_socket_ends_at_once_and_keeps_its_number_from_the_next() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = Addr::Tcp(listener.local_addr().unwrap());
    let first = Sock::open(&addr).unwrap();
    let (mut peer, _) = listener.accept().unwrap();
    let number = first.fd();
    drop(first);
    peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
    assert_eq!(
        peer.read(&mut [0u8; 1]).unwrap(),
        0,
        "the peer sees it close"
    );
    // The SDK may still write to `number` for the dropped one this turn.
    let second = Sock::open(&addr).unwrap();
    assert_ne!(second.fd(), number);
}

#[test]
fn only_a_socket_on_this_device_stays_off_the_network() {
    let ip: SocketAddr = "127.0.0.1:9".parse().unwrap();
    assert!(Addr::Tcp(ip).crosses_network());
    assert!(!Addr::Unix(PathBuf::from("/tmp/x.sock")).crosses_network());
}
