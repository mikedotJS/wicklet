// Runs Hono's own middleware tests inside the runtime.
//   npm test            (needs git and a built target/release/hono-runtime)
import { execFileSync, spawnSync } from 'node:child_process'
import { existsSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs'
import { build } from 'esbuild'

const root = new URL('../..', import.meta.url).pathname
const here = new URL('.', import.meta.url).pathname
const binary = process.env.HONO_RUNTIME ?? `${root}target/release/hono-runtime`
const version = JSON.parse(readFileSync(`${here}../apps/package.json`)).dependencies.hono
const sources = `${root}target/hono-${version}`
const out = `${root}target/hono-suite`

const suites = [
  'basic-auth', 'bearer-auth', 'body-limit', 'cors', 'csrf', 'etag', 'jwt', 'logger',
  'method-override', 'powered-by', 'pretty-json', 'request-id', 'secure-headers',
  'timeout', 'timing', 'trailing-slash',
]

if (!existsSync(sources)) {
  execFileSync('git', ['clone', '-q', '--depth', '1', '--branch', `v${version}`,
    'https://github.com/honojs/hono.git', sources])
}
mkdirSync(out, { recursive: true })

let passed = 0
let problems = 0
for (const name of suites) {
  const entry = `${out}/${name}.entry.js`
  writeFileSync(entry, [
    `import * as shim from ${JSON.stringify(`${here}vitest-shim.js`)}`,
    `import ${JSON.stringify(`${sources}/src/middleware/${name}/index.test.ts`)}`,
    'export default shim.default',
  ].join('\n'))
  // vitest globals: injected for files that do not import them.
  const globals = `${out}/globals.js`
  writeFileSync(globals, `export { describe, it, test, expect, beforeEach, afterEach, beforeAll, afterAll, vi } from ${JSON.stringify(`${here}vitest-shim.js`)}`)
  const bundle = `${out}/${name}.js`
  try {
    await build({
    entryPoints: [entry], bundle: true, format: 'esm', platform: 'neutral', target: 'es2023',
    mainFields: ['module', 'main'], outfile: bundle, logLevel: 'error', inject: [globals],
    alias: { vitest: `${here}vitest-shim.js` }, nodePaths: [`${here}node_modules`],
    jsx: 'automatic', jsxImportSource: `${sources}/src/jsx`,
    define: { 'process.env.NODE_ENV': '"test"' },
    })
  } catch (error) {
    // Test files that import Node modules cannot run here.
    console.log(`${name}: not runnable (${error.errors?.[0]?.text})`)
    continue
  }
  const run = spawnSync(binary, ['run', bundle], { encoding: 'utf8', timeout: 120_000 })
  const result = /RESULT (\d+) (\d+)/.exec(run.stdout)
  if (!result) {
    console.log(`${name}: did not run\n${run.stdout}${run.stderr}`)
    problems++
    continue
  }
  const [, ok, failed] = result.map(Number)
  passed += ok
  console.log(`${name}: ${ok} passed, ${failed} failed`)
  if (failed) {
    problems++
    console.log(run.stdout)
  }
}
console.log(`\n${passed} tests passed, ${problems} suite(s) with unexpected results`)
process.exit(problems ? 1 : 0)
