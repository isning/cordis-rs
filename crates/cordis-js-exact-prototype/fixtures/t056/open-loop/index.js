import 'cordis';
import { fetch } from 'undici';

export const name = 'open-loop';
export const inject = [];
export async function apply() {
  await fetch(__cordisT056AcceptanceOrigin() + '/chunks');
  while (true) {}
}
