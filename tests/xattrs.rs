// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Extended attributes through the mount: `com.apple.*` names stored as
//! `org.apple.*` on backing files, write-back to the drive, in-place changes
//! on drive-only files, and what listings hide.

mod common;

use common::{Fixture, WRITEBACK, getx, listx, rmx, setx, wait_for, write};

const SHOWN: &str = "com.apple.metadata:kMDItemComment";
const STORED: &str = "org.apple.metadata:kMDItemComment";

#[test]
fn apple_names_are_stored_as_org_apple_and_written_back() {
    let Some(mut fx) = Fixture::new("xattr-apple") else { return };
    fx.start();
    let f = fx.mnt.join("f");
    write(&f, "x");
    fx.wait_drained();

    setx(&f, SHOWN, "hello").unwrap();
    assert_eq!(getx(&f, SHOWN).as_deref(), Some("hello"));
    let lf = fx.local.join("f");
    assert_eq!(getx(&lf, STORED).as_deref(), Some("hello"), "stored as org.apple.* on the internal copy");
    assert_eq!(getx(&lf, SHOWN), None);
    let names = listx(&f);
    assert_eq!(names.iter().filter(|n| *n == SHOWN).count(), 1, "listed once: {names:?}");
    assert!(!names.iter().any(|n| n.starts_with("org.apple.")), "stored name not shown: {names:?}");

    // A change of attributes is a change of the file: it is written back.
    let ef = fx.ext().join("f");
    assert!(
        wait_for(WRITEBACK, || getx(&ef, STORED).as_deref() == Some("hello")),
        "attribute reached the drive\n{}",
        fx.log_text()
    );
    setx(&f, "user.tag", "t").unwrap();
    assert!(wait_for(WRITEBACK, || getx(&ef, "user.tag").as_deref() == Some("t")));

    rmx(&f, SHOWN).unwrap();
    assert_eq!(getx(&f, SHOWN), None);
    assert!(!listx(&f).contains(&SHOWN.to_string()));
    assert!(wait_for(WRITEBACK, || getx(&ef, STORED).is_none()), "removal reached the drive");
    assert_eq!(getx(&ef, "user.tag").as_deref(), Some("t"), "other attributes kept");
    assert!(fx.stop());
}

#[test]
fn drive_only_files_are_changed_in_place() {
    let Some(mut fx) = Fixture::new("xattr-inplace") else { return };
    write(fx.ext().join("d"), "d");
    fx.start();
    let d = fx.mnt.join("d");
    setx(&d, "user.tag", "v").unwrap();
    setx(&d, SHOWN, "c").unwrap();
    let ed = fx.ext().join("d");
    assert_eq!(getx(&ed, "user.tag").as_deref(), Some("v"), "set on the drive's copy");
    assert_eq!(getx(&ed, STORED).as_deref(), Some("c"));
    assert_eq!(getx(&d, SHOWN).as_deref(), Some("c"));
    assert!(listx(&d).contains(&"user.tag".to_string()));
    rmx(&d, "user.tag").unwrap();
    assert_eq!(getx(&ed, "user.tag"), None);
    assert!(rmx(&d, "user.nothing").is_err(), "removing a missing attribute fails");
    assert!(!fx.local.join("d").exists(), "no copy on the internal drive just for attributes");
    assert!(fx.stop());
}

#[test]
fn the_backing_volumes_own_attributes_are_hidden() {
    let Some(mut fx) = Fixture::new("xattr-hidden") else { return };
    fx.start();
    let f = fx.mnt.join("f");
    write(&f, "x");
    // Set on the internal copy itself, as macOS does with provenance and
    // quarantine; and a stray copy of one of extstore's own names.
    let lf = fx.local.join("f");
    setx(&lf, "com.apple.extstore-test", "own").unwrap();
    setx(&lf, "org.extstore.pinned", "1").unwrap();
    setx(&lf, "user.visible", "v").unwrap();

    let names = listx(&f);
    assert!(names.contains(&"user.visible".to_string()), "{names:?}");
    assert!(!names.iter().any(|n| n == "com.apple.extstore-test" || n.starts_with("org.extstore.")), "{names:?}");
    assert_eq!(getx(&f, "com.apple.extstore-test"), None, "com.apple.* names are looked up as org.apple.*");
    assert_eq!(getx(&f, "org.extstore.pinned"), None, "not pinned: the stray attribute is ignored");
    assert!(fx.stop());
}
