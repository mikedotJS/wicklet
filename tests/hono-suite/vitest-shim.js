// The part of vitest that Hono's middleware tests use, so that they run inside
// the runtime. Assertions are vitest's own.
import { JestAsymmetricMatchers, JestChaiExpect } from '@vitest/expect'
import * as chai from 'chai'

chai.use(JestChaiExpect)
chai.use(JestAsymmetricMatchers)
export const expect = Object.assign((value, message) => chai.expect(value, message), chai.expect)

const root = { name: '', children: [], before: [], after: [], beforeAll: [], afterAll: [] }
let current = root
const suite = (name, body) => {
  const parent = current
  current = { name, children: [], before: [], after: [], beforeAll: [], afterAll: [] }
  parent.children.push(current)
  body()
  current = parent
}
const test = (name, body) => current.children.push({ name, body })
const each = (register) => (cases) => (name, body) => {
  for (const item of cases) {
    const args = Array.isArray(item) ? item : [item]
    let i = 0
    register(name.replace(/%[sdjio]/g, () => String(args[i++])), () => body(...args))
  }
}
export const describe = Object.assign(suite, { each: each(suite), skip: () => {} })
export const it = Object.assign(test, { each: each(test), skip: () => {} })
export { test }
export const beforeEach = (f) => current.before.push(f)
export const afterEach = (f) => current.after.push(f)
export const beforeAll = (f) => current.beforeAll.push(f)
export const afterAll = (f) => current.afterAll.push(f)

const mocks = new Set()
function fn(implementation) {
  let impl = implementation
  const mock = function (...args) {
    mock.mock.calls.push(args)
    return impl?.apply(this, args)
  }
  mock._isMockFunction = true
  mock.mock = { calls: [], results: [], invocationCallOrder: [] }
  mock.getMockName = () => 'fn'
  mock.mockImplementation = (next) => { impl = next; return mock }
  mock.mockReturnValue = (value) => mock.mockImplementation(() => value)
  mock.mockResolvedValue = (value) => mock.mockImplementation(async () => value)
  mock.mockClear = () => { mock.mock.calls = []; return mock }
  mock.mockReset = () => { impl = implementation; return mock.mockClear() }
  mock.mockRestore = () => mock.mockReset()
  mocks.add(mock)
  return mock
}
// Type-level assertions are erased at runtime.
export const expectTypeOf = () => new Proxy(() => {}, { get: (t, k) => (k === 'not' ? expectTypeOf() : () => expectTypeOf()) })
export const vi = {
  fn,
  spyOn(object, key) {
    const original = object[key]
    const mock = fn(function (...args) { return original.apply(this, args) })
    mock.mockRestore = () => { object[key] = original }
    object[key] = mock
    return mock
  },
  clearAllMocks: () => mocks.forEach((m) => m.mockClear()),
  resetAllMocks: () => mocks.forEach((m) => m.mockReset()),
  restoreAllMocks: () => mocks.forEach((m) => m.mockRestore()),
  // The runtime has no `process`; tests of env-driven behaviour fake one.
  stubEnv(name, value) { (globalThis.process ??= { env: {} }).env[name] = value },
  unstubAllEnvs() { delete globalThis.process },
}

async function execute(node, path, before, after, totals) {
  if (node.body) {
    try {
      for (const hook of before) await hook()
      await node.body()
      totals.passed++
    } catch (error) {
      totals.failed++
      console.log(`FAIL ${path}\n     ${String(error.message ?? error).split('\n')[0]}`)
    } finally {
      for (const hook of after) await hook()
    }
    return
  }
  for (const hook of node.beforeAll) await hook()
  for (const child of node.children) {
    await execute(child, path ? `${path} > ${child.name}` : child.name, [...before, ...node.before], [...node.after, ...after], totals)
  }
  for (const hook of node.afterAll) await hook()
}

export default async function main() {
  const totals = { passed: 0, failed: 0 }
  await execute(root, '', [], [], totals)
  console.log(`RESULT ${totals.passed} ${totals.failed}`)
}
