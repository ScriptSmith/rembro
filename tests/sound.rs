//! Sound from the target, and what programs there can reach on this machine's sound server and
//! Wayland compositor.
#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::{Arc, Mutex};
use std::thread;

use common::{PATIENCE, Sandbox, Session, wait};

const ERROR: u32 = 0;
const REPLY: u32 = 2;
const CREATE_PLAYBACK_STREAM: u32 = 3;
const CREATE_RECORD_STREAM: u32 = 5;
const AUTH: u32 = 8;
const DRAIN_PLAYBACK_STREAM: u32 = 12;
const GET_SINK_INFO_LIST: u32 = 22;
const GET_SOURCE_INFO_LIST: u32 = 24;
const LOAD_MODULE: u32 = 51;
const CONTROL: u32 = u32::MAX;

/// A frame of PulseAudio's protocol: its channel, and a command or sound.
type Frame = (u32, Vec<u8>);

fn write_frame(s: &mut UnixStream, channel: u32, data: &[u8]) -> io::Result<()> {
    let mut out = Vec::new();
    for n in [data.len() as u32, channel, 0, 0, 0] {
        out.extend(n.to_be_bytes());
    }
    out.extend(data);
    s.write_all(&out)
}

fn read_frame(s: &mut UnixStream) -> io::Result<Frame> {
    let mut head = [0u8; 20];
    s.read_exact(&mut head)?;
    let number = |at: usize| u32::from_be_bytes(head[at..at + 4].try_into().unwrap());
    let mut data = vec![0u8; number(0) as usize];
    s.read_exact(&mut data)?;
    Ok((number(4), data))
}

fn numbers(values: &[u32]) -> Vec<u8> {
    values.iter().flat_map(|v| [&b"L"[..], &v.to_be_bytes()].concat()).collect()
}

/// The `n`th value of a command, which must be a number, as those before it must.
fn number(command: &[u8], n: usize) -> u32 {
    assert_eq!(command[n * 5], b'L');
    u32::from_be_bytes(command[n * 5 + 1..n * 5 + 5].try_into().unwrap())
}

/// A sound server that keeps every frame it gets and answers each command, with sound of its own
/// for a client that records.
fn sound_server(sandbox: &Sandbox) -> (String, Arc<Mutex<Vec<Frame>>>) {
    let path = sandbox.path("sound-server");
    let listener = UnixListener::bind(&path).unwrap();
    let frames = Arc::new(Mutex::new(Vec::new()));
    let kept = frames.clone();
    thread::spawn(move || {
        for mut s in listener.incoming().flatten() {
            let kept = kept.clone();
            thread::spawn(move || -> io::Result<()> {
                loop {
                    let (channel, data) = read_frame(&mut s)?;
                    kept.lock().unwrap().push((channel, data.clone()));
                    if channel != CONTROL {
                        continue;
                    }
                    let (command, tag) = (number(&data, 0), number(&data, 1));
                    let answer = match command {
                        AUTH => vec![35],
                        CREATE_PLAYBACK_STREAM | CREATE_RECORD_STREAM => vec![0, 77, 4096],
                        _ => vec![],
                    };
                    write_frame(&mut s, CONTROL, &numbers(&[&[REPLY, tag], &answer[..]].concat()))?;
                    if command == CREATE_RECORD_STREAM {
                        write_frame(&mut s, 0, b"from the microphone")?;
                    }
                }
            });
        }
    });
    (format!("unix:{}", path.display()), frames)
}

/// A session whose program prints the sound server's address in the target and stays.
fn session(sandbox: &Sandbox, server: &str, options: &[&str]) -> Session {
    fs::write(sandbox.path("cookie"), [b'c'; 256]).unwrap();
    let program = ["exec:env", "sh", "-c", "cat $PULSE_COOKIE >&2; echo $PULSE_SERVER; exec sleep 600"];
    let args = [&["run", "--display", "none"], options, &program].concat();
    sandbox.rembro_with(&args, |cmd| {
        cmd.env("PULSE_SERVER", server).env("PULSE_COOKIE", sandbox.path("cookie"));
    })
}

fn connect(session: &Session) -> UnixStream {
    let path = wait("the sound server's address", || {
        Some(session.stdout.text().strip_prefix("unix:")?.strip_suffix('\n')?.to_string())
    });
    let mut s = UnixStream::connect(path).unwrap();
    s.set_read_timeout(Some(PATIENCE)).unwrap();
    let cookie = [&b"x\0\0\x01\0"[..], &[0; 256]].concat();
    // With the flags that offer shared memory, as libpulse sends them.
    let version = numbers(&[0xc000_0023]);
    assert_eq!(ask(&mut s, AUTH, 0, &[version, cookie].concat()), numbers(&[REPLY, 0, 35]));
    s
}

/// Sends a command and returns the answer.
fn ask(s: &mut UnixStream, command: u32, tag: u32, args: &[u8]) -> Vec<u8> {
    write_frame(s, CONTROL, &[&numbers(&[command, tag]), args].concat()).unwrap();
    let (channel, answer) = read_frame(s).unwrap();
    assert_eq!(channel, CONTROL);
    answer
}

#[test]
fn the_target_plays_and_does_not_record() {
    let sandbox = Sandbox::new();
    let (server, frames) = sound_server(&sandbox);
    let session = session(&sandbox, &server, &[]);
    let mut s = connect(&session);
    assert_eq!(ask(&mut s, GET_SINK_INFO_LIST, 1, &[]), numbers(&[REPLY, 1]));
    let property = |name: &str, value: &str| {
        let length = (value.len() as u32 + 1).to_be_bytes();
        [b"t", name.as_bytes(), b"\0L", &length, b"x", &length, value.as_bytes(), b"\0"].concat()
    };
    let title = property("media.name", "a tone");
    let (name, role) = (property("application.name", "Firefox"), property("media.role", "phone"));
    let wav = property("debug.wav-path", "/x");
    let properties = [b"P", &name[..], &title, &role, &wav, b"N"].concat();
    assert_eq!(ask(&mut s, CREATE_PLAYBACK_STREAM, 2, &properties), numbers(&[REPLY, 2, 0, 77, 4096]));
    let sound: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    for part in sound.chunks(65_472) {
        write_frame(&mut s, 0, part).unwrap();
    }
    for (tag, refused) in [(3, CREATE_RECORD_STREAM), (4, LOAD_MODULE)] {
        assert_eq!(ask(&mut s, refused, tag, &[]), numbers(&[ERROR, tag, 1]));
    }
    assert_eq!(ask(&mut s, GET_SOURCE_INFO_LIST, 6, &[]), numbers(&[REPLY, 6]), "an empty list");
    // The program carries on after a refusal.
    assert_eq!(ask(&mut s, DRAIN_PLAYBACK_STREAM, 5, &numbers(&[0])), numbers(&[REPLY, 5]));
    session.stderr.wait_for("needs --microphone");

    let frames = frames.lock().unwrap();
    let played: Vec<u8> = frames.iter().filter(|f| f.0 == 0).flat_map(|f| f.1.clone()).collect();
    assert!(played == sound, "{} bytes of {} arrived whole", played.len(), sound.len());
    let commands: Vec<&Vec<u8>> = frames.iter().filter(|f| f.0 == CONTROL).map(|f| &f.1).collect();
    let numbers: Vec<u32> = commands.iter().map(|c| number(c, 0)).collect();
    assert_eq!(numbers, [AUTH, GET_SINK_INFO_LIST, CREATE_PLAYBACK_STREAM, DRAIN_PLAYBACK_STREAM]);
    assert_eq!(number(commands[0], 2), 35, "no shared memory");
    assert!(commands[0].ends_with(&[b'c'; 256]), "this machine's cookie");
    assert!(!session.stderr.text().contains("ccc"), "the target has the cookie");
    let labelled = property("application.name", "[exec:env] Firefox");
    assert_eq!(commands[2][10..], [b"P", &title[..], &labelled, b"N"].concat());
}

#[test]
fn the_target_records_with_the_microphone_flag() {
    let sandbox = Sandbox::new();
    let (server, frames) = sound_server(&sandbox);
    let session = session(&sandbox, &server, &["--microphone"]);
    let mut s = connect(&session);
    assert_eq!(ask(&mut s, LOAD_MODULE, 1, &[]), numbers(&[ERROR, 1, 1]));
    assert_eq!(ask(&mut s, CREATE_RECORD_STREAM, 2, &[]), numbers(&[REPLY, 2, 0, 77, 4096]));
    assert_eq!(read_frame(&mut s).unwrap(), (0, b"from the microphone".to_vec()));
    assert!(frames.lock().unwrap().iter().all(|f| number(&f.1, 0) != LOAD_MODULE));
}

#[test]
fn a_broken_frame_ends_its_own_connection() {
    let sandbox = Sandbox::new();
    let (server, frames) = sound_server(&sandbox);
    let mut session = session(&sandbox, &server, &[]);
    let (mut broken, mut whole) = (connect(&session), connect(&session));
    write_frame(&mut broken, CONTROL, b"not a command").unwrap();
    assert_eq!(broken.read(&mut [0; 1]).unwrap(), 0);
    assert_eq!(ask(&mut whole, GET_SINK_INFO_LIST, 1, &[]), numbers(&[REPLY, 1]));
    assert!(frames.lock().unwrap().iter().all(|f| f.1 != b"not a command"));
    assert!(session.running());
}

/// Stands in for waypipe on both sides. The client writes its arguments to a file and stays, and
/// the test makes its socket. The server runs its command.
const FAKE_WAYPIPE: &str = r#"#!/bin/sh
case " $* " in
*" --version "*) case "$OLD_WAYPIPE $*" in "yes --secctx"*) exit 1 ;; esac ;;
*" client "*)
    [ -z "$BROKEN_WAYPIPE" ] || exit 1
    printf '%s\n' "$@" >"$FAKE_BROWSER_DIR/waypipe.tmp"
    mv "$FAKE_BROWSER_DIR/waypipe.tmp" "$FAKE_BROWSER_DIR/waypipe"
    exec sleep 600
    ;;
*)
    while [ "$1" != -- ]; do shift; done
    shift
    exec "$@"
    ;;
esac
"#;

/// Starts `echo ran` in the target, on this machine's Wayland display, with a stand-in for
/// waypipe on both sides.
fn echo_on_wayland(sandbox: &Sandbox, display: &str, env: &[(&str, &str)]) -> Session {
    fs::create_dir(sandbox.path("bin")).unwrap();
    sandbox.script("bin/waypipe", FAKE_WAYPIPE);
    let path = format!("{}:{}", sandbox.path("bin").display(), std::env::var("PATH").unwrap());
    let args = ["run", "--display", display, "--no-audio", "exec:env", "echo", "ran"];
    sandbox.rembro_with(&args, |cmd| {
        cmd.env("PATH", path).env("WAYLAND_DISPLAY", "wayland-7").envs(env.iter().copied());
    })
}

/// Starts a session on a Wayland compositor with these interfaces, and returns the arguments that
/// waypipe's client got and what rembro said.
fn waypipe_args(interfaces: &'static [&'static str], old_waypipe: bool) -> (Vec<String>, String) {
    let sandbox = Sandbox::new();
    compositor(&sandbox, interfaces);
    let env: &[_] = if old_waypipe { &[("OLD_WAYPIPE", "yes")] } else { &[] };
    let mut session = echo_on_wayland(&sandbox, "wayland", env);
    let args = wait("waypipe to start", || fs::read_to_string(sandbox.path("browser/waypipe")).ok());
    let args: Vec<String> = args.lines().map(String::from).collect();
    let socket = &args[args.iter().position(|a| a == "-s").unwrap() + 1];
    let _socket = UnixListener::bind(socket).unwrap();
    assert!(session.exit().success(), "{}", session.stderr.text());
    session.stdout.wait_for("ran\n");
    let said = session.stderr.text();
    (args, said)
}

/// A Wayland compositor with these interfaces.
fn compositor(sandbox: &Sandbox, interfaces: &'static [&'static str]) {
    let compositor = UnixListener::bind(sandbox.path("run/wayland-7")).unwrap();
    thread::spawn(move || {
        for mut s in compositor.incoming().flatten() {
            let _ = s.read_exact(&mut [0; 24]);
            for name in interfaces {
                let mut args = [1u32, name.len() as u32 + 1].map(u32::to_ne_bytes).concat();
                args.extend(name.as_bytes());
                args.resize(8 + (name.len() + 1).next_multiple_of(4), 0);
                args.extend(1u32.to_ne_bytes());
                let head = [2, (args.len() as u32 + 8) << 16].map(u32::to_ne_bytes).concat();
                let _ = s.write_all(&[head, args].concat());
            }
            let _ = s.write_all(&[3, 12 << 16, 0u32].map(u32::to_ne_bytes).concat());
        }
    });
}

#[test]
fn the_compositor_restricts_the_target() {
    const SCREENSHOTS: &str = "zwlr_screencopy_manager_v1";
    const RESTRICT: &str = "wp_security_context_manager_v1";
    let warning = "may be able to see this screen";
    let restricted = |args: &[String]| args.windows(2).any(|a| a == ["--secctx", "rembro"]);

    let (args, said) = waypipe_args(&["wl_compositor", SCREENSHOTS, RESTRICT], false);
    assert!(restricted(&args) && !said.contains(warning), "{args:?}\n{said}");
    // GNOME's lets no program take screenshots this way, and has no way to restrict them.
    let (args, said) = waypipe_args(&["wl_compositor"], false);
    assert!(!restricted(&args) && !said.contains(warning), "{args:?}\n{said}");
    let (args, said) = waypipe_args(&[SCREENSHOTS], false);
    assert!(!restricted(&args) && said.contains(warning), "{args:?}\n{said}");
    let (args, said) = waypipe_args(&[SCREENSHOTS, RESTRICT], true);
    assert!(!restricted(&args) && said.contains(warning), "{args:?}\n{said}");
}

#[test]
fn a_wayland_display_that_is_gone() {
    let sandbox = Sandbox::new();
    let mut session = echo_on_wayland(&sandbox, "auto", &[]);
    assert!(session.exit().success(), "{}", session.stderr.text());
    session.stdout.wait_for("ran\n");
    session.stderr.wait_for("cannot use the Wayland display");

    let sandbox = Sandbox::new();
    let mut session = echo_on_wayland(&sandbox, "wayland", &[]);
    assert_eq!(session.exit().code(), Some(1));
    session.stderr.wait_for("cannot use the Wayland display");
    assert_eq!(session.stdout.text(), "");
}

#[test]
fn a_compositor_that_does_not_answer() {
    let sandbox = Sandbox::new();
    let _compositor = UnixListener::bind(sandbox.path("run/wayland-7")).unwrap();
    let mut session = echo_on_wayland(&sandbox, "auto", &[]);
    assert!(session.exit().success(), "{}", session.stderr.text());
    session.stdout.wait_for("ran\n");
    session.stderr.wait_for("it did not answer within 3 seconds");

    // One that no longer accepts connections, where connecting itself has no end.
    let sandbox = Sandbox::new();
    let path = sandbox.path("run/wayland-7");
    let compositor = UnixListener::bind(&path).unwrap();
    assert_eq!(unsafe { libc::listen(compositor.as_raw_fd(), 0) }, 0);
    let _waiting = UnixStream::connect(&path).unwrap();
    let mut session = echo_on_wayland(&sandbox, "wayland", &[]);
    assert_eq!(session.exit().code(), Some(1));
    session.stderr.wait_for("it did not answer within 3 seconds");
}

#[test]
fn a_signal_ends_the_wait_for_the_compositor() {
    let sandbox = Sandbox::new();
    let compositor = UnixListener::bind(sandbox.path("run/wayland-7")).unwrap();
    let mut session = echo_on_wayland(&sandbox, "auto", &[]);
    let _asked = compositor.accept().unwrap();
    session.signal("TERM");
    assert_eq!(session.exit().code(), Some(128 + 15), "{}", session.stderr.text());
    assert_eq!(session.stdout.text(), "");
    assert_eq!(session.stderr.text(), "");
}

#[test]
fn a_waypipe_that_does_not_start_leaves_nothing_behind() {
    let sandbox = Sandbox::new();
    compositor(&sandbox, &["wl_compositor"]);
    let mut session = echo_on_wayland(&sandbox, "wayland", &[("BROKEN_WAYPIPE", "yes")]);
    assert_eq!(session.exit().code(), Some(1));
    session.stderr.wait_for("the waypipe client did not start");
    let left: Vec<_> = fs::read_dir(sandbox.path("run")).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(left, ["wayland-7"]);
}
