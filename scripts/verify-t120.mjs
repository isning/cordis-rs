import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { linkSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, writeFileSync } from 'node:fs'
import { dirname, resolve } from 'node:path'
import { assertEvidenceTree } from './conformance-authority.mjs'
import { checkRows, documentBytes, phase, sha256 } from './t118-release.mjs'

const root = resolve(import.meta.dirname, '..')
const directory = 'target/production/T120'
const output = `${directory}/receipt.json`
const runbook = 'docs/production/t120-release-gate.md'
const planPath = 'docs/production/dependency-plan.json'
const matrixPath = 'conformance/matrix.json'
const prerequisites = ['T114', 'T115', 'T116', 'T117', 'T118', 'T119']
const reviewedBenchmark = {
  tree: 'a2d01c83a15fd1fb48b9897158ddd8607acf80ba',
  sha256: '6953216e188ad5a9c37be5f69a85f750242b42b08c67d67c50d928edc0444c0b',
  review: 'https://github.com/isning/mygo-int/issues/227#issuecomment-6999539468',
}

const git = (...args) => execFileSync('git', args, { cwd: root, encoding: 'utf8' }).trim()

function readEvidenceBytes(base, path) {
  const file = resolve(base, path)
  assert.ok(file.startsWith(base + '/') && realpathSync(file) === file, `redirected evidence: ${path}`)
  return readFileSync(file)
}

function checkEvidenceDigest(path, actual, expected) {
  assert.match(expected ?? '', /^[a-f0-9]{64}$/, `missing approved digest: ${path}`)
  assert.equal(actual, expected, `evidence digest mismatch: ${path}`)
}

export function readEvidence(base, path, expected) {
  const bytes = readEvidenceBytes(base, path)
  checkEvidenceDigest(path, sha256(bytes), expected)
  return JSON.parse(bytes)
}

export function checkReleaseChain(source, receipts, manifest) {
  for (const id of ['T117', 'T118', 'T119']) {
    const { receipt } = receipts[id]
    assert.equal(receipt.sourceTree, source.tree, `${id} candidate tree differs`)
    assert.equal(receipt.sourceRevision, source.revision, `${id} candidate revision differs`)
  }
  assert.deepEqual(manifest.source, source)
  assert.equal(manifest.status, 'pass')
  assert.equal(manifest.evidence.approval, receipts.T117.sha256, 'T118 points to another T117 receipt')
  assert.deepEqual(manifest.evidence.releaseEvidence, receipts.T117.receipt.releaseEvidence)
  for (const id of ['T117', 'T118']) {
    assert.equal(receipts.T119.receipt.dependencies?.[id], receipts[id].sha256, `T119 points to another ${id} receipt`)
  }
}

export function checkStageRows(matrix, rows) {
  const results = new Map(rows.map(row => [row.id, row]))
  for (const row of matrix) {
    if (!row.mandatory || row.evidenceKind !== 'official-js') continue
    const result = results.get(row.id)
    const expected = row.applicability === 'out-of-profile' ? 'out-of-profile' : 'pass'
    assert.ok(result?.status === expected
      && ![row, result].some(value => Object.keys(value).some(key => /waiv|exclusion/i.test(key))),
    `mandatory exact row lacks unwaived evidence: ${row.id}`)
  }
  checkRows(matrix, rows)
}

function documents(reportPath) {
  const source = phase('candidate', () => ({ tree: assertEvidenceTree(root), revision: git('rev-parse', 'HEAD') }))
  const read = path => readFileSync(resolve(root, path))
  const plan = JSON.parse(read(planPath))
  const ticket = plan.tickets.find(item => item.ticket === 'T120')
  assert.deepEqual(ticket.effectiveDependencies, prerequisites)
  const receipts = {}
  const approved = {
    T115: process.env.CORDIS_T120_APPROVED_T115_SHA256,
    T116: reviewedBenchmark.sha256,
    T117: process.env.CORDIS_T118_APPROVED_T117_SHA256,
    T118: process.env.CORDIS_T119_APPROVED_T118_SHA256,
  }
  for (const id of prerequisites) {
    phase(id, () => {
      const input = plan.tickets.find(item => item.ticket === id)
      const path = input.outputs.find(item => item.kind === 'validation-receipt').path
      const bytes = readEvidenceBytes(root, path)
      const sha = sha256(bytes)
      if (Object.hasOwn(approved, id)) checkEvidenceDigest(path, sha, approved[id])
      const receipt = JSON.parse(bytes)
      assert.ok(receipt.assertions.every(assertion => assertion.status === 'pass'))
      if (id === 'T116') assert.equal(receipt.sourceTree, reviewedBenchmark.tree)
      if (['T115', 'T117', 'T118', 'T119'].includes(id)) {
        assert.equal(receipt.sourceTree, source.tree)
        assert.equal(receipt.sourceRevision, source.revision)
      }
      // The T119 verifier checks T118, which verifies the approved T117 chain.
      if (id !== 'T117' && id !== 'T118') {
        try {
          execFileSync(process.execPath, ['scripts/validate-ticket-evidence.mjs', id, path],
            { cwd: root, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] })
        } catch (error) {
          throw new Error(`owner validation failed: ${error.stderr?.trim() || error.message}`, { cause: error })
        }
      }
      assert.equal(sha256(read(path)), sha, 'prerequisite receipt changed during verification')
      receipts[id] = { path, sha256: sha, receipt }
    })
  }
  const report = phase('release-chain', () => {
    const manifest = readEvidence(root, 'target/release-evidence/compatibility-manifest.json',
      receipts.T118.receipt.compatibilityManifestSha256)
    checkReleaseChain(source, receipts, manifest)
    const matrix = JSON.parse(read(matrixPath)).cases
    checkStageRows(matrix, manifest.evidence.rows)
    const inventoryPath = `target/production/T114/${receipts.T114.receipt.inventory}`
    const inventory = readEvidence(root, inventoryPath, receipts.T114.receipt.assertions[0].logSha256)
    checkStageRows(matrix, inventory.release.rows.map(row => ({
      id: row.id, profileId: row.profileId, platformId: row.platformId, status: row.status,
    })))
    const deviations = readEvidence(root, 'target/release-evidence/deviation-report.json',
      receipts.T118.receipt.deviationReportSha256)
    const result = readEvidence(root, 'target/production/T119/run/result.json', receipts.T119.receipt.resultSha256)
    assert.equal(result.source.buildTree, source.tree)
    return {
      schemaVersion: 1, ticket: 'T120', status: 'pass', source,
      inputs: { ...manifest.inputs, [runbook]: sha256(read(runbook)) },
      prerequisites: Object.fromEntries(Object.entries(receipts).map(([id, { receipt, ...ref }]) => [id, {
        ...ref, sourceTree: receipt.sourceTree, sourceRevision: receipt.sourceRevision, assertions: receipt.assertions,
      }])),
      conformance: { inventoryPath, ownerProof: inventory.release.sha256, ownerTree: inventory.release.sourceTree },
      platform: { scope: manifest.coordinates.platforms, evidence: 'T115' },
      benchmark: { ...reviewedBenchmark, platform: 'Linux x86_64 V8 release',
        samples: { processFirst: 2, processWarm: 20 },
        metrics: ['actor', 'Runtime', 'first apply', 'synchronous bridge', 'process RSS', 'hard interrupt', 'cleanup'],
        gaps: ['asynchronous bridge latency', 'per-isolate memory', 'cross-platform performance'] },
      compatibility: { coordinates: manifest.coordinates, differential: manifest.evidence.differentialEnvironment,
        dshTree: manifest.evidence.dshTree, rows: manifest.rows },
      deployment: { resultSha256: receipts.T119.receipt.resultSha256, artifacts: result.artifacts },
      deviations, stopConditions: ticket.stopConditions,
    }
  })
  phase('candidate', () => {
    assertEvidenceTree(root, source.tree)
    assert.equal(git('rev-parse', 'HEAD'), source.revision, 'candidate revision changed during verification')
    for (const { path, sha256: expected } of Object.values(receipts)) {
      assert.equal(sha256(read(path)), expected, `prerequisite receipt changed during verification: ${path}`)
    }
  })
  const receipt = {
    schemaVersion: 1, ticket: 'T120', status: 'pass', sourceRevision: source.revision, sourceTree: source.tree,
    report: { path: reportPath, sha256: sha256(documentBytes(report)) },
    assertions: ticket.validationAssertions.map(({ id }) => ({ id, status: 'pass' })),
  }
  return { report, receipt }
}

export function validateT120(path, observed) {
  assert.equal(path, resolve(root, output))
  assert.equal(realpathSync(path), path)
  assert.match(observed.report?.path ?? '', /^target\/production\/T120\/run-[a-zA-Z0-9]+\/stage-report\.json$/)
  const { report, receipt } = documents(observed.report.path)
  assert.deepEqual(observed, receipt)
  assert.deepEqual(readEvidence(root, receipt.report.path, receipt.report.sha256), report)
}

if (resolve(process.argv[1] ?? '') === import.meta.filename) {
  assert.equal(process.argv.length, 2, 'usage: node scripts/verify-t120.mjs')
  mkdirSync(resolve(root, directory), { recursive: true })
  const run = mkdtempSync(resolve(root, directory, 'run-'))
  const reportPath = `${directory}/${run.split('/').at(-1)}/stage-report.json`
  try {
    const { report, receipt } = documents(reportPath)
    writeFileSync(resolve(root, reportPath), documentBytes(report), { flag: 'wx' })
    const pending = resolve(dirname(resolve(root, reportPath)), 'receipt.json')
    writeFileSync(pending, documentBytes(receipt), { flag: 'wx' })
    linkSync(pending, resolve(root, output))
    console.log(`T120 release gate passed: ${output}`)
  } catch (error) {
    writeFileSync(resolve(run, 'failure.json'), documentBytes({
      schemaVersion: 1, ticket: 'T120', status: 'fail', phase: error.phase ?? 'publish', error: error.message,
    }), { flag: 'wx' })
    console.error(error.message)
    process.exitCode = 1
  }
}
