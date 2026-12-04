// A previous binary against the current build, alternating rounds so that
// background activity falls on both: node compare.mjs <old-binary>
import { loadavg } from 'node:os'
import { PORT, instances, median, oha, rssMiB, sleep, start, stop } from './lib.mjs'

const old = process.argv[2]
if (!old) throw new Error('usage: node compare.mjs <old-binary>')
const base = `http://127.0.0.1:${PORT}`
const scenarios = {
  json: [`${base}/`],
  params: [`${base}/users/42?q=a`],
  post: ['-m', 'POST', '-T', 'application/json', '-d', JSON.stringify({ items: Array.from({ length: 20 }, (_, i) => ({ id: i })) }), `${base}/echo`],
  sqlite: [`${base}/db/2`],
}
const out = { before: { idle: [] }, after: { idle: [] } }
const load = []
for (let round = 0; round < 8; round++) {
  for (const name of round % 2 ? ['after', 'before'] : ['before', 'after']) {
    const [binary, args] = instances(1)
    const { child } = await start([name === 'before' ? old : binary, args])
    await sleep(500)
    out[name].idle.push(rssMiB(child.pid))
    for (const [scenario, extra] of Object.entries(scenarios)) {
      const report = await oha(['-z', '4s', '-c', '50', ...extra])
      ;(out[name][scenario] ??= []).push(report.summary.requestsPerSec)
    }
    await stop(child)
  }
  load.push(Math.round(loadavg()[0]))
}
console.log('load average per round', load.join(', '))
for (const key of ['idle', ...Object.keys(scenarios)]) {
  const ratios = out.after[key].map((v, i) => v / out.before[key][i])
  console.log(key.padEnd(7), 'before', median(out.before[key]).toFixed(1), 'after', median(out.after[key]).toFixed(1),
    '| after/before median', median(ratios).toFixed(3), 'range', Math.min(...ratios).toFixed(2), '-', Math.max(...ratios).toFixed(2))
}
