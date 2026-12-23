//! Peak memory at each stage of indexing a volume: `cargo run --release --example scan_memory [mount]`.

use glint_backend_macos::MacBackend;
use glint_core::{FileSystemBackend, FlatEngine, SearchEngine};

fn peak_mb() -> u64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    ru.ru_maxrss as u64 >> 20
}

fn main() {
    let mount = std::env::args().nth(1).unwrap_or_else(|| "/System/Volumes/Data".into());
    let backend = MacBackend::new();
    let volume = backend.list_volumes().unwrap().into_iter().find(|v| v.mount_point == mount).unwrap();
    let start = std::time::Instant::now();
    let records = backend.full_scan(&volume, None).unwrap();
    println!("scan: {} records, {:.1}s, peak {} MB", records.len(), start.elapsed().as_secs_f64(), peak_mb());
    let engine = FlatEngine::new();
    engine.add_volume_records(&volume, records);
    println!("ingest: peak {} MB", peak_mb());
}
