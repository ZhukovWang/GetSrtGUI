use super::clean_source;
use crate::settings::TranslationConfig;
use crate::subtitle::Cue;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Bump when the cache layout or the fields hashed into the fingerprint change.
const CACHE_VERSION: u32 = 1;
/// Bump when the translation prompts or quality passes change meaningfully.
const PROMPT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CacheEntry {
    text: String,
    chinese: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    fingerprint: String,
    cue_count: usize,
    entries: Vec<Option<CacheEntry>>,
}

/// Per-film translation memory stored next to the source MKV as
/// `<source>.chs.cache.json`. Entries are index-aligned with the English track
/// and are only reused when the cue text and the translation fingerprint match.
#[derive(Debug)]
pub struct TranslationCache {
    path: PathBuf,
    fingerprint: String,
    entries: Vec<Option<CacheEntry>>,
}

impl TranslationCache {
    pub fn load_or_new(
        source: &Path,
        cues: &[Cue],
        config: &TranslationConfig,
        notes: &str,
    ) -> Self {
        let path = cache_path(source);
        let fingerprint = fingerprint(config, notes);
        let empty = || Self {
            path: path.clone(),
            fingerprint: fingerprint.clone(),
            entries: vec![None; cues.len()],
        };

        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                if error.kind() != std::io::ErrorKind::NotFound {
                    log::warn!(
                        "could not read translation cache {}: {error}",
                        path.display()
                    );
                }
                return empty();
            }
        };
        let file = match serde_json::from_str::<CacheFile>(&text) {
            Ok(file) => file,
            Err(error) => {
                log::warn!(
                    "ignoring invalid translation cache {}: {error}",
                    path.display()
                );
                return empty();
            }
        };
        if file.version != CACHE_VERSION
            || file.fingerprint != fingerprint
            || file.cue_count != cues.len()
            || file.entries.len() != cues.len()
        {
            log::info!(
                "ignoring stale translation cache {} (version/fingerprint/cue count changed)",
                path.display()
            );
            return empty();
        }

        let mut entries = file.entries;
        let mut discarded = 0usize;
        for (index, slot) in entries.iter_mut().enumerate() {
            let expected = clean_source(&cues[index].lines.join("\n"));
            let invalid = slot
                .as_ref()
                .is_some_and(|entry| entry.text != expected || entry.chinese.trim().is_empty());
            if invalid {
                *slot = None;
                discarded += 1;
            }
        }
        if discarded > 0 {
            log::info!(
                "translation cache {}: discarded {discarded} cue(s) whose text changed",
                path.display()
            );
        }
        let restored = entries.iter().filter(|entry| entry.is_some()).count();
        if restored > 0 {
            log::info!(
                "translation cache {}: restored {restored} of {} cue(s)",
                path.display(),
                cues.len()
            );
        }

        Self {
            path,
            fingerprint,
            entries,
        }
    }

    pub fn lookup(&self, index: usize) -> Option<&str> {
        self.entries
            .get(index)
            .and_then(Option::as_ref)
            .map(|entry| entry.chinese.as_str())
    }

    pub fn store(&mut self, index: usize, source: &str, chinese: &str) {
        if self.entries.len() <= index {
            self.entries.resize_with(index + 1, || None);
        }
        self.entries[index] = Some(CacheEntry {
            text: source.to_owned(),
            chinese: chinese.to_owned(),
        });
    }

    pub fn save(&self) -> Result<()> {
        let file = CacheFile {
            version: CACHE_VERSION,
            fingerprint: self.fingerprint.clone(),
            cue_count: self.entries.len(),
            entries: self.entries.clone(),
        };
        let contents = serde_json::to_vec_pretty(&file).context("serialize translation cache")?;
        let parent = self
            .path
            .parent()
            .with_context(|| format!("cache path has no parent: {}", self.path.display()))?;
        let file_name = self
            .path
            .file_name()
            .and_then(|name| name.to_str())
            .context("cache file name is not valid UTF-8")?;
        let temporary = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
        fs::write(&temporary, contents)
            .with_context(|| format!("write translation cache {}", temporary.display()))?;
        if let Err(error) = fs::rename(&temporary, &self.path) {
            let _ = fs::remove_file(&temporary);
            return Err(error)
                .with_context(|| format!("replace translation cache {}", self.path.display()));
        }
        Ok(())
    }
    /// Removes the cache after the final SRT was written. Interrupted runs keep
    /// their cache so they can resume; successful ones should not leave
    /// sidecars next to the video.
    pub fn discard(&self) -> Result<()> {
        match fs::remove_file(&self.path) {
            Ok(()) => {
                log::info!("removed translation cache {}", self.path.display());
                Ok(())
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(error)
                .with_context(|| format!("remove translation cache {}", self.path.display())),
        }
    }
}

pub fn cache_path(source: &Path) -> PathBuf {
    source.with_extension("chs.cache.json")
}

fn fingerprint(config: &TranslationConfig, notes: &str) -> String {
    let mut hasher = Fnv::new();
    hasher.write_str("get-srt-gui/translation-cache");
    hasher.write(&CACHE_VERSION.to_le_bytes());
    hasher.write(&PROMPT_VERSION.to_le_bytes());
    hasher.write_str(config.base_url.trim());
    hasher.write_str(config.model.trim());
    hasher.write_str(&config.target_language);
    hasher.write_str(&super::truncate_text(notes, super::NOTES_MAX_CHARS));
    hasher.write(&[
        config.polish as u8,
        config.review as u8,
        config.auto_glossary as u8,
    ]);
    if let Some(path) = &config.glossary_path {
        hasher.write_str(&path.display().to_string());
        if let Ok(contents) = fs::read(path) {
            hasher.write(&(contents.len() as u64).to_le_bytes());
            hasher.write(&contents);
        }
    }
    hasher.finish()
}

/// Small stable FNV-1a hash so cache files stay valid across Rust versions.
struct Fnv(u64);

impl Fnv {
    fn new() -> Self {
        Self(0xcbf2_9ce4_8422_2325)
    }

    fn write(&mut self, bytes: &[u8]) {
        for &byte in bytes {
            self.0 ^= u64::from(byte);
            self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }

    fn write_str(&mut self, value: &str) {
        self.write(&(value.len() as u64).to_le_bytes());
        self.write(value.as_bytes());
    }

    fn finish(self) -> String {
        format!("{:016x}", self.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(text: &str) -> Cue {
        Cue {
            start_ms: 0,
            end_ms: 1_000,
            lines: vec![text.to_owned()],
        }
    }

    fn config() -> TranslationConfig {
        TranslationConfig::default()
    }

    #[test]
    fn cache_path_replaces_mkv_extension() {
        assert_eq!(
            cache_path(Path::new(r"F:\TV\Show.S01E01.mkv")),
            PathBuf::from(r"F:\TV\Show.S01E01.chs.cache.json")
        );
    }

    #[test]
    fn saves_and_restores_index_aligned_translations() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("movie.mkv");
        let cues = vec![cue("Hello"), cue("Goodbye")];
        let mut cache = TranslationCache::load_or_new(&source, &cues, &config(), "");
        cache.store(1, "Goodbye", "再见");
        cache.save().expect("save cache");

        let loaded = TranslationCache::load_or_new(&source, &cues, &config(), "");

        assert_eq!(loaded.lookup(0), None);
        assert_eq!(loaded.lookup(1), Some("再见"));
    }

    #[test]
    fn ignores_cache_when_notes_change() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("movie.mkv");
        let cues = vec![cue("Hello")];
        let mut cache = TranslationCache::load_or_new(&source, &cues, &config(), "first notes");
        cache.store(0, "Hello", "你好");
        cache.save().expect("save cache");

        let loaded = TranslationCache::load_or_new(&source, &cues, &config(), "changed notes");

        assert_eq!(loaded.lookup(0), None);
    }

    #[test]
    fn notes_beyond_the_prompt_budget_do_not_invalidate_cache() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("movie.mkv");
        let cues = vec![cue("Hello")];
        let prefix = "x".repeat(super::super::NOTES_MAX_CHARS);
        let first = format!("{prefix} first");
        let second = format!("{prefix} second");
        let mut cache = TranslationCache::load_or_new(&source, &cues, &config(), &first);
        cache.store(0, "Hello", "你好");
        cache.save().expect("save cache");

        let loaded = TranslationCache::load_or_new(&source, &cues, &config(), &second);

        assert_eq!(loaded.lookup(0), Some("你好"));
    }

    #[test]
    fn ignores_entries_whose_cue_text_changed() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("movie.mkv");
        let mut cache = TranslationCache::load_or_new(&source, &[cue("Hello")], &config(), "");
        cache.store(0, "Hello", "你好");
        cache.save().expect("save cache");

        let loaded = TranslationCache::load_or_new(&source, &[cue("Goodbye")], &config(), "");

        assert_eq!(loaded.lookup(0), None);
    }

    #[test]
    fn discard_removes_saved_cache_and_is_idempotent() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("movie.mkv");
        let cues = vec![cue("Hello")];
        let mut cache = TranslationCache::load_or_new(&source, &cues, &config(), "");
        cache.store(0, "Hello", "你好");
        cache.save().expect("save cache");
        assert!(cache_path(&source).exists());

        cache.discard().expect("discard cache");
        assert!(!cache_path(&source).exists());
        cache.discard().expect("discard is idempotent");
    }

    #[test]
    fn invalid_cache_file_is_ignored() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let source = directory.path().join("movie.mkv");
        fs::write(cache_path(&source), "{not json").expect("cache fixture");

        let cache = TranslationCache::load_or_new(&source, &[cue("Hello")], &config(), "");

        assert_eq!(cache.lookup(0), None);
    }
}
