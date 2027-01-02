//! Credit-flow-controlled cross-boundary streams (`CordisStreamTx<T>` and
//! `CordisStreamRx<T>`).
//!
//! - Unified `NonZeroU32` / `u32` credit across Static, Stabby, and Wasm.
//! - Real error propagation on `CordisStreamRx::close()`.
//! - Pure `host-static` bounded queue anchored via `effect_sync` +
//!   `Weak<NativeBoundedQueue<T>>` + `DisarmEffectOnDrop`.
//! - Zero `StreamRxBackend::Errored` or TLS side-channels.

use core::marker::PhantomData;
use core::num::NonZeroU32;
#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
use std::collections::VecDeque;
use std::sync::Arc;
#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
use std::sync::Weak;
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(not(target_arch = "wasm32"))]
use cordis_plugin_abi::v1::AbiOutcome;
use cordis_plugin_abi::v1::{AbiStatusCode, WireCodec};
use rkyv::Archive;
use serde::{Deserialize, Serialize};

use crate::Context;
use crate::error::{PluginError, PluginResult};
use crate::ffi_transfer::{AbiStreamRxHandle, CordisFfiTransfer};
use crate::portable_codec::{
    ArchivedView, PortableRkyvSerializer, decode_archived, decode_portable, encode_portable,
};
#[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
use crate::wasm_host::{WasmContextResource, WasmStreamRxResource, WasmStreamTxResource};

/// Disarmable handle ensuring a registered `effect_sync` closure is both
/// neutralized and removed from the Fiber disposal journal.
pub struct DisarmEffectOnDrop {
    armed: Arc<AtomicBool>,
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    registration: crate::sync_lock::FastMutex<Option<cordis_core::effect::EffectRegistration>>,
}

impl DisarmEffectOnDrop {
    /// Creates a new armed guard and its shared flag.
    #[must_use]
    pub fn new() -> (Self, Arc<AtomicBool>) {
        let armed = Arc::new(AtomicBool::new(true));
        (
            Self {
                armed: Arc::clone(&armed),
                #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
                registration: crate::sync_lock::FastMutex::new(None),
            },
            armed,
        )
    }

    /// Attaches a `cordis_core::effect::EffectRegistration` so [`Self::disarm`]
    /// evicts the cleanup entry from the Fiber disposal journal immediately.
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub(crate) fn attach_registration(&self, reg: cordis_core::effect::EffectRegistration) {
        if !self.armed.load(Ordering::Acquire) {
            reg.disarm();
            return;
        }
        let prev = self.registration.lock().replace(reg);
        if let Some(prev) = prev {
            prev.disarm();
        }
        if !self.armed.load(Ordering::Acquire)
            && let Some(r) = self.registration.lock().take()
        {
            r.disarm();
        }
    }

    /// Explicitly disarms the effect and removes any attached Fiber journal entry.
    pub fn disarm(&self) {
        self.armed.store(false, Ordering::Release);
        #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
        if let Some(reg) = self.registration.lock().take() {
            reg.disarm();
        }
    }
}

impl Drop for DisarmEffectOnDrop {
    fn drop(&mut self) {
        self.disarm();
    }
}

/// Pure in-process bounded credit queue used by `host-static` streams.
#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
pub struct NativeBoundedQueue<T> {
    state: parking_lot::Mutex<QueueState<T>>,
    notify_rx: tokio::sync::Notify,
    notify_tx: tokio::sync::Notify,
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
struct QueueState<T> {
    items: VecDeque<T>,
    credit: u32,
    sender_finished: bool,
    closed: bool,
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
impl<T> NativeBoundedQueue<T> {
    /// Creates a bounded queue with `initial_credit` capped at `MAX_STREAM_CREDIT`.
    #[must_use]
    pub fn new(initial_credit: NonZeroU32) -> Arc<Self> {
        Arc::new(Self {
            state: parking_lot::Mutex::new(QueueState {
                items: VecDeque::new(),
                credit: initial_credit
                    .get()
                    .min(cordis_plugin_abi::v1::MAX_STREAM_CREDIT),
                sender_finished: false,
                closed: false,
            }),
            notify_rx: tokio::sync::Notify::new(),
            notify_tx: tokio::sync::Notify::new(),
        })
    }

    /// Marks the sender side as finished without discarding buffered items.
    /// Receivers drain all queued items before observing `Ok(None)` EOF.
    pub fn finish_sender(&self) {
        let mut st = self.state.lock();
        st.sender_finished = true;
        drop(st);
        self.notify_rx.notify_waiters();
        self.notify_tx.notify_waiters();
    }

    /// Closes the queue and wakes all waiting senders and receivers.
    pub fn close(&self) {
        let mut st = self.state.lock();
        st.closed = true;
        st.sender_finished = true;
        drop(st);
        self.notify_rx.notify_waiters();
        self.notify_tx.notify_waiters();
    }

    /// Grants additional producer credit.
    pub fn grant(&self, credit: NonZeroU32) -> PluginResult<()> {
        let mut st = self.state.lock();
        if st.closed || st.sender_finished {
            return Err(PluginError::with_status(
                AbiStatusCode::Cancelled,
                "stream is closed",
            ));
        }
        let next_credit = st
            .credit
            .checked_add(credit.get())
            .filter(|&c| c <= cordis_plugin_abi::v1::MAX_STREAM_CREDIT)
            .ok_or_else(|| {
                PluginError::with_status(
                    AbiStatusCode::QuotaExceeded,
                    "stream credit exceeds MAX_STREAM_CREDIT",
                )
            })?;
        st.credit = next_credit;
        drop(st);
        self.notify_tx.notify_waiters();
        Ok(())
    }

    /// Sends one item, awaiting credit if exhausted.
    pub async fn send(&self, item: T) -> PluginResult<()> {
        loop {
            let notified = self.notify_tx.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = self.state.lock();
                if st.closed {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Cancelled,
                        "stream receiver closed",
                    ));
                }
                if st.sender_finished {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Cancelled,
                        "stream sender finished",
                    ));
                }
                if st.credit > 0 {
                    st.credit = st.credit.checked_sub(1).expect("checked credit > 0");
                    st.items.push_back(item);
                    drop(st);
                    self.notify_rx.notify_one();
                    return Ok(());
                }
            }
            notified.await;
        }
    }

    /// Receives the next item, returning `Ok(None)` on clean EOF.
    pub async fn recv(&self) -> PluginResult<Option<T>> {
        loop {
            let notified = self.notify_rx.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            {
                let mut st = self.state.lock();
                if let Some(item) = st.items.pop_front() {
                    return Ok(Some(item));
                }
                if st.closed || st.sender_finished {
                    return Ok(None);
                }
            }
            notified.await;
        }
    }

    /// Anchors this queue to `ctx`'s Fiber generation via `effect_sync` + `Weak` + `DisarmEffectOnDrop`.
    pub fn anchor_to_context(queue: &Arc<Self>, ctx: &Context) -> PluginResult<DisarmEffectOnDrop>
    where
        T: Send + 'static,
    {
        let (guard, armed) = DisarmEffectOnDrop::new();
        let weak: Weak<Self> = Arc::downgrade(queue);
        if let Some(core_ctx) = ctx.core_context() {
            let reg = core_ctx
                .effect_sync(move || {
                    if armed.load(Ordering::Acquire)
                        && let Some(q) = weak.upgrade()
                    {
                        q.close();
                    }
                })
                .map_err(|e| PluginError::new(e.to_string()))?;
            guard.attach_registration(reg);
        } else {
            ctx.effect_sync(move || {
                if armed.load(Ordering::Acquire)
                    && let Some(q) = weak.upgrade()
                {
                    q.close();
                }
            })?;
        }
        Ok(guard)
    }
}

enum StreamTxBackend<T> {
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    Native {
        queue: Arc<NativeBoundedQueue<T>>,
        _anchor: Option<DisarmEffectOnDrop>,
    },
    #[cfg(not(target_arch = "wasm32"))]
    Stabby {
        host: cordis_plugin_abi::stabby_v1::AbiHostContext,
        tx_handle: u64,
        codec: WireCodec,
    },
    #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
    Wasm {
        resource: WasmStreamTxResource,
        codec: WireCodec,
    },
    _Phantom(PhantomData<T>),
}

/// Credit-flow-controlled stream sender.
pub struct CordisStreamTx<T> {
    backend: StreamTxBackend<T>,
}

impl<T> Drop for CordisStreamTx<T> {
    fn drop(&mut self) {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamTxBackend::Native { queue, .. } => {
                queue.finish_sender();
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamTxBackend::Stabby {
                host, tx_handle, ..
            } => {
                if !host.is_null() {
                    // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                    let vt = unsafe { &*host.vtable() };
                    let _ = (vt.stream_close)(host.host_data(), *tx_handle);
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamTxBackend::Wasm { resource, .. } => {
                let _ = resource.close();
            }
            StreamTxBackend::_Phantom(_) => {}
        }
    }
}

impl<T> CordisStreamTx<T> {
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub(crate) fn from_native(
        queue: Arc<NativeBoundedQueue<T>>,
        anchor: Option<DisarmEffectOnDrop>,
    ) -> Self {
        Self {
            backend: StreamTxBackend::Native {
                queue,
                _anchor: anchor,
            },
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn from_stabby(
        host: cordis_plugin_abi::stabby_v1::AbiHostContext,
        tx_handle: u64,
        codec: WireCodec,
    ) -> Self {
        Self {
            backend: StreamTxBackend::Stabby {
                host,
                tx_handle,
                codec,
            },
        }
    }

    #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
    pub(crate) fn from_wasm(resource: WasmStreamTxResource, codec: WireCodec) -> Self {
        Self {
            backend: StreamTxBackend::Wasm { resource, codec },
        }
    }

    /// Sends one item across the stream.
    pub async fn send(&self, item: T) -> PluginResult<()>
    where
        T: Send + 'static + Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
    {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamTxBackend::Native { queue, .. } => queue.send(item).await,
            #[cfg(not(target_arch = "wasm32"))]
            StreamTxBackend::Stabby {
                host,
                tx_handle,
                codec,
            } => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                let payload = encode_portable(*codec, &item)?;
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.stream_send)(host.host_data(), *tx_handle, *codec, payload).await {
                    AbiOutcome::Ok(()) => Ok(()),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host stream_send panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamTxBackend::Wasm { resource, codec } => {
                let payload = encode_portable(*codec, &item)?;
                resource.send(*codec, payload)
            }
            StreamTxBackend::_Phantom(_) => unreachable!(),
        }
    }

    /// Sends one item across the stream using a pure-`serde` codec (no `rkyv` bound).
    ///
    /// If the wire codec is `WireCodec::Rkyv`, falls back to `WireCodec::Postcard`.
    pub async fn send_serde(&self, item: T) -> PluginResult<()>
    where
        T: Send + 'static + Serialize,
    {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamTxBackend::Native { queue, .. } => queue.send(item).await,
            #[cfg(not(target_arch = "wasm32"))]
            StreamTxBackend::Stabby {
                host,
                tx_handle,
                codec,
            } => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                let wire_codec = if *codec == WireCodec::Rkyv {
                    WireCodec::Postcard
                } else {
                    *codec
                };
                let payload = crate::portable_codec::encode_serde_portable(wire_codec, &item)?;
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.stream_send)(host.host_data(), *tx_handle, wire_codec, payload).await {
                    AbiOutcome::Ok(()) => Ok(()),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host stream_send panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamTxBackend::Wasm { resource, codec } => {
                let wire_codec = if *codec == WireCodec::Rkyv {
                    WireCodec::Postcard
                } else {
                    *codec
                };
                let payload = crate::portable_codec::encode_serde_portable(wire_codec, &item)?;
                resource.send(wire_codec, payload)
            }
            StreamTxBackend::_Phantom(_) => unreachable!(),
        }
    }

    /// Closes this stream sender and propagates any transport error.
    pub fn close(mut self) -> PluginResult<()> {
        let backend = core::mem::replace(&mut self.backend, StreamTxBackend::_Phantom(PhantomData));
        match backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamTxBackend::Native { queue, .. } => {
                queue.close();
                Ok(())
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamTxBackend::Stabby {
                host, tx_handle, ..
            } => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.stream_close)(host.host_data(), tx_handle) {
                    AbiOutcome::Ok(()) => Ok(()),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host stream_close panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamTxBackend::Wasm { resource, .. } => resource.close(),
            StreamTxBackend::_Phantom(_) => unreachable!(),
        }
    }
}

enum StreamRxBackend<T> {
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    Native {
        queue: Arc<NativeBoundedQueue<T>>,
    },
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    StaticBridged {
        ctx: cordis_core::Context,
        rx_handle: u64,
        codec: WireCodec,
    },
    #[cfg(not(target_arch = "wasm32"))]
    Stabby {
        host: cordis_plugin_abi::stabby_v1::AbiHostContext,
        rx_handle: u64,
        codec: WireCodec,
    },
    #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
    Wasm {
        host: Option<WasmContextResource>,
        resource: WasmStreamRxResource,
    },
    _Phantom(PhantomData<T>),
}

/// Credit-flow-controlled stream receiver.
pub struct CordisStreamRx<T> {
    backend: StreamRxBackend<T>,
}

impl<T> Drop for CordisStreamRx<T> {
    fn drop(&mut self) {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::Native { queue } => {
                queue.close();
            }
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::StaticBridged { ctx, rx_handle, .. } => {
                if let Ok(bridge) =
                    ctx.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    let _ = bridge.ops().stream_close(ctx, *rx_handle);
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                host, rx_handle, ..
            } => {
                if !host.is_null() {
                    // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                    let vt = unsafe { &*host.vtable() };
                    let _ = (vt.stream_close)(host.host_data(), *rx_handle);
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamRxBackend::Wasm { resource, .. } => {
                let _ = resource.close();
            }
            StreamRxBackend::_Phantom(_) => {}
        }
    }
}

impl<T> CordisStreamRx<T> {
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub(crate) fn from_native(queue: Arc<NativeBoundedQueue<T>>) -> Self {
        Self {
            backend: StreamRxBackend::Native { queue },
        }
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) fn from_stabby(
        host: cordis_plugin_abi::stabby_v1::AbiHostContext,
        rx_handle: u64,
        codec: WireCodec,
    ) -> Self {
        Self {
            backend: StreamRxBackend::Stabby {
                host,
                rx_handle,
                codec,
            },
        }
    }

    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    pub(crate) fn from_static_bridged(
        ctx: cordis_core::Context,
        rx_handle: u64,
        codec: WireCodec,
    ) -> Self {
        Self {
            backend: StreamRxBackend::StaticBridged {
                ctx,
                rx_handle,
                codec,
            },
        }
    }

    #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
    pub(crate) fn from_wasm_with_host(
        host: WasmContextResource,
        resource: WasmStreamRxResource,
    ) -> Self {
        Self {
            backend: StreamRxBackend::Wasm {
                host: Some(host),
                resource,
            },
        }
    }

    /// Receives the next item (`Ok(None)` = clean EOF).
    pub async fn recv(&self) -> PluginResult<Option<T>>
    where
        T: Send + 'static + for<'de> Deserialize<'de> + Archive,
        T::Archived: for<'a> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
            > + rkyv::Deserialize<T, rkyv::api::high::HighDeserializer<rkyv::rancor::Error>>,
    {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::Native { queue } => queue.recv().await,
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::StaticBridged { ctx, rx_handle, .. } => {
                let bridge = ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| {
                        PluginError::with_status(AbiStatusCode::Unavailable, e.to_string())
                    })?;
                match bridge.ops().stream_recv(ctx, *rx_handle).await {
                    AbiOutcome::Ok(opt) => {
                        match Option::<cordis_plugin_abi::stabby_v1::AbiEnvelope>::from(opt) {
                            Some(env) => {
                                let val: T = decode_portable(env.codec, &env.payload)?;
                                Ok(Some(val))
                            }
                            None => Ok(None),
                        }
                    }
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host stream_recv panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                host, rx_handle, ..
            } => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.stream_recv)(host.host_data(), *rx_handle).await {
                    AbiOutcome::Ok(opt) => {
                        match Option::<cordis_plugin_abi::stabby_v1::AbiEnvelope>::from(opt) {
                            Some(env) => {
                                let val: T = decode_portable(env.codec, &env.payload)?;
                                Ok(Some(val))
                            }
                            None => Ok(None),
                        }
                    }
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host stream_recv panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamRxBackend::Wasm { resource, .. } => match resource.recv()? {
                Some((codec, payload)) => {
                    let val: T = decode_portable(codec, &payload)?;
                    Ok(Some(val))
                }
                None => Ok(None),
            },
            StreamRxBackend::_Phantom(_) => unreachable!(),
        }
    }

    /// Receives the next item using a pure-`serde` codec (no `rkyv` bound).
    pub async fn recv_serde(&self) -> PluginResult<Option<T>>
    where
        T: Send + 'static + serde::de::DeserializeOwned,
    {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::Native { queue } => queue.recv().await,
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::StaticBridged { ctx, rx_handle, .. } => {
                let bridge = ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| {
                        PluginError::with_status(AbiStatusCode::Unavailable, e.to_string())
                    })?;
                match bridge.ops().stream_recv(ctx, *rx_handle).await {
                    AbiOutcome::Ok(opt) => {
                        match Option::<cordis_plugin_abi::stabby_v1::AbiEnvelope>::from(opt) {
                            Some(env) => {
                                let val: T = crate::portable_codec::decode_serde_portable(
                                    env.codec,
                                    env.payload.as_slice(),
                                )?;
                                Ok(Some(val))
                            }
                            None => Ok(None),
                        }
                    }
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host stream_recv panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                host, rx_handle, ..
            } => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.stream_recv)(host.host_data(), *rx_handle).await {
                    AbiOutcome::Ok(opt) => {
                        match Option::<cordis_plugin_abi::stabby_v1::AbiEnvelope>::from(opt) {
                            Some(env) => {
                                let val: T = crate::portable_codec::decode_serde_portable(
                                    env.codec,
                                    env.payload.as_slice(),
                                )?;
                                Ok(Some(val))
                            }
                            None => Ok(None),
                        }
                    }
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host stream_recv panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamRxBackend::Wasm { resource, .. } => match resource.recv()? {
                Some((codec, payload)) => {
                    let val: T =
                        crate::portable_codec::decode_serde_portable(codec, payload.as_slice())?;
                    Ok(Some(val))
                }
                None => Ok(None),
            },
            StreamRxBackend::_Phantom(_) => unreachable!(),
        }
    }

    /// Receives the next `rkyv`-encoded item as a zero-copy [`ArchivedView<T>`]
    /// without allocating or deserializing `T` (`Ok(None)` = clean EOF).
    ///
    /// On Stabby and Wasm backends this validates the incoming 16-byte aligned
    /// [`cordis_plugin_abi::bytes::AbiBytes`] slab in place. On `host-static` native streams, the native
    /// item is archived directly into an [`cordis_plugin_abi::bytes::AbiBytesWriter`] slab.
    pub async fn recv_archived(&self) -> PluginResult<Option<ArchivedView<T>>>
    where
        T: Send
            + 'static
            + Serialize
            + Archive
            + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
        T::Archived: rkyv::Portable
            + for<'a> rkyv::bytecheck::CheckBytes<
                rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
            >,
    {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::Native { queue } => match queue.recv().await? {
                Some(val) => {
                    let bytes = encode_portable(WireCodec::Rkyv, &val)?;
                    Ok(Some(decode_archived::<T>(WireCodec::Rkyv, &bytes)?))
                }
                None => Ok(None),
            },
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::StaticBridged { ctx, rx_handle, .. } => {
                let bridge = ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| {
                        PluginError::with_status(AbiStatusCode::Unavailable, e.to_string())
                    })?;
                match bridge.ops().stream_recv(ctx, *rx_handle).await {
                    AbiOutcome::Ok(opt) => {
                        match Option::<cordis_plugin_abi::stabby_v1::AbiEnvelope>::from(opt) {
                            Some(env) => Ok(Some(decode_archived::<T>(env.codec, &env.payload)?)),
                            None => Ok(None),
                        }
                    }
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host stream_recv panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                host, rx_handle, ..
            } => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.stream_recv)(host.host_data(), *rx_handle).await {
                    AbiOutcome::Ok(opt) => {
                        match Option::<cordis_plugin_abi::stabby_v1::AbiEnvelope>::from(opt) {
                            Some(env) => Ok(Some(decode_archived::<T>(env.codec, &env.payload)?)),
                            None => Ok(None),
                        }
                    }
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host stream_recv panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamRxBackend::Wasm { resource, .. } => match resource.recv()? {
                Some((codec, payload)) => Ok(Some(decode_archived::<T>(codec, &payload)?)),
                None => Ok(None),
            },
            StreamRxBackend::_Phantom(_) => unreachable!(),
        }
    }

    /// Grants additional producer credit (`NonZeroU32`).
    pub fn grant(&self, credit: NonZeroU32) -> PluginResult<()> {
        match &self.backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::Native { queue } => queue.grant(credit),
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::StaticBridged { ctx, rx_handle, .. } => {
                let bridge = ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| {
                        PluginError::with_status(AbiStatusCode::Unavailable, e.to_string())
                    })?;
                bridge
                    .ops()
                    .stream_grant(ctx, *rx_handle, credit.get())
                    .map_err(PluginError::from)
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                host, rx_handle, ..
            } => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.stream_grant)(host.host_data(), *rx_handle, credit.get()) {
                    AbiOutcome::Ok(()) => Ok(()),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host stream_grant panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamRxBackend::Wasm { resource, .. } => resource.grant(credit.get()),
            StreamRxBackend::_Phantom(_) => unreachable!(),
        }
    }

    /// Closes this stream receiver and genuinely propagates any host/transport error.
    pub fn close(mut self) -> PluginResult<()> {
        let backend = core::mem::replace(&mut self.backend, StreamRxBackend::_Phantom(PhantomData));
        match backend {
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::Native { queue } => {
                queue.close();
                Ok(())
            }
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::StaticBridged { ctx, rx_handle, .. } => {
                let bridge = ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| {
                        PluginError::with_status(AbiStatusCode::Unavailable, e.to_string())
                    })?;
                bridge
                    .ops()
                    .stream_close(&ctx, rx_handle)
                    .map_err(PluginError::from)
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                host, rx_handle, ..
            } => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.stream_close)(host.host_data(), rx_handle) {
                    AbiOutcome::Ok(()) => Ok(()),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host stream_close panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamRxBackend::Wasm { resource, .. } => resource.close(),
            StreamRxBackend::_Phantom(_) => unreachable!(),
        }
    }
    /// Converts this stream receiver into a transferable [`AbiStreamRxHandle`]
    /// paired with a [`StreamRxTransferGuard`] that closes the handle on drop
    /// unless [`StreamRxTransferGuard::commit`] is called after wire encoding succeeds.
    pub(crate) fn into_abi_guarded_with_ctx(
        mut self,
        ctx: Option<&Context>,
        preferred_codec: WireCodec,
    ) -> PluginResult<(AbiStreamRxHandle, StreamRxTransferGuard)>
    where
        T: Send + 'static + Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
    {
        let backend = core::mem::replace(&mut self.backend, StreamRxBackend::_Phantom(PhantomData));
        match backend {
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                host,
                rx_handle,
                codec,
            } => {
                if host.is_null() {
                    self.backend = StreamRxBackend::Stabby {
                        host,
                        rx_handle,
                        codec,
                    };
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.stream_prepare_export_rx)(host.host_data(), rx_handle) {
                    AbiOutcome::Ok(token) => Ok((
                        AbiStreamRxHandle::with_token(rx_handle, token, codec),
                        StreamRxTransferGuard {
                            inner: StreamRxTransferRollback::StabbyExported {
                                host,
                                rx_handle,
                                transfer_token: token,
                            },
                        },
                    )),
                    AbiOutcome::Err(e) if e.status == AbiStatusCode::Unavailable => Ok((
                        AbiStreamRxHandle::new(rx_handle, codec),
                        StreamRxTransferGuard {
                            inner: StreamRxTransferRollback::Stabby { host, rx_handle },
                        },
                    )),
                    AbiOutcome::Err(e) => {
                        self.backend = StreamRxBackend::Stabby {
                            host,
                            rx_handle,
                            codec,
                        };
                        Err(PluginError::from(e))
                    }
                    AbiOutcome::Panicked(diag) => {
                        self.backend = StreamRxBackend::Stabby {
                            host,
                            rx_handle,
                            codec,
                        };
                        Err(PluginError::new(format!(
                            "host stream_prepare_export_rx panicked: {}",
                            diag.as_str()
                        )))
                    }
                }
            }
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::StaticBridged {
                ctx: core_ctx,
                rx_handle,
                codec,
            } => {
                if let Ok(bridge) =
                    core_ctx.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    match bridge.ops().stream_prepare_export_rx(&core_ctx, rx_handle) {
                        Ok(token) => {
                            return Ok((
                                AbiStreamRxHandle::with_token(rx_handle, token, codec),
                                StreamRxTransferGuard {
                                    inner: StreamRxTransferRollback::StaticBridgedExported {
                                        core_ctx,
                                        rx_handle,
                                        transfer_token: token,
                                    },
                                },
                            ));
                        }
                        Err(e) if e.status == AbiStatusCode::Unavailable => {}
                        Err(e) => {
                            self.backend = StreamRxBackend::StaticBridged {
                                ctx: core_ctx,
                                rx_handle,
                                codec,
                            };
                            return Err(PluginError::from(e));
                        }
                    }
                }
                Ok((
                    AbiStreamRxHandle::new(rx_handle, codec),
                    StreamRxTransferGuard {
                        inner: StreamRxTransferRollback::StaticBridged {
                            core_ctx,
                            rx_handle,
                        },
                    },
                ))
            }
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::Native { queue } => {
                let Some(core_ctx) = ctx.and_then(Context::core_context) else {
                    self.backend = StreamRxBackend::Native { queue };
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "cannot bridge native CordisStreamRx without an active static Context",
                    ));
                };
                let bridge = match core_ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    Ok(b) => b,
                    Err(e) => {
                        self.backend = StreamRxBackend::Native { queue };
                        return Err(PluginError::with_status(
                            AbiStatusCode::Unavailable,
                            e.to_string(),
                        ));
                    }
                };
                struct NativeQueueWireRx<Item> {
                    queue: Arc<NativeBoundedQueue<Item>>,
                }
                impl<Item> cordis_plugin_abi::core_bridge::WireStreamRxOps for NativeQueueWireRx<Item>
                where
                    Item: Send
                        + 'static
                        + Serialize
                        + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
                {
                    fn recv_wire(
                        &self,
                        codec: WireCodec,
                    ) -> cordis_plugin_abi::future::AbiFuture<
                        cordis_plugin_abi::stabby_v1::stabby::option::Option<
                            cordis_plugin_abi::stabby_v1::AbiEnvelope,
                        >,
                    > {
                        let queue = Arc::clone(&self.queue);
                        cordis_plugin_abi::future::AbiFuture::new(async move {
                            match queue.recv().await {
                                Ok(Some(val)) => match encode_portable(codec, &val) {
                                    Ok(bytes) => AbiOutcome::Ok(
                                        cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(
                                            cordis_plugin_abi::stabby_v1::AbiEnvelope::new(
                                                codec, bytes,
                                            ),
                                        ),
                                    ),
                                    Err(e) => AbiOutcome::Err(e.to_abi_error()),
                                },
                                Ok(None) => AbiOutcome::Ok(
                                    cordis_plugin_abi::stabby_v1::stabby::option::Option::None(),
                                ),
                                Err(e) => AbiOutcome::Err(e.to_abi_error()),
                            }
                        })
                    }

                    fn grant(&self, credit: u32) -> Result<(), cordis_plugin_abi::v1::AbiError> {
                        let nz = NonZeroU32::new(credit).ok_or_else(|| {
                            cordis_plugin_abi::v1::AbiError::invalid_arg("credit must be > 0")
                        })?;
                        self.queue.grant(nz).map_err(|e| e.to_abi_error())
                    }

                    fn close(&self) -> Result<(), cordis_plugin_abi::v1::AbiError> {
                        self.queue.close();
                        Ok(())
                    }
                }
                let rx_handle = match bridge.ops().register_native_stream_rx(
                    core_ctx,
                    Arc::new(NativeQueueWireRx {
                        queue: Arc::clone(&queue),
                    }),
                    preferred_codec,
                ) {
                    Ok(h) => h,
                    Err(e) => {
                        self.backend = StreamRxBackend::Native { queue };
                        return Err(PluginError::from(e));
                    }
                };
                match bridge.ops().stream_prepare_export_rx(core_ctx, rx_handle) {
                    Ok(token) => Ok((
                        AbiStreamRxHandle::with_token(rx_handle, token, preferred_codec),
                        StreamRxTransferGuard {
                            inner: StreamRxTransferRollback::StaticBridgedExported {
                                core_ctx: core_ctx.clone(),
                                rx_handle,
                                transfer_token: token,
                            },
                        },
                    )),
                    Err(e) if e.status == AbiStatusCode::Unavailable => Ok((
                        AbiStreamRxHandle::new(rx_handle, preferred_codec),
                        StreamRxTransferGuard {
                            inner: StreamRxTransferRollback::StaticBridged {
                                core_ctx: core_ctx.clone(),
                                rx_handle,
                            },
                        },
                    )),
                    Err(e) => {
                        let _ = bridge.ops().stream_close(core_ctx, rx_handle);
                        Err(PluginError::from(e))
                    }
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamRxBackend::Wasm { host, resource } => {
                let resolved_host =
                    host.or_else(|| ctx.and_then(Context::wasm_context_resource).cloned());
                let (rx_handle, transfer_token) = match resource.export() {
                    Ok(pair) => pair,
                    Err(err) => {
                        self.backend = StreamRxBackend::Wasm {
                            host: resolved_host,
                            resource,
                        };
                        return Err(err);
                    }
                };
                Ok((
                    AbiStreamRxHandle::with_token(rx_handle, transfer_token, preferred_codec),
                    StreamRxTransferGuard {
                        inner: StreamRxTransferRollback::WasmExported {
                            host: resolved_host,
                            rx_handle,
                            transfer_token,
                        },
                    },
                ))
            }
            other => {
                self.backend = other;
                let _ = (ctx, preferred_codec);
                Err(PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    "cannot convert this CordisStreamRx backend to AbiStreamRxHandle",
                ))
            }
        }
    }

    /// Converts this stream receiver into a transferable [`AbiStreamRxHandle`],
    /// automatically registering a `host-static` native queue with
    /// `NativeBridgeService` when `ctx` is a static host [`Context`].
    pub fn into_abi_with_ctx(
        self,
        ctx: Option<&Context>,
        preferred_codec: WireCodec,
    ) -> PluginResult<AbiStreamRxHandle>
    where
        T: Send + 'static + Serialize + for<'a> rkyv::Serialize<PortableRkyvSerializer<'a>>,
    {
        let (handle, guard) = self.into_abi_guarded_with_ctx(ctx, preferred_codec)?;
        guard.commit();
        Ok(handle)
    }

    /// Converts this stream receiver into a guarded transferable
    /// [`AbiStreamRxHandle`] using a pure-`serde` codec (zero `rkyv` bound).
    pub(crate) fn into_abi_guarded_with_ctx_serde(
        mut self,
        ctx: Option<&Context>,
        preferred_codec: WireCodec,
    ) -> PluginResult<(AbiStreamRxHandle, StreamRxTransferGuard)>
    where
        T: Send + 'static + Serialize,
    {
        let effective_codec = if preferred_codec == WireCodec::Rkyv {
            WireCodec::Postcard
        } else {
            preferred_codec
        };
        let backend = core::mem::replace(&mut self.backend, StreamRxBackend::_Phantom(PhantomData));
        match backend {
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                host, rx_handle, ..
            } => {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.stream_prepare_export_rx)(host.host_data(), rx_handle) {
                    AbiOutcome::Ok(token) => Ok((
                        AbiStreamRxHandle::with_token(rx_handle, token, effective_codec),
                        StreamRxTransferGuard {
                            inner: StreamRxTransferRollback::StabbyExported {
                                host,
                                rx_handle,
                                transfer_token: token,
                            },
                        },
                    )),
                    AbiOutcome::Err(e) if e.status == AbiStatusCode::Unavailable => Ok((
                        AbiStreamRxHandle::new(rx_handle, effective_codec),
                        StreamRxTransferGuard {
                            inner: StreamRxTransferRollback::Stabby { host, rx_handle },
                        },
                    )),
                    AbiOutcome::Err(e) => Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => Err(PluginError::new(format!(
                        "host stream_prepare_export_rx panicked: {}",
                        diag.as_str()
                    ))),
                }
            }
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::StaticBridged {
                ctx: core_ctx,
                rx_handle,
                ..
            } => {
                let bridge = core_ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| {
                        PluginError::with_status(AbiStatusCode::Unavailable, e.to_string())
                    })?;
                match bridge.ops().stream_prepare_export_rx(&core_ctx, rx_handle) {
                    Ok(token) => Ok((
                        AbiStreamRxHandle::with_token(rx_handle, token, effective_codec),
                        StreamRxTransferGuard {
                            inner: StreamRxTransferRollback::StaticBridgedExported {
                                core_ctx,
                                rx_handle,
                                transfer_token: token,
                            },
                        },
                    )),
                    Err(e) if e.status == AbiStatusCode::Unavailable => Ok((
                        AbiStreamRxHandle::new(rx_handle, effective_codec),
                        StreamRxTransferGuard {
                            inner: StreamRxTransferRollback::StaticBridged {
                                core_ctx,
                                rx_handle,
                            },
                        },
                    )),
                    Err(e) => Err(PluginError::from(e)),
                }
            }
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::Native { queue } => {
                let Some(core_ctx) = ctx.and_then(Context::core_context) else {
                    self.backend = StreamRxBackend::Native { queue };
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "cannot bridge native CordisStreamRx without an active static Context",
                    ));
                };
                let bridge = match core_ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    Ok(b) => b,
                    Err(e) => {
                        self.backend = StreamRxBackend::Native { queue };
                        return Err(PluginError::with_status(
                            AbiStatusCode::Unavailable,
                            e.to_string(),
                        ));
                    }
                };
                struct NativeQueueSerdeWireRx<Item> {
                    queue: Arc<NativeBoundedQueue<Item>>,
                }
                impl<Item> cordis_plugin_abi::core_bridge::WireStreamRxOps for NativeQueueSerdeWireRx<Item>
                where
                    Item: Send + 'static + Serialize,
                {
                    fn recv_wire(
                        &self,
                        codec: WireCodec,
                    ) -> cordis_plugin_abi::future::AbiFuture<
                        cordis_plugin_abi::stabby_v1::stabby::option::Option<
                            cordis_plugin_abi::stabby_v1::AbiEnvelope,
                        >,
                    > {
                        let wire_codec = if codec == WireCodec::Rkyv {
                            WireCodec::Postcard
                        } else {
                            codec
                        };
                        let queue = Arc::clone(&self.queue);
                        cordis_plugin_abi::future::AbiFuture::new(async move {
                            match queue.recv().await {
                                Ok(Some(val)) => match crate::portable_codec::encode_serde_portable(
                                    wire_codec, &val,
                                ) {
                                    Ok(bytes) => AbiOutcome::Ok(
                                        cordis_plugin_abi::stabby_v1::stabby::option::Option::Some(
                                            cordis_plugin_abi::stabby_v1::AbiEnvelope::new(
                                                wire_codec, bytes,
                                            ),
                                        ),
                                    ),
                                    Err(e) => AbiOutcome::Err(e.to_abi_error()),
                                },
                                Ok(None) => AbiOutcome::Ok(
                                    cordis_plugin_abi::stabby_v1::stabby::option::Option::None(),
                                ),
                                Err(e) => AbiOutcome::Err(e.to_abi_error()),
                            }
                        })
                    }

                    fn grant(&self, credit: u32) -> Result<(), cordis_plugin_abi::v1::AbiError> {
                        let nz = NonZeroU32::new(credit).ok_or_else(|| {
                            cordis_plugin_abi::v1::AbiError::invalid_arg("credit must be > 0")
                        })?;
                        self.queue.grant(nz).map_err(|e| e.to_abi_error())
                    }

                    fn close(&self) -> Result<(), cordis_plugin_abi::v1::AbiError> {
                        self.queue.close();
                        Ok(())
                    }
                }
                let rx_handle = match bridge.ops().register_native_stream_rx(
                    core_ctx,
                    Arc::new(NativeQueueSerdeWireRx {
                        queue: Arc::clone(&queue),
                    }),
                    effective_codec,
                ) {
                    Ok(h) => h,
                    Err(e) => {
                        self.backend = StreamRxBackend::Native { queue };
                        return Err(PluginError::from(e));
                    }
                };
                match bridge.ops().stream_prepare_export_rx(core_ctx, rx_handle) {
                    Ok(token) => Ok((
                        AbiStreamRxHandle::with_token(rx_handle, token, effective_codec),
                        StreamRxTransferGuard {
                            inner: StreamRxTransferRollback::StaticBridgedExported {
                                core_ctx: core_ctx.clone(),
                                rx_handle,
                                transfer_token: token,
                            },
                        },
                    )),
                    Err(e) if e.status == AbiStatusCode::Unavailable => Ok((
                        AbiStreamRxHandle::new(rx_handle, effective_codec),
                        StreamRxTransferGuard {
                            inner: StreamRxTransferRollback::StaticBridged {
                                core_ctx: core_ctx.clone(),
                                rx_handle,
                            },
                        },
                    )),
                    Err(e) => {
                        let _ = bridge.ops().stream_close(core_ctx, rx_handle);
                        Err(PluginError::from(e))
                    }
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamRxBackend::Wasm { host, resource } => {
                let resolved_host =
                    host.or_else(|| ctx.and_then(Context::wasm_context_resource).cloned());
                let (rx_handle, transfer_token) = match resource.export() {
                    Ok(pair) => pair,
                    Err(err) => {
                        self.backend = StreamRxBackend::Wasm {
                            host: resolved_host,
                            resource,
                        };
                        return Err(err);
                    }
                };
                Ok((
                    AbiStreamRxHandle::with_token(rx_handle, transfer_token, effective_codec),
                    StreamRxTransferGuard {
                        inner: StreamRxTransferRollback::WasmExported {
                            host: resolved_host,
                            rx_handle,
                            transfer_token,
                        },
                    },
                ))
            }
            other => {
                self.backend = other;
                let _ = (ctx, effective_codec);
                Err(PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    "cannot convert this CordisStreamRx backend to AbiStreamRxHandle",
                ))
            }
        }
    }

    /// Converts this stream receiver into a transferable [`AbiStreamRxHandle`]
    /// using a pure-`serde` codec (zero `rkyv` bound).
    pub fn into_abi_with_ctx_serde(
        self,
        ctx: Option<&Context>,
        preferred_codec: WireCodec,
    ) -> PluginResult<AbiStreamRxHandle>
    where
        T: Send + 'static + Serialize,
    {
        let (handle, guard) = self.into_abi_guarded_with_ctx_serde(ctx, preferred_codec)?;
        guard.commit();
        Ok(handle)
    }
}

enum StreamRxTransferRollback {
    Committed,
    #[cfg(not(target_arch = "wasm32"))]
    Stabby {
        host: cordis_plugin_abi::stabby_v1::AbiHostContext,
        rx_handle: u64,
    },
    #[cfg(not(target_arch = "wasm32"))]
    StabbyExported {
        host: cordis_plugin_abi::stabby_v1::AbiHostContext,
        rx_handle: u64,
        transfer_token: u64,
    },
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    StaticBridged {
        core_ctx: cordis_core::Context,
        rx_handle: u64,
    },
    #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
    StaticBridgedExported {
        core_ctx: cordis_core::Context,
        rx_handle: u64,
        transfer_token: u64,
    },
    #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
    WasmExported {
        host: Option<WasmContextResource>,
        rx_handle: u64,
        transfer_token: u64,
    },
}

/// RAII rollback guard for transferred [`AbiStreamRxHandle`] values.
///
/// Closes the underlying stream receiver handle on drop unless [`Self::commit`]
/// is called once wire serialization succeeds.
pub(crate) struct StreamRxTransferGuard {
    inner: StreamRxTransferRollback,
}

impl StreamRxTransferGuard {
    pub(crate) fn commit(mut self) {
        self.inner = StreamRxTransferRollback::Committed;
    }
}

impl Drop for StreamRxTransferGuard {
    fn drop(&mut self) {
        let prev = core::mem::replace(&mut self.inner, StreamRxTransferRollback::Committed);
        match prev {
            StreamRxTransferRollback::Committed => {}
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxTransferRollback::Stabby { host, rx_handle } => {
                if !host.is_null() {
                    // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                    let vt = unsafe { &*host.vtable() };
                    let _ = (vt.stream_close)(host.host_data(), rx_handle);
                }
            }
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxTransferRollback::StabbyExported {
                host,
                rx_handle,
                transfer_token,
            } => {
                if !host.is_null() {
                    // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                    let vt = unsafe { &*host.vtable() };
                    let _ =
                        (vt.stream_close_if_unclaimed)(host.host_data(), rx_handle, transfer_token);
                }
            }
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxTransferRollback::StaticBridged {
                core_ctx,
                rx_handle,
            } => {
                if let Ok(bridge) =
                    core_ctx.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    let _ = bridge.ops().stream_close(&core_ctx, rx_handle);
                }
            }
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxTransferRollback::StaticBridgedExported {
                core_ctx,
                rx_handle,
                transfer_token,
            } => {
                if let Ok(bridge) =
                    core_ctx.try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                {
                    let _ = bridge.ops().stream_close_if_unclaimed(
                        &core_ctx,
                        rx_handle,
                        transfer_token,
                    );
                }
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamRxTransferRollback::WasmExported {
                host: Some(host),
                rx_handle,
                transfer_token,
            } => {
                let _ = host.ops().rollback_stream_rx(rx_handle, transfer_token);
            }
            #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
            StreamRxTransferRollback::WasmExported { host: None, .. } => {}
        }
    }
}

impl<T: 'static> CordisFfiTransfer for CordisStreamRx<T> {
    type Abi = AbiStreamRxHandle;
    const ABI_LAYOUT_TAG: &'static str = "CordisStreamRx:AbiStreamRxHandle";

    fn into_abi(mut self) -> PluginResult<Self::Abi> {
        let backend = core::mem::replace(&mut self.backend, StreamRxBackend::_Phantom(PhantomData));
        match backend {
            #[cfg(not(target_arch = "wasm32"))]
            StreamRxBackend::Stabby {
                rx_handle, codec, ..
            } => Ok(AbiStreamRxHandle::new(rx_handle, codec)),
            #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
            StreamRxBackend::StaticBridged {
                rx_handle, codec, ..
            } => Ok(AbiStreamRxHandle::new(rx_handle, codec)),
            other => {
                // Restore non-bridged backend so `Drop` still closes it cleanly.
                self.backend = other;
                Err(PluginError::with_status(
                    AbiStatusCode::InvalidArg,
                    "cannot convert local Native/Wasm CordisStreamRx directly to AbiStreamRxHandle without Context",
                ))
            }
        }
    }

    fn from_abi(abi: Self::Abi, ctx: &Context) -> PluginResult<Self> {
        let codec = abi.wire_codec()?;
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(host) = ctx.stabby_host_context() {
            if abi.transfer_token != 0 {
                if host.is_null() {
                    return Err(PluginError::with_status(
                        AbiStatusCode::Unavailable,
                        "null AbiHostContext",
                    ));
                }
                // SAFETY: Non-null `host.vtable()` points to a valid `'static` `AbiHostVtable`.
                let vt = unsafe { &*host.vtable() };
                match (vt.stream_claim_rx)(host.host_data(), abi.rx_handle, abi.transfer_token) {
                    AbiOutcome::Ok(()) => {}
                    AbiOutcome::Err(e) => return Err(PluginError::from(e)),
                    AbiOutcome::Panicked(diag) => {
                        return Err(PluginError::new(format!(
                            "host stream_claim_rx panicked: {}",
                            diag.as_str()
                        )));
                    }
                }
            }
            return Ok(Self::from_stabby(host.clone(), abi.rx_handle, codec));
        }
        #[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
        if let Some(core_ctx) = ctx.core_context() {
            if abi.transfer_token != 0 {
                let bridge = core_ctx
                    .try_service::<cordis_plugin_abi::core_bridge::NativeBridgeService>()
                    .map_err(|e| {
                        PluginError::with_status(AbiStatusCode::Unavailable, e.to_string())
                    })?;
                bridge
                    .ops()
                    .stream_claim_rx(core_ctx, abi.rx_handle, abi.transfer_token)
                    .map_err(PluginError::from)?;
            }
            return Ok(Self::from_static_bridged(
                core_ctx.clone(),
                abi.rx_handle,
                codec,
            ));
        }
        #[cfg(any(target_arch = "wasm32", feature = "wasm-guest-sim"))]
        if let Some(resource) = ctx.wasm_context_resource() {
            let rx_res = resource
                .ops()
                .attach_stream_rx(abi.rx_handle, abi.transfer_token)?;
            return Ok(Self::from_wasm_with_host(resource.clone(), rx_res));
        }
        let _ = (ctx, codec);
        Err(PluginError::with_status(
            AbiStatusCode::Unavailable,
            "cannot materialize AbiStreamRxHandle without an active Stabby, static, or Wasm host context",
        ))
    }
}

#[cfg(test)]
mod tests;
