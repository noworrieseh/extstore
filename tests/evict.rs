// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! `--max-local`: eviction of least recently used files that are safely on
//! the drive, and promotion of drive files that keep being read.

mod common;

use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, sleep};
use std::time::Duration;

use common::{Fixture, Rng, WRITEBACK, seed_from_env, try_read, wait_for};

const MB: usize = 1 << 20;

/// Files written so far (name, contents), shared between writer and reader threads.
type Written = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

fn content(tag: u64, len: usize) -> Vec<u8> {
    Rng::new(tag.wrapping_mul(0x9E37_79B9) + 1).bytes(len)
}

/// Wait until the drive holds `data` at `rel`.
fn on_drive(fx: &Fixture, rel: &str, data: &[u8]) {
    let p = fx.ext().join(rel);
    assert!(
        wait_for(WRITEBACK, || try_read(&p).as_deref() == Some(data)),
        "{rel} never reached the drive\n{}",
        fx.log_text()
    );
}

fn local_names(fx: &Fixture) -> Vec<String> {
    fx.local_usage().1
}

#[test]
fn limit_is_kept_and_evicted_files_stay_readable() {
    let Some(mut fx) = Fixture::new("evict-limit") else { return };
    fx.start_with(&["--max-local", "3M", "--evict-interval", "1"]);
    let files: Vec<(String, Vec<u8>)> = (0..6).map(|i| (format!("f{i}"), content(i, MB))).collect();
    for (n, d) in &files {
        fs::write(fx.mnt.join(n), d).unwrap();
    }
    for (n, d) in &files {
        on_drive(&fx, n, d);
    }
    assert!(
        wait_for(WRITEBACK, || fx.local_usage().0 <= 3 * MB as u64),
        "local copy never got under the limit: {:?}\n{}",
        fx.local_usage(),
        fx.log_text()
    );
    assert!(fx.local_usage().1.len() < files.len(), "something was evicted");
    for (n, d) in &files {
        assert!(fs::read(fx.mnt.join(n)).unwrap() == *d, "{n} readable through the mount after eviction");
    }
    assert!(fx.log_text().contains("evicted"));
    assert!(fx.stop());
}

#[test]
fn least_recently_used_goes_first() {
    let Some(mut fx) = Fixture::new("evict-lru") else { return };
    // Room for three 1 MB files (evicts down to 90%, i.e. 3.15 MB).
    fx.start_with(&["--max-local", "3.5M", "--evict-interval", "1", "--promote-after", "0"]);
    let data: HashMap<&str, Vec<u8>> =
        ["a", "b", "c", "d"].iter().enumerate().map(|(i, n)| (*n, content(10 + i as u64, MB))).collect();
    for n in ["a", "b", "c"] {
        fs::write(fx.mnt.join(n), &data[n]).unwrap();
        on_drive(&fx, n, &data[n]);
        sleep(Duration::from_millis(1100)); // distinct timestamps
    }
    // Use "a" again, so "b" is now the least recently used.
    assert!(fs::read(fx.mnt.join("a")).unwrap() == data["a"]);
    sleep(Duration::from_millis(1100));
    fs::write(fx.mnt.join("d"), &data["d"]).unwrap();
    on_drive(&fx, "d", &data["d"]);

    assert!(
        wait_for(WRITEBACK, || local_names(&fx) == ["a", "c", "d"]),
        "expected b to be evicted; local has {:?}\n{}",
        local_names(&fx),
        fx.log_text()
    );
    assert!(fs::read(fx.mnt.join("b")).unwrap() == data["b"], "evicted file read from the drive");
    assert!(fx.stop());
}

#[test]
fn files_not_yet_on_the_drive_are_never_evicted() {
    let Some(mut fx) = Fixture::new("evict-dirty") else { return };
    fx.start_with(&["--max-local", "2M", "--evict-interval", "1"]);
    fx.unplug();
    let files: Vec<(String, Vec<u8>)> = (0..4).map(|i| (format!("f{i}"), content(20 + i, MB))).collect();
    for (n, d) in &files {
        fs::write(fx.mnt.join(n), d).unwrap();
    }
    fx.eviction_passes(3);
    assert_eq!(local_names(&fx).len(), 4, "nothing evicted while the drive is away");
    assert!(fx.log_text().contains("nothing can be evicted until the drive is connected"));
    for (n, d) in &files {
        assert!(fs::read(fx.mnt.join(n)).unwrap() == *d);
    }

    assert!(fx.attach(&fx.image.clone()), "replug");
    for (n, d) in &files {
        on_drive(&fx, n, d);
    }
    assert!(
        wait_for(WRITEBACK, || fx.local_usage().0 <= 2 * MB as u64),
        "evicted after write-back: {:?}",
        fx.local_usage()
    );
    for (n, d) in &files {
        assert!(fs::read(fx.mnt.join(n)).unwrap() == *d);
    }
    assert!(fx.stop());
}

#[test]
fn open_files_are_not_evicted() {
    let Some(mut fx) = Fixture::new("evict-open") else { return };
    fx.start_with(&["--max-local", "2M", "--evict-interval", "1", "--promote-after", "0"]);
    let keep = content(30, MB);
    fs::write(fx.mnt.join("keep"), &keep).unwrap();
    on_drive(&fx, "keep", &keep);
    let held = fs::File::open(fx.mnt.join("keep")).unwrap();
    sleep(Duration::from_millis(1100));
    for i in 0..3 {
        let d = content(31 + i, MB);
        fs::write(fx.mnt.join(format!("g{i}")), &d).unwrap();
        on_drive(&fx, &format!("g{i}"), &d);
    }
    assert!(wait_for(WRITEBACK, || fx.local_usage().0 <= 2 * MB as u64), "under the limit: {:?}", fx.local_usage());
    assert!(local_names(&fx).contains(&"keep".to_string()), "oldest file kept while open: {:?}", local_names(&fx));
    use std::os::unix::fs::FileExt;
    let mut buf = vec![0u8; MB];
    held.read_exact_at(&mut buf, 0).unwrap();
    assert!(buf == keep);
    drop(held);
    assert!(fx.stop());
}

#[test]
fn drive_files_read_repeatedly_are_promoted() {
    let Some(mut fx) = Fixture::new("evict-promote") else { return };
    let d = content(40, MB);
    fs::write(fx.ext().join("hot.bin"), &d).unwrap();
    fs::write(fx.ext().join("cold.bin"), &d).unwrap();
    fx.start_with(&["--max-local", "100M", "--evict-interval", "1"]);

    assert!(fs::read(fx.mnt.join("cold.bin")).unwrap() == d);
    assert!(fs::read(fx.mnt.join("hot.bin")).unwrap() == d);
    assert!(fs::read(fx.mnt.join("hot.bin")).unwrap() == d);
    assert!(
        wait_for(WRITEBACK, || try_read(fx.local.join("hot.bin")).as_deref() == Some(&d[..])),
        "hot file copied to the internal drive\n{}",
        fx.log_text()
    );
    assert!(!fx.local.join("cold.bin").exists(), "a file read once is not promoted");

    fx.unplug();
    assert!(fs::read(fx.mnt.join("hot.bin")).unwrap() == d, "promoted file readable without the drive");
    assert!(fs::read(fx.mnt.join("cold.bin")).is_err());
    assert!(fx.stop());
}

#[test]
fn no_promotion_without_a_limit() {
    let Some(mut fx) = Fixture::new("evict-nolimit") else { return };
    fs::write(fx.ext().join("x"), b"x").unwrap();
    fx.start();
    for _ in 0..4 {
        assert_eq!(fs::read(fx.mnt.join("x")).unwrap(), b"x");
    }
    // Promotion is decided when a file is opened; all four opens were seen.
    fx.wait_log_after("opened from the drive: /x", 3);
    assert!(!fx.local.join("x").exists());
    assert!(fx.stop());
}

/// Eviction racing a drive that keeps being force-ejected: writers add files
/// (never changed afterwards) under a tiny limit, readers read them back,
/// and every few hundred milliseconds the drive is yanked or replugged.
/// While it is gone, an evicted file may be missing (ENOENT), but any read
/// that succeeds must return the right data, and once the drive is back
/// every file must be readable and on the drive.
#[test]
fn eviction_while_drive_is_yanked() {
    let Some(mut fx) = Fixture::new("evict-yank") else { return };
    fx.start_with(&["--max-local", "512K", "--evict-interval", "1", "--promote-after", "0"]);
    let seed = seed_from_env("EXTSTORE_EVICT_SEED");
    let done: Written = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let (ok, missing, yanks) =
        (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    let mnt = fx.mnt.clone();

    let toggler = {
        let (drive, image, stop, yanks) = (fx.drive.clone(), fx.image.clone(), stop.clone(), yanks.clone());
        thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                sleep(Duration::from_millis(900));
                if common::hdi_force_detach(&drive) {
                    yanks.fetch_add(1, Ordering::Relaxed);
                }
                sleep(Duration::from_millis(500));
                common::hdi_attach(&drive, &image);
            }
            if !common::is_mounted(&drive) {
                common::hdi_attach(&drive, &image);
            }
        })
    };
    let writers: Vec<_> = (0..3)
        .map(|w| {
            let (mnt, done, stop) = (mnt.clone(), done.clone(), stop.clone());
            thread::spawn(move || {
                let mut rng = Rng::new(seed ^ (w as u64 + 1));
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    let len = 4096 + rng.below(60 << 10);
                    let data = rng.bytes(len);
                    let name = format!("w{w}-{i}");
                    fs::write(mnt.join(&name), &data).unwrap_or_else(|e| panic!("seed {seed}: write {name}: {e}"));
                    done.lock().unwrap().push((name, data));
                    i += 1;
                    sleep(Duration::from_millis(30));
                }
            })
        })
        .collect();
    let readers: Vec<_> = (0..3)
        .map(|r| {
            let (mnt, done, stop, ok, missing) = (mnt.clone(), done.clone(), stop.clone(), ok.clone(), missing.clone());
            thread::spawn(move || {
                let mut rng = Rng::new(seed ^ (100 + r as u64));
                while !stop.load(Ordering::Relaxed) {
                    let pick = {
                        let d = done.lock().unwrap();
                        (!d.is_empty()).then(|| d[rng.below(d.len())].clone())
                    };
                    let Some((name, data)) = pick else { continue };
                    match fs::read(mnt.join(&name)) {
                        Ok(got) => {
                            assert!(
                                got == data,
                                "seed {seed}: {name} content differs ({} vs {} bytes)",
                                got.len(),
                                data.len()
                            );
                            ok.fetch_add(1, Ordering::Relaxed);
                        }
                        // Evicted, and the drive is gone (or going).
                        Err(e)
                            if e.kind() == std::io::ErrorKind::NotFound
                                || matches!(e.raw_os_error(), Some(libc::EIO) | Some(libc::ENXIO)) =>
                        {
                            missing.fetch_add(1, Ordering::Relaxed);
                        }
                        Err(e) => panic!("seed {seed}: read {name}: {e}"),
                    }
                }
            })
        })
        .collect();

    // Run until the drive has been yanked a few times.
    assert!(wait_for(Duration::from_secs(60), || yanks.load(Ordering::Relaxed) >= 5), "toggler stalled");
    stop.store(true, Ordering::Relaxed);
    for h in writers.into_iter().chain(readers) {
        h.join().expect("worker panicked");
    }
    toggler.join().unwrap();

    let files = done.lock().unwrap().clone();
    let evicted: usize = fx
        .log_text()
        .lines()
        .filter_map(|l| l.split("evicted ").nth(1)?.split(' ').next()?.parse::<usize>().ok())
        .sum();
    eprintln!(
        "{} files, {} reads ok, {} missing, {} yanks, {evicted} evicted",
        files.len(),
        ok.load(Ordering::Relaxed),
        missing.load(Ordering::Relaxed),
        yanks.load(Ordering::Relaxed)
    );
    assert!(evicted > 0, "eviction happened during the run");
    assert!(fx.daemon_alive(), "daemon survives");
    fx.wait_drive_up();
    for (n, d) in &files {
        on_drive(&fx, n, d);
    }
    for (n, d) in &files {
        assert!(fs::read(fx.mnt.join(n)).unwrap() == *d, "{n} after the run");
    }
    assert!(
        wait_for(WRITEBACK, || fx.local_usage().0 <= 512 << 10),
        "under the limit at the end: {}",
        fx.local_usage().0
    );
    assert!(fx.stop());
}

/// Writers keep adding files under a tiny limit while readers keep reading
/// random finished files: every read must return the right data whether it
/// is served locally, from the drive after eviction, or from a promoted copy.
#[test]
fn readers_and_writers_under_a_small_limit() {
    let Some(mut fx) = Fixture::new("evict-stress") else { return };
    fx.start_with(&["--max-local", "1M", "--evict-interval", "1", "--promote-after", "2"]);
    let seed = seed_from_env("EXTSTORE_EVICT_SEED");
    let done: Written = Arc::new(Mutex::new(Vec::new()));
    let stop = Arc::new(AtomicBool::new(false));
    let reads = Arc::new(AtomicUsize::new(0));
    let mnt = fx.mnt.clone();

    let writers: Vec<_> = (0..4)
        .map(|w| {
            let (mnt, done, stop) = (mnt.clone(), done.clone(), stop.clone());
            thread::spawn(move || {
                let mut rng = Rng::new(seed ^ (w as u64 + 1));
                let mut i = 0;
                while !stop.load(Ordering::Relaxed) {
                    let len = 4096 + rng.below(96 << 10);
                    let data = rng.bytes(len);
                    let name = format!("w{w}-{i}");
                    fs::write(mnt.join(&name), &data).unwrap_or_else(|e| panic!("seed {seed}: write {name}: {e}"));
                    done.lock().unwrap().push((name, data));
                    i += 1;
                    sleep(Duration::from_millis(20));
                }
            })
        })
        .collect();
    let readers: Vec<_> = (0..4)
        .map(|r| {
            let (mnt, done, stop, reads) = (mnt.clone(), done.clone(), stop.clone(), reads.clone());
            thread::spawn(move || {
                let mut rng = Rng::new(seed ^ (100 + r as u64));
                while !stop.load(Ordering::Relaxed) {
                    let pick = {
                        let d = done.lock().unwrap();
                        if d.is_empty() { None } else { Some(d[rng.below(d.len())].clone()) }
                    };
                    if let Some((name, data)) = pick {
                        let got = fs::read(mnt.join(&name)).unwrap_or_else(|e| panic!("seed {seed}: read {name}: {e}"));
                        assert!(
                            got == data,
                            "seed {seed}: {name} content differs ({} vs {} bytes)",
                            got.len(),
                            data.len()
                        );
                        reads.fetch_add(1, Ordering::Relaxed);
                    }
                }
            })
        })
        .collect();

    sleep(Duration::from_secs(8));
    stop.store(true, Ordering::Relaxed);
    for h in writers.into_iter().chain(readers) {
        h.join().expect("worker panicked");
    }
    let files = done.lock().unwrap().clone();
    eprintln!("{} files written, {} reads", files.len(), reads.load(Ordering::Relaxed));
    assert!(fx.log_text().contains("evicted"), "eviction happened during the run");
    for (n, d) in &files {
        on_drive(&fx, n, d);
    }
    assert!(
        wait_for(WRITEBACK, || fx.local_usage().0 <= MB as u64),
        "under the limit at the end: {:?}",
        fx.local_usage().0
    );
    for (n, d) in &files {
        assert!(fs::read(fx.mnt.join(n)).unwrap() == *d, "{n} after the run");
    }
    assert!(fx.stop());
}

#[test]
fn files_missing_from_the_drive_are_written_back_before_eviction() {
    let Some(mut fx) = Fixture::new("evict-heal") else { return };
    let args = ["--max-local", "64K", "--evict-interval", "1", "--promote-after", "0"];
    fx.start_with(&args);
    let kept = content(50, 128 << 10);
    fs::write(fx.mnt.join("kept"), &kept).unwrap();
    on_drive(&fx, "kept", &kept);
    assert!(fx.stop());

    // While unmounted: a file in the internal copy the drive never got (as
    // after losing the journal's tail in a crash), and a drive copy that
    // went stale.
    let orphan = content(51, 128 << 10);
    fs::write(fx.local.join("orphan"), &orphan).unwrap();
    fs::write(fx.ext().join("kept"), b"stale").unwrap();
    fs::write(fx.local.join("kept"), &kept).unwrap();

    fx.start_with(&args);
    on_drive(&fx, "orphan", &orphan);
    on_drive(&fx, "kept", &kept);
    assert!(fx.log_text().contains("the drive was missing"), "{}", fx.log_text());
    assert!(
        wait_for(WRITEBACK, || fx.local_usage().0 <= 64 << 10),
        "evicted once written back: {:?}",
        fx.local_usage()
    );
    assert!(fs::read(fx.mnt.join("orphan")).unwrap() == orphan);
    assert!(fs::read(fx.mnt.join("kept")).unwrap() == kept);
    assert!(fx.stop());
}
