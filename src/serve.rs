//! The HTTP face: parse a request, resolve it through the kernel, project the
//! result — status from the typed error, media type from the representation,
//! `Cache-Control` from its expiry.
//!
//! Hand-rolled HTTP/1.1 over Tokio (the `ikigai-cms-web` / workspace
//! `ikigai-web` precedent): one request per connection, `Connection: close`,
//! bounded header and body reads. Small enough to audit; a loopback-only
//! browse face needs nothing more.

use std::sync::Arc;
use std::time::Duration;

use ikigai_core::{
    ArgRef, Capability, Error, Expiry, Iri, Kernel, ReprType, Representation, Request, Verb,
};
use ikigai_fn::html::{attr, html_text, url_reserved};
use ikigai_web::{OriginCheck, SecurityHeaders, HTML_DOOR_CSP};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

use crate::accept;
use crate::ceiling::Ceiling;

/// Largest accepted request head (request line + headers).
const MAX_HEAD: usize = 64 * 1024;
/// Largest accepted body (annotations are small).
const MAX_BODY: usize = 1024 * 1024;
/// How long a connection may take to deliver its request.
const READ_BUDGET: Duration = Duration::from_secs(30);
/// How long a refused connection is drained before it closes (see [`linger`]).
const LINGER: Duration = Duration::from_secs(2);

/// What the bind address implies about who is on the other end — and therefore
/// which surface this face offers.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Posture {
    /// Loopback bind: the local owner (the same trust gonk's IPC socket's
    /// peer-credential check extends). The full v1 surface, including the one
    /// write route (annotation minting).
    LocalOwner,
    /// Non-loopback bind: anyone on the network. The write surface is GONE,
    /// not gated — every request that is not GET/HEAD is refused before
    /// dispatch, except `POST /sparql`, whose body is a QUERY (that face is
    /// read-only by its own construction; see [`crate::sparql`]).
    /// And reads are bounded by the capability ceiling, which this posture
    /// REQUIRES: [`serve`] refuses an unset one ([`crate::ceiling`]).
    ReadOnly,
}

impl Posture {
    /// The posture the listener's ACTUAL bound address earns. Derived from the
    /// socket, not the config string — the config is intent, the socket is
    /// truth.
    pub fn of(listener: &TcpListener) -> std::io::Result<Posture> {
        Ok(if listener.local_addr()?.ip().is_loopback() {
            Posture::LocalOwner
        } else {
            Posture::ReadOnly
        })
    }
}

/// Bind the listener. Separate from [`serve`] so a caller (and the tests) can
/// learn the bound address BEFORE requests race the accept loop. The default
/// address is loopback; a non-loopback address puts [`serve`] in
/// [`Posture::ReadOnly`] — see the crate doc's trust posture.
pub async fn bind(addr: std::net::SocketAddr) -> std::io::Result<TcpListener> {
    TcpListener::bind(addr).await
}

/// What every route holds: the kernel, and the ONE capability every request it
/// issues goes out under — the ceiling, narrowed from root once at startup.
///
/// ★ This is the only place in the crate that hands a capability to the kernel.
/// The fields are private and [`Face::issue`] is the only way a route reaches
/// the kernel's resolution, so no route can thread a capability of its own, and
/// no header, query parameter or `as=` can select one: a route written
/// carelessly still cannot reach past the ceiling. (The library this replaces
/// the shape of is `ikigai-web`'s `fixed_cap` behind its `CapFn` seam in
/// ikigai-cli; this server has its own HTTP loop, so the seam is this struct.)
pub(crate) struct Face {
    kernel: Arc<Kernel>,
    capability: Capability,
    ceiling: Ceiling,
    posture: Posture,
    /// This door's own origins, from the address it is bound to ([`door_origins`]): the only
    /// pages whose writes it admits ([`origin_refusal`]).
    origins: OriginCheck,
    /// This door's own host names, from the same address ([`door_hosts`]): the only names a
    /// request on loopback may be addressed to ([`host_refusal`]).
    hosts: Vec<String>,
}

impl Face {
    /// Resolve `request` under the ceiling — the one door to the kernel.
    pub(crate) async fn issue(&self, request: Request) -> ikigai_core::Result<Representation> {
        self.kernel.issue(request, &self.capability).await
    }

    /// The catalog rows the index lists: endpoint PATTERNS, not data. Reading
    /// any of them still goes through [`Face::issue`].
    fn entries(&self) -> Vec<ikigai_core::SpaceEntry> {
        self.kernel.entries().unwrap_or_default()
    }
}

/// Accept forever, one task per connection, every request issued under
/// `ceiling` (see [`crate::ceiling`]).
///
/// The posture is derived HERE, from the listener itself — not passed in — so
/// a non-loopback listener with a live write surface cannot be constructed:
/// there is no parameter to get wrong. If the socket cannot even report its
/// address, the server refuses to start rather than guess. And the same
/// derivation decides whether `ceiling` may serve: an unset ceiling (root) on a
/// non-loopback listener is refused here, not merely in the binary, so no
/// caller of this library can put root on the network either.
///
/// An accept error never spins and rarely ends the loop (ledger #753, the private `accept`
/// module): one connection's failure is skipped, running out of descriptors is backed off and
/// retried, and only a dead listener stops it. Since this signature cannot return, a dead
/// listener PANICS here, naming the error; [`serve_until_error`] is the same loop handing the
/// error back.
pub async fn serve(kernel: Arc<Kernel>, listener: TcpListener, ceiling: Ceiling) -> ! {
    let error = serve_until_error(kernel, listener, ceiling).await;
    panic!("ikigai-web: the listener is dead, so the server stops: {error}");
}

/// [`serve`], returning the error that ended it instead of panicking: it returns only when the
/// listener itself is unusable (`EBADF`, `ENOTSOCK`, `EINVAL`, `EFAULT`). The startup
/// refusals — an unreadable bound address, an unset ceiling off loopback — still panic, as in
/// [`serve`]: they are a caller's misuse, not a runtime condition.
pub async fn serve_until_error(
    kernel: Arc<Kernel>,
    listener: TcpListener,
    ceiling: Ceiling,
) -> std::io::Error {
    let posture = Posture::of(&listener)
        .expect("refusing to serve: cannot read the bound address to derive the trust posture");
    if let Err(refusal) = ceiling.admits(posture) {
        panic!("{refusal}");
    }
    let bound = listener
        .local_addr()
        .expect("refusing to serve: cannot read the bound address to name this door's origins");
    let origins = OriginCheck::new(door_origins(bound))
        .expect("the origins of a bound socket address always parse");
    let face = Arc::new(Face {
        kernel,
        capability: ceiling.capability(),
        ceiling,
        posture,
        origins,
        hosts: door_hosts(bound),
    });
    let mut backoff = accept::Backoff::default();
    loop {
        let stream = match listener.accept().await {
            Ok((stream, _peer)) => {
                backoff.succeeded();
                stream
            }
            Err(e) => match accept::classify(&e) {
                accept::Fault::Skip => continue,
                accept::Fault::BackOff => {
                    tokio::time::sleep(backoff.failed(&e)).await;
                    continue;
                }
                accept::Fault::Fatal => return e,
            },
        };
        let face = Arc::clone(&face);
        tokio::spawn(async move {
            let _ = handle(face, stream).await;
        });
    }
}

/// The origins a browser names when a page of THIS door makes a request: what [`OriginCheck`]
/// admits writes from. Derived from the socket actually bound, like the posture, and never read
/// off the request's `Host`, which under DNS rebinding is the attacker's name.
///
/// - A loopback bind is reached by its address literal and by `localhost` (a browser resolves
///   that name to loopback itself, so no other host can answer to it).
/// - An unspecified bind (`0.0.0.0`, `::`) also accepts loopback connections, so it names the
///   loopback origins; the LAN addresses it answers on are not knowable from the socket, so a
///   browser page served from one of them cannot POST here. That costs nothing today: the
///   posture is read-only there, the one write a non-loopback bind admits is a `/sparql`
///   query, and the editor page sends its query by GET.
/// - Any other address names itself.
///
/// This server speaks plain HTTP only, so every origin is `http://`.
///
/// ```
/// use ikigai_web_server::serve::door_origins;
/// assert_eq!(
///     door_origins("127.0.0.1:8642".parse().unwrap()),
///     ["http://127.0.0.1:8642", "http://localhost:8642"]
/// );
/// assert_eq!(
///     door_origins("[::1]:8642".parse().unwrap()),
///     ["http://[::1]:8642", "http://localhost:8642"]
/// );
/// assert_eq!(
///     door_origins("0.0.0.0:8642".parse().unwrap()),
///     ["http://127.0.0.1:8642", "http://localhost:8642"]
/// );
/// assert_eq!(
///     door_origins("192.168.1.5:8642".parse().unwrap()),
///     ["http://192.168.1.5:8642"]
/// );
/// ```
pub fn door_origins(bound: std::net::SocketAddr) -> Vec<String> {
    let port = bound.port();
    let ip = bound.ip();
    let literal = |ip: std::net::IpAddr| match ip {
        std::net::IpAddr::V4(v4) => format!("http://{v4}:{port}"),
        std::net::IpAddr::V6(v6) => format!("http://[{v6}]:{port}"),
    };
    let localhost = format!("http://localhost:{port}");
    if ip.is_loopback() {
        vec![literal(ip), localhost]
    } else if ip.is_unspecified() {
        let loopback = match ip {
            std::net::IpAddr::V4(_) => std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST),
            std::net::IpAddr::V6(_) => std::net::IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        };
        vec![literal(loopback), localhost]
    } else {
        vec![literal(ip)]
    }
}

/// The host names a request to THIS door may carry in `Host` on a loopback bind: the hosts of
/// [`door_origins`], with no port.
///
/// The port is not compared. What the check stops is DNS rebinding, where a page on another
/// site rebinds its own name to loopback and reads this door as same-origin; the name in
/// `Host` is the attacker's whatever the port, while an `ssh -L` forward or a proxy keeps the
/// name and changes the port.
///
/// ```
/// use ikigai_web_server::serve::door_hosts;
/// assert_eq!(door_hosts("127.0.0.1:8642".parse().unwrap()), ["127.0.0.1", "localhost"]);
/// assert_eq!(door_hosts("[::1]:8642".parse().unwrap()), ["[::1]", "localhost"]);
/// ```
pub fn door_hosts(bound: std::net::SocketAddr) -> Vec<String> {
    door_origins(bound)
        .iter()
        .map(|origin| {
            let authority = origin.strip_prefix("http://").unwrap_or(origin);
            match authority.rsplit_once(':') {
                Some((host, _port)) => host.to_string(),
                None => authority.to_string(),
            }
        })
        .collect()
}

/// The host part of a `Host` value, lowercased: the port and its colon dropped, an IPv6
/// literal kept in its brackets.
fn host_of(value: &str) -> String {
    let value = value.trim().to_ascii_lowercase();
    if value.starts_with('[') {
        return match value.find(']') {
            Some(end) => value[..=end].to_string(),
            None => value,
        };
    }
    match value.split_once(':') {
        Some((host, _port)) => host.to_string(),
        None => value,
    }
}

/// The refusal for a request addressed to a name that is not this door's, or `None` to admit
/// it (audit #3460).
///
/// On a loopback bind every request is issued as root ([`crate::ceiling`]), on the premise
/// that only the machine's owner can reach the socket. DNS rebinding breaks that premise for
/// reads: a page on another site resolves its own name to 127.0.0.1, the browser calls the
/// answers same-origin, and the page reads the ledger. The [`origin_refusal`] gate does not
/// see this, since a same-origin `GET` carries no `Origin`, but the browser always sends the
/// name it used, so `Host` must be one of [`door_hosts`]. With no `Host` at all the request is
/// admitted: a browser always sends one, and an HTTP/1.0 tool may not.
///
/// Off loopback the gate is not applied. Anyone on the network can read this door directly
/// under its ceiling, so rebinding gives a page nothing it could not read anyway, and the LAN
/// names an unspecified bind (`0.0.0.0`) answers to cannot be known from the socket.
fn host_refusal(face: &Face, req: &HttpRequest) -> Option<Resp> {
    if face.posture != Posture::LocalOwner {
        return None;
    }
    let host = host_of(req.header("host")?);
    if face.hosts.contains(&host) {
        return None;
    }
    Some(error_resp(
        421,
        &format!(
            "this door answers only to its own names ({}): the request named another host",
            face.hosts.join(", ")
        ),
    ))
}

/// The refusal for a request another origin started, or `None` to admit it: the cli
/// ikigai-web library's [`OriginCheck`], the ecosystem's one implementation of the rule
/// (ledger #1813). Every method but `GET`, `HEAD` and `OPTIONS` is checked; a present `Origin`
/// must be one of [`door_origins`]; with no `Origin`, `Sec-Fetch-Site` must say `same-origin`
/// or `none`; with neither, the write is admitted only when it carries no cookie and no
/// `Authorization` a browser would replay on its own (anything but `Bearer`), so `curl` keeps
/// working.
///
/// ★ An ADAPTER, not the library's edge: this server parses HTTP itself (one request per
/// connection, its own routes, its own read-only gate), and adopting the library's
/// `serve_with_listener` would replace all of it. So the check is called on a copy of the two
/// things it reads, the method and the headers; the path, query and body are left empty
/// because the rule does not look at them, and copying a 1 MiB body to decide on two headers
/// would be waste. If the rule ever reads more, this is the line that must change with it.
fn origin_refusal(origins: &OriginCheck, req: &HttpRequest) -> Option<ikigai_web::Refusal> {
    origins.check(&ikigai_web::HttpRequest {
        raw_target: String::new(),
        method: req.method.clone(),
        path: String::new(),
        query: Vec::new(),
        headers: req.headers.clone(),
        body: Vec::new(),
        peer: None,
    })
}

/// One connection: read a request (bounded, within a time budget), respond,
/// close.
async fn handle(face: Arc<Face>, mut stream: TcpStream) -> std::io::Result<()> {
    // Keep the method available even if the read times out partway through the body.
    let mut head = false;
    let parsed = tokio::time::timeout(READ_BUDGET, read_request(&mut stream, &mut head))
        .await
        .unwrap_or_else(|_| Err(error_resp(408, "request read timed out")));
    let mut req = match parsed {
        Ok(req) => req,
        Err(mut refusal) => {
            refusal.suppress_body = head;
            write_response(&mut stream, refusal).await?;
            return linger(&mut stream).await;
        }
    };
    // Run HEAD through the same dispatch and negotiation as GET, then omit content.
    if head {
        req.method = "GET".to_string();
    }
    let mut resp = respond(&face, req).await;
    resp.suppress_body |= head;
    write_response(&mut stream, resp).await
}

/// A parsed request — just what the browse face needs.
pub(crate) struct HttpRequest {
    pub(crate) method: String,
    /// Percent-DECODED path, no query.
    pub(crate) path: String,
    /// Percent-decoded query pairs, in order.
    pub(crate) query: Vec<(String, String)>,
    /// Lowercased header names.
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl HttpRequest {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
    }
}

/// The response under assembly.
pub(crate) struct Resp {
    pub(crate) status: u16,
    /// (name, value) — `Content-Length`, `Connection` and the standard hygiene
    /// headers are added at write time.
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
    /// HEAD and 304-family responses send headers only.
    pub(crate) suppress_body: bool,
}

pub(crate) fn error_resp(status: u16, detail: &str) -> Resp {
    Resp {
        status,
        headers: vec![
            (
                "Content-Type".to_string(),
                "text/plain; charset=utf-8".to_string(),
            ),
            ("Cache-Control".to_string(), "no-store".to_string()),
        ],
        body: format!("{detail}\n").into_bytes(),
        suppress_body: false,
    }
}

/// Read and parse one HTTP/1.1 request from the stream. `Err` is the refusal the request
/// deserves; the connection is closed after it, as after every answer.
async fn read_request(stream: &mut TcpStream, is_head: &mut bool) -> Result<HttpRequest, Resp> {
    let (mut req, mut body) = read_head(stream, is_head).await?;
    let content_length = body_length(&req.headers)?;
    if content_length > MAX_BODY {
        return Err(malformed(413));
    }
    while body.len() < content_length {
        let mut chunk = [0u8; 8192];
        let n = stream.read(&mut chunk).await.map_err(|_| malformed(400))?;
        if n == 0 {
            return Err(malformed(400));
        }
        body.extend_from_slice(&chunk[..n]);
    }
    body.truncate(content_length);
    req.body = body;
    Ok(req)
}

fn malformed(status: u16) -> Resp {
    error_resp(status, "malformed request")
}

/// Read the request line and headers, keeping any bytes read past the head.
async fn read_head(
    stream: &mut TcpStream,
    is_head: &mut bool,
) -> Result<(HttpRequest, Vec<u8>), Resp> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let head_end = loop {
        if let Some(pos) = find_head_end(&buf) {
            break pos;
        }
        if buf.len() > MAX_HEAD {
            return Err(malformed(431));
        }
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await.map_err(|_| malformed(400))?;
        if n == 0 {
            return Err(malformed(400));
        }
        buf.extend_from_slice(&chunk[..n]);
        *is_head = buf.starts_with(b"HEAD ");
    };
    let head = std::str::from_utf8(&buf[..head_end]).map_err(|_| malformed(400))?;
    let mut lines = head.split("\r\n");
    let request_line = lines.next().ok_or_else(|| malformed(400))?;
    let bad_header = || {
        error_resp(400, "malformed header line: send each header as Name: value on its own line with no whitespace before the colon")
    };
    if request_line.contains(['\r', '\n', '\0']) {
        return Err(bad_header());
    }
    let mut parts = request_line.split(' ');
    let method = parts.next().ok_or_else(|| malformed(400))?.to_string();
    let target = parts.next().ok_or_else(|| malformed(400))?;
    // The origin form only: a path. Every route below reads the IRI as the path after its
    // leading `/`, so a target without one (empty, `*`, an absolute URL, a bare `urn:…`) is
    // refused here rather than mapped to a name no path spelled.
    if !target.starts_with('/') {
        return Err(malformed(400));
    }
    let (raw_path, raw_query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (target, None),
    };
    let path = percent_decode(raw_path, false).ok_or_else(|| malformed(400))?;
    let query = raw_query.map(parse_query).unwrap_or_default();
    let mut headers = Vec::new();
    for line in lines {
        // Never skip a line or trim a field name: either can hide body framing.
        let (name, value) = line.split_once(':').ok_or_else(bad_header)?;
        if name.is_empty()
            || name.contains(char::is_whitespace)
            || line.contains(['\r', '\n', '\0'])
        {
            return Err(bad_header());
        }
        headers.push((name.to_ascii_lowercase(), value.trim().to_string()));
    }
    let rest = buf[head_end + 4..].to_vec();
    Ok((
        HttpRequest {
            method,
            path,
            query,
            headers,
            body: Vec::new(),
        },
        rest,
    ))
}

/// The length of the request's body, or the refusal for a body this server cannot read
/// (ledger #5228).
///
/// Only a `Content-Length` body is read. There is no chunked decoder here: that belongs in the
/// shared library's intake, and until this server moves to it (README, "Request handling") a
/// body framed by `Transfer-Encoding` is refused rather than dropped. The refusals follow RFC
/// 9112 and each says what to send instead:
///
/// - `Transfer-Encoding` beside `Content-Length`: `400` (section 6.1). The two framings
///   disagree on where the body ends, and an intermediary may have taken the other reading.
/// - `Transfer-Encoding: chunked` alone: `411 Length Required` (section 6.3).
/// - Chunked after another coding: `501 Not Implemented`, a coding not understood (section 6.1).
/// - A final coding that is not chunked, or an empty one: `400`, the length cannot be
///   determined (section 6.3).
/// - A `Content-Length` that is not a decimal byte count, or values that differ across a
///   list or repeated headers: `400` (section 6.3), never zero. Repeats of one value are that
///   value (RFC 9110 section 8.6).
///
/// With neither header the body is empty, as section 6.3 says it is.
fn body_length(headers: &[(String, String)]) -> Result<usize, Resp> {
    let values = |name: &str| -> Vec<&str> {
        headers
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .collect()
    };
    let transfer = values("transfer-encoding");
    let lengths = values("content-length");
    if !transfer.is_empty() {
        if !lengths.is_empty() {
            return Err(error_resp(
                400,
                "this request has both Transfer-Encoding and Content-Length: send the body \
                 with Content-Length only, not both",
            ));
        }
        let codings: Vec<String> = transfer
            .iter()
            .flat_map(|v| v.split(','))
            .map(|c| {
                c.split(';')
                    .next()
                    .unwrap_or("")
                    .trim()
                    .to_ascii_lowercase()
            })
            .filter(|c| !c.is_empty())
            .collect();
        return Err(match codings.as_slice() {
            [only] if only == "chunked" => error_resp(
                411,
                "this server does not read a chunked body: send the body with Content-Length \
                 and no Transfer-Encoding",
            ),
            [.., last] if last == "chunked" => error_resp(
                501,
                "this server does not read a Transfer-Encoding: send the body unencoded, with \
                 Content-Length and no Transfer-Encoding",
            ),
            _ => error_resp(
                400,
                "the body's length cannot be determined from this Transfer-Encoding: send the \
                 body with Content-Length and no Transfer-Encoding",
            ),
        });
    }
    let mut length = None;
    for item in lengths.iter().flat_map(|v| v.split(',')) {
        let item = item.trim();
        let parsed = if !item.is_empty() && item.bytes().all(|b| b.is_ascii_digit()) {
            item.parse::<usize>().ok()
        } else {
            None
        };
        let Some(parsed) = parsed else {
            return Err(error_resp(
                400,
                "unreadable Content-Length: send one Content-Length, the body's size in bytes \
                 as a decimal number",
            ));
        };
        if length.is_some_and(|seen| seen != parsed) {
            return Err(error_resp(
                400,
                "the Content-Length values differ: send one Content-Length, the body's size in \
                 bytes",
            ));
        }
        length = Some(parsed);
    }
    if length.is_none() && !lengths.is_empty() {
        return Err(error_resp(
            400,
            "unreadable Content-Length: send one Content-Length, the body's size in bytes as a \
             decimal number",
        ));
    }
    Ok(length.unwrap_or(0))
}

/// After a refusal sent before the body was read: stop writing, then read and discard what the
/// client still sends (bounded in bytes and time) before closing. Closing a socket with unread
/// bytes makes the kernel reset the connection, and a reset can destroy the refusal before the
/// client reads it.
async fn linger(stream: &mut TcpStream) -> std::io::Result<()> {
    stream.shutdown().await?;
    let drain = async {
        let mut left = MAX_BODY;
        let mut chunk = [0u8; 8192];
        while left > 0 {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => left = left.saturating_sub(n),
            }
        }
    };
    let _ = tokio::time::timeout(LINGER, drain).await;
    Ok(())
}

fn find_head_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

/// Decode `%XX` escapes; with `plus_is_space`, `+` decodes to a space (the
/// form/query convention). `None` on a bad escape or non-UTF-8 result.
pub fn percent_decode(s: &str, plus_is_space: bool) -> Option<String> {
    let mut out: Vec<u8> = Vec::with_capacity(s.len());
    let mut bytes = s.bytes();
    while let Some(b) = bytes.next() {
        match b {
            b'%' => {
                let hi = bytes.next()?;
                let lo = bytes.next()?;
                let hex = |c: u8| (c as char).to_digit(16);
                out.push((hex(hi)? * 16 + hex(lo)?) as u8);
            }
            b'+' if plus_is_space => out.push(b' '),
            other => out.push(other),
        }
    }
    String::from_utf8(out).ok()
}

/// Split a query (or form body) into decoded pairs; pairs that fail to decode
/// are dropped rather than misread.
pub(crate) fn parse_query(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|piece| !piece.is_empty())
        .filter_map(|piece| {
            let (k, v) = piece.split_once('=').unwrap_or((piece, ""));
            Some((percent_decode(k, true)?, percent_decode(v, true)?))
        })
        .filter(|(k, _)| !k.is_empty())
        .collect()
}

/// The `as=` media type the `Accept` header asks for, if any. First recognized
/// type in header order wins; `*/*` (and anything unrecognized) means "the
/// endpoint's default face". A browser's default `Accept` leads with
/// `text/html`, which is exactly the face it should get.
pub fn accept_face(accept: &str) -> Option<&'static str> {
    for item in accept.split(',') {
        let media = item.split(';').next().unwrap_or("").trim();
        match media {
            "text/html" | "application/xhtml+xml" => return Some("text/html"),
            "text/turtle" => return Some("text/turtle"),
            "application/ld+json" => return Some("application/ld+json"),
            "application/json" => return Some("application/json"),
            "text/plain" => return Some("text/plain"),
            _ => continue,
        }
    }
    None
}

/// Project a representation's expiry onto `Cache-Control` — noting that the
/// two caching models do NOT line up one-to-one.
///
/// - `Always` → `no-store`. Uncacheable is uncacheable in either model.
/// - `At(t)` → `max-age`. A deadline is a deadline.
/// - `Never` → `public, no-cache`. **Not `immutable`.** Kernel `Never` means
///   "a pure function of its inputs — safe to cache and reuse"; it says
///   nothing about the URL. HTTP `immutable` means "the bytes AT THIS URL will
///   never change, so do not revalidate, ever" — true only of content-addressed
///   or fingerprinted URLs. `urn:repo:style` is a STABLE url whose content
///   genuinely changes (with `a11y.toml`, with the theme, with the crate
///   version), and it is exactly the case `immutable` must not be applied to:
///   every correct server-side change was invisible in a browser short of a
///   hard reload, which is the bug this projection caused.
///
/// `no-cache` is not `no-store`: a cache may still keep the bytes, it just has
/// to revalidate before reuse — and with the [`etag_of`] validator below that
/// revalidation is a bodyless `304`, so the bandwidth `immutable` was buying
/// is mostly still bought, honestly this time.
pub fn cache_control(expiry: Expiry) -> String {
    match expiry {
        Expiry::Always => "no-store".to_string(),
        Expiry::At(deadline) => {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let secs = deadline.as_millis().saturating_sub(now) / 1000;
            format!("max-age={secs}")
        }
        Expiry::Never => "public, no-cache".to_string(),
    }
}

/// The strong `ETag` for a representation: its content address, quoted.
///
/// `Representation::content_id` is BLAKE3 over the representation's TYPE and
/// its BYTES, so two faces of one resource (`text/html` vs `text/turtle`) carry
/// DIFFERENT tags — which is what makes `Vary: Accept` sufficient rather than
/// merely hopeful.
///
/// Deliberately not derived from golden threads. A representation's thread set
/// is `#[serde(skip)]` and kernel-local, so it does not cross a mount, and this
/// process serves nearly everything from a REMOTE peer over IPC: a
/// thread-derived validator would be correct in a test kernel and silently
/// degrade to "no dependencies" on the machine that matters. Bytes are bytes on
/// both sides of a wire.
pub fn etag_of(repr: &Representation) -> String {
    format!("\"{}\"", repr.content_id())
}

/// Does an `If-None-Match` header list the tag we would serve?
///
/// The comparison is WEAK (RFC 9110 §13.1.2 — `If-None-Match` always compares
/// weakly), so `W/"x"` matches `"x"`; `*` matches any existing representation.
pub fn if_none_match_hits(header: &str, etag: &str) -> bool {
    let bare = |tag: &str| tag.trim().trim_start_matches("W/").to_string();
    let ours = bare(etag);
    header
        .split(',')
        .any(|candidate| candidate.trim() == "*" || bare(candidate) == ours)
}

/// Project a resolved representation onto a response: negotiated
/// `Content-Type`, the `Cache-Control` its expiry earns, a strong `ETag`, and
/// `Vary: Accept` — collapsing to a bodyless `304` when the client already
/// holds exactly this content.
///
/// A typed redirect is sent with its status and URI-encoded `Location`, plus a
/// plain-text explanation. Validators describe that explanation; a matching
/// conditional request still gets a bodyless 304 without `Location`.
///
/// `Vary: Accept` because this face IS content-negotiated: one URL serves
/// different bytes per `Accept`, and without the header a shared cache may hand
/// a browser the Turtle face it stored for curl. `as=` selects a face too, but
/// it lives in the URL, which every cache already keys on — `Vary` names header
/// fields, and there is nothing for `as=` to name. (An explicit `as=` also
/// makes the response independent of `Accept`; the header is then merely
/// conservative, costing a little cache reuse and no correctness.)
///
/// The validator rides on `no-store` responses too. It buys nothing there (a
/// client was told not to store the body), but the alternative is a second
/// rule about when a tag appears, and uniformity is worth more than the header.
pub(crate) fn source_resp(req: &HttpRequest, repr: Representation) -> Resp {
    // Only core decides whether the reserved representation is a redirect. In
    // particular, ordinary JSON and malformed reserved bodies remain data.
    let redirect = repr.as_redirect();
    let repr = if let Some(redirect) = &redirect {
        Representation::new(
            ReprType::new("text/plain"),
            format!(
                "{} {}: {}\n",
                redirect.status.code(),
                reason(redirect.status.code()),
                redirect.location
            ),
        )
        .with_expiry(repr.expiry)
    } else {
        repr
    };
    let etag = etag_of(&repr);
    let cache = cache_control(repr.expiry);
    let fresh = req
        .header("if-none-match")
        .is_some_and(|header| if_none_match_hits(header, &etag));
    if fresh {
        // RFC 9110 §15.4.5: a 304 carries the fields that govern CACHING —
        // `Cache-Control`, the validator, `Vary` — and no body. No
        // `Content-Type`: there is no content here to type.
        return Resp {
            status: 304,
            headers: vec![
                ("Cache-Control".to_string(), cache),
                ("ETag".to_string(), etag),
                ("Vary".to_string(), "Accept".to_string()),
            ],
            body: Vec::new(),
            suppress_body: true,
        };
    }
    let mut resp = Resp {
        status: 200,
        headers: vec![
            ("Content-Type".to_string(), content_type(&repr.repr_type)),
            ("Cache-Control".to_string(), cache),
            ("ETag".to_string(), etag),
            ("Vary".to_string(), "Accept".to_string()),
        ],
        body: repr.bytes,
        suppress_body: false,
    };
    if let Some(redirect) = redirect {
        resp.status = redirect.status.code();
        resp.headers.push((
            "Location".to_string(),
            url_reserved(redirect.location.as_str()),
        ));
    }
    resp
}

/// Map a kernel error onto the status its meaning deserves.
pub fn status_of(error: &Error) -> u16 {
    ikigai_web::error_status(error)
}

/// The roots of the one write route v1 exposes: annotation minting (the bare
/// IRI) and slug-addressed annotation writes (`{root}:{id}`).
///
/// ★ ONE spelling since ledger #861: the `urn:iki:` transition window is
/// CLOSED. `ikigai-browse` 0.3.0 moved its bindings to `urn:iki:annotation:*`,
/// and this list carried the legacy `urn:annotation` beside it for as long as a
/// reachable caller might still emit the old spelling. The window's stated end
/// condition was "every host on the machine has dropped its `urn:annotation:`
/// alias rule", and it was met when the dev server retired (2026-10-07): gonk
/// binds only `urn:iki:annotation` and aliases nothing, so a legacy POST passed
/// this gate and then 404'd at an empty space. It is now refused HERE, with the
/// same 405 any other non-annotation POST gets, before the kernel is asked.
///
/// ★★ Why this is a list and why that list is a CALLER-NAME list: **a route
/// gate sits OUTSIDE the kernel**. [`post_allowed`] inspects the raw request
/// path before any resolution, so it sees **the name the caller wrote**, never
/// the canonical one. That is the *opposite* direction from a mount line:
/// `Kernel::with_aliases` wraps the root space, so **mounts sit INSIDE the
/// alias** and see canonical names, while route gates see caller names. A
/// future rename of the family needs BOTH spellings here for its own window,
/// for the same reason this one did.
const ANNOTATION_ROOTS: [&str; 1] = ["urn:iki:annotation"];

/// The one write route v1 exposes: annotation minting and slug-addressed
/// annotation writes, under the root in [`ANNOTATION_ROOTS`].
///
/// The family test is COLON-ANCHORED for every root: `urn:iki:annotationx` is a
/// different resource and no write route here. A `starts_with(root)` that forgot the colon would silently widen the
/// only write surface this server has.
fn post_allowed(uri: &str) -> bool {
    ANNOTATION_ROOTS
        .iter()
        .any(|root| match uri.strip_prefix(root) {
            // The bare mint IRI.
            Some("") => true,
            // The slug family — and only across a colon.
            Some(rest) => rest.starts_with(':'),
            None => false,
        })
}

/// Methods exposed by this address, before the kernel resolves it.
/// HEAD follows GET dispatch; the read-only posture removes writes except queries.
#[derive(Clone, Copy)]
struct Methods {
    read: bool,
    post: bool,
}

impl Methods {
    fn for_path(path: &str, posture: Posture) -> Self {
        let (read, mut post) = if path == "/sparql" {
            (true, true)
        } else if let Some(command) = path.strip_prefix("/k/") {
            let mut words = command.split_whitespace();
            match (words.next(), words.next()) {
                (Some("source"), Some(_)) => (true, false),
                (Some("sink"), Some(uri)) => (false, post_allowed(uri)),
                _ => (false, false),
            }
        } else if path.starts_with("/urn:") {
            (true, post_allowed(&path[1..]))
        } else {
            (true, false)
        };
        if posture == Posture::ReadOnly && path != "/sparql" {
            post = false;
        }
        Self { read, post }
    }

    fn accepts(self, method: &str) -> bool {
        (self.read && (method == "GET" || method == "HEAD")) || (self.post && method == "POST")
    }

    fn allow(self) -> &'static str {
        match (self.read, self.post) {
            (true, true) => "GET, HEAD, POST",
            (true, false) => "GET, HEAD",
            (false, true) => "POST",
            (false, false) => "",
        }
    }
}

/// Dispatch one parsed request against the kernel.
async fn respond(face: &Face, req: HttpRequest) -> Resp {
    let methods = Methods::for_path(&req.path, face.posture);
    let mut response = dispatch(face, req, methods).await;
    if response.status == 405 {
        response
            .headers
            .retain(|(name, _)| !name.eq_ignore_ascii_case("allow"));
        response
            .headers
            .push(("Allow".to_string(), methods.allow().to_string()));
    }
    response
}

async fn dispatch(face: &Face, req: HttpRequest, methods: Methods) -> Resp {
    let posture = face.posture;
    // The name gate — first, before any route: on loopback every request is issued as root,
    // so a request must be addressed to this door by one of its own names ([`host_refusal`]).
    if let Some(refusal) = host_refusal(face, &req) {
        return refusal;
    }
    // The read-only gate — ONE choke point, before any route parsing, so no
    // later route (today's or a future one) can widen the surface by
    // forgetting a check. `POST /sparql` passes: its body is a query, and that
    // face rejects update forms itself before the kernel ever sees them.
    if posture == Posture::ReadOnly
        && req.method != "GET"
        && req.method != "HEAD"
        && !(req.method == "POST" && req.path == "/sparql")
    {
        let mut resp = error_resp(
            403,
            "read-only: this server is bound beyond loopback, so the write surface \
             is disabled (GET/HEAD, plus /sparql queries)",
        );
        resp.headers
            .push(("Allow".to_string(), methods.allow().to_string()));
        return resp;
    }
    // The origin gate — the second choke point, also before any route: a write another
    // origin started is refused here, before the kernel is asked (ledger #1795). On loopback
    // this is what stands between a page on any site and the annotation Sink, which every
    // request reaches as root there.
    if let Some(refusal) = origin_refusal(&face.origins, &req) {
        return error_resp(refusal.status, &refusal.reason);
    }
    // Unknown non-URN paths and malformed adapter commands retain their normal
    // 404/400 responses. All recognized addresses use the same method policy.
    let adapter_complete = req
        .path
        .strip_prefix("/k/")
        .is_none_or(|command| command.split_whitespace().nth(1).is_some());
    let recognized = req.path == "/"
        || [
            "/htmx.min.js",
            "/browse.css",
            "/shell.js",
            "/sparql.css",
            "/sparql.js",
            "/sparql",
        ]
        .contains(&req.path.as_str())
        || req.path.starts_with("/browse/")
        || req.path.starts_with("/meta/")
        || (req.path.starts_with("/k/") && adapter_complete)
        || req.path.starts_with("/urn:");
    if recognized && !methods.accepts(&req.method) {
        return error_resp(405, "method not supported");
    }
    if req.path == "/" {
        return index(face).await;
    }
    if req.path == "/htmx.min.js" {
        return htmx_js();
    }
    // The pages' own style and script, served as files so the page policy
    // ([`HTML_DOOR_CSP`]) needs no inline exception.
    if req.path == "/browse.css" {
        return asset(&req, "text/css", BROWSE_CSS);
    }
    if req.path == "/shell.js" {
        return asset(&req, "text/javascript", SHELL_JS);
    }
    if req.path == "/sparql.css" {
        return asset(&req, "text/css", crate::sparql::SPARQL_CSS);
    }
    if req.path == "/sparql.js" {
        return asset(&req, "text/javascript", crate::sparql::EDITOR_JS);
    }
    if req.path == "/sparql" {
        return crate::sparql::respond(face, &req).await;
    }
    if let Some(command) = req.path.strip_prefix("/k/") {
        return k_command(face, &req, command.to_string()).await;
    }
    if let Some(uri) = req.path.strip_prefix("/meta/") {
        return meta(face, &req, uri).await;
    }
    if let Some(start) = req.path.strip_prefix("/browse/") {
        return browse_shell(start, &req.query, posture);
    }
    let uri = &req.path[1..]; // drop the leading `/`
    let Ok(target) = Iri::parse(uri.to_string()) else {
        return error_resp(404, &format!("`{uri}` is not a resolvable IRI"));
    };
    if !uri.starts_with("urn:") {
        return error_resp(
            404,
            &format!("`{uri}`: this face serves urn:* resources (e.g. /urn:repo:...)"),
        );
    }
    match req.method.as_str() {
        "GET" => get(face, &req, target).await,
        "POST" => post(face, &req, target).await,
        _ => unreachable!("method policy rejects unsupported methods"),
    }
}

/// GET → Source. Query args pass through as invocation args; the `Accept`
/// header (or an explicit `?as=`) selects the face.
async fn get(face: &Face, req: &HttpRequest, target: Iri) -> Resp {
    let mut request = Request::new(Verb::Source, target);
    let mut explicit_as = false;
    for (k, v) in &req.query {
        explicit_as |= k == "as";
        request = request.with_arg(k.clone(), ArgRef::Inline(v.clone().into_bytes()));
    }
    if !explicit_as {
        if let Some(face) = req.header("accept").and_then(accept_face) {
            request = request.with_arg("as", ArgRef::Inline(face.as_bytes().to_vec()));
        }
    }
    match face.issue(request).await {
        Ok(repr) => source_resp(req, repr),
        Err(e) => error_resp(status_of(&e), &e.to_string()),
    }
}

/// `GET /meta/{uri}` → `Meta`: the endpoint's own CONTRACT (its description,
/// what it takes, answers and requires), never its data (ledger #222). `GET`
/// and `HEAD` map to `Source`, so without this route nothing at
/// the edge reached `Meta`, and an endpoint could not describe itself here
/// although the kernel renders one.
///
/// Read-only by construction — `Meta` is not a mutating verb — so it serves
/// on every bind, and like every route it is issued through [`Face::issue`],
/// under the ceiling. ⚠ What that means off loopback: the kernel requires no
/// scope for `Meta` unless an endpoint declares one for that verb, so a
/// contract answers to whoever can reach the face even where the endpoint's
/// DATA is refused. That is the kernel's rule for every client of every door,
/// and the contract names the scope a read needs; `urn:kernel:catalog`, which
/// lists every contract at once, stays behind its inspect scope.
///
/// Faces: query args pass through (`as=`, and core's `lossy=`); without an
/// explicit `as=` the `Accept` header picks one. A browser's `text/html` asks
/// for `text/plain`, the renderer's human face: no renderer emits HTML, and the
/// canonical Turtle the kernel would fall back to downloads rather than shows.
async fn meta(face: &Face, req: &HttpRequest, uri: &str) -> Resp {
    let target = match Iri::parse(uri.to_string()) {
        Ok(target) if uri.starts_with("urn:") => target,
        _ => {
            return error_resp(
                404,
                &format!("`{uri}`: /meta/ describes urn:* resources (e.g. /meta/urn:repo:list)"),
            )
        }
    };
    let mut request = Request::new(Verb::Meta, target);
    let mut explicit_as = false;
    for (k, v) in &req.query {
        explicit_as |= k == "as";
        request = request.with_arg(k.clone(), ArgRef::Inline(v.clone().into_bytes()));
    }
    if !explicit_as {
        let asked = req.header("accept").and_then(accept_face).map(|asked| {
            if asked == "text/html" {
                "text/plain"
            } else {
                asked
            }
        });
        if let Some(asked) = asked {
            request = request.with_arg("as", ArgRef::Inline(asked.as_bytes().to_vec()));
        }
    }
    match face.issue(request).await {
        Ok(repr) => source_resp(req, repr),
        Err(e) => error_resp(status_of(&e), &e.to_string()),
    }
}

/// POST → Sink, on the annotation family only. A form-encoded body maps to
/// invocation args (the htmx overlay's shape); any other body is the piped
/// `content`, with its Content-Type surfaced as the `content-type` arg. Query
/// args pass through too; body fields win on collision.
async fn post(face: &Face, req: &HttpRequest, target: Iri) -> Resp {
    let mut args: Vec<(String, Vec<u8>)> = req
        .query
        .iter()
        .map(|(k, v)| (k.clone(), v.clone().into_bytes()))
        .collect();
    let content_type_hdr = req.header("content-type").unwrap_or("");
    if content_type_hdr.starts_with("application/x-www-form-urlencoded") {
        let Ok(body) = std::str::from_utf8(&req.body) else {
            return error_resp(400, "form body is not UTF-8");
        };
        for (k, v) in parse_query(body) {
            args.retain(|(name, _)| name != &k);
            args.push((k, v.into_bytes()));
        }
    } else if !req.body.is_empty() {
        args.retain(|(name, _)| name != "content");
        args.push(("content".to_string(), req.body.clone()));
        if !content_type_hdr.is_empty() {
            args.retain(|(name, _)| name != "content-type");
            args.push((
                "content-type".to_string(),
                content_type_hdr.as_bytes().to_vec(),
            ));
        }
    }
    let mut request = Request::new(Verb::Sink, target);
    for (k, v) in args {
        request = request.with_arg(k, ArgRef::Inline(v));
    }
    match face.issue(request).await {
        Ok(repr) => Resp {
            status: 200,
            headers: vec![
                ("Content-Type".to_string(), content_type(&repr.repr_type)),
                ("Cache-Control".to_string(), "no-store".to_string()),
            ],
            body: repr.bytes,
            suppress_body: false,
        },
        Err(e) => error_resp(status_of(&e), &e.to_string()),
    }
}

/// The `/k/` HOST ADAPTER the browse family's HTML faces are authored against:
/// every affordance they emit is `hx-get="/k/source <iri> [k=v ...]"` or
/// `hx-post="/k/sink urn:iki:annotation"` (see `ikigai-browse`, which calls
/// this "the HOST's /k/ adapter"). The command is REPL-ish but deliberately
/// tiny: `source` (GET) and `sink` (POST, annotation family only — the same
/// one write route as POST `/urn:iki:annotation…`; see [`ANNOTATION_ROOTS`]).
/// Nothing else; the adapter never widens the face's verb surface.
///
/// A sink's body follows the same rule as [`post`]: form-encoded fields become
/// invocation args (the htmx overlay's shape), and any other body arrives as
/// the piped `content` with its `Content-Type` as `content-type`. The command's
/// own `k=v` tokens come first and the body wins on collision.
async fn k_command(face: &Face, req: &HttpRequest, command: String) -> Resp {
    let mut tokens = command.split_whitespace();
    let (Some(verb_word), Some(iri)) = (tokens.next(), tokens.next()) else {
        return error_resp(400, "expected /k/<source|sink> <iri> [k=v ...]");
    };
    let Ok(target) = Iri::parse(iri.to_string()) else {
        return error_resp(400, &format!("`{iri}` is not a resolvable IRI"));
    };
    let mut args: Vec<(String, String)> = Vec::new();
    for token in tokens {
        let Some((k, v)) = token.split_once('=') else {
            return error_resp(400, &format!("`{token}`: command args are k=v"));
        };
        args.push((k.to_string(), v.to_string()));
    }
    match (req.method.as_str(), verb_word) {
        ("GET", "source") => {
            let mut request = Request::new(Verb::Source, target);
            for (k, v) in args {
                request = request.with_arg(k, ArgRef::Inline(v.into_bytes()));
            }
            match face.issue(request).await {
                Ok(repr) => source_resp(req, repr),
                Err(e) => error_resp(status_of(&e), &e.to_string()),
            }
        }
        ("POST", "sink") => {
            // The command's own k=v args, then the form fields (which win).
            let mut merged: Vec<(String, String)> = args;
            let content_type_hdr = req.header("content-type").unwrap_or("");
            if content_type_hdr.starts_with("application/x-www-form-urlencoded") {
                let Ok(body) = std::str::from_utf8(&req.body) else {
                    return error_resp(400, "form body is not UTF-8");
                };
                for (k, v) in parse_query(body) {
                    merged.retain(|(name, _)| name != &k);
                    merged.push((k, v));
                }
            } else if !req.body.is_empty() {
                // ★ A NON-FORM BODY IS THE PIPED `content`, here exactly as in [`post`].
                //
                // It was silently DROPPED until 2026-09-10: this arm read the form branch
                // and nothing else, so `POST /k/sink urn:iki:annotation` with a `text/plain`
                // payload sent the args and threw the payload away — no error, no note. The
                // two entrances to the ONE write route this server has therefore disagreed
                // about what a request body means, while the docs called them the same
                // route. Where the Sink requires `content` that surfaced as a confusing
                // `400 missing required argument`; where every input is optional it would
                // have written an empty annotation and answered 200.
                //
                // A bound must refuse rather than truncate, and a body accepted-then-ignored
                // is the truncating kind. The htmx faces post form-encoded and are untouched.
                //
                // One difference from [`post`] remains, and it is a refusal rather than a
                // silence: the adapter's arguments are TEXT (the command line is
                // `k=v` tokens), so a non-UTF-8 payload is a loud 400 here where the direct
                // route carries arbitrary bytes. An annotation body is text; a caller with
                // bytes to pipe has the direct route.
                let Ok(body) = std::str::from_utf8(&req.body) else {
                    return error_resp(
                        400,
                        "the piped body is not UTF-8 (the /k/ adapter's args are text; \
                         POST the IRI directly to pipe arbitrary bytes)",
                    );
                };
                merged.retain(|(name, _)| name != "content" && name != "content-type");
                merged.push(("content".to_string(), body.to_string()));
                if !content_type_hdr.is_empty() {
                    merged.push(("content-type".to_string(), content_type_hdr.to_string()));
                }
            }
            let mut request = Request::new(Verb::Sink, target);
            for (k, v) in merged {
                request = request.with_arg(k, ArgRef::Inline(v.into_bytes()));
            }
            match face.issue(request).await {
                Ok(repr) => Resp {
                    status: 200,
                    headers: vec![
                        ("Content-Type".to_string(), content_type(&repr.repr_type)),
                        ("Cache-Control".to_string(), "no-store".to_string()),
                    ],
                    body: repr.bytes,
                    suppress_body: false,
                },
                Err(e) => error_resp(status_of(&e), &e.to_string()),
            }
        }
        _ => error_resp(
            405,
            "the /k/ adapter speaks GET source and POST sink (annotation family) only",
        ),
    }
}

/// The vendored htmx the shell page loads — same-origin, no CDN, the
/// `ikigai-cms-web` posture (its `dist/htmx.min.js`, copied verbatim).
fn htmx_js() -> Resp {
    Resp {
        status: 200,
        headers: vec![
            (
                "Content-Type".to_string(),
                "text/javascript; charset=utf-8".to_string(),
            ),
            (
                "Cache-Control".to_string(),
                "public, max-age=86400".to_string(),
            ),
        ],
        body: include_bytes!("../assets/htmx.min.js").to_vec(),
        suppress_body: false,
    }
}

/// `GET /browse/{uri}[?k=v…]` — the HOST PAGE for the browse family's htmx faces: a
/// shell that loads htmx, styles the `browse-*` classes, and `hx-get`s the
/// starting resource into `#browse` on load. Everything after the first paint
/// is the faces' own affordances through the `/k/` adapter.
///
/// The query is the VIEW's arguments (`?state=all` for a pull-request list), forwarded
/// into the first read, because the shell's script writes each view it loads into the
/// page URL ([`SHELL_JS`], ledger #1645): a reload, Back or a shared link opens that
/// view, arguments and all. gonk's shell does the same (`view_args` in its `src/k.rs`),
/// and this keeps its rule for what may be forwarded.
fn browse_shell(start: &str, query: &[(String, String)], posture: Posture) -> Resp {
    if Iri::parse(start.to_string()).is_err() || !start.starts_with("urn:") {
        return error_resp(404, &format!("`{start}` is not a browsable urn:* IRI"));
    }
    let args = match view_args(query) {
        Ok(args) => args,
        Err(reason) => return error_resp(400, &reason),
    };
    // Read-only: don't OFFER the annotate form the gate would 403. The form
    // markup comes from the mounted peer's faces, which have no adapter-level
    // flag to omit it (`chrome=embed` strips crumbs only) — so the shell,
    // whose job is dressing the faces, undresses this one affordance (the
    // `.readonly` rule in [`BROWSE_CSS`]). The ENFORCEMENT is the gate in
    // [`respond`]; this is honesty of presentation, not the security boundary.
    let body_class = match posture {
        Posture::ReadOnly => " class=\"readonly\"",
        Posture::LocalOwner => "",
    };
    // ★ htmx is configured for the page policy and for content this page did not write.
    // `allowEval:false` and `includeIndicatorStyles:false` ask for nothing the CSP would block
    // (an eval, an injected `<style>`). `allowScriptTags:false` matters more: a face is swapped
    // in as markup, and a `<script src>` inside it would be same-origin, which `script-src
    // 'self'` admits. With it off, htmx runs no script that arrives in a swap. The JSON sits in
    // a single-quoted attribute, so it holds no `'`.
    // ★ The page's own landmarks and heading (ledger #1645): an `h1` naming the resource
    // shown, which the script retitles and FOCUSES after each view it loads (else focus
    // falls to `<body>` on every click), and a status region that is in the page from the
    // start, for the script's refusal notes: a region inserted already filled may not be
    // announced at all.
    let title = html_text(start);
    let target = attr(start);
    let body = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>{title}</title>\
         <meta name=\"htmx-config\" \
         content='{{\"allowEval\":false,\"includeIndicatorStyles\":false,\"allowScriptTags\":false}}'>\
         <script src=\"/htmx.min.js\"></script>\
         <link rel=\"stylesheet\" href=\"/k/source urn:repo:style\">\
         <link rel=\"stylesheet\" href=\"/browse.css\"></head><body{body_class}>\
         <div id=\"browse-announce\" class=\"visually-hidden\" role=\"status\"></div>\
         <main><h1 id=\"browse-title\" tabindex=\"-1\">{title}</h1>\
         <div id=\"browse\" hx-get=\"/k/source {target} as=text/html{args}\" \
         hx-trigger=\"load\" hx-swap=\"innerHTML\">loading {title}…</div></main>\
         <script src=\"/shell.js\"></script></body></html>\n"
    );
    page_resp(body)
}

/// A view's arguments from the shell URL's query, as ` k=v` words for its first `/k/`
/// read (attribute-escaped). `as` is the face, not the view, and is not carried: the
/// shell always asks for `text/html`. A name is lowercase letters, digits and `-`, and a
/// value is plain text with no space: the `/k/` command splits on whitespace, so a space
/// would make a value into another argument. Anything else is refused, never dropped.
fn view_args(query: &[(String, String)]) -> Result<String, String> {
    let name_ok = |n: &str| {
        let mut chars = n.chars();
        chars.next().is_some_and(|c| c.is_ascii_lowercase())
            && n.len() <= 32
            && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
    };
    let value_ok = |v: &str| {
        !v.is_empty()
            && v.len() <= 200
            && v.chars()
                .all(|c| c.is_ascii_alphanumeric() || "._:@/+-=,".contains(c))
    };
    let mut out = String::new();
    for (name, value) in query {
        if name == "as" {
            continue;
        }
        if !name_ok(name) || !value_ok(value) {
            return Err(format!(
                "`{name}={value}` cannot be forwarded to the view: a name is lowercase \
                 letters, digits and `-`, and a value has no spaces"
            ));
        }
        out.push_str(&format!(" {}={}", attr(name), attr(value)));
    }
    Ok(out)
}

/// One of this server's own HTML pages: under the page policy ([`HTML_DOOR_CSP`]), never
/// stored. Everything else this server answers is relayed and sandboxed ([`write_response`]).
pub(crate) fn page_resp(body: String) -> Resp {
    Resp {
        status: 200,
        headers: vec![
            (
                "Content-Type".to_string(),
                "text/html; charset=utf-8".to_string(),
            ),
            ("Cache-Control".to_string(), "no-store".to_string()),
            (
                "Content-Security-Policy".to_string(),
                HTML_DOOR_CSP.to_string(),
            ),
        ],
        body: body.into_bytes(),
        suppress_body: false,
    }
}

/// A style sheet or script compiled into this binary, served like a cacheable representation:
/// `public, no-cache` with a content `ETag`, so a new build is seen at the next load and an
/// unchanged one costs a bodyless 304.
fn asset(req: &HttpRequest, media: &str, text: &'static str) -> Resp {
    source_resp(
        req,
        Representation::new(ReprType::new(media), text).cacheable(),
    )
}

/// Just enough style for the faces' `browse-*` classes to read comfortably —
/// responsive, and legible in light and dark. The faces own their markup; the
/// shell only dresses it.
const BROWSE_CSS: &str = "\
 :root{color-scheme:light dark}\
 body{margin:0;font:15px/1.5 -apple-system,system-ui,sans-serif;\
   max-width:60rem;padding:1rem;margin-inline:auto}\
 button{background:none;border:none;padding:0 .25rem;font:inherit;\
   min-width:24px;min-height:24px;\
   color:light-dark(#0b57d0,#8ab4f8);cursor:pointer}\
 button:hover{text-decoration:underline}\
 .browse-entries{list-style:none;padding-left:0}\
 .browse-entries li{padding:.1rem 0}\
 .browse-crumbs{margin-bottom:.75rem}\
 .browse-actions{display:flex;flex-wrap:wrap;gap:.9rem;margin-bottom:.75rem}\
 .index-badge{font-size:.72em;padding:.05em .5em;margin-left:.35rem;\
   border:1px solid light-dark(#1e7e34,#7bd88f);border-radius:999px;\
   color:light-dark(#1e7e34,#7bd88f);vertical-align:.1em;white-space:nowrap}\
 .browse-sep{opacity:.5;margin:0 .25rem}\
 .browse-size{opacity:.6;font-size:.85em;margin-left:.5rem}\
 pre,code{font:13px/1.45 ui-monospace,SFMono-Regular,Menlo,monospace;\
   overflow-x:auto}\
 .browse-code,.browse-pr-diff,pre:has(> code){padding:.6rem .8rem;\
   border-radius:6px}\
 .browse-annotate{margin:1rem 0;display:grid;gap:.4rem;max-width:32rem}\
 .browse-annotate input,.browse-annotate textarea{font:inherit;padding:.3rem}\
 .affordance-error{margin:.4rem 0;padding:.4rem .6rem;border-radius:6px;\
   border:1px solid light-dark(#d93025,#f28b82);color:light-dark(#a50e0e,#f28b82);\
   white-space:pre-wrap;max-width:40rem}\
 .readonly .browse-annotate{display:none}\
 .visually-hidden{position:absolute;width:1px;height:1px;margin:-1px;padding:0;\
   border:0;overflow:hidden;clip-path:inset(50%);white-space:nowrap}\
 #browse-title{font:600 1rem/1.4 ui-monospace,SFMono-Regular,Menlo,monospace;\
   margin:0 0 .75rem;overflow-wrap:anywhere}\
 #browse-title:focus-visible{outline:2px solid light-dark(#0b57d0,#8ab4f8);\
   outline-offset:2px}\
 .index code{overflow-wrap:anywhere}\
";

/// The shell's behavior of its own. First, say WHY when an affordance is refused
/// (ledger #676). A refusal is a typed 4xx/5xx, so htmx swaps nothing and a
/// form keeps its input, which is right, but alone it means the page does
/// nothing visible and the person cannot tell a refusal from a dead click.
///
/// It mirrors gonk's `denyAt` (`ikigai-gonk/web/gonk.js`) so one face reads the
/// same under either host: the server's refusal text goes in a
/// `role="status"` note AFTER the element that asked (a form whose target is
/// elsewhere keeps its fields), or IN PLACE of an element that swaps into
/// itself, whose "loading…" placeholder would otherwise sit there forever. A
/// 403 also marks the control disabled: an authority refusal is permanent for
/// this ceiling, so a live button would lie; every other status can change
/// under it and leaves the control usable. Two deliberate differences: there
/// is no `#flash` here, so a failure outside `#browse` notes at the top of the
/// page; and a retry REPLACES the element's previous note rather than stacking
/// another. The text is set with `textContent`, never parsed as markup: it is
/// the server's (or a peer's) message, not HTML.
///
/// The note is visible only; what a screen reader announces is the same text written
/// into `#browse-announce`, a `role="status"` region that is in the page from the start
/// (ledger #1645). A note that arrived as a new live region with its text already in it
/// is a case assistive technology is not required to announce. The region is emptied
/// and refilled a beat later, so the same refusal twice is announced twice. Only what
/// the person asked for is announced: a part of a view that loads itself
/// (`hx-trigger="load"`, a tree's embedded pull-request list under a ceiling without
/// `gh`) still shows its note in place, but saying it aloud on every page would be
/// noise about something nobody did.
///
/// Second, keep the person's place across views (ledger #1645, SC 2.4.3 and 2.4.2). A
/// face swaps each view into `#browse` in place, so before this focus fell to `<body>`
/// on every click, and the title and URL kept the first resource for good: Back left
/// the shell. Now each view a `/k/source` read loads into `#browse` retitles the page
/// and its `h1`, pushes its own page URL (`/browse/{iri}` with the view's arguments as
/// the query, which [`browse_shell`] forwards), and moves focus to the `h1`; Back and
/// Forward load the view for the URL. This is gonk's browse history (`pageUrlOf` in its
/// `web/gonk.js`), plus the focus and the title. The first view (the page's own load)
/// moves nothing.
const SHELL_JS: &str = "\
 (function(){\
 var announcer=document.getElementById('browse-announce');\
 function announce(text){\
 if(!announcer)return;\
 announcer.textContent='';\
 setTimeout(function(){announcer.textContent=text},100);\
 }\
 function note(elt,text,status){\
 var host=elt&&elt.closest&&elt.closest('#browse')?elt:null;\
 var p=document.createElement('p');\
 p.className='affordance-error';p.textContent=text;\
 var trigger=(elt&&elt.getAttribute&&elt.getAttribute('hx-trigger'))||'';\
 if(trigger.indexOf('load')!==0)announce(text);\
 if(!host){document.body.insertBefore(p,document.body.firstChild);return}\
 var target=host.getAttribute('hx-target');\
 if(!target||target==='this'){host.textContent='';host.appendChild(p)}\
 else{var next=host.nextElementSibling;\
 if(next&&next.className==='affordance-error'){next.replaceWith(p)}\
 else{host.insertAdjacentElement('afterend',p)}}\
 if(status===403){host.setAttribute('aria-disabled','true');\
 if(host.tagName==='BUTTON'){host.disabled=true}}\
 }\
 document.addEventListener('htmx:responseError',function(e){\
 var xhr=e.detail.xhr;\
 var text=((xhr&&xhr.responseText)||'The server refused that.').trim();\
 note(e.detail.elt,text,xhr&&xhr.status);\
 });\
 document.addEventListener('htmx:sendError',function(e){\
 note(e.detail.elt,'The server did not answer.',0);\
 });\
 var region=document.getElementById('browse');\
 var heading=document.getElementById('browse-title');\
 var first=true;\
 function here(){return location.pathname+location.search}\
 function viewOf(path){\
 if(typeof path!=='string'||path.slice(0,10)!=='/k/source ')return null;\
 var words=path.slice(10).trim().split(/\\s+/);\
 if(!words[0])return null;\
 var query=new URLSearchParams();\
 for(var i=1;i<words.length;i++){\
 var at=words[i].indexOf('=');\
 if(at<1)return null;\
 var name=words[i].slice(0,at);\
 if(name==='as'||name==='chrome')continue;\
 query.append(name,words[i].slice(at+1));\
 }\
 var q=query.toString();\
 return {iri:words[0],url:'/browse/'+encodeURI(words[0])+(q?'?'+q:'')};\
 }\
 document.addEventListener('htmx:afterSwap',function(e){\
 var target=e.detail&&e.detail.target;\
 if(!target||target!==region)return;\
 var config=e.detail.requestConfig;\
 var view=config&&config.verb==='get'?viewOf(config.path):null;\
 if(view){\
 document.title=view.iri;\
 if(heading)heading.textContent=view.iri;\
 region.setAttribute('data-view-url',view.url);\
 if(!first&&view.url!==here())history.pushState({browse:view.url},'',view.url);\
 }\
 if(!first&&heading)heading.focus();\
 first=false;\
 });\
 window.addEventListener('popstate',function(){\
 if(!region||location.pathname.slice(0,8)!=='/browse/')return;\
 if(region.getAttribute('data-view-url')===here())return;\
 var iri=decodeURI(location.pathname.slice(8)),args='';\
 new URLSearchParams(location.search).forEach(function(value,name){args+=' '+name+'='+value});\
 htmx.ajax('GET','/k/source '+iri+' as=text/html'+args,{target:'#browse',swap:'innerHTML'});\
 });\
 })();";

/// The browse-root set the CATALOG asserts: each mounted root contributes a
/// `urn:repo:{name}:tree` row to `kernel.entries()`, so the names extracted
/// here are the repos `/browse/…` can actually serve — including roots that
/// live outside the scan directory and so never appear in `urn:repo:list`.
fn browse_roots(entries: &[ikigai_core::SpaceEntry]) -> std::collections::BTreeSet<String> {
    entries
        .iter()
        .filter_map(|entry| {
            let name = entry
                .pattern
                .strip_prefix("urn:repo:")?
                .strip_suffix(":tree")?;
            // A root NAME, not a deeper pattern: `urn:repo:branch` (no name),
            // `…:tree:{path}` (suffix mismatch) and any templated segment are
            // all someone else's rows.
            (!name.is_empty() && !name.contains(':') && !name.contains('{'))
                .then(|| name.to_string())
        })
        .collect()
}

/// `GET /` — a courtesy index: the repos (the `urn:repo:list` scan ∪ the
/// catalog's browse roots — the scan is what's on disk, the roots are what's
/// actually mounted, and neither contains the other) and the kernel's catalog
/// as links, so Safari lands somewhere useful. Derived entirely from
/// resolution and `kernel.entries()` (the catalog IS the machine-legible
/// face); an asleep peer simply contributes nothing.
async fn index(face: &Face) -> Resp {
    let mut entries = face.entries();
    entries.sort_by(|a, b| a.pattern.cmp(&b.pattern));
    let roots = browse_roots(&entries);
    // Best-effort: the repo list is itself a resource; no peer, no scan names.
    let mut names: Vec<String> = roots.iter().cloned().collect();
    if let Ok(target) = Iri::parse("urn:repo:list") {
        if let Ok(repr) = face.issue(Request::new(Verb::Source, target)).await {
            for line in String::from_utf8_lossy(&repr.bytes).lines() {
                if let Some(name) = line.split('\t').next().filter(|n| !n.is_empty()) {
                    names.push(name.to_string());
                }
            }
        }
    }
    names.sort();
    names.dedup();
    let mut repos = String::new();
    for name in &names {
        // The badge marks the rows the catalog BACKS — an unmounted scan row
        // renders as before (the link is a courtesy; resolution says 404).
        let badge = if roots.contains(name) {
            " <span class=\"index-badge\">browsable</span>"
        } else {
            ""
        };
        let name = attr(name);
        repos.push_str(&format!(
            "<li><a href=\"/browse/urn:repo:{name}:tree\"><code>{name}</code></a>{badge}</li>\n"
        ));
    }
    let repos = if repos.is_empty() {
        String::new()
    } else {
        format!("<h2>Browse a repo</h2><ul>\n{repos}</ul>")
    };
    let mut rows = String::new();
    for entry in &entries {
        let pattern = attr(&entry.pattern);
        // A repo tree opens in the htmx shell (clickable browse); everything
        // else resolves directly.
        let href = if entry.pattern.starts_with("urn:repo:") && entry.pattern.ends_with(":tree") {
            format!("/browse/{pattern}")
        } else {
            format!("/{pattern}")
        };
        rows.push_str(&format!(
            "<li><a href=\"{href}\"><code>{pattern}</code></a> <small>{}</small></li>\n",
            html_text(&entry.endpoint)
        ));
    }
    // The ceiling in force, stated where an operator looks: what this face can
    // read is exactly what these scopes reach, whoever is asking.
    let ceiling = match face.ceiling.scopes() {
        None => "<h2>Capability ceiling</h2><p>None: every request is issued as root. \
                 This face is bound to loopback, so its caller is the machine's owner.</p>"
            .to_string(),
        Some(scopes) => {
            let items: String = scopes
                .iter()
                .map(|scope| format!("<li><code>{}</code></li>", html_text(scope)))
                .collect();
            format!(
                "<h2>Capability ceiling</h2><p>Every request through this face holds \
                 these scopes and nothing more; the catalog above lists what is mounted, \
                 not what the ceiling reaches.</p><ul class=\"ceiling\">{items}</ul>"
            )
        }
    };
    let body = format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\">\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <title>ikigai</title>\
         <link rel=\"stylesheet\" href=\"/k/source urn:repo:style\">\
         <link rel=\"stylesheet\" href=\"/browse.css\"></head><body>\
         <main class=\"index\"><h1>ikigai</h1>\
         <p>Resources this kernel serves. Open any <code>urn:*</code> as a path, \
         e.g. <code>/urn:repo:ikigai-core:tree</code>.</p>\
         <h2>Query</h2>\
         <p><a href=\"/sparql\">SPARQL editor</a> \u{2014} the shared RDF store \
         (explanations, annotations, review passes), queryable.</p>\
         {repos}\
         <h2>Catalog</h2><ul>\n{rows}</ul>\
         {ceiling}</main></body></html>\n"
    );
    page_resp(body)
}

/// The `Content-Type` header for a representation: its canonical media type,
/// with `charset=utf-8` added to bare `text/*` types so browsers decode the
/// UTF-8 the kernel speaks.
pub fn content_type(repr_type: &ikigai_core::ReprType) -> String {
    let canonical = repr_type.canonical();
    if repr_type.media_type.starts_with("text/") && !canonical.contains("charset") {
        format!("{}; charset=utf-8", repr_type.media_type)
    } else {
        canonical
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        301 => "Moved Permanently",
        302 => "Found",
        303 => "See Other",
        304 => "Not Modified",
        307 => "Temporary Redirect",
        308 => "Permanent Redirect",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        410 => "Gone",
        411 => "Length Required",
        413 => "Payload Too Large",
        421 => "Misdirected Request",
        422 => "Unprocessable Content",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "",
    }
}

/// The `Content-Security-Policy` of everything this server RELAYS rather than writes: every
/// representation a mount answers (`/{iri}`, `/k/`, `/meta/`, `/sparql` results, a write's
/// answer), and every refusal. The page policy plus `sandbox` with no `allow-*` token.
///
/// ★ Why `sandbox` and not `Content-Disposition: attachment` (ledger #1795). A mounted file
/// jail answers `text/html` for a `.html` file, so a page planted there, navigated to here,
/// would run script with this origin's authority: read whatever the ceiling reaches and post
/// to the annotation Sink as the owner. `sandbox` gives such a document an opaque origin and
/// runs no script in it, while it still RENDERS, so the browse faces stay readable at their
/// own URLs. It covers every media type a browser runs script in (SVG as well as HTML) without
/// this server deciding which types are dangerous, and without knowing which mount is
/// writable, which it cannot know. `attachment` would turn every HTML face into a download,
/// and only for the types someone remembered to list.
///
/// ⚠ Neither header governs a FETCH: htmx reads `/k/source` with XHR and swaps the markup
/// into the shell, where this policy does not apply and the page's does. Script on that path
/// is held by the page policy (`script-src 'self'`, no inline script) and by htmx's
/// `allowScriptTags:false` (see the browse shell).
pub fn relayed_csp() -> String {
    format!("{HTML_DOOR_CSP}; sandbox")
}

async fn write_response(stream: &mut TcpStream, resp: Resp) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {} {}\r\n", resp.status, reason(resp.status));
    for (name, value) in &resp.headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    // The door's response headers, from the ONE definition of them (the cli ikigai-web
    // library's `SecurityHeaders::html_door`), on every answer, refusals included. A page
    // brings its own CSP ([`page_resp`]); anything that did not is relayed, and sandboxed
    // ([`relayed_csp`]): failing closed, so a route added later is sandboxed until it says
    // it is a page. HSTS is never sent: this server speaks plain HTTP only, and RFC 6797
    // forbids the header there.
    if !resp
        .headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-security-policy"))
    {
        head.push_str(&format!("Content-Security-Policy: {}\r\n", relayed_csp()));
    }
    let door = SecurityHeaders::html_door();
    if door.nosniff {
        head.push_str("X-Content-Type-Options: nosniff\r\n");
    }
    if let Some(policy) = &door.referrer_policy {
        head.push_str(&format!("Referrer-Policy: {policy}\r\n"));
    }
    if let Some(coop) = &door.coop {
        head.push_str(&format!("Cross-Origin-Opener-Policy: {coop}\r\n"));
    }
    // A 304 is not a zero-length body, it is NO body — announcing
    // `Content-Length: 0` on one misleads a cache about the stored response it
    // is being told to reuse.
    if resp.status != 304 {
        head.push_str(&format!("Content-Length: {}\r\n", resp.body.len()));
    }
    head.push_str("Connection: close\r\n\r\n");
    stream.write_all(head.as_bytes()).await?;
    if !resp.suppress_body {
        stream.write_all(&resp.body).await?;
    }
    stream.flush().await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_accept_gets_the_html_face() {
        assert_eq!(
            accept_face("text/html,application/xhtml+xml,application/xml;q=0.9,*/*;q=0.8"),
            Some("text/html")
        );
        assert_eq!(accept_face("text/turtle"), Some("text/turtle"));
        assert_eq!(accept_face("application/json"), Some("application/json"));
        // curl's default asks for anything → the endpoint's default face.
        assert_eq!(accept_face("*/*"), None);
        assert_eq!(accept_face("image/png"), None);
    }

    #[test]
    fn percent_decoding_round_trips() {
        assert_eq!(
            percent_decode("/urn:text:grep%20x", false).as_deref(),
            Some("/urn:text:grep x")
        );
        // `+` is a space only in query/form context.
        assert_eq!(percent_decode("a+b", false).as_deref(), Some("a+b"));
        assert_eq!(percent_decode("a+b", true).as_deref(), Some("a b"));
        assert_eq!(percent_decode("bad%zz", false), None);
    }

    #[test]
    fn expiry_projects_to_cache_control() {
        assert_eq!(cache_control(Expiry::Always), "no-store");
        // Kernel-permanent is NOT url-immutable: revalidate, cheaply.
        assert_eq!(cache_control(Expiry::Never), "public, no-cache");
        let soon = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 60_000;
        let header = cache_control(Expiry::At(ikigai_core::Time::from_millis(soon)));
        assert!(header.starts_with("max-age=5") || header.starts_with("max-age=60"));
    }

    #[test]
    fn faces_of_one_resource_carry_different_etags() {
        let html = Representation::new(ikigai_core::ReprType::new("text/html"), "hi".to_string());
        let text = Representation::new(ikigai_core::ReprType::new("text/plain"), "hi".to_string());
        assert!(etag_of(&html).starts_with("\"b3:"));
        assert!(etag_of(&html).ends_with('"'));
        // Same bytes, different type — the tag has to move, or conneg lies.
        assert_ne!(etag_of(&html), etag_of(&text));
    }

    #[test]
    fn if_none_match_compares_weakly_and_honours_star() {
        let tag = "\"b3:abc\"";
        assert!(if_none_match_hits(tag, tag));
        assert!(if_none_match_hits("W/\"b3:abc\"", tag));
        assert!(if_none_match_hits("*", tag));
        assert!(if_none_match_hits("\"b3:zzz\", \"b3:abc\"", tag));
        assert!(!if_none_match_hits("\"b3:zzz\"", tag));
        assert!(!if_none_match_hits("", tag));
    }

    fn read_request_fixture() -> HttpRequest {
        HttpRequest {
            method: "GET".into(),
            path: "/urn:test".into(),
            query: Vec::new(),
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    #[test]
    fn only_core_validated_redirects_set_location() {
        use ikigai_core::REDIRECT_MEDIA_TYPE;
        for (media_type, body) in [
            (
                "application/json",
                r#"{"status":303,"location":"https://example.org/"}"#,
            ),
            (REDIRECT_MEDIA_TYPE, "not JSON"),
            (
                REDIRECT_MEDIA_TYPE,
                r#"{"status":304,"location":"https://example.org/"}"#,
            ),
            (
                REDIRECT_MEDIA_TYPE,
                r#"{"status":303,"location":"/relative"}"#,
            ),
            (
                REDIRECT_MEDIA_TYPE,
                r#"{"status":303,"location":"https://example.org/\r\nInjected: value"}"#,
            ),
        ] {
            let resp = source_resp(
                &read_request_fixture(),
                Representation::new(ReprType::new(media_type), body),
            );
            assert_eq!(resp.status, 200, "{body}");
            assert!(!resp.headers.iter().any(|(name, _)| name == "Location"));
            assert_eq!(resp.body, body.as_bytes());
        }
    }

    #[test]
    fn redirect_validators_describe_the_sent_body_and_preserve_expiry() {
        use ikigai_core::{Redirect, RedirectStatus};
        let answer = Representation::redirect(
            Redirect::new(RedirectStatus::SeeOther, "https://example.org/").unwrap(),
        )
        .cacheable();
        let mut req = read_request_fixture();
        let resp = source_resp(&req, answer.clone());
        assert_eq!(resp.status, 303);
        let expected = Representation::new(ReprType::new("text/plain"), resp.body.clone());
        let etag = etag_of(&expected);
        assert!(resp.headers.contains(&("ETag".into(), etag.clone())));
        assert!(resp
            .headers
            .contains(&("Cache-Control".into(), "public, no-cache".into())));
        req.headers.push(("if-none-match".into(), etag));
        let fresh = source_resp(&req, answer);
        assert_eq!(fresh.status, 304);
        assert!(fresh.body.is_empty());
        assert!(fresh.suppress_body);
        assert!(!fresh.headers.iter().any(|(name, _)| name == "Location"));
    }

    #[test]
    fn typed_errors_map_to_their_statuses() {
        assert_eq!(status_of(&Error::NotFound("x".into())), 404);
        assert_eq!(status_of(&Error::Denied("x".into())), 403);
        assert_eq!(status_of(&Error::Unavailable("x".into())), 503);
        assert_eq!(status_of(&Error::Timeout("x".into())), 504);
        assert_eq!(status_of(&Error::MissingArgument("x".into())), 400);
        assert_eq!(status_of(&Error::Conflict("x".into())), 409);
        assert_eq!(status_of(&Error::Endpoint("x".into())), 500);
    }

    #[test]
    fn browse_roots_are_exactly_the_root_tree_patterns() {
        let entries = vec![
            ikigai_core::SpaceEntry::new("urn:repo:folio:tree", "tree"),
            // Deeper and templated patterns under the same root: not names.
            ikigai_core::SpaceEntry::new("urn:repo:folio:tree:{path}", "tree"),
            ikigai_core::SpaceEntry::new("urn:repo:{name}:tree", "tree"),
            ikigai_core::SpaceEntry::new("urn:repo:x:sub:tree", "tree"),
            // Root-less repo endpoints and unrelated bindings: not names.
            ikigai_core::SpaceEntry::new("urn:repo:branch", "branch"),
            ikigai_core::SpaceEntry::new("urn:hello", "hello"),
        ];
        let roots: Vec<String> = browse_roots(&entries).into_iter().collect();
        assert_eq!(roots, vec!["folio".to_string()]);
    }

    #[test]
    fn the_write_surface_is_exactly_the_annotation_family() {
        // The canonical spelling (ikigai-browse 0.3.0+).
        assert!(post_allowed("urn:iki:annotation"));
        assert!(post_allowed("urn:iki:annotation:abc-123"));
        // The legacy spelling's window is CLOSED (ledger #861): nothing on the
        // machine binds or aliases it any more, so it is no write route here.
        assert!(!post_allowed("urn:annotation"));
        assert!(!post_allowed("urn:annotation:abc-123"));
        // ★ Colon-anchored. A `starts_with(root)` that dropped the colon would
        // make these write routes, silently widening the only write surface
        // this server has.
        assert!(!post_allowed("urn:annotationx"));
        assert!(!post_allowed("urn:iki:annotationx"));
        assert!(!post_allowed("urn:iki:annotations:abc"));
        // Nor does the `urn:iki:` root open anything else up.
        assert!(!post_allowed("urn:iki:repo:ikigai-core:tree"));
        assert!(!post_allowed("urn:repo:ikigai-core:tree"));
        assert!(!post_allowed("urn:kernel:cut"));
    }
}
