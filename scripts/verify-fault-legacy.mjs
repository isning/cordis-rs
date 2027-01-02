import fs from 'node:fs'
import {createHash} from 'node:crypto'
import {assertExactResult} from './exact-conformance-evidence.mjs'
import {installSupervisorSignalHandlers, runSupervised, verifyProcessGroupSupervisor} from './fault-process-supervisor.mjs'

const suites = JSON.parse(fs.readFileSync('scripts/fault-conformance-cases.json'))
fs.mkdirSync('target', {recursive:true})
installSupervisorSignalHandlers()
const supervisionLog = await verifyProcessGroupSupervisor()
const supervision = {
  log: supervisionLog,
  sha256: createHash('sha256').update(fs.readFileSync(supervisionLog)).digest('hex'),
}
console.log('PASS process-group supervision (success, timeout and runner-interrupt cleanup)')
const out = fs.mkdtempSync('target/fault-isolation-')
const evidence = []
for (const suite of suites) {
  const features = {
    'cordis-core': 'internal-api experimental-foreign',
    'cordis-executor': 'experimental-foreign',
    'cordis-js-exact-prototype': 'test-support',
    'cordis-executor': 'experimental-foreign',
  }[suite.package]
  const baseArgs = ['test', '--locked', '-p', suite.package, '--test', suite.target]
  if (features) baseArgs.push('--features', features)
  if (suite.library) baseArgs.splice(baseArgs.indexOf('--test'), 2, '--lib')
  const file = `${out}/${suite.package}-${suite.target}.log`
  const run = async (args, path) => {
    const logFd = fs.openSync(path, 'w')
    try {
      await runSupervised('cargo', args, {
        logFd,
        timeoutMs: 180_000,
        terminationGraceMs: 5_000,
      })
    } catch (error) {
      throw new Error(`${path}: ${error.message}`, {cause: error})
    } finally {
      fs.closeSync(logFd)
    }
    return fs.readFileSync(path, 'utf8')
  }

  const log = suite.isolated ? '' : await run([
    ...baseArgs, ...(suite.library ? [suite.target] : []), '--', '--test-threads=1',
  ], file)
  const exactRuns = []
  for (const test of suite.tests) {
    const name = suite.library ? `${suite.target}::tests::${test}` : test
    if (log.split('\n').includes(`test ${name} ... ok`)) continue

    // Panic diagnostics can split libtest's per-test line even on success.
    // Run the exact test alone and require one pass from a successful process.
    const exactLog = `${file}.${test}.exact.log`
    const result = await run([
      ...baseArgs, name, '--', '--exact', '--show-output', '--test-threads=1',
    ], exactLog)
    assertExactResult(result, name, {showOutput: true})
    exactRuns.push({test, log: exactLog, sha256: createHash('sha256').update(result).digest('hex')})
  }
  evidence.push({
    ...suite,
    ...(!suite.isolated && {log: file, sha256: createHash('sha256').update(log).digest('hex')}),
    exactRuns,
  })
  console.log(`PASS ${suite.package}/${suite.target} (${suite.tests.length})`)
}
fs.writeFileSync(`${out}/receipt.json`, JSON.stringify({ticket:107,supervision,evidence,superseded:['policy revocation','budget races','fuel/memory/handle exhaustion'],scope:'guest generations and harness; no runtime-wide shutdown'},null,2)+'\n')
console.log(`CORDIS_FAULT_RECEIPT=${out}/receipt.json`)
