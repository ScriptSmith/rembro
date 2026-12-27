//! The target's name and color in browser windows here.
#![cfg(target_os = "linux")]

mod common;

use std::fs;
use std::path::PathBuf;

use common::{Sandbox, Session, free_port};

const URL: &str = "http://localhost:1";

fn profile(session: &Session) -> PathBuf {
    let args = session.launch(1);
    args.iter().find_map(|a| a.strip_prefix("--user-data-dir=")).unwrap().into()
}

fn json(path: PathBuf) -> serde_json::Value {
    serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

#[test]
fn a_new_profile_has_the_targets_name() {
    let sandbox = Sandbox::new();
    let session = sandbox.rembro(&["exec:env", URL]);
    let profile = profile(&session);
    let bookmarks = json(profile.join("Default/Bookmarks"));
    assert_eq!(bookmarks["roots"]["bookmark_bar"]["children"][0]["name"], "exec:env");
    assert!(json(profile.join("Default/Preferences"))["browser"]["theme"]["user_color2"].is_i64());
    assert_eq!(json(profile.join("Local State"))["profile"]["info_cache"]["Default"]["name"], "exec:env");
}

#[test]
fn firefox_has_the_targets_name() {
    let sandbox = Sandbox::new();
    let firefox = sandbox.path("firefox");
    fs::copy(sandbox.path("fake-chromium"), &firefox).unwrap();
    let session = sandbox.rembro(&["-b", firefox.to_str().unwrap(), "exec:env", URL]);
    let args = session.launch(1);
    let profile = PathBuf::from(&args[args.iter().position(|a| a == "--profile").unwrap() + 1]);
    let css = fs::read_to_string(profile.join("chrome/userChrome.css")).unwrap();
    assert!(css.contains("content: \"exec:env\""), "{css}");
    let prefs = fs::read_to_string(profile.join("prefs.js")).unwrap();
    assert!(prefs.contains("legacyUserProfileCustomizations"), "{prefs}");
}

#[test]
fn links_from_a_program_have_the_targets_name() {
    let sandbox = Sandbox::new();
    let script = format!("rembro-open {URL}; sleep 20");
    let session = sandbox.rembro(&["run", "--display", "none", "exec:env", "sh", "-c", &script]);
    let bookmarks = json(profile(&session).join("Default/Bookmarks"));
    assert_eq!(bookmarks["roots"]["bookmark_bar"]["children"][0]["name"], "exec:env");
}

#[test]
fn a_kept_profile_keeps_the_users_changes() {
    let sandbox = Sandbox::new();
    for look in ["theirs", "still theirs"] {
        let mut session = sandbox.rembro(&["--profile", "work", "exec:env", URL]);
        let preferences = profile(&session).join("Default/Preferences");
        if look == "still theirs" {
            assert_eq!(fs::read_to_string(&preferences).unwrap(), "theirs");
        }
        fs::write(preferences, "theirs").unwrap();
        session.signal("TERM");
        session.exit();
        fs::remove_dir_all(sandbox.path("browser")).unwrap();
        fs::create_dir(sandbox.path("browser")).unwrap();
    }
}

#[test]
fn a_copy_that_names_another_target() {
    let sandbox = Sandbox::new();
    let mut session = sandbox.rembro(&["--profile", "work", "exec:env", URL]);
    let work = profile(&session);
    session.signal("TERM");
    session.exit();
    let fork = |target: &str| {
        fs::remove_dir_all(sandbox.path("browser")).unwrap();
        fs::create_dir(sandbox.path("browser")).unwrap();
        let session = sandbox.rembro(&["--fork", work.to_str().unwrap(), target, URL]);
        profile(&session);
        session.stderr.text()
    };
    assert_eq!(fork("exec:env"), "");
    assert!(fork("exec:env A=b").contains("this profile was made for exec:env"));
    fs::remove_file(work.join("rembro-label")).unwrap();
    assert!(fork("exec:env").contains("don't show that they are for exec:env"));
}

#[test]
fn profiles_without_a_label() {
    let sandbox = Sandbox::new();
    let own = sandbox.path("own");
    let debug = format!("--debug={}", free_port());
    for args in [
        &["--headless", &debug, "exec:env", URL][..],
        &["--profile", own.to_str().unwrap(), "exec:env", URL],
        &["local", URL],
    ] {
        let session = sandbox.rembro(args);
        assert!(!profile(&session).join("Default").exists(), "{args:?}");
        drop(session);
        fs::remove_dir_all(sandbox.path("browser")).unwrap();
        fs::create_dir(sandbox.path("browser")).unwrap();
    }
}
