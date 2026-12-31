//! Target-neutral FFI boundary panic guards, bounded C-string readers, and
//! signed-to-unsigned positive FFI handle validators (`ADR-0041`).
//!
//! Available under `default = []` across all targets (including `wasm32`) with
//! zero `libc`, `serde`, `stabby`, or `parking_lot` dependencies.

use core::ffi::c_char;
use core::num::NonZeroU32;
use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::v1::BoundaryLimits;

/// Truncates `s` to at most `max_bytes` bytes on a valid UTF-8 character
/// boundary without allocating.
#[inline]
#[must_use]
pub fn truncate_utf8_str(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Safely drops a caught panic payload across an FFI boundary, forgetting any
/// secondary panic payload thrown by a malicious or faulty `Drop` impl so a
/// double panic can never abort the host process across `extern "C"`.
pub fn drop_panic_payload(payload: Box<dyn core::any::Any + Send>) {
    if let Err(secondary) = catch_unwind(AssertUnwindSafe(|| drop(payload))) {
        core::mem::forget(secondary);
    }
}

/// Extracts a `64 KiB`-bounded (`BoundaryLimits::DEFAULT.max_error_message_bytes`)
/// UTF-8 diagnostic string from a panic payload **before** heap-cloning it, then
/// destroys the payload under [`drop_panic_payload`].
#[must_use]
pub fn normalize_and_drop_panic(payload: Box<dyn core::any::Any + Send>) -> String {
    let max_bytes = BoundaryLimits::DEFAULT.max_error_message_bytes;
    let msg = if let Some(s) = payload.downcast_ref::<&str>() {
        truncate_utf8_str(s, max_bytes).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        truncate_utf8_str(s.as_str(), max_bytes).to_owned()
    } else {
        "non-string panic payload".to_owned()
    };
    drop_panic_payload(payload);
    msg
}

/// Executes `f` behind an `extern "C"` unwind firewall, returning `fallback`
/// and safely destroying the panic payload (absorbing secondary `Drop` panics)
/// if `f` panics.
#[inline]
pub fn ffi_guard<T, F>(fallback: T, f: F) -> T
where
    F: FnOnce() -> T,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(payload) => {
            drop_panic_payload(payload);
            fallback
        }
    }
}

/// Executes `f` behind an `extern "C"` unwind firewall, passing a `64 KiB`-bounded
/// diagnostic string to `on_panic` if `f` unwinds.
#[inline]
pub fn ffi_guard_with<T, F, E>(on_panic: E, f: F) -> T
where
    F: FnOnce() -> T,
    E: FnOnce(String) -> T,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(value) => value,
        Err(payload) => {
            let msg = normalize_and_drop_panic(payload);
            on_panic(msg)
        }
    }
}

/// Errors returned by [`bounded_cstr_bytes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoundedCStrError {
    /// Input C string pointer was null.
    Null,
    /// No `NUL` (`0x00`) terminator was encountered within `0..=max_len` bytes.
    MissingNulOrTooLong {
        /// Maximum byte length permitted before the `NUL` terminator.
        max_len: usize,
    },
}

/// Scans a raw C string pointer byte-by-byte up to `max_len` payload bytes
/// (`max_len + 1` total read budget including the trailing `NUL` byte) without
/// ever calling unbounded `strlen` or reading a single byte past the first
/// `NUL` terminator or past offset `max_len`.
///
/// # Safety
///
/// If `ptr` is non-null, the caller must ensure that either a `NUL` (`0x00`)
/// byte exists within `0..=max_len` accessible bytes starting at `ptr`, or at
/// least `max_len + 1` readable bytes exist starting at `ptr`.
pub unsafe fn bounded_cstr_bytes<'a>(
    ptr: *const c_char,
    max_len: usize,
) -> Result<&'a [u8], BoundedCStrError> {
    if ptr.is_null() {
        return Err(BoundedCStrError::Null);
    }
    let base = ptr.cast::<u8>();
    let mut len = 0usize;
    loop {
        // SAFETY: By caller contract, every byte up to and including the first
        // NUL byte (or up to offset `max_len`, whichever comes first) is readable.
        let byte = unsafe { *base.add(len) };
        if byte == 0 {
            // SAFETY: `base..base + len` was just read and contains `len` valid
            // non-NUL bytes within a single allocated object.
            return Ok(unsafe { core::slice::from_raw_parts(base, len) });
        }
        if len == max_len {
            return Err(BoundedCStrError::MissingNulOrTooLong { max_len });
        }
        len += 1;
    }
}

/// Validates a signed FFI handle/identifier (`i32`) as strictly positive
/// (`> 0`) before converting it to [`NonZeroU32`], rejecting `<= 0` sentinels
/// and preventing negative wraparound or sign-extension bugs.
#[inline]
#[must_use]
pub const fn positive_ffi_u32(raw: i32) -> Option<NonZeroU32> {
    if raw <= 0 {
        None
    } else {
        NonZeroU32::new(raw as u32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::num::NonZeroU32;
    #[cfg(not(miri))]
    use std::sync::atomic::{AtomicUsize, Ordering};

    // =========================================================================
    // 1. Runner & Rig
    // =========================================================================

    struct TruncateUtf8Case {
        name: &'static str,
        input: &'static str,
        max_bytes: usize,
        expected: &'static str,
    }

    struct PositiveFfiU32Case {
        name: &'static str,
        raw: i32,
        expected: Option<u32>,
    }

    struct BoundedCStrCase {
        name: &'static str,
        buf: Option<&'static [u8]>,
        max_len: usize,
        expected: Result<&'static [u8], BoundedCStrError>,
    }

    // =========================================================================
    // 2. Positive & Single-Field Perturbation Table
    // =========================================================================

    const TRUNCATE_UTF8_CASES: &[TruncateUtf8Case] = &[
        TruncateUtf8Case {
            name: "ascii_within_limit",
            input: "cordis-ffi",
            max_bytes: 16,
            expected: "cordis-ffi",
        },
        TruncateUtf8Case {
            name: "ascii_exact_limit",
            input: "cordis",
            max_bytes: 6,
            expected: "cordis",
        },
        TruncateUtf8Case {
            name: "two_byte_utf8_mid_codepoint_backs_up",
            input: "aé",
            max_bytes: 2,
            expected: "a",
        },
        TruncateUtf8Case {
            name: "three_byte_cjk_mid_codepoint_backs_up",
            input: "a中b",
            max_bytes: 3,
            expected: "a",
        },
        TruncateUtf8Case {
            name: "four_byte_emoji_mid_codepoint_backs_up",
            input: "x🦀y",
            max_bytes: 4,
            expected: "x",
        },
        TruncateUtf8Case {
            name: "four_byte_emoji_exact_boundary_keeps_codepoint",
            input: "x🦀y",
            max_bytes: 5,
            expected: "x🦀",
        },
        TruncateUtf8Case {
            name: "zero_budget_returns_empty",
            input: "🦀",
            max_bytes: 0,
            expected: "",
        },
    ];

    const POSITIVE_FFI_U32_CASES: &[PositiveFfiU32Case] = &[
        PositiveFfiU32Case {
            name: "minimum_positive_one",
            raw: 1,
            expected: Some(1),
        },
        PositiveFfiU32Case {
            name: "i32_max_preserved",
            raw: i32::MAX,
            expected: Some(i32::MAX as u32),
        },
        PositiveFfiU32Case {
            name: "zero_rejected",
            raw: 0,
            expected: None,
        },
        PositiveFfiU32Case {
            name: "minus_one_rejected",
            raw: -1,
            expected: None,
        },
        PositiveFfiU32Case {
            name: "i32_min_rejected_without_wrap",
            raw: i32::MIN,
            expected: None,
        },
    ];

    // =========================================================================
    // 3. Boundary & Fail-Closed Table
    // =========================================================================

    const BOUNDED_CSTR_CASES: &[BoundedCStrCase] = &[
        BoundedCStrCase {
            name: "null_pointer_fails_closed",
            buf: None,
            max_len: 16,
            expected: Err(BoundedCStrError::Null),
        },
        BoundedCStrCase {
            name: "empty_nul_terminated_string",
            buf: Some(b"\0"),
            max_len: 0,
            expected: Ok(b""),
        },
        BoundedCStrCase {
            name: "exact_max_len_with_trailing_nul_succeeds",
            buf: Some(b"cordis\0"),
            max_len: 6,
            expected: Ok(b"cordis"),
        },
        BoundedCStrCase {
            name: "stops_at_first_nul_without_reading_past_terminator",
            buf: Some(b"abc\0UNREAD"),
            max_len: 4,
            expected: Ok(b"abc"),
        },
        BoundedCStrCase {
            name: "unterminated_at_max_len_plus_one_stops_without_oob_read",
            buf: Some(b"abcdefg"),
            max_len: 6,
            expected: Err(BoundedCStrError::MissingNulOrTooLong { max_len: 6 }),
        },
    ];

    #[test]
    fn truncate_utf8_and_positive_ffi_u32_tables_hold() {
        let mut failures = Vec::new();
        for case in TRUNCATE_UTF8_CASES {
            let got = truncate_utf8_str(case.input, case.max_bytes);
            if got != case.expected {
                failures.push(format!(
                    "truncate `{}`: got {got:?}, expected {:?}",
                    case.name, case.expected
                ));
            }
        }
        for case in POSITIVE_FFI_U32_CASES {
            let got = positive_ffi_u32(case.raw);
            let exp = case.expected.and_then(NonZeroU32::new);
            if got != exp {
                failures.push(format!(
                    "positive_ffi_u32 `{}`: got {got:?}, expected {exp:?}",
                    case.name
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn bounded_cstr_bytes_table_and_exact_allocation_bound_hold() {
        let mut failures = Vec::new();
        for case in BOUNDED_CSTR_CASES {
            let got = match case.buf {
                None => unsafe { bounded_cstr_bytes(core::ptr::null(), case.max_len) },
                // Copy into an exact-sized heap allocation so Miri proves zero
                // 1-byte-past-allocation reads on both NUL-terminated and
                // `max_len + 1` unterminated buffers.
                Some(slice) => {
                    let exact = slice.to_vec();
                    let res = unsafe {
                        bounded_cstr_bytes(exact.as_ptr().cast::<c_char>(), case.max_len)
                    };
                    res.map(|bytes| {
                        // Re-map borrowed slice to static expected slice if equal,
                        // or leak a tiny mismatch copy only on failure.
                        if Ok(bytes) == case.expected {
                            case.expected.unwrap()
                        } else {
                            Box::leak(bytes.to_vec().into_boxed_slice())
                        }
                    })
                }
            };
            if got != case.expected {
                failures.push(format!(
                    "bounded_cstr `{}`: got {got:?}, expected {:?}",
                    case.name, case.expected
                ));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    // =========================================================================
    // 4. Concurrency / Panic-Containment / Truncation Probes
    // =========================================================================

    #[test]
    fn ffi_guard_variants_contain_panics_and_truncate_before_cloning() {
        assert_eq!(ffi_guard(-1i32, || 42), 42);
        assert_eq!(ffi_guard(-1i32, || panic!("boom")), -1);

        assert_eq!(
            ffi_guard_with(|msg| format!("err:{msg}"), || "ok".to_owned()),
            "ok"
        );
        assert_eq!(
            ffi_guard_with(|msg| msg, || panic!("static-str-panic")),
            "static-str-panic"
        );
        assert_eq!(
            ffi_guard_with(
                |msg| msg,
                || std::panic::panic_any(String::from("owned-string-panic"))
            ),
            "owned-string-panic"
        );
        assert_eq!(
            ffi_guard_with(|msg| msg, || std::panic::panic_any(12345u64)),
            "non-string panic payload"
        );

        let limit = BoundaryLimits::DEFAULT.max_error_message_bytes;
        let oversized = format!("{}🦀tail", "x".repeat(limit - 2));
        let truncated = ffi_guard_with(|msg| msg, move || std::panic::panic_any(oversized));
        assert_eq!(truncated.len(), limit - 2);
    }

    #[cfg(not(miri))]
    #[test]
    fn ffi_guard_absorbs_secondary_drop_panic_without_aborting() {
        static DROPS: AtomicUsize = AtomicUsize::new(0);

        struct DoublePanicPayload;
        impl Drop for DoublePanicPayload {
            fn drop(&mut self) {
                DROPS.fetch_add(1, Ordering::SeqCst);
                panic!("secondary panic inside Drop");
            }
        }

        DROPS.store(0, Ordering::SeqCst);
        let fallback = ffi_guard(99u32, || std::panic::panic_any(DoublePanicPayload));
        assert_eq!(fallback, 99);
        assert_eq!(DROPS.load(Ordering::SeqCst), 1);

        let msg = ffi_guard_with(|diag| diag, || std::panic::panic_any(DoublePanicPayload));
        assert_eq!(msg, "non-string panic payload");
        assert_eq!(DROPS.load(Ordering::SeqCst), 2);
    }
}
