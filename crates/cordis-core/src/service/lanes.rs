#[cfg(any(feature = "internal-api", feature = "experimental-foreign"))]
use super::*;

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
type PortableAdmissionResult = Result<
    (
        crate::effect::DisposableToken,
        Vec<crate::effect::DisposableToken>,
        Arc<dyn PortableServiceEndpoint>,
    ),
    PortableServiceError,
>;

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub(super) struct PortableAdmissionTarget {
    pub(super) provider: Weak<Fiber>,
    pub(super) provider_generation: crate::fiber::GenerationId,
    pub(super) domain: PortableExecutionDomain,
    pub(super) endpoint: Arc<dyn PortableServiceEndpoint>,
    pub(super) codec_mask: crate::event::WireCodecMask,
    pub(super) contract_fingerprint: Option<core::num::NonZeroU64>,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
enum PortableInvocationSlot {
    Pending,
    Running(tokio::task::JoinHandle<()>),
    Done,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
struct PendingInvocationSlotGuard {
    slot: Option<Arc<Mutex<PortableInvocationSlot>>>,
    parked: Arc<tokio::sync::Notify>,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl PendingInvocationSlotGuard {
    fn install_running(mut self, task: tokio::task::JoinHandle<()>) {
        if let Some(slot) = self.slot.take() {
            *slot.lock() = PortableInvocationSlot::Running(task);
            self.parked.notify_waiters();
        }
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl Drop for PendingInvocationSlotGuard {
    fn drop(&mut self) {
        if let Some(slot) = self.slot.take() {
            let mut guard = slot.lock();
            if matches!(*guard, PortableInvocationSlot::Pending) {
                *guard = PortableInvocationSlot::Done;
            }
            drop(guard);
            self.parked.notify_waiters();
        }
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub(super) struct PortableInvocationRetirement {
    pub(super) owner: Arc<Fiber>,
    pub(super) token: crate::effect::DisposableToken,
    pub(super) completion: crate::effect::EffectCleanupReceipt,
    pub(super) settled: Option<tokio::sync::oneshot::Receiver<()>>,
    pub(super) started: bool,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl PortableInvocationRetirement {
    pub(super) async fn finish(mut self) {
        self.started = true;
        let completion = self.completion.clone();
        let replacement = crate::effect::normalized_async_cleanup(move || async move {
            completion.wait().await;
        });
        let replacement_receipt = replacement.completion_receipt();
        let receipt = if let Ok(cleanup) = self.owner.replace_disposable(self.token, replacement) {
            let owner = self.owner.clone();
            let token = self.token;
            self.owner.runtime_binding().detach_cleanup(async move {
                let failure = crate::effect::execute_cleanup(cleanup).await.finish().await;
                debug_assert!(failure.is_none(), "portable callback cleanup is infallible");
                if let Some(replacement) = owner.remove_disposable(token) {
                    let failure = crate::effect::execute_cleanup(replacement)
                        .await
                        .finish()
                        .await;
                    debug_assert!(
                        failure.is_none(),
                        "portable callback completion barrier is infallible"
                    );
                }
            });
            // The provider drain may have claimed the replacement itself.
            replacement_receipt
        } else {
            self.completion.clone()
        };
        receipt.wait().await;
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl Drop for PortableInvocationRetirement {
    fn drop(&mut self) {
        if !self.started
            && let Some(settled) = self.settled.take()
        {
            let retirement = Self {
                owner: self.owner.clone(),
                token: self.token,
                completion: self.completion.clone(),
                settled: None,
                started: false,
            };
            // Caller cancellation abandons the result. Only provider teardown
            // may stop a callback that still owns admitted work.
            self.owner.runtime_binding().detach_cleanup(async move {
                let _ = settled.await;
                retirement.finish().await;
            });
        }
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
enum PortableAdmissionError {
    Stale,
    ClaimRefused,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
struct PortableInvocationAdmission<'a> {
    store: &'a ServiceStore,
    key: RealmKey,
    name: &'a ServiceName,
    contract: &'a PortableContract,
    occurrence: &'a ServiceOccurrenceId,
    provider_generation: &'a crate::fiber::GenerationId,
    consumer: &'a Arc<Fiber>,
    claims: Option<&'a crate::capability::PreparedPortableCall>,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl crate::gated::PublishStep for PortableInvocationAdmission<'_> {
    type Output = Arc<dyn PortableServiceEndpoint>;
    type Error = PortableAdmissionError;

    fn publish(&mut self) -> Result<Arc<dyn PortableServiceEndpoint>, PortableAdmissionError> {
        #[cfg(test)]
        probe_portable_admission_publish(self.store);
        let state = self.store.state.read();
        let slot = state
            .get_slot(self.key, self.name.as_str())
            .filter(|slot| {
                (ServiceStore::visible(slot)
                    || std::ptr::eq(slot.owner.as_ptr(), Arc::as_ptr(self.consumer)))
                    && slot.occurrence_id == *self.occurrence
                    && slot.generation == *self.provider_generation
            })
            .ok_or(PortableAdmissionError::Stale)?;
        let Some(portable) = slot.portable.as_deref() else {
            return Err(PortableAdmissionError::Stale);
        };
        if portable.contract != *self.contract {
            return Err(PortableAdmissionError::Stale);
        }
        if let Some(claims) = self.claims
            && claims.publish_claims().is_err()
        {
            return Err(PortableAdmissionError::ClaimRefused);
        }
        Ok(portable.endpoint.clone())
    }

    fn commit_owner_tokens(&mut self, tokens: &[crate::effect::DisposableToken]) {
        if let Some(claims) = self.claims {
            claims.commit_stream_owner_tokens(tokens);
        }
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
struct GuardedFrameFuture {
    fut: PortableFrameFuture,
    _wait: PortableWait,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
fn drop_guarded_frame_future(fut: GuardedFrameFuture) {
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
        drop(fut);
    })) {
        let diagnostic =
            crate::contained::consume_panic_payload(payload, "non-string panic payload");
        crate::contained::report_text(
            None,
            format!("cordis: portable Service callback drop panicked: {diagnostic}"),
        );
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
enum CallSlot {
    Idle {
        fut: GuardedFrameFuture,
        waker: Option<std::task::Waker>,
    },
    Polling,
    Done,
    Aborted,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
struct InlineCallState {
    slot: Mutex<CallSlot>,
    poll_finished: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl InlineCallState {
    fn new_polling() -> Arc<Self> {
        Arc::new(Self {
            slot: Mutex::new(CallSlot::Polling),
            poll_finished: Mutex::new(None),
        })
    }

    fn notify_poll_finished(&self) {
        let notify = self.poll_finished.lock().clone();
        if let Some(notify) = notify {
            notify.notify_waiters();
        }
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
enum InlineCallFuture {
    Ready(Option<PortableFrameResult>),
    Active {
        state: Arc<InlineCallState>,
        provider: Arc<Fiber>,
        token: crate::effect::DisposableToken,
        completion: crate::effect::EffectCleanupReceipt,
        service_name: ServiceName,
        detached: bool,
    },
    WaitingCompletion {
        wait_fut: Pin<Box<dyn Future<Output = ()> + Send>>,
        result: Option<PortableFrameResult>,
    },
    Spawned(Pin<Box<dyn Future<Output = PortableFrameResult> + Send>>),
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl Future for InlineCallFuture {
    type Output = PortableFrameResult;

    fn poll(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Self::Output> {
        let this = self.get_mut();
        loop {
            match this {
                Self::Ready(res) => {
                    return std::task::Poll::Ready(
                        res.take()
                            .expect("InlineCallFuture polled after completion"),
                    );
                }
                Self::WaitingCompletion { wait_fut, result } => match wait_fut.as_mut().poll(cx) {
                    std::task::Poll::Pending => return std::task::Poll::Pending,
                    std::task::Poll::Ready(()) => {
                        let res = result
                            .take()
                            .expect("InlineCallFuture polled after completion");
                        *this = Self::Ready(None);
                        return std::task::Poll::Ready(res);
                    }
                },
                Self::Spawned(fut) => return fut.as_mut().poll(cx),
                Self::Active {
                    state,
                    provider,
                    token,
                    completion,
                    service_name,
                    ..
                } => {
                    let mut fut = {
                        let mut slot = state.slot.lock();
                        match std::mem::replace(&mut *slot, CallSlot::Polling) {
                            CallSlot::Idle { fut, .. } => fut,
                            CallSlot::Aborted => {
                                *slot = CallSlot::Aborted;
                                drop(slot);
                                let wait_fut = Box::pin(completion.clone().wait());
                                let err = Err(PortableServiceError::StaleOccurrence {
                                    service: service_name.clone(),
                                });
                                *this = Self::WaitingCompletion {
                                    wait_fut,
                                    result: Some(err),
                                };
                                continue;
                            }
                            CallSlot::Done => {
                                *slot = CallSlot::Done;
                                unreachable!("Active InlineCallFuture observed Done slot");
                            }
                            CallSlot::Polling => {
                                unreachable!("Active InlineCallFuture polled re-entrantly");
                            }
                        }
                    };

                    // Poll inline on the caller's task stack without holding `slot` lock.
                    let poll_result =
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            fut.fut.as_mut().poll(cx)
                        }));

                    if let Ok(std::task::Poll::Pending) = poll_result {
                        let cloned_waker =
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                cx.waker().clone()
                            }));
                        let waker = match cloned_waker {
                            Ok(waker) => waker,
                            Err(payload) => {
                                drop_guarded_frame_future(fut);
                                let was_aborted = {
                                    let mut slot = state.slot.lock();
                                    matches!(
                                        std::mem::replace(&mut *slot, CallSlot::Done),
                                        CallSlot::Aborted
                                    )
                                };
                                if was_aborted {
                                    state.notify_poll_finished();
                                }
                                if let Some(cleanup) = provider.remove_disposable(*token) {
                                    drop(cleanup);
                                }
                                *this = Self::Ready(None);
                                std::panic::resume_unwind(payload);
                            }
                        };
                        let mut slot = state.slot.lock();
                        match *slot {
                            CallSlot::Polling => {
                                *slot = CallSlot::Idle {
                                    fut,
                                    waker: Some(waker),
                                };
                                return std::task::Poll::Pending;
                            }
                            CallSlot::Aborted => {
                                drop(slot);
                                // Drop `fut` (and `_wait`) strictly before transitioning
                                // `Aborted -> Done` and signaling `poll_finished`.
                                drop_guarded_frame_future(fut);
                                {
                                    let mut slot = state.slot.lock();
                                    *slot = CallSlot::Done;
                                }
                                state.notify_poll_finished();
                                let wait_fut = Box::pin(completion.clone().wait());
                                let err = Err(PortableServiceError::StaleOccurrence {
                                    service: service_name.clone(),
                                });
                                *this = Self::WaitingCompletion {
                                    wait_fut,
                                    result: Some(err),
                                };
                                continue;
                            }
                            CallSlot::Idle { .. } | CallSlot::Done => {
                                unreachable!("unexpected CallSlot state after Pending poll");
                            }
                        }
                    }

                    let res: PortableFrameResult = match poll_result {
                        Ok(std::task::Poll::Ready(Ok(frame))) => Ok(frame),
                        Ok(std::task::Poll::Ready(Err(failure))) => {
                            Err(PortableServiceError::from(failure))
                        }
                        Err(payload) => Err(PortableServiceError::ProviderPanicked {
                            diagnostic: crate::contained::consume_panic_payload(
                                payload,
                                "non-string panic payload",
                            ),
                        }),
                        Ok(std::task::Poll::Pending) => unreachable!(),
                    };

                    // Always drop `fut` (and `_wait`) inside `catch_unwind` strictly
                    // before transitioning `Polling | Aborted -> Done` and waking
                    // any racing provider `dispose()`.
                    drop_guarded_frame_future(fut);
                    let was_aborted = {
                        let mut slot = state.slot.lock();
                        matches!(
                            std::mem::replace(&mut *slot, CallSlot::Done),
                            CallSlot::Aborted
                        )
                    };
                    if was_aborted {
                        state.notify_poll_finished();
                    }

                    if let Some(cleanup) = provider.remove_disposable(*token) {
                        drop(cleanup);
                        *this = Self::Ready(None);
                        return std::task::Poll::Ready(res);
                    }

                    // Rare race: provider drain already claimed the disposable token.
                    let wait_fut = Box::pin(completion.clone().wait());
                    *this = Self::WaitingCompletion {
                        wait_fut,
                        result: Some(res),
                    };
                }
            }
        }
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl Drop for InlineCallFuture {
    fn drop(&mut self) {
        if let Self::Active {
            detached,
            state,
            provider,
            ..
        } = self
            && !*detached
            && !matches!(*state.slot.lock(), CallSlot::Aborted | CallSlot::Done)
        {
            *detached = true;
            let binding = provider.runtime_binding();
            let moved = std::mem::replace(self, Self::Ready(None));
            // Caller cancellation abandons only the result; never drop an
            // admitted provider future inline. Detach onto Cordis's completion
            // runtime so the provider future finishes naturally or is stopped
            // by provider teardown.
            binding.detach_cleanup(async move {
                let _ = moved.await;
            });
        }
    }
}

/// Generation-bound reference to one exact portable Service occurrence.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub struct PortableServiceRef {
    pub(super) root: Arc<Root>,
    pub(super) consumer: Weak<Fiber>,
    pub(super) generation: crate::fiber::GenerationId,
    pub(super) key: RealmKey,
    pub(super) name: ServiceName,
    pub(super) contract: PortableContract,
    pub(super) occurrence: ServiceOccurrenceId,
    pub(super) consumer_domain: PortableExecutionDomain,
    pub(super) codec_mask: crate::event::WireCodecMask,
    pub(super) contract_fingerprint: Option<core::num::NonZeroU64>,
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl std::fmt::Debug for PortableServiceRef {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PortableServiceRef")
            .field("service", &self.name)
            .field("contract", &self.contract)
            .finish_non_exhaustive()
    }
}

#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
impl PortableServiceRef {
    /// Read-only identity of the publication selected by this reference.
    #[doc(hidden)]
    pub fn publication_id(&self) -> crate::observation::ServicePublicationId {
        crate::observation::ServicePublicationId(self.occurrence.clone())
    }

    /// The exact contract selected by this reference.
    #[doc(hidden)]
    pub fn contract(&self) -> &PortableContract {
        &self.contract
    }

    /// Opaque wire-codec bitmask advertised by the provider's portable lane.
    ///
    /// `cordis-core` does not interpret individual bits and never exposes codec
    /// metadata on public `RuntimeObservation::ServiceVisibility`.
    #[doc(hidden)]
    pub fn codec_mask(&self) -> crate::event::WireCodecMask {
        self.codec_mask
    }

    /// Optional non-zero schema fingerprint advertised by the provider's portable lane.
    #[doc(hidden)]
    pub fn contract_fingerprint(&self) -> Option<core::num::NonZeroU64> {
        self.contract_fingerprint
    }

    /// Validate the request, invoke the exact current provider callback, and validate the response.
    pub async fn invoke(&self, request: ValuePacket) -> Result<ValuePacket, PortableServiceError> {
        self.invoke_call(crate::capability::PortableCallEnvelope::new(request))
            .await
            .map_err(|failure| failure.error)
    }

    fn clone_internal(&self) -> Self {
        Self {
            root: self.root.clone(),
            consumer: self.consumer.clone(),
            generation: self.generation.clone(),
            key: self.key,
            name: self.name.clone(),
            contract: self.contract.clone(),
            occurrence: self.occurrence.clone(),
            consumer_domain: self.consumer_domain.clone(),
            codec_mask: self.codec_mask,
            contract_fingerprint: self.contract_fingerprint,
        }
    }

    fn resolve_portable_target(
        &self,
    ) -> Result<
        (
            PortableAdmissionTarget,
            Arc<Fiber>,
            Arc<Fiber>,
            PortableWait,
        ),
        PortableServiceError,
    > {
        let (_, target) = self.root.services.visible_portable(
            self.key,
            &self.name,
            &self.contract,
            Some(&self.occurrence),
            &self.consumer,
            &self.generation,
        )?;
        let Some(provider) = target.provider.upgrade() else {
            return Err(PortableServiceError::StaleOccurrence {
                service: self.name.clone(),
            });
        };
        let Some(consumer) = self.consumer.upgrade() else {
            return Err(PortableServiceError::StaleGeneration);
        };
        let wait = self
            .root
            .capabilities
            .wait_graph
            .reserve(&self.consumer_domain, [target.domain.clone()])
            .map_err(
                |()| PortableServiceError::ExecutionDomainReentryUnsupported {
                    service: self.name.clone(),
                },
            )?;
        Ok((target, provider, consumer, wait))
    }

    fn admit_portable_invocation(
        &self,
        consumer: &Arc<Fiber>,
        provider: &Arc<Fiber>,
        provider_generation: &crate::fiber::GenerationId,
        claims: Option<&crate::capability::PreparedPortableCall>,
        cleanup: crate::effect::Cleanup,
        #[cfg(test)] run_probe: bool,
    ) -> PortableAdmissionResult {
        let mut admission = PortableInvocationAdmission {
            store: &self.root.services,
            key: self.key,
            name: &self.name,
            contract: &self.contract,
            occurrence: &self.occurrence,
            provider_generation,
            consumer,
            claims,
        };
        #[cfg(test)]
        if run_probe {
            probe_portable_admission(&self.root.services);
        }
        let admitted = if let Some(prepared) = claims {
            let sources = prepared.transfer_sources();
            let observers = prepared.observers();
            crate::gated::push_gated_portable_call(
                crate::gated::ExactGeneration {
                    fiber: consumer,
                    generation: &self.generation,
                },
                crate::gated::ExactGeneration {
                    fiber: provider,
                    generation: provider_generation,
                },
                &sources,
                &observers,
                cleanup,
                &mut admission,
            )
        } else {
            crate::gated::push_gated_portable_call(
                crate::gated::ExactGeneration {
                    fiber: consumer,
                    generation: &self.generation,
                },
                crate::gated::ExactGeneration {
                    fiber: provider,
                    generation: provider_generation,
                },
                &[],
                &[],
                cleanup,
                &mut admission,
            )
        };
        match admitted {
            Ok((token, moved_tokens, endpoint)) => Ok((token, moved_tokens, endpoint)),
            Err(error) => {
                use crate::capability::PortableCapabilityError;
                use crate::gated::TransferGatedError::*;
                let mapped = match error {
                    CallerInactive => PortableServiceError::StaleGeneration,
                    SourceInactive | SourceObligationLost if claims.is_some() => {
                        PortableServiceError::CapabilityClaim(
                            PortableCapabilityError::StaleOwnerGeneration,
                        )
                    }
                    ProviderInactive if claims.is_some() => PortableServiceError::CapabilityClaim(
                        PortableCapabilityError::StaleOccurrence,
                    ),
                    PublishRefused(PortableAdmissionError::ClaimRefused) => {
                        PortableServiceError::CapabilityClaim(
                            PortableCapabilityError::StaleOccurrence,
                        )
                    }
                    DestinationInactive
                    | PublishRefused(PortableAdmissionError::Stale)
                    | ProviderInactive
                    | SourceInactive
                    | SourceObligationLost => PortableServiceError::StaleOccurrence {
                        service: self.name.clone(),
                    },
                };
                Err(mapped)
            }
        }
    }

    fn make_spawned_invocation_cleanup(
        #[cfg(test)] probe_root: Option<Arc<Root>>,
    ) -> (PendingInvocationSlotGuard, crate::effect::Cleanup) {
        let slot = Arc::new(Mutex::new(PortableInvocationSlot::Pending));
        let parked = Arc::new(tokio::sync::Notify::new());
        let cleanup_slot = slot.clone();
        let cleanup_parked = parked.clone();
        let cleanup = crate::effect::normalized_async_cleanup(move || async move {
            loop {
                let notified = cleanup_parked.notified();
                tokio::pin!(notified);
                notified.as_mut().enable();
                let running = {
                    let mut slot = cleanup_slot.lock();
                    match std::mem::replace(&mut *slot, PortableInvocationSlot::Done) {
                        PortableInvocationSlot::Running(task) => Some(task),
                        PortableInvocationSlot::Pending => {
                            *slot = PortableInvocationSlot::Pending;
                            None
                        }
                        PortableInvocationSlot::Done => return,
                    }
                };
                if let Some(task) = running {
                    #[cfg(test)]
                    if let Some(ref root) = probe_root {
                        probe_portable_cleanup(&root.services).await;
                    }
                    task.abort();
                    crate::contained::contain_join("portable Service callback", None, task).await;
                    return;
                }
                notified.await;
            }
        });
        let guard = PendingInvocationSlotGuard {
            slot: Some(slot),
            parked,
        };
        (guard, cleanup)
    }

    /// Pure-value calls (`frame.transfer_count == 0`) run inline on the
    /// caller's task via an abortable `CallSlot` (zero `tokio::spawn`, zero
    /// `ValuePacket` tree validation). Calls with `frame.transfer_count > 0`
    /// use the spawned bilateral lifecycle path.
    pub fn invoke_frame(
        &self,
        frame: PortableWireFrame,
    ) -> impl Future<Output = PortableFrameResult> + Send + 'static + use<> {
        if frame.transfer_count > 0 {
            return self.invoke_frame_spawned(frame);
        }
        let (target, provider, consumer, wait) = match self.resolve_portable_target() {
            Ok(resolved) => resolved,
            Err(error) => return InlineCallFuture::Ready(Some(Err(error))),
        };

        // Initialize `CallSlot::Polling` BEFORE `push_gated_portable_call` so
        // any concurrent provider `dispose()` racing between admission and
        // `endpoint.invoke_frame(frame)` sees `Polling`, marks `Aborted`, and
        // blocks on `poll_finished` until `invoke_frame` finishes or unwinds.
        let state = InlineCallState::new_polling();
        let cleanup_state = state.clone();
        let cleanup = crate::effect::normalized_async_cleanup(move || async move {
            let notify = {
                let mut slot = cleanup_state.slot.lock();
                match std::mem::replace(&mut *slot, CallSlot::Aborted) {
                    CallSlot::Idle { fut, waker } => {
                        drop(slot);
                        // Drop `fut` (and its embedded `PortableWait`) inside
                        // `catch_unwind` FIRST, then wake any parked caller task.
                        drop_guarded_frame_future(fut);
                        if let Some(waker) = waker {
                            waker.wake();
                        }
                        return;
                    }
                    CallSlot::Polling => cleanup_state
                        .poll_finished
                        .lock()
                        .get_or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
                        .clone(),
                    CallSlot::Done => {
                        *slot = CallSlot::Done;
                        return;
                    }
                    CallSlot::Aborted => {
                        return;
                    }
                }
            };
            let notified = notify.notified();
            tokio::pin!(notified);
            {
                let slot = cleanup_state.slot.lock();
                if matches!(*slot, CallSlot::Done) {
                    return;
                }
                notified.as_mut().enable();
            }
            notified.await;
        });
        let completion = cleanup.completion_receipt();
        let (token, _, endpoint) = match self.admit_portable_invocation(
            &consumer,
            &provider,
            &target.provider_generation,
            None,
            cleanup,
            #[cfg(test)]
            true,
        ) {
            Ok(admitted) => admitted,
            Err(error) => {
                drop(wait);
                return InlineCallFuture::Ready(Some(Err(error)));
            }
        };

        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            endpoint.invoke_frame(frame)
        })) {
            Ok(fut) => {
                let guarded = GuardedFrameFuture { fut, _wait: wait };
                let mut slot = state.slot.lock();
                match *slot {
                    CallSlot::Polling => {
                        *slot = CallSlot::Idle {
                            fut: guarded,
                            waker: None,
                        };
                        drop(slot);
                        InlineCallFuture::Active {
                            state,
                            provider,
                            token,
                            completion,
                            service_name: self.name.clone(),
                            detached: false,
                        }
                    }
                    CallSlot::Aborted => {
                        drop(slot);
                        drop_guarded_frame_future(guarded);
                        {
                            let mut slot = state.slot.lock();
                            *slot = CallSlot::Done;
                        }
                        state.notify_poll_finished();
                        InlineCallFuture::WaitingCompletion {
                            wait_fut: Box::pin(completion.wait()),
                            result: Some(Err(PortableServiceError::StaleOccurrence {
                                service: self.name.clone(),
                            })),
                        }
                    }
                    CallSlot::Idle { .. } | CallSlot::Done => {
                        unreachable!("unexpected CallSlot state during invoke_frame installation");
                    }
                }
            }
            Err(payload) => {
                let diagnostic =
                    crate::contained::consume_panic_payload(payload, "non-string panic payload");
                drop(wait);
                let was_aborted = {
                    let mut slot = state.slot.lock();
                    matches!(
                        std::mem::replace(&mut *slot, CallSlot::Done),
                        CallSlot::Aborted
                    )
                };
                if was_aborted {
                    state.notify_poll_finished();
                }
                let err = Err(PortableServiceError::ProviderPanicked { diagnostic });
                if let Some(cleanup) = provider.remove_disposable(token) {
                    drop(cleanup);
                    InlineCallFuture::Ready(Some(err))
                } else {
                    InlineCallFuture::WaitingCompletion {
                        wait_fut: Box::pin(completion.wait()),
                        result: Some(err),
                    }
                }
            }
        }
    }

    fn invoke_frame_spawned(&self, frame: PortableWireFrame) -> InlineCallFuture {
        let this = self.clone_internal();
        InlineCallFuture::Spawned(Box::pin(async move {
            let (target, provider, consumer, wait) = this.resolve_portable_target()?;
            let (slot_guard, cleanup) = Self::make_spawned_invocation_cleanup(
                #[cfg(test)]
                None,
            );
            let completion = cleanup.completion_receipt();
            let (token, _, endpoint) = this.admit_portable_invocation(
                &consumer,
                &provider,
                &target.provider_generation,
                None,
                cleanup,
                #[cfg(test)]
                false,
            )?;
            let (result_tx, result_rx) = tokio::sync::oneshot::channel();
            let (settled_tx, settled_rx) = tokio::sync::oneshot::channel();
            let task = provider.runtime_binding().spawn_completion(async move {
                let _wait = wait;
                let result = match crate::contained::catch_contained(async move {
                    endpoint.invoke_frame(frame).await
                })
                .await
                {
                    Ok(Ok(response)) => Ok(response),
                    Ok(Err(error)) => Err(PortableServiceError::from(error)),
                    Err(diagnostic) => Err(PortableServiceError::ProviderPanicked { diagnostic }),
                };
                let _ = result_tx.send(result);
                let _ = settled_tx.send(());
            });
            slot_guard.install_running(task);

            let retirement = PortableInvocationRetirement {
                owner: provider,
                token,
                completion,
                settled: Some(settled_rx),
                started: false,
            };
            let result = result_rx
                .await
                .map_err(|_| PortableServiceError::StaleOccurrence {
                    service: this.name.clone(),
                });
            retirement.finish().await;
            match result {
                Ok(inner) => inner,
                Err(error) => Err(error),
            }
        }))
    }

    /// Admit one move-only capability-bearing call and invoke the exact
    /// retained provider occurrence.
    #[allow(
        clippy::result_large_err,
        reason = "Pre-admission refusal returns the original envelope with its move-only claims."
    )]
    pub async fn invoke_call(
        &self,
        envelope: crate::capability::PortableCallEnvelope,
    ) -> Result<ValuePacket, PortableCallFailure> {
        if let Err(error) = envelope.value().validate() {
            return Err(PortableCallFailure {
                error: error.into(),
                recover: Some(envelope),
            });
        }
        let (target, provider, consumer, wait) = match self.resolve_portable_target() {
            Ok(resolved) => resolved,
            Err(error) => {
                return Err(PortableCallFailure {
                    error,
                    recover: Some(envelope),
                });
            }
        };
        let reservation = if envelope.transfer_count() == 0
            && envelope.borrow_count() == 0
            && envelope.stream_sender_count() == 0
            && envelope.stream_receiver_count() == 0
        {
            None
        } else {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                target.endpoint.reserve_call(&envelope)
            })) {
                Ok(Ok(reservation)) => Some(reservation),
                Ok(Err(error)) => {
                    return Err(PortableCallFailure {
                        error: error.into(),
                        recover: Some(envelope),
                    });
                }
                Err(payload) => {
                    let diagnostic = crate::contained::consume_panic_payload(
                        payload,
                        "non-string panic payload",
                    );
                    return Err(PortableCallFailure {
                        error: PortableServiceError::ProviderPanicked { diagnostic },
                        recover: Some(envelope),
                    });
                }
            }
        };
        let prepared =
            match crate::capability::PreparedPortableCall::prepare(
                envelope,
                provider.clone(),
                target.provider_generation.clone(),
                &self.root.capabilities,
            ) {
                Ok(prepared) => prepared,
                Err((error, envelope)) => {
                    return Err(PortableCallFailure {
                    error: match error {
                        crate::capability::PortableCapabilityError::StaleDestinationGeneration => {
                            PortableServiceError::StaleOccurrence { service: self.name.clone() }
                        }
                        crate::capability::PortableCapabilityError::ExecutionDomainUnbound => {
                            PortableServiceError::ExecutionDomainUnbound
                        }
                        error => PortableServiceError::CapabilityClaim(error),
                    },
                    recover: Some(envelope),
                });
                }
            };
        let (slot_guard, cleanup) = Self::make_spawned_invocation_cleanup(
            #[cfg(test)]
            Some(self.root.clone()),
        );
        let completion = cleanup.completion_receipt();
        let (token, moved_tokens, endpoint) = match self.admit_portable_invocation(
            &consumer,
            &provider,
            &target.provider_generation,
            Some(&prepared),
            cleanup,
            #[cfg(test)]
            true,
        ) {
            Ok(admitted) => admitted,
            Err(error) => {
                return Err(PortableCallFailure {
                    error,
                    recover: Some(prepared.recover()),
                });
            }
        };
        let call = prepared.finish(moved_tokens);
        let (result_tx, result_rx) = tokio::sync::oneshot::channel();
        let (settled_tx, settled_rx) = tokio::sync::oneshot::channel();
        #[cfg(test)]
        let callback_root = self.root.clone();
        let task = provider.runtime_binding().spawn_completion(async move {
            let _wait = wait;
            let result = match crate::contained::catch_contained(async move {
                if let Some(reservation) = reservation {
                    reservation.invoke(call).await
                } else {
                    let (value, owned, borrowed, senders, receivers) = call.into_parts();
                    debug_assert!(
                        owned.is_empty()
                            && borrowed.is_empty()
                            && senders.is_empty()
                            && receivers.is_empty()
                    );
                    endpoint.invoke(value).await
                }
            })
            .await
            {
                Ok(Ok(response)) => response
                    .validate()
                    .map(|()| response)
                    .map_err(PortableServiceError::from),
                Ok(Err(error)) => Err(PortableServiceError::from(error)),
                Err(diagnostic) => Err(PortableServiceError::ProviderPanicked { diagnostic }),
            };
            let _ = result_tx.send(result);
            #[cfg(test)]
            probe_portable_completion(&callback_root.services).await;
            let _ = settled_tx.send(());
        });
        slot_guard.install_running(task);

        let retirement = PortableInvocationRetirement {
            owner: provider,
            token,
            completion,
            settled: Some(settled_rx),
            started: false,
        };
        let result = result_rx
            .await
            .map_err(|_| PortableServiceError::StaleOccurrence {
                service: self.name.clone(),
            });
        #[cfg(test)]
        probe_portable_result(&self.root.services).await;
        retirement.finish().await;
        match result {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) | Err(error) => Err(PortableCallFailure {
                error,
                recover: None,
            }),
        }
    }
}

/// Portable lane payload for a multi-lane Service publication or atomic update.
#[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
pub struct PortableLane {
    /// Exact portable contract identity.
    pub contract: PortableContract,
    /// Opaque wire-codec bitmask (`cordis-core` does not interpret bits).
    pub codec_mask: crate::event::WireCodecMask,
    /// Optional non-zero schema fingerprint advertised by a typed portable provider.
    pub contract_fingerprint: Option<core::num::NonZeroU64>,
    /// Portable service callback endpoint.
    pub endpoint: Arc<dyn PortableServiceEndpoint>,
}

/// Multi-lane payload bundling up to three coexisting lanes into one atomic
/// `ServiceSlot` under a single `ServiceOccurrenceId`.
#[cfg(feature = "internal-api")]
#[derive(Default)]
pub struct MultiLanePayload {
    /// Optional native Rust lane `(TypeId, Arc<dyn Any + Send + Sync>)`.
    pub native: Option<(std::any::TypeId, Arc<dyn Any + Send + Sync>)>,
    /// Optional executor-local lane `(ExecutorLocalContract, ExecutorLocalValue)`.
    pub executor_local: Option<(ExecutorLocalContract, ExecutorLocalValue)>,
    /// Optional portable ABI lane.
    #[cfg(feature = "experimental-foreign")]
    pub portable: Option<PortableLane>,
}

#[cfg(feature = "internal-api")]
impl MultiLanePayload {
    /// Construct an empty multi-lane payload builder.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attach a typed native Rust lane.
    pub fn with_native<S: Service>(mut self, value: Arc<S>) -> Self {
        self.native = Some((std::any::TypeId::of::<S>(), value));
        self
    }

    /// Attach a type-erased native Rust lane.
    pub fn with_native_erased(
        mut self,
        type_id: std::any::TypeId,
        value: Arc<dyn Any + Send + Sync>,
    ) -> Self {
        self.native = Some((type_id, value));
        self
    }

    /// Attach an executor-local lane.
    pub fn with_executor_local(
        mut self,
        contract: ExecutorLocalContract,
        value: ExecutorLocalValue,
    ) -> Self {
        self.executor_local = Some((contract, value));
        self
    }

    /// Attach a portable ABI lane with an opaque `codec_mask` and optional schema fingerprint.
    #[cfg(feature = "experimental-foreign")]
    pub fn with_portable(
        mut self,
        contract: PortableContract,
        codec_mask: crate::event::WireCodecMask,
        contract_fingerprint: Option<core::num::NonZeroU64>,
        endpoint: Arc<dyn PortableServiceEndpoint>,
    ) -> Self {
        self.portable = Some(PortableLane {
            contract,
            codec_mask,
            contract_fingerprint,
            endpoint,
        });
        self
    }

    pub(super) fn is_empty(&self) -> bool {
        #[cfg(feature = "experimental-foreign")]
        {
            self.native.is_none() && self.executor_local.is_none() && self.portable.is_none()
        }
        #[cfg(not(feature = "experimental-foreign"))]
        {
            self.native.is_none() && self.executor_local.is_none()
        }
    }
}

/// Admission failure for a multi-lane Service publication.
#[cfg(feature = "internal-api")]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MultiLanePublishError {
    /// The issuing Context generation is closed or stale.
    #[error("the current Context generation is closed")]
    InactiveContext,
    /// No lanes were supplied in the multi-lane payload.
    #[error("service `{service}` multi-lane publication must include at least one lane")]
    EmptyPayload {
        /// The Service name.
        service: ServiceName,
    },
    /// The exact slot already has an eligible current publication.
    #[error("service `{service}` already has a publication in this realm")]
    DuplicatePublication {
        /// The occupied Service name.
        service: ServiceName,
    },
    /// The Runtime already binds this name to an incompatible contract.
    #[error("service `{service}` belongs to a different contract")]
    ContractMismatch {
        /// The conflicting Service name.
        service: ServiceName,
    },
    /// The executor-local value belongs to a closed or replaced generation.
    #[error("service `{service}` received a stale executor-local value")]
    StaleExecutorLocalValue {
        /// The Service name.
        service: ServiceName,
    },
    /// The executor-local value belongs to another generation.
    #[error("service `{service}` received a value from another generation")]
    ExecutorLocalValueGenerationMismatch {
        /// The Service name.
        service: ServiceName,
    },
    /// The portable lane requires a bound execution domain on the provider generation.
    #[cfg(feature = "experimental-foreign")]
    #[error("the provider generation has no bound portable execution domain")]
    ExecutionDomainUnbound,
}

/// Failure to atomically update lanes on an existing multi-lane publication.
#[cfg(feature = "internal-api")]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MultiLaneSetError {
    /// No lanes were supplied in the update payload.
    #[error("service `{service}` multi-lane update must include at least one lane")]
    EmptyPayload {
        /// The Service name.
        service: ServiceName,
    },
    /// The capability no longer names the current occurrence in its exact slot.
    #[error("service `{service}` publication is stale")]
    StalePublication {
        /// The Service name.
        service: ServiceName,
    },
    /// The exact occurrence is still current, but its generation no longer admits mutation.
    #[error("service `{service}` publication mutation is closed")]
    MutationClosed {
        /// The Service name.
        service: ServiceName,
    },
    /// One or more lanes conflict with the Runtime-wide contract binding.
    #[error("service `{service}` belongs to a different contract")]
    ContractMismatch {
        /// The conflicting Service name.
        service: ServiceName,
    },
    /// The executor-local value belongs to a closed or replaced generation.
    #[error("service `{service}` received a stale executor-local value")]
    StaleExecutorLocalValue {
        /// The Service name.
        service: ServiceName,
    },
    /// The executor-local value belongs to another generation.
    #[error("service `{service}` received a value from another generation")]
    ExecutorLocalValueGenerationMismatch {
        /// The Service name.
        service: ServiceName,
    },
    /// The portable lane requires a bound execution domain on the provider generation.
    #[cfg(feature = "experimental-foreign")]
    #[error("the provider generation has no bound portable execution domain")]
    ExecutionDomainUnbound,
}

/// Failure to withdraw an exact multi-lane publication occurrence.
#[cfg(feature = "internal-api")]
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum MultiLaneControlError {
    /// The capability no longer names the current occurrence in its exact slot.
    #[error("service `{service}` publication is stale")]
    StalePublication {
        /// The Service name.
        service: ServiceName,
    },
    /// The exact occurrence is still current, but its generation no longer admits mutation.
    #[error("service `{service}` publication mutation is closed")]
    MutationClosed {
        /// The Service name.
        service: ServiceName,
    },
}

/// Move-only authority for one atomic multi-lane Service publication occurrence.
#[cfg(feature = "internal-api")]
#[must_use = "dropping a MultiLaneServicePublication leaves generation-owned cleanup armed"]
pub struct MultiLaneServicePublication {
    root: Arc<Root>,
    owner: Weak<Fiber>,
    owner_generation: Option<crate::fiber::GenerationId>,
    key: RealmKey,
    name: ServiceName,
    occurrence: ServiceOccurrenceId,
    cleanup: crate::effect::DisposableToken,
}

#[cfg(feature = "internal-api")]
impl MultiLaneServicePublication {
    /// Read-only identity of this multi-lane publication occurrence.
    pub fn publication_id(&self) -> crate::observation::ServicePublicationId {
        crate::observation::ServicePublicationId(self.occurrence.clone())
    }

    /// Atomically replace all provided lanes in this exact publication occurrence
    /// under a single write lock, preserving occurrence identity.
    pub fn set(&self, payload: MultiLanePayload) -> std::result::Result<(), MultiLaneSetError> {
        self.root.services.prepare_and_set_multi_lane(
            self.key,
            &self.name,
            &self.occurrence,
            &self.owner,
            self.owner_generation.as_ref(),
            payload,
        )
    }

    /// Consume this authority and remove only its exact multi-lane occurrence.
    pub fn remove(self) -> std::result::Result<(), MultiLaneControlError> {
        let (removed, drift) = self.root.services.remove_multi_lane(
            &self.root,
            self.key,
            &self.name,
            &self.occurrence,
            &self.owner,
            self.owner_generation.as_ref(),
        )?;
        let was_visible = drift.is_some();
        let claimed_cleanup = self
            .owner
            .upgrade()
            .and_then(|fiber| fiber.remove_disposable(self.cleanup));
        if let Some(drift) = drift {
            drift.kick(&self.root);
        }
        if was_visible {
            self.root.observations.publish(
                crate::observation::RuntimeObservation::ServiceVisibility {
                    service: self.name.as_str().to_owned(),
                    realm: ServiceRealm::new(self.root.realm_membership.clone(), self.key),
                    previous: Some(crate::observation::ServicePublicationId(
                        self.occurrence.clone(),
                    )),
                    current: None,
                    #[cfg(feature = "experimental-foreign")]
                    portable: None,
                },
            );
        }
        drop(claimed_cleanup);
        drop(removed);
        Ok(())
    }
}

#[cfg(feature = "internal-api")]
impl Context {
    /// Atomically publish a multi-lane Service occurrence (Native, ExecutorLocal,
    /// and/or Portable) into one `ServiceSlot` under a single `ServiceOccurrenceId`.
    #[doc(hidden)]
    pub fn provide_multi_lane(
        &self,
        name: ServiceName,
        payload: MultiLanePayload,
    ) -> std::result::Result<MultiLaneServicePublication, MultiLanePublishError> {
        self.provide_multi_lane_for_generation(
            name,
            payload,
            crate::gated::RegistrationGeneration::Current,
        )
    }

    fn provide_multi_lane_for_generation(
        &self,
        name: ServiceName,
        payload: MultiLanePayload,
        generation: crate::gated::RegistrationGeneration,
    ) -> std::result::Result<MultiLaneServicePublication, MultiLanePublishError> {
        if payload.is_empty() {
            return Err(MultiLanePublishError::EmptyPayload { service: name });
        }
        let fiber = self.fiber().clone();
        let (slot_generation, exact_generation) = match &generation {
            crate::gated::RegistrationGeneration::Current => (
                fiber
                    .capture_generation()
                    .map_err(|_| MultiLanePublishError::InactiveContext)?,
                None,
            ),
            crate::gated::RegistrationGeneration::Exact(gen_id) => {
                (gen_id.clone(), Some(gen_id.clone()))
            }
        };
        if let Some((ref contract, ref value)) = payload.executor_local {
            if value.contract() != contract {
                return Err(MultiLanePublishError::ContractMismatch { service: name });
            }
            if value.validate().is_err() {
                return Err(MultiLanePublishError::StaleExecutorLocalValue { service: name });
            }
            if !std::ptr::eq(value.owner.as_ptr(), Arc::as_ptr(&fiber))
                || value.owner_generation != slot_generation
            {
                return Err(
                    MultiLanePublishError::ExecutorLocalValueGenerationMismatch { service: name },
                );
            }
        }
        #[cfg(feature = "experimental-foreign")]
        let portable_slot = match payload.portable {
            Some(lane) => {
                let domain = fiber
                    .portable_execution_domain(&slot_generation)
                    .map_err(|_| MultiLanePublishError::InactiveContext)?
                    .ok_or(MultiLanePublishError::ExecutionDomainUnbound)?;
                Some(Box::new(PortableLaneSlot {
                    contract: lane.contract,
                    codec_mask: lane.codec_mask,
                    contract_fingerprint: lane.contract_fingerprint,
                    domain,
                    endpoint: lane.endpoint,
                }))
            }
            None => None,
        };
        let has_executor_local = payload.executor_local.is_some();
        let key = self.isolate_key(name.as_str());
        let occurrence = ServiceOccurrenceId::fresh();
        let cleanup_root = Arc::downgrade(&self.root);
        let cleanup_services = self.root.services.clone();
        let cleanup_owner = Arc::downgrade(&fiber);
        let cleanup_name = name.clone();
        let cleanup_occurrence = occurrence.clone();
        #[cfg(feature = "experimental-foreign")]
        let portable_meta = portable_slot
            .as_ref()
            .map(|lane| (lane.contract.clone(), lane.codec_mask));
        let mut step = ServiceSlotPublish {
            root: &self.root,
            owner: &fiber,
            store: &self.root.services,
            key,
            name: name.clone(),
            mode: BindingMode::MultiLane,
            slot: Some(ServiceSlot {
                owner: Arc::downgrade(&fiber),
                #[cfg(feature = "experimental-foreign")]
                generation: slot_generation.clone(),
                occurrence_id: occurrence.clone(),
                native: payload.native,
                executor_local: payload.executor_local.map(Box::new),
                #[cfg(feature = "experimental-foreign")]
                portable: portable_slot,
            }),
            evicted: None,
            drift: None,
            refusal: None,
        };
        let cleanup_obligation = if has_executor_local {
            crate::effect::normalized_async_cleanup(move || async move {
                if let Some(owner) = cleanup_owner.upgrade() {
                    let edge = [(cleanup_name.as_str().to_owned(), key)];
                    crate::service::await_dependents_acyclic(&cleanup_root, &owner, &edge).await;
                }
                cleanup_services.withdraw_exact_name(key, &cleanup_name, &cleanup_occurrence);
            })
        } else {
            crate::effect::sync_cleanup(move || {
                cleanup_services.withdraw_exact_name(key, &cleanup_name, &cleanup_occurrence);
            })
        };
        let committed = crate::gated::push_gated_for(
            &fiber,
            crate::gated::RegistrationGeneration::Exact(slot_generation),
            cleanup_obligation,
            &mut step,
        );
        let cleanup = match committed {
            Ok((cleanup, ())) => cleanup,
            Err(_) => {
                return Err(match step.refusal.take() {
                    Some(ServiceInstallRefusal::Duplicate) => {
                        MultiLanePublishError::DuplicatePublication { service: name }
                    }
                    Some(ServiceInstallRefusal::ContractMismatch) => {
                        MultiLanePublishError::ContractMismatch { service: name }
                    }
                    None => MultiLanePublishError::InactiveContext,
                });
            }
        };
        let drift = step.drift.take();
        let became_visible = drift.is_some();
        drop(step);
        if let Some(drift) = drift {
            drift.kick(&self.root);
        }
        if became_visible {
            self.root.observations.publish(
                crate::observation::RuntimeObservation::ServiceVisibility {
                    service: name.as_str().to_owned(),
                    realm: ServiceRealm::new(self.root.realm_membership.clone(), key),
                    previous: None,
                    current: Some(crate::observation::ServicePublicationId(occurrence.clone())),
                    #[cfg(feature = "experimental-foreign")]
                    portable: portable_meta,
                },
            );
        }
        Ok(MultiLaneServicePublication {
            root: self.root.clone(),
            owner: Arc::downgrade(&fiber),
            owner_generation: exact_generation,
            key,
            name,
            occurrence,
            cleanup,
        })
    }
}

#[cfg(feature = "internal-api")]
impl crate::context::ForeignContextCapability {
    /// Publish through this capability's exact generation and isolate axis.
    #[doc(hidden)]
    pub fn provide_typed<S: Service>(
        &self,
        value: Arc<S>,
    ) -> std::result::Result<
        std::result::Result<ServicePublication<S>, ServicePublishError>,
        crate::context::StaleForeignGeneration,
    > {
        let (context, generation) = self.semantic_context()?;
        Ok(context.provide_for_generation(
            value,
            crate::gated::RegistrationGeneration::Exact(generation),
        ))
    }

    /// Resolve through this capability's exact isolate axis after checking its
    /// issuing generation is still live.
    #[doc(hidden)]
    pub fn try_typed_service<S: Service>(
        &self,
    ) -> std::result::Result<
        std::result::Result<Arc<S>, ServiceLookupError>,
        crate::context::StaleForeignGeneration,
    > {
        let (context, _) = self.semantic_context()?;
        Ok(context.try_service::<S>())
    }

    /// Atomically publish a multi-lane Service occurrence through this
    /// capability's exact generation and isolate axis.
    #[doc(hidden)]
    pub fn provide_multi_lane(
        &self,
        name: ServiceName,
        payload: MultiLanePayload,
    ) -> std::result::Result<MultiLaneServicePublication, MultiLanePublishError> {
        let (context, generation) = self
            .semantic_context()
            .map_err(|_| MultiLanePublishError::InactiveContext)?;
        context.provide_multi_lane_for_generation(
            name,
            payload,
            crate::gated::RegistrationGeneration::Exact(generation),
        )
    }
}

#[cfg(all(
    test,
    not(target_family = "wasm"),
    feature = "internal-api",
    feature = "experimental-foreign"
))]
mod lanes_invariant_tests {
    use super::*;
    use crate::capability::{PortableCallEnvelope, PortableCapabilityEndpoint};
    use crate::context::ForeignContextCapability;
    use crate::service::{
        PortableContract, PortableExecutionDomain, PortableServiceError, PortableServiceFailure,
        PortableValueNode, ValuePacket, portable_endpoint,
    };
    use crate::test_harness::{self as harness, cordis_test};
    use crate::{Context, Plugin, PreparedPlugin};
    use std::convert::Infallible;

    struct BoundHost(Arc<Mutex<Option<ForeignContextCapability>>>);
    impl Plugin for BoundHost {
        type Config = ();
        type Input = ();
        type PrepareError = Infallible;
        type ApplyError = Infallible;

        fn prepare(&self, (): ()) -> Result<(), Infallible> {
            Ok(())
        }

        async fn apply(&self, ctx: Context, (): &()) -> Result<(), Infallible> {
            let cap = ForeignContextCapability::capture(&ctx).unwrap();
            cap.bind_portable_execution_domain(PortableExecutionDomain::reentrant())
                .unwrap();
            *self.0.lock() = Some(cap);
            Ok(())
        }
    }

    cordis_test! {
        async fn pending_slot_guard_drop_wakes_parked_invocation_cleanup() {
            let (slot_guard, cleanup) = PortableServiceRef::make_spawned_invocation_cleanup(None);
            let mut exec = Box::pin(crate::effect::execute_cleanup(cleanup));
            assert!(
                futures::poll!(exec.as_mut()).is_pending(),
                "cleanup must park while PortableInvocationSlot is Pending"
            );
            drop(slot_guard);
            let outcome = exec.await.finish().await;
            assert!(outcome.is_none(), "dropping unstarted guard marks slot Done and wakes cleanup");
        }

        async fn value_only_endpoint_rejects_each_single_stream_half_and_tracks_waiting_receivers() {
            let root = Context::new();
            let slot = Arc::new(Mutex::new(None));
            let fiber = root
                .spawn(PreparedPlugin::from_input(BoundHost(Arc::clone(&slot)), ()))
                .await
                .unwrap();
            let foreign = slot.lock().clone().expect("bound capability");

            let cap_contract =
                PortableContract::new("cordis.test", "cap", "stream-probe", "1.0.0", [7u8; 32])
                    .unwrap();
            let endpoint: Arc<dyn PortableCapabilityEndpoint> =
                Arc::new(|req: ValuePacket| async move { Ok(req) });
            let owned = foreign
                .issue_portable_capability(cap_contract, endpoint)
                .unwrap();
            let borrowed = owned.borrow(&foreign).unwrap();

            let (tx1, mut rx1) = borrowed.open_stream(1).unwrap();
            {
                let mut pending_recv = Box::pin(rx1.recv());
                assert!(
                    futures::poll!(pending_recv.as_mut()).is_pending(),
                    "recv on empty stream must park and register WaitingReceiver"
                );
                assert_eq!(
                    foreign.portable_capability_snapshot().unwrap().waiting_receivers,
                    1
                );
            }
            assert_eq!(
                foreign.portable_capability_snapshot().unwrap().waiting_receivers,
                0,
                "dropping WaitingReceiver must decrement waiting_receivers"
            );

            let svc_name = ServiceName::new("cordis.test.value-only");
            let svc_contract =
                PortableContract::new("cordis.test", "svc", "value-only", "1.0.0", [8u8; 32])
                    .unwrap();
            let _pub = foreign
                .provide_portable(
                    svc_name.clone(),
                    svc_contract.clone(),
                    portable_endpoint(|req| Box::pin(async move { Ok(req) })),
                )
                .unwrap();
            let svc = foreign.try_portable(&svc_name, &svc_contract).unwrap();
            let unit_pkt = ValuePacket {
                root: 0,
                nodes: vec![PortableValueNode::Unit],
            };

            let sender_only = PortableCallEnvelope::new(unit_pkt.clone())
                .attach_stream_sender(tx1.stage_transfer());
            let err1 = svc
                .invoke_call(sender_only)
                .await
                .expect_err("sender-only envelope must be rejected by value-only endpoint");
            assert!(matches!(
                err1.error(),
                PortableServiceError::Provider(PortableServiceFailure { code, .. })
                    if code == "portable-claims-unsupported"
            ));
            drop(err1);
            rx1.close().await.unwrap();

            let (tx2, rx2) = borrowed.open_stream(1).unwrap();
            let receiver_only =
                PortableCallEnvelope::new(unit_pkt).attach_stream_receiver(rx2.stage_transfer());
            let err2 = svc
                .invoke_call(receiver_only)
                .await
                .expect_err("receiver-only envelope must be rejected by value-only endpoint");
            assert!(matches!(
                err2.error(),
                PortableServiceError::Provider(PortableServiceFailure { code, .. })
                    if code == "portable-claims-unsupported"
            ));
            drop(err2);
            drop(tx2);

            owned.release().await.unwrap();
            fiber.dispose().await.unwrap();
        }
    }
}
