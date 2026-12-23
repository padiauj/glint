//! Turning a volume's catalog entries into index records with full paths.

use crate::attrs::Entry;
use crate::volumes::View;
use glint_core::{FileId, FileRecord, VolumeId};
use std::collections::HashMap;

/// Directory chains deeper than this are assumed to be a loop.
const MAX_DEPTH: usize = 4096;

/// Build records for `entries`, which are every entry on one volume.
///
/// Paths are built from parent links, each directory's once. A folder the
/// view relocates becomes a top-level entry at its shown path, and hidden
/// paths are left out.
pub fn records(entries: Vec<Entry>, volume: &VolumeId, view: &View) -> Vec<FileRecord> {
    // Every directory's path first, so the entries can then be consumed.
    let memo = {
        let dirs: HashMap<u64, usize> =
            entries.iter().enumerate().filter(|(_, e)| e.is_dir).map(|(i, e)| (e.id, i)).collect();
        let mut paths = DirPaths { entries: &entries, dirs: &dirs, view, memo: HashMap::with_capacity(dirs.len()) };
        for (i, e) in entries.iter().enumerate() {
            if e.is_dir && !e.is_volume_root() {
                paths.of_dir(i);
            }
        }
        paths.memo
    };

    let mut out = Vec::with_capacity(entries.len());
    for e in entries {
        if e.is_volume_root() {
            continue;
        }
        let (path, relocated) = match memo.get(&e.id) {
            Some((path, relocated)) if e.is_dir => (path.clone(), *relocated),
            _ => {
                let parent = memo.get(&e.parent).map_or(view.root.as_str(), |(p, _)| p.as_str());
                (format!("{}/{}", parent, e.name), false)
            }
        };
        if view.hidden.contains(&path) {
            continue;
        }
        out.push(FileRecord {
            id: FileId::new(e.id),
            parent_id: (!relocated).then_some(FileId::new(e.parent)),
            volume_id: volume.clone(),
            name: e.name,
            // Lowercase caches are filled in by whoever needs them.
            name_lower: String::new(),
            path_lower: String::new(),
            path,
            is_dir: e.is_dir,
            size: e.sizes.map(|s| s.0),
            allocated: e.sizes.map(|s| s.1),
            modified: e.modified,
            created: None,
        });
    }
    out
}

/// Memoized shown path of each directory, and whether the view relocated it.
struct DirPaths<'a> {
    entries: &'a [Entry],
    dirs: &'a HashMap<u64, usize>,
    view: &'a View,
    memo: HashMap<u64, (String, bool)>,
}

impl DirPaths<'_> {
    /// The directory entry with id `id`, unless it is the volume root.
    fn dir(&self, id: u64) -> Option<usize> {
        self.dirs.get(&id).copied().filter(|&i| !self.entries[i].is_volume_root())
    }

    fn of_dir(&mut self, index: usize) -> (&str, bool) {
        // Walk up to a directory whose path is known, then fill in downwards.
        let mut chain = Vec::new();
        let mut i = index;
        let mut base = loop {
            let e = &self.entries[i];
            if self.memo.contains_key(&e.id) {
                break Some(e.id);
            }
            chain.push(i);
            match self.dir(e.parent) {
                Some(p) if chain.len() < MAX_DEPTH => i = p,
                _ => break None,
            }
        };
        while let Some(i) = chain.pop() {
            let e = &self.entries[i];
            let parent = base.map_or(self.view.root.as_str(), |b| self.memo[&b].0.as_str());
            let built = format!("{}/{}", parent, e.name);
            let shown = self.view.place(&built);
            let entry = match shown == built {
                true => (built, false),
                false => (shown.to_string(), true),
            };
            self.memo.insert(e.id, entry);
            base = Some(e.id);
        }
        let (path, relocated) = &self.memo[&self.entries[index].id];
        (path, *relocated)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::volumes::{DATA_MOUNT, SYSTEM_MOUNT};

    fn dir(id: u64, parent: u64, name: &str) -> Entry {
        Entry { id, parent, name: name.into(), is_dir: true, modified: None, sizes: None }
    }

    fn file(id: u64, parent: u64, name: &str) -> Entry {
        Entry { id, parent, name: name.into(), is_dir: false, modified: None, sizes: Some((5, 4096)) }
    }

    const LINKS: &str = "/Users\tUsers\n/usr/local\tusr/local\n";

    fn shown(records: &[FileRecord]) -> Vec<(String, Option<u64>)> {
        let mut v: Vec<_> = records.iter().map(|r| (r.path.clone(), r.parent_id.map(|p| p.as_u64()))).collect();
        v.sort();
        v
    }

    #[test]
    fn data_volume_paths_follow_firmlinks() {
        let view = View::with_firmlinks(DATA_MOUNT, LINKS);
        // Children listed before their parents, as the catalog may return them.
        let entries = vec![
            file(40, 30, "notes.txt"),
            dir(30, 20, "me"),
            dir(20, 2, "Users"),
            dir(2, 2, "Macintosh HD - Data"),
            dir(50, 2, "usr"),
            dir(51, 50, "local"),
            file(52, 51, "tool"),
            file(60, 2, ".file"),
        ];
        let records = records(entries, &VolumeId::new(DATA_MOUNT), &view);
        assert_eq!(
            shown(&records),
            vec![
                ("/System/Volumes/Data/.file".to_string(), Some(2)),
                ("/System/Volumes/Data/usr".to_string(), Some(2)),
                ("/Users".to_string(), None),
                ("/Users/me".to_string(), Some(20)),
                ("/Users/me/notes.txt".to_string(), Some(30)),
                ("/usr/local".to_string(), None),
                ("/usr/local/tool".to_string(), Some(51)),
            ]
        );
        let notes = records.iter().find(|r| r.name == "notes.txt").unwrap();
        assert_eq!((notes.size, notes.allocated), (Some(5), Some(4096)));
    }

    #[test]
    fn system_volume_drops_firmlink_placeholders() {
        let view = View::with_firmlinks(SYSTEM_MOUNT, LINKS);
        let entries = vec![dir(20, 2, "Users"), dir(21, 2, "System"), dir(22, 2, "usr"), dir(23, 22, "local"), dir(24, 22, "bin")];
        let records = records(entries, &VolumeId::new(SYSTEM_MOUNT), &view);
        let paths: Vec<_> = shown(&records).into_iter().map(|(p, _)| p).collect();
        assert_eq!(paths, vec!["/System", "/usr", "/usr/bin"]);
    }
}
