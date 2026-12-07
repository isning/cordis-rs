//! Guest workload definitions and their Core dependency declarations.

use super::*;

/// One immutable workload accepted by the T025/T026 actor prototype.
#[derive(Clone, Debug)]
pub struct V8GuestConfig {
    pub(super) workload: V8Workload,
    pub(super) required_domain: Option<V8CompatibilityDomainId>,
}

impl V8GuestConfig {
    /// Execute the byte-identical R5 Context and ESM fixture graph.
    pub fn selected_fixture() -> Self {
        Self {
            workload: V8Workload::SelectedFixture,
            required_domain: None,
        }
    }

    /// Execute the unchanged event-mode differential fixture.
    pub fn event_modes() -> Self {
        Self {
            workload: V8Workload::EventModes,
            required_domain: None,
        }
    }

    /// Execute the exact synchronous `bail` fixture through core query.
    pub fn bail() -> Self {
        Self {
            workload: V8Workload::Bail,
            required_domain: None,
        }
    }

    /// Execute the exact synchronous/Promise `waterfall` fixture through core Around dispatch.
    pub fn waterfall() -> Self {
        Self {
            workload: V8Workload::Waterfall,
            required_domain: None,
        }
    }

    /// Execute an unhandled waterfall rejection for actor-boundary verification.
    pub fn waterfall_failure() -> Self {
        Self {
            workload: V8Workload::WaterfallFailure,
            required_domain: None,
        }
    }

    /// Execute the official `on`/`once`/prepend/routing differential fixture.
    pub fn listener_routing() -> Self {
        Self {
            workload: V8Workload::ListenerRouting,
            required_domain: None,
        }
    }

    /// Leave one throwing once-listener failure unhandled at activation.
    pub fn listener_routing_failure() -> Self {
        Self {
            workload: V8Workload::ListenerRoutingFailure,
            required_domain: None,
        }
    }

    /// Exercise closed response channels for once listeners.
    #[cfg(feature = "test-support")]
    pub fn listener_routing_send_failure() -> Self {
        Self {
            workload: V8Workload::ListenerRoutingSendFailure,
            required_domain: None,
        }
    }

    /// Execute listener mutation and nested dispatch across the Event modes.
    pub fn nested_mutation() -> Self {
        Self {
            workload: V8Workload::NestedMutation,
            required_domain: None,
        }
    }

    /// Leave one mutation-followed synchronous listener failure unhandled.
    pub fn nested_mutation_failure() -> Self {
        Self {
            workload: V8Workload::NestedMutationFailure,
            required_domain: None,
        }
    }

    /// Execute the official double and stale Around continuation fixture.
    pub fn around_next() -> Self {
        Self {
            workload: V8Workload::AroundNext,
            required_domain: None,
        }
    }

    /// Leave a repeated `next()` call unhandled inside its Around callback.
    pub fn around_next_double_failure() -> Self {
        Self {
            workload: V8Workload::AroundNextDoubleFailure,
            required_domain: None,
        }
    }

    /// Leave a repeated `next()` call unhandled after its waterfall completed.
    pub fn around_next_stale_failure() -> Self {
        Self {
            workload: V8Workload::AroundNextStaleFailure,
            required_domain: None,
        }
    }

    /// Execute the official synchronous, asynchronous and aggregate Event failure fixture.
    pub fn event_errors() -> Self {
        Self {
            workload: V8Workload::EventErrors,
            required_domain: None,
        }
    }

    /// Leave one aggregate listener rejection unhandled at activation.
    pub fn event_errors_failure() -> Self {
        Self {
            workload: V8Workload::EventErrorsFailure,
            required_domain: None,
        }
    }

    /// Evaluate a module that throws a stable guest `TypeError` during activation.
    pub fn guest_throw() -> Self {
        Self {
            workload: V8Workload::GuestThrow,
            required_domain: None,
        }
    }

    /// Evaluate a non-terminating guest task until the host interrupts V8.
    pub fn infinite_loop() -> Self {
        Self {
            workload: V8Workload::InfiniteLoop {
                checkpoint: None,
                sync_listener: false,
            },
            required_domain: None,
        }
    }

    /// Enter a non-cooperative apply loop after a guest-side checkpoint.
    #[cfg(feature = "test-support")]
    pub fn t109_infinite_apply() -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::InfiniteLoop {
                    checkpoint: Some(checkpoint.clone()),
                    sync_listener: false,
                },
                required_domain: None,
            },
            checkpoint,
        )
    }

    /// Enter a non-cooperative synchronous exact Event listener after a guest checkpoint.
    #[cfg(feature = "test-support")]
    pub fn p5_infinite_sync_listener() -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::InfiniteLoop {
                    checkpoint: Some(checkpoint.clone()),
                    sync_listener: true,
                },
                required_domain: None,
            },
            checkpoint,
        )
    }

    /// Inject an actor-fatal boundary failure before guest evaluation.
    pub fn actor_crash() -> Self {
        Self {
            workload: V8Workload::ActorCrash,
            required_domain: None,
        }
    }

    /// Evaluate distinct entry modules against one shared ESM dependency graph.
    pub fn module_identity() -> Self {
        Self {
            workload: V8Workload::ModuleIdentity { fail: false },
            required_domain: None,
        }
    }

    /// Fail during evaluation of the exact module-identity graph.
    pub fn module_identity_failure() -> Self {
        Self {
            workload: V8Workload::ModuleIdentity { fail: true },
            required_domain: None,
        }
    }

    /// Settle top-level await and one admitted literal dynamic import.
    pub fn tla_dynamic() -> Self {
        Self {
            workload: V8Workload::TlaDynamic { deny: false },
            required_domain: None,
        }
    }

    /// Attempt a dynamic import outside the minimal environment profile.
    pub fn tla_dynamic_denied() -> Self {
        Self {
            workload: V8Workload::TlaDynamic { deny: true },
            required_domain: None,
        }
    }

    /// Attempt to import an unsupported private Cordis source path.
    pub fn private_cordis_import() -> Self {
        Self {
            workload: V8Workload::PrivateCordisImport,
            required_domain: None,
        }
    }

    /// Probe selected ESM/object identity through one explicit domain lease.
    pub fn shared_module_identity(
        domain: V8CompatibilityDomainId,
        label: impl Into<String>,
    ) -> Self {
        Self {
            workload: V8Workload::SharedModuleIdentity {
                label: label.into(),
                fail: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Trigger the official controlled failure after acquiring a domain lease.
    pub fn shared_module_identity_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::SharedModuleIdentity {
                label: String::new(),
                fail: true,
            },
            required_domain: Some(domain),
        }
    }

    /// Import the public bare `cordis` Host facade inside one explicit domain.
    pub fn virtual_cordis(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::VirtualCordis { fail: false },
            required_domain: Some(domain),
        }
    }

    /// Import the Host facade before triggering the fixed guest failure.
    pub fn virtual_cordis_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::VirtualCordis { fail: true },
            required_domain: Some(domain),
        }
    }

    /// Run the unchanged public-shape JavaScript function Plugin fixture.
    pub fn function_plugin(domain: V8CompatibilityDomainId, fail: bool) -> Self {
        Self {
            workload: V8Workload::FunctionPlugin { fail },
            required_domain: Some(domain),
        }
    }

    /// Run one official public component shape from the byte-identical fixture.
    pub fn component_plugin(
        domain: V8CompatibilityDomainId,
        shape: V8ComponentShape,
        fail: bool,
    ) -> Self {
        Self {
            workload: V8Workload::ComponentPlugin { shape, fail },
            required_domain: Some(domain),
        }
    }

    /// Run one official component shape against the Context Proxy fixture.
    pub fn context_proxy_plugin(
        domain: V8CompatibilityDomainId,
        shape: V8ComponentShape,
        fail: bool,
    ) -> Self {
        Self {
            workload: V8Workload::ContextProxyPlugin { shape, fail },
            required_domain: Some(domain),
        }
    }

    /// Execute the unchanged explicit public Context construction fixture.
    pub fn context_construction(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ContextConstruction { fail: false },
            required_domain: Some(domain),
        }
    }

    /// Execute the controlled Context construction failure fixture.
    pub fn context_construction_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ContextConstruction { fail: true },
            required_domain: Some(domain),
        }
    }

    /// Execute the unchanged public `use`, `inject`, Registry and Fiber fixture.
    pub fn child_registry(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ChildRegistry { fail: false },
            required_domain: Some(domain),
        }
    }

    /// Execute a child whose first public apply fails and is then disposed.
    pub fn child_registry_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ChildRegistry { fail: true },
            required_domain: Some(domain),
        }
    }

    /// Execute the official child update, restart and replacement fixture.
    pub fn child_update_replace(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ChildUpdateReplace,
            required_domain: Some(domain),
        }
    }

    /// Execute the official child self-disposal fixture.
    pub fn child_self_dispose(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ChildSelfDispose,
            required_domain: Some(domain),
        }
    }

    /// Execute child cleanup across update, restart, replacement and disposal.
    pub fn child_lifecycle_cleanup(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ChildLifecycleCleanup,
            required_domain: Some(domain),
        }
    }

    /// Execute the unchanged disposer and Promise Effect fixture.
    pub fn promise_effects(mode: V8PromiseEffectMode) -> Self {
        Self {
            workload: V8Workload::PromiseEffects(mode),
            required_domain: None,
        }
    }

    /// Register a disposer that enters a non-cooperative guest loop.
    #[cfg(feature = "test-support")]
    pub fn t109_infinite_disposer() -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::T109InfiniteDisposer {
                    checkpoint: checkpoint.clone(),
                },
                required_domain: None,
            },
            checkpoint,
        )
    }

    /// Execute the unchanged sync/async iterator Effect fixture.
    pub fn iterator_effects(mode: V8IteratorEffectMode) -> Self {
        Self {
            workload: V8Workload::IteratorEffects(mode),
            required_domain: None,
        }
    }

    /// Run Config and Standard Schema behavior for one official component shape.
    pub fn config_standard_schema(
        domain: V8CompatibilityDomainId,
        shape: V8ComponentShape,
        scenario: V8ConfigScenario,
    ) -> Self {
        Self {
            workload: V8Workload::ConfigStandardSchema { shape, scenario },
            required_domain: Some(domain),
        }
    }

    /// Exercise caller-visible Error contracts without exporting guest values from V8.
    pub fn error_shapes(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ErrorShapes,
            required_domain: Some(domain),
        }
    }

    /// Exercise host-only source-map diagnostics without changing guest Errors.
    pub fn source_map_diagnostics(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::SourceMapDiagnostics,
            required_domain: Some(domain),
        }
    }

    /// Run the provider half of the ordinary JavaScript Service identity fixture.
    pub fn service_identity_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ServiceObjectIdentity {
                consumer: false,
                fail: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Run one consumer generation of the ordinary JavaScript Service identity fixture.
    pub fn service_identity_consumer(domain: V8CompatibilityDomainId, fail: bool) -> Self {
        Self {
            workload: V8Workload::ServiceObjectIdentity {
                consumer: true,
                fail,
            },
            required_domain: Some(domain),
        }
    }

    /// Run the synchronous Service reentry provider, optionally publishing the generated facade.
    pub fn service_reentry_provider(
        domain: V8CompatibilityDomainId,
        portable_facade: bool,
    ) -> Self {
        Self {
            workload: V8Workload::ServiceReentry {
                consumer: false,
                portable_facade,
            },
            required_domain: Some(domain),
        }
    }

    /// Run the unchanged synchronous Service reentry consumer.
    pub fn service_reentry_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ServiceReentry {
                consumer: true,
                portable_facade: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Run the provider half of the callable, class and Symbol Service fixture.
    pub fn service_shapes_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ServiceValueShapes {
                consumer: false,
                fail: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Run one consumer generation of the callable, class and Symbol Service fixture.
    pub fn service_shapes_consumer(domain: V8CompatibilityDomainId, fail: bool) -> Self {
        Self {
            workload: V8Workload::ServiceValueShapes {
                consumer: true,
                fail,
            },
            required_domain: Some(domain),
        }
    }

    /// Run one provider generation of the withdrawal/replacement fixture.
    pub fn service_replacement_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::ServiceWithdrawalReplacement {
                consumer: false,
                fail: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Run one consumer generation of the withdrawal/replacement fixture.
    pub fn service_replacement_consumer(domain: V8CompatibilityDomainId, fail: bool) -> Self {
        Self {
            workload: V8Workload::ServiceWithdrawalReplacement {
                consumer: true,
                fail,
            },
            required_domain: Some(domain),
        }
    }

    /// Invoke a generated portable Service binding from an exact V8 plugin.
    pub fn portable_service_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableServiceConsumer {
                checkpoint: None,
                request_text: "v8",
                mismatch: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Exercise the generated V8 portable capability binding against Core.
    pub fn portable_capability(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapability,
            required_domain: Some(domain),
        }
    }

    /// Retain one capability owner for actor-local multi-Runtime accounting.
    pub fn portable_capability_retained(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityRetained,
            required_domain: Some(domain),
        }
    }

    /// Publish a generated capability-bearing portable Service in this actor.
    pub fn portable_capability_call_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityCallProvider,
            required_domain: Some(domain),
        }
    }

    /// Retain an admitted owner until a later generated Service invocation.
    pub fn portable_capability_matrix_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityMatrixProvider,
            required_domain: Some(domain),
        }
    }

    /// Publish the parked A turn that calls B while retaining A-owned capability authority.
    pub fn portable_capability_call_source(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityCallSource,
            required_domain: Some(domain),
        }
    }

    /// Transfer one generated owner and borrow into a retaining matrix provider.
    pub fn portable_capability_matrix_source(
        domain: V8CompatibilityDomainId,
        source_identity: impl Into<String>,
    ) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityMatrixSource {
                source_identity: source_identity.into(),
            },
            required_domain: Some(domain),
        }
    }

    /// Receive bootstrap claims and own the source-side stream-control turn.
    pub fn portable_capability_matrix_stream_controller(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityMatrixStreamController,
            required_domain: Some(domain),
        }
    }

    /// Issue matrix claims into an independent stream-control generation.
    pub fn portable_capability_matrix_stream_bootstrap(
        domain: V8CompatibilityDomainId,
        source_identity: impl Into<String>,
    ) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityMatrixStreamBootstrap {
                source_identity: source_identity.into(),
            },
            required_domain: Some(domain),
        }
    }

    /// Transfer real capability and stream claims to another V8 actor.
    pub fn portable_capability_call_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityCallConsumer {
                request: "capability",
            },
            required_domain: Some(domain),
        }
    }

    /// Exercise one typed callback failure across the parked V8 cycle.
    pub fn portable_capability_call_failure(
        domain: V8CompatibilityDomainId,
        request: &'static str,
    ) -> Self {
        Self {
            workload: V8Workload::PortableCapabilityCallConsumer { request },
            required_domain: Some(domain),
        }
    }

    /// Dispatch one generated portable Event query from an exact V8 plugin.
    pub fn portable_event_query_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::Success,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated portable waterfall whose tail executes in this V8 generation.
    pub fn portable_event_waterfall_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::Success,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated portable waterfall and retain a structured listener failure.
    pub fn portable_event_waterfall_listener_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::ListenerFailure,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated waterfall and retain the selected listener's codec failure.
    pub fn portable_event_waterfall_listener_codec(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::ListenerCodec,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated waterfall and retain the selected listener's panic.
    pub fn portable_event_waterfall_listener_panic(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::ListenerPanic,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated waterfall whose Around provider proves typed second-use refusal.
    pub fn portable_event_waterfall_next_already_used(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::NextAlreadyUsed,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated portable waterfall whose guest tail throws at runtime.
    pub fn portable_event_waterfall_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::RuntimeThrow,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated portable waterfall whose tail returns a domain failure.
    pub fn portable_event_waterfall_domain_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::DomainFailure,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Run a generated portable waterfall whose tail violates its output schema.
    pub fn portable_event_waterfall_codec_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventWaterfallConsumer {
                mode: V8PortableWaterfallMode::CodecFailure,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Hold a generated portable waterfall tail for cancellation tests.
    #[cfg(feature = "test-support")]
    pub fn portable_event_waterfall_checkpoint(
        domain: V8CompatibilityDomainId,
    ) -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::PortableEventWaterfallConsumer {
                    mode: V8PortableWaterfallMode::Pending,
                    checkpoint: Some(checkpoint.clone()),
                },
                required_domain: Some(domain),
            },
            checkpoint,
        )
    }

    /// Dispatch with an incompatible generated Event contract.
    pub fn portable_event_contract_mismatch(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::ContractMismatch,
            },
            required_domain: Some(domain),
        }
    }

    /// Dispatch to a responder returning a generated domain failure.
    pub fn portable_event_domain_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::DomainFailure,
            },
            required_domain: Some(domain),
        }
    }

    /// Dispatch to a responder that panics.
    pub fn portable_event_listener_panic(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::ListenerPanic,
            },
            required_domain: Some(domain),
        }
    }

    /// Reject an invalid JavaScript argument through the generated codec.
    pub fn portable_event_codec_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::CodecFailure,
            },
            required_domain: Some(domain),
        }
    }

    /// Send a graph-malformed packet through the Host op so Core performs the rejection.
    pub fn portable_event_core_packet_failure(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::CoreInvalidPacket,
            },
            required_domain: Some(domain),
        }
    }

    /// Call the Host op with an actor-side Context identity that does not exist.
    pub fn portable_event_missing_context(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventQueryConsumer {
                mode: V8PortableEventMode::MissingContext,
            },
            required_domain: Some(domain),
        }
    }

    /// Register one generated portable Event query listener from V8.
    pub fn portable_event_query_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::Query,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a generated query listener whose plain JavaScript throw remains a Core panic.
    pub fn portable_event_query_panic_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::QueryPanic,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a generated query listener with a deliberately closed actor command port.
    #[cfg(feature = "test-support")]
    pub fn portable_event_unavailable_query_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::UnavailableQuery,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a generated Around listener with a deliberately closed actor command port.
    #[cfg(feature = "test-support")]
    pub fn portable_event_unavailable_around_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::UnavailableAround,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a generated query listener whose actor drops the completion reply.
    #[cfg(feature = "test-support")]
    pub fn portable_event_closed_query_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::ClosedQuery,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a generated Around listener whose actor drops the completion reply.
    #[cfg(feature = "test-support")]
    pub fn portable_event_closed_around_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::ClosedAround,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a generated portable Event Observer or Mapper from V8.
    pub fn portable_event_plain_listener(domain: V8CompatibilityDomainId, mapper: bool) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: if mapper {
                    V8PortableEventListenerMode::Mapper
                } else {
                    V8PortableEventListenerMode::Observer
                },
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register a query listener whose Promise remains pending until its
    /// Core-owned invocation is cancelled.
    pub fn portable_event_pending_query_listener(
        domain: V8CompatibilityDomainId,
    ) -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::PortableEventListener {
                    mode: V8PortableEventListenerMode::PendingQuery,
                    checkpoint: Some(checkpoint.clone()),
                },
                required_domain: Some(domain),
            },
            checkpoint,
        )
    }

    /// Register one generated portable Event Around listener from V8.
    pub fn portable_event_around_listener(
        domain: V8CompatibilityDomainId,
        double_next: bool,
    ) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: if double_next {
                    V8PortableEventListenerMode::AroundDoubleNext
                } else {
                    V8PortableEventListenerMode::Around
                },
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register an Around listener that explicitly consumes its exact Core registration.
    pub fn portable_event_controlled_around_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::ControlledAround,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register an Around listener and probe the previous generation's opaque control on restart.
    pub fn portable_event_restart_probe_listener(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableEventListener {
                mode: V8PortableEventListenerMode::RestartProbe,
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Register an Around listener that pauses after its generated Next tail.
    #[cfg(feature = "test-support")]
    pub fn portable_event_pending_around_listener(
        domain: V8CompatibilityDomainId,
    ) -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::PortableEventListener {
                    mode: V8PortableEventListenerMode::PendingAround,
                    checkpoint: Some(checkpoint.clone()),
                },
                required_domain: Some(domain),
            },
            checkpoint,
        )
    }

    /// Resolve the generated portable Service with a deliberately different
    /// binary contract identity. Core must refuse before provider work.
    pub fn portable_service_contract_mismatch(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableServiceConsumer {
                checkpoint: None,
                request_text: "v8",
                mismatch: true,
            },
            required_domain: Some(domain),
        }
    }

    /// Pause one portable consumer after its first calls while retaining the
    /// resolved occurrence. Acceptance tests use this to replace the provider
    /// before the same active JavaScript generation invokes again.
    #[cfg(feature = "test-support")]
    pub fn portable_service_consumer_checkpoint(
        domain: V8CompatibilityDomainId,
    ) -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::PortableServiceConsumer {
                    checkpoint: Some(checkpoint.clone()),
                    request_text: "v8",
                    mismatch: false,
                },
                required_domain: Some(domain),
            },
            checkpoint,
        )
    }

    /// Invoke the fixture request that keeps a real Wasm provider in flight.
    #[cfg(feature = "test-support")]
    pub fn portable_service_consumer_pending_wasm(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::PortableServiceConsumer {
                checkpoint: None,
                request_text: "spin-wasm-provider",
                mismatch: false,
            },
            required_domain: Some(domain),
        }
    }

    /// Publish the generated echo portable Service from one exact V8 plugin.
    pub fn portable_service_provider(
        domain: V8CompatibilityDomainId,
        label: impl Into<String>,
    ) -> Self {
        Self {
            workload: V8Workload::PortableServiceProvider {
                label: label.into(),
                checkpoint: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Pause one generated provider callback inside the dedicated actor.
    #[cfg(feature = "test-support")]
    pub fn portable_service_provider_checkpoint(
        domain: V8CompatibilityDomainId,
        label: impl Into<String>,
    ) -> (Self, V8ActorBarrier) {
        let checkpoint = V8ActorBarrier::new();
        (
            Self {
                workload: V8Workload::PortableServiceProvider {
                    label: label.into(),
                    checkpoint: Some(checkpoint.clone()),
                },
                required_domain: Some(domain),
            },
            checkpoint,
        )
    }

    /// Register the official mixin projection in this Compatibility Domain.
    pub fn mixin_configured_inject_mixin(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::Mixin,
            },
            required_domain: Some(domain),
        }
    }

    /// Publish both required Services used by the configured-inject consumer.
    pub fn mixin_configured_inject_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::Provider,
            },
            required_domain: Some(domain),
        }
    }

    /// Publish the optional Service observed only through `Context.get()`.
    pub fn mixin_configured_inject_optional_provider(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::OptionalProvider,
            },
            required_domain: Some(domain),
        }
    }

    /// Run the official configured required and undeclared optional consumer.
    pub fn mixin_configured_inject_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::Consumer,
            },
            required_domain: Some(domain),
        }
    }

    /// Run the official array-shaped required dependency declaration.
    pub fn mixin_configured_inject_array_consumer(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::ArrayConsumer,
            },
            required_domain: Some(domain),
        }
    }

    /// Register and manually withdraw one official mixin Effect.
    pub fn mixin_configured_inject_manual_mixin(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::ManualMixin,
            },
            required_domain: Some(domain),
        }
    }

    /// Fail after mixin registration to exercise exact generation rollback.
    pub fn mixin_configured_inject_failing_mixin(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::FailingMixin,
            },
            required_domain: Some(domain),
        }
    }

    /// Attempt one multi-property mixin whose later target conflicts atomically.
    pub fn mixin_configured_inject_conflicting_mixin(domain: V8CompatibilityDomainId) -> Self {
        Self {
            workload: V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::ConflictingMixin,
            },
            required_domain: Some(domain),
        }
    }

    /// Start one manifest-resolved package module through the common adapter.
    pub fn package_module_plugin(
        domain: V8CompatibilityDomainId,
        package: V8PackageModulePlugin,
    ) -> Self {
        Self {
            workload: V8Workload::PackageModulePlugin(package),
            required_domain: Some(domain),
        }
    }

    /// Publish the Loader catalog required by unchanged Loader-aware plugins.
    pub fn loader_catalog_provider(
        domain: V8CompatibilityDomainId,
        entries: Vec<V8LoaderCatalogEntry>,
    ) -> Self {
        Self::loader_catalog_provider_with_environment(domain, entries, serde_json::Map::new())
    }

    /// Publish Loader plus immutable values supplied by the selected host profile.
    pub fn loader_catalog_provider_with_environment(
        domain: V8CompatibilityDomainId,
        entries: Vec<V8LoaderCatalogEntry>,
        environment: serde_json::Map<String, serde_json::Value>,
    ) -> Self {
        Self {
            workload: V8Workload::LoaderCatalogProvider {
                entries,
                environment,
                managed: None,
                builtins: Vec::new(),
                package_service: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Publish Loader with an exact Core-owned managed occurrence authority.
    pub fn managed_loader_catalog_provider(
        domain: V8CompatibilityDomainId,
        entries: Vec<V8LoaderCatalogEntry>,
        environment: serde_json::Map<String, serde_json::Value>,
        managed: V8ManagedLoaderBridge,
    ) -> Self {
        Self::managed_loader_catalog_provider_with_builtins(
            domain,
            entries,
            environment,
            managed,
            Vec::new(),
        )
    }

    /// Publish Loader with exact managed occurrences and ambient builtins.
    pub fn managed_loader_catalog_provider_with_builtins(
        domain: V8CompatibilityDomainId,
        entries: Vec<V8LoaderCatalogEntry>,
        environment: serde_json::Map<String, serde_json::Value>,
        managed: V8ManagedLoaderBridge,
        builtins: Vec<V8LoaderBuiltinEntry>,
    ) -> Self {
        Self {
            workload: V8Workload::LoaderCatalogProvider {
                entries,
                environment,
                managed: Some(managed),
                builtins,
                package_service: None,
            },
            required_domain: Some(domain),
        }
    }

    /// Give the foreground Loader the same package lookup as the Bun backend.
    pub fn with_catalog_package_service(
        mut self,
        upstream: &Path,
        profile: &Path,
        roots: &BTreeMap<&str, &Path>,
    ) -> Self {
        if let V8Workload::LoaderCatalogProvider {
            package_service, ..
        } = &mut self.workload
        {
            *package_service = Some(serde_json::json!([upstream, profile, roots]));
        }
        self
    }

    /// Publish the launcher command-line services required by unchanged app profiles.
    pub fn cmdline_provider(domain: V8CompatibilityDomainId, args: Vec<String>) -> Self {
        Self {
            workload: V8Workload::CmdlineProvider(args),
            required_domain: Some(domain),
        }
    }

    /// Materialize this unchanged component's required Service declarations.
    pub fn inject(&self) -> InjectSpec {
        let required: &[&str] = match self.workload {
            V8Workload::ServiceReentry { consumer: true, .. } => &["fixture.reentry-object"],
            V8Workload::ServiceObjectIdentity { consumer: true, .. } => &["fixture.shared-object"],
            V8Workload::ServiceValueShapes { consumer: true, .. } => &[
                "fixture.callable-service",
                "fixture.class-service",
                "fixture.symbol-service",
            ],
            V8Workload::ServiceWithdrawalReplacement { consumer: true, .. } => {
                &["fixture.withdrawal-replacement"]
            }
            V8Workload::MixinConfiguredInject {
                role: V8MixinInjectRole::Consumer | V8MixinInjectRole::ArrayConsumer,
            } => &["fixture.required-service", "fixture.mixin-source"],
            _ => &[],
        };
        let mut inject = InjectSpec::none();
        for name in required {
            inject = cordis_core::__internal::require_executor_local(
                inject,
                ServiceName::new(*name),
                crate::v8_host::service_contract(),
            );
        }
        inject
    }
}

#[derive(Clone, Debug)]
pub(super) enum V8Workload {
    SelectedFixture,
    EventModes,
    Bail,
    Waterfall,
    WaterfallFailure,
    ListenerRouting,
    ListenerRoutingFailure,
    #[cfg(feature = "test-support")]
    ListenerRoutingSendFailure,
    NestedMutation,
    NestedMutationFailure,
    AroundNext,
    AroundNextDoubleFailure,
    AroundNextStaleFailure,
    EventErrors,
    EventErrorsFailure,
    GuestThrow,
    InfiniteLoop {
        checkpoint: Option<V8ActorBarrier>,
        sync_listener: bool,
    },
    ActorCrash,
    ModuleIdentity {
        fail: bool,
    },
    TlaDynamic {
        deny: bool,
    },
    PrivateCordisImport,
    SharedModuleIdentity {
        label: String,
        fail: bool,
    },
    VirtualCordis {
        fail: bool,
    },
    LoaderCatalogProvider {
        entries: Vec<V8LoaderCatalogEntry>,
        environment: serde_json::Map<String, Value>,
        managed: Option<V8ManagedLoaderBridge>,
        builtins: Vec<V8LoaderBuiltinEntry>,
        package_service: Option<Value>,
    },
    CmdlineProvider(Vec<String>),
    PackageModulePlugin(V8PackageModulePlugin),
    FunctionPlugin {
        fail: bool,
    },
    ComponentPlugin {
        shape: V8ComponentShape,
        fail: bool,
    },
    ContextProxyPlugin {
        shape: V8ComponentShape,
        fail: bool,
    },
    ContextConstruction {
        fail: bool,
    },
    ChildRegistry {
        fail: bool,
    },
    ChildUpdateReplace,
    ChildSelfDispose,
    ChildLifecycleCleanup,
    PromiseEffects(V8PromiseEffectMode),
    #[cfg(feature = "test-support")]
    T109InfiniteDisposer {
        checkpoint: V8ActorBarrier,
    },
    IteratorEffects(V8IteratorEffectMode),
    ConfigStandardSchema {
        shape: V8ComponentShape,
        scenario: V8ConfigScenario,
    },
    ErrorShapes,
    SourceMapDiagnostics,
    ServiceReentry {
        consumer: bool,
        portable_facade: bool,
    },
    ServiceObjectIdentity {
        consumer: bool,
        fail: bool,
    },
    ServiceValueShapes {
        consumer: bool,
        fail: bool,
    },
    ServiceWithdrawalReplacement {
        consumer: bool,
        fail: bool,
    },
    PortableServiceConsumer {
        checkpoint: Option<V8ActorBarrier>,
        request_text: &'static str,
        mismatch: bool,
    },
    PortableServiceProvider {
        label: String,
        checkpoint: Option<V8ActorBarrier>,
    },
    PortableCapability,
    PortableCapabilityRetained,
    PortableCapabilityCallProvider,
    PortableCapabilityMatrixProvider,
    PortableCapabilityCallSource,
    PortableCapabilityMatrixSource {
        source_identity: String,
    },
    PortableCapabilityMatrixStreamController,
    PortableCapabilityMatrixStreamBootstrap {
        source_identity: String,
    },
    PortableCapabilityCallConsumer {
        request: &'static str,
    },
    PortableEventQueryConsumer {
        mode: V8PortableEventMode,
    },
    PortableEventWaterfallConsumer {
        mode: V8PortableWaterfallMode,
        checkpoint: Option<V8ActorBarrier>,
    },
    PortableEventListener {
        mode: V8PortableEventListenerMode,
        checkpoint: Option<V8ActorBarrier>,
    },
    MixinConfiguredInject {
        role: V8MixinInjectRole,
    },
}

#[derive(Clone, Copy, Debug)]
pub(super) enum V8PortableEventMode {
    Success,
    ContractMismatch,
    DomainFailure,
    ListenerPanic,
    CodecFailure,
    CoreInvalidPacket,
    MissingContext,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum V8PortableWaterfallMode {
    Success,
    ListenerFailure,
    ListenerCodec,
    ListenerPanic,
    NextAlreadyUsed,
    DomainFailure,
    CodecFailure,
    RuntimeThrow,
    #[cfg(feature = "test-support")]
    Pending,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum V8PortableEventListenerMode {
    Observer,
    Mapper,
    Query,
    QueryPanic,
    PendingQuery,
    Around,
    AroundDoubleNext,
    ControlledAround,
    RestartProbe,
    #[cfg(feature = "test-support")]
    UnavailableQuery,
    #[cfg(feature = "test-support")]
    UnavailableAround,
    #[cfg(feature = "test-support")]
    ClosedQuery,
    #[cfg(feature = "test-support")]
    ClosedAround,
    #[cfg(feature = "test-support")]
    PendingAround,
}

#[derive(Clone, Copy, Debug)]
pub(super) enum V8MixinInjectRole {
    Mixin,
    Provider,
    OptionalProvider,
    Consumer,
    ArrayConsumer,
    ManualMixin,
    FailingMixin,
    ConflictingMixin,
}

impl V8MixinInjectRole {
    pub(super) fn fixture_key(self) -> &'static str {
        match self {
            Self::Mixin => "mixinPlugin",
            Self::Provider => "provider",
            Self::OptionalProvider => "optionalProvider",
            Self::Consumer => "consumer",
            Self::ArrayConsumer => "arrayConsumer",
            Self::ManualMixin => "manualMixinPlugin",
            Self::FailingMixin => "mixinPlugin",
            Self::ConflictingMixin => "partialConflictMixinPlugin",
        }
    }
}
