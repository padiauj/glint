//! Du command - show what is using disk space.

use crate::app::App;
use glint_core::{Config, SizeMetric, SpaceIndex};

fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 {
        format!("{} B", bytes)
    } else {
        format!("{:.1} {}", v, UNITS[u])
    }
}

/// Run the du command.
pub fn run(config: Config, local: bool, path: Option<String>, top: usize, logical: bool, verify: usize) -> anyhow::Result<()> {
    let app = App::new(config, local)?;
    let index = app.snapshot()?;
    let metric = if logical { SizeMetric::Logical } else { SizeMetric::Allocated };

    let volumes = glint_core::SearchEngine::volume_states(&*index);
    if volumes.is_empty() {
        eprintln!("Index is empty. Run 'glint index' first.");
        return Ok(());
    }

    let matches: Vec<_> = volumes
        .iter()
        .filter_map(|vol| {
            let space = index.space_index(&vol.info.id, metric)?;
            let dir = match &path {
                Some(p) => space.find_dir(p)?,
                None => None,
            };
            Some((vol, space, dir))
        })
        .collect();
    // A mount point names the volume mounted there, not the (empty) folder
    // it is mounted on.
    let at_mount = path.is_some() && matches.iter().any(|(_, _, dir)| dir.is_none());

    let mut shown = false;
    for (vol, space, dir) in matches {
        if at_mount && dir.is_some() {
            continue;
        }
        shown = true;

        if !space.has_sizes() {
            println!(
                "{}: no file sizes in the index. Run 'glint index --force' as Administrator.",
                space.mount()
            );
            continue;
        }

        if verify > 0 {
            verify_sizes(&index, vol, verify)?;
            continue;
        }
        report(&space, dir, top, logical);
    }

    if !shown {
        if let Some(p) = path {
            eprintln!("'{}' is not a directory in the index.", p);
        }
    }
    Ok(())
}

fn report(space: &SpaceIndex, dir: Option<u32>, top: usize, logical: bool) {
    let total = space.total_of(dir);
    let title = dir.map_or_else(|| space.mount(), |d| space.path(d));
    println!(
        "{}  {} {} in {} files",
        title,
        human(total),
        if logical { "(logical size)" } else { "on disk" },
        dir.map_or(space.file_count, |d| space.files(d) as u64),
    );
    if dir.is_none() {
        if let (Some(cap), Some(free)) = (space.volume.total_bytes, space.volume.free_bytes) {
            println!("  volume: {} total, {} free", human(cap), human(free));
        }
        if space.sized_files < space.file_count {
            println!(
                "  note: {} of {} files have no known size",
                space.file_count - space.sized_files,
                space.file_count
            );
        }
    }
    println!();

    let entries = space.entries(dir);
    for &e in entries.iter().take(top) {
        let size = space.total(e);
        let pct = if total > 0 { size as f64 * 100.0 / total as f64 } else { 0.0 };
        let bar = "#".repeat((pct / 5.0).round() as usize);
        if space.is_dir(e) {
            println!(
                "{:>10} {:>5.1}% {:<20} {}{}  ({} files)",
                human(size), pct, bar, space.name(e), std::path::MAIN_SEPARATOR, space.files(e)
            );
        } else {
            println!("{:>10} {:>5.1}% {:<20} {}", human(size), pct, bar, space.name(e));
        }
    }
    if entries.len() > top {
        let rest: u64 = entries[top..].iter().map(|&e| space.total(e)).sum();
        println!("{:>10}        {:<20} ... {} more entries", human(rest), "", entries.len() - top);
    }
    println!();
}

/// Compare sizes in the index with what the filesystem reports, for an evenly
/// spread sample of files. Useful to validate the MFT reader on a new system.
fn verify_sizes(index: &glint_core::FlatEngine, vol: &glint_core::VolumeIndexState, samples: usize) -> anyhow::Result<()> {
    let logical = index.space_index(&vol.info.id, SizeMetric::Logical).unwrap();
    let n = logical.len() as usize;
    let step = (n / samples.max(1)).max(1);
    let (mut checked, mut same, mut missing, mut unknown) = (0usize, 0usize, 0usize, 0usize);
    let mut examples = Vec::new();
    let table_has = |node: u32| logical.total(node);

    for node in (0..n).step_by(step).map(|i| i as u32) {
        if !logical.is_file(node) {
            continue;
        }
        let path = logical.path(node);
        let Ok(meta) = std::fs::metadata(&path) else {
            missing += 1;
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        checked += 1;
        let indexed = table_has(node);
        if indexed == meta.len() {
            same += 1;
        } else {
            if indexed == 0 {
                unknown += 1;
            }
            if examples.len() < 15 {
                examples.push(format!("  index {:>12}  disk {:>12}  {}", indexed, meta.len(), path));
            }
        }
    }

    println!(
        "{} verify: {} files checked, {} match, {} differ ({} of those have no size in the index), {} not accessible",
        logical.mount(), checked, same, checked - same, unknown, missing
    );
    for e in examples {
        println!("{e}");
    }
    Ok(())
}
