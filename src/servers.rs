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

/// When to try a port again that closed the connection: seconds since it first did, and whether
/// that try includes a TLS handshake, as the first one always does.
type Retries = &'static [(u64, bool)];

/// For a port that was listening when rembro started. It most likely belongs to a server that
/// has no use for the request and logs an error each time, so it sees 3 connections in all, 2 of
/// them in the first try.
const LISTENING_BEFORE: Retries = &[(10, false)];
/// For a new port that refuses connections. It may belong to a proxy such as Docker's, which
/// listens before the server behind it does, and logs nothing.
const REFUSED: Retries = &[(2, false), (6, false), (12, false), (20, true)];
/// For a new port that reads the request and hangs up, which is more likely a database.
const HUNG_UP: Retries = &[(8, false), (20, true)];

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
    ports.look(&listening, true);

    let started = Instant::now();
    let mut told = false;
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
            servers.extend(ports.answered(port, Ok(answer?)).map(|url| (port, url)));
        }
    }
    servers.sort();
    found.urls = servers.into_iter().map(|(_, url)| url).collect();

    let trying = ports.waiting(true);
    if !found.urls.is_empty() {
        if let Some(silent) = ports.gave_up() {
            eprintln!("rembro: {silent}");
        }
        return Ok(found);
    }
    if watching && !trying.is_empty() {
        ports.none_yet = true;
        eprintln!(
            "rembro: no HTTP servers have answered on {}'s loopback yet; still trying {}",
            s.label,
            name_ports(&trying)
        );
    } else {
        eprintln!("rembro: {}", ports.none());
    }
    if let Some(left_out) = ports.left_out() {
        eprintln!("rembro: {left_out}");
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
                ports.look(&listening, false);
            }
            if ports.none_yet && ports.waiting(true).is_empty() {
                ports.none_yet = false;
                eprintln!("rembro: {}", ports.none());
            }
        }
    });
}

fn name_ports(ports: &[u16]) -> String {
    let list: Vec<String> = ports.iter().map(u16::to_string).collect();
    format!("port{} {}", if list.len() == 1 { "" } else { "s" }, list.join(", "))
}

#[derive(Clone, Copy)]
struct Try {
    /// When the port first closed the connection, if it did.
    closed: Option<Instant>,
    tls: bool,
    /// The port was listening when rembro started.
    before: bool,
}

enum State {
    /// Asked, and has not answered yet.
    Asked(Try),
    /// Closed the connection, and is to be asked again then.
    Again(Try, Instant),
    /// Has a tab, or was there before and needs none.
    Open,
    /// Accepted the connection and never answered.
    Silent,
    /// Is not asked, since it is another service's usual port.
    LeftOut,
    /// Is no HTTP server.
    Other,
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

    /// Asks each port that is new or due to be asked again what it is. `before` is for the
    /// ports that were listening when rembro started.
    fn look(&mut self, listening: &[u16], before: bool) {
        // A port that comes back after it was gone may have a new server.
        self.states.retain(|p, state| matches!(state, State::Open | State::Asked(_)) || listening.contains(p));
        for &port in listening {
            let this = match self.states.get(&port) {
                Some(State::Again(next, at)) if *at <= Instant::now() => *next,
                Some(_) => continue,
                None if self.exclude.contains(&port) => continue,
                None if self.spec.contains(port) => Try { closed: None, tls: true, before },
                None => {
                    if self.spec.leaves_out(port) {
                        self.set(port, State::LeftOut, "is usually another service's, so rembro doesn't ask it");
                    }
                    continue;
                }
            };
            self.states.insert(port, State::Asked(this));
            let (conn, sender) = (self.conn.clone(), self.sender.clone());
            let wait_ms = self.patience().as_millis() as u64;
            // Each port has a call of its own, so that a slow one doesn't hold up the others.
            thread::spawn(move || sender.send((port, conn.call(&Call::Probe { port, wait_ms, tls: this.tls }))));
        }
    }

    /// Takes in what a port answered, and returns its URL if it is to get a tab.
    fn answered(&mut self, port: u16, answer: Result<Answer, String>) -> Option<String> {
        let Some(&State::Asked(this)) = self.states.get(&port) else { return None };
        let retries = match answer {
            Ok(answer @ (Answer::Http | Answer::Https)) => {
                self.states.insert(port, State::Open);
                let scheme = if answer == Answer::Https { "https" } else { "http" };
                return Some(format!("{scheme}://localhost:{port}"));
            }
            // The connection to the agent is gone, and with it the one to the server.
            Err(_) => {
                self.states.insert(port, State::Again(this, Instant::now()));
                return None;
            }
            Ok(Answer::Silent) => {
                self.set(port, State::Silent, "accepted the connection but did not answer");
                return None;
            }
            Ok(Answer::Other) => {
                self.set(port, State::Other, "speaks neither HTTP nor HTTPS");
                return None;
            }
            Ok(Answer::Refused | Answer::HungUp) if this.before => LISTENING_BEFORE,
            Ok(Answer::Refused) => REFUSED,
            Ok(Answer::HungUp) => HUNG_UP,
        };
        // A port may do one and then the other, once the server behind a proxy is up.
        let closed = this.closed.unwrap_or_else(Instant::now);
        let after = |&(seconds, tls): &(u64, bool)| (closed + Duration::from_secs(seconds), tls);
        match retries.iter().map(after).find(|(at, _)| *at > Instant::now()) {
            Some((at, tls)) => {
                self.states.insert(port, State::Again(Try { closed: Some(closed), tls, ..this }, at));
            }
            None => self.set(port, State::Other, "closes connections without an answer"),
        }
        None
    }

    fn set(&mut self, port: u16, state: State, why: &str) {
        self.states.insert(port, state);
        if self.verbose {
            eprintln!("rembro: port {port} {why}");
        }
    }

    /// What to say when nothing gets a tab.
    fn none(&self) -> String {
        self.gave_up().unwrap_or_else(|| format!("no HTTP servers are listening on {}'s loopback", self.label))
    }

    /// What to say about the ports that never answered.
    fn gave_up(&self) -> Option<String> {
        let silent = self.which(|s| matches!(s, State::Silent));
        let seconds = self.patience().as_secs();
        (!silent.is_empty()).then(|| {
            let ports = name_ports(&silent);
            format!("gave up on {ports}, which accepted the connection but did not answer in {seconds} seconds")
        })
    }

    /// What to say about the ports that rembro didn't ask, when nothing else gets a tab. Those
    /// below 1024, such as SSH's, are not where anyone looks for a development server.
    fn left_out(&self) -> Option<String> {
        let mut ports = self.which(|s| matches!(s, State::LeftOut));
        ports.retain(|&p| p >= 1024);
        (!ports.is_empty()).then(|| {
            let list = ports.iter().map(u16::to_string).collect::<Vec<_>>().join(",");
            format!(
                "did not ask {}, usually a database's or a similar service's; for an HTTP server there, pass --ports {list}",
                name_ports(&ports)
            )
        })
    }

    /// The ports that have not answered yet, and with `again`, those to be asked again.
    fn waiting(&self, again: bool) -> Vec<u16> {
        self.which(|s| matches!(s, State::Asked(_)) || again && matches!(s, State::Again(..)))
    }

    fn which(&self, is: impl Fn(&State) -> bool) -> Vec<u16> {
        let mut ports: Vec<u16> = self.states.iter().filter(|(_, s)| is(s)).map(|(p, _)| *p).collect();
        ports.sort_unstable();
        ports
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use serde_json::Value;

    use super::*;
    use crate::mux::{Handler, Mux, Sock};

    struct NoHandler;

    impl Handler for NoHandler {
        fn call(&self, _mux: &Arc<Mux>, _call: Value) -> Result<Value, String> {
            Err(String::new())
        }

        fn open(&self, _mux: &Arc<Mux>, _target: Value) -> Result<Sock, String> {
            Err(String::new())
        }

        fn event(&self, _event: Value) {}

        fn closed(&self) {}
    }

    /// Ports of a target that can't be reached, so that nothing is asked.
    fn ports(watching: bool) -> Ports {
        let (sender, answers) = mpsc::channel();
        let mux = Mux::start(io::empty(), io::sink(), Arc::new(NoHandler), false);
        Ports {
            spec: PortSpec::new(None).unwrap(),
            exclude: Vec::new(),
            watching,
            states: HashMap::new(),
            none_yet: false,
            conn: Arc::new(Conn::new(mux)),
            label: "box".into(),
            verbose: false,
            answers,
            sender,
        }
    }

    #[test]
    fn ports_that_never_answer_are_named() {
        for (watching, seconds) in [(true, 60), (false, 10)] {
            let mut ports = ports(watching);
            ports.look(&[3000, 5005, 8000], true);
            ports.answered(3000, Ok(Answer::Other));
            assert_eq!(ports.none(), "no HTTP servers are listening on box's loopback");
            ports.answered(8000, Ok(Answer::Silent));
            ports.answered(5005, Ok(Answer::Silent));
            let gave_up = format!(
                "gave up on ports 5005, 8000, which accepted the connection but did not answer in {seconds} seconds"
            );
            assert_eq!(ports.none(), gave_up);
        }
    }

    #[test]
    fn ports_that_are_left_out_are_named() {
        let mut ports = ports(true);
        ports.look(&[22, 3000, 40000], true);
        assert_eq!(ports.left_out(), None);
        ports.look(&[22, 3000, 5432, 9092, 40000], false);
        let left_out = "did not ask ports 5432, 9092, usually a database's or a similar service's; \
                        for an HTTP server there, pass --ports 5432,9092";
        assert_eq!(ports.left_out().as_deref(), Some(left_out));
    }
}
