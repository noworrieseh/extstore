// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Behaviour with a fake external drive (a disk image under testdata/)
//! being connected, disconnected, force-ejected and swapped.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::Command;

use common::{Fixture, WRITEBACK, listing, read, wait_for, write};

/// Seed both trees with a known layout.
fn seed(fx: &Fixture) {
    let ext = fx.ext();
    fs::create_dir_all(ext.join("models/m1")).unwrap();
    fs::create_dir_all(ext.join("shared")).unwrap();
    fs::create_dir_all(fx.local.join("shared")).unwrap();
    write(ext.join("ext-only.txt"), "ext-only\n");
    write(ext.join("both.txt"), "ext-version\n");
    write(fx.local.join("both.txt"), "local-version\n");
    write(fx.local.join("local-only.txt"), "local-only\n");
    let blob: Vec<u8> = (0..4 << 20).map(|i: u32| (i.wrapping_mul(2_654_435_761) >> 13) as u8).collect();
    fs::write(ext.join("models/m1/blob.bin"), &blob).unwrap();
    write(ext.join("shared/e.txt"), "e\n");
    write(fx.local.join("shared/l.txt"), "l\n");
    write(ext.join("shared/victim.txt"), "victim\n");
}

fn xattr_get(p: &std::path::Path, name: &str) -> Option<String> {
    let out = Command::new("/usr/bin/xattr").args(["-p", name]).arg(p).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

#[test]
fn connected_drive_semantics() {
    let Some(mut fx) = Fixture::new("connected") else { return };
    seed(&fx);
    fx.start();
    let (m, ext, local) = (fx.mnt.clone(), fx.ext(), fx.local.clone());

    assert_eq!(listing(&m), "both.txt ext-only.txt local-only.txt models shared", "merged root listing");
    assert_eq!(read(m.join("both.txt")), "local-version\n", "local copy wins");
    assert_eq!(read(m.join("ext-only.txt")), "ext-only\n", "external-only file readable");
    assert_eq!(
        fs::read(m.join("models/m1/blob.bin")).unwrap(),
        fs::read(ext.join("models/m1/blob.bin")).unwrap(),
        "large external file intact"
    );
    assert_eq!(listing(m.join("shared")), "e.txt l.txt victim.txt", "merged subdirectory");
    assert!(!local.join("ext-only.txt").exists(), "reading must not copy up");

    // Appending changes contents: copy up, external copy untouched.
    {
        use std::io::Write;
        let mut f = fs::OpenOptions::new().append(true).open(m.join("ext-only.txt")).unwrap();
        f.write_all(b"more\n").unwrap();
    }
    assert_eq!(read(local.join("ext-only.txt")), "ext-only\nmore\n", "append copies up");
    assert!(
        wait_for(WRITEBACK, || read(ext.join("ext-only.txt")) == "ext-only\nmore\n"),
        "appended file written back to the drive"
    );

    write(m.join("models/m1/new.txt"), "new\n");
    assert!(local.join("models/m1/new.txt").is_file(), "new file in external-only dir lands locally");
    assert!(wait_for(WRITEBACK, || ext.join("models/m1/new.txt").is_file()), "and is written back");

    // Metadata changes on external-only entries happen in place.
    fs::set_permissions(m.join("shared/e.txt"), fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(fs::metadata(ext.join("shared/e.txt")).unwrap().permissions().mode() & 0o777, 0o600, "chmod in place");
    assert!(
        Command::new("/usr/bin/xattr")
            .args(["-w", "user.tag", "hello"])
            .arg(m.join("shared/e.txt"))
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(xattr_get(&ext.join("shared/e.txt"), "user.tag").as_deref(), Some("hello"), "xattr in place");
    assert!(!local.join("shared/e.txt").exists(), "metadata changes must not copy up");

    // Truncating to zero copies up as an empty file without copying data.
    write(ext.join("shared/trunc.txt"), "keep\n");
    fs::File::create(m.join("shared/trunc.txt")).unwrap();
    assert_eq!(fs::metadata(local.join("shared/trunc.txt")).unwrap().len(), 0, "truncate copies up empty");
    assert!(
        wait_for(WRITEBACK, || fs::metadata(ext.join("shared/trunc.txt")).map(|m| m.len() == 0).unwrap_or(false)),
        "truncation written back"
    );

    fs::remove_file(m.join("shared/victim.txt")).unwrap();
    assert!(!ext.join("shared/victim.txt").exists(), "unlink removes external copy");
    assert!(!m.join("shared/victim.txt").exists());

    write(ext.join("shared/rename-me.txt"), "r\n");
    fs::rename(m.join("shared/rename-me.txt"), m.join("shared/renamed.txt")).unwrap();
    assert!(ext.join("shared/renamed.txt").is_file(), "rename applied on the drive");
    assert!(!ext.join("shared/rename-me.txt").exists());
    assert!(!local.join("shared/renamed.txt").exists(), "rename must not copy up");

    fs::create_dir(ext.join("emptyish")).unwrap();
    write(ext.join("emptyish/f"), "x");
    assert!(fs::remove_dir(m.join("emptyish")).is_err(), "rmdir of non-empty merged dir refused");
    assert!(ext.join("emptyish").is_dir());

    assert!(fx.stop(), "daemon exits after unmount");
}

#[test]
fn unplug_and_replug() {
    let Some(mut fx) = Fixture::new("unplug") else { return };
    seed(&fx);
    fx.start();
    let (m, local) = (fx.mnt.clone(), fx.local.clone());
    assert_eq!(read(m.join("ext-only.txt")), "ext-only\n");

    fx.unplug();
    assert_eq!(listing(&m), listing(&local), "only local entries visible while unplugged");
    let err = fs::read(m.join("ext-only.txt")).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "external-only file is a cache miss (ENOENT)");
    assert_eq!(read(m.join("both.txt")), "local-version\n", "local files still readable");

    write(m.join("offline.txt"), "offline\n");
    assert_eq!(read(local.join("offline.txt")), "offline\n", "write while unplugged lands locally");
    fs::create_dir_all(m.join("newdir/sub")).unwrap();
    write(m.join("newdir/sub/f.txt"), "deep\n");
    assert!(local.join("newdir/sub/f.txt").is_file(), "mkdir -p while unplugged");
    assert!(fx.daemon_alive(), "daemon survives unplug");

    fx.plug();
    assert_eq!(read(m.join("ext-only.txt")), "ext-only\n", "external entries return");
    assert_eq!(read(m.join("offline.txt")), "offline\n", "offline write still present");
    assert_eq!(
        listing(&m),
        "both.txt ext-only.txt local-only.txt models newdir offline.txt shared",
        "merged listing after replug"
    );
    let ext = fx.ext();
    assert!(
        wait_for(WRITEBACK, || {
            std::fs::read_to_string(ext.join("offline.txt")).ok().as_deref() == Some("offline\n")
                && std::fs::read_to_string(ext.join("newdir/sub/f.txt")).ok().as_deref() == Some("deep\n")
        }),
        "offline writes reach the drive after replug"
    );
    assert!(fx.stop());
}

#[test]
fn forced_eject_with_open_file() {
    let Some(mut fx) = Fixture::new("forced-eject") else { return };
    seed(&fx);
    fx.start();
    let m = fx.mnt.clone();

    let held = fs::File::open(m.join("models/m1/blob.bin")).unwrap();
    assert!(!fx.try_detach_once(), "normal eject refused while a file on the drive is open");
    let lost = fx.log_count(common::DRIVE_LOST);
    assert!(fx.force_detach(), "forced eject");

    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; 65536];
    assert!(held.read_at(&mut buf, 0).is_err(), "read on the orphaned handle fails");
    drop(held);

    assert!(fx.daemon_alive(), "mount survives forced eject");
    assert_eq!(read(m.join("both.txt")), "local-version\n");
    fx.wait_log_after(common::DRIVE_LOST, lost);
    assert!(!m.join("models/m1/blob.bin").exists(), "external file gone after forced eject");
    assert!(fx.stop());
}

#[test]
fn other_volume_at_drive_path_is_ignored() {
    let Some(mut fx) = Fixture::new("impostor") else { return };
    seed(&fx);
    let impostor = fx.root.join("impostor.sparseimage");
    fx.create_image(&impostor);
    let real_uuid = fx.drive_uuid();

    fx.start();
    let m = fx.mnt.clone();
    assert_eq!(read(fx.state.join("external-uuid")).trim(), real_uuid, "drive's volume UUID remembered in state dir");

    // Swap in another volume at the same mount point.
    fx.unplug();
    assert!(fx.attach(&impostor));
    fs::create_dir_all(fx.ext()).unwrap();
    write(fx.ext().join("impostor.txt"), "impostor\n");
    fx.wait_log("is not the expected");
    assert!(!m.join("impostor.txt").exists(), "impostor content not visible");
    assert!(fx.log_text().contains("is not the expected"), "mismatch logged");

    fx.unplug();
    fx.plug();
    assert!(m.join("models/m1/blob.bin").is_file(), "real drive accepted again");
    assert!(fx.stop());

    // After a restart the remembered UUID still rules the impostor out.
    assert!(fx.detach());
    assert!(fx.attach(&impostor));
    fx.log = fx.root.join("extstore-restart.log");
    fx.start();
    fx.wait_log("is not the expected");
    assert!(!m.join("impostor.txt").exists(), "impostor ignored right after restart");
    assert!(fx.log_text().contains("is not the expected"));
    assert!(fx.stop());
}

#[test]
fn default_layout_under_home() {
    let Some(mut fx) = Fixture::new("default-layout") else { return };
    let home = fx.home.clone();
    let mp = home.join(".cache");
    fs::create_dir_all(&mp).unwrap();
    let log = fx.root.join("extstore-default.log");
    fx.start_at(&mp, &[], &[("HOME", &home)], &log);

    write(mp.join("a.txt"), "hi\n");
    let app = home.join("Library/Application Support/extstore/cache");
    let logtxt = fs::read_to_string(&log).unwrap();
    assert!(logtxt.contains("mount 'cache' at"), "name derived from ~/.cache is 'cache':\n{logtxt}");
    assert_eq!(read(app.join("data/a.txt")), "hi\n", "data lands in Application Support/extstore/cache/data");
    assert!(app.join("state").is_dir(), "state dir created");

    let tm = |p: &std::path::Path| {
        String::from_utf8_lossy(&Command::new("/usr/bin/tmutil").arg("isexcluded").arg(p).output().unwrap().stdout)
            .into_owned()
    };
    assert!(tm(&app.join("data")).contains("[Excluded]"), "data excluded from Time Machine");
    assert!(tm(&app.join("state")).contains("[Included]"), "state not excluded");
    assert!(fx.stop());
}
