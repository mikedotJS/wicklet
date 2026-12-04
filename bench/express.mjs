// The same routes as src/app.ts, written the Express way: the baseline the
// specification names ("Node + Express").
import express from 'express'
import { DatabaseSync } from 'node:sqlite'

const db = new DatabaseSync(process.env.DB_PATH)
db.exec(`PRAGMA journal_mode=WAL;
  CREATE TABLE IF NOT EXISTS items(id INTEGER PRIMARY KEY, name TEXT NOT NULL);
  INSERT OR IGNORE INTO items(id, name) VALUES (1,'one'),(2,'two'),(3,'three')`)
const select = db.prepare('SELECT id, name FROM items WHERE id = ?')

const app = express()
app.get('/', (req, res) => res.json({ ok: true }))
app.get('/users/:id', (req, res) => res.json({ id: req.params.id, q: req.query.q ?? null }))
app.post('/echo', express.json(), (req, res) => res.json(req.body))
app.get('/db/:id', (req, res) => res.json(select.get(Number(req.params.id)) ?? null))
app.listen(Number(process.env.PORT), '127.0.0.1')
