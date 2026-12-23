use crossbeam_channel::{unbounded, Receiver, Sender};
use eframe::egui;
use indexer_core::{search_index, ArenaIndex};
use std::cmp::Ordering as CmpOrdering;
use std::collections::VecDeque;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Instant, UNIX_EPOCH};

const MAX_TEXT_PREVIEW_BYTES: usize = 64 * 1024;
const MAX_IMAGE_PREVIEW_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortColumn {
    Name,
    Path,
    Size,
    Modified,
}

#[derive(Debug, Clone)]
pub struct DisplayRow {
    pub name: String,
    pub path: PathBuf,
    pub parent_display: String,
    pub is_dir: bool,
    pub size: u64,
    pub modified: i64,
    pub snippet: Option<String>,
    pub line_number: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct SelectedMeta {
    pub is_dir: bool,
    pub size: u64,
    pub modified: i64,
}

#[derive(Debug, Clone)]
pub enum PreviewContent {
    Loading,
    Directory,
    Image { uri: String },
    TooLargeImage(u64),
    Text { text: String, truncated: bool },
    Binary,
    Unavailable(String),
}

pub struct PreviewLoadResult {
    pub gen_id: u64,
    pub path: PathBuf,
    pub meta: Option<SelectedMeta>,
    pub content: PreviewContent,
}

pub struct DirLoadResult {
    pub gen_id: u64,
    pub tab_id: u64,
    pub dir: PathBuf,
    pub result: Result<Vec<DisplayRow>, String>,
}

pub struct NameSearchResult {
    pub gen_id: u64,
    pub rows: Vec<DisplayRow>,
    pub elapsed_ms: f64,
}

struct NameSearchReq {
    gen_id: u64,
    query: String,
    cancel: Arc<AtomicBool>,
}

struct PreviewReq {
    gen_id: u64,
    path: PathBuf,
}

struct DirLoadReq {
    gen_id: u64,
    tab_id: u64,
    dir: PathBuf,
    sort_col: SortColumn,
    sort_asc: bool,
}

/// Persistent single-thread worker for filename index searches with automatic coalescing:
/// rapid typing never spawns OS thread storms and skips superseded queries immediately.
pub struct NameSearchWorker {
    tx: Sender<NameSearchReq>,
    pub rx: Receiver<NameSearchResult>,
}

impl NameSearchWorker {
    pub fn spawn(shared_index: Arc<RwLock<ArenaIndex>>, ctx: egui::Context) -> Self {
        let (req_tx, req_rx) = unbounded::<NameSearchReq>();
        let (res_tx, res_rx) = unbounded::<NameSearchResult>();

        std::thread::spawn(move || {
            while let Ok(mut req) = req_rx.recv() {
                // Coalesce: always execute only the most recent queued query.
                while let Ok(newer) = req_rx.try_recv() {
                    req = newer;
                }
                if req.cancel.load(Ordering::Acquire) {
                    continue;
                }
                let t0 = Instant::now();
                let guard = shared_index.read().unwrap_or_else(|e| e.into_inner());
                let matches = search_index(&guard, &req.query, 1000, &req.cancel);
                if req.cancel.load(Ordering::Acquire) {
                    continue;
                }
                let mut rows: Vec<DisplayRow> = matches
                    .into_iter()
                    .map(|m| {
                        let rec = &guard.records[m.idx as usize];
                        let name = guard.name_of(m.idx).to_string();
                        let full = guard.full_path_of(m.idx);
                        let parent = guard.parent_path_of(m.idx);
                        DisplayRow {
                            name,
                            path: PathBuf::from(full),
                            parent_display: parent,
                            is_dir: rec.is_dir(),
                            size: rec.size,
                            modified: rec.modified,
                            snippet: None,
                            line_number: None,
                        }
                    })
                    .collect();
                drop(guard);

                // Lazily enrich top visible search rows whose MFT size hasn't been populated yet
                // (never hydrates OneDrive placeholders since `symlink_metadata` reads NTFS attrs).
                for row in rows.iter_mut().take(200) {
                    if req.cancel.load(Ordering::Acquire) {
                        break;
                    }
                    if !row.is_dir && row.size == 0 {
                        if let Ok(meta) = std::fs::symlink_metadata(&row.path) {
                            if meta.is_file() {
                                row.size = meta.len();
                                if row.modified == 0 {
                                    row.modified = meta
                                        .modified()
                                        .ok()
                                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                                        .map(|d| d.as_secs() as i64)
                                        .unwrap_or(0);
                                }
                            }
                        }
                    }
                }
                if req.cancel.load(Ordering::Acquire) {
                    continue;
                }
                let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
                if res_tx
                    .send(NameSearchResult {
                        gen_id: req.gen_id,
                        rows,
                        elapsed_ms,
                    })
                    .is_err()
                {
                    break;
                }
                ctx.request_repaint();
            }
        });

        Self {
            tx: req_tx,
            rx: res_rx,
        }
    }

    pub fn submit(&self, gen_id: u64, query: String, cancel: Arc<AtomicBool>) {
        let _ = self.tx.send(NameSearchReq {
            gen_id,
            query,
            cancel,
        });
    }
}

/// Persistent single-thread worker for file previews with coalescing so fast selection
/// changes never spawn threads or read skipped files.
pub struct PreviewWorker {
    tx: Sender<PreviewReq>,
    pub rx: Receiver<PreviewLoadResult>,
}

impl PreviewWorker {
    pub fn spawn(ctx: egui::Context) -> Self {
        let (req_tx, req_rx) = unbounded::<PreviewReq>();
        let (res_tx, res_rx) = unbounded::<PreviewLoadResult>();

        std::thread::spawn(move || {
            while let Ok(mut req) = req_rx.recv() {
                while let Ok(newer) = req_rx.try_recv() {
                    req = newer;
                }
                let (meta, content) = load_preview_blocking(&req.path);
                if res_tx
                    .send(PreviewLoadResult {
                        gen_id: req.gen_id,
                        path: req.path,
                        meta,
                        content,
                    })
                    .is_err()
                {
                    break;
                }
                ctx.request_repaint();
            }
        });

        Self {
            tx: req_tx,
            rx: res_rx,
        }
    }

    pub fn submit(&self, gen_id: u64, path: PathBuf) {
        let _ = self.tx.send(PreviewReq { gen_id, path });
    }
}

/// Persistent single-thread worker for asynchronous directory listing so opening huge
/// local folders (50k+ files) or slow network shares never freezes the UI thread.
pub struct DirLoadWorker {
    tx: Sender<DirLoadReq>,
    pub rx: Receiver<DirLoadResult>,
}

impl DirLoadWorker {
    pub fn spawn(ctx: egui::Context) -> Self {
        let (req_tx, req_rx) = unbounded::<DirLoadReq>();
        let (res_tx, res_rx) = unbounded::<DirLoadResult>();

        std::thread::spawn(move || {
            while let Ok(mut req) = req_rx.recv() {
                while let Ok(newer) = req_rx.try_recv() {
                    req = newer;
                }
                let result = load_dir_blocking(&req.dir, req.sort_col, req.sort_asc);
                if res_tx
                    .send(DirLoadResult {
                        gen_id: req.gen_id,
                        tab_id: req.tab_id,
                        dir: req.dir,
                        result,
                    })
                    .is_err()
                {
                    break;
                }
                ctx.request_repaint();
            }
        });

        Self {
            tx: req_tx,
            rx: res_rx,
        }
    }

    pub fn submit(
        &self,
        gen_id: u64,
        tab_id: u64,
        dir: PathBuf,
        sort_col: SortColumn,
        sort_asc: bool,
    ) {
        let _ = self.tx.send(DirLoadReq {
            gen_id,
            tab_id,
            dir,
            sort_col,
            sort_asc,
        });
    }
}

pub fn load_dir_blocking(
    dir: &Path,
    sort_col: SortColumn,
    sort_asc: bool,
) -> Result<Vec<DisplayRow>, String> {
    let read_dir = std::fs::read_dir(dir).map_err(|e| format!("Accès impossible : {e}"))?;
    let parent_display = dir.to_string_lossy().to_string();
    let mut entries = Vec::with_capacity(128);

    for entry in read_dir.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        // Check `file_type()` first so symlinks/junctions pointing to offline network shares
        // use `symlink_metadata()` instead of blocking on remote target resolution.
        let ft = entry.file_type().ok();
        let meta_res = if ft.as_ref().is_some_and(|t| t.is_symlink()) {
            std::fs::symlink_metadata(&path)
        } else {
            entry.metadata()
        };
        let (is_dir, size, modified) = match meta_res {
            Ok(m) => {
                let is_d = m.is_dir();
                let sz = if is_d { 0 } else { m.len() };
                let mtime = m
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs() as i64)
                    .unwrap_or(0);
                (is_d, sz, mtime)
            }
            Err(_) => {
                let is_d = ft.map(|t| t.is_dir()).unwrap_or(false);
                (is_d, 0, 0)
            }
        };
        entries.push(DisplayRow {
            name,
            path,
            parent_display: parent_display.clone(),
            is_dir,
            size,
            modified,
            snippet: None,
            line_number: None,
        });
    }

    sort_rows(&mut entries, sort_col, sort_asc);
    Ok(entries)
}

/// Decodes a bounded file preview buffer supporting UTF-8, UTF-16 LE BOM, and UTF-16 BE BOM.
/// Returns `None` if the buffer looks like binary data (contains NUL bytes without UTF-16 BOM).
pub fn decode_text_preview(bytes: &[u8], truncated: bool) -> Option<String> {
    // Handle Windows UTF-16 LE / BE files with BOM before checking for NUL bytes.
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units = rest
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_le_bytes);
        let decoded: String = char::decode_utf16(units)
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        return Some(decoded);
    }
    if let Some(rest) = bytes.strip_prefix(&[0xFE, 0xFF]) {
        let units = rest
            .as_chunks::<2>()
            .0
            .iter()
            .copied()
            .map(u16::from_be_bytes);
        let decoded: String = char::decode_utf16(units)
            .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
            .collect();
        return Some(decoded);
    }

    if bytes.contains(&0) {
        return None;
    }

    // Strip UTF-8 BOM (common in Windows Notepad/PowerShell files) for clean preview display.
    let body = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);

    match std::str::from_utf8(body) {
        Ok(s) => Some(s.to_string()),
        Err(err) => {
            let valid_up_to = err.valid_up_to();
            if truncated && body.len().saturating_sub(valid_up_to) <= 3 {
                Some(String::from_utf8_lossy(&body[..valid_up_to]).into_owned())
            } else {
                Some(String::from_utf8_lossy(body).into_owned())
            }
        }
    }
}

pub fn load_preview_blocking(path: &Path) -> (Option<SelectedMeta>, PreviewContent) {
    let meta_fs = match std::fs::metadata(path) {
        Ok(m) => m,
        Err(e) => return (None, PreviewContent::Unavailable(e.to_string())),
    };

    let is_dir = meta_fs.is_dir();
    let size = if is_dir { 0 } else { meta_fs.len() };
    let modified = meta_fs
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let meta = SelectedMeta {
        is_dir,
        size,
        modified,
    };

    if is_dir {
        return (Some(meta), PreviewContent::Directory);
    }

    if is_image_ext(path) {
        if size > MAX_IMAGE_PREVIEW_BYTES {
            return (Some(meta), PreviewContent::TooLargeImage(size));
        }
        let clean = path.to_string_lossy();
        let trimmed = clean.strip_prefix(r"\\?\").unwrap_or(&clean);
        let uri = format!("file://{}", trimmed.replace('\\', "/"));
        return (Some(meta), PreviewContent::Image { uri });
    }

    let Ok(file) = File::open(path) else {
        return (
            Some(meta),
            PreviewContent::Unavailable("Lecture impossible".to_string()),
        );
    };

    let mut buf = Vec::with_capacity((size as usize).min(MAX_TEXT_PREVIEW_BYTES + 1));
    if file
        .take((MAX_TEXT_PREVIEW_BYTES + 1) as u64)
        .read_to_end(&mut buf)
        .is_err()
    {
        return (
            Some(meta),
            PreviewContent::Unavailable("Lecture impossible".to_string()),
        );
    }

    let truncated = buf.len() > MAX_TEXT_PREVIEW_BYTES;
    if truncated {
        buf.truncate(MAX_TEXT_PREVIEW_BYTES);
    }

    match decode_text_preview(&buf, truncated) {
        Some(text) => (Some(meta), PreviewContent::Text { text, truncated }),
        None => (Some(meta), PreviewContent::Binary),
    }
}

/// Zero-allocation ASCII case-insensitive string comparator for fast directory sorting.
#[inline]
pub fn cmp_ascii_case_insensitive(a: &str, b: &str) -> CmpOrdering {
    let mut ai = a.bytes().map(|c| c.to_ascii_lowercase());
    let mut bi = b.bytes().map(|c| c.to_ascii_lowercase());
    loop {
        match (ai.next(), bi.next()) {
            (Some(ac), Some(bc)) => match ac.cmp(&bc) {
                CmpOrdering::Equal => continue,
                ord => return ord,
            },
            (None, None) => return a.cmp(b),
            (None, Some(_)) => return CmpOrdering::Less,
            (Some(_), None) => return CmpOrdering::Greater,
        }
    }
}

pub fn sort_rows(rows: &mut [DisplayRow], col: SortColumn, asc: bool) {
    rows.sort_unstable_by(|a, b| {
        let primary = match col {
            SortColumn::Name => b
                .is_dir
                .cmp(&a.is_dir)
                .then_with(|| cmp_ascii_case_insensitive(&a.name, &b.name)),
            SortColumn::Path => cmp_ascii_case_insensitive(&a.parent_display, &b.parent_display)
                .then_with(|| cmp_ascii_case_insensitive(&a.name, &b.name)),
            SortColumn::Size => a
                .is_dir
                .cmp(&b.is_dir)
                .then_with(|| a.size.cmp(&b.size))
                .then_with(|| cmp_ascii_case_insensitive(&a.name, &b.name)),
            SortColumn::Modified => a
                .modified
                .cmp(&b.modified)
                .then_with(|| cmp_ascii_case_insensitive(&a.name, &b.name)),
        };
        if asc {
            primary
        } else {
            primary.reverse()
        }
    });
}

/// Breadth-first file collector that never follows symlinks or NTFS directory junctions
/// (preventing infinite loops on `Application Data` / `Local Settings` junctions) and skips
/// massive build/VCS folders unless searched directly.
pub fn collect_files_bfs(dir: &Path, out: &mut Vec<PathBuf>, limit: usize, cancel: &AtomicBool) {
    let mut queue = VecDeque::new();
    queue.push_back(dir.to_path_buf());

    while let Some(cur) = queue.pop_front() {
        if cancel.load(Ordering::Acquire) || out.len() >= limit {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel.load(Ordering::Acquire) || out.len() >= limit {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let p = entry.path();
            if ft.is_dir() {
                let skip = entry.file_name().to_str().is_some_and(|n| {
                    n.eq_ignore_ascii_case(".git")
                        || n.eq_ignore_ascii_case("node_modules")
                        || n.eq_ignore_ascii_case("target")
                        || n.eq_ignore_ascii_case("$Recycle.Bin")
                });
                if !skip {
                    queue.push_back(p);
                }
            } else if ft.is_file() {
                out.push(p);
            }
        }
    }
}

pub fn format_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} Go", b / GB)
    } else if b >= MB {
        format!("{:.1} Mo", b / MB)
    } else if b >= KB {
        format!("{:.0} Ko", b / KB)
    } else {
        format!("{bytes} o")
    }
}

pub fn is_image_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_decode_text_preview_utf16_bom_and_binary() {
        // UTF-16 LE BOM + "Bonjour"
        let mut le = vec![0xFF, 0xFE];
        for u in "Bonjour é".encode_utf16() {
            le.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(
            decode_text_preview(&le, false).as_deref(),
            Some("Bonjour é")
        );

        // UTF-16 BE BOM + "Salut"
        let mut be = vec![0xFE, 0xFF];
        for u in "Salut".encode_utf16() {
            be.extend_from_slice(&u.to_be_bytes());
        }
        assert_eq!(decode_text_preview(&be, false).as_deref(), Some("Salut"));

        // Raw binary with NUL byte must return None
        assert!(decode_text_preview(&[0x7F, b'E', b'L', b'F', 0x00, 0x01], false).is_none());

        // Truncated UTF-8 sequence at boundary should not emit replacement noise
        let mut cut = "abcé".as_bytes().to_vec();
        cut.pop(); // drop trailing byte of 'é'
        assert_eq!(decode_text_preview(&cut, true).as_deref(), Some("abc"));
    }

    #[test]
    fn test_cmp_ascii_case_insensitive_and_sort_rows() {
        assert_eq!(
            cmp_ascii_case_insensitive("alpha", "BETA"),
            CmpOrdering::Less
        );
        assert_eq!(
            cmp_ascii_case_insensitive("Cargo.toml", "cargo.lock"),
            CmpOrdering::Greater
        );

        let mut rows = vec![
            DisplayRow {
                name: "z.txt".into(),
                path: PathBuf::from("z.txt"),
                parent_display: String::new(),
                is_dir: false,
                size: 100,
                modified: 10,
                snippet: None,
                line_number: None,
            },
            DisplayRow {
                name: "A_dir".into(),
                path: PathBuf::from("A_dir"),
                parent_display: String::new(),
                is_dir: true,
                size: 0,
                modified: 5,
                snippet: None,
                line_number: None,
            },
        ];
        sort_rows(&mut rows, SortColumn::Name, true);
        assert!(rows[0].is_dir);
        assert_eq!(rows[1].name, "z.txt");
    }
}
