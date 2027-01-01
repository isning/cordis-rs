import { singleton } from './relative.js'
import { value } from '@fixture/dependency'
import 'cordis'
export const result = singleton + value
export async function dynamic() { return (await import('./relative.js')).singleton }
export const name = 'fixture-graph-component'
export const inject = []
export function apply() { return () => {} }
