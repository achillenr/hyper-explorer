use crate::pipe_client::{start_index_sync, IndexStatus};
use crate::prefs::UserPrefs;
use crate::shell::{
    copy_or_move_items, delete_to_recycle_bin, list_drives, open_item, rename_no_replace,
    reveal_in_windows_explorer, validate_new_filename,
};
use crate::workers::{
    collect_files_bfs, format_size, sort_rows, DirLoadWorker, DisplayRow, NameSearchWorker,
    PreviewContent, PreviewWorker, SelectedMeta, SortColumn,
};
use chrono::{DateTime, Local};
use content_search::{search_file_contents, ContentMatch};
use crossbeam_channel::{unbounded, Receiver, TryRecvError};
use eframe::egui;
use egui_extras::{Column, TableBuilder};
use indexer_core::ArenaIndex;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

const CONTENT_DEBOUNCE: Duration = Duration::from_millis(150);
const AUTO_REFRESH_THROTTLE: Duration = Duration::from_millis(1500);
const MAX_HISTORY_LEN: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Filename,
    Content,
}

struct FileOpOutcome {
    message: String,
    clear_clipboard: bool,
    refresh_dir: bool,
    deleted_paths: Vec<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct TabState {
    pub id: u64,
    pub title: String,
    pub current_dir: PathBuf,
    pub address_input: String,
    pub history_back: Vec<PathBuf>,
    pub history_forward: Vec<PathBuf>,
    pub dir_entries: Vec<DisplayRow>,
    pub loading: bool,
    pub load_gen: u64,
    pub last_error: Option<String>,
}

impl TabState {
    pub fn new(id: u64, dir: PathBuf) -> Self {
        let title = dir_title(&dir);
        let address_input = dir.to_string_lossy().to_string();
        Self {
            id,
            title,
            current_dir: dir,
            address_input,
            history_back: Vec::new(),
            history_forward: Vec::new(),
            dir_entries: Vec::new(),
            loading: true,
            load_gen: 0,
            last_error: None,
        }
    }

    fn set_dir(&mut self, dir: PathBuf) {
        self.title = dir_title(&dir);
        self.address_input = dir.to_string_lossy().to_string();
        self.current_dir = dir;
        self.loading = true;
        self.last_error = None;
    }

    pub fn navigate_to(&mut self, dir: PathBuf) -> bool {
        if dir == self.current_dir {
            return false;
        }
        if !dir.is_dir() {
            self.last_error = Some(format!("Dossier introuvable : {}", dir.display()));
            return false;
        }
        if self.history_back.len() >= MAX_HISTORY_LEN {
            self.history_back.remove(0);
        }
        self.history_back.push(self.current_dir.clone());
        self.history_forward.clear();
        self.set_dir(dir);
        true
    }

    pub fn go_back(&mut self) -> bool {
        if let Some(prev) = self.history_back.pop() {
            if self.history_forward.len() >= MAX_HISTORY_LEN {
                self.history_forward.remove(0);
            }
            self.history_forward.push(self.current_dir.clone());
            self.set_dir(prev);
            true
        } else {
            false
        }
    }

    pub fn go_forward(&mut self) -> bool {
        if let Some(next) = self.history_forward.pop() {
            self.history_back.push(self.current_dir.clone());
            self.set_dir(next);
            true
        } else {
            false
        }
    }

    pub fn go_up(&mut self) -> bool {
        if let Some(parent) = self.current_dir.parent() {
            self.navigate_to(parent.to_path_buf())
        } else {
            false
        }
    }
}

fn dir_title(dir: &Path) -> String {
    dir.file_name()
        .map(|n| n.to_string_lossy().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| dir.to_string_lossy().to_string())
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
    index_status: Arc<RwLock<IndexStatus>>,
    index_version: Arc<AtomicU64>,
    seen_index_version: u64,
    meta_version: Arc<AtomicU64>,
    seen_meta_version: u64,
    last_meta_research: Instant,
    last_auto_refresh: Instant,
    shutdown: Arc<AtomicBool>,

    // Bounded persistent background workers (zero thread storms)
    name_search_worker: NameSearchWorker,
    preview_worker: PreviewWorker,
    dir_load_worker: DirLoadWorker,
    dir_load_gen: u64,
    next_tab_id: u64,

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
    content_result_rx: Option<(u64, Instant, Receiver<ContentMatch>)>,
    pending_content_search: Option<Instant>,

    // Selection & Async Preview
    selected_path: Option<PathBuf>,
    selected_paths: Vec<PathBuf>,
    selection_anchor: Option<usize>,
    selected_meta: Option<SelectedMeta>,
    preview_visible: bool,
    preview_content: Option<PreviewContent>,
    preview_gen: u64,
    last_window_size: [f32; 2],

    // Clipboard, Async File Ops, Rename & New Folder
    clipboard: Option<(Vec<PathBuf>, bool)>,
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
    pub fn new(cc: &eframe::CreationContext<'_>, launcher_mode: bool, prefs: UserPrefs) -> Self {
        let shared_index = Arc::new(RwLock::new(ArenaIndex::new()));
        let index_status = Arc::new(RwLock::new(IndexStatus::Loading));
        let index_version = Arc::new(AtomicU64::new(0));
        let meta_version = Arc::new(AtomicU64::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));

        start_index_sync(
            shared_index.clone(),
            index_status.clone(),
            index_version.clone(),
            meta_version.clone(),
            shutdown.clone(),
            cc.egui_ctx.clone(),
        );

        let name_search_worker = NameSearchWorker::spawn(shared_index, cc.egui_ctx.clone());
        let preview_worker = PreviewWorker::spawn(cc.egui_ctx.clone());
        let dir_load_worker = DirLoadWorker::spawn(cc.egui_ctx.clone());

        let start_dir = std::env::var("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("C:\\"));

        let sort_col = prefs.sort_col;
        let sort_asc = prefs.sort_asc;
        let first_tab = TabState::new(1, start_dir.clone());
        dir_load_worker.submit(1, 1, start_dir, sort_col, sort_asc);

        Self {
            index_status,
            index_version,
            seen_index_version: 0,
            meta_version,
            seen_meta_version: 0,
            last_meta_research: Instant::now(),
            last_auto_refresh: Instant::now(),
            shutdown,
            name_search_worker,
            preview_worker,
            dir_load_worker,
            dir_load_gen: 1,
            next_tab_id: 2,
            quick_access: detect_quick_access_dirs(),
            drives: list_drives(),
            tabs: vec![first_tab],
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
            content_result_rx: None,
            pending_content_search: None,
            selected_path: None,
            selected_paths: Vec::new(),
            selection_anchor: None,
            selected_meta: None,
            preview_visible: prefs.preview_visible,
            preview_content: None,
            preview_gen: 0,
            last_window_size: [prefs.window_width, prefs.window_height],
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

    fn request_active_tab_reload(&mut self) {
        self.dir_load_gen = self.dir_load_gen.wrapping_add(1);
        let tab = &mut self.tabs[self.active_tab];
        tab.loading = true;
        tab.load_gen = self.dir_load_gen;
        tab.last_error = None;
        self.dir_load_worker.submit(
            self.dir_load_gen,
            tab.id,
            tab.current_dir.clone(),
            self.sort_col,
            self.sort_asc,
        );
    }

    fn navigate_active_tab(&mut self, dir: PathBuf) {
        if self.tabs[self.active_tab].navigate_to(dir) {
            self.request_active_tab_reload();
        } else if let Some(ref err) = self.tabs[self.active_tab].last_error {
            self.status_message = err.clone();
        }
    }

    fn open_new_tab(&mut self, dir: PathBuf) {
        let id = self.next_tab_id;
        self.next_tab_id = self.next_tab_id.wrapping_add(1);
        self.tabs.push(TabState::new(id, dir));
        self.active_tab = self.tabs.len() - 1;
        self.request_active_tab_reload();
    }

    fn clear_preview_image(&mut self, ctx: &egui::Context) {
        if let Some(PreviewContent::Image { ref uri }) = self.preview_content {
            ctx.forget_image(uri);
        }
    }

    fn clear_search(&mut self) {
        self.search_cancel.store(true, Ordering::Release);
        self.search_cancel = Arc::new(AtomicBool::new(false));
        self.search_gen = self.search_gen.wrapping_add(1);
        self.search_query.clear();
        self.search_results.clear();
        self.content_result_rx = None;
        self.pending_content_search = None;
        self.last_search_ms = 0.0;
    }

    fn trigger_search(&mut self, ctx: &egui::Context) {
        self.search_cancel.store(true, Ordering::Release);
        self.search_cancel = Arc::new(AtomicBool::new(false));
        self.search_gen = self.search_gen.wrapping_add(1);
        self.search_results.clear();
        self.content_result_rx = None;
        self.pending_content_search = None;

        let query = self.search_query.trim().to_string();
        if query.is_empty() {
            return;
        }

        match self.search_mode {
            SearchMode::Filename => {
                self.name_search_worker
                    .submit(self.search_gen, query, self.search_cancel.clone());
            }
            SearchMode::Content => {
                self.pending_content_search = Some(Instant::now() + CONTENT_DEBOUNCE);
                ctx.request_repaint_after(CONTENT_DEBOUNCE);
            }
        }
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
            if !cancel.load(Ordering::Acquire) {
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

        // 2. React to live background index updates (snapshot / USN deltas)
        let cur_ver = self.index_version.load(Ordering::Acquire);
        if cur_ver != self.seen_index_version {
            self.seen_index_version = cur_ver;
            if self.search_mode == SearchMode::Filename && !self.search_query.trim().is_empty() {
                self.trigger_search(ctx);
            } else if !self.launcher_mode
                && self.last_auto_refresh.elapsed() >= AUTO_REFRESH_THROTTLE
            {
                self.last_auto_refresh = Instant::now();
                self.request_active_tab_reload();
            }
        }

        // 2b. Re-run active `size:`/`dm:` filename queries (throttled) when MFT metadata batches arrive
        let cur_meta = self.meta_version.load(Ordering::Acquire);
        if cur_meta != self.seen_meta_version
            && self.last_meta_research.elapsed() >= AUTO_REFRESH_THROTTLE
        {
            self.seen_meta_version = cur_meta;
            let q_lower = self.search_query.to_ascii_lowercase();
            if self.search_mode == SearchMode::Filename
                && (q_lower.contains("size:") || q_lower.contains("dm:"))
            {
                self.last_meta_research = Instant::now();
                self.trigger_search(ctx);
            }
        }

        // 3. Async directory loads
        while let Ok(res) = self.dir_load_worker.rx.try_recv() {
            if let Some(tab) = self.tabs.iter_mut().find(|t| t.id == res.tab_id) {
                if tab.current_dir == res.dir && res.gen_id >= tab.load_gen {
                    tab.loading = false;
                    match res.result {
                        Ok(rows) => {
                            tab.dir_entries = rows;
                            tab.last_error = None;
                        }
                        Err(err) => {
                            tab.dir_entries.clear();
                            tab.last_error = Some(err);
                        }
                    }
                }
            }
        }

        // 4. Filename search results
        while let Ok(res) = self.name_search_worker.rx.try_recv() {
            if res.gen_id == self.search_gen {
                self.search_results = res.rows;
                self.last_search_ms = res.elapsed_ms;
            }
        }

        // 5. Streaming content search results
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

        // 6. Async preview results
        while let Ok(res) = self.preview_worker.rx.try_recv() {
            if res.gen_id == self.preview_gen && self.selected_path.as_ref() == Some(&res.path) {
                self.selected_meta = res.meta;
                self.preview_content = Some(res.content);
            }
        }

        // 7. Async shell file operations (copy/move/delete)
        let mut op_outcome = None;
        let mut op_done = false;
        if let Some(ref rx) = self.file_op_rx {
            match rx.try_recv() {
                Ok(outcome) => {
                    op_outcome = Some(outcome);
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
        if let Some(outcome) = op_outcome {
            self.status_message = outcome.message;
            if outcome.clear_clipboard {
                self.clipboard = None;
            }
            if !outcome.deleted_paths.is_empty() {
                self.search_results
                    .retain(|r| !outcome.deleted_paths.iter().any(|d| d == &r.path));
                self.selected_paths
                    .retain(|p| !outcome.deleted_paths.iter().any(|d| d == p));
                if self
                    .selected_path
                    .as_ref()
                    .is_some_and(|sel| outcome.deleted_paths.iter().any(|d| d == sel))
                {
                    self.clear_preview_image(ctx);
                    self.selected_path = None;
                    self.selected_meta = None;
                    self.preview_content = None;
                }
            }
            if outcome.refresh_dir {
                self.request_active_tab_reload();
            }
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
                    deleted_paths: Vec::new(),
                },
                Ok(false) => FileOpOutcome {
                    message: format!("{} élément(s) déplacé(s) vers la Corbeille.", paths.len()),
                    clear_clipboard: false,
                    refresh_dir: true,
                    deleted_paths: paths,
                },
                Err(e) => FileOpOutcome {
                    message: format!("Erreur suppression : {e}"),
                    clear_clipboard: false,
                    refresh_dir: true,
                    deleted_paths: Vec::new(),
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
                    deleted_paths: Vec::new(),
                },
                Ok(false) => FileOpOutcome {
                    message: if is_cut {
                        format!("{} élément(s) déplacé(s).", src.len())
                    } else {
                        format!("{} élément(s) copié(s).", src.len())
                    },
                    clear_clipboard: is_cut,
                    refresh_dir: true,
                    deleted_paths: Vec::new(),
                },
                Err(e) => FileOpOutcome {
                    message: format!("Erreur : {e}"),
                    clear_clipboard: false,
                    refresh_dir: true,
                    deleted_paths: Vec::new(),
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
            self.open_new_tab(dir);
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
            } else {
                let tab = &mut self.tabs[self.active_tab];
                tab.address_input = tab.current_dir.to_string_lossy().to_string();
            }
        }

        if self.launcher_mode || editing_text {
            return;
        }

        if ctx.input(|i| i.key_pressed(egui::Key::F5)) {
            self.drives = list_drives();
            self.request_active_tab_reload();
        }
        if ctx.input(|i| i.modifiers.alt && i.key_pressed(egui::Key::ArrowLeft))
            && self.tabs[self.active_tab].go_back()
        {
            self.request_active_tab_reload();
        }
        if ctx.input(|i| i.modifiers.alt && i.key_pressed(egui::Key::ArrowRight))
            && self.tabs[self.active_tab].go_forward()
        {
            self.request_active_tab_reload();
        }
        if ctx.input(|i| i.modifiers.alt && i.key_pressed(egui::Key::ArrowUp))
            && self.tabs[self.active_tab].go_up()
        {
            self.request_active_tab_reload();
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Backspace)) && self.tabs[self.active_tab].go_up()
        {
            self.request_active_tab_reload();
        }
        // Keyboard table navigation (ArrowUp / ArrowDown / Enter)
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) {
            self.move_table_selection(1, ctx);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
            self.move_table_selection(-1, ctx);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Enter)) {
            if let Some(path) = self.selected_path.clone() {
                if path.is_dir() {
                    self.clear_search();
                    self.navigate_active_tab(path);
                } else if let Err(e) = open_item(&path) {
                    self.status_message = format!("Erreur ouverture : {e}");
                }
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::F2)) {
            if let Some(path) = self.selected_path.clone() {
                self.begin_rename(path);
            }
        }
        if ctx.input(|i| i.key_pressed(egui::Key::Delete)) && self.file_op_rx.is_none() {
            let targets = self.active_selection_list();
            if !targets.is_empty() {
                self.spawn_delete_async(targets, ctx);
            }
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::C)) {
            let targets = self.active_selection_list();
            if !targets.is_empty() {
                self.clipboard = Some((targets, false));
            }
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::X)) {
            let targets = self.active_selection_list();
            if !targets.is_empty() {
                self.clipboard = Some((targets, true));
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

    fn save_prefs(&self) {
        UserPrefs {
            preview_visible: self.preview_visible,
            sort_col: self.sort_col,
            sort_asc: self.sort_asc,
            window_width: self.last_window_size[0],
            window_height: self.last_window_size[1],
        }
        .save();
    }

    fn active_selection_list(&self) -> Vec<PathBuf> {
        if !self.selected_paths.is_empty() {
            self.selected_paths.clone()
        } else if let Some(ref p) = self.selected_path {
            vec![p.clone()]
        } else {
            Vec::new()
        }
    }

    fn move_table_selection(&mut self, delta: isize, ctx: &egui::Context) {
        let is_searching = !self.search_query.trim().is_empty();
        let rows = if is_searching {
            &self.search_results
        } else {
            &self.tabs[self.active_tab].dir_entries
        };
        if rows.is_empty() {
            return;
        }
        let cur_idx = self
            .selected_path
            .as_ref()
            .and_then(|sel| rows.iter().position(|r| &r.path == sel));
        let next_idx = match cur_idx {
            Some(i) => (i as isize + delta).clamp(0, rows.len() as isize - 1) as usize,
            None => {
                if delta >= 0 {
                    0
                } else {
                    rows.len() - 1
                }
            }
        };
        let path = rows[next_idx].path.clone();
        self.selected_paths = vec![path.clone()];
        self.selection_anchor = Some(next_idx);
        self.set_selected(path, ctx);
    }

    fn handle_row_click(
        &mut self,
        idx: usize,
        path: PathBuf,
        modifiers: egui::Modifiers,
        ctx: &egui::Context,
    ) {
        let is_searching = !self.search_query.trim().is_empty();
        if modifiers.shift {
            let anchor = self.selection_anchor.unwrap_or(idx);
            let (lo, hi) = if anchor <= idx {
                (anchor, idx)
            } else {
                (idx, anchor)
            };
            let rows = if is_searching {
                &self.search_results
            } else {
                &self.tabs[self.active_tab].dir_entries
            };
            self.selected_paths = rows
                .iter()
                .enumerate()
                .filter(|(i, _)| *i >= lo && *i <= hi)
                .map(|(_, r)| r.path.clone())
                .collect();
            self.set_selected(path, ctx);
        } else if modifiers.ctrl {
            if let Some(pos) = self.selected_paths.iter().position(|p| p == &path) {
                self.selected_paths.remove(pos);
            } else {
                self.selected_paths.push(path.clone());
            }
            self.selection_anchor = Some(idx);
            self.set_selected(path, ctx);
        } else {
            self.selected_paths = vec![path.clone()];
            self.selection_anchor = Some(idx);
            self.set_selected(path, ctx);
        }
    }

    fn set_selected(&mut self, path: PathBuf, ctx: &egui::Context) {
        if self.selected_path.as_ref() == Some(&path) {
            return;
        }
        self.clear_preview_image(ctx);
        self.selected_path = Some(path.clone());
        self.selected_meta = None;
        self.preview_content = Some(PreviewContent::Loading);
        self.preview_gen = self.preview_gen.wrapping_add(1);
        self.preview_worker.submit(self.preview_gen, path);
    }

    fn column_header_label(&self, col: SortColumn, base: &str) -> String {
        if self.sort_col == col {
            let arrow = if self.sort_asc { "▲" } else { "▼" };
            format!("{base} {arrow}")
        } else {
            base.to_string()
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
                match &*self.index_status.read().unwrap_or_else(|e| e.into_inner()) {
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
                self.navigate_active_tab(item.path);
                self.toggle_launcher_mode(ctx);
            } else if let Err(e) = open_item(&item.path) {
                self.status_message = format!("Erreur ouverture : {e}");
            }
        }
    }

    fn render_modals(&mut self, ctx: &egui::Context) {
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
                        let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let submit = ui.button("Valider").clicked()
                            || ((resp.lost_focus() || resp.has_focus()) && enter);
                        if submit {
                            match rename_no_replace(&renaming, &self.rename_buffer) {
                                Ok(new_path) => {
                                    let valid_owned = new_path
                                        .file_name()
                                        .map(|n| n.to_string_lossy().to_string())
                                        .unwrap_or_default();
                                    for row in &mut self.search_results {
                                        if row.path == renaming {
                                            row.name = valid_owned.clone();
                                            row.path = new_path.clone();
                                        }
                                    }
                                    for sel in &mut self.selected_paths {
                                        if *sel == renaming {
                                            *sel = new_path.clone();
                                        }
                                    }
                                    if self.selected_path.as_ref() == Some(&renaming) {
                                        self.set_selected(new_path, ctx);
                                    }
                                    self.status_message.clear();
                                    self.request_active_tab_reload();
                                    self.renaming_path = None;
                                }
                                Err(e) => {
                                    self.status_message = format!("{e}");
                                }
                            }
                        }
                        if ui.button("Annuler").clicked() {
                            self.renaming_path = None;
                        }
                    });
                });
        }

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
                        let enter = ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let submit = ui.button("Créer").clicked()
                            || ((resp.lost_focus() || resp.has_focus()) && enter);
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
                                        self.request_active_tab_reload();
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
    }
}

impl eframe::App for HyperExplorerApp {
    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_prefs();
        self.shutdown.store(true, Ordering::Release);
        self.search_cancel.store(true, Ordering::Release);
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if !self.launcher_mode {
            let rect = ctx.screen_rect();
            if rect.width() >= 600.0 && rect.height() >= 380.0 {
                self.last_window_size = [rect.width(), rect.height()];
            }
        }
        self.poll_async_results(ctx);
        self.handle_shortcuts(ctx);

        if self.launcher_mode {
            self.render_launcher_ui(ctx);
            return;
        }

        // Top Bar: Tabs + Navigation + Search
        egui::TopBottomPanel::top("top_panel").show(ctx, |ui| {
            ui.horizontal(|ui| {
                let mut close_idx = None;
                for i in 0..self.tabs.len() {
                    let selected = i == self.active_tab;
                    let label = format!("📁 {}", self.tabs[i].title);
                    if ui.selectable_label(selected, label).clicked() {
                        self.active_tab = i;
                        sort_rows(
                            &mut self.tabs[self.active_tab].dir_entries,
                            self.sort_col,
                            self.sort_asc,
                        );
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
                    self.open_new_tab(dir);
                }
            });

            ui.separator();

            ui.horizontal(|ui| {
                let mut reload_needed = false;
                let mut refresh_drives = false;
                let mut addr_nav: Option<PathBuf> = None;

                {
                    let tab = &mut self.tabs[self.active_tab];
                    if ui
                        .add_enabled(!tab.history_back.is_empty(), egui::Button::new("⬅"))
                        .on_hover_text("Précédent (Alt+Gauche)")
                        .clicked()
                        && tab.go_back()
                    {
                        reload_needed = true;
                    }
                    if ui
                        .add_enabled(!tab.history_forward.is_empty(), egui::Button::new("➡"))
                        .on_hover_text("Suivant (Alt+Droite)")
                        .clicked()
                        && tab.go_forward()
                    {
                        reload_needed = true;
                    }
                    if ui
                        .button("⬆")
                        .on_hover_text("Dossier parent (Alt+Haut)")
                        .clicked()
                        && tab.go_up()
                    {
                        reload_needed = true;
                    }
                    if ui.button("🔄").on_hover_text("Actualiser (F5)").clicked() {
                        reload_needed = true;
                        refresh_drives = true;
                    }
                    if ui.button("📁+").on_hover_text("Nouveau dossier").clicked() {
                        self.creating_folder = true;
                        self.new_folder_buffer = "Nouveau dossier".to_string();
                        self.new_folder_focus_needed = true;
                    }

                    let addr_resp = ui.add(
                        egui::TextEdit::singleline(&mut tab.address_input)
                            .desired_width((ui.available_width() * 0.38).max(120.0)),
                    );
                    if self.focus_address_requested {
                        addr_resp.request_focus();
                        self.focus_address_requested = false;
                    }
                    if addr_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        addr_nav = Some(PathBuf::from(tab.address_input.trim()));
                    }
                }

                if let Some(p) = addr_nav {
                    self.navigate_active_tab(p);
                } else if reload_needed {
                    self.request_active_tab_reload();
                }
                if refresh_drives {
                    self.drives = list_drives();
                }

                ui.separator();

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
                    if !self.preview_visible {
                        self.clear_preview_image(ctx);
                    }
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

        // Left Sidebar: Cached Quick Access & Drives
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
                    self.navigate_active_tab(target);
                }

                ui.with_layout(
                    egui::Layout::bottom_up(egui::Align::LEFT),
                    |ui| match &*self.index_status.read().unwrap_or_else(|e| e.into_inner()) {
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
                    },
                );
            });

        // Right Preview Panel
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
            let mut paste_clicked = false;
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
                } else if self.tabs[self.active_tab].loading {
                    ui.label("⏳ Chargement du dossier...");
                } else {
                    ui.label(format!(
                        "{} éléments",
                        self.tabs[self.active_tab].dir_entries.len()
                    ));
                }

                if self.selected_paths.len() > 1 {
                    ui.separator();
                    ui.label(format!("{} sélectionné(s)", self.selected_paths.len()));
                }

                if let Some((ref clip, is_cut)) = self.clipboard {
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
                        paste_clicked = true;
                    }
                }

                if !self.status_message.is_empty() {
                    ui.separator();
                    ui.colored_label(egui::Color32::YELLOW, &self.status_message);
                }
            });
            if paste_clicked {
                if let Some((clip, is_cut)) = self.clipboard.clone() {
                    let dest = self.tabs[self.active_tab].current_dir.clone();
                    self.spawn_paste_async(clip, dest, is_cut, ctx);
                }
            }
        });

        self.render_modals(ctx);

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
            let mut selected_clicked: Option<(usize, PathBuf, egui::Modifiers)> = None;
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
                    for (hdr, col) in [
                        (&name_hdr, SortColumn::Name),
                        (&path_hdr, SortColumn::Path),
                        (&size_hdr, SortColumn::Size),
                        (&mod_hdr, SortColumn::Modified),
                    ] {
                        header.col(|ui| {
                            if ui
                                .selectable_label(false, egui::RichText::new(hdr).strong())
                                .clicked()
                            {
                                sort_clicked = Some(col);
                            }
                        });
                    }
                })
                .body(|body| {
                    body.rows(22.0, rows_len, |mut row| {
                        let idx = row.index();
                        let item = if is_searching {
                            &self.search_results[idx]
                        } else {
                            &self.tabs[self.active_tab].dir_entries[idx]
                        };
                        let is_selected = self.selected_path.as_ref() == Some(&item.path)
                            || self.selected_paths.contains(&item.path);
                        let icon = if item.is_dir { "📁" } else { "📄" };

                        row.set_selected(is_selected);

                        let mut handle_resp = |resp: egui::Response| {
                            if resp.clicked() {
                                let mods = resp.ctx.input(|i| i.modifiers);
                                selected_clicked = Some((idx, item.path.clone(), mods));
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
                self.save_prefs();
            }
            if let Some((idx, p, mods)) = selected_clicked {
                self.handle_row_click(idx, p, mods, ctx);
            }
            if let Some(dir) = nav_target {
                self.clear_search();
                self.navigate_active_tab(dir);
            }
            if let Some(file) = open_target {
                if let Err(e) = open_item(&file) {
                    self.status_message = format!("Erreur ouverture : {e}");
                }
            }
            if let Some((action, path)) = context_action {
                let batch_targets = if self.selected_paths.contains(&path) {
                    self.selected_paths.clone()
                } else {
                    vec![path.clone()]
                };
                match action {
                    "open" => {
                        if path.is_dir() {
                            self.clear_search();
                            self.navigate_active_tab(path);
                        } else if let Err(e) = open_item(&path) {
                            self.status_message = format!("Erreur ouverture : {e}");
                        }
                    }
                    "reveal" => {
                        if let Err(e) = reveal_in_windows_explorer(&path) {
                            self.status_message = format!("Erreur Explorateur : {e}");
                        }
                    }
                    "copy" => self.clipboard = Some((batch_targets, false)),
                    "cut" => self.clipboard = Some((batch_targets, true)),
                    "rename" => self.begin_rename(path),
                    "delete" if self.file_op_rx.is_none() => {
                        self.spawn_delete_async(batch_targets, ctx);
                    }
                    _ => {}
                }
            }
        });
    }
}
