import { DatabaseSync } from 'node:sqlite'
import { createApp, SCHEMA, SEED, SELECT, type Item } from './app'

declare const Deno: any
const db = new DatabaseSync(Deno.env.get('DB_PATH')!)
db.exec(`PRAGMA journal_mode=WAL; ${SCHEMA}; ${SEED}`)
const select = db.prepare(SELECT)
const app = createApp(async (_, id) => select.get(id) as Item | undefined)
Deno.serve({ hostname: '127.0.0.1', port: Number(Deno.env.get('PORT')), onListen() {} }, app.fetch)
