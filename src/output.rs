//! Prints the output of programs in the target on rembro's own stdout and stderr, as it comes.

use std::collections::HashMap;
use std::io::{self, Read, Write};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use crate::host::HostEvent;
use crate::mux::Sock;
use crate::proto::Event;
use crate::sys::StdStream;

/// Where one stream of a program goes. An error closes the program's pipe.
pub type Sink = Box<dyn FnMut(&[u8]) -> io::Result<()> + Send>;

/// How long a write may take once a signal has told rembro to end.
const LAST_WRITE: Duration = Duration::from_secs(1);

/// How long the main thread may take to start on a signal.
const SIGNAL_TAKEN: Duration = Duration::from_secs(3);

/// The longest line that `Lines` looks at.
const MAX_LINE: usize = 4096;

/// Sinks for a program's stdout and stderr that print to rembro's own, or with `quiet`, nowhere.
pub fn sinks(quiet: bool) -> [Sink; 2] {
    [1, 2].map(|stream| -> Sink {
        if quiet {
            return Box::new(|_| Ok(()));
        }
        let mut out = StdStream::new(stream);
        Box::new(move |data| {
            out.print(data).inspect_err(|e| {
                if e.kind() != io::ErrorKind::BrokenPipe {
                    let _ = writeln!(io::stderr(), "rembro: cannot write the program's output: {e}");
                }
            })
        })
    })
}

/// The output on its way here from the programs that rembro started, and the events that
/// follow it.
pub struct Outputs {
    events: Sender<HostEvent>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// What the agent may open, by program and stream. Each can be opened once.
    expected: HashMap<(u32, u8), Sock>,
    /// How many streams of each program have not ended.
    open: HashMap<u32, usize>,
    /// Events that wait for streams in `open`.
    held: Vec<HostEvent>,
    /// One for each stream, to tell it to hurry.
    copies: Vec<Sender<Progress>>,
    hurried: bool,
}

impl State {
    fn holds(&self, event: &HostEvent) -> bool {
        match event {
            HostEvent::Agent(Event::Exited { proc, .. }) => self.open.contains_key(proc),
            HostEvent::Agent(_) => false,
            _ => !self.open.is_empty(),
        }
    }
}

enum Progress {
    Wrote(io::Result<()>),
    Hurry,
}

impl Outputs {
    pub fn new(events: Sender<HostEvent>) -> Arc<Outputs> {
        Arc::new(Outputs { events, state: Mutex::default() })
    }

    /// Lets the agent open the output of a program that is about to start.
    pub fn expect(self: &Arc<Self>, proc: u32, sinks: [Sink; 2]) -> Result<(), String> {
        for (stream, sink) in (1..).zip(sinks) {
            let (theirs, ours) = Sock::pair().map_err(|e| e.to_string())?;
            let (tx, rx) = mpsc::channel();
            let mut state = self.state.lock().unwrap();
            state.expected.insert((proc, stream), theirs);
            *state.open.entry(proc).or_default() += 1;
            state.copies.push(tx.clone());
            let me = self.clone();
            thread::spawn(move || {
                copy(ours, sink, tx, rx);
                me.ended(proc);
            });
        }
        Ok(())
    }

    /// Stops expecting output that the agent has not opened.
    pub fn forget(&self, proc: u32) {
        self.state.lock().unwrap().expected.retain(|(p, _), _| *p != proc);
    }

    pub fn open(&self, proc: u32, stream: u8) -> Option<Sock> {
        self.state.lock().unwrap().expected.remove(&(proc, stream))
    }

    /// Passes on an event from the agent: a program's exit once its output is out, and the end
    /// of the connection once all output is.
    pub fn send(&self, event: HostEvent) {
        let mut state = self.state.lock().unwrap();
        match &event {
            HostEvent::Agent(Event::Exited { proc, .. }) => {
                state.expected.retain(|(p, _), _| p != proc);
                // Only a compromised agent sends a second one.
                let again = |e: &HostEvent| matches!(e, HostEvent::Agent(Event::Exited { proc: p, .. }) if p == proc);
                if state.held.iter().any(again) {
                    return;
                }
            }
            HostEvent::Agent(_) => {}
            _ => state.expected.clear(),
        }
        if state.holds(&event) {
            state.held.push(event);
        } else {
            let _ = self.events.send(event);
        }
    }

    fn ended(&self, proc: u32) {
        let mut state = self.state.lock().unwrap();
        if let Some(n) = state.open.get_mut(&proc) {
            *n -= 1;
            if *n == 0 {
                state.open.remove(&proc);
            }
        }
        for event in std::mem::take(&mut state.held) {
            if state.holds(&event) {
                state.held.push(event);
            } else {
                let _ = self.events.send(event);
            }
        }
    }

    /// Passes on a signal. A message of rembro's own can keep the main thread from it, when a
    /// program's output has filled a pipe that nobody reads, so then rembro ends without it.
    pub fn signal(self: &Arc<Self>, sig: i32) {
        let _ = self.events.send(HostEvent::Signal(sig));
        if self.state.lock().unwrap().copies.is_empty() {
            return;
        }
        let me = self.clone();
        thread::spawn(move || {
            thread::sleep(SIGNAL_TAKEN);
            if !me.state.lock().unwrap().hurried {
                std::process::exit(128 + sig);
            }
        });
    }

    /// Throws output away from now on if nobody reads it, so that it can't keep rembro from ending.
    pub fn hurry(&self) {
        let mut state = self.state.lock().unwrap();
        state.hurried = true;
        for tx in &state.copies {
            let _ = tx.send(Progress::Hurry);
        }
    }
}

/// Copies a stream to `sink` until either ends. `tx` and `rx` are the two ends of a channel,
/// which also takes `Progress::Hurry`.
fn copy(mut from: Sock, mut sink: Sink, tx: Sender<Progress>, rx: Receiver<Progress>) {
    let (chunks, todo) = mpsc::channel::<Vec<u8>>();
    // A write that nobody reads does not return, so writes have a thread of their own.
    thread::spawn(move || {
        for chunk in todo {
            if tx.send(Progress::Wrote(sink(&chunk))).is_err() {
                return;
            }
        }
    });
    let mut limit = None;
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let n = match from.read(&mut buf) {
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Ok(0) | Err(_) => return,
            Ok(n) => n,
        };
        let _ = chunks.send(buf[..n].to_vec());
        loop {
            let progress = match limit {
                Some(t) => rx.recv_timeout(t).ok(),
                None => rx.recv().ok(),
            };
            match progress {
                Some(Progress::Wrote(Ok(()))) => break,
                Some(Progress::Wrote(Err(_))) => return,
                Some(Progress::Hurry) => limit = Some(LAST_WRITE),
                None => {
                    let _ = io::copy(&mut from, &mut io::sink());
                    return;
                }
            }
        }
    }
}

/// Splits output into lines, and leaves out those longer than MAX_LINE.
#[derive(Default)]
pub struct Lines {
    line: Vec<u8>,
    too_long: bool,
}

impl Lines {
    /// Calls `f` with each line that `data` ends, without its newline.
    pub fn feed(&mut self, data: &[u8], mut f: impl FnMut(&[u8])) {
        for part in data.split_inclusive(|&b| b == b'\n') {
            let (text, ends) = match part.strip_suffix(b"\n") {
                Some(text) => (text, true),
                None => (part, false),
            };
            self.too_long |= self.line.len() + text.len() > MAX_LINE;
            if !self.too_long {
                self.line.extend_from_slice(text);
            }
            if ends {
                if !self.too_long {
                    f(&self.line);
                }
                self.line.clear();
                self.too_long = false;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines() {
        let mut lines = Lines::default();
        let mut feed = |data: &[u8]| {
            let mut found = Vec::new();
            lines.feed(data, |l| found.push(String::from_utf8(l.to_vec()).unwrap()));
            found
        };
        assert_eq!(feed(b"one\ntwo\nth"), ["one", "two"]);
        assert_eq!(feed(b"re"), [""; 0]);
        assert_eq!(feed(b"e\n\n"), ["three", ""]);
        for _ in 0..3 {
            assert_eq!(feed(&[b'x'; 3000]), [""; 0]);
        }
        assert_eq!(feed(b"end of the long line\nfour\n"), ["four"]);
        assert_eq!(feed(&[[b'x'; MAX_LINE].as_slice(), b"\n"].concat()), ["x".repeat(MAX_LINE)]);
        assert_eq!(lines.line.capacity().max(MAX_LINE * 2), MAX_LINE * 2);
    }

    #[test]
    fn events_follow_output() {
        let (tx, events) = mpsc::channel();
        let outputs = Outputs::new(tx);
        let (written, chunks) = mpsc::channel();
        outputs
            .expect(
                1,
                [1, 2].map(|_| -> Sink {
                    let written = written.clone();
                    Box::new(move |data| {
                        let _ = written.send(data.to_vec());
                        Ok(())
                    })
                }),
            )
            .unwrap();
        let exited = |proc| HostEvent::Agent(Event::Exited { proc, code: Some(0), signal: None });
        let mut stdout = outputs.open(1, 1).unwrap();
        // Each stream can be opened once, and only for a program that rembro started.
        assert!(outputs.open(1, 1).is_none() && outputs.open(1, 3).is_none() && outputs.open(2, 1).is_none());
        outputs.send(exited(1));
        outputs.send(exited(1));
        outputs.send(HostEvent::AgentClosed(1));
        // The agent can't open the other stream once the program has exited.
        assert!(outputs.open(1, 2).is_none());
        // Another program's exit has nothing to wait for.
        outputs.send(exited(2));
        assert!(matches!(events.recv().unwrap(), HostEvent::Agent(Event::Exited { proc: 2, .. })));
        assert!(events.recv_timeout(Duration::from_millis(100)).is_err());
        stdout.write_all(b"last").unwrap();
        drop(stdout);
        assert!(matches!(events.recv().unwrap(), HostEvent::Agent(Event::Exited { proc: 1, .. })));
        assert_eq!(chunks.try_recv().unwrap(), b"last");
        assert!(matches!(events.recv().unwrap(), HostEvent::AgentClosed(1)));
    }

    #[test]
    fn a_stuck_write() {
        let (tx, events) = mpsc::channel();
        let outputs = Outputs::new(tx);
        let stuck = || -> Sink {
            Box::new(|_| {
                thread::sleep(Duration::from_secs(600));
                Ok(())
            })
        };
        outputs.expect(1, [stuck(), stuck()]).unwrap();
        let mut stdout = outputs.open(1, 1).unwrap();
        // Windows takes a single write of any size at once, so this makes many, as the agent does.
        let program = thread::spawn(move || (0..1000).try_for_each(|_| stdout.write_all(&[0; 32 << 10])));
        outputs.send(HostEvent::Agent(Event::Exited { proc: 1, code: Some(0), signal: None }));
        assert!(events.recv_timeout(Duration::from_millis(300)).is_err());
        assert!(!program.is_finished());
        outputs.hurry();
        assert!(events.recv_timeout(Duration::from_secs(30)).is_ok());
        program.join().unwrap().unwrap();
    }
}
