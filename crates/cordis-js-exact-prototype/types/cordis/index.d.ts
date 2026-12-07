export type Disposable = () => void | Promise<void>
export type Effect = void | Disposable | Promise<void | Disposable>
export interface EffectMeta { label: string; children?: EffectMeta[] }
export type DispatchMode = 'emit' | 'parallel' | 'serial' | 'bail' | 'waterfall'
export interface EventOptions { global?: boolean; prepend?: boolean }
export interface Events { [name: string]: (...args: any[]) => any }
export type Exporter = Record<string, unknown>
export type Formatter = (value: unknown) => string
export type Hook<T extends (...args: any[]) => any = (...args: any[]) => any> = T
export type InjectKey = string
export type Inject = InjectKey[] | Record<InjectKey, boolean | { required?: boolean } | null>
export type LoggerMethod = (...args: unknown[]) => void
export interface LoggerOptions { level?: number; label?: string }
export type LoggerType = Record<string, LoggerMethod>
export type Message = unknown[]
export type Parameters<T extends (...args: any[]) => any> = globalThis.Parameters<T>
export type ReturnType<T extends (...args: any[]) => any> = globalThis.ReturnType<T>
export type ThisType<T> = globalThis.ThisParameterType<T>
export interface Tracker { dispose(): void | Promise<void> }

export type Component = Component.Function | Component.Object | Component.Constructor
export namespace Component {
  export interface Base { inject?: Inject; name?: string }
  export type Function = ((ctx: Context, config?: any) => Effect) & Base
  export interface Object extends Base { apply(ctx: Context, config?: any): Effect }
  export interface Constructor extends Base { new(ctx: Context, config?: any): unknown }
  export interface Runtime { Config?: unknown }
  export type Transform<T = Component> = (component: T) => T
}

export class Context {
  static readonly root: symbol
  static readonly effect: symbol
  static is(value: unknown): value is Context
  readonly fiber: Fiber
  use(component: Component, config?: unknown): Fiber & PromiseLike<Fiber>
  inject(deps: Inject, callback: Component.Function): Fiber & PromiseLike<Fiber>
  provide(name: string, value: unknown): Disposable
  get(name: string, strict?: boolean): unknown
}
export class Fiber { readonly state: number; dispose(): Promise<void> }
export class Service { static readonly invoke: symbol; constructor(ctx: Context, name: string) }
