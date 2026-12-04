use crate::jobs::{JobEvent, JobRequest, JobStage, spawn as spawn_jobs};
use crate::llm::HttpLlm;
use crate::metadata::{MkvMetadata, MkvTrack, subtitle_tracks, suggest_tracks};
use crate::movie_info::MovieInfo;
use crate::pipeline::scan_file;
use crate::settings::{
    AppConfig, MetadataConfig, TranslationConfig, config_path, load_from, save_to,
};
use crate::tools::{ToolPaths, discover_tools, validate_tool_dir};
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};

const STATUS_REASON_CHARS: usize = 32;
const BOTTOM_REASON_CHARS: usize = 160;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RowStatus {
    NeedsTools,
    AwaitingScan,
    Scanning,
    Ready,
    NeedsConfirmation,
    Waiting,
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
            Self::Waiting => "等待中",
            Self::Processing => "处理中",
            Self::Finished => "完成",
            Self::Skipped => "跳过",
            Self::Failed => "失败",
            Self::Cancelled => "已取消",
        }
    }

    /// True while the row belongs to a running batch and must stay locked:
    /// queued files are locked too, so their tracks and AI switch cannot change
    /// after the step count has been decided.
    pub(crate) fn is_active(&self) -> bool {
        matches!(self, Self::Processing | Self::Waiting)
    }
}

#[derive(Debug, Clone)]
pub(crate) struct TrackOption {
    pub(crate) id: u64,
    pub(crate) label: String,
}

#[derive(Debug)]
pub(crate) struct FileRow {
    pub(crate) source: PathBuf,
    pub(crate) metadata: Option<MkvMetadata>,
    pub(crate) track_options: Vec<TrackOption>,
    pub(crate) chinese_id: Option<u64>,
    pub(crate) english_id: Option<u64>,
    /// Per-file switch. Checked means translate the English track with AI,
    /// even when a Chinese track exists.
    pub(crate) ai_translate: bool,
    pub(crate) status: RowStatus,
    pub(crate) error: Option<String>,
    pub(crate) warnings: Vec<String>,
    pub(crate) progress_note: Option<String>,
    /// Current pipeline stage while this row belongs to a running batch.
    pub(crate) stage: Option<JobStage>,
    pub(crate) stage_step: u8,
    pub(crate) stage_total: u8,
    /// Per-file translation brief loaded from `Movie.notes.txt`.
    pub(crate) notes: String,
    pub(crate) scan_token: u64,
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
            stage: None,
            stage_step: 0,
            stage_total: 0,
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
            .map(|track| track_option(track, suggestion.uncertain_tracks.contains(&track.id)))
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
        self.clear_stage();
        self.metadata = Some(metadata);
    }

    fn set_stage(&mut self, stage: JobStage, translate: bool) {
        let (step, total) = match (stage, translate) {
            (JobStage::WaitingExtract, true) => (1, 6),
            (JobStage::Extracting, true) => (2, 6),
            (JobStage::QueuedForTranslation, true) => (3, 6),
            (JobStage::Translating, true) => (4, 6),
            (JobStage::Merging, true) => (5, 6),
            (JobStage::WaitingExtract, false) => (1, 4),
            (JobStage::Extracting, false) => (2, 4),
            (JobStage::QueuedForTranslation | JobStage::Translating, false) => (2, 4),
            (JobStage::Merging, false) => (3, 4),
        };
        self.stage = Some(stage);
        self.stage_step = step;
        self.stage_total = total;
        self.progress_note = None;
    }

    fn clear_stage(&mut self) {
        self.stage = None;
        self.stage_step = 0;
        self.stage_total = 0;
        self.progress_note = None;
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
    pub(crate) fn status_text(&self) -> String {
        if self.status == RowStatus::Finished && self.stage_total > 0 {
            return format!("{}/{} 完成", self.stage_total, self.stage_total);
        }
        if self.status.is_active()
            && let Some(stage) = self.stage
        {
            let detail = self
                .progress_note
                .as_deref()
                .unwrap_or_else(|| stage.label());
            return format!("{}/{} {}", self.stage_step, self.stage_total, detail);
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
pub(crate) struct FailureInfo {
    pub(crate) file_name: String,
    pub(crate) error: String,
}

pub(crate) struct NotesEditor {
    pub(crate) row_index: usize,
    pub(crate) text: String,
    pub(crate) error: Option<String>,
    pub(crate) query: String,
    pub(crate) lookup_status: String,
    pub(crate) lookup_result: Option<MovieInfo>,
}

struct ScanEvent {
    index: usize,
    scan_token: u64,
    result: std::result::Result<MkvMetadata, String>,
}

pub struct AppState {
    pub(crate) rows: Vec<FileRow>,
    pub(crate) config_path: PathBuf,
    pub(crate) config: AppConfig,
    pub(crate) tools: Option<ToolPaths>,
    pub(crate) tool_directory_input: String,
    pub(crate) tool_status: String,
    pub(crate) show_tool_settings: bool,
    pub(crate) show_translation_settings: bool,
    pub(crate) translation_input: TranslationConfig,
    pub(crate) translation_status: String,
    pub(crate) translation_probe: Option<Receiver<std::result::Result<Vec<String>, String>>>,
    pub(crate) metadata_input: MetadataConfig,
    pub(crate) metadata_lookup: Option<Receiver<std::result::Result<MovieInfo, String>>>,
    metadata_lookup_row: Option<usize>,
    pub(crate) notes_editor: Option<NotesEditor>,
    pub(crate) last_status: String,
    pub(crate) last_failure: Option<FailureInfo>,
    pub(crate) running: bool,
    pub(crate) progress_total: usize,
    pub(crate) progress_done: usize,
    progress_failed: usize,
    progress_skipped: usize,
    progress_cancelled: usize,
    scan_rx: Option<Receiver<ScanEvent>>,
    scan_pending: usize,
    tool_discovery: Option<Receiver<Option<ToolPaths>>>,
    job_rx: Option<Receiver<JobEvent>>,
    job_row_indices: Vec<usize>,
    /// Per-job translation flag, parallel to `job_row_indices`; decides whether
    /// this row shows a 4-step or a 6-step pipeline.
    job_translate: Vec<bool>,
    runtime_translation: Option<Arc<RwLock<TranslationConfig>>>,
    cancel: Option<Arc<AtomicBool>>,
    next_scan_token: u64,
}

impl AppState {
    pub fn load() -> Self {
        let path = config_path().unwrap_or_else(|_| PathBuf::from("config.json"));
        let config = load_from(&path);
        let mut state = Self::from_config(path, config);
        state.start_tool_discovery();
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
            job_translate: Vec::new(),
            runtime_translation: None,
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

    fn start_tool_discovery(&mut self) {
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

    pub fn clear_files(&mut self) {
        if self.is_busy() {
            return;
        }
        self.rows.clear();
        self.last_failure = None;
        self.progress_total = 0;
        self.progress_done = 0;
        self.progress_failed = 0;
        self.progress_skipped = 0;
        self.progress_cancelled = 0;
        self.last_status = "已清空文件列表".to_owned();
    }

    /// Removes one row. The UI passes its current list index; the queue is
    /// stable only while no job or scan is running, so busy states are ignored.
    pub fn remove_file(&mut self, row_index: usize) {
        if self.is_busy() || row_index >= self.rows.len() {
            return;
        }
        let row = self.rows.remove(row_index);
        log::info!("removed {}", row.source.display());
        if self
            .notes_editor
            .as_ref()
            .is_some_and(|editor| editor.row_index == row_index)
        {
            self.notes_editor = None;
        } else if let Some(editor) = self.notes_editor.as_mut()
            && editor.row_index > row_index
        {
            editor.row_index -= 1;
        }
        match self.metadata_lookup_row {
            Some(index) if index == row_index => {
                self.metadata_lookup = None;
                self.metadata_lookup_row = None;
            }
            Some(index) if index > row_index => {
                self.metadata_lookup_row = Some(index - 1);
            }
            _ => {}
        }
        let name = file_name(&row.source);
        if self
            .last_failure
            .as_ref()
            .is_some_and(|failure| failure.file_name == name)
        {
            self.last_failure = None;
        }
        self.last_status = format!("已移除 {name}");
    }

    pub fn select_chinese_track(&mut self, row_index: usize, option_index: usize) {
        let translation_enabled = self.config.translation.enabled;
        let Some(row) = self.rows.get_mut(row_index) else {
            return;
        };
        if row.status.is_active() {
            return;
        }
        row.chinese_id = if option_index == 0 {
            None
        } else {
            row.track_options
                .get(option_index - 1)
                .map(|track| track.id)
        };
        row.update_manual_selection(translation_enabled);
    }

    pub fn select_english_track(&mut self, row_index: usize, option_index: usize) {
        let translation_enabled = self.config.translation.enabled;
        let Some(row) = self.rows.get_mut(row_index) else {
            return;
        };
        if row.status.is_active() {
            return;
        }
        row.english_id = if option_index == 0 {
            None
        } else {
            row.track_options
                .get(option_index - 1)
                .map(|track| track.id)
        };
        row.update_manual_selection(translation_enabled);
    }

    pub fn set_ai_translate(&mut self, row_index: usize, value: bool) {
        let translation_enabled = self.config.translation.enabled;
        let Some(row) = self.rows.get_mut(row_index) else {
            return;
        };
        if row.status.is_active() {
            return;
        }
        row.ai_translate = value;
        row.update_manual_selection(translation_enabled);
    }

    pub fn open_notes_editor(&mut self, row_index: usize) {
        let Some(row) = self.rows.get(row_index) else {
            return;
        };
        let text = row.notes.clone();
        let query = row
            .source
            .file_stem()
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

    pub fn close_notes_editor(&mut self) {
        self.notes_editor = None;
        self.metadata_lookup = None;
        self.metadata_lookup_row = None;
    }

    pub fn set_notes_text(&mut self, text: String) {
        if let Some(editor) = self.notes_editor.as_mut() {
            editor.text = text;
        }
    }

    pub fn set_notes_query(&mut self, query: String) {
        if let Some(editor) = self.notes_editor.as_mut() {
            editor.query = query;
        }
    }

    pub fn open_tool_settings(&mut self) {
        self.show_tool_settings = true;
    }

    pub fn close_tool_settings(&mut self) {
        self.show_tool_settings = false;
    }

    pub fn open_translation_settings(&mut self) {
        self.translation_input = self.config.translation.clone();
        self.metadata_input = self.config.metadata.clone();
        self.translation_status = if self.config.translation.enabled {
            format!(
                "AI 翻译已启用：{} / {}",
                self.config.translation.provider, self.config.translation.model
            )
        } else {
            "AI 翻译未启用".to_owned()
        };
        self.show_translation_settings = true;
    }

    pub fn close_translation_settings(&mut self) {
        self.show_translation_settings = false;
        self.translation_probe = None;
    }

    pub fn counts(&self) -> (usize, usize, usize) {
        let ready = self
            .rows
            .iter()
            .filter(|row| row.status == RowStatus::Ready)
            .count();
        let warn = self
            .rows
            .iter()
            .filter(|row| row.status == RowStatus::NeedsConfirmation)
            .count();
        let done = self
            .rows
            .iter()
            .filter(|row| row.status == RowStatus::Finished)
            .count();
        (ready, warn, done)
    }

    pub(crate) fn status_kind(row: &FileRow) -> i32 {
        match row.status {
            RowStatus::Ready | RowStatus::Finished => 0,
            RowStatus::NeedsConfirmation | RowStatus::AwaitingScan | RowStatus::Scanning => 1,
            RowStatus::Processing => 2,
            RowStatus::Waiting | RowStatus::Skipped | RowStatus::Cancelled => 3,
            RowStatus::NeedsTools | RowStatus::Failed => 4,
        }
    }

    pub fn start_jobs(&mut self) {
        if self.running {
            return;
        }
        if self.is_busy() {
            self.last_status = "正在扫描字幕轨道，请稍候".to_owned();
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
        let mut translate_flags = Vec::new();
        for (index, row) in self.rows.iter_mut().enumerate() {
            let Some(english_id) = row.english_id else {
                log::warn!(
                    "skipping {}: missing English subtitle track",
                    row.source.display()
                );
                row.status = RowStatus::Skipped;
                row.error = Some("缺少英文字幕轨道".to_owned());
                row.clear_stage();
                continue;
            };
            if row.ai_translate && !translation_enabled {
                log::warn!(
                    "skipping {}: AI translation is checked but the feature is disabled",
                    row.source.display()
                );
                row.status = RowStatus::Skipped;
                row.error = Some("已勾选 AI 翻译，但翻译功能未启用".to_owned());
                row.clear_stage();
                continue;
            }
            if !row.ai_translate && row.chinese_id.is_none() {
                log::warn!(
                    "skipping {}: missing Chinese track and AI translation is unchecked",
                    row.source.display()
                );
                row.status = RowStatus::Skipped;
                row.error = Some("缺少中文字幕，且未勾选 AI 翻译".to_owned());
                row.clear_stage();
                continue;
            }
            let chinese_id = if row.ai_translate {
                None
            } else {
                row.chinese_id
            };
            requests.push(JobRequest {
                source: row.source.clone(),
                chinese_id,
                english_id,
                translate: row.ai_translate,
                notes: row.notes.clone(),
            });
            row_indices.push(index);
            translate_flags.push(row.ai_translate);
            row.set_stage(JobStage::WaitingExtract, row.ai_translate);
            row.status = RowStatus::Waiting;
            row.error = None;
        }
        if requests.is_empty() {
            self.last_status = "没有可处理的文件，请先选择英文字幕轨道".to_owned();
            return;
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let runtime_translation = Arc::new(RwLock::new(self.config.translation.clone()));
        self.cancel = Some(cancel.clone());
        self.runtime_translation = Some(runtime_translation.clone());
        self.job_row_indices = row_indices;
        self.job_translate = translate_flags;
        log::info!(
            "starting job batch with {} file(s), translation={translation_enabled}",
            self.job_row_indices.len()
        );
        self.job_rx = Some(spawn_jobs(
            tools,
            requests,
            cancel,
            self.config.translation.file_concurrency,
            runtime_translation,
        ));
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
            self.runtime_translation = None;
            let mut first_failure = None;
            for &row_index in &self.job_row_indices {
                if let Some(row) = self.rows.get_mut(row_index)
                    && row.status.is_active()
                {
                    row.status = RowStatus::Failed;
                    row.error = Some("任务队列意外结束".to_owned());
                    row.clear_stage();
                    if first_failure.is_none() {
                        first_failure = Some(FailureInfo {
                            file_name: file_name(&row.source),
                            error: "任务队列意外结束".to_owned(),
                        });
                    }
                    self.progress_done += 1;
                    self.progress_failed += 1;
                }
            }
            if let Some(failure) = first_failure {
                self.last_failure = Some(failure);
            }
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
            JobEvent::Stage { index, .. }
            | JobEvent::Progress { index, .. }
            | JobEvent::Finished { index, .. }
            | JobEvent::Failed { index, .. }
            | JobEvent::Skipped { index, .. }
            | JobEvent::Cancelled { index, .. } => *index,
        };
        let Some(&row_index) = self.job_row_indices.get(index) else {
            return;
        };
        let Some(row) = self.rows.get_mut(row_index) else {
            return;
        };
        match event {
            JobEvent::Stage { stage, .. } => {
                let translate = self.job_translate.get(index).copied().unwrap_or(false);
                row.set_stage(stage, translate);
                row.status = match stage {
                    JobStage::WaitingExtract | JobStage::QueuedForTranslation => RowStatus::Waiting,
                    JobStage::Extracting | JobStage::Translating | JobStage::Merging => {
                        RowStatus::Processing
                    }
                };
                log::debug!(
                    "{}: stage {:?} ({}/{})",
                    row.source.display(),
                    stage,
                    row.stage_step,
                    row.stage_total
                );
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
            JobEvent::Skipped { reason, .. } => {
                row.status = RowStatus::Skipped;
                row.error = Some(reason.clone());
                row.progress_note = None;
                let file_name = file_name(&row.source);
                self.progress_done += 1;
                self.progress_skipped += 1;
                log::info!("skipped {file_name}: {reason}");
                self.last_status = format!("跳过 {file_name}：{reason}");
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
            row.clear_stage();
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

    pub fn save_notes_editor(&mut self) -> Result<()> {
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

    pub fn start_metadata_lookup(&mut self) {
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

    pub fn fill_notes_from_lookup(&mut self) {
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

    pub fn start_translation_probe(&mut self) {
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
        let was_running = self.running;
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
        if let Some(runtime) = &self.runtime_translation {
            *runtime.write().expect("translation config lock") = self.config.translation.clone();
        }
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
        self.last_status = if was_running {
            "翻译设置已保存；尚未开始的文件将使用新设置".to_owned()
        } else {
            "翻译设置已保存".to_owned()
        };
        self.refresh_row_statuses();
        log::info!("saved translation settings: {:?}", self.config.translation);
        Ok(())
    }

    pub fn refresh_row_statuses(&mut self) {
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

fn track_option(track: &MkvTrack, uncertain: bool) -> TrackOption {
    let name = track.properties.track_name.as_deref().unwrap_or("未命名");
    let language = track
        .properties
        .language_ietf
        .as_deref()
        .or(track.properties.language.as_deref())
        .unwrap_or("未知语言");
    let marker = if uncertain { "！" } else { "" };
    TrackOption {
        id: track.id,
        label: format!(
            "{marker}#{} {} [{}] {}",
            track.id, name, language, track.codec
        ),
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
    fn ambiguous_track_candidates_are_marked_with_an_exclamation_mark() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let metadata = crate::metadata::MkvMetadata {
            tracks: vec![
                crate::metadata::MkvTrack {
                    id: 1,
                    track_type: "subtitles".to_owned(),
                    codec: "S_TEXT/UTF8".to_owned(),
                    properties: crate::metadata::TrackProperties {
                        language_ietf: Some("zh-Hans".to_owned()),
                        ..Default::default()
                    },
                },
                crate::metadata::MkvTrack {
                    id: 2,
                    track_type: "subtitles".to_owned(),
                    codec: "S_TEXT/UTF8".to_owned(),
                    properties: crate::metadata::TrackProperties {
                        language_ietf: Some("zh-Hans".to_owned()),
                        ..Default::default()
                    },
                },
                crate::metadata::MkvTrack {
                    id: 3,
                    track_type: "subtitles".to_owned(),
                    codec: "S_TEXT/UTF8".to_owned(),
                    properties: crate::metadata::TrackProperties {
                        language_ietf: Some("en".to_owned()),
                        ..Default::default()
                    },
                },
            ],
        };
        let mut row = FileRow::new(directory.path().join("Movie.mkv"), RowStatus::Ready, 1);

        row.apply_metadata(metadata, false);

        let marked = row
            .track_options
            .iter()
            .filter(|track| track.label.starts_with('！'))
            .map(|track| track.id)
            .collect::<Vec<_>>();
        assert_eq!(marked, vec![1, 2]);
        assert_eq!(row.chinese_id, Some(1));
        assert_eq!(row.english_id, Some(3));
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
    fn removes_only_the_selected_row() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let first = directory.path().join("First.mkv");
        let second = directory.path().join("Second.mkv");
        let third = directory.path().join("Third.mkv");
        let mut state = state_in(directory.path());
        state.rows.push(FileRow::new(first, RowStatus::Ready, 1));
        state.rows.push(FileRow::new(second, RowStatus::Ready, 2));
        state
            .rows
            .push(FileRow::new(third.clone(), RowStatus::Ready, 3));

        state.remove_file(1);

        assert_eq!(state.rows.len(), 2);
        assert_eq!(state.rows[0].scan_token, 1);
        assert_eq!(state.rows[1].source, third);
        assert!(state.last_status.contains("Second.mkv"));
    }

    #[test]
    fn saves_translation_settings_while_running_and_updates_runtime() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut state = state_in(directory.path());
        state.running = true;
        state.translation_input.batch_cues = 55;
        state.translation_input.base_url = "https://example.com/v1".to_owned();
        state.translation_input.api_key_env = "DEEPSEEK_API_KEY".to_owned();
        let runtime = Arc::new(RwLock::new(TranslationConfig::default()));
        state.runtime_translation = Some(runtime.clone());

        state
            .save_translation_settings()
            .expect("save while running");

        assert!(state.running);
        assert_eq!(state.config.translation.batch_cues, 55);
        assert_eq!(runtime.read().expect("runtime config").batch_cues, 55);
        assert!(state.last_status.contains("尚未开始"));
    }

    #[test]
    fn remove_is_ignored_while_a_job_is_running() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut state = state_in(directory.path());
        state.rows.push(FileRow::new(
            directory.path().join("Movie.mkv"),
            RowStatus::Ready,
            1,
        ));
        state.running = true;

        state.remove_file(0);

        assert_eq!(state.rows.len(), 1);
    }

    #[test]
    fn clear_files_resets_progress_counters() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut state = state_in(directory.path());
        state.rows.push(FileRow::new(
            directory.path().join("Movie.mkv"),
            RowStatus::Finished,
            1,
        ));
        state.progress_total = 3;
        state.progress_done = 2;
        state.progress_failed = 1;
        state.progress_skipped = 1;
        state.progress_cancelled = 0;

        state.clear_files();

        assert!(state.rows.is_empty());
        assert_eq!(state.progress_total, 0);
        assert_eq!(state.progress_done, 0);
        assert_eq!(state.progress_failed, 0);
        assert_eq!(state.progress_skipped, 0);
        assert_eq!(state.progress_cancelled, 0);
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

        assert!(error.to_string().contains("mkvmerge"));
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

    #[test]
    fn waiting_rows_show_step_numbers() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut state = state_in(directory.path());
        state.rows.push(FileRow::new(
            directory.path().join("Movie.mkv"),
            RowStatus::Waiting,
            1,
        ));
        state.rows[0].set_stage(JobStage::WaitingExtract, true);

        assert_eq!(state.rows[0].status_text(), "1/6 等待提取");
    }

    #[test]
    fn translating_rows_combine_step_and_batch_progress() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut state = state_in(directory.path());
        state.rows.push(FileRow::new(
            directory.path().join("Movie.mkv"),
            RowStatus::Processing,
            1,
        ));
        state.rows[0].set_stage(JobStage::Translating, true);
        state.rows[0].progress_note = Some("翻译中 3/12".to_owned());

        assert_eq!(state.rows[0].status_text(), "4/6 翻译中 3/12");
    }

    #[test]
    fn files_with_existing_chinese_use_four_steps() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut state = state_in(directory.path());
        state.rows.push(FileRow::new(
            directory.path().join("Movie.mkv"),
            RowStatus::Processing,
            1,
        ));
        state.rows[0].set_stage(JobStage::Merging, false);

        assert_eq!(state.rows[0].status_text(), "3/4 合并中");
    }

    #[test]
    fn finished_rows_show_the_final_step() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut state = state_in(directory.path());
        state.rows.push(FileRow::new(
            directory.path().join("Movie.mkv"),
            RowStatus::Processing,
            1,
        ));
        state.rows[0].set_stage(JobStage::Merging, true);
        state.rows[0].status = RowStatus::Finished;

        assert_eq!(state.rows[0].status_text(), "6/6 完成");
    }

    #[test]
    fn waiting_rows_reject_ai_and_track_changes() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut state = state_in(directory.path());
        state.rows.push(FileRow::new(
            directory.path().join("Movie.mkv"),
            RowStatus::Waiting,
            1,
        ));

        state.set_ai_translate(0, true);
        state.select_english_track(0, 1);

        assert!(!state.rows[0].ai_translate);
        assert!(state.rows[0].english_id.is_none());
    }

    #[test]
    fn start_skips_files_without_english_and_clears_step_fields() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut state = state_in(directory.path());
        state.tools = Some(ToolPaths {
            mkvmerge: PathBuf::from("missing-mkvmerge"),
            mkvextract: PathBuf::from("missing-mkvextract"),
        });
        state.rows.push(FileRow::new(
            directory.path().join("Movie.mkv"),
            RowStatus::Ready,
            1,
        ));
        state.rows[0].set_stage(JobStage::Merging, true);

        state.start_jobs();

        assert_eq!(state.rows[0].status, RowStatus::Skipped);
        assert_eq!(state.rows[0].status_text(), "跳过：缺少英文字幕轨道");
        assert!(state.rows[0].stage.is_none());
        assert_eq!(state.rows[0].stage_step, 0);
        assert_eq!(state.rows[0].stage_total, 0);
    }

    #[test]
    fn disconnected_queue_fails_active_rows_instead_of_leaving_them_locked() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let mut state = state_in(directory.path());
        state.rows.push(FileRow::new(
            directory.path().join("Movie.mkv"),
            RowStatus::Processing,
            1,
        ));
        state.rows[0].set_stage(JobStage::Extracting, true);
        state.job_row_indices = vec![0];
        state.job_translate = vec![true];
        state.running = true;
        let (sender, receiver) = mpsc::channel();
        drop(sender);
        state.job_rx = Some(receiver);

        state.handle_job_events();

        assert_eq!(state.rows[0].status, RowStatus::Failed);
        assert!(!state.rows[0].status.is_active());
        assert_eq!(state.progress_failed, 1);
        assert!(state.rows[0].stage.is_none());
        let failure = state.last_failure.as_ref().expect("remembered failure");
        assert_eq!(failure.file_name, "Movie.mkv");
        assert_eq!(failure.error, "任务队列意外结束");
    }
}
