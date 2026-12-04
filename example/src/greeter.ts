import { Hono } from 'hono'

const app = new Hono<{ Bindings: { GREETING: string } }>()
app.get('/hello/:name', (c) => c.json({ message: `${c.env.GREETING}, ${c.req.param('name')}!`, q: c.req.query('q') }))
export default app
