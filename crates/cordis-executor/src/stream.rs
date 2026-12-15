//! Phased typed streams (`CordisStreamTx<T>` / `CordisStreamRx<T>`) for Static
//! and Stabby plugins, wrapping `cordis-core::capability::stream` with per-plugin
//! `max_concurrent_streams` and `max_frame_bytes` caps.

use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use cordis_core::__internal::{
    PortableCapabilityEndpoint, PortableCapabilityError, PortableCapabilityOwned,
    PortableCapabilityRef, PortableStreamReceiver, PortableStreamSender,
};
use cordis_core::service::{PortableContract, PortableValueNode, ValuePacket};
use serde::Serialize;
use serde::de::DeserializeOwned;
use thiserror::Error;

use crate::ForeignContext;

/// Per-plugin resource caps governing phased Static + Stabby streams.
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

/// Errors returned by [`CordisStreamHub`], [`CordisStreamTx`], and [`CordisStreamRx`].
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
    /// The underlying stream frame did not carry a byte payload.
    #[error("stream frame did not contain a byte payload")]
    MalformedFrame,
}

struct StreamSlotPermit {
    active_streams: Arc<AtomicUsize>,
}

impl Drop for StreamSlotPermit {
    fn drop(&mut self) {
        self.active_streams.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Per-plugin stream hub backed by `cordis-core::capability::stream`, enforcing
/// `max_concurrent_streams` and `max_frame_bytes` for Static and Stabby plugins.
pub struct CordisStreamHub {
    _capability: PortableCapabilityOwned,
    cap_ref: PortableCapabilityRef,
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
        let contract = PortableContract::new(
            "cordis.stream",
            "stream-v1",
            "channel",
            "1.0.0",
            [0x53; 32],
        )
        .expect("static stream contract must be valid");
        let capability = context.issue_portable_capability(
            contract,
            Arc::new(|packet| Box::pin(async move { Ok(packet) })) as Arc<dyn PortableCapabilityEndpoint>,
        )?;
        let cap_ref = context.borrow_portable_capability(&capability)?;
        Ok(Self {
            _capability: capability,
            cap_ref,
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

    /// Open a typed bidirectional-credit stream pair `(CordisStreamTx<T>, CordisStreamRx<T>)`
    /// using the hub's default `initial_credit`.
    pub fn open_stream<T>(&self) -> Result<(CordisStreamTx<T>, CordisStreamRx<T>), CordisStreamError> {
        self.open_stream_with_credit(self.limits.initial_credit)
    }

    /// Open a typed stream pair with an explicit `initial_credit`.
    pub fn open_stream_with_credit<T>(
        &self,
        initial_credit: usize,
    ) -> Result<(CordisStreamTx<T>, CordisStreamRx<T>), CordisStreamError> {
        // Atomically claim a stream slot under `max_concurrent_streams`.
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
                Ok(_) => break,
                Err(observed) => current = observed,
            }
        }
        let permit = Arc::new(StreamSlotPermit {
            active_streams: Arc::clone(&self.active_streams),
        });
        let (tx, rx) = self.cap_ref.open_stream(initial_credit)?;
        Ok((
            CordisStreamTx {
                inner: tx,
                max_frame_bytes: self.limits.max_frame_bytes,
                _permit: Arc::clone(&permit),
                _marker: PhantomData,
            },
            CordisStreamRx {
                inner: rx,
                max_frame_bytes: self.limits.max_frame_bytes,
                _permit: permit,
                _marker: PhantomData,
            },
        ))
    }
}

/// Typed stream sender wrapping `cordis-core::capability::PortableStreamSender`
/// and enforcing `max_frame_bytes` on every frame.
pub struct CordisStreamTx<T> {
    inner: PortableStreamSender,
    max_frame_bytes: usize,
    _permit: Arc<StreamSlotPermit>,
    _marker: PhantomData<fn(&T)>,
}

impl<T> CordisStreamTx<T> {
    /// Configured `max_frame_bytes` cap for this sender.
    pub const fn max_frame_bytes(&self) -> usize {
        self.max_frame_bytes
    }

    /// Send a raw byte frame, rejecting frames exceeding `max_frame_bytes`.
    pub async fn send_raw(&self, bytes: Vec<u8>) -> Result<(), CordisStreamError> {
        if bytes.len() > self.max_frame_bytes {
            return Err(CordisStreamError::FrameTooLarge {
                len: bytes.len(),
                limit: self.max_frame_bytes,
            });
        }
        self.inner
            .send(ValuePacket { root: 0, nodes: vec![PortableValueNode::Bytes(bytes)] })
            .await?;
        Ok(())
    }

    /// Encode `item` as CBOR and send it over the stream, enforcing `max_frame_bytes`.
    pub async fn send(&self, item: &T) -> Result<(), CordisStreamError>
    where
        T: Serialize,
    {
        let mut buf = Vec::new();
        ciborium::into_writer(item, &mut buf)
            .map_err(|err| CordisStreamError::Codec(err.to_string()))?;
        self.send_raw(buf).await
    }

    /// Gracefully close the sending half of the stream.
    pub fn finish(self) {
        drop(self);
    }

    /// Access the underlying `cordis-core` `PortableStreamSender`.
    pub fn as_core_sender(&self) -> &PortableStreamSender {
        &self.inner
    }
}

/// Typed stream receiver wrapping `cordis-core::capability::PortableStreamReceiver`
/// and enforcing `max_frame_bytes` on received frames.
pub struct CordisStreamRx<T> {
    inner: PortableStreamReceiver,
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
        self.inner.grant(credit)?;
        Ok(())
    }

    /// Receive the next raw byte frame, returning `Ok(None)` on clean EOF.
    pub async fn recv_raw(&mut self) -> Result<Option<Vec<u8>>, CordisStreamError> {
        let Some(packet) = self.inner.recv().await? else {
            return Ok(None);
        };
        let Some(PortableValueNode::Bytes(bytes)) = packet.nodes.into_iter().nth(packet.root as usize) else {
            return Err(CordisStreamError::MalformedFrame);
        };
        if bytes.len() > self.max_frame_bytes {
            return Err(CordisStreamError::FrameTooLarge {
                len: bytes.len(),
                limit: self.max_frame_bytes,
            });
        }
        Ok(Some(bytes))
    }

    /// Receive and CBOR-decode the next typed item, returning `Ok(None)` on clean EOF.
    pub async fn recv(&mut self) -> Result<Option<T>, CordisStreamError>
    where
        T: DeserializeOwned,
    {
        let Some(bytes) = self.recv_raw().await? else {
            return Ok(None);
        };
        let item = ciborium::from_reader(bytes.as_slice())
            .map_err(|err| CordisStreamError::Codec(err.to_string()))?;
        Ok(Some(item))
    }

    /// Close the receiving half of the stream.
    pub async fn close(&self) -> Result<(), CordisStreamError> {
        self.inner.close().await?;
        Ok(())
    }

    /// Access the underlying `cordis-core` `PortableStreamReceiver`.
    pub fn as_core_receiver(&self) -> &PortableStreamReceiver {
        &self.inner
    }
}
