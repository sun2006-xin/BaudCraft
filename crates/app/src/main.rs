//! BaudCraft — High-performance industrial serial debugging workbench.

mod app;
mod theme;
mod ui;

use app::BaudCraftApp;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("BaudCraft — 工业级串口调试工作台")
            .with_inner_size([1280.0, 820.0])
            .with_min_inner_size([900.0, 560.0]),
        ..eframe::NativeOptions::default()
    };

    eframe::run_native(
        "BaudCraft",
        options,
        Box::new(|cc| Ok(Box::new(BaudCraftApp::new(cc)))),
    )
}
