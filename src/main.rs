#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use get_srt_gui::logging;

fn main() {
    let _ = logging::init();
    logging::install_panic_hook();

    if let Err(error) = get_srt_gui::slint_app::run() {
        log::error!("GUI failed to start: {error:#}");
        let log_path = logging::path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "（日志文件不可写）".to_owned());
        let _ = rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("双语字幕导出")
            .set_description(format!(
                "程序启动失败：{error:#}\n\n日志文件：{log_path}\n请把日志文件发给开发者以便排查。"
            ))
            .set_buttons(rfd::MessageButtons::Ok)
            .show();
    }
    log::info!("GUI exited");
}
