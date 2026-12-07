# T110 Wasm Store isolation evidence

Base revision: a20cc111563deeb0cbef9aa3c3ad2da6ade4b03f.

The fixed inventory is `scripts/t110-owner-tests.json`. Run `node scripts/verify-t110.mjs`, then `node scripts/test-t110-receipt.mjs` and `node scripts/verify-t110.mjs --validate target/production/T110/receipt.json`.

The shared_engine_store trap owner asserts natural Trap diagnostics, activation phase, rolled-back terminal, exact baseline restoration, one Store drop per generation, peer restart and zero terminal resource ledgers. The trusted_profile_t090 target owner observes a live invocation future with two Stores/instances and populated stream/handle/resource ledgers before interrupting. It asserts repeated interruption is inert, target disposal, surviving peer state, ordered disposer/close/resource/Store retirement and exact survivor counters. It now also restarts the peer before final disposal. The second trusted-profile owner joins an already committed terminal barrier using guest-close-enter readiness. The component_lifecycle owner covers retained-context revocation and callback draining.

Assertion mapping: T110/A1/989a7c90d8ef maps to trap and target-interrupt owners; T110/A2/043847ce0a83 maps to retirement counters, exact Store-drop counts and terminal-barrier owner; T110/A3/e92953dc9b01 maps to trap phase/terminal diagnostic assertions and supervisor failure phase/terminal fields. Logs retain natural Wasmtime errors. Receipts include base HEAD provenance and SHA-256 log integrity; they are local evidence, not signed attestations.

The verifier uses the existing T107 process-group supervisor. Its timeout is an external harness guard, not a guest budget. No fuel, memory, wall-time, handle policy, permissions or private WIT was added. Existing real Wasm fixtures are used unchanged.

The executable `test-support` mutants retain a failed real Store past rollback and
poison sibling instantiation after hard interruption. Their controls observe the
prohibited nonzero Store and rejected peer restart, then explicitly clear the
mutants and prove exact-zero retirement and peer recovery. These switches are
absent from default builds. Inventory controls additionally reject deletion,
same-cardinality substitution, duplicates, modified logs, missing inputs and
false terminal facts. The readiness observation proves an active guest
invocation, not an independent instruction-pointer measurement.
