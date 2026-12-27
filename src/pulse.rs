//! Reaching this machine's sound server, and what programs in a target may ask of it.
//!
//! They speak PulseAudio's native protocol, which PipeWire's sound server speaks too. Each
//! direction is a series of frames with a header of five big-endian numbers: the length of what
//! follows, a channel, an offset in two halves, and flags. A frame on the CONTROL channel holds a
//! command, as tagged values: the command's number, a tag that the reply repeats, and arguments.
//! Any other frame holds sound for the stream that has its channel.

use std::collections::HashMap;
use std::fs;
use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream, ToSocketAddrs};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Once};
use std::thread;

use crate::mux::Sock;
use crate::{sys, util};

const HEADER: usize = 20;
const CONTROL: u32 = u32::MAX;
/// The longest frame that PulseAudio and PipeWire take.
const MAX_FRAME: usize = 16 << 20;
/// The longest command to hold in memory. A property's value has at most 64 KiB.
const MAX_COMMAND: usize = 1 << 20;
/// The highest seek mode, which is all that the flags of a frame with sound may hold here. The
/// others are for sound in shared memory, which can't reach from the target to this machine.
const MAX_SEEK_MODE: u32 = 3;
/// The part of the version in AUTH that is not flags, which offer shared memory.
const VERSION: u32 = 0xffff;
/// The version from which clients and streams have properties, which came with PulseAudio 0.9.11.
const PROPERTIES_VERSION: u32 = 13;
/// The name of the program, by which sound servers remember the volume of its streams.
const NAME: &[u8] = b"application.name";
/// The first of the tags that rembro gives to requests for a stream. libpulse counts up from 0.
const OUR_TAGS: u32 = 0xe000_0000;
const MAX_ASKED: usize = 1024;
const ACCESS_DENIED: u32 = 1;
const NO_ENTITY: u32 = 5;
/// The mode of an update that takes away the properties that are not in it.
const REPLACE_ALL: u32 = 0;
/// The length of a cookie.
pub const COOKIE: usize = 256;

const ERROR: u32 = 0;
const REPLY: u32 = 2;
const CREATE_PLAYBACK_STREAM: u32 = 3;
const DELETE_PLAYBACK_STREAM: u32 = 4;
const CREATE_RECORD_STREAM: u32 = 5;
const DELETE_RECORD_STREAM: u32 = 6;
const AUTH: u32 = 8;
const SET_CLIENT_NAME: u32 = 9;
const LOOKUP_SINK: u32 = 10;
const LOOKUP_SOURCE: u32 = 11;
const DRAIN_PLAYBACK_STREAM: u32 = 12;
const GET_PLAYBACK_LATENCY: u32 = 14;
const GET_SERVER_INFO: u32 = 20;
const GET_SINK_INFO: u32 = 21;
const GET_SINK_INFO_LIST: u32 = 22;
const GET_SOURCE_INFO: u32 = 23;
const GET_SOURCE_INFO_LIST: u32 = 24;
const GET_SINK_INPUT_INFO: u32 = 29;
const GET_SOURCE_OUTPUT_INFO: u32 = 31;
const SUBSCRIBE: u32 = 35;
const SET_SINK_INPUT_VOLUME: u32 = 37;
const CORK_PLAYBACK_STREAM: u32 = 41;
const FLUSH_PLAYBACK_STREAM: u32 = 42;
const TRIGGER_PLAYBACK_STREAM: u32 = 43;
const SET_PLAYBACK_STREAM_NAME: u32 = 46;
const SET_RECORD_STREAM_NAME: u32 = 47;
const GET_RECORD_LATENCY: u32 = 57;
const CORK_RECORD_STREAM: u32 = 58;
const FLUSH_RECORD_STREAM: u32 = 59;
const PREBUF_PLAYBACK_STREAM: u32 = 60;
const MOVE_SINK_INPUT: u32 = 67;
const MOVE_SOURCE_OUTPUT: u32 = 68;
const SET_SINK_INPUT_MUTE: u32 = 69;
const SET_PLAYBACK_STREAM_BUFFER_ATTR: u32 = 72;
const SET_RECORD_STREAM_BUFFER_ATTR: u32 = 73;
const UPDATE_PLAYBACK_STREAM_SAMPLE_RATE: u32 = 74;
const UPDATE_RECORD_STREAM_SAMPLE_RATE: u32 = 75;
const UPDATE_RECORD_STREAM_PROPLIST: u32 = 80;
const UPDATE_PLAYBACK_STREAM_PROPLIST: u32 = 81;
const UPDATE_CLIENT_PROPLIST: u32 = 82;
const SET_SOURCE_OUTPUT_VOLUME: u32 = 98;
const SET_SOURCE_OUTPUT_MUTE: u32 = 99;

/// The properties that programs may give themselves, their streams and their sound formats: those
/// that only describe them. Others do things. PulseAudio loads the module that `filter.apply`
/// names, and PipeWire writes a stream's sound to the file in `debug.wav-path` and loads the
/// plugins in `audioconvert.filter-graph`.
///
/// Some describe the program, but affect the programs here. PulseAudio mutes music while a stream
/// with the `media.role` of a phone plays, and takes a role from the .desktop file here that
/// `application.process.binary` names. Sound servers remember a stream's volume by its role or
/// `application.id`. WirePlumber looks for the process in `application.process.id` on this machine.
const PROPERTIES: [&str; 43] = [
    "application.icon",
    "application.icon_name",
    "application.language",
    "application.process.host",
    "application.process.machine_id",
    "application.process.session_id",
    "application.process.user",
    "application.version",
    "event.description",
    "event.id",
    "event.mouse.button",
    "event.mouse.hpos",
    "event.mouse.vpos",
    "event.mouse.x",
    "event.mouse.y",
    "format.channel_map",
    "format.channels",
    "format.rate",
    "format.sample_format",
    "media.artist",
    "media.copyright",
    "media.filename",
    "media.icon",
    "media.icon_name",
    "media.language",
    "media.name",
    "media.software",
    "media.title",
    "window.desktop",
    "window.height",
    "window.hpos",
    "window.icon",
    "window.icon_name",
    "window.id",
    "window.name",
    "window.vpos",
    "window.width",
    "window.x",
    "window.x11.display",
    "window.x11.monitor",
    "window.x11.screen",
    "window.x11.xid",
    "window.y",
];

#[derive(Clone, Debug, PartialEq)]
pub enum Server {
    Unix(PathBuf),
    Tcp(SocketAddr),
}

impl Server {
    /// This machine's sound server: the first in PULSE_SERVER if it is a `unix:` socket or a
    /// `tcp:` address, or the usual socket in XDG_RUNTIME_DIR.
    pub fn from_env() -> Option<Server> {
        let server = match std::env::var("PULSE_SERVER") {
            Ok(v) => v.split_whitespace().next()?.to_string(),
            Err(_) => {
                format!("unix:{}", Path::new(&std::env::var("XDG_RUNTIME_DIR").ok()?).join("pulse/native").display())
            }
        };
        if let Some(path) = server.strip_prefix("unix:") {
            return sys::is_socket(Path::new(path)).then(|| Server::Unix(path.into()));
        }
        let addr = server.strip_prefix("tcp:").or_else(|| server.strip_prefix("tcp6:"))?;
        let (host, port) = match addr.rsplit_once(':') {
            Some((h, p)) if !h.is_empty() && p.bytes().all(|b| b.is_ascii_digit()) => (h, p.parse().ok()?),
            _ => (addr, 4713),
        };
        let addr = (host.trim_matches(['[', ']']), port).to_socket_addrs().ok()?.next()?;
        Some(Server::Tcp(addr))
    }

    fn connect(&self) -> Result<Sock, String> {
        match self {
            #[cfg(unix)]
            Server::Unix(p) => UnixStream::connect(p).map(Sock::Unix).map_err(|e| format!("refused: {e}")),
            #[cfg(not(unix))]
            Server::Unix(p) => Err(format!("refused: cannot connect to {} here", p.display())),
            Server::Tcp(a) => {
                let s = TcpStream::connect(a).map_err(|e| format!("refused: {e}"))?;
                let _ = s.set_nodelay(true);
                Ok(Sock::Tcp(s))
            }
        }
    }

    /// A connection for the mux that lets a program in the target play sound, and with
    /// `microphone` record it, but do nothing else to the sound server. `label` is the target's.
    pub fn gate(&self, microphone: bool, label: &str) -> Result<Sock, String> {
        let server = self.connect()?;
        let (outer, client) = Sock::pair().map_err(|e| format!("other: {e}"))?;
        let label = format!("[{label}]");
        thread::spawn(move || {
            let _ = relay(client, server, microphone, label);
        });
        Ok(outer)
    }
}

/// The cookie that a sound server asks for when it can't tell which user is connecting. It lets a
/// program do anything there, so the target doesn't get it.
fn cookie() -> Option<Vec<u8>> {
    let home = util::home();
    let candidates = [
        std::env::var("PULSE_COOKIE").ok().map(PathBuf::from),
        Some(util::expand_home("~/.config/pulse/cookie", home.as_deref())),
        Some(util::expand_home("~/.pulse-cookie", home.as_deref())),
    ];
    candidates.into_iter().flatten().find_map(|p| fs::read(p).ok()).filter(|c| c.len() == COOKIE)
}

/// Joins a client to the sound server until both have closed, or one of them breaks the protocol.
fn relay(mut client: Sock, server: Sock, microphone: bool, label: String) -> io::Result<()> {
    let streams = Arc::new(Mutex::new(Streams::default()));
    let replies = Replies { streams: streams.clone(), buf: Vec::new(), rest: 0, refusals: Vec::new() };
    // The lock covers a whole write, so that a refusal can't land inside one.
    let to_client = Arc::new(Mutex::new((replies, client.try_clone()?)));
    let (mut from_server, mut to_server) = (server.try_clone()?, server.try_clone()?);
    let shared = to_client.clone();
    let back = thread::spawn(move || {
        let result = pump(&mut from_server, |data| {
            let (replies, client) = &mut *shared.lock().unwrap();
            let mut out = Vec::with_capacity(data.len());
            replies.take(data, &mut out)?;
            client.write_all(&out)
        });
        let (_, client) = &*shared.lock().unwrap();
        match result {
            Ok(()) => client.shutdown(Shutdown::Write),
            Err(_) => {
                client.shutdown(Shutdown::Both);
                from_server.shutdown(Shutdown::Both);
            }
        }
    });
    let mut requests = Requests::new(microphone, cookie(), label, streams);
    let result = pump(&mut client, |data| {
        let (mut out, mut refusals) = (Vec::with_capacity(data.len()), Vec::new());
        let checked = requests.take(data, &mut out, &mut refusals);
        to_server.write_all(&out)?;
        if !refusals.is_empty() {
            let (replies, client) = &mut *to_client.lock().unwrap();
            client.write_all(&replies.refuse(refusals))?;
        }
        if requests.wants_microphone {
            static TOLD: Once = Once::new();
            TOLD.call_once(|| {
                eprintln!("rembro: a program in the target tried to record sound, which needs --microphone")
            });
        }
        checked
    });
    match result {
        Ok(()) => server.shutdown(Shutdown::Write),
        Err(_) => {
            client.shutdown(Shutdown::Both);
            server.shutdown(Shutdown::Both);
        }
    }
    let _ = back.join();
    result
}

/// Calls `f` with what arrives on a socket, until it ends.
fn pump(from: &mut Sock, mut f: impl FnMut(&[u8]) -> io::Result<()>) -> io::Result<()> {
    let mut buf = vec![0u8; 64 << 10];
    loop {
        match from.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => f(&buf[..n])?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
}

fn malformed() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Kind {
    Playback,
    Record,
}

/// What a client may do with a command that rembro knows.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Rule {
    Allow,
    /// Creates a stream.
    Create,
    /// Deletes the stream with the channel in its first argument.
    Delete,
    /// Acts on the stream whose index is its first argument, which must be the client's own.
    Own,
}

/// The rule for a command that playing sound needs, or for Kind::Record, that recording needs.
fn rule(command: u32) -> Option<(Kind, Rule)> {
    use Kind::*;
    use Rule::*;
    Some(match command {
        AUTH | SET_CLIENT_NAME | UPDATE_CLIENT_PROPLIST | SUBSCRIBE => (Playback, Allow),
        GET_SERVER_INFO | LOOKUP_SINK | GET_SINK_INFO | GET_SINK_INFO_LIST => (Playback, Allow),
        CREATE_PLAYBACK_STREAM => (Playback, Create),
        DELETE_PLAYBACK_STREAM => (Playback, Delete),
        DRAIN_PLAYBACK_STREAM | CORK_PLAYBACK_STREAM | FLUSH_PLAYBACK_STREAM => (Playback, Allow),
        TRIGGER_PLAYBACK_STREAM | PREBUF_PLAYBACK_STREAM | GET_PLAYBACK_LATENCY => (Playback, Allow),
        SET_PLAYBACK_STREAM_NAME | SET_PLAYBACK_STREAM_BUFFER_ATTR => (Playback, Allow),
        UPDATE_PLAYBACK_STREAM_SAMPLE_RATE | UPDATE_PLAYBACK_STREAM_PROPLIST => (Playback, Allow),
        GET_SINK_INPUT_INFO | SET_SINK_INPUT_VOLUME | SET_SINK_INPUT_MUTE | MOVE_SINK_INPUT => (Playback, Own),
        LOOKUP_SOURCE | GET_SOURCE_INFO | GET_SOURCE_INFO_LIST => (Record, Allow),
        CREATE_RECORD_STREAM => (Record, Create),
        DELETE_RECORD_STREAM => (Record, Delete),
        CORK_RECORD_STREAM | FLUSH_RECORD_STREAM | GET_RECORD_LATENCY => (Record, Allow),
        SET_RECORD_STREAM_NAME | SET_RECORD_STREAM_BUFFER_ATTR => (Record, Allow),
        UPDATE_RECORD_STREAM_SAMPLE_RATE | UPDATE_RECORD_STREAM_PROPLIST => (Record, Allow),
        GET_SOURCE_OUTPUT_INFO | SET_SOURCE_OUTPUT_VOLUME | SET_SOURCE_OUTPUT_MUTE | MOVE_SOURCE_OUTPUT => {
            (Record, Own)
        }
        _ => return None,
    })
}

/// The answer to a command that rembro doesn't pass on. A client that may not record is told that
/// there is nothing to record from: Firefox plays and records in one stream, so a page that asks
/// for a microphone and is refused only then loses its sound as well.
fn refusal(command: u32, tag: u32) -> Vec<u8> {
    frame(&match command {
        GET_SOURCE_INFO_LIST => numbers(&[REPLY, tag]),
        LOOKUP_SOURCE | GET_SOURCE_INFO => numbers(&[ERROR, tag, NO_ENTITY]),
        _ => numbers(&[ERROR, tag, ACCESS_DENIED]),
    })
}

/// The streams of one client.
#[derive(Default)]
struct Streams {
    /// Requests for a stream that the server has not answered, by tag, with the client's own tag.
    /// rembro gives them tags that no other request has, so that a client can't use the same tag
    /// twice and pass off the answer to something else as the index of its stream.
    asked: HashMap<u32, (Kind, u32)>,
    next: u32,
    /// The index of each stream, by its channel.
    open: HashMap<(Kind, u32), u32>,
}

/// Checks what a client sends to the server.
struct Requests {
    microphone: bool,
    /// Sent in place of the client's own, if there is one.
    cookie: Option<Vec<u8>>,
    /// Goes before the names of programs, so that the sound server doesn't take them for programs
    /// here that have the same name.
    label: String,
    /// The client's name, with the label.
    name: String,
    /// Whether the client has sent its version, which must come first.
    greeted: bool,
    streams: Arc<Mutex<Streams>>,
    /// The header, and in a frame with a command the rest too, as far as it has arrived.
    buf: Vec<u8>,
    /// Bytes of sound still to come in this frame.
    sound: usize,
    wants_microphone: bool,
}

impl Requests {
    fn new(microphone: bool, cookie: Option<Vec<u8>>, label: String, streams: Arc<Mutex<Streams>>) -> Requests {
        let name = label.clone();
        Requests {
            microphone,
            cookie,
            label,
            name,
            greeted: false,
            streams,
            buf: Vec::new(),
            sound: 0,
            wants_microphone: false,
        }
    }

    /// Takes bytes from the client, and adds what the server should get to `server` and the
    /// answers to refused commands to `refusals`.
    fn take(&mut self, mut data: &[u8], server: &mut Vec<u8>, refusals: &mut Vec<u8>) -> io::Result<()> {
        while !data.is_empty() {
            if self.sound > 0 {
                pass(&mut data, &mut self.sound, server);
                continue;
            }
            if !fill(&mut self.buf, &mut data, HEADER) {
                break;
            }
            let (length, channel, flags) = header(&self.buf);
            if length == 0 || length > MAX_FRAME {
                return Err(malformed());
            }
            if channel != CONTROL {
                if flags > MAX_SEEK_MODE {
                    return Err(malformed());
                }
                server.append(&mut self.buf);
                self.sound = length;
                continue;
            }
            if flags != 0 || length > MAX_COMMAND {
                return Err(malformed());
            }
            if !fill(&mut self.buf, &mut data, HEADER + length) {
                break;
            }
            let frame = std::mem::take(&mut self.buf);
            self.command(Values(&frame[HEADER..]), server, refusals)?;
        }
        Ok(())
    }

    fn command(&mut self, mut args: Values, server: &mut Vec<u8>, refusals: &mut Vec<u8>) -> io::Result<()> {
        let (command, mut tag) = (args.number()?, args.number()?);
        if command != AUTH && !self.greeted {
            return Err(malformed());
        }
        let mut streams = self.streams.lock().unwrap();
        let rule = match rule(command) {
            Some((Kind::Record, _)) if !self.microphone => {
                self.wants_microphone |= command == CREATE_RECORD_STREAM;
                None
            }
            Some((kind, Rule::Own)) => {
                let index = Values(args.0).number()?;
                streams.open.iter().any(|((k, _), i)| *k == kind && *i == index).then_some((kind, Rule::Own))
            }
            rule => rule,
        };
        let Some((kind, rule)) = rule else {
            refusals.extend(refusal(command, tag));
            return Ok(());
        };
        if tag >= OUR_TAGS {
            return Err(malformed());
        }
        if rule == Rule::Create {
            if streams.asked.len() >= MAX_ASKED {
                return Err(malformed());
            }
            let ours = OUR_TAGS + streams.next;
            streams.next = (streams.next + 1) % (1 << 28);
            streams.asked.insert(ours, (kind, tag));
            tag = ours;
        }
        if rule == Rule::Delete {
            streams.open.remove(&(kind, Values(args.0).number()?));
        }
        let mut out = numbers(&[command, tag]);
        if command == AUTH {
            let version = args.number()? & VERSION;
            if version < PROPERTIES_VERSION {
                return Err(malformed());
            }
            self.greeted = true;
            out.extend(numbers(&[version]));
            let theirs = args.blob()?;
            let cookie = self.cookie.as_deref().unwrap_or(theirs);
            out.push(b'x');
            out.extend_from_slice(&(cookie.len() as u32).to_be_bytes());
            out.extend_from_slice(cookie);
        }
        // How a list of properties changes those that are there.
        let mode = match command {
            UPDATE_CLIENT_PROPLIST => Values(args.0).number()?,
            UPDATE_PLAYBACK_STREAM_PROPLIST | UPDATE_RECORD_STREAM_PROPLIST => {
                let mut args = Values(args.0);
                (args.number()?, args.number()?).1
            }
            _ => REPLACE_ALL,
        };
        let of_client = matches!(command, SET_CLIENT_NAME | UPDATE_CLIENT_PROPLIST);
        args.copy(&mut out, &mut |name| {
            let name = match name {
                Some(name) => format!("{} {}", self.label, name),
                // Without a name, the server would go by a property that the client chooses.
                None if mode == REPLACE_ALL => self.name.clone(),
                None => return None,
            };
            if of_client {
                self.name.clone_from(&name);
            }
            Some(name)
        })?;
        server.extend(frame(&out));
        Ok(())
    }
}

/// Follows what the server sends to a client, which passes as it is but for the tags that
/// `Requests` changed.
struct Replies {
    streams: Arc<Mutex<Streams>>,
    /// The header, and the start of a command, as far as they have arrived.
    buf: Vec<u8>,
    /// Bytes still to come in this frame.
    rest: usize,
    /// Answers to refused commands that wait for the end of a frame.
    refusals: Vec<u8>,
}

impl Replies {
    /// As much of a command as `answered` reads: four numbers with their tags.
    const START: usize = 20;

    fn take(&mut self, mut data: &[u8], client: &mut Vec<u8>) -> io::Result<()> {
        loop {
            if self.rest == 0 && self.buf.is_empty() {
                client.append(&mut self.refusals);
            }
            if data.is_empty() {
                return Ok(());
            }
            if self.rest > 0 {
                pass(&mut data, &mut self.rest, client);
                continue;
            }
            if !fill(&mut self.buf, &mut data, HEADER) {
                return Ok(());
            }
            let (length, channel, _) = header(&self.buf);
            if length > MAX_FRAME {
                return Err(malformed());
            }
            let start = if channel == CONTROL { length.min(Self::START) } else { 0 };
            if !fill(&mut self.buf, &mut data, HEADER + start) {
                return Ok(());
            }
            self.answered();
            client.append(&mut self.buf);
            self.rest = length - start;
        }
    }

    /// If the frame in `buf` answers a request for a stream, gives it back the client's tag and
    /// keeps the stream's index.
    fn answered(&mut self) {
        let mut values = Values(&self.buf[HEADER..]);
        let (Ok(command), Ok(tag)) = (values.number(), values.number()) else { return };
        let mut streams = self.streams.lock().unwrap();
        let Some((kind, theirs)) = streams.asked.remove(&tag) else { return };
        if command == REPLY
            && let (Ok(channel), Ok(index)) = (values.number(), values.number())
        {
            streams.open.insert((kind, channel), index);
        }
        let start = numbers(&[command, theirs]);
        self.buf[HEADER..HEADER + start.len()].copy_from_slice(&start);
    }

    /// What to send to the client now to refuse its commands, which is nothing in the middle of a frame.
    fn refuse(&mut self, refusals: Vec<u8>) -> Vec<u8> {
        if self.rest == 0 && self.buf.is_empty() {
            return refusals;
        }
        self.refusals.extend(refusals);
        Vec::new()
    }
}

/// Moves bytes from `data` until `buf` has `size` of them, and reports whether it does.
fn fill(buf: &mut Vec<u8>, data: &mut &[u8], size: usize) -> bool {
    let (now, later) = data.split_at(size.saturating_sub(buf.len()).min(data.len()));
    buf.extend_from_slice(now);
    *data = later;
    buf.len() >= size
}

/// Moves up to `left` bytes from `data` to `out`, and counts them off.
fn pass(data: &mut &[u8], left: &mut usize, out: &mut Vec<u8>) {
    let (now, later) = data.split_at((*left).min(data.len()));
    out.extend_from_slice(now);
    *left -= now.len();
    *data = later;
}

/// The length, channel and flags in a frame's header.
fn header(buf: &[u8]) -> (usize, u32, u32) {
    let number = |i: usize| u32::from_be_bytes([buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]);
    (number(0) as usize, number(4), number(16))
}

/// A frame with a command.
fn frame(command: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER + command.len());
    for n in [command.len() as u32, CONTROL, 0, 0, 0] {
        out.extend_from_slice(&n.to_be_bytes());
    }
    out.extend_from_slice(command);
    out
}

/// Adds a property to a list.
fn property(name: &[u8], value: &str, out: &mut Vec<u8>) {
    let length = value.len() as u32 + 1;
    out.push(b't');
    out.extend_from_slice(name);
    out.push(0);
    out.extend(numbers(&[length]));
    out.push(b'x');
    out.extend_from_slice(&length.to_be_bytes());
    out.extend_from_slice(value.as_bytes());
    out.push(0);
}

fn numbers(values: &[u32]) -> Vec<u8> {
    let mut out = Vec::new();
    for v in values {
        out.push(b'L');
        out.extend_from_slice(&v.to_be_bytes());
    }
    out
}

/// The tagged values left in a command.
struct Values<'a>(&'a [u8]);

impl<'a> Values<'a> {
    fn bytes(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if n > self.0.len() {
            return Err(malformed());
        }
        let (now, later) = self.0.split_at(n);
        self.0 = later;
        Ok(now)
    }

    fn number(&mut self) -> io::Result<u32> {
        match self.bytes(5)? {
            &[b'L', a, b, c, d] => Ok(u32::from_be_bytes([a, b, c, d])),
            _ => Err(malformed()),
        }
    }

    /// A string without its tag and the NUL at its end, or None for a null string.
    fn string(&mut self) -> io::Result<Option<&'a [u8]>> {
        match self.bytes(1)? {
            b"N" => Ok(None),
            b"t" => {
                let end = self.0.iter().position(|&b| b == 0).ok_or_else(malformed)?;
                Ok(self.bytes(end + 1)?.split_last().map(|(_, s)| s))
            }
            _ => Err(malformed()),
        }
    }

    /// Copies the values that are left to `out`, without the properties that programs may not set.
    /// `rename` gets the program's name in each list of properties of a client or stream, and
    /// returns the one to put there.
    fn copy(mut self, out: &mut Vec<u8>, rename: &mut impl FnMut(Option<&str>) -> Option<String>) -> io::Result<()> {
        let mut format = false;
        while let Some(&tag) = self.0.first() {
            let before = self.0;
            let count = before.get(1).map_or(0, |&n| n as usize);
            let more = match tag {
                b'P' => {
                    let name = self.properties(out)?;
                    if !std::mem::take(&mut format)
                        && let Some(name) = rename(name.as_deref())
                    {
                        property(NAME, &name, out);
                    }
                    out.push(b'N');
                    continue;
                }
                b'f' => {
                    format = true;
                    1
                }
                b't' => {
                    self.string()?;
                    0
                }
                b'x' => {
                    self.blob()?;
                    0
                }
                // A null string and the booleans.
                b'N' | b'0' | b'1' => 1,
                b'B' => 2,
                b'L' | b'V' => 5,
                b'a' => 7,
                b'R' | b'r' | b'U' | b'T' => 9,
                // A channel map, and a volume for each channel.
                b'm' => 2 + count,
                b'v' => 2 + 4 * count,
                _ => return Err(malformed()),
            };
            self.bytes(more)?;
            out.extend_from_slice(&before[..before.len() - self.0.len()]);
        }
        Ok(())
    }

    /// Bytes with their length before them.
    fn blob(&mut self) -> io::Result<&'a [u8]> {
        match self.bytes(5)? {
            &[b'x', a, b, c, d] => self.bytes(u32::from_be_bytes([a, b, c, d]) as usize),
            _ => Err(malformed()),
        }
    }

    /// Copies a list of properties, but for its end and the program's name, which it returns. Each
    /// is a name, the length of its value, and the value, and a null string ends them.
    fn properties(&mut self, out: &mut Vec<u8>) -> io::Result<Option<String>> {
        out.extend_from_slice(self.bytes(1)?);
        let mut program = None;
        loop {
            let before = self.0;
            let Some(name) = self.string()? else { return Ok(program) };
            let length = self.number()?;
            let value = self.blob()?;
            if length as usize != value.len() {
                return Err(malformed());
            }
            if name == NAME {
                // The server ignores a value that is not a string.
                let value = value.split(|&b| b == 0).next().unwrap_or_default();
                program = Some(String::from_utf8_lossy(value).into_owned());
            } else if PROPERTIES.iter().any(|p| p.as_bytes() == name) {
                out.extend_from_slice(&before[..before.len() - self.0.len()]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The two directions of one connection.
    struct Gate {
        requests: Requests,
        replies: Replies,
    }

    impl Gate {
        fn new(microphone: bool) -> Gate {
            let streams = Arc::new(Mutex::new(Streams::default()));
            let mut requests = Requests::new(microphone, None, "[web]".into(), streams.clone());
            requests.greeted = true;
            Gate { requests, replies: Replies { streams, buf: Vec::new(), rest: 0, refusals: Vec::new() } }
        }

        /// What reaches the server, and what the client gets back at once.
        fn send(&mut self, data: &[u8]) -> io::Result<(Vec<u8>, Vec<u8>)> {
            let (mut server, mut refusals) = (Vec::new(), Vec::new());
            self.requests.take(data, &mut server, &mut refusals)?;
            Ok((server, self.replies.refuse(refusals)))
        }

        fn reply(&mut self, data: &[u8]) -> Vec<u8> {
            let mut client = Vec::new();
            self.replies.take(data, &mut client).unwrap();
            client
        }

        /// Creates a stream, and returns the tag that the server saw.
        fn create(&mut self, command: u32, channel: u32, index: u32) -> u32 {
            let (server, _) = self.send(&message(command, 7, &[])).unwrap();
            let tag = sent_tag(&server);
            let answer = self.reply(&message(REPLY, tag, &numbers(&[channel, index, 4096])));
            assert_eq!(answer, message(REPLY, 7, &numbers(&[channel, index, 4096])));
            tag
        }

        fn allows(&mut self, command: u32, args: &[u32]) -> bool {
            let request = message(command, 9, &numbers(args));
            let (server, refusal) = self.send(&request).unwrap();
            if server.is_empty() {
                assert_eq!(refusal, super::refusal(command, 9));
                return false;
            }
            assert!(refusal.is_empty());
            assert_eq!(server, request);
            true
        }
    }

    fn message(command: u32, tag: u32, args: &[u8]) -> Vec<u8> {
        frame(&[numbers(&[command, tag]).as_slice(), args].concat())
    }

    fn denied(tag: u32) -> Vec<u8> {
        message(ERROR, tag, &numbers(&[ACCESS_DENIED]))
    }

    fn sound(channel: u32, flags: u32, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        for n in [data.len() as u32, channel, 0, 0, flags] {
            out.extend(n.to_be_bytes());
        }
        out.extend(data);
        out
    }

    fn sent_tag(frame: &[u8]) -> u32 {
        u32::from_be_bytes(frame[HEADER + 6..HEADER + 10].try_into().unwrap())
    }

    fn properties(list: &[(&str, &str)]) -> Vec<u8> {
        let mut out = vec![b'P'];
        for (name, value) in list {
            let length = value.len() as u32 + 1;
            out.extend([b"t", name.as_bytes(), b"\0"].concat());
            out.extend(numbers(&[length]));
            out.push(b'x');
            out.extend(length.to_be_bytes());
            out.extend([value.as_bytes(), b"\0"].concat());
        }
        out.push(b'N');
        out
    }

    fn auth(version: u32) -> Vec<u8> {
        let cookie = [&b"x\0\0\x01\0"[..], &[0xaa; 256]].concat();
        message(AUTH, 0, &[numbers(&[version]), cookie].concat())
    }

    /// The arguments with which paplay 17 asks for a stream with these properties, and a sound
    /// format with some, which it doesn't send itself.
    fn playback(list: &[(&str, &str)], format: &[(&str, &str)]) -> Vec<u8> {
        let mut out = b"a\x03\x02\0\0\xbb\x80m\x02\x01\x02L\xff\xff\xff\xffNL\xff\xff\xff\xff0".to_vec();
        out.extend(b"L\xff\xff\xff\xffL\xff\xff\xff\xffL\xff\xff\xff\xffL\0\0\0\0v\x02\0\x01\0\0\0\x01\0\0");
        out.extend(b"000000000");
        out.extend(properties(list));
        out.extend(b"0000000B\x01fB\x01");
        out.extend(properties(format));
        out
    }

    /// What paplay sends to play a file, with these properties for itself and for its stream.
    fn session(version: u32, tag: u32, client: &[(&str, &str)], stream: &[(&str, &str)]) -> Vec<u8> {
        [
            auth(version),
            message(SET_CLIENT_NAME, 1, &properties(client)),
            message(CREATE_PLAYBACK_STREAM, tag, &playback(stream, &[("format.rate", "48000")])),
            sound(0, 0, &[1; 5000]),
            message(DRAIN_PLAYBACK_STREAM, 3, &numbers(&[0])),
            message(DELETE_PLAYBACK_STREAM, 4, &numbers(&[0])),
        ]
        .concat()
    }

    #[test]
    fn playback_passes() {
        let file = ("media.name", "tone.wav");
        let sent = session(0xc000_0023, 2, &[("application.name", "paplay"), file], &[file]);
        // Without the flags that offer shared memory, with rembro's tag on the new stream, and with
        // the target's label in the names.
        let named = [file, ("application.name", "[web] paplay")];
        let expected = session(0x23, OUR_TAGS, &named, &named);
        for size in [1, 7, 21, 4096, sent.len()] {
            let mut gate = Gate::new(false);
            let mut server = Vec::new();
            for part in sent.chunks(size) {
                let (more, refusals) = gate.send(part).unwrap();
                assert!(refusals.is_empty());
                server.extend(more);
            }
            assert!(server == expected, "in parts of {size} bytes");
        }
    }

    #[test]
    fn the_cookie_comes_from_here() {
        let mut gate = Gate::new(false);
        gate.requests.cookie = Some(vec![0x55; COOKIE]);
        let (server, _) = gate.send(&auth(35)).unwrap();
        let cookie = [&b"x\0\0\x01\0"[..], &[0x55; COOKIE]].concat();
        assert_eq!(server, message(AUTH, 0, &[numbers(&[35]), cookie].concat()));
    }

    #[test]
    fn sound_does_not_wait_for_its_frame() {
        let mut gate = Gate::new(false);
        let data = sound(0, 0, &[1; 5000]);
        assert_eq!(gate.send(&data[..100]).unwrap().0, &data[..100]);
        assert_eq!(gate.send(&data[100..]).unwrap().0, &data[100..]);
    }

    #[test]
    fn commands() {
        // PulseAudio 17 knows 105 commands.
        let allowed = |microphone| -> Vec<u32> {
            let passes = |command: &u32| {
                let mut gate = Gate::new(microphone);
                gate.create(CREATE_PLAYBACK_STREAM, 0, 40);
                if microphone {
                    gate.create(CREATE_RECORD_STREAM, 0, 50);
                }
                let args = match rule(*command) {
                    Some((Kind::Record, Rule::Own)) => numbers(&[50]),
                    _ if *command == AUTH => auth(40)[HEADER + 10..].to_vec(),
                    _ => numbers(&[40, 40]),
                };
                let (server, refusal) = gate.send(&message(*command, 8, &args)).unwrap();
                assert_eq!(server.is_empty(), !refusal.is_empty());
                !server.is_empty()
            };
            (0..200).filter(passes).collect()
        };
        let playing = [3, 4, 8, 9, 10, 12, 14, 20, 21, 22, 29, 35, 37, 41, 42, 43, 46, 60, 67, 69, 72, 74, 81, 82];
        assert_eq!(allowed(false), playing);
        let recording = [5, 6, 11, 23, 24, 31, 47, 57, 58, 59, 68, 73, 75, 80, 98, 99];
        let mut both = [&playing[..], &recording].concat();
        both.sort();
        assert_eq!(allowed(true), both);
    }

    #[test]
    fn only_recording_asks_for_the_microphone() {
        let mut gate = Gate::new(false);
        gate.send(&session(35, 2, &[], &[])).unwrap();
        gate.send(&message(GET_SOURCE_INFO_LIST, 5, &[])).unwrap();
        assert!(!gate.requests.wants_microphone);
        gate.send(&message(CREATE_RECORD_STREAM, 6, &[])).unwrap();
        assert!(gate.requests.wants_microphone);
    }

    #[test]
    fn no_sources_without_the_microphone() {
        let mut gate = Gate::new(false);
        let mut answer = |command| gate.send(&message(command, 5, &[])).unwrap();
        assert_eq!(answer(GET_SOURCE_INFO_LIST), (vec![], message(REPLY, 5, &[])));
        for command in [GET_SOURCE_INFO, LOOKUP_SOURCE] {
            assert_eq!(answer(command), (vec![], message(ERROR, 5, &numbers(&[NO_ENTITY]))));
        }
        assert_eq!(answer(CREATE_RECORD_STREAM), (vec![], denied(5)));
    }

    #[test]
    fn only_its_own_streams() {
        let mut gate = Gate::new(true);
        assert!(!gate.allows(SET_SINK_INPUT_VOLUME, &[40]));
        gate.create(CREATE_PLAYBACK_STREAM, 0, 40);
        gate.create(CREATE_RECORD_STREAM, 0, 50);
        for command in [GET_SINK_INPUT_INFO, SET_SINK_INPUT_VOLUME, SET_SINK_INPUT_MUTE, MOVE_SINK_INPUT] {
            assert!(gate.allows(command, &[40]));
            assert!(!gate.allows(command, &[41]));
            assert!(!gate.allows(command, &[50]));
        }
        assert!(gate.allows(SET_SOURCE_OUTPUT_VOLUME, &[50]));
        assert!(!gate.allows(SET_SOURCE_OUTPUT_VOLUME, &[40]));
        // Deleting the other kind of stream on the same channel changes nothing.
        assert!(gate.allows(DELETE_RECORD_STREAM, &[0]));
        assert!(gate.allows(SET_SINK_INPUT_VOLUME, &[40]));
        assert!(gate.allows(DELETE_PLAYBACK_STREAM, &[0]));
        assert!(!gate.allows(SET_SINK_INPUT_VOLUME, &[40]));
    }

    #[test]
    fn an_answer_to_something_else_is_no_stream() {
        let mut gate = Gate::new(false);
        let tag = gate.create(CREATE_PLAYBACK_STREAM, 0, 40);
        // The server answers this with numbers that the client picks, here with the tag of a
        // request for a stream that comes right after it.
        assert!(gate.allows(SET_PLAYBACK_STREAM_BUFFER_ATTR, &[0, 1, 66]));
        gate.send(&message(CREATE_PLAYBACK_STREAM, 9, &[])).unwrap();
        let answer = message(REPLY, 9, &numbers(&[1, 66]));
        assert_eq!(gate.reply(&answer), answer);
        assert!(!gate.allows(SET_SINK_INPUT_VOLUME, &[66]));
        // Nor may a client use rembro's tags, or the server's refusal make a stream.
        assert!(gate.send(&message(GET_SERVER_INFO, tag + 1, &[])).is_err());
        assert_eq!(gate.reply(&message(ERROR, tag + 1, &numbers(&[1, 66]))), message(ERROR, 9, &numbers(&[1, 66])));
        assert!(!gate.allows(SET_SINK_INPUT_VOLUME, &[66]));
    }

    #[test]
    fn properties_that_do_things_are_dropped() {
        let kept = [("media.name", "tone"), ("media.title", "Tone")];
        let named = [kept[0], kept[1], ("application.name", "[web]")];
        let all = [
            ("filter.apply", "ladspa-sink"),
            kept[0],
            ("filter.apply.ladspa-sink.parameters", "plugin=/tmp/x.so"),
            ("debug.wav-path", "/home/me/.profile"),
            ("audioconvert.filter-graph.0", "{}"),
            ("media.class", "Audio/Source"),
            ("media.role", "phone"),
            ("application.id", "org.mozilla.firefox"),
            ("application.process.binary", "ekiga"),
            ("application.process.id", "1234"),
            kept[1],
            ("remote.name", "x"),
            ("media.name.x", ""),
        ];
        let mode = numbers(&[2]);
        for command in [CREATE_PLAYBACK_STREAM, CREATE_RECORD_STREAM] {
            let (server, _) = Gate::new(true).send(&message(command, 1, &playback(&all, &all))).unwrap();
            assert_eq!(server, message(command, sent_tag(&server), &playback(&named, &kept)));
        }
        let (server, _) = Gate::new(true).send(&message(SET_CLIENT_NAME, 1, &properties(&all))).unwrap();
        assert_eq!(server, message(SET_CLIENT_NAME, 1, &properties(&named)));
        for command in [UPDATE_CLIENT_PROPLIST, UPDATE_PLAYBACK_STREAM_PROPLIST, UPDATE_RECORD_STREAM_PROPLIST] {
            let channel = if command == UPDATE_CLIENT_PROPLIST { vec![] } else { numbers(&[0]) };
            let args = |list| [channel.clone(), mode.clone(), properties(list)].concat();
            let (server, _) = Gate::new(true).send(&message(command, 1, &args(&all))).unwrap();
            assert_eq!(server, message(command, 1, &args(&kept)));
        }
    }

    #[test]
    fn names_have_the_label() {
        let mut gate = Gate::new(false);
        let mut sends = |command, before: &[u32], list: &[u8]| {
            let (server, _) = gate.send(&message(command, 1, &[&numbers(before), list].concat())).unwrap();
            server[HEADER + 10 + before.len() * 5..].to_vec()
        };
        let name = |name| properties(&[("application.name", name)]);
        // A client that has given no name, and one that has.
        assert_eq!(sends(CREATE_PLAYBACK_STREAM, &[], &properties(&[])), name("[web]"));
        assert_eq!(sends(SET_CLIENT_NAME, &[], &name("Firefox")), name("[web] Firefox"));
        assert_eq!(sends(CREATE_PLAYBACK_STREAM, &[], &properties(&[])), name("[web] Firefox"));
        assert_eq!(sends(CREATE_PLAYBACK_STREAM, &[], &name("mpv")), name("[web] mpv"));
        // An update that takes away the other properties, and those that leave them.
        assert_eq!(sends(UPDATE_PLAYBACK_STREAM_PROPLIST, &[0, REPLACE_ALL], &properties(&[])), name("[web] Firefox"));
        for mode in [1, 2] {
            assert_eq!(sends(UPDATE_PLAYBACK_STREAM_PROPLIST, &[0, mode], &properties(&[])), properties(&[]));
            assert_eq!(sends(UPDATE_PLAYBACK_STREAM_PROPLIST, &[0, mode], &name("mpv")), name("[web] mpv"));
        }
        assert_eq!(sends(UPDATE_CLIENT_PROPLIST, &[2], &name("Nightly")), name("[web] Nightly"));
        assert_eq!(sends(CREATE_PLAYBACK_STREAM, &[], &properties(&[])), name("[web] Nightly"));
        // Values that are no strings, which the server would ignore.
        for (value, expected) in
            [(&b"a"[..], "[web] a"), (b"a\0b\0", "[web] a"), (b"\xff\0", "[web] \u{fffd}"), (b"", "[web] ")]
        {
            let length = value.len() as u32;
            let list = [b"Ptapplication.name\0", &numbers(&[length])[..], b"x", &length.to_be_bytes(), value, b"N"];
            assert_eq!(sends(CREATE_PLAYBACK_STREAM, &[], &list.concat()), name(expected));
        }
    }

    #[test]
    fn clients_say_first_that_they_know_properties() {
        let client = message(SET_CLIENT_NAME, 1, &properties(&[]));
        for (first, passes) in [(auth(13), true), (auth(0xc000_0023), true), (auth(12), false), (client.clone(), false)]
        {
            let mut gate = Gate::new(false);
            gate.requests.greeted = false;
            assert_eq!(gate.send(&first).is_ok(), passes);
            assert_eq!(gate.send(&client).is_ok(), passes);
        }
    }

    #[test]
    fn refusals_go_between_frames() {
        let mut gate = Gate::new(true);
        let first = sound(0, 0, &[2; 300]);
        let second = message(REPLY, 4, &numbers(&[1; 20]));
        assert_eq!(gate.reply(&first[..50]), &first[..50]);
        let (_, now) = gate.send(&message(51, 5, &[])).unwrap();
        assert!(now.is_empty());
        let rest = [&first[50..], &second[..30]].concat();
        assert_eq!(gate.reply(&rest), [&first[50..], &denied(5)].concat());
        let (_, now) = gate.send(&message(51, 6, &[])).unwrap();
        assert!(now.is_empty());
        assert_eq!(gate.reply(&second[30..]), [&second[..], &denied(6)].concat());
        assert_eq!(gate.send(&message(51, 7, &[])).unwrap().1, denied(7));
    }

    #[test]
    fn malformed_frames_are_errors() {
        let list = |tail: &[u8]| [b"Ptmedia.name\0", tail].concat();
        let commands = [
            b"L\0\0".to_vec(),
            b"q".to_vec(),
            b"tno end".to_vec(),
            b"m\x02\x01".to_vec(),
            b"v\xff\0\0\0\0".to_vec(),
            b"v".to_vec(),
            b"x\xff\xff\xff\xffab".to_vec(),
            b"P".to_vec(),
            list(b""),
            list(b"N"),
            list(b"L\0\0\0\x01x\0\0\0\x02aa"),
            list(b"L\0\0\0\x01x\0\0\0\x01a"),
        ];
        let mut frames: Vec<Vec<u8>> = commands.iter().map(|args| message(SUBSCRIBE, 1, args)).collect();
        let mut flagged = message(SUBSCRIBE, 1, &numbers(&[1]));
        flagged[19] = 1;
        frames.extend([
            flagged,
            frame(b"L\0\0\0\x08"),
            message(AUTH, 0, b"N"),
            message(SET_SINK_INPUT_VOLUME, 1, &[]),
            message(DELETE_PLAYBACK_STREAM, 1, &[]),
            sound(0, 0, &[]),
            // A seek mode there isn't, and sound in shared memory.
            sound(0, 4, &[1]),
            sound(0, 0x8000_0000, &[0; 16]),
            [(MAX_FRAME as u32 + 1).to_be_bytes().as_slice(), &[0; 16]].concat(),
            [(MAX_COMMAND as u32 + 1).to_be_bytes().as_slice(), &[0xff; 4], &[0; 12]].concat(),
        ]);
        for frame in frames {
            assert!(Gate::new(false).send(&frame).is_err(), "{frame:x?}");
        }
        let mut gate = Gate::new(false);
        assert!((0..=MAX_ASKED).any(|_| gate.send(&message(CREATE_PLAYBACK_STREAM, 1, &[])).is_err()));
    }

    #[test]
    fn noise_does_not_panic() {
        let mut state = 1u32;
        let mut random = |below: usize| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (state >> 8) as usize % below
        };
        let sent = session(35, 2, &[("application.name", "paplay")], &[("media.name", "tone.wav")]);
        for _ in 0..20_000 {
            let mut data = sent.clone();
            for _ in 0..random(4) + 1 {
                let at = random(1200);
                data[at] = random(256) as u8;
            }
            let mut gate = Gate::new(true);
            for part in data.chunks(random(900) + 1) {
                let _ = gate.replies.take(part, &mut Vec::new());
                if gate.send(part).is_err() {
                    break;
                }
            }
        }
    }
}
