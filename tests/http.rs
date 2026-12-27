//! End-to-end: a real TCP round-trip against a kernel of in-process test
//! endpoints — the verb map, conneg, query passthrough, the POST contract,
//! and the typed-error → status projection.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::sync::{Arc, OnceLock};

use ikigai_core::{
    ArgRef, Capability, Error, Exact, Fallback, FnEndpoint, Iri, Kernel, ReprType, Representation,
    Request, Space, Verb,
};
use ikigai_web_server::ceiling::{Ceiling, BROWSE_ONLY};

/// A tiny multi-face endpoint: Source serves faces by `as`, Exists says true.
fn hello() -> FnEndpoint {
    FnEndpoint::new("hello", |inv| match inv.request.verb {
        Verb::Source => {
            let shout = inv.inline_str("shout").unwrap_or("false") == "true";
            let text = if shout { "HELLO" } else { "hello" };
            match inv.inline_str("as").unwrap_or("text/plain") {
                "text/html" => Ok(Representation::new(
                    ReprType::new("text/html"),
                    format!("<html><body>{text}</body></html>"),
                )),
                "text/turtle" => Ok(Representation::new(
                    ReprType::new("text/turtle"),
                    format!("<urn:hello> <urn:says> \"{text}\" ."),
                )),
                _ => Ok(Representation::new(ReprType::new("text/plain"), text)),
            }
        }
        Verb::Exists => Ok(Representation::new(ReprType::new("text/plain"), "true")),
        _ => Err(Error::Endpoint("hello: Source|Exists only".into())),
    })
}

/// A permanently-cacheable representation — the Cache-Control projection case.
fn pure() -> FnEndpoint {
    FnEndpoint::new("pure", |_inv| {
        Ok(Representation::new(ReprType::new("text/plain"), "42").cacheable())
    })
}

/// Sink target standing in for the annotation family: echoes the args it saw.
fn annotation() -> FnEndpoint {
    FnEndpoint::new("annotation", |inv| {
        if inv.request.verb != Verb::Sink {
            return Err(Error::Endpoint("annotation: Sink only".into()));
        }
        let body = inv.inline_str("body").unwrap_or("<absent>");
        let exact = inv.inline_str("exact").unwrap_or("<absent>");
        let target = inv.inline_str("target").unwrap_or("<absent>");
        let content = inv.inline_str("content").unwrap_or("<absent>");
        Ok(Representation::new(
            ReprType::new("text/plain"),
            format!("body={body} exact={exact} target={target} content={content}"),
        ))
    })
}

/// Stub `urn:sparql:{form}` endpoints: shaped like ikigai-sparql's faces
/// (default = sparql-results+json for select/ask, turtle for construct/
/// describe; `as=` picks CSV/TSV), but canned — the tests here exercise the
/// FACE's contract (routing by form, conneg → `as=`, query passthrough), not
/// query evaluation, which is ikigai-sparql's own tested job.
fn sparql_stub(form: &'static str) -> FnEndpoint {
    FnEndpoint::new(form, move |inv| {
        if inv.request.verb != Verb::Source {
            return Err(Error::Endpoint("sparql: Source only".into()));
        }
        // A face bug that drops the query must fail loudly here.
        let query = inv.inline_str("query").unwrap_or("");
        if query.is_empty() {
            return Err(Error::MissingArgument("query".into()));
        }
        if form == "construct" || form == "describe" {
            return Ok(Representation::new(
                ReprType::new("text/turtle"),
                format!("<urn:x:1> <urn:from> \"{form}\" ."),
            ));
        }
        match inv.inline_str("as").unwrap_or("") {
            "text/csv" => Ok(Representation::new(
                ReprType::new("text/csv"),
                if form == "ask" {
                    "true"
                } else {
                    "s\r\nurn:x:1"
                },
            )),
            "text/tab-separated-values" => Ok(Representation::new(
                ReprType::new("text/tab-separated-values"),
                "?s\t?note\n<urn:x:1>\t\"hi\\nthere\"@en\n",
            )),
            // `graph` echoes back so a test can see what the face forwarded:
            // `<absent>` when nothing narrowed the dataset.
            _ => Ok(Representation::new(
                ReprType::new("application/sparql-results+json"),
                format!(
                    "{{\"form\":\"{form}\",\"query\":\"{}\",\"graph\":\"{}\"}}",
                    query.len(),
                    inv.inline_str("graph").unwrap_or("<absent>")
                ),
            )),
        }
    })
}

/// The `urn:repo:list` scan's shape: `name\tpath` lines. `beta` is also
/// mounted (a `urn:repo:beta:tree` binding below); `alpha` is scan-only.
fn repo_list() -> FnEndpoint {
    FnEndpoint::new("repo-list", |_inv| {
        Ok(Representation::new(
            ReprType::new("text/plain"),
            "alpha\t/scan/alpha\nbeta\t/scan/beta\n",
        ))
    })
}

fn erroring(kind: &'static str) -> FnEndpoint {
    FnEndpoint::new(kind, move |_inv| -> Result<Representation, Error> {
        Err(match kind {
            "gone" => Error::Gone("retired".into()),
            "missing" => Error::NotFound("gone fishing".into()),
            "denied" => Error::Denied("not with that capability".into()),
            "conflict" => Error::Conflict("1,1 is taken — X played there".into()),
            _ => Error::Unavailable("peer asleep".into()),
        })
    })
}

fn test_kernel() -> Kernel {
    let space = ikigai_core::EndpointSpace::new()
        .bind(Exact::new("urn:hello"), hello())
        .bind(Exact::new("urn:pure"), pure())
        // ★ The annotation family, bound under BOTH spellings — and these are
        // NOT arbitrary fixture names that happened to borrow another repo's
        // namespace (the `hello-camel` / `urn:fn:toCamel` trap). This server's
        // single write route is namespace-specific BY CONTRACT
        // (`serve::ANNOTATION_ROOTS`), so a test of that route has to name the
        // real family or it tests nothing.
        //
        // The legacy `urn:annotation…` pair stays BOUND although it is no
        // longer a write route (ledger #861): with a Sink that would succeed
        // behind it, a refusal of the old spelling can only come from the
        // route gate, never from a missing binding, so the gate test cannot
        // pass for the wrong reason.
        .bind(Exact::new("urn:iki:annotation"), annotation())
        .bind(Exact::new("urn:iki:annotation:abc"), annotation())
        .bind(Exact::new("urn:annotation"), annotation())
        .bind(Exact::new("urn:annotation:abc"), annotation())
        .bind(Exact::new("urn:sparql:select"), sparql_stub("select"))
        .bind(Exact::new("urn:sparql:ask"), sparql_stub("ask"))
        .bind(Exact::new("urn:sparql:construct"), sparql_stub("construct"))
        .bind(Exact::new("urn:sparql:describe"), sparql_stub("describe"))
        .bind(Exact::new("urn:repo:list"), repo_list())
        // Mounted browse roots: `beta` is also in the scan, `folio` is not
        // (the root-living-elsewhere case the index must still surface).
        .bind(Exact::new("urn:repo:beta:tree"), hello())
        .bind(Exact::new("urn:repo:folio:tree"), hello())
        .bind(Exact::new("urn:gone"), erroring("gone"))
        .bind(
            Exact::new("urn:redirect"),
            FnEndpoint::new("redirect", |inv| {
                let status = ikigai_core::RedirectStatus::from_code(
                    inv.inline_str("status").unwrap_or("303").parse().unwrap(),
                )
                .unwrap();
                Ok(Representation::redirect(
                    ikigai_core::Redirect::new(status, "https://example.org/café?q=hello%20world")
                        .unwrap(),
                ))
            }),
        )
        .bind(Exact::new("urn:missing"), erroring("missing"))
        .bind(Exact::new("urn:denied"), erroring("denied"))
        .bind(Exact::new("urn:asleep"), erroring("asleep"))
        // A state refusal on each route that can carry one: a read, and a write
        // through the one POST route (an annotation slug already taken).
        .bind(Exact::new("urn:taken"), erroring("conflict"))
        .bind(Exact::new("urn:iki:annotation:taken"), erroring("conflict"));
    // The Meta renderer production injects (`mounts::compose`), so `/meta/{iri}`
    // answers here as it does on a real machine; without one every Meta is a 500.
    Kernel::with_meta_renderer(
        Arc::new(Fallback::new(vec![Arc::new(space) as Arc<dyn Space>])),
        Arc::new(ikigai_vocab::TurtleRenderer),
    )
}

/// Spawn a server on an OS-assigned port at `bind_ip`; return where it landed.
fn spawn(bind_ip: &str) -> std::net::SocketAddr {
    let addr: std::net::SocketAddr = format!("{bind_ip}:0").parse().unwrap();
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = ikigai_web_server::serve::bind(addr).await.unwrap();
            tx.send(listener.local_addr().unwrap()).unwrap();
            // Off loopback a ceiling is required (unset is refused at startup); these
            // fixtures declare no scopes, so any ceiling serves them. On loopback the
            // ceiling stays unset: root, the local owner, as before.
            let ceiling = if addr.ip().is_loopback() {
                Ceiling::unset()
            } else {
                Ceiling::scoped(BROWSE_ONLY).unwrap()
            };
            ikigai_web_server::serve::serve(Arc::new(test_kernel()), listener, ceiling).await
        })
    });
    rx.recv().unwrap()
}

/// One loopback server for the whole test binary — the LocalOwner posture.
fn server_addr() -> std::net::SocketAddr {
    static ADDR: OnceLock<std::net::SocketAddr> = OnceLock::new();
    *ADDR.get_or_init(|| spawn("127.0.0.1"))
}

/// One non-loopback (0.0.0.0) server — the ReadOnly posture. Tests connect to
/// it via 127.0.0.1; the posture keys on the BOUND address, not the caller's.
fn readonly_addr() -> std::net::SocketAddr {
    static ADDR: OnceLock<std::net::SocketAddr> = OnceLock::new();
    *ADDR.get_or_init(|| {
        let bound = spawn("0.0.0.0");
        format!("127.0.0.1:{}", bound.port()).parse().unwrap()
    })
}

/// Send raw HTTP to `addr`, return (status, headers-lowercased, body).
fn roundtrip_at(
    addr: std::net::SocketAddr,
    request: &str,
) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut stream = TcpStream::connect(addr).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    read_response(stream)
}

fn read_response(mut stream: TcpStream) -> (u16, Vec<(String, String)>, Vec<u8>) {
    let mut response = Vec::new();
    stream.read_to_end(&mut response).unwrap();
    let head_end = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .expect("a complete response head");
    let head = std::str::from_utf8(&response[..head_end]).unwrap();
    let mut lines = head.split("\r\n");
    let status: u16 = lines
        .next()
        .unwrap()
        .split(' ')
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();
    (status, headers, response[head_end + 4..].to_vec())
}

/// Send raw HTTP to the loopback server.
fn roundtrip(request: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
    roundtrip_at(server_addr(), request)
}

fn get(path_and_headers: &str) -> (u16, Vec<(String, String)>, Vec<u8>) {
    roundtrip(&format!(
        "GET {path_and_headers} HTTP/1.1\r\nHost: localhost\r\n\r\n"
    ))
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> Option<&'a str> {
    headers
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

#[test]
fn get_resolves_source_default_face() {
    let (status, headers, body) = get("/urn:hello");
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(header(&headers, "cache-control"), Some("no-store"));
    assert_eq!(body, b"hello");
}

#[test]
fn browser_accept_selects_the_html_face() {
    let (status, headers, body) = roundtrip(
        "GET /urn:hello HTTP/1.1\r\nHost: localhost\r\n\
         Accept: text/html,application/xhtml+xml,*/*;q=0.8\r\n\r\n",
    );
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/html; charset=utf-8")
    );
    assert!(String::from_utf8(body).unwrap().contains("<body>hello"));
}

#[test]
fn turtle_via_accept_header() {
    let (status, headers, body) =
        roundtrip("GET /urn:hello HTTP/1.1\r\nHost: localhost\r\nAccept: text/turtle\r\n\r\n");
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/turtle; charset=utf-8")
    );
    assert!(String::from_utf8(body).unwrap().contains("<urn:says>"));
}

#[test]
fn explicit_as_query_arg_wins_over_accept() {
    let (_, headers, _) = roundtrip(
        "GET /urn:hello?as=text/turtle HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\n\r\n",
    );
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/turtle; charset=utf-8")
    );
}

#[test]
fn query_args_pass_through_to_the_invocation() {
    let (_, _, body) = get("/urn:hello?shout=true");
    assert_eq!(body, b"HELLO");
}

#[test]
fn percent_encoded_paths_decode() {
    let (status, _, _) = get("/urn%3Ahello");
    assert_eq!(status, 200);
}

/// A kernel-permanent representation is cacheable, NOT url-immutable: the
/// stylesheet is the standing counterexample — a stable URL whose content
/// changes with `a11y.toml`. `immutable` hid every such change from a browser
/// short of a hard reload; `no-cache` + a validator does not.
#[test]
fn cacheable_representations_revalidate_rather_than_promise_immutability() {
    let (_, headers, _) = get("/urn:pure");
    assert_eq!(header(&headers, "cache-control"), Some("public, no-cache"));
    let etag = header(&headers, "etag").expect("a strong ETag");
    assert!(
        etag.starts_with("\"b3:") && etag.ends_with('"'),
        "etag: {etag}"
    );
    assert_eq!(header(&headers, "vary"), Some("Accept"));
}

#[test]
fn a_matching_if_none_match_gets_a_bodyless_304() {
    let (_, headers, body) = get("/urn:pure");
    let etag = header(&headers, "etag").unwrap().to_string();
    assert!(!body.is_empty());

    let (status, headers, body) = roundtrip(&format!(
        "GET /urn:pure HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {etag}\r\n\r\n"
    ));
    assert_eq!(status, 304);
    assert!(body.is_empty(), "a 304 carries no body");
    // The 304 still carries the validator and the caching directive — a cache
    // that reuses the stored body needs both.
    assert_eq!(header(&headers, "etag"), Some(etag.as_str()));
    assert_eq!(header(&headers, "cache-control"), Some("public, no-cache"));
    assert_eq!(header(&headers, "vary"), Some("Accept"));
    assert_eq!(header(&headers, "content-length"), None);

    // Weak comparison and `*` are both hits (RFC 9110 §13.1.2).
    assert_eq!(
        roundtrip(&format!(
            "GET /urn:pure HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: W/{etag}\r\n\r\n"
        ))
        .0,
        304
    );
    assert_eq!(
        roundtrip("GET /urn:pure HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: *\r\n\r\n").0,
        304
    );
}

#[test]
fn a_stale_if_none_match_gets_the_full_body() {
    let (status, headers, body) = roundtrip(
        "GET /urn:pure HTTP/1.1\r\nHost: localhost\r\n\
         If-None-Match: \"b3:0000000000000000\"\r\n\r\n",
    );
    assert_eq!(status, 200);
    assert_eq!(body, b"42");
    assert!(header(&headers, "etag").unwrap().starts_with("\"b3:"));
}

/// `content_id` hashes the repr TYPE as well as the bytes, so the two faces of
/// one resource cannot collide — which is what makes `Vary: Accept` safe
/// rather than merely hopeful. Both faces here even carry different bytes; the
/// point is that the tags move together with the face.
#[test]
fn two_faces_of_one_resource_carry_different_etags() {
    let (_, html, _) =
        roundtrip("GET /urn:hello HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\n\r\n");
    let (_, turtle, _) =
        roundtrip("GET /urn:hello HTTP/1.1\r\nHost: localhost\r\nAccept: text/turtle\r\n\r\n");
    let html_tag = header(&html, "etag").unwrap();
    let turtle_tag = header(&turtle, "etag").unwrap();
    assert_ne!(html_tag, turtle_tag);
    assert_eq!(header(&html, "vary"), Some("Accept"));
    // And the HTML face's own tag does not validate the Turtle face.
    let (status, _, _) = roundtrip(&format!(
        "GET /urn:hello HTTP/1.1\r\nHost: localhost\r\nAccept: text/turtle\r\n\
         If-None-Match: {html_tag}\r\n\r\n"
    ));
    assert_eq!(status, 200);
}

/// The stylesheet the browse shell links is fetched through the `/k/` adapter
/// (`<link href="/k/source urn:repo:style">`) — the route the invisible-change
/// bug actually travelled. It revalidates too.
#[test]
fn the_k_adapter_revalidates_like_the_direct_route() {
    let (status, headers, _) = get("/k/source%20urn:pure");
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "cache-control"), Some("public, no-cache"));
    let etag = header(&headers, "etag").unwrap().to_string();
    let (status, _, body) = roundtrip(&format!(
        "GET /k/source%20urn:pure HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {etag}\r\n\r\n"
    ));
    assert_eq!(status, 304);
    assert!(body.is_empty());
}

#[test]
fn head_matches_get_headers_and_status() {
    for (path, extra) in [
        ("/urn:hello", "Accept: text/turtle\r\n"),
        ("/urn:pure", ""),
        ("/urn:missing", ""),
        ("/meta/urn:hello", ""),
        ("/k/source%20urn:hello", ""),
        ("/sparql?query=SELECT%20*%20WHERE%20%7B%7D", ""),
        ("/browse.css", ""),
    ] {
        let request =
            |method| format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n{extra}\r\n");
        let (get_status, get_headers, get_body) = roundtrip(&request("GET"));
        let (head_status, head_headers, head_body) = roundtrip(&request("HEAD"));
        assert_eq!(head_status, get_status, "{path}");
        assert_eq!(head_headers, get_headers, "{path}: headers");
        assert!(!get_body.is_empty());
        assert!(head_body.is_empty());
    }
}

#[test]
fn conditional_head_matches_conditional_get() {
    let (_, headers, _) = get("/urn:pure");
    let tag = header(&headers, "etag").unwrap();
    let request = |method| {
        format!("{method} /urn:pure HTTP/1.1\r\nHost: localhost\r\nIf-None-Match: {tag}\r\n\r\n")
    };
    let (get_status, get_headers, get_body) = roundtrip(&request("GET"));
    let (head_status, head_headers, head_body) = roundtrip(&request("HEAD"));
    assert_eq!(get_status, 304);
    assert_eq!(head_status, get_status);
    assert_eq!(head_headers, get_headers);
    assert!(get_body.is_empty() && head_body.is_empty());
}

#[test]
fn head_reports_source_status_without_body() {
    let (status, _, body) = roundtrip("HEAD /urn:hello HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(status, 200);
    assert!(body.is_empty());
    let (status, _, body) = roundtrip("HEAD /urn:nowhere HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(status, 404);
    assert!(body.is_empty());
}

#[test]
fn typed_errors_surface_as_statuses() {
    assert_eq!(get("/urn:missing").0, 404);
    assert_eq!(get("/urn:denied").0, 403);
    assert_eq!(get("/urn:asleep").0, 503);
    assert_eq!(get("/urn:never-bound").0, 404);
}

/// `Error::Conflict` is the state refusing the request, and HTTP's name for
/// that is 409 — not the 500 every unmapped variant falls to. The message is
/// the whole point of a conflict (WHAT state refused), so it must reach the
/// body intact, through the real routes rather than `status_of` alone.
#[test]
fn a_conflict_answers_409_with_its_message() {
    let (status, _, body) = get("/urn:taken");
    assert_eq!(status, 409);
    let body = String::from_utf8(body).unwrap();
    assert!(
        body.contains("conflict: 1,1 is taken — X played there"),
        "body was: {body}"
    );

    let form = "body=mine";
    let (status, _, body) = roundtrip(&format!(
        "POST /urn:iki:annotation:taken HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/x-www-form-urlencoded\r\n\
         Content-Length: {}\r\n\r\n{form}",
        form.len()
    ));
    assert_eq!(status, 409);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("1,1 is taken"), "body was: {body}");

    // HEAD carries the status and, as for every HEAD, no body.
    let (status, _, body) = roundtrip("HEAD /urn:taken HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(status, 409);
    assert!(body.is_empty());
}

#[test]
fn post_form_body_maps_to_sink_args() {
    let form = "target=urn%3Arepo%3Ax%3Afile%3Aa.rs&body=nice+line&exact=let%20x";
    let (status, _, body) = roundtrip(&format!(
        "POST /urn:iki:annotation HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/x-www-form-urlencoded\r\n\
         Content-Length: {}\r\n\r\n{form}",
        form.len()
    ));
    assert_eq!(status, 200);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("body=nice line"), "body was: {body}");
    assert!(body.contains("exact=let x"), "body was: {body}");
    assert!(
        body.contains("target=urn:repo:x:file:a.rs"),
        "body was: {body}"
    );
}

#[test]
fn post_raw_body_arrives_as_piped_content() {
    let note = "a raw note";
    let (status, _, body) = roundtrip(&format!(
        "POST /urn:iki:annotation:abc?target=urn:repo:x:file:a.rs HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: text/plain\r\nContent-Length: {}\r\n\r\n{note}",
        note.len()
    ));
    assert_eq!(status, 200);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("content=a raw note"), "body was: {body}");
    assert!(
        body.contains("target=urn:repo:x:file:a.rs"),
        "body was: {body}"
    );
}

/// Both write routes reach `Sink` for the annotation family, bare and slugged.
#[test]
fn the_annotation_family_reaches_the_sink_through_both_routes() {
    let form = "target=urn%3Arepo%3Ax%3Afile%3Aa.rs&body=note&exact=let";
    for path in [
        "/urn:iki:annotation",
        "/urn:iki:annotation:abc",
        "/k/sink%20urn:iki:annotation",
    ] {
        let (status, _, body) = roundtrip(&format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\n\
             Content-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\n\r\n{form}",
            form.len()
        ));
        assert_eq!(status, 200, "for {path}");
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("body=note"), "for {path}, body was: {body}");
    }
}

/// ★ The `urn:iki:` transition window is CLOSED (ledger #861): the legacy
/// `urn:annotation…` spelling is no longer a write route, and is refused at the
/// route gate as any other non-annotation POST is — 405 with `Allow`, before
/// the kernel is asked.
///
/// Why it closed: since the dev server's retirement nothing on the machine
/// binds or aliases `urn:annotation` (gonk binds only `urn:iki:annotation`), so
/// a legacy POST used to pass the gate and 404 at an empty space. This fixture
/// still BINDS the legacy names, deliberately: a refusal here therefore comes
/// from the gate, not from a missing binding (before the fix every one of these
/// answered 200).
#[test]
fn the_legacy_annotation_spelling_is_refused_at_the_route() {
    let form = "target=urn%3Arepo%3Ax%3Afile%3Aa.rs&body=note&exact=let";
    for path in [
        "/urn:annotation",
        "/urn:annotation:abc",
        "/k/sink%20urn:annotation",
    ] {
        let (status, headers, body) = roundtrip(&format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\n\
             Content-Type: application/x-www-form-urlencoded\r\n\
             Content-Length: {}\r\n\r\n{form}",
            form.len()
        ));
        assert_eq!(status, 405, "for {path}");
        let body = String::from_utf8(body).unwrap();
        assert!(!body.contains("body=note"), "for {path}, body was: {body}");
        let allow = if path.starts_with("/k/") {
            ""
        } else {
            "GET, HEAD"
        };
        assert_eq!(header(&headers, "allow"), Some(allow), "for {path}");
    }
}

/// The widening is COLON-ANCHORED under the new root too. `urn:iki:annotationx`
/// is a different resource, and a sloppy `starts_with("urn:iki:annotation")`
/// would have turned it into a write route.
#[test]
fn the_new_root_is_colon_anchored_at_the_route() {
    for path in ["/urn:annotationx", "/urn:iki:annotationx", "/urn:iki:hello"] {
        let (status, headers, _) = roundtrip(&format!(
            "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
        ));
        assert_eq!(status, 405, "for {path}");
        assert_eq!(header(&headers, "allow"), Some("GET, HEAD"), "for {path}");
    }
}

#[test]
fn post_outside_the_annotation_family_is_refused() {
    let (status, headers, _) =
        roundtrip("POST /urn:hello HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n");
    assert_eq!(status, 405);
    assert_eq!(header(&headers, "allow"), Some("GET, HEAD"));
}

#[test]
fn method_policy_is_consistent_over_sockets() {
    for (addr, read_only) in [(server_addr(), false), (readonly_addr(), true)] {
        for (path, allow) in [
            ("/urn:hello", "GET, HEAD"),
            ("/urn:iki:annotation", "GET, HEAD, POST"),
            ("/k/source%20urn:hello", "GET, HEAD"),
            ("/k/sink%20urn:iki:annotation", "POST"),
            ("/sparql", "GET, HEAD, POST"),
            ("/", "GET, HEAD"),
            ("/sparql.js", "GET, HEAD"),
            ("/meta/urn:hello", "GET, HEAD"),
        ] {
            for method in ["PUT", "DELETE", "OPTIONS"] {
                let (status, headers, _) = roundtrip_at(
                    addr,
                    &format!(
                        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
                    ),
                );
                if read_only {
                    assert_eq!(status, 403, "{method} {path}");
                } else {
                    assert_eq!(status, 405, "{method} {path}");
                    assert_eq!(header(&headers, "allow"), Some(allow), "{method} {path}");
                }
            }
        }
        for (method, path, expected_allow) in [
            (
                "GET",
                "/k/sink%20urn:iki:annotation",
                if read_only { "" } else { "POST" },
            ),
            ("GET", "/k/sink%20urn:hello", ""),
        ] {
            let (status, headers, _) = roundtrip_at(
                addr,
                &format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
            );
            assert_eq!(status, 405, "{method} {path}");
            assert_eq!(
                header(&headers, "allow"),
                Some(expected_allow),
                "{method} {path}"
            );
        }
        if !read_only {
            for path in ["/urn:hello", "/", "/sparql.js", "/k/source%20urn:hello"] {
                let (status, headers, _) = roundtrip_at(
                    addr,
                    &format!(
                        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n"
                    ),
                );
                assert_eq!(status, 405, "POST {path}");
                assert_eq!(header(&headers, "allow"), Some("GET, HEAD"), "POST {path}");
            }
        }
    }
}

#[test]
fn unsupported_methods_get_405_with_allow() {
    let (status, headers, _) =
        roundtrip("DELETE /urn:hello HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n");
    assert_eq!(status, 405);
    assert_eq!(header(&headers, "allow"), Some("GET, HEAD"));
}

#[test]
fn the_index_lists_the_catalog() {
    let (status, headers, body) = get("/");
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/html; charset=utf-8")
    );
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("urn:hello"), "index was: {body}");
}

/// The repo section is the scan ∪ the catalog's browse roots: rows the
/// catalog backs (a `urn:repo:{name}:tree` binding) wear the badge, scan-only
/// rows render bare, and a mounted root the scan never saw still appears.
#[test]
fn the_index_badges_catalog_backed_browse_roots() {
    let (_, _, body) = get("/");
    let body = String::from_utf8(body).unwrap();
    assert!(
        body.contains("<li><a href=\"/browse/urn:repo:alpha:tree\"><code>alpha</code></a></li>"),
        "scan-only row grew a badge or vanished; index was: {body}"
    );
    assert!(
        body.contains("<code>beta</code></a> <span class=\"index-badge\">browsable</span>"),
        "mounted scan row is unbadged; index was: {body}"
    );
    assert!(
        body.contains("<code>folio</code></a> <span class=\"index-badge\">browsable</span>"),
        "root outside the scan is missing; index was: {body}"
    );
}

#[test]
fn non_urn_paths_are_not_resolvable() {
    let (status, _, _) = get("/etc/passwd");
    assert_eq!(status, 404);
}

/// A request target that is not a path is refused, never mapped (audit #3460). The face read
/// the IRI as "the target minus its first byte", trusting a leading `/` nobody checked: an
/// empty target or one opening on a multi-byte character panicked the connection's task (no
/// answer at all), and `xurn:hello` resolved `urn:hello`, a name no path spelled.
#[test]
fn a_target_that_is_not_a_path_is_refused() {
    for target in [
        "",
        "urn:hello",
        "xurn:hello",
        "\u{e9}urn:hello",
        "*",
        "http://t/urn:hello",
    ] {
        let response = {
            let mut stream = TcpStream::connect(server_addr()).unwrap();
            stream
                .write_all(format!("GET {target} HTTP/1.1\r\nHost: localhost\r\n\r\n").as_bytes())
                .unwrap();
            let mut response = Vec::new();
            stream.read_to_end(&mut response).unwrap();
            String::from_utf8_lossy(&response).into_owned()
        };
        assert!(
            response.starts_with("HTTP/1.1 400 "),
            "target {target:?}: {response}"
        );
        assert!(
            !response.contains("hello\n") && !response.ends_with("hello"),
            "{response}"
        );
    }
}

/// The face never widens the verb: a GET cannot mutate even a Sink-only
/// endpoint (the annotation echo errors on non-Sink verbs → 500, not 200).
#[test]
fn get_never_sinks() {
    let (status, _, _) = get("/urn:iki:annotation");
    assert_eq!(status, 500);
}

/// The `/k/` host adapter speaks the browse faces' own affordance shape:
/// `hx-get="/k/source <iri> [k=v ...]"` (the browser percent-encodes spaces).
#[test]
fn k_adapter_sources_with_args() {
    let (status, headers, body) = get("/k/source%20urn:hello%20as=text/html%20shout=true");
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/html; charset=utf-8")
    );
    assert!(String::from_utf8(body).unwrap().contains("HELLO"));
}

/// `hx-post="/k/sink urn:iki:annotation"` with form fields — the annotate form.
#[test]
fn k_adapter_sinks_annotation_forms() {
    let form = "target=urn%3Arepo%3Ax%3Afile%3Aa.rs&body=note&exact=let";
    let (status, _, body) = roundtrip(&format!(
        "POST /k/sink%20urn:iki:annotation HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/x-www-form-urlencoded\r\n\
         Content-Length: {}\r\n\r\n{form}",
        form.len()
    ));
    assert_eq!(status, 200);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("body=note"), "body was: {body}");
}

/// The adapter never widens the write surface: sink outside the annotation
/// family refuses, and GET cannot sink at all.
#[test]
fn k_adapter_keeps_the_write_surface() {
    let (status, _, _) = roundtrip(
        "POST /k/sink%20urn:hello HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
    );
    assert_eq!(status, 405);
    let (status, _, _) = get("/k/sink%20urn:iki:annotation");
    assert_eq!(status, 405);
    let (status, _, _) = get("/k/delete%20urn:hello");
    assert_eq!(status, 405);
}

/// `/browse/{uri}` is the htmx shell: it loads htmx and hx-gets the start
/// resource through the adapter.
#[test]
fn browse_shell_hosts_the_faces() {
    let (status, headers, body) = get("/browse/urn:repo:demo:tree");
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/html; charset=utf-8")
    );
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("src=\"/htmx.min.js\""), "shell was: {body}");
    assert!(
        body.contains("hx-get=\"/k/source urn:repo:demo:tree as=text/html\""),
        "shell was: {body}"
    );
    let (status, headers, _) = get("/htmx.min.js");
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/javascript; charset=utf-8")
    );
}

/// Even one-character face controls need a full pointer target (ledger #2919).
/// The browser probe in tests/browser/browse-target-size.cjs checks the rendered
/// dimensions and axe's spacing rule; this pins the served stylesheet in CI.
#[test]
fn browse_buttons_keep_a_minimum_pointer_target() {
    let (status, _, style) = get("/browse.css");
    assert_eq!(status, 200);
    let style = String::from_utf8(style).unwrap();
    assert!(style.contains("min-width:24px;min-height:24px;"));
}

/// The shell shows a refusal where it happened (ledger #676). A refused write
/// stays a typed 4xx, so htmx swaps nothing and the form keeps its input; this
/// handler is what tells the person why. Without it the page did nothing at
/// all on a refusal.
#[test]
fn browse_shell_shows_refusals_where_they_happen() {
    // The shell loads its script and style as files (the page policy allows no inline
    // script or style), so the handler is read where the browser reads it.
    let (_, _, shell) = get("/browse/urn:repo:demo:tree");
    let shell = String::from_utf8(shell).unwrap();
    assert!(
        shell.contains("<script src=\"/shell.js\">"),
        "shell was: {shell}"
    );
    assert!(
        shell.contains("<link rel=\"stylesheet\" href=\"/browse.css\">"),
        "shell was: {shell}"
    );
    let (status, headers, script) = get("/shell.js");
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/javascript; charset=utf-8")
    );
    let (status, headers, style) = get("/browse.css");
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/css; charset=utf-8")
    );
    let body = format!(
        "{}{}",
        String::from_utf8(script).unwrap(),
        String::from_utf8(style).unwrap()
    );
    assert!(body.contains("htmx:responseError"), "shell was: {body}");
    assert!(body.contains("htmx:sendError"), "shell was: {body}");
    // The note's class is styled, and its text is announced to assistive technology
    // through the shell's standing status region (ledger #1645; pinned in
    // `the_shell_announces_refusals_through_a_standing_region`).
    assert!(body.contains(".affordance-error{"), "shell was: {body}");
    assert!(body.contains("announce(text)"), "shell was: {body}");
    // The refusal text is written as TEXT, never parsed as markup.
    assert!(body.contains(".textContent="), "shell was: {body}");
    assert!(!body.contains(".innerHTML="), "shell was: {body}");
}

// ---------------------------------------------------------------------------
// The /meta/ route: Verb::Meta at the edge (ledger #222).
// ---------------------------------------------------------------------------

/// `GET /meta/{iri}` asks the endpoint for its own contract — `Verb::Meta`, not
/// `Source`: the answer is the description, in canonical Turtle by default.
#[test]
fn meta_route_answers_the_contract_not_the_data() {
    let (status, headers, body) = get("/meta/urn:hello");
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/turtle; charset=utf-8")
    );
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("hello"), "meta was: {body}");
    assert_ne!(body, "hello", "a Source answer, not the contract");
    // A description is cacheable, so it revalidates like any cacheable answer.
    assert_eq!(header(&headers, "cache-control"), Some("public, no-cache"));
    assert!(header(&headers, "etag").is_some());
}

/// The faces negotiate: `Accept: application/json` is the JSON contract an
/// engine routes by; a browser's `text/html` gets the renderer's text face
/// (no renderer emits HTML, and canonical Turtle would download); an explicit
/// `?as=` wins over `Accept`.
#[test]
fn meta_route_negotiates_its_faces() {
    let (status, headers, body) = roundtrip(
        "GET /meta/urn:hello HTTP/1.1\r\nHost: localhost\r\nAccept: application/json\r\n\r\n",
    );
    assert_eq!(status, 200);
    assert_eq!(header(&headers, "content-type"), Some("application/json"));
    let body = String::from_utf8(body).unwrap();
    assert!(body.trim_start().starts_with('{'), "meta was: {body}");
    assert!(body.contains("\"hello\""), "meta was: {body}");

    let (status, headers, _) = roundtrip(
        "GET /meta/urn:hello HTTP/1.1\r\nHost: localhost\r\n\
         Accept: text/html,application/xhtml+xml,*/*;q=0.8\r\n\r\n",
    );
    assert_eq!(status, 200);
    // The renderer's own spelling: a type that already carries its charset is
    // projected as the renderer wrote it (`serve::content_type`).
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/plain;charset=utf-8")
    );

    let (_, headers, _) = roundtrip(
        "GET /meta/urn:hello?as=text/turtle HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\n\r\n",
    );
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/turtle; charset=utf-8")
    );
}

/// Nothing bound answers 404, a non-IRI 404s like the direct route, and the
/// route is read-only: GET only, on every bind.
#[test]
fn meta_route_is_read_only_and_types_its_errors() {
    assert_eq!(get("/meta/urn:nonesuch").0, 404);
    assert_eq!(get("/meta/not-an-iri").0, 404);
    let (status, headers, _) = roundtrip(
        "POST /meta/urn:iki:annotation HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
    );
    assert_eq!(status, 405);
    assert_eq!(header(&headers, "allow"), Some("GET, HEAD"));
    // Off loopback the read surface includes it.
    let (status, _, body) = roundtrip_at(
        readonly_addr(),
        "GET /meta/urn:hello HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(status, 200);
    assert!(String::from_utf8(body).unwrap().contains("hello"));
}

// ---------------------------------------------------------------------------
// The /sparql face.
// ---------------------------------------------------------------------------

/// A protocol client (curl, another tool) with no Accept opinion gets the
/// endpoint's default face: sparql-results+json, routed by query form.
#[test]
fn sparql_get_executes_with_the_default_json_face() {
    let query = ikigai_fn::html::url_segment("SELECT ?s WHERE { ?s ?p ?o }");
    let (status, headers, body) = get(&format!("/sparql?query={query}"));
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("application/sparql-results+json")
    );
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("\"form\":\"select\""), "body was: {body}");
}

/// `graph=` narrows the dataset (ledger #851): the face forwards it to
/// `urn:sparql:{form}`, and a REPEATED `graph=` (the SPARQL protocol's own
/// repeatable spelling) arrives as the one whitespace-separated set the
/// endpoint takes. The engine keeps only the last of a repeated named
/// argument, so forwarding them one by one would have narrowed to the last
/// graph and said nothing. Before the fix the face dropped `graph=` entirely
/// and every query read the whole default dataset.
#[test]
fn sparql_forwards_graph_and_joins_repeats() {
    let query = ikigai_fn::html::url_segment("SELECT ?s WHERE { ?s ?p ?o }");
    // No graph named: nothing forwarded, the endpoint's default dataset.
    let (_, _, body) = get(&format!("/sparql?query={query}"));
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("\"graph\":\"<absent>\""), "body was: {body}");
    // One graph.
    let (status, _, body) = get(&format!("/sparql?query={query}&graph=urn:g:a"));
    assert_eq!(status, 200);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("\"graph\":\"urn:g:a\""), "body was: {body}");
    // Repeated: one set, in order.
    let (_, _, body) = get(&format!(
        "/sparql?graph=urn:g:a&query={query}&graph=urn:g:b"
    ));
    let body = String::from_utf8(body).unwrap();
    assert!(
        body.contains("\"graph\":\"urn:g:a urn:g:b\""),
        "body was: {body}"
    );
    // A POSTed form carries repeats too, and its fields replace the URL's.
    let form = format!("query={query}&graph=urn:g:c&graph=urn:g:d");
    let (status, _, body) = roundtrip(&format!(
        "POST /sparql?graph=urn:g:url HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/x-www-form-urlencoded\r\n\
         Content-Length: {}\r\n\r\n{form}",
        form.len()
    ));
    assert_eq!(status, 200);
    let body = String::from_utf8(body).unwrap();
    assert!(
        body.contains("\"graph\":\"urn:g:c urn:g:d\""),
        "body was: {body}"
    );
    // A raw POST body is the query; `graph=` rides the URL.
    let raw = "SELECT ?s WHERE { ?s ?p ?o }";
    let (_, _, body) = roundtrip(&format!(
        "POST /sparql?graph=urn:g:e HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/sparql-query\r\nContent-Length: {}\r\n\r\n{raw}",
        raw.len()
    ));
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("\"graph\":\"urn:g:e\""), "body was: {body}");
}

/// The editor page narrows too, and keeps the narrowing for the next Run and
/// for its raw-result links, so a browser never silently widens a query.
#[test]
fn sparql_editor_page_keeps_the_graph() {
    let query = ikigai_fn::html::url_segment("SELECT ?s WHERE { ?s ?p ?o }");
    let (status, _, body) = roundtrip(&format!(
        "GET /sparql?query={query}&graph=urn:g:a&graph=urn:g:b HTTP/1.1\r\nHost: localhost\r\n\
         Accept: text/html\r\n\r\n"
    ));
    assert_eq!(status, 200);
    let body = String::from_utf8(body).unwrap();
    assert!(
        body.contains("<input type=\"hidden\" name=\"graph\" value=\"urn:g:a\">"),
        "page was: {body}"
    );
    assert!(
        body.contains("<input type=\"hidden\" name=\"graph\" value=\"urn:g:b\">"),
        "page was: {body}"
    );
    assert!(
        body.contains("&amp;graph=urn%3Ag%3Aa&amp;graph=urn%3Ag%3Ab"),
        "page was: {body}"
    );
}

/// `Accept: text/csv` becomes `as=text/csv` on the endpoint; ASK routes to
/// `urn:sparql:ask`; CONSTRUCT comes back as Turtle.
#[test]
fn sparql_conneg_selects_faces_and_forms_route() {
    let query = ikigai_fn::html::url_segment("ASK { ?s ?p ?o }");
    let (status, headers, body) = roundtrip(&format!(
        "GET /sparql?query={query} HTTP/1.1\r\nHost: localhost\r\nAccept: text/csv\r\n\r\n"
    ));
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/csv; charset=utf-8")
    );
    assert_eq!(body, b"true");

    let query = ikigai_fn::html::url_segment("CONSTRUCT { ?s ?p ?o } WHERE { ?s ?p ?o }");
    let (status, headers, body) = get(&format!("/sparql?query={query}"));
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/turtle; charset=utf-8")
    );
    assert!(String::from_utf8(body).unwrap().contains("construct"));
}

/// An explicit `?as=` wins even over a browser Accept — the editor page's own
/// raw-face links depend on this.
#[test]
fn sparql_explicit_as_wins_over_accept() {
    let query = ikigai_fn::html::url_segment("SELECT ?s WHERE { ?s ?p ?o }");
    let (status, headers, _) = roundtrip(&format!(
        "GET /sparql?query={query}&as=text/csv HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\n\r\n"
    ));
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/csv; charset=utf-8")
    );
}

/// POST carries a long query: raw body (`application/sparql-query`) and form
/// body (`query=` field) both execute — as Source, never widening the write
/// surface.
#[test]
fn sparql_post_bodies_carry_the_query() {
    let query = "SELECT ?s WHERE { ?s ?p ?o }";
    let (status, headers, _) = roundtrip(&format!(
        "POST /sparql HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/sparql-query\r\nContent-Length: {}\r\n\r\n{query}",
        query.len()
    ));
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("application/sparql-results+json")
    );

    let form = format!("query={}", ikigai_fn::html::url_segment(query));
    let (status, _, body) = roundtrip(&format!(
        "POST /sparql HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n\r\n{form}",
        form.len()
    ));
    assert_eq!(status, 200);
    assert!(String::from_utf8(body).unwrap().contains("select"));
}

/// Update forms are refused at the face, loudly, before the kernel sees them.
#[test]
fn sparql_update_forms_are_refused() {
    for update in [
        "INSERT DATA { <urn:x> <urn:p> 1 }",
        "DELETE WHERE { ?s ?p ?o }",
    ] {
        let query = ikigai_fn::html::url_segment(update);
        let (status, _, body) = get(&format!("/sparql?query={query}"));
        assert_eq!(status, 400);
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("read-only"), "body was: {body}");
    }
    // No query at all (non-HTML client) is a 400, not an empty editor.
    let (status, _, _) = get("/sparql?x=1");
    assert_eq!(status, 400);
}

/// A browser gets the editor page: the query prefilled BYTE-EXACTLY in the
/// textarea, results rendered as a table below, and every sample in the
/// sidebar with a click-to-fill link whose href round-trips byte-exactly.
#[test]
fn sparql_editor_page_prefills_and_renders_results() {
    let query = "SELECT ?s WHERE { ?s ?p ?o } # <tag> & \"quotes\"";
    let encoded = ikigai_fn::html::url_segment(query);
    let (status, headers, body) = roundtrip(&format!(
        "GET /sparql?query={encoded} HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\n\r\n"
    ));
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("text/html; charset=utf-8")
    );
    let body = String::from_utf8(body).unwrap();
    // The prefill is the html-escape of the exact query text.
    let escaped = query
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;");
    assert!(body.contains(&escaped), "page was: {body}");
    // Results: the stub's TSV row became a table with a linked urn: IRI and
    // an unescaped literal.
    assert!(body.contains("<th>s</th><th>note</th>"), "page was: {body}");
    assert!(
        body.contains("<a href=\"/urn:x:1\"><code>urn:x:1</code></a>"),
        "page was: {body}"
    );
    assert!(body.contains("hi\nthere"), "page was: {body}");
    // Sidebar: all eight samples, each with a byte-exact click-to-fill href.
    for sample in ikigai_web_server::sparql::samples() {
        assert!(body.contains(sample.title), "missing: {}", sample.title);
        let href = format!(
            "/sparql?query={}",
            ikigai_fn::html::url_segment(&sample.query())
        );
        assert!(body.contains(&href), "missing href for: {}", sample.title);
    }
    // The editor is same-origin: no external URL anywhere in the page.
    assert!(!body.contains("https://cdn"), "page was: {body}");
    assert!(!body.contains("http://cdn"), "page was: {body}");
}

/// An empty editor (no query yet) and a query error both render the page —
/// the editor is the html face's 200 even when the query is wrong.
#[test]
fn sparql_editor_page_handles_empty_and_bad_queries() {
    let (status, _, body) =
        roundtrip("GET /sparql HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\n\r\n");
    assert_eq!(status, 200);
    assert!(String::from_utf8(body).unwrap().contains("<textarea"));

    let query = ikigai_fn::html::url_segment("DROP GRAPH <urn:g>");
    let (status, _, body) = roundtrip(&format!(
        "GET /sparql?query={query} HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\n\r\n"
    ));
    assert_eq!(status, 200);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("read-only"), "page was: {body}");
}

/// The face's method surface is GET and POST only.
#[test]
fn sparql_rejects_other_methods() {
    let (status, headers, _) =
        roundtrip("DELETE /sparql HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n");
    assert_eq!(status, 405);
    assert_eq!(header(&headers, "allow"), Some("GET, HEAD, POST"));
}

// ---------------------------------------------------------------------------
// The read-only posture (non-loopback bind).
// ---------------------------------------------------------------------------

/// Off loopback the write surface is GONE: both spellings of the annotation
/// sink refuse with 403 and a one-line reason, and so does every other
/// non-GET/HEAD method — before any route dispatch.
#[test]
fn readonly_bind_disables_the_write_surface() {
    let addr = readonly_addr();
    let form = "target=urn%3Arepo%3Ax%3Afile%3Aa.rs&body=note&exact=let";
    for path in [
        "/urn:iki:annotation",
        "/k/sink%20urn:iki:annotation",
        "/urn:annotation",
        "/k/sink%20urn:annotation",
    ] {
        let (status, headers, body) = roundtrip_at(
            addr,
            &format!(
                "POST {path} HTTP/1.1\r\nHost: localhost\r\n\
                 Content-Type: application/x-www-form-urlencoded\r\n\
                 Content-Length: {}\r\n\r\n{form}",
                form.len()
            ),
        );
        assert_eq!(status, 403, "for {path}");
        let allow = if path.starts_with("/k/") {
            ""
        } else {
            "GET, HEAD"
        };
        assert_eq!(header(&headers, "allow"), Some(allow));
        let body = String::from_utf8(body).unwrap();
        assert!(body.contains("read-only"), "body was: {body}");
        assert!(body.contains("loopback"), "body was: {body}");
    }
    // Other methods refuse at the same gate.
    let (status, _, _) = roundtrip_at(
        addr,
        "DELETE /urn:hello HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\n\r\n",
    );
    assert_eq!(status, 403);
}

/// The read surface survives untouched: GET (with conneg), HEAD, the /k/
/// adapter's source, and /sparql — including its POST spelling, which carries
/// a QUERY, not a write.
#[test]
fn readonly_bind_still_reads() {
    let addr = readonly_addr();
    let (status, _, body) =
        roundtrip_at(addr, "GET /urn:hello HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(status, 200);
    assert_eq!(body, b"hello");
    let (status, _, body) =
        roundtrip_at(addr, "HEAD /urn:hello HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert_eq!(status, 200);
    assert!(body.is_empty());
    let (status, _, _) = roundtrip_at(
        addr,
        "GET /k/source%20urn:hello%20as=text/html HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(status, 200);
    let query = "SELECT ?s WHERE { ?s ?p ?o }";
    let (status, headers, _) = roundtrip_at(
        addr,
        &format!(
            "POST /sparql HTTP/1.1\r\nHost: localhost\r\n\
             Content-Type: application/sparql-query\r\nContent-Length: {}\r\n\r\n{query}",
            query.len()
        ),
    );
    assert_eq!(status, 200);
    assert_eq!(
        header(&headers, "content-type"),
        Some("application/sparql-results+json")
    );
    // /sparql stays read-only by its own construction: update forms refuse.
    let update = ikigai_fn::html::url_segment("INSERT DATA { <urn:x> <urn:p> 1 }");
    let (status, _, _) = roundtrip_at(
        addr,
        &format!("GET /sparql?query={update} HTTP/1.1\r\nHost: localhost\r\n\r\n"),
    );
    assert_eq!(status, 400);
}

/// The shell page stops OFFERING the annotate form off loopback (the faces'
/// markup comes from the mounted peer unchanged — the shell hides the class),
/// and on loopback stays byte-identical to what it always served.
#[test]
fn readonly_shell_hides_the_annotate_form_loopback_does_not() {
    // The rule lives in the shell's style sheet (no inline style under the page policy) and
    // applies only under a `readonly` body, which only the read-only posture writes.
    const HIDE: &str = ".readonly .browse-annotate{display:none}";
    const READONLY: &str = "<body class=\"readonly\">";
    let (_, _, style) = roundtrip_at(
        readonly_addr(),
        "GET /browse.css HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert!(String::from_utf8(style).unwrap().contains(HIDE));
    let (status, _, body) = roundtrip_at(
        readonly_addr(),
        "GET /browse/urn:repo:demo:tree HTTP/1.1\r\nHost: localhost\r\n\r\n",
    );
    assert_eq!(status, 200);
    assert!(
        String::from_utf8(body).unwrap().contains(READONLY),
        "read-only shell must hide the annotate form"
    );
    let (_, _, body) = get("/browse/urn:repo:demo:tree");
    let body = String::from_utf8(body).unwrap();
    assert!(
        !body.contains(READONLY) && body.contains("<body>"),
        "loopback shell must not hide the annotate form: {body}"
    );
}

/// Belt and braces for the test fixtures themselves: the kernel resolves the
/// annotation sink directly too.
#[test]
fn fixture_sanity_direct_issue() {
    let kernel = test_kernel();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let repr = runtime
        .block_on(
            kernel.issue(
                Request::new(Verb::Sink, Iri::parse("urn:annotation").unwrap())
                    .with_arg("body", ArgRef::Inline(b"x".to_vec()))
                    .with_arg("exact", ArgRef::Inline(b"y".to_vec()))
                    .with_arg("target", ArgRef::Inline(b"z".to_vec())),
                &Capability::root(),
            ),
        )
        .unwrap();
    assert!(String::from_utf8(repr.bytes).unwrap().contains("body=x"));
}

// ---------------------------------------------------------------------------
// Accessibility of the three pages (ledger #1645). These pin the markup; the
// scripted behavior (focus, history, announcements) is checked in a browser,
// and the pull request that added these says how.
// ---------------------------------------------------------------------------

fn editor_html() -> String {
    let (_, _, body) =
        roundtrip("GET /sparql HTTP/1.1\r\nHost: localhost\r\nAccept: text/html\r\n\r\n");
    String::from_utf8(body).unwrap()
}

fn text(path: &str) -> String {
    String::from_utf8(get(path).2).unwrap()
}

/// SC 3.1.1: every page this server writes names its language.
#[test]
fn every_page_names_its_language() {
    for (page, body) in [
        ("index", text("/")),
        ("editor", editor_html()),
        ("shell", text("/browse/urn:repo:demo:tree")),
    ] {
        assert!(
            body.starts_with("<!doctype html><html lang=\"en\">"),
            "{page}: {body}"
        );
    }
}

/// SC 1.3.1, 4.1.2: the query field has a visible label, and its run shortcut is
/// described in words for the platform rather than as Mac symbols everywhere. The
/// hint stays hidden until the script that makes the shortcut work has run.
#[test]
fn the_query_field_is_labeled_and_its_shortcut_described() {
    let body = editor_html();
    assert!(body.contains("<label for=\"q\">"), "page was: {body}");
    assert!(!body.contains("\u{2318}\u{23ce}"), "page was: {body}");
    assert!(
        body.contains("aria-keyshortcuts=\"Control+Enter Meta+Enter\""),
        "page was: {body}"
    );
    assert!(
        body.contains("<span class=\"hint\" id=\"hint\" hidden>"),
        "page was: {body}"
    );
    let script = text("/sparql.js");
    assert!(script.contains("Ctrl+Enter"), "script was: {script}");
    assert!(script.contains("Command+Return"), "script was: {script}");
}

/// SC 1.4.10 and landmarks: the index fits a phone (a viewport, and long scopes
/// that wrap instead of scrolling the page sideways) and keeps its content in
/// `<main>`.
#[test]
fn the_index_reflows_and_has_a_main_landmark() {
    let body = text("/");
    assert!(
        body.contains("<meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">"),
        "index was: {body}"
    );
    assert!(
        body.contains("<main class=\"index\"><h1>ikigai</h1>"),
        "index was: {body}"
    );
    assert!(body.contains("</main></body>"), "index was: {body}");
    assert!(
        text("/browse.css").contains(".index code{overflow-wrap:anywhere}"),
        "a long scope still overflows"
    );
}

/// SC 2.4.2, 2.4.3 and the shell's heading: the shell names the resource in an `h1`
/// that the script focuses after each view it loads, and the script moves the title
/// and the URL with the view (Back returns to the view before).
#[test]
fn the_shell_has_a_heading_and_keeps_place_across_views() {
    let body = text("/browse/urn:repo:demo:tree");
    assert!(
        body.contains("<main><h1 id=\"browse-title\" tabindex=\"-1\">urn:repo:demo:tree</h1>"),
        "shell was: {body}"
    );
    assert!(
        body.contains("<div id=\"browse\" hx-get=\"/k/source urn:repo:demo:tree as=text/html\""),
        "shell was: {body}"
    );
    let script = text("/shell.js");
    for needle in ["pushState", "popstate", ".focus(", "document.title="] {
        assert!(script.contains(needle), "no `{needle}` in: {script}");
    }
}

/// A view's arguments travel in the shell's URL, so a reload or Back opens the same
/// view (the history half of ledger #1645). Only plain names and values pass: a
/// value with a space would split the `/k/` command, and is refused.
#[test]
fn the_shell_forwards_a_views_arguments() {
    let body = text("/browse/urn:repo:demo:prs?state=all&as=text/plain");
    assert!(
        body.contains("hx-get=\"/k/source urn:repo:demo:prs as=text/html state=all\""),
        "shell was: {body}"
    );
    let (status, _, body) = get("/browse/urn:repo:demo:prs?state=a%20b");
    assert_eq!(status, 400, "{}", String::from_utf8_lossy(&body));
    let (status, _, _) = get("/browse/urn:repo:demo:prs?State=all");
    assert_eq!(status, 400);
}

/// SC 4.1.3: a refusal is announced through a status region that is in the page
/// from the start (one inserted already filled may not be announced), and the
/// visible note beside the control is not a second live region.
#[test]
fn the_shell_announces_refusals_through_a_standing_region() {
    let body = text("/browse/urn:repo:demo:tree");
    assert!(
        body.contains(
            "<div id=\"browse-announce\" class=\"visually-hidden\" role=\"status\"></div>"
        ),
        "shell was: {body}"
    );
    let script = text("/shell.js");
    assert!(
        !script.contains("setAttribute('role'"),
        "script was: {script}"
    );
    assert!(
        script.contains("getElementById('browse-announce')"),
        "script was: {script}"
    );
}

#[test]
fn gone_answers_410_on_get_and_head() {
    for method in ["GET", "HEAD"] {
        let (status, _, body) = roundtrip(&format!(
            "{method} /urn:gone HTTP/1.1\r\nHost: localhost\r\n\r\n"
        ));
        assert_eq!(status, 410, "{method}");
        if method == "HEAD" {
            assert!(body.is_empty());
        }
    }
}

#[test]
fn typed_redirect_answers_its_status_and_uri_location() {
    for code in [301, 302, 303, 307, 308] {
        for path in [
            format!("/urn:redirect?status={code}"),
            format!("/k/source%20urn:redirect%20status={code}"),
        ] {
            let (status, headers, body) = get(&path);
            assert_eq!(status, code, "{path}");
            assert_eq!(
                header(&headers, "location"),
                Some("https://example.org/caf%C3%A9?q=hello%20world")
            );
            assert_eq!(
                header(&headers, "content-type"),
                Some("text/plain; charset=utf-8")
            );
            assert!(String::from_utf8(body)
                .unwrap()
                .contains("https://example.org/café?q=hello%20world"));
        }
    }
}

/// RFC 9110 §9.3.2: a server MUST NOT send content in a response to HEAD.
/// All routes, including refusals, must hold to the same framing.
#[test]
fn head_never_carries_a_body_on_any_route() {
    for path in [
        "/",
        "/browse/urn:hello",
        "/browse.css",
        "/htmx.min.js",
        "/sparql",
        "/meta/urn:hello",
        "/k/source%20urn:hello",
        "/nowhere",
    ] {
        let (status, _, body) =
            roundtrip(&format!("HEAD {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"));
        assert!(
            body.is_empty(),
            "HEAD {path} answered {status} with a {}-byte body",
            body.len()
        );
    }
}

/// The answers the probes in [`every_route_answers_as_recorded`] cover today, status and headers,
/// one line each (ledger #4224). The door this server writes is its own, not the `ikigai-web`
/// library's (README, "Request handling: where this door differs from the library's"), and this
/// table is what pins that: a change to any answer below, the library's door adopted or not,
/// fails here and is listed in the CHANGELOG. It covers each route this server has, on loopback,
/// plus a few requests to the non-loopback (read-only) fixture; it is not every method on every
/// route.
///
/// Each line is `[fixture] METHOD target [request headers] => status | response headers`, the
/// headers lowercased, sorted and joined by `; `. The security headers every answer carries are
/// shown on the first line only (see [`DOOR_HEADERS`]), except `Content-Security-Policy`, which
/// differs by route and is shown on every line, shortened to `page` (this server's own page
/// policy) or `sandbox` (the relayed policy, the page policy plus `sandbox`). `Content-Length`
/// is shown for HEAD only, where it says what a GET's body would be, as `nonzero` unless it is
/// `0`. The body, the ETag's value and a nonzero length's value are not pinned: whether a
/// validator is sent, and whether a length is zero, are.
///
/// The request-intake probes record the refusals of a body this server cannot read (ledger
/// #5228): a chunked body is `411`, `Transfer-Encoding` beside `Content-Length` and an
/// unreadable or differing `Content-Length` are `400`. The library's intake (hyper) would read
/// the chunked body.
///
/// The probes past the routes stand for the library behaviors the README names. Some would get
/// the SAME answer from the library's door at 0.8.1, so they show this server's behavior, not a
/// difference: `Accept: image/png` on `/urn:hello` (the library refuses with 406 only when the
/// resource declares its faces, and this fixture declares none), `If-Match` on a GET (the library
/// checks `If-Match` on writes only), the cross-origin read (the library sends no CORS headers
/// by default either) and `Range` on a small body (the library serves 206 only for a seekable
/// streamed body with a known length and a strong tag). The probes that DO differ: the q-value
/// `Accept` (the library would pick Turtle), `If-Match` on an annotation POST (here it is
/// ignored and the write goes through; with this fixture the library would answer 500, not 412,
/// because the fixture's annotation Source fails with an endpoint error, and an annotation
/// endpoint that can be read would give 412), OPTIONS on a resource (the
/// library answers it), and the browser's failed lookup (the library would answer an HTML page).
#[test]
fn every_route_answers_as_recorded() {
    const LOOP: bool = false;
    const LAN: bool = true;
    let probes: &[(bool, &str, &str, &str)] = &[
        (LOOP, "GET", "/", ""),
        (LOOP, "HEAD", "/", ""),
        (LOOP, "OPTIONS", "/", ""),
        (LOOP, "GET", "/htmx.min.js", ""),
        (LOOP, "GET", "/browse.css", ""),
        (LOOP, "GET", "/shell.js", ""),
        (LOOP, "GET", "/sparql.css", ""),
        (LOOP, "GET", "/sparql.js", ""),
        (LOOP, "DELETE", "/sparql.js", ""),
        (LOOP, "GET", "/sparql", "Accept: text/html\r\n"),
        (LOOP, "GET", "/sparql?query=SELECT%20*%20WHERE%20%7B%7D", ""),
        (
            LOOP,
            "GET",
            "/sparql?query=nonsense",
            "Accept: text/html\r\n",
        ),
        (LOOP, "GET", "/sparql?query=nonsense", ""),
        (
            LOOP,
            "POST",
            "/sparql",
            "Content-Type: application/sparql-query\r\nContent-Length: 17\r\n\r\nSELECT * WHERE {}",
        ),
        (LOOP, "OPTIONS", "/sparql", ""),
        (LOOP, "GET", "/browse/urn:hello", ""),
        (LOOP, "GET", "/meta/urn:hello", ""),
        (LOOP, "OPTIONS", "/meta/urn:hello", ""),
        (LOOP, "GET", "/k/source%20urn:hello", ""),
        (
            LOOP,
            "POST",
            "/k/sink%20urn:iki:annotation",
            "Content-Length: 0\r\n",
        ),
        (LOOP, "OPTIONS", "/k/source%20urn:hello", ""),
        (LOOP, "GET", "/urn:hello", ""),
        (LOOP, "HEAD", "/urn:hello", ""),
        (LOOP, "GET", "/urn:pure", ""),
        (LOOP, "HEAD", "/urn:pure", ""),
        (LOOP, "GET", "/urn:hello", "Accept: text/html\r\n"),
        (LOOP, "GET", "/urn:hello?as=text/turtle", ""),
        (LOOP, "GET", "/urn:missing", ""),
        (LOOP, "GET", "/urn:gone", ""),
        (LOOP, "GET", "/urn:denied", ""),
        (LOOP, "GET", "/urn:asleep", ""),
        (LOOP, "GET", "/urn:taken", ""),
        (LOOP, "GET", "/urn:redirect", ""),
        (LOOP, "GET", "/not-an-iri", ""),
        (LOOP, "GET", "/http:example", ""),
        (LOOP, "POST", "/urn:hello", "Content-Length: 0\r\n"),
        (LOOP, "POST", "/urn:iki:annotation", "Content-Length: 0\r\n"),
        (LOOP, "PUT", "/urn:hello", "Content-Length: 0\r\n"),
        (LOOP, "DELETE", "/urn:hello", ""),
        (LOOP, "GET", "/urn:hello", "Host: evil.example\r\n"),
        (
            LOOP,
            "POST",
            "/urn:iki:annotation",
            "Transfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n",
        ),
        (
            LOOP,
            "POST",
            "/sparql",
            "Content-Type: application/sparql-query\r\nTransfer-Encoding: chunked\r\n\r\n6\r\nASK {}\r\n0\r\n\r\n",
        ),
        (
            LOOP,
            "POST",
            "/urn:iki:annotation",
            "Content-Length: 2\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\n\r\n",
        ),
        (
            LOOP,
            "POST",
            "/urn:iki:annotation",
            "Content-Length: abc\r\n\r\nhi",
        ),
        (
            LOOP,
            "POST",
            "/urn:iki:annotation",
            "Content-Length: 2\r\nContent-Length: 3\r\n\r\nhi",
        ),
        // The library's behaviors, one probe each (see the doc comment for which differ).
        (
            LOOP,
            "GET",
            "/urn:hello",
            "Accept: text/html;q=0.1, text/turtle;q=0.9\r\n",
        ),
        (LOOP, "GET", "/urn:hello", "Accept: image/png\r\n"),
        (LOOP, "GET", "/urn:hello", "If-Match: \"nope\"\r\n"),
        (
            LOOP,
            "POST",
            "/urn:iki:annotation:abc",
            "If-Match: \"nope\"\r\nContent-Length: 0\r\n",
        ),
        (LOOP, "OPTIONS", "/urn:hello", ""),
        (
            LOOP,
            "GET",
            "/urn:hello",
            "Origin: https://other.example\r\n",
        ),
        (LOOP, "GET", "/urn:hello", "Range: bytes=0-1\r\n"),
        (LOOP, "GET", "/urn:missing", "Accept: text/html\r\n"),
        // The non-loopback bind: read-only under a ceiling.
        (LAN, "GET", "/urn:hello", ""),
        (LAN, "POST", "/urn:iki:annotation", "Content-Length: 0\r\n"),
        (LAN, "OPTIONS", "/urn:hello", ""),
        (LAN, "OPTIONS", "/", ""),
    ];
    let page = ikigai_web::HTML_DOOR_CSP.to_string();
    let sandbox = ikigai_web_server::serve::relayed_csp();
    let mut seen = Vec::new();
    for (lan, method, target, extra) in probes {
        let host = if extra.starts_with("Host:") {
            ""
        } else {
            "Host: localhost\r\n"
        };
        // A probe with a body carries it after its own blank line; the rest end the head here.
        let request = if extra.contains("\r\n\r\n") {
            format!("{method} {target} HTTP/1.1\r\n{host}Connection: close\r\n{extra}")
        } else {
            format!("{method} {target} HTTP/1.1\r\n{host}{extra}Connection: close\r\n\r\n")
        };
        let addr = if *lan { readonly_addr() } else { server_addr() };
        let (status, headers, _) = roundtrip_at(addr, &request);
        let mut shown: Vec<String> = headers
            .iter()
            .filter(|(k, _)| {
                k == "content-security-policy"
                    || (k == "content-length" && *method == "HEAD")
                    || !DOOR_HEADERS.contains(&k.as_str())
                    || seen.is_empty()
            })
            .filter(|(k, _)| k != "content-length" || *method == "HEAD")
            .map(|(k, v)| match k.as_str() {
                // A content hash: present or not is the answer, the value is the bytes'.
                "etag" => format!("{k}: \"b3:…\""),
                // A page's length moves with any edit to it: nonzero is the answer, the value
                // is the page's. A zero length (HEAD on `/{iri}`, a known defect) is kept.
                "content-length" if v != "0" => format!("{k}: nonzero"),
                "content-security-policy" if *v == page => format!("{k}: page"),
                "content-security-policy" if *v == sandbox => format!("{k}: sandbox"),
                _ => format!("{k}: {v}"),
            })
            .collect();
        shown.sort();
        let head = extra.split("\r\n\r\n").next().unwrap_or("");
        let request_headers = head.trim_end().replace("\r\n", ", ");
        let fixture = if *lan { "lan" } else { "loop" };
        seen.push(format!(
            "[{fixture}] {method} {target} [{request_headers}] => {status} | {}",
            shown.join("; ")
        ));
    }
    let got = seen.join("\n");
    assert_eq!(got, RECORDED.trim(), "\n--- got ---\n{got}\n");
}

/// The headers every answer carries, shown on the first recorded line only
/// (`Content-Security-Policy` excepted, see above).
const DOOR_HEADERS: &[&str] = &[
    "content-security-policy",
    "x-content-type-options",
    "referrer-policy",
    "cross-origin-opener-policy",
    "content-length",
    "connection",
];

const RECORDED: &str = r#"
[loop] GET / [] => 200 | cache-control: no-store; connection: close; content-security-policy: page; content-type: text/html; charset=utf-8; cross-origin-opener-policy: same-origin; referrer-policy: no-referrer; x-content-type-options: nosniff
[loop] HEAD / [] => 200 | cache-control: no-store; content-length: nonzero; content-security-policy: page; content-type: text/html; charset=utf-8
[loop] OPTIONS / [] => 405 | allow: GET, HEAD; cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /htmx.min.js [] => 200 | cache-control: public, max-age=86400; content-security-policy: sandbox; content-type: text/javascript; charset=utf-8
[loop] GET /browse.css [] => 200 | cache-control: public, no-cache; content-security-policy: sandbox; content-type: text/css; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] GET /shell.js [] => 200 | cache-control: public, no-cache; content-security-policy: sandbox; content-type: text/javascript; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] GET /sparql.css [] => 200 | cache-control: public, no-cache; content-security-policy: sandbox; content-type: text/css; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] GET /sparql.js [] => 200 | cache-control: public, no-cache; content-security-policy: sandbox; content-type: text/javascript; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] DELETE /sparql.js [] => 405 | allow: GET, HEAD; cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /sparql [Accept: text/html] => 200 | cache-control: no-store; content-security-policy: page; content-type: text/html; charset=utf-8
[loop] GET /sparql?query=SELECT%20*%20WHERE%20%7B%7D [] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: application/sparql-results+json; etag: "b3:…"; vary: Accept
[loop] GET /sparql?query=nonsense [Accept: text/html] => 200 | cache-control: no-store; content-security-policy: page; content-type: text/html; charset=utf-8
[loop] GET /sparql?query=nonsense [] => 400 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] POST /sparql [Content-Type: application/sparql-query, Content-Length: 17] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: application/sparql-results+json; etag: "b3:…"; vary: Accept
[loop] OPTIONS /sparql [] => 405 | allow: GET, HEAD, POST; cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /browse/urn:hello [] => 200 | cache-control: no-store; content-security-policy: page; content-type: text/html; charset=utf-8
[loop] GET /meta/urn:hello [] => 200 | cache-control: public, no-cache; content-security-policy: sandbox; content-type: text/turtle; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] OPTIONS /meta/urn:hello [] => 405 | allow: GET, HEAD; cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /k/source%20urn:hello [] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] POST /k/sink%20urn:iki:annotation [Content-Length: 0] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] OPTIONS /k/source%20urn:hello [] => 405 | allow: GET, HEAD; cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /urn:hello [] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] HEAD /urn:hello [] => 200 | cache-control: no-store; content-length: nonzero; content-security-policy: sandbox; content-type: text/plain; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] GET /urn:pure [] => 200 | cache-control: public, no-cache; content-security-policy: sandbox; content-type: text/plain; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] HEAD /urn:pure [] => 200 | cache-control: public, no-cache; content-length: nonzero; content-security-policy: sandbox; content-type: text/plain; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] GET /urn:hello [Accept: text/html] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: text/html; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] GET /urn:hello?as=text/turtle [] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: text/turtle; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] GET /urn:missing [] => 404 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /urn:gone [] => 410 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /urn:denied [] => 403 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /urn:asleep [] => 503 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /urn:taken [] => 409 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /urn:redirect [] => 303 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8; etag: "b3:…"; location: https://example.org/caf%C3%A9?q=hello%20world; vary: Accept
[loop] GET /not-an-iri [] => 404 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /http:example [] => 404 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] POST /urn:hello [Content-Length: 0] => 405 | allow: GET, HEAD; cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] POST /urn:iki:annotation [Content-Length: 0] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] PUT /urn:hello [Content-Length: 0] => 405 | allow: GET, HEAD; cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] DELETE /urn:hello [] => 405 | allow: GET, HEAD; cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /urn:hello [Host: evil.example] => 421 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] POST /urn:iki:annotation [Transfer-Encoding: chunked] => 411 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] POST /sparql [Content-Type: application/sparql-query, Transfer-Encoding: chunked] => 411 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] POST /urn:iki:annotation [Content-Length: 2, Transfer-Encoding: chunked] => 400 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] POST /urn:iki:annotation [Content-Length: abc] => 400 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] POST /urn:iki:annotation [Content-Length: 2, Content-Length: 3] => 400 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /urn:hello [Accept: text/html;q=0.1, text/turtle;q=0.9] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: text/html; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] GET /urn:hello [Accept: image/png] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] GET /urn:hello [If-Match: "nope"] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] POST /urn:iki:annotation:abc [If-Match: "nope", Content-Length: 0] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] OPTIONS /urn:hello [] => 405 | allow: GET, HEAD; cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[loop] GET /urn:hello [Origin: https://other.example] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] GET /urn:hello [Range: bytes=0-1] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8; etag: "b3:…"; vary: Accept
[loop] GET /urn:missing [Accept: text/html] => 404 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[lan] GET /urn:hello [] => 200 | cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8; etag: "b3:…"; vary: Accept
[lan] POST /urn:iki:annotation [Content-Length: 0] => 403 | allow: GET, HEAD; cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[lan] OPTIONS /urn:hello [] => 403 | allow: GET, HEAD; cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
[lan] OPTIONS / [] => 403 | allow: GET, HEAD; cache-control: no-store; content-security-policy: sandbox; content-type: text/plain; charset=utf-8
"#;

// ─── Request bodies: only a `Content-Length` body is read (ledger #5228) ──────────────────────
//
// This server reads a body by `Content-Length` and has no chunked decoder (that belongs in the
// shared library). A body framed any other way, or a length it cannot trust, is refused before
// any route runs, so no body is ever dropped and the request answered as if it had none.

/// Send `request` and return the answer, the body as text.
fn refusal(request: &str) -> (u16, Vec<(String, String)>, String) {
    let (status, headers, body) = roundtrip(request);
    (status, headers, String::from_utf8(body).unwrap())
}

#[test]
fn a_chunked_sparql_query_is_refused_not_read_as_empty() {
    // With a length the query is read and answered.
    let (status, _, body) = refusal(
        "POST /sparql HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/sparql-query\r\nContent-Length: 6\r\n\r\nASK {}",
    );
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"form\":\"ask\""), "{body}");
    // Chunked, the same query must not be answered as a request with no query.
    let (status, headers, body) = refusal(
        "POST /sparql HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: application/sparql-query\r\nTransfer-Encoding: chunked\r\n\r\n\
         6\r\nASK {}\r\n0\r\n\r\n",
    );
    assert_eq!(status, 411, "{body}");
    assert!(
        body.contains("Content-Length"),
        "the refusal names the fix: {body}"
    );
    assert_eq!(header(&headers, "connection"), Some("close"));
}

#[test]
fn a_chunked_annotation_never_reaches_the_sink() {
    let (status, _, body) = refusal(
        "POST /urn:iki:annotation:abc?target=urn:repo:x:file:a.rs HTTP/1.1\r\nHost: localhost\r\n\
         Content-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n\
         a\r\na raw note\r\n0\r\n\r\n",
    );
    // The fixture Sink echoes what it was given: a `content=` in the answer is a write.
    assert!(!body.contains("content="), "the Sink ran: {body}");
    assert_eq!(status, 411, "{body}");
    assert!(
        body.contains("Content-Length"),
        "the refusal names the fix: {body}"
    );
}

#[test]
fn transfer_codings_this_server_cannot_read_are_refused_by_rfc_9112() {
    // Chunked is the final coding but another comes before it: not understood (section 6.1).
    let (status, headers, body) = refusal(
        "POST /urn:iki:annotation HTTP/1.1\r\nHost: localhost\r\n\
         Transfer-Encoding: gzip, chunked\r\n\r\n0\r\n\r\n",
    );
    assert_eq!(status, 501, "{body}");
    assert!(
        body.contains("Content-Length"),
        "the refusal names the fix: {body}"
    );
    assert_eq!(header(&headers, "connection"), Some("close"));
    // Chunked is not the final coding: the length cannot be known at all (section 6.3).
    let (status, _, body) = refusal(
        "POST /urn:iki:annotation HTTP/1.1\r\nHost: localhost\r\n\
         Transfer-Encoding: gzip\r\n\r\nxx",
    );
    assert_eq!(status, 400, "{body}");
    assert!(
        body.contains("Content-Length"),
        "the refusal names the fix: {body}"
    );
    // The header spread over two lines is one list, chunked last.
    let (status, _, body) = refusal(
        "POST /urn:iki:annotation HTTP/1.1\r\nHost: localhost\r\n\
         Transfer-Encoding: chunked\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
    );
    assert_eq!(status, 501, "{body}");
    // An empty value is still a Transfer-Encoding this server did not read.
    let (status, _, body) = refusal(
        "POST /urn:iki:annotation HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding:\r\n\r\n",
    );
    assert_eq!(status, 400, "{body}");
}

#[test]
fn transfer_encoding_beside_content_length_is_refused_and_closed() {
    // Section 6.1: the two framings disagree about where the body ends; either reading could
    // be the one a proxy in front made, so neither is taken.
    let mut stream = TcpStream::connect(server_addr()).unwrap();
    stream
        .write_all(
            b"POST /urn:iki:annotation HTTP/1.1\r\nHost: localhost\r\n\
              Content-Type: text/plain\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n\
              4\r\nnote\r\n0\r\n\r\n",
        )
        .unwrap();
    let mut response = Vec::new();
    // `read_to_end` returns only when the server closes the connection.
    stream.read_to_end(&mut response).unwrap();
    let text = String::from_utf8(response).unwrap();
    assert!(text.starts_with("HTTP/1.1 400 "), "{text}");
    assert!(text.contains("\r\nConnection: close\r\n"), "{text}");
    assert!(!text.contains("content="), "the Sink ran: {text}");
    assert!(
        text.contains("not both"),
        "the refusal names the fix: {text}"
    );
}

#[test]
fn an_unreadable_or_conflicting_content_length_is_400_not_zero() {
    for length in [
        "Content-Length: abc\r\n",
        "Content-Length: -1\r\n",
        "Content-Length: +4\r\n",
        "Content-Length: 4 4\r\n",
        "Content-Length:\r\n",
        "Content-Length: 99999999999999999999999999\r\n",
        "Content-Length: 4\r\nContent-Length: 5\r\n",
        "Content-Length: 4, 5\r\n",
    ] {
        let (status, _, body) = refusal(&format!(
            "POST /urn:iki:annotation HTTP/1.1\r\nHost: localhost\r\n\
             Content-Type: text/plain\r\n{length}\r\nnote!"
        ));
        assert_eq!(status, 400, "{length:?}: {body}");
        assert!(
            !body.contains("content="),
            "{length:?}: the Sink ran: {body}"
        );
        assert!(
            body.contains("Content-Length"),
            "{length:?}: no fix named: {body}"
        );
    }
}

#[test]
fn a_large_chunked_post_gets_the_complete_refusal() {
    let data = "x".repeat(256 * 1024);
    let (status, _, body) = refusal(&format!(
        "POST /sparql HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n\
         {:x}\r\n{data}\r\n0\r\n\r\n",
        data.len()
    ));
    assert_eq!(status, 411);
    assert_eq!(body, "this server does not read a chunked body: send the body with Content-Length and no Transfer-Encoding\n");
}

#[test]
fn a_large_fixed_length_post_gets_the_complete_refusal() {
    let data = "x".repeat(1024 * 1024 + 1);
    let (status, _, body) = refusal(&format!(
        "POST /sparql HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{data}",
        data.len()
    ));
    assert_eq!(status, 413);
    assert_eq!(body, "malformed request\n");
}

#[test]
fn a_silent_chunked_sender_is_closed_promptly() {
    use std::time::Duration;
    let mut stream = TcpStream::connect(server_addr()).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    stream
        .write_all(
            b"POST /sparql HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\na\r\nx",
        )
        .unwrap();
    let (status, _, _) = read_response(stream.try_clone().unwrap());
    assert_eq!(status, 411);
    // EOF only proves the server stopped writing. Stay silent past the drain
    // budget, then probe for a full close. The first write can still succeed.
    std::thread::sleep(Duration::from_secs(3));
    for _ in 0..20 {
        if stream.write_all(b"x").is_err() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    panic!("server still accepts bytes after the drain budget");
}

#[test]
fn malformed_header_lines_never_reach_the_sink() {
    for line in [
        "X: a\nTransfer-Encoding: chunked",
        "X: a\rTransfer-Encoding: chunked",
        "X: a\0Transfer-Encoding: chunked",
        "Transfer-Encoding chunked",
        ": chunked",
        "Transfer-Encoding : chunked",
        "Transfer-Encoding\t: chunked",
        " Transfer-Encoding: chunked",
        "\tTransfer-Encoding: chunked",
    ] {
        let (status, headers, body) = refusal(&format!(
            "POST /urn:iki:annotation:abc HTTP/1.1\r\nHost: localhost\r\n{line}\r\n\r\na\r\na raw note\r\n0\r\n\r\n"
        ));
        assert!(!body.contains("content="), "{line:?}: the Sink ran: {body}");
        assert_eq!(status, 400, "{line:?}: {body}");
        assert_eq!(
            header(&headers, "content-type"),
            Some("text/plain; charset=utf-8")
        );
        assert_eq!(body, "malformed header line: send each header as Name: value on its own line with no whitespace before the colon\n", "{line:?}");
    }
}

#[test]
fn a_bare_line_break_in_the_request_line_cannot_hide_a_header() {
    let (status, _, body) = refusal(
        "POST /urn:iki:annotation:abc HTTP/1.1\nTransfer-Encoding: chunked\r\nHost: localhost\r\n\r\n0\r\n\r\n",
    );
    assert!(!body.contains("content="), "the Sink ran: {body}");
    assert_eq!(status, 400);
    assert!(body.contains("malformed header line"));
}

#[test]
fn a_truncated_head_body_gets_only_response_headers() {
    let mut stream = TcpStream::connect(server_addr()).unwrap();
    stream
        .write_all(b"HEAD /urn:hello HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\n\r\nx")
        .unwrap();
    stream.shutdown(std::net::Shutdown::Write).unwrap();
    let (status, _, body) = read_response(stream);
    assert_eq!(status, 400);
    assert!(body.is_empty(), "{} bytes", body.len());
}

#[test]
fn a_refused_head_still_carries_no_body() {
    let (status, headers, body) = roundtrip(
        "HEAD /urn:hello HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
    );
    assert_eq!(status, 411);
    assert!(body.is_empty(), "{} bytes", body.len());
    assert_ne!(header(&headers, "content-length"), Some("0"));

    let (status, _, body) =
        roundtrip("HEAD /urn:hello HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2000000\r\n\r\n");
    assert_eq!(status, 413);
    assert!(body.is_empty(), "{} bytes", body.len());

    let (status, _, body) = roundtrip(
        "HEAD /urn:hello HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding chunked\r\n\r\n",
    );
    assert_eq!(status, 400);
    assert!(body.is_empty(), "{} bytes", body.len());
}

#[test]
fn a_repeated_identical_content_length_is_one_length() {
    // RFC 9110 section 8.6 lets a recipient take a list of one repeated value as that value.
    for length in [
        "Content-Length: 4\r\nContent-Length: 4\r\n",
        "Content-Length: 4, 4\r\n",
    ] {
        let (status, _, body) = refusal(&format!(
            "POST /urn:iki:annotation:abc HTTP/1.1\r\nHost: localhost\r\n\
             Content-Type: text/plain\r\n{length}\r\nnote"
        ));
        assert_eq!(status, 200, "{length:?}: {body}");
        assert!(body.contains("content=note"), "{length:?}: {body}");
    }
}
