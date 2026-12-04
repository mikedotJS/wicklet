// Misbehaving handlers.
import { Hono } from 'hono'

const app = new Hono()
let generation = Math.floor(Math.random() * 1e9)
const hoard: unknown[] = []

app.get('/generation', (c) => c.json({ generation }))
app.post('/generation', async (c) => c.text(await c.req.text()))
app.get('/spin', () => { for (;;) {} })
app.get('/await-spin', async () => { for (;;) await null })
app.get('/microtask-spin', () => new Promise(() => { const again = () => queueMicrotask(again); again() }))
app.get('/never', () => new Promise<Response>(() => {}))
app.get('/stack', (c) => { const f = (): number => f() + 1; return c.json(f()) })
// Hono's onError catches the out-of-memory error; the host must still notice.
app.get('/oom', () => { for (;;) hoard.push(new Array(10_000).fill(hoard.length)) })
app.get('/oom-bytes', () => { for (;;) hoard.push(new Uint8Array(1 << 20)) })
// Calls native Web APIs at the edge of the heap limit: each must fail as a JS
// error, never take the process down.
app.get('/brink/:slack', async (c) => {
  const keep: unknown[] = []
  try { for (;;) keep.push(new Uint8Array(64 * 1024)) } catch {}
  try { for (;;) keep.push({ a: [1, 2, 3] }) } catch {}
  keep.length = Math.max(0, keep.length - Number(c.req.param('slack')))
  const enc = new TextEncoder()
  const work = [
    () => enc.encode('x'.repeat(5000)),
    () => new TextDecoder().decode(new Uint8Array(5000)),
    () => new URL('http://example.com/a?b=1').searchParams.get('b'),
    () => crypto.randomUUID(),
    () => crypto.getRandomValues(new Uint8Array(4096)),
    () => crypto.subtle.digest('SHA-256', new Uint8Array(5000)),
    () => atob(btoa('y'.repeat(3000))),
    () => new Blob(['z'.repeat(5000)]).arrayBuffer(),
    () => new Headers({ a: 'b' }),
    () => new Response('r'.repeat(5000)).text(),
    () => structuredClone({ m: new Map([[1, 2]]) }),
    () => new AbortController().abort(),
    () => console.log('brink', { nested: [keep.length] }),
    () => setTimeout(() => {}, 1),
  ]
  for (let round = 0; round < 30; round++) {
    for (const task of work) {
      try { keep.push(await task()) } catch {}
    }
  }
  return c.text('survived')
})
app.get('/timer-throws', (c) => {
  setTimeout(() => { throw new Error('later') }, 5)
  return new Promise<Response>((r) => setTimeout(() => r(c.text('answered')), 40))
})
// Leaves timers, a pending promise and a stream behind, then gets discarded.
app.get('/leftovers', (c) => {
  setTimeout(() => {}, 60_000)
  setInterval(() => {}, 1_000)
  AbortSignal.timeout(60_000)
  new Promise(() => {})
  new ReadableStream({ pull: () => new Promise(() => {}) }).getReader().read()
  return c.text('left')
})
app.get('/wait-until', (c) => {
  c.executionCtx.waitUntil((async () => {
    await new Promise((r) => setTimeout(r, 200))
    console.log('wait-until finished')
  })())
  c.executionCtx.waitUntil(Promise.reject(new Error('background failure')))
  return c.text('now')
})
app.get('/unhandled', (c) => { Promise.reject(new Error('floating')); return c.text('ok') })
let ticks = 0
app.get('/start-ticking', (c) => {
  setInterval(() => ticks++, 5)
  AbortSignal.timeout(60_000)
  return c.text('ticking')
})
app.get('/ticks', async (c) => {
  await new Promise((r) => setTimeout(r, 50))
  return c.json({ ticks })
})
app.get('/huge', () => new Response(new Uint8Array(8 << 20)))
app.get('/leak', (c) => c.text('x'.repeat(100_000)))

// No onError for this one: the rejection reaches the host.
const bare = {
  async fetch(request: Request, env: unknown, ctx: ExecutionContext) {
    const path = new URL(request.url).pathname
    if (path === '/uncaught') throw new Error('nobody catches this')
    if (path === '/not-a-response') return 'text' as unknown as Response
    if (path === '/broken-stream') {
      let sent = false
      return new Response(new ReadableStream({
        pull(controller) {
          if (sent) throw new Error('mid-stream')
          sent = true
          controller.enqueue(new TextEncoder().encode('partial'))
        },
      }))
    }
    return app.fetch(request, env as never, ctx as never)
  },
}
export default bare
