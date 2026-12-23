//! Which volumes to index, and where their entries appear to users.
//!
//! Since macOS 10.15 the startup disk is two APFS volumes: a sealed, read-only
//! system volume mounted at `/`, and a data volume mounted at
//! `/System/Volumes/Data`. Firmlinks (listed in `/usr/share/firmlinks`) splice
//! data-volume folders into the system volume's tree, so `/Users` is really
//! `/System/Volumes/Data/Users`. The system volume holds an empty placeholder
//! at each firmlink.
//!
//! Glint indexes both volumes and shows entries where Finder and the shell
//! show them: data-volume folders behind a firmlink appear at the firmlink
//! (`/Users/...`), the placeholders are left out, and everything else on the
//! data volume keeps its real path under `/System/Volumes/Data`.

use glint_core::{VolumeId, VolumeInfo};
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::io;

pub const SYSTEM_MOUNT: &str = "/";
pub const DATA_MOUNT: &str = "/System/Volumes/Data";
const FIRMLINKS: &str = "/usr/share/firmlinks";

/// A mounted filesystem, from `getfsstat(2)`.
pub struct Mount {
    pub path: String,
    pub fs_type: String,
    pub flags: u32,
    /// `f_fsid.val[0]`: the device number `/.vol` and FSEvents use.
    pub dev: i32,
    pub total_bytes: u64,
    pub free_bytes: u64,
}

impl Mount {
    fn from_statfs(sf: &libc::statfs) -> Self {
        // SAFETY: the kernel NUL-terminates both fixed-size arrays.
        let text = |s: &[libc::c_char]| unsafe { CStr::from_ptr(s.as_ptr()) }.to_string_lossy().into_owned();
        Mount {
            path: text(&sf.f_mntonname),
            fs_type: text(&sf.f_fstypename),
            flags: sf.f_flags,
            // SAFETY: `fsid_t` is `{ int32_t val[2] }`; libc keeps the field private.
            dev: unsafe { std::ptr::read((&sf.f_fsid as *const libc::fsid_t).cast::<[i32; 2]>()) }[0],
            total_bytes: sf.f_blocks.saturating_mul(sf.f_bsize as u64),
            free_bytes: sf.f_bavail.saturating_mul(sf.f_bsize as u64),
        }
    }

    pub fn of(path: &str) -> io::Result<Self> {
        let c = CString::new(path).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
        // SAFETY: valid path and out pointer.
        let mut sf: libc::statfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statfs(c.as_ptr(), &mut sf) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Mount::from_statfs(&sf))
    }

    pub fn all() -> io::Result<Vec<Self>> {
        // SAFETY: a null buffer asks for the count; then a buffer of that size.
        let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
        if count < 0 {
            return Err(io::Error::last_os_error());
        }
        let mut buf: Vec<libc::statfs> = Vec::with_capacity(count as usize + 8);
        let bytes = (buf.capacity() * std::mem::size_of::<libc::statfs>()) as libc::c_int;
        let got = unsafe { libc::getfsstat(buf.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
        if got < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: getfsstat initialized the first `got` entries.
        unsafe { buf.set_len(got as usize) };
        Ok(buf.iter().map(Mount::from_statfs).collect())
    }

    pub fn read_only(&self) -> bool {
        self.flags & libc::MNT_RDONLY as u32 != 0
    }

    /// Local APFS and HFS+ volumes a user would browse, plus the data volume
    /// (hidden from Finder, but it is where the user's files live).
    pub fn indexable(&self) -> bool {
        let local = self.flags & libc::MNT_LOCAL as u32 != 0;
        let browsable = self.flags & libc::MNT_DONTBROWSE as u32 == 0;
        local && matches!(self.fs_type.as_str(), "apfs" | "hfs") && (browsable || self.path == DATA_MOUNT)
    }

    pub fn volume_info(&self) -> VolumeInfo {
        let label = match self.path.as_str() {
            SYSTEM_MOUNT => "macOS".to_string(),
            DATA_MOUNT => "Data".to_string(),
            p => p.rsplit('/').next().unwrap_or(p).to_string(),
        };
        let fs = if self.fs_type == "hfs" { "HFS+" } else { "APFS" };
        VolumeInfo::new(VolumeId::new(self.path.clone()), self.path.clone(), fs)
            .with_label(label)
            .with_capacity(self.total_bytes, self.free_bytes)
            .with_change_journal_support(!self.read_only())
    }
}

/// Where a volume's entries appear in the hierarchy users see.
#[derive(Debug, Default)]
pub struct View {
    /// Mount point without a trailing slash (empty for `/`).
    pub root: String,
    /// Folders shown somewhere other than under `root`, keyed by their path
    /// relative to the volume: `Users` is shown as `/Users`.
    pub relocated: HashMap<String, String>,
    /// Paths left out: the system volume's empty firmlink placeholders.
    pub hidden: HashSet<String>,
}

impl View {
    pub fn of(mount: &str) -> Self {
        let firmlinks = match mount {
            SYSTEM_MOUNT | DATA_MOUNT => std::fs::read_to_string(FIRMLINKS).unwrap_or_default(),
            _ => String::new(),
        };
        Self::with_firmlinks(mount, &firmlinks)
    }

    /// `firmlinks` has one `<shown path>\t<path in the data volume>` per line.
    pub fn with_firmlinks(mount: &str, firmlinks: &str) -> Self {
        let links = firmlinks.lines().filter_map(|l| l.split_once('\t'));
        let mut view = View { root: mount.trim_end_matches('/').to_string(), ..View::default() };
        match mount {
            DATA_MOUNT => view.relocated = links.map(|(shown, target)| (target.to_string(), shown.to_string())).collect(),
            SYSTEM_MOUNT => view.hidden = links.map(|(shown, _)| shown.to_string()).collect(),
            _ => {}
        }
        view
    }

    /// Where a folder at `path` (as built from its parent) is really shown.
    pub fn place<'a>(&'a self, path: &'a str) -> &'a str {
        path.strip_prefix(self.root.as_str())
            .and_then(|rel| rel.strip_prefix('/'))
            .and_then(|rel| self.relocated.get(rel))
            .map_or(path, String::as_str)
    }

    /// Paths, as the data volume sees them, of the relocated folders.
    pub fn relocated_paths(&self) -> impl Iterator<Item = String> + '_ {
        self.relocated.keys().map(|rel| format!("{}/{}", self.root, rel))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINKS: &str = "/Users\tUsers\n/usr/local\tusr/local\n/System/Library/Caches\tSystem/Library/Caches\n";

    #[test]
    fn data_volume_folders_appear_at_their_firmlinks() {
        let v = View::with_firmlinks(DATA_MOUNT, LINKS);
        assert_eq!(v.place("/System/Volumes/Data/Users"), "/Users");
        assert_eq!(v.place("/System/Volumes/Data/usr/local"), "/usr/local");
        assert_eq!(v.place("/System/Volumes/Data/System/Library/Caches"), "/System/Library/Caches");
        assert_eq!(v.place("/System/Volumes/Data/usr"), "/System/Volumes/Data/usr");
        assert_eq!(v.place("/Users/me/Users"), "/Users/me/Users");
        assert!(v.hidden.is_empty());
    }

    #[test]
    fn system_volume_hides_firmlink_placeholders() {
        let v = View::with_firmlinks(SYSTEM_MOUNT, LINKS);
        assert_eq!(v.root, "");
        assert!(v.hidden.contains("/Users") && v.hidden.contains("/usr/local"));
        assert_eq!(v.place("/usr/local"), "/usr/local");
    }

    #[test]
    fn this_machine_has_its_startup_volumes() {
        let mounts = Mount::all().unwrap();
        let indexable: Vec<_> = mounts.iter().filter(|m| m.indexable()).map(|m| m.path.as_str()).collect();
        assert!(indexable.contains(&SYSTEM_MOUNT), "{indexable:?}");
        assert!(indexable.contains(&DATA_MOUNT), "{indexable:?}");
        assert!(Mount::of(SYSTEM_MOUNT).unwrap().read_only());
        assert!(!Mount::of(DATA_MOUNT).unwrap().read_only());
    }
}
