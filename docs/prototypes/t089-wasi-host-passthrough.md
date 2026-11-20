# T089: trusted WASI host passthrough

Issue: `isning/mygo-int#200`

The Wasmtime Component adapter links the standard WASIp2 host implementation
alongside the Cordis WIT interfaces. Cordis adds no allowlist, grant, policy
budget, or denial layer. This entire same-process executor profile is trusted:
every Component accepted by it receives the host environment, stdio,
filesystem root, clocks, random source, and network access configured on each
generation-local `WasiCtx`. There is no second restricted profile hidden behind
the word “trusted.” WIT remains the ABI, types, and resource-ownership contract
rather than an authorization declaration.

`HostState` owns both `WasiCtx` and `ResourceTable` inside the same Wasmtime
`Store` already owned by one Fiber apply generation. Restart drops the old
Store and its WASI streams, descriptors, sockets, and table resources before a
fresh generation is created. Dispose, activation rollback, and caller
cancellation use the existing `ForeignInstance` cleanup path; no WASI resource
has a second lifecycle owner.

The tracked real Rust Component is generated against the official WASI packages
fetched by `wkg` from `wasi.dev` as encoded WIT packages; `wkg.lock` records
their registry digests. No local declaration uses an official WASI package
coordinate. The Component calls these adapters during activation:

- `wasi:filesystem/preopens` plus a descriptor metadata operation on the
  inherited host filesystem root;
- `wasi:sockets/instance-network` plus TCP socket creation and family lookup;
- `wasi:clocks/monotonic-clock`;
- `wasi:random/random`;
- `wasi:cli/environment`; and
- `wasi:cli/stdin`, `stdout`, and `stderr`, including an inherited stderr
  write-and-flush operation.

WASIp2 has no host subprocess interface: `wasi:cli/run` is a command-world
export, not an import that spawns a child process. The trusted profile therefore
does not invent a private process WIT or a Cordis-specific adapter. Subprocess
passthrough remains unavailable until an official WASI host interface exists;
this preserves the zero-patch compatibility rule. T089 does not add T090
execution budgets.

The focused test starts the real Component beside a healthy peer, observes two
live Stores and instances, restarts only the WASI Fiber, disposes it without
affecting the peer, then disposes the peer and observes an exact zero resource
ledger. A second test
cancels the same real WASI Component after a guest readiness call records the
exact populated `ResourceTable` length. Store teardown records the same length
immediately before cancellation drops the Store-owned table. Normal
restart/dispose close the WASI resources first and record an empty table at
Store drop. No independently sampled or eventually consistent “live WASI
resource” counter is claimed.

The socket probe deterministically exercises the unchanged official WASIp2
`access-denied` host error and asserts its complete value through the guest
contract. The executor does not translate the host result into a private
permission model.

Rebuild and verify the tracked fixture:

```bash
bash scripts/build-component-fixtures.sh wasi --verify
cargo test --locked -p cordis-wasm-prototype --test wasi_host_passthrough
cargo test --locked -p cordis-wasm-prototype --test component_lifecycle cancelled_activation_reclaims_its_store_and_does_not_poison_peer
```

The build script's flake reference enforces Nixpkgs commit
`d4f25a3e562008648d45bcf2d70bcc7422cad84e` and NAR hash
`sha256-x9sADJvoVG0L6RejZB+/BB4YiGZFBZrfTlhF4uBq1tQ=`. Its WASI fixture
toolchain is Rust 1.99.1, Cargo 1.99.0, LLD 21.1.8 and wasm-tools 1.263.0;
the exact flake revision, rather than the caller's registry, supplies every
Nix tool used by the fixture builder.

Fixture SHA-256:

```text
fbe5d08d749af26b10d8042ad05c459dd3a7b1c06a61b229a6935bfe40576b08
```
