import assert from 'node:assert/strict'
import { mkdirSync, readFileSync, realpathSync, writeFileSync } from 'node:fs'
import { basename, resolve } from 'node:path'
import { documentBytes, phase, releaseDocuments } from './t118-release.mjs'

const root = resolve(import.meta.dirname, '..')
const output = resolve(root, 'target/release-evidence')
const ticketOutput = resolve(root, 'target/production/T118')
const receiptPath = resolve(ticketOutput, 'receipt.json')
const manifestPath = resolve(output, 'compatibility-manifest.json')
const deviationsPath = resolve(output, 'deviation-report.json')

function assertDocument(path, bytes) {
  assert.equal(realpathSync(path), path, 'redirected T118 document')
  assert.equal(readFileSync(path, 'utf8'), bytes, `stale or contradictory document: ${path}`)
}

function publishDocument(path, document) {
  const bytes = documentBytes(document)
  try {
    writeFileSync(path, bytes, { flag: 'wx' })
  } catch (error) {
    if (error.code !== 'EEXIST') throw error
    assertDocument(path, bytes)
  }
}

export function validateT118(path) {
  phase('t118-receipt', () => assert.equal(path, receiptPath))
  const { manifest, deviations, receipt } = releaseDocuments(root, options('final'))
  phase('t118-documents', () => {
    for (const [file, document] of [[manifestPath, manifest], [deviationsPath, deviations], [path, receipt]]) {
      assertDocument(file, documentBytes(document))
    }
  })
}

function options(mode) {
  return {
    final: mode === 'final', approval: process.env.CORDIS_T118_APPROVED_T117_SHA256,
    fixture: process.env.CORDIS_T118_DSH_ROOT, oracle: process.env.CORDIS_T118_ORACLE_DIR,
  }
}

if (resolve(process.argv[1] ?? '') === resolve(import.meta.filename)) {
  const [mode, ...extra] = process.argv.slice(2)
  assert.ok(['framework', 'final'].includes(mode) && extra.length === 0,
    'usage: node scripts/verify-t118.mjs framework|final')
  mkdirSync(ticketOutput, { recursive: true })
  assert.equal(realpathSync(ticketOutput), ticketOutput, 'redirected T118 ticket directory')
  try {
    const { manifest, deviations, receipt } = releaseDocuments(root, options(mode))
    phase('write-documents', () => {
      const directory = receipt ? output : resolve(output, 'framework')
      mkdirSync(directory, { recursive: true })
      assert.equal(realpathSync(directory), directory, 'redirected T118 output directory')
      for (const [path, document] of [[manifestPath, manifest], [deviationsPath, deviations]]) {
        publishDocument(resolve(directory, basename(path)), document)
      }
      if (receipt) publishDocument(receiptPath, receipt)
    })
    console.log(`T118 ${manifest.status}`)
  } catch (error) {
    writeFileSync(resolve(ticketOutput, 'failure.json'), documentBytes({
      schemaVersion: 1, ticket: 'T118', status: 'fail', phase: error.phase, error: error.message,
    }))
    console.error(error.message)
    process.exitCode = 1
  }
}
