// Node needs an adapter; Bun and Deno serve `fetch` natively.
import { serve } from '@hono/node-server'
import { DatabaseSync } from 'node:sqlite'
import { createApp, SCHEMA, SEED, SELECT, type Item } from './app'

const db = new DatabaseSync(process.env.DB_PATH!)
db.exec(`PRAGMA journal_mode=WAL; ${SCHEMA}; ${SEED}`)
const select = db.prepare(SELECT)
const app = createApp(async (_, id) => select.get(id) as Item | undefined)
serve({ fetch: app.fetch, hostname: '127.0.0.1', port: Number(process.env.PORT) })
