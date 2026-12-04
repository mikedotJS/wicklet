// A plain Hono app exercising routing, bodies, middlewares and bindings.
import { Hono } from 'hono'
import { basicAuth } from 'hono/basic-auth'
import { bearerAuth } from 'hono/bearer-auth'
import { bodyLimit } from 'hono/body-limit'
import { getSignedCookie, setCookie, setSignedCookie } from 'hono/cookie'
import { cors } from 'hono/cors'
import { etag } from 'hono/etag'
import { HTTPException } from 'hono/http-exception'
import { jwt, sign } from 'hono/jwt'
import { logger } from 'hono/logger'
import { prettyJSON } from 'hono/pretty-json'
import { requestId } from 'hono/request-id'
import { secureHeaders } from 'hono/secure-headers'
import { stream, streamSSE, streamText } from 'hono/streaming'
import { timeout } from 'hono/timeout'
import { timing } from 'hono/timing'

type Env = {
  Bindings: {
    OTHER: { fetch(input: Request | string, init?: RequestInit): Promise<Response> }
    GREETING: string
    PASSWORDS: { hash(p: string): Promise<string>; verify(p: string, h: string): Promise<boolean> }
  }
}
const app = new Hono<Env>()
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms))

app.use('/mw/*', logger(), cors(), secureHeaders(), requestId(), timing(), prettyJSON())
app.get('/mw/hello', (c) => c.json({ id: c.get('requestId') }))
app.use('/etag/*', etag())
app.get('/etag/page', (c) => c.text('cache me'))
app.use('/basic/*', basicAuth({ username: 'ada', password: 'lovelace' }))
app.get('/basic/in', (c) => c.text('in'))
app.use('/bearer/*', bearerAuth({ token: 's3cret' }))
app.get('/bearer/in', (c) => c.text('in'))
app.use('/limited', bodyLimit({ maxSize: 10 }))
app.post('/limited', async (c) => c.text(await c.req.text()))
app.use('/mw-timeout', timeout(50))
app.get('/mw-timeout', async (c) => { await sleep(300); return c.text('late') })

app.get('/', (c) => c.json({ ok: true }))
app.get('/hello/:name', (c) => c.json({ hello: c.req.param('name'), q: c.req.query('q'), all: c.req.queries('tag') }))
app.get('/url', (c) => c.json({ url: c.req.url, path: c.req.path }))
app.get('/headers', (c) => {
  c.header('x-reply', c.req.header('x-ask') ?? 'none')
  c.header('set-cookie', 'a=1', { append: true })
  c.header('set-cookie', 'b=2', { append: true })
  return c.json(c.req.header())
})
app.on(['GET', 'HEAD'], '/head', (c) => c.text('body of head', 200, { 'x-head': 'yes' }))
app.post('/json', async (c) => c.json({ got: await c.req.json() }, 201))
app.post('/text', async (c) => c.text(await c.req.text()))
app.post('/binary', async (c) => c.body(await c.req.arrayBuffer(), 200, { 'content-type': 'application/octet-stream' }))
app.post('/echo-stream', (c) => new Response(c.req.raw.body, { headers: { 'x-streamed': '1' } }))
app.post('/form', async (c) => {
  const body = await c.req.parseBody()
  const file = body.file as File | undefined
  return c.json({
    name: body.name,
    file: file && { name: file.name, type: file.type, size: file.size, text: await file.text() },
  })
})
app.get('/status/:code', (c) => new Response(null, { status: Number(c.req.param('code')) }))
app.get('/redirect', (c) => c.redirect('/hello/redirected'))
app.get('/env', (c) => c.json({ greeting: c.env.GREETING, keys: Object.keys(c.env).sort() }))

app.get('/stream', (c) =>
  stream(c, async (s) => {
    await s.write(new TextEncoder().encode('first\n'))
    await s.sleep(400)
    await s.write(new TextEncoder().encode('second\n'))
  }))
app.get('/stream-text', (c) => streamText(c, async (s) => { for (const w of ['a', 'b', 'c']) await s.writeln(w) }))
app.get('/sse', (c) =>
  streamSSE(c, async (s) => {
    await s.writeSSE({ data: 'one', event: 'tick', id: '1' })
    await s.writeSSE({ data: 'two' })
  }))
app.get('/forever-stream', (c) =>
  streamText(c, async (s) => {
    let aborted = false
    s.onAbort(() => { aborted = true })
    while (!aborted) { await s.writeln('x'.repeat(1024)); await s.sleep(5) }
  }))

app.post('/password', async (c) => {
  const { password, attempt } = await c.req.json()
  const hash = await c.env.PASSWORDS.hash(password)
  return c.json({ hash, ok: await c.env.PASSWORDS.verify(attempt, hash) })
})
app.post('/password/verify', async (c) => {
  const { password, hash } = await c.req.json()
  try {
    return c.json({ ok: await c.env.PASSWORDS.verify(password, hash) })
  } catch (e) {
    return c.json({ error: (e as Error).message }, 400)
  }
})

app.get('/jwt/token', async (c) => c.json({ token: await sign({ sub: 'ada', exp: Math.floor(Date.now() / 1000) + 60 }, 'key', 'HS256') }))
app.use('/jwt/private', jwt({ secret: 'key', alg: 'HS256' }))
app.get('/jwt/private', (c) => c.json(c.get('jwtPayload' as never)))
app.get('/cookie/set', async (c) => {
  setCookie(c, 'plain', 'v')
  await setSignedCookie(c, 'signed', 'trusted', 'cookie-secret')
  return c.text('ok')
})
app.get('/cookie/get', async (c) => c.json({ signed: await getSignedCookie(c, 'cookie-secret', 'signed') }))

app.all('/service/*', (c) => {
  const url = new URL(c.req.url)
  url.pathname = url.pathname.slice('/service'.length)
  return c.env.OTHER.fetch(new Request(url, c.req.raw))
})

app.get('/sleep/:ms', async (c) => { await sleep(Number(c.req.param('ms'))); return c.text('slept') })

app.get('/error', () => { throw new Error('boom') })
app.get('/http-error', () => { throw new HTTPException(418, { message: 'teapot' }) })
app.notFound((c) => c.json({ error: 'not found' }, 404))
app.onError((err, c) => {
  if (err instanceof HTTPException) return err.getResponse()
  console.error(err.message)
  return c.json({ error: 'internal' }, 500)
})

export default app
