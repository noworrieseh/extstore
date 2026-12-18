// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Special files, `statfs`, volume boundaries and a full internal drive.

mod common;

use std::ffi::CString;
use std::fs;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
use std::process::Command;

use common::{Fixture, hdi_attach, write};

fn c(p: &Path) -> CString {
    CString::new(p.as_os_str().as_bytes()).unwrap()
}

fn statfs(p: &Path) -> libc::statfs {
    let mut s: libc::statfs = unsafe { std::mem::zeroed() };
    assert_eq!(unsafe { libc::statfs(c(p).as_ptr(), &mut s) }, 0, "statfs {}", p.display());
    s
}

#[test]
fn fifos_are_created_locally_and_not_written_back() {
    let Some(mut fx) = Fixture::new("edge-fifo") else { return };
    fx.start();
    let p = fx.mnt.join("fifo");
    assert_eq!(unsafe { libc::mkfifo(c(&p).as_ptr(), 0o644) }, 0, "{}", std::io::Error::last_os_error());
    assert!(fs::symlink_metadata(&p).unwrap().file_type().is_fifo());
    assert!(fs::symlink_metadata(fx.local.join("fifo")).unwrap().file_type().is_fifo());
    write(fx.mnt.join("after"), "x"); // a later change, to know write-back has run
    fx.wait_drained();
    assert!(fx.ext().join("after").exists());
    assert!(!fx.ext().join("fifo").exists(), "FIFOs are not copied to the drive");
    fx.unplug();
    assert!(fs::symlink_metadata(&p).unwrap().file_type().is_fifo(), "still there without the drive");
    assert!(fx.stop());
}

#[test]
fn statfs_reports_the_internal_drive() {
    let Some(mut fx) = Fixture::new("edge-statfs") else { return };
    fx.start();
    let (m, l) = (statfs(&fx.mnt), statfs(&fx.local));
    assert!(m.f_blocks > 0 && m.f_bsize > 0);
    assert_eq!((m.f_blocks, m.f_bsize), (l.f_blocks, l.f_bsize), "size of the volume writes land on");
    let e = statfs(&fx.ext());
    assert_ne!(m.f_blocks, e.f_blocks, "not the drive's");
    assert!(fx.stop());
}

#[test]
fn setup_refuses_to_move_contents_across_volumes() {
    let Some(fx) = Fixture::new("edge-volumes") else { return };
    // A folder on the test drive's volume, while the internal copy would be
    // under the (fake) home on the internal disk: moving means copying.
    let mp = fx.drive.join("elsewhere");
    fs::create_dir_all(&mp).unwrap();
    write(mp.join("keep.txt"), "keep");
    let ext = fx.drive.join("ext");
    fs::create_dir_all(&ext).unwrap();
    let out = fx.cli(&["add", "--no-start", "--external", ext.to_str().unwrap(), mp.to_str().unwrap()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success() && err.contains("different volumes"), "{err}");
    assert_eq!(fs::read_to_string(mp.join("keep.txt")).unwrap(), "keep", "nothing moved");
    let config = fx.home.join("Library/Application Support/extstore/config.toml");
    assert!(fs::read_to_string(config).unwrap_or_default().is_empty(), "not added to the config");
}

#[test]
fn a_full_internal_drive_fails_writes_cleanly() {
    let Some(mut fx) = Fixture::new("edge-full") else { return };
    // A small volume stands in for the internal drive.
    let image = fx.root.join("small.sparseimage");
    let vol = fx.root.join("small");
    fs::create_dir_all(&vol).unwrap();
    assert!(
        Command::new("/usr/bin/hdiutil")
            .args(["create", "-quiet", "-size", "16m", "-type", "SPARSE", "-fs", "HFS+", "-volname", "Small"])
            .arg(&image)
            .status()
            .unwrap()
            .success()
    );
    assert!(hdi_attach(&vol, &image));
    let local = vol.join("local");
    fs::create_dir_all(&local).unwrap();
    let (state, ext, mnt, log) = (fx.state.clone(), fx.ext(), fx.mnt.clone(), fx.log.clone());
    fx.start_at(
        &mnt,
        &[
            "--name",
            "test",
            "--local",
            local.to_str().unwrap(),
            "--state",
            state.to_str().unwrap(),
            "--external",
            ext.to_str().unwrap(),
        ],
        &[],
        &log,
    );
    write(mnt.join("small.txt"), "small");

    let big = vec![7u8; 1 << 20];
    let mut f = fs::File::create(mnt.join("big")).unwrap();
    let mut err = None;
    for _ in 0..64 {
        if let Err(e) = f.write_all(&big).and_then(|_| f.sync_all()) {
            err = Some(e);
            break;
        }
    }
    drop(f);
    let err = err.expect("writing 64 MB to a 16 MB internal drive must fail");
    assert_eq!(err.raw_os_error(), Some(libc::ENOSPC), "{err}");

    assert!(fx.daemon_alive(), "the mount survives a full drive");
    assert_eq!(fs::read_to_string(mnt.join("small.txt")).unwrap(), "small");
    fs::remove_file(mnt.join("big")).unwrap();
    write(mnt.join("again.txt"), "room again");
    assert_eq!(fs::read_to_string(mnt.join("again.txt")).unwrap(), "room again");
    fx.wait_drained();
    assert_eq!(fs::read_to_string(ext.join("again.txt")).unwrap(), "room again");
    assert!(!ext.join("big").exists(), "the failed file never reached the drive");
    assert!(fx.stop());
}
