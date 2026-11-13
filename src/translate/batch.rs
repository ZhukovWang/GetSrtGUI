use crate::llm::{CompletionRequest, Llm, LlmError};
use crate::settings::TranslationConfig;
use crate::translate::SourceCue;
use crate::translate::glossary::Glossary;
use crate::translate::json;
use crate::translate::prompt;
use std::sync::atomic::AtomicBool;

const ALIGNMENT_ATTEMPTS: usize = 3;

pub enum BatchError {
    Cancelled,
    Failed(String),
}

impl From<LlmError> for BatchError {
    fn from(error: LlmError) -> Self {
        if error.is_cancelled() {
            Self::Cancelled
        } else if error.truncated {
            // A truncated response is an alignment failure: split the batch.
            Self::Failed(format!("响应被截断：{}", error.message))
        } else {
            Self::Failed(error.to_string())
        }
    }
}

/// Groups translatable cue indices into model-sized batches while preserving
/// source order. A single oversized cue gets its own batch; cue text is never
/// split because that would change the subtitle timeline.
pub fn plan_batches(
    indices: &[usize],
    sources: &[SourceCue],
    max_cues: usize,
    max_chars: usize,
) -> Vec<Vec<usize>> {
    let max_cues = max_cues.max(1);
    let max_chars = max_chars.max(1);
    let mut batches = Vec::new();
    let mut current = Vec::new();
    let mut current_chars = 0usize;

    for &index in indices {
        let chars = sources[index].text.chars().count();
        if !current.is_empty()
            && (current.len() >= max_cues || current_chars.saturating_add(chars) > max_chars)
        {
            batches.push(std::mem::take(&mut current));
            current_chars = 0;
        }
        current.push(index);
        current_chars = current_chars.saturating_add(chars);
    }
    if !current.is_empty() {
        batches.push(current);
    }
    batches
}

#[allow(clippy::too_many_arguments)]
pub fn translate_batch(
    llm: &dyn Llm,
    sources: &[SourceCue],
    indices: &[usize],
    context: &[(String, String)],
    glossary: &Glossary,
    synopsis: &str,
    notes: &str,
    config: &TranslationConfig,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<String>, BatchError> {
    let batch_sources = indices
        .iter()
        .map(|&index| sources[index].text.clone())
        .collect::<Vec<_>>();
    let following = following_sources(sources, indices);
    let relevant_glossary = glossary.relevant(&batch_sources, 60);
    let mut last_error = String::new();

    for attempt in 0..ALIGNMENT_ATTEMPTS {
        let user = prompt::translator_user(
            &batch_sources,
            context,
            &following,
            &relevant_glossary,
            synopsis,
            notes,
        );
        let result = llm.complete(CompletionRequest {
            system: &prompt::translator_system(&config.target_language),
            user: &user,
            operation: "subtitle.translate",
            json_mode: true,
            temperature: config.temperature,
            max_tokens: config.max_output_tokens,
            cancel,
        });
        match result {
            Ok(text) => match json::parse_loose(&text)
                .and_then(|value| json::parse_translation_array(&value))
            {
                Ok(translations) if translations.len() == indices.len() => {
                    return Ok(translations);
                }
                Ok(translations) => {
                    last_error = format!(
                        "条数不一致：期望 {}，实际 {}",
                        indices.len(),
                        translations.len()
                    );
                    log::warn!("subtitle.translate attempt {}: {}", attempt + 1, last_error);
                }
                Err(error) => {
                    last_error = error;
                    log::warn!("subtitle.translate attempt {}: {}", attempt + 1, last_error);
                }
            },
            Err(error) => {
                if error.is_cancelled() {
                    return Err(BatchError::Cancelled);
                }
                // Transport retries already happened inside the client. A
                // truncated response can be recovered by splitting, while an
                // authentication or quota error will not improve with retries.
                if error.truncated || error.retryable {
                    return split_or_fail(
                        error.to_string(),
                        llm,
                        sources,
                        indices,
                        context,
                        glossary,
                        synopsis,
                        notes,
                        config,
                        cancel,
                    );
                }
                return Err(BatchError::Failed(error.to_string()));
            }
        }
    }

    log::warn!(
        "subtitle batch failed after {ALIGNMENT_ATTEMPTS} alignment attempts; splitting {} cue(s): {}",
        indices.len(),
        last_error
    );
    split_or_fail(
        last_error, llm, sources, indices, context, glossary, synopsis, notes, config, cancel,
    )
}

fn following_sources(sources: &[SourceCue], indices: &[usize]) -> Vec<String> {
    let Some(last_index) = indices.last().copied() else {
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

#[allow(clippy::too_many_arguments)]
fn split_or_fail(
    reason: String,
    llm: &dyn Llm,
    sources: &[SourceCue],
    indices: &[usize],
    context: &[(String, String)],
    glossary: &Glossary,
    synopsis: &str,
    notes: &str,
    config: &TranslationConfig,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<String>, BatchError> {
    if indices.len() <= 1 {
        let cue_number = indices.first().map(|index| index + 1).unwrap_or(0);
        return Err(BatchError::Failed(format!(
            "第 {cue_number} 条字幕翻译失败：{reason}"
        )));
    }
    let middle = indices.len() / 2;
    let (left, right) = indices.split_at(middle);
    let mut left_translations = translate_batch(
        llm, sources, left, context, glossary, synopsis, notes, config, cancel,
    )?;
    let mut right_translations = translate_batch(
        llm, sources, right, context, glossary, synopsis, notes, config, cancel,
    )?;
    left_translations.append(&mut right_translations);
    Ok(left_translations)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn source(index: usize, text: &str) -> SourceCue {
        SourceCue {
            index,
            text: text.to_owned(),
            translatable: true,
            original: text.to_owned(),
        }
    }

    #[test]
    fn batches_respect_count_and_character_limits() {
        let sources = vec![
            source(0, "aaaa"),
            source(1, "bbbb"),
            source(2, "cccc"),
            source(3, "dddd"),
        ];

        let batches = plan_batches(&[0, 1, 2, 3], &sources, 2, 100);

        assert_eq!(batches, vec![vec![0, 1], vec![2, 3]]);

        let batches = plan_batches(&[0, 1, 2, 3], &sources, 10, 9);
        assert_eq!(batches, vec![vec![0, 1], vec![2, 3]]);
    }

    #[test]
    fn oversized_cue_gets_its_own_batch() {
        let sources = vec![source(0, "short"), source(1, &"x".repeat(50))];

        let batches = plan_batches(&[0, 1], &sources, 10, 10);

        assert_eq!(batches, vec![vec![0], vec![1]]);
    }

    #[test]
    fn no_translatable_indices_produce_no_batches() {
        assert!(plan_batches(&[], &[], 30, 4000).is_empty());
    }
}
