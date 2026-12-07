import { readB } from './cycle-b.mjs'
export const valueA = 'a'
export const read = () => `${valueA}:${readB()}`
