import { installTimerOwnership } from './bun_timer_ownership.mjs'
import { CFunction, CString, JSCallback, ptr } from 'bun:ffi'
import { pathToFileURL } from 'node:url'
import { join } from 'node:path'
import { findProfilePackageDir } from './dsh_package_service.mjs'
import { bindBunDshOccurrence, releaseBunDshOccurrence, settleBunDshComposition } from './bun_dsh_loader.mjs'
import { registerNodeTypeStripper } from './bun_node_types.mjs'
import { activateBunPackage, inspectBunPackage } from './bun_package_activation.mjs'
import { registerCordisHostModules } from './bun_host_modules.mjs'
import { childProjectionOps, effectProjectionOps, eventProjectionOps, fiberProjectionOps, loadCordisFacade, serviceProjectionOps } from './bridge_bun.mjs'

const floatScratch = new DataView(new ArrayBuffer(8))

function encodePortablePacket(packet) {
  let hasFloat = false
  const nodes = packet.nodes
  for (let i = 0; i < nodes.length; i++) {
    const node = nodes[i]
    if (node.kind === 'float64' && typeof node.value === 'number') {
      hasFloat = true
      break
    }
  }
  if (!hasFloat) return packet
  return {
    root: packet.root,
    nodes: nodes.map(node => {
      if (node.kind !== 'float64' || typeof node.value !== 'number') return node
      floatScratch.setFloat64(0, node.value)
      return { kind: 'float64Bits', value: [floatScratch.getUint32(0), floatScratch.getUint32(4)] }
    }),
  }
}

function decodePortablePacket(packet) {
  let hasBits = false
  const nodes = packet.nodes
  for (let i = 0; i < nodes.length; i++) {
    if (nodes[i].kind === 'float64Bits') {
      hasBits = true
      break
    }
  }
  if (!hasBits) return packet
  return {
    root: packet.root,
    nodes: nodes.map(node => {
      if (node.kind !== 'float64Bits') return node
      floatScratch.setUint32(0, node.value[0])
      floatScratch.setUint32(4, node.value[1])
      return { kind: 'float64', value: floatScratch.getFloat64(0) }
    }),
  }
}

async function installFacade(nativeOps, timers) {
  let createContext
  const dispatchers = new Map()
  const register = name => callback => {
    if (dispatchers.has(name)) throw new Error(`duplicate Bun host dispatcher: ${name}`)
    dispatchers.set(name, callback)
  }
  const facade = await loadCordisFacade({
    ...nativeOps,
    op_host_facade_loaded() {},
    op_record_trace() {},
    op_child_projection_resources() {},
    op_context_portable_provider_dispatcher_set: register('provider'),
    op_context_portable_event_dispatcher_set: register('event'),
    op_host_pending_child_retirement_set: register('retirement'),
    op_host_context_factory_set(callback) { createContext = callback },
  }, timers)
  if (!createContext) throw new Error('Cordis facade did not register its Context factory')
  registerCordisHostModules(facade)
  return { createContext, facade, dispatchers }
}

export async function startBunWorker(workerData, port, probe) {
  const runtimeId = workerData.runtimeId >>> 0
  const register = new CFunction({ ptr: workerData.register, args: ['u32'], returns: 'i32' })
  if (register(runtimeId) !== 0) throw new Error('cannot bind Bun Worker authority')
  const read = new CFunction({ ptr: workerData.read, args: ['i32'], returns: 'ptr' })
  const release = new CFunction({ ptr: workerData.release, args: ['ptr'], returns: 'void' })
  const validate = new CFunction({ ptr: workerData.validateGeneration, args: ['i32'], returns: 'i32' })
  const readState = new CFunction({ ptr: workerData.readFiberState, args: ['i32'], returns: 'i32' })
  const timers = installTimerOwnership(validate)
  const projections = fiberProjectionOps(read, release, validate, readState, ptr => JSON.parse(new CString(ptr)))
  const lookupService = new CFunction({ ptr: workerData.lookupService, args: ['i32', 'ptr', 'u8'], returns: 'u64' })
  const provideService = new CFunction({ ptr: workerData.provideService, args: ['i32', 'ptr', 'u32'], returns: 'u8' })
  const setService = new CFunction({ ptr: workerData.setService, args: ['i32', 'ptr', 'u32'], returns: 'u8' })
  const encodeName = name => {
    if (name.includes('\0')) throw new TypeError('invalid host operation key')
    return Buffer.from(name + '\0')
  }
  const configureManaged = new CFunction({ ptr: workerData.configureManagedReply, args: ['ptr'], returns: 'i32' })
  const detachManaged = new CFunction({ ptr: workerData.detachManagedReply, args: [], returns: 'void' })
  const updateManaged = new CFunction({ ptr: workerData.updateManaged, args: ['i32', 'ptr'], returns: 'i32' })
  const managedUpdates = new Map()
  let nextManagedUpdate = 0
  const managedReply = new JSCallback((id, status) => {
    const resolve = managedUpdates.get(id)
    managedUpdates.delete(id)
    resolve?.(status === 1)
  }, { args: ['i32', 'i32'], returns: 'void', threadsafe: true })
  if (!configureManaged(managedReply.ptr)) {
    managedReply.close()
    throw new Error('cannot initialize managed Loader replies')
  }
  async function updateManagedConfig(occurrence, config) {
    if (nextManagedUpdate === 0x7fffffff) throw new RangeError('managed Loader request IDs exhausted')
    const id = ++nextManagedUpdate
    const data = encodeName(JSON.stringify([occurrence, config ?? null]))
    const claim = Promise.withResolvers()
    managedUpdates.set(id, claim.resolve)
    if (!updateManaged(id, data)) {
      managedUpdates.delete(id)
      throw new Error('managed Loader update was not admitted')
    }
    if (!await claim.promise) throw new Error('managed Loader update failed')
  }
  const resolvePortable = new CFunction({ ptr: workerData.resolvePortable, args: ['i32', 'ptr'], returns: 'ptr' })
  const invokePortable = new CFunction({ ptr: workerData.invokePortable, args: ['i32', 'u32', 'ptr'], returns: 'i32' })
  const configurePortable = new CFunction({ ptr: workerData.configurePortableReply, args: ['ptr'], returns: 'void' })
  const detachPortable = new CFunction({ ptr: workerData.detachPortableReply, args: [], returns: 'void' })
  const takePortable = new CFunction({ ptr: workerData.takePortableReply, args: ['i32'], returns: 'ptr' })
  const retirePortable = new CFunction({ ptr: workerData.retirePortableReferences, args: ['i32'], returns: 'void' })
  const portableInvocations = new Map()
  let nextPortable = 0
  function readPortableResult(pointer) {
    if (!pointer) throw new TypeError('invalid or stale Bun portable Service operation')
    try {
      return JSON.parse(new CString(pointer))
    } finally {
      release(pointer)
    }
  }
  const portableReply = new JSCallback(id => {
    const claim = portableInvocations.get(id)
    portableInvocations.delete(id)
    try {
      const value = readPortableResult(takePortable(id))
      if (value.packet !== undefined) value.packet = decodePortablePacket(value.packet)
      claim?.resolve(value)
    } catch (error) {
      claim?.reject(error)
    }
  }, { args: ['i32'], returns: 'void', threadsafe: true })
  configurePortable(portableReply.ptr)
  const providePortable = new CFunction({ ptr: workerData.providePortable, args: ['i32', 'i32', 'ptr'], returns: 'ptr' })
  const takeProviderCall = new CFunction({ ptr: workerData.takePortableProviderCall, args: ['i32'], returns: 'ptr' })
  const finishProviderCall = new CFunction({ ptr: workerData.finishPortableProviderCall, args: ['i32', 'ptr'], returns: 'void' })
  const configureProvider = new CFunction({ ptr: workerData.configurePortableProvider, args: ['ptr'], returns: 'void' })
  const portableProviders = new Map()
  const portableProvidersByHandle = new Map()
  let nextProvider = 0
  function setPortableProvider(provider, record) {
    portableProviders.set(provider, record)
    let bucket = portableProvidersByHandle.get(record.handle)
    if (!bucket) {
      bucket = new Set()
      portableProvidersByHandle.set(record.handle, bucket)
    }
    bucket.add(provider)
  }
  function deletePortableProvider(provider) {
    const record = portableProviders.get(provider)
    if (!record) return
    portableProviders.delete(provider)
    const bucket = portableProvidersByHandle.get(record.handle)
    if (bucket) {
      bucket.delete(provider)
      if (bucket.size === 0) portableProvidersByHandle.delete(record.handle)
    }
  }
  const claims = Object.freeze({
    owners: Object.freeze([]), borrows: Object.freeze([]),
    senders: Object.freeze([]), receivers: Object.freeze([]),
  })
  const callPortableNext = new CFunction({ ptr: workerData.callPortableNext, args: ['i32', 'i32', 'ptr'], returns: 'i32' })
  let claimedProviderCall
  const invokeWithClaims = new CFunction({ ptr: workerData.invokeWithClaims, args: ['i32', 'u32', 'ptr'], returns: 'i32' })
  const ackProviderRetirement = new CFunction({
    ptr: workerData.ackProviderRetirement, args: ['i32'], returns: 'void',
  })
  const providerWake = new JSCallback(async (op, rawId) => {
    const id = rawId >>> 0
    if (op === 1) {
      deletePortableProvider(id)
      ackProviderRetirement(id)
      return
    }
    if (op !== 0) return
    const pointer = takeProviderCall(id)
    if (!pointer) return
    let payload
    let event = false
    try {
      const [provider, request, hasNext, instance, admitted] = readPortableResult(pointer)
      const record = portableProviders.get(provider)
      if (!record) throw new Error('Bun portable provider generation is stale')
      if (admitted) {
        claimedProviderCall = { invocation: id, instance, provider, request: decodePortablePacket(request), ...admitted }
        try {
          await timers.run(record.handle, dispatchers.get('provider'))
        } finally {
          claimedProviderCall = undefined
        }
        return
      }
      event = !!record.event
      const next = !hasNext ? undefined : async packet => {
        const result = await portableRequest(callPortableNext, id, encodePortablePacket(packet))
        if (result.status === 'error') {
          const error = new facade.PortableEventError(result.error)
          if (result.receipt !== undefined) error.nextReceipt = result.receipt
          throw error
        }
        return result.packet
      }
      const args = [decodePortablePacket(request), event ? next : claims]
      const packet = await timers.run(record.handle, () => Reflect.apply(record.callback, undefined, args))
      payload = encodeName(JSON.stringify(record.event && packet === undefined
        ? { status: 'miss' }
        : { status: 'ok', packet: encodePortablePacket(packet) }))
    } catch (error) {
      try {
        const outcome = event && error instanceof facade.PortableEventError && error.nextReceipt !== undefined
          ? { status: 'next', receipt: error.nextReceipt }
          : event && !(error instanceof facade.PortableEventError) &&
              error?.name !== 'PortableEventCodecError' && error?.kind !== 'listenerDomain'
            ? { status: 'panic', diagnostic: String(error?.stack ?? error?.message ?? error) }
            : {
                status: 'error',
                code: String(error?.code ?? (event ? `portable/${error.kind}` : 'portable/js-provider')),
                message: String(error?.message ?? error),
                ...(event ? {} : { receipt: error?.receipt }),
              }
        payload = encodeName(JSON.stringify(outcome))
      } catch {
        payload = encodeName('{"status":"error","code":"portable/js-provider","message":"Bun provider outcome could not be encoded"}')
      }
    }
    finishProviderCall(id, payload)
  }, { args: ['u8', 'u32'], returns: 'void', threadsafe: true })
  configureProvider(providerWake.ptr)
  const startPortableWaterfall = new CFunction({ ptr: workerData.startPortableWaterfall, args: ['i32', 'i32', 'ptr'], returns: 'i32' })
  const resumePortableWaterfall = new CFunction({ ptr: workerData.resumePortableWaterfall, args: ['i32', 'i32', 'ptr'], returns: 'i32' })
  const consumeEventFailureReceipt = new CFunction({
    ptr: workerData.consumeEventFailureReceipt, args: ['i32', 'u32'], returns: 'i32',
  })
  const queryPortableEvent = new CFunction({ ptr: workerData.queryPortableEvent, args: ['i32', 'i32', 'ptr'], returns: 'i32' })
  const registerPortableEvent = new CFunction({ ptr: workerData.registerPortableEvent, args: ['i32', 'i32', 'i32', 'ptr'], returns: 'ptr' })
  const removePortableEvent = new CFunction({ ptr: workerData.removePortableEvent, args: ['i32', 'i32'], returns: 'u8' })
  function registerEvent(kind, handle, descriptor, callback) {
    if (nextProvider === 0x7fffffff) throw new RangeError('Bun portable callback IDs exhausted')
    const listener = ++nextProvider
    const result = readPortableResult(
      registerPortableEvent(Number(handle), listener, kind, encodeName(JSON.stringify(descriptor))),
    )
    if (result.status === 'ok') setPortableProvider(listener, { handle, callback, event: true })
    return result
  }
  async function portableRequest(start, authority, data) {
    if (nextPortable === 0x7fffffff) throw new RangeError('Bun portable invocation IDs exhausted')
    const payload = encodeName(JSON.stringify(data))
    const id = ++nextPortable
    const claim = Promise.withResolvers()
    portableInvocations.set(id, claim)
    if (!start(id, authority, payload)) {
      portableInvocations.delete(id)
      throw new TypeError('invalid or stale Bun portable invocation')
    }
    return claim.promise
  }
  const issueCapability = new CFunction({ ptr: workerData.issueCapability, args: ['i32', 'i32', 'ptr'], returns: 'ptr' })
  const moveCapability = new CFunction({ ptr: workerData.moveCapability, args: ['i32', 'u32', 'ptr'], returns: 'ptr' })
  const borrowCapability = new CFunction({ ptr: workerData.borrowCapability, args: ['i32', 'u32'], returns: 'ptr' })
  const dropCapabilityRef = new CFunction({ ptr: workerData.dropCapabilityRef, args: ['u32'], returns: 'void' })
  const invokeCapability = new CFunction({ ptr: workerData.invokeCapability, args: ['i32', 'u32', 'ptr'], returns: 'i32' })
  const releaseCapability = new CFunction({ ptr: workerData.releaseCapability, args: ['i32', 'u32'], returns: 'i32' })
  const openCapabilityStream = new CFunction({ ptr: workerData.openCapabilityStream, args: ['u32', 'u32'], returns: 'ptr' })
  const sendCapabilityStream = new CFunction({ ptr: workerData.sendCapabilityStream, args: ['i32', 'u32', 'ptr'], returns: 'i32' })
  const grantCapabilityStream = new CFunction({ ptr: workerData.grantCapabilityStream, args: ['u32', 'u32'], returns: 'ptr' })
  const receiveCapabilityStream = new CFunction({ ptr: workerData.receiveCapabilityStream, args: ['i32', 'u32'], returns: 'i32' })
  const closeCapabilityStream = new CFunction({ ptr: workerData.closeCapabilityStream, args: ['i32', 'u32', 'u32'], returns: 'i32' })
  const closeCapabilityReceiver = new CFunction({ ptr: workerData.closeCapabilityReceiver, args: ['i32', 'u32'], returns: 'i32' })
  function streamCredit(amount) {
    if (!Number.isInteger(amount) || amount < 0 || amount > 0xffffffff) {
      throw new RangeError('portable stream credit must be an unsigned 32-bit integer')
    }
    return amount
  }
  function retirePortableGeneration(handle) {
    retirePortable(Number(handle))
    const bucket = portableProvidersByHandle.get(handle)
    if (bucket) {
      portableProvidersByHandle.delete(handle)
      for (const provider of bucket) portableProviders.delete(provider)
    }
  }
  const rootService = new CFunction({ ptr: workerData.rootService, args: ['u32', 'ptr'], returns: 'u32' })
  const services = serviceProjectionOps(lookupService, provideService, setService, rootService, encodeName)
  const openEffect = new CFunction({ ptr: workerData.openEffect, args: ['i32'], returns: 'i32' })
  const closeEffect = new CFunction({ ptr: workerData.closeEffect, args: ['i32', 'i32'], returns: 'i32' })
  const configureEffect = new CFunction({ ptr: workerData.configureEffectWake, args: ['ptr'], returns: 'i32' })
  const settleEffect = new CFunction({ ptr: workerData.settleEffect, args: ['i32', 'i32'], returns: 'void' })
  const detachEffects = new CFunction({ ptr: workerData.stopEffectDispatch, args: [], returns: 'void' })
  const effects = effectProjectionOps(openEffect, closeEffect, configureEffect, settleEffect, detachEffects)
  const registerListener = new CFunction({ ptr: workerData.registerListener, args: ['i32', 'ptr', 'i32'], returns: 'i32' })
  const candidate = new CFunction({ ptr: workerData.listenerCandidate, args: ['i32', 'ptr', 'u32', 'u32'], returns: 'ptr' })
  const remove = new CFunction({ ptr: workerData.removeListener, args: ['i32'], returns: 'i32' })
  const emit = new CFunction({ ptr: workerData.emit, args: ['i32', 'ptr', 'ptr', 'ptr'], returns: 'i32' })
  const listenerIsRegistered = new CFunction({ ptr: workerData.listenerIsRegistered, args: ['i32', 'ptr', 'i32'], returns: 'i32' })
  const events = eventProjectionOps(registerListener, candidate, listenerIsRegistered, remove, emit, encodeName, ptr => JSON.parse(new CString(ptr)), release)
  const rootEventAnchor = new CFunction({ ptr: workerData.rootEventAnchor, args: ['u32'], returns: 'i32' })
  const registerMixin = new CFunction({ ptr: workerData.registerMixin, args: ['i32', 'ptr'], returns: 'ptr' })
  const removeMixin = new CFunction({ ptr: workerData.removeMixin, args: ['i32', 'i32'], returns: 'i32' })
  const resolveMixin = new CFunction({ ptr: workerData.resolveMixin, args: ['i32', 'ptr'], returns: 'ptr' })
  const newRegistryIdentity = new CFunction({ ptr: workerData.newRegistryIdentity, args: ['u32'], returns: 'i32' })
  const hasRegistryIdentity = new CFunction({ ptr: workerData.hasRegistryIdentity, args: ['i32'], returns: 'i32' })
  const resolveRegistryIdentity = new CFunction({ ptr: workerData.resolveRegistryIdentity, args: ['u32', 'i32'], returns: 'i32' })
  const replaceRegistryIdentity = new CFunction({ ptr: workerData.replaceRegistryIdentity, args: ['u32', 'i32', 'i32'], returns: 'i32' })
  const releaseRegistryIdentity = new CFunction({ ptr: workerData.releaseRegistryIdentity, args: ['i32'], returns: 'i32' })
  const registryFibers = new CFunction({ ptr: workerData.registryFibers, args: ['i32'], returns: 'ptr' })
  const registryIdentityLive = new CFunction({ ptr: workerData.registryIdentityLive, args: ['i32'], returns: 'i32' })
  const registrySize = new CFunction({ ptr: workerData.registrySize, args: ['u32'], returns: 'u32' })
  const replaceChildren = new CFunction({ ptr: workerData.replaceChildren, args: ['u32', 'i32', 'i32', 'ptr'], returns: 'i32' })
  const readRegistryFibers = token => {
    const pointer = registryFibers(token)
    if (!pointer) return []
    try {
      return JSON.parse(new CString(pointer))
    } finally {
      release(pointer)
    }
  }
  const startChild = new CFunction({ ptr: workerData.startChild, args: ['i32', 'i32', 'ptr'], returns: 'i32' })
  const waitChild = new CFunction({ ptr: workerData.waitChild, args: ['i32', 'ptr'], returns: 'u64' })
  const restartChild = new CFunction({ ptr: workerData.restartChild, args: ['i32'], returns: 'i32' })
  const readyChild = new CFunction({ ptr: workerData.readyChild, args: ['i32', 'ptr'], returns: 'i32' })
  const disposeChild = new CFunction({ ptr: workerData.disposeChild, args: ['i32', 'ptr'], returns: 'i32' })
  const finishChild = new CFunction({ ptr: workerData.finishChild, args: ['i32', 'i32'], returns: 'i32' })
  const detachChild = new CFunction({ ptr: workerData.stopChildNotifications, args: [], returns: 'void' })
  const configureChildReactivation = new CFunction({ ptr: workerData.configureChildReactivation, args: ['ptr'], returns: 'i32' })
  const children = childProjectionOps(startChild, waitChild, readyChild, restartChild, finishChild, disposeChild, detachChild, encodeName)
  const { createContext, facade, dispatchers } = await installFacade({
    op_registry_identity_new(root) {
      const token = newRegistryIdentity(root)
      if (!token) throw new Error('cannot allocate Core Registry identity')
      return token
    },
    op_registry_identity_exists: token => hasRegistryIdentity(token) === 1,
    op_registry_identity_resolve: resolveRegistryIdentity,
    op_registry_identity_replace: replaceRegistryIdentity,
    op_registry_identity_release_if_empty: token => releaseRegistryIdentity(token) === 1,
    op_registry_fibers: readRegistryFibers,
    op_registry_identity_live: token => registryIdentityLive(token) === 1,
    op_registry_size: registrySize,
    op_registry_replace_children: (root, source, target, handles, inject) =>
      replaceChildren(root, source, target, encodeName(JSON.stringify([handles.map(Number), inject]))) === 1,
    ...projections, ...services.ops, ...effects.ops, ...events.ops, ...children.ops,
    op_context_portable_capability_issue(handle, descriptor, callback) {
      if (nextProvider === 0x7fffffff) throw new RangeError('Bun provider IDs exhausted')
      const provider = ++nextProvider
      const result = readPortableResult(
        issueCapability(Number(handle), provider, encodeName(JSON.stringify(descriptor))),
      )
      if (result.status === 'ok') {
        setPortableProvider(provider, { handle, callback })
      }
      return result
    },
    op_context_portable_capability_move: (handle, owner, descriptor, packet) =>
      readPortableResult(moveCapability(Number(handle), owner,
        encodeName(JSON.stringify([descriptor, encodePortablePacket(packet)])))),
    op_context_portable_capability_borrow: (handle, owner) =>
      readPortableResult(borrowCapability(Number(handle), owner)),
    op_context_portable_capability_drop_ref: dropCapabilityRef,
    op_context_portable_capability_invoke: (reference, packet) =>
      portableRequest(invokeCapability, reference, encodePortablePacket(packet)),
    op_context_portable_capability_open_stream: (reference, credit) =>
      readPortableResult(openCapabilityStream(reference, streamCredit(credit))),
    op_context_portable_capability_send: (sender, packet) =>
      portableRequest(sendCapabilityStream, sender, encodePortablePacket(packet)),
    op_context_portable_capability_grant: (receiver, amount) =>
      readPortableResult(grantCapabilityStream(receiver, streamCredit(amount))),
    op_context_portable_capability_recv: receiver =>
      portableRequest((id, handle) => receiveCapabilityStream(id, handle), receiver, null),
    op_context_portable_capability_close_stream: (sender, receiver) =>
      portableRequest((id, handle) => closeCapabilityStream(id, sender, handle), receiver, null),
    op_context_portable_capability_close_receiver: receiver =>
      portableRequest((id, handle) => closeCapabilityReceiver(id, handle), receiver, null),
    op_context_portable_capability_release: owner =>
      portableRequest((id, handle) => releaseCapability(id, handle), owner, null),
    op_context_portable_provide(handle, descriptor, callback) {
      if (nextProvider === 0x7fffffff) throw new RangeError('Bun provider IDs exhausted')
      const provider = ++nextProvider
      const result = readPortableResult(
        providePortable(Number(handle), provider, encodeName(JSON.stringify(descriptor))),
      )
      if (result.status === 'ok') setPortableProvider(provider, { handle, callback })
      return result
    },
    op_context_portable_resolve: (handle, descriptor) =>
      readPortableResult(resolvePortable(Number(handle), encodeName(JSON.stringify(descriptor)))),
    op_context_portable_provider_take() {
      const invocation = claimedProviderCall
      claimedProviderCall = undefined
      if (!invocation) throw new Error('Bun portable call claim is absent')
      return invocation
    },
    op_context_portable_provider_callback: provider => portableProviders.get(provider)?.callback,
    op_context_portable_provider_finish(invocation, result) {
      const outcome = result.status === 'ok'
        ? { ...result, packet: encodePortablePacket(result.packet) }
        : result
      finishProviderCall(Number(invocation), encodeName(JSON.stringify(outcome)))
    },
    op_context_portable_invoke_call: (reference, packet, owners, borrows, senders, receivers) =>
      portableRequest(invokeWithClaims, reference,
        [encodePortablePacket(packet), { owners, borrows, senders, receivers }]),
    op_context_portable_invoke: (reference, packet) =>
      portableRequest(invokePortable, reference, encodePortablePacket(packet)),
    op_context_portable_event_consume_failure_receipt: (handle, receipt) =>
      consumeEventFailureReceipt(Number(handle), receipt) === 1,
    op_context_portable_event_query: (handle, descriptor, packet) =>
      portableRequest(queryPortableEvent, Number(handle), [descriptor, encodePortablePacket(packet)]),
    op_context_portable_event_waterfall_start: (handle, descriptor, packet) =>
      portableRequest(startPortableWaterfall, Number(handle), [descriptor, encodePortablePacket(packet)]),
    op_context_portable_event_waterfall_resume: (suspension, outcome) =>
      portableRequest(resumePortableWaterfall, suspension,
        outcome.status === 'ok' ? { ...outcome, packet: encodePortablePacket(outcome.packet) } : outcome),
    op_context_portable_event_on_query: (handle, descriptor, callback) =>
      registerEvent(0, handle, descriptor, callback),
    op_context_portable_event_on_observer: (handle, descriptor, callback) =>
      registerEvent(1, handle, descriptor, callback),
    op_context_portable_event_on_mapper: (handle, descriptor, callback) =>
      registerEvent(2, handle, descriptor, callback),
    op_context_portable_event_on_around: (handle, descriptor, callback) =>
      registerEvent(3, handle, descriptor, callback),
    op_context_portable_event_registration_remove(handle, registration) {
      const result = removePortableEvent(Number(handle), registration)
      return result === 0 ? 'removed' : result === 1 ? 'alreadyRemoved' : 'staleRegistration'
    },
    op_context_child_retire_projection(handle) {
      retirePortableGeneration(handle)
      events.retire(handle)
      services.retire(handle)
    },
    op_host_context_factory: () => createContext,
    op_foreign_root_event_anchor: root => BigInt(rootEventAnchor(root)),
    op_context_mixin_register(handle, source, entries) {
      const ptr = registerMixin(Number(handle), encodeName(JSON.stringify([source, entries])))
      if (!ptr) throw new TypeError('Core refused mixin registration')
      try {
        return JSON.parse(new CString(ptr))
      } finally {
        release(ptr)
      }
    },
    op_context_mixin_remove: (handle, token) => removeMixin(Number(handle), token) === 1,
    op_context_mixin_resolve(handle, target) {
      if (typeof target !== 'string') return undefined
      const ptr = resolveMixin(Number(handle), encodeName(target))
      if (!ptr) return undefined
      try {
        return JSON.parse(new CString(ptr))
      } finally {
        release(ptr)
      }
    },
  }, timers)
  const childReactivation = new JSCallback((op, rawId) => {
    const id = BigInt(rawId >>> 0)
    if (op === 1) timers.retire(id)
    else if (op === 0) facade.reactivateHostChild(id)
  }, { args: ['u8', 'u32'], returns: 'void', threadsafe: true })
  if (!configureChildReactivation(childReactivation.ptr)) {
    childReactivation.close()
    throw new Error('cannot initialize child reactivation')
  }
  if (workerData.nodeTypeParser) registerNodeTypeStripper(workerData.nodeTypeParser)
  const live = new Map()
  const bunWebOwners = new Map()

  const publishPackage = new CFunction({ ptr: workerData.publishPackageReply, args: ['ptr'], returns: 'i32' })
  function publishPackageReply(value) {
    const data = Buffer.from(JSON.stringify(value) + '\0')
    if (publishPackage(ptr(data)) !== 1) throw new Error('Bun package handoff failed')
  }

  port.on('message', async ({ request, action, id, package: definition }) => {
    try {
      let value = 0
      if (action === 'activate') {
        const handle = BigInt(id)
        const ctx = createContext(handle, undefined, {
          baseUrl: pathToFileURL(definition.configSource?.base ?? definition.module).href,
        })
        live.set(id, ctx)
        if (ctx.fiber.name === 'environment/bun-web') bunWebOwners.set(id, ctx)
        if (definition.loaderOccurrence) bindBunDshOccurrence(ctx, definition.loaderOccurrence, updateManagedConfig)
        await timers.run(handle, () => activateBunPackage(ctx, definition, facade))
        if (ctx.fiber.entry) ctx.emit('internal/plugin', ctx.fiber)
      } else if (action === 'retire') {
        const handle = BigInt(id)
        retirePortableGeneration(handle)
        timers.retire(handle)
        const ctx = live.get(id)
        if (ctx) releaseBunDshOccurrence(ctx)
        events.retire(handle)
        services.retire(handle)
        bunWebOwners.delete(id)
        live.delete(id)
      } else if (action === 'resolve-profile-packages') {
        const [profile, specifiers] = definition
        const anchor = pathToFileURL(join(profile, 'package.json')).href
        const routes = Object.create(null)
        for (const specifier of specifiers) {
          const root = findProfilePackageDir(specifier, anchor, profile)
          if (root) routes[specifier] = { root, entry: Bun.resolveSync(specifier, profile) }
        }
        publishPackageReply(routes)
      } else if (action === 'inspect-packages') {
        const entries = await Promise.all(definition.map(async module => {
          try {
            return [module, await inspectBunPackage(module, facade)]
          } catch {
            return [module, null]
          }
        }))
        publishPackageReply(Object.fromEntries(entries))
      } else if (action === 'loader-settle') {
        const owner = bunWebOwners.values().next().value
        if (!owner) throw new Error('managed Bun Loader owner is unavailable')
        settleBunDshComposition(owner, id === 1)
      } else if (action === 'verify-web-origin') {
        const owner = bunWebOwners.values().next().value
        const server = owner?.root.get('webServer', true)
        if (!server) throw new Error('Bun Web server service is unavailable')
        const origin = new URL(await server.getOrigin())
        if (origin.protocol !== 'http:' || origin.hostname !== '127.0.0.1' || !origin.port) {
          throw new Error('Bun Web listener did not bind to the requested loopback endpoint')
        }
      } else if (action === 'agent-loop-drain') {
        const owner = bunWebOwners.values().next().value
        if (!owner) throw new Error('Bun foreground environment is unavailable')
        const agentLoop = owner.root.get('agentLoop', true)
        if (!agentLoop) throw new Error('Bun Agent Loop service is unavailable')
        await agentLoop.ownership.dispose()
      } else if (action === 'stop') {
        timers.close()
        if (timers.liveCount !== 0) throw new Error('Bun Worker shutdown retained generation timers')
        events.retireInactive(projections.op_foreign_context_validate)
        services.retireInactive(projections.op_foreign_context_validate)
        detachManaged()
        detachPortable()
        portableReply.close()
        providerWake.close()
        portableProvidersByHandle.clear()
        portableProviders.clear()
        for (const claim of portableInvocations.values()) claim.resolve({ status: 'cancelled' })
        portableInvocations.clear()
        managedReply.close()
        for (const resolve of managedUpdates.values()) resolve(false)
        managedUpdates.clear()
        children.close()
        childReactivation.close()
        effects.close()
        events.close()
        if (live.size || effects.liveCount || events.liveCount || services.liveCount) {
          console.error('Bun terminal projections', live.size, effects.liveCount, events.liveCount, services.liveCount)
          throw new Error('Bun Worker shutdown reached live Cordis state')
        }
      } else if (action !== 'ready') {
        if (!probe) throw new Error(`unsupported Bun Worker action: ${action}`)
        value = await probe(action, { facade, live })
      }
      port.postMessage({ request, value })
    } catch (error) {
      const frames = String(error?.stack).split('\n').slice(1, 4)
        .map(line => line.match(/[\w.-]+\.(?:m?js|ts):\d+:\d+/)?.[0]).filter(Boolean)
      const op = String(error?.message).match(/\bop_[a-z0-9_]+\b/i)?.[0]
      const dependency = String(error?.message).match(/^required ([a-zA-Z0-9_/-]+) Service did not resolve through Core$/)?.[1]
      const row = live.get(id)?.fiber.name.match(/^dsh-web\/[a-zA-Z0-9_-]+$/)?.[0] ?? ''
      const kind = error instanceof AggregateError ? 'aggregate' : error instanceof SyntaxError ? 'syntax' : error instanceof TypeError ? 'type' : 'error'
      console.error('Bun guest failure', action, row, op ?? (dependency && `missing-service:${dependency}`) ?? kind, frames.join(' '))
      port.postMessage({ request, error: String(error) })
    }
  })
}
