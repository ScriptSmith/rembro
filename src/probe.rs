//! Finds out what answers on a port of the target's loopback.

use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::proto::Answer;

const REQUEST: &[u8] = b"GET / HTTP/1.0\r\nHost: localhost\r\nUser-Agent: rembro\r\n\r\n";

/// Sends the port an HTTP request, and waits as long as `wait` for the answer.
pub fn probe(port: u16, wait: Duration) -> Answer {
    match ask(port, REQUEST, wait) {
        Ok(first) => tell(&first),
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Answer::Silent,
        Err(_) => Answer::Refused,
    }
}

/// Sends `request` on a connection of its own and returns the first bytes of the answer,
/// which are none if the server read the request and closed the connection.
fn ask(port: u16, request: &[u8], wait: Duration) -> io::Result<Vec<u8>> {
    let connect = |ip: &str| {
        let addr = (ip.parse::<IpAddr>().unwrap(), port).into();
        TcpStream::connect_timeout(&addr, Duration::from_millis(300))
            .map_err(|_| io::Error::from(io::ErrorKind::ConnectionRefused))
    };
    let mut s = connect("127.0.0.1").or_else(|_| connect("::1"))?;
    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
    // Even a server that doesn't take the request may have said something first.
    let _ = s.write_all(request);
    let deadline = Instant::now() + wait;
    let mut got = Vec::new();
    let mut buf = [0u8; 5];
    while got.len() < wanted(&got) {
        let left = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
        let _ = s.set_read_timeout(Some(left));
        match s.read(&mut buf[..wanted(&got) - got.len()]) {
            Ok(0) => break,
            Ok(n) => got.extend_from_slice(&buf[..n]),
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) if got.is_empty() => return Err(e),
            Err(_) => break,
        }
    }
    Ok(got)
}

/// How much of an answer it takes to tell what it is.
fn wanted(got: &[u8]) -> usize {
    if got.iter().zip(b"HTTP/").all(|(a, b)| a == b) { 5 } else { 0 }
}

/// What an answer that starts like this comes from.
fn tell(first: &[u8]) -> Answer {
    match first {
        [] => Answer::HungUp,
        _ if first.starts_with(b"HTTP/") => Answer::Http,
        _ => Answer::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers() {
        assert_eq!(tell(b""), Answer::HungUp);
        assert_eq!(tell(b"HTTP/1"), Answer::Http);
        assert_eq!(tell(b"HTTP/"), Answer::Http);
        assert_eq!(tell(b"SSH-2.0-Open"), Answer::Other);
    }

    #[test]
    fn as_much_as_it_takes() {
        for (got, more) in [(&b""[..], true), (b"HTT", true), (b"HTTP/", false), (b"HTML", false), (b"S", false)] {
            assert_eq!(got.len() < wanted(got), more, "{got:?}");
        }
    }
}
