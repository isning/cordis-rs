import { Context } from 'cordis'

export const configs = Object.freeze({
  success: Object.freeze({ mode: 'success' }),
  syncFailure: Object.freeze({ mode: 'sync-failure' }),
  asyncFailure: Object.freeze({ mode: 'async-failure' }),
})

let generation = 0
const trace = []

function syncCleanup(label, current, failure = false) {
  return function disposer(...args) {
    trace.push(`${current}:${label}:cleanup:${args.length}:${this === undefined}`)
    if (failure) throw new Error(`${current}:${label}:cleanup-failed`)
  }
}

function asyncCleanup(label, current, failure = false) {
  return async function disposer(...args) {
    trace.push(`${current}:${label}:cleanup:start`)
    await Promise.resolve()
    trace.push(`${current}:${label}:cleanup:settled`)
    if (failure) throw new Error(`${current}:${label}:cleanup-failed`)
    trace.push(`${current}:${label}:cleanup:done:${args.length}:${this === undefined}`)
  }
}

function describeEffect(value) {
  return {
    callable: typeof value === 'function',
    promise: value instanceof Promise,
    thenable: typeof value?.then === 'function',
    metadata: value?.[Context.effect]?.label,
    children: value?.[Context.effect]?.children.length,
  }
}

function syncIterable(current) {
  return (function* () {
    trace.push(`${current}:sync:start`)
    try {
      yield syncCleanup('sync:first', current)
      trace.push(`${current}:sync:after-first`)
      yield syncCleanup('sync:second', current)
      trace.push(`${current}:sync:after-second`)
      return syncCleanup('sync:return', current)
    } finally {
      trace.push(`${current}:sync:finally`)
    }
  })()
}

function completedAsyncIterable(current) {
  return (async function* () {
    trace.push(`${current}:async-complete:start`)
    try {
      yield asyncCleanup('async-complete:first', current)
      trace.push(`${current}:async-complete:after-first`)
      await Promise.resolve()
      trace.push(`${current}:async-complete:after-await`)
      yield asyncCleanup('async-complete:second', current)
      trace.push(`${current}:async-complete:after-second`)
      return asyncCleanup('async-complete:return', current)
    } finally {
      trace.push(`${current}:async-complete:finally`)
    }
  })()
}

function cancellableAsyncIterable(current) {
  let step = 0
  let resolveFirst
  let releaseSecond
  const firstNext = new Promise((resolve) => { resolveFirst = resolve })
  const secondGate = new Promise((resolve) => { releaseSecond = resolve })
  const iterator = {
    [Symbol.asyncIterator]() {
      trace.push(`${current}:async-cancel:iterator`)
      return this
    },
    async next() {
      step += 1
      trace.push(`${current}:async-cancel:next-${step}:start`)
      await Promise.resolve()
      if (step === 1) {
        trace.push(`${current}:async-cancel:next-1:settled`)
        resolveFirst()
        return { done: false, value: asyncCleanup('async-cancel:first', current) }
      }
      if (step === 2) {
        trace.push(`${current}:async-cancel:next-2:wait`)
        await secondGate
        trace.push(`${current}:async-cancel:next-2:settled`)
        return { done: false, value: asyncCleanup('async-cancel:second', current) }
      }
      trace.push(`${current}:async-cancel:next-${step}:done`)
      return { done: true, value: undefined }
    },
    async return(...args) {
      trace.push(`${current}:async-cancel:return:start:${args.length}`)
      await Promise.resolve()
      trace.push(`${current}:async-cancel:return:settled`)
      return { done: true, value: undefined }
    },
  }
  return { iterator, firstNext, releaseSecond }
}

function failingSyncIterable(current) {
  let step = 0
  return {
    [Symbol.iterator]() {
      trace.push(`${current}:sync-failure:iterator`)
      return this
    },
    next() {
      step += 1
      trace.push(`${current}:sync-failure:next-${step}`)
      if (step === 1) {
        return { done: false, value: syncCleanup('sync-failure:first', current) }
      }
      throw new TypeError('controlled sync iterator failure')
    },
    return() {
      trace.push(`${current}:sync-failure:return`)
      return { done: true, value: undefined }
    },
  }
}

function failingAsyncIterable(current) {
  let step = 0
  return {
    [Symbol.asyncIterator]() {
      trace.push(`${current}:async-failure:iterator`)
      return this
    },
    async next() {
      step += 1
      trace.push(`${current}:async-failure:next-${step}:start`)
      await Promise.resolve()
      if (step === 1) {
        trace.push(`${current}:async-failure:next-1:settled`)
        return { done: false, value: asyncCleanup('async-failure:first', current) }
      }
      trace.push(`${current}:async-failure:next-2:reject`)
      throw new RangeError('controlled async iterator failure')
    },
    async return() {
      trace.push(`${current}:async-failure:return:start`)
      await Promise.resolve()
      trace.push(`${current}:async-failure:return:settled`)
      return { done: true, value: undefined }
    },
  }
}

export async function plugin(ctx, config) {
  const current = ++generation
  trace.push(`${current}:apply:start:${config.mode}`)

  if (config.mode === 'sync-failure') {
    ctx.effect(() => failingSyncIterable(current), 'sync-failure')
    throw new Error('unreachable sync failure tail')
  }

  if (config.mode === 'async-failure') {
    const failing = ctx.effect(() => failingAsyncIterable(current), 'async-failure')
    trace.push({ generation: current, failing: describeEffect(failing) })
    await failing
    throw new Error('unreachable async failure tail')
  }

  const sync = ctx.effect(() => syncIterable(current), 'sync-iterator')
  const completed = ctx.effect(() => completedAsyncIterable(current), 'async-complete')
  const cancellable = cancellableAsyncIterable(current)
  const cancelled = ctx.effect(() => cancellable.iterator, 'async-cancel')

  await cancellable.firstNext
  await Promise.resolve()
  const cancellation = cancelled()
  const repeatedCancellation = cancelled()
  cancellable.releaseSecond()
  await cancellation
  await completed

  trace.push({
    generation: current,
    effects: {
      sync: describeEffect(sync),
      completed: describeEffect(completed),
      cancelled: describeEffect(cancelled),
    },
    repeatedCancellation,
  })
  trace.push(`${current}:apply:ready`)
  return asyncCleanup('apply', current)
}

export function snapshot() {
  return JSON.parse(JSON.stringify(trace))
}
