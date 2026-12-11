# T114 conformance evidence

Run from the integrated checkout with Node.js and Git. The three inputs are
the reviewed #108 release proof, the historical checkout containing the files
listed in that proof, and the checkout that produced the T113 runtime receipt.

```sh
node scripts/verify-t114.mjs "$release_proof" "$release_checkout" "$t113_checkout"
node scripts/validate-ticket-evidence.mjs T114 target/production/T114/receipt.json
```

T114 validates the checked-in matrix structure and verifies every owner
artifact named by the reviewed proof. The generated versioned matrix gives
each row its profile and platform coordinates, historical owner and target
artifacts, terminal assertion, and the official fixture or oracle where the
claim has an official JavaScript reference. Native and portable contract
cases record their expected contract trace. Out-of-profile rows carry no
target pass.

The T054, T092, and T101 entries cite the historical gate reviews and
fingerprint the gate artifacts from their exact Git revisions. T054 also
cross-checks the reviewed exact matrix against the release proof. These
entries report historical execution. The T113 entry checks the completed
runtime receipt, exact checkout tree, prerequisite receipts, and all 20
structured stress outcomes. The two evidence sources retain their respective
tree identities. Fetch the archived evidence ref when using a checkout that
only contains the squashed `main` history:

```sh
git fetch --no-tags https://github.com/isning/cordis-rs.git \
  refs/heads/archive/main-before-topic-squash-f0d23236
```

This supplies the original commits. The verifier checks each pinned revision
and its exact Git tree before reading any evidence artifact.

Each invocation writes evidence in a fresh directory under
`target/production/T114/`. Success publishes the plan-owned receipt and
references the generated matrix. A failed run records its phase and terminal
state in its own `failure.json`. An existing published receipt is preserved.
The plan validator recomputes the matrix from the evidence inputs before
accepting a passing receipt.
