//! The thread-affine control VM used to drive embedded Bun Workers.
//!
//! Configure the startup-linked library with `CORDIS_BUN_EMBED_LIB_DIR`
//! at build time. Deployment must make that library visible to the ELF loader.

#[cfg(not(cordis_bun_linked))]
use std::ffi::CStr;
#[cfg(not(cordis_bun_linked))]
use std::path::Path;

/// Failure from the native actor or its command queue.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum Error {
    /// No startup-linked Bun library was configured at build time.
    #[error("set CORDIS_BUN_EMBED_LIB_DIR when building with embedded-bun")]
    LibraryUnavailable,
    /// The native bootstrap currently supports one control VM per process.
    #[error("an embedded Bun control domain already exists")]
    DomainInUse,
    /// The native engine refused the operation.
    #[error("Bun {operation} returned status {status}")]
    Native {
        /// Operation that returned the failure.
        operation: &'static str,
        /// ABI status.
        status: i32,
    },
    /// The actor stopped before accepting or completing the command.
    #[error("Bun actor unavailable")]
    Unavailable,
    /// The actor thread could not be started.
    #[error("could not start Bun actor: {0}")]
    Spawn(String),
    /// The module path contained an interior NUL.
    #[error("Bun module path contains an interior NUL")]
    InvalidPath,
}

mod linked;

#[cfg(cordis_bun_linked)]
pub use linked::{Domain, Vm};

#[cfg(not(cordis_bun_linked))]
/// Build-time diagnostic when Bun was requested without a linked native library.
pub struct Domain {
    _private: (),
}

#[cfg(not(cordis_bun_linked))]
impl Domain {
    /// Reports that a Bun native library is required by this build.
    pub fn start() -> Result<Self, Error> {
        Err(Error::LibraryUnavailable)
    }

    /// Reports that a Bun native library is required by this build.
    pub async fn import(&self, _: &Path) -> Result<(), Error> {
        Err(Error::LibraryUnavailable)
    }

    /// Reports that a Bun native library is required by this build.
    pub async fn call_i32(&self, _: &'static CStr, _: i32) -> Result<i32, Error> {
        Err(Error::LibraryUnavailable)
    }
    /// Reports that a Bun native library is required by this build.
    pub async fn call_payload(
        &self,
        _: &'static CStr,
        _: i32,
        _: std::sync::Arc<str>,
    ) -> Result<i32, Error> {
        Err(Error::LibraryUnavailable)
    }

    /// Reports that a Bun native library is required by this build.
    pub async fn run<R: Send + 'static>(
        &self,
        _: impl FnOnce(&mut Vm) -> Result<R, Error> + Send + 'static,
    ) -> Result<R, Error> {
        Err(Error::LibraryUnavailable)
    }

    /// Reports that a Bun native library is required by this build.
    pub async fn start_async() -> Result<Self, Error> {
        Err(Error::LibraryUnavailable)
    }

    /// Reports that a Bun native library is required by this build.
    pub fn close(self) -> Result<(), Error> {
        Err(Error::LibraryUnavailable)
    }

    /// Reports that a Bun native library is required by this build.
    pub async fn close_async(self) -> Result<(), Error> {
        Err(Error::LibraryUnavailable)
    }
}

#[cfg(not(cordis_bun_linked))]
/// Thread-affine control VM handle in a build without a Bun library.
pub struct Vm {
    _private: std::marker::PhantomData<std::rc::Rc<()>>,
}

#[cfg(not(cordis_bun_linked))]
impl Vm {
    /// Reports that a Bun native library is required by this build.
    pub fn import(&mut self, _: &Path) -> Result<(), Error> {
        Err(Error::LibraryUnavailable)
    }

    /// Reports that a Bun native library is required by this build.
    pub fn call_i32(&mut self, _: &CStr, _: i32) -> Result<i32, Error> {
        Err(Error::LibraryUnavailable)
    }

    /// Reports that a Bun native library is required by this build.
    pub fn call_payload(&mut self, _: &CStr, _: i32, _: &str) -> Result<i32, Error> {
        Err(Error::LibraryUnavailable)
    }
}

mod child;
mod projections;
pub use projections::{
    BunServiceLookupTag, BunServicePublishStatus, BunServiceSetStatus, Projection, ProjectionError,
    WorkerProjections, service_contract,
};

mod worker;
pub use worker::{WorkerConfig, WorkerDefinition, WorkerError, WorkerExecutor, WorkerInstance};

#[cfg(test)]
mod child_tests;
#[cfg(test)]
mod linked_tests;

impl cordis_foreign::RuntimeDomain for Domain {
    type Error = Error;

    fn start_async() -> cordis_foreign::ExecutorFuture<'static, Result<Self, Self::Error>> {
        Box::pin(Self::start_async())
    }
}

/// Returns `true` when compiled with a startup-linked `libbun-cordis-wake` library.
#[must_use]
pub const fn is_linked() -> bool {
    cfg!(cordis_bun_linked)
}
