// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! Log files the supervisor writes, rotated by size.
//!
//! Each file has a single writer (the supervisor), so rotation is a plain
//! rename: `x.log` → `x.log.1` → … → `x.log.<keep>`, oldest dropped, then a
//! new `x.log`. Rotation happens only between whole lines.
//!
//! [`LogPump`] is the supervisor's log thread: it reads every child's
//! stdout/stderr pipe and appends complete lines to that mount's log. It is
//! a thread of its own so that nothing the supervisor's event loop does can
//! leave a pipe unread long enough to block a mount that is logging.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::{AsRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

pub struct RotatingFile {
    path: PathBuf,
    file: File,
    size: u64,
    max: u64,
    keep: u32,
}

fn numbered(path: &Path, n: u32) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(format!(".{n}"));
    PathBuf::from(s)
}

fn open_append(path: &Path) -> io::Result<File> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

impl RotatingFile {
    pub fn open(path: &Path, max: u64, keep: u32) -> io::Result<Self> {
        let file = open_append(path)?;
        let size = file.metadata()?.len();
        Ok(RotatingFile { path: path.to_path_buf(), file, size, max, keep })
    }

    /// Append `data`, which should be whole lines. Rotates first if it would
    /// take a non-empty file past the limit.
    pub fn write_lines(&mut self, data: &[u8]) -> io::Result<()> {
        if self.size > 0 && self.size + data.len() as u64 > self.max {
            self.rotate()?;
        }
        self.file.write_all(data)?;
        self.size += data.len() as u64;
        Ok(())
    }

    fn rotate(&mut self) -> io::Result<()> {
        rotate_files(&self.path, self.keep);
        self.file = open_append(&self.path)?;
        self.size = 0;
        Ok(())
    }
}

/// Shift `path` to `path.1` (and older ones up), keeping `keep` old files.
fn rotate_files(path: &Path, keep: u32) {
    // Files beyond `keep`, e.g. left from a larger earlier setting.
    let mut n = keep.max(1);
    while numbered(path, n).exists() {
        if n > keep {
            let _ = std::fs::remove_file(numbered(path, n));
        }
        n += 1;
    }
    if keep == 0 {
        let _ = std::fs::remove_file(path);
        return;
    }
    for i in (1..keep).rev() {
        let _ = std::fs::rename(numbered(path, i), numbered(path, i + 1));
    }
    let _ = std::fs::rename(path, numbered(path, 1));
}

/// Rotate `path` now if it is over `max` (for files written by others, such
/// as launchd's capture of the supervisor's own stderr).
pub fn rotate_if_over(path: &Path, max: u64, keep: u32) {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > max) {
        rotate_files(path, keep);
    }
}

/// `log::Log` output for the supervisor itself (env_logger's pipe target).
#[derive(Clone)]
pub struct SharedLog(pub Arc<Mutex<RotatingFile>>);

impl Write for SharedLog {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().write_lines(buf)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Source {
    fd: OwnedFd,
    out: RotatingFile,
    partial: Vec<u8>,
}

impl Source {
    /// Write the complete lines in `partial` and keep the rest; with `all`,
    /// write everything, ending it with a newline.
    fn flush_lines(&mut self, all: bool) {
        if all && !self.partial.is_empty() && self.partial.last() != Some(&b'\n') {
            self.partial.push(b'\n');
        }
        let end = self.partial.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        if end == 0 {
            return;
        }
        if let Err(e) = self.out.write_lines(&self.partial[..end]) {
            log::warn!("writing {}: {e}", self.out.path.display());
        }
        self.partial.drain(..end);
    }
}

/// The supervisor's log thread.
pub struct LogPump {
    tx: mpsc::Sender<Source>,
    wake: OwnedFd,
}

/// A long line without a newline is written out once it reaches this size.
const MAX_PARTIAL: usize = 64 << 10;

impl LogPump {
    pub fn start() -> io::Result<LogPump> {
        let (wake_r, wake_w) = pipe()?;
        let (tx, rx) = mpsc::channel::<Source>();
        std::thread::Builder::new().name("extstore-logs".into()).spawn(move || pump(wake_r, rx))?;
        Ok(LogPump { tx, wake: wake_w })
    }

    /// Append everything read from `fd` to `log` until EOF.
    pub fn add(&self, fd: OwnedFd, log: &Path, max: u64, keep: u32) -> io::Result<()> {
        let out = RotatingFile::open(log, max, keep)?;
        self.tx.send(Source { fd, out, partial: Vec::new() }).map_err(|_| io::Error::other("log thread is gone"))?;
        let one = [1u8];
        unsafe { libc::write(self.wake.as_raw_fd(), one.as_ptr().cast(), 1) };
        Ok(())
    }
}

/// A pipe, both ends close-on-exec.
pub fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    use std::os::fd::FromRawFd;
    let mut fds = [0; 2];
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for fd in fds {
        unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) };
    }
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

fn pump(wake: OwnedFd, rx: mpsc::Receiver<Source>) {
    let mut sources: Vec<Source> = Vec::new();
    let mut buf = vec![0u8; 64 << 10];
    loop {
        let mut pfds: Vec<libc::pollfd> = std::iter::once(wake.as_raw_fd())
            .chain(sources.iter().map(|s| s.fd.as_raw_fd()))
            .map(|fd| libc::pollfd { fd, events: libc::POLLIN, revents: 0 })
            .collect();
        let n = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as _, -1) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            log::error!("log thread: poll: {}", io::Error::last_os_error());
            return;
        }
        if pfds[0].revents != 0 {
            unsafe { libc::read(wake.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            loop {
                match rx.try_recv() {
                    Ok(s) => sources.push(s),
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        if sources.is_empty() {
                            return;
                        }
                        break;
                    }
                }
            }
        }
        let mut gone = Vec::new();
        for (i, p) in pfds.iter().enumerate().skip(1) {
            if p.revents == 0 {
                continue;
            }
            let s = &mut sources[i - 1];
            let r = unsafe { libc::read(s.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len()) };
            if r > 0 {
                s.partial.extend_from_slice(&buf[..r as usize]);
                let all = s.partial.len() >= MAX_PARTIAL;
                s.flush_lines(all);
            } else if r == 0 || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                s.flush_lines(true);
                gone.push(i - 1);
            }
        }
        for i in gone.into_iter().rev() {
            sources.swap_remove(i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let d =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata/unit").join(format!("{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn rotates_by_size_and_keeps_n() {
        let d = dir("rotate");
        let p = d.join("x.log");
        let mut f = RotatingFile::open(&p, 100, 2).unwrap();
        for i in 0..20 {
            f.write_lines(format!("line {i:02} xxxxxxxxxxxxxxxxxxxxxxxxx\n").as_bytes()).unwrap();
        }
        let read = |q: &Path| std::fs::read_to_string(q).unwrap_or_default();
        assert!(p.exists() && numbered(&p, 1).exists() && numbered(&p, 2).exists());
        assert!(!numbered(&p, 3).exists(), "only log_keep old files");
        for q in [p.clone(), numbered(&p, 1), numbered(&p, 2)] {
            let t = read(&q);
            assert!(t.len() <= 100, "{} is {} bytes", q.display(), t.len());
            assert!(t.ends_with('\n') && t.lines().all(|l| l.starts_with("line ")), "whole lines only: {t:?}");
        }
        // The newest lines are in x.log, in order, with nothing lost at the
        // boundaries of the files kept.
        let all: Vec<String> = [numbered(&p, 2), numbered(&p, 1), p.clone()]
            .iter()
            .flat_map(|q| read(q).lines().map(str::to_string).collect::<Vec<_>>())
            .collect();
        let nums: Vec<u32> = all.iter().map(|l| l[5..7].parse().unwrap()).collect();
        assert_eq!(*nums.last().unwrap(), 19);
        assert!(nums.windows(2).all(|w| w[1] == w[0] + 1), "{nums:?}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn keep_shrinks_and_rotate_if_over() {
        let d = dir("shrink");
        let p = d.join("y.log");
        for i in 1..=5 {
            std::fs::write(numbered(&p, i), "old\n").unwrap();
        }
        std::fs::write(&p, "0123456789\n").unwrap();
        rotate_if_over(&p, 5, 2);
        assert!(!p.exists());
        assert_eq!(std::fs::read_to_string(numbered(&p, 1)).unwrap(), "0123456789\n");
        assert!(numbered(&p, 2).exists() && !numbered(&p, 3).exists() && !numbered(&p, 5).exists());
        rotate_if_over(&numbered(&p, 9), 5, 2); // missing: nothing happens
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn pump_writes_whole_lines_until_eof() {
        let d = dir("pump");
        let p = d.join("child.log");
        let pump = LogPump::start().unwrap();
        let (r, w) = pipe().unwrap();
        pump.add(r, &p, 1 << 20, 1).unwrap();
        let mut w = File::from(w);
        w.write_all(b"first\nsecond, in ").unwrap();
        w.flush().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "first\n", "a partial line waits");
        w.write_all(b"two writes\nno newline at the end").unwrap();
        drop(w);
        let t0 = std::time::Instant::now();
        while std::fs::read_to_string(&p).unwrap().lines().count() < 3 && t0.elapsed().as_secs() < 5 {
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "first\nsecond, in two writes\nno newline at the end\n");
        let _ = std::fs::remove_dir_all(&d);
    }
}
