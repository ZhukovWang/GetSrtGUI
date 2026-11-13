use get_srt_gui::metadata::suggest_tracks;
use get_srt_gui::output::output_path;
use get_srt_gui::pipeline::{process_file, scan_file};
use get_srt_gui::tools::{ToolPaths, discover_tools};
use std::fs;
use std::path::Path;
use std::process::Command;

fn installed_tools() -> Option<ToolPaths> {
    discover_tools(None)
}

fn create_fixture_mkv(tools: &ToolPaths, directory: &Path) -> std::path::PathBuf {
    let chinese = directory.join("中文.srt");
    let english = directory.join("English.srt");
    fs::write(
        &chinese,
        "1\n00:00:01,000 --> 00:00:02,000\n你好\n\n2\n00:00:03,000 --> 00:00:04,000\n再见\n",
    )
    .expect("Chinese subtitle fixture");
    fs::write(
        &english,
        "1\n00:00:01,000 --> 00:00:02,000\nHello\n\n2\n00:00:03,000 --> 00:00:04,000\nGoodbye\n",
    )
    .expect("English subtitle fixture");

    let mkv = directory.join("测试 电影.mkv");
    let status = Command::new(&tools.mkvmerge)
        .args(["-o"])
        .arg(&mkv)
        .args(["--language", "0:zh-Hans", "--track-name", "0:简体中文"])
        .arg(&chinese)
        .args(["--language", "0:en", "--track-name", "0:English"])
        .arg(&english)
        .status()
        .expect("run mkvmerge");
    assert!(status.success(), "mkvmerge fixture creation failed");
    mkv
}

#[test]
fn creates_separate_chinese_and_english_cues_from_real_mkv() {
    let Some(tools) = installed_tools() else {
        eprintln!("SKIP: MKVToolNix is not installed");
        return;
    };
    let directory = tempfile::tempdir().expect("temporary directory");
    let mkv = create_fixture_mkv(&tools, directory.path());

    let metadata = scan_file(&tools, &mkv, None).expect("scan fixture");
    let suggestion = suggest_tracks(&metadata);
    let report = process_file(
        &tools,
        &mkv,
        suggestion.chinese.expect("Chinese track"),
        suggestion.english.expect("English track"),
        None,
    )
    .expect("process fixture");

    let output = fs::read_to_string(&report.output).expect("read combined output");
    assert_eq!(report.output, output_path(&mkv));
    assert!(report.output.to_string_lossy().ends_with(".chs.srt"));
    assert_eq!(report.chinese_cues, 2);
    assert_eq!(report.english_cues, 2);
    let cues = get_srt_gui::subtitle::srt::parse(&output).expect("parse combined output");
    let texts = cues
        .iter()
        .map(|cue| cue.lines.join("|"))
        .collect::<Vec<_>>();
    assert_eq!(texts, vec!["你好", "Hello", "再见", "Goodbye"]);
    assert!(!output.contains("你好\nHello"));
    assert!(!output.contains("再见\nGoodbye"));
}

#[test]
fn refuses_to_overwrite_existing_bilingual_srt() {
    let Some(tools) = installed_tools() else {
        eprintln!("SKIP: MKVToolNix is not installed");
        return;
    };
    let directory = tempfile::tempdir().expect("temporary directory");
    let mkv = create_fixture_mkv(&tools, directory.path());
    let metadata = scan_file(&tools, &mkv, None).expect("scan fixture");
    let suggestion = suggest_tracks(&metadata);
    let target = output_path(&mkv);
    fs::write(&target, "existing output").expect("existing output fixture");

    let error = process_file(
        &tools,
        &mkv,
        suggestion.chinese.expect("Chinese track"),
        suggestion.english.expect("English track"),
        None,
    )
    .expect_err("must not overwrite");

    assert!(error.to_string().contains("already exists"));
    assert_eq!(
        fs::read_to_string(&target).expect("read existing output"),
        "existing output"
    );
}
