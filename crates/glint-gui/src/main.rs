#![cfg_attr(windows, windows_subsystem = "windows")]
//! Glint GUI - Cross-platform graphical interface for Glint.
//!
//! This application provides a fast, responsive search interface using egui.
//! It's designed to work on Windows, macOS, and Linux without external dependencies.
//!
//! ## Self-Installation
//!
//! On Windows, the executable is self-installing:
//! - First run: Installs to LocalAppData/Programs/Glint
//! - Creates Start Menu shortcut
//! - Registers in Add/Remove Programs
//! - Running a newer version automatically updates

mod app;
mod installer;
mod search;
mod service;
mod settings;
mod space;
mod space_tree;
mod ui;
mod update;

use app::GlintApp;
use eframe::egui;
use std::env;

/// Where `glint-debug.log` goes: the current directory, except on macOS,
/// where an app opened from Finder runs in `/` and logs go to ~/Library/Logs.
fn log_dir() -> std::path::PathBuf {
    #[cfg(target_os = "macos")]
    if let Some(dirs) = directories::BaseDirs::new() {
        let dir = dirs.home_dir().join("Library/Logs/Glint");
        if std::fs::create_dir_all(&dir).is_ok() {
            return dir;
        }
    }
    std::path::PathBuf::from(".")
}

fn main() -> eframe::Result<()> {
    let file_appender = tracing_appender::rolling::never(log_dir(), "glint-debug.log");
    let (nb_writer, _guard) = tracing_appender::non_blocking(file_appender);
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::from_default_env()
                .add_directive(tracing::Level::INFO.into()),
        )
        .with_ansi(false)
        .with_writer(nb_writer)
        .init();

    // Handle command-line arguments
    let args: Vec<String> = env::args().collect();

    if args.len() > 1 {
        match args[1].as_str() {
            "--uninstall" => {
                if let Err(e) = installer::uninstall() {
                    eprintln!("Uninstall failed: {}", e);
                    std::process::exit(1);
                }
                println!("Glint has been uninstalled.");
                std::process::exit(0);
            }
            "--service-install" => {
                // Elevated process for service installation
                if let Err(e) = service::install_service() {
                    eprintln!("Service install failed: {}", e);
                    std::process::exit(1);
                }
                std::process::exit(0);
            }
            "--service-uninstall" => {
                let _ = service::stop_service();
                if let Err(e) = service::uninstall_service() {
                    eprintln!("Service uninstall failed: {}", e);
                    std::process::exit(1);
                }
                std::process::exit(0);
            }
            "--service-start" => {
                if let Err(e) = service::start_service() {
                    eprintln!("Service start failed: {}", e);
                    std::process::exit(1);
                }
                std::process::exit(0);
            }
            "--service-stop" => {
                if let Err(e) = service::stop_service() {
                    eprintln!("Service stop failed: {}", e);
                    std::process::exit(1);
                }
                std::process::exit(0);
            }
            // Handled by the app once the window is up.
            "--disk-usage" | "--build-index" => {}
            "--help" | "-h" => {
                println!("Glint - Fast File Search");
                println!();
                println!("Usage: glint-gui [OPTIONS]");
                println!();
                println!("Options:");
                println!("  --disk-usage [PATH]  Open the disk usage view (optionally at PATH)");
                println!("  --build-index [local] Start (re)building the index right away");
                println!("  --uninstall          Uninstall Glint");
                println!("  --service-install    Install background service (requires admin)");
                println!("  --service-uninstall  Uninstall background service (requires admin)");
                println!("  --service-start      Start background service");
                println!("  --service-stop       Stop background service");
                println!("  --help, -h           Show this help");
                std::process::exit(0);
            }
            _ => {
                eprintln!("Unknown option: {}", args[1]);
                std::process::exit(1);
            }
        }
    }

    // Perform silent installation/update on Windows.
    // Set GLINT_NO_INSTALL to run a build in place (e.g. during development).
    #[cfg(windows)]
    if env::var_os("GLINT_NO_INSTALL").is_none() {
        match installer::install_or_update() {
            Ok(true) => {
                tracing::info!("Installation/update completed");
            }
            Ok(false) => {
                tracing::debug!("No installation needed");
            }
            Err(e) => {
                tracing::warn!("Installation failed (continuing anyway): {}", e);
            }
        }
    }

    tracing::info!("Starting Glint GUI");

    // Configure native options
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size([1000.0, 700.0])
        .with_min_inner_size([600.0, 400.0])
        .with_title("Glint")
        .with_icon(load_icon());
    // On macOS the app's own title bar (`ui::title_bar`) replaces the native
    // one; the traffic lights stay, drawn over it.
    #[cfg(target_os = "macos")]
    let viewport = viewport.with_fullsize_content_view(true).with_title_shown(false).with_titlebar_shown(false);
    let options = eframe::NativeOptions { viewport, ..Default::default() };

    // Run the application
    eframe::run_native(
        "Glint",
        options,
        Box::new(|cc| Ok(Box::new(GlintApp::new(cc)))),
    )
}

/// The window icon (title bar, taskbar, Alt+Tab). Generated by
/// `assets/make-logo.py`.
///
/// On macOS an empty one, which tells eframe to leave the Dock icon alone:
/// the app bundle's `Glint.icns` has the margin macOS icons need, and
/// `icon.png` (full-bleed, as Windows wants) would look too big next to the
/// other apps.
fn load_icon() -> egui::IconData {
    if cfg!(target_os = "macos") {
        return egui::IconData::default();
    }
    eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/icon.png")).unwrap_or_default()
}
