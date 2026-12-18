// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! `extstore add` and `setup` without a running supervisor (`setup` with
//! `--no-load`, so launchctl is never called), adopting files written while
//! unmounted, and restarting after a crash.
//!
//! Everything runs with `HOME` pointed at `testdata/<test>/home`, so the
//! config and every folder are inside the fixture; drives are disk images.

mod common;

use std::fs;
use std::path::PathBuf;
use std::thread::sleep;
use std::time::Duration;

use common::{Daemon, Fixture, WRITEBACK, is_mounted, listing, read, support, try_read, wait_for, wait_mounted, write};

fn app_dir(fx: &Fixture, name: &str) -> PathBuf {
    support(fx).join(name)
}

fn ok(out: &std::process::Output) -> String {
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "command failed:\n{text}");
    text
}

fn err(out: &std::process::Output) -> String {
    let text = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!out.status.success(), "command should have failed:\n{text}");
    text
}

fn on_drive(fx: &Fixture, rel: &str, data: &str) {
    let p = fx.ext().join(rel);
    assert!(wait_for(WRITEBACK, || try_read(&p).as_deref() == Some(data.as_bytes())), "{rel} not on the drive");
}

fn config_text(fx: &Fixture) -> String {
    fs::read_to_string(support(fx).join("config.toml")).unwrap_or_default()
}

#[test]
fn add_moves_existing_folder_and_the_supervisor_mounts_it() {
    let Some(fx) = Fixture::new("setup-add") else { return };
    let mp = fx.home.join(".cache");
    fs::create_dir_all(mp.join("sub/deep")).unwrap();
    write(mp.join("top.txt"), "top\n");
    write(mp.join("sub/a.txt"), "a\n");
    write(mp.join("sub/deep/b.txt"), "b\n");
    let ext = fx.ext();

    let text = ok(&fx.cli(&["add", "--external", ext.to_str().unwrap(), "--max-local", "50M", mp.to_str().unwrap()]));
    assert!(text.contains("mount 'cache' added"), "{text}");
    assert!(text.contains("existing entries moved in"), "{text}");
    assert!(text.contains("supervisor is not running"), "{text}");

    // The folder is now an empty mount point; its contents are in the internal copy.
    assert!(mp.is_dir() && listing(&mp).is_empty(), "mount point emptied");
    let data = app_dir(&fx, "cache").join("data");
    assert_eq!(read(data.join("top.txt")), "top\n");
    assert_eq!(read(data.join("sub/deep/b.txt")), "b\n");
    let journal = read(app_dir(&fx, "cache").join("state/journal.log"));
    assert!(
        journal.contains("P /top.txt") && journal.contains("P /sub/deep/b.txt"),
        "moved files queued for the drive:\n{journal}"
    );

    // The config has the entry, with only what differs from the defaults.
    let cfg = config_text(&fx);
    assert!(cfg.contains("[[mount]]") && cfg.contains("name = \"cache\""), "{cfg}");
    assert!(cfg.contains(&format!("external = \"{}\"", ext.display())), "{cfg}");
    assert!(cfg.contains(&format!("max_local = {}", 50u64 << 20)), "{cfg}");
    assert!(!cfg.contains("min_free") && !cfg.contains("evict_interval"), "{cfg}");

    // The supervisor mounts it from the config.
    let d = Daemon::spawn(&fx, "info");
    wait_mounted(&d, &mp);
    assert_eq!(read(mp.join("sub/a.txt")), "a\n", "moved files visible through the mount");
    on_drive(&fx, "top.txt", "top\n");
    on_drive(&fx, "sub/deep/b.txt", "b\n");

    let status = ok(&fx.cli(&["status"]));
    assert!(status.contains("supervisor: running"), "{status}");
    assert!(
        status.contains("cache")
            && status.contains("running, pid")
            && status.contains("mounted: yes")
            && status.contains("(connected)"),
        "{status}"
    );

    // A second mount at the same place or with the same name is refused.
    let again = err(&fx.cli(&[
        "add",
        "--external",
        ext.to_str().unwrap(),
        "--name",
        "cache",
        fx.root.join("other").to_str().unwrap(),
    ]));
    assert!(again.contains("already a mount named 'cache'"), "{again}");
}

#[test]
fn add_replaces_a_symlink_to_the_drive() {
    let Some(fx) = Fixture::new("setup-symlink") else { return };
    let ext = fx.ext();
    write(ext.join("on-drive.txt"), "drive\n");
    let mp = fx.home.join(".cache");
    std::os::unix::fs::symlink(&ext, &mp).unwrap();

    let text = ok(&fx.cli(&["add", "--no-start", "--external", ext.to_str().unwrap(), mp.to_str().unwrap()]));
    assert!(text.contains("was a symlink"), "{text}");
    assert!(text.contains("not started (--no-start)"), "{text}");
    assert!(fs::symlink_metadata(&mp).unwrap().is_dir(), "symlink replaced by a folder");
    assert_eq!(read(ext.join("on-drive.txt")), "drive\n", "symlink target untouched");

    let d = Daemon::spawn(&fx, "info");
    wait_mounted(&d, &mp);
    assert_eq!(read(mp.join("on-drive.txt")), "drive\n", "drive contents visible through the mount");
}

#[test]
fn add_refuses_a_file_and_changes_nothing() {
    let Some(fx) = Fixture::new("setup-refuse") else { return };
    let mp = fx.home.join(".cache");
    write(&mp, "not a folder");
    let text = err(&fx.cli(&["add", "--external", fx.ext().to_str().unwrap(), mp.to_str().unwrap()]));
    assert!(text.contains("not a folder"), "{text}");
    assert!(config_text(&fx).is_empty());
}

#[test]
fn add_refuses_an_entry_that_would_break_the_config() {
    let Some(fx) = Fixture::new("setup-overlap") else { return };
    let outer = fx.home.join("outer");
    ok(&fx.cli(&["add", "--no-start", "--external", fx.ext().to_str().unwrap(), outer.to_str().unwrap()]));
    let inner = outer.join("inner");
    write(outer.join("x"), "x\n");
    let before = config_text(&fx);
    let text = err(&fx.cli(&[
        "add",
        "--no-start",
        "--external",
        fx.drive.join("b").to_str().unwrap(),
        inner.to_str().unwrap(),
    ]));
    assert!(text.contains("overlap"), "{text}");
    assert_eq!(config_text(&fx), before);
    assert!(!inner.exists(), "nothing created for the refused mount");
}

#[test]
fn setup_adds_and_writes_the_agent() {
    let Some(fx) = Fixture::new("setup-agent") else { return };
    let mp = fx.home.join(".cache");
    let text = ok(&fx.cli(&["setup", "--no-load", "--external", fx.ext().to_str().unwrap(), mp.to_str().unwrap()]));
    assert!(text.contains("mount 'cache' added"), "{text}");
    assert!(text.contains("not loaded (--no-load)"), "{text}");
    assert!(config_text(&fx).contains("name = \"cache\""));

    // One agent, for the supervisor, with this HOME.
    let plist = fx.home.join(format!("Library/LaunchAgents/{}.plist", fx.agent_label()));
    assert!(std::process::Command::new("/usr/bin/plutil").arg("-lint").arg(&plist).status().unwrap().success());
    let v = plist::Value::from_file(&plist).unwrap();
    let d = v.as_dictionary().unwrap();
    let args: Vec<&str> =
        d.get("ProgramArguments").unwrap().as_array().unwrap().iter().map(|a| a.as_string().unwrap()).collect();
    assert!(args[0].ends_with("/extstore") && args[1..] == ["daemon"], "{args:?}");
    let env = d.get("EnvironmentVariables").unwrap().as_dictionary().unwrap();
    assert_eq!(env.get("HOME").unwrap().as_string(), Some(fx.home.to_str().unwrap()));
    assert_eq!(d.get("Label").unwrap().as_string(), Some(fx.agent_label().as_str()));

    // A second setup adds a second mount and leaves the agent as it is.
    let other = fx.home.join("other");
    let text = ok(&fx.cli(&[
        "setup",
        "--no-load",
        "--external",
        fx.drive.join("other").to_str().unwrap(),
        other.to_str().unwrap(),
    ]));
    assert!(!text.contains("installed") && !text.contains("updated"), "{text}");
    assert!(config_text(&fx).contains("name = \"other\""));

    let st = ok(&fx.cli(&["status"]));
    assert!(st.contains("agent installed but not loaded, runs "), "{st}");

    let text = ok(&fx.cli(&["agent", "uninstall", "--no-load"]));
    assert!(text.contains("removed") && !plist.exists(), "{text}");
    assert!(config_text(&fx).contains("name = \"cache\""), "the config is left alone");
}

#[test]
fn mount_refuses_an_unknown_non_empty_folder() {
    let Some(fx) = Fixture::new("mount-nonempty") else { return };
    write(fx.mnt.join("precious.txt"), "keep me\n");
    let out = fx.cli(&[
        "--local",
        fx.local.to_str().unwrap(),
        "--state",
        fx.state.to_str().unwrap(),
        "--external",
        fx.ext().to_str().unwrap(),
        "-f",
        fx.mnt.to_str().unwrap(),
    ]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("is not empty"), "{}", String::from_utf8_lossy(&out.stderr));
    assert_eq!(read(fx.mnt.join("precious.txt")), "keep me\n", "nothing moved or hidden");
}

#[test]
fn files_written_while_unmounted_are_adopted() {
    let Some(mut fx) = Fixture::new("mount-stray") else { return };
    fx.start();
    let m = fx.mnt.clone();
    write(m.join("a.txt"), "old\n");
    on_drive(&fx, "a.txt", "old\n");
    assert!(fx.stop());

    // extstore is not running: tools write into the bare folder.
    write(m.join("a.txt"), "newer\n");
    write(m.join("stray.txt"), "stray\n");
    fs::create_dir_all(m.join("dir/sub")).unwrap();
    write(m.join("dir/sub/x"), "x\n");

    fx.log = fx.root.join("extstore-2.log");
    fx.start();
    assert!(fx.log_text().contains("while it was not mounted"), "{}", fx.log_text());
    assert_eq!(read(m.join("a.txt")), "newer\n", "file written while unmounted wins");
    assert_eq!(read(m.join("stray.txt")), "stray\n");
    assert_eq!(read(m.join("dir/sub/x")), "x\n");
    on_drive(&fx, "a.txt", "newer\n");
    on_drive(&fx, "dir/sub/x", "x\n");
    assert!(fx.stop());
    assert!(listing(&m).is_empty(), "nothing left hidden under the mount point");
}

#[test]
fn restart_after_a_crash() {
    let Some(mut fx) = Fixture::new("mount-crash") else { return };
    fx.start();
    let m = fx.mnt.clone();
    write(m.join("before.txt"), "before\n");
    on_drive(&fx, "before.txt", "before\n");

    fx.kill9();
    sleep(Duration::from_millis(500));
    // The dead mount may or may not still be there, depending on macFUSE.
    let was_stale = is_mounted(&m);

    fx.log = fx.root.join("extstore-2.log");
    fx.start();
    if was_stale {
        assert!(fx.log_text().contains("cleared a dead mount"), "{}", fx.log_text());
    }
    assert_eq!(read(m.join("before.txt")), "before\n");
    write(m.join("after.txt"), "after\n");
    on_drive(&fx, "after.txt", "after\n");
    assert!(fx.stop());
}
