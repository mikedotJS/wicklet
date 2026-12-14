# Decisions

Choices not dictated by [SPEC.md](SPEC.md), and the places where the
implementation departs from it.

## Departures from the specification

| Spec says | Implemented | Why | Alternative rejected |
| --- | --- | --- | --- |
| Web APIs in Rust, reusing LLRT crates | LLRT for URL, encoding, Blob/File, crypto, console, events, abort, exceptions. `Request`, `Response`, `Headers`, `FormData` are our own JS; streams are `web-streams-polyfill`; `structuredClone` is `@ungap/structured-clone` | `llrt_fetch` 0.8.1-beta returns `undefined` for `Response.body` (Hono middleware loses bodies) and has a process-wide allowlist; `llrt_stream_web` has no `TransformStream`, which `hono/streaming` needs | Patching LLRT; writing the classes in Rust (far more code) |
| One tokio runtime for the process | One multi-thread runtime for I/O, plus one current-thread runtime per instance thread | A QuickJS runtime is pinned to its thread and its futures are `!Send` | rquickjs `parallel` + shared runtime: JS would run on I/O workers |
| `JS_SetMemoryLimit`, `JS_ComputeMemoryUsage` | A counting allocator enforces the limit and reports heap size | QuickJS turns exhaustion into a catchable exception; the host would never know, so could not discard the runtime. Reading a counter is also free | Scanning error messages |
| `D1Like.query` returns `rows: unknown[][]` | With `method: 'get'`, `rows` is the row itself or `undefined` | Drizzle's `sqlite-proxy` requires it, and the spec requires Drizzle | An adapter shipped to apps |
| One connection per service | One per SQLite binding | A service may declare several databases | — |
| `crypto.subtle` (SHA-256, HMAC, PBKDF2) | LLRT's full RustCrypto set | Comes with the crate | Trimming it: no feature exists for that |

## Choices

- **Open transactions lock the connection.** Drizzle's proxy sends `begin` and
  `commit` as separate queries. A connection left in a transaction stays locked
  to that instance until it ends or the request does (then rolled back).
- **Service binding cycles are refused** at startup. With one request per
  runtime they deadlock until timeout.
- **A caught timeout is still a timeout.** If the deadline interrupted a request,
  the client gets 504 and the runtime is rebuilt, whatever the app answered.
- **`timeout_ms` is wall clock for the whole request**, streaming and `waitUntil`
  included. An idle-based limit for streams would let one stream pin an instance
  indefinitely.
- **Request timers end with the request**, as on Workers. Otherwise intervals
  accumulate across requests.
- **The first 64 KiB of a request body are read before taking an instance**
  (all of it for most requests), within 10 s, whatever the framing. The rest
  streams: the sender gets 10 s of waiting plus 1 s per 16 KiB, so trickling is
  cut off. Refused or unread bodies are drained (64 MiB / 10 s cap) so the
  connection survives.
- **A response write stalled for 10 s closes the connection**
  (`tokio-io-timeout`). The admin socket has its own connection slots.
- **A request ends only when its database queries have**, awaited or not. A
  connection is released as soon as it is outside a transaction, and any release
  inside one rolls it back.
- **Host functions are passed to `__init`**, never exposed as globals; each call
  checks the service's grants again in Rust.
- **The runtime layer is committed as `src/js/runtime.js`** so `cargo build`
  needs no Node; `build.rs` turns it into bytecode. CI checks it is up to date.
- **`compile` embeds bytecode with `libsui`** (as Deno does) rather than
  appending to the file, which breaks Mach-O signatures. macOS needs
  `-headerpad` (build.rs) or the injected load command overwrites code.
- **Cross-compiling with `compile` is not supported**: it copies the running
  binary.
- **`crypto.subtle` methods are wrapped** to match algorithm names regardless of
  case and to accept the string form in `wrapKey`/`unwrapKey`: `llrt_crypto`
  does neither.
- **A `files` binding was added** (2026-12-04, asked by the owner; not in the
  spec, which excludes `node:fs`: this is not it). Shaped like the other
  bindings and Workers' object stores (`get`/`put`/`delete`/`list`) rather than
  a POSIX API. Confinement is `cap-std`'s, not path checks of our own.
  Un-awaited writes finish before the request ends, like queries. No quota:
  accounting was not worth it without a need.
- **Instances can scale** (2026-12-05, asked by the owner; the spec has a fixed
  count). `instances` is the floor, `max_instances` the ceiling; no scale to
  zero, which would trade the cold start on every first request for ~1 MB.
  Growth follows actual waiting (a request queued for 10 ms, or a queue that
  has not emptied for 10 ms; counting admitted requests over-provisioned, since
  an answered one still holds its place for a moment), retirement the time since all instances
  were last needed: per-instance idle time would never fire, since the shared
  queue gives every instance some work. A failed load frees its place and is
  retried after 5 s. An instance still loading cannot justify retiring a warm
  one (a review found that this could leave a service with none), and a retired
  instance keeps its place until its engine is dropped.
- **Timers are ours.** `llrt_timers` keeps callbacks in process globals, which a
  discarded runtime would leave behind.
- **Argon2 verification has a cost ceiling** (4× configured, at least 256 MiB /
  16 iterations) and at most 4 hashes run at once.
- **Logs**: `console.*` goes where LLRT sends it (stdout / stderr), runtime
  messages to stderr.

- **The command and the project are named Wicklet** (2026-12-14, owner asked for
  a free name); the Cargo package keeps `hono-runtime`.
- **`mimalloc` is the global allocator**: allocation was about 30 % of request
  CPU. Measured on macOS only: 12-16 % less CPU per request with one instance.
- **Releases** are built by CI on a `v*` tag; `install.sh` downloads them.

## Dependency risks

- The LLRT crates are **betas** (`=0.8.1-beta`). `llrt_crypto` only compiles with
  release candidates of `rsa` and `pkcs1`, pinned in `Cargo.toml`. This is the
  main maintenance risk; upgrading LLRT or `rquickjs` (0.15 exists) must move
  together. `rsa` carries RUSTSEC-2023-0071 (timing side channel on private-key
  operations).
- `tokio-io-timeout` was added for write timeouts, which hyper lacks (~30 lines
  of `AsyncWrite` wrapping avoided).
- `reqwest` stays on 0.12: 0.13 defaults to `aws-lc`, a much larger binary.
