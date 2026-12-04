// The runtime layer. The host calls `__init(native, bindings)` before loading
// the bundle, then `__serve(defaultExport)` or `__run(defaultExport)`.
import {
  ByteLengthQueuingStrategy, CountQueuingStrategy, ReadableByteStreamController,
  ReadableStream, ReadableStreamBYOBReader, ReadableStreamBYOBRequest,
  ReadableStreamDefaultController, ReadableStreamDefaultReader, TransformStream,
  TransformStreamDefaultController, WritableStream, WritableStreamDefaultController,
  WritableStreamDefaultWriter,
} from 'web-streams-polyfill'
import structuredClonePolyfill from '@ungap/structured-clone'
import {
  FormData, Headers, Request, Response, StoredFile, asBytes, nativeSource, useMultipartParser,
} from './fetch-classes.js'

const define = (name, value) => Object.defineProperty(globalThis, name, { value, configurable: false })

function textStreams() {
  class TextEncoderStream extends TransformStream {
    constructor() {
      const encoder = new TextEncoder()
      let high = ''
      super({
        transform(chunk, controller) {
          let text = high + String(chunk)
          const last = text.charCodeAt(text.length - 1)
          high = last >= 0xd800 && last <= 0xdbff ? text.slice(-1) : ''
          if (high) text = text.slice(0, -1)
          if (text) controller.enqueue(encoder.encode(text))
        },
        flush(controller) { if (high) controller.enqueue(encoder.encode(high)) },
      })
    }
    get encoding() { return 'utf-8' }
  }
  class TextDecoderStream extends TransformStream {
    constructor(label = 'utf-8', options = {}) {
      const decoder = new TextDecoder(label, options)
      let held = new Uint8Array()
      const emit = (controller, bytes) => {
        const text = decoder.decode(bytes)
        if (text) controller.enqueue(text)
      }
      super({
        transform(chunk, controller) {
          chunk = asBytes(chunk)
          let bytes = chunk
          if (held.length) {
            bytes = new Uint8Array(held.length + chunk.length)
            bytes.set(held)
            bytes.set(chunk, held.length)
          }
          // Keep a trailing incomplete UTF-8 sequence for the next chunk.
          let end = bytes.length
          for (let back = 1; back <= 3 && back <= bytes.length; back++) {
            const byte = bytes[bytes.length - back]
            if ((byte & 0xc0) === 0x80) continue
            const need = byte >= 0xf0 ? 4 : byte >= 0xe0 ? 3 : byte >= 0xc0 ? 2 : 1
            if (need > back) end = bytes.length - back
            break
          }
          held = bytes.slice(end)
          emit(controller, bytes.subarray(0, end))
        },
        flush(controller) { if (held.length) emit(controller, held) },
      })
    }
    get encoding() { return 'utf-8' }
  }
  return { TextEncoderStream, TextDecoderStream }
}

// WebCrypto matches algorithm names without regard to case; llrt_crypto only
// accepts the canonical spelling.
function normalizeAlgorithmNames(subtle) {
  const canonical = new Map([
    'RSASSA-PKCS1-v1_5', 'RSA-PSS', 'RSA-OAEP', 'ECDSA', 'ECDH', 'Ed25519', 'X25519',
    'AES-CTR', 'AES-CBC', 'AES-GCM', 'AES-KW', 'HMAC', 'HKDF', 'PBKDF2',
    'SHA-1', 'SHA-256', 'SHA-384', 'SHA-512',
  ].map((name) => [name.toLowerCase(), name]))
  const fix = (algorithm) => {
    if (typeof algorithm === 'string') return canonical.get(algorithm.toLowerCase()) ?? algorithm
    if (typeof algorithm?.name !== 'string') return algorithm
    const { hash } = algorithm
    return { ...algorithm, name: fix(algorithm.name), ...(hash !== undefined && { hash: fix(hash) }) }
  }
  // Method name -> positions of its algorithm arguments.
  const methods = {
    digest: [0], encrypt: [0], decrypt: [0], sign: [0], verify: [0], generateKey: [0],
    deriveBits: [0], deriveKey: [0, 2], importKey: [2], wrapKey: [3], unwrapKey: [3, 4],
  }
  for (const [method, positions] of Object.entries(methods)) {
    const original = subtle[method]
    subtle[method] = (...args) => {
      for (const i of positions) if (i < args.length) args[i] = fix(args[i])
      // Key wrapping also rejects the string shorthand of an algorithm.
      if (/wrap/i.test(method) && typeof args[3] === 'string') args[3] = { name: args[3] }
      return original(...args)
    }
  }
}

globalThis.__init = (native, descriptors) => {
  normalizeAlgorithmNames(crypto.subtle)
  useMultipartParser(native.multipart)

  // --- timers -------------------------------------------------------------
  const timers = new Set()
  let timerId = 0
  function schedule(callback, ms, args, repeat) {
    if (typeof callback !== 'function') throw new TypeError('Timer callback must be a function')
    const id = (timerId = (timerId % 0x7fffffff) + 1)
    const delay = Math.max(repeat ? 1 : 0, Math.floor(Number(ms) || 0))
    timers.add(id)
    const arm = () => native.timer(id, delay).then((fired) => {
      if (!fired || !timers.has(id)) return
      if (!repeat) timers.delete(id)
      try {
        callback(...args)
      } catch (error) {
        native.uncaught(describe(error))
      }
      if (repeat && timers.has(id)) arm()
    })
    arm()
    return id
  }
  const clear = (id) => { if (timers.delete(id)) native.cancelTimer(id) }
  Object.defineProperty(AbortSignal, 'timeout', {
    configurable: true,
    writable: true,
    value(ms) {
      const controller = new AbortController()
      schedule(() => controller.abort(new DOMException('The operation timed out.', 'TimeoutError')), ms, [], false)
      return controller.signal
    },
  })
  const describe = (error) => (error?.stack ? `${error}\n${error.stack}` : String(error))

  // --- fetch --------------------------------------------------------------
  function abortable(promise, signal) {
    if (!signal) return promise
    return new Promise((resolve, reject) => {
      const abort = () => reject(signal.reason)
      if (signal.aborted) return abort()
      signal.addEventListener('abort', abort, { once: true })
      promise.then(resolve, reject).finally(() => signal.removeEventListener?.('abort', abort))
    })
  }
  async function prepare(input, init) {
    const request = new Request(input, init)
    const signal = init?.signal ?? (input instanceof Request ? input.signal : undefined)
    if (signal?.aborted) throw signal.reason
    const body = request.body === null ? null : await request.bytes()
    const url = request.url.split('#')[0]
    return { request, signal, args: [request.method, url, Headers.pairs(request.headers), body], url }
  }
  async function fetch(input, init) {
    const { request, signal, args, url } = await prepare(input, init)
    let raw
    try {
      raw = await abortable(native.fetch(...args, request.redirect), signal)
    } catch (error) {
      if (signal?.aborted) throw signal.reason
      throw new TypeError(`fetch failed: ${error.message}`, { cause: error })
    }
    return Response.received(raw, request.method, url)
  }

  // --- files ----------------------------------------------------------------
  async function put(binding, key, value) {
    if (value === null || value === undefined) throw new TypeError('put() needs a value')
    // `Response` turns every accepted kind of value into one byte stream.
    const body = new Response(value).body
    const id = await native.fileCreate(binding, key)
    try {
      const reader = body.getReader()
      for (;;) {
        const { value: chunk, done } = await reader.read()
        if (done) break
        await native.fileWrite(id, asBytes(chunk))
      }
      return { key, size: await native.fileCommit(id) }
    } catch (error) {
      native.fileAbort(id)
      throw error
    }
  }

  // --- bindings -------------------------------------------------------------
  const env = {}
  for (const [name, { kind, value }] of Object.entries(descriptors)) {
    if (kind === 'env') env[name] = value
    else if (kind === 'sqlite') {
      env[name] = Object.freeze({
        query: (sql, params = [], method = 'all') => native.query(name, sql, params, method),
        batch: (statements) => native.batch(name, statements),
      })
    } else if (kind === 'files') {
      env[name] = Object.freeze({
        async get(key) {
          const raw = await native.fileGet(name, String(key))
          return raw === null ? null : new StoredFile(raw)
        },
        put: (key, value) => put(name, String(key), value),
        delete: (key) => native.fileDelete(name, String(key)),
        async list(prefix = '') {
          const { objects, truncated } = await native.fileList(name, String(prefix))
          for (const object of objects) object.modified = new Date(object.modified)
          return { objects, truncated }
        },
      })
    } else if (kind === 'argon2id') {
      env[name] = Object.freeze({
        hash: (password) => native.hash(name, password),
        verify: (password, phc) => native.verify(name, password, phc),
      })
    } else if (kind === 'service') {
      env[name] = Object.freeze({
        async fetch(input, init) {
          const { request, signal, args, url } = await prepare(input, init)
          const raw = await abortable(native.service(name, ...args), signal)
          return Response.received(raw, request.method, url)
        },
      })
    }
  }
  Object.freeze(env)

  // --- globals ------------------------------------------------------------
  const globals = {
    Headers, Request, Response, FormData, fetch,
    ByteLengthQueuingStrategy, CountQueuingStrategy, ReadableByteStreamController,
    ReadableStream, ReadableStreamBYOBReader, ReadableStreamBYOBRequest,
    ReadableStreamDefaultController, ReadableStreamDefaultReader, TransformStream,
    TransformStreamDefaultController, WritableStream, WritableStreamDefaultController,
    WritableStreamDefaultWriter,
    ...textStreams(),
    structuredClone: structuredClonePolyfill,
    queueMicrotask: (callback) => {
      if (typeof callback !== 'function') throw new TypeError('Callback must be a function')
      Promise.resolve().then(() => {
        try {
          callback()
        } catch (error) {
          native.uncaught(describe(error))
        }
      })
    },
    setTimeout: (callback, ms, ...args) => schedule(callback, ms, args, false),
    setInterval: (callback, ms, ...args) => schedule(callback, ms, args, true),
    clearTimeout: clear,
    clearInterval: clear,
  }
  for (const [name, value] of Object.entries(globals)) {
    Object.defineProperty(globalThis, name, { value, writable: true, configurable: true })
  }
  Blob.prototype.stream ??= function stream() {
    const blob = this
    return ReadableStream.from((async function* () { yield new Uint8Array(await blob.arrayBuffer()) })())
  }

  // --- entry points ---------------------------------------------------------
  function executionContext(waits) {
    return {
      props: {},
      waitUntil(promise) { waits.push(Promise.resolve(promise)) },
      passThroughOnException() {},
    }
  }
  async function settle(waits) {
    // `waitUntil` work may register more of it.
    for (let i = 0; i < waits.length; i++) {
      try {
        await waits[i]
      } catch (error) {
        console.error('waitUntil rejected:', error)
      }
    }
  }

  define('__serve', async (app) => {
    if (typeof app?.fetch !== 'function') throw new TypeError('default export must expose fetch')

    // Resolves once the body is written and `waitUntil` work has settled; a
    // rejection makes the host discard this runtime.
    define('__dispatch', async (method, url, headers, read, out) => {
      const waits = []
      const firstTimer = timerId
      const request = new Request(url, { method, headers })
      if (read !== null) request._setBody(nativeSource(read))
      const response = await app.fetch(request, env, executionContext(waits))
      if (!(response instanceof Response)) throw new TypeError('fetch() must return a Response')
      if (response.status === 0) throw new TypeError('fetch() returned a network error')

      const head = [response.status, Headers.pairs(response.headers)]
      const bytes = response._static()
      if (bytes !== undefined) out.send(...head, bytes)
      else {
        const reader = response.body.getReader()
        out.start(...head)
        for (;;) {
          const { value, done } = await reader.read()
          if (done) break
          if (!(await out.write(asBytes(value)))) {
            // The client went away.
            reader.cancel().catch(() => {})
            break
          }
        }
        out.finish()
      }
      await settle(waits)
      // Timers started by a request end with it; they would otherwise pile up
      // and fire during later ones.
      for (const id of timers) if (id > firstTimer) clear(id)
    })
  })

  // `run file.js`: call a default-exported function, if any, with `env`.
  define('__run', async (main) => {
    if (typeof main !== 'function') return
    const waits = []
    await main(env, executionContext(waits))
    await settle(waits)
  })
}
