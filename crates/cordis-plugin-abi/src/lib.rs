//! Stable FFI ABI contracts shared between `cordis-executor` and
//! `cordis-plugin-sdk`.
//!
//! `cordis-core` never depends on this crate, and this crate maintains a strict
//! **zero-`serde`** dependency boundary across all targets and feature flags.
//!
//! # Architecture
//! 1. [`bytes`] (all targets): 16-byte-aligned single-slab RC [`bytes::AbiBytes`],
//!    UTF-8 [`bytes::AbiStr`], and zero-revalidation [`bytes::ArchivedView`].
//! 2. [`v1`] (all targets): canonical semantic contract (`AbiStatusCode`,
//!    `AbiError`, `AbiOutcome<T>`, `AbiPoll<T>`, `WireCodec`, `CodecMask`,
//!    `BoundaryLimits`, `ContractFingerprint`, `HostCapabilityContract`).
//! 3. [`c_abi_v1`] (all targets): 4-symbol thin-waist C ABI constants aligned
//!    1-to-1 with `include/cordis_abi.h` and Core Wasm.
//! 4. [`future`] & [`stabby_v1`] (non-wasm): non-self-referential `FfiWaker`,
//!    single `AbiFuture<T>`, and RAII `AbiHostVtable`.
//! 5. [`core_bridge`] (`core-bridge` feature, non-wasm): `cordis-core` codec
//!    conversions and converged `NativeBridgeOps`.

pub mod bytes;
pub mod v1;

#[cfg(not(target_arch = "wasm32"))]
pub mod future;

#[cfg(not(target_arch = "wasm32"))]
pub mod stabby_v1;

#[cfg(all(feature = "core-bridge", not(target_arch = "wasm32")))]
pub mod core_bridge;

/// Thin-waist C ABI v1 constants shared with `include/cordis_abi.h` and Core Wasm.
pub mod c_abi_v1 {
    use crate::v1::{AbiStatusCode, CodecMask, WireCodec};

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
    pub const HANDLE_KIND_SERVICE_REALM: u8 = 1;
    /// Handle kind tag for `Scope` handles in `AbiHostVtable::drop_handle`.
    pub const HANDLE_KIND_SCOPE: u8 = 2;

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
    use core::ptr::NonNull;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::bytes::{ABI_BYTES_ALIGN, AbiBytes, AbiBytesVtable, AbiStr, ArchivedView};
    use crate::v1::{
        AbiOutcome, AbiStatusCode, BoundaryLimits, CodecMask, ContractFingerprint,
        HostCapabilityContract, WireCodec, caps, negotiate_abi,
    };

    #[test]
    fn abi_bytes_16b_alignment_rc_clone_and_host_ownership() {
        let payload = b"cordis-16-byte-aligned-rc-slab-payload";
        let bytes = AbiBytes::from_slice(payload);
        assert_eq!(bytes.as_slice(), payload);
        assert_eq!(bytes.len(), payload.len());
        assert!(!bytes.is_empty());
        assert_eq!((bytes.as_slice().as_ptr() as usize) % ABI_BYTES_ALIGN, 0);
        assert!(bytes.is_host_owned());
        assert_eq!(bytes.debug_refcount(), Some(1));

        // O(1) atomic clone shares the exact same pointer.
        let cloned = bytes.clone();
        assert_eq!(cloned.as_slice().as_ptr(), bytes.as_slice().as_ptr());
        assert_eq!(cloned, bytes);
        assert_eq!(bytes.debug_refcount(), Some(2));

        // `ensure_host_owned` on a host-owned buffer is a zero-copy O(1) clone.
        let ensured = bytes.ensure_host_owned();
        assert_eq!(ensured.as_slice().as_ptr(), bytes.as_slice().as_ptr());
        assert!(ensured.is_host_owned());
        assert_eq!(ensured.debug_refcount(), Some(3));

        drop(bytes);
        drop(cloned);
        assert_eq!(ensured.debug_refcount(), Some(1));
        assert_eq!(ensured.as_slice(), payload);

        // Empty buffer is 16-byte aligned and host-owned without allocating.
        let empty = AbiBytes::EMPTY;
        assert!(empty.is_empty());
        assert!(empty.is_host_owned());
        assert_eq!((empty.as_slice().as_ptr() as usize) % ABI_BYTES_ALIGN, 0);
    }

    #[test]
    fn abi_bytes_foreign_vtable_materializes_on_ensure_host_owned() {
        static FOREIGN_CLONES: AtomicUsize = AtomicUsize::new(0);
        static FOREIGN_DROPS: AtomicUsize = AtomicUsize::new(0);

        extern "C" fn foreign_clone(_ptr: NonNull<u8>) {
            FOREIGN_CLONES.fetch_add(1, Ordering::SeqCst);
        }
        extern "C" fn foreign_drop(_ptr: NonNull<u8>) {
            FOREIGN_DROPS.fetch_add(1, Ordering::SeqCst);
        }
        static FOREIGN_VTABLE: AbiBytesVtable = AbiBytesVtable {
            clone_fn: foreign_clone,
            drop_fn: foreign_drop,
        };

        #[repr(C, align(16))]
        struct AlignedBuf([u8; 16]);
        let backing = AlignedBuf(*b"foreign-cdylib!!");
        let ptr = NonNull::new(backing.0.as_ptr() as *mut u8).unwrap();

        let foreign = unsafe { AbiBytes::from_raw_parts(ptr, 16, &FOREIGN_VTABLE) };
        assert!(!foreign.is_host_owned());
        assert_eq!(foreign.as_slice(), b"foreign-cdylib!!");

        let _cloned = foreign.clone();
        assert_eq!(FOREIGN_CLONES.load(Ordering::SeqCst), 1);

        // `ensure_host_owned` copies into a host-owned 16B RC slab.
        let host_copy = foreign.ensure_host_owned();
        assert!(host_copy.is_host_owned());
        assert_eq!(host_copy.as_slice(), b"foreign-cdylib!!");
        assert_ne!(host_copy.as_slice().as_ptr(), foreign.as_slice().as_ptr());

        drop(_cloned);
        drop(foreign);
        assert_eq!(FOREIGN_DROPS.load(Ordering::SeqCst), 2);
        // `host_copy` remains valid independently of the foreign backing.
        assert_eq!(host_copy.as_slice(), b"foreign-cdylib!!");
    }

    #[test]
    fn abi_str_validates_utf8_strictly() {
        let valid = AbiStr::from_str_slice("hello-cordis");
        assert_eq!(valid.as_str(), "hello-cordis");
        assert_eq!(valid.len(), 12);

        let roundtrip = AbiStr::from_utf8(AbiBytes::from_slice(b"utf8-ok")).expect("valid utf8");
        assert_eq!(roundtrip.as_str(), "utf8-ok");

        assert!(AbiStr::from_utf8(AbiBytes::from_slice(&[0xFF, 0xFE])).is_err());
    }


    #[test]
    fn abi_bytes_writer_direct_slab_align_growth_and_zero_copy_finish() {
        let empty = crate::bytes::AbiBytesWriter::with_capacity(64).finish();
        assert!(empty.is_empty());
        assert_eq!(empty.as_ptr() as usize % crate::bytes::ABI_BYTES_ALIGN, 0);

        // Abandoned writer with allocation must drop cleanly without leaks.
        {
            let mut abandoned = crate::bytes::AbiBytesWriter::with_capacity(128);
            abandoned.write_bytes(&[0xAB; 200]);
            assert_eq!(abandoned.len(), 200);
        }

        // Direct rkyv write into AbiBytesWriter with multiple reallocations.
        let payload: Vec<u64> = (0..512).collect();
        let writer = rkyv::api::high::to_bytes_in::<_, rkyv::rancor::Error>(
            &payload,
            crate::bytes::AbiBytesWriter::with_capacity(32),
        )
        .expect("rkyv direct write into AbiBytesWriter");
        let abi = writer.finish();
        assert_eq!(abi.as_ptr() as usize % crate::bytes::ABI_BYTES_ALIGN, 0);
        assert!(abi.is_host_owned());
        assert_eq!(abi.debug_refcount(), Some(1));
        let cloned = abi.clone();
        assert_eq!(abi.debug_refcount(), Some(2));
        let view = crate::bytes::ArchivedView::<Vec<u64>>::access(cloned)
            .expect("ArchivedView validates direct AbiBytesWriter slab");
        assert_eq!(view.len(), 512);
        assert_eq!(view[511].to_native(), 511);
        drop(view);
        assert_eq!(abi.debug_refcount(), Some(1));
    }

    #[test]
    fn archived_view_validates_once_and_is_send_sync() {
        #[derive(rkyv::Archive, rkyv::Serialize, Debug, PartialEq, Eq)]
        struct SampleMsg {
            id: u64,
            label: String,
        }

        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<ArchivedView<SampleMsg>>();

        let msg = SampleMsg {
            id: 42,
            label: "zero-revalidation".to_owned(),
        };
        let encoded = rkyv::to_bytes::<rkyv::rancor::Error>(&msg).expect("rkyv encode");
        let abi_bytes = AbiBytes::from_slice(encoded.as_slice());
        let view = ArchivedView::<SampleMsg>::access(abi_bytes).expect("valid rkyv archive");
        assert_eq!(view.get().id.to_native(), 42);
        assert_eq!(view.get().label.as_str(), "zero-revalidation");

        // Corrupted/truncated archive is rejected at construction time.
        let bad = ArchivedView::<SampleMsg>::access(AbiBytes::from_slice(&[1, 2, 3]));
        assert!(bad.is_err());
    }

    #[test]
    fn wire_codec_and_codec_mask_strict_invariants() {
        assert_eq!(WireCodec::from_single_bit(0), None);
        assert_eq!(WireCodec::from_single_bit(0b11), None);
        assert_eq!(WireCodec::from_single_bit(1 << 4), None);

        for codec in [
            WireCodec::Json,
            WireCodec::Cbor,
            WireCodec::Rkyv,
            WireCodec::Postcard,
        ] {
            assert_eq!(WireCodec::from_single_bit(codec.bit()), Some(codec));
        }

        assert!(CodecMask::from_bits(0x10).is_none());
        assert!(CodecMask::from_bits(0xFF).is_none());
        let poly = CodecMask::POLYGLOT;
        assert!(poly.contains(WireCodec::Cbor));
        assert!(poly.contains(WireCodec::Json));
        assert!(!poly.contains(WireCodec::Rkyv));
        assert_eq!(poly.negotiate(&[WireCodec::Rkyv, WireCodec::Cbor, WireCodec::Json]), Some(WireCodec::Cbor));
        assert_eq!(
            CodecMask::from_codec(WireCodec::Rkyv).negotiate(&[WireCodec::Cbor, WireCodec::Json]),
            None
        );

        let limits = BoundaryLimits::DEFAULT;
        assert_eq!(limits.max_nesting_depth, 64);

        let fp = ContractFingerprint::from_schema("cordis.storage.StorageService");
        assert_ne!(fp.as_u64(), 0);
        assert_eq!(
            fp,
            ContractFingerprint::from_schema("cordis.storage.StorageService")
        );

        let host = HostCapabilityContract::default();
        assert!(negotiate_abi(
            host.abi_major,
            host.abi_minor,
            host.capabilities,
            1,
            0,
            caps::CAP_RPC,
            0,
        )
        .is_ok());
        assert_eq!(
            negotiate_abi(
                host.abi_major,
                host.abi_minor,
                host.capabilities,
                2,
                0,
                caps::CAP_RPC,
                0,
            )
            .unwrap_err(),
            AbiStatusCode::AbiMismatch
        );
    }

    #[cfg(not(target_arch = "wasm32"))]
    mod native_tests {
        use super::*;
        use core::future::Future;
        use core::pin::Pin;
        use core::task::{Context as TaskContext, Poll, RawWaker, RawWakerVTable, Waker};
        use std::sync::Arc;

        use crate::future::AbiFuture;
        use crate::stabby_v1::AbiOwnedPtr;

        struct CountingWakerStats {
            clones: AtomicUsize,
            wakes: AtomicUsize,
            drops: AtomicUsize,
        }

        fn make_counting_waker(stats: Arc<CountingWakerStats>) -> Waker {
            unsafe fn raw_clone(ptr: *const ()) -> RawWaker {
                let stats = unsafe { &*(ptr as *const CountingWakerStats) };
                stats.clones.fetch_add(1, Ordering::SeqCst);
                unsafe { Arc::increment_strong_count(ptr as *const CountingWakerStats) };
                RawWaker::new(ptr, &VTABLE)
            }
            unsafe fn raw_wake(ptr: *const ()) {
                let stats = unsafe { Arc::from_raw(ptr as *const CountingWakerStats) };
                stats.wakes.fetch_add(1, Ordering::SeqCst);
                stats.drops.fetch_add(1, Ordering::SeqCst);
            }
            unsafe fn raw_wake_by_ref(ptr: *const ()) {
                let stats = unsafe { &*(ptr as *const CountingWakerStats) };
                stats.wakes.fetch_add(1, Ordering::SeqCst);
            }
            unsafe fn raw_drop(ptr: *const ()) {
                let stats = unsafe { Arc::from_raw(ptr as *const CountingWakerStats) };
                stats.drops.fetch_add(1, Ordering::SeqCst);
            }
            static VTABLE: RawWakerVTable =
                RawWakerVTable::new(raw_clone, raw_wake, raw_wake_by_ref, raw_drop);
            let raw = RawWaker::new(Arc::into_raw(stats) as *const (), &VTABLE);
            unsafe { Waker::from_raw(raw) }
        }

        #[test]
        fn abi_future_ready_does_not_clone_waker_and_rejects_repoll() {
            let stats = Arc::new(CountingWakerStats {
                clones: AtomicUsize::new(0),
                wakes: AtomicUsize::new(0),
                drops: AtomicUsize::new(0),
            });
            let waker = make_counting_waker(Arc::clone(&stats));
            let mut cx = TaskContext::from_waker(&waker);
            let mut fut = AbiFuture::new(core::future::ready(AbiOutcome::Ok(42u32)));

            assert_eq!(
                Pin::new(&mut fut).poll(&mut cx),
                Poll::Ready(AbiOutcome::Ok(42u32))
            );
            assert_eq!(stats.clones.load(Ordering::SeqCst), 1);
            assert_eq!(stats.wakes.load(Ordering::SeqCst), 0);

            // Re-polling after completion returns `PolledAfterCompletion` (never UB/panic).
            match Pin::new(&mut fut).poll(&mut cx) {
                Poll::Ready(AbiOutcome::Err(err)) => {
                    assert_eq!(err.status, AbiStatusCode::PolledAfterCompletion);
                }
                other => panic!("expected PolledAfterCompletion, got {other:?}"),
            }

            drop(waker);
            assert_eq!(stats.drops.load(Ordering::SeqCst), 1 + stats.clones.load(Ordering::SeqCst));
        }

        #[test]
        fn abi_future_promoted_waker_outlives_borrowed_poll() {
            struct StoreWakerOnce {
                stored: Arc<std::sync::atomic::AtomicPtr<Waker>>,
                polled: bool,
            }
            impl Future for StoreWakerOnce {
                type Output = AbiOutcome<u32>;
                fn poll(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
                    if !self.polled {
                        self.polled = true;
                        let boxed = Box::into_raw(Box::new(cx.waker().clone()));
                        self.stored.store(boxed, Ordering::SeqCst);
                        Poll::Pending
                    } else {
                        Poll::Ready(AbiOutcome::Ok(99))
                    }
                }
            }

            let stats = Arc::new(CountingWakerStats {
                clones: AtomicUsize::new(0),
                wakes: AtomicUsize::new(0),
                drops: AtomicUsize::new(0),
            });
            let stored = Arc::new(std::sync::atomic::AtomicPtr::new(core::ptr::null_mut()));
            let mut fut = AbiFuture::new(StoreWakerOnce {
                stored: Arc::clone(&stored),
                polled: false,
            });

            {
                let stack_waker = make_counting_waker(Arc::clone(&stats));
                let mut cx = TaskContext::from_waker(&stack_waker);
                assert!(matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending));
            }

            let raw_waker = stored.swap(core::ptr::null_mut(), Ordering::SeqCst);
            assert!(!raw_waker.is_null());
            let cloned_waker = unsafe { *Box::from_raw(raw_waker) };
            assert_eq!(stats.clones.load(Ordering::SeqCst), 2);
            cloned_waker.wake();
            assert_eq!(stats.wakes.load(Ordering::SeqCst), 1);

            let second_waker = make_counting_waker(Arc::clone(&stats));
            let mut cx2 = TaskContext::from_waker(&second_waker);
            assert_eq!(
                Pin::new(&mut fut).poll(&mut cx2),
                Poll::Ready(AbiOutcome::Ok(99))
            );
            drop(second_waker);
            assert_eq!(stats.drops.load(Ordering::SeqCst), 2 + stats.clones.load(Ordering::SeqCst));
        }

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

            // Pre-first-poll drop panic is also contained.
            let dropped2 = Arc::new(AtomicBool::new(false));
            let fut2 = AbiFuture::new(ExplodingFuture {
                dropped: Arc::clone(&dropped2),
            });
            drop(fut2);
            assert!(dropped2.load(Ordering::SeqCst));
        }

        #[test]
        fn abi_future_panicking_drop_on_completion_is_never_double_dropped() {
            struct PanicDropOnReady {
                drop_count: Arc<AtomicUsize>,
            }
            impl Future for PanicDropOnReady {
                type Output = AbiOutcome<u32>;
                fn poll(self: Pin<&mut Self>, _cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
                    Poll::Ready(AbiOutcome::Ok(7))
                }
            }
            impl Drop for PanicDropOnReady {
                fn drop(&mut self) {
                    self.drop_count.fetch_add(1, Ordering::SeqCst);
                    panic!("drop panicked after completion");
                }
            }

            let drop_count = Arc::new(AtomicUsize::new(0));
            let mut fut = AbiFuture::new(PanicDropOnReady {
                drop_count: Arc::clone(&drop_count),
            });
            let mut cx = TaskContext::from_waker(Waker::noop());

            // First poll completes and drops inner future once (drop panic is contained).
            assert_eq!(
                Pin::new(&mut fut).poll(&mut cx),
                Poll::Ready(AbiOutcome::Ok(7))
            );
            assert_eq!(drop_count.load(Ordering::SeqCst), 1);

            // Re-poll after completion sees `completed == true` (never polls dropped future).
            match Pin::new(&mut fut).poll(&mut cx) {
                Poll::Ready(AbiOutcome::Err(err)) => {
                    assert_eq!(err.status, AbiStatusCode::PolledAfterCompletion);
                }
                other => panic!("expected PolledAfterCompletion, got {other:?}"),
            }
            assert_eq!(drop_count.load(Ordering::SeqCst), 1);

            // Dropping the `AbiFuture` itself must never double-drop `PanicDropOnReady`.
            drop(fut);
            assert_eq!(drop_count.load(Ordering::SeqCst), 1);
        }

        #[test]
        fn ffi_waker_roundtrip_unwraps_without_nesting_local_vtable() {
            use std::sync::Arc;
            use std::sync::atomic::{AtomicUsize, Ordering};
            use std::task::{Wake, Waker};
            use crate::future::FfiWaker;

            struct CountWake(AtomicUsize);
            impl Wake for CountWake {
                fn wake(self: Arc<Self>) {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
                fn wake_by_ref(self: &Arc<Self>) {
                    self.0.fetch_add(1, Ordering::SeqCst);
                }
            }

            let counter = Arc::new(CountWake(AtomicUsize::new(0)));
            let host_waker = Waker::from(Arc::clone(&counter));
            let ffi1 = FfiWaker::from_std_waker(&host_waker);
            let std_waker = ffi1.into_std_waker();
            let ffi2 = FfiWaker::from_std_waker(&std_waker);
            ffi2.wake_by_ref();
            drop(ffi2);
            drop(std_waker);
            assert_eq!(counter.0.load(Ordering::SeqCst), 1);
        }

        #[test]
        fn abi_bytes_empty_with_foreign_vtable_never_invokes_vtable_on_clone_or_drop() {
            use core::ptr::NonNull;
            use crate::bytes::{AbiBytes, AbiBytesVtable};

            extern "C" fn panic_vtable(_: NonNull<u8>) {
                panic!("empty AbiBytes must never invoke vtable");
            }
            static TRAP_VTABLE: AbiBytesVtable = AbiBytesVtable {
                clone_fn: panic_vtable,
                drop_fn: panic_vtable,
            };

            let b = unsafe { AbiBytes::from_raw_parts(NonNull::new_unchecked(16 as *mut u8), 0, &TRAP_VTABLE) };
            assert!(b.is_host_owned());
            let c = b.clone();
            let h = b.ensure_host_owned();
            drop(b);
            drop(c);
            drop(h);
        }

        #[test]
        fn abi_owned_ptr_raii_drop_and_panic_containment() {
            struct DropFlag(Arc<AtomicBool>);
            impl Drop for DropFlag {
                fn drop(&mut self) {
                    self.0.store(true, Ordering::SeqCst);
                    panic!("contained drop panic");
                }
            }

            let flag = Arc::new(AtomicBool::new(false));
            let ptr = AbiOwnedPtr::new(DropFlag(Arc::clone(&flag)));
            assert!(!ptr.is_null());
            drop(ptr);
            assert!(flag.load(Ordering::SeqCst));
        }
    }

    #[cfg(all(feature = "core-bridge", not(target_arch = "wasm32")))]
    #[test]
    fn core_bridge_codec_conversions_roundtrip() {
        for codec in [
            WireCodec::Json,
            WireCodec::Cbor,
            WireCodec::Rkyv,
            WireCodec::Postcard,
        ] {
            let core_id = cordis_core::event::WireCodecId::from(codec);
            assert_eq!(WireCodec::try_from(core_id).unwrap(), codec);
        }

        let core_mask = cordis_core::event::WireCodecMask::from(CodecMask::POLYGLOT);
        assert_eq!(CodecMask::try_from(core_mask).unwrap(), CodecMask::POLYGLOT);

        let invalid_core_mask = cordis_core::event::WireCodecMask::from(0x80u8);
        assert_eq!(
            CodecMask::try_from(invalid_core_mask).unwrap_err().status,
            AbiStatusCode::CodecUnsupported
        );
    }
}
