use anyhow::{Context, Result, bail};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMPORARY_COUNTER: AtomicU64 = AtomicU64::new(0);

pub fn output_path(source: &Path) -> PathBuf {
    source.with_extension("zh-en.srt")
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

    let result = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temporary)
            .with_context(|| format!("create temporary output {}", temporary.display()))?;
        file.write_all(contents.as_bytes())
            .with_context(|| format!("write temporary output {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("flush temporary output {}", temporary.display()))?;
        drop(file);

        fs::hard_link(&temporary, target)
            .with_context(|| format!("create output without overwriting {}", target.display()))?;
        fs::remove_file(&temporary)
            .with_context(|| format!("remove temporary output {}", temporary.display()))
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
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
            std::path::PathBuf::from(r"F:\Videos\电影.zh-en.srt")
        );
    }

    #[test]
    fn existing_target_is_rejected_without_changing_it() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("movie.zh-en.srt");
        fs::write(&target, "original").expect("existing output fixture");

        let error = write_new_atomic(&target, "replacement").expect_err("must not overwrite");

        assert!(error.to_string().contains("movie.zh-en.srt"));
        assert_eq!(
            fs::read_to_string(&target).expect("read original"),
            "original"
        );
    }

    #[test]
    fn successful_write_is_exact_and_leaves_no_temporary_file() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let target = directory.path().join("movie.zh-en.srt");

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
