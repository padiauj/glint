//! # Glint macOS backend
//!
//! - **Full scans** use `searchfs(2)`: the filesystem walks its own catalog
//!   (the APFS B-tree, or the HFS+ catalog file) and returns every entry's
//!   name, parent, type, size and mtime in bulk. There is no directory walk,
//!   and no privileges are needed: listing the 4.4M entries of a data volume
//!   takes about 45 s and 12 s of CPU.
//! - **Changes** come from FSEvents, which keeps a persistent log, so a
//!   restarted watcher replays what it missed (see [`watch`]).
//! - **Paths** follow the firmlinks between the system and data volumes (see
//!   [`volumes`]).

#![cfg(target_os = "macos")]

mod attrs;
mod scan;
mod sys;
mod volumes;
mod watch;

use glint_core::backend::{ChangeHandler, FileSystemBackend, JournalState, ScanProgress, VolumeInfo, WatchHandle};
use glint_core::{FileId, FileRecord};
use std::collections::HashSet;
use std::sync::Arc;
use tracing::{info, warn};
use volumes::{Mount, View};

/// The macOS filesystem backend (APFS and HFS+).
#[derive(Default)]
pub struct MacBackend;

impl MacBackend {
    pub fn new() -> Self {
        MacBackend
    }

    /// Whether the process runs as root. Nothing here requires it.
    pub fn has_elevated_privileges() -> bool {
        // SAFETY: no arguments, cannot fail.
        unsafe { libc::geteuid() == 0 }
    }

    /// Looks up current file sizes on a volume by file id.
    pub fn size_probe(&self, volume: &VolumeInfo) -> anyhow::Result<SizeProbe> {
        Ok(SizeProbe { dev: Mount::of(&volume.mount_point)?.dev })
    }
}

/// Reads one file's current size by file id.
pub struct SizeProbe {
    dev: i32,
}

impl SizeProbe {
    /// `(logical size, bytes allocated)` of a file, if it still exists.
    pub fn get(&mut self, file: FileId) -> Option<(u64, u64)> {
        attrs::lookup_id(self.dev, file.as_u64()).ok().flatten()?.sizes
    }
}

impl FileSystemBackend for MacBackend {
    fn list_volumes(&self) -> anyhow::Result<Vec<VolumeInfo>> {
        let volumes: Vec<VolumeInfo> =
            Mount::all()?.iter().filter(|m| m.indexable()).map(Mount::volume_info).collect();
        for v in &volumes {
            info!(mount = %v.mount_point, fs = %v.filesystem_type, watched = v.supports_change_journal, "Found volume");
        }
        Ok(volumes)
    }

    fn full_scan(
        &self,
        volume: &VolumeInfo,
        progress: Option<Arc<dyn ScanProgress>>,
    ) -> anyhow::Result<Vec<FileRecord>> {
        let start = std::time::Instant::now();
        let match_all = attrs::MatchAll::for_fs_type(&volume.filesystem_type);
        let entries = attrs::search_volume(&volume.mount_point, match_all, |n| {
            if let Some(p) = &progress {
                p.on_progress(n as u64, 0);
            }
        })
        .map_err(|e| anyhow::anyhow!("searchfs on {} failed: {}", volume.mount_point, e))?;
        let searched = start.elapsed();

        let records = scan::records(entries, &volume.id, &View::of(&volume.mount_point));
        let dirs = records.iter().filter(|r| r.is_dir).count() as u64;
        let files = records.len() as u64 - dirs;
        if let Some(p) = &progress {
            p.on_complete(files, dirs);
        }
        info!(
            volume = %volume.mount_point,
            files,
            dirs,
            search_ms = searched.as_millis() as u64,
            paths_ms = (start.elapsed() - searched).as_millis() as u64,
            "Scan complete"
        );
        Ok(records)
    }

    fn watch_changes(&self, volume: VolumeInfo, handler: Arc<dyn ChangeHandler>) -> anyhow::Result<WatchHandle> {
        if !volume.supports_change_journal {
            anyhow::bail!("{} is read-only; there is nothing to watch", volume.mount_point);
        }
        let dev = Mount::of(&volume.mount_point)?.dev;
        let since = match (&volume.journal_state, watch::history_id(dev)) {
            (Some(saved), Some(now)) if saved.journal_id == now => Some(saved.last_usn as u64),
            (Some(_), _) => {
                handler.on_journal_reset(volume.id.clone(), "the FSEvents history for this volume was reset".into());
                None
            }
            (None, _) => None,
        };
        // The folders that stand at firmlinks are top-level entries; their
        // own events (a child added) must not re-parent them.
        let ignore: HashSet<u64> = View::of(&volume.mount_point)
            .relocated_paths()
            .filter_map(|p| attrs::lookup_path(&p).ok().map(|e| e.id))
            .collect();
        let watcher = watch::Watcher::start(volume.id.clone(), &volume.mount_point, dev, since, ignore, handler)?;
        info!(volume = %volume.mount_point, resume_from = ?since, "Watching FSEvents");
        // Dropping the handle drops the watcher, which stops the stream.
        let (shutdown, _) = crossbeam_channel::bounded(1);
        Ok(WatchHandle::new(watcher, shutdown))
    }

    fn get_journal_state(&self, volume: &VolumeInfo) -> anyhow::Result<Option<JournalState>> {
        if !volume.supports_change_journal {
            return Ok(None);
        }
        let dev = Mount::of(&volume.mount_point)?.dev;
        let state = watch::current_position(dev);
        if state.is_none() {
            warn!(volume = %volume.mount_point, "No FSEvents history for this volume");
        }
        Ok(state)
    }

    fn name(&self) -> &'static str {
        "macos"
    }
}
