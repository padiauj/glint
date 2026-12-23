//! SQLite-backed search engine with FTS.

use crate::backend::{ChangeEvent, VolumeInfo};
use crate::index::VolumeIndexState;
use crate::search::{QueryKind, SearchQuery};
use crate::search_engine::{SearchEngine, SearchResult};
use crate::types::{FileRecord, IndexStats, VolumeId};
use parking_lot::Mutex;
use rusqlite::{params, Connection, OptionalExtension};
use std::path::{Path, PathBuf};

fn glob_to_like(pattern: &str) -> String {
    // Very small glob subset: * and ?.
    // Escape SQL LIKE wildcards.
    let mut out = String::with_capacity(pattern.len() + 8);
    for ch in pattern.chars() {
        match ch {
            '*' => out.push('%'),
            '?' => out.push('_'),
            '%' => out.push_str("\\%"),
            '_' => out.push_str("\\_"),
            '\\' => out.push_str("\\\\"),
            c => out.push(c),
        }
    }
    out
}

pub struct SqliteEngine {
    db_path: PathBuf,
    conn: Mutex<Connection>,
}

impl SqliteEngine {
    pub fn open(db_path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let db_path = db_path.as_ref().to_path_buf();
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        tracing::info!(db_path = %db_path.display(), "Opening SQLite index");
        let conn = Connection::open(&db_path)?;
        let engine = Self {
            db_path,
            conn: Mutex::new(conn),
        };
        engine.init()?;
        tracing::info!(db_path = %engine.db_path.display(), "SQLite index ready");
        Ok(engine)
    }

    fn init(&self) -> anyhow::Result<()> {
        let conn = self.conn.lock();
        tracing::info!(db_path = %self.db_path.display(), "Initializing SQLite schema");
        conn.execute_batch(
            r#"
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA temp_store=MEMORY;

            -- Improve bulk-ingest speed (safe defaults for an index DB)
            PRAGMA foreign_keys=OFF;
            PRAGMA locking_mode=EXCLUSIVE;
            PRAGMA cache_size=-200000; -- ~200MB page cache (negative = KiB)

            CREATE TABLE IF NOT EXISTS files (
                volume_id TEXT NOT NULL,
                file_id INTEGER NOT NULL,
                parent_id INTEGER,
                name TEXT NOT NULL,
                path TEXT NOT NULL,
                is_dir INTEGER NOT NULL,
                size INTEGER,
                modified INTEGER,
                created INTEGER,
                PRIMARY KEY(volume_id, file_id)
            );

            -- FTS5: tokenize name/path
            CREATE VIRTUAL TABLE IF NOT EXISTS files_fts USING fts5(
                volume_id UNINDEXED,
                file_id UNINDEXED,
                name,
                path,
                content=''
            );

            CREATE INDEX IF NOT EXISTS idx_files_path ON files(path);
            CREATE INDEX IF NOT EXISTS idx_files_isdir ON files(is_dir);

            -- Volume state for UI status
            CREATE TABLE IF NOT EXISTS volume_states (
                volume_id TEXT PRIMARY KEY,
                mount_point TEXT NOT NULL,
                filesystem_type TEXT NOT NULL,
                label TEXT,
                record_count INTEGER NOT NULL,
                needs_rescan INTEGER NOT NULL
            );
            "#,
        )?;
        tracing::info!(db_path = %self.db_path.display(), "SQLite schema initialized");
        Ok(())
    }

    fn ingest_pragmas(conn: &Connection) {
        // Any failures here should not abort ingestion; keep best-effort.
        // We keep durability-oriented settings (WAL + NORMAL) while reducing per-row overhead.
        let _ = conn.execute_batch(
            r#"
            PRAGMA foreign_keys=OFF;
            PRAGMA temp_store=MEMORY;
            PRAGMA locking_mode=EXCLUSIVE;
            PRAGMA cache_size=-200000;
            "#,
        );
    }

    fn upsert_fts(conn: &Connection, r: &FileRecord) -> rusqlite::Result<()> {
        // Remove any prior entry in FTS for this (volume_id,file_id)
        conn.execute(
            "DELETE FROM files_fts WHERE volume_id=?1 AND file_id=?2",
            params![r.volume_id.as_str(), r.id.as_u64() as i64],
        )?;
        conn.execute(
            "INSERT INTO files_fts(volume_id,file_id,name,path) VALUES(?1,?2,?3,?4)",
            params![r.volume_id.as_str(), r.id.as_u64() as i64, r.name, r.path],
        )?;
        Ok(())
    }
}

impl SearchEngine for SqliteEngine {
    fn add_volume_records(&self, volume: &VolumeInfo, mut records: Vec<FileRecord>) {
        for r in records.iter_mut() {
            r.init_cache();
        }

        tracing::info!(
            volume = %volume.mount_point,
            volume_id = %volume.id,
            records = records.len(),
            "SQLite ingest: replacing volume"
        );

        let mut conn = self.conn.lock();
        Self::ingest_pragmas(&conn);
        let tx = conn.transaction().expect("sqlite tx");

        // Replace volume contents
        let _ = tx.execute(
            "DELETE FROM files WHERE volume_id=?1",
            params![volume.id.as_str()],
        );
        let _ = tx.execute(
            "DELETE FROM files_fts WHERE volume_id=?1",
            params![volume.id.as_str()],
        );

        let _ = tx.execute(
            "INSERT OR REPLACE INTO volume_states(volume_id,mount_point,filesystem_type,label,record_count,needs_rescan)
             VALUES(?1,?2,?3,?4,?5,0)",
            params![
                volume.id.as_str(),
                volume.mount_point,
                volume.filesystem_type,
                volume.label,
                records.len() as i64
            ],
        );

        // During bulk ingest, updating FTS row-by-row is very expensive.
        // Insert base rows first, then rebuild FTS once.
        {
            let mut stmt = tx
                .prepare(
                    "INSERT INTO files(volume_id,file_id,parent_id,name,path,is_dir,size,modified,created) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
                )
                .expect("prepare");
            for (i, r) in records.iter().enumerate() {
                let _ = stmt.execute(params![
                    r.volume_id.as_str(),
                    r.id.as_u64() as i64,
                    r.parent_id.map(|p| p.as_u64() as i64),
                    r.name,
                    r.path,
                    if r.is_dir { 1 } else { 0 },
                    r.size.map(|s| s as i64),
                    r.modified.map(|t| t.timestamp_millis()),
                    r.created.map(|t| t.timestamp_millis()),
                ]);

                // Report ingestion progress (for UI). Reuse the GUI's existing "dirs scanned" slot.
                // We treat "dirs" as "rows ingested" here.
                if i > 0 && (i % 10_000 == 0) {
                    self.ingestion_progress(volume, i as u64, records.len() as u64);
                }

                if i > 0 && (i % 10_000 == 0) {
                    tracing::info!(
                        volume_id = %volume.id,
                        inserted = i,
                        total = records.len(),
                        "SQLite ingest progress"
                    );
                }
            }

            // Ensure UI sees 100% at the end of the insert loop.
            self.ingestion_progress(volume, records.len() as u64, records.len() as u64);

            // Rebuild FTS for this volume in one go.
            let _ = tx.execute(
                "DELETE FROM files_fts WHERE volume_id=?1",
                params![volume.id.as_str()],
            );
            let _ = tx.execute(
                "INSERT INTO files_fts(volume_id,file_id,name,path) \n                 SELECT volume_id,file_id,name,path FROM files WHERE volume_id=?1",
                params![volume.id.as_str()],
            );
        }

        let _ = tx.commit();
        tracing::info!(
            volume = %volume.mount_point,
            volume_id = %volume.id,
            records = records.len(),
            "SQLite ingest complete"
        );
    }

    fn ingestion_progress(&self, _volume: &VolumeInfo, _dirs_done: u64, _dirs_total: u64) {
        // Default engine doesn't have a built-in channel; GUI supplies one via wrapper.
    }

    fn apply_change(&self, event: ChangeEvent) {
        let mut conn = self.conn.lock();
        let tx = conn.transaction().expect("sqlite tx");
        match event.kind {
            crate::backend::ChangeKind::Created => {
                let path = format!("{}\\{}", event.volume_id.as_str(), event.name);
                let r = FileRecord::new(
                    event.file_id,
                    event.parent_id,
                    event.volume_id,
                    event.name,
                    path,
                    event.is_dir,
                );
                let _ = tx.execute(
                    "INSERT OR REPLACE INTO files(volume_id,file_id,parent_id,name,path,is_dir) VALUES(?1,?2,?3,?4,?5,?6)",
                    params![
                        r.volume_id.as_str(),
                        r.id.as_u64() as i64,
                        r.parent_id.map(|p| p.as_u64() as i64),
                        r.name,
                        r.path,
                        if r.is_dir { 1 } else { 0 },
                    ],
                );
                let _ = Self::upsert_fts(&tx, &r);
            }
            crate::backend::ChangeKind::Deleted => {
                let _ = tx.execute(
                    "DELETE FROM files WHERE volume_id=?1 AND file_id=?2",
                    params![event.volume_id.as_str(), event.file_id.as_u64() as i64],
                );
                let _ = tx.execute(
                    "DELETE FROM files_fts WHERE volume_id=?1 AND file_id=?2",
                    params![event.volume_id.as_str(), event.file_id.as_u64() as i64],
                );
            }
            crate::backend::ChangeKind::Renamed => {
                if let Some(new_name) = event.new_name {
                    let _ = tx.execute(
                        "UPDATE files SET name=?1 WHERE volume_id=?2 AND file_id=?3",
                        params![new_name, event.volume_id.as_str(), event.file_id.as_u64() as i64],
                    );
                    // Rebuild FTS row
                    if let Some(r) = tx
                        .query_row(
                            "SELECT name,path,is_dir FROM files WHERE volume_id=?1 AND file_id=?2",
                            params![event.volume_id.as_str(), event.file_id.as_u64() as i64],
                            |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    row.get::<_, String>(1)?,
                                    row.get::<_, i64>(2)?,
                                ))
                            },
                        )
                        .optional()
                        .ok()
                        .flatten()
                    {
                        let rec = FileRecord::new(
                            event.file_id,
                            event.parent_id,
                            event.volume_id,
                            r.0,
                            r.1,
                            r.2 != 0,
                        );
                        let _ = Self::upsert_fts(&tx, &rec);
                    }
                }
            }
            _ => {}
        }

        let _ = tx.commit();
    }

    fn search(&self, query: &SearchQuery) -> Vec<SearchResult> {
        self.search_limited(query, usize::MAX)
    }

    fn search_limited(&self, query: &SearchQuery, limit: usize) -> Vec<SearchResult> {
        if limit == 0 {
            return Vec::new();
        }

        let plan = query.plan();
        let mut conn = self.conn.lock();

        tracing::debug!(
            kind = ?plan.kind,
            pattern = %plan.pattern,
            search_path = plan.search_path,
            limit = limit,
            "SQLite search"
        );

        // Query strategy:
        // - substring/exact: try FTS, then fallback to LIKE
        // - wildcard: LIKE
        // - regex: full scan fallback (post-filter)
        let mut out = Vec::new();

        // Determine column for LIKE search
        let like_col = if plan.search_path { "path" } else { "name" };

        if matches!(plan.kind, QueryKind::Wildcard) {
            let like = glob_to_like(&plan.pattern);
            let sql = format!(
                "SELECT volume_id,file_id,parent_id,name,path,is_dir,size,modified,created FROM files WHERE {} LIKE ?1 ESCAPE '\\' LIMIT ?2",
                like_col
            );
            if let Ok(mut stmt) = conn.prepare(&sql) {
                let rows = stmt
                    .query_map(params![like, limit as i64], |row| {
                        let volume_id: String = row.get(0)?;
                        let file_id: i64 = row.get(1)?;
                        let parent_id: Option<i64> = row.get(2)?;
                        let name: String = row.get(3)?;
                        let path: String = row.get(4)?;
                        let is_dir: i64 = row.get(5)?;
                        let size: Option<i64> = row.get(6)?;
                        let modified: Option<i64> = row.get(7)?;
                        let created: Option<i64> = row.get(8)?;
                        let mut r = FileRecord::new(
                            crate::types::FileId::new(file_id as u64),
                            parent_id.map(|p| crate::types::FileId::new(p as u64)),
                            crate::types::VolumeId::new(volume_id),
                            name,
                            path,
                            is_dir != 0,
                        );
                        if let Some(s) = size {
                            r.size = Some(s as u64);
                        }
                        if let Some(m) = modified {
                            r.modified = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(m);
                        }
                        if let Some(c) = created {
                            r.created = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(c);
                        }
                        r.init_cache();
                        Ok(r)
                    })
                    .ok();
                if let Some(rows) = rows {
                    for r in rows.flatten() {
                        if query.matches(&r) {
                            out.push(SearchResult::new(r, 0));
                        }
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
            }

            return out;
        }

        if matches!(plan.kind, QueryKind::Regex) {
            // Full scan with post-filter.
            if let Ok(mut stmt) = conn.prepare(
                "SELECT volume_id,file_id,parent_id,name,path,is_dir,size,modified,created FROM files LIMIT ?1",
            ) {
                let rows = stmt.query_map(params![limit as i64], |row| {
                    let volume_id: String = row.get(0)?;
                    let file_id: i64 = row.get(1)?;
                    let parent_id: Option<i64> = row.get(2)?;
                    let name: String = row.get(3)?;
                    let path: String = row.get(4)?;
                    let is_dir: i64 = row.get(5)?;
                    let size: Option<i64> = row.get(6)?;
                    let modified: Option<i64> = row.get(7)?;
                    let created: Option<i64> = row.get(8)?;
                    let mut r = FileRecord::new(
                        crate::types::FileId::new(file_id as u64),
                        parent_id.map(|p| crate::types::FileId::new(p as u64)),
                        crate::types::VolumeId::new(volume_id),
                        name,
                        path,
                        is_dir != 0,
                    );
                    if let Some(s) = size {
                        r.size = Some(s as u64);
                    }
                    if let Some(m) = modified {
                        r.modified = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(m);
                    }
                    if let Some(c) = created {
                        r.created = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(c);
                    }
                    r.init_cache();
                    Ok(r)
                });
                if let Ok(rows) = rows {
                    for r in rows.flatten() {
                        if query.matches(&r) {
                            out.push(SearchResult::new(r, 0));
                        }
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
            }
            return out;
        }

        // Substring/exact: try FTS for speed.
        let q = plan.pattern.clone();

        {
            let mut stmt = conn
                .prepare(
                    "SELECT f.volume_id,f.file_id,f.parent_id,f.name,f.path,f.is_dir,f.size,f.modified,f.created \
                     FROM files f JOIN files_fts ft \
                     ON f.volume_id=ft.volume_id AND f.file_id=ft.file_id \
                     WHERE files_fts MATCH ?1 LIMIT ?2",
                )
                .ok();
            if let Some(mut stmt) = stmt {
                let rows = stmt
                    .query_map(params![q, limit as i64], |row| {
                        let volume_id: String = row.get(0)?;
                        let file_id: i64 = row.get(1)?;
                        let parent_id: Option<i64> = row.get(2)?;
                        let name: String = row.get(3)?;
                        let path: String = row.get(4)?;
                        let is_dir: i64 = row.get(5)?;
                        let size: Option<i64> = row.get(6)?;
                        let modified: Option<i64> = row.get(7)?;
                        let created: Option<i64> = row.get(8)?;

                        let mut r = FileRecord::new(
                            crate::types::FileId::new(file_id as u64),
                            parent_id.map(|p| crate::types::FileId::new(p as u64)),
                            crate::types::VolumeId::new(volume_id),
                            name,
                            path,
                            is_dir != 0,
                        );
                        if let Some(s) = size {
                            r.size = Some(s as u64);
                        }
                        if let Some(m) = modified {
                            r.modified = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(m);
                        }
                        if let Some(c) = created {
                            r.created = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(c);
                        }
                        r.init_cache();
                        Ok(r)
                    })
                    .ok();

                if let Some(rows) = rows {
                    for r in rows.flatten() {
                        if query.matches(&r) {
                            out.push(SearchResult::new(r, 0));
                        }
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
            }
        }

        // Fallback for substring/exact if FTS doesn't match as expected (FTS is token-based):
        if out.is_empty() {
            let like = format!("%{}%", plan.pattern.replace('%', "\\%").replace('_', "\\_"));
            let sql = format!(
                "SELECT volume_id,file_id,parent_id,name,path,is_dir,size,modified,created FROM files WHERE {} LIKE ?1 ESCAPE '\\' LIMIT ?2",
                like_col
            );
            if let Ok(mut stmt) = conn.prepare(&sql) {
                let rows = stmt
                    .query_map(params![like, limit as i64], |row| {
                        let volume_id: String = row.get(0)?;
                        let file_id: i64 = row.get(1)?;
                        let parent_id: Option<i64> = row.get(2)?;
                        let name: String = row.get(3)?;
                        let path: String = row.get(4)?;
                        let is_dir: i64 = row.get(5)?;
                        let size: Option<i64> = row.get(6)?;
                        let modified: Option<i64> = row.get(7)?;
                        let created: Option<i64> = row.get(8)?;
                        let mut r = FileRecord::new(
                            crate::types::FileId::new(file_id as u64),
                            parent_id.map(|p| crate::types::FileId::new(p as u64)),
                            crate::types::VolumeId::new(volume_id),
                            name,
                            path,
                            is_dir != 0,
                        );
                        if let Some(s) = size {
                            r.size = Some(s as u64);
                        }
                        if let Some(m) = modified {
                            r.modified = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(m);
                        }
                        if let Some(c) = created {
                            r.created = chrono::DateTime::<chrono::Utc>::from_timestamp_millis(c);
                        }
                        r.init_cache();
                        Ok(r)
                    })
                    .ok();
                if let Some(rows) = rows {
                    for r in rows.flatten() {
                        if query.matches(&r) {
                            out.push(SearchResult::new(r, 0));
                        }
                        if out.len() >= limit {
                            break;
                        }
                    }
                }
            }
        }

        out
    }

    fn stats(&self) -> IndexStats {
        let conn = self.conn.lock();
        let _total: i64 = conn
            .query_row("SELECT COUNT(*) FROM files", [], |r| r.get(0))
            .unwrap_or(0);
        let files: i64 = conn
            .query_row("SELECT COUNT(*) FROM files WHERE is_dir=0", [], |r| r.get(0))
            .unwrap_or(0);
        let dirs: i64 = conn
            .query_row("SELECT COUNT(*) FROM files WHERE is_dir=1", [], |r| r.get(0))
            .unwrap_or(0);
        let mut s = IndexStats::new();
        s.total_files = files as u64;
        s.total_dirs = dirs as u64;
        s.volume_count = 0;
        s.last_updated = Some(chrono::Utc::now());
        s
    }

    fn volume_states(&self) -> Vec<VolumeIndexState> {
        let conn = self.conn.lock();
        let mut out = Vec::new();
        if let Ok(mut stmt) = conn.prepare(
            "SELECT volume_id,mount_point,filesystem_type,label,record_count,needs_rescan FROM volume_states",
        ) {
            let rows = stmt.query_map([], |row| {
                let volume_id: String = row.get(0)?;
                let mount_point: String = row.get(1)?;
                let filesystem_type: String = row.get(2)?;
                let label: Option<String> = row.get(3)?;
                let record_count: i64 = row.get(4)?;
                let needs_rescan: i64 = row.get(5)?;
                Ok(VolumeIndexState {
                    info: crate::backend::VolumeInfo {
                        id: crate::types::VolumeId::new(volume_id.clone()),
                        mount_point,
                        label,
                        filesystem_type,
                        total_bytes: None,
                        free_bytes: None,
                        supports_change_journal: false,
                        journal_state: None,
                    },
                    journal_state: None,
                    record_count: record_count as u64,
                    needs_rescan: needs_rescan != 0,
                })
            });
            if let Ok(rows) = rows {
                for r in rows.flatten() {
                    out.push(r);
                }
            }
        }
        out
    }

    fn mark_needs_rescan(&self, _volume_id: &VolumeId, _reason: &str) {}

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
