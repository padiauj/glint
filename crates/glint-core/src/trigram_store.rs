//! Trigram index persistence.
//!
//! Stores the *entire* `TrigramEngine` state in a single file for fast startup:
//! - doc table (doc_id -> FileRecord)
//! - key_to_doc map
//! - trigram postings (trigram -> sorted doc_id list)
//! - volume_states
//!
//! Format is bincode(+lz4) with a small header and crc32 for corruption detection.

use crate::error::{GlintError, Result};
use crate::index::VolumeIndexState;
use crate::search_engine::TrigramEngine;
use crate::types::FileRecord;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};

const MAGIC_HEADER: &[u8; 4] = b"TRI0";
const MAGIC_FOOTER: &[u8; 4] = b"0IRT";
const VERSION: u32 = 1;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Header {
    magic: [u8; 4],
    version: u32,
    flags: u32,
    payload_len: u64,
    reserved: [u8; 12],
}

impl Header {
    fn new(payload_len: u64, flags: u32) -> Self {
        Self {
            magic: *MAGIC_HEADER,
            version: VERSION,
            flags,
            payload_len,
            reserved: [0; 12],
        }
    }

    fn validate(&self) -> Result<()> {
        if self.magic != *MAGIC_HEADER {
            return Err(GlintError::IndexCorrupted {
                reason: "Invalid trigram header magic".to_string(),
            });
        }
        if self.version != VERSION {
            return Err(GlintError::IndexVersionMismatch {
                found: self.version,
                expected: VERSION,
            });
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Payload {
    next_doc_id: u64,
    key_to_doc: HashMap<(String, u64), u64>,
    doc_to_record: HashMap<u64, FileRecord>,
    trigram_to_docs: HashMap<u32, Vec<u64>>,
    volume_states: HashMap<String, VolumeIndexState>,
}

/// Storage wrapper.
pub struct TrigramStore {
    base_dir: PathBuf,
}

impl TrigramStore {
    pub fn new(base_dir: impl AsRef<Path>) -> Self {
        Self {
            base_dir: base_dir.as_ref().to_path_buf(),
        }
    }

    pub fn path(&self) -> PathBuf {
        self.base_dir.join("glint.tri")
    }

    fn temp_path(&self) -> PathBuf {
        self.base_dir.join("glint.tri.tmp")
    }

    fn backup_path(&self) -> PathBuf {
        self.base_dir.join("glint.tri.bak")
    }

    pub fn exists(&self) -> bool {
        self.path().exists()
    }

    pub fn save(&self, engine: &TrigramEngine) -> Result<()> {
        fs::create_dir_all(&self.base_dir)?;

        let snapshot = engine.snapshot();
        let payload_bytes = bincode::serialize(&snapshot)?;
        let compressed = lz4_flex::compress_prepend_size(&payload_bytes);
        let flags = 1u32; // lz4

        let checksum = crc32fast::hash(&compressed);
        let header = Header::new(compressed.len() as u64, flags);

        let tmp_path = self.temp_path();
        {
            let file = File::create(&tmp_path)?;
            let mut w = BufWriter::new(file);
            w.write_all(&bincode::serialize(&header)?)?;
            w.write_all(&compressed)?;
            w.write_all(&checksum.to_le_bytes())?;
            w.write_all(MAGIC_FOOTER)?;
            w.flush()?;
        }

        let final_path = self.path();
        let bak = self.backup_path();
        if final_path.exists() {
            let _ = fs::rename(&final_path, &bak);
        }
        fs::rename(&tmp_path, &final_path)?;
        Ok(())
    }

    pub fn load_into(&self, engine: &TrigramEngine) -> Result<()> {
        let path = self.path();
        let file = File::open(&path).map_err(|_e| GlintError::IndexNotFound {
            path: path.clone(),
        })?;
        let mut r = BufReader::new(file);

        // Header
        let mut header_buf = vec![0u8; 32];
        r.read_exact(&mut header_buf)?;
        let header: Header = bincode::deserialize(&header_buf)?;
        header.validate()?;

        // Payload
        let mut payload = vec![0u8; header.payload_len as usize];
        r.read_exact(&mut payload)?;

        // Footer: checksum + magic
        let mut checksum_bytes = [0u8; 4];
        r.read_exact(&mut checksum_bytes)?;
        let expected = u32::from_le_bytes(checksum_bytes);
        let computed = crc32fast::hash(&payload);
        if expected != computed {
            return Err(GlintError::IndexCorrupted {
                reason: "Trigram index checksum mismatch".to_string(),
            });
        }
        let mut footer = [0u8; 4];
        r.read_exact(&mut footer)?;
        if &footer != MAGIC_FOOTER {
            return Err(GlintError::IndexCorrupted {
                reason: "Invalid trigram footer magic".to_string(),
            });
        }

        let bytes = if header.flags & 1 == 1 {
            lz4_flex::decompress_size_prepended(&payload).map_err(|e| GlintError::IndexCorrupted {
                reason: format!("Trigram LZ4 decode failed: {e}"),
            })?
        } else {
            payload
        };

        let snap: Payload = bincode::deserialize(&bytes)?;
        engine.restore(snap);
        Ok(())
    }
}

// ---- Engine snapshot/restore glue ----

impl TrigramEngine {
    pub(crate) fn snapshot(&self) -> Payload {
        Payload {
            next_doc_id: *self.next_doc_id.read(),
            key_to_doc: self.key_to_doc.read().clone(),
            doc_to_record: self.doc_to_record.read().clone(),
            trigram_to_docs: self.trigram_to_docs.read().clone(),
            volume_states: self.volume_states.read().clone(),
        }
    }

    pub(crate) fn restore(&self, snap: Payload) {
        *self.next_doc_id.write() = snap.next_doc_id;
        *self.key_to_doc.write() = snap.key_to_doc;
        *self.doc_to_record.write() = snap.doc_to_record;
        *self.trigram_to_docs.write() = snap.trigram_to_docs;
        *self.volume_states.write() = snap.volume_states;
    }
}
