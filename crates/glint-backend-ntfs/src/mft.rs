//! MFT (Master File Table) enumeration for NTFS.
//!
//! This module provides functionality to enumerate all files on an NTFS volume
//! by reading the MFT directly. This is much faster than recursive directory
//! traversal for initial indexing.
//!
//! ## How It Works
//!
//! The MFT is a special file on NTFS volumes that contains a record for every
//! file and directory. By reading the MFT directly, we can enumerate millions
//! of files in seconds rather than minutes.
//!
//! ## Permissions
//!
//! Reading the MFT requires elevated privileges. The process must be running
//! as Administrator or have the "Perform Volume Maintenance Tasks" privilege.
//!
//! ## Fallback
//!
//! If MFT access is denied, we fall back to using the USN journal's enumeration
//! capabilities or recursive directory traversal.

use crate::error::NtfsError;
use crate::volume::NtfsVolumeInfo;
use crate::winapi_utils::{filetime_to_datetime, open_volume, SafeHandle};
use glint_core::backend::ScanProgress;
use glint_core::types::{FileId, FileRecord, VolumeId};
use std::collections::HashMap;
use std::mem;
use std::sync::Arc;
use tracing::{debug, info, warn};
use windows::Win32::System::Ioctl::{FSCTL_ENUM_USN_DATA, FSCTL_GET_NTFS_VOLUME_DATA};
use windows::Win32::System::IO::DeviceIoControl;

/// USN record header for reading MFT data
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct MftEnumData {
    start_file_reference_number: u64,
    low_usn: i64,
    high_usn: i64,
    min_major_version: u16,
    max_major_version: u16,
}

/// NTFS volume data returned by FSCTL_GET_NTFS_VOLUME_DATA
#[repr(C)]
#[derive(Debug, Clone, Copy)]
struct NtfsVolumeData {
    volume_serial_number: u64,
    number_sectors: u64,
    total_clusters: u64,
    free_clusters: u64,
    total_reserved: u64,
    bytes_per_sector: u32,
    bytes_per_cluster: u32,
    bytes_per_file_record_segment: u32,
    clusters_per_file_record_segment: u32,
    mft_valid_data_length: u64,
    mft_start_lcn: u64,
    mft2_start_lcn: u64,
    mft_zone_start: u64,
    mft_zone_end: u64,
}

/// USN record structure (version 2)
#[repr(C)]
#[derive(Debug)]
struct UsnRecordV2 {
    record_length: u32,
    major_version: u16,
    minor_version: u16,
    file_reference_number: u64,
    parent_file_reference_number: u64,
    usn: i64,
    timestamp: i64,
    reason: u32,
    source_info: u32,
    security_id: u32,
    file_attributes: u32,
    file_name_length: u16,
    file_name_offset: u16,
    // file_name follows (variable length UTF-16)
}

/// USN record structure (version 3) - uses 128-bit file IDs
#[repr(C)]
#[derive(Debug)]
struct UsnRecordV3 {
    record_length: u32,
    major_version: u16,
    minor_version: u16,
    file_reference_number: [u8; 16],        // FILE_ID_128
    parent_file_reference_number: [u8; 16], // FILE_ID_128
    usn: i64,
    timestamp: i64,
    reason: u32,
    source_info: u32,
    security_id: u32,
    file_attributes: u32,
    file_name_length: u16,
    file_name_offset: u16,
    // file_name follows (variable length UTF-16)
}

const FILE_ATTRIBUTE_DIRECTORY: u32 = 0x10;

/// Scan an NTFS volume by reading the MFT.
///
/// Returns all file records found on the volume.
pub fn scan_mft(
    volume_info: &NtfsVolumeInfo,
    volume_id: &VolumeId,
    progress: Option<Arc<dyn ScanProgress>>,
) -> Result<Vec<FileRecord>, NtfsError> {
    let device_path = volume_info.device_path();
    info!(volume = %device_path, "Starting MFT scan");

    let handle = open_volume(&device_path)?;

    // Get NTFS volume data to understand MFT structure
    let _vol_data = get_ntfs_volume_data(&handle)?;

    // Enumerate all files using FSCTL_ENUM_USN_DATA
    let records = enumerate_usn_records(&handle, volume_info, volume_id, progress)?;

    Ok(records)
}

/// Get NTFS volume data.
fn get_ntfs_volume_data(handle: &SafeHandle) -> Result<NtfsVolumeData, NtfsError> {
    let mut vol_data: NtfsVolumeData = unsafe { mem::zeroed() };
    let mut bytes_returned = 0u32;

    let result = unsafe {
        DeviceIoControl(
            handle.as_raw(),
            FSCTL_GET_NTFS_VOLUME_DATA,
            None,
            0,
            Some(&mut vol_data as *mut _ as *mut _),
            mem::size_of::<NtfsVolumeData>() as u32,
            Some(&mut bytes_returned),
            None,
        )
    };

    if result.is_err() {
        return Err(NtfsError::from_win32("FSCTL_GET_NTFS_VOLUME_DATA"));
    }

    debug!(
        mft_size = vol_data.mft_valid_data_length,
        bytes_per_record = vol_data.bytes_per_file_record_segment,
        "Got NTFS volume data"
    );

    Ok(vol_data)
}

/// Enumerate files using FSCTL_ENUM_USN_DATA.
///
/// This is the primary enumeration method. It reads through the MFT
/// using the USN journal infrastructure, which is efficient and works
/// on all NTFS volumes.
fn enumerate_usn_records(
    handle: &SafeHandle,
    volume_info: &NtfsVolumeInfo,
    volume_id: &VolumeId,
    progress: Option<Arc<dyn ScanProgress>>,
) -> Result<Vec<FileRecord>, NtfsError> {
    // Buffer for USN records
    const BUFFER_SIZE: usize = 64 * 1024;
    let mut buffer = vec![0u8; BUFFER_SIZE];

    // Enumeration input data
    let mut enum_data = MftEnumData {
        start_file_reference_number: 0,
        low_usn: 0,
        high_usn: i64::MAX,
        min_major_version: 2,
        max_major_version: 3,
    };

    // Store raw records first, then build paths
    let mut raw_records: Vec<RawFileRecord> = Vec::with_capacity(100_000);

    let mut files_scanned = 0u64;
    let mut dirs_scanned = 0u64;
    let mut last_progress_report = 0u64;

    info!(volume = %volume_info.mount_point, "Enumerating MFT records");

    loop {
        let mut bytes_returned = 0u32;

        let result = unsafe {
            DeviceIoControl(
                handle.as_raw(),
                FSCTL_ENUM_USN_DATA,
                Some(&enum_data as *const _ as *const _),
                mem::size_of::<MftEnumData>() as u32,
                Some(buffer.as_mut_ptr() as *mut _),
                buffer.len() as u32,
                Some(&mut bytes_returned),
                None,
            )
        };

        if result.is_err() {
            // ERROR_HANDLE_EOF (38) means we've reached the end
            let error = unsafe { windows::Win32::Foundation::GetLastError().0 };
            if error == 38 {
                break;
            }
            // Check for access denied
            if error == 5 {
                return Err(NtfsError::AccessDenied {
                    operation: "FSCTL_ENUM_USN_DATA".to_string(),
                });
            }
            return Err(NtfsError::from_win32("FSCTL_ENUM_USN_DATA"));
        }

        if bytes_returned < 8 {
            break;
        }

        // First 8 bytes are the next file reference number
        let next_ref = u64::from_ne_bytes(buffer[0..8].try_into().unwrap());

        // Parse USN records from the buffer
        let mut offset = 8usize;
        while offset + 8 <= bytes_returned as usize {
            // At least need record_length + major_version
            // Peek at the record length and version
            let record_length = u32::from_ne_bytes(buffer[offset..offset + 4].try_into().unwrap());
            let major_version =
                u16::from_ne_bytes(buffer[offset + 4..offset + 6].try_into().unwrap());

            if record_length == 0 || offset + record_length as usize > bytes_returned as usize {
                break;
            }

            // Parse based on version
            let (file_ref, parent_ref, timestamp, file_attrs, name_offset, name_len) =
                if major_version == 2 {
                    if offset + mem::size_of::<UsnRecordV2>() > bytes_returned as usize {
                        break;
                    }
                    let record =
                        unsafe { &*(buffer.as_ptr().wrapping_add(offset) as *const UsnRecordV2) };
                    (
                        record.file_reference_number,
                        record.parent_file_reference_number,
                        record.timestamp,
                        record.file_attributes,
                        record.file_name_offset as usize,
                        record.file_name_length as usize,
                    )
                } else if major_version == 3 {
                    if offset + mem::size_of::<UsnRecordV3>() > bytes_returned as usize {
                        break;
                    }
                    let record =
                        unsafe { &*(buffer.as_ptr().wrapping_add(offset) as *const UsnRecordV3) };
                    // FILE_ID_128: use lower 64 bits for compatibility
                    let file_ref =
                        u64::from_ne_bytes(record.file_reference_number[0..8].try_into().unwrap());
                    let parent_ref = u64::from_ne_bytes(
                        record.parent_file_reference_number[0..8]
                            .try_into()
                            .unwrap(),
                    );
                    (
                        file_ref,
                        parent_ref,
                        record.timestamp,
                        record.file_attributes,
                        record.file_name_offset as usize,
                        record.file_name_length as usize,
                    )
                } else {
                    // Skip unknown versions
                    offset += record_length as usize;
                    continue;
                };

            // Debug: dump raw record info for first few
            if raw_records.len() < 5 {
                debug!(
                    record_length = record_length,
                    major_version = major_version,
                    file_ref = file_ref,
                    parent_ref = parent_ref,
                    name_offset = name_offset,
                    name_len = name_len,
                    file_attrs = file_attrs,
                    "Raw USN record fields"
                );
            }

            if name_len > 0 && offset + name_offset + name_len <= bytes_returned as usize {
                let name_ptr = buffer.as_ptr().wrapping_add(offset + name_offset) as *const u16;
                let name_slice = unsafe { std::slice::from_raw_parts(name_ptr, name_len / 2) };
                let name = String::from_utf16_lossy(name_slice);

                // Extract file ID (lower 48 bits of reference number)
                let file_id = FileId::new(file_ref & 0x0000FFFFFFFFFFFF);
                let parent_id = parent_ref & 0x0000FFFFFFFFFFFF;

                let is_dir = (file_attrs & FILE_ATTRIBUTE_DIRECTORY) != 0;

                // Debug: log first few records to see what we're getting
                if raw_records.len() < 10 {
                    debug!(
                        name = %name,
                        file_id = file_id.as_u64(),
                        parent_id = parent_id,
                        attrs = file_attrs,
                        is_dir = is_dir,
                        "Sample MFT record"
                    );
                }

                raw_records.push(RawFileRecord {
                    file_id,
                    parent_id: if parent_id == 0 {
                        None
                    } else {
                        Some(FileId::new(parent_id))
                    },
                    name,
                    is_dir,
                    timestamp,
                });

                if is_dir {
                    dirs_scanned += 1;
                } else {
                    files_scanned += 1;
                }

                // Report progress periodically
                if let Some(ref p) = progress {
                    let total = files_scanned + dirs_scanned;
                    if total - last_progress_report >= 10000 {
                        p.on_progress(files_scanned, dirs_scanned);
                        last_progress_report = total;
                    }
                }
            }

            offset += record_length as usize;
        }

        // Update starting point for next iteration
        enum_data.start_file_reference_number = next_ref;
    }

    info!(
        files = files_scanned,
        dirs = dirs_scanned,
        "MFT enumeration complete, building paths"
    );

    // Build full paths
    let records = build_paths(raw_records, volume_id, &volume_info.mount_point);

    if let Some(ref p) = progress {
        p.on_complete(files_scanned, dirs_scanned);
    }

    Ok(records)
}

/// Intermediate structure for raw MFT data before path building
struct RawFileRecord {
    file_id: FileId,
    parent_id: Option<FileId>,
    name: String,
    is_dir: bool,
    timestamp: i64,
}

/// Build full paths from raw records.
///
/// This uses the parent-child relationships to construct full paths
/// for all files.
fn build_paths(
    raw_records: Vec<RawFileRecord>,
    volume_id: &VolumeId,
    mount_point: &str,
) -> Vec<FileRecord> {
    let total_raw = raw_records.len();

    // Build a map from file ID to record index
    let mut id_to_index: HashMap<u64, usize> = HashMap::with_capacity(raw_records.len());
    for (i, record) in raw_records.iter().enumerate() {
        id_to_index.insert(record.file_id.as_u64(), i);
    }

    // Count how many have $ prefix or are empty
    let mut dollar_count = 0;
    let mut empty_count = 0;
    for r in &raw_records {
        if r.name.is_empty() {
            empty_count += 1;
        } else if r.name.starts_with('$') {
            dollar_count += 1;
        }
    }
    debug!(
        total = total_raw,
        dollar_prefix = dollar_count,
        empty_names = empty_count,
        "Raw records before filtering"
    );

    // Build paths for all records. Each directory's path is computed once and
    // reused for everything inside it, so this is linear in the number of
    // records rather than records x depth.
    let mut result = Vec::with_capacity(raw_records.len());
    let mount = mount_point.trim_end_matches('\\');
    let root_prefix = format!("{}\\", mount);
    let mut prefixes = DirPrefixes {
        records: &raw_records,
        id_to_index: &id_to_index,
        root: &root_prefix,
        memo: HashMap::new(),
        chain: Vec::new(),
    };

    for raw in &raw_records {
        // Skip system files with empty names or special names
        if raw.name.is_empty() || raw.name.starts_with('$') || raw.name == "." || raw.name == ".." {
            continue;
        }

        let prefix = prefixes.of_parent(raw.parent_id);
        let mut path = String::with_capacity(prefix.len() + raw.name.len());
        path.push_str(prefix);
        path.push_str(&raw.name);

        let record = FileRecord::new(
            raw.file_id,
            raw.parent_id,
            volume_id.clone(),
            raw.name.clone(),
            path,
            raw.is_dir,
        )
        .with_modified(filetime_to_datetime(raw.timestamp));

        result.push(record);
    }

    info!(
        raw_count = total_raw,
        filtered_count = result.len(),
        "Path building complete"
    );

    result
}

/// Maximum directory nesting followed before assuming a parent loop. Windows
/// paths are limited to 32,767 characters, so no real path is deeper.
const MAX_DEPTH: usize = 16_384;

/// Memoized "path of this directory, with trailing separator".
struct DirPrefixes<'a> {
    records: &'a [RawFileRecord],
    id_to_index: &'a HashMap<u64, usize>,
    /// Prefix of entries directly under the volume root, e.g. `C:\`.
    root: &'a str,
    memo: HashMap<usize, String>,
    chain: Vec<usize>,
}

impl DirPrefixes<'_> {
    /// Does this directory contribute a path component? System entries
    /// (`$Extend`, the root's own `.` entry) are walked through but not shown.
    fn visible(name: &str) -> bool {
        !name.is_empty() && !name.starts_with('$') && name != "."
    }

    /// Path prefix for children of the directory with file id `parent`.
    fn of_parent(&mut self, parent: Option<FileId>) -> &str {
        // Walk up until we reach a directory whose prefix is already known
        // (or the root), remembering the directories passed on the way.
        self.chain.clear();
        let mut current = parent;
        let mut known: Option<usize> = None;
        while let Some(id) = current {
            let Some(&idx) = self.id_to_index.get(&id.as_u64()) else { break };
            if self.memo.contains_key(&idx) {
                known = Some(idx);
                break;
            }
            if self.chain.len() >= MAX_DEPTH {
                warn!(dir = %self.records[idx].name, "Path depth exceeded maximum, possible loop");
                break;
            }
            self.chain.push(idx);
            current = self.records[idx].parent_id;
            // The NTFS root directory is its own parent.
            if current == Some(self.records[idx].file_id) {
                break;
            }
        }

        // Fill in prefixes from the top down.
        let mut last = known;
        while let Some(idx) = self.chain.pop() {
            let base = last.map_or(self.root, |k| self.memo[&k].as_str());
            let name = &self.records[idx].name;
            let prefix = if Self::visible(name) {
                let mut p = String::with_capacity(base.len() + name.len() + 1);
                p.push_str(base);
                p.push_str(name);
                p.push('\\');
                p
            } else {
                base.to_string()
            };
            self.memo.insert(idx, prefix);
            last = Some(idx);
        }
        last.map_or(self.root, |k| self.memo[&k].as_str())
    }
}

/// Reference implementation: build a path for a single record by walking up
/// the tree. Kept as the oracle for the memoized version's tests.
#[cfg(test)]
fn build_single_path(
    records: &[RawFileRecord],
    id_to_index: &HashMap<u64, usize>,
    record: &RawFileRecord,
    mount_point: &str,
) -> String {
    let mut path_parts = vec![record.name.clone()];
    let mut current_parent = record.parent_id;
    let mut depth = 0;

    while let Some(parent_id) = current_parent {
        if depth >= 256 {
            break;
        }
        if let Some(&idx) = id_to_index.get(&parent_id.as_u64()) {
            let parent = &records[idx];
            if !parent.name.is_empty() && !parent.name.starts_with('$') && parent.name != "." {
                path_parts.push(parent.name.clone());
            }
            current_parent = parent.parent_id;
        } else {
            break;
        }
        depth += 1;
    }

    path_parts.reverse();
    let mount = mount_point.trim_end_matches('\\');
    format!("{}\\{}", mount, path_parts.join("\\"))
}

/// Looks up the current size of individual files by record number, using
/// `FSCTL_GET_NTFS_FILE_RECORD`. Used to keep sizes current as files change.
pub struct SizeProbe {
    handle: SafeHandle,
    buf: Vec<u8>,
}

impl SizeProbe {
    /// Open a probe for a volume (requires elevation).
    pub fn open(volume_info: &NtfsVolumeInfo) -> Result<Self, NtfsError> {
        let handle = open_volume(&volume_info.device_path())?;
        let data = get_ntfs_volume_data(&handle)?;
        // Output is a 12-byte header followed by the file record.
        let buf = vec![0u8; 16 + data.bytes_per_file_record_segment as usize];
        Ok(SizeProbe { handle, buf })
    }

    /// `(logical size, bytes allocated)` of a file, if it can be determined.
    pub fn get(&mut self, id: FileId) -> Option<(u64, u64)> {
        use windows::Win32::System::Ioctl::FSCTL_GET_NTFS_FILE_RECORD;

        let wanted = id.as_u64() & 0x0000_FFFF_FFFF_FFFF;
        let input = wanted as i64;
        let mut returned = 0u32;
        // SAFETY: valid handle; input and output buffers outlive the call.
        unsafe {
            DeviceIoControl(
                self.handle.as_raw(),
                FSCTL_GET_NTFS_FILE_RECORD,
                Some(&input as *const i64 as *const _),
                mem::size_of::<i64>() as u32,
                Some(self.buf.as_mut_ptr() as *mut _),
                self.buf.len() as u32,
                Some(&mut returned),
                None,
            )
            .ok()?;
        }
        let out = self.buf.get(..returned as usize)?;
        // If the record is not in use, NTFS returns the nearest lower one.
        let got = u64::from_le_bytes(out.get(0..8)?.try_into().ok()?) & 0x0000_FFFF_FFFF_FFFF;
        if got != wanted {
            return None;
        }
        let len = u32::from_le_bytes(out.get(8..12)?.try_into().ok()?) as usize;
        let record = out.get(12..12 + len)?;
        // The filesystem hands the record over with fixups already applied.
        let sizes = crate::mft_raw::record_sizes(record)?;
        Some((sizes.size?, sizes.allocated))
    }
}

/// Read every file's size straight from the MFT (requires elevation).
pub fn scan_sizes(
    volume_info: &NtfsVolumeInfo,
    progress: Option<Arc<dyn ScanProgress>>,
) -> Result<glint_core::types::SizeTable, NtfsError> {
    use crate::mft_raw::{read_sizes, HandleReader, MftGeometry};

    let device_path = volume_info.device_path();
    info!(volume = %device_path, "Reading file sizes from the MFT");
    let start = std::time::Instant::now();

    let handle = open_volume(&device_path)?;
    let data = get_ntfs_volume_data(&handle)?;
    let geo = MftGeometry {
        bytes_per_cluster: data.bytes_per_cluster as u64,
        bytes_per_record: data.bytes_per_file_record_segment as usize,
        mft_start_lcn: data.mft_start_lcn,
        mft_valid_data_length: data.mft_valid_data_length,
    };

    let mut last = 0u64;
    let table = read_sizes(&mut HandleReader { handle: &handle }, &geo, &mut |done, total| {
        if let Some(p) = &progress {
            if done - last >= 100_000 || done == total {
                p.on_progress(done, total);
                last = done;
            }
        }
    })
    .map_err(|e| match e {
        NtfsError::MftRead { reason, .. } => NtfsError::MftRead {
            volume: volume_info.mount_point.clone(),
            reason,
        },
        other => other,
    })?;

    info!(
        volume = %volume_info.mount_point,
        records = table.size.len(),
        sized = table.known(),
        mft_mb = geo.mft_valid_data_length >> 20,
        ms = start.elapsed().as_millis() as u64,
        "MFT size pass complete"
    );
    Ok(table)
}

/// Fallback: scan using recursive directory enumeration.
///
/// This is used when MFT access is denied.
pub fn scan_recursive(
    volume_info: &NtfsVolumeInfo,
    volume_id: &VolumeId,
    progress: Option<Arc<dyn ScanProgress>>,
) -> Result<Vec<FileRecord>, NtfsError> {
    use std::fs;

    info!(
        volume = %volume_info.mount_point,
        "Falling back to recursive directory scan"
    );

    let mut records = Vec::new();
    let mut file_id_counter = 1000u64; // Start after reserved MFT entries
    let mut files_scanned = 0u64;
    let mut dirs_scanned = 0u64;

    let root = &volume_info.mount_point;
    // (directory path, synthetic id of that directory)
    let mut stack: Vec<(String, Option<FileId>)> = vec![(root.to_string(), None)];

    while let Some((dir_path, dir_id)) = stack.pop() {
        let entries = match fs::read_dir(&dir_path) {
            Ok(e) => e,
            Err(e) => {
                debug!(path = %dir_path, error = %e, "Failed to read directory");
                continue;
            }
        };

        for entry in entries.flatten() {
            let path = entry.path();
            let path_str = path.to_string_lossy().to_string();

            let metadata = match entry.metadata() {
                Ok(m) => m,
                Err(_) => continue,
            };

            let is_dir = metadata.is_dir();
            let name = entry.file_name().to_string_lossy().to_string();

            // Skip system files
            if name.starts_with('$') {
                continue;
            }

            let file_id = FileId::new(file_id_counter);
            file_id_counter += 1;

            let mut record = FileRecord::new(
                file_id,
                dir_id,
                volume_id.clone(),
                name,
                path_str,
                is_dir,
            );

            if !is_dir {
                record = record.with_size(metadata.len());
            }

            if let Ok(modified) = metadata.modified() {
                record = record.with_modified(chrono::DateTime::from(modified));
            }

            records.push(record);

            if is_dir {
                dirs_scanned += 1;
                // Don't descend into junctions/symlinks: they alias other
                // directories and can form cycles.
                if !metadata.file_type().is_symlink() {
                    stack.push((path.to_string_lossy().to_string(), Some(file_id)));
                }
            } else {
                files_scanned += 1;
            }

            // Report progress
            if let Some(ref p) = progress {
                if (files_scanned + dirs_scanned) % 10000 == 0 {
                    p.on_progress(files_scanned, dirs_scanned);
                }
            }
        }
    }

    if let Some(ref p) = progress {
        p.on_complete(files_scanned, dirs_scanned);
    }

    info!(
        files = files_scanned,
        dirs = dirs_scanned,
        "Recursive scan complete"
    );

    Ok(records)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(id: u64, parent: u64, name: &str, is_dir: bool) -> RawFileRecord {
        RawFileRecord {
            file_id: FileId::new(id),
            parent_id: (parent != 0).then(|| FileId::new(parent)),
            name: name.to_string(),
            is_dir,
            timestamp: 0,
        }
    }

    #[test]
    fn memoized_paths_match_reference() {
        let mut recs = vec![
            raw(5, 5, ".", true), // NTFS root: its own parent
            raw(11, 5, "$Extend", true),
            raw(12, 11, "$RmMetadata", true),
            raw(13, 12, "Txf", true),
            raw(20, 5, "Users", true),
            raw(21, 20, "me", true),
            raw(22, 21, "notes.txt", false),
            raw(23, 21, "$weird", true),
            raw(24, 23, "inside.txt", false),
            raw(30, 999, "orphan.bin", false), // parent not in the MFT listing
            raw(31, 0, "noparent", false),
            raw(40, 41, "loop_a", true), // parent cycle
            raw(41, 40, "loop_b", true),
            raw(42, 41, "in_loop.txt", false),
        ];
        // A deep chain, listed child-before-parent to exercise the memo order.
        for d in (0..200u64).rev() {
            let parent = if d == 0 { 5 } else { 1000 + d - 1 };
            recs.push(raw(1000 + d, parent, &format!("d{d}"), true));
        }
        recs.push(raw(2000, 1199, "deep.txt", false));

        let id_to_index: HashMap<u64, usize> =
            recs.iter().enumerate().map(|(i, r)| (r.file_id.as_u64(), i)).collect();
        let mut want: HashMap<u64, String> = HashMap::new();
        for r in &recs {
            want.insert(r.file_id.as_u64(), build_single_path(&recs, &id_to_index, r, "C:\\"));
        }

        let built = build_paths(recs, &VolumeId::new("V"), "C:\\");
        assert!(built.len() > 200);
        assert_eq!(built.last().unwrap().path.matches('\\').count(), 201);
        for r in &built {
            let id = r.id.as_u64();
            // Entries inside a parent cycle have no well-defined path;
            // everything else must match exactly.
            if (40..=42).contains(&id) {
                assert!(r.path.starts_with("C:\\") && r.path.ends_with(&r.name), "{}", r.path);
                continue;
            }
            assert_eq!(r.path, want[&id], "file id {id}");
        }
        let by_id: HashMap<u64, &FileRecord> = built.iter().map(|r| (r.id.as_u64(), r)).collect();
        assert_eq!(by_id[&22].path, "C:\\Users\\me\\notes.txt");
        assert_eq!(by_id[&24].path, "C:\\Users\\me\\inside.txt");
        assert_eq!(by_id[&13].path, "C:\\Txf");
        assert_eq!(by_id[&30].path, "C:\\orphan.bin");
        assert_eq!(by_id[&1100].path.matches('\\').count(), 101);
        assert!(!by_id.contains_key(&5) && !by_id.contains_key(&23));
    }

    // Note: These tests require administrative privileges to run successfully

    #[test]
    #[ignore] // Requires admin privileges
    fn test_scan_c_drive() {
        use crate::volume::get_volume_info;

        let vol_info = get_volume_info("C:").unwrap();
        let volume_id = VolumeId::new(format!("{:08X}", vol_info.serial_number));

        let result = scan_mft(&vol_info, &volume_id, None);

        match result {
            Ok(records) => {
                println!("Found {} records", records.len());
                assert!(!records.is_empty());

                // Print some sample records
                for record in records.iter().take(10) {
                    println!(
                        "  {} ({})",
                        record.path,
                        if record.is_dir { "dir" } else { "file" }
                    );
                }
            }
            Err(NtfsError::AccessDenied { .. }) => {
                println!("Test skipped: requires administrator privileges");
            }
            Err(e) => panic!("Unexpected error: {}", e),
        }
    }
}
