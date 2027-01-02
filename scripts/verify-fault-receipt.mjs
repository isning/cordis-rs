import fs from 'node:fs'
import assert from 'node:assert/strict'
import {createHash} from 'node:crypto'
import {execFileSync} from 'node:child_process'
import {assertionOwners, validateEvidence, validateSupervisorEvidence, ids, facts, requiredInputPaths, supervisorFacts} from './fault-stage-evidence.mjs'
const receipt = JSON.parse(fs.readFileSync(process.argv[2] ?? 'target/conformance/fault-isolation/receipt.json'))
const digest = data => createHash('sha256').update(data).digest('hex')
assert.equal(receipt.ticket,'T107')
assert.equal(receipt.status,'pass')
assert.equal(receipt.sourceRevision,execFileSync('git',['rev-parse','HEAD'],{encoding:'utf8'}).trim())
assert.deepEqual(receipt.assertions.map(a => a.id),ids)
assert.deepEqual(Object.keys(receipt.inputs).sort(),[...requiredInputPaths].sort())
for (const path of requiredInputPaths) assert.equal(digest(fs.readFileSync(path)),receipt.inputs[path],path)
const log = fs.readFileSync(receipt.logPath)
assert.equal(digest(log),receipt.logSha256)
const observed = validateEvidence(log.toString())
assert.deepEqual(observed,receipt.observedOwnerTests)
const owners = assertionOwners(observed)
for (const assertion of receipt.assertions) {
  assert.equal(assertion.status,'pass')
  assert.deepEqual(assertion.ownerTests,owners[assertion.id])
  if ('ownerTest' in assertion || 'logPath' in assertion || 'logSha256' in assertion) {
    assert.equal(assertion.ownerTest, owners[assertion.id].join(', '))
    assert.equal(assertion.logPath, receipt.logPath)
    assert.equal(assertion.logSha256, receipt.logSha256)
  }
}
assert.deepEqual(receipt.observedSupervisorFacts,supervisorFacts)
const supervisorLog = validateSupervisorEvidence(receipt.supervisorEvidence)
assert.equal(digest(supervisorLog),receipt.supervisorEvidence.logSha256)
assert.deepEqual(receipt.terminalFacts,facts)
assert.equal(receipt.terminal,'completed-descendants-drained')
console.log('PASS fault isolation receipt digests, required owners and terminal facts')
