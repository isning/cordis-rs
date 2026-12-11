import { Context } from 'cordis'

const trace = []
let generation = 0

function cleanup(label, fail = false) {
  return async function disposer() {
    trace.push(`${label}:cleanup:start`)
    await Promise.resolve()
    trace.push(`${label}:cleanup:settled`)
    if (fail) throw new Error(`${label}:cleanup-failed`)
    trace.push(`${label}:cleanup:done`)
  }
}

function effectFor(shape, label, fail) {
  if (shape === 'function') return cleanup(label, fail)
  if (shape === 'promise') return Promise.resolve().then(() => cleanup(label, fail))
  if (shape === 'sync-iterator') {
    return (function* () {
      trace.push(`${label}:iterator:start`)
      yield cleanup(`${label}:first`)
      trace.push(`${label}:iterator:middle`)
      return cleanup(`${label}:last`, fail)
    })()
  }
  return (async function* () {
    trace.push(`${label}:iterator:start`)
    yield cleanup(`${label}:first`)
    await Promise.resolve()
    trace.push(`${label}:iterator:middle`)
    return cleanup(`${label}:last`, fail)
  })()
}

function source(ctx, config) {
  const current = ++generation
  const label = `${config.operation}:${config.shape}:${current}`
  trace.push(`${label}:apply`)
  ctx.effect(() => effectFor(config.shape, label, config.failCleanup), label)
}

function replacement(_ctx, config) {
  const current = ++generation
  trace.push(`${config.operation}:${config.shape}:${current}:replacement-apply`)
}

let nested

function parent(ctx, config) {
  trace.push(`parent-dispose:${config.shape}:parent:apply`)
  nested = ctx.use(source, Object.freeze({
    shape: config.shape,
    operation: 'parent-dispose',
    failCleanup: false,
  }))
}

async function rejection(task) {
  try {
    await task
    return null
  } catch (error) {
    return { name: error.name, message: error.message }
  }
}

export async function run(hostContext) {
  trace.length = 0
  generation = 0
  const outcomes = []
  const shapes = ['function', 'promise', 'sync-iterator', 'async-iterator']
  const operations = ['update', 'restart', 'replace', 'dispose']
  const roots = []

  for (const shape of shapes) {
    for (const operation of operations) {
      const root = new Context()
      roots.push(root)
      const initial = Object.freeze({ shape, operation, failCleanup: operation === 'replace' })
      const wrapper = root.use(source, initial)
      const fiber = Object.getPrototypeOf(wrapper)
      await wrapper
      const uid = fiber.uid
      let error = null
      if (operation === 'update') {
        error = await rejection(fiber.update(Object.freeze({ ...initial, failCleanup: false })))
      } else if (operation === 'restart') {
        error = await rejection(fiber.restart())
      } else if (operation === 'replace') {
        const replaced = root.registry.replace(source, replacement)
        error = await rejection(Promise.all(replaced.map(item => item.await())))
      } else {
        error = await rejection(fiber.dispose())
      }
      outcomes.push({
        shape,
        operation,
        error,
        uidStable: operation === 'dispose' ? fiber.uid === null : fiber.uid === uid,
        state: fiber.state,
      })
      if (fiber.uid !== null) await fiber.dispose()
    }
  }

  for (const shape of shapes) {
    const root = new Context()
    roots.push(root)
    nested = null
    const wrapper = root.use(parent, Object.freeze({ shape }))
    const fiber = Object.getPrototypeOf(wrapper)
    await wrapper
    await nested
    const nestedFiber = Object.getPrototypeOf(nested)
    const error = await rejection(fiber.dispose())
    outcomes.push({
      shape,
      operation: 'parent-dispose',
      error,
      uidStable: fiber.uid === null && nestedFiber.uid === null,
      state: fiber.state,
      nestedState: nestedFiber.state,
    })
  }

  // The injected Context belongs to the Rust-owned Fiber. Its cleanup report
  // is observed by the Rust test after both concurrent children reject.
  if (hostContext) {
    let started = 0
    let release
    const allStarted = new Promise(resolve => { release = resolve })
    function failingChild(label) {
      return async () => {
        if (++started === 2) release()
        await allStarted
        throw new Error(label)
      }
    }
    hostContext.effect(() => failingChild('concurrent-child-first'))
    hostContext.effect(() => failingChild('concurrent-child-last'))
  }

  return {
    trace: JSON.parse(JSON.stringify(trace)),
    outcomes,
    terminal: { registrySizes: roots.map(root => root.registry.size) },
  }
}
