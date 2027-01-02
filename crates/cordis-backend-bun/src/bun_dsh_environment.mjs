import { installDshPackageService } from './dsh_package_service.mjs'
import { createBunDshLoader } from './bun_dsh_loader.mjs'

export async function apply(ctx, { environment, args, loader, packageRoots }) {
  await installDshPackageService(ctx, loader.upstream, environment.profileContext.dir, packageRoots)
  ctx.provide('loader', await createBunDshLoader(ctx, { ...loader, profileDir: environment.profileContext.dir }))
  for (const [name, value] of Object.entries(environment)) ctx.provide(name, Object.freeze(value))
  ctx.provide('cmdlineArgs', Object.freeze({ get: () => Object.freeze(args) }))
  ctx.provide('appExit', () => {})
  ctx.provide('appReady', Object.freeze({
    onReady(listener) {
      if (typeof listener !== 'function') throw new TypeError('appReady listener must be a function')
      let cancelled = false
      queueMicrotask(() => {
        if (!cancelled) listener()
      })
      return () => { cancelled = true }
    },
  }))
}
