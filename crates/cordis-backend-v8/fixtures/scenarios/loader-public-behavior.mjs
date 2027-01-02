import {
  EntryValidationError, GlobalRealm, LocalRealm, ModuleNotFoundError, Realm,
  evaluate, formatIssue, formatIssues, formatLocation, interpolate, isJsExpr,
  relocate, swap, validateOptions,
} from '@cordisjs/loader'

function describeError(error, constructor) {
  return {
    name: error.name, message: error.message,
    instance: error instanceof constructor, error: error instanceof Error,
    typeError: error instanceof TypeError,
    stackHead: String(error.stack).split('\n')[0],
  }
}

export async function run() {
  const expression = { __jsExpr: 'value + 1' }
  const interpolatedSource = { expression, array: [expression, null, 'plain'] }
  interpolatedSource[Symbol.for('hidden')] = expression
  Object.defineProperty(interpolatedSource, 'nonEnumerable', { value: expression })
  let tracedError
  const locateCalls = []
  try {
    evaluate({}, 'missing.value', {
      label: 'fixture expression',
      locate(expr, offset) {
        locateCalls.push([expr, offset])
        return { filename: 'entry.yml', line: 7, column: offset + 2 }
      },
      getOuterStack() { return ['    at outer (entry.yml:20:1)'] },
    })
  } catch (error) {
    tracedError = {
      name: error.name,
      hasLabel: error.stack.includes('fixture expression (entry.yml:7:'),
      hasOuter: error.stack.includes('at outer (entry.yml:20:1)'),
      leakedWrapper: error.stack.includes('<cordis:evaluate>'),
      locateCalls,
    }
  }
  const symbol = Symbol.for('r5.loader.swap')
  const target = { removed: true }
  Object.defineProperty(target, 'fixed', { value: 1, enumerable: false, writable: false })
  swap(target, { visible: 2, [symbol]: 3 })

  const global = new GlobalRealm('shared')
  const transientA = global.access('service')
  const transientB = global.access('service')
  const stored = global.access('service', true)
  const storedAgain = global.access('service')
  const beforeDelete = global.size
  global.delete('service')
  const local = new LocalRealm({ options: { id: 'entry' } })
  const base = new Realm()
  const issues = [
    { message: 'bad value', path: ['config', 0] },
    { message: 'missing name', path: [] },
  ]
  const validation = new EntryValidationError(issues)
  const missing = new ModuleNotFoundError('pkg', 'cannot find pkg')
  const relocated = new RangeError('old')
  relocate(relocated, 'new message', ['    at fixture:1:2'])

  return {
    evaluated: evaluate({ value: 6 }, 'value * 3'),
    tracedError,
    interpolated: interpolate({ value: 6 }, interpolatedSource),
    jsExpr: [isJsExpr(expression), isJsExpr({ __jsExpr: 1 }), isJsExpr(null)],
    swapped: {
      keys: Reflect.ownKeys(target).map(String), visible: target.visible,
      symbol: target[symbol], fixed: Object.hasOwn(target, 'fixed'),
      descriptor: Object.getOwnPropertyDescriptor(target, 'visible'),
    },
    realms: {
      globalLabel: global.label, globalSuffix: global.suffix,
      transientIdentity: transientA === transientB, storedIdentity: stored === storedAgain,
      descriptions: [transientA.description, stored.description, local.access('x', true).description, base.access('x', true).description],
      beforeDelete, afterDelete: global.size, localSuffix: local.suffix,
      baseSuffix: base.suffix ?? null,
    },
    formatting: {
      location: formatLocation({ filename: 'entry.yml', line: 2, column: 4 }),
      plainIssue: formatIssue('bad'),
      locatedIssue: formatIssue('bad', { filename: 'entry.yml', line: 2, column: 4 }, 'config.0'),
      issues: formatIssues('invalid', issues, path => path.length ? { filename: 'entry.yml', line: 3, column: 5 } : undefined),
    },
    validation: { ...describeError(validation, EntryValidationError), issuesIdentity: validation.issues === issues },
    missing: { ...describeError(missing, ModuleNotFoundError), specifier: missing.specifier, code: missing.code },
    relocated: { name: relocated.name, message: relocated.message, stack: relocated.stack },
    optionIssues: {
      primitive: validateOptions(1, '/'),
      shallow: validateOptions({ id: 'a/b', name: 1, inject: ['ok', 2], isolate: { a: false } }, '/'),
      deep: validateOptions({ name: 'group', group: true, config: [{ id: 'x' }] }, '/', true),
      valid: validateOptions({ id: 'x', name: 'ok', disabled: { __jsExpr: 'flag' }, isolate: { a: true, b: 'realm' } }, '/'),
    },
  }
}
