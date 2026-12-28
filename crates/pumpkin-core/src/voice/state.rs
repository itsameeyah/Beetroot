//! Lock-free state management and immutable spatial grid snapshots for the
//! built-in Simple Voice Chat server.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, PoisonError, RwLock};
use std::time::{SystemTime, UNIX_EPOCH};

use arc_swap::ArcSwap;
use dashmap::{DashMap, DashSet};
use pumpkin_util::permission::{Permission, PermissionDefault, PermissionLvl};
use ring::rand::{SecureRandom, SystemRandom};
use rustc_hash::{FxBuildHasher, FxHashMap};
use uuid::Uuid;
use xxhash_rust::xxh64::xxh64;

use crate::server::Server;

use super::crypto::VoiceCipher;
use super::protocol::{
    ClientGroupWire, GroupType, MAX_CATEGORY_ID_LEN, MAX_GROUP_NAME_LEN, MAX_GROUP_PASSWORD_LEN,
    PlayerVoiceStateWire, ProtocolVersion, VolumeCategoryWire,
};

/// Horizontal grid cell size in blocks for the per-dimension spatial index.
pub const VOICE_CELL_SIZE: f64 = 32.0;

/// Permission node controlling whether a player can transmit microphone audio.
pub const PERM_SPEAK: &str = "voicechat.speak";

/// Permission node controlling whether a player can receive voice audio.
pub const PERM_LISTEN: &str = "voicechat.listen";

/// Permission node controlling whether a player can create or join voice groups.
pub const PERM_GROUPS: &str = "voicechat.groups";

/// Burst window duration in seconds for lock-free token-bucket rate limiters.
pub const RATE_LIMIT_BURST_SECS: u64 = 5;

/// Fixed-point scale factor (milli-tokens per token) for smooth rate limiting.
const TOKEN_SCALE: u64 = 1000;

/// Returns the current Unix epoch timestamp in milliseconds.
#[must_use]
pub fn unix_time_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Computes a compact, stable 64-bit key for a dimension name.
#[must_use]
pub fn dimension_key(minecraft_name: &str) -> u64 {
    xxh64(minecraft_name.as_bytes(), 0)
}

/// Registers default voice chat permissions (`Allow` for everyone) if absent.
pub fn register_default_permissions(server: &Server) {
    let nodes = [
        (PERM_SPEAK, "Allows speaking in built-in voice chat"),
        (PERM_LISTEN, "Allows listening in built-in voice chat"),
        (PERM_GROUPS, "Allows creating and joining voice chat groups"),
    ];
    for (node, desc) in nodes {
        let _ = server
            .permission_manager
            .register_permission(Permission::new(node, desc, PermissionDefault::Allow));
    }
}

/// Checks a voice chat permission node, defaulting to `true` when the node has
/// not been registered or explicitly denied for the player.
#[must_use]
pub fn has_voice_permission(
    server: &Server,
    player_uuid: Uuid,
    level: PermissionLvl,
    node: &str,
) -> bool {
    if server.permission_manager.has_registered_permission(node) {
        server
            .permission_manager
            .has_permission(&player_uuid, node, level)
    } else {
        server
            .permission_manager
            .has_permission_set(&player_uuid, node)
            .unwrap_or(true)
    }
}

/// Validates a voice group display name (1..=24 UTF-16 code units, no control
/// chars, and no leading whitespace).
#[must_use]
pub fn is_valid_group_name(name: &str) -> bool {
    let utf16_len = name.encode_utf16().count();
    (1..=MAX_GROUP_NAME_LEN).contains(&utf16_len)
        && !name.chars().any(char::is_control)
        && !name.chars().next().is_some_and(char::is_whitespace)
}

/// Validates a voice group password (1..=256 UTF-16 code units, no control chars).
#[must_use]
pub fn is_valid_group_password(password: &str) -> bool {
    let utf16_len = password.encode_utf16().count();
    (1..=MAX_GROUP_PASSWORD_LEN).contains(&utf16_len) && !password.chars().any(char::is_control)
}

/// Validates a volume category identifier (`1..=16` lowercase ASCII letters or `_`).
#[must_use]
pub fn is_valid_category_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_CATEGORY_ID_LEN
        && id.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

/// Lock-free atomic token-bucket rate limiter with a 5-second burst window.
///
/// Tokens are tracked in milli-tokens (`TOKEN_SCALE = 1000`), so
/// `elapsed_ms * rate_per_sec` gives the exact milli-token refill with zero
/// division or floating-point math.
#[derive(Debug)]
pub struct RateLimiter {
    tokens: AtomicU64,
    last_refill_ms: AtomicU64,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiter {
    /// Creates an uninitialized limiter that fills to the full burst window on
    /// its first check.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            tokens: AtomicU64::new(0),
            last_refill_ms: AtomicU64::new(0),
        }
    }

    /// Attempts to consume one unit at `rate_per_sec`. A rate of `0` disables
    /// limiting and always returns `true`.
    pub fn try_consume(&self, rate_per_sec: u32) -> bool {
        if rate_per_sec == 0 {
            return true;
        }
        let now = unix_time_ms();
        let rate = u64::from(rate_per_sec);
        let max_tokens = rate
            .saturating_mul(TOKEN_SCALE)
            .saturating_mul(RATE_LIMIT_BURST_SECS);

        let last = self.last_refill_ms.load(Ordering::Relaxed);
        if last == 0 {
            if self
                .last_refill_ms
                .compare_exchange(0, now, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                self.tokens.store(max_tokens, Ordering::Relaxed);
            }
        } else if now > last {
            let added = (now - last).saturating_mul(rate);
            if added > 0
                && self
                    .last_refill_ms
                    .compare_exchange(last, now, Ordering::Relaxed, Ordering::Relaxed)
                    .is_ok()
            {
                let _ = self
                    .tokens
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                        Some(cur.saturating_add(added).min(max_tokens))
                    });
            }
        }

        self.tokens
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
                cur.checked_sub(TOKEN_SCALE)
            })
            .is_ok()
    }
}

/// Summary view of a voice chat group safe to share across commands and APIs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VoiceGroupSummary {
    /// Group UUID.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Whether a password is required to join.
    pub has_password: bool,
    /// Isolation mode.
    pub group_type: GroupType,
}

/// Server-side voice chat group record.
#[derive(Debug, Clone)]
pub struct VoiceGroup {
    /// Group UUID.
    pub id: Uuid,
    /// Display name.
    pub name: String,
    /// Optional password protecting group joins.
    pub password: Option<String>,
    /// Whether the group remains registered when empty.
    pub persistent: bool,
    /// Whether the group is hidden from client UI lists.
    pub hidden: bool,
    /// Isolation mode.
    pub group_type: GroupType,
}

impl VoiceGroup {
    /// Converts this group to its clientbound wire representation.
    #[must_use]
    pub fn to_wire(&self) -> ClientGroupWire {
        ClientGroupWire {
            id: self.id,
            name: self.name.clone(),
            has_password: self.password.is_some(),
            persistent: self.persistent,
            hidden: self.hidden,
            group_type: self.group_type,
        }
    }

    /// Converts this group to a lightweight public summary.
    #[must_use]
    pub fn to_summary(&self) -> VoiceGroupSummary {
        VoiceGroupSummary {
            id: self.id,
            name: self.name.clone(),
            has_password: self.password.is_some(),
            group_type: self.group_type,
        }
    }
}

/// Active or pending UDP voice connection for a single player.
#[derive(Debug)]
pub struct VoiceConnection {
    /// Owning Minecraft player UUID.
    pub player_uuid: Uuid,
    /// Random per-session connection identifier (used as outer UUID in v21).
    pub connection_id: Uuid,
    /// Negotiated Simple Voice Chat protocol version.
    pub compat_version: ProtocolVersion,
    /// Pre-expanded AES-128-GCM cipher for this session.
    pub cipher: VoiceCipher,
    addr: RwLock<Option<SocketAddr>>,
    /// Whether the UDP `Authenticate` packet has been accepted.
    pub authenticated: AtomicBool,
    /// Whether the UDP `ConnectionCheck` handshake has completed.
    pub connected: AtomicBool,
    /// Timestamp (Unix ms) of the last keep-alive/activity received from the client.
    pub last_keep_alive_ms: AtomicU64,
    /// Timestamp (Unix ms) when the server last transmitted a keep-alive packet.
    pub last_sent_keep_alive_ms: AtomicU64,
    /// Lock-free UDP ingress rate limiter.
    pub udp_limiter: RateLimiter,
}

impl VoiceConnection {
    /// Creates a new unauthenticated voice connection with a fresh AES-128 secret.
    #[must_use]
    pub fn new(player_uuid: Uuid, connection_id: Uuid, compat_version: ProtocolVersion) -> Self {
        let now = unix_time_ms();
        Self {
            player_uuid,
            connection_id,
            compat_version,
            cipher: VoiceCipher::generate(),
            addr: RwLock::new(None),
            authenticated: AtomicBool::new(false),
            connected: AtomicBool::new(false),
            last_keep_alive_ms: AtomicU64::new(now),
            last_sent_keep_alive_ms: AtomicU64::new(now),
            udp_limiter: RateLimiter::new(),
        }
    }

    /// Returns the client's verified UDP socket address, if known.
    #[must_use]
    pub fn addr(&self) -> Option<SocketAddr> {
        *self.addr.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Updates the client's UDP socket address.
    pub fn set_addr(&self, addr: SocketAddr) {
        *self.addr.write().unwrap_or_else(PoisonError::into_inner) = Some(addr);
    }

    /// Sets the client's UDP socket address only if it is not yet recorded.
    pub fn set_addr_if_none(&self, addr: SocketAddr) {
        let mut guard = self.addr.write().unwrap_or_else(PoisonError::into_inner);
        if guard.is_none() {
            *guard = Some(addr);
        }
    }
}

/// Server-tracked voice state for a single online player.
#[derive(Debug, Clone)]
pub struct PlayerVoiceState {
    /// Player UUID.
    pub uuid: Uuid,
    /// Player account name.
    pub name: String,
    /// Player muted their own microphone.
    pub muted: bool,
    /// Server force-muted this player.
    pub force_muted: bool,
    /// Player disabled voice chat.
    pub disabled: bool,
    /// Server force-disabled voice chat for this player.
    pub force_disabled: bool,
    /// Player does not currently have an active UDP voice connection.
    pub disconnected: bool,
    /// Current voice group UUID, if any.
    pub group: Option<Uuid>,
}

impl PlayerVoiceState {
    /// Creates an initial disconnected state for a newly joined player.
    #[must_use]
    pub const fn new(uuid: Uuid, name: String) -> Self {
        Self {
            uuid,
            name,
            muted: false,
            force_muted: false,
            disabled: false,
            force_disabled: false,
            disconnected: true,
            group: None,
        }
    }

    /// Converts this state into its wire packet representation.
    #[must_use]
    pub fn to_wire(&self) -> PlayerVoiceStateWire {
        PlayerVoiceStateWire {
            muted: self.muted,
            force_muted: self.force_muted,
            disabled: self.disabled,
            force_disabled: self.force_disabled,
            disconnected: self.disconnected,
            uuid: self.uuid,
            name: self.name.clone(),
            group: self.group,
        }
    }

    /// Returns `true` if this player is allowed to transmit voice audio.
    #[must_use]
    pub const fn can_transmit(&self) -> bool {
        !self.disconnected
            && !self.disabled
            && !self.force_disabled
            && !self.muted
            && !self.force_muted
    }

    /// Returns `true` if this player is allowed to receive voice audio.
    #[must_use]
    pub const fn can_receive(&self) -> bool {
        !self.disconnected && !self.disabled && !self.force_disabled
    }
}

/// Immutable per-player spatial and permission record captured once per tick.
#[derive(Debug, Clone, Copy)]
pub struct VoicePlayerEntry {
    /// Player UUID.
    pub uuid: Uuid,
    /// Minecraft entity ID (used for spectator possession lookup).
    pub entity_id: i32,
    /// Hashed dimension identifier.
    pub dimension_key: u64,
    /// Dimension identifier string (e.g. `"minecraft:overworld"`).
    pub dimension_name: &'static str,
    /// Feet position `[x, y, z]`.
    pub pos: [f64; 3],
    /// Eye position `[x, y + eye_height, z]`.
    pub eye_pos: [f64; 3],
    /// Whether the player is in Spectator mode.
    pub is_spectator: bool,
    /// Entity ID that a spectator's camera is currently attached to, if any.
    pub camera_target_id: Option<i32>,
    /// Cached `voicechat.speak` permission result.
    pub can_speak: bool,
    /// Cached `voicechat.listen` permission result.
    pub can_listen: bool,
}

/// Immutable per-tick spatial grid snapshot published via [`ArcSwap`].
///
/// UDP worker threads read this lock-free with zero contention against the
/// game tick thread.
#[derive(Debug, Default)]
pub struct VoiceSpatialSnapshot {
    entries: Vec<VoicePlayerEntry>,
    by_uuid: FxHashMap<Uuid, usize>,
    by_entity_id: FxHashMap<i32, usize>,
    cells: FxHashMap<(u64, i32, i32), Vec<usize>>,
}

impl VoiceSpatialSnapshot {
    /// Creates an empty snapshot with no players.
    #[must_use]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Builds a fresh immutable spatial snapshot from all currently loaded worlds.
    #[must_use]
    pub fn build(server: &Server) -> Self {
        let worlds = server.worlds.load();
        let mut entries = Vec::new();
        let mut by_uuid = FxHashMap::default();
        let mut by_entity_id = FxHashMap::default();
        let mut cells: FxHashMap<(u64, i32, i32), Vec<usize>> = FxHashMap::default();

        for world in worlds.iter() {
            let dim_key = dimension_key(world.dimension.minecraft_name);
            let players = world.players.load();
            entries.reserve(players.len());

            for player in players.iter() {
                let entity = &player.living_entity.entity;
                if entity.is_removed() {
                    continue;
                }
                let pos = entity.pos.load();
                let eye_height = entity.get_eye_height();
                let uuid = player.gameprofile.id;
                let entity_id = entity.entity_id;
                let level = player.permission_lvl.load();
                let can_speak = has_voice_permission(server, uuid, level, PERM_SPEAK);
                let can_listen = has_voice_permission(server, uuid, level, PERM_LISTEN);

                let idx = entries.len();
                entries.push(VoicePlayerEntry {
                    uuid,
                    entity_id,
                    dimension_key: dim_key,
                    dimension_name: world.dimension.minecraft_name,
                    pos: [pos.x, pos.y, pos.z],
                    eye_pos: [pos.x, pos.y + eye_height, pos.z],
                    is_spectator: player.is_spectator(),
                    camera_target_id: player.camera_target_id.load(),
                    can_speak,
                    can_listen,
                });
                by_uuid.insert(uuid, idx);
                by_entity_id.insert(entity_id, idx);

                let cx = cell_coord(pos.x);
                let cz = cell_coord(pos.z);
                cells.entry((dim_key, cx, cz)).or_default().push(idx);
            }
        }

        Self {
            entries,
            by_uuid,
            by_entity_id,
            cells,
        }
    }

    /// Returns the entry at index `idx`, if in bounds.
    #[must_use]
    pub fn entry(&self, idx: usize) -> Option<&VoicePlayerEntry> {
        self.entries.get(idx)
    }

    /// Looks up a player's spatial entry by UUID.
    #[must_use]
    pub fn get_by_uuid(&self, uuid: Uuid) -> Option<&VoicePlayerEntry> {
        self.by_uuid.get(&uuid).and_then(|&idx| self.entries.get(idx))
    }

    /// Looks up a player's spatial entry by entity ID (for spectator possession).
    #[must_use]
    pub fn get_by_entity_id(&self, entity_id: i32) -> Option<&VoicePlayerEntry> {
        self.by_entity_id
            .get(&entity_id)
            .and_then(|&idx| self.entries.get(idx))
    }

    /// Collects all players (excluding `sender`) within `radius` blocks in the
    /// same dimension as `sender`, writing `(entry_index, dist_sq)` pairs into `out`.
    pub fn collect_in_range(
        &self,
        sender: &VoicePlayerEntry,
        radius: f64,
        out: &mut Vec<(usize, f64)>,
    ) {
        out.clear();
        if !sender.pos[0].is_finite()
            || !sender.pos[2].is_finite()
            || !radius.is_finite()
            || radius <= 0.0
        {
            return;
        }
        let radius_sq = radius * radius;
        let min_cx = cell_coord(sender.pos[0] - radius);
        let max_cx = cell_coord(sender.pos[0] + radius);
        let min_cz = cell_coord(sender.pos[2] - radius);
        let max_cz = cell_coord(sender.pos[2] + radius);
        let span_x = i64::from(max_cx) - i64::from(min_cx) + 1;
        let span_z = i64::from(max_cz) - i64::from(min_cz) + 1;

        if span_x <= 0 || span_z <= 0 || span_x.saturating_mul(span_z) > self.entries.len() as i64 {
            for (idx, entry) in self.entries.iter().enumerate() {
                if entry.dimension_key != sender.dimension_key || entry.uuid == sender.uuid {
                    continue;
                }
                let dx = entry.pos[0] - sender.pos[0];
                let dy = entry.pos[1] - sender.pos[1];
                let dz = entry.pos[2] - sender.pos[2];
                let dist_sq = dx * dx + dy * dy + dz * dz;
                if dist_sq <= radius_sq {
                    out.push((idx, dist_sq));
                }
            }
            return;
        }

        for cx in min_cx..=max_cx {
            for cz in min_cz..=max_cz {
                let Some(bucket) = self.cells.get(&(sender.dimension_key, cx, cz)) else {
                    continue;
                };
                for &idx in bucket {
                    let Some(entry) = self.entries.get(idx) else {
                        continue;
                    };
                    if entry.uuid == sender.uuid {
                        continue;
                    }
                    let dx = entry.pos[0] - sender.pos[0];
                    let dy = entry.pos[1] - sender.pos[1];
                    let dz = entry.pos[2] - sender.pos[2];
                    let dist_sq = dx * dx + dy * dy + dz * dz;
                    if dist_sq <= radius_sq {
                        out.push((idx, dist_sq));
                    }
                }
            }
        }
    }
}

#[inline]
fn cell_coord(coord: f64) -> i32 {
    (coord / VOICE_CELL_SIZE).floor() as i32
}

/// In-flight `/voicechat test` UDP ping probe metadata.
#[derive(Debug, Clone, Copy)]
pub struct PendingPing {
    /// Player who initiated the ping test.
    pub requester_uuid: Uuid,
    /// Target player whose UDP path is being tested.
    pub target_uuid: Uuid,
    /// Timestamp (Unix ms) when the ping was sent.
    pub sent_at_ms: u64,
    /// Timestamp (Unix ms) after which the ping expires.
    pub timeout_at_ms: u64,
}

/// Shared concurrent state for the built-in Simple Voice Chat server.
pub struct VoiceState {
    /// v21 outer connection UUID → active/pending connection.
    pub connections_by_id: DashMap<Uuid, Arc<VoiceConnection>, FxBuildHasher>,
    /// Player UUID (also v20 outer UUID) → active/pending connection.
    pub connections_by_player: DashMap<Uuid, Arc<VoiceConnection>, FxBuildHasher>,
    /// Player UUID → voice chat state (muted, disabled, disconnected, group).
    pub states: DashMap<Uuid, PlayerVoiceState, FxBuildHasher>,
    /// Group UUID → group metadata.
    pub groups: DashMap<Uuid, VoiceGroup, FxBuildHasher>,
    /// Group UUID → set of member player UUIDs for `O(group_size)` fan-out.
    pub group_members: DashMap<Uuid, DashSet<Uuid, FxBuildHasher>, FxBuildHasher>,
    /// Registered custom volume categories keyed by category ID.
    pub categories: DashMap<String, VolumeCategoryWire, FxBuildHasher>,
    /// Players awaiting voice handshake when `force_voice_chat` is enabled, mapped to deadline ms.
    pub pending_logins: DashMap<Uuid, u64, FxBuildHasher>,
    /// Outstanding `/voicechat test` UDP ping probes keyed by ping UUID.
    pub pending_pings: DashMap<Uuid, PendingPing, FxBuildHasher>,
    /// Per-player lock-free TCP custom payload ingress rate limiters.
    pub tcp_limiters: DashMap<Uuid, RateLimiter, FxBuildHasher>,
    /// Lock-free immutable spatial index swapped once per tick.
    pub spatial: ArcSwap<VoiceSpatialSnapshot>,
    /// Random per-boot HMAC-SHA256 secret used for v21 anti-spoofing handshake nonces.
    pub hmac_secret: [u8; 32],
}

impl Default for VoiceState {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceState {
    /// Creates a new empty [`Self`] with a cryptographically random HMAC secret.
    #[must_use]
    pub fn new() -> Self {
        let mut hmac_secret = [0u8; 32];
        let _ = SystemRandom::new().fill(&mut hmac_secret);
        Self {
            connections_by_id: DashMap::default(),
            connections_by_player: DashMap::default(),
            states: DashMap::default(),
            groups: DashMap::default(),
            group_members: DashMap::default(),
            categories: DashMap::default(),
            pending_logins: DashMap::default(),
            pending_pings: DashMap::default(),
            tcp_limiters: DashMap::default(),
            spatial: ArcSwap::from_pointee(VoiceSpatialSnapshot::empty()),
            hmac_secret,
        }
    }

    /// Looks up a group by exact UUID string or case-insensitive name.
    #[must_use]
    pub fn find_group_by_name_or_id(&self, query: &str) -> Option<VoiceGroupSummary> {
        if let Ok(id) = Uuid::parse_str(query)
            && let Some(group) = self.groups.get(&id)
        {
            return Some(group.to_summary());
        }
        self.groups
            .iter()
            .find(|entry| entry.name.eq_ignore_ascii_case(query))
            .map(|entry| entry.to_summary())
    }
}
