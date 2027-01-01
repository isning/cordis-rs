//! Minimal zero-dependency Rust `cdylib` implementing the 4 thin-waist Cordis
//! `c_abi_v1` symbols (`cordis_alloc`, `cordis_free`, `cordis_plugin_entry`,
//! `cordis_service_dispatch`) for the offline 1,000-plugin RSS gate.

use std::alloc::{Layout, alloc, dealloc};
use std::ffi::c_void;
use std::ptr;

const STATUS_OK: u32 = 0;
const CORDIS_STATUS_INVALID_ARG: u32 = 1;
const CORDIS_STATUS_UNAVAILABLE: u32 = 11;

/// Allocate a guest-owned byte buffer of `len` bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cordis_alloc(len: usize) -> *mut u8 {
    let size = len.max(1);
    let Ok(layout) = Layout::from_size_align(size, 1) else {
        return ptr::null_mut();
    };
    unsafe { alloc(layout) }
}

/// Free a guest-owned byte buffer previously returned by `cordis_alloc`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cordis_free(ptr: *mut u8, len: usize) {
    if ptr.is_null() {
        return;
    }
    let size = len.max(1);
    if let Ok(layout) = Layout::from_size_align(size, 1) {
        unsafe { dealloc(ptr, layout) };
    }
}

/// Thin-waist C-ABI plugin activation entry point.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cordis_plugin_entry(
    _host_ctx: *mut c_void,
    _cfg_ptr: *const u8,
    _cfg_len: usize,
) -> u32 {
    STATUS_OK
}

/// Optional thin-waist C-ABI service dispatch entry point returning `"ok"`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn cordis_service_dispatch(
    _svc_ptr: *const u8,
    _svc_len: usize,
    _codec: u8,
    _req_ptr: *const u8,
    _req_len: usize,
    out_ptr: *mut *mut u8,
    out_len: *mut usize,
) -> u32 {
    const RESP: &[u8] = b"ok";
    if out_ptr.is_null() || out_len.is_null() {
        return CORDIS_STATUS_INVALID_ARG;
    }
    let buf = unsafe { cordis_alloc(RESP.len()) };
    if buf.is_null() {
        return CORDIS_STATUS_UNAVAILABLE;
    }
    unsafe {
        ptr::copy_nonoverlapping(RESP.as_ptr(), buf, RESP.len());
        *out_ptr = buf;
        *out_len = RESP.len();
    }
    STATUS_OK
}
