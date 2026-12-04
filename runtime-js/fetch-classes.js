// Headers, FormData, Request and Response. LLRT's fetch classes cannot stream
// (`Response.body` is always undefined), so these are the runtime's own.
import { ReadableStream } from 'web-streams-polyfill'

const encoder = new TextEncoder()
const decoder = new TextDecoder()

// Set once by `init`: parses multipart bodies natively.
let parseMultipart
export const useMultipartParser = (fn) => { parseMultipart = fn }

const TOKEN = /^[!#$%&'*+.^_`|~0-9a-z-]+$/
const normalize = (name) => {
  name = String(name).toLowerCase()
  if (!TOKEN.test(name)) throw new TypeError(`Invalid header name: ${name}`)
  return name
}
const isPadding = (c) => c === 32 || c === 9 || c === 10 || c === 13
const clean = (value) => {
  // Not a regex: `[ ]+$` backtracks quadratically on a long run of spaces.
  value = String(value)
  let start = 0
  let end = value.length
  while (start < end && isPadding(value.charCodeAt(start))) start++
  while (end > start && isPadding(value.charCodeAt(end - 1))) end--
  value = value.slice(start, end)
  if (/[\r\n\0]|[^\u0000-ÿ]/.test(value)) throw new TypeError('Invalid header value')
  return value
}

export class Headers {
  #list = []
  constructor(init) {
    if (init === undefined) return
    if (init === null || typeof init !== 'object') throw new TypeError('Invalid headers')
    if (init instanceof Headers) this.#list = init.#list.map((pair) => [pair[0], pair[1]])
    else if (typeof init[Symbol.iterator] === 'function') {
      for (const pair of init) {
        const [name, value, ...rest] = pair
        if (value === undefined || rest.length) throw new TypeError('Invalid header pair')
        this.append(name, value)
      }
    } else for (const name of Object.keys(init)) this.append(name, init[name])
  }
  append(name, value) { this.#list.push([normalize(name), clean(value)]) }
  set(name, value) {
    name = normalize(name)
    value = clean(value)
    const at = this.#list.findIndex((pair) => pair[0] === name)
    if (at < 0) this.#list.push([name, value])
    else {
      this.#list[at][1] = value
      this.#list = this.#list.filter((pair, i) => i <= at || pair[0] !== name)
    }
  }
  delete(name) {
    name = normalize(name)
    this.#list = this.#list.filter((pair) => pair[0] !== name)
  }
  has(name) {
    name = normalize(name)
    return this.#list.some((pair) => pair[0] === name)
  }
  get(name) {
    name = normalize(name)
    let found = null
    for (const pair of this.#list) {
      if (pair[0] === name) found = found === null ? pair[1] : `${found}, ${pair[1]}`
    }
    return found
  }
  getSetCookie() { return this.#list.filter((p) => p[0] === 'set-cookie').map((p) => p[1]) }
  *entries() {
    const names = [...new Set(this.#list.map((p) => p[0]))].sort()
    for (const name of names) {
      if (name === 'set-cookie') for (const value of this.getSetCookie()) yield [name, value]
      else yield [name, this.get(name)]
    }
  }
  *keys() { for (const [name] of this.entries()) yield name }
  *values() { for (const [, value] of this.entries()) yield value }
  [Symbol.iterator]() { return this.entries() }
  forEach(callback, thisArg) {
    for (const [name, value] of this.entries()) callback.call(thisArg, value, name, this)
  }
  /** Pairs as sent on the wire. */
  static pairs(headers) { return headers.#list }
}

export class FormData {
  #list = []
  static #entry(name, value, filename) {
    if (value instanceof Blob) {
      if (!(value instanceof File) || filename !== undefined) {
        value = new File([value], filename ?? 'blob', { type: value.type })
      }
    } else value = String(value)
    return [String(name), value]
  }
  append(name, value, filename) { this.#list.push(FormData.#entry(name, value, filename)) }
  set(name, value, filename) {
    const entry = FormData.#entry(name, value, filename)
    const at = this.#list.findIndex((e) => e[0] === entry[0])
    this.#list = this.#list.filter((e, i) => i === at || e[0] !== entry[0])
    if (at < 0) this.#list.push(entry)
    else this.#list[this.#list.indexOf(this.#list.find((e) => e[0] === entry[0]))] = entry
  }
  delete(name) { this.#list = this.#list.filter((e) => e[0] !== String(name)) }
  get(name) { return this.#list.find((e) => e[0] === String(name))?.[1] ?? null }
  getAll(name) { return this.#list.filter((e) => e[0] === String(name)).map((e) => e[1]) }
  has(name) { return this.#list.some((e) => e[0] === String(name)) }
  *entries() { for (const [k, v] of this.#list) yield [k, v] }
  *keys() { for (const [k] of this.#list) yield k }
  *values() { for (const [, v] of this.#list) yield v }
  [Symbol.iterator]() { return this.entries() }
  forEach(callback, thisArg) {
    for (const [name, value] of this.#list) callback.call(thisArg, value, name, this)
  }
}

function multipart(form) {
  const boundary = `----hono-runtime-${crypto.randomUUID()}`
  const quote = (s) => s.replace(/\r/g, '%0D').replace(/\n/g, '%0A').replace(/"/g, '%22')
  const parts = []
  for (const [name, value] of form) {
    parts.push(`--${boundary}\r\ncontent-disposition: form-data; name="${quote(name)}"`)
    if (typeof value === 'string') parts.push(`\r\n\r\n${value}\r\n`)
    else {
      parts.push(`; filename="${quote(value.name)}"\r\ncontent-type: ${value.type || 'application/octet-stream'}\r\n\r\n`, value, '\r\n')
    }
  }
  parts.push(`--${boundary}--\r\n`)
  return [new Blob(parts), `multipart/form-data; boundary=${boundary}`]
}

// A stream built over bytes we already hold keeps them here, so that
// `new Response(res.body, res)` (common in middleware) stays unstreamed.
const BYTES = Symbol('bytes')

function bytesStream(bytes) {
  const stream = new ReadableStream({
    type: 'bytes',
    pull(controller) {
      if (stream[BYTES] === undefined) return
      stream[BYTES] = undefined
      if (bytes.byteLength) controller.enqueue(bytes.slice())
      controller.close()
      controller.byobRequest?.respond(0)
    },
  }, { highWaterMark: 0 })
  stream[BYTES] = bytes
  return stream
}

// `read` is a native `() => Promise<Uint8Array | null>`.
function nativeStream(read, onRead) {
  return new ReadableStream({
    type: 'bytes',
    async pull(controller) {
      onRead()
      const chunk = await read()
      if (chunk === null) {
        controller.close()
        controller.byobRequest?.respond(0)
      } else controller.enqueue(chunk)
    },
  }, { highWaterMark: 0 })
}

export const asBytes = (chunk) => {
  if (chunk instanceof Uint8Array) return chunk
  if (chunk instanceof ArrayBuffer) return new Uint8Array(chunk)
  if (ArrayBuffer.isView(chunk)) return new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength)
  throw new TypeError('Stream chunks must be bytes')
}

function concat(chunks, length) {
  if (chunks.length === 1) return chunks[0]
  const out = new Uint8Array(length)
  let offset = 0
  for (const chunk of chunks) {
    out.set(chunk, offset)
    offset += chunk.byteLength
  }
  return out
}

/** Wraps a native reader as a body source. */
export const nativeSource = (read) => ({ read })

// Body sources: null, Uint8Array (never mutated), Blob, ReadableStream or
// `{ read }`. Returns the source and the content type it implies.
function extract(body) {
  if (body === null || body === undefined) return [null, null]
  if (typeof body === 'string') return [encoder.encode(body), 'text/plain;charset=UTF-8']
  if (body instanceof URLSearchParams) {
    return [encoder.encode(body.toString()), 'application/x-www-form-urlencoded;charset=UTF-8']
  }
  if (body instanceof FormData) return multipart(body)
  if (body instanceof Blob) return [body, body.type || null]
  if (body instanceof ArrayBuffer) return [new Uint8Array(body.slice(0)), null]
  if (ArrayBuffer.isView(body)) return [asBytes(body).slice(), null]
  if (body instanceof ReadableStream) {
    if (body.locked) throw new TypeError('Body stream is locked')
    return [body[BYTES] ?? body, null]
  }
  if (typeof body.read === 'function') return [body, null]
  if (typeof body[Symbol.asyncIterator] === 'function') return [ReadableStream.from(body), null]
  return [encoder.encode(String(body)), 'text/plain;charset=UTF-8']
}

class Body {
  #source = null
  #stream = null
  #used = false

  _setBody(source) { this.#source = source }

  get body() {
    const source = this.#source
    if (source === null) return null
    if (this.#stream === null) {
      if (source instanceof ReadableStream) this.#stream = source
      else if (source instanceof Uint8Array) this.#stream = bytesStream(source)
      else if (source instanceof Blob) {
        this.#stream = ReadableStream.from((async function* () {
          yield new Uint8Array(await source.arrayBuffer())
        })())
      } else this.#stream = nativeStream(source.read, () => { this.#used = true })
    }
    return this.#stream
  }

  get bodyUsed() {
    if (this.#used) return true
    // A byte-backed stream that was drained through `.body`.
    return this.#source instanceof Uint8Array && this.#stream !== null && this.#stream[BYTES] === undefined
  }

  /** For the host: bytes or null when the body is already in memory. */
  _static() {
    if (this.#source === null) return null
    if (this.#source instanceof Uint8Array && !this.bodyUsed && !this.#stream?.locked) {
      return this.#source
    }
    return undefined
  }

  async _consume() {
    const source = this.#source
    if (source === null) return new Uint8Array()
    if (this.bodyUsed || this.#stream?.locked) throw new TypeError('Body already used')
    this.#used = true
    if (this.#stream === null) {
      if (source instanceof Uint8Array) return source.slice()
      if (source instanceof Blob) return new Uint8Array(await source.arrayBuffer())
    }
    const chunks = []
    let length = 0
    const add = (chunk) => {
      chunk = asBytes(chunk)
      chunks.push(chunk)
      length += chunk.byteLength
    }
    if (this.#stream === null && !(source instanceof ReadableStream)) {
      for (let chunk; (chunk = await source.read()) !== null;) add(chunk)
    } else {
      const reader = this.body.getReader()
      for (;;) {
        const { value, done } = await reader.read()
        if (done) break
        add(value)
      }
    }
    return concat(chunks, length)
  }

  /** The body for a clone; tees streams. */
  _fork() {
    if (this.bodyUsed || this.#stream?.locked) throw new TypeError('Body already used')
    const source = this.#source
    if (source === null || source instanceof Uint8Array || source instanceof Blob) return source
    const [mine, theirs] = this.body.tee()
    this.#source = mine
    this.#stream = mine
    return theirs
  }

  /** Hands the body over to a new object (`new Request(request)`). */
  _transfer() {
    if (this.bodyUsed || this.#stream?.locked) throw new TypeError('Body already used')
    const source = this.#source
    if (source === null) return source
    const inMemory = source instanceof Uint8Array || source instanceof Blob
    const moved = inMemory ? source : (this.#stream ?? source)
    this.#used = true
    return moved
  }

  async bytes() { return this._consume() }
  async arrayBuffer() {
    const bytes = await this._consume()
    return bytes.byteOffset === 0 && bytes.byteLength === bytes.buffer.byteLength
      ? bytes.buffer
      : bytes.slice().buffer
  }
  async text() { return decoder.decode(await this._consume()) }
  async json() { return JSON.parse(await this.text()) }
  async blob() {
    return new Blob([await this._consume()], { type: this.headers.get('content-type') ?? '' })
  }
  async formData() {
    const type = this.headers.get('content-type') ?? ''
    const kind = type.split(';')[0].trim().toLowerCase()
    const form = new FormData()
    if (kind === 'application/x-www-form-urlencoded') {
      for (const [name, value] of new URLSearchParams(await this.text())) form.append(name, value)
    } else if (kind === 'multipart/form-data') {
      for (const [name, filename, mime, bytes] of await parseMultipart(type, await this._consume())) {
        if (filename == null) form.append(name, decoder.decode(bytes))
        else form.append(name, new File([bytes], filename, { type: mime ?? '' }))
      }
    } else throw new TypeError(`Not a form body: ${type || 'no content-type'}`)
    return form
  }
}

/** What a `files` binding returns: a body with the file's size and date. */
export class StoredFile extends Body {
  constructor([size, modified, read]) {
    super()
    this.size = size
    this.modified = new Date(modified)
    this._setBody(nativeSource(read))
  }
  get headers() { return new Headers() }
}

const METHODS = new Set(['DELETE', 'GET', 'HEAD', 'OPTIONS', 'POST', 'PUT'])
// Never aborted; only built if someone asks.
let idleSignal

export class Request extends Body {
  #url
  #method
  #headers
  #signal
  #redirect
  constructor(input, init = {}) {
    super()
    const from = input instanceof Request ? input : null
    this.#url = from ? from.#url : new URL(String(input)).href
    let method = String(init.method ?? from?.#method ?? 'GET')
    const upper = method.toUpperCase()
    if (METHODS.has(upper)) method = upper
    if (!TOKEN.test(method.toLowerCase())) throw new TypeError(`Invalid method: ${method}`)
    this.#method = method
    this.#headers = new Headers(init.headers ?? from?.#headers)
    this.#signal = init.signal ?? from?.#signal
    this.#redirect = init.redirect ?? from?.#redirect ?? 'follow'
    let source = null
    let type = null
    if (init.body !== undefined && init.body !== null) [source, type] = extract(init.body)
    else if (from) source = from._transfer()
    if (source !== null && (method === 'GET' || method === 'HEAD')) {
      throw new TypeError('GET and HEAD requests cannot have a body')
    }
    if (type !== null && !this.#headers.has('content-type')) this.#headers.set('content-type', type)
    this._setBody(source)
  }
  get url() { return this.#url }
  get method() { return this.#method }
  get headers() { return this.#headers }
  get signal() { return this.#signal ?? (idleSignal ??= new AbortController().signal) }
  get redirect() { return this.#redirect }
  clone() {
    const copy = new Request(this.#url, {
      method: this.#method, headers: this.#headers, signal: this.#signal, redirect: this.#redirect,
    })
    copy._setBody(this._fork())
    return copy
  }
}

const NULL_BODY = new Set([101, 103, 204, 205, 304])

export class Response extends Body {
  #status
  #statusText
  #headers
  #url = ''
  #redirected = false
  #type = 'default'
  constructor(body = null, init = {}) {
    super()
    init ??= {}
    const status = init.status === undefined ? 200 : Number(init.status)
    if (!(status >= 200 && status <= 599)) throw new RangeError(`Invalid status: ${status}`)
    this.#status = status
    this.#statusText = init.statusText === undefined ? '' : String(init.statusText)
    this.#headers = new Headers(init.headers ?? undefined)
    const [source, type] = extract(body)
    if (source !== null && NULL_BODY.has(status)) throw new TypeError(`A ${status} response has no body`)
    if (type !== null && !this.#headers.has('content-type')) this.#headers.set('content-type', type)
    this._setBody(source)
  }
  get status() { return this.#status }
  get statusText() { return this.#statusText }
  get headers() { return this.#headers }
  get ok() { return this.#status >= 200 && this.#status < 300 }
  get url() { return this.#url }
  get redirected() { return this.#redirected }
  get type() { return this.#type }
  clone() {
    const copy = new Response(null, this)
    copy._setBody(this._fork())
    copy.#url = this.#url
    copy.#redirected = this.#redirected
    copy.#type = this.#type
    return copy
  }
  static json(data, init = {}) {
    const text = JSON.stringify(data)
    if (text === undefined) throw new TypeError('Value is not JSON serializable')
    const headers = new Headers(init.headers)
    if (!headers.has('content-type')) headers.set('content-type', 'application/json')
    return new Response(text, { status: init.status, statusText: init.statusText, headers })
  }
  static redirect(url, status = 302) {
    if (![301, 302, 303, 307, 308].includes(status)) throw new RangeError('Invalid redirect status')
    return new Response(null, { status, headers: { location: new URL(String(url)).href } })
  }
  static error() {
    const response = new Response()
    response.#status = 0
    response.#type = 'error'
    return response
  }
  /** A response received by `fetch` or a service binding. */
  static received([status, headers, url, read], method, requestedUrl) {
    const empty = method === 'HEAD' || NULL_BODY.has(status)
    // Upstream statuses outside 200–599 cannot be constructed.
    const response = new Response(empty ? null : nativeSource(read), { headers })
    response.#status = status
    response.#url = url
    response.#redirected = url !== requestedUrl
    response.#type = 'basic'
    return response
  }
}
