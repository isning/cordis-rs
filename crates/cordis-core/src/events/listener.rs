//! Semantic Event listener adapters and invocation-local state composition.

use super::store::HookKind;
use super::types::{
    DispatchError, ErasedPayload, Event, InvocationFailure, ListenerRegistrationId, ListenerRole,
};
use crate::context::{Context, ContextAxes, Root};
use crate::fiber::Fiber;
use std::error::Error;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::{Arc, Weak};

#[doc(hidden)]
pub enum CallbackValue {
    Observer,
    Responder(Option<ErasedPayload>),
    Mapper(ErasedPayload),
}

#[doc(hidden)]
pub type CallbackFuture =
    Pin<Box<dyn Future<Output = Result<CallbackValue, InvocationFailure>> + Send>>;
#[doc(hidden)]
pub type ErasedListener = Arc<dyn Fn(&Arc<Root>, ErasedPayload) -> CallbackFuture + Send + Sync>;
#[doc(hidden)]
#[derive(Debug)]
pub enum ChainError {
    Invocation(InvocationFailure),
    Dispatch(DispatchError),
}

impl From<InvocationFailure> for ChainError {
    fn from(failure: InvocationFailure) -> Self {
        Self::Invocation(failure)
    }
}

impl From<DispatchError> for ChainError {
    fn from(error: DispatchError) -> Self {
        match error {
            DispatchError::Invocation(failure) => Self::Invocation(failure),
            other => Self::Dispatch(other),
        }
    }
}

impl From<ChainError> for DispatchError {
    fn from(error: ChainError) -> Self {
        match error {
            ChainError::Invocation(failure) => Self::Invocation(failure),
            ChainError::Dispatch(other) => other,
        }
    }
}

#[doc(hidden)]
pub type AroundFuture = Pin<Box<dyn Future<Output = Result<ErasedPayload, ChainError>> + Send>>;
#[doc(hidden)]
pub type ErasedAroundListener =
    Arc<dyn Fn(&Arc<Root>, ErasedPayload, NextFn) -> AroundFuture + Send + Sync>;
#[doc(hidden)]
pub type NextCallback = Box<dyn FnOnce(ErasedPayload) -> AroundFuture + Send>;

#[doc(hidden)]
pub struct NextFn(pub(crate) NextCallback);

impl NextFn {
    pub(crate) async fn call(self, payload: ErasedPayload) -> Result<ErasedPayload, ChainError> {
        (self.0)(payload).await
    }
}

/// Consuming continuation handed to an Around listener.
pub struct Next<E: Event> {
    pub(crate) inner: NextFn,
    _marker: PhantomData<fn(E) -> E>,
}

impl<E: Event> Next<E> {
    pub(crate) fn new(inner: NextFn) -> Self {
        Self {
            inner,
            _marker: PhantomData,
        }
    }

    /// Invoke the remaining waterfall chain exactly once.
    pub async fn call(self, args: E::Args) -> Result<E::Output, DispatchError> {
        let output = self
            .inner
            .call(Box::new(args))
            .await
            .map_err(DispatchError::from)?;
        Ok(*output
            .downcast::<E::Output>()
            .expect("Event contract preflight guarantees Around output type"))
    }
}

/// Immutable registration options. Default is append, scoped, repeatable.
#[derive(Debug, Clone, Copy, Default)]
pub struct ListenerOptions {
    prepend: bool,
    global: bool,
    once: bool,
}

impl ListenerOptions {
    /// Place this occurrence before existing registrations in the same typed stream.
    #[must_use]
    pub const fn prepend(mut self) -> Self {
        self.prepend = true;
        self
    }
    /// Make this registration globally reachable instead of Scope-limited.
    #[must_use]
    pub const fn global(mut self) -> Self {
        self.global = true;
        self
    }
    /// Mark this registration as claim-at-most-once.
    #[must_use]
    pub const fn once(mut self) -> Self {
        self.once = true;
        self
    }
    /// Whether this registration is prepended.
    pub const fn is_prepend(self) -> bool {
        self.prepend
    }
    /// Whether this registration is globally reachable.
    pub const fn is_global(self) -> bool {
        self.global
    }
    /// Whether this registration is claim-at-most-once.
    pub const fn is_once(self) -> bool {
        self.once
    }
}

/// Move-only control for one exact listener registration occurrence.
pub struct ListenerRegistration {
    pub(crate) remove: Arc<dyn Fn(&ListenerRegistrationId) -> bool + Send + Sync>,
    pub(crate) id: ListenerRegistrationId,
    pub(crate) cleanup: crate::effect::DisposableToken,
    pub(crate) owner: Weak<Fiber>,
}

impl ListenerRegistration {
    /// Return the opaque correlation identity for this exact occurrence.
    ///
    /// This grants no removal or invocation authority. It is exposed only to
    /// experimental sibling adapters that must preserve Core's original
    /// occurrence identity across a foreign ABI.
    #[cfg(all(feature = "internal-api", feature = "experimental-foreign"))]
    pub fn correlation_id(&self) -> ListenerRegistrationId {
        self.id.clone()
    }

    /// Unregister this exact occurrence if it has not already been consumed or cleaned up.
    ///
    /// Removal controls only future invocation claims. Work that already won its claim
    /// remains framework-owned and runs to completion. Dropping this control is inert.
    pub fn remove(self) -> bool {
        let removed = (self.remove)(&self.id);
        let claimed_cleanup = self
            .owner
            .upgrade()
            .and_then(|fiber| fiber.remove_disposable(self.cleanup));
        drop(claimed_cleanup);
        removed
    }
}

mod sealed {
    use super::{ContextAxes, Event, HookKind};

    pub trait ListenerImpl<E: Event>: Send + Sync + 'static {
        fn into_hook(self, registration: ContextAxes) -> HookKind;
    }
}

/// Sealed, methodless semantic listener capability.
pub trait Listener<E: Event>: sealed::ListenerImpl<E> {}
impl<E: Event, T> Listener<E> for T where T: sealed::ListenerImpl<E> {}

/// Opaque invocation-local state composition.
pub struct StatefulCallback<F, C, S> {
    factory: F,
    callback: C,
    _state: PhantomData<fn() -> S>,
}

/// Compose a fresh invocation-local state factory with a role callback.
pub fn with_state<S, F, C>(factory: F, callback: C) -> StatefulCallback<F, C, S>
where
    F: Fn() -> S,
{
    StatefulCallback {
        factory,
        callback,
        _state: PhantomData,
    }
}

// `Next` may carry an already-normalized downstream failure through an Around
// callback. Preserve that identity without pre-allocating a formatted String;
// normalize only newly returned typed errors.
pub(crate) fn normalize_returned<Err>(error: Err) -> InvocationFailure
where
    Err: Error + 'static,
{
    let erased: Box<dyn Error> = Box::new(error);
    match erased.downcast::<InvocationFailure>() {
        Ok(failure) => *failure,
        Err(erased) => InvocationFailure::returned(erased.to_string()),
    }
}

pub(crate) fn normalize_around_returned<Err>(error: Err) -> ChainError
where
    Err: Error + 'static,
{
    let erased: Box<dyn Error> = Box::new(error);
    match erased.downcast::<DispatchError>() {
        Ok(dispatch) => ChainError::from(*dispatch),
        Err(erased) => match erased.downcast::<InvocationFailure>() {
            Ok(failure) => ChainError::Invocation(*failure),
            Err(erased) => ChainError::Invocation(InvocationFailure::returned(erased.to_string())),
        },
    }
}

fn downcast_args<E: Event>(payload: ErasedPayload) -> E::Args {
    *payload
        .downcast::<E::Args>()
        .expect("Event contract preflight guarantees listener Args type")
}

pub struct ObserverAdapter<C, const ASYNC: bool>(pub(crate) C);
struct ResponderAdapter<C, const ASYNC: bool>(C);
pub struct MapperAdapter<C, const ASYNC: bool, T>(pub(crate) C, PhantomData<fn(T) -> T>);
pub struct AroundAdapter<C, T>(pub(crate) C, PhantomData<fn(T) -> T>);

pub trait ObserverAsync<E: Event>: Send + Sync + 'static {
    fn erase(self, registration: ContextAxes) -> ErasedListener;
}
pub trait ObserverSync<E: Event>: Send + Sync + 'static {
    fn erase(self, registration: ContextAxes) -> ErasedListener;
}
pub trait ResponderAsync<E: Event>: Send + Sync + 'static {
    fn erase(self, registration: ContextAxes) -> ErasedListener;
}
pub trait ResponderSync<E: Event>: Send + Sync + 'static {
    fn erase(self, registration: ContextAxes) -> ErasedListener;
}
pub trait MapperAsync<E: Event>: Send + Sync + 'static {
    fn erase(self, registration: ContextAxes) -> ErasedListener;
}
pub trait MapperSync<E: Event>: Send + Sync + 'static {
    fn erase(self, registration: ContextAxes) -> ErasedListener;
}
pub trait AroundCallback<E: Event>: Send + Sync + 'static {
    fn erase(self, registration: ContextAxes) -> ErasedAroundListener;
}

impl<E, F, Fut, Err> ObserverAsync<E> for F
where
    E: Event,
    F: Fn(Context, E::Args) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), Err>> + Send + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedListener {
        Arc::new(move |root, payload| {
            let fut = self(registration.bind(root), downcast_args::<E>(payload));
            Box::pin(async move {
                fut.await
                    .map(|()| CallbackValue::Observer)
                    .map_err(normalize_returned)
            })
        })
    }
}

impl<E, S, F, C, Fut, Err> ObserverAsync<E> for StatefulCallback<F, C, S>
where
    E: Event,
    S: 'static,
    F: Fn() -> S + Send + Sync + 'static,
    C: Fn(Context, S, E::Args) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), Err>> + Send + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedListener {
        let StatefulCallback {
            factory, callback, ..
        } = self;
        Arc::new(move |root, payload| {
            let state = factory();
            let fut = callback(registration.bind(root), state, downcast_args::<E>(payload));
            Box::pin(async move {
                fut.await
                    .map(|()| CallbackValue::Observer)
                    .map_err(normalize_returned)
            })
        })
    }
}

impl<E, F, Err> ObserverSync<E> for F
where
    E: Event,
    F: Fn(Context, E::Args) -> Result<(), Err> + Send + Sync + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedListener {
        Arc::new(move |root, payload| {
            let result = self(registration.bind(root), downcast_args::<E>(payload))
                .map(|()| CallbackValue::Observer)
                .map_err(normalize_returned);
            Box::pin(std::future::ready(result))
        })
    }
}

impl<E, S, F, C, Err> ObserverSync<E> for StatefulCallback<F, C, S>
where
    E: Event,
    S: 'static,
    F: Fn() -> S + Send + Sync + 'static,
    C: Fn(Context, S, E::Args) -> Result<(), Err> + Send + Sync + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedListener {
        let StatefulCallback {
            factory, callback, ..
        } = self;
        Arc::new(move |root, payload| {
            let state = factory();
            let result = callback(registration.bind(root), state, downcast_args::<E>(payload))
                .map(|()| CallbackValue::Observer)
                .map_err(normalize_returned);
            Box::pin(std::future::ready(result))
        })
    }
}

impl<E, F, Fut, Err> ResponderAsync<E> for F
where
    E: Event,
    F: Fn(Context, E::Args) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Option<E::Output>, Err>> + Send + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedListener {
        Arc::new(move |root, payload| {
            let fut = self(registration.bind(root), downcast_args::<E>(payload));
            Box::pin(async move {
                fut.await
                    .map(|value| {
                        CallbackValue::Responder(value.map(|v| Box::new(v) as ErasedPayload))
                    })
                    .map_err(normalize_returned)
            })
        })
    }
}

impl<E, S, F, C, Fut, Err> ResponderAsync<E> for StatefulCallback<F, C, S>
where
    E: Event,
    S: 'static,
    F: Fn() -> S + Send + Sync + 'static,
    C: Fn(Context, S, E::Args) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<Option<E::Output>, Err>> + Send + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedListener {
        let StatefulCallback {
            factory, callback, ..
        } = self;
        Arc::new(move |root, payload| {
            let state = factory();
            let fut = callback(registration.bind(root), state, downcast_args::<E>(payload));
            Box::pin(async move {
                fut.await
                    .map(|value| {
                        CallbackValue::Responder(value.map(|v| Box::new(v) as ErasedPayload))
                    })
                    .map_err(normalize_returned)
            })
        })
    }
}

impl<E, F, Err> ResponderSync<E> for F
where
    E: Event,
    F: Fn(Context, E::Args) -> Result<Option<E::Output>, Err> + Send + Sync + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedListener {
        Arc::new(move |root, payload| {
            let result = self(registration.bind(root), downcast_args::<E>(payload))
                .map(|value| CallbackValue::Responder(value.map(|v| Box::new(v) as ErasedPayload)))
                .map_err(normalize_returned);
            Box::pin(std::future::ready(result))
        })
    }
}

impl<E, S, F, C, Err> ResponderSync<E> for StatefulCallback<F, C, S>
where
    E: Event,
    S: 'static,
    F: Fn() -> S + Send + Sync + 'static,
    C: Fn(Context, S, E::Args) -> Result<Option<E::Output>, Err> + Send + Sync + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedListener {
        let StatefulCallback {
            factory, callback, ..
        } = self;
        Arc::new(move |root, payload| {
            let state = factory();
            let result = callback(registration.bind(root), state, downcast_args::<E>(payload))
                .map(|value| CallbackValue::Responder(value.map(|v| Box::new(v) as ErasedPayload)))
                .map_err(normalize_returned);
            Box::pin(std::future::ready(result))
        })
    }
}

impl<E, F, Fut, Err> MapperAsync<E> for F
where
    E: Event,
    F: Fn(Context, E::Args) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<E::Args, Err>> + Send + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedListener {
        Arc::new(move |root, payload| {
            let fut = self(registration.bind(root), downcast_args::<E>(payload));
            Box::pin(async move {
                fut.await
                    .map(|value| CallbackValue::Mapper(Box::new(value)))
                    .map_err(normalize_returned)
            })
        })
    }
}

impl<E, S, F, C, Fut, Err> MapperAsync<E> for StatefulCallback<F, C, S>
where
    E: Event,
    S: 'static,
    F: Fn() -> S + Send + Sync + 'static,
    C: Fn(Context, S, E::Args) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<E::Args, Err>> + Send + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedListener {
        let StatefulCallback {
            factory, callback, ..
        } = self;
        Arc::new(move |root, payload| {
            let state = factory();
            let fut = callback(registration.bind(root), state, downcast_args::<E>(payload));
            Box::pin(async move {
                fut.await
                    .map(|value| CallbackValue::Mapper(Box::new(value)))
                    .map_err(normalize_returned)
            })
        })
    }
}

impl<E, F, Err> MapperSync<E> for F
where
    E: Event,
    F: Fn(Context, E::Args) -> Result<E::Args, Err> + Send + Sync + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedListener {
        Arc::new(move |root, payload| {
            let result = self(registration.bind(root), downcast_args::<E>(payload))
                .map(|value| CallbackValue::Mapper(Box::new(value)))
                .map_err(normalize_returned);
            Box::pin(std::future::ready(result))
        })
    }
}

impl<E, S, F, C, Err> MapperSync<E> for StatefulCallback<F, C, S>
where
    E: Event,
    S: 'static,
    F: Fn() -> S + Send + Sync + 'static,
    C: Fn(Context, S, E::Args) -> Result<E::Args, Err> + Send + Sync + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedListener {
        let StatefulCallback {
            factory, callback, ..
        } = self;
        Arc::new(move |root, payload| {
            let state = factory();
            let result = callback(registration.bind(root), state, downcast_args::<E>(payload))
                .map(|value| CallbackValue::Mapper(Box::new(value)))
                .map_err(normalize_returned);
            Box::pin(std::future::ready(result))
        })
    }
}

impl<E, F, Fut, Err> AroundCallback<E> for F
where
    E: Event,
    F: Fn(Context, E::Args, Next<E>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedAroundListener {
        Arc::new(move |root, payload, next| {
            let fut = self(
                registration.bind(root),
                downcast_args::<E>(payload),
                Next::new(next),
            );
            Box::pin(async move {
                fut.await
                    .map(|value| Box::new(value) as ErasedPayload)
                    .map_err(normalize_around_returned)
            })
        })
    }
}

impl<E, S, F, C, Fut, Err> AroundCallback<E> for StatefulCallback<F, C, S>
where
    E: Event,
    S: 'static,
    F: Fn() -> S + Send + Sync + 'static,
    C: Fn(Context, S, E::Args, Next<E>) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<E::Output, Err>> + Send + 'static,
    Err: Error + 'static,
{
    fn erase(self, registration: ContextAxes) -> ErasedAroundListener {
        let StatefulCallback {
            factory, callback, ..
        } = self;
        Arc::new(move |root, payload, next| {
            let state = factory();
            let fut = callback(
                registration.bind(root),
                state,
                downcast_args::<E>(payload),
                Next::new(next),
            );
            Box::pin(async move {
                fut.await
                    .map(|value| Box::new(value) as ErasedPayload)
                    .map_err(normalize_around_returned)
            })
        })
    }
}

impl<E, C> sealed::ListenerImpl<E> for ObserverAdapter<C, true>
where
    E: Event,
    C: ObserverAsync<E>,
{
    fn into_hook(self, registration: ContextAxes) -> HookKind {
        HookKind::Plain {
            role: ListenerRole::Observer,
            callback: self.0.erase(registration),
        }
    }
}
impl<E, C> sealed::ListenerImpl<E> for ObserverAdapter<C, false>
where
    E: Event,
    C: ObserverSync<E>,
{
    fn into_hook(self, registration: ContextAxes) -> HookKind {
        HookKind::Plain {
            role: ListenerRole::Observer,
            callback: self.0.erase(registration),
        }
    }
}
impl<E, C> sealed::ListenerImpl<E> for ResponderAdapter<C, true>
where
    E: Event,
    C: ResponderAsync<E>,
{
    fn into_hook(self, registration: ContextAxes) -> HookKind {
        HookKind::Plain {
            role: ListenerRole::Responder,
            callback: self.0.erase(registration),
        }
    }
}
impl<E, C> sealed::ListenerImpl<E> for ResponderAdapter<C, false>
where
    E: Event,
    C: ResponderSync<E>,
{
    fn into_hook(self, registration: ContextAxes) -> HookKind {
        HookKind::Plain {
            role: ListenerRole::Responder,
            callback: self.0.erase(registration),
        }
    }
}
impl<E, C> sealed::ListenerImpl<E> for MapperAdapter<C, true, E>
where
    E: Event + 'static,
    C: MapperAsync<E>,
{
    fn into_hook(self, registration: ContextAxes) -> HookKind {
        HookKind::Plain {
            role: ListenerRole::Mapper,
            callback: self.0.erase(registration),
        }
    }
}
impl<E, C> sealed::ListenerImpl<E> for MapperAdapter<C, false, E>
where
    E: Event + 'static,
    C: MapperSync<E>,
{
    fn into_hook(self, registration: ContextAxes) -> HookKind {
        HookKind::Plain {
            role: ListenerRole::Mapper,
            callback: self.0.erase(registration),
        }
    }
}
impl<E, C> sealed::ListenerImpl<E> for AroundAdapter<C, E>
where
    E: Event + 'static,
    C: AroundCallback<E>,
{
    fn into_hook(self, registration: ContextAxes) -> HookKind {
        HookKind::Around(self.0.erase(registration))
    }
}

impl<C, Fut, Err> crate::observation::runtime_observer_sealed::Sealed for ObserverAdapter<C, true>
where
    C: Fn(Context, crate::observation::RuntimeObservation) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = Result<(), Err>> + Send + 'static,
    Err: Error + 'static,
{
    fn into_callback(self) -> crate::observation::ObservationCallback {
        Arc::new(move |registration, record| {
            let future = self.0(registration, record);
            Box::pin(async move { future.await.map_err(|error| error.to_string()) })
        })
    }
}

impl<C, Err> crate::observation::runtime_observer_sealed::Sealed for ObserverAdapter<C, false>
where
    C: Fn(Context, crate::observation::RuntimeObservation) -> Result<(), Err>
        + Send
        + Sync
        + 'static,
    Err: Error + 'static,
{
    fn into_callback(self) -> crate::observation::ObservationCallback {
        Arc::new(move |registration, record| {
            let result = self.0(registration, record).map_err(|error| error.to_string());
            Box::pin(std::future::ready(result))
        })
    }
}

/// Adapt an asynchronous `Context, Args -> Result<(), _>` callback as an Observer.
pub fn observer<C>(callback: C) -> ObserverAdapter<C, true> {
    ObserverAdapter(callback)
}
/// Adapt a synchronous `Context, Args -> Result<(), _>` callback as an Observer.
pub fn observer_sync<C>(callback: C) -> ObserverAdapter<C, false> {
    ObserverAdapter(callback)
}
/// Adapt an asynchronous optional-answer callback as a Responder.
pub fn responder<E, C>(callback: C) -> impl Listener<E>
where
    E: Event,
    C: ResponderAsync<E>,
{
    ResponderAdapter::<C, true>(callback)
}
/// Adapt a synchronous optional-answer callback as a Responder.
pub fn responder_sync<E, C>(callback: C) -> impl Listener<E>
where
    E: Event,
    C: ResponderSync<E>,
{
    ResponderAdapter::<C, false>(callback)
}
/// Adapt an asynchronous owned-value callback as a Mapper role.
///
/// `T` may be an Event contract or a Plugin contract used by typed update control;
/// the receiving registration API supplies the corresponding sealed role bound.
pub fn mapper<T, C>(callback: C) -> MapperAdapter<C, true, T> {
    MapperAdapter(callback, PhantomData)
}
/// Adapt a synchronous owned-value callback as a Mapper role.
pub fn mapper_sync<T, C>(callback: C) -> MapperAdapter<C, false, T> {
    MapperAdapter(callback, PhantomData)
}
/// Adapt an asynchronous callback receiving a consuming continuation as an Around role.
pub fn around<T, C>(callback: C) -> AroundAdapter<C, T> {
    AroundAdapter(callback, PhantomData)
}

pub(crate) fn into_hook<E: Event, L: Listener<E>>(listener: L, registration: Context) -> HookKind {
    sealed::ListenerImpl::into_hook(listener, registration.axes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::types::InvocationFailureKind;
    use std::fmt;

    // -----------------------------------------------------------------------
    // 1. Runner & Rig
    // -----------------------------------------------------------------------

    #[derive(Debug)]
    struct CustomLeafError(&'static str);

    impl fmt::Display for CustomLeafError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(f, "{}", self.0)
        }
    }

    impl Error for CustomLeafError {}

    #[derive(Clone, Copy)]
    struct OptionsPerturbationCase {
        label: &'static str,
        prepend: bool,
        global: bool,
        once: bool,
    }

    enum NormalizationInput {
        AlreadyNormalizedPanic(&'static str),
        DispatchWrappedPanic(&'static str),
        DispatchStructuralForeignScope,
        DispatchStructuralContractMismatch(&'static str),
        CustomTyped(&'static str),
    }

    struct ErrorNormalizationCase {
        label: &'static str,
        input: NormalizationInput,
        expected_diag: Option<&'static str>,
        expected_kind: Option<InvocationFailureKind>,
        expected_around_dispatch_structural: bool,
    }

    fn assert_all_ok(label: &str, failures: Vec<String>) {
        assert!(
            failures.is_empty(),
            "{label} failed ({} case(s)):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    // -----------------------------------------------------------------------
    // 2. Positive & Single-Field Perturbation Table
    // -----------------------------------------------------------------------

    const OPTIONS_CASES: &[OptionsPerturbationCase] = &[
        OptionsPerturbationCase {
            label: "000_default",
            prepend: false,
            global: false,
            once: false,
        },
        OptionsPerturbationCase {
            label: "001_once",
            prepend: false,
            global: false,
            once: true,
        },
        OptionsPerturbationCase {
            label: "010_global",
            prepend: false,
            global: true,
            once: false,
        },
        OptionsPerturbationCase {
            label: "011_global_once",
            prepend: false,
            global: true,
            once: true,
        },
        OptionsPerturbationCase {
            label: "100_prepend",
            prepend: true,
            global: false,
            once: false,
        },
        OptionsPerturbationCase {
            label: "101_prepend_once",
            prepend: true,
            global: false,
            once: true,
        },
        OptionsPerturbationCase {
            label: "110_prepend_global",
            prepend: true,
            global: true,
            once: false,
        },
        OptionsPerturbationCase {
            label: "111_all_three",
            prepend: true,
            global: true,
            once: true,
        },
    ];

    #[test]
    fn listener_options_three_boolean_axes_compose_orthogonally() {
        let mut failures = Vec::new();
        for case in OPTIONS_CASES {
            let mut opts = ListenerOptions::default();
            if case.prepend {
                opts = opts.prepend();
            }
            if case.global {
                opts = opts.global();
            }
            if case.once {
                opts = opts.once();
            }
            let actual = (opts.is_prepend(), opts.is_global(), opts.is_once());
            let expected = (case.prepend, case.global, case.once);
            if actual != expected {
                failures.push(format!(
                    "{}: got {actual:?}, expected {expected:?}",
                    case.label
                ));
            }
        }
        assert_all_ok("OPTIONS_CASES", failures);
    }

    // -----------------------------------------------------------------------
    // 3. Boundary & Fail-Closed Error Normalization Table
    // -----------------------------------------------------------------------

    const NORMALIZATION_CASES: &[ErrorNormalizationCase] = &[
        ErrorNormalizationCase {
            label: "invocation_panic_preserved_without_converting_to_returned_error",
            input: NormalizationInput::AlreadyNormalizedPanic("leaf-panic-diag"),
            expected_diag: Some("leaf-panic-diag"),
            expected_kind: Some(InvocationFailureKind::Panic),
            expected_around_dispatch_structural: false,
        },
        ErrorNormalizationCase {
            label: "dispatch_error_invocation_unwrapped_without_double_prefix",
            input: NormalizationInput::DispatchWrappedPanic("nested-chain-diag"),
            expected_diag: Some("nested-chain-diag"),
            expected_kind: Some(InvocationFailureKind::Panic),
            expected_around_dispatch_structural: false,
        },
        ErrorNormalizationCase {
            label: "dispatch_foreign_scope_preserved_as_structural_chain_error",
            input: NormalizationInput::DispatchStructuralForeignScope,
            expected_diag: None,
            expected_kind: None,
            expected_around_dispatch_structural: true,
        },
        ErrorNormalizationCase {
            label: "dispatch_contract_mismatch_preserved_as_structural_chain_error",
            input: NormalizationInput::DispatchStructuralContractMismatch("conflict.ev"),
            expected_diag: None,
            expected_kind: None,
            expected_around_dispatch_structural: true,
        },
        ErrorNormalizationCase {
            label: "custom_typed_error_formatted_once_as_returned_error",
            input: NormalizationInput::CustomTyped("typed-domain-failure"),
            expected_diag: Some("typed-domain-failure"),
            expected_kind: Some(InvocationFailureKind::ReturnedError),
            expected_around_dispatch_structural: false,
        },
    ];

    #[test]
    fn downcast_first_normalization_preserves_structured_errors_without_rewrapping() {
        let mut failures = Vec::new();
        for case in NORMALIZATION_CASES {
            match case.input {
                NormalizationInput::AlreadyNormalizedPanic(diag) => {
                    let norm_ret = normalize_returned(InvocationFailure::panic(diag.to_owned()));
                    if Some(norm_ret.kind()) != case.expected_kind
                        || Some(norm_ret.diagnostic()) != case.expected_diag
                    {
                        failures.push(format!(
                            "{}: normalize_returned got ({:?}, {:?})",
                            case.label,
                            norm_ret.kind(),
                            norm_ret.diagnostic()
                        ));
                    }
                    match normalize_around_returned(InvocationFailure::panic(diag.to_owned())) {
                        ChainError::Invocation(inv)
                            if Some(inv.kind()) == case.expected_kind
                                && Some(inv.diagnostic()) == case.expected_diag => {}
                        other => failures.push(format!(
                            "{}: normalize_around_returned got {other:?}",
                            case.label
                        )),
                    }
                }
                NormalizationInput::DispatchWrappedPanic(diag) => {
                    let err = DispatchError::Invocation(InvocationFailure::panic(diag.to_owned()));
                    match normalize_around_returned(err) {
                        ChainError::Invocation(inv)
                            if Some(inv.kind()) == case.expected_kind
                                && Some(inv.diagnostic()) == case.expected_diag => {}
                        other => failures.push(format!(
                            "{}: normalize_around_returned(DispatchError::Invocation) got {other:?}",
                            case.label
                        )),
                    }
                }
                NormalizationInput::DispatchStructuralForeignScope => {
                    debug_assert!(case.expected_around_dispatch_structural);
                    debug_assert!(case.expected_diag.is_none());
                    match normalize_around_returned(DispatchError::ForeignScope) {
                        ChainError::Dispatch(DispatchError::ForeignScope) => {}
                        other => failures.push(format!(
                            "{}: ForeignScope lost structural identity: {other:?}",
                            case.label
                        )),
                    }
                }
                NormalizationInput::DispatchStructuralContractMismatch(ev) => {
                    debug_assert!(case.expected_around_dispatch_structural);
                    debug_assert!(case.expected_diag.is_none());
                    let err = DispatchError::EventContractMismatch {
                        event: ev.to_owned(),
                    };
                    match normalize_around_returned(err) {
                        ChainError::Dispatch(DispatchError::EventContractMismatch {
                            ref event,
                        }) if event == ev => {}
                        other => failures.push(format!(
                            "{}: EventContractMismatch lost structural identity: {other:?}",
                            case.label
                        )),
                    }
                }
                NormalizationInput::CustomTyped(diag) => {
                    let norm_ret = normalize_returned(CustomLeafError(diag));
                    if Some(norm_ret.kind()) != case.expected_kind
                        || Some(norm_ret.diagnostic()) != case.expected_diag
                    {
                        failures.push(format!(
                            "{}: custom normalize_returned got ({:?}, {:?})",
                            case.label,
                            norm_ret.kind(),
                            norm_ret.diagnostic()
                        ));
                    }
                    match normalize_around_returned(CustomLeafError(diag)) {
                        ChainError::Invocation(inv)
                            if Some(inv.kind()) == case.expected_kind
                                && Some(inv.diagnostic()) == case.expected_diag => {}
                        other => failures.push(format!(
                            "{}: custom normalize_around_returned got {other:?}",
                            case.label
                        )),
                    }
                }
            }
        }
        assert_all_ok("NORMALIZATION_CASES", failures);
    }

    // -----------------------------------------------------------------------
    // 4. ChainError <-> DispatchError Roundtrip Invariants
    // -----------------------------------------------------------------------

    #[test]
    fn chain_error_and_dispatch_error_conversions_are_lossless() {
        let inv = InvocationFailure::returned("roundtrip".to_owned());
        let chain = ChainError::from(DispatchError::Invocation(inv));
        match DispatchError::from(chain) {
            DispatchError::Invocation(unwrapped) => {
                assert_eq!(unwrapped.diagnostic(), "roundtrip");
            }
            other => panic!("expected DispatchError::Invocation, got {other:?}"),
        }
        let structural = ChainError::from(DispatchError::ForeignScope);
        assert!(matches!(
            DispatchError::from(structural),
            DispatchError::ForeignScope
        ));
    }
}
