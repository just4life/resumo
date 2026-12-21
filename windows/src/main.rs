//! Resumo: a simple modern video player on top of libVLC.

#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod awake;
mod chat;
mod clip;
mod crop;
mod fit;
mod hdr;
mod hdr_gl;
mod http;
mod info;
mod live;
mod playlist;
mod proxy;
mod relay;
mod sites;
mod snapshot;
mod store;
mod taskbar;
mod theme;
mod twitch;
mod video;
mod vlc;
mod youtube;

use std::path::PathBuf;

pub const ICON_PNG: &[u8] = include_bytes!("../assets/icon.png");

fn main() -> eframe::Result {
    let files: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();

    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Resumo Beta")
            .with_app_id("resumo-beta")
            .with_inner_size([1180.0, 700.0])
            .with_min_inner_size(app::MIN_WINDOW)
            .with_decorations(false)
            .with_icon(eframe::icon_data::from_png_bytes(ICON_PNG).expect("embedded icon is a valid PNG"))
            .with_drag_and_drop(true),
        ..Default::default()
    };

    eframe::run_native(
        "Resumo Beta",
        options,
        Box::new(move |cc| {
            let app = app::PlayerApp::new(cc, files)
                .map_err(|e| format!("libVLC {} could not start: {e}. Is VLC installed?", vlc::version()))?;
            Ok(Box::new(app))
        }),
    )
}
