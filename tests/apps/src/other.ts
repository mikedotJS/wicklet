// Target of service bindings.
import { Hono } from 'hono'

const app = new Hono<{ Bindings: Record<string, unknown> }>()
let hits = 0
app.all('/echo', async (c) =>
  c.json({ service: 'other', method: c.req.method, x: c.req.header('x-ask'), body: await c.req.text() }, 200, { 'x-from': 'other' }))
app.get('/env', (c) => c.json({ keys: Object.keys(c.env) }))
app.get('/hits', (c) => c.json({ hits: ++hits, shared: (globalThis as any).marker ?? null }))
export default app
