use crate::pipe_client::{start_index_sync, IndexStatus};
use crate::shell::{
    copy_or_move_items, delete_to_recycle_bin, list_drives, open_item, reveal_in_windows_explorer,
    validate_new_filename,
};
use chrono::{DateTime, Local};
use content_search::{search_file_contents, ContentMatch};
use crossbeam_channel::{unbounded, Receiver, TryRecvError};
use eframe::egui;
use egui_extras::{Column, TableBuilder};
use indexer_core::{search_index, ArenaIndex};
use std::cmp::Ordering as CmpOrdering;
use std::collections::VecDeque;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, UNIX_EPOCH};

const MAX_TEXT_PREVIEW_BYTES: usize = 64 * 1024;
const MAX_IMAGE_PREVIEW_BYTES: u64 = 32 * 1024 * 1024;
const CONTENT_DEBOUNCE: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Filename,
    Content,
}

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
struct SelectedMeta {
    is_dir: bool,
    size: u64,
    modified: i64,
}

#[derive(Debug, Clone)]
enum PreviewContent {
    Loading,
    Directory,
    Image { uri: String },
    TooLargeImage(u64),
    Text { text: String, truncated: bool },
    Binary,
    Unavailable(String),
}

struct PreviewLoadResult {
    gen_id: u64,
    path: PathBuf,
    meta: Option<SelectedMeta>,
    content: PreviewContent,
}

struct FileOpOutcome {
    message: String,
    clear_clipboard: bool,
    refresh_dir: bool,
}

#[derive(Debug, Clone)]
pub struct TabState {
    pub title: String,
    pub current_dir: PathBuf,
    pub address_input: String,
    pub history_back: Vec<PathBuf>,
    pub history_forward: Vec<PathBuf>,
    pub dir_entries: Vec<DisplayRow>,
    pub last_error: Option<String>,
}

impl TabState {
    pub fn new(dir: PathBuf, sort_col: SortColumn, sort_asc: bool) -> Self {
        let title = dir_title(&dir);
        let address_input = dir.to_string_lossy().to_string();
        let mut tab = Self {
            title,
            current_dir: dir,
            address_input,
            history_back: Vec::new(),
            history_forward: Vec::new(),
            dir_entries: Vec::new(),
            last_error: None,
        };
        tab.refresh_dir(sort_col, sort_asc);
        tab
    }

    pub fn navigate_to(&mut self, dir: PathBuf, sort_col: SortColumn, sort_asc: bool) -> bool {
        if dir == self.current_dir {
            return false;
        }
        if !dir.is_dir() {
            self.last_error = Some(format!("Dossier introuvable : {}", dir.display()));
            return false;
        }
        self.history_back.push(self.current_dir.clone());
        self.history_forward.clear();
        self.set_dir(dir, sort_col, sort_asc);
        true
    }

    pub fn go_back(&mut self, sort_col: SortColumn, sort_asc: bool) {
        if let Some(prev) = self.history_back.pop() {
            self.history_forward.push(self.current_dir.clone());
            self.set_dir(prev, sort_col, sort_asc);
        }
    }

    pub fn go_forward(&mut self, sort_col: SortColumn, sort_asc: bool) {
        if let Some(next) = self.history_forward.pop() {
            self.history_back.push(self.current_dir.clone());
            self.set_dir(next, sort_col, sort_asc);
        }
    }

    pub fn go_up(&mut self, sort_col: SortColumn, sort_asc: bool) {
        if let Some(parent) = self.current_dir.parent() {
            self.navigate_to(parent.to_path_buf(), sort_col, sort_asc);
        }
    }

    fn set_dir(&mut self, dir: PathBuf, sort_col: SortColumn, sort_asc: bool) {
        self.title = dir_title(&dir);
        self.address_input = dir.to_string_lossy().to_string();
        self.current_dir = dir;
        self.refresh_dir(sort_col, sort_asc);
    }

    pub fn refresh_dir(&mut self, sort_col: SortColumn, sort_asc: bool) {
        self.dir_entries.clear();
        self.last_error = None;
        let read_dir = match std::fs::read_dir(&self.current_dir) {
            Ok(rd) => rd,
            Err(e) => {
                self.last_error = Some(format!("Accès impossible : {e}"));
                return;
            }
        };

        let parent_display = self.current_dir.to_string_lossy().to_string();
        for entry in read_dir.flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_string();
            let (is_dir, size, modified) = match entry.metadata() {
                Ok(m) => {
                    let dir = m.is_dir();
                    let sz = if dir { 0 } else { m.len() };
                    let mtime = m
                        .modified()
                        .ok()
                        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    (dir, sz, mtime)
                }
                Err(_) => {
                    let dir = entry.file_type().map(|ft| ft.is_dir()).unwrap_or(false);
                    (dir, 0, 0)
                }
            };
            self.dir_entries.push(DisplayRow {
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

        sort_rows(&mut self.dir_entries, sort_col, sort_asc);
    }
}

fn dir_title(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| dir.to_string_lossy().to_string())
}

/// Zero-allocation ASCII case-insensitive string comparator for fast directory sorting.
#[inline]
fn cmp_ascii_case_insensitive(a: &str, b: &str) -> CmpOrdering {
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

fn sort_rows(rows: &mut [DisplayRow], col: SortColumn, asc: bool) {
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

fn detect_quick_access_dirs() -> Vec<(&'static str, PathBuf)> {
    let mut out = Vec::new();
    if let Ok(profile) = std::env::var("USERPROFILE") {
        let base = PathBuf::from(&profile);
        for (label, sub) in [
            ("🏠 Profil", ""),
            ("🖥 Bureau", "Desktop"),
            ("⬇ Téléchargements", "Downloads"),
            ("📄 Documents", "Documents"),
            ("🖼 Images", "Pictures"),
        ] {
            let target = if sub.is_empty() {
                base.clone()
            } else {
                base.join(sub)
            };
            if target.exists() {
                out.push((label, target));
            }
        }
    }
    out
}

pub struct HyperExplorerApp {
    shared_index: Arc<RwLock<ArenaIndex>>,
    index_status: Arc<RwLock<IndexStatus>>,
    index_version: Arc<AtomicU64>,
    seen_index_version: u64,
    shutdown: Arc<AtomicBool>,

    quick_access: Vec<(&'static str, PathBuf)>,
    drives: Vec<String>,
    tabs: Vec<TabState>,
    active_tab: usize,
    sort_col: SortColumn,
    sort_asc: bool,

    // Launcher mode
    launcher_mode: bool,
    launcher_cursor: usize,

    // Search state
    search_query: String,
    search_mode: SearchMode,
    focus_search_requested: bool,
    focus_address_requested: bool,
    search_results: Vec<DisplayRow>,
    last_search_ms: f64,
    search_gen: u64,
    search_cancel: Arc<AtomicBool>,
    name_result_rx: Option<Receiver<(u64, Vec<DisplayRow>, f64)>>,
    content_result_rx: Option<(u64, Instant, Receiver<ContentMatch>)>,
    pending_content_search: Option<Instant>,

    // Selection & Async Preview
    selected_path: Option<PathBuf>,
    selected_meta: Option<SelectedMeta>,
    preview_visible: bool,
    preview_content: Option<PreviewContent>,
    preview_gen: u64,
    preview_rx: Option<Receiver<PreviewLoadResult>>,

    // Clipboard, Async File Ops, Rename & New Folder
    clipboard: Option<(Vec<PathBuf>, bool)>, // (paths, is_cut)
    file_op_rx: Option<Receiver<FileOpOutcome>>,
    renaming_path: Option<PathBuf>,
    rename_buffer: String,
    rename_focus_needed: bool,
    creating_folder: bool,
    new_folder_buffer: String,
    new_folder_focus_needed: bool,
    status_message: String,
}

impl HyperExplorerApp {
    pub fn new(cc: &eframe::CreationContext<'_>, launcher_mode: bool) -> Self {
        let shared_index = Arc::new(RwLock::new(ArenaIndex::new()));
        let index_status = Arc::new(RwLock::new(IndexStatus::Loading));
        let index_version = Arc::new(AtomicU64::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));

        start_index_sync(
            shared_index.clone(),
            index_status.clone(),
            index_version.clone(),
            shutdown.clone(),
            cc.egui_ctx.clone(),
        );

        let start_dir = std::env::var("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("C:\\"));

        let sort_col = SortColumn::Name;
        let sort_asc = true;

        Self {
            shared_index,
            index_status,
            index_version,
            seen_index_version: 0,
            shutdown,
            quick_access: detect_quick_access_dirs(),
            drives: list_drives(),
            tabs: vec![TabState::new(start_dir, sort_col, sort_asc)],
            active_tab: 0,
            sort_col,
            sort_asc,
            launcher_mode,
            launcher_cursor: 0,
            search_query: String::new(),
            search_mode: SearchMode::Filename,
            focus_search_requested: launcher_mode,
            focus_address_requested: false,
            search_results: Vec::new(),
            last_search_ms: 0.0,
            search_gen: 0,
            search_cancel: Arc::new(AtomicBool::new(false)),
            name_result_rx: None,
            content_result_rx: None,
            pending_content_search: None,
            selected_path: None,
            selected_meta: None,
            preview_visible: true,
            preview_content: None,
            preview_gen: 0,
            preview_rx: None,
            clipboard: None,
            file_op_rx: None,
            renaming_path: None,
            rename_buffer: String::new(),
            rename_focus_needed: false,
            creating_folder: false,
            new_folder_buffer: String::new(),
            new_folder_focus_needed: false,
            status_message: String::new(),
        }
    }

    fn clear_search(&mut self) {
        self.search_cancel.store(true, Ordering::Relaxed);
        self.search_cancel = Arc::new(AtomicBool::new(false));
        self.search_gen = self.search_gen.wrapping_add(1);
        self.search_query.clear();
        self.search_results.clear();
        self.name_result_rx = None;
        self.content_result_rx = None;
        self.pending_content_search = None;
        self.last_search_ms = 0.0;
    }

    fn trigger_search(&mut self, ctx: &egui::Context) {
        self.search_cancel.store(true, Ordering::Relaxed);
        self.search_cancel = Arc::new(AtomicBool::new(false));
        self.search_gen = self.search_gen.wrapping_add(1);
        self.search_results.clear();
        self.name_result_rx = None;
        self.content_result_rx = None;
        self.pending_content_search = None;

        let query = self.search_query.trim().to_string();
        if query.is_empty() {
            return;
        }

        match self.search_mode {
            SearchMode::Filename => self.launch_filename_search(query, ctx),
            SearchMode::Content => {
                // Debounce full-text filesystem crawl to prevent spawning a thread per keystroke.
                self.pending_content_search = Some(Instant::now() + CONTENT_DEBOUNCE);
                ctx.request_repaint_after(CONTENT_DEBOUNCE);
            }
        }
    }

    fn launch_filename_search(&mut self, query: String, ctx: &egui::Context) {
        let gen_id = self.search_gen;
        let cancel = self.search_cancel.clone();
        let ctx_clone = ctx.clone();
        let (tx, rx) = unbounded();
        self.name_result_rx = Some(rx);
        let index_arc = self.shared_index.clone();

        std::thread::spawn(move || {
            let t0 = Instant::now();
            let guard = index_arc.read().unwrap_or_else(|e| e.into_inner());
            let matches = search_index(&guard, &query, 1000, &cancel);
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            let rows: Vec<DisplayRow> = matches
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
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            let _ = tx.send((gen_id, rows, elapsed_ms));
            ctx_clone.request_repaint();
        });
    }

    fn launch_content_search(&mut self, query: String, ctx: &egui::Context) {
        let gen_id = self.search_gen;
        let cancel = self.search_cancel.clone();
        let ctx_clone = ctx.clone();
        let (tx, rx) = unbounded();
        self.content_result_rx = Some((gen_id, Instant::now(), rx));
        let search_root = self.tabs[self.active_tab].current_dir.clone();

        std::thread::spawn(move || {
            let mut candidate_paths = Vec::new();
            collect_files_bfs(&search_root, &mut candidate_paths, 5000, &cancel);
            if !cancel.load(Ordering::Relaxed) {
                let _ = search_file_contents(candidate_paths, &query, 500, tx, &cancel);
            }
            ctx_clone.request_repaint();
        });
    }

    fn poll_async_results(&mut self, ctx: &egui::Context) {
        // 1. Fire debounced content search once deadline expires
        if let Some(deadline) = self.pending_content_search {
            if Instant::now() >= deadline {
                self.pending_content_search = None;
                let query = self.search_query.trim().to_string();
                if !query.is_empty() && self.search_mode == SearchMode::Content {
                    self.launch_content_search(query, ctx);
                }
            } else {
                ctx.request_repaint_after(deadline.saturating_duration_since(Instant::now()));
            }
        }

        // 2. Re-run active filename search automatically if the background index updated
        let cur_ver = self.index_version.load(Ordering::Relaxed);
        if cur_ver != self.seen_index_version {
            self.seen_index_version = cur_ver;
            if self.search_mode == SearchMode::Filename && !self.search_query.trim().is_empty() {
                self.trigger_search(ctx);
            }
        }

        // 3. Filename search results
        if let Some(ref rx) = self.name_result_rx {
            while let Ok((gen_id, rows, ms)) = rx.try_recv() {
                if gen_id == self.search_gen {
                    self.search_results = rows;
                    self.last_search_ms = ms;
                }
            }
        }

        // 4. Streaming content search results (throttled repaint while active)
        let mut content_done = false;
        if let Some((gen_id, started, ref rx)) = self.content_result_rx {
            let mut batch = 0usize;
            loop {
                match rx.try_recv() {
                    Ok(mat) => {
                        if gen_id == self.search_gen {
                            let name = mat
                                .path
                                .file_name()
                                .map(|n| n.to_string_lossy().to_string())
                                .unwrap_or_default();
                            let parent = mat
                                .path
                                .parent()
                                .map(|p| p.to_string_lossy().to_string())
                                .unwrap_or_default();
                            self.search_results.push(DisplayRow {
                                name,
                                path: mat.path,
                                parent_display: parent,
                                is_dir: false,
                                size: 0,
                                modified: 0,
                                snippet: Some(mat.line_text),
                                line_number: Some(mat.line_number),
                            });
                            self.last_search_ms = started.elapsed().as_secs_f64() * 1000.0;
                        }
                        batch += 1;
                        if batch >= 100 {
                            ctx.request_repaint();
                            break;
                        }
                    }
                    Err(TryRecvError::Empty) => {
                        ctx.request_repaint_after(Duration::from_millis(60));
                        break;
                    }
                    Err(TryRecvError::Disconnected) => {
                        self.last_search_ms = started.elapsed().as_secs_f64() * 1000.0;
                        content_done = true;
                        break;
                    }
                }
            }
        }
        if content_done {
            self.content_result_rx = None;
        }

        // 5. Async preview results
        if let Some(ref rx) = self.preview_rx {
            while let Ok(res) = rx.try_recv() {
                if res.gen_id == self.preview_gen && self.selected_path.as_ref() == Some(&res.path)
                {
                    self.selected_meta = res.meta;
                    self.preview_content = Some(res.content);
                }
            }
        }

        // 6. Async shell file operations (copy/move/delete)
        let mut op_done = false;
        if let Some(ref rx) = self.file_op_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    self.status_message = outcome.message;
                    if outcome.clear_clipboard {
                        self.clipboard = None;
                    }
                    if outcome.refresh_dir {
                        self.tabs[self.active_tab].refresh_dir(self.sort_col, self.sort_asc);
                    }
                    op_done = true;
                }
                Err(TryRecvError::Empty) => {}
                Err(TryRecvError::Disconnected) => {
                    op_done = true;
                }
            }
        }
        if op_done {
            self.file_op_rx = None;
        }
    }

    fn spawn_delete_async(&mut self, paths: Vec<PathBuf>, ctx: &egui::Context) {
        let (tx, rx) = unbounded();
        self.file_op_rx = Some(rx);
        self.status_message = "Suppression vers la Corbeille en cours...".to_string();
        let ctx_clone = ctx.clone();

        std::thread::spawn(move || {
            let outcome = match delete_to_recycle_bin(&paths) {
                Ok(true) => FileOpOutcome {
                    message: "Suppression annulée.".to_string(),
                    clear_clipboard: false,
                    refresh_dir: true,
                },
                Ok(false) => FileOpOutcome {
                    message: format!("{} élément(s) déplacé(s) vers la Corbeille.", paths.len()),
                    clear_clipboard: false,
                    refresh_dir: true,
                },
                Err(e) => FileOpOutcome {
                    message: format!("Erreur suppression : {e}"),
                    clear_clipboard: false,
                    refresh_dir: true,
                },
            };
            let _ = tx.send(outcome);
            ctx_clone.request_repaint();
        });
    }

    fn spawn_paste_async(
        &mut self,
        src: Vec<PathBuf>,
        dest: PathBuf,
        is_cut: bool,
        ctx: &egui::Context,
    ) {
        let (tx, rx) = unbounded();
        self.file_op_rx = Some(rx);
        self.status_message = if is_cut {
            "Déplacement en cours...".to_string()
        } else {
            "Copie en cours...".to_string()
        };
        let ctx_clone = ctx.clone();

        std::thread::spawn(move || {
            let outcome = match copy_or_move_items(&src, &dest, is_cut) {
                Ok(true) => FileOpOutcome {
                    message: "Opération annulée.".to_string(),
                    clear_clipboard: false,
                    refresh_dir: true,
                },
                Ok(false) => FileOpOutcome {
                    message: if is_cut {
                        format!("{} élément(s) déplacé(s).", src.len())
                    } else {
                        format!("{} élément(s) copié(s).", src.len())
                    },
                    clear_clipboard: is_cut,
                    refresh_dir: true,
                },
                Err(e) => FileOpOutcome {
                    message: format!("Erreur : {e}"),
                    clear_clipboard: false,
                    refresh_dir: true,
                },
            };
            let _ = tx.send(outcome);
            ctx_clone.request_repaint();
        });
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        let editing_text = ctx.wants_keyboard_input();

        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::F)) {
            self.focus_search_requested = true;
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::L)) {
            if self.launcher_mode {
                self.focus_search_requested = true;
            } else {
                self.focus_address_requested = true;
            }
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::K)) {
            self.toggle_launcher_mode(ctx);
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::T)) && !self.launcher_mode {
            let dir = self.tabs[self.active_tab].current_dir.clone();
            self.tabs
                .push(TabState::new(dir, self.sort_col, self.sort_asc));
            self.active_tab = self.tabs.len() - 1;
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::W))
            && !self.launcher_mode
            && self.tabs.len() > 1
        {
            self.close_tab(self.active_tab);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            if self.renaming_path.is_some() {
                self.renaming_path = None;
            } else if self.creating_folder {
                self.creating_folder = false;
            } else if self.launcher_mode {
                self.toggle_launcher_mode(ctx);
            } else if !self.search_query.is_empty() {
                self.clear_search();
            }
        }

        if self.launcher_mode || editing_text {
            return;
        }

        if ctx.input(|i| i.key_pressed(egui::Key::F5)) {
            self.drives = list_drives();
            self.tabs[self.active_tab].refresh_dir(self.sort_col, self.sort_asc);
        }
        if ctx.input(|i| i.modifiers.alt && i.key_pressed(egui::Key::ArrowLeft)) {
            self.tabs[self.active_tab].go_back(self.sort_col, self.sort_asc);
        }
        if ctx.input(|i| i.modifiers.alt && i.key_pressed(egui::Key::ArrowRight)) {
            self.tabs[self.active_tab].go_forward(self.sort_col, self.sort_asc);
        }
        if ctx.input(|i| i.modifiers.alt && i.key_pressed(egui::Key::ArrowUp)) {
            self.tabs[self.active_tab].go_up(self.sort_col, self.sort_asc);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::F2)) {
            if let Some(path) = self.selected_path.clone() {
                self.begin_rename(path);
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Delete)) && self.file_op_rx.is_none() {
            if let Some(path) = self.selected_path.clone() {
                self.spawn_delete_async(vec![path], ctx);
            }
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::C)) {
            if let Some(path) = self.selected_path.clone() {
                self.clipboard = Some((vec![path], false));
            }
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::X)) {
            if let Some(path) = self.selected_path.clone() {
                self.clipboard = Some((vec![path], true));
            }
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::V))
            && self.file_op_rx.is_none()
        {
            if let Some((clip, is_cut)) = self.clipboard.clone() {
                let dest = self.tabs[self.active_tab].current_dir.clone();
                self.spawn_paste_async(clip, dest, is_cut, ctx);
            }
        }
    }

    fn close_tab(&mut self, idx: usize) {
        if self.tabs.len() <= 1 || idx >= self.tabs.len() {
            return;
        }
        self.tabs.remove(idx);
        if idx < self.active_tab {
            self.active_tab -= 1;
        } else if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
    }

    fn begin_rename(&mut self, path: PathBuf) {
        self.rename_buffer = path
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();
        self.renaming_path = Some(path);
        self.rename_focus_needed = true;
    }

    fn toggle_sort(&mut self, col: SortColumn) {
        if self.sort_col == col {
            self.sort_asc = !self.sort_asc;
        } else {
            self.sort_col = col;
            self.sort_asc = true;
        }
        let is_searching = !self.search_query.trim().is_empty();
        if is_searching {
            sort_rows(&mut self.search_results, self.sort_col, self.sort_asc);
        } else {
            sort_rows(
                &mut self.tabs[self.active_tab].dir_entries,
                self.sort_col,
                self.sort_asc,
            );
        }
    }

    fn toggle_launcher_mode(&mut self, ctx: &egui::Context) {
        self.launcher_mode = !self.launcher_mode;
        self.launcher_cursor = 0;
        self.focus_search_requested = true;
        if self.launcher_mode {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(760.0, 480.0)));
        } else {
            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(1280.0, 820.0)));
        }
    }

    fn render_launcher_ui(&mut self, ctx: &egui::Context) {
        let visible_len = self.search_results.len().min(50);
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) && visible_len > 0 {
            self.launcher_cursor = (self.launcher_cursor + 1).min(visible_len - 1);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
            self.launcher_cursor = self.launcher_cursor.saturating_sub(1);
        }

        let mut open_selected = ctx.input(|i| i.key_pressed(egui::Key::Enter));

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.heading("⚡ HyperLauncher");
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if ui.button("📁 Mode Explorateur (Ctrl+K)").clicked() {
                        self.toggle_launcher_mode(ctx);
                    }
                });
            });
            ui.add_space(6.0);

            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.search_query)
                    .font(egui::TextStyle::Heading)
                    .hint_text("Tapez pour lancer un fichier, dossier ou app...")
                    .desired_width(f32::INFINITY),
            );
            if self.focus_search_requested {
                resp.request_focus();
                self.focus_search_requested = false;
            }
            if resp.changed() {
                self.launcher_cursor = 0;
                self.trigger_search(ctx);
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                let status = self
                    .index_status
                    .read()
                    .unwrap_or_else(|e| e.into_inner())
                    .clone();
                match status {
                    IndexStatus::Loading => ui.label("⏳ Indexation..."),
                    IndexStatus::NtfsLive(n) => ui.label(format!("⚡ NTFS Live ({n} fichiers)")),
                    IndexStatus::Fallback(n) => ui.label(format!("📂 Index local ({n} fichiers)")),
                };
                if !self.search_query.is_empty() {
                    ui.separator();
                    ui.label(format!(
                        "{} résultats ({:.2} ms)",
                        self.search_results.len(),
                        self.last_search_ms
                    ));
                }
            });
            ui.separator();

            egui::ScrollArea::vertical().show(ui, |ui| {
                for (i, item) in self.search_results.iter().take(50).enumerate() {
                    let selected = i == self.launcher_cursor;
                    let icon = if item.is_dir { "📁" } else { "📄" };
                    let text = format!("{icon}  {}   —   {}", item.name, item.parent_display);
                    let r = ui.selectable_label(selected, text);
                    if r.clicked() {
                        self.launcher_cursor = i;
                    }
                    if r.double_clicked() {
                        self.launcher_cursor = i;
                        open_selected = true;
                    }
                }
            });
        });

        if open_selected && !self.search_results.is_empty() {
            let idx = self.launcher_cursor.min(self.search_results.len() - 1);
            let item = self.search_results[idx].clone();
            if item.is_dir {
                self.clear_search();
                self.tabs[self.active_tab].navigate_to(item.path, self.sort_col, self.sort_asc);
                self.toggle_launcher_mode(ctx);
            } else if let Err(e) = open_item(&item.path) {
                self.status_message = format!("Erreur ouverture : {e}");
            }
        }
    }

    fn set_selected(&mut self, path: PathBuf, ctx: &egui::Context) {
        if self.selected_path.as_ref() == Some(&path) {
            return;
        }
        // Release previous image texture & bytes from egui's FileLoader cache to prevent leaks.
        if let Some(PreviewContent::Image { ref uri }) = self.preview_content {
            ctx.forget_image(uri);
        }

        self.selected_path = Some(path.clone());
        self.selected_meta = None;
        self.preview_content = Some(PreviewContent::Loading);
        self.preview_gen = self.preview_gen.wrapping_add(1);
        let gen_id = self.preview_gen;

        let (tx, rx) = unbounded();
        self.preview_rx = Some(rx);
        let ctx_clone = ctx.clone();

        std::thread::spawn(move || {
            let (meta, content) = load_preview_blocking(&path);
            let _ = tx.send(PreviewLoadResult {
                gen_id,
                path,
                meta,
                content,
            });
            ctx_clone.request_repaint();
        });
    }

    fn column_header_label(&self, col: SortColumn, base: &str) -> String {
        if self.sort_col == col {
            let arrow = if self.sort_asc { "▲" } else { "▼" };
            format!("{base} {arrow}")
        } else {
            base.to_string()
        }
    }
}

fn load_preview_blocking(path: &Path) -> (Option<SelectedMeta>, PreviewContent) {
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

    if buf.contains(&0) {
        return (Some(meta), PreviewContent::Binary);
    }

    let text = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(err) => {
            // If truncated right in the middle of a multi-byte UTF-8 sequence, trim up to 3 bytes
            let valid_up_to = err.utf8_error().valid_up_to();
            let bytes = err.into_bytes();
            if truncated && bytes.len().saturating_sub(valid_up_to) <= 3 {
                String::from_utf8_lossy(&bytes[..valid_up_to]).into_owned()
            } else {
                String::from_utf8_lossy(&bytes).into_owned()
            }
        }
    };

    (Some(meta), PreviewContent::Text { text, truncated })
}

impl eframe::App for HyperExplorerApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.shutdown.store(true, Ordering::Relaxed);
        self.search_cancel.store(true, Ordering::Relaxed);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_async_results(ctx);
        self.handle_shortcuts(ctx);

        if self.launcher_mode {
            self.render_launcher_ui(ctx);
            return;
        }

        // Top Bar: Tabs + Navigation + Search
        egui::TopBottomPanel::top("top_panel").show(ctx, |ui| {
            // Tab strip
            ui.horizontal(|ui| {
                let mut close_idx = None;
                for i in 0..self.tabs.len() {
                    let selected = i == self.active_tab;
                    let label = format!("📁 {}", self.tabs[i].title);
                    if ui.selectable_label(selected, label).clicked() {
                        self.active_tab = i;
                    }
                    if self.tabs.len() > 1 && ui.small_button("×").clicked() {
                        close_idx = Some(i);
                    }
                }
                if let Some(idx) = close_idx {
                    self.close_tab(idx);
                }
                if ui
                    .small_button("＋")
                    .on_hover_text("Nouvel onglet (Ctrl+T)")
                    .clicked()
                {
                    let dir = self.tabs[self.active_tab].current_dir.clone();
                    self.tabs
                        .push(TabState::new(dir, self.sort_col, self.sort_asc));
                    self.active_tab = self.tabs.len() - 1;
                }
            });

            ui.separator();

            // Navigation & Search bar
            ui.horizontal(|ui| {
                let sort_col = self.sort_col;
                let sort_asc = self.sort_asc;
                let mut refresh_drives = false;
                {
                    let tab = &mut self.tabs[self.active_tab];
                    if ui
                        .add_enabled(!tab.history_back.is_empty(), egui::Button::new("⬅"))
                        .on_hover_text("Précédent (Alt+Gauche)")
                        .clicked()
                    {
                        tab.go_back(sort_col, sort_asc);
                    }
                    if ui
                        .add_enabled(!tab.history_forward.is_empty(), egui::Button::new("➡"))
                        .on_hover_text("Suivant (Alt+Droite)")
                        .clicked()
                    {
                        tab.go_forward(sort_col, sort_asc);
                    }
                    if ui
                        .button("⬆")
                        .on_hover_text("Dossier parent (Alt+Haut)")
                        .clicked()
                    {
                        tab.go_up(sort_col, sort_asc);
                    }
                    if ui.button("🔄").on_hover_text("Actualiser (F5)").clicked() {
                        tab.refresh_dir(sort_col, sort_asc);
                        refresh_drives = true;
                    }
                    if ui.button("📁+").on_hover_text("Nouveau dossier").clicked() {
                        self.creating_folder = true;
                        self.new_folder_buffer = "Nouveau dossier".to_string();
                        self.new_folder_focus_needed = true;
                    }

                    // Address bar
                    let addr_resp = ui.add(
                        egui::TextEdit::singleline(&mut tab.address_input)
                            .desired_width((ui.available_width() * 0.38).max(120.0)),
                    );
                    if self.focus_address_requested {
                        addr_resp.request_focus();
                        self.focus_address_requested = false;
                    }
                    if addr_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        let p = PathBuf::from(tab.address_input.trim());
                        if !tab.navigate_to(p, sort_col, sort_asc) {
                            self.status_message = tab.last_error.clone().unwrap_or_default();
                        }
                    }
                }
                if refresh_drives {
                    self.drives = list_drives();
                }

                ui.separator();

                // Search mode toggle
                let mode_label = match self.search_mode {
                    SearchMode::Filename => "🔍 Nom",
                    SearchMode::Content => "📄 Contenu",
                };
                if ui
                    .button(mode_label)
                    .on_hover_text(
                        "Basculer entre recherche par nom (index) et contenu (full-text)",
                    )
                    .clicked()
                {
                    self.search_mode = match self.search_mode {
                        SearchMode::Filename => SearchMode::Content,
                        SearchMode::Content => SearchMode::Filename,
                    };
                    if !self.search_query.is_empty() {
                        self.trigger_search(ctx);
                    }
                }

                let search_width = (ui.available_width() - 165.0).max(120.0);
                let search_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.search_query)
                        .hint_text(
                            "Rechercher (ext:rs, size:>10mb, dm:today, path:src, /regex/)...",
                        )
                        .desired_width(search_width),
                );
                if self.focus_search_requested {
                    search_resp.request_focus();
                    self.focus_search_requested = false;
                }
                if search_resp.changed() {
                    self.trigger_search(ctx);
                }

                if !self.search_query.is_empty() && ui.button("✕").clicked() {
                    self.clear_search();
                }

                if ui
                    .selectable_label(self.preview_visible, "👁 Aperçu")
                    .clicked()
                {
                    self.preview_visible = !self.preview_visible;
                }
                if ui
                    .button("⚡ Launcher")
                    .on_hover_text("Mode Launcher rapide (Ctrl+K)")
                    .clicked()
                {
                    self.toggle_launcher_mode(ctx);
                }
            });
        });

        // Left Sidebar: Cached Quick Access & Drives (zero per-frame disk I/O)
        egui::SidePanel::left("sidebar")
            .resizable(true)
            .default_width(190.0)
            .show(ctx, |ui| {
                ui.heading("Accès rapide");
                let mut sidebar_nav: Option<PathBuf> = None;
                for (label, target) in &self.quick_access {
                    let active = self.tabs[self.active_tab].current_dir == *target;
                    if ui.selectable_label(active, *label).clicked() {
                        sidebar_nav = Some(target.clone());
                    }
                }

                ui.separator();
                ui.heading("Disques");
                for drive in &self.drives {
                    let target = PathBuf::from(drive);
                    let active = self.tabs[self.active_tab].current_dir == target;
                    if ui.selectable_label(active, format!("💾 {drive}")).clicked() {
                        sidebar_nav = Some(target);
                    }
                }

                if let Some(target) = sidebar_nav {
                    self.clear_search();
                    self.tabs[self.active_tab].navigate_to(target, self.sort_col, self.sort_asc);
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    let status = self
                        .index_status
                        .read()
                        .unwrap_or_else(|e| e.into_inner())
                        .clone();
                    match status {
                        IndexStatus::Loading => {
                            ui.label("⏳ Indexation en cours...");
                        }
                        IndexStatus::NtfsLive(n) => {
                            ui.colored_label(
                                egui::Color32::LIGHT_GREEN,
                                format!("⚡ NTFS Live : {n} fichiers"),
                            );
                        }
                        IndexStatus::Fallback(n) => {
                            ui.colored_label(
                                egui::Color32::LIGHT_BLUE,
                                format!("📂 Index local : {n} fichiers"),
                            );
                        }
                    }
                });
            });

        // Right Preview Panel (100% cached / async — zero per-frame filesystem syscalls)
        if self.preview_visible {
            egui::SidePanel::right("preview_panel")
                .resizable(true)
                .default_width(280.0)
                .show(ctx, |ui| {
                    ui.heading("Aperçu");
                    ui.separator();
                    if let Some(ref path) = self.selected_path {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| path.to_string_lossy().to_string());
                        ui.strong(&name);
                        ui.label(path.to_string_lossy().as_ref());
                        if let Some(ref meta) = self.selected_meta {
                            if meta.is_dir {
                                ui.label("Type : Dossier");
                            } else {
                                ui.label(format!("Taille : {}", format_size(meta.size)));
                            }
                            if meta.modified > 0 {
                                if let Some(dt) = DateTime::from_timestamp(meta.modified, 0) {
                                    let local: DateTime<Local> = dt.into();
                                    ui.label(format!(
                                        "Modifié : {}",
                                        local.format("%Y-%m-%d %H:%M")
                                    ));
                                }
                            }
                        }
                        ui.separator();

                        match &self.preview_content {
                            Some(PreviewContent::Loading) => {
                                ui.label("⏳ Chargement de l'aperçu...");
                            }
                            Some(PreviewContent::Directory) => {
                                ui.label("Double-cliquez pour ouvrir le dossier.");
                            }
                            Some(PreviewContent::Image { uri }) => {
                                ui.add(
                                    egui::Image::new(uri.as_str())
                                        .max_width(ui.available_width())
                                        .max_height(320.0),
                                );
                            }
                            Some(PreviewContent::TooLargeImage(sz)) => {
                                ui.label(format!(
                                    "Image trop volumineuse ({}) pour l'aperçu automatique.",
                                    format_size(*sz)
                                ));
                            }
                            Some(PreviewContent::Text { text, truncated }) => {
                                if *truncated {
                                    ui.colored_label(
                                        egui::Color32::GRAY,
                                        "Aperçu tronqué aux premiers 64 Ko.",
                                    );
                                }
                                egui::ScrollArea::both().show(ui, |ui| {
                                    ui.add(
                                        egui::TextEdit::multiline(&mut text.as_str())
                                            .font(egui::TextStyle::Monospace)
                                            .desired_width(f32::INFINITY),
                                    );
                                });
                            }
                            Some(PreviewContent::Binary) => {
                                ui.label("Fichier binaire (pas d'aperçu texte).");
                            }
                            Some(PreviewContent::Unavailable(msg)) => {
                                ui.colored_label(egui::Color32::GRAY, msg);
                            }
                            None => {}
                        }
                    } else {
                        ui.label("Sélectionnez un fichier pour afficher son aperçu.");
                    }
                });
        }

        // Bottom Status Bar
        egui::TopBottomPanel::bottom("status_bar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if !self.search_query.is_empty() {
                    let searching_dot = if self.content_result_rx.is_some()
                        || self.pending_content_search.is_some()
                    {
                        " (en cours...)"
                    } else {
                        ""
                    };
                    ui.label(format!(
                        "{} résultats ({:.2} ms){searching_dot}",
                        self.search_results.len(),
                        self.last_search_ms
                    ));
                } else {
                    ui.label(format!(
                        "{} éléments",
                        self.tabs[self.active_tab].dir_entries.len()
                    ));
                }

                if let Some((clip, is_cut)) = self.clipboard.clone() {
                    ui.separator();
                    ui.label(format!(
                        "{} : {} élément(s)",
                        if is_cut { "Couper" } else { "Copier" },
                        clip.len()
                    ));
                    if ui
                        .add_enabled(
                            self.file_op_rx.is_none(),
                            egui::Button::new("📋 Coller ici"),
                        )
                        .clicked()
                    {
                        let dest = self.tabs[self.active_tab].current_dir.clone();
                        self.spawn_paste_async(clip, dest, is_cut, ctx);
                    }
                }

                if !self.status_message.is_empty() {
                    ui.separator();
                    ui.colored_label(egui::Color32::YELLOW, &self.status_message);
                }
            });
        });

        // Inline Rename Modal (validated against path traversal & accidental overwrites)
        if let Some(renaming) = self.renaming_path.clone() {
            egui::Window::new("Renommer")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(format!("Ancien nom : {}", renaming.display()));
                    let resp = ui.text_edit_singleline(&mut self.rename_buffer);
                    if self.rename_focus_needed {
                        resp.request_focus();
                        self.rename_focus_needed = false;
                    }
                    ui.horizontal(|ui| {
                        let submit = ui.button("Valider").clicked()
                            || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                            || (resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                        if submit {
                            match validate_new_filename(&self.rename_buffer) {
                                Ok(valid_name) => {
                                    if let Some(parent) = renaming.parent() {
                                        let new_path = parent.join(valid_name);
                                        let case_only_rename = renaming
                                            .file_name()
                                            .and_then(|n| n.to_str())
                                            .is_some_and(|old| {
                                                old.eq_ignore_ascii_case(valid_name)
                                            });
                                        if new_path.exists() && !case_only_rename {
                                            self.status_message = format!(
                                                "Erreur renommage : '{valid_name}' existe déjà."
                                            );
                                        } else if let Err(e) = std::fs::rename(&renaming, &new_path)
                                        {
                                            self.status_message = format!("Erreur renommage : {e}");
                                        } else {
                                            if self.selected_path.as_ref() == Some(&renaming) {
                                                self.set_selected(new_path, ctx);
                                            }
                                            self.status_message.clear();
                                            self.tabs[self.active_tab]
                                                .refresh_dir(self.sort_col, self.sort_asc);
                                            self.renaming_path = None;
                                        }
                                    }
                                }
                                Err(e) => {
                                    self.status_message = format!("Nom invalide : {e}");
                                }
                            }
                        }
                        if ui.button("Annuler").clicked() {
                            self.renaming_path = None;
                        }
                    });
                });
        }

        // New Folder Modal
        if self.creating_folder {
            egui::Window::new("Nouveau dossier")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    let resp = ui.text_edit_singleline(&mut self.new_folder_buffer);
                    if self.new_folder_focus_needed {
                        resp.request_focus();
                        self.new_folder_focus_needed = false;
                    }
                    ui.horizontal(|ui| {
                        let submit = ui.button("Créer").clicked()
                            || (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                            || (resp.has_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                        if submit {
                            match validate_new_filename(&self.new_folder_buffer) {
                                Ok(valid_name) => {
                                    let dest =
                                        self.tabs[self.active_tab].current_dir.join(valid_name);
                                    if let Err(e) = std::fs::create_dir(&dest) {
                                        self.status_message =
                                            format!("Erreur création dossier : {e}");
                                    } else {
                                        self.status_message.clear();
                                        self.tabs[self.active_tab]
                                            .refresh_dir(self.sort_col, self.sort_asc);
                                        self.creating_folder = false;
                                    }
                                }
                                Err(e) => {
                                    self.status_message = format!("Nom invalide : {e}");
                                }
                            }
                        }
                        if ui.button("Annuler").clicked() {
                            self.creating_folder = false;
                        }
                    });
                });
        }

        // Center Virtualized File Table
        egui::CentralPanel::default().show(ctx, |ui| {
            let is_searching = !self.search_query.trim().is_empty();
            if !is_searching {
                if let Some(ref err) = self.tabs[self.active_tab].last_error {
                    ui.colored_label(egui::Color32::LIGHT_RED, format!("⚠ {err}"));
                }
            }

            let rows_len = if is_searching {
                self.search_results.len()
            } else {
                self.tabs[self.active_tab].dir_entries.len()
            };

            let mut nav_target: Option<PathBuf> = None;
            let mut open_target: Option<PathBuf> = None;
            let mut selected_clicked: Option<PathBuf> = None;
            let mut context_action: Option<(&str, PathBuf)> = None;
            let mut sort_clicked: Option<SortColumn> = None;

            let name_hdr = self.column_header_label(SortColumn::Name, "Nom");
            let path_hdr = self.column_header_label(
                SortColumn::Path,
                if self.search_mode == SearchMode::Content && is_searching {
                    "Extrait / Chemin"
                } else {
                    "Chemin"
                },
            );
            let size_hdr = self.column_header_label(SortColumn::Size, "Taille");
            let mod_hdr = self.column_header_label(SortColumn::Modified, "Modifié");

            let available_h = ui.available_height();
            TableBuilder::new(ui)
                .striped(true)
                .resizable(true)
                .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                .column(Column::initial(260.0).at_least(120.0))
                .column(Column::initial(320.0).at_least(120.0))
                .column(Column::initial(90.0).at_least(60.0))
                .column(Column::remainder().at_least(120.0))
                .min_scrolled_height(available_h)
                .header(22.0, |mut header| {
                    header.col(|ui| {
                        if ui
                            .selectable_label(false, egui::RichText::new(&name_hdr).strong())
                            .clicked()
                        {
                            sort_clicked = Some(SortColumn::Name);
                        }
                    });
                    header.col(|ui| {
                        if ui
                            .selectable_label(false, egui::RichText::new(&path_hdr).strong())
                            .clicked()
                        {
                            sort_clicked = Some(SortColumn::Path);
                        }
                    });
                    header.col(|ui| {
                        if ui
                            .selectable_label(false, egui::RichText::new(&size_hdr).strong())
                            .clicked()
                        {
                            sort_clicked = Some(SortColumn::Size);
                        }
                    });
                    header.col(|ui| {
                        if ui
                            .selectable_label(false, egui::RichText::new(&mod_hdr).strong())
                            .clicked()
                        {
                            sort_clicked = Some(SortColumn::Modified);
                        }
                    });
                })
                .body(|body| {
                    body.rows(22.0, rows_len, |mut row| {
                        let idx = row.index();
                        let item = if is_searching {
                            &self.search_results[idx]
                        } else {
                            &self.tabs[self.active_tab].dir_entries[idx]
                        };
                        let is_selected = self.selected_path.as_ref() == Some(&item.path);
                        let icon = if item.is_dir { "📁" } else { "📄" };

                        row.set_selected(is_selected);

                        let mut handle_resp = |resp: egui::Response| {
                            if resp.clicked() {
                                selected_clicked = Some(item.path.clone());
                            }
                            if resp.double_clicked() {
                                if item.is_dir {
                                    nav_target = Some(item.path.clone());
                                } else {
                                    open_target = Some(item.path.clone());
                                }
                            }
                            resp.context_menu(|ui| {
                                if ui.button("Ouvrir").clicked() {
                                    context_action = Some(("open", item.path.clone()));
                                    ui.close_menu();
                                }
                                if ui.button("Révéler dans l'Explorateur").clicked() {
                                    context_action = Some(("reveal", item.path.clone()));
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui.button("Copier (Ctrl+C)").clicked() {
                                    context_action = Some(("copy", item.path.clone()));
                                    ui.close_menu();
                                }
                                if ui.button("Couper (Ctrl+X)").clicked() {
                                    context_action = Some(("cut", item.path.clone()));
                                    ui.close_menu();
                                }
                                if ui.button("Renommer (F2)").clicked() {
                                    context_action = Some(("rename", item.path.clone()));
                                    ui.close_menu();
                                }
                                if ui.button("Copier le chemin").clicked() {
                                    ui.ctx().copy_text(item.path.to_string_lossy().to_string());
                                    ui.close_menu();
                                }
                                ui.separator();
                                if ui.button("🗑 Supprimer (Corbeille)").clicked() {
                                    context_action = Some(("delete", item.path.clone()));
                                    ui.close_menu();
                                }
                            });
                        };

                        let (_, r1) = row.col(|ui| {
                            ui.label(format!("{icon} {}", item.name));
                        });
                        handle_resp(r1);

                        let (_, r2) = row.col(|ui| {
                            if let (Some(line), Some(ref snip)) = (item.line_number, &item.snippet)
                            {
                                ui.label(format!("L{line}: {snip}"));
                            } else {
                                ui.label(&item.parent_display);
                            }
                        });
                        handle_resp(r2);

                        let (_, r3) = row.col(|ui| {
                            if !item.is_dir && item.size > 0 {
                                ui.label(format_size(item.size));
                            }
                        });
                        handle_resp(r3);

                        let (_, r4) = row.col(|ui| {
                            if item.modified > 0 {
                                if let Some(dt) = DateTime::from_timestamp(item.modified, 0) {
                                    let local: DateTime<Local> = dt.into();
                                    ui.label(local.format("%Y-%m-%d %H:%M").to_string());
                                }
                            }
                        });
                        handle_resp(r4);
                    });
                });

            if let Some(col) = sort_clicked {
                self.toggle_sort(col);
            }
            if let Some(p) = selected_clicked {
                self.set_selected(p, ctx);
            }
            if let Some(dir) = nav_target {
                self.clear_search();
                self.tabs[self.active_tab].navigate_to(dir, self.sort_col, self.sort_asc);
            }
            if let Some(file) = open_target {
                if let Err(e) = open_item(&file) {
                    self.status_message = format!("Erreur ouverture : {e}");
                }
            }
            if let Some((action, path)) = context_action {
                match action {
                    "open" => {
                        if path.is_dir() {
                            self.clear_search();
                            self.tabs[self.active_tab].navigate_to(
                                path,
                                self.sort_col,
                                self.sort_asc,
                            );
                        } else if let Err(e) = open_item(&path) {
                            self.status_message = format!("Erreur ouverture : {e}");
                        }
                    }
                    "reveal" => {
                        if let Err(e) = reveal_in_windows_explorer(&path) {
                            self.status_message = format!("Erreur Explorateur : {e}");
                        }
                    }
                    "copy" => self.clipboard = Some((vec![path], false)),
                    "cut" => self.clipboard = Some((vec![path], true)),
                    "rename" => self.begin_rename(path),
                    "delete" if self.file_op_rx.is_none() => {
                        self.spawn_delete_async(vec![path], ctx);
                    }
                    _ => {}
                }
            }
        });
    }
}

/// Breadth-first file collector that never follows symlinks or NTFS directory junctions
/// (preventing infinite loops on `Application Data` / `Local Settings` junctions) and skips
/// massive build/VCS folders unless searched directly.
fn collect_files_bfs(dir: &Path, out: &mut Vec<PathBuf>, limit: usize, cancel: &AtomicBool) {
    let mut queue = VecDeque::new();
    queue.push_back(dir.to_path_buf());

    while let Some(cur) = queue.pop_front() {
        if cancel.load(Ordering::Relaxed) || out.len() >= limit {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            if cancel.load(Ordering::Relaxed) || out.len() >= limit {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            // Never follow symlinks or Windows directory junctions.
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

fn format_size(bytes: u64) -> String {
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

fn is_image_ext(path: &Path) -> bool {
    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "gif" | "webp" | "bmp" | "ico"
    )
}
