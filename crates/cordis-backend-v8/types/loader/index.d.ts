import type { Context } from 'cordis'
export interface EntryChange { config?: unknown; disabled?: boolean }
export interface EntryOptions extends EntryChange { id?: string; name?: string }
export interface ExprTrace { source?: string; value?: unknown }
export interface Issue { message: string; path?: readonly (string | number)[] }
export type JsExpr = string
export interface Locate { line?: number; column?: number }
export interface SourceLocation extends Locate { filename?: string }
export class Loader {
  constructor(ctx: Context)
  create(options: EntryOptions): Promise<string>
  update(id: string, change: EntryChange): Promise<void>
  remove(id: string): void
  await(): Promise<void>
}
export default Loader
