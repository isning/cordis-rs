use deno_core::{OpState, extension, op2};
use parking_lot::Mutex;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet};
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
    adopted_fd: Option<RawFd>,
    saved_termios: Mutex<Option<libc::termios>>,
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
    writers_by_owner: BTreeMap<u32, BTreeSet<u32>>,
    adopted_fds: BTreeSet<RawFd>,
}

impl Default for NativeDescriptorReaderRegistry {
    fn default() -> Self {
        Self {
            state: Arc::new(Mutex::new(NativeDescriptorRegistryState {
                phase: NativeDescriptorRegistryPhase::Open,
                readers: BTreeMap::new(),
                writers: BTreeMap::new(),
                writers_by_owner: BTreeMap::new(),
                adopted_fds: BTreeSet::new(),
            })),
            activity: tokio::sync::watch::channel(0).0,
        }
    }
}

impl NativeDescriptorReaderRegistry {
    fn changed(&self) {
        self.activity
            .send_modify(|revision| *revision = revision.wrapping_add(1));
    }

    fn is_open_and_unadopted(&self, fd: RawFd) -> Result<(), std::io::Error> {
        let state = self.state.lock();
        if state.phase != NativeDescriptorRegistryPhase::Open {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "native descriptor domain is closing",
            ));
        }
        if state.adopted_fds.contains(&fd) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "PTY master descriptor is already adopted",
            ));
        }
        Ok(())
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
        if let Some(raw_fd) = reader.adopted_fd
            && !state.adopted_fds.insert(raw_fd)
        {
            reader.cancel();
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "PTY master descriptor is already adopted",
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
        state.writers_by_owner.entry(owner).or_default().insert(id);
        drop(state);
        self.changed();
        Ok(())
    }

    fn remove_writer(&self, id: u32, writer: &Arc<NativeDescriptorWriter>) {
        let removed = {
            let mut state = self.state.lock();
            if let Some(candidate) = state.writers.get(&id)
                && Arc::ptr_eq(&candidate.writer, writer)
            {
                let owner = candidate.owner;
                state.writers.remove(&id);
                if let Some(set) = state.writers_by_owner.get_mut(&owner) {
                    set.remove(&id);
                    if set.is_empty() {
                        state.writers_by_owner.remove(&owner);
                    }
                }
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
                    state.writers_by_owner.clear();
                    state.adopted_fds.clear();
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
            if let Some(writer_ids) = state.writers_by_owner.get(&id) {
                for writer_id in writer_ids {
                    if let Some(occ) = state.writers.get(writer_id) {
                        occ.writer.cancel();
                    }
                }
            }
            reader
        };
        reader.wait_idle().await;

        let mut activity = self.activity.subscribe();
        loop {
            {
                let mut state = self.state.lock();
                if !state.writers_by_owner.contains_key(&id) {
                    if let Some(removed) = state.readers.remove(&id)
                        && let Some(raw_fd) = removed.adopted_fd
                    {
                        state.adopted_fds.remove(&raw_fd);
                    }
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
        if position < -1 {
            return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
        }
        if position >= 0 {
            let len_i64 = i64::try_from(data.len())
                .map_err(|_| std::io::Error::from_raw_os_error(libc::EINVAL))?;
            if position.checked_add(len_i64).is_none() {
                return Err(std::io::Error::from_raw_os_error(libc::EINVAL));
            }
        }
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
            let remaining = &data[offset..];
            let pwrite_offset = if position < 0 {
                None
            } else {
                let off_i64 = i64::try_from(offset)
                    .ok()
                    .and_then(|off| position.checked_add(off))
                    .ok_or_else(|| std::io::Error::from_raw_os_error(libc::EINVAL))?;
                Some(off_i64)
            };
            match readiness.try_io(|descriptor| {
                // SAFETY: the owned descriptor is valid and the call borrows `remaining` only.
                let written = unsafe {
                    match pwrite_offset {
                        None => libc::write(
                            descriptor.get_ref().as_raw_fd(),
                            remaining.as_ptr().cast(),
                            remaining.len(),
                        ),
                        Some(pos) => libc::pwrite(
                            descriptor.get_ref().as_raw_fd(),
                            remaining.as_ptr().cast(),
                            remaining.len(),
                            pos,
                        ),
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
        lifecycle.in_flight = lifecycle
            .in_flight
            .checked_sub(1)
            .expect("read lease owns one in-flight count");
        self.reader.activity.send_replace(lifecycle.in_flight);
    }
}

impl NativeDescriptorReader {
    fn new(fd: RawFd) -> Result<Self, std::io::Error> {
        // Read and write readiness share the same independently nonblocking description.
        let (owned, access_mode) = reopen_nonblocking(fd)?;
        Self::from_owned(owned, access_mode, None)
    }

    fn from_owned(
        owned: OwnedFd,
        access_mode: i32,
        adopted_fd: Option<RawFd>,
    ) -> Result<Self, std::io::Error> {
        let descriptor = unsafe {
            tokio::io::unix::AsyncFd::register_with_interest(
                owned,
                tokio::io::Interest::READABLE | tokio::io::Interest::WRITABLE,
            )
        }?;
        Ok(Self {
            descriptor: Arc::new(descriptor),
            access_mode,
            adopted_fd,
            saved_termios: Mutex::new(None),
            lifecycle: Mutex::new(NativeDescriptorReaderLifecycle::default()),
            cancellation: tokio::sync::watch::channel(false).0,
            activity: tokio::sync::watch::channel(0).0,
            #[cfg(test)]
            cancellation_barrier: Mutex::new(None),
        })
    }

    fn set_raw_mode(&self, raw: bool) -> Result<(), std::io::Error> {
        let fd = self.descriptor.get_ref().as_raw_fd();
        let mut saved = self.saved_termios.lock();
        if raw {
            let mut current = std::mem::MaybeUninit::<libc::termios>::uninit();
            if unsafe { libc::tcgetattr(fd, current.as_mut_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let base = unsafe { current.assume_init() };
            if saved.is_none() {
                *saved = Some(base);
            }
            let mut raw_termios = base;
            unsafe { libc::cfmakeraw(&mut raw_termios) };
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw_termios) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
        } else if let Some(original) = *saved {
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &original) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
        } else {
            let mut current = std::mem::MaybeUninit::<libc::termios>::uninit();
            if unsafe { libc::tcgetattr(fd, current.as_mut_ptr()) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut cooked = unsafe { current.assume_init() };
            cooked.c_lflag |= libc::ICANON;
            cooked.c_lflag |= libc::ECHO;
            if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &cooked) } != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    fn cancel(&self) {
        self.lifecycle.lock().closing = true;
        self.cancellation.send_replace(true);
    }

    fn is_closing(&self) -> bool {
        self.lifecycle.lock().closing
    }
}

impl Drop for NativeDescriptorReader {
    fn drop(&mut self) {
        if let Some(original) = self.saved_termios.get_mut().take() {
            let fd = self.descriptor.get_ref().as_raw_fd();
            // Best-effort RAII restoration of cooked terminal attributes on drop.
            let _ = unsafe { libc::tcsetattr(fd, libc::TCSANOW, &original) };
        }
    }
}

impl NativeDescriptorReader {
    fn begin_read(self: &Arc<Self>) -> Result<NativeDescriptorReadLease, std::io::Error> {
        let mut lifecycle = self.lifecycle.lock();
        if lifecycle.closing {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "native descriptor read cancelled",
            ));
        }
        lifecycle.in_flight = lifecycle
            .in_flight
            .checked_add(1)
            .ok_or_else(|| std::io::Error::other("native descriptor read lease overflow"))?;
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
        if capacity > crate::MAX_JS_FS_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "native descriptor read capacity {capacity} exceeds {} bytes",
                    crate::MAX_JS_FS_BYTES
                ),
            ));
        }
        let _lease = self.begin_read()?;
        if self.access_mode == libc::O_WRONLY {
            return Err(std::io::Error::from_raw_os_error(libc::EBADF));
        }
        let mut cancellation = self.cancellation.subscribe();
        let mut bytes = vec![0; capacity.max(1)];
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
        let next_id = state
            .next_native_descriptor_writer
            .checked_add(1)
            .ok_or_else(|| std::io::Error::other("native descriptor writer IDs exhausted"))?;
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
        registry.insert_writer(next_id, owner, Arc::clone(&writer))?;
        state.next_native_descriptor_writer = next_id;
        (next_id, writer, registry)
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

fn set_raw_mode_in_state(
    state: &mut OpState,
    reader: u32,
    raw: bool,
) -> Result<(), std::io::Error> {
    let reader = state
        .borrow::<NativeDescriptors>()
        .native_descriptor_readers
        .get(reader)
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "native descriptor reader is closed",
            )
        })?;
    reader.set_raw_mode(raw)
}

#[op2(fast)]
fn op_node_os_fd_set_raw_mode(
    state: &mut OpState,
    #[smi] reader: u32,
    raw: bool,
) -> Result<(), std::io::Error> {
    set_raw_mode_in_state(state, reader, raw)
}

#[op2]
#[string]
fn op_dsh_pty_addon(state: &OpState) -> Option<String> {
    state
        .try_borrow::<crate::v8_host::DshPtyAddonSpec>()
        .and_then(|addon| addon.path().map(str::to_owned))
}

#[op2(fast)]
fn op_dsh_pty_validate(state: &OpState) -> Result<(), std::io::Error> {
    let addon = state.borrow::<crate::v8_host::DshPtyAddonSpec>();
    let path = addon
        .path()
        .ok_or_else(|| std::io::Error::other("DSH PTY ownership is unavailable"))?;
    addon
        .validate(std::path::Path::new(path))
        .map_err(std::io::Error::other)
}

fn adopt_pty_master_in_state(state: &mut OpState, fd: i32) -> Result<u32, std::io::Error> {
    if fd < 0 {
        return Err(std::io::Error::from_raw_os_error(libc::EBADF));
    }
    if fd <= 2 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "cannot adopt standard stdio descriptor as PTY master",
        ));
    }
    // Validate terminal master identity, nonblocking RW mode, FD_CLOEXEC, and
    // duplicate-adoption state on the raw descriptor BEFORE constructing OwnedFd
    // so a rejected or duplicate adopt never closes a host-owned descriptor.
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
    {
        let descriptors = state.borrow::<NativeDescriptors>();
        if descriptors
            .next_native_descriptor_reader
            .checked_add(1)
            .is_none()
        {
            return Err(std::io::Error::other(
                "native descriptor reader IDs exhausted",
            ));
        }
        descriptors
            .native_descriptor_readers
            .is_open_and_unadopted(fd)?;
    }
    // SAFETY: all pre-adoption validations passed and `fd` is not yet adopted.
    let owned = unsafe { OwnedFd::from_raw_fd(fd) };
    register_reader(
        state,
        NativeDescriptorReader::from_owned(owned, libc::O_RDWR, Some(fd))?,
    )
}

#[op2(fast)]
#[smi]
fn op_node_pty_master_adopt(state: &mut OpState, #[smi] fd: i32) -> Result<u32, std::io::Error> {
    adopt_pty_master_in_state(state, fd)
}

fn register_reader(
    state: &mut OpState,
    reader: NativeDescriptorReader,
) -> Result<u32, std::io::Error> {
    let state = state.borrow_mut::<NativeDescriptors>();
    let next_id = state
        .next_native_descriptor_reader
        .checked_add(1)
        .ok_or_else(|| std::io::Error::other("native descriptor reader IDs exhausted"))?;
    state
        .native_descriptor_readers
        .insert(next_id, Arc::new(reader))?;
    state.next_native_descriptor_reader = next_id;
    Ok(next_id)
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
        op_node_os_fd_set_raw_mode,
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
    #[cfg(not(miri))]
    use crate::test_harness as harness;

    crate::test_harness::cordis_test! {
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
    }

    #[cfg(feature = "node-compat")]
    crate::test_harness::cordis_local_v8_test! {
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
            let (mut worker, _) = crate::compatibility_node_worker(Default::default()).unwrap();
            let runtime = &mut worker.js_runtime;
            crate::install_node_environment(runtime).await.unwrap();
            let hold_spec =
                deno_core::ModuleSpecifier::parse("file:///cordis-hold-native-descriptors.mjs")
                    .unwrap();
            let hold_mod = crate::v8_host::load_host_wrapper_es_module(
                runtime,
                &hold_spec,
                format!(
                    "import {{ ops }} from 'cordis:internal-bridge';
                     ops.op_node_os_fd_reader_open({});
                     globalThis.pendingWrite = ops.op_node_os_fd_write(ops.op_node_os_fd_reader_open({}), new Uint8Array([1]), -1n)
                        .then(() => false, () => true);",
                    read.as_raw_fd(),
                    write.as_raw_fd(),
                ),
            )
            .await
            .unwrap();
            runtime.mod_evaluate(hold_mod).await.unwrap();
            let live = crate::v8_host::observe_domain_ledger(runtime, true);
            assert_eq!(live["nativeDescriptorReaders"], 2);
            assert_eq!(live["nativeDescriptorWriters"], 1);
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                crate::retire_node_environment(runtime),
            )
            .await
            .expect("native write must be cancelled by disposal")
            .unwrap();
            let terminal = crate::v8_host::observe_domain_ledger(runtime, true);
            assert_eq!(terminal["nativeDescriptorReaders"], 0);
            assert_eq!(terminal["nativeDescriptorWriters"], 0);
        }
    }

    crate::test_harness::cordis_test! {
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
    }

    #[test]
    fn unsupported_descriptor_reopen_preserves_the_original_os_error_and_flags() {
        let _fd_guard = crate::test_harness::FdLeakGuard::capture("sync_fd_test");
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
        let _fd_guard = crate::test_harness::FdLeakGuard::capture("sync_fd_test");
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

    crate::test_harness::cordis_test! {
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
    }

    crate::test_harness::cordis_test! {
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
    }

    crate::test_harness::cordis_test! {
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

    #[cfg(feature = "node-compat")]
    #[test]
    fn pty_adopt_safety_termios_raw_mode_and_bounded_io_table() {
        let _fd_guard = crate::test_harness::FdLeakGuard::capture("sync_fd_test");
        struct PtyAdoptSafetyCase {
            name: &'static str,
            kind: &'static str,
            nonblocking_rw: bool,
            expect_adopt_ok: bool,
        }

        let cases = [
            PtyAdoptSafetyCase {
                name: "pipe_fd_rejected_without_closing_host_fd",
                kind: "pipe",
                nonblocking_rw: true,
                expect_adopt_ok: false,
            },
            PtyAdoptSafetyCase {
                name: "regular_file_fd_rejected_without_closing_host_fd",
                kind: "memfd",
                nonblocking_rw: true,
                expect_adopt_ok: false,
            },
            PtyAdoptSafetyCase {
                name: "blocking_pty_master_rejected_without_closing_host_fd",
                kind: "pty",
                nonblocking_rw: false,
                expect_adopt_ok: false,
            },
            PtyAdoptSafetyCase {
                name: "valid_nonblocking_rw_pty_master_adopted_and_deduped",
                kind: "pty",
                nonblocking_rw: true,
                expect_adopt_ok: true,
            },
        ];

        deno_runtime::tokio_util::create_and_run_current_thread(async move {
            let mut state = OpState::new(None);
            state.put(NativeDescriptors::default());

            for case in cases {
                match case.kind {
                    "pipe" => {
                        let mut fds = [0; 2];
                        assert_eq!(
                            unsafe {
                                libc::pipe2(fds.as_mut_ptr(), libc::O_NONBLOCK | libc::O_CLOEXEC)
                            },
                            0
                        );
                        let (r_fd, _w_fd) =
                            unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
                        let raw = r_fd.as_raw_fd();
                        let err = adopt_pty_master_in_state(&mut state, raw);
                        assert!(!case.expect_adopt_ok && err.is_err(), "{}", case.name);
                        assert!(
                            unsafe { libc::fcntl(raw, libc::F_GETFD) } >= 0,
                            "host pipe fd must remain open after failed adopt: {}",
                            case.name
                        );
                    }
                    "memfd" => {
                        let cname = std::ffi::CString::new("pty-adopt-safety-memfd").unwrap();
                        let fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
                        assert!(fd >= 0);
                        let owned = unsafe { OwnedFd::from_raw_fd(fd) };
                        let raw = owned.as_raw_fd();
                        let err = adopt_pty_master_in_state(&mut state, raw);
                        assert!(!case.expect_adopt_ok && err.is_err(), "{}", case.name);
                        assert!(
                            unsafe { libc::fcntl(raw, libc::F_GETFD) } >= 0,
                            "host regular file fd must remain open after failed adopt: {}",
                            case.name
                        );
                    }
                    "pty" => {
                        let mut master: libc::c_int = -1;
                        let mut slave: libc::c_int = -1;
                        assert_eq!(
                            unsafe {
                                libc::openpty(
                                    &mut master,
                                    &mut slave,
                                    std::ptr::null_mut(),
                                    std::ptr::null_mut(),
                                    std::ptr::null_mut(),
                                )
                            },
                            0
                        );
                        let slave_fd = unsafe { OwnedFd::from_raw_fd(slave) };
                        if case.nonblocking_rw {
                            let fl = unsafe { libc::fcntl(master, libc::F_GETFL) };
                            assert_eq!(
                                unsafe {
                                    libc::fcntl(master, libc::F_SETFL, fl | libc::O_NONBLOCK)
                                },
                                0
                            );
                        }
                        let outcome = adopt_pty_master_in_state(&mut state, master);
                        if !case.expect_adopt_ok {
                            assert!(outcome.is_err(), "{}", case.name);
                            assert!(
                                unsafe { libc::fcntl(master, libc::F_GETFD) } >= 0,
                                "host blocking pty master must remain open after failed adopt"
                            );
                            unsafe { libc::close(master) };
                        } else {
                            let reader_id = outcome.expect("valid PTY master adopt succeeds");
                            // Second adopt on the same raw fd must fail closed without closing it.
                            let dup_err = adopt_pty_master_in_state(&mut state, master)
                                .expect_err("duplicate PTY adopt must fail closed");
                            assert_eq!(dup_err.kind(), std::io::ErrorKind::AlreadyExists);
                            assert!(unsafe { libc::fcntl(master, libc::F_GETFD) } >= 0);

                            // Exercise set_raw_mode(false) BEFORE set_raw_mode(true) (*saved == None branch).
                            set_raw_mode_in_state(&mut state, reader_id, false).unwrap();

                            // Verify termios set_raw_mode flips ICANON | ECHO on the real PTY.
                            set_raw_mode_in_state(&mut state, reader_id, true).unwrap();
                            let mut t_raw = std::mem::MaybeUninit::<libc::termios>::uninit();
                            assert_eq!(
                                unsafe {
                                    libc::tcgetattr(slave_fd.as_raw_fd(), t_raw.as_mut_ptr())
                                },
                                0
                            );
                            let flags_raw = unsafe { t_raw.assume_init() }.c_lflag;
                            assert_eq!(flags_raw & (libc::ICANON | libc::ECHO), 0);

                            set_raw_mode_in_state(&mut state, reader_id, false).unwrap();
                            assert_eq!(
                                set_raw_mode_in_state(&mut state, 999_999, true)
                                    .unwrap_err()
                                    .kind(),
                                std::io::ErrorKind::NotFound
                            );
                            let mut t_cooked = std::mem::MaybeUninit::<libc::termios>::uninit();
                            assert_eq!(
                                unsafe {
                                    libc::tcgetattr(slave_fd.as_raw_fd(), t_cooked.as_mut_ptr())
                                },
                                0
                            );
                            let flags_cooked = unsafe { t_cooked.assume_init() }.c_lflag;
                            assert_eq!(
                                flags_cooked & (libc::ICANON | libc::ECHO),
                                libc::ICANON | libc::ECHO
                            );

                            // Oversized read (> 16 MiB) and overflowing pwrite position fail closed.
                            let reader_arc = state
                                .borrow::<NativeDescriptors>()
                                .native_descriptor_readers
                                .get(reader_id)
                                .unwrap();
                            futures::executor::block_on(async {
                                let oversize_err = reader_arc
                                    .read(crate::MAX_JS_FS_BYTES + 1)
                                    .await
                                    .expect_err("read > 16 MiB must fail closed");
                                assert_eq!(oversize_err.kind(), std::io::ErrorKind::InvalidInput);

                                let writer = NativeDescriptorWriter::new(&reader_arc);
                                let pwrite_err = writer
                                    .write(b"xy", i64::MAX)
                                    .await
                                    .expect_err("overflowing pwrite offset must return EINVAL");
                                assert_eq!(pwrite_err.raw_os_error(), Some(libc::EINVAL));
                                let neg_err = writer
                                    .write(b"xy", -2)
                                    .await
                                    .expect_err("negative offset < -1 must return EINVAL");
                                assert_eq!(neg_err.raw_os_error(), Some(libc::EINVAL));
                            });

                            assert_eq!(
                                adopt_pty_master_in_state(&mut state, 1).unwrap_err().kind(),
                                std::io::ErrorKind::InvalidInput
                            );
                            let mut m2: libc::c_int = -1;
                            let mut s2: libc::c_int = -1;
                            assert_eq!(
                                unsafe {
                                    libc::openpty(
                                        &mut m2,
                                        &mut s2,
                                        std::ptr::null_mut(),
                                        std::ptr::null_mut(),
                                        std::ptr::null_mut(),
                                    )
                                },
                                0
                            );
                            let _s2 = unsafe { OwnedFd::from_raw_fd(s2) };
                            let fl2 = unsafe { libc::fcntl(m2, libc::F_GETFL) };
                            unsafe { libc::fcntl(m2, libc::F_SETFL, fl2 | libc::O_NONBLOCK) };
                            let prev_next = state
                                .borrow::<NativeDescriptors>()
                                .next_native_descriptor_reader;
                            state
                                .borrow_mut::<NativeDescriptors>()
                                .next_native_descriptor_reader = u32::MAX;
                            assert_eq!(
                                adopt_pty_master_in_state(&mut state, m2)
                                    .unwrap_err()
                                    .kind(),
                                std::io::ErrorKind::Other
                            );
                            state
                                .borrow_mut::<NativeDescriptors>()
                                .next_native_descriptor_reader = prev_next;
                            let readers_reg = state
                                .borrow::<NativeDescriptors>()
                                .native_descriptor_readers
                                .clone();
                            futures::executor::block_on(readers_reg.close_all());
                            assert_eq!(
                                adopt_pty_master_in_state(&mut state, m2)
                                    .unwrap_err()
                                    .kind(),
                                std::io::ErrorKind::Interrupted
                            );
                            unsafe { libc::close(m2) };
                        }
                    }
                    _ => unreachable!(),
                }
            }
        });
    }
}
