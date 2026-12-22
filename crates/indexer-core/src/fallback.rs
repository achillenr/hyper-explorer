use crate::store::{ArenaIndex, EntryInput, FLAG_IS_DIR, FLAG_IS_HIDDEN, FLAG_IS_SYSTEM};
use jwalk::WalkDir;
use rustc_hash::FxHashMap;
use std::os::windows::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::UNIX_EPOCH;
use windows::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_HIDDEN, FILE_ATTRIBUTE_SYSTEM};

/// Multi-threaded fallback directory walker for non-NTFS drives or non-elevated launches.
pub fn scan_directories_fallback(roots: &[PathBuf], cancel: &AtomicBool) -> ArenaIndex {
    let mut index = ArenaIndex::with_capacity(64_000);
    let mut synthetic_ref: u64 = 1;

    for root in roots {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let vol_str = root.to_string_lossy().to_string();
        let vol_idx = index.add_volume(&vol_str);
        let mut path_to_idx: FxHashMap<PathBuf, u32> = FxHashMap::default();

        for entry in WalkDir::new(root).skip_hidden(false).follow_links(false) {
            if cancel.load(Ordering::Relaxed) {
                break;
            }
            let Ok(dir_entry) = entry else {
                continue;
            };
            let path = dir_entry.path();
            if path == *root {
                continue;
            }

            let parent_idx = path
                .parent()
                .and_then(|p| path_to_idx.get(p).copied())
                .unwrap_or(u32::MAX);

            let is_dir = dir_entry.file_type().is_dir();
            let mut flags = if is_dir { FLAG_IS_DIR } else { 0 };
            let (size, modified) = match dir_entry.metadata() {
                Ok(meta) => {
                    let attrs = meta.file_attributes();
                    if (attrs & FILE_ATTRIBUTE_HIDDEN.0) != 0 {
                        flags |= FLAG_IS_HIDDEN;
                    }
                    if (attrs & FILE_ATTRIBUTE_SYSTEM.0) != 0 {
                        flags |= FLAG_IS_SYSTEM;
                    }
                    let sz = if is_dir { 0 } else { meta.len() };
                    let mtime = meta
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    (sz, mtime)
                }
                Err(_) => (0, 0),
            };

            let name = dir_entry.file_name().to_string_lossy();
            let idx = index.insert_entry(EntryInput {
                volume_idx: vol_idx,
                file_ref: synthetic_ref,
                parent_idx,
                name: &name,
                flags,
                size,
                modified,
            });
            synthetic_ref += 1;

            if is_dir {
                path_to_idx.insert(path, idx);
            }
        }
    }

    index
}

/// Returns sensible default user directories when running without the NTFS service.
pub fn default_fallback_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let p = Path::new(&profile);
        if p.exists() {
            roots.push(p.to_path_buf());
        }
    }
    if roots.is_empty() {
        roots.push(PathBuf::from("C:\\Users"));
    }
    roots
}
