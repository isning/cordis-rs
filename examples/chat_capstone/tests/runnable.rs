//! End-to-end executable verification for the `chat_capstone` example.

use std::process::{Command, Stdio};

#[test]
fn capstone_runs_and_self_terminates_cleanly() {
    let output = Command::new(env!("CARGO_BIN_EXE_chat_capstone"))
        .stdin(Stdio::null())
        .output()
        .expect("run chat_capstone");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).expect("utf8 stdout");
    for evidence in [
        "routing: scoped command reached registration context",
        "waterfall/query: mapped and answered",
        "update policy: target-scoped and same FiberId preserved",
        "registration context: callback kept registration Scope",
        "era replacement: new FiberId observed",
        "dependent convergence: chat active on successor",
        "notice: logout",
        "logout: ordinary dispose reached pending",
        "frontend one: terminated cleanly",
        "frontend two: terminated cleanly",
        "chat capstone complete",
    ] {
        assert!(
            stdout.contains(evidence),
            "missing evidence `{evidence}`\nstdout:\n{stdout}"
        );
    }
}
