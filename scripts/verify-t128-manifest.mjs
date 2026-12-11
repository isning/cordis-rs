#!/usr/bin/env node

import { readFileSync } from 'node:fs'
import { pathToFileURL } from 'node:url'

export function readCapabilityManifest(path) {
  const prefix = 'T128_EVIDENCE_MANIFEST='
  const lines = readFileSync(path, 'utf8').split(/\r?\n/).filter(line => line.startsWith(prefix))
  if (lines.length !== 1) throw new Error('expected exactly one T128 evidence manifest')
  const manifest = JSON.parse(lines[0].slice(prefix.length))
  const receipts = manifest.cells
  if (!Array.isArray(receipts) || receipts.length !== 9) {
    throw new Error(`expected 9 matrix receipts, received ${receipts?.length}`)
  }
  const languages = ['rust', 'v8', 'wasm']
  const expectedEvidence = new Map([
    ['happy', ['all-load-plan-members-active', 'load-plan-member-states']],
    ['owner-transfer', ['destination-trigger-retained-owner', 'destination-owner-commit']],
    ['borrow', ['destination-invoked-retained-borrow', 'destination-borrow-call']],
    ['record-variant-bytes', ['callback-validated-record-variant-bytes', 'destination-payload-validator']],
    ['callback', ['source-generation-ledger-has-one-exact-borrow-entry', 'source-generation-callback-ledger']],
    ['future-operation', ['callback-operation-awaited', 'capability-operation-settlement']],
    ['stream-backpressure', ['sender-pending-at-zero-credit-checkpoint', 'source-core-checkpoint']],
    ['two-item-ordering', ['receiver-observed-two-items-in-order', 'source-receiver-sequence']],
    ['typed-refusal', ['malformed-call-returned-precommit-recovery', 'core-precommit-refusal']],
    ['rollback', ['recovered-owner-kept-exact-occurrence', 'source-owner-recovery']],
    ['harness-shutdown', ['harness-member-receipts-all-disposed', 'harness-member-receipts']],
    ['stale-authority', ['old-owner-release-typed-refusal', 'core-old-owner-control']],
    ['terminal-zero', ['cell-executor-and-retained-ledgers-zero', 'cell-executor-ledgers']],
  ])
  const seen = new Set()
  for (const receipt of receipts) {
    const key = `${receipt.source}->${receipt.destination}`
    if (!languages.includes(receipt.source) || !languages.includes(receipt.destination) || seen.has(key)) {
      throw new Error(`invalid or duplicate matrix cell ${key}`)
    }
    seen.add(key)
    if (!Array.isArray(receipt.assertions)) throw new Error(`${key} assertions are absent`)
    if (receipt.assertions.length !== expectedEvidence.size) {
      throw new Error(`${key} has ${receipt.assertions.length} assertions, expected ${expectedEvidence.size}`)
    }
    const remaining = new Map(expectedEvidence)
    for (const item of receipt.assertions) {
      const expected = remaining.get(item.class)
      if (!expected || item.fact !== expected[0] || item.source !== expected[1]) {
        throw new Error(`${key} has invalid evidence mapping for ${item.class}`)
      }
      remaining.delete(item.class)
    }
  }
  const matrixRequired = new Map([
    ['root-only', 'runtime-snapshot-has-only-root'],
    ['capability-zero', 'core-capability-ledger-zero'],
  ])
  if (!Array.isArray(manifest.matrix) || manifest.matrix.length !== matrixRequired.size) {
    throw new Error('matrix-level receipt inventory is invalid')
  }
  for (const item of manifest.matrix) {
    if (matrixRequired.get(item.class) !== item.fact || item.passed !== true) {
      throw new Error(`invalid matrix-level fact ${item.class}/${item.fact}`)
    }
    matrixRequired.delete(item.class)
  }
  if (matrixRequired.size) throw new Error('matrix-level receipt is incomplete')
  return manifest
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  if (!process.argv[2]) throw new Error('usage: verify-t128-manifest.mjs <cargo-test-log>')
  readCapabilityManifest(process.argv[2])
  console.log('PASS T128 9-cell structured capability evidence manifest')
}
