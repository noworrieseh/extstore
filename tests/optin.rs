//! Tests that need something from the machine beyond macFUSE, so they only
//! run when asked:
//!
//! * `EXTSTORE_TEST_FSKIT=1`: macFUSE's FSKit backend (`-o backend=fskit`);
//!   the macFUSE file system extension must be enabled in System Settings →
//!   General → Login Items & Extensions.
//!
//! (The opt-in LaunchAgent test went with the per-mount agents; milestone
//! 11 brings one back for the single `local.extstore` agent.)

mod common;

use std::fs;
use common::{Fixture, WRITEBACK, read, try_read, wait_for, write};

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
