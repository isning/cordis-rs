import {
  type Component,
  type DispatchMode,
  type Disposable,
  type Effect,
  type EffectMeta,
  type EventOptions,
  type Events,
  type Exporter,
  type Formatter,
  type Hook,
  type Inject,
  type InjectKey,
  type LoggerMethod,
  type LoggerOptions,
  type LoggerType,
  type Message,
  type Parameters,
  type ReturnType,
  type ThisType,
  type Tracker,
  Context,
} from 'cordis'
import {
  type EntryChange,
  type EntryOptions,
  type ExprTrace,
  type Issue,
  type JsExpr,
  type Locate,
  type SourceLocation,
  Loader,
} from '@cordisjs/loader'

declare const component: Component
declare const dispatch: DispatchMode
declare const disposable: Disposable
declare const effect: Effect
declare const effectMeta: EffectMeta
declare const eventOptions: EventOptions
declare const events: Events
declare const exporter: Exporter
declare const formatter: Formatter
declare const hook: Hook
declare const inject: Inject
declare const injectKey: InjectKey
declare const loggerMethod: LoggerMethod
declare const loggerOptions: LoggerOptions
declare const loggerType: LoggerType
declare const message: Message
declare const parameters: Parameters<(value: number) => string>
declare const returnType: ReturnType<(value: number) => string>
declare const thisType: ThisType<(this: Context) => void>
declare const tracker: Tracker
declare const entryChange: EntryChange
declare const entryOptions: EntryOptions
declare const exprTrace: ExprTrace
declare const issue: Issue
declare const jsExpr: JsExpr
declare const locate: Locate
declare const sourceLocation: SourceLocation

void [component, dispatch, disposable, effect, effectMeta, eventOptions, events, exporter, formatter, hook,
  inject, injectKey, loggerMethod, loggerOptions, loggerType, message, parameters, returnType,
  thisType, tracker, entryChange, entryOptions, exprTrace, issue, jsExpr, locate, sourceLocation, Loader]
