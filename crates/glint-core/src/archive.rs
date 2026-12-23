//! Zero-copy archived index for fast startup (rkyv + mmap).

use crate::backend::{JournalState, VolumeInfo};
use crate::index::{Index, VolumeIndexState};
use crate::types::FileRecord;
use crate::types::{IndexStats, VolumeId};
use bytecheck::CheckBytes;
use rkyv::{Archive, Deserialize, Serialize};

#[derive(Archive, Serialize, Deserialize, Debug)]
#[archive(check_bytes)]
pub struct ArchivedVolumeState {
    pub id: String,
    pub mount_point: String,
    pub filesystem_type: String,
    pub label: Option<String>,
    pub record_count: u64,
}

#[derive(Archive, Serialize, Deserialize, Debug)]
#[archive(check_bytes)]
pub struct ArchivedStats {
    pub total_files: u64,
    pub total_dirs: u64,
    pub volume_count: u32,
}

#[derive(Archive, Serialize, Deserialize, Debug)]
#[archive(check_bytes)]
pub struct ArchivedIndex {
    // Metadata
    pub stats: ArchivedStats,
    pub volumes: Vec<ArchivedVolumeState>,

    // Hot fields for search
    pub name_offsets: Vec<u32>,
    pub names_blob: Vec<u8>,
    pub path_offsets: Vec<u32>,
    pub paths_blob: Vec<u8>,
    pub is_dir: Vec<u8>, // 0/1
}

impl ArchivedIndex {
    pub fn len(&self) -> usize {
        self.name_offsets.len()
    }
}

pub fn build_archived_bytes(index: &Index) -> Vec<u8> {
    // Flatten FileRecords into contiguous blobs and offsets
    let records = index.all_records();
    let mut names_blob = Vec::with_capacity(64 * 1024 * 1024);
    let mut name_offsets = Vec::with_capacity(records.len());
    let mut paths_blob = Vec::with_capacity(64 * 1024 * 1024);
    let mut path_offsets = Vec::with_capacity(records.len());
    let mut is_dir = Vec::with_capacity(records.len());

    for rec in &records {
        name_offsets.push(names_blob.len() as u32);
        names_blob.extend_from_slice(rec.name_lower.as_bytes());
        names_blob.push(0);
        path_offsets.push(paths_blob.len() as u32);
        paths_blob.extend_from_slice(rec.path.to_lowercase().as_bytes());
        paths_blob.push(0);
        is_dir.push(if rec.is_dir { 1 } else { 0 });
    }

    // Volumes and stats
    let stats = index.stats();
    let vol_states: Vec<ArchivedVolumeState> = index
        .volume_states()
        .into_iter()
        .map(|v| ArchivedVolumeState {
            id: v.info.id.as_str().to_string().into(),
            mount_point: v.info.mount_point.clone().into(),
            filesystem_type: v.info.filesystem_type.clone().into(),
            label: v.info.label.clone().map(Into::into),
            record_count: v.record_count,
        })
        .collect();

    let arch = ArchivedIndex {
        stats: ArchivedStats {
            total_files: stats.total_files,
            total_dirs: stats.total_dirs,
            volume_count: stats.volume_count as u32,
        },
        volumes: vol_states,
        name_offsets,
        names_blob,
        path_offsets,
        paths_blob,
        is_dir,
    };

    rkyv::to_bytes::<_, 8>(&arch)
        .expect("archive serialization")
        .to_vec()
}

pub unsafe fn archived_root<'a>(bytes: &'a [u8]) -> &'a <ArchivedIndex as Archive>::Archived {
    rkyv::archived_root::<ArchivedIndex>(bytes)
}
