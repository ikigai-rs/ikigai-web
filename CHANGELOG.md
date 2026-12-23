# Changelog

## Unreleased

- HEAD now follows GET dispatch and negotiation on every route, returning the same status and headers without content (ledger #4225).

- The `ikigai-web` library pin moved from 0.7.0 to 0.8.1. This server uses only the library's `OriginCheck`, `html_door` security headers and page policy, and `error_status`, and none of them changed an answer: `every_route_answers_as_recorded` passes unchanged on 0.7.0 and on 0.8.1. No client sees anything different, and nothing persisted changed shape.
- The README now lists each way this server's request handling differs from the library's door at 0.8.1, each with its reason or marked as a known defect (ledger #4224). The door did not move.
- `tests/http.rs` `every_route_answers_as_recorded` records the status and headers (with the CSP shortened to `page` or `sandbox`, and `Content-Length` for HEAD) of each route on a loopback bind, a few requests on a non-loopback bind, and the probes the README's rows name. It is not every method on every route. A later change to one of those answers fails it and is listed here.

## 0.7.0

- The server moved to ikigai-core 0.5.7, which enables clean reuse by default. The server's other ikigai dependencies moved to their core 0.5 releases so the server and its tests share one core.
