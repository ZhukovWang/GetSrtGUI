use anyhow::{Context, Result};
use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MkvMetadata {
    #[serde(default)]
    pub tracks: Vec<MkvTrack>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MkvTrack {
    pub id: u64,
    #[serde(rename = "type")]
    pub track_type: String,
    #[serde(default)]
    pub codec: String,
    #[serde(default)]
    pub properties: TrackProperties,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct TrackProperties {
    #[serde(default)]
    pub language: Option<String>,
    #[serde(default)]
    pub language_ietf: Option<String>,
    #[serde(default, alias = "title")]
    pub track_name: Option<String>,
    #[serde(default)]
    pub default_track: bool,
    #[serde(default)]
    pub forced_track: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackSuggestion {
    pub chinese: Option<u64>,
    pub english: Option<u64>,
    pub needs_confirmation: bool,
    pub warnings: Vec<String>,
}

pub fn parse_metadata(bytes: &[u8]) -> Result<MkvMetadata> {
    serde_json::from_slice(bytes).context("parse mkvmerge JSON metadata")
}

pub fn subtitle_tracks(metadata: &MkvMetadata) -> Vec<&MkvTrack> {
    metadata
        .tracks
        .iter()
        .filter(|track| track.track_type.eq_ignore_ascii_case("subtitles"))
        .filter(|track| is_supported_text_codec(&track.codec))
        .collect()
}

pub fn suggest_tracks(metadata: &MkvMetadata) -> TrackSuggestion {
    let all_subtitles = metadata
        .tracks
        .iter()
        .filter(|track| track.track_type.eq_ignore_ascii_case("subtitles"))
        .collect::<Vec<_>>();
    let text_tracks = subtitle_tracks(metadata);

    let mut warnings = Vec::new();
    if text_tracks.is_empty() && !all_subtitles.is_empty() {
        warnings.push("检测到图形字幕轨道，首版不支持图像字幕 OCR".to_owned());
    }

    let chinese_candidates = ranked_candidates(&text_tracks, chinese_score);
    let english_candidates = ranked_candidates(&text_tracks, english_score);
    let mut chinese = chinese_candidates.first().map(|candidate| candidate.id);
    let mut english = english_candidates.first().map(|candidate| candidate.id);

    if chinese.is_some() && chinese == english {
        let chinese_score = chinese_candidates[0].score;
        let english_score = english_candidates[0].score;
        if chinese_score >= english_score {
            english = None;
        } else {
            chinese = None;
        }
        warnings.push("中英文候选指向同一条字幕轨道".to_owned());
    }

    if chinese.is_none() {
        warnings.push("未找到中文简体文本字幕轨道".to_owned());
    }
    if english.is_none() {
        warnings.push("未找到英文文本字幕轨道".to_owned());
    }

    let ambiguous = is_ambiguous(&chinese_candidates) || is_ambiguous(&english_candidates);
    TrackSuggestion {
        chinese,
        english,
        needs_confirmation: chinese.is_none()
            || english.is_none()
            || ambiguous
            || chinese_candidates
                .first()
                .is_some_and(|candidate| candidate.score < 4)
            || english_candidates
                .first()
                .is_some_and(|candidate| candidate.score < 4),
        warnings,
    }
}

pub fn is_supported_text_codec(codec: &str) -> bool {
    matches!(
        codec.to_ascii_uppercase().as_str(),
        "S_TEXT/UTF8"
            | "S_TEXT/ASS"
            | "S_TEXT/SSA"
            | "S_TEXT/WEBVTT"
            | "SUBRIP/SRT"
            | "ASS"
            | "SSA"
            | "SUBSTATIONALPHA"
            | "WEBVTT"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Candidate {
    id: u64,
    score: i32,
}

fn ranked_candidates(
    tracks: &[&MkvTrack],
    score: impl Fn(&MkvTrack) -> Option<i32>,
) -> Vec<Candidate> {
    let mut candidates = tracks
        .iter()
        .filter_map(|track| {
            score(track).map(|score| Candidate {
                id: track.id,
                score,
            })
        })
        .collect::<Vec<_>>();
    candidates.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| left.id.cmp(&right.id))
    });
    candidates
}

fn is_ambiguous(candidates: &[Candidate]) -> bool {
    matches!(
        candidates,
        [first, second, ..] if first.score == second.score
    )
}

fn chinese_score(track: &MkvTrack) -> Option<i32> {
    let languages = language_values(track);
    let name = normalized_name(track);

    if languages.iter().any(|language| language == "zh-hant")
        || name.contains('繁')
        || name.contains("traditional")
        || has_ascii_token(&name, "cht")
        || has_ascii_token(&name, "tc")
    {
        return None;
    }

    let mut score = 0;
    if languages
        .iter()
        .any(|language| matches!(language.as_str(), "zh-hans" | "zh-cn" | "zh-sg"))
    {
        score += 4;
    } else if languages
        .iter()
        .any(|language| language == "zh" || language == "chi" || language == "zho")
    {
        score += 2;
    }

    if name.contains("简体")
        || name.contains("简中")
        || name.contains('简')
        || name.contains("simplified")
        || has_ascii_token(&name, "chs")
        || has_ascii_token(&name, "sc")
    {
        score += 4;
    } else if name.contains("中文") || name.contains("chinese") {
        score += 2;
    }

    if track.properties.forced_track {
        score -= 2;
    }
    Some(score).filter(|score| *score > 0)
}

fn english_score(track: &MkvTrack) -> Option<i32> {
    let languages = language_values(track);
    let name = normalized_name(track);
    let mut score = 0;

    if languages
        .iter()
        .any(|language| language == "en" || language == "eng")
    {
        score += 4;
    }
    if name.contains("english") || name.contains('英') {
        score += 3;
    }

    if name.contains("sdh")
        || name.contains("hearing")
        || has_ascii_token(&name, "cc")
        || track.properties.forced_track
    {
        score -= 4;
    }

    Some(score).filter(|score| *score > 0)
}

fn language_values(track: &MkvTrack) -> Vec<String> {
    [
        track.properties.language.as_deref(),
        track.properties.language_ietf.as_deref(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .map(str::to_lowercase)
    .collect()
}

fn normalized_name(track: &MkvTrack) -> String {
    track
        .properties
        .track_name
        .as_deref()
        .unwrap_or_default()
        .trim()
        .to_lowercase()
}

fn has_ascii_token(value: &str, expected: &str) -> bool {
    value
        .split(|character: char| !character.is_ascii_alphanumeric())
        .any(|token| token == expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse(tracks: Vec<serde_json::Value>) -> MkvMetadata {
        let value = json!({
            "container": { "recognized": true, "supported": true },
            "unknown_future_field": 42,
            "tracks": tracks
        });
        parse_metadata(value.to_string().as_bytes()).expect("metadata fixture")
    }

    fn subtitle(
        id: u64,
        codec: &str,
        language: Option<&str>,
        language_ietf: Option<&str>,
        name: Option<&str>,
    ) -> serde_json::Value {
        json!({
            "id": id,
            "type": "subtitles",
            "codec": codec,
            "properties": {
                "language": language,
                "language_ietf": language_ietf,
                "track_name": name,
                "default_track": false,
                "forced_track": false,
                "unknown_track_property": "ignored"
            }
        })
    }

    #[test]
    fn parses_mkvmerge_metadata_with_unknown_fields() {
        let metadata = parse(vec![subtitle(
            3,
            "S_TEXT/UTF8",
            Some("zh"),
            Some("zh-Hans"),
            Some("简体中文"),
        )]);

        assert_eq!(metadata.tracks.len(), 1);
        assert_eq!(metadata.tracks[0].id, 3);
        assert_eq!(metadata.tracks[0].track_type, "subtitles");
        assert_eq!(
            metadata.tracks[0].properties.language.as_deref(),
            Some("zh")
        );
    }

    #[test]
    fn selects_simplified_chinese_and_english_tracks() {
        let metadata = parse(vec![
            subtitle(
                2,
                "S_TEXT/UTF8",
                Some("zh"),
                Some("zh-Hans"),
                Some("简体中文"),
            ),
            subtitle(5, "S_TEXT/UTF8", Some("en"), Some("en"), Some("English")),
        ]);

        let suggestion = suggest_tracks(&metadata);

        assert_eq!(suggestion.chinese, Some(2));
        assert_eq!(suggestion.english, Some(5));
        assert!(!suggestion.needs_confirmation);
    }

    #[test]
    fn prefers_normal_english_over_sdh() {
        let metadata = parse(vec![
            subtitle(
                4,
                "S_TEXT/UTF8",
                Some("en"),
                Some("en"),
                Some("English SDH"),
            ),
            subtitle(6, "S_TEXT/UTF8", Some("en"), Some("en"), Some("English")),
            subtitle(
                7,
                "S_TEXT/UTF8",
                Some("zh"),
                Some("zh-Hans"),
                Some("简体中文"),
            ),
        ]);

        assert_eq!(suggest_tracks(&metadata).english, Some(6));
    }

    #[test]
    fn rejects_pgs_only_metadata_and_warns() {
        let metadata = parse(vec![subtitle(
            8,
            "S_HDMV/PGS",
            Some("zh"),
            Some("zh-Hans"),
            Some("简体中文"),
        )]);

        assert!(subtitle_tracks(&metadata).is_empty());
        let suggestion = suggest_tracks(&metadata);
        assert_eq!(suggestion.chinese, None);
        assert_eq!(suggestion.english, None);
        assert!(suggestion.needs_confirmation);
        assert!(
            suggestion
                .warnings
                .iter()
                .any(|warning| warning.contains("图形字幕"))
        );
    }

    #[test]
    fn does_not_select_traditional_chinese_as_simplified() {
        let metadata = parse(vec![
            subtitle(
                9,
                "S_TEXT/UTF8",
                Some("zh"),
                Some("zh-Hant"),
                Some("繁體中文"),
            ),
            subtitle(10, "S_TEXT/UTF8", Some("en"), Some("en"), Some("English")),
        ]);

        let suggestion = suggest_tracks(&metadata);

        assert_eq!(suggestion.chinese, None);
        assert!(suggestion.needs_confirmation);
    }

    #[test]
    fn one_track_is_never_selected_for_both_languages() {
        let metadata = parse(vec![subtitle(
            11,
            "SubRip/SRT",
            Some("zh"),
            Some("zh-Hans"),
            Some("简体中文 English"),
        )]);

        let suggestion = suggest_tracks(&metadata);

        assert_eq!(suggestion.chinese, Some(11));
        assert_eq!(suggestion.english, None);
        assert!(suggestion.needs_confirmation);
    }

    #[test]
    fn recognizes_only_supported_text_codecs() {
        assert!(is_supported_text_codec("S_TEXT/UTF8"));
        assert!(is_supported_text_codec("S_TEXT/ASS"));
        assert!(is_supported_text_codec("S_TEXT/SSA"));
        assert!(is_supported_text_codec("S_TEXT/WEBVTT"));
        assert!(is_supported_text_codec("SubRip/SRT"));
        assert!(is_supported_text_codec("ASS"));
        assert!(is_supported_text_codec("SSA"));
        assert!(is_supported_text_codec("SubStationAlpha"));
        assert!(is_supported_text_codec("WebVTT"));
        assert!(!is_supported_text_codec("S_HDMV/PGS"));
    }

    #[test]
    fn selects_webvtt_english_track() {
        let metadata = parse(vec![subtitle(2, "WebVTT", Some("eng"), Some("en"), None)]);

        let suggestion = suggest_tracks(&metadata);

        assert_eq!(suggestion.english, Some(2));
        assert_eq!(suggestion.chinese, None);
    }
}
