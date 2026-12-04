// The same Hono app everywhere; each runtime only supplies `queryItem`.
import { Hono } from 'hono'

export type Item = { id: number; name: string }
export const SCHEMA = 'CREATE TABLE IF NOT EXISTS items(id INTEGER PRIMARY KEY, name TEXT NOT NULL)'
export const SEED = "INSERT OR IGNORE INTO items(id, name) VALUES (1,'one'),(2,'two'),(3,'three')"
export const SELECT = 'SELECT id, name FROM items WHERE id = ?'

export function createApp(queryItem: (env: any, id: number) => Promise<Item | undefined>) {
  const app = new Hono()
  app.get('/', (c) => c.json({ ok: true }))
  app.get('/users/:id', (c) => c.json({ id: c.req.param('id'), q: c.req.query('q') ?? null }))
  app.post('/echo', async (c) => c.json(await c.req.json()))
  app.get('/db/:id', async (c) => c.json((await queryItem(c.env, Number(c.req.param('id')))) ?? null))
  return app
}
