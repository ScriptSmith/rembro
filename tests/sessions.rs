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
