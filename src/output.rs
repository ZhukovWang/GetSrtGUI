use anyhow::{Context, Result, bail};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMPORARY_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn output_path(source: &Path) -> PathBuf {
    source.with_extension("chs.srt")
}

pub fn write_new_atomic(target: &Path, contents: &str) -> Result<()> {
    if target.exists() {
        bail!("output already exists: {}", target.display());
    }
    let parent = target
        .parent()
        .with_context(|| format!("output path has no parent: {}", target.display()))?;
    let file_name = target
        .file_name()
        .and_then(|name| name.to_str())
        .context("output file name is not valid UTF-8")?;
    let counter = TEMPORARY_COUNTER.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(
        ".{file_name}.{}.{}.tmp",
        std::process::id(),
        counter
    ));

    write_file_new(&temporary, contents)?;

    match fs::hard_link(&temporary, target) {
        Ok(()) => {
            remove_temporary(&temporary);
            Ok(())
        }
        Err(link_error) => {
            if target.exists() {
                let _ = fs::remove_file(&temporary);
                bail!("output already exists: {}", target.display());
            }

            // Hard links are unavailable on exFAT/FAT32 and on many SMB/NAS
            // shares. Fall back to creating the target directly, still without
            // replacing an existing file.
            log::warn!(
                "hard link unavailable for {} ({link_error}); writing the output directly",
                target.display()
            );
            match OpenOptions::new().write(true).create_new(true).open(target) {
                Ok(file) => {
                    let result = write_open_file(file, contents, target);
                    if result.is_ok() {
                        remove_temporary(&temporary);
                    } else {
                        let _ = fs::remove_file(&temporary);
                    }
                    result
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    let _ = fs::remove_file(&temporary);
                    bail!("output already exists: {}", target.display());
                }
                Err(error) => {
                    let _ = fs::remove_file(&temporary);
                    Err(error).with_context(|| format!("create output {}", target.display()))
                }
            }
        }
    }
}

fn write_file_new(path: &Path, contents: &str) -> Result<()> {
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .with_context(|| format!("create output {}", path.display()))?;
    write_open_file(file, contents, path)
}

fn write_open_file(mut file: fs::File, contents: &str, path: &Path) -> Result<()> {
    let result = (|| -> std::io::Result<()> {
        file.write_all(contents.as_bytes())?;
        file.sync_all()
    })();

    if let Err(error) = result {
        drop(file);
        if let Err(remove_error) = fs::remove_file(path) {
            log::warn!(
                "could not remove incomplete output {}: {remove_error}",
                path.display()
            );
        }
        return Err(error).with_context(|| format!("write output {}", path.display()));
    }
    Ok(())
}

fn remove_temporary(path: &Path) {
    if let Err(error) = fs::remove_file(path) {
        // Antivirus/indexers and SMB servers can briefly lock the temporary
        // file. The output itself is already complete, so this is not fatal.
        log::warn!(
            "could not remove temporary output {}: {error}",
            path.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn output_path_uses_source_stem_and_zh_en_suffix() {
        let source = std::path::Path::new(r"F:\Videos\电影.mkv");

        assert_eq!(
            output_path(source),
            std::path::PathBuf::from(r"F:\Videos\电影.chs.srt")
        );
    }

    #[test]
    fn existing_target_is_rejected_without_changing_it() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("movie.chs.srt");
        fs::write(&target, "original").expect("existing output fixture");

        let error = write_new_atomic(&target, "replacement").expect_err("must not overwrite");

        assert!(error.to_string().contains("movie.chs.srt"));
        assert_eq!(
            fs::read_to_string(&target).expect("read original"),
            "original"
        );
    }

    #[test]
    fn successful_write_is_exact_and_leaves_no_temporary_file() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("movie.chs.srt");

        write_new_atomic(&target, "1\n00:00:00,000 --> 00:00:01,000\n中文\n")
            .expect("write output");

        assert_eq!(
            fs::read_to_string(&target).expect("read output"),
            "1\n00:00:00,000 --> 00:00:01,000\n中文\n"
        );
        assert_eq!(
            fs::read_dir(directory.path())
                .expect("read directory")
                .count(),
            1
        );
    }
}
