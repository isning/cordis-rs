//! Compile-and-run C11 & C++17 + ASan/LSan verification for the official
//! `cordis_abi.h` header.

use std::path::Path;
use std::process::Command;

fn common_test_source(perms_json_arg: &str) -> String {
    format!(
        r#"
#include "cordis_abi.h"
/* Verify double-include guard works cleanly */
#include "cordis_abi.h"
#include <assert.h>
#include <stdlib.h>
#include <string.h>

static const char* REQ_DEPS[] = {{ "cordis.storage.StorageService" }};

CORDIS_PLUGIN_DEFINE(
    "c-echo-plugin",
    "1.0.0",
    CORDIS_CAP_RPC | CORDIS_CAP_PERMISSIONS,
    CORDIS_CAP_STREAMS,
    REQ_DEPS,
    1u,
    NULL,
    0u,
    {perms_json_arg}
)

static void test_host_free(void* host_ctx, cordis_bytes_owned_t buf) {{
    (void)host_ctx;
    free(buf.ptr);
}}

static cordis_status_t test_alloc_bytes(void* host_ctx, size_t len, cordis_bytes_owned_t* out_buf) {{
    (void)host_ctx;
    uint8_t* ptr = (uint8_t*)malloc(len == 0 ? 1 : len);
    if (!ptr) return CORDIS_INTERNAL;
    out_buf->ptr = ptr;
    out_buf->len = len;
    out_buf->cap = len == 0 ? 1 : len;
    return CORDIS_OK;
}}

static cordis_status_t test_alloc_fail(void* host_ctx, size_t len, cordis_bytes_owned_t* out_buf) {{
    (void)host_ctx;
    (void)len;
    (void)out_buf;
    return CORDIS_QUOTA_EXCEEDED;
}}

static cordis_status_t test_alloc_undersized(void* host_ctx, size_t len, cordis_bytes_owned_t* out_buf) {{
    (void)host_ctx;
    (void)len;
    uint8_t* ptr = (uint8_t*)malloc(1);
    if (!ptr) return CORDIS_INTERNAL;
    out_buf->ptr = ptr;
    out_buf->len = 0;
    out_buf->cap = 1;
    return CORDIS_OK;
}}

static uint8_t test_caller_has_perm(void* host_ctx, cordis_bytes_view_t perm) {{
    (void)host_ctx;
    return (perm.len == 9 && memcmp(perm.ptr, "sql.write", 9) == 0) ? 1u : 0u;
}}

static cordis_status_t try_helper(cordis_status_t first, cordis_status_t second) {{
    CORDIS_TRY(first);
    CORDIS_TRY(second);
    return CORDIS_OK;
}}

static cordis_status_t handle_ping(
    cordis_ctx_t* ctx,
    cordis_bytes_view_t payload,
    const cordis_call_meta_t* meta,
    cordis_bytes_owned_t* out_resp,
    cordis_bytes_owned_t* out_err)
{{
    (void)payload;
    (void)out_err;
    if (!cordis_caller_has_permission(ctx, CORDIS_STR("sql.write"))) {{
        return CORDIS_PERMISSION_DENIED;
    }}
    assert(meta->struct_size == sizeof(cordis_call_meta_t));
    return cordis_bytes_copy(ctx, CORDIS_STR("pong"), out_resp);
}}

cordis_status_t cordis_plugin_apply(
    cordis_ctx_t* ctx,
    cordis_bytes_view_t config_json,
    cordis_bytes_owned_t* out_err)
{{
    (void)ctx;
    (void)config_json;
    (void)out_err;
    return CORDIS_OK;
}}

int main(void) {{
    const cordis_abi_header_t* hdr = cordis_plugin_describe();
    assert(hdr->struct_size == sizeof(cordis_abi_header_t));
    assert(hdr->abi_major == CORDIS_ABI_MAJOR);
    assert(hdr->abi_minor == CORDIS_ABI_MINOR);
    assert(hdr->plugin_id.len == 13);
    assert(hdr->inject_required_len == 1);

    /* Verify CORDIS_TRY early-return propagation */
    assert(try_helper(CORDIS_OK, CORDIS_OK) == CORDIS_OK);
    assert(try_helper(CORDIS_PERMISSION_DENIED, CORDIS_OK) == CORDIS_PERMISSION_DENIED);
    assert(try_helper(CORDIS_OK, CORDIS_TIMEOUT) == CORDIS_TIMEOUT);

    cordis_host_vtable_t vtable;
    memset(&vtable, 0, sizeof(vtable));
    vtable.struct_size = (uint32_t)sizeof(cordis_host_vtable_t);
    vtable.host_free = test_host_free;
    vtable.alloc_bytes = test_alloc_bytes;
    vtable.caller_has_permission = test_caller_has_perm;

    cordis_ctx_t ctx = {{ &vtable, NULL }};
    cordis_call_meta_t meta;
    memset(&meta, 0, sizeof(meta));
    meta.struct_size = (uint32_t)sizeof(cordis_call_meta_t);
    meta.caller_plugin_id = CORDIS_STR("caller-app");

    cordis_bytes_owned_t resp = {{ NULL, 0, 0 }};
    cordis_bytes_owned_t err = {{ NULL, 0, 0 }};
    cordis_status_t st = handle_ping(&ctx, CORDIS_STR("ping"), &meta, &resp, &err);
    assert(st == CORDIS_OK);
    assert(resp.len == 4 && memcmp(resp.ptr, "pong", 4) == 0);
    cordis_bytes_free(&ctx, resp);

    /* Verify cordis_bytes_copy error paths */
    assert(cordis_bytes_copy(NULL, CORDIS_STR("a"), &resp) == CORDIS_INVALID_ARG);
    assert(cordis_bytes_copy(&ctx, CORDIS_STR("a"), NULL) == CORDIS_INVALID_ARG);
    cordis_bytes_view_t bad_view = cordis_make_bytes_view(NULL, 4u);
    assert(cordis_bytes_copy(&ctx, bad_view, &resp) == CORDIS_INVALID_ARG);

    cordis_host_vtable_t fail_vt = vtable;
    fail_vt.alloc_bytes = test_alloc_fail;
    cordis_ctx_t fail_ctx = {{ &fail_vt, NULL }};
    assert(cordis_bytes_copy(&fail_ctx, CORDIS_STR("hello"), &resp) == CORDIS_QUOTA_EXCEEDED);

    cordis_host_vtable_t small_vt = vtable;
    small_vt.alloc_bytes = test_alloc_undersized;
    cordis_ctx_t small_ctx = {{ &small_vt, NULL }};
    resp.ptr = NULL;
    resp.len = 0;
    resp.cap = 0;
    assert(cordis_bytes_copy(&small_ctx, CORDIS_STR("hello"), &resp) == CORDIS_INTERNAL);
    assert(resp.ptr == NULL && resp.len == 0 && resp.cap == 0);

    /* Verify offsetof-based struct_size guard rejects truncated vtable */
    cordis_host_vtable_t trunc_vt = vtable;
    trunc_vt.struct_size = (uint32_t)offsetof(cordis_host_vtable_t, caller_has_permission);
    cordis_ctx_t trunc_ctx = {{ &trunc_vt, NULL }};
    assert(cordis_caller_has_permission(&trunc_ctx, CORDIS_STR("sql.write")) == 0u);

    return 0;
}}
"#
    )
}

#[test]
fn cordis_abi_header_compiles_strict_c11_and_passes_asan() {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("include");
    assert!(include_dir.join("cordis_abi.h").exists());

    let tmp_dir =
        std::env::temp_dir().join(format!("cordis_abi_c11_test_{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");

    let c_src = tmp_dir.join("plugin_test.c");
    let bin_path = tmp_dir.join("plugin_test");

    let source = common_test_source(r#""{\"schema_version\":1}""#);
    std::fs::write(&c_src, source).expect("write C test source");

    let cc = std::env::var("CC").ok().unwrap_or_else(|| {
        for candidate in ["clang", "cc", "gcc"] {
            if Command::new(candidate).arg("--version").output().is_ok() {
                return candidate.to_owned();
            }
        }
        "cc".to_owned()
    });
    let status = Command::new(&cc)
        .args([
            "-std=c11",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fsanitize=address,leak",
            "-I",
        ])
        .arg(&include_dir)
        .arg(&c_src)
        .arg("-o")
        .arg(&bin_path)
        .status()
        .expect("invoke C compiler");
    assert!(status.success(), "{cc} failed to compile cordis_abi.h test");

    let run = Command::new(&bin_path)
        .status()
        .expect("run compiled C ABI ASan test");
    assert!(run.success(), "C ABI ASan test binary failed");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn cordis_abi_header_compiles_strict_cpp17_with_null_perms_and_passes_asan() {
    let cxx = std::env::var("CXX").ok().or_else(|| {
        for candidate in ["clang++", "g++", "c++"] {
            if Command::new(candidate).arg("--version").output().is_ok() {
                return Some(candidate.to_owned());
            }
        }
        None
    });
    let Some(cxx) = cxx else {
        // Gracefully skip only when no C++ compiler is installed in the environment.
        return;
    };

    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("include");
    assert!(include_dir.join("cordis_abi.h").exists());

    let tmp_dir =
        std::env::temp_dir().join(format!("cordis_abi_cpp17_test_{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");

    let cpp_src = tmp_dir.join("plugin_test.cpp");
    let bin_path = tmp_dir.join("plugin_test_cpp");

    let mut source = common_test_source("NULL");
    source.push_str(
        r#"
/* Extra C++17 check: verify NULL perms_json_lit produces empty view */
static int verify_null_perms_at_link_time(void) {
    const cordis_abi_header_t* hdr = cordis_plugin_describe();
    assert(hdr->permissions_manifest_json.ptr == NULL);
    assert(hdr->permissions_manifest_json.len == 0u);
    return 0;
}
static int _cordis_cpp_check_init = verify_null_perms_at_link_time();
"#,
    );
    std::fs::write(&cpp_src, source).expect("write C++ test source");

    let status = Command::new(&cxx)
        .args([
            "-std=c++17",
            "-Wall",
            "-Wextra",
            "-Werror",
            "-fsanitize=address,leak",
            "-I",
        ])
        .arg(&include_dir)
        .arg(&cpp_src)
        .arg("-o")
        .arg(&bin_path)
        .status()
        .expect("invoke C++ compiler");
    assert!(
        status.success(),
        "{cxx} failed to compile cordis_abi.h C++17 test"
    );

    let run = Command::new(&bin_path)
        .status()
        .expect("run compiled C++17 ABI ASan test");
    assert!(run.success(), "C++17 ABI ASan test binary failed");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
