import { fileURLToPath } from 'node:url'
import { execFileSync } from 'node:child_process'
import { copyFile, mkdir, mkdtemp, readFile, realpath, writeFile } from 'node:fs/promises'
import { dirname, basename, resolve, sep } from 'node:path'
import { assertAuditedCases, assertEvidenceTree } from './conformance-authority.mjs'
import { assertNativeLibraries, d13Commands, d13LibraryArtifacts, d13Owner, d13Scope, inspectNativeExecutable, nativePackages } from './native-distribution-evidence.mjs'
import { canonicalCompiler, p4Platform, sha256 } from './interop-conformance-evidence.mjs'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const sourceTree = assertEvidenceTree(root)
const authoritySha256 = await assertAuditedCases(root)
const { env, version } = await canonicalCompiler(root)
const target = resolve(root, 'target/conformance')
await mkdir(target, { recursive: true })
const output = await mkdtemp(resolve(target, 'd13-'))
env.CARGO_TARGET_DIR = resolve(output, 'cargo-target')
env.CARGO_BUILD_BUILD_DIR = resolve(output, 'cargo-build')
const run = ([program, ...args], cwd = root) => execFileSync(program, args, {
  cwd, env, encoding: 'utf8', timeout: 300_000, maxBuffer: 32 * 1024 * 1024,
  stdio: ['ignore', 'pipe', 'inherit'],
})
function artifacts(command) {
  const messages = run(command).trim().split('\n').map(line => JSON.parse(line))
  if (messages.at(-1)?.reason !== 'build-finished' || !messages.at(-1).success) {
    throw new Error('D13 Cargo build completion missing')
  }
  return messages.filter(({ reason }) => reason === 'compiler-artifact')
}
const metadata = JSON.parse(run(['cargo', 'metadata', '--locked', '--no-deps', '--format-version=1']))
const packages = new Map(metadata.packages.filter(({ name }) => nativePackages.includes(name))
  .map(({ id, name }) => [id, name]))
const libraries = artifacts(d13Commands[0])
  .filter(({ package_id }) => packages.has(package_id))
const inventory = libraries.map(({ package_id, target, filenames }) => ({
    package: packages.get(package_id),
    crateTypes: target.crate_types,
    outputs: filenames.map(filename => basename(filename)),
  }))
assertNativeLibraries(inventory)
if (libraries.some(({ fresh }) => fresh !== false)) {
  throw new Error('D13 expected newly compiled library archives')
}
for (const [index, { filenames }] of libraries.entries()) {
  const archive = filenames.find(filename => filename.endsWith('.rlib'))
  const expected = d13LibraryArtifacts(output)[nativePackages.indexOf(inventory[index].package)]
  if (archive !== expected || await realpath(archive) !== expected) {
    throw new Error('D13 library archive is outside the fresh release target')
  }
  const members = run(['ar', 't', archive]).trim().split('\n')
  if (!members.includes('lib.rmeta') || !members.some(member => member.endsWith('.o'))) {
    throw new Error(`D13 Rust object or metadata missing: ${archive}`)
  }
  inventory[index].archiveSha256 = sha256(await readFile(archive))
}
const executables = artifacts(d13Commands[1])
  .filter(({ target, executable }) => executable && target.name === 'facade' && target.kind.includes('test'))
if (executables.length !== 1 || executables[0].fresh !== false) {
  throw new Error('D13 expected one newly compiled facade test executable')
}
const built = executables[0].executable
const releaseDeps = resolve(env.CARGO_TARGET_DIR, 'x86_64-unknown-linux-gnu/release/deps') + sep
if (!built.startsWith(releaseDeps) || await realpath(built) !== built) {
  throw new Error('D13 facade executable is outside the fresh release target')
}
const executable = resolve(output, 'facade')
await copyFile(built, executable)
inspectNativeExecutable(executable)
const result = run(d13Commands[2], output)
const log = `${version}D13_LIBRARIES=${JSON.stringify(inventory)}\n${result.trim()}\nD13_VERIFIER_EXIT=0\n`
assertEvidenceTree(root, sourceTree)
await writeFile(resolve(output, 'd13.log'), log)
const receipt = {
  schemaVersion: 2, ownerId: d13Owner, platformId: p4Platform, scope: d13Scope, commands: d13Commands,
  sourceTree, authoritySha256, logSha256: sha256(log), artifactSha256: sha256(await readFile(executable)),
}
const receiptPath = resolve(output, 'receipt.json')
await writeFile(receiptPath, `${JSON.stringify(receipt, null, 2)}\n`)
console.log(receiptPath)
