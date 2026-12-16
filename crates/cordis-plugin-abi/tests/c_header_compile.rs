//! Compile-and-run C11 & C++17 + ASan/LSan verification for the thin-waist
//! `cordis_abi.h` header.

use std::path::Path;
use std::process::Command;

const THIN_WAIST_TEST_SOURCE: &str = r#"
#include "cordis_abi.h"
/* Verify double-include guard works cleanly */
#include "cordis_abi.h"
#include <assert.h>
#include <stdlib.h>
#include <string.h>

CORDIS_EXPORT void* cordis_alloc(size_t len) {
    return malloc(len == 0u ? 1u : len);
}

CORDIS_EXPORT void cordis_free(void* ptr, size_t len) {
    (void)len;
    free(ptr);
}

static cordis_status_t try_helper(cordis_status_t first, cordis_status_t second) {
    CORDIS_TRY(first);
    CORDIS_TRY(second);
    return CORDIS_STATUS_OK;
}

static cordis_status_t mock_host_call(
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
            return CORDIS_STATUS_INVALID_ARG;
        }
        return CORDIS_STATUS_OK;
    }
    if (op == CORDIS_OP_CALL_SERVICE) {
        uint8_t* buf = (uint8_t*)cordis_alloc(req_len);
        if (!buf) {
            return CORDIS_STATUS_INTERNAL;
        }
        if (req_len > 0u) {
            memcpy(buf, req_ptr, req_len);
        }
        *out_ptr = buf;
        *out_len = req_len;
        return CORDIS_STATUS_OK;
    }
    return CORDIS_STATUS_NOT_FOUND;
}

CORDIS_EXPORT cordis_status_t cordis_plugin_entry(
    void* host_ctx,
    const uint8_t* cfg_ptr,
    size_t cfg_len)
{
    (void)cfg_ptr;
    (void)cfg_len;
    if (!host_ctx) {
        return CORDIS_STATUS_INVALID_ARG;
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

CORDIS_EXPORT cordis_status_t cordis_service_dispatch(
    const uint8_t* svc_ptr,
    size_t svc_len,
    uint8_t codec,
    const uint8_t* req_ptr,
    size_t req_len,
    uint8_t** out_ptr,
    size_t* out_len)
{
    if (!svc_ptr || svc_len == 0u || !out_ptr || !out_len) {
        return CORDIS_STATUS_INVALID_ARG;
    }
    if (codec != CORDIS_CODEC_JSON && codec != CORDIS_CODEC_CBOR) {
        return CORDIS_STATUS_CODEC_UNSUPPORTED;
    }
    uint8_t* copy = (uint8_t*)cordis_alloc(req_len);
    if (!copy) {
        return CORDIS_STATUS_INTERNAL;
    }
    if (req_len > 0u) {
        memcpy(copy, req_ptr, req_len);
    }
    *out_ptr = copy;
    *out_len = req_len;
    return CORDIS_STATUS_OK;
}

int main(void) {
    /* Verify ABI version, opcodes, codecs, and 1-to-1 AbiStatusCode values */
    assert(CORDIS_ABI_MAJOR == 1u);
    assert(CORDIS_ABI_MINOR == 0u);
    assert(CORDIS_OP_PROVIDE_SERVICE == 1u);
    assert(CORDIS_OP_CONTAINER_DIR == 11u);
    assert(CORDIS_STATUS_OK == 0u);
    assert(CORDIS_STATUS_INVALID_ARG == 1u);
    assert(CORDIS_STATUS_NOT_FOUND == 2u);
    assert(CORDIS_STATUS_PERMISSION_DENIED == 3u);
    assert(CORDIS_STATUS_UNAVAILABLE == 11u);
    assert(CORDIS_STATUS_CODEC_UNSUPPORTED == 12u);
    assert(CORDIS_STATUS_POLLED_AFTER_COMPLETION == 13u);
    assert(CORDIS_STATUS_CODEC_CHANGED == 14u);
    assert(CORDIS_CODEC_JSON == 1u);
    assert(CORDIS_CODEC_CBOR == 2u);
    assert(CORDIS_CODEC_RKYV == 4u);
    assert(CORDIS_CODEC_POSTCARD == 8u);

    /* Verify CORDIS_TRY propagation */
    assert(try_helper(CORDIS_STATUS_OK, CORDIS_STATUS_OK) == CORDIS_STATUS_OK);
    assert(try_helper(CORDIS_STATUS_PERMISSION_DENIED, CORDIS_STATUS_OK)
        == CORDIS_STATUS_PERMISSION_DENIED);
    assert(try_helper(CORDIS_STATUS_OK, CORDIS_STATUS_TIMEOUT) == CORDIS_STATUS_TIMEOUT);

    int host_calls = 0;
    cordis_thin_host_ctx_t thin_ctx;
    thin_ctx.host_call = mock_host_call;
    thin_ctx.user_data = &host_calls;

    assert(cordis_plugin_entry(NULL, NULL, 0u) == CORDIS_STATUS_INVALID_ARG);
    assert(cordis_plugin_entry(&thin_ctx, NULL, 0u) == CORDIS_STATUS_OK);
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
        &out_len) == CORDIS_STATUS_OK);
    assert(out_len == req.len && memcmp(out_ptr, req.ptr, req.len) == 0);
    cordis_free(out_ptr, out_len);

    out_ptr = NULL;
    out_len = 0u;
    cordis_bytes_view_t svc = CORDIS_STR("demo.echo");
    assert(cordis_service_dispatch(
        svc.ptr, svc.len, 99u, req.ptr, req.len, &out_ptr, &out_len)
        == CORDIS_STATUS_CODEC_UNSUPPORTED);
    assert(cordis_service_dispatch(
        svc.ptr, svc.len, CORDIS_CODEC_JSON, req.ptr, req.len, &out_ptr, &out_len)
        == CORDIS_STATUS_OK);
    assert(out_len == req.len && memcmp(out_ptr, req.ptr, req.len) == 0);
    cordis_free(out_ptr, out_len);

    return 0;
}
"#;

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

    std::fs::write(&c_src, THIN_WAIST_TEST_SOURCE).expect("write C test source");
    compile_source(&cc, false, &include_dir, &c_src, &bin_path);

    let run = Command::new(&bin_path)
        .status()
        .expect("run compiled C ABI ASan test");
    assert!(run.success(), "C ABI ASan test binary failed");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}

#[test]
fn cordis_abi_header_compiles_strict_cpp17_and_passes_asan() {
    let Some(cxx) = find_cpp_compiler() else {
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

    std::fs::write(&cpp_src, THIN_WAIST_TEST_SOURCE).expect("write C++ test source");
    compile_source(&cxx, true, &include_dir, &cpp_src, &bin_path);

    let run = Command::new(&bin_path)
        .status()
        .expect("run compiled C++17 ABI ASan test");
    assert!(run.success(), "C++17 ABI ASan test binary failed");

    let _ = std::fs::remove_dir_all(&tmp_dir);
}
