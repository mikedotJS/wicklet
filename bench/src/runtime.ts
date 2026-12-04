import { createApp, SCHEMA, SEED, SELECT } from './app'

let ready: Promise<unknown> | undefined
export default createApp(async (env, id) => {
  await (ready ??= env.DB.batch([{ sql: SCHEMA }, { sql: SEED }]))
  const { rows } = await env.DB.query(SELECT, [id], 'get')
  return rows && { id: rows[0], name: rows[1] }
})
