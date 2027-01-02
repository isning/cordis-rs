import {
  DisposableList,
  isBailed,
  isConstructor,
  isObject,
  joinPrototype,
  getPropertyDescriptor,
  withProps,
  composeError,
} from 'cordis'

export async function run() {
  const first = () => 'first'
  const second = () => 'second'
  const head = () => 'head'
  const list = new DisposableList()
  list.push(first)
  const removeSecond = list.push(second)
  list.unshift(head)
  const order = [...list].map(item => item())
  removeSecond()
  const afterRemove = [...list].map(item => item())
  const cleared = list.clear().map(item => item())

  const base = { base: true }
  const derived = Object.create(base, { own: { value: true, enumerable: true } })
  const joined = joinPrototype(derived, Function.prototype)
  const target = { value: 1 }
  const props = { extra: 2 }
  const mixed = withProps(target, props)

  let composed
  try {
    composeError(() => { throw new TypeError('composed') }, () => ['    at fixture (fixture.mjs:1:1)'])
  } catch (error) {
    composed = { name: error.name, message: error.message, hasFixtureFrame: error.stack.includes('fixture.mjs') }
  }

  return {
    isBailed: [null, false, undefined, 0, '', true].map(value => isBailed(value)),
    constructors: {
      ordinary: isConstructor(function Ordinary() {}),
      arrow: isConstructor(() => {}),
      generator: isConstructor(function* () {}),
    },
    objects: [null, 0, {}, () => {}].map(value => isObject(value)),
    disposableList: { order, afterRemove, cleared, length: list.length },
    joined: { own: joined.own, base: joined.base, callableBase: Function.prototype.isPrototypeOf(joined) },
    descriptor: getPropertyDescriptor(derived, 'base')?.value,
    withProps: { value: mixed.value, extra: mixed.extra },
    composed,
  }
}
