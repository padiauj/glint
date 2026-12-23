//! Index command - build or rebuild the file index.

use crate::app::App;
use glint_core::Config;
use std::time::Instant;

/// Run the index command.
pub fn run(config: Config, local: bool, force: bool, volumes: Vec<String>) -> anyhow::Result<()> {
    let app = App::new(config, local)?;

    // With the service running, it owns the index: ask it to rescan.
    if let Some(remote) = &app.remote {
        if !force {
            let stats = app.engine.stats();
            println!(
                "The Glint service keeps the index current ({} entries).",
                stats.total_entries()
            );
            println!("Use --force to make it rescan from scratch, or --local for a private index.");
            return Ok(());
        }
        remote.rescan()?;
        println!("Asked the Glint service to rescan...");
        let start = Instant::now();
        std::thread::sleep(std::time::Duration::from_millis(600));
        while let Some(info) = remote.info() {
            match info.activity {
                Some(activity) => {
                    print!("\r  {:<60}", activity);
                    let _ = std::io::Write::flush(&mut std::io::stdout());
                }
                None => break,
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        let stats = app.engine.stats();
        println!(
            "\rDone in {:.1}s: {} files, {} directories.{:<30}",
            start.elapsed().as_secs_f64(),
            stats.total_files,
            stats.total_dirs,
            ""
        );
        return Ok(());
    }

    // Check if we need to rebuild
    let stats = app.engine.stats();
    let needs_rebuild = force || stats.total_entries() == 0;

    if !needs_rebuild {
        println!("Index already exists with {} entries.", stats.total_entries());
        println!("Use --force to rebuild from scratch.");
        return Ok(());
    }

    println!("Building file index...");
    println!();

    #[cfg(windows)]
    {
        if crate::platform::Backend::has_elevated_privileges() {
            println!("✓ Running with elevated privileges (MFT access available)");
        } else {
            println!("⚠ Not running as administrator - using fallback scan method");
            println!("  For faster indexing, run as Administrator");
        }
        println!();
    }

    let start = Instant::now();

    app.rebuild_index(&volumes)?;

    let elapsed = start.elapsed();
    let stats = app.engine.stats();

    println!();
    println!("Indexing complete!");
    println!("  Files:       {}", stats.total_files);
    println!("  Directories: {}", stats.total_dirs);
    println!("  Volumes:     {}", stats.volume_count);
    println!("  Time:        {:.2}s", elapsed.as_secs_f64());
    println!(
        "  Rate:        {:.0} entries/sec",
        stats.total_entries() as f64 / elapsed.as_secs_f64()
    );

    Ok(())
}
