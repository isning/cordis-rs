# T127 portable Event listener capability

T127 projects Core's existing move-only `ListenerRegistration` into generated
V8 and WIT bindings. Core's EventStore remains the only listener registry and
dispatcher. An adapter retains only an executor-local opaque representation
and the original Core control; the representation is not an occurrence ID and
cannot manufacture authority.

V8 registration returns a frozen object whose `remove()` consumes the exact
Core control. A second call reports `alreadyRemoved`. After restart, the old
object reports `staleRegistration`, the replacement has a distinct Core
receipt, and the replacement remains callable. Domain-local op state prevents
one compatibility domain from resolving another domain's representation.

WIT registration returns `own<listener-registration>`. Its `remove` method
reports the typed `already-removed` or `stale-generation` variants. Wasmtime's
Store resource table enforces Store-local provenance before the host method is
entered; numeric resource representations are not accepted across Stores and
there is no WIT constructor from the numeric representation. The retained
fixture calls the old resource during the closing generation and observes
typed `stale-generation`; restart then creates a distinct Core occurrence and
the replacement performs a real waterfall successfully.
Dropping the guest resource is inert with respect to the listener, matching
Core's registration control, while Fiber disposal/restart/shutdown drains the
authoritative Core cleanup journal.
Once a generated remove consumes its control, the Wasm observation projection
withdraws that exact receipt even when Core truthfully reports it already stale;
the observer never keeps an occurrence that Core's EventStore no longer owns.

Portable waterfall suspension now carries `PortableAroundFailure`, not only a
domain error. A downstream `InvocationFailure` crosses V8/Wasm without parsing
diagnostic strings and retains its kind, diagnostic, portable domain code and
message, and exact `ListenerRegistrationId`. Panic, cancellation, and stale
generation remain Core lifecycle outcomes rather than guest domain errors.
Every Rust/V8/Wasm Around provider-consumer cell also calls its real `Next`,
then returns a provider-domain failure. The generated consumer observes the
structured kind, diagnostic, code, message and exact receipt of that provider
listener before the success/restart/replacement path is checked.

Focused evidence:

- `portable_event_v8::generated_v8_listeners_use_core_query_waterfall_and_single_use_next`
- `portable_event_v8::v8_listener_control_is_stale_after_restart_and_replacement_is_distinct_and_usable`
- `portable_event_v8::v8_around_preserves_the_original_downstream_invocation_failure`
- `portable_event_wasm::wasm_listener_capability_removes_exact_occurrence_and_repeated_remove_is_typed`
- `portable_event_wasm::wasm_around_listener_uses_core_next_once_and_releases_its_continuation`
- `portable_event_wasm::wasm_retained_listener_is_stale_during_roster_shutdown_and_reaches_zero`
- `portable_event_wasm::stale_remove_withdraws_observation_before_the_store_drops`
- `portable_event_wasm::store_local_listener_representation_cannot_remove_a_peer_store_registration`
- `portable_event_wasm::wasm_around_preserves_downstream_domain_panic_and_generated_codec_failures`
- `portable_event_matrix_t106::one_loader_graph_exercises_all_nine_real_around_adapter_cells`

Reproducible identities:

- WIT world: `2f50d1670fbf5a0cbf8e69d429d766291a2ffc46d8d49cf710365837d38107c6`
- generated native Rust: `3107492f6f191347a471c386649e7db6d23f6355d9e41e0461860cdde1e130c3`
- generated V8: `4e162c4473f3e4aab6af0f5b6eb3d384546fa78ca85efc86716274548c75e136`
- generated Wasm Rust: `4172715f0d2a2ca8d6e0f7c28118ae151c821713e19fb2e5d7e1f622cfbe22bc`
- Rust Component: `405df3b5d4a2d1b533c3f8a8617f98a55800c837e1a56be3c5a63d58d5f64f06`

This remains an experimental sibling seam. No observer identity is converted
to control, no shadow registry or dispatcher exists, and no JSON, message
parsing, language branch in Core, permission layer, or compatibility patch is
introduced.
