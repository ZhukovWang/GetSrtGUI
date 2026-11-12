use crate::subtitle::Cue;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MergeResult {
    pub cues: Vec<Cue>,
    pub matched: usize,
    pub chinese_only: usize,
    pub english_only: usize,
}

pub fn merge_bilingual(chinese: &[Cue], english: &[Cue]) -> MergeResult {
    let mut pairs = Vec::new();
    for (chinese_index, chinese_cue) in chinese.iter().enumerate() {
        for (english_index, english_cue) in english.iter().enumerate() {
            let overlap = chinese_cue
                .end_ms
                .min(english_cue.end_ms)
                .saturating_sub(chinese_cue.start_ms.max(english_cue.start_ms));
            if overlap == 0 {
                continue;
            }
            let shorter = (chinese_cue.end_ms - chinese_cue.start_ms)
                .min(english_cue.end_ms - english_cue.start_ms);
            pairs.push(Pair {
                chinese_index,
                english_index,
                overlap_ratio: overlap as f64 / shorter as f64,
                start_distance: chinese_cue.start_ms.abs_diff(english_cue.start_ms),
            });
        }
    }
    pairs.sort_by(|left, right| {
        right
            .overlap_ratio
            .total_cmp(&left.overlap_ratio)
            .then_with(|| left.start_distance.cmp(&right.start_distance))
            .then_with(|| left.chinese_index.cmp(&right.chinese_index))
            .then_with(|| left.english_index.cmp(&right.english_index))
    });

    let mut chinese_matched = vec![false; chinese.len()];
    let mut english_matched = vec![false; english.len()];
    let mut cues = Vec::new();
    let mut matched = 0;
    for pair in pairs {
        if chinese_matched[pair.chinese_index] || english_matched[pair.english_index] {
            continue;
        }
        chinese_matched[pair.chinese_index] = true;
        english_matched[pair.english_index] = true;
        matched += 1;

        let chinese_cue = &chinese[pair.chinese_index];
        let english_cue = &english[pair.english_index];
        let mut lines = chinese_cue.lines.clone();
        for line in &english_cue.lines {
            if !lines.contains(line) {
                lines.push(line.clone());
            }
        }
        cues.push(Cue {
            start_ms: chinese_cue.start_ms,
            end_ms: chinese_cue.end_ms,
            lines,
        });
    }

    let chinese_only = chinese_matched.iter().filter(|matched| !**matched).count();
    let english_only = english_matched.iter().filter(|matched| !**matched).count();
    cues.extend(
        chinese
            .iter()
            .zip(&chinese_matched)
            .filter(|(_, matched)| !**matched)
            .map(|(cue, _)| cue.clone()),
    );
    cues.extend(
        english
            .iter()
            .zip(&english_matched)
            .filter(|(_, matched)| !**matched)
            .map(|(cue, _)| cue.clone()),
    );
    cues.sort_by_key(|cue| (cue.start_ms, cue.end_ms, cue.lines.join("\n")));
    cues.dedup();

    MergeResult {
        cues,
        matched,
        chinese_only,
        english_only,
    }
}

struct Pair {
    chinese_index: usize,
    english_index: usize,
    overlap_ratio: f64,
    start_distance: u64,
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
    fn equal_timestamps_put_chinese_before_english() {
        let result = merge_bilingual(
            &[cue(1_000, 2_000, "中文")],
            &[cue(1_000, 2_000, "English")],
        );

        assert_eq!(
            result.cues,
            vec![Cue {
                start_ms: 1_000,
                end_ms: 2_000,
                lines: vec!["中文".to_owned(), "English".to_owned()],
            }]
        );
        assert_eq!(result.matched, 1);
        assert_eq!(result.chinese_only, 0);
        assert_eq!(result.english_only, 0);
    }

    #[test]
    fn partially_overlapping_cues_match_once_and_keep_chinese_timing() {
        let result = merge_bilingual(&[cue(0, 2_000, "中文")], &[cue(1_000, 3_000, "English")]);

        assert_eq!(result.cues[0].start_ms, 0);
        assert_eq!(result.cues[0].end_ms, 2_000);
        assert_eq!(
            result.cues[0].lines,
            vec!["中文".to_owned(), "English".to_owned()]
        );
        assert_eq!(result.matched, 1);
    }

    #[test]
    fn unmatched_chinese_and_english_cues_both_remain() {
        let result = merge_bilingual(
            &[cue(0, 1_000, "配对中文"), cue(2_000, 3_000, "仅中文")],
            &[
                cue(500, 1_500, "Matched"),
                cue(5_000, 6_000, "English only"),
            ],
        );

        assert_eq!(result.cues.len(), 3);
        assert_eq!(result.matched, 1);
        assert_eq!(result.chinese_only, 1);
        assert_eq!(result.english_only, 1);
        assert!(
            result
                .cues
                .iter()
                .any(|cue| cue.lines == vec!["仅中文".to_owned()])
        );
        assert!(
            result
                .cues
                .iter()
                .any(|cue| cue.lines == vec!["English only".to_owned()])
        );
    }

    #[test]
    fn two_english_cues_do_not_both_attach_to_one_chinese_cue() {
        let result = merge_bilingual(
            &[cue(0, 2_000, "中文")],
            &[cue(0, 1_000, "First"), cue(1_000, 2_000, "Second")],
        );

        assert_eq!(result.matched, 1);
        assert_eq!(result.english_only, 1);
        let first_count = result
            .cues
            .iter()
            .flat_map(|cue| &cue.lines)
            .filter(|line| line.as_str() == "First")
            .count();
        let second_count = result
            .cues
            .iter()
            .flat_map(|cue| &cue.lines)
            .filter(|line| line.as_str() == "Second")
            .count();
        assert_eq!(first_count + second_count, 2);
    }

    #[test]
    fn merged_srt_is_chronological_and_starts_at_one() {
        let result = merge_bilingual(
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
