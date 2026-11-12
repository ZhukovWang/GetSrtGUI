use crate::subtitle::Cue;
use anyhow::{Context, Result, bail};

pub fn parse(input: &str) -> Result<Vec<Cue>> {
    let normalized = input
        .trim_start_matches('\u{feff}')
        .replace("\r\n", "\n")
        .replace('\r', "\n");
    let mut in_events = false;
    let mut format = None;
    let mut cues = Vec::new();

    for (line_number, raw_line) in normalized.lines().enumerate() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_events = line.eq_ignore_ascii_case("[Events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(value) = line.strip_prefix("Format:") {
            let columns = value
                .split(',')
                .map(|column| column.trim().to_owned())
                .collect::<Vec<_>>();
            let start = required_column(&columns, "Start")?;
            let end = required_column(&columns, "End")?;
            let text = required_column(&columns, "Text")?;
            if text + 1 != columns.len() {
                bail!("ASS Text column must be last");
            }
            format = Some(EventFormat {
                columns,
                start,
                end,
                text,
            });
            continue;
        }
        let Some(payload) = line.strip_prefix("Dialogue:") else {
            continue;
        };
        let format = format.as_ref().with_context(|| {
            format!(
                "ASS Dialogue appears before Format at line {}",
                line_number + 1
            )
        })?;
        let fields = payload
            .trim_start()
            .splitn(format.columns.len(), ',')
            .collect::<Vec<_>>();
        if fields.len() != format.columns.len() {
            bail!(
                "ASS Dialogue has wrong field count at line {}",
                line_number + 1
            );
        }
        let start_ms = parse_ass_time(fields[format.start])?;
        let end_ms = parse_ass_time(fields[format.end])?;
        if start_ms >= end_ms {
            bail!(
                "ASS cue end must be after start at line {}",
                line_number + 1
            );
        }
        let lines = clean_ass_text(fields[format.text]);
        if lines.is_empty() {
            bail!("ASS cue has no text at line {}", line_number + 1);
        }
        cues.push(Cue {
            start_ms,
            end_ms,
            lines,
        });
    }

    Ok(cues)
}

struct EventFormat {
    columns: Vec<String>,
    start: usize,
    end: usize,
    text: usize,
}

fn required_column(columns: &[String], name: &str) -> Result<usize> {
    columns
        .iter()
        .position(|column| column.eq_ignore_ascii_case(name))
        .with_context(|| format!("ASS event format is missing {name}"))
}

fn parse_ass_time(value: &str) -> Result<u64> {
    let mut components = value.trim().split(':');
    let hours = components
        .next()
        .context("missing ASS timestamp hours")?
        .parse::<u64>()
        .with_context(|| format!("invalid ASS timestamp: {value}"))?;
    let minutes = components
        .next()
        .context("missing ASS timestamp minutes")?
        .parse::<u64>()
        .with_context(|| format!("invalid ASS timestamp: {value}"))?;
    let seconds_and_centis = components.next().context("missing ASS timestamp seconds")?;
    if components.next().is_some() {
        bail!("invalid ASS timestamp: {value}");
    }
    let (seconds, fraction) = seconds_and_centis
        .split_once('.')
        .with_context(|| format!("invalid ASS timestamp: {value}"))?;
    let seconds = seconds
        .parse::<u64>()
        .with_context(|| format!("invalid ASS timestamp: {value}"))?;
    if fraction.is_empty()
        || fraction.len() > 3
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
    {
        bail!("invalid ASS timestamp fraction: {value}");
    }
    let mut millis = fraction.to_owned();
    while millis.len() < 3 {
        millis.push('0');
    }
    let millis = millis
        .parse::<u64>()
        .with_context(|| format!("invalid ASS timestamp: {value}"))?;
    if minutes >= 60 || seconds >= 60 {
        bail!("ASS timestamp component out of range: {value}");
    }
    Ok(((hours * 60 + minutes) * 60 + seconds) * 1_000 + millis)
}

fn clean_ass_text(value: &str) -> Vec<String> {
    let mut text = String::with_capacity(value.len());
    let mut in_override = false;
    for character in value.chars() {
        match character {
            '{' => in_override = true,
            '}' => in_override = false,
            _ if !in_override => text.push(character),
            _ => {}
        }
    }
    text.replace("\\N", "\n")
        .replace("\\n", "\n")
        .split('\n')
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitle::Cue;

    const ASS_FIXTURE: &str = r#"[Script Info]
ScriptType: v4.00+

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.23,0:00:03.45,Default,,0,0,0,,{\i1}Hello,\Nworld{\i0}
Dialogue: 0,0:00:04.00,0:00:05.50,Default,,0,0,0,,下一句
"#;

    #[test]
    fn parses_ass_dialogue_times_and_text() {
        let cues = parse(ASS_FIXTURE).expect("parse ASS fixture");

        assert_eq!(
            cues,
            vec![
                Cue {
                    start_ms: 1_230,
                    end_ms: 3_450,
                    lines: vec!["Hello,".to_owned(), "world".to_owned()],
                },
                Cue {
                    start_ms: 4_000,
                    end_ms: 5_500,
                    lines: vec!["下一句".to_owned()],
                },
            ]
        );
    }

    #[test]
    fn ass_text_keeps_commas_after_the_text_column() {
        let cues = parse(
            "[Events]\nFormat: Layer, Start, End, Style, Text\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Default,Hello, world\n",
        )
        .expect("parse ASS with comma in text");

        assert_eq!(cues[0].lines, vec!["Hello, world".to_owned()]);
    }
}
