# T013 sequential EffectGroup

Baseline: T006 commit `3788bfcd81a2ae735add489750db7dc790c29ab2`.

The default-off `experimental-foreign` core feature now exposes one
generation-owned `EffectGroup`. `SequentialLifo` claims all committed children,
then starts and awaits them one at a time in reverse commit order. A returned
error or contained panic is recorded in the terminal report and never prevents
the remaining children from being attempted.

The group itself is one ordinary generation Effect. It reuses the existing
sealed cleanup result adapter, panic boundary, exact generation claim and
framework-owned completion path. It does not add an executor-side cleanup
ledger and does not change the native Context effect behavior.

Focused verification:

```bash
cargo test -p cordis-core --features experimental-foreign --test effect_group
```

The first test holds the newest cleanup at an await point and proves the next
child does not start early. It then observes exact `three → two → one`
start/finish order and both later failures in reverse-start order. A second
test creates the group from a real plugin generation and proves ordinary Fiber
disposal drains and closes the group without a manual close. Concurrent-start
behavior is deliberately deferred to T014.
