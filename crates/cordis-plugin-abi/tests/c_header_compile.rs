//! Compile-and-run C11 & C++17 + ASan/LSan verification for the official
//! `cordis_abi.h` header.

use std::path::Path;
use std::process::Command;

fn common_test_source(perms_json_arg: Option<&str>) -> String {
    let define_block = match perms_json_arg {
        Some(perms_lit) => format!(
            r#"CORDIS_PLUGIN_DEFINE(
    "c-echo-plugin",
    "1.0.0",
    CORDIS_CAP_RPC | CORDIS_CAP_PERMISSIONS,
    CORDIS_CAP_STREAMS,
    REQ_DEPS,
    1u,
    NULL,
    0u,
    {perms_lit}
)"#
        ),
        None => r#"CORDIS_PLUGIN_DEFINE_NO_PERMS(
    "c-echo-plugin",
    "1.0.0",
    CORDIS_CAP_RPC | CORDIS_CAP_PERMISSIONS,
    CORDIS_CAP_STREAMS,
    REQ_DEPS,
    1u,
    NULL,
    0u
)"#
        .to_owned(),
    };
    format!(
        r#"
#include "cordis_abi.h"
/* Verify double-include guard works cleanly */
#include "cordis_abi.h"
#include <assert.h>
#include <stdlib.h>
#include <string.h>

static const char* REQ_DEPS[] = {{ "cordis.storage.StorageService" }};

{define_block}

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

static cordis_status_t test_emit_event(
    void* host_ctx,
    cordis_bytes_view_t topic,
    cordis_bytes_view_t payload,
    const cordis_call_meta_t* meta,
    cordis_bytes_owned_t* out_err)
{{
    (void)host_ctx;
    (void)meta;
    (void)out_err;
    return (topic.len > 0 && payload.len > 0) ? CORDIS_OK : CORDIS_INVALID_ARG;
}}

static cordis_status_t test_stream_open(
    void* host_ctx,
    cordis_bytes_view_t service,
    cordis_bytes_view_t method,
    const cordis_call_meta_t* meta,
    uint32_t capacity,
    cordis_stream_id_t* out_tx,
    cordis_stream_id_t* out_rx,
    cordis_bytes_owned_t* out_err)
{{
    (void)host_ctx;
    (void)service;
    (void)method;
    (void)meta;
    (void)capacity;
    (void)out_err;
    if (out_tx) *out_tx = 11u;
    if (out_rx) *out_rx = 22u;
    return CORDIS_OK;
}}

static cordis_status_t test_stream_send(
    void* host_ctx,
    cordis_stream_id_t tx,
    cordis_bytes_view_t chunk,
    cordis_bytes_owned_t* out_err)
{{
    (void)host_ctx;
    (void)out_err;
    return (tx == 11u && chunk.len > 0) ? CORDIS_OK : CORDIS_INVALID_ARG;
}}

static cordis_status_t test_stream_recv(
    void* host_ctx,
    cordis_stream_id_t rx,
    cordis_bytes_owned_t* out_chunk,
    uint8_t* out_eof,
    cordis_bytes_owned_t* out_err)
{{
    (void)host_ctx;
    (void)out_chunk;
    (void)out_err;
    if (rx != 22u) return CORDIS_INVALID_ARG;
    if (out_eof) *out_eof = 1u;
    return CORDIS_OK;
}}

static void test_stream_close(void* host_ctx, cordis_stream_id_t handle, cordis_status_t abort_code) {{
    (void)host_ctx;
    (void)handle;
    (void)abort_code;
}}

static int vtable_eval_count = 0;
static const cordis_host_vtable_t* counted_vtable(const cordis_host_vtable_t* vt) {{
    vtable_eval_count += 1;
    return vt;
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

CORDIS_EXPORT cordis_status_t cordis_plugin_apply(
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

    /* Verify CORDIS_VTABLE_HAS evaluates its vtable argument exactly once */
    vtable_eval_count = 0;
    assert(CORDIS_VTABLE_HAS(counted_vtable(&vtable), caller_has_permission) == 1);
    assert(vtable_eval_count == 1);

    /* Verify emit_event and stream_* inline wrappers */
    vtable.emit_event = test_emit_event;
    vtable.stream_open = test_stream_open;
    vtable.stream_send = test_stream_send;
    vtable.stream_recv = test_stream_recv;
    vtable.stream_close = test_stream_close;
    assert(cordis_emit_event(&ctx, CORDIS_STR("demo.topic"), CORDIS_STR("hi"), &meta, &err) == CORDIS_OK);
    cordis_stream_id_t tx = 0u, rx = 0u;
    assert(cordis_stream_open(&ctx, CORDIS_STR("svc"), CORDIS_STR("m"), &meta, 8u, &tx, &rx, &err) == CORDIS_OK);
    assert(tx == 11u && rx == 22u);
    assert(cordis_stream_send(&ctx, tx, CORDIS_STR("chunk"), &err) == CORDIS_OK);
    uint8_t eof = 0u;
    assert(cordis_stream_recv(&ctx, rx, &resp, &eof, &err) == CORDIS_OK);
    assert(eof == 1u);
    cordis_stream_close(&ctx, tx, CORDIS_OK);

    return 0;
}}
"#
    )
}

fn find_c_compiler() -> Option<String> {
    if let Ok(cc) = std::env::var("CC") {
        let cc = cc.trim();
        if !cc.is_empty() {
            return Some(cc.to_owned());
        }
    }
    if cfg!(target_env = "msvc") {
        if Command::new("cl.exe").output().is_ok() {
            return Some("cl.exe".to_owned());
        }
        return None;
    }
    for candidate in ["clang", "cc", "gcc"] {
        if Command::new(candidate).arg("--version").output().is_ok() {
            return Some(candidate.to_owned());
        }
    }
    None
}

fn find_cpp_compiler() -> Option<String> {
    if let Ok(cxx) = std::env::var("CXX") {
        let cxx = cxx.trim();
        if !cxx.is_empty() {
            return Some(cxx.to_owned());
        }
    }
    if cfg!(target_env = "msvc") {
        if Command::new("cl.exe").output().is_ok() {
            return Some("cl.exe".to_owned());
        }
        return None;
    }
    for candidate in ["clang++", "g++", "c++"] {
        if Command::new(candidate).arg("--version").output().is_ok() {
            return Some(candidate.to_owned());
        }
    }
    None
}

fn is_msvc_cl_compiler(compiler: &str) -> bool {
    let bin = compiler.rsplit(['/', '\\']).next().unwrap_or(compiler);
    matches!(
        bin.to_ascii_lowercase().as_str(),
        "cl" | "cl.exe" | "clang-cl" | "clang-cl.exe"
    )
}

fn compile_source(
    compiler: &str,
    is_cpp: bool,
    include_dir: &Path,
    src_path: &Path,
    bin_path: &Path,
) {
    let mut cmd = Command::new(compiler);
    if is_msvc_cl_compiler(compiler) {
        let obj_path = bin_path.with_extension("obj");
        if let Some(work_dir) = bin_path.parent() {
            cmd.current_dir(work_dir);
        }
        if is_cpp {
            cmd.args(["/std:c++17", "/EHsc", "/W4", "/WX", "/nologo"]);
        } else {
            cmd.args(["/std:c11", "/W4", "/WX", "/nologo"]);
        }
        cmd.arg(format!("/I{}", include_dir.display()))
            .arg(src_path)
            .arg(format!("/Fo:{}", obj_path.display()))
            .arg(format!("/Fe:{}", bin_path.display()));
    } else {
        cmd.args([
            if is_cpp { "-std=c++17" } else { "-std=c11" },
            "-Wall",
            "-Wextra",
            "-Werror",
        ]);
        if cfg!(target_os = "linux") {
            cmd.arg("-fsanitize=address,leak");
        } else if cfg!(target_os = "macos") {
            cmd.arg("-fsanitize=address");
        }
        cmd.arg("-I")
            .arg(include_dir)
            .arg(src_path)
            .arg("-o")
            .arg(bin_path);
    }
    let output = cmd.output().expect("invoke C/C++ compiler");
    assert!(
        output.status.success(),
        "{compiler} failed to compile {} (status: {})\nstdout:\n{}\nstderr:\n{}",
        src_path.display(),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn cordis_abi_header_compiles_strict_c11_and_passes_asan() {
    let Some(cc) = find_c_compiler() else {
        return;
    };
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("include");
    assert!(include_dir.join("cordis_abi.h").exists());

    let tmp_dir =
        std::env::temp_dir().join(format!("cordis_abi_c11_test_{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");

    let c_src = tmp_dir.join("plugin_test.c");
    let bin_path = tmp_dir.join(if cfg!(windows) {
        "plugin_test.exe"
    } else {
        "plugin_test"
    });

    let source = common_test_source(Some(r#""{\"schema_version\":1}""#));
    std::fs::write(&c_src, source).expect("write C test source");

    compile_source(&cc, false, &include_dir, &c_src, &bin_path);

    let run = Command::new(&bin_path)
        .status()
        .expect("run compiled C ABI ASan test");
    assert!(run.success(), "C ABI ASan test binary failed");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn cordis_abi_header_compiles_strict_cpp17_with_null_perms_and_passes_asan() {
    let Some(cxx) = find_cpp_compiler() else {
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
    let bin_path = tmp_dir.join(if cfg!(windows) {
        "plugin_test_cpp.exe"
    } else {
        "plugin_test_cpp"
    });

    let mut source = common_test_source(None);
    source.push_str(
        r#"
/* Extra C++17 check: verify CORDIS_PLUGIN_DEFINE_NO_PERMS produces empty view */
static int verify_null_perms_at_link_time(void) {
    const cordis_abi_header_t* hdr = cordis_plugin_describe();
    assert(hdr->permissions_manifest_json.ptr == NULL);
    assert(hdr->permissions_manifest_json.len == 0u);
    return 0;
}
static int cordis_cpp_check_init = verify_null_perms_at_link_time();
"#,
    );
    std::fs::write(&cpp_src, source).expect("write C++ test source");

    compile_source(&cxx, true, &include_dir, &cpp_src, &bin_path);

    let run = Command::new(&bin_path)
        .status()
        .expect("run compiled C++17 ABI ASan test");
    assert!(run.success(), "C++17 ABI ASan test binary failed");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn cordis_abi_thin_waist_helpers_and_no_perms_macro_compile_and_run() {
    let Some(cc) = find_c_compiler() else {
        return;
    };
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("include");
    assert!(include_dir.join("cordis_abi.h").exists());

    let tmp_dir =
        std::env::temp_dir().join(format!("cordis_abi_thin_waist_test_{}", std::process::id()));
    std::fs::create_dir_all(&tmp_dir).expect("create temp dir");

    let c_src = tmp_dir.join("thin_waist_test.c");
    let bin_path = tmp_dir.join(if cfg!(windows) {
        "thin_waist_test.exe"
    } else {
        "thin_waist_test"
    });

    let source = r#"
#include "cordis_abi.h"
#include <assert.h>
#include <stdlib.h>
#include <string.h>

CORDIS_PLUGIN_DEFINE_NO_PERMS(
    "thin-waist-plugin",
    "0.2.0",
    CORDIS_CAP_RPC,
    0u,
    NULL,
    0u,
    NULL,
    0u
)

CORDIS_EXPORT void* cordis_alloc(size_t len) {
    return malloc(len == 0u ? 1u : len);
}

CORDIS_EXPORT void cordis_free(void* ptr, size_t len) {
    (void)len;
    free(ptr);
}

static int32_t mock_host_call(
    void* host_ctx,
    uint32_t op,
    const uint8_t* req_ptr,
    size_t req_len,
    uint8_t** out_ptr,
    size_t* out_len)
{
    int* calls = (int*)host_ctx;
    if (calls) {
        *calls += 1;
    }
    if (op == CORDIS_OP_PROVIDE_SERVICE) {
        if (!req_ptr || req_len == 0u) {
            return CORDIS_THIN_STATUS_INVALID_ARGUMENT;
        }
        return CORDIS_THIN_STATUS_OK;
    }
    if (op == CORDIS_OP_CALL_SERVICE) {
        uint8_t* buf = (uint8_t*)cordis_alloc(req_len);
        if (!buf) {
            return CORDIS_THIN_STATUS_INTERNAL_ERROR;
        }
        memcpy(buf, req_ptr, req_len);
        *out_ptr = buf;
        *out_len = req_len;
        return CORDIS_THIN_STATUS_OK;
    }
    return CORDIS_THIN_STATUS_UNAVAILABLE;
}

CORDIS_EXPORT int32_t cordis_plugin_entry(
    void* host_ctx,
    const uint8_t* cfg_ptr,
    size_t cfg_len)
{
    (void)cfg_ptr;
    (void)cfg_len;
    if (!host_ctx) {
        return CORDIS_THIN_STATUS_INVALID_ARGUMENT;
    }
    cordis_thin_host_ctx_t* thin = (cordis_thin_host_ctx_t*)host_ctx;
    cordis_bytes_view_t svc = CORDIS_STR("demo.echo");
    uint8_t* out_ptr = NULL;
    size_t out_len = 0u;
    return thin->host_call(
        thin->user_data,
        CORDIS_OP_PROVIDE_SERVICE,
        svc.ptr,
        svc.len,
        &out_ptr,
        &out_len);
}

CORDIS_EXPORT int32_t cordis_service_dispatch(
    const uint8_t* svc_ptr,
    size_t svc_len,
    uint8_t codec,
    const uint8_t* req_ptr,
    size_t req_len,
    uint8_t** out_ptr,
    size_t* out_len)
{
    if (!svc_ptr || svc_len == 0u || !out_ptr || !out_len) {
        return CORDIS_THIN_STATUS_INVALID_ARGUMENT;
    }
    if (codec != CORDIS_CODEC_JSON && codec != CORDIS_CODEC_CBOR) {
        return CORDIS_THIN_STATUS_CODEC_UNSUPPORTED;
    }
    uint8_t* copy = (uint8_t*)cordis_alloc(req_len);
    if (!copy) {
        return CORDIS_THIN_STATUS_INTERNAL_ERROR;
    }
    if (req_len > 0u) {
        memcpy(copy, req_ptr, req_len);
    }
    *out_ptr = copy;
    *out_len = req_len;
    return CORDIS_THIN_STATUS_OK;
}

int main(void) {
    /* Verify CORDIS_PLUGIN_DEFINE_NO_PERMS produces an empty permissions view */
    const cordis_abi_header_t* hdr = cordis_plugin_describe();
    assert(hdr->plugin_id.len == 17u);
    assert(hdr->permissions_manifest_json.ptr == NULL);
    assert(hdr->permissions_manifest_json.len == 0u);

    /* Verify thin-waist opcodes & signed status constants */
    assert(CORDIS_OP_PROVIDE_SERVICE == 1u);
    assert(CORDIS_OP_CONTAINER_DIR == 11u);
    assert(CORDIS_THIN_STATUS_OK == 0);
    assert(CORDIS_THIN_STATUS_INVALID_ARGUMENT == -1);
    assert(CORDIS_THIN_STATUS_UNAVAILABLE == -2);
    assert(CORDIS_THIN_STATUS_CODEC_UNSUPPORTED == -3);
    assert(CORDIS_THIN_STATUS_INTERNAL_ERROR == -4);

    int host_calls = 0;
    cordis_thin_host_ctx_t thin_ctx;
    thin_ctx.host_call = mock_host_call;
    thin_ctx.user_data = &host_calls;

    assert(cordis_plugin_entry(NULL, NULL, 0u) == CORDIS_THIN_STATUS_INVALID_ARGUMENT);
    assert(cordis_plugin_entry(&thin_ctx, NULL, 0u) == CORDIS_THIN_STATUS_OK);
    assert(host_calls == 1);

    /* Round-trip host_call + cordis_service_dispatch + cordis_free under ASan */
    cordis_bytes_view_t req = CORDIS_STR("{\"ping\":1}");
    uint8_t* out_ptr = NULL;
    size_t out_len = 0u;
    assert(thin_ctx.host_call(
        thin_ctx.user_data,
        CORDIS_OP_CALL_SERVICE,
        req.ptr,
        req.len,
        &out_ptr,
        &out_len) == CORDIS_THIN_STATUS_OK);
    assert(out_len == req.len && memcmp(out_ptr, req.ptr, req.len) == 0);
    cordis_free(out_ptr, out_len);

    out_ptr = NULL;
    out_len = 0u;
    cordis_bytes_view_t svc = CORDIS_STR("demo.echo");
    assert(cordis_service_dispatch(
        svc.ptr, svc.len, 99u, req.ptr, req.len, &out_ptr, &out_len)
        == CORDIS_THIN_STATUS_CODEC_UNSUPPORTED);
    assert(cordis_service_dispatch(
        svc.ptr, svc.len, CORDIS_CODEC_JSON, req.ptr, req.len, &out_ptr, &out_len)
        == CORDIS_THIN_STATUS_OK);
    assert(out_len == req.len && memcmp(out_ptr, req.ptr, req.len) == 0);
    cordis_free(out_ptr, out_len);

    return 0;
}
"#;
    std::fs::write(&c_src, source).expect("write thin-waist C test source");

    compile_source(&cc, false, &include_dir, &c_src, &bin_path);

    let run = Command::new(&bin_path)
        .status()
        .expect("run compiled thin-waist C ABI test");
    assert!(run.success(), "thin-waist C ABI test binary failed");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
