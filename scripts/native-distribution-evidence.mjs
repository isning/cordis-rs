import { execFileSync } from 'node:child_process'
import { readFile } from 'node:fs/promises'
import { dirname, resolve } from 'node:path'
import { isDeepStrictEqual } from 'node:util'
import { assertAuditedCases, assertEvidenceTree } from './conformance-authority.mjs'
import { p4Platform, sha256 } from './interop-conformance-evidence.mjs'

export const d13Scope = {
  caseId: 'requirement/D13/native',
  profileId: 'native-rust',
  testId: 'native_plugin_factory_and_wire_transcoder_operate_through_facade_imports',
}
export const d13Owner = 'native-distribution'
export const nativePackages = ['cordis-core', 'cordis-loader', 'cordis-rs', 'cordis-timer']
export const d13Commands = [
  ['cargo', 'build', '--locked', '--release', '--lib', '--message-format=json',
    ...nativePackages.flatMap(name => ['-p', name])],
  ['cargo', 'test', '--locked', '--release', '-p', 'cordis-rs', '--test', 'facade',
    '--no-run', '--message-format=json'],
  ['./facade', d13Scope.testId, '--exact'],
]

const nativeArchiveNames = new Map([
  ['cordis-core', 'libcordis_core.rlib'],
  ['cordis-loader', 'libcordis_loader.rlib'],
  ['cordis-rs', 'libcordis.rlib'],
  ['cordis-timer', 'libcordis_timer.rlib'],
])

export function d13LibraryArtifacts(output) {
  return nativePackages.map(name =>
    resolve(output, 'cargo-target', 'x86_64-unknown-linux-gnu', 'release', nativeArchiveNames.get(name)))
}

export function assertNativeLibraries(inventory) {
  if (!Array.isArray(inventory) || !isDeepStrictEqual(inventory.map(item => item.package).sort(), nativePackages)
      || inventory.some(item => !isDeepStrictEqual(item.crateTypes, ['lib'])
        || !Array.isArray(item.outputs) || item.outputs.filter(name => name.endsWith('.rlib')).length !== 1
        || !item.outputs.includes(nativeArchiveNames.get(item.package))
        || item.outputs.some(name => !/^lib[\w-]+\.(rlib|rmeta)$/.test(name)))) {
    throw new Error('D13 native release artifact inventory differs from the four Rust libraries')
  }
}

export function inspectNativeExecutable(path) {
  const elf = execFileSync('readelf', ['-W', '-h', '-d', '--dyn-syms', path], {
    encoding: 'utf8', env: { ...process.env, LC_ALL: 'C' }, timeout: 30_000,
  })
  const disassembly = execFileSync('objdump', ['-dC', path], {
    encoding: 'utf8', env: { ...process.env, LC_ALL: 'C' }, timeout: 30_000,
    maxBuffer: 64 * 1024 * 1024,
  })
  const dlsymCallers = []
  let symbol
  for (const line of disassembly.split('\n')) {
    const label = line.match(/^[\da-f]+ <(.+)>:$/)
    if (label) symbol = label[1]
    if (/<dlsym@[^>]+>/.test(line) && !label) dlsymCallers.push(symbol)
  }
  assertNativeElf(elf, dlsymCallers)
}

export function assertNativeElf(elf, dlsymCallers = []) {
  if (!/^\s*Machine:\s+Advanced Micro Devices X86-64\s*$/m.test(elf)
      || !/^\s*Type:\s+(?:DYN.*Position-Independent Executable.*|EXEC\b.*)$/m.test(elf)
      || !/^Symbol table '\.dynsym'/m.test(elf)) {
    throw new Error('D13 expected a Linux x86-64 ELF executable with dynamic symbol evidence')
  }
  const platformLibraries = new Set(['libc.so.6', 'libgcc_s.so.1', 'libm.so.6', 'libpthread.so.0',
    'libdl.so.2', 'librt.so.1', 'ld-linux-x86-64.so.2'])
  const needed = [...elf.matchAll(/\(NEEDED\).*\[(.+?)\]/g)].map(match => match[1])
  if (/\((?:AUDIT|DEPAUDIT|FILTER|AUXILIARY)\)/.test(elf)
      || !needed.includes('libc.so.6') || needed.some(name => !platformLibraries.has(name))) {
    throw new Error('D13 unexpected ELF shared-library dependency')
  }
  for (const [, binding, index, name] of elf.matchAll(/^\s*\d+:\s+\S+\s+\d+\s+\S+\s+(\S+)\s+\S+\s+(\S+)\s+(\S+)/gm)) {
    // Rust std resolves a pthread helper through dlsym on the canonical host.
    if (/^dlsym(?:@|$)/.test(name) && index === 'UND' && dlsymCallers.length === 1
        && dlsymCallers[0] === '<std::sys::thread::unix::Thread>::new') continue
    if (/^(?:dlopen|dlmopen|dlsym|dlvsym|__libc_dlopen_mode|__libc_dlsym)(?:@|$)/.test(name)
        || (index !== 'UND' && ['GLOBAL', 'WEAK', 'UNIQUE'].includes(binding))) {
      throw new Error(`D13 unexpected ELF dynamic symbol: ${name}`)
    }
  }
}

export async function validateD13Receipt(root, path) {
  const receipt = JSON.parse(await readFile(path, 'utf8'))
  if (receipt.schemaVersion !== 2 || receipt.ownerId !== d13Owner || receipt.platformId !== p4Platform
      || !isDeepStrictEqual(receipt.scope, d13Scope) || !isDeepStrictEqual(receipt.commands, d13Commands)) {
    throw new Error('invalid D13 owner receipt scope')
  }
  const tree = assertEvidenceTree(root)
  if (receipt.sourceTree !== tree || receipt.authoritySha256 !== await assertAuditedCases(root)) {
    throw new Error('stale D13 evidence tree or authority')
  }
  const executable = resolve(dirname(path), 'facade')
  const [artifact, log] = await Promise.all([
    readFile(executable), readFile(resolve(dirname(path), 'd13.log'), 'utf8'),
  ])
  if (sha256(artifact) !== receipt.artifactSha256 || sha256(log) !== receipt.logSha256) {
    throw new Error('D13 evidence digest drift')
  }
  const lines = log.split(/\r?\n/)
  if (!['release: 1.98.1', 'host: x86_64-unknown-linux-gnu',
    'commit-hash: 48a229ceaefd4985c50990b14116b6d856af0985',
    `test ${d13Scope.testId} ... ok`].every(line => lines.filter(entry => entry === line).length === 1)
      || !lines.some(line => /^test result: ok\. 1 passed; 0 failed; 0 ignored; 0 measured;/.test(line))
      || lines.some(line => /^test result: FAILED|^error:/.test(line))
      || log.trimEnd().split('\n').at(-1) !== 'D13_VERIFIER_EXIT=0') {
    throw new Error('D13 log lacks canonical typed factory success and completion')
  }
  const records = lines.filter(line => line.startsWith('D13_LIBRARIES='))
  if (records.length !== 1) throw new Error('D13 log lacks unique artifact inventory')
  const libraries = JSON.parse(records[0].slice('D13_LIBRARIES='.length))
  assertNativeLibraries(libraries)
  const hashes = new Map(libraries.map(item => [item.package, item.archiveSha256]))
  for (const [index, archive] of d13LibraryArtifacts(dirname(path)).entries()) {
    if (sha256(await readFile(archive)) !== hashes.get(nativePackages[index])) {
      throw new Error(`D13 native archive digest drift: ${nativePackages[index]}`)
    }
  }
  inspectNativeExecutable(executable)
  assertEvidenceTree(root, tree)
  return d13Scope.caseId
}
