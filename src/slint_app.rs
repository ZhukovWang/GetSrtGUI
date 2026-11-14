//! 把 `AppState` 接到 Slint 界面上的轻量绑定层。

use crate::app::AppState;
use crate::logging;
use crate::settings::{
    MAX_BATCH_CHARS, MAX_BATCH_CUES, MAX_OUTPUT_TOKENS, MetadataConfig, OutputMode,
};
use crate::ui::{FileEntry, MainWindow};
use anyhow::Result;
use slint::{ComponentHandle, Model, ModelRc, SharedString, Timer, TimerMode, VecModel};
use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

struct UiState {
    state: Rc<RefCell<AppState>>,
    model: Rc<VecModel<FileEntry>>,
    signatures: RefCell<Vec<String>>,
    tool_open: Cell<bool>,
    translation_open: Cell<bool>,
    notes_open: Cell<bool>,
}

pub fn run() -> Result<()> {
    let state = Rc::new(RefCell::new(AppState::load()));
    let ui = MainWindow::new()?;
    ui.set_ui_font_family(crate::ui::system_ui_font().into());

    let model = Rc::new(VecModel::<FileEntry>::default());
    ui.set_files(ModelRc::from(model.clone()));

    let ctx = Rc::new(UiState {
        state: state.clone(),
        model,
        signatures: RefCell::new(Vec::new()),
        tool_open: Cell::new(false),
        translation_open: Cell::new(false),
        notes_open: Cell::new(false),
    });

    register_callbacks(&ui, &ctx);
    refresh(&ui, &ctx);

    let timer = Timer::default();
    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        timer.start(TimerMode::Repeated, Duration::from_millis(100), move || {
            if let Some(ui) = weak.upgrade() {
                refresh(&ui, &ctx);
            }
        });
    }

    ui.run()?;
    Ok(())
}

fn register_callbacks(ui: &MainWindow, ctx: &Rc<UiState>) {
    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_add_files(move || {
            if ctx.state.borrow().is_busy() {
                return;
            }
            let Some(files) = rfd::FileDialog::new()
                .add_filter("MKV 视频", &["mkv"])
                .pick_files()
            else {
                return;
            };
            ctx.state.borrow_mut().add_paths(&files);
            refresh_weak(&weak, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_choose_folder(move || {
            if ctx.state.borrow().is_busy() {
                return;
            }
            let Some(folder) = rfd::FileDialog::new().pick_folder() else {
                return;
            };
            ctx.state.borrow_mut().add_paths(&[folder]);
            refresh_weak(&weak, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_clear_files(move || {
            ctx.state.borrow_mut().clear_files();
            refresh_weak(&weak, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_remove_file(move |index| {
            ctx.state.borrow_mut().remove_file(index.max(0) as usize);
            refresh_weak(&weak, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_start_jobs(move || {
            ctx.state.borrow_mut().start_jobs();
            refresh_weak(&weak, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_cancel_jobs(move || {
            ctx.state.borrow_mut().cancel_jobs();
            refresh_weak(&weak, &ctx);
        });
    }

    ui.on_open_log(logging::open_log);

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_open_tool_settings(move || {
            ctx.state.borrow_mut().open_tool_settings();
            refresh_weak(&weak, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_open_translation_settings(move || {
            ctx.state.borrow_mut().open_translation_settings();
            refresh_weak(&weak, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_toggle_all_ai(move |value| {
            ctx.state.borrow_mut().set_all_ai(value);
            refresh_weak(&weak, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_ai_toggled(move |index, value| {
            ctx.state
                .borrow_mut()
                .set_ai_translate(index.max(0) as usize, value);
            refresh_weak(&weak, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_chinese_selected(move |index, option| {
            ctx.state
                .borrow_mut()
                .select_chinese_track(index.max(0) as usize, option.max(0) as usize);
            refresh_weak(&weak, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_english_selected(move |index, option| {
            ctx.state
                .borrow_mut()
                .select_english_track(index.max(0) as usize, option.max(0) as usize);
            refresh_weak(&weak, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_notes_clicked(move |index| {
            ctx.state
                .borrow_mut()
                .open_notes_editor(index.max(0) as usize);
            refresh_weak(&weak, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_drop_files(move |event| {
            let paths = event
                .data
                .file_paths()
                .map(|paths| paths.map(PathBuf::from).collect::<Vec<_>>())
                .unwrap_or_default();
            if !paths.is_empty() {
                if ctx.state.borrow().is_busy() {
                    log::warn!("ignoring dropped files while a batch or scan is running");
                    return;
                }
                ctx.state.borrow_mut().add_paths(&paths);
                refresh_weak(&weak, &ctx);
            }
        });
    }

    // ── 工具设置 ─────────────────────────────────────────────
    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_tool_browse(move || {
            let Some(folder) = rfd::FileDialog::new().pick_folder() else {
                return;
            };
            let text = folder.display().to_string();
            ctx.state.borrow_mut().tool_directory_input = text.clone();
            if let Some(ui) = weak.upgrade() {
                ui.set_tool_dir(text.into());
            }
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_tool_detect(move || {
            let Some(ui) = weak.upgrade() else { return };
            let dir = ui.get_tool_dir().to_string();
            let result = {
                let mut state = ctx.state.borrow_mut();
                state.tool_directory_input = dir;
                state.detect_tool_directory()
            };
            if let Err(error) = result {
                ctx.state.borrow_mut().tool_status = format!("检测失败：{error}");
            }
            refresh(&ui, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_tool_save(move || {
            let Some(ui) = weak.upgrade() else { return };
            let dir = ui.get_tool_dir().to_string();
            let result = {
                let mut state = ctx.state.borrow_mut();
                state.tool_directory_input = dir;
                state.save_tool_directory()
            };
            if let Err(error) = result {
                ctx.state.borrow_mut().tool_status = format!("保存失败：{error}");
            }
            refresh(&ui, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_close_tool_settings(move || {
            ctx.state.borrow_mut().close_tool_settings();
            refresh_weak(&weak, &ctx);
        });
    }

    // ── 翻译设置 ─────────────────────────────────────────────
    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_provider_changed(move |index| {
            let Some(ui) = weak.upgrade() else { return };
            let provider = match index {
                0 => "deepseek",
                1 => "openai",
                2 => "ollama",
                _ => "custom",
            };
            {
                let mut state = ctx.state.borrow_mut();
                state.translation_input.provider = provider.to_owned();
                state.translation_input.apply_provider_preset(provider);
                let input = state.translation_input.clone();
                drop(state);
                ui.set_settings_base_url(input.base_url.into());
                ui.set_settings_model(input.model.into());
                ui.set_settings_key(input.api_key.into());
                ui.set_settings_key_env(input.api_key_env.into());
            }
            refresh(&ui, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_output_mode_changed(move |index| {
            let mode = match index {
                1 => OutputMode::BilingualSeparate,
                2 => OutputMode::ChineseOnly,
                _ => OutputMode::BilingualSameCue,
            };
            ctx.state.borrow_mut().translation_input.output_mode = mode;
            refresh_weak(&weak, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_glossary_browse(move || {
            let Some(path) = rfd::FileDialog::new()
                .add_filter("术语表", &["json", "txt", "tsv"])
                .pick_file()
            else {
                return;
            };
            if let Some(ui) = weak.upgrade() {
                ui.set_settings_glossary_path(path.display().to_string().into());
            }
            ctx.state.borrow_mut().translation_input.glossary_path = Some(path);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_detect_translation(move || {
            let Some(ui) = weak.upgrade() else { return };
            {
                let mut state = ctx.state.borrow_mut();
                apply_translation_ui(&ui, &mut state);
                state.start_translation_probe();
            }
            refresh(&ui, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_save_translation(move || {
            let Some(ui) = weak.upgrade() else { return };
            let result = {
                let mut state = ctx.state.borrow_mut();
                apply_translation_ui(&ui, &mut state);
                state.save_translation_settings()
            };
            match result {
                Ok(()) => {
                    let mut state = ctx.state.borrow_mut();
                    state.close_translation_settings();
                }
                Err(error) => {
                    ctx.state.borrow_mut().translation_status = format!("保存失败：{error}");
                }
            }
            refresh(&ui, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_close_translation_settings(move || {
            ctx.state.borrow_mut().close_translation_settings();
            refresh_weak(&weak, &ctx);
        });
    }

    // ── 影片说明 ─────────────────────────────────────────────
    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_notes_lookup(move || {
            let Some(ui) = weak.upgrade() else { return };
            let query = ui.get_notes_query().to_string();
            {
                let mut state = ctx.state.borrow_mut();
                state.set_notes_query(query);
                state.start_metadata_lookup();
            }
            refresh(&ui, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_notes_fill(move || {
            let Some(ui) = weak.upgrade() else { return };
            let text = {
                let mut state = ctx.state.borrow_mut();
                state.fill_notes_from_lookup();
                state
                    .notes_editor
                    .as_ref()
                    .map(|editor| editor.text.clone())
                    .unwrap_or_default()
            };
            ui.set_notes_text(text.into());
            refresh(&ui, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_notes_save(move || {
            let Some(ui) = weak.upgrade() else { return };
            let text = ui.get_notes_text().to_string();
            let result = {
                let mut state = ctx.state.borrow_mut();
                state.set_notes_text(text);
                state.save_notes_editor()
            };
            if let Err(error) = result
                && let Some(editor) = ctx.state.borrow_mut().notes_editor.as_mut()
            {
                editor.error = Some(format!("保存失败：{error}"));
            }
            refresh(&ui, &ctx);
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_notes_clear(move || {
            let Some(ui) = weak.upgrade() else { return };
            ctx.state.borrow_mut().set_notes_text(String::new());
            ui.set_notes_text("".into());
        });
    }

    {
        let ctx = ctx.clone();
        let weak = ui.as_weak();
        ui.on_close_notes(move || {
            ctx.state.borrow_mut().close_notes_editor();
            refresh_weak(&weak, &ctx);
        });
    }
}

fn refresh_weak(weak: &slint::Weak<MainWindow>, ctx: &Rc<UiState>) {
    if let Some(ui) = weak.upgrade() {
        refresh(&ui, ctx);
    }
}

fn refresh(ui: &MainWindow, ctx: &UiState) {
    let mut state = ctx.state.borrow_mut();
    state.handle_events();

    sync_model(ctx, &state);

    let (ready, warn, done) = state.counts();
    ui.set_ready_count(ready as i32);
    ui.set_warn_count(warn as i32);
    ui.set_done_count(done as i32);
    ui.set_busy(state.is_busy());
    ui.set_running(state.running);
    ui.set_tools_ready(state.tools.is_some());
    ui.set_translation_enabled(state.config.translation.enabled);
    ui.set_all_ai(!state.rows.is_empty() && state.rows.iter().all(|row| row.ai_translate));
    ui.set_status_text(state.last_status.clone().into());
    ui.set_failure_text(
        state
            .last_failure
            .as_ref()
            .map(|failure| {
                let reason = failure.error.lines().next().unwrap_or_default();
                let mut text = format!("最近失败：{}：{reason}", failure.file_name);
                if text.chars().count() > 120 {
                    text = text.chars().take(117).collect::<String>() + "…";
                }
                text
            })
            .unwrap_or_default()
            .into(),
    );
    let total = state.progress_total;
    let done = state.progress_done;
    ui.set_progress(if total == 0 {
        0.0
    } else {
        done as f32 / total as f32
    });
    ui.set_progress_label(
        if total == 0 {
            String::new()
        } else {
            format!("{done} / {total}")
        }
        .into(),
    );

    // 工具设置
    let tool_want = state.show_tool_settings;
    if tool_want && !ctx.tool_open.get() {
        populate_tool(ui, &state);
    }
    ctx.tool_open.set(tool_want);
    ui.set_show_tool_settings(tool_want);
    if tool_want {
        ui.set_tool_status(state.tool_status.clone().into());
    }

    // 翻译设置
    let translation_want = state.show_translation_settings;
    if translation_want && !ctx.translation_open.get() {
        populate_translation(ui, &state);
    }
    ctx.translation_open.set(translation_want);
    ui.set_show_translation_settings(translation_want);
    if translation_want {
        ui.set_translation_status(state.translation_status.clone().into());
        ui.set_probing(state.translation_probe.is_some());
    }

    // 影片说明
    let notes_want = state.notes_editor.is_some();
    if notes_want && !ctx.notes_open.get() {
        populate_notes(ui, &state);
    }
    if notes_want {
        sync_notes_live(ui, &state);
    }
    ctx.notes_open.set(notes_want);
    ui.set_show_notes(notes_want);
}

fn sync_model(ctx: &UiState, state: &AppState) {
    let rows = &state.rows;
    while ctx.model.row_count() > rows.len() {
        ctx.model.remove(ctx.model.row_count() - 1);
        ctx.signatures.borrow_mut().pop();
    }
    for (index, row) in rows.iter().enumerate() {
        let signature = row_signature(row, index);
        let signatures = ctx.signatures.borrow();
        if index >= ctx.model.row_count() {
            drop(signatures);
            ctx.model.push(file_entry(row, index));
            ctx.signatures.borrow_mut().push(signature);
        } else if signatures.get(index) != Some(&signature) {
            drop(signatures);
            ctx.model.set_row_data(index, file_entry(row, index));
            ctx.signatures.borrow_mut()[index] = signature;
        }
    }
}

fn row_signature(row: &crate::app::FileRow, index: usize) -> String {
    format!(
        "{index}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{}\u{1f}{:?}\u{1f}{:?}\u{1f}{}",
        row.source.display(),
        row.ai_translate,
        row.notes,
        row.status_text(),
        row.warnings.join("|"),
        row.chinese_id,
        row.english_id,
        row.track_options
            .iter()
            .map(|track| format!("{}:{}", track.id, track.label))
            .collect::<Vec<_>>()
            .join("|")
    )
}

fn file_entry(row: &crate::app::FileRow, index: usize) -> FileEntry {
    let mut chinese = vec![SharedString::from(if row.ai_translate {
        "无中文字幕（AI 翻译）"
    } else {
        "无中文字幕"
    })];
    chinese.extend(
        row.track_options
            .iter()
            .map(|track| SharedString::from(track.label.clone())),
    );
    let chinese_index = row
        .chinese_id
        .and_then(|id| {
            row.track_options
                .iter()
                .position(|track| track.id == id)
                .map(|position| position + 1)
        })
        .unwrap_or(0) as i32;

    let mut english = vec![SharedString::from("请选择")];
    english.extend(
        row.track_options
            .iter()
            .map(|track| SharedString::from(track.label.clone())),
    );
    let english_index = row
        .english_id
        .and_then(|id| {
            row.track_options
                .iter()
                .position(|track| track.id == id)
                .map(|position| position + 1)
        })
        .unwrap_or(0) as i32;

    FileEntry {
        key: index as i32,
        name: row
            .source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("<无法显示文件名>")
            .into(),
        path: row.source.display().to_string().into(),
        chinese: ModelRc::new(VecModel::from(chinese)),
        chinese_index,
        english: ModelRc::new(VecModel::from(english)),
        english_index,
        ai: row.ai_translate,
        has_notes: !row.notes.trim().is_empty(),
        locked: row.status == crate::app::RowStatus::Processing,
        status: row.status_text().into(),
        status_kind: AppState::status_kind(row),
    }
}

fn populate_tool(ui: &MainWindow, state: &AppState) {
    ui.set_tool_dir(state.tool_directory_input.clone().into());
    ui.set_tool_status(state.tool_status.clone().into());
    ui.set_tool_config_path(format!("配置文件：{}", state.config_path.display()).into());
}

fn populate_translation(ui: &MainWindow, state: &AppState) {
    let input = &state.translation_input;
    ui.set_settings_enabled(input.enabled);
    ui.set_settings_provider_index(provider_index(&input.provider));
    ui.set_settings_base_url(input.base_url.clone().into());
    ui.set_settings_model(input.model.clone().into());
    ui.set_settings_key(input.api_key.clone().into());
    ui.set_settings_key_env(input.api_key_env.clone().into());
    ui.set_settings_target_language(input.target_language.clone().into());
    ui.set_settings_output_mode(output_index(input.output_mode));
    ui.set_settings_tmdb_key(state.metadata_input.tmdb_api_key.clone().into());
    ui.set_settings_tmdb_key_env(state.metadata_input.tmdb_api_key_env.clone().into());
    ui.set_settings_batch(input.batch_cues as i32);
    ui.set_settings_batch_chars(input.batch_chars as i32);
    ui.set_settings_context(input.context_cues as i32);
    ui.set_settings_concurrency(input.concurrency as i32);
    ui.set_settings_file_concurrency(input.file_concurrency as i32);
    ui.set_settings_timeout(input.timeout_seconds as i32);
    ui.set_settings_retries(input.max_retries as i32);
    ui.set_settings_max_tokens(input.max_output_tokens as i32);
    ui.set_settings_temperature(format!("{:.2}", input.temperature).into());
    ui.set_settings_glossary(input.auto_glossary);
    ui.set_settings_polish(input.polish);
    ui.set_settings_review(input.review);
    ui.set_settings_glossary_path(
        input
            .glossary_path
            .as_deref()
            .map(|path| path.display().to_string())
            .unwrap_or_default()
            .into(),
    );
    ui.set_translation_status(state.translation_status.clone().into());
    ui.set_probing(state.translation_probe.is_some());
}

fn populate_notes(ui: &MainWindow, state: &AppState) {
    let Some(editor) = &state.notes_editor else {
        return;
    };
    let source = state
        .rows
        .get(editor.row_index)
        .map(|row| row.source.display().to_string())
        .unwrap_or_default();
    ui.set_notes_source(source.into());
    ui.set_notes_text(editor.text.clone().into());
    ui.set_notes_query(editor.query.clone().into());
}

fn sync_notes_live(ui: &MainWindow, state: &AppState) {
    let Some(editor) = &state.notes_editor else {
        return;
    };
    ui.set_notes_status(
        editor
            .error
            .clone()
            .unwrap_or_else(|| editor.lookup_status.clone())
            .into(),
    );
    ui.set_notes_result(
        editor
            .lookup_result
            .as_ref()
            .map(|info| info.summary())
            .unwrap_or_default()
            .into(),
    );
    ui.set_notes_lookup_running(state.metadata_lookup.is_some());
}

fn apply_translation_ui(ui: &MainWindow, state: &mut AppState) {
    let input = &mut state.translation_input;
    input.enabled = ui.get_settings_enabled();
    input.base_url = ui.get_settings_base_url().to_string();
    input.model = ui.get_settings_model().to_string();
    input.api_key = ui.get_settings_key().to_string();
    input.api_key_env = ui.get_settings_key_env().to_string();
    input.target_language = ui.get_settings_target_language().to_string();
    input.output_mode = match ui.get_settings_output_mode() {
        1 => OutputMode::BilingualSeparate,
        2 => OutputMode::ChineseOnly,
        _ => OutputMode::BilingualSameCue,
    };
    input.batch_cues = (ui.get_settings_batch().max(1) as usize).min(MAX_BATCH_CUES);
    input.batch_chars = (ui.get_settings_batch_chars().max(500) as usize).min(MAX_BATCH_CHARS);
    input.context_cues = (ui.get_settings_context().max(0) as usize).min(20);
    input.concurrency = (ui.get_settings_concurrency().max(1) as usize).min(8);
    input.file_concurrency = (ui.get_settings_file_concurrency().max(1) as usize).min(8);
    input.timeout_seconds = (ui.get_settings_timeout().max(10) as u64).min(600);
    input.max_retries = (ui.get_settings_retries().max(0) as u32).min(10);
    input.max_output_tokens = (ui.get_settings_max_tokens().max(512) as u32).min(MAX_OUTPUT_TOKENS);
    input.temperature = ui
        .get_settings_temperature()
        .to_string()
        .trim()
        .parse::<f32>()
        .unwrap_or(0.3)
        .clamp(0.0, 2.0);
    input.auto_glossary = ui.get_settings_glossary();
    input.polish = ui.get_settings_polish();
    input.review = ui.get_settings_review();
    let glossary = ui.get_settings_glossary_path().to_string();
    input.glossary_path = if glossary.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(glossary.trim()))
    };

    state.metadata_input = MetadataConfig {
        tmdb_api_key: ui.get_settings_tmdb_key().to_string(),
        tmdb_api_key_env: ui.get_settings_tmdb_key_env().to_string(),
    };
}

fn provider_index(provider: &str) -> i32 {
    match provider {
        "deepseek" => 0,
        "openai" => 1,
        "ollama" | "vllm" => 2,
        _ => 3,
    }
}

fn output_index(mode: OutputMode) -> i32 {
    match mode {
        OutputMode::BilingualSameCue => 0,
        OutputMode::BilingualSeparate => 1,
        OutputMode::ChineseOnly => 2,
    }
}
