use anyhow::{Context, Result, bail};
use std::fmt::Write;

use super::{Cue, split_blocks};

pub fn parse(input: &str) -> Result<Vec<Cue>> {
    let normalized = input
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    let mut cues = Vec::new();
    let mut first_error = None;
    let mut skipped = 0usize;
    for lines in split_blocks(&normalized) {
        match parse_block(&lines) {
            Ok(cue) => cues.push(cue),
            Err(error) => {
                skipped += 1;
                log::warn!("skipping invalid SRT cue: {error}");
                if first_error.is_none() {
                    first_error = Some(error.to_string());
                }
            }
        }
    }
    if cues.is_empty()
        && let Some(error) = first_error
    {
        bail!("SRT file contains no valid cues: {error}");
    }
    if skipped > 0 {
        log::warn!("skipped {skipped} invalid SRT cue(s)");
    }

    Ok(cues)
}

fn parse_block(lines: &[&str]) -> Result<Cue> {
    let timing_index = lines
        .iter()
        .position(|line| line.contains("-->"))
        .with_context(|| format!("SRT cue has no timestamp line: {}", lines.join("\n")))?;
    let (start_ms, end_ms) = parse_timing(lines[timing_index])?;
    if start_ms >= end_ms {
        bail!("SRT cue end must be after start: {}", lines[timing_index]);
    }

    let text_lines = lines
        .iter()
        .skip(timing_index + 1)
        .filter(|line| !line.trim().is_empty())
        .map(|line| (*line).to_owned())
        .collect::<Vec<_>>();
    if text_lines.is_empty() {
        bail!("SRT cue has no text: {}", timing_index + 1);
    }
    Ok(Cue {
        start_ms,
        end_ms,
        lines: text_lines,
    })
}

pub fn write(cues: &[Cue]) -> String {
    let mut output = String::new();
    for (index, cue) in cues.iter().enumerate() {
        if index > 0 {
            output.push('\n');
        }
        writeln!(output, "{}", index + 1).expect("write to String");
        writeln!(
            output,
            "{} --> {}",
            format_timestamp(cue.start_ms),
            format_timestamp(cue.end_ms)
        )
        .expect("write to String");
        for line in &cue.lines {
            writeln!(output, "{line}").expect("write to String");
        }
    }
    output
}

fn parse_timing(line: &str) -> Result<(u64, u64)> {
    let (start, end) = line
        .split_once("-->")
        .with_context(|| format!("invalid SRT timestamp line: {line}"))?;
    Ok((parse_timestamp(start.trim())?, parse_timestamp(end.trim())?))
}

fn parse_timestamp(value: &str) -> Result<u64> {
    let mut components = value.split(':');
    let hours = components
        .next()
        .context("missing timestamp hours")?
        .parse::<u64>()
        .with_context(|| format!("invalid timestamp: {value}"))?;
    let minutes = components
        .next()
        .context("missing timestamp minutes")?
        .parse::<u64>()
        .with_context(|| format!("invalid timestamp: {value}"))?;
    let seconds_and_millis = components.next().context("missing timestamp seconds")?;
    if components.next().is_some() {
        bail!("invalid timestamp: {value}");
    }

    let (seconds, fraction) = seconds_and_millis
        .split_once([',', '.'])
        .with_context(|| format!("invalid timestamp: {value}"))?;
    let seconds = seconds
        .parse::<u64>()
        .with_context(|| format!("invalid timestamp: {value}"))?;
    if fraction.is_empty()
        || fraction.len() > 3
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        bail!("invalid timestamp milliseconds: {value}");
    }
    let mut millis = fraction.to_owned();
    while millis.len() < 3 {
        millis.push('0');
    }
    let millis = millis
        .parse::<u64>()
        .with_context(|| format!("invalid timestamp: {value}"))?;
    if minutes >= 60 || seconds >= 60 || millis >= 1_000 {
        bail!("timestamp component out of range: {value}");
    }

    Ok(((hours * 60 + minutes) * 60 + seconds) * 1_000 + millis)
}

fn format_timestamp(milliseconds: u64) -> String {
    let hours = milliseconds / 3_600_000;
    let minutes = milliseconds % 3_600_000 / 60_000;
    let seconds = milliseconds % 60_000 / 1_000;
    let millis = milliseconds % 1_000;
    format!("{hours:02}:{minutes:02}:{seconds:02},{millis:03}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitle::Cue;

    #[test]
    fn srt_round_trips_chinese_and_multiple_lines() {
        let cues = vec![
            Cue {
                start_ms: 1_230,
                end_ms: 3_450,
                lines: vec!["第一行".to_owned(), "second line".to_owned()],
            },
            Cue {
                start_ms: 4_000,
                end_ms: 5_000,
                lines: vec!["下一句".to_owned()],
            },
        ];

        let encoded = write(&cues);
        let decoded = parse(&encoded).expect("parse generated SRT");

        assert_eq!(decoded, cues);
        assert!(encoded.starts_with("1\n00:00:01,230 --> 00:00:03,450\n"));
    }

    #[test]
    fn srt_parser_accepts_bom_and_crlf() {
        let input = "\u{feff}1\r\n00:00:01,000 --> 00:00:02,500\r\n中文\r\n\r\n";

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
    fn srt_parser_rejects_invalid_timestamp_instead_of_skipping() {
        let input = "1\nnot-a-timestamp\n丢失的字幕\n";

        let error = parse(input).expect_err("invalid timestamp must fail");

        assert!(error.to_string().contains("timestamp"));
    }

    #[test]
    fn srt_parser_accepts_blank_lines_with_spaces_between_cues() {
        let input = "1\n00:00:01,000 --> 00:00:02,000\n第一句\n \t \n2\n00:00:03,000 --> 00:00:04,000\n第二句\n";

        let cues = parse(input).expect("parse whitespace separators");

        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].lines, vec!["第一句".to_owned()]);
        assert_eq!(cues[1].lines, vec!["第二句".to_owned()]);
    }

    #[test]
    fn srt_parser_skips_bad_cues_when_valid_cues_remain() {
        let input = "1\n00:00:01,000 --> 00:00:02,000\n保留\n\n\
                     2\nbroken timestamp\n丢弃\n\n\
                     3\n00:00:03,000 --> 00:00:04,000\n也保留\n";

        let cues = parse(input).expect("skip invalid cue");

        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].lines, vec!["保留".to_owned()]);
        assert_eq!(cues[1].lines, vec!["也保留".to_owned()]);
    }

    #[test]
    fn srt_parser_accepts_one_or_two_digit_milliseconds() {
        let input = "1\n00:00:01,5 --> 00:00:02,50\n短毫秒\n";

        let cues = parse(input).expect("parse short milliseconds");

        assert_eq!(cues[0].start_ms, 1_500);
        assert_eq!(cues[0].end_ms, 2_500);
    }
}
