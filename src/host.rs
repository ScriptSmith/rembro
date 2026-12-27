//! rembro's side of a session: the agent connection, forwards, signals and shared steps.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, RecvError, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread;
use std::time::{Duration, Instant};

use serde::de::DeserializeOwned;
use serde_json::Value;

use crate::boot::{self, AgentBin};
use crate::browser::{Family, Resolved};
use crate::cli::{Browse, Cli, Command, Common};
use crate::mux::{Handler, Mux, Sock};
use crate::output::{Outputs, Sink};
use crate::proto::{Addr, Call, Event, Info, Open, PROTOCOL};
use crate::target::Target;
use crate::util::PortSpec;
use crate::{attach, install, local, profile, remote, run};
use crate::{pulse, sys, util, x11};

pub const DEBUG_ID: u32 = 1;
pub const WAYLAND_ID: u32 = 2;
pub const X11_ID: u32 = 3;
pub const PULSE_ID: u32 = 4;

pub enum HostEvent {
    Agent(Event),
    /// The connection with this ID ended.
    AgentClosed(u32),
    Signal(i32),
    BrowserExited(Option<i32>, Option<i32>),
    /// The target's debugging port, which a reconnect could not have at first.
    DebugPort(u16),
    /// The port watcher found a new HTTP server.
    NewServer(String),
    Reconnected(Box<Link>),
}

/// Something on this machine that connections accepted in the target are joined to.
pub enum Endpoint {
    Tcp(SocketAddr),
    Unix(PathBuf),
    /// The X server, for clients that present this cookie.
    X11(x11::Display, Option<Vec<u8>>),
    /// The sound server, for programs in the target with this label to play sound, and with
    /// `microphone` to record it.
    Pulse {
        server: pulse::Server,
        microphone: bool,
        label: String,
    },
    /// An HTTP server that clients reach at `target_port` in the target. Firefox's debugging
    /// server refuses a Host header that names any port but its own, so the port in each
    /// request's Host is changed from `target_port` to `addr`'s.
    Http {
        addr: SocketAddr,
        target_port: u16,
    },
    Pending(&'static str),
}

/// The session's events. The end of a connection counts only while the session uses it, so
/// `recv` leaves out those of connections that failed as they started or were replaced.
pub struct Events {
    from: Receiver<HostEvent>,
    /// The connection in use.
    link: Cell<u32>,
    /// Other connections that have ended, one of which may still be about to be used.
    ended: RefCell<Vec<u32>>,
}

impl Events {
    pub fn recv(&self) -> Result<HostEvent, RecvError> {
        loop {
            if let Some(e) = self.current(self.from.recv()?) {
                return Ok(e);
            }
        }
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<HostEvent, RecvTimeoutError> {
        let deadline = Instant::now() + timeout;
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if let Some(e) = self.current(self.from.recv_timeout(left)?) {
                return Ok(e);
            }
        }
    }

    fn current(&self, event: HostEvent) -> Option<HostEvent> {
        match event {
            HostEvent::AgentClosed(link) if link != self.link.get() => {
                self.ended.borrow_mut().push(link);
                None
            }
            e => Some(e),
        }
    }

    /// Takes `link` as the connection in use, and returns whether it has already ended.
    fn switch(&self, link: u32) -> bool {
        self.link.set(link);
        self.ended.take().contains(&link)
    }
}

/// Answers the agent on one connection. The copies for a session's connections share its forwards.
#[derive(Clone)]
pub struct HostHandler {
    forwards: Arc<Mutex<HashMap<u32, Endpoint>>>,
    outputs: Arc<Outputs>,
    link: u32,
}

impl HostHandler {
    pub fn set_forward(&self, id: u32, endpoint: Endpoint) {
        self.forwards.lock().unwrap().insert(id, endpoint);
    }
}

impl Handler for HostHandler {
    fn call(&self, _mux: &Arc<Mux>, _call: Value) -> Result<Value, String> {
        Err("rembro does not take requests from the agent".into())
    }

    // The agent can reach only the endpoints this session registered, and send only the output
    // of programs that rembro started.
    fn open(&self, _mux: &Arc<Mux>, target: Value) -> Result<Sock, String> {
        let id = match serde_json::from_value(target) {
            Ok(Open::Forward { id }) => id,
            Ok(Open::Output { proc, stream }) => {
                return self.outputs.open(proc, stream).ok_or("other: not permitted".into());
            }
            _ => return Err("other: not permitted".into()),
        };
        let forwards = self.forwards.lock().unwrap();
        match forwards.get(&id) {
            Some(Endpoint::Tcp(a)) => TcpStream::connect(a)
                .map(|s| {
                    let _ = s.set_nodelay(true);
                    Sock::Tcp(s)
                })
                .map_err(|e| format!("refused: {e}")),
            #[cfg(unix)]
            Some(Endpoint::Unix(p)) => UnixStream::connect(p).map(Sock::Unix).map_err(|e| format!("refused: {e}")),
            #[cfg(not(unix))]
            Some(Endpoint::Unix(p)) => Err(format!("refused: cannot connect to {} here", p.display())),
            Some(Endpoint::X11(d, cookie)) => d.gate(cookie.clone()),
            Some(Endpoint::Pulse { server, microphone, label }) => server.gate(*microphone, label),
            Some(Endpoint::Http { addr, target_port }) => http_gate(*addr, *target_port),
            Some(Endpoint::Pending(why)) => Err(format!("refused: {why}")),
            None => Err("other: not permitted".into()),
        }
    }

    fn event(&self, event: Value) {
        match serde_json::from_value(event) {
            // The agent checks URLs too, but a compromised target could send anything, and a
            // "URL" such as --renderer-cmd-prefix=... would reach the browser as an option.
            Ok(Event::Open { url }) if !util::is_web_url(&url) => {
                eprintln!("rembro: ignored a request from the target to open something that is not an http(s) URL");
            }
            Ok(e) => self.outputs.send(HostEvent::Agent(e)),
            Err(_) => {}
        }
    }

    fn closed(&self) {
        self.outputs.send(HostEvent::AgentClosed(self.link));
    }
}

/// Joins a client to the HTTP server at `addr` once its Host header names `addr`'s port in
/// place of `target_port`. Only the first request needs it: Firefox's server closes each
/// connection after one response, and a WebSocket carries no more HTTP after the upgrade.
fn http_gate(addr: SocketAddr, target_port: u16) -> Result<Sock, String> {
    let server = TcpStream::connect(addr).map_err(|e| format!("refused: {e}"))?;
    let _ = server.set_nodelay(true);
    let (outer, mut client) = Sock::pair().map_err(|e| format!("other: {e}"))?;
    thread::spawn(move || -> io::Result<()> {
        client.set_timeout(Some(Duration::from_secs(30)));
        let mut buf = Vec::new();
        let mut chunk = [0u8; 4096];
        let end = loop {
            if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                break i + 4;
            }
            let n = client.read(&mut chunk)?;
            if n == 0 || buf.len() > 64 * 1024 {
                return Ok(());
            }
            buf.extend_from_slice(&chunk[..n]);
        };
        client.set_timeout(None);
        let mut server = Sock::Tcp(server);
        server.write_all(&with_host_port(&buf[..end], target_port, addr.port()))?;
        server.write_all(&buf[end..])?;
        client.join(server)
    });
    Ok(outer)
}

/// An HTTP request head with the port in its Host header changed from `from` to `to`. The
/// host name stays, so that the server can still refuse names it does not know.
fn with_host_port(head: &[u8], from: u16, to: u16) -> Vec<u8> {
    let Ok(text) = std::str::from_utf8(head) else { return head.to_vec() };
    let from = format!(":{from}");
    let lines: Vec<String> = text
        .split("\r\n")
        .enumerate()
        .map(|(i, line)| match line.split_once(':') {
            Some((name, value)) if i > 0 && name.eq_ignore_ascii_case("host") => match value.trim().strip_suffix(&from)
            {
                Some(host) => format!("{name}: {host}:{to}"),
                None => line.to_string(),
            },
            _ => line.to_string(),
        })
        .collect();
    lines.join("\r\n").into_bytes()
}

/// One connection to an agent: its mux and the transport process carrying it.
pub struct Link {
    id: u32,
    mux: Arc<Mux>,
    child: Child,
    info: Info,
}

impl Link {
    fn start(target: &Target, bin: &AgentBin, handler: &HostHandler, verbose: bool) -> Result<Link, String> {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let started = boot::start(target, bin, verbose)?;
        let handler = HostHandler { link: id, ..handler.clone() };
        let mux = Mux::start(started.stdout, started.stdin, Arc::new(handler), false);
        let mut child = started.child;
        let info: Info = match mux.call(&Call::Info) {
            Ok(i) => i,
            Err(e) => {
                mux.shutdown();
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("the agent did not answer: {e}"));
            }
        };
        if info.protocol != PROTOCOL {
            mux.shutdown();
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!(
                "the agent speaks protocol {} and this rembro speaks {PROTOCOL}; pass a matching build with --agent",
                info.protocol
            ));
        }
        Ok(Link { id, mux, child, info })
    }

    /// Closes the connection, and waits up to `limit` for the agent to clean up and exit.
    fn close(mut self, limit: Duration) {
        self.mux.shutdown();
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            if let Ok(Some(_)) = self.child.try_wait() {
                return;
            }
            thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The current mux, which a reconnect replaces.
pub struct Conn(RwLock<Arc<Mux>>);

impl Conn {
    pub fn mux(&self) -> Arc<Mux> {
        self.0.read().unwrap().clone()
    }

    /// Makes a call, which a signal ends.
    pub fn call<T: DeserializeOwned + Send + 'static>(&self, call: &Call) -> Result<T, String> {
        let mux = self.mux();
        let call = serde_json::to_value(call).map_err(|e| e.to_string())?;
        until_signal(move || mux.call(&call))
    }
}

pub struct Session {
    /// Known only to this session's agents, so that a new one can end the one before it.
    id: String,
    pub conn: Arc<Conn>,
    link: Mutex<Option<Link>>,
    pub handler: Arc<HostHandler>,
    pub events: Events,
    pub sender: Sender<HostEvent>,
    pub info: Info,
    pub target: Target,
    /// The target as the user wrote it.
    pub label: String,
    bin: Arc<AgentBin>,
    pub verbose: bool,
    pub quiet: bool,
    /// Tells background threads (the port watcher, reconnects) to stop.
    pub stopping: Arc<AtomicBool>,
    reconnecting: Cell<bool>,
    /// Set when `wait_exit` gives up on a program. The agent then probably doesn't answer either.
    silent: Cell<bool>,
}

impl Session {
    pub fn forward(&self, id: u32, endpoint: Endpoint) {
        self.handler.set_forward(id, endpoint);
    }

    pub fn call<T: DeserializeOwned + Send + 'static>(&self, call: &Call) -> Result<T, String> {
        self.conn.call(call)
    }

    /// Sends a signal to a program in the target, without waiting for the agent to do it.
    pub fn kill(&self, proc: u32, signal: i32) {
        self.conn.mux().tell(&Call::Kill { proc, signal });
    }

    /// Starts a program in the target and returns its number. With `output`, its
    /// `Event::Exited` comes once all its output has gone there.
    pub fn spawn(
        &self,
        argv: Vec<String>,
        env: Vec<(String, String)>,
        unset: Vec<String>,
        shim: bool,
        output: Option<[Sink; 2]>,
    ) -> Result<u32, String> {
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let proc = NEXT.fetch_add(1, Ordering::Relaxed);
        let spawn = Call::Spawn { proc, argv, env, unset, shim, output: output.is_some() };
        if let Some(sinks) = output {
            self.handler.outputs.expect(proc, sinks)?;
        }
        if let Err(e) = self.call::<Value>(&spawn) {
            self.handler.outputs.forget(proc);
            return Err(e);
        }
        Ok(proc)
    }

    /// Starts connecting again in the background, unless that is under way; a
    /// `HostEvent::Reconnected` follows.
    pub fn reconnect(&self) {
        if self.reconnecting.replace(true) {
            return;
        }
        let (target, bin, handler, tx, stop) =
            (self.target.clone(), self.bin.clone(), self.handler.clone(), self.sender.clone(), self.stopping.clone());
        let (label, verbose) = (self.label.clone(), self.verbose);
        thread::spawn(move || {
            let mut delay = Duration::from_secs(1);
            while !stop.load(Ordering::SeqCst) {
                thread::sleep(delay);
                if stop.load(Ordering::SeqCst) {
                    return;
                }
                match Link::start(&target, &bin, &handler, verbose) {
                    Ok(link) => {
                        if stop.load(Ordering::SeqCst) {
                            link.close(CLOSE);
                        } else {
                            let _ = tx.send(HostEvent::Reconnected(Box::new(link)));
                        }
                        return;
                    }
                    Err(e) => {
                        if verbose || delay >= Duration::from_secs(8) {
                            eprintln!("rembro: still cannot reach {label}: {e}");
                        }
                        delay = (delay * 2).min(Duration::from_secs(15));
                    }
                }
            }
        });
    }

    /// Swaps in a new connection from `reconnect`.
    pub fn install(&self, link: Box<Link>) {
        self.reconnecting.set(false);
        if self.events.switch(link.id) {
            let _ = self.sender.send(HostEvent::AgentClosed(link.id));
        }
        *self.conn.0.write().unwrap() = link.mux.clone();
        if let Some(old) = self.link.lock().unwrap().replace(*link) {
            thread::spawn(move || old.close(CLOSE));
        }
    }

    fn close(self) {
        self.handler.outputs.hurry();
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(link) = self.link.lock().unwrap().take() {
            link.close(if self.silent.get() { Duration::from_secs(1) } else { CLOSE });
        }
    }
}

/// How long the agent gets to stop what it started and delete its files.
const CLOSE: Duration = Duration::from_secs(5);

/// Set once the session is up; before that a signal ends rembro at once.
static READY: AtomicBool = AtomicBool::new(false);

/// The first signal that told rembro to end since the session came up, or 0.
static SIGNALLED: AtomicI32 = AtomicI32::new(0);

pub fn signalled() -> Option<i32> {
    Some(SIGNALLED.load(Ordering::SeqCst)).filter(|&s| s != 0)
}

/// Runs `f`, which waits for the target or for a program here, and stops waiting when a signal
/// comes, so that one that doesn't answer can't keep the main thread from it.
pub fn until_signal<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    let (tx, rx) = mpsc::channel();
    if signalled().is_none() {
        thread::spawn(move || tx.send(f()));
    }
    while signalled().is_none() {
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
    Err("rembro is ending".into())
}

/// Prints a message, unless a signal comes while nobody reads stderr.
pub fn say(message: String) {
    let _ = until_signal(move || {
        eprintln!("{message}");
        Ok(())
    });
}

fn connect(target_arg: &str, common: &Common) -> Result<Session, String> {
    let target = Target::parse(target_arg)?;
    if target == Target::Local && !cfg!(target_os = "linux") {
        return Err(boot::LOCAL_NEEDS_LINUX.into());
    }
    let (tx, rx) = mpsc::channel();
    let outputs = Outputs::new(tx.clone());
    let signals = outputs.clone();
    // This must come before any other thread starts.
    sys::on_signals(move |sig| {
        if !READY.load(Ordering::SeqCst) {
            std::process::exit(128 + sig);
        }
        let _ = SIGNALLED.compare_exchange(0, sig, Ordering::SeqCst, Ordering::SeqCst);
        signals.signal(sig);
    });
    let bin = Arc::new(AgentBin::load(common.agent.as_deref(), common.verbose)?);
    let handler = Arc::new(HostHandler { forwards: Arc::default(), outputs, link: 0 });
    let link = Link::start(&target, &bin, &handler, common.verbose)?;
    let info = link.info.clone();
    if common.verbose {
        eprintln!(
            "rembro: agent running on {} ({}, uid {}{})",
            info.hostname,
            info.arch,
            info.uid,
            info.proxy.as_ref().map(|p| format!(", proxy {p}")).unwrap_or_default()
        );
    }
    READY.store(true, Ordering::SeqCst);
    Ok(Session {
        id: util::secret(),
        conn: Arc::new(Conn(RwLock::new(link.mux.clone()))),
        events: Events { from: rx, link: Cell::new(link.id), ended: RefCell::default() },
        link: Mutex::new(Some(link)),
        handler,
        sender: tx,
        info,
        target,
        label: target_arg.to_string(),
        bin,
        verbose: common.verbose,
        quiet: common.quiet,
        stopping: Arc::new(AtomicBool::new(false)),
        reconnecting: Cell::new(false),
        silent: Cell::new(false),
    })
}

pub fn run(mut cli: Cli) -> Result<i32, String> {
    match &cli.command {
        Some(Command::Run(r)) => {
            let s = connect(&r.target, &cli.common)?;
            let result = ended(run::run(r, &s, &cli.common));
            s.close();
            result
        }
        Some(Command::Install(i)) => {
            let s = connect(&i.target, &cli.common)?;
            let result = ended(install::run(i, &s));
            s.close();
            result
        }
        Some(Command::Profiles(p)) => profile::command(p),
        None => {
            let b = &mut cli.browse;
            let target = b.take_target()?;
            let ports = PortSpec::parse(&b.ports)?;
            b.debug_port()?;
            let s = connect(&target, &cli.common)?;
            let result = ended(if b.remote { remote::run(b, &s, &ports) } else { local::run(b, &s, &ports) });
            s.close();
            result
        }
    }
}

/// The result of a session, which is the signal's when one came: it can end a call halfway, and
/// what follows from that is no error of the session's.
fn ended(result: Result<i32, String>) -> Result<i32, String> {
    signalled().map_or(result, |sig| Ok(128 + sig))
}

/// URLs for the HTTP servers listening on the target's loopback, and the ports seen.
pub fn server_urls(s: &Session, spec: &PortSpec, exclude: &[u16]) -> Result<(Vec<String>, Vec<u16>), String> {
    if spec.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let listening: Vec<u16> = s.call(&Call::Listening)?;
    let ports: Vec<u16> = listening.iter().copied().filter(|p| spec.contains(*p) && !exclude.contains(p)).collect();
    let http: Vec<u16> = if ports.is_empty() { Vec::new() } else { s.call(&Call::ProbeHttp { ports })? };
    if http.is_empty() {
        eprintln!("rembro: no HTTP servers are listening on {}'s loopback", s.label);
    }
    Ok((http.into_iter().map(|p| format!("http://localhost:{p}")).collect(), listening))
}

/// Whether to open servers that start later: by default when no URL is given, but never in
/// headless Firefox, which takes no more pages once it has started.
pub fn can_watch(b: &Browse, browser: &Resolved) -> bool {
    if b.headless && browser.family == Family::Firefox {
        if b.watch {
            eprintln!(
                "rembro: headless {} takes no more pages once it has started, so --watch does nothing",
                browser.name
            );
        }
        return false;
    }
    b.watching()
}

/// Polls the target for new listening ports, and reports those that answer HTTP.
/// `seen` holds the ports that were listening at the start; None fetches them now.
pub fn watch_ports(s: &Session, spec: PortSpec, exclude: Vec<u16>, seen: Option<Vec<u16>>) {
    if spec.is_empty() {
        return;
    }
    let seen = match seen {
        Some(seen) => seen,
        None => s.call(&Call::Listening).unwrap_or_default(),
    };
    let (conn, tx, stop) = (s.conn.clone(), s.sender.clone(), s.stopping.clone());
    thread::spawn(move || {
        let mut seen: HashSet<u16> = seen.into_iter().collect();
        // New ports that did not answer HTTP yet, with when they were first seen.
        let mut pending: HashMap<u16, Instant> = HashMap::new();
        while !stop.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_secs(2));
            let Ok(listening) = conn.call::<Vec<u16>>(&Call::Listening) else { continue };
            for p in listening {
                if !seen.contains(&p) && spec.contains(p) && !exclude.contains(&p) {
                    pending.entry(p).or_insert_with(Instant::now);
                }
                seen.insert(p);
            }
            if pending.is_empty() {
                continue;
            }
            let ports: Vec<u16> = pending.keys().copied().collect();
            let Ok(http) = conn.call::<Vec<u16>>(&Call::ProbeHttp { ports }) else { continue };
            for p in http {
                pending.remove(&p);
                let _ = tx.send(HostEvent::NewServer(format!("http://localhost:{p}")));
            }
            // Give a server 20 seconds to start answering before giving up on it.
            pending.retain(|_, since| since.elapsed() < Duration::from_secs(20));
        }
    });
}

/// Lets programs in the target open pages here. Nothing else in the session needs that, so where
/// it can't be set up, the session goes on without it.
pub fn take_urls(s: &Session, headless: bool, closed: Option<String>) -> Result<(), String> {
    match s.call::<String>(&Call::Shim { session: s.id.clone(), headless, closed }) {
        Err(e) if !s.conn.mux().is_closed() && signalled().is_none() => {
            eprintln!("rembro: programs in {} can't open pages here: {e}", s.label);
            Ok(())
        }
        result => result.map(|_| ()),
    }
}

/// Why a browser takes no more pages, if it doesn't. A headless one takes none from being started
/// again, which is how the others get them, but Chromium takes them through its debugging endpoint.
pub fn takes_no_pages(b: &Browse, browser: &Resolved) -> Option<String> {
    (b.headless && browser.family != Family::Chromium)
        .then(|| format!("headless {} takes no more pages once it has started", browser.name))
}

/// Limits how often programs in the target can open pages. The agent allows ten in ten seconds,
/// and tells a program when it opens no more. A compromised target could skip that, so rembro has
/// a limit too, of twice as many: pages that the agent let through arrive closer together when the
/// connection holds the first ones up, and must still open.
pub struct Limiter {
    most: usize,
    opened: VecDeque<Instant>,
}

impl Limiter {
    pub fn new() -> Limiter {
        Limiter { most: 20, opened: VecDeque::new() }
    }

    #[cfg(target_os = "linux")]
    pub fn for_agent() -> Limiter {
        Limiter { most: 10, opened: VecDeque::new() }
    }

    pub fn allow(&mut self) -> bool {
        self.allow_at(Instant::now())
    }

    fn allow_at(&mut self, now: Instant) -> bool {
        while self.opened.front().is_some_and(|t| now.duration_since(*t) > Duration::from_secs(10)) {
            self.opened.pop_front();
        }
        if self.opened.len() >= self.most {
            return false;
        }
        self.opened.push_back(now);
        true
    }
}

/// Listens for debugging clients on the target's loopback and returns the port: `port`,
/// or with `fallback`, any free one if that is taken.
pub fn debug_listener(mux: &Mux, port: u16, fallback: bool) -> Result<u16, String> {
    let listen =
        |host: &str, port| mux.call::<u16>(&Call::Listen { id: DEBUG_ID, addr: Addr::Tcp { host: host.into(), port } });
    let port = match listen("127.0.0.1", port) {
        Ok(p) => p,
        Err(_) if fallback => listen("127.0.0.1", 0)?,
        Err(e) => return Err(e),
    };
    // Clients that resolve localhost to ::1 first find it there too.
    let _ = listen("::1", port);
    Ok(port)
}

/// Prints how to connect from the target, and returns the page that says the same.
pub fn announce_debug(s: &Session, family: Family, port: u16) -> Option<String> {
    let (protocol, url) = crate::browser::debug_endpoint(family, port)?;
    let commands = attach::commands(family, &url);
    println!("Programs in {} can drive this browser over {protocol} at {url}", s.label);
    if let Some(first) = commands.first() {
        println!("  {first}");
    }
    Some(attach::page(&s.label, protocol, &url, &commands))
}

/// Asks the program to exit, and kills it if it has not within a few seconds. `term` signals
/// the program, and must not wait for the target.
pub fn wait_exit(s: &Session, mut exited: impl FnMut(&HostEvent) -> bool, term: impl Fn(i32)) {
    s.handler.outputs.hurry();
    for (signal, limit) in [(sys::SIGTERM, 5), (sys::SIGKILL, 1)] {
        let deadline = Instant::now() + Duration::from_secs(limit);
        term(signal);
        while let Some(left) = deadline.checked_duration_since(Instant::now()) {
            if s.events.recv_timeout(left).is_ok_and(|e| exited(&e)) {
                return;
            }
        }
    }
    s.silent.set(true);
}

pub fn exit_code(code: Option<i32>, signal: Option<i32>) -> i32 {
    code.unwrap_or_else(|| 128 + signal.unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ends_of_connections() {
        let (tx, rx) = mpsc::channel();
        let events = Events { from: rx, link: Cell::new(1), ended: RefCell::default() };
        let next = || match events.recv_timeout(Duration::ZERO) {
            Ok(HostEvent::AgentClosed(link)) => Some(link),
            _ => None,
        };
        // The connection in use ends, and so do two that never came into use.
        for link in [2, 1, 3] {
            tx.send(HostEvent::AgentClosed(link)).unwrap();
        }
        assert_eq!((next(), next()), (Some(1), None));
        assert!(!events.switch(4));
        tx.send(HostEvent::AgentClosed(4)).unwrap();
        assert_eq!(next(), Some(4));
        // The next one ends before it comes into use.
        tx.send(HostEvent::AgentClosed(5)).unwrap();
        assert_eq!(next(), None);
        assert!(events.switch(5));
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn limits() {
        let start = Instant::now();
        let at = |ms: u64| start + Duration::from_millis(ms);
        let mut agent = Limiter::for_agent();
        assert_eq!((0..15).filter(|_| agent.allow_at(at(0))).count(), 10);
        assert!(!agent.allow_at(at(10_000)) && agent.allow_at(at(10_001)));
        let mut rembro = Limiter::new();
        assert_eq!((0..50).filter(|_| rembro.allow_at(at(0))).count(), 20);
        // Whatever the agent lets through opens here, with up to ten seconds on the way.
        for step in [1, 70, 990, 1_010, 5_003] {
            let (mut agent, mut rembro) = (Limiter::for_agent(), Limiter::new());
            let mut arrived = 0;
            for (i, sent) in (0..200_000).step_by(step).enumerate() {
                let delay = [10_000, 0, 9_999, 300][i / 7 % 4];
                if agent.allow_at(at(sent)) {
                    arrived = arrived.max(sent + delay);
                    assert!(rembro.allow_at(at(arrived)), "step {step}, sent at {sent}");
                }
            }
        }
    }

    #[test]
    fn host_port() {
        let rewrite = |head: &str| String::from_utf8(with_host_port(head.as_bytes(), 9222, 38859)).unwrap();
        assert_eq!(
            rewrite("GET /session HTTP/1.1\r\nhost:  127.0.0.1:9222 \r\nUpgrade: websocket\r\n\r\n"),
            "GET /session HTTP/1.1\r\nhost: 127.0.0.1:38859\r\nUpgrade: websocket\r\n\r\n"
        );
        assert_eq!(
            rewrite("GET / HTTP/1.1\r\nHost: [::1]:9222\r\n\r\n"),
            "GET / HTTP/1.1\r\nHost: [::1]:38859\r\n\r\n"
        );
        for kept in [
            "GET / HTTP/1.1\r\nHost: localhost:19222\r\n\r\n",
            "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n",
            "GET /host:9222 HTTP/1.1\r\nX-Host: a:9222\r\n\r\n",
        ] {
            assert_eq!(rewrite(kept), kept);
        }
    }
}
