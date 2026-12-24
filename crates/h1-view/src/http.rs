//! As much HTTP/1.1 as a browser on the same machine needs: requests with short bodies, one after
//! the other on a connection, and answers of a known length.

use std::io::{self, Read, Write};

/// Longest request line and headers together.
const MAX_HEAD: usize = 16 << 10;
const MAX_HEADERS: usize = 100;
/// Longest body: a password is the biggest thing anybody sends.
const MAX_BODY: usize = 64 << 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Method {
    Get,
    Head,
    Post,
}

#[derive(Debug)]
pub struct Request {
    pub method: Method,
    /// Decoded, without the query.
    pub path: String,
    pub query: Vec<(String, String)>,
    /// Names in lower case.
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    /// The client wants the connection open afterwards.
    pub keep: bool,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|h| h.0 == name).map(|h| h.1.as_str())
    }

    pub fn param(&self, name: &str) -> Option<&str> {
        self.query.iter().find(|q| q.0 == name).map(|q| q.1.as_str())
    }

    /// A parameter that is a number.
    pub fn number<T: std::str::FromStr>(&self, name: &str) -> Option<T> {
        self.param(name)?.parse().ok()
    }
}

/// Why there is no request.
#[derive(Debug)]
pub enum Failure {
    /// Something that gets an answer with this status before the connection is closed.
    Refused(u16),
    /// The connection broke, went quiet or ended half way.
    Lost,
}

/// Takes requests off a connection.
pub struct Requests {
    buf: Vec<u8>,
    /// Bytes of `buf` already looked through for the end of the headers.
    seen: usize,
}

impl Requests {
    pub fn new() -> Requests {
        Requests { buf: Vec::new(), seen: 0 }
    }

    /// The next request, or `None` when the client is done.
    pub fn next(&mut self, from: &mut impl Read) -> Result<Option<Request>, Failure> {
        let head_end = loop {
            // Empty lines before a request are allowed for.
            while self.buf.starts_with(b"\r\n") {
                self.buf.drain(..2);
                self.seen = 0;
            }
            let start = self.seen.saturating_sub(3);
            if let Some(p) = self.buf[start..].windows(4).position(|w| w == b"\r\n\r\n") {
                break start + p;
            }
            self.seen = self.buf.len();
            if self.buf.len() > MAX_HEAD {
                return Err(Failure::Refused(431));
            }
            if !self.fill(from)? {
                return if self.buf.is_empty() { Ok(None) } else { Err(Failure::Lost) };
            }
        };
        if head_end > MAX_HEAD {
            return Err(Failure::Refused(431));
        }
        let (mut req, length) = head(&self.buf[..head_end])?;
        let body = head_end + 4;
        while self.buf.len() < body + length {
            if !self.fill(from)? {
                return Err(Failure::Lost);
            }
        }
        req.body = self.buf[body..body + length].to_vec();
        self.buf.drain(..body + length);
        self.seen = 0;
        Ok(Some(req))
    }

    /// Whether part of another request has arrived already.
    pub fn pending(&self) -> bool {
        !self.buf.is_empty()
    }

    fn fill(&mut self, from: &mut impl Read) -> Result<bool, Failure> {
        let mut part = [0u8; 4096];
        loop {
            match from.read(&mut part) {
                Ok(n) => {
                    self.buf.extend_from_slice(&part[..n]);
                    return Ok(n > 0);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(_) => return Err(Failure::Lost),
            }
        }
    }
}

/// Reads the request line and the headers; also gives the length of the body.
fn head(bytes: &[u8]) -> Result<(Request, usize), Failure> {
    const BAD: Failure = Failure::Refused(400);
    let text = std::str::from_utf8(bytes).map_err(|_| BAD)?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next().unwrap_or("").split(' ');
    let (Some(method), Some(target), Some(version), None) = (first.next(), first.next(), first.next(), first.next()) else {
        return Err(BAD);
    };
    let newer = match version {
        "HTTP/1.1" => true,
        "HTTP/1.0" => false,
        v if v.starts_with("HTTP/") => return Err(Failure::Refused(505)),
        _ => return Err(BAD),
    };
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in lines {
        let Some((name, value)) = line.split_once(':') else { return Err(BAD) };
        // This also turns away lines that continue the one before.
        let token = |b: u8| b.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&b);
        if name.is_empty() || !name.bytes().all(token) || value.bytes().any(|b| b < 0x20 && b != b'\t' || b == 0x7f) {
            return Err(BAD);
        }
        if headers.len() == MAX_HEADERS {
            return Err(Failure::Refused(431));
        }
        let name = name.to_ascii_lowercase();
        // Two of these mean somebody hopes that we read one and somebody else the other.
        if matches!(name.as_str(), "host" | "content-length" | "origin") && headers.iter().any(|h| h.0 == name) {
            return Err(BAD);
        }
        headers.push((name, value.trim_matches([' ', '\t']).to_string()));
    }
    let method = match method {
        "GET" => Method::Get,
        "HEAD" => Method::Head,
        "POST" => Method::Post,
        m if !m.is_empty() && m.bytes().all(|b| b.is_ascii_uppercase()) => return Err(Failure::Refused(405)),
        _ => return Err(BAD),
    };
    // Whole URLs are for proxies.
    if !target.starts_with('/') || target.bytes().any(|b| b < 0x21 || b == 0x7f) {
        return Err(BAD);
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let path = unescape(path, false).ok_or(BAD)?;
    let query = query
        .split('&')
        .filter(|p| !p.is_empty())
        .map(|p| {
            let (k, v) = p.split_once('=').unwrap_or((p, ""));
            Some((unescape(k, true)?, unescape(v, true)?))
        })
        .collect::<Option<Vec<_>>>()
        .ok_or(BAD)?;
    let mut req = Request { method, path, query, headers, body: Vec::new(), keep: newer };
    if req.header("transfer-encoding").is_some() {
        return Err(Failure::Refused(501));
    }
    let length = match req.header("content-length") {
        None => 0,
        Some(v) if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => match v.parse::<usize>() {
            Ok(n) if n <= MAX_BODY => n,
            _ => return Err(Failure::Refused(413)),
        },
        Some(_) => return Err(BAD),
    };
    if let Some(c) = req.header("connection") {
        let has = |what: &str| c.split(',').any(|v| v.trim().eq_ignore_ascii_case(what));
        req.keep = !has("close") && (newer || has("keep-alive"));
    }
    Ok((req, length))
}

/// Undoes %XX and, in queries, the plus signs that stand for spaces.
fn unescape(s: &str, query: bool) -> Option<String> {
    let mut out = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        out.push(match b {
            b'%' => {
                let mut digit = || (bytes.next()? as char).to_digit(16);
                (digit()? * 16 + digit()?) as u8
            }
            b'+' if query => b' ',
            b => b,
        });
    }
    String::from_utf8(out).ok()
}

pub struct Response {
    pub status: u16,
    pub kind: &'static str,
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
    /// The answer goes on until the connection is closed.
    pub open: bool,
}

impl Response {
    pub fn new(status: u16, kind: &'static str, body: impl Into<Vec<u8>>) -> Response {
        Response { status, kind, headers: Vec::new(), body: body.into(), open: false }
    }

    pub fn json(body: String) -> Response {
        Response::new(200, "application/json", body)
    }

    /// A failure and what to tell the person about it.
    pub fn error(status: u16, message: &str) -> Response {
        Response::new(status, "text/plain; charset=utf-8", message)
    }

    pub fn with(mut self, name: &'static str, value: impl Into<String>) -> Response {
        self.headers.push((name, value.into()));
        self
    }

    /// The start of a stream of events for the page.
    pub fn line() -> Response {
        Response { open: true, ..Response::new(200, "text/event-stream", ":\n\n") }
    }

    /// Writes the answer; without its body for HEAD.
    pub fn send(&self, to: &mut impl Write, keep: bool, bare: bool) -> io::Result<()> {
        let mut out = Vec::with_capacity(self.body.len().min(32 << 10) + 512);
        let _ = write!(out, "HTTP/1.1 {} {}\r\n", self.status, reason(self.status));
        // By definition this one has nothing inside, and saying how much is not allowed.
        if self.status != 204 {
            let _ = write!(out, "Content-Type: {}\r\n", self.kind);
        }
        if self.status != 204 && !self.open {
            let _ = write!(out, "Content-Length: {}\r\n", self.body.len());
        }
        let keep = keep && !self.open;
        let _ = write!(out, "Connection: {}\r\n", if keep { "keep-alive" } else { "close" });
        for (name, value) in &self.headers {
            // A line break here would end the header and start whatever follows it.
            let value: String = value.chars().filter(|c| !c.is_control()).collect();
            let _ = write!(out, "{name}: {value}\r\n");
        }
        // Nothing of the document stays in the browser's cache or is of use to other pages.
        out.extend_from_slice(
            b"Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: same-origin\r\n\
              Cross-Origin-Resource-Policy: same-origin\r\nCross-Origin-Opener-Policy: same-origin\r\nX-Frame-Options: DENY\r\n\r\n",
        );
        // A short answer goes in one piece; copying an image for that would cost more than it saves.
        let rest: &[u8] = match (bare, self.body.len() <= 32 << 10) {
            (true, _) => &[],
            (false, true) => {
                out.extend_from_slice(&self.body);
                &[]
            }
            (false, false) => &self.body,
        };
        to.write_all(&out)?;
        to.write_all(rest)?;
        to.flush()
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        302 => "Found",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        413 => "Content Too Large",
        423 => "Locked",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        503 => "Service Unavailable",
        505 => "HTTP Version Not Supported",
        _ => "Error",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Hands its bytes out a few at a time, as a network may.
    struct Slowly<'a>(&'a [u8], usize);

    impl Read for Slowly<'_> {
        fn read(&mut self, to: &mut [u8]) -> io::Result<usize> {
            let n = self.1.min(self.0.len()).min(to.len());
            to[..n].copy_from_slice(&self.0[..n]);
            self.0 = &self.0[n..];
            Ok(n)
        }
    }

    fn one(text: &str) -> Result<Option<Request>, Failure> {
        Requests::new().next(&mut Slowly(text.as_bytes(), 4096))
    }

    fn status(text: &str) -> u16 {
        match one(text) {
            Err(Failure::Refused(s)) => s,
            Err(Failure::Lost) => 0,
            Ok(r) => panic!("{r:?}"),
        }
    }

    #[test]
    fn requests_in_pieces_and_in_a_row() {
        let text = "GET /a%20b/t?p=3&q=uno+dos%26tres&&x HTTP/1.1\r\nHost: 127.0.0.1:80\r\nX-Y:  v \r\n\r\n\
                    \r\nPOST /c HTTP/1.1\r\ncontent-length: 5\r\nConnection: Close\r\n\r\nhola\nHEAD / HTTP/1.0\r\n\r\n";
        for step in [1, 7, 4096] {
            let mut from = Slowly(text.as_bytes(), step);
            let mut r = Requests::new();
            let a = r.next(&mut from).unwrap().unwrap();
            assert_eq!((a.method, a.path.as_str(), a.keep, a.body.len()), (Method::Get, "/a b/t", true, 0));
            assert_eq!((a.number::<u32>("p"), a.param("q"), a.param("x"), a.param("y")), (Some(3), Some("uno dos&tres"), Some(""), None));
            assert_eq!((a.header("host"), a.header("x-y")), (Some("127.0.0.1:80"), Some("v")));
            let b = r.next(&mut from).unwrap().unwrap();
            assert_eq!((b.method, b.body.as_slice(), b.keep), (Method::Post, &b"hola\n"[..], false));
            let c = r.next(&mut from).unwrap().unwrap();
            assert_eq!((c.method, c.keep), (Method::Head, false));
            assert!(r.next(&mut from).unwrap().is_none());
        }
    }

    #[test]
    fn requests_turned_away() {
        let get = |h: &str| status(&format!("GET / HTTP/1.1\r\n{h}\r\n\r\n"));
        assert_eq!(status("GET /\r\n\r\n"), 400);
        assert_eq!(status("GET  / HTTP/1.1\r\n\r\n"), 400);
        assert_eq!(status("GET http://127.0.0.1/ HTTP/1.1\r\n\r\n"), 400);
        assert_eq!(status("GET /%zz HTTP/1.1\r\n\r\n"), 400);
        assert_eq!(status("GET /%ff HTTP/1.1\r\n\r\n"), 400);
        assert_eq!(status("GET /% HTTP/1.1\r\n\r\n"), 400);
        assert_eq!(status("GET / HTTP/2.0\r\n\r\n"), 505);
        assert_eq!(status("DELETE / HTTP/1.1\r\n\r\n"), 405);
        assert_eq!(status("\u{16}\u{3}\u{1} / HTTP/1.1\r\n\r\n"), 400);
        assert_eq!(get("Host: a\r\nHost: b"), 400);
        assert_eq!(get("Host : a"), 400);
        assert_eq!(get("A: b\r\n c: d"), 400);
        assert_eq!(get("nothing"), 400);
        assert_eq!(get("A: b\nc: d"), 400);
        assert_eq!(get("Transfer-Encoding: chunked"), 501);
        assert_eq!(get("Content-Length: +5"), 400);
        assert_eq!(get("Content-Length: 65537"), 413);
        assert_eq!(get("Content-Length: 99999999999999999999999999"), 413);
        assert_eq!(get(&format!("A: {}", "x".repeat(20_000))), 431);
        assert_eq!(get(&vec!["A: b"; 101].join("\r\n")), 431);
        // Ends too soon, in the headers and in the body.
        assert_eq!(status("GET / HT"), 0);
        assert_eq!(status("POST / HTTP/1.1\r\nContent-Length: 9\r\n\r\nhola"), 0);
        // Headers without an end are not kept for ever.
        assert!(matches!(Requests::new().next(&mut io::repeat(b'a')), Err(Failure::Refused(431))));
    }

    #[test]
    fn answers() {
        let mut out = Vec::new();
        let r = Response::new(200, "text/plain", "hola").with("X-A", "b\r\nInjected: yes");
        r.send(&mut out, true, false).unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: 4\r\nConnection: keep-alive\r\nX-A: bInjected: yes\r\n"));
        assert!(text.ends_with("\r\n\r\nhola"));
        let mut out = Vec::new();
        r.send(&mut out, false, true).unwrap();
        assert!(out.ends_with(b"\r\n\r\n"));
    }
}
