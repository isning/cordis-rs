import { fileURLToPath } from 'node:url'
import { execFileSync, spawnSync } from 'node:child_process'
import { mkdir, mkdtemp, readFile, readdir, realpath, rename, stat, writeFile } from 'node:fs/promises'
import { dirname, join, resolve, sep } from 'node:path'
import { isDeepStrictEqual } from 'node:util'
import { assertAuditedCases, assertEvidenceTree } from './conformance-authority.mjs'
import { verifyVersionCoordinates } from './build-conformance-evidence.mjs'
import { canonicalCompiler, sha256 } from './interop-conformance-evidence.mjs'

const root = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const phases = ['coordinates', 'native-msrv', 'prototype-msrv', 'build-cache', 'crate-package']
const releaseCrates = [
  'cordis-core',
  'cordis-timer',
  'cordis-permissions-contract',
  'cordis-permissions',
  'cordis-bundle',
  'cordis-package',
  'cordis-plugin-abi',
  'cordis-plugin-macros',
  'cordis-plugin-sdk',
  'cordis-foreign',
  'cordis-loader',
  'cordis-rs',
]
const compilerCommits = {
  '1.97.0': '2d8144b78',
}

export async function verifyD14(selected = phases, record = () => {}) {
  if (new Set(selected).size !== selected.length || selected.some(phase => !phases.includes(phase))) {
    throw new Error(`D14 phases must be unique members of: ${phases.join(', ')}`)
  }
  const tree = assertEvidenceTree(root)
  await assertAuditedCases(root)
  const output = join(root, 'target/conformance')
  await mkdir(output, { recursive: true })
  const dir = await mkdtemp(join(output, 'd14-'))
  console.log(`D14_EVIDENCE_DIR=${dir}`)
  let phase = 'canonical-toolchain'
  try {
    const { env, version } = await canonicalCompiler(root)
    await writeFile(join(dir, 'canonical-rustc.log'), version)
    const target = join(dir, 'cargo-target')
    const build = join(dir, 'cargo-build')
    Object.assign(env, {
      CARGO_TARGET_DIR: target, CARGO_BUILD_BUILD_DIR: build, CARGO_INCREMENTAL: '0',
      RUSTC_WRAPPER: '', RUSTC_WORKSPACE_WRAPPER: '',
    })
    const run = async (name, command, args, environment = env, cwd = root) => {
      const result = spawnSync(command, args, { cwd, env: environment, encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 })
      await writeFile(join(dir, `${name}.log`), JSON.stringify([command, ...args]) + '\n' + (result.stdout ?? '') + (result.stderr ?? ''))
      if (result.status !== 0) throw new Error(`${name}: ${result.error?.message ?? `exit ${result.status ?? result.signal}`}`)
      return result.stdout
    }
    const compiler = async (version) => {
      const prefix = process.env[`CORDIS_D14_RUST_${version.replaceAll('.', '_')}_BIN`]
      const path = prefix ? `${prefix}:${env.PATH}` : env.PATH
      const toolEnv = { ...env, PATH: path, RUSTUP_TOOLCHAIN: version,
        CARGO_TARGET_DIR: join(dir, `target-${version}`), CARGO_BUILD_BUILD_DIR: join(dir, `build-${version}`) }
      const rust = await run(`rustc-${version}`, 'rustc', ['-vV'], toolEnv)
      const cargo = await run(`cargo-${version}`, 'cargo', ['-vV'], toolEnv)
      if (![rust, cargo].every(text => text.split('\n').includes(`release: ${version}`)
          && text.split('\n').includes('host: x86_64-unknown-linux-gnu'))
          || !rust.includes(`commit-hash: ${compilerCommits[version]}`)) throw new Error(`expected Rust and Cargo ${version} on x86_64-unknown-linux-gnu`)
      return toolEnv
    }
    const workspace = ['check', '--locked', '--workspace', '--all-targets',
      '--features', 'cordis-permissions-contract/fs,cordis-bundle/http-fetch,cordis-cli/http-fetch,cordis-plugin-sdk/host-static,cordis-plugin-sdk/shared-runtime,cordis-plugin-sdk/wasm-guest-sim,cordis-loader/polyglot-routing,cordis-backend-v8/node-compat,cordis-backend-v8/test-support,cordis-dsh-host/v8,cordis-dsh-host/bun-catalog']
    const workspaceMetadata = async () =>
      JSON.parse(await run('metadata', 'cargo', ['metadata', '--locked', '--no-deps', '--format-version=1']))
    for (phase of selected) {
      switch (phase) {
        case 'coordinates': {
          const read = async path => JSON.parse(await readFile(join(root, path), 'utf8'))
          await verifyVersionCoordinates(root, await read('conformance/profiles.json'),
            await read('crates/cordis-backend-v8/artifacts/exact-conformance-matrix.json'))
          break
        }
        case 'native-msrv':
          await run(phase, 'cargo', ['check', '--locked', '--all-targets',
            ...releaseCrates.flatMap(name => ['-p', name]),
            '-p', 'cordis-backend-native', '-p', 'cordis-backend-wasm',
            '--features', 'cordis-permissions-contract/fs,cordis-plugin-sdk/host-static,cordis-loader/polyglot-routing'],
          await compiler('1.97.0'))
          break
        case 'prototype-msrv':
          await run(phase, 'cargo', workspace, await compiler('1.97.0'))
          break
        case 'build-cache': {
          const metadata = await workspaceMetadata()
          const ids = new Set(metadata.workspace_members)
          const inventory = async (name, warm) => {
            const args = [...workspace, '--message-format=json-render-diagnostics']
            const raw = await run(name, 'cargo', args)
            const records = raw.trim().split('\n').map(line => JSON.parse(line))
            if (records.at(-1)?.reason !== 'build-finished' || records.at(-1)?.success !== true) {
              throw new Error(`${name}: missing successful Cargo completion`)
            }
            const artifacts = records.filter(record => record.reason === 'compiler-artifact' && ids.has(record.package_id))
            if (!artifacts.length || artifacts.some(record => record.fresh !== warm)) {
              throw new Error(`${name}: unexpected workspace artifact freshness`)
            }
            const files = [...new Set(artifacts.flatMap(record => record.filenames))].sort()
            if (!files.some(file => file.endsWith('.rmeta'))) throw new Error(`${name}: missing workspace metadata artifacts`)
            return Object.fromEntries(await Promise.all(files.map(async file => {
              const resolved = await realpath(file)
              if (resolved !== file || ![target, build].some(path => resolved.startsWith(path + sep))
                  || !(await stat(resolved)).isFile()) {
                throw new Error(`${name}: artifact outside isolated output directories`)
              }
              return [file, sha256(await readFile(resolved))]
            })))
          }
          const first = await inventory('cold-1', false)
          await rename(target, join(dir, 'cold-1-target'))
          await rename(build, join(dir, 'cold-1-build'))
          const second = await inventory('cold-2', false)
          const warm = await inventory('warm', true)
          await writeFile(join(dir, 'artifact-sha256.json'), JSON.stringify({ first, second, warm }, null, 2) + '\n')
          if (!isDeepStrictEqual(second, warm)) throw new Error('workspace Cargo artifacts differ after warm check')
          console.log(`D14_COLD_OUTPUTS_EQUAL=${isDeepStrictEqual(first, second)}`)
          break
        }
        case 'crate-package': {
          const source = join(dir, 'package-source')
          await mkdir(source)
          const archive = join(dir, 'package-source.tar')
          execFileSync('git', ['archive', '--output', archive, tree], { cwd: root })
          execFileSync('tar', ['-xf', archive, '-C', source])
          const packageEnv = { ...env, CARGO_TARGET_DIR: join(dir, 'package-target'),
            CARGO_BUILD_BUILD_DIR: join(dir, 'package-build') }
          await run(phase, 'bash', ['ci/package-release-crates.sh'], packageEnv, source)
          const { packages } = await workspaceMetadata()
          const hashes = Object.fromEntries(await Promise.all(releaseCrates.map(async name => {
            const { version } = packages.find(pkg => pkg.name === name)
            const file = `${name}-${version}.crate`
            return [file, sha256(await readFile(join(packageEnv.CARGO_TARGET_DIR, 'package', file)))]
          })))
          await writeFile(join(dir, 'package-sha256.json'), JSON.stringify(hashes, null, 2) + '\n')
          break
        }
        default:
          throw new Error('unknown D14 phase')
      }
      assertEvidenceTree(root, tree)
      console.log(`D14_PHASE=${phase} PASS`)
    }
    await writeFile(join(dir, 'result.json'), JSON.stringify({ tree, phases: selected, status: 'pass' }) + '\n')
  } catch (error) {
    await writeFile(join(dir, 'result.json'), JSON.stringify({ tree, phase, status: 'fail', diagnostic: error.message }) + '\n')
    throw new Error(`D14_PHASE=${phase} FAIL: ${error.message}`, { cause: error })
  }
  const cases = selected === phases
    ? ['native', 'js', 'wasm', 'native-msrv', 'prototype-msrv', 'build-cache', 'crate-package'].map(id => `requirement/D14/${id}`)
    : []
  if (cases.length) {
    const files = (await readdir(dir)).filter(name => /\.(?:log|json)$/.test(name)).sort()
    record(cases, files.map(name => join(dir, name)))
  }
  return cases
}

if (process.argv[1] === resolve(root, 'scripts/verify-build-conformance.mjs')) {
  await verifyD14(process.argv.length > 2 ? process.argv.slice(2) : undefined)
}
