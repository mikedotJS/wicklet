import { execFileSync, spawn } from 'node:child_process'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import net from 'node:net'
import { tmpdir } from 'node:os'

export const root = new URL('..', import.meta.url).pathname
export const binary = `${root}target/release/wicklet`
export const results = `${root}bench/results`
export const PORT = 18321
export const ADMIN = 18322
export const sleep = (ms) => new Promise((r) => setTimeout(r, ms))
const work = mkdtempSync(`${tmpdir()}/hono-bench-`)
mkdirSync(results, { recursive: true })
process.on('exit', () => rmSync(work, { recursive: true, force: true }))

function runtimeConfig(instances, services = 1) {
  let toml = `[admin]\nlisten = "127.0.0.1:${ADMIN}"\n[[socket]]\nlisten = "127.0.0.1:${PORT}"\nroutes = [{ service = "s0" }]\n`
  for (let i = 0; i < services; i++) {
    toml += `[[service]]\nname = "s${i}"\nentry = "${root}bench/dist/runtime.js"\ninstances = ${instances}\nqueue_capacity = 1024\nbindings.DB = { sqlite = "${work}/s${i}.sqlite" }\n`
  }
  const path = `${work}/config-${instances}-${services}.toml`
  writeFileSync(path, toml)
  return path
}

export const targets = {
  'hono-runtime (1 instance)': () => [binary, ['serve', runtimeConfig(1)]],
  'hono-runtime (4 instances)': () => [binary, ['serve', runtimeConfig(4)]],
  'go + chi': () => [`${root}bench/dist/go-chi`, []],
  'go + chi (1 core)': () => ['env', ['GOMAXPROCS=1', `${root}bench/dist/go-chi`]],
  node: () => ['node', [`${root}bench/dist/node.js`]],
  'node + express': () => ['node', [`${root}bench/express.mjs`]],
  bun: () => ['bun', [`${root}bench/dist/bun.js`]],
  deno: () => ['deno', ['run', '--no-config', '--allow-net', '--allow-env', '--allow-read', '--allow-write', `${root}bench/dist/deno.js`]],
}
export const services = (count) => [binary, ['serve', runtimeConfig(1, count)]]
export const instances = (count) => [binary, ['serve', runtimeConfig(count)]]

/** Resolves with the time to the first complete 200 response. */
export async function start([command, args]) {
  const began = process.hrtime.bigint()
  const child = spawn(command, args, { stdio: 'ignore', env: { ...process.env, PORT: String(PORT), DB_PATH: `${work}/js.sqlite`, NO_COLOR: '1' } })
  for (;;) {
    if (child.exitCode !== null) throw new Error(`${command} exited with ${child.exitCode}`)
    const ok = await new Promise((resolve) => {
      const socket = net.connect(PORT, '127.0.0.1')
      socket.on('connect', () => socket.write('GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n'))
      socket.on('data', (data) => { resolve(String(data).includes(' 200 ')); socket.destroy() })
      socket.on('error', () => resolve(false))
    })
    if (ok) break
    await sleep(0.5)
  }
  return { child, coldMs: Number(process.hrtime.bigint() - began) / 1e6 }
}

export async function stop(child) {
  const gone = new Promise((r) => child.once('exit', r))
  child.kill('SIGTERM')
  const killer = setTimeout(() => child.kill('SIGKILL'), 5000)
  await gone
  clearTimeout(killer)
}

export const rssMiB = (pid) => Number(execFileSync('ps', ['-o', 'rss=', '-p', String(pid)])) / 1024

/** CPU seconds consumed so far. */
export function cpuSeconds(pid) {
  const parts = execFileSync('ps', ['-o', 'time=', '-p', String(pid)], { encoding: 'utf8' }).trim().split(':').map(Number)
  return parts.reduce((total, part) => total * 60 + part, 0)
}

export const median = (values) => [...values].sort((a, b) => a - b)[Math.floor(values.length / 2)]

export function oha(args) {
  return new Promise((resolve, reject) => {
    const child = spawn('oha', ['--no-tui', '--output-format', 'json', ...args])
    let out = ''
    child.stdout.on('data', (d) => (out += d))
    child.on('exit', (code) => (code === 0 ? resolve(JSON.parse(out)) : reject(new Error(`oha exited ${code}`))))
  })
}
