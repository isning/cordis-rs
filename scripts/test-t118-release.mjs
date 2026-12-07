import assert from 'node:assert/strict'
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs'
import { resolve } from 'node:path'
import { test } from 'node:test'
import { checkConformanceProof, checkIsolatedReplay, checkPairedBuild, checkRows, phase, releaseModel, sha256, t117V8ArchiveSha256, verifyRelease } from './t118-release.mjs'

const root = resolve(import.meta.dirname, '..')
const model = releaseModel(root)
const rows = model.rows.map(({ id, profileId, platformId, applicability }) => ({
  id, profileId, platformId, status: applicability === 'out-of-profile' ? applicability : 'pass',
}))
const exact = rows.findIndex(row => row.id.startsWith('R5/') && row.status === 'pass')
const outside = rows.findIndex(row => row.status === 'out-of-profile')

function reject(callback, stage, message) {
  assert.throws(callback, error => error.phase === stage && message.test(error.message))
}

test('versioned coverage retains all exact rows and explicit exclusions', () => {
  assert.equal(model.rows.filter(row => row.sourceRowId).length, 293)
  assert.equal(model.deviations.length, 100)
  assert.equal(model.coordinates.v8.binding.version, '150.4.0')
  assert.equal(model.coordinates.wit.extensions[0].world, 'cordis:plugin/plugin-with-event-registration@0.1.0')
  checkRows(model.rows, rows)
})

test('coverage rejects missing, duplicate, contradictory and waived exact rows', () => {
  const check = observed => phase('exact-coverage', () => checkRows(model.rows, observed))
  reject(() => check(undefined), 'exact-coverage', /missing release row evidence/)
  reject(() => check(rows.slice(1)), 'exact-coverage', /incomplete/)
  reject(() => check([...rows, rows[0]]), 'exact-coverage', /duplicate/)
  for (const [index, change] of [
    [outside, { status: 'pass' }], [exact, { status: 'out-of-profile' }],
    [exact, { waiver: true }], [exact, { platformId: 'other' }],
  ]) {
    const observed = rows.slice()
    observed[index] = { ...observed[index], ...change }
    reject(() => check(observed), 'exact-coverage', /contradictory or waived/)
  }
})

test('final requires approved current T117 evidence before checking artifacts', t => {
  const target = resolve(root, 'target')
  mkdirSync(target, { recursive: true })
  const sandbox = mkdtempSync(resolve(target, 't118-test-'))
  t.after(() => rmSync(sandbox, { recursive: true }))
  const tree = 'a'.repeat(40)
  const check = approval => verifyRelease(sandbox, tree, model, approval)
  reject(() => check(undefined), 't117-receipt', /missing approved/)
  reject(() => check('b'.repeat(64)), 't117-receipt', /ENOENT/)
  const directory = resolve(sandbox, 'target/production/T117')
  mkdirSync(directory, { recursive: true })
  const transitional = JSON.stringify({ tree, hostSha256: 'b'.repeat(64), scope: 'local staged release binary' })
  writeFileSync(resolve(directory, 'receipt.json'), transitional)
  reject(() => check('c'.repeat(64)), 't117-receipt', /unapproved/)
  reject(() => check(sha256(transitional)), 't117-receipt', /stale T117 source tree/)
  const stale = JSON.stringify({ status: 'pass', sourceTree: 'd'.repeat(40) })
  writeFileSync(resolve(directory, 'receipt.json'), stale)
  reject(() => check(sha256(stale)), 't117-receipt', /stale T117 source tree/)
})

test('final claims require the same release proof tree, matrix and rows', () => {
  const sourceTree = 'a'.repeat(40)
  const owners = [{ cases: rows.filter(row => row.status === 'pass').map(row => row.id),
    files: [{ path: 'target/conformance/owner.json', sha256: 'a'.repeat(64) }] }]
  const proof = { schemaVersion: 2, sourceTree, matrixSha256: model.inputs['conformance/matrix.json'], rows, owners }
  checkConformanceProof(sourceTree, model, proof, rows)
  assert.throws(() => checkConformanceProof('b'.repeat(40), model, proof, rows), /proof tree/)
  assert.throws(() => checkConformanceProof(sourceTree, model, { ...proof, matrixSha256: 'b'.repeat(64) }, rows), /proof matrix/)
  assert.throws(() => checkConformanceProof(sourceTree, model, proof, rows.slice(1)), /claims differ/)
  assert.throws(() => checkConformanceProof(sourceTree, model, { ...proof, owners: [] }, rows), /owner evidence differs/)
  const escaped = structuredClone(proof)
  escaped.owners[0].files[0].path = 'target/../Cargo.lock'
  assert.throws(() => checkConformanceProof(sourceTree, model, escaped, rows), /owner evidence must be under target/)
})

test('T117 binds both isolated generations to the imported closure and staged Host', () => {
  const roles = ['manifest', 'host', 'runtimeClosure', 'rustTrace', 'rustRows', 'rustInventory1', 'rustInventory2']
  const artifacts = Object.fromEntries(roles.map(role => [role, { sha256: sha256(role) }]))
  const release = { artifacts, build: { v8RuntimeVersion: '15.0.1' } }
  const manifest = { runtimeStorePaths: ['/nix/store/test-library'] }
  const trace = { backend: 'rust', generations: [{ pid: 3 }, { pid: 4 }] }
  const isolation = {
    filesystem: 'artifact-and-runtime-closure',
    network: 'private-loopback',
    manifestSha256: artifacts.manifest.sha256,
    hostSha256: artifacts.host.sha256,
    runtimeClosureSha256: artifacts.runtimeClosure.sha256,
    traceSha256: artifacts.rustTrace.sha256,
    rowsSha256: artifacts.rustRows.sha256,
    importedStorePaths: manifest.runtimeStorePaths,
    v8RuntimeVersion: release.build.v8RuntimeVersion,
    generations: [
      { pid: 3, inventorySha256: artifacts.rustInventory1.sha256 },
      { pid: 4, inventorySha256: artifacts.rustInventory2.sha256 },
    ],
  }
  checkIsolatedReplay(release, isolation, manifest, trace)
  for (const invalid of [
    { filesystem: 'build-machine' },
    { importedStorePaths: [] },
    { hostSha256: sha256('other Host') },
    { runtimeClosureSha256: sha256('other closure') },
    { generations: isolation.generations.slice(0, 1) },
    { generations: isolation.generations.toReversed() },
  ]) {
    assert.throws(() => checkIsolatedReplay(release, { ...isolation, ...invalid }, manifest, trace))
  }
})

test('T117 rejects stale builds and substituted closure, runtime version, or replay evidence', () => {
  const tree = 'a'.repeat(40)
  const comparator = sha256('comparator')
  const artifacts = Object.fromEntries(
    ['host', 'runtimeClosure', 'officialInventory1', 'rustInventory2', 'rustRows', 'conformance', 'comparator']
      .map(role => [role, { sha256: sha256(role) }]))
  const release = { artifacts, build: { v8RuntimeVersion: '15.0.1' } }
  const pair = {
    sourceTree: tree, archiveSha256: t117V8ArchiveSha256,
    hostSha256: [artifacts.host.sha256, artifacts.host.sha256],
    runtimeClosureSha256: artifacts.runtimeClosure.sha256,
    v8RuntimeVersion: '15.0.1', comparatorSha256: comparator,
    observations: Object.fromEntries(Object.entries(artifacts).slice(2)
      .map(([role, artifact]) => [role, artifact.sha256])),
  }
  checkPairedBuild(tree, release, pair, comparator)
  for (const invalid of [
    { sourceTree: 'b'.repeat(40) },
    { archiveSha256: sha256('alternate archive') },
    { hostSha256: [artifacts.host.sha256, sha256('different host')] },
    { runtimeClosureSha256: sha256('different closure') },
    { v8RuntimeVersion: '15.0.2' },
    { comparatorSha256: sha256('different comparator') },
    { observations: { ...pair.observations, rustInventory2: sha256('different generation') } },
  ]) {
    assert.throws(() => checkPairedBuild(tree, release, { ...pair, ...invalid }, comparator))
  }
})
