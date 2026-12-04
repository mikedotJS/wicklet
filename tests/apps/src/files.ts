// The `files` binding, driven by the end-to-end tests.
import { Hono } from 'hono'

type Listing = { objects: { key: string; size: number; modified: Date }[]; truncated: boolean }
type Stored = { size: number; modified: Date; body: ReadableStream<Uint8Array>; text(): Promise<string>; json(): Promise<unknown>; bytes(): Promise<Uint8Array> }
type Files = {
  get(key: string): Promise<Stored | null>
  put(key: string, value: unknown): Promise<{ key: string; size: number }>
  delete(key: string): Promise<boolean>
  list(prefix?: string): Promise<Listing>
}

const app = new Hono<{ Bindings: { FILES: Files } }>()
const key = (url: string) => decodeURIComponent(new URL(url).searchParams.get('key')!)

app.put('/file', async (c) => c.json(await c.env.FILES.put(key(c.req.url), c.req.raw.body ?? '')))
app.get('/file', async (c) => {
  const file = await c.env.FILES.get(key(c.req.url))
  if (!file) return c.text('missing', 404)
  return new Response(file.body, { headers: { 'x-size': String(file.size) } })
})
app.delete('/file', async (c) => c.json(await c.env.FILES.delete(key(c.req.url))))
app.get('/list', async (c) => c.json(await c.env.FILES.list(c.req.query('prefix'))))

// Every accepted kind of value, and every way of reading one back.
app.get('/kinds', async (c) => {
  const files = c.env.FILES
  await files.put('kinds/string', 'été')
  await files.put('kinds/bytes', new Uint8Array([0, 1, 255]))
  await files.put('kinds/buffer', new Uint8Array([2, 3]).buffer)
  await files.put('kinds/blob', new Blob(['{"a":', '1}']))
  await files.put('kinds/stream', new Response('streamed').body)
  await files.put('kinds/empty', '')
  const read = async (name: string) => (await files.get(`kinds/${name}`))!
  const rejected = await files.put('kinds/nothing', null).then(() => false, () => true)
  return c.json({
    string: await (await read('string')).text(),
    bytes: [...(await (await read('bytes')).bytes())],
    buffer: [...(await (await read('buffer')).bytes())],
    blob: await (await read('blob')).json(),
    stream: await (await read('stream')).text(),
    empty: [(await read('empty')).size, await (await read('empty')).text()],
    dated: (await read('string')).modified.getTime() > 1_600_000_000_000,
    missing: await files.get('kinds/nope'),
    directory: await files.get('kinds'),
    deleted: [await files.delete('kinds/empty'), await files.delete('kinds/empty')],
    rejected,
  })
})

// Each call must fail; the answer lists what each one did.
app.get('/escape', async (c) => {
  const results: Record<string, string> = {}
  for (const path of ['../outside.txt', 'a/../../outside.txt', '/etc/hosts', 'link/outside.txt', 'filelink', '', 'dir/', '.upload-x', '.UPLOAD-x', 'a/.Upload-x', 'a\0b']) {
    for (const [op, run] of Object.entries({
      get: () => c.env.FILES.get(path),
      put: () => c.env.FILES.put(path, 'owned'),
      delete: () => c.env.FILES.delete(path),
    })) {
      try {
        const value = await run()
        results[`${op} ${path}`] = `allowed: ${JSON.stringify(value)}`
      } catch {
        results[`${op} ${path}`] = 'denied'
      }
    }
  }
  return c.json(results)
})

// A client-sized key must not take the process down, however deep it is.
app.get('/deep', async (c) => {
  const keys = {
    deep: `${'e/'.repeat(6000)}x`,
    long: 'x'.repeat(1025),
    levels: `${'e/'.repeat(32)}x`,
    deepest: `${'e/'.repeat(31)}x`,
  }
  const results: Record<string, boolean> = {}
  for (const [name, path] of Object.entries(keys)) {
    results[name] = await c.env.FILES.put(path, 'x').then(() => true, () => false)
  }
  return c.json(results)
})
// More directories than a process may usually hold open at once.
app.get('/many', async (c) => {
  for (let i = 0; i < 400; i++) await c.env.FILES.put(`many/d${i}/x`, '')
  return c.text('ok')
})

// A reader opened before an overwrite keeps seeing the old content.
app.get('/replace', async (c) => {
  await c.env.FILES.put('replaced', 'old '.repeat(100_000))
  const before = (await c.env.FILES.get('replaced'))!
  await c.env.FILES.put('replaced', 'new')
  const old = await before.text()
  return c.json({ old: [old.length, old.slice(0, 4)], new: await (await c.env.FILES.get('replaced'))!.text() })
})

app.get('/unawaited', (c) => {
  c.env.FILES.put('unawaited', 'x'.repeat(1_000_000))
  return c.text('ok')
})
// A source that fails part way, and one that never ends.
app.get('/broken', async (c) => {
  const body = new ReadableStream({
    start(controller) { controller.enqueue(new Uint8Array(10)) },
    pull(controller) { controller.error(new Error('source failed')) },
  })
  const outcome = await c.env.FILES.put('broken', body).then(() => 'stored', (e: Error) => e.message)
  return c.text(outcome)
})
app.get('/endless', async (c) => {
  const body = new ReadableStream({
    async pull(controller) {
      await new Promise((resolve) => setTimeout(resolve, 20))
      controller.enqueue(new Uint8Array(1024))
    },
  })
  await c.env.FILES.put('endless', body)
  return c.text('unexpected')
})
// Holds `n` files open without reading them.
app.get('/hold', async (c) => {
  await c.env.FILES.put('held', 'x'.repeat(200_000))
  const open = []
  try {
    for (let i = 0; i < Number(c.req.query('n')); i++) open.push(await c.env.FILES.get('held'))
  } catch (e) {
    return c.json({ opened: open.length, error: (e as Error).message })
  }
  return c.json({ opened: open.length })
})

app.onError((e, c) => c.json({ error: e.message }, 500))
export default app
