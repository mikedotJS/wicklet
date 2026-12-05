// Fast handlers on a fixed pool of 4 against one growing from 1 to 4,
// alternating rounds.
import { writeFileSync, mkdtempSync } from 'node:fs'
import { tmpdir } from 'node:os'
import { loadavg } from 'node:os'
import { PORT, binary, median, oha, root, start, stop } from './lib.mjs'

const dir = mkdtempSync(`${tmpdir()}/hono-pools-`)
const config = (name, scaling) => {
  const path = `${dir}/${name}.toml`
  writeFileSync(path, `[[socket]]\nlisten = "127.0.0.1:${PORT}"\nroutes = [{ service = "s" }]\n[[service]]\nname = "s"\nentry = "${root}bench/dist/runtime.js"\nqueue_capacity = 1024\nbindings.DB = { sqlite = "${dir}/${name}.sqlite" }\n${scaling}\n`)
  return path
}
const pools = { fixed: config('fixed', 'instances = 4'), growing: config('growing', 'max_instances = 4') }
const out = { fixed: [], growing: [] }
for (let round = 0; round < 8; round++) {
  for (const name of round % 2 ? ['growing', 'fixed'] : ['fixed', 'growing']) {
    const { child } = await start([binary, ['serve', pools[name]]])
    const report = await oha(['-z', '5s', '-c', '50', `http://127.0.0.1:${PORT}/`])
    out[name].push({ rps: report.summary.requestsPerSec, p99: report.latencyPercentiles.p99 * 1000 })
    await stop(child)
  }
}
console.log('load average', loadavg()[0].toFixed(0))
for (const [name, rounds] of Object.entries(out)) {
  console.log(`POOL ${name}: ${Math.round(median(rounds.map((r) => r.rps)))} req/s, p99 ${median(rounds.map((r) => r.p99)).toFixed(1)} ms`)
}
const ratios = out.growing.map((r, i) => r.rps / out.fixed[i].rps)
console.log(`POOL growing/fixed per round: median ${median(ratios).toFixed(3)}, range ${Math.min(...ratios).toFixed(2)}-${Math.max(...ratios).toFixed(2)}`)
