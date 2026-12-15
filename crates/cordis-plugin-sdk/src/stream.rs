//! Typed, credit-flow-controlled, generation-bound streams
//! (`CordisStreamTx<T>` / `CordisStreamRx<T>`) across Static, Stabby, and Wasm
//! backends.
//!
//! - Same-process Static (`Native` lane) streams transfer `T` directly through
//!   an in-memory bounded credit queue with zero serialization, anchored to
//!   `cordis-core`'s portable capability stream ledger so provider
//!   `Fiber::restart()` / disposal deterministically closes the stream and
//!   zeroes `PortableCapabilitySnapshot.streams`.
//! - Cross-ABI (`Stabby` / `Wasm` / `Portable`) streams transfer frames via
//!   host-managed stream handles using negotiated [`WireCodec`] +
//!   [`AlignedBytes16`] (with raw byte passthrough when `T = AlignedBytes16`).

use std::any::{Any, TypeId};
#[cfg(feature = "host-static")]
use std::collections::VecDeque;
use std::marker::PhantomData;
#[cfg(any(feature = "host-static", target_arch = "wasm32"))]
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(feature = "host-static")]
use tokio::sync::Notify;

use crate::portable_codec::{AlignedBytes16, CordisPortableCodec, WireCodec};
use crate::{Context, ContextBackend, PluginError, PluginResult};

#[cfg(not(target_arch = "wasm32"))]
use crate::CordisFfiTransfer;

/// Transferable wire/FFI handle representing ownership of a stream receiver
/// crossing a `Portable`, `Stabby`, or `Wasm` boundary.
#[repr(C)]
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    rkyv::Archive,
    rkyv::Serialize,
    rkyv::Deserialize,
)]
#[rkyv(derive(Debug))]
pub struct CordisStreamWireHandle {
    /// Host-assigned receiver handle ID (`0` indicates an invalid/untransferred handle).
    pub rx_handle: u64,
    /// Negotiated wire codec tag (`cordis_plugin_abi::c_abi_v1::CODEC_*`).
    pub codec: u8,
}

impl CordisPortableCodec for CordisStreamWireHandle {
    fn encode_wire(&self, codec: WireCodec) -> Result<AlignedBytes16, PluginError> {
        crate::portable_codec::encode_multi(self, codec)
    }

    fn decode_wire(codec: WireCodec, bytes: &[u8]) -> Result<Self, PluginError> {
        crate::portable_codec::decode_multi(codec, bytes)
    }
}

/// RAII guard for an exported [`CordisStreamWireHandle`] that closes the
/// underlying host stream handle on drop unless disarmed via [`Self::disarm`].
pub struct ExportedStreamHandleGuard {
    close_fn: Option<Box<dyn FnOnce() + Send>>,
}

impl ExportedStreamHandleGuard {
    /// Disarm this guard once the wire handle has been encoded and handed off.
    pub fn disarm(mut self) {
        self.close_fn = None;
    }
}

impl Drop for ExportedStreamHandleGuard {
    fn drop(&mut self) {
        if let Some(close_fn) = self.close_fn.take() {
            close_fn();
        }
    }
}

fn wire_codec_to_abi_tag(codec: WireCodec) -> u8 {
    match codec {
        WireCodec::Rkyv => cordis_plugin_abi::c_abi_v1::CODEC_RKYV,
        WireCodec::Cbor => cordis_plugin_abi::c_abi_v1::CODEC_CBOR,
        WireCodec::Json => cordis_plugin_abi::c_abi_v1::CODEC_JSON,
        WireCodec::Postcard => cordis_plugin_abi::c_abi_v1::CODEC_POSTCARD,
    }
}

/// Encode `item` for wire stream transport, performing zero-serialization raw
/// byte passthrough when `T` is [`AlignedBytes16`].
fn encode_stream_item<T: CordisPortableCodec + 'static>(
    item: &T,
    codec: WireCodec,
) -> PluginResult<AlignedBytes16> {
    if TypeId::of::<T>() == TypeId::of::<AlignedBytes16>() {
        // SAFETY: `TypeId` equality guarantees `T` is `AlignedBytes16`.
        let aligned = unsafe { &*(item as *const T as *const AlignedBytes16) };
        crate::portable_codec::check_payload_size(aligned.as_slice())?;
        return Ok(aligned.clone());
    }
    item.encode_wire(codec)
}

/// Decode `bytes` from wire stream transport, performing zero-deserialization
/// raw byte passthrough when `T` is [`AlignedBytes16`].
fn decode_stream_item<T: CordisPortableCodec + 'static>(
    codec: WireCodec,
    bytes: AlignedBytes16,
) -> PluginResult<T> {
    if TypeId::of::<T>() == TypeId::of::<AlignedBytes16>() {
        crate::portable_codec::check_payload_size(bytes.as_slice())?;
        let boxed: Box<dyn Any> = Box::new(bytes);
        return boxed
            .downcast::<T>()
            .map(|b| *b)
            .map_err(|_| PluginError::with_code("cordis/stream-type", "AlignedBytes16 cast failed"));
    }
    T::decode_wire_aligned(codec, bytes)
}

// ---------------------------------------------------------------------------
// Same-process Native bounded credit queue (zero serialization)
// ---------------------------------------------------------------------------

#[cfg(feature = "host-static")]
struct NativeQueueState<T> {
    credits: usize,
    queue: VecDeque<T>,
    sender_finished: bool,
    closed: bool,
}

#[cfg(feature = "host-static")]
pub(crate) struct NativeBoundedQueue<T> {
    state: std::sync::Mutex<NativeQueueState<T>>,
    credit_notify: Notify,
    item_notify: Notify,
}

#[cfg(feature = "host-static")]
impl<T> NativeBoundedQueue<T> {
    pub(crate) fn new(initial_credit: usize) -> Self {
        Self {
            state: std::sync::Mutex::new(NativeQueueState {
                credits: initial_credit,
                queue: VecDeque::new(),
                sender_finished: false,
                closed: false,
            }),
            credit_notify: Notify::new(),
            item_notify: Notify::new(),
        }
    }

    pub(crate) async fn send(&self, item: T) -> PluginResult<()> {
        loop {
            let notified = self.credit_notify.notified();
            tokio::pin!(notified);
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if state.closed || state.sender_finished {
                    return Err(PluginError::with_code(
                        "cordis/stream-closed",
                        "stream is closed",
                    ));
                }
                if state.credits > 0 {
                    state.credits -= 1;
                    state.queue.push_back(item);
                    drop(state);
                    self.item_notify.notify_one();
                    return Ok(());
                }
                notified.as_mut().enable();
            }
            notified.await;
        }
    }

    pub(crate) async fn recv(&self) -> PluginResult<Option<T>> {
        loop {
            let notified = self.item_notify.notified();
            tokio::pin!(notified);
            {
                let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(item) = state.queue.pop_front() {
                    return Ok(Some(item));
                }
                if state.closed || state.sender_finished {
                    return Ok(None);
                }
                notified.as_mut().enable();
            }
            notified.await;
        }
    }

    pub(crate) fn grant(&self, credit: usize) -> PluginResult<()> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.closed {
            return Err(PluginError::with_code(
                "cordis/stream-closed",
                "stream is closed",
            ));
        }
        state.credits = state.credits.saturating_add(credit);
        drop(state);
        if credit > 0 {
            self.credit_notify.notify_waiters();
        }
        Ok(())
    }

    pub(crate) fn finish_sender(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.sender_finished = true;
        drop(state);
        self.item_notify.notify_waiters();
        self.credit_notify.notify_waiters();
    }

    pub(crate) fn close(&self) {
        let drained = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state.closed = true;
            std::mem::take(&mut state.queue)
        };
        self.item_notify.notify_waiters();
        self.credit_notify.notify_waiters();
        drop(drained);
    }
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
struct NativeWireRxAdapter<T> {
    queue: Arc<NativeBoundedQueue<T>>,
    _anchor: Arc<std::sync::Mutex<Option<Box<dyn Any + Send + Sync>>>>,
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
impl<T> cordis_plugin_abi::core_bridge::WireStreamRxOps for NativeWireRxAdapter<T>
where
    T: CordisPortableCodec + Send + Sync + 'static,
{
    fn recv_wire(
        &self,
        preferred_codec: u8,
    ) -> cordis_plugin_abi::stabby_v1::stabby::future::DynFuture<
        'static,
        cordis_plugin_abi::stabby_v1::AbiBytesResult,
    > {
        let queue = Arc::clone(&self.queue);
        let Some(codec) = WireCodec::from_abi_tag(preferred_codec) else {
            return cordis_plugin_abi::stabby_v1::into_bytes_future(async move {
                cordis_plugin_abi::stabby_v1::AbiBytesResult::Err {
                    code: "cordis/codec-unsupported".into(),
                    message: format!("unsupported stream wire codec tag {preferred_codec}").into(),
                }
            });
        };
        cordis_plugin_abi::stabby_v1::into_bytes_future(async move {
            match queue.recv().await {
                Ok(Some(item)) => match encode_stream_item(&item, codec) {
                    Ok(aligned) => cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok {
                        codec: wire_codec_to_abi_tag(codec),
                        payload: aligned.into_abi_owned_bytes(),
                    },
                    Err(err) => cordis_plugin_abi::stabby_v1::AbiBytesResult::Err {
                        code: err.code.as_deref().unwrap_or("cordis/stream-error").into(),
                        message: err.message.into(),
                    },
                },
                Ok(None) => cordis_plugin_abi::stabby_v1::AbiBytesResult::Miss,
                Err(err) => cordis_plugin_abi::stabby_v1::AbiBytesResult::Err {
                    code: err.code.as_deref().unwrap_or("cordis/stream-error").into(),
                    message: err.message.into(),
                },
            }
        })
    }

    fn grant(&self, credit: u32) -> Result<(), String> {
        self.queue
            .grant(credit as usize)
            .map_err(|e| e.to_string())
    }

    fn close(&self) -> Result<(), String> {
        self.queue.close();
        if let Ok(mut guard) = self._anchor.lock() {
            guard.take();
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Ambient consumer context TLS for NativeAbi CordisFfiTransfer::from_abi
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
std::thread_local! {
    static STREAM_CONSUMER_CTX: std::cell::Cell<Option<std::ptr::NonNull<Context>>> =
        const { std::cell::Cell::new(None) };
}

/// Returns the ambient consumer [`Context`] bound for cross-ABI stream handoff.
#[cfg(not(target_arch = "wasm32"))]
pub fn current_stream_consumer_context() -> Option<Context> {
    STREAM_CONSUMER_CTX.with(|cell| {
        cell.get().map(|ptr| {
            // SAFETY: `with_stream_consumer_context` keeps the pointed-to `Context`
            // alive on the stack for the entire duration of the TLS binding and
            // restores the previous pointer via a stack RAII guard on return/unwind.
            unsafe { ptr.as_ref().clone() }
        })
    })
}

/// Runs `f` with `ctx` bound as the ambient stream consumer [`Context`].
#[cfg(not(target_arch = "wasm32"))]
pub fn with_stream_consumer_context<R>(ctx: Option<Context>, f: impl FnOnce() -> R) -> R {
    struct Guard(Option<std::ptr::NonNull<Context>>);
    impl Drop for Guard {
        fn drop(&mut self) {
            STREAM_CONSUMER_CTX.with(|cell| cell.set(self.0));
        }
    }
    let next = ctx.as_ref().map(std::ptr::NonNull::from);
    let prev = STREAM_CONSUMER_CTX.with(|cell| cell.replace(next));
    let _guard = Guard(prev);
    f()
}

// ---------------------------------------------------------------------------
// CordisStreamTx<T> & CordisStreamRx<T>
// ---------------------------------------------------------------------------

enum StreamTxBackend<T> {
    #[cfg(feature = "host-static")]
    CoreNative {
        queue: Arc<NativeBoundedQueue<T>>,
        _anchor: Arc<std::sync::Mutex<Option<Box<dyn Any + Send + Sync>>>>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    Stabby {
        host: cordis_plugin_abi::stabby_v1::AbiHostContext,
        tx_handle: u64,
        codec: WireCodec,
        closed: AtomicBool,
        _marker: PhantomData<fn(T)>,
    },
    #[cfg(target_arch = "wasm32")]
    Wasm {
        tx_handle: u64,
        codec: WireCodec,
        closed: AtomicBool,
        _marker: PhantomData<fn(T)>,
    },
}

/// Typed, credit-flow-controlled stream sender created by [`Context::open_stream`].
pub struct CordisStreamTx<T> {
    backend: StreamTxBackend<T>,
    _marker: PhantomData<fn(T)>,
}

impl<T> CordisStreamTx<T>
where
    T: CordisPortableCodec + Send + 'static,
{
    /// Send an item over the stream, awaiting producer credit when the
    /// consumer has not yet granted additional capacity.
    ///
    /// - Same-process Static (`Native`) streams move `item` directly into an
    ///   in-memory bounded credit queue with zero serialization.
    /// - Cross-ABI (`Stabby`/`Wasm`) streams encode `item` using the negotiated
    ///   wire codec (or pass [`AlignedBytes16`] through raw with zero
    ///   serialization).
    pub async fn send(&self, item: T) -> PluginResult<()> {
        match &self.backend {
            #[cfg(feature = "host-static")]
            StreamTxBackend::CoreNative { queue, .. } => queue.send(item).await,
            #[cfg(not(target_arch = "wasm32"))]
            StreamTxBackend::Stabby {
                host,
                tx_handle,
                codec,
                closed,
                ..
            } => {
                if closed.load(Ordering::Acquire) {
                    return Err(PluginError::with_code(
                        "cordis/stream-closed",
                        "stream sender is closed",
                    ));
                }
                let Some(vtable) = (unsafe { crate::host_vtable(host) }) else {
                    return Err(PluginError::with_code(
                        "cordis/invalid-host",
                        "null host vtable",
                    ));
                };
                let encoded = encode_stream_item(&item, *codec)?;
                let slice = encoded.as_slice();
                match (vtable.stream_send)(
                    host.host_data,
                    *tx_handle,
                    wire_codec_to_abi_tag(*codec),
                    slice.as_ptr(),
                    slice.len(),
                )
                .await
                {
                    cordis_plugin_abi::stabby_v1::AbiStatus::Ok => Ok(()),
                    cordis_plugin_abi::stabby_v1::AbiStatus::Err { code, message } => {
                        Err(PluginError::with_code(code.as_str(), message.as_str()))
                    }
                    cordis_plugin_abi::stabby_v1::AbiStatus::Panicked { diagnostic } => {
                        Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
                    }
                }
            }
            #[cfg(target_arch = "wasm32")]
            StreamTxBackend::Wasm {
                tx_handle,
                codec,
                closed,
                ..
            } => {
                if closed.load(Ordering::Acquire) {
                    return Err(PluginError::with_code(
                        "cordis/stream-closed",
                        "stream sender is closed",
                    ));
                }
                let encoded = encode_stream_item(&item, *codec)?;
                crate::wasm_host::stream_send(*tx_handle, *codec, encoded.as_slice())
            }
        }
    }

    /// Configure the [`WireCodec`] used when encoding items across `Stabby` or
    /// `Wasm` stream boundaries.
    #[must_use]
    pub fn with_codec(mut self, codec: WireCodec) -> Self {
        match &mut self.backend {
            #[cfg(feature = "host-static")]
            StreamTxBackend::CoreNative { .. } => {}
            #[cfg(not(target_arch = "wasm32"))]
            StreamTxBackend::Stabby { codec: c, .. } => *c = codec,
            #[cfg(target_arch = "wasm32")]
            StreamTxBackend::Wasm { codec: c, .. } => *c = codec,
        }
        self
    }

    /// Gracefully finish the sending half of the stream.
    pub fn finish(self) {
        drop(self);
    }
}

impl<T> Drop for CordisStreamTx<T> {
    fn drop(&mut self) {
        match &self.backend {
            #[cfg(feature = "host-static")]
            StreamTxBackend::CoreNative { queue, .. } => {
                queue.finish_sender();
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamTxBackend::Stabby {
                host,
                tx_handle,
                closed,
                ..
            } => {
                if !closed.swap(true, Ordering::AcqRel)
                    && let Some(vtable) = (unsafe { crate::host_vtable(host) })
                {
                    let _ = (vtable.stream_close)(host.host_data, *tx_handle);
                }
            }
            #[cfg(target_arch = "wasm32")]
            StreamTxBackend::Wasm {
                tx_handle, closed, ..
            } => {
                if !closed.swap(true, Ordering::AcqRel) {
                    let _ = crate::wasm_host::stream_close(*tx_handle);
                }
            }
        }
    }
}

enum StreamRxBackend<T> {
    #[cfg(feature = "host-static")]
    CoreNative {
        queue: Arc<NativeBoundedQueue<T>>,
        ctx: cordis_core::Context,
        _anchor: Arc<std::sync::Mutex<Option<Box<dyn Any + Send + Sync>>>>,
        transferred: AtomicBool,
    },
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    CoreHostHandle {
        ctx: cordis_core::Context,
        rx_handle: u64,
        codec: WireCodec,
        closed: AtomicBool,
    },
    #[cfg(not(target_arch = "wasm32"))]
    Stabby {
        host: cordis_plugin_abi::stabby_v1::AbiHostContext,
        rx_handle: u64,
        codec: WireCodec,
        closed: AtomicBool,
        _marker: PhantomData<fn() -> T>,
    },
    #[cfg(target_arch = "wasm32")]
    Wasm {
        rx_handle: u64,
        codec: WireCodec,
        closed: AtomicBool,
        _marker: PhantomData<fn() -> T>,
    },
    Errored {
        error: Option<PluginError>,
    },
}

/// Typed, credit-flow-controlled stream receiver created by [`Context::open_stream`]
/// or returned from a `#[cordis_service]` async streaming method.
pub struct CordisStreamRx<T> {
    backend: StreamRxBackend<T>,
    _marker: PhantomData<fn() -> T>,
}

impl<T> CordisStreamRx<T>
where
    T: CordisPortableCodec + Send + Sync + 'static,
{
    fn errored(error: PluginError) -> Self {
        Self {
            backend: StreamRxBackend::Errored { error: Some(error) },
            _marker: PhantomData,
        }
    }

    /// Returns the configured [`WireCodec`] on `Stabby`, `Wasm`, or host-bridged
    /// stream receivers, or `None` on zero-serialization `CoreNative`/errored streams.
    #[must_use]
    pub fn codec(&self) -> Option<WireCodec> {
        match &self.backend {
            #[cfg(feature = "host-static")]
            StreamRxBackend::CoreNative { .. } => None,
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::CoreHostHandle { codec, .. } => Some(*codec),
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby { codec, .. } => Some(*codec),
            #[cfg(target_arch = "wasm32")]
            StreamRxBackend::Wasm { codec, .. } => Some(*codec),
            StreamRxBackend::Errored { .. } => None,
        }
    }

    /// Configure the preferred [`WireCodec`] associated with this stream
    /// receiver on `Stabby`, `Wasm`, or host-bridged backends.
    #[must_use]
    pub fn with_codec(mut self, codec: WireCodec) -> Self {
        match &mut self.backend {
            #[cfg(feature = "host-static")]
            StreamRxBackend::CoreNative { .. } => {}
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::CoreHostHandle { codec: c, .. } => *c = codec,
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby { codec: c, .. } => *c = codec,
            #[cfg(target_arch = "wasm32")]
            StreamRxBackend::Wasm { codec: c, .. } => *c = codec,
            StreamRxBackend::Errored { .. } => {}
        }
        self
    }

    /// Receive the next typed item, returning `Ok(None)` on clean EOF or
    /// provider Fiber disposal/restart.
    pub async fn recv(&mut self) -> PluginResult<Option<T>> {
        match &mut self.backend {
            #[cfg(feature = "host-static")]
            StreamRxBackend::CoreNative { queue, .. } => queue.recv().await,
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::CoreHostHandle {
                ctx,
                rx_handle,
                closed,
                ..
            } => {
                if closed.load(Ordering::Acquire) {
                    return Ok(None);
                }
                let bridge = ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| PluginError::with_code("cordis/bridge-missing", e.to_string()))?;
                match bridge.ops().stream_recv(ctx, *rx_handle).await {
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok { codec, payload } => {
                        let wire_codec = WireCodec::from_abi_tag(codec).ok_or_else(|| {
                            PluginError::with_code(
                                "cordis/codec-unsupported",
                                format!("unsupported stream wire codec tag {codec}"),
                            )
                        })?;
                        let aligned = AlignedBytes16::from_abi_owned_bytes(payload);
                        let item = decode_stream_item::<T>(wire_codec, aligned)?;
                        Ok(Some(item))
                    }
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Miss => Ok(None),
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Err { code, message } => {
                        Err(PluginError::with_code(code.as_str(), message.as_str()))
                    }
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Panicked { diagnostic } => {
                        Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
                    }
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                host,
                rx_handle,
                closed,
                ..
            } => {
                if closed.load(Ordering::Acquire) {
                    return Ok(None);
                }
                let Some(vtable) = (unsafe { crate::host_vtable(host) }) else {
                    return Err(PluginError::with_code(
                        "cordis/invalid-host",
                        "null host vtable",
                    ));
                };
                match (vtable.stream_recv)(host.host_data, *rx_handle).await {
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Ok { codec, payload } => {
                        let wire_codec = WireCodec::from_abi_tag(codec).ok_or_else(|| {
                            PluginError::with_code(
                                "cordis/codec-unsupported",
                                format!("unsupported stream wire codec tag {codec}"),
                            )
                        })?;
                        let aligned = AlignedBytes16::from_abi_owned_bytes(payload);
                        let item = decode_stream_item::<T>(wire_codec, aligned)?;
                        Ok(Some(item))
                    }
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Miss => Ok(None),
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Err { code, message } => {
                        Err(PluginError::with_code(code.as_str(), message.as_str()))
                    }
                    cordis_plugin_abi::stabby_v1::AbiBytesResult::Panicked { diagnostic } => {
                        Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
                    }
                }
            }
            #[cfg(target_arch = "wasm32")]
            StreamRxBackend::Wasm {
                rx_handle, closed, ..
            } => {
                if closed.load(Ordering::Acquire) {
                    return Ok(None);
                }
                match crate::wasm_host::stream_recv(*rx_handle)? {
                    Some((codec, bytes)) => {
                        let aligned = AlignedBytes16::from_slice(&bytes);
                        let item = decode_stream_item::<T>(codec, aligned)?;
                        Ok(Some(item))
                    }
                    None => Ok(None),
                }
            }
            StreamRxBackend::Errored { error } => match error.take() {
                Some(err) => Err(err),
                None => Ok(None),
            },
        }
    }

    /// Grant additional producer credit to unblock the sender.
    pub fn grant(&self, credit: usize) -> PluginResult<()> {
        match &self.backend {
            #[cfg(feature = "host-static")]
            StreamRxBackend::CoreNative { queue, .. } => queue.grant(credit),
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::CoreHostHandle {
                ctx,
                rx_handle,
                closed,
                ..
            } => {
                if closed.load(Ordering::Acquire) {
                    return Err(PluginError::with_code(
                        "cordis/stream-closed",
                        "stream receiver is closed",
                    ));
                }
                let bridge = ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| PluginError::with_code("cordis/bridge-missing", e.to_string()))?;
                bridge
                    .ops()
                    .stream_grant(ctx, *rx_handle, credit.min(u32::MAX as usize) as u32)
                    .map_err(|e| PluginError::with_code("cordis/stream-grant-failed", e))
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                host,
                rx_handle,
                closed,
                ..
            } => {
                if closed.load(Ordering::Acquire) {
                    return Err(PluginError::with_code(
                        "cordis/stream-closed",
                        "stream receiver is closed",
                    ));
                }
                let Some(vtable) = (unsafe { crate::host_vtable(host) }) else {
                    return Err(PluginError::with_code(
                        "cordis/invalid-host",
                        "null host vtable",
                    ));
                };
                match (vtable.stream_grant)(
                    host.host_data,
                    *rx_handle,
                    credit.min(u32::MAX as usize) as u32,
                ) {
                    cordis_plugin_abi::stabby_v1::AbiStatus::Ok => Ok(()),
                    cordis_plugin_abi::stabby_v1::AbiStatus::Err { code, message } => {
                        Err(PluginError::with_code(code.as_str(), message.as_str()))
                    }
                    cordis_plugin_abi::stabby_v1::AbiStatus::Panicked { diagnostic } => {
                        Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
                    }
                }
            }
            #[cfg(target_arch = "wasm32")]
            StreamRxBackend::Wasm {
                rx_handle, closed, ..
            } => {
                if closed.load(Ordering::Acquire) {
                    return Err(PluginError::with_code(
                        "cordis/stream-closed",
                        "stream receiver is closed",
                    ));
                }
                crate::wasm_host::stream_grant(*rx_handle, credit.min(u32::MAX as usize) as u32)
            }
            StreamRxBackend::Errored { .. } => Err(PluginError::with_code(
                "cordis/stream-closed",
                "stream receiver is errored or closed",
            )),
        }
    }

    /// Close the receiving half of the stream immediately.
    pub fn close(&self) -> PluginResult<()> {
        match &self.backend {
            #[cfg(feature = "host-static")]
            StreamRxBackend::CoreNative {
                queue,
                _anchor,
                transferred,
                ..
            } => {
                if !transferred.swap(true, Ordering::AcqRel) {
                    queue.close();
                    if let Ok(mut guard) = _anchor.lock() {
                        guard.take();
                    }
                }
                Ok(())
            }
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::CoreHostHandle {
                ctx,
                rx_handle,
                closed,
                ..
            } => {
                if !closed.swap(true, Ordering::AcqRel)
                    && let Ok(bridge) =
                        ctx.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    let _ = bridge.ops().stream_close(ctx, *rx_handle);
                }
                Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                host,
                rx_handle,
                closed,
                ..
            } => {
                if !closed.swap(true, Ordering::AcqRel)
                    && let Some(vtable) = (unsafe { crate::host_vtable(host) })
                {
                    let _ = (vtable.stream_close)(host.host_data, *rx_handle);
                }
                Ok(())
            }
            #[cfg(target_arch = "wasm32")]
            StreamRxBackend::Wasm {
                rx_handle, closed, ..
            } => {
                if !closed.swap(true, Ordering::AcqRel) {
                    let _ = crate::wasm_host::stream_close(*rx_handle);
                }
                Ok(())
            }
            StreamRxBackend::Errored { .. } => Ok(()),
        }
    }

    /// Transfer ownership of this stream receiver into a wire/FFI handle for
    /// cross-boundary handoff (`Portable`, `Stabby`, or `Wasm`).
    pub fn into_wire_handle(self, codec: WireCodec) -> PluginResult<CordisStreamWireHandle> {
        let (handle, guard) = self.into_wire_handle_guarded(codec)?;
        guard.disarm();
        Ok(handle)
    }

    /// Transfer ownership of this stream receiver into a wire/FFI handle
    /// paired with an [`ExportedStreamHandleGuard`] that closes the handle if
    /// dropped before [`ExportedStreamHandleGuard::disarm`] is called.
    pub fn into_wire_handle_guarded(
        mut self,
        codec: WireCodec,
    ) -> PluginResult<(CordisStreamWireHandle, ExportedStreamHandleGuard)> {
        #[cfg(not(all(feature = "host-static", not(target_arch = "wasm32"))))]
        let _ = codec;
        match &mut self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::CoreNative {
                queue,
                ctx,
                _anchor,
                transferred,
            } => {
                if transferred.swap(true, Ordering::AcqRel) {
                    return Err(PluginError::with_code(
                        "cordis/stream-closed",
                        "stream receiver is already closed or transferred",
                    ));
                }
                let bridge = match ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    Ok(b) => b,
                    Err(e) => {
                        transferred.store(false, Ordering::Release);
                        return Err(PluginError::with_code("cordis/bridge-missing", e.to_string()));
                    }
                };
                let codec_tag = wire_codec_to_abi_tag(codec);
                let adapter = Arc::new(NativeWireRxAdapter {
                    queue: Arc::clone(queue),
                    _anchor: Arc::clone(_anchor),
                });
                let rx_handle = match bridge
                    .ops()
                    .register_native_stream_rx(ctx, adapter, codec_tag)
                {
                    Ok(h) => h,
                    Err(e) => {
                        transferred.store(false, Ordering::Release);
                        return Err(PluginError::with_code("cordis/stream-export-failed", e));
                    }
                };
                let close_ctx = ctx.clone();
                let guard = ExportedStreamHandleGuard {
                    close_fn: Some(Box::new(move || {
                        if let Ok(bridge) = close_ctx
                            .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                        {
                            let _ = bridge.ops().stream_close(&close_ctx, rx_handle);
                        }
                    })),
                };
                Ok((
                    CordisStreamWireHandle {
                        rx_handle,
                        codec: codec_tag,
                    },
                    guard,
                ))
            }
            #[cfg(all(feature = "host-static", target_arch = "wasm32"))]
            StreamRxBackend::CoreNative { .. } => Err(PluginError::with_code(
                "cordis/stream-export-unsupported",
                "host-static stream export is not available on wasm32",
            )),
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::CoreHostHandle {
                ctx,
                rx_handle,
                codec: existing_codec,
                closed,
                ..
            } => {
                if closed.swap(true, Ordering::AcqRel) {
                    return Err(PluginError::with_code(
                        "cordis/stream-closed",
                        "stream receiver is already closed or transferred",
                    ));
                }
                let h = *rx_handle;
                let existing_tag = wire_codec_to_abi_tag(*existing_codec);
                let close_ctx = ctx.clone();
                let guard = ExportedStreamHandleGuard {
                    close_fn: Some(Box::new(move || {
                        if let Ok(bridge) = close_ctx
                            .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                        {
                            let _ = bridge.ops().stream_close(&close_ctx, h);
                        }
                    })),
                };
                Ok((
                    CordisStreamWireHandle {
                        rx_handle: h,
                        codec: existing_tag,
                    },
                    guard,
                ))
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                host,
                rx_handle,
                codec: existing_codec,
                closed,
                ..
            } => {
                if closed.swap(true, Ordering::AcqRel) {
                    return Err(PluginError::with_code(
                        "cordis/stream-closed",
                        "stream receiver is already closed or transferred",
                    ));
                }
                let h = *rx_handle;
                let existing_tag = wire_codec_to_abi_tag(*existing_codec);
                let close_host = host.clone();
                let guard = ExportedStreamHandleGuard {
                    close_fn: Some(Box::new(move || {
                        if let Some(vtable) = unsafe { crate::host_vtable(&close_host) } {
                            let _ = (vtable.stream_close)(close_host.host_data, h);
                        }
                    })),
                };
                Ok((
                    CordisStreamWireHandle {
                        rx_handle: h,
                        codec: existing_tag,
                    },
                    guard,
                ))
            }
            #[cfg(target_arch = "wasm32")]
            StreamRxBackend::Wasm {
                rx_handle,
                codec: existing_codec,
                closed,
                ..
            } => {
                if closed.swap(true, Ordering::AcqRel) {
                    return Err(PluginError::with_code(
                        "cordis/stream-closed",
                        "stream receiver is already closed or transferred",
                    ));
                }
                let h = *rx_handle;
                let existing_tag = wire_codec_to_abi_tag(*existing_codec);
                let guard = ExportedStreamHandleGuard {
                    close_fn: Some(Box::new(move || {
                        let _ = crate::wasm_host::stream_close(h);
                    })),
                };
                Ok((
                    CordisStreamWireHandle {
                        rx_handle: h,
                        codec: existing_tag,
                    },
                    guard,
                ))
            }
            StreamRxBackend::Errored { error } => Err(error.take().unwrap_or_else(|| {
                PluginError::with_code(
                    "cordis/stream-closed",
                    "stream receiver is errored or closed",
                )
            })),
        }
    }

    fn close_raw_rx_handle(ctx: &Context, rx_handle: u64) {
        if rx_handle == 0 {
            return;
        }
        match &ctx.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Core { inner, .. } => {
                if let Ok(bridge) =
                    inner.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    let _ = bridge.ops().stream_close(inner, rx_handle);
                }
            }
            #[cfg(all(feature = "host-static", target_arch = "wasm32"))]
            ContextBackend::Core { .. } => {}
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => {
                if let Some(vtable) = unsafe { crate::host_vtable(host) } {
                    let _ = (vtable.stream_close)(host.host_data, rx_handle);
                }
            }
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { .. } => {
                let _ = crate::wasm_host::stream_close(rx_handle);
            }
        }
    }

    /// Reconstruct a consumer-generation-bound [`CordisStreamRx<T>`] from a
    /// transferred [`CordisStreamWireHandle`].
    pub fn from_wire_handle(
        ctx: Option<Context>,
        handle: CordisStreamWireHandle,
    ) -> PluginResult<Self> {
        if handle.rx_handle == 0 {
            return Err(PluginError::with_code(
                "cordis/invalid-stream-handle",
                "received null stream receiver handle",
            ));
        }
        let ctx = match ctx {
            Some(c) => c,
            None => {
                #[cfg(not(target_arch = "wasm32"))]
                {
                    current_stream_consumer_context().ok_or_else(|| {
                        PluginError::with_code(
                            "cordis/stream-context-missing",
                            "no consumer Context available to bind transferred stream receiver",
                        )
                    })?
                }
                #[cfg(target_arch = "wasm32")]
                {
                    Context::from_wasm_root()
                }
            }
        };
        let Some(codec) = WireCodec::from_abi_tag(handle.codec) else {
            Self::close_raw_rx_handle(&ctx, handle.rx_handle);
            return Err(PluginError::with_code(
                "cordis/codec-unsupported",
                format!("unsupported stream wire codec tag {}", handle.codec),
            ));
        };
        match ctx.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            ContextBackend::Core { inner, .. } => Ok(Self {
                backend: StreamRxBackend::CoreHostHandle {
                    ctx: inner,
                    rx_handle: handle.rx_handle,
                    codec,
                    closed: AtomicBool::new(false),
                },
                _marker: PhantomData,
            }),
            #[cfg(all(feature = "host-static", target_arch = "wasm32"))]
            ContextBackend::Core { .. } => Err(PluginError::with_code(
                "cordis/stream-unsupported",
                "host-static stream receiver is not available on wasm32",
            )),
            #[cfg(not(target_arch = "wasm32"))]
            ContextBackend::Stabby(host) => Ok(Self {
                backend: StreamRxBackend::Stabby {
                    host,
                    rx_handle: handle.rx_handle,
                    codec,
                    closed: AtomicBool::new(false),
                    _marker: PhantomData,
                },
                _marker: PhantomData,
            }),
            #[cfg(target_arch = "wasm32")]
            ContextBackend::Wasm { ctx_handle } => {
                if let Err(err) = ctx_handle.handle_id() {
                    let _ = crate::wasm_host::stream_close(handle.rx_handle);
                    return Err(err);
                }
                Ok(Self {
                    backend: StreamRxBackend::Wasm {
                        rx_handle: handle.rx_handle,
                        codec,
                        closed: AtomicBool::new(false),
                        _marker: PhantomData,
                    },
                    _marker: PhantomData,
                })
            }
        }
    }
}

impl<T> Drop for CordisStreamRx<T> {
    fn drop(&mut self) {
        match &self.backend {
            #[cfg(feature = "host-static")]
            StreamRxBackend::CoreNative {
                queue,
                _anchor,
                transferred,
                ..
            } => {
                if !transferred.swap(true, Ordering::AcqRel) {
                    queue.close();
                    if let Ok(mut guard) = _anchor.lock() {
                        guard.take();
                    }
                }
            }
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::CoreHostHandle {
                ctx,
                rx_handle,
                closed,
                ..
            } => {
                if !closed.swap(true, Ordering::AcqRel)
                    && let Ok(bridge) =
                        ctx.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    let _ = bridge.ops().stream_close(ctx, *rx_handle);
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                host,
                rx_handle,
                closed,
                ..
            } => {
                if !closed.swap(true, Ordering::AcqRel)
                    && let Some(vtable) = (unsafe { crate::host_vtable(host) })
                {
                    let _ = (vtable.stream_close)(host.host_data, *rx_handle);
                }
            }
            #[cfg(target_arch = "wasm32")]
            StreamRxBackend::Wasm {
                rx_handle, closed, ..
            } => {
                if !closed.swap(true, Ordering::AcqRel) {
                    let _ = crate::wasm_host::stream_close(*rx_handle);
                }
            }
            StreamRxBackend::Errored { .. } => {}
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl<T> CordisFfiTransfer for CordisStreamRx<T>
where
    T: CordisPortableCodec + Send + Sync + 'static,
{
    type Abi = cordis_plugin_abi::stabby_v1::AbiStreamPairResult;
    const ABI_REPORT: &'static cordis_plugin_abi::stabby_v1::AbiTypeReport =
        <cordis_plugin_abi::stabby_v1::AbiStreamPairResult as cordis_plugin_abi::stabby_v1::stabby::abi::IStable>::REPORT;

    fn into_abi(self) -> Self::Abi {
        let codec = self.codec().unwrap_or(WireCodec::Rkyv);
        match self.into_wire_handle(codec) {
            Ok(h) => cordis_plugin_abi::stabby_v1::AbiStreamPairResult::ok(h.codec as u64, h.rx_handle),
            Err(err) => cordis_plugin_abi::stabby_v1::AbiStreamPairResult::err(
                err.code.as_deref().unwrap_or("cordis/stream-export-failed"),
                err.message,
            ),
        }
    }

    fn from_abi(abi: Self::Abi) -> Self {
        match abi.status {
            cordis_plugin_abi::stabby_v1::AbiStatus::Ok => {
                let Ok(codec) = u8::try_from(abi.tx_handle) else {
                    if let Some(ctx) = current_stream_consumer_context() {
                        Self::close_raw_rx_handle(&ctx, abi.rx_handle);
                    }
                    return Self::errored(PluginError::with_code(
                        "cordis/codec-unsupported",
                        format!("stream wire codec tag {} out of u8 range", abi.tx_handle),
                    ));
                };
                let handle = CordisStreamWireHandle {
                    rx_handle: abi.rx_handle,
                    codec,
                };
                match Self::from_wire_handle(None, handle) {
                    Ok(rx) => rx,
                    Err(err) => Self::errored(err),
                }
            }
            cordis_plugin_abi::stabby_v1::AbiStatus::Err { code, message } => {
                Self::errored(PluginError::with_code(code.as_str(), message.as_str()))
            }
            cordis_plugin_abi::stabby_v1::AbiStatus::Panicked { diagnostic } => {
                Self::errored(PluginError::with_code("cordis/panic", diagnostic.as_str()))
            }
        }
    }
}

/// Open a generation-bound, credit-flow-controlled `(CordisStreamTx<T>, CordisStreamRx<T>)`
/// pair on `ctx` using the default wire codec ([`WireCodec::Rkyv`]).
pub(crate) fn open_stream_on_context<T>(
    ctx: &Context,
    initial_credit: usize,
) -> PluginResult<(CordisStreamTx<T>, CordisStreamRx<T>)>
where
    T: CordisPortableCodec + Send + Sync + 'static,
{
    open_stream_on_context_with_codec(ctx, initial_credit, WireCodec::Rkyv)
}

/// Open a generation-bound, credit-flow-controlled `(CordisStreamTx<T>, CordisStreamRx<T>)`
/// pair on `ctx` with an explicit [`WireCodec`] for cross-ABI (`Stabby` / `Wasm`)
/// transport.
pub(crate) fn open_stream_on_context_with_codec<T>(
    ctx: &Context,
    initial_credit: usize,
    codec: WireCodec,
) -> PluginResult<(CordisStreamTx<T>, CordisStreamRx<T>)>
where
    T: CordisPortableCodec + Send + Sync + 'static,
{
    match &ctx.backend {
        #[cfg(feature = "host-static")]
        ContextBackend::Core { inner, .. } => {
            let queue = Arc::new(NativeBoundedQueue::new(initial_credit));
            let close_q = Arc::clone(&queue);
            let mut anchor_box: Option<Box<dyn Any + Send + Sync>> = None;

            #[cfg(not(target_arch = "wasm32"))]
            if let Ok(bridge) =
                inner.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
            {
                let close_for_anchor = Arc::clone(&queue);
                match bridge.ops().anchor_native_stream(
                    inner,
                    initial_credit.min(u32::MAX as usize) as u32,
                    Box::new(move || close_for_anchor.close()),
                ) {
                    Ok(a) => anchor_box = Some(a),
                    Err(e) => {
                        return Err(PluginError::with_code("cordis/stream-open-failed", e));
                    }
                }
            }

            if anchor_box.is_none() {
                inner
                    .effect(move || async move {
                        close_q.close();
                        Ok::<(), std::convert::Infallible>(())
                    })
                    .map_err(|e| PluginError::with_code("cordis/stale-generation", e.to_string()))?;
            }

            let shared_anchor = Arc::new(std::sync::Mutex::new(anchor_box));
            Ok((
                CordisStreamTx {
                    backend: StreamTxBackend::CoreNative {
                        queue: Arc::clone(&queue),
                        _anchor: Arc::clone(&shared_anchor),
                    },
                    _marker: PhantomData,
                },
                CordisStreamRx {
                    backend: StreamRxBackend::CoreNative {
                        queue,
                        ctx: inner.clone(),
                        _anchor: shared_anchor,
                        transferred: AtomicBool::new(false),
                    },
                    _marker: PhantomData,
                },
            ))
        }
        #[cfg(not(target_arch = "wasm32"))]
        ContextBackend::Stabby(host) => {
            let Some(vtable) = (unsafe { crate::host_vtable(host) }) else {
                return Err(PluginError::with_code(
                    "cordis/invalid-host",
                    "null host vtable",
                ));
            };
            let res =
                (vtable.stream_open)(host.host_data, initial_credit.min(u32::MAX as usize) as u32);
            match res.status {
                cordis_plugin_abi::stabby_v1::AbiStatus::Ok => Ok((
                    CordisStreamTx {
                        backend: StreamTxBackend::Stabby {
                            host: host.clone(),
                            tx_handle: res.tx_handle,
                            codec,
                            closed: AtomicBool::new(false),
                            _marker: PhantomData,
                        },
                        _marker: PhantomData,
                    },
                    CordisStreamRx {
                        backend: StreamRxBackend::Stabby {
                            host: host.clone(),
                            rx_handle: res.rx_handle,
                            codec,
                            closed: AtomicBool::new(false),
                            _marker: PhantomData,
                        },
                        _marker: PhantomData,
                    },
                )),
                cordis_plugin_abi::stabby_v1::AbiStatus::Err { code, message } => {
                    Err(PluginError::with_code(code.as_str(), message.as_str()))
                }
                cordis_plugin_abi::stabby_v1::AbiStatus::Panicked { diagnostic } => {
                    Err(PluginError::with_code("cordis/panic", diagnostic.as_str()))
                }
            }
        }
        #[cfg(target_arch = "wasm32")]
        ContextBackend::Wasm { ctx_handle } => {
            let _ = ctx_handle.handle_id()?;
            let (tx_handle, rx_handle) = crate::wasm_host::stream_open(
                initial_credit.min(u32::MAX as usize) as u32,
            )?;
            Ok((
                CordisStreamTx {
                    backend: StreamTxBackend::Wasm {
                        tx_handle,
                        codec,
                        closed: AtomicBool::new(false),
                        _marker: PhantomData,
                    },
                    _marker: PhantomData,
                },
                CordisStreamRx {
                    backend: StreamRxBackend::Wasm {
                        rx_handle,
                        codec,
                        closed: AtomicBool::new(false),
                        _marker: PhantomData,
                    },
                    _marker: PhantomData,
                },
            ))
        }
    }
}
