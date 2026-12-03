//! Open file and directory handles stored in `fuse_file_info::fh`.
//!
//! Every handle is a `Box<Handle>` turned into a raw pointer, so any
//! callback that receives a `fuse_file_info` can tell files from
//! directories.

use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::fuse_sys::fuse_file_info;
use crate::lru::FileKey;
use crate::union::MergedEntry;

pub enum Handle {
    File(FileHandle),
    Dir(DirHandle),
}

pub struct FileHandle {
    pub fd: c_int,
    /// Mount-relative path at open time (the file may be renamed while
    /// open; release asks the kernel for the current path instead).
    pub rel: Vec<u8>,
    /// Opened read-only from the external drive (not copied up).
    pub on_external: bool,
    /// Contents or metadata changed through this handle: queue a copy to
    /// the drive when it is released.
    pub dirty: AtomicBool,
    /// Inode of the local file, which must not be evicted while open.
    pub key: Option<FileKey>,
}

impl FileHandle {
    pub fn new(fd: c_int, rel: Vec<u8>, on_external: bool, dirty: bool, key: Option<FileKey>) -> Self {
        FileHandle { fd, rel, on_external, dirty: AtomicBool::new(dirty), key }
    }

    pub fn mark_dirty(&self) {
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Current absolute path of the open local file (follows renames).
    pub fn current_path(&self) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        if unsafe { libc::fcntl(self.fd, libc::F_GETPATH, buf.as_mut_ptr()) } == -1 {
            return None;
        }
        let n = buf.iter().position(|&c| c == 0)?;
        buf.truncate(n);
        Some(buf)
    }
}

/// Directories are listed into a snapshot (a merge of both trees) so no
/// descriptor on the external drive is held open while a directory is. The
/// snapshot is taken whenever a listing starts at offset 0, never at
/// opendir: macFUSE may serve a listing through a different open handle of
/// the same directory, so a snapshot taken at opendir can be used much later
/// and be stale.
pub struct DirHandle {
    pub rel: Vec<u8>,
    pub entries: std::sync::Mutex<Vec<MergedEntry>>,
}

impl Handle {
    pub fn into_fh(self) -> u64 {
        Box::into_raw(Box::new(self)) as u64
    }

    /// Borrow the handle behind `fi`, if any.
    ///
    /// # Safety
    /// `fi` must be null or point to a `fuse_file_info` whose `fh` is zero or
    /// came from `into_fh` and has not been released.
    pub unsafe fn get<'a>(fi: *mut fuse_file_info) -> Option<&'a Handle> {
        unsafe {
            if fi.is_null() || (*fi).fh == 0 {
                None
            } else {
                Some(&*((*fi).fh as *const Handle))
            }
        }
    }

    /// The file handle behind `fi`, if it is one.
    ///
    /// # Safety
    /// As for `get`.
    pub unsafe fn file<'a>(fi: *mut fuse_file_info) -> Option<&'a FileHandle> {
        match unsafe { Self::get(fi) } {
            Some(Handle::File(f)) => Some(f),
            _ => None,
        }
    }

    /// The directory handle behind `fi`, if it is one.
    ///
    /// # Safety
    /// As for `get`.
    pub unsafe fn dir<'a>(fi: *mut fuse_file_info) -> Option<&'a DirHandle> {
        match unsafe { Self::get(fi) } {
            Some(Handle::Dir(d)) => Some(d),
            _ => None,
        }
    }

    /// Take ownership back (release / releasedir). Clears `fh`.
    ///
    /// # Safety
    /// As for `get`; the handle must not be used again.
    pub unsafe fn take(fi: *mut fuse_file_info) -> Option<Box<Handle>> {
        unsafe {
            if fi.is_null() || (*fi).fh == 0 {
                return None;
            }
            let h = Box::from_raw((*fi).fh as *mut Handle);
            (*fi).fh = 0;
            Some(h)
        }
    }
}

impl Drop for Handle {
    fn drop(&mut self) {
        if let Handle::File(f) = self {
            unsafe { libc::close(f.fd) };
        }
    }
}
