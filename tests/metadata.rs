// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! File metadata through the mount: modification and creation times, mode
//! and owner, set on local copies and on drive-only entries, kept when a
//! file is copied in and when it is written back; and truncating a
//! drive-only file to zero.

mod common;

use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::process::Command;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{Fixture, WRITEBACK, try_read, wait_for, write};

/// 2020-01-02 03:04:05 UTC.
const T1: u64 = 1_577_934_245;
/// 2021-06-07 08:09:10 UTC.
const T2: u64 = 1_623_053_350;

fn mtime(p: &Path) -> Option<u64> {
    fs::symlink_metadata(p).ok().map(|m| m.mtime() as u64)
}

fn mode(p: &Path) -> Option<u32> {
    fs::symlink_metadata(p).ok().map(|m| m.permissions().mode() & 0o7777)
}

fn at(secs: u64) -> SystemTime {
    UNIX_EPOCH + Duration::from_secs(secs)
}

/// Set `p`'s modification time by path (utimensat), as `touch` does; no
/// file handle is opened, so a drive-only file is not copied in.
fn touch(p: &Path, secs: u64) {
    let stamp = match secs {
        T1 => "202001020304.05",
        T2 => "202106070809.10",
        _ => panic!("no stamp for {secs}"),
    };
    let st = Command::new("/usr/bin/touch").env("TZ", "UTC").args(["-h", "-t", stamp]).arg(p).status().unwrap();
    assert!(st.success(), "touch {}", p.display());
}

/// A group the user belongs to other than their primary one.
fn other_group(primary: u32) -> Option<u32> {
    let out = Command::new("/usr/bin/id").arg("-G").output().ok()?;
    String::from_utf8_lossy(&out.stdout).split_whitespace().filter_map(|g| g.parse().ok()).find(|&g| g != primary)
}

#[test]
fn modification_times_reach_the_drive() {
    let Some(mut fx) = Fixture::new("meta-mtime") else { return };
    write(fx.ext().join("drive-only"), "d\n");
    fx.start();
    let m = fx.mnt.clone();
    let e = fx.ext();

    // A new local file: set by path, and through an open handle.
    write(m.join("a"), "a\n");
    write(m.join("b"), "b\n");
    fx.wait_drained();
    touch(&m.join("a"), T1);
    {
        let f = fs::OpenOptions::new().write(true).open(m.join("b")).unwrap();
        f.set_modified(at(T2)).unwrap();
    }
    assert_eq!(mtime(&m.join("a")), Some(T1));
    assert_eq!(mtime(&m.join("b")), Some(T2));
    assert!(
        wait_for(WRITEBACK, || mtime(&e.join("a")) == Some(T1) && mtime(&e.join("b")) == Some(T2)),
        "times written back: a {:?}, b {:?}\n{}",
        mtime(&e.join("a")),
        mtime(&e.join("b")),
        fx.log_text()
    );

    // A drive-only file is changed in place, with no local copy.
    touch(&m.join("drive-only"), T1);
    assert_eq!(mtime(&e.join("drive-only")), Some(T1));
    assert!(!fx.local.join("drive-only").exists(), "no copy just for a time");

    // A file written and dated while the drive is away keeps its date.
    fx.unplug();
    write(m.join("offline"), "o\n");
    touch(&m.join("offline"), T2);
    fx.plug();
    fx.wait_drained();
    assert_eq!(mtime(&e.join("offline")), Some(T2), "date kept through the queued copy");
    assert!(fx.stop());
}

#[test]
fn copying_in_keeps_the_drives_times_and_mode() {
    let Some(mut fx) = Fixture::new("meta-copyin") else { return };
    let ef = fx.ext().join("keep/f");
    fs::create_dir_all(ef.parent().unwrap()).unwrap();
    write(&ef, "from the drive\n");
    fs::set_permissions(&ef, fs::Permissions::from_mode(0o640)).unwrap();
    fs::OpenOptions::new().write(true).open(&ef).unwrap().set_modified(at(T1)).unwrap();
    fx.start();

    let o = fx.cli(&["pin", "--state", fx.state.to_str().unwrap(), fx.mnt.join("keep").to_str().unwrap()]);
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    let lf = fx.local.join("keep/f");
    assert!(wait_for(WRITEBACK, || lf.exists()), "copied in\n{}", fx.log_text());
    assert_eq!(mtime(&lf), Some(T1), "modification time kept");
    assert_eq!(mode(&lf), Some(0o640), "mode kept");
    assert_eq!(mtime(&fx.mnt.join("keep/f")), Some(T1));
    assert!(fx.stop());
}

#[test]
fn modes_of_local_and_drive_only_entries() {
    let Some(mut fx) = Fixture::new("meta-mode") else { return };
    fs::create_dir_all(fx.ext().join("ddir")).unwrap();
    write(fx.ext().join("dfile"), "d\n");
    fx.start();
    let m = fx.mnt.clone();
    let e = fx.ext();

    fs::create_dir(m.join("ldir")).unwrap();
    fx.wait_drained();
    fs::set_permissions(m.join("ldir"), fs::Permissions::from_mode(0o700)).unwrap();
    assert!(
        wait_for(WRITEBACK, || mode(&e.join("ldir")) == Some(0o700)),
        "a local folder's mode written back: {:?}\n{}",
        mode(&e.join("ldir")),
        fx.log_text()
    );

    for (n, want) in [("ddir", 0o750), ("dfile", 0o604)] {
        fs::set_permissions(m.join(n), fs::Permissions::from_mode(want)).unwrap();
        assert_eq!(mode(&e.join(n)), Some(want), "{n}: changed in place on the drive");
        assert_eq!(mode(&m.join(n)), Some(want));
        assert!(!fx.local.join(n).exists(), "{n}: no copy just for a mode");
    }
    assert!(fx.stop());
}

#[test]
fn owner_group_changes() {
    let Some(mut fx) = Fixture::new("meta-owner") else { return };
    fx.start();
    let m = fx.mnt.clone();
    write(m.join("f"), "f\n");
    let st = fs::metadata(m.join("f")).unwrap();
    let Some(g) = other_group(st.gid()) else {
        eprintln!("skipping: the user belongs to only one group");
        assert!(fx.stop());
        return;
    };
    // By path, and through an open handle.
    std::os::unix::fs::chown(m.join("f"), Some(st.uid()), Some(g)).unwrap();
    assert_eq!(fs::metadata(m.join("f")).unwrap().gid(), g, "group changed through the mount");
    assert_eq!(fs::metadata(fx.local.join("f")).unwrap().gid(), g, "on the local copy");
    let f = fs::File::open(m.join("f")).unwrap();
    std::os::unix::fs::fchown(&f, None, Some(st.gid())).unwrap();
    drop(f);
    assert_eq!(fs::metadata(m.join("f")).unwrap().gid(), st.gid(), "changed back through a handle");
    // To a group the user is not in: refused, as on any volume.
    assert!(std::os::unix::fs::chown(m.join("f"), None, Some(0)).is_err(), "cannot give the file to wheel");
    assert!(fx.stop());
}

/// Known gap: macFUSE's libfuse3 offers no capability for extended times,
/// and a creation date set with setattrlist(2) (`SetFile -d`) never reaches
/// the file system as a setattr: SetFile reports success and nothing
/// changes. Run with `--ignored` to check a new macFUSE.
#[test]
#[ignore = "macFUSE does not forward creation-date changes (setattrlist ATTR_CMN_CRTIME)"]
fn creation_dates() {
    if !Path::new("/usr/bin/SetFile").exists() {
        eprintln!("skipping: SetFile not installed (Xcode command line tools)");
        return;
    }
    let Some(mut fx) = Fixture::new("meta-crtime") else { return };
    write(fx.ext().join("dfile"), "d\n");
    fx.start();
    let m = fx.mnt.clone();
    write(m.join("f"), "f\n");

    // Birth time as stat(2) reports it. (GetFileInfo prints nothing for
    // files on a FUSE volume, so it cannot check this.)
    let birth = |p: &Path| {
        let o = Command::new("/usr/bin/stat").args(["-f", "%B"]).arg(p).output().unwrap();
        String::from_utf8_lossy(&o.stdout).trim().to_string()
    };
    let set = |p: &Path| {
        let o = Command::new("/usr/bin/SetFile").args(["-d", "01/02/2020 03:04:05"]).arg(p).output().unwrap();
        assert!(o.status.success(), "SetFile {}: {}", p.display(), String::from_utf8_lossy(&o.stderr));
    };
    // SetFile reads the date in local time: what it means here comes from a
    // file outside the mount.
    let reference = fx.root.join("reference");
    write(&reference, "r");
    set(&reference);
    let want = birth(&reference);
    for (p, backing) in [(m.join("f"), fx.local.join("f")), (m.join("dfile"), fx.ext().join("dfile"))] {
        set(&p);
        assert_eq!(birth(&p), want, "{}", p.display());
        assert_eq!(birth(&backing), want, "backing file of {}", p.display());
    }
    assert!(fx.stop());
}

#[test]
fn truncating_a_drive_only_file_to_zero() {
    let Some(mut fx) = Fixture::new("meta-truncate0") else { return };
    let big = vec![7u8; 4 << 20];
    fs::write(fx.ext().join("big"), &big).unwrap();
    fs::write(fx.ext().join("half"), &big).unwrap();
    fx.start();
    let m = fx.mnt.clone();

    // By path, and by opening with O_TRUNC.
    fs::OpenOptions::new().write(true).open(m.join("big")).unwrap().set_len(0).unwrap();
    drop(fs::OpenOptions::new().write(true).truncate(true).open(m.join("half")).unwrap());
    for n in ["big", "half"] {
        assert_eq!(fs::metadata(m.join(n)).unwrap().len(), 0, "{n}");
        assert_eq!(fs::metadata(fx.local.join(n)).unwrap().len(), 0, "{n}: an empty local file, not a copy");
    }
    // Truncating to a non-zero size copies the data in first.
    fs::write(fx.ext().join("part"), &big).unwrap();
    fs::OpenOptions::new().write(true).open(m.join("part")).unwrap().set_len(10).unwrap();
    assert_eq!(try_read(fx.local.join("part")).as_deref(), Some(&big[..10]));

    let e = fx.ext();
    assert!(
        wait_for(WRITEBACK, || ["big", "half"].iter().all(|n| fs::metadata(e.join(n)).is_ok_and(|md| md.len() == 0))
            && try_read(e.join("part")).as_deref() == Some(&big[..10])),
        "written back\n{}",
        fx.log_text()
    );
    assert!(fx.stop());
}
