use log::{LevelFilter, Log, Metadata, Record};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const LOG_FILE_NAME: &str = "get-srt-gui.log";
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;

struct FileLogger {
    file: Mutex<File>,
}

static LOGGER: OnceLock<FileLogger> = OnceLock::new();
static LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

impl Log for FileLogger {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!("{} [{}] {}\n", timestamp(), record.level(), record.args());
        if let Ok(mut file) = self.file.try_lock() {
            let _ = file.write_all(line.as_bytes());
            let _ = file.flush();
        }
    }

    fn flush(&self) {
        if let Ok(mut file) = self.file.try_lock() {
            let _ = file.flush();
        }
    }
}

/// Initializes file logging. Returns the log path when logging is available.
///
/// The log lives next to the executable so the program stays portable. If that
/// directory is read-only, it falls back to the system temporary directory.
pub fn init() -> Option<PathBuf> {
    let (path, file) = open_log_file()?;
    let _ = LOG_PATH.set(path.clone());
    let logger = LOGGER.get_or_init(|| FileLogger {
        file: Mutex::new(file),
    });
    let _ = log::set_logger(logger);
    log::set_max_level(if cfg!(debug_assertions) {
        LevelFilter::Debug
    } else {
        LevelFilter::Info
    });

    log::info!(
        "get-srt-gui {} starting on {} {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    );
    log::info!("log file: {}", path.display());
    if let Ok(executable) = std::env::current_exe() {
        log::info!("executable: {}", executable.display());
    }
    if let Ok(directory) = std::env::current_dir() {
        log::debug!("working directory: {}", directory.display());
    }

    Some(path)
}

pub fn path() -> Option<PathBuf> {
    LOG_PATH.get().cloned()
}

pub fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        log::error!("panic: {info}\n{backtrace}");
        default_hook(info);
    }));
}

pub fn open_log() {
    #[cfg(windows)]
    {
        if let Some(path) = path() {
            if let Err(error) = std::process::Command::new("notepad.exe").arg(&path).spawn() {
                log::warn!("could not open log file {}: {error}", path.display());
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(path) = path()
            && let Err(error) = std::process::Command::new("open").arg(&path).spawn()
        {
            log::warn!("could not open log file {}: {error}", path.display());
        }
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        if let Some(path) = path()
            && let Err(error) = std::process::Command::new("xdg-open").arg(&path).spawn()
        {
            log::warn!("could not open log file {}: {error}", path.display());
        }
    }
}

fn open_log_file() -> Option<(PathBuf, File)> {
    for path in candidates() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        rotate_if_needed(&path);
        if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
            return Some((path, file));
        }
    }
    None
}

fn candidates() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Ok(executable) = std::env::current_exe()
        && let Some(directory) = executable.parent()
    {
        paths.push(directory.join(LOG_FILE_NAME));
    }
    paths.push(std::env::temp_dir().join(LOG_FILE_NAME));
    paths
}

fn rotate_if_needed(path: &Path) {
    let Ok(metadata) = fs::metadata(path) else {
        return;
    };
    if metadata.len() <= MAX_LOG_BYTES {
        return;
    }
    let old = path.with_file_name(format!("{LOG_FILE_NAME}.old"));
    let _ = fs::remove_file(&old);
    let _ = fs::rename(path, old);
}

fn timestamp() -> String {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let seconds = elapsed.as_secs();
    let millis = elapsed.subsec_millis();
    let days = (seconds / 86_400) as i64;
    let day_seconds = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        day_seconds / 3_600,
        (day_seconds % 3_600) / 60,
        day_seconds % 60
    )
}

// Howard Hinnant's civil_from_days algorithm, using days since 1970-01-01.
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (
        if month <= 2 { year + 1 } else { year },
        month as u32,
        day as u32,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_epoch_days_to_civil_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1));
    }
}
