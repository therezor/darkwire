use darkwire_cardputer::net::ws::{
    Decoder, Frame, Opcode, WsError, accept, close, encode, key, upgrade,
};

/// A frame as a server sends it: unmasked.
fn server(fin: bool, op: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![if fin { 0x80 } else { 0 } | op];
    match payload.len() {
        n if n < 126 => out.push(n as u8),
        n if n <= 0xFFFF => {
            out.push(126);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        n => {
            out.push(127);
            out.extend_from_slice(&(n as u64).to_be_bytes());
        }
    }
    out.extend_from_slice(payload);
    out
}

fn text(s: &str) -> Vec<u8> {
    server(true, 0x1, s.as_bytes())
}

/// Every frame in `bytes`, pushed in pieces of `step`.
fn frames(max: usize, bytes: &[u8], step: usize) -> Result<Vec<Frame>, WsError> {
    let mut d = Decoder::new(max);
    let mut out = Vec::new();
    for piece in bytes.chunks(step) {
        d.push(piece);
        while let Some(frame) = d.frame()? {
            out.push(frame);
        }
    }
    Ok(out)
}

/// The same frames whatever the reads were split at.
fn every_split(max: usize, bytes: &[u8]) -> Vec<Frame> {
    let whole = frames(max, bytes, bytes.len().max(1)).unwrap();
    for step in 1..bytes.len() {
        assert_eq!(
            frames(max, bytes, step).unwrap(),
            whole,
            "split every {step} bytes"
        );
    }
    whole
}

#[test]
fn the_accept_for_the_rfcs_own_key_is_the_rfcs() {
    assert_eq!(key(b"the sample nonce"), "dGhlIHNhbXBsZSBub25jZQ==");
    assert_eq!(
        accept("dGhlIHNhbXBsZSBub25jZQ=="),
        "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
    );
}

#[test]
fn the_upgrade_names_the_key_and_the_token() {
    let req = String::from_utf8(upgrade(
        "10.0.0.2:3000",
        "/ws?session=a",
        "KEY",
        Some("tok"),
    ))
    .unwrap();
    assert!(req.starts_with("GET /ws?session=a HTTP/1.1\r\nHost: 10.0.0.2:3000\r\n"));
    assert!(req.contains("Sec-WebSocket-Key: KEY\r\n"));
    assert!(req.contains("Authorization: Bearer tok\r\n"));
    assert!(req.ends_with("\r\n\r\n"));
    let bare = String::from_utf8(upgrade("h", "/ws", "K", None)).unwrap();
    assert!(!bare.contains("Authorization"));
}

/// What a server reads from a client frame.
fn unmask(frame: &[u8]) -> (u8, Vec<u8>) {
    assert_eq!(frame[0] & 0x80, 0x80, "final");
    assert_eq!(frame[1] & 0x80, 0x80, "masked");
    let (len, at) = match frame[1] & 0x7F {
        126 => (u16::from_be_bytes([frame[2], frame[3]]) as usize, 4),
        127 => (
            u64::from_be_bytes(frame[2..10].try_into().unwrap()) as usize,
            10,
        ),
        n => (n as usize, 2),
    };
    let mask = &frame[at..at + 4];
    let body = frame[at + 4..]
        .iter()
        .enumerate()
        .map(|(i, b)| b ^ mask[i % 4])
        .collect::<Vec<_>>();
    assert_eq!(body.len(), len);
    (frame[0] & 0x0F, body)
}

#[test]
fn a_client_frame_is_masked_at_every_length_form() {
    for len in [0usize, 1, 125, 126, 127, 0xFFFF, 0x1_0000] {
        let payload: Vec<u8> = (0..len).map(|i| (i % 251) as u8).collect();
        let frame = encode(Opcode::Text, &payload, [1, 2, 3, 4]);
        assert_eq!(unmask(&frame), (0x1, payload), "length {len}");
    }
    assert_eq!(unmask(&close(1000, [9, 9, 9, 9])), (0x8, vec![0x03, 0xE8]));
}

#[test]
fn texts_pings_and_closes_come_out_whole_however_they_arrive() {
    let mut bytes = text("hello");
    bytes.extend(server(true, 0x9, b"p"));
    bytes.extend(server(true, 0xA, b""));
    bytes.extend(text(&"é".repeat(200)));
    bytes.extend(server(true, 0x8, &[0x0F, 0xA1]));
    bytes.extend(server(true, 0x8, b""));
    assert_eq!(
        every_split(1 << 20, &bytes),
        vec![
            Frame::Text("hello".into()),
            Frame::Ping(b"p".to_vec()),
            Frame::Pong,
            Frame::Text("é".repeat(200)),
            Frame::Close(Some(4001)),
            Frame::Close(None),
        ]
    );
}

#[test]
fn a_fragmented_message_is_joined_around_a_ping() {
    let mut bytes = server(false, 0x1, b"hel");
    bytes.extend(server(true, 0x9, b""));
    bytes.extend(server(false, 0x0, b"lo "));
    bytes.extend(server(true, 0x0, b"there"));
    assert_eq!(
        every_split(1 << 20, &bytes),
        vec![Frame::Ping(Vec::new()), Frame::Text("hello there".into())]
    );
}

#[test]
fn a_binary_message_is_read_and_dropped() {
    assert_eq!(
        every_split(64, &server(true, 0x2, &[7; 40])),
        vec![Frame::Binary(40)]
    );
}

#[test]
fn a_message_past_the_cap_is_skipped_and_the_next_is_read() {
    let mut bytes = text(&"x".repeat(300));
    bytes.extend(text("after"));
    assert_eq!(
        every_split(100, &bytes),
        vec![Frame::Skipped(300), Frame::Text("after".into())]
    );

    // Fragments past the cap: the ones before it, and the ones after.
    let mut bytes = server(false, 0x1, &[b'a'; 60]);
    bytes.extend(server(false, 0x0, &[b'b'; 60]));
    bytes.extend(server(true, 0x9, b""));
    bytes.extend(server(true, 0x0, &[b'c'; 60]));
    bytes.extend(text("next"));
    assert_eq!(
        every_split(100, &bytes),
        vec![
            Frame::Ping(Vec::new()),
            Frame::Skipped(180),
            Frame::Text("next".into())
        ]
    );
}

#[test]
fn a_skipped_message_is_never_held() {
    let mut d = Decoder::new(1024);
    let big = text(&"z".repeat(5 << 20));
    let mut most = 0;
    let mut out = Vec::new();
    for piece in big.chunks(4096) {
        d.push(piece);
        out.extend(d.frame().unwrap());
        most = most.max(d.buffered());
    }
    d.push(&text("ok"));
    out.extend(d.frame().unwrap());
    assert_eq!(out, vec![Frame::Skipped(5 << 20), Frame::Text("ok".into())]);
    assert!(most <= 4096, "held {most} bytes of a skipped message");
}

#[test]
fn a_frame_no_server_may_send_breaks_the_stream() {
    let cases: [(Vec<u8>, WsError); 7] = [
        (
            vec![0x81, 0x81, 0, 0, 0, 0, b'a'],
            WsError::Protocol("masked server frame"),
        ),
        (vec![0xC1, 0x00], WsError::Protocol("reserved bits set")),
        (vec![0x83, 0x00], WsError::Protocol("unknown opcode")),
        (
            server(false, 0x9, b""),
            WsError::Protocol("control frame fragmented or too long"),
        ),
        (
            server(true, 0x9, &[0; 126]),
            WsError::Protocol("control frame fragmented or too long"),
        ),
        (
            server(true, 0x0, b"a"),
            WsError::Protocol("continuation without a message"),
        ),
        (server(true, 0x1, &[0xFF, 0xFE]), WsError::Utf8),
    ];
    for (bytes, error) in cases {
        assert_eq!(
            frames(1 << 20, &bytes, bytes.len()),
            Err(error),
            "{bytes:?}"
        );
    }
    let mut nested = server(false, 0x1, b"a");
    nested.extend(text("b"));
    assert_eq!(
        frames(1 << 20, &nested, nested.len()),
        Err(WsError::Protocol("new message inside another"))
    );
}
