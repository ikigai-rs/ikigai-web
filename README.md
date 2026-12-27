# ikigai-web

Browse an ikigai kernel from a web browser.

A small standalone HTTP server: `GET http://127.0.0.1:8642/{uri}` percent-decodes
`{uri}` (e.g. `/urn:repo:ikigai-core:tree`) and resolves it through an embedded
kernel composed from the machine's **normal config** — the `mount` lines in
`~/.config/ikigai/config.toml`. This process owns no store and configures no
browse roots; everything it serves lives on the mounted peers (typically gonk
behind `~/.ikigai/gonk.sock`; the dev server it replaced was retired on
2026-10-07).

```
ikigai-web [--bind IP:PORT | --port N] [--cap SCOPE ...] [--config PATH] [--mount LINE ...]
```

Configuration comes from the config home and flags — never environment
variables. `web.bind` in the config sets the full bind address (`--bind`
overrides); `web.port` is shorthand for `web.bind = "127.0.0.1:{port}"`
(`--port` likewise) — they are one setting spelled two ways, so setting both
is a loud error. Default: `127.0.0.1:8642`. Flags override config wholesale.
`web.cap` lines (one scope each; repeatable `--cap` flags replace them) set the
capability **ceiling** every request holds; off loopback one is required (see
[Trust posture](#trust-posture)). `web.mount` config lines (and repeatable
`--mount` flags) add mounts for **this process only** — see [Mounts](#mounts).

## Trust posture

Two settings decide what this face exposes, and they are independent: the
**bind** says who can connect, the **ceiling** says what any request may reach
once connected.

### The bind

Binds **127.0.0.1 by default**. On loopback the trust model is *the local
owner*, the same posture gonk's IPC socket takes with its peer-credential
check.

A non-loopback bind (`web.bind = "0.0.0.0:8642"`, or `--bind 0.0.0.0:8642`)
serves **read-only**: one gate ahead of all dispatch refuses everything that
is not GET/HEAD with a 403, so the write surface — the annotation Sink, in
both its `POST /urn:iki:annotation…` and `/k/sink` spellings — is *gone*, not
gated per-route. The
exception is `POST /sparql`, whose body is a query (that face is read-only by
its own construction and rejects update forms itself). The posture derives
from the socket actually bound, inside `serve` itself; the startup line states
it. The browse shell also stops offering the annotate form off loopback
(presentation — the gate is the boundary).

### The door: other origins, and what it relays

A bind and a ceiling say nothing about a web page on ANOTHER site that points the
owner's browser at this server. Three rules close that; the last two come from the
ecosystem's one implementation of them (the cli's `ikigai-web` library, ledger #1795/#1813):

- **On loopback, a request must name this door** (audit #3460). Every loopback request
  is root, and a page on another site can rebind its own DNS name to 127.0.0.1 and read
  the answers as same-origin. The browser still sends the name it used, so `Host`, with
  its port ignored, must be one of the bound address's hosts (`127.0.0.1` or `[::1]`, and
  `localhost`). Any other name gets a `421 Misdirected Request` before any route runs. A
  request with no `Host` is admitted, because a browser always sends one. Off loopback
  the rule is not applied: anyone on the network can already read the door directly
  under its ceiling.
- **A write another origin started is refused** before any route: every method but
  GET, HEAD and OPTIONS goes through the library's `OriginCheck`. A present `Origin`
  must be this door's own (from the bound address: `http://127.0.0.1:{port}` and
  `http://localhost:{port}` on loopback, the address itself elsewhere); with no
  `Origin`, `Sec-Fetch-Site` must say `same-origin` or `none`; with neither, the write
  is admitted only when it carries no cookie and no browser-replayed `Authorization`,
  so `curl` and a script holding a bearer token keep working. A refusal is a 403
  naming the rule. Before this, any page on any site could post to the annotation
  Sink on the loopback posture, where every request is root.
- **What this server relays cannot run script as this origin.** Every representation
  a mount answers (and every refusal) is served under the page policy plus `sandbox`,
  so a page planted in a mounted, writable file jail (ikigai-fs answers `text/html`
  for `.html`, and SVG runs script too) still renders when navigated to, but in an
  opaque origin with no script. This server's own three pages (`/`, `/browse/…`,
  `/sparql`) carry the strict page policy (`HTML_DOOR_CSP`: no inline script or style,
  nothing from another origin, no framing) with `nosniff`, `Referrer-Policy:
  no-referrer` and `Cross-Origin-Opener-Policy: same-origin`, and load their style and
  script as files (`/browse.css`, `/shell.js`, `/sparql.css`, `/sparql.js`).

The sandbox governs a NAVIGATION. The browse shell FETCHES a face and swaps its markup
into itself, where the page's own policy applies instead, and htmx runs no script that
arrives in a swap (`allowScriptTags:false`).

### The ceiling

Read-only is not safe on its own. This face composes the config home's generic
`mount` lines, so on a typical machine it fronts the browse family, the
persistent store and the work ledger alike — and until ledger #224/#837 it
issued every request as **root**. On 2026-10-07 a LAN-bound 8642 listed the
whole work ledger and answered `urn:iki:store:select` with 12,319 ledger quads,
to anyone on the network: the mounted peer enforces its scopes exactly, and
root holds them all.

Now the face holds **one capability, its ceiling**, chosen at startup, and
every route issues under it: `/{uri}`, `HEAD`, the annotation `POST`, both `/k/`
commands, `/sparql` (GET, POST and the editor page) and the index. There is no
header, query parameter or `as=` that selects a capability, so a route cannot
reach past it.

```toml
# one scope per line; repeatable `--cap SCOPE` flags replace these wholesale
web.cap = "urn:cap:browse:read:*"
web.cap = "urn:cap:store:read:graph:urn:iki:browse:graph:default"
```

| ceiling | loopback | beyond loopback |
| --- | --- | --- |
| unset | root, as before (the local owner) | **refuses to start**, naming `web.cap` and the example above |
| set | exactly those scopes | exactly those scopes |

There is deliberately no spelling for "root, on purpose, on the LAN": a LAN face
with no ceiling is the defect above, and failing loud at the moment someone
widens the bind is what stops it recurring quietly. The index page (`GET /`) and
the startup line state the ceiling in force.

**The browse-only ceiling** (the two lines above, `ceiling::BROWSE_ONLY`) is
gonk's `--browse read` role, scope for scope: every browse root's trees, files,
git state and annotations, plus the browse graph's quads through
`urn:iki:store:graph-*` and gonk's `urn:sparql:*` (whose default dataset is the
union of the graphs the caller may read). No ledger token, no store-wide
`urn:cap:store:read`, no `urn:cap:annotate`, no `urn:cap:net:*` (nothing spends
inference). `urn:cap:browse:read:*` is every root the BROWSE PEER serves;
`urn:cap:browse:read:{root}` (one line each) names roots instead.

⚠ **A ceiling narrows only what a peer enforces.** Measured 2026-10-07, just
before the dev server was retired, through the dev-server mounts of the time:
under the browse-only ceiling the dev server still served `urn:repo:folio:*`
(a dev-server browse root, and the ceiling grants every root) and its
`urn:sparql:*` answered over its whole store (2,374 quads, `folio`'s included)
whatever capability arrived. Through gonk the same ceiling read the browse
graph and nothing else. That is why the ceiling and the cutover went together:
browse and `/sparql` now mount gonk, and a mount line that sends either to a
peer that does not enforce the caller's scopes reopens the hole, whatever
`web.cap` says.

The capability crosses the IPC wire: the mount resolver carries it in `IssueAs`
and the peer resolves under it, clamped to its authenticated principal.
`tests/conformance.rs` proves a declared scope enforced across an `override`
mount; `tests/ceiling.rs` proves a scope checked at RUNTIME (a per-graph SPARQL
union) across the `prefer` mounts a machine config actually uses — which, until
this arc, dropped the capability at the wire and resolved on the peer as root.

What this is not: authentication. Every caller on the network gets the same
ceiling. Per-person authority is a passkey login minting a capability-scoped
workspace — the shape `ikigai-cms-web` uses and gonk's HTTP door already has —
and **this crate does not have it**. Choose the ceiling for the least trusted
person on the network.

### Putting 8642 on the LAN

The config-home lines, with gonk serving browse and `urn:sparql:*` (ledger #836;
the dev-server mounts were cut over to it on 2026-10-07):

```toml
mount = "prefer urn:repo:=/Users/you/.ikigai/gonk.sock"
mount = "prefer urn:iki:annotation=/Users/you/.ikigai/gonk.sock"
web.mount = "prefer urn:sparql:=/Users/you/.ikigai/gonk.sock"
web.bind = "0.0.0.0:8642"
web.cap = "urn:cap:browse:read:*"
web.cap = "urn:cap:store:read:graph:urn:iki:browse:graph:default"
```

Then install this binary (`cargo install --locked …`) and restart the face so it
reads them; the startup line in `/tmp/ikigai-web.log` names the ceiling. Under
launchd that is `just -f ~/git-personal/ikigai-devtools/justfile reregister
--only web`. With `KeepAlive`, a LAN bind and no `web.cap` restarts every 10
seconds and logs the refusal each time: the fix is the two `web.cap` lines, not
the bind.

## The face

| HTTP | kernel |
|------|--------|
| `GET /{uri}` | `Source` — query args pass through as invocation args (`?annotations=include`) |
| `HEAD /{uri}` | `Source` — GET status and headers without the body |
| `GET /meta/{uri}` | `Meta` — the endpoint's own contract, not its data: Turtle by default, `Accept`/`?as=` for `application/json` or `text/plain` (a browser's `text/html` gets `text/plain`). Read-only, so it serves off loopback too, under the ceiling; the kernel requires no scope for `Meta` unless an endpoint declares one, so a contract answers where the data is refused, and names the scope a read needs |
| `POST /urn:iki:annotation[:{id}]` | `Sink` — the one write route v1 exposes (annotation minting for the browse overlay). The legacy `POST /urn:annotation[:{id}]` spelling is refused (405) since its window closed — see [The annotation route and the `urn:iki:` window](#the-annotation-route-and-the-urniki-window) |
| `GET`/`POST /sparql` | `Source` on `urn:sparql:{form}` — the SPARQL face (below) |
| `GET /` | index: browsable repos (via `urn:repo:list`) + the kernel catalog |
| `GET /browse/{uri}[?k=v…]` | the htmx shell page hosting the browse family's HTML faces; the query is the first view's arguments (`?state=all`), and each view the shell loads puts its own URL in the address bar, so Back, a reload and a shared link reopen it |
| `GET /k/source <iri> [k=v ...]` | the host adapter the faces' `hx-get` affordances target |
| `POST /k/sink urn:iki:annotation…` | the faces' `hx-post` (form fields → args, any other body → the piped `content`; same single write route) |
| anything else | 405 + `Allow` |

Open `http://127.0.0.1:8642/` in a browser and click into a repo: tree →
directories → file faces with syntax highlighting, all htmx swaps through
`/k/source`. htmx is vendored (`assets/htmx.min.js`, same-origin, no CDN — the
`ikigai-cms-web` posture).

**Conneg:** the `Accept` header selects the face via the `as=` argument —
`text/html` → HTML (a browser's default Accept gets HTML), `text/turtle`,
`application/json`, `application/ld+json`, `text/plain`. An explicit `?as=`
wins over the header.

**POST bodies:** `application/x-www-form-urlencoded` fields map to invocation
args (the htmx overlay's shape); any other body arrives as the piped `content`
arg with its `Content-Type` surfaced as `content-type`. Query args pass through
too; body fields win on collision. The `/k/sink` spelling follows the same rule
(it silently dropped non-form bodies until 0.4.0), with one difference that is
a refusal rather than a silence: the adapter's arguments are text, so a
non-UTF-8 payload is a 400 there and rides the direct route instead.

**Errors:** typed kernel errors project to status codes — `NotFound`/
`Unresolved` → 404, `Denied` → 403, bad args → 400, `Conflict` → 409,
`Unavailable` → 503, `Timeout` → 504. Never 412: the server evaluates no
caller-stated precondition on a write. A Conflict raised on the far side of an
IPC mount answers 409 too, since `ikigai-ipc`/`ikigai-resolve` 0.1.30 (wire v8)
carry it typed. A mounted peer still on wire v7 cannot, so its Conflicts arrive
as `endpoint error: conflict: …` and answer 500 (`tests/remote_conflict.rs`
pins both).

**Caching:** `Cache-Control` projects the representation's own `Expiry`
(`Always` → `no-store`, `At` → `max-age`, `Never` → `public, no-cache`).
`Never` is deliberately **not** `immutable`: the kernel means "pure function of
its inputs", HTTP means "the bytes at this URL will never change", and
`urn:repo:style` is a stable URL whose content really does change (`a11y.toml`,
theme, crate version) — `immutable` made correct server-side changes invisible
short of a hard reload.

Conneg'd reads carry a strong **`ETag`** (`Representation::content_id()` —
BLAKE3 over the representation's type and bytes, `"b3:<hex>"`) and honour
`If-None-Match` with a bodyless `304`, plus `Vary: Accept`. The validator is
content-derived, not golden-thread-derived: thread sets are kernel-local and
never cross a wire mount, so a thread-derived tag would be right in-process and
silently degrade over IPC.

## Request handling: where this door differs from the library's

This server parses and routes HTTP itself (`src/serve.rs`). The ecosystem's inbound-HTTP
library, the cli's `ikigai-web` (pinned at 0.8.1), has its own door, and almost none of that
door's request handling reaches this one. Three pieces are shared code: `OriginCheck`, the
`html_door` security headers and page policy, and `error_status`, the typed-error to status
mapping. `src/accept.rs` (what an accept error means for the loop) is a copy of the library's
table, not shared code: the library does not export it.

**Decision (ledger #4224): this server keeps its own door for now.** What is true at 0.8.1:

- The library's negotiation, preconditions, OPTIONS, CORS, Range, error pages, rate limit and
  endpoint headers all live in `answer` and `answer_admitted`, which are `pub(crate)`. A server
  with its own router, as this one is, cannot use them.
- The library's whole door (`serve_with_listener`) could carry most of this server: `/{iri}`,
  `/browse/{iri}` and the pages, through raw route variables (`{+p1}`, one route per path
  depth) and local endpoints. ikigai-gonk's `src/doors.rs` does this.
- What it cannot carry is `/k/<command>`. A command contains spaces (`/k/source urn:x as=…`),
  and the library rebuilds an IRI from the path and answers `400` when that IRI does not parse
  (ledger #438). The browse faces are written against `/k/`, so dropping it is not an option.

The move is large and waits on ledger #438. Until it lands, each difference below is the
stated behavior. Where a row says **known defect**, the behavior is recorded as it is, not
defended. `tests/http.rs` `every_route_answers_as_recorded` records the status and headers of
each route on loopback, a few requests on a non-loopback bind, and a probe for most rows below
(named in the row). A change to one of those answers fails that test and is listed in the
CHANGELOG. Rows with no probe are read from the source.

| Library behavior (0.8.1) | This server today | Why it stays for now |
| --- | --- | --- |
| `Accept` q-values decide between faces | The first recognized media type in header order wins, and q is ignored (probe: `text/html;q=0.1, text/turtle;q=0.9` gets HTML; the library would ask for Turtle) | Known defect, ledger #4226. `serve::accept_face` predates q-value handling |
| `406 Not Acceptable`, but only when the resource declares its faces and none of them satisfies `Accept` or `?as=` | Never `406`: the endpoint's default face, `200` | Known defect, ledger #4226. The probe (`Accept: image/png` on a fixture that declares no faces) gets the same `200` from the library, so it shows this server's answer, not a difference |
| `If-Match` judged on writes only, against the selected view, `412` when it fails; `If-None-Match` also honored on reads, `304` when the selected view's tag matches | `If-None-Match` gives `304` on reads. `If-Match` is ignored everywhere and the server never answers `412`. `POST /urn:iki:annotation:{id}` can update an existing annotation, so an `If-Match` there is a lost-update guard this server drops (probe: `If-Match: "nope"` on that POST gets `200`; an `If-Match` on a GET is ignored by both doors) | Known defect, ledger #4227 |
| `OPTIONS` answers `204` with an `Allow` built from the resource's declared verbs | `405` on `/{iri}`, `/meta/`, `/sparql` and `/k/`; `200` with the page or asset on pages and assets; `403` on a non-loopback bind (probes on each) | This server publishes no cross-origin API, so there is no preflight to answer. A client asking which methods a resource has gets no true answer here (see the `Allow` row); its contract is at `/meta/{iri}`. Known defect for that question |
| `Allow` from the resource's declared verbs | Hard-coded per branch: `POST /urn:hello` says `GET, HEAD` while PUT, DELETE and OPTIONS on the same resource say `GET, HEAD, POST`; the `/k/` 405s carry no `Allow`; pages and assets answer any method with `200` (probe: `DELETE /sparql.js`) | Known defect, ledger #5229 |
| PUT, PATCH (Sink) and DELETE (Delete) mapped onto verbs | Not mapped: `405`. GET and HEAD are Source, POST is Sink on the annotation family only | This server's one write surface is the annotation Sink through POST (`serve::ANNOTATION_ROOTS`); widening it is a decision of its own |
| CORS (`Access-Control-*`) by policy, closed by default | Closed: no CORS headers are sent, and no policy can open them | The probe (a cross-origin GET) gets the same answer from the library's default. Opening one would let another origin read what the ceiling grants |
| `Range` / `206`: GET only, one range, for a seekable streamed body with a known length and a strong tag | Ignored: the whole representation, `200` | Every answer here is held as bytes, never streamed, and the library answers such a body whole too. The probe (`Range` on a small body) gets the same `200` from both |
| An error a client asked for as `text/html` is an HTML page with the error's status | Errors are `text/plain` (probe: `Accept: text/html` on a missing IRI). A browser's failed query on `/sparql` is the editor page with the error in it and status `200` (probe: `/sparql?query=nonsense`) | Decision, as the doc comment on `sparql::editor_page` says: the page is always `200` because an editor showing a query error is a successfully rendered editor. The text error elsewhere is the typed error's message |
| `429` for a per-source rate limit, and for a kernel `RetryAfter` error, with `Retry-After` when the delay is known | No rate limit of its own. A mounted peer's `RetryAfter` error is answered `429` (through `error_status`), without `Retry-After` | Known defect for the missing `Retry-After`, ledger #1919. No rate limit: loopback is the owner, a LAN bind is read-only under a ceiling, and the operator's network controls who connects |
| Endpoint response headers (the `HTTP_ENTITY` envelope), through a closed list | Not read: a representation is sent as its bytes, with `Cache-Control` from its expiry | Taking an envelope's headers would let a mounted peer set headers on this origin's responses. That needs the library's closed list (`EndpointHeader`), which comes with the move |
| Caching headers: `Vary` names `Authorization`, `Cookie`, `Origin`, `HX-Request` as they apply; `private` when credentials shaped the answer; a deadline is `max-age` only when nothing but time can change the answer (every thread is the resource's own and it declares no mutating verb), otherwise `no-cache` | `Vary` names only `Accept`; `Cache-Control` never says `private`; a deadline is always `max-age` (`serve::cache_control`) | Every request on a bind is answered under one authority (root on loopback, the ceiling off it), so no answer depends on a credential, and nothing varies on `HX-Request` today: the `/k/` faces answer htmx and browsers the same bytes. Known defect for the deadline: `serve::cache_control` predates the library's rule and does not look at threads, so a cache may reuse an answer inside its `max-age` after a write has changed it |
| A write with an empty answer is `204`; `?description` answers the resource's OpenAPI description | An empty write answer is `200`. There is no `?description`: `description` passes to the endpoint as an argument | Known defect for the `204`. `/meta/{iri}` is this server's description of a resource |
| Query arguments: a repeated argument is `400` (a list argument is joined); a malformed percent-escape is `400`; `principal` is dropped from every query, and `received` and `client` from a write's, because the door sets them | A repeated argument: the last wins, except on `/sparql`, where the first `query=` and the first `as=` win and a repeated `graph=` is joined. A pair with a malformed escape is dropped. `principal`, `client` and `received` in a query are passed to the endpoint | Known defect. No door here sets those three, so an endpoint reads whatever the caller wrote; an endpoint must not trust them from this server |
| Request intake (hyper): chunked bodies, `100 Continue`, `400` on an unreadable `Content-Length`, `413` past the body limit, header/body/write deadlines, a `503` connection cap, keep-alive | A body is read only by `Content-Length`, and any other framing is refused before a route runs, with a message saying what to send instead (ledger #5228; `serve::body_length`): `Transfer-Encoding: chunked` is `411` (probes: a chunked POST to the annotation route and to `/sparql`); chunked after another coding is `501`; a final coding other than chunked is `400`; `Transfer-Encoding` beside `Content-Length` is `400` and the connection is closed (probe); a `Content-Length` that is not a decimal number, or values that differ, are `400` (probes), while repeats of one value count as that value. A request with neither header has no body. A bare CR, LF or NUL inside a head line, a missing colon, an empty header name or whitespace before the colon (including a folded line starting with whitespace) gives 400. Send each header on its own CRLF-terminated line as `Name: value`. No `100 Continue`. `MAX_BODY`/`MAX_HEAD` (`413`/`431`), one read budget (`408`), one request per connection, no connection cap | Known defect: no chunked body can be sent here, and a client that only sends chunked must buffer and send `Content-Length`. The decoder belongs in the shared library and comes with the move. Known defect for `100 Continue`. The rest predates the library's intake |

The remaining per-behavior items (ledger #4226 Accept and ledger #4227 If-Match) track
behaviors to adopt here or through the move to the library's door.

## /sparql — the SPARQL face

`GET /sparql?query=…` (or `POST /sparql` with the query as the body — raw
`application/sparql-query` or a form's `query=` field — for long queries),
content-negotiated:

- **`Accept: text/html`** — the editor page: query prefilled and
  syntax-highlighted, results as a table below (SELECT; `urn:*` IRIs link back
  into this server), a boolean (ASK) or Turtle (CONSTRUCT/DESCRIBE), and the
  eight sample queries from the review layer as sidebar links that fill the
  editor on click. Entirely same-origin: the editor is a small highlight
  overlay (`/sparql.js`, `/sparql.css`), not a vendored bundle — no external requests, ever.
- **anything else** — the raw result: `application/sparql-results+json` by
  default; `text/csv`, `text/tab-separated-values`, `+xml`, `text/turtle` via
  `Accept` or an explicit `?as=` (which wins). A protocol-ish endpoint other
  tools can point at.

Execution routes by **query form** — the first meaningful token after the
prologue picks `urn:sparql:select` / `:ask` / `:construct` / `:describe` — and
is always `Verb::Source`. The face is **read-only**: update forms
(INSERT/DELETE/…) are rejected loudly before the kernel sees them, so
`POST /sparql` does not widen the write surface.

The `urn:sparql:*` space lives on gonk (its store: explanations, annotations,
review passes, the ledgers' graphs). Mount it for this process only:

```toml
web.mount = "prefer urn:sparql:=~/.ikigai/gonk.sock"
```

Every query runs under the face's [ceiling](#the-ceiling): through gonk, the
default dataset is the union of the graphs the ceiling may read, so the sample
queries' bare patterns match the browse graph without a `GRAPH` clause.
**`graph=` narrows it** to the graphs named (ledger #851), repeatable
(`?graph=A&graph=B`) or one value listing several, forwarded to
`urn:sparql:{form}` as one set; each graph still needs its read scope under the
ceiling, and one it does not grant is refused (403), never answered over the
rest. The editor page keeps the narrowing in its next Run and its raw-result
links. An `Accept`
type the query form cannot answer in is skipped rather than forwarded (a
CONSTRUCT listing `application/sparql-results+json` first gets Turtle, not a
400; ledger #839).

`web.mount` (not a bare `mount` line) because the key is web-scoped: the CLI
hosts read `mount` and never `web.mount`, so a machine-wide `mount` line would
shadow their **local** sparql spaces — this one cannot. `--mount` is the ad-hoc
flag spelling of the same line.

## Mounts

Each config line is `<mode> <prefix>=<target>`, the CLI's grammar:

```toml
mount = "prefer urn:repo:=~/.ikigai/gonk.sock"
# No trailing colon: the annotation prefix must cover the bare mint IRI
# (`urn:iki:annotation`) as well as the slug family (`urn:iki:annotation:{id}`).
mount = "prefer urn:iki:annotation=~/.ikigai/gonk.sock"
# This process only: the /sparql face (see /sparql above).
web.mount = "prefer urn:sparql:=~/.ikigai/gonk.sock"
# The browse-only ceiling beside it (see Trust posture above).
web.cap = "urn:cap:browse:read:*"
web.cap = "urn:cap:store:read:graph:urn:iki:browse:graph:default"
```

`web.mount` lines and `--mount` flags use the same grammar and compose after
the shared `mount` lines, for this process only. There is no `urn:annotation`
line any more: nothing binds the pre-0.3.0 name (see below).

`alias` renames a remote's `urn:` namespace under a local prefix; `override`
forwards IRIs unchanged and connects eagerly (a dead peer is a startup error);
`prefer` connects lazily on first use and retries after failures — an absent
peer is its normal operation (503 under its prefix while asleep). v1 dials
Unix-socket (IPC) targets only; `quic://` and `peer:` targets are a loud
startup error.

## The annotation route and the `urn:iki:` window

`ikigai-browse` 0.3.0 moved the annotation family from `urn:annotation:*` to
`urn:iki:annotation:*`. This server accepted **both** spellings on its one
write route for the transition window, and the window is now **closed**
(ledger #861): `POST /urn:annotation[:{id}]` and `POST /k/sink urn:annotation…`
are refused with 405 and `Allow: GET, HEAD`, as any other non-annotation POST
is, before the kernel is asked.

Why both spellings were needed while the window was open, and why it moves in
the **opposite direction** from a mount line: `post_allowed()` is an HTTP route
allowlist that sits **outside the kernel**. It inspects the raw request path
*before* any resolution, so it sees **the name the caller wrote**. A mount line,
by contrast, sits **inside** any alias table (`Kernel::with_aliases` wraps the
root space), so it sees the **canonical** name — a stale `urn:annotation` mount
stops matching the instant an alias fires, and the alias cannot save it. Route
gates widen; mount lines get rewritten. A future rename of the family needs
both spellings in the gate for its own window, for the same reason.

⚠ **This process installs no alias table, and should not.** It composes
*nothing* locally — the kernel is exactly its mounts — so there are no local
bindings for a table to protect; it could only relocate names away from the
very mount prefixes that route them. The rename lives at the peer that holds
the bindings. That was the dev server, which installed its own table; it was
retired on 2026-10-07, and gonk binds only `urn:iki:annotation` and aliases
nothing from the old name. That met the window's end condition (no reachable
host aliases or mounts `urn:annotation`): an old-spelling POST passed the gate
and then 404'd at the empty local space, so the gate now refuses it up front
instead. A new-spelling request still needs its own `mount` line, as above:
without one nothing routes `urn:iki:annotation…` to a peer and it 404s at the
empty local space — the route gate accepting the name is necessary but not
sufficient.

## Conformance — what a walk of the served kernel says

This crate binds **no endpoints**. `mounts::compose` front-composes the config's
`mount` lines and closes the chain with an empty `EndpointSpace`, so the served
kernel is exactly its mounts — and the interesting question is not "does my
module conform" but **does composition preserve conformance**.

`tests/conformance.rs` answers it by running one
[`ikigai-conformance`](https://crates.io/crates/ikigai-conformance) suite over
two kernels built from the *same* endpoints: in-process, and through
`compose` over a real `ikigai-ipc` peer. The delta is what a mount costs.

- **Contracts cross whole.** ArgSpecs, `one_of` faces, declared outputs and
  declared cap scopes all arrive intact — a mounted catalog is a usable
  manifold, not a list of names.
- **Enforcement crosses.** A declared scope is refused at the peer under a
  capability that lacks it, and the refused write lands nothing.
- **A mount holds every peer answer uncacheable.** Thread sets are
  `#[serde(skip)]` and kernel-local, so a peer's golden threads never cross,
  and the cuts that matter happen on the peer, where this kernel cannot see
  them. So since ikigai-resolve 0.1.64 a mounted answer arrives `Always` on this
  side, whatever the peer said: every mounted read is one round trip to the
  peer's own cache, which keeps the threads and is cut by the peer's writes and
  watchers (up to 0.1.63 the peer's `Never` crossed, and this kernel served a
  stale answer after the peer had cut it). The suite says so: over the mount,
  `demo-upper` and `demo-roster` are reported declared-cacheable but returned
  uncacheable, and `demo-upper`'s purity declaration goes unconsulted; the test
  pins those three findings and the mechanism beside them. This is also why
  the ETag here is content-derived rather than thread-derived.
- **A peer with no Meta renderer has no contract.** `describe` over a mount is a
  `Verb::Meta` round-trip, and it is best-effort: a peer that cannot render one
  answers, and every mounted endpoint collapses to one anonymous, action-less
  description called `remote`. Nothing reports it.
- **An alias mount re-prefixes the peer's kernel operations too**
  (`urn:edge:kernel:catalog`), which carries them past every `urn:kernel:`
  exclusion — the conformance suite's included, so core's operations get walked
  as if they were the module's. An argument for allowlists over denylists; this
  server's write route is an allowlist.

## Accessibility

[ACCESSIBILITY.md](ACCESSIBILITY.md) says what the index page, the browse shell and the SPARQL
editor aim at (WCAG 2.2 AA, evaluation in progress, no conformance claim), what has been tested,
the barriers known today, and how to report one: an issue with the `accessibility` label, or
private vulnerability reporting for anything sensitive.

## License

MIT OR Apache-2.0, at your option.
