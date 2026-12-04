// The public front: no database of its own, it forwards to `auth` and
// `greeter` through service bindings.
import { Hono } from 'hono'
import { cors } from 'hono/cors'
import { etag } from 'hono/etag'
import { streamText } from 'hono/streaming'

const app = new Hono<{ Bindings: { AUTH: ServiceBinding; GREETER: ServiceBinding } }>()
app.use(cors())

app.get('/', etag(), (c) => c.json({ ok: true }))
app.get('/hello/:name', (c) => c.env.GREETER.fetch(c.req.raw))
app.get('/count', (c) =>
  streamText(c, async (stream) => {
    for (let i = 1; i <= 5; i++) {
      await stream.writeln(String(i))
      await stream.sleep(100)
    }
  }))
app.on(['GET', 'POST', 'PUT', 'DELETE'], ['/auth/*', '/notes', '/notes/*'], (c) => c.env.AUTH.fetch(c.req.raw))

export default app
