//! # transmute_gui: desktop front-end for the transmute library
//!
//! A window in the style of Any Video Converter's main screen:
//!
//! ```text
//! ┌ toolbar: Add Files · Add URL · Merge · Remove · Clear ............ Convert ▶ / Stop ┐
//! │ file list (drag & drop)                      │ Output profile                       │
//! │  [x] movie.mkv   1920x800 h264 · 1:40:07  ███ │   category / search / profile list   │
//! │  [x] song.m4a    aac · 3:04          Done    │ Settings (generated from profile)    │
//! ├──────────────────────────────────────────────┤ Output folder, GPU, picture fitting  │
//! │ Edit selected file: trim, crop, rotate, ...  │                                      │
//! ├──────────────────────────────────────────────┴──────────────────────────────────────┤
//! │ log / status                                                                        │
//! └─────────────────────────────────────────────────────────────────────────────────────┘
//! ```
//!
//! Built with egui/eframe (immediate-mode GUI). The whole window is redrawn
//! from `AvcApp`'s state every frame, so there are no widget objects to keep in
//! sync. See `app.rs` for the layout and `worker.rs` for the background threads.

// Release builds are GUI-subsystem executables, so no console window appears
// behind the app. Debug builds keep the console for `println!` debugging.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod worker;

use eframe::egui;

/// Window and taskbar icon. The .exe file icon itself is embedded by build.rs;
/// both come from `cargo run --example make_icon`.
const ICON_PNG: &[u8] = include_bytes!("../../../assets/icon.png");

fn main() -> eframe::Result {
    let mut viewport = egui::ViewportBuilder::default();
    // A broken icon is not worth failing start-up over; fall back to the default.
    if let Ok(icon) = eframe::icon_data::from_png_bytes(ICON_PNG) {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport: viewport
            .with_title("Transmute - video converter")
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([960.0, 600.0])
            .with_drag_and_drop(true),
        ..Default::default()
    };
    eframe::run_native(
        "transmute_gui",
        options,
        Box::new(|cc| Ok(Box::new(app::AvcApp::new(cc)))),
    )
}
