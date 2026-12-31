//! Target-independent, 16-byte aligned RC-slab byte carrier (`AbiBytes`),
//! pre-growth bounded writer (`AbiBytesWriter`), UTF-8 string carrier
//! (`AbiStr`), and zero-revalidation `rkyv` view (`ArchivedView<T>`).
//!
//! Every non-empty [`AbiBytes`] allocation uses a single 16-byte aligned
//! contiguous slab `[RcHeader (16B) | payload]`, guaranteeing 16-byte payload
//! alignment on both 64-bit native and 32-bit `wasm32` targets, O(1) atomic
//! reference-counted cloning, and safe `dlclose` isolation via
//! [`AbiBytes::ensure_host_owned`].

#[cfg(verus)]
use vstd::prelude::*;

#[cfg(verus)]
verus! {

/// Mathematical admissibility predicate for pre-growth bounded `AbiBytesWriter` reservation.
pub open spec fn spec_writer_growth_admissible(
    len: usize,
    max_len: usize,
    max_payload_cap: usize,
    additional: usize,
) -> bool {
    (len as int) + (additional as int) <= (usize::MAX as int)
        && (len as int) + (additional as int) <= (max_len as int)
        && (len as int) + (additional as int) <= (max_payload_cap as int)
}

/// Mathematical post-capacity relation for pre-growth bounded `AbiBytesWriter` reservation.
pub open spec fn spec_writer_growth_post(
    len: usize,
    cap: usize,
    max_len: usize,
    max_payload_cap: usize,
    additional: usize,
    new_cap: usize,
) -> bool {
    if (len as int) + (additional as int) <= (cap as int) {
        new_cap == cap
    } else {
        (new_cap as int) >= (len as int) + (additional as int)
            && (new_cap as int) <= (max_len as int)
            && (new_cap as int) <= (max_payload_cap as int)
    }
}

/// Verified pre-allocation capacity planner for `AbiBytesWriter` (`[L0-VERUS:P3]`).
pub fn plan_bounded_writer_growth(
    len: usize,
    cap: usize,
    max_len: usize,
    max_payload_cap: usize,
    additional: usize,
) -> (res: Option<usize>)
    ensures
        (res.is_some()
            <==> spec_writer_growth_admissible(len, max_len, max_payload_cap, additional))
            && (match res {
                Some(new_cap) =>
                    spec_writer_growth_post(
                        len,
                        cap,
                        max_len,
                        max_payload_cap,
                        additional,
                        new_cap,
                    ),
                None => true,
            }),
{
    if additional > usize::MAX - len {
        return None;
    }
    let needed = len + additional;
    if needed > max_len || needed > max_payload_cap {
        return None;
    }
    if needed <= cap {
        return Some(cap);
    }
    let doubled = if cap <= usize::MAX / 2 {
        cap * 2
    } else {
        usize::MAX
    };
    let base_growth = if doubled >= 64 { doubled } else { 64 };
    let clamped_max = if base_growth <= max_len {
        base_growth
    } else {
        max_len
    };
    let clamped_cap = if clamped_max <= max_payload_cap {
        clamped_max
    } else {
        max_payload_cap
    };
    let new_cap = if clamped_cap >= needed {
        clamped_cap
    } else {
        needed
    };
    Some(new_cap)
}

} // verus!

#[cfg(not(verus))]
mod imp {
    use core::alloc::Layout;
    use core::cmp::Ordering as CmpOrdering;
    use core::fmt;
    use core::hash::{Hash, Hasher};
    use core::marker::PhantomData;
    use core::ops::Deref;
    use core::ptr::NonNull;
    use core::sync::atomic::{AtomicUsize, Ordering, fence};

    use crate::ffi_util::truncate_utf8_str;
    use crate::v1::BoundaryLimits;

    /// Verified pre-allocation capacity planner for [`AbiBytesWriter`] (`[L0-VERUS:P3]`).
    #[inline]
    #[must_use]
    pub const fn plan_bounded_writer_growth(
        len: usize,
        cap: usize,
        max_len: usize,
        max_payload_cap: usize,
        additional: usize,
    ) -> Option<usize> {
        let Some(needed) = len.checked_add(additional) else {
            return None;
        };
        if needed > max_len || needed > max_payload_cap {
            return None;
        }
        if needed <= cap {
            return Some(cap);
        }
        let doubled = cap.saturating_mul(2);
        let base_growth = if doubled >= 64 { doubled } else { 64 };
        let clamped_max = if base_growth <= max_len {
            base_growth
        } else {
            max_len
        };
        let clamped_cap = if clamped_max <= max_payload_cap {
            clamped_max
        } else {
            max_payload_cap
        };
        let new_cap = if clamped_cap >= needed {
            clamped_cap
        } else {
            needed
        };
        Some(new_cap)
    }

    /// 16-byte aligned reference-count header placed immediately before the payload
    /// bytes inside every non-empty [`AbiBytes`] slab.
    #[repr(C, align(16))]
    struct RcHeader {
        refcount: AtomicUsize,
        cap: usize,
    }

    const _: () =
        assert!(core::mem::size_of::<RcHeader>() == 16 && core::mem::align_of::<RcHeader>() == 16);

    /// Required byte alignment for all [`AbiBytes`] payloads (matching `rkyv`'s
    /// maximum SIMD/128-bit alignment requirement).
    pub const ABI_BYTES_ALIGN: usize = 16;

    const HEADER_SIZE: usize = core::mem::size_of::<RcHeader>();
    pub(crate) const MAX_PAYLOAD_CAP: usize =
        (isize::MAX as usize) - (ABI_BYTES_ALIGN - 1) - HEADER_SIZE;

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
        // SAFETY: `payload_ptr` was produced by `AbiBytes` at `base + 16`.
        unsafe {
            let header = &*(payload_ptr.as_ptr().sub(HEADER_SIZE) as *const RcHeader);
            let prev = header.refcount.fetch_add(1, Ordering::Relaxed);
            if prev > (isize::MAX as usize) {
                std::process::abort();
            }
        }
    }

    extern "C" fn host_rc_drop(payload_ptr: NonNull<u8>) {
        // SAFETY: `payload_ptr` was produced by `AbiBytes` at `base + 16`.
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

    #[inline]
    const fn empty_vtable_ptr() -> NonNull<AbiBytesVtable> {
        // SAFETY: `EMPTY_VTABLE` is a static with a non-null address.
        unsafe { NonNull::new_unchecked((&raw const EMPTY_VTABLE).cast_mut()) }
    }

    #[inline]
    const fn host_rc_vtable_ptr() -> NonNull<AbiBytesVtable> {
        // SAFETY: `HOST_RC_VTABLE` is a static with a non-null address.
        unsafe { NonNull::new_unchecked((&raw const HOST_RC_VTABLE).cast_mut()) }
    }

    /// Target-independent, immutable, 16-byte aligned, atomically reference-counted
    /// byte buffer safe to pass across FFI (`stabby`, C ABI, Wasm).
    ///
    /// Uses `NonNull<AbiBytesVtable>` rather than `&'static AbiBytesVtable` so no
    /// spurious `'static` dereferenceable assertion is attached to foreign `cdylib`
    /// `.rodata` pointers across `dlclose`, and normalizes all empty buffers to the
    /// host empty vtable immediately.
    #[repr(C)]
    #[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
    pub struct AbiBytes {
        ptr: NonNull<u8>,
        len: usize,
        vtable: NonNull<AbiBytesVtable>,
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
            let dangling = NonNull::<RcHeader>::dangling().cast::<u8>();
            Self {
                ptr: dangling,
                len: 0,
                vtable: empty_vtable_ptr(),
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
                    vtable: host_rc_vtable_ptr(),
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
        /// Empty buffers (`len == 0`) are normalized immediately to [`Self::empty`]
        /// so foreign `cdylib` vtables are never retained or invoked for empty payloads.
        ///
        /// # Safety
        /// - If `len > 0`, `ptr` must be 16-byte aligned and valid for reads of `len`
        ///   immutable bytes, and `vtable` must point to a valid [`AbiBytesVtable`]
        ///   whose `clone_fn` and `drop_fn` properly manage the backing allocation.
        #[must_use]
        pub const unsafe fn from_raw_parts(
            ptr: NonNull<u8>,
            len: usize,
            vtable: NonNull<AbiBytesVtable>,
        ) -> Self {
            if len == 0 {
                Self::empty()
            } else {
                Self { ptr, len, vtable }
            }
        }

        /// Returns `true` if this buffer is empty or backed by the current binary's
        /// own allocator vtable (safe across foreign `cdylib` `dlclose`).
        #[must_use]
        pub fn is_host_owned(&self) -> bool {
            self.len == 0 || core::ptr::eq(self.vtable.as_ptr(), &raw const HOST_RC_VTABLE)
        }

        /// Ensures the returned [`AbiBytes`] is backed by the current binary's
        /// allocator vtable so it cannot dangle if a foreign `cdylib` is unloaded
        /// via `dlclose`.
        ///
        /// Performs an O(1) atomic refcount bump when already host-owned, rebinds
        /// empty buffers to the local empty vtable without allocating, or copies
        /// into a host-owned 16-byte aligned RC slab otherwise.
        #[must_use]
        pub fn ensure_host_owned(&self) -> Self {
            if self.len == 0 {
                Self::empty()
            } else if core::ptr::eq(self.vtable.as_ptr(), &raw const HOST_RC_VTABLE) {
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
            if core::ptr::eq(self.vtable.as_ptr(), &raw const HOST_RC_VTABLE) {
                // SAFETY: `HOST_RC_VTABLE` payloads are preceded by a 16B `RcHeader`.
                unsafe {
                    let header = &*(self.ptr.as_ptr().sub(HEADER_SIZE) as *const RcHeader);
                    Some(header.refcount.load(Ordering::Acquire))
                }
            } else {
                None
            }
        }
    }

    /// Pre-allocation payload limit violation returned by [`AbiBytesWriter`].
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct AbiBytesLimitExceeded {
        /// Requested total byte length (`None` on `usize` arithmetic overflow).
        pub attempted_len: Option<usize>,
        /// Configured upper byte bound enforced prior to heap allocation/growth.
        pub max_len: usize,
    }

    impl fmt::Display for AbiBytesLimitExceeded {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self.attempted_len {
                Some(attempted) => write!(
                    f,
                    "encoded payload size {attempted} exceeds limit {}",
                    self.max_len
                ),
                None => write!(
                    f,
                    "encoded payload size overflowed usize (limit {})",
                    self.max_len
                ),
            }
        }
    }

    impl std::error::Error for AbiBytesLimitExceeded {}

    /// Direct pre-growth-bounded writer into a single 16-byte aligned
    /// `[RcHeader | payload]` slab.
    ///
    /// Enforces `len + additional <= max_len` **before** allocating or growing
    /// the backing slab in both [`std::io::Write`] and [`rkyv::ser::Writer`],
    /// preventing OOM spikes on oversized payloads.
    pub struct AbiBytesWriter {
        base: Option<NonNull<u8>>,
        len: usize,
        cap: usize,
        max_len: usize,
        limit_exceeded: bool,
    }

    // SAFETY: `AbiBytesWriter` uniquely owns its heap slab until `finish()` or `Drop`.
    unsafe impl Send for AbiBytesWriter {}
    unsafe impl Sync for AbiBytesWriter {}

    impl AbiBytesWriter {
        /// Creates an empty writer bounded only by `MAX_PAYLOAD_CAP`.
        #[must_use]
        pub const fn new() -> Self {
            Self {
                base: None,
                len: 0,
                cap: 0,
                max_len: MAX_PAYLOAD_CAP,
                limit_exceeded: false,
            }
        }

        /// Creates a writer pre-allocated with at least `capacity` payload bytes.
        #[must_use]
        pub fn with_capacity(capacity: usize) -> Self {
            Self::with_capacity_and_limit(capacity, MAX_PAYLOAD_CAP)
        }

        /// Creates a writer pre-allocated with up to `capacity.min(max_len)`
        /// payload bytes that fails closed **before** growing past `max_len`.
        #[must_use]
        pub fn with_capacity_and_limit(capacity: usize, max_len: usize) -> Self {
            let effective_max = max_len.min(MAX_PAYLOAD_CAP);
            let initial_cap = capacity.min(effective_max);
            let mut writer = Self {
                base: None,
                len: 0,
                cap: 0,
                max_len: effective_max,
                limit_exceeded: false,
            };
            if initial_cap > 0 {
                writer
                    .try_reserve(initial_cap)
                    .expect("clamped initial capacity fits within effective_max");
            }
            writer
        }

        /// Returns the configured maximum payload byte limit.
        #[must_use]
        pub const fn max_len(&self) -> usize {
            self.max_len
        }

        /// Returns the currently allocated payload capacity in bytes.
        #[must_use]
        pub const fn capacity(&self) -> usize {
            self.cap
        }

        /// Returns `true` if a prior reservation/write was rejected for
        /// exceeding [`Self::max_len`].
        #[must_use]
        pub const fn limit_exceeded(&self) -> bool {
            self.limit_exceeded
        }

        /// Validates `len + additional <= max_len` **before** allocating or
        /// reallocating the backing 16-byte aligned slab.
        pub fn try_reserve(&mut self, additional: usize) -> Result<(), AbiBytesLimitExceeded> {
            let Some(new_cap) = plan_bounded_writer_growth(
                self.len,
                self.cap,
                self.max_len,
                MAX_PAYLOAD_CAP,
                additional,
            ) else {
                self.limit_exceeded = true;
                return Err(AbiBytesLimitExceeded {
                    attempted_len: self.len.checked_add(additional),
                    max_len: self.max_len,
                });
            };
            if new_cap == self.cap {
                return Ok(());
            }
            let new_total = HEADER_SIZE + new_cap;
            let new_layout = Layout::from_size_align(new_total, ABI_BYTES_ALIGN)
                .expect("valid 16-byte aligned layout");
            let new_ptr = if let Some(old_base) = self.base {
                let old_total = HEADER_SIZE + self.cap;
                // SAFETY: `old_base` was allocated with `(old_total, ABI_BYTES_ALIGN)`.
                let old_layout =
                    unsafe { Layout::from_size_align_unchecked(old_total, ABI_BYTES_ALIGN) };
                // SAFETY: `new_total > HEADER_SIZE` and `new_layout` preserves 16B alignment.
                unsafe { std::alloc::realloc(old_base.as_ptr(), old_layout, new_total) }
            } else {
                // SAFETY: `new_total > HEADER_SIZE > 0`.
                unsafe { std::alloc::alloc(new_layout) }
            };
            let Some(non_null) = NonNull::new(new_ptr) else {
                std::alloc::handle_alloc_error(new_layout);
            };
            self.base = Some(non_null);
            self.cap = new_cap;
            Ok(())
        }

        /// Fallible byte append checking [`Self::max_len`] **before** growing.
        pub fn try_write_bytes(&mut self, bytes: &[u8]) -> Result<(), AbiBytesLimitExceeded> {
            if bytes.is_empty() {
                return Ok(());
            }
            self.try_reserve(bytes.len())?;
            let base = self.base.expect("reserved slab");
            // SAFETY: `self.len + bytes.len() <= self.cap`, and `base` has `HEADER_SIZE + self.cap` bytes.
            unsafe {
                let dst = base.as_ptr().add(HEADER_SIZE + self.len);
                core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
            }
            self.len += bytes.len();
            Ok(())
        }

        /// Ensures space for at least `additional` more payload bytes, panicking
        /// if `len + additional` exceeds [`Self::max_len`].
        pub fn reserve(&mut self, additional: usize) {
            if let Err(err) = self.try_reserve(additional) {
                panic!("AbiBytesWriter capacity limit exceeded: {err}");
            }
        }

        /// Appends `bytes` directly into the 16-byte aligned payload region,
        /// panicking if [`Self::max_len`] is exceeded.
        pub fn write_bytes(&mut self, bytes: &[u8]) {
            if let Err(err) = self.try_write_bytes(bytes) {
                panic!("AbiBytesWriter write limit exceeded: {err}");
            }
        }

        /// Returns the number of payload bytes written so far.
        #[must_use]
        pub const fn len(&self) -> usize {
            self.len
        }

        /// Returns `true` if no payload bytes have been written.
        #[must_use]
        pub const fn is_empty(&self) -> bool {
            self.len == 0
        }

        /// Returns the currently written payload slice.
        #[must_use]
        pub fn as_slice(&self) -> &[u8] {
            match self.base {
                Some(base) if self.len > 0 => {
                    // SAFETY: `base + HEADER_SIZE` is valid for `self.len` initialized bytes.
                    unsafe { core::slice::from_raw_parts(base.as_ptr().add(HEADER_SIZE), self.len) }
                }
                _ => &[],
            }
        }

        /// Freezes the written slab into an immutable [`AbiBytes`] with zero copy.
        #[must_use]
        pub fn finish(mut self) -> AbiBytes {
            if self.len == 0 {
                return AbiBytes::empty();
            }
            let base = self.base.take().expect("non-empty AbiBytesWriter has slab");
            let len = self.len;
            let cap = self.cap;
            self.len = 0;
            self.cap = 0;
            // SAFETY: `base` is 16-byte aligned and valid for `HEADER_SIZE + cap` bytes.
            // `host_rc_drop` deallocates with `HEADER_SIZE + header.cap`, matching the exact allocation layout.
            unsafe {
                (base.as_ptr() as *mut RcHeader).write(RcHeader {
                    refcount: AtomicUsize::new(1),
                    cap,
                });
                let payload = NonNull::new_unchecked(base.as_ptr().add(HEADER_SIZE));
                AbiBytes {
                    ptr: payload,
                    len,
                    vtable: host_rc_vtable_ptr(),
                }
            }
        }
    }

    impl Default for AbiBytesWriter {
        fn default() -> Self {
            Self::new()
        }
    }

    impl Drop for AbiBytesWriter {
        fn drop(&mut self) {
            if let Some(base) = self.base.take() {
                let total = HEADER_SIZE + self.cap;
                // SAFETY: `base` was allocated with `(HEADER_SIZE + self.cap, ABI_BYTES_ALIGN)`.
                unsafe {
                    let layout = Layout::from_size_align_unchecked(total, ABI_BYTES_ALIGN);
                    std::alloc::dealloc(base.as_ptr(), layout);
                }
            }
        }
    }

    impl std::io::Write for AbiBytesWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.try_write_bytes(buf)
                .map(|()| buf.len())
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::OutOfMemory, err))
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl rkyv::ser::Positional for AbiBytesWriter {
        fn pos(&self) -> usize {
            self.len
        }
    }

    impl<E: rkyv::rancor::Source> rkyv::ser::Writer<E> for AbiBytesWriter {
        fn write(&mut self, bytes: &[u8]) -> Result<(), E> {
            self.try_write_bytes(bytes).map_err(E::new)
        }
    }

    impl Clone for AbiBytes {
        fn clone(&self) -> Self {
            if self.len == 0 {
                return Self::empty();
            }
            // SAFETY: Non-empty `AbiBytes` carries a live `AbiBytesVtable` pointer.
            (unsafe { self.vtable.as_ref() }.clone_fn)(self.ptr);
            Self {
                ptr: self.ptr,
                len: self.len,
                vtable: self.vtable,
            }
        }
    }

    impl Drop for AbiBytes {
        fn drop(&mut self) {
            if self.len == 0 {
                return;
            }
            // SAFETY: Non-empty `AbiBytes` carries a live `AbiBytesVtable` pointer.
            (unsafe { self.vtable.as_ref() }.drop_fn)(self.ptr);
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

    impl PartialOrd for AbiBytes {
        fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
            Some(self.cmp(other))
        }
    }

    impl Ord for AbiBytes {
        fn cmp(&self, other: &Self) -> CmpOrdering {
            self.as_slice().cmp(other.as_slice())
        }
    }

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

        /// Constructs an [`AbiStr`] truncated to at most `64 KiB`
        /// (`BoundaryLimits::DEFAULT.max_error_message_bytes`) on a valid UTF-8
        /// character boundary **before** allocating the backing slab.
        #[must_use]
        pub fn from_str_truncated(s: &str) -> Self {
            let truncated = truncate_utf8_str(s, BoundaryLimits::DEFAULT.max_error_message_bytes);
            Self::from_str_slice(truncated)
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

        /// Ensures the backing buffer is host-owned **and** bounded to `64 KiB`
        /// (`BoundaryLimits::DEFAULT.max_error_message_bytes`), truncating on a
        /// UTF-8 character boundary **before** allocating if `self.len() > 64 KiB`.
        #[must_use]
        pub fn ensure_host_owned_truncated(&self) -> Self {
            if self.len() <= BoundaryLimits::DEFAULT.max_error_message_bytes {
                self.ensure_host_owned()
            } else {
                Self::from_str_truncated(self.as_str())
            }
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
        fn partial_cmp(&self, other: &Self) -> Option<CmpOrdering> {
            Some(self.cmp(other))
        }
    }

    impl Ord for AbiStr {
        fn cmp(&self, other: &Self) -> CmpOrdering {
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
                + for<'a> rkyv::bytecheck::CheckBytes<
                    rkyv::api::high::HighValidator<'a, rkyv::rancor::Error>,
                >,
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
}

#[cfg(not(verus))]
pub use imp::*;

#[cfg(all(test, not(verus)))]
mod tests;
