use deno_core::{OpState, extension, op2};
use parking_lot::Mutex;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::rc::Rc;
use std::sync::Arc;

#[derive(Default)]
struct NativeDescriptors {
    next_native_descriptor_reader: u32,
    next_native_descriptor_writer: u32,
    native_descriptor_readers: NativeDescriptorReaderRegistry,
}

struct WriterLease {
    registry: NativeDescriptorReaderRegistry,
    id: u32,
    writer: Arc<NativeDescriptorWriter>,
}

impl Drop for WriterLease {
    fn drop(&mut self) {
        self.registry.remove_writer(self.id, &self.writer);
    }
}

pub(super) fn registry(runtime: &deno_core::JsRuntime) -> Option<NativeDescriptorReaderRegistry> {
    let state = runtime.op_state();
    let state = state.borrow();
    Some(
        state
            .try_borrow::<NativeDescriptors>()?
            .native_descriptor_readers
            .clone(),
    )
}

struct NativeDescriptorReader {
    descriptor: Arc<tokio::io::unix::AsyncFd<OwnedFd>>,
    access_mode: i32,
    lifecycle: Mutex<NativeDescriptorReaderLifecycle>,
    cancellation: tokio::sync::watch::Sender<bool>,
    activity: tokio::sync::watch::Sender<usize>,
    #[cfg(test)]
    cancellation_barrier: Mutex<Option<Arc<NativeDescriptorCancellationBarrier>>>,
}

#[derive(Clone)]
pub(super) struct NativeDescriptorReaderRegistry {
    state: Arc<Mutex<NativeDescriptorRegistryState>>,
    activity: tokio::sync::watch::Sender<u64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum NativeDescriptorRegistryPhase {
    Open,
    Closing,
    Closed,
}

struct NativeDescriptorWriterOccurrence {
    owner: u32,
    writer: Arc<NativeDescriptorWriter>,
}

struct NativeDescriptorRegistryState {
    phase: NativeDescriptorRegistryPhase,
    readers: BTreeMap<u32, Arc<NativeDescriptorReader>>,
    writers: BTreeMap<u32, NativeDescriptorWriterOccurrence>,
}

impl Default for NativeDescriptorReaderRegistry {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(NativeDescriptorRegistryState {
                phase: NativeDescriptorRegistryPhase::Open,
                readers: BTreeMap::new(),
                writers: BTreeMap::new(),
            })),
            activity: tokio::sync::watch::channel(0).0,
        }
    }
}

impl NativeDescriptorReaderRegistry {
    fn changed(&self) {
        self.activity.send_modify(|revision| *revision += 1);
    }

    fn insert(&self, id: u32, reader: Arc<NativeDescriptorReader>) -> Result<(), std::io::Error> {
        let mut state = self.state.lock();
        if state.phase != NativeDescriptorRegistryPhase::Open {
            reader.cancel();
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "native descriptor domain is closing",
            ));
        }
        state.readers.insert(id, reader);
        drop(state);
        self.changed();
        Ok(())
    }

    fn get(&self, id: u32) -> Option<Arc<NativeDescriptorReader>> {
        self.state.lock().readers.get(&id).cloned()
    }

    pub(super) fn len(&self) -> usize {
        self.state.lock().readers.len()
    }

    pub(super) fn writer_len(&self) -> usize {
        self.state.lock().writers.len()
    }

    fn insert_writer(
        &self,
        id: u32,
        owner: u32,
        writer: Arc<NativeDescriptorWriter>,
    ) -> Result<(), std::io::Error> {
        let mut state = self.state.lock();
        let owner_open = state
            .readers
            .get(&owner)
            .is_some_and(|reader| !reader.is_closing());
        if state.phase != NativeDescriptorRegistryPhase::Open || !owner_open {
            writer.cancel();
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "native descriptor stream is closing",
            ));
        }
        state
            .writers
            .insert(id, NativeDescriptorWriterOccurrence { owner, writer });
        drop(state);
        self.changed();
        Ok(())
    }

    fn remove_writer(&self, id: u32, writer: &Arc<NativeDescriptorWriter>) {
        let removed = {
            let mut state = self.state.lock();
            if state
                .writers
                .get(&id)
                .is_some_and(|candidate| Arc::ptr_eq(&candidate.writer, writer))
            {
                state.writers.remove(&id);
                true
            } else {
                false
            }
        };
        if removed {
            self.changed();
        }
    }

    pub(super) fn cancel_all(&self) {
        let mut state = self.state.lock();
        if state.phase == NativeDescriptorRegistryPhase::Open {
            state.phase = NativeDescriptorRegistryPhase::Closing;
        }
        for reader in state.readers.values() {
            reader.cancel();
        }
        for occurrence in state.writers.values() {
            occurrence.writer.cancel();
        }
        drop(state);
        self.changed();
    }

    pub(super) async fn close_all(&self) {
        self.cancel_all();
        let readers = self
            .state
            .lock()
            .readers
            .values()
            .cloned()
            .collect::<Vec<_>>();
        for reader in readers {
            reader.wait_idle().await;
        }

        let mut activity = self.activity.subscribe();
        loop {
            {
                let mut state = self.state.lock();
                if state.writers.is_empty() {
                    state.readers.clear();
                    state.phase = NativeDescriptorRegistryPhase::Closed;
                    return;
                }
            }
            if activity.changed().await.is_err() {
                return;
            }
        }
    }

    async fn close(&self, id: u32) {
        let reader = {
            let state = self.state.lock();
            let Some(reader) = state.readers.get(&id).cloned() else {
                return;
            };
            reader.cancel();
            for writer in state.writers.values().filter(|writer| writer.owner == id) {
                writer.writer.cancel();
            }
            reader
        };
        reader.wait_idle().await;

        let mut activity = self.activity.subscribe();
        loop {
            {
                let mut state = self.state.lock();
                if !state.writers.values().any(|writer| writer.owner == id) {
                    state.readers.remove(&id);
                    return;
                }
            }
            if activity.changed().await.is_err() {
                return;
            }
        }
    }
}

struct NativeDescriptorWriter {
    descriptor: Arc<tokio::io::unix::AsyncFd<OwnedFd>>,
    cancellation: tokio::sync::watch::Sender<bool>,
}

impl NativeDescriptorWriter {
    fn new(reader: &NativeDescriptorReader) -> Self {
        Self {
            descriptor: Arc::clone(&reader.descriptor),
            cancellation: tokio::sync::watch::channel(false).0,
        }
    }

    fn cancel(&self) {
        self.cancellation.send_replace(true);
    }

    async fn write(&self, data: &[u8], position: i64) -> Result<u32, std::io::Error> {
        let mut cancellation = self.cancellation.subscribe();
        let mut offset = 0;
        while offset < data.len() {
            if *cancellation.borrow_and_update() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "native descriptor write cancelled",
                ));
            }
            let mut readiness = tokio::select! {
                biased;
                changed = cancellation.changed() => {
                    if changed.is_err() || *cancellation.borrow_and_update() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "native descriptor write cancelled",
                        ));
                    }
                    continue;
                },
                readiness = self.descriptor.writable() => readiness?,
            };
            match readiness.try_io(|descriptor| {
                let remaining = &data[offset..];
                // SAFETY: the owned descriptor is valid and the call borrows `remaining` only.
                let written = unsafe {
                    if position < 0 {
                        libc::write(
                            descriptor.get_ref().as_raw_fd(),
                            remaining.as_ptr().cast(),
                            remaining.len(),
                        )
                    } else {
                        libc::pwrite(
                            descriptor.get_ref().as_raw_fd(),
                            remaining.as_ptr().cast(),
                            remaining.len(),
                            position + offset as i64,
                        )
                    }
                };
                if written < 0 {
                    Err(std::io::Error::last_os_error())
                } else if written == 0 {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::WriteZero,
                        "native descriptor write returned zero bytes",
                    ))
                } else {
                    Ok(written as usize)
                }
            }) {
                Ok(written) => offset += written?,
                Err(_would_block) => continue,
            }
        }
        u32::try_from(offset).map_err(std::io::Error::other)
    }
}

fn reopen_nonblocking(fd: RawFd) -> Result<(OwnedFd, i32), std::io::Error> {
    // Pin the original identity before inspecting its flags or following the procfs link.
    // SAFETY: fcntl either fails or returns a new descriptor owned by this call.
    let pinned = unsafe { libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0) };
    if pinned < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let pinned = unsafe { OwnedFd::from_raw_fd(pinned) };
    let fd = pinned.as_raw_fd();
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if flags & libc::O_PATH != 0 {
        return Err(std::io::Error::from_raw_os_error(libc::EBADF));
    }
    let offset = unsafe { libc::lseek(fd, 0, libc::SEEK_CUR) };
    if offset >= 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "seekable native descriptors require shared-offset semantics",
        ));
    }
    let seek_error = std::io::Error::last_os_error();
    if seek_error.raw_os_error() != Some(libc::ESPIPE) {
        return Err(seek_error);
    }
    // Admit only kernel pipe and terminal I/O, which honor O_NONBLOCK. A socket's
    // procfs link has no reopenable endpoint (ENXIO).
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    if unsafe { libc::fstat(fd, stat.as_mut_ptr()) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let kind = unsafe { stat.assume_init() }.st_mode & libc::S_IFMT;
    let terminal = match kind {
        libc::S_IFIFO => None,
        libc::S_IFSOCK => return Err(std::io::Error::from_raw_os_error(libc::ENXIO)),
        libc::S_IFCHR => {
            let mut device: libc::c_uint = 0;
            if unsafe { libc::ioctl(fd, libc::TIOCGDEV, &mut device) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Reopening a PTY master would allocate a different terminal.
            // Even an already-nonblocking master cannot be used via dup:
            // the caller can clear O_NONBLOCK on the shared description.
            let mut number: libc::c_uint = 0;
            if unsafe { libc::ioctl(fd, libc::TIOCGPTN, &mut number) } == 0 {
                return Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP));
            }
            Some(device)
        }
        _ => return Err(std::io::Error::from_raw_os_error(libc::EOPNOTSUPP)),
    };
    let path = std::ffi::CString::new(format!("/proc/self/fd/{fd}"))
        .expect("procfs descriptor path contains no NUL");
    let reopened = unsafe {
        libc::open(
            path.as_ptr(),
            (flags & libc::O_ACCMODE) | libc::O_NONBLOCK | libc::O_CLOEXEC | libc::O_NOCTTY,
        )
    };
    if reopened < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let reopened = unsafe { OwnedFd::from_raw_fd(reopened) };
    if let Some(device) = terminal {
        let mut reopened_device: libc::c_uint = 0;
        if unsafe { libc::ioctl(reopened.as_raw_fd(), libc::TIOCGDEV, &mut reopened_device) } < 0 {
            return Err(std::io::Error::last_os_error());
        }
        if reopened_device != device {
            return Err(std::io::Error::from_raw_os_error(libc::ESTALE));
        }
    }
    Ok((reopened, flags & libc::O_ACCMODE))
}

#[derive(Default)]
struct NativeDescriptorReaderLifecycle {
    closing: bool,
    in_flight: usize,
}

#[cfg(test)]
struct NativeDescriptorCancellationBarrier {
    reached: tokio::sync::Notify,
    release: tokio::sync::Notify,
}

struct NativeDescriptorReadLease {
    reader: Arc<NativeDescriptorReader>,
}

impl Drop for NativeDescriptorReadLease {
    fn drop(&mut self) {
        let mut lifecycle = self.reader.lifecycle.lock();
        lifecycle.in_flight -= 1;
        self.reader.activity.send_replace(lifecycle.in_flight);
    }
}

impl NativeDescriptorReader {
    fn new(fd: RawFd) -> Result<Self, std::io::Error> {
        // Read and write readiness share the same independently nonblocking description.
        let (owned, access_mode) = reopen_nonblocking(fd)?;
        Self::from_owned(owned, access_mode)
    }

    fn from_owned(owned: OwnedFd, access_mode: i32) -> Result<Self, std::io::Error> {
        let descriptor = unsafe {
            tokio::io::unix::AsyncFd::register_with_interest(
                owned,
                tokio::io::Interest::READABLE | tokio::io::Interest::WRITABLE,
            )
        }?;
        Ok(Self {
            descriptor: Arc::new(descriptor),
            access_mode,
            lifecycle: Mutex::new(NativeDescriptorReaderLifecycle::default()),
            cancellation: tokio::sync::watch::channel(false).0,
            activity: tokio::sync::watch::channel(0).0,
            #[cfg(test)]
            cancellation_barrier: Mutex::new(None),
        })
    }

    fn cancel(&self) {
        self.lifecycle.lock().closing = true;
        self.cancellation.send_replace(true);
    }

    fn is_closing(&self) -> bool {
        self.lifecycle.lock().closing
    }

    fn begin_read(self: &Arc<Self>) -> Result<NativeDescriptorReadLease, std::io::Error> {
        let mut lifecycle = self.lifecycle.lock();
        if lifecycle.closing {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "native descriptor read cancelled",
            ));
        }
        lifecycle.in_flight += 1;
        self.activity.send_replace(lifecycle.in_flight);
        Ok(NativeDescriptorReadLease {
            reader: Arc::clone(self),
        })
    }

    async fn wait_idle(&self) {
        let mut activity = self.activity.subscribe();
        while *activity.borrow_and_update() != 0 {
            if activity.changed().await.is_err() {
                return;
            }
        }
    }

    async fn read(self: &Arc<Self>, capacity: usize) -> Result<Box<[u8]>, std::io::Error> {
        let _lease = self.begin_read()?;
        if self.access_mode == libc::O_WRONLY {
            return Err(std::io::Error::from_raw_os_error(libc::EBADF));
        }
        let mut cancellation = self.cancellation.subscribe();
        loop {
            if *cancellation.borrow_and_update() {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::Interrupted,
                    "native descriptor read cancelled",
                ));
            }
            #[cfg(test)]
            let cancellation_barrier = { self.cancellation_barrier.lock().take() };
            #[cfg(test)]
            if let Some(barrier) = cancellation_barrier {
                barrier.reached.notify_one();
                barrier.release.notified().await;
            }
            let mut readiness = tokio::select! {
                biased;
                changed = cancellation.changed() => {
                    if changed.is_err() || *cancellation.borrow_and_update() {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::Interrupted,
                            "native descriptor read cancelled",
                        ));
                    }
                    continue;
                },
                readiness = self.descriptor.readable() => readiness?,
            };
            let mut bytes = vec![0; capacity.max(1)];
            match readiness.try_io(|descriptor| {
                // SAFETY: the trusted addon owns the descriptor; `read` borrows only `bytes`.
                let read = unsafe {
                    libc::read(
                        descriptor.get_ref().as_raw_fd(),
                        bytes.as_mut_ptr().cast(),
                        bytes.len(),
                    )
                };
                if read < 0 {
                    Err(std::io::Error::last_os_error())
                } else {
                    Ok(read as usize)
                }
            }) {
                Ok(read) => {
                    bytes.truncate(read?);
                    return Ok(bytes.into_boxed_slice());
                }
                Err(_would_block) => continue,
            }
        }
    }
}

/// Write all bytes through cancellable nonblocking readiness on a trusted native descriptor.
#[op2(async(deferred), fast)]
#[smi]
async fn op_node_os_fd_write(
    state: Rc<RefCell<OpState>>,
    #[smi] owner: u32,
    #[buffer(copy)] data: Box<[u8]>,
    #[bigint] position: i64,
) -> Result<u32, std::io::Error> {
    let (id, writer, registry) = {
        let mut state = state.borrow_mut();
        let state = state.borrow_mut::<NativeDescriptors>();
        state.next_native_descriptor_writer = state
            .next_native_descriptor_writer
            .checked_add(1)
            .ok_or_else(|| std::io::Error::other("native descriptor writer IDs exhausted"))?;
        let id = state.next_native_descriptor_writer;
        let registry = state.native_descriptor_readers.clone();
        let reader = registry.get(owner).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "native descriptor stream is closed",
            )
        })?;
        if reader.access_mode == libc::O_RDONLY {
            return Err(std::io::Error::from_raw_os_error(libc::EBADF));
        }
        let writer = Arc::new(NativeDescriptorWriter::new(&reader));
        registry.insert_writer(id, owner, Arc::clone(&writer))?;
        (id, writer, registry)
    };
    let _lease = WriterLease {
        registry,
        id,
        writer: Arc::clone(&writer),
    };
    writer.write(&data, position).await
}

#[op2(fast)]
fn op_node_os_fd_is_terminal(#[smi] fd: i32) -> bool {
    // SAFETY: `isatty` observes the process descriptor table without taking ownership.
    unsafe { libc::isatty(fd) == 1 }
}

#[op2(fast)]
#[smi]
fn op_node_os_fd_reader_open(state: &mut OpState, #[smi] fd: i32) -> Result<u32, std::io::Error> {
    register_reader(state, NativeDescriptorReader::new(fd)?)
}

#[op2]
#[string]
fn op_dsh_pty_addon(state: &OpState) -> Option<String> {
    state
        .try_borrow::<crate::v8_host::dsh_pty::DshPtyAddon>()
        .map(|addon| addon.0.clone().unwrap_or_default())
}

#[op2(fast)]
fn op_dsh_pty_validate(state: &OpState) -> Result<(), std::io::Error> {
    let path = state
        .borrow::<crate::v8_host::dsh_pty::DshPtyAddon>()
        .0
        .as_deref()
        .ok_or_else(|| std::io::Error::other("DSH PTY ownership is unavailable"))?;
    crate::v8_host::dsh_pty::validate(std::path::Path::new(path)).map_err(std::io::Error::other)
}

#[op2(fast)]
#[smi]
fn op_node_pty_master_adopt(state: &mut OpState, #[smi] fd: i32) -> Result<u32, std::io::Error> {
    if fd < 0 {
        return Err(std::io::Error::from_raw_os_error(libc::EBADF));
    }
    // SAFETY: the selected node-pty fork returns a fresh descriptor and the
    // adapter calls this exactly once, before publishing it to the terminal.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    let mut number: libc::c_uint = 0;
    if unsafe { libc::ioctl(fd, libc::TIOCGPTN, &mut number) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    if flags & libc::O_NONBLOCK == 0 || flags & libc::O_ACCMODE != libc::O_RDWR {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "node-pty must transfer a nonblocking read/write master",
        ));
    }
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    register_reader(
        state,
        NativeDescriptorReader::from_owned(owned, libc::O_RDWR)?,
    )
}

fn register_reader(
    state: &mut OpState,
    reader: NativeDescriptorReader,
) -> Result<u32, std::io::Error> {
    let state = state.borrow_mut::<NativeDescriptors>();
    state.next_native_descriptor_reader = state
        .next_native_descriptor_reader
        .checked_add(1)
        .ok_or_else(|| std::io::Error::other("native descriptor reader IDs exhausted"))?;
    let id = state.next_native_descriptor_reader;
    state
        .native_descriptor_readers
        .insert(id, Arc::new(reader))?;
    Ok(id)
}

#[op2(async(deferred), fast)]
async fn op_node_os_fd_reader_close(state: Rc<RefCell<OpState>>, #[smi] reader: u32) {
    let registry = state
        .borrow()
        .borrow::<NativeDescriptors>()
        .native_descriptor_readers
        .clone();
    registry.close(reader).await;
}

/// Await readiness and read from a cancellable native-descriptor occurrence.
#[op2(async(deferred), fast)]
#[buffer]
async fn op_node_os_fd_read(
    state: Rc<RefCell<OpState>>,
    #[smi] reader: u32,
    #[smi] capacity: u32,
) -> Result<Box<[u8]>, std::io::Error> {
    let reader = state
        .borrow()
        .borrow::<NativeDescriptors>()
        .native_descriptor_readers
        .get(reader)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "native descriptor reader is closed",
            )
        })?;
    reader.read(capacity as usize).await
}

extension!(
    cordis_native_descriptors,
    ops = [
        op_node_os_fd_write,
        op_node_os_fd_is_terminal,
        op_node_os_fd_reader_open,
        op_dsh_pty_addon,
        op_dsh_pty_validate,
        op_node_pty_master_adopt,
        op_node_os_fd_reader_close,
        op_node_os_fd_read,
    ],
    state = |state| state.put(NativeDescriptors::default()),
);
#[cfg(all(test, unix))]
mod native_descriptor_reader_tests {
    use super::*;

    #[tokio::test]
    async fn descriptor_reuse_preserves_read_and_write_identity_and_nonblocking_flags() {
        fn pipe() -> (OwnedFd, OwnedFd) {
            let mut fds = [0; 2];
            // SAFETY: pipe2 initializes both entries on success.
            assert_eq!(
                unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) },
                0
            );
            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) }
        }
        let (old_read, old_write) = pipe();
        let (new_read, new_write) = pipe();
        let reader = Arc::new(NativeDescriptorReader::new(old_read.as_raw_fd()).unwrap());
        let write_owner = NativeDescriptorReader::new(old_write.as_raw_fd()).unwrap();
        let writer = NativeDescriptorWriter::new(&write_owner);
        for (old, new, pinned) in [
            (&old_read, &new_read, &reader.descriptor),
            (&old_write, &new_write, &write_owner.descriptor),
        ] {
            let fd = old.as_raw_fd();
            // SAFETY: both slots remain owned. dup3 atomically replaces the old slot.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFL);
                assert_eq!(libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK), 0);
                assert_ne!(
                    libc::fcntl(pinned.get_ref().as_raw_fd(), libc::F_GETFL) & libc::O_NONBLOCK,
                    0
                );
                assert_eq!(libc::dup3(new.as_raw_fd(), fd, libc::O_CLOEXEC), fd);
            }
        }
        assert_eq!(writer.write(b"original", -1).await.unwrap(), 8);
        assert_eq!(reader.read(32).await.unwrap().as_ref(), b"original");
        // A write via the reused number reaches only the replacement pipe.
        assert_eq!(
            unsafe { libc::write(old_write.as_raw_fd(), b"new".as_ptr().cast(), 3) },
            3
        );
        let replacement = Arc::new(NativeDescriptorReader::new(new_read.as_raw_fd()).unwrap());
        assert_eq!(replacement.read(32).await.unwrap().as_ref(), b"new");
        reader.cancel();
        writer.cancel();
        assert_eq!(
            reader.read(32).await.unwrap_err().kind(),
            std::io::ErrorKind::Interrupted
        );
        assert_eq!(
            writer.write(b"cancelled", -1).await.unwrap_err().kind(),
            std::io::ErrorKind::Interrupted
        );
    }

    #[tokio::test]
    async fn worker_ledger_observes_live_descriptors_and_drains_pending_write() {
        let mut fds = [0; 2];
        // SAFETY: pipe2 initializes both entries on success.
        assert_eq!(
            unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC) },
            0
        );
        // SAFETY: these are the two newly owned descriptors from pipe2.
        let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
        let block = [0_u8; 4096];
        // Fill the pipe so an adapter write stays pending on readiness.
        while unsafe { libc::write(write.as_raw_fd(), block.as_ptr().cast(), block.len()) } > 0 {}
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::WouldBlock
        );
        let (mut worker, _) = crate::compatibility_node_worker(Default::default());
        let runtime = &mut worker.js_runtime;
        crate::install_node_environment(runtime).await.unwrap();
        runtime
            .execute_script(
                "cordis:hold-native-descriptors",
                format!(
                    "const ops = globalThis.__cordisOps;
                 ops.op_node_os_fd_reader_open({});
                 globalThis.pendingWrite = ops.op_node_os_fd_write(ops.op_node_os_fd_reader_open({}), new Uint8Array([1]), -1n)
                    .then(() => false, () => true);",
                    read.as_raw_fd(),
                    write.as_raw_fd(),
                ),
            )
            .unwrap();
        let live = crate::v8_host::observe_domain_ledger(runtime);
        assert_eq!(live["nativeDescriptorReaders"], 2);
        assert_eq!(live["nativeDescriptorWriters"], 1);
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            crate::retire_node_environment(runtime),
        )
        .await
        .expect("native write must be cancelled by disposal")
        .unwrap();
        let terminal = crate::v8_host::observe_domain_ledger(runtime);
        assert_eq!(terminal["nativeDescriptorReaders"], 0);
        assert_eq!(terminal["nativeDescriptorWriters"], 0);
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_interrupts_pending_read_without_a_blocking_worker() {
        let mut descriptors = [0; 2];
        // SAFETY: `descriptors` contains space for both blocking pipe descriptors.
        assert_eq!(unsafe { libc::pipe(descriptors.as_mut_ptr()) }, 0);
        let original_flags = unsafe { libc::fcntl(descriptors[0], libc::F_GETFL) };
        let reader = Arc::new(NativeDescriptorReader::new(descriptors[0]).unwrap());
        assert_eq!(
            unsafe { libc::fcntl(descriptors[0], libc::F_GETFL) },
            original_flags,
            "adapter must not mutate the addon's open-file-description flags"
        );
        assert_eq!(original_flags & libc::O_NONBLOCK, 0);
        assert_ne!(
            unsafe { libc::fcntl(reader.descriptor.get_ref().as_raw_fd(), libc::F_GETFL) }
                & libc::O_NONBLOCK,
            0,
            "adapter owns an independently nonblocking descriptor"
        );
        let mut pending = std::pin::pin!(reader.read(64));
        assert!(futures::poll!(&mut pending).is_pending());
        reader.cancel();
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), pending)
            .await
            .expect("cancellation must wake readiness")
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        // SAFETY: the test owns both descriptors and closes each exactly once.
        unsafe {
            libc::close(descriptors[0]);
            libc::close(descriptors[1]);
        }
    }

    #[test]
    fn unsupported_descriptor_reopen_preserves_the_original_os_error_and_flags() {
        let mut descriptors = [0; 2];
        // SAFETY: `descriptors` contains space for both connected socket descriptors.
        assert_eq!(
            unsafe {
                libc::socketpair(
                    libc::AF_UNIX,
                    libc::SOCK_STREAM,
                    0,
                    descriptors.as_mut_ptr(),
                )
            },
            0
        );
        let flags = unsafe { libc::fcntl(descriptors[0], libc::F_GETFL) };
        let error = reopen_nonblocking(descriptors[0]).unwrap_err();
        assert!(
            error.raw_os_error().is_some(),
            "the kernel error is preserved"
        );
        assert_eq!(unsafe { libc::fcntl(descriptors[0], libc::F_GETFL) }, flags);
        // SAFETY: the test owns both descriptors and closes each exactly once.
        unsafe {
            libc::close(descriptors[0]);
            libc::close(descriptors[1]);
        }
    }

    #[test]
    fn seekable_descriptor_is_refused_without_writing_or_advancing_its_offset() {
        use std::io::{Read as _, Seek as _, Write as _};

        let name = std::ffi::CString::new("cordis-native-seekable-test").unwrap();
        let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
        assert!(fd >= 0);
        let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
        file.write_all(b"original").unwrap();
        file.seek(std::io::SeekFrom::Start(3)).unwrap();
        let before_offset = file.stream_position().unwrap();
        let before_flags = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) };
        let error = reopen_nonblocking(file.as_raw_fd()).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Unsupported);
        assert_eq!(file.stream_position().unwrap(), before_offset);
        assert_eq!(
            unsafe { libc::fcntl(file.as_raw_fd(), libc::F_GETFL) },
            before_flags
        );
        file.seek(std::io::SeekFrom::Start(0)).unwrap();
        let mut contents = Vec::new();
        file.read_to_end(&mut contents).unwrap();
        assert_eq!(contents, b"original");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn cancellation_is_retained_across_the_check_to_wait_window() {
        let mut descriptors = [0; 2];
        // SAFETY: `descriptors` contains space for both pipe descriptors.
        assert_eq!(unsafe { libc::pipe(descriptors.as_mut_ptr()) }, 0);
        let reader = Arc::new(NativeDescriptorReader::new(descriptors[0]).unwrap());
        let barrier = Arc::new(NativeDescriptorCancellationBarrier {
            reached: tokio::sync::Notify::new(),
            release: tokio::sync::Notify::new(),
        });
        *reader.cancellation_barrier.lock() = Some(Arc::clone(&barrier));
        let reached = barrier.reached.notified();
        let pending = tokio::spawn({
            let reader = Arc::clone(&reader);
            async move { reader.read(64).await }
        });
        reached.await;
        reader.cancel();
        barrier.release.notify_one();
        let error = tokio::time::timeout(std::time::Duration::from_secs(1), pending)
            .await
            .expect("retained cancellation must wake the read")
            .expect("read task joins")
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::Interrupted);
        reader.wait_idle().await;
        // SAFETY: the test owns both descriptors and closes each exactly once.
        unsafe {
            libc::close(descriptors[0]);
            libc::close(descriptors[1]);
        }
    }

    #[tokio::test]
    async fn individual_close_joins_writers_during_domain_close() {
        let mut descriptors = [0; 2];
        // SAFETY: pipe2 initializes both entries on success.
        assert_eq!(
            unsafe { libc::pipe2(descriptors.as_mut_ptr(), libc::O_CLOEXEC) },
            0
        );
        let (_read, write) = unsafe {
            (
                OwnedFd::from_raw_fd(descriptors[0]),
                OwnedFd::from_raw_fd(descriptors[1]),
            )
        };
        let reader = Arc::new(NativeDescriptorReader::new(write.as_raw_fd()).unwrap());
        let registry = NativeDescriptorReaderRegistry::default();
        registry.insert(1, Arc::clone(&reader)).unwrap();
        let writer = Arc::new(NativeDescriptorWriter::new(&reader));
        registry.insert_writer(1, 1, Arc::clone(&writer)).unwrap();
        let lease = WriterLease {
            registry: registry.clone(),
            id: 1,
            writer,
        };

        use std::{
            future::Future,
            task::{Context, Waker},
        };
        let mut domain_close = std::pin::pin!(registry.close_all());
        let mut reader_close = std::pin::pin!(registry.close(1));
        let mut poll_context = Context::from_waker(Waker::noop());
        assert!(domain_close.as_mut().poll(&mut poll_context).is_pending());
        assert!(reader_close.as_mut().poll(&mut poll_context).is_pending());
        drop(lease);
        reader_close.await;
        domain_close.await;
        assert_eq!((registry.len(), registry.writer_len()), (0, 0));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn reader_occurrence_remains_live_until_every_read_lease_joins() {
        let mut descriptors = [0; 2];
        // SAFETY: `descriptors` contains space for both pipe descriptors.
        assert_eq!(unsafe { libc::pipe(descriptors.as_mut_ptr()) }, 0);
        let reader = Arc::new(NativeDescriptorReader::new(descriptors[0]).unwrap());
        let lease = reader.begin_read().unwrap();
        let ledger = NativeDescriptorReaderRegistry::default();
        ledger.insert(1, Arc::clone(&reader)).unwrap();
        let mut closing = Box::pin(ledger.close(1));
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(10), &mut closing)
                .await
                .is_err()
        );
        assert_eq!(ledger.len(), 1, "closing occurrence remains ledger-visible");
        drop(lease);
        closing.await;
        assert!(
            ledger.len() == 0,
            "joined occurrence can now leave the ledger"
        );
        // SAFETY: the test owns both descriptors and closes each exactly once.
        unsafe {
            libc::close(descriptors[0]);
            libc::close(descriptors[1]);
        }
    }
}
