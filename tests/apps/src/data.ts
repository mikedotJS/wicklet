// SQLite binding and Drizzle sqlite-proxy.
import { Hono } from 'hono'
import { asc, eq, sql } from 'drizzle-orm'
import { integer, sqliteTable, text } from 'drizzle-orm/sqlite-core'
import { drizzle } from 'drizzle-orm/sqlite-proxy'

type Method = 'all' | 'get' | 'run' | 'values'
type D1 = {
  query(sql: string, params?: unknown[], method?: Method): Promise<{ rows: any }>
  batch(statements: { sql: string; params?: unknown[]; method?: Method }[]): Promise<{ rows: any }[]>
}
const items = sqliteTable('items', {
  id: integer('id').primaryKey({ autoIncrement: true }),
  name: text('name').notNull().unique(),
})
const orm = (binding: D1) =>
  drizzle(
    (s, p, m) => binding.query(s, p, m),
    async (statements) => binding.batch(statements),
  )
const app = new Hono<{ Bindings: { DB: D1 } }>()
const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms))

app.post('/reset', async (c) => {
  await c.env.DB.batch([
    { sql: 'DROP TABLE IF EXISTS items' },
    { sql: 'CREATE TABLE items(id INTEGER PRIMARY KEY AUTOINCREMENT, name TEXT NOT NULL UNIQUE)' },
  ])
  return c.text('ok')
})
app.get('/types', async (c) => {
  const blob = new Uint8Array([0, 1, 255])
  const { rows } = await c.env.DB.query(
    'SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, 9007199254740993',
    [42, 1.5, 'été 😀', blob, null, true, 2 ** 40],
  )
  const [row] = rows
  return c.json({
    int: row[0], float: row[1], text: row[2],
    blob: [...row[3]], isBytes: row[3] instanceof Uint8Array,
    nil: row[4], bool: row[5], big: row[6],
    huge: String(row[7]), hugeType: typeof row[7],
  })
})
app.post('/batch-fail', async (c) => {
  try {
    await c.env.DB.batch([
      { sql: "INSERT INTO items(name) VALUES ('in-batch')" },
      { sql: 'INSERT INTO nowhere VALUES (1)' },
    ])
  } catch (e) {
    return c.json({ error: (e as Error).message }, 409)
  }
  return c.text('unexpected')
})
app.get('/items', async (c) => c.json(await orm(c.env.DB).select().from(items).orderBy(asc(items.id))))
app.get('/items/:id', async (c) => {
  const row = await orm(c.env.DB).select().from(items).where(eq(items.id, Number(c.req.param('id')))).get()
  return row ? c.json(row) : c.json({ error: 'missing' }, 404)
})
app.post('/items', async (c) => {
  const { name } = await c.req.json()
  const [row] = await orm(c.env.DB).insert(items).values({ name }).returning()
  return c.json(row, 201)
})
app.put('/items/:id', async (c) => {
  const { name } = await c.req.json()
  await orm(c.env.DB).update(items).set({ name }).where(eq(items.id, Number(c.req.param('id'))))
  return c.text('ok')
})
app.delete('/items/:id', async (c) => {
  await orm(c.env.DB).delete(items).where(eq(items.id, Number(c.req.param('id'))))
  return c.text('ok')
})
app.get('/drizzle-extras', async (c) => {
  const db = orm(c.env.DB)
  const [count, first] = await db.batch([
    db.select({ n: sql<number>`count(*)` }).from(items),
    db.select().from(items).limit(1),
  ])
  return c.json({ count, first, values: await db.select().from(items).values(), none: (await db.select().from(items).where(eq(items.id, -1)).get()) ?? null })
})
// A transaction that waits between statements, so another instance gets a
// chance to interleave.
app.post('/tx/:name', async (c) => {
  const name = c.req.param('name')
  const fail = c.req.query('fail') !== undefined
  try {
    await orm(c.env.DB).transaction(async (tx) => {
      await tx.insert(items).values({ name })
      await sleep(Number(c.req.query('wait') ?? 0))
      if (fail) throw new Error('abort')
    })
  } catch {
    return c.text('rolled back', 409)
  }
  return c.text('committed')
})
app.post('/begin-and-forget', async (c) => {
  await c.env.DB.query('BEGIN', [], 'run')
  await c.env.DB.query("INSERT INTO items(name) VALUES ('forgotten')", [], 'run')
  return c.text('left open')
})
app.get('/denied', async (c) => {
  const results: Record<string, string> = {}
  for (const [key, statement] of [
    ['attach', "ATTACH DATABASE '/tmp/hono-runtime-escape.sqlite' AS other"],
    ['vacuum', "VACUUM INTO '/tmp/hono-runtime-escape.sqlite'"],
    ['extension', "SELECT load_extension('x')"],
    ['multiple', 'SELECT 1; SELECT 2'],
  ]) {
    try {
      await c.env.DB.query(statement, [], 'run')
      results[key] = 'ALLOWED'
    } catch (e) {
      results[key] = (e as Error).message
    }
  }
  return c.json(results)
})
app.get('/runaway', async (c) => {
  try {
    await c.env.DB.query('WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM r) SELECT count(*) FROM r')
    return c.text('finished?')
  } catch (e) {
    return c.text((e as Error).message, 400)
  }
})
// Opens a transaction, then outlives the deadline inside a statement.
app.get('/slow-transaction', async (c) => {
  await c.env.DB.query('BEGIN', [], 'run')
  await c.env.DB.query("INSERT INTO items(name) VALUES ('doomed')", [], 'run')
  await c.env.DB.query('WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM r WHERE i < 6000000) SELECT count(*) FROM r')
  return c.text('too late')
})
// Fire and forget, as analytics writes often are.
app.get('/forget', (c) => {
  c.env.DB.query('WITH RECURSIVE r(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM r WHERE i < 1500000) SELECT count(*) FROM r')
    .then(() => c.env.DB.query("INSERT INTO items(name) VALUES ('forgotten-write')", [], 'run'))
  c.env.DB.query("INSERT INTO items(name) VALUES ('unawaited')", [], 'run')
  return c.text('ok')
})
app.onError((e, c) => c.json({ error: e.message }, 500))
export default app
