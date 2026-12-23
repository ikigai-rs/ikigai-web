# Changelog

## Unreleased

- The `ikigai-web` library pin moved from 0.7.0 to 0.8.1. This server uses only the library's `OriginCheck`, `html_door` page policy and `error_status`, and none of them changed an answer: no client sees anything different.
- The README now lists every way this server's request handling differs from the library's door (Accept q-values, 406, `If-Match`/412, HEAD headers, OPTIONS, CORS, Range, HTML error pages, 429, endpoint headers, intake limits), each with the reason it stays for now (ledger #4224).
- `tests/http.rs` `every_route_answers_as_recorded` pins the status and headers of every route. Any later change to an answer fails it and is listed here.

## 0.7.0

- The server moved to ikigai-core 0.5.7, which enables clean reuse by default. The server's other ikigai dependencies moved to their core 0.5 releases so the server and its tests share one core.
