//! BaudCraft — High-performance industrial serial debugging workbench.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
pub mod settings;
mod theme;
mod ui;
mod win_dwm;

use std::sync::Arc;

use app::BaudCraftApp;

const APP_ICON_PNG: &[u8] = include_bytes!("../assets/baudcraft-icon.png");

fn load_app_icon() -> Result<egui::IconData, String> {
    eframe::icon_data::from_png_bytes(APP_ICON_PNG)
        .map_err(|err| format!("failed to decode embedded application icon PNG: {err}"))
}

fn main() -> eframe::Result {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("BaudCraft — 工业级串口调试工作台")
        .with_inner_size([1280.0, 820.0])
        .with_min_inner_size([900.0, 560.0]);

    let app_icon = match load_app_icon() {
        Ok(icon) => {
            let shared = Arc::new(icon);
            viewport = viewport.with_icon(Arc::clone(&shared));
            Some(shared)
        }
        Err(err) => {
            eprintln!("[baudcraft-app][icon] {err}; falling back to default window icon");
            None
        }
    };

    let options = eframe::NativeOptions {
        viewport,
        centered: true,
        ..eframe::NativeOptions::default()
    };

    eframe::run_native(
        "BaudCraft",
        options,
        Box::new(move |cc| Ok(Box::new(BaudCraftApp::new(cc, app_icon)))),
    )
}

#[cfg(test)]
mod tests {
    use super::load_app_icon;

    #[test]
    fn test_embedded_app_icon_png_decodes_valid_256x256_rgba() {
        let icon = load_app_icon().expect("embedded baudcraft-icon.png must decode cleanly");
        assert_eq!(icon.width, 256);
        assert_eq!(icon.height, 256);
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
        // Verify rounded-square alpha mask made the extreme corners transparent while center is opaque
        assert_eq!(icon.rgba[3], 0, "top-left corner pixel must be transparent");
        let center_alpha = icon.rgba[(128 * 256 + 128) * 4 + 3];
        assert_eq!(center_alpha, 255, "center icon pixel must be opaque");
    }
}
