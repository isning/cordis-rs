//! Experimental same-turn driving for core-owned Event dispatch futures.
//!
//! A session owns the ordinary dispatch future. Listener selection, ordering,
//! once claims, waterfall continuation and observation therefore remain in the
//! existing Event implementation rather than being mirrored by an executor.

use std::future::Future;
use std::pin::Pin;
use std::task::{Context as TaskContext, Poll};

/// A one-shot session that drives one existing Event dispatch future during a
/// synchronous guest turn.
pub struct SyncDispatchSession<F: Future> {
    future: Pin<Box<F>>,
    completed: bool,
}

/// Why a synchronous dispatch drive did not produce a value.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum SyncDispatchError {
    /// Guest work suspended; an exact synchronous profile must not substitute
    /// an implicit Promise, worker thread or blocking wait.
    #[error("synchronous dispatch suspended")]
    Pending,
    /// The one-shot session was driven after its result was consumed.
    #[error("synchronous dispatch session already completed")]
    Completed,
}

impl<F: Future> SyncDispatchSession<F> {
    /// Own one Event dispatch future and its core-owned cursor.
    pub fn new(future: F) -> Self {
        Self {
            future: Box::pin(future),
            completed: false,
        }
    }

    /// Poll the ordinary core dispatch once in the current guest turn.
    ///
    /// `Pending` is a profile refusal. The caller may explicitly drive the
    /// same session again after the awaited operation makes progress.
    pub fn drive(&mut self) -> Result<F::Output, SyncDispatchError> {
        if self.completed {
            return Err(SyncDispatchError::Completed);
        }
        // Latch completed before polling so a caught unwind never leaves the
        // session able to re-poll a panicked future.
        self.completed = true;
        let waker = futures::task::noop_waker();
        let mut context = TaskContext::from_waker(&waker);
        match self.future.as_mut().poll(&mut context) {
            Poll::Ready(output) => Ok(output),
            Poll::Pending => {
                self.completed = false;
                Err(SyncDispatchError::Pending)
            }
        }
    }
}
