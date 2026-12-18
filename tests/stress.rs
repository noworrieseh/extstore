// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Concurrency stress through the mount.
//!
//! Replay with `EXTSTORE_STRESS_SEED=<n>`; scale with `EXTSTORE_STRESS_OPS`
//! (minimum operations per worker) and `EXTSTORE_STRESS_YANKS` (forced
//! ejects the workers must live through).

mod common;

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;
use std::time::Duration;

use common::{Fixture, Rng, hdi_attach, hdi_force_detach, is_mounted, seed_from_env, usize_from_env};

const WORKERS: usize = 8;
const SHARED_FILES: usize = 40;

fn shared_content(i: usize) -> Vec<u8> {
    format!("shared-{i}-").repeat(300).into_bytes()
}

/// Errors that are legitimate when the drive vanishes mid-operation.
fn drive_gone(e: &std::io::Error) -> bool {
    e.kind() == ErrorKind::NotFound
        || matches!(e.raw_os_error(), Some(libc::EIO) | Some(libc::ENXIO) | Some(libc::EBADF) | Some(libc::ENOTDIR))
}

#[derive(Default)]
struct Stats {
    shared_ok: AtomicUsize,
    shared_missing: AtomicUsize,
    toggles: AtomicUsize,
}

/// One worker: random file operations in its own directory (always local),
/// checked against a model, interleaved with reads of shared files that live
/// only on the drive (which may disappear at any moment). Runs at least
/// `ops` operations, and keeps going until `stop` is set.
fn worker(
    id: usize,
    mnt: PathBuf,
    seed: u64,
    ops: usize,
    stats: Arc<Stats>,
    stop: Arc<AtomicBool>,
) -> BTreeMap<String, Vec<u8>> {
    let mut rng = Rng::new(seed ^ (id as u64 + 1).wrapping_mul(0x9E37_79B9_7F4A_7C15));
    let dir = mnt.join(format!("w{id}"));
    fs::create_dir(&dir).unwrap();
    let mut model: BTreeMap<String, Vec<u8>> = BTreeMap::new();
    let ctx = |i: usize, what: &str| format!("stress seed {seed}, worker {id}, op {i}: {what}");
    let pick = |rng: &mut Rng, model: &BTreeMap<String, Vec<u8>>| -> Option<String> {
        (!model.is_empty()).then(|| model.keys().nth(rng.below(model.len())).unwrap().clone())
    };

    let mut i = 0;
    while i < ops || !stop.load(Ordering::Relaxed) {
        assert!(i < 1_000_000, "{}", ctx(i, "stop never signalled"));
        i += 1;
        match rng.below(100) {
            0..20 => {
                let name = format!("f{}", rng.below(24));
                let len = rng.below(16 << 10);
                let data = rng.bytes(len);
                fs::write(dir.join(&name), &data)
                    .unwrap_or_else(|e| panic!("{}", ctx(i, &format!("write {name}: {e}"))));
                model.insert(name, data);
            }
            20..30 => {
                if let Some(name) = pick(&mut rng, &model) {
                    let len = 1 + rng.below(4096);
                    let extra = rng.bytes(len);
                    let mut f = OpenOptions::new()
                        .append(true)
                        .open(dir.join(&name))
                        .unwrap_or_else(|e| panic!("{}", ctx(i, &format!("open {name}: {e}"))));
                    f.write_all(&extra).unwrap_or_else(|e| panic!("{}", ctx(i, &format!("append {name}: {e}"))));
                    model.get_mut(&name).unwrap().extend_from_slice(&extra);
                }
            }
            30..45 => {
                if let Some(name) = pick(&mut rng, &model) {
                    let got = fs::read(dir.join(&name))
                        .unwrap_or_else(|e| panic!("{}", ctx(i, &format!("read {name}: {e}"))));
                    assert!(got == model[&name], "{}", ctx(i, &format!("content of {name} differs")));
                }
            }
            45..52 => {
                if let Some(from) = pick(&mut rng, &model) {
                    let to = format!("f{}", rng.below(24));
                    fs::rename(dir.join(&from), dir.join(&to))
                        .unwrap_or_else(|e| panic!("{}", ctx(i, &format!("rename {from} -> {to}: {e}"))));
                    let data = model.remove(&from).unwrap();
                    model.insert(to, data);
                }
            }
            52..58 => {
                if let Some(name) = pick(&mut rng, &model) {
                    fs::remove_file(dir.join(&name))
                        .unwrap_or_else(|e| panic!("{}", ctx(i, &format!("unlink {name}: {e}"))));
                    model.remove(&name);
                }
            }
            58..62 => {
                let sub = dir.join(format!("d{}", rng.below(3)));
                if sub.exists() {
                    fs::remove_dir(&sub)
                        .unwrap_or_else(|e| panic!("{}", ctx(i, &format!("rmdir {}: {e}", sub.display()))));
                } else {
                    fs::create_dir(&sub)
                        .unwrap_or_else(|e| panic!("{}", ctx(i, &format!("mkdir {}: {e}", sub.display()))));
                }
            }
            62..70 => {
                let mut names: Vec<String> = fs::read_dir(&dir)
                    .unwrap_or_else(|e| panic!("{}", ctx(i, &format!("readdir: {e}"))))
                    .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                    .filter(|n| n.starts_with('f'))
                    .collect();
                names.sort();
                let expected: Vec<String> = model.keys().cloned().collect();
                assert_eq!(names, expected, "{}", ctx(i, "readdir differs from model"));
            }
            70..92 => {
                let j = rng.below(SHARED_FILES);
                match fs::read(mnt.join(format!("shared/s{j}"))) {
                    Ok(v) => {
                        assert!(
                            v == shared_content(j),
                            "{}",
                            ctx(i, &format!("shared/s{j} content differs ({} bytes)", v.len()))
                        );
                        stats.shared_ok.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) if drive_gone(&e) => {
                        stats.shared_missing.fetch_add(1, Ordering::Relaxed);
                    }
                    Err(e) => panic!("{}", ctx(i, &format!("read shared/s{j}: {e}"))),
                }
            }
            _ => match fs::read_dir(mnt.join("shared")) {
                Ok(rd) => {
                    for e in rd {
                        if let Err(e) = e {
                            assert!(drive_gone(&e), "{}", ctx(i, &format!("listing shared: {e}")));
                        }
                    }
                }
                Err(e) => assert!(drive_gone(&e), "{}", ctx(i, &format!("opendir shared: {e}"))),
            },
        }
    }
    model
}

/// Plug and unplug the drive until `done`, forcing the eject like a yanked
/// cable. Leaves it plugged in.
fn toggler(drive: PathBuf, image: PathBuf, done: Arc<AtomicBool>, stats: Arc<Stats>) {
    while !done.load(Ordering::Relaxed) {
        thread::sleep(Duration::from_millis(600));
        if hdi_force_detach(&drive) {
            stats.toggles.fetch_add(1, Ordering::Relaxed);
        }
        thread::sleep(Duration::from_millis(600));
        hdi_attach(&drive, &image);
    }
    if !is_mounted(&drive) {
        hdi_attach(&drive, &image);
    }
}

/// The drive's copy of every worker directory matches its model exactly
/// (same files, same contents, nothing extra).
fn drive_matches(ext: &Path, models: &[BTreeMap<String, Vec<u8>>]) -> Result<(), String> {
    for (id, model) in models.iter().enumerate() {
        let dir = ext.join(format!("w{id}"));
        let mut names: Vec<String> = fs::read_dir(&dir)
            .map_err(|e| format!("{}: {e}", dir.display()))?
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with('f'))
            .collect();
        names.sort();
        let expected: Vec<String> = model.keys().cloned().collect();
        if names != expected {
            return Err(format!("w{id}: drive has {names:?}, model has {expected:?}"));
        }
        for (name, data) in model {
            if fs::read(dir.join(name)).ok().as_ref() != Some(data) {
                return Err(format!("w{id}/{name}: drive content differs"));
            }
        }
    }
    Ok(())
}

fn wait_drive_matches(fx: &Fixture, models: &[BTreeMap<String, Vec<u8>>], timeout: Duration) {
    let mut last = String::new();
    let ok = common::wait_for(timeout, || match drive_matches(&fx.ext(), models) {
        Ok(()) => true,
        Err(e) => {
            last = e;
            false
        }
    });
    assert!(ok, "drive does not match after write-back: {last}\nlog tail:\n{}", {
        let l = fx.log_text();
        l.lines().rev().take(30).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join("\n")
    });
}

/// Every model file reads back correctly through the mount (wherever it is
/// stored: local, evicted to the drive, or promoted back).
fn verify_through_mount(mnt: &Path, models: &[BTreeMap<String, Vec<u8>>]) {
    for (id, model) in models.iter().enumerate() {
        for (name, data) in model {
            let p = mnt.join(format!("w{id}/{name}"));
            assert!(fs::read(&p).unwrap() == *data, "{} differs from model", p.display());
        }
    }
}

fn verify_local(local: &Path, models: &[BTreeMap<String, Vec<u8>>]) {
    for (id, model) in models.iter().enumerate() {
        for (name, data) in model {
            let p = local.join(format!("w{id}/{name}"));
            assert!(fs::read(&p).unwrap() == *data, "backing file {} differs from model", p.display());
        }
    }
}

#[test]
fn concurrent_workers_with_drive_steady() {
    let Some(mut fx) = Fixture::new("stress-steady") else { return };
    fs::create_dir_all(fx.ext().join("shared")).unwrap();
    for j in 0..SHARED_FILES {
        fs::write(fx.ext().join(format!("shared/s{j}")), shared_content(j)).unwrap();
    }
    fx.start();
    let seed = seed_from_env("EXTSTORE_STRESS_SEED");
    let ops = usize_from_env("EXTSTORE_STRESS_OPS", 400);
    let stats = Arc::new(Stats::default());
    let stop = Arc::new(AtomicBool::new(true)); // just run `ops` operations

    let handles: Vec<_> = (0..WORKERS)
        .map(|id| {
            let (mnt, stats, stop) = (fx.mnt.clone(), stats.clone(), stop.clone());
            thread::spawn(move || worker(id, mnt, seed, ops, stats, stop))
        })
        .collect();
    let models: Vec<_> = handles.into_iter().map(|h| h.join().expect("worker panicked")).collect();

    assert_eq!(stats.shared_missing.load(Ordering::Relaxed), 0, "no misses while the drive stays connected");
    assert!(stats.shared_ok.load(Ordering::Relaxed) > 0);
    assert!(fx.daemon_alive());
    verify_local(&fx.local, &models);
    wait_drive_matches(&fx, &models, Duration::from_secs(30));
    assert!(fx.stop());
}

#[test]
fn concurrent_workers_while_drive_is_yanked() {
    let Some(mut fx) = Fixture::new("stress-yank") else { return };
    fs::create_dir_all(fx.ext().join("shared")).unwrap();
    for j in 0..SHARED_FILES {
        fs::write(fx.ext().join(format!("shared/s{j}")), shared_content(j)).unwrap();
    }
    // No size limit here: these workers rewrite their files constantly, so
    // they are almost never clean enough to evict. Eviction racing a
    // vanishing drive is covered in evict.rs.
    fx.start();
    let seed = seed_from_env("EXTSTORE_STRESS_SEED");
    let ops = usize_from_env("EXTSTORE_STRESS_OPS", 400);
    let yanks = usize_from_env("EXTSTORE_STRESS_YANKS", 4);
    let stats = Arc::new(Stats::default());
    let done = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));

    let tog = {
        let (drive, image, done, stats) = (fx.drive.clone(), fx.image.clone(), done.clone(), stats.clone());
        thread::spawn(move || toggler(drive, image, done, stats))
    };
    let handles: Vec<_> = (0..WORKERS)
        .map(|id| {
            let (mnt, stats, stop) = (fx.mnt.clone(), stats.clone(), stop.clone());
            thread::spawn(move || worker(id, mnt, seed, ops, stats, stop))
        })
        .collect();
    // Workers keep going until the drive has been yanked a few times
    // underneath them.
    while stats.toggles.load(Ordering::Relaxed) < yanks {
        thread::sleep(Duration::from_millis(100));
    }
    stop.store(true, Ordering::Relaxed);
    let models: Vec<_> = handles.into_iter().map(|h| h.join().expect("worker panicked")).collect();
    done.store(true, Ordering::Relaxed);
    tog.join().unwrap();

    let (ok, missing) = (stats.shared_ok.load(Ordering::Relaxed), stats.shared_missing.load(Ordering::Relaxed));
    eprintln!("yanks {}, shared reads ok {ok}, missing {missing}", stats.toggles.load(Ordering::Relaxed));
    assert!(ok > 0, "some shared reads happened while the drive was connected");
    assert!(missing > 0, "some shared reads happened while the drive was gone");
    assert!(fx.daemon_alive(), "daemon survives repeated yanks");
    fx.wait_drive_up();
    verify_through_mount(&fx.mnt, &models);
    assert_eq!(fs::read(fx.mnt.join("shared/s0")).unwrap(), shared_content(0), "drive usable again afterwards");
    // Everything the workers did, including what happened while the drive
    // was yanked, ends up on the drive.
    wait_drive_matches(&fx, &models, Duration::from_secs(60));
    assert!(fx.stop());
}

#[test]
fn concurrent_copy_up_of_one_file() {
    let Some(mut fx) = Fixture::new("stress-copyup") else { return };
    fs::write(fx.ext().join("log.txt"), "base\n").unwrap();
    fx.start();
    let path = fx.mnt.join("log.txt");
    let barrier = Arc::new(Barrier::new(WORKERS));

    let handles: Vec<_> = (0..WORKERS)
        .map(|id| {
            let (path, barrier) = (path.clone(), barrier.clone());
            thread::spawn(move || {
                barrier.wait();
                let mut f = OpenOptions::new().append(true).open(&path).unwrap();
                f.write_all(format!("line {id}\n").as_bytes()).unwrap();
            })
        })
        .collect();
    for h in handles {
        h.join().unwrap();
    }

    let text = fs::read_to_string(fx.local.join("log.txt")).unwrap();
    let mut lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.first(), Some(&"base"), "copied-up content kept:\n{text}");
    lines.remove(0);
    lines.sort();
    let expected: Vec<String> = (0..WORKERS).map(|i| format!("line {i}")).collect();
    assert_eq!(lines, expected, "every appender's line present exactly once:\n{text}");
    assert!(
        common::wait_for(common::WRITEBACK, || fs::read_to_string(fx.ext().join("log.txt")).ok().as_deref()
            == Some(text.as_str())),
        "final contents written back to the drive"
    );
    let leftovers: Vec<_> = fs::read_dir(&fx.local)
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().starts_with(".extstore-copyup."))
        .collect();
    assert!(leftovers.is_empty(), "no copy-up temp files left behind");
    assert!(fx.stop());
}
