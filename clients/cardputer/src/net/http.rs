//! HTTP/1.1 for one known server: a request out, a response in. Content-Length,
//! chunked and read-to-close bodies, each under a cap. No redirects, proxies
//! or cookies: the server is DarkWire. TLS, when there is any, is the
//! socket's (`sock.rs`).

use std::fmt::Write as _;

/// The most a response head may take.
const MAX_HEAD: usize = 16 * 1024;

/// Why a response could not be read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpError {
    /// The head or the body is past its cap.
    TooLarge,
    /// Bytes that are not an HTTP/1.1 response.
    Malformed(&'static str),
    /// The connection ended before the response did.
    Truncated,
}

/// A request for `path` with a JSON body, closing the connection after its
/// answer.
pub fn request(
    method: &str,
    host: &str,
    path: &str,
    token: Option<&str>,
    body: Option<&[u8]>,
) -> Vec<u8> {
    let mut out = head(
        method,
        host,
        path,
        token,
        body.map(|b| (b.len(), "application/json")),
    );
    out.extend_from_slice(body.unwrap_or_default());
    out
}

/// A request's head, for a body of the given length and media type.
pub fn head(
    method: &str,
    host: &str,
    path: &str,
    token: Option<&str>,
    body: Option<(usize, &str)>,
) -> Vec<u8> {
    let mut head = String::with_capacity(256);
    let _ = write!(
        head,
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nAccept: application/json\r\nConnection: close\r\n"
    );
    if let Some(token) = token {
        let _ = write!(head, "Authorization: Bearer {token}\r\n");
    }
    if let Some((len, kind)) = body {
        let _ = write!(head, "Content-Type: {kind}\r\nContent-Length: {len}\r\n");
    }
    head.push_str("\r\n");
    head.into_bytes()
}

/// A response's status line and headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    /// The status code.
    pub status: u16,
    /// Each header as sent, names lowercased.
    pub headers: Vec<(String, String)>,
}

impl Head {
    /// The first header called `name`, which is lowercase.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    /// The value of the cookie `name` among the `Set-Cookie` headers.
    pub fn cookie(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .filter(|(n, _)| n == "set-cookie")
            .filter_map(|(_, v)| v.split(';').next()?.split_once('='))
            .find(|(n, _)| n.trim() == name)
            .map(|(_, v)| v.trim())
    }
}

/// The head at the start of `buf`, and how many bytes it took.
pub fn parse_head(buf: &[u8]) -> Result<Option<(Head, usize)>, HttpError> {
    let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return if buf.len() > MAX_HEAD {
            Err(HttpError::TooLarge)
        } else {
            Ok(None)
        };
    };
    let text =
        std::str::from_utf8(&buf[..end]).map_err(|_| HttpError::Malformed("head is not UTF-8"))?;
    let mut lines = text.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.splitn(3, ' ');
    let (Some(version), Some(code)) = (parts.next(), parts.next()) else {
        return Err(HttpError::Malformed("status line"));
    };
    if !version.starts_with("HTTP/1.") {
        return Err(HttpError::Malformed("not HTTP/1"));
    }
    let status = code
        .parse::<u16>()
        .map_err(|_| HttpError::Malformed("status code"))?;
    let headers = lines
        .map(|line| {
            line.split_once(':')
                .map(|(n, v)| (n.trim().to_ascii_lowercase(), v.trim().to_owned()))
                .ok_or(HttpError::Malformed("header line"))
        })
        .collect::<Result<_, _>>()?;
    Ok(Some((Head { status, headers }, end + 4)))
}

/// A whole response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    /// Status and headers.
    pub head: Head,
    /// The body, de-chunked.
    pub body: Vec<u8>,
}

/// How the body's end is known.
enum Body {
    Length(usize),
    Chunked(Chunk),
    UntilClose,
}

/// Where a chunked body stands.
#[derive(Clone, Copy)]
enum Chunk {
    Size,
    Data(usize),
    DataEnd,
    Trailers,
}

/// Reads one response from the bytes as they come.
pub struct Reader {
    buf: Vec<u8>,
    head: Option<(Head, Body)>,
    body: Vec<u8>,
    max: usize,
}

impl Reader {
    /// A reader that refuses a body past `max` bytes.
    pub fn new(max: usize) -> Self {
        Self {
            buf: Vec::new(),
            head: None,
            body: Vec::new(),
            max,
        }
    }

    /// Takes bytes; the response once it is whole.
    pub fn push(&mut self, bytes: &[u8]) -> Result<Option<Response>, HttpError> {
        self.buf.extend_from_slice(bytes);
        if self.head.is_none() {
            let Some((head, used)) = parse_head(&self.buf)? else {
                return Ok(None);
            };
            self.buf.drain(..used);
            let body = body_of(&head)?;
            if let Body::Length(n) = body
                && n > self.max
            {
                return Err(HttpError::TooLarge);
            }
            self.head = Some((head, body));
        }
        self.advance()
    }

    /// The connection closed: the response, when that is how its body ends.
    pub fn eof(&mut self) -> Result<Response, HttpError> {
        match self.head.take() {
            Some((head, Body::UntilClose)) => {
                self.body.append(&mut self.buf);
                Ok(Response {
                    head,
                    body: std::mem::take(&mut self.body),
                })
            }
            _ => Err(HttpError::Truncated),
        }
    }

    fn advance(&mut self) -> Result<Option<Response>, HttpError> {
        let Some((_, body)) = self.head.as_mut() else {
            return Ok(None);
        };
        let done = match body {
            Body::Length(n) => {
                if self.buf.len() < *n {
                    return Ok(None);
                }
                self.body = self.buf.drain(..*n).collect();
                true
            }
            Body::UntilClose => {
                if self.body.len() + self.buf.len() > self.max {
                    return Err(HttpError::TooLarge);
                }
                self.body.append(&mut self.buf);
                false
            }
            Body::Chunked(state) => {
                let (next, done) = dechunk(&mut self.buf, &mut self.body, *state, self.max)?;
                *state = next;
                done
            }
        };
        if !done {
            return Ok(None);
        }
        Ok(self.head.take().map(|(head, _)| Response {
            head,
            body: std::mem::take(&mut self.body),
        }))
    }
}

/// How a response says its body ends.
fn body_of(head: &Head) -> Result<Body, HttpError> {
    if head.status == 204 || head.status == 304 || head.status / 100 == 1 {
        return Ok(Body::Length(0));
    }
    if head
        .header("transfer-encoding")
        .is_some_and(|v| v.eq_ignore_ascii_case("chunked"))
    {
        return Ok(Body::Chunked(Chunk::Size));
    }
    match head.header("content-length") {
        Some(n) => n
            .parse()
            .map(Body::Length)
            .map_err(|_| HttpError::Malformed("content-length")),
        None => Ok(Body::UntilClose),
    }
}

/// Moves whole chunks from `buf` into `body`. True once the last is read.
fn dechunk(
    buf: &mut Vec<u8>,
    body: &mut Vec<u8>,
    mut state: Chunk,
    max: usize,
) -> Result<(Chunk, bool), HttpError> {
    loop {
        match state {
            Chunk::Size => {
                let Some(line) = take_line(buf)? else {
                    return Ok((state, false));
                };
                let hex = line.split(';').next().unwrap_or_default().trim();
                let n = usize::from_str_radix(hex, 16)
                    .map_err(|_| HttpError::Malformed("chunk size"))?;
                if body.len().saturating_add(n) > max {
                    return Err(HttpError::TooLarge);
                }
                state = if n == 0 {
                    Chunk::Trailers
                } else {
                    Chunk::Data(n)
                };
            }
            Chunk::Data(n) => {
                let take = n.min(buf.len());
                body.extend(buf.drain(..take));
                state = if take == n {
                    Chunk::DataEnd
                } else {
                    Chunk::Data(n - take)
                };
                if take < n {
                    return Ok((state, false));
                }
            }
            Chunk::DataEnd => {
                if buf.len() < 2 {
                    return Ok((state, false));
                }
                if &buf[..2] != b"\r\n" {
                    return Err(HttpError::Malformed("chunk end"));
                }
                buf.drain(..2);
                state = Chunk::Size;
            }
            Chunk::Trailers => {
                let Some(line) = take_line(buf)? else {
                    return Ok((state, false));
                };
                if line.is_empty() {
                    return Ok((state, true));
                }
            }
        }
    }
}

/// One CRLF line from the front of `buf`, without its CRLF.
fn take_line(buf: &mut Vec<u8>) -> Result<Option<String>, HttpError> {
    let Some(end) = buf.windows(2).position(|w| w == b"\r\n") else {
        return if buf.len() > MAX_HEAD {
            Err(HttpError::TooLarge)
        } else {
            Ok(None)
        };
    };
    let line = String::from_utf8(buf[..end].to_vec()).map_err(|_| HttpError::Malformed("line"))?;
    buf.drain(..end + 2);
    Ok(Some(line))
}
