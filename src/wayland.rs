//! What this machine's Wayland compositor lets every program do, and whether it can keep the
//! programs in a target from it.

use std::io;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::{
    io::{Read, Write},
    os::unix::net::UnixStream,
    time::Duration,
};

/// The compositor's socket.
pub fn socket() -> Option<PathBuf> {
    let display = std::env::var_os("WAYLAND_DISPLAY")?;
    Some(Path::new(&std::env::var_os("XDG_RUNTIME_DIR").unwrap_or_default()).join(display))
}

/// The names of the interfaces that a compositor offers.
#[cfg(unix)]
pub fn interfaces(socket: &Path) -> io::Result<Vec<String>> {
    let s = UnixStream::connect(socket)?;
    s.set_read_timeout(Some(Duration::from_secs(5)))?;
    s.set_write_timeout(Some(Duration::from_secs(5)))?;
    list(s)
}

#[cfg(not(unix))]
pub fn interfaces(_socket: &Path) -> io::Result<Vec<String>> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Reads the interfaces from a new connection. A message is the object it is for, its size and
/// number in one word, and its arguments, all in this machine's byte order.
#[cfg(unix)]
fn list(mut s: impl Read + Write) -> io::Result<Vec<String>> {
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
    loop {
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
}

/// Whether the compositor can restrict some of its clients, as it does sandboxed programs.
pub fn can_restrict(interfaces: &[String]) -> bool {
    interfaces.iter().any(|i| i == "wp_security_context_manager_v1")
}

/// Whether a program that is not restricted can see this desktop, read the clipboard or send
/// input to other windows.
pub fn exposed(interfaces: &[String]) -> bool {
    const SENSITIVE: [&str; 7] = [
        "ext_data_control_manager_v1",
        "ext_image_copy_capture_manager_v1",
        "org_kde_kwin_fake_input",
        "zwlr_data_control_manager_v1",
        "zwlr_screencopy_manager_v1",
        "zwlr_virtual_pointer_manager_v1",
        "zwp_virtual_keyboard_manager_v1",
    ];
    interfaces.iter().any(|i| SENSITIVE.contains(&i.as_str()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn interfaces_of_a_compositor() {
        let (ours, mut theirs) = UnixStream::pair().unwrap();
        let mut answer = Vec::new();
        for (number, name) in [(1u32, "wl_compositor"), (2, "zwlr_screencopy_manager_v1")] {
            let mut args = number.to_ne_bytes().to_vec();
            args.extend((name.len() as u32 + 1).to_ne_bytes());
            args.extend(name.as_bytes());
            args.resize(8 + (name.len() + 1).next_multiple_of(4), 0);
            args.extend(1u32.to_ne_bytes());
            answer.extend(2u32.to_ne_bytes());
            answer.extend(((args.len() as u32 + 8) << 16).to_ne_bytes());
            answer.extend(args);
        }
        for word in [3u32, 12 << 16, 0] {
            answer.extend(word.to_ne_bytes());
        }
        theirs.write_all(&answer).unwrap();
        let found = list(ours).unwrap();
        assert_eq!(found, ["wl_compositor", "zwlr_screencopy_manager_v1"]);
        assert!(exposed(&found) && !can_restrict(&found));
        assert!(!exposed(&found[..1]));
        let mut requests = [0u8; 24];
        theirs.read_exact(&mut requests).unwrap();
        // A compositor that closes the connection is an error, not an empty list.
        let (ours, theirs) = UnixStream::pair().unwrap();
        drop(theirs);
        assert!(list(ours).is_err());
    }
}
