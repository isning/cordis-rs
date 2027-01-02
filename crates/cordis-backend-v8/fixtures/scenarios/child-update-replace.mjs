import { Context } from 'cordis'

const order = []
const sourceContexts = []
const targetContexts = []
let failRestart = false

function source(ctx, config) {
  sourceContexts.push(ctx)
  order.push(`apply:source:${config.id}`)
  if (failRestart || config.fail) throw new Error(`source failed: ${config.id}`)
}

function target(ctx, config) {
  targetContexts.push(ctx)
  order.push(`apply:target:${config.id}`)
}

function broken(_ctx, config) {
  order.push(`apply:broken:${config.id}`)
  throw new Error(`replacement failed: ${config.id}`)
}

function recovered(ctx, config) {
  targetContexts.push(ctx)
  order.push(`apply:recovered:${config.id}`)
}

function emptySource(_ctx, config) {
  order.push(`apply:empty-source:${config.id}`)
}

function emptyTarget(_ctx, config) {
  order.push(`apply:empty-target:${config.id}`)
}

async function rejection(task) {
  try {
    await task
    return null
  } catch (error) {
    return { name: error.name, message: error.message }
  }
}

function thrown(callback) {
  try {
    callback()
    return null
  } catch (error) {
    return { name: error.name, message: error.message }
  }
}

export async function run(root = new Context()) {
  order.length = 0
  sourceContexts.length = 0
  targetContexts.length = 0
  failRestart = false

  const targetConfig = Object.freeze({ id: 'target-existing' })
  const sourceConfig = Object.freeze({ id: 'source-initial' })
  const targetWrapper = root.use(target, targetConfig)
  const sourceWrapper = root.use(source, sourceConfig)
  const targetFiber = Object.getPrototypeOf(targetWrapper)
  const sourceFiber = Object.getPrototypeOf(sourceWrapper)
  await Promise.all([targetWrapper, sourceWrapper])

  const targetRuntime = root.registry.get(target)
  const sourceRuntime = root.registry.get(source)
  const sourceUid = sourceFiber.uid
  const sourceContext = sourceFiber.ctx
  const initial = {
    registrySize: root.registry.size,
    sourceUid,
    sourceState: sourceFiber.state,
    sourceContextIdentity: sourceContexts[0] === sourceContext,
    sourceRuntimeIdentity: [...sourceRuntime.fibers][0] === sourceFiber,
    targetRuntimeIdentity: [...targetRuntime.fibers][0] === targetFiber,
  }

  await sourceFiber.restart()
  const restarted = {
    sameFiber: Object.getPrototypeOf(sourceWrapper) === sourceFiber,
    sameUid: sourceFiber.uid === sourceUid,
    sameContext: sourceFiber.ctx === sourceContext && sourceContexts.at(-1) === sourceContext,
    sameRuntime: root.registry.get(source) === sourceRuntime,
    state: sourceFiber.state,
    configExact: sourceFiber.config === sourceConfig,
  }

  failRestart = true
  const restartFailure = await rejection(sourceFiber.restart())
  failRestart = false
  const failedRestart = {
    error: restartFailure,
    sameUid: sourceFiber.uid === sourceUid,
    sameRuntime: root.registry.get(source) === sourceRuntime,
    state: sourceFiber.state,
  }
  const restartApplyCount = order.filter(item => item === 'apply:source:source-initial').length
  const repeatedRestartFailure = await rejection(sourceFiber.restart())
  const failedRestartAgain = {
    error: repeatedRestartFailure,
    didNotReapply:
      order.filter(item => item === 'apply:source:source-initial').length === restartApplyCount,
    sameUid: sourceFiber.uid === sourceUid,
    state: sourceFiber.state,
  }
  await sourceFiber.update(sourceConfig)

  const updatedConfig = Object.freeze({ id: 'source-updated' })
  const updateResult = sourceFiber.update(updatedConfig)
  const updateThenable = !!updateResult && typeof updateResult.then === 'function'
  await updateResult
  const updated = {
    updateThenable,
    sameFiber: Object.getPrototypeOf(sourceWrapper) === sourceFiber,
    sameUid: sourceFiber.uid === sourceUid,
    sameContext: sourceFiber.ctx === sourceContext && sourceContexts.at(-1) === sourceContext,
    sameRuntime: root.registry.get(source) === sourceRuntime,
    configExact: sourceFiber.config === updatedConfig,
    state: sourceFiber.state,
  }

  const failedConfig = Object.freeze({ id: 'source-update-fail', fail: true })
  const updateFailure = await rejection(sourceFiber.update(failedConfig))
  const failedUpdate = {
    error: updateFailure,
    configExact: sourceFiber.config === failedConfig,
    sameUid: sourceFiber.uid === sourceUid,
    state: sourceFiber.state,
  }
  const recoveredConfig = Object.freeze({ id: 'source-recovered' })
  await sourceFiber.update(recoveredConfig)

  const supersededConfig = Object.freeze({ id: 'source-superseded' })
  const latestConfig = Object.freeze({ id: 'source-latest' })
  const concurrentFirst = sourceFiber.update(supersededConfig)
  const concurrentSecond = sourceFiber.update(latestConfig)
  await Promise.all([concurrentFirst, concurrentSecond])
  const concurrentUpdate = {
    configExact: sourceFiber.config === latestConfig,
    state: sourceFiber.state,
    skippedSuperseded: !order.includes('apply:source:source-superseded'),
    appliedLatest: order.at(-1) === 'apply:source:source-latest',
  }

  const replaced = root.registry.replace(source, target)
  const replacementImmediate = {
    returnedIdentity: replaced.length === 1 && replaced[0] === sourceFiber,
    sourceAlias: root.registry.get(source) === targetRuntime,
    sourceRuntimeEmpty: sourceRuntime.fibers.length === 0,
    targetOrder: (() => {
      const fibers = [...targetRuntime.fibers]
      return fibers.length === 2 && fibers[0] === targetFiber && fibers[1] === sourceFiber
    })(),
  }
  await Promise.all(replaced.map(fiber => fiber.await()))
  const replacementSettled = {
    sameFiber: Object.getPrototypeOf(sourceWrapper) === sourceFiber,
    sameUid: sourceFiber.uid === sourceUid,
    sameContext: sourceFiber.ctx === sourceContext && targetContexts.at(-1) === sourceContext,
    runtimeIdentity: sourceFiber.runtime === targetRuntime,
    configExact: sourceFiber.config === latestConfig,
    state: sourceFiber.state,
    registrySize: root.registry.size,
  }


  const forwardedConfig = Object.freeze({ id: 'source-forwarded' })
  const forwardedWrapper = root.use(source, forwardedConfig)
  const forwardedFiber = Object.getPrototypeOf(forwardedWrapper)
  await forwardedWrapper
  const otherRoot = new Context()
  const isolatedConfig = Object.freeze({ id: 'other-runtime-source' })
  const isolatedWrapper = otherRoot.use(source, isolatedConfig)
  const isolatedFiber = Object.getPrototypeOf(isolatedWrapper)
  await isolatedWrapper
  const forwarding = {
    futureUseRunsTarget: order.includes('apply:target:source-forwarded'),
    forwardedRuntime: forwardedFiber.runtime === targetRuntime,
    targetOrder: (() => {
      const fibers = [...targetRuntime.fibers]
      return fibers.length === 3
        && fibers[0] === targetFiber
        && fibers[1] === sourceFiber
        && fibers[2] === forwardedFiber
    })(),
    otherRuntimeRunsSource: order.at(-1) === 'apply:source:other-runtime-source',
    otherRuntimeIsolated: otherRoot.registry.get(source) !== root.registry.get(source),
  }

  const emptyReplacement = root.registry.replace(emptySource, emptyTarget)
  const emptyConfig = Object.freeze({ id: 'empty-forwarded' })
  const emptyWrapper = root.use(emptySource, emptyConfig)
  const emptyFiber = Object.getPrototypeOf(emptyWrapper)
  await emptyWrapper
  const emptySourceForwarding = {
    replaceReturnsEmpty: emptyReplacement.length === 0,
    futureUseRunsTarget: order.at(-1) === 'apply:empty-target:empty-forwarded',
    runtimeIdentity: emptyFiber.runtime === root.registry.get(emptyTarget),
    sourceAlias: root.registry.get(emptySource) === root.registry.get(emptyTarget),
  }

  const brokenFibers = root.registry.replace(target, broken)
  const brokenRuntime = root.registry.get(broken)
  const brokenResults = await Promise.all(brokenFibers.map(fiber => rejection(fiber.await())))
  const failedReplacement = {
    returnedOrder:
      brokenFibers.length === 3 &&
      brokenFibers[0] === targetFiber &&
      brokenFibers[1] === sourceFiber &&
      brokenFibers[2] === forwardedFiber,
    runtimeOrder: (() => {
      const fibers = [...brokenRuntime.fibers]
      return fibers.length === 3
        && fibers[0] === targetFiber
        && fibers[1] === sourceFiber
        && fibers[2] === forwardedFiber
    })(),
    errors: brokenResults,
    states: brokenFibers.map(fiber => fiber.state),
    sourceUidStable: sourceFiber.uid === sourceUid,
  }

  const recoveredFibers = root.registry.replace(broken, recovered)
  await Promise.all(recoveredFibers.map(fiber => fiber.await()))
  const recoveredRuntime = root.registry.get(recovered)
  const recoveredReplacement = {
    returnedOrder:
      recoveredFibers.length === 3 &&
      recoveredFibers[0] === targetFiber &&
      recoveredFibers[1] === sourceFiber &&
      recoveredFibers[2] === forwardedFiber,
    runtimeOrder: (() => {
      const fibers = [...recoveredRuntime.fibers]
      return fibers.length === 3
        && fibers[0] === targetFiber
        && fibers[1] === sourceFiber
        && fibers[2] === forwardedFiber
    })(),
    sourceAlias: root.registry.get(source) === recoveredRuntime,
    targetAlias: root.registry.get(target) === recoveredRuntime,
    states: recoveredFibers.map(fiber => fiber.state),
    sourceUidStable: sourceFiber.uid === sourceUid,
  }


  const switchedFibers = root.registry.replace(recovered, source)
  await Promise.all(switchedFibers.map(fiber => fiber.await()))
  const switchedRuntime = root.registry.get(source)
  const switchedBack = {
    returnedOrder:
      switchedFibers.length === 3 &&
      switchedFibers[0] === targetFiber &&
      switchedFibers[1] === sourceFiber &&
      switchedFibers[2] === forwardedFiber,
    sourceOwnRuntime: switchedRuntime === sourceFiber.runtime,
    aliasesResolveWithoutCycle:
      root.registry.get(target) === switchedRuntime &&
      root.registry.get(broken) === switchedRuntime &&
      root.registry.get(recovered) === switchedRuntime,
    states: switchedFibers.map(fiber => fiber.state),
  }

  await Promise.all([
    targetFiber.dispose(),
    sourceFiber.dispose(),
    forwardedFiber.dispose(),
    isolatedFiber.dispose(),
    emptyFiber.dispose(),
  ])
  const postCleanupConfig = Object.freeze({ id: 'post-cleanup-forwarded' })
  const postCleanupWrapper = root.use(target, postCleanupConfig)
  const postCleanupFiber = Object.getPrototypeOf(postCleanupWrapper)
  await postCleanupWrapper
  const postCleanupForwarding = {
    runsCurrentSource: order.at(-1) === 'apply:source:post-cleanup-forwarded',
    sourceAlias: root.registry.get(target) === root.registry.get(source),
    runtimeIdentity: postCleanupFiber.runtime === root.registry.get(source),
  }
  await postCleanupFiber.dispose()
  const terminal = {
    states: [
      targetFiber.state,
      sourceFiber.state,
      forwardedFiber.state,
      isolatedFiber.state,
      emptyFiber.state,
    ],
    uids: [
      targetFiber.uid,
      sourceFiber.uid,
      forwardedFiber.uid,
      isolatedFiber.uid,
      emptyFiber.uid,
    ],
    registrySize: root.registry.size,
    runtimeFibers: recoveredRuntime.fibers.length,
    restartError: await rejection(sourceFiber.restart()),
    updateError: thrown(() => sourceFiber.update({ id: 'after-dispose' })),
  }

  return {
    initial,
    restarted,
    failedRestart,
    failedRestartAgain,
    updated,
    failedUpdate,
    concurrentUpdate,
    replacementImmediate,
    replacementSettled,
    forwarding,
    emptySourceForwarding,
    failedReplacement,
    recoveredReplacement,
    switchedBack,
    postCleanupForwarding,
    terminal,
    order: [...order],
  }
}
