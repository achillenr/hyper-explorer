use crate::ipc::{IndexDelta, MetaUpdate};
use anyhow::{bail, Context, Result};
use bincode::Options;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static SNAPSHOT_TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

pub const FLAG_IS_DIR: u16 = 1 << 0;
pub const FLAG_IS_HIDDEN: u16 = 1 << 1;
pub const FLAG_IS_SYSTEM: u16 = 1 << 2;
pub const FLAG_TOMBSTONE: u16 = 1 << 15;

const SNAPSHOT_MAGIC: [u8; 8] = *b"HXIDX\0\0\x04";
const MAX_SNAPSHOT_BYTES: u64 = 1024 * 1024 * 1024; // 1 GiB safety cap
const FNV64_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV64_PRIME: u64 = 0x0000_0100_0000_01b3;

struct Fnv64Writer<W> {
    inner: W,
    hash: u64,
    bytes_written: u64,
}

impl<W: Write> Fnv64Writer<W> {
    fn new(inner: W) -> Self {
        Self {
            inner,
            hash: FNV64_OFFSET,
            bytes_written: 0,
        }
    }
}

impl<W: Write> Write for Fnv64Writer<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        for &b in &buf[..n] {
            self.hash ^= b as u64;
            self.hash = self.hash.wrapping_mul(FNV64_PRIME);
        }
        self.bytes_written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

struct Fnv64Reader<R> {
    inner: R,
    hash: u64,
}

impl<R: Read> Fnv64Reader<R> {
    fn new(inner: R) -> Self {
        Self {
            inner,
            hash: FNV64_OFFSET,
        }
    }
}

impl<R: Read> Read for Fnv64Reader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        for &b in &buf[..n] {
            self.hash ^= b as u64;
            self.hash = self.hash.wrapping_mul(FNV64_PRIME);
        }
        Ok(n)
    }
}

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

// Lock in zero-padding 40-byte layout so millions of entries stay compact in RAM.
const _: () = assert!(std::mem::size_of::<FileEntry>() == 40);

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
    pub fn is_system(&self) -> bool {
        (self.flags & FLAG_IS_SYSTEM) != 0
    }

    #[inline]
    pub fn is_tombstone(&self) -> bool {
        (self.flags & FLAG_TOMBSTONE) != 0
    }
}

/// Input parameters for inserting or updating an entry in [`ArenaIndex`].
#[derive(Debug, Clone, Copy)]
pub struct EntryInput<'a> {
    pub volume_idx: u16,
    pub file_ref: u64,
    pub parent_idx: u32,
    pub name: &'a str,
    pub flags: u16,
    pub size: u64,
    pub modified: i64,
}

/// Compact Structure-of-Arrays (SoA) file index designed to hold millions of entries
/// in minimal memory with O(1) parent-path reconstruction on demand.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ArenaIndex {
    pub volumes: Vec<String>,
    pub names_arena: Vec<u8>,
    pub records: Vec<FileEntry>,
    pub ref_to_idx: FxHashMap<(u16, u64), u32>,
    /// Sparse map storing additional record indices for NTFS files with multiple hard links
    /// sharing the same `(volume_idx, file_ref)`. Zero overhead for single-link files.
    pub hard_links: FxHashMap<(u16, u64), Vec<u32>>,
    pub usn_cursors: Vec<(String, i64, u64)>,
    pub live_count: usize,
}

impl ArenaIndex {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_capacity(entries: usize) -> Self {
        Self {
            volumes: Vec::new(),
            names_arena: Vec::with_capacity(entries.saturating_mul(20)),
            records: Vec::with_capacity(entries),
            ref_to_idx: FxHashMap::with_capacity_and_hasher(entries, Default::default()),
            hard_links: FxHashMap::default(),
            usn_cursors: Vec::new(),
            live_count: 0,
        }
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

    pub fn upsert_usn_cursor(&mut self, drive: &str, next_usn: i64, journal_id: u64) {
        if let Some(entry) = self
            .usn_cursors
            .iter_mut()
            .find(|(d, _, _)| d.eq_ignore_ascii_case(drive))
        {
            entry.1 = next_usn;
            entry.2 = journal_id;
        } else {
            self.usn_cursors
                .push((drive.to_string(), next_usn, journal_id));
        }
    }

    /// Computes a 16-bit folded FNV-1a hash of the ASCII-lowercased file extension.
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
        let mut h: u32 = 0x811c_9dc5;
        for b in ext.bytes() {
            h ^= b.to_ascii_lowercase() as u32;
            h = h.wrapping_mul(0x0100_0193);
        }
        let folded = ((h >> 16) ^ (h & 0xFFFF)) as u16;
        if folded == 0 {
            1
        } else {
            folded
        }
    }

    /// Clips `name` cleanly to at most `u16::MAX` bytes on a valid UTF-8 char boundary.
    #[inline]
    fn clip_name(name: &str) -> &str {
        if name.len() <= u16::MAX as usize {
            return name;
        }
        let mut end = u16::MAX as usize;
        while end > 0 && !name.is_char_boundary(end) {
            end -= 1;
        }
        &name[..end]
    }

    /// Appends a name into `names_arena` without ever triggering compaction (which would
    /// invalidate caller-held record indices such as `existing_idx` or `parent_idx`).
    fn push_name(&mut self, clipped: &str) -> (u32, u16) {
        let needed = clipped.len();
        if self.names_arena.len().saturating_add(needed) > u32::MAX as usize {
            return (0, 0);
        }
        let offset = self.names_arena.len() as u32;
        self.names_arena.extend_from_slice(clipped.as_bytes());
        (offset, needed as u16)
    }

    pub fn insert_entry(&mut self, input: EntryInput<'_>) -> u32 {
        let clipped = Self::clip_name(input.name);
        let is_dir = (input.flags & FLAG_IS_DIR) != 0;
        let ext_hash = Self::compute_ext_hash(clipped, is_dir);
        let clean_flags = input.flags & !FLAG_TOMBSTONE;

        if let Some(&existing_idx) = self.ref_to_idx.get(&(input.volume_idx, input.file_ref)) {
            let same_name = self.name_of(existing_idx) == clipped;
            let (name_offset, name_len) = if same_name {
                let existing = &self.records[existing_idx as usize];
                (existing.name_offset, existing.name_len)
            } else {
                self.push_name(clipped)
            };

            // Prevent self-parenting cycles.
            let safe_parent = if input.parent_idx == existing_idx {
                u32::MAX
            } else {
                input.parent_idx
            };

            let entry = &mut self.records[existing_idx as usize];
            if entry.is_tombstone() {
                self.live_count += 1;
            }
            entry.parent_idx = safe_parent;
            entry.name_offset = name_offset;
            entry.name_len = name_len;
            entry.ext_hash = ext_hash;
            entry.flags = clean_flags;
            // Preserve previously known size/modified if an incremental update doesn't carry them.
            if input.size > 0 || is_dir {
                entry.size = if is_dir { 0 } else { input.size };
            }
            if input.modified > 0 {
                entry.modified = input.modified;
            }
            return existing_idx;
        }

        let (name_offset, name_len) = self.push_name(clipped);
        let idx = self.records.len() as u32;
        let safe_parent = if input.parent_idx == idx {
            u32::MAX
        } else {
            input.parent_idx
        };

        self.records.push(FileEntry {
            volume_idx: input.volume_idx,
            flags: clean_flags,
            parent_idx: safe_parent,
            name_offset,
            name_len,
            ext_hash,
            size: if is_dir { 0 } else { input.size },
            modified: input.modified,
            file_ref: input.file_ref,
        });
        self.ref_to_idx
            .insert((input.volume_idx, input.file_ref), idx);
        self.live_count += 1;
        idx
    }

    /// Inserts a record while preserving NTFS hard links: if a file with the same
    /// `(volume_idx, file_ref)` already exists, appends an additional record in `hard_links`
    /// instead of overwriting the primary link (e.g. `System32` + `WinSxS` hard links).
    /// Directories cannot have hard links on NTFS and always update in place.
    pub fn insert_new_link(&mut self, input: EntryInput<'_>) -> u32 {
        let is_dir = (input.flags & FLAG_IS_DIR) != 0;
        let key = (input.volume_idx, input.file_ref);
        if is_dir || !self.ref_to_idx.contains_key(&key) {
            return self.insert_entry(input);
        }

        let clipped = Self::clip_name(input.name);
        let ext_hash = Self::compute_ext_hash(clipped, false);
        let clean_flags = input.flags & !FLAG_TOMBSTONE;
        let (name_offset, name_len) = self.push_name(clipped);
        let idx = self.records.len() as u32;
        let safe_parent = if input.parent_idx == idx {
            u32::MAX
        } else {
            input.parent_idx
        };

        self.records.push(FileEntry {
            volume_idx: input.volume_idx,
            flags: clean_flags,
            parent_idx: safe_parent,
            name_offset,
            name_len,
            ext_hash,
            size: input.size,
            modified: input.modified,
            file_ref: input.file_ref,
        });
        self.hard_links.entry(key).or_default().push(idx);
        self.live_count += 1;
        idx
    }

    /// Finds an existing record matching `(volume_idx, file_ref, parent_idx, name)` across
    /// both the primary `ref_to_idx` slot and any `hard_links` entries.
    fn find_matching_link(
        &self,
        volume_idx: u16,
        file_ref: u64,
        parent_idx: u32,
        name: &str,
    ) -> Option<u32> {
        let key = (volume_idx, file_ref);
        if let Some(&primary) = self.ref_to_idx.get(&key) {
            if let Some(rec) = self.records.get(primary as usize) {
                if rec.parent_idx == parent_idx && self.name_of(primary) == name {
                    return Some(primary);
                }
            }
        }
        if let Some(extras) = self.hard_links.get(&key) {
            for &idx in extras {
                if let Some(rec) = self.records.get(idx as usize) {
                    if rec.parent_idx == parent_idx && self.name_of(idx) == name {
                        return Some(idx);
                    }
                }
            }
        }
        None
    }

    /// Updates `size` and `modified` on the primary entry and all hard links sharing
    /// `(volume_idx, file_ref)` (in NTFS, all hard links share the same MFT `$DATA` size).
    pub fn update_meta_by_ref(&mut self, volume_idx: u16, file_ref: u64, size: u64, modified: i64) {
        let key = (volume_idx, file_ref);
        if let Some(&primary) = self.ref_to_idx.get(&key) {
            if let Some(rec) = self.records.get_mut(primary as usize) {
                if !rec.is_dir() && !rec.is_tombstone() {
                    rec.size = size;
                    if modified > 0 {
                        rec.modified = modified;
                    }
                }
            }
        }
        if let Some(extras) = self.hard_links.get(&key) {
            for &idx in extras {
                if let Some(rec) = self.records.get_mut(idx as usize) {
                    if !rec.is_dir() && !rec.is_tombstone() {
                        rec.size = size;
                        if modified > 0 {
                            rec.modified = modified;
                        }
                    }
                }
            }
        }
    }

    pub fn apply_meta_batch(&mut self, updates: &[MetaUpdate]) {
        for u in updates {
            self.update_meta_by_ref(u.volume_idx, u.file_ref, u.size, u.modified);
        }
    }

    pub fn remove_by_ref(&mut self, volume_idx: u16, file_ref: u64) -> bool {
        let key = (volume_idx, file_ref);
        let mut removed = false;
        if let Some(&idx) = self.ref_to_idx.get(&key) {
            if let Some(entry) = self.records.get_mut(idx as usize) {
                if !entry.is_tombstone() {
                    entry.flags |= FLAG_TOMBSTONE;
                    self.live_count = self.live_count.saturating_sub(1);
                    removed = true;
                }
            }
        }
        if let Some(extras) = self.hard_links.get(&key) {
            for &idx in extras {
                if let Some(entry) = self.records.get_mut(idx as usize) {
                    if !entry.is_tombstone() {
                        entry.flags |= FLAG_TOMBSTONE;
                        self.live_count = self.live_count.saturating_sub(1);
                        removed = true;
                    }
                }
            }
        }
        removed
    }

    /// Removes only the single hard link matching `(volume_idx, file_ref, parent_idx, name)`
    /// while preserving all other surviving hard links for the same `file_ref`.
    pub fn remove_link(
        &mut self,
        volume_idx: u16,
        file_ref: u64,
        parent_idx: u32,
        name: &str,
    ) -> bool {
        let Some(target_idx) = self.find_matching_link(volume_idx, file_ref, parent_idx, name)
        else {
            return false;
        };
        let Some(entry) = self.records.get_mut(target_idx as usize) else {
            return false;
        };
        if entry.is_tombstone() {
            return false;
        }
        entry.flags |= FLAG_TOMBSTONE;
        self.live_count = self.live_count.saturating_sub(1);

        // If the primary slot was removed, promote a surviving hard link to primary so
        // `ref_to_idx` continues to reference a live record.
        let key = (volume_idx, file_ref);
        if self.ref_to_idx.get(&key).copied() == Some(target_idx) {
            if let Some(extras) = self.hard_links.get_mut(&key) {
                if let Some(pos) = extras.iter().position(|&idx| {
                    self.records
                        .get(idx as usize)
                        .is_some_and(|r| !r.is_tombstone())
                }) {
                    let promoted = extras.swap_remove(pos);
                    self.ref_to_idx.insert(key, promoted);
                }
                if extras.is_empty() {
                    self.hard_links.remove(&key);
                }
            }
        }
        true
    }

    /// Removes all entries belonging to a volume before rescanning it (e.g. after USN journal reset).
    pub fn tombstone_volume(&mut self, volume_idx: u16) {
        for rec in &mut self.records {
            if rec.volume_idx == volume_idx && !rec.is_tombstone() {
                rec.flags |= FLAG_TOMBSTONE;
                self.live_count = self.live_count.saturating_sub(1);
            }
        }
    }

    /// Single source of truth for applying an incremental [`IndexDelta`] in both the NTFS service
    /// and the desktop client.
    pub fn apply_delta(&mut self, delta: &IndexDelta) {
        match delta {
            IndexDelta::Upsert {
                volume,
                file_ref,
                parent_ref,
                name,
                flags,
                size,
                modified,
                is_hard_link,
            } => {
                let vol_idx = self.add_volume(volume.as_str());
                let parent_idx = self
                    .ref_to_idx
                    .get(&(vol_idx, *parent_ref))
                    .copied()
                    .filter(|&p| {
                        self.records
                            .get(p as usize)
                            .is_some_and(|r| !r.is_tombstone())
                    })
                    .unwrap_or(u32::MAX);
                let input = EntryInput {
                    volume_idx: vol_idx,
                    file_ref: *file_ref,
                    parent_idx,
                    name,
                    flags: *flags,
                    size: *size,
                    modified: *modified,
                };
                if (*flags & FLAG_IS_DIR) == 0 {
                    // 1. If an exact link `(parent_idx, name)` already exists (primary or hard link),
                    //    update it in place so editing a 2nd hard link never overwrites the primary link.
                    if let Some(existing_idx) =
                        self.find_matching_link(vol_idx, *file_ref, parent_idx, name)
                    {
                        let entry = &mut self.records[existing_idx as usize];
                        if entry.is_tombstone() {
                            entry.flags &= !FLAG_TOMBSTONE;
                            self.live_count += 1;
                        }
                        entry.flags = *flags & !FLAG_TOMBSTONE;
                        if *size > 0 || *modified > 0 {
                            let new_sz = if *size > 0 { *size } else { entry.size };
                            self.update_meta_by_ref(vol_idx, *file_ref, new_sz, *modified);
                        }
                    } else if *is_hard_link || self.hard_links.contains_key(&(vol_idx, *file_ref)) {
                        self.insert_new_link(input);
                    } else {
                        self.insert_entry(input);
                    }
                } else {
                    self.insert_entry(input);
                }
            }
            IndexDelta::Delete { volume, file_ref } => {
                let vol_idx = self.add_volume(volume.as_str());
                self.remove_by_ref(vol_idx, *file_ref);
            }
            IndexDelta::DeleteLink {
                volume,
                file_ref,
                parent_ref,
                name,
            } => {
                let vol_idx = self.add_volume(volume.as_str());
                let parent_idx = self
                    .ref_to_idx
                    .get(&(vol_idx, *parent_ref))
                    .copied()
                    .unwrap_or(u32::MAX);
                self.remove_link(vol_idx, *file_ref, parent_idx, name);
            }
        }
    }

    /// Applies a batch of deltas in two passes so child entries arriving before their
    /// parent directory in the same USN batch still resolve their `parent_idx` accurately.
    pub fn apply_deltas(&mut self, deltas: &[IndexDelta]) {
        for delta in deltas {
            self.apply_delta(delta);
        }
        // Second pass: re-link any upserted entry whose parent appeared later in the same batch.
        for delta in deltas {
            if let IndexDelta::Upsert {
                volume,
                file_ref,
                parent_ref,
                ..
            } = delta
            {
                let Some(vol_idx) = self
                    .volumes
                    .iter()
                    .position(|v| v == volume)
                    .map(|p| p as u16)
                else {
                    continue;
                };
                let Some(&parent_idx) = self.ref_to_idx.get(&(vol_idx, *parent_ref)) else {
                    continue;
                };
                if !self
                    .records
                    .get(parent_idx as usize)
                    .is_some_and(|r| !r.is_tombstone())
                {
                    continue;
                }
                if let Some(&idx) = self.ref_to_idx.get(&(vol_idx, *file_ref)) {
                    if parent_idx != idx {
                        if let Some(rec) = self.records.get_mut(idx as usize) {
                            if rec.parent_idx == u32::MAX {
                                rec.parent_idx = parent_idx;
                            }
                        }
                    }
                }
                if let Some(extras) = self.hard_links.get(&(vol_idx, *file_ref)) {
                    for &idx in extras {
                        if parent_idx != idx {
                            if let Some(rec) = self.records.get_mut(idx as usize) {
                                if rec.parent_idx == u32::MAX {
                                    rec.parent_idx = parent_idx;
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Returns true when tombstones or dead arena bytes justify running [`ArenaIndex::compact`].
    pub fn needs_compaction(&self) -> bool {
        let total = self.records.len();
        if total < 4_096 {
            return false;
        }
        let tombstones = total.saturating_sub(self.live_count);
        if tombstones * 4 >= total {
            return true;
        }
        let live_name_bytes: usize = self
            .records
            .iter()
            .filter(|r| !r.is_tombstone())
            .map(|r| r.name_len as usize)
            .sum();
        self.names_arena.len()
            > live_name_bytes
                .saturating_mul(2)
                .saturating_add(8 * 1024 * 1024)
    }

    /// Reclaims tombstoned records and orphaned strings in `names_arena`, remapping `parent_idx`
    /// and `ref_to_idx` in place.
    pub fn compact(&mut self) {
        let old_len = self.records.len();
        let mut old_to_new = vec![u32::MAX; old_len];
        let mut new_records = Vec::with_capacity(self.live_count);
        let mut new_arena = Vec::with_capacity(self.live_count.saturating_mul(20));

        for (old_i, rec) in self.records.iter().enumerate() {
            if rec.is_tombstone() {
                continue;
            }
            let new_i = new_records.len() as u32;
            old_to_new[old_i] = new_i;

            let name = self.name_of(old_i as u32);
            let name_offset = new_arena.len() as u32;
            let name_len = name.len().min(u16::MAX as usize) as u16;
            new_arena.extend_from_slice(&name.as_bytes()[..name_len as usize]);

            let mut updated = *rec;
            updated.name_offset = name_offset;
            updated.name_len = name_len;
            new_records.push(updated);
        }

        let mut new_ref_to_idx =
            FxHashMap::with_capacity_and_hasher(new_records.len(), Default::default());
        let mut new_hard_links: FxHashMap<(u16, u64), Vec<u32>> = FxHashMap::default();

        for (new_i, rec) in new_records.iter_mut().enumerate() {
            if rec.parent_idx != u32::MAX {
                let mapped = old_to_new
                    .get(rec.parent_idx as usize)
                    .copied()
                    .unwrap_or(u32::MAX);
                rec.parent_idx = if mapped == new_i as u32 {
                    u32::MAX
                } else {
                    mapped
                };
            }
            let key = (rec.volume_idx, rec.file_ref);
            if let std::collections::hash_map::Entry::Vacant(e) = new_ref_to_idx.entry(key) {
                e.insert(new_i as u32);
            } else {
                new_hard_links.entry(key).or_default().push(new_i as u32);
            }
        }

        new_records.shrink_to_fit();
        new_arena.shrink_to_fit();
        new_ref_to_idx.shrink_to_fit();
        new_hard_links.shrink_to_fit();

        self.live_count = new_records.len();
        self.records = new_records;
        self.names_arena = new_arena;
        self.ref_to_idx = new_ref_to_idx;
        self.hard_links = new_hard_links;
    }

    /// Validates all internal invariants so untrusted or corrupted snapshots/IPC payloads
    /// can never cause out-of-bounds panics during lookup or search.
    pub fn validate(&self) -> Result<()> {
        let mut computed_live = 0usize;
        let rec_len = self.records.len();
        let arena_len = self.names_arena.len();
        let vol_len = self.volumes.len();

        for (i, rec) in self.records.iter().enumerate() {
            if !rec.is_tombstone() {
                computed_live += 1;
            }
            if (rec.volume_idx as usize) >= vol_len {
                bail!(
                    "Record {i} has out-of-bounds volume_idx {} (volumes: {vol_len})",
                    rec.volume_idx
                );
            }
            let start = rec.name_offset as usize;
            let end = start
                .checked_add(rec.name_len as usize)
                .context("Record name range overflow")?;
            if end > arena_len {
                bail!("Record {i} name slice [{start}..{end}] exceeds names_arena len {arena_len}");
            }
            if std::str::from_utf8(&self.names_arena[start..end]).is_err() {
                bail!("Record {i} name slice [{start}..{end}] is not valid UTF-8");
            }
            if rec.parent_idx != u32::MAX && (rec.parent_idx as usize) >= rec_len {
                bail!(
                    "Record {i} has out-of-bounds parent_idx {} (records: {rec_len})",
                    rec.parent_idx
                );
            }
        }

        if computed_live != self.live_count {
            bail!(
                "Index live_count mismatch: stored {}, counted {computed_live}",
                self.live_count
            );
        }

        for (&(vol, _), &idx) in &self.ref_to_idx {
            if (idx as usize) >= rec_len {
                bail!("ref_to_idx points to out-of-bounds record {idx}");
            }
            if (vol as usize) >= vol_len {
                bail!("ref_to_idx references out-of-bounds volume {vol}");
            }
        }

        for (&(vol, _), indices) in &self.hard_links {
            if (vol as usize) >= vol_len {
                bail!("hard_links references out-of-bounds volume {vol}");
            }
            for &idx in indices {
                if (idx as usize) >= rec_len {
                    bail!("hard_links points to out-of-bounds record {idx}");
                }
            }
        }

        Ok(())
    }

    #[inline]
    pub fn name_of(&self, idx: u32) -> &str {
        let Some(entry) = self.records.get(idx as usize) else {
            return "";
        };
        let start = entry.name_offset as usize;
        let Some(end) = start.checked_add(entry.name_len as usize) else {
            return "";
        };
        let Some(bytes) = self.names_arena.get(start..end) else {
            return "";
        };
        std::str::from_utf8(bytes).unwrap_or("")
    }

    #[inline]
    pub fn ext_of(&self, idx: u32) -> &str {
        let Some(entry) = self.records.get(idx as usize) else {
            return "";
        };
        if entry.is_dir() {
            return "";
        }
        let name = self.name_of(idx);
        match name.rfind('.') {
            Some(pos) if pos + 1 < name.len() => &name[pos + 1..],
            _ => "",
        }
    }

    /// Reconstructs the full path on demand by walking `parent_idx` links (cycle-safe).
    pub fn full_path_of(&self, idx: u32) -> String {
        let Some(first) = self.records.get(idx as usize) else {
            return String::new();
        };
        let vol_idx = first.volume_idx as usize;

        let mut segments: Vec<&str> = Vec::with_capacity(12);
        let mut visited: Vec<u32> = Vec::with_capacity(12);
        let mut cur = idx;

        while cur != u32::MAX && visited.len() < 256 {
            if visited.contains(&cur) {
                break;
            }
            let Some(entry) = self.records.get(cur as usize) else {
                break;
            };
            visited.push(cur);
            let name = self.name_of(cur);
            if !name.is_empty() {
                segments.push(name);
            }
            cur = entry.parent_idx;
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
        let Some(entry) = self.records.get(idx as usize) else {
            return String::new();
        };
        let parent = entry.parent_idx;
        if parent == u32::MAX || parent == idx {
            let vol_idx = entry.volume_idx as usize;
            return self
                .volumes
                .get(vol_idx)
                .cloned()
                .unwrap_or_else(|| "C:\\".to_string());
        }
        self.full_path_of(parent)
    }

    /// Atomically persists a versioned snapshot to `path` via a temporary sibling file.
    pub fn save_snapshot(&self, path: &Path) -> Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let seq = SNAPSHOT_TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_name = format!(
            "{}.{}.{}.tmp",
            path.file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("index.bin"),
            std::process::id(),
            seq
        );
        let tmp_path = path.with_file_name(tmp_name);

        let write_result = (|| -> Result<()> {
            let file = File::create(&tmp_path)?;
            let mut writer = BufWriter::with_capacity(1024 * 1024, file);
            writer.write_all(&SNAPSHOT_MAGIC)?;
            let mut hasher = Fnv64Writer::new(&mut writer);
            bincode::DefaultOptions::new()
                .with_limit(MAX_SNAPSHOT_BYTES)
                .serialize_into(&mut hasher, self)?;
            let checksum = hasher.hash;
            let payload_len = hasher.bytes_written;
            writer.write_all(&payload_len.to_le_bytes())?;
            writer.write_all(&checksum.to_le_bytes())?;
            writer.flush()?;
            Ok(())
        })();

        if let Err(err) = write_result {
            let _ = std::fs::remove_file(&tmp_path);
            return Err(err);
        }

        std::fs::rename(&tmp_path, path)?;
        Ok(())
    }

    /// Loads, verifies the FNV-64 integrity checksum, bounds-checks, and validates
    /// a versioned snapshot from disk.
    pub fn load_snapshot(path: &Path) -> Result<Self> {
        let file = File::open(path)?;
        let file_len = file.metadata()?.len();
        const OVERHEAD: u64 = 8 + 8 + 8; // magic + trailer payload_len + trailer checksum
        if !(OVERHEAD..=MAX_SNAPSHOT_BYTES + OVERHEAD).contains(&file_len) {
            bail!("Snapshot size {file_len} is outside valid bounds");
        }

        let mut reader = BufReader::with_capacity(1024 * 1024, file);
        let mut magic = [0u8; 8];
        reader.read_exact(&mut magic)?;
        if magic != SNAPSHOT_MAGIC {
            bail!("Unsupported or legacy snapshot header");
        }

        let expected_payload_len = file_len - OVERHEAD;
        let mut hashing_reader = Fnv64Reader::new((&mut reader).take(expected_payload_len));
        let idx: Self = bincode::DefaultOptions::new()
            .with_limit(MAX_SNAPSHOT_BYTES)
            .deserialize_from(&mut hashing_reader)?;
        // Drain any remaining bytes up to the trailer so the hash covers the full payload.
        let mut drain_buf = [0u8; 1024];
        while hashing_reader.read(&mut drain_buf)? > 0 {}
        let computed_hash = hashing_reader.hash;

        let mut trailer = [0u8; 16];
        reader.read_exact(&mut trailer)?;
        let stored_len = u64::from_le_bytes(trailer[0..8].try_into().unwrap());
        let stored_hash = u64::from_le_bytes(trailer[8..16].try_into().unwrap());

        if stored_len != expected_payload_len || stored_hash != computed_hash {
            bail!(
                "Snapshot integrity check failed (expected hash {stored_hash:#x}, got {computed_hash:#x})"
            );
        }

        idx.validate().context("Corrupted index snapshot")?;
        Ok(idx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn test_arena_insert_path_and_remove() {
        let mut idx = ArenaIndex::new();
        let vol = idx.add_volume("C:\\");
        let dir_idx = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 10,
            parent_idx: u32::MAX,
            name: "Users",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 1000,
        });
        let sub_idx = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 20,
            parent_idx: dir_idx,
            name: "alice",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 1000,
        });
        let file_idx = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 30,
            parent_idx: sub_idx,
            name: "notes.txt",
            flags: 0,
            size: 4096,
            modified: 2000,
        });

        assert_eq!(idx.live_count, 3);
        assert_eq!(idx.name_of(file_idx), "notes.txt");
        assert_eq!(idx.ext_of(file_idx), "txt");
        assert_eq!(idx.full_path_of(file_idx), r"C:\Users\alice\notes.txt");
        assert_eq!(idx.parent_path_of(file_idx), r"C:\Users\alice");

        // Re-inserting with identical name reuses arena bytes (no memory leak)
        let arena_before = idx.names_arena.len();
        idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 30,
            parent_idx: sub_idx,
            name: "notes.txt",
            flags: 0,
            size: 8192,
            modified: 3000,
        });
        assert_eq!(idx.names_arena.len(), arena_before);
        assert_eq!(idx.records[file_idx as usize].size, 8192);

        assert!(idx.remove_by_ref(vol, 30));
        assert_eq!(idx.live_count, 2);
        assert!(idx.records[file_idx as usize].is_tombstone());
        assert!(idx.validate().is_ok());
    }

    #[test]
    fn test_compact_reclaims_tombstones_and_remaps_parents() {
        let mut idx = ArenaIndex::new();
        let vol = idx.add_volume("C:\\");
        let dead = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 1,
            parent_idx: u32::MAX,
            name: "temporary_deleted_dir",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 100,
        });
        let root = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 2,
            parent_idx: u32::MAX,
            name: "src",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 100,
        });
        idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 3,
            parent_idx: root,
            name: "lib.rs",
            flags: 0,
            size: 500,
            modified: 200,
        });

        assert!(idx.remove_by_ref(vol, 1));
        assert_eq!(dead, 0);
        idx.compact();

        assert_eq!(idx.records.len(), 2);
        assert_eq!(idx.live_count, 2);
        assert!(idx.validate().is_ok());
        let lib_idx = *idx.ref_to_idx.get(&(vol, 3)).unwrap();
        assert_eq!(idx.full_path_of(lib_idx), r"C:\src\lib.rs");
        assert!(!idx.names_arena.windows(9).any(|w| w == b"temporary"));
    }

    #[test]
    fn test_validate_catches_corrupted_offsets_and_cycle_safe_paths() {
        let mut idx = ArenaIndex::new();
        let vol = idx.add_volume("C:\\");
        let a = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 1,
            parent_idx: u32::MAX,
            name: "a",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 0,
        });
        let b = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 2,
            parent_idx: a,
            name: "b",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 0,
        });
        // Introduce an artificial parent cycle and verify full_path_of terminates safely.
        idx.records[a as usize].parent_idx = b;
        let p = idx.full_path_of(b);
        assert!(!p.is_empty());

        // Corrupt name_offset out of bounds and ensure validate() catches it.
        idx.records[b as usize].name_offset = 999_999;
        assert!(idx.validate().is_err());
        assert_eq!(idx.name_of(b), "");
    }

    #[test]
    fn test_snapshot_atomic_roundtrip_and_reject_corrupt() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "hyper_explorer_snap_test_{}_{nanos}",
            std::process::id()
        ));
        let path = dir.join("index.bin");

        let mut idx = ArenaIndex::new();
        let vol = idx.add_volume("C:\\");
        idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 42,
            parent_idx: u32::MAX,
            name: "report.pdf",
            flags: 0,
            size: 1024,
            modified: 1_700_000_000,
        });

        idx.save_snapshot(&path).unwrap();
        // Save a second time to verify atomic overwrite works on Windows.
        idx.save_snapshot(&path).unwrap();

        let loaded = ArenaIndex::load_snapshot(&path).unwrap();
        assert_eq!(loaded.live_count, 1);
        assert_eq!(loaded.full_path_of(0), r"C:\report.pdf");

        // Flip a single bit in the payload and verify FNV-64 checksum catches silent corruption.
        let mut bytes = std::fs::read(&path).unwrap();
        let mid = bytes.len() / 2;
        bytes[mid] ^= 0x01;
        std::fs::write(&path, &bytes).unwrap();
        assert!(ArenaIndex::load_snapshot(&path).is_err());

        // Corrupt header must be rejected cleanly.
        std::fs::write(&path, b"BAD_MAGIC_BYTES").unwrap();
        assert!(ArenaIndex::load_snapshot(&path).is_err());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_remove_single_hard_link_preserves_other_links() {
        let mut idx = ArenaIndex::new();
        let vol = idx.add_volume("C:\\");
        let dir_a = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 10,
            parent_idx: u32::MAX,
            name: "DirA",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 100,
        });
        let dir_b = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 11,
            parent_idx: u32::MAX,
            name: "DirB",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 100,
        });
        let p1 = idx.insert_new_link(EntryInput {
            volume_idx: vol,
            file_ref: 55,
            parent_idx: dir_a,
            name: "data.bin",
            flags: 0,
            size: 1024,
            modified: 1000,
        });
        let p2 = idx.insert_new_link(EntryInput {
            volume_idx: vol,
            file_ref: 55,
            parent_idx: dir_b,
            name: "data.bin",
            flags: 0,
            size: 1024,
            modified: 1000,
        });

        // Unlink only the primary link (DirA); DirB must survive and be promoted to primary!
        idx.apply_delta(&IndexDelta::DeleteLink {
            volume: "C:\\".to_string(),
            file_ref: 55,
            parent_ref: 10,
            name: "data.bin".to_string(),
        });

        assert!(idx.records[p1 as usize].is_tombstone());
        assert!(!idx.records[p2 as usize].is_tombstone());
        assert_eq!(idx.ref_to_idx.get(&(vol, 55)).copied(), Some(p2));
        assert_eq!(idx.live_count, 3);
        assert!(idx.validate().is_ok());
    }

    #[test]
    fn test_apply_deltas_resolves_child_before_parent() {
        let mut idx = ArenaIndex::new();
        let deltas = vec![
            IndexDelta::Upsert {
                volume: "C:\\".to_string(),
                file_ref: 200,
                parent_ref: 100,
                name: "child.txt".to_string(),
                flags: 0,
                size: 64,
                modified: 1_700_000_000,
                is_hard_link: false,
            },
            IndexDelta::Upsert {
                volume: "C:\\".to_string(),
                file_ref: 100,
                parent_ref: 5,
                name: "ParentDir".to_string(),
                flags: FLAG_IS_DIR,
                size: 0,
                modified: 1_700_000_000,
                is_hard_link: false,
            },
        ];

        idx.apply_deltas(&deltas);
        let vol = idx.add_volume("C:\\");
        let child_idx = *idx.ref_to_idx.get(&(vol, 200)).unwrap();
        assert_eq!(idx.full_path_of(child_idx), r"C:\ParentDir\child.txt");
        assert!(idx.validate().is_ok());
    }

    #[test]
    fn test_hard_links_preserve_both_paths_update_meta_and_compact() {
        let mut idx = ArenaIndex::new();
        let vol = idx.add_volume("C:\\");
        let sys32 = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 10,
            parent_idx: u32::MAX,
            name: "System32",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 100,
        });
        let winsxs = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 11,
            parent_idx: u32::MAX,
            name: "WinSxS",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 100,
        });

        // Two hard links sharing identical file_ref (42) and filename ("kernel32.dll")
        let link1 = idx.insert_new_link(EntryInput {
            volume_idx: vol,
            file_ref: 42,
            parent_idx: sys32,
            name: "kernel32.dll",
            flags: 0,
            size: 0,
            modified: 1000,
        });
        let link2 = idx.insert_new_link(EntryInput {
            volume_idx: vol,
            file_ref: 42,
            parent_idx: winsxs,
            name: "kernel32.dll",
            flags: 0,
            size: 0,
            modified: 1000,
        });

        assert_ne!(link1, link2);
        assert_eq!(idx.live_count, 4);
        assert_eq!(idx.full_path_of(link1), r"C:\System32\kernel32.dll");
        assert_eq!(idx.full_path_of(link2), r"C:\WinSxS\kernel32.dll");

        // Meta update propagates to ALL hard links sharing (vol, 42)
        idx.apply_meta_batch(&[MetaUpdate {
            volume_idx: vol,
            file_ref: 42,
            size: 750_000,
            modified: 1_750_000_000,
        }]);
        assert_eq!(idx.records[link1 as usize].size, 750_000);
        assert_eq!(idx.records[link2 as usize].size, 750_000);
        assert_eq!(idx.records[link2 as usize].modified, 1_750_000_000);

        // Compaction preserves both hard links and passes validation
        idx.compact();
        assert_eq!(idx.live_count, 4);
        assert!(idx.validate().is_ok());
        assert_eq!(idx.hard_links.get(&(vol, 42)).map(|v| v.len()), Some(1));

        // Removing by file_ref tombstones both hard links
        assert!(idx.remove_by_ref(vol, 42));
        assert_eq!(idx.live_count, 2);
        assert!(idx.validate().is_ok());
    }

    #[test]
    fn test_usn_update_on_second_hard_link_preserves_primary() {
        let mut idx = ArenaIndex::new();
        let vol = idx.add_volume("C:\\");
        let dir_a = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 10,
            parent_idx: u32::MAX,
            name: "DirA",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 100,
        });
        let dir_b = idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 11,
            parent_idx: u32::MAX,
            name: "DirB",
            flags: FLAG_IS_DIR,
            size: 0,
            modified: 100,
        });
        let p1 = idx.insert_new_link(EntryInput {
            volume_idx: vol,
            file_ref: 77,
            parent_idx: dir_a,
            name: "shared.dll",
            flags: 0,
            size: 100,
            modified: 1000,
        });
        let p2 = idx.insert_new_link(EntryInput {
            volume_idx: vol,
            file_ref: 77,
            parent_idx: dir_b,
            name: "shared.dll",
            flags: 0,
            size: 100,
            modified: 1000,
        });

        // A normal data modification delta on the 2nd hard link (`is_hard_link: false`)
        // must update size/mtime on BOTH links without overwriting DirA's path!
        idx.apply_delta(&IndexDelta::Upsert {
            volume: "C:\\".to_string(),
            file_ref: 77,
            parent_ref: 11,
            name: "shared.dll".to_string(),
            flags: 0,
            size: 4096,
            modified: 2000,
            is_hard_link: false,
        });

        assert_eq!(idx.full_path_of(p1), r"C:\DirA\shared.dll");
        assert_eq!(idx.full_path_of(p2), r"C:\DirB\shared.dll");
        assert_eq!(idx.records[p1 as usize].size, 4096);
        assert_eq!(idx.records[p2 as usize].size, 4096);
    }

    #[test]
    fn test_validate_rejects_empty_volumes_and_invalid_utf8_arena() {
        let mut idx = ArenaIndex::new();
        let vol = idx.add_volume("C:\\");
        idx.insert_entry(EntryInput {
            volume_idx: vol,
            file_ref: 1,
            parent_idx: u32::MAX,
            name: "ok.txt",
            flags: 0,
            size: 10,
            modified: 100,
        });
        assert!(idx.validate().is_ok());

        // Empty volumes with live records must fail validation
        let mut empty_vol = idx.clone();
        empty_vol.volumes.clear();
        assert!(empty_vol.validate().is_err());

        // Corrupt UTF-8 byte in names_arena must fail validation
        let mut bad_utf8 = idx;
        bad_utf8.names_arena[0] = 0xFF;
        assert!(bad_utf8.validate().is_err());
    }
}
