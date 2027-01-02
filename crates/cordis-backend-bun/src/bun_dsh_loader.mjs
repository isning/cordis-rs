import { dirname, isAbsolute, join } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'
import { findProfilePackageDir } from './dsh_package_service.mjs'

const loaders = new WeakMap()
const root = Symbol.for('cordis.root')

export async function createBunDshLoader(ctx, { upstream, modules, rows, disabled, profileDir }) {
  const base = pathToFileURL(upstream + '/packages/bundle/web-app/package.json').href
  const tree = { ctx: ctx.extend({ baseUrl: base }) }
  const parent = { tree, ctx: tree.ctx }
  const profileBase = pathToFileURL(join(profileDir, 'package.json')).href
  const profileContext = ctx.extend({ baseUrl: profileBase })
  const profileParent = { tree: { ctx: profileContext }, ctx: profileContext }
  const entries = new Map(rows.map(row => [row.id, {
    id: row.id,
    options: Object.freeze(row),
    parent,
    disabled: disabled[row.id],
    fiber: undefined,
  }]))
  const store = Object.assign(Object.create(null), Object.fromEntries(entries))
  let nextId = 0
  const settlement = Promise.withResolvers()
  settlement.promise.catch(() => {})
  loaders.set(ctx[root], { entries, settlement })
  const official = await import(pathToFileURL(upstream + '/vendor/loader/lib/index.js').href)
  const builtins = Object.assign(Object.create(null), { group: official.Group })
  const claimed = new WeakSet()
  const adoptionScopes = new WeakMap()
  let claimNext = false
  let projectionClaimed = false

  const isolateKey = Symbol.for('cordis.isolate')
  const interceptKey = Symbol.for('cordis.intercept')
  const localRealms = new WeakMap()
  const labeledRealms = new Map()
  ctx.on('internal/plugin', fiber => {
    const entry = fiber.parent[Symbol.for('cordis.entry')]
    if (entry && !fiber.entry) fiber.entry = entry
  })
  ctx.on('loader/entry-init', entry => {
    const isolate = Object.create(entry.ctx[isolateKey])
    const intercept = Object.create(entry.ctx[interceptKey])
    entry.ctx[isolateKey] = isolate
    entry.ctx[interceptKey] = intercept
    const patchContext = entry._patchContext.bind(entry)
    entry._patchContext = diff => {
      Object.setPrototypeOf(isolate, entry.parent.ctx[isolateKey])
      for (const name of Object.keys(isolate)) delete isolate[name]
      for (const [name, label] of Object.entries(entry.options.isolate ?? {})) {
        if (!label) continue
        if (label === true) {
          let perEntry = localRealms.get(entry)
          if (!perEntry) {
            perEntry = new Map()
            localRealms.set(entry, perEntry)
          }
          let realmSymbol = perEntry.get(name)
          if (!realmSymbol) {
            realmSymbol = Symbol(name)
            perEntry.set(name, realmSymbol)
          }
          isolate[name] = realmSymbol
        } else {
          const key = JSON.stringify([name, String(label)])
          let realmSymbol = labeledRealms.get(key)
          if (!realmSymbol) {
            realmSymbol = Symbol(name)
            labeledRealms.set(key, realmSymbol)
          }
          isolate[name] = realmSymbol
        }
      }
      Object.setPrototypeOf(intercept, entry.parent.ctx[interceptKey])
      for (const name of Object.keys(intercept)) delete intercept[name]
      Object.assign(intercept, entry.options.intercept)
      return patchContext(diff)
    }
    const update = entry.update.bind(entry)
    entry.update = async (...args) => {
      const options = args[0]
      const scope = adoptionScopes.get(entry.parent?.tree?.ctx?.fiber?.entry)
      const managed = scope?.get(options?.id ?? entry.options?.id)
      if (!managed || entry.fiber) return update(...args)

      scope.delete(managed.id)
      Object.setPrototypeOf(entry.ctx, entry.parent.ctx)
      claimed.add(managed)
      entry.options = options
      managed.alias = entry
      entry.fiber = managed.fiber
      if (entry.fiber) {
        entry.fiber.parent = entry.ctx
        entry.fiber.entry = entry
      }
    }
  }, { global: true })

  function resolve(specifier, baseUrl = base) {
    if (findProfilePackageDir(specifier, baseUrl, profileDir)) {
      return pathToFileURL(Bun.resolveSync(specifier, dirname(fileURLToPath(baseUrl)))).href
    }
    if (Object.hasOwn(modules, specifier)) return pathToFileURL(modules[specifier]).href
    if (specifier.startsWith('file:')) return specifier
    if (isAbsolute(specifier)) return pathToFileURL(specifier).href
    const directory = dirname(fileURLToPath(baseUrl))
    const resolved = Bun.resolveSync(specifier, directory)
    return isAbsolute(resolved) ? pathToFileURL(resolved).href : resolved
  }

  const internal = Object.freeze({
    version: 'v2',
    import: (specifier, baseUrl) => import(resolve(specifier, baseUrl)),
    resolveSync: (baseUrl, request) => ({ url: resolve(request.specifier, baseUrl) }),
  })
  async function create(options) {
    const name = options.name
    const id = String(options.id ?? `bun-entry-${++nextId}`)
    if (entries.has(id)) throw new Error('duplicate managed Loader entry')
    const entry = {
      id,
      options: Object.freeze({ ...options, id }),
      parent,
      disabled: Boolean(options.disabled),
      moduleNamespace: undefined,
      fiber: undefined,
      async update(change) {
        return serialize(entry, async () => {
          if (entries.get(id) !== entry) throw new Error('Loader entry was removed')
          if (change.name !== undefined && change.name !== name) {
            throw new Error('Loader entry name is immutable')
          }
          const next = Object.freeze({ ...entry.options, ...change, id, name })
          if (next.disabled && entry.fiber) {
            await entry.fiber.dispose()
            entry.fiber = undefined
          } else if (!next.disabled && !entry.fiber) {
            await activate(entry, next)
          } else if (!next.disabled && Object.hasOwn(change, 'config')) {
            await entry.fiber.update(next.config, true)
          }
          entry.options = next
          entry.disabled = Boolean(next.disabled)
        })
      },
    }
    if (claimNext) {
      claimNext = false
      adoptionScopes.set(entry, new Map(entries))
    }
    entries.set(id, entry)
    store[id] = entry
    try {
      if (!entry.disabled) await serialize(entry, () => activate(entry, entry.options))
      return id
    } catch (error) {
      entries.delete(id)
      delete store[id]
      throw error
    }
  }

  async function activate(entry, options) {
    const name = options.name
    const builtin = name.startsWith('cordis:') ? builtins[name.slice(7)] : undefined
    const local = !builtin && findProfilePackageDir(name, profileBase, profileDir)
    const owner = local ? profileParent : parent
    const url = builtin ? undefined : resolve(name, local ? profileBase : base)
    const moduleNamespace = builtin ? undefined : await import(url)
    const component = builtin ?? official.Loader.prototype.unwrapExports(moduleNamespace)
    const parentContext = owner.ctx.extend({ baseUrl: url ?? base, [Symbol.for('cordis.entry')]: entry })
    const pending = parentContext.use(component, options.config)
    const fiber = pending.ctx.fiber
    fiber.entry = entry
    try {
      await pending
      parentContext.emit('internal/plugin', fiber)
    } catch (error) {
      try {
        await fiber.dispose()
      } catch (cleanup) {
        throw new AggregateError([error, cleanup], 'Loader activation and cleanup failed')
      }
      throw error
    }
    entry.parent = owner
    entry.moduleNamespace = moduleNamespace
    entry.fiber = fiber
  }

  const changes = new WeakMap()
  function serialize(entry, operation) {
    const settled = (changes.get(entry) ?? Promise.resolve()).then(operation)
    changes.set(entry, settled.catch(() => {}))
    return settled
  }

  async function remove(id) {
    const entry = entries.get(String(id))
    if (!entry) return
    await serialize(entry, async () => {
      if (entries.get(entry.id) !== entry) return
      await entry.fiber?.dispose()
      entries.delete(entry.id)
      delete store[entry.id]
    })
  }

  return Object.freeze({
    ctx: tree.ctx,
    builtins,
    store,
    create,
    remove,
    *entries() {
      for (const entry of entries.values()) {
        if (!claimed.has(entry)) yield entry
        if (entry.subtree) yield* entry.subtree.entries()
      }
    },
    claimManagedProjection() {
      if (projectionClaimed) throw new Error('managed Loader projection is already claimed')
      projectionClaimed = true
      claimNext = true
    },
    showLog() {},
    getTasks() {
      return [...this.entries()]
        .map(entry => entry._initTask ?? entry.fiber?.inertia)
        .filter(task => task != null)
    },
    await: () => settlement.promise,
    resolve(id) {
      const entry = entries.get(String(id))
      if (!entry) throw new Error('unknown managed Loader entry')
      return entry
    },
    internal,
    import: specifier => internal.import(specifier, base),
    unwrapExports: official.Loader.prototype.unwrapExports,
  })
}

export function bindBunDshOccurrence(ctx, id, updateManagedConfig) {
  const entry = loaders.get(ctx[root])?.entries.get(id)
  if (!entry) return
  entry.fiber = ctx.fiber
  if (entry.alias) {
    entry.alias.fiber = ctx.fiber
    ctx.fiber.parent = entry.alias.ctx
  }
  ctx.fiber.entry = entry.alias ?? entry
  ctx.fiber[Symbol.for('cordis.host.update-managed')] = config => updateManagedConfig(id, config)
}

export function releaseBunDshOccurrence(ctx) {
  const { fiber } = ctx
  const entries = loaders.get(ctx[root])?.entries
  const entry = entries?.get(fiber.entry?.options?.id)
  if (entry?.fiber === fiber) entry.fiber = undefined
  if (fiber.entry?.fiber === fiber) fiber.entry.fiber = undefined
}

export function settleBunDshComposition(ctx, succeeded) {
  const record = loaders.get(ctx?.[root])
  if (!record) return
  if (succeeded) record.settlement.resolve()
  else record.settlement.reject(new Error('managed DSH composition failed admission'))
}
