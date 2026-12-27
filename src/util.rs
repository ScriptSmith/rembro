use std::cmp::Ordering;
use std::fs;
use std::io::{self, Read};
#[cfg(target_os = "linux")]
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};

use crate::sys;

/// Quotes `s` for a POSIX shell.
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./:=@%+,".contains(&b)) {
        return s.to_string();
    }
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// Splits a command line into words the way a shell would, without expansions.
pub fn split_words(s: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => cur.push(c),
                        None => return Err("unterminated ' quote".into()),
                    }
                }
            }
            '"' => {
                in_word = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => cur.push(c),
                            Some(c) => {
                                cur.push('\\');
                                cur.push(c);
                            }
                            None => return Err("unterminated \" quote".into()),
                        },
                        Some(c) => cur.push(c),
                        None => return Err("unterminated \" quote".into()),
                    }
                }
            }
            '\\' => {
                in_word = true;
                if let Some(c) = chars.next() {
                    cur.push(c);
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

pub fn fnv64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Compares strings so that runs of digits order by value: chromium-999 < chromium-1200.
pub fn natural_cmp(a: &str, b: &str) -> Ordering {
    let (mut a, mut b) = (a.as_bytes(), b.as_bytes());
    loop {
        match (a.first(), b.first()) {
            (None, None) => return Ordering::Equal,
            (None, _) => return Ordering::Less,
            (_, None) => return Ordering::Greater,
            (Some(x), Some(y)) if x.is_ascii_digit() && y.is_ascii_digit() => {
                let na = a.iter().take_while(|c| c.is_ascii_digit()).count();
                let nb = b.iter().take_while(|c| c.is_ascii_digit()).count();
                let (da, db) = (trim_zeros(&a[..na]), trim_zeros(&b[..nb]));
                let ord = da.len().cmp(&db.len()).then_with(|| da.cmp(db));
                if ord != Ordering::Equal {
                    return ord;
                }
                a = &a[na..];
                b = &b[nb..];
            }
            (Some(x), Some(y)) => {
                if x != y {
                    return x.cmp(y);
                }
                a = &a[1..];
                b = &b[1..];
            }
        }
    }
}

fn trim_zeros(d: &[u8]) -> &[u8] {
    let n = d.iter().take_while(|&&c| c == b'0').count();
    &d[n.min(d.len().saturating_sub(1))..]
}

/// Matches `name` against a pattern where `*` stands for any run of characters.
pub fn wildcard(pattern: &str, name: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == name;
    }
    let mut rest = name;
    for (i, part) in parts.iter().enumerate() {
        if i == 0 {
            match rest.strip_prefix(part) {
                Some(r) => rest = r,
                None => return false,
            }
        } else if i == parts.len() - 1 {
            return rest.len() >= part.len() && rest.ends_with(part);
        } else {
            match rest.find(part) {
                Some(at) => rest = &rest[at + part.len()..],
                None => return false,
            }
        }
    }
    true
}

/// Expands `*` in the components of an absolute path, newest version first.
pub fn glob(pattern: &Path) -> Vec<PathBuf> {
    let mut found = vec![PathBuf::new()];
    for comp in pattern.components() {
        // The root, and on Windows the drive.
        let Component::Normal(comp) = comp else {
            found.iter_mut().for_each(|p| p.push(comp));
            continue;
        };
        let comp = comp.to_string_lossy();
        let mut next = Vec::new();
        for dir in &found {
            if comp.contains('*') {
                let Ok(entries) = fs::read_dir(dir) else { continue };
                let mut names: Vec<String> = entries
                    .filter_map(|e| e.ok())
                    .map(|e| e.file_name().to_string_lossy().into_owned())
                    .filter(|n| wildcard(&comp, n))
                    .collect();
                names.sort_by(|a, b| natural_cmp(b, a));
                next.extend(names.into_iter().map(|n| dir.join(n)));
            } else {
                let p = dir.join(&*comp);
                if p.symlink_metadata().is_ok() {
                    next.push(p);
                }
            }
        }
        found = next;
    }
    found
}

pub fn expand_home(p: &str, home: Option<&str>) -> PathBuf {
    match (p.strip_prefix("~/"), home) {
        (Some(rest), Some(h)) => Path::new(h).join(rest),
        _ if p == "~" && home.is_some() => PathBuf::from(home.unwrap()),
        _ => PathBuf::from(p),
    }
}

pub fn home() -> Option<String> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var(var).ok().filter(|h| !h.is_empty())
}

/// Whether a --profile value or browser candidate names a path rather than a name.
pub fn is_path(s: &str) -> bool {
    s == "~" || s.chars().any(std::path::is_separator)
}

pub fn is_executable(p: &Path) -> bool {
    fs::metadata(p).is_ok_and(|m| sys::is_executable(&m))
}

/// Ubuntu installs shell scripts that only say to install a snap, which never runs in a container.
fn is_snap_stub(p: &Path) -> bool {
    let mut head = Vec::new();
    // A browser's executable can be hundreds of megabytes, so read no more than the start.
    let read = fs::File::open(p).and_then(|f| f.take(1024).read_to_end(&mut head));
    if read.is_err() || !head.starts_with(b"#!") {
        return false;
    }
    let text = String::from_utf8_lossy(&head);
    let Some(name) = p.file_name() else { return false };
    text.contains("/snap/bin/") && !is_executable(&Path::new("/snap/bin").join(name))
}

/// On Windows, replaces a leading `%NAME%` with that environment variable, such as
/// %ProgramFiles% or %LOCALAPPDATA%. None if it is not set.
fn expand_var(p: &str) -> Option<String> {
    let rest = match p.strip_prefix('%') {
        Some(rest) if cfg!(windows) => rest,
        _ => return Some(p.to_string()),
    };
    let (name, rest) = rest.split_once('%')?;
    let value = std::env::var(name).ok().filter(|v| !v.is_empty())?;
    Some(format!("{value}{rest}"))
}

/// The endings a command name may need to find its file: on Windows, those in PATHEXT.
fn exe_suffixes() -> Vec<String> {
    let mut suffixes = vec![String::new()];
    if cfg!(windows) {
        let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD".into());
        suffixes.extend(pathext.split(';').filter(|e| !e.is_empty()).map(str::to_ascii_lowercase));
    }
    suffixes
}

/// Finds an executable: a command name looked up in PATH, or a path that may contain `*` and `~`
/// (and on Windows, start with `%NAME%`).
pub fn find_executable(candidate: &str, home: Option<&str>) -> Option<PathBuf> {
    if candidate.chars().any(std::path::is_separator) {
        let path = expand_home(&expand_var(candidate)?, home);
        let paths = if candidate.contains('*') { glob(&path) } else { vec![path] };
        return paths.into_iter().find(|p| is_executable(p) && !is_snap_stub(p));
    }
    let path = std::env::var_os("PATH")?;
    let suffixes = exe_suffixes();
    std::env::split_paths(&path)
        .flat_map(|d| suffixes.iter().map(move |s| d.join(format!("{candidate}{s}"))))
        .find(|p| is_executable(p) && !is_snap_stub(p))
}

/// Whether `url` is an http or https URL with no spaces or control characters.
pub fn is_web_url(url: &str) -> bool {
    let lower = url.get(..8).unwrap_or(url).to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && url.len() <= 8192
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// A listening socket from /proc/net/tcp or tcp6.
#[cfg(target_os = "linux")]
pub struct Listener {
    pub addr: IpAddr,
    pub port: u16,
}

#[cfg(target_os = "linux")]
fn parse_proc_addr(s: &str) -> Option<SocketAddr> {
    let (ip, port) = s.split_once(':')?;
    let port = u16::from_str_radix(port, 16).ok()?;
    let ip = match ip.len() {
        8 => IpAddr::V4(Ipv4Addr::from(u32::from_str_radix(ip, 16).ok()?.to_ne_bytes())),
        32 => {
            let mut b = [0u8; 16];
            for i in 0..4 {
                let w = u32::from_str_radix(&ip[i * 8..i * 8 + 8], 16).ok()?;
                b[i * 4..i * 4 + 4].copy_from_slice(&w.to_ne_bytes());
            }
            IpAddr::V6(Ipv6Addr::from(b))
        }
        _ => return None,
    };
    Some(SocketAddr::new(ip, port))
}

#[cfg(target_os = "linux")]
/// Rows of /proc/net/tcp and tcp6 as (local, remote, state, uid).
fn proc_tcp() -> Vec<(SocketAddr, SocketAddr, u8, u32)> {
    let mut rows = Vec::new();
    for file in ["/proc/net/tcp", "/proc/net/tcp6"] {
        let Ok(text) = fs::read_to_string(file) else { continue };
        for line in text.lines().skip(1) {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() < 8 {
                continue;
            }
            let (Some(l), Some(r), Ok(st), Ok(uid)) =
                (parse_proc_addr(f[1]), parse_proc_addr(f[2]), u8::from_str_radix(f[3], 16), f[7].parse())
            else {
                continue;
            };
            rows.push((l, r, st, uid));
        }
    }
    rows
}

#[cfg(target_os = "linux")]
pub fn listening() -> Vec<Listener> {
    proc_tcp().into_iter().filter(|r| r.2 == 0x0A).map(|(l, ..)| Listener { addr: l.ip(), port: l.port() }).collect()
}

#[cfg(target_os = "linux")]
/// The owner of the local TCP socket connected from `peer` to `local`, if /proc shows it.
pub fn tcp_peer_uid(local: SocketAddr, peer: SocketAddr) -> Option<u32> {
    proc_tcp().into_iter().find(|r| r.0 == peer && r.1 == local).map(|r| r.3)
}

#[cfg(target_os = "linux")]
pub fn is_loopback_or_any(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_unspecified(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.is_unspecified() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

/// The usual ports of services that don't speak HTTP, most of which log a request as an error.
/// Ports that development servers often use too, such as 9000, are not here, and neither are
/// those of databases that do speak HTTP, such as Elasticsearch's 9200.
#[rustfmt::skip]
const SERVICE_PORTS: &[u16] = &[
    22, // SSH
    25, 110, 143, 465, 587, 993, 995, // mail
    53, // DNS
    389, 636, // LDAP
    1433, // SQL Server
    1521, // Oracle
    1883, 8883, // MQTT
    2181, // ZooKeeper
    3306, // MySQL and MariaDB
    4222, // NATS
    5432, 5433, 6432, // PostgreSQL, a second one, and PgBouncer
    5671, 5672, // RabbitMQ
    6379, 26379, // Redis and its Sentinel
    7687, // Neo4j
    9042, // Cassandra
    9092, // Kafka
    9300, // Elasticsearch, between its nodes
    11211, // memcached
    26257, // CockroachDB
    27017, 27018, 27019, // MongoDB
];

/// A set of port ranges, written like `3000-3999,41xx,8080`, `all` or `none`.
#[derive(Clone, Debug)]
pub struct PortSpec {
    ranges: Vec<(u16, u16)>,
    except: &'static [u16],
}

impl PortSpec {
    /// The ports that `--ports` names, whatever usually has them. Without it, those that Linux
    /// doesn't hand out by itself, except the usual ones of other services.
    pub fn new(named: Option<&str>) -> Result<PortSpec, String> {
        match named {
            Some(s) => PortSpec::parse(s),
            None => Ok(PortSpec { ranges: vec![(1, 32767)], except: SERVICE_PORTS }),
        }
    }

    fn parse(s: &str) -> Result<PortSpec, String> {
        let s = s.trim();
        if s == "none" || s.is_empty() {
            return Ok(PortSpec { ranges: Vec::new(), except: &[] });
        }
        if s == "all" {
            return Ok(PortSpec { ranges: vec![(1, 65535)], except: &[] });
        }
        let mut ranges = Vec::new();
        for part in s.split(',').map(str::trim) {
            let bad = || format!("bad port range {part:?}; use forms like 8080, 3000-3999 or 41xx");
            let range = if let Some((a, b)) = part.split_once('-') {
                (a.trim().parse().map_err(|_| bad())?, b.trim().parse().map_err(|_| bad())?)
            } else if part.contains(['x', 'X']) {
                if !part.chars().all(|c| c.is_ascii_digit() || c == 'x' || c == 'X') {
                    return Err(bad());
                }
                let lo = part.replace(['x', 'X'], "0").parse().map_err(|_| bad())?;
                let hi = part.replace(['x', 'X'], "9").parse().map_err(|_| bad())?;
                (lo, hi)
            } else {
                let p = part.parse().map_err(|_| bad())?;
                (p, p)
            };
            if range.0 == 0 || range.0 > range.1 {
                return Err(bad());
            }
            ranges.push(range);
        }
        Ok(PortSpec { ranges, except: &[] })
    }

    pub fn contains(&self, port: u16) -> bool {
        self.in_ranges(port) && !self.except.contains(&port)
    }

    /// Whether the port is left out only because it usually belongs to another service.
    pub fn leaves_out(&self, port: u16) -> bool {
        self.in_ranges(port) && self.except.contains(&port)
    }

    fn in_ranges(&self, port: u16) -> bool {
        self.ranges.iter().any(|&(lo, hi)| (lo..=hi).contains(&port))
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }
}

pub fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

pub fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(T[(n >> 18) as usize & 63] as char);
        out.push(T[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { T[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { T[n as usize & 63] as char } else { '=' });
    }
    out
}

/// Percent-encodes everything but letters, digits and `-._~`.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Percent-encodes a path for a file:// URL. A Windows path such as C:\a\b becomes file:///C:/a/b.
pub fn file_url(path: &str) -> String {
    let drive = path.len() >= 2 && path.as_bytes()[0].is_ascii_alphabetic() && path.as_bytes()[1] == b':';
    let path = if drive { format!("/{}", path.replace('\\', "/")) } else { path.to_string() };
    let mut url = String::from("file://");
    for b in path.bytes() {
        if b.is_ascii_alphanumeric() || b"/-_.~:".contains(&b) {
            url.push(b as char);
        } else {
            url.push_str(&format!("%{b:02X}"));
        }
    }
    url
}

/// The directory that holds rembro's directory of data or caches: the XDG variable if it
/// is set, and otherwise the system's usual place (on Windows, %LOCALAPPDATA%).
fn base_dir(xdg: &str, linux: &str, macos: &str) -> PathBuf {
    if let Ok(d) = std::env::var(xdg)
        && Path::new(&d).is_absolute()
    {
        return PathBuf::from(d);
    }
    if cfg!(windows)
        && let Ok(d) = std::env::var("LOCALAPPDATA")
        && !d.is_empty()
    {
        return PathBuf::from(d);
    }
    let rel = if cfg!(target_os = "macos") { macos } else { linux };
    expand_home(&format!("~/{rel}"), home().as_deref())
}

/// Where rembro keeps browser profiles, in `rembro/profiles`.
pub fn data_dir() -> PathBuf {
    base_dir("XDG_DATA_HOME", ".local/share", "Library/Application Support")
}

/// Where rembro keeps downloaded builds, in `rembro/VERSION`.
pub fn cache_dir() -> PathBuf {
    base_dir("XDG_CACHE_HOME", ".cache", "Library/Caches")
}

/// Locks the file at `path`, creating it if needed, or returns None if another process holds
/// it. A file that was removed or moved away while this took the lock is locked again at
/// `path`, so the lock always belongs to the file there.
pub fn lock_file(path: &Path) -> io::Result<Option<fs::File>> {
    loop {
        // A copied profile can bring a read-only lock file, which still takes a lock.
        let file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)
            .or_else(|e| fs::File::open(path).map_err(|_| e))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Ok(None),
            Err(fs::TryLockError::Error(e)) => return Err(e),
        }
        if same_file(&file, path) {
            return Ok(Some(file));
        }
    }
}

#[cfg(unix)]
fn same_file(file: &fs::File, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    let (Ok(a), Ok(b)) = (file.metadata(), fs::metadata(path)) else { return false };
    (a.dev(), a.ino()) == (b.dev(), b.ino())
}

/// Windows has no stable way to compare an open file with a path, so the lock stands as taken.
#[cfg(windows)]
fn same_file(_file: &fs::File, _path: &Path) -> bool {
    true
}

/// 32 hexadecimal digits that others can't guess: the standard library seeds the hash from the
/// system's random numbers.
pub fn secret() -> String {
    use std::hash::{BuildHasher, Hasher};
    let random = || std::hash::RandomState::new().build_hasher().finish();
    format!("{:016x}{:016x}", random(), random())
}

/// Creates a new directory, private to this user, named `prefix` and six random characters.
pub fn mkdtemp(base: &Path, prefix: &str) -> io::Result<PathBuf> {
    use std::hash::{BuildHasher, Hasher};
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    for attempt in 0..100u32 {
        let mut h = std::hash::RandomState::new().build_hasher();
        h.write_u32(attempt);
        h.write_u32(std::process::id());
        h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos());
        let mut n = h.finish();
        let name: String = (0..6)
            .map(|_| {
                let c = CHARS[(n % CHARS.len() as u64) as usize] as char;
                n /= CHARS.len() as u64;
                c
            })
            .collect();
        let path = base.join(format!("{prefix}{name}"));
        #[cfg_attr(not(unix), allow(unused_mut))]
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        match builder.create(&path) {
            Ok(()) => return Ok(path),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(io::ErrorKind::AlreadyExists, format!("no unused name for {prefix}XXXXXX")))
}

/// A private directory for sockets and other session files.
pub fn runtime_base() -> PathBuf {
    #[cfg(unix)]
    if let Ok(d) = std::env::var("XDG_RUNTIME_DIR")
        && d.starts_with('/')
        && fs::metadata(&d).is_ok_and(|m| m.is_dir())
        && sys::writable(Path::new(&d))
    {
        return PathBuf::from(d);
    }
    std::env::temp_dir()
}

/// Makes a target or browser name safe to use as a directory name.
pub fn slug(s: &str) -> String {
    let out: String =
        s.chars().map(|c| if c.is_ascii_alphanumeric() || "._@-".contains(c) { c } else { '-' }).collect();
    let out = out.trim_matches(['-', '.']).to_string();
    if out.is_empty() { "target".into() } else { out }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("abc"), "abc");
        assert_eq!(sh_quote("a b"), "'a b'");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert_eq!(sh_quote(""), "''");
    }

    #[test]
    fn words() {
        assert_eq!(
            split_words(r#"docker compose exec -T 'my app' "x y" a\ b"#).unwrap(),
            ["docker", "compose", "exec", "-T", "my app", "x y", "a b"]
        );
        assert!(split_words("'oops").is_err());
    }

    #[test]
    #[cfg(unix)]
    fn snap_stubs() {
        let dir = mkdtemp(&std::env::temp_dir(), "rembro-test-").unwrap();
        let script = |name: &str, text: &str| {
            fs::write(dir.join(name), text).unwrap();
            dir.join(name)
        };
        assert!(is_snap_stub(&script("no-such-snap", "#!/bin/sh\nexec /snap/bin/no-such-snap \"$@\"\n")));
        assert!(!is_snap_stub(&script("wrapper", "#!/bin/sh\nexec /usr/lib/browser \"$@\"\n")));
        // It has no end, so this returns only when no more than the start is read.
        assert!(!is_snap_stub(Path::new("/dev/zero")));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn natural() {
        let mut v = vec!["chromium-1200", "chromium-999", "chromium-1134"];
        v.sort_by(|a, b| natural_cmp(a, b));
        assert_eq!(v, ["chromium-999", "chromium-1134", "chromium-1200"]);
    }

    #[test]
    fn wildcards() {
        assert!(wildcard("chromium-*", "chromium-1200"));
        assert!(wildcard("chrome-linux*", "chrome-linux64"));
        assert!(!wildcard("chromium-*", "chromium_headless_shell-1"));
        assert!(wildcard("*-x", "a-x"));
        assert!(wildcard("a*b*c", "aXbYc"));
        assert!(!wildcard("a*b*c", "aXbY"));
    }

    #[test]
    fn ports() {
        let p = PortSpec::parse("41xx,51xx,8xxx,3000-3999").unwrap();
        assert!(p.contains(4173) && p.contains(5173) && p.contains(8080) && p.contains(3000));
        assert!(!p.contains(5432) && !p.contains(9222));
        assert!(PortSpec::parse("none").unwrap().is_empty());
        assert!(PortSpec::parse("0").is_err());
        assert!(PortSpec::parse("9-1").is_err());
    }

    #[test]
    fn service_ports() {
        let default = PortSpec::new(None).unwrap();
        for port in [22, 3306, 5432, 6379, 27017] {
            assert!(!default.contains(port) && default.leaves_out(port), "{port}");
        }
        for port in [80, 443, 3000, 4200, 5000, 5173, 8000, 8080, 8443, 9000, 9200, 15672, 32767] {
            assert!(default.contains(port) && !default.leaves_out(port), "{port}");
        }
        assert!(!default.contains(32768) && !default.leaves_out(32768));
        // Whoever names them wants them, in a range too.
        for named in ["5432", "5000-6000", "54xx", "1-32767", "all"] {
            let named = PortSpec::new(Some(named)).unwrap();
            assert!(named.contains(5432) && !named.leaves_out(5432), "{named:?}");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn proc_addrs() {
        assert_eq!(parse_proc_addr("0100007F:1F90").unwrap(), "127.0.0.1:8080".parse().unwrap());
        assert_eq!(parse_proc_addr("00000000000000000000000001000000:0050").unwrap(), "[::1]:80".parse().unwrap());
    }

    #[test]
    fn b64() {
        assert_eq!(base64(b"user:pass"), "dXNlcjpwYXNz");
        assert_eq!(base64(b"a"), "YQ==");
        assert_eq!(base64(b"ab"), "YWI=");
    }

    #[test]
    fn web_urls() {
        assert!(is_web_url("https://example.org/a?b=c"));
        assert!(is_web_url("HTTP://localhost:3000"));
        assert!(!is_web_url("--renderer-cmd-prefix=sh -c id"));
        assert!(!is_web_url("file:///etc/passwd"));
        assert!(!is_web_url("javascript:alert(1)"));
        assert!(!is_web_url("https://a b"));
        assert!(!is_web_url("https://a\nb"));
    }

    #[test]
    fn urls() {
        assert_eq!(file_url("/tmp/a b/x.html"), "file:///tmp/a%20b/x.html");
        assert_eq!(file_url(r"C:\Users\me\x y.pac"), "file:///C:/Users/me/x%20y.pac");
    }

    #[test]
    fn secrets() {
        assert_eq!(secret().len(), 32);
        assert_ne!(secret(), secret());
    }

    #[test]
    fn temp_dirs() {
        let a = mkdtemp(&std::env::temp_dir(), "rembro-test-").unwrap();
        let b = mkdtemp(&std::env::temp_dir(), "rembro-test-").unwrap();
        assert_ne!(a, b);
        assert!(a.is_dir() && a.file_name().unwrap().to_string_lossy().len() == "rembro-test-".len() + 6);
        fs::remove_dir(a).unwrap();
        fs::remove_dir(b).unwrap();
    }
}
