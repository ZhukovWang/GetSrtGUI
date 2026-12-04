use crate::jobs::JobEvent::{Cancelled, Failed, Finished, Progress, Skipped, Stage};
use crate::pipeline::{PreparedFile, ProcessReport, finish_file, prepare_file};
use crate::settings::TranslationConfig;
use crate::tools::{Cancelled as CancelledError, ToolPaths};
use crate::translate::TranslationProgress;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

#[derive(Debug, Clone, PartialEq)]
pub struct JobRequest {
    pub source: PathBuf,
    pub chinese_id: Option<u64>,
    pub english_id: u64,
    /// True when this file should be translated with AI. The live settings are
    /// read from the shared runtime config when the extractor starts this file,
    /// so edits made while other files are still running apply to queued files.
    pub translate: bool,
    pub notes: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobStage {
    WaitingExtract,
    Extracting,
    QueuedForTranslation,
    Translating,
    Merging,
}

impl JobStage {
    pub fn label(self) -> &'static str {
        match self {
            Self::WaitingExtract => "等待提取",
            Self::Extracting => "提取字幕中",
            Self::QueuedForTranslation => "等待翻译",
            Self::Translating => "翻译中",
            Self::Merging => "合并中",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum JobEvent {
    Stage {
        index: usize,
        source: PathBuf,
        stage: JobStage,
    },
    Progress {
        index: usize,
        source: PathBuf,
        stage: &'static str,
        done: usize,
        total: usize,
    },
    Finished {
        index: usize,
        source: PathBuf,
        report: ProcessReport,
    },
    Failed {
        index: usize,
        source: PathBuf,
        error: String,
    },
    Skipped {
        index: usize,
        source: PathBuf,
        reason: String,
    },
    Cancelled {
        index: usize,
        source: PathBuf,
    },
}

struct PreparedJob {
    index: usize,
    prepared: PreparedFile,
}

/// Runs two cooperating queues:
///
/// 1. Extraction workers scan/extract/parse MKVs. Files without AI translation
///    are also merged and written here.
/// 2. Translation workers consume prepared cue sets in FIFO order and write the
///    translated SRT. A finished translation immediately pulls the next
///    prepared file, so slow extraction does not leave translation slots idle.
pub fn spawn(
    tools: ToolPaths,
    requests: Vec<JobRequest>,
    cancel: Arc<AtomicBool>,
    file_concurrency: usize,
    translation: Arc<RwLock<TranslationConfig>>,
) -> mpsc::Receiver<JobEvent> {
    let (sender, receiver) = mpsc::channel();
    let total = requests.len();
    let workers = file_concurrency.clamp(1, 8).min(total.max(1));
    let queue = Arc::new(Mutex::new(
        requests.into_iter().enumerate().collect::<VecDeque<_>>(),
    ));
    let (prepared_tx, prepared_rx) = mpsc::channel::<PreparedJob>();
    let prepared_rx = Arc::new(Mutex::new(prepared_rx));
    log::info!(
        "starting {total} file(s): {workers} extraction worker(s), {workers} translation worker(s)"
    );

    // Start translation workers first so extracted files never wait for a
    // consumer to exist.
    for _ in 0..workers {
        let sender = sender.clone();
        let cancel = Arc::clone(&cancel);
        let prepared_rx = Arc::clone(&prepared_rx);
        let translation = Arc::clone(&translation);
        std::thread::spawn(move || {
            loop {
                let job = {
                    let receiver = prepared_rx.lock().expect("prepared queue");
                    match receiver.recv_timeout(Duration::from_millis(200)) {
                        Ok(job) => job,
                        Err(RecvTimeoutError::Timeout) => continue,
                        Err(RecvTimeoutError::Disconnected) => break,
                    }
                };
                if cancel.load(Ordering::Relaxed) {
                    let _ = sender.send(Cancelled {
                        index: job.index,
                        source: job.prepared.source,
                    });
                    continue;
                }
                let config = if job.prepared.chinese_cues.is_none() {
                    let config = translation.read().expect("translation config lock").clone();
                    if !config.enabled {
                        let _ = sender.send(Skipped {
                            index: job.index,
                            source: job.prepared.source,
                            reason: "AI 翻译已在运行中被关闭".to_owned(),
                        });
                        continue;
                    }
                    Some(config)
                } else {
                    None
                };
                if sender
                    .send(Stage {
                        index: job.index,
                        source: job.prepared.source.clone(),
                        stage: JobStage::Translating,
                    })
                    .is_err()
                {
                    return;
                }
                let progress_source = job.prepared.source.clone();
                let event_source = job.prepared.source.clone();
                let progress_sender = sender.clone();
                let mut on_progress = move |progress: TranslationProgress| {
                    let _ = progress_sender.send(Progress {
                        index: job.index,
                        source: progress_source.clone(),
                        stage: progress.stage,
                        done: progress.done,
                        total: progress.total,
                    });
                };
                let merge_sender = sender.clone();
                let merge_source = job.prepared.source.clone();
                let mut on_merge = move || {
                    let _ = merge_sender.send(Stage {
                        index: job.index,
                        source: merge_source.clone(),
                        stage: JobStage::Merging,
                    });
                };
                let event = finish_event(
                    job.index,
                    event_source,
                    finish_file(
                        job.prepared,
                        config.as_ref(),
                        Some(cancel.as_ref()),
                        &mut on_progress,
                        &mut on_merge,
                    ),
                );
                if sender.send(event).is_err() {
                    return;
                }
            }
        });
    }

    for _ in 0..workers {
        let sender = sender.clone();
        let cancel = Arc::clone(&cancel);
        let tools = tools.clone();
        let queue = Arc::clone(&queue);
        let translation = Arc::clone(&translation);
        let prepared_tx = prepared_tx.clone();
        std::thread::spawn(move || {
            loop {
                let next = queue.lock().expect("job queue").pop_front();
                let Some((index, request)) = next else {
                    break;
                };
                if cancel.load(Ordering::Relaxed) {
                    let _ = sender.send(Cancelled {
                        index,
                        source: request.source,
                    });
                    continue;
                }
                if sender
                    .send(Stage {
                        index,
                        source: request.source.clone(),
                        stage: JobStage::Extracting,
                    })
                    .is_err()
                {
                    return;
                }
                if cancel.load(Ordering::Relaxed) {
                    let _ = sender.send(Cancelled {
                        index,
                        source: request.source,
                    });
                    continue;
                }
                let translation = if request.translate {
                    let config = translation.read().expect("translation config lock").clone();
                    if !config.enabled {
                        let _ = sender.send(Skipped {
                            index,
                            source: request.source,
                            reason: "AI 翻译已在运行中被关闭".to_owned(),
                        });
                        continue;
                    }
                    Some(config)
                } else {
                    None
                };

                let prepared = match prepare_file(
                    &tools,
                    &request.source,
                    request.chinese_id,
                    request.english_id,
                    translation.as_ref(),
                    &request.notes,
                    Some(cancel.as_ref()),
                ) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        if sender
                            .send(failure_event(index, request.source, error))
                            .is_err()
                        {
                            return;
                        }
                        continue;
                    }
                };

                if prepared.chinese_cues.is_some() {
                    // Files that already have a Chinese track never enter the
                    // translation queue.
                    let source = prepared.source.clone();
                    let mut on_progress = |_| {};
                    let merge_sender = sender.clone();
                    let merge_source = prepared.source.clone();
                    let mut on_merge = move || {
                        let _ = merge_sender.send(Stage {
                            index,
                            source: merge_source.clone(),
                            stage: JobStage::Merging,
                        });
                    };
                    let event = finish_event(
                        index,
                        source,
                        finish_file(
                            prepared,
                            None,
                            Some(cancel.as_ref()),
                            &mut on_progress,
                            &mut on_merge,
                        ),
                    );
                    if sender.send(event).is_err() {
                        return;
                    }
                } else {
                    if sender
                        .send(Stage {
                            index,
                            source: prepared.source.clone(),
                            stage: JobStage::QueuedForTranslation,
                        })
                        .is_err()
                    {
                        return;
                    }
                    if let Err(error) = prepared_tx.send(PreparedJob { index, prepared }) {
                        let source = error.0.prepared.source;
                        let _ = sender.send(Failed {
                            index,
                            source,
                            error: "翻译队列已关闭".to_owned(),
                        });
                    }
                }
            }
        });
    }

    drop(prepared_tx);
    drop(sender);
    log::debug!("job workers started");
    receiver
}

fn finish_event(index: usize, source: PathBuf, result: anyhow::Result<ProcessReport>) -> JobEvent {
    match result {
        Ok(report) => {
            log::info!(
                "finished {} -> {}",
                source.display(),
                report.output.display()
            );
            Finished {
                index,
                source,
                report,
            }
        }
        Err(error) => failure_event(index, source, error),
    }
}

fn failure_event(index: usize, source: PathBuf, error: anyhow::Error) -> JobEvent {
    if error.is::<CancelledError>() {
        log::info!("cancelled {}", source.display());
        Cancelled { index, source }
    } else {
        log::error!("failed {}: {error:#}", source.display());
        Failed {
            index,
            source,
            error: format!("{error:#}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    fn missing_tools() -> ToolPaths {
        ToolPaths {
            mkvmerge: PathBuf::from("missing-mkvmerge.exe"),
            mkvextract: PathBuf::from("missing-mkvextract.exe"),
        }
    }

    #[test]
    fn cancelled_batch_sends_terminal_event_without_running_tools() {
        let cancel = Arc::new(AtomicBool::new(true));
        let receiver = spawn(
            missing_tools(),
            vec![JobRequest {
                source: PathBuf::from("missing.mkv"),
                chinese_id: Some(0),
                english_id: 1,
                translate: false,
                notes: String::new(),
            }],
            cancel.clone(),
            1,
            Arc::new(RwLock::new(TranslationConfig::default())),
        );

        let event = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("terminal event");

        assert!(matches!(event, JobEvent::Cancelled { index: 0, .. }));
        assert!(cancel.load(Ordering::Relaxed));
    }

    #[test]
    fn every_request_gets_a_terminal_event_with_parallel_workers() {
        let cancel = Arc::new(AtomicBool::new(false));
        let requests = (0..3)
            .map(|index| JobRequest {
                source: PathBuf::from(format!("missing-{index}.mkv")),
                chinese_id: Some(0),
                english_id: 1,
                translate: false,
                notes: String::new(),
            })
            .collect();
        let receiver = spawn(
            missing_tools(),
            requests,
            cancel,
            3,
            Arc::new(RwLock::new(TranslationConfig::default())),
        );

        let mut failed_indices = Vec::new();
        while failed_indices.len() < 3 {
            let event = receiver
                .recv_timeout(Duration::from_secs(5))
                .expect("terminal event");
            if let JobEvent::Failed { index, .. } = event {
                failed_indices.push(index);
            }
        }
        failed_indices.sort_unstable();
        assert_eq!(failed_indices, vec![0, 1, 2]);
    }

    #[test]
    fn extraction_stage_is_reported_before_the_terminal_event() {
        let receiver = spawn(
            missing_tools(),
            vec![JobRequest {
                source: PathBuf::from("missing.mkv"),
                chinese_id: Some(0),
                english_id: 1,
                translate: false,
                notes: String::new(),
            }],
            Arc::new(AtomicBool::new(false)),
            1,
            Arc::new(RwLock::new(TranslationConfig::default())),
        );

        let first = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("stage event");
        assert!(matches!(
            first,
            JobEvent::Stage {
                index: 0,
                stage: JobStage::Extracting,
                ..
            }
        ));
        let terminal = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("terminal event");
        assert!(matches!(terminal, JobEvent::Failed { index: 0, .. }));
    }

    #[test]
    fn disabled_runtime_translation_skips_ai_jobs_without_running_tools() {
        let receiver = spawn(
            missing_tools(),
            vec![JobRequest {
                source: PathBuf::from("missing.mkv"),
                chinese_id: None,
                english_id: 1,
                translate: true,
                notes: String::new(),
            }],
            Arc::new(AtomicBool::new(false)),
            1,
            Arc::new(RwLock::new(TranslationConfig {
                enabled: false,
                ..TranslationConfig::default()
            })),
        );

        let event = loop {
            let event = receiver
                .recv_timeout(Duration::from_secs(1))
                .expect("terminal event");
            if matches!(event, JobEvent::Skipped { .. }) {
                break event;
            }
        };

        match event {
            JobEvent::Skipped { reason, .. } => assert!(reason.contains("关闭")),
            other => panic!("unexpected event: {other:?}"),
        }
    }
}
