// Accounts and tokens, then notes: everything that owns the database.
import { and, eq } from 'drizzle-orm'
import { Hono } from 'hono'
import { jwt, sign } from 'hono/jwt'
import { logger } from 'hono/logger'
import { database, notes, users } from './schema'

type Env = {
  Bindings: { DB: Database; PASSWORDS: Passwords; JWT_SECRET: string }
  Variables: { jwtPayload: { sub: number } }
}

const app = new Hono<Env>()
app.use(logger())

const credentials = async (request: { json(): Promise<any> }) => {
  const body = await request.json().catch(() => null)
  const { email, password } = body ?? {}
  const valid = typeof email === 'string' && email.includes('@') && typeof password === 'string' && password.length >= 8
  return valid ? { email, password } : null
}

app.post('/auth/signup', async (c) => {
  const input = await credentials(c.req)
  if (!input) return c.json({ error: 'email and a password of 8+ characters required' }, 400)
  const passwordHash = await c.env.PASSWORDS.hash(input.password)
  const [user] = await database(c.env.DB)
    .insert(users)
    .values({ email: input.email, passwordHash })
    .onConflictDoNothing()
    .returning({ id: users.id, email: users.email })
  return user ? c.json(user, 201) : c.json({ error: 'email already registered' }, 409)
})

app.post('/auth/login', async (c) => {
  const input = await credentials(c.req)
  if (!input) return c.json({ error: 'invalid credentials' }, 401)
  const user = await database(c.env.DB).select().from(users).where(eq(users.email, input.email)).get()
  if (!user || !(await c.env.PASSWORDS.verify(input.password, user.passwordHash))) {
    return c.json({ error: 'invalid credentials' }, 401)
  }
  const exp = Math.floor(Date.now() / 1000) + 3600
  return c.json({ token: await sign({ sub: user.id, exp }, c.env.JWT_SECRET, 'HS256') })
})

app.use('/notes/*', (c, next) => jwt({ secret: c.env.JWT_SECRET, alg: 'HS256' })(c, next))

app.get('/notes', async (c) => {
  const rows = await database(c.env.DB)
    .select({ id: notes.id, title: notes.title })
    .from(notes)
    .where(eq(notes.userId, c.get('jwtPayload').sub))
  return c.json(rows)
})

app.post('/notes', async (c) => {
  const { title } = await c.req.json()
  if (typeof title !== 'string' || !title) return c.json({ error: 'title required' }, 400)
  const [note] = await database(c.env.DB)
    .insert(notes)
    .values({ title, userId: c.get('jwtPayload').sub })
    .returning({ id: notes.id, title: notes.title })
  return c.json(note, 201)
})

const mine = (id: string, userId: number) => and(eq(notes.id, Number(id)), eq(notes.userId, userId))

app.put('/notes/:id', async (c) => {
  const { title } = await c.req.json()
  if (typeof title !== 'string' || !title) return c.json({ error: 'title required' }, 400)
  const [note] = await database(c.env.DB)
    .update(notes)
    .set({ title })
    .where(mine(c.req.param('id'), c.get('jwtPayload').sub))
    .returning({ id: notes.id, title: notes.title })
  return note ? c.json(note) : c.json({ error: 'not found' }, 404)
})

app.delete('/notes/:id', async (c) => {
  const [gone] = await database(c.env.DB)
    .delete(notes)
    .where(mine(c.req.param('id'), c.get('jwtPayload').sub))
    .returning({ id: notes.id })
  return gone ? c.body(null, 204) : c.json({ error: 'not found' }, 404)
})

app.notFound((c) => c.json({ error: 'not found' }, 404))
app.onError((error, c) => {
  if ('getResponse' in error) return error.getResponse()
  console.error(error.message)
  return c.json({ error: 'internal' }, 500)
})

export default app
