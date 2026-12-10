use darkwire_cardputer::net::http::{HttpError, Reader, Response, parse_head, request};

/// The response in `bytes`, pushed in pieces of `step`, then the close.
fn read(max: usize, bytes: &[u8], step: usize) -> Result<Response, HttpError> {
    let mut reader = Reader::new(max);
    for piece in bytes.chunks(step.max(1)) {
        if let Some(response) = reader.push(piece)? {
            return Ok(response);
        }
    }
    reader.eof()
}

/// The same answer whatever the reads were split at.
fn every_split(max: usize, bytes: &[u8]) -> Result<Response, HttpError> {
    let whole = read(max, bytes, bytes.len());
    for step in 1..bytes.len() {
        assert_eq!(read(max, bytes, step), whole, "split every {step} bytes");
    }
    whole
}

#[test]
fn a_request_carries_its_token_and_body() {
    let req = String::from_utf8(request("POST", "h:1", "/api/x", Some("t"), Some(b"{}"))).unwrap();
    assert_eq!(
        req,
        "POST /api/x HTTP/1.1\r\nHost: h:1\r\nAccept: application/json\r\nConnection: close\r\n\
         Authorization: Bearer t\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}"
    );
    let get = String::from_utf8(request("GET", "h:1", "/", None, None)).unwrap();
    assert!(!get.contains("Authorization") && !get.contains("Content-Length"));
}

#[test]
fn a_sized_body_is_read_to_its_length() {
    let r = every_split(
        64,
        b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nX-A: b\r\n\r\nhelloEXTRA",
    )
    .unwrap();
    assert_eq!(
        (r.head.status, r.body.as_slice()),
        (200, b"hello".as_slice())
    );
    assert_eq!(r.head.header("x-a"), Some("b"));
}

#[test]
fn a_chunked_body_is_joined_with_extensions_and_trailers() {
    let bytes = b"HTTP/1.1 201 Created\r\nTransfer-Encoding: chunked\r\n\r\n\
                  4;name=v\r\nwiki\r\n5\r\npedia\r\n0\r\nTrailer: x\r\n\r\n";
    let r = every_split(64, bytes).unwrap();
    assert_eq!(
        (r.head.status, r.body.as_slice()),
        (201, b"wikipedia".as_slice())
    );
}

#[test]
fn a_body_with_no_length_ends_at_the_close() {
    let r = every_split(64, b"HTTP/1.1 200 OK\r\n\r\nall of it").unwrap();
    assert_eq!(r.body, b"all of it");
}

#[test]
fn no_content_has_no_body() {
    let r = every_split(64, b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
    assert_eq!((r.head.status, r.body.len()), (204, 0));
}

#[test]
fn a_close_before_the_end_is_a_truncated_response() {
    assert_eq!(
        read(64, b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nhalf", 100),
        Err(HttpError::Truncated)
    );
    assert_eq!(
        read(64, b"HTTP/1.1 200 OK\r\n", 100),
        Err(HttpError::Truncated)
    );
}

#[test]
fn every_body_past_the_cap_is_refused() {
    let sized = b"HTTP/1.1 200 OK\r\nContent-Length: 65\r\n\r\n";
    assert_eq!(read(64, sized, 100), Err(HttpError::TooLarge));
    let chunked = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n41\r\n";
    assert_eq!(read(64, chunked, 100), Err(HttpError::TooLarge));
    let mut open = b"HTTP/1.1 200 OK\r\n\r\n".to_vec();
    open.extend([b'a'; 65]);
    assert_eq!(read(64, &open, 100), Err(HttpError::TooLarge));
    let head = vec![b'a'; 17 * 1024];
    assert_eq!(read(64, &head, 100), Err(HttpError::TooLarge));
}

#[test]
fn bytes_that_are_not_http_are_refused() {
    assert_eq!(
        read(64, b"SSH-2.0 OpenSSH x\r\n\r\n", 100),
        Err(HttpError::Malformed("not HTTP/1"))
    );
    assert_eq!(
        read(64, b"HTTP/1.1 OK\r\n\r\n", 100),
        Err(HttpError::Malformed("status code"))
    );
    assert_eq!(
        read(64, b"HTTP/1.1 200 OK\r\nno colon\r\n\r\n", 100),
        Err(HttpError::Malformed("header line"))
    );
    assert_eq!(
        read(
            64,
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
            100
        ),
        Err(HttpError::Malformed("chunk size"))
    );
}

#[test]
fn the_session_cookie_is_read_from_its_header() {
    let bytes = b"HTTP/1.1 200 OK\r\nSet-Cookie: other=1; Path=/\r\n\
                  set-cookie: darkwire_session=abc.def; HttpOnly; Path=/\r\nContent-Length: 0\r\n\r\n";
    let r = read(64, bytes, 100).unwrap();
    assert_eq!(r.head.cookie("darkwire_session"), Some("abc.def"));
    assert_eq!(r.head.cookie("missing"), None);
}

#[test]
fn a_head_says_where_the_next_bytes_start() {
    let bytes = b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n\x81\x02hi";
    let (head, used) = parse_head(bytes).unwrap().unwrap();
    assert_eq!(
        (head.status, &bytes[used..]),
        (101, b"\x81\x02hi".as_slice())
    );
    assert_eq!(parse_head(b"HTTP/1.1 101 x\r\n").unwrap(), None);
}
