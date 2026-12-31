//! Single non-self-referential FFI Future (`AbiFuture<T>`) and waker
//! (`FfiWaker` / `FfiWakerVtable`) for `stabby` native `cdylib` boundaries.
//!
//! Guarantees:
//! - `NonNull<FfiWakerVtable>` avoids spurious `'static` reference validity
//!   across `cdylib` `dlclose`, while [`AbiFuture::new_with_waker_lease`] pins
//!   the caller's library lease inside any promoted `std::task::Waker` clone.
//! - Zero `stabby` `E0275` recursion (vtable signatures never mention `FfiWaker`).
//! - Both `poll` and `drop` catch panics (`catch_unwind`) and safely drop panic
//!   payloads via [`crate::ffi_util`] without double-panic aborts across FFI.
//! - Cross-FFI waker cloning aborts deterministically on panic rather than
//!   returning a poisoned null waker that silently strands tasks.
//! - Polling after completion deterministically returns
//!   `AbiPoll::Ready(AbiOutcome::Err(AbiError::polled_after_completion()))`.

use core::any::Any;
use core::ffi::c_void;
use core::future::Future;
use core::pin::Pin;
use core::ptr::NonNull;
use core::task::{Context as TaskContext, Poll, RawWaker, RawWakerVTable, Waker};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use crate::bytes::AbiStr;
pub use crate::ffi_util::{drop_panic_payload, normalize_and_drop_panic};
use crate::v1::{AbiError, AbiOutcome, AbiPoll};

/// Non-self-referential vtable for [`FfiWaker`].
#[stabby::stabby]
#[repr(C)]
pub struct FfiWakerVtable {
    /// Signals the underlying task without consuming `data`.
    pub wake: extern "C" fn(*const c_void),
    /// Clones `data` and returns an independent handle owned by the caller.
    pub clone_data: extern "C" fn(*const c_void) -> *const c_void,
    /// Releases `data`.
    pub drop: extern "C" fn(*const c_void),
}

/// Non-self-referential FFI-safe waker passed to [`AbiFuture`] poll functions.
#[stabby::stabby]
#[repr(C)]
pub struct FfiWaker {
    data: *const c_void,
    vtable: NonNull<FfiWakerVtable>,
}

// SAFETY: `FfiWaker` wraps a `Send + Sync` `std::task::Waker` (or equivalent
// thread-safe host waker) managed through `vtable`.
unsafe impl Send for FfiWaker {}
unsafe impl Sync for FfiWaker {}

extern "C" fn std_waker_wake(data: *const c_void) {
    if data.is_null() {
        return;
    }
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `data` was created by `Box::into_raw(Box::new(waker))`.
        let waker = unsafe { &*(data as *const Waker) };
        waker.wake_by_ref();
    })) {
        drop_panic_payload(payload);
    }
}

extern "C" fn std_waker_clone(data: *const c_void) -> *const c_void {
    if data.is_null() {
        return core::ptr::null();
    }
    match catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `data` was created by `Box::into_raw(Box::new(waker))`.
        let waker = unsafe { &*(data as *const Waker) };
        Box::into_raw(Box::new(waker.clone())) as *const c_void
    })) {
        Ok(ptr) => ptr,
        Err(payload) => {
            drop_panic_payload(payload);
            std::process::abort();
        }
    }
}

extern "C" fn std_waker_drop(data: *const c_void) {
    if data.is_null() {
        return;
    }
    if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `data` was created by `Box::into_raw(Box::new(waker))`.
        unsafe { drop(Box::from_raw(data as *mut Waker)) };
    })) {
        drop_panic_payload(payload);
    }
}

static STD_WAKER_VTABLE: FfiWakerVtable = FfiWakerVtable {
    wake: std_waker_wake,
    clone_data: std_waker_clone,
    drop: std_waker_drop,
};

#[inline]
const fn std_waker_vtable_ptr() -> NonNull<FfiWakerVtable> {
    // SAFETY: `STD_WAKER_VTABLE` is a static with a non-null address.
    unsafe { NonNull::new_unchecked((&raw const STD_WAKER_VTABLE).cast_mut()) }
}

struct OwnedPollWaker {
    ffi_waker: FfiWaker,
    lease: Option<Arc<dyn Any + Send + Sync>>,
}

struct BorrowedPollWaker<'a> {
    ffi_waker: &'a FfiWaker,
    lease: &'a Option<Arc<dyn Any + Send + Sync>>,
}

impl FfiWaker {
    /// Constructs an [`FfiWaker`] from raw opaque data and a non-null vtable pointer.
    ///
    /// # Safety
    /// `vtable` must remain valid for all `wake`, `clone_data`, and `drop` operations
    /// across the lifetime of this [`FfiWaker`] and its clones.
    #[must_use]
    pub const unsafe fn from_raw_parts(
        data: *const c_void,
        vtable: NonNull<FfiWakerVtable>,
    ) -> Self {
        Self { data, vtable }
    }

    /// Wraps a `&std::task::Waker` into an FFI-safe [`FfiWaker`].
    ///
    /// If `waker` was created by this compilation unit from an underlying
    /// [`FfiWaker`] (either heap-promoted or stack-borrowed during `poll_impl`)
    /// without an attached library lease, unwraps and clones the underlying
    /// [`FfiWaker`] directly so no `cdylib`-local vtable pointer escapes back
    /// into host wait queues across `dlclose`.
    #[must_use]
    pub fn from_std_waker(waker: &Waker) -> Self {
        if core::ptr::eq(waker.vtable(), &RAW_WAKER_VTABLE) {
            // SAFETY: `waker.data()` points to a live `Box<OwnedPollWaker>`.
            let inner = unsafe { &*(waker.data() as *const OwnedPollWaker) };
            if inner.lease.is_none() {
                return inner.ffi_waker.clone();
            }
        } else if core::ptr::eq(waker.vtable(), &BORROWED_RAW_WAKER_VTABLE) {
            // SAFETY: `waker.data()` points to `poll_impl`'s stack `BorrowedPollWaker`.
            let inner = unsafe { &*(waker.data() as *const BorrowedPollWaker<'_>) };
            if inner.lease.is_none() {
                return inner.ffi_waker.clone();
            }
        }
        let boxed = Box::into_raw(Box::new(waker.clone())) as *const c_void;
        Self {
            data: boxed,
            vtable: std_waker_vtable_ptr(),
        }
    }

    /// Triggers a wakeup without consuming `self`.
    pub fn wake_by_ref(&self) {
        // SAFETY: `self.vtable` points to a live `FfiWakerVtable`.
        (unsafe { self.vtable.as_ref() }.wake)(self.data);
    }

    /// Converts this [`FfiWaker`] into a `std::task::Waker`.
    #[must_use]
    pub fn into_std_waker(self) -> Waker {
        self.into_std_waker_with_lease(None)
    }

    /// Converts this [`FfiWaker`] into a `std::task::Waker` pinning `lease`
    /// for as long as the `Waker` or any clone of it remains alive.
    #[must_use]
    pub fn into_std_waker_with_lease(self, lease: Option<Arc<dyn Any + Send + Sync>>) -> Waker {
        let ptr = Box::into_raw(Box::new(OwnedPollWaker {
            ffi_waker: self,
            lease,
        })) as *const ();
        // SAFETY: `RAW_WAKER_VTABLE` upholds all `RawWakerVTable` invariants.
        unsafe { Waker::from_raw(RawWaker::new(ptr, &RAW_WAKER_VTABLE)) }
    }
}

impl Clone for FfiWaker {
    fn clone(&self) -> Self {
        let clone_fn = unsafe { self.vtable.as_ref() }.clone_data;
        let data = match catch_unwind(AssertUnwindSafe(|| clone_fn(self.data))) {
            Ok(ptr) => ptr,
            Err(payload) => {
                drop_panic_payload(payload);
                std::process::abort();
            }
        };
        if !self.data.is_null() && data.is_null() {
            std::process::abort();
        }
        Self {
            data,
            vtable: self.vtable,
        }
    }
}

impl Drop for FfiWaker {
    fn drop(&mut self) {
        let data = core::mem::replace(&mut self.data, core::ptr::null());
        if !data.is_null() {
            let drop_fn = unsafe { self.vtable.as_ref() }.drop;
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| drop_fn(data))) {
                drop_panic_payload(payload);
            }
        }
    }
}

unsafe fn raw_waker_clone(ptr: *const ()) -> RawWaker {
    // SAFETY: `ptr` points to a live `Box<OwnedPollWaker>`.
    let owned = unsafe { &*(ptr as *const OwnedPollWaker) };
    let cloned = Box::into_raw(Box::new(OwnedPollWaker {
        ffi_waker: owned.ffi_waker.clone(),
        lease: owned.lease.clone(),
    })) as *const ();
    RawWaker::new(cloned, &RAW_WAKER_VTABLE)
}

unsafe fn raw_waker_wake(ptr: *const ()) {
    // SAFETY: `ptr` owns a `Box<OwnedPollWaker>`.
    let owned = unsafe { Box::from_raw(ptr as *mut OwnedPollWaker) };
    owned.ffi_waker.wake_by_ref();
    drop(owned);
}

unsafe fn raw_waker_wake_by_ref(ptr: *const ()) {
    // SAFETY: `ptr` points to a live `Box<OwnedPollWaker>`.
    let owned = unsafe { &*(ptr as *const OwnedPollWaker) };
    owned.ffi_waker.wake_by_ref();
}

unsafe fn raw_waker_drop(ptr: *const ()) {
    // SAFETY: `ptr` owns a `Box<OwnedPollWaker>`. Drop `ffi_waker` BEFORE
    // `lease` (field declaration order) so any guest vtable `drop` executes
    // while `lease` still pins the guest `cdylib` in memory.
    unsafe { drop(Box::from_raw(ptr as *mut OwnedPollWaker)) };
}

static RAW_WAKER_VTABLE: RawWakerVTable = RawWakerVTable::new(
    raw_waker_clone,
    raw_waker_wake,
    raw_waker_wake_by_ref,
    raw_waker_drop,
);

unsafe fn borrowed_raw_waker_clone(ptr: *const ()) -> RawWaker {
    // SAFETY: `ptr` points to a live stack-resident `BorrowedPollWaker` for `poll_impl`.
    let borrowed = unsafe { &*(ptr as *const BorrowedPollWaker<'_>) };
    let cloned = Box::into_raw(Box::new(OwnedPollWaker {
        ffi_waker: borrowed.ffi_waker.clone(),
        lease: borrowed.lease.clone(),
    })) as *const ();
    RawWaker::new(cloned, &RAW_WAKER_VTABLE)
}

unsafe fn borrowed_raw_waker_wake(ptr: *const ()) {
    // SAFETY: `ptr` points to a live stack-resident `BorrowedPollWaker`.
    let borrowed = unsafe { &*(ptr as *const BorrowedPollWaker<'_>) };
    borrowed.ffi_waker.wake_by_ref();
}

unsafe fn borrowed_raw_waker_wake_by_ref(ptr: *const ()) {
    // SAFETY: `ptr` points to a live stack-resident `BorrowedPollWaker`.
    let borrowed = unsafe { &*(ptr as *const BorrowedPollWaker<'_>) };
    borrowed.ffi_waker.wake_by_ref();
}

unsafe fn borrowed_raw_waker_drop(_ptr: *const ()) {
    // Stack-owned `BorrowedPollWaker` is dropped by `poll_impl` before returning.
}

static BORROWED_RAW_WAKER_VTABLE: RawWakerVTable = RawWakerVTable::new(
    borrowed_raw_waker_clone,
    borrowed_raw_waker_wake,
    borrowed_raw_waker_wake_by_ref,
    borrowed_raw_waker_drop,
);

struct PinnedFutureSlot<F> {
    completed: bool,
    waker_lease: Option<Arc<dyn Any + Send + Sync>>,
    fut: core::mem::ManuallyDrop<F>,
}

/// Single FFI-safe boxed future returning [`AbiOutcome<T>`].
///
/// Implements [`Unpin`] unconditionally (its payload is heap-pinned inside
/// `PinnedFutureSlot<F>`), enabling `LibraryPinnedTask` to hold `AbiFuture<()>`
/// inline with zero outer `Box::pin`.
#[stabby::stabby]
#[repr(C)]
pub struct AbiFuture<T> {
    data: *mut c_void,
    poll_fn: extern "C" fn(*mut c_void, FfiWaker) -> AbiPoll<T>,
    drop_fn: extern "C" fn(*mut c_void),
}

// SAFETY: `AbiFuture::new*` requires `F: Send + 'static` and `T: Send + 'static`.
unsafe impl<T: Send> Send for AbiFuture<T> {}
impl<T> Unpin for AbiFuture<T> {}

impl<T: Send + stabby::IStable + 'static> AbiFuture<T> {
    /// Boxes a `'static + Send` future returning [`AbiOutcome<T>`] into an
    /// FFI-safe [`AbiFuture<T>`] with built-in panic containment and
    /// post-completion enforcement.
    #[must_use]
    pub fn new<F>(future: F) -> Self
    where
        F: Future<Output = AbiOutcome<T>> + Send + 'static,
    {
        Self::new_inner(future, None)
    }

    /// Boxes a `'static + Send` future returning [`AbiOutcome<T>`] while
    /// attaching `waker_lease` to every `Waker` cloned from incoming FFI polls,
    /// preventing `dlclose` of a guest `cdylib` while a guest waker remains
    /// parked in host wait queues.
    #[must_use]
    pub fn new_with_waker_lease<F>(future: F, waker_lease: Arc<dyn Any + Send + Sync>) -> Self
    where
        F: Future<Output = AbiOutcome<T>> + Send + 'static,
    {
        Self::new_inner(future, Some(waker_lease))
    }

    fn new_inner<F>(future: F, waker_lease: Option<Arc<dyn Any + Send + Sync>>) -> Self
    where
        F: Future<Output = AbiOutcome<T>> + Send + 'static,
    {
        extern "C" fn poll_impl<T, F>(data: *mut c_void, ffi_waker: FfiWaker) -> AbiPoll<T>
        where
            F: Future<Output = AbiOutcome<T>> + Send + 'static,
        {
            match catch_unwind(AssertUnwindSafe(move || {
                if data.is_null() {
                    return AbiPoll::Ready(AbiOutcome::Err(AbiError::polled_after_completion()));
                }
                // SAFETY: `data` points to a heap-allocated `PinnedFutureSlot<F>` owned by
                // `AbiFuture<T>`, pinned in place for its entire lifetime.
                let state = unsafe { &mut *data.cast::<PinnedFutureSlot<F>>() };
                if state.completed {
                    return AbiPoll::Ready(AbiOutcome::Err(AbiError::polled_after_completion()));
                }

                let result = {
                    let borrowed = BorrowedPollWaker {
                        ffi_waker: &ffi_waker,
                        lease: &state.waker_lease,
                    };
                    let raw_waker = RawWaker::new(
                        (&raw const borrowed).cast::<()>(),
                        &BORROWED_RAW_WAKER_VTABLE,
                    );
                    // SAFETY: `borrowed` remains live on this stack frame until `waker`
                    // and `cx` are dropped at the end of this block, and any `.clone()`
                    // promotes to a heap-owned `OwnedPollWaker`.
                    let waker = unsafe { Waker::from_raw(raw_waker) };
                    let mut cx = TaskContext::from_waker(&waker);
                    let polled = catch_unwind(AssertUnwindSafe(|| {
                        // SAFETY: `state` lives in a `Box` and is never moved until dropped.
                        let pinned = unsafe { Pin::new_unchecked(&mut *state.fut) };
                        pinned.poll(&mut cx)
                    }));
                    drop(waker);
                    polled
                };
                drop(ffi_waker);

                match result {
                    Ok(Poll::Pending) => AbiPoll::Pending,
                    Ok(Poll::Ready(outcome)) => {
                        state.completed = true;
                        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                            // SAFETY: `state.completed` transitioned `false -> true` once.
                            unsafe { core::mem::ManuallyDrop::drop(&mut state.fut) };
                        })) {
                            drop_panic_payload(payload);
                        }
                        state.waker_lease = None;
                        AbiPoll::Ready(outcome)
                    }
                    Err(payload) => {
                        let msg = normalize_and_drop_panic(payload);
                        state.completed = true;
                        if let Err(drop_err) = catch_unwind(AssertUnwindSafe(|| {
                            // SAFETY: `state.completed` transitioned `false -> true` once.
                            unsafe { core::mem::ManuallyDrop::drop(&mut state.fut) };
                        })) {
                            drop_panic_payload(drop_err);
                        }
                        state.waker_lease = None;
                        AbiPoll::Ready(AbiOutcome::Panicked(AbiStr::from_str_truncated(&msg)))
                    }
                }
            })) {
                Ok(poll) => poll,
                Err(payload) => {
                    drop_panic_payload(payload);
                    AbiPoll::Ready(AbiOutcome::Panicked(AbiStr::from_str_slice(
                        "panic inside AbiFuture::poll_impl trampoline",
                    )))
                }
            }
        }

        extern "C" fn drop_impl<F>(data: *mut c_void) {
            if data.is_null() {
                return;
            }
            if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: `data` was allocated by `Box::into_raw(Box::new(PinnedFutureSlot { ... }))`.
                let mut boxed = unsafe { Box::from_raw(data.cast::<PinnedFutureSlot<F>>()) };
                if !boxed.completed {
                    boxed.completed = true;
                    if let Err(drop_err) = catch_unwind(AssertUnwindSafe(|| {
                        // SAFETY: `boxed.completed` transitioned `false -> true` once.
                        unsafe { core::mem::ManuallyDrop::drop(&mut boxed.fut) };
                    })) {
                        drop_panic_payload(drop_err);
                    }
                }
                boxed.waker_lease = None;
            })) {
                drop_panic_payload(payload);
            }
        }

        let boxed = Box::into_raw(Box::new(PinnedFutureSlot {
            completed: false,
            waker_lease,
            fut: core::mem::ManuallyDrop::new(future),
        })) as *mut c_void;
        Self {
            data: boxed,
            poll_fn: poll_impl::<T, F>,
            drop_fn: drop_impl::<F>,
        }
    }

    /// Creates an immediately ready [`AbiFuture<T>`] resolving to `outcome`.
    #[must_use]
    pub fn ready(outcome: AbiOutcome<T>) -> Self {
        Self::new(core::future::ready(outcome))
    }

    /// Creates an immediately ready [`AbiFuture<T>`] resolving to `AbiOutcome::Ok(value)`.
    #[must_use]
    pub fn ok(value: T) -> Self {
        Self::ready(AbiOutcome::Ok(value))
    }

    /// Creates an immediately ready [`AbiFuture<T>`] resolving to `AbiOutcome::Err(error)`.
    #[must_use]
    pub fn err(error: AbiError) -> Self {
        Self::ready(AbiOutcome::Err(error))
    }

    /// Creates an immediately ready [`AbiFuture<T>`] resolving to `AbiOutcome::Panicked`.
    #[must_use]
    pub fn panicked(message: impl Into<String>) -> Self {
        let msg = message.into();
        Self::ready(AbiOutcome::Panicked(AbiStr::from_str_truncated(&msg)))
    }
}

impl<T> Drop for AbiFuture<T> {
    fn drop(&mut self) {
        let data = core::mem::replace(&mut self.data, core::ptr::null_mut());
        if !data.is_null() {
            (self.drop_fn)(data);
        }
    }
}

impl<T: Send + 'static> Future for AbiFuture<T> {
    type Output = AbiOutcome<T>;

    fn poll(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let ffi_waker = FfiWaker::from_std_waker(cx.waker());
        match (this.poll_fn)(this.data, ffi_waker) {
            AbiPoll::Pending => Poll::Pending,
            AbiPoll::Ready(outcome) => Poll::Ready(outcome),
        }
    }
}

#[cfg(test)]
mod tests;
