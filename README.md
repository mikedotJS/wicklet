# Wicklet

A single small binary that serves unmodified [Hono](https://hono.dev) apps with a
few MB of RAM, on Rust, QuickJS-ng, Tokio and Hyper. Specification: [SPEC.md](SPEC.md).
Measured figures: [BENCHMARKS.md](BENCHMARKS.md). State of each feature:
[PROGRESS.md](PROGRESS.md).

It is **not** a sandbox for untrusted code: services are isolated from each
other's bindings, not from a hostile bundle.

## Build

Needs a recent stable Rust (tested with 1.99 and 1.100; no minimum version has
been established) and a C compiler. Node is only needed to bundle apps
and run the tests, never to run the binary.

```sh
cargo install --locked --path .   # puts `wicklet` on your PATH
```

Static Linux binaries (x86_64, aarch64) come from building inside Alpine:

```sh
docker run --rm -v "$PWD:/src" -w /src rust:1-alpine sh -c \
  'apk add --no-cache musl-dev gcc g++ make && cargo build --locked --release'
```

## Run the sample

Three services in one process: a public front, accounts and notes on SQLite, and
a greeter. See [example/](example/).

```sh
cd example && npm ci && npm run build
export JWT_SECRET=$(openssl rand -hex 32) GREETING=Hello
wicklet run dist/migrate.js --config config.toml --service auth
wicklet serve config.toml
```

```sh
curl http://127.0.0.1:8080/hello/Ada
curl -d '{"email":"ada@example.test","password":"analytical engine"}' http://127.0.0.1:8080/auth/signup
curl -d '{"email":"ada@example.test","password":"analytical engine"}' http://127.0.0.1:8080/auth/login
curl -H "authorization: Bearer $TOKEN" -d '{"title":"first"}' http://127.0.0.1:8080/notes
curl http://127.0.0.1:9090/__runtime/metrics
```

## Write an app

```ts
import { Hono } from 'hono'
const app = new Hono<{ Bindings: { DB: Database } }>()
app.get('/', (c) => c.json({ ok: true }))
export default app
```

```sh
esbuild src/index.ts --bundle --format=esm --platform=neutral \
  --main-fields=module,main --target=es2023 --outfile=dist/api.js
```

## Commands

| Command | Does |
| --- | --- |
| `serve config.toml [--watch]` | Starts every socket and service; `--watch` recreates a service when its bundle changes |
| `check config.toml` | Loads every bundle, validates bindings, exits (creates missing database files) |
| `compile config.toml -o server` | One executable with the configuration and bundle bytecode embedded |
| `run file.js [--config c.toml --service s]` | Runs a module once; a default-exported function receives `env` |

Signals: `SIGTERM`/`SIGINT` drain in-flight requests and `waitUntil` work (30 s
at most); `SIGHUP` reloads the configuration and bundles, keeping the running
version if the new one fails.

A compiled `server` takes no arguments, targets the platform it was built on,
reads `env` bindings from its environment, and resolves database and files paths
against its own directory.

## Configuration

Paths are relative to the TOML file. Unknown keys are rejected.

```toml
[admin]                            # optional; keep it private
listen = "127.0.0.1:9090"

[[socket]]
listen = "127.0.0.1:8080"
routes = [                         # host routes win, then the longest path
  { host = "api.example.test", service = "api" },
  { path = "/auth/*", service = "auth" },
]

[[service]]
name = "api"
entry = "dist/api.js"
instances = 1                      # QuickJS runtimes, one request at a time each
max_instances = 8                  # grow up to this while requests wait (default: fixed)
scale_down_after_ms = 60000        # retire one extra instance per quiet period
memory_limit_mb = 16               # heap limit per runtime
queue_capacity = 64                # waiting requests beyond the instances, then 503
timeout_ms = 30000                 # whole request: handler, streaming, waitUntil
max_body_mb = 8                    # request body limit (413)
fetch_allow = []                   # outbound host names; empty denies all
fetch_timeout_ms = 15000
fetch_max_response_mb = 8
bindings.DB = { sqlite = "data/api.sqlite" }
bindings.PASSWORDS = { argon2id = {} }   # memory_kib, iterations, parallelism
bindings.AUTH = { service = "auth" }
bindings.API_KEY = { env = "API_KEY" }
bindings.UPLOADS = { files = "data/uploads" }
```

## Bindings

| Binding | API |
| --- | --- |
| `sqlite` | `env.DB.query(sql, params?, method?)` → `{ rows }`; `env.DB.batch([{ sql, params?, method? }])` in one transaction. `method`: `all` (default), `values`, `run`, `get` (`rows` is then the row itself or `undefined`, as Drizzle's `sqlite-proxy` expects) |
| `argon2id` | `env.PASSWORDS.hash(password)` → PHC string; `verify(password, phc)` → boolean |
| `service` | `env.AUTH.fetch(request)`, in process; cycles are refused at startup |
| `env` | the variable's value, as a string |
| `files` | `env.UPLOADS.put(key, value)` → `{ key, size }`; `get(key)` → a body (`text()`, `json()`, `bytes()`, `arrayBuffer()`, `body`) with `size` and `modified`, or `null`; `delete(key)` → boolean; `list(prefix?)` → `{ objects: [{ key, size, modified }], truncated }` |

A `files` binding is one directory. Keys are relative paths (`avatars/ada.png`);
parent directories are created. `put` takes a string, bytes, `Blob` or
`ReadableStream`, streams it to disk and replaces the file atomically. Uploads
are bounded by `max_body_mb`:

```ts
app.put('/avatars/:id', async (c) => c.json(await c.env.UPLOADS.put(`avatars/${c.req.param('id')}`, c.req.raw.body!)))
app.get('/avatars/:id', async (c) => {
  const file = await c.env.UPLOADS.get(`avatars/${c.req.param('id')}`)
  return file ? new Response(file.body, { headers: { 'content-type': 'image/png' } }) : c.notFound()
})
```

No content type is stored. Keys are at most 1024 bytes and 32 levels deep;
`list` returns at most 1000 files.

Drizzle works through `drizzle-orm/sqlite-proxy`, including `batch` and
`transaction`. Its file-based migrator needs Node: embed the SQL instead, as
[example/src/migrate.ts](example/src/migrate.ts) does.

## What the runtime provides

`Request`, `Response`, `Headers`, `FormData`, `Blob`, `File`, `fetch`, `URL`,
`URLSearchParams`, `TextEncoder`/`Decoder` and their streams, WHATWG streams
(`ReadableStream`, `WritableStream`, `TransformStream`), `AbortController`,
`Event`, `EventTarget`, `DOMException`, `crypto` (`randomUUID`,
`getRandomValues`, `subtle`), `atob`, `btoa`, `structuredClone`, `console`,
timers, `queueMicrotask`.

Not provided: `node:*`, `require`, `process`, `Buffer`, `WebAssembly`,
`CompressionStream` (so not `hono/compress`: compress at the reverse proxy).

## Behaviour to know

- One request at a time per runtime. Throughput scales with `instances`.
- With `max_instances`, an instance is added once a request has waited 10 ms
  or the queue has not emptied for 10 ms; requests wait in the queue while it
  loads. A hiccup can add an instance that was not needed, kept for one quiet
  period. Once not all of
  them have been needed for `scale_down_after_ms`, one is retired per such
  period, never below `instances`. Module state differs between instances and
  is lost with them: keep it in a database. Plan memory for the worst case,
  `max_instances × memory_limit_mb` per service plus the runtimes themselves.
  **Memory is mostly not returned after a spike**: retired instances' threads
  are gone but their memory largely stays in the process, probably the system
  allocator's doing. Measured with a small app, 1 → 8 → 1 instances (MiB):

  | | idle | peak | after the spike | fixed 1 | fixed 8 |
  |---|---:|---:|---:|---:|---:|
  | Linux musl aarch64 | 6 | 25 | 19–21 | 8 | 25 |
  | macOS arm64 | 8 | 29 | usually 26–29 | 12 | 26 |

  "Fixed" is after the same load. It does not keep growing over repeated spikes.
  On macOS, scaling saves little memory once there has been a spike.
- The queue holds `queue_capacity` requests beyond `max_instances`.
- A runtime is discarded and rebuilt after an uncaught error, a timeout or
  hitting its memory limit, even if the app caught the error. Module state is
  lost then.
- Timers started by a request are cancelled once its response and `waitUntil`
  work are done.
- A long stream (SSE) holds its instance and is cut at `timeout_ms`. A client
  reading a streamed response slowly holds it too.
- Uploads must keep up: 10 s for the first 64 KiB, then at least 16 KiB/s on
  average.
- Database queries you do not `await` still run before the instance takes its
  next request.
- Put Caddy or nginx in front for TLS, compression and request buffering. Plain
  HTTP/1.1 only; `request.url` always says `http:`.

## Security limits

- Bundles and configuration must be trusted.
- The write timeout only catches a client that **stops** reading: it fires after
  10 s without any write progress (observed to take up to 45 s on macOS loopback,
  apparently as socket buffers grow). A client reading a trickle is never cut
  off and keeps its response in memory and a connection slot; put a reverse
  proxy that buffers responses in front.
- `fetch_allow` matches host names, on any port, and applies to every redirect.
  It does not pin DNS answers: an allowed name that resolves to a private
  address is reached.
- SQLite bindings cannot `ATTACH`, `VACUUM INTO` or load extensions; statements
  are interrupted after 10 s and results capped at 32 MiB.
- `crypto.subtle` runs on the JS thread and cannot be interrupted mid-call: do
  not let clients choose PBKDF2 iteration counts.
- A `files` binding cannot reach outside its directory (`cap-std`), nor share it
  with another binding, a database, a bundle or the configuration: startup
  refuses such a layout. Keys come from your app: do not let a client choose
  one without checking whose file it is.
- An upload more than 64 MiB over `max_body_mb` gets a reset connection
  instead of a 413.
- There is **no disk quota**. A service that fills the disk breaks every
  service's database writes.
- A process killed during an upload leaves a hidden `.upload-*` file behind,
  never removed automatically.
- A bug that panics the host process takes every service down
  (`panic = "abort"`): run it under a supervisor.

## Tests

```sh
cargo test                       # unit + end-to-end against the real binary
cargo test --release
cargo build --release && (cd tests/hono-suite && npm ci && npm test)
# the Go + chi baseline also needs a Go toolchain
cargo build --release && (cd bench && npm ci && npm run bench && npm run soak)
```

After editing `runtime-js/`: `(cd runtime-js && npm ci && npm run build)` and
commit `src/js/runtime.js`.
