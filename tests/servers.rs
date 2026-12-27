//! Which servers in the target get tabs, and how often rembro asks each one.
#![cfg(target_os = "linux")]

mod common;

use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use common::{Sandbox, free_port, listen, processes, read_request, respond, wait};

const SLOW: Duration = Duration::from_secs(3);

/// Listens on `port`, or any free one if it is 0, and counts the connections that `serve` gets.
fn counted(port: u16, serve: impl Fn(TcpStream) + Send + Sync + 'static) -> (u16, Arc<AtomicU32>) {
    let count = Arc::new(AtomicU32::new(0));
    let counter = count.clone();
    let addr = listen(port, move |s| {
        counter.fetch_add(1, Ordering::SeqCst);
        serve(s);
    });
    (addr.port(), count)
}

fn answer_after(delay: Duration) -> impl Fn(TcpStream) {
    move |mut s| {
        read_request(&mut s);
        thread::sleep(delay);
        respond(&mut s, "hello");
    }
}

fn list(ports: &[u16]) -> String {
    ports.iter().map(u16::to_string).collect::<Vec<_>>().join(",")
}

#[test]
fn a_slow_server_gets_one_request_and_a_tab() {
    let sandbox = Sandbox::new();
    let quick = listen(0, answer_after(Duration::ZERO)).port();
    let (slow, requests) = counted(0, answer_after(SLOW));
    let session = sandbox.rembro(&["exec:env", "--ports", &list(&[quick, slow])]);
    // The browser doesn't wait for it.
    let args = session.launch(1);
    assert!(args.contains(&format!("http://localhost:{quick}")), "{args:?}");
    assert!(!args.contains(&format!("http://localhost:{slow}")), "{args:?}");
    session.wait_for_page(&format!("http://localhost:{slow}"));
    assert_eq!(requests.load(Ordering::SeqCst), 1);
    assert!(!session.stderr.text().contains("no HTTP servers are listening"), "{}", session.stderr.text());
}

#[test]
fn a_slow_server_that_starts_later_gets_one_request() {
    let sandbox = Sandbox::new();
    let port = free_port();
    let session = sandbox.rembro(&["exec:env", "--ports", &port.to_string()]);
    session.stderr.wait_for("no HTTP servers are listening");
    session.launch(1);
    let (_, requests) = counted(port, answer_after(SLOW));
    session.wait_for_page(&format!("http://localhost:{port}"));
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[test]
fn nothing_has_answered_yet() {
    let sandbox = Sandbox::new();
    let port = listen(0, answer_after(SLOW)).port();
    let session = sandbox.rembro(&["exec:env", "--ports", &port.to_string()]);
    session.stderr.wait_for(&format!("still trying port {port}"));
    session.wait_for_page(&format!("http://localhost:{port}"));
    assert!(!session.stderr.text().contains("no HTTP servers are listening"), "{}", session.stderr.text());
}

#[test]
fn without_watching_the_browser_waits_for_a_slow_server() {
    let sandbox = Sandbox::new();
    let (port, requests) = counted(0, answer_after(SLOW));
    let session = sandbox.rembro(&["exec:env", "--no-watch", "--ports", &port.to_string()]);
    let args = session.launch(1);
    assert!(args.contains(&format!("http://localhost:{port}")), "{args:?}");
    assert_eq!(requests.load(Ordering::SeqCst), 1);
}

#[test]
fn without_watching_a_silent_port_does_not_keep_the_browser() {
    let sandbox = Sandbox::new();
    let quick = listen(0, answer_after(Duration::ZERO)).port();
    let silent = listen(0, |_s| thread::sleep(Duration::from_secs(600))).port();
    let started = Instant::now();
    let session = sandbox.rembro(&["exec:env", "--no-watch", "--ports", &list(&[quick, silent])]);
    let args = session.launch(1);
    assert!(started.elapsed() < Duration::from_secs(20), "{:?}", started.elapsed());
    assert!(args.contains(&format!("http://localhost:{quick}")), "{args:?}");
    session.stderr.wait_for(&format!("port {silent} did not answer"));
}

#[test]
fn a_signal_ends_the_wait_for_slow_servers() {
    let sandbox = Sandbox::new();
    let closed = Arc::new(AtomicU32::new(0));
    let server_closed = closed.clone();
    let (port, requests) = counted(0, move |mut s| {
        read_request(&mut s);
        // The agent closes the connection.
        let _ = s.read(&mut [0u8; 1]);
        server_closed.fetch_add(1, Ordering::SeqCst);
    });
    let mut session = sandbox.rembro(&["exec:env", "--no-watch", "--ports", &port.to_string()]);
    wait("the request", || (requests.load(Ordering::SeqCst) > 0).then_some(()));
    let signalled = Instant::now();
    session.signal("TERM");
    assert_eq!(session.exit().code(), Some(128 + 15));
    assert!(signalled.elapsed() < Duration::from_secs(5), "{:?}", signalled.elapsed());
    assert!(!sandbox.path("browser/1").exists(), "the browser started");
    wait("the end of the request", || (closed.load(Ordering::SeqCst) > 0).then_some(()));
}

#[test]
fn a_lost_connection_does_not_lose_a_slow_server() {
    let sandbox = Sandbox::new();
    let (port, requests) = counted(0, answer_after(SLOW * 2));
    let session = sandbox.rembro(&["exec:env", "--ports", &port.to_string()]);
    session.launch(1);
    wait("the request", || (requests.load(Ordering::SeqCst) > 0).then_some(()));
    let agents = processes(sandbox.path("cache/rembro").to_str().unwrap());
    assert!(!agents.is_empty());
    for pid in agents {
        let _ = Command::new("kill").args(["-s", "KILL", &pid.to_string()]).stderr(Stdio::null()).status();
    }
    session.stderr.wait_for("reconnected");
    session.wait_for_page(&format!("http://localhost:{port}"));
    assert_eq!(requests.load(Ordering::SeqCst), 2);
}

#[test]
fn other_servers_are_asked_once() {
    let sandbox = Sandbox::new();
    let (ssh, database) = (free_port(), free_port());
    let session = sandbox.rembro(&["exec:env", "--ports", &list(&[ssh, database])]);
    session.stderr.wait_for("no HTTP servers are listening");
    let (_, banners) = counted(ssh, |mut s| {
        let _ = s.write_all(b"SSH-2.0-OpenSSH_10.2\r\n");
        read_request(&mut s);
    });
    // PostgreSQL hangs up like this, and so may a server that is still starting.
    let (_, hangups) = counted(database, |mut s| drop(read_request(&mut s)));
    let asked = [&banners, &hangups];
    wait("the requests", || asked.iter().all(|n| n.load(Ordering::SeqCst) > 0).then_some(()));
    thread::sleep(Duration::from_secs(5));
    assert_eq!(asked.map(|n| n.load(Ordering::SeqCst)), [1, 1]);
    assert!(session.pages().is_empty(), "{:?}", session.pages());
}

/// Docker's proxy listens before the server in the container does, and drops connections until then.
#[test]
fn a_port_that_closes_connections_is_asked_again() {
    let sandbox = Sandbox::new();
    let up = Arc::new(Mutex::new(false));
    let server_up = up.clone();
    let (port, requests) = counted(0, move |s| {
        if *server_up.lock().unwrap() {
            answer_after(Duration::ZERO)(s);
        }
    });
    let session = sandbox.rembro(&["exec:env", "--ports", &port.to_string()]);
    session.launch(1);
    thread::sleep(Duration::from_secs(5));
    let before = requests.load(Ordering::SeqCst);
    *up.lock().unwrap() = true;
    session.wait_for_page(&format!("http://localhost:{port}"));
    assert!((2..=3).contains(&before), "{before} connections in 5 seconds");
}
