# T082 DSH feature stage report

This report records the supplied `t072-fixed.log` and its
`t082-evidence.w1yBopHy` bundle. The review reconstructed the supplied
`t072-merged.patch` on `2a5b24400d073cf65e801f237fe64ed69ce3aa45`
and obtained staged tree `4a3280e9984999c1fa13898861c49af570221859`.
The recording's stage receipt predates staged-tree capture. The reconstruction
identifies the implementation baseline for the offline review. The recorded
run used the DSH revision `fcc0ad462172522aaf5c93a7b2e01f6b9f0b0159`.

The recording reports exit 0 for all 27 child verifiers. The outcomes below
come from the child logs and the standalone receipts where available.

| Child | Outcome recorded |
| --- | --- |
| T055 | Focused environment verification receipt matched. |
| T056 | Pinned package graph, frozen build and acceptance receipt matched. |
| T057 | Unchanged crypto package execution and standard Web Crypto passed. |
| T058 | Unchanged atomic write, caller bytes and filesystem profile matched. |
| T059 | Node compatibility tests and the unchanged commands host Plugin test passed. |
| T060 | Unchanged HTTP WebServer followed the Fiber lifecycle. |
| T061 | Unchanged WebSocket connection and event path established, delivered and closed. |
| T062 | Recorded all 200 rows and PreparedPlugins, controlled failure retention and terminal-zero Actor cleanup. |
| T063 | Unchanged timer Plugin reached Active, published and disposed. The inject failure was retained. |
| T064 | Recorded 145 Active, 55 Pending and zero failures, followed by zero executor resources. |
| T065 | Official Web composition loaded all 200 rows in order and matched first-settlement and terminal evidence. |
| T066 | Unchanged client-modules published the 73-entry boot graph. Loader adaptation, failure, stale generation and cleanup checks passed. |
| T067 | Chromium started the official 73-entry client from the original three batches in both runs. Readiness progress and cleanup passed. |
| T068 | Browser token exchange, cookie admission, owner Peer mux lifecycle, refusals and cleanup passed in both runs. |
| T069 | Authenticated Gateway Remote success, refusal/error envelopes and cleanup passed in both runs. |
| T070 | Event delivery, reconnection, post-reconnect delivery and cleanup passed. |
| T071 | Authenticated Settings describe/read, official UI and cleanup passed. |
| T072 | Official Settings mutation worked over Loader-owned occurrences. |
| T073 | Official Settings persisted across a fresh Rust Host process. The bundle retains the write-phase receipt. |
| T074 | Unchanged official session UI passed through the linked Rust Host. |
| T075 | Prompt acceptance, receipt correlation, durable user history and cleanup passed. |
| T076 | Ordered stream, mux correlation, one durable assistant message and cleanup passed. |
| T077 | Official workspace browsing, read operations, typed failures, reload and cleanup passed. |
| T078 | Byte-exact upload/download, failed-read containment and cleanup passed. |
| T079 | Official terminal shell, stream closure and cleanup passed with Node v24.21.0. |
| T080 | Official Plugins page and exact lazy terminal chunk passed with terminal-zero cleanup. |
| T081 | Official question interaction settled from tool call through answer, followed by terminal-zero cleanup. |

The separate stage composition recorded 172 Active, 28 Pending and zero failed
rows. Chromium exited successfully. The restart kept the `ui-brand-official`
Fiber identity continuous, closed Actor instance 46 and routed to the newly
allocated instance 178. The old probe was withdrawn and the replacement probe
was usable. Shutdown recorded one Core Fiber, zero services, zero Actor
resources, a measured zero pre-drop Domain ledger and no cleanup error.

## Deviations and gate scope

- T062, T065 and the stage composition used `fixed-path-v1`. Their artifact
  manifest SHA-256 was
  `143da9a97185548e7a37ee760599b42191892d26048b5e54b14806c009d8cfc0`.
  The artifact manifests before and after composition match.
- The addon deviation is the documented T074–T077 `pinned-source-rebuild`
  authority. Its prescribed SHA-256 is
  `6a71a8b16800fca0033298e2ef17b8e3053680ebd070c40bb0968e82ed3b3227`.
  The supplied stage bundle has no direct addon measurement. New stage
  receipts capture the selected authority and digest measured from the addon
  used by the children.
- The one-shot canonical T082 gate remains the immutable historical **4/8**.
  Clippy, tests, docs and floating latest failed with no loadable
  `libclang.so`. The newer **8/8** belongs to a separate gate result. The
  exact candidate containing this verifier increment has only focused
  offline checks. This report records no new live DSH run or full gate run.

## Stop conditions

Stop if a child fails or leaves its process group running, required evidence
is missing or altered, the DSH pin or Cordis staged tree changes, the tracked
Cordis worktree differs from the index, or the addon or inventory bytes disagree
with their selected authority. Stop if the composition omits or reorders rows,
records an invalid phase or contradictory total, fails Chromium or generation
replacement, or leaves resources unmeasured or nonzero at shutdown. The
production plan additionally stops on shadow-kernel or private topology
requirements, deadlock or bypass of Core ownership, lost claims, failures or
terminal barriers, stale-generation publication, and unsupported exactness
claims.

## Live run with the provenance verifier

Cordis tree `4e57e6f181dbf64c3ff37d38361965fd653aa88d` passed T055–T081
in one run. The schema 2 receipt SHA-256 is
`37c54c7eb2e91a4ac67f948226374cb6b836c1813186f2e0ad75a683dfa800a1`.
Independent verification checked 27 child logs, 10 standalone receipts,
and the composition log and artifact manifests.

The run used `fixed-path-v1` and measured the `pinned-source-rebuild`
addon SHA-256
`6a71a8b16800fca0033298e2ef17b8e3053680ebd070c40bb0968e82ed3b3227`
before and after execution. Chromium passed with 200 ordered rows,
172 Active, 28 Pending with diagnostics, and zero failed.
The `ui-brand-official` Fiber retained its identity as its route moved
from Actor 51 to Actor 178. Shutdown left the Core root, zero services,
and zero across six actor counters and 55 pre-drop Domain counters.
