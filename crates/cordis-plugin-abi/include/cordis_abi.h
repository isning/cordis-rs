/*
 * Cordis Plugin C ABI v1 Header (Official Ergonomic Edition)
 *
 * Covers both Native C/C++/Zig shared libraries (.so/.dylib/.dll) and
 * Core Wasm modules (#ifdef __wasm__) with one unified contract.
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
#define CORDIS_OK                0u
#define CORDIS_INVALID_ARG       1u
#define CORDIS_NOT_FOUND         2u
#define CORDIS_PERMISSION_DENIED 3u
#define CORDIS_TIMEOUT           4u
#define CORDIS_CANCELLED         5u
#define CORDIS_BACKPRESSURE_FULL 6u
#define CORDIS_QUOTA_EXCEEDED    7u
#define CORDIS_DRAINING          8u
#define CORDIS_INTERNAL          9u
#define CORDIS_ABI_MISMATCH      10u

/* Unified codec IDs */
#define CORDIS_CODEC_RKYV     1u
#define CORDIS_CODEC_CBOR     2u
#define CORDIS_CODEC_JSON     3u
#define CORDIS_CODEC_POSTCARD 4u

/* Dedicated sandbox container directory kinds */
typedef uint32_t cordis_container_dir_t;
#define CORDIS_CONTAINER_DATA  0u
#define CORDIS_CONTAINER_CACHE 1u
#define CORDIS_CONTAINER_TMP   2u

typedef uint64_t cordis_stream_id_t; /* 0 = invalid handle */

/* Borrowed read-only byte slice (valid for duration of the call) */
typedef struct {
    const uint8_t* ptr;
    size_t len;
} cordis_bytes_view_t;

/* Owned byte buffer (must be freed by the allocator side that produced it) */
typedef struct {
    uint8_t* ptr;
    size_t len;
    size_t cap;
} cordis_bytes_owned_t;

typedef struct {
    uint32_t struct_size; /* sizeof(cordis_abi_header_t) */
    uint16_t abi_major;
    uint16_t abi_minor;
    uint64_t required_caps;
    uint64_t optional_caps;
    cordis_bytes_view_t plugin_id;      /* UTF-8, ^[a-z0-9][a-z0-9._-]{0,63}$ */
    cordis_bytes_view_t plugin_version; /* UTF-8 SemVer */
    const char* const* inject_required;
    size_t inject_required_len;
    const char* const* inject_optional;
    size_t inject_optional_len;
    cordis_bytes_view_t permissions_manifest_json; /* optional schema_version=1 JSON */
} cordis_abi_header_t;

typedef struct {
    uint32_t struct_size; /* sizeof(cordis_call_meta_t) */
    uint32_t _reserved;   /* explicit 8-byte alignment padding */
    uint64_t deadline_ms; /* 0 = no deadline */
    cordis_bytes_view_t traceparent;
    cordis_bytes_view_t tracestate;
    /* Read-only host-stamped direct caller ID on inbound calls; ignored on outbound calls */
    cordis_bytes_view_t caller_plugin_id;
} cordis_call_meta_t;

typedef struct cordis_host_vtable_s cordis_host_vtable_t;

/* Opaque ergonomic context handle passed to plugin callbacks */
typedef struct {
    const cordis_host_vtable_t* vtable;
    void* host_ctx;
} cordis_ctx_t;

typedef cordis_status_t (*cordis_method_fn)(
    cordis_ctx_t* ctx,
    cordis_bytes_view_t payload,
    const cordis_call_meta_t* meta,
    cordis_bytes_owned_t* out_resp,
    cordis_bytes_owned_t* out_err);

typedef void (*cordis_dispose_fn)(void* userdata);

struct cordis_host_vtable_s {
    uint32_t struct_size; /* sizeof(cordis_host_vtable_t) */
    uint32_t _reserved;   /* explicit 8-byte alignment padding */
    void (*host_free)(void* host_ctx, cordis_bytes_owned_t buf);
    cordis_status_t (*alloc_bytes)(void* host_ctx, size_t len, cordis_bytes_owned_t* out_buf);
    cordis_status_t (*provide_method)(
        void* host_ctx,
        cordis_bytes_view_t service,
        cordis_bytes_view_t method,
        cordis_bytes_view_t required_permission,
        cordis_method_fn handler,
        cordis_bytes_owned_t* out_err);
    cordis_status_t (*call_service)(
        void* host_ctx,
        cordis_bytes_view_t service,
        cordis_bytes_view_t method,
        cordis_bytes_view_t payload,
        const cordis_call_meta_t* meta,
        cordis_bytes_owned_t* out_resp,
        cordis_bytes_owned_t* out_err);
    cordis_status_t (*emit_event)(
        void* host_ctx,
        cordis_bytes_view_t topic,
        cordis_bytes_view_t payload,
        const cordis_call_meta_t* meta,
        cordis_bytes_owned_t* out_err);
    cordis_status_t (*stream_open)(
        void* host_ctx,
        cordis_bytes_view_t service,
        cordis_bytes_view_t method,
        const cordis_call_meta_t* meta,
        uint32_t capacity,
        cordis_stream_id_t* out_tx,
        cordis_stream_id_t* out_rx,
        cordis_bytes_owned_t* out_err);
    cordis_status_t (*stream_send)(
        void* host_ctx,
        cordis_stream_id_t tx,
        cordis_bytes_view_t chunk,
        cordis_bytes_owned_t* out_err);
    cordis_status_t (*stream_recv)(
        void* host_ctx,
        cordis_stream_id_t rx,
        cordis_bytes_owned_t* out_chunk,
        uint8_t* out_eof,
        cordis_bytes_owned_t* out_err);
    void (*stream_close)(void* host_ctx, cordis_stream_id_t handle, cordis_status_t abort_code);
    uint8_t (*caller_has_permission)(void* host_ctx, cordis_bytes_view_t perm);
    cordis_status_t (*container_dir)(
        void* host_ctx,
        cordis_container_dir_t kind,
        cordis_bytes_owned_t* out_path);
    void (*on_dispose)(void* host_ctx, cordis_dispose_fn fn, void* userdata);
    void (*log)(void* host_ctx, uint8_t level, cordis_bytes_view_t target, cordis_bytes_view_t msg);
};

/* ============================================================================
 * Ergonomic header-only helpers & macros (zero runtime overhead)
 * ============================================================================ */

/* Symbol export visibility attribute for C/C++ plugin entrypoints */
#if defined(_WIN32) || defined(__CYGWIN__)
#define CORDIS_EXPORT __declspec(dllexport)
#elif defined(__GNUC__) || defined(__clang__)
#define CORDIS_EXPORT __attribute__((visibility("default")))
#else
#define CORDIS_EXPORT
#endif

/* Log levels for vtable->log (1-to-1 with tracing/log severity) */
#define CORDIS_LOG_ERROR 0u
#define CORDIS_LOG_WARN  1u
#define CORDIS_LOG_INFO  2u
#define CORDIS_LOG_DEBUG 3u
#define CORDIS_LOG_TRACE 4u

static inline cordis_bytes_view_t cordis_make_bytes_view(const uint8_t* ptr, size_t len) {
    cordis_bytes_view_t v;
    v.ptr = ptr;
    v.len = len;
    return v;
}

/* Compile-time string literal view without strlen() (ISO C11 & ISO C++17 safe).
 * Concatenating `"" lit` enforces that `lit` is a string literal at compile time. */
#define CORDIS_STR(lit) \
    cordis_make_bytes_view((const uint8_t*)("" lit), sizeof("" lit) - 1u)

#define CORDIS_EMPTY_VIEW \
    cordis_make_bytes_view(NULL, 0u)

/* Early-return error propagation macro */
#define CORDIS_TRY(expr)                             \
    do {                                             \
        cordis_status_t cordis_try_status_ = (expr); \
        if (cordis_try_status_ != CORDIS_OK) {       \
            return cordis_try_status_;               \
        }                                            \
    } while (0)

/* One-line plugin descriptor export macro (requires a string literal for perms_json_lit;
 * use CORDIS_PLUGIN_DEFINE_NO_PERMS when no permissions manifest is embedded). */
#define CORDIS_PLUGIN_DEFINE(                                                       \
    id_lit, ver_lit, req_caps, opt_caps, req_deps, req_len, opt_deps, opt_len,      \
    perms_json_lit)                                                                 \
    CORDIS_EXPORT const cordis_abi_header_t* cordis_plugin_describe(void) {         \
        static const cordis_abi_header_t hdr = {                                    \
            (uint32_t)sizeof(cordis_abi_header_t),                                  \
            CORDIS_ABI_MAJOR,                                                       \
            CORDIS_ABI_MINOR,                                                       \
            (req_caps),                                                             \
            (opt_caps),                                                             \
            { (const uint8_t*)("" id_lit), sizeof("" id_lit) - 1u },                \
            { (const uint8_t*)("" ver_lit), sizeof("" ver_lit) - 1u },              \
            (req_deps),                                                             \
            (req_len),                                                              \
            (opt_deps),                                                             \
            (opt_len),                                                              \
            { (const uint8_t*)("" perms_json_lit), sizeof("" perms_json_lit) - 1u } \
        };                                                                          \
        return &hdr;                                                                \
    }

/* One-line plugin descriptor export macro without a permissions manifest */
#define CORDIS_PLUGIN_DEFINE_NO_PERMS(                                            \
    id_lit, ver_lit, req_caps, opt_caps, req_deps, req_len, opt_deps, opt_len)    \
    CORDIS_EXPORT const cordis_abi_header_t* cordis_plugin_describe(void) {       \
        static const cordis_abi_header_t hdr = {                                  \
            (uint32_t)sizeof(cordis_abi_header_t),                                \
            CORDIS_ABI_MAJOR,                                                     \
            CORDIS_ABI_MINOR,                                                     \
            (req_caps),                                                           \
            (opt_caps),                                                           \
            { (const uint8_t*)("" id_lit), sizeof("" id_lit) - 1u },              \
            { (const uint8_t*)("" ver_lit), sizeof("" ver_lit) - 1u },            \
            (req_deps),                                                           \
            (req_len),                                                            \
            (opt_deps),                                                           \
            (opt_len),                                                            \
            { NULL, 0u }                                                          \
        };                                                                        \
        return &hdr;                                                              \
    }

/* Single-evaluation bounds-checked vtable slot probe using `struct_size` and `offsetof`. */
static inline int cordis_vtable_slot_present(
    const cordis_host_vtable_t* vt,
    size_t field_offset,
    size_t field_size)
{
    if (!vt || (size_t)vt->struct_size < field_offset + field_size) {
        return 0;
    }
    const uint8_t* p = (const uint8_t*)vt + field_offset;
    for (size_t i = 0; i < field_size; ++i) {
        if (p[i] != 0u) {
            return 1;
        }
    }
    return 0;
}

#define CORDIS_VTABLE_HAS(vt, field)                            \
    cordis_vtable_slot_present(                                 \
        (vt),                                                   \
        offsetof(cordis_host_vtable_t, field),                  \
        sizeof(((const cordis_host_vtable_t*)0)->field))

static inline void cordis_bytes_free(const cordis_ctx_t* ctx, cordis_bytes_owned_t buf) {
    if (ctx && CORDIS_VTABLE_HAS(ctx->vtable, host_free) && buf.ptr) {
        ctx->vtable->host_free(ctx->host_ctx, buf);
    }
}

static inline cordis_status_t cordis_bytes_copy(
    const cordis_ctx_t* ctx,
    cordis_bytes_view_t src,
    cordis_bytes_owned_t* out_buf)
{
    if (!ctx || !CORDIS_VTABLE_HAS(ctx->vtable, alloc_bytes) || !out_buf) {
        return CORDIS_INVALID_ARG;
    }
    if (src.len > 0 && !src.ptr) {
        return CORDIS_INVALID_ARG;
    }
    cordis_status_t st = ctx->vtable->alloc_bytes(ctx->host_ctx, src.len, out_buf);
    if (st != CORDIS_OK) {
        return st;
    }
    if (src.len > 0 && (!out_buf->ptr || out_buf->cap < src.len)) {
        cordis_bytes_free(ctx, *out_buf);
        out_buf->ptr = NULL;
        out_buf->len = 0;
        out_buf->cap = 0;
        return CORDIS_INTERNAL;
    }
    for (size_t i = 0; i < src.len; ++i) {
        out_buf->ptr[i] = src.ptr[i];
    }
    out_buf->len = src.len;
    return CORDIS_OK;
}

static inline cordis_status_t cordis_provide_method(
    const cordis_ctx_t* ctx,
    cordis_bytes_view_t service,
    cordis_bytes_view_t method,
    cordis_bytes_view_t required_permission,
    cordis_method_fn handler,
    cordis_bytes_owned_t* out_err)
{
    if (!ctx || !CORDIS_VTABLE_HAS(ctx->vtable, provide_method) || !handler) {
        return CORDIS_INVALID_ARG;
    }
    return ctx->vtable->provide_method(
        ctx->host_ctx, service, method, required_permission, handler, out_err);
}

static inline cordis_status_t cordis_call_service(
    const cordis_ctx_t* ctx,
    cordis_bytes_view_t service,
    cordis_bytes_view_t method,
    cordis_bytes_view_t payload,
    const cordis_call_meta_t* meta,
    cordis_bytes_owned_t* out_resp,
    cordis_bytes_owned_t* out_err)
{
    if (!ctx || !CORDIS_VTABLE_HAS(ctx->vtable, call_service)) {
        return CORDIS_INVALID_ARG;
    }
    return ctx->vtable->call_service(
        ctx->host_ctx, service, method, payload, meta, out_resp, out_err);
}

static inline cordis_status_t cordis_emit_event(
    const cordis_ctx_t* ctx,
    cordis_bytes_view_t topic,
    cordis_bytes_view_t payload,
    const cordis_call_meta_t* meta,
    cordis_bytes_owned_t* out_err)
{
    if (!ctx || !CORDIS_VTABLE_HAS(ctx->vtable, emit_event)) {
        return CORDIS_INVALID_ARG;
    }
    return ctx->vtable->emit_event(ctx->host_ctx, topic, payload, meta, out_err);
}

static inline cordis_status_t cordis_stream_open(
    const cordis_ctx_t* ctx,
    cordis_bytes_view_t service,
    cordis_bytes_view_t method,
    const cordis_call_meta_t* meta,
    uint32_t capacity,
    cordis_stream_id_t* out_tx,
    cordis_stream_id_t* out_rx,
    cordis_bytes_owned_t* out_err)
{
    if (!ctx || !CORDIS_VTABLE_HAS(ctx->vtable, stream_open)) {
        return CORDIS_INVALID_ARG;
    }
    return ctx->vtable->stream_open(
        ctx->host_ctx, service, method, meta, capacity, out_tx, out_rx, out_err);
}

static inline cordis_status_t cordis_stream_send(
    const cordis_ctx_t* ctx,
    cordis_stream_id_t tx,
    cordis_bytes_view_t chunk,
    cordis_bytes_owned_t* out_err)
{
    if (!ctx || !CORDIS_VTABLE_HAS(ctx->vtable, stream_send)) {
        return CORDIS_INVALID_ARG;
    }
    return ctx->vtable->stream_send(ctx->host_ctx, tx, chunk, out_err);
}

static inline cordis_status_t cordis_stream_recv(
    const cordis_ctx_t* ctx,
    cordis_stream_id_t rx,
    cordis_bytes_owned_t* out_chunk,
    uint8_t* out_eof,
    cordis_bytes_owned_t* out_err)
{
    if (!ctx || !CORDIS_VTABLE_HAS(ctx->vtable, stream_recv)) {
        return CORDIS_INVALID_ARG;
    }
    return ctx->vtable->stream_recv(ctx->host_ctx, rx, out_chunk, out_eof, out_err);
}

static inline void cordis_stream_close(
    const cordis_ctx_t* ctx,
    cordis_stream_id_t handle,
    cordis_status_t abort_code)
{
    if (ctx && CORDIS_VTABLE_HAS(ctx->vtable, stream_close)) {
        ctx->vtable->stream_close(ctx->host_ctx, handle, abort_code);
    }
}

static inline uint8_t cordis_caller_has_permission(
    const cordis_ctx_t* ctx,
    cordis_bytes_view_t perm)
{
    if (!ctx || !CORDIS_VTABLE_HAS(ctx->vtable, caller_has_permission)) {
        return 0u;
    }
    return ctx->vtable->caller_has_permission(ctx->host_ctx, perm);
}

static inline cordis_status_t cordis_container_dir(
    const cordis_ctx_t* ctx,
    cordis_container_dir_t kind,
    cordis_bytes_owned_t* out_path)
{
    if (!ctx || !CORDIS_VTABLE_HAS(ctx->vtable, container_dir) || !out_path) {
        return CORDIS_INVALID_ARG;
    }
    return ctx->vtable->container_dir(ctx->host_ctx, kind, out_path);
}

static inline void cordis_on_dispose(
    const cordis_ctx_t* ctx,
    cordis_dispose_fn fn,
    void* userdata)
{
    if (ctx && CORDIS_VTABLE_HAS(ctx->vtable, on_dispose)) {
        ctx->vtable->on_dispose(ctx->host_ctx, fn, userdata);
    }
}

static inline void cordis_log_info(
    const cordis_ctx_t* ctx,
    cordis_bytes_view_t target,
    cordis_bytes_view_t msg)
{
    if (ctx && CORDIS_VTABLE_HAS(ctx->vtable, log)) {
        ctx->vtable->log(ctx->host_ctx, CORDIS_LOG_INFO, target, msg);
    }
}

/* Vtable-based plugin entrypoint symbols */
CORDIS_EXPORT const cordis_abi_header_t* cordis_plugin_describe(void);
CORDIS_EXPORT cordis_status_t cordis_plugin_apply(
    cordis_ctx_t* ctx,
    cordis_bytes_view_t config_json,
    cordis_bytes_owned_t* out_err);

/* Thin-waist 4-symbol C ABI protocol (used by cordis-executor CAbiExecutor) */
/* Host call opcodes (1-to-1 with cordis_plugin_abi::c_abi_v1::OP_*) */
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

/* Thin-waist signed status codes (1-to-1 with cordis_plugin_abi::c_abi_v1::STATUS_*) */
#define CORDIS_THIN_STATUS_OK                 0
#define CORDIS_THIN_STATUS_INVALID_ARGUMENT  (-1)
#define CORDIS_THIN_STATUS_UNAVAILABLE       (-2)
#define CORDIS_THIN_STATUS_CODEC_UNSUPPORTED (-3)
#define CORDIS_THIN_STATUS_INTERNAL_ERROR    (-4)

typedef int32_t (*cordis_thin_host_call_fn)(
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

CORDIS_EXPORT void* cordis_alloc(size_t len);
CORDIS_EXPORT void  cordis_free(void* ptr, size_t len);
CORDIS_EXPORT int32_t cordis_plugin_entry(
    void* host_ctx,
    const uint8_t* cfg_ptr,
    size_t cfg_len);
CORDIS_EXPORT int32_t cordis_service_dispatch(
    const uint8_t* svc_ptr,
    size_t svc_len,
    uint8_t codec,
    const uint8_t* req_ptr,
    size_t req_len,
    uint8_t** out_ptr,
    size_t* out_len);

#ifdef __wasm__
/* Core Wasm host-import trampoline (matches cordis_plugin_abi::c_abi_v1::SYMBOL_HOST_CALL) */
int32_t cordis_host_call(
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
