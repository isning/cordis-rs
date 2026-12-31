#[cfg(any(cordis_bun_linked, test))]
use super::Error;
#[cfg(any(cordis_bun_linked, test))]
use parking_lot::Mutex;

/// Observable state tag for the process-wide 5-state embedded Bun control VM slot.
#[cfg(any(cordis_bun_linked, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DomainSlotTag {
    Idle,
    Starting,
    Active,
    Reaping,
    Poisoned,
}

/// Process-wide 5-state single-instance state machine for the embedded Bun
/// control VM (`Idle`, `Starting`, `Active`, `Reaping`, `Poisoned`).
#[cfg(any(cordis_bun_linked, test))]
pub(super) enum DomainSlot<R> {
    Idle,
    Starting,
    Active,
    Reaping(R),
    Poisoned,
}

#[cfg(any(cordis_bun_linked, test))]
impl<R> DomainSlot<R> {
    #[inline]
    pub(super) const fn tag(&self) -> DomainSlotTag {
        match self {
            Self::Idle => DomainSlotTag::Idle,
            Self::Starting => DomainSlotTag::Starting,
            Self::Active => DomainSlotTag::Active,
            Self::Reaping(_) => DomainSlotTag::Reaping,
            Self::Poisoned => DomainSlotTag::Poisoned,
        }
    }

    pub(super) fn acquire<'a>(
        slot: &'a Mutex<Self>,
    ) -> Result<(StartGuard<'a, R>, Option<R>), Error> {
        let mut guard = slot.lock();
        match std::mem::replace(&mut *guard, Self::Idle) {
            Self::Idle => {
                *guard = Self::Starting;
                drop(guard);
                Ok((StartGuard::new(slot), None))
            }
            Self::Reaping(reaper) => {
                *guard = Self::Starting;
                drop(guard);
                Ok((StartGuard::new(slot), Some(reaper)))
            }
            Self::Starting => {
                *guard = Self::Starting;
                Err(Error::DomainInUse)
            }
            Self::Active => {
                *guard = Self::Active;
                Err(Error::DomainInUse)
            }
            Self::Poisoned => {
                *guard = Self::Poisoned;
                Err(Error::Unavailable)
            }
        }
    }

    pub(super) fn verify_after_reaper(slot: &Mutex<Self>, reaper_clean: bool) -> Result<(), Error> {
        let mut guard = slot.lock();
        if !reaper_clean {
            *guard = Self::Poisoned;
            return Err(Error::Unavailable);
        }
        if !matches!(*guard, Self::Starting) {
            return Err(Error::Unavailable);
        }
        Ok(())
    }

    pub(super) fn finish_close(slot: &Mutex<Self>, join_clean: bool) -> Result<(), Error> {
        let mut guard = slot.lock();
        if !join_clean || matches!(*guard, Self::Poisoned) {
            *guard = Self::Poisoned;
            return Err(Error::Unavailable);
        }
        *guard = Self::Idle;
        Ok(())
    }

    pub(super) fn begin_reap(slot: &Mutex<Self>, reaper: R) -> Result<(), R> {
        let mut guard = slot.lock();
        if matches!(*guard, Self::Poisoned) {
            return Err(reaper);
        }
        *guard = Self::Reaping(reaper);
        Ok(())
    }

    pub(super) fn poison(slot: &Mutex<Self>) {
        *slot.lock() = Self::Poisoned;
    }
}

/// RAII startup guard rolling `Starting` back to `Idle` on early abort without
/// ever overwriting `Poisoned` or any non-`Starting` state.
#[cfg(any(cordis_bun_linked, test))]
pub(super) struct StartGuard<'a, R> {
    slot: &'a Mutex<DomainSlot<R>>,
    committed: bool,
}

#[cfg(any(cordis_bun_linked, test))]
impl<'a, R> StartGuard<'a, R> {
    fn new(slot: &'a Mutex<DomainSlot<R>>) -> Self {
        Self {
            slot,
            committed: false,
        }
    }

    /// Commits `Starting -> Active` strictly when the slot is still `Starting`.
    pub(super) fn commit(mut self) -> Result<(), Error> {
        self.committed = true;
        let mut slot = self.slot.lock();
        if matches!(*slot, DomainSlot::Starting) {
            *slot = DomainSlot::Active;
            Ok(())
        } else {
            Err(Error::Unavailable)
        }
    }

    /// Deterministically transitions the slot to terminal `Poisoned`.
    pub(super) fn poison(mut self) {
        self.committed = true;
        *self.slot.lock() = DomainSlot::Poisoned;
    }
}

#[cfg(any(cordis_bun_linked, test))]
impl<R> Drop for StartGuard<'_, R> {
    fn drop(&mut self) {
        if !self.committed {
            let mut slot = self.slot.lock();
            if matches!(*slot, DomainSlot::Starting) {
                *slot = DomainSlot::Idle;
            }
        }
    }
}

#[cfg(cordis_bun_linked)]
mod native {
    use super::{DomainSlot, Error};
    use parking_lot::Mutex;
    use std::ffi::{CStr, CString, c_char, c_void};
    use std::marker::PhantomData;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;
    use std::ptr::NonNull;
    use std::rc::Rc;
    use std::sync::mpsc::{self, TryRecvError};
    use std::thread::{self, JoinHandle, ThreadId};
    use tokio::sync::oneshot;

    unsafe extern "C" {
        fn cordis_bun_domain_open(argc: i32, argv: *const *const c_char) -> i32;
        fn cordis_bun_domain_import(path: *const c_char) -> i32;
        fn cordis_bun_domain_close() -> i32;
        fn cordis_bun_domain_wait() -> i32;
        fn cordis_bun_domain_wake(token: *const c_void);
        fn cordis_bun_domain_call_i32(name: *const c_char, argument: i32, output: *mut i32) -> i32;
        fn cordis_bun_domain_call_payload(
            name: *const c_char,
            argument: i32,
            payload: *const u8,
            length: usize,
            output: *mut i32,
        ) -> i32;
        fn cordis_bun_domain_interrupt_token() -> *mut c_void;
        fn cordis_bun_domain_release_token(token: *mut c_void);
    }

    static DOMAIN_SLOT: Mutex<DomainSlot<JoinHandle<()>>> = Mutex::new(DomainSlot::Idle);

    struct Argv([*const c_char; 2]);

    // SAFETY: every pointer refers to immutable process-lifetime storage or null.
    unsafe impl Sync for Argv {}

    static ARGV: Argv = Argv([c"cordis-bun".as_ptr(), std::ptr::null()]);

    struct Wake(NonNull<c_void>);

    // SAFETY: this handle owns a Bun VmHandle, whose wake and release functions
    // are defined for any thread. No JS state is accessed via this pointer.
    unsafe impl Send for Wake {}
    unsafe impl Sync for Wake {}

    impl Wake {
        fn notify(&self) {
            unsafe { cordis_bun_domain_wake(self.0.as_ptr()) };
        }
    }

    impl Drop for Wake {
        fn drop(&mut self) {
            unsafe { cordis_bun_domain_release_token(self.0.as_ptr()) }
        }
    }

    fn check(operation: &'static str, status: i32) -> Result<(), Error> {
        if status == 0 {
            Ok(())
        } else {
            Err(Error::Native { operation, status })
        }
    }

    /// Thread-affine access to the current Bun control VM.
    pub struct Vm {
        _thread: PhantomData<Rc<()>>,
        open: bool,
    }

    impl Vm {
        /// Import a module and wait for evaluation to settle.
        pub fn import(&mut self, path: &Path) -> Result<(), Error> {
            let path = CString::new(path.as_os_str().as_bytes()).map_err(|_| Error::InvalidPath)?;
            check("import", unsafe { cordis_bun_domain_import(path.as_ptr()) })
        }

        /// Invoke a registered control function and settle its integer result.
        pub fn call_i32(&mut self, name: &CStr, argument: i32) -> Result<i32, Error> {
            let mut output = 0;
            check("call", unsafe {
                cordis_bun_domain_call_i32(name.as_ptr(), argument, &mut output)
            })?;
            Ok(output)
        }

        /// Call a registered function with a projection identifier and UTF-8 payload.
        pub fn call_payload(
            &mut self,
            name: &CStr,
            argument: i32,
            payload: &str,
        ) -> Result<i32, Error> {
            let mut result = 0;
            check("call", unsafe {
                cordis_bun_domain_call_payload(
                    name.as_ptr(),
                    argument,
                    payload.as_ptr(),
                    payload.len(),
                    &mut result,
                )
            })?;
            Ok(result)
        }

        fn close(&mut self) -> Result<(), Error> {
            self.open = false;
            check("close", unsafe { cordis_bun_domain_close() })
        }
    }

    impl Drop for Vm {
        fn drop(&mut self) {
            if self.open {
                let _ = self.close();
            }
        }
    }

    type Job = Box<dyn FnOnce(&mut Vm) + Send>;

    /// A single Bun control VM serviced on a Rust-owned thread.
    pub struct Domain {
        queue: Option<mpsc::Sender<Job>>,
        wake: Option<Wake>,
        thread: Option<JoinHandle<Result<(), Error>>>,
        bun_thread_id: ThreadId,
    }

    impl Domain {
        /// Start the embedded control VM, waiting for native initialization.
        ///
        /// If a previous [`Domain`] is currently being reaped by the dedicated OS
        /// reaper thread, this method unlocks `DOMAIN_SLOT` before joining the
        /// reaper so concurrent callers observe `Error::DomainInUse` instead of
        /// deadlocking. Async callers on Tokio workers must use [`Self::start_async`].
        pub fn start() -> Result<Self, Error> {
            let (start_guard, pending_reaper) = DomainSlot::acquire(&DOMAIN_SLOT)?;
            if let Some(reaper) = pending_reaper {
                let reaper_ok = reaper.join().is_ok();
                DomainSlot::verify_after_reaper(&DOMAIN_SLOT, reaper_ok)?;
            }

            let (queue, requests) = mpsc::channel::<Job>();
            let (ready, started) = mpsc::sync_channel::<Result<(Wake, ThreadId), Error>>(0);
            let thread = thread::Builder::new()
                .name("cordis-bun".into())
                .spawn(move || {
                    // Bun retains the argv block until process exit.
                    if let Err(error) = check("open", unsafe {
                        cordis_bun_domain_open(1, ARGV.0.as_ptr())
                    }) {
                        let _ = ready.send(Err(error));
                        return Ok(());
                    }

                    let token = NonNull::new(unsafe { cordis_bun_domain_interrupt_token() });
                    let mut vm = Vm {
                        _thread: PhantomData,
                        open: true,
                    };
                    let tid = thread::current().id();
                    let result = if ready
                        .send(token.map(|t| (Wake(t), tid)).ok_or(Error::Unavailable))
                        .is_ok()
                        && token.is_some()
                    {
                        loop {
                            match requests.try_recv() {
                                Ok(job) => job(&mut vm),
                                Err(TryRecvError::Empty) => {
                                    if let Err(error) =
                                        check("wait", unsafe { cordis_bun_domain_wait() })
                                    {
                                        break Err(error);
                                    }
                                }
                                Err(TryRecvError::Disconnected) => break Ok(()),
                            }
                        }
                    } else {
                        Ok(())
                    };
                    let closed = vm.close();
                    result.and(closed)
                })
                .map_err(|error| Error::Spawn(error.to_string()))?;

            match started.recv() {
                Ok(Ok((wake, bun_thread_id))) => {
                    if let Err(err) = start_guard.commit() {
                        drop(queue);
                        wake.notify();
                        if thread.join().is_ok() {
                            drop(wake);
                        } else {
                            DomainSlot::poison(&DOMAIN_SLOT);
                            std::mem::forget(wake);
                        }
                        return Err(err);
                    }
                    Ok(Self {
                        queue: Some(queue),
                        wake: Some(wake),
                        thread: Some(thread),
                        bun_thread_id,
                    })
                }
                Ok(Err(error)) => {
                    if thread.join().is_err() {
                        start_guard.poison();
                        return Err(Error::Unavailable);
                    }
                    Err(error)
                }
                Err(_) => {
                    if thread.join().is_err() {
                        start_guard.poison();
                    }
                    Err(Error::Unavailable)
                }
            }
        }

        /// Async wrapper over [`Self::start`] via `tokio::task::spawn_blocking`,
        /// preventing Tokio worker threads from blocking on reaper `join()`.
        pub async fn start_async() -> Result<Self, Error> {
            tokio::task::spawn_blocking(Self::start)
                .await
                .map_err(|_| Error::Unavailable)?
        }

        /// Run an operation on the VM's owning thread.
        pub async fn run<R: Send + 'static>(
            &self,
            job: impl FnOnce(&mut Vm) -> Result<R, Error> + Send + 'static,
        ) -> Result<R, Error> {
            let (reply, result) = oneshot::channel();
            self.queue
                .as_ref()
                .ok_or(Error::Unavailable)?
                .send(Box::new(move |vm| {
                    let outcome = job(vm);
                    let _ = reply.send(outcome);
                }))
                .map_err(|_| Error::Unavailable)?;
            if let Some(wake) = &self.wake {
                wake.notify();
            }
            result.await.map_err(|_| Error::Unavailable)?
        }

        /// Import a module on the control VM.
        pub async fn import(&self, path: &Path) -> Result<(), Error> {
            let path = path.to_owned();
            self.run(move |vm| vm.import(&path)).await
        }

        /// Call a registered JavaScript control function.
        pub async fn call_i32(&self, name: &'static CStr, argument: i32) -> Result<i32, Error> {
            self.run(move |vm| vm.call_i32(name, argument)).await
        }

        /// Call a registered JavaScript control function with a UTF-8 payload.
        pub async fn call_payload(
            &self,
            name: &'static CStr,
            argument: i32,
            payload: std::sync::Arc<str>,
        ) -> Result<i32, Error> {
            self.run(move |vm| vm.call_payload(name, argument, &payload))
                .await
        }

        /// Close the control VM and join its owner thread after draining queued work.
        pub fn close(mut self) -> Result<(), Error> {
            if thread::current().id() == self.bun_thread_id {
                return Err(Error::Unavailable);
            }
            let Some(handle) = self.thread.take() else {
                return Err(Error::Unavailable);
            };
            self.disconnect();

            struct CloseGuard {
                wake: Option<Wake>,
                active: bool,
            }
            impl Drop for CloseGuard {
                fn drop(&mut self) {
                    if self.active {
                        DomainSlot::poison(&DOMAIN_SLOT);
                        std::mem::forget(self.wake.take());
                    }
                }
            }

            let mut guard = CloseGuard {
                wake: self.wake.take(),
                active: true,
            };
            let join_res = handle.join();
            guard.active = false;
            match join_res {
                Ok(vm_res) => {
                    drop(guard.wake.take());
                    DomainSlot::finish_close(&DOMAIN_SLOT, true)?;
                    vm_res
                }
                Err(_) => {
                    let _ = DomainSlot::finish_close(&DOMAIN_SLOT, false);
                    std::mem::forget(guard.wake.take());
                    Err(Error::Unavailable)
                }
            }
        }

        /// Async close offloading thread join to `tokio::task::spawn_blocking`.
        pub async fn close_async(self) -> Result<(), Error> {
            tokio::task::spawn_blocking(move || self.close())
                .await
                .map_err(|_| Error::Unavailable)?
        }

        fn disconnect(&mut self) {
            drop(self.queue.take());
            if let Some(wake) = &self.wake {
                wake.notify();
            }
        }
    }

    impl Drop for Domain {
        fn drop(&mut self) {
            let Some(handle) = self.thread.take() else {
                return;
            };
            self.disconnect();
            let wake = self.wake.take();
            let on_tokio_or_bun = tokio::runtime::Handle::try_current().is_ok()
                || thread::current().id() == self.bun_thread_id;

            if on_tokio_or_bun {
                // Dedicated OS reaper thread prevents Tokio shutdown from
                // dropping `Wake` before the Bun thread exits.
                match thread::Builder::new()
                    .name("cordis-bun-reaper".into())
                    .spawn(move || match handle.join() {
                        Ok(_) => drop(wake),
                        Err(_) => {
                            DomainSlot::poison(&DOMAIN_SLOT);
                            std::mem::forget(wake);
                        }
                    }) {
                    Ok(reaper) => {
                        let _ = DomainSlot::begin_reap(&DOMAIN_SLOT, reaper);
                    }
                    Err(_) => {
                        DomainSlot::poison(&DOMAIN_SLOT);
                        std::mem::forget(wake);
                    }
                }
            } else {
                match handle.join() {
                    Ok(_) => {
                        drop(wake);
                        let _ = DomainSlot::finish_close(&DOMAIN_SLOT, true);
                    }
                    Err(_) => {
                        let _ = DomainSlot::finish_close(&DOMAIN_SLOT, false);
                        std::mem::forget(wake);
                    }
                }
            }
        }
    }
}

#[cfg(cordis_bun_linked)]
pub use native::{Domain, Vm};
