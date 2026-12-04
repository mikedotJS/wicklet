import { Hono } from 'hono'
import { cors } from 'hono/cors'
import { drizzle } from 'drizzle-orm/sqlite-proxy'
import { sqliteTable, integer, text } from 'drizzle-orm/sqlite-core'
type DB = { query(sql:string,params:unknown[],method:string):Promise<{rows:any[][]}> }
type Env = {DB:DB, AUTH:{fetch(request:Request):Promise<Response>}}
const app = new Hono<{Bindings:Env}>()
const items=sqliteTable('items',{id:integer('id').primaryKey(),name:text('name').notNull()})
const db=(binding:DB)=>drizzle((sql,params,method)=>binding.query(sql,params,method))
app.use('*',cors())
app.get('/',c=>c.json({ok:true}))
app.get('/hello/:name',c=>c.json({hello:c.req.param('name'),q:c.req.query('q')}))
app.post('/echo',async c=>c.json(await c.req.json()))
app.get('/items',async c=>{await c.env.DB.query('CREATE TABLE IF NOT EXISTS items(id INTEGER PRIMARY KEY,name TEXT NOT NULL)',[],'run');return c.json(await db(c.env.DB).select().from(items))})
app.post('/items',async c=>{await c.env.DB.query('CREATE TABLE IF NOT EXISTS items(id INTEGER PRIMARY KEY,name TEXT NOT NULL)',[],'run');const {name}=await c.req.json();if(typeof name!=='string')return c.json({error:'name required'},400);await db(c.env.DB).insert(items).values({name});return c.json({ok:true},201)})
app.get('/internal',c=>c.env.AUTH.fetch(new Request('http://auth/auth/health')))
app.get('/uuid',c=>c.json({id:crypto.randomUUID()}))
app.get('/error',()=>{throw new Error('test')})
app.notFound(c=>c.json({error:'not found'},404))
app.onError((_,c)=>c.json({error:'internal'},500))
export default app
