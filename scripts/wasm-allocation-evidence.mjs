import { execFileSync } from 'node:child_process'
import { createHash } from 'node:crypto'
import { createReadStream, openSync, closeSync } from 'node:fs'
import { copyFile, mkdir, mkdtemp, readFile, writeFile } from 'node:fs/promises'
import { basename, relative, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import { assertEvidenceTree } from './conformance-authority.mjs'
import { canonicalCompiler, sha256 } from './interop-conformance-evidence.mjs'

const testId = 'os_mapping_failure_reclaims_the_uninstantiated_store'
const platform = 'x86_64-unknown-linux-gnu'
const addressSpaceBytes = 1073741824
const diagnosticPrefix = 'P5 allocation failure phase=instantiate diagnostic='

async function digest(path) {
  const hash = createHash('sha256')
  for await (const chunk of createReadStream(path)) hash.update(chunk)
  return hash.digest('hex')
}

export function assertAllocationLog(log, constrained) {
  const lines = log.split(/\r?\n/)
  const diagnostic = lines.filter(line => line.startsWith(diagnosticPrefix))
  const tests = lines.filter(line => /^test \S+ \.\.\./.test(line))
  // With --nocapture libtest can print the diagnostic on the test's progress line.
  const result = tests[0]?.slice(`test ${testId} ... `.length)
  const embedded = result?.startsWith(diagnosticPrefix)
  if (embedded) diagnostic.push(result)
  if (lines.filter(line => /^running \d+ tests?$/.test(line)).join() !== 'running 1 test'
      || lines.filter(line => line.startsWith('test result:')).length !== 1
      || !lines.some(line => /^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured;/.test(line))
      || tests.length !== 1 || !tests[0].startsWith(`test ${testId} ... `)
      || (embedded ? !lines.includes('ok') : result !== 'ok')
      || diagnostic.length !== Number(constrained)
      || (constrained && !/^P5 allocation failure phase=instantiate diagnostic=foreign instance allocation failed:.*mmap failed to reserve.*\(os error 12\)$/.test(diagnostic[0]))) {
    throw new Error(`P5 Wasm ${constrained ? 'constrained' : 'control'} log lacks the exact allocation result`)
  }
}

export async function replayWasmAllocation(root, outputRoot, sourceTree) {
  sourceTree = assertEvidenceTree(root, sourceTree)
  const { env, version } = await canonicalCompiler(root)
  env.RUSTC_WRAPPER = ''
  env.RUSTC_WORKSPACE_WRAPPER = ''
  delete env.CORDIS_P5_EXPECT_ENOMEM
  env.LC_ALL = 'C'
  await mkdir(outputRoot, { recursive: true })
  const directory = await mkdtemp(resolve(outputRoot, 'wasm-allocation-'))
  const run = (command, args, log, stderr = log, runEnv = env, timeout = 60_000) => {
    const stdout = openSync(resolve(directory, log), 'wx')
    let errors = stdout
    try {
      if (stderr !== log) errors = openSync(resolve(directory, stderr), 'wx')
      execFileSync(command, args, { cwd: root, env: runEnv, timeout, stdio: ['ignore', stdout, errors] })
    } finally {
      if (errors !== stdout) closeSync(errors)
      closeSync(stdout)
    }
  }
  await writeFile(resolve(directory, 'rustc.log'), version, { flag: 'wx' })
  run('cargo', ['test', '--offline', '--locked', '--target', platform, '-p', 'cordis-executor',
    '--test', 'shared_engine_store', '--no-run', '--message-format=json'],
  'build.jsonl', 'build.log', env, 900_000)
  const build = await readFile(resolve(directory, 'build.jsonl'))
  const records = build.toString('utf8').trimEnd().split('\n').map(line => JSON.parse(line))
  const completion = records.at(-1)
  if (completion?.reason !== 'build-finished' || completion.success !== true) {
    throw new Error('P5 Wasm build lacks successful Cargo completion')
  }
  const artifacts = records.filter(item =>
    item.reason === 'compiler-artifact' && item.executable && item.target.name === 'shared_engine_store')
  if (artifacts.length !== 1 || artifacts[0].target.kind.join() !== 'test'
      || artifacts[0].target.src_path !== resolve(root, 'crates/cordis-backend-wasm/tests/wasm_runtime_suite/wasm_hibernation_and_rehydrate_invariants.rs')
      || !artifacts[0].profile.test || basename(artifacts[0].executable).match(/^shared_engine_store-[\da-f]+$/) === null) {
    throw new Error('P5 Wasm build lacks the unique shared_engine_store test executable')
  }
  const builtExecutable = artifacts[0].executable
  const executable = resolve(directory, basename(builtExecutable))
  const executableSha256 = await digest(builtExecutable)
  await copyFile(builtExecutable, executable)
  if (await digest(executable) !== executableSha256) {
    throw new Error('P5 Wasm test executable changed while staging')
  }
  const files = {
    'rustc.log': sha256(version),
    'build.jsonl': sha256(build),
    'build.log': await digest(resolve(directory, 'build.log')),
  }
  const args = [testId, '--exact', '--nocapture']
  for (const [log, constrained] of [['constrained.log', true], ['unconstrained.log', false]]) {
    if (constrained) {
      run('prlimit', [`--as=${addressSpaceBytes}:${addressSpaceBytes}`, '--', executable, ...args],
        log, log, { ...env, CORDIS_P5_EXPECT_ENOMEM: '1' })
    } else {
      run('prlimit', ['--as=unlimited:unlimited', '--', executable, ...args], log)
    }
    if (await digest(executable) !== executableSha256) {
      throw new Error('P5 Wasm test executable changed during replay')
    }
    const bytes = await readFile(resolve(directory, log))
    assertAllocationLog(bytes.toString('utf8'), constrained)
    files[log] = sha256(bytes)
  }
  for (const [name, expected] of Object.entries(files)) {
    if (await digest(resolve(directory, name)) !== expected) {
      throw new Error(`P5 Wasm evidence changed during replay: ${name}`)
    }
  }
  assertEvidenceTree(root, sourceTree)
  return {
    sourceTree, caseId: 'requirement/P5/wasm', platform, testId, addressSpaceBytes,
    directory: relative(root, directory),
    executable: relative(root, executable), executableSha256, files,
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(process.argv[1]).href) {
  const [root, outputRoot] = process.argv.slice(2)
  if (!root || !outputRoot) throw new Error('usage: replay-wasm-allocation.sh WORKSPACE OUTPUT_DIRECTORY')
  const evidence = await replayWasmAllocation(resolve(root), resolve(outputRoot))
  await writeFile(resolve(root, evidence.directory, 'receipt.json'),
    JSON.stringify(evidence, null, 2) + '\n', { flag: 'wx' })
  console.log(`PASS Linux x86-64 mmap ENOMEM and same-binary control at ${evidence.directory}`)
}
