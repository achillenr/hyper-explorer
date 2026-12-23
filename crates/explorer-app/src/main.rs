#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod icon;
mod pipe_client;
mod prefs;
mod shell;
mod workers;

use app::HyperExplorerApp;
use eframe::egui;
use prefs::UserPrefs;
use std::path::PathBuf;
use tracing::error;

fn main() -> eframe::Result<()> {
    tracing_subscriber::fmt::init();

    let args: Vec<String> = std::env::args().collect();
    if let Some(pos) = args.iter().position(|a| a == "--generate-ico") {
        if let Some(out_path) = args.get(pos + 1) {
            if let Err(e) = icon::write_ico_file(&PathBuf::from(out_path)) {
                error!("Failed to generate icon at {out_path}: {e}");
            }
        }
        return Ok(());
    }

    let launcher_mode = args.iter().any(|a| a == "--launcher");
    let saved_prefs = UserPrefs::load();
    let (init_w, init_h, title) = if launcher_mode {
        (760.0, 480.0, "HyperExplorer — Launcher Rapide")
    } else {
        (
            saved_prefs.window_width,
            saved_prefs.window_height,
            "HyperExplorer — Explorateur Natif Ultra-Rapide",
        )
    };

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([init_w, init_h])
            .with_min_inner_size([600.0, 380.0])
            .with_title(title)
            .with_icon(icon::create_app_icon()),
        ..Default::default()
    };

    eframe::run_native(
        "HyperExplorer",
        options,
        Box::new(move |cc| {
            egui_extras::install_image_loaders(&cc.egui_ctx);
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            Ok(Box::new(HyperExplorerApp::new(
                cc,
                launcher_mode,
                saved_prefs,
            )))
        }),
    )
}
