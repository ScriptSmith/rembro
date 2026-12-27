//! Names that mean this machine's or the target's loopback.
#![cfg(target_os = "linux")]

mod common;

use std::net::{Ipv6Addr, TcpListener};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use common::{PATIENCE, Sandbox, free_port, get, http_server, listen, read_request, respond};

/// An HTTP server on [::1], if this machine has that address.
fn http_server_v6(port: u16, body: &'static str) -> bool {
    let Ok(l) = TcpListener::bind((Ipv6Addr::LOCALHOST, port)) else { return false };
    thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            read_request(&mut s);
            respond(&mut s, body);
        }
    });
    true
}

#[test]
fn names_under_localhost_are_the_targets_loopback() {
    let sandbox = Sandbox::new();
    let (both, only_v6) = (free_port(), free_port());
    http_server(both, Duration::ZERO, "on 127.0.0.1");
    // Some systems' resolvers know these names, and give ::1 first.
    let v6 = http_server_v6(both, "on ::1") && http_server_v6(only_v6, "on ::1");
    let session = sandbox.rembro(&["exec:env", "--ports", "none", "http://localhost:1"]);
    for host in ["localhost", "localhost.", "app.localhost", "a.b.LOCALHOST", "app.localhost."] {
        let page = |port| get(session.connect(host, port).unwrap(), host, "/");
        assert!(page(both).ends_with("on 127.0.0.1"), "{host}");
        if v6 {
            assert!(page(only_v6).ends_with("on ::1"), "{host}");
        }
    }
}

/// Opens a page at app.localhost in a real headless Chromium, and waits for its script to run.
fn chromium_opens_app_localhost(target: &str) {
    let sandbox = Sandbox::new();
    let (loaded, wait) = mpsc::channel();
    let server = listen(0, move |mut s| {
        if read_request(&mut s).starts_with("GET /loaded?") {
            let _ = loaded.send(());
        }
        respond(&mut s, "<script>fetch('/loaded?')</script>");
    });
    let browser = std::env::var("REMBRO_TEST_CHROMIUM").unwrap_or_else(|_| "chromium".into());
    let debug = format!("--debug={}", free_port());
    let url = format!("http://app.localhost:{}/", server.port());
    let session = sandbox.rembro(&["--browser", &browser, "--headless", &debug, target, &url]);
    let found = wait.recv_timeout(PATIENCE);
    found.unwrap_or_else(|_| panic!("{url} did not load; rembro said:\n{}", session.stderr.text()));
}

#[test]
#[ignore = "needs Chromium"]
fn app_localhost_loads_through_a_target() {
    chromium_opens_app_localhost("exec:env");
}
