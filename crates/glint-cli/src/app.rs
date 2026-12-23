//! Application state management.

use crate::platform::Backend;
use glint_core::ipc::{RemoteEngine, ServiceInfo};
use glint_core::{
    Config, FileSystemBackend, FlatEngine, SearchEngine, SearchQuery, SearchResult, VolumeId,
    VolumeInfo,
};
use std::sync::Arc;
use std::time::Instant;
use tracing::warn;

/// Shared application state.
///
/// If the Glint service is running, searches go to it (always current, no
/// index to load). Otherwise the per-user index file is loaded and used
/// directly.
pub struct App {
    /// Configuration
    pub config: Config,

    /// The search engine: the service if it is running, else the local index
    pub engine: Arc<dyn SearchEngine>,

    /// Connection to the service, when one is running
    pub remote: Option<Arc<RemoteEngine>>,

    /// The per-user index (left unloaded while the service is in use)
    pub index: Arc<FlatEngine>,

    /// Filesystem backend
    pub backend: Arc<Backend>,
}

impl App {
    /// Create a new application instance.
    ///
    /// With `local` set, the service is ignored even if it is running.
    pub fn new(config: Config, local: bool) -> anyhow::Result<Self> {
        let data_dir = config.index_dir()?;
        let backend = Arc::new(Backend::new());

        if !local {
            if let Some(remote) = RemoteEngine::connect().map(Arc::new) {
                return Ok(App {
                    config,
                    engine: remote.clone(),
                    remote: Some(remote),
                    index: Arc::new(FlatEngine::at(&data_dir)),
                    backend,
                });
            }
        }

        let index = Arc::new(FlatEngine::open(&data_dir)?);
        Ok(App {
            config,
            engine: index.clone(),
            remote: None,
            index,
            backend,
        })
    }

    /// Search, returning up to `limit` results and the total match count.
    pub fn search_counted(&self, query: &SearchQuery, limit: usize) -> anyhow::Result<(Vec<SearchResult>, usize)> {
        match &self.remote {
            Some(remote) => Ok(remote.search_counted(query, limit)?),
            None => Ok(self.index.search_counted(query, limit)),
        }
    }

    /// Status as reported by the service, if it is in use.
    pub fn service_info(&self) -> Option<ServiceInfo> {
        self.remote.as_ref().and_then(|r| r.info())
    }

    /// Fraction of a volume's files with a known size.
    pub fn size_coverage(&self, volume: &VolumeId) -> f64 {
        match self.service_info() {
            Some(info) => info
                .volumes
                .iter()
                .position(|v| &v.info.id == volume)
                .and_then(|i| info.size_coverage.get(i).copied())
                .unwrap_or(0.0),
            None => self.index.size_coverage(volume),
        }
    }

    /// An in-process copy of the index, for analyses that need all of it
    /// (disk usage). With the service running this is a snapshot of its index.
    pub fn snapshot(&self) -> anyhow::Result<Arc<FlatEngine>> {
        match &self.remote {
            Some(remote) => {
                let dir = remote.flush()?;
                let snapshot = FlatEngine::at(dir);
                snapshot.reload()?;
                Ok(Arc::new(snapshot))
            }
            None => Ok(self.index.clone()),
        }
    }

    /// Volumes selected by the configuration or by explicit request.
    pub fn volumes_to_index(&self, requested: &[String]) -> anyhow::Result<Vec<VolumeInfo>> {
        let available = self.backend.list_volumes()?;
        Ok(if requested.is_empty() {
            available
                .into_iter()
                .filter(|v| self.config.should_index_volume(&v.mount_point))
                .collect()
        } else {
            available
                .into_iter()
                .filter(|v| {
                    requested.iter().any(|r| {
                        v.mount_point.to_lowercase().starts_with(&r.to_lowercase())
                    })
                })
                .collect()
        })
    }

    /// Rebuild the local index from scratch.
    pub fn rebuild_index(&self, volumes: &[String]) -> anyhow::Result<()> {
        for volume in self.volumes_to_index(volumes)? {
            let report = index_volume(&self.backend, &self.index, volume)?;
            println!("  {}", report);
        }

        let start = Instant::now();
        self.index.save()?;
        println!("  index saved in {:.2}s", start.elapsed().as_secs_f64());
        Ok(())
    }
}

/// Scan one volume into `index`: names, then sizes. Returns the volume (with
/// the journal position to resume watching from) and a one-line report.
pub fn scan_volume(
    backend: &Backend,
    index: &FlatEngine,
    mut volume: VolumeInfo,
) -> anyhow::Result<(VolumeInfo, String)> {
    use glint_core::backend::LoggingProgress;

    // Note the journal position *before* scanning so that watching can replay
    // anything that changed during the scan.
    if let Ok(state) = backend.get_journal_state(&volume) {
        volume.journal_state = state;
    }

    let start = Instant::now();
    let progress = Arc::new(LoggingProgress::new(&volume.mount_point));
    let records = backend.full_scan(&volume, Some(progress))?;
    let scanned = start.elapsed();
    let had_sizes = records.iter().any(|r| r.size.is_some());
    let count = records.len();

    let start = Instant::now();
    index.add_volume_records(&volume, records);
    let mut report = format!(
        "{} {} entries scanned in {:.2}s, indexed in {:.2}s",
        volume.mount_point,
        count,
        scanned.as_secs_f64(),
        start.elapsed().as_secs_f64()
    );

    // Backends that cannot list sizes with the scan read them separately
    // (NTFS: from the MFT, which needs Administrator).
    if !had_sizes {
        let start = Instant::now();
        match backend.scan_sizes(&volume, None) {
            Ok(table) => {
                let applied = index.apply_sizes(&volume.id, &table);
                report.push_str(&format!(
                    "; sizes for {} files read from the MFT in {:.2}s",
                    applied,
                    start.elapsed().as_secs_f64()
                ));
            }
            Err(e) => {
                warn!(volume = %volume.mount_point, error = %e, "No file sizes");
                report.push_str(&format!("; file sizes unavailable: {}", e));
            }
        }
    }
    Ok((volume, report))
}

fn index_volume(backend: &Backend, index: &FlatEngine, volume: VolumeInfo) -> anyhow::Result<String> {
    scan_volume(backend, index, volume).map(|(_, report)| report)
}
