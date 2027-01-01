//! Zero-VM wire projections and shared constants for JavaScript plugin backends.

use std::collections::BTreeMap;
use std::path::PathBuf;

use cordis_core::__internal::{PortableCapabilityError, PortableCapabilitySnapshot};
use cordis_core::event::{DispatchError, InvocationFailureKind, PortableEventContract};
use cordis_core::service::{
    PortableContract, PortableFailureReceipt, PortableServiceError,
    PortableValueNode, ServiceName, ValuePacket,
};
use cordis_foreign::{PortableEventDispatchError, PortableWaterfallSuspensionError};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum allowed size of a JavaScript plugin manifest in bytes (`2 MiB`).
pub const MAX_JS_MANIFEST_BYTES: usize = 0x0020_0000;

/// Maximum allowed size of a JavaScript filesystem payload in bytes (`16 MiB`).
pub const MAX_JS_FS_BYTES: usize = 0x0100_0000;

/// Embedded JS helper source for package service routing.
pub const DSH_PACKAGE_SERVICE_MJS: &str = include_str!("dsh_package_service.mjs");

/// Resolved package route pair `(root, entry)` for JS profile activation.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProfilePackageRoute {
    /// `root` field.
    pub root: PathBuf,
    /// `entry` field.
    pub entry: PathBuf,
}

/// Optional per-package dependency allowlist keyed by package root path.
pub type BunPackageDependencies = BTreeMap<PathBuf, Option<Vec<String>>>;

/// Typed error returned by wire projection decoding and validation.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct WireProjectionError {
    /// `kind` field.
    pub kind: &'static str,
    /// `message` field.
    pub message: String,
}

impl WireProjectionError {
    /// Constructs a type-error projection failure.
    pub fn type_error(message: impl Into<String>) -> Self {
        Self {
            kind: "type_error",
            message: message.into(),
        }
    }

    /// Constructs a generic projection failure.
    pub fn generic(message: impl Into<String>) -> Self {
        Self {
            kind: "generic",
            message: message.into(),
        }
    }
}

mod wire_projections;
pub use wire_projections::*;
