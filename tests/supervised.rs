// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! The child side of the supervisor protocol: `extstore mount` started with
//! `EXTSTORE_SUPERVISOR_FD`, driven by the test through a socketpair (no
//! real supervisor), and the exit codes a supervisor relies on.
//!
//! Drives are the per-test disk images from `common`; nothing outside
//! `testdata/` is touched.

mod common;

use std::fs;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use common::{BIN, Fixture, is_mounted, wait_for, write};

/// Stats every 200 ms instead of 10 s (the fixture takes env values as paths).
fn fast_stats() -> [(&'static str, &'static Path); 1] {
    [("EXTSTORE_STATS_INTERVAL_MS", Path::new("200"))]
}

fn child_log(fx: &Fixture) -> String {
    fs::read_to_string(fx.state.join("extstore.log")).unwrap_or_default()
}

#[test]
fn ready_drive_and_stats() {
    let Some(mut fx) = Fixture::new("sup-ready") else { return };
    let mut sup = fx.start_supervised(&["--max-local", "50M"], &fast_stats());

    let ready = sup.expect("ready");
    assert_eq!(ready["mountpoint"], fx.mnt.canonicalize().unwrap().to_str().unwrap());
    assert_eq!(ready["external_uuid"], fx.drive_uuid().as_str());
    sup.expect_drive(true);
    let stats = sup.expect("stats");
    assert!(stats["journal_pending"].is_u64(), "{stats}");
    let stats = sized_stats(&mut sup);
    assert!(stats["local_files"].is_u64(), "{stats}");

    // Presence changes are reported as they happen.
    write(fx.mnt.join("a.txt"), "a\n");
    fx.wait_drained();
    fx.unplug();
    sup.expect_drive(false);
    fx.plug();
    sup.expect_drive(true);
    assert!(fx.stop(), "mount exits after an outside umount");
}

/// The next `stats` that carries the local size (the first ones may come
/// before the mount has counted it).
fn sized_stats(sup: &mut common::Supervisor) -> serde_json::Value {
    for _ in 0..50 {
        let s = sup.expect("stats");
        if s["local_bytes"].is_u64() {
            return s;
        }
    }
    panic!("no stats with local_bytes");
}

#[test]
fn stats_report_the_size_without_a_limit_too() {
    let Some(mut fx) = Fixture::new("sup-nolimit") else { return };
    fs::write(fx.local.join("before"), vec![1u8; 100_000]).unwrap();
    let mut sup = fx.start_supervised(&[], &fast_stats());
    sup.expect("ready");
    let stats = sized_stats(&mut sup);
    assert_eq!(stats["local_files"], 1, "{stats}");
    assert!(stats["local_bytes"].as_u64().unwrap() >= 100_000, "{stats}");
}

#[test]
fn stop_unmounts_and_exits_zero() {
    let Some(mut fx) = Fixture::new("sup-stop") else { return };
    let mut sup = fx.start_supervised(&[], &[]);
    sup.expect("ready");
    write(fx.mnt.join("keep.txt"), "kept\n");

    sup.send(r#"{"msg":"stop"}"#);
    let status = fx.wait_status(Duration::from_secs(15)).expect("mount exits after stop");
    assert_eq!(status.code(), Some(0), "{}", fx.log_text());
    assert!(!is_mounted(&fx.mnt));
    // The data stays in the internal copy, as after any unmount.
    assert_eq!(fs::read_to_string(fx.local.join("keep.txt")).unwrap(), "kept\n");
}

#[test]
fn stop_while_busy_says_busy_then_succeeds() {
    let Some(mut fx) = Fixture::new("sup-busy") else { return };
    let mut sup = fx.start_supervised(&[], &[]);
    sup.expect("ready");
    write(fx.mnt.join("open.txt"), "x\n");
    let held = fs::File::open(fx.mnt.join("open.txt")).unwrap();

    sup.send(r#"{"msg":"stop"}"#);
    let reply = sup.expect_any(&["busy", "ok"]);
    assert_eq!(reply["msg"], "busy", "a held file keeps the mount busy");
    assert!(is_mounted(&fx.mnt), "still mounted after a busy stop");
    assert_eq!(fs::read_to_string(fx.mnt.join("open.txt")).unwrap(), "x\n", "and still serving");

    drop(held);
    // Something else (e.g. Spotlight) may hold it for a moment: retry.
    let stopped = wait_for(Duration::from_secs(15), || {
        sup.send(r#"{"msg":"stop"}"#);
        fx.wait_status(Duration::from_secs(1)).is_some_and(|s| s.code() == Some(0))
    });
    assert!(stopped, "stop succeeds once the file is closed\n{}", fx.log_text());
}

#[test]
fn unknown_message_is_answered_and_ignored() {
    let Some(mut fx) = Fixture::new("sup-unknown") else { return };
    let mut sup = fx.start_supervised(&[], &[]);
    sup.expect("ready");
    sup.send(r#"{"msg":"from-the-future","x":1}"#);
    let e = sup.expect("error");
    assert!(e["message"].as_str().unwrap().contains("not understood"), "{e}");
    sup.send("not json at all");
    sup.expect("error");
    write(fx.mnt.join("still.txt"), "fine\n");
    assert_eq!(fs::read_to_string(fx.mnt.join("still.txt")).unwrap(), "fine\n");
}

#[test]
fn supervisor_gone_unmounts_and_logs_to_own_file() {
    let Some(mut fx) = Fixture::new("sup-eof") else { return };
    let mut sup = fx.start_supervised(&[], &[]);
    sup.expect("ready");
    sup.close();

    let status = fx.wait_status(Duration::from_secs(15)).expect("mount exits when the supervisor goes away");
    assert_eq!(status.code(), Some(0));
    assert!(!is_mounted(&fx.mnt));
    let own = child_log(&fx);
    assert!(own.contains("the supervisor went away"), "child logs to state/extstore.log after EOF:\n{own}");
}

#[test]
fn supervisor_gone_while_busy_keeps_serving_until_free() {
    let Some(mut fx) = Fixture::new("sup-eof-busy") else { return };
    let mut sup = fx.start_supervised(&[], &[]);
    sup.expect("ready");
    write(fx.mnt.join("open.txt"), "x\n");
    let held = fs::File::open(fx.mnt.join("open.txt")).unwrap();
    sup.close();

    assert!(
        wait_for(Duration::from_secs(10), || child_log(&fx).contains("mount is busy")),
        "busy unmount noticed\n{}",
        child_log(&fx)
    );
    assert!(fx.daemon_alive() && is_mounted(&fx.mnt));
    write(fx.mnt.join("later.txt"), "still served\n");
    assert_eq!(fs::read_to_string(fx.mnt.join("later.txt")).unwrap(), "still served\n");

    drop(held);
    let status = fx.wait_status(Duration::from_secs(30)).expect("unmounts once the file is closed");
    assert_eq!(status.code(), Some(0), "{}", child_log(&fx));
}

#[test]
fn no_supervisor_variable_means_no_change() {
    let Some(mut fx) = Fixture::new("sup-none") else { return };
    fx.start();
    write(fx.mnt.join("x.txt"), "x\n");
    assert!(!fx.log_text().contains("supervisor"), "{}", fx.log_text());
    assert!(fx.stop());
}

fn run_mount(fx: &Fixture, mountpoint: &Path) -> std::process::ExitStatus {
    Command::new(BIN)
        .args(["--name", "test", "--local"])
        .arg(&fx.local)
        .arg("--state")
        .arg(&fx.state)
        .arg("--external")
        .arg(fx.ext())
        .arg("-f")
        .arg(mountpoint)
        .env("RUST_LOG", "warn")
        .output()
        .expect("run extstore")
        .status
}

#[test]
fn exit_code_78_for_unknown_non_empty_mount_point() {
    let Some(fx) = Fixture::new("sup-exit78") else { return };
    let mp = fx.root.join("full");
    fs::create_dir_all(&mp).unwrap();
    write(mp.join("someone-elses.txt"), "x\n");
    assert_eq!(run_mount(&fx, &mp).code(), Some(78));
    assert_eq!(run_mount(&fx, &fx.root.join("missing")).code(), Some(78), "missing mount point");
}

#[test]
fn exit_code_75_when_already_mounted() {
    let Some(mut fx) = Fixture::new("sup-exit75") else { return };
    fx.start();
    let mnt = fx.mnt.clone();
    assert_eq!(run_mount(&fx, &mnt).code(), Some(75));
    assert!(fx.stop());
}

#[test]
fn bad_supervisor_fd_is_a_config_error() {
    let Some(fx) = Fixture::new("sup-badfd") else { return };
    let status = Command::new(BIN)
        .args(["--name", "test", "--local"])
        .arg(&fx.local)
        .arg("--state")
        .arg(&fx.state)
        .arg("-f")
        .arg(&fx.mnt)
        .env("EXTSTORE_SUPERVISOR_FD", "57")
        .env("RUST_LOG", "warn")
        .output()
        .expect("run extstore")
        .status;
    assert_eq!(status.code(), Some(78));
    assert!(!is_mounted(&fx.mnt));
}
