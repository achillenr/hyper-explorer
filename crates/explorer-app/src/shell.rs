use anyhow::{bail, Result};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{S_FALSE, S_OK};
use windows::Win32::Storage::FileSystem::GetLogicalDrives;
use windows::Win32::System::Com::{CoInitializeEx, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::UI::Shell::{
    ILCreateFromPathW, ILFree, SHFileOperationW, SHOpenFolderAndSelectItems, ShellExecuteW,
    FOF_ALLOWUNDO, FOF_WANTNUKEWARNING, FO_COPY, FO_DELETE, FO_MOVE, SHFILEOPSTRUCTW,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{stripped}"))
    } else if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

fn normalize_shell_path(path: &Path) -> PathBuf {
    let clean = strip_verbatim_prefix(path);
    let s = clean.to_string_lossy();
    // SHFileOperationW rejects trailing backslashes on non-root directories (e.g. `C:\foo\`).
    if s.len() > 3 && s.ends_with('\\') {
        PathBuf::from(s.trim_end_matches('\\'))
    } else {
        clean
    }
}

fn to_wide_null(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

fn to_double_null_list(paths: &[PathBuf]) -> Vec<u16> {
    let mut buf = Vec::new();
    for p in paths {
        let clean = normalize_shell_path(p);
        buf.extend(clean.as_os_str().encode_wide());
        buf.push(0);
    }
    buf.push(0);
    buf
}

/// Validates a single Windows file or folder name to block path traversal (`..`, `/`, `\`),
/// absolute paths, reserved Windows device names, and illegal filename characters.
pub fn validate_new_filename(raw: &str) -> Result<&str> {
    let name = raw.trim();
    if name.is_empty() {
        bail!("Le nom ne peut pas être vide");
    }
    if name == "." || name == ".." {
        bail!("Nom de fichier invalide : {name}");
    }
    if name.ends_with('.') || name.ends_with(' ') {
        bail!("Un nom Windows ne peut pas se terminer par un point ou un espace");
    }
    for ch in name.chars() {
        let is_bidi_control = matches!(
            ch,
            '\u{061C}' | '\u{200E}' | '\u{200F}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
        );
        if ch < '\x20'
            || ch == '\x7F'
            || is_bidi_control
            || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            bail!("Caractère interdit dans le nom de fichier : {ch:?}");
        }
    }

    let stem = name.split('.').next().unwrap_or(name).to_ascii_uppercase();
    let is_reserved = matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if is_reserved {
        bail!("Nom réservé par Windows : {name}");
    }

    Ok(name)
}

pub fn list_drives() -> Vec<String> {
    let mask = unsafe { GetLogicalDrives() };
    let mut drives = Vec::new();
    for i in 0..26u8 {
        if (mask & (1 << i)) != 0 {
            let letter = (b'A' + i) as char;
            drives.push(format!("{letter}:\\"));
        }
    }
    drives
}

pub fn open_item(path: &Path) -> Result<()> {
    let clean = normalize_shell_path(path);
    let verb = to_wide_null(OsStr::new("open"));
    let file = to_wide_null(clean.as_os_str());
    // Pass the item's parent directory as working directory so portable apps/scripts
    // resolve relative assets from their own folder rather than HyperExplorer's CWD.
    let parent_wide = clean.parent().map(|p| to_wide_null(p.as_os_str()));
    let lp_dir = parent_wide
        .as_ref()
        .map_or(PCWSTR::null(), |w| PCWSTR(w.as_ptr()));
    let rc = unsafe {
        ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            PCWSTR::null(),
            lp_dir,
            SW_SHOWNORMAL,
        )
    };
    if (rc.0 as isize) <= 32 {
        bail!(
            "Impossible d'ouvrir {} (code ShellExecuteW: {})",
            clean.display(),
            rc.0 as isize
        );
    }
    Ok(())
}

/// Reveals and selects `path` in Windows Explorer using the native `SHOpenFolderAndSelectItems`
/// Shell API (immune to command-line quoting/argument injection and handles spaces/Unicode cleanly).
pub fn reveal_in_windows_explorer(path: &Path) -> Result<()> {
    let clean = strip_verbatim_prefix(path);
    let wide = to_wide_null(clean.as_os_str());

    unsafe {
        let co_hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let should_uninit = co_hr == S_OK || co_hr == S_FALSE;

        let pidl = ILCreateFromPathW(PCWSTR(wide.as_ptr()));
        struct OwnedPidl(*mut windows::Win32::UI::Shell::Common::ITEMIDLIST);
        impl Drop for OwnedPidl {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe { ILFree(Some(self.0)) };
                }
            }
        }
        let pidl_guard = OwnedPidl(pidl);
        let result = if pidl_guard.0.is_null() {
            Err(anyhow::anyhow!(
                "Impossible de localiser {}",
                clean.display()
            ))
        } else {
            SHOpenFolderAndSelectItems(pidl_guard.0, None, 0)
                .map_err(|e| anyhow::anyhow!("SHOpenFolderAndSelectItems a échoué : {e}"))
        };

        if should_uninit {
            CoUninitialize();
        }
        result
    }
}

/// Moves items to the Recycle Bin. Uses `FOF_WANTNUKEWARNING` so Windows warns before
/// permanently deleting files that cannot fit in or bypass the Recycle Bin.
pub fn delete_to_recycle_bin(paths: &[PathBuf]) -> Result<bool> {
    if paths.is_empty() {
        return Ok(false);
    }
    let from = to_double_null_list(paths);
    let mut op = SHFILEOPSTRUCTW {
        hwnd: Default::default(),
        wFunc: FO_DELETE,
        pFrom: PCWSTR(from.as_ptr()),
        pTo: PCWSTR::null(),
        fFlags: (FOF_ALLOWUNDO.0 | FOF_WANTNUKEWARNING.0) as u16,
        fAnyOperationsAborted: false.into(),
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: PCWSTR::null(),
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 && !op.fAnyOperationsAborted.as_bool() {
        bail!("SHFileOperationW(FO_DELETE) a échoué (code {rc})");
    }
    Ok(op.fAnyOperationsAborted.as_bool())
}

pub fn copy_or_move_items(src: &[PathBuf], dest_dir: &Path, is_move: bool) -> Result<bool> {
    if src.is_empty() {
        return Ok(false);
    }
    let from = to_double_null_list(src);
    let clean_dest = normalize_shell_path(dest_dir);
    let mut to = clean_dest.as_os_str().encode_wide().collect::<Vec<u16>>();
    to.push(0);
    to.push(0);

    let mut op = SHFILEOPSTRUCTW {
        hwnd: Default::default(),
        wFunc: if is_move { FO_MOVE } else { FO_COPY },
        pFrom: PCWSTR(from.as_ptr()),
        pTo: PCWSTR(to.as_ptr()),
        fFlags: FOF_ALLOWUNDO.0 as u16,
        fAnyOperationsAborted: false.into(),
        hNameMappings: std::ptr::null_mut(),
        lpszProgressTitle: PCWSTR::null(),
    };
    let rc = unsafe { SHFileOperationW(&mut op) };
    if rc != 0 && !op.fAnyOperationsAborted.as_bool() {
        bail!("SHFileOperationW a échoué (code {rc})");
    }
    Ok(op.fAnyOperationsAborted.as_bool())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_new_filename_blocks_traversal_and_reserved() {
        assert_eq!(
            validate_new_filename("rapport_2026.pdf").unwrap(),
            "rapport_2026.pdf"
        );
        assert_eq!(validate_new_filename("  notes.txt  ").unwrap(), "notes.txt");

        assert!(validate_new_filename("").is_err());
        assert!(validate_new_filename("   ").is_err());
        assert!(validate_new_filename(".").is_err());
        assert!(validate_new_filename("..").is_err());
        assert!(validate_new_filename("../escape.txt").is_err());
        assert!(validate_new_filename(r"sub\file.txt").is_err());
        assert!(validate_new_filename(r"C:\Windows\evil.exe").is_err());
        assert!(validate_new_filename("CON").is_err());
        assert!(validate_new_filename("nul.txt").is_err());
        assert!(validate_new_filename("bad:name").is_err());
        assert!(validate_new_filename("trailing.").is_err());
        // Unicode Bidi override spoofing (e.g. RLO U+202E) must be rejected.
        assert!(validate_new_filename("facture_\u{202E}gpj.exe").is_err());
        assert!(validate_new_filename("del\x7Fname.txt").is_err());
    }
}
