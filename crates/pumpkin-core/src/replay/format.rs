//! Flashback binary replay format encoder, metadata serializer, and ZIP packager.
//!
//! Produces `.zip` archives directly compatible with Moulberry's Flashback mod
//! (`metadata.json`, `c0.flashback..cN.flashback`, and `level_chunk_caches/0..M`).

use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use bytes::Bytes;
use indexmap::IndexMap;
use pumpkin_config::flashback::FlashbackConfig;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_data::packet::clientbound::play as play_id;
use rustc_hash::FxHashMap;
use serde::{Deserialize, Serialize};
use uuid::Uuid;
use xxhash_rust::xxh64::xxh64;
use zip::CompressionMethod;
use zip::write::SimpleFileOptions;

/// Flashback chunk binary magic (`-0x287F177C` signed / `0xD780E884` unsigned).
pub const FLASHBACK_MAGIC: u32 = 0xD780_E884;

/// Number of cached chunk packets stored per `level_chunk_caches/<file_idx>` file.
pub const LEVEL_CHUNK_CACHE_SIZE: usize = 10_000;

/// Virtual observer entity ID used for `CLogin` and `create_local_player`.
/// Chosen far above normal entity IDs and completely disjoint from Flashback's
/// `REPLAY_VIEWER_IDS_START` (`-981_723_987`).
pub const VIRTUAL_CAMERA_ENTITY_ID: i32 = i32::MAX - 1024;

/// Deterministic UUID for Beetroot's invisible virtual camera anchor.
pub const VIRTUAL_CAMERA_UUID: Uuid = Uuid::from_u128(0xB337_5200_7F1A_54BA_C400_0000_0000_0001);

/// Display name for Beetroot's virtual camera profile.
pub const VIRTUAL_CAMERA_NAME: &str = "BeetrootCamera";

/// Action identifiers registered in every `cN.flashback` chunk header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FlashbackAction {
    /// Reference to a chunk packet in `level_chunk_caches/`.
    LevelChunkCached = 0,
    /// Clientbound configuration-phase packet (`varint id + payload`).
    ConfigurationPacket = 1,
    /// Synthetic Flashback action spawning the camera / local player entity.
    CreateLocalPlayer = 2,
    /// Clientbound play-phase packet (`varint id + payload`).
    GamePacket = 3,
    /// Batched exact entity positions for the current tick.
    MoveEntities = 4,
    /// End-of-tick marker advancing playback by 1 tick (50 ms).
    NextTick = 5,
    /// Optional Simple Voice Chat decoded 48 kHz mono 16-bit PCM audio frame.
    SimpleVoiceChatSound = 6,
}

impl FlashbackAction {
    /// Ordered list of all actions written into every chunk header.
    pub const ALL: [Self; 7] = [
        Self::LevelChunkCached,
        Self::ConfigurationPacket,
        Self::CreateLocalPlayer,
        Self::GamePacket,
        Self::MoveEntities,
        Self::NextTick,
        Self::SimpleVoiceChatSound,
    ];

    /// Namespaced Flashback action identifier string.
    #[must_use]
    pub const fn identifier(self) -> &'static str {
        match self {
            Self::LevelChunkCached => "flashback:action/level_chunk_cached",
            Self::ConfigurationPacket => "flashback:action/configuration_packet",
            Self::CreateLocalPlayer => "flashback:action/create_local_player",
            Self::GamePacket => "flashback:action/game_packet",
            Self::MoveEntities => "flashback:action/move_entities",
            Self::NextTick => "flashback:action/next_tick",
            Self::SimpleVoiceChatSound => "flashback:action/simple_voice_chat_sound_optional",
        }
    }

    /// Zero-based registry ordinal written before each action record.
    #[must_use]
    pub const fn id(self) -> i32 {
        self as i32
    }
}

/// Exact entity movement entry written inside `flashback:action/move_entities`.
#[derive(Debug, Clone, Copy)]
pub struct EntityMoveRecord {
    /// Server entity ID.
    pub entity_id: i32,
    /// World X coordinate.
    pub x: f64,
    /// World Y coordinate.
    pub y: f64,
    /// World Z coordinate.
    pub z: f64,
    /// Horizontal yaw in degrees.
    pub yaw: f32,
    /// Vertical pitch in degrees.
    pub pitch: f32,
    /// Head yaw in degrees.
    pub head_yaw: f32,
    /// Whether the entity is currently on the ground.
    pub on_ground: bool,
}

/// Parameters for `flashback:action/create_local_player`.
#[derive(Debug, Clone)]
pub struct LocalPlayerInit {
    /// Player / camera UUID.
    pub uuid: Uuid,
    /// Profile name.
    pub name: String,
    /// Spawn X coordinate.
    pub x: f64,
    /// Spawn Y coordinate.
    pub y: f64,
    /// Spawn Z coordinate.
    pub z: f64,
    /// Vertical pitch in degrees (`xRot`).
    pub pitch: f32,
    /// Horizontal yaw in degrees (`yRot`).
    pub yaw: f32,
    /// Head yaw in degrees (`yHeadRot`).
    pub head_yaw: f32,
    /// Velocity X.
    pub vx: f64,
    /// Velocity Y.
    pub vy: f64,
    /// Velocity Z.
    pub vz: f64,
    /// Minecraft `GameType` ordinal (`3` = spectator).
    pub game_mode: i32,
}

/// Top-level `metadata.json` schema matching `com.moulberry.flashback.record.FlashbackMeta`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlashbackMeta {
    /// Unique replay identifier.
    pub uuid: String,
    /// Human-readable replay name.
    pub name: String,
    /// Minecraft version string (e.g. `"26.4.1"`).
    pub version_string: String,
    /// Server world name.
    pub world_name: String,
    /// Minecraft world data version.
    pub data_version: i32,
    /// Minecraft network protocol version.
    pub protocol_version: i32,
    /// Total duration across all chunks in ticks.
    pub total_ticks: i32,
    /// Timeline markers keyed by stringified tick index.
    #[serde(
        default,
        skip_serializing_if = "IndexMap::is_empty",
        with = "ordered_map"
    )]
    pub markers: IndexMap<String, FlashbackMarker>,
    /// Ordered map of chunk filename (`"c0.flashback"`) to chunk metadata.
    #[serde(with = "ordered_map")]
    pub chunks: IndexMap<String, FlashbackChunkMeta>,
}

/// Custom serde adapter for `IndexMap<String, V>` so `pumpkin-core` never depends on
/// `indexmap/serde` feature unification across workspace crates.
mod ordered_map {
    use std::fmt;
    use std::marker::PhantomData;

    use indexmap::IndexMap;
    use serde::de::{MapAccess, Visitor};
    use serde::ser::SerializeMap;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<V, S>(map: &IndexMap<String, V>, serializer: S) -> Result<S::Ok, S::Error>
    where
        V: Serialize,
        S: Serializer,
    {
        let mut ser = serializer.serialize_map(Some(map.len()))?;
        for (k, v) in map {
            ser.serialize_entry(k, v)?;
        }
        ser.end()
    }

    pub fn deserialize<'de, V, D>(deserializer: D) -> Result<IndexMap<String, V>, D::Error>
    where
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        struct OrderedVisitor<V>(PhantomData<V>);

        impl<'de, V: Deserialize<'de>> Visitor<'de> for OrderedVisitor<V> {
            type Value = IndexMap<String, V>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a JSON object")
            }

            fn visit_map<A>(self, mut access: A) -> Result<Self::Value, A::Error>
            where
                A: MapAccess<'de>,
            {
                let mut map = IndexMap::with_capacity(access.size_hint().unwrap_or(0));
                while let Some((k, v)) = access.next_entry::<String, V>()? {
                    map.insert(k, v);
                }
                Ok(map)
            }
        }

        deserializer.deserialize_map(OrderedVisitor(PhantomData))
    }
}

/// Per-chunk metadata inside `metadata.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlashbackChunkMeta {
    /// Duration of this chunk in game ticks (20 ticks/sec).
    pub duration: i32,
    /// Whether Flashback must replay this chunk's snapshot when crossing into it.
    #[serde(rename = "forcePlaySnapshot")]
    pub force_play_snapshot: bool,
}

/// Timeline marker entry inside `metadata.json`.
///
/// Note: Flashback intentionally uses the British spelling `"colour"`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlashbackMarker {
    /// RGB colour integer (e.g. `0x00FFAA00`).
    pub colour: i32,
    /// Optional 3D world position and dimension.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<MarkerPosition>,
    /// Optional marker text description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// World position for a [`FlashbackMarker`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MarkerPosition {
    /// `[x, y, z]` coordinates serialized as a 3-element JSON array (matching `Vector3fTypeAdapater`).
    pub position: [f32; 3],
    /// Dimension identifier (e.g. `"minecraft:overworld"`).
    pub dimension: String,
}

/// Supplementary metadata file (`beetroot_replay.json`) stored alongside `metadata.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BeetrootReplayInfo {
    /// Recorder identifier (`"Beetroot"`).
    pub recorder: String,
    /// Session name.
    pub session_name: String,
    /// Dimension identifier (e.g. `"minecraft:overworld"`).
    pub dimension: String,
    /// First tick where a player was present in this dimension (0 for immediate start).
    pub first_active_tick: u64,
    /// Total cached chunk packets written into `level_chunk_caches/`.
    pub cached_chunks: usize,
    /// Total events dropped due to queue backpressure (should be 0).
    pub dropped_events: u64,
}

/// Writes a Minecraft `VarInt` (LEB128, up to 5 bytes) into `out`.
#[inline]
pub fn write_var_int(out: &mut Vec<u8>, mut value: i32) {
    loop {
        let mut temp = (value & 0x7F) as u8;
        value = ((value as u32) >> 7) as i32;
        if value != 0 {
            temp |= 0x80;
        }
        out.push(temp);
        if value == 0 {
            break;
        }
    }
}

/// Reads a Minecraft `VarInt` from the start of `data`, returning `(value, bytes_consumed)`.
#[inline]
#[must_use]
pub fn read_var_int(data: &[u8]) -> Option<(i32, usize)> {
    let mut num_read = 0usize;
    let mut result = 0i32;
    loop {
        let byte = *data.get(num_read)?;
        let value = i32::from(byte & 0x7F);
        result |= value << (7 * num_read);
        num_read += 1;
        if num_read > 5 {
            return None;
        }
        if (byte & 0x80) == 0 {
            return Some((result, num_read));
        }
    }
}

/// Writes a Minecraft length-prefixed UTF-8 string (`FriendlyByteBuf.writeUtf`).
#[inline]
pub fn write_mc_string(out: &mut Vec<u8>, s: &str) {
    write_var_int(out, s.len() as i32);
    out.extend_from_slice(s.as_bytes());
}

/// Writes an action record `[varint action_id][i32 payload_len][payload]` into `out`.
#[inline]
pub fn write_action_record(out: &mut Vec<u8>, action: FlashbackAction, payload: &[u8]) {
    write_var_int(out, action.id());
    out.extend_from_slice(&(payload.len() as i32).to_be_bytes());
    out.extend_from_slice(payload);
}

/// Writes an action record directly to a `Write` stream.
pub fn write_action_record_io<W: Write>(
    writer: &mut W,
    action: FlashbackAction,
    payload: &[u8],
) -> std::io::Result<usize> {
    let mut header = [0u8; 9];
    let mut header_vec = Vec::with_capacity(9);
    write_var_int(&mut header_vec, action.id());
    header_vec.extend_from_slice(&(payload.len() as i32).to_be_bytes());
    let hlen = header_vec.len();
    header[..hlen].copy_from_slice(&header_vec);
    writer.write_all(&header[..hlen])?;
    if !payload.is_empty() {
        writer.write_all(payload)?;
    }
    Ok(hlen + payload.len())
}

/// Encodes the binary header at offset 0 of every `cN.flashback` chunk file.
#[must_use]
pub fn encode_chunk_header() -> Vec<u8> {
    let mut out = Vec::with_capacity(256);
    out.extend_from_slice(&FLASHBACK_MAGIC.to_be_bytes());
    write_var_int(&mut out, FlashbackAction::ALL.len() as i32);
    for action in FlashbackAction::ALL {
        write_mc_string(&mut out, action.identifier());
    }
    out
}

/// Encodes the payload for `flashback:action/create_local_player`.
///
/// Exact byte layout verified against `ReplayGamePacketHandler.handleCreateLocalPlayer`:
/// `uuid`, `x, y, z (f64)`, `xRot, yRot, yHeadRot (f32)`, `vx, vy, vz (f64)`,
/// `GameProfile` (`uuid`, `name`, `properties_count = 0`), `game_mode (varint)`.
#[must_use]
pub fn encode_create_local_player(init: &LocalPlayerInit) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    out.extend_from_slice(init.uuid.as_bytes());
    out.extend_from_slice(&init.x.to_be_bytes());
    out.extend_from_slice(&init.y.to_be_bytes());
    out.extend_from_slice(&init.z.to_be_bytes());
    out.extend_from_slice(&init.pitch.to_be_bytes());
    out.extend_from_slice(&init.yaw.to_be_bytes());
    out.extend_from_slice(&init.head_yaw.to_be_bytes());
    out.extend_from_slice(&init.vx.to_be_bytes());
    out.extend_from_slice(&init.vy.to_be_bytes());
    out.extend_from_slice(&init.vz.to_be_bytes());
    // ByteBufCodecs.GAME_PROFILE
    out.extend_from_slice(init.uuid.as_bytes());
    write_mc_string(&mut out, &init.name);
    write_var_int(&mut out, 0); // 0 profile properties
    // GameType ordinal
    write_var_int(&mut out, init.game_mode);
    out
}

/// Encodes the payload for `flashback:action/move_entities`.
///
/// Exact byte layout verified against `ReplayServer.handleMoveEntities`:
/// `level_count = 1`, `dimension_id (string)`, `entity_count (varint)`, then per entity:
/// `id (varint)`, `x, y, z (f64)`, `yaw, pitch, head_yaw (f32)`, `on_ground (u8 bool)`.
#[must_use]
pub fn encode_move_entities(dimension_id: &str, entries: &[EntityMoveRecord]) -> Vec<u8> {
    let mut out = Vec::with_capacity(32 + entries.len() * 40);
    write_var_int(&mut out, 1);
    write_mc_string(&mut out, dimension_id);
    write_var_int(&mut out, entries.len() as i32);
    for entry in entries {
        write_var_int(&mut out, entry.entity_id);
        out.extend_from_slice(&entry.x.to_be_bytes());
        out.extend_from_slice(&entry.y.to_be_bytes());
        out.extend_from_slice(&entry.z.to_be_bytes());
        out.extend_from_slice(&entry.yaw.to_be_bytes());
        out.extend_from_slice(&entry.pitch.to_be_bytes());
        out.extend_from_slice(&entry.head_yaw.to_be_bytes());
        out.push(u8::from(entry.on_ground));
    }
    out
}

/// Spatial routing mode for a `flashback:action/simple_voice_chat_sound_optional` frame.
#[derive(Debug, Clone, Copy)]
pub enum VoiceSoundKind {
    /// Non-positional global/group audio (`TYPE_STATIC_SOUND = 0`).
    Static,
    /// Fixed world-position audio (`TYPE_LOCATIONAL_SOUND = 1`).
    Locational {
        /// World X coordinate.
        x: f64,
        /// World Y coordinate.
        y: f64,
        /// World Z coordinate.
        z: f64,
        /// Audible falloff distance in blocks.
        distance: f32,
    },
    /// Entity-attached 3D proximity audio (`TYPE_ENTITY_SOUND = 2`).
    Entity {
        /// Whether the speaker is whispering.
        whispering: bool,
        /// Audible falloff distance in blocks.
        distance: f32,
    },
}

/// Encodes the payload for `flashback:action/simple_voice_chat_sound_optional`.
///
/// Exact byte layout verified against `FlashbackVoiceChatSound.STREAM_CODEC`:
/// `source (UUID)`, `sample_count (VarInt)`, `samples (i16 BE × sample_count)`,
/// `type (u8)` + type-specific fields.
#[must_use]
pub fn encode_voice_chat_sound(source: Uuid, samples: &[i16], kind: VoiceSoundKind) -> Vec<u8> {
    let mut out = Vec::with_capacity(16 + 5 + samples.len() * 2 + 29);
    out.extend_from_slice(source.as_bytes());
    write_var_int(&mut out, samples.len() as i32);
    for &sample in samples {
        out.extend_from_slice(&sample.to_be_bytes());
    }
    match kind {
        VoiceSoundKind::Static => {
            out.push(0);
        }
        VoiceSoundKind::Locational { x, y, z, distance } => {
            out.push(1);
            out.extend_from_slice(&x.to_be_bytes());
            out.extend_from_slice(&y.to_be_bytes());
            out.extend_from_slice(&z.to_be_bytes());
            out.extend_from_slice(&distance.to_be_bytes());
        }
        VoiceSoundKind::Entity {
            whispering,
            distance,
        } => {
            out.push(2);
            out.push(u8::from(whispering));
            out.extend_from_slice(&distance.to_be_bytes());
        }
    }
    out
}

/// Encodes the payload for `flashback:action/level_chunk_cached`.
#[must_use]
pub fn encode_level_chunk_cached(cache_index: i32) -> Vec<u8> {
    let mut out = Vec::with_capacity(5);
    write_var_int(&mut out, cache_index);
    out
}

/// Returns `true` if a clientbound PLAY packet ID should be filtered out of the
/// Flashback live action stream (matching Flashback's `IgnoredPacketSet` plus
/// `flashback.yml` toggles).
#[must_use]
pub const fn should_ignore_play_packet(packet_id: i32, cfg: &FlashbackConfig) -> bool {
    let id = packet_id;
    let v = CURRENT_MC_VERSION;

    // Optional config filters
    if !cfg.record_chat
        && (id == play_id::SYSTEM_CHAT.to_id(v)
            || id == play_id::DISGUISED_CHAT.to_id(v)
            || id == play_id::PLAYER_CHAT.to_id(v))
    {
        return true;
    }
    if !cfg.record_sounds
        && (id == play_id::SOUND.to_id(v)
            || id == play_id::SOUND_ENTITY.to_id(v)
            || id == play_id::STOP_SOUND.to_id(v))
    {
        return true;
    }
    if !cfg.record_particles && id == play_id::LEVEL_PARTICLES.to_id(v) {
        return true;
    }

    // Always-ignored packets in Flashback (movement handled by ActionMoveEntities;
    // chunk unloads throw UnsupportedPacketException in Flashback; UI/keepalives are noise).
    id == play_id::FORGET_LEVEL_CHUNK.to_id(v)
        || id == play_id::MOVE_ENTITY_POS.to_id(v)
        || id == play_id::MOVE_ENTITY_POS_ROT.to_id(v)
        || id == play_id::MOVE_ENTITY_ROT.to_id(v)
        || id == play_id::ROTATE_HEAD.to_id(v)
        || id == play_id::ENTITY_POSITION_SYNC.to_id(v)
        || id == play_id::TELEPORT_ENTITY.to_id(v)
        || id == play_id::PLAYER_POSITION.to_id(v)
        || id == play_id::PLAYER_ROTATION.to_id(v)
        || id == play_id::MOVE_MINECART_ALONG_TRACK.to_id(v)
        || id == play_id::KEEP_ALIVE.to_id(v)
        || id == play_id::PING.to_id(v)
        || id == play_id::PONG_RESPONSE.to_id(v)
        || id == play_id::DISCONNECT.to_id(v)
        || id == play_id::START_CONFIGURATION.to_id(v)
        || id == play_id::TRANSFER.to_id(v)
        || id == play_id::COOKIE_REQUEST.to_id(v)
        || id == play_id::STORE_COOKIE.to_id(v)
        || id == play_id::CHUNK_BATCH_START.to_id(v)
        || id == play_id::CHUNK_BATCH_FINISHED.to_id(v)
        || id == play_id::SET_CHUNK_CACHE_CENTER.to_id(v)
        || id == play_id::SET_CHUNK_CACHE_RADIUS.to_id(v)
        || id == play_id::SET_SIMULATION_DISTANCE.to_id(v)
        || id == play_id::BLOCK_CHANGED_ACK.to_id(v)
        || id == play_id::CONTAINER_CLOSE.to_id(v)
        || id == play_id::CONTAINER_SET_CONTENT.to_id(v)
        || id == play_id::CONTAINER_SET_DATA.to_id(v)
        || id == play_id::CONTAINER_SET_SLOT.to_id(v)
        || id == play_id::SET_CURSOR_ITEM.to_id(v)
        || id == play_id::SET_PLAYER_INVENTORY.to_id(v)
        || id == play_id::OPEN_SCREEN.to_id(v)
        || id == play_id::OPEN_BOOK.to_id(v)
        || id == play_id::OPEN_SIGN_EDITOR.to_id(v)
        || id == play_id::MOUNT_SCREEN_OPEN.to_id(v)
        || id == play_id::MERCHANT_OFFERS.to_id(v)
        || id == play_id::PLAYER_ABILITIES.to_id(v)
        || id == play_id::SET_EXPERIENCE.to_id(v)
        || id == play_id::SET_HEALTH.to_id(v)
        || id == play_id::SET_HELD_SLOT.to_id(v)
        || id == play_id::COOLDOWN.to_id(v)
        || id == play_id::AWARD_STATS.to_id(v)
        || id == play_id::RECIPE_BOOK_ADD.to_id(v)
        || id == play_id::RECIPE_BOOK_REMOVE.to_id(v)
        || id == play_id::RECIPE_BOOK_SETTINGS.to_id(v)
        || id == play_id::UPDATE_RECIPES.to_id(v)
        || id == play_id::PLACE_GHOST_RECIPE.to_id(v)
        || id == play_id::UPDATE_ADVANCEMENTS.to_id(v)
        || id == play_id::SELECT_ADVANCEMENTS_TAB.to_id(v)
        || id == play_id::COMMANDS.to_id(v)
        || id == play_id::COMMAND_SUGGESTIONS.to_id(v)
        || id == play_id::CUSTOM_CHAT_COMPLETIONS.to_id(v)
        || id == play_id::DELETE_CHAT.to_id(v)
        || id == play_id::TICKING_STATE.to_id(v)
        || id == play_id::TICKING_STEP.to_id(v)
        || id == play_id::SET_CAMERA.to_id(v)
        || id == play_id::PLAYER_COMBAT_ENTER.to_id(v)
        || id == play_id::PLAYER_COMBAT_END.to_id(v)
        || id == play_id::PLAYER_COMBAT_KILL.to_id(v)
        || id == play_id::TAG_QUERY.to_id(v)
        || id == play_id::DEBUG_SAMPLE.to_id(v)
        || id == play_id::DEBUG_BLOCK_VALUE.to_id(v)
        || id == play_id::DEBUG_CHUNK_VALUE.to_id(v)
        || id == play_id::DEBUG_ENTITY_VALUE.to_id(v)
        || id == play_id::DEBUG_EVENT.to_id(v)
        || id == play_id::SERVER_LINKS.to_id(v)
        || id == play_id::CUSTOM_REPORT_DETAILS.to_id(v)
        || id == play_id::SHOW_DIALOG.to_id(v)
        || id == play_id::CLEAR_DIALOG.to_id(v)
        || id == play_id::LOW_DISK_SPACE_WARNING.to_id(v)
        || id == play_id::GAME_RULE_VALUES.to_id(v)
        || id == play_id::WAYPOINT.to_id(v)
        || id == play_id::TEST_INSTANCE_BLOCK_STATUS.to_id(v)
        || id == play_id::BUNDLE_DELIMITER.to_id(v)
}

/// Streaming disk-backed writer for one dimension's Flashback replay recording.
///
/// Streams chunk data and `level_chunk_caches/` directly to a temp directory so
/// server RAM remains flat even across multi-hour 1,000-player recordings.
pub struct DimensionStreamWriter {
    temp_dir: PathBuf,
    dimension_id: String,
    session_name: String,
    first_active_tick: u64,
    chunk_index: usize,
    current_chunk_ticks: i32,
    current_chunk_force_snapshot: bool,
    current_writer: Option<BufWriter<File>>,
    /// Deduplicates `CChunkData` payloads by `(xxhash64, len)` -> `cache_index`.
    chunk_hash_to_index: FxHashMap<(u64, usize), i32>,
    /// Tracks which chunk cache file is currently open for append.
    cache_file_index: Option<usize>,
    cache_writer: Option<BufWriter<File>>,
    next_cache_index: i32,
    /// Total raw bytes written across all chunk files and chunk cache files.
    bytes_written: u64,
    /// Replay metadata serialized to `metadata.json`.
    pub meta: FlashbackMeta,
}

impl DimensionStreamWriter {
    /// Creates a new streaming writer rooted in `temp_dir`.
    pub fn new(
        temp_dir: PathBuf,
        session_name: String,
        world_name: String,
        dimension_id: String,
        first_active_tick: u64,
    ) -> std::io::Result<Self> {
        fs::create_dir_all(&temp_dir)?;
        let short_dim = short_dimension_name(&dimension_id);
        let meta = FlashbackMeta {
            uuid: Uuid::new_v4().to_string(),
            name: format!("{session_name} ({short_dim})"),
            version_string: CURRENT_MC_VERSION.to_string(),
            world_name,
            data_version: pumpkin_data::game_version::WORLD_VERSION,
            protocol_version: CURRENT_MC_VERSION.protocol_version(),
            total_ticks: 0,
            markers: IndexMap::new(),
            chunks: IndexMap::new(),
        };
        Ok(Self {
            temp_dir,
            dimension_id,
            session_name,
            first_active_tick,
            chunk_index: 0,
            current_chunk_ticks: 0,
            current_chunk_force_snapshot: false,
            current_writer: None,
            chunk_hash_to_index: FxHashMap::default(),
            cache_file_index: None,
            cache_writer: None,
            next_cache_index: 0,
            bytes_written: 0,
            meta,
        })
    }

    /// Returns total raw bytes written so far to the temp directory.
    #[must_use]
    pub const fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Returns total unique cached chunk packets written so far.
    #[must_use]
    pub const fn cached_chunks_count(&self) -> usize {
        self.next_cache_index as usize
    }

    /// Returns total ticks recorded in this dimension so far (completed + in-progress chunk).
    #[must_use]
    pub const fn total_ticks(&self) -> u64 {
        (self.meta.total_ticks as u64).saturating_add(self.current_chunk_ticks as u64)
    }

    /// Returns ticks elapsed in the currently open `cN.flashback` chunk.
    #[must_use]
    pub const fn current_chunk_ticks(&self) -> i32 {
        self.current_chunk_ticks
    }

    /// Returns the dimension identifier (e.g. `"minecraft:overworld"`).
    #[must_use]
    pub fn dimension_id(&self) -> &str {
        &self.dimension_id
    }

    /// Stores a `CChunkData` packet in `level_chunk_caches/` (deduplicated by content hash)
    /// and returns its global cache index.
    pub fn cache_level_chunk(&mut self, packet_bytes: &[u8]) -> std::io::Result<i32> {
        let key = (xxh64(packet_bytes, 0), packet_bytes.len());
        if let Some(&existing) = self.chunk_hash_to_index.get(&key) {
            return Ok(existing);
        }

        let index = self.next_cache_index;
        let file_idx = (index as usize) / LEVEL_CHUNK_CACHE_SIZE;

        if self.cache_file_index != Some(file_idx) {
            if let Some(mut prev) = self.cache_writer.take() {
                prev.flush()?;
            }
            let caches_dir = self.temp_dir.join("level_chunk_caches");
            fs::create_dir_all(&caches_dir)?;
            let cache_path = caches_dir.join(file_idx.to_string());
            let file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(cache_path)?;
            self.cache_writer = Some(BufWriter::with_capacity(64 * 1024, file));
            self.cache_file_index = Some(file_idx);
        }

        if let Some(writer) = self.cache_writer.as_mut() {
            let len_bytes = (packet_bytes.len() as i32).to_be_bytes();
            writer.write_all(&len_bytes)?;
            writer.write_all(packet_bytes)?;
            self.bytes_written = self
                .bytes_written
                .saturating_add(4 + packet_bytes.len() as u64);
        }

        self.next_cache_index = self.next_cache_index.saturating_add(1);
        self.chunk_hash_to_index.insert(key, index);
        Ok(index)
    }

    /// Starts a new `cN.flashback` chunk file with the given pre-assembled `snapshot_bytes`.
    pub fn begin_chunk(
        &mut self,
        snapshot_bytes: &[u8],
        force_play_snapshot: bool,
    ) -> std::io::Result<()> {
        if self.current_writer.is_some() {
            self.finish_current_chunk()?;
        }

        let chunk_name = format!("c{}.flashback", self.chunk_index);
        let chunk_path = self.temp_dir.join(chunk_name);
        let file = File::create(chunk_path)?;
        let mut writer = BufWriter::with_capacity(128 * 1024, file);

        let header = encode_chunk_header();
        writer.write_all(&header)?;
        writer.write_all(&(snapshot_bytes.len() as i32).to_be_bytes())?;
        writer.write_all(snapshot_bytes)?;

        self.bytes_written = self
            .bytes_written
            .saturating_add((header.len() + 4 + snapshot_bytes.len()) as u64);
        self.current_writer = Some(writer);
        self.current_chunk_ticks = 0;
        self.current_chunk_force_snapshot = force_play_snapshot;
        Ok(())
    }

    /// Emits lightweight tick-aligned padding chunks covering `padding_ticks` before
    /// a late-activated dimension (e.g. Nether entered 20 minutes into an event).
    pub fn write_padding_chunks(
        &mut self,
        minimal_snapshot: &[u8],
        padding_ticks: u64,
        max_ticks_per_chunk: i32,
    ) -> std::io::Result<()> {
        let max_chunk = u64::try_from(max_ticks_per_chunk.max(200)).unwrap_or(6000);
        let mut remaining = padding_ticks;
        // Pre-build a 256-tick batch of identical NextTick records (5 bytes each).
        let mut next_tick_unit = Vec::with_capacity(5);
        write_action_record(&mut next_tick_unit, FlashbackAction::NextTick, &[]);
        let mut batch = Vec::with_capacity(next_tick_unit.len() * 256);
        for _ in 0..256 {
            batch.extend_from_slice(&next_tick_unit);
        }

        while remaining > 0 {
            let chunk_ticks = remaining.min(max_chunk);
            self.begin_chunk(minimal_snapshot, false)?;
            if let Some(writer) = self.current_writer.as_mut() {
                let mut left = chunk_ticks;
                while left >= 256 {
                    writer.write_all(&batch)?;
                    self.bytes_written = self.bytes_written.saturating_add(batch.len() as u64);
                    left -= 256;
                }
                for _ in 0..left {
                    writer.write_all(&next_tick_unit)?;
                    self.bytes_written = self
                        .bytes_written
                        .saturating_add(next_tick_unit.len() as u64);
                }
            }
            self.current_chunk_ticks = chunk_ticks as i32;
            self.finish_current_chunk()?;
            remaining -= chunk_ticks;
        }
        Ok(())
    }

    /// Appends one live action record to the currently open chunk file.
    pub fn write_live_action(
        &mut self,
        action: FlashbackAction,
        payload: &[u8],
    ) -> std::io::Result<()> {
        let Some(writer) = self.current_writer.as_mut() else {
            return Ok(());
        };
        let written = write_action_record_io(writer, action, payload)?;
        self.bytes_written = self.bytes_written.saturating_add(written as u64);
        if action == FlashbackAction::NextTick {
            self.current_chunk_ticks = self.current_chunk_ticks.saturating_add(1);
        }
        Ok(())
    }

    /// Adds a Flashback timeline marker at `tick`.
    pub fn add_marker(
        &mut self,
        tick: u64,
        colour: i32,
        position: Option<MarkerPosition>,
        description: Option<String>,
    ) {
        self.meta.markers.insert(
            tick.to_string(),
            FlashbackMarker {
                colour,
                position,
                description,
            },
        );
    }

    /// Flushes and closes the currently open chunk file and updates `metadata.json`.
    pub fn finish_current_chunk(&mut self) -> std::io::Result<()> {
        let Some(mut writer) = self.current_writer.take() else {
            return Ok(());
        };
        writer.flush()?;
        drop(writer);

        if let Some(cache_writer) = self.cache_writer.as_mut() {
            cache_writer.flush()?;
        }

        let chunk_name = format!("c{}.flashback", self.chunk_index);
        self.chunk_index += 1;
        let duration = self.current_chunk_ticks;
        self.meta.total_ticks = self.meta.total_ticks.saturating_add(duration);
        self.meta.chunks.insert(
            chunk_name,
            FlashbackChunkMeta {
                duration,
                force_play_snapshot: self.current_chunk_force_snapshot,
            },
        );
        self.current_chunk_ticks = 0;
        self.current_chunk_force_snapshot = false;

        self.write_metadata_file()?;
        Ok(())
    }

    /// Writes `metadata.json` atomically inside the temp directory.
    fn write_metadata_file(&self) -> std::io::Result<()> {
        let meta_path = self.temp_dir.join("metadata.json");
        let json = serde_json::to_string_pretty(&self.meta).map_err(std::io::Error::other)?;
        fs::write(meta_path, json)
    }

    /// Finalizes the recording, packs the temp directory into `output_zip_path`, and deletes
    /// the temp directory. Returns the final `.zip` file size in bytes.
    pub fn finalize_to_zip(
        mut self,
        output_zip_path: &Path,
        compression_level: u8,
        dropped_events: u64,
    ) -> std::io::Result<u64> {
        if self.current_writer.is_some() {
            // Ensure at least 1 tick exists in the chunk so Flashback sees a valid duration.
            if self.current_chunk_ticks == 0 {
                self.write_live_action(FlashbackAction::NextTick, &[])?;
            }
            self.finish_current_chunk()?;
        }
        if let Some(mut cache_writer) = self.cache_writer.take() {
            cache_writer.flush()?;
        }

        let info = BeetrootReplayInfo {
            recorder: "Beetroot".to_string(),
            session_name: self.session_name.clone(),
            dimension: self.dimension_id.clone(),
            first_active_tick: self.first_active_tick,
            cached_chunks: self.cached_chunks_count(),
            dropped_events,
        };
        if let Ok(info_json) = serde_json::to_string_pretty(&info) {
            let _ = fs::write(self.temp_dir.join("beetroot_replay.json"), info_json);
        }

        if let Some(parent) = output_zip_path.parent() {
            fs::create_dir_all(parent)?;
        }

        let zip_file = File::create(output_zip_path)?;
        let mut zip_writer = zip::ZipWriter::new(BufWriter::with_capacity(256 * 1024, zip_file));
        let options = if compression_level == 0 {
            SimpleFileOptions::default().compression_method(CompressionMethod::Stored)
        } else {
            SimpleFileOptions::default()
                .compression_method(CompressionMethod::Deflated)
                .compression_level(Some(i64::from(compression_level.min(9))))
        };

        // Write metadata.json and beetroot_replay.json first.
        add_file_to_zip(&mut zip_writer, &self.temp_dir, "metadata.json", options)?;
        let info_path = self.temp_dir.join("beetroot_replay.json");
        if info_path.exists() {
            add_file_to_zip(
                &mut zip_writer,
                &self.temp_dir,
                "beetroot_replay.json",
                options,
            )?;
        }

        // Write all cN.flashback chunks in order.
        for chunk_name in self.meta.chunks.keys() {
            add_file_to_zip(&mut zip_writer, &self.temp_dir, chunk_name, options)?;
        }

        // Write all level_chunk_caches/N files in order.
        let caches_dir = self.temp_dir.join("level_chunk_caches");
        if caches_dir.is_dir() {
            let max_file_idx = if self.next_cache_index == 0 {
                0
            } else {
                ((self.next_cache_index as usize) - 1) / LEVEL_CHUNK_CACHE_SIZE + 1
            };
            for file_idx in 0..max_file_idx {
                let rel = format!("level_chunk_caches/{file_idx}");
                if self.temp_dir.join(&rel).exists() {
                    add_file_to_zip(&mut zip_writer, &self.temp_dir, &rel, options)?;
                }
            }
        }

        let inner = zip_writer
            .finish()
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        drop(inner);

        let zip_size = fs::metadata(output_zip_path).map_or(0, |m| m.len());
        let _ = fs::remove_dir_all(&self.temp_dir);
        Ok(zip_size)
    }

    /// Cleans up the temporary directory without writing a ZIP archive.
    pub fn discard(mut self) {
        self.current_writer = None;
        self.cache_writer = None;
        let _ = fs::remove_dir_all(&self.temp_dir);
    }
}

fn add_file_to_zip<W: Write + std::io::Seek>(
    zip_writer: &mut zip::ZipWriter<W>,
    base_dir: &Path,
    rel_path: &str,
    options: SimpleFileOptions,
) -> std::io::Result<()> {
    zip_writer
        .start_file(rel_path, options)
        .map_err(|err| std::io::Error::other(err.to_string()))?;
    let mut file = File::open(base_dir.join(rel_path))?;
    std::io::copy(&mut file, zip_writer)?;
    Ok(())
}

/// Converts `"minecraft:overworld"` -> `"overworld"`, `"minecraft:the_nether"` -> `"the_nether"`.
#[must_use]
pub fn short_dimension_name(dimension_id: &str) -> String {
    let raw = dimension_id
        .split_once(':')
        .map_or(dimension_id, |(_, path)| path);
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// Helper to assemble a raw Flashback snapshot byte buffer cleanly.
#[derive(Default)]
pub struct SnapshotBuffer {
    bytes: Vec<u8>,
}

impl SnapshotBuffer {
    /// Creates an empty snapshot buffer with initial capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            bytes: Vec::with_capacity(capacity),
        }
    }

    /// Appends a configuration packet action.
    pub fn push_config_packet(&mut self, data: &[u8]) {
        write_action_record(&mut self.bytes, FlashbackAction::ConfigurationPacket, data);
    }

    /// Appends a play game packet action.
    pub fn push_game_packet(&mut self, data: &[u8]) {
        write_action_record(&mut self.bytes, FlashbackAction::GamePacket, data);
    }

    /// Appends a `create_local_player` action.
    pub fn push_create_local_player(&mut self, init: &LocalPlayerInit) {
        let payload = encode_create_local_player(init);
        write_action_record(
            &mut self.bytes,
            FlashbackAction::CreateLocalPlayer,
            &payload,
        );
    }

    /// Appends a `level_chunk_cached` action.
    pub fn push_cached_chunk(&mut self, cache_index: i32) {
        let payload = encode_level_chunk_cached(cache_index);
        write_action_record(&mut self.bytes, FlashbackAction::LevelChunkCached, &payload);
    }

    /// Consumes the buffer and returns the encoded snapshot bytes.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// Appends a raw `Bytes` packet as a play game packet action.
    pub fn push_game_packet_bytes(&mut self, data: &Bytes) {
        self.push_game_packet(data.as_ref());
    }
}
