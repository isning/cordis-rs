import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { registerHooks } from 'node:module'

const output = process.argv[2]
if (!output) throw new Error('usage: node run-official-tla-dynamic.mjs OUTPUT')

const denial = (specifier) =>
  `environment profile "minimal" does not provide module "${specifier}"`
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier.startsWith('node:')) throw new TypeError(denial(specifier))
    return nextResolve(specifier, context)
  },
})

const fixture = new URL('../fixtures/scenarios/tla-dynamic.mjs', import.meta.url)
const source = (body) =>
  `import { ${body} } from ${JSON.stringify(fixture.href)}; export default await ${body}()`
const allowed = (await import(`data:text/javascript,${encodeURIComponent(source('runAllowed'))}`))
  .default
let failure
try {
  await import(`data:text/javascript,${encodeURIComponent(source('runDenied'))}`)
} catch (error) {
  if (!(error instanceof TypeError) || error.message !== denial('node:fs')) throw error
  failure = {
    phase: 'activate',
    terminal: 'instance-closed-domain-running',
    name: error.name,
    message: error.message,
  }
}
if (!failure) throw new Error('environment rejection fixture unexpectedly succeeded')

await writeFile(
  output,
  `${JSON.stringify(
    {
      schemaVersion: 1,
      engine: 'node-v8',
      environmentProfile: 'minimal',
      sourceSha256: createHash('sha256').update(await readFile(fixture)).digest('hex'),
      allowed,
      failure,
    },
    null,
    2,
  )}\n`,
)
