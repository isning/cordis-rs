import fs from 'node:fs'
import assert from 'node:assert/strict'
import {createHash} from 'node:crypto'
import {execFileSync} from 'node:child_process'
import {controls} from './t108-mutations.mjs'
export const terminalFact = 'T108 attempts=1,1,1,1 failures=panic,error terminal=complete services=0 ordinary_fibers=0'
const assertionIds = ['T108/A1/8803c0ddee5d', 'T108/A2/86c6b6bb3e6d', 'T108/A3/c4290192eee1']
const ownerTests = [
  't108_cleanup_failures/parked_error_panic_success_are_attempted_once',
  't108_cleanup_failures/concurrent_cleanup_retains_a_child_deadline_failure',
]
export function planEvidence(dir) {
  const focused = fs.readFileSync(`${dir}/focused.log`, 'utf8')
  for (const owner of ownerTests) {
    const name = owner.split('/')[1]
    assert.ok(focused.split(/\r?\n/).includes(`test ${name} ... ok`), `missing owner test ${owner}`)
  }
  const logPath = `${dir}/owners.log`
  const evidence = [
    focused,
    ...controls.map(name => `=== mutation ${name} ===\n${fs.readFileSync(`${dir}/${name}.log`, 'utf8')}`),
  ].join('\n')
  const logSha256 = createHash('sha256').update(evidence).digest('hex')
  const ownerTest = ownerTests.join(', ')
  const assertions = assertionIds.map(id => ({id, status:'pass', ownerTest, logPath, logSha256}))
  return {assertions, evidence, logPath}
}

export function validate(dir) {
  const r = JSON.parse(fs.readFileSync(`${dir}/receipt.json`))
  if (r.schemaVersion !== 1 || r.ticket !== 'T108' || r.status !== 'pass' || r.controls?.length !== controls.length) throw Error('invalid T108 receipt')
  const log = fs.readFileSync(`${dir}/focused.log`)
  if (createHash('sha256').update(log).digest('hex') !== r.logSha256) throw Error('focused digest mismatch')
  if (r.revision !== execFileSync('git', ['rev-parse', 'HEAD'], {encoding:'utf8'}).trim()) throw Error('source revision mismatch')
  if (r.terminalFacts?.length !== 1 || r.terminalFacts[0] !== terminalFact || !log.toString().split(/\r?\n/).includes(terminalFact)) throw Error('missing terminal facts')
  for (const name of controls) {
    const fact = r.controls.filter(c => c.name === name)
    if (fact.length !== 1 || fact[0].status !== 101) throw Error(`missing control ${name}`)
    const log = fs.readFileSync(`${dir}/${name}.log`, 'utf8')
    const expected = {'skip-after-failure':'T108 attempt-all','drop-failure':'T108 retained failures','early-terminal':'T108 terminal barrier'}[name]
    if (fact[0].assertion !== expected || !log.includes(expected) || !log.includes('test result: FAILED')) throw Error(`invalid control ${name}`)
  }
  assert.equal(r.sourceRevision, r.revision)
  const {assertions, evidence, logPath} = planEvidence(dir)
  assert.deepEqual(r.assertions, assertions)
  assert.equal(fs.readFileSync(logPath, 'utf8'), evidence)
}
if (process.argv[1]?.endsWith('/validate-t108-receipt.mjs')) { validate(process.argv[2] ?? 'target/production/T108'); console.log('PASS T108 receipt') }
