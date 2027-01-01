// Internal Cordis host bridge for bare deno_core profiles.
Object.defineProperty(globalThis, '__cordisCore', {
  value: Deno.core,
  configurable: false,
  enumerable: false,
  writable: false,
});
Object.defineProperty(globalThis, '__cordisOps', {
  value: Deno.core.ops,
  configurable: false,
  enumerable: false,
  writable: false,
});
