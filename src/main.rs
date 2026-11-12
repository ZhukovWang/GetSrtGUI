#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use get_srt_gui::app::AppState;
use std::sync::Arc;

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([980.0, 640.0])
            .with_min_inner_size([760.0, 480.0]),
        centered: true,
        ..Default::default()
    };
    eframe::run_native(
        "双语字幕导出",
        options,
        Box::new(|creation_context| {
            configure_cjk_font(&creation_context.egui_ctx);
            Ok(Box::new(AppState::load()))
        }),
    )
}

fn configure_cjk_font(context: &eframe::egui::Context) {
    let mut fonts = eframe::egui::FontDefinitions::default();
    for path in [
        r"C:\Windows\Fonts\simhei.ttf",
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\simsun.ttc",
    ] {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let name = "cjk-system-font".to_owned();
        fonts.font_data.insert(
            name.clone(),
            Arc::new(eframe::egui::FontData::from_owned(bytes)),
        );
        for family in [
            eframe::egui::FontFamily::Proportional,
            eframe::egui::FontFamily::Monospace,
        ] {
            fonts.families.entry(family).or_default().push(name.clone());
        }
        context.set_fonts(fonts);
        return;
    }
}
