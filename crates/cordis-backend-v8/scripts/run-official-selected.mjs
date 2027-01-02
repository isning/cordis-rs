import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { pathToFileURL } from 'node:url'

const [oracleRoot, output] = process.argv.slice(2)
if (!oracleRoot || !output) throw new Error('usage: node run-official-selected.mjs ORACLE_FIXTURE_ROOT OUTPUT')

const expected = {
  'scenarios/context.mjs': '676058a02f83e9715190e1aba389b9572606e30513b7fad6cf0c9183b80d9f73',
  'scenarios/modules.mjs': 'a0a636a2b58d17274990fe9901ec29a4b8f401fb44259f109e5565d742ce280a',
  'modules/cycle-a.mjs': '2a8981789663dd2878ee6eded10894b74a2a98110d447a1bf0905fe1b7cfb206',
  'modules/cycle-b.mjs': 'e66f7020b74b51eb9f8c5b3ae5435adfd7299777b4f1428acf542a87c3588ddf',
  'modules/singleton.mjs': '4ce3747330393007a2bfcd3bb2c4d7f398be6c120200fd7016ff7c62e9eca3a6',
  'modules/tla.mjs': '7f7e6f387feeb00c18569cd7d0d078da2fa9db79aa4f4862a568b78e32bebdee',
}
const localRoot = new URL('../fixtures/', import.meta.url)
const integrity = {}
for (const [file, digest] of Object.entries(expected)) {
  const localBytes = await readFile(new URL(file, localRoot))
  const oracleBytes = await readFile(`${oracleRoot}/${file}`)
  const local = createHash('sha256').update(localBytes).digest('hex')
  const oracle = createHash('sha256').update(oracleBytes).digest('hex')
  if (local !== digest || oracle !== digest) throw new Error(`fixture digest mismatch: ${file}`)
  integrity[file] = { expected: digest, local, oracle, byteIdentical: localBytes.equals(oracleBytes) }
}

const rootUrl = pathToFileURL(`${oracleRoot}/`).href
const context = await import(new URL('scenarios/context.mjs', rootUrl))
const modules = await import(new URL('scenarios/modules.mjs', rootUrl))
const artifact = {
  schemaVersion: 1,
  cordis: { version: '4.0.0-rc.13', commit: '911b19dc13d7c48475ac015682be4d6677d31491' },
  fixtureIntegrity: integrity,
  trace: { context: await context.run(), modules: await modules.run() },
}
await writeFile(output, `${JSON.stringify(artifact, null, 2)}\n`)
