#!/usr/bin/env node

import { readFile, writeFile } from 'node:fs/promises'
import { dirname, resolve } from 'node:path'
import { fileURLToPath } from 'node:url'

const [mode, ...extra] = process.argv.slice(2)
if (extra.length || !['--check', '--write'].includes(mode)) {
  throw new Error('usage: generate-wasi-world.mjs --check|--write')
}

const crate = resolve(dirname(fileURLToPath(import.meta.url)), '..')
const source = resolve(crate, 'wit/world.wit')
const target = resolve(crate, 'fixtures/wasi-guest/wit/world.wit')
const marker = '  import effect;\n  export guest-plugin;'
const imports = [
  '  import effect;',
  '  import wasi:filesystem/preopens@0.2.0;',
  '  import wasi:sockets/instance-network@0.2.0;',
  '  import wasi:sockets/tcp-create-socket@0.2.0;',
  '  import wasi:clocks/monotonic-clock@0.2.0;',
  '  import wasi:random/random@0.2.0;',
  '  import wasi:cli/environment@0.2.0;',
  '  import wasi:cli/stdin@0.2.0;',
  '  import wasi:cli/stdout@0.2.0;',
  '  import wasi:cli/stderr@0.2.0;',
  '  export guest-plugin;',
].join('\n')

const canonical = await readFile(source, 'utf8')
if (canonical.split(marker).length !== 2) {
  throw new Error(`canonical WIT must contain exactly one ${JSON.stringify(marker)}`)
}
const generated = canonical.replace(marker, imports)

if (mode === '--write') {
  await writeFile(target, generated)
} else {
  const tracked = await readFile(target, 'utf8')
  if (tracked !== generated) {
    throw new Error('WASI fixture world is stale; run generate-wasi-world.mjs --write')
  }
}
