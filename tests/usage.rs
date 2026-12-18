// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! The running total of the local copy's size (`usage.rs`): after every
//! kind of change it must match a real count of the local tree, survive a
//! clean restart without a recount, and be recounted after a crash or when
//! files were moved in while unmounted.

mod common;

use std::collections::HashSet;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::Path;
use std::time::Duration;

use common::{Fixture, WRITEBACK, wait_for, write};

/// Save the total often, so the tests can read it from the state folder.
const FAST: &[(&str, &str)] = &[("EXTSTORE_USAGE_SAVE_MS", "100")];

fn env() -> Vec<(&'static str, &'static Path)> {
    FAST.iter().map(|(k, v)| (*k, Path::new(*v))).collect()
}

/// What the total should be: regular files, by allocated bytes, each
/// inode once, without copy-in temp files.
fn real(local: &Path) -> (u64, u64) {
    let (mut bytes, mut files) = (0, 0);
    let mut seen = HashSet::new();
    let mut stack = vec![local.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in fs::read_dir(&d).unwrap().flatten() {
            if e.file_name().as_bytes().starts_with(b".extstore-copyup.") {
                continue;
            }
            let md = e.metadata().unwrap();
            if md.is_dir() {
                stack.push(e.path());
            } else if md.is_file() && seen.insert(md.ino()) {
                bytes += md.blocks() * 512;
                files += 1;
            }
        }
    }
    (bytes, files)
}

/// The saved total: (bytes, files, clean).
fn saved(fx: &Fixture) -> Option<(u64, u64, bool)> {
    let t = fs::read_to_string(fx.state.join("usage")).ok()?;
    let get = |k: &str| t.lines().find_map(|l| l.strip_prefix(&format!("{k}=")).and_then(|v| v.parse::<u64>().ok()));
    Some((get("bytes")?, get("files")?, get("clean") == Some(1)))
}

/// Wait until the saved total matches the local tree.
fn matches(fx: &Fixture, what: &str) {
    let ok = wait_for(WRITEBACK, || saved(fx).map(|(b, f, _)| (b, f)) == Some(real(&fx.local)));
    assert!(ok, "{what}: saved {:?}, real {:?}\n{}", saved(fx), real(&fx.local), fx.log_text());
}

fn bytes(n: usize) -> Vec<u8> {
    (0..n).map(|i| (i % 251) as u8).collect()
}

#[test]
fn total_follows_every_change() {
    let Some(mut fx) = Fixture::new("usage-ops") else { return };
    fs::write(fx.local.join("before"), bytes(300_000)).unwrap();
    fs::create_dir_all(fx.ext().join("drv/sub")).unwrap();
    fs::write(fx.ext().join("drv/one"), bytes(70_000)).unwrap();
    fs::write(fx.ext().join("drv/sub/two"), bytes(5_000)).unwrap();
    fs::write(fx.ext().join("grow"), bytes(40_000)).unwrap();
    let e = env();
    fx.start_env(&[], &e);
    matches(&fx, "first count");
    assert!(fx.log_text().contains("no saved local usage: counting"), "{}", fx.log_text());
    let m = fx.mnt.clone();

    // New files, written in one go and in pieces, and an empty one.
    fs::write(m.join("a"), bytes(1_000_000)).unwrap();
    {
        let mut f = fs::File::create(m.join("b")).unwrap();
        for _ in 0..20 {
            f.write_all(&bytes(50_000)).unwrap();
        }
    }
    fs::File::create(m.join("empty")).unwrap();
    fs::create_dir_all(m.join("d/e")).unwrap();
    write(m.join("d/e/f"), "small");
    symlink("a", m.join("link")).unwrap();
    matches(&fx, "new files");

    // Growing and shrinking: through a handle, by path, and with O_TRUNC.
    fs::OpenOptions::new().append(true).open(m.join("a")).unwrap().write_all(&bytes(2_000_000)).unwrap();
    fs::OpenOptions::new().write(true).open(m.join("b")).unwrap().set_len(10).unwrap();
    let st = std::process::Command::new("/usr/bin/truncate").args(["-s", "5000000"]).arg(m.join("empty")).status();
    if !st.is_ok_and(|s| s.success()) {
        // No truncate(1): the same through a handle.
        fs::OpenOptions::new().write(true).open(m.join("empty")).unwrap().set_len(5_000_000).unwrap();
    }
    drop(fs::OpenOptions::new().write(true).truncate(true).open(m.join("before")).unwrap());
    // truncate(2) by path, with no open handle (truncate(1) opens the file).
    let c = std::ffi::CString::new(m.join("a").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::truncate(c.as_ptr(), 100_000) }, 0, "{}", std::io::Error::last_os_error());
    matches(&fx, "resized");

    // Copied in from the drive: written to, and pinned.
    fs::OpenOptions::new().append(true).open(m.join("grow")).unwrap().write_all(b"more").unwrap();
    let o = fx.cli(&["pin", "--state", fx.state.to_str().unwrap(), m.join("drv").to_str().unwrap()]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    assert!(wait_for(WRITEBACK, || fx.local.join("drv/sub/two").exists()), "pinned folder copied in");
    matches(&fx, "copied in");

    // Hard links count once; removing one name changes nothing.
    fs::hard_link(m.join("a"), m.join("a2")).unwrap();
    matches(&fx, "hard link");
    fs::remove_file(m.join("a")).unwrap();
    matches(&fx, "one name of two removed");

    // Removed: plainly, renamed over, and while open (then written to).
    fs::remove_file(m.join("a2")).unwrap();
    fs::write(m.join("victim"), bytes(600_000)).unwrap();
    fs::write(m.join("winner"), bytes(10_000)).unwrap();
    fs::rename(m.join("winner"), m.join("victim")).unwrap();
    {
        let mut f = fs::OpenOptions::new().write(true).open(m.join("d/e/f")).unwrap();
        fs::remove_file(m.join("d/e/f")).unwrap();
        f.write_all(&bytes(400_000)).unwrap();
    }
    fs::remove_dir_all(m.join("d")).unwrap();
    matches(&fx, "removed");

    // A clean restart loads the total instead of counting.
    assert!(fx.stop());
    assert_eq!(saved(&fx).map(|s| s.2), Some(true), "saved clean at unmount");
    fx.start_env(&[], &e); // a fresh log for this run
    matches(&fx, "after a clean restart");
    assert_eq!(saved(&fx).map(|s| s.2), Some(false), "marked unclean while mounted");
    let log = fx.log_text();
    assert!(!log.contains("counted in") && !log.contains("counting"), "loaded, not recounted\n{log}");
    assert!(fx.stop());
}

#[test]
fn recounted_after_a_crash_or_files_moved_in() {
    let Some(mut fx) = Fixture::new("usage-crash") else { return };
    let e = env();
    fx.start_env(&[], &e);
    fs::write(fx.mnt.join("x"), bytes(200_000)).unwrap();
    matches(&fx, "started");

    // Killed: the saved total is unclean, and a change made behind its back
    // is only found by the recount at the next start.
    fx.kill9();
    assert_eq!(saved(&fx).map(|s| s.2), Some(false));
    fs::write(fx.local.join("behind-its-back"), bytes(900_000)).unwrap();
    fx.start_env(&[], &e);
    matches(&fx, "recounted after a crash");
    assert!(fx.log_text().contains("was not saved cleanly last time"), "{}", fx.log_text());
    assert!(fx.stop());

    // Files written to the bare mount point while unmounted are moved in at
    // the next start; the clean total is recounted.
    assert_eq!(saved(&fx).map(|s| s.2), Some(true));
    fs::write(fx.mnt.join("stray"), bytes(123_456)).unwrap();
    fx.start_env(&[], &e);
    assert!(fx.local.join("stray").exists(), "adopted");
    matches(&fx, "recounted after files were moved in");
    assert!(fx.stop());
}

#[test]
fn eviction_leaves_the_total() {
    let Some(mut fx) = Fixture::new("usage-evict") else { return };
    let e = env();
    fx.start_env(&["--max-local", "2M", "--evict-interval", "1"], &e);
    let m = fx.mnt.clone();
    for i in 0..6 {
        fs::write(m.join(format!("f{i}")), bytes(1_000_000)).unwrap();
    }
    fx.wait_drained();
    fx.eviction_passes(2);
    assert!(real(&fx.local).0 <= 2 << 20, "evicted down to the limit: {:?}", real(&fx.local));
    matches(&fx, "after eviction");
    assert!(fx.stop());
}

#[test]
fn status_reads_the_total_and_never_walks() {
    let Some(fx) = Fixture::new("usage-status") else { return };
    let cfg = common::mount_toml(&fx, "a", "");
    let d = common::Daemon::start_env(&fx, &cfg, "info", FAST);
    let mp = common::mnt(&fx, "a");
    common::wait_mounted(&d, &mp);
    fs::write(mp.join("f"), bytes(500_000)).unwrap();
    let local = fx.root.join("a/local");
    let json = || -> serde_json::Value {
        let o = fx.cli(&["status", "--json"]);
        assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
        serde_json::from_slice::<serde_json::Value>(&o.stdout).unwrap()[0].clone()
    };
    let want = real(&local);
    assert!(
        wait_for(Duration::from_secs(20), || {
            let s = json();
            s["internal_bytes"] == want.0 && s["internal_files"] == want.1
        }),
        "live numbers from the supervisor: {} vs {want:?}",
        json()
    );
    drop(d); // stops the supervisor and its mount
    assert!(wait_for(Duration::from_secs(20), || !common::is_mounted(&mp)));

    // Not running: the saved numbers, as they are in the file. A bogus
    // total shows that nothing walked the tree to find it.
    fs::write(fx.root.join("a/state/usage"), "bytes=12345\nfiles=7\nclean=1\n").unwrap();
    let s = json();
    assert_eq!((s["internal_bytes"].as_u64(), s["internal_files"].as_u64()), (Some(12345), Some(7)), "{s}");
    fs::remove_file(fx.root.join("a/state/usage")).unwrap();
    let s = json();
    assert!(s["internal_bytes"].is_null(), "unknown, not counted: {s}");
    let o = fx.cli(&["status"]);
    let text = String::from_utf8_lossy(&o.stdout);
    assert!(text.contains("not counted yet"), "{text}");
}
