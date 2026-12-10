# Proxy HTTP/1.1 improvements (2026-12-10)

## Changes

- **HTTP/1.1 chunked request decoding** (`core/proxy.rs`): strictly decodes
  `Transfer-Encoding: chunked` request bodies and re-encodes them cleanly
  upstream, discarding chunk extensions and trailers, while refusing
  ambiguous framing (`Transfer-Encoding` on HTTP/1.0, duplicate or
  non-`chunked` codings, combined with `Content-Length`, or nominated in
  `Connection`). Removes the obsolete `http.https://github.com/.postBuffer`
  workaround from `GITHUB_ENV` (`core/login.rs`).
- **Interim `1xx` response handling** (`core/proxy.rs`): holds up to 8
  interim `1xx` response blocks (excluding `101`) until the final status
  line arrives, relaying all bytes unchanged while logging the final
  response status.
- **Buffered reads and persistent audit log fd** (`core/proxy.rs`): wraps
  `Client` and upstream responses in `BufReader` (replacing 1-byte
  `read_until` loops) and holds an open `O_APPEND` descriptor in `AuditLog`
  (still checking `fstat` length before each write).
- **Non-blocking Codex token refresh** (`core/login.rs`): releases the
  `Codex` mutex during the up-to-30 s `codex-app-server` helper call so
  concurrent requests with a still-valid token are not stalled, while
  waiters on an already-lapsed token block on a `Condvar` with cancellation
  checks.

## Measurement

Measured on Apple silicon macOS inside a `profile-base:latest` box: 200
sequential plain HTTP requests with ~1.5 KiB headers to a local host
fixture through a route (dev build, logged to `egress.jsonl`):

| Build | 200 requests | Per request | Delta |
|---|---:|---:|---:|
| Before (`fix/integer-cpus-uniform-connection`) | 0.420 s | 2.10 ms | — |
| After (`feat/proxy-http-improvements`) | 0.359 s | 1.79 ms | −0.31 ms (−15%) |

### Keep-alive gate

Because a full proxy round-trip is ~1.8 ms locally (versus ~100–500 ms for
upstream LLM/GitHub API calls), HTTP/1.1 keep-alive (which would require
full upstream response framing and either short idle timeouts or migrating
the proxy to `tokio` + `tokio-rustls`) remains deferred until upstream
connection-setup latency is measured to dominate real agent workloads.
