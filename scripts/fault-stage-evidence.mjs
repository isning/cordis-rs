import fs from 'node:fs'
export const ids = ['T107/A1/dfef5f69f50e','T107/A2/86c6b6bb3e6d','T107/A3/c4290192eee1']
export const facts = ['manual','drain'].map(order => `T107 order=${order} cleanup=1 ordinary_fibers=0 joiners=3`)
export const supervisorFacts = [
  'success-descendants-drained',
  'timeout-term-kill-drained',
  'signal-descendants-drained',
]
export const requiredInputPaths = [
  'scripts/fault-owner-tests.json',
  'scripts/verify-fault-conformance.mjs',
  'scripts/verify-fault-receipt.mjs',
  'scripts/fault-stage-evidence.mjs',
  'scripts/fault-process-supervisor.mjs',
  'scripts/test-fault-failure-receipt.mjs',
  'crates/cordis-core/src/effect_group.rs',
  'crates/cordis-core/src/fiber/mod.rs',
  'crates/cordis-core/src/registry.rs',
  'crates/cordis-core/tests/t107_manual_dispose.rs',
  'crates/cordis-core/tests/effects.rs',
  'crates/cordis-core/tests/registry_removal.rs',
  'crates/cordis-core/tests/effect_group.rs',
  'crates/cordis-core/tests/held_caller_completion.rs',
]
export function validateSupervisorEvidence(evidence) {
  if (!evidence || typeof evidence.logPath !== 'string' || typeof evidence.logSha256 !== 'string') {
    throw new Error('missing retained supervisor evidence')
  }
  const log = fs.readFileSync(evidence.logPath, 'utf8')
  const lines = new Set(log.split(/\r?\n/))
  for (const fact of supervisorFacts) {
    if (!lines.has(`T107 supervisor ${fact}`)) throw new Error(`missing supervisor fact ${fact}`)
  }
  return log
}
export function assertionOwners(observedOwnerTests) {
  const focused = [
    't107_manual_dispose/manual_claim_first',
    't107_manual_dispose/drain_claim_first',
  ]
  for (const owner of focused) {
    if (!observedOwnerTests.includes(owner)) throw new Error(`missing assertion owner ${owner}`)
  }
  return {
    [ids[0]]: focused,
    [ids[1]]: focused,
    [ids[2]]: supervisorFacts.map(fact => `supervisor/${fact}`),
  }
}
export function validateEvidence(log) {
  const inventory = JSON.parse(fs.readFileSync('scripts/fault-owner-tests.json'))
  const targets = new Map()
  let lines
  for (const line of log.split(/\r?\n/)) {
    const header = /^\s*Running tests\/([\w-]+)\.rs \(.+\)$/.exec(line)
    if (header) {
      const target = header[1]
      if (targets.has(target)) throw new Error(`duplicate test target ${target}`)
      lines = []
      targets.set(target, lines)
    } else {
      lines?.push(line)
    }
  }
  const observed = []
  for (const [target, tests] of Object.entries(inventory)) {
    const source = fs.readFileSync(`crates/cordis-core/tests/${target}.rs`,'utf8')
    const lines = targets.get(target)
    if (!lines) throw new Error(`missing test target ${target}`)
    for (const test of tests) {
      if (!source.includes(`fn ${test.split('::').at(-1)}(`)) throw new Error(`missing owner source ${target}/${test}`)
      const prefix = `test ${test} ... `
      const matching = lines.filter(line => line.startsWith(prefix))
      if (matching.length !== 1 || matching[0] !== `${prefix}ok`) {
        throw new Error(`missing or ambiguous successful owner ${target}/${test}`)
      }
      observed.push(`${target}/${test}`)
    }
  }
  for (const fact of facts) if (!targets.get('t107_manual_dispose').includes(fact)) throw new Error(`missing terminal fact ${fact}`)
  return observed
}
