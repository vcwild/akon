//! Minimal HTTP/1.1 client over a [`Transport`].
//!
//! The F5 auth/config phase is a small, well-defined sequence of HTTP requests.
//! Rather than depend on a full HTTP stack (which would also pull in its own TLS
//! and connection management), this module implements just enough HTTP/1.1 to
//! drive that exchange over the abstract [`Transport`] seam. In production the
//! transport is TLS-over-TCP; in tests it is the in-memory duplex driven by the
//! fake F5 server actor.

use crate::vpn::f5::F5Error;
use crate::vpn::transport::Transport;

/// A parsed HTTP response.
#[derive(Debug, Clone)]
pub struct HttpResponse {
    /// Status code (e.g. 200).
    pub status: u16,
    /// Header (name, value) pairs, in order; names lowercased.
    pub headers: Vec<(String, String)>,
    /// Response body bytes, with any chunked coding removed.
    pub body: Vec<u8>,
    /// Bytes read from the transport that lie **beyond** this response's body.
    ///
    /// On a real (coalescing) TLS stream the server can pack the start of the
    /// next protocol phase — notably the first PPP frame after the `/myvpn`
    /// upgrade — into the same read as the HTTP response. Those bytes MUST NOT
    /// be discarded; they are surfaced here so the caller can feed them into the
    /// PPP layer. (The in-memory transport rarely coalesces, but production TLS
    /// routinely does — this is the field that makes the real path correct.)
    pub leftover: Vec<u8>,

    /// True when the server signalled the connection will close after this
    /// response (`Connection: close` or an HTTP/1.0 response). The caller must
    /// then reconnect (a fresh TLS connection) for the next request — real F5
    /// frontends routinely do this between auth-phase requests.
    pub wants_close: bool,
}

impl HttpResponse {
    /// All values of a (case-insensitive) header name, in order. Useful for
    /// `set-cookie`, which may appear multiple times.
    pub fn header_all(&self, name: &str) -> Vec<&str> {
        let name = name.to_ascii_lowercase();
        self.headers
            .iter()
            .filter(|(k, _)| *k == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    /// First value of a (case-insensitive) header name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.header_all(name).into_iter().next()
    }
}

/// An HTTP request to send.
pub struct HttpRequest<'a> {
    /// Method, e.g. "GET" or "POST".
    pub method: &'a str,
    /// Request target, e.g. "/vdesk/vpn/index.php3?...".
    pub path: &'a str,
    /// Host header value.
    pub host: &'a str,
    /// Extra headers (name, value).
    pub headers: Vec<(String, String)>,
    /// Optional body; when present a Content-Length is added automatically.
    pub body: Option<Vec<u8>>,
}

impl<'a> HttpRequest<'a> {
    /// Create a GET request.
    pub fn get(path: &'a str, host: &'a str) -> Self {
        Self {
            method: "GET",
            path,
            host,
            headers: Vec::new(),
            body: None,
        }
    }

    /// Create a POST request with a url-encoded form body.
    pub fn post_form(path: &'a str, host: &'a str, body: String) -> Self {
        Self {
            method: "POST",
            path,
            host,
            headers: vec![(
                "Content-Type".to_string(),
                "application/x-www-form-urlencoded".to_string(),
            )],
            body: Some(body.into_bytes()),
        }
    }

    /// Add a header.
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// Serialize the request to wire bytes.
    ///
    /// This deliberately mirrors openconnect's `http_common_headers` wire profile
    /// (the AnyConnect-compatible client real F5 appliances expect):
    /// - HTTP/1.1, `Host` (without `:443`), the exact AnyConnect `User-Agent`.
    /// - **No** `Connection`, `Accept`, or `Accept-Encoding` headers (openconnect
    ///   omits all of these; sending them can trip strict F5/WAF frontends).
    /// - On POSTs: an `X-Pad` header padding the body length to a multiple of 64
    ///   (openconnect emits this to avoid leaking password length), then
    ///   `Content-Type` and `Content-Length`.
    pub fn to_bytes(&self) -> Vec<u8> {
        let body = self.body.clone().unwrap_or_default();

        let mut out = String::new();
        out.push_str(&format!("{} {} HTTP/1.1\r\n", self.method, self.path));
        // Host: drop the implicit :443.
        let host_header = match self.host.rsplit_once(':') {
            Some((h, "443")) => h.to_string(),
            _ => self.host.to_string(),
        };
        out.push_str(&format!("Host: {host_header}\r\n"));
        out.push_str(&format!("User-Agent: {USER_AGENT}\r\n"));

        // Caller-supplied headers (Cookie, Content-Type for forms, ...). We do
        // NOT emit Connection/Accept/Accept-Encoding to match openconnect.
        for (k, v) in &self.headers {
            // Content-Type/Content-Length are emitted in the body block below to
            // preserve openconnect's X-Pad → Content-Type → Content-Length order.
            if k.eq_ignore_ascii_case("content-type") || k.eq_ignore_ascii_case("content-length") {
                continue;
            }
            out.push_str(&format!("{k}: {v}\r\n"));
        }

        if self.body.is_some() {
            // X-Pad: pad the body length up to a multiple of 64 (openconnect
            // http.c). The value is that many '0' characters.
            let rlen = body.len();
            let pad = 64 * (1 + rlen / 64) - rlen;
            out.push_str(&format!("X-Pad: {}\r\n", "0".repeat(pad)));
            let content_type = self
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| "application/x-www-form-urlencoded".to_string());
            out.push_str(&format!("Content-Type: {content_type}\r\n"));
            out.push_str(&format!("Content-Length: {rlen}\r\n"));
        }

        out.push_str("\r\n");
        let mut bytes = out.into_bytes();
        bytes.extend_from_slice(&body);
        bytes
    }
}

/// The exact AnyConnect-compatible User-Agent openconnect sends. Real F5
/// appliances frequently key on this; matching it maximizes compatibility.
pub const USER_AGENT: &str = "AnyConnect-compatible OpenConnect VPN Agent v9.12";

/// Send an HTTP request over the transport and read the full response.
///
/// The body ends at its `Content-Length`, at its last chunk, or when the server
/// closes the connection. Bytes after it (e.g. the start of the PPP stream after
/// `/myvpn`) are in [`HttpResponse::leftover`].
pub async fn send_request<T: Transport + ?Sized>(
    transport: &mut T,
    request: &HttpRequest<'_>,
) -> Result<HttpResponse, F5Error> {
    if debug_enabled() {
        debug_log!(
            "[f5-http] >>> {} {} (host {}){}",
            request.method,
            hide_query(request.path),
            request.host,
            if request.body.is_some() {
                " [+body]"
            } else {
                ""
            }
        );
    }
    transport
        .send(&request.to_bytes())
        .await
        .map_err(|e| F5Error::MalformedHttp(format!("send failed: {}", e)))?;
    let resp = read_response(transport).await;
    if debug_enabled() {
        match &resp {
            Ok(r) => {
                debug_log!(
                    "[f5-http] <<< {} ({} body bytes, {} leftover){}",
                    r.status,
                    r.body.len(),
                    r.leftover.len(),
                    if r.wants_close {
                        " [Connection: close]"
                    } else {
                        ""
                    }
                );
                for (k, v) in &r.headers {
                    let shown = match k.as_str() {
                        "connection" | "content-length" => v.clone(),
                        "location" => hide_query(v),
                        "set-cookie" => hide_cookie(v),
                        _ => continue,
                    };
                    debug_log!("[f5-http]     {k}: {shown}");
                }
            }
            Err(e) => debug_log!("[f5-http] <<< ERROR {e}"),
        }
    }
    resp
}

/// What the debug log shows in place of a value that could open the session.
const HIDDEN: &str = "<hidden>";

/// The URL parameters whose values the debug log shows. Every other value stays
/// hidden, since it can be a session id or a login token.
const SHOWN_PARAMS: [&str; 7] = [
    "client_version",
    "errorcode",
    "hdlc_framing",
    "ipv4",
    "ipv6",
    "outform",
    "webtop_type",
];

/// A request target or a redirect for the debug log, with its values hidden.
fn hide_query(target: &str) -> String {
    let Some(start) = target.find(['?', '#']) else {
        return target.to_string();
    };
    let (path, query) = target.split_at(start + 1);
    let shown: Vec<String> = query
        .split(['&', ';', '#'])
        .map(|param| match param.split_once('=') {
            Some((name, _)) if SHOWN_PARAMS.contains(&name) => param.to_string(),
            Some((name, _)) => format!("{name}={HIDDEN}"),
            None if param.is_empty() => String::new(),
            None => HIDDEN.to_string(),
        })
        .collect();
    format!("{path}{}", shown.join("&"))
}

/// A `Set-Cookie` header for the debug log: the name and the attributes. The
/// value shows only when the server deletes the cookie.
fn hide_cookie(header: &str) -> String {
    let (cookie, attributes) = header.split_at(header.find(';').unwrap_or(header.len()));
    match cookie.split_once('=') {
        Some((_, "" | "deleted")) => header.to_string(),
        Some((name, _)) => format!("{name}={HIDDEN}{attributes}"),
        None => format!("{HIDDEN}{attributes}"),
    }
}

/// Whether verbose F5 HTTP debug logging is enabled (`AKON_F5_DEBUG=1`).
pub fn debug_enabled() -> bool {
    std::env::var("AKON_F5_DEBUG").as_deref() == Ok("1")
}

/// A wall-clock timestamp (`HH:MM:SS.mmm`) for prefixing debug log lines, so a
/// soak-test log shows *when* each event (keepalive, drop, packet) happened.
pub fn debug_ts() -> String {
    chrono::Local::now().format("%H:%M:%S%.3f").to_string()
}

/// Print a timestamped debug line to stderr (only meaningful when
/// [`debug_enabled`] is true; callers gate on it). Mirrors `eprintln!` args but
/// prepends `[HH:MM:SS.mmm] `, unless the log stamps every line already.
macro_rules! debug_log {
    ($($arg:tt)*) => {
        if $crate::logging::line_timestamps() {
            eprintln!("{}", format_args!($($arg)*))
        } else {
            eprintln!("[{}] {}", $crate::vpn::f5::http::debug_ts(), format_args!($($arg)*))
        }
    };
}
pub(crate) use debug_log;

/// The largest response head to accept.
const MAX_HEAD: usize = 64 * 1024;

/// The largest response body to accept. Login pages and tunnel options are far
/// smaller.
const MAX_BODY: usize = 8 * 1024 * 1024;

/// Read once from `transport` onto the end of `buf`. A closed connection is an
/// error, and so is a `buf` that already holds more than `limit` bytes.
async fn read_more<T: Transport + ?Sized>(
    transport: &mut T,
    buf: &mut Vec<u8>,
    limit: usize,
) -> Result<(), F5Error> {
    if buf.len() > limit {
        return Err(too_large(limit));
    }
    let mut chunk = [0u8; 4096];
    let n = transport
        .recv(&mut chunk)
        .await
        .map_err(|e| F5Error::MalformedHttp(format!("recv failed: {e}")))?;
    if n == 0 {
        return Err(F5Error::MalformedHttp(
            "connection closed before the response was complete".to_string(),
        ));
    }
    buf.extend_from_slice(&chunk[..n]);
    Ok(())
}

fn too_large(limit: usize) -> F5Error {
    F5Error::MalformedHttp(format!("the response is larger than {limit} bytes"))
}

/// Read and parse an HTTP/1.1 response from the transport.
pub async fn read_response<T: Transport + ?Sized>(
    transport: &mut T,
) -> Result<HttpResponse, F5Error> {
    let mut acc: Vec<u8> = Vec::new();

    // Read until we have the full header block (terminated by CRLFCRLF).
    let mut searched = 0;
    let header_end = loop {
        if let Some(pos) = find_subslice(&acc[searched..], b"\r\n\r\n") {
            break searched + pos;
        }
        // The end may be split between two reads.
        searched = acc.len().saturating_sub(3);
        read_more(transport, &mut acc, MAX_HEAD).await?;
    };

    let header_block = String::from_utf8_lossy(&acc[..header_end]).to_string();
    let (version, status, headers) = parse_head(&header_block)?;

    // Determine body length. The chunked coding carries its own, which wins.
    let content_length = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.trim().parse::<usize>().ok());

    // Detect whether the server will close the connection after this response:
    // HTTP/1.0 defaults to close, and any `Connection: close` forces it.
    let connection_hdr = headers
        .iter()
        .find(|(k, _)| k == "connection")
        .map(|(_, v)| v.to_ascii_lowercase())
        .unwrap_or_default();
    let is_http10 = version.starts_with("HTTP/1.0");
    let mut wants_close =
        connection_hdr.contains("close") || (is_http10 && !connection_hdr.contains("keep-alive"));

    let is_chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.to_ascii_lowercase().contains("chunked"));

    // The upgrade response of `/myvpn` has no body: PPP follows its head.
    let is_upgrade = headers
        .iter()
        .any(|(k, _)| matches!(k.as_str(), "x-vpn-client-ip" | "x-vpn-client-ipv6"));

    let body_start = header_end + 4;
    let mut body = acc.split_off(body_start);

    // Bytes past the body belong to the next protocol phase. Never discard
    // them: on a real TLS stream they carry the first PPP frame.
    let mut leftover = Vec::new();
    // Only the status and the head of a refusal matter, so its body may be cut.
    let refusal = !(200..300).contains(&status);
    match content_length {
        Some(len) if !is_chunked => {
            if len > MAX_BODY {
                return Err(too_large(MAX_BODY));
            }
            while body.len() < len {
                match read_more(transport, &mut body, MAX_BODY).await {
                    Err(_) if refusal => {
                        wants_close = true;
                        break;
                    }
                    more => more?,
                }
            }
            leftover = body.split_off(len.min(body.len()));
        }
        _ if is_upgrade || !body_carrying_status(status) => leftover = std::mem::take(&mut body),
        _ if is_chunked => match read_chunks(transport, body).await {
            Err(_) if refusal => {
                wants_close = true;
                body = Vec::new();
            }
            chunks => (body, leftover) = chunks?,
        },
        // No Content-Length and not chunked: the body runs until the server
        // closes the connection (common for HTTP/1.0-style F5 login pages). Read
        // to EOF and treat the close as the end of the body, not an error.
        _ => {
            let mut chunk = [0u8; 4096];
            loop {
                if body.len() > MAX_BODY {
                    return Err(too_large(MAX_BODY));
                }
                match transport.recv(&mut chunk).await {
                    Ok(n) if n > 0 => body.extend_from_slice(&chunk[..n]),
                    // The close, or an unexpected TLS EOF: the body ended.
                    _ => {
                        wants_close = true;
                        break;
                    }
                }
            }
        }
    }

    Ok(HttpResponse {
        status,
        headers,
        body,
        leftover,
        wants_close,
    })
}

/// Read a body in the chunked transfer coding (RFC 9112 section 7.1). `pending`
/// holds what already arrived after the head. Returns the decoded body and the
/// bytes after it.
async fn read_chunks<T: Transport + ?Sized>(
    transport: &mut T,
    mut pending: Vec<u8>,
) -> Result<(Vec<u8>, Vec<u8>), F5Error> {
    let bad = |what: &str| F5Error::MalformedHttp(format!("bad chunked body: {what}"));
    let mut body = Vec::new();
    loop {
        // The chunk size in hex, then an optional extension after `;`.
        let line_end = read_line(transport, &mut pending, 0).await?;
        let line = String::from_utf8_lossy(&pending[..line_end]);
        let size = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size, 16).map_err(|_| bad("chunk size"))?;
        let start = line_end + 2;
        if size == 0 {
            // Trailer fields, up to an empty line.
            let mut at = start;
            loop {
                let line_end = read_line(transport, &mut pending, at).await?;
                let empty = line_end == at;
                at = line_end + 2;
                if empty {
                    return Ok((body, pending.split_off(at)));
                }
            }
        }
        if size > MAX_BODY - body.len() {
            return Err(too_large(MAX_BODY));
        }
        let end = start + size;
        while pending.len() < end + 2 {
            read_more(transport, &mut pending, end + 2).await?;
        }
        if &pending[end..end + 2] != b"\r\n" {
            return Err(bad("no line break after a chunk"));
        }
        body.extend_from_slice(&pending[start..end]);
        pending.drain(..end + 2);
    }
}

/// Read until `buf` holds a whole line from `start` on. Returns the position of
/// its line break.
async fn read_line<T: Transport + ?Sized>(
    transport: &mut T,
    buf: &mut Vec<u8>,
    start: usize,
) -> Result<usize, F5Error> {
    loop {
        if let Some(at) = find_subslice(&buf[start..], b"\r\n") {
            return Ok(start + at);
        }
        read_more(transport, buf, MAX_HEAD).await?;
    }
}

/// Whether a status code is allowed to carry a message body. 1xx/204/304 never
/// carry one.
fn body_carrying_status(status: u16) -> bool {
    !(matches!(status, 204 | 304) || (100..200).contains(&status))
}

/// Parsed HTTP response head: `(version, status, headers)`.
type ParsedHead = (String, u16, Vec<(String, String)>);

/// Parse the status line + headers of an HTTP response head.
fn parse_head(head: &str) -> Result<ParsedHead, F5Error> {
    let mut lines = head.split("\r\n");
    let status_line = lines
        .next()
        .ok_or_else(|| F5Error::MalformedHttp("empty response".to_string()))?;

    // "HTTP/1.1 200 OK"
    let mut parts = status_line.split_whitespace();
    let version = parts
        .next()
        .ok_or_else(|| F5Error::MalformedHttp("missing version".to_string()))?
        .to_string();
    let status: u16 = parts
        .next()
        .ok_or_else(|| F5Error::MalformedHttp("missing status code".to_string()))?
        .parse()
        .map_err(|_| F5Error::MalformedHttp("bad status code".to_string()))?;

    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some(idx) = line.find(':') {
            let name = line[..idx].trim().to_ascii_lowercase();
            let value = line[idx + 1..].trim().to_string();
            headers.push((name, value));
        }
    }

    Ok((version, status, headers))
}

/// Find the first index of `needle` within `haystack`.
fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vpn::testkit::transport::MemoryTransport;

    #[test]
    fn the_debug_log_hides_what_opens_the_session() {
        assert_eq!(hide_query("/my.policy"), "/my.policy");
        assert_eq!(
            hide_query("/myvpn?sess=0123abcd&hdlc_framing=no&ipv4=yes&Z=/Common/x"),
            "/myvpn?sess=<hidden>&hdlc_framing=no&ipv4=yes&Z=<hidden>"
        );
        assert_eq!(
            hide_query("/my.logout.php3?errorcode=20"),
            "/my.logout.php3?errorcode=20"
        );
        assert_eq!(hide_query("/a?0123abcd#0123abcd"), "/a?<hidden>&<hidden>");
        assert_eq!(
            hide_cookie("MRHSession=0123abcd;path=/;secure"),
            "MRHSession=<hidden>;path=/;secure"
        );
        assert_eq!(hide_cookie("0123abcd"), "<hidden>");
        assert_eq!(
            hide_cookie("MRHSHint=deleted; path=/"),
            "MRHSHint=deleted; path=/"
        );
    }

    #[test]
    fn debug_ts_is_hh_mm_ss_millis() {
        // Soak logs depend on each debug line carrying a wall-clock timestamp.
        let ts = debug_ts();
        // Shape: HH:MM:SS.mmm — 12 chars, colons at 2/5, dot at 8, all else digits.
        assert_eq!(ts.len(), 12, "unexpected timestamp: {ts}");
        let b = ts.as_bytes();
        assert_eq!((b[2], b[5], b[8]), (b':', b':', b'.'), "separators: {ts}");
        assert!(
            ts.chars()
                .enumerate()
                .all(|(i, c)| matches!(i, 2 | 5 | 8) || c.is_ascii_digit()),
            "non-digit in timestamp: {ts}"
        );
    }

    #[test]
    fn request_serializes_get() {
        let req = HttpRequest::get("/", "vpn.example.com");
        let s = String::from_utf8(req.to_bytes()).unwrap();
        assert!(s.starts_with("GET / HTTP/1.1\r\n"));
        assert!(s.contains("Host: vpn.example.com\r\n"));
        assert!(s.ends_with("\r\n\r\n"));
    }

    #[test]
    fn request_serializes_post_with_length() {
        let body = "username=a&password=b";
        let req = HttpRequest::post_form("/login", "h", body.to_string());
        let s = String::from_utf8(req.to_bytes()).unwrap();
        assert!(s.contains("Content-Type: application/x-www-form-urlencoded\r\n"));
        assert!(s.contains(&format!("Content-Length: {}\r\n", body.len())));
        assert!(s.ends_with(body));
    }

    #[tokio::test]
    async fn reads_response_with_body_and_multiple_set_cookie() {
        let (mut client, mut server) = MemoryTransport::pair();
        // Server writes a canned response.
        let resp = "HTTP/1.1 200 OK\r\nSet-Cookie: MRHSession=abc; path=/\r\nSet-Cookie: F5_ST=1z2z3z4z5; path=/\r\nContent-Length: 5\r\n\r\nhello";
        server.send(resp.as_bytes()).await.unwrap();
        let parsed = read_response(&mut client).await.unwrap();
        assert_eq!(parsed.status, 200);
        assert_eq!(parsed.body, b"hello");
        let cookies = parsed.header_all("set-cookie");
        assert_eq!(cookies.len(), 2);
        assert!(cookies[0].contains("MRHSession=abc"));
        assert!(cookies[1].contains("F5_ST="));
    }

    #[tokio::test]
    async fn a_chunked_body_is_joined_when_it_arrives_after_the_head() {
        let (mut client, mut server) = MemoryTransport::pair();
        server
            .send(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n")
            .await
            .unwrap();
        let reading = tokio::spawn(async move { read_response(&mut client).await });
        tokio::task::yield_now().await;
        server
            .send(b"6\r\n<LAN0>\r\n7;x=y\r\n</LAN0>\r\n0\r\n\r\nHTTP/1.1")
            .await
            .unwrap();

        let response = reading.await.unwrap().unwrap();

        assert_eq!(response.body, b"<LAN0></LAN0>");
        assert_eq!(response.leftover, b"HTTP/1.1");
    }

    #[tokio::test]
    async fn a_refusal_counts_although_its_body_is_cut() {
        for framing in ["Content-Length: 500", "Transfer-Encoding: chunked"] {
            let (mut client, mut server) = MemoryTransport::pair();
            let answer = format!("HTTP/1.1 503 Busy\r\n{framing}\r\n\r\nshort");
            server.send(answer.as_bytes()).await.unwrap();
            drop(server);

            let response = read_response(&mut client).await.unwrap();

            assert_eq!(response.status, 503, "{framing}");
            assert!(response.wants_close, "{framing}");
        }
    }

    #[tokio::test]
    async fn an_upgrade_without_a_length_leaves_the_ppp_bytes_over() {
        let (mut client, mut server) = MemoryTransport::pair();
        server
            .send(b"HTTP/1.1 200 OK\r\nX-VPN-client-IP: 10.0.0.7\r\n\r\n\xf5\x00")
            .await
            .unwrap();
        let read = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            read_response(&mut client),
        );
        let response = read.await.expect("no wait for a body").unwrap();
        assert_eq!(response.body, b"");
        assert_eq!(response.leftover, b"\xf5\x00");
    }

    #[tokio::test]
    async fn a_response_past_the_size_limits_is_an_error() {
        let head = "HTTP/1.1 200 OK\r\n";
        for response in [
            format!("{head}{}", "A: b\r\n".repeat(MAX_HEAD / 4)),
            format!("{head}\r\n{}", "x".repeat(MAX_BODY + 5000)),
            format!("{head}Content-Length: {}\r\n\r\n", MAX_BODY + 1),
        ] {
            let (mut client, mut server) = MemoryTransport::pair();
            server.send(response.as_bytes()).await.unwrap();
            // The server keeps the connection open and could send more.
            let read = tokio::time::timeout(
                std::time::Duration::from_secs(20),
                read_response(&mut client),
            );
            assert!(read.await.expect("the client gives up").is_err());
        }
    }

    #[tokio::test]
    async fn a_body_shorter_than_its_content_length_is_an_error() {
        let (mut client, mut server) = MemoryTransport::pair();
        server
            .send(b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\n<LAN0>")
            .await
            .unwrap();
        server.close().await.unwrap();
        assert!(read_response(&mut client).await.is_err());
    }

    #[tokio::test]
    async fn reads_response_split_across_reads() {
        let (mut client, mut server) = MemoryTransport::pair();
        server
            .send(b"HTTP/1.1 201 Created\r\nX-VPN-client-IP: 10.0.")
            .await
            .unwrap();
        server
            .send(b"0.7\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        let parsed = read_response(&mut client).await.unwrap();
        assert_eq!(parsed.status, 201);
        assert_eq!(parsed.header("x-vpn-client-ip"), Some("10.0.0.7"));
    }
}

#[cfg(test)]
mod properties {
    use super::*;
    use crate::vpn::transport::{TransportReader, TransportWriter};
    use async_trait::async_trait;
    use proptest::collection::vec;
    use proptest::prelude::*;
    use std::io;

    /// A server that sends `stream` in reads of the given sizes, used in turn,
    /// then repeats `forever`, or closes when that is empty.
    struct Server {
        stream: Vec<u8>,
        sent: usize,
        reads: Vec<usize>,
        turn: usize,
        forever: Vec<u8>,
    }

    impl Server {
        fn new(stream: impl Into<Vec<u8>>, reads: &[usize]) -> Self {
            Self {
                stream: stream.into(),
                sent: 0,
                reads: reads.to_vec(),
                turn: 0,
                forever: Vec::new(),
            }
        }

        fn respond(&mut self) -> Result<HttpResponse, F5Error> {
            // The server never waits, so one poll reads the whole response.
            match tokio_test::task::spawn(read_response(self)).poll() {
                std::task::Poll::Ready(response) => response,
                std::task::Poll::Pending => panic!("the client waits for nothing"),
            }
        }

        /// What the client was given after the body, plus what it left unread.
        fn after_body(&self, response: &HttpResponse) -> Vec<u8> {
            [&response.leftover, &self.stream[self.sent..]].concat()
        }
    }

    #[async_trait]
    impl Transport for Server {
        async fn send(&mut self, _data: &[u8]) -> io::Result<()> {
            Ok(())
        }

        async fn recv(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.sent == self.stream.len() {
                self.stream = self.forever.clone();
                self.sent = 0;
            }
            let size = self.reads[self.turn % self.reads.len()];
            self.turn += 1;
            assert!(self.turn < 10_000, "the client reads without a bound");
            let n = size.min(buf.len()).min(self.stream.len() - self.sent);
            buf[..n].copy_from_slice(&self.stream[self.sent..self.sent + n]);
            self.sent += n;
            Ok(n)
        }

        fn split(self: Box<Self>) -> (Box<dyn TransportReader>, Box<dyn TransportWriter>) {
            unreachable!("the HTTP phase never splits the connection")
        }
    }

    fn reads() -> impl Strategy<Value = Vec<usize>> {
        vec(prop_oneof![1usize..40, Just(4096)], 1..6)
    }

    fn bytes() -> impl Strategy<Value = Vec<u8>> {
        vec(prop_oneof![any::<u8>(), Just(b'\r'), Just(b'\n')], 0..200)
    }

    /// `body` in the chunked transfer coding, in chunks of the given sizes.
    fn chunked(mut body: &[u8], sizes: &[usize]) -> Vec<u8> {
        let mut out = Vec::new();
        for size in sizes.iter().cycle() {
            let (chunk, rest) = body.split_at((*size).min(body.len()));
            out.extend(format!("{:X};note=\"x\"\r\n", chunk.len()).bytes());
            if chunk.is_empty() {
                break;
            }
            out.extend(chunk);
            out.extend(b"\r\n");
            body = rest;
        }
        out.extend(b"Checksum: none\r\n\r\n");
        out
    }

    proptest! {
        #[test]
        fn no_unknown_value_reaches_the_debug_log(
            name in "[A-Za-z_]{1,12}",
            secret in "[0-9]{12,40}",
            mark in "[?#]",
            between in "[&;#]",
        ) {
            prop_assume!(!SHOWN_PARAMS.contains(&name.as_str()));
            let target = format!("https://vpn.example.com/a{mark}ipv4=yes{between}{name}={secret}");
            prop_assert!(!hide_query(&target).contains(&secret));
            let cookie = format!("{name}={secret}; path=/");
            prop_assert!(!hide_cookie(&cookie).contains(&secret));
        }

        #[test]
        fn a_response_with_a_length_reads_the_same_however_it_is_split(
            status in 200u16..204,
            cookies in vec("[!-:<-~]{1,20}", 0..4),
            body in bytes(),
            next in bytes(),
            reads in reads(),
        ) {
            let mut stream = format!("HTTP/1.1 {status} OK\r\n");
            for cookie in &cookies {
                stream.push_str(&format!("Set-Cookie: {cookie}\r\n"));
            }
            stream.push_str(&format!("Content-Length: {}\r\n\r\n", body.len()));
            let mut server = Server::new([stream.as_bytes(), &body, &next].concat(), &reads);

            let response = server.respond().unwrap();

            prop_assert_eq!(response.status, status);
            prop_assert_eq!(response.header_all("SET-COOKIE"), cookies);
            prop_assert_eq!(server.after_body(&response), next);
            prop_assert_eq!(response.body, body);
        }

        #[test]
        fn a_chunked_response_reads_the_same_however_it_is_split(
            body in bytes(),
            sizes in vec(1usize..60, 1..5),
            next in bytes(),
            reads in reads(),
        ) {
            let head = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
            let mut server = Server::new([head, &chunked(&body, &sizes)[..], &next].concat(), &reads);

            let response = server.respond().unwrap();

            prop_assert_eq!(server.after_body(&response), next);
            prop_assert_eq!(response.body, body);
        }

        #[test]
        fn no_byte_after_the_tunnel_upgrade_is_lost(
            coding in prop_oneof![
                Just(""),
                Just("Content-Length: 0\r\n"),
                Just("Transfer-Encoding: chunked\r\n"),
            ],
            ppp in bytes(),
            reads in reads(),
        ) {
            let head = format!("HTTP/1.1 200 OK\r\nX-VPN-client-IP: 192.0.2.7\r\n{coding}\r\n");
            let mut server = Server::new([head.as_bytes(), &ppp].concat(), &reads);

            let response = server.respond().unwrap();

            prop_assert_eq!(server.after_body(&response), ppp);
            prop_assert!(response.body.is_empty());
        }

        #[test]
        fn a_response_without_a_length_runs_to_the_end_of_the_connection(
            body in bytes(),
            reads in reads(),
        ) {
            let head = b"HTTP/1.0 200 OK\r\nServer: x\r\n\r\n";
            let response = Server::new([head, &body[..]].concat(), &reads).respond().unwrap();
            prop_assert_eq!(response.body, body);
            prop_assert!(response.wants_close);
        }

        #[test]
        fn a_response_cut_short_is_an_error(
            body in vec(any::<u8>(), 1..200),
            in_chunks in any::<bool>(),
            cut in any::<prop::sample::Index>(),
            reads in reads(),
        ) {
            let (header, body) = match in_chunks {
                true => ("Transfer-Encoding: chunked".to_string(), chunked(&body, &[50])),
                false => (format!("Content-Length: {}", body.len()), body),
            };
            let head = format!("HTTP/1.1 200 OK\r\n{header}\r\n\r\n");
            let mut stream = [head.as_bytes(), &body].concat();
            stream.truncate(cut.index(stream.len()));
            prop_assert!(Server::new(stream, &reads).respond().is_err());
        }

        #[test]
        fn no_bytes_panic_the_client(head in "\\PC{0,80}", rest in bytes(), reads in reads()) {
            for start in [
                "",
                "HTTP/1.1 200 OK\r\n",
                "HTTP/1.1 304 X\r\nTransfer-Encoding: chunked\r\n",
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n",
            ] {
                let head = format!("{start}{head}\r\n\r\n");
                let _ = Server::new([head.as_bytes(), &rest].concat(), &reads).respond();
            }
        }

        #[test]
        fn a_post_pads_the_body_length_to_a_multiple_of_64(body in "[ -~]{0,300}") {
            let request = HttpRequest::post_form("/login", "vpn.example.com:443", body.clone());
            let wire = String::from_utf8(request.to_bytes()).unwrap();
            let (head, sent) = wire.split_once("\r\n\r\n").unwrap();
            let header = |name: &str| {
                head.lines().find_map(|line| line.strip_prefix(name)).unwrap()
            };
            prop_assert_eq!(sent, &body);
            prop_assert_eq!(header("Content-Length: "), body.len().to_string());
            prop_assert_eq!(header("Host: "), "vpn.example.com");
            let pad = header("X-Pad: ").len();
            prop_assert!(pad >= 1 && (pad + body.len()) % 64 == 0, "pad {pad}");
        }
    }

    #[test]
    fn a_server_that_never_stops_sending_gets_an_error() {
        let ok = "HTTP/1.1 200 OK\r\n";
        let chunks = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n";
        for (start, forever) in [
            (String::new(), "x"),
            (ok.to_string(), "A: b\r\n"),
            (format!("{ok}\r\n"), "x"),
            (format!("{ok}Content-Length: 99999999999\r\n\r\n"), "x"),
            (chunks.to_string(), "1"),
            (chunks.to_string(), "1000\r\n"),
            (format!("{chunks}FFFFFFFFFFFFFFFF\r\n"), "x"),
            (format!("{chunks}0\r\n"), "A: b\r\n"),
        ] {
            let mut server = Server::new(start.clone(), &[4096]);
            server.forever = forever.repeat(4096).into_bytes();
            assert!(server.respond().is_err(), "{start:?} then {forever:?}...");
        }

        // Chunks that are all well formed, in more than the limit.
        let mut server = Server::new(chunks, &[4096]);
        server.forever = [b"1000\r\n", &[b'x'; 0x1000][..], b"\r\n"].concat();
        assert!(server.respond().is_err());
    }
}
