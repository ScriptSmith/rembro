//! Starting the agent in a target, uploading it first when the target lacks this build.

use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use crate::target::Target;
use crate::{sys, util};

pub const LOCAL_NEEDS_LINUX: &str =
    "the local target works only on Linux, since rembro's agent runs on Linux; use a container or VM";

pub struct AgentBin {
    bytes: Vec<u8>,
    hash: String,
    machine: Option<u16>,
    dynamic: bool,
    /// Given with --agent, so never swapped for a build for another architecture.
    explicit: bool,
}

impl AgentBin {
    /// The binary to run as the agent: `path`, or this executable. On macOS and Windows it
    /// is the Linux build for this machine's architecture, which its containers and VMs
    /// usually share.
    pub fn load(path: Option<&Path>, verbose: bool) -> Result<AgentBin, String> {
        match path {
            Some(p) => AgentBin::read(p, true),
            None if cfg!(target_os = "linux") => {
                let exe = std::env::current_exe().map_err(|e| format!("cannot find this executable: {e}"))?;
                AgentBin::read(&exe, false)
            }
            None => AgentBin::for_arch(std::env::consts::ARCH, verbose),
        }
    }

    fn read(path: &Path, explicit: bool) -> Result<AgentBin, String> {
        let bytes = fs::read(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let hash = format!("{:016x}", util::fnv64(&bytes));
        let (machine, dynamic) = elf_info(&bytes);
        Ok(AgentBin { bytes, hash, machine, dynamic, explicit })
    }

    /// The Linux build for an architecture: beside this executable, cached, or downloaded.
    fn for_arch(arch: &str, verbose: bool) -> Result<AgentBin, String> {
        let path = crate::fetch::tool("rembro", arch, verbose)?;
        let bin = AgentBin::read(&path, false)?;
        if bin.machine != machine_for(arch) {
            return Err(format!("{} is not built for {arch}", path.display()));
        }
        Ok(bin)
    }
}

/// The ELF machine type, and whether the binary needs a dynamic loader.
fn elf_info(b: &[u8]) -> (Option<u16>, bool) {
    if b.len() < 64 || &b[..4] != b"\x7fELF" || b[5] != 1 {
        return (None, false);
    }
    let u16_at = |o: usize| u16::from_le_bytes([b[o], b[o + 1]]);
    let machine = u16_at(18);
    let dynamic = match b[4] {
        2 => {
            let u64_at = |o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap()) as usize;
            let (phoff, phentsize, phnum) = (u64_at(32), u16_at(54) as usize, u16_at(56) as usize);
            (0..phnum).any(|i| {
                let o = phoff + i * phentsize;
                o + 4 <= b.len() && u32::from_le_bytes(b[o..o + 4].try_into().unwrap()) == 3
            })
        }
        _ => false,
    };
    (Some(machine), dynamic)
}

/// The ELF machine type for a `uname -m` name.
fn machine_for(uname: &str) -> Option<u16> {
    Some(match uname {
        "x86_64" | "amd64" => 62,
        "aarch64" | "arm64" => 183,
        "i386" | "i486" | "i586" | "i686" => 3,
        "riscv64" => 243,
        "ppc64le" => 21,
        "s390x" => 22,
        u if u.starts_with("arm") => 40,
        _ => return None,
    })
}

/// A POSIX sh script that runs a cached agent, or receives one on stdin first. It uses only
/// directories that are this user's own, since other users can make theirs in /tmp and /dev/shm
/// first, or a link to one. `ls` tells what a directory is and whose it is in one look, because
/// whoever made it could swap it between two. Nobody else can replace it once it is this user's.
/// The first directory can be a link, if this user or root made it. Where XDG_CACHE_HOME is /tmp,
/// anyone can make one there.
fn script(hash: &str, size: usize) -> String {
    format!(
        r#"h={hash}; n={size}; u=$(id -u); why=
c=${{XDG_CACHE_HOME:-${{HOME:-/nonexistent}}/.cache}}/rembro
skip() {{ [ -z "$why" ] || why="$why; "; why=$why$1; return 1; }}
fail() {{ printf 'rembro-error %s\n' "$(printf %s "$1${{why:+ ($why)}}" | tr '\n' ' ')"; exit 1; }}
own() {{
  set -- "$1" $(ls -ldn "$1" 2>/dev/null)
  case $2,$4 in l*,"$u"|l*,0) [ "$1" != "$c" ] || set -- "$1" $(ls -ldnL "$1" 2>/dev/null);; esac
  case $2,$4 in d*,"$u") ;; l*) skip "$1 is a link";; *) skip "$1 belongs to user ${{4:-?}}";; esac
}}
make() {{
  e=$(mkdir -p "$1" 2>&1) || {{
    case $e in *"$1"*) ;; *) e="$1 cannot be created${{e:+: $e}}";; esac
    skip "$e"; return
  }}
  own "$1" || return
  e=$(chmod 700 "$1" 2>&1) || skip "${{e:-$1 cannot be changed}}"
}}
set -- "$c" "${{TMPDIR:-/tmp}}/rembro-$u" "/dev/shm/rembro-$u"
for d do
  f=$d/agent-$h
  if own "$d" && [ -f "$f" ] && [ "$(wc -c <"$f")" -eq "$n" ] && "$f" agent --check 2>/dev/null; then
    echo rembro-ok; exec "$f" agent
  fi
done
t=; why=
for d do
  make "$d" || continue
  if e=$({{ : >"$d/.agent-$h.$$"; }} 2>&1); then t=$d/.agent-$h.$$; break; fi
  skip "${{e:-$d cannot be written to}}"
done
[ -n "$t" ] || fail "no directory in the target can take the agent"
echo "rembro-need $(uname -m)"
head -c "$n" >"$t"
if [ "$(wc -c <"$t")" -ne "$n" ]; then rm -f "$t"; fail "the upload to $d was cut short"; fi
why=
for d do
  f=$d/agent-$h
  make "$d" || continue
  if e=$({{ cp "$t" "$f.$$" && chmod 700 "$f.$$" && mv -f "$f.$$" "$f"; }} 2>&1); then
    if e=$("$f" agent --check 2>&1); then
      rm -f "$t"
      for o in "$d"/agent-????????????????; do [ "$o" = "$f" ] || rm -f "$o"; done
      echo rembro-ok; exec "$f" agent
    fi
    rm -f "$f"
    skip "${{e:-$f exits with an error}}"
  else
    rm -f "$f.$$"
    skip "${{e:-$d cannot take the agent}}"
  fi
done
rm -f "$t"
fail "the agent does not run in the target"
"#
    )
}

/// A started agent's process and pipes, past the handshake.
pub struct Started {
    pub child: Child,
    pub stdin: ChildStdin,
    pub stdout: BufReader<ChildStdout>,
}

/// The agent for the `local` target: this executable, which on Linux is its own agent.
#[cfg(target_os = "linux")]
fn local_agent() -> Result<(std::process::Command, String), String> {
    let exe = std::env::current_exe().map_err(|e| format!("cannot find this executable: {e}"))?;
    let hash = crate::agent::self_hash().map_err(|e| format!("cannot read this executable: {e}"))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(["agent", "--local"]);
    // Ctrl-C then reaches only rembro, which ends the session. The commands that reach other
    // targets stay in rembro's group, since they may ask for a password on the terminal.
    sys::own_group(&mut cmd);
    Ok((cmd, hash))
}

#[cfg(not(target_os = "linux"))]
fn local_agent() -> Result<(std::process::Command, String), String> {
    Err(LOCAL_NEEDS_LINUX.into())
}

/// Set once an agent has started. The target has a sh then, so a reconnect that fails has another
/// cause.
static STARTED: AtomicBool = AtomicBool::new(false);

/// Whether this is what runc or crun says about a missing sh, as Docker, Podman, nerdctl and
/// kubectl pass it on. Their exit statuses don't tell: Docker's 127 can also mean that the working
/// directory is gone, and kubectl and nerdctl exit with 1 for any fault of their own.
fn says_no_sh(text: &str) -> bool {
    let text: String = text.chars().filter(|c| !r#"\"'`"#.contains(*c)).collect();
    ["exec: sh: executable file not found", "executable file sh not found"].iter().any(|s| text.contains(s))
}

/// What the command that reaches the target writes when it runs a script that does nothing.
fn dry_run(target: &Target) -> Option<String> {
    let (mut from, to) = io::pipe().ok()?;
    let mut cmd = target.command(&["sh", "-c", ":"].map(String::from));
    sys::unblock_signals(&mut cmd);
    let mut child = cmd.stdin(Stdio::null()).stdout(to.try_clone().ok()?).stderr(to).spawn().ok()?;
    // It holds the pipe's other end open.
    drop(cmd);
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut said = Vec::new();
        let _ = from.read_to_end(&mut said);
        let _ = tx.send(String::from_utf8_lossy(&said).into_owned());
    });
    let said = rx.recv_timeout(Duration::from_secs(10)).ok();
    let _ = child.kill();
    let _ = child.wait();
    said
}

/// Why the command that reaches the target ended before it ran the script. Docker says that on
/// stdout, which rembro reads. The others say it on stderr, which rembro leaves to the terminal,
/// since ssh asks for the touch of a security key only when stderr is one.
fn why_not_started(target: &Target, failed: String, code: Option<i32>, stdout: &str) -> String {
    let look = stdout.is_empty()
        && matches!(code, Some(1 | 126 | 127))
        && target.can_run_again()
        && !STARTED.load(Ordering::SeqCst);
    if says_no_sh(stdout) || look && dry_run(target).is_some_and(|said| says_no_sh(&said)) {
        let msg = "the target has no sh, which rembro needs to start its agent";
        let Some(beside) = target.beside().map(|t| t.to_string()) else { return msg.into() };
        let quoted =
            if beside.contains(['"', '$', '`', '\\', '!']) { util::sh_quote(&beside) } else { format!("\"{beside}\"") };
        return format!(
            "{msg}. Unless you need programs from that container, this target is on the same network: {quoted}"
        );
    }
    match code {
        _ if !stdout.is_empty() => format!("{failed}: {stdout}"),
        Some(126 | 127) => format!("{failed}. It may have no sh, or a program that reaches it may be missing"),
        _ => failed,
    }
}

pub fn start(target: &Target, bin: &AgentBin, verbose: bool) -> Result<Started, String> {
    let (mut cmd, expect) = if *target == Target::Local {
        local_agent()?
    } else {
        let argv = ["sh".to_string(), "-c".to_string(), script(&bin.hash, bin.bytes.len())];
        (target.command(&argv), bin.hash.clone())
    };
    if verbose {
        eprintln!("rembro: running {:?}", cmd.get_program());
    }
    sys::unblock_signals(&mut cmd);
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", cmd.get_program().to_string_lossy()))?;
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut uploaded = false;
    // Whether the script runs, and the last thing that something else wrote to stdout.
    let (mut running, mut said) = (false, String::new());
    let mut line = String::new();
    let fail = |child: &mut Child, msg: String| -> String {
        let _ = child.kill();
        let _ = child.wait();
        msg
    };
    loop {
        line.clear();
        match stdout.read_line(&mut line) {
            Ok(0) | Err(_) => {
                let status = child.wait();
                let code = status.as_ref().ok().and_then(ExitStatus::code);
                let status = status.map(|s| s.to_string()).unwrap_or_default();
                let failed = format!("could not start the agent in the target ({status})");
                return Err(if running { failed } else { why_not_started(target, failed, code, &said) });
            }
            Ok(_) => {}
        }
        let l = line.trim_end();
        if l.starts_with("rembro-") {
            running = true;
        } else {
            said = l.to_string();
        }
        if let Some(arch) = l.strip_prefix("rembro-need ") {
            if let (Some(want), Some(have)) = (machine_for(arch), bin.machine)
                && want != have
            {
                if bin.explicit {
                    return Err(fail(
                        &mut child,
                        format!("the target is {arch}, but --agent is built for another architecture"),
                    ));
                }
                fail(&mut child, String::new());
                let other = AgentBin::for_arch(arch, verbose).map_err(|e| {
                    format!("the target is {arch}, so it needs an agent built for {arch}: {e}. Pass one with --agent")
                })?;
                if verbose {
                    eprintln!("rembro: the target is {arch}; using the {arch} agent");
                }
                return start(target, &other, verbose);
            }
            if verbose {
                eprintln!("rembro: uploading the agent ({} KiB)", bin.bytes.len() / 1024);
            }
            stdin
                .write_all(&bin.bytes)
                .and_then(|_| stdin.flush())
                .map_err(|e| fail(&mut child, format!("uploading the agent failed: {e}")))?;
            uploaded = true;
        } else if let Some(msg) = l.strip_prefix("rembro-error ") {
            let mut msg = msg.to_string();
            if uploaded && bin.dynamic {
                msg.push_str(
                    "; this rembro is dynamically linked, so it may need a newer C library than the target has. \
                     A static build (x86_64-unknown-linux-musl) runs anywhere; pass it with --agent",
                );
            }
            return Err(fail(&mut child, msg));
        } else if let Some(hash) = l.strip_prefix("rembro-agent ") {
            if hash != expect {
                return Err(fail(&mut child, format!("the agent in the target is a different build ({hash})")));
            }
            STARTED.store(true, Ordering::SeqCst);
            return Ok(Started { child, stdin, stdout });
        } else if l != "rembro-ok" && verbose {
            eprintln!("rembro: target says: {l}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn machines() {
        assert_eq!(machine_for("x86_64"), Some(62));
        assert_eq!(machine_for("armv7l"), Some(40));
        assert_eq!(machine_for("mips"), None);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn this_binary() {
        let bytes = fs::read(std::env::current_exe().unwrap()).unwrap();
        let (machine, _) = elf_info(&bytes);
        assert_eq!(machine, machine_for(std::env::consts::ARCH));
    }
}
