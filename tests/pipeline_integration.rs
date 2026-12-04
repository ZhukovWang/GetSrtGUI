use get_srt_gui::jobs::{JobEvent, JobRequest, JobStage, spawn as spawn_jobs};
use get_srt_gui::metadata::suggest_tracks;
use get_srt_gui::output::output_path;
use get_srt_gui::pipeline::{finish_file, prepare_file, process_file, scan_file};
use get_srt_gui::settings::TranslationConfig;
use get_srt_gui::tools::{ToolPaths, discover_tools};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::RwLock;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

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
    fs::write(
        get_srt_gui::translate::cache::cache_path(&mkv),
        "stale cache",
    )
    .expect("stale cache fixture");

    let metadata = scan_file(&tools, &mkv, None).expect("scan fixture");
    let suggestion = suggest_tracks(&metadata);
    let report = process_file(
        &tools,
        &mkv,
        suggestion.chinese,
        suggestion.english.expect("English track"),
        None,
        "",
        None,
        &mut |_| {},
        &mut || {},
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
    assert!(!get_srt_gui::translate::cache::cache_path(&mkv).exists());
}

#[test]
fn extraction_and_merge_stages_compose() {
    let Some(tools) = installed_tools() else {
        eprintln!("SKIP: MKVToolNix is not installed");
        return;
    };
    let directory = tempfile::tempdir().expect("temporary directory");
    let mkv = create_fixture_mkv(&tools, directory.path());
    let metadata = scan_file(&tools, &mkv, None).expect("scan fixture");
    let suggestion = suggest_tracks(&metadata);

    let prepared = prepare_file(
        &tools,
        &mkv,
        suggestion.chinese,
        suggestion.english.expect("English track"),
        None,
        "",
        None,
    )
    .expect("extract fixture");

    assert_eq!(prepared.english_cues.len(), 2);
    assert_eq!(
        prepared.chinese_cues.as_ref().map(Vec::len),
        Some(2),
        "Chinese cues stay in memory for the merge stage"
    );

    let report =
        finish_file(prepared, None, None, &mut |_| {}, &mut || {}).expect("merge extracted cues");
    assert_eq!(report.chinese_cues, 2);
    assert_eq!(report.english_cues, 2);
    assert!(report.output.exists());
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
        suggestion.chinese,
        suggestion.english.expect("English track"),
        None,
        "",
        None,
        &mut |_| {},
        &mut || {},
    )
    .expect_err("must not overwrite");

    assert!(error.to_string().contains("already exists"));
    assert_eq!(
        fs::read_to_string(&target).expect("read existing output"),
        "existing output"
    );
}

#[test]
fn translates_english_only_mkv_into_same_cue_bilingual_srt() {
    let Some(tools) = installed_tools() else {
        eprintln!("SKIP: MKVToolNix is not installed");
        return;
    };
    let directory = tempfile::tempdir().expect("temporary directory");
    let english = directory.path().join("English.srt");
    fs::write(
        &english,
        "1\n00:00:01,000 --> 00:00:02,000\nHello\n\n2\n00:00:03,000 --> 00:00:04,000\nGoodbye\n",
    )
    .expect("English subtitle fixture");
    let mkv = directory.path().join("English only.mkv");
    let status = Command::new(&tools.mkvmerge)
        .args(["-o"])
        .arg(&mkv)
        .args(["--language", "0:en", "--track-name", "0:English"])
        .arg(&english)
        .status()
        .expect("run mkvmerge");
    assert!(status.success(), "mkvmerge fixture creation failed");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake model");
    let address = listener.local_addr().expect("fake model address");
    let server = std::thread::spawn(move || {
        use std::io::{Read, Write};
        let (mut stream, _) = listener.accept().expect("accept model request");
        let mut request_bytes = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let read = stream.read(&mut buffer).expect("read model request");
            if read == 0 {
                break;
            }
            request_bytes.extend_from_slice(&buffer[..read]);
            if let Some(header_end) = request_bytes
                .windows(4)
                .position(|window| window == b"\r\n\r\n")
            {
                let headers = String::from_utf8_lossy(&request_bytes[..header_end]);
                let content_length = headers
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse::<usize>().ok())
                            .flatten()
                    })
                    .unwrap_or(0);
                if request_bytes.len() >= header_end + 4 + content_length {
                    break;
                }
            }
        }
        let request = String::from_utf8_lossy(&request_bytes);
        assert!(request.contains("User-provided film notes"));
        assert!(request.contains("科幻动作片"));
        let body = r#"{"choices":[{"message":{"content":"{\"translations\":[\"你好\",\"再见\"]}"},"finish_reason":"stop"}]}"#;
        let response = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .expect("write model response");
    });

    let metadata = scan_file(&tools, &mkv, None).expect("scan fixture");
    let suggestion = suggest_tracks(&metadata);
    let config = get_srt_gui::settings::TranslationConfig {
        enabled: true,
        base_url: format!("http://{address}/v1"),
        api_key: "test-key".to_owned(),
        api_key_env: String::new(),
        auto_glossary: false,
        polish: false,
        review: false,
        output_mode: get_srt_gui::settings::OutputMode::BilingualSameCue,
        ..get_srt_gui::settings::TranslationConfig::default()
    };
    let report = process_file(
        &tools,
        &mkv,
        None,
        suggestion.english.expect("English track"),
        Some(&config),
        "科幻动作片；主角 Neo 译「尼奥」。",
        None,
        &mut |_| {},
        &mut || {},
    )
    .expect("translate fixture");
    server.join().expect("fake model thread");

    assert_eq!(report.translated_cues, 2);
    let output = fs::read_to_string(&report.output).expect("read translated output");
    let cues = get_srt_gui::subtitle::srt::parse(&output).expect("parse translated output");
    let texts = cues
        .iter()
        .map(|cue| cue.lines.join("|"))
        .collect::<Vec<_>>();
    assert_eq!(texts, vec!["你好|Hello", "再见|Goodbye"]);
    assert!(!get_srt_gui::translate::cache::cache_path(&mkv).exists());
}

fn create_english_only_mkv(tools: &ToolPaths, directory: &Path, name: &str) -> std::path::PathBuf {
    let english = directory.join("English only.srt");
    fs::write(
        &english,
        "1\n00:00:01,000 --> 00:00:02,000\nHello\n\n2\n00:00:03,000 --> 00:00:04,000\nGoodbye\n",
    )
    .expect("English subtitle fixture");
    let mkv = directory.join(name);
    let status = Command::new(&tools.mkvmerge)
        .args(["-o"])
        .arg(&mkv)
        .args(["--language", "0:en", "--track-name", "0:English"])
        .arg(&english)
        .status()
        .expect("run mkvmerge");
    assert!(status.success(), "mkvmerge fixture creation failed");
    mkv
}

fn read_model_request(stream: &mut std::net::TcpStream) -> String {
    use std::io::Read;
    let mut data = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        let read = stream.read(&mut buffer).expect("read model request");
        if read == 0 {
            break;
        }
        data.extend_from_slice(&buffer[..read]);
        if let Some(header_end) = data.windows(4).position(|window| window == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&data[..header_end]).to_ascii_lowercase();
            let length = headers
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .and_then(|value| value.trim().parse::<usize>().ok())
                .unwrap_or(0);
            if data.len() >= header_end + 4 + length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&data).into_owned()
}

#[test]
fn jobs_pipeline_extracts_and_translates_through_two_queues() {
    let Some(tools) = installed_tools() else {
        eprintln!("SKIP: MKVToolNix is not installed");
        return;
    };
    let directory = tempfile::tempdir().expect("temporary directory");
    let first = create_english_only_mkv(&tools, directory.path(), "First.mkv");
    let second = create_english_only_mkv(&tools, directory.path(), "Second.mkv");

    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind fake model");
    let address = listener.local_addr().expect("fake model address");
    let server = std::thread::spawn(move || {
        use std::io::Write;
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().expect("accept model request");
            let request = read_model_request(&mut stream);
            assert!(request.contains("English subtitles to translate"));
            let body = r#"{"choices":[{"message":{"content":"{\"translations\":[\"你好\",\"再见\"]}"},"finish_reason":"stop"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream
                .write_all(response.as_bytes())
                .expect("write model response");
        }
    });

    let config = TranslationConfig {
        enabled: true,
        base_url: format!("http://{address}/v1"),
        api_key: "test-key".to_owned(),
        api_key_env: String::new(),
        auto_glossary: false,
        polish: false,
        review: false,
        concurrency: 2,
        file_concurrency: 2,
        ..TranslationConfig::default()
    };
    let requests = [&first, &second]
        .into_iter()
        .map(|mkv| {
            let metadata = scan_file(&tools, mkv, None).expect("scan fixture");
            let suggestion = suggest_tracks(&metadata);
            JobRequest {
                source: mkv.clone(),
                chinese_id: None,
                english_id: suggestion.english.expect("English track"),
                translate: true,
                notes: String::new(),
            }
        })
        .collect();

    let receiver = spawn_jobs(
        tools,
        requests,
        Arc::new(AtomicBool::new(false)),
        2,
        Arc::new(RwLock::new(config)),
    );
    let deadline = Instant::now() + Duration::from_secs(30);
    let mut finished = 0;
    let mut stages: BTreeMap<usize, Vec<JobStage>> = BTreeMap::new();
    while finished < 2 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        let event = receiver.recv_timeout(remaining).expect("job event");
        match event {
            JobEvent::Stage { index, stage, .. } => {
                stages.entry(index).or_default().push(stage);
            }
            JobEvent::Finished { index, .. } => {
                assert_eq!(
                    stages.get(&index).map(Vec::as_slice),
                    Some(
                        [
                            JobStage::Extracting,
                            JobStage::QueuedForTranslation,
                            JobStage::Translating,
                            JobStage::Merging,
                        ]
                        .as_slice()
                    ),
                    "unexpected stage sequence for file {index}"
                );
                finished += 1;
            }
            JobEvent::Failed { error, .. } => panic!("job failed: {error}"),
            _ => {}
        }
    }
    server.join().expect("fake model thread");

    assert!(output_path(&first).exists());
    assert!(output_path(&second).exists());
}

#[test]
fn existing_chinese_file_reports_extract_then_merge_stages() {
    let Some(tools) = installed_tools() else {
        eprintln!("SKIP: MKVToolNix is not installed");
        return;
    };
    let directory = tempfile::tempdir().expect("temporary directory");
    let mkv = create_fixture_mkv(&tools, directory.path());
    let metadata = scan_file(&tools, &mkv, None).expect("scan fixture");
    let suggestion = suggest_tracks(&metadata);

    let receiver = spawn_jobs(
        tools,
        vec![JobRequest {
            source: mkv.clone(),
            chinese_id: suggestion.chinese,
            english_id: suggestion.english.expect("English track"),
            translate: false,
            notes: String::new(),
        }],
        Arc::new(AtomicBool::new(false)),
        1,
        Arc::new(RwLock::new(TranslationConfig::default())),
    );

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut stages = Vec::new();
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match receiver.recv_timeout(remaining).expect("job event") {
            JobEvent::Stage { stage, .. } => stages.push(stage),
            JobEvent::Finished { .. } => break,
            JobEvent::Failed { error, .. } => panic!("job failed: {error}"),
            _ => {}
        }
    }

    assert_eq!(stages, vec![JobStage::Extracting, JobStage::Merging]);
}
