//! Sessions with the browser on this machine.
#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::time::Duration;

use common::{Sandbox, free_port, get, http_server, wait};

#[test]
fn pages_load_through_the_target() {
    let sandbox = Sandbox::new();
    let server = http_server(0, Duration::ZERO, "hello from the target");
    let session = sandbox.rembro(&["exec:env", &format!("http://localhost:{}", server.port())]);
    let args = session.launch(1);
    assert_eq!(args.last().unwrap(), &format!("http://localhost:{}", server.port()));
    for host in ["localhost", "127.0.0.1"] {
        let response = get(session.connect(host, server.port()).unwrap(), host, "/");
        assert!(response.ends_with("hello from the target"), "{response}");
    }
    assert!(session.connect("localhost", free_port()).is_err());
}

#[test]
fn servers_get_tabs() {
    let sandbox = Sandbox::new();
    let (first, later) = (free_port(), free_port());
    http_server(first, Duration::ZERO, "first");
    let session = sandbox.rembro(&["exec:env", "--ports", &format!("{first},{later}")]);
    session.wait_for_page(&format!("http://localhost:{first}"));
    http_server(later, Duration::ZERO, "later");
    session.wait_for_page(&format!("http://localhost:{later}"));
}

#[test]
fn a_signal_ends_the_session() {
    let sandbox = Sandbox::new();
    let mut session = sandbox.rembro(&["exec:env", "http://localhost:1"]);
    let args = session.launch(1);
    let profile = args.iter().find_map(|a| a.strip_prefix("--user-data-dir=")).unwrap().to_string();
    assert!(fs::metadata(&profile).is_ok());
    session.signal("TERM");
    assert_eq!(session.exit().code(), Some(128 + 15));
    assert!(fs::metadata(&profile).is_err(), "the temporary profile is still there");
    // The agent deletes its URL socket as it exits.
    wait("the agent to exit", || {
        fs::read_dir(sandbox.path("run/rembro")).map_or(true, |mut d| d.next().is_none()).then_some(())
    });
}

#[test]
fn programs_in_the_target_open_pages() {
    let sandbox = Sandbox::new();
    let session = sandbox.rembro(&["exec:env", "http://localhost:1"]);
    session.launch(1);
    let bin = sandbox.path("cache/rembro/bin");
    for (command, url) in [("rembro-open", "http://localhost:1/a"), ("xdg-open", "https://example.com/b")] {
        assert!(sandbox.command(bin.join(command)).arg(url).status().unwrap().success());
        session.wait_for_page(url);
    }
    let refused = sandbox.command(bin.join("rembro-open")).arg("file:///etc/passwd").output().unwrap();
    assert!(!refused.status.success());
}
