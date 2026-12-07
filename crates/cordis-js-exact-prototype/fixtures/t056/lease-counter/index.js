import 'cordis';

export const name = 'lease-counter';
export const inject = [];
export function apply() {
  globalThis.__t056LeaseCounter = (globalThis.__t056LeaseCounter ?? 0) + 1;
  if (globalThis.__t056LeaseCounter === 2) throw new Error('second equal graph activation fails');
}
