/*
 * Cordis Plugin Thin-Waist C ABI v1 Header
 *
 * Covers both Native C/C++/Zig shared libraries (.so/.dylib/.dll) and
 * Core Wasm modules (#ifdef __wasm__) with one minimal 4-symbol contract
 * aligned 1-to-1 with `cordis_plugin_abi::v1::AbiStatusCode` and `c_abi_v1`.
 */
#pragma once
#ifndef CORDIS_ABI_H
#define CORDIS_ABI_H

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

#define CORDIS_ABI_MAJOR 1u
#define CORDIS_ABI_MINOR 0u

/* Capability bitmask (1-to-1 with cordis_plugin_abi::v1::caps) */
#define CORDIS_CAP_RPC             (UINT64_C(1) << 0)
#define CORDIS_CAP_EVENTS          (UINT64_C(1) << 1)
#define CORDIS_CAP_STREAMS         (UINT64_C(1) << 2)
#define CORDIS_CAP_CONFIG_SCHEMA   (UINT64_C(1) << 3)
#define CORDIS_CAP_TRACING_CONTEXT (UINT64_C(1) << 4)
#define CORDIS_CAP_PERMISSIONS     (UINT64_C(1) << 5)

/* Unified ABI v1 status codes (1-to-1 with cordis_plugin_abi::v1::AbiStatusCode) */
typedef uint32_t cordis_status_t;
#define CORDIS_STATUS_OK                      0u
#define CORDIS_STATUS_INVALID_ARG             1u
#define CORDIS_STATUS_NOT_FOUND               2u
#define CORDIS_STATUS_PERMISSION_DENIED       3u
#define CORDIS_STATUS_TIMEOUT                 4u
#define CORDIS_STATUS_CANCELLED               5u
#define CORDIS_STATUS_BACKPRESSURE_FULL       6u
#define CORDIS_STATUS_QUOTA_EXCEEDED          7u
#define CORDIS_STATUS_DRAINING                8u
#define CORDIS_STATUS_INTERNAL                9u
#define CORDIS_STATUS_ABI_MISMATCH            10u
#define CORDIS_STATUS_UNAVAILABLE             11u
#define CORDIS_STATUS_CODEC_UNSUPPORTED       12u
#define CORDIS_STATUS_POLLED_AFTER_COMPLETION 13u
#define CORDIS_STATUS_CODEC_CHANGED           14u

/* Wire codec single-bit tags (1-to-1 with cordis_plugin_abi::v1::WireCodec) */
#define CORDIS_CODEC_JSON     (UINT8_C(1) << 0)
#define CORDIS_CODEC_CBOR     (UINT8_C(1) << 1)
#define CORDIS_CODEC_RKYV     (UINT8_C(1) << 2)
#define CORDIS_CODEC_POSTCARD (UINT8_C(1) << 3)
#define CORDIS_CODEC_MASK_POLYGLOT (CORDIS_CODEC_JSON | CORDIS_CODEC_CBOR)

/* Dedicated sandbox container directory kinds */
typedef uint32_t cordis_container_dir_t;
#define CORDIS_CONTAINER_DATA  0u
#define CORDIS_CONTAINER_CACHE 1u
#define CORDIS_CONTAINER_TMP   2u

/* Log levels (1-to-1 with tracing/log severity) */
#define CORDIS_LOG_ERROR 0u
#define CORDIS_LOG_WARN  1u
#define CORDIS_LOG_INFO  2u
#define CORDIS_LOG_DEBUG 3u
#define CORDIS_LOG_TRACE 4u

/* Thin-waist host call opcodes (1-to-1 with cordis_plugin_abi::c_abi_v1::OP_*) */
#define CORDIS_OP_PROVIDE_SERVICE       1u
#define CORDIS_OP_CALL_SERVICE          2u
#define CORDIS_OP_EMIT_EVENT            3u
#define CORDIS_OP_ON_EVENT              4u
#define CORDIS_OP_LOG                   5u
#define CORDIS_OP_STREAM_OPEN           6u
#define CORDIS_OP_STREAM_SEND           7u
#define CORDIS_OP_STREAM_RECV           8u
#define CORDIS_OP_STREAM_CLOSE          9u
#define CORDIS_OP_CALLER_HAS_PERMISSION 10u
#define CORDIS_OP_CONTAINER_DIR         11u

/* Symbol export visibility attribute for C/C++ plugin entrypoints */
#if defined(_WIN32) || defined(__CYGWIN__)
#define CORDIS_EXPORT __declspec(dllexport)
#elif defined(__GNUC__) || defined(__clang__)
#define CORDIS_EXPORT __attribute__((visibility("default")))
#else
#define CORDIS_EXPORT
#endif

/* Borrowed read-only byte slice (valid for duration of the call) */
typedef struct {
    const uint8_t* ptr;
    size_t len;
} cordis_bytes_view_t;

static inline cordis_bytes_view_t cordis_make_bytes_view(const uint8_t* ptr, size_t len) {
    cordis_bytes_view_t v;
    v.ptr = ptr;
    v.len = len;
    return v;
}

/* Compile-time string literal view without strlen() (ISO C11 & ISO C++17 safe). */
#define CORDIS_STR(lit) \
    cordis_make_bytes_view((const uint8_t*)("" lit), sizeof("" lit) - 1u)

#define CORDIS_EMPTY_VIEW \
    cordis_make_bytes_view(NULL, 0u)

/* Early-return error propagation macro */
#define CORDIS_TRY(expr)                             \
    do {                                             \
        cordis_status_t cordis_try_status_ = (expr); \
        if (cordis_try_status_ != CORDIS_STATUS_OK) {\
            return cordis_try_status_;               \
        }                                            \
    } while (0)

/* Native C ABI host-call callback (6 arguments with leading host_ctx) */
typedef cordis_status_t (*cordis_thin_host_call_fn)(
    void* host_ctx,
    uint32_t op,
    const uint8_t* req_ptr,
    size_t req_len,
    uint8_t** out_ptr,
    size_t* out_len);

typedef struct cordis_thin_host_ctx {
    cordis_thin_host_call_fn host_call;
    void* user_data;
} cordis_thin_host_ctx_t;

/* 4-symbol thin-waist plugin exports */
CORDIS_EXPORT void* cordis_alloc(size_t len);
CORDIS_EXPORT void  cordis_free(void* ptr, size_t len);
#ifdef __wasm__
CORDIS_EXPORT cordis_status_t cordis_plugin_entry(
    const uint8_t* cfg_ptr,
    size_t cfg_len);
#else
CORDIS_EXPORT cordis_status_t cordis_plugin_entry(
    void* host_ctx,
    const uint8_t* cfg_ptr,
    size_t cfg_len);
#endif
CORDIS_EXPORT cordis_status_t cordis_service_dispatch(
    const uint8_t* svc_ptr,
    size_t svc_len,
    uint8_t codec,
    const uint8_t* req_ptr,
    size_t req_len,
    uint8_t** out_ptr,
    size_t* out_len);

#ifdef __wasm__
/* Core Wasm host-import trampoline (matches cordis_plugin_abi::c_abi_v1::SYMBOL_HOST_CALL) */
#if defined(__clang__)
__attribute__((import_module("cordis"), import_name("cordis_host_call")))
#endif
cordis_status_t cordis_host_call(
    uint32_t op,
    const uint8_t* req_ptr,
    size_t req_len,
    uint8_t** out_ptr,
    size_t* out_len);
#endif

#ifdef __cplusplus
}
#endif

#endif /* CORDIS_ABI_H */
