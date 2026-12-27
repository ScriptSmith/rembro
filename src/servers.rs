//! Finds the HTTP servers on the target's loopback, for their tabs.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use crate::browser::{Family, Resolved};
use crate::cli::Browse;
use crate::host::{Conn, HostEvent, Session};
use crate::proto::{Answer, Call};
use crate::util::PortSpec;

/// How long the browser waits for servers to answer. Slower ones get their tabs once it is open.
const FIRST_LOOK: Duration = Duration::from_millis(1500);
/// How long it waits when no tabs open later, which is about as long as anyone would.
const ONLY_LOOK: Duration = Duration::from_secs(10);
/// How long a server gets to answer once the browser is open. Development servers compile a
/// page when it is first asked for.
const SLOW_ANSWER: Duration = Duration::from_secs(60);
const POLL: Duration = Duration::from_secs(2);

/// Seconds to wait before each new try of a port that refuses connections. It may belong to a
/// proxy such as Docker's, which listens before the server behind it does, and logs nothing.
const REFUSED: &[u64] = &[2, 4, 6, 8];
/// The same for a port that reads the request and hangs up, which is more likely a database
/// that logs an error each time.
const HUNG_UP: &[u64] = &[8, 12];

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

/// What the first look for servers found.
pub struct Found {
    pub urls: Vec<String>,
    ports: Ports,
}

/// Looks for the HTTP servers that are listening now. With `watching`, those that are slow to
/// answer are left to `watch`.
pub fn find(s: &Session, spec: &PortSpec, exclude: &[u16], watching: bool) -> Result<Found, String> {
    let mut found = Found { urls: Vec::new(), ports: Ports::new(s, spec, exclude, watching) };
    if spec.is_empty() {
        return Ok(found);
    }
    let ports = &mut found.ports;
    let asked = Instant::now();
    let listening: Vec<u16> = s.call(&Call::Listening)?;
    // Answers take as long as this one did to come back.
    let first_look = FIRST_LOOK + asked.elapsed();
    ports.look(&listening);

    let started = Instant::now();
    let (mut told, mut silent) = (false, false);
    let mut servers = Vec::new();
    loop {
        let slow = ports.waiting(false);
        if slow.is_empty() || (watching && started.elapsed() >= first_look) {
            break;
        }
        if !told && started.elapsed() >= first_look {
            told = true;
            eprintln!("rembro: waiting up to {} seconds for {} to answer", ONLY_LOOK.as_secs(), name_ports(&slow));
        }
        if let Ok((port, answer)) = ports.answers.recv_timeout(Duration::from_millis(50)) {
            let answer = answer?;
            silent |= answer == Answer::Silent;
            servers.extend(ports.answered(port, Ok(answer)).map(|url| (port, url)));
        }
    }
    servers.sort();
    found.urls = servers.into_iter().map(|(_, url)| url).collect();

    let trying = ports.waiting(true);
    if found.urls.is_empty() && watching && !trying.is_empty() {
        ports.none_yet = true;
        eprintln!(
            "rembro: no HTTP servers have answered on {}'s loopback yet; still trying {}",
            s.label,
            name_ports(&trying)
        );
    } else if found.urls.is_empty() && !silent {
        no_servers(&s.label);
    }
    Ok(found)
}

/// Opens tabs for the servers that start later, and for those that `find` left. Without
/// `found`, the servers that are listening now get none.
pub fn watch(s: &Session, spec: &PortSpec, exclude: &[u16], found: Option<Found>) {
    if spec.is_empty() {
        return;
    }
    let mut ports = match found {
        Some(found) => found.ports,
        None => {
            let mut ports = Ports::new(s, spec, exclude, true);
            let listening: Vec<u16> = s.call(&Call::Listening).unwrap_or_default();
            ports.states.extend(listening.into_iter().map(|p| (p, State::Open)));
            ports
        }
    };
    let (tx, stop) = (s.sender.clone(), s.stopping.clone());
    thread::spawn(move || {
        while !stop.load(Ordering::SeqCst) {
            let poll = Instant::now() + POLL;
            while let Ok((port, answer)) = ports.answers.recv_timeout(poll.saturating_duration_since(Instant::now())) {
                if let Some(url) = ports.answered(port, answer) {
                    ports.none_yet = false;
                    let _ = tx.send(HostEvent::NewServer(url));
                }
            }
            if let Ok(listening) = ports.conn.call::<Vec<u16>>(&Call::Listening) {
                ports.look(&listening);
            }
            if ports.none_yet && ports.waiting(true).is_empty() {
                ports.none_yet = false;
                no_servers(&ports.label);
            }
        }
    });
}

fn no_servers(label: &str) {
    eprintln!("rembro: no HTTP servers are listening on {label}'s loopback");
}

fn name_ports(ports: &[u16]) -> String {
    let list: Vec<String> = ports.iter().map(u16::to_string).collect();
    format!("port{} {}", if list.len() == 1 { "" } else { "s" }, list.join(", "))
}

enum State {
    /// Asked, after this many earlier tries, and has not answered yet.
    Asked(usize),
    /// Closed the connection this many times, and is to be asked again then.
    Again(usize, Instant),
    /// Has a tab, or was there before and needs none.
    Open,
    /// Gets no tab.
    Settled,
}

/// The ports of the target's loopback that rembro has seen.
struct Ports {
    spec: PortSpec,
    exclude: Vec<u16>,
    watching: bool,
    states: HashMap<u16, State>,
    /// Nothing has a tab yet, and rembro said that it is still trying some ports.
    none_yet: bool,
    conn: Arc<Conn>,
    label: String,
    verbose: bool,
    answers: Receiver<(u16, Result<Answer, String>)>,
    sender: Sender<(u16, Result<Answer, String>)>,
}

impl Ports {
    fn new(s: &Session, spec: &PortSpec, exclude: &[u16], watching: bool) -> Ports {
        let (sender, answers) = mpsc::channel();
        Ports {
            spec: spec.clone(),
            exclude: exclude.to_vec(),
            watching,
            states: HashMap::new(),
            none_yet: false,
            conn: s.conn.clone(),
            label: s.label.clone(),
            verbose: s.verbose,
            answers,
            sender,
        }
    }

    /// How long a server gets to answer.
    fn patience(&self) -> Duration {
        if self.watching { SLOW_ANSWER } else { ONLY_LOOK }
    }

    /// Asks each port that is new or due to be asked again what it is.
    fn look(&mut self, listening: &[u16]) {
        // A port that comes back after it was gone may have a new server.
        self.states.retain(|p, state| matches!(state, State::Open | State::Asked(_)) || listening.contains(p));
        for &port in listening {
            let tries = match self.states.get(&port) {
                Some(State::Again(tries, at)) if *at <= Instant::now() => *tries,
                Some(_) => continue,
                None if self.exclude.contains(&port) => continue,
                None if self.spec.contains(port) => 0,
                None => {
                    if self.spec.leaves_out(port) {
                        self.settle(port, "is usually a database's or some other service's, so rembro doesn't ask it");
                    }
                    continue;
                }
            };
            self.states.insert(port, State::Asked(tries));
            let (conn, sender) = (self.conn.clone(), self.sender.clone());
            let wait_ms = self.patience().as_millis() as u64;
            // Each port has a call of its own, so that a slow one doesn't hold up the others.
            thread::spawn(move || sender.send((port, conn.call(&Call::Probe { port, wait_ms }))));
        }
    }

    /// Takes in what a port answered, and returns its URL if it is to get a tab.
    fn answered(&mut self, port: u16, answer: Result<Answer, String>) -> Option<String> {
        let tries = if let Some(State::Asked(tries)) = self.states.get(&port) { *tries } else { 0 };
        let delays = match answer {
            Ok(answer @ (Answer::Http | Answer::Https)) => {
                self.states.insert(port, State::Open);
                let scheme = if answer == Answer::Https { "https" } else { "http" };
                return Some(format!("{scheme}://localhost:{port}"));
            }
            // The connection to the agent is gone, and with it the one to the server.
            Err(_) => {
                self.states.insert(port, State::Again(tries, Instant::now()));
                return None;
            }
            Ok(Answer::Refused) => REFUSED,
            Ok(Answer::HungUp) => HUNG_UP,
            Ok(Answer::Silent) => {
                let why = format!("did not answer in {} seconds, so it gets no tab", self.patience().as_secs());
                self.settle(port, &why);
                if !self.watching && !self.verbose {
                    eprintln!("rembro: port {port} {why}");
                }
                return None;
            }
            Ok(Answer::Other) => {
                self.settle(port, "speaks neither HTTP nor HTTPS");
                return None;
            }
        };
        match delays.get(tries) {
            Some(&delay) => {
                let at = Instant::now() + Duration::from_secs(delay);
                self.states.insert(port, State::Again(tries + 1, at));
            }
            None => self.settle(port, "closes connections without an answer"),
        }
        None
    }

    fn settle(&mut self, port: u16, why: &str) {
        self.states.insert(port, State::Settled);
        if self.verbose {
            eprintln!("rembro: port {port} {why}");
        }
    }

    /// The ports that have not answered yet, and with `again`, those to be asked again.
    fn waiting(&self, again: bool) -> Vec<u16> {
        let waiting = |state: &State| match state {
            State::Asked(_) => true,
            State::Again(..) => again,
            State::Open | State::Settled => false,
        };
        let mut ports: Vec<u16> = self.states.iter().filter(|(_, s)| waiting(s)).map(|(p, _)| *p).collect();
        ports.sort_unstable();
        ports
    }
}
