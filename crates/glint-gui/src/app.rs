//! Main application state and logic.

use crate::search::SearchState;
use crate::service::{self, ServiceStatus};
use crate::settings::Settings;
use crate::ui;
use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui;
use crate::space::SpaceState;
use glint_core::ipc::{self, RemoteEngine};
use glint_core::{Config, FlatEngine, SearchEngine};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Information about a volume (for UI selection)
#[derive(Clone)]
pub struct VolumeInfo {
    /// Mount point: `C:` on Windows, `/System/Volumes/Data` on macOS.
    pub mount: String,
    pub label: String,
    pub size: u64,
    pub selected: bool,
}

/// Main application state
pub struct GlintApp {
    pub search: SearchState,
    pub config: Config,
    pub settings: Settings,
    pub available_volumes: Vec<VolumeInfo>,
    pub dark_mode: bool,
    pub show_settings: bool,
    pub show_about: bool,
    pub show_index_builder: bool,
    pub status_message: String,
    pub service_status: ServiceStatus,
    pub enable_service_on_index: bool,

    /// The search engine
    pub engine: Arc<dyn SearchEngine>,

    /// The same engine, for index-specific operations (save, sizes, space usage)
    pub index: Arc<FlatEngine>,

    /// Connection to the background service, when it is running. Searches
    /// then go to the service, whose index is always current.
    pub remote: Option<Arc<RemoteEngine>>,
    last_service_probe: Instant,
    /// When the user asked for the service (install/start) and we are still
    /// waiting for it to answer.
    service_wanted_at: Option<Instant>,

    /// With the service in use, the disk usage view works on a snapshot of
    /// the service's index; this is the load in progress / whether it is loaded.
    space_sync: Option<Receiver<Result<(), String>>>,
    pub space_loaded: bool,

    /// A service operation (install/start/stop) running on a worker thread.
    service_task: Option<Receiver<Result<String, String>>>,

    /// `--build-index` was given: start building once the window is up.
    build_on_start: bool,

    /// Installs new releases in the background (macOS app bundle only).
    pub updater: Option<crate::update::Updater>,

    /// Which main view is showing
    pub view: View,

    /// Disk usage view state
    pub space: SpaceState,

    // Async indexing
    pub indexing: bool,
    pub index_started_at: Option<Instant>,
    pub index_progress: Option<IndexProgress>,
    index_rx: Option<Receiver<IndexWorkerMsg>>,
}

/// The main views of the window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Search,
    DiskUsage,
}

/// What the index worker is currently doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IndexPhase {
    #[default]
    Scanning,
    Building,
    /// Reading file sizes from the MFT; `files_scanned`/`dirs_scanned` hold
    /// records done / records total.
    Sizes,
    Saving,
}

#[derive(Debug, Clone, Default)]
pub struct IndexProgress {
    pub volume: Option<String>,
    pub phase: IndexPhase,
    pub files_scanned: u64,
    pub dirs_scanned: u64,
}

enum IndexWorkerMsg {
    Progress(IndexProgress),
    Done { total_records: usize, note: Option<String> },
    Error(String),
}

impl GlintApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        configure_fonts(&cc.egui_ctx);

        let config = Config::load().unwrap_or_default();
        let settings = Settings::load().unwrap_or_default();

        let available_volumes = detect_volumes(&settings.indexed_volumes);

        let data_dir = config.index_dir().unwrap_or_else(|_| {
            directories::ProjectDirs::from("org", "glint", "glint")
                .map(|p| p.data_dir().to_path_buf())
                .unwrap_or_else(|| std::path::PathBuf::from("."))
        });
        // Prefer the background service: it holds a live, always-current
        // index, so there is nothing to load here. Without it, fall back to
        // the per-user index file (one sequential read, a fraction of a second).
        let remote = RemoteEngine::connect().map(Arc::new);
        if let Some(remote) = &remote {
            // Status is polled in the background: the UI thread never waits
            // on the service.
            let ctx = cc.egui_ctx.clone();
            remote.start_polling(move || ctx.request_repaint());
        }
        let (engine, index): (Arc<dyn SearchEngine>, Arc<FlatEngine>) = match &remote {
            Some(remote) => (remote.clone(), Arc::new(FlatEngine::at(ipc::service_data_dir()))),
            None => {
                let index = Arc::new(FlatEngine::open(&data_dir).unwrap_or_else(|e| {
                    tracing::error!(error = %e, "Failed to open index, using in-memory index");
                    FlatEngine::new()
                }));
                (index.clone(), index)
            }
        };
        let entries = engine.stats().total_entries();
        let status_message = if remote.is_some() {
            format!("Connected to the Glint service - {} entries, live", format_number(entries as usize))
        } else if entries == 0 {
            "No index yet - use File > Build Index".to_string()
        } else {
            format!("Ready - {} entries indexed", format_number(entries as usize))
        };

        // `glint-gui --disk-usage [PATH]` opens straight into the space view.
        let args: Vec<String> = std::env::args().collect();
        let disk_usage = args.iter().position(|a| a == "--disk-usage");
        let mut space = SpaceState::default();
        if let Some(path) = disk_usage.and_then(|i| args.get(i + 1)) {
            space.open_path(path);
        }

        let service_status = service::get_service_status();

        Self {
            search: SearchState::new(Arc::clone(&engine)),
            config,
            settings,
            available_volumes,
            dark_mode: true,
            show_settings: false,
            show_about: false,
            show_index_builder: false,
            status_message,
            service_status,
            // `--build-index local` indexes in this process instead of via the service.
            enable_service_on_index: cfg!(windows) && !args.windows(2).any(|w| w[0] == "--build-index" && w[1] == "local"),
            engine,
            index,
            remote,
            last_service_probe: Instant::now(),
            service_wanted_at: None,
            space_sync: None,
            space_loaded: false,
            service_task: None,
            build_on_start: args.iter().any(|a| a == "--build-index"),
            updater: crate::update::Updater::start(cc.egui_ctx.clone()),
            view: if disk_usage.is_some() { View::DiskUsage } else { View::Search },
            space,

            indexing: false,
            index_started_at: None,
            index_progress: None,
            index_rx: None,
        }
    }

    /// Notice the service starting or stopping and switch engines to match.
    fn follow_service(&mut self, ctx: &egui::Context) {
        // While we wait for the service to appear (e.g. it is being
        // installed), keep checking even if the user does nothing.
        if self.remote.is_none() && (self.service_task.is_some() || self.awaiting_service()) {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        let interval = if self.remote.is_none() && self.awaiting_service() { 1 } else { 3 };
        if self.indexing || self.last_service_probe.elapsed() < Duration::from_secs(interval) {
            return;
        }
        self.last_service_probe = Instant::now();

        match &self.remote {
            None => {
                let Some(remote) = RemoteEngine::connect().map(Arc::new) else { return };
                let repaint = ctx.clone();
                remote.start_polling(move || repaint.request_repaint());
                self.service_wanted_at = None;
                self.engine = remote.clone();
                self.index = Arc::new(FlatEngine::at(ipc::service_data_dir()));
                self.remote = Some(remote);
                self.status_message = "Connected to the Glint service - results are live".to_string();
            }
            Some(remote) if !remote.is_alive() => {
                let data_dir = self.config.index_dir().unwrap_or_else(|_| ".".into());
                let index = Arc::new(FlatEngine::open(&data_dir).unwrap_or_else(|_| FlatEngine::new()));
                self.engine = index.clone();
                self.index = index;
                self.remote = None;
                self.status_message = "The Glint service stopped - using the local index".to_string();
            }
            Some(_) => return,
        }
        self.space_loaded = false;
        self.space_sync = None;
        self.search.set_engine(Arc::clone(&self.engine));
        self.refresh_service_status();
    }

    /// With the service in use, load a snapshot of its index for the disk
    /// usage view (the service writes it out first so it is up to date).
    fn sync_space_snapshot(&mut self, ctx: &egui::Context) {
        if let Some(rx) = &self.space_sync {
            match rx.try_recv() {
                Ok(result) => {
                    self.space_sync = None;
                    self.space_loaded = true;
                    if let Err(e) = result {
                        self.status_message = format!("Could not load disk usage data: {}", e);
                    }
                }
                Err(crossbeam_channel::TryRecvError::Empty) => {}
                Err(_) => self.space_sync = None,
            }
            return;
        }
        let Some(remote) = self.remote.clone() else { return };
        if self.space_loaded || self.view != View::DiskUsage {
            return;
        }
        let (tx, rx) = unbounded();
        let (index, ctx) = (Arc::clone(&self.index), ctx.clone());
        std::thread::spawn(move || {
            let result = remote
                .flush()
                .map_err(|e| e.to_string())
                .and_then(|_| index.reload().map_err(|e| e.to_string()));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.space_sync = Some(rx);
    }

    /// Whether disk usage data is being fetched from the service.
    pub fn space_syncing(&self) -> bool {
        self.space_sync.is_some()
    }

    pub fn reload_index(&mut self) {
        if self.remote.is_some() {
            // Search is always live; only the disk usage snapshot can be stale.
            self.space_loaded = false;
            self.search.mark_dirty();
            self.status_message = "Results are live from the Glint service".to_string();
            return;
        }
        // Pick up whatever is on disk now.
        self.search.clear();
        self.status_message = match self.index.reload() {
            Ok(()) => format!(
                "Index reloaded - {} entries",
                format_number(self.engine.stats().total_entries() as usize)
            ),
            Err(e) => format!("Failed to reload index: {}", e),
        };
        self.search.mark_dirty();
    }

    pub fn refresh_service_status(&mut self) {
        self.service_status = service::get_service_status();
    }

    /// True for a while after the user asked for the service to be installed
    /// or started, until it answers.
    fn awaiting_service(&self) -> bool {
        self.service_wanted_at.is_some_and(|t| t.elapsed() < Duration::from_secs(180))
    }

    /// Install, start or stop the service without ever blocking the UI.
    ///
    /// Elevated: the work runs on a worker thread. Not elevated: Windows shows
    /// its consent prompt for the command-line tool, which does the work in
    /// its own process. Either way this returns immediately.
    ///
    /// Returns whether the operation was started.
    pub fn service_operation(&mut self, operation: &'static str, ctx: &egui::Context) -> bool {
        if self.service_task.is_some() {
            self.status_message = "A service operation is already in progress...".to_string();
            return false;
        }
        if operation != "stop" && operation != "uninstall" {
            self.service_wanted_at = Some(Instant::now());
        }

        if !service::is_elevated() {
            return match service::request_elevation_for_service(operation) {
                Ok(()) => {
                    self.status_message = "Waiting for administrator approval...".to_string();
                    true
                }
                Err(e) => {
                    self.service_wanted_at = None;
                    self.status_message = format!("Could not {} the service: {}", operation, e);
                    false
                }
            };
        }

        self.status_message = format!("Service {} in progress...", operation);
        let (tx, rx) = unbounded();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let result = service::run_cli(operation)
                .map(|_| format!("Service {} done", operation))
                .map_err(|e| format!("Service {} failed: {}", operation, e));
            let _ = tx.send(result);
            ctx.request_repaint();
        });
        self.service_task = Some(rx);
        true
    }

    fn poll_service_task(&mut self) {
        let Some(rx) = &self.service_task else { return };
        match rx.try_recv() {
            Ok(result) => {
                self.service_task = None;
                self.status_message = match result {
                    Ok(message) => message,
                    Err(message) => {
                        self.service_wanted_at = None;
                        message
                    }
                };
                self.refresh_service_status();
                self.last_service_probe = Instant::now() - Duration::from_secs(10);
            }
            Err(crossbeam_channel::TryRecvError::Empty) => {}
            Err(_) => self.service_task = None,
        }
    }

    #[cfg(windows)]
    pub fn toggle_service(&mut self, ctx: &egui::Context) {
        let operation = match self.service_status {
            ServiceStatus::NotInstalled => "install",
            ServiceStatus::Stopped => "start",
            ServiceStatus::Running => "stop",
            ServiceStatus::Unknown => return,
        };
        self.service_operation(operation, ctx);
    }
}

impl eframe::App for GlintApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Poll async search results first
        self.search.poll_results();

        if std::mem::take(&mut self.build_on_start) {
            self.show_index_builder = true;
            self.start_index_build(ctx);
        }

        self.poll_service_task();
        self.follow_service(ctx);
        match self.remote.as_ref().and_then(|r| r.info()).and_then(|i| i.activity) {
            Some(activity) => {
                // e.g. a rescan: wait for it to finish before taking a snapshot.
                self.status_message = format!("Glint service: {}...", activity);
                self.space_loaded = false;
                ctx.request_repaint_after(Duration::from_millis(500));
            }
            None => self.sync_space_snapshot(ctx),
        }

        // Poll async index build progress
        if self.index_rx.is_some() {
            let rx = self.index_rx.take().unwrap();
            let mut keep_rx = true;

            while let Ok(msg) = rx.try_recv() {
                match msg {
                    IndexWorkerMsg::Progress(p) => {
                        self.index_progress = Some(p);
                        self.status_message = "Indexing...".to_string();
                    }
                    IndexWorkerMsg::Done { total_records, note } => {
                        self.indexing = false;
                        keep_rx = false;
                        let secs = self.index_started_at.map_or(0.0, |t| t.elapsed().as_secs_f64());
                        self.index_progress = None;
                        self.index_started_at = None;
                        self.status_message = format!(
                            "Indexed {} entries in {:.1}s{}",
                            format_number(total_records),
                            secs,
                            note.map(|n| format!(" - {}", n)).unwrap_or_default()
                        );
                        self.show_index_builder = false;
                        self.search.clear();
                        self.search.mark_dirty();
                    }
                    IndexWorkerMsg::Error(e) => {
                        self.indexing = false;
                        keep_rx = false;
                        self.index_progress = None;
                        self.index_started_at = None;
                        self.status_message = format!("Indexing failed: {}", e);
                    }
                }
            }

            if keep_rx {
                self.index_rx = Some(rx);
            }

            if self.indexing {
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
        if self.dark_mode {
            ctx.set_visuals(egui::Visuals::dark());
        } else {
            ctx.set_visuals(egui::Visuals::light());
        }

        handle_shortcuts(ctx, self);

        ui::title_bar(ctx, self);
        match self.view {
            View::Search => {
                ui::top_panel(ctx, self);
                ui::bottom_panel(ctx, self);
                ui::central_panel(ctx, self);
            }
            View::DiskUsage => {
                ui::bottom_panel(ctx, self);
                crate::space::panel(ctx, self);
            }
        }

        if self.show_settings {
            ui::settings_window(ctx, self);
        }
        if self.show_about {
            ui::about_window(ctx, self);
        }
        if self.show_index_builder {
            ui::index_builder_window(ctx, self);
        }

    }
}

impl GlintApp {
    /// Start building index asynchronously for selected volumes
    pub fn start_index_build(&mut self, ctx: &egui::Context) {
        let volumes: Vec<String> = self
            .available_volumes
            .iter()
            .filter(|v| v.selected)
            .map(|v| v.mount.clone())
            .collect();
        if volumes.is_empty() {
            self.status_message = "Please select at least one volume".to_string();
            return;
        }

        // Persist selected volumes
        self.settings.indexed_volumes = volumes.clone();
        if let Err(e) = self.settings.save() {
            self.status_message = format!("Failed to save settings: {}", e);
        }

        if self.indexing {
            self.status_message = "Index already running...".to_string();
            return;
        }

        // The service owns the index when it is running: have it rescan.
        // (Sent from a worker thread; the UI never waits on the service.)
        if let Some(remote) = self.remote.clone() {
            std::thread::spawn(move || {
                if let Err(e) = remote.rescan() {
                    tracing::warn!(error = %e, "Could not ask the service to rescan");
                }
            });
            self.status_message = "Asked the Glint service to rescan...".to_string();
            self.show_index_builder = false;
            return;
        }

        // With the background service requested, let it do the indexing: it
        // runs with the rights needed to read the MFT (seconds instead of a
        // minutes-long directory walk) and keeps the result current.
        if self.enable_service_on_index {
            self.refresh_service_status();
            let operation = match self.service_status {
                ServiceStatus::NotInstalled => Some("install"),
                ServiceStatus::Stopped => Some("start"),
                ServiceStatus::Running => {
                    // Running but not answering yet: just wait for it.
                    self.service_wanted_at = Some(Instant::now());
                    self.status_message = "Waiting for the Glint service...".to_string();
                    None
                }
                ServiceStatus::Unknown => None,
            };
            let started = match operation {
                Some(operation) => self.service_operation(operation, ctx),
                None => self.service_status == ServiceStatus::Running,
            };
            if started {
                self.show_index_builder = false;
                return;
            }
            // The service could not be used (declined, or its program is
            // missing): fall through and index here instead.
        }

        self.status_message = format!("Indexing volumes: {:?}...", volumes);
        self.indexing = true;
        self.index_started_at = Some(Instant::now());
        self.index_progress = Some(IndexProgress::default());

        let (tx, rx) = unbounded::<IndexWorkerMsg>();
        self.index_rx = Some(rx);

        // Share engine with worker
        let index = Arc::clone(&self.index);
        let ctx = ctx.clone();
        let selected = volumes.clone();
        std::thread::spawn(move || {
            #[cfg(any(windows, target_os = "macos"))]
            {
                #[cfg(windows)]
                use glint_backend_ntfs::NtfsBackend as Backend;
                #[cfg(target_os = "macos")]
                use glint_backend_macos::MacBackend as Backend;
                use glint_core::backend::{FileSystemBackend, ScanProgress};

                struct ChanProgress {
                    tx: Sender<IndexWorkerMsg>,
                    volume: String,
                    phase: IndexPhase,
                    ctx: egui::Context,
                }

                impl ScanProgress for ChanProgress {
                    fn on_progress(&self, files_scanned: u64, dirs_scanned: u64) {
                        let _ = self.tx.send(IndexWorkerMsg::Progress(IndexProgress {
                            volume: Some(self.volume.clone()),
                            phase: self.phase,
                            files_scanned,
                            dirs_scanned,
                        }));
                        self.ctx.request_repaint();
                    }

                    fn on_complete(&self, total_files: u64, total_dirs: u64) {
                        self.on_progress(total_files, total_dirs);
                    }
                }

                let backend = Backend::new();
                let mut total_records = 0usize;
                let mut note: Option<String> = None;

                let all_volumes = match backend.list_volumes() {
                    Ok(v) => v,
                    Err(e) => {
                        let _ = tx.send(IndexWorkerMsg::Error(e.to_string()));
                        return;
                    }
                };

                for volume in all_volumes {
                    if !selected.iter().any(|s| same_volume(s, &volume.mount_point)) {
                        tracing::debug!(volume=%volume.mount_point, selected=?selected, "Skipping volume (not selected)");
                        continue;
                    }

                    // The GUI enforces the selection; `Config::should_index_volume`
                    // is deliberately not consulted as well.
                    tracing::info!(volume=%volume.mount_point, volume_id=%volume.id, "Starting scan for selected volume");

                    // Note the journal position before scanning so the watcher
                    // can replay anything that changes during the scan.
                    let mut volume = volume;
                    if let Ok(state) = backend.get_journal_state(&volume) {
                        volume.journal_state = state;
                    }

                    let phase = |phase: IndexPhase| -> Arc<dyn ScanProgress> {
                        Arc::new(ChanProgress {
                            tx: tx.clone(),
                            volume: volume.mount_point.clone(),
                            phase,
                            ctx: ctx.clone(),
                        })
                    };

                    let records = match backend.full_scan(&volume, Some(phase(IndexPhase::Scanning))) {
                        Ok(records) => records,
                        Err(e) => {
                            let _ = tx.send(IndexWorkerMsg::Error(format!(
                                "Failed to scan {}: {}",
                                volume.mount_point, e
                            )));
                            return;
                        }
                    };
                    tracing::info!(volume=%volume.mount_point, records=records.len(), "Scan produced records");
                    total_records += records.len();
                    let had_sizes = records.iter().any(|r| r.size.is_some());

                    phase(IndexPhase::Building).on_progress(0, 0);
                    index.add_volume_records(&volume, records);

                    // Backends that cannot list sizes with the scan read them
                    // separately (NTFS: from the MFT, which needs Administrator).
                    if !had_sizes {
                        match backend.scan_sizes(&volume, Some(phase(IndexPhase::Sizes))) {
                            Ok(table) => {
                                index.apply_sizes(&volume.id, &table);
                            }
                            Err(e) => {
                                tracing::warn!(volume=%volume.mount_point, error=%e, "No file sizes");
                                note = Some(format!("file sizes unavailable ({})", e));
                            }
                        }
                    }
                }

                let _ = tx.send(IndexWorkerMsg::Progress(IndexProgress {
                    volume: None,
                    phase: IndexPhase::Saving,
                    ..Default::default()
                }));
                if let Err(e) = index.save() {
                    tracing::error!(error=%e, "Failed to save index");
                    note = Some(format!("could not save index: {}", e));
                }

                // If no volumes were scanned (e.g. filtered out), report engine stats.
                let total_records = if total_records == 0 {
                    index.stats().total_entries() as usize
                } else {
                    total_records
                };

                let _ = tx.send(IndexWorkerMsg::Done { total_records, note });
                ctx.request_repaint();
            }
            #[cfg(not(any(windows, target_os = "macos")))]
            {
                let _ = (selected, index, ctx);
                let _ = tx.send(IndexWorkerMsg::Error(
                    "Indexing is available on Windows and macOS only".to_string(),
                ));
            }
        });
    }
}

fn configure_fonts(ctx: &egui::Context) {
    // The system UI font first; egui's own fonts stay behind it for the
    // symbols it lacks.
    let mut fonts = egui::FontDefinitions::default();
    let system = if cfg!(target_os = "macos") {
        Some("/System/Library/Fonts/SFNS.ttf")
    } else if cfg!(windows) {
        Some("C:\\Windows\\Fonts\\segoeui.ttf")
    } else {
        None
    };
    if let Some(bytes) = system.and_then(|path| std::fs::read(path).ok()) {
        fonts.font_data.insert("system".into(), egui::FontData::from_owned(bytes).into());
        if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
            family.insert(0, "system".into());
        }
    }
    ctx.set_fonts(fonts);

    let mut style = (*ctx.style()).clone();
    style.spacing.item_spacing = egui::vec2(8.0, 4.0);
    style.spacing.button_padding = egui::vec2(8.0, 4.0);
    ctx.set_style(style);
}

fn handle_shortcuts(ctx: &egui::Context, app: &mut GlintApp) {
    if ctx.input(|i| i.key_pressed(egui::Key::F5)) {
        app.reload_index();
    }
    if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
        if !app.search.query.is_empty() {
            app.search.query.clear();
            app.search.clear();
        }
    }
    if ctx.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Comma)) {
        app.show_settings = !app.show_settings;
    }
}

pub fn format_number(n: usize) -> String {
    let s = n.to_string();
    let mut result = String::with_capacity(s.len() + s.len() / 3);
    for (i, c) in s.chars().rev().enumerate() {
        if i > 0 && i % 3 == 0 {
            result.push(',');
        }
        result.push(c);
    }
    result.chars().rev().collect()
}

pub fn format_size(bytes: u64) -> String {
    const KB: u64 = 1024;
    const MB: u64 = KB * 1024;
    const GB: u64 = MB * 1024;

    if bytes >= GB {
        format!("{:.2} GB", bytes as f64 / GB as f64)
    } else if bytes >= MB {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    } else if bytes >= KB {
        format!("{:.1} KB", bytes as f64 / KB as f64)
    } else {
        format!("{} B", bytes)
    }
}

/// Whether two names refer to the same volume: `C`, `C:` and `C:\` all do.
fn same_volume(a: &str, b: &str) -> bool {
    let norm = |v: &str| if v == "/" { v.to_string() } else { v.trim_end_matches([':', '\\', '/']).to_lowercase() };
    norm(a) == norm(b)
}

#[cfg(windows)]
fn detect_volumes(previously_selected: &[String]) -> Vec<VolumeInfo> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;
    use windows::Win32::Storage::FileSystem::{
        GetDiskFreeSpaceExW, GetDriveTypeW, GetVolumeInformationW,
    };

    const DRIVE_FIXED: u32 = 3;
    const DRIVE_REMOVABLE: u32 = 2;

    let mut volumes = Vec::new();

    for letter in 'A'..='Z' {
        let root: Vec<u16> = OsStr::new(&format!("{}:\\", letter))
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();

        unsafe {
            let drive_type = GetDriveTypeW(windows::core::PCWSTR(root.as_ptr()));
            if drive_type != DRIVE_FIXED && drive_type != DRIVE_REMOVABLE {
                continue;
            }

            let mut volume_name = [0u16; 261];
            let mut fs_name = [0u16; 261];
            let mut serial = 0u32;
            let mut max_component = 0u32;
            let mut flags = 0u32;

            let success = GetVolumeInformationW(
                windows::core::PCWSTR(root.as_ptr()),
                Some(&mut volume_name),
                Some(&mut serial),
                Some(&mut max_component),
                Some(&mut flags),
                Some(&mut fs_name),
            );
            if success.is_err() {
                continue;
            }

            let fs_string = String::from_utf16_lossy(
                &fs_name[..fs_name.iter().position(|&c| c == 0).unwrap_or(0)],
            );
            if fs_string != "NTFS" {
                continue;
            }

            let mut free_bytes = 0u64;
            let mut total_bytes = 0u64;
            let mut free_avail = 0u64;
            let _ = GetDiskFreeSpaceExW(
                windows::core::PCWSTR(root.as_ptr()),
                Some(&mut free_avail),
                Some(&mut total_bytes),
                Some(&mut free_bytes),
            );

            let label = String::from_utf16_lossy(
                &volume_name[..volume_name.iter().position(|&c| c == 0).unwrap_or(0)],
            );
            let label = if label.is_empty() {
                "Local Disk".to_string()
            } else {
                label
            };

            let mount = format!("{}:", letter);
            volumes.push(VolumeInfo {
                selected: previously_selected.is_empty() || previously_selected.iter().any(|s| same_volume(s, &mount)),
                mount,
                label,
                size: total_bytes,
            });
        }
    }

    volumes
}

#[cfg(target_os = "macos")]
fn detect_volumes(previously_selected: &[String]) -> Vec<VolumeInfo> {
    use glint_core::FileSystemBackend;
    let volumes = glint_backend_macos::MacBackend::new().list_volumes().unwrap_or_else(|e| {
        tracing::warn!(error = %e, "Cannot list volumes");
        Vec::new()
    });
    volumes
        .into_iter()
        .map(|v| VolumeInfo {
            selected: previously_selected.is_empty() || previously_selected.iter().any(|s| same_volume(s, &v.mount_point)),
            label: v.label.unwrap_or_default(),
            size: v.total_bytes.unwrap_or(0),
            mount: v.mount_point,
        })
        .collect()
}

#[cfg(not(any(windows, target_os = "macos")))]
fn detect_volumes(_previously_selected: &[String]) -> Vec<VolumeInfo> {
    Vec::new()
}
