# Embedded Bun DSH Host

The Cargo feature `bun-catalog` selects Bun for the foreground
`cordis-rs-dsh-host` binary on Linux when built with `--no-default-features`.
When both backend features are enabled, the foreground binary selects Deno/V8,
which owns its Node-API symbols. `dsh-host` enables the Deno/V8 foreground
directly. Both foregrounds use the installed official DSH checkout. Rust Core
owns the LoadPlan, plugin generations, and lifecycle. The Bun control VM and
its plugin Worker run in the Host process. Build with default features
disabled to exclude the Deno/V8 dependencies and verifier entry points.
The default `v8` feature supports the V8 verifier and the Node Host.

## Build the engine

Use a separate Bun checkout at `38afee6c84fcf48c0edb2466aa4b27d287a59c30`
(`bun-v1.4.4`). The patch enables a PIC build and adds the native control ABI.
It applies to that exact commit with zero lines of context.

```sh
git -C "$bun_source" apply --check --unidiff-zero "$cordis_source/scripts/bun-1.4.4-embedded.patch"
git -C "$bun_source" apply --unidiff-zero "$cordis_source/scripts/bun-1.4.4-embedded.patch"
cd "$bun_source"
bun scripts/build.ts --profile=release --lto=off --target=bun-profile -j8
python3 -B "$cordis_source/scripts/link-embedded-bun.py" \
  "$bun_source/build/release" "$ninja" "$bun_lib_dir/libbun-cordis-wake.so"
```

Run these commands with Bun's build toolchain and an absolute path to the
Ninja executable used for that build. The verified Linux x86-64 build used
Rust nightly 2026-09-15 with `rust-src` and `llvm-tools`, Clang/LLD 23, and
glibc 2.44. Build the Rust Host against a compatible libc. The shared library
exports the control ABI and Bun's Node-API symbols so native addons bind to
the selected runtime.

## Build the Host

```sh
cd "$cordis_source"
cargo build --locked --release -p cordis-js-exact-prototype \
  --features dsh-host --bin cordis-rs-dsh-host
CORDIS_BUN_EMBED_LIB_DIR="$bun_lib_dir" cargo build --locked --release \
  -p cordis-js-exact-prototype --no-default-features --features bun-catalog --bin cordis-rs-dsh-host
```

Use distinct target directories when retaining both binaries. At launch,
make the Bun shared library available to the ELF loader and set
`CORDIS_T067_DSH_ROOT` to the prepared official DSH checkout. For a relocated
binary, place the Worker modules in `bun-host/` and the shared library in
`lib/` beside the executable. Supply the staged profile mount via
`CORDIS_DSH_PROFILE_MOUNT`.

```sh
src="$cordis_source/crates/cordis-js-exact-prototype"
mkdir -p "$stage/bun-host" "$stage/profile-mount" "$stage/lib"
cp "$bun_lib_dir/libbun-cordis-wake.so" "$stage/lib/"
cp "$src"/src/bun_*.mjs "$src/src/bridge_bun.mjs" "$src/src/dsh_package_service.mjs" "$src/src/host.js" "$stage/bun-host/"
cp "$src/fixtures/scenarios/t072-profile-mount/"{index.js,package.json} "$stage/profile-mount/"
export CORDIS_DSH_PROFILE_MOUNT="$stage/profile-mount"
```

The Host verifies the default Worker modules and profile mount against the
compiled bytes before initializing the profile. `CORDIS_BUN_HOST_MODULES` can select an alternate Worker module directory.
Every module in that directory must match the compiled bytes.
The profile is written under `DSH_HOME`. The configured Node executable
supplies the official profile bootstrap and bundled TypeScript parser source.

Before Core admits the enabled catalog entries, the Bun Worker imports each
distinct module and reports required Services from its live component metadata.
This includes inherited class decorator declarations. Core schedules activation
with those declarations and the Loader occurrence's injection overlay.

The foreground publishes the official package metadata service through a
Core-owned child. Within the current profile, package lookup checks local
overrides before falling back to the verified installation catalog. Other
lookups and display metadata use the official service. For enabled rows, Bun
selects any profile-local override before preparing the managed LoadPlan.
The catalog records the selected manifest version and binds both manifest and
entry bytes. Dependency inspection and activation use that same entry.
Profile overrides are selected at startup. Replacing a loaded package
resolution inside an existing process requires separate lifecycle support.

Both foregrounds reject failed LoadPlan admissions and wait for the exact
managed `webserver` and `connection` Fibers to reach Active through Core state
notifications. Each backend also settles its profile mount before publishing
the official authenticated Web URL. Bun holds Worker stdout until those
startup checks complete.
SIGTERM and SIGINT request orderly shutdown after this point. A 30-second cleanup timeout fences and
interrupts the Worker, then awaits the existing Core cleanup transaction.
A timed-out shutdown exits with a failure status. During
startup, SIGTERM, SIGINT, and the startup deadline can interrupt a Worker
that holds an unresolved apply. The controller receives a hard interrupt independently of the
lifecycle command queue, fences Worker-owned native callbacks, and joins the
Worker. Hard interruption exits with a failure status and leaves the
successful-shutdown receipt unwritten.

Set `CORDIS_BUN_TERMINAL_RECEIPT` to a fresh path to capture successful
shutdown evidence. The receipt records the Host PID, Worker join, and the
Core-backed projection ledger. Bun-internal timers, sockets, and native
handles are outside that ledger.

## Replay the same DSH workflow

Use the pinned Node 24.21.0 executable for the replay driver and pass the
same prepared, unchanged DSH checkout to each invocation. Use fresh output
paths and keep the two release binaries at distinct paths.

```sh
export CORDIS_BUN_EMBED_LIB_DIR="$bun_lib_dir"
export CORDIS_T117_CAPTURE_TIMING=1
node scripts/t117-replay.mjs "$dsh_source" "$evidence/official.json" official
node scripts/t117-replay.mjs "$dsh_source" "$evidence/v8.json" rust "$v8_host"
node scripts/t117-replay.mjs "$dsh_source" "$evidence/bun.json" bun "$bun_host"
```

For a staged replay, set `CORDIS_DSH_PROFILE_MOUNT` to the staged
profile-mount directory and unset `CORDIS_BUN_EMBED_LIB_DIR` for the replay.
The Bun binary resolves the staged library through its ELF RUNPATH and
discovers and verifies its sibling
`bun-host/` directory at startup.

The driver uses the same loopback model behavior for all three launch modes.
It checks Web login, Settings, session persistence, a streamed reply with a
real read tool call, and same-profile process restart. Bun also checks Worker
join and the complete Core projection ledger for each process. Timing is in
the separate `.timing.json` files, including model service time and the
non-model duration through the final response and through history visibility.
The history check uses a 50 ms polling interval.

### Interpreting the replay

The Linux x86-64 release replay exercised the pinned DSH Web profile with
Settings, Session streaming, a read tool call, and same-profile restart.
It does not establish compatibility for every Bun or Node API.

Compare multiple runs with the same fixture, model behavior, and machine
load. Use `nonModelThroughFinalModelMs` to subtract dummy model service
time and end the measurement before history polling. Use
`firstModelArrivalMs` to locate latency before the first request reaches
the model server. `observedNonModelMs` includes the history visibility check
and can vary with the polling interval.

The measured Bun replays showed substantial variation before the first
model request. Returning Fiber state as an integer removes JSON
serialization from that bridge operation. The paired replay did not show
a repeatable end-to-end improvement or establish a Bun speed advantage
over Deno/V8 or the official Node launcher.
