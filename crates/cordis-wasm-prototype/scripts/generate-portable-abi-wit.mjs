import { createHash } from 'node:crypto'
import { readFile, writeFile } from 'node:fs/promises'
import { fileURLToPath } from 'node:url'
import { portableAbi, PORTABLE_SCHEMA_VERSION } from '../../cordis-executor/fixtures/portable/contracts.schema.mjs'

const outputUrl = new URL('../wit/world.wit', import.meta.url)
const registrationUrl = new URL('../wit/event-registration.wit', import.meta.url)
const registrationNames = new Set(['register-observer', 'register-mapper'])
const normalize = value => Array.isArray(value) ? value.map(normalize) : value && typeof value === 'object'
  ? Object.fromEntries(Object.keys(value).sort().map(key => [key, normalize(value[key])])) : value
const digest = (abi, version = PORTABLE_SCHEMA_VERSION) => createHash('sha256')
  .update(JSON.stringify(normalize({ version, abi }))).digest('hex')

const renderParams = params => params.map(([name, type]) => `${name}: ${type}`).join(', ')
function renderOperation(item, indent = '') {
  if (!item.name || !Array.isArray(item.params) || !item.result) throw new TypeError('invalid portable ABI operation')
  return `${indent}${item.name}: func(${renderParams(item.params)}) -> ${item.result};`
}
function renderDeclaration(item) {
  if (!item.name) throw new TypeError('portable ABI declaration name is required')
  if (item.kind === 'record') {
    return `  record ${item.name} {\n${item.fields.map(([name, type]) => `    ${name}: ${type},`).join('\n')}\n  }`
  }
  if (item.kind === 'variant') {
    return `  variant ${item.name} {\n${item.cases.map(([name, type]) => `    ${name}${type ? `(${type})` : ''},`).join('\n')}\n  }`
  }
  if (item.kind === 'enum') return `  enum ${item.name} { ${item.cases.join(', ')} }`
  if (item.kind === 'resource') {
    return item.methods.length
      ? `  resource ${item.name} {\n${item.methods.map(method => renderOperation(method, '    ')).join('\n')}\n  }`
      : `  resource ${item.name};`
  }
  if (item.kind === 'func') return renderOperation(item, '  ')
  throw new TypeError(`unknown portable ABI declaration kind ${item.kind}`)
}
function renderInterface(item) {
  if (!item.name || !Array.isArray(item.uses) || !Array.isArray(item.declarations)) {
    throw new TypeError('invalid portable ABI interface')
  }
  const uses = item.uses.map(([source, names]) => `  use ${source}.{${names.join(', ')}};`).join('\n')
  return `interface ${item.name} {\n${uses}\n\n${item.declarations.map(renderDeclaration).join('\n\n')}\n}`
}
const renderBody = abi => [abi.service, abi.capability, {
  ...abi.event,
  declarations: abi.event.declarations.filter(item => !registrationNames.has(item.name)),
}].map(renderInterface).join('\n\n')
function renderRegistration(abi) {
  const declarations = abi.event.declarations.filter(item => registrationNames.has(item.name))
  if (new Set(declarations.map(item => item.name)).size !== registrationNames.size ||
      declarations.length !== registrationNames.size) throw new Error('invalid event registration extension operations')
  const extension = renderInterface({
    name: 'portable-event-registration',
    uses: [
      ['types', ['callback-id']],
      ['context', ['context']],
      ['portable-event', ['event-contract', 'error', 'listener-registration']],
    ],
    declarations,
  })
  return `package cordis:plugin@0.1.0;\n\n${extension}\n\nworld plugin-with-event-registration {\n  include plugin;\n  import portable-event-registration;\n}\n`
}
const render = (abi, version = PORTABLE_SCHEMA_VERSION) =>
  `// Generated portable ABI semantic SHA-256: ${digest(abi, version)}\n${renderBody(abi)}\n\n`
const stripDigest = value => value.replace(/^\/\/ Generated portable ABI semantic SHA-256: [0-9a-f]{64}\n/, '')

const world = await readFile(outputUrl, 'utf8')
const registration = await readFile(registrationUrl, 'utf8')
const expectedRegistration = renderRegistration(portableAbi)
const start = world.search(/(?:\/\/ Generated portable ABI semantic SHA-256: [0-9a-f]{64}\n)?interface portable-service \{/)
const end = world.indexOf('interface event {', start)
if (start < 0 || end < 0) throw new Error('portable WIT projection boundary is missing')
const expected = `${world.slice(0, start)}${render(portableAbi)}${world.slice(end)}`

const declaration = (abi, group, name) => abi[group].declarations.find(item => item.name === name)
const method = (abi, group, resourceName, name) =>
  declaration(abi, group, resourceName).methods.find(item => item.name === name)
const mutations = [
  abi => { method(abi, 'service', 'service-reference', 'invoke').params[0][1] = 'list<u8>' },
  abi => { declaration(abi, 'capability', 'error').cases[0][1] = 'list<u8>' },
  abi => { method(abi, 'service', 'service-reference', 'invoke-call').params[2][1] = 'list<own<capability-reference>>' },
  abi => { method(abi, 'capability', 'capability-reference', 'open-stream').result = 'result<tuple<own<capability-stream-receiver>, own<capability-stream-sender>>, error>' },
  abi => { method(abi, 'event', 'continuation', 'call').result = 'result<option<value-packet>, continuation-error>' },
  abi => { declaration(abi, 'event', 'register-observer').params[2][1] = 'u32' },
]
for (const mutate of mutations) {
  const changed = structuredClone(portableAbi)
  mutate(changed)
  if (digest(changed) === digest(portableAbi)) throw new Error('portable ABI mutation did not change its digest')
  if (stripDigest(render(changed)) === stripDigest(render(portableAbi)) &&
      renderRegistration(changed) === expectedRegistration) {
    throw new Error('portable ABI semantic mutation did not change generated WIT body')
  }
}
if (digest(portableAbi, `${PORTABLE_SCHEMA_VERSION}.mutated`) === digest(portableAbi) ||
    render(portableAbi, `${PORTABLE_SCHEMA_VERSION}.mutated`) === render(portableAbi)) {
  throw new Error('portable schema version mutation did not change digest and generated WIT')
}

if (process.argv.includes('--check')) {
  if (world !== expected) {
    console.error(`${fileURLToPath(outputUrl)} has a stale portable ABI projection`)
    process.exitCode = 1
  }
  if (registration !== expectedRegistration) {
    console.error(`${fileURLToPath(registrationUrl)} has a stale portable ABI projection`)
    process.exitCode = 1
  }
} else {
  await writeFile(outputUrl, expected)
  await writeFile(registrationUrl, expectedRegistration)
}
