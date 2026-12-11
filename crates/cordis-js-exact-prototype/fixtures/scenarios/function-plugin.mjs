import { Context } from 'cordis'

export const successConfig = Object.freeze({
  mode: 'success',
  token: Object.freeze({ label: 'shared-config-token' }),
})

export const failureConfig = Object.freeze({
  mode: 'failure',
  token: Object.freeze({ label: 'failed-config-token' }),
})

let generation = 0
const order = []
const checkpoints = []

function state(phase, current, observations) {
  return {
    kind: phase,
    generation: current,
    observations,
    order: [...order],
  }
}

const functionPlugin = {
  functionPlugin(...args) {
    const [ctx, config] = args
    const current = ++generation
    const observations = {
      argumentCount: args.length,
      receiverUndefined: this === undefined,
      contextIdentity: Context.is(ctx),
      rootIdentity:
        Context.is(ctx[Context.root]) &&
        ctx[Context.root] !== ctx &&
        ctx[Context.root][Context.root] === ctx[Context.root],
      fiberContextIdentity: ctx.fiber.ctx === ctx,
      fiberName: ctx.fiber.name,
      fiberState: ctx.fiber.state,
      configIdentity: config === (config.mode === 'success' ? successConfig : failureConfig),
      configTokenIdentity:
        config.token === (config.mode === 'success' ? successConfig.token : failureConfig.token),
      configMode: config.mode,
    }

    order.push(`apply:${current}:start`)
    if (config.mode === 'failure') {
      return Promise.resolve().then(() => {
        order.push(`apply:${current}:reject`)
        checkpoints.push(state('failure', current, observations))
        throw new TypeError('controlled function plugin failure')
      })
    }

    const cleanup = async function functionPluginCleanup(...cleanupArgs) {
      const cleanupCall = {
        argumentCount: cleanupArgs.length,
        receiverUndefined: this === undefined,
      }
      order.push(`cleanup:${current}:start`)
      await Promise.resolve()
      order.push(`cleanup:${current}:settled`)
      checkpoints.push({ ...state('dispose', current, observations), cleanup: cleanupCall })
    }
    if (current === 1) {
      order.push(`apply:${current}:sync`)
      checkpoints.push(state('activate', current, observations))
      return cleanup
    }
    order.push(`apply:${current}:pending`)
    return Promise.resolve().then(() => {
      order.push(`apply:${current}:settled`)
      checkpoints.push(state('activate', current, observations))
      return cleanup
    })
  },
}.functionPlugin

export default functionPlugin

export function takeCheckpoint() {
  return checkpoints.shift()
}

export function allCheckpoints() {
  return [...checkpoints]
}
