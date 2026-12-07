# T106 Wasm cross-Store scheduling prerequisite

Status: accepted for distinct Stores and one same-Store guest-to-host
continuation call

Each live Wasm Component instance owns one `Store<HostState>` and one actor
queue. The actor is the Store's sole scheduler: guest calls and provider
callbacks are serialized for that Store, while actors for other Stores remain
independently runnable on the same `WasmExecutor`. No second dispatcher,
Store owner, continuation registry, or executor-local authority is involved.

Portable callback admission now uses opaque execution-domain capabilities.
Executors may create and bind a reentrant or serialized domain but cannot
inspect or compare it. Core stores that once-bound value on the authoritative
Fiber generation rather than on an individual ForeignContext capture. All
captures of the generation share it; replacement starts unbound and stale
captures cannot bind the successor. Publication stores the provider domain in Core's exact
Service occurrence; resolution stores the bound consumer domain in its
reference. Core alone evaluates the semantic policy before publishing callback
work, and the endpoint sees only an admitted packet. Missing binding fails
closed as `ExecutionDomainUnbound`. Native binds a reentrant domain. Each Wasm
Store actor binds one serialized domain and same-domain reentry returns the structured
`ExecutionDomainReentryUnsupported` diagnostic. V8 performs the equivalent
check for its Compatibility Domain, including different Fibers hosted by the
same serialized actor. Calls between distinct execution domains continue
through the authoritative Core Service occurrence and existing
provider-generation cleanup journal.

Focused evidence in `portable_wasm` uses one `WasmExecutor` and two real
Component Fibers/Stores. The consumer holds its own Store in a host import
while the provider actor runs the callback in the other Store, returns the
response, and survives restart before both Fibers reach terminal-zero resource
accounting. A separate real Component publishes and invokes its own endpoint;
the call returns the Core refusal within the timeout rather than deadlocking,
and disposal again reaches zero.

The canonical Component bindings now expose one Store-local opaque
continuation resource. While a generated guest Around callback is active it
can call the imported resource; the host delegates directly to Core's
single-use `PortableNext`. No second Store, integer semantic authority, or
shadow callback dispatcher is involved. This does not make arbitrary recursive
same-Store provider callbacks reentrant: only the explicit invocation-owned
Around continuation is supported.
