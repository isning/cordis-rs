import assert from 'node:assert/strict'
import fs from 'node:fs'
import {createHash} from 'node:crypto'
import {spawnSync} from 'node:child_process'
import {assertExactResult} from './exact-conformance-evidence.mjs'
import {installSupervisorSignalHandlers, runSupervised} from './t107-process-supervisor.mjs'

const dir = 'target/production/T109'
const owners = [
  ['apply', 'v8_actor_lifecycle', 't109_hard_interrupt_must_retire_the_poisoned_domain'],
  ['sync-listener', 'v8_actor_lifecycle', 'p5_interrupt_retires_an_executing_sync_listener'],
  ['callback', 'portable_event_v8', 'active_generated_v8_waterfall_hard_interrupt_joins_the_suspended_generation'],
  ['disposer', 'promise_effects_differential', 't109_disposer_interrupt_retires_poisoned_isolate_and_preserves_peer'],
]
const ids = ['T109/A1/0b7c26c5cdb3', 'T109/A2/86c6b6bb3e6d', 'T109/A3/c4290192eee1']
const compiler = 'rustc 1.98.1 (48a229cea 2026-09-01)'
const sha256 = value => createHash('sha256').update(value).digest('hex')

function terminalLine(phase) {
  const publications = phase === 'callback'
    ? 'instance_closes=2 stale_publication=refused peer_publication=retained stale_callback=absent'
    : 'instance_closes=1 publications=0'
  return `T109 ${phase} target=interrupted peer=healthy stale_admission=refused ${publications} resources=0`
}

function validateOwner([phase, , test], log) {
  const lines = log.split(/\r?\n/)
  assertExactResult(log, test)
  assert.equal(lines.filter(line => line === terminalLine(phase)).length, 1)
  const diagnostic = lines.filter(line => line.startsWith(`T109 ${phase} receipt: `))
  assert.equal(diagnostic.length, 1)
  if (phase === 'callback') {
    assert.match(diagnostic[0], /kind: Panic, diagnostic: "(portable Event listener execution interrupted|evaluate portable Event listener invocation: Uncaught Error: execution terminated)"/)
  } else {
    const ownerPhase = phase === 'disposer' ? 'cleanup' : 'activate'
    assert.ok(diagnostic[0].endsWith(`V8 guest was interrupted during ${ownerPhase}`))
  }
}

function commandOutput(command, args, {trim = true, maxBuffer} = {}) {
  const result = spawnSync(command, args, {encoding: 'utf8', maxBuffer})
  assert.equal(result.status, 0, result.error?.message ?? result.stderr)
  return trim ? result.stdout.trim() : result.stdout
}

function validateCompiler(version) {
  assert.equal(version.split('\n')[0], compiler)
  assert.match(version, /^release: 1\.98\.1$/m)
}

if (process.argv.includes('--self-test')) {
  for (const owner of owners) {
    const [phase, , test] = owner
    const diagnostic = phase === 'callback'
      ? 'kind: Panic, diagnostic: "portable Event listener execution interrupted"'
      : `V8 guest was interrupted during ${phase === 'disposer' ? 'cleanup' : 'activate'}`
    const lines = [
      'running 1 test',
      `T109 ${phase} receipt: ${diagnostic}`,
      terminalLine(phase),
      `test ${test} ... ok`,
      'test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s',
    ]
    const log = lines.join('\n')
    validateOwner(owner, log)
    for (const line of lines) assert.throws(() => validateOwner(owner, log.replace(line, '')))
    assert.throws(() => validateOwner(owner, log.replace(/instance_closes=\d+/, 'instance_closes=3')))
    assert.throws(() => validateOwner(owner, log.replace(diagnostic, 'wrong failure stage')))
    assert.throws(() => validateOwner(owner, log.replace('0 failed', '1 failed')))
    if (phase === 'callback') {
      assert.throws(() => validateOwner(owner, log.replace('stale_publication=refused', 'stale_publication=accepted')))
    }
  }
  assert.throws(() => validateCompiler('rustc 1.99.1\nrelease: 1.99.1'))
  console.log('T109 receipt negative controls passed')
} else {
  fs.mkdirSync(dir, {recursive: true})
  const receiptPath = `${dir}/receipt.json`
  const receipt = {schemaVersion: 1, ticket: 'T109', status: 'fail', phase: 'toolchain', terminal: 'incomplete'}
  const save = () => fs.writeFileSync(receiptPath, JSON.stringify(receipt, null, 2) + '\n')
  save()
  installSupervisorSignalHandlers(({terminal}) => {
    receipt.terminal = terminal
    save()
  })
  try {
    const rustc = commandOutput('rustc', ['-vV'])
    validateCompiler(rustc)
    const cargo = commandOutput('cargo', ['--version'])
    assert.match(cargo, /^cargo 1\.98\.1 /)
    // Check the compiler selected by Cargo, including any workspace wrappers.
    validateCompiler(commandOutput('cargo', ['rustc', '--locked', '-p', 'cordis-js-exact-prototype', '--lib', '--', '-vV']))
    receipt.toolchain = {rustc, cargo}
    receipt.sourceRevision = commandOutput('git', ['rev-parse', 'HEAD'])
    receipt.sourcePatchSha256 = sha256(commandOutput('git', ['diff', 'HEAD', '--binary'], {trim: false, maxBuffer: 16 * 1024 * 1024}))
    const testDir = 'crates/cordis-js-exact-prototype/tests'
    const evidenceSources = [
      'scripts/verify-t109.mjs', 'scripts/t107-process-supervisor.mjs', 'scripts/exact-conformance-evidence.mjs',
      'docs/production/dependency-plan.json', 'Cargo.lock', 'rust-toolchain.toml',
      `${testDir}/support/t109.rs`, ...[...new Set(owners.map(([, suite]) => suite))].map(suite => `${testDir}/${suite}.rs`),
    ]
    receipt.evidenceSources = Object.fromEntries(evidenceSources.map(path => [path, sha256(fs.readFileSync(path))]))
    const parts = []
    for (const owner of owners) {
      const [stage, suite, test] = owner
      receipt.phase = `owner:${stage}:${test}`
      receipt.logPath = `${dir}/${stage}.log`
      save()
      const logFd = fs.openSync(receipt.logPath, 'w')
      try {
        await runSupervised('cargo', [
          'test', '--locked', '-p', 'cordis-js-exact-prototype', '--features', 'test-support',
          '--test', suite, test, '--', '--exact', '--nocapture',
        ], {logFd, timeoutMs: 300_000, terminationGraceMs: 1_000})
      } finally {
        fs.closeSync(logFd)
      }
      const log = fs.readFileSync(receipt.logPath, 'utf8')
      validateOwner(owner, log)
      parts.push(`=== ${suite}::${test} ===\n${log}`)
    }
    receipt.phase = 'receipt'
    assert.equal(commandOutput('git', ['rev-parse', 'HEAD']), receipt.sourceRevision)
    assert.equal(sha256(commandOutput('git', ['diff', 'HEAD', '--binary'], {trim: false, maxBuffer: 16 * 1024 * 1024})),
      receipt.sourcePatchSha256, 'T109 source changed during verification')
    for (const [file, expected] of Object.entries(receipt.evidenceSources)) {
      assert.equal(sha256(fs.readFileSync(file)), expected, `T109 input changed: ${file}`)
    }
    receipt.logPath = `${dir}/owners.log`
    const log = parts.join('\n')
    fs.writeFileSync(receipt.logPath, log)
    receipt.assertions = ids.map(id => ({
      id,
      status: 'pass',
      ownerTest: owners.map(([, suite, test]) => `${suite}::${test}`).join(', '),
      logPath: receipt.logPath,
      logSha256: sha256(log),
    }))
    receipt.status = 'pass'
    receipt.terminal = 'completed-descendants-drained'
    save()
  } catch (error) {
    receipt.status = 'fail'
    receipt.terminal = error.terminal ?? 'validation-failed'
    receipt.diagnostic = String(error)
    save()
    console.error(error)
    process.exitCode = 1
  }
}
