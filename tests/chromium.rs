//! Sessions with a real headless Chromium. They need one installed, so they run only with
//! `cargo test --test chromium -- --ignored`. REMBRO_TEST_CHROMIUM names the browser, as
//! --browser does, and `chromium` is the default.
#![cfg(target_os = "linux")]

mod common;

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Sandbox, Session, free_port, http_server, listen, read_request, respond, wait};

/// Starts a headless Chromium that shows `url`, and returns the port in the target that drives it.
fn headless(sandbox: &Sandbox, target: &str, options: &[&str], url: &str) -> (Session, u16) {
    let port = free_port();
    let browser = std::env::var("REMBRO_TEST_CHROMIUM").unwrap_or_else(|_| "chromium".into());
    let debug = format!("--debug={port}");
    let mut args = vec!["--browser", &browser, "--headless", &debug];
    args.extend(options);
    args.extend([target, url]);
    (sandbox.rembro(&args), port)
}

/// What the browser's debugging endpoint answers at `path`. It keeps connections open whatever
/// the request says, so this reads as much as the response's length says.
fn devtools(port: u16, path: &str) -> io::Result<String> {
    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n").as_bytes())?;
    let head = read_request(&mut s).to_ascii_lowercase();
    let length = head.lines().find_map(|l| l.strip_prefix("content-length:")?.trim().parse().ok());
    let mut body = vec![0u8; length.ok_or(io::ErrorKind::InvalidData)?];
    s.read_exact(&mut body)?;
    Ok(String::from_utf8_lossy(&body).into_owned())
}

/// The titles of the pages that the browser has open.
fn titles(port: u16) -> Vec<String> {
    let title = |line: &str| Some(line.trim().strip_prefix("\"title\": \"")?.strip_suffix("\",")?.to_string());
    devtools(port, "/json/list").unwrap_or_default().lines().filter_map(title).collect()
}

fn wait_for_title(session: &Session, port: u16, title: &str) {
    let found = common::wait_until(common::PATIENCE, || titles(port).iter().any(|t| t == title).then_some(()));
    found.unwrap_or_else(|| panic!("no {title:?} in {:?}; rembro said:\n{}", titles(port), session.stderr.text()));
}

#[test]
#[ignore = "needs Chromium"]
fn a_page_loads_and_a_program_drives_the_browser() {
    let sandbox = Sandbox::new();
    let first = http_server(0, Duration::ZERO, "<title>first page</title>");
    let second = http_server(0, Duration::ZERO, "<title>second page</title>");
    let url = format!("http://localhost:{}/", first.port());
    let (session, port) = headless(&sandbox, "exec:env", &[], &url);
    wait_for_title(&session, port, "first page");
    // rembro hands a headless browser more pages through its debugging endpoint.
    let open = sandbox.path("cache/rembro/bin/rembro-open");
    let url = format!("http://localhost:{}/", second.port());
    assert!(sandbox.command(open).arg(url).status().unwrap().success());
    wait_for_title(&session, port, "second page");
    let version = devtools(port, "/json/version").unwrap();
    assert!(version.contains("webSocketDebuggerUrl"), "{version}");
}

/// What a page finds when it runs `script`, an expression whose value it sends back as text.
fn page_finds(options: &[&str], script: &str) -> String {
    let sandbox = Sandbox::new();
    let found = Arc::new(Mutex::new(None));
    let (reports, script) = (found.clone(), script.to_string());
    let server = listen(0, move |mut s| {
        let request = read_request(&mut s);
        match request.split(' ').nth(1).and_then(|path| path.strip_prefix("/found?")) {
            Some(value) => {
                *reports.lock().unwrap() = Some(value.to_string());
                respond(&mut s, "");
            }
            None => respond(
                &mut s,
                &format!("<script>(async () => fetch('/found?' + encodeURIComponent(await ({script}))))()</script>"),
            ),
        }
    });
    let (_session, _) = headless(&sandbox, "exec:env", options, &format!("http://localhost:{}/", server.port()));
    wait("the page to report", || found.lock().unwrap().clone())
}

#[test]
#[ignore = "needs Chromium"]
fn stealth_hides_automation() {
    let script = "[navigator.webdriver, navigator.userAgent.includes('Headless')].join()";
    assert_eq!(page_finds(&[], script), "true%2Ctrue");
    assert_eq!(page_finds(&["--stealth"], script), "false%2Cfalse");
}
