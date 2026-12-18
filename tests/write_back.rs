// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Write-back: changes made through the mount reach the drive, now if it is
//! connected or when it comes back, and deletions/renames made while it was
//! away are applied to it (and hide its stale copies in the meantime).

mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;

use common::{Fixture, WRITEBACK, listing, read, temp_leftovers, try_read, wait_for, write};

fn append(p: &std::path::Path, s: &str) {
    let mut f = fs::OpenOptions::new().append(true).open(p).unwrap();
    f.write_all(s.as_bytes()).unwrap();
}

/// Wait for the drive's `rel` to hold `want` (None = must not exist).
fn drive_becomes(fx: &Fixture, rel: &str, want: Option<&str>) {
    let p = fx.ext().join(rel);
    let ok = wait_for(WRITEBACK, || match want {
        Some(w) => try_read(&p).as_deref() == Some(w.as_bytes()),
        None => fs::symlink_metadata(&p).is_err(),
    });
    assert!(
        ok,
        "drive {rel}: expected {want:?}, have {:?}\nlog:\n{}",
        try_read(&p).map(|v| String::from_utf8_lossy(&v).into_owned()),
        fx.log_text()
    );
}

#[test]
fn changes_reach_connected_drive() {
    let Some(mut fx) = Fixture::new("wb-connected") else { return };
    write(fx.ext().join("ext.txt"), "ext\n");
    fx.start();
    let m = fx.mnt.clone();

    write(m.join("new.txt"), "new\n");
    fs::create_dir_all(m.join("d/e")).unwrap();
    write(m.join("d/e/f.txt"), "deep\n");
    std::os::unix::fs::symlink("new.txt", m.join("link")).unwrap();
    append(&m.join("ext.txt"), "more\n");

    drive_becomes(&fx, "new.txt", Some("new\n"));
    drive_becomes(&fx, "d/e/f.txt", Some("deep\n"));
    drive_becomes(&fx, "ext.txt", Some("ext\nmore\n"));
    assert!(
        wait_for(WRITEBACK, || fs::read_link(fx.ext().join("link")).ok().as_deref()
            == Some(std::path::Path::new("new.txt"))),
        "symlink written back"
    );

    fs::set_permissions(m.join("new.txt"), fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        wait_for(WRITEBACK, || fs::metadata(fx.ext().join("new.txt"))
            .map(|md| md.permissions().mode() & 0o777 == 0o600)
            .unwrap_or(false)),
        "chmod of a local file written back"
    );

    fx.wait_drained();
    assert!(temp_leftovers(&fx.ext()).is_empty(), "no temp files left on the drive");
    assert!(fx.stop());
}

#[test]
fn file_renamed_while_open_is_written_back_under_new_name() {
    let Some(mut fx) = Fixture::new("wb-open-rename") else { return };
    fx.start();
    let m = fx.mnt.clone();
    let mut f = fs::File::create(m.join("a.txt")).unwrap();
    f.write_all(b"part1\n").unwrap();
    fs::rename(m.join("a.txt"), m.join("b.txt")).unwrap();
    f.write_all(b"part2\n").unwrap();
    drop(f);
    drive_becomes(&fx, "b.txt", Some("part1\npart2\n"));
    drive_becomes(&fx, "a.txt", None);
    assert!(fx.stop());
}

#[test]
fn offline_changes_applied_on_replug() {
    let Some(mut fx) = Fixture::new("wb-offline") else { return };
    let ext = fx.ext();
    write(ext.join("del.txt"), "del\n");
    write(ext.join("old-name.txt"), "moved\n");
    fs::create_dir_all(ext.join("tree/sub")).unwrap();
    write(ext.join("tree/a.txt"), "a\n");
    write(ext.join("tree/sub/b.txt"), "b\n"); // stays drive-only
    fx.start();
    let m = fx.mnt.clone();

    // Make local copies of some drive files so they are visible offline.
    append(&m.join("del.txt"), "x\n");
    append(&m.join("old-name.txt"), "y\n");
    append(&m.join("tree/a.txt"), "z\n");
    drive_becomes(&fx, "tree/a.txt", Some("a\nz\n"));
    fx.wait_drained();

    fx.unplug();
    write(m.join("new.txt"), "offline\n");
    fs::remove_file(m.join("del.txt")).unwrap();
    fs::rename(m.join("old-name.txt"), m.join("new-name.txt")).unwrap();
    fs::remove_dir_all(m.join("tree")).unwrap(); // sees only the local tree/a.txt
    assert!(!fx.journal_drained(), "offline changes are queued");

    fx.plug();
    // The drive's stale copies must not reappear, even before write-back.
    assert!(!m.join("del.txt").exists(), "deleted file stays deleted");
    assert!(!m.join("old-name.txt").exists(), "renamed file not visible under old name");
    assert!(!m.join("tree").exists(), "removed tree stays removed");
    assert_eq!(read(m.join("new-name.txt")), "moved\ny\n");

    drive_becomes(&fx, "new.txt", Some("offline\n"));
    drive_becomes(&fx, "del.txt", None);
    drive_becomes(&fx, "old-name.txt", None);
    drive_becomes(&fx, "new-name.txt", Some("moved\ny\n"));
    drive_becomes(&fx, "tree", None);
    fx.wait_drained();
    assert_eq!(listing(&m), "new-name.txt new.txt");
    assert!(fx.stop());
}

#[test]
fn offline_renames_of_new_entries() {
    let Some(mut fx) = Fixture::new("wb-offline-rename") else { return };
    fx.start();
    let m = fx.mnt.clone();
    fx.unplug();

    write(m.join("f"), "f\n");
    fs::rename(m.join("f"), m.join("g")).unwrap();
    fs::create_dir(m.join("d")).unwrap();
    write(m.join("d/x"), "x\n");
    fs::rename(m.join("d"), m.join("e")).unwrap();

    assert!(fx.attach(&fx.image.clone()));
    drive_becomes(&fx, "g", Some("f\n"));
    drive_becomes(&fx, "e/x", Some("x\n"));
    drive_becomes(&fx, "f", None);
    drive_becomes(&fx, "d", None);
    assert!(fx.stop());
}

#[test]
fn drive_only_dir_renamed_offline_keeps_its_contents() {
    let Some(mut fx) = Fixture::new("wb-offline-dirmove") else { return };
    fs::create_dir_all(fx.ext().join("models/big")).unwrap();
    write(fx.ext().join("models/big/weights.bin"), "weights\n");
    write(fx.ext().join("models/big/config.json"), "{}\n");
    fx.start();
    let m = fx.mnt.clone();
    // Give the directory a local copy (e.g. a tool wrote a lock file).
    write(m.join("models/big/.lock"), "");
    drive_becomes(&fx, "models/big/.lock", Some(""));
    fx.wait_drained();

    fx.unplug();
    fs::rename(m.join("models/big"), m.join("models/renamed")).unwrap();
    assert!(fx.attach(&fx.image.clone()));

    // The drive-only files move along with the rename.
    drive_becomes(&fx, "models/renamed/weights.bin", Some("weights\n"));
    drive_becomes(&fx, "models/renamed/config.json", Some("{}\n"));
    drive_becomes(&fx, "models/big", None);
    fx.wait_drained();
    assert_eq!(listing(m.join("models/renamed")), ".lock config.json weights.bin");
    assert!(fx.stop());
}

#[test]
fn journal_survives_restart() {
    let Some(mut fx) = Fixture::new("wb-restart") else { return };
    fx.start();
    let m = fx.mnt.clone();
    fx.unplug();
    write(m.join("offline.txt"), "kept\n");
    // Release is asynchronous: wait until the push is in the journal.
    assert!(wait_for(WRITEBACK, || !fx.journal_drained()), "push journaled");
    assert!(fx.stop());
    assert!(fs::read_to_string(fx.state.join("journal.log")).unwrap().contains("offline.txt"));

    assert!(fx.attach(&fx.image.clone()));
    fx.log = fx.root.join("extstore-restart.log");
    fx.start();
    drive_becomes(&fx, "offline.txt", Some("kept\n"));
    fx.wait_drained();
    assert!(fx.stop());
}

// ---------------------------------------------------------------- links and swaps

fn content(tag: u64, len: usize) -> Vec<u8> {
    common::Rng::new(tag.wrapping_mul(0x9E37_79B9) + 3).bytes(len)
}

#[test]
fn hard_links_become_separate_copies_kept_in_step() {
    use std::os::unix::fs::MetadataExt;
    let Some(mut fx) = Fixture::new("wb-hardlink") else { return };
    write(fx.ext().join("drive-only"), "d1");
    fx.start();
    let m = fx.mnt.clone();
    write(m.join("a"), "one");
    fs::hard_link(m.join("a"), m.join("b")).unwrap();
    assert_eq!(read(m.join("b")), "one");
    assert_eq!(fs::metadata(m.join("a")).unwrap().nlink(), 2, "one file with two names through the mount");
    drive_becomes(&fx, "a", Some("one"));
    drive_becomes(&fx, "b", Some("one"));
    let (ea, eb) = (fs::metadata(fx.ext().join("a")).unwrap(), fs::metadata(fx.ext().join("b")).unwrap());
    assert_ne!(ea.ino(), eb.ino(), "two separate copies on the drive");

    // Writing through one name changes both locally, but only that name is
    // written back: the drive's copy of the other name is stale for now.
    append(&m.join("b"), " two");
    // The other name is its own node in the kernel: it sees the change once
    // its cached attributes (1 s) expire.
    assert!(
        wait_for(std::time::Duration::from_secs(3), || read(m.join("a")) == "one two"),
        "the other name shows the change"
    );
    drive_becomes(&fx, "b", Some("one two"));
    fx.wait_drained();
    assert_eq!(read(fx.ext().join("a")), "one", "documented: the other name is not written back");

    // Linking to a drive-only file copies it up first.
    fs::hard_link(m.join("drive-only"), m.join("linked")).unwrap();
    assert_eq!(read(m.join("linked")), "d1");
    drive_becomes(&fx, "linked", Some("d1"));
    assert!(fx.stop());

    // Before anything is evicted, the stale drive copy is noticed (it
    // differs from the local file) and written back, so no name ever reads
    // old data.
    fx.start_with(&["--max-local", "1K", "--evict-interval", "1", "--promote-after", "0"]);
    drive_becomes(&fx, "a", Some("one two"));
    assert!(
        wait_for(WRITEBACK, || fx.local_usage().1.is_empty()),
        "everything evicted once safe: {:?}\n{}",
        fx.local_usage(),
        fx.log_text()
    );
    assert_eq!(read(m.join("a")), "one two");
    assert_eq!(read(m.join("b")), "one two");
    assert!(fx.stop());
}

unsafe extern "C" {
    fn renamex_np(
        from: *const std::os::raw::c_char,
        to: *const std::os::raw::c_char,
        flags: std::os::raw::c_uint,
    ) -> i32;
}
const RENAME_SWAP: std::os::raw::c_uint = 0x2;
const RENAME_EXCL: std::os::raw::c_uint = 0x4;

fn renamex(a: &std::path::Path, b: &std::path::Path, flags: std::os::raw::c_uint) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let c = |p: &std::path::Path| std::ffi::CString::new(p.as_os_str().as_bytes()).unwrap();
    if unsafe { renamex_np(c(a).as_ptr(), c(b).as_ptr(), flags) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

#[test]
fn swaps_and_exclusive_renames() {
    let Some(mut fx) = Fixture::new("wb-swap") else { return };
    write(fx.ext().join("drv"), "drive");
    fs::create_dir(fx.ext().join("ddir")).unwrap();
    fx.start();
    let m = fx.mnt.clone();
    write(m.join("x"), "x");
    write(m.join("y"), "y");
    fx.wait_drained(); // both names on both trees
    common::setx(&m.join("x"), "org.extstore.pinned", "1").unwrap();

    // Swapped atomically on the internal copy, then written back.
    renamex(&m.join("x"), &m.join("y"), RENAME_SWAP).unwrap();
    assert_eq!((read(m.join("x")), read(m.join("y"))), ("y".into(), "x".into()));
    drive_becomes(&fx, "x", Some("y"));
    drive_becomes(&fx, "y", Some("x"));
    assert_eq!(common::getx(&m.join("y"), "org.extstore.pinned").as_deref(), Some("1"), "the pin moved with the file");
    assert_eq!(common::getx(&m.join("x"), "org.extstore.pinned"), None);

    // With a file that is only on the drive: it is copied up first.
    renamex(&m.join("x"), &m.join("drv"), RENAME_SWAP).unwrap();
    assert_eq!((read(m.join("x")), read(m.join("drv"))), ("drive".into(), "y".into()));
    drive_becomes(&fx, "x", Some("drive"));
    drive_becomes(&fx, "drv", Some("y"));

    // A directory on the drive cannot take part; a missing name is ENOENT.
    let e = renamex(&m.join("x"), &m.join("ddir"), RENAME_SWAP).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::ENOTSUP), "{e}");
    let e = renamex(&m.join("x"), &m.join("nothing"), RENAME_SWAP).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::ENOENT), "{e}");

    // RENAME_EXCL refuses an existing name on either tree, and otherwise
    // renames (moving the pin along).
    for taken in ["x", "ddir"] {
        let e = renamex(&m.join("y"), &m.join(taken), RENAME_EXCL).unwrap_err();
        assert_eq!(e.raw_os_error(), Some(libc::EEXIST), "{e}");
    }
    renamex(&m.join("y"), &m.join("z"), RENAME_EXCL).unwrap();
    assert_eq!(read(m.join("z")), "x");
    assert_eq!(common::getx(&m.join("z"), "org.extstore.pinned").as_deref(), Some("1"));
    drive_becomes(&fx, "z", Some("x"));
    drive_becomes(&fx, "y", None);
    assert!(fx.stop());
}

// ---------------------------------------------------------------- failures

#[test]
fn a_change_the_drive_keeps_refusing_is_dropped_then_healed() {
    let Some(mut fx) = Fixture::new("wb-giveup") else { return };
    fx.start_with(&["--max-local", "64K", "--evict-interval", "1", "--promote-after", "0"]);
    let m = fx.mnt.clone();
    fs::create_dir(m.join("ro")).unwrap();
    write(m.join("ro/first"), "1");
    drive_becomes(&fx, "ro/first", Some("1"));
    fs::set_permissions(fx.ext().join("ro"), fs::Permissions::from_mode(0o555)).unwrap();

    let big = content(1, 128 << 10);
    fs::write(m.join("ro/big"), &big).unwrap();
    fx.wait_log("giving up on push /ro/big after 5 attempts");
    assert!(!fx.ext().join("ro/big").exists());
    assert!(fs::read(m.join("ro/big")).unwrap() == big, "still readable from the internal copy");
    write(m.join("other"), "o");
    drive_becomes(&fx, "other", Some("o")); // the queue is not held up

    // Once the drive accepts it, the evictor finds the file missing there
    // and queues it again instead of evicting it.
    fs::set_permissions(fx.ext().join("ro"), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(
        wait_for(WRITEBACK, || try_read(fx.ext().join("ro/big")).as_deref() == Some(&big[..])),
        "healed\n{}",
        fx.log_text()
    );
    assert!(fx.log_text().contains("the drive was missing"), "{}", fx.log_text());
    assert!(wait_for(WRITEBACK, || !fx.local.join("ro/big").exists()), "evicted once safe");
    assert!(fs::read(m.join("ro/big")).unwrap() == big);
    assert!(fx.stop());
}

#[test]
fn drive_vanishing_mid_copy_leaves_nothing_behind() {
    let Some(mut fx) = Fixture::new("wb-midcopy") else { return };
    // Hold each copy on the drive under its temp name for a while, so the
    // drive can be pulled out while it is there.
    fx.start_env(&[], &[("EXTSTORE_TEST_WRITEBACK_PAUSE_MS", std::path::Path::new("60000"))]);
    let m = fx.mnt.clone();
    let data = content(2, 1 << 20);
    fs::write(m.join("big"), &data).unwrap();
    fx.wait_log("applying push /big");
    assert!(
        wait_for(WRITEBACK, || !temp_leftovers(&fx.ext()).is_empty()),
        "the copy sits on the drive under a temp name"
    );
    fx.yank();
    fx.wait_log("drive gone while applying push /big");
    fx.plug();
    fx.wait_log("left on the drive by an interrupted copy");
    assert!(
        wait_for(WRITEBACK, || try_read(fx.ext().join("big")).is_some_and(|d| d == data)),
        "written back after replug\n{}",
        fx.log_text()
    );
    fx.wait_drained();
    assert_eq!(temp_leftovers(&fx.ext()), Vec::<std::path::PathBuf>::new(), "no temp files left on the drive");
    assert!(fx.stop());
}

#[test]
fn a_copy_cut_off_by_a_crash_leaves_nothing_behind() {
    let Some(mut fx) = Fixture::new("wb-crash-midcopy") else { return };
    // Hold the copy on the drive under its temp name, then kill the mount.
    fx.start_env(&[], &[("EXTSTORE_TEST_WRITEBACK_PAUSE_MS", std::path::Path::new("60000"))]);
    let data = content(3, 1 << 20);
    fs::write(fx.mnt.join("big"), &data).unwrap();
    fx.wait_log("applying push /big");
    assert!(wait_for(WRITEBACK, || !temp_leftovers(&fx.ext()).is_empty()), "copy under way");
    fx.kill9();
    assert!(!temp_leftovers(&fx.ext()).is_empty(), "the cut-off copy is still on the drive");
    assert!(fx.ext().join("big").metadata().is_err(), "never put in place");

    // The next start removes the temp file and copies the file again.
    fx.start();
    fx.wait_log("left on the drive by an interrupted copy");
    fx.wait_drained();
    assert_eq!(try_read(fx.ext().join("big")).as_deref(), Some(&data[..]));
    assert_eq!(temp_leftovers(&fx.ext()), Vec::<std::path::PathBuf>::new());
    assert!(fx.stop());
}

#[test]
fn a_full_drive_keeps_the_change_until_there_is_room() {
    let Some(mut fx) = Fixture::new("wb-drive-full") else { return };
    fx.start_env(&[], &[("EXTSTORE_TEST_FULL_WAIT_MS", std::path::Path::new("1000"))]);
    // Fill the drive (a 256 MB image) to the last block.
    let filler = fx.ext().join("filler");
    {
        let mut f = fs::File::create(&filler).unwrap();
        let chunk = vec![0x5au8; 4 << 20];
        while f.write_all(&chunk).is_ok() {}
        let small = vec![0x5au8; 4096];
        while f.write_all(&small).is_ok() {}
    }
    let data = content(4, 2 << 20);
    fs::write(fx.mnt.join("later"), &data).unwrap();
    fx.wait_log("the drive is full; push /later and 0 change(s) after it wait until there is room");
    assert_eq!(fs::read(fx.mnt.join("later")).unwrap(), data, "readable from the internal copy meanwhile");

    // Long enough for every retry to have failed.
    std::thread::sleep(std::time::Duration::from_secs(10));
    fs::remove_file(&filler).unwrap();
    assert!(
        wait_for(std::time::Duration::from_secs(30), || try_read(fx.ext().join("later")).as_deref() == Some(&data[..])),
        "written once there was room\n{}",
        fx.log_text()
    );
    assert_eq!(temp_leftovers(&fx.ext()), Vec::<std::path::PathBuf>::new(), "no half copies left");
    let log = fx.log_text();
    assert!(!log.contains("giving up"), "never given up on\n{log}");
    assert_eq!(log.matches("the drive is full").count(), 1, "warned once\n{log}");
    assert!(log.contains("the drive has room again"), "{log}");
    assert!(fx.stop());
}
