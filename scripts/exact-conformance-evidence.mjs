import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { mkdir, mkdtemp, open, readFile } from 'node:fs/promises'
import { join } from 'node:path'
import { installSupervisorSignalHandlers, runSupervised } from './fault-process-supervisor.mjs'

import { assertEvidenceTree, assertAuditedCases } from './conformance-authority.mjs'

const earlyCases = [
  'D00/native', 'D00/js', 'D00/wasm',
  'D01/native', 'D01/js', 'D01/wasm',
  'D02/native', 'D02/js', 'D02/wasm',
  'D03/native', 'D03/js', 'D03/wasm',
  'D04/native', 'D04/js', 'D04/wasm',
  'D05/native', 'D05/js', 'D05/wasm',
  'D06/native', 'D06/js', 'D06/wasm',
]

const laterCases = [
  'D09/js', 'D10/wasm', 'D11/wasm', 'D12/native', 'D12/js', 'D12/wasm',
  'P1/native', 'P2/js', 'P3/wasm',
]
const typedFactory = {
  id: 'D13/native-typed-factory',
  ownerPath: 'crates/cordis/tests/facade.rs',
  testName: 'native_plugin_resolves_through_a_statically_typed_factory',
}

export function assertExactResult(output, testName, { shouldPanic = false, showOutput = false } = {}) {
  const lines = output.split(/\r?\n/)
  const passed = `test ${testName}${shouldPanic ? ' - should panic' : ''} ... ok`
  const progress = `test ${testName} has been running for over 60 seconds`
  const matching = lines.filter(line => line.startsWith('test ')
    && !line.startsWith('test result:') && line !== progress)
  const summaries = lines.filter(line => line.startsWith('test result:'))
  // Captured output reports the successful test name again after any diagnostics.
  const successList = /^successes:\r?\n((?:    [^\r\n]+\r?\n)+)\r?\ntest result:/m.exec(output)
  const capturedPass = showOutput && matching[0]?.startsWith(passed.slice(0, -2))
    && successList?.[1].trim() === testName
  if (lines.filter(line => line === 'running 1 test').length !== 1
      || matching.length !== 1 || (matching[0] !== passed && !capturedPass)
      || summaries.length !== 1
      || !/^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured; \d+ filtered out; finished in \d+(\.\d+)?s$/.test(summaries[0])) {
    throw new Error(`expected exactly one successful execution of ${testName}`)
  }
}

export async function verifyExactCases(root, semantic, suites, record = () => {}) {
  if (new Set(suites).size !== suites.length || suites.some(suite => !['early', 'later'].includes(suite))) {
    throw new Error('Exact conformance suites must be distinct early or later groups')
  }
  const sourceTree = assertEvidenceTree(root)
  const authoritySha256 = await assertAuditedCases(root, semantic)
  const scopes = suites.flatMap(suite => {
    const ids = suite === 'early' ? earlyCases : laterCases
    return ids.map(id => semantic.cases.find(row => row.id === id))
  })
  if (suites.includes('later')) scopes.push(typedFactory)

  if (process.platform !== 'linux' || process.arch !== 'x64') {
    throw new Error('Exact conformance requires canonical Linux x86_64')
  }
  const env = { ...process.env }
  for (const name of Object.keys(env)) {
    if (/^(CARGO_(BUILD_|TARGET_|PROFILE_|ENCODED_RUSTFLAGS)|RUST(C|DOC|FLAGS))/.test(name)) {
      delete env[name]
    }
  }
  Object.assign(env, {
    RUSTUP_TOOLCHAIN: '1.98.1',
    RUSTC: 'rustc',
    RUSTC_WRAPPER: '',
    RUSTC_WORKSPACE_WRAPPER: '',
    CARGO_PROFILE_TEST_DEBUG: '0',
  })
  const compiler = execFileSync('rustc', ['-vV'], { cwd: root, env, encoding: 'utf8' })
  if (!['release: 1.98.1', 'host: x86_64-unknown-linux-gnu',
    'commit-hash: 48a229ceaefd4985c50990b14116b6d856af0985'].every(line => compiler.split('\n').includes(line))) {
    throw new Error('Exact conformance requires canonical rustc 1.98.1')
  }
  const cargo = execFileSync('cargo', ['-vV'], { cwd: root, env, encoding: 'utf8' }).split('\n')
  if (!cargo.includes('release: 1.98.1') || !cargo.includes('host: x86_64-unknown-linux-gnu')) {
    throw new Error('Exact conformance requires canonical Cargo 1.98.1')
  }

  installSupervisorSignalHandlers()
  const outputRoot = join(root, 'target/conformance')
  await mkdir(outputRoot, { recursive: true })
  const directory = await mkdtemp(join(outputRoot, 'exact-'))
  console.log(`Exact owner logs at ${directory}`)
  const verified = new Set()
  for (const row of scopes) {
    const [, crate, , file] = row.ownerPath.split('/')
    const pkg = crate === 'cordis' ? 'cordis-rs' : crate
    const target = file.slice(0, -3)
    const features = {
      'cordis-core': 'internal-api,experimental-foreign',
      'cordis-executor': 'experimental-foreign',
      'cordis-js-exact-prototype': 'test-support',
      'cordis-executor': 'experimental-foreign',
    }[pkg]
    const args = ['test', '--locked', '--color', 'never', '-p', pkg, ...(features ? ['--features', features] : []),
      '--test', target, '--', row.testName, '--exact', '--format', 'pretty']
    const path = join(directory, `${row.id.replace('/', '-')}.log`)
    assertEvidenceTree(root, sourceTree)
    const log = await open(path, 'wx+')
    try {
      const header = JSON.stringify({ sourceTree, authoritySha256, row, command: ['cargo', ...args], compiler })
      await log.writeFile(`${header}\n`)
      await runSupervised('cargo', args, { cwd: root, env, logFd: log.fd, timeoutMs: 900_000, terminationGraceMs: 5_000 })
      const output = await readFile(path, 'utf8')
      assertExactResult(output.slice(header.length + 1), row.testName)
      if (row !== typedFactory) {
        const id = `requirement/${row.id}`
        verified.add(id)
        record([id], [path])
      }
      const sha256 = createHash('sha256').update(output).digest('hex')
      console.log(`${row === typedFactory ? 'Verified partial' : 'Verified'} ${row.id} (${sha256})`)
    } catch (error) {
      console.error(`Open ${row.id} (${path}) ${error.message}`)
    } finally {
      await log.close()
    }
    assertEvidenceTree(root, sourceTree)
  }
  return verified
}
