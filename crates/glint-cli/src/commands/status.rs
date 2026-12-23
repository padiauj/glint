//! Status command - show index status and statistics.

use crate::app::App;
use glint_core::Config;

/// Run the status command.
pub fn run(config: Config, local: bool) -> anyhow::Result<()> {
    let app = App::new(config, local)?;

    let stats = app.engine.stats();
    let volumes = app.engine.volume_states();

    println!("Glint Index Status");
    println!("==================");
    println!();

    match app.service_info() {
        Some(info) => println!(
            "Service: running, index kept current{}",
            info.activity.map(|a| format!(" (busy: {})", a)).unwrap_or_default()
        ),
        None => println!("Service: not running (using the local index; see 'glint service install')"),
    }
    println!();

    if stats.total_entries() == 0 {
        println!("Index is empty. Run 'glint index' to build the index.");
        return Ok(());
    }

    println!("Summary:");
    println!("  Total files:       {}", stats.total_files);
    println!("  Total directories: {}", stats.total_dirs);
    println!("  Total entries:     {}", stats.total_entries());
    println!(
        "  Total size:        {} bytes ({:.2} GB)",
        stats.total_size,
        stats.total_size as f64 / (1024.0 * 1024.0 * 1024.0)
    );
    println!("  Index version:     {}", stats.version);

    if let Some(updated) = stats.last_updated {
        println!(
            "  Last updated:      {}",
            updated.format("%Y-%m-%d %H:%M:%S")
        );
    }

    println!();
    println!("Indexed Volumes:");

    for vol in &volumes {
        let status = if vol.needs_rescan {
            "⚠ needs rescan"
        } else {
            "✓"
        };
        println!(
            "  {} {} ({} entries) {}",
            vol.info.mount_point,
            vol.info.label.as_deref().unwrap_or(""),
            vol.record_count,
            status
        );

        let coverage = app.size_coverage(&vol.info.id);
        if coverage > 0.0 {
            println!("    File sizes: known for {:.1}% of files", coverage * 100.0);
        } else if vol.record_count > 0 {
            #[cfg(windows)]
            println!("    File sizes: none (run 'glint index --force' as Administrator)");
            #[cfg(not(windows))]
            println!("    File sizes: none");
        }

        if let Some(ref js) = vol.journal_state {
            println!("    Journal ID: {:016X}", js.journal_id);
            println!("    Last USN:   {}", js.last_usn);
        }
    }

    // Show data directory
    println!();
    if app.remote.is_some() {
        println!("Data directory: {}", glint_core::ipc::service_data_dir().display());
    } else {
        println!("Data directory: {}", app.config.index_dir()?.display());
    }

    Ok(())
}
