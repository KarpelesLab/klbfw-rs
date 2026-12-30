//! A minimal HTTP/1.1 client that streams a request body from a reader.
//!
//! rsurl 0.1.25's blocking [`rsurl::Request`] only takes the body as a
//! `Vec<u8>` and writes it in one go, with no upload-progress hook, so sending
//! a multi-gigabyte `PUT` through it means holding the whole body in memory
//! and learning nothing until the response arrives. Upload bodies therefore go
//! through this sender instead, built on rsurl's public transport pieces
//! ([`rsurl::net::DirectConnector`] for the dial, [`rsurl::tls::connect_over`]
//! for verified TLS, [`rsurl::Url`] for parsing). It:
//!
//! * writes the head with a known `Content-Length`, then copies the body from
//!   the reader in [`CHUNK`]-sized pieces, reporting each piece once it has
//!   been written to the socket;
//! * keeps the socket on a short poll timeout ([`POLL`]) so a cancellation is
//!   noticed within that interval even while a read or write is blocked,
//!   while still enforcing an idle timeout and an overall deadline;
//! * reads the response head and a bounded amount of body (enough for error
//!   messages and S3's empty part replies), and sends `Connection: close` so
//!   no connection state outlives the call.
//!
//! It is deliberately narrow: `http` and `https` only, no proxies, no
//! redirects, no HTTP/2. Small requests (S3 initiate/complete/abort) keep
//! using rsurl.

use crate::error::{RestError, Result};
use rsurl::net::{Connector, DirectConnector, NetStream};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::time::{Duration, Instant};

/// Socket timeout used to wake up and check for cancellation.
pub(super) const POLL: Duration = Duration::from_millis(100);
/// Body bytes copied per write (and per progress report).
const CHUNK: usize = 64 * 1024;
/// Largest response head accepted.
const MAX_HEAD: u64 = 64 * 1024;
/// Response body bytes kept (the rest is ignored; the connection is closed).
const MAX_BODY: usize = 1024 * 1024;

/// Timeouts for one request.
#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// Connect phase, per resolved address.
    pub connect: Duration,
    /// Longest stretch without any socket progress.
    pub idle: Duration,
    /// Whole request, from connect to the end of the response.
    pub total: Duration,
}

/// The parts of a response the uploader needs.
#[derive(Debug)]
pub(super) struct Response {
    pub status: u16,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Response {
    /// First header named `name` (case-insensitive).
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// The marker error a [`PollStream`] returns once the request is cancelled.
fn cancelled_io() -> io::Error {
    io::Error::other("upload cancelled")
}

/// A transport error, as opposed to a local I/O error reading the body.
fn net_err(e: io::Error) -> RestError {
    RestError::Transport(rsurl::Error::Io(e))
}

/// A socket kept on a short timeout so blocked reads and writes wake up to
/// check `cancelled`, the idle timeout and the overall deadline.
struct PollStream<'a> {
    inner: Box<dyn NetStream>,
    cancelled: &'a (dyn Fn() -> bool + Sync),
    idle: Duration,
    deadline: Instant,
}

impl PollStream<'_> {
    fn retry<T>(
        &mut self,
        mut op: impl FnMut(&mut dyn NetStream) -> io::Result<T>,
    ) -> io::Result<T> {
        let started = Instant::now();
        loop {
            if (self.cancelled)() {
                return Err(cancelled_io());
            }
            if Instant::now() >= self.deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "upload request exceeded its time limit",
                ));
            }
            match op(&mut *self.inner) {
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    if started.elapsed() >= self.idle {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "upload connection idle for too long",
                        ));
                    }
                }
                r => return r,
            }
        }
    }
}

impl Read for PollStream<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.retry(|s| s.read(buf))
    }
}

impl Write for PollStream<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.retry(|s| s.write(buf))
    }

    fn flush(&mut self) -> io::Result<()> {
        self.retry(|s| s.flush())
    }
}

/// A plain or TLS connection over a [`PollStream`].
enum Conn<'a> {
    Plain(PollStream<'a>),
    Tls(Box<rsurl::tls::TlsStream<PollStream<'a>>>),
}

impl Read for Conn<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.read(buf),
            Conn::Tls(s) => s.read(buf),
        }
    }
}

impl Write for Conn<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Conn::Plain(s) => s.write(buf),
            Conn::Tls(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Conn::Plain(s) => s.flush(),
            Conn::Tls(s) => s.flush(),
        }
    }
}

/// Send `method url` with `headers` and exactly `len` body bytes read from
/// `body`, calling `on_sent(n)` after each `n` body bytes are written to the
/// socket.
///
/// Errors: [`RestError::Cancelled`] once `cancelled()` turns true (checked at
/// least every [`POLL`]); [`RestError::Transport`] for network failures and
/// timeouts; [`RestError::Io`] when `body` fails or ends early. A non-2xx
/// status is returned as an `Ok` response for the caller to judge.
#[allow(clippy::too_many_arguments)]
pub(super) fn send(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &mut dyn Read,
    len: u64,
    cancelled: &(dyn Fn() -> bool + Sync),
    limits: Limits,
    on_sent: &mut dyn FnMut(u64),
) -> Result<Response> {
    let r = send_inner(method, url, headers, body, len, cancelled, limits, on_sent);
    if cancelled() {
        return Err(RestError::Cancelled);
    }
    r
}

#[allow(clippy::too_many_arguments)]
fn send_inner(
    method: &str,
    url: &str,
    headers: &[(&str, &str)],
    body: &mut dyn Read,
    len: u64,
    cancelled: &(dyn Fn() -> bool + Sync),
    limits: Limits,
    on_sent: &mut dyn FnMut(u64),
) -> Result<Response> {
    let mut url = rsurl::Url::parse(url)?;
    url.set_idn(true)?;
    let tls = match url.scheme.as_str() {
        "https" => true,
        "http" => false,
        other => {
            return Err(RestError::RequestBuild(format!(
                "unsupported upload URL scheme: {other}"
            )))
        }
    };
    let head = request_head(method, &url, tls, headers, len)?;

    if cancelled() {
        return Err(RestError::Cancelled);
    }
    let deadline = Instant::now() + limits.total;
    let sock = DirectConnector.connect(url.host_unbracketed(), url.port, Some(limits.connect))?;
    sock.set_read_timeout(Some(POLL)).map_err(net_err)?;
    sock.set_write_timeout(Some(POLL)).map_err(net_err)?;
    let sock = PollStream {
        inner: sock,
        cancelled,
        idle: limits.idle,
        deadline,
    };
    let mut conn = if tls {
        Conn::Tls(Box::new(rsurl::tls::connect_over(
            sock,
            url.host_unbracketed(),
        )?))
    } else {
        Conn::Plain(sock)
    };

    match write_request(&mut conn, &head, body, len, on_sent) {
        Ok(()) => {}
        // The server may answer (e.g. 403) and close before taking the whole
        // body; prefer its answer to the broken-pipe error.
        Err(WriteError::Net(e)) if !cancelled() => {
            return match read_response(&mut conn, method) {
                Ok(resp) if resp.status >= 300 => Ok(resp),
                _ => Err(net_err(e)),
            };
        }
        Err(WriteError::Net(e)) => return Err(net_err(e)),
        Err(WriteError::Body(e)) => return Err(RestError::Io(e)),
    }
    read_response(&mut conn, method).map_err(net_err)
}

/// Build the request line and headers.
fn request_head(
    method: &str,
    url: &rsurl::Url,
    tls: bool,
    headers: &[(&str, &str)],
    len: u64,
) -> Result<Vec<u8>> {
    let default_port = if tls { 443 } else { 80 };
    let host = if url.port == default_port {
        url.host.clone()
    } else {
        format!("{}:{}", url.host, url.port)
    };
    let mut head = format!(
        "{} {} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        method, url.path, host, len
    );
    for (name, value) in headers {
        let bad = |s: &str| s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0);
        if name.is_empty() || bad(name) || name.contains(':') || bad(value) {
            return Err(RestError::RequestBuild(format!(
                "invalid upload header {name:?}"
            )));
        }
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    Ok(head.into_bytes())
}

enum WriteError {
    /// Writing to the connection failed.
    Net(io::Error),
    /// Reading the body source failed, or it ended before `len` bytes.
    Body(io::Error),
}

fn write_request(
    conn: &mut Conn<'_>,
    head: &[u8],
    body: &mut dyn Read,
    len: u64,
    on_sent: &mut dyn FnMut(u64),
) -> std::result::Result<(), WriteError> {
    conn.write_all(head).map_err(WriteError::Net)?;
    let mut buf = vec![0u8; usize::try_from(len).map_or(CHUNK, |l| l.min(CHUNK))];
    let mut remaining = len;
    while remaining > 0 {
        let want = buf
            .len()
            .min(usize::try_from(remaining).unwrap_or(usize::MAX));
        let n = match body.read(&mut buf[..want]) {
            Ok(0) => {
                return Err(WriteError::Body(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("upload body ended {remaining} bytes early"),
                )))
            }
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(WriteError::Body(e)),
        };
        conn.write_all(&buf[..n]).map_err(WriteError::Net)?;
        remaining -= n as u64;
        on_sent(n as u64);
    }
    conn.flush().map_err(WriteError::Net)
}

/// Read one line (with its terminator) into `line`, refusing to read past
/// `*budget` bytes in total.
fn read_line<R: BufRead>(r: &mut R, line: &mut Vec<u8>, budget: &mut u64) -> io::Result<()> {
    line.clear();
    let n = r.take(*budget).read_until(b'\n', line)?;
    *budget -= n as u64;
    if line.last() != Some(&b'\n') {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            if n == 0 {
                "connection closed before the response"
            } else {
                "malformed or oversized response head"
            },
        ));
    }
    while matches!(line.last(), Some(b'\n' | b'\r')) {
        line.pop();
    }
    Ok(())
}

fn bad_data(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg.to_string())
}

/// Read the response head (skipping `1xx` interim responses) and up to
/// [`MAX_BODY`] bytes of body.
fn read_response<S: Read>(conn: S, method: &str) -> io::Result<Response> {
    let mut r = BufReader::new(conn);
    let mut budget = MAX_HEAD;
    let mut line = Vec::new();
    let (status, headers) = loop {
        read_line(&mut r, &mut line, &mut budget)?;
        let status_line = String::from_utf8_lossy(&line).into_owned();
        let mut parts = status_line.split_ascii_whitespace();
        let status: u16 = match (parts.next(), parts.next()) {
            (Some(v), Some(code)) if v.starts_with("HTTP/1.") => code
                .parse()
                .map_err(|_| bad_data("malformed status line"))?,
            _ => return Err(bad_data("malformed status line")),
        };
        let mut headers = Vec::new();
        loop {
            read_line(&mut r, &mut line, &mut budget)?;
            if line.is_empty() {
                break;
            }
            let text = String::from_utf8_lossy(&line);
            let (k, v) = text
                .split_once(':')
                .ok_or_else(|| bad_data("malformed response header"))?;
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
        if (100..200).contains(&status) {
            continue;
        }
        break (status, headers);
    };
    let mut resp = Response {
        status,
        headers,
        body: Vec::new(),
    };
    if method.eq_ignore_ascii_case("HEAD") || status == 204 || status == 304 {
        return Ok(resp);
    }

    let chunked = resp
        .header("Transfer-Encoding")
        .is_some_and(|te| te.to_ascii_lowercase().contains("chunked"));
    if chunked {
        loop {
            let mut budget = MAX_HEAD;
            read_line(&mut r, &mut line, &mut budget)?;
            let text = String::from_utf8_lossy(&line);
            let size_str = text.split(';').next().unwrap_or("").trim();
            let size =
                u64::from_str_radix(size_str, 16).map_err(|_| bad_data("malformed chunk size"))?;
            if size == 0 {
                break; // trailers are not needed: the connection is closed
            }
            let room = (MAX_BODY - resp.body.len()) as u64;
            if size > room {
                break; // enough for an error message
            }
            (&mut r).take(size).read_to_end(&mut resp.body)?;
            read_line(&mut r, &mut line, &mut budget)?;
        }
    } else {
        let len = match resp.header("Content-Length") {
            Some(v) => Some(
                v.parse::<u64>()
                    .map_err(|_| bad_data("malformed Content-Length"))?,
            ),
            None => None,
        };
        let cap = len.unwrap_or(u64::MAX).min(MAX_BODY as u64);
        (&mut r).take(cap).read_to_end(&mut resp.body)?;
        if len.is_some_and(|l| (resp.body.len() as u64) < l.min(cap)) {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "connection closed in the response body",
            ));
        }
    }
    Ok(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn response_parsing() {
        let raw = b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nETag: \"abc\"\r\n\
                    Content-Length: 5\r\n\r\nhelloEXTRA";
        let r = read_response(&raw[..], "PUT").unwrap();
        assert_eq!(r.status, 200);
        assert_eq!(r.header("etag"), Some("\"abc\""));
        assert_eq!(r.body, b"hello");

        let raw = b"HTTP/1.1 500 Oops\r\nTransfer-Encoding: chunked\r\n\r\n\
                    3;x=y\r\nabc\r\n2\r\nde\r\n0\r\n\r\n";
        let r = read_response(&raw[..], "PUT").unwrap();
        assert_eq!((r.status, &r.body[..]), (500, &b"abcde"[..]));

        // No length: read to EOF.
        let r = read_response(&b"HTTP/1.0 404 NF\r\n\r\nnope"[..], "PUT").unwrap();
        assert_eq!((r.status, &r.body[..]), (404, &b"nope"[..]));

        // Truncated body, empty reply and garbage are errors.
        assert!(read_response(
            &b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nab"[..],
            "PUT"
        )
        .is_err());
        assert!(read_response(&b""[..], "PUT").is_err());
        assert!(read_response(&b"SMTP 220 hi\r\n\r\n"[..], "PUT").is_err());
    }

    #[test]
    fn request_head_rejects_header_injection() {
        let url = rsurl::Url::parse("http://h:8080/p?q=1").unwrap();
        let head = request_head("PUT", &url, false, &[("A", "b")], 3).unwrap();
        assert_eq!(
            String::from_utf8(head).unwrap(),
            "PUT /p?q=1 HTTP/1.1\r\nHost: h:8080\r\nContent-Length: 3\r\n\
             Connection: close\r\nA: b\r\n\r\n"
        );
        assert!(request_head("PUT", &url, false, &[("A", "b\r\nX: y")], 3).is_err());
        assert!(request_head("PUT", &url, false, &[("A:B", "c")], 3).is_err());
    }
}
