//! Where the browser's network lives, and how to run a command there.

use std::fmt;
use std::process::Command;

use crate::util::{fnv64, sh_quote, slug, split_words};

pub const FORMS: &str = "local, ssh:[USER@]HOST[:PORT], docker:CONTAINER, podman:CONTAINER, nerdctl:CONTAINER, \
apple-container:CONTAINER, sbx:SANDBOX, k8s:[@CONTEXT/][NAMESPACE/][KIND/]NAME[/CONTAINER], incus:INSTANCE, \
lxc:INSTANCE, wsl:DISTRO, exec:COMMAND, or several of these joined with commas, such as ssh:bastion,ssh:box,docker:web";

const SCHEMES: &str = "ssh docker podman nerdctl apple-container sbx k8s kube kubectl incus lxc wsl exec";

/// The kinds that kubectl exec picks a pod from, each with its other names, and their API groups.
const KINDS: [(&str, &str); 8] = [
    ("pod pods po", ""),
    ("deployment deployments deploy", "apps"),
    ("statefulset statefulsets sts", "apps"),
    ("daemonset daemonsets ds", "apps"),
    ("replicaset replicasets rs", "apps"),
    ("replicationcontroller replicationcontrollers rc", ""),
    ("job jobs", "batch"),
    ("service services svc", ""),
];

#[derive(Debug, Clone, PartialEq)]
pub enum Target {
    Local,
    Ssh { dest: String, port: Option<u16> },
    Container { engine: &'static str, name: String },
    AppleContainer { name: String },
    Sbx { name: String },
    K8s(K8s),
    Incus { cli: &'static str, name: String },
    Wsl { distro: String },
    Exec { argv: Vec<String> },
    Chain(Vec<Target>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct K8s {
    context: Option<String>,
    namespace: Option<String>,
    kind: Option<String>,
    name: String,
    container: Option<String>,
}

impl K8s {
    /// Parses what follows `k8s:`. A context may have slashes in it, as the ARNs of EKS clusters
    /// do, and then ends with two, which nothing after it can have.
    fn parse(s: &str) -> Option<K8s> {
        let (context, object) = match s.strip_prefix('@') {
            Some(s) => s.rsplit_once("//").or_else(|| s.split_once('/')).map(|(context, o)| (Some(context), o))?,
            None => (None, s),
        };
        let parts: Vec<&str> = object.split('/').collect();
        let (namespace, kind, name, container) = match parts[..] {
            [name] => (None, None, name, None),
            [ns, kind, name] if kind_name(kind).is_some() => (Some(ns), Some(kind), name, None),
            [ns, kind, name, c] if kind_name(kind).is_some() => (Some(ns), Some(kind), name, Some(c)),
            [kind, name] if kind_name(kind).is_some() => (None, Some(kind), name, None),
            [kind, name, c] if kind_name(kind).is_some() => (None, Some(kind), name, Some(c)),
            [ns, name] => (Some(ns), None, name, None),
            [ns, name, c] => (Some(ns), None, name, Some(c)),
            _ => return None,
        };
        if context == Some("") || parts.contains(&"") {
            return None;
        }
        let owned = |s: Option<&str>| s.map(String::from);
        Some(K8s {
            context: owned(context),
            namespace: owned(namespace),
            kind: owned(kind),
            name: name.into(),
            container: owned(container),
        })
    }

    /// Names in Kubernetes have no `_` or `@`, so no two `k8s:` targets with a kind or a context get
    /// the same slug. A chain can share one with such a target, since `_` joins its slugs too. A pod
    /// without a context has the slug that it had before there were kinds.
    fn slug(&self) -> String {
        let kind = self.kind.as_deref().and_then(kind_name).unwrap_or("pod");
        let (kind, separator) = if kind == "pod" && self.context.is_none() { (None, "-") } else { (Some(kind), "_") };
        let parts = [self.namespace.as_deref(), kind, Some(&self.name), self.container.as_deref()];
        let object = slug(&format!("k8s-{}", parts.into_iter().flatten().collect::<Vec<_>>().join(separator)));
        match &self.context {
            None => object,
            Some(context) if slug(context) == *context => format!("{object}@{context}"),
            Some(context) => format!("{object}@{}-{:08x}", slug(context), fnv64(context.as_bytes()) as u32),
        }
    }

    fn command_line(&self, argv: &[String]) -> Vec<String> {
        let mut line = vec!["kubectl".to_string()];
        if let Some(context) = &self.context {
            line.extend(["--context".into(), context.clone()]);
        }
        line.extend(["exec".into(), "-i".into()]);
        if let Some(ns) = &self.namespace {
            line.extend(["-n".into(), ns.clone()]);
        }
        line.push(match &self.kind {
            Some(kind) => format!("{kind}/{}", self.name),
            None => self.name.clone(),
        });
        if let Some(c) = &self.container {
            line.extend(["-c".into(), c.clone()]);
        }
        line.push("--".into());
        line.extend(argv.iter().cloned());
        line
    }
}

/// The full name of a kind in `KINDS`. kubectl also takes them capitalized, as in a manifest, and
/// with the group, as in deployment.apps, or the version and the group, as in deployment.v1.apps.
fn kind_name(kind: &str) -> Option<&'static str> {
    let (name, qualifier) = kind.split_once('.').map_or((kind, None), |(name, q)| (name, Some(q)));
    let (names, group) = KINDS.iter().find(|(names, _)| names.split(' ').any(|n| n.eq_ignore_ascii_case(name)))?;
    if let Some(qualifier) = qualifier {
        let version = qualifier.strip_suffix(group)?;
        if !version.is_empty() && !version.strip_suffix('.').is_some_and(|v| v.starts_with('v') && !v.contains('.')) {
            return None;
        }
    }
    names.split(' ').next()
}

impl Target {
    pub fn parse(s: &str) -> Result<Target, String> {
        let hops = split_hops(s);
        if hops.len() == 1 {
            return Target::parse_hop(s);
        }
        let hops = hops.into_iter().map(Target::parse_hop).collect::<Result<Vec<_>, _>>()?;
        if hops.contains(&Target::Local) {
            return Err(format!("local can't be one of the targets in {s:?}"));
        }
        Ok(Target::Chain(hops))
    }

    fn parse_hop(s: &str) -> Result<Target, String> {
        if s == "local" || s == "localhost" {
            return Ok(Target::Local);
        }
        let Some((scheme, rest)) = s.split_once(':') else {
            return Err(format!("unknown target {s:?}; use {FORMS}"));
        };
        let rest = rest.strip_prefix("//").unwrap_or(rest);
        if scheme != "exec" && rest.contains(',') {
            return Err(format!("unknown target type after a comma in {s:?}; use {FORMS}"));
        }
        let need = |what: &str| -> Result<String, String> {
            if rest.is_empty() { Err(format!("{scheme}: needs {what}")) } else { Ok(rest.to_string()) }
        };
        Ok(match scheme {
            "ssh" => {
                let rest = need("a host")?;
                let rest = rest.trim_end_matches('/');
                match rest.rsplit_once(':') {
                    _ if rest.ends_with(']') => Target::Ssh { dest: rest.replace(['[', ']'], ""), port: None },
                    Some((dest, port)) if !dest.ends_with(']') || dest.contains('[') => {
                        let port = port.parse().map_err(|_| format!("bad ssh port in {s:?}"))?;
                        Target::Ssh { dest: dest.replace(['[', ']'], ""), port: Some(port) }
                    }
                    _ => Target::Ssh { dest: rest.to_string(), port: None },
                }
            }
            "docker" | "podman" | "nerdctl" => {
                let engine = match scheme {
                    "docker" => "docker",
                    "podman" => "podman",
                    _ => "nerdctl",
                };
                Target::Container { engine, name: need("a container name")? }
            }
            "apple-container" => Target::AppleContainer { name: need("a container name")? },
            "sbx" => Target::Sbx { name: need("a sandbox name")? },
            "k8s" | "kube" | "kubectl" => {
                let k8s = K8s::parse(&need("a pod name")?).ok_or_else(|| {
                    format!(
                        "expected k8s:[@CONTEXT/][NAMESPACE/][KIND/]NAME[/CONTAINER], with a KIND such as deploy, \
                         sts or svc, not {s:?}"
                    )
                })?;
                Target::K8s(k8s)
            }
            "incus" => Target::Incus { cli: "incus", name: need("an instance name")? },
            "lxc" => Target::Incus { cli: "lxc", name: need("an instance name")? },
            "wsl" => Target::Wsl { distro: need("a distribution name, as wsl --list shows it")? },
            "exec" => {
                let argv = split_words(rest).map_err(|e| format!("exec: {e}"))?;
                if argv.is_empty() {
                    return Err("exec: needs a command, such as exec:'docker compose exec -T web'".into());
                }
                let program = argv[0].rsplit(['/', '\\']).next().unwrap_or_default();
                if program == "ssh" || program.eq_ignore_ascii_case("ssh.exe") {
                    return Err("exec: can't run ssh, which joins its arguments into one line for the remote shell. \
                                Use ssh:HOST, or a chain such as ssh:HOST,docker:CONTAINER, with ssh options in your \
                                ssh config"
                        .into());
                }
                Target::Exec { argv }
            }
            _ => return Err(format!("unknown target type {scheme:?}; use {FORMS}")),
        })
    }

    /// A name for the target's directory of browser profiles.
    pub fn slug(&self) -> String {
        match self {
            Target::Local => "local".into(),
            Target::Ssh { dest, port } => {
                slug(&format!("ssh-{dest}{}", port.map(|p| format!("-{p}")).unwrap_or_default()))
            }
            Target::Container { engine, name } => slug(&format!("{engine}-{name}")),
            Target::AppleContainer { name } => slug(&format!("apple-container-{name}")),
            Target::Sbx { name } => slug(&format!("sbx-{name}")),
            Target::K8s(k8s) => k8s.slug(),
            Target::Incus { cli, name } => slug(&format!("{cli}-{name}")),
            Target::Wsl { distro } => slug(&format!("wsl-{distro}")),
            Target::Exec { argv } => slug(&format!("exec-{}", argv.join("-"))),
            Target::Chain(hops) => hops.iter().map(Target::slug).collect::<Vec<_>>().join("_"),
        }
    }

    /// Whether to run the target's command again to find out why it failed. That is for containers,
    /// which may have no sh, and not where ssh, or whatever `exec:` runs, may ask for a password or
    /// the touch of a security key once more.
    pub fn can_run_again(&self) -> bool {
        let hops = if let Target::Chain(hops) = self { &hops[..] } else { std::slice::from_ref(self) };
        matches!(hops.last(), Some(Target::Container { .. } | Target::K8s(_)))
            && !hops.iter().any(|hop| matches!(hop, Target::Ssh { .. } | Target::Exec { .. }))
    }

    /// For a container, a target that runs in a new container on its network, which can have the
    /// shell that the container lacks.
    pub fn beside(&self) -> Option<Target> {
        match self {
            Target::Container { engine, name } => {
                let network = format!("container:{name}");
                let argv = [engine, "run", "--rm", "-i", "--network", &network, "debian:13"];
                Some(Target::Exec { argv: argv.map(String::from).into() })
            }
            Target::Chain(hops) => {
                let (last, outer) = hops.split_last()?;
                Some(Target::Chain(outer.iter().cloned().chain([last.beside()?]).collect()))
            }
            _ => None,
        }
    }

    /// A command that runs `argv` in the target with stdin and stdout passed through.
    pub fn command(&self, argv: &[String]) -> Command {
        let line = self.command_line(argv);
        let mut cmd = Command::new(&line[0]);
        cmd.args(&line[1..]);
        cmd
    }

    fn command_line(&self, argv: &[String]) -> Vec<String> {
        let words = |prefix: &[&str]| -> Vec<String> {
            prefix.iter().map(|w| w.to_string()).chain(argv.iter().cloned()).collect()
        };
        match self {
            Target::Local => argv.to_vec(),
            Target::Ssh { dest, port } => ssh_line(&[], dest, *port, argv),
            Target::Container { engine, name } => words(&[engine, "exec", "-i", name]),
            Target::AppleContainer { name } => words(&["container", "exec", "-i", name]),
            Target::Sbx { name } => words(&["sbx", "exec", "-i", name]),
            Target::K8s(k8s) => k8s.command_line(argv),
            Target::Incus { cli, name } => words(&[cli, "exec", "--mode=non-interactive", name, "--"]),
            Target::Wsl { distro } => words(&["wsl.exe", "--distribution", distro, "--exec"]),
            Target::Exec { argv: prefix } => prefix.iter().chain(argv).cloned().collect(),
            Target::Chain(hops) => {
                let mut line = argv.to_vec();
                let mut rest = &hops[..];
                while let Some((last, outer)) = rest.split_last() {
                    let mut first = outer.len();
                    if let Target::Ssh { dest, port } = last {
                        while first > 0 && matches!(outer[first - 1], Target::Ssh { .. }) {
                            first -= 1;
                        }
                        line = ssh_line(&outer[first..], dest, *port, &line);
                    } else {
                        line = last.command_line(&line);
                    }
                    rest = &outer[..first];
                }
                line
            }
        }
    }
}

/// The target as `Target::parse` takes it.
impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Target::Local => write!(f, "local"),
            Target::Ssh { dest, port } => write!(f, "ssh:{}", jump(dest, *port)),
            Target::Container { engine, name } => write!(f, "{engine}:{name}"),
            Target::AppleContainer { name } => write!(f, "apple-container:{name}"),
            Target::Sbx { name } => write!(f, "sbx:{name}"),
            Target::K8s(k8s) => {
                let context = k8s.context.as_ref().map(|c| format!("@{c}//")).unwrap_or_default();
                let parts = [&k8s.namespace, &k8s.kind, &Some(k8s.name.clone()), &k8s.container];
                let object = parts.into_iter().flatten().cloned().collect::<Vec<_>>().join("/");
                write!(f, "k8s:{context}{object}")
            }
            Target::Incus { cli, name } => write!(f, "{cli}:{name}"),
            Target::Wsl { distro } => write!(f, "wsl:{distro}"),
            Target::Exec { argv } => {
                write!(f, "exec:{}", argv.iter().map(|a| sh_quote(a)).collect::<Vec<_>>().join(" "))
            }
            Target::Chain(hops) => {
                write!(f, "{}", hops.iter().map(Target::to_string).collect::<Vec<_>>().join(","))
            }
        }
    }
}

/// Splits a chain of targets at each comma that a target type follows.
fn split_hops(s: &str) -> Vec<&str> {
    let starts_hop = |t: &str| match t.find([':', ',']) {
        Some(i) if t[i..].starts_with(':') => SCHEMES.split(' ').any(|scheme| scheme == &t[..i]),
        i => matches!(&t[..i.unwrap_or(t.len())], "local" | "localhost"),
    };
    let mut hops = Vec::new();
    let mut start = 0;
    for (i, _) in s.match_indices(',') {
        if starts_hop(&s[i + 1..]) {
            hops.push(&s[start..i]);
            start = i + 1;
        }
    }
    hops.push(&s[start..]);
    hops
}

/// The last two are for settings that the user's config may have for the host. With a RemoteCommand
/// there, ssh refuses to run another command, and another ssh may already have the forwards' ports.
const SSH_OPTIONS: &str = "-T -e none -o ServerAliveInterval=15 -o ServerAliveCountMax=4 \
    -o RemoteCommand=none -o ClearAllForwardings=yes";

/// ssh to `dest` through `jumps`, which are ssh targets, running `argv` there.
fn ssh_line(jumps: &[Target], dest: &str, port: Option<u16>, argv: &[String]) -> Vec<String> {
    let mut line = vec!["ssh".to_string()];
    line.extend(SSH_OPTIONS.split(' ').map(String::from));
    let jumps: Vec<String> = jumps
        .iter()
        .filter_map(|t| match t {
            Target::Ssh { dest, port } => Some(jump(dest, *port)),
            _ => None,
        })
        .collect();
    if !jumps.is_empty() {
        line.extend(["-J".into(), jumps.join(",")]);
    }
    if let Some(p) = port {
        line.extend(["-p".into(), p.to_string()]);
    }
    let quoted: Vec<String> = argv.iter().map(|a| sh_quote(a)).collect();
    line.extend(["--".into(), dest.to_string(), quoted.join(" ")]);
    line
}

/// An ssh destination as `ssh -J` takes it, with brackets around an IPv6 address.
fn jump(dest: &str, port: Option<u16>) -> String {
    let (user, host) = match dest.rsplit_once('@') {
        Some((user, host)) => (format!("{user}@"), host),
        None => (String::new(), dest),
    };
    let host = if host.contains(':') { format!("[{host}]") } else { host.to_string() };
    match port {
        Some(p) => format!("{user}{host}:{p}"),
        None => format!("{user}{host}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        assert_eq!(Target::parse("local").unwrap(), Target::Local);
        assert_eq!(Target::parse("ssh:me@box").unwrap(), Target::Ssh { dest: "me@box".into(), port: None });
        assert_eq!(
            Target::parse("ssh://me@box:2222").unwrap(),
            Target::Ssh { dest: "me@box".into(), port: Some(2222) }
        );
        assert_eq!(Target::parse("sbx:qut").unwrap(), Target::Sbx { name: "qut".into() });
        assert_eq!(Target::parse("apple-container:web").unwrap(), Target::AppleContainer { name: "web".into() });
        assert!(Target::parse("container:web").is_err());
        assert_eq!(Target::parse("wsl:Ubuntu-24.04").unwrap(), Target::Wsl { distro: "Ubuntu-24.04".into() });
        assert_eq!(
            Target::parse("exec:docker compose exec -T web").unwrap(),
            Target::Exec { argv: vec!["docker".into(), "compose".into(), "exec".into(), "-T".into(), "web".into()] }
        );
        assert!(Target::parse("qut").is_err());
        assert!(Target::parse("docker:").is_err());
        assert!(Target::parse("wsl:").is_err());
        assert_eq!(Target::parse("ssh:me@[::1]:22").unwrap(), Target::Ssh { dest: "me@::1".into(), port: Some(22) });
        assert_eq!(Target::parse("ssh:[fe80::1]").unwrap(), Target::Ssh { dest: "fe80::1".into(), port: None });
        assert!(Target::parse("exec:ssh box").is_err());
        assert!(Target::parse("exec:/usr/bin/ssh -p 22 box").is_err());
    }

    /// The arguments of kubectl for a k8s target, up to the command to run.
    fn kubectl(target: &str) -> Result<String, String> {
        let line = Target::parse(target)?.command_line(&["sh".to_string()]);
        let line = line.join(" ");
        Ok(line.strip_prefix("kubectl ").unwrap().strip_suffix(" -- sh").unwrap().to_string())
    }

    #[test]
    fn k8s() {
        let args = |target: &str| kubectl(target).unwrap();
        assert_eq!(args("k8s:api"), "exec -i api");
        assert_eq!(args("kube:shop/api"), "exec -i -n shop api");
        assert_eq!(args("k8s:shop/api/app"), "exec -i -n shop api -c app");
        assert_eq!(args("k8s:deploy/api"), "exec -i deploy/api");
        assert_eq!(args("k8s:deploy/api/app"), "exec -i deploy/api -c app");
        assert_eq!(args("k8s:shop/deploy/api"), "exec -i -n shop deploy/api");
        assert_eq!(args("k8s://shop/deploy/api/app"), "exec -i -n shop deploy/api -c app");
        assert_eq!(args("k8s:shop/deployment.apps/api"), "exec -i -n shop deployment.apps/api");
        assert_eq!(args("k8s:shop/StatefulSet/db"), "exec -i -n shop StatefulSet/db");
        for kind in "pod po deployment sts statefulsets ds daemonset rs replicaset rc job jobs svc service \
                     deployment.apps deployments.apps deploy.apps deployment.v1.apps Deployment.v1.apps sts.apps \
                     job.batch jobs.v1.batch pods.v1. svc."
            .split_whitespace()
        {
            assert_eq!(args(&format!("k8s:shop/{kind}/api")), format!("exec -i -n shop {kind}/api"));
        }
        for pod in ["deployment.batch", "deploy.myapps", "deploy.1.apps", "deploy.v1.x.apps", "svc.v1", "api.apps"] {
            assert_eq!(args(&format!("k8s:shop/{pod}/app")), format!("exec -i -n shop {pod} -c app"));
        }
        // Namespaces, pods and deployments that are called what a kind is.
        assert_eq!(args("k8s:deploy"), "exec -i deploy");
        assert_eq!(args("k8s:service/web"), "exec -i service/web");
        assert_eq!(args("k8s:service/pod/web"), "exec -i -n service pod/web");
        assert_eq!(args("k8s:service/deploy/web"), "exec -i -n service deploy/web");
        assert_eq!(args("k8s:service/web/app"), "exec -i service/web -c app");
        assert_eq!(args("k8s:service/pod/web/app"), "exec -i -n service pod/web -c app");
        assert_eq!(args("k8s:pod/deploy"), "exec -i pod/deploy");
        assert_eq!(args("k8s:shop/pod/deploy/app"), "exec -i -n shop pod/deploy -c app");
        assert_eq!(args("k8s:deploy/service"), "exec -i deploy/service");
        assert_eq!(args("k8s:shop/deploy/service/app"), "exec -i -n shop deploy/service -c app");
        assert_eq!(args("k8s:deploy/deploy/deploy/deploy"), "exec -i -n deploy deploy/deploy -c deploy");
        for bad in ["k8s:", "k8s:a/b/c/d", "k8s:deploy/a/b/c", "k8s:a/deploy/b/c/d", "k8s:/a", "k8s:a/", "k8s:a//b"] {
            assert!(kubectl(bad).is_err(), "{bad}");
        }
        for bad in ["k8s:deploy/", "k8s:shop/deploy/", "k8s:deploy/api/", "k8s:/deploy/api"] {
            assert!(kubectl(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn k8s_contexts() {
        let args = |target: &str| kubectl(target).unwrap();
        assert_eq!(args("k8s:@prod/api"), "--context prod exec -i api");
        assert_eq!(args("k8s://@prod/shop/api"), "--context prod exec -i -n shop api");
        assert_eq!(args("k8s:@prod/shop/deploy/api/app"), "--context prod exec -i -n shop deploy/api -c app");
        assert_eq!(args("k8s:@prod/deploy/api"), "--context prod exec -i deploy/api");
        assert_eq!(args("k8s:@prod//deploy/api"), "--context prod exec -i deploy/api");
        assert_eq!(args("k8s:@me@prod/shop/api"), "--context me@prod exec -i -n shop api");
        let eks = "arn:aws:eks:us-east-1:123:cluster/prod";
        assert_eq!(args(&format!("k8s:@{eks}//api")), format!("--context {eks} exec -i api"));
        assert_eq!(args(&format!("k8s:@{eks}//shop/svc/api")), format!("--context {eks} exec -i -n shop svc/api"));
        let openshift = "shop/api-example-com:6443/system:admin";
        assert_eq!(args(&format!("k8s:@{openshift}//shop/api")), format!("--context {openshift} exec -i -n shop api"));
        assert_eq!(args("k8s:@a//b///api"), "--context a//b/ exec -i api");
        for bad in ["k8s:@prod", "k8s:@prod/", "k8s:@prod//", "k8s:@/api", "k8s:@//api", "k8s:@", "k8s:@a//b/"] {
            assert!(kubectl(bad).is_err(), "{bad}");
        }
        let chain = Target::parse(&format!("ssh:box,k8s:@{eks}//shop/api,docker:web")).unwrap();
        let Target::Chain(hops) = chain else { panic!("{chain:?}") };
        assert_eq!(hops.len(), 3);
        assert_eq!(hops[1], Target::parse(&format!("k8s:@{eks}//shop/api")).unwrap());
    }

    #[test]
    fn chains() {
        assert_eq!(
            Target::parse("ssh:bastion,ssh://me@box:2222,sbx:dev,docker:web").unwrap(),
            Target::Chain(vec![
                Target::Ssh { dest: "bastion".into(), port: None },
                Target::Ssh { dest: "me@box".into(), port: Some(2222) },
                Target::Sbx { name: "dev".into() },
                Target::Container { engine: "docker", name: "web".into() },
            ])
        );
        assert_eq!(
            Target::parse("ssh:box,exec:tool --hosts a,b").unwrap(),
            Target::Chain(vec![
                Target::Ssh { dest: "box".into(), port: None },
                Target::Exec { argv: vec!["tool".into(), "--hosts".into(), "a,b".into()] },
            ])
        );
        assert!(Target::parse("local,docker:web").is_err());
        assert!(Target::parse("ssh:box,localhost").is_err());
        assert!(Target::parse("ssh:box,nope:web").is_err());
        assert!(Target::parse("ssh:box,exec:ssh inner").is_err());
    }

    fn line(target: &str) -> Vec<String> {
        let argv = ["sh".to_string(), "-c".into(), "echo 'hi'".into()];
        Target::parse(target).unwrap().command_line(&argv)
    }

    const SSH: [&str; 12] = [
        "ssh",
        "-T",
        "-e",
        "none",
        "-o",
        "ServerAliveInterval=15",
        "-o",
        "ServerAliveCountMax=4",
        "-o",
        "RemoteCommand=none",
        "-o",
        "ClearAllForwardings=yes",
    ];

    #[test]
    fn command_lines() {
        let script = r"sh -c 'echo '\''hi'\'''";
        assert_eq!(line("ssh:box"), [&SSH[..], &["--", "box", script]].concat());
        assert_eq!(line("docker:web"), ["docker", "exec", "-i", "web", "sh", "-c", "echo 'hi'"]);
        let sbx = format!("sbx exec -i dev {script}");
        assert_eq!(
            line("ssh:bastion,ssh:[::1]:2222,ssh:me@box:22,sbx:dev"),
            [&SSH[..], &["-J", "bastion,[::1]:2222", "-p", "22", "--", "me@box", &sbx]].concat()
        );
        assert_eq!(
            line("docker:jump,ssh:a,ssh:b"),
            [&["docker", "exec", "-i", "jump"], &SSH[..], &["-J", "a", "--", "b", script]].concat()
        );
        let inner: Vec<String> = [&SSH[..], &["--", "b", script]].concat().iter().map(|w| sh_quote(w)).collect();
        let docker = format!("docker exec -i x {}", inner.join(" "));
        assert_eq!(line("ssh:a,docker:x,ssh:b"), [&SSH[..], &["--", "a", &docker]].concat());
    }

    #[test]
    fn written_out() {
        for target in [
            "local",
            "ssh:me@box:2222",
            "ssh:me@[::1]:22",
            "ssh:[fe80::1]",
            "docker:web",
            "apple-container:web",
            "sbx:dev",
            "k8s:deploy/api",
            "k8s:shop/pod/deploy/app",
            "k8s:@arn:aws:eks:us-east-1:123:cluster/prod//shop/api",
            "lxc:web",
            "wsl:Ubuntu-24.04",
            "exec:docker compose exec -T 'my web'",
            "ssh:bastion,exec:tool --hosts a,b,podman:web",
        ] {
            assert_eq!(Target::parse(target).unwrap().to_string(), target);
        }
    }

    #[test]
    fn beside() {
        let beside = |target: &str| Target::parse(target).unwrap().beside().map(|t| t.to_string());
        let container = "exec:docker run --rm -i --network container:web debian:13";
        assert_eq!(beside("docker:web").unwrap(), container);
        assert_eq!(beside("ssh:me@box:22,docker:web").unwrap(), format!("ssh:me@box:22,{container}"));
        assert_eq!(beside("docker:web,ssh:box"), None);
        assert_eq!(beside("ssh:box,k8s:web"), None);
    }

    #[test]
    fn slugs() {
        assert_eq!(Target::parse("sbx:qut").unwrap().slug(), "sbx-qut");
        assert_eq!(Target::parse("ssh:me@box:22").unwrap().slug(), "ssh-me@box-22");
        assert_eq!(Target::parse("k8s:shop/api").unwrap().slug(), "k8s-shop-api");
        assert_eq!(Target::parse("apple-container:web").unwrap().slug(), "apple-container-web");
        assert_eq!(Target::parse("ssh:bastion,ssh:box,docker:web").unwrap().slug(), "ssh-bastion_ssh-box_docker-web");
    }

    #[test]
    fn k8s_slugs() {
        let slug = |target: &str| Target::parse(target).unwrap().slug();
        assert_eq!(slug("k8s:api"), "k8s-api");
        assert_eq!(slug("k8s:shop/api/app"), "k8s-shop-api-app");
        // A pod that now needs pod/ in front keeps its profiles.
        assert_eq!(slug("k8s:shop/pod/deploy/app"), "k8s-shop-deploy-app");
        assert_eq!(slug("k8s:service/pod/web"), "k8s-service-web");
        assert_eq!(slug("k8s:shop/deploy/api"), "k8s-shop_deployment_api");
        assert_eq!(slug("k8s:shop/deployments.v1.apps/api"), slug("k8s:shop/deploy/api"));
        assert_eq!(slug("k8s:svc/api/app"), "k8s-service_api_app");
        assert_eq!(slug("k8s:@prod/shop/api"), "k8s-shop_pod_api@prod");
        assert_eq!(slug("k8s:@me@prod/deploy/api"), "k8s-deployment_api@me@prod");
        let eks = slug("k8s:@arn:aws:eks:us-east-1:123:cluster/prod//api");
        assert!(eks.starts_with("k8s-pod_api@arn-aws-eks-us-east-1-123-cluster-prod-"), "{eks}");
        let same_letters =
            ["k8s:@a/b//api", "k8s:@a:b//api", "k8s:@a-b/api", "k8s:@a/b/api", "k8s:@a-b-/api", "k8s:a/b/api"];
        for (i, a) in same_letters.iter().enumerate() {
            for b in &same_letters[..i] {
                assert_ne!(slug(a), slug(b), "{a} {b}");
            }
        }
    }
}
