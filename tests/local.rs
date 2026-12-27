//! The local target, whose browser uses this machine's network as it is, and names that mean
//! loopback in any target.
#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::net::{Ipv6Addr, TcpListener};
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use common::{PATIENCE, Sandbox, free_port, get, http_server, listen, processes, read_request, respond, wait};

/// An HTTP server on [::1], if this machine has that address.
fn http_server_v6(port: u16, body: &'static str) -> Option<u16> {
    let l = TcpListener::bind((Ipv6Addr::LOCALHOST, port)).ok()?;
    let port = l.local_addr().unwrap().port();
    thread::spawn(move || {
        for mut s in l.incoming().flatten() {
            read_request(&mut s);
            respond(&mut s, body);
        }
    });
    Some(port)
}

#[test]
fn names_under_localhost_are_the_targets_loopback() {
    let sandbox = Sandbox::new();
    let both = http_server(0, Duration::ZERO, "on 127.0.0.1").port();
    // Some systems' resolvers know these names, and give ::1 first.
    http_server_v6(both, "on ::1");
    let only_v6 = http_server_v6(0, "on ::1");
    let session = sandbox.rembro(&["exec:env", "--ports", "none", "http://localhost:1"]);
    for host in ["localhost", "localhost.", "app.localhost", "a.b.LOCALHOST", "app.localhost."] {
        let page = |port| get(session.connect(host, port).unwrap(), host, "/");
        assert!(page(both).ends_with("on 127.0.0.1"), "{host}");
        if let Some(port) = only_v6 {
            assert!(page(port).ends_with("on ::1"), "{host}");
        }
    }
}

/// The stand-in browser under another name, which is how rembro tells what kind it is.
fn browser(sandbox: &Sandbox, name: &str) -> String {
    let path = sandbox.path(name);
    fs::copy(sandbox.path("fake-chromium"), &path).unwrap();
    path.to_str().unwrap().to_string()
}

/// Makes the profile look open in a browser: the lock that Chromium leaves, naming a process
/// that is running.
fn open_in_chromium(profile: &Path) {
    let host = fs::read_to_string("/proc/sys/kernel/hostname").unwrap();
    symlink(format!("{}-{}", host.trim(), std::process::id()), profile.join("SingletonLock")).unwrap();
}

/// A directory with something in it, so that rembro doesn't take it for a new profile.
fn own_profile(sandbox: &Sandbox, name: &str) -> PathBuf {
    let path = sandbox.path(name);
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("times.json"), "{}").unwrap();
    path
}

#[test]
fn the_local_target_gives_browsers_no_proxy() {
    for name in ["fake-chromium", "fake-firefox", "epiphany", "MiniBrowser", "pw_run.sh"] {
        let sandbox = Sandbox::new();
        let browser = if name == "fake-chromium" {
            sandbox.path(name).to_str().unwrap().to_string()
        } else {
            browser(&sandbox, name)
        };
        let session = sandbox.rembro(&["-v", "-b", &browser, "local", "http://localhost:1"]);
        let args = session.launch(1).join("\n");
        for flag in ["proxy", "--host-resolver-rules", "webrtc-ip-handling-policy", "MediaRouter"] {
            assert!(!args.contains(flag), "{name}: {args}");
        }
        let env = session.launch_env(1);
        assert!(env.contains(&format!("XDG_CONFIG_HOME={}\n", sandbox.path("config").display())), "{name}: {env}");
        assert!(!session.stderr.text().contains("WebRTC"), "{name}");
        assert!(!env.contains("GSETTINGS_BACKEND") && !env.contains("GIO_USE_PROXY_RESOLVER"), "{name}: {env}");
        if name == "fake-firefox" {
            let profile = args.lines().skip_while(|a| *a != "--profile").nth(1).unwrap();
            let user_js = fs::read_to_string(Path::new(profile).join("user.js")).unwrap();
            assert!(user_js.contains("browser.shell.checkDefaultBrowser"), "{user_js}");
            assert!(!user_js.contains("network.") && !user_js.contains("peerconnection"), "{user_js}");
        }
        assert!(!session.stderr.text().contains("SOCKS"), "{}", session.stderr.text());
    }
}

#[test]
fn epiphany_follows_the_proxy_without_asking_to_be_the_default() {
    let sandbox = Sandbox::new();
    let browser = browser(&sandbox, "epiphany");
    let session = sandbox.rembro(&["-b", &browser, "exec:env", "http://localhost:1"]);
    let env = session.launch_env(1);
    // glib takes no proxy from these settings on other desktops.
    for variable in ["GSETTINGS_BACKEND=keyfile", "GIO_USE_PROXY_RESOLVER=gnome", "XDG_CURRENT_DESKTOP=GNOME"] {
        assert!(env.lines().any(|l| l == variable), "{variable}: {env}");
    }
    let config = env.lines().find_map(|l| l.strip_prefix("XDG_CONFIG_HOME=")).unwrap();
    let settings = fs::read_to_string(Path::new(config).join("glib-2.0/settings/keyfile")).unwrap();
    assert!(settings.contains("[system/proxy/socks]\nhost='127.0.0.1'\n"), "{settings}");
    assert!(settings.contains("\n\n[org/gnome/epiphany]\nask-for-default=false\n"), "{settings}");
    session.stderr.wait_for("pages in it can use WebRTC from this machine");
}

#[test]
fn the_local_target_ignores_options_for_the_proxy() {
    let sandbox = Sandbox::new();
    // MiniBrowser can't do --loopback-only with a proxy, and needs none here.
    let browser = browser(&sandbox, "MiniBrowser");
    let session = sandbox.rembro(&["-b", &browser, "--loopback-only", "--target-proxy", "local", "http://localhost:1"]);
    session.launch(1);
    let said = session.stderr.text();
    let lines: Vec<&str> = said.lines().filter(|l| l.contains("--")).collect();
    assert_eq!(lines.len(), 1, "{said}");
    assert!(lines[0].ends_with("so rembro ignores --loopback-only and --target-proxy"), "{said}");
}

/// What rembro 0.4.1 put in a Firefox profile's user.js for the local target.
const USER_JS_041: &str = r#"// rembro begin: rewritten each time rembro starts this profile
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("browser.aboutwelcome.enabled", false);
user_pref("trailhead.firstrun.didSeeAboutWelcome", true);
user_pref("browser.startup.homepage_override.mstone", "ignore");
user_pref("datareporting.policy.dataSubmissionPolicyBypassNotification", true);
user_pref("toolkit.telemetry.reportingpolicy.firstRun", false);
user_pref("dom.min_background_timeout_value", 1000);
user_pref("dom.min_background_timeout_value_without_budget_throttling", 1000);
user_pref("dom.timeout.enable_budget_timer_throttling", true);
user_pref("network.proxy.allow_hijacking_localhost", true);
user_pref("network.proxy.failover_direct", false);
user_pref("network.proxy.type", 1);
user_pref("network.proxy.socks", "127.0.0.1");
user_pref("network.proxy.socks_port", 34295);
user_pref("network.proxy.socks_version", 5);
user_pref("network.proxy.socks_remote_dns", true);
user_pref("network.proxy.socks5_remote_dns", true);
user_pref("network.proxy.http", "");
user_pref("network.proxy.ssl", "");
user_pref("network.proxy.share_proxy_settings", false);
user_pref("network.proxy.no_proxies_on", "");
user_pref("network.trr.mode", 5);
user_pref("network.dns.disablePrefetch", true);
user_pref("network.http.http3.enable", false);
user_pref("media.peerconnection.ice.proxy_only_if_behind_proxy", true);
// rembro end
"#;

/// What Firefox 162 then kept of it in prefs.js, among its own prefs.
const PREFS_JS_041: &str = r#"// Mozilla User Preferences

user_pref("app.normandy.first_run", false);
user_pref("browser.aboutwelcome.enabled", false);
user_pref("browser.shell.checkDefaultBrowser", false);
user_pref("media.peerconnection.ice.proxy_only_if_behind_proxy", true);
user_pref("network.cookie.CHIPS.lastMigrateDatabase", 2);
user_pref("network.dns.disablePrefetch", true);
user_pref("network.http.http3.enable", false);
user_pref("network.proxy.allow_hijacking_localhost", true);
user_pref("network.proxy.failover_direct", false);
user_pref("network.proxy.socks", "127.0.0.1");
user_pref("network.proxy.socks_port", 34295);
user_pref("network.proxy.socks_remote_dns", true);
user_pref("network.proxy.type", 1);
user_pref("network.trr.mode", 5);
"#;

#[test]
fn a_kept_firefox_profile_loses_its_proxy() {
    let sandbox = Sandbox::new();
    let browser = browser(&sandbox, "fake-firefox");
    let profile = sandbox.path("data/rembro/profiles/local/fake-firefox/work");
    fs::create_dir_all(&profile).unwrap();
    for (file, text) in [("rembro-profile", ""), ("user.js", USER_JS_041), ("prefs.js", PREFS_JS_041)] {
        fs::write(profile.join(file), text).unwrap();
    }
    let session = sandbox.rembro(&["-b", &browser, "--profile", "work", "local", "http://localhost:1"]);
    session.launch(1);
    let user_js = fs::read_to_string(profile.join("user.js")).unwrap();
    assert!(!user_js.contains("network."), "{user_js}");
    assert_eq!(
        fs::read_to_string(profile.join("prefs.js")).unwrap(),
        "// Mozilla User Preferences\n\n\
         user_pref(\"app.normandy.first_run\", false);\n\
         user_pref(\"browser.aboutwelcome.enabled\", false);\n\
         user_pref(\"browser.shell.checkDefaultBrowser\", false);\n\
         user_pref(\"network.cookie.CHIPS.lastMigrateDatabase\", 2);\n"
    );
}

#[test]
fn a_firefox_profile_of_your_own_gets_its_settings_back() {
    let sandbox = Sandbox::new();
    let firefox = browser(&sandbox, "firefox");
    let profile = sandbox.path("home/.mozilla/firefox/me.default");
    fs::create_dir_all(&profile).unwrap();
    let ini = "[Profile0]\nName=default\nIsRelative=1\nPath=me.default\nDefault=1\n";
    fs::write(sandbox.path("home/.mozilla/firefox/profiles.ini"), ini).unwrap();
    let user_js = "user_pref(\"mine\", 1);\n";
    let prefs_js = "user_pref(\"network.proxy.type\", 1);\nuser_pref(\"browser.shell.checkDefaultBrowser\", true);\n";
    fs::write(profile.join("user.js"), user_js).unwrap();
    fs::write(profile.join("prefs.js"), prefs_js).unwrap();

    // Given as a path, it may be there by mistake.
    let path = profile.to_str().unwrap();
    let mut refused = sandbox.rembro(&["-b", &firefox, "--profile", path, "local", "http://localhost:1"]);
    assert_eq!(refused.exit().code(), Some(1));
    refused.stderr.wait_for("rembro did not create");
    assert!(!refused.stderr.text().contains("proxy"), "{}", refused.stderr.text());

    let mut session = sandbox.rembro(&["-b", &firefox, "--profile", "system", "local", "http://localhost:1"]);
    session.launch(1);
    // The profile's own proxy settings are this machine's, so the browser follows them.
    assert_eq!(fs::read_to_string(profile.join("prefs.js")).unwrap(), prefs_js);
    let changed = fs::read_to_string(profile.join("user.js")).unwrap();
    assert!(changed.starts_with(user_js) && changed.contains("checkDefaultBrowser"), "{changed}");
    // Firefox copies user.js into prefs.js.
    fs::write(profile.join("prefs.js"), prefs_js.replace("Browser\", true", "Browser\", false")).unwrap();
    session.signal("TERM");
    session.exit();
    assert_eq!(fs::read_to_string(profile.join("user.js")).unwrap(), user_js);
    assert_eq!(fs::read_to_string(profile.join("prefs.js")).unwrap(), prefs_js);
}

#[test]
fn pages_open_in_a_browser_of_your_own_only_for_the_local_target() {
    let sandbox = Sandbox::new();
    let profile = own_profile(&sandbox, "mine");
    open_in_chromium(&profile);
    let path = profile.to_str().unwrap();
    let mut refused = sandbox.rembro(&["--profile", path, "exec:env", "http://localhost:1"]);
    assert_eq!(refused.exit().code(), Some(1));
    refused.stderr.wait_for("would load from this machine's network instead of exec:env's");

    let session = sandbox.rembro(&["--profile", path, "local", "http://localhost:1"]);
    assert_eq!(session.launch(1).last().unwrap(), "http://localhost:1");
    session.stderr.wait_for("open in a browser that rembro did not start, so the pages open there");
    let mut files: Vec<_> = fs::read_dir(&profile).unwrap().map(|f| f.unwrap().file_name()).collect();
    files.sort();
    assert_eq!(files, ["SingletonLock", "times.json"]);
}

#[test]
fn a_profile_open_in_another_session_is_refused() {
    let sandbox = Sandbox::new();
    let profile = own_profile(&sandbox, "mine");
    let path = profile.to_str().unwrap();
    let other = sandbox.rembro(&["--profile", path, "exec:env", "http://localhost:1"]);
    other.launch(1);
    let lock = profile.join("SingletonLock");
    wait("the browser to lock its profile", || fs::read_link(&lock).ok());
    let mut refused = sandbox.rembro(&["--profile", path, "local", "http://localhost:2"]);
    assert_eq!(refused.exit().code(), Some(1));
    refused.stderr.wait_for("is open in a rembro session for exec:env");
    drop(other);

    // Someone started a browser by hand on a profile that rembro keeps.
    let _ = fs::remove_file(lock);
    open_in_chromium(&profile);
    fs::write(profile.join("rembro-profile"), "").unwrap();
    let mut refused = sandbox.rembro(&["--profile", path, "local", "http://localhost:2"]);
    assert_eq!(refused.exit().code(), Some(1));
    refused.stderr.wait_for("might not load from this machine's network");
}

/// Locks its profile as Chromium or Firefox does, with Firefox's sign that it has opened its
/// windows, and stays running with its arguments.
const BROWSER_THAT_LOCKS: &str = r#"#!/bin/sh
case $1 in
  --user-data-dir=*) ln -s "$(cat /proc/sys/kernel/hostname)-$$" "${1#*=}/SingletonLock" ;;
  *) : >"$2/.parentlock"
     echo '{"sessionstore-windows-restored":true}' >"$2/sessionCheckpoints.json"
     ln -s "127.0.0.1:+$$" "$2/lock" ;;
esac
exec sh -c 'sleep 600; :' "$@"
"#;

#[test]
fn a_browser_left_by_a_killed_session_is_refused() {
    for (name, lock) in [("own-chromium", "SingletonLock"), ("own-firefox", "lock")] {
        let sandbox = Sandbox::new();
        let profile = own_profile(&sandbox, "mine");
        let lock = profile.join(lock);
        let path = profile.to_str().unwrap();
        let browser = sandbox.script(name, BROWSER_THAT_LOCKS);
        let mut session =
            sandbox.rembro(&["-b", &browser, "--profile", path, "--force-profile", "exec:env", "http://localhost:1"]);
        let left = wait("the browser to lock its profile", || fs::read_link(&lock).ok());
        session.child.kill().unwrap();
        session.child.wait().unwrap();

        for target in ["local", "exec:env"] {
            let mut refused = sandbox.rembro(&["-b", &browser, "--profile", path, target, "http://localhost:2"]);
            assert_eq!(refused.exit().code(), Some(1), "{name}, {target}");
            refused.stderr.wait_for("still uses the proxy of a rembro session for exec:env, which was killed");
        }

        let group = left.to_str().unwrap().rsplit(['-', '+']).next().unwrap().to_string();
        assert!(Command::new("kill").args(["-s", "KILL", "--", &format!("-{group}")]).status().unwrap().success());
        fs::remove_file(&lock).unwrap();
        if name == "own-chromium" {
            // The user's own browser, started since, has no proxy.
            open_in_chromium(&profile);
            let session = sandbox.rembro(&["--profile", path, "local", "http://localhost:2"]);
            assert_eq!(session.launch(1).last().unwrap(), "http://localhost:2");
        }
    }
}

#[test]
fn local_and_localhost_are_one_target() {
    let sandbox = Sandbox::new();
    let first = sandbox.rembro(&["--profile", "work", "local", "http://localhost:1"]);
    first.launch(1);
    open_in_chromium(&sandbox.path("data/rembro/profiles/local/fake-chromium/work"));
    let mut second = sandbox.rembro(&["--profile", "work", "localhost", "http://localhost:2"]);
    assert_eq!(second.launch(2).last().unwrap(), "http://localhost:2");
    assert!(second.exit().success());
}

#[test]
fn the_local_target_opens_servers_and_links() {
    let sandbox = Sandbox::new();
    let port = http_server(0, Duration::ZERO, "a server here").port();
    let session = sandbox.rembro(&["local", "--ports", &port.to_string()]);
    session.wait_for_page(&format!("http://localhost:{port}"));
    drop(session);

    let sandbox = Sandbox::new();
    let link = format!("http://localhost:{port}/link");
    let script = format!("rembro-open {link}; sleep 600");
    let mut session = sandbox.rembro(&["run", "--display", "none", "local", "sh", "-c", &script]);
    let args = session.launch(1);
    assert_eq!(args.last().unwrap(), &link);
    assert!(!args.iter().any(|a| a.contains("proxy")), "{args:?}");
    // The rembro that opened the link outlives `rembro run`, and is in its process group.
    let group = format!("-{}", session.child.id());
    assert!(Command::new("kill").args(["-s", "TERM", "--", &group]).status().unwrap().success());
    session.exit();
    wait("the opened link's rembro to exit", || processes(&link).is_empty().then_some(()));
}

/// The real browser that `variable` names, or `name`.
fn real(variable: &str, name: &str) -> String {
    std::env::var(variable).unwrap_or_else(|_| name.into())
}

/// Opens a page at app.localhost in a real headless browser, and waits for what it reports.
/// `script` is an expression whose value it sends.
fn page_reports(browser: &str, target: &str, script: &'static str) -> String {
    let sandbox = Sandbox::new();
    let (report, wait) = mpsc::channel();
    let server = listen(0, move |mut s| {
        let request = read_request(&mut s);
        match request.split(' ').nth(1).and_then(|path| path.strip_prefix("/report?")) {
            Some(value) => {
                let _ = report.send(value.to_string());
                respond(&mut s, "");
            }
            None => respond(&mut s, &format!("<script>(async () => fetch('/report?' + await ({script})))()</script>")),
        }
    });
    let debug = format!("--debug={}", free_port());
    let url = format!("http://app.localhost:{}/", server.port());
    let session = sandbox.rembro(&["--browser", browser, "--headless", &debug, target, &url]);
    let found = wait.recv_timeout(PATIENCE);
    found.unwrap_or_else(|_| panic!("{url} did not load; rembro said:\n{}", session.stderr.text()))
}

#[test]
#[ignore = "needs Chromium"]
fn app_localhost_loads_in_chromium() {
    let chromium = real("REMBRO_TEST_CHROMIUM", "chromium");
    for target in ["local", "exec:env"] {
        assert_eq!(page_reports(&chromium, target, "location.hostname"), "app.localhost", "{target}");
    }
}

/// How many addresses WebRTC finds to send media from, in the page and in a frame that loads
/// nothing.
const CANDIDATES: &str = "(async () => {
  const frame = document.createElement('iframe');
  document.documentElement.append(frame);
  const found = [window, frame.contentWindow].map(where => new Promise(done => {
    const pc = new where.RTCPeerConnection();
    let found = 0;
    pc.onicecandidate = e => {
      if (!e.candidate) done(found);
      else if (e.candidate.candidate) found++;
    };
    pc.createDataChannel('');
    pc.setLocalDescription();
  }));
  return (await Promise.all(found)).join();
})()";

fn webrtc_goes_around_no_proxy(browser: &str) {
    assert_eq!(page_reports(browser, "exec:env", CANDIDATES), "0,0");
    let here = page_reports(browser, "local", CANDIDATES);
    assert!(here.split(',').all(|found| found != "0"), "{here}");
}

#[test]
#[ignore = "needs Chromium"]
fn webrtc_goes_around_no_proxy_in_chromium() {
    webrtc_goes_around_no_proxy(&real("REMBRO_TEST_CHROMIUM", "chromium"));
}

#[test]
#[ignore = "needs Firefox"]
fn webrtc_goes_around_no_proxy_in_firefox() {
    webrtc_goes_around_no_proxy(&real("REMBRO_TEST_FIREFOX", "firefox"));
}
