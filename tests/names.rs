// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! File names that differ only in Unicode normalization or in case, and
//! names at the 255-byte limit, through the mount and through write-back.

mod common;

use std::fs;

use common::{Fixture, WRITEBACK, try_read, wait_for, write};

/// "café.txt" with a precomposed é (NFC) and with e + combining accent (NFD).
const NFC: &str = "caf\u{e9}.txt";
const NFD: &str = "cafe\u{301}.txt";

fn names(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| !n.starts_with(".extstore"))
        .collect();
    v.sort();
    v
}

#[test]
fn one_file_whatever_the_normalization() {
    let Some(mut fx) = Fixture::new("names-unicode") else { return };
    write(fx.ext().join(NFD), "from the drive\n");
    fx.start();
    let m = fx.mnt.clone();
    assert_eq!(names(&m).len(), 1, "{:?}", names(&m));
    assert_eq!(fs::read_to_string(m.join(NFC)).unwrap(), "from the drive\n", "found by its other form");

    // Changed under the other form: copied in, still one entry.
    fs::OpenOptions::new().append(true).open(m.join(NFC)).unwrap();
    use std::io::Write;
    fs::OpenOptions::new().append(true).open(m.join(NFC)).unwrap().write_all(b"more\n").unwrap();
    assert_eq!(names(&m).len(), 1, "one entry after copy-in: {:?}", names(&m));
    fx.wait_drained();
    assert_eq!(names(&fx.ext()).len(), 1, "one file on the drive: {:?}", names(&fx.ext()));
    assert_eq!(try_read(fx.ext().join(NFD)).as_deref(), Some(&b"from the drive\nmore\n"[..]));

    // Removed under the other form: gone from both.
    fs::remove_file(m.join(NFD)).unwrap();
    assert!(names(&m).is_empty(), "{:?}", names(&m));
    fx.wait_drained();
    assert!(names(&fx.ext()).is_empty(), "{:?}", names(&fx.ext()));
    assert!(fx.stop());
}

#[test]
fn case_only_renames() {
    let Some(mut fx) = Fixture::new("names-case") else { return };
    write(fx.ext().join("drive.txt"), "d\n");
    fx.start();
    let m = fx.mnt.clone();
    write(m.join("local.txt"), "l\n");
    fx.wait_drained();

    fs::rename(m.join("local.txt"), m.join("Local.txt")).unwrap();
    fs::rename(m.join("drive.txt"), m.join("DRIVE.txt")).unwrap();
    assert_eq!(names(&m), ["DRIVE.txt", "Local.txt"]);
    fx.wait_drained();
    assert!(
        wait_for(WRITEBACK, || names(&fx.ext()) == ["DRIVE.txt", "Local.txt"]),
        "renamed on the drive too: {:?}\n{}",
        names(&fx.ext()),
        fx.log_text()
    );
    assert_eq!(fs::read_to_string(m.join("Local.txt")).unwrap(), "l\n");
    assert_eq!(fs::read_to_string(m.join("DRIVE.txt")).unwrap(), "d\n");
    assert!(fx.stop());
}

#[test]
fn names_at_the_length_limit() {
    let Some(mut fx) = Fixture::new("names-long") else { return };
    let long = "n".repeat(251) + ".txt"; // 255 bytes
    let long_drive = "d".repeat(251) + ".txt";
    write(fx.ext().join(&long_drive), "drive\n");
    fx.start();
    let m = fx.mnt.clone();

    write(m.join(&long), "local\n");
    use std::io::Write;
    fs::OpenOptions::new().append(true).open(m.join(&long_drive)).unwrap().write_all(b"more\n").unwrap();
    fx.wait_drained();
    assert_eq!(try_read(fx.ext().join(&long)).as_deref(), Some(&b"local\n"[..]), "{}", fx.log_text());
    assert_eq!(try_read(fx.ext().join(&long_drive)).as_deref(), Some(&b"drive\nmore\n"[..]));
    assert_eq!(try_read(fx.local.join(&long_drive)).as_deref(), Some(&b"drive\nmore\n"[..]), "copied in");
    assert!(fs::write(m.join("x".repeat(256)), "").is_err(), "256 bytes is too long, as anywhere");
    assert!(fx.stop());
}
