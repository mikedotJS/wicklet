// Outbound fetch. The test passes the upstream origin as ?to=.
import { Hono } from 'hono'

const app = new Hono()
app.all('/proxy', async (c) => {
  try {
    const res = await fetch(c.req.query('to')!, {
      method: c.req.method,
      headers: { 'x-ask': 'proxied' },
      body: ['GET', 'HEAD'].includes(c.req.method) ? undefined : await c.req.arrayBuffer(),
      redirect: (c.req.query('redirect') as RequestRedirect) ?? 'follow',
      signal: c.req.query('abort') ? AbortSignal.timeout(Number(c.req.query('abort'))) : undefined,
    })
    const body = await res.text()
    return c.json({ status: res.status, body, url: res.url, redirected: res.redirected, from: res.headers.get('x-upstream') })
  } catch (e) {
    return c.json({ error: String(e), name: (e as Error).name }, 502)
  }
})
// Passes the upstream response straight through, unbuffered.
app.get('/pipe', (c) => fetch(c.req.query('to')!))
export default app
