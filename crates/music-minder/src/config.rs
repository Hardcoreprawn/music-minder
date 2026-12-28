//! Configuration system using TOML files.
//!
//! Config is stored in the OS-standard config directory:
//! - Windows: %APPDATA%\music-minder\config.toml
//! - macOS: ~/Library/Application Support/music-minder/config.toml
//! - Linux: ~/.config/music-minder/config.toml
//!
//! The config file is human-readable and editable. Settings are
//! loaded at startup and saved when changed through the UI.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Application configuration
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// API credentials (keep separate for potential future encryption)
    pub credentials: Credentials,

    /// Appearance settings
    pub appearance: AppearanceConfig,

    /// Audio settings
    pub audio: AudioConfig,

    /// Library settings
    pub library: LibraryConfig,

    /// Public OneDrive application configuration; never contains tokens.
    pub onedrive: OneDriveSettings,
}

/// Personal-account public client configuration.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct OneDriveSettings {
    /// Publisher-provided Microsoft public application ID, not a user's account ID.
    pub client_id: String,
    /// Explicitly opt out of protected persistent credentials.
    pub session_only: bool,
}

/// API credentials
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Credentials {
    /// AcoustID API key for fingerprint lookups
    pub acoustid_api_key: Option<String>,
}

/// Appearance/theme settings
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppearanceConfig {
    /// Theme name (only "dark" supported currently)
    pub theme: String,

    /// Whether the sidebar is collapsed
    pub sidebar_collapsed: bool,
}

impl Default for AppearanceConfig {
    fn default() -> Self {
        Self {
            theme: "dark".to_string(),
            sidebar_collapsed: false,
        }
    }
}

/// Audio playback settings
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    /// Requested software output policy, applied only on deliberate source reload.
    pub output: crate::playback::OutputPreference,
    /// Selected output device name (empty = system default)
    pub output_device: String,

    /// Visualization mode: "spectrum", "waveform", "vu_meter", "off"
    pub visualization_mode: String,

    /// Last volume level (0.0 - 1.0)
    pub volume: f32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            output: Default::default(),
            output_device: String::new(),
            visualization_mode: "spectrum".to_string(),
            volume: 1.0,
        }
    }
}

/// Library management settings
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct LibraryConfig {
    /// Library scan paths
    pub paths: Vec<PathBuf>,

    /// Last scanned path (for quick rescan)
    pub last_scan_path: Option<PathBuf>,

    /// Whether to watch for file changes
    pub watch_for_changes: bool,

    /// Auto-queue tracks from same album when starting playback
    pub auto_queue: bool,
}

impl Default for LibraryConfig {
    fn default() -> Self {
        Self {
            paths: Vec::new(),
            last_scan_path: None,
            watch_for_changes: true,
            auto_queue: true,
        }
    }
}

// ============================================================================
// Config File Operations
// ============================================================================

/// Database URL shared by the GUI and commands without an explicit `--db`.
///
/// Preserve the historical working-directory default. An absolute
/// `MUSIC_MINDER_DB` path opts into a shared location without moving old databases.
pub fn database_url() -> String {
    database_url_for_path(std::env::var_os("MUSIC_MINDER_DB").as_deref())
}

fn database_url_for_path(path: Option<&std::ffi::OsStr>) -> String {
    let path = path
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("music_minder.db"));
    format!("sqlite:{}", path.display())
}

/// Get the config directory path
pub fn config_dir() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("music-minder"))
}

/// Get the full path to the config file
pub fn config_path() -> Option<PathBuf> {
    config_dir().map(|d| d.join("config.toml"))
}

/// Load configuration from disk
///
/// Returns default config if file doesn't exist or can't be parsed.
/// Logs warnings but doesn't fail - we always return a usable config.
pub fn load() -> Config {
    let Some(path) = config_path() else {
        tracing::warn!("Could not determine config directory, using defaults");
        return Config::default();
    };

    if !path.exists() {
        tracing::info!("No config file found at {:?}, using defaults", path);
        return Config::default();
    }

    match std::fs::read_to_string(&path) {
        Ok(contents) => match toml::from_str(&contents) {
            Ok(config) => {
                tracing::info!("Loaded config from {:?}", path);
                config
            }
            Err(e) => {
                tracing::error!("Failed to parse config file {:?}: {}", path, e);
                tracing::warn!("Using default configuration");
                Config::default()
            }
        },
        Err(e) => {
            tracing::error!("Failed to read config file {:?}: {}", path, e);
            Config::default()
        }
    }
}

/// Save configuration to disk
///
/// Creates the config directory if it doesn't exist.
/// Incremental setting changes should use [`update`] instead of saving an old snapshot.
pub fn save(config: &Config) -> Result<(), ConfigError> {
    let path = config_path().ok_or(ConfigError::NoConfigDir)?;
    let _lock = lock_config(&path)?;
    save_at_path(&path, config)
}

/// Serialize a complete read-modify-write across application threads and processes.
///
/// Missing files start with defaults; unreadable or malformed files are not overwritten.
/// The change closure must not call configuration save/update APIs.
pub fn update(change: impl FnOnce(&mut Config)) -> Result<(), ConfigError> {
    let path = config_path().ok_or(ConfigError::NoConfigDir)?;
    update_at_path(&path, change)
}

/// Update settings on a worker without blocking the GUI.
pub async fn update_async(
    change: impl FnOnce(&mut Config) + Send + 'static,
) -> Result<(), ConfigError> {
    tokio::task::spawn_blocking(move || update(change))
        .await
        .map_err(|error| ConfigError::TaskJoin(error.to_string()))?
}

fn lock_config(path: &Path) -> Result<std::fs::File, ConfigError> {
    let dir = path.parent().ok_or(ConfigError::NoConfigDir)?;
    std::fs::create_dir_all(dir).map_err(|error| ConfigError::CreateDir(dir.to_owned(), error))?;
    let lock_path = path.with_extension("toml.lock");
    let lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .map_err(|error| ConfigError::Lock(lock_path.clone(), error))?;
    fs2::FileExt::lock_exclusive(&lock).map_err(|error| ConfigError::Lock(lock_path, error))?;
    Ok(lock)
}

fn update_at_path(path: &Path, change: impl FnOnce(&mut Config)) -> Result<(), ConfigError> {
    let _lock = lock_config(path)?;
    let mut config = match std::fs::read_to_string(path) {
        Ok(contents) => toml::from_str(&contents)
            .map_err(|error| ConfigError::Parse(path.to_owned(), Box::new(error)))?,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Config::default(),
        Err(error) => return Err(ConfigError::Read(path.to_owned(), error)),
    };
    change(&mut config);
    save_at_path(path, &config)
}

fn save_at_path(path: &Path, config: &Config) -> Result<(), ConfigError> {
    let contents = toml::to_string_pretty(config).map_err(ConfigError::Serialize)?;

    let temp_path = path.with_extension("toml.tmp");
    std::fs::write(&temp_path, &contents).map_err(|e| ConfigError::Write(temp_path.clone(), e))?;
    std::fs::rename(&temp_path, path)
        .map_err(|e| ConfigError::Rename(temp_path, path.to_owned(), e))?;

    tracing::info!("Saved config to {:?}", path);
    Ok(())
}

/// Save configuration asynchronously (for use in Iced tasks)
pub async fn save_async(config: Config) -> Result<(), ConfigError> {
    // Config save is quick, but we move to blocking thread to not block UI
    tokio::task::spawn_blocking(move || save(&config))
        .await
        .map_err(|e| ConfigError::TaskJoin(e.to_string()))?
}

// ============================================================================
// Error Types
// ============================================================================

/// Configuration errors
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("Could not determine config directory")]
    NoConfigDir,

    #[error("Failed to create config directory {0}: {1}")]
    CreateDir(PathBuf, std::io::Error),

    #[error("Failed to lock config file {0}: {1}")]
    Lock(PathBuf, std::io::Error),

    #[error("Failed to read config file {0}: {1}")]
    Read(PathBuf, std::io::Error),

    #[error("Failed to parse config file {0}; fix the file before saving settings")]
    Parse(PathBuf, #[source] Box<toml::de::Error>),

    #[error("Failed to serialize config: {0}")]
    Serialize(toml::ser::Error),

    #[error("Failed to write config to {0}: {1}")]
    Write(PathBuf, std::io::Error),

    #[error("Failed to rename temp file {0} to {1}: {2}")]
    Rename(PathBuf, PathBuf, std::io::Error),

    #[error("Task join error: {0}")]
    TaskJoin(String),
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_setting_updates_serialize_reload_and_preserve_each_other() {
        use std::sync::mpsc;
        use std::time::Duration;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        update_at_path(&path, |config| config.audio.volume = 0.75).unwrap();
        let first_path = path.clone();
        let (entered, first_entered) = mpsc::channel();
        let (release, first_release) = mpsc::channel();
        let first = std::thread::spawn(move || {
            update_at_path(&first_path, |config| {
                config.audio.output = crate::playback::OutputPreference::PreserveInteger;
                entered.send(()).unwrap();
                first_release.recv_timeout(Duration::from_secs(5)).unwrap();
            })
        });
        first_entered.recv_timeout(Duration::from_secs(5)).unwrap();
        let second_path = path.clone();
        let (attempted, second_attempted) = mpsc::channel();
        let (entered, second_entered) = mpsc::channel();
        let second = std::thread::spawn(move || {
            attempted.send(()).unwrap();
            update_at_path(&second_path, |config| {
                entered.send(()).unwrap();
                assert_eq!(
                    config.audio.output,
                    crate::playback::OutputPreference::PreserveInteger
                );
                config.onedrive.client_id = "publisher-client".into();
                config.onedrive.session_only = true;
            })
        });
        second_attempted
            .recv_timeout(Duration::from_secs(5))
            .unwrap();
        assert!(matches!(
            second_entered.recv_timeout(Duration::from_millis(50)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        release.send(()).unwrap();
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();
        let saved: Config = toml::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved.audio.volume, 0.75);
        assert_eq!(
            saved.audio.output,
            crate::playback::OutputPreference::PreserveInteger
        );
        assert_eq!(saved.onedrive.client_id, "publisher-client");
        assert!(saved.onedrive.session_only);
        assert!(!path.with_extension("toml.tmp").exists());
    }

    #[test]
    fn malformed_config_is_not_replaced_by_an_incremental_update() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        let contents = "[audio\n";
        std::fs::write(&path, contents).unwrap();
        let mut changed = false;
        let result = update_at_path(&path, |_| changed = true);
        assert!(matches!(result, Err(ConfigError::Parse(_, _))));
        assert!(!changed);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), contents);
    }

    #[test]
    fn database_location_preserves_legacy_default_and_accepts_shared_override() {
        assert_eq!(database_url_for_path(None), "sqlite:music_minder.db");
        let path = std::env::current_dir().unwrap().join("existing-library.db");
        assert_eq!(
            database_url_for_path(Some(path.as_os_str())),
            format!("sqlite:{}", path.display())
        );
    }

    #[test]
    fn test_default_config_serializes() {
        let config = Config::default();
        let toml = toml::to_string_pretty(&config).unwrap();
        assert!(toml.contains("[credentials]"));
        assert!(toml.contains("[appearance]"));
        assert!(toml.contains("[audio]"));
        assert!(toml.contains("[library]"));
        assert!(toml.contains("[onedrive]"));
    }

    #[test]
    fn test_config_roundtrip() {
        let mut config = Config::default();
        config.credentials.acoustid_api_key = Some("test-key-123".to_string());
        config.audio.volume = 0.75;
        config.audio.output = crate::playback::OutputPreference::PreserveInteger;
        config.library.paths.push(PathBuf::from("/music"));
        config.onedrive.client_id = "public-client-id".into();
        config.onedrive.session_only = true;

        let toml = toml::to_string_pretty(&config).unwrap();
        let parsed: Config = toml::from_str(&toml).unwrap();

        assert_eq!(
            parsed.credentials.acoustid_api_key,
            Some("test-key-123".to_string())
        );
        assert_eq!(parsed.audio.volume, 0.75);
        assert_eq!(
            parsed.audio.output,
            crate::playback::OutputPreference::PreserveInteger
        );
        assert_eq!(parsed.library.paths, vec![PathBuf::from("/music")]);
        assert_eq!(parsed.onedrive.client_id, "public-client-id");
        assert!(parsed.onedrive.session_only);
    }

    #[test]
    fn test_partial_config_uses_defaults() {
        // Config with only some fields
        let toml = r#"
[credentials]
acoustid_api_key = "my-key"
"#;
        let config: Config = toml::from_str(toml).unwrap();

        // Specified field is set
        assert_eq!(
            config.credentials.acoustid_api_key,
            Some("my-key".to_string())
        );

        // Other fields use defaults
        assert_eq!(config.appearance.theme, "dark");
        assert_eq!(config.audio.volume, 1.0);
        assert_eq!(
            config.audio.output,
            crate::playback::OutputPreference::DeviceDefault
        );
        assert!(config.library.paths.is_empty());
        assert!(config.onedrive.client_id.is_empty());
        assert!(!config.onedrive.session_only);
    }
}
