// hono-runtime run dist/migrate.js --config config.toml --service auth
// Drizzle's own migrator reads files with `node:fs`; esbuild embeds the SQL
// instead, and each migration runs in one transaction through `batch`.
import init from '../migrations/0001_init.sql'

const migrations = { '0001_init': init }

export default async function migrate(env: { DB: Database }) {
  await env.DB.query('CREATE TABLE IF NOT EXISTS _migrations (name TEXT PRIMARY KEY)', [], 'run')
  const { rows } = await env.DB.query('SELECT name FROM _migrations', [], 'values')
  const done = new Set((rows as string[][]).map(([name]) => name))
  for (const [name, sql] of Object.entries(migrations)) {
    if (done.has(name)) continue
    await env.DB.batch([
      ...sql.split('--> statement-breakpoint').map((statement) => ({ sql: statement })),
      { sql: 'INSERT INTO _migrations (name) VALUES (?)', params: [name] },
    ])
    console.log('applied', name)
  }
}
