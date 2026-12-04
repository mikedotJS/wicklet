import { Database } from 'bun:sqlite'
import { createApp, SCHEMA, SEED, SELECT, type Item } from './app'

const db = new Database(process.env.DB_PATH!)
db.exec(`PRAGMA journal_mode=WAL; ${SCHEMA}; ${SEED}`)
const select = db.prepare(SELECT)
const app = createApp(async (_, id) => (select.get(id) ?? undefined) as Item | undefined)
export default { hostname: '127.0.0.1', port: Number(process.env.PORT), fetch: app.fetch }
