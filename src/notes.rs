use anyhow::{Context, Result};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// A small per-file sidecar next to the MKV:
/// `Movie.mkv` -> `Movie.notes.txt`.
pub fn path(source: &Path) -> PathBuf {
    source.with_extension("notes.txt")
}

/// Read the sidecar if it exists. Missing files are normal and return an empty
/// note; other I/O errors are logged but do not block scanning.
pub fn load(source: &Path) -> String {
    let path = path(source);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return String::new(),
        Err(error) => {
            log::warn!("could not read film notes {}: {error}", path.display());
            return String::new();
        }
    };
    decode(&bytes).trim().to_owned()
}

/// Save notes atomically. An empty note removes the sidecar instead of leaving
/// an empty file behind.
pub fn save(source: &Path, text: &str) -> Result<()> {
    let text = text.trim();
    if text.is_empty() {
        return clear(source);
    }
    let path = path(source);
    let parent = path
        .parent()
        .with_context(|| format!("notes path has no parent: {}", path.display()))?;
    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("notes file name is not valid UTF-8")?;
    let temporary = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));

    let result = (|| {
        let mut file = fs::File::create(&temporary)
            .with_context(|| format!("create temporary notes {}", temporary.display()))?;
        file.write_all(text.as_bytes())
            .with_context(|| format!("write temporary notes {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("flush temporary notes {}", temporary.display()))?;
        fs::rename(&temporary, &path)
            .with_context(|| format!("move temporary notes into {}", path.display()))
    })();

    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

pub fn clear(source: &Path) -> Result<()> {
    let path = path(source);
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("remove notes {}", path.display())),
    }
}

fn decode(bytes: &[u8]) -> String {
    match std::str::from_utf8(bytes) {
        Ok(text) => text.trim_start_matches('\u{feff}').to_owned(),
        Err(_) => {
            let encoding = encoding_rs::Encoding::for_bom(bytes)
                .map(|(encoding, _)| encoding)
                .unwrap_or(encoding_rs::GB18030);
            let (text, _, _) = encoding.decode(bytes);
            text.trim_start_matches('\u{feff}').to_owned()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_uses_source_stem() {
        assert_eq!(
            path(Path::new(r"F:\Videos\Movie.mkv")),
            PathBuf::from(r"F:\Videos\Movie.notes.txt")
        );
    }

    #[test]
    fn saves_loads_and_clears_notes() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("Movie.mkv");
        fs::write(&source, b"fixture").expect("mkv fixture");

        save(&source, "  Film noir. 主角叫 Neo。 \n").expect("save notes");
        assert_eq!(load(&source), "Film noir. 主角叫 Neo。");

        clear(&source).expect("clear notes");
        assert_eq!(load(&source), "");
    }

    #[test]
    fn empty_note_removes_sidecar() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("Movie.mkv");
        fs::write(&source, b"fixture").expect("mkv fixture");
        save(&source, "note").expect("save notes");

        save(&source, "   ").expect("clear with empty text");

        assert!(!path(&source).exists());
    }
}
