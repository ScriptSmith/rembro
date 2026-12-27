//! Programs that run in the target with their windows and sound shown here, and the
//! browser in that mode.

use std::any::Any;
use std::fs;
use std::io::{Read, Write};
use std::net::Shutdown;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::browser::{self, Edit, Family, Gui, Net, Plan, Resolved};
use crate::cli::{Browse, DisplayArg, GuiOpts, ProfileArg};
use crate::host::{self, Conn, Endpoint, HostEvent, Limiter, PULSE_ID, Pages, Session, WAYLAND_ID, X11_ID};
use crate::local::TempDir;
use crate::mux::Sock;
use crate::output::{Lines, Sink};
use crate::proto::{Addr, Call, Event, Open, Opened, ProfileSpec};
use crate::target::Target;
use crate::util::{self, PortSpec};
use crate::wayland::Compositor;
use crate::{fetch, output, profile, pulse, servers, stealth, sys, x11};

fn resolve(s: &Session, choice: &str, family: Option<Family>) -> Result<Resolved, String> {
    let choices = browser::choices(choice, family, browser::Os::Linux)?;
    let groups: Vec<Vec<String>> = choices.iter().map(|c| c.candidates.clone()).collect();
    let found: Option<(usize, String)> = s.call(&Call::Find { groups })?;
    let (i, path) = found.ok_or_else(|| {
        format!(
            "no browser found for {choice:?} in {label}; install one with 'rembro install {label}', \
             or pass --browser ({})",
            browser::NAMES,
            label = s.label
        )
    })?;
    let c = &choices[i];
    Ok(Resolved { name: c.name.clone(), family: c.family, path })
}

fn find(s: &Session, name: &str) -> Result<Option<String>, String> {
    let found: Option<(usize, String)> = s.call(&Call::Find { groups: vec![vec![name.into()]] })?;
    Ok(found.map(|f| f.1))
}

fn host_has(cmd: &str) -> bool {
    util::find_executable(cmd, util::home().as_deref()).is_some()
}

/// Copies `data` to `path` in the target.
pub fn upload(s: &Session, data: Vec<u8>, path: &str, mode: u32) -> Result<(), String> {
    let mux = s.conn.mux();
    let store = Open::Store { path: path.into(), size: data.len() as u64, mode };
    let reply = host::until_signal(move || {
        let (a, mut b) = Sock::pair().map_err(|e| e.to_string())?;
        mux.open(&store, a, |_, _| ())?;
        b.write_all(&data).map_err(|e| format!("upload: {e}"))?;
        b.shutdown(Shutdown::Write);
        let mut reply = String::new();
        let _ = b.read_to_string(&mut reply);
        Ok(reply)
    })?;
    if reply.trim() == "ok" { Ok(()) } else { Err(format!("upload to {path} failed: {}", reply.trim())) }
}

/// A waypipe the target can run: its own, or a static build that rembro uploads.
fn target_waypipe(s: &Session) -> Result<String, String> {
    if let Some(p) = find(s, "waypipe")? {
        return Ok(p);
    }
    let (arch, verbose) = (s.info.arch.clone(), s.verbose);
    let local = host::until_signal(move || fetch::tool("waypipe", &arch, verbose))?;
    let data = fs::read(&local).map_err(|e| format!("cannot read {}: {e}", local.display()))?;
    let path = format!("{}/waypipe-{}", s.info.agent_dir, &fetch::hex(&fetch::sha256(&data))[..16]);
    if s.call::<Option<u64>>(&Call::Stat { path: path.clone() })? != Some(data.len() as u64) {
        if s.verbose {
            eprintln!("rembro: copying waypipe to {} ({} KiB)", s.label, data.len() / 1024);
        }
        upload(s, data, &path, 0o755)?;
    }
    Ok(path)
}

/// Whether waypipe here knows `--secctx`, which it does from version 0.9.2.
fn waypipe_restricts() -> bool {
    let mut cmd = Command::new("waypipe");
    cmd.args(["--secctx", "rembro", "--version"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    cmd.status().is_ok_and(|s| s.success())
}

/// Starts a waypipe client here and returns it with its socket. Where the compositor can, it
/// restricts the target's programs as it does sandboxed ones. waypipe exits if it is asked for
/// that and the compositor can't, as GNOME's can't.
fn waypipe_client(dir: &Path, s: &Session, compositor: &Compositor) -> Result<(KillOnDrop, PathBuf), String> {
    let restrict = compositor.can_restrict() && waypipe_restricts();
    if !restrict && compositor.exposed() && s.target != Target::Local {
        let why = if compositor.can_restrict() {
            "waypipe here has no --secctx option, which version 0.9.2 added"
        } else {
            "this Wayland compositor cannot restrict them"
        };
        eprintln!(
            "rembro: programs in {} may be able to see this screen, read the clipboard and type into other windows, since {why}",
            s.label
        );
    }
    let sock = dir.join("waypipe.sock");
    let mut cmd = Command::new("waypipe");
    cmd.args(["--no-gpu", "-s"]).arg(&sock);
    if restrict {
        cmd.args(["--secctx", "rembro"]);
    }
    // waypipe keeps a socket for the restricted clients in XDG_RUNTIME_DIR, and leaves it there
    // when it is killed.
    cmd.arg("client").env("WAYLAND_DISPLAY", &compositor.socket).env("XDG_RUNTIME_DIR", dir).stdin(Stdio::null());
    sys::own_group(&mut cmd);
    if s.quiet {
        cmd.stderr(Stdio::null());
    }
    sys::unblock_signals(&mut cmd);
    let mut child = KillOnDrop(cmd.spawn().map_err(|e| format!("cannot run waypipe: {e}"))?);
    let deadline = Instant::now() + Duration::from_secs(5);
    while !sys::is_socket(&sock) {
        if Instant::now() > deadline || matches!(child.0.try_wait(), Ok(Some(_))) {
            return Err("the waypipe client did not start".into());
        }
        thread::sleep(Duration::from_millis(50));
    }
    Ok((child, sock))
}

pub fn write(s: &Session, path: &str, data: Vec<u8>, mode: u32) -> Result<String, String> {
    s.call(&Call::WriteFile { path: path.into(), data, mode })
}

struct KillOnDrop(Child);

impl Drop for KillOnDrop {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Revokes an untrusted X11 authorization when the session ends.
struct Revoke(x11::Display, Option<Vec<u8>>, u32);

impl Drop for Revoke {
    fn drop(&mut self) {
        self.0.revoke(self.1.as_deref(), self.2);
    }
}

/// Everything a program in the target needs to show windows and play sound here.
#[derive(Default)]
pub struct GuiSetup {
    pub gui: Option<Gui>,
    /// Command prefix that runs the program under waypipe.
    pub wrapper: Vec<String>,
    pub env: Vec<(String, String)>,
    /// Ports the setup listens on in the target.
    pub exclude: Vec<u16>,
    _guards: Vec<Box<dyn Any>>,
}

/// How windows from the target reach a display.
enum Shown {
    /// Through waypipe, with the target's waypipe.
    Wayland(String, Compositor),
    /// Forwarded to this machine's X server.
    X11,
    /// On the target's own display, such as WSLg's in WSL.
    Target(Gui),
}

/// Why there is no display here, and what to do about it.
fn no_display() -> (&'static str, &'static str) {
    if cfg!(target_os = "macos") {
        ("this Mac has no X11 display", "; install XQuartz from https://www.xquartz.org, then log out and back in")
    } else if cfg!(windows) {
        ("this machine has no X11 display", "; start an X server such as VcXsrv or X410, and set DISPLAY=127.0.0.1:0")
    } else {
        ("this session has neither a Wayland nor an X11 display", "")
    }
}

/// Picks how windows are shown. None means no display.
fn choose_display(opts: &GuiOpts, s: &Session, required: bool) -> Result<Option<Shown>, String> {
    if opts.display == DisplayArg::None {
        return Ok(None);
    }
    let wayland_here = std::env::var_os("WAYLAND_DISPLAY").is_some() && host_has("waypipe");
    let x11_here = x11::Display::from_env().is_some();
    if opts.display != DisplayArg::X11 && wayland_here {
        let through_waypipe = Compositor::from_env().and_then(|compositor| match target_waypipe(s) {
            Ok(path) => Ok(Shown::Wayland(path, compositor)),
            Err(e) => Err(format!("{} has no waypipe, and rembro could not provide one: {e}", s.label)),
        });
        match through_waypipe {
            Ok(shown) => return Ok(Some(shown)),
            Err(e) if opts.display == DisplayArg::Auto && host::signalled().is_none() => eprintln!("rembro: {e}"),
            Err(e) => return Err(e),
        }
    } else if opts.display == DisplayArg::Wayland {
        return Err(if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            "waypipe is not installed on this machine".into()
        } else {
            "this session has no Wayland display (WAYLAND_DISPLAY is not set)".into()
        });
    }
    if x11_here {
        return Ok(Some(Shown::X11));
    }
    if opts.display == DisplayArg::Auto
        && let Some(gui) =
            s.info.wayland_display.as_ref().map(|_| Gui::Wayland).or(s.info.display.as_ref().map(|_| Gui::X11))
    {
        if s.verbose {
            eprintln!("rembro: this machine has no display, so windows go to {}'s own", s.label);
        }
        return Ok(Some(Shown::Target(gui)));
    }
    let (why, hint) = no_display();
    if required {
        return Err(format!("{why} to show windows on{hint}"));
    }
    eprintln!("rembro: {why}, so the program runs without one");
    Ok(None)
}

/// Sets up the display, sound and runtime directory for programs started in `dir`.
pub fn setup_gui(s: &Session, opts: &GuiOpts, dir: &str, required: bool) -> Result<GuiSetup, String> {
    let mut g = GuiSetup::default();
    if s.info.runtime_dir.is_none() {
        g.env.push(("XDG_RUNTIME_DIR".into(), dir.into()));
    }
    match choose_display(opts, s, required)? {
        None => {}
        Some(Shown::Target(gui)) => g.gui = Some(gui),
        Some(Shown::Wayland(waypipe, compositor)) => {
            let host_dir = util::mkdtemp(&util::runtime_base(), "rembro-").map_err(|e| format!("mkdtemp: {e}"))?;
            let host_dir = TempDir(host_dir);
            let (waypipe_client, sock) = waypipe_client(&host_dir.0, s, &compositor)?;
            g._guards.push(Box::new(waypipe_client));
            g._guards.push(Box::new(host_dir));
            s.forward(WAYLAND_ID, Endpoint::Unix(sock));
            let target_sock = format!("{dir}/waypipe.sock");
            s.call::<u16>(&Call::Listen { id: WAYLAND_ID, addr: Addr::Unix { path: target_sock.clone() } })?;
            g.wrapper = vec![
                waypipe,
                "--no-gpu".into(),
                "--title-prefix".into(),
                format!("[{}] ", s.label),
                "-s".into(),
                target_sock,
                "server".into(),
                "--".into(),
            ];
            g.gui = Some(Gui::Wayland);
        }
        Some(Shown::X11) => {
            let display = x11::Display::from_env().ok_or("DISPLAY is not set")?;
            let cookie = display.cookie();
            let mut give = cookie.clone();
            let mut trusted = true;
            if !opts.x11_trusted {
                match display.untrusted(cookie.as_deref()) {
                    Ok((id, c)) => {
                        give = Some(c);
                        trusted = false;
                        g._guards.push(Box::new(Revoke(display.clone(), cookie.clone(), id)));
                    }
                    Err(e) => eprintln!("rembro: this X server cannot make an untrusted connection ({e})"),
                }
            }
            if trusted && s.target != Target::Local {
                eprintln!("rembro: programs in {} can see and type into every window on this X11 display", s.label);
            }
            s.forward(X11_ID, Endpoint::X11(display, give.clone()));
            let number = (10..100)
                .find(|n| {
                    s.call::<u16>(&Call::Listen {
                        id: X11_ID,
                        addr: Addr::Tcp { host: "127.0.0.1".into(), port: 6000 + n },
                    })
                    .is_ok()
                })
                .ok_or_else(|| format!("no free X display number in {}", s.label))?;
            g.exclude.push(6000 + number);
            g.env.push(("DISPLAY".into(), format!("127.0.0.1:{number}")));
            if let Some(cookie) = give {
                let path = write(s, &format!("{dir}/Xauthority"), x11::xauthority(number as u32, &cookie), 0o600)?;
                g.env.push(("XAUTHORITY".into(), path));
            }
            g.env.push(("QT_X11_NO_MITSHM".into(), "1".into()));
            g.gui = Some(Gui::X11);
        }
    }
    if !opts.no_audio
        && let Some(server) = pulse::Server::from_env()
    {
        s.forward(PULSE_ID, Endpoint::Pulse { server, microphone: opts.microphone, label: s.label.clone() });
        let target_sock = format!("{dir}/pulse.sock");
        s.call::<u16>(&Call::Listen { id: PULSE_ID, addr: Addr::Unix { path: target_sock.clone() } })?;
        g.env.push(("PULSE_SERVER".into(), format!("unix:{target_sock}")));
        // Without this, programs would make a cookie of their own in the target's home directory.
        let cookie = write(s, &format!("{dir}/pulse-cookie"), vec![0; pulse::COOKIE], 0o600)?;
        g.env.push(("PULSE_COOKIE".into(), cookie));
    }
    Ok(g)
}

/// The profile in the target, and whether a browser there already has it open.
fn profile_dir(b: &Browse, s: &Session, browser: &Resolved) -> Result<Opened, String> {
    let path_of = |p: &str| -> Result<String, String> {
        if p.contains('/') || p == "~" {
            Ok(p.to_string())
        } else {
            profile::check_name(p)?;
            Ok(format!("~/.local/share/rembro/profiles/{}/{}", browser.name, util::slug(p)))
        }
    };
    let own = |name: Option<&str>, fork| ProfileSpec::System {
        browser: browser.name.clone(),
        exe: browser.path.clone(),
        name: name.map(String::from),
        fork,
    };
    let profile = match b.profile_arg() {
        ProfileArg::Kept(p) => match profile::system_name(&p) {
            Some(name) => own(name, false),
            None => ProfileSpec::Kept { path: path_of(&p)? },
        },
        ProfileArg::Temp => ProfileSpec::Temp { fork: None },
        ProfileArg::Fork(p) => match profile::system_name(&p) {
            Some(name) => own(name, true),
            None => ProfileSpec::Temp { fork: Some(path_of(&p)?) },
        },
    };
    s.call(&Call::Profile { profile, family: browser.family, target: s.label.clone() })
}

/// Prints the command line of the Chromium whose SingletonLock, in the profile $1, names it
/// as HOST-PID. Chromium's browser process rewrites its command line as one line with spaces
/// between the arguments, and other processes' have NULs there.
const COMMAND_LINE: &str = r#"lock=$(readlink "$1/SingletonLock") && tr '\0' '\n' < "/proc/${lock##*-}/cmdline""#;

/// The debugging port of the Chromium that has `profile` open in the target. Chromium writes
/// it to DevToolsActivePort only when it chose the port itself, so for a port that rembro
/// gave it, the port comes from its command line.
fn devtools_port(s: &Session, profile: &str) -> Option<u16> {
    let data: Option<Vec<u8>> = s.call(&Call::ReadFile { path: format!("{profile}/DevToolsActivePort") }).ok()?;
    if let Some(port) = data.and_then(|d| String::from_utf8_lossy(&d).lines().next()?.trim().parse().ok()) {
        return Some(port);
    }
    let argv = ["sh", "-c", COMMAND_LINE, "sh", profile].map(String::from).into();
    let (_, out) = s.call::<(Option<i32>, String)>(&Call::Capture { argv, timeout_ms: 10_000 }).ok()?;
    debugging_port(&out)
}

/// The port in a `--remote-debugging-port` argument of a command line.
fn debugging_port(command_line: &str) -> Option<u16> {
    command_line
        .split_whitespace()
        .find_map(|a| a.strip_prefix("--remote-debugging-port=")?.parse().ok())
        .filter(|&p| p != 0)
}

/// Opens a page in the Chromium listening for CDP on `port` in the target.
fn new_tab(conn: &Conn, port: u16, url: &str) -> Result<(), String> {
    let (mux, url) = (conn.mux(), url.to_string());
    host::until_signal(move || {
        let (a, b) = Sock::pair().map_err(|e| e.to_string())?;
        b.set_timeout(Some(Duration::from_secs(10)));
        mux.open(&Open::Tcp { host: "127.0.0.1".into(), port }, a, |_, _| ())?;
        browser::new_tab(b, &url)
    })
}

/// Opens pages in the headless Chromium in the target once its debugging port answers.
fn open_later(s: &Session, port: u16, urls: Vec<String>) {
    let conn = s.conn.clone();
    thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(60);
        for url in urls {
            while let Err(e) = new_tab(&conn, port, &url) {
                if Instant::now() >= deadline {
                    eprintln!("rembro: could not open {url}: {e}");
                    break;
                }
                thread::sleep(Duration::from_millis(200));
            }
        }
    });
}

pub fn run(b: &Browse, s: &Session, ports: &PortSpec) -> Result<i32, String> {
    let dir: String = s.call(&Call::Mkdtemp)?;
    let browser = resolve(s, &b.browser, b.family)?;
    if s.verbose {
        eprintln!("rembro: using {} ({}) in {}", browser.name, browser.path, s.label);
    }
    let debug = b.debug_port()?;
    if debug.is_some() && browser::debug_endpoint(browser.family, 0).is_none() {
        return Err(format!("--debug needs a Chromium or Firefox browser, not {}", browser.name));
    }
    if debug.is_some() {
        profile::check_debug(&b.profile_arg(), &browser)?;
    }
    let stealth = stealth::prepare(b, s, &browser)?;
    let mut gui_opts = b.gui.clone();
    if b.headless {
        gui_opts.display = DisplayArg::None;
        gui_opts.no_audio = true;
    } else if gui_opts.display == DisplayArg::Auto
        && x11::Display::from_env().is_some()
        && let Some(major) = old_chromium(s, &browser)
    {
        eprintln!(
            "rembro: Chromium {major} in {} predates its Wayland support, so the window goes through X11",
            s.label
        );
        gui_opts.display = DisplayArg::X11;
    }
    let gui = setup_gui(s, &gui_opts, &dir, !b.headless)?;
    let gui_kind = if b.headless { Gui::Headless } else { gui.gui.unwrap_or(Gui::X11) };
    if stealth.is_some() {
        stealth::check_webgl(s, browser.family, gui_kind, &b.browser_args);
    }
    let started = Instant::now();
    let closed = host::takes_no_pages(b, &browser);
    host::take_urls(s, b.headless, closed.clone())?;

    let Opened { path: profile, busy, directory } = profile_dir(b, s, &browser)?;
    let temporary = !matches!(b.profile_arg(), ProfileArg::Kept(_));
    if busy && debug.is_some() {
        return Err(format!(
            "{profile} is already open in another window in {}, which cannot be given a debugging port; close it, \
             or use --fork instead of --profile to start from a copy of it",
            s.label
        ));
    }
    if busy {
        eprintln!("rembro: {profile} is open in another window in {}, so the pages open there", s.label);
    }
    let mut exclude = gui.exclude.clone();
    let mut debug_port = None;
    if let Some(requested) = debug {
        let port = match requested {
            Some(p) => p,
            None if s.call::<bool>(&Call::PortFree { port: 9222 })? => 9222,
            None => s.call::<u16>(&Call::FreePort)?,
        };
        if !s.call::<bool>(&Call::PortFree { port })? {
            return Err(format!("port {port} is already in use in {}", s.label));
        }
        exclude.push(port);
        debug_port = Some(port);
    }
    let mut urls = b.urls.clone();
    let watching = servers::can_watch(b, &browser);
    let mut found = None;
    if urls.is_empty() && !busy {
        let mut first = servers::find(s, ports, &exclude, watching)?;
        urls = std::mem::take(&mut first.urls);
        found = Some(first);
    }
    // A Chromium with a debugging endpoint takes the pages through it, which is the only way
    // headless Chromium takes them. Other browsers get them from a second launch, below.
    if busy
        && browser.family == Family::Chromium
        && let Some(first) = urls.first()
        && let Some(port) = devtools_port(s, &profile)
        && new_tab(&s.conn, port, first).is_ok()
    {
        for url in &urls[1..] {
            if let Err(e) = new_tab(&s.conn, port, url) {
                eprintln!("rembro: could not open {url}: {e}");
            }
        }
        return Ok(0);
    }
    if let Some(port) = debug_port
        && let Some(page) = host::announce_debug(s, browser.family, port)
        && !b.headless
    {
        let path = write(s, &format!("{dir}/attach.html"), page.into_bytes(), 0o644)?;
        urls.insert(0, util::file_url(&path));
    }

    let launch_for = |urls: &[String], first: bool| -> Result<browser::Launch, String> {
        browser::launch(&Plan {
            browser: &browser,
            profile: &profile,
            profile_directory: directory.as_deref(),
            net: Net::Remote,
            gui: gui_kind,
            debug_port: if first { debug_port } else { None },
            urls,
            extra: if first { &b.browser_args } else { &[] },
            root: s.info.uid == 0,
            small_shm: s.info.shm_bytes.is_some_and(|b| b < 1 << 30),
            new_instance: first && !busy,
            temporary,
            verbose: s.verbose,
            stealth: stealth.as_ref(),
        })
    };
    let launch = launch_for(&urls, true)?;
    if s.verbose {
        for change in &launch.stealth {
            eprintln!("rembro: --stealth {change}");
        }
    }
    if stealth.is_some() {
        stealth::check_widevine(s, &browser, &profile, true);
    }
    if s.info.uid == 0 && browser.family == Family::Chromium {
        eprintln!("rembro: {} runs this as root, so Chromium's sandbox is off", s.label);
    }
    // The browser's own Firefox profile gets its settings back when the agent exits.
    if !busy
        && browser.family == Family::Firefox
        && matches!(b.profile_arg(), ProfileArg::Kept(p) if profile::system_name(&p).is_some())
    {
        let keys = launch
            .files
            .iter()
            .filter_map(|(_, e)| if let Edit::Block(block) = e { Some(profile::pref_keys(block)) } else { None })
            .flatten()
            .collect();
        s.call::<serde_json::Value>(&Call::SaveFirefox { path: profile.clone(), keys })?;
    }
    // A browser that already has the profile open reads none of these files.
    let files = if busy { Vec::new() } else { launch.files };
    for (path, edit) in files {
        let data = match edit {
            Edit::Replace(d) => d,
            Edit::Block(block) => {
                let old: Option<Vec<u8>> = s.call(&Call::ReadFile { path: path.clone() })?;
                let old = old.map(|b| String::from_utf8_lossy(&b).into_owned());
                browser::apply_block(old.as_deref(), &block).into_bytes()
            }
        };
        write(s, &path, data, 0o644)?;
    }
    let spawn = |argv: Vec<String>, env: Vec<(String, String)>, unset: Vec<String>, output: Option<[Sink; 2]>| {
        let mut full = gui.wrapper.clone();
        full.extend(argv);
        let mut all_env = gui.env.clone();
        all_env.extend(env);
        s.spawn(full, all_env, unset, true, output)
    };
    let mut sinks = output::sinks(s.quiet);
    if debug_port.is_some() && browser.family == Family::Chromium {
        sinks = announce_banner(sinks);
    }
    let proc = spawn(launch.argv, launch.env, launch.unset, Some(sinks))?;
    let mut pages = Pages::new(launch.later);
    let (conn, dir, family, headless) = (s.conn.clone(), profile.clone(), browser.family, b.headless);
    s.await_browser(headless, move || match family {
        Family::Chromium if headless => {
            let listening = conn.call::<Vec<u16>>(&Call::Listening).unwrap_or_default();
            debug_port.is_some_and(|p| listening.contains(&p))
        }
        Family::Chromium | Family::Firefox if !headless => {
            conn.call(&Call::TakesPages { profile: dir.clone(), family }).unwrap_or(false)
        }
        _ => true,
    });
    // Opens more pages by starting the browser again, which hands them to the running one.
    // Headless browsers take no such hand-off.
    let open = |urls: Vec<String>| {
        if urls.is_empty() {
            return;
        }
        let list = urls.join(" ");
        if s.verbose {
            eprintln!("rembro: opening {list}");
        }
        if let Some(why) = &closed {
            eprintln!("rembro: {list} stays closed, since {why}");
            return;
        }
        if b.headless
            && let Some(port) = debug_port
        {
            open_later(s, port, urls);
            return;
        }
        if let Ok(l) = launch_for(&urls, false)
            && let Err(e) = spawn(l.argv, l.env, l.unset, None)
        {
            eprintln!("rembro: could not open {list}: {e}");
        }
    };
    if watching {
        servers::watch(s, ports, &exclude, found);
    }

    let mut limiter = Limiter::new();
    loop {
        match s.events.recv() {
            Ok(HostEvent::Agent(Event::Exited { proc: p, code, signal })) if p == proc => {
                let status = host::exit_code(code, signal);
                if status != 0 && gui_kind == Gui::Wayland && started.elapsed() < Duration::from_secs(20) {
                    eprintln!(
                        "rembro: the browser exited with status {status} right after starting; if it cannot use \
                         Wayland, try --display x11"
                    );
                }
                return Ok(status);
            }
            Ok(HostEvent::Agent(Event::Open { url })) => {
                if limiter.allow() {
                    open(pages.add(url));
                }
            }
            Ok(HostEvent::NewServer(url)) => {
                eprintln!("rembro: opening {url}, which now answers in {}", s.label);
                open(pages.add(url));
            }
            Ok(HostEvent::BrowserReady) => open(pages.release()),
            Ok(HostEvent::Signal(sig)) => {
                host::wait_exit(
                    s,
                    // The agent ends the browser itself when its connection closes.
                    |e| {
                        matches!(e, HostEvent::AgentClosed(_))
                            || matches!(e, HostEvent::Agent(Event::Exited { proc: p, .. }) if *p == proc)
                    },
                    |sig| s.kill(proc, sig),
                );
                return Ok(128 + sig);
            }
            Ok(HostEvent::AgentClosed(_)) | Err(_) => {
                eprintln!("rembro: the connection to {} closed", s.label);
                return Ok(1);
            }
            Ok(_) => {}
        }
    }
}

/// The major version of a Chromium in the target that is too old for Wayland: before
/// version 98, distributions built Chromium without it, and those builds crash under Wayland.
fn old_chromium(s: &Session, browser: &Resolved) -> Option<u32> {
    if !["chromium", "chrome", "edge", "brave", "playwright-chromium"].contains(&browser.name.as_str()) {
        return None;
    }
    let argv = vec![browser.path.clone(), "--version".into()];
    let (_, out) = s.call::<(Option<i32>, String)>(&Call::Capture { argv, timeout_ms: 10_000 }).ok()?;
    let major = chromium_major(&out)?;
    (major < 98).then_some(major)
}

/// The major version in output such as "Chromium 90.0.4430.212 built on Debian 10.9".
pub fn chromium_major(version: &str) -> Option<u32> {
    version
        .split_whitespace()
        .find(|w| {
            w.split('.').count() >= 3 && w.split('.').all(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()))
        })?
        .split('.')
        .next()?
        .parse()
        .ok()
}

/// Prints the endpoint in Chromium's "listening" line when it comes, whichever stream it is on.
fn announce_banner(sinks: [Sink; 2]) -> [Sink; 2] {
    let announced = Arc::new(AtomicBool::new(false));
    sinks.map(|mut sink| -> Sink {
        let announced = announced.clone();
        let mut lines = Lines::default();
        Box::new(move |data| {
            if !announced.load(Ordering::Relaxed) {
                lines.feed(data, |line| {
                    if let Some(url) = debug_banner(line)
                        && !announced.swap(true, Ordering::Relaxed)
                    {
                        let _ = writeln!(std::io::stdout(), "  {url}");
                    }
                });
            }
            sink(data)
        })
    })
}

/// The endpoint in Chromium's "listening" line, if `line` is one.
fn debug_banner(line: &[u8]) -> Option<&str> {
    std::str::from_utf8(line).ok()?.trim_end().strip_prefix("DevTools listening on ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chromium_versions() {
        assert_eq!(chromium_major("Chromium 90.0.4430.212 built on Debian 10.9, running on Debian 10.13"), Some(90));
        assert_eq!(chromium_major("Google Chrome 131.0.6778.85 "), Some(131));
        assert_eq!(chromium_major("Brave Browser 131.1.73.89"), Some(131));
        assert_eq!(chromium_major("nonsense 1.2"), None);
    }

    #[test]
    fn debugging_ports() {
        let args = "/usr/lib/chromium/chromium\n--user-data-dir=/p\n--remote-debugging-port=9222\n--headless\n";
        assert_eq!(debugging_port(args), Some(9222));
        let rewritten = "/usr/lib/chromium/chromium --user-data-dir=/p --headless --remote-debugging-port=19450 x\n";
        assert_eq!(debugging_port(rewritten), Some(19450));
        assert_eq!(debugging_port("chromium\n--remote-debugging-port=0\n"), None);
        assert_eq!(debugging_port("chromium\n--remote-debugging-pipe\n"), None);
        assert_eq!(debugging_port(""), None);
    }
}
