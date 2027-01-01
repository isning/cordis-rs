export const name = 't072-profile-mount'
export const inject = ['loader', 'profileContext']

export async function apply(ctx, config) {
  const { mountRootInclude, readProfilePatches } = await import(config.module)
  const patches = config.originalProfile ? readProfilePatches("dsh", ctx.profileContext) : []
  ctx.loader.claimManagedProjection()
  const entry = await mountRootInclude(ctx.root, config.path, patches, config.moduleBaseUrl, 't072')
  if (!entry) throw new Error('profile mount did not return an Include entry')
  ctx.effect(() => () => ctx.loader.remove(entry.id))
  await entry.subtree?.await()
  if (config.probeEntryId) {
    const target = entry.subtree?.store?.[config.probeEntryId]
    if (!target?.fiber) throw new Error(`missing probe entry ${config.probeEntryId}`)
    const uid = target.fiber.uid
    const updates = []
    const volatileUpdates = []
    const commits = []
    ctx.on('internal/update', function (resolved, next) {
      if (this.fiber.uid !== uid) return next()
      updates.push(resolved?.preference)
    }, { global: true })
    ctx.on('loader/volatile-update', function (paths) {
      if (this.fiber.uid !== uid) return
      volatileUpdates.push(structuredClone(paths))
    }, { global: true })
    target.fiber.ctx.on('internal/commit', (fiber, original) => {
      if (fiber.uid === uid) commits.push(structuredClone(original))
    }, { global: true })
    ctx.provide('t072UpdateProbe', Object.freeze({
      snapshot() {
        return {
          id: target.options.id,
          sameUid: target.fiber.uid === uid,
          rawPreference: target.fiber.config?.preference,
          internalUpdateCount: updates.length,
          volatileUpdates,
          commitPreferences: commits.map(commit => commit?.preference),
        }
      },
    }))
  }
}
