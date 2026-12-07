import assert from 'node:assert/strict'
import fs from 'node:fs'
process.argv[2] = '--import'
const {validate} = await import('./verify-t111.mjs')
const receipt = JSON.parse(fs.readFileSync('target/production/T111/receipt.json'))
validate(receipt)
for (const mutate of [
  value => value.owners.pop(),
  value => value.owners.reverse(),
  value => { value.owners[1] = value.owners[0] },
  value => { delete value.sourceRevision },
  value => { value.owners[0].logSha256 = '0'.repeat(64) },
  value => { delete value.inputs[Object.keys(value.inputs)[0]] },
  value => { value.assertions[0].status = 'fail' },
  value => { value.terminalFacts.pop() },
  value => { value.mutations.pop() },
]) {
  const changed = structuredClone(receipt)
  mutate(changed)
  assert.throws(() => validate(changed))
}
console.log('T111 receipt inventory mutations rejected')
