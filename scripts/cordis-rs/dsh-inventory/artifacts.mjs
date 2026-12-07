// Hash the raw entry points selected by the inventory, including host modules whose
// runtime metadata alone cannot distinguish a byte change.
import { createHash } from 'node:crypto'
import { readFileSync, realpathSync } from 'node:fs'
import { isAbsolute, relative, resolve, sep } from 'node:path'

const [checkout, inventoryPath] = process.argv.slice(2)
if (!checkout || !inventoryPath || process.argv.length !== 4) {
  throw new Error('usage: node artifacts.mjs <dsh-checkout> <inventory.json>')
}
const root = realpathSync(checkout)
const inventory = JSON.parse(readFileSync(inventoryPath))
const paths = new Set([
  'packages/boot/app-boot/lib/index.js',
  'vendor/loader/lib/index.js',
])
for (const entry of inventory.entries) {
  paths.add(entry.runtime.modulePath)
  if (entry.client?.builtArtifact) paths.add(entry.client.builtArtifact.path)
}

const manifest = [...paths].sort().map(path => {
  if (typeof path !== 'string' || isAbsolute(path)) throw new Error('invalid inventory artifact path')
  const artifact = realpathSync(resolve(root, path))
  const location = relative(root, artifact)
  if (!location || location === '..' || location.startsWith(`..${sep}`) || isAbsolute(location)) {
    throw new Error(`inventory artifact escapes the checkout: ${path}`)
  }
  return { path, sha256: createHash('sha256').update(readFileSync(artifact)).digest('hex') }
})
console.log(JSON.stringify(manifest, null, 2))
