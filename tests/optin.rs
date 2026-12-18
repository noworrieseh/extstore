// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Tests that need something from the machine beyond macFUSE, so they only
//! run when asked:
//!
//! * `EXTSTORE_TEST_FSKIT=1`: macFUSE's FSKit backend (`-o backend=fskit`);
//!   the macFUSE file system extension must be enabled in System Settings →
//!   General → Login Items & Extensions.
//! * `EXTSTORE_TEST_LAUNCHD=1`: a real LaunchAgent for the supervisor,
//!   loaded into your launchd session for the duration of the test under a
//!   label of its own (`local.extstore.test-optin-launchd`, never the real
//!   `local.extstore`) and booted out afterwards. Its plist, config, mount
//!   point, data and logs all live in `testdata/`; the drive is a disk image.

mod common;

use std::fs;
use std::process::Command;
use std::time::Duration;

use common::{Fixture, WRITEBACK, is_mounted, read, try_read, wait_for, write};

fn wanted(var: &str, name: &str) -> bool {
    let on = std::env::var(var).is_ok_and(|v| v == "1");
    if !on {
        eprintln!("skipping {name}: set {var}=1 to run it");
    }
    on
}

#[test]
fn fskit_backend() {
    if !wanted("EXTSTORE_TEST_FSKIT", "fskit_backend") {
        return;
    }
    let Some(mut fx) = Fixture::new("optin-fskit") else { return };
    write(fx.ext().join("on-drive.txt"), "drive\n");
    fx.start_with(&["-o", "backend=fskit"]);
    let m = fx.mnt.clone();
    write(m.join("local.txt"), "local\n");
    assert_eq!(read(m.join("on-drive.txt")), "drive\n");
    fx.wait_drained();
    assert_eq!(read(fx.ext().join("local.txt")), "local\n");
    fx.unplug();
    assert_eq!(read(m.join("local.txt")), "local\n");
    assert!(fs::read(m.join("on-drive.txt")).is_err());
    fx.plug();
    assert!(wait_for(WRITEBACK, || try_read(m.join("on-drive.txt")).is_some()));
    assert!(fx.stop());
}

fn uid() -> u32 {
    unsafe { libc::getuid() }
}

/// `launchctl print` of the job, if it is loaded.
fn job(label: &str) -> Option<String> {
    let out = Command::new("/bin/launchctl").arg("print").arg(format!("gui/{}/{label}", uid())).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

fn job_pid(label: &str) -> Option<i32> {
    job(label)?.lines().find_map(|l| l.trim().strip_prefix("pid = ")?.parse().ok())
}

/// Boots the test job out however the test ends.
struct Bootout(String);

impl Drop for Bootout {
    fn drop(&mut self) {
        let _ = Command::new("/bin/launchctl").arg("bootout").arg(format!("gui/{}/{}", uid(), self.0)).status();
    }
}

#[test]
fn launchd_agent() {
    if !wanted("EXTSTORE_TEST_LAUNCHD", "launchd_agent") {
        return;
    }
    let Some(fx) = Fixture::new("optin-launchd") else { return };
    let label = fx.agent_label();
    let _guard = Bootout(label.clone());
    let mp = fx.root.join("agent-mnt");
    let ext = fx.ext();
    let out = fx.cli(&["setup", "--external", ext.to_str().unwrap(), mp.to_str().unwrap()]);
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let support = fx.home.join("Library/Application Support/extstore");
    let log = || {
        fs::read_to_string(support.join("supervisor.log")).unwrap_or_default()
            + &fs::read_to_string(support.join("supervisor.stderr")).unwrap_or_default()
    };
    let mounted = || is_mounted(&mp) && fs::read_dir(&mp).is_ok();

    assert!(wait_for(Duration::from_secs(30), mounted), "launchd started the supervisor, which mounted it\n{}", log());
    write(mp.join("a.txt"), "a\n");
    assert!(wait_for(WRITEBACK, || try_read(ext.join("a.txt")).as_deref() == Some(&b"a\n"[..])), "{}", log());

    // The supervisor crashes: launchd starts it again, and it mounts again.
    let pid = job_pid(&label).expect("agent running");
    unsafe { libc::kill(pid, libc::SIGKILL) };
    assert!(
        wait_for(Duration::from_secs(60), || job_pid(&label).is_some_and(|p| p != pid) && mounted()),
        "restarted after a crash\n{}",
        log()
    );
    assert_eq!(read(mp.join("a.txt")), "a\n");

    // agent restart: a clean stop and start.
    let pid = job_pid(&label).expect("agent running");
    let out = fx.cli(&["agent", "restart"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(wait_for(Duration::from_secs(60), || job_pid(&label).is_some_and(|p| p != pid) && mounted()), "{}", log());

    // Uninstall: the supervisor stops every mount and the job is gone.
    let out = fx.cli(&["agent", "uninstall"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(job(&label).is_none(), "booted out");
    assert!(wait_for(Duration::from_secs(30), || !is_mounted(&mp)), "unmounted\n{}", log());
    assert!(log().contains("supervisor exiting"), "{}", log());
}
