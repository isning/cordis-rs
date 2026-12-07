// Hash the raw entry points selected by the inventory, including host modules whose
// runtime metadata alone cannot distinguish a byte change.
import { createHash } from 'node:crypto'
import { readFileSync } from 'node:fs'
import { join } from 'node:path'

const [root, inventoryPath] = process.argv.slice(2)
const inventory = JSON.parse(readFileSync(inventoryPath))
const paths = new Set([
  'packages/boot/app-boot/lib/index.js',
  'vendor/loader/lib/index.js',
])
for (const entry of inventory.entries) {
  paths.add(entry.runtime.modulePath)
  if (entry.client?.builtArtifact) paths.add(entry.client.builtArtifact.path)
}

const manifest = [...paths].sort().map(path => ({
  path,
  sha256: createHash('sha256').update(readFileSync(join(root, path))).digest('hex'),
}))
console.log(JSON.stringify(manifest, null, 2))
