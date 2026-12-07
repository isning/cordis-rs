import { existsSync, readFileSync } from 'node:fs'
import { createRequire, isBuiltin } from 'node:module'
import { isAbsolute, join, relative, sep } from 'node:path'
import { fileURLToPath, pathToFileURL } from 'node:url'

function bareName(specifier) {
  if (isBuiltin(specifier) || /^[./#\\]|:/.test(specifier)) return
  const [scope, name] = specifier.split('/')
  return scope.startsWith('@') ? name && scope + '/' + name : scope || undefined
}

function within(directory, path) {
  const position = relative(directory, path)
  return position !== '..' && !position.startsWith('..' + sep) && !isAbsolute(position)
}

export function findProfilePackageDir(specifier, parentURL, profileDir) {
  const name = bareName(specifier)
  if (!name) return
  let parent
  try {
    parent = fileURLToPath(parentURL)
  } catch {
    return
  }
  if (!within(profileDir, parent)) return
  for (const directory of createRequire(parentURL).resolve.paths(name) ?? []) {
    if (!within(profileDir, directory)) break
    const candidate = join(directory, name)
    if (existsSync(join(candidate, 'package.json'))) return candidate
  }
}

// Reuse the official package service for native lookup and display metadata.
export async function installDshPackageService(ctx, upstream, profileDir, packageRoots) {
  const { PluginPackages } = await import(pathToFileURL(join(upstream, 'packages/boot/app-boot/lib/index.js')).href)
  const packages = new Map()
  class CatalogPluginPackages extends PluginPackages {
    packageOf(specifier, parentURL) {
      const name = bareName(specifier)
      if (!name || !Object.hasOwn(packageRoots, name)) return super.packageOf(specifier, parentURL)
      let parent
      try {
        parent = fileURLToPath(parentURL)
      } catch {
        return super.packageOf(specifier, parentURL)
      }
      if (!within(profileDir, parent)) return super.packageOf(specifier, parentURL)
      if (findProfilePackageDir(specifier, parentURL, profileDir)) {
        return super.packageOf(specifier, parentURL)
      }
      if (!packages.has(name)) {
        const dir = packageRoots[name]
        const manifestPath = join(dir, 'package.json')
        const manifest = JSON.parse(readFileSync(manifestPath, 'utf8'))
        packages.set(name, {
          name: manifest.name ?? name,
          version: typeof manifest.version === 'string' ? manifest.version : undefined,
          dir, manifestPath, manifest,
        })
      }
      return packages.get(name)
    }
  }
  const fiber = ctx.registry.plugin(CatalogPluginPackages).ctx.fiber
  await fiber[Symbol.for('cordis.loader.await-active')]()
}
