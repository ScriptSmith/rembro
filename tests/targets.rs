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
    /// PORT stands for the server's port. None if this machine has no sshd.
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
        let env: Vec<String> =
            [("HOME", "home"), ("XDG_CACHE_HOME", "cache"), ("XDG_RUNTIME_DIR", "run"), ("TMPDIR", "tmp")]
                .map(|(name, dir)| format!("{name}={}", sandbox.path(dir).display()))
                .into();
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
        wait("sshd to listen", || {
            if let Some(status) = server.0.try_wait().unwrap() {
                panic!("sshd stopped ({status}): {}", fs::read_to_string(dir.join("sshd.log")).unwrap());
            }
            TcpStream::connect((Ipv4Addr::LOCALHOST, port)).ok()
        });
        Some(server)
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
        eprintln!("skipped, since this machine has no sshd");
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
        "#!/bin/sh\necho \"$$ $*\" | head -n 1 >>{}\nwhile [ \"$1\" != -- ]; do shift; done\nshift\nexec \"$@\"\n",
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

    // A rollout ends the pod, and kubectl picks one of the deployment's new pods.
    assert!(Command::new("kill").args(["-s", "KILL", &runs()[0].0]).status().unwrap().success());
    session.stderr.wait_for("reconnected to k8s:");
    assert_eq!(runs().last().unwrap().1, args);
    let response = get(session.connect("localhost", server.port()).unwrap(), "localhost", "/");
    assert!(response.ends_with("hello from the pod"), "{response}");
}
