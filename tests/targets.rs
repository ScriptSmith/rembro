//! Sessions with targets that rembro reaches through other programs.
#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use common::{Sandbox, Session, free_port, get, http_server, wait};

/// Runs rembro with the sandbox's `bin` directory first in PATH.
fn rembro(sandbox: &Sandbox, args: &[&str]) -> Session {
    let path = format!("{}:{}", sandbox.path("bin").display(), std::env::var("PATH").unwrap());
    sandbox.rembro_with(args, |cmd| {
        cmd.env("PATH", path);
    })
}

/// An SSH server that runs as this user, with its own keys, and directories in the sandbox.
struct Sshd(Child);

impl Sshd {
    /// Starts the server and puts an `ssh` in the sandbox's `bin` that uses only `config`, in which
    /// PORT stands for the server's port. None if this machine has no sshd, or lacks the directory
    /// that sshd needs when root runs it, which some systems make only with the service.
    fn start(sandbox: &Sandbox, config: &str) -> Option<Sshd> {
        let sshd = ["/usr/sbin/sshd", "/usr/bin/sshd"].into_iter().find(|p| Path::new(p).exists())?;
        let (dir, port) = (sandbox.path("ssh"), free_port());
        fs::create_dir_all(sandbox.path("bin")).unwrap();
        fs::create_dir(&dir).unwrap();
        for key in ["id", "host"] {
            let mut keygen = Command::new("ssh-keygen");
            keygen.args(["-q", "-t", "ed25519", "-N", "", "-f"]).arg(dir.join(key));
            assert!(keygen.status().unwrap().success());
        }
        let d = dir.display();
        let env = [
            ("HOME", "home"),
            ("XDG_CACHE_HOME", "cache"),
            ("XDG_RUNTIME_DIR", "run"),
            ("TMPDIR", "tmp"),
            ("REMBRO_TEST_TMP", "tmp"),
        ]
        .map(|(name, dir)| format!("{name}={}", sandbox.path(dir).display()));
        let server = format!(
            "HostKey {d}/host\nAuthorizedKeysFile {d}/id.pub\nStrictModes no\nPidFile none\nUsePAM no\n\
             PasswordAuthentication no\nKbdInteractiveAuthentication no\nPermitUserRC no\nSetEnv {}\n",
            env.join(" ")
        );
        fs::write(dir.join("sshd_config"), server).unwrap();
        let client = format!(
            "{}\nHost *\nHostName 127.0.0.1\nPort {port}\nIdentityFile {d}/id\nIdentitiesOnly yes\n\
             UserKnownHostsFile {d}/known_hosts\nStrictHostKeyChecking accept-new\nLogLevel ERROR\n",
            config.replace("PORT", &port.to_string())
        );
        fs::write(dir.join("config"), client).unwrap();
        let ssh = common::which("ssh");
        sandbox.script("bin/ssh", &format!("#!/bin/sh\nexec {ssh} -F {d}/config \"$@\"\n"));
        let mut cmd = Command::new(sshd);
        cmd.args(["-D", "-e", "-o", &format!("ListenAddress=127.0.0.1:{port}"), "-f"]).arg(dir.join("sshd_config"));
        let log = fs::File::create(dir.join("sshd.log")).unwrap();
        let mut server = Sshd(cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(log).spawn().unwrap());
        let listens = wait("sshd to listen", || {
            if let Some(status) = server.0.try_wait().unwrap() {
                let log = fs::read_to_string(dir.join("sshd.log")).unwrap();
                assert!(log.contains("Missing privilege separation directory"), "sshd stopped ({status}): {log}");
                return Some(false);
            }
            TcpStream::connect((Ipv4Addr::LOCALHOST, port)).ok().map(|_| true)
        });
        listens.then_some(server)
    }
}

impl Drop for Sshd {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

#[test]
fn ssh_hosts_with_a_command_and_forwards() {
    let sandbox = Sandbox::new();
    let taken = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let (taken, free) = (taken.local_addr().unwrap().port(), free_port());
    let config = format!(
        "Host tmux jump\nRemoteCommand echo attached\nRequestTTY yes\nHost forwards jump\nExitOnForwardFailure yes\n\
         LocalForward {taken} 127.0.0.1:1\nDynamicForward {free}\n"
    );
    let Some(_sshd) = Sshd::start(&sandbox, &config) else {
        eprintln!("skipped, since sshd is missing or can't run here");
        return;
    };
    let server = http_server(0, Duration::ZERO, "hello over ssh");
    let url = format!("http://localhost:{}", server.port());
    for target in ["ssh:tmux", "ssh:forwards", "ssh:jump,ssh:tmux", "ssh:jump,ssh:forwards"] {
        let session = rembro(&sandbox, &[target, &url]);
        let response = get(session.connect("localhost", server.port()).unwrap(), "localhost", "/");
        assert!(response.ends_with("hello over ssh"), "{target}: {response}");
        assert!(TcpStream::connect((Ipv4Addr::LOCALHOST, free)).is_err(), "{target} set up the config's forwards");
        assert_eq!(session.stderr.text(), "", "{target}");
        drop(session);
        fs::remove_dir_all(sandbox.path("browser")).unwrap();
        fs::create_dir(sandbox.path("browser")).unwrap();
    }
}

#[test]
fn a_deployment_in_another_cluster() {
    let sandbox = Sandbox::new();
    fs::create_dir(sandbox.path("bin")).unwrap();
    let log = sandbox.path("kubectl.log");
    // The command to run is on several lines, so the first has all of kubectl's own arguments.
    let kubectl = format!(
        "#!/bin/sh\necho \"$$ $*\" | head -n 1 >>{0}\n\
         if [ \"$(wc -l <{0})\" = 2 ]; then echo 'error: no pod' >&2; exit 1; fi\n\
         while [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
        log.display()
    );
    sandbox.script("bin/kubectl", &kubectl);
    let runs = || -> Vec<(String, String)> {
        let log = fs::read_to_string(&log).unwrap_or_default();
        log.lines()
            .map(|l| {
                let (pid, args) = l.split_once(' ').unwrap();
                (pid.to_string(), args.split(" sh -c ").next().unwrap().to_string())
            })
            .collect()
    };
    let server = http_server(0, Duration::ZERO, "hello from the pod");
    let url = format!("http://localhost:{}", server.port());
    let target = "k8s:@arn:aws:eks:us-east-1:123:cluster/prod//shop/deploy/api/app";
    let session = rembro(&sandbox, &["--profile", "work", target, &url]);
    let profile = session.launch(1).into_iter().find(|a| a.starts_with("--user-data-dir=")).unwrap();
    assert!(profile.contains("/k8s-shop_deployment_api_app@arn-aws-eks-us-east-1-123-cluster-prod-"), "{profile}");
    let args = "--context arn:aws:eks:us-east-1:123:cluster/prod exec -i -n shop deploy/api -c app --";
    assert_eq!(runs().iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), [args]);

    // A rollout ends the pod, and kubectl picks one of the deployment's new pods once there is one.
    assert!(Command::new("kill").args(["-s", "KILL", &runs()[0].0]).status().unwrap().success());
    session.stderr.wait_for("reconnected to k8s:");
    assert_eq!(runs().iter().map(|r| r.1.as_str()).collect::<Vec<_>>(), [args; 3]);
    let response = get(session.connect("localhost", server.port()).unwrap(), "localhost", "/");
    assert!(response.ends_with("hello from the pod"), "{response}");
}

/// The command that reaches the target writes to the same stderr as rembro does. Some programs say
/// certain things only when that is a terminal, as ssh does when it waits for a security key.
#[test]
fn a_container_command_has_rembros_stderr() {
    let sandbox = Sandbox::new();
    fs::create_dir(sandbox.path("bin")).unwrap();
    let stderrs = sandbox.path("stderrs");
    let docker =
        format!("#!/bin/sh\nreadlink /proc/$PPID/fd/2 /proc/$$/fd/2 >{}\nshift 3\nexec \"$@\"\n", stderrs.display());
    sandbox.script("bin/docker", &docker);
    rembro(&sandbox, &["docker:web", "http://localhost:1"]).launch(1);
    let stderrs = fs::read_to_string(&stderrs).unwrap();
    let (rembros, dockers) = stderrs.trim_end().split_once('\n').unwrap();
    assert_eq!(rembros, dockers);
}

/// Runs rembro on a target that a stand-in `program` reaches: it runs `script`, in which `$1` is
/// the container's name. Returns what rembro and the program said.
fn failure(target: &str, program: &str, script: &str) -> String {
    let sandbox = Sandbox::new();
    fs::create_dir(sandbox.path("bin")).unwrap();
    sandbox.script(&format!("bin/{program}"), &format!("#!/bin/sh\nshift 2\n{script}\n"));
    // Runs its last argument here, as ssh does on the host.
    sandbox.script("bin/ssh", "#!/bin/sh\nfor line; do :; done\nexec sh -c \"$line\"\n");
    let mut session = rembro(&sandbox, &[target, "http://localhost:1"]);
    assert_eq!(session.exit().code(), Some(1), "{target}");
    wait("rembro's message", || session.stderr.text().contains("rembro: ").then_some(()));
    session.stderr.text()
}

#[test]
fn a_container_without_a_shell() {
    const RUNC: &str =
        r#"exec failed: unable to start container process: exec: "sh": executable file not found in $PATH"#;
    let no_sh = "rembro: the target has no sh";
    // Docker writes its message to stdout, and the others to stderr.
    let said = failure("docker:web", "docker", &format!("echo '{RUNC}'; exit 127"));
    assert!(said.contains(no_sh), "{said}");
    assert!(
        said.contains(r#"on the same network: "exec:docker run --rm -i --network container:web debian:13""#),
        "{said}"
    );
    let crun = "Error: crun: executable file `sh` not found in $PATH: No such file or directory";
    let said = failure("podman:web", "podman", &format!("echo '{crun}' >&2; exit 127"));
    // rembro runs the others once more to read their message, which must not come twice.
    assert!(said.starts_with(crun) && said.matches(crun).count() == 1 && said.contains(no_sh), "{said}");
    assert!(said.contains(r#""exec:podman run --rm -i --network container:web debian:13""#), "{said}");
    let nerdctl = r#"level=fatal msg="exec failed: exec: \"sh\": executable file not found in $PATH""#;
    let said = failure("nerdctl:web", "nerdctl", &format!("printf '%s\\n' '{nerdctl}' >&2; exit 1"));
    assert!(said.starts_with(nerdctl) && said.contains(no_sh), "{said}");
    assert!(said.contains(r#""exec:nerdctl run --rm -i --network container:web debian:13""#), "{said}");
    let chain = r#"if [ "$1" = outer ]; then shift; exec "$@"; fi; "#;
    let said = failure("docker:outer,docker:web", "docker", &format!("{chain}echo '{RUNC}'; exit 127"));
    let instead = r#""docker:outer,exec:docker run --rm -i --network container:web debian:13""#;
    assert!(said.contains(no_sh) && said.contains(instead), "{said}");
    let said = failure("k8s:web", "kubectl", &format!("echo 'error: {RUNC}' >&2; exit 1"));
    assert!(said.contains(no_sh) && !said.contains("exec:docker"), "{said}");
}

#[test]
fn a_container_that_fails_in_another_way() {
    let cwd = r#"exec failed: chdir to cwd ("/gone") set in config.json failed: no such file or directory"#;
    let said = failure("docker:web", "docker", &format!("echo '{cwd}'; exit 127"));
    assert!(said.contains(&format!("(exit status: 127): {cwd}")), "{said}");
    assert!(!said.contains("no sh"), "{said}");
    let said = failure("docker:web", "docker", "echo 'No such container: web' >&2; exit 1");
    assert_eq!(said, "No such container: web\nrembro: could not start the agent in the target (exit status: 1)\n");
    let said = failure("docker:web", "docker", "exit 126");
    assert!(said.contains("may have no sh"), "{said}");

    // ssh might ask for a password again, so nothing runs a second time to find out.
    let once = "if [ -e \"$HOME/ran\" ]; then echo again >&2; fi; touch \"$HOME/ran\"; ";
    let no_sh = "echo 'error: exec: \"sh\": executable file not found in $PATH' >&2; ";
    for (target, program, status) in [("ssh:box,k8s:web", "kubectl", 1), ("ssh:box,podman:web", "podman", 127)] {
        let said = failure(target, program, &format!("{once}{no_sh}exit {status}"));
        assert!(said.contains("executable file not found") && !said.contains("again"), "{said}");
        assert_eq!(said.contains("may have no sh"), status == 127, "{said}");
    }
}
