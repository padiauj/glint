//! Benchmark FlatEngine against the SQL the SQLite engine runs, on a real index.
//!
//! Usage: cargo run --release -p glint-core --example bench_engine -- <glint.sqlite> [--sql]
//! The SQLite file is opened strictly read-only.

use glint_core::search::parse_query;
use glint_core::{FileId, FileRecord, FlatEngine, SearchEngine, SizeMetric, SizeTable, VolumeId, VolumeInfo};
use rusqlite::{Connection, OpenFlags};
use std::time::Instant;

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}

fn main() -> anyhow::Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let db = args.get(1).expect("path to glint.sqlite");
    let run_sql = args.iter().any(|a| a == "--sql");
    let uri = format!("file:{}?mode=ro", db.replace('\\', "/"));
    let conn = Connection::open_with_flags(&uri, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI)?;

    let queries = ["readme", "config.json", "a", "zzzzqq", "*.rs", "test*.py", "r/^test_\\d+/", "path: umesh\\git", "path: *node_modules*.md", "ext:pdf", "dll file:"];

    if run_sql {
        println!("== SQLite (statements used by SqliteEngine, read-only) ==");
        let t = Instant::now();
        let n: i64 = conn.query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))?;
        let _f: i64 = conn.query_row("SELECT COUNT(*) FROM files WHERE is_dir=0", [], |r| r.get(0))?;
        let _d: i64 = conn.query_row("SELECT COUNT(*) FROM files WHERE is_dir=1", [], |r| r.get(0))?;
        println!("stats() [3x COUNT(*)], rows={n}: {:.0} ms", ms(t));
        for (pat, col) in [("%readme%", "name"), ("%config.json%", "name"), ("%zzzzqq%", "name"), ("%.rs", "name"), ("%umesh\\git%", "path")] {
            let t = Instant::now();
            let sql = format!("SELECT volume_id,file_id,parent_id,name,path,is_dir,size,modified,created FROM files WHERE {col} LIKE ?1 ESCAPE '\\' LIMIT 5000");
            let mut stmt = conn.prepare(&sql)?;
            let pat_esc = pat.replace('\\', "\\\\");
            let rows = stmt.query_map([&pat_esc], |r| r.get::<_, String>(4))?.count();
            println!("LIKE {pat:<16} on {col}: {rows:>6} rows  {:.0} ms", ms(t));
        }
        let t = Instant::now();
        let r: rusqlite::Result<usize> = conn
            .prepare("SELECT f.path FROM files f JOIN files_fts ft ON f.volume_id=ft.volume_id AND f.file_id=ft.file_id WHERE files_fts MATCH ?1 LIMIT 5000")
            .and_then(|mut s| s.query_map(["readme"], |r| r.get::<_, String>(0)).map(|rows| rows.flatten().count()));
        println!("FTS MATCH 'readme' join: {:?} rows  {:.0} ms", r, ms(t));
    }

    println!("== loading records from sqlite ==");
    let t = Instant::now();
    let mut records = Vec::new();
    let mut volume_id = String::new();
    {
        let mut stmt = conn.prepare("SELECT volume_id,file_id,parent_id,name,path,is_dir,modified FROM files")?;
        let mut rows = stmt.query([])?;
        while let Some(r) = rows.next()? {
            if volume_id.is_empty() {
                volume_id = r.get(0)?;
            }
            let mut rec = FileRecord::new(
                FileId::new(r.get::<_, i64>(1)? as u64),
                r.get::<_, Option<i64>>(2)?.map(|p| FileId::new(p as u64)),
                VolumeId::new(volume_id.clone()),
                r.get(3)?,
                r.get(4)?,
                r.get::<_, i64>(5)? != 0,
            );
            rec.modified = r.get::<_, Option<i64>>(6)?.and_then(chrono::DateTime::from_timestamp_millis);
            records.push(rec);
        }
    }
    drop(conn);
    println!("{} records in {:.1} s", records.len(), t.elapsed().as_secs_f64());
    let path_bytes: usize = records.iter().map(|r| r.path.len()).sum();
    let name_bytes: usize = records.iter().map(|r| r.name.len()).sum();
    println!("name bytes {} MB, path bytes {} MB", name_bytes >> 20, path_bytes >> 20);

    // Reference answers straight from the records.
    let reference: Vec<usize> = queries
        .iter()
        .map(|q| {
            let q = parse_query(q).unwrap();
            records.iter().filter(|r| q.matches(r)).count()
        })
        .collect();
    let sample: Vec<(String, String)> = records.iter().step_by(997).map(|r| (r.name.clone(), r.path.clone())).collect();
    let max_id = records.iter().map(|r| r.id.as_u64()).max().unwrap_or(0) as usize;
    let ids: Vec<u64> = records.iter().filter(|r| !r.is_dir).map(|r| r.id.as_u64()).collect();

    println!("== FlatEngine ==");
    let dir = std::env::temp_dir().join("glint-bench");
    let _ = std::fs::remove_dir_all(&dir);
    let engine = FlatEngine::open(&dir)?;
    let vol = VolumeInfo::new(VolumeId::new(volume_id.clone()), "C:\\", "NTFS");
    let t = Instant::now();
    engine.add_volume_records(&vol, records);
    println!("ingest: {:.0} ms", ms(t));

    // Fake but deterministic sizes so the space view can be exercised.
    let mut table = SizeTable::with_len(max_id + 1);
    for id in ids {
        let s = (id.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 44) + 1;
        table.size[id as usize] = s;
        table.allocated[id as usize] = (s + 4095) & !4095;
    }
    let t = Instant::now();
    let applied = engine.apply_sizes(&VolumeId::new(volume_id.clone()), &table);
    println!("apply_sizes: {applied} files in {:.0} ms", ms(t));

    let t = Instant::now();
    engine.save()?;
    let file = FlatEngine::index_file_in(&dir);
    println!("save: {:.0} ms ({} MB on disk)", ms(t), std::fs::metadata(&file)?.len() >> 20);
    drop(engine);
    let t = Instant::now();
    let engine = FlatEngine::open(&dir)?;
    println!("load: {:.0} ms", ms(t));
    let t = Instant::now();
    let s = engine.stats();
    println!("stats(): {} files, {} dirs in {:.3} ms", s.total_files, s.total_dirs, ms(t));

    let mut ok = true;
    for (q, want) in queries.iter().zip(&reference) {
        let query = parse_query(q)?;
        let mut best = f64::MAX;
        let mut total = 0;
        for _ in 0..5 {
            let t = Instant::now();
            let (res, n) = engine.search_counted(&query, 5000);
            best = best.min(ms(t));
            total = n;
            std::hint::black_box(res);
        }
        let mark = if total == *want { "ok" } else { ok = false; "MISMATCH" };
        println!("{q:<26} {total:>8} matches  {best:>7.2} ms  (reference {want}: {mark})");
    }

    // Every sampled record must be found at its original path.
    let t = Instant::now();
    let mut bad = 0;
    for (name, path) in &sample {
        let q = glint_core::SearchQuery::exact(name);
        if !engine.search(&q).iter().any(|r| &r.record.path == path) {
            bad += 1;
        }
    }
    println!("path check: {} sampled, {} wrong ({:.0} ms)", sample.len(), bad, ms(t));

    let t = Instant::now();
    let space = engine.space_index(&VolumeId::new(volume_id), SizeMetric::Allocated).unwrap();
    println!("space_index: {:.0} ms, total {} GB, {} files", ms(t), space.grand_total >> 30, space.file_count);
    for &r in space.roots().iter().take(5) {
        println!("  {:<28} {:>8} MB {:>8} files", space.name(r), space.total(r) >> 20, space.files(r));
    }
    let _ = std::fs::remove_dir_all(&dir);
    if !ok || bad > 0 {
        anyhow::bail!("results differ from reference");
    }
    Ok(())
}
