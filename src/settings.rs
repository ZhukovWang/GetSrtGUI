use crate::secrets;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const CONFIG_VERSION: u32 = 1;
/// Upper bound for `max_output_tokens`. Some long-context providers advertise
/// a 384K output budget; values above this are almost certainly a mistake.
pub const MAX_OUTPUT_TOKENS: u32 = 384 * 1024;
/// Batches larger than this are almost always an alignment problem rather than
/// a context-window limitation.
pub const MAX_BATCH_CUES: usize = 1_000;
/// Upper bound for the source-text budget of one request. A full episode of
/// subtitles is only a few thousand characters, so 500K chars already leaves
/// plenty of room even for 1M-token context windows.
pub const MAX_BATCH_CHARS: usize = 500_000;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub version: u32,
    pub mkvtoolnix_dir: Option<PathBuf>,
    pub translation: TranslationConfig,
    pub metadata: MetadataConfig,
    /// Decryption warnings from the last load. Not persisted.
    #[serde(skip)]
    pub secret_warnings: Vec<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            mkvtoolnix_dir: None,
            translation: TranslationConfig::default(),
            metadata: MetadataConfig::default(),
            secret_warnings: Vec::new(),
        }
    }
}

/// Optional metadata lookup used by the "影片说明" editor. TMDB has a free
/// official API and returns Chinese overviews, genres and credits.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MetadataConfig {
    pub tmdb_api_key: String,
    pub tmdb_api_key_env: String,
}

impl Default for MetadataConfig {
    fn default() -> Self {
        Self {
            tmdb_api_key: String::new(),
            tmdb_api_key_env: "TMDB_API_KEY".to_owned(),
        }
    }
}

impl MetadataConfig {
    pub fn api_key_value(&self) -> Option<String> {
        if !self.tmdb_api_key_env.trim().is_empty()
            && let Ok(value) = std::env::var(self.tmdb_api_key_env.trim())
            && !value.trim().is_empty()
        {
            return Some(value.trim().to_owned());
        }
        let stored = self.tmdb_api_key.trim();
        (!stored.is_empty()).then(|| stored.to_owned())
    }

    pub fn has_api_key(&self) -> bool {
        self.api_key_value().is_some()
    }
}

impl fmt::Debug for MetadataConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MetadataConfig")
            .field(
                "tmdb_api_key",
                &if self.tmdb_api_key.is_empty() {
                    ""
                } else {
                    "***"
                },
            )
            .field("tmdb_api_key_env", &self.tmdb_api_key_env)
            .finish()
    }
}

/// How the translated Chinese text is combined with the English source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    /// One SRT cue with Chinese lines followed by the English lines.
    #[default]
    BilingualSameCue,
    /// Chinese and English remain separate cues with the same timeline.
    BilingualSeparate,
    /// Only the Chinese translation is written.
    ChineseOnly,
}

impl OutputMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::BilingualSameCue => "中英同条（中文在上）",
            Self::BilingualSeparate => "中英分条",
            Self::ChineseOnly => "仅中文",
        }
    }
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TranslationConfig {
    /// Enables the AI translation path when a file has no usable Chinese track.
    pub enabled: bool,
    /// Provider preset name. It only fills defaults; the fields below are authoritative.
    pub provider: String,
    pub base_url: String,
    pub model: String,
    /// Optional key stored in the portable config. Prefer `api_key_env` when possible.
    pub api_key: String,
    pub api_key_env: String,
    pub target_language: String,
    /// Maximum number of cues in one model request.
    pub batch_cues: usize,
    /// Maximum number of source characters in one model request.
    pub batch_chars: usize,
    /// Number of files processed at the same time.
    pub file_concurrency: usize,
    /// Number of previous translated cue pairs supplied as rolling context.
    pub context_cues: usize,
    /// Number of batches translated concurrently. 1 keeps the old sequential order.
    pub concurrency: usize,
    pub max_retries: u32,
    pub timeout_seconds: u64,
    pub max_output_tokens: u32,
    pub temperature: f32,
    /// Second pass that improves naturalness without changing meaning.
    pub polish: bool,
    /// Compare source and translation, then repair concrete review issues.
    pub review: bool,
    /// Extract a film synopsis and recurring names/terms before translating.
    pub auto_glossary: bool,
    pub glossary_path: Option<PathBuf>,
    pub output_mode: OutputMode,
}

impl Default for TranslationConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            provider: "deepseek".to_owned(),
            base_url: "https://api.deepseek.com/v1".to_owned(),
            model: "deepseek-chat".to_owned(),
            api_key: String::new(),
            api_key_env: "DEEPSEEK_API_KEY".to_owned(),
            target_language: "简体中文".to_owned(),
            batch_cues: 30,
            batch_chars: 4_000,
            file_concurrency: 4,
            context_cues: 4,
            concurrency: 3,
            max_retries: 3,
            timeout_seconds: 120,
            max_output_tokens: 65_536,
            temperature: 0.3,
            polish: true,
            review: true,
            auto_glossary: true,
            glossary_path: None,
            output_mode: OutputMode::BilingualSameCue,
        }
    }
}

impl TranslationConfig {
    /// Fill connection fields from a named preset. Existing user values are
    /// replaced because choosing a preset is an explicit action.
    pub fn apply_provider_preset(&mut self, provider: &str) {
        self.provider = provider.to_owned();
        // A key belongs to one provider; never carry it across a preset switch,
        // otherwise it could be sent to a different endpoint by accident.
        self.api_key.clear();
        match provider {
            "deepseek" => {
                self.base_url = "https://api.deepseek.com/v1".to_owned();
                self.model = "deepseek-chat".to_owned();
                self.api_key_env = "DEEPSEEK_API_KEY".to_owned();
            }
            "openai" => {
                self.base_url = "https://api.openai.com/v1".to_owned();
                self.model = "gpt-4.1-mini".to_owned();
                self.api_key_env = "OPENAI_API_KEY".to_owned();
            }
            "ollama" => {
                self.base_url = "http://localhost:11434/v1".to_owned();
                self.model = "qwen2.5:14b".to_owned();
                self.api_key_env = String::new();
            }
            _ => {}
        }
    }

    /// Resolve the key from the environment first, then from the portable
    /// config. Environment variables avoid writing secrets to disk.
    pub fn api_key_value(&self) -> Option<String> {
        if !self.api_key_env.trim().is_empty()
            && let Ok(value) = std::env::var(self.api_key_env.trim())
            && !value.trim().is_empty()
        {
            return Some(value.trim().to_owned());
        }
        let stored = self.api_key.trim();
        (!stored.is_empty()).then(|| stored.to_owned())
    }

    pub fn has_api_key(&self) -> bool {
        self.api_key_value().is_some()
    }

    pub fn is_local_provider(&self) -> bool {
        matches!(self.provider.as_str(), "ollama" | "vllm")
            || self.base_url.contains("localhost")
            || self.base_url.contains("127.0.0.1")
    }

    /// Validate every setting that would make a translation run fail before
    /// any subtitle work starts.
    pub fn validate_for_run(&self) -> Result<()> {
        if !self.enabled {
            return Ok(());
        }
        self.validate_connection_fields()?;
        if !self.has_api_key() && !self.is_local_provider() {
            bail!(
                "未找到 API Key：请填写 Key，或设置环境变量 {}",
                if self.api_key_env.trim().is_empty() {
                    "（当前未指定环境变量）"
                } else {
                    self.api_key_env.trim()
                }
            );
        }
        if let Some(path) = &self.glossary_path
            && !path.as_os_str().is_empty()
            && !path.is_file()
        {
            bail!("术语表文件不存在：{}", path.display());
        }
        Ok(())
    }

    pub fn validate_connection_fields(&self) -> Result<()> {
        let base_url = self.base_url.trim();
        if base_url.is_empty() {
            bail!("请填写 API Base URL");
        }
        if !(base_url.starts_with("https://") || base_url.starts_with("http://")) {
            bail!("Base URL 必须以 http:// 或 https:// 开头");
        }
        if self.model.trim().is_empty() {
            bail!("请填写模型名称");
        }
        if self.batch_cues == 0 {
            bail!("每批字幕条数必须大于 0");
        }
        if self.batch_cues > MAX_BATCH_CUES {
            bail!("每批字幕条数不能超过 {MAX_BATCH_CUES}");
        }
        if !(500..=MAX_BATCH_CHARS).contains(&self.batch_chars) {
            bail!("每批最大字符数必须在 500–{MAX_BATCH_CHARS} 之间");
        }
        if !(1..=8).contains(&self.file_concurrency) {
            bail!("同时处理文件数必须在 1–8 之间");
        }
        if self.context_cues > 20 {
            bail!("上下文条数不能超过 20");
        }
        if !(1..=8).contains(&self.concurrency) {
            bail!("并发请求数必须在 1–8 之间");
        }
        if self.max_retries > 10 {
            bail!("重试次数不能超过 10");
        }
        if self.timeout_seconds == 0 || self.timeout_seconds > 600 {
            bail!("请求超时必须在 1–600 秒之间");
        }
        if self.max_output_tokens == 0 {
            bail!("最大输出 token 必须大于 0");
        }
        if self.max_output_tokens > MAX_OUTPUT_TOKENS {
            bail!("最大输出 token 不能超过 {MAX_OUTPUT_TOKENS}");
        }
        if !(0.0..=2.0).contains(&self.temperature) {
            bail!("temperature 必须在 0–2 之间");
        }
        if !self.api_key_env.trim().is_empty() {
            let name = self.api_key_env.trim();
            let mut characters = name.chars();
            let valid_first = characters
                .next()
                .is_some_and(|character| character.is_ascii_alphabetic() || character == '_');
            if !valid_first
                || !characters
                    .all(|character| character.is_ascii_alphanumeric() || character == '_')
            {
                bail!("环境变量名只能包含字母、数字和下划线，且不能以数字开头");
            }
        }
        Ok(())
    }
}

impl fmt::Debug for TranslationConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("TranslationConfig")
            .field("enabled", &self.enabled)
            .field("provider", &self.provider)
            .field("base_url", &self.base_url)
            .field("model", &self.model)
            .field("api_key", &if self.api_key.is_empty() { "" } else { "***" })
            .field("api_key_env", &self.api_key_env)
            .field("target_language", &self.target_language)
            .field("batch_cues", &self.batch_cues)
            .field("batch_chars", &self.batch_chars)
            .field("file_concurrency", &self.file_concurrency)
            .field("context_cues", &self.context_cues)
            .field("concurrency", &self.concurrency)
            .field("max_retries", &self.max_retries)
            .field("timeout_seconds", &self.timeout_seconds)
            .field("max_output_tokens", &self.max_output_tokens)
            .field("temperature", &self.temperature)
            .field("polish", &self.polish)
            .field("review", &self.review)
            .field("auto_glossary", &self.auto_glossary)
            .field("glossary_path", &self.glossary_path)
            .field("output_mode", &self.output_mode)
            .finish()
    }
}

/// Windows keeps the config next to the executable so the program stays
/// portable. macOS and Linux use the per-user config directory, because the
/// application bundle / install directory is usually read-only.
pub fn config_path() -> Result<PathBuf> {
    #[cfg(windows)]
    {
        let executable = std::env::current_exe().context("locate current executable")?;
        let directory = executable
            .parent()
            .context("current executable has no parent directory")?;
        Ok(directory.join("config.json"))
    }
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME").context("HOME is not set")?;
        Ok(PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("get-srt-gui")
            .join("config.json"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
            .context("neither XDG_CONFIG_HOME nor HOME is set")?;
        Ok(base.join("get-srt-gui").join("config.json"))
    }
}

pub fn load_from(path: &Path) -> AppConfig {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) => {
            if error.kind() != std::io::ErrorKind::NotFound {
                log::warn!("could not read config {}: {error}", path.display());
            }
            return AppConfig::default();
        }
    };
    match serde_json::from_slice::<AppConfig>(&bytes) {
        Ok(mut config) if config.version == CONFIG_VERSION => {
            config.secret_warnings = decrypt_secret_fields(&mut config);
            for warning in &config.secret_warnings {
                log::warn!("{warning}");
            }
            log::info!("loaded config {}", path.display());
            config
        }
        Ok(config) => {
            log::warn!(
                "config {} uses unsupported version {}",
                path.display(),
                config.version
            );
            AppConfig::default()
        }
        Err(error) => {
            log::warn!("config {} is invalid JSON: {error}", path.display());
            AppConfig::default()
        }
    }
}

pub fn save_to(path: &Path, config: &AppConfig) -> Result<()> {
    let parent = path
        .parent()
        .with_context(|| format!("config path has no parent: {}", path.display()))?;
    fs::create_dir_all(parent)
        .with_context(|| format!("create config directory for {}", path.display()))?;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .context("config file name is not valid UTF-8")?;
    let temporary = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
    let mut stored = config.clone();
    stored.secret_warnings.clear();
    encrypt_secret_fields(&mut stored)?;
    let bytes = serde_json::to_vec_pretty(&stored).context("serialize config")?;

    let result = (|| {
        let mut file = fs::File::create(&temporary)
            .with_context(|| format!("create temporary config {}", temporary.display()))?;
        file.write_all(&bytes)
            .with_context(|| format!("write temporary config {}", temporary.display()))?;
        file.sync_all()
            .with_context(|| format!("flush temporary config {}", temporary.display()))?;

        // On Windows, rename replaces an existing file; keep the old config
        // intact if the replacement fails instead of deleting it first.
        fs::rename(&temporary, path)
            .with_context(|| format!("move temporary config into {}", path.display()))
    })();

    if result.is_ok() {
        log::info!("saved config {}", path.display());
    } else {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn decrypt_secret_fields(config: &mut AppConfig) -> Vec<String> {
    let mut warnings = Vec::new();
    decrypt_secret_field(
        &mut config.translation.api_key,
        "translation_api_key",
        "翻译 API Key",
        &mut warnings,
    );
    decrypt_secret_field(
        &mut config.metadata.tmdb_api_key,
        "tmdb_api_key",
        "TMDB API Key",
        &mut warnings,
    );
    warnings
}

fn decrypt_secret_field(
    value: &mut String,
    account: &str,
    label: &str,
    warnings: &mut Vec<String>,
) {
    if value.is_empty() {
        return;
    }
    let was_encrypted = secrets::is_encrypted(value);
    match secrets::decrypt(value, account) {
        Ok(plaintext) => {
            if !was_encrypted {
                warnings.push(format!("{label} 当前以明文保存；下次保存设置时会自动加密"));
            }
            *value = plaintext;
        }
        Err(error) => {
            *value = String::new();
            warnings.push(format!("{label} 无法解密（{error}），请重新填写"));
        }
    }
}

fn encrypt_secret_fields(config: &mut AppConfig) -> Result<()> {
    encrypt_secret_field(
        &mut config.translation.api_key,
        "translation_api_key",
        "翻译 API Key",
    )?;
    encrypt_secret_field(
        &mut config.metadata.tmdb_api_key,
        "tmdb_api_key",
        "TMDB API Key",
    )?;
    Ok(())
}

fn encrypt_secret_field(value: &mut String, account: &str, label: &str) -> Result<()> {
    if value.is_empty() || secrets::is_encrypted(value) {
        return Ok(());
    }
    *value = secrets::encrypt(value, account).with_context(|| format!("加密{label}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn loads_mkvtoolnix_directory_from_versioned_json() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("config.json");
        fs::write(&path, r#"{"version":1,"mkvtoolnix_dir":"C:/Tools/MKV"}"#)
            .expect("config fixture");

        let config = load_from(&path);

        assert_eq!(config.version, 1);
        assert_eq!(
            config.mkvtoolnix_dir.as_deref(),
            Some(std::path::Path::new("C:/Tools/MKV"))
        );
        // Older configs do not contain the translation or metadata sections.
        assert_eq!(config.translation, TranslationConfig::default());
        assert_eq!(config.metadata, MetadataConfig::default());
    }

    #[test]
    fn saves_and_loads_same_portable_config() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("config.json");
        let config = AppConfig {
            mkvtoolnix_dir: Some(std::path::PathBuf::from(r"C:\Tools\MKV")),
            translation: TranslationConfig {
                enabled: true,
                model: "deepseek-chat".to_owned(),
                review: true,
                ..TranslationConfig::default()
            },
            metadata: MetadataConfig {
                tmdb_api_key: "tmdb-key".to_owned(),
                ..MetadataConfig::default()
            },
            ..AppConfig::default()
        };

        save_to(&path, &config).expect("save config");

        assert_eq!(load_from(&path), config);
    }

    #[test]
    fn overwrites_existing_config_without_leaving_temporary_files() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("config.json");
        let first = AppConfig::default();
        let second = AppConfig {
            mkvtoolnix_dir: Some(std::path::PathBuf::from(r"C:\Tools\Two")),
            ..AppConfig::default()
        };

        save_to(&path, &first).expect("save first config");
        save_to(&path, &second).expect("save second config");

        assert_eq!(load_from(&path), second);
        assert_eq!(
            fs::read_dir(directory.path())
                .expect("read directory")
                .count(),
            1
        );
    }

    #[test]
    fn corrupt_config_falls_back_to_defaults() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("config.json");
        fs::write(&path, "{not valid json").expect("invalid config fixture");

        assert_eq!(load_from(&path), AppConfig::default());
    }

    #[test]
    fn save_reports_target_when_parent_is_not_a_directory() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let parent_file = directory.path().join("not-a-directory");
        fs::write(&parent_file, b"file").expect("parent fixture");
        let target = parent_file.join("config.json");

        let error = save_to(&target, &AppConfig::default()).expect_err("save must fail");

        assert!(error.to_string().contains("config.json"));
    }

    #[test]
    fn translation_debug_redacts_api_key() {
        let config = TranslationConfig {
            api_key: "secret-value".to_owned(),
            ..TranslationConfig::default()
        };

        let debug = format!("{config:?}");

        assert!(debug.contains("***"));
        assert!(!debug.contains("secret-value"));
    }

    #[test]
    fn keys_are_encrypted_on_disk_and_decrypted_in_memory() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("config.json");
        let mut config = AppConfig::default();
        config.translation.api_key = "sk-secret".to_owned();
        config.metadata.tmdb_api_key = "tmdb-secret".to_owned();

        save_to(&path, &config).expect("save config");

        let raw = fs::read_to_string(&path).expect("read raw config");
        assert!(!raw.contains("sk-secret"));
        assert!(!raw.contains("tmdb-secret"));
        assert!(!raw.contains("secret_warnings"));
        assert!(
            raw.contains(secrets::DPAPI_PREFIX)
                || raw.contains(secrets::KEYRING_PREFIX)
                || raw.contains(secrets::DEV_PREFIX),
            "raw config should contain an encrypted payload"
        );

        let loaded = load_from(&path);
        assert_eq!(loaded.translation.api_key, "sk-secret");
        assert_eq!(loaded.metadata.tmdb_api_key, "tmdb-secret");
        assert!(loaded.secret_warnings.is_empty());
    }

    #[test]
    fn legacy_plaintext_keys_load_with_warning_and_migrate_on_save() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("config.json");
        fs::write(
            &path,
            r#"{"version":1,"translation":{"api_key":"sk-legacy"},"metadata":{"tmdb_api_key":"tmdb-legacy"}}"#,
        )
        .expect("legacy config");

        let loaded = load_from(&path);
        assert_eq!(loaded.translation.api_key, "sk-legacy");
        assert_eq!(loaded.metadata.tmdb_api_key, "tmdb-legacy");
        assert_eq!(loaded.secret_warnings.len(), 2);

        save_to(&path, &loaded).expect("migrate config");
        let raw = fs::read_to_string(&path).expect("read migrated config");
        assert!(!raw.contains("sk-legacy"));
        assert!(!raw.contains("tmdb-legacy"));

        let migrated = load_from(&path);
        assert_eq!(migrated.translation.api_key, "sk-legacy");
        assert_eq!(migrated.metadata.tmdb_api_key, "tmdb-legacy");
        assert!(migrated.secret_warnings.is_empty());
    }

    #[cfg(not(windows))]
    #[test]
    fn unreadable_dpapi_key_is_cleared_with_warning() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("config.json");
        fs::write(
            &path,
            r#"{"version":1,"translation":{"api_key":"dpapi:v1:00"}}"#,
        )
        .expect("unreadable config");

        let loaded = load_from(&path);

        assert!(loaded.translation.api_key.is_empty());
        assert!(
            loaded
                .secret_warnings
                .iter()
                .any(|warning| warning.contains("无法解密"))
        );
    }

    #[test]
    fn metadata_debug_redacts_api_key_and_resolves_env_name() {
        let config = MetadataConfig {
            tmdb_api_key: "tmdb-secret".to_owned(),
            tmdb_api_key_env: "TMDB_API_KEY".to_owned(),
        };
        let debug = format!("{config:?}");
        assert!(debug.contains("***"));
        assert!(!debug.contains("tmdb-secret"));

        let config = MetadataConfig {
            tmdb_api_key: String::new(),
            tmdb_api_key_env: String::new(),
        };
        assert!(!config.has_api_key());
    }

    #[test]
    fn validates_connection_fields() {
        let config = TranslationConfig {
            base_url: "ftp://example.com".to_owned(),
            ..TranslationConfig::default()
        };
        assert!(config.validate_connection_fields().is_err());

        let config = TranslationConfig {
            base_url: "https://example.com/v1".to_owned(),
            api_key_env: "9INVALID".to_owned(),
            ..TranslationConfig::default()
        };
        assert!(config.validate_connection_fields().is_err());

        let config = TranslationConfig {
            base_url: "https://example.com/v1".to_owned(),
            api_key_env: "DEEPSEEK_API_KEY".to_owned(),
            batch_cues: 0,
            ..TranslationConfig::default()
        };
        assert!(config.validate_connection_fields().is_err());

        let config = TranslationConfig {
            base_url: "https://example.com/v1".to_owned(),
            concurrency: 0,
            ..TranslationConfig::default()
        };
        assert!(config.validate_connection_fields().is_err());

        let config = TranslationConfig {
            base_url: "https://example.com/v1".to_owned(),
            batch_chars: 0,
            ..TranslationConfig::default()
        };
        assert!(config.validate_connection_fields().is_err());

        let config = TranslationConfig {
            base_url: "https://example.com/v1".to_owned(),
            max_output_tokens: MAX_OUTPUT_TOKENS,
            ..TranslationConfig::default()
        };
        assert!(config.validate_connection_fields().is_ok());

        let config = TranslationConfig {
            base_url: "https://example.com/v1".to_owned(),
            max_output_tokens: MAX_OUTPUT_TOKENS + 1,
            ..TranslationConfig::default()
        };
        assert!(config.validate_connection_fields().is_err());

        let config = TranslationConfig {
            base_url: "https://example.com/v1".to_owned(),
            file_concurrency: 0,
            ..TranslationConfig::default()
        };
        assert!(config.validate_connection_fields().is_err());
    }

    #[test]
    fn presets_replace_connection_fields() {
        let mut config = TranslationConfig::default();

        config.apply_provider_preset("ollama");

        assert_eq!(config.provider, "ollama");
        assert_eq!(config.base_url, "http://localhost:11434/v1");
        assert!(config.api_key_env.is_empty());
        assert!(config.is_local_provider());
    }

    #[test]
    fn switching_provider_clears_the_previous_api_key() {
        let mut config = TranslationConfig {
            api_key: "deepseek-key".to_owned(),
            ..TranslationConfig::default()
        };

        config.apply_provider_preset("openai");

        assert_eq!(config.provider, "openai");
        assert!(config.api_key.is_empty());
    }
}
