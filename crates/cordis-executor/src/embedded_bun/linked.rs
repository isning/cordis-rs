use super::Error;
use std::ffi::{CStr, CString, c_char, c_void};
use std::marker::PhantomData;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, TryRecvError};
use std::thread::{self, JoinHandle};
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

static DOMAIN_ALIVE: AtomicBool = AtomicBool::new(false);
struct Argv([*const c_char; 2]);

// SAFETY: every pointer refers to immutable process-lifetime storage or null.
unsafe impl Sync for Argv {}

static ARGV: Argv = Argv([c"cordis-bun".as_ptr(), std::ptr::null()]);

struct Lease;

impl Drop for Lease {
    fn drop(&mut self) {
        DOMAIN_ALIVE.store(false, Ordering::Release);
    }
}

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
}

impl Vm {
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
    wake: Wake,
    thread: Option<JoinHandle<Result<(), Error>>>,
}

impl Domain {
    /// Start the embedded control VM, waiting for native initialization.
    pub fn start() -> Result<Self, Error> {
        DOMAIN_ALIVE
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .map_err(|_| Error::DomainInUse)?;
        let lease = Lease;
        let (queue, requests) = mpsc::channel::<Job>();
        let (ready, started) = mpsc::sync_channel(0);
        let thread = thread::Builder::new()
            .name("cordis-bun".into())
            .spawn(move || {
                let _lease = lease;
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
                let result = if ready
                    .send(token.map(Wake).ok_or(Error::Unavailable))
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
            Ok(Ok(wake)) => Ok(Self {
                queue: Some(queue),
                wake,
                thread: Some(thread),
            }),
            Ok(Err(error)) => {
                let _ = thread.join();
                Err(error)
            }
            Err(_) => {
                let _ = thread.join();
                Err(Error::Unavailable)
            }
        }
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
                if !reply.is_closed() {
                    let _ = reply.send(job(vm));
                }
            }))
            .map_err(|_| Error::Unavailable)?;
        self.wake.notify();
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
        self.disconnect();
        self.thread
            .take()
            .expect("domain thread exists")
            .join()
            .map_err(|_| Error::Unavailable)?
    }

    fn disconnect(&mut self) {
        drop(self.queue.take());
        self.wake.notify();
    }
}

impl Drop for Domain {
    fn drop(&mut self) {
        self.disconnect();
    }
}
