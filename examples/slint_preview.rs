//! Slint 界面预览。使用演示数据展示新版界面；`--screenshot` 无窗口渲染 PNG。

use get_srt_gui::ui::{FileEntry, MainWindow};
use slint::{ComponentHandle, Model, ModelRc, VecModel};
use std::rc::Rc;

fn options(items: &[&str]) -> ModelRc<slint::SharedString> {
    ModelRc::new(VecModel::from(
        items
            .iter()
            .map(|s| slint::SharedString::from(*s))
            .collect::<Vec<_>>(),
    ))
}

#[allow(clippy::too_many_arguments)]
fn row(
    key: i32,
    name: &str,
    path: &str,
    chinese: &[&str],
    chinese_index: i32,
    english: &[&str],
    english_index: i32,
    ai: bool,
    notes: &str,
    status: &str,
    status_kind: i32,
) -> FileEntry {
    FileEntry {
        key,
        name: name.into(),
        path: path.into(),
        chinese: options(chinese),
        chinese_index,
        english: options(english),
        english_index,
        ai,
        notes: notes.into(),
        status: status.into(),
        status_kind,
    }
}

fn demo_files() -> Vec<FileEntry> {
    vec![
        row(
            1,
            "流浪地球2.2023.2160p.BluRay.mkv",
            r"D:\Movies\科幻\流浪地球2.2023.2160p.BluRay.mkv",
            &["简体中文", "繁体中文"],
            0,
            &["English"],
            0,
            false,
            "科幻 / 灾难。刘培强译「刘培强」，MOSS 保留英文。",
            "已完成 · 1284 条",
            0,
        ),
        row(
            2,
            "Oppenheimer.2023.1080p.WEB-DL.mkv",
            r"D:\Movies\Oppenheimer.2023.1080p.WEB-DL.mkv",
            &["简体中文"],
            0,
            &["English", "English SDH"],
            0,
            false,
            "",
            "已识别",
            0,
        ),
        row(
            3,
            "Dune.Part.Two.2024.2160p.HDR.mkv",
            r"E:\下载\Dune.Part.Two.2024.2160p.HDR.mkv",
            &["无中文字幕（AI 翻译）"],
            0,
            &["English"],
            0,
            true,
            "科幻史诗。Paul 译「保罗」，Fremen 译「弗雷曼人」。",
            "已识别",
            0,
        ),
        row(
            4,
            "The.Batman.2022.1080p.BluRay.mkv",
            r"E:\下载\The.Batman.2022.1080p.BluRay.mkv",
            &["无中文字幕"],
            0,
            &["English"],
            0,
            false,
            "",
            "需确认 · 缺少中文字幕",
            1,
        ),
        row(
            5,
            "Interstellar.2014.REMASTERED.mkv",
            r"F:\收藏\Interstellar.2014.REMASTERED.mkv",
            &["简体中文"],
            0,
            &["English"],
            0,
            false,
            "硬科幻。Cooper 译「库珀」。",
            "跳过 · 输出已存在",
            3,
        ),
        row(
            6,
            "The.Matrix.1999.1080p.BluRay.mkv",
            r"D:\Movies\The.Matrix.1999.1080p.BluRay.mkv",
            &["简体中文"],
            0,
            &["English"],
            0,
            false,
            "",
            "已识别",
            0,
        ),
        row(
            7,
            "Inception.2010.2160p.UHD.mkv",
            r"D:\Movies\Inception.2010.2160p.UHD.mkv",
            &["无中文字幕（AI 翻译）"],
            0,
            &["English"],
            0,
            true,
            "梦境题材。Inception 译「植入」；Limbo 译「迷失域」。",
            "已完成 · 1042 条",
            0,
        ),
        row(
            8,
            "Blade.Runner.2049.2017.mkv",
            r"E:\下载\Blade.Runner.2049.2017.mkv",
            &["待扫描"],
            0,
            &["待扫描"],
            0,
            false,
            "",
            "等待扫描",
            1,
        ),
        row(
            9,
            "千与千寻.2001.1080p.mkv",
            r"F:\收藏\千与千寻.2001.1080p.mkv",
            &["简体中文"],
            0,
            &["English"],
            0,
            false,
            "宫崎骏。千寻译「千寻」，汤婆婆译「汤婆婆」。",
            "已识别",
            0,
        ),
    ]
}

fn build_ui(entries: Vec<FileEntry>) -> MainWindow {
    let ui = MainWindow::new().expect("create window");
    ui.set_ui_font_family(get_srt_gui::ui::system_ui_font().into());

    let empty = entries.is_empty();
    let files = Rc::new(VecModel::from(entries));
    ui.set_files(ModelRc::from(files.clone()));
    ui.set_all_ai(false);
    ui.set_translation_enabled(true);
    ui.set_tools_ready(true);
    if empty {
        ui.set_progress(0.0);
        ui.set_progress_label("".into());
        ui.set_status_text("拖入 MKV 文件或使用上方按钮添加".into());
    } else {
        ui.set_ready_count(3);
        ui.set_warn_count(2);
        ui.set_done_count(2);
        ui.set_progress(0.0);
        ui.set_progress_label("".into());
        ui.set_status_text("准备就绪 · 9 个文件，3 个可处理，2 个需确认".into());
    }

    {
        let files = files.clone();
        let ui_weak = ui.as_weak();
        ui.on_ai_toggled(move |key, value| {
            if let Some(index) =
                (0..files.row_count()).find(|i| files.row_data(*i).unwrap().key == key)
            {
                let mut entry = files.row_data(index).unwrap();
                entry.ai = value;
                entry.chinese_index = 0;
                files.set_row_data(index, entry);
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_all_ai((0..files.row_count()).all(|i| files.row_data(i).unwrap().ai));
                }
            }
        });
    }

    {
        let files = files.clone();
        let ui_weak = ui.as_weak();
        ui.on_toggle_all_ai(move |value| {
            for index in 0..files.row_count() {
                let mut entry = files.row_data(index).unwrap();
                entry.ai = value;
                files.set_row_data(index, entry);
            }
            if let Some(ui) = ui_weak.upgrade() {
                ui.set_all_ai(value);
            }
        });
    }

    ui.on_notes_clicked(|key| println!("edit notes for {key}"));
    ui.on_add_files(|| println!("add files"));
    ui.on_choose_folder(|| println!("choose folder"));
    ui.on_clear_files(|| println!("clear files"));
    ui.on_start_jobs(|| println!("start jobs"));
    ui.on_cancel_jobs(|| println!("cancel jobs"));
    ui.on_open_log(|| println!("open log"));
    ui.on_open_tool_settings(|| println!("tool settings"));
    ui
}

fn main() {
    if std::env::args().any(|arg| arg == "--screenshot-empty") {
        screenshot_empty();
        return;
    }
    if std::env::args().any(|arg| arg == "--screenshot") {
        screenshot(false);
        return;
    }
    let ui = build_ui(demo_files());
    ui.run().expect("run Slint event loop");
}

fn screenshot(empty: bool) {
    use slint::PhysicalSize;
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use slint::platform::{Platform, PlatformError, WindowAdapter};

    struct PreviewPlatform(Rc<MinimalSoftwareWindow>);
    impl Platform for PreviewPlatform {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
            Ok(self.0.clone())
        }
    }

    const WIDTH: u32 = 1120;
    const HEIGHT: u32 = 680;
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(PreviewPlatform(window.clone()))).unwrap();

    let ui = build_ui(if empty { Vec::new() } else { demo_files() });
    ui.show().unwrap();
    window.set_size(PhysicalSize::new(WIDTH, HEIGHT));
    window.request_redraw();

    let mut buffer = vec![slint::Rgb8Pixel::default(); (WIDTH * HEIGHT) as usize];
    window.draw_if_needed(|renderer| {
        renderer.render(&mut buffer, WIDTH as usize);
    });
    write_png(
        if empty {
            "docs/preview/ui-preview-empty.png"
        } else {
            "docs/preview/ui-preview.png"
        },
        &buffer,
        WIDTH,
        HEIGHT,
    );

    if !empty {
        ui.set_show_translation_settings(true);
        window.request_redraw();
        window.draw_if_needed(|renderer| {
            renderer.render(&mut buffer, WIDTH as usize);
        });
        write_png(
            "docs/preview/ui-preview-settings.png",
            &buffer,
            WIDTH,
            HEIGHT,
        );
    }

    println!("preview written");
}

fn screenshot_empty() {
    screenshot(true);
}

fn write_png(path: &str, buffer: &[slint::Rgb8Pixel], width: u32, height: u32) {
    if let Some(parent) = std::path::Path::new(path).parent() {
        std::fs::create_dir_all(parent).expect("create preview directory");
    }
    let file = std::fs::File::create(path).expect("create png");
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().expect("png header");
    let mut data = Vec::with_capacity((width * height * 3) as usize);
    for pixel in buffer {
        data.extend_from_slice(&[pixel.r, pixel.g, pixel.b]);
    }
    writer.write_image_data(&data).expect("png data");
}
