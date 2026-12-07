import fs from 'node:fs'

const log = fs.readFileSync(process.argv[2], 'utf8')
const lines = log.split(/\r?\n/).filter(value => value.startsWith('T100_RECEIPT='))
if (lines.length !== 1) throw new Error('T100 requires exactly one structured receipt')
const receipt = JSON.parse(lines[0].slice('T100_RECEIPT='.length))
const languages = ['rust', 'javascript', 'wasm']
const contract = {
  namespace: 'cordis.test',
  package: 'generated',
  interface: 'echo',
  version: '1.0.0',
  schemaSha256: '3857e2358d9a8b771cf95b483f10d3f9cecc8a03e09e5d4d0546cca36c5ebc52',
}
const input = {rust: 'rust', javascript: 'v8', wasm: 'from-wasm'}
const suffix = {rust: ':matrix-native', javascript: ':matrix-js', wasm: '!'}
const expectedCells = []
for (const provider of languages) for (const consumer of languages) {
  expectedCells.push({
    provider,
    consumer,
    contract,
    mismatch: {
      stage: 'contract-lookup',
      kind: 'contractMismatch',
      terminal: consumer === 'rust' ? 'failed-apply' : 'active-diagnostic',
    },
    stale: {
      stage: 'retained-reference-invoke',
      kind: 'staleOccurrence',
      replacementOccurrenceDistinct: true,
      replacementResponse: {text: `${input[consumer]}${suffix[provider]}`, bytes: [3, 2, 1]},
    },
    terminal: {fibers: 'zero', adapter: 'zero'},
  })
}
const expected = {
  ticket: 'T100',
  authority: 'core-service-store',
  cells: expectedCells,
  core: {services: 'zero', fibers: 'root-only'},
}
if (JSON.stringify(receipt) !== JSON.stringify(expected)) {
  throw new Error(`T100 receipt differs\nactual=${JSON.stringify(receipt)}\nexpected=${JSON.stringify(expected)}`)
}
console.log('T100 receipt: 9/9 generated adapter cells verified')
