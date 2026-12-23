//! The Glint background service.
//!
//! `glint service run` is the service itself: it keeps the index in memory,
//! follows the NTFS change journal so the index stays current, and answers
//! searches over a named pipe. Started by the Service Control Manager it runs
//! as a Windows service; started from a console it runs in the foreground
//! (handy for trying it out: Ctrl+C stops it).
//!
//! The other subcommands install and control it.

mod pipe;
mod scm;

use crate::daemon;
use clap::Subcommand;
use glint_backend_ntfs::NtfsBackend;
use glint_core::ipc::{self, RemoteEngine};
use glint_core::{Config, FlatEngine};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use tracing_subscriber::{fmt, prelude::*, EnvFilter};

pub const SERVICE_NAME: &str = "GlintIndexService";
const DISPLAY_NAME: &str = "Glint Index Service";
const DESCRIPTION: &str =
    "Keeps the Glint file index current and answers searches from the Glint apps.";

#[derive(Subcommand)]
pub enum ServiceCommand {
    /// Install and start the service (run as Administrator)
    Install,
    /// Stop and remove the service and its index (run as Administrator)
    Uninstall,
    /// Start the installed service
    Start,
    /// Stop the service
    Stop,
    /// Show whether the service is installed, running and answering
    Status,
    /// Run the service (used by Windows; from a console it runs in the foreground)
    Run,
}

pub fn run(command: ServiceCommand) -> anyhow::Result<()> {
    match command {
        ServiceCommand::Run => run_service(),
        ServiceCommand::Install => install(),
        ServiceCommand::Uninstall => uninstall(),
        ServiceCommand::Start => sc(&["start", SERVICE_NAME]).map(|_| println!("Service started.")),
        ServiceCommand::Stop => sc(&["stop", SERVICE_NAME]).map(|_| println!("Service stopping.")),
        ServiceCommand::Status => status(),
    }
}

// ---------------------------------------------------------------------------
// Running
// ---------------------------------------------------------------------------

fn init_logging(to_file: bool) {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    if to_file {
        let dir = ipc::service_data_dir();
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("service.log");
        // Keep the log from growing without bound.
        if std::fs::metadata(&path).map(|m| m.len() > 4 << 20).unwrap_or(false) {
            let _ = std::fs::rename(&path, dir.join("service.log.old"));
        }
        if let Ok(file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
            let _ = tracing_subscriber::registry()
                .with(fmt::layer().with_ansi(false).with_target(false).with_writer(std::sync::Mutex::new(file)))
                .with(filter)
                .try_init();
            return;
        }
    }
    let _ = tracing_subscriber::registry()
        .with(fmt::layer().with_target(false))
        .with(filter)
        .try_init();
}

/// The service proper: load the index, serve the pipe, keep everything current.
fn service_body(stop: Arc<AtomicBool>) -> anyhow::Result<()> {
    let dir = ipc::service_data_dir();
    tracing::info!(data_dir = %dir.display(), version = env!("CARGO_PKG_VERSION"), "Glint service starting");

    // Machine-wide settings (which volumes to index) live next to the index.
    let config = Config::load_from(&dir.join("glint.toml")).unwrap_or_default();
    let index = Arc::new(FlatEngine::open(&dir)?);
    let backend = Arc::new(NtfsBackend::new());
    let host = Arc::new(daemon::Host::default());

    pipe::start(index.clone(), host.clone(), stop.clone())?;
    let result = daemon::run(index, backend, &config, Some(host), stop.clone());
    stop.store(true, Ordering::SeqCst);
    pipe::wake();
    tracing::info!("Glint service stopped");
    result
}

fn service_main(stop: Arc<AtomicBool>) -> anyhow::Result<()> {
    init_logging(true);
    service_body(stop)
}

fn run_service() -> anyhow::Result<()> {
    if scm::dispatch(service_main)? {
        return Ok(());
    }
    // Not started by Windows: run in the foreground.
    init_logging(false);
    println!("Running the Glint service in the foreground. Press Ctrl+C to stop.");
    let stop = Arc::new(AtomicBool::new(false));
    stop_on_ctrl_c(stop.clone());
    service_body(stop)
}

static CTRL_C: OnceLock<Arc<AtomicBool>> = OnceLock::new();

unsafe extern "system" fn ctrl_handler(_kind: u32) -> windows::Win32::Foundation::BOOL {
    if let Some(stop) = CTRL_C.get() {
        stop.store(true, Ordering::SeqCst);
        pipe::wake();
    }
    true.into()
}

/// Set `stop` when the user presses Ctrl+C (or closes the console).
pub fn stop_on_ctrl_c(stop: Arc<AtomicBool>) {
    use windows::Win32::System::Console::SetConsoleCtrlHandler;
    if CTRL_C.set(stop).is_ok() {
        // SAFETY: the handler is a static function that only touches statics.
        unsafe {
            let _ = SetConsoleCtrlHandler(Some(ctrl_handler), true);
        }
    }
}

// ---------------------------------------------------------------------------
// Installing and controlling
// ---------------------------------------------------------------------------

fn sc_path() -> PathBuf {
    let root = std::env::var_os("SystemRoot").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    root.join("System32").join("sc.exe")
}

/// Run `sc.exe` and return its output, failing if it reports an error.
fn sc(args: &[&str]) -> anyhow::Result<String> {
    let out = Command::new(sc_path()).args(args).output()?;
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        let reason = text.lines().map(str::trim).filter(|l| !l.is_empty()).last().unwrap_or("unknown error");
        anyhow::bail!("sc {} failed ({}): {}", args[0], out.status.code().unwrap_or(-1), reason);
    }
    Ok(text)
}

/// `Some(true)` running, `Some(false)` installed but not running, `None` not installed.
fn installed_state() -> Option<bool> {
    let text = sc(&["query", SERVICE_NAME]).ok()?;
    Some(text.contains("RUNNING"))
}

fn wait_until(mut done: impl FnMut() -> bool, seconds: u64) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(seconds);
    while std::time::Instant::now() < deadline {
        if done() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    done()
}

/// Where the service binary lives. Only administrators can write here, which
/// matters because the service runs with full system privileges.
fn install_dir() -> PathBuf {
    let base = std::env::var_os("ProgramFiles").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    base.join("Glint")
}

fn require_admin(action: &str) -> anyhow::Result<()> {
    if !NtfsBackend::has_elevated_privileges() {
        anyhow::bail!("'glint service {action}' must be run as Administrator");
    }
    Ok(())
}

fn install() -> anyhow::Result<()> {
    require_admin("install")?;

    if installed_state() == Some(true) {
        println!("Stopping the running service...");
        let _ = sc(&["stop", SERVICE_NAME]);
        wait_until(|| installed_state() != Some(true), 60);
    }

    // Copy this executable to a location ordinary users cannot modify.
    let current = std::env::current_exe()?;
    let target = install_dir().join("glint.exe");
    let same = current.canonicalize().ok() == target.canonicalize().ok() && target.exists();
    if !same {
        std::fs::create_dir_all(install_dir())?;
        std::fs::copy(&current, &target)?;
        println!("Installed {}", target.display());
    }
    std::fs::create_dir_all(ipc::service_data_dir())?;

    let bin_path = format!("\"{}\" service run", target.display());
    if installed_state().is_some() {
        sc(&["config", SERVICE_NAME, "binPath=", &bin_path, "start=", "delayed-auto"])?;
    } else {
        sc(&[
            "create", SERVICE_NAME, "binPath=", &bin_path, "start=", "delayed-auto", "DisplayName=", DISPLAY_NAME,
        ])?;
    }
    let _ = sc(&["description", SERVICE_NAME, DESCRIPTION]);
    // Restart automatically if it ever dies.
    let _ = sc(&["failure", SERVICE_NAME, "reset=", "86400", "actions=", "restart/5000/restart/60000//"]);

    sc(&["start", SERVICE_NAME])?;
    println!("Service installed and started.");

    if wait_until(|| RemoteEngine::connect().is_some(), 20) {
        let info = RemoteEngine::connect().and_then(|r| r.info());
        match info.and_then(|i| i.activity) {
            Some(activity) => println!("It is answering queries; currently: {activity}."),
            None => println!("It is answering queries."),
        }
    } else {
        println!("It has not started answering yet; see {}", ipc::service_data_dir().join("service.log").display());
    }
    Ok(())
}

fn uninstall() -> anyhow::Result<()> {
    require_admin("uninstall")?;
    if installed_state().is_none() {
        println!("The service is not installed.");
    } else {
        let _ = sc(&["stop", SERVICE_NAME]);
        wait_until(|| installed_state() != Some(true), 60);
        sc(&["delete", SERVICE_NAME])?;
        println!("Service removed.");
    }

    // The index is only a cache of what is on disk; remove it too.
    let data = ipc::service_data_dir();
    if data.exists() && std::env::var_os("GLINT_DATA_DIR").is_none() {
        let _ = std::fs::remove_dir_all(&data);
        println!("Removed {}", data.display());
    }
    let target = install_dir().join("glint.exe");
    let running_from_target = std::env::current_exe().ok().and_then(|p| p.canonicalize().ok()) == target.canonicalize().ok();
    if target.exists() && !running_from_target {
        wait_until(|| std::fs::remove_file(&target).is_ok(), 5);
        let _ = std::fs::remove_dir(install_dir());
    }
    Ok(())
}

fn status() -> anyhow::Result<()> {
    match installed_state() {
        None => println!("Windows service: not installed  (install with 'glint service install' as Administrator)"),
        Some(false) => println!("Windows service: installed, not running  (start with 'glint service start')"),
        Some(true) => println!("Windows service: running"),
    }
    match RemoteEngine::connect().and_then(|r| r.info()) {
        Some(info) => {
            println!(
                "Answering on {}: {} files, {} directories on {} volume(s)",
                ipc::pipe_name(),
                info.stats.total_files,
                info.stats.total_dirs,
                info.volumes.len()
            );
            if let Some(activity) = info.activity {
                println!("Busy: {activity}");
            }
        }
        None => println!("Nothing is answering on {}", ipc::pipe_name()),
    }
    Ok(())
}
