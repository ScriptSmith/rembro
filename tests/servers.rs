//! Which servers in the target get tabs, and how often rembro asks each one.
#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use common::{Output, Sandbox, Session, free_port, listen, processes, read_request, respond, wait};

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

/// Answers a TLS ClientHello with `record`, and anything else with `plain`.
fn tls(record: &'static [u8], plain: &'static [u8]) -> impl Fn(TcpStream) {
    move |mut s| {
        let mut data = [0u8; 4096];
        let n = s.read(&mut data).unwrap_or(0);
        let _ = s.write_all(if data[..n].starts_with(&[0x16, 3]) { record } else { plain });
    }
}

const SERVER_HELLO: &[u8] = &[0x16, 3, 3, 0, 0x5a, 2, 0, 0, 0x56, 3, 3, 1, 2, 3, 4, 5];
const HANDSHAKE_FAILURE: &[u8] = &[0x15, 3, 3, 0, 2, 2, 40];
const NO_APPLICATION_PROTOCOL: &[u8] = &[0x15, 3, 3, 0, 2, 2, 120];
const BAD_REQUEST: &[u8] =
    b"HTTP/1.0 400 Bad Request\r\nConnection: close\r\n\r\nClient sent an HTTP request to an HTTPS server.\n";

/// Waits until the browser has been given as many pages, which must be these.
fn expect_pages(session: &Session, scheme: &str, ports: &[u16]) {
    let mut expected: Vec<String> = ports.iter().map(|p| format!("{scheme}://localhost:{p}")).collect();
    expected.sort();
    let mut pages = wait("the pages", || Some(session.pages()).filter(|p| p.len() >= expected.len()));
    pages.sort();
    assert_eq!(pages, expected);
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
    let session = sandbox.rembro(&["exec:env", "--no-watch", "--ports", &list(&[quick, silent])]);
    // Each step has a limit of its own, since a busy machine takes long to get to the first.
    session.stderr.wait_for("waiting up to 10 seconds");
    session.stderr.wait_for(&format!("gave up on port {silent}, which"));
    let args = session.launch(1);
    assert!(args.contains(&format!("http://localhost:{quick}")), "{args:?}");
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
fn https_servers_get_https_tabs() {
    let sandbox = Sandbox::new();
    let closes = listen(0, tls(SERVER_HELLO, b"")).port();
    let refuses = listen(0, tls(SERVER_HELLO, BAD_REQUEST)).port();
    // It knows no server called localhost, for one.
    let alert = listen(0, tls(HANDSHAKE_FAILURE, b"")).port();
    let session = sandbox.rembro(&["exec:env", "--ports", &list(&[closes, refuses, alert])]);
    expect_pages(&session, "https", &[closes, refuses, alert]);
}

#[test]
fn a_real_https_server_accepts_the_probe() {
    let sandbox = Sandbox::new();
    let port = free_port();
    let made = Command::new("openssl")
        .args(["req", "-x509", "-newkey", "ec", "-pkeyopt", "ec_paramgen_curve:prime256v1", "-nodes", "-days", "2"])
        .args(["-subj", "/CN=localhost", "-keyout", "key.pem", "-out", "cert.pem"])
        .current_dir(&sandbox.dir)
        .output()
        .expect("openssl");
    assert!(made.status.success(), "{}", String::from_utf8_lossy(&made.stderr));
    let mut server = Command::new("openssl")
        .args(["s_server", "-accept", &format!("127.0.0.1:{port}"), "-www", "-msg"])
        .args(["-key", "key.pem", "-cert", "cert.pem"])
        .current_dir(&sandbox.dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let messages = Output::read(server.stdout.take().unwrap());
    let session = sandbox.rembro(&["exec:env", "--ports", &port.to_string()]);
    session.wait_for_page(&format!("https://localhost:{port}"));
    let _ = server.kill();
    let _ = server.wait();
    // Not only an alert.
    assert!(messages.text().contains("ServerHello"), "{}", messages.text());
}

#[test]
fn http_servers_that_answer_400_stay_http() {
    let sandbox = Sandbox::new();
    let closes = listen(0, tls(b"", BAD_REQUEST)).port();
    let answers = listen(0, tls(BAD_REQUEST, BAD_REQUEST)).port();
    // It reads as far as the blank line after a request's headers.
    let waits = listen(0, |mut s| {
        read_request(&mut s);
        let _ = s.write_all(BAD_REQUEST);
    })
    .port();
    let session = sandbox.rembro(&["exec:env", "--ports", &list(&[closes, answers, waits])]);
    expect_pages(&session, "http", &[closes, answers, waits]);
}

#[test]
fn other_servers_are_asked_once() {
    let sandbox = Sandbox::new();
    let (ssh, tls_only, database) = (free_port(), free_port(), free_port());
    let session = sandbox.rembro(&["exec:env", "--ports", &list(&[ssh, tls_only, database])]);
    session.stderr.wait_for("no HTTP servers are listening");
    let (_, banners) = counted(ssh, |mut s| {
        let _ = s.write_all(b"SSH-2.0-OpenSSH_10.2\r\n");
        read_request(&mut s);
    });
    // As PostgreSQL 17 does, it answers TLS and refuses to speak HTTP over it.
    let (_, refusals) = counted(tls_only, tls(NO_APPLICATION_PROTOCOL, b""));
    // Without TLS, PostgreSQL only hangs up, and so may a server that is still starting.
    let (_, hangups) = counted(database, tls(b"", b""));
    let asked = [&banners, &refusals, &hangups];
    wait("the requests", || (hangups.load(Ordering::SeqCst) > 1 && refusals.load(Ordering::SeqCst) > 1).then_some(()));
    thread::sleep(Duration::from_secs(5));
    assert_eq!(asked.map(|n| n.load(Ordering::SeqCst)), [1, 2, 2]);
    assert!(session.pages().is_empty(), "{:?}", session.pages());
}

/// Java's debug port and Kafka read a few bytes and reset the connection, and databases read the
/// whole request and hang up. Most of them log an error each time.
#[test]
fn a_server_that_was_there_before_sees_three_connections() {
    let sandbox = Sandbox::new();
    let (resets, reset) = counted(0, |mut s| drop(s.read_exact(&mut [0u8; 4])));
    let (hangs_up, hung_up) = counted(0, tls(b"", b""));
    let session = sandbox.rembro(&["exec:env", "--ports", &list(&[resets, hangs_up])]);
    session.stderr.wait_for("still trying port");
    // Which it says once it has given up on both.
    session.stderr.wait_for("no HTTP servers are listening");
    assert_eq!([&reset, &hung_up].map(|n| n.load(Ordering::SeqCst)), [3, 3]);
}

/// Docker's proxy listens before the server in the container does, and drops connections until
/// then. Drops them here until `up`, and then hands them to `serve`.
fn proxy(port: u16, up: Duration, serve: impl Fn(TcpStream) + Send + Sync + 'static) -> u16 {
    let started = Instant::now();
    listen(port, move |s| {
        if started.elapsed() >= up {
            serve(s);
        }
    })
    .port()
}

#[test]
fn servers_behind_a_proxy_get_tabs_once_they_are_up() {
    let sandbox = Sandbox::new();
    let (new, new_https) = (free_port(), free_port());
    let before = proxy(0, Duration::from_secs(6), answer_after(Duration::ZERO));
    let before_https = proxy(0, Duration::from_secs(6), tls(SERVER_HELLO, BAD_REQUEST));
    let session = sandbox.rembro(&["exec:env", "--ports", &list(&[before, before_https, new, new_https])]);
    session.launch(1);
    proxy(new, Duration::from_secs(5), answer_after(Duration::ZERO));
    proxy(new_https, Duration::from_secs(5), tls(SERVER_HELLO, b""));
    session.wait_for_page(&format!("http://localhost:{new}"));
    session.wait_for_page(&format!("http://localhost:{before}"));
    session.wait_for_page(&format!("https://localhost:{before_https}"));
    session.wait_for_page(&format!("https://localhost:{new_https}"));
}

/// Starts rembro with a browser that is ready once the sandbox has a file `start`. In the
/// meantime, a slow server answers, and then the target opens two pages.
fn open_early(sandbox: &Sandbox, args: &[&str], browser: &str) -> (Session, Vec<String>) {
    let (answer, answers) = mpsc::channel::<()>();
    let answers = Mutex::new(answers);
    let slow = listen(0, move |s| {
        let _ = answers.lock().unwrap().recv();
        answer_after(Duration::ZERO)(s);
    })
    .port();
    let browser = sandbox.path(browser);
    let ports = slow.to_string();
    let args = [args, &["--browser", browser.to_str().unwrap(), "--ports", &ports, "exec:env"]].concat();
    let session = sandbox.rembro_with(&args, |cmd| {
        // No X server has this number, and none is needed.
        cmd.env("FAKE_BROWSER_AWAITS", sandbox.path("start")).env("DISPLAY", ":59999");
    });
    session.launch(1);
    drop(answer);
    session.stderr.wait_for("which now answers in");
    let urls = [&format!("http://localhost:{slow}"), "http://localhost:1/first", "http://localhost:1/second"];
    for url in &urls[1..] {
        let open = sandbox.path("cache/rembro/bin/rembro-open");
        assert!(sandbox.command(open).arg(url).status().unwrap().success());
    }
    (session, urls.map(String::from).to_vec())
}

#[test]
fn pages_wait_for_the_browser() {
    for browser in ["fake-chromium", "fake-firefox"] {
        for args in [&[][..], &["--remote", "--no-audio"]] {
            let sandbox = Sandbox::new();
            let (session, urls) = open_early(&sandbox, args, browser);
            fs::write(sandbox.path("start"), "").unwrap();
            let launched = session.launch(2);
            let pages: Vec<&String> = launched.iter().filter(|a| a.starts_with("http")).collect();
            assert_eq!(pages, urls.iter().collect::<Vec<_>>(), "{browser} {args:?}");
            assert_eq!(session.pages().len(), urls.len());
        }
    }
}

/// The sessions that `rembro run` starts for two links share a profile in this way.
#[test]
fn a_second_session_waits_for_the_first_ones_browser() {
    for browser in ["fake-chromium", "fake-firefox"] {
        let sandbox = Sandbox::new();
        let path = sandbox.path(browser);
        let start = |url| {
            let args = ["--browser", path.to_str().unwrap(), "--profile", "work", "exec:env", url];
            sandbox.rembro_with(&args, |cmd| {
                cmd.env("FAKE_BROWSER_AWAITS", sandbox.path("start"));
            })
        };
        let first = start("http://localhost:1/first");
        first.launch(1);
        let second = start("http://localhost:1/second");
        second.stderr.wait_for("to start its browser");
        fs::write(sandbox.path("start"), "").unwrap();
        first.wait_for_page("http://localhost:1/second");
    }
}

#[test]
fn a_session_ends_while_pages_wait() {
    let sandbox = Sandbox::new();
    let (mut session, _) = open_early(&sandbox, &[], "fake-chromium");
    session.signal("TERM");
    assert_eq!(session.exit().code(), Some(128 + 15));
    assert!(session.pages().is_empty(), "{:?}", session.pages());

    let sandbox = Sandbox::new();
    let (mut session, _) = open_early(&sandbox, &[], "fake-firefox");
    for pid in processes(sandbox.path("fake-firefox").to_str().unwrap()) {
        if pid != session.child.id() {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
    }
    assert_eq!(session.exit().code(), Some(128 + 15));
    assert!(session.pages().is_empty(), "{:?}", session.pages());
}

/// Runs the target in a network of its own, so that rembro can look at every port, with something
/// that listens on Kafka's port.
#[test]
fn ports_that_were_left_out_are_named_when_nothing_was_found() {
    let isolated = Command::new("unshare").args(["-rn", "ip", "link", "set", "lo", "up"]).output();
    if !isolated.is_ok_and(|o| o.status.success()) {
        eprintln!("skipped, since this user can't make a network of its own here");
        return;
    }
    let sandbox = Sandbox::new();
    let serve = r#"$s = IO::Socket::INET->new(LocalAddr => "127.0.0.1:9092", Listen => 9) or die;
        $p = getppid; sleep 1 while getppid == $p"#;
    let serve = sandbox.script("serve", serve);
    let inside = format!(
        "#!/bin/sh\nip link set lo up\nperl -MIO::Socket {serve} >/dev/null 2>&1 &\n\
         until grep -q 0100007F:2384 /proc/net/tcp; do sleep 0.05; done\nexec \"$@\"\n"
    );
    let inside = sandbox.script("inside", &inside);
    let target = sandbox.script("target", &format!("#!/bin/sh\nexec unshare -rn {inside} \"$@\"\n"));
    let session = sandbox.rembro(&[&format!("exec:{target}")]);
    session.stderr.wait_for("no HTTP servers are listening");
    session.stderr.wait_for("did not ask port 9092, ");
    session.stderr.wait_for("pass --ports 9092");
    session.launch(1);
}
