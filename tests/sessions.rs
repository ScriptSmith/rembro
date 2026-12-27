//! How a session starts in the target, what it leaves there, and how it lives through a lost
//! connection.
#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::PathBuf;

use common::{Sandbox, exists, wait};

/// The agent that a session has put in `dir`.
fn agent_in(dir: PathBuf) -> PathBuf {
    let is_agent = |p: &PathBuf| p.file_name().unwrap().to_string_lossy().starts_with("agent-");
    wait("an agent in the target", || fs::read_dir(&dir).ok()?.flatten().map(|e| e.path()).find(is_agent))
}

/// Runs a first session, and then puts a script in the place of the agent it cached, which
/// writes to the file it returns the path of.
fn plant_agent(sandbox: &Sandbox) -> PathBuf {
    sandbox.rembro(&["exec:env", "http://localhost:1"]).launch(1);
    let agent = agent_in(sandbox.path("cache/rembro"));
    let ran = sandbox.path("ran");
    let mut script = format!("#!/bin/sh\necho \"$@\" >>{}\nexit 1\n", ran.display()).into_bytes();
    script.resize(fs::metadata(&agent).unwrap().len() as usize, b'\n');
    fs::write(&agent, script).unwrap();
    fs::set_permissions(&agent, fs::Permissions::from_mode(0o755)).unwrap();
    ran
}

/// The directory for the agent when the one in the cache can't be used.
fn next_dir(sandbox: &Sandbox) -> PathBuf {
    sandbox.path("tmp").join(format!("rembro-{}", unsafe { libc::getuid() }))
}

#[test]
fn an_agent_in_another_users_directory_does_not_run() {
    let sandbox = Sandbox::new();
    let ran = plant_agent(&sandbox);
    // A target where the cache belongs to someone else, as far as its shell can tell.
    let target = sandbox.script(
        "target",
        &format!(
            "#!/bin/bash\n\
             [() {{ if builtin [ \"$1\" = -O ]; then builtin [ \"$2\" != {} ]; else builtin [ \"$@\"; fi; }}\n\
             eval \"$3\"\n",
            sandbox.path("cache/rembro").display()
        ),
    );
    let session = sandbox.rembro(&[&format!("exec:{target}"), "http://localhost:1"]);
    session.launch(2);
    assert!(!exists(&ran), "the planted agent ran");
    agent_in(next_dir(&sandbox));
}

#[test]
fn an_agent_behind_a_link_does_not_run() {
    let sandbox = Sandbox::new();
    let ran = plant_agent(&sandbox);
    let cache = sandbox.path("cache/rembro");
    fs::rename(&cache, sandbox.path("planted")).unwrap();
    symlink(sandbox.path("planted"), &cache).unwrap();
    let session = sandbox.rembro(&["exec:env", "http://localhost:1"]);
    session.launch(2);
    assert!(!exists(&ran), "the planted agent ran");
    agent_in(next_dir(&sandbox));
}

#[test]
fn the_agent_goes_in_the_next_directory_when_the_first_takes_no_files() {
    let sandbox = Sandbox::new();
    let target = sandbox.script(
        "target",
        "#!/bin/bash\n\
         set -o posix\n\
         chmod() { command chmod \"$@\"; case $2 in */cache/rembro) command chmod 500 \"$2\";; esac; }\n\
         eval \"$3\"\n",
    );
    let session = sandbox.rembro(&[&format!("exec:{target}"), "http://localhost:1"]);
    session.launch(1);
}

/// Puts rembro in a directory of its own that nothing more can be written to, as an install by
/// root leaves it for everyone else, and returns its path.
fn read_only_install(sandbox: &Sandbox) -> PathBuf {
    let dir = sandbox.path("bin");
    fs::create_dir(&dir).unwrap();
    fs::copy(env!("CARGO_BIN_EXE_rembro"), dir.join("rembro")).unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    dir.join("rembro")
}

#[test]
fn the_local_target_leaves_rembros_own_directory_alone() {
    let sandbox = Sandbox::new();
    let rembro = read_only_install(&sandbox);
    let install = rembro.parent().unwrap();
    let session = sandbox.installed(&rembro, &["local", "http://localhost:1"]);
    session.launch(1);
    assert_eq!(fs::read_dir(install).unwrap().count(), 1);
    fs::set_permissions(install, fs::Permissions::from_mode(0o755)).unwrap();
    let open = sandbox.path("cache/rembro/local/bin/rembro-open");
    assert!(sandbox.command(open).arg("http://localhost:1/a").status().unwrap().success());
    session.wait_for_page("http://localhost:1/a");
}

#[test]
fn a_session_goes_on_without_the_commands_that_open_pages() {
    let sandbox = Sandbox::new();
    // Neither the directory for the commands nor the one for the socket can be made.
    fs::create_dir(sandbox.path("cache/rembro")).unwrap();
    for file in ["cache/rembro/local", "cache/rembro/bin", "run/rembro"] {
        fs::write(sandbox.path(file), "").unwrap();
    }
    for target in ["local", "exec:env"] {
        let mut session = sandbox.rembro(&["run", "--display", "none", target, "sh", "-c", "echo out; exit 7"]);
        assert_eq!(session.exit().code(), Some(7), "{}", session.stderr.text());
        session.stderr.wait_for("can't open pages here");
    }
    let session = sandbox.rembro(&["local", "http://localhost:1"]);
    session.launch(1);
    session.stderr.wait_for("can't open pages here");
}

#[test]
fn the_xdg_open_command_passes_other_things_to_the_targets_own() {
    let sandbox = Sandbox::new();
    for target in ["local", "exec:env"] {
        let mut session = sandbox.rembro(&["run", "--display", "none", target, "true"]);
        assert!(session.exit().success(), "{}", session.stderr.text());
    }
    fs::create_dir(sandbox.path("bin")).unwrap();
    sandbox.script("bin/xdg-open", "#!/bin/sh\necho \"opened $1\"\n");
    // Both targets' commands are in PATH, as in a program that one session starts in another.
    let dirs = ["cache/rembro/local/bin", "cache/rembro/bin", "bin"].map(|d| sandbox.path(d));
    let system = std::env::var_os("PATH").unwrap();
    let path = std::env::join_paths(dirs.iter().cloned().chain(std::env::split_paths(&system))).unwrap();
    for what in ["notes.txt", "http://localhost:1/"] {
        let mut command = sandbox.command("timeout");
        command.env("PATH", &path).arg("10").arg(dirs[0].join("xdg-open")).arg(what);
        assert_eq!(String::from_utf8_lossy(&command.output().unwrap().stdout), format!("opened {what}\n"));
    }
}

#[test]
fn rembro_says_when_the_agent_can_go_nowhere() {
    let sandbox = Sandbox::new();
    let target = sandbox.script("target", "#!/bin/bash\nmkdir() { false; }\neval \"$3\"\n");
    let mut session = sandbox.rembro(&[&format!("exec:{target}"), "http://localhost:1"]);
    assert_eq!(session.exit().code(), Some(1));
    session.stderr.wait_for("no directory for the agent");
}
