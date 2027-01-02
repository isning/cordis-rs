//! Stable FFI ABI contracts shared between `cordis-executor` and
//! `cordis-plugin-sdk`.
//!
//! `cordis-core` never depends on this crate, and this crate maintains a strict
//! **zero-`serde`** dependency boundary across all targets and feature flags.
//!
//! # Architecture
//! 1. [`ffi_util`] (all targets): panic-safe FFI boundary guards (`ffi_guard`,
//!    `ffi_guard_with`, double-panic-proof `drop_panic_payload`,
//!    `bounded_cstr_bytes`, `positive_ffi_u32`).
//! 2. [`bytes`] (all targets): 16-byte-aligned single-slab RC [`bytes::AbiBytes`],
//!    pre-growth bounded [`bytes::AbiBytesWriter`], UTF-8 [`bytes::AbiStr`], and
//!    zero-revalidation [`bytes::ArchivedView`].
//! 3. [`v1`] (all targets): canonical semantic contract (`AbiStatusCode`,
//!    `AbiError`, `AbiOutcome<T>`, `AbiPoll<T>`, `WireCodec`, `CodecMask`,
//!    `BoundaryLimits`, `MAX_STREAM_CREDIT`, `ContractFingerprint`, `LogLevel`,
//!    `AbiContainerDirKind`, `AbiHandleKind`).
//! 4. [`c_abi_v1`] (all targets): 4-symbol thin-waist C ABI constants aligned
//!    1-to-1 with `include/cordis_abi.h` and Core Wasm.
//! 5. [`future`] & [`stabby_v1`] (non-wasm): non-self-referential `FfiWaker`,
//!    lease-pinned `AbiFuture<T>`, and RAII Stabby v4 `AbiHostVtable`.
//! 6. [`core_bridge`] (`core-bridge` feature, non-wasm): `cordis-core` codec
//!    and error conversions plus converged `NativeBridgeOps`.

pub mod bytes;
pub mod ffi_util;
pub mod v1;

include!(concat!(env!("OUT_DIR"), "/cordis_plugin_wit.rs"));

#[cfg(not(target_arch = "wasm32"))]
pub mod future;

#[cfg(not(target_arch = "wasm32"))]
pub mod stabby_v1;

#[cfg(all(feature = "core-bridge", not(target_arch = "wasm32")))]
pub mod core_bridge;

/// Thin-waist C ABI v1 constants shared with `include/cordis_abi.h` and Core Wasm.
pub mod c_abi_v1 {
    use crate::v1::{
        AbiContainerDirKind, AbiHandleKind, AbiStatusCode, CodecMask, LogLevel, WireCodec,
    };

    /// Exported allocator symbol name: `extern "C" fn(len: usize) -> *mut u8`.
    pub const SYMBOL_ALLOC: &str = "cordis_alloc";
    /// Exported deallocator symbol name: `extern "C" fn(ptr: *mut u8, len: usize)`.
    pub const SYMBOL_FREE: &str = "cordis_free";
    /// Exported plugin entry symbol name:
    /// `extern "C" fn(host_ctx: *mut c_void, cfg_ptr: *const u8, cfg_len: usize) -> u32`.
    pub const SYMBOL_ENTRY: &str = "cordis_plugin_entry";
    /// Imported/callback host dispatch symbol name.
    ///
    /// - **Core Wasm import** (5 arguments, implicit host store context):
    ///   `extern "C" fn(op: u32, req_ptr: *const u8, req_len: usize, out_ptr: *mut *mut u8, out_len: *mut usize) -> u32`.
    /// - **Native C ABI callback** (`cordis_thin_host_call_fn`, 6 arguments with leading `host_ctx`):
    ///   `extern "C" fn(host_ctx: *mut c_void, op: u32, req_ptr: *const u8, req_len: usize, out_ptr: *mut *mut u8, out_len: *mut usize) -> u32`.
    pub const SYMBOL_HOST_CALL: &str = "cordis_host_call";
    /// Exported service dispatch symbol name for C/Core-Wasm plugins:
    /// `extern "C" fn(svc_ptr: *const u8, svc_len: usize, codec: u8, req_ptr: *const u8, req_len: usize, out_ptr: *mut *mut u8, out_len: *mut usize) -> u32`.
    pub const SYMBOL_SERVICE_DISPATCH: &str = "cordis_service_dispatch";

    /// Host call opcode: register a portable service name + supported codec bitmask.
    pub const OP_PROVIDE_SERVICE: u32 = 1;
    /// Host call opcode: invoke a portable service with negotiated codec bytes.
    pub const OP_CALL_SERVICE: u32 = 2;
    /// Host call opcode: emit an event payload.
    pub const OP_EMIT_EVENT: u32 = 3;
    /// Host call opcode: register an event observer callback.
    pub const OP_ON_EVENT: u32 = 4;
    /// Host call opcode: log / record diagnostic message.
    pub const OP_LOG: u32 = 5;
    /// Open a bounded cross-boundary stream pair.
    pub const OP_STREAM_OPEN: u32 = 6;
    /// Send a chunk on a bounded cross-boundary stream.
    pub const OP_STREAM_SEND: u32 = 7;
    /// Receive a chunk from a bounded cross-boundary stream.
    pub const OP_STREAM_RECV: u32 = 8;
    /// Close or abort a bounded cross-boundary stream handle.
    pub const OP_STREAM_CLOSE: u32 = 9;
    /// Query whether the host-stamped direct caller holds a custom permission.
    pub const OP_CALLER_HAS_PERMISSION: u32 = 10;
    /// Query a dedicated per-plugin sandbox container directory path.
    pub const OP_CONTAINER_DIR: u32 = 11;

    /// Codec bit/tag for `JSON` (`1 << 0`).
    pub const CODEC_JSON: u8 = WireCodec::Json as u8;
    /// Codec bit/tag for `CBOR` (`1 << 1`).
    pub const CODEC_CBOR: u8 = WireCodec::Cbor as u8;
    /// Codec bit/tag for `rkyv` (`1 << 2`).
    pub const CODEC_RKYV: u8 = WireCodec::Rkyv as u8;
    /// Codec bit/tag for `postcard` (`1 << 3`).
    pub const CODEC_POSTCARD: u8 = WireCodec::Postcard as u8;

    /// Bitmask for all four Rust-supported portable codecs.
    pub const CODEC_MASK_ALL_RUST: u8 = CodecMask::ALL.bits();
    /// Bitmask for universal polyglot codecs (`CBOR | JSON`).
    pub const CODEC_MASK_POLYGLOT: u8 = CodecMask::POLYGLOT.bits();

    /// Container directory tag 1-to-1 with [`AbiContainerDirKind::Data`].
    pub const CONTAINER_DATA: u32 = AbiContainerDirKind::Data as u32;
    /// Container directory tag 1-to-1 with [`AbiContainerDirKind::Cache`].
    pub const CONTAINER_CACHE: u32 = AbiContainerDirKind::Cache as u32;
    /// Container directory tag 1-to-1 with [`AbiContainerDirKind::Tmp`].
    pub const CONTAINER_TMP: u32 = AbiContainerDirKind::Tmp as u32;

    /// Log level tag 1-to-1 with [`LogLevel::Error`].
    pub const LOG_ERROR: u32 = LogLevel::Error as u32;
    /// Log level tag 1-to-1 with [`LogLevel::Warn`].
    pub const LOG_WARN: u32 = LogLevel::Warn as u32;
    /// Log level tag 1-to-1 with [`LogLevel::Info`].
    pub const LOG_INFO: u32 = LogLevel::Info as u32;
    /// Log level tag 1-to-1 with [`LogLevel::Debug`].
    pub const LOG_DEBUG: u32 = LogLevel::Debug as u32;
    /// Log level tag 1-to-1 with [`LogLevel::Trace`].
    pub const LOG_TRACE: u32 = LogLevel::Trace as u32;

    /// Role constant for `Observer` event listeners.
    pub const ROLE_OBSERVER: u8 = 0;
    /// Role constant for `Responder` event listeners.
    pub const ROLE_RESPONDER: u8 = 1;
    /// Role constant for `Mapper` event listeners.
    pub const ROLE_MAPPER: u8 = 2;
    /// Role constant for `Around` event listeners.
    pub const ROLE_AROUND: u8 = 3;

    /// Listener flag bit for global listeners.
    pub const LISTENER_FLAG_GLOBAL: u8 = 1 << 0;
    /// Listener flag bit for prepended listeners.
    pub const LISTENER_FLAG_PREPEND: u8 = 1 << 1;
    /// Listener flag bit for single-fire (`once`) listeners.
    pub const LISTENER_FLAG_ONCE: u8 = 1 << 2;

    /// Handle kind tag for `ServiceRealm` handles in `AbiHostVtable::drop_handle`.
    pub const HANDLE_KIND_SERVICE_REALM: u8 = AbiHandleKind::ServiceRealm as u8;
    /// Handle kind tag for `Scope` handles in `AbiHostVtable::drop_handle`.
    pub const HANDLE_KIND_SCOPE: u8 = AbiHandleKind::Scope as u8;

    /// Canonical error code returned when an event bucket's codec mask narrowed
    /// concurrently between `event_codec_mask` and dispatch.
    pub const ERR_CODE_EVENT_CODEC_CHANGED: &str = "cordis/event-codec-changed";

    /// Unified status code 1-to-1 with [`AbiStatusCode::Ok`].
    pub const STATUS_OK: u32 = AbiStatusCode::Ok as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::InvalidArg`].
    pub const STATUS_INVALID_ARG: u32 = AbiStatusCode::InvalidArg as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::NotFound`].
    pub const STATUS_NOT_FOUND: u32 = AbiStatusCode::NotFound as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::PermissionDenied`].
    pub const STATUS_PERMISSION_DENIED: u32 = AbiStatusCode::PermissionDenied as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::Timeout`].
    pub const STATUS_TIMEOUT: u32 = AbiStatusCode::Timeout as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::Cancelled`].
    pub const STATUS_CANCELLED: u32 = AbiStatusCode::Cancelled as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::BackpressureFull`].
    pub const STATUS_BACKPRESSURE_FULL: u32 = AbiStatusCode::BackpressureFull as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::QuotaExceeded`].
    pub const STATUS_QUOTA_EXCEEDED: u32 = AbiStatusCode::QuotaExceeded as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::Draining`].
    pub const STATUS_DRAINING: u32 = AbiStatusCode::Draining as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::Internal`].
    pub const STATUS_INTERNAL: u32 = AbiStatusCode::Internal as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::AbiMismatch`].
    pub const STATUS_ABI_MISMATCH: u32 = AbiStatusCode::AbiMismatch as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::Unavailable`].
    pub const STATUS_UNAVAILABLE: u32 = AbiStatusCode::Unavailable as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::CodecUnsupported`].
    pub const STATUS_CODEC_UNSUPPORTED: u32 = AbiStatusCode::CodecUnsupported as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::PolledAfterCompletion`].
    pub const STATUS_POLLED_AFTER_COMPLETION: u32 = AbiStatusCode::PolledAfterCompletion as u32;
    /// Unified status code 1-to-1 with [`AbiStatusCode::CodecChanged`].
    pub const STATUS_CODEC_CHANGED: u32 = AbiStatusCode::CodecChanged as u32;
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use crate::c_abi_v1::{
        CODEC_CBOR, CODEC_JSON, CODEC_MASK_ALL_RUST, CODEC_MASK_POLYGLOT, CODEC_POSTCARD,
        CODEC_RKYV, CONTAINER_CACHE, CONTAINER_DATA, CONTAINER_TMP, ERR_CODE_EVENT_CODEC_CHANGED,
        HANDLE_KIND_SCOPE, HANDLE_KIND_SERVICE_REALM, LISTENER_FLAG_GLOBAL, LISTENER_FLAG_ONCE,
        LISTENER_FLAG_PREPEND, LOG_DEBUG, LOG_ERROR, LOG_INFO, LOG_TRACE, LOG_WARN,
        OP_CALL_SERVICE, OP_CALLER_HAS_PERMISSION, OP_CONTAINER_DIR, OP_EMIT_EVENT, OP_LOG,
        OP_ON_EVENT, OP_PROVIDE_SERVICE, OP_STREAM_CLOSE, OP_STREAM_OPEN, OP_STREAM_RECV,
        OP_STREAM_SEND, ROLE_AROUND, ROLE_MAPPER, ROLE_OBSERVER, ROLE_RESPONDER,
        STATUS_ABI_MISMATCH, STATUS_BACKPRESSURE_FULL, STATUS_CANCELLED, STATUS_CODEC_CHANGED,
        STATUS_CODEC_UNSUPPORTED, STATUS_DRAINING, STATUS_INTERNAL, STATUS_INVALID_ARG,
        STATUS_NOT_FOUND, STATUS_OK, STATUS_PERMISSION_DENIED, STATUS_POLLED_AFTER_COMPLETION,
        STATUS_QUOTA_EXCEEDED, STATUS_TIMEOUT, STATUS_UNAVAILABLE, SYMBOL_ALLOC, SYMBOL_ENTRY,
        SYMBOL_FREE, SYMBOL_HOST_CALL, SYMBOL_SERVICE_DISPATCH,
    };
    use crate::v1::{
        AbiContainerDirKind, AbiHandleKind, AbiStatusCode, CodecMask, LogLevel, WireCodec,
    };

    #[test]
    fn c_abi_v1_symbols_opcodes_roles_flags_handles_and_statuses_are_disjoint() {
        let symbols = [
            SYMBOL_ALLOC,
            SYMBOL_FREE,
            SYMBOL_ENTRY,
            SYMBOL_HOST_CALL,
            SYMBOL_SERVICE_DISPATCH,
        ];
        assert_eq!(symbols.iter().collect::<HashSet<_>>().len(), 5);

        let opcodes = [
            OP_PROVIDE_SERVICE,
            OP_CALL_SERVICE,
            OP_EMIT_EVENT,
            OP_ON_EVENT,
            OP_LOG,
            OP_STREAM_OPEN,
            OP_STREAM_SEND,
            OP_STREAM_RECV,
            OP_STREAM_CLOSE,
            OP_CALLER_HAS_PERMISSION,
            OP_CONTAINER_DIR,
        ];
        assert_eq!(opcodes, [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11]);

        let roles = [ROLE_OBSERVER, ROLE_RESPONDER, ROLE_MAPPER, ROLE_AROUND];
        assert_eq!(roles, [0, 1, 2, 3]);

        let flags = [
            LISTENER_FLAG_GLOBAL,
            LISTENER_FLAG_PREPEND,
            LISTENER_FLAG_ONCE,
        ];
        for flag in flags {
            assert_eq!(flag.count_ones(), 1, "listener flag must be single-bit");
        }
        assert_eq!(
            LISTENER_FLAG_GLOBAL | LISTENER_FLAG_PREPEND | LISTENER_FLAG_ONCE,
            0b111
        );

        assert_ne!(HANDLE_KIND_SERVICE_REALM, HANDLE_KIND_SCOPE);
        assert_eq!(
            AbiHandleKind::from_u8(HANDLE_KIND_SERVICE_REALM),
            Some(AbiHandleKind::ServiceRealm)
        );
        assert_eq!(
            AbiHandleKind::from_u8(HANDLE_KIND_SCOPE),
            Some(AbiHandleKind::Scope)
        );

        assert_eq!(CODEC_JSON, WireCodec::Json.bit());
        assert_eq!(CODEC_CBOR, WireCodec::Cbor.bit());
        assert_eq!(CODEC_RKYV, WireCodec::Rkyv.bit());
        assert_eq!(CODEC_POSTCARD, WireCodec::Postcard.bit());
        assert_eq!(CODEC_MASK_ALL_RUST, CodecMask::ALL.bits());
        assert_eq!(CODEC_MASK_POLYGLOT, CodecMask::POLYGLOT.bits());

        assert_eq!(
            AbiContainerDirKind::from_u32(CONTAINER_DATA),
            Some(AbiContainerDirKind::Data)
        );
        assert_eq!(
            AbiContainerDirKind::from_u32(CONTAINER_CACHE),
            Some(AbiContainerDirKind::Cache)
        );
        assert_eq!(
            AbiContainerDirKind::from_u32(CONTAINER_TMP),
            Some(AbiContainerDirKind::Tmp)
        );

        assert_eq!(LogLevel::from_u8(LOG_ERROR as u8), Some(LogLevel::Error));
        assert_eq!(LogLevel::from_u8(LOG_WARN as u8), Some(LogLevel::Warn));
        assert_eq!(LogLevel::from_u8(LOG_INFO as u8), Some(LogLevel::Info));
        assert_eq!(LogLevel::from_u8(LOG_DEBUG as u8), Some(LogLevel::Debug));
        assert_eq!(LogLevel::from_u8(LOG_TRACE as u8), Some(LogLevel::Trace));

        assert_eq!(
            ERR_CODE_EVENT_CODEC_CHANGED,
            AbiStatusCode::CodecChanged.default_code()
        );

        let status_table = [
            (STATUS_OK, AbiStatusCode::Ok),
            (STATUS_INVALID_ARG, AbiStatusCode::InvalidArg),
            (STATUS_NOT_FOUND, AbiStatusCode::NotFound),
            (STATUS_PERMISSION_DENIED, AbiStatusCode::PermissionDenied),
            (STATUS_TIMEOUT, AbiStatusCode::Timeout),
            (STATUS_CANCELLED, AbiStatusCode::Cancelled),
            (STATUS_BACKPRESSURE_FULL, AbiStatusCode::BackpressureFull),
            (STATUS_QUOTA_EXCEEDED, AbiStatusCode::QuotaExceeded),
            (STATUS_DRAINING, AbiStatusCode::Draining),
            (STATUS_INTERNAL, AbiStatusCode::Internal),
            (STATUS_ABI_MISMATCH, AbiStatusCode::AbiMismatch),
            (STATUS_UNAVAILABLE, AbiStatusCode::Unavailable),
            (STATUS_CODEC_UNSUPPORTED, AbiStatusCode::CodecUnsupported),
            (
                STATUS_POLLED_AFTER_COMPLETION,
                AbiStatusCode::PolledAfterCompletion,
            ),
            (STATUS_CODEC_CHANGED, AbiStatusCode::CodecChanged),
        ];
        assert_eq!(status_table.len(), AbiStatusCode::ALL.len());
        for (raw, variant) in status_table {
            assert_eq!(AbiStatusCode::from_u32(raw), Some(variant));
        }
    }

    #[test]
    fn single_source_cordis_plugin_wit_040_exposes_literal_macro_and_contract() {
        macro_rules! capture_inline_wit {
            ({ inline: $inline_lit:literal, world: $world_lit:literal $(,)? }) => {
                const CAPTURED_WIT: (&str, &str) = ($inline_lit, $world_lit);
            };
        }

        with_cordis_plugin_wit!(capture_inline_wit, { world: "plugin" });
        let (inline_wit, world) = CAPTURED_WIT;
        assert_eq!(world, "plugin");
        assert_eq!(inline_wit, crate::CORDIS_PLUGIN_WIT);
        assert!(inline_wit.contains("package cordis:plugin@0.4.0;"));
        assert!(!inline_wit.contains("package cordis:plugin@0.3.0;"));
        assert!(inline_wit.contains("service-codec-mask: func("));
        assert!(inline_wit.contains("list-portable-services: func("));
        assert!(inline_wit.contains("observe-portable-services: func("));
        assert!(inline_wit.contains("subscribe-event-prefix: func("));
        assert!(inline_wit.contains("event-codec-mask: func("));
        assert!(inline_wit.contains("attach-stream-rx: func("));
        assert!(inline_wit.contains("rollback-stream-rx: func("));
        assert!(inline_wit.contains("rehydrate: func("));
        assert!(inline_wit.contains("on-portable-service-change: func("));
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod native_tests {
        use core::future::Future;
        use core::pin::Pin;
        use core::task::{Context as TaskContext, Poll, Waker};
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        use crate::future::AbiFuture;
        use crate::stabby_v1::AbiOutcome;

        #[test]
        fn abi_future_contains_poll_and_double_drop_panics() {
            struct DoublePanicPayload;
            impl Drop for DoublePanicPayload {
                fn drop(&mut self) {
                    panic!("secondary panic");
                }
            }

            struct ExplodingFuture {
                dropped: Arc<AtomicBool>,
            }
            impl Future for ExplodingFuture {
                type Output = AbiOutcome<()>;
                fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
                    std::panic::panic_any(DoublePanicPayload);
                }
            }
            impl Drop for ExplodingFuture {
                fn drop(&mut self) {
                    self.dropped.store(true, Ordering::SeqCst);
                    std::panic::panic_any(DoublePanicPayload);
                }
            }

            let dropped = Arc::new(AtomicBool::new(false));
            let mut fut = AbiFuture::new(ExplodingFuture {
                dropped: Arc::clone(&dropped),
            });
            let mut cx = TaskContext::from_waker(Waker::noop());
            match Pin::new(&mut fut).poll(&mut cx) {
                Poll::Ready(AbiOutcome::Panicked(diag)) => {
                    assert_eq!(diag.as_str(), "non-string panic payload");
                }
                other => panic!("expected AbiOutcome::Panicked, got {other:?}"),
            }
            assert!(dropped.load(Ordering::SeqCst));

            let dropped2 = Arc::new(AtomicBool::new(false));
            let fut2 = AbiFuture::new(ExplodingFuture {
                dropped: Arc::clone(&dropped2),
            });
            drop(fut2);
            assert!(dropped2.load(Ordering::SeqCst));
        }
    }
}
