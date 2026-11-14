use chrono::{Days, Local, NaiveDate};
use log::{LevelFilter, Log, Metadata, Record};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const LOG_DIR_NAME: &str = "logs";
const LOG_EXTENSION: &str = ".log";
const MAX_LOG_BYTES: u64 = 4 * 1024 * 1024;
/// Keep today and the previous two calendar days; delete anything older.
const RETENTION_DAYS: u64 = 3;

struct LogState {
    directory: PathBuf,
    file: File,
    date: String,
    path: PathBuf,
}

struct FileLogger {
    state: Mutex<LogState>,
}

static LOGGER: OnceLock<FileLogger> = OnceLock::new();
static LOG_PATH: OnceLock<Mutex<PathBuf>> = OnceLock::new();

impl Log for FileLogger {
    fn enabled(&self, _metadata: &Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let line = format!("{} [{}] {}\n", timestamp(), record.level(), record.args());
        if let Ok(mut state) = self.state.try_lock() {
            let today = today();
            if state.date != today
                && let Some((file, path)) = open_dated_file(&state.directory, &today)
            {
                state.file = file;
                state.path = path;
                state.date = today;
                set_current_path(&state.path);
            }
            let _ = state.file.write_all(line.as_bytes());
            let _ = state.file.flush();
        }
    }

    fn flush(&self) {
        if let Ok(mut state) = self.state.try_lock() {
            let _ = state.file.flush();
        }
    }
}

/// Initializes file logging under `<exe>/logs/YYYY-MM-DD.log`, falling back to
/// `<temp>/get-srt-gui/logs`. Logs older than three calendar days are removed
/// on startup and whenever the date rolls over.
pub fn init() -> Option<PathBuf> {
    let (directory, path, file, date) = open_log_file()?;
    let _ = LOG_PATH.set(Mutex::new(path.clone()));
    let logger = LOGGER.get_or_init(|| FileLogger {
        state: Mutex::new(LogState {
            directory,
            file,
            date,
            path: path.clone(),
        }),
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
    LOG_PATH
        .get()
        .and_then(|path| path.lock().ok().map(|path| path.clone()))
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

fn open_log_file() -> Option<(PathBuf, PathBuf, File, String)> {
    for directory in log_directories() {
        if fs::create_dir_all(&directory).is_err() {
            continue;
        }
        prune_old_logs(&directory, Local::now().date_naive());
        let date = today();
        let path = directory.join(format!("{date}{LOG_EXTENSION}"));
        rotate_if_needed(&path);
        if let Ok(file) = OpenOptions::new().create(true).append(true).open(&path) {
            return Some((directory, path, file, date));
        }
    }
    None
}

fn open_dated_file(directory: &Path, date: &str) -> Option<(File, PathBuf)> {
    fs::create_dir_all(directory).ok()?;
    prune_old_logs(directory, Local::now().date_naive());
    let path = directory.join(format!("{date}{LOG_EXTENSION}"));
    rotate_if_needed(&path);
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .ok()?;
    Some((file, path))
}

fn set_current_path(path: &Path) {
    if let Some(current) = LOG_PATH.get()
        && let Ok(mut current) = current.lock()
    {
        *current = path.to_owned();
    }
}

fn log_directories() -> Vec<PathBuf> {
    let mut directories = Vec::new();
    if let Ok(executable) = std::env::current_exe()
        && let Some(directory) = executable.parent()
    {
        directories.push(directory.join(LOG_DIR_NAME));
    }
    directories.push(std::env::temp_dir().join("get-srt-gui").join(LOG_DIR_NAME));
    directories
}

fn rotate_if_needed(path: &Path) {
    let Ok(metadata) = fs::metadata(path) else {
        return;
    };
    if metadata.len() <= MAX_LOG_BYTES {
        return;
    }
    let Some(file_name) = path.file_name().and_then(|name| name.to_str()) else {
        return;
    };
    let old = path.with_file_name(format!("{file_name}.old"));
    let _ = fs::remove_file(&old);
    let _ = fs::rename(path, old);
}

fn prune_old_logs(directory: &Path, today: NaiveDate) {
    let Some(keep_from) = today.checked_sub_days(Days::new(RETENTION_DAYS.saturating_sub(1)))
    else {
        return;
    };
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    for entry in entries.flatten() {
        let file_name = entry.file_name();
        let Some(file_name) = file_name.to_str() else {
            continue;
        };
        let Some(date_text) = file_name
            .strip_suffix(".log.old")
            .or_else(|| file_name.strip_suffix(LOG_EXTENSION))
        else {
            continue;
        };
        let Ok(date) = NaiveDate::parse_from_str(date_text, "%Y-%m-%d") else {
            continue;
        };
        if date < keep_from {
            let _ = fs::remove_file(entry.path());
        }
    }
}

fn today() -> String {
    Local::now().format("%Y-%m-%d").to_string()
}

fn timestamp() -> String {
    Local::now().format("%Y-%m-%dT%H:%M:%S%.3f%:z").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_logs_older_than_three_calendar_days() {
        let directory = tempfile::tempdir().expect("temporary directory");
        for name in [
            "2024-01-01.log",
            "2024-01-02.log",
            "2024-01-02.log.old",
            "2024-01-03.log",
            "2024-01-04.log",
            "notes.txt",
        ] {
            fs::write(directory.path().join(name), "x").expect("log fixture");
        }
        let today = NaiveDate::from_ymd_opt(2024, 1, 5).expect("date");

        prune_old_logs(directory.path(), today);

        let mut remaining = fs::read_dir(directory.path())
            .expect("read directory")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        remaining.sort();
        assert_eq!(
            remaining,
            vec!["2024-01-03.log", "2024-01-04.log", "notes.txt"]
        );
    }

    #[test]
    fn ignores_files_without_a_parseable_date() {
        let directory = tempfile::tempdir().expect("temporary directory");
        fs::write(directory.path().join("not-a-date.log"), "x").expect("log fixture");
        fs::write(directory.path().join("2024-01-01.txt"), "x").expect("log fixture");

        prune_old_logs(
            directory.path(),
            NaiveDate::from_ymd_opt(2024, 1, 5).expect("date"),
        );

        assert_eq!(
            fs::read_dir(directory.path())
                .expect("read directory")
                .count(),
            2
        );
    }
}
