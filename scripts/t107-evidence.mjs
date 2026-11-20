import fs from 'node:fs'
export const ids = ['T107/A1/dfef5f69f50e','T107/A2/86c6b6bb3e6d','T107/A3/c4290192eee1']
export const facts = ['manual','drain'].map(order => `T107 order=${order} cleanup=1 ordinary_fibers=0 joiners=3`)
export const supervisorFacts = [
  'success-descendants-drained',
  'timeout-term-kill-drained',
  'signal-descendants-drained',
]
export const requiredInputPaths = [
  'scripts/t107-owner-tests.json',
  'scripts/verify-t107.mjs',
  'scripts/verify-t107-receipt.mjs',
  'scripts/t107-evidence.mjs',
  'scripts/t107-process-supervisor.mjs',
  'scripts/test-t107-failure-receipt.mjs',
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
  for (const fact of supervisorFacts) {
    if (!log.includes(`T107 supervisor ${fact}`)) throw new Error(`missing supervisor fact ${fact}`)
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
  const inventory = JSON.parse(fs.readFileSync('scripts/t107-owner-tests.json'))
  const observed = []
  for (const [target, tests] of Object.entries(inventory)) {
    const source = fs.readFileSync(`crates/cordis-core/tests/${target}.rs`,'utf8')
    for (const test of tests) {
      if (!source.includes(`fn ${test}(`)) throw new Error(`missing owner source ${target}/${test}`)
      const start = log.indexOf(`test ${test} ... `)
      const rest = start < 0 ? '' : log.slice(start + `test ${test} ... `.length).split('\ntest ')[0]
      if (!/^ok$/m.test(rest)) throw new Error(`missing successful owner ${target}/${test}`)
      observed.push(`${target}/${test}`)
    }
  }
  for (const fact of facts) if (!log.includes(fact)) throw new Error(`missing terminal fact ${fact}`)
  return observed
}
