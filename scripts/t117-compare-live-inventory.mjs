import assert from 'node:assert/strict'
import { readFile } from 'node:fs/promises'
import { isDeepStrictEqual } from 'node:util'
import { pathToFileURL } from 'node:url'

const read = async (path) => JSON.parse(await readFile(path, 'utf8'))
const generatedDirectoryPickers = new Set([
  '@deepseek-ai/dsh-host-directory-picker-browse',
  '@deepseek-ai/dsh-client-ui-directory-picker-browse',
])

function comparable({ pid, rows }, side) {
  assert.ok(Number.isInteger(pid) && pid > 0, `${side} inventory has no process ID`)
  assert.ok(Array.isArray(rows), `${side} inventory has no rows`)
  assert.equal(new Set(rows.map(({ entryId }) => entryId)).size, rows.length, `${side} duplicate entry ID`)
  const entries = new Map()
  const infrastructure = []
  for (const { entryId, moduleName, enabled, fiberPhase } of rows) {
    assert.ok(typeof entryId === 'string' && entryId && typeof moduleName === 'string' && moduleName)
    assert.ok(typeof enabled === 'boolean' && (fiberPhase === null || typeof fiberPhase === 'string'))
    const row = { moduleName, enabled, fiberPhase }
    if (entryId === 'include' && moduleName === 'cordis:include') {
      infrastructure.push({ entryId, ...row })
      continue
    }
    const id = entryId.replace(/^include:/, '')
    const key = /^[a-f0-9]{8}$/.test(id) && generatedDirectoryPickers.has(moduleName)
      ? `generated:${moduleName}` : id
    assert.ok(!entries.has(key), `${side} duplicate logical entry: ${key}`)
    entries.set(key, row)
  }
  assert.deepEqual(infrastructure, [
    { entryId: 'include', moduleName: 'cordis:include', enabled: true, fiberPhase: 'active' },
  ], `${side} must have one enabled active cordis:include`)
  assert.equal(rows.filter(row => row.moduleName === 'cordis:include').length, 1,
    `${side} duplicate cordis:include module`)
  return { entries, infrastructure }
}

export function compareLiveInventory(declarations, official, candidate) {
  const declaredIds = new Set(declarations.entries.map(({ id }) => id))
  assert.equal(declarations.entries.length, 200)
  assert.equal(declaredIds.size, 200)
  const expected = comparable(official, 'official')
  const actual = comparable(candidate, 'candidate')
  for (const { id, module } of declarations.entries) {
    assert.equal(expected.entries.get(id)?.moduleName, module, `official snapshot changed ${id}`)
  }
  const diffs = []
  for (const key of new Set([...expected.entries.keys(), ...actual.entries.keys()])) {
    const officialRow = expected.entries.get(key) ?? null
    const candidateRow = actual.entries.get(key) ?? null
    if (!isDeepStrictEqual(officialRow, candidateRow)) {
      diffs.push({ id: key, official: officialRow, candidate: candidateRow })
    }
  }
  return {
    officialPid: official.pid,
    candidatePid: candidate.pid,
    declaredRows: declaredIds.size,
    officialInfrastructure: expected.infrastructure,
    candidateInfrastructure: actual.infrastructure,
    differences: diffs,
  }
}

if (process.argv[1] && pathToFileURL(process.argv[1]).href === import.meta.url) {
  const inputs = process.argv.slice(2)
  assert.equal(inputs.length, 3,
    'usage: node t117-compare-live-inventory.mjs DECLARATIONS OFFICIAL INVENTORY')
  const comparison = compareLiveInventory(...await Promise.all(inputs.map(read)))
  console.log(JSON.stringify(comparison, null, 2))
  if (comparison.differences.length) process.exitCode = 1
}
