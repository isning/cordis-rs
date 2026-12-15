//! Target-independent, 16-byte aligned RC-slab byte carrier (`AbiBytes`),
//! UTF-8 string carrier (`AbiStr`), and zero-revalidation `rkyv` view
//! (`ArchivedView<T>`).
//!
//! Every non-empty [`AbiBytes`] allocation uses a single 16-byte aligned
//! contiguous slab `[RcHeader (16B) | payload]`, guaranteeing 16-byte payload
//! alignment on both 64-bit native and 32-bit `wasm32` targets, O(1) atomic
//! reference-counted cloning, and safe `dlclose` isolation via
//! [`AbiBytes::ensure_host_owned`].

use core::alloc::Layout;
use core::fmt;
use core::hash::{Hash, Hasher};
use core::marker::PhantomData;
use core::ops::Deref;
use core::ptr::NonNull;
use core::sync::atomic::{AtomicUsize, Ordering, fence};

/// 16-byte aligned reference-count header placed immediately before the payload
/// bytes inside every non-empty [`AbiBytes`] slab.
#[repr(C, align(16))]
struct RcHeader {
    refcount: AtomicUsize,
    cap: usize,
}

const _: () = assert!(
    core::mem::size_of::<RcHeader>() == 16 && core::mem::align_of::<RcHeader>() == 16
);

/// Required byte alignment for all [`AbiBytes`] payloads (matching `rkyv`'s
/// maximum SIMD/128-bit alignment requirement).
pub const ABI_BYTES_ALIGN: usize = 16;

const HEADER_SIZE: usize = core::mem::size_of::<RcHeader>();

/// Non-self-referential vtable governing [`AbiBytes`] reference counting and
/// deallocation across FFI boundaries.
#[repr(C)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
pub struct AbiBytesVtable {
    /// Increments the reference count for the slab whose payload starts at `ptr`.
    pub clone_fn: extern "C" fn(NonNull<u8>),
    /// Decrements the reference count and frees the slab when it reaches zero.
    pub drop_fn: extern "C" fn(NonNull<u8>),
}

extern "C" fn empty_clone(_ptr: NonNull<u8>) {}
extern "C" fn empty_drop(_ptr: NonNull<u8>) {}

static EMPTY_VTABLE: AbiBytesVtable = AbiBytesVtable {
    clone_fn: empty_clone,
    drop_fn: empty_drop,
};

extern "C" fn host_rc_clone(payload_ptr: NonNull<u8>) {
    // SAFETY: `payload_ptr` was produced by `AbiBytes::alloc_slab` at `base + 16`.
    unsafe {
        let header = &*(payload_ptr.as_ptr().sub(HEADER_SIZE) as *const RcHeader);
        let prev = header.refcount.fetch_add(1, Ordering::Relaxed);
        if prev > (isize::MAX as usize) {
            std::process::abort();
        }
    }
}

extern "C" fn host_rc_drop(payload_ptr: NonNull<u8>) {
    // SAFETY: `payload_ptr` was produced by `AbiBytes::alloc_slab` at `base + 16`.
    unsafe {
        let base = payload_ptr.as_ptr().sub(HEADER_SIZE);
        let header = &*(base as *const RcHeader);
        if header.refcount.fetch_sub(1, Ordering::Release) == 1 {
            fence(Ordering::Acquire);
            let cap = header.cap;
            let total = HEADER_SIZE + cap;
            let layout = Layout::from_size_align_unchecked(total, ABI_BYTES_ALIGN);
            std::alloc::dealloc(base, layout);
        }
    }
}

static HOST_RC_VTABLE: AbiBytesVtable = AbiBytesVtable {
    clone_fn: host_rc_clone,
    drop_fn: host_rc_drop,
};

/// Target-independent, immutable, 16-byte aligned, atomically reference-counted
/// byte buffer safe to pass across FFI (`stabby`, C ABI, Wasm).
#[repr(C)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
pub struct AbiBytes {
    ptr: NonNull<u8>,
    len: usize,
    vtable: &'static AbiBytesVtable,
}

// SAFETY: Payload bytes are strictly immutable after construction and the
// reference count in `RcHeader` is manipulated atomically.
unsafe impl Send for AbiBytes {}
unsafe impl Sync for AbiBytes {}

impl AbiBytes {
    /// Empty 16-byte aligned [`AbiBytes`] constant with zero heap allocation.
    pub const EMPTY: Self = Self::empty();

    /// Returns an empty 16-byte aligned [`AbiBytes`] with zero heap allocation.
    #[must_use]
    pub const fn empty() -> Self {
        // SAFETY: `ABI_BYTES_ALIGN` (16) is non-zero and 16-byte aligned.
        let dangling = unsafe { NonNull::new_unchecked(ABI_BYTES_ALIGN as *mut u8) };
        Self {
            ptr: dangling,
            len: 0,
            vtable: &EMPTY_VTABLE,
        }
    }

    /// Allocates a single 16-byte aligned RC slab and copies `bytes` into it.
    ///
    /// Returns [`Self::empty`] without allocating when `bytes` is empty.
    #[must_use]
    pub fn from_slice(bytes: &[u8]) -> Self {
        if bytes.is_empty() {
            return Self::empty();
        }
        let len = bytes.len();
        let total = HEADER_SIZE
            .checked_add(len)
            .expect("AbiBytes allocation size overflow");
        let layout = Layout::from_size_align(total, ABI_BYTES_ALIGN)
            .expect("valid 16-byte aligned layout");
        // SAFETY: `total >= 16`, so layout size is strictly non-zero.
        let base = unsafe { std::alloc::alloc(layout) };
        if base.is_null() {
            std::alloc::handle_alloc_error(layout);
        }
        // SAFETY: `base` is 16-byte aligned and valid for `HEADER_SIZE + len` bytes.
        unsafe {
            (base as *mut RcHeader).write(RcHeader {
                refcount: AtomicUsize::new(1),
                cap: len,
            });
            let payload = base.add(HEADER_SIZE);
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), payload, len);
            Self {
                ptr: NonNull::new_unchecked(payload),
                len,
                vtable: &HOST_RC_VTABLE,
            }
        }
    }

    /// Allocates a single 16-byte aligned RC slab from a `Vec<u8>`.
    #[must_use]
    pub fn from_vec(bytes: Vec<u8>) -> Self {
        Self::from_slice(&bytes)
    }

    /// Constructs an [`AbiBytes`] from raw parts and a custom allocator vtable.
    ///
    /// # Safety
    /// - `ptr` must be 16-byte aligned and valid for reads of `len` immutable bytes.
    /// - `vtable.clone_fn` and `vtable.drop_fn` must properly manage the backing allocation.
    #[must_use]
    pub const unsafe fn from_raw_parts(
        ptr: NonNull<u8>,
        len: usize,
        vtable: &'static AbiBytesVtable,
    ) -> Self {
        Self { ptr, len, vtable }
    }

    /// Returns `true` if this buffer is empty or backed by the current binary's
    /// own allocator vtable (safe across foreign `cdylib` `dlclose`).
    #[must_use]
    pub fn is_host_owned(&self) -> bool {
        core::ptr::eq(self.vtable, &EMPTY_VTABLE) || core::ptr::eq(self.vtable, &HOST_RC_VTABLE)
    }

    /// Ensures the returned [`AbiBytes`] is backed by the current binary's
    /// allocator vtable so it cannot dangle if a foreign `cdylib` is unloaded
    /// via `dlclose`.
    ///
    /// Performs an O(1) atomic refcount bump when already host-owned, or a
    /// single memcpy into a host-owned 16-byte aligned RC slab otherwise.
    #[must_use]
    pub fn ensure_host_owned(&self) -> Self {
        if self.is_host_owned() {
            self.clone()
        } else {
            Self::from_slice(self.as_slice())
        }
    }

    /// Returns the immutable payload byte slice (guaranteed 16-byte aligned).
    #[must_use]
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` is always non-null, 16-byte aligned (including
        // `ABI_BYTES_ALIGN as *mut u8` for empty buffers), and valid for
        // `self.len` immutable bytes for the lifetime of `&self`.
        unsafe { core::slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }

    /// Returns the raw payload pointer (guaranteed 16-byte aligned).
    #[must_use]
    pub const fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    /// Returns the number of payload bytes.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if the buffer contains zero bytes.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Copies the payload into an owned `Vec<u8>`.
    #[must_use]
    pub fn to_vec(&self) -> Vec<u8> {
        self.as_slice().to_vec()
    }

    /// Returns the current strong reference count if backed by this binary's
    /// RC slab (`None` for empty or foreign-vtable buffers).
    #[cfg(test)]
    pub(crate) fn debug_refcount(&self) -> Option<usize> {
        if core::ptr::eq(self.vtable, &HOST_RC_VTABLE) {
            unsafe {
                let header = &*(self.ptr.as_ptr().sub(HEADER_SIZE) as *const RcHeader);
                Some(header.refcount.load(Ordering::Acquire))
            }
        } else {
            None
        }
    }
}

impl Clone for AbiBytes {
    fn clone(&self) -> Self {
        (self.vtable.clone_fn)(self.ptr);
        Self {
            ptr: self.ptr,
            len: self.len,
            vtable: self.vtable,
        }
    }
}

impl Drop for AbiBytes {
    fn drop(&mut self) {
        (self.vtable.drop_fn)(self.ptr);
    }
}

impl Default for AbiBytes {
    fn default() -> Self {
        Self::empty()
    }
}

impl Deref for AbiBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl AsRef<[u8]> for AbiBytes {
    fn as_ref(&self) -> &[u8] {
        self.as_slice()
    }
}

impl PartialEq for AbiBytes {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for AbiBytes {}

impl Hash for AbiBytes {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_slice().hash(state);
    }
}

impl fmt::Debug for AbiBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AbiBytes")
            .field("len", &self.len)
            .field("host_owned", &self.is_host_owned())
            .finish()
    }
}

impl From<&[u8]> for AbiBytes {
    fn from(value: &[u8]) -> Self {
        Self::from_slice(value)
    }
}

impl From<Vec<u8>> for AbiBytes {
    fn from(value: Vec<u8>) -> Self {
        Self::from_vec(value)
    }
}

impl From<&str> for AbiBytes {
    fn from(value: &str) -> Self {
        Self::from_slice(value.as_bytes())
    }
}

impl From<String> for AbiBytes {
    fn from(value: String) -> Self {
        Self::from_slice(value.as_bytes())
    }
}

/// Target-independent, validated UTF-8 cross-boundary string backed by [`AbiBytes`].
#[repr(transparent)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
#[derive(Clone, Default, PartialEq, Eq, Hash)]
pub struct AbiStr(AbiBytes);

impl AbiStr {
    /// Returns an empty [`AbiStr`] with zero heap allocation.
    #[must_use]
    pub const fn empty() -> Self {
        Self(AbiBytes::empty())
    }

    /// Constructs an [`AbiStr`] from a string slice.
    #[must_use]
    pub fn from_str_slice(s: &str) -> Self {
        Self(AbiBytes::from_slice(s.as_bytes()))
    }

    /// Constructs an [`AbiStr`] from an owned `String`.
    #[must_use]
    pub fn from_string(s: String) -> Self {
        Self(AbiBytes::from_slice(s.as_bytes()))
    }

    /// Validates that `bytes` contains valid UTF-8 and wraps it as an [`AbiStr`]
    /// without copying.
    pub fn from_utf8(bytes: AbiBytes) -> Result<Self, core::str::Utf8Error> {
        let _ = core::str::from_utf8(bytes.as_slice())?;
        Ok(Self(bytes))
    }

    /// Returns the validated UTF-8 string slice.
    #[must_use]
    pub fn as_str(&self) -> &str {
        // SAFETY: All constructors guarantee `self.0` contains valid UTF-8.
        unsafe { core::str::from_utf8_unchecked(self.0.as_slice()) }
    }

    /// Returns the underlying [`AbiBytes`].
    #[must_use]
    pub const fn as_bytes_buf(&self) -> &AbiBytes {
        &self.0
    }

    /// Consumes the string and returns its underlying [`AbiBytes`].
    #[must_use]
    pub fn into_bytes(self) -> AbiBytes {
        self.0
    }

    /// Returns the byte length of the string.
    #[must_use]
    pub const fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns `true` if the string is empty.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Ensures the backing buffer is owned by the current binary's allocator
    /// (anti-`dlclose` UAF guard).
    #[must_use]
    pub fn ensure_host_owned(&self) -> Self {
        Self(self.0.ensure_host_owned())
    }
}

impl Deref for AbiStr {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl AsRef<str> for AbiStr {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl PartialOrd for AbiStr {
    fn partial_cmp(&self, other: &Self) -> Option<core::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for AbiStr {
    fn cmp(&self, other: &Self) -> core::cmp::Ordering {
        self.as_str().cmp(other.as_str())
    }
}

impl fmt::Display for AbiStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl fmt::Debug for AbiStr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self.as_str(), f)
    }
}

impl From<&str> for AbiStr {
    fn from(value: &str) -> Self {
        Self::from_str_slice(value)
    }
}

impl From<String> for AbiStr {
    fn from(value: String) -> Self {
        Self::from_string(value)
    }
}

/// Zero-revalidation, non-self-referential `rkyv` archived view backed by a
/// 16-byte aligned [`AbiBytes`] slab.
///
/// Bytecheck validation runs **once** inside [`Self::access`]; subsequent
/// [`Self::get`] calls perform zero-cost unchecked access.
pub struct ArchivedView<T: rkyv::Archive> {
    backing: AbiBytes,
    _marker: PhantomData<fn() -> T::Archived>,
}

// SAFETY: `backing` is an immutable, atomically reference-counted `AbiBytes`
// slab validated at construction time; sharing `&T::Archived` across threads is
// sound whenever `T::Archived: Sync`.
unsafe impl<T: rkyv::Archive> Send for ArchivedView<T> where T::Archived: Sync {}
unsafe impl<T: rkyv::Archive> Sync for ArchivedView<T> where T::Archived: Sync {}

impl<T: rkyv::Archive> Clone for ArchivedView<T> {
    fn clone(&self) -> Self {
        Self {
            backing: self.backing.clone(),
            _marker: PhantomData,
        }
    }
}

impl<T: rkyv::Archive> ArchivedView<T> {
    /// Validates `backing` once with `rkyv::access` and returns a reusable
    /// zero-copy [`ArchivedView<T>`].
    pub fn access(backing: AbiBytes) -> Result<Self, rkyv::rancor::Error>
    where
        T::Archived: rkyv::Portable
            + for<'a> rkyv::bytecheck::CheckBytes<rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>>,
    {
        let _ = rkyv::access::<T::Archived, rkyv::rancor::Error>(backing.as_slice())?;
        Ok(Self {
            backing,
            _marker: PhantomData,
        })
    }

    /// Returns the validated `&T::Archived` without re-running bytecheck.
    #[must_use]
    pub fn get(&self) -> &T::Archived
    where
        T::Archived: rkyv::Portable,
    {
        // SAFETY: `self.backing` was validated once by `rkyv::access` in
        // `ArchivedView::access` and is immutable and 16-byte aligned.
        unsafe { rkyv::access_unchecked::<T::Archived>(self.backing.as_slice()) }
    }

    /// Returns the underlying 16-byte aligned [`AbiBytes`] slab.
    #[must_use]
    pub const fn backing(&self) -> &AbiBytes {
        &self.backing
    }

    /// Consumes the view and returns its underlying [`AbiBytes`] slab.
    #[must_use]
    pub fn into_bytes(self) -> AbiBytes {
        self.backing
    }
}

impl<T: rkyv::Archive> Deref for ArchivedView<T>
where
    T::Archived: rkyv::Portable,
{
    type Target = T::Archived;

    fn deref(&self) -> &Self::Target {
        self.get()
    }
}

impl<T: rkyv::Archive> fmt::Debug for ArchivedView<T>
where
    T::Archived: rkyv::Portable + fmt::Debug,
{
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("ArchivedView").field(self.get()).finish()
    }
}
