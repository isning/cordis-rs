//! Disposable V8 compatibility-domain proof for `cordis-js-4rc13-exact`.
//!
//! This crate deliberately implements only selected prototype fixture slices.
//! It is not the exact profile: the committed deviation matrix is the authority
//! for unimplemented rows.

/// Hard ceiling (`2 MiB`) for JS `package.json` manifest files and source maps.
pub const MAX_JS_MANIFEST_BYTES: usize = 0x0020_0000;

/// Hard ceiling (`16 MiB`) for JS source modules, host filesystem reads, and OS FD reads.
pub const MAX_JS_FS_BYTES: usize = 0x0100_0000;

#[cfg(any(feature = "v8", feature = "bun-catalog"))]
use cordis_core::__internal::PortableCapabilityError;
#[cfg(feature = "v8")]
use cordis_core::__internal::PortableCapabilitySnapshot;
#[cfg(any(feature = "v8", feature = "bun-catalog"))]
use cordis_core::event::{DispatchError, InvocationFailureKind, PortableEventContract};
#[cfg(any(feature = "v8", feature = "bun-catalog"))]
use cordis_core::service::{
    PortableContract, PortableFailureReceipt, PortableServiceEndpoint, PortableServiceError,
    PortableServiceFailure, PortableServiceFuture, PortableServiceRef, PortableValueNode,
    ServiceName, ValuePacket,
};
#[cfg(any(feature = "v8", feature = "bun-catalog"))]
use cordis_executor::{PortableEventDispatchError, PortableWaterfallSuspensionError};
#[cfg(any(feature = "v8", feature = "bun-catalog"))]
use serde::{Deserialize, Serialize};

#[cfg(any(feature = "v8", feature = "bun-catalog"))]
mod wire_projections;
#[cfg(any(feature = "v8", feature = "bun-catalog"))]
use wire_projections::*;

#[cfg(feature = "v8")]
pub mod permissions;

#[cfg(feature = "v8")]
mod v8_host;
#[cfg(feature = "v8")]
pub use v8_host::*;

#[cfg(all(feature = "bun-catalog", not(target_os = "linux")))]
compile_error!("the embedded Bun Host requires Linux");

#[cfg(all(feature = "bun-catalog", target_os = "linux"))]
mod bun_runtime;
#[cfg(all(feature = "bun-catalog", target_os = "linux"))]
pub use bun_runtime::BunRuntime;
#[cfg(all(feature = "bun-catalog", target_os = "linux"))]
#[doc(hidden)]
pub use bun_runtime::bun_ffi_boundary;

#[cfg(all(
    feature = "foreground",
    any(feature = "v8", all(feature = "bun-catalog", target_os = "linux"))
))]
mod dsh_web;
#[cfg(all(
    feature = "foreground",
    any(feature = "v8", all(feature = "bun-catalog", target_os = "linux"))
))]
pub use dsh_web::{DshManagedPlan, DshWebComposition, DshWebRow};
