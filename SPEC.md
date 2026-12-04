# Lightweight Hono Runtime — Spec

Dec 4, 2026 · @Mike

## Overview

A self-hosted runtime that serves unmodified Hono apps with a few MB of RAM and a single small binary, instead of the 30–50 MB baseline of Node, Bun or workerd.

**Goals**

- Run standard Hono apps (`export default app`) without Node APIs.
- Keep idle RSS and on-disk size an order of magnitude below Node + Express (targets in Milestones).
- Host several Hono services in one process, each isolated.
- Give apps a real database (SQLite) and password hashing without native npm addons.

## Technology choices

The runtime is built on the following stack.

| Area | Choice |
| --- | --- |
| v1 scope | HTTP, JSON, outbound fetch, database, crypto and multiple services in one process |
| Host language | Rust |
| JS engine | QuickJS-ng via the `rquickjs` crate |
| HTTP server | `tokio` + `hyper`, HTTP/1.1 |
| Database | Embedded SQLite via `rusqlite` (bundled) |
| ORM | Drizzle with its `sqlite-proxy` driver, backed by a host binding |
| Password hashing | Argon2id via the `argon2` crate |
| Isolation unit | One QuickJS runtime per service instance |
| Configuration | TOML file listing sockets, services and bindings |
| Web APIs | Implemented in Rust, reusing LLRT modules where published as crates |
| TLS | Terminated upstream by Caddy or nginx |
| App bundling | esbuild, one ESM file per service |

## Architecture

A single Rust process owns all I/O; each Hono service runs in its own QuickJS runtime(s) and touches the outside world only through host bindings.

&#91;embedded content: host process · 2 services · 3 bindings\]

Arrows show the example config from Multi-service model; each service reaches only the bindings its config grants.

**Request lifecycle**

1. hyper accepts the connection and matches the route (host, then path) to a service.
2. The request waits in that service's queue until an instance is free; a full queue returns `503`.
3. Rust builds a JS `Request` (method, URL, headers, body as a stream) inside that runtime.
4. The runtime calls the bundle's `fetch(request, env, ctx)`; Hono routes it.
5. Awaited bindings (`env.DB`, `env.PASSWORDS`, `fetch`, `env.AUTH`) run in Rust; their Promises resolve back on the JS thread.
6. The returned `Response` is converted to a hyper response and streamed out.
7. `ctx.waitUntil()` work finishes; the instance returns to the pool.

**Event loop**: one tokio runtime for the process; each QuickJS runtime is pinned to its own thread and drives its job queue (`executePendingJob`) whenever a host Promise settles.

## JS API surface

The runtime exposes only the Web-standard globals Hono and its common middlewares need; no `node:*` modules.

| Global | Needed by | Priority |
| --- | --- | --- |
| `Request`, `Response`, `Headers` | Hono core | M1 |
| `URL`, `URLSearchParams` | Hono router, `c.req.query()` | M1 |
| `TextEncoder`, `TextDecoder` | body parsing, JSON | M1 |
| `ReadableStream` (minimal) | `c.body()`, streaming responses | M2 |
| `fetch` (outbound) | app code, HTTP-based APIs | M2 |
| `crypto.getRandomValues`, `crypto.randomUUID` | ids, sessions | M2 |
| `crypto.subtle` (SHA-256, HMAC, PBKDF2) | `hono/jwt`, signed cookies | M3 |
| `atob`, `btoa`, `structuredClone` | misc middlewares | M2 |
| `console`, `queueMicrotask`, `setTimeout`, `clearTimeout` | general | M1 |
| `FormData`, `Blob`, `File` | `c.req.parseBody()`, uploads | M4 |
| `AbortController`, `AbortSignal` | fetch timeouts | M3 |

**Entry contract**: each service bundle has `export default { fetch(request, env, ctx) }`, which a Hono app satisfies as-is. `env` carries the service's bindings; `ctx.waitUntil()` lets work finish after the response.

**Not provided**: `node:fs`, `node:net`, `process`, `Buffer`, `require`, WebAssembly. Libraries that need them won't run.

## Host bindings

Heavy or native work runs in Rust and reaches JS as async functions on `env`, so JS stays business logic only.

**Rule**: every binding call that can block (disk, CPU-heavy hashing, network) runs off the JS thread (`spawn_blocking` or async Rust) and returns a Promise.

### Database: embedded SQLite

```ts
interface D1Like {
  query(sql: string, params: unknown[], method: 'all' | 'get' | 'run' | 'values'): Promise<{ rows: unknown[][] }>
  batch(stmts: { sql: string; params: unknown[] }[]): Promise<{ rows: unknown[][] }[]>
}
```

- Binding declared per service in config, e.g. `DB` pointing at `data/app.sqlite`.
- Drizzle connects through `drizzle-orm/sqlite-proxy`, whose callback calls `env.DB.query(...)`.
- Backed by `rusqlite` (bundled), one connection per service behind a mutex, WAL mode on.
- `batch` runs in one transaction, which also serves Drizzle migrations.
- Two services may not share a database file in v1.

### Password hashing: Argon2id

```ts
interface Passwords {
  hash(password: string): Promise<string>            // PHC string: $argon2id$...
  verify(password: string, phc: string): Promise<boolean>
}
```

- Exposed as `env.PASSWORDS`, backed by the `argon2` crate.
- Default parameters follow OWASP's current recommendation for Argon2id and are configurable.
- Verify uses the parameters embedded in the PHC string, so changing defaults keeps old hashes valid.

### Outbound `fetch`

- Global `fetch` backed by `reqwest` or `hyper-util` client with `rustls`.
- Per-service allowlist of hosts in config; default deny.
- Timeouts and a max response size enforced in Rust.

### Service bindings

- `env.<NAME>.fetch(request)` calls another service in-process, with no network hop. See Multi-service model.

## Multi-service model

One process hosts several Hono services; each service gets its own QuickJS runtime(s), heap limit and bindings, and nothing is shared between them except through explicit service bindings.

**Config**

```toml
[[socket]]
listen = "127.0.0.1:8080"
routes = [
  { host = "api.example.test", service = "api" },
  { path = "/auth/*", service = "auth" },
]

[[service]]
name = "api"
entry = "dist/api.js"
instances = 2            # QuickJS runtimes, one request at a time each
memory_limit_mb = 16     # JS_SetMemoryLimit per runtime
bindings.DB = { sqlite = "data/api.sqlite" }
bindings.AUTH = { service = "auth" }
bindings.API_KEY = { env = "API_KEY" }
fetch_allow = ["api.github.com"]

[[service]]
name = "auth"
entry = "dist/auth.js"
instances = 1
bindings.DB = { sqlite = "data/auth.sqlite" }
bindings.PASSWORDS = { argon2id = {} }
```

**Rules**

- A runtime handles one request at a time; concurrency inside a request comes from awaiting bindings.
- Requests queue per service and go to the next free instance; a queue cap returns `503` when full.
- Service-to-service calls pass `Request`/`Response` objects through Rust; bodies are copied, never shared.
- A runtime that throws an uncaught error or hits its memory limit is discarded and recreated; other services are unaffected.
- Config is read at startup; `SIGHUP` reloads it and swaps services without dropping in-flight requests (M4).

## Build, packaging and CLI

One static binary runs everything; apps are plain ESM bundles next to it or embedded in it.

**App build**

```bash
esbuild src/index.ts --bundle --format=esm --platform=neutral \
  --target=es2023 --outfile=dist/api.js
```

**CLI**

| Command | Does |
| --- | --- |
| `<bin> serve config.toml` | Starts all sockets and services |
| `<bin> serve config.toml --watch` | Recreates a service's runtimes when its bundle changes |
| `<bin> check config.toml` | Loads every bundle, validates bindings, exits |
| `<bin> compile config.toml -o server` | Writes one binary with config and bundles embedded |
| `<bin> run file.js` | Runs a script once, for migrations and tests |

**Bytecode**: `compile` stores QuickJS bytecode instead of source to cut startup parse time.

**Release builds**: `opt-level = "z"` or `"s"`, LTO, `panic = "abort"`, stripped symbols; Linux x86\_64 and aarch64 (musl) plus macOS arm64.

**Observability**: `/__runtime/metrics` on a separate admin socket, exposing RSS, per-runtime heap from `JS_ComputeMemoryUsage`, queue depth and request counts.

## Non-goals and known limitations

The runtime trades CPU speed and npm compatibility for memory; anything that needs Node, native addons or a JIT stays on Node.

**Non-goals**

- Node.js compatibility (`node:*`, `require`, `process`).
- Running Next.js, Prisma, sharp, native `bcrypt` or any native addon.
- WebAssembly (QuickJS has no Wasm engine).
- TLS termination, HTTP/2 and HTTP/3 in v1.
- Postgres or MySQL bindings in v1.
- Sandboxing untrusted code: isolation is per service, not a security boundary against hostile JS.

**Known limitations**

- No JIT: CPU-heavy JS (large JSON transforms, pure-JS crypto, templating at scale) runs many times slower than on V8.
- One request at a time per runtime: throughput scales with `instances`, which also scales memory.
- Pure-JS `bcryptjs` would block a runtime for seconds; use `env.PASSWORDS` instead.
- Debugging: no Chrome DevTools inspector; stack traces and console only.
- Library support is per library: anything touching Node globals at import time fails at load.

## Milestones

Four milestones reach the full v1 scope; each ends with a measured benchmark against the same Hono app on Node and Bun.

| Milestone | Delivers | Done when |
| --- | --- | --- |
| M1: Hello Hono | Rust host, hyper server, one QuickJS runtime, `Request`/`Response`/`Headers`/`URL`, `export default app` | A Hono app with params, JSON in/out and 404/500 handlers passes a request test suite |
| M2: Real apps | Outbound `fetch`, streams, timers, `crypto.randomUUID`, `instances` pool, queue + `503` | Hono's own middleware tests (cors, logger, etag) pass; `oha` load run shows no leaks over 10 min |
| M3: Data and auth | SQLite binding + Drizzle `sqlite-proxy`, Argon2id binding, `crypto.subtle` subset, `hono/jwt` | A sample app with signup/login, migrations and CRUD runs end to end |
| M4: Multi-service | TOML config, several services, service bindings, memory limits, runtime recycling, `compile`, `SIGHUP` reload | Three services in one process; killing one runtime leaves the others serving |

**Performance targets**

| Metric | Target | Compared with |
| --- | --- | --- |
| Idle RSS, 1 service | under 10 MB | Node + Hono, Bun + Hono |
| Extra RSS per added service | under 5 MB | a second Node process |
| Binary size, stripped | under 10 MB | Node, Bun, workerd binaries |
| Cold start to first response | under 20 ms | Node + Hono |

Measurement: `ps -o rss=` after startup and after a 10-minute `oha` run, same machine, same app bundle.
