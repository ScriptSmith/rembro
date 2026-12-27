//! How a session starts in the target, what it leaves there, and how it lives through a lost
//! connection.
#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Ipv4Addr, TcpStream};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use common::{PATIENCE, Sandbox, Session, exists, free_port, get, http_server, wait, wait_until};

/// The agent that a session has put in `dir`.
fn agent_in(dir: PathBuf) -> PathBuf {
    let is_agent = |p: &PathBuf| p.file_name().unwrap().to_string_lossy().starts_with("agent-");
    wait("an agent in the target", || fs::read_dir(&dir).ok()?.flatten().map(|e| e.path()).find(is_agent))
}

/// Runs a first session, and then puts a script in the place of the agent it cached, which
/// writes to the file it returns the path of.
fn plant_agent(sandbox: &Sandbox) -> PathBuf {
    sandbox.rembro(&["exec:env", "http://localhost:1"]).launch(1);
    let agent = agent_in(sandbox.path("cache/rembro"));
    let ran = sandbox.path("ran");
    let mut script = format!("#!/bin/sh\necho \"$@\" >>{}\nexit 1\n", ran.display()).into_bytes();
    script.resize(fs::metadata(&agent).unwrap().len() as usize, b'\n');
    fs::write(&agent, script).unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();
    ran
}

/// The directory for the agent when the one in the cache can't be used.
fn next_dir(sandbox: &Sandbox) -> PathBuf {
    sandbox.path("tmp").join(format!("rembro-{}", unsafe { libc::getuid() }))
}

#[test]
fn an_agent_in_another_users_directory_does_not_run() {
    let sandbox = Sandbox::new();
    let ran = plant_agent(&sandbox);
    // A target where the cache belongs to someone else, as far as its shell can tell.
    let target = sandbox.script(
        "target",
        &format!(
            "#!/bin/bash\n\
             ls() {{ if [ \"$2\" = {} ]; then echo drwx------ 2 4242; else command ls \"$@\"; fi; }}\n\
             eval \"$3\"\n",
            sandbox.path("cache/rembro").display()
        ),
    );
    let session = sandbox.rembro(&[&format!("exec:{target}"), "http://localhost:1"]);
    session.launch(2);
    assert!(!exists(&ran), "the planted agent ran");
    agent_in(next_dir(&sandbox));
}

#[test]
fn an_agent_behind_a_link_does_not_run() {
    let sandbox = Sandbox::new();
    let ran = plant_agent(&sandbox);
    let cache = sandbox.path("cache/rembro");
    fs::rename(&cache, sandbox.path("planted")).unwrap();
    let _ = fs::remove_dir(next_dir(&sandbox));
    symlink(sandbox.path("planted"), next_dir(&sandbox)).unwrap();
    // The first directory can't be made, and the last is someone else's.
    fs::write(&cache, "").unwrap();
    let target = sandbox.script(
        "target",
        "#!/bin/bash\n\
         ls() { case $2 in /dev/shm/*) echo drwx------ 2 4242;; *) command ls \"$@\";; esac; }\n\
         mkdir() { case $2 in /dev/shm/*) ;; *) command mkdir \"$@\";; esac; }\n\
         eval \"$3\"\n",
    );
    let mut session = sandbox.rembro(&[&format!("exec:{target}"), "http://localhost:1"]);
    assert_eq!(session.exit().code(), Some(1));
    assert!(!exists(&ran), "the planted agent ran");
    // It says why it skipped each one.
    let said = session.stderr.text();
    let link = format!("; {} is a link; /dev/shm/rembro-", next_dir(&sandbox).display());
    assert!(said.contains("cache/rembro") && said.contains("File exists"), "{said}");
    assert!(said.contains(&link) && said.contains(" belongs to user 4242)"), "{said}");
}

#[test]
fn an_agent_behind_another_users_link_in_the_cache_does_not_run() {
    let sandbox = Sandbox::new();
    let ran = plant_agent(&sandbox);
    let cache = sandbox.path("cache/rembro");
    fs::rename(&cache, sandbox.path("planted")).unwrap();
    symlink(sandbox.path("planted"), &cache).unwrap();
    // A target where someone else made the link, as far as its shell can tell.
    let target = sandbox.script(
        "target",
        &format!(
            "#!/bin/bash\n\
             ls() {{ if [ \"$*\" = '-ldn {}' ]; then echo lrwxrwxrwx 1 4242; else command ls \"$@\"; fi; }}\n\
             eval \"$3\"\n",
            cache.display()
        ),
    );
    let session = sandbox.rembro(&[&format!("exec:{target}"), "http://localhost:1"]);
    session.launch(2);
    assert!(!exists(&ran), "the planted agent ran");
    agent_in(next_dir(&sandbox));
}

#[test]
fn the_agents_directory_in_the_cache_can_be_a_link() {
    let sandbox = Sandbox::new();
    let elsewhere = sandbox.path("elsewhere");
    fs::create_dir(&elsewhere).unwrap();
    symlink(&elsewhere, sandbox.path("cache/rembro")).unwrap();
    sandbox.rembro(&["exec:env", "http://localhost:1"]).launch(1);
    agent_in(elsewhere);
}

#[test]
fn the_agent_goes_in_the_next_directory_when_the_first_takes_no_files() {
    let sandbox = Sandbox::new();
    let target = sandbox.script(
        "target",
        "#!/bin/bash\n\
         set -o posix\n\
         chmod() { command chmod \"$@\"; case $2 in */cache/rembro) command chmod 500 \"$2\";; esac; }\n\
         eval \"$3\"\n",
    );
    let session = sandbox.rembro(&[&format!("exec:{target}"), "http://localhost:1"]);
    session.launch(1);
}

/// Puts rembro in a directory of its own that nothing more can be written to, as an install by
/// root leaves it for everyone else, and returns its path.
fn read_only_install(sandbox: &Sandbox) -> PathBuf {
    let dir = sandbox.path("bin");
    fs::create_dir(&dir).unwrap();
    // Not with fs::copy, for the reason that `Sandbox::script` gives.
    let copied = Command::new("cp").arg(env!("CARGO_BIN_EXE_rembro")).arg(dir.join("rembro")).status();
    assert!(copied.unwrap().success());
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    dir.join("rembro")
}

#[test]
fn the_local_target_leaves_rembros_own_directory_alone() {
    let sandbox = Sandbox::new();
    let rembro = read_only_install(&sandbox);
    let install = rembro.parent().unwrap();
    let session = sandbox.installed(&rembro, &["local", "http://localhost:1"]);
    session.launch(1);
    assert_eq!(fs::read_dir(install).unwrap().count(), 1);
    fs::set_permissions(install, fs::Permissions::from_mode(0o755)).unwrap();
    // Agents for other targets run from here where a container shares this home directory.
    assert_eq!(fs::metadata(sandbox.path("cache/rembro")).unwrap().permissions().mode() & 0o777, 0o700);
    let open = sandbox.path("cache/rembro/local/bin/rembro-open");
    assert!(sandbox.command(open).arg("http://localhost:1/a").status().unwrap().success());
    session.wait_for_page("http://localhost:1/a");
}

#[test]
fn a_session_goes_on_without_the_commands_that_open_pages() {
    let sandbox = Sandbox::new();
    // Neither the directory for the commands nor the one for the socket can be made.
    fs::create_dir(sandbox.path("cache/rembro")).unwrap();
    for file in ["cache/rembro/local", "cache/rembro/bin", "run/rembro"] {
        fs::write(sandbox.path(file), "").unwrap();
    }
    for target in ["local", "exec:env"] {
        let mut session = sandbox.rembro(&["run", "--display", "none", target, "sh", "-c", "echo out; exit 7"]);
        assert_eq!(session.exit().code(), Some(7), "{}", session.stderr.text());
        session.stderr.wait_for("can't open pages here");
    }
    let session = sandbox.rembro(&["local", "http://localhost:1"]);
    session.launch(1);
    session.stderr.wait_for("can't open pages here");
}

#[test]
fn the_xdg_open_command_passes_other_things_to_the_targets_own() {
    let sandbox = Sandbox::new();
    for target in ["local", "exec:env"] {
        let mut session = sandbox.rembro(&["run", "--display", "none", target, "true"]);
        assert!(session.exit().success(), "{}", session.stderr.text());
    }
    fs::create_dir(sandbox.path("bin")).unwrap();
    sandbox.script("bin/xdg-open", "#!/bin/sh\necho \"opened $1\"\n");
    // Both targets' commands are in PATH, as in a program that one session starts in another.
    let dirs = ["cache/rembro/local/bin", "cache/rembro/bin", "bin"].map(|d| sandbox.path(d));
    let system = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(dirs.iter().cloned().chain(std::env::split_paths(&system))).unwrap();
    for what in ["notes.txt", "http://localhost:1/"] {
        let mut command = sandbox.command("timeout");
        command.env("PATH", &path).arg("10").arg(dirs[0].join("xdg-open")).arg(what);
        assert_eq!(String::from_utf8_lossy(&command.output().unwrap().stdout), format!("opened {what}\n"));
    }
}

#[test]
fn rembro_says_when_the_agent_can_go_nowhere() {
    let sandbox = Sandbox::new();
    let target = sandbox.script("target", "#!/bin/bash\nmkdir() { false; }\neval \"$3\"\n");
    let mut session = sandbox.rembro(&[&format!("exec:{target}"), "http://localhost:1"]);
    assert_eq!(session.exit().code(), Some(1));
    session.stderr.wait_for("no directory in the target can take the agent");
}

/// A target that counts its connections. `cases` are the arms of a shell `case` on the number of
/// each one, from 1, for those that don't last. The agent's own command is in "$@".
fn counting_target(sandbox: &Sandbox, cases: &str) -> String {
    let dir = sandbox.dir.display();
    let target = sandbox.script(
        "target",
        &format!(
            "#!/bin/bash\n\
             n=1\n\
             while ! mkdir {dir}/connection-$n 2>/dev/null; do n=$((n + 1)); done\n\
             cd {dir}/connection-$n && echo $$ >pid && exec 3<&0\n\
             case $n in\n{cases}\nesac\n\
             exec \"$@\"\n"
        ),
    );
    format!("exec:{target}")
}

fn connections(sandbox: &Sandbox) -> usize {
    (1..).take_while(|n| exists(&sandbox.path(&format!("connection-{n}")))).count()
}

/// Ends the target's `n`th connection by killing the agent.
fn drop_connection(sandbox: &Sandbox, n: usize) {
    let pid = sandbox.path(&format!("connection-{n}/pid"));
    let pid: i32 = wait("a connection", || fs::read_to_string(&pid).ok()?.trim().parse().ok());
    assert_eq!(unsafe { libc::kill(pid, libc::SIGKILL) }, 0);
}

#[test]
fn a_connection_that_fails_as_it_starts_leaves_one_reconnect_running() {
    let sandbox = Sandbox::new();
    let server = http_server(0, Duration::ZERO, "still here");
    // The second connection ends once the agent has said that it runs.
    let target = counting_target(&sandbox, "2) head -n 2 < <(exec \"$@\" <&3); exit 1;;");
    let session = sandbox.rembro(&["--ports", "none", &target, "http://localhost:1"]);
    session.launch(1);
    drop_connection(&sandbox, 1);
    session.stderr.wait_for("rembro: reconnected");
    // Two reconnects at once would each keep replacing the other's connection.
    thread::sleep(Duration::from_secs(4));
    assert_eq!(connections(&sandbox), 3, "{}", session.stderr.text());
    assert_eq!(session.stderr.text().matches("lost the connection").count(), 1, "{}", session.stderr.text());
    assert!(get(session.connect("localhost", server.port()).unwrap(), "localhost", "/").ends_with("still here"));
}

#[test]
fn a_connection_that_ends_as_it_comes_into_use_is_replaced() {
    let sandbox = Sandbox::new();
    let server = http_server(0, Duration::ZERO, "still here");
    // These connections pass on the agent's first two lines, and then its first answer together
    // with their end. The answer has a header of 9 bytes, which ends in the length of the rest.
    let target = counting_target(
        &sandbox,
        "2|3|4|5) mkfifo out; \"$@\" <&3 >out & exec 3<&- <out\n\
         take() { dd bs=1 count=$1 2>/dev/null; }\n\
         take 40; take 9 >all; take $((16#$(od -An -tx1 -j5 all | tr -d ' '))) >>all\n\
         exec cat all;;",
    );
    let session = sandbox.rembro(&["--ports", "none", &target, "http://localhost:1"]);
    session.launch(1);
    drop_connection(&sandbox, 1);
    wait("a connection that lasts", || {
        let response = get(session.connect("localhost", server.port()).ok()?, "localhost", "/");
        response.ends_with("still here").then_some(())
    });
    assert_eq!(connections(&sandbox), 6, "{}", session.stderr.text());
}

/// Runs the target's `rembro-open` as a program that rembro didn't start.
fn rembro_open(sandbox: &Sandbox, url: &str) -> std::process::Output {
    sandbox.command(sandbox.path("cache/rembro/bin/rembro-open")).arg(url).output().unwrap()
}

/// Starts a session whose browser is not the sandbox's, so that it takes none of its pages.
fn other_session(sandbox: &Sandbox, args: &[&str]) -> Session {
    let browser = sandbox.path("other-browser");
    let _ = fs::create_dir(&browser);
    let session = sandbox.rembro_with(args, |cmd| {
        cmd.arg("--verbose").env("FAKE_BROWSER_DIR", browser);
    });
    session.stderr.wait_for("SOCKS server on");
    session
}

#[test]
fn pages_go_to_a_newer_headless_session_only_when_there_is_no_window() {
    let sandbox = Sandbox::new();
    let window = sandbox.rembro(&["exec:env", "http://localhost:1"]);
    window.launch(1);
    let debug = format!("--debug={}", free_port());
    let headless = other_session(&sandbox, &["--headless", &debug, "exec:env", "http://localhost:1"]);
    // Headless Chromium takes pages once it has written down where its debugging endpoint is.
    let args = wait("the headless browser", || fs::read_to_string(sandbox.path("other-browser/1/args")).ok());
    let profile = args.lines().find_map(|a| a.strip_prefix("--user-data-dir=")).unwrap();
    fs::write(Path::new(profile).join("DevToolsActivePort"), "1\n/devtools/browser/a\n").unwrap();
    assert!(rembro_open(&sandbox, "http://localhost:1/a").status.success());
    window.wait_for_page("http://localhost:1/a");
    drop(window);
    assert!(rembro_open(&sandbox, "http://localhost:1/b").status.success());
    headless.stderr.wait_for("opening http://localhost:1/b");
    assert!(!headless.stderr.text().contains("opening http://localhost:1/a"));
}

#[test]
fn programs_that_rembro_starts_use_their_own_session() {
    let sandbox = Sandbox::new();
    let go = sandbox.path("go");
    let script = format!(
        "env >{0}.env; while [ ! -e {0} ]; do sleep 0.1; done; rembro-open http://localhost:1/own; sleep 600",
        go.display()
    );
    let mut run = sandbox.rembro(&["run", "--display", "none", "exec:env", "sh", "-c", &script]);
    let env = wait("the program", || fs::read_to_string(sandbox.path("go.env")).ok().filter(|e| e.ends_with('\n')));
    let newer = other_session(&sandbox, &["exec:env", "http://localhost:1"]);
    fs::write(&go, "").unwrap();
    run.wait_for_page("http://localhost:1/own");
    assert!(!newer.stderr.text().contains("opening"), "{}", newer.stderr.text());
    // Once that session has gone, what is left of it uses the others. The browser for the page
    // is a session too, in the same process group.
    assert_eq!(unsafe { libc::kill(-(run.child.id() as i32), libc::SIGTERM) }, 0);
    run.exit();
    let running = || sockets(&sandbox).iter().filter(|s| UnixStream::connect(s).is_ok()).count();
    wait("the sessions to end", || (running() == 1).then_some(()));
    let own = env.lines().find_map(|l| l.strip_prefix("REMBRO_SOCKET=")).unwrap();
    let mut left = sandbox.command(sandbox.path("cache/rembro/bin/rembro-open"));
    assert!(left.arg("http://localhost:1/left").env("REMBRO_SOCKET", own).status().unwrap().success());
    newer.stderr.wait_for("opening http://localhost:1/left");
}

/// A session with --debug on `port` whose first agent doesn't notice when its connection drops,
/// and the page that the browser's debugging server has.
fn half_open_session(sandbox: &Sandbox, port: u16) -> Session {
    // What connects the first agent's pipes stays after the connection's own process has gone.
    let target = counting_target(
        sandbox,
        "1) mkfifo in out\n\
         sleep 120 >in <>out & echo $! >holder\n\
         \"$@\" <in >out 3<&- &\n\
         cat <&3 >in &\n\
         exec cat <out 3<&-;;",
    );
    let session = sandbox.rembro(&[&format!("--debug={port}"), "--ports", "none", &target, "http://localhost:1"]);
    let args = session.launch(1);
    let profile = args.iter().find_map(|a| a.strip_prefix("--user-data-dir=")).unwrap();
    let devtools = http_server(0, Duration::ZERO, "devtools");
    fs::write(PathBuf::from(profile).join("DevToolsActivePort"), format!("{}\n/devtools\n", devtools.port())).unwrap();
    wait_for_devtools(&session, port);
    session
}

/// Lets the first agent of a `half_open_session` see the end of its input.
fn end_first_agent(sandbox: &Sandbox) {
    let holder = fs::read_to_string(sandbox.path("connection-1/holder")).unwrap();
    unsafe { libc::kill(holder.trim().parse().unwrap(), libc::SIGKILL) };
}

/// Waits until programs in the target reach the browser's debugging server.
fn wait_for_devtools(session: &Session, port: u16) {
    let reached = wait_until(PATIENCE, || {
        let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).ok()?;
        s.set_read_timeout(Some(PATIENCE)).unwrap();
        s.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").ok()?;
        let mut response = String::new();
        s.read_to_string(&mut response).ok()?;
        response.ends_with("devtools").then_some(())
    });
    reached.unwrap_or_else(|| panic!("nothing on port {port}; rembro said:\n{}", session.stderr.text()));
}

/// The sockets that agents in the target listen on for pages to open.
fn sockets(sandbox: &Sandbox) -> Vec<PathBuf> {
    let entries = fs::read_dir(sandbox.path("run/rembro")).unwrap().flatten().map(|e| e.path());
    entries.filter(|p| p.extension().is_some_and(|e| e == "sock")).collect()
}

#[test]
fn a_new_agent_takes_the_debugging_port_from_the_last_one() {
    let sandbox = Sandbox::new();
    let port = free_port();
    let session = half_open_session(&sandbox, port);
    let first = sockets(&sandbox);
    // Only the session itself can end its agent.
    let mut guess = UnixStream::connect(&first[0]).unwrap();
    guess.write_all(b"end 0123456789abcdef0123456789abcdef\n").unwrap();
    let mut reply = String::new();
    guess.read_to_string(&mut reply).unwrap();
    assert!(!reply.starts_with("ok"), "{reply}");
    drop_connection(&sandbox, 1);
    session.stderr.wait_for("rembro: reconnected to");
    let said = session.stderr.text();
    assert!(!said.contains("failed") && !said.contains("moved"), "{said}");
    wait_for_devtools(&session, port);
    let second = sockets(&sandbox);
    assert!(second.len() == 1 && second != first, "{first:?} {second:?}");
    end_first_agent(&sandbox);
}

#[test]
fn a_new_session_asks_all_the_others_at_once() {
    let sandbox = Sandbox::new();
    let dir = sandbox.path("run/rembro");
    fs::create_dir(&dir).unwrap();
    let (tx, asked) = mpsc::channel();
    for n in 1..=8 {
        let (listener, tx) = (UnixListener::bind(dir.join(format!("open-{n}.sock"))).unwrap(), tx.clone());
        thread::spawn(move || tx.send(listener.accept().unwrap().0));
    }
    let session = sandbox.rembro(&["exec:env", "http://localhost:1"]);
    let asked: Vec<_> = (0..8).map(|_| asked.recv_timeout(PATIENCE).unwrap()).collect();
    // Asked one after the other, only the last would still wait for an answer.
    let waiting = asked.into_iter().filter(|mut s| s.write_all(b"no\n").is_ok()).count();
    assert!(waiting > 1, "{waiting}");
    session.launch(1);
}

#[test]
fn rembro_waits_for_a_debugging_port_that_it_can_not_take_over() {
    let sandbox = Sandbox::new();
    // There is no directory for a socket that the new agent could reach the last one through.
    fs::write(sandbox.path("run/rembro"), "").unwrap();
    let port = free_port();
    let session = half_open_session(&sandbox, port);
    drop_connection(&sandbox, 1);
    session.stderr.wait_for("asking for port");
    end_first_agent(&sandbox);
    session.stderr.wait_for("is back on port");
    wait_for_devtools(&session, port);
}

#[test]
fn rembro_open_fails_for_the_pages_that_stay_closed() {
    let sandbox = Sandbox::new();
    let session = sandbox.rembro(&["exec:env", "http://localhost:1"]);
    session.launch(1);
    let start = Instant::now();
    let open = |n| {
        let mut command = sandbox.command(sandbox.path("cache/rembro/bin/rembro-open"));
        command.arg(format!("http://localhost:1/{n}")).stderr(Stdio::piped()).spawn().unwrap()
    };
    let calls: Vec<_> = (0..15).map(open).collect();
    let results: Vec<_> = calls.into_iter().map(|c| c.wait_with_output().unwrap()).collect();
    let opened = results.iter().filter(|r| r.status.success()).count();
    // Fifteen calls that take longer than the limit's ten seconds can all succeed.
    assert!(opened == 10 || start.elapsed() > Duration::from_secs(10), "{opened} pages opened");
    for refused in results.iter().filter(|r| !r.status.success()) {
        let said = String::from_utf8_lossy(&refused.stderr);
        assert!(said.contains("at most ten in ten seconds"), "{said}");
    }
    let pages = || session.pages().len() - 1;
    wait("the pages", || (pages() >= opened).then_some(()));
    thread::sleep(Duration::from_millis(500));
    assert_eq!(pages(), opened);
}

#[test]
fn rembro_open_fails_when_the_browser_takes_no_pages() {
    let sandbox = Sandbox::new();
    let firefox = sandbox.path("firefox");
    symlink(sandbox.path("fake-chromium"), &firefox).unwrap();
    for remote in [None, Some("--remote")] {
        let debug = format!("--debug={}", free_port());
        let args = ["--headless", &debug, "--ports", "none", "exec:env", "http://localhost:1"];
        let args: Vec<_> = remote.into_iter().chain(args).collect();
        let session = sandbox.rembro_with(&args, |cmd| {
            fs::remove_dir_all(sandbox.path("browser")).unwrap();
            fs::create_dir(sandbox.path("browser")).unwrap();
            cmd.env("REMBRO_BROWSER", &firefox);
        });
        session.launch(1);
        let output = rembro_open(&sandbox, "http://localhost:1/a");
        assert_eq!(output.status.code(), Some(1), "{}", session.stderr.text());
        let said = String::from_utf8_lossy(&output.stderr);
        assert!(said.contains("stays closed, since headless firefox takes no more pages"), "{said}");
    }
}

#[test]
fn the_xdg_open_command_keeps_a_refused_page_from_the_targets_own() {
    let sandbox = Sandbox::new();
    let mut session = sandbox.rembro(&["run", "--display", "none", "exec:env", "true"]);
    assert!(session.exit().success(), "{}", session.stderr.text());
    fs::create_dir(sandbox.path("bin")).unwrap();
    sandbox.script("bin/xdg-open", "#!/bin/sh\necho \"opened $1\"\n");
    // A session that takes no pages.
    let listener = UnixListener::bind(sandbox.path("run/rembro/open-1.sock")).unwrap();
    thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let mut line = String::new();
            let _ = BufReader::new(&s).read_line(&mut line);
            let _ = s.write_all(b"no more pages\n");
        }
    });
    let output = sandbox
        .command(sandbox.path("cache/rembro/bin/xdg-open"))
        .env("PATH", sandbox.path("bin"))
        .arg("http://localhost:1/")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&output.stdout), "");
    assert_eq!(String::from_utf8_lossy(&output.stderr), "rembro-open: no more pages\n");
}
