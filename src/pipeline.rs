use crate::llm::HttpLlm;
use crate::metadata::{MkvMetadata, is_supported_text_codec, parse_metadata};
use crate::output::{output_path, write_new_atomic};
use crate::settings::{OutputMode, TranslationConfig};
use crate::subtitle::{ass, merge, merge::combine_tracks, srt, webvtt};
use crate::tools::{Cancelled, ToolPaths, process_command, run_command};
use crate::translate::{self, TranslationProgress, cache::TranslationCache};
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
    pub translated_cues: usize,
    pub warnings: Vec<String>,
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

/// Subtitle data extracted from one MKV, ready to be merged or translated.
/// Preparing owns all cues, so the temporary extraction directory can be
/// dropped before the job enters the translation queue.
pub struct PreparedFile {
    pub source: PathBuf,
    pub target: PathBuf,
    pub english_cues: Vec<crate::subtitle::Cue>,
    pub chinese_cues: Option<Vec<crate::subtitle::Cue>>,
    pub notes: String,
}

#[allow(clippy::too_many_arguments)]
pub fn process_file(
    tools: &ToolPaths,
    path: &Path,
    chinese_id: Option<u64>,
    english_id: u64,
    translation: Option<&TranslationConfig>,
    notes: &str,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(TranslationProgress),
    on_merge: &mut dyn FnMut(),
) -> Result<ProcessReport> {
    let prepared = prepare_file(
        tools,
        path,
        chinese_id,
        english_id,
        translation,
        notes,
        cancel,
    )?;
    finish_file(prepared, translation, cancel, on_progress, on_merge)
}

/// Extraction stage: scan the MKV, extract and parse the selected subtitle
/// tracks, then hand the cues to either the merge path or the translation
/// queue. No model request happens here.
#[allow(clippy::too_many_arguments)]
pub fn prepare_file(
    tools: &ToolPaths,
    path: &Path,
    chinese_id: Option<u64>,
    english_id: u64,
    translation: Option<&TranslationConfig>,
    notes: &str,
    cancel: Option<&AtomicBool>,
) -> Result<PreparedFile> {
    check_cancel(cancel)?;
    let target = output_path(path);
    if target.exists() {
        remove_translation_cache(path);
        bail!("output already exists: {}", target.display());
    }

    log::info!(
        "extracting {} (Chinese track {:?}, English track {english_id}, translation={})",
        path.display(),
        chinese_id,
        translation.is_some_and(|config| config.enabled)
    );

    let metadata = scan_file(tools, path, cancel)?;
    let english_track = metadata
        .tracks
        .iter()
        .find(|track| track.id == english_id)
        .with_context(|| format!("English subtitle track {english_id} is missing"))?;
    if !is_supported_text_codec(&english_track.codec) {
        bail!(
            "English track {english_id} is not a supported text codec: {}",
            english_track.codec
        );
    }

    let translation_enabled = translation.is_some_and(|config| config.enabled);
    let chinese_track = chinese_id
        .map(|id| {
            metadata
                .tracks
                .iter()
                .find(|track| track.id == id)
                .with_context(|| format!("Chinese subtitle track {id} is missing"))
        })
        .transpose()?;
    if let Some(track) = chinese_track
        && !is_supported_text_codec(&track.codec)
    {
        bail!(
            "Chinese track {} is not a supported text codec: {}",
            track.id,
            track.codec
        );
    }
    if chinese_track.is_none() && !translation_enabled {
        bail!("no Chinese subtitle track; enable AI translation or choose a Chinese track");
    }

    let temporary = tempfile::Builder::new()
        .prefix("get-srt-gui-")
        .tempdir()
        .context("create temporary extraction directory")?;
    let english_path = temporary.path().join(format!(
        "english.{}",
        extraction_extension(&english_track.codec)
    ));

    check_cancel(cancel)?;
    let mut command = process_command(&tools.mkvextract);
    command
        .arg(path)
        .arg("tracks")
        .arg(extraction_spec(english_id, &english_path));
    let chinese_path = if let Some(track) = chinese_track {
        let path = temporary
            .path()
            .join(format!("chinese.{}", extraction_extension(&track.codec)));
        command.arg(extraction_spec(track.id, &path));
        Some((path, track))
    } else {
        None
    };
    let extraction = run_command(command, cancel)
        .with_context(|| format!("run mkvextract for {}", path.display()))?;
    ensure_success("mkvextract", &extraction)?;

    check_cancel(cancel)?;
    let english_text = read_subtitle_text(&english_path, "English")?;
    let english_cues = parse_text_subtitle(&english_track.codec, &english_text)
        .context("parse English subtitles")?;
    if english_cues.is_empty() {
        bail!("English subtitle track contains no cues");
    }

    let chinese_cues = if let Some((chinese_path, chinese_track)) = chinese_path {
        let chinese_text = read_subtitle_text(&chinese_path, "Chinese")?;
        let cues = parse_text_subtitle(&chinese_track.codec, &chinese_text)
            .context("parse Chinese subtitles")?;
        if cues.is_empty() {
            bail!("Chinese subtitle track contains no cues");
        }
        Some(cues)
    } else {
        None
    };

    Ok(PreparedFile {
        source: path.to_owned(),
        target,
        english_cues,
        chinese_cues,
        notes: notes.to_owned(),
    })
}

/// Merge/write stage: either combine the existing Chinese track or translate
/// the English cues and write the final SRT.
pub fn finish_file(
    prepared: PreparedFile,
    translation: Option<&TranslationConfig>,
    cancel: Option<&AtomicBool>,
    on_progress: &mut dyn FnMut(TranslationProgress),
    on_merge: &mut dyn FnMut(),
) -> Result<ProcessReport> {
    let PreparedFile {
        source,
        target,
        english_cues,
        chinese_cues,
        notes,
    } = prepared;
    check_cancel(cancel)?;

    if let Some(chinese_cues) = chinese_cues {
        let combined = combine_tracks(&chinese_cues, &english_cues);
        check_cancel(cancel)?;
        let contents = srt::write(&combined.cues);
        on_merge();
        write_new_atomic(&target, &contents)?;
        remove_translation_cache(&source);
        log::info!(
            "wrote {}: {} Chinese cues, {} English cues (existing track kept separate)",
            target.display(),
            combined.chinese_cues,
            combined.english_cues
        );
        return Ok(ProcessReport {
            output: target,
            chinese_cues: combined.chinese_cues,
            english_cues: combined.english_cues,
            translated_cues: 0,
            warnings: Vec::new(),
        });
    }

    let translation = translation.context("translation configuration is missing")?;
    let client = HttpLlm::new(translation).map_err(anyhow::Error::from)?;
    let mut cache = TranslationCache::load_or_new(&source, &english_cues, translation, &notes);
    let outcome = translate::translate_english_cues_with_cache(
        &client,
        &english_cues,
        translation,
        &notes,
        Some(&mut cache),
        cancel,
        on_progress,
    )
    .context("translate English subtitles")?;
    check_cancel(cancel)?;

    let chinese_lines = outcome
        .chinese
        .iter()
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let cues = match translation.output_mode {
        OutputMode::BilingualSameCue => merge::translated_same_cue(&english_cues, &chinese_lines),
        OutputMode::BilingualSeparate => merge::translated_separate(&english_cues, &chinese_lines),
        OutputMode::ChineseOnly => merge::translated_chinese_only(&english_cues, &chinese_lines),
    }
    .context("combine translated subtitles")?;
    check_cancel(cancel)?;
    let contents = srt::write(&cues);
    on_merge();
    write_new_atomic(&target, &contents)?;
    if let Err(error) = cache.discard() {
        log::warn!("{error:#}");
    }

    for warning in &outcome.warnings {
        log::warn!("{}: {warning}", source.display());
    }
    log::info!(
        "wrote {}: {} English cues, {} translated cues, {} batches{}",
        target.display(),
        english_cues.len(),
        outcome.stats.translated_cues,
        outcome.stats.batches,
        if outcome.warnings.is_empty() {
            String::new()
        } else {
            format!(", {} warning(s)", outcome.warnings.len())
        }
    );
    Ok(ProcessReport {
        output: target,
        chinese_cues: outcome.stats.translated_cues,
        english_cues: english_cues.len(),
        translated_cues: outcome.stats.translated_cues,
        warnings: outcome.warnings,
    })
}

fn check_cancel(cancel: Option<&AtomicBool>) -> Result<()> {
    if cancel.is_some_and(|cancel| cancel.load(Ordering::Relaxed)) {
        return Err(Cancelled.into());
    }
    Ok(())
}

/// Removes a stale translation cache left by an older run, for example when a
/// Chinese track is now being merged instead of translating.
fn remove_translation_cache(source: &Path) {
    let path = crate::translate::cache::cache_path(source);
    match fs::remove_file(&path) {
        Ok(()) => log::info!("removed translation cache {}", path.display()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => log::warn!(
            "could not remove translation cache {}: {error}",
            path.display()
        ),
    }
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
        "S_TEXT/ASS" | "S_TEXT/SSA" | "SUBSTATIONALPHA" | "ASS" | "SSA" => "ass",
        "S_TEXT/WEBVTT" | "WEBVTT" => "vtt",
        _ => "srt",
    }
}

fn parse_text_subtitle(codec: &str, text: &str) -> Result<Vec<crate::subtitle::Cue>> {
    match codec.to_ascii_uppercase().as_str() {
        "S_TEXT/UTF8" | "SUBRIP/SRT" => srt::parse(text),
        "S_TEXT/ASS" | "S_TEXT/SSA" | "SUBSTATIONALPHA" | "ASS" | "SSA" => ass::parse(text),
        "S_TEXT/WEBVTT" | "WEBVTT" => webvtt::parse(text),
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

        let error = process_file(
            &tools,
            Path::new("missing.mkv"),
            None,
            1,
            None,
            "",
            Some(&cancel),
            &mut |_| {},
            &mut || {},
        )
        .expect_err("must be cancelled");

        assert!(error.downcast_ref::<Cancelled>().is_some());
    }

    #[test]
    fn maps_webvtt_to_vtt_extension_and_parser() {
        assert_eq!(extraction_extension("WebVTT"), "vtt");
        assert_eq!(extraction_extension("S_TEXT/WEBVTT"), "vtt");
        assert_eq!(extraction_extension("SubStationAlpha"), "ass");

        let cues =
            parse_text_subtitle("WebVTT", "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nHello\n")
                .expect("parse WebVTT");

        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].lines, vec!["Hello".to_owned()]);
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
