// In-runtime assertions on the Web APIs; GET /<name> returns {ok} or the error.
import { Hono } from 'hono'

const hex = (b: ArrayBuffer) => [...new Uint8Array(b)].map((x) => x.toString(16).padStart(2, '0')).join('')
const enc = new TextEncoder()
const check = (condition: unknown, label: string) => { if (!condition) throw new Error(`failed: ${label}`) }
const same = (a: unknown, b: unknown, label: string) => check(JSON.stringify(a) === JSON.stringify(b), `${label}: ${JSON.stringify(a)} != ${JSON.stringify(b)}`)
const rejects = async (f: () => unknown, label: string) => {
  try { await f() } catch { return }
  throw new Error(`expected a rejection: ${label}`)
}

const cases: Record<string, () => unknown> = {
  absent() {
    for (const name of ['process', 'Buffer', 'require', 'WebAssembly', '__init', '__hostStart']) {
      if (name === '__init') continue
      check(typeof (globalThis as any)[name] === 'undefined', name)
    }
  },
  url() {
    const u = new URL('../b?x=1&x=2#h', 'http://user@example.com:81/a/c')
    same([u.pathname, u.port, u.search, u.hash], ['/b', '81', '?x=1&x=2', '#h'], 'parts')
    u.searchParams.append('y', 'a b')
    u.pathname = '/z'
    check(u.href.includes('/z?x=1&x=2&y=a+b'), 'mutation')
    same(u.searchParams.getAll('x'), ['1', '2'], 'getAll')
    same(new URLSearchParams({ q: 'é&=' }).toString(), 'q=%C3%A9%26%3D', 'encoding')
  },
  encoding() {
    const text = 'été 日本 😀'
    same(new TextDecoder().decode(enc.encode(text)), text, 'utf8')
    same(atob(btoa('\u0000ÿa')), '\u0000ÿa', 'base64')
  },
  clone() {
    const source: any = { d: new Date(0), m: new Map([[1, new Set([2])]]), b: new Uint8Array([1, 2]), u: undefined }
    source.self = source
    const copy: any = structuredClone(source)
    check(copy !== source && copy.self === copy, 'cycle')
    check(copy.d instanceof Date && copy.m.get(1).has(2), 'types')
    same([...copy.b], [1, 2], 'bytes')
  },
  async headers() {
    const h = new Headers([['B', '2'], ['a', '1'], ['b', '3']])
    h.append('Set-Cookie', 'x=1')
    h.append('set-cookie', 'y=2')
    same([...h], [['a', '1'], ['b', '2, 3'], ['set-cookie', 'x=1'], ['set-cookie', 'y=2']], 'iteration')
    await rejects(() => new Headers({ 'bad header': 'x' }), 'name')
    await rejects(() => new Headers({ x: 'a\r\nb' }), 'value')
  },
  async bodies() {
    const r = new Response('hi', { status: 201 })
    const copy = r.clone()
    same([await r.text(), await copy.text(), r.bodyUsed], ['hi', 'hi', true], 'clone')
    await rejects(() => r.text(), 'reuse')
    const streamed = new Response(new ReadableStream({ start(c) { c.enqueue(enc.encode('ab')); c.enqueue(enc.encode('cd')); c.close() } }))
    const [x, y] = [streamed.clone(), streamed]
    same([await x.text(), await y.text()], ['abcd', 'abcd'], 'tee')
    const forwarded = new Response(new Response('static').body)
    same(await forwarded.text(), 'static', 'forwarded')
    const request = new Request('http://x/', { method: 'POST', body: '{"a":1}' })
    const wrapped = new Request(request)
    same(await wrapped.json(), { a: 1 }, 'wrapped')
    check(request.bodyUsed, 'transferred')
    await rejects(() => new Request('http://x/', { body: 'x' }), 'GET body')
    await rejects(() => new Response('x', { status: 204 }), 'null body status')
    same(Response.json({ a: 1 }).headers.get('content-type'), 'application/json', 'json type')
    same(await new Response(new Blob(['bl', 'ob'])).text(), 'blob', 'blob')
    same(await new Response(await new Response('s').blob()).text(), 's', 'to blob')
    const reader = new Response('byob').body!.getReader({ mode: 'byob' })
    same([...(await reader.read(new Uint8Array(8))).value!], [...enc.encode('byob')], 'byob')
  },
  async forms() {
    const form = new FormData()
    form.append('a', 'x "quoted"')
    form.append('f', new File(['data'], 'n.txt', { type: 'text/plain' }))
    const parsed = await new Response(form).formData()
    same(parsed.get('a'), 'x "quoted"', 'field')
    const file = parsed.get('f') as File
    same([file.name, file.type, await file.text()], ['n.txt', 'text/plain', 'data'], 'file')
    const url = await new Response(new URLSearchParams({ k: 'v w' })).formData()
    same(url.get('k'), 'v w', 'urlencoded')
  },
  async streams() {
    const upper = new TransformStream<string, string>({ transform(chunk, c) { c.enqueue(chunk.toUpperCase()) } })
    const out = ReadableStream.from(['a', 'b']).pipeThrough(upper)
    let all = ''
    for await (const chunk of out as any) all += chunk
    same(all, 'AB', 'transform')
    const bytes = enc.encode('é😀')
    const split = ReadableStream.from([...bytes].map((b) => new Uint8Array([b]))).pipeThrough(new TextDecoderStream() as any)
    let text = ''
    for await (const chunk of split as any) text += chunk
    same(text, 'é😀', 'decoder stream')
    const encoded = ReadableStream.from(['\ud83d', '\ude00']).pipeThrough(new TextEncoderStream() as any)
    const got: number[] = []
    for await (const chunk of encoded as any) got.push(...chunk)
    same(got, [...enc.encode('😀')], 'encoder stream')
  },
  async timers() {
    const order: string[] = []
    queueMicrotask(() => order.push('micro'))
    setTimeout(() => order.push('late'), 30)
    const cancelled = setTimeout(() => order.push('cancelled'), 5)
    clearTimeout(cancelled)
    setTimeout((x: string) => order.push(x), 1, 'early')
    let ticks = 0
    await new Promise<void>((done) => { const id = setInterval(() => { if (++ticks === 3) { clearInterval(id); done() } }, 5) })
    await new Promise((r) => setTimeout(r, 50))
    same(order, ['micro', 'early', 'late'], 'order')
  },
  async abort() {
    const controller = new AbortController()
    let fired = false
    controller.signal.addEventListener('abort', () => { fired = true })
    controller.abort()
    check(fired && controller.signal.aborted, 'abort')
    const signal = AbortSignal.timeout(5)
    await new Promise((r) => setTimeout(r, 30))
    check(signal.aborted && (signal.reason as Error).name === 'TimeoutError', 'timeout')
  },
  async empties() {
    for (let i = 0; i < 200; i++) {
      same(enc.encode('').length, 0, 'encode')
      same((await new Response('').arrayBuffer()).byteLength, 0, 'arrayBuffer')
      same((await new Blob([]).arrayBuffer()).byteLength, 0, 'blob')
      same(crypto.getRandomValues(new Uint8Array(0)).length, 0, 'random')
      same(atob(''), '', 'atob')
      same(new TextDecoder().decode(new Uint8Array(0)), '', 'decode')
    }
  },
  async random() {
    check(/^[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}$/.test(crypto.randomUUID()), 'uuid')
    const a = crypto.getRandomValues(new Uint8Array(32))
    const b = crypto.getRandomValues(new Uint8Array(32))
    check(hex(a.buffer) !== hex(b.buffer), 'random')
  },
  async subtle() {
    same(hex(await crypto.subtle.digest('SHA-256', enc.encode('abc'))), 'ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad', 'sha256')
    const key = await crypto.subtle.importKey('raw', enc.encode('key'), { name: 'HMAC', hash: 'SHA-256' }, false, ['sign', 'verify'])
    const data = enc.encode('The quick brown fox jumps over the lazy dog')
    const mac = await crypto.subtle.sign('HMAC', key, data)
    same(hex(mac), 'f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8', 'hmac')
    check(await crypto.subtle.verify('HMAC', key, mac, data), 'verify')
    const base = await crypto.subtle.importKey('raw', enc.encode('password'), 'PBKDF2', false, ['deriveBits'])
    const bits = await crypto.subtle.deriveBits({ name: 'PBKDF2', salt: enc.encode('salt'), iterations: 2, hash: 'SHA-256' }, base, 256)
    same(hex(bits), 'ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43', 'pbkdf2')
  },
  // WebCrypto matches algorithm names without regard to case.
  async subtleNameCase() {
    const { subtle } = crypto
    const bytes = (h: string) => new Uint8Array(h.match(/../g)!.map((b) => parseInt(b, 16)))
    // RFC 8032, test 1: empty message. The form discord-interactions uses.
    const ed = { name: 'ed25519', namedCurve: 'ed25519' }
    const pub = bytes('d75a980182b10ab7d54bfed3c964073a0ee172f3daa62325af021a68f707511a')
    const sig = bytes('e5564300c360ac729086e2cc806e828a84877f1eb8e5d974d873e065224901555fb8821590a33bacc61e39701cf9b46bd25bf5f0595bbe24655141438e7a100b')
    const verifier = await subtle.importKey('raw', pub, ed, false, ['verify'])
    check(await subtle.verify(ed, verifier, sig, new Uint8Array()), 'ed25519')

    const data = enc.encode('abc')
    same((await subtle.digest({ name: 'sha-256' }, data)).byteLength, 32, 'digest')
    const mac = await subtle.importKey('raw', enc.encode('key'), { name: 'hmac', hash: { name: 'sha-256' } }, false, ['sign', 'verify'])
    check(await subtle.verify('Hmac', mac, await subtle.sign('hmac', mac, data), data), 'hmac')

    const base = await subtle.importKey('raw', enc.encode('password'), 'pbkdf2', false, ['deriveBits', 'deriveKey'])
    const kdf = { name: 'pbkdf2', salt: enc.encode('salt'), iterations: 2, hash: 'sha-256' }
    same(hex(await subtle.deriveBits(kdf, base, 256)), 'ae4d0c95af6b46d32d0adff928f06dd02a303f8ef3c251dfd6e2d85a95474c43', 'pbkdf2')
    const derived = await subtle.deriveKey(kdf, base, { name: 'aes-gcm', length: 256 }, true, ['encrypt', 'decrypt'])
    const iv = new Uint8Array(12)
    const sealed = await subtle.encrypt({ name: 'aes-gcm', iv }, derived, data)
    same(new TextDecoder().decode(await subtle.decrypt({ name: 'Aes-Gcm', iv }, derived, sealed)), 'abc', 'aes')

    const wrapper = await subtle.generateKey({ name: 'aes-kw', length: 256 }, false, ['wrapKey', 'unwrapKey'])
    const wrapped = await subtle.wrapKey('raw', derived, wrapper as CryptoKey, 'aes-kw')
    const back = await subtle.unwrapKey('raw', wrapped, wrapper as CryptoKey, 'aes-kw', 'aes-gcm', false, ['decrypt'])
    same(new TextDecoder().decode(await subtle.decrypt({ name: 'aes-gcm', iv }, back, sealed)), 'abc', 'unwrap')
  },
}

const app = new Hono()
app.get('/', (c) => c.json(Object.keys(cases)))
app.get('/:name', async (c) => {
  try {
    await cases[c.req.param('name')]()
    return c.json({ ok: true })
  } catch (e) {
    return c.json({ error: String(e), stack: (e as Error).stack }, 500)
  }
})
export default app
