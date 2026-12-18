// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! fsx-style data integrity tests: random writes, reads, truncates, mmap
//! reads, fsyncs and reopens through the mount, checked against an
//! in-memory model of the file after every step.
//!
//! Replay a failure with the printed seed: `EXTSTORE_FSX_SEED=<n> cargo test --test fsx`.
//! More operations: `EXTSTORE_FSX_OPS=20000`.

mod common;

use std::fs::{self, File, OpenOptions};
use std::os::unix::fs::FileExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;

use common::{Fixture, Rng, WRITEBACK, seed_from_env, usize_from_env, wait_for};

const MAX_LEN: usize = 1 << 20;
const MAX_IO: usize = 64 << 10;

fn first_diff(a: &[u8], b: &[u8]) -> Option<usize> {
    a.iter().zip(b).position(|(x, y)| x != y).or(if a.len() != b.len() { Some(a.len().min(b.len())) } else { None })
}

fn read_full_at(f: &File, buf: &mut [u8], off: u64) -> std::io::Result<()> {
    let mut done = 0;
    while done < buf.len() {
        let n = f.read_at(&mut buf[done..], off + done as u64)?;
        if n == 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!("EOF at {}", off + done as u64),
            ));
        }
        done += n;
    }
    Ok(())
}

fn mmap_contents(f: &File, len: usize) -> Result<Vec<u8>, String> {
    unsafe {
        let p = libc::mmap(std::ptr::null_mut(), len, libc::PROT_READ, libc::MAP_SHARED, f.as_raw_fd(), 0);
        if p == libc::MAP_FAILED {
            return Err(format!("mmap: {}", std::io::Error::last_os_error()));
        }
        let v = std::slice::from_raw_parts(p as *const u8, len).to_vec();
        libc::munmap(p, len);
        Ok(v)
    }
}

fn fail_at(seed: u64, i: usize, what: &str) -> ! {
    panic!("fsx seed {seed}, op {i}: {what}")
}

/// Run `ops` random operations on `path`, whose current contents are `model`.
fn exercise(path: &Path, model: &mut Vec<u8>, rng: &mut Rng, ops: usize, seed: u64) {
    let open = || OpenOptions::new().read(true).write(true).open(path).unwrap();
    let mut f = open();
    let fail = |i: usize, what: &str| fail_at(seed, i, what);

    for i in 0..ops {
        match rng.below(100) {
            0..30 => {
                let off = rng.below((model.len() + MAX_IO).min(MAX_LEN - 1));
                let len = 1 + rng.below(MAX_IO.min(MAX_LEN - off));
                let data = rng.bytes(len);
                if let Err(e) = f.write_all_at(&data, off as u64) {
                    fail(i, &format!("write {len}@{off}: {e}"));
                }
                if model.len() < off + len {
                    model.resize(off + len, 0);
                }
                model[off..off + len].copy_from_slice(&data);
            }
            30..55 if !model.is_empty() => {
                let off = rng.below(model.len());
                let len = 1 + rng.below(MAX_IO.min(model.len() - off));
                let mut buf = vec![0u8; len];
                if let Err(e) = read_full_at(&f, &mut buf, off as u64) {
                    fail(i, &format!("read {len}@{off}: {e}"));
                }
                if let Some(d) = first_diff(&buf, &model[off..off + len]) {
                    fail(i, &format!("read {len}@{off}: mismatch at file offset {}", off + d));
                }
            }
            55..65 => {
                let len = rng.below(MAX_LEN);
                if let Err(e) = f.set_len(len as u64) {
                    fail(i, &format!("truncate to {len}: {e}"));
                }
                model.resize(len, 0);
            }
            65..75 if !model.is_empty() => match mmap_contents(&f, model.len()) {
                Ok(v) => {
                    if let Some(d) = first_diff(&v, model) {
                        fail(i, &format!("mmap read of {} bytes: mismatch at {d}", model.len()));
                    }
                }
                Err(e) => fail(i, &e),
            },
            75..80 => {
                if let Err(e) = f.sync_all() {
                    fail(i, &format!("fsync: {e}"));
                }
            }
            80..88 => {
                drop(f);
                f = open();
            }
            88..94 => match fs::read(path) {
                Ok(v) => {
                    if let Some(d) = first_diff(&v, model) {
                        fail(
                            i,
                            &format!(
                                "whole-file read via new fd: mismatch at {d} (len {} vs {})",
                                v.len(),
                                model.len()
                            ),
                        );
                    }
                }
                Err(e) => fail(i, &format!("whole-file read: {e}")),
            },
            _ => {
                let len = f.metadata().map(|m| m.len()).unwrap_or(u64::MAX);
                if len != model.len() as u64 {
                    fail(i, &format!("fstat size {len}, expected {}", model.len()));
                }
            }
        }
    }
    drop(f);
    let v = fs::read(path).unwrap();
    if let Some(d) = first_diff(&v, model) {
        fail(ops, &format!("final contents differ at {d}"));
    }
}

#[test]
fn fsx_new_local_file() {
    let Some(mut fx) = Fixture::new("fsx-local") else { return };
    fx.start();
    let seed = seed_from_env("EXTSTORE_FSX_SEED");
    let ops = usize_from_env("EXTSTORE_FSX_OPS", 3000);
    let mut rng = Rng::new(seed);
    let path = fx.mnt.join("fsx.bin");
    File::create(&path).unwrap();
    let mut model = Vec::new();

    exercise(&path, &mut model, &mut rng, ops, seed);

    assert_eq!(fs::read(fx.local.join("fsx.bin")).unwrap(), model, "backing file matches model");
    assert!(
        wait_for(WRITEBACK, || fs::read(fx.ext().join("fsx.bin")).ok().as_ref() == Some(&model)),
        "final contents written back to the drive"
    );
    assert!(fx.stop());
}

#[test]
fn fsx_file_copied_up_from_drive() {
    let Some(mut fx) = Fixture::new("fsx-copyup") else { return };
    let seed = seed_from_env("EXTSTORE_FSX_SEED");
    let ops = usize_from_env("EXTSTORE_FSX_OPS", 3000);
    let mut rng = Rng::new(seed ^ 0x5eed);
    let original = rng.bytes(300_000);
    fs::write(fx.ext().join("fsx.bin"), &original).unwrap();
    fx.start();

    let path = fx.mnt.join("fsx.bin");
    let mut model = original.clone();
    exercise(&path, &mut model, &mut rng, ops, seed);

    assert_eq!(fs::read(fx.local.join("fsx.bin")).unwrap(), model, "local copy matches model");
    assert!(
        wait_for(WRITEBACK, || fs::read(fx.ext().join("fsx.bin")).ok().as_ref() == Some(&model)),
        "final contents written back to the drive"
    );
    assert_ne!(model, original);
    assert!(fx.stop());
}

#[test]
fn random_reads_of_drive_only_file() {
    let Some(mut fx) = Fixture::new("fsx-extread") else { return };
    let seed = seed_from_env("EXTSTORE_FSX_SEED");
    let mut rng = Rng::new(seed);
    let data = rng.bytes(2 << 20);
    fs::write(fx.ext().join("big.bin"), &data).unwrap();
    fx.start();

    let f = File::open(fx.mnt.join("big.bin")).unwrap();
    for i in 0..2000 {
        let off = rng.below(data.len());
        let len = 1 + rng.below(MAX_IO.min(data.len() - off));
        let mut buf = vec![0u8; len];
        read_full_at(&f, &mut buf, off as u64).unwrap_or_else(|e| panic!("seed {seed} op {i}: read {len}@{off}: {e}"));
        assert!(buf == data[off..off + len], "seed {seed} op {i}: mismatch in {len}@{off}");
    }
    assert_eq!(mmap_contents(&f, data.len()).unwrap(), data, "mmap of drive-only file");
    drop(f);
    assert!(!fx.local.join("big.bin").exists(), "reads never copy up");
    assert!(fx.stop());
}
