import 'cordis';
import { fetch } from 'undici';

export const name = 'open-body';
export const inject = [];
export async function apply() {
  const response = await fetch(__cordisT056AcceptanceOrigin() + '/chunks');
  const reader = response.body.getReader();
  await reader.read();
}
