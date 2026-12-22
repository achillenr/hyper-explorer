use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, BufWriter};
use std::path::Path;

pub const FLAG_IS_DIR: u16 = 1 << 0;
pub const FLAG_IS_HIDDEN: u16 = 1 << 1;
pub const FLAG_IS_SYSTEM: u16 = 1 << 2;
pub const FLAG_TOMBSTONE: u16 = 1 << 15;

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct FileEntry {
    pub volume_idx: u16,
    pub flags: u16,
    pub parent_idx: u32,
    pub name_offset: u32,
    pub name_len: u16,
    pub ext_hash: u16,
    pub size: u64,
    pub modified: i64,
    pub file_ref: u64,
}

impl FileEntry {
    #[inline]
    pub fn is_dir(&self) -> bool {
        (self.flags & FLAG_IS_DIR) != 0
    }

    #[inline]
    pub fn is_hidden(&self) -> bool {
        (self.flags & FLAG_IS_HIDDEN) != 0
    }

    #[inline]
    pub fn is_tombstone(&self) -> bool {
        (self.flags & FLAG_TOMBSTONE) != 0
    }
}

/// Compact Structure-of-Arrays (SoA) file index designed to hold millions of entries
/// in minimal memory with O(1) parent-path reconstruction on demand.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArenaIndex {
    pub volumes: Vec<String>,
    pub names_arena: Vec<u8>,
    pub records: Vec<FileEntry>,
    pub ref_to_idx: FxHashMap<(u16, u64), u32>,
    pub usn_cursors: Vec<(String, i64, u64)>,
    pub live_count: usize,
}

impl ArenaIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add_volume(&mut self, root: impl Into<String>) -> u16 {
        let root_str = root.into();
        if let Some(pos) = self.volumes.iter().position(|v| v == &root_str) {
            return pos as u16;
        }
        let idx = self.volumes.len() as u16;
        self.volumes.push(root_str);
        idx
    }

    #[inline]
    pub fn compute_ext_hash(name: &str, is_dir: bool) -> u16 {
        if is_dir {
            return 0;
        }
        let Some(dot_pos) = name.rfind('.') else {
            return 0;
        };
        let ext = &name[dot_pos + 1..];
        if ext.is_empty() || ext.len() > 16 {
            return 0;
        }
        let mut h: u16 = 0x811c;
        for b in ext.bytes() {
            let lower = b.to_ascii_lowercase();
            h ^= lower as u16;
            h = h.wrapping_mul(0x0101);
        }
        if h == 0 { 1 } else { h }
    }

    pub fn insert_entry(
        &mut self,
        volume_idx: u16,
        file_ref: u64,
        parent_idx: u32,
        name: &str,
        flags: u16,
        size: u64,
        modified: i64,
    ) -> u32 {
        let name_bytes = name.as_bytes();
        let name_offset = self.names_arena.len() as u32;
        let name_len = name_bytes.len().min(u16::MAX as usize) as u16;
        self.names_arena
            .extend_from_slice(&name_bytes[..name_len as usize]);

        let is_dir = (flags & FLAG_IS_DIR) != 0;
        let ext_hash = Self::compute_ext_hash(name, is_dir);

        if let Some(&existing_idx) = self.ref_to_idx.get(&(volume_idx, file_ref)) {
            let entry = &mut self.records[existing_idx as usize];
            if entry.is_tombstone() {
                self.live_count += 1;
            }
            entry.parent_idx = parent_idx;
            entry.name_offset = name_offset;
            entry.name_len = name_len;
            entry.ext_hash = ext_hash;
            entry.flags = flags & !FLAG_TOMBSTONE;
            entry.size = size;
            entry.modified = modified;
            return existing_idx;
        }

        let idx = self.records.len() as u32;
        self.records.push(FileEntry {
            volume_idx,
            flags: flags & !FLAG_TOMBSTONE,
            parent_idx,
            name_offset,
            name_len,
            ext_hash,
            size,
            modified,
            file_ref,
        });
        self.ref_to_idx.insert((volume_idx, file_ref), idx);
        self.live_count += 1;
        idx
    }

    pub fn remove_by_ref(&mut self, volume_idx: u16, file_ref: u64) -> bool {
        if let Some(&idx) = self.ref_to_idx.get(&(volume_idx, file_ref)) {
            let entry = &mut self.records[idx as usize];
            if !entry.is_tombstone() {
                entry.flags |= FLAG_TOMBSTONE;
                self.live_count = self.live_count.saturating_sub(1);
                return true;
            }
        }
        false
    }

    #[inline]
    pub fn name_of(&self, idx: u32) -> &str {
        let entry = &self.records[idx as usize];
        let start = entry.name_offset as usize;
        let end = start + entry.name_len as usize;
        std::str::from_utf8(&self.names_arena[start..end]).unwrap_or("")
    }

    #[inline]
    pub fn ext_of(&self, idx: u32) -> &str {
        let entry = &self.records[idx as usize];
        if entry.is_dir() {
            return "";
        }
        let name = self.name_of(idx);
        match name.rfind('.') {
            Some(pos) if pos + 1 < name.len() => &name[pos + 1..],
            _ => "",
        }
    }

    /// Reconstructs the full path on demand by walking `parent_idx` links.
    pub fn full_path_of(&self, idx: u32) -> String {
        let mut segments: Vec<&str> = Vec::with_capacity(12);
        let mut cur = idx;
        let mut depth = 0;

        let vol_idx = self.records[idx as usize].volume_idx as usize;
        while cur != u32::MAX && depth < 256 {
            let entry = &self.records[cur as usize];
            let name = self.name_of(cur);
            if !name.is_empty() {
                segments.push(name);
            }
            cur = entry.parent_idx;
            depth += 1;
        }

        let root = self
            .volumes
            .get(vol_idx)
            .map(|s| s.as_str())
            .unwrap_or("C:\\");

        let mut out = String::with_capacity(root.len() + segments.len() * 16);
        out.push_str(root.trim_end_matches('\\'));
        for seg in segments.iter().rev() {
            out.push('\\');
            out.push_str(seg);
        }
        if out.ends_with(':') {
            out.push('\\');
        }
        out
    }

    pub fn parent_path_of(&self, idx: u32) -> String {
        let parent = self.records[idx as usize].parent_idx;
        if parent == u32::MAX {
            let vol_idx = self.records[idx as usize].volume_idx as usize;
            return self
                .volumes
                .get(vol_idx)
                .cloned()
                .unwrap_or_else(|| "C:\\".to_string());
        }
        self.full_path_of(parent)
    }

    pub fn save_snapshot(&self, path: &Path) -> anyhow::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = File::create(path)?;
        let writer = BufWriter::with_capacity(1024 * 1024, file);
        bincode::serialize_into(writer, self)?;
        Ok(())
    }

    pub fn load_snapshot(path: &Path) -> anyhow::Result<Self> {
        let file = File::open(path)?;
        let reader = BufReader::with_capacity(1024 * 1024, file);
        let idx: Self = bincode::deserialize_from(reader)?;
        Ok(idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_arena_insert_path_and_remove() {
        let mut idx = ArenaIndex::new();
        let vol = idx.add_volume("C:\\");
        let dir_idx = idx.insert_entry(vol, 10, u32::MAX, "Users", FLAG_IS_DIR, 0, 1000);
        let sub_idx = idx.insert_entry(vol, 20, dir_idx, "alice", FLAG_IS_DIR, 0, 1000);
        let file_idx = idx.insert_entry(vol, 30, sub_idx, "notes.txt", 0, 4096, 2000);

        assert_eq!(idx.live_count, 3);
        assert_eq!(idx.name_of(file_idx), "notes.txt");
        assert_eq!(idx.ext_of(file_idx), "txt");
        assert_eq!(idx.full_path_of(file_idx), r"C:\Users\alice\notes.txt");
        assert_eq!(idx.parent_path_of(file_idx), r"C:\Users\alice");

        assert!(idx.remove_by_ref(vol, 30));
        assert_eq!(idx.live_count, 2);
        assert!(idx.records[file_idx as usize].is_tombstone());
    }
}
