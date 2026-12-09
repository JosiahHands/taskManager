//! Task Manager for macOS — GUI entry point.

mod app;
mod graph;
mod history;
mod performance;
mod processes;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_title("Task Manager")
            .with_inner_size([1000.0, 680.0])
            .with_min_inner_size([720.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Task Manager",
        options,
        Box::new(|cc| Ok(Box::new(app::TaskManagerApp::new(cc)))),
    )
}
