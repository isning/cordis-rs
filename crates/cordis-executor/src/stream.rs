//! Phased typed streams (`CordisStreamTx<T>` / `CordisStreamRx<T>`) and the
//! cross-ABI host stream registry (`HostStreamRegistry`) for Static, Stabby,
//! and Wasm plugins.
//!
//! - Same-process `Native` streams transfer `T` directly through a bounded
//!   credit queue (zero serialization), anchored to `cordis-core`'s
//!   `PortableCapability` stream ledger so provider `Fiber::restart()` /
//!   disposal deterministically terminates the stream and zeroes
//!   `PortableCapabilitySnapshot.streams`.
//! - Cross-ABI (`Stabby` / `Wasm` / `Portable`) streams transfer codec-tagged
//!   16-byte-aligned frames (`(codec, AbiOwnedBytes)`) through the same
//!   generation-bound bounded credit queue, supporting raw byte passthrough
//!   with zero hardcoded CBOR or `ValuePacket` allocation.

use std::collections::{HashMap, VecDeque};
use std::marker::PhantomData;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

use cordis_core::__internal::{
    PortableCapabilityCleanup, PortableCapabilityEndpoint,
    PortableCapabilityError, PortableCapabilityOwned,
    PortableStreamReceiver, PortableStreamSender,
};
use cordis_core::service::PortableContract;
use parking_lot::Mutex;
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;
use tokio::sync::Notify;

#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::core_bridge::WireStreamRxOps;
#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::bytes::AbiBytes;
#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::v1::{AbiOutcome, WireCodec};

use crate::ForeignContext;
use crate::dual_lane::CodecId;

/// Per-plugin resource caps governing phased Static, Stabby, and Wasm streams.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CordisStreamLimits {
    /// Maximum number of concurrently open streams owned by one plugin instance.
    pub max_concurrent_streams: usize,
    /// Maximum serialized byte size of any single stream frame.
    pub max_frame_bytes: usize,
    /// Default initial producer credit granted when opening a stream.
    pub initial_credit: usize,
}

impl Default for CordisStreamLimits {
    fn default() -> Self {
        Self {
            max_concurrent_streams: 64,
            max_frame_bytes: 1024 * 1024,
            initial_credit: 16,
        }
    }
}

/// Errors returned by [`CordisStreamHub`], [`CordisStreamTx`], [`CordisStreamRx`],
/// and [`HostStreamRegistry`].
#[derive(Debug, Error)]
pub enum CordisStreamError {
    /// Opening another stream would exceed the plugin's `max_concurrent_streams` cap.
    #[error("per-plugin concurrent stream limit ({limit}) exceeded")]
    MaxConcurrentStreamsExceeded {
        /// Configured `max_concurrent_streams` cap.
        limit: usize,
    },
    /// A frame exceeded the plugin's `max_frame_bytes` cap.
    #[error("stream frame size {len} bytes exceeds max_frame_bytes limit ({limit})")]
    FrameTooLarge {
        /// Actual encoded frame length in bytes.
        len: usize,
        /// Configured `max_frame_bytes` cap.
        limit: usize,
    },
    /// Frame serialization or deserialization failed.
    #[error("stream codec error: {0}")]
    Codec(String),
    /// Underlying `cordis-core` portable stream capability error.
    #[error(transparent)]
    Capability(#[from] PortableCapabilityError),
    /// The underlying stream frame was malformed.
    #[error("stream frame was malformed")]
    MalformedFrame,
    /// The stream was closed or its owning Fiber generation was disposed.
    #[error("stream is closed")]
    Closed,
    /// The supplied stream handle is unknown or has already been closed.
    #[error("unknown or closed stream handle {0}")]
    InvalidHandle(u64),
}

// ---------------------------------------------------------------------------
// Bounded credit queue (zero-serialization in-memory channel)
// ---------------------------------------------------------------------------

struct CreditQueueState<Item> {
    credits: usize,
    queue: VecDeque<Item>,
    sender_finished: bool,
    closed: bool,
}

pub(crate) struct BoundedCreditQueue<Item> {
    state: Mutex<CreditQueueState<Item>>,
    credit_notify: Notify,
    item_notify: Notify,
}

impl<Item> BoundedCreditQueue<Item> {
    pub(crate) fn new(initial_credit: usize) -> Self {
        Self {
            state: Mutex::new(CreditQueueState {
                credits: initial_credit,
                queue: VecDeque::new(),
                sender_finished: false,
                closed: false,
            }),
            credit_notify: Notify::new(),
            item_notify: Notify::new(),
        }
    }

    pub(crate) async fn send(&self, item: Item) -> Result<(), CordisStreamError> {
        loop {
            let mut notified = std::pin::pin!(self.credit_notify.notified());
            {
                let mut state = self.state.lock();
                if state.closed || state.sender_finished {
                    return Err(CordisStreamError::Closed);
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

    pub(crate) async fn recv(&self) -> Result<Option<Item>, CordisStreamError> {
        loop {
            let mut notified = std::pin::pin!(self.item_notify.notified());
            {
                let mut state = self.state.lock();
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

    pub(crate) fn grant(&self, credit: usize) -> Result<(), CordisStreamError> {
        const MAX_STREAM_CREDIT: usize = 65_536;
        let mut state = self.state.lock();
        if state.closed {
            return Err(CordisStreamError::Closed);
        }
        let next = state.credits.saturating_add(credit).min(MAX_STREAM_CREDIT);
        let added = next.saturating_sub(state.credits);
        state.credits = next;
        drop(state);
        if added > 0 {
            self.credit_notify.notify_waiters();
        }
        Ok(())
    }

    pub(crate) fn finish_sender(&self) {
        let mut state = self.state.lock();
        state.sender_finished = true;
        drop(state);
        self.item_notify.notify_waiters();
        self.credit_notify.notify_waiters();
    }

    pub(crate) fn close(&self) {
        let drained = {
            let mut state = self.state.lock();
            state.closed = true;
            std::mem::take(&mut state.queue)
        };
        self.item_notify.notify_waiters();
        self.credit_notify.notify_waiters();
        drop(drained);
    }
}

fn stream_contract() -> PortableContract {
    PortableContract::new("cordis.stream", "stream-v1", "channel", "1.0.0", [0x53; 32])
        .expect("static stream contract must be valid")
}

/// Anchors any in-memory stream to `cordis-core`'s portable capability stream
/// ledger so `PortableCapabilitySnapshot.streams` tracks the stream and
/// provider Fiber disposal/restart deterministically runs `on_close`.
///
/// For reentrant execution domains (Static / Stabby), the stream is anchored
/// directly in `cordis-core`'s portable capability stream ledger via
/// `open_stream_with_cleanup`. For serialized execution domains (e.g. Wasmtime),
/// `cordis-core` forbids same-domain reentrant `open_stream_with_cleanup`
/// (`ExecutionDomainReentryUnsupported`); in that case we attach a
/// generation-scoped `effect_sync` cleanup directly onto the owning Fiber so
/// Fiber disposal/restart still deterministically tears down the stream, and
/// disarm the effect on explicit early close to prevent effect accumulation.
/// Cache of one shared `PortableCapabilityOwned` per Fiber generation so
/// opening and closing streams on reentrant domains (Static / Stabby) is O(1)
/// in `PortableCapabilityOccurrence` and Fiber disposables instead of leaking
/// a new capability occurrence per stream.
struct FiberCapabilityEntry {
    token: u64,
    capability: PortableCapabilityOwned,
}

struct RootFiberStreamCapabilities {
    next_token: AtomicU64,
    entries: Mutex<HashMap<cordis_core::FiberId, FiberCapabilityEntry>>,
}

impl cordis_core::Service for RootFiberStreamCapabilities {
    const NAME: &'static str = "cordis.internal.fiber_stream_capabilities";
}

impl RootFiberStreamCapabilities {
    fn for_context(ctx: &ForeignContext) -> Result<Arc<Self>, CordisStreamError> {
        ctx.root_service_or_init(|| {
            Arc::new(Self {
                next_token: AtomicU64::new(1),
                entries: Mutex::new(HashMap::new()),
            })
        })
        .map_err(|_| CordisStreamError::Capability(PortableCapabilityError::StaleGeneration))
    }
}

pub(crate) enum CoreStreamAnchor {
    Portable {
        _tx: PortableStreamSender,
        _rx: PortableStreamReceiver,
    },
    GenerationEffect {
        effect: Option<cordis_core::effect::EffectRegistration>,
    },
}

impl Drop for CoreStreamAnchor {
    fn drop(&mut self) {
        if let Self::GenerationEffect { effect } = self
            && let Some(reg) = effect.take()
        {
            let _ = reg.disarm();
        }
    }
}

impl CoreStreamAnchor {
    pub(crate) fn open_on_core_context(
        ctx: &cordis_core::Context,
        initial_credit: usize,
        on_close: Box<dyn FnOnce() + Send + Sync>,
    ) -> Result<Self, CordisStreamError> {
        let fctx = ForeignContext::try_new(ctx.clone())
            .map_err(|_| CordisStreamError::Capability(PortableCapabilityError::StaleGeneration))?;
        let _ = fctx.bind_portable_execution_domain(
            cordis_core::__internal::PortableExecutionDomain::reentrant(),
        );
        Self::open_on_foreign_context(&fctx, initial_credit, on_close)
    }

    pub(crate) fn open_generation_effect(
        ctx: &ForeignContext,
        on_close: Box<dyn FnOnce() + Send + Sync>,
    ) -> Result<Self, CordisStreamError> {
        let on_close = Arc::new(Mutex::new(Some(on_close)));
        let effect = ctx
            .effect_sync(move || {
                if let Some(f) = on_close.lock().take() {
                    f();
                }
                Ok::<(), std::convert::Infallible>(())
            })
            .map_err(|_| {
                CordisStreamError::Capability(PortableCapabilityError::StaleGeneration)
            })?;
        Ok(Self::GenerationEffect {
            effect: Some(effect),
        })
    }

    fn borrow_or_issue_shared_capability(
        ctx: &ForeignContext,
    ) -> Result<cordis_core::__internal::PortableCapabilityRef, CordisStreamError> {
        let fiber_id = ctx
            .fiber_projection()
            .map_err(|_| CordisStreamError::Capability(PortableCapabilityError::StaleGeneration))?
            .fiber_id()
            .clone();
        let root_caps = RootFiberStreamCapabilities::for_context(ctx)?;
        // Fast path: borrow the cached capability for this Fiber generation.
        {
            let cache = root_caps.entries.lock();
            if let Some(entry) = cache.get(&fiber_id)
                && let Ok(cap_ref) = ctx.borrow_portable_capability(&entry.capability)
            {
                return Ok(cap_ref);
            }
        }
        // Slow path: issue one capability for this generation and register a
        // generation-scoped cleanup to evict the cache entry on disposal/restart.
        let capability = ctx.issue_portable_capability(
            stream_contract(),
            Arc::new(|packet| Box::pin(async move { Ok(packet) }))
                as Arc<dyn PortableCapabilityEndpoint>,
        )?;
        let cap_ref = ctx.borrow_portable_capability(&capability)?;
        let token = root_caps.next_token.fetch_add(1, Ordering::Relaxed);
        let cleanup_fiber = fiber_id.clone();
        let cleanup_caps = Arc::downgrade(&root_caps);
        let disposed = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let disposed_cb = Arc::clone(&disposed);
        ctx.effect_sync(move || {
                let removed = cleanup_caps.upgrade().and_then(|caps| {
                    let mut cache = caps.entries.lock();
                    disposed_cb.store(true, Ordering::Release);
                    if cache.get(&cleanup_fiber).is_some_and(|e| e.token == token) {
                        cache.remove(&cleanup_fiber)
                    } else {
                        None
                    }
                });
                drop(removed);
                Ok::<(), std::convert::Infallible>(())
            })
            .map_err(|_| {
                CordisStreamError::Capability(PortableCapabilityError::StaleGeneration)
            })?;
        let previous = {
            let mut cache = root_caps.entries.lock();
            if disposed.load(Ordering::Acquire) {
                drop(cache);
                drop(capability);
                return Err(CordisStreamError::Capability(
                    PortableCapabilityError::StaleGeneration,
                ));
            }
            cache.insert(fiber_id, FiberCapabilityEntry { token, capability })
        };
        drop(previous);
        Ok(cap_ref)
    }

    pub(crate) fn open_on_foreign_context(
        ctx: &ForeignContext,
        initial_credit: usize,
        on_close: Box<dyn FnOnce() + Send + Sync>,
    ) -> Result<Self, CordisStreamError> {
        let cap_ref = Self::borrow_or_issue_shared_capability(ctx)?;
        let on_close = Arc::new(Mutex::new(Some(on_close)));
        let on_close_portable = Arc::clone(&on_close);
        let cleanup = PortableCapabilityCleanup::new(move || {
            let cb = on_close_portable.lock().take();
            async move {
                if let Some(f) = cb {
                    f();
                }
                Ok::<(), std::convert::Infallible>(())
            }
        });
        match cap_ref.open_stream_with_cleanup(initial_credit, cleanup) {
            Ok((tx, rx)) => Ok(Self::Portable { _tx: tx, _rx: rx }),
            Err(PortableCapabilityError::ExecutionDomainReentryUnsupported) => {
                // Serialized executors (e.g. Wasmtime) cannot borrow a capability
                // back into their own generation; bind a generation-scoped cleanup
                // effect directly onto the Fiber so restart/dispose still closes
                // the stream deterministically.
                let effect = ctx
                    .effect_sync(move || {
                        if let Some(f) = on_close.lock().take() {
                            f();
                        }
                        Ok::<(), std::convert::Infallible>(())
                    })
                    .map_err(|_| {
                        CordisStreamError::Capability(PortableCapabilityError::StaleGeneration)
                    })?;
                Ok(Self::GenerationEffect {
                    effect: Some(effect),
                })
            }
            Err(err) => Err(CordisStreamError::Capability(err)),
        }
    }
}

// ---------------------------------------------------------------------------
// CordisStreamHub / CordisStreamTx<T> / CordisStreamRx<T>
// ---------------------------------------------------------------------------

struct StreamSlotPermit {
    active_streams: Arc<AtomicUsize>,
    _anchor: Option<CoreStreamAnchor>,
}

impl Drop for StreamSlotPermit {
    fn drop(&mut self) {
        self.active_streams.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Per-plugin stream hub backed by `cordis-core::capability::stream`, enforcing
/// `max_concurrent_streams` and `max_frame_bytes` for Static, Stabby, and Wasm
/// plugins with zero hardcoded CBOR or `ValuePacket` overhead.
pub struct CordisStreamHub {
    context: ForeignContext,
    limits: CordisStreamLimits,
    active_streams: Arc<AtomicUsize>,
}

impl CordisStreamHub {
    /// Create a stream hub bound to `context`'s exact Fiber generation with
    /// explicit per-plugin caps.
    pub fn new(
        context: &ForeignContext,
        limits: CordisStreamLimits,
    ) -> Result<Self, CordisStreamError> {
        if context.validate().is_err() {
            return Err(CordisStreamError::Capability(
                PortableCapabilityError::StaleGeneration,
            ));
        }
        Ok(Self {
            context: context.clone(),
            limits,
            active_streams: Arc::new(AtomicUsize::new(0)),
        })
    }

    /// Configured resource caps for this stream hub.
    pub const fn limits(&self) -> CordisStreamLimits {
        self.limits
    }

    /// Number of currently open streams counted against `max_concurrent_streams`.
    pub fn active_streams(&self) -> usize {
        self.active_streams.load(Ordering::Acquire)
    }

    fn claim_slot(&self) -> Result<(), CordisStreamError> {
        let mut current = self.active_streams.load(Ordering::Acquire);
        loop {
            if current >= self.limits.max_concurrent_streams {
                return Err(CordisStreamError::MaxConcurrentStreamsExceeded {
                    limit: self.limits.max_concurrent_streams,
                });
            }
            match self.active_streams.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                Err(observed) => current = observed,
            }
        }
    }

    /// Open a typed bidirectional-credit stream pair `(CordisStreamTx<T>, CordisStreamRx<T>)`
    /// using the hub's default `initial_credit`.
    pub fn open_stream<T>(&self) -> Result<(CordisStreamTx<T>, CordisStreamRx<T>), CordisStreamError> {
        self.open_stream_with_credit(self.limits.initial_credit)
    }

    /// Open a typed stream pair with an explicit `initial_credit` and codec.
    pub fn open_stream_with_credit<T>(
        &self,
        initial_credit: usize,
    ) -> Result<(CordisStreamTx<T>, CordisStreamRx<T>), CordisStreamError> {
        self.open_stream_with_codec(initial_credit, CodecId::Json)
    }

    /// Open a typed stream pair using an explicit negotiated [`CodecId`].
    pub fn open_stream_with_codec<T>(
        &self,
        initial_credit: usize,
        codec: CodecId,
    ) -> Result<(CordisStreamTx<T>, CordisStreamRx<T>), CordisStreamError> {
        self.claim_slot()?;
        let queue: Arc<BoundedCreditQueue<StreamFrame>> =
            Arc::new(BoundedCreditQueue::new(initial_credit));
        let close_q = Arc::clone(&queue);
        let anchor = match CoreStreamAnchor::open_on_foreign_context(
            &self.context,
            initial_credit,
            Box::new(move || close_q.close()),
        ) {
            Ok(a) => a,
            Err(err) => {
                self.active_streams.fetch_sub(1, Ordering::AcqRel);
                return Err(err);
            }
        };
        let permit = Arc::new(StreamSlotPermit {
            active_streams: Arc::clone(&self.active_streams),
            _anchor: Some(anchor),
        });
        Ok((
            CordisStreamTx {
                queue: Arc::clone(&queue),
                codec,
                max_frame_bytes: self.limits.max_frame_bytes,
                _permit: Arc::clone(&permit),
                _marker: PhantomData,
            },
            CordisStreamRx {
                queue,
                max_frame_bytes: self.limits.max_frame_bytes,
                _permit: permit,
                _marker: PhantomData,
            },
        ))
    }

    /// Open a zero-serialization same-process native stream pair carrying `T`
    /// directly through a bounded credit queue anchored to `cordis-core`.
    pub fn open_native_stream<T: Send + 'static>(
        &self,
        initial_credit: usize,
    ) -> Result<(NativeStreamTx<T>, NativeStreamRx<T>), CordisStreamError> {
        self.claim_slot()?;
        let queue: Arc<BoundedCreditQueue<T>> = Arc::new(BoundedCreditQueue::new(initial_credit));
        let close_q = Arc::clone(&queue);
        let anchor = match CoreStreamAnchor::open_on_foreign_context(
            &self.context,
            initial_credit,
            Box::new(move || close_q.close()),
        ) {
            Ok(a) => a,
            Err(err) => {
                self.active_streams.fetch_sub(1, Ordering::AcqRel);
                return Err(err);
            }
        };
        let permit = Arc::new(StreamSlotPermit {
            active_streams: Arc::clone(&self.active_streams),
            _anchor: Some(anchor),
        });
        Ok((
            NativeStreamTx {
                queue: Arc::clone(&queue),
                _permit: Arc::clone(&permit),
            },
            NativeStreamRx {
                queue,
                _permit: permit,
            },
        ))
    }
}

/// Zero-serialization in-memory native stream sender.
pub struct NativeStreamTx<T> {
    queue: Arc<BoundedCreditQueue<T>>,
    _permit: Arc<StreamSlotPermit>,
}

impl<T> NativeStreamTx<T> {
    /// Send a native `T` directly into the bounded credit queue (zero serialization).
    pub async fn send(&self, item: T) -> Result<(), CordisStreamError> {
        self.queue.send(item).await
    }

    /// Gracefully finish the sending half of the stream.
    pub fn finish(self) {
        self.queue.finish_sender();
    }
}

impl<T> Drop for NativeStreamTx<T> {
    fn drop(&mut self) {
        self.queue.finish_sender();
    }
}

/// Zero-serialization in-memory native stream receiver.
pub struct NativeStreamRx<T> {
    queue: Arc<BoundedCreditQueue<T>>,
    _permit: Arc<StreamSlotPermit>,
}

impl<T> NativeStreamRx<T> {
    /// Grant additional producer credit.
    pub fn grant(&self, credit: usize) -> Result<(), CordisStreamError> {
        self.queue.grant(credit)
    }

    /// Receive the next native `T`, returning `Ok(None)` on clean EOF.
    pub async fn recv(&mut self) -> Result<Option<T>, CordisStreamError> {
        self.queue.recv().await
    }

    /// Close the receiving half of the stream.
    pub async fn close(&self) -> Result<(), CordisStreamError> {
        self.queue.close();
        Ok(())
    }
}

impl<T> Drop for NativeStreamRx<T> {
    fn drop(&mut self) {
        self.queue.close();
    }
}

struct StreamFrame {
    codec: CodecId,
    bytes: Vec<u8>,
}

/// Typed wire stream sender enforcing `max_frame_bytes` and using the negotiated
/// [`CodecId`] without hardcoded CBOR or `ValuePacket` allocation.
pub struct CordisStreamTx<T> {
    queue: Arc<BoundedCreditQueue<StreamFrame>>,
    codec: CodecId,
    max_frame_bytes: usize,
    _permit: Arc<StreamSlotPermit>,
    _marker: PhantomData<fn(&T)>,
}

impl<T> CordisStreamTx<T> {
    /// Configured `max_frame_bytes` cap for this sender.
    pub const fn max_frame_bytes(&self) -> usize {
        self.max_frame_bytes
    }

    /// Negotiated wire codec for this sender.
    pub const fn codec(&self) -> CodecId {
        self.codec
    }

    /// Send a raw byte frame tagged with the sender's codec, rejecting frames
    /// exceeding `max_frame_bytes`.
    pub async fn send_raw(&self, bytes: Vec<u8>) -> Result<(), CordisStreamError> {
        if bytes.len() > self.max_frame_bytes {
            return Err(CordisStreamError::FrameTooLarge {
                len: bytes.len(),
                limit: self.max_frame_bytes,
            });
        }
        self.queue
            .send(StreamFrame {
                codec: self.codec,
                bytes,
            })
            .await
    }

    /// Encode `item` using the negotiated wire codec and send it over the
    /// stream, enforcing `max_frame_bytes`.
    pub async fn send(&self, item: &T) -> Result<(), CordisStreamError>
    where
        T: Serialize,
    {
        let buf = match self.codec {
            CodecId::Json => serde_json::to_vec(item)
                .map_err(|err| CordisStreamError::Codec(err.to_string()))?,
            CodecId::Cbor => {
                let mut out = Vec::new();
                ciborium::into_writer(item, &mut out)
                    .map_err(|err| CordisStreamError::Codec(err.to_string()))?;
                out
            }
            CodecId::Rkyv | CodecId::Postcard => {
                return Err(CordisStreamError::Codec(format!(
                    "codec `{}` is not supported on CordisStreamTx::send serde path; use send_raw",
                    self.codec.as_str()
                )));
            }
        };
        self.send_raw(buf).await
    }

    /// Gracefully close the sending half of the stream.
    pub fn finish(self) {
        self.queue.finish_sender();
    }
}

impl<T> Drop for CordisStreamTx<T> {
    fn drop(&mut self) {
        self.queue.finish_sender();
    }
}

/// Typed wire stream receiver enforcing `max_frame_bytes` on received frames.
pub struct CordisStreamRx<T> {
    queue: Arc<BoundedCreditQueue<StreamFrame>>,
    max_frame_bytes: usize,
    _permit: Arc<StreamSlotPermit>,
    _marker: PhantomData<fn() -> T>,
}

impl<T> CordisStreamRx<T> {
    /// Configured `max_frame_bytes` cap for this receiver.
    pub const fn max_frame_bytes(&self) -> usize {
        self.max_frame_bytes
    }

    /// Grant additional producer credit to the sender.
    pub fn grant(&self, credit: usize) -> Result<(), CordisStreamError> {
        self.queue.grant(credit)
    }

    /// Receive the next raw byte frame, returning `Ok(None)` on clean EOF.
    pub async fn recv_raw(&mut self) -> Result<Option<Vec<u8>>, CordisStreamError> {
        let Some(frame) = self.queue.recv().await? else {
            return Ok(None);
        };
        if frame.bytes.len() > self.max_frame_bytes {
            return Err(CordisStreamError::FrameTooLarge {
                len: frame.bytes.len(),
                limit: self.max_frame_bytes,
            });
        }
        Ok(Some(frame.bytes))
    }

    /// Receive and decode the next typed item, returning `Ok(None)` on clean EOF.
    pub async fn recv(&mut self) -> Result<Option<T>, CordisStreamError>
    where
        T: DeserializeOwned,
    {
        let Some(frame) = self.queue.recv().await? else {
            return Ok(None);
        };
        if frame.bytes.len() > self.max_frame_bytes {
            return Err(CordisStreamError::FrameTooLarge {
                len: frame.bytes.len(),
                limit: self.max_frame_bytes,
            });
        }
        let item = match frame.codec {
            CodecId::Json => serde_json::from_slice(&frame.bytes)
                .map_err(|err| CordisStreamError::Codec(err.to_string()))?,
            CodecId::Cbor => crate::dual_lane::decode_cbor_bounded(frame.bytes.as_slice())
                .map_err(CordisStreamError::Codec)?,
            CodecId::Rkyv | CodecId::Postcard => {
                return Err(CordisStreamError::Codec(format!(
                    "codec `{}` is not supported on CordisStreamRx::recv serde path; use recv_raw",
                    frame.codec.as_str()
                )));
            }
        };
        Ok(Some(item))
    }

    /// Close the receiving half of the stream.
    pub async fn close(&self) -> Result<(), CordisStreamError> {
        self.queue.close();
        Ok(())
    }
}

impl<T> Drop for CordisStreamRx<T> {
    fn drop(&mut self) {
        self.queue.close();
    }
}

// ---------------------------------------------------------------------------
// Cross-ABI HostStreamRegistry (Static <-> Stabby <-> Wasm)
// ---------------------------------------------------------------------------

#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct WireFrame {
    pub codec: WireCodec,
    pub payload: AbiBytes,
}

#[cfg(not(target_arch = "wasm32"))]
struct HostStreamSlotPermit {
    owner: cordis_core::FiberId,
    owner_streams: Arc<Mutex<HashMap<cordis_core::FiberId, usize>>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for HostStreamSlotPermit {
    fn drop(&mut self) {
        let mut map = self.owner_streams.lock();
        if let Some(count) = map.get_mut(&self.owner) {
            if *count <= 1 {
                map.remove(&self.owner);
            } else {
                *count -= 1;
            }
        }
    }
}

#[cfg(not(target_arch = "wasm32"))]
struct WireAnchorState {
    closed: bool,
    anchor: Option<CoreStreamAnchor>,
}

#[cfg(not(target_arch = "wasm32"))]
struct HostTxEntry {
    queue: Arc<BoundedCreditQueue<WireFrame>>,
    max_frame_bytes: usize,
    _paired_rx: u64,
    _anchor: Arc<Mutex<WireAnchorState>>,
    _permit: Arc<HostStreamSlotPermit>,
}

#[cfg(not(target_arch = "wasm32"))]
enum HostRxKind {
    Wire {
        queue: Arc<BoundedCreditQueue<WireFrame>>,
        max_frame_bytes: usize,
        paired_tx: u64,
        _anchor: Arc<Mutex<WireAnchorState>>,
        _permit: Arc<HostStreamSlotPermit>,
    },
    NativeBridge {
        ops: Arc<dyn WireStreamRxOps>,
        preferred_codec: WireCodec,
        max_frame_bytes: usize,
        cleanup: Arc<Mutex<WireAnchorState>>,
        _permit: Arc<HostStreamSlotPermit>,
    },
}

/// Process-wide handle-indexed registry backing `AbiHostVtable::stream_*`,
/// WIT `host::stream-*`, and `NativeBridgeOps::stream_*` so Static, Stabby,
/// and Wasm plugins share one generation-bound stream handle space.
#[cfg(not(target_arch = "wasm32"))]
pub(crate) struct HostStreamRegistry {
    next_id: AtomicU64,
    id_seed: u64,
    owner_streams: Arc<Mutex<HashMap<cordis_core::FiberId, usize>>>,
    tx_table: Mutex<HashMap<u64, Arc<HostTxEntry>>>,
    rx_table: Mutex<HashMap<u64, Arc<HostRxKind>>>,
}

#[cfg(not(target_arch = "wasm32"))]
impl cordis_core::Service for HostStreamRegistry {
    const NAME: &'static str = "cordis.internal.host_stream_registry";
}

#[cfg(not(target_arch = "wasm32"))]
impl HostStreamRegistry {
    /// Resolves or initializes the Root-Context-scoped [`HostStreamRegistry`] (`AP-39`).
    pub(crate) fn for_context(ctx: &ForeignContext) -> Result<Arc<Self>, CordisStreamError> {
        ctx.root_service_or_init(|| Arc::new(Self::new()))
            .map_err(|_| CordisStreamError::Capability(PortableCapabilityError::StaleGeneration))
    }

    /// Resolves or initializes the Root-Context-scoped [`HostStreamRegistry`] from a native [`cordis_core::Context`] (`AP-39`).
    pub(crate) fn for_core_context(ctx: &cordis_core::Context) -> Result<Arc<Self>, CordisStreamError> {
        let root_ctx = ctx.root();
        if let Ok(existing) = root_ctx.try_service::<Self>() {
            return Ok(existing);
        }
        let instance = Arc::new(Self::new());
        let _ = root_ctx.provide(instance);
        root_ctx
            .try_service::<Self>()
            .map_err(|_| CordisStreamError::Capability(PortableCapabilityError::StaleGeneration))
    }

    fn new() -> Self {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};
        use std::time::{SystemTime, UNIX_EPOCH};

        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u32(std::process::id());
        if let Ok(dur) = SystemTime::now().duration_since(UNIX_EPOCH) {
            hasher.write_u128(dur.as_nanos());
        }
        let id_seed = hasher.finish();
        Self {
            next_id: AtomicU64::new(1),
            id_seed,
            owner_streams: Arc::new(Mutex::new(HashMap::new())),
            tx_table: Mutex::new(HashMap::new()),
            rx_table: Mutex::new(HashMap::new()),
        }
    }

    #[inline]
    fn splitmix64(mut z: u64) -> u64 {
        z = z.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn alloc_id(&self) -> u64 {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};

        loop {
            let seq = self.next_id.fetch_add(1, Ordering::Relaxed);
            // Fresh OS-entropy-seeded SipHash per allocation -> non-invertible capability token.
            let mut h = RandomState::new().build_hasher();
            h.write_u64(seq);
            h.write_u64(self.id_seed);
            let token = Self::splitmix64(h.finish());
            if token != 0
                && !self.tx_table.lock().contains_key(&token)
                && !self.rx_table.lock().contains_key(&token)
            {
                return token;
            }
        }
    }

    fn claim_live_stream(
        &self,
        owner: cordis_core::FiberId,
        max_concurrent_streams: usize,
    ) -> Result<Arc<HostStreamSlotPermit>, CordisStreamError> {
        let mut map = self.owner_streams.lock();
        let current = map.get(&owner).copied().unwrap_or(0);
        if current >= max_concurrent_streams {
            return Err(CordisStreamError::MaxConcurrentStreamsExceeded {
                limit: max_concurrent_streams,
            });
        }
        map.insert(owner.clone(), current + 1);
        drop(map);
        Ok(Arc::new(HostStreamSlotPermit {
            owner,
            owner_streams: Arc::clone(&self.owner_streams),
        }))
    }

    pub(crate) fn is_live(&self, handle: u64) -> bool {
        self.tx_table.lock().contains_key(&handle) || self.rx_table.lock().contains_key(&handle)
    }

    /// Open a generation-bound wire stream pair `(tx_handle, rx_handle)` on
    /// `ctx`, anchored to `cordis-core`'s portable capability stream ledger,
    /// enforcing `limits.max_concurrent_streams` and `limits.max_frame_bytes`.
    pub(crate) fn open_wire_stream(
        self: &Arc<Self>,
        ctx: &ForeignContext,
        initial_credit: u32,
        limits: CordisStreamLimits,
    ) -> Result<(u64, u64), CordisStreamError> {
        self.open_wire_stream_inner(ctx, initial_credit, limits, false)
    }

    /// Open a generation-bound wire stream for a serialized execution domain
    /// (such as Wasmtime) without issuing a doomed `PortableCapabilityOwned`.
    pub(crate) fn open_wire_stream_for_serialized_domain(
        self: &Arc<Self>,
        ctx: &ForeignContext,
        initial_credit: u32,
        limits: CordisStreamLimits,
    ) -> Result<(u64, u64), CordisStreamError> {
        self.open_wire_stream_inner(ctx, initial_credit, limits, true)
    }

    fn open_wire_stream_inner(
        self: &Arc<Self>,
        ctx: &ForeignContext,
        initial_credit: u32,
        limits: CordisStreamLimits,
        serialized_domain: bool,
    ) -> Result<(u64, u64), CordisStreamError> {
        let owner = ctx
            .fiber_projection()
            .map_err(|_| CordisStreamError::Capability(PortableCapabilityError::StaleGeneration))?
            .fiber_id()
            .clone();
        let permit = self.claim_live_stream(owner, limits.max_concurrent_streams)?;
        let tx_handle = self.alloc_id();
        let rx_handle = self.alloc_id();
        const MAX_STREAM_CREDIT: usize = 65_536;
        let capped_credit = (initial_credit as usize).min(MAX_STREAM_CREDIT);
        let queue = Arc::new(BoundedCreditQueue::new(capped_credit));
        let anchor_state = Arc::new(Mutex::new(WireAnchorState {
            closed: false,
            anchor: None,
        }));

        let close_q = Arc::clone(&queue);
        let cleanup_state = Arc::clone(&anchor_state);
        let weak_reg: Weak<Self> = Arc::downgrade(self);
        let on_close: Box<dyn FnOnce() + Send + Sync> = Box::new(move || {
            close_q.close();
            let (taken_anchor, removed_tx, removed_rx) = {
                let mut state = cleanup_state.lock();
                state.closed = true;
                let taken_anchor = state.anchor.take();
                if let Some(reg) = weak_reg.upgrade() {
                    let removed_tx = reg.tx_table.lock().remove(&tx_handle);
                    let removed_rx = reg.rx_table.lock().remove(&rx_handle);
                    (taken_anchor, removed_tx, removed_rx)
                } else {
                    (taken_anchor, None, None)
                }
            };
            drop(taken_anchor);
            drop(removed_tx);
            drop(removed_rx);
        });
        let anchor = if serialized_domain {
            CoreStreamAnchor::open_generation_effect(ctx, on_close)?
        } else {
            CoreStreamAnchor::open_on_foreign_context(ctx, initial_credit as usize, on_close)?
        };

        let tx_entry = Arc::new(HostTxEntry {
            queue: Arc::clone(&queue),
            max_frame_bytes: limits.max_frame_bytes,
            _paired_rx: rx_handle,
            _anchor: Arc::clone(&anchor_state),
            _permit: Arc::clone(&permit),
        });
        let rx_entry = Arc::new(HostRxKind::Wire {
            queue,
            max_frame_bytes: limits.max_frame_bytes,
            paired_tx: tx_handle,
            _anchor: Arc::clone(&anchor_state),
            _permit: permit,
        });
        {
            let mut state = anchor_state.lock();
            if state.closed {
                drop(state);
                drop(anchor);
                drop(tx_entry);
                drop(rx_entry);
                return Err(CordisStreamError::Closed);
            }
            state.anchor = Some(anchor);
            self.tx_table.lock().insert(tx_handle, tx_entry);
            self.rx_table.lock().insert(rx_handle, rx_entry);
        }
        Ok((tx_handle, rx_handle))
    }

    /// Register a static Rust plugin's `WireStreamRxOps` into the registry,
    /// attaching a generation-scoped `effect_sync` cleanup onto `ctx` so the
    /// entry is deterministically reaped on Fiber disposal/restart, and
    /// returning a transferable `rx_handle` consumable by Stabby/Wasm/Static.
    pub(crate) fn register_native_rx(
        self: &Arc<Self>,
        ctx: &cordis_core::Context,
        rx: Arc<dyn WireStreamRxOps>,
        preferred_codec: WireCodec,
        limits: CordisStreamLimits,
    ) -> Result<u64, CordisStreamError> {
        let fctx = ForeignContext::try_new(ctx.clone())
            .map_err(|_| CordisStreamError::Capability(PortableCapabilityError::StaleGeneration))?;
        let owner = fctx
            .fiber_projection()
            .map_err(|_| CordisStreamError::Capability(PortableCapabilityError::StaleGeneration))?
            .fiber_id()
            .clone();
        let permit = self.claim_live_stream(owner, limits.max_concurrent_streams)?;
        let rx_handle = self.alloc_id();
        let cleanup_ops = Arc::clone(&rx);
        let cleanup_state = Arc::new(Mutex::new(WireAnchorState {
            closed: false,
            anchor: None,
        }));
        let cleanup_state_cb = Arc::clone(&cleanup_state);
        let weak_reg: Weak<Self> = Arc::downgrade(self);
        let anchor = CoreStreamAnchor::open_on_core_context(
            ctx,
            1,
            Box::new(move || {
                let (taken_anchor, removed) = {
                    let mut state = cleanup_state_cb.lock();
                    state.closed = true;
                    let taken_anchor = state.anchor.take();
                    let removed = weak_reg
                        .upgrade()
                        .and_then(|reg| reg.rx_table.lock().remove(&rx_handle));
                    (taken_anchor, removed)
                };
                let _ = cleanup_ops.close();
                drop(taken_anchor);
                drop(removed);
            }),
        )?;
        let entry = Arc::new(HostRxKind::NativeBridge {
            ops: rx,
            preferred_codec,
            max_frame_bytes: limits.max_frame_bytes,
            cleanup: Arc::clone(&cleanup_state),
            _permit: permit,
        });
        {
            let mut state = cleanup_state.lock();
            if state.closed {
                drop(state);
                drop(anchor);
                drop(entry);
                return Err(CordisStreamError::Closed);
            }
            state.anchor = Some(anchor);
            self.rx_table.lock().insert(rx_handle, entry);
        }
        Ok(rx_handle)
    }

    pub(crate) fn tx_max_frame_bytes(&self, tx_handle: u64) -> Result<usize, CordisStreamError> {
        self.tx_table
            .lock()
            .get(&tx_handle)
            .map(|entry| entry.max_frame_bytes)
            .ok_or(CordisStreamError::InvalidHandle(tx_handle))
    }

    pub(crate) async fn send(
        &self,
        tx_handle: u64,
        codec: WireCodec,
        payload: AbiBytes,
    ) -> Result<(), CordisStreamError> {
        let entry = self
            .tx_table
            .lock()
            .get(&tx_handle)
            .cloned()
            .ok_or(CordisStreamError::InvalidHandle(tx_handle))?;
        let len = payload.as_slice().len();
        if len > entry.max_frame_bytes {
            return Err(CordisStreamError::FrameTooLarge {
                len,
                limit: entry.max_frame_bytes,
            });
        }
        entry.queue.send(WireFrame { codec, payload }).await
    }

    pub(crate) async fn recv(
        &self,
        rx_handle: u64,
    ) -> Result<Option<(WireCodec, AbiBytes)>, CordisStreamError> {
        let entry = self
            .rx_table
            .lock()
            .get(&rx_handle)
            .cloned()
            .ok_or(CordisStreamError::InvalidHandle(rx_handle))?;
        match entry.as_ref() {
            HostRxKind::Wire {
                queue,
                max_frame_bytes,
                ..
            } => {
                let Some(frame) = queue.recv().await? else {
                    // Stream reached clean EOF: reclaim rx_table entry & quota permit immediately.
                    let _ = self.close(rx_handle);
                    return Ok(None);
                };
                let len = frame.payload.as_slice().len();
                if len > *max_frame_bytes {
                    return Err(CordisStreamError::FrameTooLarge {
                        len,
                        limit: *max_frame_bytes,
                    });
                }
                Ok(Some((frame.codec, frame.payload)))
            }
            HostRxKind::NativeBridge {
                ops,
                preferred_codec,
                max_frame_bytes,
                ..
            } => match ops.recv_wire(*preferred_codec).await {
                AbiOutcome::Ok(maybe_env) => match Option::<cordis_plugin_abi::stabby_v1::AbiEnvelope>::from(maybe_env) {
                    Some(env) => {
                        let len = env.payload.as_slice().len();
                        if len > *max_frame_bytes {
                            return Err(CordisStreamError::FrameTooLarge {
                                len,
                                limit: *max_frame_bytes,
                            });
                        }
                        Ok(Some((env.codec, env.payload.ensure_host_owned())))
                    }
                    None => {
                        let _ = self.close(rx_handle);
                        Ok(None)
                    }
                },
                AbiOutcome::Err(err) => Err(CordisStreamError::Codec(format!(
                    "{}: {}",
                    err.code.as_str(),
                    err.message.as_str()
                ))),
                AbiOutcome::Panicked(diagnostic) => {
                    Err(CordisStreamError::Codec(diagnostic.as_str().to_owned()))
                }
            },
        }
    }

    pub(crate) fn grant(&self, rx_handle: u64, credit: u32) -> Result<(), CordisStreamError> {
        let entry = self
            .rx_table
            .lock()
            .get(&rx_handle)
            .cloned()
            .ok_or(CordisStreamError::InvalidHandle(rx_handle))?;
        match entry.as_ref() {
            HostRxKind::Wire { queue, .. } => queue.grant(credit as usize),
            HostRxKind::NativeBridge { ops, .. } => {
                ops.grant(credit).map_err(|e| CordisStreamError::Codec(e.message.as_str().to_owned()))
            }
        }
    }

    pub(crate) fn close(&self, handle: u64) -> Result<(), CordisStreamError> {
        if let Some(tx) = self.tx_table.lock().remove(&handle) {
            tx.queue.finish_sender();
            return Ok(());
        }
        if let Some(rx) = self.rx_table.lock().remove(&handle) {
            match rx.as_ref() {
                HostRxKind::Wire {
                    queue,
                    paired_tx,
                    _anchor,
                    ..
                } => {
                    // Take anchor out of mutex BEFORE dropping so CoreStreamAnchor
                    // is never dropped while holding `_anchor.lock()`.
                    let (anchor, paired) = {
                        let mut state = _anchor.lock();
                        state.closed = true;
                        let anchor = state.anchor.take();
                        let paired = self.tx_table.lock().remove(paired_tx);
                        (anchor, paired)
                    };
                    queue.close();
                    drop(anchor);
                    drop(paired);
                }
                HostRxKind::NativeBridge { ops, cleanup, .. } => {
                    let anchor = {
                        let mut state = cleanup.lock();
                        state.closed = true;
                        state.anchor.take()
                    };
                    let _ = ops.close();
                    drop(anchor);
                }
            }
            return Ok(());
        }
        // Idempotent close on an already-closed handle is harmless.
        Ok(())
    }
}


