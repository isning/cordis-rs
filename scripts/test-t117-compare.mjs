import assert from 'node:assert/strict'
import { spawnSync } from 'node:child_process'
import { mkdtempSync, readFileSync, writeFileSync } from 'node:fs'
import { dirname, join } from 'node:path'
import { fileURLToPath } from 'node:url'

const [fixture, oracle, declarations, official, rust, receipt] = process.argv.slice(2)
assert.ok(receipt, 'usage: node scripts/test-t117-compare.mjs FIXTURE ORACLE DECLARATIONS OFFICIAL RUST RECEIPT')
const comparator = fileURLToPath(new URL('./t117-compare.mjs', import.meta.url))
const read = path => JSON.parse(readFileSync(path, 'utf8'))
const write = (path, data) => writeFileSync(path, JSON.stringify(data), { flag: 'wx', mode: 0o600 })
const compare = (officialTrace, rustTrace, rows) => {
  const result = spawnSync(process.execPath,
    [comparator, 'matched', fixture, oracle, declarations, officialTrace, rustTrace, rows],
    { encoding: 'utf8' })
  if (result.error) throw result.error
  return result
}
const control = compare(official, rust, receipt)
assert.equal(control.status, 0, control.stderr)
console.log('PASS unmodified matched comparison')

const scratch = mkdtempSync(join(dirname(receipt), 't117-compare-controls.'))
for (const generation of [1, 2]) {
  for (const [name, mutate, diagnostic] of [
    ['missing-ledger', row => delete row.preDropDomainLedger, /incomplete terminal ledger/],
    ['missing-counter', row => delete row.preDropDomainLedger.contextHandles, /incomplete terminal ledger/],
    ['extra-counter', row => { row.preDropDomainLedger.unexpected = 0 }, /incomplete terminal ledger/],
    ['nonzero-ledger', row => { row.preDropDomainLedger.contextHandles = 1 }, /nonzero terminal ledger contextHandles/],
  ]) {
    const data = read(receipt)
    mutate(data.generations[generation - 1])
    const path = join(scratch, `${name}-${generation}.json`)
    write(path, data)
    const result = compare(official, rust, path)
    assert.equal(result.status, 1)
    assert.match(result.stderr, diagnostic)
    console.log(`PASS rejected ${name} in generation ${generation}`)
  }

  const traces = [official, rust].map((source, index) => {
    const path = join(scratch, `missing-include-${generation}-${index}.json`)
    write(path, read(source))
    for (const i of [1, 2]) {
      const inventory = read(`${source}.inventory-${i}.json`)
      if (i === generation) inventory.rows = inventory.rows.filter(row => row.moduleName !== 'cordis:include')
      write(`${path}.inventory-${i}.json`, inventory)
    }
    return path
  })
  const result = compare(...traces, receipt)
  assert.equal(result.status, 1)
  assert.match(result.stderr, /must have one enabled active cordis:include/)
  console.log(`PASS rejected missing cordis:include on both sides in generation ${generation}`)
}
