import * as cordis from 'cordis'
import * as loader from '@cordisjs/loader'

function describeModule(namespace) {
  return Object.fromEntries(Object.entries(namespace).sort(([a], [b]) => a.localeCompare(b)).map(([name, value]) => {
    const result = { type: typeof value }
    if (typeof value === 'function') {
      result.static = Reflect.ownKeys(value).map(String).sort()
      result.prototype = value.prototype ? Reflect.ownKeys(value.prototype).map(String).sort() : []
    }
    return [name, result]
  }))
}

export async function run() {
  return {
    cordis: describeModule(cordis),
    loader: describeModule(loader),
    defaultLoaderIdentity: loader.default === loader.Loader,
  }
}
