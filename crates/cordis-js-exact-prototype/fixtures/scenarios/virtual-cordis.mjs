import * as staticNamespace from 'cordis'
import { Context, symbols } from 'cordis'

export async function run() {
  const order = ['static-import']
  const first = await import('cordis')
  order.push('dynamic-import-1')
  const second = await import('cordis')
  order.push('dynamic-import-2')
  const root = new Context()
  const result = {
    namespaceIdentity: staticNamespace === first && first === second,
    namespacePrototypeNull: Object.getPrototypeOf(first) === null,
    namespaceTag: first[Symbol.toStringTag],
    contextIdentity: Context === first.Context && first.Context === second.Context,
    symbolsIdentity: symbols === first.symbols && first.symbols === second.symbols,
    admittedSymbols:
      symbols.root === Symbol.for('cordis.root') &&
      symbols.effect === Symbol.for('cordis.effect'),
    rustProjectedRoot: Context.is(root) && root[Context.root] === root,
    order,
  }
  await root.fiber.dispose()
  return result
}

export async function runFailure() {
  await import('cordis')
  throw new TypeError('controlled virtual cordis failure')
}
