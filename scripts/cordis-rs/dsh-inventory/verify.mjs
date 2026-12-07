import { createHash } from 'node:crypto'
import { execFileSync } from 'node:child_process'
import { readFileSync, realpathSync } from 'node:fs'
import { resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const PIN = 'fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159'

function option(name) {
  const index = process.argv.indexOf(name)
  if (index < 0 || index + 1 >= process.argv.length) throw new Error(`missing ${name}`)
  return process.argv[index + 1]
}

const upstream = realpathSync(resolve(option('--upstream')))
const work = resolve(option('--work'))
const expectedInventory = resolve(option('--expected-inventory'))
const expectedReport = resolve(option('--expected-report'))
const authority = process.argv.includes('--authority') ? option('--authority') : 'historical'
const fixedPathV1 = {
  'inventory.json': '41dd3e2b7977b3e1b18e7722e4fbbb213a0e0d417d5893be62669e90e8cbeb70',
  'report.md': '50e07551b55565123165e6fcb9b630a163d243600f0d1cf32484b6076e1edc4d',
}
if (!['historical', 'fixed-path-v1'].includes(authority)) {
  throw new Error(`unknown DSH inventory authority: ${authority}`)
}
const generator = fileURLToPath(new URL('./generate.mjs', import.meta.url))
const revision = git(['rev-parse', 'HEAD']).trim()
if (revision !== PIN) throw new Error(`expected ${PIN}, found ${revision}`)
const before = git(['status', '--porcelain=v1', '--untracked-files=no'])

for (const name of ['first', 'second']) {
  execFileSync(process.execPath, [generator, '--upstream', upstream, '--output', `${work}/${name}`], {
    stdio: 'inherit',
  })
}

for (const file of ['inventory.json', 'report.md']) {
  const first = readFileSync(`${work}/first/${file}`)
  const second = readFileSync(`${work}/second/${file}`)
  const a = digest(first)
  const b = digest(second)
  if (a !== b || !first.equals(second)) throw new Error(`${file} is not byte-stable: ${a} != ${b}`)
}

for (const [file, expected] of [
  ['inventory.json', expectedInventory],
  ['report.md', expectedReport],
]) {
  const generated = readFileSync(`${work}/first/${file}`)
  if (authority === 'historical') {
    if (!generated.equals(readFileSync(expected))) {
      throw new Error(`${expected} does not match a fresh generation`)
    }
  } else if (digest(generated) !== fixedPathV1[file]) {
    throw new Error(`${file} does not match fixed-path-v1: ${digest(generated)}`)
  }
}

const inventory = JSON.parse(readFileSync(`${work}/first/inventory.json`, 'utf8'))
if (inventory.generatedFrom.revision !== PIN) throw new Error('inventory pin mismatch')
if (inventory.generatedFrom.profile !== 'web') throw new Error('inventory profile mismatch')
if (inventory.counts.entries !== inventory.entries.length) throw new Error('entry count mismatch')
if (inventory.entries.some(entry => entry.packagePath === null || entry.packageContentSha256 === null)) {
  throw new Error('entry lacks package identity or content hash')
}
if (inventory.entries.some(entry => entry.source === null)) throw new Error('entry lacks patch provenance')
if (new Set(inventory.entries.map(entry => entry.id)).size !== inventory.entries.length) throw new Error('duplicate entry id')
if (inventory.counts.runtimeMetadataFailures !== 0) throw new Error('runtime metadata imports are incomplete')
if (git(['rev-parse', 'HEAD']).trim() !== revision) throw new Error('upstream revision changed during generation')
const after = git(['status', '--porcelain=v1', '--untracked-files=no'])
if (after !== before) throw new Error(`upstream tracked tree changed:\nBEFORE\n${before}\nAFTER\n${after}`)

console.log(JSON.stringify({
  revision,
  inventorySha256: inventory.inventorySha256,
  outputSha256: digest(readFileSync(`${work}/first/inventory.json`)),
  counts: inventory.counts,
  upstreamTrackedTreeUnchanged: true,
  byteStable: true,
  authority,
  checkedInBaselineMatches: authority === 'historical',
  reportSha256: digest(readFileSync(`${work}/first/report.md`)),
}, null, 2))

function git(args) {
  return execFileSync('git', ['-C', upstream, ...args], { encoding: 'utf8' })
}

function digest(value) {
  return createHash('sha256').update(value).digest('hex')
}
