// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Reloading the config: edits to `config.toml` (noticed on their own),
//! SIGHUP and `extstore reload`. Only mounts whose entry changed are
//! started, stopped or restarted; a bad config is not applied.
//!
//! `HOME` is the fixture's `home/`; everything else is under
//! `testdata/<test>/`; drives are the fixture's disk images.

mod common;

use std::fs;
use std::process::Output;
use std::time::Duration;

use common::{
    Daemon, Fixture, is_mounted, mnt, mount_toml, mounted, support, wait_for, wait_mounted, wait_unmounted, write,
};

fn ok(out: Output) -> String {
    let t = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(out.status.success(), "command failed:\n{t}");
    t
}

fn err(out: Output) -> String {
    let t = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    assert!(!out.status.success(), "command should have failed:\n{t}");
    t
}

/// Replace the config file the way an editor saving it would.
fn set_config(fx: &Fixture, text: &str) {
    let s = support(fx);
    let tmp = s.join("config.toml.tmp");
    fs::write(&tmp, text).unwrap();
    fs::rename(&tmp, s.join("config.toml")).unwrap();
}

#[test]
fn edits_are_picked_up_and_only_changed_mounts_restart() {
    let Some(fx) = Fixture::new("reload-edit") else { return };
    let (ta, tb) = (mount_toml(&fx, "a", ""), mount_toml(&fx, "b", ""));
    let d = Daemon::start(&fx, &ta, "info");
    wait_mounted(&d, &mnt(&fx, "a"));
    d.wait_count("'a' is mounted at", 1);
    let a1 = d.pid_of("a");

    // Added: started without anyone asking.
    set_config(&fx, &(ta.clone() + &tb));
    d.wait_count("'b': added; starting it", 1);
    wait_mounted(&d, &mnt(&fx, "b"));
    let b1 = d.pid_of("b");
    assert_eq!(d.pid_of("a"), a1, "a untouched");

    // Changed in a way the mount sees (a new limit): restarted.
    let ta2 = mount_toml(&fx, "a", "max_local = \"20M\"");
    set_config(&fx, &(ta2.clone() + &tb));
    d.wait_count("'a': changed; restarting it", 1);
    d.wait_count("'a' is mounted at", 2);
    assert_ne!(d.pid_of("a"), a1);
    assert_eq!(d.pid_of("b"), b1, "b untouched");

    // Changed only in the supervisor's own settings: no restart.
    let a2 = d.pid_of("a");
    let ta3 = mount_toml(&fx, "a", "max_local = \"20M\"\ncrash_loop_limit = 9");
    set_config(&fx, &(ta3.clone() + &tb));
    d.wait_count("'a': updated (no restart needed)", 1);
    assert_eq!(d.pid_of("a"), a2);

    // Disabled, then enabled again.
    let tb_off = mount_toml(&fx, "b", "enabled = false");
    set_config(&fx, &(ta3.clone() + &tb_off));
    d.wait_count("'b': disabled; stopping it", 1);
    wait_unmounted(&d, &mnt(&fx, "b"));
    set_config(&fx, &(ta3.clone() + &tb));
    d.wait_count("'b': changed (was disabled); starting it", 1);
    wait_mounted(&d, &mnt(&fx, "b"));

    // Removed from the config: stopped and no longer listed.
    set_config(&fx, &ta3);
    d.wait_count("'b': removed from the config; stopping it", 1);
    wait_unmounted(&d, &mnt(&fx, "b"));
    d.wait_count("'b' is no longer managed", 1);
    let st = ok(fx.cli(&["status", "--json"]));
    let v: serde_json::Value = serde_json::from_str(&st).unwrap();
    assert_eq!(v.as_array().unwrap().len(), 1, "{v}");
    assert_eq!(d.pid_of("a"), a2, "a untouched throughout");
}

#[test]
fn a_bad_config_is_not_applied() {
    let Some(fx) = Fixture::new("reload-bad") else { return };
    let ta = mount_toml(&fx, "a", "");
    let d = Daemon::start(&fx, &ta, "info");
    wait_mounted(&d, &mnt(&fx, "a"));
    d.wait_count("'a' is mounted at", 1);
    let a1 = d.pid_of("a");

    set_config(&fx, &(ta.clone() + "\n[[mount]]\nmountpoint = \"relative/path\"\n"));
    d.wait_count("not applied, the running mounts are unchanged", 1);
    assert!(mounted(&mnt(&fx, "a")));
    assert_eq!(d.pid_of("a"), a1);
    let st = ok(fx.cli(&["status"]));
    assert!(st.contains("NOT APPLIED") && st.contains("must be absolute"), "{st}");
    let e = err(fx.cli(&["reload"]));
    assert!(e.contains("not applied") && e.contains("must be absolute"), "{e}");

    // Fixed: applied, and the warning goes.
    set_config(&fx, &(ta.clone() + &mount_toml(&fx, "b", "")));
    d.wait_count("the config file is valid again", 1);
    wait_mounted(&d, &mnt(&fx, "b"));
    assert!(!ok(fx.cli(&["status"])).contains("NOT APPLIED"));
    assert_eq!(d.pid_of("a"), a1);
}

#[test]
fn reload_command_and_sighup() {
    let Some(fx) = Fixture::new("reload-cmd") else { return };
    let ta = mount_toml(&fx, "a", "");
    let d = Daemon::start(&fx, &ta, "info");
    wait_mounted(&d, &mnt(&fx, "a"));
    assert!(ok(fx.cli(&["reload"])).contains("nothing changed"));

    // Write without the supervisor's file check noticing first: the
    // command applies it and reports it.
    set_config(&fx, &(ta.clone() + &mount_toml(&fx, "b", "")));
    let out = ok(fx.cli(&["reload"]));
    assert!(out.contains("'b': added; starting it") || out.contains("nothing changed"), "{out}");
    wait_mounted(&d, &mnt(&fx, "b"));

    set_config(&fx, &(ta.clone() + &mount_toml(&fx, "b", "enabled = false")));
    d.signal(libc::SIGHUP);
    wait_unmounted(&d, &mnt(&fx, "b"));
    assert!(d.log().contains("reload (SIGHUP)") || d.log().contains("reload (the config file changed)"), "{}", d.log());
}

#[test]
fn a_busy_mount_restarts_once_it_is_free() {
    let Some(fx) = Fixture::new("reload-busy") else { return };
    let d = Daemon::start(&fx, &mount_toml(&fx, "a", ""), "info");
    let a = mnt(&fx, "a");
    wait_mounted(&d, &a);
    d.wait_count("'a' is mounted at", 1);
    let a1 = d.pid_of("a");
    write(a.join("open.txt"), "x\n");
    let held = fs::File::open(a.join("open.txt")).unwrap();

    set_config(&fx, &mount_toml(&fx, "a", "max_local = \"20M\""));
    d.wait_count("its config changed, trying again", 1);
    assert_eq!(d.pid_of("a"), a1, "kept up while busy");
    assert_eq!(fs::read_to_string(a.join("open.txt")).unwrap(), "x\n", "and still serving");

    drop(held);
    assert!(
        wait_for(Duration::from_secs(30), || d.count("'a' is mounted at") >= 2),
        "restarted once free:\n{}",
        d.log()
    );
    assert_ne!(d.pid_of("a"), a1);
    wait_mounted(&d, &a);
}

#[test]
fn a_failed_mount_is_retried_when_its_entry_changes() {
    let Some(fx) = Fixture::new("reload-fixed") else { return };
    // Not empty and never mounted: the child exits 78.
    let ta = mount_toml(&fx, "a", "");
    write(mnt(&fx, "a").join("someone-elses.txt"), "x\n");
    let d = Daemon::start(&fx, &ta, "info");
    d.wait_count("'a' failed: cannot start as configured", 1);

    // Point it at an empty folder instead.
    let fixed = ta.replace("mnt-a", "mnt-a2");
    fs::create_dir_all(fx.root.join("mnt-a2")).unwrap();
    set_config(&fx, &fixed);
    d.wait_count("'a': changed (was failed); starting it", 1);
    wait_mounted(&d, &fx.root.join("mnt-a2"));
    assert!(!is_mounted(&mnt(&fx, "a")));
}

#[test]
fn a_lower_limit_applies_without_a_restart() {
    let Some(fx) = Fixture::new("reload-limit") else { return };
    let d = Daemon::start(&fx, &mount_toml(&fx, "a", "max_local = \"20M\"\nevict_interval = 1"), "info");
    let a = mnt(&fx, "a");
    wait_mounted(&d, &a);
    d.wait_count("'a' is mounted at", 1);
    let a1 = d.pid_of("a");
    let blob = "x".repeat(1 << 20);
    for i in 0..4 {
        write(a.join(format!("f{i}.bin")), &blob);
    }
    let journal = fx.root.join("a/state/journal.log");
    assert!(
        wait_for(Duration::from_secs(30), || fs::metadata(&journal).map(|m| m.len() == 0).unwrap_or(true)),
        "on the drive"
    );
    let local_files = || fs::read_dir(fx.root.join("a/local")).map(|r| r.count()).unwrap_or(0);
    assert_eq!(local_files(), 4, "all local under 20 MB");

    // 2 MB: files are evicted by the same process.
    set_config(&fx, &mount_toml(&fx, "a", "max_local = \"2M\"\nevict_interval = 1"));
    d.wait_count("'a': limits changed; applied without a restart", 1);
    assert!(
        wait_for(Duration::from_secs(30), || local_files() <= 1),
        "evicted down to the new limit: {} left",
        local_files()
    );
    assert_eq!(d.pid_of("a"), a1, "not restarted");
    assert!(common::child_log(&fx, "a").contains("new limits: max-local 2 MB"), "{}", common::child_log(&fx, "a"));
    let info = fs::read_to_string(fx.root.join("a/state/mount-info")).unwrap();
    assert!(info.contains(&format!("max-local={}", 2 << 20)), "{info}");
    // Evicted files are still there, from the drive.
    assert_eq!(fs::read_to_string(a.join("f0.bin")).unwrap().len(), 1 << 20);
}

#[test]
fn the_other_limits_apply_without_a_restart() {
    let Some(fx) = Fixture::new("reload-limits") else { return };
    let entry = |extra: &str| mount_toml(&fx, "a", &format!("max_local = \"20M\"\n{extra}"));
    fs::create_dir_all(fx.drive.join("a/keep")).unwrap();
    write(fx.drive.join("a/drv.bin"), &"d".repeat(100_000));
    write(fx.drive.join("a/keep/k.bin"), &"k".repeat(100_000));
    let d = Daemon::start(&fx, &entry("promote_after = 0"), "info");
    let a = mnt(&fx, "a");
    wait_mounted(&d, &a);
    d.wait_count("'a' is mounted at", 1);
    let a1 = d.pid_of("a");
    let local = fx.root.join("a/local");

    // promote_after = 0: no promotion however often a file is read.
    for _ in 0..3 {
        fs::read(a.join("drv.bin")).unwrap();
    }
    std::thread::sleep(Duration::from_secs(2));
    assert!(!local.join("drv.bin").exists(), "not promoted with promote_after = 0");

    // Promotion after one open, and a min_free no disk can meet.
    set_config(&fx, &entry("promote_after = 1\nmin_free = \"100T\"\nevict_interval = 2"));
    d.wait_count("'a': limits changed; applied without a restart", 1);
    let log = || common::child_log(&fx, "a");
    assert!(wait_for(Duration::from_secs(10), || log().contains("check every 2s, promote after 1 opens")), "{}", log());
    let info = fs::read_to_string(fx.root.join("a/state/mount-info")).unwrap();
    assert!(info.contains(&format!("min-free={}", 100u64 << 40)), "{info}");

    fs::read(a.join("drv.bin")).unwrap();
    assert!(wait_for(Duration::from_secs(10), || local.join("drv.bin").exists()), "promoted after one open");

    // The new min_free holds pinned files back.
    let o = fx.cli(&["pin", a.join("keep").to_str().unwrap()]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(
        wait_for(Duration::from_secs(10), || log().contains("pinned files are waiting")),
        "held back by min_free:\n{}",
        log()
    );
    assert!(!local.join("keep/k.bin").exists());
    assert_eq!(d.pid_of("a"), a1, "never restarted");
}
