// Shared host bridge for the Cordis internal modules in every environment.
import { core } from 'ext:core/mod.js';
import * as ops from 'ext:core/ops';
Object.defineProperty(globalThis, '__cordisCore', {
  value: core,
  configurable: false,
  enumerable: false,
  writable: false,
});
Object.defineProperty(globalThis, '__cordisOps', {
  value: ops,
  configurable: false,
  enumerable: false,
  writable: false,
});
