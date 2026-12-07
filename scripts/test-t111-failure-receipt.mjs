import assert from 'node:assert/strict'
import {spawnSync} from 'node:child_process'
import fs from 'node:fs'
const path = 'target/production/T111/self-test'
const result = spawnSync(process.execPath, ['scripts/verify-t111.mjs'], {
  env: {...process.env, T111_EVIDENCE_DIR:path, T111_INJECT_FAILURE:'1'}, encoding:'utf8'
})
assert.notEqual(result.status, 0)
const receipt = JSON.parse(fs.readFileSync(`${path}/receipt.json`))
assert.equal(receipt.status, 'fail')
assert.ok(receipt.failure)
assert.equal(receipt.failurePhase, 'startup')
assert.equal(receipt.terminal, 'validation-failed')
assert.notEqual(spawnSync(process.execPath, ['scripts/verify-t111.mjs', '--validate', `${path}/receipt.json`]).status, 0)
console.log('T111 failed-command receipt rejected')
