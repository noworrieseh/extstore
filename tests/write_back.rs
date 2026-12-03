//! Write-back: changes made through the mount reach the drive, now if it is
//! connected or when it comes back, and deletions/renames made while it was
//! away are applied to it (and hide its stale copies in the meantime).

mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::thread::sleep;

use common::{Fixture, POLL, WRITEBACK, listing, read, temp_leftovers, try_read, wait_for, write};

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
    assert!(wait_for(WRITEBACK, || fs::read_link(fx.ext().join("link")).ok().as_deref() == Some(std::path::Path::new("new.txt"))), "symlink written back");

    fs::set_permissions(m.join("new.txt"), fs::Permissions::from_mode(0o600)).unwrap();
    assert!(
        wait_for(WRITEBACK, || fs::metadata(fx.ext().join("new.txt")).map(|md| md.permissions().mode() & 0o777 == 0o600).unwrap_or(false)),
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

    assert!(fx.detach(), "unplug");
    sleep(POLL);
    write(m.join("new.txt"), "offline\n");
    fs::remove_file(m.join("del.txt")).unwrap();
    fs::rename(m.join("old-name.txt"), m.join("new-name.txt")).unwrap();
    fs::remove_dir_all(m.join("tree")).unwrap(); // sees only the local tree/a.txt
    assert!(!fx.journal_drained(), "offline changes are queued");

    assert!(fx.attach(&fx.image.clone()), "replug");
    sleep(POLL);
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
    assert!(fx.detach());
    sleep(POLL);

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

    assert!(fx.detach());
    sleep(POLL);
    fs::rename(m.join("models/big"), m.join("models/renamed")).unwrap();
    assert!(fx.attach(&fx.image.clone()));

    // The drive-only files move along with the rename.
    drive_becomes(&fx, "models/renamed/weights.bin", Some("weights\n"));
    drive_becomes(&fx, "models/renamed/config.json", Some("{}\n"));
    drive_becomes(&fx, "models/big", None);
    sleep(POLL);
    assert_eq!(listing(m.join("models/renamed")), ".lock config.json weights.bin");
    assert!(fx.stop());
}

#[test]
fn journal_survives_restart() {
    let Some(mut fx) = Fixture::new("wb-restart") else { return };
    fx.start();
    let m = fx.mnt.clone();
    assert!(fx.detach());
    sleep(POLL);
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
