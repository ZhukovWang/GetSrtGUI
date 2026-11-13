use crate::subtitle::Cue;
use anyhow::{Result, bail};

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MergeResult {
    pub cues: Vec<Cue>,
    pub chinese_cues: usize,
    pub english_cues: usize,
}

/// Combines the original cues from both subtitle tracks into one file without
/// mixing their text. Cues keep their original timing and line breaks. When
/// timestamps are identical, Chinese cues stay before English cues because the
/// stable sort preserves the insertion order.
pub fn combine_tracks(chinese: &[Cue], english: &[Cue]) -> MergeResult {
    let mut cues = Vec::with_capacity(chinese.len() + english.len());
    cues.extend_from_slice(chinese);
    cues.extend_from_slice(english);
    cues.sort_by_key(|cue| (cue.start_ms, cue.end_ms));

    MergeResult {
        cues,
        chinese_cues: chinese.len(),
        english_cues: english.len(),
    }
}

/// Put the Chinese translation and English source into the same SRT cue.
/// Identical text (for example a symbol-only cue) is not duplicated.
pub fn translated_same_cue(english: &[Cue], chinese: &[Vec<String>]) -> Result<Vec<Cue>> {
    validate_translation_length(english, chinese)?;
    Ok(english
        .iter()
        .zip(chinese)
        .map(|(source, translation)| {
            let mut lines = translation.clone();
            if !(translation == &source.lines) {
                lines.extend(source.lines.iter().cloned());
            }
            Cue {
                start_ms: source.start_ms,
                end_ms: source.end_ms,
                lines,
            }
        })
        .collect())
}

/// Keep one Chinese cue and one English cue with the same timeline.
pub fn translated_separate(english: &[Cue], chinese: &[Vec<String>]) -> Result<Vec<Cue>> {
    validate_translation_length(english, chinese)?;
    let mut cues = Vec::with_capacity(english.len() * 2);
    for (source, translation) in english.iter().zip(chinese) {
        if translation == &source.lines {
            cues.push(source.clone());
            continue;
        }
        cues.push(Cue {
            start_ms: source.start_ms,
            end_ms: source.end_ms,
            lines: translation.clone(),
        });
        cues.push(source.clone());
    }
    Ok(cues)
}

/// Write only the Chinese translation while keeping the original timeline.
pub fn translated_chinese_only(english: &[Cue], chinese: &[Vec<String>]) -> Result<Vec<Cue>> {
    validate_translation_length(english, chinese)?;
    Ok(english
        .iter()
        .zip(chinese)
        .map(|(source, translation)| Cue {
            start_ms: source.start_ms,
            end_ms: source.end_ms,
            lines: translation.clone(),
        })
        .collect())
}

fn validate_translation_length(english: &[Cue], chinese: &[Vec<String>]) -> Result<()> {
    if english.len() != chinese.len() {
        bail!(
            "translated cue count mismatch: {} English cues, {} Chinese entries",
            english.len(),
            chinese.len()
        );
    }
    if let Some((index, _translation)) = chinese
        .iter()
        .enumerate()
        .find(|(_, translation)| translation.is_empty())
    {
        bail!("translated cue {} has no text", index + 1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitle::{Cue, srt};

    fn cue(start_ms: u64, end_ms: u64, text: &str) -> Cue {
        Cue {
            start_ms,
            end_ms,
            lines: vec![text.to_owned()],
        }
    }

    #[test]
    fn equal_timestamps_keep_chinese_before_english_as_separate_cues() {
        let result = combine_tracks(
            &[cue(1_000, 2_000, "中文")],
            &[cue(1_000, 2_000, "English")],
        );

        assert_eq!(
            result.cues,
            vec![
                Cue {
                    start_ms: 1_000,
                    end_ms: 2_000,
                    lines: vec!["中文".to_owned()],
                },
                Cue {
                    start_ms: 1_000,
                    end_ms: 2_000,
                    lines: vec!["English".to_owned()],
                },
            ]
        );
        assert_eq!(result.chinese_cues, 1);
        assert_eq!(result.english_cues, 1);
    }

    #[test]
    fn cues_keep_original_timing_and_are_not_mixed() {
        let result = combine_tracks(&[cue(0, 2_000, "中文")], &[cue(1_000, 3_000, "English")]);

        assert_eq!(result.cues.len(), 2);
        assert_eq!(result.cues[0], cue(0, 2_000, "中文"));
        assert_eq!(result.cues[1], cue(1_000, 3_000, "English"));
    }

    #[test]
    fn all_chinese_and_english_cues_remain() {
        let result = combine_tracks(
            &[cue(0, 1_000, "中文一"), cue(2_000, 3_000, "中文二")],
            &[
                cue(500, 1_500, "English one"),
                cue(5_000, 6_000, "English two"),
            ],
        );

        assert_eq!(result.cues.len(), 4);
        assert_eq!(result.chinese_cues, 2);
        assert_eq!(result.english_cues, 2);
    }

    #[test]
    fn combined_srt_is_chronological_and_starts_at_one() {
        let result = combine_tracks(
            &[cue(0, 1_000, "中文一"), cue(2_000, 3_000, "中文二")],
            &[cue(1_500, 2_500, "English two")],
        );

        let encoded = srt::write(&result.cues);

        assert!(encoded.starts_with("1\n00:00:00,000 --> 00:00:01,000\n"));
        let starts = result
            .cues
            .iter()
            .map(|cue| cue.start_ms)
            .collect::<Vec<_>>();
        assert!(starts.windows(2).all(|window| window[0] <= window[1]));
    }

    #[test]
    fn same_cue_puts_chinese_before_english_and_keeps_timing() {
        let english = vec![cue(1_000, 2_000, "Hello")];
        let chinese = vec![vec!["你好".to_owned()]];

        let cues = translated_same_cue(&english, &chinese).expect("merge");

        assert_eq!(
            cues,
            vec![Cue {
                start_ms: 1_000,
                end_ms: 2_000,
                lines: vec!["你好".to_owned(), "Hello".to_owned()],
            }]
        );
    }

    #[test]
    fn same_cue_does_not_duplicate_identical_symbol_text() {
        let english = vec![cue(0, 1_000, "♪")];
        let chinese = vec![vec!["♪".to_owned()]];

        let cues = translated_same_cue(&english, &chinese).expect("merge");

        assert_eq!(cues[0].lines, vec!["♪".to_owned()]);
    }

    #[test]
    fn separate_mode_keeps_chinese_first() {
        let english = vec![cue(1_000, 2_000, "Hello")];
        let chinese = vec![vec!["你好".to_owned()]];

        let cues = translated_separate(&english, &chinese).expect("merge");

        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].lines, vec!["你好".to_owned()]);
        assert_eq!(cues[1].lines, vec!["Hello".to_owned()]);
    }

    #[test]
    fn translated_merge_rejects_count_mismatch() {
        let error =
            translated_same_cue(&[cue(0, 1_000, "Hello")], &[]).expect_err("count mismatch");

        assert!(error.to_string().contains("count mismatch"));
    }
}
