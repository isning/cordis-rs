import { valueA } from './cycle-a.mjs'
export const readB = () => `b:${valueA}`
