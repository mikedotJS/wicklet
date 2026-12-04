import {Hono} from 'hono'
const app=new Hono<{Bindings:{PASSWORDS:{hash(p:string):Promise<string>,verify(p:string,h:string):Promise<boolean>}}}>()
app.get('/auth/health',c=>c.json({service:'auth'}))
// Demonstration only: do not expose a raw password hashing API publicly.
app.post('/auth/demo',async c=>{const {password}=await c.req.json();if(typeof password!=='string'||password.length>1024)return c.json({error:'invalid password'},400);const hash=await c.env.PASSWORDS.hash(password);return c.json({verified:await c.env.PASSWORDS.verify(password,hash)})})
export default app
