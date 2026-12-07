import assert from 'node:assert/strict'
import { mkdirSync, mkdtempSync, readFileSync, writeFileSync } from 'node:fs'
import { resolve } from 'node:path'
import test from 'node:test'
import { sha256 } from './t118-release.mjs'
import { checkReleaseChain, checkStageRows, readEvidence } from './verify-t120.mjs'

test('missing and damaged prerequisite artifacts fail digest validation', () => {
  mkdirSync('target', { recursive: true })
  const directory = mkdtempSync(resolve('target', 't120-test-'))
  const original = '{"status":"pass"}'
  const path = resolve(directory, 'receipt.json')
  assert.throws(() => readEvidence(directory, 'receipt.json', sha256(original)), /ENOENT/)
  writeFileSync(path, original)
  assert.deepEqual(readEvidence(directory, 'receipt.json', sha256(original)), { status: 'pass' })
  writeFileSync(path, '{"status":"fail"}')
  assert.throws(() => readEvidence(directory, 'receipt.json', sha256(original)), /digest mismatch/)
})

test('release chain rejects mixed candidate trees and stale prerequisite links', () => {
  const source = { tree: 'candidate-tree', revision: 'candidate-revision' }
  const identity = { sourceTree: source.tree, sourceRevision: source.revision }
  const releaseEvidence = { path: 'release.json', sha256: 'release-digest' }
  const receipts = {
    T117: { sha256: '117', receipt: { ...identity, releaseEvidence } },
    T118: { sha256: '118', receipt: { ...identity } },
    T119: { sha256: '119', receipt: { ...identity, dependencies: { T117: '117', T118: '118' } } },
  }
  const manifest = { source, status: 'pass', evidence: { approval: '117', releaseEvidence } }
  checkReleaseChain(source, receipts, manifest)
  for (const id of Object.keys(receipts)) {
    const mixed = structuredClone(receipts)
    mixed[id].receipt.sourceTree = 'different-tree'
    assert.throws(() => checkReleaseChain(source, mixed, manifest), new RegExp(`${id} candidate tree differs`))
  }
  receipts.T119.receipt.dependencies.T118 = 'stale'
  assert.throws(() => checkReleaseChain(source, receipts, manifest), /another T118 receipt/)
})

test('mandatory exact claims reject waiver evidence and preserve genuine profile exclusions', () => {
  const matrix = JSON.parse(readFileSync('conformance/matrix.json')).cases
  const rows = matrix.map(({ id, profileId, platformId, applicability }) => ({
    id, profileId, platformId, status: applicability === 'out-of-profile' ? 'out-of-profile' : 'pass',
  }))
  checkStageRows(matrix, rows)
  const exact = matrix.findIndex(row => row.mandatory && row.evidenceKind === 'official-js'
    && row.applicability !== 'out-of-profile')
  assert.throws(() => checkStageRows(matrix, rows.filter((_, index) => index !== exact)), /mandatory exact/)
  rows[exact].waiver = 'approved'
  assert.throws(() => checkStageRows(matrix, rows), /mandatory exact/)
  delete rows[exact].waiver
  const excluded = matrix.findIndex(row => row.mandatory && row.evidenceKind === 'official-js'
    && row.applicability === 'out-of-profile')
  rows[excluded].status = 'pass'
  assert.throws(() => checkStageRows(matrix, rows), /mandatory exact/)
})
