// Copyright (c) 2026 Andrew Selkirk
// SPDX-License-Identifier: MIT

//! DiskArbitration for the supervisor: volume changes and eject approval.
//!
//! A thread of its own runs a `CFRunLoop` with a `DASession` and hands what
//! it sees to the supervisor's kqueue loop through a channel plus a pipe
//! (so the loop wakes up):
//!
//! * a disk appeared, disappeared, or its volume was mounted or unmounted
//!   (the volume path in its description changed): `Event::Changed`, and
//!   the supervisor tells the mounts on that volume to check their drive;
//! * an unmount (eject) of a volume is about to happen: `Event::Unmount`.
//!   The approval callback must answer quickly, so it waits at most
//!   `APPROVAL_WAIT` for the supervisor, which asks the mounts on that
//!   volume to finish what they are copying to it. The eject is always
//!   approved: extstore delays it a little, never refuses it.
//!
//! The CoreFoundation and DiskArbitration functions are declared here and
//! linked as frameworks; no crate is needed.

use std::ffi::c_void;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

/// Longest the approval callback waits for the mounts.
pub const APPROVAL_WAIT: Duration = Duration::from_secs(2);

type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFArrayRef = *const c_void;
type CFRunLoopRef = *const c_void;
type DASessionRef = *mut c_void;
type DADiskRef = *mut c_void;
type DADissenterRef = *mut c_void;

#[repr(C)]
struct CFUUIDBytes {
    bytes: [u8; 16],
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopDefaultMode: CFStringRef;
    fn CFRunLoopGetCurrent() -> CFRunLoopRef;
    fn CFRunLoopRun();
    fn CFDictionaryGetValue(dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFUUIDGetTypeID() -> usize;
    fn CFUUIDGetUUIDBytes(uuid: CFTypeRef) -> CFUUIDBytes;
    fn CFRelease(cf: CFTypeRef);
}

#[link(name = "DiskArbitration", kind = "framework")]
unsafe extern "C" {
    static kDADiskDescriptionVolumeUUIDKey: CFStringRef;
    fn DASessionCreate(allocator: *const c_void) -> DASessionRef;
    fn DASessionScheduleWithRunLoop(session: DASessionRef, run_loop: CFRunLoopRef, mode: CFStringRef);
    fn DARegisterDiskAppearedCallback(
        session: DASessionRef,
        matching: CFDictionaryRef,
        callback: extern "C" fn(DADiskRef, *mut c_void),
        context: *mut c_void,
    );
    fn DARegisterDiskDisappearedCallback(
        session: DASessionRef,
        matching: CFDictionaryRef,
        callback: extern "C" fn(DADiskRef, *mut c_void),
        context: *mut c_void,
    );
    fn DARegisterDiskDescriptionChangedCallback(
        session: DASessionRef,
        matching: CFDictionaryRef,
        watch: CFArrayRef,
        callback: extern "C" fn(DADiskRef, CFArrayRef, *mut c_void),
        context: *mut c_void,
    );
    fn DARegisterDiskUnmountApprovalCallback(
        session: DASessionRef,
        matching: CFDictionaryRef,
        callback: extern "C" fn(DADiskRef, *mut c_void) -> DADissenterRef,
        context: *mut c_void,
    );
    fn DADiskCopyDescription(disk: DADiskRef) -> CFDictionaryRef;
}

pub enum Event {
    /// Something happened to the volume with this UUID.
    Changed([u8; 16]),
    /// The volume is about to be unmounted; send on `done` once the mounts
    /// on it are ready (or have not answered in time).
    Unmount { uuid: [u8; 16], done: mpsc::SyncSender<()> },
}

struct Link {
    tx: Mutex<mpsc::Sender<Event>>,
    wake: OwnedFd,
}

static LINK: OnceLock<Link> = OnceLock::new();

fn post(ev: Event) {
    let Some(l) = LINK.get() else { return };
    if l.tx.lock().unwrap().send(ev).is_ok() {
        let one = [1u8];
        unsafe { libc::write(l.wake.as_raw_fd(), one.as_ptr().cast(), 1) };
    }
}

/// The volume UUID in a disk's description, if it has a volume.
fn uuid_of(disk: DADiskRef) -> Option<[u8; 16]> {
    unsafe {
        let desc = DADiskCopyDescription(disk);
        if desc.is_null() {
            return None;
        }
        let v = CFDictionaryGetValue(desc, kDADiskDescriptionVolumeUUIDKey);
        let out = (!v.is_null() && CFGetTypeID(v) == CFUUIDGetTypeID()).then(|| CFUUIDGetUUIDBytes(v).bytes);
        CFRelease(desc);
        out
    }
}

extern "C" fn appeared(disk: DADiskRef, _: *mut c_void) {
    if let Some(u) = uuid_of(disk) {
        post(Event::Changed(u));
    }
}

extern "C" fn described(disk: DADiskRef, _keys: CFArrayRef, _: *mut c_void) {
    if let Some(u) = uuid_of(disk) {
        post(Event::Changed(u));
    }
}

extern "C" fn unmount_approval(disk: DADiskRef, _: *mut c_void) -> DADissenterRef {
    if let Some(uuid) = uuid_of(disk) {
        let (done, wait) = mpsc::sync_channel(1);
        post(Event::Unmount { uuid, done });
        let _ = wait.recv_timeout(APPROVAL_WAIT);
    }
    std::ptr::null_mut() // approve
}

/// Start watching. Returns the events and the read end of the wake-up
/// pipe, which becomes readable whenever an event is waiting.
pub fn start() -> io::Result<(mpsc::Receiver<Event>, OwnedFd)> {
    let (wake_r, wake_w) = crate::logfile::pipe()?;
    let (tx, rx) = mpsc::channel();
    LINK.set(Link { tx: Mutex::new(tx), wake: wake_w })
        .map_err(|_| io::Error::other("DiskArbitration watcher started twice"))?;
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), String>>(1);
    std::thread::Builder::new().name("extstore-diskarb".into()).spawn(move || unsafe {
        let session = DASessionCreate(std::ptr::null());
        if session.is_null() {
            let _ = ready_tx.send(Err("DASessionCreate failed".into()));
            return;
        }
        let null = std::ptr::null();
        DARegisterDiskAppearedCallback(session, null, appeared, std::ptr::null_mut());
        DARegisterDiskDisappearedCallback(session, null, appeared, std::ptr::null_mut());
        DARegisterDiskDescriptionChangedCallback(session, null, null, described, std::ptr::null_mut());
        DARegisterDiskUnmountApprovalCallback(session, null, unmount_approval, std::ptr::null_mut());
        DASessionScheduleWithRunLoop(session, CFRunLoopGetCurrent(), kCFRunLoopDefaultMode);
        let _ = ready_tx.send(Ok(()));
        CFRunLoopRun();
    })?;
    match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(())) => Ok((rx, wake_r)),
        Ok(Err(e)) => Err(io::Error::other(e)),
        Err(_) => Err(io::Error::other("DiskArbitration thread did not start")),
    }
}
