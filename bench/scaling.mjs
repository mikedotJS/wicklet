// What `max_instances` costs and brings: latency of a burst that waits, and
// memory before, during and after it. Needs only Node and a built test app:
//   node scaling.mjs [runtime-binary] [bundle]
import { spawn } from 'node:child_process'
import { mkdtempSync, writeFileSync } from 'node:fs'
import { tmpdir } from 'node:os'

const root = new URL('..', import.meta.url).pathname
const binary = process.argv[2] ?? `${root}target/release/hono-runtime`
const bundle = process.argv[3] ?? `${root}tests/apps/dist/api.js`
const [PORT, ADMIN] = [18331, 18332]
const sleep = (ms) => new Promise((r) => setTimeout(r, ms))

async function metrics() {
  const text = await (await fetch(`http://127.0.0.1:${ADMIN}/__runtime/metrics`)).text()
  const value = (name) => Number(text.match(new RegExp(`^${name}(\\{[^}]*\\})? (\\d+)$`, 'm'))?.[2])
  return { instances: value('runtime_instances'), rssMiB: value('runtime_rss_bytes') / 2 ** 20 }
}

async function server(scaling) {
  const path = `${mkdtempSync(`${tmpdir()}/hono-scaling-`)}/config.toml`
  writeFileSync(path, `[admin]\nlisten = "127.0.0.1:${ADMIN}"\n[[socket]]\nlisten = "127.0.0.1:${PORT}"\nroutes = [{ service = "s" }]\n[[service]]\nname = "s"\nentry = "${bundle}"\nqueue_capacity = 1024\nscale_down_after_ms = 1000\n${scaling}\n`)
  const child = spawn(binary, ['serve', path], { stdio: 'ignore' })
  for (let i = 0; ; i++) {
    try { await metrics(); return child } catch (e) { if (i > 500) throw e; await sleep(10) }
  }
}

/** `concurrency` clients repeating a request that waits `waitMs`. */
/** Kills the server and waits for its ports to be free. */
const stop = (child) => new Promise((r) => { child.once('exit', r); child.kill() })

async function load(concurrency, waitMs, seconds, watch) {
  const latencies = []
  let failed = 0
  const began = performance.now()
  const until = began + seconds * 1000
  const clients = Array.from({ length: concurrency }, async () => {
    while (performance.now() < until) {
      const start = performance.now()
      const response = await fetch(`http://127.0.0.1:${PORT}/sleep/${waitMs}`)
      await response.arrayBuffer()
      if (response.status !== 200) failed++
      latencies.push(performance.now() - start)
    }
  })
  let full, peakMiB = 0
  const sampler = (async () => {
    while (performance.now() < until) {
      const now = await metrics()
      peakMiB = Math.max(peakMiB, now.rssMiB)
      if (watch && now.instances === watch) full ??= performance.now() - began
      await sleep(5)
    }
  })()
  await Promise.all([...clients, sampler])
  latencies.sort((a, b) => a - b)
  const at = (q) => latencies[Math.floor(q * (latencies.length - 1))].toFixed(0)
  return { rps: Math.round(latencies.length / seconds), p50: at(0.5), p99: at(0.99), max: at(1), failed, full, peakMiB }
}

console.log('8 clients, each request waiting 50 ms, 5 s')
for (const [name, scaling] of [['fixed 1', 'instances = 1'], ['fixed 8', 'instances = 8'], ['1 to 8', 'max_instances = 8']]) {
  const child = await server(scaling)
  const r = await load(8, 50, 5, 8)
  console.log(`  ${name.padEnd(8)} ${r.rps} req/s, p50 ${r.p50} ms, p99 ${r.p99} ms, max ${r.max} ms, non-200 ${r.failed}${name === '1 to 8' ? `, 8 instances after ${r.full?.toFixed(0)} ms` : ''}`)
  await stop(child)
}

console.log('memory (MiB), 1 to 8 instances, bursts of 32 clients')
const child = await server('max_instances = 8')
await sleep(1000)
console.log(`  idle before any burst: ${(await metrics()).rssMiB.toFixed(1)}`)
const cycles = Number(process.env.CYCLES ?? 5)
for (let cycle = 1; cycle <= cycles; cycle++) {
  const r = await load(32, 20, 4, 8)
  const deadline = Date.now() + 60_000
  while ((await metrics()).instances > 1) {
    if (Date.now() > deadline) throw new Error('never shrank')
    await sleep(100)
  }
  await sleep(2000)
  console.log(`  burst ${cycle}: peak ${r.peakMiB.toFixed(1)}, back to 1 instance ${(await metrics()).rssMiB.toFixed(1)}, non-200 ${r.failed}`)
}
await stop(child)

// How much of that the load alone costs, without any instance coming or going.
for (const [name, scaling] of [['fixed 1', 'instances = 1'], ['fixed 8', 'instances = 8']]) {
  const fixed = await server(scaling)
  for (let cycle = 1; cycle <= cycles; cycle++) await load(32, 20, 4)
  await sleep(2000)
  console.log(`  ${name}, after the same bursts: ${(await metrics()).rssMiB.toFixed(1)}`)
  await stop(fixed)
}
