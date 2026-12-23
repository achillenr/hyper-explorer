use crate::store::{ArenaIndex, EntryInput, FLAG_IS_DIR, FLAG_IS_HIDDEN, FLAG_IS_SYSTEM};
use anyhow::{Context, Result};
use rustc_hash::FxHashMap;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_HANDLE_EOF, ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED,
    ERROR_JOURNAL_NOT_ACTIVE, ERROR_NO_MORE_ITEMS, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::Ioctl::{
    FSCTL_ENUM_USN_DATA, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0,
    READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0, USN_REASON_BASIC_INFO_CHANGE, USN_REASON_CLOSE,
    USN_REASON_DATA_EXTEND, USN_REASON_DATA_OVERWRITE, USN_REASON_DATA_TRUNCATION,
    USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE, USN_REASON_HARD_LINK_CHANGE,
    USN_REASON_RENAME_NEW_NAME, USN_RECORD_V2,
};
use windows::Win32::System::IO::DeviceIoControl;

const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const GENERIC_READ_ACCESS: u32 = 0x8000_0000;
const MFT_REF_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;
const NTFS_RESERVED_MAX_REF: u64 = 16;
const NTFS_EXTEND_REF: u64 = 11;
/// 100ns ticks between 1601-01-01 and 1970-01-01.
const WINDOWS_EPOCH_DIFF_SECS: i64 = 11_644_473_600;
const USN_RECORD_V2_FIXED_HEADER_LEN: usize = 60;
const MAX_USN_PAGES_PER_POLL: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsnEvent {
    CreateOrUpdate {
        file_ref: u64,
        parent_ref: u64,
        name: String,
        flags: u16,
        modified: i64,
        is_hard_link: bool,
    },
    Delete {
        file_ref: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UsnPollOutcome {
    Events {
        next_usn: i64,
        events: Vec<UsnEvent>,
    },
    /// Journal was deleted, wrapped past our cursor, or became inactive; caller must rescan volume.
    JournalInvalidated,
}

fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

/// Converts a Windows FILETIME (100-ns ticks since 1601-01-01 UTC) to Unix epoch seconds.
#[inline]
pub fn filetime_to_unix_secs(filetime: i64) -> i64 {
    if filetime <= 0 {
        return 0;
    }
    let secs = filetime / 10_000_000;
    secs.saturating_sub(WINDOWS_EPOCH_DIFF_SECS).max(0)
}

#[inline]
fn is_ntfs_internal_metafile(file_ref: u64, parent_ref: u64) -> bool {
    file_ref < NTFS_RESERVED_MAX_REF || parent_ref == NTFS_EXTEND_REF
}

/// Returns fixed NTFS drive roots such as `["C:\\", "D:\\"]`.
pub fn enumerate_ntfs_drives() -> Vec<String> {
    let mut drives = Vec::new();
    let mask = unsafe { GetLogicalDrives() };
    for i in 0..26u8 {
        if (mask & (1 << i)) == 0 {
            continue;
        }
        let letter = (b'A' + i) as char;
        let root = format!("{letter}:\\");
        let wide_root = to_wide(&root);
        let drive_type = unsafe { GetDriveTypeW(PCWSTR(wide_root.as_ptr())) };
        if drive_type != DRIVE_FIXED && drive_type != DRIVE_REMOVABLE {
            continue;
        }
        let mut fs_name = [0u16; 32];
        let ok = unsafe {
            GetVolumeInformationW(
                PCWSTR(wide_root.as_ptr()),
                None,
                None,
                None,
                None,
                Some(&mut fs_name),
            )
        };
        if ok.is_ok() {
            let len = fs_name
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(fs_name.len());
            let fs = OsString::from_wide(&fs_name[..len])
                .to_string_lossy()
                .to_string();
            if fs.eq_ignore_ascii_case("NTFS") {
                drives.push(root);
            }
        }
    }
    drives
}

/// RAII wrapper around a Win32 `HANDLE` guaranteeing `CloseHandle` on all exit paths.
struct OwnedHandle(HANDLE);

impl OwnedHandle {
    #[inline]
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn open_volume_handle(drive: &str) -> Result<OwnedHandle> {
    let letter = drive.chars().next().context("Invalid drive string")?;
    if !letter.is_ascii_alphabetic() {
        anyhow::bail!("Invalid drive letter: {drive}");
    }
    let device_path = format!(r"\\.\{letter}:");
    let wide = to_wide(&device_path);
    let handle = unsafe {
        CreateFileW(
            PCWSTR(wide.as_ptr()),
            GENERIC_READ_ACCESS,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            None,
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS,
            None,
        )
    }
    .with_context(|| format!("Failed to open volume {device_path} (Admin required)"))?;

    if handle == INVALID_HANDLE_VALUE {
        anyhow::bail!("INVALID_HANDLE_VALUE opening {device_path}");
    }
    Ok(OwnedHandle(handle))
}

#[inline]
fn map_win_attrs(attrs: u32) -> u16 {
    let mut flags = 0u16;
    if (attrs & FILE_ATTRIBUTE_DIRECTORY.0) != 0 {
        flags |= FLAG_IS_DIR;
    }
    if (attrs & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
        flags |= FLAG_IS_HIDDEN;
    }
    if (attrs & FILE_ATTRIBUTE_SYSTEM.0) != 0 {
        flags |= FLAG_IS_SYSTEM;
    }
    flags
}

/// Decodes little-endian UTF-16 bytes into a reusable `String` buffer with zero per-call heap allocations.
fn decode_utf16le_into(bytes: &[u8], out: &mut String) {
    out.clear();
    let iter = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .copied()
        .map(u16::from_le_bytes);
    for decoded in char::decode_utf16(iter) {
        out.push(decoded.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
}

/// Safely iterates validated `USN_RECORD_V2` entries from a raw `DeviceIoControl` output slice
/// starting at offset 8 (immediately after the leading 8-byte next cursor).
fn for_each_usn_v2_record<F>(buf: &[u8], mut f: F)
where
    F: FnMut(&USN_RECORD_V2, &[u8]),
{
    let total = buf.len();
    let mut offset = 8usize;

    while offset.saturating_add(USN_RECORD_V2_FIXED_HEADER_LEN) <= total {
        // Use read_unaligned to guarantee zero alignment UB regardless of record packing.
        let rec: USN_RECORD_V2 =
            unsafe { std::ptr::read_unaligned(buf.as_ptr().add(offset) as *const USN_RECORD_V2) };
        let rec_len = rec.RecordLength as usize;
        if rec_len < USN_RECORD_V2_FIXED_HEADER_LEN {
            break;
        }
        let Some(rec_end) = offset.checked_add(rec_len) else {
            break;
        };
        if rec_end > total {
            break;
        }

        if rec.MajorVersion == 2 {
            let name_rel = rec.FileNameOffset as usize;
            let name_bytes = rec.FileNameLength as usize;
            if name_rel >= USN_RECORD_V2_FIXED_HEADER_LEN {
                if let Some(name_start) = offset.checked_add(name_rel) {
                    if let Some(name_end) = name_start.checked_add(name_bytes) {
                        if name_end <= rec_end {
                            f(&rec, &buf[name_start..name_end]);
                        }
                    }
                }
            }
        }

        offset = rec_end;
    }
}

/// Reads the entire NTFS Master File Table (MFT) for a volume in seconds with minimal memory overhead.
pub fn scan_volume_mft(drive: &str, index: &mut ArenaIndex) -> Result<()> {
    let handle = open_volume_handle(drive)?;
    scan_volume_mft_inner(handle.raw(), drive, index)
}

fn scan_volume_mft_inner(handle: HANDLE, drive: &str, index: &mut ArenaIndex) -> Result<()> {
    let mut journal_data = USN_JOURNAL_DATA_V0::default();
    let mut bytes_returned = 0u32;

    unsafe {
        DeviceIoControl(
            handle,
            FSCTL_QUERY_USN_JOURNAL,
            None,
            0,
            Some(&mut journal_data as *mut _ as *mut _),
            std::mem::size_of::<USN_JOURNAL_DATA_V0>() as u32,
            Some(&mut bytes_returned),
            None,
        )
    }
    .context("FSCTL_QUERY_USN_JOURNAL failed")?;

    let volume_idx = index.add_volume(drive);
    let mut enum_data = MFT_ENUM_DATA_V0 {
        StartFileReferenceNumber: 0,
        LowUsn: 0,
        HighUsn: journal_data.NextUsn,
    };

    // Pass 1 inserts directly into `index` and tracks only `(record_idx, parent_ref)` (16 B/entry)
    // to eliminate millions of temporary heap-allocated Strings.
    let mut pending_parents: Vec<(u32, u64)> = Vec::with_capacity(250_000);
    // 8-byte aligned 64 KiB buffer for DeviceIoControl.
    let mut aligned_buf = vec![0u64; (64 * 1024) / std::mem::size_of::<u64>()];
    let mut name_scratch = String::with_capacity(260);

    loop {
        bytes_returned = 0;
        let buf_bytes_len = (aligned_buf.len() * std::mem::size_of::<u64>()) as u32;
        let res = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_ENUM_USN_DATA,
                Some(&enum_data as *const _ as *const _),
                std::mem::size_of::<MFT_ENUM_DATA_V0>() as u32,
                Some(aligned_buf.as_mut_ptr() as *mut _),
                buf_bytes_len,
                Some(&mut bytes_returned),
                None,
            )
        };

        if let Err(err) = res {
            let hr = err.code();
            if hr == ERROR_HANDLE_EOF.to_hresult() || hr == ERROR_NO_MORE_ITEMS.to_hresult() {
                break;
            }
            return Err(err.into());
        }

        if bytes_returned <= 8 {
            break;
        }

        let valid_bytes = unsafe {
            std::slice::from_raw_parts(
                aligned_buf.as_ptr() as *const u8,
                (bytes_returned as usize).min(buf_bytes_len as usize),
            )
        };

        let next_start_ref = u64::from_le_bytes(valid_bytes[0..8].try_into().unwrap());

        for_each_usn_v2_record(valid_bytes, |rec, name_utf16| {
            let file_ref = rec.FileReferenceNumber & MFT_REF_MASK;
            let parent_ref = rec.ParentFileReferenceNumber & MFT_REF_MASK;
            if is_ntfs_internal_metafile(file_ref, parent_ref) {
                return;
            }
            decode_utf16le_into(name_utf16, &mut name_scratch);
            if name_scratch.is_empty() {
                return;
            }

            let idx = index.insert_new_link(EntryInput {
                volume_idx,
                file_ref,
                parent_idx: u32::MAX,
                name: &name_scratch,
                flags: map_win_attrs(rec.FileAttributes),
                size: 0,
                modified: filetime_to_unix_secs(rec.TimeStamp),
            });
            pending_parents.push((idx, parent_ref));
        });

        // Guard against buggy drivers that fail to advance StartFileReferenceNumber.
        if enum_data.StartFileReferenceNumber != 0
            && next_start_ref <= enum_data.StartFileReferenceNumber
        {
            break;
        }
        enum_data.StartFileReferenceNumber = next_start_ref;
    }

    // Pass 2: Link parent_idx with a single hash lookup per entry.
    for (idx, parent_ref) in pending_parents {
        if let Some(&parent_idx) = index.ref_to_idx.get(&(volume_idx, parent_ref)) {
            if parent_idx != idx {
                if let Some(rec) = index.records.get_mut(idx as usize) {
                    rec.parent_idx = parent_idx;
                }
            }
        }
    }

    index.upsert_usn_cursor(drive, journal_data.NextUsn, journal_data.UsnJournalID);
    Ok(())
}

/// Polls incremental NTFS USN Journal changes since `next_usn`, draining multiple pages
/// and coalescing redundant events for the same file reference.
pub fn poll_usn_journal(drive: &str, journal_id: u64, next_usn: i64) -> Result<UsnPollOutcome> {
    let handle = open_volume_handle(drive)?;
    poll_usn_inner(handle.raw(), journal_id, next_usn)
}

fn poll_usn_inner(handle: HANDLE, journal_id: u64, next_usn: i64) -> Result<UsnPollOutcome> {
    let mut cursor_usn = next_usn;
    let mut aligned_buf = vec![0u64; (64 * 1024) / std::mem::size_of::<u64>()];
    let mut name_scratch = String::with_capacity(260);
    // Coalesce multiple journal entries for the same `(file_ref, parent_ref)` within this poll
    // batch so distinct hard links created in different directories don't overwrite each other.
    let mut events: Vec<UsnEvent> = Vec::new();
    let mut seen_idx: FxHashMap<(u64, u64), usize> = FxHashMap::default();

    let reason_mask = USN_REASON_FILE_CREATE
        | USN_REASON_FILE_DELETE
        | USN_REASON_RENAME_NEW_NAME
        | USN_REASON_HARD_LINK_CHANGE
        | USN_REASON_DATA_EXTEND
        | USN_REASON_DATA_OVERWRITE
        | USN_REASON_DATA_TRUNCATION
        | USN_REASON_BASIC_INFO_CHANGE
        | USN_REASON_CLOSE;

    for _ in 0..MAX_USN_PAGES_PER_POLL {
        let read_data = READ_USN_JOURNAL_DATA_V0 {
            StartUsn: cursor_usn,
            ReasonMask: reason_mask,
            ReturnOnlyOnClose: 0,
            Timeout: 0,
            BytesToWaitFor: 0,
            UsnJournalID: journal_id,
        };

        let mut bytes_returned = 0u32;
        let buf_bytes_len = (aligned_buf.len() * std::mem::size_of::<u64>()) as u32;

        let res = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_READ_USN_JOURNAL,
                Some(&read_data as *const _ as *const _),
                std::mem::size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
                Some(aligned_buf.as_mut_ptr() as *mut _),
                buf_bytes_len,
                Some(&mut bytes_returned),
                None,
            )
        };

        if let Err(err) = res {
            let hr = err.code();
            if hr == ERROR_JOURNAL_ENTRY_DELETED.to_hresult()
                || hr == ERROR_JOURNAL_NOT_ACTIVE.to_hresult()
                || hr == ERROR_JOURNAL_DELETE_IN_PROGRESS.to_hresult()
            {
                return Ok(UsnPollOutcome::JournalInvalidated);
            }
            return Err(err).context("FSCTL_READ_USN_JOURNAL failed");
        }

        if bytes_returned <= 8 {
            break;
        }

        let valid_bytes = unsafe {
            std::slice::from_raw_parts(
                aligned_buf.as_ptr() as *const u8,
                (bytes_returned as usize).min(buf_bytes_len as usize),
            )
        };

        let new_next_usn = i64::from_le_bytes(valid_bytes[0..8].try_into().unwrap());
        if new_next_usn == cursor_usn {
            break;
        }
        cursor_usn = new_next_usn;

        for_each_usn_v2_record(valid_bytes, |rec, name_utf16| {
            let file_ref = rec.FileReferenceNumber & MFT_REF_MASK;
            let parent_ref = rec.ParentFileReferenceNumber & MFT_REF_MASK;
            if is_ntfs_internal_metafile(file_ref, parent_ref) {
                return;
            }

            let (coalesce_key, ev) = if (rec.Reason & USN_REASON_FILE_DELETE) != 0 {
                ((file_ref, u64::MAX), UsnEvent::Delete { file_ref })
            } else {
                decode_utf16le_into(name_utf16, &mut name_scratch);
                if name_scratch.is_empty() {
                    return;
                }
                (
                    (file_ref, parent_ref),
                    UsnEvent::CreateOrUpdate {
                        file_ref,
                        parent_ref,
                        name: name_scratch.clone(),
                        flags: map_win_attrs(rec.FileAttributes),
                        modified: filetime_to_unix_secs(rec.TimeStamp),
                        is_hard_link: (rec.Reason & USN_REASON_HARD_LINK_CHANGE) != 0,
                    },
                )
            };

            if let Some(&pos) = seen_idx.get(&coalesce_key) {
                events[pos] = ev;
            } else {
                let pos = events.len();
                events.push(ev);
                seen_idx.insert(coalesce_key, pos);
            }
        });
    }

    Ok(UsnPollOutcome::Events {
        next_usn: cursor_usn,
        events,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_filetime_to_unix_secs() {
        // 1970-01-01T00:00:00Z in FILETIME = 11644473600 * 10_000_000
        assert_eq!(filetime_to_unix_secs(116_444_736_000_000_000), 0);
        // 2023-11-14T22:13:20Z = Unix 1_700_000_000
        let ft = (1_700_000_000 + WINDOWS_EPOCH_DIFF_SECS) * 10_000_000;
        assert_eq!(filetime_to_unix_secs(ft), 1_700_000_000);
        assert_eq!(filetime_to_unix_secs(0), 0);
        assert_eq!(filetime_to_unix_secs(-100), 0);
    }

    #[test]
    fn test_for_each_usn_v2_record_handles_malformed_and_valid_buffers() {
        // Build a synthetic buffer with 8-byte next cursor + one valid V2 record + truncated garbage
        let name_u16: Vec<u16> = "résumé.txt".encode_utf16().collect();
        let name_bytes_len = name_u16.len() * 2;
        let rec_len = (USN_RECORD_V2_FIXED_HEADER_LEN + name_bytes_len + 7) & !7;

        let mut buf = vec![0u8; 8 + rec_len + 16];
        buf[0..8].copy_from_slice(&12345u64.to_le_bytes());

        let rec = USN_RECORD_V2 {
            RecordLength: rec_len as u32,
            MajorVersion: 2,
            MinorVersion: 0,
            FileReferenceNumber: 0x0001_0000_0000_0042,
            ParentFileReferenceNumber: 0x0001_0000_0000_0005,
            Usn: 500,
            TimeStamp: (1_700_000_000 + WINDOWS_EPOCH_DIFF_SECS) * 10_000_000,
            Reason: USN_REASON_FILE_CREATE,
            SourceInfo: 0,
            SecurityId: 0,
            FileAttributes: 0,
            FileNameLength: name_bytes_len as u16,
            FileNameOffset: USN_RECORD_V2_FIXED_HEADER_LEN as u16,
            FileName: [0],
        };
        unsafe {
            std::ptr::copy_nonoverlapping(
                &rec as *const USN_RECORD_V2 as *const u8,
                buf.as_mut_ptr().add(8),
                USN_RECORD_V2_FIXED_HEADER_LEN,
            );
        }
        for (i, unit) in name_u16.iter().enumerate() {
            let off = 8 + USN_RECORD_V2_FIXED_HEADER_LEN + i * 2;
            buf[off..off + 2].copy_from_slice(&unit.to_le_bytes());
        }
        // Trailing garbage with invalid RecordLength = 4 (must stop safely without panic/OOB)
        buf[8 + rec_len..8 + rec_len + 4].copy_from_slice(&4u32.to_le_bytes());

        let mut decoded = Vec::new();
        let mut scratch = String::new();
        for_each_usn_v2_record(&buf, |r, name_bytes| {
            decode_utf16le_into(name_bytes, &mut scratch);
            decoded.push((
                r.FileReferenceNumber & MFT_REF_MASK,
                filetime_to_unix_secs(r.TimeStamp),
                scratch.clone(),
            ));
        });

        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].0, 0x42);
        assert_eq!(decoded[0].1, 1_700_000_000);
        assert_eq!(decoded[0].2, "résumé.txt");
    }
}
