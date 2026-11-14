pub mod batch;
pub mod cache;
pub mod glossary;
pub mod json;
pub mod prompt;
pub mod quality;

pub use quality::ReviewIssue;

use crate::llm::{CompletionRequest, Llm, LlmError};
use crate::settings::TranslationConfig;
use crate::subtitle::Cue;
use crate::tools::Cancelled;
use anyhow::Result;
use glossary::{Glossary, GlossaryEntry};
use std::sync::atomic::{AtomicBool, Ordering};

const ANALYSIS_MAX_CHARS: usize = 16_000;
const MAX_CHINESE_LINE_CHARS: usize = 22;
const MAX_CONCURRENCY: usize = 8;
/// Notes longer than this are not sent to the model, so the translation cache
/// fingerprint must use the same truncated text.
pub(crate) const NOTES_MAX_CHARS: usize = 4_000;

#[derive(Debug, Clone)]
pub struct SourceCue {
    pub index: usize,
    /// Cleaned text sent to the model.
    pub text: String,
    pub translatable: bool,
    /// Original text kept for cues that need no translation (for example "♪").
    pub original: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TranslationStats {
    pub cues: usize,
    pub translated_cues: usize,
    pub batches: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslationOutcome {
    /// One Chinese entry per source cue, in source order. Each entry may
    /// contain a newline for a two-line subtitle.
    pub chinese: Vec<String>,
    pub warnings: Vec<String>,
    pub stats: TranslationStats,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranslationProgress {
    pub stage: &'static str,
    pub done: usize,
    pub total: usize,
}

/// Translate English cues while preserving one output per input cue.
///
/// This is the cache-less entry point used by tests and callers that do not
/// want persistent state.
pub fn translate_english_cues(
    llm: &dyn Llm,
    cues: &[Cue],
    config: &TranslationConfig,
    notes: &str,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(TranslationProgress),
) -> Result<TranslationOutcome> {
    translate_english_cues_with_cache(llm, cues, config, notes, None, cancel, on_progress)
}

/// Translate English cues while preserving one output per input cue.
///
/// The pipeline is: optional whole-film analysis, token-bounded batches,
/// alignment validation with split fallback, optional polish, optional
/// source-vs-translation review with repair. Batches run in configurable waves
/// while results are still committed in source order. When a cache is given,
/// matching cues are restored locally and only the remaining cues hit the
/// model. Any quality-pass failure keeps the previous translation and records a
/// warning instead of losing the file.
pub fn translate_english_cues_with_cache(
    llm: &dyn Llm,
    cues: &[Cue],
    config: &TranslationConfig,
    notes: &str,
    mut cache: Option<&mut cache::TranslationCache>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(TranslationProgress),
) -> Result<TranslationOutcome> {
    check_cancel(cancel)?;
    let notes = truncate_text(notes, NOTES_MAX_CHARS);
    let sources = cues
        .iter()
        .enumerate()
        .map(|(index, cue)| {
            let original = cue.lines.join("\n");
            let text = clean_source(&original);
            SourceCue {
                index,
                translatable: text.chars().any(char::is_alphabetic),
                text,
                original,
            }
        })
        .collect::<Vec<_>>();
    let translatable_indices = sources
        .iter()
        .filter(|source| source.translatable)
        .map(|source| source.index)
        .collect::<Vec<_>>();

    let mut translated: Vec<Option<String>> = vec![None; cues.len()];
    if let Some(cache) = cache.as_deref() {
        for source in &sources {
            if source.translatable
                && let Some(chinese) = cache.lookup(source.index)
            {
                translated[source.index] = Some(chinese.to_owned());
            }
        }
    }
    let pending_indices = translatable_indices
        .iter()
        .copied()
        .filter(|&index| translated[index].is_none())
        .collect::<Vec<_>>();
    let restored_cues = translatable_indices
        .len()
        .saturating_sub(pending_indices.len());

    let mut glossary = glossary::load(config.glossary_path.as_deref());
    let mut warnings = std::mem::take(&mut glossary.warnings);
    let mut synopsis = String::new();

    if config.auto_glossary && !pending_indices.is_empty() {
        check_cancel(cancel)?;
        match analyze(llm, &sources, config, &notes, cancel) {
            Ok(analysis) => {
                synopsis = analysis.synopsis;
                glossary.merge(analysis.entries);
                log::info!(
                    "subtitle analysis: synopsis={} chars, glossary={} entries",
                    synopsis.chars().count(),
                    glossary.entries.len()
                );
            }
            Err(AnalysisError::Cancelled) => return Err(Cancelled.into()),
            Err(AnalysisError::Failed(error)) => {
                log::warn!("subtitle analysis failed; continuing without it: {error}");
                warnings.push(format!("全片预分析失败，已直接翻译：{error}"));
            }
        }
    }

    let batches = batch::plan_batches(
        &pending_indices,
        &sources,
        config.batch_cues,
        config.batch_chars,
    );
    let total_batches = batches.len();
    log::info!(
        "translating {} cue(s) in {} batch(es), {restored_cues} restored from cache, model={}, polish={}, review={}",
        pending_indices.len(),
        total_batches,
        config.model,
        config.polish,
        config.review
    );

    let concurrency = config.concurrency.clamp(1, MAX_CONCURRENCY);
    log::info!("translating with concurrency {concurrency}");

    let sources_ref = sources.as_slice();
    let glossary_ref = &glossary;
    let synopsis_text = synopsis.as_str();
    let notes_text = notes.as_str();
    let mut context: Vec<(String, String)> = Vec::new();
    let mut context_cursor = 0usize;
    let mut batch_index = 0usize;
    let mut cache_warning_emitted = false;

    // Batches inside one wave run concurrently. Each wave sees the rolling
    // context produced by the previous wave, so a slow request cannot reorder
    // the committed translations.
    for wave in batches.chunks(concurrency) {
        check_cancel(cancel)?;
        let wave_start = wave
            .first()
            .and_then(|indices| indices.first().copied())
            .unwrap_or(0);
        while context_cursor < wave_start {
            if let Some(chinese) = translated[context_cursor].as_ref() {
                context.push((sources[context_cursor].text.clone(), chinese.clone()));
            }
            context_cursor += 1;
        }
        let keep = config.context_cues.min(context.len());
        context.drain(0..context.len() - keep);
        let wave_context = context.clone();
        let outcomes = std::thread::scope(|scope| {
            let handles = wave
                .iter()
                .enumerate()
                .map(|(offset, indices)| {
                    let batch_index = batch_index + offset;
                    let wave_context = &wave_context;
                    scope.spawn(move || {
                        translate_one_batch(
                            llm,
                            sources_ref,
                            indices,
                            wave_context,
                            glossary_ref,
                            synopsis_text,
                            notes_text,
                            config,
                            batch_index,
                            cancel,
                        )
                    })
                })
                .collect::<Vec<_>>();
            handles
                .into_iter()
                .map(|handle| {
                    handle.join().unwrap_or_else(|_| {
                        Err(BatchFailure::Failed("翻译线程异常结束".to_owned()))
                    })
                })
                .collect::<Vec<_>>()
        });

        for (offset, outcome) in outcomes.into_iter().enumerate() {
            let current_batch = batch_index + offset;
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(BatchFailure::Cancelled) => return Err(Cancelled.into()),
                Err(BatchFailure::Failed(message)) => return Err(anyhow::anyhow!(message)),
            };
            warnings.extend(outcome.warnings);

            for (position, &index) in wave[offset].iter().enumerate() {
                let translation = outcome.translations[position].clone();
                let normalized = normalize_translation(&translation);
                translated[index] = Some(if normalized.is_empty() {
                    sources[index].original.clone()
                } else {
                    normalized.clone()
                });
                if !normalized.is_empty()
                    && let Some(cache) = cache.as_deref_mut()
                {
                    cache.store(index, &sources[index].text, &normalized);
                }
            }
            on_progress(TranslationProgress {
                stage: "翻译",
                done: current_batch + 1,
                total: total_batches,
            });
        }

        if let Some(cache) = cache.as_deref_mut()
            && let Err(error) = cache.save()
        {
            log::warn!("could not save translation cache: {error}");
            if !cache_warning_emitted {
                warnings.push(format!("翻译缓存保存失败：{error}"));
                cache_warning_emitted = true;
            }
        }
        batch_index += wave.len();
    }

    let chinese = sources
        .iter()
        .map(|source| {
            translated[source.index]
                .clone()
                .unwrap_or_else(|| source.original.clone())
        })
        .collect::<Vec<_>>();
    Ok(TranslationOutcome {
        chinese,
        warnings,
        stats: TranslationStats {
            cues: cues.len(),
            translated_cues: pending_indices.len(),
            batches: total_batches,
        },
    })
}

fn truncate_text(text: &str, max_chars: usize) -> String {
    let text = text.trim();
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut truncated = text.chars().take(max_chars).collect::<String>();
    truncated.push('…');
    truncated
}

struct Analysis {
    synopsis: String,
    entries: Vec<GlossaryEntry>,
}

enum AnalysisError {
    Cancelled,
    Failed(String),
}

fn analyze(
    llm: &dyn Llm,
    sources: &[SourceCue],
    config: &TranslationConfig,
    notes: &str,
    cancel: Option<&AtomicBool>,
) -> Result<Analysis, AnalysisError> {
    let sample = sample_dialogue(sources, ANALYSIS_MAX_CHARS);
    let text = llm
        .complete(CompletionRequest {
            system: &prompt::analysis_system(&config.target_language),
            user: &prompt::analysis_user(&sample, notes),
            operation: "subtitle.analysis",
            json_mode: true,
            temperature: 0.2,
            max_tokens: 1_500,
            cancel,
        })
        .map_err(|error: LlmError| {
            if error.is_cancelled() {
                AnalysisError::Cancelled
            } else {
                AnalysisError::Failed(error.to_string())
            }
        })?;
    let value = json::parse_loose(&text).map_err(AnalysisError::Failed)?;
    let object = value
        .as_object()
        .ok_or_else(|| AnalysisError::Failed("预分析结果不是 JSON 对象".to_owned()))?;
    let synopsis = object
        .get("synopsis")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    let mut entries = Vec::new();
    if let Some(items) = object.get("glossary").and_then(serde_json::Value::as_array) {
        for item in items.iter().take(30) {
            let Some(map) = item.as_object() else {
                continue;
            };
            let source = map
                .get("source")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim();
            let target = map
                .get("target")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .trim();
            if source.is_empty() || target.is_empty() {
                continue;
            }
            entries.push(GlossaryEntry {
                source: source.to_owned(),
                target: target.to_owned(),
                note: map
                    .get("note")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned(),
            });
        }
    }
    Ok(Analysis { synopsis, entries })
}

fn sample_dialogue(sources: &[SourceCue], max_chars: usize) -> String {
    let lines = sources
        .iter()
        .filter(|source| source.translatable)
        .map(|source| source.text.as_str())
        .collect::<Vec<_>>();
    let total = lines
        .iter()
        .map(|line| line.chars().count() + 1)
        .sum::<usize>();
    if total <= max_chars {
        return lines.join("\n");
    }
    // Keep a transparent, evenly spaced sample instead of an arbitrary prefix;
    // the model needs to see names and tone from the whole film.
    let step = total.div_ceil(max_chars).max(2);
    let mut selected = lines.iter().step_by(step).copied().collect::<Vec<_>>();
    if let Some(last) = lines.last()
        && selected.last() != Some(last)
    {
        selected.push(last);
    }
    selected.join("\n")
}

fn following_sources(sources: &[SourceCue], last_index: Option<usize>) -> Vec<String> {
    let Some(last_index) = last_index else {
        return Vec::new();
    };
    sources
        .iter()
        .skip(last_index + 1)
        .filter(|source| source.translatable)
        .take(2)
        .map(|source| source.text.clone())
        .collect()
}

struct BatchOutcome {
    translations: Vec<String>,
    warnings: Vec<String>,
}

enum BatchFailure {
    Cancelled,
    Failed(String),
}

#[allow(clippy::too_many_arguments)]
fn translate_one_batch(
    llm: &dyn Llm,
    sources: &[SourceCue],
    indices: &[usize],
    context: &[(String, String)],
    glossary: &Glossary,
    synopsis: &str,
    notes: &str,
    config: &TranslationConfig,
    batch_index: usize,
    cancel: Option<&AtomicBool>,
) -> Result<BatchOutcome, BatchFailure> {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
        return Err(BatchFailure::Cancelled);
    }
    let batch_sources = indices
        .iter()
        .map(|&index| sources[index].text.clone())
        .collect::<Vec<_>>();
    let following = following_sources(sources, indices.last().copied());
    let relevant_glossary = glossary.relevant(&batch_sources, 60);
    let mut batch_translations = batch::translate_batch(
        llm, sources, indices, context, glossary, synopsis, notes, config, cancel,
    )
    .map_err(|error| match error {
        batch::BatchError::Cancelled => BatchFailure::Cancelled,
        batch::BatchError::Failed(message) => BatchFailure::Failed(message),
    })?;
    let mut warnings = Vec::new();

    if config.polish {
        match quality::polish_batch(
            llm,
            &batch_sources,
            &batch_translations,
            &relevant_glossary,
            context,
            &following,
            notes,
            config,
            cancel,
        ) {
            Ok(polished) => batch_translations = polished,
            Err(quality::QualityError::Cancelled) => return Err(BatchFailure::Cancelled),
            Err(quality::QualityError::Failed(error)) => {
                log::warn!("subtitle polish failed; keeping raw translation: {error}");
                warnings.push(format!(
                    "第 {} 批润色失败，已保留原译文：{error}",
                    batch_index + 1
                ));
            }
        }
    }

    if config.review {
        match quality::review_and_repair(
            llm,
            &batch_sources,
            &batch_translations,
            &relevant_glossary,
            notes,
            config,
            cancel,
        ) {
            Ok(outcome) => {
                batch_translations = outcome.translations;
                if let Some(warning) = outcome.warning {
                    warnings.push(format!("第 {} 批：{warning}", batch_index + 1));
                }
                if !outcome.issues.is_empty() {
                    log::info!(
                        "batch {}: review found {} issue(s)",
                        batch_index + 1,
                        outcome.issues.len()
                    );
                }
            }
            Err(quality::QualityError::Cancelled) => return Err(BatchFailure::Cancelled),
            Err(quality::QualityError::Failed(error)) => {
                log::warn!("subtitle review failed; keeping translation: {error}");
                warnings.push(format!(
                    "第 {} 批审校失败，已保留原译文：{error}",
                    batch_index + 1
                ));
            }
        }
    }

    Ok(BatchOutcome {
        translations: batch_translations,
        warnings,
    })
}

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<()> {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
        return Err(Cancelled.into());
    }
    Ok(())
}

/// Remove formatting tags that would confuse the translator, while keeping
/// bracketed sound descriptions. ASS override blocks are not dialogue.
pub fn clean_source(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(character) = chars.next() {
        match character {
            '{' => {
                // Drop ASS override blocks such as {\an8} or {\i1}.
                let mut consumed = false;
                for next in chars.by_ref() {
                    if next == '}' {
                        consumed = true;
                        break;
                    }
                }
                if !consumed {
                    output.push('{');
                }
            }
            '<' => {
                // Drop simple HTML formatting tags; preserve literal math
                // comparisons only when they do not look like a tag.
                let mut tag = String::new();
                let mut closed = false;
                for next in chars.by_ref() {
                    if next == '>' {
                        closed = true;
                        break;
                    }
                    tag.push(next);
                }
                if !closed {
                    output.push('<');
                    output.push_str(&tag);
                } else {
                    let tag_name = tag
                        .trim()
                        .trim_start_matches('/')
                        .split_whitespace()
                        .next()
                        .unwrap_or_default();
                    let is_html_tag = tag_name
                        .chars()
                        .next()
                        .is_some_and(|character| character.is_ascii_alphabetic());
                    if !is_html_tag {
                        output.push('<');
                        output.push_str(&tag);
                        output.push('>');
                    }
                }
            }
            '\\' => {
                // ASS line breaks arrive as \N or \n in some extracted files.
                if matches!(chars.peek(), Some('N' | 'n')) {
                    chars.next();
                    output.push('\n');
                } else {
                    output.push(character);
                }
            }
            '\r' => {}
            _ => output.push(character),
        }
    }
    output
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
        .trim()
        .to_owned()
}

pub fn normalize_translation(text: &str) -> String {
    let text = strip_leading_index(text.trim());
    let mut lines = Vec::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        lines.extend(wrap_line(line, MAX_CHINESE_LINE_CHARS));
    }
    lines.join("\n")
}

fn strip_leading_index(text: &str) -> &str {
    let trimmed = text.trim_start();
    if let Some(rest) = trimmed.strip_prefix('[')
        && let Some((number, rest)) = rest.split_once(']')
        && number.trim().parse::<usize>().is_ok()
    {
        return rest.trim_start();
    }
    for separator in [". ", "、", "．"] {
        if let Some((number, rest)) = trimmed.split_once(separator)
            && !number.trim().is_empty()
            && number
                .trim()
                .chars()
                .all(|character| character.is_ascii_digit())
        {
            return rest.trim_start();
        }
    }
    trimmed
}

fn wrap_line(line: &str, max_chars: usize) -> Vec<String> {
    let count = line.chars().count();
    if count <= max_chars {
        return vec![line.to_owned()];
    }
    let characters = line.chars().collect::<Vec<_>>();
    let target = count / 2;
    let mut split = None;
    for distance in 0..target {
        for candidate in [target.saturating_sub(distance), target + distance] {
            if candidate == 0 || candidate >= characters.len() {
                continue;
            }
            if is_break_character(characters[candidate - 1]) {
                split = Some(candidate);
                break;
            }
        }
        if split.is_some() {
            break;
        }
    }
    let split = split.unwrap_or(target.min(characters.len() - 1));
    let left = characters[..split].iter().collect::<String>();
    let right = characters[split..].iter().collect::<String>();
    vec![left.trim().to_owned(), right.trim().to_owned()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect()
}

fn is_break_character(character: char) -> bool {
    matches!(
        character,
        '，' | '。' | '！' | '？' | '；' | '：' | '、' | ',' | '.' | '!' | '?' | ';' | ':' | ' '
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::translate::cache::TranslationCache;
    use std::collections::VecDeque;
    use std::sync::atomic::AtomicBool;
    use std::sync::{Condvar, Mutex};
    use std::time::{Duration, Instant};

    struct Scripted {
        responses: Mutex<VecDeque<String>>,
        calls: Mutex<usize>,
    }

    impl Scripted {
        fn new(responses: Vec<&str>) -> Self {
            Self {
                responses: Mutex::new(responses.into_iter().map(str::to_owned).collect()),
                calls: Mutex::new(0),
            }
        }
    }

    impl Llm for Scripted {
        fn complete(&self, _request: CompletionRequest<'_>) -> Result<String, LlmError> {
            *self.calls.lock().expect("calls") += 1;
            self.responses
                .lock()
                .expect("responses")
                .pop_front()
                .ok_or_else(|| LlmError::permanent("no scripted response"))
        }
    }

    fn cue(start_ms: u64, end_ms: u64, text: &str) -> Cue {
        Cue {
            start_ms,
            end_ms,
            lines: vec![text.to_owned()],
        }
    }

    fn cache_for(
        dir: &tempfile::TempDir,
        cues: &[Cue],
        config: &TranslationConfig,
    ) -> TranslationCache {
        TranslationCache::load_or_new(&dir.path().join("movie.mkv"), cues, config, "")
    }

    fn base_config() -> TranslationConfig {
        TranslationConfig {
            auto_glossary: false,
            polish: false,
            review: false,
            batch_cues: 30,
            ..TranslationConfig::default()
        }
    }

    #[test]
    fn translates_every_cue_in_one_batch() {
        let llm = Scripted::new(vec![r#"{"translations":["你好","再见"]}"#]);
        let cues = vec![cue(0, 1_000, "Hello"), cue(1_000, 2_000, "Goodbye")];

        let outcome = translate_english_cues(&llm, &cues, &base_config(), "", None, &mut |_| {})
            .expect("translate");

        assert_eq!(outcome.chinese, vec!["你好", "再见"]);
        assert_eq!(outcome.stats.batches, 1);
    }

    /// Fails unless every expected `complete` call is in flight together.
    struct BarrierMock {
        arrivals: Mutex<usize>,
        ready: Condvar,
        expected: usize,
    }

    impl BarrierMock {
        fn new(expected: usize) -> Self {
            Self {
                arrivals: Mutex::new(0),
                ready: Condvar::new(),
                expected,
            }
        }
    }

    impl Llm for BarrierMock {
        fn complete(&self, _request: CompletionRequest<'_>) -> Result<String, LlmError> {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut arrivals = self.arrivals.lock().expect("arrivals");
            *arrivals += 1;
            self.ready.notify_all();
            while *arrivals < self.expected {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(LlmError::permanent("requests did not run concurrently"));
                }
                let (guard, timeout) = self
                    .ready
                    .wait_timeout(arrivals, remaining)
                    .expect("wait for concurrent request");
                arrivals = guard;
                if timeout.timed_out() && *arrivals < self.expected {
                    return Err(LlmError::permanent("requests did not run concurrently"));
                }
            }
            Ok(r#"{"translations":["一","二"]}"#.to_owned())
        }
    }

    struct PromptMock;

    impl Llm for PromptMock {
        fn complete(&self, request: CompletionRequest<'_>) -> Result<String, LlmError> {
            if request.user.contains("[0] alpha") {
                // Make the first batch finish last to prove results are reordered.
                std::thread::sleep(Duration::from_millis(120));
                Ok(r#"{"translations":["甲一","甲二"]}"#.to_owned())
            } else if request.user.contains("[0] gamma") {
                Ok(r#"{"translations":["丙一","丙二"]}"#.to_owned())
            } else {
                Err(LlmError::permanent("unexpected prompt"))
            }
        }
    }

    #[test]
    fn restores_cached_translations_and_only_translates_pending_cues() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let config = base_config();
        let cues = vec![cue(0, 1_000, "Hello"), cue(1_000, 2_000, "Goodbye")];
        let mut cache = cache_for(&directory, &cues, &config);
        cache.store(0, "Hello", "你好");
        cache.save().expect("save cache");
        let mut cache = cache_for(&directory, &cues, &config);

        let llm = Scripted::new(vec![r#"{"translations":["再见"]}"#]);
        let outcome = translate_english_cues_with_cache(
            &llm,
            &cues,
            &config,
            "",
            Some(&mut cache),
            None,
            &mut |_| {},
        )
        .expect("translate with cache");

        assert_eq!(outcome.chinese, vec!["你好", "再见"]);
        assert_eq!(outcome.stats.batches, 1);
        assert_eq!(outcome.stats.translated_cues, 1);
        assert_eq!(*llm.calls.lock().expect("calls"), 1);
    }

    #[test]
    fn fully_cached_file_skips_model_calls() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let config = base_config();
        let cues = vec![cue(0, 1_000, "Hello"), cue(1_000, 2_000, "Goodbye")];
        let mut cache = cache_for(&directory, &cues, &config);
        cache.store(0, "Hello", "你好");
        cache.store(1, "Goodbye", "再见");
        cache.save().expect("save cache");
        let mut cache = cache_for(&directory, &cues, &config);

        let llm = Scripted::new(Vec::new());
        let outcome = translate_english_cues_with_cache(
            &llm,
            &cues,
            &config,
            "",
            Some(&mut cache),
            None,
            &mut |_| {},
        )
        .expect("restore from cache");

        assert_eq!(outcome.chinese, vec!["你好", "再见"]);
        assert_eq!(outcome.stats.batches, 0);
        assert_eq!(outcome.stats.translated_cues, 0);
        assert_eq!(*llm.calls.lock().expect("calls"), 0);
    }

    #[test]
    fn translates_batches_concurrently() {
        let llm = BarrierMock::new(2);
        let mut config = base_config();
        config.batch_cues = 2;
        config.concurrency = 2;
        let cues = vec![
            cue(0, 1_000, "Hello"),
            cue(1_000, 2_000, "Goodbye"),
            cue(2_000, 3_000, "Morning"),
            cue(3_000, 4_000, "Evening"),
        ];

        let outcome = translate_english_cues(&llm, &cues, &config, "", None, &mut |_| {})
            .expect("translate concurrently");

        assert_eq!(outcome.chinese, vec!["一", "二", "一", "二"]);
        assert_eq!(outcome.stats.batches, 2);
    }

    #[test]
    fn keeps_source_order_when_later_batch_finishes_first() {
        let llm = PromptMock;
        let mut config = base_config();
        config.batch_cues = 2;
        config.concurrency = 2;
        let cues = vec![
            cue(0, 1_000, "alpha"),
            cue(1_000, 2_000, "beta"),
            cue(2_000, 3_000, "gamma"),
            cue(3_000, 4_000, "delta"),
        ];

        let outcome = translate_english_cues(&llm, &cues, &config, "", None, &mut |_| {})
            .expect("translate out of order");

        assert_eq!(outcome.chinese, vec!["甲一", "甲二", "丙一", "丙二"]);
    }

    #[test]
    fn splits_batch_after_repeated_alignment_failures() {
        let llm = Scripted::new(vec![
            r#"{"translations":["only one"]}"#,
            r#"{"translations":["only one"]}"#,
            r#"{"translations":["only one"]}"#,
            r#"{"translations":["你好"]}"#,
            r#"{"translations":["再见"]}"#,
        ]);
        let cues = vec![cue(0, 1_000, "Hello"), cue(1_000, 2_000, "Goodbye")];

        let outcome = translate_english_cues(&llm, &cues, &base_config(), "", None, &mut |_| {})
            .expect("translate after split");

        assert_eq!(outcome.chinese, vec!["你好", "再见"]);
    }

    #[test]
    fn reports_cancellation_without_writing_translations() {
        let llm = Scripted::new(vec![r#"{"translations":["你好"]}"#]);
        let cancel = AtomicBool::new(true);

        let error = translate_english_cues(
            &llm,
            &[cue(0, 1_000, "Hello")],
            &base_config(),
            "",
            Some(&cancel),
            &mut |_| {},
        )
        .expect_err("cancelled");

        assert!(error.downcast_ref::<Cancelled>().is_some());
    }

    #[test]
    fn keeps_symbol_only_cues_without_calling_model() {
        let llm = Scripted::new(vec![]);
        let cues = vec![cue(0, 1_000, "♪")];

        let outcome = translate_english_cues(&llm, &cues, &base_config(), "", None, &mut |_| {})
            .expect("translate symbols");

        assert_eq!(outcome.chinese, vec!["♪"]);
        assert_eq!(outcome.stats.translated_cues, 0);
    }

    #[test]
    fn analysis_populates_synopsis_and_glossary() {
        let llm = Scripted::new(vec![
            r#"{"synopsis":"A hacker learns the truth.","glossary":[{"source":"Neo","target":"尼奥","note":"lead"}]}"#,
            r#"{"translations":["你好，尼奥"]}"#,
        ]);
        let mut config = base_config();
        config.auto_glossary = true;

        let outcome = translate_english_cues(
            &llm,
            &[cue(0, 1_000, "Hello, Neo")],
            &config,
            "",
            None,
            &mut |_| {},
        )
        .expect("translate");

        assert_eq!(outcome.chinese, vec!["你好，尼奥"]);
    }

    #[test]
    fn cleans_ass_and_html_formatting_but_keeps_sound_descriptions() {
        assert_eq!(
            clean_source("{\\an8}<i>[door slams]</i>\\NHello"),
            "[door slams]\nHello"
        );
        assert_eq!(
            clean_source(r##"<font color="#ffffff">Hello</font>"##),
            "Hello"
        );
        assert_eq!(clean_source("5 < 10"), "5 < 10");
    }

    #[test]
    fn wraps_long_chinese_and_strips_accidental_numbering() {
        let text = "[0] 这是一个非常非常长的中文字幕句子，需要在中间换行显示。";
        let normalized = normalize_translation(text);

        assert!(normalized.starts_with("这是一个"));
        assert!(normalized.contains('\n'));
    }

    #[test]
    fn samples_long_dialogue_evenly() {
        let sources = (0..100)
            .map(|index| SourceCue {
                index,
                text: format!("Line {index}"),
                translatable: true,
                original: String::new(),
            })
            .collect::<Vec<_>>();

        let sample = sample_dialogue(&sources, 80);

        assert!(sample.len() < 300);
        assert!(sample.contains("Line 0"));
        assert!(sample.contains("Line 99"));
    }
}
