import { createHash } from 'node:crypto'
import { mkdir, readFile, writeFile } from 'node:fs/promises'
import { basename, dirname, resolve } from 'node:path'
import { pathToFileURL } from 'node:url'
import { linkOfficialCordis } from './link-official-cordis.mjs'

const [officialPackage, fixture, workRoot, output] = process.argv.slice(2)
if (!officialPackage || !fixture || !workRoot || !output) {
  throw new Error('usage: node run-official-iterator-effects.mjs OFFICIAL_PACKAGE FIXTURE WORK_ROOT OUTPUT')
}

await linkOfficialCordis(officialPackage, workRoot)
const bytes = await readFile(fixture)
const copied = `${workRoot}/${basename(fixture)}`
await writeFile(copied, bytes)
const { Context } = await import(pathToFileURL(resolve(officialPackage, 'lib/index.js')).href)
const { configs, plugin, snapshot } = await import(`${pathToFileURL(copied).href}?official`)

function describeFailure(error) {
  return {
    name: error?.name ?? typeof error,
    message: error?.message ?? String(error),
  }
}

const root = new Context()
const checkpoints = []
let traceOffset = 0
function takeTraceDelta() {
  const value = snapshot()
  const delta = value.slice(traceOffset)
  traceOffset = value.length
  return delta
}

const active = root.plugin(plugin, configs.success)
await active
checkpoints.push({ phase: 'active', state: active.state, trace: takeTraceDelta() })
await active.restart()
checkpoints.push({ phase: 'restarted', state: active.state, trace: takeTraceDelta() })
await active.dispose()
checkpoints.push({ phase: 'disposed', state: active.state, trace: takeTraceDelta() })

const failures = []
for (const mode of ['syncFailure', 'asyncFailure']) {
  const checkpoint = failures.length
  const fiber = root.plugin(plugin, configs[mode])
  try {
    await fiber
  } catch (error) {
    failures.push({ mode, ...describeFailure(error), state: fiber.state, trace: takeTraceDelta() })
  }
  if (failures.length === checkpoint) throw new Error(`${mode} fixture unexpectedly succeeded`)
  await fiber.dispose()
  failures.at(-1).disposedState = fiber.state
  failures.at(-1).disposedTrace = takeTraceDelta()
}

const artifact = {
  schemaVersion: 1,
  cordis: {
    version: '4.0.0-rc.13',
    commit: '911b19dc13d7c48475ac015682be4d6677d31491',
  },
  fixtureSha256: createHash('sha256').update(bytes).digest('hex'),
  checkpoints,
  failures,
}
await mkdir(dirname(output), { recursive: true })
await writeFile(output, `${JSON.stringify(artifact, null, 2)}\n`)
