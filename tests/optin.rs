//! Tests that need something from the machine beyond macFUSE, so they only
//! run when asked:
//!
//! * `EXTSTORE_TEST_FSKIT=1`: macFUSE's FSKit backend (`-o backend=fskit`);
//!   the macFUSE file system extension must be enabled in System Settings →
//!   General → Login Items & Extensions.
//! * `EXTSTORE_TEST_LAUNCHD=1`: a real LaunchAgent, loaded into your launchd
//!   session for the duration of the test under a unique label
//!   (`local.extstore.extstore-test-PID`) and booted out afterwards. Its
//!   plist, mount point, data and state all live in `testdata/`.

mod common;

use std::fs;
use std::path::Path;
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
    let name = format!("extstore-test-{}", std::process::id());
    let label = format!("local.extstore.{name}");
    let _guard = Bootout(label.clone());
    let mp = fx.root.join("agent-mnt");
    fs::create_dir_all(&mp).unwrap();
    let (local, state, ext) = (fx.local.clone(), fx.state.clone(), fx.ext());
    let s = |p: &Path| p.to_str().unwrap().to_string();
    let out = fx.cli(&[
        "setup", "--name", &name, "--local", &s(&local), "--state", &s(&state), "--external", &s(&ext), &s(&mp),
    ]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let log = || fs::read_to_string(state.join("extstore.log")).unwrap_or_default();
    let mounted = || is_mounted(&mp) && fs::read_dir(&mp).is_ok();

    assert!(wait_for(Duration::from_secs(20), mounted), "launchd mounted it\n{}", log());
    write(mp.join("a.txt"), "a\n");
    assert!(wait_for(WRITEBACK, || try_read(ext.join("a.txt")).as_deref() == Some(&b"a\n"[..])), "{}", log());

    // A crash: launchd starts it again, and the dead mount is cleared.
    let pid = job_pid(&label).expect("agent running");
    unsafe { libc::kill(pid, libc::SIGKILL) };
    assert!(
        wait_for(Duration::from_secs(30), || job_pid(&label).is_some_and(|p| p != pid) && mounted()),
        "restarted after a crash\n{}",
        log()
    );
    assert_eq!(read(mp.join("a.txt")), "a\n");

    // A clean unmount: the daemon exits 0 and launchd leaves it stopped.
    assert!(Command::new("/sbin/umount").arg(&mp).status().unwrap().success());
    assert!(
        wait_for(Duration::from_secs(10), || job(&label).is_some_and(|j| !j.contains("pid = ") && j.contains("last exit code = 0"))),
        "stopped after unmount: {:?}",
        job(&label)
    );
    assert!(!is_mounted(&mp), "not restarted after a clean unmount");

    let out = fx.cli(&["remove", &name]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    assert!(job(&label).is_none(), "booted out");
}
