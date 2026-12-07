# Pinned DSH Host terminal packaging

The Rust DSH Host terminal release profile covers Linux x86-64 glibc with the
prepared DSH checkout at `fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159`. The checkout
must contain its installed pnpm dependencies and built client assets. Keep that
checkout immutable while the Host is running.

The Host follows the `subprocess-local` package's installed `node-pty` dependency.
It checks the canonical pnpm package location and the published
`prebuilds/linux-x64/pty.node` digest before making that path available to the
DSH domain's descriptor adapter. The package's Node-API loader still loads the
original addon. The adapter checks the digest again before that load and adopts
the master returned by the validated addon's fork.

Build the Host on NixOS with the pinned compiler and linker inputs:

```bash
nixpkgs=github:NixOS/nixpkgs/5d2b81a7a3be3e2f832879028e4d60abbf58e9a0
rust_overlay=github:oxalica/rust-overlay/67f1944c7c99d8dbb57fa3d83043bc0a92cbcc56
clang_root=$(nix eval --raw "$nixpkgs#clang")
libclang_root=$(nix eval --raw "$nixpkgs#libclang.lib")
cxx_root=$(nix eval --raw "$nixpkgs#stdenv.cc.cc.lib")
nix shell "$rust_overlay#rust_1_98_1" "$nixpkgs#clang" "$nixpkgs#libclang" -c \
  env LIBCLANG_PATH="$libclang_root/lib" CORDIS_DSH_CXX_RUNTIME_LIB="$cxx_root/lib" \
    CC="$clang_root/bin/clang" CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER="$clang_root/bin/clang" \
    cargo build --locked --release -p cordis-js-exact-prototype \
      --features dsh-host --bin cordis-rs-dsh-host
```

Package the resulting executable with its Nix runtime closure, including the
compiler runtime referenced by its ELF RUNPATH. The executable declares
`libstdc++.so.6` as a direct dependency so the loader has it available when
`pty.node` loads. On a conventional glibc distribution, the build can link
against the distribution's compiler runtime and the package must declare the
corresponding runtime dependency. An executable with a Nix store RUNPATH
requires that store closure at deployment. Stage the existing
`fixtures/scenarios/t072-profile-mount` package with the executable and set
`CORDIS_DSH_PROFILE_MOUNT` to its staged directory. The Host compares
`package.json` and `index.js` with the compiled bytes before loading the Web
graph. A development launch without this setting uses the build-time crate path.

Launch the foreground Host with `CORDIS_T067_DSH_ROOT` set to the prepared
checkout and both `CORDIS_T067_NODE` and `CORDIS_JS_NODE_EXECUTABLE` set to the
profile's Node 24.21.0 executable. The loader configuration is embedded at build time. T079 and
T080 launch the resulting Host directly with `LD_LIBRARY_PATH` and
`CORDIS_JS_NODE_PTY_ADDON` removed. These browser verifiers also require
Chromium 157.
