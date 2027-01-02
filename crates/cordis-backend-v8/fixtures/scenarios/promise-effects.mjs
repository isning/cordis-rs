import { Context } from 'cordis'

export const configs = Object.freeze({
  success: Object.freeze({ mode: 'success' }),
  throw: Object.freeze({ mode: 'throw' }),
  reject: Object.freeze({ mode: 'reject' }),
})

let generation = 0
const trace = []

function describeEffect(value) {
  return {
    callable: typeof value === 'function',
    promise: value instanceof Promise,
    thenable: typeof value?.then === 'function',
    metadata: value?.[Context.effect]?.label,
  }
}

function cleanup(label, current, failure) {
  return async function disposer(...args) {
    trace.push(`${current}:${label}:start`)
    await Promise.resolve()
    trace.push(`${current}:${label}:settled`)
    if (failure) throw new Error(`${current}:${label}:failed`)
    trace.push(`${current}:${label}:done:${args.length}:${this === undefined}`)
  }
}

export const plugin = {
  plugin(ctx, config) {
    const current = ++generation
    trace.push(`${current}:apply:start:${config.mode}`)

    const first = ctx.effect(() => cleanup('first', current), 'first')
    const manual = ctx.effect(() => function manualCleanup(...args) {
      trace.push(`${current}:manual:done:${args.length}:${this === undefined}`)
    }, 'manual')
    const manualResult = manual()
    const manualAgain = manual()
    const failing = ctx.effect(() => cleanup('failing', current, true), 'failing')
    const promised = ctx.effect(() => {
      trace.push(`${current}:promised:acquire`)
      return Promise.resolve().then(() => {
        trace.push(`${current}:promised:acquired`)
        return cleanup('promised', current)
      })
    }, 'promised')
    const provided = ctx.provide('t046Probe', Object.freeze({ current }))
    const transient = ctx.provide('t046Transient', Object.freeze({ current }))
    const transientResult = transient()

    trace.push({
      generation: current,
      effects: {
        first: describeEffect(first),
        manual: describeEffect(manual),
        failing: describeEffect(failing),
        promised: describeEffect(promised),
        provided: describeEffect(provided),
      },
      manualReturn: manualResult,
      manualAgain,
      provideDisposerPromise: transientResult instanceof Promise,
    })

    if (config.mode === 'throw') {
      trace.push(`${current}:apply:throw`)
      throw new TypeError('controlled apply throw')
    }
    if (config.mode === 'reject') {
      trace.push(`${current}:apply:pending-reject`)
      return Promise.resolve().then(() => {
        trace.push(`${current}:apply:reject`)
        throw new RangeError('controlled apply rejection')
      })
    }

    const disposer = cleanup('apply', current)
    if (current === 1) {
      trace.push(`${current}:apply:return-disposer`)
      return disposer
    }
    trace.push(`${current}:apply:return-promise`)
    return Promise.resolve().then(() => {
      trace.push(`${current}:apply:promise-settled`)
      return disposer
    })
  },
}.plugin

export function snapshot() {
  return JSON.parse(JSON.stringify(trace))
}
