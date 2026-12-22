use crate::store::{ArenaIndex, FLAG_IS_DIR, FLAG_IS_HIDDEN, FLAG_IS_SYSTEM};
use anyhow::{Context, Result};
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_HANDLE_EOF, ERROR_NO_MORE_ITEMS, HANDLE, INVALID_HANDLE_VALUE,
};
use windows::Win32::Storage::FileSystem::{
    CreateFileW, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW, FILE_ATTRIBUTE_DIRECTORY,
    FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM, FILE_FLAG_BACKUP_SEMANTICS, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
};
use windows::Win32::System::IO::DeviceIoControl;
use windows::Win32::System::Ioctl::{
    FSCTL_ENUM_USN_DATA, FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0,
    READ_USN_JOURNAL_DATA_V0, USN_JOURNAL_DATA_V0, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE,
    USN_REASON_RENAME_NEW_NAME, USN_RECORD_V2,
};

const DRIVE_FIXED: u32 = 3;
const GENERIC_READ_ACCESS: u32 = 0x8000_0000;

#[derive(Debug, Clone)]
pub enum UsnEvent {
    CreateOrUpdate {
        file_ref: u64,
        parent_ref: u64,
        name: String,
        flags: u16,
    },
    Delete {
        file_ref: u64,
    },
}

fn to_wide(s: &str) -> Vec<u16> {
    std::ffi::OsStr::new(s)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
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
        if drive_type != DRIVE_FIXED {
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
            let len = fs_name.iter().position(|&c| c == 0).unwrap_or(fs_name.len());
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

fn open_volume_handle(drive: &str) -> Result<HANDLE> {
    let letter = drive.chars().next().context("Invalid drive string")?;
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
    Ok(handle)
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

/// Reads the entire NTFS Master File Table (MFT) for a volume in seconds.
pub fn scan_volume_mft(drive: &str, index: &mut ArenaIndex) -> Result<()> {
    let handle = open_volume_handle(drive)?;
    let result = scan_volume_mft_inner(handle, drive, index);
    unsafe {
        let _ = CloseHandle(handle);
    }
    result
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

    struct RawRec {
        file_ref: u64,
        parent_ref: u64,
        flags: u16,
        name: String,
    }

    let mut raw_records: Vec<RawRec> = Vec::with_capacity(250_000);
    let mut buffer = vec![0u8; 64 * 1024];

    loop {
        bytes_returned = 0;
        let res = unsafe {
            DeviceIoControl(
                handle,
                FSCTL_ENUM_USN_DATA,
                Some(&enum_data as *const _ as *const _),
                std::mem::size_of::<MFT_ENUM_DATA_V0>() as u32,
                Some(buffer.as_mut_ptr() as *mut _),
                buffer.len() as u32,
                Some(&mut bytes_returned),
                None,
            )
        };

        if let Err(err) = res {
            let code = unsafe { GetLastError() };
            if code == ERROR_HANDLE_EOF || code == ERROR_NO_MORE_ITEMS {
                break;
            }
            return Err(err.into());
        }

        if bytes_returned <= 8 {
            break;
        }

        // First 8 bytes are the next StartFileReferenceNumber
        let next_start_ref = u64::from_le_bytes(buffer[0..8].try_into().unwrap());
        let mut offset = 8usize;

        while offset + std::mem::size_of::<USN_RECORD_V2>() <= bytes_returned as usize {
            let rec = unsafe { &*(buffer.as_ptr().add(offset) as *const USN_RECORD_V2) };
            if rec.RecordLength == 0 {
                break;
            }
            if rec.MajorVersion == 2 {
                let name_start = offset + rec.FileNameOffset as usize;
                let name_bytes = rec.FileNameLength as usize;
                if name_start + name_bytes <= bytes_returned as usize {
                    let utf16_slice = unsafe {
                        std::slice::from_raw_parts(
                            buffer.as_ptr().add(name_start) as *const u16,
                            name_bytes / 2,
                        )
                    };
                    let name = String::from_utf16_lossy(utf16_slice);
                    raw_records.push(RawRec {
                        file_ref: rec.FileReferenceNumber & 0x0000_FFFF_FFFF_FFFF,
                        parent_ref: rec.ParentFileReferenceNumber & 0x0000_FFFF_FFFF_FFFF,
                        flags: map_win_attrs(rec.FileAttributes),
                        name,
                    });
                }
            }
            offset += rec.RecordLength as usize;
        }

        enum_data.StartFileReferenceNumber = next_start_ref;
    }

    // Pass 1: Insert all entries with temporary u32::MAX parent_idx
    for r in &raw_records {
        index.insert_entry(volume_idx, r.file_ref, u32::MAX, &r.name, r.flags, 0, 0);
    }

    // Pass 2: Link parent_idx via ref_to_idx lookup
    for r in &raw_records {
        if let Some(&idx) = index.ref_to_idx.get(&(volume_idx, r.file_ref)) {
            if let Some(&parent_idx) = index.ref_to_idx.get(&(volume_idx, r.parent_ref)) {
                if parent_idx != idx {
                    index.records[idx as usize].parent_idx = parent_idx;
                }
            }
        }
    }

    index.usn_cursors.push((
        drive.to_string(),
        journal_data.NextUsn,
        journal_data.UsnJournalID,
    ));

    Ok(())
}

/// Polls incremental NTFS USN Journal changes since `next_usn`.
pub fn poll_usn_journal(
    drive: &str,
    journal_id: u64,
    next_usn: i64,
) -> Result<(i64, Vec<UsnEvent>)> {
    let handle = open_volume_handle(drive)?;
    let res = poll_usn_inner(handle, journal_id, next_usn);
    unsafe {
        let _ = CloseHandle(handle);
    }
    res
}

fn poll_usn_inner(handle: HANDLE, journal_id: u64, next_usn: i64) -> Result<(i64, Vec<UsnEvent>)> {
    let read_data = READ_USN_JOURNAL_DATA_V0 {
        StartUsn: next_usn,
        ReasonMask: USN_REASON_FILE_CREATE | USN_REASON_FILE_DELETE | USN_REASON_RENAME_NEW_NAME,
        ReturnOnlyOnClose: 0,
        Timeout: 0,
        BytesToWaitFor: 0,
        UsnJournalID: journal_id,
    };

    let mut buffer = vec![0u8; 64 * 1024];
    let mut bytes_returned = 0u32;

    unsafe {
        DeviceIoControl(
            handle,
            FSCTL_READ_USN_JOURNAL,
            Some(&read_data as *const _ as *const _),
            std::mem::size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
            Some(buffer.as_mut_ptr() as *mut _),
            buffer.len() as u32,
            Some(&mut bytes_returned),
            None,
        )
    }
    .context("FSCTL_READ_USN_JOURNAL failed")?;

    if bytes_returned <= 8 {
        return Ok((next_usn, Vec::new()));
    }

    let new_next_usn = i64::from_le_bytes(buffer[0..8].try_into().unwrap());
    let mut events = Vec::new();
    let mut offset = 8usize;

    while offset + std::mem::size_of::<USN_RECORD_V2>() <= bytes_returned as usize {
        let rec = unsafe { &*(buffer.as_ptr().add(offset) as *const USN_RECORD_V2) };
        if rec.RecordLength == 0 {
            break;
        }
        if rec.MajorVersion == 2 {
            let file_ref = rec.FileReferenceNumber & 0x0000_FFFF_FFFF_FFFF;
            if (rec.Reason & USN_REASON_FILE_DELETE) != 0 {
                events.push(UsnEvent::Delete { file_ref });
            } else {
                let name_start = offset + rec.FileNameOffset as usize;
                let name_bytes = rec.FileNameLength as usize;
                if name_start + name_bytes <= bytes_returned as usize {
                    let utf16_slice = unsafe {
                        std::slice::from_raw_parts(
                            buffer.as_ptr().add(name_start) as *const u16,
                            name_bytes / 2,
                        )
                    };
                    let name = String::from_utf16_lossy(utf16_slice);
                    events.push(UsnEvent::CreateOrUpdate {
                        file_ref,
                        parent_ref: rec.ParentFileReferenceNumber & 0x0000_FFFF_FFFF_FFFF,
                        name,
                        flags: map_win_attrs(rec.FileAttributes),
                    });
                }
            }
        }
        offset += rec.RecordLength as usize;
    }

    Ok((new_next_usn, events))
}
