//! End-to-end executable verification for the `scopes_tenants` example.

use std::process::{Command, Stdio};

#[test]
fn scopes_tenants_runbook_is_scripted_self_terminating_and_discriminating() {
    let output = Command::new(env!("CARGO_BIN_EXE_scopes_tenants"))
        .stdin(Stdio::null())
        .output()
        .expect("scopes_tenants should launch");
    assert!(
        output.status.success(),
        "scopes_tenants exited unsuccessfully:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    let stdout = String::from_utf8(output.stdout).expect("scopes_tenants output is UTF-8");
    for evidence in [
        "placement: private realms stay isolated",
        "isolation: platform denied tenant-private ledger",
        "placement: explicit shared realm joins only trail",
        "routing: ancestor reached",
        "routing: sibling excluded",
        "routing: global listener reached",
        "axes: isolate derivation kept the same Scope reachability",
        "scopes_tenants tour complete",
    ] {
        assert!(
            stdout.contains(evidence),
            "missing `{evidence}` in:\n{stdout}"
        );
    }
}
