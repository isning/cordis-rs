// Private internal Cordis host bridge. Never exposed on globalThis; only
// importable by authorized internal Cordis runtime modules and actor wrappers.
// Pre-evaluated during runtime initialization before SANDBOX_SHIM_JS strips
// Deno and __bootstrap.
// Detach exported host objects from Object.prototype (frozen null-prototype
// clones) so guest Object.prototype getters on missing optional/Bun-only op
// names can never observe or exfiltrate Deno.core or Deno.core.ops.
const rawCore = typeof Deno !== 'undefined' && Deno?.core ? Deno.core : globalThis.__cordisCore;
const opsTarget = Object.create(null);
for (const candidate of [rawCore?.ops, globalThis.__cordisOps]) {
  if (candidate) {
    for (const key of Reflect.ownKeys(candidate)) {
      if (typeof key === 'string') {
        opsTarget[key] = candidate[key];
      }
    }
  }
}
const hasOps = Object.keys(opsTarget).length > 0;
const ops = hasOps ? Object.freeze(opsTarget) : undefined;
let core;
if (rawCore) {
  const descriptors = Object.assign(Object.create(null), Object.getOwnPropertyDescriptors(rawCore));
  if (ops) {
    descriptors.ops = {
      value: ops,
      enumerable: true,
      configurable: false,
      writable: false,
    };
  }
  core = Object.freeze(Object.defineProperties(Object.create(null), descriptors));
}
let timerOwnership;
function installTimerOwnership(ownership) {
  if (timerOwnership !== undefined) {
    throw new TypeError('Cordis internal timerOwnership is already installed');
  }
  timerOwnership = ownership;
}
const packageModuleDisposers = new Map();
const loaderState = Object.freeze({
  profiles: new Map(),
  liveOccurrences: new Map(),
  pendingOwners: new Map(),
  hooksInstalled: { value: false },
});
const loaderHooks = Object.assign(Object.create(null), {
  begin: null,
  commit: null,
  abort: null,
  remove: null,
  retireProfile: null,
});
export {
  core,
  ops,
  timerOwnership,
  installTimerOwnership,
  packageModuleDisposers,
  loaderState,
  loaderHooks,
};
