use crate::subtitle::Cue;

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
}
