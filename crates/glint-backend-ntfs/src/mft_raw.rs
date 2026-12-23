//! Raw `$MFT` reader: file sizes for a whole volume in one sequential pass.
//!
//! `FSCTL_ENUM_USN_DATA` (see `mft.rs`) is a convenient way to list every file
//! on a volume, but USN records carry no size information. Asking the
//! filesystem for each file's size would mean millions of system calls, so —
//! like WizTree — we read the Master File Table itself and pull the sizes out
//! of each file record's `$DATA` attributes.
//!
//! The pass is read-only and needs a volume handle (Administrator).
//!
//! ## On-disk layout (only what we need)
//!
//! - The MFT is a file (`$MFT`, record 0) made of fixed-size FILE records
//!   (normally 1 KiB). Its own `$DATA` attribute lists the extents ("data
//!   runs") where the table lives on the volume.
//! - Each record is protected by an update sequence array ("fixups"): the last
//!   two bytes of every 512-byte block are swapped out and must be restored.
//! - A record holds a list of attributes. The unnamed `$DATA` attribute is the
//!   file's content: resident (stored inline) or non-resident (with allocated
//!   and real sizes in the header).
//! - Files with many attributes spill into extension records, which point back
//!   at their base record.

use crate::error::NtfsError;
use crate::winapi_utils::SafeHandle;
use glint_core::types::SizeTable;

const ATTR_ATTRIBUTE_LIST: u32 = 0x20;
const ATTR_DATA: u32 = 0x80;
const ATTR_END: u32 = 0xFFFF_FFFF;

const RECORD_IN_USE: u16 = 0x0001;
const ATTR_FLAG_COMPRESSED: u16 = 0x0001;
const ATTR_FLAG_SPARSE: u16 = 0x8000;

/// Fixups always protect 512-byte blocks, whatever the physical sector size.
const FIXUP_STRIDE: usize = 512;
const RECORD_NUMBER_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

/// Geometry of the MFT, from `FSCTL_GET_NTFS_VOLUME_DATA`.
#[derive(Debug, Clone, Copy)]
pub struct MftGeometry {
    pub bytes_per_cluster: u64,
    pub bytes_per_record: usize,
    pub mft_start_lcn: u64,
    pub mft_valid_data_length: u64,
}

/// A contiguous piece of a file on the volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Extent {
    /// First virtual cluster (offset within the file).
    pub vcn: u64,
    /// First logical cluster (offset within the volume).
    pub lcn: u64,
    /// Length in clusters.
    pub clusters: u64,
}

fn u16_at(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}

fn u32_at(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

fn u64_at(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

/// Validate a FILE record and undo its update-sequence fixups in place.
///
/// Returns `false` for anything that is not a complete, consistent record
/// (never-used slots, torn writes, garbage).
pub fn apply_fixups(rec: &mut [u8]) -> bool {
    if rec.len() < 48 || &rec[0..4] != b"FILE" {
        return false;
    }
    let (Some(usa_off), Some(usa_count)) = (u16_at(rec, 4), u16_at(rec, 6)) else {
        return false;
    };
    let (usa_off, usa_count) = (usa_off as usize, usa_count as usize);
    // One sequence number plus one saved word per 512-byte block.
    if usa_count < 2 || (usa_count - 1) * FIXUP_STRIDE > rec.len() {
        return false;
    }
    if usa_off + usa_count * 2 > rec.len() {
        return false;
    }
    let usn = [rec[usa_off], rec[usa_off + 1]];
    for i in 1..usa_count {
        let end = i * FIXUP_STRIDE;
        if rec[end - 2..end] != usn {
            return false;
        }
        let saved = [rec[usa_off + i * 2], rec[usa_off + i * 2 + 1]];
        rec[end - 2..end].copy_from_slice(&saved);
    }
    true
}

/// One attribute inside a FILE record.
struct Attr<'a> {
    kind: u32,
    named: bool,
    flags: u16,
    non_resident: bool,
    /// The whole attribute, header included.
    raw: &'a [u8],
}

/// Iterate over the attributes of a (fixed-up) FILE record.
fn attributes(rec: &[u8]) -> impl Iterator<Item = Attr<'_>> {
    let mut off = u16_at(rec, 0x14).map_or(rec.len(), |o| o as usize);
    let used = u32_at(rec, 0x18).map_or(rec.len(), |u| (u as usize).min(rec.len()));
    std::iter::from_fn(move || {
        let kind = u32_at(rec, off)?;
        if kind == ATTR_END {
            return None;
        }
        let len = u32_at(rec, off + 4)? as usize;
        if len < 0x18 || len % 8 != 0 || off + len > used {
            return None;
        }
        let raw = &rec[off..off + len];
        off += len;
        Some(Attr {
            kind,
            named: raw[9] != 0,
            flags: u16_at(raw, 0x0C)?,
            non_resident: raw[8] != 0,
            raw,
        })
    })
}

impl<'a> Attr<'a> {
    /// Resident value bytes.
    fn value(&self) -> Option<&'a [u8]> {
        if self.non_resident {
            return None;
        }
        let len = u32_at(self.raw, 0x10)? as usize;
        let off = u16_at(self.raw, 0x14)? as usize;
        self.raw.get(off..off.checked_add(len)?)
    }

    fn start_vcn(&self) -> Option<u64> {
        if self.non_resident {
            u64_at(self.raw, 0x10)
        } else {
            None
        }
    }

    /// Data runs of a non-resident attribute.
    fn runs(&self) -> Option<&'a [u8]> {
        if !self.non_resident {
            return None;
        }
        self.raw.get(u16_at(self.raw, 0x20)? as usize..)
    }

    /// `(logical size, bytes allocated on disk)`. Only the first piece of a
    /// non-resident attribute (start VCN 0) carries the sizes.
    fn sizes(&self) -> Option<(u64, u64)> {
        if !self.non_resident {
            // Resident data lives inside the MFT record: no clusters of its own.
            return Some((u32_at(self.raw, 0x10)? as u64, 0));
        }
        if self.start_vcn()? != 0 {
            return None;
        }
        let allocated = u64_at(self.raw, 0x28)?;
        let real = u64_at(self.raw, 0x30)?;
        // Compressed and sparse attributes also record what is really allocated.
        let on_disk = if self.flags & (ATTR_FLAG_COMPRESSED | ATTR_FLAG_SPARSE) != 0 {
            u64_at(self.raw, 0x40).filter(|&t| t <= allocated).unwrap_or(allocated)
        } else {
            allocated
        };
        Some((real, on_disk))
    }
}

/// Sizes found in one FILE record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RecordSizes {
    /// Record number of the base record these sizes belong to, if this is an
    /// extension record.
    pub base: Option<u64>,
    /// Logical size of the unnamed data stream, if its header is in this record.
    pub size: Option<u64>,
    /// Bytes allocated to all data streams whose header is in this record.
    pub allocated: u64,
    /// Whether any `$DATA` attribute header was seen.
    pub has_data: bool,
}

/// Extract sizes from a fixed-up FILE record. `None` if the record is unused.
pub fn record_sizes(rec: &[u8]) -> Option<RecordSizes> {
    if u16_at(rec, 0x16)? & RECORD_IN_USE == 0 {
        return None;
    }
    let base = u64_at(rec, 0x20)? & RECORD_NUMBER_MASK;
    let mut out = RecordSizes {
        base: (base != 0).then_some(base),
        ..Default::default()
    };
    for a in attributes(rec) {
        if a.kind != ATTR_DATA {
            continue;
        }
        if let Some((size, allocated)) = a.sizes() {
            out.has_data = true;
            // Named streams (alternate data, WOF-compressed payloads) occupy
            // disk space too, but only the unnamed stream is "the file size".
            out.allocated = out.allocated.saturating_add(allocated);
            if !a.named {
                out.size = Some(size);
            }
        }
    }
    Some(out)
}

/// Decode NTFS data runs into extents, starting at virtual cluster `vcn`.
/// Sparse runs (holes) advance the VCN but produce no extent.
pub fn parse_data_runs(runs: &[u8], mut vcn: u64) -> Option<Vec<Extent>> {
    let mut out = Vec::new();
    let mut lcn: i64 = 0;
    let mut i = 0usize;
    loop {
        let header = *runs.get(i)?;
        if header == 0 {
            return Some(out);
        }
        let len_bytes = (header & 0x0F) as usize;
        let off_bytes = (header >> 4) as usize;
        if len_bytes == 0 || len_bytes > 8 || off_bytes > 8 {
            return None;
        }
        i += 1;
        let mut clusters = 0u64;
        for (k, &b) in runs.get(i..i + len_bytes)?.iter().enumerate() {
            clusters |= (b as u64) << (8 * k);
        }
        i += len_bytes;
        if off_bytes > 0 {
            let bytes = runs.get(i..i + off_bytes)?;
            let mut delta = 0i64;
            for (k, &b) in bytes.iter().enumerate() {
                delta |= (b as i64) << (8 * k);
            }
            // Sign-extend.
            let shift = 64 - 8 * off_bytes as u32;
            delta = (delta << shift) >> shift;
            lcn = lcn.checked_add(delta)?;
            if lcn < 0 {
                return None;
            }
            out.push(Extent { vcn, lcn: lcn as u64, clusters });
        }
        i += off_bytes;
        vcn = vcn.checked_add(clusters)?;
    }
}

/// Entries of an `$ATTRIBUTE_LIST` that describe further pieces of the unnamed
/// `$DATA` attribute: `(start VCN, record number holding that piece)`.
pub fn attribute_list_data_pieces(list: &[u8]) -> Vec<(u64, u64)> {
    let mut out = Vec::new();
    let mut off = 0usize;
    while let (Some(kind), Some(len)) = (u32_at(list, off), u16_at(list, off + 4)) {
        let len = len as usize;
        if len < 0x1A || off + len > list.len() {
            break;
        }
        let name_len = list[off + 6];
        if kind == ATTR_DATA && name_len == 0 {
            if let (Some(vcn), Some(reference)) = (u64_at(list, off + 8), u64_at(list, off + 0x10)) {
                out.push((vcn, reference & RECORD_NUMBER_MASK));
            }
        }
        off += len;
    }
    out.sort_unstable();
    out
}

/// Something that can read raw bytes from a volume at a byte offset.
pub trait VolumeRead {
    /// Fill `buf` from `offset`. Offset and length are multiples of the
    /// cluster size.
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), NtfsError>;
}

fn bad(reason: impl Into<String>) -> NtfsError {
    NtfsError::MftRead {
        volume: String::new(),
        reason: reason.into(),
    }
}

/// Read `len` bytes of the MFT stream starting at byte `offset`, given the
/// extents known so far.
fn read_stream(
    vol: &mut dyn VolumeRead,
    geo: &MftGeometry,
    extents: &[Extent],
    offset: u64,
    len: usize,
) -> Result<Vec<u8>, NtfsError> {
    let bpc = geo.bytes_per_cluster;
    for e in extents {
        let start = e.vcn * bpc;
        let end = start + e.clusters * bpc;
        if offset >= start && offset + len as u64 <= end {
            // Read whole clusters, then slice.
            let within = offset - start;
            let first = within / bpc * bpc;
            let span = ((within - first) as usize + len).div_ceil(bpc as usize) * bpc as usize;
            let mut buf = vec![0u8; span];
            vol.read_at(e.lcn * bpc + first, &mut buf)?;
            let s = (within - first) as usize;
            return Ok(buf[s..s + len].to_vec());
        }
    }
    Err(bad("MFT record lies outside the known MFT extents"))
}

/// Work out where the whole MFT lives on the volume.
pub fn mft_extents(vol: &mut dyn VolumeRead, geo: &MftGeometry) -> Result<Vec<Extent>, NtfsError> {
    let rec_size = geo.bytes_per_record;
    let bpc = geo.bytes_per_cluster;

    // Record 0 ($MFT itself) sits at the start of the table.
    let bootstrap = [Extent {
        vcn: 0,
        lcn: geo.mft_start_lcn,
        clusters: (rec_size as u64).div_ceil(bpc).max(1),
    }];
    let mut rec0 = read_stream(vol, geo, &bootstrap, 0, rec_size)?;
    if !apply_fixups(&mut rec0) {
        return Err(bad("$MFT record 0 is not a valid FILE record"));
    }

    let mut extents = Vec::new();
    let mut list: Option<Vec<u8>> = None;
    for a in attributes(&rec0) {
        if a.kind == ATTR_DATA && !a.named {
            let runs = a.runs().ok_or_else(|| bad("$MFT data is resident"))?;
            let vcn = a.start_vcn().unwrap_or(0);
            extents.extend(parse_data_runs(runs, vcn).ok_or_else(|| bad("bad $MFT data runs"))?);
        } else if a.kind == ATTR_ATTRIBUTE_LIST {
            list = Some(match a.value() {
                Some(v) => v.to_vec(),
                None => {
                    // Non-resident attribute list: read it from the volume.
                    let runs = a.runs().and_then(|r| parse_data_runs(r, 0));
                    let runs = runs.ok_or_else(|| bad("bad $MFT attribute list runs"))?;
                    let real = u64_at(a.raw, 0x30).unwrap_or(0) as usize;
                    let mut data = Vec::new();
                    for e in runs {
                        let mut buf = vec![0u8; (e.clusters * bpc) as usize];
                        vol.read_at(e.lcn * bpc, &mut buf)?;
                        data.extend_from_slice(&buf);
                    }
                    data.truncate(real);
                    data
                }
            });
        }
    }
    if extents.is_empty() {
        return Err(bad("$MFT has no data runs in record 0"));
    }

    // A heavily fragmented MFT continues its run list in extension records.
    // NTFS guarantees each of those lives in a part of the MFT that is already
    // mapped by the pieces before it.
    if let Some(list) = list {
        for (vcn, record) in attribute_list_data_pieces(&list) {
            if record == 0 || extents.iter().any(|e| e.vcn == vcn) {
                continue;
            }
            extents.sort_unstable_by_key(|e| e.vcn);
            let mut rec = read_stream(vol, geo, &extents, record * rec_size as u64, rec_size)?;
            if !apply_fixups(&mut rec) {
                return Err(bad("invalid $MFT extension record"));
            }
            for a in attributes(&rec) {
                if a.kind == ATTR_DATA && !a.named && a.start_vcn() == Some(vcn) {
                    let more = a.runs().and_then(|r| parse_data_runs(r, vcn));
                    extents.extend(more.ok_or_else(|| bad("bad $MFT extension data runs"))?);
                }
            }
        }
    }
    extents.sort_unstable_by_key(|e| e.vcn);
    extents.dedup();
    Ok(extents)
}

/// Read the whole MFT and collect file sizes.
///
/// `progress` is called with `(records done, records total)`.
pub fn read_sizes(
    vol: &mut dyn VolumeRead,
    geo: &MftGeometry,
    progress: &mut dyn FnMut(u64, u64),
) -> Result<SizeTable, NtfsError> {
    let rec_size = geo.bytes_per_record;
    let bpc = geo.bytes_per_cluster;
    if !rec_size.is_power_of_two()
        || !(FIXUP_STRIDE..=64 * 1024).contains(&rec_size)
        || !bpc.is_power_of_two()
        || bpc < FIXUP_STRIDE as u64
    {
        return Err(bad(format!("unsupported MFT geometry: {geo:?}")));
    }

    let extents = mft_extents(vol, geo)?;
    let total_records = geo.mft_valid_data_length / rec_size as u64;
    let mut table = SizeTable::with_len(total_records as usize);

    // Large reads: this is one sequential pass over a few gigabytes.
    let chunk = ((4usize << 20) / bpc as usize).max(1) * bpc as usize;
    let chunk = chunk.next_multiple_of(rec_size);
    let mut buf = vec![0u8; chunk];

    for e in &extents {
        let ext_start = e.vcn * bpc;
        let ext_len = (e.clusters * bpc).min(geo.mft_valid_data_length.saturating_sub(ext_start));
        let mut done = 0u64;
        while done < ext_len {
            let want = ((ext_len - done) as usize).min(chunk);
            // Volume reads must cover whole clusters.
            let span = want.next_multiple_of(bpc as usize);
            vol.read_at(e.lcn * bpc + done, &mut buf[..span])?;

            let first_record = (ext_start + done) / rec_size as u64;
            for (k, rec) in buf[..want].chunks_exact_mut(rec_size).enumerate() {
                if !apply_fixups(rec) {
                    continue;
                }
                let Some(s) = record_sizes(rec) else { continue };
                if !s.has_data {
                    continue;
                }
                let target = s.base.unwrap_or(first_record + k as u64) as usize;
                if target >= table.size.len() {
                    continue;
                }
                if let Some(size) = s.size {
                    table.size[target] = size;
                }
                let a = &mut table.allocated[target];
                *a = if *a == SizeTable::UNKNOWN { s.allocated } else { a.saturating_add(s.allocated) };
            }
            done += want as u64;
            progress((ext_start + done) / rec_size as u64, total_records);
        }
    }
    Ok(table)
}

// ---------------------------------------------------------------------------
// Windows volume access
// ---------------------------------------------------------------------------

/// Reads raw bytes through a volume handle.
pub struct HandleReader<'a> {
    pub handle: &'a SafeHandle,
}

impl VolumeRead for HandleReader<'_> {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), NtfsError> {
        use windows::Win32::Storage::FileSystem::{ReadFile, SetFilePointerEx, FILE_BEGIN};

        let mut filled = 0usize;
        while filled < buf.len() {
            let mut got = 0u32;
            // SAFETY: the handle is valid for the lifetime of `self`, and the
            // buffer/`got` pointers outlive the calls.
            unsafe {
                SetFilePointerEx(self.handle.as_raw(), (offset + filled as u64) as i64, None, FILE_BEGIN)
                    .map_err(|_| NtfsError::from_win32("SetFilePointerEx"))?;
                ReadFile(self.handle.as_raw(), Some(&mut buf[filled..]), Some(&mut got), None)
                    .map_err(|_| NtfsError::from_win32("ReadFile (volume)"))?;
            }
            if got == 0 {
                return Err(bad("unexpected end of volume while reading the MFT"));
            }
            filled += got as usize;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REC: usize = 1024;
    const BPC: u64 = 4096;

    /// Build a FILE record with the given attributes, fixups applied as on disk.
    fn record(flags: u16, base: u64, attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut r = vec![0u8; REC];
        r[0..4].copy_from_slice(b"FILE");
        r[4..6].copy_from_slice(&0x30u16.to_le_bytes()); // USA offset
        r[6..8].copy_from_slice(&3u16.to_le_bytes()); // USN + 2 blocks
        r[0x14..0x16].copy_from_slice(&0x38u16.to_le_bytes());
        r[0x16..0x18].copy_from_slice(&flags.to_le_bytes());
        r[0x20..0x28].copy_from_slice(&base.to_le_bytes());
        let mut off = 0x38;
        for a in attrs {
            r[off..off + a.len()].copy_from_slice(a);
            off += a.len();
        }
        r[off..off + 4].copy_from_slice(&ATTR_END.to_le_bytes());
        off += 8;
        r[0x18..0x1C].copy_from_slice(&(off as u32).to_le_bytes());
        // Protect: stash the real block tails in the USA, stamp the USN.
        let usn = [0xAB, 0xCD];
        r[0x30..0x32].copy_from_slice(&usn);
        for i in 1..3 {
            let end = i * 512;
            let saved = [r[end - 2], r[end - 1]];
            r[0x30 + i * 2..0x32 + i * 2].copy_from_slice(&saved);
            r[end - 2..end].copy_from_slice(&usn);
        }
        r
    }

    fn resident(kind: u32, name_len: u8, value: &[u8]) -> Vec<u8> {
        let len = (0x18 + value.len()).next_multiple_of(8);
        let mut a = vec![0u8; len];
        a[0..4].copy_from_slice(&kind.to_le_bytes());
        a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        a[9] = name_len;
        a[0x10..0x14].copy_from_slice(&(value.len() as u32).to_le_bytes());
        a[0x14..0x16].copy_from_slice(&0x18u16.to_le_bytes());
        a[0x18..0x18 + value.len()].copy_from_slice(value);
        a
    }

    #[allow(clippy::too_many_arguments)]
    fn non_resident(kind: u32, name_len: u8, flags: u16, start_vcn: u64, allocated: u64, real: u64, total: Option<u64>, runs: &[u8]) -> Vec<u8> {
        let hdr = if total.is_some() { 0x48 } else { 0x40 };
        let len = (hdr + runs.len() + 1).next_multiple_of(8);
        let mut a = vec![0u8; len];
        a[0..4].copy_from_slice(&kind.to_le_bytes());
        a[4..8].copy_from_slice(&(len as u32).to_le_bytes());
        a[8] = 1;
        a[9] = name_len;
        a[0x0C..0x0E].copy_from_slice(&flags.to_le_bytes());
        a[0x10..0x18].copy_from_slice(&start_vcn.to_le_bytes());
        a[0x20..0x22].copy_from_slice(&(hdr as u16).to_le_bytes());
        a[0x28..0x30].copy_from_slice(&allocated.to_le_bytes());
        a[0x30..0x38].copy_from_slice(&real.to_le_bytes());
        a[0x38..0x40].copy_from_slice(&real.to_le_bytes());
        if let Some(t) = total {
            a[0x40..0x48].copy_from_slice(&t.to_le_bytes());
        }
        a[hdr..hdr + runs.len()].copy_from_slice(runs);
        a
    }

    #[test]
    fn fixups_restore_block_tails_and_detect_torn_records() {
        let mut marker = vec![0x11u8; 600];
        marker[450..460].copy_from_slice(b"0123456789");
        let on_disk = record(RECORD_IN_USE, 0, &[resident(ATTR_DATA, 0, &marker)]);
        let mut rec = on_disk.clone();
        assert_eq!(&rec[510..512], &[0xAB, 0xCD]);
        assert!(apply_fixups(&mut rec));
        assert_eq!(&rec[510..512], &[0x11, 0x11]);
        assert_eq!(record_sizes(&rec).unwrap().size, Some(600));

        let mut torn = on_disk.clone();
        torn[1022] ^= 0xFF;
        assert!(!apply_fixups(&mut torn));
        assert!(!apply_fixups(&mut vec![0u8; REC]));
        let mut baad = on_disk;
        baad[0..4].copy_from_slice(b"BAAD");
        assert!(!apply_fixups(&mut baad));
    }

    #[test]
    fn sizes_for_each_kind_of_data_attribute() {
        let get = |flags, base, attrs: &[Vec<u8>]| {
            let mut r = record(flags, base, attrs);
            assert!(apply_fixups(&mut r));
            record_sizes(&r)
        };
        // Unused record.
        assert_eq!(get(0, 0, &[resident(ATTR_DATA, 0, b"x")]), None);
        // Small file stored inside the record.
        let s = get(1, 0, &[resident(0x10, 0, &[0; 48]), resident(ATTR_DATA, 0, b"hello")]).unwrap();
        assert_eq!((s.size, s.allocated, s.base), (Some(5), 0, None));
        // Ordinary file.
        let s = get(1, 0, &[non_resident(ATTR_DATA, 0, 0, 0, 8192, 5000, None, &[0x11, 0x02, 0x10])]).unwrap();
        assert_eq!((s.size, s.allocated), (Some(5000), 8192));
        // Sparse/compressed: the "total allocated" field wins.
        let s = get(1, 0, &[non_resident(ATTR_DATA, 0, ATTR_FLAG_SPARSE, 0, 1 << 30, 1 << 30, Some(65536), &[0x01, 0x10])]).unwrap();
        assert_eq!((s.size, s.allocated), (Some(1 << 30), 65536));
        // WOF-compressed system file: sparse unnamed stream + named payload.
        let s = get(1, 0, &[
            non_resident(ATTR_DATA, 0, ATTR_FLAG_SPARSE, 0, 4 << 20, 4 << 20, Some(0), &[0x02, 0x00, 0x04]),
            non_resident(ATTR_DATA, 17, 0, 0, 1 << 20, 1_000_000, None, &[0x11, 0x10, 0x40]),
        ]).unwrap();
        assert_eq!((s.size, s.allocated), (Some(4 << 20), 1 << 20));
        // Directory: no data stream at all.
        let s = get(3, 0, &[resident(0x90, 4, &[0; 32])]).unwrap();
        assert!(!s.has_data && s.size.is_none());
        // Continuation piece of a fragmented file carries no sizes.
        let s = get(1, 77, &[non_resident(ATTR_DATA, 0, 0, 500, 0, 0, None, &[0x11, 0x02, 0x10])]).unwrap();
        assert_eq!((s.base, s.has_data), (Some(77), false));
        // First piece living in an extension record belongs to the base record.
        let s = get(1, (9u64 << 48) | 77, &[non_resident(ATTR_DATA, 0, 0, 0, 4096, 100, None, &[0x11, 0x01, 0x10])]).unwrap();
        assert_eq!((s.base, s.size), (Some(77), Some(100)));
    }

    #[test]
    fn data_runs() {
        // 0x30 clusters at LCN 0x1000, then 0x10 clusters 0x100 *before* that
        // (negative delta), then a 0x20-cluster hole, then 1 cluster further on.
        let runs = [0x21, 0x30, 0x00, 0x10, 0x21, 0x10, 0x00, 0xFF, 0x01, 0x20, 0x31, 0x01, 0x00, 0x00, 0x01, 0x00];
        assert_eq!(
            parse_data_runs(&runs, 0).unwrap(),
            vec![
                Extent { vcn: 0, lcn: 0x1000, clusters: 0x30 },
                Extent { vcn: 0x30, lcn: 0x0F00, clusters: 0x10 },
                Extent { vcn: 0x60, lcn: 0x0F00 + 0x10000, clusters: 1 },
            ]
        );
        assert_eq!(parse_data_runs(&[0x21, 0x30], 0), None); // truncated
        assert_eq!(parse_data_runs(&[0x11, 0x05, 0x80, 0x00], 0), None); // negative LCN
        assert_eq!(parse_data_runs(&[0x00], 5), Some(vec![]));
    }

    /// An in-memory volume.
    struct Disk(Vec<u8>);

    impl VolumeRead for Disk {
        fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), NtfsError> {
            assert_eq!(offset % BPC, 0, "unaligned volume read");
            assert_eq!(buf.len() as u64 % BPC, 0, "partial-cluster volume read");
            let o = offset as usize;
            buf.copy_from_slice(self.0.get(o..o + buf.len()).ok_or_else(|| bad("read past end"))?);
            Ok(())
        }
    }

    fn put(disk: &mut Disk, extents: &[Extent], record_no: u64, rec: &[u8]) {
        let off = record_no * REC as u64;
        let e = extents.iter().find(|e| off >= e.vcn * BPC && off < (e.vcn + e.clusters) * BPC).unwrap();
        let pos = (e.lcn * BPC + off - e.vcn * BPC) as usize;
        disk.0[pos..pos + REC].copy_from_slice(rec);
    }

    #[test]
    fn reads_a_fragmented_mft_end_to_end() {
        // The MFT is 24 records in three pieces (2 clusters = 8 records each).
        // The third piece is only described by an extension record (#9),
        // reachable through record 0's attribute list.
        let extents = [
            Extent { vcn: 0, lcn: 10, clusters: 2 },
            Extent { vcn: 2, lcn: 40, clusters: 2 },
            Extent { vcn: 4, lcn: 20, clusters: 2 },
        ];
        let mut disk = Disk(vec![0u8; 64 * BPC as usize]);

        let mut list = Vec::new();
        for (vcn, rec_no) in [(0u64, 0u64), (4, 9)] {
            let mut e = vec![0u8; 0x20];
            e[0..4].copy_from_slice(&ATTR_DATA.to_le_bytes());
            e[4..6].copy_from_slice(&0x20u16.to_le_bytes());
            e[8..16].copy_from_slice(&vcn.to_le_bytes());
            e[0x10..0x18].copy_from_slice(&((3u64 << 48) | rec_no).to_le_bytes());
            list.extend(e);
        }
        let rec0 = record(1, 0, &[
            resident(ATTR_ATTRIBUTE_LIST, 0, &list),
            // LCN 10 x2, then +30 -> LCN 40 x2.
            non_resident(ATTR_DATA, 0, 0, 0, 24 * 1024, 24 * 1024, None, &[0x11, 0x02, 0x0A, 0x11, 0x02, 0x1E]),
        ]);
        put(&mut disk, &extents, 0, &rec0);
        put(&mut disk, &extents, 9, &record(1, 0, &[non_resident(ATTR_DATA, 0, 0, 4, 0, 0, None, &[0x11, 0x02, 0x14])]));

        put(&mut disk, &extents, 5, &record(3, 0, &[resident(0x90, 4, &[0; 16])])); // a directory
        put(&mut disk, &extents, 6, &record(1, 0, &[resident(ATTR_DATA, 0, b"tiny")]));
        put(&mut disk, &extents, 12, &record(1, 0, &[non_resident(ATTR_DATA, 0, 0, 0, 12288, 9000, None, &[0x11, 0x03, 0x30])]));
        put(&mut disk, &extents, 13, &record(0, 0, &[resident(ATTR_DATA, 0, b"deleted file")]));
        // File 20 (third piece) keeps its data header in extension record 21.
        put(&mut disk, &extents, 20, &record(1, 0, &[resident(0x10, 0, &[0; 48])]));
        put(&mut disk, &extents, 21, &record(1, 20, &[non_resident(ATTR_DATA, 0, 0, 0, 1 << 20, 999_999, None, &[0x11, 0x01, 0x31])]));
        // A torn record must be ignored, not misread.
        let mut torn = record(1, 0, &[resident(ATTR_DATA, 0, b"torn")]);
        torn[511] ^= 1;
        put(&mut disk, &extents, 22, &torn);

        let geo = MftGeometry { bytes_per_cluster: BPC, bytes_per_record: REC, mft_start_lcn: 10, mft_valid_data_length: 24 * 1024 };
        assert_eq!(mft_extents(&mut disk, &geo).unwrap(), extents);

        let mut last = (0, 0);
        let t = read_sizes(&mut disk, &geo, &mut |d, n| last = (d, n)).unwrap();
        assert_eq!(last, (24, 24));
        assert_eq!(t.size.len(), 24);
        let id = glint_core::types::FileId::new;
        assert_eq!(t.get(id(6)), Some((4, 0)));
        assert_eq!(t.get(id(12)), Some((9000, 12288)));
        assert_eq!(t.get(id(20)), Some((999_999, 1 << 20)));
        assert_eq!(t.get(id(0)), Some((24 * 1024, 24 * 1024)));
        for unknown in [5, 13, 21, 22, 23] {
            assert_eq!(t.get(id(unknown)), None, "record {unknown}");
        }
        assert_eq!(t.known(), 4);
    }
}
