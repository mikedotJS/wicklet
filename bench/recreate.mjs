// Cost of creating a runtime on a running server: crash it, then time the next
// request, which waits for the replacement.
import { writeFileSync, readFileSync, statSync } from 'node:fs'
import { PORT, binary, median, results, root, start, stop } from './lib.mjs'

const RUNS = 30
const config = `${results}/recreate.toml`
writeFileSync(config, `[[socket]]\nlisten = "127.0.0.1:${PORT}"\nroutes = [{ service = "s" }]\n[[service]]\nname = "s"\nentry = "${root}bench/dist/crash.js"\n`)
const { child } = await start([binary, ['serve', config]])
const get = async (path) => (await fetch(`http://127.0.0.1:${PORT}${path}`)).status
const times = []
for (let i = 0; i < RUNS; i++) {
  if ((await get('/__crash')) !== 500) throw new Error('the crash route did not crash')
  const began = performance.now()
  if ((await get('/')) !== 200) throw new Error('not recovered')
  times.push(performance.now() - began)
}
await stop(child)
writeFileSync(`${results}/recreate.json`, JSON.stringify({ runs: RUNS, medianMs: median(times), maxMs: Math.max(...times), bundleKiB: statSync(`${root}bench/dist/crash.js`).size / 1024 }, null, 1))
await import('./report.mjs')
