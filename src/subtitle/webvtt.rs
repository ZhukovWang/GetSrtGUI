use anyhow::{Context, Result, bail};

use super::{Cue, split_blocks};

pub fn parse(input: &str) -> Result<Vec<Cue>> {
    let normalized = input
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    let mut cues = Vec::new();
    for lines in split_blocks(&normalized) {
        if is_metadata_block(lines[0].trim_start()) {
            continue;
        }
        let timing_index = lines
            .iter()
            .position(|line| line.contains("-->"))
            .with_context(|| format!("WebVTT cue has no timestamp line: {}", lines.join("\n")))?;
        let (start_ms, end_ms) = parse_timing(lines[timing_index])?;
        if start_ms >= end_ms {
            bail!(
                "WebVTT cue end must be after start: {}",
                lines[timing_index]
            );
        }

        let text_lines = lines
            .iter()
            .skip(timing_index + 1)
            .map(|line| clean_text(line))
            .map(|line| line.trim().to_owned())
            .filter(|line| !line.is_empty())
            .collect::<Vec<_>>();
        if text_lines.is_empty() {
            bail!("WebVTT cue has no text: {}", timing_index + 1);
        }
        cues.push(Cue {
            start_ms,
            end_ms,
            lines: text_lines,
        });
    }

    Ok(cues)
}

fn is_metadata_block(first_line: &str) -> bool {
    ["WEBVTT", "NOTE", "STYLE", "REGION"]
        .iter()
        .any(|prefix| first_line.starts_with(prefix))
}

fn parse_timing(line: &str) -> Result<(u64, u64)> {
    let (start, rest) = line
        .split_once("-->")
        .with_context(|| format!("invalid WebVTT timestamp line: {line}"))?;
    let end = rest
        .split_whitespace()
        .next()
        .with_context(|| format!("invalid WebVTT timestamp line: {line}"))?;
    Ok((parse_timestamp(start.trim())?, parse_timestamp(end)?))
}

fn parse_timestamp(value: &str) -> Result<u64> {
    let (clock, fraction) = value
        .split_once(['.', ','])
        .with_context(|| format!("invalid WebVTT timestamp: {value}"))?;
    let parts = clock.split(':').collect::<Vec<_>>();
    let (hours, minutes, seconds) = match parts.as_slice() {
        [hours, minutes, seconds] => (*hours, *minutes, *seconds),
        [minutes, seconds] => ("0", *minutes, *seconds),
        _ => bail!("invalid WebVTT timestamp: {value}"),
    };
    let hours = hours
        .parse::<u64>()
        .with_context(|| format!("invalid WebVTT timestamp: {value}"))?;
    let minutes = minutes
        .parse::<u64>()
        .with_context(|| format!("invalid WebVTT timestamp: {value}"))?;
    let seconds = seconds
        .parse::<u64>()
        .with_context(|| format!("invalid WebVTT timestamp: {value}"))?;
    if fraction.is_empty()
        || fraction.len() > 3
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        bail!("invalid WebVTT timestamp fraction: {value}");
    }
    let mut millis = fraction.to_owned();
    while millis.len() < 3 {
        millis.push('0');
    }
    let millis = millis
        .parse::<u64>()
        .with_context(|| format!("invalid WebVTT timestamp: {value}"))?;
    if minutes >= 60 || seconds >= 60 {
        bail!("WebVTT timestamp component out of range: {value}");
    }

    Ok(((hours * 60 + minutes) * 60 + seconds) * 1_000 + millis)
}

/// Strips WebVTT inline tags such as `<i>`, `<c.yellow>` and `<v Speaker>` and
/// decodes the character entities that commonly appear in cue payloads.
fn clean_text(value: &str) -> String {
    let mut text = String::with_capacity(value.len());
    let mut in_tag = false;
    for character in value.chars() {
        match character {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => text.push(character),
            _ => {}
        }
    }
    decode_entities(&text)
}

fn decode_entities(value: &str) -> String {
    let mut output = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(index) = rest.find('&') {
        output.push_str(&rest[..index]);
        let tail = &rest[index..];
        match tail.find(';').filter(|end| *end <= 10) {
            Some(end) => {
                let entity = &tail[..=end];
                output.push_str(decode_entity(entity).unwrap_or(entity));
                rest = &tail[end + 1..];
            }
            None => {
                output.push_str(tail);
                rest = "";
            }
        }
    }
    output.push_str(rest);
    output
}

fn decode_entity(entity: &str) -> Option<&'static str> {
    match entity {
        "&amp;" => Some("&"),
        "&lt;" => Some("<"),
        "&gt;" => Some(">"),
        "&nbsp;" => Some(" "),
        "&quot;" => Some("\""),
        "&apos;" | "&#39;" => Some("'"),
        "&lrm;" | "&rlm;" => Some(""),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitle::Cue;

    const WEBVTT_FIXTURE: &str = "WEBVTT\nKind: captions\nLanguage: en\n\n\
         NOTE a comment\nthat spans lines\n\n\
         STYLE\n::cue { color: white }\n\n\
         intro\n00:01.500 --> 00:03.000 align:start position:10%\n\
         <i>Hello,</i> &amp; welcome\n\n\
         00:00:04.250 --> 00:00:05.500\n\
         <v Roger>Next line\n";

    #[test]
    fn parses_webvtt_header_blocks_and_inline_markup() {
        let cues = parse(WEBVTT_FIXTURE).expect("parse WebVTT fixture");

        assert_eq!(
            cues,
            vec![
                Cue {
                    start_ms: 1_500,
                    end_ms: 3_000,
                    lines: vec!["Hello, & welcome".to_owned()],
                },
                Cue {
                    start_ms: 4_250,
                    end_ms: 5_500,
                    lines: vec!["Next line".to_owned()],
                },
            ]
        );
    }

    #[test]
    fn webvtt_parser_accepts_bom_and_crlf() {
        let input = "\u{feff}WEBVTT\r\n\r\n00:00:01.000 --> 00:00:02.500\r\n中文\r\n";

        let cues = parse(input).expect("parse BOM and CRLF");

        assert_eq!(
            cues,
            vec![Cue {
                start_ms: 1_000,
                end_ms: 2_500,
                lines: vec!["中文".to_owned()],
            }]
        );
    }

    #[test]
    fn webvtt_parser_rejects_invalid_timestamp_instead_of_skipping() {
        let input = "WEBVTT\n\n00:00:01.000 --> nope\n丢失的字幕\n";

        let error = parse(input).expect_err("invalid timestamp must fail");

        assert!(error.to_string().contains("timestamp"));
    }

    #[test]
    fn webvtt_parser_accepts_blank_lines_with_spaces_between_cues() {
        let input = "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\n第一句\n \t\n00:00:03.000 --> 00:00:04.000\n第二句\n";

        let cues = parse(input).expect("parse whitespace separators");

        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].lines, vec!["第一句".to_owned()]);
        assert_eq!(cues[1].lines, vec!["第二句".to_owned()]);
    }
}
