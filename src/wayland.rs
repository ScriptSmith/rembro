//! What this machine's Wayland compositor lets every program do, and whether it can keep the
//! programs in a target from it.

use std::io;
#[cfg(unix)]
use std::io::{Read, Write};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use crate::host::{self, Stopped};

/// How long the compositor has to say what it offers.
const PATIENCE: Duration = Duration::from_secs(3);

pub struct Compositor {
    pub socket: PathBuf,
    /// The names of the interfaces that it offers.
    interfaces: Vec<String>,
}

impl Compositor {
    /// Asks the compositor that WAYLAND_DISPLAY names what it offers. There may be none: a
    /// terminal multiplexer, for one, keeps the variable after the desktop session has ended.
    pub fn from_env() -> Result<Compositor, Stopped> {
        let display = std::env::var_os("WAYLAND_DISPLAY").ok_or("WAYLAND_DISPLAY is not set")?;
        let socket = Path::new(&std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default()).join(display);
        let interfaces = interfaces(&socket).map_err(|e| match e {
            Stopped::Failed(e) => format!("cannot use the Wayland display {}: {e}", socket.display()).into(),
            signal => signal,
        })?;
        Ok(Compositor { socket, interfaces })
    }

    /// Whether it can restrict some of its clients, as it does sandboxed programs.
    pub fn can_restrict(&self) -> bool {
        self.interfaces.iter().any(|i| i == "wp_security_context_manager_v1")
    }

    /// Whether a program that is not restricted can see this desktop, read the clipboard or send
    /// input to other windows.
    pub fn exposed(&self) -> bool {
        const SENSITIVE: [&str; 7] = [
            "ext_data_control_manager_v1",
            "ext_image_copy_capture_manager_v1",
            "org_kde_kwin_fake_input",
            "zwlr_data_control_manager_v1",
            "zwlr_screencopy_manager_v1",
            "zwlr_virtual_pointer_manager_v1",
            "zwp_virtual_keyboard_manager_v1",
        ];
        self.interfaces.iter().any(|i| SENSITIVE.contains(&i.as_str()))
    }
}

/// The interfaces that the compositor on `socket` offers. Connecting has no time limit of its own,
/// so another thread does it, which stays behind when the time is up.
fn interfaces(socket: &Path) -> Result<Vec<String>, Stopped> {
    let deadline = Instant::now() + PATIENCE;
    let (tx, rx) = mpsc::channel();
    let socket = socket.to_path_buf();
    thread::spawn(move || tx.send(ask(&socket, deadline)));
    let late = || format!("it did not answer within {} seconds", PATIENCE.as_secs());
    loop {
        if let Some(signal) = host::signalled() {
            return Err(Stopped::Signal(signal));
        }
        match rx.recv_timeout(Duration::from_millis(20)) {
            Ok(Ok(interfaces)) => return Ok(interfaces),
            Ok(Err(e)) => {
                return Err(match e.kind() {
                    io::ErrorKind::UnexpectedEof => "it closed the connection".into(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => late(),
                    _ => e.to_string(),
                }
                .into());
            }
            Err(RecvTimeoutError::Timeout) if Instant::now() < deadline => {}
            Err(_) => return Err(late().into()),
        }
    }
}

#[cfg(unix)]
fn ask(socket: &Path, deadline: Instant) -> io::Result<Vec<String>> {
    let s = UnixStream::connect(socket)?;
    s.set_read_timeout(Some(PATIENCE))?;
    s.set_write_timeout(Some(PATIENCE))?;
    list(s, deadline)
}

#[cfg(not(unix))]
fn ask(_socket: &Path, _deadline: Instant) -> io::Result<Vec<String>> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Reads the interfaces from a new connection. A message is the object it is for, its size and
/// number in one word, and its arguments, all in this machine's byte order.
#[cfg(unix)]
fn list(mut s: impl Read + Write, deadline: Instant) -> io::Result<Vec<String>> {
    const DISPLAY: u32 = 1;
    const REGISTRY: u32 = 2;
    const DONE: u32 = 3;
    let mut requests = Vec::new();
    // wl_display.get_registry, and wl_display.sync, whose answer follows the last interface.
    for word in [DISPLAY, 12 << 16 | 1, REGISTRY, DISPLAY, 12 << 16, DONE] {
        requests.extend(word.to_ne_bytes());
    }
    s.write_all(&requests)?;
    let mut found = Vec::new();
    while Instant::now() < deadline {
        let mut head = [0u8; 8];
        s.read_exact(&mut head)?;
        let word = |b: &[u8]| u32::from_ne_bytes([b[0], b[1], b[2], b[3]]);
        let (object, size) = (word(&head), word(&head[4..]) >> 16);
        let mut args = vec![0u8; (size as usize).saturating_sub(8)];
        s.read_exact(&mut args)?;
        match object {
            // wl_registry.global: a number, the interface's name as a length and a string with a
            // NUL, and a version.
            REGISTRY if args.len() >= 8 => {
                let name = args[8..].split(|&b| b == 0).next().unwrap_or_default();
                found.push(String::from_utf8_lossy(name).into_owned());
            }
            DONE => return Ok(found),
            _ => {}
        }
    }
    Err(io::ErrorKind::TimedOut.into())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// What a compositor sends for each interface, and at the end.
    fn answer(names: &[&str]) -> Vec<u8> {
        let mut answer = Vec::new();
        for (number, name) in names.iter().enumerate() {
            let mut args = (number as u32).to_ne_bytes().to_vec();
            args.extend((name.len() as u32 + 1).to_ne_bytes());
            args.extend(name.as_bytes());
            args.resize(8 + (name.len() + 1).next_multiple_of(4), 0);
            args.extend(1u32.to_ne_bytes());
            answer.extend(2u32.to_ne_bytes());
            answer.extend(((args.len() as u32 + 8) << 16).to_ne_bytes());
            answer.extend(args);
        }
        answer
    }

    #[test]
    fn interfaces_of_a_compositor() {
        let deadline = Instant::now() + Duration::from_secs(60);
        let names = ["wl_compositor", "zwlr_screencopy_manager_v1"];
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        theirs.write_all(&answer(&names)).unwrap();
        theirs.write_all(&[3u32, 12 << 16, 0].map(u32::to_ne_bytes).concat()).unwrap();
        let interfaces = list(ours, deadline).unwrap();
        assert_eq!(interfaces, names);
        let mut c = Compositor { socket: PathBuf::new(), interfaces };
        assert!(c.exposed() && !c.can_restrict());
        c.interfaces.pop();
        assert!(!c.exposed());
        let mut requests = [0u8; 24];
        theirs.read_exact(&mut requests).unwrap();
        // A compositor that closes the connection is an error, not an empty list.
        let (ours, theirs) = UnixStream::pair().unwrap();
        drop(theirs);
        assert!(list(ours, deadline).is_err());
    }

    #[test]
    fn a_compositor_has_one_time_limit() {
        // One that keeps on sending, but never the end.
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let sender = thread::spawn(move || while theirs.write_all(&answer(&["wl_compositor"])).is_ok() {});
        let e = list(ours, Instant::now() + Duration::from_millis(200)).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::TimedOut);
        sender.join().unwrap();
    }
}
