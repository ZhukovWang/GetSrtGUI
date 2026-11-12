use crate::metadata::{MkvMetadata, is_supported_text_codec, parse_metadata};
use crate::output::{output_path, write_new_atomic};
use crate::subtitle::{ass, merge::merge_bilingual, srt};
use crate::tools::{ToolPaths, process_command};
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessReport {
    pub output: PathBuf,
    pub matched: usize,
    pub chinese_only: usize,
    pub english_only: usize,
}

pub fn scan_file(tools: &ToolPaths, path: &Path) -> Result<MkvMetadata> {
    let output = process_command(&tools.mkvmerge)
        .arg("-J")
        .arg(path)
        .output()
        .with_context(|| format!("run mkvmerge for {}", path.display()))?;
    parse_mkvmerge_output(
        output.status.code(),
        &output.stdout,
        &String::from_utf8_lossy(&output.stderr),
    )
}

pub fn process_file(
    tools: &ToolPaths,
    path: &Path,
    chinese_id: u64,
    english_id: u64,
) -> Result<ProcessReport> {
    let target = output_path(path);
    if target.exists() {
        bail!("output already exists: {}", target.display());
    }

    let metadata = scan_file(tools, path)?;
    let chinese_track = metadata
        .tracks
        .iter()
        .find(|track| track.id == chinese_id)
        .with_context(|| format!("Chinese subtitle track {chinese_id} is missing"))?;
    let english_track = metadata
        .tracks
        .iter()
        .find(|track| track.id == english_id)
        .with_context(|| format!("English subtitle track {english_id} is missing"))?;
    if !is_supported_text_codec(&chinese_track.codec) {
        bail!(
            "Chinese track {chinese_id} is not a supported text codec: {}",
            chinese_track.codec
        );
    }
    if !is_supported_text_codec(&english_track.codec) {
        bail!(
            "English track {english_id} is not a supported text codec: {}",
            english_track.codec
        );
    }

    let temporary = tempfile::Builder::new()
        .prefix("get-srt-gui-")
        .tempdir()
        .context("create temporary extraction directory")?;
    let chinese_path = temporary.path().join(format!(
        "chinese.{}",
        extraction_extension(&chinese_track.codec)
    ));
    let english_path = temporary.path().join(format!(
        "english.{}",
        extraction_extension(&english_track.codec)
    ));
    let extraction = process_command(&tools.mkvextract)
        .arg(path)
        .arg("tracks")
        .arg(extraction_spec(chinese_id, &chinese_path))
        .arg(extraction_spec(english_id, &english_path))
        .output()
        .with_context(|| format!("run mkvextract for {}", path.display()))?;
    ensure_success("mkvextract", &extraction)?;

    let chinese_text = fs::read_to_string(&chinese_path)
        .with_context(|| format!("read extracted Chinese subtitle {}", chinese_path.display()))?;
    let english_text = fs::read_to_string(&english_path)
        .with_context(|| format!("read extracted English subtitle {}", english_path.display()))?;
    let chinese_cues = parse_text_subtitle(&chinese_track.codec, &chinese_text)
        .context("parse Chinese subtitles")?;
    let english_cues = parse_text_subtitle(&english_track.codec, &english_text)
        .context("parse English subtitles")?;
    if chinese_cues.is_empty() {
        bail!("Chinese subtitle track contains no cues");
    }
    if english_cues.is_empty() {
        bail!("English subtitle track contains no cues");
    }

    let merged = merge_bilingual(&chinese_cues, &english_cues);
    let contents = srt::write(&merged.cues);
    write_new_atomic(&target, &contents)?;
    Ok(ProcessReport {
        output: target,
        matched: merged.matched,
        chinese_only: merged.chinese_only,
        english_only: merged.english_only,
    })
}

fn parse_mkvmerge_output(
    exit_code: Option<i32>,
    stdout: &[u8],
    stderr: &str,
) -> Result<MkvMetadata> {
    if !matches!(exit_code, Some(0 | 1)) {
        bail!(
            "mkvmerge metadata failed (exit {}): {}",
            exit_code
                .map(|code| code.to_string())
                .unwrap_or_else(|| "terminated".to_owned()),
            stderr.trim()
        );
    }
    parse_metadata(stdout).with_context(|| {
        if stderr.trim().is_empty() {
            "mkvmerge returned invalid JSON".to_owned()
        } else {
            format!("mkvmerge returned invalid JSON: {}", stderr.trim())
        }
    })
}

fn extraction_extension(codec: &str) -> &'static str {
    match codec.to_ascii_uppercase().as_str() {
        "S_TEXT/ASS" | "S_TEXT/SSA" | "ASS" | "SSA" => "ass",
        _ => "srt",
    }
}

fn parse_text_subtitle(codec: &str, text: &str) -> Result<Vec<crate::subtitle::Cue>> {
    match codec.to_ascii_uppercase().as_str() {
        "S_TEXT/UTF8" | "SUBRIP/SRT" => srt::parse(text),
        "S_TEXT/ASS" | "S_TEXT/SSA" | "ASS" | "SSA" => ass::parse(text),
        _ => bail!("unsupported text subtitle codec: {codec}"),
    }
}

fn extraction_spec(track_id: u64, path: &Path) -> OsString {
    let mut spec = OsString::from(format!("{track_id}:"));
    spec.push(path.as_os_str());
    spec
}

fn ensure_success(name: &str, output: &Output) -> Result<()> {
    if output.status.success() {
        return Ok(());
    }
    bail!(
        "{name} failed with {}: {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn warning_exit_with_valid_json_is_accepted() {
        let metadata = parse_mkvmerge_output(
            Some(1),
            br#"{"tracks":[{"id":1,"type":"subtitles","codec":"S_TEXT/UTF8"}]}"#,
            "warning",
        )
        .expect("warning JSON");

        assert_eq!(metadata.tracks.len(), 1);
    }

    #[test]
    fn failed_exit_without_json_is_rejected() {
        let error = parse_mkvmerge_output(Some(2), b"", "cannot open file")
            .expect_err("failed metadata command");

        assert!(error.to_string().contains("cannot open file"));
    }
}
