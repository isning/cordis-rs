//! Native dynamic-library runtime backend (`stabby-v1` and `c-abi-v1`) for Cordis.

#[cfg(not(target_arch = "wasm32"))]
pub mod backend;
#[cfg(not(target_arch = "wasm32"))]
mod c_abi_executor;
#[cfg(not(target_arch = "wasm32"))]
mod library_staging;
#[cfg(not(target_arch = "wasm32"))]
pub mod runtime_store;
#[cfg(not(target_arch = "wasm32"))]
mod stabby_executor;

#[cfg(not(target_arch = "wasm32"))]
pub use backend::NativeBackend;
#[cfg(not(target_arch = "wasm32"))]
pub use c_abi_executor::{
    CAbiDefinition, CAbiExecutor, CAbiInstance, CAbiLibrarySource, CAbiLoadError, CAbiPathSource,
    CordisAllocFn, CordisFreeFn, CordisHostCallFn, CordisHostContext, CordisPluginEntryFn,
    CordisServiceDispatchFn, LoadedCAbiLibrary, PreparedCAbiDefinition,
};
#[cfg(not(target_arch = "wasm32"))]
pub use library_staging::{
    NativeUnloadPolicy, StagePolicy, StagedFileLease, stage_dynamic_library_bytes_lease,
    stage_dynamic_library_lease,
};
#[cfg(not(target_arch = "wasm32"))]
pub use runtime_store::{
    AbiHashInputs, GcReport, PreloadedRuntime, RuntimeArchive, RuntimeCacheKey, RuntimeDeps,
    RuntimeFetcher, RuntimeStore, RuntimeStoreError, SdkMetaCrateEntry, SdkMetaManifest,
};
#[cfg(not(target_arch = "wasm32"))]
pub use stabby_executor::{
    HostOwnedAbiBytes, StabbyBridgeHandle, StabbyDefinition, StabbyExecutor, StabbyInstance,
    StabbyLoadError, StabbyLoadOptions, install_native_bridge,
};

#[cfg(all(test, not(miri)))]
#[path = "../../../tests/support/harness.rs"]
pub(crate) mod test_harness;
