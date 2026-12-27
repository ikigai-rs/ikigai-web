# Changelog

## Unreleased

- A request body framed any way but `Content-Length` is refused instead of dropped (ledger #5228). Before, `Transfer-Encoding` was never read: a chunked `POST /sparql` answered `400` "missing query=", and a chunked annotation `POST` reached the Sink with no content and answered `200`. Now, following RFC 9112 sections 6.1 and 6.3, `Transfer-Encoding: chunked` answers `411 Length Required`, chunked after another coding answers `501`, any other `Transfer-Encoding` answers `400`, and `Transfer-Encoding` beside `Content-Length` answers `400` and closes the connection. A `Content-Length` that is not a decimal number, or repeated with differing values, answers `400` where it used to count as `0`. Each framing refusal says to send the body with `Content-Length`. A bare CR, LF or NUL inside a head line, a missing colon, an empty header name or whitespace before the colon (including a folded line starting with whitespace) now gives 400 with the expected header format. Once the method is known, HEAD refusals carry no body, including for oversized or truncated requests. After an early refusal, including a 408 timeout, the server drains what the client still sends (up to 1 MiB, for up to 2 seconds) before closing to reduce the risk of a reset discarding the refusal. `every_route_answers_as_recorded` changed: the chunked annotation `POST` went from `200` to `411`, and probes were added for a chunked `/sparql` query, both framings at once, an unreadable `Content-Length` and differing ones.
- HEAD now follows GET dispatch and negotiation on every route, returning the same status and headers without content (ledger #4225).

- The `ikigai-web` library pin moved from 0.7.0 to 0.8.1. This server uses only the library's `OriginCheck`, `html_door` security headers and page policy, and `error_status`, and none of them changed an answer: `every_route_answers_as_recorded` passes unchanged on 0.7.0 and on 0.8.1. No client sees anything different, and nothing persisted changed shape.
- The README now lists each way this server's request handling differs from the library's door at 0.8.1, each with its reason or marked as a known defect (ledger #4224). The door did not move.
- `tests/http.rs` `every_route_answers_as_recorded` records the status and headers (with the CSP shortened to `page` or `sandbox`, and `Content-Length` for HEAD) of each route on a loopback bind, a few requests on a non-loopback bind, and the probes the README's rows name. It is not every method on every route. A later change to one of those answers fails it and is listed here.

## 0.7.0

- The server moved to ikigai-core 0.5.7, which enables clean reuse by default. The server's other ikigai dependencies moved to their core 0.5 releases so the server and its tests share one core.
