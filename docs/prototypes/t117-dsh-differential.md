# T117 pinned DSH differential

Run the official and Rust Hosts with the same DSH checkout, built artifacts, Node 24.21.0,
and loopback model fixture. Each replay starts two OS processes, reuses a private profile
between generations, and checks graceful process exit and listener closure. The replay
records the original plugin inventory RPC before running the same Settings and Session
workflow on each Host. T117 requires the process to exit within 10 seconds
of SIGTERM. The packaged Host has a 30-second internal cleanup deadline,
and the separate T119 smoke allows 35 seconds for exit.

```sh
node scripts/t117-replay.mjs "$DSH_ROOT" "$EVIDENCE/official.json" official
node scripts/t117-replay.mjs "$DSH_ROOT" "$EVIDENCE/rust.json" rust "$RUST_HOST"
node scripts/t117-compare.mjs matched "$DSH_ROOT" "$OFFICIAL_ORACLE" "$PINNED_INVENTORY" \
  "$EVIDENCE/official.json" "$EVIDENCE/rust.json" "$EVIDENCE/rust.json.rows.json"
```

Use an existing private evidence directory and a fresh result path. The comparator checks
the pinned fixture and each built entry digest, the official workflow against the saved
oracle, and the Rust workflow against the fresh official result. It ties both live
inventories to their process IDs and checks the declared plugin outcomes, the Loader
bootstrap entry and dynamically generated directory-picker entries. The generated
directory-picker IDs can vary between generations.

Use the `official` comparator mode to verify the upstream oracle on its own. A failed
Rust replay writes a failure record and retains any live inventory already captured.
Such a run may identify the failing stage and establish shutdown observations for it.
The matched comparator requires successful output from both two-generation replays.
