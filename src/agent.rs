//! The side of rembro that runs in the target, started as `rembro agent`.
//!
//! It speaks the mux protocol on the stdin and stdout it was given and exits, taking the
//! processes it started with it, when rembro goes away.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, Read, Write};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::os::fd::FromRawFd;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::os::unix::process::{CommandExt, ExitStatusExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::browser::{Os, Resolved};
use crate::host::Limiter;
use crate::mux::{Handler, Mux, Sock};
use crate::proto::{Addr, Call, Event, Info, Open, Opened, PROTOCOL, ProfileSpec};
use crate::{profile, sys, util};

pub fn self_hash() -> io::Result<String> {
    Ok(format!("{:016x}", util::fnv64(&fs::read("/proc/self/exe")?)))
}

pub fn main(args: &[String]) -> ! {
    if args.iter().any(|a| a == "--check") {
        std::process::exit(0);
    }
    let hash = match self_hash() {
        Ok(h) => h,
        Err(e) => {
            eprintln!("rembro agent: cannot read its own executable: {e}");
            std::process::exit(1);
        }
    };
    // Keep the protocol's pipes for the mux, and point fds 0 and 1 elsewhere so that
    // nothing else can read or write them by accident.
    let (input, mut output) = unsafe {
        let i = libc::dup(0);
        let o = libc::dup(1);
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        libc::dup2(null, 0);
        libc::dup2(2, 1);
        libc::fcntl(i, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(o, libc::F_SETFD, libc::FD_CLOEXEC);
        (File::from_raw_fd(i), File::from_raw_fd(o))
    };
    if writeln!(output, "rembro-agent {hash}").and_then(|_| output.flush()).is_err() {
        std::process::exit(1);
    }

    let (closed_tx, closed_rx) = mpsc::channel();
    // SIGINT, SIGTERM and SIGHUP end the agent as the end of its input does, once it has
    // stopped what it started and deleted its files. This must come before any other thread
    // starts.
    let signalled = Mutex::new(closed_tx.clone());
    sys::on_signals(move |_| {
        let _ = signalled.lock().unwrap().send(());
    });
    // The local target's agent is rembro's own executable, which can be in a directory that only
    // root can write to. Its directory is not the one that uploaded agents use, since a container
    // can share this home directory and have no rembro at that path.
    let local = args.iter().any(|a| a == "--local");
    let dir = if local { util::cache_dir().join("rembro/local") } else { agent_dir() };
    let agent = Arc::new(Agent {
        dir,
        procs: Mutex::new(HashMap::new()),
        groups: Mutex::new(Vec::new()),
        dirs: Mutex::new(Vec::new()),
        files: Mutex::new(Vec::new()),
        marks: Mutex::new(Vec::new()),
        restores: Mutex::new(Vec::new()),
        ports: Mutex::new(HashMap::new()),
        shim: Mutex::new(None),
        limiter: Mutex::new(Limiter::for_agent()),
        took_over: AtomicBool::new(false),
        target_proxy: AtomicBool::new(false),
        proxy: ProxyEnv::from_env(),
        spawner: spawner(),
        closed: Mutex::new(Some(closed_tx)),
    });
    let _mux = Mux::start(input, output, Arc::new(agent.clone()), true);
    let _ = closed_rx.recv();
    agent.cleanup();
    std::process::exit(0);
}

struct Agent {
    /// Where the BROWSER and xdg-open commands go, and the tools that rembro uploads.
    dir: PathBuf,
    /// Running processes by id, as process group ids.
    procs: Mutex<HashMap<u32, i32>>,
    /// Every process group started, to signal at exit even after their leaders exit.
    groups: Mutex<Vec<i32>>,
    dirs: Mutex<Vec<PathBuf>>,
    /// Files to delete at exit, such as the URL socket.
    files: Mutex<Vec<PathBuf>>,
    /// Browser profiles this session has open.
    marks: Mutex<Vec<profile::SessionMark>>,
    /// Put back the settings of Firefox profiles that rembro did not create, once their browser has exited.
    restores: Mutex<Vec<profile::Restore>>,
    /// Debugging ports this session has reserved, by `Call::PortFree` or by listening on them.
    ports: Mutex<HashMap<u16, Option<PortLock>>>,
    /// The directory with the BROWSER and xdg-open commands, and the socket they send URLs to,
    /// once `Call::Shim` set them up.
    shim: Mutex<Option<(PathBuf, PathBuf)>>,
    /// Counts the pages passed on to rembro.
    limiter: Mutex<Limiter>,
    /// Whether this agent ended the one that its session had before.
    took_over: AtomicBool,
    target_proxy: AtomicBool,
    proxy: ProxyEnv,
    spawner: Sender<(Command, Sender<io::Result<std::process::Child>>)>,
    closed: Mutex<Option<Sender<()>>>,
}

/// Starts processes from one thread that lives as long as the agent, because
/// PR_SET_PDEATHSIG fires when the thread that forked a child exits.
fn spawner() -> Sender<(Command, Sender<io::Result<std::process::Child>>)> {
    let (tx, rx) = mpsc::channel::<(Command, Sender<io::Result<std::process::Child>>)>();
    thread::spawn(move || {
        for (mut cmd, reply) in rx {
            let _ = reply.send(cmd.spawn());
        }
    });
    tx
}

impl Agent {
    fn cleanup(&self) {
        let groups = self.groups.lock().unwrap().clone();
        for &g in &groups {
            unsafe { libc::kill(-g, libc::SIGTERM) };
        }
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !self.procs.lock().unwrap().is_empty() {
            thread::sleep(Duration::from_millis(50));
        }
        for &g in &groups {
            unsafe { libc::kill(-g, libc::SIGKILL) };
        }
        for d in self.dirs.lock().unwrap().iter() {
            let _ = fs::remove_dir_all(d);
        }
        for f in self.files.lock().unwrap().iter() {
            let _ = fs::remove_file(f);
        }
        self.restores.lock().unwrap().clear();
        self.marks.lock().unwrap().clear();
        self.ports.lock().unwrap().clear();
    }

    /// Whether no other rembro session here has reserved the port. If none has, it stays
    /// reserved for this session until the agent exits, because a browser that is to listen
    /// on it takes a while to start.
    fn reserve_port(&self, port: u16) -> bool {
        let mut ports = self.ports.lock().unwrap();
        if ports.contains_key(&port) {
            return true;
        }
        let path =
            socket_dir(std::env::var("XDG_RUNTIME_DIR").ok().as_deref()).map(|d| d.join(format!("port-{port}.lock")));
        // A holder removes the file when it is done.
        let lock = match path.map(|p| (util::lock_file(&p), p)) {
            Some((Ok(Some(file)), path)) => Some(PortLock { path, _lock: file }),
            Some((Ok(None), _)) => return false,
            _ => None,
        };
        ports.insert(port, lock);
        true
    }

    fn home(&self) -> Option<String> {
        util::home()
    }

    fn path(&self, p: &str) -> Result<PathBuf, String> {
        let path = util::expand_home(p, self.home().as_deref());
        if !path.is_absolute() {
            return Err(format!("{p} is not an absolute path"));
        }
        Ok(path)
    }

    fn info(&self) -> Info {
        let mut uts: libc::utsname = unsafe { std::mem::zeroed() };
        let arch = if unsafe { libc::uname(&mut uts) } == 0 {
            unsafe { std::ffi::CStr::from_ptr(uts.machine.as_ptr()) }.to_string_lossy().into_owned()
        } else {
            String::new()
        };
        let runtime_dir = std::env::var("XDG_RUNTIME_DIR").ok().filter(|d| {
            d.starts_with('/')
                && fs::metadata(d).is_ok_and(|m| m.is_dir())
                && unsafe { libc::access(std::ffi::CString::new(d.as_str()).unwrap().as_ptr(), libc::W_OK) } == 0
        });
        let shm_bytes = std::ffi::CString::new("/dev/shm").ok().and_then(|p| {
            let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
            (unsafe { libc::statvfs(p.as_ptr(), &mut st) } == 0).then(|| st.f_blocks as u64 * st.f_frsize as u64)
        });
        Info {
            arch,
            uid: sys::uid(),
            home: self.home(),
            runtime_dir: runtime_dir.clone(),
            hostname: sys::hostname(),
            shm_bytes,
            proxy: self.proxy.https.as_ref().or(self.proxy.http.as_ref()).map(|p| format!("{}:{}", p.host, p.port)),
            protocol: PROTOCOL,
            agent_dir: self.dir.to_string_lossy().into_owned(),
            os: os_ids(),
            display: std::env::var("DISPLAY").ok().filter(|d| !d.is_empty()),
            wayland_display: std::env::var("WAYLAND_DISPLAY")
                .ok()
                .filter(|d| !d.is_empty() && (d.starts_with('/') || runtime_dir.is_some())),
        }
    }

    fn handle(self: &Arc<Self>, mux: &Arc<Mux>, call: Call) -> Result<Value, String> {
        Ok(match call {
            Call::Info => json!(self.info()),
            Call::Configure { target_proxy } => {
                self.target_proxy.store(target_proxy, Ordering::Relaxed);
                Value::Null
            }
            Call::Find { groups } => {
                let home = self.home();
                for (i, group) in groups.iter().enumerate() {
                    for cand in group {
                        if let Some(p) = util::find_executable(cand, home.as_deref()) {
                            return Ok(json!([i, p.to_string_lossy()]));
                        }
                    }
                }
                Value::Null
            }
            Call::Mkdtemp => {
                let dir = util::mkdtemp(&self.runtime_base(), "rembro-").map_err(|e| format!("mkdtemp: {e}"))?;
                self.dirs.lock().unwrap().push(dir.clone());
                json!(dir.to_string_lossy())
            }
            Call::ReadFile { path } => match fs::read(self.path(&path)?) {
                Ok(data) => json!(data),
                Err(e) if e.kind() == io::ErrorKind::NotFound => Value::Null,
                Err(e) => return Err(format!("cannot read {path}: {e}")),
            },
            Call::WriteFile { path, data, mode } => {
                let path = self.path(&path)?;
                if let Some(parent) = path.parent() {
                    let _ = fs::create_dir_all(parent);
                }
                let mut f = OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .mode(mode)
                    .open(&path)
                    .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
                f.write_all(&data).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
                json!(path.to_string_lossy())
            }
            Call::Listen { id, addr } => json!(self.listen(mux, id, addr)?),
            Call::Listening => {
                let mut ports: Vec<u16> = util::listening()
                    .into_iter()
                    .filter(|l| util::is_loopback_or_any(&l.addr))
                    .map(|l| l.port)
                    .collect();
                ports.sort_unstable();
                ports.dedup();
                json!(ports)
            }
            Call::ProbeHttp { ports } => json!(probe_http(&ports)),
            Call::PortFree { port } => {
                json!(TcpListener::bind(("127.0.0.1", port)).is_ok() && self.reserve_port(port))
            }
            Call::FreePort => {
                let l = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
                json!(l.local_addr().map_err(|e| e.to_string())?.port())
            }
            Call::Spawn { proc, argv, mut env, unset, shim, output } => {
                if shim && let Some((bin, socket)) = self.shim.lock().unwrap().clone() {
                    let path = env
                        .iter()
                        .find(|(k, _)| k == "PATH")
                        .map(|(_, v)| v.clone())
                        .or_else(|| std::env::var("PATH").ok())
                        .unwrap_or_default();
                    env.retain(|(k, _)| k != "PATH" && k != "BROWSER");
                    env.push(("PATH".into(), format!("{}:{path}", bin.display())));
                    env.push(("BROWSER".into(), bin.join("rembro-open").to_string_lossy().into_owned()));
                    env.push((SOCKET_VAR.into(), socket.to_string_lossy().into_owned()));
                }
                self.spawn(mux, proc, argv, env, unset, output)?;
                Value::Null
            }
            Call::Kill { proc, signal } => {
                if let Some(&pg) = self.procs.lock().unwrap().get(&proc) {
                    unsafe { libc::kill(-pg, signal) };
                }
                Value::Null
            }
            Call::Stat { path } => json!(fs::metadata(self.path(&path)?).ok().map(|m| m.len())),
            Call::Shim { session, headless, closed } => {
                json!(self.shim(mux, session, headless, closed)?.to_string_lossy())
            }
            Call::ExtraCas => json!(extra_cas()),
            Call::Capture { argv, timeout_ms } => json!(capture(&argv, Duration::from_millis(timeout_ms))?),
            Call::Profile { profile, family, target } => {
                let claimed = match profile {
                    ProfileSpec::Kept { path } => profile::claim(&self.path(&path)?, family, &target)?,
                    ProfileSpec::Temp { fork } => {
                        let fork = fork.map(|f| self.path(&f)).transpose()?;
                        let claimed = profile::create_temp(&std::env::temp_dir(), fork.as_deref(), None, &target)?;
                        self.dirs.lock().unwrap().push(claimed.path.clone());
                        claimed
                    }
                    ProfileSpec::System { browser, exe, name, fork } => {
                        let kept = format!("~/.local/share/rembro/profiles/{browser}/system");
                        profile::check_kept_system(&self.path(&kept)?)?;
                        let browser = Resolved { name: browser, family, path: exe };
                        let own = profile::find_own(&browser, name.as_deref(), Os::Linux, self.home().as_deref())?;
                        if fork {
                            let temp = std::env::temp_dir();
                            let claimed =
                                profile::create_temp(&temp, Some(&own.path), own.directory.as_deref(), &target)?;
                            self.dirs.lock().unwrap().push(claimed.path.clone());
                            claimed
                        } else {
                            let claimed = profile::claim_own(&own, family, &target)?;
                            if !claimed.busy
                                && let Err(e) = profile::restore(&claimed.path)
                            {
                                eprintln!(
                                    "rembro agent: could not put back the settings an earlier session changed: {e}"
                                );
                            }
                            claimed
                        }
                    }
                };
                self.marks.lock().unwrap().extend(claimed.mark);
                json!(Opened {
                    path: claimed.path.to_string_lossy().into_owned(),
                    busy: claimed.busy,
                    directory: claimed.directory,
                })
            }
            Call::SaveFirefox { path, keys } => {
                let restore = profile::save_firefox(&self.path(&path)?, &keys)?;
                self.restores.lock().unwrap().push(restore);
                Value::Null
            }
        })
    }

    /// Listens for the URLs that the BROWSER and xdg-open commands send, and writes the commands.
    fn shim(
        self: &Arc<Self>,
        mux: &Arc<Mux>,
        session: String,
        headless: bool,
        closed: Option<String>,
    ) -> Result<PathBuf, String> {
        let mut shim = self.shim.lock().unwrap();
        if let Some((bin, _)) = &*shim {
            return Ok(bin.clone());
        }
        let dir = socket_dir(std::env::var("XDG_RUNTIME_DIR").ok().as_deref())
            .ok_or("no private directory for the URL socket")?;
        let kind = if headless { HEADLESS } else { SOCKET };
        let path = dir.join(format!("{kind}{}.sock", std::process::id()));
        let _ = fs::remove_file(&path);
        self.took_over.store(end_agent_of(&session), Ordering::Relaxed);
        let l = UnixListener::bind(&path).map_err(|e| format!("cannot listen on {}: {e}", path.display()))?;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        self.files.lock().unwrap().push(path.clone());
        let (me, mux) = (self.clone(), mux.clone());
        thread::spawn(move || {
            for s in l.incoming().flatten() {
                let (me, mux, session, closed) = (me.clone(), mux.clone(), session.clone(), closed.clone());
                thread::spawn(move || me.answer(&mux, s, &session, closed.as_deref()));
            }
        });

        let exe = fs::read_link("/proc/self/exe").map_err(|e| format!("cannot find the agent: {e}"))?;
        let bin = self.dir.join("bin");
        if !bin.is_absolute() {
            return Err("HOME is not set, so there is no directory for its commands".into());
        }
        sys::create_private_dirs(&bin).map_err(|e| format!("cannot create {}: {e}", bin.display()))?;
        for (name, fallback) in [("rembro-open", ""), ("xdg-open", "--fallback xdg-open ")] {
            let script = format!("{WRAPPER}{} open {fallback}\"$@\"\n", util::sh_quote(&exe.to_string_lossy()));
            let path = bin.join(name);
            let tmp = bin.join(format!(".{name}.{}", std::process::id()));
            fs::write(&tmp, script)
                .and_then(|_| fs::set_permissions(&tmp, fs::Permissions::from_mode(0o755)))
                .and_then(|_| fs::rename(&tmp, &path))
                .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        }
        *shim = Some((bin.clone(), path));
        Ok(bin)
    }

    /// Answers one line on the socket: a URL to open, or from this session's next agent, a
    /// request to exit.
    fn answer(self: &Arc<Self>, mux: &Arc<Mux>, s: UnixStream, session: &str, closed: Option<&str>) {
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        let mut line = Vec::new();
        let _ = io::BufReader::new(&s).take(8193).read_until(b'\n', &mut line);
        let line = String::from_utf8_lossy(&line).trim().to_string();
        let reply = if line.strip_prefix(END) == Some(session) {
            let _ = (&s).write_all(b"ok\n");
            self.closed();
            // The next agent waits for the end of this connection, which comes as this one exits.
            std::mem::forget(s);
            return;
        } else if !util::is_web_url(&line) {
            "only http and https URLs can be opened\n"
        } else if let Some(why) = closed {
            &format!("the page stays closed, since {why}\n")
        } else if !self.limiter.lock().unwrap().allow() {
            "the page stays closed, since rembro opens at most ten in ten seconds\n"
        } else {
            mux.event(&Event::Open { url: line });
            "ok\n"
        };
        let _ = (&s).write_all(reply.as_bytes());
    }

    fn runtime_base(&self) -> PathBuf {
        match self.info().runtime_dir {
            Some(d) => PathBuf::from(d),
            None => std::env::temp_dir(),
        }
    }

    fn listen(self: &Arc<Self>, mux: &Arc<Mux>, id: u32, addr: Addr) -> Result<u16, String> {
        match addr {
            Addr::Tcp { host, port } => {
                let reserved = port == 0 || self.ports.lock().unwrap().contains_key(&port);
                if !reserved && !self.reserve_port(port) {
                    return Err(format!("cannot listen on {host}:{port}: another rembro session is about to use it"));
                }
                let deadline = Instant::now() + Duration::from_secs(1);
                let l = loop {
                    match TcpListener::bind((host.as_str(), port)) {
                        // The session's last agent may still be letting go of it.
                        Err(e)
                            if e.kind() == io::ErrorKind::AddrInUse
                                && self.took_over.load(Ordering::Relaxed)
                                && Instant::now() < deadline =>
                        {
                            thread::sleep(Duration::from_millis(20));
                        }
                        result => break result,
                    }
                };
                let l = l.map_err(|e| {
                    // Something other than rembro has it, and may let it go.
                    if !reserved {
                        self.ports.lock().unwrap().remove(&port);
                    }
                    format!("cannot listen on {host}:{port}: {e}")
                })?;
                let port = l.local_addr().map_err(|e| e.to_string())?.port();
                let mux = mux.clone();
                thread::spawn(move || {
                    for s in l.incoming().flatten() {
                        let _ = s.set_nodelay(true);
                        let mux = mux.clone();
                        thread::spawn(move || {
                            let _ = mux.open(&Open::Forward { id }, Sock::Tcp(s), |_, _| ());
                        });
                    }
                });
                Ok(port)
            }
            Addr::Unix { path } => {
                let path = self.path(&path)?;
                if fs::symlink_metadata(&path).is_ok_and(|m| {
                    use std::os::unix::fs::FileTypeExt;
                    m.file_type().is_socket()
                }) {
                    let _ = fs::remove_file(&path);
                }
                let l = UnixListener::bind(&path).map_err(|e| format!("cannot listen on {}: {e}", path.display()))?;
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
                let mux = mux.clone();
                thread::spawn(move || {
                    for s in l.incoming().flatten() {
                        let mux = mux.clone();
                        thread::spawn(move || {
                            let _ = mux.open(&Open::Forward { id }, Sock::Unix(s), |_, _| ());
                        });
                    }
                });
                Ok(0)
            }
        }
    }

    fn spawn(
        self: &Arc<Self>,
        mux: &Arc<Mux>,
        id: u32,
        argv: Vec<String>,
        env: Vec<(String, String)>,
        unset: Vec<String>,
        output: bool,
    ) -> Result<(), String> {
        if argv.is_empty() {
            return Err("nothing to run".into());
        }
        let mut cmd = Command::new(&argv[0]);
        let to = || if output { Stdio::piped() } else { Stdio::null() };
        cmd.args(&argv[1..]).stdin(Stdio::null()).stdout(to()).stderr(to()).process_group(0);
        for k in &unset {
            cmd.env_remove(k);
        }
        cmd.envs(env);
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL);
                Ok(())
            });
        }
        sys::unblock_signals(&mut cmd);
        let (tx, rx) = mpsc::channel();
        self.spawner.send((cmd, tx)).map_err(|_| "the agent is shutting down".to_string())?;
        let mut child = rx
            .recv()
            .map_err(|_| "the agent is shutting down".to_string())?
            .map_err(|e| format!("{}: {e}", argv[0]))?;
        let pid = child.id() as i32;
        self.procs.lock().unwrap().insert(id, pid);
        self.groups.lock().unwrap().push(pid);

        let mut readers = Vec::new();
        for (stream, pipe) in [
            (1, child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>)),
            (2, child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>)),
        ] {
            let Some(mut pipe) = pipe else { continue };
            let mux = mux.clone();
            readers.push(thread::spawn(move || {
                let _ = mux.send_stream(&Open::Output { proc: id, stream }, &mut pipe);
                // The pipe closes here, so that a process that writes more than rembro wants gets
                // SIGPIPE. Without a connection the agent is about to stop the process, which can
                // still write while it exits.
                if mux.is_closed() {
                    let _ = io::copy(&mut pipe, &mut io::sink());
                }
            }));
        }
        let (me, mux) = (self.clone(), mux.clone());
        thread::spawn(move || {
            let status = child.wait();
            for r in readers {
                let _ = r.join();
            }
            me.procs.lock().unwrap().remove(&id);
            let (code, signal) = match status {
                Ok(s) => (s.code(), s.signal()),
                Err(_) => (None, None),
            };
            mux.event(&Event::Exited { proc: id, code, signal });
        });
        Ok(())
    }

    fn connect(&self, host: &str, port: u16) -> Result<TcpStream, String> {
        if self.target_proxy.load(Ordering::Relaxed)
            && let Some(proxy) = self.proxy.for_host(host, port)
        {
            return connect_via(proxy, host, port);
        }
        connect_direct(host, port)
    }
}

// Implemented on the Arc because calls start threads that need their own reference.
impl Handler for Arc<Agent> {
    fn call(&self, mux: &Arc<Mux>, call: Value) -> Result<Value, String> {
        let call: Call = serde_json::from_value(call).map_err(|e| format!("unknown request: {e}"))?;
        self.handle(mux, call)
    }

    fn open(&self, _mux: &Arc<Mux>, target: Value) -> Result<Sock, String> {
        match serde_json::from_value::<Open>(target).map_err(|e| format!("other: {e}"))? {
            Open::Tcp { host, port } => self.connect(&host, port).map(Sock::Tcp),
            Open::Forward { .. } | Open::Output { .. } => Err("other: only the agent opens these".into()),
            Open::Store { path, size, mode } => {
                let path = self.path(&path).map_err(|e| format!("other: {e}"))?;
                let (a, b) = UnixStream::pair().map_err(|e| format!("other: {e}"))?;
                let tmp = path.with_file_name(format!(
                    ".{}.{}",
                    path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default(),
                    std::process::id()
                ));
                // If the agent exits before the whole file has come, the part that came goes too.
                self.files.lock().unwrap().push(tmp.clone());
                thread::spawn(move || store(b, &path, &tmp, size, mode));
                Ok(Sock::Unix(a))
            }
        }
    }

    fn event(&self, _event: Value) {}

    fn closed(&self) {
        if let Some(tx) = self.closed.lock().unwrap().take() {
            let _ = tx.send(());
        }
    }
}

/// Runs a command for at most `timeout`, returning its exit code and up to 64 KiB of stdout.
fn capture(argv: &[String], timeout: Duration) -> Result<(Option<i32>, String), String> {
    let Some((prog, args)) = argv.split_first() else { return Err("nothing to run".into()) };
    let mut cmd = Command::new(prog);
    cmd.args(args).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    sys::unblock_signals(&mut cmd);
    let mut child = cmd.spawn().map_err(|e| format!("{prog}: {e}"))?;
    let out = child.stdout.take().unwrap();
    let reader = thread::spawn(move || {
        let mut data = Vec::new();
        let _ = out.take(64 << 10).read_to_end(&mut data);
        data
    });
    let deadline = Instant::now() + timeout;
    let code = loop {
        if let Ok(Some(status)) = child.try_wait() {
            break status.code();
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    Ok((code, String::from_utf8_lossy(&reader.join().unwrap_or_default()).into_owned()))
}

/// The directory the agent binary is in.
fn agent_dir() -> PathBuf {
    fs::read_link("/proc/self/exe")
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(std::env::temp_dir)
}

fn os_ids() -> Vec<String> {
    let text = fs::read_to_string("/etc/os-release").unwrap_or_default();
    let mut ids = Vec::new();
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("ID=").or_else(|| line.strip_prefix("ID_LIKE=")) {
            ids.extend(v.trim_matches(['"', '\'']).split_whitespace().map(String::from));
        }
    }
    ids
}

/// Receives a file over a channel into `tmp`: exactly `size` bytes, which then replace `path`,
/// and answers "ok" or an error.
fn store(mut s: UnixStream, path: &Path, tmp: &Path, size: u64, mode: u32) {
    let result = (|| -> io::Result<()> {
        if let Some(parent) = path.parent() {
            sys::create_private_dirs(parent)?;
        }
        let mut f = OpenOptions::new().write(true).create(true).truncate(true).mode(mode).open(tmp)?;
        let n = io::copy(&mut (&mut s).take(size), &mut f)?;
        if n != size {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, format!("got {n} of {size} bytes")));
        }
        f.sync_all()?;
        fs::set_permissions(tmp, fs::Permissions::from_mode(mode))?;
        fs::rename(tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(tmp);
    }
    let reply = match result {
        Ok(()) => "ok\n".to_string(),
        Err(e) => format!("cannot write {}: {e}\n", path.display()),
    };
    let _ = s.write_all(reply.as_bytes());
    let _ = s.shutdown(std::net::Shutdown::Both);
}

/// CA certificates an administrator added to the target's trust store.
fn extra_cas() -> Vec<(String, String)> {
    let mut files = Vec::new();
    fn walk(dir: &Path, depth: u32, files: &mut Vec<PathBuf>) {
        let Ok(entries) = fs::read_dir(dir) else { return };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() && depth < 4 {
                walk(&p, depth + 1, files);
            } else if p.is_file() {
                files.push(p);
            }
        }
    }
    for dir in [
        "/usr/local/share/ca-certificates",
        "/etc/pki/ca-trust/source/anchors",
        "/etc/ca-certificates/trust-source/anchors",
        "/etc/pki/trust/anchors",
    ] {
        walk(Path::new(dir), 0, &mut files);
    }
    // NODE_EXTRA_CA_CERTS sometimes names the whole system bundle, which holds every public root.
    const SYSTEM_BUNDLES: &[&str] = &[
        "/etc/ssl/certs/ca-certificates.crt",
        "/etc/ssl/cert.pem",
        "/etc/pki/tls/certs/ca-bundle.crt",
        "/etc/pki/tls/cert.pem",
        "/etc/pki/ca-trust/extracted/pem/tls-ca-bundle.pem",
        "/etc/ssl/ca-bundle.pem",
    ];
    if let Ok(f) = std::env::var("NODE_EXTRA_CA_CERTS") {
        let real = fs::canonicalize(&f).unwrap_or_else(|_| PathBuf::from(&f));
        if !SYSTEM_BUNDLES.iter().any(|b| fs::canonicalize(b).is_ok_and(|b| b == real)) {
            files.push(PathBuf::from(f));
        }
    }
    let mut out: Vec<(String, String)> = Vec::new();
    for f in files {
        let Ok(text) = fs::read_to_string(&f) else { continue };
        if text.len() < 1 << 20 && text.contains("-----BEGIN CERTIFICATE-----") && !out.iter().any(|(_, t)| *t == text)
        {
            out.push((f.to_string_lossy().into_owned(), text));
        }
    }
    out
}

/// A lock on a debugging port's file, which goes when dropped.
struct PortLock {
    path: PathBuf,
    _lock: File,
}

impl Drop for PortLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// /tmp, or in a debug build another directory that the tests name, so that they don't find the
/// sessions of whoever runs them.
fn tmp() -> PathBuf {
    let tests = if cfg!(debug_assertions) { std::env::var_os("REMBRO_TEST_TMP") } else { None };
    tests.map_or_else(|| "/tmp".into(), PathBuf::from)
}

/// A private per-user directory for the URL sockets: $XDG_RUNTIME_DIR/rembro, or
/// /tmp/rembro-UID. Returns None if the directory is not ours alone.
fn socket_dir(runtime: Option<&str>) -> Option<PathBuf> {
    let dir = match runtime {
        Some(r) if r.starts_with('/') && Path::new(r).is_dir() => Path::new(r).join("rembro"),
        _ => tmp().join(format!("rembro-{}", sys::uid())),
    };
    let _ = sys::create_private_dir(&dir);
    // Checked before its mode changes, since another user can make a link there first.
    let m = fs::symlink_metadata(&dir).ok()?;
    use std::os::unix::fs::MetadataExt;
    if m.is_dir() && m.uid() == sys::uid() {
        sys::set_mode(&dir, 0o700);
    }
    sys::is_private_dir(&dir).then_some(dir)
}

/// `rembro open [--fallback CMD] URL`, run by the BROWSER and xdg-open commands in the
/// target: hands the URL to a rembro session, or runs the real CMD.
pub fn open_main(args: &[String]) -> ! {
    let (fallback, args) = match args {
        [flag, cmd, rest @ ..] if flag == "--fallback" => (Some(cmd.as_str()), rest),
        _ => (None, args),
    };
    if let [url] = args
        && util::is_web_url(url)
    {
        // The real CMD is only for when there is no session. Where a session refuses the page, it
        // would open somewhere other than the pages before it.
        match send_url(url) {
            Some(Ok(())) => std::process::exit(0),
            Some(Err(e)) => {
                eprintln!("rembro-open: {e}");
                std::process::exit(1);
            }
            None if fallback.is_none() => {
                eprintln!("rembro-open: no rembro session is running for this user");
                std::process::exit(1);
            }
            None => {}
        }
    }
    if let Some(cmd) = fallback {
        // Run the real command: the next one in PATH that rembro did not write.
        let path = std::env::var_os("PATH").unwrap_or_default();
        if let Some(real) =
            std::env::split_paths(&path).map(|d| d.join(cmd)).find(|p| util::is_executable(p) && !is_wrapper(p))
        {
            let err = Command::new(&real).args(args).exec();
            eprintln!("rembro-open: {}: {err}", real.display());
            std::process::exit(1);
        }
        eprintln!("rembro-open: no rembro session to open this in, and no other {cmd} in PATH");
    } else {
        eprintln!("usage: rembro-open http(s)://URL");
    }
    std::process::exit(1);
}

/// How the BROWSER and xdg-open commands start, before the agent's path.
const WRAPPER: &str = "#!/bin/sh\nexec ";

/// Whether rembro wrote this command. PATH can have several of its directories in it, one for each
/// target that shares the home directory, and their commands would run each other for ever.
fn is_wrapper(path: &Path) -> bool {
    let mut head = Vec::new();
    File::open(path).is_ok_and(|f| f.take(8192).read_to_end(&mut head).is_ok())
        && head.starts_with(WRAPPER.as_bytes())
        && String::from_utf8_lossy(&head).contains(" open --fallback ")
}

/// Names the socket of the session that started a program.
const SOCKET_VAR: &str = "REMBRO_SOCKET";

/// How the names of the sockets start, for any session and for a headless one.
const SOCKET: &str = "open-";
const HEADLESS: &str = "open-headless-";

/// The sockets to try, best first: that of the session that started this program, and then the
/// newest ones, with headless sessions after all the others.
fn sockets() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(d) = socket_dir(std::env::var("XDG_RUNTIME_DIR").ok().as_deref()) {
        dirs.push(d);
    }
    if let Some(d) = socket_dir(None)
        && !dirs.contains(&d)
    {
        dirs.push(d);
    }
    let mut socks: Vec<_> = dirs
        .iter()
        .filter_map(|d| fs::read_dir(d).ok())
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            let time = e.metadata().ok()?.modified().ok()?;
            name.starts_with(SOCKET).then(|| (name.starts_with(HEADLESS), std::cmp::Reverse(time), e.path()))
        })
        .collect();
    socks.sort();
    let own = std::env::var_os(SOCKET_VAR).map(PathBuf::from);
    own.into_iter().chain(socks.into_iter().map(|s| s.2)).collect()
}

/// Connects to an agent's socket, or deletes one that an agent left behind.
fn connect_socket(path: &Path) -> Option<UnixStream> {
    match UnixStream::connect(path) {
        Ok(s) => Some(s),
        Err(e) => {
            if e.kind() == io::ErrorKind::ConnectionRefused && sys::is_socket(path) {
                let _ = fs::remove_file(path);
            }
            None
        }
    }
}

/// What asks an agent to exit, with its session's ID after it.
const END: &str = "end ";

/// Ends the agent that `session` had on an earlier connection, and waits for it to exit. Where the
/// target has not noticed that the connection dropped, it would go on for a minute or more, with
/// its hold on the debugging port. Returns whether there was one. It asks every agent at the same
/// time, since each one that hangs takes two seconds.
fn end_agent_of(session: &str) -> bool {
    let (tx, rx) = mpsc::channel();
    for path in sockets() {
        let (tx, request) = (tx.clone(), format!("{END}{session}\n"));
        thread::spawn(move || tx.send(end_agent_at(&path, &request)));
    }
    drop(tx);
    rx.iter().any(|ended| ended)
}

fn end_agent_at(path: &Path, request: &str) -> bool {
    let Some(mut s) = connect_socket(path) else { return false };
    let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
    let mut reply = [0u8; 3];
    let ended = s.write_all(request.as_bytes()).and_then(|_| s.read_exact(&mut reply)).is_ok() && reply == *b"ok\n";
    if ended {
        let _ = s.set_read_timeout(Some(Duration::from_secs(10)));
        let _ = s.read(&mut reply);
    }
    ended
}

/// Hands a URL to a session, and returns None if there is none to take it.
fn send_url(url: &str) -> Option<Result<(), String>> {
    for path in sockets() {
        let Some(mut s) = connect_socket(&path) else { continue };
        let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
        if writeln!(s, "{url}").is_err() {
            continue;
        }
        let mut reply = String::new();
        let _ = s.read_to_string(&mut reply);
        return Some(match reply.trim() {
            "ok" => Ok(()),
            "" => Err("the rembro session did not answer".into()),
            why => Err(why.into()),
        });
    }
    None
}

/// Classifies a connection error with a prefix rembro maps to a SOCKS reply.
fn conn_error(e: &io::Error, what: &str) -> String {
    let kind = match e.kind() {
        io::ErrorKind::ConnectionRefused => "refused",
        io::ErrorKind::TimedOut => "timeout",
        io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable => "unreachable",
        _ => "other",
    };
    format!("{kind}: {what}: {e}")
}

/// Whether a name is `localhost` or under it. Such names always mean loopback (RFC 6761), and
/// browsers take them so by themselves, but many resolvers don't know the ones under it.
fn is_localhost(host: &str) -> bool {
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    host == "localhost" || host.ends_with(".localhost")
}

fn connect_direct(host: &str, port: u16) -> Result<TcpStream, String> {
    let addrs: Vec<SocketAddr> = if is_localhost(host) {
        vec![(Ipv4Addr::LOCALHOST, port).into(), (Ipv6Addr::LOCALHOST, port).into()]
    } else {
        (host, port).to_socket_addrs().map_err(|e| format!("dns: {host}: {e}"))?.collect()
    };
    let mut last: Option<io::Error> = None;
    for a in &addrs {
        match TcpStream::connect_timeout(a, Duration::from_secs(10)) {
            Ok(s) => {
                let _ = s.set_nodelay(true);
                return Ok(s);
            }
            // A target without IPv6 has no ::1, which says less than 127.0.0.1 refusing did.
            Err(_) if last.as_ref().is_some_and(|l| l.kind() == io::ErrorKind::ConnectionRefused) => {}
            Err(e) => last = Some(e),
        }
    }
    Err(match last {
        Some(e) => conn_error(&e, &format!("{host}:{port}")),
        None => format!("dns: {host}: no addresses"),
    })
}

fn probe_http(ports: &[u16]) -> Vec<u16> {
    let handles: Vec<_> = ports
        .iter()
        .map(|&port| {
            thread::spawn(move || {
                for ip in ["127.0.0.1", "::1"] {
                    let addr = (ip.parse::<IpAddr>().unwrap(), port).into();
                    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(300)) else { continue };
                    let _ = s.set_read_timeout(Some(Duration::from_millis(1500)));
                    let _ = s.set_write_timeout(Some(Duration::from_millis(500)));
                    if s.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\nUser-Agent: rembro\r\n\r\n").is_err() {
                        return false;
                    }
                    let mut head = [0u8; 5];
                    return s.read_exact(&mut head).is_ok() && &head == b"HTTP/";
                }
                false
            })
        })
        .collect();
    ports.iter().zip(handles).filter_map(|(&p, h)| h.join().unwrap_or(false).then_some(p)).collect()
}

struct ProxyUrl {
    host: String,
    port: u16,
    auth: Option<String>,
}

impl ProxyUrl {
    fn parse(s: &str) -> Option<ProxyUrl> {
        let s = s.trim();
        let rest = match s.split_once("://") {
            Some(("http", rest)) => rest,
            Some(_) => return None,
            None => s,
        };
        let rest = rest.split('/').next()?;
        let (auth, hostport) = match rest.rsplit_once('@') {
            Some((a, h)) => (Some(util::base64(percent_decode(a).as_bytes())), h),
            None => (None, rest),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if !h.ends_with(':') => (h, p.parse().ok()?),
            _ => (hostport, 80),
        };
        let host = host.trim_matches(['[', ']']).to_string();
        if host.is_empty() {
            return None;
        }
        Some(ProxyUrl { host, port, auth })
    }
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or(""), 16)
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// The target's HTTP proxy settings, from the usual environment variables.
struct ProxyEnv {
    http: Option<ProxyUrl>,
    https: Option<ProxyUrl>,
    no_proxy: Vec<String>,
}

impl ProxyEnv {
    fn from_env() -> ProxyEnv {
        let var = |names: &[&str]| names.iter().find_map(|n| std::env::var(n).ok().filter(|v| !v.is_empty()));
        let all = var(&["all_proxy", "ALL_PROXY"]);
        let http = var(&["http_proxy", "HTTP_PROXY"]).or(all.clone()).and_then(|v| ProxyUrl::parse(&v));
        let https = var(&["https_proxy", "HTTPS_PROXY"]).or(all).and_then(|v| ProxyUrl::parse(&v));
        let no_proxy = var(&["no_proxy", "NO_PROXY"])
            .unwrap_or_default()
            .split(',')
            .map(|e| e.trim().to_ascii_lowercase())
            .filter(|e| !e.is_empty())
            .collect();
        ProxyEnv { http, https, no_proxy }
    }

    fn for_host(&self, host: &str, port: u16) -> Option<&ProxyUrl> {
        let host = host.trim_matches(['[', ']']).to_ascii_lowercase();
        if self.no_proxy.iter().any(|e| no_proxy_matches(e, &host)) {
            return None;
        }
        if port == 80 { self.http.as_ref() } else { self.https.as_ref() }
    }
}

fn no_proxy_matches(entry: &str, host: &str) -> bool {
    if entry == "*" {
        return true;
    }
    if let Some((net, bits)) = entry.split_once('/')
        && let (Ok(net), Ok(bits), Ok(ip)) = (net.parse::<IpAddr>(), bits.parse::<u32>(), host.parse::<IpAddr>())
    {
        return match (net, ip) {
            (IpAddr::V4(n), IpAddr::V4(i)) if bits <= 32 => {
                let mask = if bits == 0 { 0 } else { u32::MAX << (32 - bits) };
                u32::from(n) & mask == u32::from(i) & mask
            }
            (IpAddr::V6(n), IpAddr::V6(i)) if bits <= 128 => {
                let mask = if bits == 0 { 0 } else { u128::MAX << (128 - bits) };
                u128::from(n) & mask == u128::from(i) & mask
            }
            _ => false,
        };
    }
    let entry = entry.trim_start_matches('*').trim_start_matches('.');
    let entry = match entry.rsplit_once(':') {
        Some((h, p)) if p.chars().all(|c| c.is_ascii_digit()) && !h.contains(':') => h,
        _ => entry,
    };
    let entry = entry.trim_matches(['[', ']']);
    host == entry || host.ends_with(&format!(".{entry}"))
}

fn connect_via(proxy: &ProxyUrl, host: &str, port: u16) -> Result<TcpStream, String> {
    let mut s = connect_direct(&proxy.host, proxy.port)?;
    let authority = if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") };
    let mut req = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n");
    if let Some(auth) = &proxy.auth {
        req.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    req.push_str("\r\n");
    s.write_all(req.as_bytes()).map_err(|e| conn_error(&e, "proxy"))?;
    let _ = s.set_read_timeout(Some(Duration::from_secs(30)));
    // Read the response a byte at a time so nothing after the headers is consumed.
    let mut head = Vec::new();
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 << 10 {
            return Err("other: the proxy sent an oversized response".into());
        }
        match s.read(&mut b) {
            Ok(1) => head.push(b[0]),
            Ok(_) => return Err("other: the proxy closed the connection".into()),
            Err(e) => return Err(conn_error(&e, "proxy")),
        }
    }
    let _ = s.set_read_timeout(None);
    let status = String::from_utf8_lossy(&head);
    let status = status.lines().next().unwrap_or("");
    match status.split_whitespace().nth(1) {
        Some("200") => Ok(s),
        Some("403") | Some("407") => Err(format!("refused: proxy answered {status}")),
        Some("502") | Some("503") | Some("504") => Err(format!("unreachable: proxy answered {status}")),
        _ => Err(format!("other: proxy answered {status}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_proxy() {
        assert!(no_proxy_matches("localhost", "localhost"));
        assert!(no_proxy_matches(".example.com", "a.example.com"));
        assert!(no_proxy_matches("example.com", "a.example.com"));
        assert!(!no_proxy_matches("example.com", "badexample.com"));
        assert!(no_proxy_matches("10.0.0.0/8", "10.1.2.3"));
        assert!(!no_proxy_matches("10.0.0.0/8", "11.1.2.3"));
        assert!(no_proxy_matches("::1", "::1"));
        assert!(no_proxy_matches("*", "anything"));
        assert!(no_proxy_matches("localhost", "app.localhost"));
    }

    #[test]
    fn localhost() {
        for host in ["localhost", "LocalHost.", "app.localhost", "a.b.LOCALHOST", "app.localhost."] {
            assert!(is_localhost(host), "{host}");
        }
        for host in ["", ".", "localhost.example.com", "notlocalhost", "localhost..", "localhost6"] {
            assert!(!is_localhost(host), "{host}");
        }
    }

    #[test]
    fn uploads() {
        let dir = util::mkdtemp(&std::env::temp_dir(), "rembro-test-").unwrap();
        let (path, tmp) = (dir.join("tool"), dir.join(".tool.1"));
        let upload = |data: &'static [u8], size: u64| {
            let (mut a, b) = UnixStream::pair().unwrap();
            let (path, tmp) = (path.clone(), tmp.clone());
            let stored = thread::spawn(move || store(b, &path, &tmp, size, 0o700));
            a.write_all(data).unwrap();
            a.shutdown(std::net::Shutdown::Write).unwrap();
            let mut reply = String::new();
            a.read_to_string(&mut reply).unwrap();
            stored.join().unwrap();
            reply
        };
        assert_eq!(upload(b"complete", 8), "ok\n");
        assert_eq!(fs::read(&path).unwrap(), b"complete");
        // The connection ends before the whole file has come.
        assert!(upload(b"part", 8).contains("got 4 of 8 bytes"));
        assert_eq!(fs::read(&path).unwrap(), b"complete");
        assert!(!tmp.exists());
        // The whole file came, but can't take the place of what is there.
        fs::remove_file(&path).unwrap();
        fs::create_dir_all(path.join("in-the-way")).unwrap();
        assert!(upload(b"complete", 8).starts_with("cannot write"));
        assert!(!tmp.exists());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn proxy_urls() {
        let p = ProxyUrl::parse("http://gateway.docker.internal:3128").unwrap();
        assert_eq!((p.host.as_str(), p.port, p.auth.is_none()), ("gateway.docker.internal", 3128, true));
        let p = ProxyUrl::parse("http://u%40x:p@proxy:8080/").unwrap();
        assert_eq!(p.auth.as_deref(), Some(util::base64(b"u@x:p").as_str()));
        assert!(ProxyUrl::parse("socks5://proxy:1080").is_none());
    }
}
