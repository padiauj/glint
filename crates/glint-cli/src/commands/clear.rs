//! Clear command - remove all index data.

use glint_core::{Config, FlatEngine};
use std::io::{self, Write};

/// Run the clear command.
pub fn run(config: Config, skip_confirm: bool) -> anyhow::Result<()> {
    let data_dir = config.index_dir()?;

    // The current index plus files left behind by earlier index formats.
    let mut files = vec![FlatEngine::index_file_in(&data_dir)];
    for legacy in ["glint.sqlite", "glint.sqlite-wal", "glint.sqlite-shm", "glint.idx", "glint.idx.bak", "glint.tri", "glint.tri.bak"] {
        files.push(data_dir.join(legacy));
    }
    files.retain(|f| f.exists());

    if files.is_empty() {
        println!("No index found in {}. Nothing to clear.", data_dir.display());
        return Ok(());
    }

    if !skip_confirm {
        println!("This will delete:");
        for f in &files {
            let mb = std::fs::metadata(f).map(|m| m.len() >> 20).unwrap_or(0);
            println!("  {} ({} MB)", f.display(), mb);
        }
        print!("Are you sure? [y/N] ");
        io::stdout().flush()?;

        let mut input = String::new();
        io::stdin().read_line(&mut input)?;

        if !input.trim().eq_ignore_ascii_case("y") {
            println!("Cancelled.");
            return Ok(());
        }
    }

    for f in &files {
        std::fs::remove_file(f)?;
        println!("Removed {}", f.display());
    }

    Ok(())
}
