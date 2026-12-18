// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! The supervisor's DiskArbitration watcher: volume changes reach the
//! mounts at once (they poll their drive only every 10 s once supervised),
//! and an eject waits for a copy to the drive that is in progress.
//!
//! The drive is the fixture's disk image, attached and detached with
//! hdiutil (a normal detach asks DiskArbitration, like an eject in the
//! Finder); everything else is under `testdata/<test>/`.

mod common;

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use common::{
    Daemon, Fixture, child_log, hdi_attach, hdi_force_detach, mnt, mount_toml, wait_for, wait_mounted, write,
};

const LOG: &str = "info,progress=debug";

/// DiskArbitration handles one request at a time for the whole machine: a
/// test holding an eject for its deadline delays another test's attach.
/// These tests take turns.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn volume_changes_reach_the_mounts_at_once() {
    let _serial = serial();
    let Some(fx) = Fixture::new("da-events") else { return };
    let d = Daemon::start(&fx, &mount_toml(&fx, "a", ""), LOG);
    wait_mounted(&d, &mnt(&fx, "a"));
    d.wait_count("'a': drive connected", 1);
    assert!(
        wait_for(Duration::from_secs(10), || child_log(&fx, "a").contains("checking the drive every 10s")),
        "the mount slowed its own polling:\n{}",
        child_log(&fx, "a")
    );

    // Ejected: the mount hears about it from the supervisor, not its poll.
    let t0 = Instant::now();
    assert!(fx.detach(), "detach");
    d.wait_count("'a': drive not available", 1);
    let gone_after = t0.elapsed();
    assert!(child_log(&fx, "a").contains("drive-changed from the supervisor"), "{}", child_log(&fx, "a"));
    assert!(gone_after < Duration::from_secs(5), "noticed after {gone_after:?}");
    assert!(d.log().contains("is being ejected; letting a finish copying"), "{}", d.log());
    assert!(d.log().contains("every mount on it is ready; the eject goes ahead"), "{}", d.log());

    // Back: noticed at once too.
    let t0 = Instant::now();
    assert!(fx.attach(&fx.image), "attach");
    d.wait_count("'a': drive connected", 2);
    assert!(t0.elapsed() < Duration::from_secs(5), "noticed after {:?}", t0.elapsed());
}

fn temps_in(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .filter(|n| n.starts_with(".extstore-copyup."))
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn an_eject_waits_for_the_copy_in_progress() {
    let _serial = serial();
    let Some(fx) = Fixture::new("da-eject") else { return };
    // The first copy to the drive is held under its temp name for 1.2 s.
    let d = Daemon::start_env(&fx, &mount_toml(&fx, "a", ""), LOG, &[("EXTSTORE_TEST_WRITEBACK_PAUSE_MS", "1200")]);
    let a = mnt(&fx, "a");
    wait_mounted(&d, &a);
    d.wait_count("'a': drive connected", 1);
    assert!(wait_for(Duration::from_secs(10), || child_log(&fx, "a").contains("checking the drive every 10s")));

    let data = "x".repeat(100_000);
    write(a.join("big.bin"), &data);
    let on_drive = fx.drive.join("a");
    assert!(wait_for(Duration::from_secs(10), || !temps_in(&on_drive).is_empty()), "copy started");

    // Eject now, mid-copy: the eject waits until the copy is in place.
    assert!(fx.detach(), "detach");
    d.wait_count("'a': drive not available", 1);
    assert!(child_log(&fx, "a").contains("write-back paused, nothing in flight"), "{}", child_log(&fx, "a"));

    // Look at the drive somewhere the mount does not watch.
    let inspect = fx.root.join("inspect");
    fs::create_dir_all(&inspect).unwrap();
    assert!(hdi_attach(&inspect, &fx.image));
    let copied = fs::read_to_string(inspect.join("a/big.bin")).unwrap_or_default();
    let temps = temps_in(&inspect.join("a"));
    assert!(hdi_force_detach(&inspect));
    assert_eq!(copied.len(), data.len(), "the file reached the drive whole");
    assert!(temps.is_empty(), "no temp file left on the drive: {temps:?}");
}

#[test]
fn an_eject_goes_ahead_when_a_mount_does_not_answer() {
    let _serial = serial();
    let Some(fx) = Fixture::new("da-eject-timeout") else { return };
    let d = Daemon::start(&fx, &mount_toml(&fx, "a", ""), LOG);
    let a = mnt(&fx, "a");
    wait_mounted(&d, &a);
    d.wait_count("'a': drive connected", 1);

    // A mount that cannot answer (stopped): the supervisor approves the
    // eject once its deadline passes, rather than holding it forever.
    let pid = d.pid_of("a");
    unsafe { libc::kill(pid, libc::SIGSTOP) };
    let t0 = Instant::now();
    let detached = fx.detach();
    let took = t0.elapsed();
    unsafe { libc::kill(pid, libc::SIGCONT) };
    assert!(detached, "the eject went ahead");
    d.wait_count("did not answer in time; the eject goes ahead", 1);
    assert!(took < Duration::from_secs(15), "approved after the deadline, not held: {took:?}");

    // Once running again, the mount learns the drive is gone and serves on.
    d.wait_count("'a': drive not available", 1);
    write(a.join("after.txt"), "x");
    assert_eq!(fs::read_to_string(a.join("after.txt")).unwrap(), "x");
}
