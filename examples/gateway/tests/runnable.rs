//! End-to-end executable verification for the `gateway` example.

use std::process::{Command, Stdio};

#[test]
fn gateway_runbook_is_scripted_self_terminating_and_discriminating() {
    let output = Command::new(env!("CARGO_BIN_EXE_gateway"))
        .stdin(Stdio::null())
        .output()
        .expect("gateway should launch");
    assert!(
        output.status.success(),
        "gateway exited unsuccessfully:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stdout = String::from_utf8(output.stdout).expect("gateway output is UTF-8");
    for evidence in [
        "loader outcomes: complete",
        "resolver failure: deliberate-bad-config",
        "unresolved row: deliberate-unknown",
        "roster handoff:",
        "scoped waterfall/query: 200",
        "typed update veto: auth unchanged",
        "quota rejected: 429 limited",
        "postcommit apply failure: not recoverable by control",
        "exact publication: ratelimit replaced",
        "timeout completed",
        "timeout elapsed",
        "timeout cancelled",
        "gateway down",
    ] {
        assert!(
            stdout.contains(evidence),
            "missing `{evidence}` in:\n{stdout}"
        );
    }
}
