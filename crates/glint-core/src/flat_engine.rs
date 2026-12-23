//! `FlatEngine`: a compact, in-memory, columnar search engine.
//!
//! This is the engine the CLI and GUI use. The design follows what tools like
//! Everything and WizTree do:
//!
//! - Every volume is stored as a handful of flat columns (struct-of-arrays):
//!   file id, parent *index*, flags, size, allocated size, mtime, plus two
//!   contiguous byte blobs holding all names (original case and lowercase).
//! - Full paths are **not** stored. They are reconstructed on demand by walking
//!   parent links, which keeps memory small (~80 bytes per file instead of
//!   several hundred) and makes directory renames/moves O(1).
//! - A substring search is a SIMD `memmem` scan over the lowercase name blob,
//!   split across cores with Rayon. For a few million files that is a few
//!   milliseconds, with no secondary index to build, persist or keep in sync.
//! - The on-disk format is the columns written verbatim, so loading the index
//!   is essentially one sequential file read.
//! - Because parents and sizes are columns, per-directory space usage (the
//!   WizTree-style view) is a cheap aggregation: see [`SpaceIndex`].

use crate::backend::{ChangeEvent, ChangeKind, JournalState, VolumeInfo};
use crate::error::{GlintError, Result};
use crate::index::VolumeIndexState;
use crate::search::{QueryKind, SearchFilter, SearchQuery};
use crate::search_engine::{SearchEngine, SearchResult};
use crate::types::{FileId, FileRecord, IndexStats, SizeTable, VolumeId};
use chrono::{DateTime, Utc};
use memchr::memmem;
use parking_lot::RwLock;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

const NO_SIZE: u64 = u64::MAX;
const NO_TIME: i64 = i64::MIN;
const NONE: u32 = u32::MAX;

/// Entry is a directory.
const F_DIR: u8 = 1;
/// Entry was deleted (tombstone; skipped everywhere, dropped on compaction).
const F_DELETED: u8 = 2;
/// Entry has no parent in the index; `parent[i]` is an index into `prefixes`.
const F_ROOT: u8 = 4;

/// Guard against parent cycles in corrupt data.
const MAX_DEPTH: usize = 512;
/// Entries per parallel work unit.
const CHUNK: usize = 32 * 1024;

const INDEX_FILE: &str = "glint.gidx";
const MAGIC: &[u8; 8] = b"GLINTIX\x01";
const FORMAT_VERSION: u32 = 1;

// ---------------------------------------------------------------------------
// File id -> entry index map
// ---------------------------------------------------------------------------

/// Maps file ids to entry indices. NTFS record numbers are dense, so a plain
/// vector is both the fastest and the smallest representation; other id
/// schemes fall back to a hash map.
enum IdMap {
    Dense(Vec<u32>),
    Sparse(HashMap<u64, u32>),
}

impl IdMap {
    fn dense_ok(max_id: u64, n: usize) -> bool {
        max_id < (n as u64).saturating_mul(4).saturating_add(1 << 16)
    }

    fn build(ids: &[u64], flags: &[u8]) -> Self {
        let live = || {
            ids.iter()
                .zip(flags)
                .enumerate()
                .filter(|(_, (_, &f))| f & F_DELETED == 0)
                .map(|(i, (&id, _))| (id, i as u32))
        };
        let max_id = live().map(|(id, _)| id).max().unwrap_or(0);
        if Self::dense_ok(max_id, ids.len()) {
            let mut v = vec![NONE; max_id as usize + 1];
            for (id, i) in live() {
                v[id as usize] = i;
            }
            IdMap::Dense(v)
        } else {
            IdMap::Sparse(live().collect())
        }
    }

    #[inline]
    fn get(&self, id: u64) -> Option<u32> {
        match self {
            IdMap::Dense(v) => v.get(id as usize).copied().filter(|&i| i != NONE),
            IdMap::Sparse(m) => m.get(&id).copied(),
        }
    }

    fn insert(&mut self, id: u64, idx: u32) {
        if let IdMap::Dense(v) = self {
            if (id as usize) < v.len() {
                v[id as usize] = idx;
                return;
            }
            if Self::dense_ok(id, v.len()) {
                v.resize(id as usize + 1, NONE);
                v[id as usize] = idx;
                return;
            }
            let sparse: HashMap<u64, u32> = v
                .iter()
                .enumerate()
                .filter(|(_, &i)| i != NONE)
                .map(|(id, &i)| (id as u64, i))
                .collect();
            *self = IdMap::Sparse(sparse);
        }
        if let IdMap::Sparse(m) = self {
            m.insert(id, idx);
        }
    }

    fn remove(&mut self, id: u64) {
        match self {
            IdMap::Dense(v) => {
                if let Some(slot) = v.get_mut(id as usize) {
                    *slot = NONE;
                }
            }
            IdMap::Sparse(m) => {
                m.remove(&id);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Volume: the columns
// ---------------------------------------------------------------------------

struct Volume {
    info: VolumeInfo,
    needs_rescan: bool,
    /// Path separator: `/` for volumes mounted at a Unix path, else `\`.
    sep: u8,
    /// A directory was deleted since the last [`Volume::prune_orphans`].
    orphans: bool,

    ids: Vec<u64>,
    /// Parent entry index, or prefix index when `F_ROOT` is set.
    parent: Vec<u32>,
    flags: Vec<u8>,
    size: Vec<u64>,
    alloc: Vec<u64>,
    /// Modification time, milliseconds since the Unix epoch.
    mtime: Vec<i64>,

    /// Original-case names, concatenated. Entry `i` is `names[name_off[i]..name_off[i+1]]`.
    /// Shared with [`SpaceIndex`] snapshots (copy-on-write).
    names: Arc<Vec<u8>>,
    name_off: Arc<Vec<u32>>,
    /// Lowercase names, same layout. This is what searches scan.
    lower: Vec<u8>,
    lower_off: Vec<u32>,

    /// Directory prefixes (with trailing separator) for root entries, e.g. `C:\`.
    prefixes: Vec<String>,
    prefixes_lower: Vec<String>,

    id_map: IdMap,
    files: u64,
    dirs: u64,
    deleted: u64,
    /// Sum of known logical sizes of live files.
    total_size: u64,
    /// Number of live files with a known size.
    sized: u64,
}

#[derive(Default)]
struct Scratch {
    buf: Vec<u8>,
    stack: Vec<u32>,
}

fn path_sep(info: &VolumeInfo) -> u8 {
    if info.mount_point.starts_with('/') {
        b'/'
    } else {
        b'\\'
    }
}

fn mount_dir(info: &VolumeInfo) -> String {
    let m = info.mount_point.trim_end_matches(['\\', '/']);
    if info.mount_point.starts_with('/') {
        format!("{}/", m)
    } else {
        format!("{}\\", m)
    }
}

impl Volume {
    fn empty(info: VolumeInfo) -> Self {
        Volume {
            sep: path_sep(&info),
            orphans: false,
            info,
            needs_rescan: false,
            ids: Vec::new(),
            parent: Vec::new(),
            flags: Vec::new(),
            size: Vec::new(),
            alloc: Vec::new(),
            mtime: Vec::new(),
            names: Arc::new(Vec::new()),
            name_off: Arc::new(vec![0]),
            lower: Vec::new(),
            lower_off: vec![0],
            prefixes: Vec::new(),
            prefixes_lower: Vec::new(),
            id_map: IdMap::Dense(Vec::new()),
            files: 0,
            dirs: 0,
            deleted: 0,
            total_size: 0,
            sized: 0,
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.ids.len()
    }

    #[inline]
    fn name(&self, i: usize) -> &[u8] {
        &self.names[self.name_off[i] as usize..self.name_off[i + 1] as usize]
    }

    #[inline]
    fn lower(&self, i: usize) -> &[u8] {
        &self.lower[self.lower_off[i] as usize..self.lower_off[i + 1] as usize]
    }

    #[inline]
    fn live(&self, i: usize) -> bool {
        self.flags[i] & F_DELETED == 0
    }

    fn intern_prefix(&mut self, prefix: &str) -> u32 {
        if let Some(p) = self.prefixes.iter().position(|p| p == prefix) {
            return p as u32;
        }
        self.prefixes.push(prefix.to_string());
        self.prefixes_lower.push(prefix.to_lowercase());
        (self.prefixes.len() - 1) as u32
    }

    /// Append an entry. Returns `None` if the volume is full (u32 limits).
    #[allow(clippy::too_many_arguments)]
    fn push(
        &mut self,
        id: u64,
        name: &str,
        lower: &str,
        flags: u8,
        parent: u32,
        size: u64,
        alloc: u64,
        mtime: i64,
    ) -> Option<u32> {
        let idx = self.len();
        let names_end = self.names.len() + name.len();
        let lower_end = self.lower.len() + lower.len();
        if idx >= (NONE - 1) as usize || names_end > NONE as usize || lower_end > NONE as usize {
            return None;
        }
        Arc::make_mut(&mut self.names).extend_from_slice(name.as_bytes());
        Arc::make_mut(&mut self.name_off).push(names_end as u32);
        self.lower.extend_from_slice(lower.as_bytes());
        self.lower_off.push(lower_end as u32);

        self.ids.push(id);
        self.parent.push(parent);
        self.flags.push(flags);
        self.size.push(size);
        self.alloc.push(alloc);
        self.mtime.push(mtime);

        if flags & F_DELETED == 0 {
            if flags & F_DIR != 0 {
                self.dirs += 1;
            } else {
                self.files += 1;
                if size != NO_SIZE {
                    self.total_size += size;
                    self.sized += 1;
                }
            }
        } else {
            self.deleted += 1;
        }
        Some(idx as u32)
    }

    fn tombstone(&mut self, i: usize) {
        if !self.live(i) {
            return;
        }
        if self.flags[i] & F_DIR != 0 {
            self.dirs -= 1;
        } else {
            self.files -= 1;
            if self.size[i] != NO_SIZE {
                self.total_size -= self.size[i];
                self.sized -= 1;
            }
        }
        self.flags[i] |= F_DELETED;
        self.deleted += 1;
    }

    /// Build a volume from a full scan.
    fn from_records(info: &VolumeInfo, records: Vec<FileRecord>) -> Self {
        let mut v = Volume::empty(info.clone());
        let n = records.len();
        let name_bytes: usize = records.iter().map(|r| r.name.len()).sum();

        v.ids.reserve_exact(n);
        v.parent.reserve_exact(n);
        v.flags.reserve_exact(n);
        v.size.reserve_exact(n);
        v.alloc.reserve_exact(n);
        v.mtime.reserve_exact(n);
        Arc::make_mut(&mut v.names).reserve_exact(name_bytes);
        Arc::make_mut(&mut v.name_off).reserve_exact(n);
        v.lower.reserve_exact(name_bytes + name_bytes / 64);
        v.lower_off.reserve_exact(n);

        let mut ingested = 0usize;
        for r in &records {
            let lower: Cow<str> = if r.name_lower.is_empty() && !r.name.is_empty() {
                Cow::Owned(r.name.to_lowercase())
            } else {
                Cow::Borrowed(&r.name_lower)
            };
            let flags = if r.is_dir { F_DIR } else { 0 };
            let size = if r.is_dir { NO_SIZE } else { r.size.unwrap_or(NO_SIZE) };
            let alloc = if r.is_dir { NO_SIZE } else { r.allocated.unwrap_or(NO_SIZE) };
            let mtime = r.modified.map_or(NO_TIME, |t| t.timestamp_millis());
            if v
                .push(r.id.as_u64(), &r.name, &lower, flags, NONE, size, alloc, mtime)
                .is_none()
            {
                tracing::error!(
                    volume = %info.mount_point,
                    ingested,
                    total = n,
                    "Volume exceeds index capacity; remaining records skipped"
                );
                break;
            }
            ingested += 1;
        }

        v.id_map = IdMap::build(&v.ids, &v.flags);

        // Resolve parent ids to entry indices. Anything whose parent is not in
        // the index becomes a root that remembers its directory prefix, so the
        // reconstructed path always equals the path the backend reported.
        let mount = mount_dir(info);
        let mut interned: HashMap<String, u32> = HashMap::new();
        for (i, r) in records.iter().take(ingested).enumerate() {
            let p = r
                .parent_id
                .and_then(|p| v.id_map.get(p.as_u64()))
                .filter(|&p| p as usize != i && v.flags[p as usize] & F_DIR != 0);
            match p {
                Some(p) => v.parent[i] = p,
                None => {
                    let prefix = r
                        .path
                        .strip_suffix(r.name.as_str())
                        .filter(|p| !p.is_empty())
                        .unwrap_or(&mount);
                    let pi = match interned.get(prefix) {
                        Some(&pi) => pi,
                        None => {
                            let pi = v.intern_prefix(prefix);
                            interned.insert(prefix.to_string(), pi);
                            pi
                        }
                    };
                    v.parent[i] = pi;
                    v.flags[i] |= F_ROOT;
                }
            }
        }
        // Freeing millions of small strings costs more than building the
        // columns did; don't make the caller wait for it.
        std::thread::spawn(move || drop(records));
        v
    }

    /// Write the full path of entry `i` into `sc.buf` (lowercase if `lower`).
    fn write_path(&self, i: usize, lower: bool, sc: &mut Scratch) {
        sc.stack.clear();
        sc.buf.clear();
        let mut j = i;
        loop {
            sc.stack.push(j as u32);
            if self.flags[j] & F_ROOT != 0 || sc.stack.len() >= MAX_DEPTH {
                break;
            }
            j = self.parent[j] as usize;
        }
        if self.flags[j] & F_ROOT != 0 {
            let p = self.parent[j] as usize;
            let prefix = if lower { &self.prefixes_lower[p] } else { &self.prefixes[p] };
            sc.buf.extend_from_slice(prefix.as_bytes());
        }
        for (k, &e) in sc.stack.iter().rev().enumerate() {
            if k > 0 {
                sc.buf.push(self.sep);
            }
            let e = e as usize;
            sc.buf
                .extend_from_slice(if lower { self.lower(e) } else { self.name(e) });
        }
    }

    fn path_string(&self, i: usize, lower: bool, sc: &mut Scratch) -> String {
        self.write_path(i, lower, sc);
        String::from_utf8_lossy(&sc.buf).into_owned()
    }

    fn record(&self, i: usize, sc: &mut Scratch) -> FileRecord {
        let parent_id = if self.flags[i] & F_ROOT == 0 {
            Some(FileId::new(self.ids[self.parent[i] as usize]))
        } else {
            None
        };
        FileRecord {
            id: FileId::new(self.ids[i]),
            parent_id,
            volume_id: self.info.id.clone(),
            name: String::from_utf8_lossy(self.name(i)).into_owned(),
            name_lower: String::from_utf8_lossy(self.lower(i)).into_owned(),
            path_lower: self.path_string(i, true, sc),
            path: self.path_string(i, false, sc),
            is_dir: self.flags[i] & F_DIR != 0,
            size: Some(self.size[i]).filter(|&s| s != NO_SIZE),
            allocated: Some(self.alloc[i]).filter(|&s| s != NO_SIZE),
            modified: Some(self.mtime[i])
                .filter(|&t| t != NO_TIME)
                .and_then(DateTime::<Utc>::from_timestamp_millis),
            created: None,
        }
    }

    // ---- search ----

    fn search(&self, plan: &Plan) -> Vec<u32> {
        let n = self.len();
        if n == 0 {
            return Vec::new();
        }
        let chunks: Vec<(usize, usize)> = (0..n)
            .step_by(CHUNK)
            .map(|a| (a, (a + CHUNK).min(n)))
            .collect();
        let parts: Vec<Vec<u32>> = chunks
            .par_iter()
            .map_init(Scratch::default, |sc, &(a, b)| self.scan_chunk(plan, a, b, sc))
            .collect();
        let mut out = Vec::with_capacity(parts.iter().map(Vec::len).sum());
        for p in parts {
            out.extend_from_slice(&p);
        }
        out
    }

    fn scan_chunk(&self, plan: &Plan, a: usize, b: usize, sc: &mut Scratch) -> Vec<u32> {
        let mut out = Vec::new();

        if plan.search_path {
            for e in a..b {
                if !self.live(e) {
                    continue;
                }
                self.write_path(e, true, sc);
                let hit = match &plan.test {
                    Test::All => true,
                    Test::Substr(f) => f.find(&sc.buf).is_some(),
                    Test::Exact(x) => sc.buf == *x,
                    Test::Generic(lit) => {
                        lit.as_ref().map_or(true, |f| f.find(&sc.buf).is_some())
                            && std::str::from_utf8(&sc.buf)
                                .is_ok_and(|s| plan.query.matches_text(s))
                    }
                };
                if hit && self.passes(plan, e, sc, true) {
                    out.push(e as u32);
                }
            }
            return out;
        }

        // Name search. Where we have a literal, scan the whole chunk of the
        // lowercase blob in one go and map hits back to entries.
        let literal = match &plan.test {
            Test::Substr(f) => Some((f, false)),
            Test::Generic(Some(f)) => Some((f, true)),
            _ => None,
        };
        if let Some((finder, verify)) = literal {
            let base = self.lower_off[a] as usize;
            let hay = &self.lower[base..self.lower_off[b] as usize];
            let nl = finder.needle().len();
            let mut pos = 0usize;
            let mut e = a;
            while pos < hay.len() {
                let Some(p) = finder.find(&hay[pos..]) else { break };
                let abs = base + pos + p;
                // Last entry starting at or before `abs`.
                e += self.lower_off[e + 1..=b].partition_point(|&o| o as usize <= abs);
                let end = self.lower_off[e + 1] as usize;
                if abs + nl > end {
                    // Match straddles two names: not a real hit.
                    pos += p + 1;
                    continue;
                }
                let ok = self.live(e)
                    && (!verify
                        || std::str::from_utf8(self.lower(e))
                            .is_ok_and(|s| plan.query.matches_text(s)));
                if ok && self.passes(plan, e, sc, false) {
                    out.push(e as u32);
                }
                pos = end - base;
            }
            return out;
        }

        for e in a..b {
            if !self.live(e) {
                continue;
            }
            let hit = match &plan.test {
                Test::All => true,
                Test::Exact(x) => self.lower(e) == *x,
                _ => std::str::from_utf8(self.lower(e)).is_ok_and(|s| plan.query.matches_text(s)),
            };
            if hit && self.passes(plan, e, sc, false) {
                out.push(e as u32);
            }
        }
        out
    }

    /// Apply the query's filters to entry `e`.
    fn passes(&self, plan: &Plan, e: usize, sc: &mut Scratch, mut path_ready: bool) -> bool {
        for f in &plan.filters {
            let ok = match f {
                CFilter::Files => self.flags[e] & F_DIR == 0,
                CFilter::Dirs => self.flags[e] & F_DIR != 0,
                CFilter::Ext(exts) => extension(self.name(e))
                    .is_some_and(|x| exts.iter().any(|w| x.eq_ignore_ascii_case(w.as_bytes()))),
                CFilter::NotExt(exts) => !extension(self.name(e))
                    .is_some_and(|x| exts.iter().any(|w| x.eq_ignore_ascii_case(w.as_bytes()))),
                CFilter::MinSize(s) => self.size[e] != NO_SIZE && self.size[e] >= *s,
                CFilter::MaxSize(s) => self.size[e] == NO_SIZE || self.size[e] <= *s,
                CFilter::PathPrefix(p) | CFilter::ExcludePath(p) => {
                    if !path_ready {
                        self.write_path(e, true, sc);
                        path_ready = true;
                    }
                    sc.buf.starts_with(p.as_bytes()) == matches!(f, CFilter::PathPrefix(_))
                }
            };
            if !ok {
                return false;
            }
        }
        true
    }

    // ---- incremental updates ----

    fn resolve_parent(&mut self, parent_id: Option<FileId>) -> (u32, u8) {
        let p = parent_id
            .and_then(|p| self.id_map.get(p.as_u64()))
            .filter(|&p| self.flags[p as usize] & F_DIR != 0);
        match p {
            Some(p) => (p, 0),
            None => {
                let mount = mount_dir(&self.info);
                (self.intern_prefix(&mount), F_ROOT)
            }
        }
    }

    fn create(&mut self, id: FileId, parent_id: Option<FileId>, name: &str, is_dir: bool) {
        if let Some(old) = self.id_map.get(id.as_u64()) {
            // Record number already known: treat as rename/move of that entry.
            self.rename(old as usize, name, parent_id);
            return;
        }
        let (parent, root) = self.resolve_parent(parent_id);
        let flags = root | if is_dir { F_DIR } else { 0 };
        let lower = name.to_lowercase();
        if let Some(idx) = self.push(id.as_u64(), name, &lower, flags, parent, NO_SIZE, NO_SIZE, NO_TIME)
        {
            self.id_map.insert(id.as_u64(), idx);
        }
    }

    /// Rename and/or move entry `old`. Columns are append-only, so this appends
    /// a replacement entry, tombstones the old one and re-points its children.
    fn rename(&mut self, old: usize, new_name: &str, new_parent: Option<FileId>) {
        let (parent, root) = match new_parent {
            Some(_) => self.resolve_parent(new_parent),
            None => (self.parent[old], self.flags[old] & F_ROOT),
        };
        if self.name(old) == new_name.as_bytes()
            && parent == self.parent[old]
            && root == self.flags[old] & F_ROOT
        {
            return;
        }
        // A directory cannot become its own ancestor's child via itself.
        let parent = if root == 0 && parent as usize == old { self.parent[old] } else { parent };

        let is_dir = self.flags[old] & F_DIR != 0;
        let (id, size, alloc, mtime) = (self.ids[old], self.size[old], self.alloc[old], self.mtime[old]);
        self.tombstone(old);
        let flags = root | if is_dir { F_DIR } else { 0 };
        let lower = new_name.to_lowercase();
        let Some(new) = self.push(id, new_name, &lower, flags, parent, size, alloc, mtime) else {
            self.id_map.remove(id);
            return;
        };
        self.id_map.insert(id, new);
        if is_dir {
            let old = old as u32;
            for (p, &f) in self.parent.iter_mut().zip(&self.flags) {
                if *p == old && f & F_ROOT == 0 {
                    *p = new;
                }
            }
        }
    }

    fn delete(&mut self, id: FileId) {
        if let Some(i) = self.id_map.get(id.as_u64()) {
            self.orphans |= self.flags[i as usize] & F_DIR != 0;
            self.tombstone(i as usize);
            self.id_map.remove(id.as_u64());
        }
    }

    /// Delete whatever is still listed inside deleted directories.
    fn prune_orphans(&mut self) -> usize {
        if !std::mem::take(&mut self.orphans) {
            return 0;
        }
        const UNKNOWN: u8 = 0;
        const REACHABLE: u8 = 1;
        const ORPHANED: u8 = 2;
        let mut state = vec![UNKNOWN; self.len()];
        let mut chain = Vec::new();
        let mut doomed = Vec::new();
        for i in 0..self.len() {
            if !self.live(i) || state[i] != UNKNOWN {
                continue;
            }
            chain.clear();
            let mut j = i;
            let verdict = loop {
                if state[j] != UNKNOWN {
                    break state[j];
                }
                if !self.live(j) {
                    break ORPHANED;
                }
                chain.push(j);
                if self.flags[j] & F_ROOT != 0 || chain.len() >= MAX_DEPTH {
                    break REACHABLE;
                }
                j = self.parent[j] as usize;
            };
            for &k in &chain {
                state[k] = verdict;
            }
            if verdict == ORPHANED {
                doomed.extend_from_slice(&chain);
            }
        }
        for &k in &doomed {
            self.tombstone(k);
            self.id_map.remove(self.ids[k]);
        }
        doomed.len()
    }

    /// Drop tombstones and rebuild the columns.
    fn compact(&mut self) {
        if self.deleted == 0 {
            return;
        }
        let n = self.len();
        let mut remap = vec![NONE; n];
        let mut next = 0u32;
        for i in 0..n {
            if self.live(i) {
                remap[i] = next;
                next += 1;
            }
        }
        let mut v = Volume::empty(self.info.clone());
        v.needs_rescan = self.needs_rescan;
        v.prefixes = std::mem::take(&mut self.prefixes);
        v.prefixes_lower = std::mem::take(&mut self.prefixes_lower);
        let mount = mount_dir(&self.info);
        for i in 0..n {
            if !self.live(i) {
                continue;
            }
            let (parent, flags) = if self.flags[i] & F_ROOT != 0 {
                (self.parent[i], self.flags[i])
            } else {
                match remap[self.parent[i] as usize] {
                    NONE => (v.intern_prefix(&mount), self.flags[i] | F_ROOT),
                    p => (p, self.flags[i]),
                }
            };
            // Names are valid UTF-8 by construction; fall back to lossy if not.
            let name = String::from_utf8_lossy(self.name(i));
            let lower = String::from_utf8_lossy(self.lower(i));
            v.push(self.ids[i], &name, &lower, flags, parent, self.size[i], self.alloc[i], self.mtime[i]);
        }
        v.id_map = IdMap::build(&v.ids, &v.flags);
        *self = v;
    }

    fn apply_sizes(&mut self, table: &SizeTable) -> usize {
        let mut applied = 0usize;
        let (mut total, mut sized) = (0u64, 0u64);
        for i in 0..self.len() {
            if self.flags[i] & F_DIR != 0 {
                continue;
            }
            if let Some((size, alloc)) = table.get(FileId::new(self.ids[i])) {
                self.size[i] = size;
                self.alloc[i] = alloc;
                applied += 1;
            }
            if self.live(i) && self.size[i] != NO_SIZE {
                total += self.size[i];
                sized += 1;
            }
        }
        self.total_size = total;
        self.sized = sized;
        applied
    }

    fn state(&self) -> VolumeIndexState {
        VolumeIndexState {
            info: self.info.clone(),
            journal_state: self.info.journal_state.clone(),
            record_count: self.files + self.dirs,
            needs_rescan: self.needs_rescan,
        }
    }
}

/// Extension of a file name, matching `FileRecord::extension`.
fn extension(name: &[u8]) -> Option<&[u8]> {
    memchr::memrchr(b'.', name).map(|p| &name[p + 1..])
}

// ---------------------------------------------------------------------------
// Query plan
// ---------------------------------------------------------------------------

enum Test<'a> {
    /// Empty pattern: everything matches (filters still apply).
    All,
    /// Lowercase substring.
    Substr(memmem::Finder<'a>),
    /// Lowercase exact match.
    Exact(&'a [u8]),
    /// Wildcard/regex via `SearchQuery::matches_text`, optionally pre-filtered
    /// by a literal that every match must contain.
    Generic(Option<memmem::Finder<'a>>),
}

enum CFilter {
    Files,
    Dirs,
    Ext(Vec<String>),
    NotExt(Vec<String>),
    MinSize(u64),
    MaxSize(u64),
    PathPrefix(String),
    ExcludePath(String),
}

struct Plan<'a> {
    query: &'a SearchQuery,
    test: Test<'a>,
    search_path: bool,
    filters: Vec<CFilter>,
}

/// Longest literal run of a glob pattern, lowercased; ASCII-only so that it is
/// guaranteed to appear verbatim in the lowercased text of any match.
fn wildcard_literal(pattern: &str) -> Option<String> {
    pattern
        .split(['*', '?'])
        .filter(|s| !s.is_empty() && s.is_ascii())
        .max_by_key(|s| s.len())
        .map(|s| s.to_ascii_lowercase())
}

// ---------------------------------------------------------------------------
// Engine
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Inner {
    volumes: Vec<Volume>,
    last_updated: Option<DateTime<Utc>>,
    generation: u64,
}

/// Compact in-memory search engine with optional on-disk persistence.
pub struct FlatEngine {
    inner: RwLock<Inner>,
    path: Option<PathBuf>,
    dirty: AtomicBool,
}

impl Default for FlatEngine {
    fn default() -> Self {
        Self::new()
    }
}

impl FlatEngine {
    /// Create an empty engine that is never persisted.
    pub fn new() -> Self {
        FlatEngine {
            inner: RwLock::new(Inner::default()),
            path: None,
            dirty: AtomicBool::new(false),
        }
    }

    /// Open the engine stored in `data_dir`, loading the index file if present.
    ///
    /// A missing index yields an empty engine; an unreadable one is logged and
    /// also yields an empty engine (a rescan will replace it).
    pub fn open(data_dir: impl AsRef<Path>) -> Result<Self> {
        let dir = data_dir.as_ref();
        fs::create_dir_all(dir)?;
        let path = dir.join(INDEX_FILE);
        let inner = if path.exists() {
            let start = std::time::Instant::now();
            match load_file(&path) {
                Ok(inner) => {
                    tracing::info!(
                        path = %path.display(),
                        entries = inner.volumes.iter().map(|v| v.files + v.dirs).sum::<u64>(),
                        ms = start.elapsed().as_millis() as u64,
                        "Index loaded"
                    );
                    inner
                }
                Err(e) => {
                    tracing::warn!(path = %path.display(), error = %e, "Index unreadable, starting empty");
                    Inner::default()
                }
            }
        } else {
            Inner::default()
        };
        Ok(FlatEngine {
            inner: RwLock::new(inner),
            path: Some(path),
            dirty: AtomicBool::new(false),
        })
    }

    /// Re-read the index file, replacing what is in memory (e.g. after another
    /// process such as the watcher service has updated it).
    pub fn reload(&self) -> Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        if !path.exists() {
            return Ok(());
        }
        let mut fresh = load_file(path)?;
        let mut inner = self.inner.write();
        fresh.generation = inner.generation + 1;
        *inner = fresh;
        self.dirty.store(false, Ordering::Relaxed);
        Ok(())
    }

    /// An engine bound to the index in `data_dir` without reading it yet;
    /// call [`FlatEngine::reload`] to load it.
    pub fn at(data_dir: impl AsRef<Path>) -> Self {
        FlatEngine {
            inner: RwLock::new(Inner::default()),
            path: Some(data_dir.as_ref().join(INDEX_FILE)),
            dirty: AtomicBool::new(false),
        }
    }

    /// Set one file's size (used when a change event reports a write).
    pub fn set_size(&self, volume_id: &VolumeId, file_id: FileId, size: u64, allocated: u64) {
        let mut inner = self.inner.write();
        let Some(v) = inner.volumes.iter_mut().find(|v| &v.info.id == volume_id) else {
            return;
        };
        let Some(i) = v.id_map.get(file_id.as_u64()).map(|i| i as usize) else {
            return;
        };
        if v.flags[i] & F_DIR != 0 || (v.size[i] == size && v.alloc[i] == allocated) {
            return;
        }
        if v.size[i] != NO_SIZE {
            v.total_size -= v.size[i];
        } else {
            v.sized += 1;
        }
        v.total_size += size;
        v.size[i] = size;
        v.alloc[i] = allocated;
        self.touch(&mut inner);
    }

    /// Fraction of files with a known size, per volume (same order as
    /// `volume_states`).
    pub fn size_coverages(&self) -> Vec<f64> {
        self.inner
            .read()
            .volumes
            .iter()
            .map(|v| if v.files == 0 { 0.0 } else { v.sized as f64 / v.files as f64 })
            .collect()
    }

    /// Path of the index file, if this engine is persistent.
    pub fn index_path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Path of the index file inside a data directory.
    pub fn index_file_in(data_dir: impl AsRef<Path>) -> PathBuf {
        data_dir.as_ref().join(INDEX_FILE)
    }

    /// Monotonic counter bumped on every change to the index.
    pub fn generation(&self) -> u64 {
        self.inner.read().generation
    }

    /// Whether there are changes not yet written by [`FlatEngine::save`].
    pub fn is_dirty(&self) -> bool {
        self.dirty.load(Ordering::Relaxed)
    }

    fn touch(&self, inner: &mut Inner) {
        inner.generation += 1;
        inner.last_updated = Some(Utc::now());
        self.dirty.store(true, Ordering::Relaxed);
    }

    /// Write the index to disk (atomically). No-op for in-memory engines.
    pub fn save(&self) -> Result<()> {
        let Some(path) = &self.path else { return Ok(()) };
        // Compact first if tombstones have piled up.
        {
            let mut inner = self.inner.write();
            for v in &mut inner.volumes {
                v.prune_orphans();
                if v.deleted > 1024 && v.deleted * 8 > v.len() as u64 {
                    v.compact();
                }
            }
        }
        let inner = self.inner.read();
        self.dirty.store(false, Ordering::Relaxed);
        let tmp = path.with_extension("gidx.tmp");
        let res = save_file(&tmp, &inner).and_then(|_| Ok(fs::rename(&tmp, path)?));
        if res.is_err() {
            self.dirty.store(true, Ordering::Relaxed);
            let _ = fs::remove_file(&tmp);
        }
        res
    }

    /// Save only if something changed since the last save.
    pub fn save_if_dirty(&self) -> Result<()> {
        if self.is_dirty() {
            self.save()
        } else {
            Ok(())
        }
    }

    /// Remove everything from memory and delete the index file.
    pub fn clear(&self) -> Result<()> {
        let mut inner = self.inner.write();
        inner.volumes.clear();
        self.touch(&mut inner);
        self.dirty.store(false, Ordering::Relaxed);
        if let Some(path) = &self.path {
            if path.exists() {
                fs::remove_file(path)?;
            }
        }
        Ok(())
    }

    /// Record how far the change journal has been processed for a volume.
    pub fn update_journal_state(&self, volume_id: &VolumeId, state: JournalState) {
        let mut inner = self.inner.write();
        if let Some(v) = inner.volumes.iter_mut().find(|v| &v.info.id == volume_id) {
            v.info.journal_state = Some(state);
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Record that the change journal has been processed up to `next_usn`.
    /// This is bookkeeping only and does not by itself warrant a save.
    pub fn set_journal_position(&self, volume_id: &VolumeId, next_usn: i64) {
        let mut inner = self.inner.write();
        if let Some(v) = inner.volumes.iter_mut().find(|v| &v.info.id == volume_id) {
            if let Some(js) = v.info.journal_state.as_mut() {
                js.last_usn = next_usn;
            }
        }
    }

    /// Delete entries left inside deleted directories, returning how many.
    ///
    /// A change feed may report a directory's deletion without its contents
    /// (FSEvents history keeps one event per path), so call this once a burst
    /// of changes has been applied. It is a no-op unless a directory was
    /// deleted since the last call.
    pub fn prune_orphans(&self) -> usize {
        if !self.inner.read().volumes.iter().any(|v| v.orphans) {
            return 0;
        }
        let mut inner = self.inner.write();
        let pruned: usize = inner.volumes.iter_mut().map(Volume::prune_orphans).sum();
        if pruned > 0 {
            self.touch(&mut inner);
        }
        pruned
    }

    /// Fill in file sizes for a volume. Returns the number of files updated.
    pub fn apply_sizes(&self, volume_id: &VolumeId, table: &SizeTable) -> usize {
        let mut inner = self.inner.write();
        let Some(v) = inner.volumes.iter_mut().find(|v| &v.info.id == volume_id) else {
            return 0;
        };
        let applied = v.apply_sizes(table);
        self.touch(&mut inner);
        applied
    }

    /// Fraction (0..=1) of a volume's files that have a known size.
    pub fn size_coverage(&self, volume_id: &VolumeId) -> f64 {
        let inner = self.inner.read();
        inner
            .volumes
            .iter()
            .find(|v| &v.info.id == volume_id)
            .map_or(0.0, |v| if v.files == 0 { 0.0 } else { v.sized as f64 / v.files as f64 })
    }

    /// Build the per-directory space usage snapshot for a volume.
    ///
    /// This is an O(entries) aggregation (a few hundred milliseconds for
    /// millions of files); call it off the UI thread and keep the result.
    pub fn space_index(&self, volume_id: &VolumeId, metric: SizeMetric) -> Option<Arc<SpaceIndex>> {
        let inner = self.inner.read();
        let v = inner.volumes.iter().find(|v| &v.info.id == volume_id)?;
        Some(Arc::new(SpaceIndex::build(v, metric, inner.generation)))
    }

    fn plan<'a>(query: &'a SearchQuery, needle: &'a str) -> Plan<'a> {
        let p = query.plan();
        let test = match p.kind {
            QueryKind::Substring if needle.is_empty() => Test::All,
            QueryKind::Substring => Test::Substr(memmem::Finder::new(needle.as_bytes())),
            QueryKind::Exact => Test::Exact(needle.as_bytes()),
            QueryKind::Wildcard if !needle.is_empty() => {
                Test::Generic(Some(memmem::Finder::new(needle.as_bytes())))
            }
            QueryKind::Wildcard | QueryKind::Regex => Test::Generic(None),
        };
        let filters = query
            .filters()
            .iter()
            .map(|f| match f {
                SearchFilter::FilesOnly => CFilter::Files,
                SearchFilter::DirsOnly => CFilter::Dirs,
                SearchFilter::Extensions(e) => CFilter::Ext(e.clone()),
                SearchFilter::ExcludeExtensions(e) => CFilter::NotExt(e.clone()),
                SearchFilter::MinSize(s) => CFilter::MinSize(*s),
                SearchFilter::MaxSize(s) => CFilter::MaxSize(*s),
                SearchFilter::PathPrefix(p) => CFilter::PathPrefix(p.to_lowercase()),
                SearchFilter::ExcludePath(p) => CFilter::ExcludePath(p.to_lowercase()),
            })
            .collect();
        Plan {
            query,
            test,
            search_path: p.search_path,
            filters,
        }
    }

    /// Search, returning up to `limit` records, most recently modified first,
    /// plus the total number of matches.
    pub fn search_counted(&self, query: &SearchQuery, limit: usize) -> (Vec<SearchResult>, usize) {
        let p = query.plan();
        let needle = match p.kind {
            QueryKind::Substring | QueryKind::Exact => p.pattern.to_lowercase(),
            // Note: the literal pre-filter means a wildcard query compares
            // literal text the same way substring queries do (via lowercase).
            QueryKind::Wildcard => wildcard_literal(&p.pattern).unwrap_or_default(),
            QueryKind::Regex => String::new(),
        };
        let plan = Self::plan(query, &needle);

        let inner = self.inner.read();
        // (mtime, volume, entry). Entries without an mtime hold NO_TIME and sort last.
        let newest_first = |a: &(i64, usize, u32), b: &(i64, usize, u32)| {
            b.0.cmp(&a.0).then(a.1.cmp(&b.1)).then(a.2.cmp(&b.2))
        };
        let mut top = Vec::new();
        let mut total = 0usize;
        for (vi, v) in inner.volumes.iter().enumerate() {
            let mut hits = v.search(&plan);
            total += hits.len();
            if hits.len() > limit {
                let key = |&i: &u32| (v.mtime[i as usize], vi, i);
                hits.select_nth_unstable_by(limit, |a, b| newest_first(&key(a), &key(b)));
                hits.truncate(limit);
            }
            top.extend(hits.into_iter().map(|i| (v.mtime[i as usize], vi, i)));
        }
        top.sort_unstable_by(newest_first);
        top.truncate(limit);
        let mut sc = Scratch::default();
        let out = top
            .into_iter()
            .map(|(_, vi, i)| SearchResult::new(inner.volumes[vi].record(i as usize, &mut sc), 0))
            .collect();
        (out, total)
    }
}

impl SearchEngine for FlatEngine {
    fn add_volume_records(&self, volume: &VolumeInfo, records: Vec<FileRecord>) {
        // Build outside the lock so searches keep working during ingestion.
        let start = std::time::Instant::now();
        let vol = Volume::from_records(volume, records);
        tracing::info!(
            volume = %volume.mount_point,
            files = vol.files,
            dirs = vol.dirs,
            ms = start.elapsed().as_millis() as u64,
            "Volume ingested"
        );
        let mut inner = self.inner.write();
        match inner.volumes.iter_mut().find(|v| v.info.id == volume.id) {
            Some(slot) => *slot = vol,
            None => inner.volumes.push(vol),
        }
        self.touch(&mut inner);
    }

    fn apply_change(&self, event: ChangeEvent) {
        let mut inner = self.inner.write();
        let Some(v) = inner.volumes.iter_mut().find(|v| v.info.id == event.volume_id) else {
            return;
        };
        match event.kind {
            ChangeKind::Created => v.create(event.file_id, event.parent_id, &event.name, event.is_dir),
            ChangeKind::Deleted => v.delete(event.file_id),
            ChangeKind::Renamed => {
                let name = event.new_name.as_deref().unwrap_or(&event.name);
                let parent = event.new_parent_id.or(event.parent_id);
                match v.id_map.get(event.file_id.as_u64()) {
                    Some(old) => v.rename(old as usize, name, parent),
                    None => v.create(event.file_id, parent, name, event.is_dir),
                }
            }
            ChangeKind::Modified => {}
            _ => return,
        }
        // Events carry no timestamps; the event itself is the latest activity
        // on the entry, so it stands in for the mtime that recency sorting uses.
        if !matches!(event.kind, ChangeKind::Deleted) {
            if let Some(i) = v.id_map.get(event.file_id.as_u64()) {
                v.mtime[i as usize] = Utc::now().timestamp_millis();
            }
        }
        if event.sequence > 0 {
            if let Some(js) = v.info.journal_state.as_mut() {
                js.last_usn = js.last_usn.max(event.sequence);
            }
        }
        self.touch(&mut inner);
    }

    fn search(&self, query: &SearchQuery) -> Vec<SearchResult> {
        self.search_limited(query, usize::MAX)
    }

    fn search_limited(&self, query: &SearchQuery, limit: usize) -> Vec<SearchResult> {
        if limit == 0 {
            return Vec::new();
        }
        self.search_counted(query, limit).0
    }

    fn stats(&self) -> IndexStats {
        let inner = self.inner.read();
        let mut s = IndexStats::new();
        for v in &inner.volumes {
            s.total_files += v.files;
            s.total_dirs += v.dirs;
            s.total_size += v.total_size;
        }
        s.volume_count = inner.volumes.len() as u32;
        s.last_updated = inner.last_updated;
        s
    }

    fn volume_states(&self) -> Vec<VolumeIndexState> {
        self.inner.read().volumes.iter().map(Volume::state).collect()
    }

    fn mark_needs_rescan(&self, volume_id: &VolumeId, reason: &str) {
        tracing::warn!(volume = %volume_id, reason = %reason, "Volume marked for rescan");
        let mut inner = self.inner.write();
        if let Some(v) = inner.volumes.iter_mut().find(|v| &v.info.id == volume_id) {
            v.needs_rescan = true;
            self.dirty.store(true, Ordering::Relaxed);
        }
    }

    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

// ---------------------------------------------------------------------------
// Space usage
// ---------------------------------------------------------------------------

/// Which size to aggregate for the space-usage view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SizeMetric {
    /// Bytes allocated on disk (falls back to logical size where unknown).
    #[default]
    Allocated,
    /// Logical file size.
    Logical,
}

/// Immutable snapshot of a volume's directory tree with aggregated sizes.
///
/// Node ids are entry indices and are only meaningful within one snapshot.
pub struct SpaceIndex {
    /// Volume this snapshot describes.
    pub volume: VolumeInfo,
    /// Metric the totals were computed with.
    pub metric: SizeMetric,
    /// Engine generation the snapshot was taken at.
    pub generation: u64,
    /// Sum of all file sizes in the snapshot.
    pub grand_total: u64,
    /// Number of files in the snapshot.
    pub file_count: u64,
    /// Number of files whose size is known.
    pub sized_files: u64,

    names: Arc<Vec<u8>>,
    name_off: Arc<Vec<u32>>,
    flags: Vec<u8>,
    parent: Vec<u32>,
    prefixes: Vec<String>,
    total: Vec<u64>,
    count: Vec<u32>,
    child_start: Vec<u32>,
    children: Vec<u32>,
    roots: Vec<u32>,
}

impl SpaceIndex {
    fn build(v: &Volume, metric: SizeMetric, generation: u64) -> Self {
        let n = v.len();
        let mut total = vec![0u64; n];
        let mut count = vec![0u32; n];
        let (mut grand_total, mut file_count, mut sized_files) = (0u64, 0u64, 0u64);

        for i in 0..n {
            if v.flags[i] & (F_DELETED | F_DIR) != 0 {
                continue;
            }
            let own = match metric {
                SizeMetric::Allocated if v.alloc[i] != NO_SIZE => v.alloc[i],
                _ if v.size[i] != NO_SIZE => v.size[i],
                _ => 0,
            };
            file_count += 1;
            sized_files += (v.size[i] != NO_SIZE) as u64;
            grand_total += own;
            // Credit the file and every ancestor.
            let mut j = i;
            for _ in 0..MAX_DEPTH {
                total[j] += own;
                count[j] += 1;
                if v.flags[j] & F_ROOT != 0 {
                    break;
                }
                j = v.parent[j] as usize;
            }
        }

        // Children lists in CSR form (counting sort by parent).
        let mut child_start = vec![0u32; n + 1];
        let mut roots = Vec::new();
        for i in 0..n {
            if v.flags[i] & F_DELETED != 0 {
                continue;
            }
            if v.flags[i] & F_ROOT != 0 {
                roots.push(i as u32);
            } else {
                child_start[v.parent[i] as usize + 1] += 1;
            }
        }
        for i in 0..n {
            child_start[i + 1] += child_start[i];
        }
        let mut cursor = child_start.clone();
        let mut children = vec![0u32; child_start[n] as usize];
        for i in 0..n {
            if v.flags[i] & (F_DELETED | F_ROOT) == 0 {
                let p = v.parent[i] as usize;
                children[cursor[p] as usize] = i as u32;
                cursor[p] += 1;
            }
        }
        drop(cursor);

        // Largest first, everywhere.
        let by_size = |a: &u32, b: &u32| total[*b as usize].cmp(&total[*a as usize]).then(a.cmp(b));
        roots.sort_unstable_by(by_size);
        {
            let mut rest: &mut [u32] = &mut children;
            let mut lists = Vec::with_capacity(n);
            for i in 0..n {
                let len = (child_start[i + 1] - child_start[i]) as usize;
                let (head, tail) = rest.split_at_mut(len);
                if len > 1 {
                    lists.push(head);
                }
                rest = tail;
            }
            lists.into_par_iter().for_each(|l| l.sort_unstable_by(by_size));
        }

        SpaceIndex {
            volume: v.info.clone(),
            metric,
            generation,
            grand_total,
            file_count,
            sized_files,
            names: Arc::clone(&v.names),
            name_off: Arc::clone(&v.name_off),
            flags: v.flags.clone(),
            parent: v.parent.clone(),
            prefixes: v.prefixes.clone(),
            total,
            count,
            child_start,
            children,
            roots,
        }
    }

    /// Number of node ids in this snapshot (ids are `0..len`).
    pub fn len(&self) -> u32 {
        self.flags.len() as u32
    }

    /// Whether the snapshot has no entries.
    pub fn is_empty(&self) -> bool {
        self.flags.is_empty()
    }

    /// Whether the node is a live (not deleted) file.
    pub fn is_file(&self, node: u32) -> bool {
        self.flags[node as usize] & (F_DIR | F_DELETED) == 0
    }

    /// Children of `dir`, or the top-level entries for `None`.
    pub fn entries(&self, dir: Option<u32>) -> &[u32] {
        match dir {
            Some(d) => self.children(d),
            None => self.roots(),
        }
    }

    /// Total bytes under `dir`, or of the whole snapshot for `None`.
    pub fn total_of(&self, dir: Option<u32>) -> u64 {
        dir.map_or(self.grand_total, |d| self.total(d))
    }

    /// Resolve a path such as `C:\Users\me` to a directory node.
    /// `Some(None)` is the volume root; `None` means "not in this volume".
    pub fn find_dir(&self, path: &str) -> Option<Option<u32>> {
        let sep = path_sep(&self.volume) as char;
        let norm = path.replace(['/', '\\'], sep.encode_utf8(&mut [0; 4])).to_lowercase();
        let norm = norm.trim_end_matches(sep);
        if norm == self.mount().to_lowercase().trim_end_matches(sep) {
            return Some(None);
        }
        // Top-level entries carry their own parent directory: usually the
        // mount point, but not always (macOS shows /Users from the data volume).
        let (mut cur, rest) = self.roots().iter().find_map(|&r| {
            if !self.is_dir(r) {
                return None;
            }
            let top = format!("{}{}", self.prefixes[self.parent[r as usize] as usize], self.name(r)).to_lowercase();
            let rest = norm.strip_prefix(top.as_str())?;
            (rest.is_empty() || rest.starts_with(sep)).then_some((r, rest))
        })?;
        for part in rest.split(sep).filter(|p| !p.is_empty()) {
            cur = self
                .children(cur)
                .iter()
                .copied()
                .find(|&c| self.is_dir(c) && self.name(c).to_lowercase() == part)?;
        }
        Some(Some(cur))
    }

    /// Whether any file sizes are known at all.
    pub fn has_sizes(&self) -> bool {
        self.sized_files > 0
    }

    /// Top-level entries, largest first.
    pub fn roots(&self) -> &[u32] {
        &self.roots
    }

    /// Children of a directory, largest first.
    pub fn children(&self, node: u32) -> &[u32] {
        let n = node as usize;
        &self.children[self.child_start[n] as usize..self.child_start[n + 1] as usize]
    }

    /// Total bytes under a node (the file's own size for files).
    pub fn total(&self, node: u32) -> u64 {
        self.total[node as usize]
    }

    /// Number of files under a node (1 for files).
    pub fn files(&self, node: u32) -> u32 {
        self.count[node as usize]
    }

    /// Whether the node is a directory.
    pub fn is_dir(&self, node: u32) -> bool {
        self.flags[node as usize] & F_DIR != 0
    }

    /// Parent directory, or `None` for top-level entries.
    pub fn parent(&self, node: u32) -> Option<u32> {
        (self.flags[node as usize] & F_ROOT == 0).then(|| self.parent[node as usize])
    }

    /// Entry name.
    pub fn name(&self, node: u32) -> Cow<'_, str> {
        let n = node as usize;
        String::from_utf8_lossy(&self.names[self.name_off[n] as usize..self.name_off[n + 1] as usize])
    }

    /// Lowercased extension of a file name (empty if none).
    pub fn extension(&self, node: u32) -> String {
        let n = node as usize;
        let name = &self.names[self.name_off[n] as usize..self.name_off[n + 1] as usize];
        extension(name)
            .filter(|e| !e.is_empty() && e.len() <= 12)
            .map(|e| String::from_utf8_lossy(e).to_lowercase())
            .unwrap_or_default()
    }

    /// Root directory of the volume, e.g. `C:\`.
    pub fn mount(&self) -> String {
        mount_dir(&self.volume)
    }

    /// Full path of a node.
    pub fn path(&self, node: u32) -> String {
        let mut chain = vec![node];
        let mut j = node;
        while let Some(p) = self.parent(j) {
            if chain.len() >= MAX_DEPTH {
                break;
            }
            chain.push(p);
            j = p;
        }
        let mut out = if self.flags[j as usize] & F_ROOT != 0 {
            self.prefixes[self.parent[j as usize] as usize].clone()
        } else {
            String::new()
        };
        let sep = path_sep(&self.volume) as char;
        for (k, &e) in chain.iter().rev().enumerate() {
            if k > 0 {
                out.push(sep);
            }
            out.push_str(&self.name(e));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// Persistence
// ---------------------------------------------------------------------------

#[derive(Serialize, Deserialize)]
struct VolumeMeta {
    info: VolumeInfo,
    needs_rescan: bool,
    prefixes: Vec<String>,
    entries: u64,
}

#[derive(Serialize, Deserialize)]
struct FileMeta {
    last_updated_ms: Option<i64>,
    volumes: Vec<VolumeMeta>,
}

struct HashWriter<W: Write> {
    w: W,
    crc: crc32fast::Hasher,
}

impl<W: Write> HashWriter<W> {
    fn put(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.crc.update(bytes);
        self.w.write_all(bytes)
    }

    fn section(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        self.put(&(bytes.len() as u64).to_le_bytes())?;
        self.put(bytes)
    }

    fn ints<T: Copy, const N: usize>(&mut self, col: &[T], enc: fn(T) -> [u8; N]) -> std::io::Result<()> {
        self.put(&((col.len() * N) as u64).to_le_bytes())?;
        let mut buf = vec![0u8; 8192 * N];
        for chunk in col.chunks(8192) {
            for (dst, &v) in buf.chunks_exact_mut(N).zip(chunk) {
                dst.copy_from_slice(&enc(v));
            }
            self.put(&buf[..chunk.len() * N])?;
        }
        Ok(())
    }
}

fn save_file(path: &Path, inner: &Inner) -> Result<()> {
    let meta = FileMeta {
        last_updated_ms: inner.last_updated.map(|t| t.timestamp_millis()),
        volumes: inner
            .volumes
            .iter()
            .map(|v| VolumeMeta {
                info: v.info.clone(),
                needs_rescan: v.needs_rescan,
                prefixes: v.prefixes.clone(),
                entries: v.len() as u64,
            })
            .collect(),
    };
    let mut w = HashWriter {
        w: BufWriter::with_capacity(1 << 20, File::create(path)?),
        crc: crc32fast::Hasher::new(),
    };
    w.put(MAGIC)?;
    w.put(&FORMAT_VERSION.to_le_bytes())?;
    w.section(&bincode::serialize(&meta)?)?;
    for v in &inner.volumes {
        w.ints(&v.ids, u64::to_le_bytes)?;
        w.ints(&v.parent, u32::to_le_bytes)?;
        w.section(&v.flags)?;
        w.ints(&v.size, u64::to_le_bytes)?;
        w.ints(&v.alloc, u64::to_le_bytes)?;
        w.ints(&v.mtime, i64::to_le_bytes)?;
        w.section(&v.names)?;
        w.ints(&v.name_off, u32::to_le_bytes)?;
        w.section(&v.lower)?;
        w.ints(&v.lower_off, u32::to_le_bytes)?;
    }
    let crc = w.crc.clone().finalize();
    w.w.write_all(&crc.to_le_bytes())?;
    w.w.flush()?;
    Ok(())
}

fn corrupt(reason: impl Into<String>) -> GlintError {
    GlintError::IndexCorrupted { reason: reason.into() }
}

struct Reader<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Result<&'a [u8]> {
        let end = self.pos.checked_add(len).filter(|&e| e <= self.data.len());
        let end = end.ok_or_else(|| corrupt("unexpected end of index file"))?;
        let s = &self.data[self.pos..end];
        self.pos = end;
        Ok(s)
    }

    fn section(&mut self) -> Result<&'a [u8]> {
        let len = u64::from_le_bytes(self.take(8)?.try_into().unwrap());
        self.take(usize::try_from(len).map_err(|_| corrupt("section too large"))?)
    }

    fn ints<T, const N: usize>(&mut self, dec: fn([u8; N]) -> T) -> Result<Vec<T>> {
        let s = self.section()?;
        if s.len() % N != 0 {
            return Err(corrupt("misaligned column"));
        }
        Ok(s.chunks_exact(N).map(|c| dec(c.try_into().unwrap())).collect())
    }
}

fn check_offsets(off: &[u32], n: usize, blob_len: usize, what: &str) -> Result<()> {
    if off.len() != n + 1
        || off.first() != Some(&0)
        || off.last().map(|&o| o as usize) != Some(blob_len)
        || off.windows(2).any(|w| w[0] > w[1])
    {
        return Err(corrupt(format!("bad {what} offsets")));
    }
    Ok(())
}

fn load_file(path: &Path) -> Result<Inner> {
    let data = fs::read(path)?;
    if data.len() < MAGIC.len() + 8 || &data[..MAGIC.len()] != MAGIC {
        return Err(corrupt("not a glint index file"));
    }
    let (body, tail) = data.split_at(data.len() - 4);
    if crc32fast::hash(body) != u32::from_le_bytes(tail.try_into().unwrap()) {
        return Err(corrupt("checksum mismatch"));
    }
    let mut r = Reader { data: body, pos: MAGIC.len() };
    let version = u32::from_le_bytes(r.take(4)?.try_into().unwrap());
    if version != FORMAT_VERSION {
        return Err(GlintError::IndexVersionMismatch {
            found: version,
            expected: FORMAT_VERSION,
        });
    }
    let meta: FileMeta = bincode::deserialize(r.section()?)?;

    let mut volumes = Vec::with_capacity(meta.volumes.len());
    for m in meta.volumes {
        let n = usize::try_from(m.entries).map_err(|_| corrupt("entry count"))?;
        let mut v = Volume::empty(m.info);
        v.needs_rescan = m.needs_rescan;
        v.prefixes_lower = m.prefixes.iter().map(|p| p.to_lowercase()).collect();
        v.prefixes = m.prefixes;

        v.ids = r.ints(u64::from_le_bytes)?;
        v.parent = r.ints(u32::from_le_bytes)?;
        v.flags = r.section()?.to_vec();
        v.size = r.ints(u64::from_le_bytes)?;
        v.alloc = r.ints(u64::from_le_bytes)?;
        v.mtime = r.ints(i64::from_le_bytes)?;
        let names = r.section()?.to_vec();
        let name_off = r.ints(u32::from_le_bytes)?;
        v.lower = r.section()?.to_vec();
        v.lower_off = r.ints(u32::from_le_bytes)?;

        if [v.ids.len(), v.parent.len(), v.flags.len(), v.size.len(), v.alloc.len(), v.mtime.len()]
            .iter()
            .any(|&l| l != n)
        {
            return Err(corrupt("column length mismatch"));
        }
        check_offsets(&name_off, n, names.len(), "name")?;
        check_offsets(&v.lower_off, n, v.lower.len(), "lowercase name")?;
        for i in 0..n {
            let limit = if v.flags[i] & F_ROOT != 0 { v.prefixes.len() } else { n };
            if v.parent[i] as usize >= limit {
                return Err(corrupt("parent link out of range"));
            }
        }
        v.names = Arc::new(names);
        v.name_off = Arc::new(name_off);

        for i in 0..n {
            if v.flags[i] & F_DELETED != 0 {
                v.deleted += 1;
            } else if v.flags[i] & F_DIR != 0 {
                v.dirs += 1;
            } else {
                v.files += 1;
                if v.size[i] != NO_SIZE {
                    v.total_size = v.total_size.wrapping_add(v.size[i]);
                    v.sized += 1;
                }
            }
        }
        v.id_map = IdMap::build(&v.ids, &v.flags);
        volumes.push(v);
    }

    Ok(Inner {
        volumes,
        last_updated: meta.last_updated_ms.and_then(DateTime::<Utc>::from_timestamp_millis),
        generation: 1,
    })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::parse_query;

    fn vol() -> VolumeInfo {
        VolumeInfo::new(VolumeId::new("VOL1"), "C:\\", "NTFS")
    }

    fn rec(id: u64, parent: u64, name: &str, path: &str, is_dir: bool) -> FileRecord {
        FileRecord::new(
            FileId::new(id),
            Some(FileId::new(parent)),
            VolumeId::new("VOL1"),
            name.to_string(),
            path.to_string(),
            is_dir,
        )
    }

    /// A small tree. Parent 5 (the NTFS root) is deliberately not a record.
    fn records() -> Vec<FileRecord> {
        vec![
            rec(10, 5, "Users", "C:\\Users", true),
            rec(11, 10, "Ümesh", "C:\\Users\\Ümesh", true),
            rec(12, 11, "README.md", "C:\\Users\\Ümesh\\README.md", false),
            rec(13, 11, "main.rs", "C:\\Users\\Ümesh\\main.rs", false),
            rec(14, 5, "Windows", "C:\\Windows", true),
            rec(15, 14, "notepad.exe", "C:\\Windows\\notepad.exe", false),
            rec(16, 14, "readme.txt", "C:\\Windows\\readme.txt", false),
            rec(17, 11, "lib.RS", "C:\\Users\\Ümesh\\lib.RS", false),
            rec(18, 11, "src", "C:\\Users\\Ümesh\\src", true),
            rec(19, 18, "mod.rs", "C:\\Users\\Ümesh\\src\\mod.rs", false),
            // Parent 99 is missing (e.g. a filtered system directory).
            rec(20, 99, "orphan.dat", "C:\\Hidden\\orphan.dat", false),
            rec(21, 5, "ÄÖ straße.TXT", "C:\\ÄÖ straße.TXT", false),
        ]
    }

    fn engine() -> FlatEngine {
        let e = FlatEngine::new();
        e.add_volume_records(&vol(), records());
        e
    }

    fn paths(e: &FlatEngine, q: &str) -> Vec<String> {
        let mut v: Vec<String> = e
            .search(&parse_query(q).unwrap())
            .into_iter()
            .map(|r| r.record.path)
            .collect();
        v.sort();
        v
    }

    #[test]
    fn paths_are_reconstructed_exactly() {
        let e = engine();
        let mut got = paths(&e, "");
        let mut want: Vec<String> = records().into_iter().map(|r| r.path).collect();
        got.sort();
        want.sort();
        assert_eq!(got, want);
    }

    #[test]
    fn matches_reference_semantics() {
        // Every query must return exactly what `SearchQuery::matches` accepts.
        let e = engine();
        let queries = [
            "", "readme", "README", "rs", ".rs", "*.rs", "*.RS", "r*e.*", "????.rs", "*", "?",
            "r/^m.*\\.rs$/", "r/\\d/", "ümesh", "straße", "ÄÖ", "*straße*", "path: users",
            "path: ümesh\\src", "path: *windows*exe", "path: r/users.*rs$/", "file:", "dir:",
            "rs file:", "ext:rs", "ext:RS,md", "readme ext:txt", "in:c:\\users", "rs in:C:\\Users\\Ümesh\\src",
            "s", "zzzz", "e.r", "mod.rs", "orphan",
        ];
        for q in queries {
            let query = parse_query(q).unwrap();
            let mut want: Vec<String> = records()
                .into_iter()
                .filter(|r| query.matches(r))
                .map(|r| r.path)
                .collect();
            want.sort();
            assert_eq!(paths(&e, q), want, "query {q:?}");
        }
        let exact = SearchQuery::exact("README.md");
        assert_eq!(e.search(&exact).len(), 1);
    }

    #[test]
    fn limit_and_count() {
        let e = engine();
        let (res, total) = e.search_counted(&parse_query("").unwrap(), 3);
        assert_eq!(res.len(), 3);
        assert_eq!(total, records().len());
        assert!(e.search_limited(&parse_query("rs").unwrap(), 0).is_empty());
    }

    #[test]
    fn newest_first_across_volumes_and_changes() {
        let at = |s| DateTime::<Utc>::from_timestamp(s, 0).unwrap();
        let other = VolumeInfo::new(VolumeId::new("VOL2"), "D:\\", "NTFS");
        let e = FlatEngine::new();
        e.add_volume_records(
            &vol(),
            vec![
                rec(10, 5, "old.txt", "C:\\old.txt", false).with_modified(at(100)),
                rec(11, 5, "undated.txt", "C:\\undated.txt", false),
                rec(12, 5, "new.txt", "C:\\new.txt", false).with_modified(at(300)),
            ],
        );
        let mut mid = rec(20, 5, "mid.txt", "D:\\mid.txt", false).with_modified(at(200));
        mid.volume_id = other.id.clone();
        e.add_volume_records(&other, vec![mid]);

        let names = |limit| -> Vec<String> {
            e.search_counted(&parse_query("").unwrap(), limit).0.into_iter().map(|r| r.record.name).collect()
        };
        assert_eq!(names(10), ["new.txt", "mid.txt", "old.txt", "undated.txt"]);
        assert_eq!(names(2), ["new.txt", "mid.txt"]);

        e.apply_change(ChangeEvent::created(vol().id, FileId::new(13), Some(FileId::new(5)), "fresh.txt".into(), false, 1));
        assert_eq!(names(1), ["fresh.txt"]);
    }

    #[test]
    fn match_cannot_straddle_two_names() {
        let e = FlatEngine::new();
        e.add_volume_records(
            &vol(),
            vec![rec(10, 5, "abc", "C:\\abc", false), rec(11, 5, "def", "C:\\def", false)],
        );
        assert!(paths(&e, "cd").is_empty());
        assert_eq!(paths(&e, "bc"), vec!["C:\\abc"]);
        assert_eq!(paths(&e, "de"), vec!["C:\\def"]);
    }

    #[test]
    fn create_delete_rename_move() {
        let e = engine();
        let v = VolumeId::new("VOL1");

        e.apply_change(ChangeEvent::created(v.clone(), FileId::new(30), Some(FileId::new(18)), "new.rs".into(), false, 1));
        assert_eq!(paths(&e, "new.rs"), vec!["C:\\Users\\Ümesh\\src\\new.rs"]);

        // Renaming a directory moves everything beneath it.
        e.apply_change(ChangeEvent::renamed(v.clone(), FileId::new(18), Some(FileId::new(11)), String::new(), "source".into(), Some(FileId::new(11)), true, 2));
        assert_eq!(paths(&e, "mod.rs"), vec!["C:\\Users\\Ümesh\\source\\mod.rs"]);
        assert_eq!(paths(&e, "new.rs"), vec!["C:\\Users\\Ümesh\\source\\new.rs"]);
        assert!(paths(&e, "dir: src").is_empty());

        // Moving a directory to another parent.
        e.apply_change(ChangeEvent::renamed(v.clone(), FileId::new(18), Some(FileId::new(14)), String::new(), "source".into(), Some(FileId::new(14)), true, 3));
        assert_eq!(paths(&e, "mod.rs"), vec!["C:\\Windows\\source\\mod.rs"]);

        e.apply_change(ChangeEvent::deleted(v.clone(), FileId::new(19), Some(FileId::new(18)), "mod.rs".into(), false, 4));
        assert!(paths(&e, "mod.rs").is_empty());

        let s = e.stats();
        assert_eq!(s.total_dirs, 4);
        assert_eq!(s.total_files, 8);
        assert_eq!(s.total_entries() as usize, paths(&e, "").len());
    }

    #[test]
    fn save_load_roundtrip_and_compaction() {
        let dir = tempfile::tempdir().unwrap();
        let v = VolumeId::new("VOL1");
        {
            let e = FlatEngine::open(dir.path()).unwrap();
            e.add_volume_records(&vol(), records());
            e.apply_change(ChangeEvent::deleted(v.clone(), FileId::new(15), None, "notepad.exe".into(), false, 1));
            e.apply_change(ChangeEvent::renamed(v.clone(), FileId::new(18), Some(FileId::new(11)), String::new(), "source".into(), None, true, 2));
            let mut t = SizeTable::with_len(32);
            t.size[12] = 100;
            t.allocated[12] = 4096;
            assert_eq!(e.apply_sizes(&v, &t), 1);
            e.save().unwrap();
            assert!(!e.is_dirty());
        }
        let e = FlatEngine::open(dir.path()).unwrap();
        let before = paths(&e, "");
        let before_len = before.len();
        assert_eq!(before.len(), records().len() - 1);
        assert_eq!(paths(&e, "mod.rs"), vec!["C:\\Users\\Ümesh\\source\\mod.rs"]);
        assert_eq!(e.stats().total_size, 100);
        e.set_size(&v, FileId::new(12), 250, 4096);
        e.set_size(&v, FileId::new(13), 50, 4096);
        e.set_size(&v, FileId::new(18), 999, 0); // a directory: ignored
        assert_eq!(e.stats().total_size, 300);
        assert_eq!(e.size_coverages(), vec![2.0 / 7.0]);
        e.set_size(&v, FileId::new(12), 100, 4096);
        e.set_size(&v, FileId::new(13), 0, 0);
        assert_eq!(e.stats().total_size, 100);
        let lazy = FlatEngine::at(dir.path());
        assert_eq!(lazy.stats().total_entries(), 0);
        lazy.reload().unwrap();
        assert_eq!(lazy.stats().total_entries() as usize, before_len);
        let readme = &e.search(&parse_query("README.md").unwrap())[0].record;
        assert_eq!(readme.size, Some(100));
        assert_eq!(readme.parent_id, Some(FileId::new(11)));

        // Compaction keeps every path intact.
        e.inner.write().volumes[0].compact();
        assert_eq!(e.inner.read().volumes[0].deleted, 0);
        assert_eq!(paths(&e, ""), before);
        e.apply_change(ChangeEvent::created(v, FileId::new(40), Some(FileId::new(18)), "x.rs".into(), false, 9));
        assert_eq!(paths(&e, "x.rs"), vec!["C:\\Users\\Ümesh\\source\\x.rs"]);
    }

    #[test]
    fn corrupt_file_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let e = FlatEngine::open(dir.path()).unwrap();
        e.add_volume_records(&vol(), records());
        e.save().unwrap();
        let path = FlatEngine::index_file_in(dir.path());
        let mut bytes = fs::read(&path).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0xFF;
        fs::write(&path, &bytes).unwrap();
        assert!(load_file(&path).is_err());
        // `open` degrades to an empty index instead of failing.
        assert_eq!(FlatEngine::open(dir.path()).unwrap().stats().total_entries(), 0);
    }

    #[test]
    fn space_index_aggregates() {
        let e = engine();
        let v = VolumeId::new("VOL1");
        let mut t = SizeTable::with_len(32);
        for (id, size, alloc) in [(12, 100, 4096), (13, 200, 4096), (15, 1000, 8192), (16, 10, 0), (17, 1, 4096), (19, 50, 4096)] {
            t.size[id] = size;
            t.allocated[id] = alloc;
        }
        e.apply_sizes(&v, &t);

        let s = e.space_index(&v, SizeMetric::Logical).unwrap();
        assert_eq!(s.grand_total, 1361);
        assert_eq!(s.sized_files, 6);
        let names: Vec<_> = s.roots().iter().map(|&r| (s.name(r).into_owned(), s.total(r))).collect();
        assert_eq!(names[0], ("Windows".to_string(), 1010));
        assert_eq!(names[1], ("Users".to_string(), 351));
        let users = s.roots()[1];
        let umesh = s.children(users)[0];
        assert_eq!(s.total(umesh), 351);
        assert_eq!(s.files(umesh), 4);
        let kids: Vec<_> = s.children(umesh).iter().map(|&c| s.name(c).into_owned()).collect();
        assert_eq!(kids, ["main.rs", "README.md", "src", "lib.RS"]);
        let src = s.children(umesh)[2];
        assert_eq!(s.path(src), "C:\\Users\\Ümesh\\src");
        assert_eq!(s.find_dir("c:/users/ümesh/SRC"), Some(Some(src)));
        assert_eq!(s.find_dir("C:"), Some(None));
        assert_eq!(s.find_dir("C:\\"), Some(None));
        assert_eq!(s.find_dir("C:\\nope"), None);
        assert_eq!(s.find_dir("D:\\Users"), None);
        assert_eq!(s.total_of(None), 1361);
        assert_eq!(s.parent(src), Some(umesh));
        assert_eq!(s.extension(s.children(umesh)[3]), "rs");

        let a = e.space_index(&v, SizeMetric::Allocated).unwrap();
        assert_eq!(a.grand_total, 4096 * 4 + 8192);
        assert_eq!(a.name(a.roots()[0]), "Users");
    }

    /// A macOS data volume: `/` separators, and a firmlinked folder (`/Users`)
    /// that is listed at the top level although it lives under the mount point.
    #[test]
    fn unix_volume_paths_firmlinks_and_orphans() {
        let data = VolumeInfo::new(VolumeId::new("data"), "/System/Volumes/Data", "APFS");
        let v = data.id.clone();
        let mut users = FileRecord::new(FileId::new(10), None, v.clone(), "Users".into(), "/Users".into(), true);
        users.parent_id = None;
        let mut big = FileRecord::new(FileId::new(13), Some(FileId::new(12)), v.clone(), "big.bin".into(), String::new(), false);
        big.size = Some(100);
        big.allocated = Some(4096);
        let records = vec![
            users,
            FileRecord::new(FileId::new(11), Some(FileId::new(10)), v.clone(), "me".into(), String::new(), true),
            FileRecord::new(FileId::new(12), Some(FileId::new(11)), v.clone(), "proj".into(), String::new(), true),
            big,
            FileRecord::new(FileId::new(14), Some(FileId::new(2)), v.clone(), ".fseventsd".into(), "/System/Volumes/Data/.fseventsd".into(), true),
        ];
        let e = FlatEngine::new();
        e.add_volume_records(&data, records);

        assert_eq!(paths(&e, "big"), vec!["/Users/me/proj/big.bin"]);
        assert_eq!(paths(&e, "fseventsd"), vec!["/System/Volumes/Data/.fseventsd"]);
        assert_eq!(paths(&e, "path: users/me/"), vec!["/Users/me/proj", "/Users/me/proj/big.bin"]);
        assert_eq!(e.search(&parse_query("big").unwrap())[0].record.allocated, Some(4096));

        let s = e.space_index(&v, SizeMetric::Allocated).unwrap();
        let proj = s.find_dir("/Users/me/proj/").unwrap().unwrap();
        assert_eq!(s.path(proj), "/Users/me/proj");
        assert_eq!(s.total(proj), 4096);
        assert_eq!(s.find_dir("/System/Volumes/Data"), Some(None));
        assert!(s.find_dir("/System/Volumes/Data/.fseventsd").unwrap().is_some());
        assert_eq!(s.find_dir("/Users/nobody"), None);
        assert_eq!(s.find_dir("/Usersx"), None);

        // A directory deleted without its contents being reported: pruning
        // removes everything that was inside it.
        e.apply_change(ChangeEvent::deleted(v.clone(), FileId::new(11), None, String::new(), true, 1));
        assert_eq!(paths(&e, "").len(), 4);
        assert_eq!(e.prune_orphans(), 2);
        assert_eq!(paths(&e, ""), vec!["/System/Volumes/Data/.fseventsd", "/Users"]);
        assert_eq!(e.stats().total_entries(), 2);
        assert_eq!(e.prune_orphans(), 0);
    }

    #[test]
    fn sparse_ids_work() {
        let e = FlatEngine::new();
        let big = 1u64 << 40;
        e.add_volume_records(
            &vol(),
            vec![rec(big, 5, "dir", "C:\\dir", true), rec(big + 7, big, "f.txt", "C:\\dir\\f.txt", false)],
        );
        assert_eq!(paths(&e, "f.txt"), vec!["C:\\dir\\f.txt"]);
    }
}
