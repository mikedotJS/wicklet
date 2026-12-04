# Working on hono-runtime

Read [SPEC.md](SPEC.md) (source of truth, do not edit), then
[PROGRESS.md](PROGRESS.md) and [DECISIONS.md](DECISIONS.md).

## Layout

| Path | Holds |
| --- | --- |
| `src/server.rs` | listeners, routing, reload, watch, shutdown |
| `src/pool.rs` | per-service queue and instance threads, grants |
| `src/engine.rs` | one QuickJS runtime: load, dispatch, deadline, recycle conditions |
| `src/host/` | native bindings and Rust↔JS conversions |
| `src/alloc.rs` | heap limit |
| `runtime-js/` | Web classes and entry points; bundled into `src/js/runtime.js` |
| `tests/e2e/` | spawn the real binary with real Hono bundles (`tests/apps/`) |
| `tests/hono-suite/` | Hono's own middleware tests run inside the runtime |
| `bench/` | writes `BENCHMARKS.md`; never edit that file by hand |

## Before committing

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test && cargo test --release
```

After touching `runtime-js/`, rebuild it (`npm run build` there), then
`cargo build --release` and run `tests/hono-suite`.

## Traps

- Release is `panic = "abort"`: any panic kills every service. No `unwrap` on
  anything a request can influence.
- Create JS buffers with `new_copy`, never `TypedArray::new(Vec)`: empty vectors
  are undefined behaviour in rquickjs 0.11 and the memory escapes the heap limit.
- `futures_util::stream::unfold` panics if polled after its end: `fuse()` it.
- Drop order in `Engine`: context before runtime. Never keep `Persistent` values
  or process-global JS state.
- Never hold a `RefCell` borrow across a call into JS.
- Test on Linux too (`rust:1-alpine` from a fresh clone): two bugs only showed
  there or in release builds.
- Add a regression test for every fix. Fix the code, not the test.
