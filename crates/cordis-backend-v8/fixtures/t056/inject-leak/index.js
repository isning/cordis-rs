import 'cordis';

export const name = 'open-unconsumed-body';
export const inject = [];
export async function apply() {
  await fetch(__cordisT056AcceptanceOrigin() + '/slow');
}
