//! Native Rust adapter for generated portable Service bindings.

use crate::ForeignContext;
use cordis_core::__internal::{ForeignContextCapability, capture_foreign_context};
use cordis_core::__internal::{
    PortableCallEnvelope, PortableCapabilityCleanup, PortableCapabilityEndpoint,
    PortableCapabilityEnvelope, PortableCapabilityError, PortableCapabilityOccurrenceId,
    PortableCapabilityOwned, PortableCapabilityRef, PortableCapabilitySnapshot,
    PortableCapabilityTransfer, PortableStartedOperation, PortableStreamReceiver,
    PortableStreamReceiverTransfer, PortableStreamSender, PortableStreamSenderTransfer,
    PortableTerminalOutcome, PortableTerminalReceipt,
};
use cordis_core::Context;
use cordis_core::event::{
    DispatchError, ListenerOptions, ListenerRegistration, ListenerRegistrationError,
    PortableAroundFailure, PortableEventContract, PortableEventFailure, PortableNext,
    PortableNextError, QueryOutcome, Routing,
};
use cordis_core::service::{
    PortableCallFailure, PortableContract, PortableServiceError, PortableServiceFailure,
    PortableServicePublication, PortableServiceRef, ServiceName, ValuePacket,
};
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

/// Move-only adapter cleanup attached to one exact native capability occurrence.
pub struct NativePortableCapabilityCleanup(PortableCapabilityCleanup);

impl NativePortableCapabilityCleanup {
    /// Construct cleanup executed inside Core's contained cleanup boundary.
    pub fn new<F, Fut, E>(cleanup: F) -> Self
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<(), E>> + Send,
        E: std::error::Error + Send + Sync + 'static,
    {
        Self(PortableCapabilityCleanup::new(cleanup))
    }
}

/// Generated native binding for one exact portable Event contract.
pub trait NativePortableEvent: Send + Sync + 'static {
    /// Generated native argument type.
    type Args: Send + 'static;
    /// Generated native output type.
    type Output: Send + 'static;

    /// Runtime-local semantic Event name.
    fn event_name() -> String;
    /// Exact argument packet identity.
    fn args_contract() -> PortableContract;
    /// Exact output packet identity.
    fn output_contract() -> PortableContract;
    /// Encode native arguments.
    fn encode_args(value: Self::Args) -> Result<ValuePacket, NativePortableCodecError>;
    /// Decode native arguments.
    fn decode_args(packet: ValuePacket) -> Result<Self::Args, NativePortableCodecError>;
    /// Encode native output.
    fn encode_output(value: Self::Output) -> Result<ValuePacket, NativePortableCodecError>;
    /// Decode native output.
    fn decode_output(packet: ValuePacket) -> Result<Self::Output, NativePortableCodecError>;
}

fn event_contract<E: NativePortableEvent>() -> PortableEventContract {
    PortableEventContract::new(E::event_name(), E::args_contract(), E::output_contract())
        .expect("generated native Event names are non-empty")
}

/// Failure from a generated native portable Event operation.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum NativePortableEventError {
    /// This extension implementation has no support for the requested listener role.
    #[error("unsupported native portable Event listener role")]
    UnsupportedListenerRole,
    /// The caller's exact generation no longer admits operations.
    #[error("stale portable Event generation")]
    StaleGeneration,
    /// Core refused listener registration.
    #[error(transparent)]
    Registration(#[from] ListenerRegistrationError),
    /// Core dispatch failed with its original classification and diagnostic.
    #[error(transparent)]
    Dispatch(#[from] DispatchError),
    /// A generated packet codec rejected a value.
    #[error(transparent)]
    Codec(#[from] NativePortableCodecError),
    /// The single-use Core continuation was stale, malformed, failed, or already consumed.
    #[error(transparent)]
    Next(#[from] PortableNextError),
}

fn around_failure(error: NativePortableEventError) -> PortableAroundFailure {
    match error {
        NativePortableEventError::Next(PortableNextError::Invocation(failure)) => {
            PortableAroundFailure::Invocation(failure)
        }
        NativePortableEventError::Codec(error) => {
            PortableAroundFailure::Domain(PortableEventFailure::from(error))
        }
        other => PortableAroundFailure::Domain(PortableEventFailure {
            code: "native-event".into(),
            message: other.to_string(),
        }),
    }
}

/// Typed generated view of one Core-owned portable continuation capability.
pub struct NativePortableNext<E> {
    inner: PortableNext,
    marker: PhantomData<fn() -> E>,
}

impl<E> Clone for NativePortableNext<E> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            marker: PhantomData,
        }
    }
}

impl<E: NativePortableEvent> NativePortableNext<E> {
    /// Invoke the remaining Core waterfall exactly once across all clones.
    pub async fn call(&self, args: E::Args) -> Result<E::Output, NativePortableEventError> {
        let args = E::encode_args(args)?;
        let output = self.inner.call(args).await?;
        Ok(E::decode_output(output)?)
    }
}

/// Generated native Event operations over Core's authoritative EventStore.
pub trait NativePortableEventContextExt {
    /// Register one query responder with the original Core listener options.
    fn on_native_query<E, Handler, Output>(
        &self,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        E: NativePortableEvent,
        Handler: Fn(E::Args) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<Option<E::Output>, PortableEventFailure>> + Send + 'static;

    /// Register one generated portable observer.
    fn on_native_observer<E, Handler, Output>(
        &self,
        _options: ListenerOptions,
        _handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        E: NativePortableEvent,
        Handler: Fn(E::Args) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<(), PortableEventFailure>> + Send + 'static,
    {
        Err(NativePortableEventError::UnsupportedListenerRole)
    }

    /// Register one generated portable mapper.
    fn on_native_mapper<E, Handler, Output>(
        &self,
        _options: ListenerOptions,
        _handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        E: NativePortableEvent,
        Handler: Fn(E::Args) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<E::Args, PortableEventFailure>> + Send + 'static,
    {
        Err(NativePortableEventError::UnsupportedListenerRole)
    }

    /// Query through the original Core listener order and claim rules.
    fn query_native<E: NativePortableEvent>(
        &self,
        args: E::Args,
    ) -> crate::ExecutorFuture<'_, Result<QueryOutcome<E::Output>, NativePortableEventError>> {
        self.query_native_routed::<E>(Routing::Unscoped, args)
    }

    /// Query using an explicit Core Scope routing policy.
    fn query_native_routed<E: NativePortableEvent>(
        &self,
        routing: Routing,
        args: E::Args,
    ) -> crate::ExecutorFuture<'_, Result<QueryOutcome<E::Output>, NativePortableEventError>>;

    /// Register one Around listener with an opaque single-use Core continuation.
    fn on_native_around<E, Handler, Output>(
        &self,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        E: NativePortableEvent,
        Handler: Fn(E::Args, NativePortableNext<E>) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<E::Output, NativePortableEventError>> + Send + 'static;

    /// Run the original Core waterfall with one generated native tail.
    fn waterfall_native<E, Tail, Output>(
        &self,
        args: E::Args,
        tail: Tail,
    ) -> crate::ExecutorFuture<'_, Result<E::Output, NativePortableEventError>>
    where
        E: NativePortableEvent,
        Tail: FnOnce(E::Args) -> Output + Send + 'static,
        Output: Future<Output = Result<E::Output, PortableEventFailure>> + Send + 'static,
    {
        self.waterfall_native_routed::<E, _, _>(Routing::Unscoped, args, tail)
    }
    /// Run a waterfall with explicit Core Scope routing.
    fn waterfall_native_routed<E, Tail, Output>(
        &self,
        routing: Routing,
        args: E::Args,
        tail: Tail,
    ) -> crate::ExecutorFuture<'_, Result<E::Output, NativePortableEventError>>
    where
        E: NativePortableEvent,
        Tail: FnOnce(E::Args) -> Output + Send + 'static,
        Output: Future<Output = Result<E::Output, PortableEventFailure>> + Send + 'static;
}

fn on_native_query<E, Handler, Output>(
    capability: &ForeignContextCapability,
    options: ListenerOptions,
    handler: Handler,
) -> Result<ListenerRegistration, NativePortableEventError>
where
    E: NativePortableEvent,
    Handler: Fn(E::Args) -> Output + Send + Sync + 'static,
    Output: Future<Output = Result<Option<E::Output>, PortableEventFailure>> + Send + 'static,
{
    let handler = Arc::new(handler);
    capability
        .enter()
        .map_err(|_| NativePortableEventError::StaleGeneration)?
        .on_portable_query(
            event_contract::<E>(),
            Arc::new(move |packet: ValuePacket| {
                let handler = handler.clone();
                async move {
                    let args = E::decode_args(packet).map_err(PortableEventFailure::from)?;
                    let output = handler(args).await?;
                    output
                        .map(E::encode_output)
                        .transpose()
                        .map_err(PortableEventFailure::from)
                }
            }),
            options,
        )
        .map_err(NativePortableEventError::Registration)
}

fn on_native_observer<E, Handler, Output>(
    capability: &ForeignContextCapability,
    options: ListenerOptions,
    handler: Handler,
) -> Result<ListenerRegistration, NativePortableEventError>
where
    E: NativePortableEvent,
    Handler: Fn(E::Args) -> Output + Send + Sync + 'static,
    Output: Future<Output = Result<(), PortableEventFailure>> + Send + 'static,
{
    let handler = Arc::new(handler);
    capability
        .enter()
        .map_err(|_| NativePortableEventError::StaleGeneration)?
        .on_portable_observer(
            event_contract::<E>(),
            Arc::new(move |packet: ValuePacket| {
                let handler = handler.clone();
                async move {
                    let args = E::decode_args(packet).map_err(PortableEventFailure::from)?;
                    handler(args).await?;
                    Ok(None)
                }
            }),
            options,
        )
        .map_err(NativePortableEventError::Registration)
}

fn on_native_mapper<E, Handler, Output>(
    capability: &ForeignContextCapability,
    options: ListenerOptions,
    handler: Handler,
) -> Result<ListenerRegistration, NativePortableEventError>
where
    E: NativePortableEvent,
    Handler: Fn(E::Args) -> Output + Send + Sync + 'static,
    Output: Future<Output = Result<E::Args, PortableEventFailure>> + Send + 'static,
{
    let handler = Arc::new(handler);
    capability
        .enter()
        .map_err(|_| NativePortableEventError::StaleGeneration)?
        .on_portable_mapper(
            event_contract::<E>(),
            Arc::new(move |packet: ValuePacket| {
                let handler = handler.clone();
                async move {
                    let args = E::decode_args(packet).map_err(PortableEventFailure::from)?;
                    let output = handler(args).await?;
                    E::encode_args(output)
                        .map(Some)
                        .map_err(PortableEventFailure::from)
                }
            }),
            options,
        )
        .map_err(NativePortableEventError::Registration)
}

fn query_native<E: NativePortableEvent>(
    capability: ForeignContextCapability,
    routing: Routing,
    args: E::Args,
) -> crate::ExecutorFuture<'static, Result<QueryOutcome<E::Output>, NativePortableEventError>> {
    let encoded = E::encode_args(args);
    Box::pin(async move {
        let args = encoded?;
        let result = capability
            .enter()
            .map_err(|_| NativePortableEventError::StaleGeneration)?
            .query_portable(event_contract::<E>(), routing, args)
            .await
            .map_err(|_| NativePortableEventError::StaleGeneration)?
            .map_err(NativePortableEventError::Dispatch)?;
        match result {
            QueryOutcome::Miss => Ok(QueryOutcome::Miss),
            QueryOutcome::Answer(output) => Ok(QueryOutcome::Answer(E::decode_output(output)?)),
        }
    })
}

fn on_native_around<E, Handler, Output>(
    capability: &ForeignContextCapability,
    options: ListenerOptions,
    handler: Handler,
) -> Result<ListenerRegistration, NativePortableEventError>
where
    E: NativePortableEvent,
    Handler: Fn(E::Args, NativePortableNext<E>) -> Output + Send + Sync + 'static,
    Output: Future<Output = Result<E::Output, NativePortableEventError>> + Send + 'static,
{
    let handler = Arc::new(handler);
    capability
        .enter()
        .map_err(|_| NativePortableEventError::StaleGeneration)?
        .on_portable_around(
            event_contract::<E>(),
            Arc::new(move |packet: ValuePacket, next: PortableNext| {
                let handler = handler.clone();
                async move {
                    let args = E::decode_args(packet)
                        .map_err(PortableEventFailure::from)
                        .map_err(PortableAroundFailure::Domain)?;
                    let output = handler(
                        args,
                        NativePortableNext {
                            inner: next,
                            marker: PhantomData,
                        },
                    )
                    .await
                    .map_err(around_failure)?;
                    E::encode_output(output)
                        .map_err(NativePortableEventError::from)
                        .map_err(around_failure)
                }
            }),
            options,
        )
        .map_err(NativePortableEventError::Registration)
}

fn waterfall_native<E, Tail, Output>(
    capability: ForeignContextCapability,
    routing: Routing,
    args: E::Args,
    tail: Tail,
) -> crate::ExecutorFuture<'static, Result<E::Output, NativePortableEventError>>
where
    E: NativePortableEvent,
    Tail: FnOnce(E::Args) -> Output + Send + 'static,
    Output: Future<Output = Result<E::Output, PortableEventFailure>> + Send + 'static,
{
    let encoded = E::encode_args(args);
    Box::pin(async move {
        let args = encoded?;
        let output = capability
            .enter()
            .map_err(|_| NativePortableEventError::StaleGeneration)?
            .waterfall_portable(
                event_contract::<E>(),
                routing,
                args,
                move |packet| async move {
                    let args = E::decode_args(packet)
                        .map_err(PortableEventFailure::from)
                        .map_err(cordis_core::event::PortableAroundFailure::Domain)?;
                    let output = tail(args)
                        .await
                        .map_err(cordis_core::event::PortableAroundFailure::Domain)?;
                    E::encode_output(output)
                        .map_err(PortableEventFailure::from)
                        .map_err(cordis_core::event::PortableAroundFailure::Domain)
                },
            )
            .await
            .map_err(|_| NativePortableEventError::StaleGeneration)?
            .map_err(NativePortableEventError::Dispatch)?;
        Ok(E::decode_output(output)?)
    })
}

impl NativePortableEventContextExt for ForeignContext {
    fn on_native_query<E, Handler, Output>(
        &self,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        E: NativePortableEvent,
        Handler: Fn(E::Args) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<Option<E::Output>, PortableEventFailure>> + Send + 'static,
    {
        on_native_query::<E, _, _>(self.capability(), options, handler)
    }

    fn on_native_observer<E, Handler, Output>(
        &self,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        E: NativePortableEvent,
        Handler: Fn(E::Args) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<(), PortableEventFailure>> + Send + 'static,
    {
        on_native_observer::<E, _, _>(self.capability(), options, handler)
    }

    fn on_native_mapper<E, Handler, Output>(
        &self,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        E: NativePortableEvent,
        Handler: Fn(E::Args) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<E::Args, PortableEventFailure>> + Send + 'static,
    {
        on_native_mapper::<E, _, _>(self.capability(), options, handler)
    }

    fn query_native_routed<E: NativePortableEvent>(
        &self,
        routing: Routing,
        args: E::Args,
    ) -> crate::ExecutorFuture<'_, Result<QueryOutcome<E::Output>, NativePortableEventError>> {
        query_native::<E>(self.capability().clone(), routing, args)
    }

    fn on_native_around<E, Handler, Output>(
        &self,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        E: NativePortableEvent,
        Handler: Fn(E::Args, NativePortableNext<E>) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<E::Output, NativePortableEventError>> + Send + 'static,
    {
        on_native_around::<E, _, _>(self.capability(), options, handler)
    }

    fn waterfall_native_routed<E, Tail, Output>(
        &self,
        routing: Routing,
        args: E::Args,
        tail: Tail,
    ) -> crate::ExecutorFuture<'_, Result<E::Output, NativePortableEventError>>
    where
        E: NativePortableEvent,
        Tail: FnOnce(E::Args) -> Output + Send + 'static,
        Output: Future<Output = Result<E::Output, PortableEventFailure>> + Send + 'static,
    {
        waterfall_native::<E, _, _>(self.capability().clone(), routing, args, tail)
    }
}

impl NativePortableEventContextExt for Context {
    fn on_native_query<E, Handler, Output>(
        &self,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        E: NativePortableEvent,
        Handler: Fn(E::Args) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<Option<E::Output>, PortableEventFailure>> + Send + 'static,
    {
        let capability =
            capture_foreign_context(self).map_err(|_| NativePortableEventError::StaleGeneration)?;
        on_native_query::<E, _, _>(&capability, options, handler)
    }

    fn on_native_observer<E, Handler, Output>(
        &self,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        E: NativePortableEvent,
        Handler: Fn(E::Args) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<(), PortableEventFailure>> + Send + 'static,
    {
        let capability =
            capture_foreign_context(self).map_err(|_| NativePortableEventError::StaleGeneration)?;
        on_native_observer::<E, _, _>(&capability, options, handler)
    }

    fn on_native_mapper<E, Handler, Output>(
        &self,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        E: NativePortableEvent,
        Handler: Fn(E::Args) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<E::Args, PortableEventFailure>> + Send + 'static,
    {
        let capability =
            capture_foreign_context(self).map_err(|_| NativePortableEventError::StaleGeneration)?;
        on_native_mapper::<E, _, _>(&capability, options, handler)
    }

    fn query_native_routed<E: NativePortableEvent>(
        &self,
        routing: Routing,
        args: E::Args,
    ) -> crate::ExecutorFuture<'_, Result<QueryOutcome<E::Output>, NativePortableEventError>> {
        let capability =
            capture_foreign_context(self).map_err(|_| NativePortableEventError::StaleGeneration);
        match capability {
            Ok(capability) => query_native::<E>(capability, routing, args),
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }

    fn on_native_around<E, Handler, Output>(
        &self,
        options: ListenerOptions,
        handler: Handler,
    ) -> Result<ListenerRegistration, NativePortableEventError>
    where
        E: NativePortableEvent,
        Handler: Fn(E::Args, NativePortableNext<E>) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<E::Output, NativePortableEventError>> + Send + 'static,
    {
        let capability =
            capture_foreign_context(self).map_err(|_| NativePortableEventError::StaleGeneration)?;
        on_native_around::<E, _, _>(&capability, options, handler)
    }

    fn waterfall_native_routed<E, Tail, Output>(
        &self,
        routing: Routing,
        args: E::Args,
        tail: Tail,
    ) -> crate::ExecutorFuture<'_, Result<E::Output, NativePortableEventError>>
    where
        E: NativePortableEvent,
        Tail: FnOnce(E::Args) -> Output + Send + 'static,
        Output: Future<Output = Result<E::Output, PortableEventFailure>> + Send + 'static,
    {
        let capability =
            capture_foreign_context(self).map_err(|_| NativePortableEventError::StaleGeneration);
        match capability {
            Ok(capability) => waterfall_native::<E, _, _>(capability, routing, args, tail),
            Err(error) => Box::pin(async move { Err(error) }),
        }
    }
}

/// One generated native binding for an exact portable Service contract.
///
/// Code generators own the typed request/response vocabulary and the exact
/// packet codec. The adapter does not infer schemas, serialize through JSON,
/// or convert another Service identity implicitly.
pub trait NativePortableService: Send + Sync + 'static {
    /// Native request type generated for this contract.
    type Request: Send + 'static;
    /// Native response type generated for this contract.
    type Response: Send + 'static;

    /// Exact Runtime Service name.
    fn service_name() -> ServiceName;
    /// Exact versioned portable contract identity.
    fn contract() -> PortableContract;
    /// Encode one native request into the contract's packet vocabulary.
    fn encode_request(request: Self::Request) -> Result<ValuePacket, NativePortableCodecError>;
    /// Decode one request after Core has validated the packet graph.
    fn decode_request(packet: ValuePacket) -> Result<Self::Request, NativePortableCodecError>;
    /// Encode one native response into the contract's packet vocabulary.
    fn encode_response(response: Self::Response) -> Result<ValuePacket, NativePortableCodecError>;
    /// Decode one response after Core has validated the packet graph.
    fn decode_response(packet: ValuePacket) -> Result<Self::Response, NativePortableCodecError>;
}

/// Generated native contract for a capability-bearing call.
pub trait NativePortableCallService: NativePortableService {
    /// Exact owned-transfer contracts, in generated parameter order.
    fn transfer_contracts() -> Vec<PortableContract>;
    /// Exact borrowed contracts, in generated parameter order.
    fn borrow_contracts() -> Vec<PortableContract>;
    /// Exact number of move-only stream sender halves in generated order.
    fn stream_sender_count() -> usize {
        0
    }
    /// Exact number of move-only stream receiver halves in generated order.
    fn stream_receiver_count() -> usize {
        0
    }
}

/// One generated native request with Core-admitted move-only claims.
pub struct NativePortableAdmittedCall<S: NativePortableService> {
    /// Decoded generated request.
    pub request: S::Request,
    /// Destination-owned exact capability claims.
    pub owned: Vec<PortableCapabilityOwned>,
    /// Destination-bound exact capability borrows.
    pub borrowed: Vec<PortableCapabilityRef>,
    /// Destination-owned stream sender halves in generated parameter order.
    pub senders: Vec<PortableStreamSender>,
    /// Destination-owned stream receiver halves in generated parameter order.
    pub receivers: Vec<PortableStreamReceiver>,
}

/// Contract-defined packet codec failure from a generated native binding.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("{code}: {message}")]
pub struct NativePortableCodecError {
    /// Stable generated contract error code.
    pub code: String,
    /// Human-readable generated diagnostic.
    pub message: String,
}

impl From<NativePortableCodecError> for PortableServiceFailure {
    fn from(error: NativePortableCodecError) -> Self {
        Self {
            code: error.code,
            message: error.message,
            receipt: None,
            status: None,
        }
    }
}

impl From<NativePortableCodecError> for PortableEventFailure {
    fn from(error: NativePortableCodecError) -> Self {
        Self {
            code: error.code,
            message: error.message,
        }
    }
}

/// Failure from a typed native portable Service call.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NativePortableCallError {
    /// Core refused or failed the exact portable Service operation.
    #[error(transparent)]
    Core(#[from] PortableServiceError),
    /// The generated native binding rejected a local request or remote response.
    #[error(transparent)]
    Codec(#[from] NativePortableCodecError),
}

/// Exact-occurrence typed client produced by a generated native binding.
pub struct NativePortableServiceRef<S> {
    inner: PortableServiceRef,
    marker: PhantomData<fn() -> S>,
}

impl<S> std::fmt::Debug for NativePortableServiceRef<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativePortableServiceRef")
            .field("inner", &self.inner)
            .finish_non_exhaustive()
    }
}

impl<S: NativePortableService> NativePortableServiceRef<S> {
    /// Invoke the exact retained Core occurrence through the generated codec.
    pub async fn invoke(
        &self,
        request: S::Request,
    ) -> Result<S::Response, NativePortableCallError> {
        let request = S::encode_request(request)?;
        let response = self.inner.invoke(request).await?;
        Ok(S::decode_response(response)?)
    }

    /// Invoke a generated capability-bearing call envelope.
    #[allow(
        clippy::result_large_err,
        reason = "The call failure carries move-only recovery for pre-admission refusal."
    )]
    pub async fn invoke_call(
        &self,
        envelope: PortableCallEnvelope,
    ) -> Result<S::Response, NativePortableEnvelopeCallFailure> {
        let response = self
            .inner
            .invoke_call(envelope)
            .await
            .map_err(|inner| NativePortableEnvelopeCallFailure { inner })?;
        S::decode_response(response).map_err(|error| NativePortableEnvelopeCallFailure {
            inner: PortableCallFailure::post_commit(PortableServiceError::Provider(error.into())),
        })
    }
}

/// Native call failure preserving a pre-commit Core envelope for retry.
pub struct NativePortableEnvelopeCallFailure {
    inner: PortableCallFailure,
}

impl NativePortableEnvelopeCallFailure {
    /// Recover the Core error and any intact pre-commit envelope.
    pub fn into_parts(self) -> (PortableServiceError, Option<PortableCallEnvelope>) {
        self.inner.into_parts()
    }
}

/// Generated native portable operations available on a Cordis Context.
///
/// The implementation captures only Core's exact-generation capability. It
/// does not create a native registry, dispatcher, or availability table.
pub trait NativePortableContextExt {
    /// Publish a typed native handler through Core's portable Service occurrence.
    fn provide_native<S, Handler, Output>(
        &self,
        handler: Handler,
    ) -> Result<PortableServicePublication, PortableServiceError>
    where
        S: NativePortableService,
        Handler: Fn(S::Request) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<S::Response, PortableServiceFailure>> + Send + 'static;

    /// Publish a generated capability-bearing native handler.
    fn provide_native_call<S, Handler, Output>(
        &self,
        handler: Handler,
    ) -> Result<PortableServicePublication, PortableServiceError>
    where
        S: NativePortableCallService,
        Handler: Fn(NativePortableAdmittedCall<S>) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<S::Response, PortableServiceFailure>> + Send + 'static;

    /// Resolve one exact portable occurrence as a typed generated native client.
    fn try_native<S: NativePortableService>(
        &self,
    ) -> Result<NativePortableServiceRef<S>, PortableServiceError>;
}

fn endpoint<S, Handler, Output>(
    handler: Handler,
) -> Arc<dyn cordis_core::service::PortableServiceEndpoint>
where
    S: NativePortableService,
    Handler: Fn(S::Request) -> Output + Send + Sync + 'static,
    Output: Future<Output = Result<S::Response, PortableServiceFailure>> + Send + 'static,
{
    let handler = Arc::new(handler);
    cordis_core::__internal::portable_endpoint(move |packet: ValuePacket| {
        let handler = handler.clone();
        async move {
            let request = S::decode_request(packet).map_err(PortableServiceFailure::from)?;
            let response = handler(request).await?;
            S::encode_response(response).map_err(PortableServiceFailure::from)
        }
    })
}

struct NativeCallEndpoint<S, Handler> {
    handler: Arc<Handler>,
    marker: PhantomData<fn() -> S>,
}

impl<S, Handler, Output> cordis_core::service::PortableServiceEndpoint
    for NativeCallEndpoint<S, Handler>
where
    S: NativePortableCallService,
    Handler: Fn(NativePortableAdmittedCall<S>) -> Output + Send + Sync + 'static,
    Output: Future<Output = Result<S::Response, PortableServiceFailure>> + Send + 'static,
{
    fn invoke(&self, _request: ValuePacket) -> cordis_core::service::PortableServiceFuture {
        Box::pin(async {
            Err(PortableServiceFailure {
                code: "capability-call-required".into(),
                message: "generated endpoint requires its capability call envelope".into(),
                receipt: None,
                status: None,
            })
        })
    }

    fn reserve_call(
        &self,
        envelope: &PortableCallEnvelope,
    ) -> Result<cordis_core::service::PortableCallReservation, PortableServiceFailure> {
        let transfers = S::transfer_contracts();
        let borrows = S::borrow_contracts();
        if !envelope.transfer_contracts().eq(transfers.iter())
            || !envelope.borrow_contracts().eq(borrows.iter())
            || envelope.stream_sender_count() != S::stream_sender_count()
            || envelope.stream_receiver_count() != S::stream_receiver_count()
        {
            return Err(PortableServiceFailure {
                code: "capability-shape-mismatch".into(),
                message: "call claims do not match the generated contract".into(),
                receipt: None,
                status: None,
            });
        }
        let handler = self.handler.clone();
        Ok(cordis_core::service::PortableCallReservation::new(
            move |call| {
                Box::pin(async move {
                    let (packet, owned, borrowed, senders, receivers) = call.into_parts();
                    let request =
                        S::decode_request(packet).map_err(PortableServiceFailure::from)?;
                    let response = handler(NativePortableAdmittedCall {
                        request,
                        owned,
                        borrowed,
                        senders,
                        receivers,
                    })
                    .await?;
                    S::encode_response(response).map_err(PortableServiceFailure::from)
                })
            },
        ))
    }
}

fn call_endpoint<S, Handler, Output>(
    handler: Handler,
) -> Arc<dyn cordis_core::service::PortableServiceEndpoint>
where
    S: NativePortableCallService,
    Handler: Fn(NativePortableAdmittedCall<S>) -> Output + Send + Sync + 'static,
    Output: Future<Output = Result<S::Response, PortableServiceFailure>> + Send + 'static,
{
    Arc::new(NativeCallEndpoint::<S, Handler> {
        handler: Arc::new(handler),
        marker: PhantomData,
    })
}

fn typed_ref<S: NativePortableService>(inner: PortableServiceRef) -> NativePortableServiceRef<S> {
    NativePortableServiceRef {
        inner,
        marker: PhantomData,
    }
}

fn ensure_native_service_domain(
    capability: &ForeignContextCapability,
) -> Result<(), PortableServiceError> {
    capability
        .ensure_reentrant_execution_domain()
        .map_err(|error| match error {
            PortableCapabilityError::ExecutionDomainBindingConflict => {
                PortableServiceError::ExecutionDomainBindingConflict
            }
            _ => PortableServiceError::StaleGeneration,
        })
}

impl NativePortableContextExt for Context {
    fn provide_native<S, Handler, Output>(
        &self,
        handler: Handler,
    ) -> Result<PortableServicePublication, PortableServiceError>
    where
        S: NativePortableService,
        Handler: Fn(S::Request) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<S::Response, PortableServiceFailure>> + Send + 'static,
    {
        let context =
            capture_foreign_context(self).map_err(|_| PortableServiceError::StaleGeneration)?;
        ensure_native_service_domain(&context)?;
        context.provide_portable(
            S::service_name(),
            S::contract(),
            endpoint::<S, _, _>(handler),
        )
    }

    fn provide_native_call<S, Handler, Output>(
        &self,
        handler: Handler,
    ) -> Result<PortableServicePublication, PortableServiceError>
    where
        S: NativePortableCallService,
        Handler: Fn(NativePortableAdmittedCall<S>) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<S::Response, PortableServiceFailure>> + Send + 'static,
    {
        let context =
            capture_foreign_context(self).map_err(|_| PortableServiceError::StaleGeneration)?;
        ensure_native_service_domain(&context)?;
        context.provide_portable(
            S::service_name(),
            S::contract(),
            call_endpoint::<S, _, _>(handler),
        )
    }

    fn try_native<S: NativePortableService>(
        &self,
    ) -> Result<NativePortableServiceRef<S>, PortableServiceError> {
        let context =
            capture_foreign_context(self).map_err(|_| PortableServiceError::StaleGeneration)?;
        context
            .ensure_portable_execution_domain()
            .map_err(|_| PortableServiceError::StaleGeneration)?;
        let inner = context.try_portable(&S::service_name(), &S::contract())?;
        Ok(typed_ref(inner))
    }
}

impl NativePortableContextExt for ForeignContext {
    fn provide_native<S, Handler, Output>(
        &self,
        handler: Handler,
    ) -> Result<PortableServicePublication, PortableServiceError>
    where
        S: NativePortableService,
        Handler: Fn(S::Request) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<S::Response, PortableServiceFailure>> + Send + 'static,
    {
        ensure_native_service_domain(self.capability())?;
        self.provide_portable(
            S::service_name(),
            S::contract(),
            endpoint::<S, _, _>(handler),
        )
    }

    fn provide_native_call<S, Handler, Output>(
        &self,
        handler: Handler,
    ) -> Result<PortableServicePublication, PortableServiceError>
    where
        S: NativePortableCallService,
        Handler: Fn(NativePortableAdmittedCall<S>) -> Output + Send + Sync + 'static,
        Output: Future<Output = Result<S::Response, PortableServiceFailure>> + Send + 'static,
    {
        ensure_native_service_domain(self.capability())?;
        self.provide_portable(
            S::service_name(),
            S::contract(),
            call_endpoint::<S, _, _>(handler),
        )
    }

    fn try_native<S: NativePortableService>(
        &self,
    ) -> Result<NativePortableServiceRef<S>, PortableServiceError> {
        self.capability()
            .ensure_portable_execution_domain()
            .map_err(|_| PortableServiceError::StaleGeneration)?;
        Ok(typed_ref(
            self.try_portable(&S::service_name(), &S::contract())?,
        ))
    }
}

/// Generated native binding contract for one portable capability.
pub trait NativePortableCapability: Send + Sync + 'static {
    /// Generated native request type.
    type Request: Send + 'static;
    /// Generated native response type.
    type Response: Send + 'static;
    /// Generated native stream-item type.
    type StreamItem: Send + 'static;
    /// Exact versioned capability contract.
    fn contract() -> PortableContract;
    /// Encode one native request without implicit conversion.
    fn encode_request(request: Self::Request) -> ValuePacket;
    /// Decode one validated request packet.
    fn decode_request(packet: ValuePacket) -> Result<Self::Request, NativePortableCapabilityError>;
    /// Encode one native response without implicit conversion.
    fn encode_response(response: Self::Response) -> ValuePacket;
    /// Decode one validated response packet.
    fn decode_response(
        packet: ValuePacket,
    ) -> Result<Self::Response, NativePortableCapabilityError>;
    /// Encode one native stream item.
    fn encode_stream_item(item: Self::StreamItem) -> ValuePacket;
    /// Decode one validated stream item.
    fn decode_stream_item(
        packet: ValuePacket,
    ) -> Result<Self::StreamItem, NativePortableCapabilityError>;
}

#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
/// Failure reported by a generated native capability binding.
pub enum NativePortableCapabilityError {
    /// Generated codec rejected the exact packet shape.
    #[error("portable capability codec error: {0}")]
    Codec(String),
    /// Core rejected or terminated the capability operation.
    #[error(transparent)]
    Core(#[from] PortableCapabilityError),
}

/// Generated native owner for one move-only capability claim.
pub struct NativePortableCapabilityOwned<C> {
    inner: PortableCapabilityOwned,
    _contract: PhantomData<fn() -> C>,
}

impl<C: NativePortableCapability> NativePortableCapabilityOwned<C> {
    /// Correlation-only Core occurrence identity.
    pub fn occurrence(&self) -> PortableCapabilityOccurrenceId {
        self.inner.occurrence()
    }
    /// Move this claim into a generated transfer envelope.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns the original move-only owner."
    )]
    pub fn into_envelope(
        self,
        value: ValuePacket,
    ) -> Result<NativePortableCapabilityEnvelope<C>, NativePortableCapabilityIntoEnvelopeFailure<C>>
    {
        match self.inner.into_envelope(value) {
            Ok(inner) => Ok(NativePortableCapabilityEnvelope {
                inner,
                _contract: PhantomData,
            }),
            Err(failure) => {
                let (error, owner) = failure.into_parts();
                Err(NativePortableCapabilityIntoEnvelopeFailure {
                    error: NativePortableCapabilityError::Core(error),
                    owner: NativePortableCapabilityOwned {
                        inner: owner,
                        _contract: PhantomData,
                    },
                })
            }
        }
    }
    /// Stage an owned claim for an exact destination-generation commit.
    pub fn stage_transfer(self, value: ValuePacket) -> NativePortableCapabilityTransfer<C> {
        NativePortableCapabilityTransfer {
            inner: self.inner.stage_transfer(value),
            _contract: PhantomData,
        }
    }

    /// Stage this generated owner for a capability-bearing Service call.
    pub fn stage_call_transfer(self) -> PortableCapabilityTransfer {
        self.inner.stage_call_transfer()
    }

    /// Stage a non-owning claim for a capability-bearing Service call.
    pub fn stage_call_borrow(&self) -> cordis_core::__internal::PortableCapabilityBorrowClaim {
        self.inner.stage_borrow()
    }
    /// Borrow this occurrence for one exact consumer generation.
    pub fn borrow(
        &self,
        consumer: &ForeignContext,
    ) -> Result<NativePortableCapabilityRef<C>, NativePortableCapabilityError> {
        match consumer.capability().ensure_reentrant_execution_domain() {
            Ok(()) | Err(PortableCapabilityError::StaleGeneration) => {}
            Err(error) => return Err(error.into()),
        }
        Ok(NativePortableCapabilityRef {
            inner: self.inner.borrow(consumer.capability())?,
            _contract: PhantomData,
        })
    }
    /// Explicitly release this occurrence before provider teardown.
    pub async fn release(self) -> Result<(), NativePortableCapabilityError> {
        Ok(self.inner.release().await?)
    }
}

/// Refused generated initial envelope conversion with its owner intact.
pub struct NativePortableCapabilityIntoEnvelopeFailure<C> {
    error: NativePortableCapabilityError,
    owner: NativePortableCapabilityOwned<C>,
}

impl<C> std::fmt::Debug for NativePortableCapabilityIntoEnvelopeFailure<C> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativePortableCapabilityIntoEnvelopeFailure")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl<C> NativePortableCapabilityIntoEnvelopeFailure<C> {
    /// Exact Core refusal classification.
    pub fn error(&self) -> &NativePortableCapabilityError {
        &self.error
    }
    /// Recover the unrotated owner claim.
    pub fn into_parts(
        self,
    ) -> (
        NativePortableCapabilityError,
        NativePortableCapabilityOwned<C>,
    ) {
        (self.error, self.owner)
    }
}

/// Generated cross-executor transfer staged without changing Core ownership.
pub struct NativePortableCapabilityTransfer<C> {
    inner: PortableCapabilityTransfer,
    _contract: PhantomData<fn() -> C>,
}

/// Generated read-only terminal receipt with no lifecycle authority.
#[derive(Clone)]
pub struct NativePortableTerminalReceipt(PortableTerminalReceipt);

impl NativePortableTerminalReceipt {
    /// Wait for the exact Core cleanup outcome.
    pub async fn wait(self) -> Result<(), NativePortableCapabilityError> {
        Ok(self.0.wait().await?)
    }
    /// Wait and return Core's retained winner and contender count.
    pub async fn wait_outcome(
        self,
    ) -> Result<PortableTerminalOutcome, NativePortableCapabilityError> {
        Ok(self.0.wait_outcome().await?)
    }
}

/// Refused generated transfer together with the unchanged staged owner.
pub struct NativePortableCapabilityTransferFailure<C> {
    error: NativePortableCapabilityError,
    transfer: NativePortableCapabilityTransfer<C>,
}

impl<C: NativePortableCapability> NativePortableCapabilityTransferFailure<C> {
    /// Exact refusal classification.
    pub fn error(&self) -> &NativePortableCapabilityError {
        &self.error
    }
    /// Recover the refusal and unchanged transfer for source rollback.
    pub fn into_parts(
        self,
    ) -> (
        NativePortableCapabilityError,
        NativePortableCapabilityTransfer<C>,
    ) {
        (self.error, self.transfer)
    }
}

impl<C: NativePortableCapability> NativePortableCapabilityTransfer<C> {
    /// Obtain a read-only cleanup receipt before dropping this transfer.
    pub fn completion_receipt(&self) -> NativePortableTerminalReceipt {
        NativePortableTerminalReceipt(self.inner.completion_receipt())
    }
    /// Atomically rotate ownership into one exact destination generation.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns the intact transfer for rollback."
    )]
    pub fn commit(
        self,
        destination: &ForeignContext,
    ) -> Result<
        (ValuePacket, NativePortableCapabilityOwned<C>),
        NativePortableCapabilityTransferFailure<C>,
    > {
        if let Err(error) = destination.capability().ensure_reentrant_execution_domain()
            && error != PortableCapabilityError::StaleGeneration
        {
            return Err(NativePortableCapabilityTransferFailure {
                error: error.into(),
                transfer: self,
            });
        }
        match destination.accept_portable_capability_transfer(self.inner, &C::contract()) {
            Ok((value, inner)) => Ok((
                value,
                NativePortableCapabilityOwned {
                    inner,
                    _contract: PhantomData,
                },
            )),
            Err(failure) => {
                let (error, transfer) = failure.into_parts();
                Err(NativePortableCapabilityTransferFailure {
                    error: NativePortableCapabilityError::Core(error),
                    transfer: NativePortableCapabilityTransfer {
                        inner: transfer,
                        _contract: PhantomData,
                    },
                })
            }
        }
    }

    /// Restore the staged source representation without rotating ownership.
    pub fn rollback(self) -> (ValuePacket, NativePortableCapabilityOwned<C>) {
        let (value, inner) = self.inner.rollback();
        (
            value,
            NativePortableCapabilityOwned {
                inner,
                _contract: PhantomData,
            },
        )
    }
}

/// Generated non-cloneable transfer envelope.
pub struct NativePortableCapabilityEnvelope<C> {
    inner: PortableCapabilityEnvelope,
    _contract: PhantomData<fn() -> C>,
}

/// Refused generated attachment with both move-only inputs intact.
pub struct NativePortableCapabilityEnvelopeAttachFailure<C> {
    error: NativePortableCapabilityError,
    envelope: NativePortableCapabilityEnvelope<C>,
    claim: NativePortableCapabilityOwned<C>,
}

impl<C> std::fmt::Debug for NativePortableCapabilityEnvelopeAttachFailure<C> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativePortableCapabilityEnvelopeAttachFailure")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl<C> NativePortableCapabilityEnvelopeAttachFailure<C> {
    /// Exact Core refusal classification.
    pub fn error(&self) -> &NativePortableCapabilityError {
        &self.error
    }
    /// Recover the unchanged envelope and unattached owner claim.
    pub fn into_parts(
        self,
    ) -> (
        NativePortableCapabilityError,
        NativePortableCapabilityEnvelope<C>,
        NativePortableCapabilityOwned<C>,
    ) {
        (self.error, self.envelope, self.claim)
    }
}

/// Refused generated consumption with its envelope intact.
pub struct NativePortableCapabilityEnvelopeTakeFailure<C> {
    error: NativePortableCapabilityError,
    envelope: NativePortableCapabilityEnvelope<C>,
}

impl<C> std::fmt::Debug for NativePortableCapabilityEnvelopeTakeFailure<C> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("NativePortableCapabilityEnvelopeTakeFailure")
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl<C> NativePortableCapabilityEnvelopeTakeFailure<C> {
    /// Exact Core refusal classification.
    pub fn error(&self) -> &NativePortableCapabilityError {
        &self.error
    }
    /// Recover the unchanged envelope.
    pub fn into_parts(
        self,
    ) -> (
        NativePortableCapabilityError,
        NativePortableCapabilityEnvelope<C>,
    ) {
        (self.error, self.envelope)
    }
}

impl<C: NativePortableCapability> NativePortableCapabilityEnvelope<C> {
    /// Attach another move-only claim of the same generated contract.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns both move-only inputs."
    )]
    pub fn attach(
        self,
        claim: NativePortableCapabilityOwned<C>,
    ) -> Result<Self, NativePortableCapabilityEnvelopeAttachFailure<C>> {
        match self.inner.attach_owned(claim.inner) {
            Ok(inner) => Ok(Self {
                inner,
                _contract: PhantomData,
            }),
            Err(failure) => {
                let (error, envelope, claim) = failure.into_parts();
                Err(NativePortableCapabilityEnvelopeAttachFailure {
                    error: NativePortableCapabilityError::Core(error),
                    envelope: Self {
                        inner: envelope,
                        _contract: PhantomData,
                    },
                    claim: NativePortableCapabilityOwned {
                        inner: claim,
                        _contract: PhantomData,
                    },
                })
            }
        }
    }

    /// Consume the value and its one exact owned claim.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns the intact envelope."
    )]
    pub fn take_one(
        self,
    ) -> Result<
        (ValuePacket, NativePortableCapabilityOwned<C>),
        NativePortableCapabilityEnvelopeTakeFailure<C>,
    > {
        let (value, inner) = match self.inner.take_one(&C::contract()) {
            Ok(parts) => parts,
            Err(failure) => {
                let (error, envelope) = failure.into_parts();
                return Err(NativePortableCapabilityEnvelopeTakeFailure {
                    error: NativePortableCapabilityError::Core(error),
                    envelope: Self {
                        inner: envelope,
                        _contract: PhantomData,
                    },
                });
            }
        };
        Ok((
            value,
            NativePortableCapabilityOwned {
                inner,
                _contract: PhantomData,
            },
        ))
    }

    /// Consume all same-contract claims in their generated argument order.
    #[allow(
        clippy::result_large_err,
        reason = "Refusal returns the intact envelope."
    )]
    pub fn take_all(
        self,
        count: usize,
    ) -> Result<
        (ValuePacket, Vec<NativePortableCapabilityOwned<C>>),
        NativePortableCapabilityEnvelopeTakeFailure<C>,
    > {
        let contracts = vec![C::contract(); count];
        let (value, claims) = match self.inner.take_all(&contracts) {
            Ok(parts) => parts,
            Err(failure) => {
                let (error, envelope) = failure.into_parts();
                return Err(NativePortableCapabilityEnvelopeTakeFailure {
                    error: NativePortableCapabilityError::Core(error),
                    envelope: Self {
                        inner: envelope,
                        _contract: PhantomData,
                    },
                });
            }
        };
        Ok((
            value,
            claims
                .into_iter()
                .map(|inner| NativePortableCapabilityOwned {
                    inner,
                    _contract: PhantomData,
                })
                .collect(),
        ))
    }
}

/// Generated generation-scoped native borrow.
pub struct NativePortableCapabilityRef<C> {
    inner: PortableCapabilityRef,
    _contract: PhantomData<fn() -> C>,
}

/// Generated move-only handle for one already admitted Core operation.
pub struct NativePortableStartedOperation<C> {
    inner: PortableStartedOperation,
    _contract: PhantomData<fn() -> C>,
}

impl<C: NativePortableCapability> NativePortableStartedOperation<C> {
    /// Obtain a read-only cleanup receipt before dropping this handle.
    pub fn completion_receipt(&self) -> NativePortableTerminalReceipt {
        NativePortableTerminalReceipt(self.inner.completion_receipt())
    }
    /// Await and decode the exact operation result.
    pub async fn await_result(self) -> Result<C::Response, NativePortableCapabilityError> {
        C::decode_response(self.inner.await_result().await?)
    }

    /// Cancel and join the exact Core terminal occurrence.
    pub async fn cancel(self) -> Result<(), NativePortableCapabilityError> {
        Ok(self.inner.cancel().await?)
    }
}

/// Generated provider-side stream binding with explicit Core credit.
pub struct NativePortableStreamSender<C> {
    inner: PortableStreamSender,
    _contract: PhantomData<fn() -> C>,
}

impl<C: NativePortableCapability> NativePortableStreamSender<C> {
    /// Stage this move-only sender half for one generated Service call.
    pub fn stage_call_transfer(self) -> PortableStreamSenderTransfer {
        self.inner.stage_transfer()
    }
    /// Send one generated item after Core admits the operation and consumes credit.
    pub async fn send(&self, item: C::StreamItem) -> Result<(), NativePortableCapabilityError> {
        Ok(self.inner.send(C::encode_stream_item(item)).await?)
    }
}

/// Generated consumer-side stream binding owning receive credit.
pub struct NativePortableStreamReceiver<C> {
    inner: PortableStreamReceiver,
    _contract: PhantomData<fn() -> C>,
}

impl<C: NativePortableCapability> NativePortableStreamReceiver<C> {
    /// Stage this move-only receiver half for one generated Service call.
    pub fn stage_call_transfer(self) -> PortableStreamReceiverTransfer {
        self.inner.stage_transfer()
    }
    /// Grant explicit producer credit through Core.
    pub fn grant(&self, amount: usize) -> Result<(), NativePortableCapabilityError> {
        Ok(self.inner.grant(amount)?)
    }
    /// Receive and decode one generated item, or `None` after close.
    pub async fn recv(&mut self) -> Result<Option<C::StreamItem>, NativePortableCapabilityError> {
        self.inner
            .recv()
            .await?
            .map(C::decode_stream_item)
            .transpose()
    }
    /// Explicitly close the Core stream occurrence.
    pub async fn close(&self) -> Result<(), NativePortableCapabilityError> {
        Ok(self.inner.close().await?)
    }
}

impl<C: NativePortableCapability> NativePortableCapabilityRef<C> {
    /// Admit and start an operation without awaiting it.
    pub async fn start(
        &self,
        request: C::Request,
    ) -> Result<NativePortableStartedOperation<C>, NativePortableCapabilityError> {
        Ok(NativePortableStartedOperation {
            inner: self.inner.start(C::encode_request(request)).await?,
            _contract: PhantomData,
        })
    }
    /// Admit and start an operation with lifecycle-owned adapter cleanup.
    pub async fn start_with_cleanup(
        &self,
        request: C::Request,
        cleanup: NativePortableCapabilityCleanup,
    ) -> Result<NativePortableStartedOperation<C>, NativePortableCapabilityError> {
        Ok(NativePortableStartedOperation {
            inner: self
                .inner
                .start_with_cleanup(C::encode_request(request), cleanup.0)
                .await?,
            _contract: PhantomData,
        })
    }
    /// Execute one provider-owned future operation.
    pub async fn invoke(
        &self,
        request: C::Request,
    ) -> Result<C::Response, NativePortableCapabilityError> {
        self.start(request).await?.await_result().await
    }
    /// Execute with adapter cleanup attached to the operation occurrence.
    pub async fn invoke_with_cleanup(
        &self,
        request: C::Request,
        cleanup: NativePortableCapabilityCleanup,
    ) -> Result<C::Response, NativePortableCapabilityError> {
        let response = self
            .inner
            .invoke_with_cleanup(C::encode_request(request), cleanup.0)
            .await?;
        C::decode_response(response)
    }
    /// Open one explicit-credit stream owned by the provider generation.
    pub fn open_stream(
        &self,
        initial_credit: usize,
    ) -> Result<
        (
            NativePortableStreamSender<C>,
            NativePortableStreamReceiver<C>,
        ),
        NativePortableCapabilityError,
    > {
        let (sender, receiver) = self.inner.open_stream(initial_credit)?;
        Ok((
            NativePortableStreamSender {
                inner: sender,
                _contract: PhantomData,
            },
            NativePortableStreamReceiver {
                inner: receiver,
                _contract: PhantomData,
            },
        ))
    }
    /// Open a stream with adapter cleanup attached to the stream occurrence.
    pub fn open_stream_with_cleanup(
        &self,
        initial_credit: usize,
        cleanup: NativePortableCapabilityCleanup,
    ) -> Result<
        (
            NativePortableStreamSender<C>,
            NativePortableStreamReceiver<C>,
        ),
        NativePortableCapabilityError,
    > {
        let (sender, receiver) = self
            .inner
            .open_stream_with_cleanup(initial_credit, cleanup.0)?;
        Ok((
            NativePortableStreamSender {
                inner: sender,
                _contract: PhantomData,
            },
            NativePortableStreamReceiver {
                inner: receiver,
                _contract: PhantomData,
            },
        ))
    }
}

/// Native generated capability operations over one foreign Context.
pub trait NativePortableCapabilityContextExt {
    /// Issue one move-only resource occurrence from this exact provider generation.
    fn issue_native_capability<C, F, Fut>(
        &self,
        endpoint: F,
    ) -> Result<NativePortableCapabilityOwned<C>, NativePortableCapabilityError>
    where
        C: NativePortableCapability,
        F: Fn(C::Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<C::Response, PortableServiceFailure>> + Send + 'static;

    /// Issue one resource with generated-adapter cleanup owned by Core.
    fn issue_native_capability_with_cleanup<C, F, Fut>(
        &self,
        endpoint: F,
        cleanup: NativePortableCapabilityCleanup,
    ) -> Result<NativePortableCapabilityOwned<C>, NativePortableCapabilityError>
    where
        C: NativePortableCapability,
        F: Fn(C::Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<C::Response, PortableServiceFailure>> + Send + 'static;

    /// Observe exact Core capability accounting for this Runtime.
    fn portable_capability_snapshot(
        &self,
    ) -> Result<PortableCapabilitySnapshot, NativePortableCapabilityError>;
}

impl NativePortableCapabilityContextExt for ForeignContext {
    fn issue_native_capability<C, F, Fut>(
        &self,
        endpoint: F,
    ) -> Result<NativePortableCapabilityOwned<C>, NativePortableCapabilityError>
    where
        C: NativePortableCapability,
        F: Fn(C::Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<C::Response, PortableServiceFailure>> + Send + 'static,
    {
        issue_native_capability(self, endpoint, None)
    }

    fn issue_native_capability_with_cleanup<C, F, Fut>(
        &self,
        endpoint: F,
        cleanup: NativePortableCapabilityCleanup,
    ) -> Result<NativePortableCapabilityOwned<C>, NativePortableCapabilityError>
    where
        C: NativePortableCapability,
        F: Fn(C::Request) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<C::Response, PortableServiceFailure>> + Send + 'static,
    {
        issue_native_capability(self, endpoint, Some(cleanup.0))
    }

    fn portable_capability_snapshot(
        &self,
    ) -> Result<PortableCapabilitySnapshot, NativePortableCapabilityError> {
        Ok(self.capability().portable_capability_snapshot()?)
    }
}

fn issue_native_capability<C, F, Fut>(
    context: &ForeignContext,
    endpoint: F,
    cleanup: Option<PortableCapabilityCleanup>,
) -> Result<NativePortableCapabilityOwned<C>, NativePortableCapabilityError>
where
    C: NativePortableCapability,
    F: Fn(C::Request) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<C::Response, PortableServiceFailure>> + Send + 'static,
{
    context.capability().ensure_reentrant_execution_domain()?;
    let endpoint = Arc::new(move |packet: ValuePacket| {
        let future = match C::decode_request(packet) {
            Ok(request) => endpoint(request),
            Err(error) => {
                return Box::pin(async move {
                    Err(PortableServiceFailure {
                        code: "codec".into(),
                        message: error.to_string(),
                        receipt: None,
                        status: None,
                    })
                }) as cordis_core::__internal::PortableCapabilityFuture;
            }
        };
        Box::pin(async move {
            let response = future.await?;
            Ok(C::encode_response(response))
        }) as cordis_core::__internal::PortableCapabilityFuture
    }) as Arc<dyn PortableCapabilityEndpoint>;
    let inner = match cleanup {
        Some(cleanup) => context
            .capability()
            .issue_portable_capability_with_cleanup(C::contract(), endpoint, cleanup)?,
        None => context
            .capability()
            .issue_portable_capability(C::contract(), endpoint)?,
    };
    Ok(NativePortableCapabilityOwned {
        inner,
        _contract: PhantomData,
    })
}

#[cfg(test)]
mod reserve_call_shape_tests {
    use super::*;
    use cordis_core::service::PortableValueNode;

    fn unit_packet() -> ValuePacket {
        ValuePacket {
            root: 0,
            nodes: vec![PortableValueNode::Unsigned(0)],
        }
    }

    fn cap_contract() -> PortableContract {
        PortableContract::new("cordis.test", "capability", "reserve-cap", "1.0.0", [77; 32])
            .unwrap()
    }

    macro_rules! define_shape_service {
        ($name:ident, $transfers:expr, $borrows:expr, $senders:expr, $receivers:expr) => {
            struct $name;

            impl NativePortableService for $name {
                type Request = ();
                type Response = ();

                fn service_name() -> ServiceName {
                    ServiceName::new("cordis.test.reserve-shape")
                }

                fn contract() -> PortableContract {
                    PortableContract::new(
                        "cordis.test",
                        "service",
                        "reserve-shape",
                        "1.0.0",
                        [78; 32],
                    )
                    .unwrap()
                }

                fn encode_request(_request: ()) -> Result<ValuePacket, NativePortableCodecError> {
                    Ok(unit_packet())
                }

                fn decode_request(
                    _packet: ValuePacket,
                ) -> Result<(), NativePortableCodecError> {
                    Ok(())
                }

                fn encode_response(_response: ()) -> Result<ValuePacket, NativePortableCodecError> {
                    Ok(unit_packet())
                }

                fn decode_response(
                    _packet: ValuePacket,
                ) -> Result<(), NativePortableCodecError> {
                    Ok(())
                }
            }

            impl NativePortableCallService for $name {
                fn transfer_contracts() -> Vec<PortableContract> {
                    $transfers
                }

                fn borrow_contracts() -> Vec<PortableContract> {
                    $borrows
                }

                fn stream_sender_count() -> usize {
                    $senders
                }

                fn stream_receiver_count() -> usize {
                    $receivers
                }
            }
        };
    }

    define_shape_service!(EmptyClaimShape, Vec::new(), Vec::new(), 0, 0);
    define_shape_service!(TransferOnlyShape, vec![cap_contract()], Vec::new(), 0, 0);
    define_shape_service!(BorrowOnlyShape, Vec::new(), vec![cap_contract()], 0, 0);
    define_shape_service!(SenderOnlyShape, Vec::new(), Vec::new(), 1, 0);
    define_shape_service!(ReceiverOnlyShape, Vec::new(), Vec::new(), 0, 1);

    #[test]
    fn reserve_call_checks_each_claim_axis_independently() {
        let empty = PortableCallEnvelope::new(unit_packet());
        assert!(
            call_endpoint::<EmptyClaimShape, _, _>(|_call| async { Ok(()) })
                .reserve_call(&empty)
                .is_ok()
        );

        let mut failures = Vec::new();
        for (axis, endpoint) in [
            (
                "transfer_contracts",
                call_endpoint::<TransferOnlyShape, _, _>(|_call| async { Ok(()) }),
            ),
            (
                "borrow_contracts",
                call_endpoint::<BorrowOnlyShape, _, _>(|_call| async { Ok(()) }),
            ),
            (
                "stream_sender_count",
                call_endpoint::<SenderOnlyShape, _, _>(|_call| async { Ok(()) }),
            ),
            (
                "stream_receiver_count",
                call_endpoint::<ReceiverOnlyShape, _, _>(|_call| async { Ok(()) }),
            ),
        ] {
            match endpoint.reserve_call(&empty) {
                Ok(_) => failures.push(format!("{axis}: unexpectedly admitted empty envelope")),
                Err(err) if err.code != "capability-shape-mismatch" => {
                    failures.push(format!("{axis}: wrong error code `{}`", err.code));
                }
                Err(_) => {}
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }
}
