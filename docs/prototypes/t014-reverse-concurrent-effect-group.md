# T014 reverse-start concurrent EffectGroup

Baseline: T013 commit `1e19d0349081981be3c5347a4a09cf1a26b91cb0`.

The default-off `experimental-foreign` seam now also exposes
`ReverseStartConcurrentJoin`. It claims children in reverse commit order,
polls them in that order, and then joins all in-flight cleanup futures before
publishing the immutable terminal report. A child failure never cancels or
skips another child; failures remain ordered by reverse start order.

Focused verification:

```bash
cargo test -p cordis-core --features experimental-foreign --test effect_group
```

The focused contract registers three independently blocked cleanups, observes
all three starts as `three → two → one` before releasing any of them,
releases two while the third remains blocked, and proves the group terminal
barrier does not resolve until the final child completes. Both failures are
then present in the terminal report.
