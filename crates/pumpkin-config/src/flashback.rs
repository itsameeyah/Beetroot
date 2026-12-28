//! Hot-reloadable Flashback server-side replay recording configuration (`flashback.yml`).
//!
//! Provides a lightweight, zero-dependency YAML parser/serializer and a global
//! thread-safe store backed by [`OnceLock`] and [`RwLock`] returning
//! [`Arc<FlashbackConfig>`].

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use crate::beetroot::{
    normalize_key, parse_bool, parse_int, strip_yaml_comment, unquote, write_yaml_quoted,
};

/// File name of the Flashback configuration file inside the server directory.
pub const CONFIG_FILE_NAME: &str = "flashback.yml";

static GLOBAL_CONFIG: OnceLock<RwLock<Arc<FlashbackConfig>>> = OnceLock::new();
static CONFIG_PATH: OnceLock<RwLock<PathBuf>> = OnceLock::new();

fn global_config_lock() -> &'static RwLock<Arc<FlashbackConfig>> {
    GLOBAL_CONFIG.get_or_init(|| RwLock::new(Arc::new(FlashbackConfig::default())))
}

fn config_path_lock() -> &'static RwLock<PathBuf> {
    CONFIG_PATH.get_or_init(|| RwLock::new(PathBuf::from(CONFIG_FILE_NAME)))
}

fn store_config(config: Arc<FlashbackConfig>) {
    let lock = global_config_lock();
    match lock.write() {
        Ok(mut guard) => *guard = config,
        Err(poisoned) => *poisoned.into_inner() = config,
    }
}

fn store_path(path: PathBuf) {
    let lock = config_path_lock();
    match lock.write() {
        Ok(mut guard) => *guard = path,
        Err(poisoned) => *poisoned.into_inner() = path,
    }
}

/// Configuration for Beetroot's built-in Flashback replay recorder (`flashback.yml`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FlashbackConfig {
    /// Whether the built-in Flashback replay recorder is enabled.
    pub enabled: bool,
    /// Whether replay recording starts automatically when the server boots.
    pub auto_start: bool,
    /// Directory where replay recordings are written.
    pub output_directory: String,
    /// Length of each replay chunk segment in seconds (minimum `10`).
    pub chunk_length_seconds: u32,
    /// Compression level for replay chunks (`0`..=`9`).
    pub compression_level: u8,
    /// Maximum number of queued replay events buffered before dropping (minimum `1024`).
    pub max_queue_events: usize,
    /// Maximum total disk usage for replays in GiB (`0` = unlimited).
    pub max_disk_gb: u64,
    /// Whether chat messages are recorded into replays.
    pub record_chat: bool,
    /// Whether sound events are recorded into replays.
    pub record_sounds: bool,
    /// Whether particle effects are recorded into replays.
    pub record_particles: bool,
    /// Whether mob entities and updates are recorded into replays.
    pub record_mobs: bool,
    /// Whether built-in Simple Voice Chat audio is decoded and recorded into replays.
    pub record_voice_chat: bool,
}

impl Default for FlashbackConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            auto_start: false,
            output_directory: "replays".to_string(),
            chunk_length_seconds: 300,
            compression_level: 1,
            max_queue_events: 65_536,
            max_disk_gb: 0,
            record_chat: true,
            record_sounds: true,
            record_particles: true,
            record_mobs: true,
            record_voice_chat: true,
        }
    }
}

impl FlashbackConfig {
    /// Serializes this configuration into a cleanly commented YAML document
    /// suitable for writing to `flashback.yml`.
    #[must_use]
    pub fn to_yaml(&self) -> String {
        let mut out = String::with_capacity(768);
        out.push_str("# Beetroot Flashback Server-Side Replay Configuration\n");
        out.push_str("# Reload at runtime with: /beetroot reload\n\n");

        out.push_str("# Enable or disable the built-in replay recorder.\n");
        let _ = writeln!(out, "enabled: {}", self.enabled);
        out.push_str("# Automatically start recording when the server starts.\n");
        let _ = writeln!(out, "auto-start: {}", self.auto_start);
        out.push_str("# Directory where replay files are stored.\n");
        write_yaml_quoted(&mut out, "", "output-directory", &self.output_directory);
        out.push_str("# Duration of each replay chunk file in seconds (minimum 10).\n");
        let _ = writeln!(out, "chunk-length-seconds: {}", self.chunk_length_seconds);
        out.push_str("# Compression level for recorded chunks (0-9).\n");
        let _ = writeln!(out, "compression-level: {}", self.compression_level);
        out.push_str("# Bounded async event queue capacity (minimum 1024).\n");
        let _ = writeln!(out, "max-queue-events: {}", self.max_queue_events);
        out.push_str("# Maximum disk space used by replays in GiB (0 = unlimited).\n");
        let _ = writeln!(out, "max-disk-gb: {}", self.max_disk_gb);
        out.push_str("# Event filtering options.\n");
        let _ = writeln!(out, "record-chat: {}", self.record_chat);
        let _ = writeln!(out, "record-sounds: {}", self.record_sounds);
        let _ = writeln!(out, "record-particles: {}", self.record_particles);
        let _ = writeln!(out, "record-mobs: {}", self.record_mobs);
        let _ = writeln!(out, "record-voice-chat: {}", self.record_voice_chat);

        out
    }

    /// Parses a `flashback.yml` document on top of [`FlashbackConfig::default`].
    ///
    /// Unknown sections and keys are ignored for forward compatibility. Invalid
    /// syntax, value types, or out-of-range settings return a descriptive error.
    pub fn from_yaml(input: &str) -> Result<Self, String> {
        let mut cfg = Self::default();
        let mut sections: Vec<(usize, String)> = Vec::new();

        for (idx, raw_line) in input.lines().enumerate() {
            let line_no = idx + 1;
            let line = strip_yaml_comment(raw_line);
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let leading = &line[..line.len() - line.trim_start().len()];
            if leading.contains('\t') {
                return Err(format!(
                    "line {line_no}: tabs are not allowed for indentation"
                ));
            }
            let indent = leading.len();

            while sections
                .last()
                .is_some_and(|(sec_indent, _)| *sec_indent >= indent)
            {
                sections.pop();
            }

            let Some((raw_key, raw_val)) = trimmed.split_once(':') else {
                return Err(format!("line {line_no}: expected `key: value`"));
            };
            let key = normalize_key(unquote(raw_key.trim()));
            if key.is_empty() {
                return Err(format!("line {line_no}: empty key"));
            }

            let val_trimmed = raw_val.trim();
            if val_trimmed.is_empty() {
                sections.push((indent, key));
                continue;
            }

            if !sections.is_empty() {
                continue;
            }

            let value = unquote(val_trimmed);
            apply_setting(&mut cfg, &key, value, line_no)?;
        }

        Ok(cfg)
    }
}

fn apply_setting(
    cfg: &mut FlashbackConfig,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    match key {
        "enabled" => cfg.enabled = parse_bool(value, key, line_no)?,
        "auto-start" => cfg.auto_start = parse_bool(value, key, line_no)?,
        "output-directory" => cfg.output_directory = value.to_string(),
        "chunk-length-seconds" => {
            let parsed: u32 = parse_int(value, key, line_no)?;
            if parsed < 10 {
                return Err(format!(
                    "line {line_no}: `chunk-length-seconds` must be at least 10 (got {parsed})"
                ));
            }
            cfg.chunk_length_seconds = parsed;
        }
        "compression-level" => {
            let parsed: u8 = parse_int(value, key, line_no)?;
            if parsed > 9 {
                return Err(format!(
                    "line {line_no}: `compression-level` must be between 0 and 9 (got {parsed})"
                ));
            }
            cfg.compression_level = parsed;
        }
        "max-queue-events" => {
            let parsed: usize = parse_int(value, key, line_no)?;
            if parsed < 1024 {
                return Err(format!(
                    "line {line_no}: `max-queue-events` must be at least 1024 (got {parsed})"
                ));
            }
            cfg.max_queue_events = parsed;
        }
        "max-disk-gb" => cfg.max_disk_gb = parse_int(value, key, line_no)?,
        "record-chat" => cfg.record_chat = parse_bool(value, key, line_no)?,
        "record-sounds" => cfg.record_sounds = parse_bool(value, key, line_no)?,
        "record-particles" => cfg.record_particles = parse_bool(value, key, line_no)?,
        "record-mobs" => cfg.record_mobs = parse_bool(value, key, line_no)?,
        "record-voice-chat" => cfg.record_voice_chat = parse_bool(value, key, line_no)?,
        _ => {}
    }
    Ok(())
}

/// Returns the currently loaded [`FlashbackConfig`] snapshot.
///
/// If neither [`init_from_dir`] nor [`reload`] has been called yet, returns the
/// default configuration.
#[must_use]
pub fn get() -> Arc<FlashbackConfig> {
    let lock = global_config_lock();
    match lock.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Returns the active path to `flashback.yml`.
#[must_use]
pub fn config_path() -> PathBuf {
    let lock = config_path_lock();
    match lock.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Initializes the global configuration path to `dir.join("flashback.yml")`,
/// writes a commented default file if missing, parses it, and installs it into
/// the global store.
pub fn init_from_dir(dir: &Path) -> Result<Arc<FlashbackConfig>, String> {
    let path = dir.join(CONFIG_FILE_NAME);
    store_path(path.clone());
    let loaded = load_or_create_at(&path)?;
    let arc = Arc::new(loaded);
    store_config(arc.clone());
    Ok(arc)
}

/// Reloads `flashback.yml` from the stored configuration path (or
/// `./flashback.yml` if not initialized), creating a default file if missing,
/// and atomically updates the global store.
pub fn reload() -> Result<Arc<FlashbackConfig>, String> {
    let path = config_path();
    let loaded = load_or_create_at(&path)?;
    let arc = Arc::new(loaded);
    store_config(arc.clone());
    Ok(arc)
}

fn load_or_create_at(path: &Path) -> Result<FlashbackConfig, String> {
    if !path.exists() {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && !parent.exists()
        {
            fs::create_dir_all(parent).map_err(|err| {
                format!(
                    "failed to create config directory {}: {err}",
                    parent.display()
                )
            })?;
        }
        let default_yaml = FlashbackConfig::default().to_yaml();
        fs::write(path, default_yaml).map_err(|err| {
            format!(
                "failed to write default config to {}: {err}",
                path.display()
            )
        })?;
    }

    let content = fs::read_to_string(path)
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    FlashbackConfig::from_yaml(&content)
}

#[cfg(test)]
mod tests {
    use super::{CONFIG_FILE_NAME, FlashbackConfig, load_or_create_at};

    #[test]
    fn default_yaml_round_trips() {
        let default = FlashbackConfig::default();
        let yaml = default.to_yaml();
        let parsed = FlashbackConfig::from_yaml(&yaml).unwrap();
        assert_eq!(parsed, default);
    }

    #[test]
    fn partial_override_and_unknown_keys() {
        let yaml = r#"
enabled: false
auto_start: true
output-directory: "world-replays" # inline comment
chunk-length-seconds: 120
compression-level: 6
max_queue_events: 131072
max-disk-gb: 50
record-chat: false
record-sounds: false
record-particles: false
record-mobs: false
future-flag: true
unknown-section:
  nested: 42
"#;
        let cfg = FlashbackConfig::from_yaml(yaml).unwrap();
        assert!(!cfg.enabled);
        assert!(cfg.auto_start);
        assert_eq!(cfg.output_directory, "world-replays");
        assert_eq!(cfg.chunk_length_seconds, 120);
        assert_eq!(cfg.compression_level, 6);
        assert_eq!(cfg.max_queue_events, 131_072);
        assert_eq!(cfg.max_disk_gb, 50);
        assert!(!cfg.record_chat);
        assert!(!cfg.record_sounds);
        assert!(!cfg.record_particles);
        assert!(!cfg.record_mobs);
    }

    #[test]
    fn validation_errors_are_reported() {
        let err = FlashbackConfig::from_yaml("chunk-length-seconds: 5\n").unwrap_err();
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("chunk-length-seconds"), "{err}");

        let err = FlashbackConfig::from_yaml("compression-level: 10\n").unwrap_err();
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("compression-level"), "{err}");

        let err = FlashbackConfig::from_yaml("max-queue-events: 512\n").unwrap_err();
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("max-queue-events"), "{err}");
    }

    #[test]
    fn load_or_create_writes_default_and_reloads_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(CONFIG_FILE_NAME);
        assert!(!path.exists());

        let initial = load_or_create_at(&path).unwrap();
        assert!(path.exists());
        assert_eq!(initial, FlashbackConfig::default());

        let custom = FlashbackConfig {
            auto_start: true,
            output_directory: "recordings/season1".to_string(),
            chunk_length_seconds: 600,
            compression_level: 3,
            ..FlashbackConfig::default()
        };
        std::fs::write(&path, custom.to_yaml()).unwrap();

        let reloaded = load_or_create_at(&path).unwrap();
        assert_eq!(reloaded, custom);
    }
}
