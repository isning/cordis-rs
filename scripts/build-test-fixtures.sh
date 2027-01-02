#!/usr/bin/env bash
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

resolve_profile_subdir() {
    case "${CC:-}${CFLAGS:-}${RUSTFLAGS:-}" in
        *sanitize=address*|*sanitizer=address*|*asan*) echo "asan" ;;
        *) echo "default" ;;
    esac
}

TARGET_BASE="${CARGO_TARGET_DIR:-${REPO_ROOT}/target}"
OUT_DIR="${CORDIS_FIXTURE_DIR:-${TARGET_BASE}/test-fixtures/$(resolve_profile_subdir)}"

if [[ "${1:-}" == "--print-dir" ]]; then
    printf '%s\n' "${OUT_DIR}"
    exit 0
fi

mkdir -p "${OUT_DIR}"

UNAME_S="$(uname -s 2>/dev/null || echo Linux)"
IS_WINDOWS=0
IS_DARWIN=0
case "${UNAME_S}" in
    Darwin)
        IS_DARWIN=1
        DLL_PREFIX="lib"
        DLL_SUFFIX=".dylib"
        ;;
    MINGW*|MSYS*|CYGWIN*|Windows_NT)
        IS_WINDOWS=1
        DLL_PREFIX=""
        DLL_SUFFIX=".dll"
        ;;
    *)
        DLL_PREFIX="lib"
        DLL_SUFFIX=".so"
        ;;
esac

# 1. Build the 4 Rust cdylib fixtures once into a shared target directory.
RUST_FIXTURE_TARGET="${CORDIS_FIXTURE_CARGO_TARGET_DIR:-${OUT_DIR}/.rust-target}"
RUST_FIXTURES=(
    "stabby-lifecycle-fixture:stabby_lifecycle_fixture"
    "stabby-provider-fixture:stabby_provider_fixture"
    "stabby-consumer-fixture:stabby_consumer_fixture"
    "c-abi-rss-fixture:c_abi_rss_fixture"
)

NEED_CARGO=0
for entry in "${RUST_FIXTURES[@]}"; do
    stem="${entry##*:}"
    dst="${OUT_DIR}/${DLL_PREFIX}${stem}${DLL_SUFFIX}"
    if [[ ! -f "${dst}" ]]; then
        NEED_CARGO=1
        break
    fi
done

if [[ "${NEED_CARGO}" -eq 1 ]]; then
    CARGO_BIN="${CARGO:-cargo}"
    for entry in "${RUST_FIXTURES[@]}"; do
        dir_name="${entry%%:*}"
        stem="${entry##*:}"
        manifest="${REPO_ROOT}/crates/cordis-backend-native/fixtures/${dir_name}/Cargo.toml"
        dst="${OUT_DIR}/${DLL_PREFIX}${stem}${DLL_SUFFIX}"
        if [[ ! -f "${dst}" ]]; then
            fixture_dir="$(dirname "${manifest}")"
            lock_args=()
            if [[ "${CORDIS_CI_OFFLINE:-0}" == "1" ]]; then
                lock_args+=("--offline")
            fi
            cleanup_lock=0
            if [[ ! -f "${fixture_dir}/Cargo.lock" && -f "${REPO_ROOT}/Cargo.lock" ]]; then
                cp -f "${REPO_ROOT}/Cargo.lock" "${fixture_dir}/Cargo.lock"
                cleanup_lock=1
            fi
            build_rc=0
            "${CARGO_BIN}" build ${lock_args[@]+"${lock_args[@]}"} \
                --manifest-path "${manifest}" \
                --target-dir "${RUST_FIXTURE_TARGET}" || build_rc=$?
            if [[ "${cleanup_lock}" -eq 1 ]]; then
                rm -f "${fixture_dir}/Cargo.lock"
            fi
            if [[ "${build_rc}" -ne 0 ]]; then
                exit "${build_rc}"
            fi
            src="${RUST_FIXTURE_TARGET}/debug/${DLL_PREFIX}${stem}${DLL_SUFFIX}"
            cp -f "${src}" "${dst}"
        fi
    done
fi

# 2. Compile canonical C shared-library fixtures.
CC_BIN="${CC:-cc}"
CC_BASE="$(basename "${CC_BIN}" | tr '[:upper:]' '[:lower:]')"
IS_MSVC=0
case "${CC_BASE}" in
    cl|cl.exe|clang-cl|clang-cl.exe) IS_MSVC=1 ;;
esac

C_FIXTURES=(
    "tls_clean"
    "c_abi_plugin_modes"
    "cordis_c_abi_valid"
    "cordis_c_abi_empty"
    "cordis_c_abi_opcode_probe"
    "cordis_c_abi_drain"
    "c_abi_conformance"
    "no_canary"
    "minimal_c_abi_noop"
    "live_so_v1"
    "live_so_v2"
    "live_so_v3"
    "matrix_c_echo"
)
# ELF / Mach-O TLS destructor symbol audit fixtures use POSIX pthreads and
# unresolved undefined symbol references unsupported by Windows PE/COFF DLLs.
if [[ "${IS_WINDOWS}" -eq 0 && "${IS_MSVC}" -eq 0 ]]; then
    C_FIXTURES+=("tls_dirty_pthread" "tls_dirty_rust")
fi

for stem in "${C_FIXTURES[@]}"; do
    c_src="${REPO_ROOT}/tests/fixtures/c/${stem}.c"
    dst="${OUT_DIR}/${DLL_PREFIX}${stem}${DLL_SUFFIX}"
    if [[ -f "${dst}" && "${dst}" -nt "${c_src}" ]]; then
        continue
    fi
    tmp_dst="${dst}.tmp.$$"
    if [[ "${IS_MSVC}" -eq 1 ]]; then
        tmp_obj="${OUT_DIR}/${stem}.obj.$$"
        # shellcheck disable=SC2086
        "${CC_BIN}" ${CFLAGS:-} /nologo /LD /O2 "/Fo:${tmp_obj}" "/Fe:${tmp_dst}" "${c_src}"
        rm -f "${tmp_obj}"
    else
        PIC_FLAG=()
        if [[ "${IS_WINDOWS}" -eq 0 ]]; then
            PIC_FLAG=("-fPIC")
        fi
        EXTRA_FLAGS=()
        if [[ "${stem}" == "tls_dirty_pthread" ]]; then
            EXTRA_FLAGS+=("-pthread")
        fi
        if [[ "${stem}" == "tls_dirty_rust" && "${IS_DARWIN}" -eq 1 ]]; then
            EXTRA_FLAGS+=("-Wl,-undefined,dynamic_lookup")
        fi
        # shellcheck disable=SC2086
        "${CC_BIN}" ${CFLAGS:-} -shared ${PIC_FLAG[@]+"${PIC_FLAG[@]}"} ${EXTRA_FLAGS[@]+"${EXTRA_FLAGS[@]}"} -O2 -o "${tmp_dst}" "${c_src}"
    fi
    mv -f "${tmp_dst}" "${dst}"
done

printf '%s\n' "${OUT_DIR}"
