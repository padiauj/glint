//! Reading catalog entries: `searchfs(2)` for a whole volume, `getattrlist(2)`
//! for one entry by file id.
//!
//! Both return the same attribute layout, requested by [`attributes`]. The
//! kernel packs attributes in bit order, 4-byte aligned:
//!
//! | offset | attribute                                          |
//! |--------|----------------------------------------------------|
//! | 0      | `u32` length of this entry                         |
//! | 4      | `attrreference_t` to the NUL-terminated name       |
//! | 12     | `fsobj_type_t` object type                         |
//! | 16     | `timespec` modification time                       |
//! | 32     | `u64` file id                                      |
//! | 40     | `u64` parent directory's file id                   |
//! | 48     | `off_t` bytes allocated (files only)               |
//! | 56     | `off_t` logical size (files only)                  |
//!
//! File attributes are left out for directories, so the name's offset tells
//! whether the two sizes are present.

use crate::sys;
use chrono::{DateTime, Utc};
use std::ffi::CString;
use std::io;

/// One catalog entry.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub id: u64,
    pub parent: u64,
    pub name: String,
    pub is_dir: bool,
    pub modified: Option<DateTime<Utc>>,
    /// `(logical size, bytes allocated)`; `None` for directories.
    pub sizes: Option<(u64, u64)>,
}

/// File id of a volume's root directory, on both APFS and HFS+.
pub const ROOT_ID: u64 = 2;

impl Entry {
    pub fn is_volume_root(&self) -> bool {
        self.id == ROOT_ID
    }
}

const VDIR: u32 = 2;
/// Name offset (relative to its `attrreference_t`) when no file sizes follow.
const NAME_OFFSET_WITHOUT_SIZES: i32 = 44;

fn attributes() -> libc::attrlist {
    libc::attrlist {
        bitmapcount: libc::ATTR_BIT_MAP_COUNT,
        reserved: 0,
        commonattr: libc::ATTR_CMN_NAME
            | libc::ATTR_CMN_OBJTYPE
            | libc::ATTR_CMN_MODTIME
            | libc::ATTR_CMN_FILEID
            | libc::ATTR_CMN_PARENTID,
        volattr: 0,
        dirattr: 0,
        fileattr: libc::ATTR_FILE_ALLOCSIZE | libc::ATTR_FILE_DATALENGTH,
        forkattr: 0,
    }
}

fn read<const N: usize>(buf: &[u8], at: usize) -> Option<[u8; N]> {
    buf.get(at..at + N)?.try_into().ok()
}

/// Parse the entry at the start of `buf`, returning it and its length.
pub fn parse_entry(buf: &[u8]) -> Option<(Entry, usize)> {
    let len = u32::from_ne_bytes(read(buf, 0)?) as usize;
    let entry = buf.get(..len)?;
    let name_off = i32::from_ne_bytes(read(entry, 4)?);
    let name_len = u32::from_ne_bytes(read(entry, 8)?) as usize;
    let name_start = 4usize.checked_add_signed(name_off as isize)?;
    let name = entry.get(name_start..name_start.checked_add(name_len)?)?;
    let name = name.strip_suffix(&[0]).unwrap_or(name);
    let is_dir = u32::from_ne_bytes(read(entry, 12)?) == VDIR;
    let secs = i64::from_ne_bytes(read(entry, 16)?);
    let nanos = i64::from_ne_bytes(read(entry, 24)?);
    let sizes = if name_off > NAME_OFFSET_WITHOUT_SIZES {
        let allocated = i64::from_ne_bytes(read(entry, 48)?);
        let size = i64::from_ne_bytes(read(entry, 56)?);
        Some((size.max(0) as u64, allocated.max(0) as u64))
    } else {
        None
    };
    let parsed = Entry {
        id: u64::from_ne_bytes(read(entry, 32)?),
        parent: u64::from_ne_bytes(read(entry, 40)?),
        name: String::from_utf8_lossy(name).into_owned(),
        is_dir,
        modified: DateTime::from_timestamp(secs, nanos.clamp(0, 999_999_999) as u32),
        sizes,
    };
    Some((parsed, len))
}

fn c_path(path: &str) -> io::Result<CString> {
    CString::new(path).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))
}

/// A search condition every entry on a volume meets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MatchAll {
    /// A partial match against the empty name (APFS).
    EmptyName,
    /// A modification time from 1970 on. HFS+ matches nothing against an
    /// empty name and compares dates unsigned, so this is as wide as it gets
    /// there; entries dated before 1970 are missed.
    ModifiedSince1970,
}

impl MatchAll {
    pub fn for_fs_type(fs_type: &str) -> Self {
        if fs_type.eq_ignore_ascii_case("hfs") || fs_type.eq_ignore_ascii_case("HFS+") {
            MatchAll::ModifiedSince1970
        } else {
            MatchAll::EmptyName
        }
    }

    /// The search attribute and its two parameter blocks (lower and upper
    /// bound; for names only the first is used). Each block is a `u32`
    /// length followed by the value.
    fn params(self) -> (libc::attrgroup_t, Vec<u8>, Vec<u8>) {
        fn block(value: &[u8]) -> Vec<u8> {
            let mut b = ((4 + value.len()) as u32).to_ne_bytes().to_vec();
            b.extend_from_slice(value);
            b
        }
        match self {
            MatchAll::EmptyName => {
                // attrreference_t { offset 8, length 1 } then the empty name.
                let mut name = 8i32.to_ne_bytes().to_vec();
                name.extend_from_slice(&1u32.to_ne_bytes());
                name.extend_from_slice(&[0; 4]);
                (libc::ATTR_CMN_NAME, block(&name), block(&name))
            }
            MatchAll::ModifiedSince1970 => {
                let time = |secs: i64| [secs.to_ne_bytes(), 0i64.to_ne_bytes()].concat();
                (libc::ATTR_CMN_MODTIME, block(&time(0)), block(&time(u32::MAX as i64)))
            }
        }
    }
}

/// Every entry on the volume mounted at `mount`, straight from its catalog.
///
/// `batch` is called after each chunk with the number of entries so far.
pub fn search_volume(mount: &str, match_all: MatchAll, mut batch: impl FnMut(usize)) -> io::Result<Vec<Entry>> {
    let (search_attr, mut p1, mut p2) = match_all.params();
    let mut ret = attributes();
    let mut buf = vec![0u8; 4 << 20];
    let path = c_path(mount)?;

    let mut block = sys::fssearchblock {
        returnattrs: &mut ret,
        returnbuffer: buf.as_mut_ptr().cast(),
        returnbuffersize: buf.len(),
        maxmatches: 1 << 20,
        timelimit: libc::timeval { tv_sec: 0, tv_usec: 0 },
        searchparams1: p1.as_mut_ptr().cast(),
        sizeofsearchparams1: p1.len(),
        searchparams2: p2.as_mut_ptr().cast(),
        sizeofsearchparams2: p2.len(),
        searchattrs: libc::attrlist {
            bitmapcount: libc::ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: search_attr,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: 0,
        },
    };
    // SAFETY: plain-old-data the kernel fills in.
    let mut state: sys::searchstate = unsafe { std::mem::zeroed() };
    let mut options =
        sys::SRCHFS_START | sys::SRCHFS_MATCHPARTIALNAMES | sys::SRCHFS_MATCHFILES | sys::SRCHFS_MATCHDIRS;

    let mut entries = Vec::new();
    loop {
        let mut matches: libc::c_ulong = 0;
        // SAFETY: every pointer in `block` refers to a live local above.
        let rc = unsafe {
            sys::searchfs(path.as_ptr(), &mut block, &mut matches, sys::SCRIPT_UTF8, options, &mut state)
        };
        let err = (rc != 0).then(io::Error::last_os_error);
        let mut rest = &buf[..];
        for _ in 0..matches {
            let (entry, len) = parse_entry(rest)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed searchfs entry"))?;
            entries.push(entry);
            rest = &rest[len..];
        }
        batch(entries.len());
        match err {
            None => return Ok(entries),
            Some(e) if e.raw_os_error() == Some(libc::EAGAIN) => options &= !sys::SRCHFS_START,
            Some(e) => return Err(e),
        }
    }
}

/// The entry at `path`, without following a final symlink.
pub fn lookup_path(path: &str) -> io::Result<Entry> {
    let path = c_path(path)?;
    let mut list = attributes();
    let mut buf = [0u8; 4096];
    // SAFETY: valid path, attribute list and buffer for the call's duration.
    let rc = unsafe {
        libc::getattrlist(
            path.as_ptr(),
            (&mut list as *mut libc::attrlist).cast(),
            buf.as_mut_ptr().cast(),
            buf.len(),
            libc::FSOPT_NOFOLLOW as _,
        )
    };
    if rc != 0 {
        return Err(io::Error::last_os_error());
    }
    parse_entry(&buf)
        .map(|(e, _)| e)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed getattrlist reply"))
}

/// The entry with file id `id` on device `dev`, or `None` if there is none.
///
/// `/.vol/<device>/<file id>` names any entry by id, so this works no matter
/// where the entry has moved and does not need the path an event reported.
pub fn lookup_id(dev: i32, id: u64) -> io::Result<Option<Entry>> {
    match lookup_path(&format!("/.vol/{dev}/{id}")) {
        Ok(e) => Ok(Some(e)),
        Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry_bytes(id: u64, parent: u64, name: &str, sizes: Option<(i64, i64)>) -> Vec<u8> {
        let fixed = if sizes.is_some() { 64 } else { 48 };
        let mut b = vec![0u8; fixed];
        let name_len = name.len() + 1;
        b[4..8].copy_from_slice(&((fixed - 4) as i32).to_ne_bytes());
        b[8..12].copy_from_slice(&(name_len as u32).to_ne_bytes());
        b[12..16].copy_from_slice(&(if sizes.is_some() { 1u32 } else { VDIR }).to_ne_bytes());
        b[16..24].copy_from_slice(&1_700_000_000i64.to_ne_bytes());
        b[32..40].copy_from_slice(&id.to_ne_bytes());
        b[40..48].copy_from_slice(&parent.to_ne_bytes());
        if let Some((allocated, size)) = sizes {
            b[48..56].copy_from_slice(&allocated.to_ne_bytes());
            b[56..64].copy_from_slice(&size.to_ne_bytes());
        }
        b.extend_from_slice(name.as_bytes());
        b.push(0);
        while b.len() % 4 != 0 {
            b.push(0);
        }
        let len = b.len() as u32;
        b[0..4].copy_from_slice(&len.to_ne_bytes());
        b
    }

    #[test]
    fn parses_files_and_directories() {
        let mut buf = entry_bytes(10, 2, "Users", None);
        buf.extend(entry_bytes(11, 10, "résumé.pdf", Some((8192, 5000))));

        let (dir, len) = parse_entry(&buf).unwrap();
        assert_eq!((dir.id, dir.parent, dir.name.as_str(), dir.is_dir, dir.sizes), (10, 2, "Users", true, None));
        let (file, _) = parse_entry(&buf[len..]).unwrap();
        assert_eq!(file.name, "résumé.pdf");
        assert!(!file.is_dir);
        assert_eq!(file.sizes, Some((5000, 8192)));
        assert_eq!(file.modified.unwrap().timestamp(), 1_700_000_000);
    }

    #[test]
    fn rejects_truncated_entries() {
        let buf = entry_bytes(10, 2, "Users", None);
        assert!(parse_entry(&buf[..buf.len() - 4]).is_none());
        assert!(parse_entry(&buf[..3]).is_none());
    }

    #[test]
    fn looks_up_entries_by_path_and_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe.txt");
        std::fs::write(&path, b"hello").unwrap();
        let by_path = lookup_path(path.to_str().unwrap()).unwrap();
        assert_eq!(by_path.name, "probe.txt");
        assert_eq!(by_path.sizes.map(|s| s.0), Some(5));

        let dev = crate::volumes::Mount::of(dir.path().to_str().unwrap()).unwrap().dev;
        let by_id = lookup_id(dev, by_path.id).unwrap().unwrap();
        assert_eq!(by_id, by_path);

        std::fs::remove_file(&path).unwrap();
        assert_eq!(lookup_id(dev, by_path.id).unwrap(), None);
    }
}
