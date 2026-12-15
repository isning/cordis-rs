//! Experimental language-neutral plugin executor seam.
//!
//! The crate is intentionally empty unless the `experimental-foreign` feature
//! is enabled. Even then, a foreign plugin is only an adapter over the ordinary
//! [`cordis_core::Plugin`] and [`cordis_core::PreparedPlugin`] lifecycle. No
//! executor-owned runtime truth is introduced here.

#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(feature = "experimental-foreign")]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod async_boundary;

#[cfg(feature = "experimental-foreign")]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod dual_lane;

#[cfg(feature = "experimental-foreign")]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod foreign;

#[cfg(feature = "experimental-foreign")]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod portable_native;

#[cfg(feature = "experimental-foreign")]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod stream;

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod c_abi_executor;

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod library_staging;

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
pub mod runtime_store;

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod sandbox;

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod stabby_executor;

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod wasm_executor;

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
pub mod wasi_permissions;

#[cfg(feature = "experimental-foreign")]
pub use async_boundary::{
    BoundaryError, BoundaryPhase, GuestCancelFn, GuestPollFn, HostAsyncScope, HostDrivenFuture,
    HostTaskHandle, PanicSafeFuture, catch_boundary_panic, normalize_panic_payload,
};

#[cfg(feature = "experimental-foreign")]
pub use dual_lane::{
    AbiTypeReportCache, BoundCodecService, CodecId, CodecNegotiationError, CodecRequest,
    CodecResponse, CodecServiceError, CodecSet, ContractFingerprint, ExecutorCleanupError,
    NativeAbiContract, RetainedServicePublication,
    NativeAbiError, NativeAbiPublication, NativeAbiRef, NativeAbiTable, PortableCodecCache,
    bind_codec_service, bind_codec_service_sync, provide_codec_service,
};

#[cfg(feature = "experimental-foreign")]
pub use foreign::{
    DomainLease, ExecutorFuture, ForeignChildSpawnError, ForeignChildSpawnOutcome, ForeignContext,
    ForeignContextError, ForeignEventRegistrationError, ForeignFiberProjection,
    ForeignGenerationHandle, ForeignHandleError, ForeignInstance, ForeignMixinError,
    ForeignWireDispatchError,
    ForeignMixinProjection, ForeignMixinRegistration, ForeignPlugin, ForeignPluginError,
    ForeignPortableEventRegistrationAttempt, ForeignPortableWaterfallProgress,
    ForeignPortableWaterfallSuspension, ForeignPortableWaterfallTail, PluginExecutor,
    LazyRuntimeDomain, PortableEventDispatchError, PortableWaterfallSuspensionError,
    PreparedForeignDefinition, RuntimeDomain,
};

#[cfg(feature = "experimental-foreign")]
pub use portable_native::{
    NativePortableAdmittedCall, NativePortableCallError, NativePortableCallService,
    NativePortableCapability, NativePortableCapabilityCleanup, NativePortableCapabilityContextExt,
    NativePortableCapabilityEnvelope, NativePortableCapabilityEnvelopeAttachFailure,
    NativePortableCapabilityEnvelopeTakeFailure, NativePortableCapabilityError,
    NativePortableCapabilityIntoEnvelopeFailure, NativePortableCapabilityOwned,
    NativePortableCapabilityRef, NativePortableCapabilityTransfer,
    NativePortableCapabilityTransferFailure, NativePortableCodecError, NativePortableContextExt,
    NativePortableEnvelopeCallFailure, NativePortableEvent, NativePortableEventContextExt,
    NativePortableEventError,
    NativePortableNext, NativePortableService, NativePortableServiceRef,
    NativePortableStartedOperation, NativePortableStreamReceiver, NativePortableStreamSender,
    NativePortableTerminalReceipt,
};

#[cfg(feature = "experimental-foreign")]
pub use stream::{
    CordisStreamError, CordisStreamHub, CordisStreamLimits, CordisStreamRx, CordisStreamTx,
};

/// Experimental same-process Bun actor.
#[cfg(all(feature = "embedded-bun", target_os = "linux"))]
pub mod embedded_bun;

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
pub use c_abi_executor::{
    CAbiDefinition, CAbiExecutor, CAbiInstance, CAbiLoadError, CAbiUnloadPolicy,
    CordisAllocFn, CordisFreeFn, CordisHostCallFn, CordisHostContext, CordisPluginEntryFn,
    CordisServiceDispatchFn, LoadedCAbiLibrary, PreparedCAbiDefinition,
};

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
pub use sandbox::{
    CircuitBreaker, CircuitBreakerConfig, CircuitBreakerOpen, CircuitBreakerState, CircuitPermit,
    ExecutionGuard, ExecutorMetrics, ExecutorMetricsSnapshot, WasmAllocationMode,
    WasmResourceLimits,
};

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
pub use library_staging::{NativeUnloadPolicy, StagePolicy, StagedFileLease};

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
pub use runtime_store::{
    AbiHashInputs, GcReport, PreloadedRuntime, RuntimeArchive, RuntimeCacheKey, RuntimeDeps,
    RuntimeFetcher, RuntimeStore,
    RuntimeStoreError, SdkMetaCrateEntry, SdkMetaManifest, compute_sha256_hex,
};

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
pub use stabby_executor::{
    HostOwnedAbiBytes, StabbyBridgeHandle, StabbyDefinition, StabbyExecutor, StabbyInstance,
    StabbyLoadError, StabbyLoadOptions, StabbyUnloadPolicy, install_native_bridge,
};

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
pub use cordis_bundle::WasmBundleExtension;
#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
pub use wasm_executor::{
    CORDIS_WIT_PACKAGE, RehydrateError, WasmArtifactKind, WasmCapabilityGrant,
    WasmComponentDefinition, WasmComponentInstance, WasmLoadError, WasmtimeExecutor,
    detect_wasm_artifact_kind,
};

#[cfg(all(feature = "experimental-foreign", not(target_arch = "wasm32")))]
pub use wasi_permissions::{
    PermissionedWasmStoreState, build_confined_wasi_ctx, check_wasi_socket_addr,
    check_wasm_outbound_connect, link_permissioned_host_imports,
};
