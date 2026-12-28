//! Hot-reloadable built-in Simple Voice Chat configuration (`voicechat.yml`).
//!
//! Provides a lightweight, zero-dependency YAML parser/serializer and a global
//! thread-safe store backed by [`OnceLock`] and [`RwLock`] returning
//! [`Arc<VoiceChatConfig>`].

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

use crate::beetroot::{
    normalize_key, parse_bool, parse_float, parse_int, strip_yaml_comment, unquote,
    write_yaml_quoted,
};

/// File name of the Simple Voice Chat configuration file inside the server directory.
pub const CONFIG_FILE_NAME: &str = "voicechat.yml";

static GLOBAL_CONFIG: OnceLock<RwLock<Arc<VoiceChatConfig>>> = OnceLock::new();
static CONFIG_PATH: OnceLock<RwLock<PathBuf>> = OnceLock::new();

fn global_config_lock() -> &'static RwLock<Arc<VoiceChatConfig>> {
    GLOBAL_CONFIG.get_or_init(|| RwLock::new(Arc::new(VoiceChatConfig::default())))
}

fn config_path_lock() -> &'static RwLock<PathBuf> {
    CONFIG_PATH.get_or_init(|| RwLock::new(PathBuf::from(CONFIG_FILE_NAME)))
}

fn store_config(config: Arc<VoiceChatConfig>) {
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

/// Built-in Simple Voice Chat server configuration (`voicechat.yml`).
#[derive(Debug, Clone, PartialEq)]
pub struct VoiceChatConfig {
    /// Whether the built-in Simple Voice Chat server is enabled.
    pub enabled: bool,
    /// UDP port bound by the voice chat server.
    pub port: u16,
    /// Local IP address to bind the voice UDP socket to. Empty binds to all interfaces.
    pub bind_address: String,
    /// External host (and optional `:port`) advertised to clients. Empty uses the game connection host.
    pub voice_host: String,
    /// Maximum proximity voice distance in blocks.
    pub max_voice_distance: f64,
    /// Proximity voice distance in blocks when whispering.
    pub whisper_distance: f64,
    /// Broadcast range for plugins/APIs. Negative uses `max_voice_distance + 1.0`.
    pub broadcast_range: f64,
    /// Opus codec mode: `"voip"`, `"audio"`, or `"restricted_lowdelay"`.
    pub codec: String,
    /// Maximum transmission unit (MTU) size advertised to clients.
    pub mtu_size: i32,
    /// Keep-alive interval in milliseconds.
    pub keep_alive_ms: i32,
    /// Whether voice groups are enabled.
    pub groups_enabled: bool,
    /// Whether clients are allowed to record voice audio.
    pub allow_recording: bool,
    /// Whether spectators can interact with nearby voice channels.
    pub spectator_interaction: bool,
    /// Whether spectators hear from the perspective of a possessed player.
    pub spectator_player_possession: bool,
    /// Whether players without the voice chat mod should be kicked.
    pub force_voice_chat: bool,
    /// Timeout in milliseconds waiting for a client voice handshake before enforcing `force_voice_chat`.
    pub login_timeout_ms: u64,
    /// Whether unencrypted ping probes (`PING_V1`) are answered.
    pub allow_pings: bool,
    /// Whether legacy SVC v20 (2.6.x) clients are supported alongside native v21 (2.7.x / 26.4.1).
    pub backwards_compatibility: bool,
    /// Number of UDP voice worker threads. `0` selects automatically.
    pub worker_threads: usize,
    /// Per-connection UDP packet rate limit per second.
    pub udp_rate_limit_per_sec: u32,
    /// Per-player TCP voice plugin channel packet rate limit per second.
    pub tcp_rate_limit_per_sec: u32,
    /// Whether adaptive crowd-density distance scaling is enabled.
    pub crowd_scaling_enabled: bool,
    /// Number of nearby listeners before crowd distance scaling begins.
    pub crowd_start_listeners: usize,
    /// Minimum proximity voice distance in blocks under heavy crowd scaling.
    pub crowd_min_distance: f64,
    /// Maximum number of simultaneous voice listeners forwarded to a single player.
    pub crowd_max_listeners: usize,
}

impl Default for VoiceChatConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            port: 24454,
            bind_address: String::new(),
            voice_host: String::new(),
            max_voice_distance: 48.0,
            whisper_distance: 24.0,
            broadcast_range: -1.0,
            codec: "voip".to_string(),
            mtu_size: 1275,
            keep_alive_ms: 1000,
            groups_enabled: true,
            allow_recording: true,
            spectator_interaction: false,
            spectator_player_possession: false,
            force_voice_chat: false,
            login_timeout_ms: 10000,
            allow_pings: true,
            backwards_compatibility: true,
            worker_threads: 0,
            udp_rate_limit_per_sec: 250,
            tcp_rate_limit_per_sec: 16,
            crowd_scaling_enabled: true,
            crowd_start_listeners: 16,
            crowd_min_distance: 10.0,
            crowd_max_listeners: 32,
        }
    }
}

impl VoiceChatConfig {
    /// Returns the wire ordinal for [`Self::codec`]:
    /// `"audio" => 1`, `"restricted_lowdelay" => 2`, and `"voip"` (or any other value) `=> 0`.
    #[must_use]
    pub fn codec_ordinal(&self) -> u8 {
        if self.codec.eq_ignore_ascii_case("audio") {
            1
        } else if self.codec.eq_ignore_ascii_case("restricted_lowdelay") {
            2
        } else {
            0
        }
    }

    /// Returns the effective broadcast range in blocks.
    ///
    /// Negative values default to `self.max_voice_distance + 1.0`, while
    /// non-negative values are clamped to be at least `self.max_voice_distance`.
    #[must_use]
    pub const fn effective_broadcast_range(&self) -> f64 {
        if self.broadcast_range < 0.0 {
            self.max_voice_distance + 1.0
        } else if self.broadcast_range > self.max_voice_distance {
            self.broadcast_range
        } else {
            self.max_voice_distance
        }
    }

    /// Serializes this configuration into a cleanly commented YAML document
    /// suitable for writing to `voicechat.yml`.
    #[must_use]
    pub fn to_yaml(&self) -> String {
        let mut out = String::with_capacity(1024);
        out.push_str("# Beetroot Built-in Simple Voice Chat Configuration\n");
        out.push_str("# Native SVC v21 with optional legacy v20 compatibility.\n");
        out.push_str("# Reload at runtime with: /beetroot reload\n\n");

        let _ = writeln!(out, "enabled: {}", self.enabled);
        let _ = writeln!(out, "port: {}", self.port);
        write_yaml_quoted(&mut out, "", "bind-address", &self.bind_address);
        write_yaml_quoted(&mut out, "", "voice-host", &self.voice_host);
        let _ = writeln!(out, "max-voice-distance: {}", self.max_voice_distance);
        let _ = writeln!(out, "whisper-distance: {}", self.whisper_distance);
        let _ = writeln!(out, "broadcast-range: {}", self.broadcast_range);
        write_yaml_quoted(&mut out, "", "codec", &self.codec);
        let _ = writeln!(out, "mtu-size: {}", self.mtu_size);
        let _ = writeln!(out, "keep-alive-ms: {}", self.keep_alive_ms);
        let _ = writeln!(out, "groups-enabled: {}", self.groups_enabled);
        let _ = writeln!(out, "allow-recording: {}", self.allow_recording);
        let _ = writeln!(out, "spectator-interaction: {}", self.spectator_interaction);
        let _ = writeln!(
            out,
            "spectator-player-possession: {}",
            self.spectator_player_possession
        );
        let _ = writeln!(out, "force-voice-chat: {}", self.force_voice_chat);
        let _ = writeln!(out, "login-timeout-ms: {}", self.login_timeout_ms);
        let _ = writeln!(out, "allow-pings: {}", self.allow_pings);
        let _ = writeln!(
            out,
            "backwards-compatibility: {}",
            self.backwards_compatibility
        );
        let _ = writeln!(out, "worker-threads: {}", self.worker_threads);
        let _ = writeln!(
            out,
            "udp-rate-limit-per-sec: {}",
            self.udp_rate_limit_per_sec
        );
        let _ = writeln!(
            out,
            "tcp-rate-limit-per-sec: {}",
            self.tcp_rate_limit_per_sec
        );
        out.push_str("\n# Adaptive proximity distance scaling in dense player crowds.\n");
        out.push_str("crowd-scaling:\n");
        let _ = writeln!(out, "  enabled: {}", self.crowd_scaling_enabled);
        let _ = writeln!(out, "  start-listeners: {}", self.crowd_start_listeners);
        let _ = writeln!(out, "  min-distance: {}", self.crowd_min_distance);
        let _ = writeln!(out, "  max-listeners: {}", self.crowd_max_listeners);

        out
    }

    /// Parses a `voicechat.yml` document on top of [`VoiceChatConfig::default`].
    ///
    /// Accepts flat top-level keys with a nested `crowd-scaling:` subsection as
    /// well as a legacy `voice-chat:` wrapper for easy migration from older
    /// `beetroot.yml` files. Unknown sections and keys are ignored.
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

            let value = unquote(val_trimmed);
            let path: Vec<&str> = sections.iter().map(|(_, s)| s.as_str()).collect();
            match path.as_slice() {
                [] | ["voice-chat"] => apply_flat_setting(&mut cfg, &key, value, line_no)?,
                ["crowd-scaling"] | ["voice-chat", "crowd-scaling"] => {
                    apply_crowd_scaling(&mut cfg, &key, value, line_no)?;
                }
                _ => {}
            }
        }

        Ok(cfg)
    }
}

/// Returns the currently loaded [`VoiceChatConfig`] snapshot.
///
/// If neither [`init_from_dir`] nor [`reload`] has been called yet, returns the
/// default configuration.
#[must_use]
pub fn get() -> Arc<VoiceChatConfig> {
    let lock = global_config_lock();
    match lock.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Returns the active path to `voicechat.yml`.
#[must_use]
pub fn config_path() -> PathBuf {
    let lock = config_path_lock();
    match lock.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Initializes the global configuration path to `dir.join("voicechat.yml")`.
///
/// If `voicechat.yml` does not exist yet and `dir.join("beetroot.yml")` contains
/// a legacy `voice-chat:` section, migrates those settings into the new file;
/// otherwise writes a commented default file.
pub fn init_from_dir(dir: &Path) -> Result<Arc<VoiceChatConfig>, String> {
    let path = dir.join(CONFIG_FILE_NAME);
    store_path(path.clone());
    let loaded = load_or_create_at(&path, Some(dir))?;
    let arc = Arc::new(loaded);
    store_config(arc.clone());
    Ok(arc)
}

/// Reloads `voicechat.yml` from the stored configuration path (or
/// `./voicechat.yml` if not initialized), creating a default file if missing,
/// and atomically updates the global store.
pub fn reload() -> Result<Arc<VoiceChatConfig>, String> {
    let path = config_path();
    let loaded = load_or_create_at(&path, None)?;
    let arc = Arc::new(loaded);
    store_config(arc.clone());
    Ok(arc)
}

fn load_or_create_at(path: &Path, migrate_dir: Option<&Path>) -> Result<VoiceChatConfig, String> {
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

        let initial = migrate_from_beetroot(migrate_dir)?.unwrap_or_default();
        fs::write(path, initial.to_yaml()).map_err(|err| {
            format!(
                "failed to write default config to {}: {err}",
                path.display()
            )
        })?;
        return Ok(initial);
    }

    let content = fs::read_to_string(path)
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    VoiceChatConfig::from_yaml(&content)
}

fn migrate_from_beetroot(migrate_dir: Option<&Path>) -> Result<Option<VoiceChatConfig>, String> {
    let Some(dir) = migrate_dir else {
        return Ok(None);
    };
    let legacy_path = dir.join(crate::beetroot::CONFIG_FILE_NAME);
    if !legacy_path.exists() {
        return Ok(None);
    }
    let content = fs::read_to_string(&legacy_path)
        .map_err(|err| format!("failed to read legacy {}: {err}", legacy_path.display()))?;
    extract_legacy_voice_chat(&content)
}

fn extract_legacy_voice_chat(input: &str) -> Result<Option<VoiceChatConfig>, String> {
    let mut cfg = VoiceChatConfig::default();
    let mut sections: Vec<(usize, String)> = Vec::new();
    let mut found = false;

    for (idx, raw_line) in input.lines().enumerate() {
        let line_no = idx + 1;
        let line = strip_yaml_comment(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let leading = &line[..line.len() - line.trim_start().len()];
        if leading.contains('\t') {
            continue;
        }
        let indent = leading.len();

        while sections
            .last()
            .is_some_and(|(sec_indent, _)| *sec_indent >= indent)
        {
            sections.pop();
        }

        let Some((raw_key, raw_val)) = trimmed.split_once(':') else {
            continue;
        };
        let key = normalize_key(unquote(raw_key.trim()));
        if key.is_empty() {
            continue;
        }

        let val_trimmed = raw_val.trim();
        if val_trimmed.is_empty() {
            if sections.is_empty() && key == "voice-chat" {
                found = true;
            }
            sections.push((indent, key));
            continue;
        }

        let value = unquote(val_trimmed);
        let path: Vec<&str> = sections.iter().map(|(_, s)| s.as_str()).collect();
        match path.as_slice() {
            ["voice-chat"] => {
                found = true;
                apply_flat_setting(&mut cfg, &key, value, line_no)?;
            }
            ["voice-chat", "crowd-scaling"] => {
                found = true;
                apply_crowd_scaling(&mut cfg, &key, value, line_no)?;
            }
            _ => {}
        }
    }

    Ok(found.then_some(cfg))
}

fn apply_flat_setting(
    cfg: &mut VoiceChatConfig,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    match key {
        "enabled" => cfg.enabled = parse_bool(value, key, line_no)?,
        "port" => cfg.port = parse_int(value, key, line_no)?,
        "bind-address" => cfg.bind_address = value.to_string(),
        "voice-host" => cfg.voice_host = value.to_string(),
        "max-voice-distance" => cfg.max_voice_distance = parse_float(value, key, line_no)?,
        "whisper-distance" => cfg.whisper_distance = parse_float(value, key, line_no)?,
        "broadcast-range" => cfg.broadcast_range = parse_float(value, key, line_no)?,
        "codec" => cfg.codec = value.to_string(),
        "mtu-size" => cfg.mtu_size = parse_int(value, key, line_no)?,
        "keep-alive-ms" => cfg.keep_alive_ms = parse_int(value, key, line_no)?,
        "groups-enabled" => cfg.groups_enabled = parse_bool(value, key, line_no)?,
        "allow-recording" => cfg.allow_recording = parse_bool(value, key, line_no)?,
        "spectator-interaction" => {
            cfg.spectator_interaction = parse_bool(value, key, line_no)?;
        }
        "spectator-player-possession" => {
            cfg.spectator_player_possession = parse_bool(value, key, line_no)?;
        }
        "force-voice-chat" => cfg.force_voice_chat = parse_bool(value, key, line_no)?,
        "login-timeout-ms" => cfg.login_timeout_ms = parse_int(value, key, line_no)?,
        "allow-pings" => cfg.allow_pings = parse_bool(value, key, line_no)?,
        "backwards-compatibility" => {
            cfg.backwards_compatibility = parse_bool(value, key, line_no)?;
        }
        "worker-threads" => cfg.worker_threads = parse_int(value, key, line_no)?,
        "udp-rate-limit-per-sec" => cfg.udp_rate_limit_per_sec = parse_int(value, key, line_no)?,
        "tcp-rate-limit-per-sec" => cfg.tcp_rate_limit_per_sec = parse_int(value, key, line_no)?,
        "crowd-scaling-enabled" => {
            cfg.crowd_scaling_enabled = parse_bool(value, key, line_no)?;
        }
        "crowd-start-listeners" => cfg.crowd_start_listeners = parse_int(value, key, line_no)?,
        "crowd-min-distance" => cfg.crowd_min_distance = parse_float(value, key, line_no)?,
        "crowd-max-listeners" => cfg.crowd_max_listeners = parse_int(value, key, line_no)?,
        _ => {}
    }
    Ok(())
}

fn apply_crowd_scaling(
    cfg: &mut VoiceChatConfig,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    let full_key = format!("crowd-scaling.{key}");
    match key {
        "enabled" => cfg.crowd_scaling_enabled = parse_bool(value, &full_key, line_no)?,
        "start-listeners" => cfg.crowd_start_listeners = parse_int(value, &full_key, line_no)?,
        "min-distance" => cfg.crowd_min_distance = parse_float(value, &full_key, line_no)?,
        "max-listeners" => cfg.crowd_max_listeners = parse_int(value, &full_key, line_no)?,
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{CONFIG_FILE_NAME, VoiceChatConfig, load_or_create_at};

    #[test]
    fn default_yaml_round_trips() {
        let default = VoiceChatConfig::default();
        let yaml = default.to_yaml();
        let parsed = VoiceChatConfig::from_yaml(&yaml).unwrap();
        assert_eq!(parsed, default);
    }

    #[test]
    fn parses_flat_nested_crowd_and_legacy_wrapper() {
        let flat = r#"
enabled: false
port: 25570
bind-address: "127.0.0.1"
voice_host: "voice.example.com:25570"
max-voice-distance: 64.5
whisper_distance: 16.0
broadcast-range: 80.0
codec: "restricted_lowdelay"
mtu-size: 1024
keep-alive-ms: 1500
groups-enabled: false
allow-recording: false
spectator-interaction: true
spectator-player-possession: true
force-voice-chat: true
login-timeout-ms: 5000
allow-pings: false
backwards-compatibility: false
worker-threads: 4
udp-rate-limit-per-sec: 500
tcp-rate-limit-per-sec: 32
unknown-section:
  ignored: true
crowd-scaling:
  enabled: false
  start-listeners: 20
  min-distance: 8.5
  max-listeners: 64
"#;
        let cfg = VoiceChatConfig::from_yaml(flat).unwrap();
        assert!(!cfg.enabled);
        assert_eq!(cfg.port, 25570);
        assert_eq!(cfg.bind_address, "127.0.0.1");
        assert_eq!(cfg.voice_host, "voice.example.com:25570");
        assert_eq!(cfg.max_voice_distance, 64.5);
        assert_eq!(cfg.whisper_distance, 16.0);
        assert_eq!(cfg.broadcast_range, 80.0);
        assert_eq!(cfg.codec, "restricted_lowdelay");
        assert_eq!(cfg.mtu_size, 1024);
        assert_eq!(cfg.keep_alive_ms, 1500);
        assert!(!cfg.groups_enabled);
        assert!(!cfg.allow_recording);
        assert!(cfg.spectator_interaction);
        assert!(cfg.spectator_player_possession);
        assert!(cfg.force_voice_chat);
        assert_eq!(cfg.login_timeout_ms, 5000);
        assert!(!cfg.allow_pings);
        assert!(!cfg.backwards_compatibility);
        assert_eq!(cfg.worker_threads, 4);
        assert_eq!(cfg.udp_rate_limit_per_sec, 500);
        assert_eq!(cfg.tcp_rate_limit_per_sec, 32);
        assert!(!cfg.crowd_scaling_enabled);
        assert_eq!(cfg.crowd_start_listeners, 20);
        assert_eq!(cfg.crowd_min_distance, 8.5);
        assert_eq!(cfg.crowd_max_listeners, 64);

        let legacy = r"
voice-chat:
  enabled: false
  port: 25571
  crowd-scaling-enabled: false
  crowd-start-listeners: 24
  crowd-min-distance: 9.0
  crowd-max-listeners: 48
";
        let legacy_cfg = VoiceChatConfig::from_yaml(legacy).unwrap();
        assert!(!legacy_cfg.enabled);
        assert_eq!(legacy_cfg.port, 25571);
        assert!(!legacy_cfg.crowd_scaling_enabled);
        assert_eq!(legacy_cfg.crowd_start_listeners, 24);
        assert_eq!(legacy_cfg.crowd_min_distance, 9.0);
        assert_eq!(legacy_cfg.crowd_max_listeners, 48);
    }

    #[test]
    fn invalid_values_return_helpful_errors() {
        let err = VoiceChatConfig::from_yaml("max-voice-distance: NaN\n").unwrap_err();
        assert!(err.contains("line 1"), "{err}");
        assert!(err.contains("max-voice-distance"), "{err}");

        let err = VoiceChatConfig::from_yaml("crowd-scaling:\n  enabled: maybe\n").unwrap_err();
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("crowd-scaling.enabled"), "{err}");
    }

    #[test]
    fn codec_and_broadcast_range_helpers() {
        let mut vc = VoiceChatConfig::default();
        assert_eq!(vc.codec_ordinal(), 0);
        vc.codec = "audio".to_string();
        assert_eq!(vc.codec_ordinal(), 1);
        vc.codec = "restricted_lowdelay".to_string();
        assert_eq!(vc.codec_ordinal(), 2);
        vc.codec = "unknown".to_string();
        assert_eq!(vc.codec_ordinal(), 0);
        assert_eq!(vc.effective_broadcast_range(), 49.0);
        vc.broadcast_range = 12.0;
        assert_eq!(vc.effective_broadcast_range(), 48.0);
        vc.broadcast_range = 96.0;
        assert_eq!(vc.effective_broadcast_range(), 96.0);
    }

    #[test]
    fn migrates_legacy_voice_chat_from_beetroot_yml() {
        let dir = tempfile::tempdir().unwrap();
        let beetroot_path = dir.path().join(crate::beetroot::CONFIG_FILE_NAME);
        std::fs::write(
            &beetroot_path,
            "world:\n  max-scheduled-ticks-per-tick: 1024\nvoice-chat:\n  port: 24455\n  voice-host: \"mc.example.com\"\n  codec: \"audio\"\n  crowd-max-listeners: 40\n",
        )
        .unwrap();

        let voice_path = dir.path().join(CONFIG_FILE_NAME);
        let migrated = load_or_create_at(&voice_path, Some(dir.path())).unwrap();
        assert!(voice_path.exists());
        assert_eq!(migrated.port, 24455);
        assert_eq!(migrated.voice_host, "mc.example.com");
        assert_eq!(migrated.codec, "audio");
        assert_eq!(migrated.crowd_max_listeners, 40);

        let reread = load_or_create_at(&voice_path, Some(dir.path())).unwrap();
        assert_eq!(reread, migrated);
    }
}
