// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Copying in from the drive and writing back over it, for entries other
//! than plain files: symlinks and folders that only exist on the drive,
//! renames into folders the drive does not have yet, and local entries
//! whose type differs from what the drive holds under the same name.

mod common;

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;

use common::{Fixture, WRITEBACK, try_read, wait_for, write};

fn cli(fx: &Fixture, args: &[&str]) -> (bool, String) {
    let mut full: Vec<&str> = args.to_vec();
    let state = fx.state.to_str().unwrap().to_string();
    full.insert(1, "--state");
    full.insert(2, &state);
    let o = fx.cli(&full);
    (o.status.success(), String::from_utf8_lossy(&o.stderr).into_owned())
}

fn link_target(p: &Path) -> Option<String> {
    fs::read_link(p).ok().map(|t| t.to_string_lossy().into_owned())
}

fn is_dir(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_dir())
}

fn is_file(p: &Path) -> bool {
    fs::symlink_metadata(p).is_ok_and(|m| m.is_file())
}

#[test]
fn pinning_copies_in_symlinks_and_empty_folders() {
    let Some(mut fx) = Fixture::new("copyin-pin-links") else { return };
    let e = fx.ext();
    fs::create_dir_all(e.join("tool/bin")).unwrap();
    fs::create_dir_all(e.join("tool/empty")).unwrap();
    write(e.join("tool/bin/real"), "real\n");
    symlink("real", e.join("tool/bin/rel")).unwrap();
    symlink("/nonexistent/target", e.join("tool/dangling")).unwrap();
    fx.start();

    let (ok, err) = cli(&fx, &["pin", fx.mnt.join("tool").to_str().unwrap()]);
    assert!(ok, "{err}");
    let l = fx.local.clone();
    assert!(
        wait_for(WRITEBACK, || link_target(&l.join("tool/bin/rel")).as_deref() == Some("real")
            && link_target(&l.join("tool/dangling")).as_deref() == Some("/nonexistent/target")
            && is_dir(&l.join("tool/empty"))
            && try_read(l.join("tool/bin/real")).as_deref() == Some(b"real\n")),
        "symlinks, a dangling one included, and an empty folder copied in\n{}",
        fx.log_text()
    );

    // Usable without the drive.
    fx.unplug();
    let m = fx.mnt.clone();
    assert_eq!(link_target(&m.join("tool/bin/rel")).as_deref(), Some("real"));
    assert_eq!(fs::read_to_string(m.join("tool/bin/rel")).unwrap(), "real\n", "followed through the mount");
    assert_eq!(link_target(&m.join("tool/dangling")).as_deref(), Some("/nonexistent/target"));
    assert!(is_dir(&m.join("tool/empty")));
    assert!(fx.stop());
}

#[test]
fn swapping_with_a_drive_only_symlink() {
    let Some(mut fx) = Fixture::new("copyin-swap-link") else { return };
    symlink("somewhere", fx.ext().join("dl")).unwrap();
    fx.start();
    let m = fx.mnt.clone();
    write(m.join("x"), "x\n");
    fx.wait_drained();

    swap(&m.join("x"), &m.join("dl"));
    assert_eq!(link_target(&m.join("x")).as_deref(), Some("somewhere"), "the link took the file's name");
    assert_eq!(fs::read_to_string(m.join("dl")).unwrap(), "x\n");
    assert_eq!(link_target(&fx.local.join("x")).as_deref(), Some("somewhere"), "copied in to be swapped");

    let e = fx.ext();
    assert!(
        wait_for(WRITEBACK, || link_target(&e.join("x")).as_deref() == Some("somewhere")
            && try_read(e.join("dl")).as_deref() == Some(b"x\n")),
        "both names written back\n{}",
        fx.log_text()
    );
    assert!(fx.stop());
}

fn swap(a: &Path, b: &Path) {
    unsafe extern "C" {
        fn renamex_np(
            from: *const std::os::raw::c_char,
            to: *const std::os::raw::c_char,
            flags: std::os::raw::c_uint,
        ) -> std::os::raw::c_int;
    }
    let c = |p: &Path| std::ffi::CString::new(p.to_str().unwrap()).unwrap();
    let rc = unsafe { renamex_np(c(a).as_ptr(), c(b).as_ptr(), 0x2) };
    assert_eq!(rc, 0, "swap: {}", std::io::Error::last_os_error());
}

#[test]
fn renaming_into_a_folder_the_drive_does_not_have_yet() {
    let Some(mut fx) = Fixture::new("copyin-rename-newdir") else { return };
    write(fx.ext().join("e"), "from the drive\n");
    // Hold the first copy for a few seconds, so the new folder's own
    // write-back is still queued when the rename happens.
    fx.start_env(&[], &[("EXTSTORE_TEST_WRITEBACK_PAUSE_MS", Path::new("3000"))]);
    let m = fx.mnt.clone();
    write(m.join("blocker"), "b");
    fx.wait_log("applying push /blocker");
    fs::create_dir_all(m.join("new/deeper")).unwrap();
    fs::rename(m.join("e"), m.join("new/deeper/e")).unwrap();

    let e = fx.ext();
    assert_eq!(
        try_read(e.join("new/deeper/e")).as_deref(),
        Some(&b"from the drive\n"[..]),
        "renamed on the drive at once, its new parents made there\n{}",
        fx.log_text()
    );
    assert!(!e.join("e").exists());
    assert!(!fx.local.join("new/deeper/e").exists(), "not copied in just to be renamed");
    assert_eq!(fs::read_to_string(m.join("new/deeper/e")).unwrap(), "from the drive\n");
    fx.wait_drained();
    assert!(is_dir(&e.join("new/deeper")));
    assert!(fx.stop());
}

#[test]
fn local_entries_of_another_type_replace_the_drives() {
    let Some(mut fx) = Fixture::new("copyin-type-change") else { return };
    fx.start();
    let m = fx.mnt.clone();
    let e = fx.ext();
    // Made through the mount, so each has a local copy and is on the drive.
    write(m.join("f"), "file\n");
    fs::create_dir_all(m.join("d/sub")).unwrap();
    write(m.join("d/sub/in"), "in\n");
    symlink("a", m.join("l")).unwrap();
    write(m.join("p"), "parent was a file\n");
    fx.wait_drained();
    assert_eq!(link_target(&e.join("l")).as_deref(), Some("a"));

    // Changed while the drive is away, so every change is queued: on replug
    // each new entry meets one of another type on the drive.
    fx.unplug();
    let _ = fs::remove_file(m.join("f"));
    let _ = fs::remove_dir_all(m.join("d"));
    let _ = fs::remove_file(m.join("l"));
    let _ = fs::remove_file(m.join("p"));
    fs::create_dir(m.join("f")).unwrap();
    write(m.join("f/child"), "child\n");
    write(m.join("d"), "now a file\n");
    symlink("b", m.join("l")).unwrap();
    fs::create_dir(m.join("p")).unwrap();
    write(m.join("p/q"), "q\n");

    fx.plug();
    fx.wait_drained();
    assert!(is_dir(&e.join("f")), "file replaced by a folder\n{}", fx.log_text());
    assert_eq!(try_read(e.join("f/child")).as_deref(), Some(&b"child\n"[..]));
    assert!(is_file(&e.join("d")), "folder replaced by a file");
    assert_eq!(try_read(e.join("d")).as_deref(), Some(&b"now a file\n"[..]));
    assert_eq!(link_target(&e.join("l")).as_deref(), Some("b"), "symlink retargeted");
    assert_eq!(try_read(e.join("p/q")).as_deref(), Some(&b"q\n"[..]), "parent replaced by a folder");
    assert!(fx.stop());
}

#[test]
fn retargeting_a_symlink_while_the_drive_is_connected() {
    let Some(mut fx) = Fixture::new("copyin-retarget") else { return };
    fx.start();
    let m = fx.mnt.clone();
    let e = fx.ext();
    symlink("one", m.join("l")).unwrap();
    assert!(wait_for(WRITEBACK, || link_target(&e.join("l")).as_deref() == Some("one")));
    // ln -sfh: replace the link in place, as a single rename over it.
    symlink("two", m.join(".l.tmp")).unwrap();
    fs::rename(m.join(".l.tmp"), m.join("l")).unwrap();
    assert!(
        wait_for(WRITEBACK, || link_target(&e.join("l")).as_deref() == Some("two")),
        "new target on the drive\n{}",
        fx.log_text()
    );
    // Changing only the link's own mode is pushed as the same link again.
    let _ = std::process::Command::new("/bin/chmod").args(["-h", "700"]).arg(m.join("l")).status();
    fx.wait_drained();
    assert_eq!(link_target(&e.join("l")).as_deref(), Some("two"));
    assert!(fx.stop());
}
