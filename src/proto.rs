//! Messages exchanged between rembro and its agent in the target.

use serde::{Deserialize, Serialize};

use crate::browser::Family;

/// Bumped whenever a message changes shape, so mismatched builds fail clearly.
pub const PROTOCOL: u32 = 7;

/// A request from rembro to the agent. Each one gets exactly one reply.
#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Call {
    Info,
    Configure {
        target_proxy: bool,
    },
    /// Returns the index of the first group with an executable candidate, and its path.
    Find {
        groups: Vec<Vec<String>>,
    },
    Mkdtemp,
    ReadFile {
        path: String,
    },
    WriteFile {
        path: String,
        data: Vec<u8>,
        mode: u32,
    },
    /// Listens in the target. Each accepted connection is opened back to rembro as `Open::Forward { id }`.
    Listen {
        id: u32,
        addr: Addr,
    },
    Listening,
    /// Finds out what answers on a port of the target's loopback, and returns an `Answer`. A
    /// server that accepts the connection gets `wait_ms` to say something. One that answers 400
    /// gets a TLS handshake too, and with `tls`, so does one that closes the connection.
    Probe {
        port: u16,
        wait_ms: u64,
        tls: bool,
    },
    /// Whether nothing listens on 127.0.0.1:PORT and no other rembro session in the target
    /// has reserved it. A free port stays reserved for this session.
    PortFree {
        port: u16,
    },
    FreePort,
    /// Starts a process, which rembro numbers. With `output`, the agent opens its stdout and
    /// stderr to rembro as `Open::Output`, and otherwise they are thrown away. With `shim`, its
    /// BROWSER and xdg-open hand URLs back to this session.
    Spawn {
        proc: u32,
        argv: Vec<String>,
        env: Vec<(String, String)>,
        unset: Vec<String>,
        #[serde(default)]
        shim: bool,
        output: bool,
    },
    Kill {
        proc: u32,
        signal: i32,
    },
    /// Size of a file, if it exists.
    Stat {
        path: String,
    },
    /// Listens for URLs from the target's BROWSER and xdg-open, and returns the directory
    /// that holds those commands. Programs that rembro did not start use a `headless` session
    /// only when there is no other. Where the browser takes no pages, `closed` says why. First ends
    /// the agent that the same `session` had on an earlier connection, if it still runs.
    Shim {
        session: String,
        headless: bool,
        closed: Option<String>,
    },
    /// The CA certificates added to the target's trust store, as (source, PEM text).
    ExtraCas,
    /// Runs a short command and returns its exit code and stdout.
    Capture {
        argv: Vec<String>,
        timeout_ms: u64,
    },
    /// Creates a browser profile, or claims one that exists, and marks it as this session's
    /// until the agent exits. Returns an `Opened`.
    Profile {
        profile: ProfileSpec,
        family: Family,
        target: String,
    },
    /// Whether the browser that has the profile open takes pages from a second launch yet.
    TakesPages {
        profile: String,
        family: Family,
    },
    /// Saves the user.js and the prefs named in `keys` of a Firefox profile that rembro did not
    /// create, before rembro changes them, and puts them back when the agent exits.
    SaveFirefox {
        path: String,
        keys: Vec<String>,
    },
}

/// What a `Call::Probe` found.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Http,
    Https,
    /// Something else, such as an SSH server's banner.
    Other,
    /// Nothing, though the connection stayed open.
    Silent,
    /// Refused the connection, or dropped it without reading the request, as Docker's proxy
    /// does until the server in the container listens.
    Refused,
    /// Read the request and closed the connection, as databases do.
    HungUp,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum ProfileSpec {
    /// The profile at this path, created if it does not exist.
    Kept { path: String },
    /// A new profile, deleted when the agent exits, that starts as a copy of `fork` if given.
    Temp { fork: Option<String> },
    /// One of the browser's own profiles: the one called `name`, or its default one. With
    /// `fork`, a new profile that starts as a copy of it, as with `Temp`. `browser` is the
    /// browser's name, and `exe` its executable.
    System { browser: String, exe: String, name: Option<String>, fork: bool },
}

/// The profile that a `Call::Profile` gives the session.
#[derive(Serialize, Deserialize, Debug)]
pub struct Opened {
    pub path: String,
    /// A browser already has it open.
    pub busy: bool,
    /// For one of Chromium's own profiles, its directory in `path`, such as `Profile 1`.
    pub directory: Option<String>,
}

#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(rename_all = "snake_case")]
pub enum Addr {
    Tcp { host: String, port: u16 },
    Unix { path: String },
}

/// What the opening side wants the other end of a new channel connected to.
#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Open {
    /// Opened by rembro: a TCP connection made from the target.
    Tcp { host: String, port: u16 },
    /// Opened by the agent: a connection accepted on a `Call::Listen` listener.
    Forward { id: u32 },
    /// Opened by the agent, once for each: the output of a process; `stream` is 1 for stdout
    /// and 2 for stderr. When rembro ends the channel first, the process's pipe closes.
    Output { proc: u32, stream: u8 },
    /// Opened by rembro: the agent writes the next `size` bytes to `path`, then answers
    /// "ok" or an error message and closes.
    Store { path: String, size: u64, mode: u32 },
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(rename_all = "snake_case")]
pub enum Event {
    /// Follows the ends of the process's `Open::Output` channels.
    Exited { proc: u32, code: Option<i32>, signal: Option<i32> },
    /// A program in the target asked to open this http or https URL.
    Open { url: String },
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Info {
    pub arch: String,
    pub uid: u32,
    pub home: Option<String>,
    pub runtime_dir: Option<String>,
    pub hostname: String,
    pub shm_bytes: Option<u64>,
    /// The HTTP proxy the target's environment names, if any.
    pub proxy: Option<String>,
    pub protocol: u32,
    /// The directory for the tools that rembro uploads: the one the agent runs from, or for the
    /// local target, one in the cache.
    pub agent_dir: String,
    /// ID and ID_LIKE from /etc/os-release.
    pub os: Vec<String>,
    /// The target's own X11 and Wayland displays, such as WSLg's in WSL.
    pub display: Option<String>,
    pub wayland_display: Option<String>,
}
