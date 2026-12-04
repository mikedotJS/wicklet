# Lightweight Hono Runtime

Prototype Rust / QuickJS-ng implementing a substantial subset of the supplied specification. **Native build and integration are not verified. Do not deploy in production yet.**

## Run locally

Requires stable Rust with Cargo, C compiler, Node.js 22, npm and curl.

```sh
(cd example && npm install && npm run build)
cargo run --release -- check example/config.toml
cargo run --release -- serve example/config.toml
```

```sh
curl http://127.0.0.1:8080/hello/world?q=ok
curl -H 'content-type: application/json' -d '{"name":"test"}' http://127.0.0.1:8080/items
curl http://127.0.0.1:8080/items
curl http://127.0.0.1:8080/internal
```

The example uses plain Hono default exports, Drizzle SQLite proxy and two services. Its password demo is for local testing only.

## Design

One native thread and QuickJS runtime per instance. A bounded admission semaphore covers queued and active requests, including waitUntil work. Threads share a receiver per service; a worker releases the receiver lock before executing JS. The Rust host schedules asynchronous operations onto Tokio and SQLite/password hashing onto blocking workers. Completion messages wake the JS worker, which drains the QuickJS job queue. SQLite connections are shared by instances of the same service, not by services. Outbound requests use a default-deny exact-host allowlist, no redirects and a 15-second timeout. Request/response bodies currently cross the bridge as JSON byte arrays. A 30-second execution deadline and QuickJS heap limit are applied. Runtime errors cause lazy replacement on the next request. Configuration paths resolve relative to the TOML file.

## Validation

```sh
node --test tests/web.test.cjs
bash tests/integration.sh
```

Five JS shim tests passed under Node 22 using mock host functions. Rust, Cargo and dependency downloads were unavailable in the authoring environment; the native code, actual Hono bundles, Drizzle integration, and load tests remain unverified. GitHub Actions is included to run integration on a real Rust installation. No lockfiles were generated.

## Spec coverage / gaps

- M1: HTTP/1.1, ESM default export, basic Request/Response/Headers/URL, JSON, timers and console implemented; actual Hono integration pending validation.
- M2: bounded queue, instance pool, outbound fetch, random values/UUID, basic readable streams, base64 and waitUntil implemented. Bodies are buffered, **not streamed across HTTP**; URL mutation, streams, structuredClone (JSON only), timer behavior and other Web APIs are incomplete. Timers/background tasks outside active requests are not supported reliably. No official Hono middleware suite or 10-minute load test run.
- M3: SQLite query and transactional batch, Argon2id and sample Drizzle CRUD implemented. Missing WebCrypto subtle, AbortController, JWT, migrations and full signup/login demo. Drizzle get-row shape and BLOB handling require integration coverage.
- M4: multi-service TOML, service bindings, heap limits, runtime recycling and `serve`/`check` implemented. Missing watch, compile/bytecode embedding, run, SIGHUP, metrics/admin socket, multipart APIs and platform packaging.
- Performance targets are unmeasured; thread stacks, buffered byte arrays, TLS and SQLite may prevent meeting them. No claim of production readiness or sandbox security.

Additional implementation choices: 64 queued requests per service by default, 8 MiB HTTP body limit, 30-second execution timeout. Service binding cycles can exhaust pools and time out; avoid cycles. Outbound host filtering is not a DNS/IP SSRF sandbox. Configure trusted destinations only. Argon2 verification accepts PHC costs and needs resource limits before use with untrusted hashes. Configuration and service code must be trusted.

## References

- Original specification included in `SPEC.md`.
- https://docs.rs/rquickjs/0.11.0/rquickjs/
- https://docs.rs/hyper/1/hyper/
- https://docs.rs/rusqlite/0.32/rusqlite/
- https://docs.rs/argon2/0.5/argon2/
