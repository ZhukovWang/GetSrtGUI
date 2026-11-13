use anyhow::{Context, Result};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

#[cfg(windows)]
const MKVMERGE: &str = "mkvmerge.exe";
#[cfg(windows)]
const MKVEXTRACT: &str = "mkvextract.exe";
#[cfg(not(windows))]
const MKVMERGE: &str = "mkvmerge";
#[cfg(not(windows))]
const MKVEXTRACT: &str = "mkvextract";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolPaths {
    pub mkvmerge: PathBuf,
    pub mkvextract: PathBuf,
}

/// Error used to distinguish a user cancellation from a real command failure.
#[derive(Debug)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("operation cancelled")
    }
}

impl std::error::Error for Cancelled {}

pub fn validate_tool_files(directory: &Path) -> Result<ToolPaths> {
    let mkvmerge = directory.join(MKVMERGE);
    let mkvextract = directory.join(MKVEXTRACT);

    if !mkvmerge.is_file() {
        anyhow::bail!("missing {MKVMERGE} in {}", directory.display());
    }
    if !mkvextract.is_file() {
        anyhow::bail!("missing {MKVEXTRACT} in {}", directory.display());
    }

    Ok(ToolPaths {
        mkvmerge,
        mkvextract,
    })
}

pub fn validate_tool_dir(directory: &Path) -> Result<ToolPaths> {
    let paths = validate_tool_files(directory)?;
    log::debug!("checking MKVToolNix programs in {}", directory.display());
    run_version(&paths.mkvmerge, "mkvmerge")?;
    run_version(&paths.mkvextract, "mkvextract")?;
    Ok(paths)
}

pub fn discover_tools(custom_dir: Option<&Path>) -> Option<ToolPaths> {
    let fallback_directories = path_directories()
        .chain(common_directories())
        .collect::<Vec<_>>();
    discover_tools_from(custom_dir, fallback_directories, validate_tool_dir)
}

fn discover_tools_from(
    custom_dir: Option<&Path>,
    fallback_directories: impl IntoIterator<Item = PathBuf>,
    validate: impl Fn(&Path) -> Result<ToolPaths>,
) -> Option<ToolPaths> {
    if let Some(directory) = custom_dir {
        match validate(directory) {
            Ok(paths) => {
                log::info!("using saved MKVToolNix directory {}", directory.display());
                return Some(paths);
            }
            Err(error) => {
                log::debug!(
                    "saved MKVToolNix directory {} is not usable: {error:#}",
                    directory.display()
                );
            }
        }
    }

    for directory in fallback_directories {
        match validate(&directory) {
            Ok(paths) => {
                log::info!("using MKVToolNix directory {}", directory.display());
                return Some(paths);
            }
            Err(error) => {
                log::debug!(
                    "MKVToolNix candidate {} is not usable: {error:#}",
                    directory.display()
                );
            }
        }
    }

    None
}

fn run_version(executable: &Path, name: &str) -> Result<()> {
    let output = process_command(executable)
        .arg("--version")
        .output()
        .with_context(|| format!("start {name} at {}", executable.display()))?;
    if !output.status.success() {
        anyhow::bail!("{name} version check failed with {}", output.status);
    }
    let version = String::from_utf8_lossy(&output.stdout);
    let version = version.lines().next().unwrap_or("").trim();
    log::info!(
        "{name} version check ok: {version} ({})",
        executable.display()
    );
    Ok(())
}

pub(crate) fn process_command(executable: &Path) -> Command {
    #[allow(unused_mut)]
    let mut command = Command::new(executable);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Runs a command. When `cancel` is supplied, the child process is polled and
/// terminated if the flag is set, so a stuck network share can be cancelled.
pub(crate) fn run_command(mut command: Command, cancel: Option<&AtomicBool>) -> Result<Output> {
    log::info!("running {command:?}");
    let Some(cancel) = cancel else {
        return command.output().context("start command");
    };

    if cancel.load(Ordering::Relaxed) {
        return Err(Cancelled.into());
    }

    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = command.spawn().context("start command")?;
    let stdout = child.stdout.take().context("capture command stdout")?;
    let stderr = child.stderr.take().context("capture command stderr")?;
    let stdout_reader = std::thread::spawn(move || read_all(stdout));
    let stderr_reader = std::thread::spawn(move || read_all(stderr));

    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(error).context("wait for command");
            }
        }

        if cancel.load(Ordering::Relaxed) {
            log::info!("cancelling running command with pid {}", child.id());
            let _ = child.kill();
            let _ = child.wait();
            let _ = stdout_reader.join();
            let _ = stderr_reader.join();
            return Err(Cancelled.into());
        }

        std::thread::sleep(Duration::from_millis(100));
    };

    let stdout = stdout_reader.join().unwrap_or_default();
    let stderr = stderr_reader.join().unwrap_or_default();
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn read_all(mut reader: impl Read) -> Vec<u8> {
    let mut buffer = Vec::new();
    let _ = reader.read_to_end(&mut buffer);
    buffer
}

fn path_directories() -> impl Iterator<Item = PathBuf> {
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|value| std::env::split_paths(&value).collect::<Vec<_>>())
}

fn common_directories() -> impl Iterator<Item = PathBuf> {
    let mut directories = Vec::new();
    for variable in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(root) = std::env::var_os(variable) {
            directories.push(PathBuf::from(root).join("MKVToolNix"));
        }
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        directories.push(
            PathBuf::from(local_app_data)
                .join("Programs")
                .join("MKVToolNix"),
        );
    }
    #[cfg(target_os = "macos")]
    {
        directories.push(PathBuf::from("/opt/homebrew/bin"));
        directories.push(PathBuf::from("/usr/local/bin"));
        directories.push(PathBuf::from("/Applications/MKVToolNix.app/Contents/MacOS"));
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        directories.push(PathBuf::from("/usr/bin"));
        directories.push(PathBuf::from("/usr/local/bin"));
        directories.push(PathBuf::from("/snap/bin"));
    }
    directories.into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn accepts_directory_with_both_expected_programs() {
        let directory = tempfile::tempdir().expect("temporary directory");
        fs::write(directory.path().join(MKVMERGE), b"fixture").expect("mkvmerge fixture");
        fs::write(directory.path().join(MKVEXTRACT), b"fixture").expect("mkvextract fixture");

        let paths = validate_tool_files(directory.path()).expect("tool files");

        assert_eq!(paths.mkvmerge, directory.path().join(MKVMERGE));
        assert_eq!(paths.mkvextract, directory.path().join(MKVEXTRACT));
    }

    #[test]
    fn missing_extractor_names_the_missing_program() {
        let directory = tempfile::tempdir().expect("temporary directory");
        fs::write(directory.path().join(MKVMERGE), b"fixture").expect("mkvmerge fixture");

        let error = validate_tool_files(directory.path()).expect_err("missing mkvextract");

        assert!(error.to_string().contains(MKVEXTRACT));
    }

    #[test]
    fn full_validation_rejects_non_runnable_program() {
        let directory = tempfile::tempdir().expect("temporary directory");
        fs::write(directory.path().join(MKVMERGE), b"not an executable").expect("mkvmerge fixture");
        fs::write(directory.path().join(MKVEXTRACT), b"not an executable")
            .expect("mkvextract fixture");

        let error = validate_tool_dir(directory.path()).expect_err("invalid programs");

        assert!(error.to_string().contains("mkvmerge"));
    }

    #[test]
    fn custom_directory_wins_before_fallback_directories() {
        let custom = std::path::PathBuf::from(r"C:\Custom\MKVToolNix");
        let fallback = std::path::PathBuf::from(r"C:\Fallback\MKVToolNix");
        let candidates = vec![custom.clone(), fallback];

        let found = discover_tools_from(Some(&custom), candidates, |directory| {
            Ok(ToolPaths {
                mkvmerge: directory.join(MKVMERGE),
                mkvextract: directory.join(MKVEXTRACT),
            })
        })
        .expect("custom tool paths");

        assert_eq!(found.mkvmerge, custom.join(MKVMERGE));
    }
}
