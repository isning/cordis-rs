//! Experimental language-neutral plugin executor seam.
//!
//! The crate is intentionally empty unless the `experimental-foreign` feature
//! is enabled. Even then, a foreign plugin is only an adapter over the ordinary
//! [`cordis_core::Plugin`] and [`cordis_core::PreparedPlugin`] lifecycle. No
//! executor-owned runtime truth is introduced here.

#![cfg_attr(docsrs, feature(doc_cfg))]

#[cfg(feature = "experimental-foreign")]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod foreign;

#[cfg(feature = "experimental-foreign")]
#[cfg_attr(docsrs, doc(cfg(feature = "experimental-foreign")))]
mod portable_native;

#[cfg(feature = "experimental-foreign")]
pub use foreign::{
    ExecutorFuture, ForeignChildSpawnError, ForeignChildSpawnOutcome, ForeignContext,
    ForeignContextError, ForeignEventRegistrationError, ForeignFiberProjection,
    ForeignGenerationHandle, ForeignHandleError, ForeignInstance, ForeignMixinError,
    ForeignMixinProjection, ForeignMixinRegistration, ForeignPlugin, ForeignPluginError,
    ForeignPortableEventRegistrationAttempt, ForeignPortableWaterfallProgress,
    ForeignPortableWaterfallSuspension, ForeignPortableWaterfallTail, PluginExecutor,
    PortableEventDispatchError, PortableWaterfallSuspensionError, PreparedForeignDefinition,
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
    NativePortableEventError, NativePortableNext, NativePortableService, NativePortableServiceRef,
    NativePortableStartedOperation, NativePortableStreamReceiver, NativePortableStreamSender,
    NativePortableTerminalReceipt,
};

/// Experimental same-process Bun actor.
#[cfg(all(feature = "embedded-bun", target_os = "linux"))]
pub mod embedded_bun;
