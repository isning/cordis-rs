import 'cordis';
import { fetch } from 'undici';

export const name = 'open-fail';
export const inject = [];
export async function apply() {
  const response = await fetch(__cordisT056AcceptanceOrigin() + '/chunks');
  await response.body.getReader().read();
  throw new Error('fail after carrier open');
}
