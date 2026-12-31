#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod adb;
mod app;
mod decoder;
mod device;
mod mcp;
mod metrics;
mod net_relay;
mod renderer;
mod scrcpy;
mod theme;
mod ui_automator;

use app::PongoApp;
use eframe::egui;
use std::sync::Arc;

fn main() -> eframe::Result<()> {
    if std::env::args().any(|a| a == "--mcp") {
        mcp::run_stdio_server();
        return Ok(());
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_title("Pongo Screen Mirroring")
        .with_inner_size([1320.0, 780.0])
        .with_min_inner_size([780.0, 500.0]);

    if let Some(icon) = theme::load_app_icon() {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "Pongo Screen Mirroring",
        options,
        Box::new(|cc| {
            theme::install_fonts(&cc.egui_ctx);
            Ok(Box::new(PongoApp::new(cc)))
        }),
    )
}
