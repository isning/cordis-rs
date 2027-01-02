const MAX_CONFIG_RESTORE_DEPTH = 64

function restoreConfig(value, sourceKey, targetKey, depth = 0, seen = new WeakSet()) {
  if (!value || typeof value !== 'object') return value
  if (depth > MAX_CONFIG_RESTORE_DEPTH) {
    throw new RangeError(`Bun package configuration exceeds maximum nesting depth (${MAX_CONFIG_RESTORE_DEPTH})`)
  }
  if (seen.has(value)) {
    throw new TypeError('Bun package configuration contains a circular reference')
  }
  seen.add(value)
  try {
    if (Array.isArray(value)) {
      return value.map(item => restoreConfig(item, sourceKey, targetKey, depth + 1, seen))
    }
    const keys = Object.keys(value)
    if (keys.length === 1 && Object.hasOwn(value, sourceKey) && typeof value[sourceKey] === 'string') {
      return { [targetKey]: value[sourceKey] }
    }
    return Object.fromEntries(
      Object.entries(value).map(([key, item]) => [
        key,
        restoreConfig(item, sourceKey, targetKey, depth + 1, seen),
      ]),
    )
  } finally {
    seen.delete(value)
  }
}

async function resolveConfigSource(ctx, source, adapter) {
  if (!adapter) return source
  const { [adapter.export]: interpolate } = await import(adapter.module)
  if (typeof interpolate !== 'function') throw new TypeError('configuration interpolator export is not a function')
  const scope = Object.create(ctx)
  for (const binding of adapter.bindings) {
    const module = await import(binding.module)
    Object.defineProperty(scope, binding.name, { value: module[binding.export], enumerable: true })
  }
  return interpolate(scope, restoreConfig(source, adapter.sourceKey, adapter.targetKey))
}

function pluginComponent(namespace) {
  return Object.hasOwn(namespace, 'default') ? namespace.default : namespace
}

function dependencies(inject, { symbols }, result = Object.create(null)) {
  if (!inject) return result
  if (Array.isArray(inject)) {
    for (const name of inject) result[name] = null
  } else {
    if (symbols.checkProto in inject) dependencies(Object.getPrototypeOf(inject), { symbols }, result)
    for (const name of Object.keys(inject)) result[name] = inject[name] ?? null
  }
  return result
}

export async function inspectBunPackage(module, facade) {
  const component = pluginComponent(await import(module))
  return Object.entries(dependencies(component?.inject, facade))
    .filter(([, spec]) => spec?.required !== false)
    .map(([name]) => name)
}

export async function activateBunPackage(ctx, definition, facade) {
  const component = pluginComponent(await import(definition.module))
  const callback = typeof component === 'function' ? component : component?.apply
  if (typeof callback !== 'function') throw new TypeError('unsupported normalized package component')

  for (const [name, spec] of Object.entries(dependencies(component.inject, facade))) {
    ctx.fiber.inject[name] = spec
    if (spec?.required !== false && !(name in ctx)) {
      throw new Error(`required ${name} Service did not resolve through Core`)
    }
  }

  const resolved = await resolveConfigSource(ctx, definition.config, definition.configSource)
  const config = facade.resolveConfig(component, resolved)
  ctx.fiber.config = resolved
  ctx.fiber.effectiveConfig = config
  const name = component.name || ctx.fiber.name
  ctx.fiber.runtime = Object.freeze({ name, callback, target: component, Config: component.Config })
  await ctx.effect(() => {
    if (typeof component !== 'function' || !facade.isConstructor(component)) {
      return Reflect.apply(callback, callback === component ? undefined : component, [ctx, config])
    }
    const instance = new component(ctx, config)
    for (const hook of instance?.[facade.symbols.initHooks] ?? []) hook()
    return instance?.[facade.symbols.init]?.()
  }, `${name}.cleanup`)
}
