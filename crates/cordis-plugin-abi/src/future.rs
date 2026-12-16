//! Single non-self-referential FFI Future (`AbiFuture<T>`) and waker
//! (`FfiWaker` / `FfiWakerVtable`) for `stabby` native `cdylib` boundaries.
//!
//! Guarantees:
//! - Zero `stabby` `E0275` recursion (vtable signatures never mention `FfiWaker`).
//! - Both `poll` and `drop` catch panics (`catch_unwind`) and safely drop panic
//!   payloads without double-panic aborts across FFI.
//! - Polling after completion deterministically returns
//!   `AbiPoll::Ready(AbiOutcome::Err(AbiError::polled_after_completion()))`.

use core::ffi::c_void;
use core::future::Future;
use core::pin::Pin;
use core::task::{Context as TaskContext, Poll, RawWaker, RawWakerVTable, Waker};
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::bytes::AbiStr;
use crate::v1::{AbiError, AbiOutcome, AbiPoll};

/// Safely drops a panic payload across an FFI boundary, leaking any secondary
/// panic payload to prevent abort-on-double-panic across FFI.
pub fn drop_panic_payload(payload: Box<dyn std::any::Any + Send>) {
    if let Err(secondary) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        std::mem::forget(secondary);
    }
}

/// Extracts a diagnostic string from a panic payload and safely drops the
/// payload without risking a double-panic unwind across FFI.
#[must_use]
pub fn normalize_and_drop_panic(payload: Box<dyn std::any::Any + Send>) -> String {
    let msg = if let Some(msg) = payload.downcast_ref::<&str>() {
        (*msg).to_owned()
    } else if let Some(msg) = payload.downcast_ref::<String>() {
        msg.clone()
    } else {
        "non-string panic payload".to_owned()
    };
    drop_panic_payload(payload);
    msg
}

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
    vtable: &'static FfiWakerVtable,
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
            core::ptr::null()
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

impl FfiWaker {
    /// Wraps a `&std::task::Waker` into an FFI-safe [`FfiWaker`].
    ///
    /// If `waker` was created by this compilation unit from a host-owned
    /// [`FfiWaker`] (either owned or stack-borrowed during `poll_impl`), unwrap
    /// and clone the underlying [`FfiWaker`] directly so no `cdylib`-local
    /// vtable pointer can ever escape back into host wait queues across
    /// `dlclose` (`UnloadOnDrop`).
    #[must_use]
    pub fn from_std_waker(waker: &Waker) -> Self {
        if core::ptr::eq(waker.vtable(), &RAW_WAKER_VTABLE)
            || core::ptr::eq(waker.vtable(), &BORROWED_RAW_WAKER_VTABLE)
        {
            // SAFETY: `waker.data()` points to a live `FfiWaker` owned either by
            // `Box<FfiWaker>` (`RAW_WAKER_VTABLE`) or by `poll_impl`'s stack frame
            // (`BORROWED_RAW_WAKER_VTABLE`). Cloning returns an independent
            // `FfiWaker` whose vtable lives in the original host binary.
            let inner = unsafe { &*(waker.data() as *const FfiWaker) };
            return inner.clone();
        }
        let boxed = Box::into_raw(Box::new(waker.clone())) as *const c_void;
        Self {
            data: boxed,
            vtable: &STD_WAKER_VTABLE,
        }
    }

    /// Triggers a wakeup without consuming `self`.
    pub fn wake_by_ref(&self) {
        (self.vtable.wake)(self.data);
    }

    /// Converts this [`FfiWaker`] into a `std::task::Waker`.
    #[must_use]
    pub fn into_std_waker(self) -> Waker {
        let ptr = Box::into_raw(Box::new(self)) as *const ();
        // SAFETY: `RAW_WAKER_VTABLE` upholds all `RawWakerVTable` invariants.
        unsafe { Waker::from_raw(RawWaker::new(ptr, &RAW_WAKER_VTABLE)) }
    }
}

impl Clone for FfiWaker {
    fn clone(&self) -> Self {
        let data = (self.vtable.clone_data)(self.data);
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
            (self.vtable.drop)(data);
        }
    }
}

unsafe fn raw_waker_clone(ptr: *const ()) -> RawWaker {
    // SAFETY: `ptr` points to a live `Box<FfiWaker>`.
    let waker = unsafe { &*(ptr as *const FfiWaker) };
    let cloned = Box::into_raw(Box::new(waker.clone())) as *const ();
    RawWaker::new(cloned, &RAW_WAKER_VTABLE)
}

unsafe fn raw_waker_wake(ptr: *const ()) {
    // SAFETY: `ptr` owns a `Box<FfiWaker>`.
    let waker = unsafe { Box::from_raw(ptr as *mut FfiWaker) };
    waker.wake_by_ref();
    drop(waker);
}

unsafe fn raw_waker_wake_by_ref(ptr: *const ()) {
    // SAFETY: `ptr` points to a live `Box<FfiWaker>`.
    let waker = unsafe { &*(ptr as *const FfiWaker) };
    waker.wake_by_ref();
}

unsafe fn raw_waker_drop(ptr: *const ()) {
    // SAFETY: `ptr` owns a `Box<FfiWaker>`.
    unsafe { drop(Box::from_raw(ptr as *mut FfiWaker)) };
}

static RAW_WAKER_VTABLE: RawWakerVTable = RawWakerVTable::new(
    raw_waker_clone,
    raw_waker_wake,
    raw_waker_wake_by_ref,
    raw_waker_drop,
);

unsafe fn borrowed_raw_waker_clone(ptr: *const ()) -> RawWaker {
    // SAFETY: `ptr` points to a live stack-resident `FfiWaker` for the duration of `poll_impl`.
    // Cloning promotes it to an owned `Box<FfiWaker>` with `RAW_WAKER_VTABLE`.
    let waker = unsafe { &*(ptr as *const FfiWaker) };
    let cloned = Box::into_raw(Box::new(waker.clone())) as *const ();
    RawWaker::new(cloned, &RAW_WAKER_VTABLE)
}

unsafe fn borrowed_raw_waker_wake(ptr: *const ()) {
    // SAFETY: `ptr` points to a live stack-resident `FfiWaker`.
    let waker = unsafe { &*(ptr as *const FfiWaker) };
    waker.wake_by_ref();
}

unsafe fn borrowed_raw_waker_wake_by_ref(ptr: *const ()) {
    // SAFETY: `ptr` points to a live stack-resident `FfiWaker`.
    let waker = unsafe { &*(ptr as *const FfiWaker) };
    waker.wake_by_ref();
}

unsafe fn borrowed_raw_waker_drop(_ptr: *const ()) {
    // Stack-owned `FfiWaker` is dropped by `poll_impl` when it returns.
}

static BORROWED_RAW_WAKER_VTABLE: RawWakerVTable = RawWakerVTable::new(
    borrowed_raw_waker_clone,
    borrowed_raw_waker_wake,
    borrowed_raw_waker_wake_by_ref,
    borrowed_raw_waker_drop,
);

struct PinnedFutureSlot<F> {
    completed: bool,
    fut: core::mem::ManuallyDrop<F>,
}

/// Single FFI-safe boxed future returning [`AbiOutcome<T>`].
///
/// Replaces both `stabby::future::DynFuture` and the legacy `FfiFuture<T>`.
#[stabby::stabby]
#[repr(C)]
pub struct AbiFuture<T> {
    data: *mut c_void,
    poll_fn: extern "C" fn(*mut c_void, FfiWaker) -> AbiPoll<T>,
    drop_fn: extern "C" fn(*mut c_void),
}

// SAFETY: `AbiFuture::new` requires `F: Send + 'static` and `T: Send + 'static`.
unsafe impl<T: Send> Send for AbiFuture<T> {}

impl<T: Send + stabby::IStable + 'static> AbiFuture<T> {
    /// Boxes a `'static + Send` future returning [`AbiOutcome<T>`] into an
    /// FFI-safe [`AbiFuture<T>`] with built-in panic containment and
    /// post-completion enforcement.
    #[must_use]
    pub fn new<F>(future: F) -> Self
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

                // Zero-allocation stack-borrowed `Waker`: only allocates a `Box<FfiWaker>`
                // if the future clones the waker (e.g. parks on `Poll::Pending`).
                let raw_waker = RawWaker::new(
                    (&ffi_waker as *const FfiWaker) as *const (),
                    &BORROWED_RAW_WAKER_VTABLE,
                );
                // SAFETY: `ffi_waker` remains pinned on this stack frame until `waker` and
                // `cx` are dropped before `poll_impl` returns, and `borrowed_raw_waker_clone`
                // promotes any clone to an owned `Box<FfiWaker>`.
                let waker = unsafe { Waker::from_raw(raw_waker) };
                let mut cx = TaskContext::from_waker(&waker);
                let result = catch_unwind(AssertUnwindSafe(|| {
                    // SAFETY: `state` lives in a `Box` and is never moved until dropped.
                    let pinned = unsafe { Pin::new_unchecked(&mut *state.fut) };
                    pinned.poll(&mut cx)
                }));
                drop(waker);
                drop(ffi_waker);

                match result {
                    Ok(Poll::Pending) => AbiPoll::Pending,
                    Ok(Poll::Ready(outcome)) => {
                        // Mark completed BEFORE dropping `fut` so a panicking `F::drop`
                        // can never leave the slot pollable or trigger a double-drop.
                        state.completed = true;
                        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| {
                            // SAFETY: `state.completed` was false and is now true, so `fut`
                            // is dropped at most once and never accessed again.
                            unsafe { core::mem::ManuallyDrop::drop(&mut state.fut) };
                        })) {
                            drop_panic_payload(payload);
                        }
                        AbiPoll::Ready(outcome)
                    }
                    Err(payload) => {
                        let msg = normalize_and_drop_panic(payload);
                        state.completed = true;
                        if let Err(drop_err) = catch_unwind(AssertUnwindSafe(|| {
                            // SAFETY: `state.completed` was false and is now true, so `fut`
                            // is dropped at most once and never accessed again.
                            unsafe { core::mem::ManuallyDrop::drop(&mut state.fut) };
                        })) {
                            drop_panic_payload(drop_err);
                        }
                        AbiPoll::Ready(AbiOutcome::Panicked(AbiStr::from_string(msg)))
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
                        // SAFETY: `boxed.completed` was false and is now true, so `fut`
                        // is dropped at most once; `boxed` itself deallocates cleanly after.
                        unsafe { core::mem::ManuallyDrop::drop(&mut boxed.fut) };
                    })) {
                        drop_panic_payload(drop_err);
                    }
                }
            })) {
                drop_panic_payload(payload);
            }
        }

        let boxed = Box::into_raw(Box::new(PinnedFutureSlot {
            completed: false,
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
        Self::ready(AbiOutcome::Panicked(AbiStr::from_string(message.into())))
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
