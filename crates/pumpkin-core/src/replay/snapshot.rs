//! Live server & world snapshot builder for Flashback replay initialization and
//! 5-minute chunk rollovers.
//!
//! Captures all state a freshly-joining vanilla client needs without touching
//! any real player socket or stalling the main tick thread with chunk encoding.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use bytes::{BufMut, Bytes};
use dashmap::DashMap;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::config::{CFeatureFlags, CRegistryData, CUpdateTags};
use pumpkin_protocol::java::client::play::{
    BosseventAction, CBossEvent, CEntityVelocity, CGameEvent, CHeadRot, CInitializeWorldBorder,
    CLogin, CPlayerInfoUpdate, CPlayerSpawnPosition, CSetEntityLink, CSetEntityMetadata,
    CSetEquipment, CSetPassengers, CUpdateTime, GameEvent, Metadata, PlayerAction, PlayerInfoFlags,
    PlayerSpawnData,
};
use pumpkin_util::GameMode;
use pumpkin_util::math::position::BlockPos;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_world::biome;
use pumpkin_world::level::SyncChunk;
use rustc_hash::{FxBuildHasher, FxHashMap};

use crate::entity::{EntityBase, player::Player};
use crate::net::java::JavaClient;
use crate::replay::format::{
    EntityMoveRecord, LocalPlayerInit, VIRTUAL_CAMERA_ENTITY_ID, VIRTUAL_CAMERA_NAME,
    VIRTUAL_CAMERA_UUID,
};
use crate::server::Server;
use crate::world::World;
use crate::world::scoreboard::ScoreboardTarget;

/// Chunk data handed off to the background replay worker during a snapshot.
///
/// If Beetroot's `encoded_chunk_cache` already had a fresh serialized packet,
/// `encoded` is `Some(Bytes)` (zero CPU cost); otherwise the background thread
/// encodes `chunk` off the main tick thread.
pub struct SnapshotChunk {
    /// Chunk XZ coordinates.
    pub pos: Vector2<i32>,
    /// Whether skylight/blocklight was populated at snapshot time.
    pub light_populated: bool,
    /// Pre-encoded `CChunkData` bytes if already cached.
    pub encoded: Option<Bytes>,
    /// Live `SyncChunk` handle for off-thread encoding on cache miss.
    pub chunk: SyncChunk,
}

/// Complete snapshot payload sent to the background worker to start a chunk file.
pub struct WorldSnapshotPayload {
    /// Configuration-phase packets (registries + tags).
    pub config_packets: Vec<Bytes>,
    /// Play-phase packets emitted before `create_local_player` (`CLogin`).
    pub login_packet: Bytes,
    /// Virtual camera entity init (`flashback:action/create_local_player`).
    pub local_player: LocalPlayerInit,
    /// Post-login world state packets (tablist, border, time, spawn, weather, scoreboard, bossbars).
    pub world_state_packets: Vec<Bytes>,
    /// Every loaded chunk in this dimension at snapshot time.
    pub chunks: Vec<SnapshotChunk>,
    /// Reference to the world's loaded chunk map for off-thread biome resolution on cache misses.
    pub loaded_chunks: Arc<DashMap<Vector2<i32>, SyncChunk, FxBuildHasher>>,
    /// Biome zoom seed for off-thread `CChunkData` encoding.
    pub biome_zoom_seed: i64,
    /// Whether this dimension has skylight.
    pub has_skylight: bool,
    /// Entity & player spawn packets (emitted after chunks so Flashback attaches entities cleanly).
    pub entity_packets: Vec<Bytes>,
}

/// Last recorded transform of an entity used for delta-only 20 Hz `ActionMoveEntities`.
#[derive(Debug, Clone, Copy)]
pub struct LastEntityTransform {
    pub x: f64,
    pub y: f64,
    pub z: f64,
    pub yaw: f32,
    pub pitch: f32,
    pub head_yaw: f32,
    pub on_ground: bool,
}

impl LastEntityTransform {
    /// Extracts the current transform of `entity`.
    #[must_use]
    pub fn from_entity(entity: &dyn EntityBase) -> Self {
        let base = entity.get_entity();
        let pos = base.pos.load();
        Self {
            x: pos.x,
            y: pos.y,
            z: pos.z,
            yaw: base.yaw.load(),
            pitch: base.pitch.load(),
            head_yaw: base.head_yaw.load(),
            on_ground: base.on_ground.load(Ordering::Relaxed),
        }
    }

    /// Returns `true` if any position, rotation, or ground flag changed since `other`.
    #[inline]
    #[must_use]
    pub const fn changed_since(&self, other: &Self) -> bool {
        self.x.to_bits() != other.x.to_bits()
            || self.y.to_bits() != other.y.to_bits()
            || self.z.to_bits() != other.z.to_bits()
            || self.yaw.to_bits() != other.yaw.to_bits()
            || self.pitch.to_bits() != other.pitch.to_bits()
            || self.head_yaw.to_bits() != other.head_yaw.to_bits()
            || self.on_ground != other.on_ground
    }

    /// Converts to an [`EntityMoveRecord`] for `ActionMoveEntities`.
    #[inline]
    #[must_use]
    pub const fn to_move_record(self, entity_id: i32) -> EntityMoveRecord {
        EntityMoveRecord {
            entity_id,
            x: self.x,
            y: self.y,
            z: self.z,
            yaw: self.yaw,
            pitch: self.pitch,
            head_yaw: self.head_yaw,
            on_ground: self.on_ground,
        }
    }
}

/// Encodes all clientbound configuration packets (`CRegistryData` + `CUpdateTags`).
#[must_use]
pub fn build_config_packets(server: &Server) -> Vec<Bytes> {
    let version = CURRENT_MC_VERSION;
    let synced = server.datapack_manager.get_all_synced_registries();
    let mut packets = Vec::with_capacity(synced.len() + 2);
    let features = server.get_enabled_features();
    if let Ok(data) = JavaClient::encode_packet(&CFeatureFlags::new(&features)) {
        packets.push(data);
    }
    for reg in &synced {
        if let Ok(data) =
            JavaClient::encode_packet(&CRegistryData::new(&reg.registry_id, &reg.registry_entries))
        {
            packets.push(data);
        }
    }
    let mut tags = Vec::new();
    for &key in pumpkin_data::tag::RegistryKey::NETWORK_KEYS {
        if pumpkin_data::tag::get_registry_key_tags(version, key).is_some_and(|map| !map.is_empty())
        {
            tags.push(key);
        }
    }
    if let Ok(data) = JavaClient::encode_packet(&CUpdateTags::new(&tags)) {
        packets.push(data);
    }
    packets
}

/// Encodes the `CLogin` packet for Beetroot's virtual observer in `world`.
#[must_use]
pub fn build_login_packet(server: &Server, world: &World) -> Option<Bytes> {
    let dimensions: Vec<String> = server
        .dimensions
        .iter()
        .map(|d| d.minecraft_name.to_string())
        .collect();
    let max_players = server
        .advanced_config
        .networking
        .java
        .max_players
        .try_into()
        .unwrap_or(i32::from(u16::MAX));
    let view_distance: i32 = server
        .advanced_config
        .networking
        .java
        .view_distance
        .get()
        .into();
    let sim_distance: i32 = server
        .advanced_config
        .networking
        .java
        .simulation_distance
        .get()
        .into();

    let login = CLogin::new(
        VIRTUAL_CAMERA_ENTITY_ID,
        server.basic_config.hardcore,
        &dimensions,
        max_players.into(),
        view_distance.into(),
        sim_distance.into(),
        false,
        true,
        false,
        PlayerSpawnData::new(
            world.dimension.clone(),
            biome::hash_seed(world.level.seed.0),
            GameMode::Spectator as u8,
            -1,
            false,
            world.is_flat(),
            None,
            VarInt(0),
            world.sea_level.into(),
        ),
        server.advanced_config.networking.java.online_mode,
        true,
    );
    JavaClient::encode_packet(&login).ok()
}

/// Computes a sensible starting camera viewpoint for `world` (above the first player,
/// or above world spawn if no player is present yet).
#[must_use]
pub fn build_camera_init(world: &World) -> LocalPlayerInit {
    let players = world.players.load();
    let (x, y, z, yaw, pitch) = players.first().map_or_else(
        || {
            let info = world.level_info.load();
            (
                f64::from(info.spawn_x) + 0.5,
                f64::from(info.spawn_y) + 10.0,
                f64::from(info.spawn_z) + 0.5,
                info.spawn_yaw,
                info.spawn_pitch,
            )
        },
        |first| {
            let pos = first.position();
            (pos.x, pos.y + 6.0, pos.z, 0.0, 20.0)
        },
    );
    LocalPlayerInit {
        uuid: VIRTUAL_CAMERA_UUID,
        name: VIRTUAL_CAMERA_NAME.to_string(),
        x,
        y,
        z,
        pitch,
        yaw,
        head_yaw: yaw,
        vx: 0.0,
        vy: 0.0,
        vz: 0.0,
        game_mode: GameMode::Spectator as i32,
    }
}

/// Builds a minimal valid snapshot for tick-aligned padding chunks before a dimension
/// has its first player (`config_packets` + `CLogin` + `create_local_player`).
#[must_use]
pub fn build_minimal_padding_snapshot(server: &Server, world: &World) -> Option<Vec<u8>> {
    let config_packets = build_config_packets(server);
    let login_packet = build_login_packet(server, world)?;
    let camera = build_camera_init(world);
    let mut buf = crate::replay::format::SnapshotBuffer::with_capacity(64 * 1024);
    for pkt in &config_packets {
        buf.push_config_packet(pkt.as_ref());
    }
    buf.push_game_packet_bytes(&login_packet);
    buf.push_create_local_player(&camera);
    Some(buf.into_bytes())
}

/// Result of capturing a full world snapshot together with initial entity & chunk tracking maps.
pub struct CapturedWorldSnapshot {
    /// Snapshot payload handed to the background writer thread.
    pub payload: WorldSnapshotPayload,
    /// Initial entity transform table for delta-only 20 Hz movement tracking.
    pub entity_transforms: FxHashMap<i32, LastEntityTransform>,
    /// Initial chunk table (`pos -> light_populated`) for deduplicating live chunk sends.
    pub chunk_revisions: FxHashMap<Vector2<i32>, bool>,
}

/// Captures a full live snapshot of `world` (registries, login, camera, tablist,
/// world state, every loaded chunk, and every active player/entity).
///
/// Also returns the initial entity transform map and chunk revision map for live delta tracking.
#[must_use]
pub fn capture_full_world_snapshot(
    server: &Server,
    world: &World,
    record_mobs: bool,
) -> Option<CapturedWorldSnapshot> {
    let config_packets = build_config_packets(server);
    let login_packet = build_login_packet(server, world)?;
    let local_player = build_camera_init(world);

    let mut world_state_packets = Vec::with_capacity(64);

    // 1. Tablist entries for ALL online players (so skins & capes load cleanly).
    let all_players = server.player_list();
    if let Some(pkt) = encode_player_list_add_batch(&all_players) {
        world_state_packets.push(pkt);
    }

    // 2. World border, time, default spawn position, weather, scoreboard, bossbars
    collect_world_border_packet(world, &mut world_state_packets);
    collect_time_packet(world, &mut world_state_packets);
    collect_spawn_position_packet(world, &mut world_state_packets);
    collect_weather_packets(world, &mut world_state_packets);
    collect_scoreboard_snapshot(world, &mut world_state_packets);
    collect_bossbar_packets(server, &mut world_state_packets);

    // 8. Every loaded chunk in this dimension (reusing encoded_chunk_cache on hits!)
    let mut chunks = Vec::with_capacity(world.level.loaded_chunks.len());
    let mut chunk_revisions =
        FxHashMap::with_capacity_and_hasher(world.level.loaded_chunks.len(), FxBuildHasher);
    for entry in world.level.loaded_chunks.iter() {
        let pos = *entry.key();
        let sync_chunk = entry.value().clone();
        let light_populated = sync_chunk.light_populated.load(Ordering::Acquire);
        let encoded = world.encoded_chunk_cache.get(&pos).and_then(|cached| {
            let matches_arc = cached
                .chunk_ref
                .upgrade()
                .is_some_and(|held| Arc::ptr_eq(&held, &sync_chunk));
            let fresh = matches_arc
                && cached.content_revision == sync_chunk.content_revision.load(Ordering::Acquire)
                && cached.block_entity_revision
                    == sync_chunk
                        .block_entity_snapshot_revision
                        .load(Ordering::Acquire)
                && cached.light_populated == light_populated;
            fresh.then(|| cached.payload.clone())
        });
        chunk_revisions.insert(pos, light_populated);
        chunks.push(SnapshotChunk {
            pos,
            light_populated,
            encoded,
            chunk: sync_chunk,
        });
    }

    // 9. Every active player and (if record_mobs) entity in this dimension
    let world_players = world.players.load();
    let world_entities = world.entities.load();
    let est_entities = world_players.len() + if record_mobs { world_entities.len() } else { 0 };
    let mut entity_packets = Vec::with_capacity(est_entities * 3);
    let mut entity_transforms = FxHashMap::with_capacity_and_hasher(est_entities, FxBuildHasher);

    for player in world_players.iter() {
        let entity_arc: Arc<dyn EntityBase> = player.clone();
        let entity_id = player.entity_id();
        encode_entity_spawn_bundle(entity_arc.as_ref(), &mut entity_packets);
        entity_transforms.insert(
            entity_id,
            LastEntityTransform::from_entity(entity_arc.as_ref()),
        );
    }

    if record_mobs {
        for entity in world_entities.iter() {
            let base = entity.get_entity();
            if base.is_removed() || base.entity_type.client_tracking_range == 0 {
                continue;
            }
            let entity_id = base.entity_id;
            encode_entity_spawn_bundle(entity.as_ref(), &mut entity_packets);
            entity_transforms.insert(entity_id, LastEntityTransform::from_entity(entity.as_ref()));
        }
    }

    let payload = WorldSnapshotPayload {
        config_packets,
        login_packet,
        local_player,
        world_state_packets,
        chunks,
        loaded_chunks: world.level.loaded_chunks.clone(),
        biome_zoom_seed: biome::hash_seed(world.level.seed.0),
        has_skylight: world.dimension.has_skylight,
        entity_packets,
    };

    Some(CapturedWorldSnapshot {
        payload,
        entity_transforms,
        chunk_revisions,
    })
}

/// Encodes a `CPlayerInfoUpdate` packet adding a batch of players (with skins/properties).
#[must_use]
pub fn encode_player_list_add_batch(players: &[Arc<Player>]) -> Option<Bytes> {
    if players.is_empty() {
        return None;
    }
    let data: Vec<_> = players
        .iter()
        .map(|p| (p, p.gameprofile.properties.load(), p.get_tab_list_name()))
        .collect();
    let actions_per_player: Vec<Vec<PlayerAction<'_>>> = data
        .iter()
        .map(|(player, properties, display_name)| {
            vec![
                PlayerAction::AddPlayer {
                    name: &player.gameprofile.name,
                    properties,
                },
                PlayerAction::UpdateGameMode(VarInt(player.gamemode.load() as i32)),
                PlayerAction::UpdateListed(player.tab_list_listed.load(Ordering::Relaxed)),
                PlayerAction::UpdateLatency(VarInt(
                    player.tab_list_latency.load(Ordering::Relaxed),
                )),
                PlayerAction::UpdateDisplayName(display_name.as_ref()),
                PlayerAction::UpdateListOrder(VarInt(
                    player.tab_list_order.load(Ordering::Relaxed),
                )),
                PlayerAction::UpdateHat(true),
            ]
        })
        .collect();

    let flags = (PlayerInfoFlags::ADD_PLAYER
        | PlayerInfoFlags::UPDATE_GAME_MODE
        | PlayerInfoFlags::UPDATE_LISTED
        | PlayerInfoFlags::UPDATE_LATENCY
        | PlayerInfoFlags::UPDATE_DISPLAY_NAME
        | PlayerInfoFlags::UPDATE_LIST_PRIORITY
        | PlayerInfoFlags::UPDATE_HAT)
        .bits();

    let entries: Vec<_> = players
        .iter()
        .zip(&actions_per_player)
        .map(
            |(player, actions)| pumpkin_protocol::java::client::play::Player {
                uuid: player.gameprofile.id,
                actions,
            },
        )
        .collect();

    JavaClient::encode_packet(&CPlayerInfoUpdate::new(flags, &entries)).ok()
}

/// Encodes a `CPlayerInfoUpdate` packet adding a single player (used for live player joins).
#[must_use]
pub fn encode_single_player_list_add(player: &Arc<Player>) -> Option<Bytes> {
    encode_player_list_add_batch(std::slice::from_ref(player))
}

/// Encodes the complete spawn packet sequence for an entity or player (spawn + metadata +
/// skin parts + equipment + effects + passengers + leash + velocity).
#[allow(clippy::too_many_lines)]
pub fn encode_entity_spawn_bundle(entity: &dyn EntityBase, out: &mut Vec<Bytes>) {
    let base = entity.get_entity();
    let entity_id = base.entity_id;

    // 1. Spawn entity packet
    let mut spawn_packet = base.create_spawn_packet();
    spawn_packet.data = entity.java_spawn_data();
    if let Ok(data) = JavaClient::encode_packet(&spawn_packet) {
        out.push(data);
    }

    // 2. Spawn-specific metadata (items, item frames, eyes of ender, etc.)
    if let Some(meta) = entity.java_spawn_metadata(CURRENT_MC_VERSION) {
        let meta_packet = CSetEntityMetadata::new(entity_id.into(), meta);
        if let Ok(data) = JavaClient::encode_packet(&meta_packet) {
            out.push(data);
        }
    }

    // 3. Player skin customization layers & held item/equipment
    if let Some(player) = entity.get_player() {
        let skin_parts = player.config.load().skin_parts;
        let mut buf = Vec::new();
        for meta in [
            Metadata::new(
                pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMISATION,
                skin_parts,
            ),
            Metadata::new(
                pumpkin_data::tracked_data::player::PLAYER_MODE_CUSTOMIZATION_ID,
                skin_parts,
            ),
        ] {
            let _ = meta.write(&mut buf, &CURRENT_MC_VERSION);
        }
        buf.put_u8(255);
        if let Ok(data) =
            JavaClient::encode_packet(&CSetEntityMetadata::new(entity_id.into(), buf.into()))
        {
            out.push(data);
        }

        // Player held item + armor/offhand
        let held_item = player.inventory.held_item();
        let mut equipment = Vec::with_capacity(6);
        if !held_item.is_empty() {
            equipment.push((
                pumpkin_data::data_component_impl::EquipmentSlot::MAIN_HAND.discriminant(),
                ItemStackSerializer::from(held_item),
            ));
        }
        if let Ok(gear) = player.inventory.entity_equipment.try_lock() {
            for (slot, stack) in &gear.equipment {
                if !stack.is_empty() {
                    equipment.push((
                        slot.discriminant(),
                        ItemStackSerializer::from(stack.clone()),
                    ));
                }
            }
        }
        if !equipment.is_empty()
            && let Ok(data) =
                JavaClient::encode_packet(&CSetEquipment::new(entity_id.into(), equipment))
        {
            out.push(data);
        }
    } else if let Some(living) = entity.get_living_entity()
        && let Ok(gear) = living.entity_equipment.try_lock()
    {
        let equipment: Vec<_> = gear
            .equipment
            .iter()
            .filter(|(_, stack)| !stack.is_empty())
            .map(|(slot, stack)| {
                (
                    slot.discriminant(),
                    ItemStackSerializer::from(stack.clone()),
                )
            })
            .collect();
        if !equipment.is_empty()
            && let Ok(data) =
                JavaClient::encode_packet(&CSetEquipment::new(entity_id.into(), equipment))
        {
            out.push(data);
        }
    }

    // 4. Non-default synched entity metadata (poses, crouching, swimming, fire, glowing, etc.)
    if let Some(non_default) = base
        .synched_data
        .get_non_default_values_for_version(&CURRENT_MC_VERSION)
        && let Ok(data) =
            JavaClient::encode_packet(&CSetEntityMetadata::new(entity_id.into(), non_default))
    {
        out.push(data);
    }

    // 5. Head rotation for living entities / players
    if entity.get_living_entity().is_some() || entity.get_player().is_some() {
        let head_yaw = base.head_yaw.load();
        let head_rot = CHeadRot::new(
            entity_id.into(),
            (head_yaw * 256.0 / 360.0).rem_euclid(256.0) as u8,
        );
        if let Ok(data) = JavaClient::encode_packet(&head_rot) {
            out.push(data);
        }
    }

    // 6. Active potion effects
    if let Some(living) = entity.get_living_entity()
        && let Ok(effects) = living.active_effects.try_lock()
    {
        for effect in effects.values() {
            let (packet, _) = crate::entity::effect::effect_update_packets(
                entity_id,
                effect,
                false,
                pumpkin_protocol::bedrock::client::CMobEffect::EVENT_ADD,
            );
            if let Ok(data) = JavaClient::encode_packet(&packet) {
                out.push(data);
            }
        }
    }

    // 7. Non-trivial velocity
    let vel = base.velocity.load();
    if vel.length_squared() > 1e-4
        && let Ok(data) = JavaClient::encode_packet(&CEntityVelocity::new(entity_id.into(), vel))
    {
        out.push(data);
    }

    // 8. Leash holder
    if let Some(holder) = base.get_leash_holder()
        && let Ok(data) = JavaClient::encode_packet(&CSetEntityLink::new(
            entity_id,
            holder.get_entity().entity_id,
            true,
        ))
    {
        out.push(data);
    }

    // 9. Passengers
    if let Ok(passengers) = base.passengers.try_lock()
        && !passengers.is_empty()
    {
        let ids: Vec<VarInt> = passengers
            .iter()
            .map(|p| VarInt(p.get_entity().entity_id))
            .collect();
        if let Ok(data) = JavaClient::encode_packet(&CSetPassengers::new(VarInt(entity_id), &ids)) {
            out.push(data);
        }
    }
}

/// Collector implementing `ScoreboardTarget` so we can snapshot scoreboard packets cleanly.
struct ScoreboardPacketCollector(std::sync::Mutex<Vec<Bytes>>);

impl ScoreboardTarget for ScoreboardPacketCollector {
    fn send_je<J: pumpkin_protocol::ClientPacket + Sync>(&self, je_packet: &J) {
        if let Ok(data) = JavaClient::encode_packet(je_packet) {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(data);
        }
    }

    fn send_bedrock<B: pumpkin_protocol::BClientPacket + Sync>(&self, _be_packet: &B) {}
}

fn collect_world_border_packet(world: &World, out: &mut Vec<Bytes>) {
    let wb = world
        .worldborder
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Ok(pkt) = JavaClient::encode_packet(&CInitializeWorldBorder::new(
        wb.center_x,
        wb.center_z,
        wb.old_diameter,
        wb.new_diameter,
        wb.speed.into(),
        wb.portal_teleport_boundary.into(),
        wb.warning_blocks.into(),
        wb.warning_time.into(),
    )) {
        out.push(pkt);
    }
}

fn collect_time_packet(world: &World, out: &mut Vec<Bytes>) {
    let advance_time = world.level_info.load().game_rules.advance_time;
    let lt = world
        .level_time
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let (total_ticks, partial_tick, rate) = lt.pack_network_state(advance_time);
    if let Ok(pkt) = JavaClient::encode_packet(&CUpdateTime::new_clock(
        lt.world_age,
        0,
        total_ticks,
        partial_tick,
        rate,
    )) {
        out.push(pkt);
    }
}

fn collect_spawn_position_packet(world: &World, out: &mut Vec<Bytes>) {
    let info = world.level_info.load();
    let spawn_pos = BlockPos::new(info.spawn_x, info.spawn_y, info.spawn_z);
    if let Ok(pkt) = JavaClient::encode_packet(&CPlayerSpawnPosition::new(
        spawn_pos,
        info.spawn_yaw,
        info.spawn_pitch,
        world.dimension.minecraft_name.to_string(),
    )) {
        out.push(pkt);
    }
}

fn collect_weather_packets(world: &World, out: &mut Vec<Bytes>) {
    let weather = world
        .weather
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if weather.raining
        && let Ok(pkt) = JavaClient::encode_packet(&CGameEvent::new(GameEvent::BeginRaining, 0.0))
    {
        out.push(pkt);
    }
    if weather.rain_level > 0.0
        && let Ok(pkt) = JavaClient::encode_packet(&CGameEvent::new(
            GameEvent::RainLevelChange,
            weather.rain_level,
        ))
    {
        out.push(pkt);
    }
    if weather.thunder_level > 0.0
        && let Ok(pkt) = JavaClient::encode_packet(&CGameEvent::new(
            GameEvent::ThunderLevelChange,
            weather.thunder_level,
        ))
    {
        out.push(pkt);
    }
}

fn collect_bossbar_packets(server: &Server, out: &mut Vec<Bytes>) {
    let bossbars = server
        .bossbars
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for custom in bossbars.custom_bossbars.values() {
        if !custom.visible {
            continue;
        }
        let bar = &custom.bossbar_data;
        let action = BosseventAction::Add {
            title: bar.title.clone(),
            health: bar.health,
            color: VarInt(bar.color as i32),
            division: VarInt(bar.division as i32),
            flags: bar.flags.bits(),
        };
        if let Ok(pkt) = JavaClient::encode_packet(&CBossEvent::new(&bar.uuid, action)) {
            out.push(pkt);
        }
    }
}

fn collect_scoreboard_snapshot(world: &World, out: &mut Vec<Bytes>) {
    let scoreboard = world
        .scoreboard
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let collector = ScoreboardPacketCollector(std::sync::Mutex::new(Vec::new()));
    scoreboard.send_snapshot_to_target(&collector);
    let collected = collector
        .0
        .into_inner()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    out.extend(collected);
}

/// Helper to read `Vector3<f64>` as `[f32; 3]` for Flashback markers.
#[must_use]
pub const fn vec3_to_marker_pos(pos: Vector3<f64>) -> [f32; 3] {
    [pos.x as f32, pos.y as f32, pos.z as f32]
}
