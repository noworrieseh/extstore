//! Small Darwin APIs that the `libc` crate does not expose (or exposes
//! inconsistently): setattrlist(2) for birth/backup/change times, and the
//! xattr option bits used by the passthrough.

use libc::{c_char, c_int, c_ulong, c_void, size_t};

pub const ATTR_BIT_MAP_COUNT: u16 = 5;
pub const ATTR_CMN_CRTIME: u32 = 0x0000_0200;
pub const ATTR_CMN_CHGTIME: u32 = 0x0000_0800;
pub const ATTR_CMN_BKUPTIME: u32 = 0x0000_2000;
pub const FSOPT_NOFOLLOW: c_ulong = 0x0000_0001;

pub const ATTR_VOL_UUID: u32 = 0x0004_0000;
pub const ATTR_VOL_INFO: u32 = 0x8000_0000;

pub const XATTR_NOFOLLOW: c_int = 0x0001;
pub const XATTR_NOSECURITY: c_int = 0x0008;

pub const RENAME_SWAP: libc::c_uint = 0x0000_0002;
pub const RENAME_EXCL: libc::c_uint = 0x0000_0004;

/// COPYFILE_ACL | COPYFILE_STAT | COPYFILE_XATTR | COPYFILE_DATA
pub const COPYFILE_ALL: u32 = 0xF;

const BACKUP_EXCLUDE_XATTR: &std::ffi::CStr = c"com.apple.metadata:com_apple_backup_excludeItem";

/// Binary plist of the string "com.apple.backupd": the value
/// `tmutil addexclusion` writes (it takes ~10 s to do so; this is instant).
const BACKUP_EXCLUDE_VALUE: [u8; 61] = [
    0x62, 0x70, 0x6C, 0x69, 0x73, 0x74, 0x30, 0x30, 0x5F, 0x10, 0x11, 0x63, 0x6F, 0x6D, 0x2E, 0x61,
    0x70, 0x70, 0x6C, 0x65, 0x2E, 0x62, 0x61, 0x63, 0x6B, 0x75, 0x70, 0x64, 0x08, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x01, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1C,
];

/// Exclude `path` from Time Machine, the way `tmutil addexclusion` does
/// (a sticky exclusion that travels with the item). No-op if already set.
pub fn exclude_from_backups(path: &std::ffi::CStr) -> Result<(), c_int> {
    let name = BACKUP_EXCLUDE_XATTR.as_ptr();
    let present = unsafe { libc::getxattr(path.as_ptr(), name, std::ptr::null_mut(), 0, 0, 0) };
    if present >= 0 {
        return Ok(());
    }
    let rc = unsafe {
        libc::setxattr(
            path.as_ptr(),
            name,
            BACKUP_EXCLUDE_VALUE.as_ptr() as *const c_void,
            BACKUP_EXCLUDE_VALUE.len(),
            0,
            0,
        )
    };
    if rc == 0 { Ok(()) } else { Err(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO)) }
}

/// UUID of the volume mounted at `mount_point` (must be the volume root).
pub fn volume_uuid(mount_point: &std::ffi::CStr) -> Option<[u8; 16]> {
    #[repr(C)]
    struct Buf {
        length: u32,
        uuid: [u8; 16],
    }
    let mut al = AttrList {
        bitmapcount: ATTR_BIT_MAP_COUNT,
        volattr: ATTR_VOL_INFO | ATTR_VOL_UUID,
        ..Default::default()
    };
    let mut buf = Buf { length: 0, uuid: [0; 16] };
    let rc = unsafe {
        libc::getattrlist(
            mount_point.as_ptr(),
            &mut al as *mut AttrList as *mut c_void,
            &mut buf as *mut Buf as *mut c_void,
            std::mem::size_of::<Buf>(),
            0,
        )
    };
    if rc == 0 && buf.length as usize >= std::mem::size_of::<Buf>() {
        Some(buf.uuid)
    } else {
        None
    }
}

#[repr(C)]
#[derive(Default)]
pub struct AttrList {
    pub bitmapcount: u16,
    pub reserved: u16,
    pub commonattr: u32,
    pub volattr: u32,
    pub dirattr: u32,
    pub fileattr: u32,
    pub forkattr: u32,
}

impl AttrList {
    pub fn common(attr: u32) -> Self {
        AttrList {
            bitmapcount: ATTR_BIT_MAP_COUNT,
            commonattr: attr,
            ..Default::default()
        }
    }
}

unsafe extern "C" {
    pub fn setattrlist(
        path: *const c_char,
        attrlist: *mut AttrList,
        attrbuf: *mut c_void,
        attrbufsize: size_t,
        options: c_ulong,
    ) -> c_int;

    pub fn fsetattrlist(
        fd: c_int,
        attrlist: *mut AttrList,
        attrbuf: *mut c_void,
        attrbufsize: size_t,
        options: c_ulong,
    ) -> c_int;

    pub fn lchflags(path: *const c_char, flags: libc::c_uint) -> c_int;

    pub fn renamex_np(from: *const c_char, to: *const c_char, flags: libc::c_uint) -> c_int;
}
