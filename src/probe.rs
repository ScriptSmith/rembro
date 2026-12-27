//! Finds out what answers on a port of the target's loopback.

use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::proto::Answer;

const REQUEST: &[u8] = b"GET / HTTP/1.0\r\nHost: localhost\r\nUser-Agent: rembro\r\n\r\n";
const TLS_WAIT: Duration = Duration::from_secs(3);

/// Record types and the major version that a TLS server's first answer starts with.
const TLS_ALERT: u8 = 0x15;
const TLS_HANDSHAKE: u8 = 0x16;
const TLS_MAJOR: u8 = 3;
const NO_APPLICATION_PROTOCOL: u8 = 120;

/// Sends the port an HTTP request, and waits as long as `wait` for the answer. Servers log
/// what they can't read, so only a port that may well be HTTPS gets a TLS handshake too, and
/// without `tls`, none that closed the connection does.
pub fn probe(port: u16, wait: Duration, tls: bool) -> Answer {
    let first = ask(port, REQUEST, wait);
    let bad_request = first.as_ref().is_ok_and(|f| f.starts_with(b"HTTP/") && f.ends_with(b" 400"));
    let plain = match first {
        Ok(first) => tell(&first),
        Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => Answer::Silent,
        Err(_) => Answer::Refused,
    };
    if !bad_request && !(tls && matches!(plain, Answer::HungUp | Answer::Refused)) {
        return plain;
    }
    match ask(port, &client_hello(), TLS_WAIT).map(|first| tell(&first)) {
        Ok(Answer::Https) => Answer::Https,
        Ok(answer @ (Answer::Http | Answer::Other)) if !bad_request => answer,
        _ => plain,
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
    let mut buf = [0u8; 12];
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

/// How much of an answer it takes to tell what it is: a whole alert, or an HTTP status.
fn wanted(got: &[u8]) -> usize {
    match got {
        [TLS_ALERT | TLS_HANDSHAKE, ..] => 7,
        _ if got.iter().zip(b"HTTP/").all(|(a, b)| a == b) => 12,
        _ => 0,
    }
}

/// What an answer that starts like this comes from.
fn tell(first: &[u8]) -> Answer {
    match first {
        [] => Answer::HungUp,
        // It speaks TLS, but not HTTP over it, as PostgreSQL 17 does.
        [TLS_ALERT, TLS_MAJOR, _, _, _, _, NO_APPLICATION_PROTOCOL] => Answer::Other,
        [TLS_ALERT | TLS_HANDSHAKE, TLS_MAJOR, ..] => Answer::Https,
        _ if first.starts_with(b"HTTP/") => Answer::Http,
        _ => Answer::Other,
    }
}

/// The start of a TLS 1.2 or 1.3 handshake with localhost, for HTTP.
fn client_hello() -> Vec<u8> {
    // Something that takes this for text gets to the end of a request, and doesn't wait for more.
    const RANDOM: &[u8; 32] = b"rembro looks for HTTPS here.\r\n\r\n";
    // Any point on the curve will do, since the handshake goes no further.
    let mut key = [0u8; 32];
    key[0] = 9;
    let extension = |kind: u8, data: &[u8]| [&[0, kind][..], &sized(2, data)].concat();
    let extensions = [
        extension(0, &sized(2, &[&[0][..], &sized(2, b"localhost")].concat())),
        // Groups: X25519, P-256 and P-384, with uncompressed points.
        extension(10, &sized(2, &[0, 0x1d, 0, 0x17, 0, 0x18])),
        extension(11, &sized(1, &[0])),
        // Signatures: ECDSA, RSA-PSS and RSA with SHA-256, SHA-384 and SHA-512, and Ed25519.
        extension(13, &sized(2, &[4, 3, 8, 4, 4, 1, 5, 3, 8, 5, 5, 1, 8, 6, 6, 1, 8, 7])),
        extension(16, &sized(2, &[sized(1, b"h2"), sized(1, b"http/1.1")].concat())),
        // Versions: TLS 1.3 and 1.2.
        extension(43, &sized(1, &[3, 4, 3, 3])),
        extension(51, &sized(2, &[&[0, 0x1d][..], &sized(2, &key)].concat())),
    ]
    .concat();
    let ciphers = [
        [0x13, 1], // TLS 1.3 with AES-128-GCM, AES-256-GCM and ChaCha20
        [0x13, 2],
        [0x13, 3],
        [0xc0, 0x2b], // ECDHE with ECDSA or RSA, and the same three
        [0xc0, 0x2f],
        [0xc0, 0x2c],
        [0xc0, 0x30],
        [0xcc, 0xa9],
        [0xcc, 0xa8],
        [0xc0, 0x13], // ECDHE and plain RSA, with AES-CBC and AES-GCM, for old servers
        [0xc0, 0x14],
        [0, 0x9c],
        [0, 0x2f],
    ]
    .concat();
    let hello = [
        &[TLS_MAJOR, 3][..],
        RANDOM,
        &sized(1, &[]),
        &sized(2, &ciphers),
        &sized(1, &[0]), // no compression
        &sized(2, &extensions),
    ]
    .concat();
    [&[TLS_HANDSHAKE, TLS_MAJOR, 1][..], &sized(2, &[&[1][..], &sized(3, &hello)].concat())].concat()
}

/// `data` with its length in front, in `width` bytes.
fn sized(width: usize, data: &[u8]) -> Vec<u8> {
    [&data.len().to_be_bytes()[size_of::<usize>() - width..], data].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers() {
        assert_eq!(tell(b""), Answer::HungUp);
        assert_eq!(tell(b"HTTP/1.1 200"), Answer::Http);
        assert_eq!(tell(b"HTTP/"), Answer::Http);
        assert_eq!(tell(b"SSH-2.0-Open"), Answer::Other);
        assert_eq!(tell(&[0x16, 3, 3, 0, 0x7a, 2, 0]), Answer::Https);
        assert_eq!(tell(&[0x15, 3, 1, 0, 2, 2, 70]), Answer::Https);
        assert_eq!(tell(&[0x15, 3, 3, 0, 2, 2, 120]), Answer::Other);
        // A MySQL greeting of 22 bytes.
        assert_eq!(tell(&[0x16, 0, 0, 0, 10, b'8', b'.']), Answer::Other);
    }

    #[test]
    fn as_much_as_it_takes() {
        for (got, more) in [
            (&b""[..], true),
            (b"HTT", true),
            (b"HTTP/1.1 40", true),
            (b"HTTP/1.1 400", false),
            (b"HTML", false),
            (b"S", false),
            (&[0x15, 3, 3, 0, 2, 2], true),
            (&[0x15, 3, 3, 0, 2, 2, 40], false),
        ] {
            assert_eq!(got.len() < wanted(got), more, "{got:?}");
        }
    }

    #[test]
    fn hello() {
        let hello = client_hello();
        assert_eq!(&hello[..3], &[0x16, 3, 1]);
        assert_eq!(u16::from_be_bytes([hello[3], hello[4]]) as usize, hello.len() - 5);
        assert_eq!(&hello[5..7], &[1, 0]);
        assert_eq!(u16::from_be_bytes([hello[7], hello[8]]) as usize, hello.len() - 9);
        assert!(hello.windows(4).any(|w| w == b"\r\n\r\n"));
    }
}
