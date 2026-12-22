use crate::pipe_client::{start_index_sync, IndexStatus};
use crate::shell::{
    copy_or_move_items, delete_to_recycle_bin, list_drives, open_item,
    reveal_in_windows_explorer,
};
use chrono::{DateTime, Local};
use content_search::{search_file_contents, ContentMatch};
use crossbeam_channel::{unbounded, Receiver};
use eframe::egui;
use egui_extras::{Column, TableBuilder};
use indexer_core::{search_index, ArenaIndex};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Instant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchMode {
    Filename,
    Content,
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
pub struct TabState {
    pub title: String,
    pub current_dir: PathBuf,
    pub address_input: String,
    pub history_back: Vec<PathBuf>,
    pub history_forward: Vec<PathBuf>,
    pub dir_entries: Vec<DisplayRow>,
}

impl TabState {
    pub fn new(dir: PathBuf) -> Self {
        let title = dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| dir.to_string_lossy().to_string());
        let address_input = dir.to_string_lossy().to_string();
        let mut tab = Self {
            title,
            current_dir: dir,
            address_input,
            history_back: Vec::new(),
            history_forward: Vec::new(),
            dir_entries: Vec::new(),
        };
        tab.refresh_dir();
        tab
    }

    pub fn navigate_to(&mut self, dir: PathBuf) {
        if dir == self.current_dir || !dir.is_dir() {
            return;
        }
        self.history_back.push(self.current_dir.clone());
        self.history_forward.clear();
        self.set_dir(dir);
    }

    pub fn go_back(&mut self) {
        if let Some(prev) = self.history_back.pop() {
            self.history_forward.push(self.current_dir.clone());
            self.set_dir(prev);
        }
    }

    pub fn go_forward(&mut self) {
        if let Some(next) = self.history_forward.pop() {
            self.history_back.push(self.current_dir.clone());
            self.set_dir(next);
        }
    }

    pub fn go_up(&mut self) {
        if let Some(parent) = self.current_dir.parent() {
            self.navigate_to(parent.to_path_buf());
        }
    }

    fn set_dir(&mut self, dir: PathBuf) {
        self.title = dir
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| dir.to_string_lossy().to_string());
        self.address_input = dir.to_string_lossy().to_string();
        self.current_dir = dir;
        self.refresh_dir();
    }

    pub fn refresh_dir(&mut self) {
        self.dir_entries.clear();
        let Ok(read_dir) = std::fs::read_dir(&self.current_dir) else {
            return;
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
                        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
                    (dir, sz, mtime)
                }
                Err(_) => (false, 0, 0),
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

        self.dir_entries.sort_by(|a, b| {
            b.is_dir
                .cmp(&a.is_dir)
                .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
        });
    }
}

pub struct HyperExplorerApp {
    shared_index: Arc<RwLock<ArenaIndex>>,
    index_status: Arc<RwLock<IndexStatus>>,
    drives: Vec<String>,
    tabs: Vec<TabState>,
    active_tab: usize,

    // Launcher mode
    launcher_mode: bool,
    launcher_cursor: usize,

    // Search state
    search_query: String,
    search_mode: SearchMode,
    focus_search_requested: bool,
    search_results: Vec<DisplayRow>,
    last_search_ms: f64,
    search_cancel: Arc<AtomicBool>,
    name_result_rx: Option<Receiver<(Vec<DisplayRow>, f64)>>,
    content_result_rx: Option<Receiver<ContentMatch>>,

    // Selection & Preview
    selected_path: Option<PathBuf>,
    preview_visible: bool,
    preview_text_cache: Option<(PathBuf, String)>,

    // Clipboard & Rename
    clipboard: Option<(Vec<PathBuf>, bool)>, // (paths, is_cut)
    renaming_path: Option<PathBuf>,
    rename_buffer: String,
    status_message: String,
}

impl HyperExplorerApp {
    pub fn new(cc: &eframe::CreationContext<'_>, launcher_mode: bool) -> Self {
        let shared_index = Arc::new(RwLock::new(ArenaIndex::new()));
        let index_status = Arc::new(RwLock::new(IndexStatus::Loading));

        start_index_sync(
            shared_index.clone(),
            index_status.clone(),
            cc.egui_ctx.clone(),
        );

        let start_dir = std::env::var("USERPROFILE")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("C:\\"));

        Self {
            shared_index,
            index_status,
            drives: list_drives(),
            tabs: vec![TabState::new(start_dir)],
            active_tab: 0,
            launcher_mode,
            launcher_cursor: 0,
            search_query: String::new(),
            search_mode: SearchMode::Filename,
            focus_search_requested: launcher_mode,
            search_results: Vec::new(),
            last_search_ms: 0.0,
            search_cancel: Arc::new(AtomicBool::new(false)),
            name_result_rx: None,
            content_result_rx: None,
            selected_path: None,
            preview_visible: true,
            preview_text_cache: None,
            clipboard: None,
            renaming_path: None,
            rename_buffer: String::new(),
            status_message: String::new(),
        }
    }

    fn trigger_search(&mut self, ctx: &egui::Context) {
        self.search_cancel.store(true, Ordering::Relaxed);
        self.search_cancel = Arc::new(AtomicBool::new(false));
        self.search_results.clear();

        let query = self.search_query.trim().to_string();
        if query.is_empty() {
            self.name_result_rx = None;
            self.content_result_rx = None;
            return;
        }

        let cancel = self.search_cancel.clone();
        let ctx_clone = ctx.clone();

        match self.search_mode {
            SearchMode::Filename => {
                let (tx, rx) = unbounded();
                self.name_result_rx = Some(rx);
                self.content_result_rx = None;
                let index_arc = self.shared_index.clone();

                std::thread::spawn(move || {
                    let t0 = Instant::now();
                    let guard = index_arc.read().unwrap();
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
                    let _ = tx.send((rows, elapsed_ms));
                    ctx_clone.request_repaint();
                });
            }
            SearchMode::Content => {
                let (tx, rx) = unbounded();
                self.content_result_rx = Some(rx);
                self.name_result_rx = None;
                let search_root = self.tabs[self.active_tab].current_dir.clone();

                std::thread::spawn(move || {
                    let mut candidate_paths = Vec::new();
                    collect_files_shallow(&search_root, &mut candidate_paths, 5000, &cancel);
                    let _ = search_file_contents(candidate_paths, &query, 500, tx, &cancel);
                    ctx_clone.request_repaint();
                });
            }
        }
    }

    fn poll_async_results(&mut self) {
        if let Some(ref rx) = self.name_result_rx {
            while let Ok((rows, ms)) = rx.try_recv() {
                self.search_results = rows;
                self.last_search_ms = ms;
            }
        }
        if let Some(ref rx) = self.content_result_rx {
            while let Ok(mat) = rx.try_recv() {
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
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::F))
            || ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::L))
        {
            self.focus_search_requested = true;
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::K)) {
            self.toggle_launcher_mode(ctx);
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::T)) {
            let dir = self.tabs[self.active_tab].current_dir.clone();
            self.tabs.push(TabState::new(dir));
            self.active_tab = self.tabs.len() - 1;
        }
        if ctx.input(|i| i.modifiers.ctrl && i.key_pressed(egui::Key::W)) && self.tabs.len() > 1 {
            self.tabs.remove(self.active_tab);
            if self.active_tab >= self.tabs.len() {
                self.active_tab = self.tabs.len() - 1;
            }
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
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowDown)) && !self.search_results.is_empty() {
            self.launcher_cursor = (self.launcher_cursor + 1).min(self.search_results.len() - 1);
        }
        if ctx.input(|i| i.key_pressed(egui::Key::ArrowUp)) {
            self.launcher_cursor = self.launcher_cursor.saturating_sub(1);
        }

        let mut open_selected = ctx.input(|i| i.key_pressed(egui::Key::Enter));
        let mut clicked_idx: Option<usize> = None;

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
                let status = self.index_status.read().unwrap().clone();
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
                        clicked_idx = Some(i);
                    }
                    if r.double_clicked() {
                        self.launcher_cursor = i;
                        open_selected = true;
                    }
                }
            });
        });

        let target_idx = clicked_idx.filter(|_| false).or_else(|| {
            if open_selected && !self.search_results.is_empty() {
                Some(self.launcher_cursor.min(self.search_results.len() - 1))
            } else {
                None
            }
        });

        if let Some(idx) = target_idx {
            let item = self.search_results[idx].clone();
            if item.is_dir {
                self.search_query.clear();
                self.tabs[self.active_tab].navigate_to(item.path);
                self.toggle_launcher_mode(ctx);
            } else {
                open_item(&item.path);
            }
        }
    }

    fn set_selected(&mut self, path: PathBuf) {
        if self.selected_path.as_ref() != Some(&path) {
            self.preview_text_cache = None;
            if path.is_file() {
                if let Ok(meta) = std::fs::metadata(&path) {
                    if meta.len() <= 256 * 1024 {
                        if let Ok(bytes) = std::fs::read(&path) {
                            if !bytes.contains(&0) {
                                if let Ok(text) = String::from_utf8(bytes) {
                                    self.preview_text_cache = Some((path.clone(), text));
                                }
                            }
                        }
                    }
                }
            }
            self.selected_path = Some(path);
        }
    }
}

impl eframe::App for HyperExplorerApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.poll_async_results();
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
                    self.tabs.remove(idx);
                    if self.active_tab >= self.tabs.len() {
                        self.active_tab = self.tabs.len() - 1;
                    }
                }
                if ui.small_button("＋").on_hover_text("Nouvel onglet (Ctrl+T)").clicked() {
                    let dir = self.tabs[self.active_tab].current_dir.clone();
                    self.tabs.push(TabState::new(dir));
                    self.active_tab = self.tabs.len() - 1;
                }
            });

            ui.separator();

            // Navigation & Search bar
            ui.horizontal(|ui| {
                let tab = &mut self.tabs[self.active_tab];
                if ui
                    .add_enabled(!tab.history_back.is_empty(), egui::Button::new("⬅"))
                    .clicked()
                {
                    tab.go_back();
                }
                if ui
                    .add_enabled(!tab.history_forward.is_empty(), egui::Button::new("➡"))
                    .clicked()
                {
                    tab.go_forward();
                }
                if ui.button("⬆").on_hover_text("Dossier parent").clicked() {
                    tab.go_up();
                }
                if ui.button("🔄").on_hover_text("Actualiser").clicked() {
                    tab.refresh_dir();
                }

                // Address bar
                let addr_resp = ui.add(
                    egui::TextEdit::singleline(&mut tab.address_input)
                        .desired_width(ui.available_width() * 0.42),
                );
                if addr_resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                    let p = PathBuf::from(tab.address_input.trim());
                    if p.is_dir() {
                        tab.navigate_to(p);
                    }
                }

                ui.separator();

                // Search mode toggle
                let mode_label = match self.search_mode {
                    SearchMode::Filename => "🔍 Nom",
                    SearchMode::Content => "📄 Contenu",
                };
                if ui
                    .button(mode_label)
                    .on_hover_text("Basculer entre recherche par nom (index) et contenu (full-text)")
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

                let search_resp = ui.add(
                    egui::TextEdit::singleline(&mut self.search_query)
                        .hint_text("Rechercher (ext:rs, size:>10mb, dm:today, /regex/)...")
                        .desired_width(ui.available_width() - 90.0),
                );
                if self.focus_search_requested {
                    search_resp.request_focus();
                    self.focus_search_requested = false;
                }
                if search_resp.changed() {
                    self.trigger_search(ctx);
                }

                if !self.search_query.is_empty() && ui.button("✕").clicked() {
                    self.search_query.clear();
                    self.trigger_search(ctx);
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

        // Left Sidebar: Quick Access & Drives
        egui::SidePanel::left("sidebar")
            .resizable(true)
            .default_width(190.0)
            .show(ctx, |ui| {
                ui.heading("Accès rapide");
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
                        if target.exists() && ui.selectable_label(false, label).clicked() {
                            self.search_query.clear();
                            self.tabs[self.active_tab].navigate_to(target);
                        }
                    }
                }

                ui.separator();
                ui.heading("Disques");
                for drive in self.drives.clone() {
                    if ui
                        .selectable_label(false, format!("💾 {drive}"))
                        .clicked()
                    {
                        self.search_query.clear();
                        self.tabs[self.active_tab].navigate_to(PathBuf::from(drive));
                    }
                }

                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    let status = self.index_status.read().unwrap().clone();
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

        // Right Preview Panel
        if self.preview_visible {
            egui::SidePanel::right("preview_panel")
                .resizable(true)
                .default_width(280.0)
                .show(ctx, |ui| {
                    ui.heading("Aperçu");
                    ui.separator();
                    if let Some(ref path) = self.selected_path.clone() {
                        let name = path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_else(|| path.to_string_lossy().to_string());
                        ui.strong(&name);
                        ui.label(path.to_string_lossy().as_ref());
                        if let Ok(meta) = std::fs::metadata(path) {
                            if meta.is_file() {
                                ui.label(format!("Taille : {}", format_size(meta.len())));
                            } else {
                                ui.label("Type : Dossier");
                            }
                        }
                        ui.separator();

                        if is_image_ext(path) {
                            let uri = format!("file://{}", path.to_string_lossy().replace('\\', "/"));
                            ui.add(
                                egui::Image::new(uri)
                                    .max_width(ui.available_width())
                                    .max_height(320.0),
                            );
                        } else if let Some((ref cached_path, ref text)) = self.preview_text_cache {
                            if cached_path == path {
                                egui::ScrollArea::both().show(ui, |ui| {
                                    ui.add(
                                        egui::TextEdit::multiline(&mut text.as_str())
                                            .font(egui::TextStyle::Monospace)
                                            .desired_width(f32::INFINITY),
                                    );
                                });
                            }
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
                    ui.label(format!(
                        "{} résultats ({:.2} ms)",
                        self.search_results.len(),
                        self.last_search_ms
                    ));
                } else {
                    ui.label(format!(
                        "{} éléments",
                        self.tabs[self.active_tab].dir_entries.len()
                    ));
                }

                if let Some((ref clip, is_cut)) = self.clipboard {
                    ui.separator();
                    ui.label(format!(
                        "{} : {} élément(s)",
                        if is_cut { "Couper" } else { "Copier" },
                        clip.len()
                    ));
                    if ui.small_button("📋 Coller ici").clicked() {
                        let dest = self.tabs[self.active_tab].current_dir.clone();
                        match copy_or_move_items(clip, &dest, is_cut) {
                            Ok(()) => {
                                if is_cut {
                                    self.clipboard = None;
                                }
                                self.tabs[self.active_tab].refresh_dir();
                            }
                            Err(e) => self.status_message = format!("Erreur : {e}"),
                        }
                    }
                }

                if !self.status_message.is_empty() {
                    ui.separator();
                    ui.colored_label(egui::Color32::YELLOW, &self.status_message);
                }
            });
        });

        // Inline Rename Bar if active
        if let Some(ref renaming) = self.renaming_path.clone() {
            egui::Window::new("Renommer")
                .collapsible(false)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label(format!("Ancien nom : {}", renaming.display()));
                    let resp = ui.text_edit_singleline(&mut self.rename_buffer);
                    resp.request_focus();
                    ui.horizontal(|ui| {
                        if ui.button("Valider").clicked()
                            || ui.input(|i| i.key_pressed(egui::Key::Enter))
                        {
                            if let Some(parent) = renaming.parent() {
                                let new_path = parent.join(self.rename_buffer.trim());
                                if let Err(e) = std::fs::rename(renaming, &new_path) {
                                    self.status_message = format!("Erreur renommage : {e}");
                                } else {
                                    self.tabs[self.active_tab].refresh_dir();
                                }
                            }
                            self.renaming_path = None;
                        }
                        if ui.button("Annuler").clicked() {
                            self.renaming_path = None;
                        }
                    });
                });
        }

        // Center Virtualized File Table
        egui::CentralPanel::default().show(ctx, |ui| {
            let is_searching = !self.search_query.trim().is_empty();
            let rows_len = if is_searching {
                self.search_results.len()
            } else {
                self.tabs[self.active_tab].dir_entries.len()
            };

            let mut nav_target: Option<PathBuf> = None;
            let mut open_target: Option<PathBuf> = None;
            let mut selected_clicked: Option<PathBuf> = None;
            let mut context_action: Option<(&str, PathBuf)> = None;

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
                        ui.strong("Nom");
                    });
                    header.col(|ui| {
                        ui.strong(if self.search_mode == SearchMode::Content && is_searching {
                            "Extrait / Chemin"
                        } else {
                            "Chemin"
                        });
                    });
                    header.col(|ui| {
                        ui.strong("Taille");
                    });
                    header.col(|ui| {
                        ui.strong("Modifié");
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
                                if ui.button("Copier").clicked() {
                                    context_action = Some(("copy", item.path.clone()));
                                    ui.close_menu();
                                }
                                if ui.button("Couper").clicked() {
                                    context_action = Some(("cut", item.path.clone()));
                                    ui.close_menu();
                                }
                                if ui.button("Renommer").clicked() {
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
                            if let (Some(line), Some(ref snip)) = (item.line_number, &item.snippet) {
                                ui.label(format!("L{line}: {snip}"));
                            } else {
                                ui.label(&item.parent_display);
                            }
                        });
                        handle_resp(r2);

                        row.col(|ui| {
                            if !item.is_dir && item.size > 0 {
                                ui.label(format_size(item.size));
                            }
                        });

                        row.col(|ui| {
                            if item.modified > 0 {
                                if let Some(dt) = DateTime::from_timestamp(item.modified, 0) {
                                    let local: DateTime<Local> = dt.into();
                                    ui.label(local.format("%Y-%m-%d %H:%M").to_string());
                                }
                            }
                        });
                    });
                });

            if let Some(p) = selected_clicked {
                self.set_selected(p);
            }
            if let Some(dir) = nav_target {
                self.search_query.clear();
                self.tabs[self.active_tab].navigate_to(dir);
            }
            if let Some(file) = open_target {
                open_item(&file);
            }
            if let Some((action, path)) = context_action {
                match action {
                    "open" => {
                        if path.is_dir() {
                            self.search_query.clear();
                            self.tabs[self.active_tab].navigate_to(path);
                        } else {
                            open_item(&path);
                        }
                    }
                    "reveal" => reveal_in_windows_explorer(&path),
                    "copy" => self.clipboard = Some((vec![path], false)),
                    "cut" => self.clipboard = Some((vec![path], true)),
                    "rename" => {
                        self.rename_buffer = path
                            .file_name()
                            .map(|n| n.to_string_lossy().to_string())
                            .unwrap_or_default();
                        self.renaming_path = Some(path);
                    }
                    "delete" => {
                        if let Err(e) = delete_to_recycle_bin(&[path]) {
                            self.status_message = format!("Erreur suppression : {e}");
                        } else {
                            self.tabs[self.active_tab].refresh_dir();
                        }
                    }
                    _ => {}
                }
            }
        });
    }
}

fn collect_files_shallow(dir: &Path, out: &mut Vec<PathBuf>, limit: usize, cancel: &AtomicBool) {
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        if cancel.load(Ordering::Relaxed) || out.len() >= limit {
            break;
        }
        let Ok(entries) = std::fs::read_dir(&cur) else {
            continue;
        };
        for entry in entries.flatten() {
            if out.len() >= limit {
                break;
            }
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else {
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
