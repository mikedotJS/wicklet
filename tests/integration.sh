#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."
cargo build --release
(cd example && npm install && npm run build)
target/release/hono-runtime check example/config.toml
target/release/hono-runtime serve example/config.toml &
pid=$!; trap 'kill "$pid" 2>/dev/null || true' EXIT
for i in {1..100}; do if curl -fsS http://127.0.0.1:8080/ >/dev/null 2>&1; then break; fi; sleep .1; done
base=http://127.0.0.1:8080
curl -fsS "$base/hello/world?q=ok" | grep -q 'world'
curl -fsS -H 'content-type: application/json' -d '{"x":42}' "$base/echo" | grep -q '42'
[[ $(curl -s -o /dev/null -w '%{http_code}' "$base/missing") == 404 ]]
[[ $(curl -s -o /dev/null -w '%{http_code}' "$base/error") == 500 ]]
curl -fsS -H 'content-type: application/json' -d '{"name":"test"}' "$base/items"
curl -fsS "$base/items" | grep -q 'test'
curl -fsS "$base/internal" | grep -q 'auth'
curl -fsS -H 'content-type: application/json' -d '{"password":"example"}' "$base/auth/demo" | grep -q 'true'
echo 'integration passed'
