//! Runs whole rembro sessions, with stand-ins for what they need. `exec:env` as the target runs
//! the agent on this machine through the same upload and handshake as any other target, and a
//! script stands in for the browser. Each `Sandbox` has directories of its own, so tests can run
//! at the same time, but they share this machine's loopback with everything else on it.
#![allow(dead_code)]

use std::fs;
use std::io::{self, ErrorKind, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// How long to wait for something that should happen, on a slow machine.
pub const PATIENCE: Duration = Duration::from_secs(30);

/// Writes each launch's arguments to a file of its own. The first launch stays running as a
/// browser does, and later ones exit, as when a browser hands its pages to the running one. It
/// takes a while to be ready for them, or until there is a file $FAKE_BROWSER_AWAITS, which
/// shows in its profile as it does for Chromium, or for Firefox under a name with firefox in it.
/// A launch that comes earlier leaves a file called `early`.
const FAKE_BROWSER: &str = r#"#!/bin/sh
n=1
# Ubuntu's mkdir can succeed for two launches at once, and a file that must be new can't.
while ! (set -C; : >"$FAKE_BROWSER_DIR/.$n") 2>/dev/null; do n=$((n + 1)); done
mkdir "$FAKE_BROWSER_DIR/$n"
profile= last=
for arg; do
  case $arg in --user-data-dir=*) profile=${arg#*=} ;; esac
  [ "$last" != --profile ] || profile=$arg
  last=$arg
done
first=$FAKE_BROWSER_DIR/1/args
if [ "$n" -eq 1 ]; then
  rm -f "$profile/fake-browser-ready"
elif ! [ -e "$first" ] || { grep -qF -- "$profile" "$first" && ! [ -e "$profile/fake-browser-ready" ]; }; then
  : >"$FAKE_BROWSER_DIR/$n/early"
fi
printf '%s\n' "$@" >"$FAKE_BROWSER_DIR/$n/args.tmp"
env >"$FAKE_BROWSER_DIR/$n/env"
mv "$FAKE_BROWSER_DIR/$n/args.tmp" "$FAKE_BROWSER_DIR/$n/args"
[ "$n" -eq 1 ] || exit 0
checkpoints='{"profile-after-change":true,"final-ui-startup":true'
case $0 in *firefox*)
  ln -sf "127.0.0.1:+$$" "$profile/lock"
  : >"$profile/.parentlock"
  printf '%s}' "$checkpoints" >"$profile/sessionCheckpoints.json" ;;
esac
sleep 0.3
while [ -n "$FAKE_BROWSER_AWAITS" ] && ! [ -e "$FAKE_BROWSER_AWAITS" ]; do sleep 0.1; done
: >"$profile/fake-browser-ready"
case $0 in
*firefox*) printf '%s,"sessionstore-windows-restored":true}' "$checkpoints" >"$profile/sessionCheckpoints.json" ;;
*) ln -sf "$(uname -n)-$$" "$profile/SingletonLock" ;;
esac
exec sleep 600
"#;

pub struct Sandbox {
    pub dir: PathBuf,
}

impl Sandbox {
    pub fn new() -> Sandbox {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("rembro-e2e-{}-{n}", std::process::id()));
        for d in ["home", "cache", "data", "config", "run", "tmp", "browser"] {
            fs::create_dir_all(dir.join(d)).unwrap();
        }
        fs::set_permissions(dir.join("run"), fs::Permissions::from_mode(0o700)).unwrap();
        let sandbox = Sandbox { dir };
        sandbox.script("fake-chromium", FAKE_BROWSER);
        sandbox.script("fake-firefox", FAKE_BROWSER);
        sandbox
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    /// Writes an executable file and returns its path. Another process writes it, since a program
    /// that another test starts at that moment would hold it open for writing, and Linux runs no
    /// file that is.
    pub fn script(&self, name: &str, text: &str) -> String {
        let path = self.path(name);
        let mut cat = Command::new("sh").args(["-c", "cat >\"$0\""]).arg(&path).stdin(Stdio::piped()).spawn().unwrap();
        cat.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
        assert!(cat.wait().unwrap().success());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path.to_str().unwrap().to_string()
    }

    /// `program` with this sandbox's directories, and nothing else of the environment but PATH.
    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.path("home"))
            .env("XDG_CACHE_HOME", self.path("cache"))
            .env("XDG_DATA_HOME", self.path("data"))
            .env("XDG_CONFIG_HOME", self.path("config"))
            .env("XDG_RUNTIME_DIR", self.path("run"))
            .env("TMPDIR", self.path("tmp"))
            .env("REMBRO_TEST_TMP", self.path("tmp"))
            .env("REMBRO_BROWSER", self.path("fake-chromium"))
            .env("FAKE_BROWSER_DIR", self.path("browser"));
        cmd
    }

    pub fn rembro(&self, args: &[&str]) -> Session {
        self.rembro_with(args, |_| ())
    }

    /// Starts rembro with these arguments, once `change` has made its own changes to the command.
    pub fn rembro_with(&self, args: &[&str], change: impl FnOnce(&mut Command)) -> Session {
        self.start(env!("CARGO_BIN_EXE_rembro").as_ref(), args, change)
    }

    /// Starts a copy of rembro that is at this path.
    pub fn installed(&self, rembro: &Path, args: &[&str]) -> Session {
        self.start(rembro, args, |_| ())
    }

    fn start(&self, rembro: &Path, args: &[&str], change: impl FnOnce(&mut Command)) -> Session {
        let mut cmd = self.command(rembro);
        cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).process_group(0);
        // Ctrl-C reaches the tests but not rembro, which has a process group of its own.
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        change(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let stdout = child.stdout.take().map(Output::read).unwrap_or_default();
        let stderr = child.stderr.take().map(Output::read).unwrap_or_default();
        Session { child, stdout, stderr, browser: self.path("browser") }
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        // The browsers that `rembro run` opens for links stay open when it ends.
        let dir = format!("{}/", self.dir.display());
        let left = || processes_with(&dir, &["cmdline", "environ"]);
        for pid in left() {
            let _ = Command::new("kill").arg(pid.to_string()).status();
        }
        wait_until(Duration::from_secs(10), || left().is_empty().then_some(()));
        if thread::panicking() {
            eprintln!("the sandbox stays in {}", self.dir.display());
        } else {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }
}

/// What a program has written so far to one of its streams.
#[derive(Clone, Default)]
pub struct Output {
    data: Arc<Mutex<Vec<u8>>>,
    /// Whether there may be more.
    open: Arc<AtomicBool>,
}

impl Output {
    pub fn read(mut from: impl Read + Send + 'static) -> Output {
        let output = Output { open: Arc::new(true.into()), ..Output::default() };
        let Output { data, open } = output.clone();
        thread::spawn(move || {
            let mut buf = [0u8; 8192];
            while let Ok(n @ 1..) = from.read(&mut buf) {
                data.lock().unwrap().extend_from_slice(&buf[..n]);
            }
            open.store(false, Ordering::SeqCst);
        });
        output
    }

    pub fn bytes(&self) -> Vec<u8> {
        self.data.lock().unwrap().clone()
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes()).into_owned()
    }

    /// Waits until the output has `needle` in it.
    pub fn wait_for(&self, needle: &str) {
        wait(&format!("{needle:?} in the output"), || self.text().contains(needle).then_some(()));
    }
}

/// A running rembro, which is stopped when this is dropped.
pub struct Session {
    pub child: Child,
    pub stdout: Output,
    pub stderr: Output,
    browser: PathBuf,
}

impl Session {
    /// The arguments of the browser's `n`th launch, counting from 1, once it has happened.
    pub fn launch(&self, n: usize) -> Vec<String> {
        let file = self.browser.join(n.to_string()).join("args");
        let found = wait_until(PATIENCE, || fs::read_to_string(&file).ok());
        found
            .unwrap_or_else(|| panic!("no launch {n}; rembro said:\n{}", self.stderr.text()))
            .lines()
            .map(String::from)
            .collect()
    }

    /// The environment of the browser's `n`th launch, as KEY=VALUE lines.
    pub fn launch_env(&self, n: usize) -> String {
        self.launch(n);
        fs::read_to_string(self.browser.join(n.to_string()).join("env")).unwrap()
    }

    /// The pages that every launch so far was given, in order.
    pub fn pages(&self) -> Vec<String> {
        for n in (2..).take_while(|n| self.browser.join(n.to_string()).exists()) {
            let early = self.browser.join(n.to_string()).join("early").exists();
            assert!(!early, "launch {n} came before the browser was ready; rembro said:\n{}", self.stderr.text());
        }
        (1..)
            .map_while(|n| fs::read_to_string(self.browser.join(n.to_string()).join("args")).ok())
            .flat_map(|args| args.lines().filter(|a| a.starts_with("http")).map(String::from).collect::<Vec<_>>())
            .collect()
    }

    /// Waits until the browser has been given this page.
    pub fn wait_for_page(&self, url: &str) {
        let found = wait_until(PATIENCE, || self.pages().iter().any(|p| p == url).then_some(()));
        found.unwrap_or_else(|| panic!("no page {url} in {:?}; rembro said:\n{}", self.pages(), self.stderr.text()));
    }

    /// The port of rembro's SOCKS server, from the browser's arguments.
    pub fn socks_port(&self) -> u16 {
        let args = self.launch(1);
        let port = args.iter().find_map(|a| a.strip_prefix("--proxy-server=socks5://127.0.0.1:"));
        port.unwrap_or_else(|| panic!("no --proxy-server in {args:?}")).parse().unwrap()
    }

    /// Connects to `host` and `port` through the target, as the browser would.
    pub fn connect(&self, host: &str, port: u16) -> io::Result<TcpStream> {
        socks_connect(self.socks_port(), host, port)
    }

    pub fn signal(&self, signal: &str) {
        let status = Command::new("kill").args(["-s", signal, &self.child.id().to_string()]).status().unwrap();
        assert!(status.success());
    }

    /// Waits for rembro to exit by itself, and for the tests to have read what it wrote. A program
    /// that it leaves running can hold its streams open, which they don't wait for.
    pub fn exit(&mut self) -> ExitStatus {
        let status = wait_until(PATIENCE, || self.child.try_wait().unwrap());
        let status = status.unwrap_or_else(|| panic!("rembro is still running; it said:\n{}", self.stderr.text()));
        let open = || [&self.stdout, &self.stderr].iter().any(|o| o.open.load(Ordering::SeqCst));
        wait_until(Duration::from_secs(3), || (!open()).then_some(()));
        status
    }

    pub fn running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.running() {
            self.signal("TERM");
            if wait_until(Duration::from_secs(10), || self.child.try_wait().unwrap()).is_none() {
                let _ = Command::new("kill").args(["-s", "KILL", &format!("-{}", self.child.id())]).status();
                let _ = self.child.wait();
            }
        }
    }
}

/// Calls `f` until it returns something, for as long as `timeout`.
pub fn wait_until<T>(timeout: Duration, mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(found) = f() {
            return Some(found);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    }
}

pub fn wait<T>(what: &str, f: impl FnMut() -> Option<T>) -> T {
    wait_until(PATIENCE, f).unwrap_or_else(|| panic!("waited {PATIENCE:?} for {what}"))
}

/// Connects through the SOCKS server on `proxy`, which gets the name to look up. The error for a
/// connection that the server refuses has its SOCKS reply code in it.
pub fn socks_connect(proxy: u16, host: &str, port: u16) -> io::Result<TcpStream> {
    let mut s = TcpStream::connect((Ipv4Addr::LOCALHOST, proxy))?;
    s.set_read_timeout(Some(PATIENCE))?;
    s.write_all(&[5, 1, 0])?;
    let mut chosen = [0u8; 2];
    s.read_exact(&mut chosen)?;
    let mut request = vec![5, 1, 0, 3, host.len() as u8];
    request.extend_from_slice(host.as_bytes());
    request.extend_from_slice(&port.to_be_bytes());
    s.write_all(&request)?;
    let mut head = [0u8; 4];
    s.read_exact(&mut head)?;
    let rest = match head[3] {
        1 => 4 + 2,
        4 => 16 + 2,
        _ => return Err(io::Error::other("an address that rembro does not send")),
    };
    s.read_exact(&mut vec![0u8; rest])?;
    if head[1] != 0 {
        return Err(io::Error::other(format!("SOCKS reply {}", head[1])));
    }
    Ok(s)
}

/// Sends a GET request and returns the whole response.
pub fn get(mut s: TcpStream, host: &str, path: &str) -> String {
    s.set_read_timeout(Some(PATIENCE)).unwrap();
    s.write_all(format!("GET {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n").as_bytes()).unwrap();
    let mut response = String::new();
    s.read_to_string(&mut response).unwrap();
    response
}

/// A port that nothing uses now, below those that Linux gives out by itself. A listener opened to
/// try it could stay open for a while in a process that another test is starting.
pub fn free_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    loop {
        let n = NEXT.fetch_add(1, Ordering::Relaxed) + std::process::id() * 37;
        let port = 12000 + (n % 18000) as u16;
        let suffix = format!(":{port:04X}");
        let used = |table: &str| {
            let table = fs::read_to_string(table).unwrap_or_default();
            table.lines().any(|l| l.split_whitespace().nth(1).is_some_and(|local| local.ends_with(&suffix)))
        };
        if !used("/proc/net/tcp") && !used("/proc/net/tcp6") {
            return port;
        }
    }
}

/// A server on this machine's loopback that hands each connection to `serve`, in a thread of its own.
pub fn listen(port: u16, serve: impl Fn(TcpStream) + Send + Sync + 'static) -> SocketAddr {
    // A process that another test is starting may still have a listener that was open here.
    let l = wait("the port to be free", || match TcpListener::bind((Ipv4Addr::LOCALHOST, port)) {
        Err(e) if e.kind() == ErrorKind::AddrInUse => None,
        l => Some(l.unwrap()),
    });
    let addr = l.local_addr().unwrap();
    let serve = Arc::new(serve);
    thread::spawn(move || {
        for s in l.incoming().flatten() {
            let serve = serve.clone();
            thread::spawn(move || serve(s));
        }
    });
    addr
}

/// Reads an HTTP request's head and returns it.
pub fn read_request(s: &mut TcpStream) -> String {
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") && matches!(s.read(&mut b), Ok(1)) {
        head.push(b[0]);
    }
    String::from_utf8_lossy(&head).into_owned()
}

pub fn respond(s: &mut TcpStream, body: &str) {
    let _ = write!(
        s,
        "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
}

/// An HTTP server that takes `delay` to answer each request with `body`.
pub fn http_server(port: u16, delay: Duration, body: &'static str) -> SocketAddr {
    listen(port, move |mut s| {
        if !read_request(&mut s).is_empty() {
            thread::sleep(delay);
            respond(&mut s, body);
        }
    })
}

/// The processes whose command line has `needle` in it.
pub fn processes(needle: &str) -> Vec<u32> {
    processes_with(needle, &["cmdline"])
}

/// The processes that have `needle` in one of these files in /proc/PID.
fn processes_with(needle: &str, files: &[&str]) -> Vec<u32> {
    let has = |path: String| fs::read(path).is_ok_and(|c| String::from_utf8_lossy(&c).contains(needle));
    let Ok(entries) = fs::read_dir("/proc") else { return Vec::new() };
    entries
        .flatten()
        .filter_map(|e| e.file_name().to_str()?.parse().ok())
        .filter(|pid| files.iter().any(|file| has(format!("/proc/{pid}/{file}"))))
        .collect()
}

/// Where a program is in PATH.
pub fn which(program: &str) -> String {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let found = std::env::split_paths(&path).map(|d| d.join(program)).find(|p| p.is_file());
    found.unwrap_or_else(|| panic!("no {program} in PATH")).to_str().unwrap().to_string()
}

pub fn exists(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}
