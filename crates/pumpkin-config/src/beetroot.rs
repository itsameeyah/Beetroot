//! Hot-reloadable Beetroot performance configuration (`beetroot.yml`).
//!
//! Provides a lightweight, zero-dependency YAML parser/serializer and a global
//! thread-safe store backed by [`OnceLock`] and [`RwLock`] returning
//! [`Arc<BeetrootConfig>`].

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock, RwLock};

/// File name of the Beetroot configuration file inside the server directory.
pub const CONFIG_FILE_NAME: &str = "beetroot.yml";

static GLOBAL_CONFIG: OnceLock<RwLock<Arc<BeetrootConfig>>> = OnceLock::new();
static CONFIG_PATH: OnceLock<RwLock<PathBuf>> = OnceLock::new();

fn global_config_lock() -> &'static RwLock<Arc<BeetrootConfig>> {
    GLOBAL_CONFIG.get_or_init(|| RwLock::new(Arc::new(BeetrootConfig::default())))
}

fn config_path_lock() -> &'static RwLock<PathBuf> {
    CONFIG_PATH.get_or_init(|| RwLock::new(PathBuf::from(CONFIG_FILE_NAME)))
}

fn store_config(config: Arc<BeetrootConfig>) {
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

/// Root configuration for Beetroot performance tuning (`beetroot.yml`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct BeetrootConfig {
    /// Networking and outbound buffer settings.
    pub networking: BeetrootNetworkingConfig,
    /// Distance-based entity tracking level-of-detail settings.
    pub entity_lod: BeetrootEntityLodConfig,
    /// Distance-based entity AI activation range settings.
    pub entity_activation_range: EntityActivationRangeConfig,
    /// Dynamic distance-based entity tick activation throttling settings.
    pub dynamic_activation: DynamicActivationConfig,
    /// Entity ticking scheduler settings.
    pub entity_tick: EntityTickConfig,
    /// World ticking and scheduling settings.
    pub world: BeetrootWorldConfig,
    /// Natural mob spawning settings and per-category caps.
    pub spawning: BeetrootSpawningConfig,
    /// Built-in Simple Voice Chat server settings.
    pub voice_chat: BeetrootVoiceChatConfig,
}

/// Networking tuning options for Beetroot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeetrootNetworkingConfig {
    /// Soft cap in KiB for pending outbound bytes before non-critical movement
    /// and metadata batches are skipped for a slow client. `0` disables the cap.
    pub max_pending_movement_kb: usize,
    /// Soft cap in KiB for pending outbound bytes before new chunk batches are
    /// deferred for a slow client. `0` disables the cap.
    pub max_pending_chunk_kb: usize,
    /// Global chunk send bandwidth cap in MB/s across all players. `0` disables
    /// the cap.
    pub max_chunk_send_mb_per_sec: usize,
    /// Maximum number of outbound sound packets sent to a single viewer per
    /// world tick. `0` disables the limit.
    pub max_sounds_per_player_per_tick: u16,
    /// Whether tiny entity push velocity deltas should be suppressed.
    pub suppress_micro_push_velocity: bool,
}

impl Default for BeetrootNetworkingConfig {
    fn default() -> Self {
        Self {
            max_pending_movement_kb: 512,
            max_pending_chunk_kb: 1024,
            max_chunk_send_mb_per_sec: 25,
            max_sounds_per_player_per_tick: 4,
            suppress_micro_push_velocity: true,
        }
    }
}

/// Entity ticking scheduler settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntityTickConfig {
    /// Whether to partition distant entity groups (128+ blocks apart) into
    /// parallel tick regions using a fast O(N) spatial union-find instead of
    /// Pumpkin's heavier per-entity contact-scan island planner.
    pub fast_parallel_regions: bool,
    /// Maximum number of entity collision pushes applied per living entity per
    /// tick (matching Paper's `max-entity-collisions`). `0` disables the cap.
    pub max_entity_collisions: usize,
}

impl Default for EntityTickConfig {
    fn default() -> Self {
        Self {
            fast_parallel_regions: true,
            max_entity_collisions: 8,
        }
    }
}

/// World ticking and scheduling settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BeetrootWorldConfig {
    /// Maximum number of scheduled block or fluid ticks executed per world tick
    /// (applied separately to blocks and fluids). `0` uses the vanilla cap of
    /// `65_536`.
    pub max_scheduled_ticks_per_tick: usize,
}

impl Default for BeetrootWorldConfig {
    fn default() -> Self {
        Self {
            max_scheduled_ticks_per_tick: 2048,
        }
    }
}

impl BeetrootWorldConfig {
    /// Returns the effective per-tick cap for scheduled block or fluid ticks,
    /// clamping to vanilla's `65_536` maximum (and treating `0` as `65_536`).
    #[must_use]
    pub const fn effective_max_scheduled_ticks(&self) -> usize {
        if self.max_scheduled_ticks_per_tick == 0 || self.max_scheduled_ticks_per_tick > 65_536 {
            65_536
        } else {
            self.max_scheduled_ticks_per_tick
        }
    }
}

/// Dynamic distance-based entity tick activation throttling settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DynamicActivationConfig {
    /// Whether dynamic distance-based entity tick throttling is enabled.
    pub enabled: bool,
    /// Distance in blocks from the nearest player before tick throttling begins.
    pub start_distance: u32,
    /// Maximum tick interval in ticks for distant entities.
    pub max_tick_freq: u64,
    /// Divisor controlling how quickly tick intervals scale with distance.
    pub activation_dist_mod: u32,
}

impl Default for DynamicActivationConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            start_distance: 12,
            max_tick_freq: 20,
            activation_dist_mod: 7,
        }
    }
}

/// Distance-based entity AI activation range settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EntityActivationRangeConfig {
    /// Whether entity activation range throttling is enabled.
    pub enabled: bool,
    /// Activation radius in blocks for hostile monsters.
    pub monsters: u32,
    /// Activation radius in blocks for passive animals.
    pub animals: u32,
    /// Activation radius in blocks for raiders.
    pub raiders: u32,
    /// Activation radius in blocks for water entities.
    pub water: u32,
    /// Activation radius in blocks for villagers.
    pub villagers: u32,
    /// Activation radius in blocks for flying monsters.
    pub flying_monsters: u32,
    /// Activation radius in blocks for ambient and miscellaneous entities.
    pub misc: u32,
    /// Interval in ticks between periodic wake-ups for inactive entities.
    pub wake_up_inactive_interval_ticks: u64,
}

impl Default for EntityActivationRangeConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            monsters: 32,
            animals: 24,
            raiders: 48,
            water: 16,
            villagers: 24,
            flying_monsters: 32,
            misc: 16,
            wake_up_inactive_interval_ticks: 20,
        }
    }
}

impl EntityActivationRangeConfig {
    /// Returns the activation range in blocks for the given vanilla spawn
    /// category name.
    ///
    /// Maps `"monster"` to [`Self::monsters`], `"creature"` to
    /// [`Self::animals`], `"water_creature"`, `"water_ambient"`,
    /// `"underground_water_creature"`, and `"axolotls"` to [`Self::water`], and
    /// `"ambient"` (or any other category) to [`Self::misc`].
    #[must_use]
    pub const fn range_for_category(&self, category_name: &str) -> u32 {
        match category_name.as_bytes() {
            b"monster" => self.monsters,
            b"creature" => self.animals,
            b"water_creature"
            | b"water_ambient"
            | b"underground_water_creature"
            | b"axolotls" => self.water,
            _ => self.misc,
        }
    }
}

/// Entity tracking level-of-detail (LOD) settings split by entity class.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeetrootEntityLodConfig {
    /// LOD update intervals and chunk radii for players.
    pub players: LodTierConfig,
    /// LOD update intervals and chunk radii for mobs.
    pub mobs: LodTierConfig,
    /// Adaptive crowd-density LOD settings for dense player gatherings.
    pub crowd: CrowdLodConfig,
}

impl Default for BeetrootEntityLodConfig {
    fn default() -> Self {
        Self {
            players: LodTierConfig::default_players(),
            mobs: LodTierConfig::default_mobs(),
            crowd: CrowdLodConfig::default(),
        }
    }
}

/// Adaptive crowd-density LOD settings that cap how many nearby players receive
/// full- or half-rate updates per viewer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CrowdLodConfig {
    /// Whether adaptive crowd-density throttling is enabled.
    pub enabled: bool,
    /// Maximum number of nearest visible players updated at the full-rate tier.
    pub full_max_players: usize,
    /// Maximum number of additional visible players updated at the half-rate tier.
    pub half_max_players: usize,
    /// Update interval in ticks for players pushed into the crowd-throttled tier.
    pub crowd_interval_ticks: u64,
    /// Maximum number of nearest players visible per viewer (`0` disables culling).
    /// Useful for 1,500–2,500+ player gatherings to protect server bandwidth and client FPS.
    pub max_visible_players: usize,
    /// How often (in ticks) per-chunk crowd LOD and visibility radius cutoffs are refreshed.
    pub cutoff_update_interval_ticks: u64,
    /// How often (in ticks) sub-chunk entity visibility pairing scans run on busy worlds
    /// (`> 8` players). Chunk crossings, joins, and teleports always pair immediately.
    pub visibility_update_interval_ticks: u64,
}

impl Default for CrowdLodConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            full_max_players: 80,
            half_max_players: 200,
            crowd_interval_ticks: 8,
            max_visible_players: 0,
            cutoff_update_interval_ticks: 8,
            visibility_update_interval_ticks: 4,
        }
    }
}

/// Distance thresholds (in chunks) and update intervals (in ticks) for one LOD tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LodTierConfig {
    /// Whether distance-based LOD throttling is enabled for this tier.
    pub enabled: bool,
    /// Update interval in ticks within `full_chunks`.
    pub full_interval_ticks: u64,
    /// Update interval in ticks between `full_chunks` and `half_chunks`.
    pub half_interval_ticks: u64,
    /// Update interval in ticks between `half_chunks` and `quarter_chunks`.
    pub quarter_interval_ticks: u64,
    /// Radius in chunks for the full-rate ring.
    pub full_chunks: u32,
    /// Radius in chunks for the half-rate ring.
    pub half_chunks: u32,
    /// Radius in chunks for the quarter-rate ring.
    pub quarter_chunks: u32,
    /// Radius in chunks beyond which entities are hidden from tracking.
    pub hide_chunks: u32,
}

impl LodTierConfig {
    /// Returns the default LOD tier configuration for players.
    #[must_use]
    pub const fn default_players() -> Self {
        Self {
            enabled: true,
            full_interval_ticks: 2,
            half_interval_ticks: 4,
            quarter_interval_ticks: 8,
            full_chunks: 3,
            half_chunks: 6,
            quarter_chunks: 9,
            hide_chunks: 9,
        }
    }

    /// Returns the default LOD tier configuration for mobs.
    #[must_use]
    pub const fn default_mobs() -> Self {
        Self {
            enabled: true,
            full_interval_ticks: 2,
            half_interval_ticks: 4,
            quarter_interval_ticks: 8,
            full_chunks: 2,
            half_chunks: 4,
            quarter_chunks: 6,
            hide_chunks: 6,
        }
    }

    /// Squared block distance corresponding to `full_chunks`.
    #[must_use]
    pub const fn full_dist_sq(&self) -> f64 {
        let d = (self.full_chunks as f64) * 16.0;
        d * d
    }

    /// Squared block distance corresponding to `half_chunks`.
    #[must_use]
    pub const fn half_dist_sq(&self) -> f64 {
        let d = (self.half_chunks as f64) * 16.0;
        d * d
    }

    /// Squared block distance corresponding to `quarter_chunks`.
    #[must_use]
    pub const fn quarter_dist_sq(&self) -> f64 {
        let d = (self.quarter_chunks as f64) * 16.0;
        d * d
    }
}

/// Natural mob spawning settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BeetrootSpawningConfig {
    /// Whether mob spawning evaluates caps per player rather than globally.
    pub per_player_mob_spawns: bool,
    /// Interval in ticks between hostile monster spawn cycles.
    pub ticks_per_monster_spawns: u64,
    /// Interval in ticks between passive animal spawn cycles.
    pub ticks_per_animal_spawns: u64,
    /// Interval in ticks between ambient mob (bat) spawn cycles.
    pub ticks_per_ambient_spawns: u64,
    /// Interval in ticks between surface water creature spawn cycles.
    pub ticks_per_water_spawns: u64,
    /// Interval in ticks between ambient water mob (fish) spawn cycles.
    pub ticks_per_water_ambient_spawns: u64,
    /// Interval in ticks between underground water creature spawn cycles.
    pub ticks_per_underground_water_spawns: u64,
    /// Interval in ticks between axolotl spawn cycles.
    pub ticks_per_axolotl_spawns: u64,
    /// Maximum number of chunks considered for spawning per tick.
    pub max_spawn_chunks_per_tick: usize,
    /// Per-category mob cap overrides.
    pub mob_caps: MobCapsConfig,
}

impl Default for BeetrootSpawningConfig {
    fn default() -> Self {
        Self {
            per_player_mob_spawns: true,
            ticks_per_monster_spawns: 2,
            ticks_per_animal_spawns: 400,
            ticks_per_ambient_spawns: 40,
            ticks_per_water_spawns: 40,
            ticks_per_water_ambient_spawns: 40,
            ticks_per_underground_water_spawns: 40,
            ticks_per_axolotl_spawns: 40,
            max_spawn_chunks_per_tick: 512,
            mob_caps: MobCapsConfig::default(),
        }
    }
}

/// Per-category mob caps used by natural spawning.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MobCapsConfig {
    /// Cap for hostile monsters (`monster`).
    pub monster: i32,
    /// Cap for passive creatures (`creature`).
    pub creature: i32,
    /// Cap for ambient mobs such as bats (`ambient`).
    pub ambient: i32,
    /// Cap for axolotls (`axolotls`).
    pub axolotls: i32,
    /// Cap for underground water creatures (`underground_water_creature`).
    pub underground_water_creature: i32,
    /// Cap for surface water creatures (`water_creature`).
    pub water_creature: i32,
    /// Cap for ambient water mobs such as fish (`water_ambient`).
    pub water_ambient: i32,
}

impl Default for MobCapsConfig {
    fn default() -> Self {
        Self {
            monster: 35,
            creature: 5,
            ambient: 7,
            axolotls: 2,
            underground_water_creature: 2,
            water_creature: 2,
            water_ambient: 10,
        }
    }
}

impl MobCapsConfig {
    /// Returns the configured mob cap for the given vanilla category `name`,
    /// falling back to `vanilla_default` for unrecognized categories.
    #[must_use]
    pub fn cap_for_category_name(&self, name: &str, vanilla_default: i32) -> i32 {
        match name {
            "monster" => self.monster,
            "creature" => self.creature,
            "ambient" => self.ambient,
            "axolotls" => self.axolotls,
            "underground_water_creature" => self.underground_water_creature,
            "water_creature" => self.water_creature,
            "water_ambient" => self.water_ambient,
            _ => vanilla_default,
        }
    }
}

/// Built-in Simple Voice Chat server configuration (`voice-chat:` section).
#[derive(Debug, Clone, PartialEq)]
pub struct BeetrootVoiceChatConfig {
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

impl Default for BeetrootVoiceChatConfig {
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

impl BeetrootVoiceChatConfig {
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
}

/// Returns the currently loaded [`BeetrootConfig`] snapshot.
///
/// If neither [`init_from_dir`] nor [`reload`] has been called yet, returns the
/// default configuration.
#[must_use]
pub fn get() -> Arc<BeetrootConfig> {
    let lock = global_config_lock();
    match lock.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Returns the active path to `beetroot.yml`.
#[must_use]
pub fn config_path() -> PathBuf {
    let lock = config_path_lock();
    match lock.read() {
        Ok(guard) => guard.clone(),
        Err(poisoned) => poisoned.into_inner().clone(),
    }
}

/// Initializes the global configuration path to `dir.join("beetroot.yml")`,
/// writes a commented default file if missing, parses it, and installs it into
/// the global store.
pub fn init_from_dir(dir: &Path) -> Result<Arc<BeetrootConfig>, String> {
    let path = dir.join(CONFIG_FILE_NAME);
    store_path(path.clone());
    let loaded = load_or_create_at(&path)?;
    let arc = Arc::new(loaded);
    store_config(arc.clone());
    Ok(arc)
}

/// Reloads `beetroot.yml` from the stored configuration path (or
/// `./beetroot.yml` if not initialized), creating a default file if missing,
/// and atomically updates the global store.
pub fn reload() -> Result<Arc<BeetrootConfig>, String> {
    let path = config_path();
    let loaded = load_or_create_at(&path)?;
    let arc = Arc::new(loaded);
    store_config(arc.clone());
    Ok(arc)
}

fn load_or_create_at(path: &Path) -> Result<BeetrootConfig, String> {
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
        let default_yaml = BeetrootConfig::default().to_yaml();
        fs::write(path, default_yaml).map_err(|err| {
            format!(
                "failed to write default config to {}: {err}",
                path.display()
            )
        })?;
    }

    let content = fs::read_to_string(path)
        .map_err(|err| format!("failed to read {}: {err}", path.display()))?;
    parse_yaml(&content)
}

impl BeetrootConfig {
    /// Serializes this configuration into a cleanly commented, Paper-style YAML
    /// document suitable for writing to `beetroot.yml`.
    #[must_use]
    #[expect(clippy::too_many_lines)]
    pub fn to_yaml(&self) -> String {
        let mut out = String::with_capacity(1536);
        out.push_str("# Beetroot Performance Configuration\n");
        out.push_str("# Reload at runtime with: /beetroot reload\n\n");

        out.push_str("networking:\n");
        out.push_str(
            "  # Soft cap (KiB) on pending outbound bytes before non-critical movement\n",
        );
        out.push_str(
            "  # and metadata batches are skipped for a slow client (0 disables cap).\n",
        );
        let _ = writeln!(
            out,
            "  max-pending-movement-kb: {}",
            self.networking.max_pending_movement_kb
        );
        out.push_str(
            "  # Soft cap (KiB) on pending outbound bytes before new chunk batches are\n",
        );
        out.push_str("  # deferred for a slow client (0 disables cap).\n");
        let _ = writeln!(
            out,
            "  max-pending-chunk-kb: {}",
            self.networking.max_pending_chunk_kb
        );
        out.push_str("  # Global chunk send bandwidth cap in MB/s across all players (0 disables cap).\n");
        let _ = writeln!(
            out,
            "  max-chunk-send-mb-per-sec: {}",
            self.networking.max_chunk_send_mb_per_sec
        );
        out.push_str(
            "  # Maximum outbound sound packets sent to a single player per tick (0 disables cap).\n",
        );
        let _ = writeln!(
            out,
            "  max-sounds-per-player-per-tick: {}",
            self.networking.max_sounds_per_player_per_tick
        );
        out.push_str("  # Skip sending tiny entity-push velocity deltas.\n");
        let _ = writeln!(
            out,
            "  suppress-micro-push-velocity: {}\n",
            self.networking.suppress_micro_push_velocity
        );

        out.push_str("entity-lod:\n");
        write_lod_tier(&mut out, "players", &self.entity_lod.players);
        write_lod_tier(&mut out, "mobs", &self.entity_lod.mobs);
        out.push_str("  crowd:\n");
        let _ = writeln!(out, "    enabled: {}", self.entity_lod.crowd.enabled);
        let _ = writeln!(
            out,
            "    full-max-players: {}",
            self.entity_lod.crowd.full_max_players
        );
        let _ = writeln!(
            out,
            "    half-max-players: {}",
            self.entity_lod.crowd.half_max_players
        );
        let _ = writeln!(
            out,
            "    crowd-interval-ticks: {}",
            self.entity_lod.crowd.crowd_interval_ticks
        );
        out.push_str("    # Hard cap on visible players per viewer (0 = unlimited; e.g. 250-400 for 2,000+ player events).\n");
        let _ = writeln!(
            out,
            "    max-visible-players: {}",
            self.entity_lod.crowd.max_visible_players
        );
        out.push_str("    # Ticks between per-chunk crowd LOD cutoff refreshes.\n");
        let _ = writeln!(
            out,
            "    cutoff-update-interval-ticks: {}",
            self.entity_lod.crowd.cutoff_update_interval_ticks
        );
        out.push_str("    # Ticks between sub-chunk entity visibility scans on busy worlds (chunk crossings are always immediate).\n");
        let _ = writeln!(
            out,
            "    visibility-update-interval-ticks: {}",
            self.entity_lod.crowd.visibility_update_interval_ticks
        );
        out.push('\n');

        out.push_str("entity-activation-range:\n");
        let _ = writeln!(out, "  enabled: {}", self.entity_activation_range.enabled);
        let _ = writeln!(out, "  monsters: {}", self.entity_activation_range.monsters);
        let _ = writeln!(out, "  animals: {}", self.entity_activation_range.animals);
        let _ = writeln!(out, "  raiders: {}", self.entity_activation_range.raiders);
        let _ = writeln!(out, "  water: {}", self.entity_activation_range.water);
        let _ = writeln!(
            out,
            "  villagers: {}",
            self.entity_activation_range.villagers
        );
        let _ = writeln!(
            out,
            "  flying-monsters: {}",
            self.entity_activation_range.flying_monsters
        );
        let _ = writeln!(out, "  misc: {}", self.entity_activation_range.misc);
        let _ = writeln!(
            out,
            "  wake-up-inactive-interval-ticks: {}\n",
            self.entity_activation_range.wake_up_inactive_interval_ticks
        );

        out.push_str("dynamic-activation:\n");
        let _ = writeln!(out, "  enabled: {}", self.dynamic_activation.enabled);
        let _ = writeln!(
            out,
            "  start-distance: {}",
            self.dynamic_activation.start_distance
        );
        let _ = writeln!(
            out,
            "  max-tick-freq: {}",
            self.dynamic_activation.max_tick_freq
        );
        let _ = writeln!(
            out,
            "  activation-dist-mod: {}\n",
            self.dynamic_activation.activation_dist_mod
        );

        out.push_str("entity-tick:\n");
        out.push_str("  # Partition distant entity groups (128+ blocks apart) into parallel\n");
        out.push_str("  # tick regions using a fast O(N) spatial union-find.\n");
        let _ = writeln!(
            out,
            "  fast-parallel-regions: {}",
            self.entity_tick.fast_parallel_regions
        );
        out.push_str("  # Maximum entity collision pushes applied per living entity per tick\n");
        out.push_str("  # (0 disables cap).\n");
        let _ = writeln!(
            out,
            "  max-entity-collisions: {}\n",
            self.entity_tick.max_entity_collisions
        );

        out.push_str("world:\n");
        out.push_str(
            "  # Maximum scheduled block or fluid ticks executed per tick (applied separately;\n",
        );
        out.push_str("  # 0 uses vanilla 65536).\n");
        let _ = writeln!(
            out,
            "  max-scheduled-ticks-per-tick: {}\n",
            self.world.max_scheduled_ticks_per_tick
        );

        out.push_str("spawning:\n");
        out.push_str("  # Evaluate natural mob spawn caps per player instead of globally.\n");
        let _ = writeln!(
            out,
            "  per-player-mob-spawns: {}",
            self.spawning.per_player_mob_spawns
        );
        let _ = writeln!(
            out,
            "  ticks-per-monster-spawns: {}",
            self.spawning.ticks_per_monster_spawns
        );
        let _ = writeln!(
            out,
            "  ticks-per-animal-spawns: {}",
            self.spawning.ticks_per_animal_spawns
        );
        let _ = writeln!(
            out,
            "  ticks-per-ambient-spawns: {}",
            self.spawning.ticks_per_ambient_spawns
        );
        let _ = writeln!(
            out,
            "  ticks-per-water-spawns: {}",
            self.spawning.ticks_per_water_spawns
        );
        let _ = writeln!(
            out,
            "  ticks-per-water-ambient-spawns: {}",
            self.spawning.ticks_per_water_ambient_spawns
        );
        let _ = writeln!(
            out,
            "  ticks-per-underground-water-spawns: {}",
            self.spawning.ticks_per_underground_water_spawns
        );
        let _ = writeln!(
            out,
            "  ticks-per-axolotl-spawns: {}",
            self.spawning.ticks_per_axolotl_spawns
        );
        let _ = writeln!(
            out,
            "  max-spawn-chunks-per-tick: {}",
            self.spawning.max_spawn_chunks_per_tick
        );
        out.push_str("  # Per-category mob caps (matching vanilla category names).\n");
        out.push_str("  mob-caps:\n");
        let _ = writeln!(out, "    monster: {}", self.spawning.mob_caps.monster);
        let _ = writeln!(out, "    creature: {}", self.spawning.mob_caps.creature);
        let _ = writeln!(out, "    ambient: {}", self.spawning.mob_caps.ambient);
        let _ = writeln!(out, "    axolotls: {}", self.spawning.mob_caps.axolotls);
        let _ = writeln!(
            out,
            "    underground-water-creature: {}",
            self.spawning.mob_caps.underground_water_creature
        );
        let _ = writeln!(
            out,
            "    water-creature: {}",
            self.spawning.mob_caps.water_creature
        );
        let _ = writeln!(
            out,
            "    water-ambient: {}\n",
            self.spawning.mob_caps.water_ambient
        );

        write_voice_chat(&mut out, &self.voice_chat);

        out
    }
}

fn write_yaml_quoted(out: &mut String, key: &str, value: &str) {
    let _ = write!(out, "  {key}: \"");
    for ch in value.chars() {
        if ch == '\\' || ch == '"' {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push_str("\"\n");
}

fn write_voice_chat(out: &mut String, cfg: &BeetrootVoiceChatConfig) {
    out.push_str("voice-chat:\n");
    out.push_str("  # Built-in Simple Voice Chat server (v21 native + optional v20 compat).\n");
    let _ = writeln!(out, "  enabled: {}", cfg.enabled);
    let _ = writeln!(out, "  port: {}", cfg.port);
    write_yaml_quoted(out, "bind-address", &cfg.bind_address);
    write_yaml_quoted(out, "voice-host", &cfg.voice_host);
    let _ = writeln!(out, "  max-voice-distance: {}", cfg.max_voice_distance);
    let _ = writeln!(out, "  whisper-distance: {}", cfg.whisper_distance);
    let _ = writeln!(out, "  broadcast-range: {}", cfg.broadcast_range);
    write_yaml_quoted(out, "codec", &cfg.codec);
    let _ = writeln!(out, "  mtu-size: {}", cfg.mtu_size);
    let _ = writeln!(out, "  keep-alive-ms: {}", cfg.keep_alive_ms);
    let _ = writeln!(out, "  groups-enabled: {}", cfg.groups_enabled);
    let _ = writeln!(out, "  allow-recording: {}", cfg.allow_recording);
    let _ = writeln!(
        out,
        "  spectator-interaction: {}",
        cfg.spectator_interaction
    );
    let _ = writeln!(
        out,
        "  spectator-player-possession: {}",
        cfg.spectator_player_possession
    );
    let _ = writeln!(out, "  force-voice-chat: {}", cfg.force_voice_chat);
    let _ = writeln!(out, "  login-timeout-ms: {}", cfg.login_timeout_ms);
    let _ = writeln!(out, "  allow-pings: {}", cfg.allow_pings);
    let _ = writeln!(
        out,
        "  backwards-compatibility: {}",
        cfg.backwards_compatibility
    );
    let _ = writeln!(out, "  worker-threads: {}", cfg.worker_threads);
    let _ = writeln!(
        out,
        "  udp-rate-limit-per-sec: {}",
        cfg.udp_rate_limit_per_sec
    );
    let _ = writeln!(
        out,
        "  tcp-rate-limit-per-sec: {}",
        cfg.tcp_rate_limit_per_sec
    );
    let _ = writeln!(
        out,
        "  crowd-scaling-enabled: {}",
        cfg.crowd_scaling_enabled
    );
    let _ = writeln!(
        out,
        "  crowd-start-listeners: {}",
        cfg.crowd_start_listeners
    );
    let _ = writeln!(out, "  crowd-min-distance: {}", cfg.crowd_min_distance);
    let _ = writeln!(out, "  crowd-max-listeners: {}", cfg.crowd_max_listeners);
}

fn write_lod_tier(out: &mut String, name: &str, tier: &LodTierConfig) {
    let _ = writeln!(out, "  {name}:");
    let _ = writeln!(out, "    enabled: {}", tier.enabled);
    let _ = writeln!(out, "    full-interval-ticks: {}", tier.full_interval_ticks);
    let _ = writeln!(out, "    half-interval-ticks: {}", tier.half_interval_ticks);
    let _ = writeln!(
        out,
        "    quarter-interval-ticks: {}",
        tier.quarter_interval_ticks
    );
    let _ = writeln!(out, "    full-chunks: {}", tier.full_chunks);
    let _ = writeln!(out, "    half-chunks: {}", tier.half_chunks);
    let _ = writeln!(out, "    quarter-chunks: {}", tier.quarter_chunks);
    let _ = writeln!(out, "    hide-chunks: {}", tier.hide_chunks);
}

/// Parses a `beetroot.yml` document on top of [`BeetrootConfig::default`].
///
/// Unknown sections and keys are ignored for forward compatibility. Invalid
/// syntax or value types return a descriptive error message.
pub fn parse_yaml(input: &str) -> Result<BeetrootConfig, String> {
    let mut cfg = BeetrootConfig::default();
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
        apply_setting(&mut cfg, &sections, &key, value, line_no)?;
    }

    Ok(cfg)
}

fn normalize_key(raw: &str) -> String {
    raw.trim().replace('_', "-").to_ascii_lowercase()
}

fn strip_yaml_comment(line: &str) -> &str {
    let mut quote: Option<char> = None;
    let mut prev_space = true;
    for (idx, ch) in line.char_indices() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
                prev_space = false;
            }
            Some(_) => {}
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                prev_space = false;
            }
            None if ch == '#' && prev_space => {
                return &line[..idx];
            }
            None => {
                prev_space = ch.is_whitespace();
            }
        }
    }
    line
}

fn unquote(val: &str) -> &str {
    let bytes = val.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        &val[1..val.len() - 1]
    } else {
        val
    }
}

fn parse_bool(value: &str, key_path: &str, line_no: usize) -> Result<bool, String> {
    if value.eq_ignore_ascii_case("true")
        || value.eq_ignore_ascii_case("yes")
        || value.eq_ignore_ascii_case("on")
    {
        Ok(true)
    } else if value.eq_ignore_ascii_case("false")
        || value.eq_ignore_ascii_case("no")
        || value.eq_ignore_ascii_case("off")
    {
        Ok(false)
    } else {
        Err(format!(
            "line {line_no}: invalid boolean `{value}` for `{key_path}` (expected true/false)"
        ))
    }
}

fn parse_int<T>(value: &str, key_path: &str, line_no: usize) -> Result<T, String>
where
    T: std::str::FromStr,
    T::Err: std::fmt::Display,
{
    value
        .parse::<T>()
        .map_err(|err| format!("line {line_no}: invalid number `{value}` for `{key_path}`: {err}"))
}

fn parse_float(value: &str, key_path: &str, line_no: usize) -> Result<f64, String> {
    let parsed = value
        .parse::<f64>()
        .map_err(|err| format!("line {line_no}: invalid number `{value}` for `{key_path}`: {err}"))?;
    if !parsed.is_finite() {
        return Err(format!(
            "line {line_no}: non-finite number `{value}` for `{key_path}`"
        ));
    }
    Ok(parsed)
}

fn apply_setting(
    cfg: &mut BeetrootConfig,
    sections: &[(usize, String)],
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    let path: Vec<&str> = sections.iter().map(|(_, s)| s.as_str()).collect();
    match path.as_slice() {
        ["networking"] => apply_networking(&mut cfg.networking, key, value, line_no),
        ["entity-lod", "players"] => apply_lod_tier(
            &mut cfg.entity_lod.players,
            "entity-lod.players",
            key,
            value,
            line_no,
        ),
        ["entity-lod", "mobs"] => apply_lod_tier(
            &mut cfg.entity_lod.mobs,
            "entity-lod.mobs",
            key,
            value,
            line_no,
        ),
        ["entity-lod", "crowd"] => apply_crowd_lod(&mut cfg.entity_lod.crowd, key, value, line_no),
        ["entity-activation-range"] => {
            apply_entity_activation_range(&mut cfg.entity_activation_range, key, value, line_no)
        }
        ["dynamic-activation"] => {
            apply_dynamic_activation(&mut cfg.dynamic_activation, key, value, line_no)
        }
        ["entity-tick"] => apply_entity_tick(&mut cfg.entity_tick, key, value, line_no),
        ["world"] => apply_world(&mut cfg.world, key, value, line_no),
        ["spawning"] => apply_spawning(&mut cfg.spawning, key, value, line_no),
        ["spawning", "mob-caps"] => apply_mob_cap(&mut cfg.spawning.mob_caps, key, value, line_no),
        ["voice-chat"] => apply_voice_chat(&mut cfg.voice_chat, key, value, line_no),
        _ => Ok(()),
    }
}

fn apply_networking(
    cfg: &mut BeetrootNetworkingConfig,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    match key {
        "max-pending-movement-kb" => {
            cfg.max_pending_movement_kb =
                parse_int(value, "networking.max-pending-movement-kb", line_no)?;
        }
        "max-pending-chunk-kb" => {
            cfg.max_pending_chunk_kb =
                parse_int(value, "networking.max-pending-chunk-kb", line_no)?;
        }
        "max-chunk-send-mb-per-sec" => {
            cfg.max_chunk_send_mb_per_sec =
                parse_int(value, "networking.max-chunk-send-mb-per-sec", line_no)?;
        }
        "max-sounds-per-player-per-tick" => {
            cfg.max_sounds_per_player_per_tick =
                parse_int(value, "networking.max-sounds-per-player-per-tick", line_no)?;
        }
        "suppress-micro-push-velocity" => {
            cfg.suppress_micro_push_velocity =
                parse_bool(value, "networking.suppress-micro-push-velocity", line_no)?;
        }
        _ => {}
    }
    Ok(())
}

fn apply_lod_tier(
    tier: &mut LodTierConfig,
    prefix: &str,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    let full_key = format!("{prefix}.{key}");
    match key {
        "enabled" => tier.enabled = parse_bool(value, &full_key, line_no)?,
        "full-interval-ticks" => tier.full_interval_ticks = parse_int(value, &full_key, line_no)?,
        "half-interval-ticks" => tier.half_interval_ticks = parse_int(value, &full_key, line_no)?,
        "quarter-interval-ticks" => {
            tier.quarter_interval_ticks = parse_int(value, &full_key, line_no)?;
        }
        "full-chunks" => tier.full_chunks = parse_int(value, &full_key, line_no)?,
        "half-chunks" => tier.half_chunks = parse_int(value, &full_key, line_no)?,
        "quarter-chunks" => tier.quarter_chunks = parse_int(value, &full_key, line_no)?,
        "hide-chunks" => tier.hide_chunks = parse_int(value, &full_key, line_no)?,
        _ => {}
    }
    Ok(())
}

fn apply_crowd_lod(
    cfg: &mut CrowdLodConfig,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    let full_key = format!("entity-lod.crowd.{key}");
    match key {
        "enabled" => cfg.enabled = parse_bool(value, &full_key, line_no)?,
        "full-max-players" => cfg.full_max_players = parse_int(value, &full_key, line_no)?,
        "half-max-players" => cfg.half_max_players = parse_int(value, &full_key, line_no)?,
        "crowd-interval-ticks" => cfg.crowd_interval_ticks = parse_int(value, &full_key, line_no)?,
        "max-visible-players" => cfg.max_visible_players = parse_int(value, &full_key, line_no)?,
        "cutoff-update-interval-ticks" => {
            cfg.cutoff_update_interval_ticks = parse_int(value, &full_key, line_no)?;
        }
        "visibility-update-interval-ticks" => {
            cfg.visibility_update_interval_ticks = parse_int(value, &full_key, line_no)?;
        }
        _ => {}
    }
    Ok(())
}

fn apply_dynamic_activation(
    cfg: &mut DynamicActivationConfig,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    let full_key = format!("dynamic-activation.{key}");
    match key {
        "enabled" => cfg.enabled = parse_bool(value, &full_key, line_no)?,
        "start-distance" => cfg.start_distance = parse_int(value, &full_key, line_no)?,
        "max-tick-freq" => cfg.max_tick_freq = parse_int(value, &full_key, line_no)?,
        "activation-dist-mod" => cfg.activation_dist_mod = parse_int(value, &full_key, line_no)?,
        _ => {}
    }
    Ok(())
}

fn apply_entity_tick(
    cfg: &mut EntityTickConfig,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    let full_key = format!("entity-tick.{key}");
    match key {
        "fast-parallel-regions" => {
            cfg.fast_parallel_regions = parse_bool(value, &full_key, line_no)?;
        }
        "max-entity-collisions" => {
            cfg.max_entity_collisions = parse_int(value, &full_key, line_no)?;
        }
        _ => {}
    }
    Ok(())
}

fn apply_world(
    cfg: &mut BeetrootWorldConfig,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    let full_key = format!("world.{key}");
    if key == "max-scheduled-ticks-per-tick" {
        cfg.max_scheduled_ticks_per_tick = parse_int(value, &full_key, line_no)?;
    }
    Ok(())
}

fn apply_entity_activation_range(
    cfg: &mut EntityActivationRangeConfig,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    let full_key = format!("entity-activation-range.{key}");
    match key {
        "enabled" => cfg.enabled = parse_bool(value, &full_key, line_no)?,
        "monsters" => cfg.monsters = parse_int(value, &full_key, line_no)?,
        "animals" => cfg.animals = parse_int(value, &full_key, line_no)?,
        "raiders" => cfg.raiders = parse_int(value, &full_key, line_no)?,
        "water" => cfg.water = parse_int(value, &full_key, line_no)?,
        "villagers" => cfg.villagers = parse_int(value, &full_key, line_no)?,
        "flying-monsters" => cfg.flying_monsters = parse_int(value, &full_key, line_no)?,
        "misc" => cfg.misc = parse_int(value, &full_key, line_no)?,
        "wake-up-inactive-interval-ticks" => {
            cfg.wake_up_inactive_interval_ticks = parse_int(value, &full_key, line_no)?;
        }
        _ => {}
    }
    Ok(())
}

fn apply_spawning(
    cfg: &mut BeetrootSpawningConfig,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    match key {
        "per-player-mob-spawns" => {
            cfg.per_player_mob_spawns =
                parse_bool(value, "spawning.per-player-mob-spawns", line_no)?;
        }
        "ticks-per-monster-spawns" => {
            cfg.ticks_per_monster_spawns =
                parse_int(value, "spawning.ticks-per-monster-spawns", line_no)?;
        }
        "ticks-per-animal-spawns" => {
            cfg.ticks_per_animal_spawns =
                parse_int(value, "spawning.ticks-per-animal-spawns", line_no)?;
        }
        "ticks-per-ambient-spawns" => {
            cfg.ticks_per_ambient_spawns =
                parse_int(value, "spawning.ticks-per-ambient-spawns", line_no)?;
        }
        "ticks-per-water-spawns" => {
            cfg.ticks_per_water_spawns =
                parse_int(value, "spawning.ticks-per-water-spawns", line_no)?;
        }
        "ticks-per-water-ambient-spawns" => {
            cfg.ticks_per_water_ambient_spawns =
                parse_int(value, "spawning.ticks-per-water-ambient-spawns", line_no)?;
        }
        "ticks-per-underground-water-spawns" => {
            cfg.ticks_per_underground_water_spawns =
                parse_int(value, "spawning.ticks-per-underground-water-spawns", line_no)?;
        }
        "ticks-per-axolotl-spawns" => {
            cfg.ticks_per_axolotl_spawns =
                parse_int(value, "spawning.ticks-per-axolotl-spawns", line_no)?;
        }
        "max-spawn-chunks-per-tick" => {
            cfg.max_spawn_chunks_per_tick =
                parse_int(value, "spawning.max-spawn-chunks-per-tick", line_no)?;
        }
        _ => {}
    }
    Ok(())
}

fn apply_mob_cap(
    caps: &mut MobCapsConfig,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    let full_key = format!("spawning.mob-caps.{key}");
    match key {
        "monster" => caps.monster = parse_int(value, &full_key, line_no)?,
        "creature" => caps.creature = parse_int(value, &full_key, line_no)?,
        "ambient" => caps.ambient = parse_int(value, &full_key, line_no)?,
        "axolotls" => caps.axolotls = parse_int(value, &full_key, line_no)?,
        "underground-water-creature" => {
            caps.underground_water_creature = parse_int(value, &full_key, line_no)?;
        }
        "water-creature" => caps.water_creature = parse_int(value, &full_key, line_no)?,
        "water-ambient" => caps.water_ambient = parse_int(value, &full_key, line_no)?,
        _ => {}
    }
    Ok(())
}

fn apply_voice_chat(
    cfg: &mut BeetrootVoiceChatConfig,
    key: &str,
    value: &str,
    line_no: usize,
) -> Result<(), String> {
    let full_key = format!("voice-chat.{key}");
    match key {
        "enabled" => cfg.enabled = parse_bool(value, &full_key, line_no)?,
        "port" => cfg.port = parse_int(value, &full_key, line_no)?,
        "bind-address" => cfg.bind_address = value.to_string(),
        "voice-host" => cfg.voice_host = value.to_string(),
        "max-voice-distance" => cfg.max_voice_distance = parse_float(value, &full_key, line_no)?,
        "whisper-distance" => cfg.whisper_distance = parse_float(value, &full_key, line_no)?,
        "broadcast-range" => cfg.broadcast_range = parse_float(value, &full_key, line_no)?,
        "codec" => cfg.codec = value.to_string(),
        "mtu-size" => cfg.mtu_size = parse_int(value, &full_key, line_no)?,
        "keep-alive-ms" => cfg.keep_alive_ms = parse_int(value, &full_key, line_no)?,
        "groups-enabled" => cfg.groups_enabled = parse_bool(value, &full_key, line_no)?,
        "allow-recording" => cfg.allow_recording = parse_bool(value, &full_key, line_no)?,
        "spectator-interaction" => {
            cfg.spectator_interaction = parse_bool(value, &full_key, line_no)?;
        }
        "spectator-player-possession" => {
            cfg.spectator_player_possession = parse_bool(value, &full_key, line_no)?;
        }
        "force-voice-chat" => cfg.force_voice_chat = parse_bool(value, &full_key, line_no)?,
        "login-timeout-ms" => cfg.login_timeout_ms = parse_int(value, &full_key, line_no)?,
        "allow-pings" => cfg.allow_pings = parse_bool(value, &full_key, line_no)?,
        "backwards-compatibility" => {
            cfg.backwards_compatibility = parse_bool(value, &full_key, line_no)?;
        }
        "worker-threads" => cfg.worker_threads = parse_int(value, &full_key, line_no)?,
        "udp-rate-limit-per-sec" => {
            cfg.udp_rate_limit_per_sec = parse_int(value, &full_key, line_no)?;
        }
        "tcp-rate-limit-per-sec" => {
            cfg.tcp_rate_limit_per_sec = parse_int(value, &full_key, line_no)?;
        }
        "crowd-scaling-enabled" => {
            cfg.crowd_scaling_enabled = parse_bool(value, &full_key, line_no)?;
        }
        "crowd-start-listeners" => {
            cfg.crowd_start_listeners = parse_int(value, &full_key, line_no)?;
        }
        "crowd-min-distance" => cfg.crowd_min_distance = parse_float(value, &full_key, line_no)?,
        "crowd-max-listeners" => cfg.crowd_max_listeners = parse_int(value, &full_key, line_no)?,
        _ => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{BeetrootConfig, load_or_create_at, parse_yaml};

    #[test]
    fn default_yaml_round_trips() {
        let default = BeetrootConfig::default();
        let yaml = default.to_yaml();
        let parsed = parse_yaml(&yaml).unwrap();
        assert_eq!(parsed, default);
    }

    #[test]
    #[expect(clippy::too_many_lines)]
    fn partial_override_and_unknown_keys() {
        let yaml = r#"
# Custom overrides
unknown-top:
  ignored: 123

networking:
  max-pending-movement-kb: "2048" # inline comment
  max_pending_chunk_kb: 4096
  max-chunk-send-mb-per-sec: 50
  max-sounds-per-player-per-tick: 12
  extra-flag: true

entity-lod:
  players:
    full-chunks: 4
    enabled: false
  mobs:
    hide_chunks: 10
    unknown_field: 'hello # not a comment'
  crowd:
    enabled: false
    full-max-players: 32
    half_max_players: 96
    crowd-interval-ticks: 12

entity-activation-range:
  enabled: false
  monsters: 40
  flying_monsters: 36
  wake_up_inactive_interval_ticks: 40

dynamic-activation:
  enabled: false
  start-distance: 16
  max-tick-freq: 15
  activation_dist_mod: 8

entity-tick:
  fast_parallel_regions: false
  max_entity_collisions: 4

world:
  max_scheduled_ticks_per_tick: 4096

spawning:
  per-player-mob-spawns: false
  ticks_per_monster_spawns: 4
  ticks-per-animal-spawns: 200
  ticks_per_ambient_spawns: 20
  ticks-per-water-spawns: 30
  ticks_per_water_ambient_spawns: 50
  ticks-per-underground-water-spawns: 60
  ticks_per_axolotl_spawns: 80
  max-spawn-chunks-per-tick: 1024
  mob-caps:
    monster: 50
    underground_water_creature: 4
    future-category: 99

voice-chat:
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
  crowd-scaling-enabled: false
  crowd-start-listeners: 20
  crowd-min-distance: 8.5
  crowd-max-listeners: 64
"#;
        let cfg = parse_yaml(yaml).unwrap();
        let default = BeetrootConfig::default();
        assert_eq!(cfg.networking.max_pending_movement_kb, 2048);
        assert_eq!(cfg.networking.max_pending_chunk_kb, 4096);
        assert_eq!(cfg.networking.max_chunk_send_mb_per_sec, 50);
        assert_eq!(cfg.networking.max_sounds_per_player_per_tick, 12);
        assert_eq!(
            cfg.networking.suppress_micro_push_velocity,
            default.networking.suppress_micro_push_velocity
        );
        assert!(!cfg.entity_lod.players.enabled);
        assert_eq!(cfg.entity_lod.players.full_chunks, 4);
        assert_eq!(
            cfg.entity_lod.players.half_chunks,
            default.entity_lod.players.half_chunks
        );
        assert_eq!(cfg.entity_lod.mobs.hide_chunks, 10);
        assert!(!cfg.entity_lod.crowd.enabled);
        assert_eq!(cfg.entity_lod.crowd.full_max_players, 32);
        assert_eq!(cfg.entity_lod.crowd.half_max_players, 96);
        assert_eq!(cfg.entity_lod.crowd.crowd_interval_ticks, 12);
        assert!(!cfg.entity_activation_range.enabled);
        assert_eq!(cfg.entity_activation_range.monsters, 40);
        assert_eq!(cfg.entity_activation_range.flying_monsters, 36);
        assert_eq!(
            cfg.entity_activation_range.wake_up_inactive_interval_ticks,
            40
        );
        assert_eq!(
            cfg.entity_activation_range.animals,
            default.entity_activation_range.animals
        );
        assert!(!cfg.dynamic_activation.enabled);
        assert_eq!(cfg.dynamic_activation.start_distance, 16);
        assert_eq!(cfg.dynamic_activation.max_tick_freq, 15);
        assert_eq!(cfg.dynamic_activation.activation_dist_mod, 8);
        assert!(default.entity_tick.fast_parallel_regions);
        assert!(!cfg.entity_tick.fast_parallel_regions);
        assert_eq!(default.entity_tick.max_entity_collisions, 8);
        assert_eq!(cfg.entity_tick.max_entity_collisions, 4);
        assert_eq!(default.world.max_scheduled_ticks_per_tick, 2048);
        assert_eq!(cfg.world.max_scheduled_ticks_per_tick, 4096);
        assert_eq!(default.networking.max_pending_movement_kb, 512);
        assert_eq!(default.networking.max_pending_chunk_kb, 1024);
        assert_eq!(default.networking.max_chunk_send_mb_per_sec, 25);
        assert_eq!(default.networking.max_sounds_per_player_per_tick, 4);
        assert_eq!(default.entity_lod.crowd.full_max_players, 80);
        assert_eq!(default.entity_lod.crowd.half_max_players, 200);
        assert_eq!(default.entity_lod.crowd.crowd_interval_ticks, 8);
        assert_eq!(default.spawning.ticks_per_ambient_spawns, 40);
        assert_eq!(default.spawning.ticks_per_water_spawns, 40);
        assert_eq!(default.spawning.ticks_per_water_ambient_spawns, 40);
        assert_eq!(default.spawning.ticks_per_underground_water_spawns, 40);
        assert_eq!(default.spawning.ticks_per_axolotl_spawns, 40);
        assert_eq!(default.spawning.max_spawn_chunks_per_tick, 512);
        assert!(!cfg.spawning.per_player_mob_spawns);
        assert_eq!(cfg.spawning.ticks_per_monster_spawns, 4);
        assert_eq!(cfg.spawning.ticks_per_animal_spawns, 200);
        assert_eq!(cfg.spawning.ticks_per_ambient_spawns, 20);
        assert_eq!(cfg.spawning.ticks_per_water_spawns, 30);
        assert_eq!(cfg.spawning.ticks_per_water_ambient_spawns, 50);
        assert_eq!(cfg.spawning.ticks_per_underground_water_spawns, 60);
        assert_eq!(cfg.spawning.ticks_per_axolotl_spawns, 80);
        assert_eq!(cfg.spawning.max_spawn_chunks_per_tick, 1024);
        assert_eq!(cfg.spawning.mob_caps.monster, 50);
        assert_eq!(cfg.spawning.mob_caps.underground_water_creature, 4);
        assert_eq!(
            cfg.spawning.mob_caps.water_ambient,
            default.spawning.mob_caps.water_ambient
        );
        assert!(default.voice_chat.enabled);
        assert!(!cfg.voice_chat.enabled);
        assert_eq!(cfg.voice_chat.port, 25570);
        assert_eq!(cfg.voice_chat.bind_address, "127.0.0.1");
        assert_eq!(cfg.voice_chat.voice_host, "voice.example.com:25570");
        assert_eq!(cfg.voice_chat.max_voice_distance, 64.5);
        assert_eq!(cfg.voice_chat.whisper_distance, 16.0);
        assert_eq!(cfg.voice_chat.broadcast_range, 80.0);
        assert_eq!(cfg.voice_chat.codec, "restricted_lowdelay");
        assert_eq!(cfg.voice_chat.mtu_size, 1024);
        assert_eq!(cfg.voice_chat.keep_alive_ms, 1500);
        assert!(!cfg.voice_chat.groups_enabled);
        assert!(!cfg.voice_chat.allow_recording);
        assert!(cfg.voice_chat.spectator_interaction);
        assert!(cfg.voice_chat.spectator_player_possession);
        assert!(cfg.voice_chat.force_voice_chat);
        assert_eq!(cfg.voice_chat.login_timeout_ms, 5000);
        assert!(!cfg.voice_chat.allow_pings);
        assert!(!cfg.voice_chat.backwards_compatibility);
        assert_eq!(cfg.voice_chat.worker_threads, 4);
        assert_eq!(cfg.voice_chat.udp_rate_limit_per_sec, 500);
        assert_eq!(cfg.voice_chat.tcp_rate_limit_per_sec, 32);
        assert!(!cfg.voice_chat.crowd_scaling_enabled);
        assert_eq!(cfg.voice_chat.crowd_start_listeners, 20);
        assert_eq!(cfg.voice_chat.crowd_min_distance, 8.5);
        assert_eq!(cfg.voice_chat.crowd_max_listeners, 64);
    }

    #[test]
    fn invalid_values_return_helpful_errors() {
        let err = parse_yaml("networking:\n  max-pending-movement-kb: nope\n").unwrap_err();
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("max-pending-movement-kb"), "{err}");

        let err = parse_yaml("spawning:\n  per-player-mob-spawns: maybe\n").unwrap_err();
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("boolean"), "{err}");

        let err = parse_yaml("entity-activation-range:\n  monsters: bad\n").unwrap_err();
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("entity-activation-range.monsters"), "{err}");

        let err = parse_yaml("world:\n  max-scheduled-ticks-per-tick: nope\n").unwrap_err();
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("world.max-scheduled-ticks-per-tick"), "{err}");

        let err = parse_yaml("voice-chat:\n  max-voice-distance: NaN\n").unwrap_err();
        assert!(err.contains("line 2"), "{err}");
        assert!(err.contains("voice-chat.max-voice-distance"), "{err}");
    }

    #[test]
    fn distance_helpers_and_mob_cap_lookup() {
        let cfg = BeetrootConfig::default();
        assert_eq!(cfg.entity_lod.players.full_dist_sq(), 48.0 * 48.0);
        assert_eq!(cfg.entity_lod.players.half_dist_sq(), 96.0 * 96.0);
        assert_eq!(cfg.entity_lod.players.quarter_dist_sq(), 144.0 * 144.0);
        assert_eq!(cfg.spawning.mob_caps.cap_for_category_name("monster", 70), 35);
        assert_eq!(
            cfg.spawning.mob_caps.cap_for_category_name("misc", 999),
            999
        );
        assert_eq!(
            cfg.entity_activation_range.range_for_category("monster"),
            32
        );
        assert_eq!(
            cfg.entity_activation_range.range_for_category("creature"),
            24
        );
        assert_eq!(
            cfg.entity_activation_range
                .range_for_category("water_creature"),
            16
        );
        assert_eq!(
            cfg.entity_activation_range
                .range_for_category("water_ambient"),
            16
        );
        assert_eq!(
            cfg.entity_activation_range
                .range_for_category("underground_water_creature"),
            16
        );
        assert_eq!(
            cfg.entity_activation_range.range_for_category("axolotls"),
            16
        );
        assert_eq!(
            cfg.entity_activation_range.range_for_category("ambient"),
            16
        );
        assert_eq!(
            cfg.entity_activation_range.range_for_category("unknown"),
            16
        );
        assert_eq!(cfg.world.effective_max_scheduled_ticks(), 2048);
        assert_eq!(
            super::BeetrootWorldConfig {
                max_scheduled_ticks_per_tick: 0
            }
            .effective_max_scheduled_ticks(),
            65_536
        );
        assert_eq!(
            super::BeetrootWorldConfig {
                max_scheduled_ticks_per_tick: 100_000
            }
            .effective_max_scheduled_ticks(),
            65_536
        );
        assert_eq!(
            super::BeetrootWorldConfig {
                max_scheduled_ticks_per_tick: 1024
            }
            .effective_max_scheduled_ticks(),
            1024
        );

        let mut vc = super::BeetrootVoiceChatConfig::default();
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
    fn load_or_create_writes_default_and_reloads_edits() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("beetroot.yml");
        assert!(!path.exists());

        let initial = load_or_create_at(&path).unwrap();
        assert!(path.exists());
        assert_eq!(initial, BeetrootConfig::default());

        let custom = BeetrootConfig {
            networking: super::BeetrootNetworkingConfig {
                max_pending_movement_kb: 256,
                max_pending_chunk_kb: 1536,
                max_chunk_send_mb_per_sec: 20,
                max_sounds_per_player_per_tick: 6,
                ..super::BeetrootNetworkingConfig::default()
            },
            entity_lod: super::BeetrootEntityLodConfig {
                crowd: super::CrowdLodConfig {
                    full_max_players: 16,
                    half_max_players: 48,
                    crowd_interval_ticks: 20,
                    max_visible_players: 300,
                    cutoff_update_interval_ticks: 10,
                    visibility_update_interval_ticks: 5,
                    ..super::CrowdLodConfig::default()
                },
                ..super::BeetrootEntityLodConfig::default()
            },
            entity_activation_range: super::EntityActivationRangeConfig {
                monsters: 48,
                wake_up_inactive_interval_ticks: 10,
                ..super::EntityActivationRangeConfig::default()
            },
            dynamic_activation: super::DynamicActivationConfig {
                start_distance: 20,
                max_tick_freq: 10,
                activation_dist_mod: 5,
                ..super::DynamicActivationConfig::default()
            },
            entity_tick: super::EntityTickConfig {
                fast_parallel_regions: false,
                max_entity_collisions: 16,
            },
            world: super::BeetrootWorldConfig {
                max_scheduled_ticks_per_tick: 1024,
            },
            spawning: super::BeetrootSpawningConfig {
                ticks_per_monster_spawns: 5,
                ticks_per_ambient_spawns: 25,
                ticks_per_water_spawns: 35,
                ticks_per_water_ambient_spawns: 45,
                ticks_per_underground_water_spawns: 55,
                ticks_per_axolotl_spawns: 65,
                max_spawn_chunks_per_tick: 256,
                mob_caps: super::MobCapsConfig {
                    monster: 20,
                    ..super::MobCapsConfig::default()
                },
                ..super::BeetrootSpawningConfig::default()
            },
            voice_chat: super::BeetrootVoiceChatConfig {
                port: 24455,
                voice_host: "mc.example.com".to_string(),
                codec: "audio".to_string(),
                ..super::BeetrootVoiceChatConfig::default()
            },
        };
        std::fs::write(&path, custom.to_yaml()).unwrap();

        let reloaded = load_or_create_at(&path).unwrap();
        assert_eq!(reloaded, custom);
    }
}
