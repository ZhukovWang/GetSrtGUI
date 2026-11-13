use crate::jobs::{JobEvent, JobRequest, spawn as spawn_jobs};
use crate::llm::HttpLlm;
use crate::metadata::{MkvMetadata, MkvTrack, subtitle_tracks, suggest_tracks};
use crate::movie_info::MovieInfo;
use crate::pipeline::scan_file;
use crate::settings::{
    AppConfig, MetadataConfig, OutputMode, TranslationConfig, config_path, load_from, save_to,
};
use crate::tools::{ToolPaths, discover_tools, validate_tool_dir};
use anyhow::{Context, Result, bail};
use eframe::egui;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::Duration;

const STATUS_REASON_CHARS: usize = 32;
const BOTTOM_REASON_CHARS: usize = 160;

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
    /// Per-file switch. Checked means translate the English track with AI,
    /// even when a Chinese track exists.
    ai_translate: bool,
    status: RowStatus,
    error: Option<String>,
    warnings: Vec<String>,
    progress_note: Option<String>,
    /// Per-file translation brief loaded from `Movie.notes.txt`.
    notes: String,
    scan_token: u64,
}

impl FileRow {
    fn new(source: PathBuf, status: RowStatus, scan_token: u64) -> Self {
        let notes = crate::notes::load(&source);
        Self {
            source,
            metadata: None,
            track_options: Vec::new(),
            chinese_id: None,
            english_id: None,
            ai_translate: false,
            status,
            error: None,
            warnings: Vec::new(),
            progress_note: None,
            notes,
            scan_token,
        }
    }

    fn apply_metadata(&mut self, metadata: MkvMetadata, translation_enabled: bool) {
        let suggestion = suggest_tracks(&metadata);
        log::info!(
            "{}: selected Chinese track {:?}, English track {:?}",
            self.source.display(),
            suggestion.chinese,
            suggestion.english
        );
        self.track_options = subtitle_tracks(&metadata)
            .into_iter()
            .map(track_option)
            .collect();
        self.chinese_id = suggestion.chinese;
        self.english_id = suggestion.english;
        // Translation is opt-in per file; the header checkbox can select all.
        self.ai_translate = false;
        self.status = if suggestion.needs_confirmation && !self.can_process(translation_enabled) {
            RowStatus::NeedsConfirmation
        } else {
            RowStatus::Ready
        };
        if !suggestion.warnings.is_empty() {
            log::info!(
                "{}: {}",
                self.source.display(),
                suggestion.warnings.join("; ")
            );
        }
        self.warnings = suggestion.warnings;
        self.error = None;
        self.metadata = Some(metadata);
    }

    fn can_process(&self, translation_enabled: bool) -> bool {
        self.english_id.is_some()
            && (self.chinese_id.is_some() || (translation_enabled && self.ai_translate))
    }

    fn update_manual_selection(&mut self, translation_enabled: bool) {
        if self.can_process(translation_enabled) {
            self.status = RowStatus::Ready;
            self.error = None;
        } else {
            self.status = RowStatus::NeedsConfirmation;
        }
    }

    /// Status text shown in the table. Failures and skips carry a short reason
    /// so the user does not have to hover or open the log for the common cases.
    fn status_text(&self) -> String {
        if self.status == RowStatus::Processing
            && let Some(note) = &self.progress_note
        {
            return note.clone();
        }
        if self.status == RowStatus::NeedsConfirmation
            && self.chinese_id.is_none()
            && !self.ai_translate
        {
            return "缺少中文字幕".to_owned();
        }
        match (&self.status, self.error.as_deref()) {
            (RowStatus::Failed, Some(error)) => {
                format!("失败：{}", summarize_error(error, STATUS_REASON_CHARS))
            }
            (RowStatus::Skipped, Some(error)) if is_existing_output_error(error) => {
                "跳过：输出文件已存在".to_owned()
            }
            (RowStatus::Skipped, Some(error)) => {
                format!("跳过：{}", summarize_error(error, STATUS_REASON_CHARS))
            }
            _ => self.status.label().to_owned(),
        }
    }
}

#[derive(Debug, Clone)]
struct FailureInfo {
    file_name: String,
    error: String,
}

struct NotesEditor {
    row_index: usize,
    text: String,
    error: Option<String>,
    query: String,
    lookup_status: String,
    lookup_result: Option<MovieInfo>,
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
    show_translation_settings: bool,
    translation_input: TranslationConfig,
    translation_status: String,
    translation_probe: Option<Receiver<std::result::Result<Vec<String>, String>>>,
    metadata_input: MetadataConfig,
    metadata_lookup: Option<Receiver<std::result::Result<MovieInfo, String>>>,
    metadata_lookup_row: Option<usize>,
    notes_editor: Option<NotesEditor>,
    last_status: String,
    last_failure: Option<FailureInfo>,
    running: bool,
    progress_total: usize,
    progress_done: usize,
    progress_failed: usize,
    progress_skipped: usize,
    progress_cancelled: usize,
    scan_rx: Option<Receiver<ScanEvent>>,
    scan_pending: usize,
    tool_discovery: Option<Receiver<Option<ToolPaths>>>,
    job_rx: Option<Receiver<JobEvent>>,
    job_row_indices: Vec<usize>,
    cancel: Option<Arc<AtomicBool>>,
    next_scan_token: u64,
}

impl AppState {
    pub fn load(ctx: &egui::Context) -> Self {
        let path = config_path().unwrap_or_else(|_| PathBuf::from("config.json"));
        let config = load_from(&path);
        let mut state = Self::from_config(path, config);
        state.start_tool_discovery(ctx.clone());
        state
    }

    fn from_config(path: PathBuf, config: AppConfig) -> Self {
        log::info!(
            "config path: {} (saved MKVToolNix directory: {:?})",
            path.display(),
            config.mkvtoolnix_dir
        );
        log::info!("translation settings: {:?}", config.translation);
        log::info!("metadata settings: {:?}", config.metadata);
        let tool_status = "正在检测 MKVToolNix...".to_owned();
        let translation_input = config.translation.clone();
        let metadata_input = config.metadata.clone();
        let secret_warnings = config.secret_warnings.clone();
        let initial_status = if secret_warnings.is_empty() {
            "拖入 MKV 文件或使用上方按钮添加".to_owned()
        } else {
            secret_warnings.join("；")
        };
        let translation_status = if !secret_warnings.is_empty() {
            secret_warnings.join("；")
        } else if translation_input.enabled {
            format!(
                "AI 翻译已启用：{} / {}",
                translation_input.provider, translation_input.model
            )
        } else {
            "AI 翻译未启用".to_owned()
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
            tools: None,
            tool_status,
            show_tool_settings: false,
            show_translation_settings: false,
            translation_input,
            translation_status,
            translation_probe: None,
            metadata_input,
            metadata_lookup: None,
            metadata_lookup_row: None,
            notes_editor: None,
            last_status: initial_status,
            last_failure: None,
            running: false,
            progress_total: 0,
            progress_done: 0,
            progress_failed: 0,
            progress_skipped: 0,
            progress_cancelled: 0,
            scan_rx: None,
            scan_pending: 0,
            tool_discovery: None,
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

    fn start_tool_discovery(&mut self, ctx: egui::Context) {
        if self.tool_discovery.is_some() {
            return;
        }
        let custom_dir = self.config.mkvtoolnix_dir.clone();
        let (sender, receiver) = mpsc::channel();
        self.tool_discovery = Some(receiver);
        self.tool_status = "正在检测 MKVToolNix...".to_owned();
        log::info!("detecting MKVToolNix (saved directory: {custom_dir:?})");
        std::thread::spawn(move || {
            let result = discover_tools(custom_dir.as_deref());
            let _ = sender.send(result);
            ctx.request_repaint();
        });
    }

    fn handle_tool_discovery(&mut self) {
        let Some(receiver) = self.tool_discovery.take() else {
            return;
        };
        match receiver.try_recv() {
            Ok(result) => self.apply_discovered_tools(result),
            Err(TryRecvError::Empty) => {
                self.tool_discovery = Some(receiver);
            }
            Err(TryRecvError::Disconnected) => {
                log::error!("MKVToolNix discovery thread ended without a result");
                self.apply_discovered_tools(None);
            }
        }
    }

    fn handle_translation_probe(&mut self) {
        let Some(receiver) = self.translation_probe.take() else {
            return;
        };
        match receiver.try_recv() {
            Ok(Ok(models)) => {
                if models.is_empty() {
                    self.translation_status =
                        "连接成功（服务端未返回模型列表，请确认模型名称）".to_owned();
                    log::info!("translation connection probe succeeded without a model list");
                } else {
                    let preview = models
                        .iter()
                        .take(5)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(", ");
                    self.translation_status = if models.len() > 5 {
                        format!("连接成功，共 {} 个模型（如 {} 等）", models.len(), preview)
                    } else {
                        format!("连接成功，可用模型：{preview}")
                    };
                    log::info!(
                        "translation connection probe succeeded: {} models",
                        models.len()
                    );
                }
            }
            Ok(Err(error)) => {
                log::warn!("translation connection probe failed: {error}");
                self.translation_status = format!("连接失败：{error}");
            }
            Err(TryRecvError::Empty) => {
                self.translation_probe = Some(receiver);
            }
            Err(TryRecvError::Disconnected) => {
                self.translation_status = "连接检测线程异常结束".to_owned();
            }
        }
    }

    fn handle_metadata_lookup(&mut self) {
        let Some(receiver) = self.metadata_lookup.take() else {
            return;
        };
        let lookup_row = self.metadata_lookup_row.take();
        match receiver.try_recv() {
            Ok(result) => {
                if let Some(editor) = self.notes_editor.as_mut()
                    && lookup_row == Some(editor.row_index)
                {
                    match result {
                        Ok(info) => {
                            editor.lookup_status =
                                format!("匹配到：{}，确认后可填入说明", info.summary());
                            editor.lookup_result = Some(info);
                        }
                        Err(error) => {
                            log::warn!("TMDB lookup failed: {error}");
                            editor.lookup_status = format!("获取失败：{error}");
                        }
                    }
                }
            }
            Err(TryRecvError::Empty) => {
                self.metadata_lookup = Some(receiver);
                self.metadata_lookup_row = lookup_row;
            }
            Err(TryRecvError::Disconnected) => {
                if let Some(editor) = self.notes_editor.as_mut()
                    && lookup_row == Some(editor.row_index)
                {
                    editor.lookup_status = "TMDB 查询线程异常结束".to_owned();
                }
            }
        }
    }

    fn apply_discovered_tools(&mut self, tools: Option<ToolPaths>) {
        match tools {
            Some(tools) => {
                log::info!(
                    "MKVToolNix ready: {} / {}",
                    tools.mkvmerge.display(),
                    tools.mkvextract.display()
                );
                self.tools = Some(tools);
                self.tool_status = "MKVToolNix 已就绪".to_owned();
                for row in &mut self.rows {
                    if row.metadata.is_none()
                        && matches!(&row.status, RowStatus::NeedsTools | RowStatus::AwaitingScan)
                    {
                        row.status = RowStatus::AwaitingScan;
                    }
                }
                self.start_scan();
            }
            None => {
                log::warn!("MKVToolNix was not found");
                self.tools = None;
                self.tool_status = "未找到 MKVToolNix，请打开工具设置".to_owned();
                for row in &mut self.rows {
                    if row.metadata.is_none() {
                        row.status = RowStatus::NeedsTools;
                    }
                }
            }
        }
    }

    pub fn add_paths(&mut self, paths: &[PathBuf]) {
        log::info!("adding {} selected path(s)", paths.len());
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
                        log::error!("could not read directory {}: {error}", path.display());
                        self.last_status = format!("无法读取目录 {}: {error}", path.display());
                        continue;
                    }
                };
                entries
                    .filter_map(std::result::Result::ok)
                    .filter(is_mkv_entry)
                    .map(|entry| entry.path())
                    .collect::<Vec<_>>()
            } else if is_mkv(path) {
                vec![path.clone()]
            } else {
                Vec::new()
            };
            for candidate in candidates {
                let normalized = normalized_path(&candidate);
                if !known.insert(normalized) {
                    log::debug!("skipping duplicate {}", candidate.display());
                    continue;
                }
                let token = self.take_scan_token();
                let status = if self.tools.is_some() {
                    RowStatus::AwaitingScan
                } else {
                    RowStatus::NeedsTools
                };
                log::debug!("added source {}", candidate.display());
                self.rows.push(FileRow::new(candidate, status, token));
                added += 1;
            }
        }
        if added == 0 {
            self.last_status = "没有新增 MKV 文件".to_owned();
        } else {
            log::info!("added {added} MKV file(s)");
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

        let translation_enabled = self.config.translation.enabled;
        let translation = translation_enabled.then(|| self.config.translation.clone());
        let translation_needed = translation.is_some()
            && self
                .rows
                .iter()
                .any(|row| row.english_id.is_some() && row.ai_translate);
        if translation_needed
            && let Some(config) = &translation
            && let Err(error) = config.validate_for_run()
        {
            self.last_status = format!("翻译设置不完整：{error}");
            self.translation_status = format!("无法开始：{error}");
            self.translation_input = self.config.translation.clone();
            self.show_translation_settings = true;
            return;
        }

        let mut requests = Vec::new();
        let mut row_indices = Vec::new();
        for (index, row) in self.rows.iter_mut().enumerate() {
            let Some(english_id) = row.english_id else {
                log::warn!(
                    "skipping {}: missing English subtitle track",
                    row.source.display()
                );
                row.status = RowStatus::Skipped;
                row.error = Some("缺少英文字幕轨道".to_owned());
                continue;
            };
            if row.ai_translate && !translation_enabled {
                log::warn!(
                    "skipping {}: AI translation is checked but the feature is disabled",
                    row.source.display()
                );
                row.status = RowStatus::Skipped;
                row.error = Some("已勾选 AI 翻译，但翻译功能未启用".to_owned());
                continue;
            }
            if !row.ai_translate && row.chinese_id.is_none() {
                log::warn!(
                    "skipping {}: missing Chinese track and AI translation is unchecked",
                    row.source.display()
                );
                row.status = RowStatus::Skipped;
                row.error = Some("缺少中文字幕，且未勾选 AI 翻译".to_owned());
                continue;
            }
            let (chinese_id, translation) = if row.ai_translate {
                (None, translation.clone())
            } else {
                (row.chinese_id, None)
            };
            requests.push(JobRequest {
                source: row.source.clone(),
                chinese_id,
                english_id,
                translation,
                notes: row.notes.clone(),
            });
            row_indices.push(index);
            row.status = RowStatus::Processing;
            row.error = None;
            row.progress_note = None;
        }
        if requests.is_empty() {
            self.last_status = "没有可处理的文件，请先选择英文字幕轨道".to_owned();
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Some(cancel.clone());
        self.job_row_indices = row_indices;
        log::info!(
            "starting job batch with {} file(s), translation={translation_enabled}",
            self.job_row_indices.len()
        );
        self.job_rx = Some(spawn_jobs(tools, requests, cancel));
        self.running = true;
        self.progress_total = self.job_row_indices.len();
        self.progress_done = 0;
        self.progress_failed = 0;
        self.progress_skipped = 0;
        self.progress_cancelled = 0;
        self.last_failure = None;
        self.last_status = if translation_enabled && translation_needed {
            "开始翻译并生成双语字幕".to_owned()
        } else {
            "开始生成双语字幕".to_owned()
        };
        ctx.request_repaint();
    }

    pub fn cancel_jobs(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
            log::info!("cancellation requested");
            self.last_status = "正在取消；当前网络请求会在超时或完成后停止".to_owned();
        }
    }

    pub fn detect_tool_directory(&mut self) -> Result<()> {
        let directory = PathBuf::from(self.tool_directory_input.trim());
        if directory.as_os_str().is_empty() {
            bail!("请选择 MKVToolNix 目录");
        }
        let paths = validate_tool_dir(&directory)?;
        self.tool_status = format!(
            "检测成功：{} / {}",
            paths.mkvmerge.display(),
            paths.mkvextract.display()
        );
        log::info!(
            "tool check succeeded: {} / {}",
            paths.mkvmerge.display(),
            paths.mkvextract.display()
        );
        Ok(())
    }

    pub fn save_tool_directory(&mut self) -> Result<()> {
        if self.running {
            bail!("正在处理文件，暂时不能修改工具设置");
        }
        let directory = PathBuf::from(self.tool_directory_input.trim());
        if directory.as_os_str().is_empty() {
            bail!("请选择 MKVToolNix 目录");
        }
        // std::path::absolute avoids the extended-length `\\?\` prefixes that
        // canonicalize() produces on Windows.
        let directory = std::path::absolute(&directory).unwrap_or_else(|_| directory.clone());
        let paths = validate_tool_dir(&directory)?;
        let mut next_config = self.config.clone();
        next_config.version = 1;
        next_config.mkvtoolnix_dir = Some(directory.clone());
        save_to(&self.config_path, &next_config)?;

        // A startup discovery thread may still be running; ignore its result
        // now that the user has chosen a directory explicitly.
        self.tool_discovery = None;
        self.config = next_config;
        self.tools = Some(paths);
        self.tool_directory_input = directory.display().to_string();
        self.tool_status = "设置已保存，正在重新扫描文件".to_owned();
        self.last_status = "MKVToolNix 设置已保存".to_owned();
        log::info!("saved MKVToolNix directory {}", directory.display());
        self.show_tool_settings = false;
        self.rescan_all();
        Ok(())
    }

    pub fn handle_events(&mut self) {
        self.handle_tool_discovery();
        self.handle_translation_probe();
        self.handle_metadata_lookup();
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
                        Ok(metadata) => {
                            row.apply_metadata(metadata, self.config.translation.enabled)
                        }
                        Err(error) => {
                            log::error!("scan failed for {}: {error}", row.source.display());
                            let file_name = file_name(&row.source);
                            row.status = RowStatus::Failed;
                            row.error = Some(error.clone());
                            self.last_status = format!(
                                "扫描失败：{}",
                                summarize_error(&error, BOTTOM_REASON_CHARS)
                            );
                            self.last_failure = Some(FailureInfo { file_name, error });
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
            log::info!(
                "batch ended: {} of {} file(s) reached a terminal state",
                self.progress_done,
                self.progress_total
            );
            let succeeded = self.progress_done.saturating_sub(
                self.progress_failed + self.progress_skipped + self.progress_cancelled,
            );
            let mut summary = format!("处理结束：成功 {succeeded} / {}", self.progress_total);
            if self.progress_failed > 0 {
                summary.push_str(&format!("，失败 {}", self.progress_failed));
            }
            if self.progress_skipped > 0 {
                summary.push_str(&format!("，跳过 {}", self.progress_skipped));
            }
            if self.progress_cancelled > 0 {
                summary.push_str(&format!("，取消 {}", self.progress_cancelled));
            }
            self.last_status = summary;
        }
    }

    fn apply_job_event(&mut self, event: JobEvent) {
        let index = match &event {
            JobEvent::Started { index, .. }
            | JobEvent::Progress { index, .. }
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
            JobEvent::Started { .. } => {
                row.status = RowStatus::Processing;
                row.progress_note = Some("处理中".to_owned());
                log::info!("started {}", row.source.display());
            }
            JobEvent::Progress {
                stage, done, total, ..
            } => {
                row.status = RowStatus::Processing;
                row.progress_note = Some(format!("{stage}中 {done}/{total}"));
            }
            JobEvent::Finished { report, .. } => {
                row.status = RowStatus::Finished;
                row.error = None;
                row.progress_note = None;
                row.warnings.extend(report.warnings.iter().cloned());
                self.progress_done += 1;
                log::info!("finished {}", report.output.display());
                self.last_status = if report.translated_cues > 0 {
                    format!(
                        "已生成 {}（翻译 {} 条）",
                        report.output.display(),
                        report.translated_cues
                    )
                } else {
                    format!("已生成 {}", report.output.display())
                };
            }
            JobEvent::Failed { error, .. } => {
                let skipped = is_existing_output_error(&error);
                row.status = if skipped {
                    RowStatus::Skipped
                } else {
                    RowStatus::Failed
                };
                row.error = Some(error.clone());
                row.progress_note = None;
                let file_name = file_name(&row.source);
                self.progress_done += 1;
                if skipped {
                    self.progress_skipped += 1;
                } else {
                    self.progress_failed += 1;
                }
                log::error!("file failed: {error}");
                let summary = summarize_error(&error, BOTTOM_REASON_CHARS);
                if skipped {
                    self.last_status = format!("跳过已有输出：{summary}");
                } else {
                    self.last_status = format!("处理失败：{summary}");
                    self.last_failure = Some(FailureInfo { file_name, error });
                }
            }
            JobEvent::Cancelled { .. } => {
                let source = row.source.display().to_string();
                row.status = RowStatus::Cancelled;
                row.progress_note = None;
                self.progress_done += 1;
                self.progress_cancelled += 1;
                log::info!("cancelled {source}");
            }
        }
    }

    fn start_scan(&mut self) {
        if self.scan_rx.is_some() {
            return;
        }
        let Some(tools) = self.tools.clone() else {
            log::debug!("scan requested before MKVToolNix was found");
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
        log::debug!("scanning {} file(s)", pending.len());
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
                let result = scan_file(&tools, &path, None).map_err(|error| error.to_string());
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
            row.ai_translate = false;
            row.status = RowStatus::AwaitingScan;
            row.error = None;
            row.warnings.clear();
            row.progress_note = None;
            row.scan_token = token;
            token = token.wrapping_add(1);
        }
        self.next_scan_token = token;
        self.last_failure = None;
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
            if ui
                .add_enabled(!self.is_busy(), egui::Button::new("翻译设置"))
                .clicked()
            {
                self.translation_input = self.config.translation.clone();
                self.show_translation_settings = true;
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

        let translation_enabled = self.config.translation.enabled;
        let all_ai = !self.rows.is_empty() && self.rows.iter().all(|row| row.ai_translate);
        let mut toggle_all: Option<bool> = None;
        let mut open_notes: Option<(usize, String)> = None;
        egui::ScrollArea::both().show(ui, |ui| {
            egui::Grid::new("file_table")
                .striped(true)
                .num_columns(6)
                .spacing([18.0, 10.0])
                .show(ui, |ui| {
                    ui.strong("文件");
                    ui.strong("中文字幕");
                    ui.strong("英文字幕");
                    let mut all_checked = all_ai;
                    if ui
                        .add_enabled(
                            translation_enabled,
                            egui::Checkbox::new(&mut all_checked, "AI 翻译"),
                        )
                        .on_hover_text("勾选/取消勾选所有文件的 AI 翻译")
                        .changed()
                    {
                        toggle_all = Some(all_checked);
                    }
                    ui.strong("影片说明");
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
                        draw_track_combo(
                            ui,
                            index,
                            "zh",
                            row,
                            true,
                            self.config.translation.enabled,
                        );
                        draw_track_combo(
                            ui,
                            index,
                            "en",
                            row,
                            false,
                            self.config.translation.enabled,
                        );
                        let ai_editable =
                            translation_enabled && !matches!(row.status, RowStatus::Processing);
                        let mut ai_response = ui.add_enabled(
                            ai_editable,
                            egui::Checkbox::new(&mut row.ai_translate, ""),
                        );
                        if ai_response.changed() {
                            row.update_manual_selection(translation_enabled);
                        }
                        ai_response = ai_response.on_hover_text(if !translation_enabled {
                            "请先在翻译设置中启用 AI 翻译功能"
                        } else if row.ai_translate {
                            "已勾选：忽略中文字幕，使用 AI 翻译英文字幕"
                        } else {
                            "未勾选：使用中文字幕；没有中文字幕时会跳过该文件"
                        });
                        let notes_button = if row.notes.trim().is_empty() {
                            "添加"
                        } else {
                            "编辑"
                        };
                        let mut notes_response = ui.small_button(notes_button);
                        if !row.notes.trim().is_empty() {
                            notes_response = notes_response.on_hover_text(row.notes.clone());
                        }
                        if notes_response.clicked() {
                            open_notes = Some((index, row.notes.clone()));
                        }
                        let status = ui.label(
                            egui::RichText::new(row.status_text())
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
        if let Some(value) = toggle_all {
            for row in &mut self.rows {
                if row.english_id.is_some() || !value {
                    row.ai_translate = value;
                    row.update_manual_selection(translation_enabled);
                }
            }
        }
        if let Some((row_index, text)) = open_notes {
            let query = self
                .rows
                .get(row_index)
                .and_then(|row| row.source.file_stem())
                .and_then(|stem| stem.to_str())
                .map(|stem| crate::movie_info::clean_filename(stem).0)
                .unwrap_or_default();
            self.notes_editor = Some(NotesEditor {
                row_index,
                text,
                error: None,
                query,
                lookup_status: String::new(),
                lookup_result: None,
            });
        }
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
                if let Some(log_path) = crate::logging::path() {
                    ui.horizontal(|ui| {
                        ui.label(format!("日志文件：{}", log_path.display()));
                        if ui.button("打开日志").clicked() {
                            crate::logging::open_log();
                        }
                    });
                }
            });
        self.show_tool_settings = open && !close_after_save;
    }

    fn draw_translation_settings(&mut self, ctx: &egui::Context) {
        if !self.show_translation_settings {
            return;
        }
        let mut open = self.show_translation_settings;
        let mut save_clicked = false;
        let mut probe_clicked = false;
        let probing = self.translation_probe.is_some();
        let config_path = self.config_path.display().to_string();
        let log_path = crate::logging::path().map(|path| path.display().to_string());
        let mut open_log = false;
        let status = &self.translation_status;
        let input = &mut self.translation_input;
        let metadata = &mut self.metadata_input;
        let mut glossary_text = input
            .glossary_path
            .as_deref()
            .map(|path| path.display().to_string())
            .unwrap_or_default();

        egui::Window::new("AI 翻译与影片资料设置")
            .open(&mut open)
            .resizable(true)
            .collapsible(false)
            .default_width(640.0)
            .show(ctx, |ui| {
                ui.checkbox(
                    &mut input.enabled,
                    "启用 AI 翻译功能（在文件列表中逐项勾选要翻译的文件）",
                );
                ui.label(
                    egui::RichText::new(
                        "提示：每部影片可在文件列表的“AI 翻译”列单独开关；\u{201c}影片说明\u{201d}列可填写类型、剧情、人物和译名。",
                    )
                    .small(),
                );
                ui.add_space(4.0);
                egui::Grid::new("translation_connection")
                    .num_columns(2)
                    .spacing([14.0, 8.0])
                    .show(ui, |ui| {
                        ui.label("服务商");
                        let previous = input.provider.clone();
                        egui::ComboBox::from_id_salt("translation_provider")
                            .selected_text(match input.provider.as_str() {
                                "deepseek" => "DeepSeek",
                                "openai" => "OpenAI",
                                "ollama" => "Ollama 本地",
                                _ => "自定义 OpenAI 兼容",
                            })
                            .width(300.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut input.provider,
                                    "deepseek".to_owned(),
                                    "DeepSeek",
                                );
                                ui.selectable_value(
                                    &mut input.provider,
                                    "openai".to_owned(),
                                    "OpenAI",
                                );
                                ui.selectable_value(
                                    &mut input.provider,
                                    "ollama".to_owned(),
                                    "Ollama 本地",
                                );
                                ui.selectable_value(
                                    &mut input.provider,
                                    "custom".to_owned(),
                                    "自定义 OpenAI 兼容",
                                );
                            });
                        if input.provider != previous {
                            let provider = input.provider.clone();
                            input.apply_provider_preset(&provider);
                        }
                        ui.end_row();

                        ui.label("Base URL");
                        ui.add(
                            egui::TextEdit::singleline(&mut input.base_url)
                                .desired_width(470.0),
                        );
                        ui.end_row();

                        ui.label("模型");
                        ui.add(
                            egui::TextEdit::singleline(&mut input.model).desired_width(470.0),
                        );
                        ui.end_row();

                        ui.label("API Key");
                        ui.add(
                            egui::TextEdit::singleline(&mut input.api_key)
                                .password(true)
                                .hint_text("可留空，改用下面的环境变量")
                                .desired_width(470.0),
                        );
                        ui.end_row();

                        ui.label("或环境变量");
                        ui.add(
                            egui::TextEdit::singleline(&mut input.api_key_env)
                                .hint_text("DEEPSEEK_API_KEY")
                                .desired_width(470.0),
                        );
                        ui.end_row();

                        ui.label("目标语言");
                        ui.add(
                            egui::TextEdit::singleline(&mut input.target_language)
                                .desired_width(200.0),
                        );
                        ui.end_row();

                        ui.label("输出形式");
                        egui::ComboBox::from_id_salt("translation_output_mode")
                            .selected_text(input.output_mode.label())
                            .width(300.0)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(
                                    &mut input.output_mode,
                                    OutputMode::BilingualSameCue,
                                    OutputMode::BilingualSameCue.label(),
                                );
                                ui.selectable_value(
                                    &mut input.output_mode,
                                    OutputMode::BilingualSeparate,
                                    OutputMode::BilingualSeparate.label(),
                                );
                                ui.selectable_value(
                                    &mut input.output_mode,
                                    OutputMode::ChineseOnly,
                                    OutputMode::ChineseOnly.label(),
                                );
                            });
                        ui.end_row();
                    });

                ui.add_space(6.0);
                ui.collapsing("影片资料（TMDB，可选）", |ui| {
                    ui.label(concat!(
                        "用于“影片说明”里的自动查询。到 TMDB 免费注册并申请 API Key 后填入；",
                        "不需要自动查询时可以留空。",
                    ));
                    egui::Grid::new("tmdb_connection")
                        .num_columns(2)
                        .spacing([14.0, 8.0])
                        .show(ui, |ui| {
                            ui.label("TMDB API Key");
                            ui.add(
                                egui::TextEdit::singleline(&mut metadata.tmdb_api_key)
                                    .password(true)
                                    .hint_text("可留空，改用环境变量")
                                    .desired_width(380.0),
                            );
                            ui.end_row();

                            ui.label("或环境变量");
                            ui.add(
                                egui::TextEdit::singleline(&mut metadata.tmdb_api_key_env)
                                    .hint_text("TMDB_API_KEY")
                                    .desired_width(380.0),
                            );
                            ui.end_row();
                        });
                });

                ui.add_space(6.0);
                ui.collapsing("高级参数", |ui| {
                    egui::Grid::new("translation_advanced")
                        .num_columns(2)
                        .spacing([14.0, 8.0])
                        .show(ui, |ui| {
                            ui.label("每批字幕条数");
                            ui.add(
                                egui::DragValue::new(&mut input.batch_cues)
                                    .range(1..=200)
                                    .suffix(" 条"),
                            );
                            ui.end_row();

                            ui.label("上下文条数");
                            ui.add(
                                egui::DragValue::new(&mut input.context_cues)
                                    .range(0..=20)
                                    .suffix(" 条"),
                            );
                            ui.end_row();

                            ui.label("请求超时");
                            ui.add(
                                egui::DragValue::new(&mut input.timeout_seconds)
                                    .range(10..=600)
                                    .suffix(" 秒"),
                            );
                            ui.end_row();

                            ui.label("传输重试次数");
                            ui.add(
                                egui::DragValue::new(&mut input.max_retries).range(0..=10),
                            );
                            ui.end_row();

                            ui.label("最大输出 tokens");
                            ui.add(
                                egui::DragValue::new(&mut input.max_output_tokens)
                                    .range(512..=32_768),
                            );
                            ui.end_row();

                            ui.label("temperature");
                            ui.add(
                                egui::DragValue::new(&mut input.temperature)
                                    .range(0.0..=2.0)
                                    .speed(0.05),
                            );
                            ui.end_row();
                        });
                });

                ui.add_space(6.0);
                ui.checkbox(
                    &mut input.auto_glossary,
                    "全片预分析：生成剧情摘要 + 人物/术语表",
                );
                ui.checkbox(&mut input.polish, "二次润色（更自然，token 约翻倍）");
                ui.checkbox(
                    &mut input.review,
                    "对照原文审校并自动修正（质量最高，token 消耗最大）",
                );
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.label("术语表文件");
                    ui.add(
                        egui::TextEdit::singleline(&mut glossary_text)
                            .hint_text("可选：JSON 或每行“英文 = 中文”")
                            .desired_width(400.0),
                    );
                    if ui.button("浏览").clicked()
                        && let Some(path) = rfd::FileDialog::new()
                            .add_filter("术语表", &["json", "txt", "tsv"])
                            .pick_file()
                    {
                        glossary_text = path.display().to_string();
                    }
                });

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui
                        .add_enabled(!probing, egui::Button::new("检测连接"))
                        .clicked()
                    {
                        probe_clicked = true;
                    }
                    if ui.button("保存设置").clicked() {
                        save_clicked = true;
                    }
                    if probing {
                        ui.spinner();
                    }
                });
                ui.separator();
                ui.label(status);
                ui.label(format!("配置文件：{config_path}"));
                if let Some(log_path) = &log_path {
                    ui.horizontal(|ui| {
                        ui.label(format!("日志文件：{log_path}"));
                        if ui.button("打开日志").clicked() {
                            open_log = true;
                        }
                    });
                }
                ui.add_space(4.0);
                ui.label(
                    egui::RichText::new(
                        "Key 使用 Windows DPAPI 加密后写入 config.json，只能由当前 Windows 用户在当前电脑解密；换电脑或换用户后需要重新填写。也可以留空 Key，改用环境变量。",
                    )
                    .small()
                    .color(egui::Color32::from_rgb(140, 100, 30)),
                );
            });

        self.show_translation_settings = open;
        self.translation_input.glossary_path = if glossary_text.trim().is_empty() {
            None
        } else {
            Some(PathBuf::from(glossary_text.trim()))
        };
        if open_log {
            crate::logging::open_log();
        }
        if probe_clicked {
            self.start_translation_probe();
        }
        if save_clicked {
            match self.save_translation_settings() {
                Ok(()) => {}
                Err(error) => self.translation_status = format!("保存失败：{error}"),
            }
        }
    }

    fn draw_notes_editor(&mut self, ctx: &egui::Context) {
        let Some(row_index) = self.notes_editor.as_ref().map(|editor| editor.row_index) else {
            return;
        };
        let Some(source) = self.rows.get(row_index).map(|row| row.source.clone()) else {
            self.notes_editor = None;
            return;
        };
        let notes_path = crate::notes::path(&source);
        let lookup_running = self.metadata_lookup.is_some();
        let Some(editor) = self.notes_editor.as_mut() else {
            return;
        };
        let mut open = true;
        let mut save_clicked = false;
        let mut clear_clicked = false;
        let mut cancel_clicked = false;
        let mut lookup_clicked = false;
        let mut fill_clicked = false;

        egui::Window::new("影片说明 / 翻译注解")
            .open(&mut open)
            .resizable(true)
            .collapsible(false)
            .default_width(660.0)
            .show(ctx, |ui| {
                ui.label(format!("文件：{}", source.display()));
                ui.label(concat!(
                    "可以写：类型、剧情、主要人物、人物关系、名字译法、语气和风格要求。\n",
                    "这些内容会作为高优先级上下文，传给全片预分析、翻译、润色和审校。",
                ));
                ui.add_space(4.0);
                ui.add(
                    egui::TextEdit::multiline(&mut editor.text)
                        .desired_rows(12)
                        .desired_width(620.0)
                        .hint_text(concat!(
                            "例如：\n",
                            "科幻动作片。主角 Neo 是黑客，中文名统一用「尼奥」。\n",
                            "Trinity 译「崔妮蒂」，Morpheus 译「墨菲斯」。\n",
                            "对白偏冷峻，不要过度口语化。",
                        )),
                );
                if let Some(error) = &editor.error {
                    ui.label(
                        egui::RichText::new(error)
                            .color(RowStatus::Failed.color())
                            .small(),
                    );
                }

                ui.separator();
                ui.label("从 TMDB 自动获取影片资料");
                ui.horizontal(|ui| {
                    ui.label("搜索片名");
                    ui.add(egui::TextEdit::singleline(&mut editor.query).desired_width(300.0));
                    if ui
                        .add_enabled(!lookup_running, egui::Button::new("获取 TMDB 资料"))
                        .clicked()
                    {
                        lookup_clicked = true;
                    }
                    if lookup_running {
                        ui.spinner();
                    }
                });
                if !editor.lookup_status.trim().is_empty() {
                    ui.label(
                        egui::RichText::new(&editor.lookup_status)
                            .small()
                            .color(egui::Color32::from_rgb(70, 100, 150)),
                    );
                }
                if let Some(info) = &editor.lookup_result {
                    ui.label(
                        egui::RichText::new(info.summary())
                            .strong()
                            .color(egui::Color32::from_rgb(36, 128, 86)),
                    );
                    ui.horizontal(|ui| {
                        if ui.button("填入说明").clicked() {
                            fill_clicked = true;
                        }
                        if ui.button("放弃").clicked() {
                            editor.lookup_result = None;
                            editor.lookup_status = "已放弃本次查询结果".to_owned();
                        }
                    });
                }
                ui.label(
                    egui::RichText::new(
                        "TMDB 资料会先显示匹配结果，确认后才填入；请检查人物译名和剧情是否符合。",
                    )
                    .small()
                    .color(egui::Color32::from_rgb(140, 100, 30)),
                );

                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    if ui.button("保存").clicked() {
                        save_clicked = true;
                    }
                    if ui.button("清空").clicked() {
                        clear_clicked = true;
                    }
                    if ui.button("取消").clicked() {
                        cancel_clicked = true;
                    }
                });
                ui.separator();
                ui.label(format!("保存位置：{}", notes_path.display()));
                ui.label(
                    egui::RichText::new(
                        "也可以直接在 MKV 旁边创建同名 .notes.txt，程序添加文件时会自动读取。",
                    )
                    .small()
                    .color(egui::Color32::from_rgb(140, 100, 30)),
                );
            });

        if lookup_clicked {
            self.start_metadata_lookup();
        }
        if fill_clicked {
            self.fill_notes_from_lookup();
        }
        if clear_clicked {
            if let Some(editor) = self.notes_editor.as_mut() {
                editor.text.clear();
            }
            save_clicked = true;
        }
        if save_clicked {
            match self.save_notes_editor() {
                Ok(()) => {}
                Err(error) => {
                    if let Some(editor) = self.notes_editor.as_mut() {
                        editor.error = Some(format!("保存失败：{error}"));
                    }
                }
            }
        }
        if !open || cancel_clicked {
            self.notes_editor = None;
            self.metadata_lookup = None;
            self.metadata_lookup_row = None;
        }
    }

    fn save_notes_editor(&mut self) -> Result<()> {
        let Some(editor) = self.notes_editor.as_ref() else {
            return Ok(());
        };
        let row_index = editor.row_index;
        let text = editor.text.trim().to_owned();
        let source = self
            .rows
            .get(row_index)
            .map(|row| row.source.clone())
            .context("影片说明对应的文件已不存在")?;
        crate::notes::save(&source, &text)
            .with_context(|| format!("保存影片说明 {}", source.display()))?;
        if let Some(row) = self.rows.get_mut(row_index) {
            row.notes = text.clone();
        }
        self.notes_editor = None;
        self.metadata_lookup = None;
        self.metadata_lookup_row = None;
        self.last_status = if text.is_empty() {
            format!("已清除影片说明：{}", file_name(&source))
        } else {
            format!("已保存影片说明：{}", file_name(&source))
        };
        Ok(())
    }

    fn start_metadata_lookup(&mut self) {
        if self.metadata_lookup.is_some() {
            return;
        }
        let Some(editor) = self.notes_editor.as_ref() else {
            return;
        };
        let query = editor.query.trim().to_owned();
        if query.is_empty() {
            if let Some(editor) = self.notes_editor.as_mut() {
                editor.lookup_status = "请先填写要搜索的片名".to_owned();
            }
            return;
        }
        let Some(api_key) = self.metadata_input.api_key_value() else {
            if let Some(editor) = self.notes_editor.as_mut() {
                editor.lookup_status =
                    "请先在“翻译设置 → 影片资料（TMDB）”里填写 TMDB API Key".to_owned();
            }
            return;
        };
        let Some(row_index) = self.notes_editor.as_ref().map(|editor| editor.row_index) else {
            return;
        };
        let (sender, receiver) = mpsc::channel();
        self.metadata_lookup = Some(receiver);
        self.metadata_lookup_row = Some(row_index);
        if let Some(editor) = self.notes_editor.as_mut() {
            editor.lookup_status = "正在查询 TMDB...".to_owned();
            editor.lookup_result = None;
        }
        log::info!("looking up TMDB metadata for {query}");
        std::thread::spawn(move || {
            let result =
                crate::movie_info::lookup(&query, &api_key).map_err(|error| format!("{error:#}"));
            let _ = sender.send(result);
        });
    }

    fn fill_notes_from_lookup(&mut self) {
        let Some(info) = self
            .notes_editor
            .as_ref()
            .and_then(|editor| editor.lookup_result.clone())
        else {
            return;
        };
        let generated = info.to_note();
        if let Some(editor) = self.notes_editor.as_mut() {
            if let Some(position) = editor.text.find("【TMDB 资料】") {
                editor.text.truncate(position);
                editor.text = editor.text.trim_end().to_owned();
                if !editor.text.is_empty() {
                    editor.text.push_str("\n\n");
                }
                editor.text.push_str(&generated);
            } else if editor.text.trim().is_empty() {
                editor.text = generated;
            } else {
                editor.text = format!("{}\n\n{}", editor.text.trim_end(), generated);
            }
            editor.lookup_result = None;
            editor.lookup_status = "已填入说明，请检查后保存".to_owned();
        }
    }

    fn start_translation_probe(&mut self) {
        if self.translation_probe.is_some() {
            return;
        }
        let config = self.translation_input.clone();
        let (sender, receiver) = mpsc::channel();
        self.translation_probe = Some(receiver);
        self.translation_status = "正在检测 API 连接...".to_owned();
        log::info!(
            "probing translation endpoint {} with model {}",
            config.base_url,
            config.model
        );
        std::thread::spawn(move || {
            let result = match HttpLlm::new(&config) {
                Ok(client) => client.list_models().map_err(|error| error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            let _ = sender.send(result);
        });
    }

    pub fn save_translation_settings(&mut self) -> Result<()> {
        if self.running {
            bail!("正在处理文件，暂时不能修改翻译设置");
        }
        self.translation_input.validate_connection_fields()?;
        if self.translation_input.enabled
            && !self.translation_input.has_api_key()
            && !self.translation_input.is_local_provider()
        {
            log::warn!("translation enabled without an API key");
        }
        if let Some(path) = &self.translation_input.glossary_path
            && !path.as_os_str().is_empty()
            && !path.is_file()
        {
            bail!("术语表文件不存在：{}", path.display());
        }
        let mut next = self.config.clone();
        next.translation = self.translation_input.clone();
        next.metadata = self.metadata_input.clone();
        next.secret_warnings.clear();
        save_to(&self.config_path, &next)?;
        self.config = next;
        self.translation_status = if self.config.translation.enabled {
            if !self.config.translation.has_api_key()
                && !self.config.translation.is_local_provider()
            {
                format!(
                    "已保存并启用：{} / {}；未找到 API Key，请填写 Key 或设置环境变量 {}",
                    self.config.translation.provider,
                    self.config.translation.model,
                    self.config.translation.api_key_env
                )
            } else {
                let encrypted_note = if self.config.translation.api_key.is_empty() {
                    String::new()
                } else {
                    "，Key 已加密保存".to_owned()
                };
                format!(
                    "已保存并启用：{} / {}{encrypted_note}",
                    self.config.translation.provider, self.config.translation.model
                )
            }
        } else {
            "已保存；AI 翻译未启用".to_owned()
        };
        self.last_status = "翻译设置已保存".to_owned();
        self.refresh_row_statuses();
        log::info!("saved translation settings: {:?}", self.config.translation);
        Ok(())
    }

    fn refresh_row_statuses(&mut self) {
        let enabled = self.config.translation.enabled;
        for row in &mut self.rows {
            if row.metadata.is_some()
                && matches!(row.status, RowStatus::Ready | RowStatus::NeedsConfirmation)
            {
                row.update_manual_selection(enabled);
            }
        }
    }
}

impl eframe::App for AppState {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.handle_events();
        if self.is_busy()
            || self.tool_discovery.is_some()
            || self.translation_probe.is_some()
            || self.metadata_lookup.is_some()
        {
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
            if self.is_busy() {
                log::warn!(
                    "ignoring {} dropped path(s) while a batch or scan is running",
                    dropped.len()
                );
            } else {
                self.add_paths(&dropped);
            }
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
            ui.horizontal(|ui| {
                ui.label(&self.last_status);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if crate::logging::path().is_some()
                        && ui
                            .small_button("打开日志")
                            .on_hover_text("查看完整错误信息和命令输出")
                            .clicked()
                    {
                        crate::logging::open_log();
                    }
                });
            });
            if let Some(failure) = &self.last_failure {
                let text = format!(
                    "最近失败：{}：{}",
                    failure.file_name,
                    summarize_error(&failure.error, BOTTOM_REASON_CHARS)
                );
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(text)
                            .color(RowStatus::Failed.color())
                            .small(),
                    )
                    .truncate(),
                )
                .on_hover_text(failure.error.as_str());
            }
        });
        egui::CentralPanel::default().show(ui, |ui| {
            self.draw_files(ui);
        });
        self.draw_tool_settings(&ctx);
        self.draw_translation_settings(&ctx);
        self.draw_notes_editor(&ctx);
    }
}

fn draw_track_combo(
    ui: &mut egui::Ui,
    index: usize,
    kind: &str,
    row: &mut FileRow,
    chinese: bool,
    translation_enabled: bool,
) {
    let selected = if chinese {
        &mut row.chinese_id
    } else {
        &mut row.english_id
    };
    let previous = *selected;
    let enabled = !matches!(&row.status, RowStatus::Processing);
    let none_label = if chinese {
        if row.ai_translate {
            "无中文字幕（AI 翻译）"
        } else {
            "无中文字幕"
        }
    } else {
        "请选择"
    };
    let label = selected
        .and_then(|id| {
            row.track_options
                .iter()
                .find(|track| track.id == id)
                .map(|track| track.label.as_str())
        })
        .unwrap_or(none_label);
    let _ = ui.add_enabled_ui(enabled, |ui| {
        egui::ComboBox::from_id_salt((kind, index))
            .selected_text(label)
            .width(220.0)
            .show_ui(ui, |ui| {
                ui.selectable_value(selected, None, none_label);
                for track in &row.track_options {
                    ui.selectable_value(selected, Some(track.id), &track.label);
                }
            });
    });
    if enabled && *selected != previous {
        row.update_manual_selection(translation_enabled);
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

fn file_name(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(str::to_owned)
        .unwrap_or_else(|| path.display().to_string())
}

fn is_existing_output_error(error: &str) -> bool {
    error.contains("output already exists")
}

/// Turns a multi-line `anyhow` chain into one compact line for the table and
/// status bar. The full text is still available in the tooltip and log file.
fn summarize_error(error: &str, max_chars: usize) -> String {
    let line = error
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or("未知错误");
    let line = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.is_empty() {
        return "未知错误".to_owned();
    }
    let mut summary = String::new();
    for (index, character) in line.chars().enumerate() {
        if index >= max_chars {
            summary.push('…');
            break;
        }
        summary.push(character);
    }
    summary
}

fn normalized_path(path: &Path) -> PathBuf {
    // Do not call canonicalize() here: on Windows it returns `\\?\` paths and
    // on SMB/NAS it performs network round-trips while the UI thread is adding
    // files. std::path::absolute is purely lexical, and Windows paths compare
    // case-insensitively.
    let absolute = std::path::absolute(path).unwrap_or_else(|_| path.to_owned());
    #[cfg(windows)]
    let absolute = PathBuf::from(absolute.as_os_str().to_string_lossy().to_lowercase());
    absolute
}

fn is_mkv(path: &Path) -> bool {
    path.is_file() && has_mkv_extension(path)
}

fn has_mkv_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| extension.eq_ignore_ascii_case("mkv"))
}

fn is_mkv_entry(entry: &std::fs::DirEntry) -> bool {
    let path = entry.path();
    if !has_mkv_extension(&path) {
        return false;
    }
    // Use the type from the directory enumeration when possible. On SMB this
    // avoids one extra network metadata round-trip per entry.
    match entry.file_type() {
        Ok(file_type) if file_type.is_symlink() => path.is_file(),
        Ok(file_type) => file_type.is_file(),
        Err(_) => false,
    }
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
    fn per_file_ai_toggle_controls_processability() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let movie = directory.path().join("English.only.mkv");
        let mut row = FileRow::new(movie, RowStatus::Ready, 1);
        row.english_id = Some(1);
        row.ai_translate = false;

        row.update_manual_selection(true);
        assert_eq!(row.status, RowStatus::NeedsConfirmation);
        assert_eq!(row.status_text(), "缺少中文字幕");

        row.ai_translate = true;
        row.update_manual_selection(true);
        assert_eq!(row.status, RowStatus::Ready);

        row.chinese_id = Some(2);
        row.update_manual_selection(false);
        assert_eq!(row.status, RowStatus::Ready);
    }

    #[test]
    fn metadata_leaves_ai_translation_opt_in() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let english_only = crate::metadata::MkvMetadata {
            tracks: vec![crate::metadata::MkvTrack {
                id: 1,
                track_type: "subtitles".to_owned(),
                codec: "S_TEXT/UTF8".to_owned(),
                properties: crate::metadata::TrackProperties {
                    language: Some("en".to_owned()),
                    ..Default::default()
                },
            }],
        };
        let mut row = FileRow::new(directory.path().join("Movie.mkv"), RowStatus::Ready, 1);

        row.apply_metadata(english_only, true);
        assert!(!row.ai_translate);
        assert_eq!(row.status, RowStatus::NeedsConfirmation);
        assert_eq!(row.status_text(), "缺少中文字幕");

        row.ai_translate = true;
        row.update_manual_selection(true);
        assert_eq!(row.status, RowStatus::Ready);

        let mut row = FileRow::new(directory.path().join("Movie.mkv"), RowStatus::Ready, 1);
        row.apply_metadata(
            crate::metadata::MkvMetadata {
                tracks: vec![crate::metadata::MkvTrack {
                    id: 1,
                    track_type: "subtitles".to_owned(),
                    codec: "S_TEXT/UTF8".to_owned(),
                    properties: crate::metadata::TrackProperties {
                        language: Some("en".to_owned()),
                        ..Default::default()
                    },
                }],
            },
            false,
        );
        assert!(!row.ai_translate);
        assert_eq!(row.status, RowStatus::NeedsConfirmation);
    }

    #[test]
    fn adding_mkv_loads_sidecar_film_notes() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let movie = directory.path().join("Movie.mkv");
        fs::write(&movie, b"fixture").expect("mkv fixture");
        fs::write(
            directory.path().join("Movie.notes.txt"),
            "科幻动作片。Neo 译「尼奥」。",
        )
        .expect("notes fixture");
        let mut state = state_in(directory.path());

        state.add_paths(std::slice::from_ref(&movie));

        assert_eq!(state.rows[0].notes, "科幻动作片。Neo 译「尼奥」。");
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
            ..crate::settings::AppConfig::default()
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
            error: "output already exists: Movie.chs.srt".to_owned(),
        });

        assert_eq!(state.rows[0].status, RowStatus::Skipped);
        assert_eq!(state.rows[0].status_text(), "跳过：输出文件已存在");
        assert_eq!(state.progress_skipped, 1);
        assert!(state.last_failure.is_none());
    }

    #[test]
    fn failed_job_shows_reason_and_keeps_it_after_later_success() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let failed_movie = directory.path().join("Failed.mkv");
        let finished_movie = directory.path().join("Finished.mkv");
        let mut state = state_in(directory.path());
        state
            .rows
            .push(FileRow::new(failed_movie.clone(), RowStatus::Processing, 1));
        state.rows.push(FileRow::new(
            finished_movie.clone(),
            RowStatus::Processing,
            2,
        ));
        state.job_row_indices = vec![0, 1];

        state.apply_job_event(JobEvent::Failed {
            index: 0,
            source: failed_movie,
            error: "mkvextract failed with exit code 2: cannot open file".to_owned(),
        });

        assert!(state.rows[0].status_text().starts_with("失败：mkvextract"));
        assert!(state.last_status.contains("处理失败"));
        assert_eq!(state.progress_failed, 1);
        let failure = state.last_failure.as_ref().expect("remembered failure");
        assert_eq!(failure.file_name, "Failed.mkv");

        state.apply_job_event(JobEvent::Finished {
            index: 1,
            source: finished_movie.clone(),
            report: crate::pipeline::ProcessReport {
                output: directory.path().join("Finished.chs.srt"),
                chinese_cues: 2,
                english_cues: 2,
                translated_cues: 0,
                warnings: Vec::new(),
            },
        });

        // The latest status message moves on, but the failure reason stays in
        // the bottom bar until the next batch starts.
        assert!(state.last_status.contains("已生成"));
        assert_eq!(
            state
                .last_failure
                .as_ref()
                .expect("failure should stay visible")
                .file_name,
            "Failed.mkv"
        );
        assert_eq!(state.progress_failed, 1);
    }

    #[test]
    fn error_summary_uses_first_line_and_truncates() {
        assert_eq!(
            summarize_error("first line\nsecond line", 100),
            "first line"
        );
        assert_eq!(summarize_error("abcdef", 3), "abc…");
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
