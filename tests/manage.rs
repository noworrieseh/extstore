// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! `extstore start | stop | restart | status | remove` against a running
//! supervisor, through its control socket.
//!
//! `HOME` is the fixture's `home/`; mounts, their folders and drive folders
//! are under `testdata/<test>/`; drives are the fixture's disk images.

mod common;

use std::fs;
use std::process::{Command, Output};
use std::time::Duration;

use common::{
    BIN, Daemon, Fixture, getx, is_mounted, listx, mnt, mount_toml, mounted, read, setx, support, wait_for,
    wait_mounted, wait_unmounted, write,
};

fn text(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

fn ok(out: Output) -> String {
    let t = text(&out);
    assert!(out.status.success(), "command failed:\n{t}");
    t
}

fn err(out: Output) -> String {
    let t = text(&out);
    assert!(!out.status.success(), "command should have failed:\n{t}");
    t
}

fn cli_env(fx: &Fixture, args: &[&str], env: &[(&str, &str)]) -> Output {
    let mut c = Command::new(BIN);
    c.env("HOME", &fx.home).env("EXTSTORE_AGENT_LABEL", fx.agent_label()).env("RUST_LOG", "warn").args(args);
    for (k, v) in env {
        c.env(k, v);
    }
    c.output().expect("running extstore")
}

fn config_text(fx: &Fixture) -> String {
    fs::read_to_string(support(fx).join("config.toml")).unwrap_or_default()
}

fn status_json(fx: &Fixture) -> serde_json::Value {
    serde_json::from_str(&ok(fx.cli(&["status", "--json"]))).expect("status --json is JSON")
}

fn state_of(fx: &Fixture, name: &str) -> String {
    let v = status_json(fx);
    let m = v.as_array().unwrap().iter().find(|m| m["name"] == name).unwrap_or_else(|| panic!("{name} not in {v}"));
    m["supervisor"]["state"].as_str().unwrap_or("-").to_string()
}

/// Wait until `name`'s journal is empty (everything on the drive).
fn drained(fx: &Fixture, name: &str) {
    let j = fx.root.join(name).join("state/journal.log");
    assert!(
        wait_for(Duration::from_secs(30), || fs::metadata(&j).map(|m| m.len() == 0).unwrap_or(true)),
        "journal of {name} not drained"
    );
}

#[test]
fn add_while_running_mounts_at_once() {
    let Some(fx) = Fixture::new("manage-add") else { return };
    let d = Daemon::spawn(&fx, "info");
    d.wait_count("0 mount(s)", 1);
    let mp = fx.home.join(".cache");
    let out = ok(fx.cli(&["add", "--external", fx.ext().to_str().unwrap(), mp.to_str().unwrap()]));
    assert!(out.contains("'cache' is mounted"), "{out}");
    assert!(mounted(&mp));
    assert_eq!(state_of(&fx, "cache"), "running");
}

#[test]
fn stop_start_restart_and_status() {
    let Some(fx) = Fixture::new("manage-ctl") else { return };
    let d = Daemon::start(&fx, &(mount_toml(&fx, "a", "") + &mount_toml(&fx, "b", "")), "info");
    let (a, b) = (mnt(&fx, "a"), mnt(&fx, "b"));
    wait_mounted(&d, &a);
    wait_mounted(&d, &b);
    d.wait_count("'a' is mounted at", 1);

    let v = status_json(&fx);
    let sa = v.as_array().unwrap().iter().find(|m| m["name"] == "a").unwrap();
    assert_eq!(sa["mounted"], true);
    assert_eq!(sa["supervisor"]["state"], "running");
    assert!(sa["supervisor"]["pid"].is_u64());
    assert_eq!(sa["drive_connected"], true);

    // stop: unmounted, disabled in the config, b untouched.
    let pid_b = d.pid_of("b");
    let out = ok(fx.cli(&["stop", "a"]));
    assert!(out.contains("'a' is stopped"), "{out}");
    assert!(!is_mounted(&a));
    assert!(config_text(&fx).contains("enabled = false"), "{}", config_text(&fx));
    assert_eq!(state_of(&fx, "a"), "stopped");
    assert_eq!(d.pid_of("b"), pid_b);
    let human = ok(fx.cli(&["status", "a"]));
    assert!(human.contains("stopped") && human.contains("mounted: no"), "{human}");

    // start: mounted again and enabled.
    let out = ok(fx.cli(&["start", "a"]));
    assert!(out.contains("'a' is mounted"), "{out}");
    assert!(mounted(&a));
    assert!(!config_text(&fx).contains("enabled = false"));

    // restart: a new process.
    let before = d.pid_of("a");
    ok(fx.cli(&["restart", "a"]));
    assert_ne!(d.pid_of("a"), before);
    assert!(mounted(&a));

    // A busy mount is not stopped without --force.
    write(a.join("open.txt"), "x\n");
    let held = fs::File::open(a.join("open.txt")).unwrap();
    let out = err(fx.cli(&["stop", "a"]));
    assert!(out.contains("busy"), "{out}");
    assert!(mounted(&a) && state_of(&fx, "a") == "running");
    assert!(!config_text(&fx).contains("enabled = false"), "still enabled");
    let out = err(fx.cli(&["restart", "a"]));
    assert!(out.contains("busy"), "{out}");
    ok(fx.cli(&["stop", "--force", "a"]));
    assert!(wait_for(Duration::from_secs(5), || state_of(&fx, "a") == "stopped"));
    drop(held);

    // Unknown names.
    assert!(err(fx.cli(&["stop", "nope"])).contains("no mount named 'nope'"));
    assert!(err(fx.cli(&["start", "nope"])).contains("no mount named 'nope'"));
}

#[test]
fn start_without_supervisor_only_enables() {
    let Some(fx) = Fixture::new("manage-nosup") else { return };
    let s = support(&fx);
    fs::create_dir_all(&s).unwrap();
    fs::write(s.join("config.toml"), mount_toml(&fx, "a", "enabled = false")).unwrap();
    let out = ok(fx.cli(&["start", "a"]));
    assert!(out.contains("supervisor is not running"), "{out}");
    assert!(!config_text(&fx).contains("enabled = false"));
    let st = ok(fx.cli(&["status"]));
    assert!(st.contains("supervisor: not running") && st.contains("mounted: no"), "{st}");
    let d = Daemon::spawn(&fx, "info");
    wait_mounted(&d, &mnt(&fx, "a"));
}

#[test]
fn remove_moves_everything_back() {
    let Some(fx) = Fixture::new("manage-remove") else { return };
    // Files that are only on the drive (and one older version of a file
    // the internal copy also has).
    fs::create_dir_all(fx.drive.join("a/only-drive")).unwrap();
    write(fx.drive.join("a/only-drive/deep.txt"), "from the drive\n");
    write(fx.drive.join("a/shared.txt"), "OLD\n");
    let mut d = Daemon::start(&fx, &mount_toml(&fx, "a", ""), "info");
    let a = mnt(&fx, "a");
    wait_mounted(&d, &a);
    d.wait_count("'a' is mounted at", 1);

    write(a.join("shared.txt"), "new\n");
    write(a.join("local.txt"), "local\n");
    fs::create_dir_all(a.join("pinned")).unwrap();
    write(a.join("pinned/p.txt"), "pinned\n");
    ok(fx.cli(&["pin", a.join("pinned").to_str().unwrap()]));
    setx(&a.join("local.txt"), "com.apple.metadata:kMDItemWhereFroms", "web").unwrap();
    setx(&a.join("local.txt"), "user.note", "kept").unwrap();
    write(a.join("gone.txt"), "soon deleted\n");
    drained(&fx, "a");
    // A delete made while the drive is away is pending when remove starts.
    d.wait_count("'a': drive connected", 1);
    unplug(&fx, &d, "a");
    fs::remove_file(a.join("gone.txt")).unwrap();
    plug(&fx, &d, "a");

    let out = ok(fx.cli(&["remove", "a"]));
    assert!(out.contains("will be copied back from the drive"), "{out}");
    assert!(out.contains("'a' removed"), "{out}");
    assert!(out.contains("was kept"), "{out}");

    assert!(!is_mounted(&a));
    assert_eq!(read(a.join("shared.txt")), "new\n", "the internal copy wins");
    assert_eq!(read(a.join("local.txt")), "local\n");
    assert_eq!(read(a.join("pinned/p.txt")), "pinned\n");
    assert_eq!(read(a.join("only-drive/deep.txt")), "from the drive\n");
    assert!(!a.join("gone.txt").exists(), "a pending delete does not bring the file back");
    assert_eq!(getx(&a.join("local.txt"), "com.apple.metadata:kMDItemWhereFroms").as_deref(), Some("web"));
    assert_eq!(getx(&a.join("local.txt"), "user.note").as_deref(), Some("kept"));
    let names = listx(&a.join("pinned"));
    assert!(names.iter().all(|n| !n.starts_with("org.")), "no backing-file names left: {names:?}");

    assert!(!fx.root.join("a/local").exists() && !fx.root.join("a/state").exists(), "support folders deleted");
    assert!(fx.drive.join("a/only-drive/deep.txt").exists(), "drive folder kept");
    assert!(!config_text(&fx).contains("[[mount]]"), "{}", config_text(&fx));
    let v = status_json(&fx);
    assert!(v.as_array().unwrap().is_empty(), "{v}");
    assert_eq!(d.term().code(), Some(0));
}

#[test]
fn remove_refuses_and_changes_nothing() {
    let Some(fx) = Fixture::new("manage-refuse") else { return };
    let d = Daemon::start(&fx, &(mount_toml(&fx, "a", "") + &mount_toml(&fx, "big", "min_free = \"100T\"")), "info");
    let a = mnt(&fx, "a");
    wait_mounted(&d, &a);
    wait_mounted(&d, &mnt(&fx, "big"));
    write(a.join("f.txt"), "f\n");
    write(fx.drive.join("big/drive-only.txt"), "x\n");
    let before = config_text(&fx);

    // Files open.
    let held = fs::File::open(a.join("f.txt")).unwrap();
    let out = err(fx.cli(&["remove", "a"]));
    assert!(out.contains("files are open"), "{out}");
    assert!(mounted(&a));
    assert_eq!(config_text(&fx), before);
    drop(held);

    // Not enough space (min_free 100T).
    let out = err(fx.cli(&["remove", "big"]));
    assert!(out.contains("not enough space"), "{out}");
    assert!(mounted(&mnt(&fx, "big")));

    // Drive not connected.
    d.wait_count("'a': drive connected", 1);
    unplug(&fx, &d, "a");
    let out = err(fx.cli(&["remove", "a"]));
    assert!(out.contains("drive is not connected"), "{out}");
    assert!(mounted(&a));
    assert_eq!(config_text(&fx), before);
    plug(&fx, &d, "a");

    let out = err(fx.cli(&["remove", "a", "--keep-data", "--delete-external"]));
    assert!(out.contains("only makes sense"), "{out}");
}

#[test]
fn remove_refuses_changes_not_on_the_drive_while_stopped() {
    let Some(fx) = Fixture::new("manage-pending") else { return };
    let d = Daemon::start(&fx, &mount_toml(&fx, "a", ""), "info");
    let a = mnt(&fx, "a");
    wait_mounted(&d, &a);
    d.wait_count("'a': drive connected", 1);

    // A change made while the drive is away stays in the journal, and the
    // mount is stopped before it could write it.
    unplug(&fx, &d, "a");
    write(a.join("offline.txt"), "offline\n");
    ok(fx.cli(&["stop", "a"]));
    wait_unmounted(&d, &a);
    assert!(fs::metadata(fx.root.join("a/state/journal.log")).unwrap().len() > 0, "journal has the change");
    assert!(fx.attach(&fx.image), "attach");

    let before = config_text(&fx);
    let out = err(fx.cli(&["remove", "a"]));
    assert!(out.contains("not on the drive yet and 'a' is not running"), "{out}");
    assert_eq!(config_text(&fx), before, "config unchanged");
    assert_eq!(read(fx.root.join("a/local/offline.txt")), "offline\n", "data where it was");
    assert!(!fx.drive.join("a/offline.txt").exists());

    // Started again, it writes the change; then the remove goes through.
    ok(fx.cli(&["start", "a"]));
    wait_mounted(&d, &a);
    drained(&fx, "a");
    ok(fx.cli(&["remove", "a"]));
    assert_eq!(read(a.join("offline.txt")), "offline\n");
}

#[test]
fn remove_keep_data_and_delete_external() {
    let Some(fx) = Fixture::new("manage-keep") else { return };
    let d = Daemon::start(&fx, &(mount_toml(&fx, "a", "") + &mount_toml(&fx, "b", "")), "info");
    let (a, b) = (mnt(&fx, "a"), mnt(&fx, "b"));
    wait_mounted(&d, &a);
    wait_mounted(&d, &b);
    write(a.join("x.txt"), "x\n");
    write(b.join("y.txt"), "y\n");
    drained(&fx, "a");
    drained(&fx, "b");

    let out = ok(fx.cli(&["remove", "a", "--keep-data"]));
    assert!(out.contains("left in place"), "{out}");
    assert!(!is_mounted(&a) && fs::read_dir(&a).unwrap().next().is_none(), "mount point left empty");
    assert_eq!(read(fx.root.join("a/local/x.txt")), "x\n", "internal copy kept");

    ok(fx.cli(&["remove", "b", "--delete-external"]));
    assert_eq!(read(b.join("y.txt")), "y\n");
    assert!(!fx.drive.join("b").exists(), "drive folder deleted");
    assert!(!config_text(&fx).contains("[[mount]]"));
}

#[test]
fn interrupted_remove_resumes_and_is_never_remounted() {
    let Some(fx) = Fixture::new("manage-resume") else { return };
    fs::create_dir_all(fx.drive.join("a")).unwrap();
    for i in 0..5 {
        write(fx.drive.join(format!("a/d{i}.txt")), &format!("drive {i}\n"));
    }
    let d = Daemon::start(&fx, &mount_toml(&fx, "a", ""), "info");
    let a = mnt(&fx, "a");
    wait_mounted(&d, &a);
    write(a.join("local.txt"), "local\n");
    drained(&fx, "a");

    let out = err(cli_env(&fx, &["remove", "a"], &[("EXTSTORE_TEST_RESTORE_FAIL_AFTER", "2")]));
    assert!(out.contains("run `extstore remove a` again"), "{out}");
    assert!(config_text(&fx).contains("removing = true"), "{}", config_text(&fx));
    assert_eq!(state_of(&fx, "a"), "stopped");
    assert!(err(fx.cli(&["start", "a"])).contains("being removed"));

    // A new supervisor does not mount it over the half-restored folder.
    drop(d);
    let d = Daemon::spawn(&fx, "info");
    d.wait_count("1 mount(s)", 1);
    std::thread::sleep(Duration::from_secs(1));
    assert!(!is_mounted(&a));
    assert_eq!(state_of(&fx, "a"), "removing");

    let out = ok(fx.cli(&["remove", "a"]));
    assert!(out.contains("carrying on"), "{out}");
    for i in 0..5 {
        assert_eq!(read(a.join(format!("d{i}.txt"))), format!("drive {i}\n"));
    }
    assert_eq!(read(a.join("local.txt")), "local\n");
    assert!(!config_text(&fx).contains("[[mount]]"));
    wait_unmounted(&d, &a);
}

/// Detach the drive image and wait until the supervisor has heard from
/// `name` that it is gone.
fn unplug(fx: &Fixture, d: &Daemon, name: &str) {
    let n = d.count(&format!("'{name}': drive not available"));
    assert!(fx.detach(), "detach");
    d.wait_count(&format!("'{name}': drive not available"), n + 1);
}

fn plug(fx: &Fixture, d: &Daemon, name: &str) {
    let n = d.count(&format!("'{name}': drive connected"));
    assert!(fx.attach(&fx.image), "attach");
    d.wait_count(&format!("'{name}': drive connected"), n + 1);
}
