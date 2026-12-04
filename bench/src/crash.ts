// The benchmark app plus a route whose error nothing catches, to time how long
// replacing a discarded runtime takes.
import app from './runtime'

export default {
  fetch(request: Request, env: unknown, ctx: any) {
    if (request.url.endsWith('/__crash')) throw new Error('crash')
    return app.fetch(request, env as never, ctx)
  },
}
