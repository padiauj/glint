//! The index-keeping loop shared by the service and `glint watch`.
//!
//! On start, every volume is brought up to date: scanned if it has never been
//! indexed (or its journal was reset), otherwise caught up by replaying the
//! change journal (USN on NTFS, FSEvents on macOS) from where the saved index
//! left off. After that the journal is followed live and each change is
//! applied to the in-memory index.

use crate::app::scan_volume;
use crate::platform::{Backend, SizeProbe};
use glint_core::backend::{ChangeHandler, ChangeHandlerMessage, ChangeKind, ChannelChangeHandler, WatchHandle};
use glint_core::ipc::ServiceHost;
use glint_core::{ChangeEvent, Config, FileSystemBackend, FlatEngine, SearchEngine, VolumeId, VolumeInfo};
use crossbeam_channel::RecvTimeoutError;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{error, info, warn};

/// How often a changed index is written to disk.
///
/// The file is a few hundred megabytes, and on a live system something
/// changes almost every second, so saving often would mean rewriting it
/// continuously. It does not need to be fresh: after a crash or power loss the
/// journal is replayed from the saved position. The index is also saved on
/// stop, after every scan, and whenever a client asks for a snapshot.
const SAVE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// State the pipe server shares with the loop.
#[derive(Default)]
pub struct Host {
    activity: Mutex<Option<String>>,
    rescan: AtomicBool,
}

impl ServiceHost for Host {
    fn activity(&self) -> Option<String> {
        self.activity.lock().clone()
    }

    fn request_rescan(&self) {
        self.rescan.store(true, Ordering::SeqCst);
    }
}

struct Daemon {
    index: Arc<FlatEngine>,
    backend: Arc<Backend>,
    handler: Arc<dyn ChangeHandler>,
    host: Arc<Host>,
    watchers: HashMap<VolumeId, WatchHandle>,
    probes: HashMap<VolumeId, SizeProbe>,
}

impl Daemon {
    /// Bring a volume up to date and start following its journal.
    fn attach(&mut self, volume: VolumeInfo) {
        let known = self
            .index
            .volume_states()
            .into_iter()
            .find(|s| s.info.id == volume.id);
        match known {
            Some(state) if !state.needs_rescan && state.journal_state.is_some() => {
                info!(
                    volume = %volume.mount_point,
                    entries = state.record_count,
                    "Catching up from the change journal"
                );
                let mut volume = volume;
                volume.journal_state = state.journal_state;
                self.watch(volume);
            }
            Some(state) if !state.needs_rescan && !volume.supports_change_journal => {
                info!(volume = %volume.mount_point, entries = state.record_count, "Read-only; not watching for changes");
            }
            Some(state) if !state.needs_rescan && !Backend::has_elevated_privileges() => {
                warn!(
                    volume = %volume.mount_point,
                    "Index has no journal position and there is no access to the journal; \
                     run as Administrator to keep it current"
                );
            }
            _ => self.rescan(volume),
        }
    }

    /// Scan a volume from scratch, then follow its journal from the position
    /// noted just before the scan.
    fn rescan(&mut self, volume: VolumeInfo) {
        // Stop the watcher first: it would be applying changes to data that
        // is about to be replaced.
        self.watchers.remove(&volume.id);
        *self.host.activity.lock() = Some(format!("Scanning {}", volume.mount_point));

        match scan_volume(&self.backend, &self.index, volume.clone()) {
            Ok((volume, report)) => {
                info!("{}", report);
                if let Err(e) = self.index.save() {
                    error!(error = %e, "Failed to save index");
                }
                self.watch(volume);
            }
            Err(e) => error!(volume = %volume.mount_point, error = %e, "Scan failed"),
        }
        *self.host.activity.lock() = None;
    }

    fn watch(&mut self, volume: VolumeInfo) {
        let id = volume.id.clone();
        if !volume.supports_change_journal {
            info!(volume = %volume.mount_point, "Read-only; not watching for changes");
            return;
        }
        if volume.journal_state.is_none() {
            warn!(volume = %volume.mount_point, "No change journal access; index will not be kept current");
            return;
        }
        if !self.probes.contains_key(&id) {
            match self.backend.size_probe(&volume) {
                Ok(probe) => {
                    self.probes.insert(id.clone(), probe);
                }
                Err(e) => warn!(volume = %volume.mount_point, error = %e, "File sizes will not be updated"),
            }
        }
        let mount = volume.mount_point.clone();
        match self.backend.watch_changes(volume, self.handler.clone()) {
            Ok(handle) => {
                info!(volume = %mount, "Following the change journal");
                self.watchers.insert(id, handle);
            }
            Err(e) => error!(volume = %mount, error = %e, "Cannot follow the change journal"),
        }
    }

    fn on_change(&mut self, event: ChangeEvent) {
        let (volume, file) = (event.volume_id.clone(), event.file_id);
        // A create, write or rename may have changed the file's size.
        let resize = !event.is_dir
            && matches!(event.kind, ChangeKind::Created | ChangeKind::Modified | ChangeKind::Renamed);
        self.index.apply_change(event);
        if resize {
            if let Some((size, allocated)) = self.probes.get_mut(&volume).and_then(|p| p.get(file)) {
                self.index.set_size(&volume, file, size, allocated);
            }
        }
    }
}

/// Run until `stop` is set.
pub fn run(
    index: Arc<FlatEngine>,
    backend: Arc<Backend>,
    config: &Config,
    host: Option<Arc<Host>>,
    stop: Arc<AtomicBool>,
) -> anyhow::Result<()> {
    let (handler, events) = ChannelChangeHandler::new();
    let mut daemon = Daemon {
        index,
        backend,
        handler: Arc::new(handler),
        host: host.unwrap_or_default(),
        watchers: HashMap::new(),
        probes: HashMap::new(),
    };

    let volumes: Vec<VolumeInfo> = daemon
        .backend
        .list_volumes()?
        .into_iter()
        .filter(|v| config.should_index_volume(&v.mount_point))
        .collect();
    if volumes.is_empty() {
        warn!("No volumes selected for indexing");
    }
    for volume in &volumes {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        daemon.attach(volume.clone());
    }

    let mut last_save = Instant::now();
    let mut applied = 0u64;
    let mut last_report = Instant::now();

    while !stop.load(Ordering::SeqCst) {
        if daemon.host.rescan.swap(false, Ordering::SeqCst) {
            info!("Rescan requested");
            for volume in &volumes {
                daemon.rescan(volume.clone());
            }
        }

        match events.recv_timeout(Duration::from_millis(500)) {
            Ok(ChangeHandlerMessage::Change(event)) => {
                daemon.on_change(event);
                applied += 1;
            }
            Ok(ChangeHandlerMessage::Position { volume_id, next_usn }) => {
                daemon.index.set_journal_position(&volume_id, next_usn);
            }
            Ok(ChangeHandlerMessage::JournalReset { volume_id, reason }) => {
                warn!(volume = %volume_id, reason = %reason, "Change journal was reset; rescanning");
                if let Some(volume) = volumes.iter().find(|v| v.id == volume_id) {
                    daemon.rescan(volume.clone());
                }
            }
            Ok(ChangeHandlerMessage::Error { volume_id, error }) => {
                error!(volume = %volume_id, error = %error, "Watch error");
            }
            Err(RecvTimeoutError::Timeout) => {
                // A quiet moment: drop what was inside directories deleted in
                // the last burst of changes.
                let pruned = daemon.index.prune_orphans();
                if pruned > 0 {
                    info!(entries = pruned, "Removed the contents of deleted directories");
                }
            }
            Err(RecvTimeoutError::Disconnected) => break,
        }

        if applied > 0 && last_report.elapsed() >= Duration::from_secs(60) {
            info!(changes = applied, "Applied file changes");
            applied = 0;
            last_report = Instant::now();
        }
        if last_save.elapsed() >= SAVE_INTERVAL {
            if let Err(e) = daemon.index.save_if_dirty() {
                error!(error = %e, "Failed to save index");
            }
            last_save = Instant::now();
        }
    }

    info!("Stopping");
    daemon.watchers.clear();
    daemon.index.save_if_dirty()?;
    Ok(())
}
