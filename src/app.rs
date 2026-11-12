use crate::jobs::{JobEvent, JobRequest, spawn as spawn_jobs};
use crate::metadata::{MkvMetadata, MkvTrack, subtitle_tracks, suggest_tracks};
use crate::pipeline::scan_file;
use crate::settings::{AppConfig, config_path, load_from, save_to};
use crate::tools::{ToolPaths, discover_tools, validate_tool_dir};
use anyhow::{Result, bail};
use eframe::egui;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq)]
enum RowStatus {
    NeedsTools,
    AwaitingScan,
    Scanning,
    Ready,
    NeedsConfirmation,
    Processing,
    Finished,
    Skipped,
    Failed,
    Cancelled,
}

impl RowStatus {
    fn label(&self) -> &'static str {
        match self {
            Self::NeedsTools => "需要工具",
            Self::AwaitingScan => "等待扫描",
            Self::Scanning => "扫描中",
            Self::Ready => "已识别",
            Self::NeedsConfirmation => "需确认",
            Self::Processing => "处理中",
            Self::Finished => "完成",
            Self::Skipped => "跳过",
            Self::Failed => "失败",
            Self::Cancelled => "已取消",
        }
    }

    fn color(&self) -> egui::Color32 {
        match self {
            Self::Ready | Self::Finished => egui::Color32::from_rgb(36, 128, 86),
            Self::NeedsConfirmation | Self::AwaitingScan | Self::Scanning => {
                egui::Color32::from_rgb(170, 102, 24)
            }
            Self::NeedsTools | Self::Failed | Self::Skipped => egui::Color32::from_rgb(178, 55, 55),
            Self::Processing => egui::Color32::from_rgb(42, 102, 178),
            Self::Cancelled => egui::Color32::GRAY,
        }
    }
}

#[derive(Debug, Clone)]
struct TrackOption {
    id: u64,
    label: String,
}

#[derive(Debug)]
struct FileRow {
    source: PathBuf,
    metadata: Option<MkvMetadata>,
    track_options: Vec<TrackOption>,
    chinese_id: Option<u64>,
    english_id: Option<u64>,
    status: RowStatus,
    error: Option<String>,
    warnings: Vec<String>,
    scan_token: u64,
}

impl FileRow {
    fn new(source: PathBuf, status: RowStatus, scan_token: u64) -> Self {
        Self {
            source,
            metadata: None,
            track_options: Vec::new(),
            chinese_id: None,
            english_id: None,
            status,
            error: None,
            warnings: Vec::new(),
            scan_token,
        }
    }

    fn apply_metadata(&mut self, metadata: MkvMetadata) {
        let suggestion = suggest_tracks(&metadata);
        self.track_options = subtitle_tracks(&metadata)
            .into_iter()
            .map(track_option)
            .collect();
        self.chinese_id = suggestion.chinese;
        self.english_id = suggestion.english;
        self.status = if suggestion.needs_confirmation {
            RowStatus::NeedsConfirmation
        } else {
            RowStatus::Ready
        };
        self.warnings = suggestion.warnings;
        self.error = None;
        self.metadata = Some(metadata);
    }

    fn update_manual_selection(&mut self) {
        if self.chinese_id.is_some() && self.english_id.is_some() {
            self.status = RowStatus::Ready;
            self.error = None;
        } else {
            self.status = RowStatus::NeedsConfirmation;
        }
    }
}

struct ScanEvent {
    index: usize,
    scan_token: u64,
    result: std::result::Result<MkvMetadata, String>,
}

pub struct AppState {
    rows: Vec<FileRow>,
    config_path: PathBuf,
    config: AppConfig,
    tools: Option<ToolPaths>,
    tool_directory_input: String,
    tool_status: String,
    show_tool_settings: bool,
    last_status: String,
    running: bool,
    progress_total: usize,
    progress_done: usize,
    scan_rx: Option<Receiver<ScanEvent>>,
    scan_pending: usize,
    job_rx: Option<Receiver<JobEvent>>,
    job_row_indices: Vec<usize>,
    cancel: Option<Arc<AtomicBool>>,
    next_scan_token: u64,
}

impl AppState {
    pub fn load() -> Self {
        let path = config_path().unwrap_or_else(|_| PathBuf::from("config.json"));
        let config = load_from(&path);
        Self::from_config(path, config)
    }

    fn from_config(path: PathBuf, config: AppConfig) -> Self {
        let tools = discover_tools(config.mkvtoolnix_dir.as_deref());
        let tool_status = match &tools {
            Some(_) => "MKVToolNix 已就绪".to_owned(),
            None => "未找到 MKVToolNix，请打开工具设置".to_owned(),
        };
        Self {
            rows: Vec::new(),
            config_path: path,
            tool_directory_input: config
                .mkvtoolnix_dir
                .as_deref()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            config,
            tools,
            tool_status,
            show_tool_settings: false,
            last_status: "拖入 MKV 文件或使用上方按钮添加".to_owned(),
            running: false,
            progress_total: 0,
            progress_done: 0,
            scan_rx: None,
            scan_pending: 0,
            job_rx: None,
            job_row_indices: Vec::new(),
            cancel: None,
            next_scan_token: 1,
        }
    }

    #[cfg(test)]
    fn new_for_test(config_path: PathBuf, config: AppConfig, tools: Option<ToolPaths>) -> Self {
        Self::from_config(config_path, config).with_test_tools(tools)
    }

    #[cfg(test)]
    fn with_test_tools(mut self, tools: Option<ToolPaths>) -> Self {
        self.tools = tools;
        self
    }

    pub fn add_paths(&mut self, paths: &[PathBuf]) {
        let mut known = self
            .rows
            .iter()
            .map(|row| normalized_path(&row.source))
            .collect::<HashSet<_>>();
        let mut added = 0;
        for path in paths {
            let candidates = if path.is_dir() {
                let entries = match std::fs::read_dir(path) {
                    Ok(entries) => entries,
                    Err(error) => {
                        self.last_status = format!("无法读取目录 {}: {error}", path.display());
                        continue;
                    }
                };
                entries
                    .filter_map(std::result::Result::ok)
                    .map(|entry| entry.path())
                    .filter(|path| is_mkv(path))
                    .collect::<Vec<_>>()
            } else if is_mkv(path) {
                vec![path.clone()]
            } else {
                Vec::new()
            };
            for candidate in candidates {
                let normalized = normalized_path(&candidate);
                if !known.insert(normalized) {
                    continue;
                }
                let token = self.take_scan_token();
                let status = if self.tools.is_some() {
                    RowStatus::AwaitingScan
                } else {
                    RowStatus::NeedsTools
                };
                self.rows.push(FileRow::new(candidate, status, token));
                added += 1;
            }
        }
        if added == 0 {
            self.last_status = "没有新增 MKV 文件".to_owned();
        } else {
            self.last_status = format!("已添加 {added} 个文件");
            self.start_scan();
        }
    }

    pub fn start_jobs(&mut self, ctx: &egui::Context) {
        if self.running {
            return;
        }
        let Some(tools) = self.tools.clone() else {
            self.last_status = "请先设置 MKVToolNix 目录".to_owned();
            self.show_tool_settings = true;
            return;
        };

        let mut requests = Vec::new();
        let mut row_indices = Vec::new();
        for (index, row) in self.rows.iter_mut().enumerate() {
            match (row.chinese_id, row.english_id) {
                (Some(chinese_id), Some(english_id)) => {
                    requests.push(JobRequest {
                        source: row.source.clone(),
                        chinese_id,
                        english_id,
                    });
                    row_indices.push(index);
                    row.status = RowStatus::Processing;
                    row.error = None;
                }
                _ => {
                    row.status = RowStatus::Skipped;
                    row.error = Some("缺少中文或英文字幕轨道".to_owned());
                }
            }
        }
        if requests.is_empty() {
            self.last_status = "没有可处理的文件，请先选择中英文轨道".to_owned();
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        self.job_row_indices = row_indices;
        self.job_rx = Some(spawn_jobs(tools, requests, cancel));
        self.running = true;
        self.progress_total = self.job_row_indices.len();
        self.progress_done = 0;
        self.last_status = "开始生成双语字幕".to_owned();
        ctx.request_repaint();
    }

    pub fn cancel_jobs(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
            self.last_status = "正在取消，将在当前文件结束后停止".to_owned();
        }
    }

    pub fn detect_tool_directory(&mut self) -> Result<()> {
        let directory = PathBuf::from(self.tool_directory_input.trim());
        let paths = validate_tool_dir(&directory)?;
        self.tool_status = format!(
            "检测成功：{} / {}",
            paths.mkvmerge.display(),
            paths.mkvextract.display()
        );
        Ok(())
    }

    pub fn save_tool_directory(&mut self) -> Result<()> {
        let directory = PathBuf::from(self.tool_directory_input.trim());
        if directory.as_os_str().is_empty() {
            bail!("请选择 MKVToolNix 目录");
        }
        let paths = validate_tool_dir(&directory)?;
        let directory = directory
            .canonicalize()
            .unwrap_or_else(|_| directory.clone());
        let mut next_config = self.config.clone();
        next_config.version = 1;
        next_config.mkvtoolnix_dir = Some(directory.clone());
        save_to(&self.config_path, &next_config)?;

        self.config = next_config;
        self.tools = Some(paths);
        self.tool_directory_input = directory.display().to_string();
        self.tool_status = "设置已保存，正在重新扫描文件".to_owned();
        self.last_status = "MKVToolNix 设置已保存".to_owned();
        self.show_tool_settings = false;
        self.rescan_all();
        Ok(())
    }

    pub fn handle_events(&mut self) {
        self.handle_scan_events();
        self.handle_job_events();
    }

    pub fn is_busy(&self) -> bool {
        self.running || self.scan_rx.is_some()
    }

    fn handle_scan_events(&mut self) {
        let Some(receiver) = self.scan_rx.take() else {
            return;
        };
        let mut disconnected = false;
        loop {
            match receiver.try_recv() {
                Ok(event) => {
                    self.scan_pending = self.scan_pending.saturating_sub(1);
                    let Some(row) = self.rows.get_mut(event.index) else {
                        continue;
                    };
                    if row.scan_token != event.scan_token {
                        continue;
                    }
                    match event.result {
                        Ok(metadata) => row.apply_metadata(metadata),
                        Err(error) => {
                            row.status = RowStatus::Failed;
                            row.error = Some(error);
                        }
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if !disconnected {
            self.scan_rx = Some(receiver);
        } else {
            self.scan_pending = 0;
            self.start_scan();
        }
    }

    fn handle_job_events(&mut self) {
        let Some(receiver) = self.job_rx.take() else {
            return;
        };
        let mut disconnected = false;
        loop {
            match receiver.try_recv() {
                Ok(event) => self.apply_job_event(event),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    disconnected = true;
                    break;
                }
            }
        }
        if !disconnected {
            self.job_rx = Some(receiver);
        } else {
            self.running = false;
            self.cancel = None;
            self.last_status = format!(
                "处理结束：完成 {} / {}",
                self.progress_done, self.progress_total
            );
        }
    }

    fn apply_job_event(&mut self, event: JobEvent) {
        let index = match &event {
            JobEvent::Started { index, .. }
            | JobEvent::Finished { index, .. }
            | JobEvent::Failed { index, .. }
            | JobEvent::Cancelled { index, .. } => *index,
        };
        let Some(&row_index) = self.job_row_indices.get(index) else {
            return;
        };
        let Some(row) = self.rows.get_mut(row_index) else {
            return;
        };
        match event {
            JobEvent::Started { .. } => row.status = RowStatus::Processing,
            JobEvent::Finished { report, .. } => {
                row.status = RowStatus::Finished;
                row.error = None;
                if report.chinese_only + report.english_only > 0 {
                    row.warnings = vec![format!(
                        "{} 条中文、{} 条英文未配对",
                        report.chinese_only, report.english_only
                    )];
                }
                self.progress_done += 1;
                self.last_status = format!("已生成 {}", report.output.display());
            }
            JobEvent::Failed { error, .. } => {
                row.status = if error.contains("output already exists") {
                    RowStatus::Skipped
                } else {
                    RowStatus::Failed
                };
                row.error = Some(error.clone());
                self.progress_done += 1;
                self.last_status = if row.status == RowStatus::Skipped {
                    format!("跳过已有输出：{error}")
                } else {
                    format!("处理失败：{error}")
                };
            }
            JobEvent::Cancelled { .. } => {
                row.status = RowStatus::Cancelled;
                self.progress_done += 1;
            }
        }
    }

    fn start_scan(&mut self) {
        if self.scan_rx.is_some() {
            return;
        }
        let Some(tools) = self.tools.clone() else {
            for row in &mut self.rows {
                if row.metadata.is_none() {
                    row.status = RowStatus::NeedsTools;
                }
            }
            return;
        };

        let pending = self
            .rows
            .iter()
            .enumerate()
            .filter(|(_, row)| row.metadata.is_none() && row.status == RowStatus::AwaitingScan)
            .map(|(index, row)| (index, row.scan_token, row.source.clone()))
            .collect::<Vec<_>>();
        if pending.is_empty() {
            return;
        }
        for (index, _, _) in &pending {
            if let Some(row) = self.rows.get_mut(*index) {
                row.status = RowStatus::Scanning;
                row.error = None;
            }
        }

        let (sender, receiver) = mpsc::channel();
        self.scan_pending = pending.len();
        self.scan_rx = Some(receiver);
        std::thread::spawn(move || {
            for (index, scan_token, path) in pending {
                let result = scan_file(&tools, &path).map_err(|error| error.to_string());
                if sender
                    .send(ScanEvent {
                        index,
                        scan_token,
                        result,
                    })
                    .is_err()
                {
                    return;
                }
            }
        });
    }

    fn rescan_all(&mut self) {
        let mut token = self.next_scan_token;
        for row in &mut self.rows {
            row.metadata = None;
            row.track_options.clear();
            row.chinese_id = None;
            row.english_id = None;
            row.status = RowStatus::AwaitingScan;
            row.error = None;
            row.warnings.clear();
            row.scan_token = token;
            token = token.wrapping_add(1);
        }
        self.next_scan_token = token;
        self.start_scan();
    }

    fn take_scan_token(&mut self) -> u64 {
        let token = self.next_scan_token;
        self.next_scan_token = self.next_scan_token.wrapping_add(1);
        token
    }

    fn draw_toolbar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("双语字幕导出");
            ui.separator();
            if ui
                .add_enabled(!self.is_busy(), egui::Button::new("添加文件"))
                .clicked()
                && let Some(files) = rfd::FileDialog::new()
                    .add_filter("MKV 视频", &["mkv"])
                    .pick_files()
            {
                self.add_paths(&files);
            }
            if ui
                .add_enabled(!self.is_busy(), egui::Button::new("选择文件夹"))
                .clicked()
                && let Some(folder) = rfd::FileDialog::new().pick_folder()
            {
                self.add_paths(&[folder]);
            }
            if ui
                .add_enabled(!self.is_busy(), egui::Button::new("工具设置"))
                .clicked()
            {
                self.show_tool_settings = true;
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if self.running {
                    if ui.button("取消").clicked() {
                        self.cancel_jobs();
                    }
                } else if ui
                    .add_enabled(
                        !self.rows.is_empty() && !self.is_busy() && self.tools.is_some(),
                        egui::Button::new("开始处理"),
                    )
                    .clicked()
                {
                    let context = ui.ctx().clone();
                    self.start_jobs(&context);
                }
            });
        });
    }

    fn draw_files(&mut self, ui: &mut egui::Ui) {
        if self.rows.is_empty() {
            ui.add_space(60.0);
            ui.vertical_centered(|ui| {
                ui.label(egui::RichText::new("把 MKV 文件或文件夹拖到这里").size(18.0));
                ui.label("也可以使用左上角按钮添加文件");
            });
            return;
        }

        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Grid::new("file_table")
                .striped(true)
                .num_columns(4)
                .spacing([18.0, 10.0])
                .show(ui, |ui| {
                    ui.strong("文件");
                    ui.strong("中文字幕");
                    ui.strong("英文字幕");
                    ui.strong("状态");
                    ui.end_row();

                    for (index, row) in self.rows.iter_mut().enumerate() {
                        let file_name = row
                            .source
                            .file_name()
                            .and_then(|name| name.to_str())
                            .unwrap_or("<无法显示文件名>");
                        ui.label(file_name)
                            .on_hover_text(row.source.display().to_string());
                        draw_track_combo(ui, index, "zh", row, true);
                        draw_track_combo(ui, index, "en", row, false);
                        let status = ui.label(
                            egui::RichText::new(row.status.label())
                                .color(row.status.color())
                                .strong(),
                        );
                        let details = row
                            .error
                            .iter()
                            .chain(row.warnings.iter())
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("\n");
                        if !details.is_empty() {
                            status.on_hover_text(details);
                        }
                        ui.end_row();
                    }
                });
        });
    }

    fn draw_tool_settings(&mut self, ctx: &egui::Context) {
        if !self.show_tool_settings {
            return;
        }
        let mut open = self.show_tool_settings;
        let mut close_after_save = false;
        egui::Window::new("MKVToolNix 设置")
            .open(&mut open)
            .resizable(false)
            .collapsible(false)
            .show(ctx, |ui| {
                ui.label("安装目录");
                ui.add(
                    egui::TextEdit::singleline(&mut self.tool_directory_input).desired_width(430.0),
                );
                ui.horizontal(|ui| {
                    if ui.button("浏览").clicked()
                        && let Some(folder) = rfd::FileDialog::new().pick_folder()
                    {
                        self.tool_directory_input = folder.display().to_string();
                    }
                    if ui.button("检测").clicked()
                        && let Err(error) = self.detect_tool_directory()
                    {
                        self.tool_status = format!("检测失败：{error}");
                    }
                    if ui.button("保存").clicked() {
                        match self.save_tool_directory() {
                            Ok(()) => close_after_save = true,
                            Err(error) => self.tool_status = format!("保存失败：{error}"),
                        }
                    }
                });
                ui.separator();
                ui.label(&self.tool_status);
                ui.label(format!("配置文件：{}", self.config_path.display()));
            });
        self.show_tool_settings = open && !close_after_save;
    }
}

impl eframe::App for AppState {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events();
        if self.is_busy() || self.running {
            ctx.request_repaint_after(Duration::from_millis(100));
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let dropped = ctx.input(|input| {
            input
                .raw
                .dropped_files
                .iter()
                .map(|file| file.path().to_path_buf())
                .collect::<Vec<_>>()
        });
        if !dropped.is_empty() {
            self.add_paths(&dropped);
        }

        egui::Panel::top("toolbar").show(ui, |ui| {
            self.draw_toolbar(ui);
        });
        egui::Panel::bottom("progress").show(ui, |ui| {
            if self.progress_total > 0 {
                let progress = self.progress_done as f32 / self.progress_total as f32;
                ui.add(
                    egui::ProgressBar::new(progress)
                        .text(format!("{} / {}", self.progress_done, self.progress_total)),
                );
            }
            ui.label(&self.last_status);
        });
        egui::CentralPanel::default().show(ui, |ui| {
            self.draw_files(ui);
        });
        self.draw_tool_settings(&ctx);
    }
}

fn draw_track_combo(ui: &mut egui::Ui, index: usize, kind: &str, row: &mut FileRow, chinese: bool) {
    let selected = if chinese {
        &mut row.chinese_id
    } else {
        &mut row.english_id
    };
    let previous = *selected;
    let label = selected
        .and_then(|id| {
            row.track_options
                .iter()
                .find(|track| track.id == id)
                .map(|track| track.label.as_str())
        })
        .unwrap_or("请选择");
    egui::ComboBox::from_id_salt((kind, index))
        .selected_text(label)
        .width(220.0)
        .show_ui(ui, |ui| {
            ui.selectable_value(selected, None, "请选择");
            for track in &row.track_options {
                ui.selectable_value(selected, Some(track.id), &track.label);
            }
        });
    if *selected != previous {
        row.update_manual_selection();
    }
}

fn track_option(track: &MkvTrack) -> TrackOption {
    let name = track.properties.track_name.as_deref().unwrap_or("未命名");
    let language = track
        .properties
        .language_ietf
        .as_deref()
        .or(track.properties.language.as_deref())
        .unwrap_or("未知语言");
    TrackOption {
        id: track.id,
        label: format!("#{} {} [{}] {}", track.id, name, language, track.codec),
    }
}

fn normalized_path(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_owned())
}

fn is_mkv(path: &Path) -> bool {
    path.is_file()
        && path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("mkv"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn state_in(directory: &std::path::Path) -> AppState {
        AppState::new_for_test(
            directory.join("config.json"),
            crate::settings::AppConfig::default(),
            None,
        )
    }

    #[test]
    fn adding_directory_only_adds_immediate_mkv_files() {
        let directory = tempfile::tempdir().expect("temporary directory");
        fs::write(directory.path().join("Movie.MKV"), b"fixture").expect("mkv fixture");
        fs::write(directory.path().join("ignored.mp4"), b"fixture").expect("mp4 fixture");
        fs::create_dir(directory.path().join("nested")).expect("nested directory");
        fs::write(
            directory.path().join("nested").join("Nested.mkv"),
            b"fixture",
        )
        .expect("nested mkv fixture");
        let mut state = state_in(directory.path());

        state.add_paths(&[directory.path().to_owned()]);

        assert_eq!(state.rows.len(), 1);
        assert_eq!(
            state.rows[0]
                .source
                .file_name()
                .and_then(|name| name.to_str()),
            Some("Movie.MKV")
        );
    }

    #[test]
    fn adding_same_file_twice_does_not_duplicate_row() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let movie = directory.path().join("Movie.mkv");
        fs::write(&movie, b"fixture").expect("mkv fixture");
        let mut state = state_in(directory.path());

        state.add_paths(std::slice::from_ref(&movie));
        state.add_paths(&[movie]);

        assert_eq!(state.rows.len(), 1);
    }

    #[test]
    fn invalid_tool_directory_does_not_replace_saved_config() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let config_path = directory.path().join("config.json");
        let previous = crate::settings::AppConfig {
            version: 1,
            mkvtoolnix_dir: Some(directory.path().join("previous-tools")),
        };
        crate::settings::save_to(&config_path, &previous).expect("previous config");
        let mut state = AppState::new_for_test(config_path.clone(), previous.clone(), None);
        state.tool_directory_input = directory.path().join("invalid-tools").display().to_string();

        let error = state
            .save_tool_directory()
            .expect_err("invalid tools must fail");

        assert!(error.to_string().contains("mkvmerge.exe"));
        assert_eq!(crate::settings::load_from(&config_path), previous);
    }

    #[test]
    fn existing_output_failure_is_reported_as_skipped() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let movie = directory.path().join("Movie.mkv");
        let mut state = state_in(directory.path());
        state
            .rows
            .push(FileRow::new(movie.clone(), RowStatus::Processing, 1));
        state.job_row_indices = vec![0];

        state.apply_job_event(JobEvent::Failed {
            index: 0,
            source: movie,
            error: "output already exists: Movie.zh-en.srt".to_owned(),
        });

        assert_eq!(state.rows[0].status, RowStatus::Skipped);
    }

    #[test]
    fn valid_tool_directory_is_saved_and_starts_rescan() {
        let Some(tools) = discover_tools(None) else {
            eprintln!("SKIP: MKVToolNix is not installed");
            return;
        };
        let directory = tempfile::tempdir().expect("temporary directory");
        let movie = directory.path().join("Movie.mkv");
        fs::write(&movie, b"fixture").expect("mkv fixture");
        let config_path = directory.path().join("config.json");
        let mut state = AppState::new_for_test(
            config_path.clone(),
            crate::settings::AppConfig::default(),
            None,
        );
        state
            .rows
            .push(FileRow::new(movie, RowStatus::NeedsTools, 1));
        state.tool_directory_input = tools
            .mkvmerge
            .parent()
            .expect("tool directory")
            .display()
            .to_string();

        state.save_tool_directory().expect("save valid tools");

        assert_eq!(
            crate::settings::load_from(&config_path)
                .mkvtoolnix_dir
                .as_deref(),
            state.config.mkvtoolnix_dir.as_deref()
        );
        assert_eq!(state.rows[0].status, RowStatus::Scanning);
    }
}
