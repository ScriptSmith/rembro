//! `rembro run`: programs in the target, and what comes back from them.
#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::io::{BufRead, BufReader, PipeReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use common::{
    Output, PATIENCE, Sandbox, Session, free_port, listen, processes, read_request, respond, wait, wait_until,
};

/// Starts `rembro run` with a shell script as the program.
fn run(sandbox: &Sandbox, script: &str) -> Session {
    sandbox.rembro(&["run", "--display", "none", "exec:env", "sh", "-c", script])
}

/// Starts `rembro run` as `run` does, and returns its stdout as a pipe that only the test reads.
fn run_unread(sandbox: &Sandbox, script: &str) -> (Session, PipeReader) {
    let (reader, writer) = std::io::pipe().unwrap();
    let args = ["run", "--display", "none", "exec:env", "sh", "-c", script];
    let session = sandbox.rembro_with(&args, |cmd| {
        cmd.stdout(writer);
    });
    (session, reader)
}

fn agent(sandbox: &Sandbox) -> u32 {
    let path = sandbox.path("cache/rembro/agent-");
    // The shell that starts it runs `agent --check` first.
    let runs = |pid: &u32| fs::read(format!("/proc/{pid}/cmdline")).is_ok_and(|c| c.ends_with(b"\0agent\0"));
    wait("the agent", || processes(path.to_str().unwrap()).into_iter().find(runs))
}

/// The memory that a process has in use, in KiB.
fn memory(pid: u32) -> u64 {
    let status = fs::read_to_string(format!("/proc/{pid}/status")).unwrap();
    let line = status.lines().find_map(|l| l.strip_prefix("VmRSS:")).unwrap();
    line.trim().trim_end_matches(" kB").parse().unwrap()
}

/// Sends rembro a signal, and returns its status and how long it took to exit.
fn end(session: &mut Session, signal: &str) -> (Option<i32>, Duration) {
    session.signal(signal);
    let started = Instant::now();
    // It takes about a second, but a busy disk can delay the deletion of its files.
    let status = wait_until(Duration::from_secs(15), || session.child.try_wait().unwrap());
    let status = status.unwrap_or_else(|| panic!("rembro still runs {:?} after the signal", started.elapsed()));
    (status.code(), started.elapsed())
}

#[test]
fn output_and_status() {
    let sandbox = Sandbox::new();
    let mut session = run(&sandbox, "echo out; echo err >&2; exit 7");
    assert_eq!(session.exit().code(), Some(7));
    session.stdout.wait_for("out\n");
    session.stderr.wait_for("err\n");
    assert_eq!(session.stdout.text(), "out\n");
    assert_eq!(session.stderr.text(), "err\n");
}

#[test]
fn a_line_longer_than_a_frame() {
    let sandbox = Sandbox::new();
    let mut session = run(&sandbox, "head -c 3000000 /dev/zero | tr '\\0' x; echo; echo end");
    assert_eq!(session.exit().code(), Some(0), "{}", session.stderr.text());
    session.stdout.wait_for("\nend\n");
    let expected = format!("{}\nend\n", "x".repeat(3_000_000));
    assert!(session.stdout.text() == expected, "got {} bytes", session.stdout.bytes().len());
}

#[test]
fn bytes_that_are_not_text() {
    let sandbox = Sandbox::new();
    let mut data = vec![0u8; 100_000];
    fs::File::open("/dev/urandom").unwrap().read_exact(&mut data).unwrap();
    fs::write(sandbox.path("bytes"), &data).unwrap();
    let file = sandbox.path("bytes");
    let mut session = run(&sandbox, &format!("cat '{0}'; cat '{0}' >&2", file.display()));
    assert_eq!(session.exit().code(), Some(0));
    for (name, output) in [("stdout", &session.stdout), ("stderr", &session.stderr)] {
        wait(name, || (output.bytes().len() >= data.len()).then_some(()));
        assert!(output.bytes() == data, "{name} has {} bytes that differ", output.bytes().len());
    }
}

#[test]
fn a_prompt_without_a_newline() {
    let sandbox = Sandbox::new();
    let mut session = run(&sandbox, "printf 'Name: '; printf 'Password: ' >&2; exec sleep 600");
    session.stdout.wait_for("Name: ");
    session.stderr.wait_for("Password: ");
    assert!(session.running());
}

#[test]
fn stdout_and_stderr_stay_apart() {
    let sandbox = Sandbox::new();
    let mut session = run(&sandbox, "seq 1 200000 & seq 200001 400000 >&2; wait");
    assert_eq!(session.exit().code(), Some(0));
    let lines = |from: u32, to: u32| (from..=to).map(|n| format!("{n}\n")).collect::<String>();
    session.stdout.wait_for("\n200000\n");
    session.stderr.wait_for("\n400000\n");
    assert!(session.stdout.text() == lines(1, 200_000));
    assert!(session.stderr.text() == lines(200_001, 400_000));
}

#[test]
fn all_output_comes_before_the_exit() {
    let sandbox = Sandbox::new();
    let (mut session, reader) = run_unread(&sandbox, "head -c 10000000 /dev/zero; exit 3");
    // rembro can't exit while the pipe has no room for the rest.
    thread::sleep(Duration::from_secs(1));
    assert!(session.running());
    let output = Output::read(reader);
    assert_eq!(session.exit().code(), Some(3));
    wait("all the output", || (output.bytes().len() == 10_000_000).then_some(()));
}

#[test]
fn output_that_nobody_reads() {
    let sandbox = Sandbox::new();
    for to in ["", ">&2"] {
        // The text that yes prints also tells this one apart from others on the machine.
        let text = format!("{}{to}", sandbox.dir.display());
        let (_reader, writer) = std::io::pipe().unwrap();
        let script = format!("exec yes '{text}' {to}");
        let args = ["run", "--display", "none", "exec:env", "sh", "-c", &script];
        let mut session = sandbox.rembro_with(&args, |cmd| {
            cmd.stdout(writer.try_clone().unwrap()).stderr(writer);
        });
        let agent = agent(&sandbox);
        let command = format!("yes\0{text}\0");
        let yes = wait("yes", || processes(&command).first().copied());
        thread::sleep(Duration::from_secs(1));
        let used = || [memory(session.child.id()), memory(agent)];
        let before = used();
        thread::sleep(Duration::from_secs(3));
        let after = used();
        for i in 0..2 {
            assert!(after[i] < before[i] + 8 * 1024, "memory went from {before:?} to {after:?} KiB");
        }
        assert_eq!(end(&mut session, "TERM").0, Some(128 + 15));
        for pid in [yes, agent] {
            wait("the processes to end", || (!fs::exists(format!("/proc/{pid}")).unwrap()).then_some(()));
        }
    }
}

#[test]
fn a_signal_after_the_program_has_ended() {
    // rembro ends without its main thread after three seconds, and should not need that here. A
    // busy machine can be slow, though not every time.
    let prompt = (0..3).any(|_| {
        let sandbox = Sandbox::new();
        let (mut session, _reader) = run_unread(&sandbox, "head -c 1000000 /dev/zero; echo done >&2");
        session.stderr.wait_for("done\n");
        thread::sleep(Duration::from_secs(1));
        assert!(session.running());
        let (status, took) = end(&mut session, "INT");
        assert_eq!(status, Some(128 + 2));
        took < Duration::from_millis(2500)
    });
    assert!(prompt);
}

/// Stops an agent, as a target that no longer answers, until this is dropped.
struct Stopped(u32);

impl Stopped {
    fn new(pid: u32) -> Stopped {
        unsafe { libc::kill(pid as i32, libc::SIGSTOP) };
        Stopped(pid)
    }
}

impl Drop for Stopped {
    fn drop(&mut self) {
        unsafe { libc::kill(self.0 as i32, libc::SIGCONT) };
    }
}

#[test]
fn a_signal_while_the_agent_does_not_answer() {
    let sandbox = Sandbox::new();
    let mut session = run(&sandbox, "echo ready; exec sleep 600");
    session.stdout.wait_for("ready\n");
    let _stopped = Stopped::new(agent(&sandbox));
    let (status, took) = end(&mut session, "TERM");
    assert_eq!(status, Some(128 + 15));
    // The program gets its five seconds.
    assert!(took > Duration::from_millis(4500), "{took:?}");
}

#[test]
fn a_signal_during_a_call() {
    let sandbox = Arc::new(Sandbox::new());
    let (port, (tx, rx)) = (free_port(), mpsc::channel());
    let here = Arc::downgrade(&sandbox);
    // rembro waits for the agent, which looks whether this is an HTTP server.
    listen(port, move |_s| {
        let _ = tx.send(Stopped::new(agent(&here.upgrade().unwrap())));
        thread::sleep(PATIENCE);
    });
    let mut session = sandbox.rembro(&[&format!("--ports={port}"), "exec:env"]);
    let _stopped = rx.recv_timeout(PATIENCE).unwrap();
    assert_eq!(end(&mut session, "INT").0, Some(128 + 2));
    assert!(session.pages().is_empty());
}

#[test]
fn a_program_can_say_goodbye() {
    let sandbox = Sandbox::new();
    let script = "trap 'sleep 0.5; echo bye; exit 0' TERM; echo ready; while :; do sleep 0.1; done";
    let mut session = run(&sandbox, script);
    session.stdout.wait_for("ready\n");
    session.signal("TERM");
    assert_eq!(session.exit().code(), Some(128 + 15));
    session.stdout.wait_for("ready\nbye\n");
}

#[test]
fn a_program_can_finish_after_the_connection_ends() {
    let sandbox = Sandbox::new();
    let finished = sandbox.path("finished");
    // A closed pipe would end it with SIGPIPE: the agent takes the first line, and a later one fails.
    let bye = format!("for i in 1 2 3; do echo bye; echo bye >&2; sleep 0.1; done; : >'{}'; exit", finished.display());
    let mut session = run(&sandbox, &format!("trap \"{bye}\" TERM; echo ready; while :; do sleep 0.1; done"));
    session.stdout.wait_for("ready\n");
    session.signal("KILL");
    session.exit();
    wait("the program to finish", || finished.exists().then_some(()));
}

#[test]
fn a_closed_stdout_ends_the_program() {
    let sandbox = Sandbox::new();
    let (mut session, reader) = run_unread(&sandbox, "yes; echo \"yes exited with $?\" >&2; exit 4");
    let mut line = String::new();
    BufReader::new(reader).read_line(&mut line).unwrap();
    assert_eq!(line, "y\n");
    // As in a local pipe, yes gets SIGPIPE, and the rest of the program goes on.
    assert_eq!(session.exit().code(), Some(4));
    session.stderr.wait_for(&format!("yes exited with {}\n", 128 + 13));
    let (mut session, reader) = run_unread(&sandbox, "exec yes");
    drop(reader);
    assert_eq!(session.exit().code(), Some(128 + 13));
}

#[test]
fn quiet_output_does_not_block() {
    let sandbox = Sandbox::new();
    let script = "head -c 5000000 /dev/zero; head -c 5000000 /dev/zero >&2; exit 5";
    let mut session = sandbox.rembro(&["run", "--quiet", "--display", "none", "exec:env", "sh", "-c", script]);
    assert_eq!(session.exit().code(), Some(5));
    assert_eq!((session.stdout.text(), session.stderr.text()), (String::new(), String::new()));
}

#[test]
fn background_processes_keep_the_session_open() {
    let sandbox = Sandbox::new();
    let mut session = run(&sandbox, "(sleep 1; echo later) & echo now; exit 6");
    assert_eq!(session.exit().code(), Some(6));
    session.stdout.wait_for("later\n");
    assert_eq!(session.stdout.text(), "now\nlater\n");
}

#[test]
fn a_lost_connection_keeps_the_output_that_came() {
    let sandbox = Sandbox::new();
    let (mut session, reader) = run_unread(&sandbox, "head -c 900000 /dev/zero; echo done >&2; exec sleep 600");
    session.stderr.wait_for("done\n");
    thread::sleep(Duration::from_secs(1));
    let agent = agent(&sandbox);
    assert!(std::process::Command::new("kill").args(["-s", "KILL", &agent.to_string()]).status().unwrap().success());
    thread::sleep(Duration::from_millis(500));
    let output = Output::read(reader);
    assert_eq!(session.exit().code(), Some(1));
    session.stderr.wait_for("the connection to exec:env closed");
    wait("the output", || (output.bytes().len() == 900_000).then_some(()));
}

#[test]
fn installing_shows_output() {
    let sandbox = Sandbox::new();
    sandbox.script("npx", "#!/bin/sh\necho \"npx $*\"; printf 'no newline'; echo problem >&2; exit 3\n");
    let mut session = sandbox.rembro_with(&["install", "exec:env", "chromium"], |cmd| {
        let path = std::env::var("PATH").unwrap();
        cmd.env("PATH", format!("{}:{path}", sandbox.dir.display()));
    });
    assert_eq!(session.exit().code(), Some(3));
    session.stdout.wait_for("chromium\nno newline");
    session.stderr.wait_for("problem\n");
}

/// A browser in the target that prints its debugging endpoint in pieces after a very long line. It
/// writes a file once it has printed everything, and later launches do too. It locks its profile as
/// Chromium does, which is when it takes later pages.
const NOISY_BROWSER: &str = r#"#!/bin/sh
n=1
while ! (set -C; : >"$FAKE_BROWSER_DIR/.$n") 2>/dev/null; do n=$((n + 1)); done
mkdir "$FAKE_BROWSER_DIR/$n"
printf '%s\n' "$@" >"$FAKE_BROWSER_DIR/$n/args.tmp"
mv "$FAKE_BROWSER_DIR/$n/args.tmp" "$FAKE_BROWSER_DIR/$n/args"
if [ "$n" = 1 ]; then
  printf 'no newline'
  head -c 3000000 /dev/zero | tr '\0' x >&2
  printf '\nDevTools list' >&2; sleep 0.3; printf 'ening on ws://127.0.0.1:1/devtools/browser/a' >&2; sleep 0.3; echo b >&2
  echo 'DevTools listening on ws://127.0.0.1:1/another' >&2
  for arg; do
    case $arg in --user-data-dir=*) ln -s "$(uname -n)-$$" "${arg#*=}/SingletonLock" ;; esac
  done
else
  echo "launch $n"; head -c 3000000 /dev/zero | tr '\0' y >&2
fi
: >"$FAKE_BROWSER_DIR/$n/printed"
[ "$n" -gt 1 ] || exec sleep 600
"#;

#[test]
fn a_browser_in_the_target() {
    let endpoint = "  ws://127.0.0.1:1/devtools/browser/ab\n";
    for quiet in [false, true] {
        let sandbox = Sandbox::new();
        sandbox.script("fake-chromium", NOISY_BROWSER);
        let printed = |n: u32| {
            let file = sandbox.path(&format!("browser/{n}/printed"));
            wait(&format!("launch {n} to print"), || file.exists().then_some(()));
        };
        let debug = format!("--debug={}", free_port());
        let mut args = vec!["--remote", "--display", "none", "--no-audio", &debug, "exec:env", "http://localhost:1"];
        if quiet {
            args.insert(0, "--quiet");
        }
        let session = sandbox.rembro(&args);
        printed(1);
        session.stdout.wait_for(endpoint);
        // A page that a program there opens goes through another launch, whose output nobody wants.
        // rembro-open could choose another session on this machine, so this asks for it itself.
        let mut files = fs::read_dir(sandbox.path("run/rembro")).unwrap().flatten().map(|e| e.path());
        let socket = files.find(|p| p.extension().is_some_and(|e| e == "sock")).unwrap();
        UnixStream::connect(socket).unwrap().write_all(b"http://localhost:1/later\n").unwrap();
        session.wait_for_page("http://localhost:1/later");
        printed(2);
        let (stdout, stderr) = (session.stdout.text(), session.stderr.text());
        assert_eq!(stdout.matches("ws://").count(), 1, "{stdout}");
        assert!(!stdout.contains("launch 2") && !stderr.contains("yyy"));
        if quiet {
            assert!(!stdout.contains("no newline") && !stderr.contains("xxx"));
        } else {
            session.stdout.wait_for("no newline");
            session.stderr.wait_for("DevTools listening on ws://127.0.0.1:1/devtools/browser/ab\n");
            assert!(session.stderr.text().contains(&"x".repeat(3_000_000)));
        }
    }
}

#[test]
fn a_browser_whose_output_nobody_reads() {
    for (remote, message) in [(true, false), (true, true), (false, false), (false, true)] {
        let sandbox = Sandbox::new();
        // The second one hands its page to the first, as browsers do.
        let browser = "#!/bin/sh\ncd \"$FAKE_BROWSER_DIR\"\n[ ! -e started ] || exit 0\n: >started\nexec yes >&2\n";
        sandbox.script("fake-chromium", browser);
        let (_reader, writer) = std::io::pipe().unwrap();
        let port = free_port();
        let ports = format!("--ports={port}");
        let mut args = vec!["--watch", &ports, "exec:env", "http://localhost:1"];
        if remote {
            args.extend(["--remote", "--display=none", "--no-audio"]);
        }
        let mut session = sandbox.rembro_with(&args, |cmd| {
            cmd.stderr(writer);
        });
        wait("the browser", || sandbox.path("browser/started").exists().then_some(()));
        // By then rembro has also looked at which ports are in use.
        thread::sleep(Duration::from_secs(1));
        if message {
            // rembro says that it opens this one, and gets stuck on that.
            let (tx, probed) = mpsc::channel();
            listen(port, move |mut s| {
                read_request(&mut s);
                respond(&mut s, "hello");
                let _ = tx.send(());
            });
            probed.recv_timeout(PATIENCE).unwrap();
            thread::sleep(Duration::from_secs(1));
        }
        assert!(session.running());
        assert_eq!(end(&mut session, "TERM").0, Some(128 + 15));
        if !remote {
            let mut left = fs::read_dir(sandbox.path("tmp")).unwrap().flatten().map(|e| e.file_name());
            assert_eq!(left.find(|name| name.to_string_lossy().starts_with("rembro-profile-")), None);
        }
    }
}
