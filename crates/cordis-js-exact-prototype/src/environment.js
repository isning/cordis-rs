// T055 Web environment adapter. deno_web supplies the standards algorithms and
// Rust-owned timer driver; this file only installs the selected public profile
// and binds timer handles to their Fiber lifecycle or the host lifecycle.
const core = globalThis.__cordisCore;
const ops = globalThis.__cordisOps;
const nativeQueueMicrotask = globalThis.queueMicrotask;

const url = core.loadExtScript("ext:deno_web/00_url.js");
const event = core.loadExtScript("ext:deno_web/02_event.js");
const timers = core.loadExtScript("ext:deno_web/02_timers.js");
const abort = core.loadExtScript("ext:deno_web/03_abort_signal.js");
const owned = new Map();
const timerRecords = new WeakMap();
const invocationStack = [];
const generationTokens = new Map();
const hostInvocation = { instance: 0n, revoked: false };

function define(name, value, enumerable = false) {
  Object.defineProperty(globalThis, name, { value, enumerable, configurable: true, writable: true });
}

function ownerSet(owner) {
  let set = owned.get(owner);
  if (!set) owned.set(owner, set = new Set());
  return set;
}

function currentInvocation() {
  const invocation = invocationStack.at(-1);
  if (invocation) return invocation;
  const instance = ops.op_environment_active_instance();
  return instance === 0n ? undefined : { instance, token: null, revoked: false };
}

function runAs(invocation, callback, args) {
  if (invocation.revoked) {
    throw new TypeError('environment callback belongs to a revoked Cordis generation');
  }
  invocationStack.push(invocation);
  try {
    return callback(...args);
  } finally {
    if (invocationStack.pop() !== invocation) throw new Error('environment invocation stack corrupted');
  }
}

function schedule(repeat, callback, delay = 0, ...args) {
  if (typeof callback !== 'function') throw new TypeError('callback must be a function');
  const invocation = currentInvocation() ?? hostInvocation;
  const owner = invocation.instance;
  const record = { id: 0, owner, repeat, active: true, refed: true };
  const handle = {
    unref() {
      if (record.active && record.refed) {
        timers.unrefTimer(record.id);
        record.refed = false;
      }
      return this;
    },
    ref() {
      if (record.active && !record.refed) {
        timers.refTimer(record.id);
        record.refed = true;
      }
      return this;
    },
    hasRef() { return record.active && record.refed; },
  };
  timerRecords.set(handle, record);
  const invoke = () => {
    if (!repeat) {
      record.active = false;
      const set = owned.get(owner);
      if (set?.delete(handle)) ops.op_environment_timer_close(owner, false);
      if (set?.size === 0) owned.delete(owner);
    }
    runAs(invocation, callback, args);
  };
  record.id = repeat
    ? timers.setInterval.call(globalThis, invoke, delay)
    : timers.setTimeout.call(globalThis, invoke, delay);
  ownerSet(owner).add(handle);
  ops.op_environment_timer_open(owner);
  return handle;
}

function cancel(handle) {
  if (handle && typeof handle === 'object') {
    const record = timerRecords.get(handle);
    if (record) {
      if (!record.active) return;
      record.active = false;
      const set = owned.get(record.owner);
      if (set?.delete(handle)) {
        ops.op_environment_timer_close(record.owner, true);
        if (set.size === 0) owned.delete(record.owner);
      }
      (record.repeat ? timers.clearInterval : timers.clearTimeout).call(globalThis, record.id);
      return;
    }
  }
  timers.clearTimeout.call(globalThis, handle);
  timers.clearInterval.call(globalThis, handle);
}

define('URL', url.URL);
define('URLSearchParams', url.URLSearchParams);
define('Event', event.Event);
define('EventTarget', event.EventTarget);
const domException = core.loadExtScript("ext:deno_web/01_dom_exception.js");
define('DOMException', domException.DOMException ?? domException);
define('AbortController', abort.AbortController);
define('AbortSignal', abort.AbortSignal);
define('queueMicrotask', callback => {
  if (typeof callback !== 'function') throw new TypeError('callback must be a function');
  const invocation = currentInvocation() ?? hostInvocation;
  return nativeQueueMicrotask(() => runAs(invocation, callback, []));
}, true);
define('setTimeout', (callback, delay, ...args) => schedule(false, callback, delay, ...args), true);
define('clearTimeout', cancel, true);
define('setInterval', (callback, delay, ...args) => schedule(true, callback, delay, ...args), true);
define('clearInterval', cancel, true);
function closeEnvironment(owner) {
  const invocations = generationTokens.get(owner);
  if (invocations) for (const invocation of invocations) invocation.revoked = true;
  generationTokens.delete(owner);
  const set = owned.get(owner);
  if (!set) return 0;
  const count = set.size;
  for (const handle of [...set]) cancel(handle);
  owned.delete(owner);
  return count;
}

function enterEnvironment(instance, token) {
  const invocation = { instance, token, revoked: false };
  let invocations = generationTokens.get(instance);
  if (!invocations) generationTokens.set(instance, invocations = new Set());
  invocations.add(invocation);
  invocationStack.push(invocation);
  return invocation;
}

function leaveEnvironment() {
  if (!invocationStack.pop()) throw new Error('environment invocation stack underflow');
}

ops.op_environment_controller_set(enterEnvironment, leaveEnvironment, closeEnvironment);
