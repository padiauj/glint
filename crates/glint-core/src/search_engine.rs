//! Search engine abstraction.
//!
//! Glint uses a pluggable `SearchEngine` trait so frontends (CLI/GUI)
//! don't depend on a specific indexing strategy.
//!
//! This module provides `TrigramEngine`: a fast in-memory trigram index over
//! file names and paths with correctness ensured via `SearchQuery::matches()`
//! post-filtering.

use crate::backend::{ChangeEvent, ChangeKind, VolumeInfo};
use crate::index::VolumeIndexState;
use crate::search::{QueryKind, SearchQuery};
use crate::types::{FileRecord, IndexStats, VolumeId};
use parking_lot::RwLock;
use std::collections::HashMap;

/// Unified interface for Glint search engines.
pub trait SearchEngine: Send + Sync {
    /// Ingest a full set of records for a volume (replaces prior records for that volume).
    fn add_volume_records(&self, volume: &VolumeInfo, records: Vec<FileRecord>);

    /// Apply a single filesystem change event (incremental update).
    fn apply_change(&self, event: ChangeEvent);

    /// Execute a search.
    fn search(&self, query: &SearchQuery) -> Vec<SearchResult>;

    /// Execute a search with a maximum number of results.
    fn search_limited(&self, query: &SearchQuery, limit: usize) -> Vec<SearchResult>;

    /// Return current index statistics.
    fn stats(&self) -> IndexStats;

    /// Return volume states for status display.
    fn volume_states(&self) -> Vec<VolumeIndexState>;

    /// Mark a volume as needing rescan.
    fn mark_needs_rescan(&self, volume_id: &VolumeId, reason: &str);

    /// Optional progress hook for slow ingestion work that happens *after* the filesystem scan
    /// (e.g., bulk loading into SQLite).
    ///
    /// Default implementation does nothing so existing engines/backends remain unaffected.
    fn ingestion_progress(&self, _volume: &VolumeInfo, _dirs_done: u64, _dirs_total: u64) {}

    /// For downcasting (e.g., to access legacy index).
    fn as_any(&self) -> &dyn std::any::Any;
}

/// Search result with record and score.
#[derive(Debug, Clone)]
pub struct SearchResult {
    pub record: FileRecord,
    pub score: u32,
}

impl SearchResult {
    pub fn new(record: FileRecord, score: u32) -> Self {
        SearchResult { record, score }
    }
}

/// Trigram-based engine.
///
/// - Stores all records keyed by (volume_id, file_id)
/// - Indexes trigrams for both name_lower and path_lower
/// - Generates candidates via trigram intersection; validates via `SearchQuery::matches`
pub struct TrigramEngine {
    pub(crate) next_doc_id: RwLock<u64>,
    pub(crate) key_to_doc: RwLock<HashMap<(String, u64), u64>>,
    pub(crate) doc_to_record: RwLock<HashMap<u64, FileRecord>>,
    pub(crate) trigram_to_docs: RwLock<HashMap<u32, Vec<u64>>>,
    pub(crate) volume_states: RwLock<HashMap<String, VolumeIndexState>>,
}

impl TrigramEngine {
    pub fn new() -> Self {
        Self {
            next_doc_id: RwLock::new(1),
            key_to_doc: RwLock::new(HashMap::new()),
            doc_to_record: RwLock::new(HashMap::new()),
            trigram_to_docs: RwLock::new(HashMap::new()),
            volume_states: RwLock::new(HashMap::new()),
        }
    }

    /// Export all records currently in the engine.
    pub fn all_records(&self) -> Vec<FileRecord> {
        self.doc_to_record.read().values().cloned().collect()
    }

    /// Clear all in-memory data.
    pub fn clear(&self) {
        *self.next_doc_id.write() = 1;
        self.key_to_doc.write().clear();
        self.doc_to_record.write().clear();
        self.trigram_to_docs.write().clear();
        self.volume_states.write().clear();
    }

    fn key_of(r: &FileRecord) -> (String, u64) {
        (r.volume_id.as_str().to_string(), r.id.as_u64())
    }

    fn trigrams(s: &str) -> Vec<u32> {
        let bytes = s.as_bytes();
        if bytes.len() < 3 {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(bytes.len().saturating_sub(2));
        for win in bytes.windows(3) {
            let t = (win[0] as u32) | ((win[1] as u32) << 8) | ((win[2] as u32) << 16);
            out.push(t);
        }
        out
    }

    fn add_record_locked(trigram_to_docs: &mut HashMap<u32, Vec<u64>>, r: &FileRecord, doc: u64) {
        for t in Self::trigrams(&r.name_lower) {
            trigram_to_docs.entry(t).or_default().push(doc);
        }
        for t in Self::trigrams(&r.path_lower) {
            trigram_to_docs.entry(t).or_default().push(doc);
        }
    }

    fn remove_record_locked(
        trigram_to_docs: &mut HashMap<u32, Vec<u64>>,
        r: &FileRecord,
        doc: u64,
    ) {
        for t in Self::trigrams(&r.name_lower) {
            if let Some(v) = trigram_to_docs.get_mut(&t) {
                v.retain(|&d| d != doc);
            }
        }
        for t in Self::trigrams(&r.path_lower) {
            if let Some(v) = trigram_to_docs.get_mut(&t) {
                v.retain(|&d| d != doc);
            }
        }
    }

    fn normalize_postings(trigram_to_docs: &mut HashMap<u32, Vec<u64>>) {
        for v in trigram_to_docs.values_mut() {
            v.sort_unstable();
            v.dedup();
        }
    }

    fn intersect_sorted(a: &[u64], b: &[u64], out: &mut Vec<u64>) {
        out.clear();
        let mut i = 0usize;
        let mut j = 0usize;
        while i < a.len() && j < b.len() {
            let av = a[i];
            let bv = b[j];
            if av == bv {
                out.push(av);
                i += 1;
                j += 1;
            } else if av < bv {
                i += 1;
            } else {
                j += 1;
            }
        }
    }

    fn longest_wildcard_literal(pattern: &str) -> &str {
        pattern
            .split(|c| c == '*' || c == '?')
            .filter(|s| !s.is_empty())
            .max_by_key(|s| s.len())
            .unwrap_or("")
    }
}

impl Default for TrigramEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl SearchEngine for TrigramEngine {
    fn add_volume_records(&self, volume: &VolumeInfo, mut records: Vec<FileRecord>) {
        {
            let mut vs = self.volume_states.write();
            vs.insert(
                volume.id.as_str().to_string(),
                VolumeIndexState {
                    info: volume.clone(),
                    journal_state: volume.journal_state.clone(),
                    record_count: records.len() as u64,
                    needs_rescan: false,
                },
            );
        }

        let vol = volume.id.as_str().to_string();
        let mut key_to_doc = self.key_to_doc.write();
        let mut doc_to_record = self.doc_to_record.write();
        let mut tri = self.trigram_to_docs.write();
        let mut next_doc = self.next_doc_id.write();

        // Remove existing docs for this volume.
        let to_remove: Vec<((String, u64), u64)> = key_to_doc
            .iter()
            .filter(|((v, _), _doc)| v == &vol)
            .map(|(k, d)| (k.clone(), *d))
            .collect();
        for (k, doc) in to_remove {
            key_to_doc.remove(&k);
            if let Some(r) = doc_to_record.remove(&doc) {
                Self::remove_record_locked(&mut tri, &r, doc);
            }
        }

        for r in records.iter_mut() {
            r.init_cache();
        }
        for r in records {
            let key = Self::key_of(&r);
            let doc = *next_doc;
            *next_doc += 1;
            Self::add_record_locked(&mut tri, &r, doc);

            key_to_doc.insert(key, doc);
            doc_to_record.insert(doc, r);
        }

        Self::normalize_postings(&mut tri);
    }

    fn apply_change(&self, event: ChangeEvent) {
        let mut key_to_doc = self.key_to_doc.write();
        let mut doc_to_record = self.doc_to_record.write();
        let mut tri = self.trigram_to_docs.write();
        let mut next_doc = self.next_doc_id.write();
        let key = (event.volume_id.as_str().to_string(), event.file_id.as_u64());

        match event.kind {
            ChangeKind::Created => {
                let path = format!("{}\\{}", event.volume_id.as_str(), event.name);
                let mut r = FileRecord::new(
                    event.file_id,
                    event.parent_id,
                    event.volume_id,
                    event.name,
                    path,
                    event.is_dir,
                );
                r.init_cache();
                let doc = *next_doc;
                *next_doc += 1;
                Self::add_record_locked(&mut tri, &r, doc);
                key_to_doc.insert(key, doc);
                doc_to_record.insert(doc, r);
                Self::normalize_postings(&mut tri);
            }
            ChangeKind::Deleted => {
                if let Some(doc) = key_to_doc.remove(&key) {
                    if let Some(r) = doc_to_record.remove(&doc) {
                        Self::remove_record_locked(&mut tri, &r, doc);
                        Self::normalize_postings(&mut tri);
                    }
                }
            }
            ChangeKind::Renamed => {
                if let Some(doc) = key_to_doc.get(&key).copied() {
                    if let Some(mut r) = doc_to_record.remove(&doc) {
                        Self::remove_record_locked(&mut tri, &r, doc);
                    if let Some(new_name) = event.new_name {
                        r.name = new_name;
                    }
                    r.name_lower = r.name.to_lowercase();
                    if let Some(p) = event.parent_id {
                        r.parent_id = Some(p);
                    }
                    r.init_cache();
                    Self::add_record_locked(&mut tri, &r, doc);
                    doc_to_record.insert(doc, r);
                    Self::normalize_postings(&mut tri);
                    }
                }
            }
            _ => {}
        }
    }

    fn search(&self, query: &SearchQuery) -> Vec<SearchResult> {
        self.search_limited(query, usize::MAX)
    }

    fn search_limited(&self, query: &SearchQuery, limit: usize) -> Vec<SearchResult> {
        if limit == 0 {
            return Vec::new();
        }

        let plan = query.plan();

        // Candidate generation.
        // - substring/exact: trigrams from full pattern (>=3)
        // - wildcard: trigrams from longest literal token (>=3)
        // - regex: full scan (for now)
        let token: Option<String> = match plan.kind {
            QueryKind::Substring | QueryKind::Exact => {
                if plan.pattern.len() >= 3 {
                    Some(plan.pattern.to_lowercase())
                } else {
                    None
                }
            }
            QueryKind::Wildcard => {
                let lit = Self::longest_wildcard_literal(&plan.pattern);
                if lit.len() >= 3 {
                    Some(lit.to_lowercase())
                } else {
                    None
                }
            }
            QueryKind::Regex => None,
        };

        let candidate_docs: Option<Vec<u64>> = token.as_ref().and_then(|tok| {
            let tris = Self::trigrams(tok);
            if tris.is_empty() {
                return None;
            }

            let tri = self.trigram_to_docs.read();
            let mut lists: Vec<&Vec<u64>> = tris.iter().filter_map(|t| tri.get(t)).collect();
            if lists.is_empty() {
                return Some(Vec::new());
            }
            lists.sort_by_key(|v| v.len());

            // Intersect progressively into a scratch vec.
            let mut cur: Vec<u64> = lists[0].clone();
            let mut scratch: Vec<u64> = Vec::new();
            for l in lists.iter().skip(1) {
                Self::intersect_sorted(&cur, l, &mut scratch);
                std::mem::swap(&mut cur, &mut scratch);
                if cur.is_empty() {
                    break;
                }
            }
            Some(cur)
        });

        let doc_to_record = self.doc_to_record.read();
        let mut out = Vec::new();

        let iter: Box<dyn Iterator<Item = &FileRecord> + '_> = if let Some(docs) = &candidate_docs {
            Box::new(docs.iter().filter_map(|d| doc_to_record.get(d)))
        } else {
            Box::new(doc_to_record.values())
        };

        for r in iter {
            if query.matches(r) {
                out.push(SearchResult::new(r.clone(), 0));
                if out.len() >= limit {
                    break;
                }
            }
        }

        out
    }

    fn stats(&self) -> IndexStats {
        let map = self.doc_to_record.read();
        let mut stats = IndexStats::new();
        let mut total_size = 0u64;
        let mut files = 0u64;
        let mut dirs = 0u64;
        for r in map.values() {
            if r.is_dir {
                dirs += 1;
            } else {
                files += 1;
                if let Some(s) = r.size {
                    total_size += s;
                }
            }
        }
        stats.total_files = files;
        stats.total_dirs = dirs;
        stats.total_size = total_size;
        stats.volume_count = self.volume_states.read().len() as u32;
        stats.last_updated = Some(chrono::Utc::now());
        stats
    }

    fn volume_states(&self) -> Vec<VolumeIndexState> {
        self.volume_states.read().values().cloned().collect()
    }

    fn mark_needs_rescan(&self, volume_id: &VolumeId, reason: &str) {
        tracing::warn!(volume = %volume_id, reason = %reason, "Volume marked for rescan");
        let mut vs = self.volume_states.write();
        if let Some(v) = vs.get_mut(volume_id.as_str()) {
            v.needs_rescan = true;
        }
    }

    fn ingestion_progress(&self, _volume: &VolumeInfo, _dirs_done: u64, _dirs_total: u64) {
        // In-memory engine ingestion is fast; nothing to report.
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}
