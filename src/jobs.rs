use crate::jobs::JobEvent::{Cancelled, Failed, Finished, Started};
use crate::pipeline::{ProcessReport, process_file};
use crate::tools::{Cancelled as CancelledError, ToolPaths};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobRequest {
    pub source: PathBuf,
    pub chinese_id: u64,
    pub english_id: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobEvent {
    Started {
        index: usize,
        source: PathBuf,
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
    Cancelled {
        index: usize,
        source: PathBuf,
    },
}

pub fn spawn(
    tools: ToolPaths,
    requests: Vec<JobRequest>,
    cancel: Arc<AtomicBool>,
) -> mpsc::Receiver<JobEvent> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        log::info!("starting batch of {} file(s)", requests.len());
        for (index, request) in requests.into_iter().enumerate() {
            if cancel.load(Ordering::Relaxed) {
                let _ = sender.send(Cancelled {
                    index,
                    source: request.source,
                });
                continue;
            }
            if sender
                .send(Started {
                    index,
                    source: request.source.clone(),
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
            let event = match process_file(
                &tools,
                &request.source,
                request.chinese_id,
                request.english_id,
                Some(cancel.as_ref()),
            ) {
                Ok(report) => {
                    log::info!(
                        "finished {} -> {}",
                        request.source.display(),
                        report.output.display()
                    );
                    Finished {
                        index,
                        source: request.source,
                        report,
                    }
                }
                Err(error) => {
                    if error.is::<CancelledError>() {
                        log::info!("cancelled {}", request.source.display());
                        Cancelled {
                            index,
                            source: request.source,
                        }
                    } else {
                        log::error!("failed {}: {error:#}", request.source.display());
                        Failed {
                            index,
                            source: request.source,
                            error: format!("{error:#}"),
                        }
                    }
                }
            };
            if sender.send(event).is_err() {
                return;
            }
        }
        log::info!("batch finished");
    });
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::Ordering;
    use std::time::Duration;

    #[test]
    fn cancelled_batch_sends_terminal_event_without_running_tools() {
        let cancel = Arc::new(AtomicBool::new(true));
        let receiver = spawn(
            ToolPaths {
                mkvmerge: PathBuf::from("missing-mkvmerge.exe"),
                mkvextract: PathBuf::from("missing-mkvextract.exe"),
            },
            vec![JobRequest {
                source: PathBuf::from("missing.mkv"),
                chinese_id: 0,
                english_id: 1,
            }],
            cancel.clone(),
        );

        let event = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("terminal event");

        assert!(matches!(event, JobEvent::Cancelled { index: 0, .. }));
        assert!(cancel.load(Ordering::Relaxed));
    }
}
