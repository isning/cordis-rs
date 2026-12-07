import assert from 'node:assert/strict'
import { execFileSync } from 'node:child_process'
import { mkdir, mkdtemp, writeFile } from 'node:fs/promises'
import { join, resolve } from 'node:path'
import { verifyHostCommand, verifyPackageLog, verifySource } from './verify-t115.mjs'

const root = resolve(import.meta.dirname, '..')
const target = join(root, 'target')
await mkdir(target, { recursive: true })
const run = await mkdtemp(join(target, 't115-control-'))
const source = join(run, 'source')
await mkdir(source)
// Use an existing Git tree to exercise the complete archive verifier.
const tree = execFileSync('git', ['rev-parse', 'HEAD^{tree}'], { cwd: root, encoding: 'utf8' }).trim()
execFileSync('tar', ['-x', '-C', source], { input: execFileSync('git', ['archive', tree], {
  cwd: root, maxBuffer: 64 * 1024 * 1024,
}) })
await verifySource(source, tree)
await writeFile(join(source, 'Cargo.toml'), 'modified')
await assert.rejects(verifySource(source, tree), /source bytes differ: Cargo.toml/)
await writeFile(join(source, '000-extra'), '')
await assert.rejects(verifySource(source, tree), /unexpected source entry: 000-extra/)
assert.throws(() => execFileSync(process.execPath, ['scripts/verify-t115.mjs', 'candidate', '0'.repeat(40)], {
  cwd: root, stdio: 'pipe',
}), /exact checked-out candidate commit/)

const crateNames = ['cordis-core', 'cordis-timer', 'cordis-loader', 'cordis-rs']
const versions = Object.fromEntries(crateNames.map(crate => [crate, '1.0.0']))
const log = crateNames.map((crate, index) => [
  `+ cargo package --locked -p ${crate}` + (index
    ? ` --config 'patch.crates-io.cordis-core.path="crates/cordis-core"'` : ''),
  `   Verifying ${crate} v1.0.0 (workspace)`,
  '    Finished `dev` profile [unoptimized] target(s)',
].join('\n')).join('\n')
verifyPackageLog(log, versions)
for (const crate of crateNames) {
  assert.throws(() => verifyPackageLog(log.replace(`Verifying ${crate}`, `Packaging ${crate}`), versions),
    new RegExp(`missing package verification completion: ${crate}`))
}
assert.throws(() => verifyPackageLog(log.replace('--locked', '--no-verify'), versions), /package command differs/)

const identity = { buildTree: tree }
const paths = ['deno_core-0.413.0', 'deno_runtime-0.268.0'].map(crate => join(run, 'deno-sources', crate))
const command = ['cargo', '--config', `paths=${JSON.stringify(paths)}`, 'build', '--locked', '--offline',
  '--release', '--target-dir', join(run, 'build-slot'), '--target', 'x86_64-unknown-linux-gnu',
  '-j', '8', '-p', 'cordis-js-exact-prototype', '--features', 'dsh-host', '--bin', 'cordis-rs-dsh-host']
const build = { source: identity, command, sourceDirectory: source, intermediateDirectory: join(run, 'intermediate-slot') }
verifyHostCommand(build, identity, run)
assert.throws(() => verifyHostCommand(build, { buildTree: 'stale' }, run), /Host command or source differs/)
assert.throws(() => verifyHostCommand({ ...build, command: command.filter(arg => arg !== '--release') }, identity, run),
  /Host command or source differs/)
console.log('T115 candidate rejection controls passed')
