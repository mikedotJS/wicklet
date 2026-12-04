// Sustained load (default 10 minutes) while sampling RSS and the JS heap: the
// spec's M2 leak check (4 instances), and its "RSS after a 10-minute run"
// measurement with `SOAK_INSTANCES=1`.
import { writeFileSync } from 'node:fs'
import { ADMIN, oha, PORT, results, rssMiB, sleep, start, stop, targets } from './lib.mjs'

const minutes = Number(process.env.SOAK_MINUTES ?? 10)
const instances = Number(process.env.SOAK_INSTANCES ?? 4)
const { child } = await start(targets[instances === 1 ? 'hono-runtime (1 instance)' : 'hono-runtime (4 instances)']())
const samples = []
async function sample(second) {
  const metrics = await (await fetch(`http://127.0.0.1:${ADMIN}/__runtime/metrics`)).text()
  const total = (name) => [...metrics.matchAll(new RegExp(`^${name}\\{[^}]*\\} (\\d+)`, 'gm'))].reduce((a, m) => a + Number(m[1]), 0)
  samples.push({ second, rssMiB: rssMiB(child.pid), heapMiB: total('runtime_heap_bytes') / 2 ** 20, requests: total('runtime_requests_total'), errors: total('runtime_errors_total'), recycles: total('runtime_recycles_total') })
  console.log(JSON.stringify(samples.at(-1)))
}
await sample(0)
let second = 0
const timer = setInterval(() => sample((second += 30)), 30_000)
const reports = []
for (const path of ['/', '/db/2']) {
  reports.push(await oha(['-z', `${(minutes * 60) / 2}s`, '-c', '50', `http://127.0.0.1:${PORT}${path}`]))
}
clearInterval(timer)
await sleep(5000)
await sample(minutes * 60 + 5)
await stop(child)
writeFileSync(`${results}/${instances === 1 ? 'soak1' : 'soak'}.json`, JSON.stringify({ minutes, samples, statusCodes: reports.map((r) => r.statusCodeDistribution) }, null, 1))
await import('./report.mjs')
