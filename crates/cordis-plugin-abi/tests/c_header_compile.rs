//! Compile-and-run C11 & C++17 + ASan/LSan verification and exhaustive
//! `HeaderConstantParityCase` 1:1 parity table for `include/cordis_abi.h`.

use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

use cordis_plugin_abi::c_abi_v1;
use cordis_plugin_abi::v1::{ABI_MAJOR, ABI_MINOR};

// =============================================================================
// 1. Runner & Rig
// =============================================================================

struct HeaderConstantParityCase {
    c_macro: &'static str,
    expected_u64: u64,
}

const HEADER_CONSTANT_PARITY_CASES: &[HeaderConstantParityCase] = &[
    // ABI version
    HeaderConstantParityCase {
        c_macro: "CORDIS_ABI_MAJOR",
        expected_u64: ABI_MAJOR as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_ABI_MINOR",
        expected_u64: ABI_MINOR as u64,
    },
    // All 11 opcodes
    HeaderConstantParityCase {
        c_macro: "CORDIS_OP_PROVIDE_SERVICE",
        expected_u64: c_abi_v1::OP_PROVIDE_SERVICE as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_OP_CALL_SERVICE",
        expected_u64: c_abi_v1::OP_CALL_SERVICE as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_OP_EMIT_EVENT",
        expected_u64: c_abi_v1::OP_EMIT_EVENT as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_OP_ON_EVENT",
        expected_u64: c_abi_v1::OP_ON_EVENT as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_OP_LOG",
        expected_u64: c_abi_v1::OP_LOG as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_OP_STREAM_OPEN",
        expected_u64: c_abi_v1::OP_STREAM_OPEN as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_OP_STREAM_SEND",
        expected_u64: c_abi_v1::OP_STREAM_SEND as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_OP_STREAM_RECV",
        expected_u64: c_abi_v1::OP_STREAM_RECV as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_OP_STREAM_CLOSE",
        expected_u64: c_abi_v1::OP_STREAM_CLOSE as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_OP_CALLER_HAS_PERMISSION",
        expected_u64: c_abi_v1::OP_CALLER_HAS_PERMISSION as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_OP_CONTAINER_DIR",
        expected_u64: c_abi_v1::OP_CONTAINER_DIR as u64,
    },
    // All 15 canonical status codes (0..=14)
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_OK",
        expected_u64: c_abi_v1::STATUS_OK as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_INVALID_ARG",
        expected_u64: c_abi_v1::STATUS_INVALID_ARG as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_NOT_FOUND",
        expected_u64: c_abi_v1::STATUS_NOT_FOUND as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_PERMISSION_DENIED",
        expected_u64: c_abi_v1::STATUS_PERMISSION_DENIED as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_TIMEOUT",
        expected_u64: c_abi_v1::STATUS_TIMEOUT as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_CANCELLED",
        expected_u64: c_abi_v1::STATUS_CANCELLED as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_BACKPRESSURE_FULL",
        expected_u64: c_abi_v1::STATUS_BACKPRESSURE_FULL as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_QUOTA_EXCEEDED",
        expected_u64: c_abi_v1::STATUS_QUOTA_EXCEEDED as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_DRAINING",
        expected_u64: c_abi_v1::STATUS_DRAINING as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_INTERNAL",
        expected_u64: c_abi_v1::STATUS_INTERNAL as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_ABI_MISMATCH",
        expected_u64: c_abi_v1::STATUS_ABI_MISMATCH as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_UNAVAILABLE",
        expected_u64: c_abi_v1::STATUS_UNAVAILABLE as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_CODEC_UNSUPPORTED",
        expected_u64: c_abi_v1::STATUS_CODEC_UNSUPPORTED as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_POLLED_AFTER_COMPLETION",
        expected_u64: c_abi_v1::STATUS_POLLED_AFTER_COMPLETION as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_STATUS_CODEC_CHANGED",
        expected_u64: c_abi_v1::STATUS_CODEC_CHANGED as u64,
    },
    // All 4 codecs + polyglot mask
    HeaderConstantParityCase {
        c_macro: "CORDIS_CODEC_JSON",
        expected_u64: c_abi_v1::CODEC_JSON as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_CODEC_CBOR",
        expected_u64: c_abi_v1::CODEC_CBOR as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_CODEC_RKYV",
        expected_u64: c_abi_v1::CODEC_RKYV as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_CODEC_POSTCARD",
        expected_u64: c_abi_v1::CODEC_POSTCARD as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_CODEC_MASK_POLYGLOT",
        expected_u64: c_abi_v1::CODEC_MASK_POLYGLOT as u64,
    },
    // All 3 container directory kinds
    HeaderConstantParityCase {
        c_macro: "CORDIS_CONTAINER_DATA",
        expected_u64: c_abi_v1::CONTAINER_DATA as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_CONTAINER_CACHE",
        expected_u64: c_abi_v1::CONTAINER_CACHE as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_CONTAINER_TMP",
        expected_u64: c_abi_v1::CONTAINER_TMP as u64,
    },
    // All 5 log levels
    HeaderConstantParityCase {
        c_macro: "CORDIS_LOG_ERROR",
        expected_u64: c_abi_v1::LOG_ERROR as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_LOG_WARN",
        expected_u64: c_abi_v1::LOG_WARN as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_LOG_INFO",
        expected_u64: c_abi_v1::LOG_INFO as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_LOG_DEBUG",
        expected_u64: c_abi_v1::LOG_DEBUG as u64,
    },
    HeaderConstantParityCase {
        c_macro: "CORDIS_LOG_TRACE",
        expected_u64: c_abi_v1::LOG_TRACE as u64,
    },
];

fn build_thin_waist_test_source() -> String {
    let mut parity_assertions = String::new();
    for case in HEADER_CONSTANT_PARITY_CASES {
        writeln!(
            &mut parity_assertions,
            "    assert((uint64_t)({macro_name}) == UINT64_C({val}));",
            macro_name = case.c_macro,
            val = case.expected_u64,
        )
        .expect("format C assertion");
    }

    format!(
        r#"
#include "cordis_abi.h"
/* Verify double-include guard works cleanly */
#include "cordis_abi.h"
#include <assert.h>
#include <stdlib.h>
#include <string.h>


CORDIS_EXPORT void* cordis_alloc(size_t len) {{
    return malloc(len == 0u ? 1u : len);
}}

CORDIS_EXPORT void cordis_free(void* ptr, size_t len) {{
    (void)len;
    free(ptr);
}}

static cordis_status_t try_helper(cordis_status_t first, cordis_status_t second) {{
    CORDIS_TRY(first);
    CORDIS_TRY(second);
    return CORDIS_STATUS_OK;
}}

static cordis_status_t mock_host_call(
    void* host_ctx,
    uint32_t op,
    const uint8_t* req_ptr,
    size_t req_len,
    uint8_t** out_ptr,
    size_t* out_len)
{{
    int* calls = (int*)host_ctx;
    if (calls) {{
        *calls += 1;
    }}
    if (op == CORDIS_OP_PROVIDE_SERVICE) {{
        if (!req_ptr || req_len == 0u) {{
            return CORDIS_STATUS_INVALID_ARG;
        }}
        return CORDIS_STATUS_OK;
    }}
    if (op == CORDIS_OP_CALL_SERVICE) {{
        uint8_t* buf = (uint8_t*)cordis_alloc(req_len);
        if (!buf) {{
            return CORDIS_STATUS_UNAVAILABLE;
        }}
        if (req_len > 0u) {{
            memcpy(buf, req_ptr, req_len);
        }}
        *out_ptr = buf;
        *out_len = req_len;
        return CORDIS_STATUS_OK;
    }}
    return CORDIS_STATUS_NOT_FOUND;
}}

CORDIS_EXPORT cordis_status_t cordis_plugin_entry(
    void* host_ctx,
    const uint8_t* cfg_ptr,
    size_t cfg_len)
{{
    (void)cfg_ptr;
    (void)cfg_len;
    if (!host_ctx) {{
        return CORDIS_STATUS_INVALID_ARG;
    }}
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
}}

CORDIS_EXPORT cordis_status_t cordis_service_dispatch(
    const uint8_t* svc_ptr,
    size_t svc_len,
    uint8_t codec,
    const uint8_t* req_ptr,
    size_t req_len,
    uint8_t** out_ptr,
    size_t* out_len)
{{
    if (!svc_ptr || svc_len == 0u || !out_ptr || !out_len) {{
        return CORDIS_STATUS_INVALID_ARG;
    }}
    if (codec != CORDIS_CODEC_JSON && codec != CORDIS_CODEC_CBOR) {{
        return CORDIS_STATUS_CODEC_UNSUPPORTED;
    }}
    uint8_t* copy = (uint8_t*)cordis_alloc(req_len);
    if (!copy) {{
        return CORDIS_STATUS_UNAVAILABLE;
    }}
    if (req_len > 0u) {{
        memcpy(copy, req_ptr, req_len);
    }}
    *out_ptr = copy;
    *out_len = req_len;
    return CORDIS_STATUS_OK;
}}

int main(void) {{
{parity_assertions}

    /* Verify CORDIS_EMPTY_VIEW and CORDIS_TRY propagation */
    cordis_bytes_view_t empty_view = CORDIS_EMPTY_VIEW;
    assert(empty_view.ptr == NULL && empty_view.len == 0u);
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
    cordis_bytes_view_t req = CORDIS_STR("{{\"ping\":1}}");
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
        svc.ptr, svc.len, CORDIS_CODEC_JSON, req.ptr, req.len, NULL, &out_len)
        == CORDIS_STATUS_INVALID_ARG);
    assert(cordis_service_dispatch(
        svc.ptr, svc.len, 99u, req.ptr, req.len, &out_ptr, &out_len)
        == CORDIS_STATUS_CODEC_UNSUPPORTED);
    assert(cordis_service_dispatch(
        svc.ptr, svc.len, CORDIS_CODEC_JSON, req.ptr, req.len, &out_ptr, &out_len)
        == CORDIS_STATUS_OK);
    assert(out_len == req.len && memcmp(out_ptr, req.ptr, req.len) == 0);
    cordis_free(out_ptr, out_len);

    return 0;
}}
"#
    )
}

struct ResolvedCompiler {
    program: String,
    envs: Vec<(std::ffi::OsString, std::ffi::OsString)>,
}

struct TempDirGuard(std::path::PathBuf);

impl TempDirGuard {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("{name}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(all(windows, target_env = "msvc"))]
fn find_msvc_cl_tool() -> Option<ResolvedCompiler> {
    let target = if cfg!(target_arch = "aarch64") {
        "aarch64-pc-windows-msvc"
    } else if cfg!(target_arch = "x86") {
        "i686-pc-windows-msvc"
    } else {
        "x86_64-pc-windows-msvc"
    };
    if let Some(tool) = cc::windows_registry::find_tool(target, "cl.exe") {
        return Some(ResolvedCompiler {
            program: tool.path().to_string_lossy().into_owned(),
            envs: tool.env().to_vec(),
        });
    }
    if Command::new("cl.exe").output().is_ok() {
        return Some(ResolvedCompiler {
            program: "cl.exe".to_owned(),
            envs: Vec::new(),
        });
    }
    None
}

fn find_c_compiler() -> Option<ResolvedCompiler> {
    if let Ok(cc) = std::env::var("CC") {
        let cc = cc.trim();
        if !cc.is_empty() {
            return Some(ResolvedCompiler {
                program: cc.to_owned(),
                envs: Vec::new(),
            });
        }
    }
    #[cfg(all(windows, target_env = "msvc"))]
    {
        return find_msvc_cl_tool();
    }
    #[cfg(not(all(windows, target_env = "msvc")))]
    {
        for candidate in ["clang", "cc", "gcc"] {
            if Command::new(candidate).arg("--version").output().is_ok() {
                return Some(ResolvedCompiler {
                    program: candidate.to_owned(),
                    envs: Vec::new(),
                });
            }
        }
        None
    }
}

fn find_cpp_compiler() -> Option<ResolvedCompiler> {
    if let Ok(cxx) = std::env::var("CXX") {
        let cxx = cxx.trim();
        if !cxx.is_empty() {
            return Some(ResolvedCompiler {
                program: cxx.to_owned(),
                envs: Vec::new(),
            });
        }
    }
    #[cfg(all(windows, target_env = "msvc"))]
    {
        return find_msvc_cl_tool();
    }
    #[cfg(not(all(windows, target_env = "msvc")))]
    {
        for candidate in ["clang++", "g++", "c++"] {
            if Command::new(candidate).arg("--version").output().is_ok() {
                return Some(ResolvedCompiler {
                    program: candidate.to_owned(),
                    envs: Vec::new(),
                });
            }
        }
        None
    }
}

fn is_msvc_cl_compiler(compiler: &str) -> bool {
    let bin = compiler.rsplit(['/', '\\']).next().unwrap_or(compiler);
    matches!(
        bin.to_ascii_lowercase().as_str(),
        "cl" | "cl.exe" | "clang-cl" | "clang-cl.exe"
    )
}

fn compiler_supports_sanitizer(
    compiler: &ResolvedCompiler,
    is_cpp: bool,
    flag: &str,
    scratch: &Path,
) -> bool {
    let probe_src = scratch.join(if is_cpp {
        "asan_probe.cpp"
    } else {
        "asan_probe.c"
    });
    let probe_bin = scratch.join("asan_probe_bin");
    if std::fs::write(&probe_src, "int main(void) { return 0; }\n").is_err() {
        return false;
    }
    let mut cmd = Command::new(&compiler.program);
    for (k, v) in &compiler.envs {
        cmd.env(k, v);
    }
    let ok = cmd
        .arg(flag)
        .arg(&probe_src)
        .arg("-o")
        .arg(&probe_bin)
        .output()
        .is_ok_and(|o| o.status.success());
    let _ = std::fs::remove_file(&probe_src);
    let _ = std::fs::remove_file(&probe_bin);
    ok
}

fn compile_source(
    compiler: &ResolvedCompiler,
    is_cpp: bool,
    include_dir: &Path,
    src_path: &Path,
    bin_path: &Path,
) {
    let mut cmd = Command::new(&compiler.program);
    for (k, v) in &compiler.envs {
        cmd.env(k, v);
    }
    if is_msvc_cl_compiler(&compiler.program) {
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
        if let Some(scratch) = bin_path.parent() {
            if cfg!(target_os = "linux")
                && compiler_supports_sanitizer(compiler, is_cpp, "-fsanitize=address,leak", scratch)
            {
                cmd.arg("-fsanitize=address,leak");
            } else if (cfg!(target_os = "linux") || cfg!(target_os = "macos"))
                && compiler_supports_sanitizer(compiler, is_cpp, "-fsanitize=address", scratch)
            {
                cmd.arg("-fsanitize=address");
            }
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
        "{} failed to compile {} (status: {})\nstdout:\n{}\nstderr:\n{}",
        compiler.program,
        src_path.display(),
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn cordis_abi_header_compiles_strict_c11_parity_table_and_passes_runtime_checks() {
    let Some(cc) = find_c_compiler() else {
        return;
    };
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("include");
    assert!(include_dir.join("cordis_abi.h").exists());

    let tmp_dir = TempDirGuard::new("cordis_abi_c11_test");
    let c_src = tmp_dir.path().join("plugin_test.c");
    let bin_path = tmp_dir.path().join(if cfg!(windows) {
        "plugin_test.exe"
    } else {
        "plugin_test"
    });

    std::fs::write(&c_src, build_thin_waist_test_source()).expect("write C test source");
    compile_source(&cc, false, &include_dir, &c_src, &bin_path);

    let run = Command::new(&bin_path)
        .status()
        .expect("run compiled C ABI test");
    assert!(run.success(), "C ABI test binary failed");
}

#[test]
fn cordis_abi_header_compiles_strict_cpp17_parity_table_and_passes_runtime_checks() {
    let Some(cxx) = find_cpp_compiler() else {
        return;
    };
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let include_dir = manifest_dir.join("include");
    assert!(include_dir.join("cordis_abi.h").exists());

    let tmp_dir = TempDirGuard::new("cordis_abi_cpp17_test");
    let cpp_src = tmp_dir.path().join("plugin_test.cpp");
    let bin_path = tmp_dir.path().join(if cfg!(windows) {
        "plugin_test_cpp.exe"
    } else {
        "plugin_test_cpp"
    });

    std::fs::write(&cpp_src, build_thin_waist_test_source()).expect("write C++ test source");
    compile_source(&cxx, true, &include_dir, &cpp_src, &bin_path);

    let run = Command::new(&bin_path)
        .status()
        .expect("run compiled C++17 ABI test");
    assert!(run.success(), "C++17 ABI test binary failed");
}
