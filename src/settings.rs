use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

const CONFIG_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub version: u32,
    pub mkvtoolnix_dir: Option<PathBuf>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CONFIG_VERSION,
            mkvtoolnix_dir: None,
        }
    }
}

pub fn config_path() -> Result<PathBuf> {
    let executable = std::env::current_exe().context("locate current executable")?;
    let directory = executable
        .parent()
        .context("current executable has no parent directory")?;
    Ok(directory.join("config.json"))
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
        Ok(config) if config.version == CONFIG_VERSION => {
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
    let bytes = serde_json::to_vec_pretty(config).context("serialize config")?;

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
    }

    #[test]
    fn saves_and_loads_same_portable_config() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("config.json");
        let config = AppConfig {
            version: 1,
            mkvtoolnix_dir: Some(std::path::PathBuf::from(r"C:\Tools\MKV")),
        };

        save_to(&path, &config).expect("save config");

        assert_eq!(load_from(&path), config);
    }

    #[test]
    fn overwrites_existing_config_without_leaving_temporary_files() {
        let directory = tempfile::tempdir().expect("temporary directory");
        let path = directory.path().join("config.json");
        let first = AppConfig {
            version: 1,
            mkvtoolnix_dir: Some(std::path::PathBuf::from(r"C:\Tools\One")),
        };
        let second = AppConfig {
            version: 1,
            mkvtoolnix_dir: Some(std::path::PathBuf::from(r"C:\Tools\Two")),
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
}
