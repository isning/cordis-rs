import { Context } from 'cordis'

const deferred = () => {
  let resolve
  const promise = new Promise(r => { resolve = r })
  return { promise, resolve }
}

export async function run() {
  const root = new Context()
  const serialTrace = []
  const serialDispose = root.effect(function* () {
    yield () => serialTrace.push('one')
    yield () => serialTrace.push('two')
    yield () => serialTrace.push('three')
  }, 'serial-group')
  await serialDispose()
  await serialDispose()

  const concurrentTrace = []
  const releaseFirst = deferred()
  const releaseSecond = deferred()
  const fiber = await root.use((ctx) => {
    ctx.effect(() => async () => {
      concurrentTrace.push('first:start')
      await releaseFirst.promise
      concurrentTrace.push('first:finish')
    }, 'first')
    ctx.effect(() => async () => {
      concurrentTrace.push('second:start')
      await releaseSecond.promise
      concurrentTrace.push('second:finish')
    }, 'second')
  })
  const disposing = fiber.dispose()
  await Promise.resolve()
  const startTrace = [...concurrentTrace]
  releaseFirst.resolve()
  await Promise.resolve()
  releaseSecond.resolve()
  await disposing

  let invalid
  try {
    root.effect(() => 1)
  } catch (error) {
    invalid = { name: error.name, message: error.message }
  }

  const asyncIteratorTrace = []
  const asyncDispose = root.effect(async function* () {
    try {
      asyncIteratorTrace.push('start')
      yield () => asyncIteratorTrace.push('dispose:one')
      await new Promise(resolve => setTimeout(resolve, 0))
      yield () => asyncIteratorTrace.push('dispose:two')
    } finally {
      asyncIteratorTrace.push('finally')
    }
  })
  await asyncDispose
  await asyncDispose()

  await root.fiber.dispose()
  return { serialTrace, startTrace, concurrentTrace, invalid, asyncIteratorTrace }
}
