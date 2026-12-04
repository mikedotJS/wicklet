// Measures every runtime the same way and rewrites BENCHMARKS.md from the raw
// results. `BENCH_SECONDS` sets the length of each load run (default 15).
import { execFileSync } from 'node:child_process'
import { readFileSync, statSync, writeFileSync } from 'node:fs'
import { cpus, totalmem, release } from 'node:os'
import { binary, cpuSeconds, instances, median, oha, PORT, results, root, rssMiB, services, sleep, start, stop, targets } from './lib.mjs'

const seconds = Number(process.env.BENCH_SECONDS ?? 15)
const COLD_RUNS = 30
const CONCURRENCY = 50
const base = `http://127.0.0.1:${PORT}`
const scenarios = {
  json: [`${base}/`],
  params: [`${base}/users/42?q=a`],
  'post json': ['-m', 'POST', '-T', 'application/json', '-d', JSON.stringify({ items: Array.from({ length: 20 }, (_, i) => ({ id: i, label: `item ${i}` })) }), `${base}/echo`],
  sqlite: [`${base}/db/2`],
}
const version = (command, flag = '--version') => execFileSync(command, [flag], { encoding: 'utf8' }).split('\n')[0]
const data = {
  date: new Date().toISOString(),
  machine: `${cpus()[0].model}, ${cpus().length} cores, ${Math.round(totalmem() / 2 ** 30)} GiB, Darwin ${release()}`,
  versions: { 'hono-runtime': version(binary), node: version('node'), bun: version('bun'), deno: version('deno'), oha: version('oha') },
  seconds,
  concurrency: CONCURRENCY,
  sizes: {},
  runtimes: {},
  services: [],
  instances: [],
}
const which = (c) => execFileSync('which', [c], { encoding: 'utf8' }).trim()
for (const [name, path] of Object.entries({ 'hono-runtime': binary, node: process.execPath, bun: which('bun'), deno: which('deno') })) {
  data.sizes[name] = statSync(execFileSync('realpath', [path], { encoding: 'utf8' }).trim()).size / 2 ** 20
}

for (const [name, target] of Object.entries(targets)) {
  console.log(name)
  const cold = []
  const idle = []
  // One discarded run warms the file cache.
  await stop((await start(target())).child)
  for (let i = 0; i < COLD_RUNS; i++) {
    const { child, coldMs } = await start(target())
    cold.push(coldMs)
    if (i < 5) {
      await sleep(1000)
      idle.push(rssMiB(child.pid))
    }
    await stop(child)
  }
  const entry = { coldMs: median(cold), idleMiB: median(idle), scenarios: {} }
  const { child } = await start(target())
  for (const [scenario, args] of Object.entries(scenarios)) {
    const cpuBefore = cpuSeconds(child.pid)
    let peak = 0
    const sampler = setInterval(() => (peak = Math.max(peak, rssMiB(child.pid))), 500)
    const report = await oha(['-z', `${seconds}s`, '-c', String(CONCURRENCY), ...args])
    clearInterval(sampler)
    writeFileSync(`${results}/${name.replace(/[^a-z0-9]+/gi, '-')}-${scenario.replace(' ', '-')}.json`, JSON.stringify(report, null, 1))
    const codes = report.statusCodeDistribution
    const total = Object.values(codes).reduce((a, b) => a + b, 0)
    const p = report.latencyPercentiles
    entry.scenarios[scenario] = {
      rps: report.summary.requestsPerSec,
      p50: p.p50 * 1000, p95: p.p95 * 1000, p99: p.p99 * 1000,
      failed: total - (codes['200'] ?? 0),
      peakMiB: peak,
      cpuPercent: ((cpuSeconds(child.pid) - cpuBefore) / seconds) * 100,
    }
    console.log('  ', scenario, Math.round(report.summary.requestsPerSec), 'req/s')
  }
  await sleep(2000)
  entry.afterLoadMiB = rssMiB(child.pid)
  await stop(child)
  data.runtimes[name] = entry
}

for (const [list, make, counts] of [[data.services, services, [1, 2, 3, 5, 10]], [data.instances, instances, [1, 2, 4, 8, 16]]]) {
  for (const count of counts) {
    const cold = []
    let rss = 0
    for (let i = 0; i < 7; i++) {
      const { child, coldMs } = await start(make(count))
      cold.push(coldMs)
      if (i === 0) {
        await sleep(1000)
        rss = rssMiB(child.pid)
      }
      await stop(child)
    }
    list.push({ count, idleMiB: rss, coldMs: median(cold) })
  }
}
writeFileSync(`${results}/summary.json`, JSON.stringify(data, null, 1))
await import('./report.mjs')
