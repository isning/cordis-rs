import { readFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { pathToFileURL } from 'node:url'

const [, , checkout, inventory] = process.argv
if (!checkout || !inventory || process.argv.length !== 4) {
  throw new Error('usage: node node-catalog-fixture.mjs <pinned-dsh-root> <inventory.json>')
}
const root = resolve(checkout)
const url = relative => pathToFileURL(resolve(root, relative)).href
const { ClientModuleRegistry } = await import(url('packages/client/modules/lib/index.js'))
const baseUrl = pathToFileURL(root + '/').href
const rows = JSON.parse(readFileSync(inventory, 'utf8')).entries.filter(row => row.enablement === 'enabled')
const urls = new Map(rows.map(row => [row.module, url(row.runtime.modulePath)]))
// Use the official Cordis context and unchanged registry with the static
// catalog visible at dsh's graph boundary. This does not boot the foreground CLI.
const { Context } = await import(url('vendor/cordis/lib/index.js'))
const ctx = new Context()
ctx.provide('loader', {
  internal: {
    version: 'v2',
    resolveSync(base, { specifier }) {
      if (base !== baseUrl || !urls.has(specifier)) throw new Error('entry outside dsh catalog')
      return { url: urls.get(specifier) }
    },
  },
  entries: () => rows.map(row => ({
    options: { name: row.module },
    parent: { tree: { ctx: { baseUrl } } },
    fiber: {},
  })),
})
let graph
try {
  const handle = ctx.plugin(ClientModuleRegistry)
  await handle.await()
  graph = JSON.stringify(ctx.clientModules.graph(), null, 2)
} finally {
  await ctx.fiber.dispose()
}
console.log(graph)
