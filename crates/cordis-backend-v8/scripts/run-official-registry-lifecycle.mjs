import assert from 'node:assert/strict'
import { createHash } from 'node:crypto'
import { readFile } from 'node:fs/promises'
import { resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import { apply } from '../fixtures/scenarios/registry-lifecycle/index.js'

const [root] = process.argv.slice(2)
assert.ok(root, 'usage: node run-official-registry-lifecycle.mjs CORDIS_ROOT')
const kernel = resolve(root, 'packages/core/lib/index.js')
assert.equal(createHash('sha256').update(await readFile(kernel)).digest('hex'),
  'c09e3471a0d5381d4dd2f540cd1f7b95f7cee4b72dea593e9dc28acd4ded0811')
const { Context } = await import(pathToFileURL(kernel))
await apply(new Context())
console.log('Pinned R5 registry lifecycle PASS')
