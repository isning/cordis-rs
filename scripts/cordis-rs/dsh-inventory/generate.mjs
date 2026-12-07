import { createHash } from 'node:crypto'
import { execFileSync } from 'node:child_process'
import {
  existsSync,
  mkdirSync,
  readFileSync,
  realpathSync,
  writeFileSync,
} from 'node:fs'
import { dirname, join, relative, resolve, sep } from 'node:path'
import { pathToFileURL } from 'node:url'

const PIN = 'fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159'
const PROFILE = 'web'

function option(name) {
  const index = process.argv.indexOf(name)
  if (index < 0 || index + 1 >= process.argv.length) throw new Error(`missing ${name}`)
  return process.argv[index + 1]
}

const upstream = realpathSync(resolve(option('--upstream')))
const output = resolve(option('--output'))
const revision = git(['rev-parse', 'HEAD']).trim()
if (revision !== PIN) throw new Error(`expected ${PIN}, found ${revision}`)

mkdirSync(output, { recursive: true })
const profileDir = join(output, '.profile-input')
mkdirSync(profileDir, { recursive: true })

const appBoot = await import(pathToFileURL(join(upstream, 'packages/boot/app-boot/lib/index.js')))
const official = await import(pathToFileURL(join(upstream, 'packages/util/official-bundles/lib/index.js')))
const bundles = [...official.PROFILE_TEMPLATES[PROFILE].bundles]
writeFileSync(join(profileDir, 'package.json'), canonicalText({
  name: 'cordis-rs-t001-web-profile',
  private: true,
  dependencies: {},
  dsh: { profile: { bundles } },
}))

const installAnchor = join(upstream, 'apps/cli/package.json')
const profile = appBoot.loadProfileDirectory('t001', profileDir, installAnchor, { userLayer: false })
if (profile.skippedBundles.length) throw new Error(`skipped bundles: ${JSON.stringify(profile.skippedBundles)}`)
if (JSON.stringify(profile.layers.map(layer => layer.packageName)) !== JSON.stringify(bundles)) {
  throw new Error('loaded bundle order differs from PROFILE_TEMPLATES.web')
}

const manifests = workspaceManifests()
const patchFiles = profile.layers.flatMap(layer => layer.patchPaths.map((path) => ({
  bundle: layer.packageName,
  path: normalizePath(path),
  absolute: realpathSync(path),
})))
const provenance = new Map()
const removed = []
let patches = []
let previous = new Map()
for (const file of patchFiles) {
  const nextPatches = appBoot.loadOverlayPatches('t001', file.absolute)
  patches = [...patches, ...nextPatches]
  const entries = appBoot.composeEntries([patches], (message) => {
    throw new Error(`patch warning in ${file.path}: ${message}`)
  })
  const current = new Map(entries.map(entry => [entry.id, canonicalize(entry)]))
  for (const [id, entry] of current) {
    const before = previous.get(id)
    if (before === undefined) provenance.set(id, { introducedBy: file.path, lastModifiedBy: file.path })
    else if (canonicalJson(before) !== canonicalJson(entry)) provenance.get(id).lastModifiedBy = file.path
  }
  for (const id of previous.keys()) {
    if (!current.has(id)) removed.push({ id, removedBy: file.path })
  }
  previous = current
}

const entries = appBoot.composeEntries([patches], (message) => {
  throw new Error(`composition warning: ${message}`)
})
const runtimeCache = new Map()
const packageCache = new Map()
const inventoryEntries = []
for (let order = 0; order < entries.length; order++) {
  const entry = entries[order]
  if (typeof entry.id !== 'string' || typeof entry.name !== 'string') {
    throw new Error(`entry ${order} lacks id or name`)
  }
  const packageName = packageNameOf(entry.name)
  const record = manifests.get(packageName)
  if (record === undefined) throw new Error(`cannot resolve workspace package ${packageName} for ${entry.id}`)
  const packageInfo = packageCache.get(packageName) ?? packageRecord(record)
  packageCache.set(packageName, packageInfo)
  const runtimeKey = entry.name
  const runtime = runtimeCache.get(runtimeKey) ?? await runtimeMetadata(record, entry.name)
  runtimeCache.set(runtimeKey, runtime)
  const disabled = canonicalize(entry.disabled)
  const config = canonicalize(entry.config)
  inventoryEntries.push({
    order,
    id: entry.id,
    module: entry.name,
    package: packageName,
    packageVersion: record.manifest.version ?? null,
    packagePath: record.path,
    source: provenance.get(entry.id) ?? null,
    enablement: enablementOf(disabled),
    disabled: disabled ?? null,
    rowInject: canonicalize(entry.inject) ?? null,
    ...(config === undefined ? {} : {
      config,
      configSha256: sha256(canonicalJson(config)),
    }),
    hostExport: exportRecord(record.manifest.exports, subpathOf(entry.name, packageName)),
    runtime,
    client: packageInfo.client,
    packageDependencies: packageInfo.dependencies,
    entrySha256: sha256(canonicalJson(canonicalize(entry))),
    packageContentSha256: packageInfo.trackedContentSha256,
  })
}

const packages = [...packageCache.values()].sort((a, b) => a.name.localeCompare(b.name))
const optionalBundles = bundleCatalog('optional', official.OPTIONAL_BUNDLES, manifests)
const onDemandBundles = bundleCatalog('on-demand', official.ON_DEMAND_BUNDLES, manifests)
const retiredBundles = bundleCatalog('retired', [...official.RETIRED_BUNDLES], manifests, true)
const counts = {
  entries: inventoryEntries.length,
  uniqueModules: new Set(inventoryEntries.map(entry => entry.module)).size,
  uniquePackages: packages.length,
  enabled: inventoryEntries.filter(entry => entry.enablement === 'enabled').length,
  disabled: inventoryEntries.filter(entry => entry.enablement === 'disabled').length,
  conditional: inventoryEntries.filter(entry => entry.enablement === 'conditional').length,
  clientPackages: packages.filter(pkg => pkg.client !== null).length,
  entriesWithClientHalf: inventoryEntries.filter(entry => entry.client !== null).length,
  runtimeMetadataFailures: inventoryEntries.filter(entry => entry.runtime.importError !== null).length,
  optionalBundles: optionalBundles.length,
  onDemandBundles: onDemandBundles.length,
  retiredBundles: retiredBundles.length,
}

const officialBundlesSource = 'packages/util/official-bundles/src/bundles.ts'
const buildEnvironmentPath = '.dsh-build/client-build-environment.json'
const inventory = {
  schemaVersion: 1,
  generatedFrom: {
    repository: 'deepseek-ai/deepseek-harness',
    revision,
    version: JSON.parse(readFileSync(join(upstream, 'package.json'), 'utf8')).version ?? null,
    profile: PROFILE,
    profileTemplateSource: officialBundlesSource,
    profileTemplateSourceSha256: fileSha256(join(upstream, officialBundlesSource)),
    clientBuildEnvironment: existsSync(join(upstream, buildEnvironmentPath)) ? {
      path: buildEnvironmentPath,
      sha256: fileSha256(join(upstream, buildEnvironmentPath)),
      value: canonicalize(JSON.parse(readFileSync(join(upstream, buildEnvironmentPath), 'utf8'))),
    } : null,
    bundleOrder: bundles,
    boundary: {
      included: 'PROFILE_TEMPLATES.web bundle patches over an empty Loader root',
      excluded: [
        'profile cordis.patch.yml',
        'home cordis.patch.yml',
        'command-line overlays',
        'OPTIONAL_BUNDLES',
        'ON_DEMAND_BUNDLES',
        'runtime-created child Fibers',
      ],
      note: 'Entry order is composition order; Cordis service availability determines activation.',
    },
  },
  patchFiles: patchFiles.map(file => ({
    bundle: file.bundle,
    path: file.path,
    sha256: fileSha256(file.absolute),
  })),
  counts,
  entries: inventoryEntries,
  packages,
  bundleCatalog: {
    optional: optionalBundles,
    onDemand: onDemandBundles,
    retired: retiredBundles,
  },
  removedRowsDuringComposition: removed,
}
inventory.inventorySha256 = sha256(canonicalJson(inventory))

writeFileSync(join(output, 'inventory.json'), canonicalText(inventory))
writeFileSync(join(output, 'report.md'), report(inventory))
console.log(JSON.stringify({ output, counts, inventorySha256: inventory.inventorySha256 }, null, 2))

function git(args) {
  return execFileSync('git', ['-C', upstream, ...args], { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 })
}

function workspaceManifests() {
  const map = new Map()
  const files = git(['ls-files', '-z']).split('\0')
    .filter(file => file === 'package.json' || (file.endsWith('/package.json') && !file.includes('/node_modules/')))
    .sort()
  for (const file of files) {
    const manifest = JSON.parse(readFileSync(join(upstream, file), 'utf8'))
    if (typeof manifest.name !== 'string') continue
    if (map.has(manifest.name)) throw new Error(`duplicate package name ${manifest.name}`)
    map.set(manifest.name, { name: manifest.name, manifest, path: dirname(file), manifestPath: file })
  }
  return map
}

function packageRecord(record) {
  const files = git(['ls-files', '-z', '--', record.path]).split('\0').filter(Boolean).sort()
  const hash = createHash('sha256')
  for (const file of files) {
    hash.update(file)
    hash.update('\0')
    hash.update(readFileSync(join(upstream, file)))
    hash.update('\0')
  }
  return {
    name: record.name,
    version: record.manifest.version ?? null,
    path: record.path,
    manifestPath: record.manifestPath,
    manifestSha256: fileSha256(join(upstream, record.manifestPath)),
    gitTree: git(['rev-parse', `HEAD:${record.path}`]).trim(),
    trackedFileCount: files.length,
    trackedContentSha256: hash.digest('hex'),
    exports: canonicalize(record.manifest.exports) ?? null,
    dependencies: sortedObject(record.manifest.dependencies ?? {}),
    peerDependencies: sortedObject(record.manifest.peerDependencies ?? {}),
    dsh: canonicalize(record.manifest.dsh) ?? null,
    client: clientRecord(record),
  }
}

function clientRecord(record) {
  const declaration = record.manifest.dsh?.client
  if (declaration === undefined) return null
  const target = exportRecord(record.manifest.exports, './client')
  const built = target.defaultPath === null ? null : join(record.path, target.defaultPath)
  return {
    declaration: canonicalize(declaration),
    export: target,
    builtArtifact: built === null || !existsSync(join(upstream, built)) ? null : {
      path: built,
      sha256: fileSha256(join(upstream, built)),
    },
  }
}

async function runtimeMetadata(record, moduleName) {
  const subpath = subpathOf(moduleName, record.name)
  const target = exportRecord(record.manifest.exports, subpath)
  if (target.defaultPath === null) return {
    modulePath: null,
    exports: [],
    pluginName: null,
    inject: null,
    hasConfig: false,
    importError: `no default/import export for ${subpath}`,
  }
  const modulePath = join(record.path, target.defaultPath)
  if (!existsSync(join(upstream, modulePath))) return {
    modulePath,
    exports: [],
    pluginName: null,
    inject: null,
    hasConfig: false,
    importError: 'built module is absent',
  }
  try {
    const namespace = await import(pathToFileURL(join(upstream, modulePath)))
    const plugin = namespace.default ?? namespace
    return {
      modulePath,
      exports: Object.keys(namespace).sort(),
      pluginName: typeof plugin?.name === 'string' ? plugin.name : null,
      inject: canonicalize(plugin?.inject ?? namespace.inject) ?? null,
      hasConfig: plugin?.Config !== undefined || namespace.Config !== undefined,
      importError: null,
    }
  } catch (error) {
    return {
      modulePath,
      exports: [],
      pluginName: null,
      inject: null,
      hasConfig: false,
      importError: String(error),
    }
  }
}

function bundleCatalog(kind, names, manifestMap, tolerateMissing = false) {
  return [...names].map((name) => {
    const record = manifestMap.get(name)
    if (record === undefined) {
      if (!tolerateMissing) throw new Error(`${kind} bundle ${name} is absent from workspace`)
      return { name, availability: kind, present: false }
    }
    const info = packageRecord(record)
    return {
      name,
      availability: kind,
      present: true,
      version: info.version,
      path: info.path,
      bundle: canonicalize(record.manifest.dsh?.bundle) ?? null,
      trackedContentSha256: info.trackedContentSha256,
    }
  })
}

function packageNameOf(specifier) {
  const parts = specifier.split('/')
  return specifier.startsWith('@') ? parts.slice(0, 2).join('/') : parts[0]
}

function subpathOf(specifier, packageName) {
  if (specifier === packageName) return '.'
  return `.${specifier.slice(packageName.length)}`
}

function exportRecord(exportsValue, subpath) {
  const raw = exportsValue === undefined || exportsValue === null
    ? null
    : typeof exportsValue === 'string' || Array.isArray(exportsValue)
      ? subpath === '.' ? exportsValue : null
      : exportsValue[subpath] ?? (subpath === '.' && !Object.keys(exportsValue).some(key => key.startsWith('.')) ? exportsValue : null)
  return {
    subpath,
    declaration: canonicalize(raw),
    defaultPath: exportTarget(raw),
  }
}

function exportTarget(value) {
  if (typeof value === 'string') return value.replace(/^\.\//, '')
  if (Array.isArray(value)) {
    for (const item of value) {
      const target = exportTarget(item)
      if (target !== null) return target
    }
    return null
  }
  if (value && typeof value === 'object') {
    for (const key of ['default', 'import', 'node', 'browser']) {
      if (Object.hasOwn(value, key)) {
        const target = exportTarget(value[key])
        if (target !== null) return target
      }
    }
    for (const [key, item] of Object.entries(value)) {
      if (key === 'types') continue
      const target = exportTarget(item)
      if (target !== null) return target
    }
  }
  return null
}

function enablementOf(disabled) {
  if (disabled === true) return 'disabled'
  if (disabled === false || disabled === undefined || disabled === null) return 'enabled'
  return 'conditional'
}

function normalizePath(path) {
  const real = realpathSync(path)
  const rel = relative(upstream, real)
  if (rel.startsWith(`..${sep}`) || rel === '..') throw new Error(`path outside upstream: ${path}`)
  return rel.split(sep).join('/')
}

function canonicalize(value) {
  if (value === undefined) return undefined
  if (value === null || typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean') return value
  if (typeof value === 'bigint') return { bigint: String(value) }
  if (typeof value === 'function') return { functionName: value.name || null }
  if (Array.isArray(value)) return value.map(canonicalize)
  if (value instanceof Set) return [...value].map(canonicalize).sort(compareJson)
  if (value instanceof Map) return [...value.entries()].map(([key, item]) => [canonicalize(key), canonicalize(item)]).sort(compareJson)
  if (typeof value === 'object') {
    if (typeof value.__jsExpr === 'string') return { expression: value.__jsExpr }
    return Object.fromEntries(Object.keys(value).sort().flatMap((key) => {
      const item = canonicalize(value[key])
      return item === undefined ? [] : [[key, item]]
    }))
  }
  return String(value)
}

function sortedObject(value) {
  return Object.fromEntries(Object.entries(value).sort(([a], [b]) => a.localeCompare(b)))
}

function compareJson(a, b) {
  return canonicalJson(a).localeCompare(canonicalJson(b))
}

function canonicalJson(value) {
  return JSON.stringify(canonicalize(value))
}

function canonicalText(value) {
  return `${JSON.stringify(canonicalize(value), null, 2)}\n`
}

function sha256(value) {
  return createHash('sha256').update(value).digest('hex')
}

function fileSha256(path) {
  return createHash('sha256').update(readFileSync(path)).digest('hex')
}

function report(value) {
  const { counts } = value
  const failures = value.entries.filter(entry => entry.runtime.importError !== null)
  return `# DSH web profile built-in inventory

- Revision: \`${value.generatedFrom.revision}\`
- Version: \`${value.generatedFrom.version}\`
- Profile: \`${value.generatedFrom.profile}\`
- Bundles: ${value.generatedFrom.bundleOrder.map(name => `\`${name}\``).join(', ')}
- Effective rows: **${counts.entries}**
- Unique modules: **${counts.uniqueModules}**
- Unique packages: **${counts.uniquePackages}**
- Enablement: **${counts.enabled} enabled**, **${counts.disabled} disabled**, **${counts.conditional} conditional**
- Packages with client halves: **${counts.clientPackages}**
- Runtime metadata import failures: **${counts.runtimeMetadataFailures}**
- Optional bundles outside the default roster: **${counts.optionalBundles}**
- On-demand bundles outside the default roster: **${counts.onDemandBundles}**
- Inventory digest: \`${value.inventorySha256}\`

## Boundary

The roster is the exact composition of \`PROFILE_TEMPLATES.web\` bundle patches over an empty Loader root. User-profile,
home and command-line patches are excluded. Optional and on-demand bundles are catalogued but are not default rows.
Conditional disable expressions are preserved as source expressions; they are not guessed by this static inventory.
Entry order is composition order, not activation order. Cordis Service availability controls activation.

## Runtime metadata import failures

${failures.length === 0 ? 'None.' : failures.map(entry => `- \`${entry.id}\` / \`${entry.module}\`: ${entry.runtime.importError}`).join('\n')}
`
}
