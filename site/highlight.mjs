// Colours every code block in the pages, in place: npm run highlight
import { readFileSync, writeFileSync } from 'node:fs'
import { decodeHTML } from 'entities'
import { codeToHtml } from 'shiki'

const block = /<pre\b[^>]*data-lang="(\w+)"[^>]*>(.*?)<\/pre>|<pre tabindex="0"><code class="language-(\w+)">(.*?)<\/code><\/pre>/gs
for (const file of ['index.html', 'docs.html']) {
  let page = readFileSync(file, 'utf8')
  for (const [match, done, doneCode, fresh, freshCode] of [...page.matchAll(block)]) {
    const lang = done ?? (fresh === 'ini' ? 'toml' : fresh)
    const code = decodeHTML((doneCode ?? freshCode).replace(/<[^>]+>/g, ''))
    const html = await codeToHtml(code, {
      lang,
      theme: 'github-light-default',
      transformers: [{ pre: (node) => { node.properties['data-lang'] = lang; delete node.properties.style } }],
    })
    page = page.replace(match, () => html)
  }
  writeFileSync(file, page)
}
