//! Requests and the live socket through TLS, against a front with a CA of
//! its own.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;
use std::time::{Duration, Instant};

use darkwire_cardputer::app::{App, Memory};
use darkwire_cardputer::net::fetch::{NetError, SEND_MAX};
use darkwire_cardputer::net::http::request;
use darkwire_cardputer::net::sock::Addr;
use darkwire_cardputer::net::tls::{self, Roots, Tls, TlsFailure, provider};
use rustls::CipherSuite;
use rustls_pki_types::ServerName;

use crate::fake::{Fake, Reply};
use crate::flows::{opened, server, signed_in_to};
use crate::net_fetch::{probe, probe_with};
use crate::tls_front::Front;

/// `front` by the name `name`, trusting `roots`.
fn sealed(front: &Front, name: &str, roots: Roots) -> Addr {
    Addr::Tls(
        ([127, 0, 0, 1], front.port).into(),
        Tls {
            name: ServerName::try_from(name.to_owned()).unwrap(),
            config: tls::config(&roots),
        },
    )
}

/// A front before `fake`, which takes its requests as its own.
fn before(fake: &Fake) -> Front {
    let front = Front::start(fake.port);
    fake.reached_as(format!("localhost:{}", front.port));
    fake.reached_as(format!("127.0.0.1:{}", front.port));
    // The probe's own requests name this host.
    fake.reached_as("probe".to_owned());
    front
}

fn trusting(front: &Front) -> Roots {
    Roots::Only(vec![front.ca.clone()])
}

#[test]
fn a_request_over_tls_is_answered_through_the_loop() {
    let fake = Fake::start(|_, _| Reply::Http(200, r#"{"ok":true}"#.to_owned()));
    let front = before(&fake);
    let (result, _, _) = probe(sealed(&front, "localhost", trusting(&front)));
    assert_eq!(result, Ok((200, br#"{"ok":true}"#.to_vec())));
    assert_eq!(fake.requests(), ["GET /api/x"]);
}

#[test]
fn a_server_named_by_its_address_is_checked_against_that_address() {
    let fake = Fake::start(|_, _| Reply::Http(200, "{}".to_owned()));
    let front = before(&fake);
    let (result, _, _) = probe(sealed(&front, "127.0.0.1", trusting(&front)));
    assert_eq!(result.map(|(status, _)| status), Ok(200));
}

#[test]
fn a_large_answer_over_tls_comes_whole() {
    let body: Vec<u8> = (0..1_500_000u32).map(|i| b'a' + (i % 26) as u8).collect();
    let sent = body.clone();
    let fake = Fake::start(move |_, _| Reply::Bytes(200, sent.clone()));
    let front = before(&fake);
    let (result, _, _) = probe(sealed(&front, "localhost", trusting(&front)));
    let (status, got) = result.unwrap();
    assert_eq!(status, 200);
    assert!(got == body, "{} bytes of {}", got.len(), body.len());
}

#[test]
fn a_request_as_large_as_one_may_be_goes_out_whole_over_tls() {
    let at = |n: usize| request("POST", "probe", "/api/x", Some("tok"), Some(&vec![b'x'; n])).len();
    let mut n = SEND_MAX - 200;
    n += SEND_MAX - at(n);
    assert_eq!(at(n), SEND_MAX);
    let fake = Fake::start(|_, _| Reply::Http(200, "{}".to_owned()));
    let front = before(&fake);
    let (result, _, _) = probe_with(
        sealed(&front, "localhost", trusting(&front)),
        Some(vec![b'x'; n]),
    );
    assert_eq!(result.map(|(status, _)| status), Ok(200));
    assert_eq!(fake.raw("POST /api/x").map(|b| b.len()), Some(n));
}

#[test]
fn a_certificate_the_device_cannot_vouch_for_is_refused_and_says_why() {
    let fake = Fake::start(|_, _| Reply::Http(200, "{}".to_owned()));
    let front = before(&fake);
    let other = Front::start(fake.port);
    let cases = [
        (
            sealed(&front, "localhost", trusting(&other)),
            "Tls(Untrusted)",
        ),
        (
            sealed(&front, "localhost", Roots::Only(Vec::new())),
            "Tls(Untrusted)",
        ),
        (
            sealed(&front, "example.com", trusting(&front)),
            "Tls(WrongName)",
        ),
    ];
    for (addr, why) in cases {
        let (result, _, _) = probe(addr);
        assert_eq!(result.unwrap_err(), why);
    }
    let named = Front::named(fake.port, &["elsewhere.test"]);
    let (result, _, _) = probe(sealed(&named, "localhost", trusting(&named)));
    assert_eq!(result.unwrap_err(), "Tls(WrongName)");
    let old = Front::expired(fake.port);
    let (result, _, _) = probe(sealed(&old, "localhost", trusting(&old)));
    assert_eq!(result.unwrap_err(), "Tls(Expired)");
    assert!(fake.requests().is_empty(), "nothing got past the front");
}

#[test]
fn https_to_a_plain_server_is_a_failed_secure_connection() {
    // As a plain HTTP server answers bytes it cannot read.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let _ = stream.read(&mut [0u8; 1024]);
        let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\n\r\n");
    });
    let addr = Addr::Tls(
        ([127, 0, 0, 1], port).into(),
        Tls {
            name: ServerName::try_from("localhost").unwrap(),
            config: tls::config(&Roots::Only(Vec::new())),
        },
    );
    let (result, _, _) = probe(addr);
    assert_eq!(result.unwrap_err(), "Tls(Other)");
}

#[test]
fn an_answer_cut_short_reads_as_cut_however_the_server_hangs_up() {
    let fake = Fake::start(|_, _| Reply::Short(b"part".to_vec(), 10));
    for front in [before(&fake), {
        let f = Front::abrupt(fake.port);
        fake.reached_as(format!("localhost:{}", f.port));
        f
    }] {
        let (result, _, _) = probe(sealed(&front, "localhost", trusting(&front)));
        let why = result.unwrap_err();
        assert!(why.starts_with("Http("), "{why}");
    }
}

#[test]
fn each_refusal_has_its_own_words() {
    let app = App::new(Box::new(Memory::default()));
    let words = [
        TlsFailure::Untrusted,
        TlsFailure::WrongName,
        TlsFailure::Expired,
        TlsFailure::Other,
    ]
    .map(|f| app.net_error(&NetError::Tls(f)));
    assert_eq!(
        words,
        [
            "The server's certificate is not one this device trusts",
            "The server's certificate is for another name",
            "The server's certificate is out of date, or this device's clock is wrong",
            "Couldn't make a secure connection",
        ]
    );
}

#[test]
fn without_aes_chacha_goes_first_in_each_version() {
    let order = |aes| -> Vec<CipherSuite> {
        provider(aes)
            .cipher_suites
            .iter()
            .map(rustls::SupportedCipherSuite::suite)
            .collect()
    };
    let slow = order(false);
    assert_eq!(slow[0], CipherSuite::TLS13_CHACHA20_POLY1305_SHA256);
    let at = |suite| slow.iter().position(|s| *s == suite).unwrap();
    assert!(
        at(CipherSuite::TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256)
            < at(CipherSuite::TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256)
    );
    assert_eq!(order(true)[0], CipherSuite::TLS13_AES_256_GCM_SHA384);
}

#[test]
fn a_chat_over_https_reads_sends_and_says_goodbye() {
    let fake = server();
    let front = before(&fake);
    let address = format!("https://localhost:{}", front.port);
    let (mut d, app) = signed_in_to(&fake, &address, trusting(&front), 170);
    opened(&mut d, &app);
    d.keys("r");
    let until = Instant::now() + Duration::from_secs(10);
    while !fake
        .heard()
        .iter()
        .any(|f| f.contains(r#""type":"socket.configure""#))
    {
        assert!(Instant::now() < until, "{:?}", fake.heard());
        d.pump(10);
    }
    d.pause();
    while !fake.heard().iter().any(|f| f == "close 1000") {
        assert!(Instant::now() < until, "{:?}", fake.heard());
        d.pump(10);
    }
    let head = fake.head("GET /api/sessions").unwrap();
    assert!(head.contains("Host: localhost:"), "{head}");
}
