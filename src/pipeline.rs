use crate::metadata::{MkvMetadata, is_supported_text_codec, parse_metadata};
use crate::output::{output_path, write_new_atomic};
use crate::subtitle::{ass, merge::combine_tracks, srt};
use crate::tools::{Cancelled, ToolPaths, process_command, run_command};
use anyhow::{Context, Result, bail};
use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessReport {
    pub output: PathBuf,
    pub chinese_cues: usize,
    pub english_cues: usize,
}

pub fn scan_file(
    tools: &ToolPaths,
    path: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<MkvMetadata> {
    check_cancel(cancel)?;
    log::debug!("reading MKV metadata from {}", path.display());
    let mut command = process_command(&tools.mkvmerge);
    command.arg("-J").arg(path);
    let output = run_command(command, cancel)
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
    cancel: Option<&AtomicBool>,
) -> Result<ProcessReport> {
    check_cancel(cancel)?;
    let target = output_path(path);
    if target.exists() {
        bail!("output already exists: {}", target.display());
    }

    log::info!(
        "processing {} (Chinese track {chinese_id}, English track {english_id})",
        path.display()
    );

    let metadata = scan_file(tools, path, cancel)?;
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

    check_cancel(cancel)?;
    let mut command = process_command(&tools.mkvextract);
    command
        .arg(path)
        .arg("tracks")
        .arg(extraction_spec(chinese_id, &chinese_path))
        .arg(extraction_spec(english_id, &english_path));
    let extraction = run_command(command, cancel)
        .with_context(|| format!("run mkvextract for {}", path.display()))?;
    ensure_success("mkvextract", &extraction)?;

    check_cancel(cancel)?;
    let chinese_text = read_subtitle_text(&chinese_path, "Chinese")?;
    let english_text = read_subtitle_text(&english_path, "English")?;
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

    let combined = combine_tracks(&chinese_cues, &english_cues);
    check_cancel(cancel)?;
    let contents = srt::write(&combined.cues);
    write_new_atomic(&target, &contents)?;
    log::info!(
        "wrote {}: {} Chinese cues, {} English cues (kept separate)",
        target.display(),
        combined.chinese_cues,
        combined.english_cues
    );
    Ok(ProcessReport {
        output: target,
        chinese_cues: combined.chinese_cues,
        english_cues: combined.english_cues,
    })
}

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<()> {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
        return Err(Cancelled.into());
    }
    Ok(())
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
    if exit_code == Some(1) && !stderr.trim().is_empty() {
        log::warn!("mkvmerge metadata warnings: {}", stderr.trim());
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
    ensure_exit(name, output.status.code(), &output.stderr)
}

fn ensure_exit(name: &str, exit_code: Option<i32>, stderr: &[u8]) -> Result<()> {
    match exit_code {
        Some(0) => Ok(()),
        Some(1) => {
            let warnings = String::from_utf8_lossy(stderr);
            let warnings = warnings.trim();
            if warnings.is_empty() {
                log::warn!("{name} finished with warnings");
            } else {
                log::warn!("{name} finished with warnings: {warnings}");
            }
            // MKVToolNix uses exit code 1 for warnings even when the output was
            // written. Treat it as success, like mkvmerge's JSON scan above.
            Ok(())
        }
        code => bail!(
            "{name} failed with exit code {}: {}",
            code.map(|code| code.to_string())
                .unwrap_or_else(|| "terminated".to_owned()),
            String::from_utf8_lossy(stderr).trim()
        ),
    }
}

/// Reads an extracted subtitle and decodes legacy encodings instead of failing
/// on mislabeled GBK/ANSI files. matroska text tracks sometimes contain GBK
/// bytes even though the codec claims UTF-8.
fn read_subtitle_text(path: &Path, language: &str) -> Result<String> {
    let bytes = fs::read(path)
        .with_context(|| format!("read extracted {language} subtitle {}", path.display()))?;
    decode_subtitle(&bytes, language)
        .with_context(|| format!("decode {language} subtitle {}", path.display()))
}

fn decode_subtitle(bytes: &[u8], language: &str) -> Result<String> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Ok(text.trim_start_matches('\u{feff}').to_owned()),
        Err(_) => {
            let encoding = encoding_rs::Encoding::for_bom(bytes)
                .map(|(encoding, _)| encoding)
                .unwrap_or(encoding_rs::GB18030);
            let (text, actual_encoding, had_errors) = encoding.decode(bytes);
            if had_errors {
                log::warn!(
                    "{language} subtitle decoded as {} with replacement characters",
                    actual_encoding.name()
                );
            } else {
                log::warn!(
                    "{language} subtitle is not UTF-8; decoded as {}",
                    actual_encoding.name()
                );
            }
            Ok(text.trim_start_matches('\u{feff}').to_owned())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicBool;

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

    #[test]
    fn mkvextract_warning_exit_is_accepted() {
        assert!(ensure_exit("mkvextract", Some(1), b"Warning: recovered").is_ok());
        assert!(ensure_exit("mkvextract", Some(2), b"Error").is_err());
        assert!(ensure_exit("mkvextract", None, b"").is_err());
    }

    #[test]
    fn cancelled_flag_stops_before_running_tools() {
        let cancel = AtomicBool::new(true);
        let tools = ToolPaths {
            mkvmerge: PathBuf::from("missing-mkvmerge.exe"),
            mkvextract: PathBuf::from("missing-mkvextract.exe"),
        };

        let error = process_file(&tools, Path::new("missing.mkv"), 0, 1, Some(&cancel))
            .expect_err("must be cancelled");

        assert!(error.downcast_ref::<Cancelled>().is_some());
    }

    #[test]
    fn decodes_utf8_subtitle() {
        assert_eq!(
            decode_subtitle(
                "1\n00:00:01,000 --> 00:00:02,000\n你好\n".as_bytes(),
                "test"
            )
            .expect("decode UTF-8"),
            "1\n00:00:01,000 --> 00:00:02,000\n你好\n"
        );
    }

    #[test]
    fn decodes_gbk_subtitle() {
        let (bytes, _, _) = encoding_rs::GB18030.encode("你好，世界");

        let text = decode_subtitle(&bytes, "test").expect("decode GBK");

        assert_eq!(text, "你好，世界");
    }

    #[test]
    fn decodes_utf16_subtitle_with_bom() {
        let mut bytes = vec![0xFF, 0xFE];
        for unit in "你好".encode_utf16() {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }

        let text = decode_subtitle(&bytes, "test").expect("decode UTF-16");

        assert_eq!(text, "你好");
    }
}
