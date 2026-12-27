//! `rembro run`: programs in the target, and what comes back from them.
#![cfg(target_os = "linux")]

mod common;

use common::Sandbox;

#[test]
fn output_and_status() {
    let sandbox = Sandbox::new();
    let script = "echo out; echo err >&2; exit 7";
    let mut session = sandbox.rembro(&["run", "--display", "none", "exec:env", "sh", "-c", script]);
    assert_eq!(session.exit().code(), Some(7));
    session.stdout.wait_for("out\n");
    session.stderr.wait_for("err\n");
    assert_eq!(session.stdout.text(), "out\n");
}
