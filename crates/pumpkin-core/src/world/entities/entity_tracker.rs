use std::cell::OnceCell;
use std::sync::atomic::{
    AtomicBool, AtomicI64, AtomicU32,
    Ordering::{self, Relaxed},
};
use std::sync::{Arc, Mutex, PoisonError, RwLock, RwLockReadGuard};

use bytes::{BufMut, Bytes};
use crossbeam::atomic::AtomicCell;
use dashmap::DashMap;
use pumpkin_config::beetroot::{CrowdLodConfig, LodTierConfig};
use pumpkin_data::entity::EntityType;
use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_protocol::bedrock::client::level_event::CVibrationSignal;
use pumpkin_protocol::bedrock::client::move_actor_delta::{
    CMoveActorDelta, MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW, MOVE_ACTOR_DELTA_FLAG_HAS_PITCH,
    MOVE_ACTOR_DELTA_FLAG_HAS_X, MOVE_ACTOR_DELTA_FLAG_HAS_Y, MOVE_ACTOR_DELTA_FLAG_HAS_YAW,
    MOVE_ACTOR_DELTA_FLAG_HAS_Z, MOVE_ACTOR_DELTA_FLAG_ON_GROUND,
};
use pumpkin_protocol::bedrock::client::player_list::CPlayerList;
use pumpkin_protocol::bedrock::client::remove_actor::CRemoveActor;
use pumpkin_protocol::bedrock::client::set_actor_data::{
    CSetActorData, PropertySyncData, SyncedActorDataList,
};
use pumpkin_protocol::bedrock::client::{CMovePlayer, CSetActorMotion};
use pumpkin_protocol::codec::item_stack_seralizer::ItemStackSerializer;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::codec::var_long::VarLong;
use pumpkin_protocol::codec::{var_uint::VarUInt, var_ulong::VarULong};
use pumpkin_protocol::java::client::play::{
    CEntityPositionSync, CEntityVelocity, CHeadRot, CMoveMinecartAlongTrack, CProjectilePower,
    CRemoveEntities, CSetEntityMetadata, CSetEquipment, CSetPassengers, CUpdateEntityPos,
    CUpdateEntityPosRot, CUpdateEntityRot, Metadata, MinecartStep,
};
use pumpkin_protocol::ser::NetworkReadExt;
use pumpkin_protocol::serial::{PacketRead, PacketWrite};
use pumpkin_protocol::{BClientPacket, ClientPacket, Packet, packet::MultiVersionJavaPacket};
use pumpkin_util::GameMode;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_util::math::vector3::Vector3;
use pumpkin_util::math::{pack_degrees, position::chunk_section_from_pos};
use pumpkin_world::cylindrical_chunk_iterator::Cylindrical;
use rayon::prelude::*;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use uuid::Uuid;

use crate::entity::decoration::item_frame::ItemFrameEntity;
use crate::entity::player::Player;
use crate::entity::{Entity, EntityBase};
use crate::net::ClientPlatform;
use crate::net::java::JavaClient;
use crate::world::World;
use crate::world::chunker::get_view_distance;

/// Vanilla `ServerEntity.sendChanges`: framed maps are synced every 10 tracker ticks.
const ITEM_FRAME_MAP_UPDATE_INTERVAL: u32 = 10;
/// Distance squared threshold (`4` blocks) that bypasses player move throttling immediately.
const PLAYER_MOVE_URGENT_DIST_SQ: f64 = 16.0;

#[inline]
fn lod_tier_due(world_age: i64, entity_id: i32, base_interval: u64, tier_interval: u64) -> bool {
    let base = base_interval.max(1);
    let stride = tier_interval.max(base).div_ceil(base);
    let cycle = (world_age.max(0) as u64) / base;
    cycle.wrapping_add(entity_id as u64).is_multiple_of(stride)
}

/// Vanilla `VecDeltaCodec.encode`: Java `Math.round` on the 1/4096
fn encode_pos(value: f64) -> i64 {
    (value * 4096.0 + 0.5).floor() as i64
}

/// Vanilla `ServerEntity.sendChanges` packet choice.
#[derive(Clone, Copy)]
enum MoveSync {
    Pos(Vector3<i16>),
    Rot,
    PosRot(Vector3<i16>),
    Absolute,
}

impl MoveSync {
    const fn sends_position(self) -> bool {
        !matches!(self, Self::Rot)
    }

    const fn sends_rotation(self) -> bool {
        !matches!(self, Self::Pos(_))
    }
}

/// Squared hysteresis multiplier (`1.15^2`) applied when unpairing already-visible
/// players under `max-visible-players` so players near the crowd boundary don't flicker.
const VIS_HYSTERESIS_SQ_MULT: f64 = 1.3225;

/// Maps a world XZ position to an 8×8-block spatial cell for cached crowd LOD cutoffs.
#[inline]
const fn crowd_cell(pos: Vector3<f64>) -> Vector2<i32> {
    let bx = if pos.x.is_finite() {
        pos.x.floor() as i32
    } else {
        0
    };
    let bz = if pos.z.is_finite() {
        pos.z.floor() as i32
    } else {
        0
    };
    Vector2::new(bx >> 3, bz >> 3)
}

#[derive(Clone, Copy)]
struct ChunkCrowdCutoffsSq {
    full: f64,
    half: f64,
    vis: f64,
}

impl ChunkCrowdCutoffsSq {
    const UNLIMITED: Self = Self {
        full: f64::INFINITY,
        half: f64::INFINITY,
        vis: f64::INFINITY,
    };
}

struct CrowdCutoffCache {
    last_tick: i64,
    player_count: usize,
    full_max: usize,
    half_max: usize,
    max_visible: usize,
    hide_chunks: u32,
    per_chunk: FxHashMap<Vector2<i32>, ChunkCrowdCutoffsSq>,
}

impl Default for CrowdCutoffCache {
    fn default() -> Self {
        Self {
            last_tick: i64::MIN,
            player_count: 0,
            full_max: 0,
            half_max: 0,
            max_visible: 0,
            hide_chunks: 0,
            per_chunk: FxHashMap::default(),
        }
    }
}

#[derive(Clone, Copy)]
struct PlayerViewSnapshot<'a> {
    player: &'a Arc<Player>,
    entity_id: i32,
    tracker_slot: usize,
    pos: Vector3<f64>,
    watched: Cylindrical,
    view_distance: i32,
    ready_chunks: &'a FxHashSet<Vector2<i32>>,
    vis_cutoff_sq: f64,
}

#[derive(Clone, Copy)]
struct PendingPlayerMove {
    last_pos: Vector3<f64>,
    pos: Vector3<f64>,
    start_yaw: u8,
    start_pitch: u8,
    start_head_yaw: u8,
    on_ground: bool,
    pos_changed: bool,
    rot_changed: bool,
}

struct EncodedJavaBatch {
    raw_packets: Vec<Bytes>,
    framed_uncompressed: Bytes,
    framed_compressed_zero: Bytes,
    max_raw_len: usize,
}

impl EncodedJavaBatch {
    fn from_raw(raw_packets: Vec<Bytes>) -> Self {
        let total_len: usize = raw_packets.iter().map(Bytes::len).sum();
        let mut framed_uncompressed = Vec::with_capacity(total_len + raw_packets.len() * 2);
        let mut framed_compressed_zero = Vec::with_capacity(total_len + raw_packets.len() * 3);
        let mut max_raw_len = 0usize;
        for raw in &raw_packets {
            max_raw_len = max_raw_len.max(raw.len());
            JavaClient::append_uncompressed_wire_frame(raw, false, &mut framed_uncompressed);
            JavaClient::append_uncompressed_wire_frame(raw, true, &mut framed_compressed_zero);
        }
        Self {
            raw_packets,
            framed_uncompressed: Bytes::from(framed_uncompressed),
            framed_compressed_zero: Bytes::from(framed_compressed_zero),
            max_raw_len,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct TierAnchor {
    q_x: i64,
    q_y: i64,
    q_z: i64,
    yaw: u8,
    pitch: u8,
    head: u8,
}

impl TierAnchor {
    const fn from_quantized(q_now: (i64, i64, i64), yaw: u8, pitch: u8, head: u8) -> Self {
        Self {
            q_x: q_now.0,
            q_y: q_now.1,
            q_z: q_now.2,
            yaw,
            pitch,
            head,
        }
    }
}

#[derive(Default, Clone, Copy)]
struct PlayerTierAnchors {
    half: Option<TierAnchor>,
    quarter: Option<TierAnchor>,
    crowd: Option<TierAnchor>,
}

impl PlayerTierAnchors {
    const fn reset_all(&mut self, anchor: TierAnchor) {
        self.half = Some(anchor);
        self.quarter = Some(anchor);
        self.crowd = Some(anchor);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TierDeltaChoice {
    None,
    Delta {
        delta: Option<Vector3<i16>>,
        body_rot_changed: bool,
        head_changed: bool,
    },
    Absolute,
}

fn packed_angle_diff(a: u8, b: u8) -> u8 {
    let d = a.wrapping_sub(b);
    d.min(d.wrapping_neg())
}

fn compute_tier_delta(
    anchor: Option<TierAnchor>,
    q_now: (i64, i64, i64),
    yaw: u8,
    pitch: u8,
    head: u8,
    include_head_rot: bool,
    rot_deadzone: u8,
) -> TierDeltaChoice {
    let Some(prev) = anchor else {
        return TierDeltaChoice::Absolute;
    };
    let q_dx = q_now.0 - prev.q_x;
    let q_dy = q_now.1 - prev.q_y;
    let q_dz = q_now.2 - prev.q_z;
    let pos_changed = q_dx != 0 || q_dy != 0 || q_dz != 0;
    let body_rot_changed = if rot_deadzone == 0 {
        yaw != prev.yaw || pitch != prev.pitch
    } else {
        packed_angle_diff(yaw, prev.yaw) >= rot_deadzone
            || packed_angle_diff(pitch, prev.pitch) >= rot_deadzone
    };
    let head_changed = include_head_rot && head != prev.head;
    if !pos_changed && !body_rot_changed && !head_changed {
        return TierDeltaChoice::None;
    }
    if !pos_changed {
        return TierDeltaChoice::Delta {
            delta: None,
            body_rot_changed,
            head_changed,
        };
    }
    let dx_blocks = (q_dx as f64) / 4096.0;
    let dy_blocks = (q_dy as f64) / 4096.0;
    let dz_blocks = (q_dz as f64) / 4096.0;
    let delta_blocks_sq =
        dx_blocks.mul_add(dx_blocks, dy_blocks.mul_add(dy_blocks, dz_blocks * dz_blocks));
    match (i16::try_from(q_dx), i16::try_from(q_dy), i16::try_from(q_dz)) {
        (Ok(x), Ok(y), Ok(z)) if delta_blocks_sq < 64.0 => TierDeltaChoice::Delta {
            delta: Some(Vector3::new(x, y, z)),
            body_rot_changed,
            head_changed,
        },
        _ => TierDeltaChoice::Absolute,
    }
}

#[expect(clippy::too_many_arguments)]
fn encode_tier_delta_batch(
    entity_id: i32,
    anchor: &mut Option<TierAnchor>,
    current_pos: Vector3<f64>,
    q_now: (i64, i64, i64),
    yaw_f: f32,
    pitch_f: f32,
    head_f: f32,
    yaw: u8,
    pitch: u8,
    head: u8,
    on_ground: bool,
    include_head_rot: bool,
    rot_deadzone: u8,
    meta_bytes: Option<&Bytes>,
) -> Option<EncodedJavaBatch> {
    let choice = compute_tier_delta(
        *anchor,
        q_now,
        yaw,
        pitch,
        head,
        include_head_rot,
        rot_deadzone,
    );
    let now_anchor = TierAnchor::from_quantized(q_now, yaw, pitch, head);
    let id = VarInt(entity_id);
    let mut raw = Vec::with_capacity(3);
    if let Some(meta) = meta_bytes {
        raw.push(meta.clone());
    }
    match choice {
        TierDeltaChoice::None => {}
        TierDeltaChoice::Delta {
            delta,
            body_rot_changed,
            head_changed,
        } => {
            match (delta, body_rot_changed) {
                (Some(d), true) => push_encoded_java_packet(
                    &mut raw,
                    &CUpdateEntityPosRot::new(id, d, yaw, pitch, on_ground),
                ),
                (Some(d), false) => {
                    push_encoded_java_packet(&mut raw, &CUpdateEntityPos::new(id, d, on_ground));
                }
                (None, true) => push_encoded_java_packet(
                    &mut raw,
                    &CUpdateEntityRot::new(id, yaw, pitch, on_ground),
                ),
                (None, false) => {}
            }
            if head_changed {
                push_encoded_java_packet(&mut raw, &CHeadRot::new(id, head));
            }
            *anchor = Some(TierAnchor {
                q_x: now_anchor.q_x,
                q_y: now_anchor.q_y,
                q_z: now_anchor.q_z,
                yaw: if body_rot_changed {
                    yaw
                } else {
                    anchor.map_or(yaw, |prev| prev.yaw)
                },
                pitch: if body_rot_changed {
                    pitch
                } else {
                    anchor.map_or(pitch, |prev| prev.pitch)
                },
                head: if head_changed {
                    head
                } else {
                    anchor.map_or(head, |prev| prev.head)
                },
            });
        }
        TierDeltaChoice::Absolute => {
            push_encoded_java_packet(
                &mut raw,
                &CEntityPositionSync::new(
                    id,
                    current_pos,
                    Vector3::new(0.0, 0.0, 0.0),
                    yaw_f,
                    pitch_f,
                    head_f,
                    on_ground,
                ),
            );
            push_encoded_java_packet(&mut raw, &CHeadRot::new(id, head));
            *anchor = Some(now_anchor);
        }
    }
    (!raw.is_empty()).then(|| EncodedJavaBatch::from_raw(raw))
}

struct PlayerTickUpdate {
    tracked: Arc<TrackedEntity>,
    pos: Vector3<f64>,
    force_pos_sync: bool,
    half_tier_due: bool,
    quarter_tier_due: bool,
    crowd_tier_due: bool,
    full: EncodedJavaBatch,
    /// Metadata-only batch (`CSetEntityMetadata`) for off-tick non-crowd LOD viewers.
    meta_only: Option<EncodedJavaBatch>,
    /// Drift-free delta (or fallback sync) batch for half-rate LOD viewers.
    half: Option<EncodedJavaBatch>,
    /// Drift-free delta (or fallback sync) batch for quarter-rate LOD viewers.
    quarter: Option<EncodedJavaBatch>,
    /// Drift-free delta (or fallback sync) batch for crowd-throttled LOD viewers.
    crowd: Option<EncodedJavaBatch>,
    /// Drift-free absolute position + head rotation sync batch for teleports/periodic resyncs.
    sync: Option<EncodedJavaBatch>,
}

fn push_encoded_java_packet<P: ClientPacket>(out: &mut Vec<Bytes>, packet: &P) {
    match JavaClient::encode_packet(packet) {
        Ok(data) => out.push(data),
        Err(pumpkin_protocol::ser::WritingError::UnsupportedVersion(_)) => {}
        Err(err) => {
            tracing::error!(
                "Failed to serialize packet {}: {}",
                std::any::type_name::<P>(),
                err
            );
        }
    }
}

#[derive(Clone, Copy)]
struct EntityMoveState {
    entity_chunk: Vector2<i32>,
    chunk_changed: bool,
    moved: bool,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BedrockUpdate {
    Hand(u8),
    Armor,
    Effect(i32),
    Link {
        vehicle: i64,
        rider: i64,
        replacement_role: Option<u8>,
    },
}

impl BedrockUpdate {
    fn overlaps(self, entity_id: i32, mut payload: &[u8]) -> bool {
        use pumpkin_protocol::bedrock::client::{
            CMobEffect, mob_armor_equipment::CMobArmorEquipment, mob_equipment::CMobEquipment,
        };
        let Ok(packet) = VarUInt::read(&mut payload) else {
            return false;
        };
        if !matches!(self, Self::Link { .. })
            && !VarULong::read(&mut payload).is_ok_and(|actor| actor.0 == entity_id as u64)
        {
            return false;
        }
        let id = packet.0 as i32;
        match self {
            Self::Link {
                vehicle,
                rider,
                replacement_role,
            } => {
                id == pumpkin_protocol::bedrock::client::CSetActorLink::PACKET_ID
                    && VarLong::read(&mut payload).is_ok_and(|id| id.0 == vehicle)
                    && VarLong::read(&mut payload).is_ok_and(|id| id.0 == rider)
                    && u8::read(&mut payload)
                        .is_ok_and(|kind| kind != 0 && Some(kind) != replacement_role)
            }
            // MobEquipment ends in the inventory container ID.
            Self::Hand(container) => {
                id == CMobEquipment::PACKET_ID && payload.last() == Some(&container)
            }
            Self::Armor => id == CMobArmorEquipment::PACKET_ID,
            Self::Effect(effect) => {
                id == CMobEffect::PACKET_ID
                    && u8::read(&mut payload).is_ok()
                    && VarInt::read(&mut payload).is_ok_and(|e| e.0 == effect)
            }
        }
    }
}

/// Replaceable metadata belongs to one pairing. A new pairing gets a complete
/// snapshot from `AddActor`, even if the previous client rejected an update.
#[derive(Default)]
pub(crate) struct PendingActorData {
    updates: Mutex<FxHashMap<Uuid, PendingUpdate>>,
}

struct PendingUpdate {
    viewer: std::sync::Weak<TrackingViewer>,
    packet: Arc<CSetActorData>,
    retries: u8,
    skip_ticks: u8,
}

impl PendingActorData {
    fn updates(&self) -> std::sync::MutexGuard<'_, FxHashMap<Uuid, PendingUpdate>> {
        self.updates.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn retry(&self, world: &World, id: i32) {
        if self.updates().is_empty() {
            return;
        }
        if let Some(tracked) = world.entity_tracker.get_tracked_entity(id) {
            self.send(&tracked, None);
        } else {
            self.updates().clear();
        }
    }

    pub(crate) fn send(&self, tracked: &TrackedEntity, data: Option<&SyncedActorDataList>) {
        let packet_for = |actor_data| {
            Arc::new(CSetActorData {
                target_runtime_id: VarULong(tracked.entity_id as u64),
                actor_data,
                synced_properties: PropertySyncData::default(),
                tick: VarULong(0),
            })
        };
        let fresh = data.cloned().map(packet_for);
        let viewers = tracked.bedrock_viewers();
        let mut pending = self.updates();
        pending.retain(|_, entry| entry.viewer.strong_count() > 0);
        let mut sends = Vec::new();
        for viewer in viewers {
            let id = viewer.player.gameprofile.id;
            let spawn_queued = viewer.bedrock_spawn_queued.load(Ordering::Acquire);
            let pairing = Arc::downgrade(&viewer);
            let previous = pending
                .get_mut(&id)
                .filter(|old| old.viewer.ptr_eq(&pairing));
            let packet = if let Some(fresh) = &fresh {
                let packet = previous.map_or_else(
                    || fresh.clone(),
                    |old| {
                        let mut merged = old.packet.actor_data.clone();
                        merged.0.extend(fresh.actor_data.0.clone());
                        packet_for(merged)
                    },
                );
                pending.insert(
                    id,
                    PendingUpdate {
                        viewer: pairing,
                        packet: packet.clone(),
                        retries: 0,
                        skip_ticks: 0,
                    },
                );
                packet
            } else if let Some(old) = previous {
                if !spawn_queued {
                    continue;
                }
                // Retry promptly after transient rejection. A persistent veto
                // should cost at most one attempt per second after two retries.
                if old.skip_ticks > 0 {
                    old.skip_ticks -= 1;
                    continue;
                }
                old.retries = old.retries.saturating_add(1);
                if old.retries >= 2 {
                    old.skip_ticks = 19;
                }
                old.packet.clone()
            } else {
                continue;
            };
            // An AddActor observer can synchronously publish newer metadata.
            // Keep it pending until this pairing has actually queued the actor.
            if spawn_queued {
                sends.push((viewer, packet));
            }
        }
        drop(pending);
        for (viewer, packet) in sends {
            let id = viewer.player.gameprofile.id;
            let current = |updates: &FxHashMap<Uuid, PendingUpdate>| {
                updates
                    .get(&id)
                    .is_some_and(|update| Arc::ptr_eq(&update.packet, &packet))
            };
            if !current(&self.updates()) {
                continue;
            }
            // Observers run before the guard is acquired. A nested update
            // supersedes the older packet through enqueue and acknowledgment.
            let sent = tracked.send_bedrock_viewer(&viewer, packet.as_ref(), || {
                let updates = self.updates();
                current(&updates).then_some(updates)
            });
            if sent {
                let mut updates = self.updates();
                if current(&updates) {
                    updates.remove(&id);
                }
            }
        }
    }
}

struct TrackingViewer {
    tracker_slot: usize,
    bedrock_spawn_queued: AtomicBool,
    forgotten: AtomicBool,
    player: Arc<Player>,
}

#[derive(Default)]
struct ViewerSet {
    map: FxHashMap<Uuid, Arc<TrackingViewer>>,
    bits: Vec<u64>,
}

#[inline]
fn bitset_has(bits: &[u64], slot: usize) -> bool {
    bits.get(slot >> 6)
        .is_some_and(|word| (word & (1u64 << (slot & 63))) != 0)
}

impl ViewerSet {
    #[inline]
    fn set_bit(&mut self, slot: usize) {
        if slot == usize::MAX {
            return;
        }
        let word = slot >> 6;
        if word >= self.bits.len() {
            self.bits.resize(word + 1, 0);
        }
        if let Some(entry) = self.bits.get_mut(word) {
            *entry |= 1u64 << (slot & 63);
        }
    }

    #[inline]
    fn clear_bit(&mut self, slot: usize) {
        if slot == usize::MAX {
            return;
        }
        if let Some(entry) = self.bits.get_mut(slot >> 6) {
            *entry &= !(1u64 << (slot & 63));
        }
    }

    #[inline]
    fn has_bit(&self, slot: usize) -> bool {
        bitset_has(&self.bits, slot)
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    #[inline]
    fn contains_player(&self, player: &Player) -> bool {
        let slot = player.tracker_slot.load(Relaxed);
        if slot == usize::MAX {
            self.map.contains_key(&player.gameprofile.id)
        } else {
            self.has_bit(slot)
        }
    }

    #[inline]
    fn clear_bits(&mut self) {
        self.bits.clear();
    }
}

pub struct TrackedEntity {
    pub entity: Arc<dyn EntityBase>,
    pub entity_id: i32,
    pub tracking_range: u32,
    pub update_interval: u32,
    pub track_deltas: bool,
    seen_by: RwLock<ViewerSet>,
    viewer_count: AtomicU32,
    retired: AtomicBool,
    /// Bedrock players in `seen_by`.
    bedrock_watchers: AtomicU32,
    indexed_chunk: AtomicCell<Vector2<i32>>,
    pub last_section_pos: AtomicCell<Vector3<i32>>,
    pos_dirty: AtomicBool,
    pending_player_move: Mutex<Option<PendingPlayerMove>>,
    player_tier_anchors: Mutex<PlayerTierAnchors>,
    last_player_move_flush_tick: AtomicI64,
    tick_count: AtomicU32,
    teleport_delay: AtomicU32,
    was_on_ground: AtomicBool,
    was_riding: AtomicBool,
    bedrock_pos: AtomicCell<Vector3<f64>>,
    /// Packed pitch, yaw, head yaw.
    bedrock_rot: AtomicCell<[u8; 3]>,
}

impl TrackedEntity {
    #[must_use]
    pub fn new(
        entity: Arc<dyn EntityBase>,
        range: u32,
        update_interval: u32,
        track_deltas: bool,
    ) -> Self {
        let base = entity.get_entity();
        let entity_id = base.entity_id;
        let pos = entity.tracking_position();
        let on_ground = base.on_ground.load(Relaxed);
        let bedrock_pos = entity.bedrock_pos();
        let rot = [
            pack_degrees(base.pitch.load()),
            pack_degrees(base.yaw.load()),
            pack_degrees(base.head_yaw.load()),
        ];
        // Vanilla `ServerEntity` ctor: sync state starts at the current values.
        base.last_sent_pos.store(pos);
        base.last_sent_velocity.store(base.velocity.load());
        base.last_sent_pitch.store(rot[0], Relaxed);
        base.last_sent_yaw.store(rot[1], Relaxed);
        base.last_sent_head_yaw.store(rot[2], Relaxed);
        let last_section_pos = chunk_section_from_pos(&base.block_pos.load());
        let indexed_chunk = base.chunk_pos.load();
        Self {
            entity,
            entity_id,
            tracking_range: range,
            update_interval,
            track_deltas,
            seen_by: RwLock::default(),
            viewer_count: AtomicU32::new(0),
            retired: AtomicBool::new(false),
            bedrock_watchers: AtomicU32::new(0),
            indexed_chunk: AtomicCell::new(indexed_chunk),
            last_section_pos: AtomicCell::new(last_section_pos),
            pos_dirty: AtomicBool::new(false),
            pending_player_move: Mutex::new(None),
            player_tier_anchors: Mutex::new(PlayerTierAnchors::default()),
            last_player_move_flush_tick: AtomicI64::new(i64::MIN),
            tick_count: AtomicU32::new(0),
            teleport_delay: AtomicU32::new(0),
            was_on_ground: AtomicBool::new(on_ground),
            was_riding: AtomicBool::new(false),
            bedrock_pos: AtomicCell::new(bedrock_pos),
            bedrock_rot: AtomicCell::new(rot),
        }
    }

    #[must_use]
    pub fn has_bedrock_watchers(&self) -> bool {
        self.bedrock_watchers.load(Relaxed) > 0
    }

    #[must_use]
    pub fn has_viewers(&self) -> bool {
        self.viewer_count.load(Ordering::Acquire) > 0
    }

    #[must_use]
    pub fn is_seen_by(&self, uuid: &Uuid) -> bool {
        if self.viewer_count.load(Ordering::Acquire) == 0 {
            return false;
        }
        self.seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map
            .contains_key(uuid)
    }

    #[must_use]
    pub fn is_seen_by_player(&self, player: &Player) -> bool {
        if self.viewer_count.load(Ordering::Acquire) == 0 {
            return false;
        }
        self.seen_by
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .contains_player(player)
    }

    fn has_viewer(&self, player: &Player) -> bool {
        if self.viewer_count.load(Ordering::Acquire) == 0 {
            return false;
        }
        let guard = self.seen_by.read().unwrap_or_else(PoisonError::into_inner);
        let slot = player.tracker_slot.load(Relaxed);
        if slot != usize::MAX && !guard.has_bit(slot) {
            return false;
        }
        guard
            .map
            .get(&player.gameprofile.id)
            .is_some_and(|viewer| std::ptr::eq(viewer.player.as_ref(), player))
    }

    /// Records a player movement or rotation delta to be coalesced and flushed once per tick.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn record_player_move(
        &self,
        last_pos: Vector3<f64>,
        pos: Vector3<f64>,
        start_yaw: u8,
        start_pitch: u8,
        start_head_yaw: u8,
        on_ground: bool,
        pos_changed: bool,
        rot_changed: bool,
    ) {
        if !pos_changed && !rot_changed {
            return;
        }
        if pos_changed {
            self.pos_dirty.store(true, Relaxed);
        }
        let mut pending = self
            .pending_player_move
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(existing) = pending.as_mut() {
            if pos_changed {
                if !existing.pos_changed || existing.pos != last_pos {
                    // Either the first positional move, or a teleport intervened mid-stream.
                    existing.last_pos = last_pos;
                }
                existing.pos = pos;
                existing.pos_changed = true;
            }
            if rot_changed && !existing.rot_changed {
                existing.start_yaw = start_yaw;
                existing.start_pitch = start_pitch;
                existing.start_head_yaw = start_head_yaw;
                existing.rot_changed = true;
            }
            existing.on_ground = on_ground;
        } else {
            *pending = Some(PendingPlayerMove {
                last_pos,
                pos,
                start_yaw,
                start_pitch,
                start_head_yaw,
                on_ground,
                pos_changed,
                rot_changed,
            });
        }
    }

    /// Collects coalesced player move/look deltas and any deferred watcher velocity update
    /// into pre-framed Java buffers for viewer-centric batching, while dispatching Bedrock
    /// watcher packets immediately if any Bedrock viewers are paired.
    #[expect(clippy::too_many_lines)]
    fn take_player_java_updates(
        self: &Arc<Self>,
        world: &World,
        extra_vel: Option<(Bytes, Vector3<f64>)>,
        player_lod: &LodTierConfig,
        crowd_lod: &CrowdLodConfig,
    ) -> Option<PlayerTickUpdate> {
        let player = self.entity.get_player()?;
        if !self.has_viewers() {
            let _ = self
                .pending_player_move
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take();
            return None;
        }
        let has_bedrock = self.has_bedrock_watchers();
        let mut raw_packets = Vec::with_capacity(4);
        let mut meta_bytes: Option<Bytes> = None;
        let mut vel_bytes_saved: Option<Bytes> = None;

        let entity = self.entity.get_entity();
        let meta_dirty = entity.synched_data.is_dirty();
        let world_age = world.get_world_age();
        let base_interval = player_lod.full_interval_ticks.clamp(1, i64::MAX as u64);
        let flush_interval = base_interval as i64;
        let last_flush = self.last_player_move_flush_tick.load(Relaxed);
        let move_interval_due =
            last_flush == i64::MIN || world_age.saturating_sub(last_flush) >= flush_interval;
        let urgent_move = move_interval_due;
        let pending_move = {
            let mut slot = self
                .pending_player_move
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let should_take = urgent_move
                || slot.as_ref().is_some_and(|pending| {
                    pending.pos_changed
                        && (pending.pos - pending.last_pos).length_squared()
                            >= PLAYER_MOVE_URGENT_DIST_SQ
                });
            if should_take { slot.take() } else { None }
        };

        if meta_dirty {
            let version = CURRENT_MC_VERSION;
            if let Some(buf) = entity.synched_data.pack_dirty_for_version(&version) {
                let packet = CSetEntityMetadata::new(self.entity_id.into(), buf);
                match JavaClient::encode_packet(&packet) {
                    Ok(encoded) => {
                        world.record_replay_packet_bytes(encoded.clone());
                        if let ClientPlatform::Java(client) = player.client.as_ref() {
                            client.try_enqueue_packet_data(encoded.clone());
                        }
                        meta_bytes = Some(encoded.clone());
                        raw_packets.push(encoded);
                    }
                    Err(pumpkin_protocol::ser::WritingError::UnsupportedVersion(_)) => {}
                    Err(err) => {
                        tracing::error!(
                            "Failed to serialize packet {}: {}",
                            std::any::type_name::<CSetEntityMetadata>(),
                            err
                        );
                    }
                }
            }
            entity.synched_data.clear_dirty();
        }

        if let Some((vel_bytes, velocity)) = extra_vel {
            vel_bytes_saved = Some(vel_bytes.clone());
            raw_packets.push(vel_bytes);
            if has_bedrock {
                self.send_to_tracking_players_bedrock(
                    &CSetActorMotion {
                        target_runtime_id: VarULong(self.entity_id as u64),
                        motion: velocity.to_f32_lossy(),
                        tick: VarULong(0),
                    },
                    world,
                );
            }
        }

        let mut sent_absolute = false;
        let mut emitted_move = false;
        let mut current_pos = entity.pos.load();
        let mut sync_rot: Option<(f32, f32, f32, u8, u8, u8, bool)> = None;

        if let Some(mut pending) = pending_move {
            let entity = self.entity.get_entity();
            let yaw_f = entity.yaw.load();
            let pitch_f = entity.pitch.load();
            let head_f = entity.head_yaw.load();
            let yaw = pack_degrees(yaw_f);
            let pitch = pack_degrees(pitch_f);
            let head = pack_degrees(head_f);

            let q_dx = encode_pos(pending.pos.x) - encode_pos(pending.last_pos.x);
            let q_dy = encode_pos(pending.pos.y) - encode_pos(pending.last_pos.y);
            let q_dz = encode_pos(pending.pos.z) - encode_pos(pending.last_pos.z);
            let pos_changed = pending.pos_changed && (q_dx != 0 || q_dy != 0 || q_dz != 0);
            let body_rot_changed =
                pending.rot_changed && (yaw != pending.start_yaw || pitch != pending.start_pitch);
            let head_changed = pending.rot_changed && head != pending.start_head_yaw;

            if !pos_changed && !body_rot_changed && !head_changed {
                // Retain sub-quantum remainders so slow movement or turning accumulates without drift.
                let mut slot = self
                    .pending_player_move
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if slot.is_none() {
                    *slot = Some(pending);
                }
            } else {
                self.last_player_move_flush_tick.store(world_age, Relaxed);
                emitted_move = true;
                if pos_changed {
                    current_pos = pending.pos;
                }
                let delta_blocks = pending.pos - pending.last_pos;
                let relative = match (
                    i16::try_from(q_dx),
                    i16::try_from(q_dy),
                    i16::try_from(q_dz),
                ) {
                    (Ok(x), Ok(y), Ok(z)) if delta_blocks.length_squared() < 64.0 => {
                        Some(Vector3::new(x, y, z))
                    }
                    _ => None,
                };
                let id = VarInt(self.entity_id);
                let on_ground = pending.on_ground;
                sync_rot = Some((yaw_f, pitch_f, head_f, yaw, pitch, head, on_ground));

                if pos_changed {
                    if let Some(delta) = relative {
                        if body_rot_changed {
                            push_encoded_java_packet(
                                &mut raw_packets,
                                &CUpdateEntityPosRot::new(id, delta, yaw, pitch, on_ground),
                            );
                        } else {
                            push_encoded_java_packet(
                                &mut raw_packets,
                                &CUpdateEntityPos::new(id, delta, on_ground),
                            );
                        }
                        if has_bedrock {
                            self.send_to_tracking_players_bedrock(
                                &player.bedrock_move_packet(CMovePlayer::MODE_NORMAL, on_ground, 0),
                                world,
                            );
                        }
                    } else {
                        push_encoded_java_packet(
                            &mut raw_packets,
                            &CEntityPositionSync::new(
                                id,
                                pending.pos,
                                Vector3::new(0.0, 0.0, 0.0),
                                yaw_f,
                                pitch_f,
                                head_f,
                                on_ground,
                            ),
                        );
                        if has_bedrock {
                            self.send_to_tracking_players_bedrock(
                                &player.bedrock_move_packet(
                                    CMovePlayer::MODE_TELEPORT,
                                    on_ground,
                                    0,
                                ),
                                world,
                            );
                            // Bedrock ignores head yaw on teleport -> a normal move re-asserts it.
                            self.send_to_tracking_players_bedrock(
                                &player.bedrock_move_packet(CMovePlayer::MODE_NORMAL, on_ground, 0),
                                world,
                            );
                        }
                    }
                } else if body_rot_changed {
                    push_encoded_java_packet(
                        &mut raw_packets,
                        &CUpdateEntityRot::new(id, yaw, pitch, on_ground),
                    );
                    if has_bedrock {
                        self.send_to_tracking_players_bedrock(
                            &player.bedrock_move_packet(CMovePlayer::MODE_NORMAL, on_ground, 0),
                            world,
                        );
                    }
                }

                sent_absolute = pos_changed && relative.is_none();
                if head_changed && !sent_absolute {
                    push_encoded_java_packet(&mut raw_packets, &CHeadRot::new(id, head));
                    if !pos_changed && !body_rot_changed && has_bedrock {
                        self.send_to_tracking_players_bedrock(
                            &player.bedrock_move_packet(CMovePlayer::MODE_NORMAL, on_ground, 0),
                            world,
                        );
                    }
                }

                if pos_changed {
                    pending.pos_changed = false;
                }
                if body_rot_changed || head_changed || sent_absolute {
                    pending.rot_changed = false;
                }
                if pending.pos_changed || pending.rot_changed {
                    let mut slot = self
                        .pending_player_move
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    if slot.is_none() {
                        *slot = Some(pending);
                    }
                }
            }
        }

        if raw_packets.is_empty() {
            return None;
        }
        let periodic_resync = lod_tier_due(world_age, self.entity_id, base_interval, 400);
        let force_resync = periodic_resync && emitted_move;
        let force_pos_sync = sent_absolute || force_resync;
        let half_tier_due = force_pos_sync
            || lod_tier_due(
                world_age,
                self.entity_id,
                base_interval,
                player_lod.half_interval_ticks,
            );
        let quarter_tier_due = force_pos_sync
            || lod_tier_due(
                world_age,
                self.entity_id,
                base_interval,
                player_lod.quarter_interval_ticks,
            );
        let crowd_tier_due = force_pos_sync
            || (crowd_lod.enabled
                && lod_tier_due(
                    world_age,
                    self.entity_id,
                    base_interval,
                    crowd_lod.crowd_interval_ticks,
                ));
        let full = EncodedJavaBatch::from_raw(raw_packets);
        let meta_only = if player_lod.enabled {
            meta_bytes
                .as_ref()
                .map(|meta| EncodedJavaBatch::from_raw(vec![meta.clone()]))
        } else {
            None
        };
        let mut half = None;
        let mut quarter = None;
        let mut crowd = None;
        let mut sync = None;
        if player_lod.enabled
            && emitted_move
            && let Some((yaw_f, pitch_f, head_f, yaw, pitch, head, on_ground)) = sync_rot
        {
            let q_now = (
                encode_pos(current_pos.x),
                encode_pos(current_pos.y),
                encode_pos(current_pos.z),
            );
            let now_anchor = TierAnchor::from_quantized(q_now, yaw, pitch, head);
            let mut anchors = self
                .player_tier_anchors
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if force_pos_sync {
                if !sent_absolute {
                    let mut sync_raw = Vec::with_capacity(4);
                    if let Some(meta) = meta_bytes {
                        sync_raw.push(meta);
                    }
                    if let Some(vel) = vel_bytes_saved {
                        sync_raw.push(vel);
                    }
                    let id = VarInt(self.entity_id);
                    push_encoded_java_packet(
                        &mut sync_raw,
                        &CEntityPositionSync::new(
                            id,
                            current_pos,
                            Vector3::new(0.0, 0.0, 0.0),
                            yaw_f,
                            pitch_f,
                            head_f,
                            on_ground,
                        ),
                    );
                    push_encoded_java_packet(&mut sync_raw, &CHeadRot::new(id, head));
                    if !sync_raw.is_empty() {
                        sync = Some(EncodedJavaBatch::from_raw(sync_raw));
                    }
                }
                anchors.reset_all(now_anchor);
            } else {
                if half_tier_due {
                    half = encode_tier_delta_batch(
                        self.entity_id,
                        &mut anchors.half,
                        current_pos,
                        q_now,
                        yaw_f,
                        pitch_f,
                        head_f,
                        yaw,
                        pitch,
                        head,
                        on_ground,
                        false,
                        0,
                        meta_bytes.as_ref(),
                    );
                }
                if quarter_tier_due {
                    quarter = encode_tier_delta_batch(
                        self.entity_id,
                        &mut anchors.quarter,
                        current_pos,
                        q_now,
                        yaw_f,
                        pitch_f,
                        head_f,
                        yaw,
                        pitch,
                        head,
                        on_ground,
                        false,
                        8,
                        meta_bytes.as_ref(),
                    );
                }
                if crowd_tier_due {
                    crowd = encode_tier_delta_batch(
                        self.entity_id,
                        &mut anchors.crowd,
                        current_pos,
                        q_now,
                        yaw_f,
                        pitch_f,
                        head_f,
                        yaw,
                        pitch,
                        head,
                        on_ground,
                        false,
                        16,
                        meta_bytes.as_ref(),
                    );
                }
            }
        }
        Some(PlayerTickUpdate {
            tracked: Arc::clone(self),
            pos: current_pos,
            force_pos_sync,
            half_tier_due,
            quarter_tier_due,
            crowd_tier_due,
            full,
            meta_only,
            half,
            quarter,
            crowd,
            sync,
        })
    }

    /// Vanilla `ServerEntity.sendChanges`. Non-player entities only.
    pub fn send_changes(&self, world: &World) {
        let cfg = pumpkin_config::beetroot::get();
        self.send_changes_with_lod(world, &cfg.entity_lod.mobs);
    }

    fn min_viewer_dist_sq(&self, entity_pos: Vector3<f64>) -> f64 {
        let viewers = self.seen_by.read().unwrap_or_else(PoisonError::into_inner);
        let mut min_dist_sq = f64::INFINITY;
        for viewer in viewers.map.values() {
            let vp = viewer.player.get_entity().pos.load();
            let dx = vp.x - entity_pos.x;
            let dz = vp.z - entity_pos.z;
            let dist_sq = dx.mul_add(dx, dz * dz);
            if dist_sq < min_dist_sq {
                min_dist_sq = dist_sq;
            }
        }
        min_dist_sq
    }

    fn send_changes_with_lod(&self, world: &World, mob_lod: &LodTierConfig) {
        let entity = self.entity.get_entity();
        self.send_bedrock_move(entity, world);
        let tick = self.tick_count.fetch_add(1, Relaxed);
        if tick.is_multiple_of(ITEM_FRAME_MAP_UPDATE_INTERVAL)
            && let Some(frame) = self.entity.cast_any().downcast_ref::<ItemFrameEntity>()
        {
            frame.send_map_data(world);
        }
        let needs_sync = entity.velocity_dirty.swap(false, Ordering::SeqCst);
        let meta_dirty = entity.synched_data.is_dirty();
        let sync_velocity = entity.sync_velocity.load(Relaxed);
        let base_interval = u64::from(self.update_interval.max(1));
        let effective_interval = if mob_lod.enabled
            && self.has_viewers()
            && !needs_sync
            && !sync_velocity
            && !meta_dirty
        {
            let entity_pos = entity.pos.load();
            let min_dist_sq = self.min_viewer_dist_sq(entity_pos);
            if min_dist_sq <= mob_lod.full_dist_sq() {
                mob_lod.full_interval_ticks.max(base_interval)
            } else if min_dist_sq <= mob_lod.half_dist_sq() {
                mob_lod.half_interval_ticks.max(base_interval)
            } else {
                mob_lod.quarter_interval_ticks.max(base_interval)
            }
        } else {
            base_interval
        };
        // Head yaw stays live every tick, only position/rotation sync is throttled.
        if u64::from(tick).is_multiple_of(effective_interval) || needs_sync || meta_dirty {
            let yaw = pack_degrees(entity.yaw.load());
            let pitch = pack_degrees(entity.pitch.load());
            let rot_changed = yaw != entity.last_sent_yaw.load(Relaxed)
                || pitch != entity.last_sent_pitch.load(Relaxed);

            if self.entity.is_passenger() {
                if rot_changed {
                    self.send_move(entity, MoveSync::Rot, yaw, pitch, world);
                    entity.last_sent_yaw.store(yaw, Relaxed);
                    entity.last_sent_pitch.store(pitch, Relaxed);
                }
                entity.last_sent_pos.store(self.entity.tracking_position());
                entity.send_dirty_entity_data();
                self.was_riding.store(true, Relaxed);
            } else if let Some(steps) = self.entity.minecart_lerp_steps() {
                self.send_minecart_steps(entity, steps, tick, rot_changed, world);
                entity.last_sent_yaw.store(yaw, Relaxed);
                entity.last_sent_pitch.store(pitch, Relaxed);
            } else {
                let pos = self.entity.tracking_position();
                let sync = self.pick_move(entity, pos, tick, rot_changed);
                if needs_sync || self.track_deltas || entity.is_fall_flying() {
                    self.send_motion(entity, world, self.entity.projectile_acceleration_power());
                }
                if let Some(sync) = sync {
                    self.send_move(entity, sync, yaw, pitch, world);
                }
                entity.send_dirty_entity_data();
                if let Some(sync) = sync {
                    if sync.sends_position() {
                        entity.last_sent_pos.store(pos);
                    }
                    if sync.sends_rotation() {
                        entity.last_sent_yaw.store(yaw, Relaxed);
                        entity.last_sent_pitch.store(pitch, Relaxed);
                    }
                }
                self.was_riding.store(false, Relaxed);
            }
        }

        // Vanilla `ServerEntity.sendChanges`: after the needsSync block, `syncVelocity`
        // (`hurtMarked`) sends motion to tracking players (and self, for players).
        if entity.sync_velocity.swap(false, Ordering::SeqCst) {
            self.send_motion(entity, world, None);
        }

        // Java `CHeadRot` is per-tick. Bedrock watchers of this entity get head yaw from
        // `send_bedrock_move` (`MoveActorDelta` HAS_HEAD_YAW), not from this packet.
        let head_yaw = pack_degrees(entity.head_yaw.load());
        if head_yaw != entity.last_sent_head_yaw.load(Relaxed) {
            self.send_movement_to_tracking_players(&CHeadRot::new(VarInt(self.entity_id), head_yaw));
            entity.last_sent_head_yaw.store(head_yaw, Relaxed);
        }
    }

    fn pick_move(
        &self,
        entity: &Entity,
        pos: Vector3<f64>,
        tick: u32,
        rot_changed: bool,
    ) -> Option<MoveSync> {
        let teleport_delay = self.teleport_delay.fetch_add(1, Relaxed) + 1;
        let base = entity.last_sent_pos.load();
        let send_pos = (pos - base).length_squared() >= f64::from(7.629_394_5e-6f32)
            || tick.is_multiple_of(60);
        let delta = match (
            i16::try_from(encode_pos(pos.x) - encode_pos(base.x)),
            i16::try_from(encode_pos(pos.y) - encode_pos(base.y)),
            i16::try_from(encode_pos(pos.z) - encode_pos(base.z)),
        ) {
            (Ok(x), Ok(y), Ok(z)) => Some(Vector3::new(x, y, z)),
            _ => None,
        };
        let on_ground = entity.on_ground.load(Relaxed);
        let is_arrow = [
            &EntityType::ARROW,
            &EntityType::SPECTRAL_ARROW,
            &EntityType::TRIDENT,
        ]
        .contains(&entity.entity_type);

        match delta {
            Some(delta)
                if !entity.requires_precise_position.load(Relaxed)
                    && teleport_delay <= 400
                    && !self.was_riding.load(Relaxed)
                    && self.was_on_ground.load(Relaxed) == on_ground =>
            {
                if (send_pos && rot_changed) || is_arrow {
                    Some(MoveSync::PosRot(delta))
                } else if send_pos {
                    Some(MoveSync::Pos(delta))
                } else if rot_changed {
                    Some(MoveSync::Rot)
                } else {
                    None
                }
            }
            _ => {
                self.was_on_ground.store(on_ground, Relaxed);
                self.teleport_delay.store(0, Relaxed);
                Some(MoveSync::Absolute)
            }
        }
    }

    /// Vanilla `handleMinecartPosRot`: experimental carts move along their track steps.
    fn send_minecart_steps(
        &self,
        entity: &Entity,
        steps: &Mutex<Vec<MinecartStep>>,
        tick: u32,
        rot_changed: bool,
        _world: &World,
    ) {
        entity.send_dirty_entity_data();
        let pos = entity.pos.load();
        let steps = std::mem::take(&mut *steps.lock().unwrap_or_else(PoisonError::into_inner));
        let id = VarInt(self.entity_id);
        if steps.is_empty() {
            let velocity = entity.velocity.load();
            // Vanilla never updates `lastSentMovement` here.
            let velocity_changed =
                velocity.squared_distance_to_vec(&entity.last_sent_velocity.load()) > 1.0e-7;
            let pos_changed = (pos - entity.last_sent_pos.load()).length_squared()
                >= f64::from(7.629_394_5e-6f32);
            if pos_changed || tick.is_multiple_of(60) || rot_changed || velocity_changed {
                let step = MinecartStep {
                    position: pos,
                    movement: velocity,
                    yaw: entity.yaw.load(),
                    pitch: entity.pitch.load(),
                    weight: 1.0,
                };
                self.send_movement_to_tracking_players(&CMoveMinecartAlongTrack::new(id, &[step]));
            }
        } else {
            self.send_movement_to_tracking_players(&CMoveMinecartAlongTrack::new(id, &steps));
        }
        entity.last_sent_pos.store(pos);
    }

    fn send_motion(&self, entity: &Entity, world: &World, projectile_power: Option<f64>) {
        let velocity = entity.velocity.load();
        if entity.velocity_changed_since_sent() {
            entity.last_sent_velocity.store(velocity);
            let motion = CEntityVelocity::new(VarInt(self.entity_id), velocity);
            let bedrock_motion = CSetActorMotion {
                target_runtime_id: VarULong(self.entity_id as u64),
                motion: velocity.to_f32_lossy(),
                tick: VarULong(0),
            };
            if let Some(power) = projectile_power {
                self.send_projectile_motion(&motion, power);
            } else {
                self.send_movement_to_tracking_players(&motion);
            }
            self.send_to_tracking_players_bedrock(&bedrock_motion, world);
        }
    }

    /// Java `ServerEntity.sendChanges` sends motion and acceleration in one bundle.
    fn send_projectile_motion(&self, motion: &CEntityVelocity, power: f64) {
        // Java observers run on the writer, so enqueuing cannot reenter the tracker.
        let viewers = self.seen_by.read().unwrap_or_else(PoisonError::into_inner);
        let mut java_viewers = viewers
            .map
            .values()
            .filter_map(|viewer| viewer.player.client.java().map(|client| (viewer, client)))
            .peekable();
        if java_viewers.peek().is_none() || self.entity.get_entity().is_removed() {
            return;
        }
        let power = CProjectilePower::new(VarInt(self.entity_id), power, 0.0, 0.0);
        let (Ok(motion), Ok(power)) = (
            JavaClient::encode_packet(motion),
            JavaClient::encode_packet(&power),
        ) else {
            return;
        };
        for (viewer, client) in java_viewers {
            self.enqueue_java_pairing(client, viewer, motion.clone(), Some(power.clone()));
        }
    }

    fn enqueue_java_pairing(
        &self,
        client: &JavaClient,
        viewer: &Arc<TrackingViewer>,
        data: Bytes,
        power: Option<Bytes>,
    ) {
        let viewer = viewer.clone();
        let entity_id = self.entity_id;
        client.enqueue_entity_packets(
            data,
            power,
            move || !viewer.forgotten.load(Ordering::Acquire),
            move |extra| Self::filter_java_pairing_extra(entity_id, extra),
        );
    }

    /// Java only -> Bedrock uses [`Self::send_bedrock_move`].
    fn send_move(&self, entity: &Entity, sync: MoveSync, yaw: u8, pitch: u8, _world: &World) {
        let on_ground = entity.on_ground.load(Relaxed);
        let id = VarInt(self.entity_id);
        match sync {
            MoveSync::Pos(delta) => {
                self.send_movement_to_tracking_players(&CUpdateEntityPos::new(id, delta, on_ground));
            }
            MoveSync::Rot => {
                self.send_movement_to_tracking_players(&CUpdateEntityRot::new(
                    id, yaw, pitch, on_ground,
                ));
            }
            MoveSync::PosRot(delta) => {
                self.send_movement_to_tracking_players(&CUpdateEntityPosRot::new(
                    id, delta, yaw, pitch, on_ground,
                ));
            }
            MoveSync::Absolute => {
                let head_yaw = entity.head_yaw.load();
                self.send_movement_to_tracking_players(&CEntityPositionSync::new(
                    id,
                    self.entity.tracking_position(),
                    entity.velocity.load(),
                    entity.yaw.load(),
                    entity.pitch.load(),
                    head_yaw,
                    on_ground,
                ));
                entity
                    .last_sent_head_yaw
                    .store(pack_degrees(head_yaw), Relaxed);
            }
        }
    }

    /// Bedrock -> every tick, only changed fields.
    fn send_bedrock_move(&self, entity: &Entity, world: &World) {
        let pos = self.entity.bedrock_pos();
        let rot = [
            pack_degrees(entity.pitch.load()),
            pack_degrees(entity.yaw.load()),
            pack_degrees(entity.head_yaw.load()),
        ];
        let last_pos = self.bedrock_pos.load();
        let last_rot = self.bedrock_rot.load();

        let mut flags = 0;
        if !self.entity.is_passenger() {
            for (now, last, flag) in [
                (pos.x, last_pos.x, MOVE_ACTOR_DELTA_FLAG_HAS_X),
                (pos.y, last_pos.y, MOVE_ACTOR_DELTA_FLAG_HAS_Y),
                (pos.z, last_pos.z, MOVE_ACTOR_DELTA_FLAG_HAS_Z),
            ] {
                if (now as f32).to_bits() != (last as f32).to_bits() {
                    flags |= flag;
                }
            }
        }
        for (i, flag) in [
            MOVE_ACTOR_DELTA_FLAG_HAS_PITCH,
            MOVE_ACTOR_DELTA_FLAG_HAS_YAW,
            MOVE_ACTOR_DELTA_FLAG_HAS_HEAD_YAW,
        ]
        .into_iter()
        .enumerate()
        {
            if rot[i] != last_rot[i] {
                flags |= flag;
            }
        }
        if flags == 0 {
            return;
        }

        if flags
            & (MOVE_ACTOR_DELTA_FLAG_HAS_X
                | MOVE_ACTOR_DELTA_FLAG_HAS_Y
                | MOVE_ACTOR_DELTA_FLAG_HAS_Z)
            != 0
        {
            self.bedrock_pos.store(pos);
        }
        self.bedrock_rot.store(rot);
        if !self.has_bedrock_watchers() {
            return;
        }
        if entity.on_ground.load(Relaxed) {
            flags |= MOVE_ACTOR_DELTA_FLAG_ON_GROUND;
        }
        self.send_to_tracking_players_bedrock(
            &CMoveActorDelta::new(
                VarULong(self.entity_id as u64),
                flags,
                pos.x as f32,
                pos.y as f32,
                pos.z as f32,
                rot[0],
                rot[1],
                rot[2],
            ),
            world,
        );
    }

    fn collect_indirect_passengers(
        entity: &Arc<dyn EntityBase>,
        result: &mut Vec<Arc<dyn EntityBase>>,
    ) {
        if let Ok(passengers) = entity.get_entity().passengers.try_lock() {
            for passenger in passengers.iter() {
                result.push(passenger.clone());
                Self::collect_indirect_passengers(passenger, result);
            }
        }
    }

    #[must_use]
    pub fn get_effective_range(&self) -> u32 {
        let mut effective_range = self.tracking_range;
        let mut passengers = Vec::new();
        Self::collect_indirect_passengers(&self.entity, &mut passengers);
        let mut is_player = self.entity.get_player().is_some();
        for passenger in passengers {
            if passenger.get_player().is_some() {
                is_player = true;
            }
            let passenger_range = passenger.get_entity().entity_type.client_tracking_range;
            if passenger_range > effective_range {
                effective_range = passenger_range;
            }
        }
        let cfg = pumpkin_config::beetroot::get();
        let lod = if is_player {
            &cfg.entity_lod.players
        } else {
            &cfg.entity_lod.mobs
        };
        if lod.enabled && lod.hide_chunks > 0 {
            effective_range = effective_range.min(lod.hide_chunks);
        }
        effective_range
    }

    fn broadcast_to_player(&self, player: &Player) -> bool {
        self.entity.get_player().is_none_or(|target_player| {
            player.gamemode.load() == GameMode::Spectator
                || target_player.gamemode.load() != GameMode::Spectator
        })
    }

    pub fn update_player(&self, player: &Arc<Player>, _world: &World) {
        if player.get_entity().entity_id == self.entity_id {
            return;
        }
        let entity_chunk = self.entity.get_entity().chunk_pos.load();
        if !player
            .watched_section
            .load()
            .is_within_distance(entity_chunk.x, entity_chunk.y)
        {
            self.remove_player(player);
            return;
        }
        let player_pos = player.get_entity().pos.load();
        let player_vd = get_view_distance(player).get() as i32;
        let entity_pos = self.entity.get_entity().pos.load();
        self.update_player_in_view(
            player,
            player_pos,
            player_vd,
            entity_chunk,
            entity_pos,
            self.get_effective_range(),
            true,
            None,
        );
    }

    #[expect(clippy::too_many_arguments)]
    fn update_player_in_view(
        &self,
        player: &Arc<Player>,
        player_pos: Vector3<f64>,
        player_vd: i32,
        entity_chunk: Vector2<i32>,
        entity_pos: Vector3<f64>,
        effective_range: u32,
        chunk_changed: bool,
        ready_chunks: Option<&FxHashSet<Vector2<i32>>>,
    ) {
        let dx = player_pos.x - entity_pos.x;
        let dz = player_pos.z - entity_pos.z;
        let dist_sq = dx.mul_add(dx, dz * dz);

        let visible_range_blocks = f64::from((effective_range as i32).min(player_vd) * 16);
        let range_sq = visible_range_blocks * visible_range_blocks;

        if dist_sq <= range_sq && self.broadcast_to_player(player) {
            if let Some(ready) = ready_chunks {
                if ready.contains(&entity_chunk) {
                    if self.is_seen_by_player(player) {
                        return;
                    }
                    self.add_pairing(player);
                    return;
                }
            } else {
                if !chunk_changed && self.is_seen_by_player(player) {
                    return;
                }
                // Vanilla `isChunkTracked`: never spawn before the chunk packet.
                if player
                    .chunk_sender
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .is_chunk_ready(&entity_chunk)
                {
                    if chunk_changed && self.is_seen_by_player(player) {
                        return;
                    }
                    self.add_pairing(player);
                    return;
                }
            }
        }
        self.remove_player(player);
    }

    pub fn update_players(&self, players: &[Arc<Player>], world: &World) {
        if players.is_empty() {
            return;
        }
        let entity_chunk = self.entity.get_entity().chunk_pos.load();
        if players.len() >= 32 {
            let entity_pos = self.entity.get_entity().pos.load();
            let effective_range = self.get_effective_range();
            let search_chunks = (effective_range.max(1) as i32).saturating_add(2);
            let mut visited_viewers: Option<FxHashSet<Uuid>> = None;
            if self.has_viewers() {
                let existing_viewers: Vec<Arc<Player>> = self
                    .seen_by
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .map
                    .values()
                    .map(|viewer| viewer.player.clone())
                    .collect();
                if !existing_viewers.is_empty() {
                    let mut visited =
                        FxHashSet::with_capacity_and_hasher(existing_viewers.len(), FxBuildHasher);
                    for player in &existing_viewers {
                        visited.insert(player.gameprofile.id);
                        self.update_single_player(
                            player,
                            entity_chunk,
                            entity_pos,
                            effective_range,
                        );
                    }
                    visited_viewers = Some(visited);
                }
            }
            world.for_each_player_in_chunk_radius(entity_chunk, search_chunks, |player| {
                if visited_viewers
                    .as_ref()
                    .is_some_and(|visited| visited.contains(&player.gameprofile.id))
                {
                    return;
                }
                self.update_single_player(player, entity_chunk, entity_pos, effective_range);
            });
            return;
        }
        let mut lazy_state: Option<(Vector3<f64>, u32)> = None;
        for player in players {
            let player_entity = player.get_entity();
            if player_entity.entity_id == self.entity_id {
                continue;
            }
            if !player
                .watched_section
                .load()
                .is_within_distance(entity_chunk.x, entity_chunk.y)
            {
                self.remove_player(player);
                continue;
            }
            let (entity_pos, effective_range) = *lazy_state.get_or_insert_with(|| {
                (
                    self.entity.get_entity().pos.load(),
                    self.get_effective_range(),
                )
            });
            let player_pos = player_entity.pos.load();
            let player_vd = get_view_distance(player).get() as i32;
            self.update_player_in_view(
                player,
                player_pos,
                player_vd,
                entity_chunk,
                entity_pos,
                effective_range,
                true,
                None,
            );
        }
    }

    fn update_single_player(
        &self,
        player: &Arc<Player>,
        entity_chunk: Vector2<i32>,
        entity_pos: Vector3<f64>,
        effective_range: u32,
    ) {
        let player_entity = player.get_entity();
        if player_entity.entity_id == self.entity_id {
            return;
        }
        if !player
            .watched_section
            .load()
            .is_within_distance(entity_chunk.x, entity_chunk.y)
        {
            self.remove_player(player);
            return;
        }
        let player_pos = player_entity.pos.load();
        let player_vd = get_view_distance(player).get() as i32;
        self.update_player_in_view(
            player,
            player_pos,
            player_vd,
            entity_chunk,
            entity_pos,
            effective_range,
            true,
            None,
        );
    }

    fn update_players_from_snapshots(
        &self,
        snapshots: &[PlayerViewSnapshot<'_>],
        entity_chunk: Vector2<i32>,
        chunk_changed: bool,
    ) {
        if snapshots.is_empty() {
            return;
        }
        let mut lazy_state: Option<(Vector3<f64>, u32)> = None;
        let mut seen_guard = Some(self.seen_by.read().unwrap_or_else(PoisonError::into_inner));
        for snap in snapshots {
            if snap.entity_id == self.entity_id {
                continue;
            }
            if !snap
                .watched
                .is_within_distance(entity_chunk.x, entity_chunk.y)
            {
                let seen = {
                    let guard = seen_guard.get_or_insert_with(|| {
                        self.seen_by.read().unwrap_or_else(PoisonError::into_inner)
                    });
                    if snap.tracker_slot == usize::MAX {
                        guard.map.contains_key(&snap.player.gameprofile.id)
                    } else {
                        guard.has_bit(snap.tracker_slot)
                    }
                };
                if seen {
                    seen_guard = None;
                    self.remove_player(snap.player);
                }
                continue;
            }
            let (entity_pos, effective_range) = *lazy_state.get_or_insert_with(|| {
                (
                    self.entity.get_entity().pos.load(),
                    self.get_effective_range(),
                )
            });
            let dx = snap.pos.x - entity_pos.x;
            let dz = snap.pos.z - entity_pos.z;
            let dist_sq = dx.mul_add(dx, dz * dz);
            let visible_range_blocks =
                f64::from((effective_range as i32).min(snap.view_distance) * 16);
            let range_sq = visible_range_blocks * visible_range_blocks;
            let currently_seen = {
                let guard = seen_guard.get_or_insert_with(|| {
                    self.seen_by.read().unwrap_or_else(PoisonError::into_inner)
                });
                if snap.tracker_slot == usize::MAX {
                    guard.map.contains_key(&snap.player.gameprofile.id)
                } else {
                    guard.has_bit(snap.tracker_slot)
                }
            };
            let within_vis_cap = if self.entity.get_player().is_some()
                && snap.vis_cutoff_sq.is_finite()
            {
                let limit_sq = if currently_seen {
                    snap.vis_cutoff_sq * VIS_HYSTERESIS_SQ_MULT
                } else {
                    snap.vis_cutoff_sq
                };
                dist_sq <= limit_sq
            } else {
                true
            };
            let in_range =
                dist_sq <= range_sq && within_vis_cap && self.broadcast_to_player(snap.player);
            if in_range
                && currently_seen
                && (!chunk_changed || snap.ready_chunks.contains(&entity_chunk))
            {
                continue;
            }
            if in_range && !currently_seen && snap.ready_chunks.contains(&entity_chunk) {
                seen_guard = None;
                self.add_pairing(snap.player);
            } else if currently_seen {
                seen_guard = None;
                self.remove_player(snap.player);
            }
        }
    }

    pub fn add_pairing(&self, player: &Arc<Player>) {
        if let Some(viewer) = self.insert_viewer(player) {
            self.send_pairing(&viewer);
        }
    }

    #[allow(clippy::too_many_lines)]
    fn send_pairing(&self, viewer: &Arc<TrackingViewer>) {
        let player = &viewer.player;
        let lock_if_current = || self.lock_current_viewer(viewer);
        let filter_stale = |extra: Bytes| (!self.is_bedrock_pairing_actor(&extra)).then_some(extra);
        let mut enqueue = |data: Bytes| match player.client.as_ref() {
            ClientPlatform::Java(client) => {
                if let Some(_guard) = lock_if_current() {
                    self.enqueue_java_pairing(client, viewer, data, None);
                }
            }
            ClientPlatform::Bedrock(client) => {
                if lock_if_current().is_some() {
                    let spawn = self.entity.get_entity().entity_type == &EntityType::WARDEN
                        && self.is_bedrock_actor_spawn(&data);
                    let queued = client.try_enqueue_with_replacement(
                        data,
                        lock_if_current,
                        |extra| spawn && self.is_bedrock_actor_spawn(extra),
                        filter_stale,
                    );
                    if spawn && queued {
                        viewer.bedrock_spawn_queued.store(true, Ordering::Release);
                    }
                }
            }
            ClientPlatform::SimulatedPlayer(_) => {}
        };
        match player.client.as_ref() {
            ClientPlatform::Java(client) => {
                self.entity.send_java_spawn_packets(client, &mut enqueue);
            }
            ClientPlatform::Bedrock(client) => {
                let target_player = self.entity.get_player();
                let entries = &client.temporary_list_entries;
                let mut owner = None;
                self.entity.send_bedrock_spawn_packets(client, &mut |data| {
                    let Some(target) = target_player else {
                        return enqueue(data);
                    };
                    let uuid = target.gameprofile.id;
                    if Self::player_list_entry(&data, uuid, CPlayerList::ACTION_ADD) {
                        // Only an accepted ADD transfers cleanup to a newer pairing.
                        let mut pending = None;
                        if lock_if_current().is_some()
                            && client.try_enqueue_with_replacement(
                                data,
                                || {
                                    let viewer = lock_if_current()?;
                                    pending = Some(
                                        entries.lock().unwrap_or_else(PoisonError::into_inner),
                                    );
                                    Some(viewer)
                                },
                                |extra| {
                                    // Legacy player-list packet IDs belong to the translator.
                                    !client.is_current_protocol()
                                        || Self::player_list_entry(
                                            extra,
                                            uuid,
                                            CPlayerList::ACTION_ADD,
                                        )
                                },
                                |extra| {
                                    Self::without_list_entry(extra, uuid, CPlayerList::ACTION_ADD)
                                        .and_then(filter_stale)
                                },
                            )
                            && let Some(mut pending) = pending
                        {
                            let token = Arc::new(());
                            owner = Some(Arc::downgrade(&token));
                            pending.insert(uuid, token);
                        }
                    } else if Self::player_list_entry(&data, uuid, CPlayerList::ACTION_REMOVE) {
                        if let Some(token) = owner.as_ref() {
                            client.enqueue_list_cleanup(data, |protocol, extras| {
                                self.validate_list_cleanup(
                                    viewer, target, token, entries, protocol, extras,
                                )
                            });
                        }
                    } else {
                        enqueue(data);
                    }
                });
                if let (Some(target), Some(token)) = (target_player, owner) {
                    let mut pending = entries.lock().unwrap_or_else(PoisonError::into_inner);
                    if token.strong_count() != 0 {
                        pending.remove(&target.gameprofile.id);
                    }
                }
            }
            ClientPlatform::SimulatedPlayer(_) => {}
        }
        if lock_if_current().is_none() {
            return;
        }
        player.try_restore_vehicle(&self.entity);

        if let Some(target_player) = self.entity.get_player() {
            let skin_parts = target_player.config.load().skin_parts;
            let target_entity = target_player.get_entity();
            let target_id = target_entity.entity_id;

            if let ClientPlatform::Java(client) = player.client.as_ref() {
                let version = CURRENT_MC_VERSION;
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
                    let _ = meta.write(&mut buf, &version);
                }
                buf.put_u8(255);
                let meta_packet = CSetEntityMetadata::new(target_id.into(), buf.into());
                if let Ok(packet_data) = client.serialize_packet(&meta_packet) {
                    enqueue(packet_data);
                }

                let head_yaw = target_entity.head_yaw.load();
                // TODO: use `pumpkin_util::math::pack_degrees`.
                let head_rot_packet = CHeadRot::new(
                    target_id.into(),
                    (head_yaw * 256.0 / 360.0).rem_euclid(256.0) as u8,
                );
                if let Ok(data) = client.serialize_packet(&head_rot_packet) {
                    enqueue(data);
                }
            }
        } else if self.entity.get_living_entity().is_some()
            && let ClientPlatform::Java(client) = player.client.as_ref()
        {
            let head_yaw = self.entity.get_entity().head_yaw.load();
            // TODO: use `pumpkin_util::math::pack_degrees`.
            let head_rot_packet = CHeadRot::new(
                self.entity_id.into(),
                (head_yaw * 256.0 / 360.0).rem_euclid(256.0) as u8,
            );
            if let Ok(data) = client.serialize_packet(&head_rot_packet) {
                enqueue(data);
            }
        }

        let vel = self.entity.get_entity().velocity.load();
        if vel.length_squared() > 1e-4 {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    let motion = CEntityVelocity::new(self.entity_id.into(), vel);
                    if let Ok(data) = client.serialize_packet(&motion) {
                        enqueue(data);
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    let motion =
                        pumpkin_protocol::bedrock::client::set_actor_motion::CSetActorMotion {
                            target_runtime_id: (self.entity_id as u64).into(),
                            motion: vel.to_f32_lossy(),
                            tick: 0u64.into(),
                        };
                    if let Ok(data) = client.serialize_packet(&motion) {
                        enqueue(data);
                    }
                }
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }

        if let Some(client) = player.client.java()
            && let Some(non_default) = self
                .entity
                .get_entity()
                .synched_data
                .get_non_default_values_for_version(&CURRENT_MC_VERSION)
        {
            let packet = CSetEntityMetadata::new(self.entity_id.into(), non_default);
            if let Ok(packet_data) = client.serialize_packet(&packet) {
                enqueue(packet_data);
            }
        }

        if let Some(living) = self.entity.get_living_entity() {
            match player.client.as_ref() {
                ClientPlatform::Java(client) => {
                    // Acquire the viewer before equipment or effects on both platforms.
                    let Some(_viewer) = lock_if_current() else {
                        return;
                    };
                    if let Ok(gear) = living.entity_equipment.try_lock() {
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
                            && let Ok(data) = client.serialize_packet(&CSetEquipment::new(
                                self.entity_id.into(),
                                equipment,
                            ))
                        {
                            self.enqueue_java_pairing(client, viewer, data, None);
                        }
                    }
                    if let Ok(effects) = living.active_effects.try_lock() {
                        for effect in effects.values() {
                            let (packet, _) = crate::entity::effect::effect_update_packets(
                                self.entity_id,
                                effect,
                                false,
                                pumpkin_protocol::bedrock::client::CMobEffect::EVENT_ADD,
                            );
                            if let Ok(data) = client.serialize_packet(&packet) {
                                self.enqueue_java_pairing(client, viewer, data, None);
                            }
                        }
                    }
                }
                ClientPlatform::Bedrock(client) => {
                    self.send_bedrock_equipment(viewer, client, living);
                    self.send_bedrock_effects(viewer, client, living);
                }
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }

        let entity = self.entity.get_entity();
        self.send_pairing_passengers(viewer, entity);
        if let Some(vehicle) = entity.get_vehicle() {
            self.send_pairing_passengers(viewer, vehicle.get_entity());
        }
    }

    fn rider_role(mut ids: impl Iterator<Item = i32>, rider: i64) -> Option<u8> {
        ids.position(|id| i64::from(id) == rider)
            .map(|index| if index == 0 { 1 } else { 2 })
    }

    // A dismount only unlinks the departing rider. Reobserve one changed role,
    // after any independent extras from the stale attempt. Never retry cancellation.
    fn send_rider_role(role: u8, mut send: impl FnMut(u8) -> Option<(u8, bool)>) {
        if let Some((current, true)) = send(role)
            && current != role
        {
            let _ = send(current);
        }
    }

    fn send_pairing_passengers(&self, viewer: &Arc<TrackingViewer>, vehicle: &Entity) {
        use pumpkin_protocol::bedrock::client::CSetActorLink;
        let rider_side = vehicle.entity_id != self.entity_id;
        match viewer.player.client.as_ref() {
            ClientPlatform::Java(client) => {
                // Java observers run on the writer. Order this snapshot before any dismount.
                let Some(_guard) = self.lock_current_viewer(viewer) else {
                    return;
                };
                let Ok(passengers) = vehicle.passengers.try_lock() else {
                    return;
                };
                let ids: Vec<_> = passengers
                    .iter()
                    .map(|p| VarInt(p.get_entity().entity_id))
                    .collect();
                if !ids.is_empty()
                    && (!rider_side || ids.contains(&VarInt(self.entity_id)))
                    && let Ok(data) = client
                        .serialize_packet(&CSetPassengers::new(VarInt(vehicle.entity_id), &ids))
                {
                    self.enqueue_java_pairing(client, viewer, data, None);
                }
            }
            ClientPlatform::Bedrock(client) => {
                for link in vehicle.bedrock_actor_links() {
                    let rider = link.rider_unique_id.0;
                    if rider_side && rider != i64::from(self.entity_id) {
                        continue;
                    }
                    let mut packet = CSetActorLink { link };
                    Self::send_rider_role(packet.link.link_type, |role| {
                        packet.link.link_type = role;
                        let data = client.serialize_packet(&packet).ok()?;
                        let mut observed = None;
                        self.enqueue_bedrock_update(
                            viewer,
                            client,
                            data,
                            &vehicle.passengers,
                            |passengers, primary| {
                                let accepted = primary.is_some();
                                let ids = passengers.iter().map(|p| p.get_entity().entity_id);
                                observed =
                                    Self::rider_role(ids, rider).map(|current| (current, accepted));
                                if observed.is_some_and(|(current, _)| current == role) {
                                    return None;
                                }
                                // An accepted primary gets a retry. A cancelled one may
                                // already have a replacement for the new seat.
                                Some(BedrockUpdate::Link {
                                    vehicle: i64::from(vehicle.entity_id),
                                    rider,
                                    replacement_role: observed.and_then(|(current, accepted)| {
                                        (!accepted).then_some(current)
                                    }),
                                })
                            },
                        );
                        observed
                    });
                }
            }
            ClientPlatform::SimulatedPlayer(_) => {}
        }
    }

    fn validate_list_cleanup<'a>(
        &'a self,
        viewer: &'a Arc<TrackingViewer>,
        target: &'a Player,
        owner: &std::sync::Weak<()>,
        entries: &'a crate::net::bedrock::TemporaryListEntries,
        current_protocol: bool,
        extras: &mut Vec<Bytes>,
    ) -> (bool, impl Sized + use<'a>) {
        let tracking = self.lock_current_viewer(viewer);
        let visibility = target
            .tab_list_visibility
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let entries = entries.lock().unwrap_or_else(PoisonError::into_inner);
        let remove = !target.tab_list_listed.load(Relaxed) && owner.strong_count() != 0;
        // A temporary list entry can outlive tracking, but its actor extras cannot.
        if current_protocol {
            extras.retain_mut(|extra| {
                if tracking.is_none() && self.is_bedrock_pairing_actor(extra) {
                    return false;
                }
                if !remove {
                    let Some(filtered) = Self::without_list_entry(
                        std::mem::take(extra),
                        target.gameprofile.id,
                        CPlayerList::ACTION_REMOVE,
                    ) else {
                        return false;
                    };
                    *extra = filtered;
                }
                true
            });
        } else if !remove || tracking.is_none() {
            extras.clear();
        }
        (remove, (tracking, visibility, entries))
    }

    fn player_list_entries(mut payload: &[u8]) -> Option<impl Iterator<Item = (u8, Uuid, &[u8])>> {
        if VarUInt::read(&mut payload).ok()?.0 as i32 != CPlayerList::PACKET_ID {
            return None;
        }
        let count = VarUInt::read(&mut payload).ok()?.0;
        Some((0..count).map_while(move |_| {
            let start = payload;
            let (action, uuid) = CPlayerList::read_entry_key(&mut payload)?;
            Some((action, uuid, &start[..start.len() - payload.len()]))
        }))
    }

    fn player_list_entry(payload: &[u8], uuid: Uuid, action: u8) -> bool {
        Self::player_list_entries(payload)
            .is_some_and(|mut entries| entries.any(|(kind, id, _)| kind == action && id == uuid))
    }

    pub(in crate::world) fn without_list_entry(
        data: Bytes,
        uuid: Uuid,
        action: u8,
    ) -> Option<Bytes> {
        if !Self::player_list_entry(&data, uuid, action) {
            return Some(data);
        }
        let mut kept = Vec::new();
        let mut count = 0;
        for (kind, id, entry) in Self::player_list_entries(&data)? {
            if kind != action || id != uuid {
                kept.extend_from_slice(entry);
                count += 1;
            }
        }
        if count == 0 {
            return None;
        }
        let mut packet = Vec::new();
        VarUInt(CPlayerList::PACKET_ID as u32)
            .write(&mut packet)
            .ok()?;
        VarUInt(count).write(&mut packet).ok()?;
        packet.extend(kept);
        Some(packet.into())
    }

    fn enqueue_bedrock_update<T>(
        &self,
        viewer: &Arc<TrackingViewer>,
        client: &crate::net::bedrock::BedrockClient,
        data: Bytes,
        state: &Mutex<T>,
        stale_update: impl FnOnce(&T, Option<&mut Bytes>) -> Option<BedrockUpdate>,
    ) {
        if self.lock_current_viewer(viewer).is_none() {
            return;
        }
        // A state owner can broadcast to viewers. Wait for it outside the viewer lock.
        let current = OnceCell::new();
        client.try_enqueue_packet_data_filtering(
            data,
            |primary| loop {
                let viewer_guard = self.lock_current_viewer(viewer)?;
                let state_guard = match state.try_lock() {
                    Ok(guard) => guard,
                    Err(std::sync::TryLockError::Poisoned(err)) => err.into_inner(),
                    Err(std::sync::TryLockError::WouldBlock) => {
                        drop(viewer_guard);
                        drop(state.lock().unwrap_or_else(PoisonError::into_inner));
                        continue;
                    }
                };
                let stale = stale_update(&state_guard, primary);
                // Keep both guards through filtering and enqueue of replacement packets.
                current.get_or_init(|| (viewer_guard, state_guard, stale));
                return stale.is_none().then_some(());
            },
            |extra| {
                let stale = if let Some((_, _, Some(update))) = current.get() {
                    update.overlaps(self.entity_id, &extra)
                } else {
                    self.is_bedrock_pairing_actor(&extra)
                };
                (!stale).then_some(extra)
            },
        );
    }

    fn send_bedrock_equipment(
        &self,
        viewer: &Arc<TrackingViewer>,
        client: &crate::net::bedrock::BedrockClient,
        living: &crate::entity::living::LivingEntity,
    ) {
        use pumpkin_data::data_component_impl::EquipmentSlot;
        use pumpkin_data::item_stack::ItemStack;
        let Ok(guard) = living.entity_equipment.try_lock() else {
            return;
        };
        let gear = guard.clone();
        drop(guard);
        let send = |data, update, slots: &[EquipmentSlot]| {
            self.enqueue_bedrock_update(
                viewer,
                client,
                data,
                &living.entity_equipment,
                |current, _| {
                    slots
                        .iter()
                        .any(|slot| {
                            let old = gear.equipment.get(slot).unwrap_or(ItemStack::EMPTY);
                            let new = current.equipment.get(slot).unwrap_or(ItemStack::EMPTY);
                            old.uid != new.uid || !old.are_equal(new)
                        })
                        .then_some(update)
                },
            );
        };
        for (slot, container_id) in [
            (EquipmentSlot::MAIN_HAND, 0),
            (EquipmentSlot::OFF_HAND, 119),
        ] {
            let stack = gear.equipment.get(&slot).unwrap_or(ItemStack::EMPTY);
            if !stack.is_empty()
                && let Ok(data) =
                    client.serialize_packet(&living.bedrock_hand_packet(stack, container_id))
            {
                send(data, BedrockUpdate::Hand(container_id), &[slot]);
            }
        }
        let armor = [
            EquipmentSlot::HEAD,
            EquipmentSlot::CHEST,
            EquipmentSlot::LEGS,
            EquipmentSlot::FEET,
            EquipmentSlot::BODY,
        ];
        if armor.iter().any(|slot| {
            gear.equipment
                .get(slot)
                .is_some_and(|stack| !stack.is_empty())
        }) && let Ok(data) =
            client.serialize_packet(&living.bedrock_armor_from_equipment(&gear, &[]))
        {
            send(data, BedrockUpdate::Armor, &armor);
        }
    }

    fn send_bedrock_effects(
        &self,
        viewer: &Arc<TrackingViewer>,
        client: &crate::net::bedrock::BedrockClient,
        living: &crate::entity::living::LivingEntity,
    ) {
        use pumpkin_protocol::bedrock::client::CMobEffect;
        for (effect, identity) in living.bedrock_pairing_effects() {
            let (_, packet) = crate::entity::effect::effect_update_packets(
                self.entity_id,
                &effect,
                false,
                CMobEffect::EVENT_ADD,
            );
            if let Ok(data) = client.serialize_packet(&packet) {
                self.enqueue_bedrock_update(
                    viewer,
                    client,
                    data,
                    &living.active_effects,
                    |active, primary| {
                        let stale = Some(BedrockUpdate::Effect(packet.effect_id.0));
                        let Some(current) = active.get(effect.effect_type) else {
                            return stale;
                        };
                        if identity.strong_count() == 0 {
                            return stale;
                        }
                        // Ordinary ticking preserves identity but shortens the remaining duration.
                        if current.duration != effect.duration
                            && client.is_current_protocol()
                            && let Some(data) = primary
                        {
                            let mut refreshed = packet;
                            refreshed.effect_duration_ticks = VarInt(current.duration);
                            let Ok(bytes) = client.serialize_packet(&refreshed) else {
                                return stale;
                            };
                            *data = bytes;
                        }
                        None
                    },
                );
            }
        }
    }

    fn java_pairing_actor(mut payload: &[u8]) -> Option<i32> {
        use pumpkin_protocol::java::client::play::{
            CRemoveMobEffect, CSpawnEntity, CTeleportEntity, CUpdateMobEffect,
        };

        let id = payload.get_var_int().ok()?.0;
        if [
            CSpawnEntity::to_id(CURRENT_MC_VERSION),
            CUpdateEntityPos::to_id(CURRENT_MC_VERSION),
            CUpdateEntityPosRot::to_id(CURRENT_MC_VERSION),
            CUpdateEntityRot::to_id(CURRENT_MC_VERSION),
            CEntityPositionSync::to_id(CURRENT_MC_VERSION),
            CTeleportEntity::to_id(CURRENT_MC_VERSION),
            CMoveMinecartAlongTrack::to_id(CURRENT_MC_VERSION),
            CSetEntityMetadata::to_id(CURRENT_MC_VERSION),
            CHeadRot::to_id(CURRENT_MC_VERSION),
            CEntityVelocity::to_id(CURRENT_MC_VERSION),
            CProjectilePower::to_id(CURRENT_MC_VERSION),
            CUpdateMobEffect::to_id(CURRENT_MC_VERSION),
            CRemoveMobEffect::to_id(CURRENT_MC_VERSION),
            CSetEquipment::to_id(CURRENT_MC_VERSION),
        ]
        .contains(&id)
        {
            Some(payload.get_var_int().ok()?.0)
        } else {
            None
        }
    }

    fn java_link_update_overlaps(entity_id: i32, mut payload: &[u8]) -> bool {
        use pumpkin_protocol::{ServerPacket, java::client::play::CSetEntityLink};

        let Ok(packet_id) = payload.get_var_int() else {
            return false;
        };
        if packet_id.0 == CSetEntityLink::to_id(CURRENT_MC_VERSION) {
            return CSetEntityLink::read(&mut payload, &CURRENT_MC_VERSION).is_ok_and(|link| {
                link.holding_entity_id == entity_id || link.attached_entity_id == entity_id
            });
        }
        if packet_id.0 != CSetPassengers::to_id(CURRENT_MC_VERSION) {
            return false;
        }
        if payload.get_var_int().is_ok_and(|id| id.0 == entity_id) {
            return true;
        }
        payload.get_var_int().is_ok_and(|count| {
            (0..count.0)
                .map_while(|_| payload.get_var_int().ok())
                .any(|id| id.0 == entity_id)
        })
    }

    fn filter_java_pairing_extra(entity_id: i32, data: Bytes) -> Option<Bytes> {
        (Self::java_pairing_actor(&data) != Some(entity_id)
            && !Self::java_link_update_overlaps(entity_id, &data))
        .then_some(data)
        .and_then(|data| Self::without_java_removal(data, entity_id))
    }

    fn without_java_removal(data: Bytes, entity_id: i32) -> Option<Bytes> {
        let mut payload = data.as_ref();
        if !payload
            .get_var_int()
            .is_ok_and(|id| id.0 == CRemoveEntities::to_id(CURRENT_MC_VERSION))
        {
            return Some(data);
        }
        let count = payload.get_var_int().ok()?.0;
        let mut ids = Vec::new();
        for _ in 0..count {
            let id = payload.get_var_int().ok()?;
            if id.0 != entity_id {
                ids.push(id);
            }
        }
        if ids.is_empty() {
            None
        } else if ids.len() == count as usize {
            Some(data)
        } else {
            JavaClient::encode_packet(&CRemoveEntities::new(&ids)).ok()
        }
    }

    // A cancelled AddActor may be replaced by an observer. Neither motion
    // nor a spawn for another actor makes this viewer ready for metadata.
    fn is_bedrock_actor_spawn(&self, mut payload: &[u8]) -> bool {
        use pumpkin_protocol::bedrock::client::CAddActor;

        VarUInt::read(&mut payload).is_ok_and(|id| id.0 as i32 == CAddActor::PACKET_ID)
            && VarLong::read(&mut payload).is_ok_and(|id| id.0 == i64::from(self.entity_id))
            && VarULong::read(&mut payload).is_ok_and(|id| id.0 == self.entity_id as u64)
    }

    fn is_bedrock_pairing_actor(&self, mut payload: &[u8]) -> bool {
        use pumpkin_protocol::bedrock::client::{
            CAddActor, CAddItemActor, CAddPlayer, CMobEffect,
            mob_armor_equipment::CMobArmorEquipment, mob_equipment::CMobEquipment,
        };
        let Ok(id) = VarUInt::read(&mut payload) else {
            return false;
        };
        let id = id.0 as i32;
        if id == pumpkin_protocol::bedrock::client::CSetActorLink::PACKET_ID {
            let actor = i64::from(self.entity_id);
            return (0..2).any(|_| VarLong::read(&mut payload).is_ok_and(|id| id.0 == actor));
        }
        if id == CRemoveActor::PACKET_ID {
            return VarLong::read(&mut payload).is_ok_and(|id| id.0 == i64::from(self.entity_id));
        }
        if id == CAddPlayer::PACKET_ID {
            return self.entity.get_player().is_some_and(|player| {
                Uuid::read(&mut payload).is_ok_and(|uuid| uuid == player.gameprofile.id)
            });
        }
        if id == CAddActor::PACKET_ID || id == CAddItemActor::PACKET_ID {
            return VarLong::read(&mut payload).is_ok_and(|id| id.0 == i64::from(self.entity_id));
        }
        if id == CVibrationSignal::PACKET_ID {
            return CVibrationSignal::actor_target(payload) == Some(i64::from(self.entity_id));
        }
        if id == pumpkin_protocol::bedrock::server::actor_event::SActorEvent::PACKET_ID {
            return self.entity.get_entity().entity_type == &EntityType::WARDEN
                && VarULong::read(&mut payload).is_ok_and(|id| id.0 == self.entity_id as u64);
        }
        [
            CMoveActorDelta::PACKET_ID,
            CSetActorMotion::PACKET_ID,
            CSetActorData::PACKET_ID,
            CMobEffect::PACKET_ID,
            CMobEquipment::PACKET_ID,
            CMobArmorEquipment::PACKET_ID,
        ]
        .contains(&id)
            && VarULong::read(&mut payload).is_ok_and(|id| id.0 == self.entity_id as u64)
    }

    fn lock_pairing_transitions(&self) -> std::sync::MutexGuard<'_, ()> {
        self.entity
            .get_entity()
            .tracking_pairing_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    // Called under the transition lock. Java events run later on the writer.
    fn begin_removal(&self, player: &Player, java_data: &OnceCell<Option<Bytes>>) -> bool {
        match player.client.as_ref() {
            ClientPlatform::Java(client) => {
                if let Some(data) = java_data.get_or_init(|| {
                    client
                        .serialize_packet(&CRemoveEntities::new(&[self.entity_id.into()]))
                        .ok()
                }) {
                    client.try_enqueue_packet(data.clone());
                }
                false
            }
            ClientPlatform::Bedrock(client) => {
                client.pending_actor_removals().insert(self.entity_id)
            }
            ClientPlatform::SimulatedPlayer(_) => false,
        }
    }

    fn finish_bedrock_removal(&self, player: &Player, world: &World) {
        let Some(client) = player.client.bedrock() else {
            return;
        };
        // A synchronous observer may re-pair this viewer, even on a replacement tracker.
        client.try_enqueue_client_packet(&CRemoveActor::new(VarLong(i64::from(self.entity_id))));
        let transition = self.lock_pairing_transitions();
        client.pending_actor_removals().remove(&self.entity_id);
        let current = world.entity_tracker.get_tracked_entity(self.entity_id);
        let tracker = current.as_deref().unwrap_or(self);
        let viewer = tracker
            .seen_by
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .map
            .get(&player.gameprofile.id)
            .cloned();
        drop(transition);
        if let Some(viewer) = viewer
            && std::ptr::eq(viewer.player.as_ref(), player)
        {
            tracker.send_pairing(&viewer);
        }
    }

    pub fn broadcast_removed(&self, world: &World) {
        let transition = self.lock_pairing_transitions();
        let mut viewers = {
            let mut viewers = self.seen_by.write().unwrap_or_else(PoisonError::into_inner);
            self.retired.store(true, Relaxed);
            self.viewer_count.store(0, Ordering::Release);
            self.bedrock_watchers.store(0, Relaxed);
            viewers.clear_bits();
            std::mem::take(&mut viewers.map)
        };
        let java_data = OnceCell::new();
        viewers.retain(|_, viewer| self.begin_removal(&viewer.player, &java_data));
        drop(transition);
        for viewer in viewers.values() {
            self.finish_bedrock_removal(&viewer.player, world);
        }
    }

    /// Vanilla `TrackedEntity.removePlayer`: despawn on the client, only if it was paired.
    pub fn remove_player(&self, player: &Player) {
        if !self.has_viewer(player) {
            return;
        }
        let transition = self.lock_pairing_transitions();
        if self.remove_viewer(player, false) && self.begin_removal(player, &OnceCell::new()) {
            drop(transition);
            self.finish_bedrock_removal(player, &self.entity.get_entity().world.load());
        }
    }

    /// Only a client-side reset invalidates queued spawns. An ordered removal must
    /// preserve the spawn for any intervening entity events.
    pub fn forget_player(&self, player: &Player) {
        if !self.has_viewer(player) {
            return;
        }
        self.remove_viewer(player, true);
    }

    fn remove_viewer(&self, player: &Player, forget: bool) -> bool {
        use std::collections::hash_map::Entry;

        let mut viewers = self.seen_by.write().unwrap_or_else(PoisonError::into_inner);
        if let Entry::Occupied(entry) = viewers.map.entry(player.gameprofile.id)
            && std::ptr::eq(entry.get().player.as_ref(), player)
        {
            if player.client.bedrock().is_some() {
                self.bedrock_watchers.fetch_sub(1, Relaxed);
            }
            let viewer = entry.remove();
            viewers.clear_bit(viewer.tracker_slot);
            self.viewer_count.fetch_sub(1, Ordering::Release);
            if forget {
                viewer.forgotten.store(true, Ordering::Release);
            }
            true
        } else {
            false
        }
    }

    fn insert_viewer(&self, player: &Arc<Player>) -> Option<Arc<TrackingViewer>> {
        use std::collections::hash_map::Entry;

        let _transition = self.lock_pairing_transitions();
        let mut viewers = self.seen_by.write().unwrap_or_else(PoisonError::into_inner);
        if self.retired.load(Relaxed) || self.entity.get_entity().is_removed() {
            return None;
        }
        let Entry::Vacant(entry) = viewers.map.entry(player.gameprofile.id) else {
            return None;
        };
        let tracker_slot = player.tracker_slot.load(Relaxed);
        let viewer = Arc::new(TrackingViewer {
            tracker_slot,
            bedrock_spawn_queued: AtomicBool::new(false),
            forgotten: AtomicBool::new(false),
            player: player.clone(),
        });
        entry.insert(viewer.clone());
        viewers.set_bit(tracker_slot);
        self.viewer_count.fetch_add(1, Ordering::Release);
        if let Some(client) = player.client.bedrock() {
            self.bedrock_watchers.fetch_add(1, Relaxed);
            if client.pending_actor_removals().contains(&self.entity_id) {
                return None;
            }
        }
        Some(viewer)
    }

    fn lock_current_viewer(&self, viewer: &Arc<TrackingViewer>) -> Option<impl Sized + '_> {
        let seen_by = self.seen_by.read().unwrap_or_else(PoisonError::into_inner);
        (!self.retired.load(Relaxed)
            && !self.entity.get_entity().is_removed()
            && seen_by
                .map
                .get(&viewer.player.gameprofile.id)
                .is_some_and(|current| Arc::ptr_eq(current, viewer)))
        .then_some(seen_by)
    }

    pub fn send_to_tracking_players<P: ClientPacket + Sync>(&self, packet: &P, world: &World) {
        world.record_replay_packet(packet);
        if !self.has_viewers() {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        World::broadcast_java_players(packet, seen_by.map.values().map(|viewer| &viewer.player));
    }

    fn send_movement_to_tracking_players<P: ClientPacket + Sync>(&self, packet: &P) {
        if !self.has_viewers() {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        let mut encoded = None;
        for viewer in seen_by.map.values() {
            let Some(java) = viewer.player.client.java() else {
                continue;
            };
            if java.is_movement_queue_congested() {
                continue;
            }
            let data = match &encoded {
                Some(data) => data,
                None => match JavaClient::encode_packet(packet) {
                    Ok(data) => encoded.insert(data),
                    Err(pumpkin_protocol::ser::WritingError::UnsupportedVersion(_)) => return,
                    Err(err) => {
                        tracing::error!(
                            "Failed to serialize packet {}: {}",
                            std::any::type_name::<P>(),
                            err
                        );
                        return;
                    }
                },
            };
            let _ = java.try_enqueue_movement_packet_data(data.clone());
        }
    }

    pub fn send_to_tracking_players_bedrock<P: BClientPacket + Sync>(
        &self,
        packet: &P,
        _world: &World,
    ) {
        if self.entity.get_entity().entity_type == &EntityType::WARDEN {
            self.send_bedrock_if(packet, |_| true);
            return;
        }
        if !self.has_bedrock_watchers() {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let recipients = seen_by
            .map
            .values()
            .filter_map(|viewer| viewer.player.client.bedrock());
        World::broadcast_bedrock_grouped(packet, recipients);
    }

    fn bedrock_viewers(&self) -> Vec<Arc<TrackingViewer>> {
        if !self.has_bedrock_watchers() {
            return Vec::new();
        }
        self.seen_by
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .map
            .values()
            .filter(|v| v.player.client.bedrock().is_some())
            .cloned()
            .collect()
    }

    /// Observers run synchronously and may remove an actor or replace its pairing.
    /// Snapshot recipients, then validate the exact pairing through enqueue.
    fn send_bedrock_viewer<P: BClientPacket + Sync, G>(
        &self,
        viewer: &Arc<TrackingViewer>,
        packet: &P,
        lock_update: impl FnOnce() -> Option<G>,
    ) -> bool {
        let Some(client) = viewer.player.client.bedrock() else {
            return false;
        };
        if self.lock_current_viewer(viewer).is_none() {
            return false;
        }
        client.serialize_packet(packet).is_ok_and(|bytes| {
            let lock_current = || Some((lock_update()?, self.lock_current_viewer(viewer)?));
            // A translator can deliberately omit an unsupported update. Unlike
            // actor pairing, this needs no replacement to finish the send.
            if !client.is_current_protocol() {
                return client.try_enqueue_packet_data_filtering(
                    bytes,
                    |_| lock_current(),
                    |_| None,
                );
            }
            let original = bytes.clone();
            let replaces = |extra: &Bytes| {
                if *extra == original {
                    return true;
                }
                let mut payload = extra.as_ref();
                matches!(
                    P::PACKET_ID,
                    CSetActorData::PACKET_ID | CVibrationSignal::PACKET_ID
                ) && VarUInt::read(&mut payload).is_ok_and(|id| id.0 as i32 == P::PACKET_ID)
                    && self.is_bedrock_pairing_actor(extra)
            };
            client.try_enqueue_with_replacement(bytes, lock_current, replaces, |extra| {
                (extra != original && !self.is_bedrock_pairing_actor(&extra)).then_some(extra)
            })
        })
    }

    pub(crate) fn send_warden_vibration(
        &self,
        signal: &CVibrationSignal,
        nearby: impl Fn(&Player) -> bool,
    ) -> bool {
        self.send_bedrock_if(signal, |viewer| nearby(&viewer.player))
    }

    fn send_bedrock_if<P: BClientPacket + Sync>(
        &self,
        packet: &P,
        include: impl Fn(&TrackingViewer) -> bool,
    ) -> bool {
        let mut any = false;
        for viewer in self.bedrock_viewers() {
            if viewer.bedrock_spawn_queued.load(Ordering::Acquire) && include(&viewer) {
                any |= self.send_bedrock_viewer(&viewer, packet, || Some(()));
            }
        }
        any
    }

    pub fn send_to_tracking_players_editioned<J: ClientPacket + Sync, B: BClientPacket + Sync>(
        &self,
        je_packet: &J,
        be_packet: &B,
        world: &World,
    ) {
        if self.entity.get_entity().entity_type == &EntityType::WARDEN {
            self.send_to_tracking_players(je_packet, world);
            self.send_bedrock_if(be_packet, |_| true);
            return;
        }
        world.record_replay_packet(je_packet);
        if !self.has_viewers() {
            return;
        }
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        World::broadcast_java_players(je_packet, seen_by.map.values().map(|viewer| &viewer.player));
        if self.has_bedrock_watchers() {
            World::broadcast_bedrock_grouped(
                be_packet,
                seen_by
                    .map
                    .values()
                    .filter_map(|viewer| viewer.player.client.bedrock()),
            );
        }
    }

    pub fn send_to_tracking_players_and_self<P: ClientPacket + Sync>(
        &self,
        packet: &P,
        world: &World,
    ) {
        self.send_to_tracking_players(packet, world);
        if let Some(player) = self.entity.get_player() {
            player.try_send_client_packet(packet);
        }
    }

    pub fn send_to_tracking_players_and_self_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
        world: &World,
    ) {
        self.send_to_tracking_players_editioned(je_packet, be_packet, world);
        if let Some(player) = self.entity.get_player() {
            player.try_enqueue_packet_editioned(je_packet, be_packet);
        }
    }

    pub fn send_to_tracking_players_filtered<P: ClientPacket + Sync, F: Fn(&Player) -> bool>(
        &self,
        packet: &P,
        world: &World,
        filter: F,
    ) {
        world.record_replay_packet(packet);
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        World::broadcast_java_players(
            packet,
            seen_by
                .map
                .values()
                .map(|viewer| &viewer.player)
                .filter(|p| filter(p)),
        );
    }

    pub fn send_to_tracking_players_filtered_editioned<
        J: ClientPacket + Sync,
        B: BClientPacket + Sync,
        F: Fn(&Player) -> bool,
    >(
        &self,
        je_packet: &J,
        be_packet: &B,
        world: &World,
        filter: F,
    ) {
        world.record_replay_packet(je_packet);
        let seen_by = self
            .seen_by
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seen_by.is_empty() {
            return;
        }
        let recipients = seen_by
            .map
            .values()
            .map(|viewer| &viewer.player)
            .filter(|p| filter(p));
        if !self.has_bedrock_watchers() {
            World::broadcast_java_players(je_packet, recipients);
            return;
        }
        let mut java_recipients = Vec::new();
        let mut bedrock_recipients = Vec::new();
        for p in recipients {
            match p.client.as_ref() {
                ClientPlatform::Java(java_client) => java_recipients.push(java_client),
                ClientPlatform::Bedrock(be_client) => bedrock_recipients.push(be_client),
                ClientPlatform::SimulatedPlayer(_) => {}
            }
        }
        World::broadcast_java_clients(je_packet, java_recipients.into_iter());
        World::broadcast_bedrock_grouped(be_packet, bedrock_recipients.into_iter());
    }
}

#[derive(Default)]
struct TrackerSlotPool {
    next: usize,
    free: Vec<usize>,
}

impl TrackerSlotPool {
    fn allocate(&mut self) -> usize {
        self.free.pop().unwrap_or_else(|| {
            let slot = self.next;
            self.next = self.next.saturating_add(1);
            slot
        })
    }

    fn release(&mut self, slot: usize) {
        if slot != usize::MAX {
            self.free.push(slot);
        }
    }
}

pub struct EntityTracker {
    pub entity_map: DashMap<i32, Arc<TrackedEntity>>,
    /// Chunk coordinate -> entity IDs currently indexed in that chunk.
    chunk_entities: DashMap<Vector2<i32>, FxHashSet<i32>>,
    slot_pool: Mutex<TrackerSlotPool>,
    crowd_cache: RwLock<CrowdCutoffCache>,
}

impl Default for EntityTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl EntityTracker {
    #[must_use]
    pub fn new() -> Self {
        Self {
            entity_map: DashMap::new(),
            chunk_entities: DashMap::new(),
            slot_pool: Mutex::default(),
            crowd_cache: RwLock::new(CrowdCutoffCache::default()),
        }
    }

    fn cached_vis_cutoff_sq(&self, chunk: Vector2<i32>) -> f64 {
        let guard = self
            .crowd_cache
            .read()
            .unwrap_or_else(PoisonError::into_inner);
        if guard.max_visible == 0 {
            return f64::INFINITY;
        }
        guard
            .per_chunk
            .get(&chunk)
            .map_or(f64::INFINITY, |c| c.vis)
    }

    fn compute_chunk_cutoffs(
        dists: &mut [f64],
        full_max: usize,
        half_max: usize,
        max_visible: usize,
    ) -> ChunkCrowdCutoffsSq {
        let vis = if max_visible > 0 && dists.len() > max_visible {
            *dists
                .select_nth_unstable_by(max_visible, f64::total_cmp)
                .1
        } else {
            f64::INFINITY
        };
        let (full, half) = Self::compute_crowd_cutoffs(dists, full_max, half_max);
        ChunkCrowdCutoffsSq { full, half, vis }
    }

    /// Refreshes per-chunk crowd LOD and `max-visible-players` distance cutoffs when
    /// the cache interval has elapsed, player count changed, or config reloaded.
    ///
    /// Returns `(recomputed, max_visible_changed)`.
    #[expect(clippy::too_many_lines)]
    fn refresh_crowd_cutoffs(
        &self,
        world_age: i64,
        players: &[Arc<Player>],
        crowd_lod_enabled: bool,
        crowd_lod: &CrowdLodConfig,
        hide_chunks: u32,
    ) -> (bool, bool) {
        let active = crowd_lod_enabled || crowd_lod.max_visible_players > 0;
        if !active {
            let mut cache = self
                .crowd_cache
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            let max_visible_changed = cache.max_visible != 0;
            if max_visible_changed || !cache.per_chunk.is_empty() {
                cache.per_chunk.clear();
                cache.max_visible = 0;
                cache.last_tick = i64::MIN;
            }
            return (false, max_visible_changed);
        }

        let interval = crowd_lod.cutoff_update_interval_ticks.max(1) as i64;
        let (needs_refresh, max_visible_changed) = {
            let cache = self
                .crowd_cache
                .read()
                .unwrap_or_else(PoisonError::into_inner);
            let mv_changed = cache.max_visible != crowd_lod.max_visible_players;
            let missing_chunk = cache.max_visible > 0
                && !cache.per_chunk.is_empty()
                && players
                    .iter()
                    .any(|p| !cache.per_chunk.contains_key(&crowd_cell(p.get_entity().pos.load())));
            let due = cache.last_tick == i64::MIN
                || world_age.saturating_sub(cache.last_tick) >= interval
                || cache.player_count != players.len()
                || cache.full_max != crowd_lod.full_max_players
                || cache.half_max != crowd_lod.half_max_players
                || mv_changed
                || cache.hide_chunks != hide_chunks
                || missing_chunk;
            (due, mv_changed)
        };
        if !needs_refresh {
            return (false, false);
        }

        let min_trigger = match (crowd_lod_enabled, crowd_lod.max_visible_players > 0) {
            (true, true) => crowd_lod
                .full_max_players
                .min(crowd_lod.max_visible_players),
            (true, false) => crowd_lod.full_max_players,
            (false, true) => crowd_lod.max_visible_players,
            (false, false) => usize::MAX,
        };
        if players.len() <= min_trigger {
            let mut cache = self
                .crowd_cache
                .write()
                .unwrap_or_else(PoisonError::into_inner);
            let had_entries = !cache.per_chunk.is_empty();
            cache.last_tick = world_age;
            cache.player_count = players.len();
            cache.full_max = crowd_lod.full_max_players;
            cache.half_max = crowd_lod.half_max_players;
            cache.max_visible = crowd_lod.max_visible_players;
            cache.hide_chunks = hide_chunks;
            cache.per_chunk.clear();
            return (had_entries, max_visible_changed);
        }

        let mut player_positions = Vec::with_capacity(players.len());
        let mut cell_accum: FxHashMap<Vector2<i32>, (f64, f64, u32)> = FxHashMap::default();
        for player in players {
            let entity = player.get_entity();
            let pos = entity.pos.load();
            if player.gamemode.load() != GameMode::Spectator {
                player_positions.push((pos.x, pos.z));
            }
            let cell = crowd_cell(pos);
            let entry = cell_accum.entry(cell).or_insert((0.0, 0.0, 0));
            entry.0 += pos.x;
            entry.1 += pos.z;
            entry.2 = entry.2.saturating_add(1);
        }
        let occupied_cells: Vec<(Vector2<i32>, f64, f64)> = cell_accum
            .into_iter()
            .map(|(cell, (sx, sz, count))| {
                let inv = 1.0 / f64::from(count.max(1));
                (cell, sx * inv, sz * inv)
            })
            .collect();
        let max_range_sq = if hide_chunks > 0 {
            let blocks = f64::from(hide_chunks).mul_add(16.0, 16.0);
            blocks * blocks
        } else {
            f64::INFINITY
        };
        let full_max = if crowd_lod_enabled {
            crowd_lod.full_max_players
        } else {
            usize::MAX
        };
        let half_max = if crowd_lod_enabled {
            crowd_lod.half_max_players
        } else {
            usize::MAX
        };
        let max_visible = crowd_lod.max_visible_players;

        let computed: Vec<(Vector2<i32>, ChunkCrowdCutoffsSq)> = occupied_cells
            .par_iter()
            .map_init(Vec::new, |dists, &(cell, cx, cz)| {
                dists.clear();
                dists.reserve(player_positions.len());
                for &(px, pz) in &player_positions {
                    let dx = cx - px;
                    let dz = cz - pz;
                    let d2 = dx.mul_add(dx, dz * dz);
                    if d2 <= max_range_sq {
                        dists.push(d2);
                    }
                }
                let cutoffs = Self::compute_chunk_cutoffs(dists, full_max, half_max, max_visible);
                (cell, cutoffs)
            })
            .collect();

        let mut cache = self
            .crowd_cache
            .write()
            .unwrap_or_else(PoisonError::into_inner);
        cache.last_tick = world_age;
        cache.player_count = players.len();
        cache.full_max = crowd_lod.full_max_players;
        cache.half_max = crowd_lod.half_max_players;
        cache.max_visible = crowd_lod.max_visible_players;
        cache.hide_chunks = hide_chunks;
        cache.per_chunk.clear();
        cache.per_chunk.reserve(computed.len());
        for (chunk, cutoffs) in computed {
            cache.per_chunk.insert(chunk, cutoffs);
        }
        (true, max_visible_changed)
    }

    fn ensure_player_slot(&self, player: &Player) -> usize {
        let existing = player.tracker_slot.load(Relaxed);
        if existing != usize::MAX {
            return existing;
        }
        let candidate = self
            .slot_pool
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .allocate();
        match player
            .tracker_slot
            .compare_exchange(usize::MAX, candidate, Relaxed, Relaxed)
        {
            Ok(_) => candidate,
            Err(actual) => {
                self.slot_pool
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .release(candidate);
                actual
            }
        }
    }

    fn release_player_slot(&self, player: &Player) {
        let slot = player.tracker_slot.swap(usize::MAX, Relaxed);
        if slot != usize::MAX {
            self.slot_pool
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .release(slot);
        }
    }

    fn insert_chunk_entry(&self, chunk: Vector2<i32>, entity_id: i32) {
        self.chunk_entities
            .entry(chunk)
            .or_default()
            .insert(entity_id);
    }

    fn remove_chunk_entry(&self, chunk: Vector2<i32>, entity_id: i32) {
        let remove_bucket = self.chunk_entities.get_mut(&chunk).is_some_and(|mut ids| {
            ids.remove(&entity_id);
            ids.is_empty()
        });
        if remove_bucket {
            self.chunk_entities
                .remove_if(&chunk, |_, ids| ids.is_empty());
        }
    }

    fn sync_tracked_chunk(&self, tracked: &TrackedEntity, new_chunk: Vector2<i32>) {
        let old_chunk = tracked.indexed_chunk.swap(new_chunk);
        if old_chunk != new_chunk {
            self.remove_chunk_entry(old_chunk, tracked.entity_id);
            if !tracked.retired.load(Relaxed) && self.entity_map.contains_key(&tracked.entity_id) {
                self.insert_chunk_entry(new_chunk, tracked.entity_id);
            }
        }
    }

    #[must_use]
    pub fn get_tracked_entity(&self, entity_id: i32) -> Option<Arc<TrackedEntity>> {
        self.entity_map.get(&entity_id).map(|r| r.value().clone())
    }

    #[must_use]
    pub fn has_entity_with_id(&self, entity_id: i32) -> bool {
        self.entity_map.contains_key(&entity_id)
    }

    fn tracking_snapshot(
        &self,
        filter: impl Fn(&TrackedEntity) -> bool,
    ) -> Vec<Arc<TrackedEntity>> {
        // Pairing can fire packet observers that add or remove a tracked entity.
        self.entity_map
            .iter()
            .filter(|entry| filter(entry.value()))
            .map(|entry| entry.value().clone())
            .collect()
    }

    #[must_use]
    pub fn is_tracked_by_any_player(&self, entity_id: i32) -> bool {
        self.entity_map
            .get(&entity_id)
            .is_some_and(|t| t.has_viewers())
    }

    pub fn for_each_entity_tracked_by<F: FnMut(&Arc<dyn EntityBase>)>(
        &self,
        player: &Player,
        mut f: F,
    ) {
        for entry in &self.entity_map {
            if entry.value().is_seen_by_player(player) {
                f(&entry.value().entity);
            }
        }
    }

    pub fn add_entity(&self, entity: &Arc<dyn EntityBase>, world: &World) {
        let entity_type = entity.get_entity().entity_type;
        let range = entity_type.client_tracking_range;
        if range == 0 {
            return;
        }
        if let Some(player) = entity.get_player() {
            self.ensure_player_slot(player);
        }
        let update_interval = entity_type.update_interval;
        let track_deltas = entity_type.track_deltas;
        let entity_id = entity.get_entity().entity_id;

        let tracked = Arc::new(TrackedEntity::new(
            entity.clone(),
            range,
            update_interval,
            track_deltas,
        ));
        let chunk = tracked.indexed_chunk.load();
        if let Some(old) = self.entity_map.insert(entity_id, tracked.clone()) {
            old.retired.store(true, Relaxed);
            self.remove_chunk_entry(old.indexed_chunk.load(), entity_id);
        }
        self.insert_chunk_entry(chunk, entity_id);

        let players = world.players.load();
        tracked.update_players(players.as_ref(), world);
    }

    /// Must only be called after the player's own `CLogin` packet has been sent.
    pub fn pair_new_player_with_tracked_entities(&self, player_arc: &Arc<Player>, world: &World) {
        self.ensure_player_slot(player_arc);
        let entity_id = player_arc.get_entity().entity_id;
        for tracked in self.tracking_snapshot(|tracked| tracked.entity_id != entity_id) {
            tracked.update_player(player_arc, world);
        }
    }

    /// Vanilla `PlayerList.respawn` -> viewers drop the dead entity, then spawn it fresh.
    pub fn respawn_entity(&self, entity: &Arc<dyn EntityBase>, world: &World) {
        if let Some((_, tracked)) = self.entity_map.remove(&entity.get_entity().entity_id) {
            tracked.retired.store(true, Relaxed);
            self.remove_chunk_entry(tracked.indexed_chunk.load(), tracked.entity_id);
            tracked.broadcast_removed(world);
        }
        self.add_entity(entity, world);
    }

    /// Vanilla `PlayerList.respawn` recreates the player -> forget and re-pair it as a viewer.
    pub fn repair_respawned_player(&self, player: &Arc<Player>, world: &World) {
        self.ensure_player_slot(player);
        let entity_id = player.get_entity().entity_id;
        for tracked in self.tracking_snapshot(|tracked| tracked.entity_id != entity_id) {
            tracked.forget_player(player);
            tracked.update_player(player, world);
        }
    }

    /// Pairs entities in chunks whose packet was just queued for `player`.
    pub fn update_player_chunks(
        &self,
        player: &Arc<Player>,
        _world: &World,
        chunks: &[Vector2<i32>],
    ) {
        if chunks.is_empty() {
            return;
        }
        let ready_set = {
            let sender = player
                .chunk_sender
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let mut ready = FxHashSet::with_capacity_and_hasher(chunks.len(), FxBuildHasher);
            for &chunk in chunks {
                if sender.is_chunk_ready(&chunk) {
                    ready.insert(chunk);
                }
            }
            ready
        };
        if ready_set.is_empty() {
            return;
        }
        self.update_player_chunks_with_ready_set(player, &ready_set);
    }

    /// Zero-lock variant for callers whose `chunks` were just marked ready on
    /// `player.chunk_sender`.
    pub fn update_player_ready_chunks(&self, player: &Arc<Player>, chunks: &[Vector2<i32>]) {
        if chunks.is_empty() {
            return;
        }
        let to_update = self.collect_tracked_in_chunks(player, chunks.iter().copied());
        if to_update.is_empty() {
            return;
        }
        let ready_set: FxHashSet<Vector2<i32>> = chunks.iter().copied().collect();
        self.pair_ready_entities(player, &ready_set, to_update);
    }

    fn collect_tracked_in_chunks(
        &self,
        player: &Arc<Player>,
        chunks: impl IntoIterator<Item = Vector2<i32>>,
    ) -> Vec<Arc<TrackedEntity>> {
        let entity_id = player.get_entity().entity_id;
        let mut to_update = Vec::new();
        for chunk in chunks {
            let Some(ids) = self.chunk_entities.get(&chunk) else {
                continue;
            };
            for &id in ids.value() {
                if id != entity_id
                    && let Some(tracked) = self.entity_map.get(&id)
                {
                    to_update.push(tracked.value().clone());
                }
            }
        }
        to_update
    }

    fn update_player_chunks_with_ready_set(
        &self,
        player: &Arc<Player>,
        ready_set: &FxHashSet<Vector2<i32>>,
    ) {
        let to_update = self.collect_tracked_in_chunks(player, ready_set.iter().copied());
        if to_update.is_empty() {
            return;
        }
        self.pair_ready_entities(player, ready_set, to_update);
    }

    fn pair_ready_entities(
        &self,
        player: &Arc<Player>,
        ready_set: &FxHashSet<Vector2<i32>>,
        to_update: Vec<Arc<TrackedEntity>>,
    ) {
        self.ensure_player_slot(player);
        let player_pos = player.get_entity().pos.load();
        let player_vd = get_view_distance(player).get() as i32;
        let watched = player.watched_section.load();
        let vis_cutoff_sq = self.cached_vis_cutoff_sq(crowd_cell(player_pos));
        for tracked in to_update {
            let entity_chunk = tracked.entity.get_entity().chunk_pos.load();
            if !watched.is_within_distance(entity_chunk.x, entity_chunk.y) {
                tracked.remove_player(player);
                continue;
            }
            let entity_pos = tracked.entity.get_entity().pos.load();
            if tracked.entity.get_player().is_some() && vis_cutoff_sq.is_finite() {
                let dx = player_pos.x - entity_pos.x;
                let dz = player_pos.z - entity_pos.z;
                let dist_sq = dx.mul_add(dx, dz * dz);
                if dist_sq > vis_cutoff_sq && !tracked.is_seen_by_player(player) {
                    continue;
                }
            }
            let effective_range = tracked.get_effective_range();
            let known_ready = ready_set.contains(&entity_chunk).then_some(ready_set);
            tracked.update_player_in_view(
                player,
                player_pos,
                player_vd,
                entity_chunk,
                entity_pos,
                effective_range,
                true,
                known_ready,
            );
        }
    }

    pub fn remove_entity(&self, entity: &dyn EntityBase, world: &World) {
        let entity_id = entity.get_entity().entity_id;
        if let Some(player) = entity.get_player() {
            for tracked in self.tracking_snapshot(|tracked| tracked.is_seen_by_player(player)) {
                tracked.remove_player(player);
            }
            self.release_player_slot(player);
        }

        if let Some((_, tracked)) = self.entity_map.remove(&entity_id) {
            tracked.retired.store(true, Relaxed);
            self.remove_chunk_entry(tracked.indexed_chunk.load(), entity_id);
            tracked.broadcast_removed(world);
        }
    }

    pub fn update_player_position(&self, player: &Arc<Player>, _world: &World) {
        let player_id = player.get_entity().entity_id;
        if let Some(tracked) = self.entity_map.get(&player_id) {
            tracked.pos_dirty.store(true, Relaxed);
        }
    }

    pub fn update_entity_position(&self, entity: &dyn EntityBase, world: &World) {
        if let Some(tracked) = self.get_tracked_entity(entity.get_entity().entity_id) {
            let entity_base = entity.get_entity();
            let new_pos = chunk_section_from_pos(&entity_base.block_pos.load());
            tracked.last_section_pos.store(new_pos);
            self.sync_tracked_chunk(&tracked, entity_base.chunk_pos.load());
            let players = world.players.load();
            tracked.update_players(players.as_ref(), world);
        }
    }

    #[inline]
    fn compute_crowd_cutoffs(dists: &mut [f64], full_max: usize, half_max: usize) -> (f64, f64) {
        if dists.len() <= full_max {
            return (f64::INFINITY, f64::INFINITY);
        }
        let full_cutoff = *dists.select_nth_unstable_by(full_max, f64::total_cmp).1;
        let half_idx = full_max.saturating_add(half_max);
        let half_cutoff = if dists.len() > half_idx {
            *dists[full_max..]
                .select_nth_unstable_by(half_max, f64::total_cmp)
                .1
        } else {
            f64::INFINITY
        };
        (full_cutoff, half_cutoff)
    }

    #[inline]
    fn select_player_tick_batch(
        upd: &PlayerTickUpdate,
        viewer_pos: Vector3<f64>,
        player_lod_enabled: bool,
        full_dist_sq: f64,
        half_dist_sq: f64,
        crowd_full_cutoff_sq: f64,
        crowd_half_cutoff_sq: f64,
    ) -> Option<&EncodedJavaBatch> {
        if !player_lod_enabled {
            return Some(&upd.full);
        }
        let dx = viewer_pos.x - upd.pos.x;
        let dz = viewer_pos.z - upd.pos.z;
        let dist_sq = dx.mul_add(dx, dz * dz);
        if dist_sq <= full_dist_sq && dist_sq <= crowd_full_cutoff_sq {
            Some(&upd.full)
        } else if dist_sq <= half_dist_sq && dist_sq <= crowd_half_cutoff_sq {
            if upd.force_pos_sync {
                Some(upd.sync.as_ref().unwrap_or(&upd.full))
            } else if upd.half_tier_due {
                upd.half
                    .as_ref()
                    .or(upd.meta_only.as_ref())
                    .or(upd.sync.as_ref())
            } else {
                upd.meta_only.as_ref()
            }
        } else if dist_sq > crowd_half_cutoff_sq {
            if upd.force_pos_sync {
                Some(upd.sync.as_ref().unwrap_or(&upd.full))
            } else if upd.crowd_tier_due {
                upd.crowd
                    .as_ref()
                    .or(upd.meta_only.as_ref())
                    .or(upd.sync.as_ref())
            } else {
                None
            }
        } else if upd.force_pos_sync {
            Some(upd.sync.as_ref().unwrap_or(&upd.full))
        } else if upd.quarter_tier_due {
            upd.quarter
                .as_ref()
                .or(upd.meta_only.as_ref())
                .or(upd.sync.as_ref())
        } else {
            upd.meta_only.as_ref()
        }
    }

    fn write_player_tick_update(
        java: &JavaClient,
        batch: &EncodedJavaBatch,
        threshold: Option<usize>,
        can_batch: bool,
        batch_len: usize,
        buf: &mut Vec<u8>,
    ) {
        if can_batch {
            match threshold {
                None => {
                    if buf.is_empty() {
                        buf.reserve(1024.min(batch_len * 32));
                    }
                    buf.extend_from_slice(&batch.framed_uncompressed);
                }
                Some(t) if batch.max_raw_len < t => {
                    if buf.is_empty() {
                        buf.reserve(1024.min(batch_len * 32));
                    }
                    buf.extend_from_slice(&batch.framed_compressed_zero);
                }
                Some(_) => {
                    if !buf.is_empty() {
                        let _ = java.try_enqueue_pre_framed_batch(Bytes::from(std::mem::take(buf)));
                    }
                    for raw in &batch.raw_packets {
                        let _ = java.try_enqueue_movement_packet_data(raw.clone());
                    }
                }
            }
        } else {
            for raw in &batch.raw_packets {
                let _ = java.try_enqueue_movement_packet_data(raw.clone());
            }
        }
    }

    pub fn update_all(&self, world: &World) {
        self.update_all_with_player_velocities(world, &FxHashMap::default());
    }

    #[expect(clippy::too_many_lines)]
    pub fn update_all_with_player_velocities(
        &self,
        world: &World,
        pending_velocities: &FxHashMap<i32, (Bytes, Vector3<f64>)>,
    ) {
        let beetroot_cfg = pumpkin_config::beetroot::get();
        let player_lod = &beetroot_cfg.entity_lod.players;
        let crowd_lod = &beetroot_cfg.entity_lod.crowd;
        let mob_lod = &beetroot_cfg.entity_lod.mobs;
        let player_lod_enabled = player_lod.enabled;
        let crowd_lod_enabled = player_lod_enabled && crowd_lod.enabled;
        let full_dist_sq = player_lod.full_dist_sq();
        let half_dist_sq = player_lod.half_dist_sq();
        let players = world.players.load();
        let world_age = world.get_world_age();
        let hide_chunks = if player_lod_enabled {
            player_lod.hide_chunks
        } else {
            0
        };
        let (cutoffs_recomputed, max_visible_changed) = self.refresh_crowd_cutoffs(
            world_age,
            &players,
            crowd_lod_enabled,
            crowd_lod,
            hide_chunks,
        );
        let tracked_entities = self.tracking_snapshot(|_| true);

        // Flush coalesced player moves and deferred velocity updates via a viewer-centric
        // parallel gather before updating pairs so newly paired viewers spawn directly at
        // the current position without a double-move.
        if !players.is_empty() {
            let updates: Vec<PlayerTickUpdate> = players
                .par_iter()
                .filter_map(|player| {
                    let entity_id = player.get_entity().entity_id;
                    let tracked = self.entity_map.get(&entity_id)?.value().clone();
                    let extra_vel = pending_velocities.get(&entity_id).cloned();
                    tracked.take_player_java_updates(world, extra_vel, player_lod, crowd_lod)
                })
                .collect();

            if !updates.is_empty() {
                let crowd_guard = self
                    .crowd_cache
                    .read()
                    .unwrap_or_else(PoisonError::into_inner);
                let use_chunk_cutoffs = crowd_lod_enabled && !crowd_guard.per_chunk.is_empty();
                let all_slotted = players
                    .iter()
                    .all(|p| p.tracker_slot.load(Relaxed) != usize::MAX);
                if all_slotted {
                    // Hold `seen_by` read guards across the parallel viewer gather to avoid
                    // cloning every moving player's viewer bitset each tick.
                    let bit_updates: Vec<(&PlayerTickUpdate, RwLockReadGuard<'_, ViewerSet>)> =
                        updates
                            .iter()
                            .map(|upd| {
                                let guard = upd
                                    .tracked
                                    .seen_by
                                    .read()
                                    .unwrap_or_else(PoisonError::into_inner);
                                (upd, guard)
                            })
                            .collect();

                    players.par_iter().for_each(|viewer| {
                        let Some(java) = viewer.client.java() else {
                            return;
                        };
                        if java.is_movement_queue_congested() {
                            return;
                        }
                        let viewer_entity = viewer.get_entity();
                        let viewer_pos = if player_lod_enabled {
                            viewer_entity.pos.load()
                        } else {
                            Vector3::default()
                        };
                        let viewer_slot = viewer.tracker_slot.load(Relaxed);
                        let cutoffs = if use_chunk_cutoffs {
                            crowd_guard
                                .per_chunk
                                .get(&crowd_cell(viewer_pos))
                                .copied()
                                .unwrap_or(ChunkCrowdCutoffsSq::UNLIMITED)
                        } else {
                            ChunkCrowdCutoffsSq::UNLIMITED
                        };
                        let threshold = java.compression_threshold();
                        let can_batch = !java.has_packet_sent_handlers();
                        let mut buf: Vec<u8> = Vec::new();
                        for (upd, guard) in &bit_updates {
                            if !bitset_has(&guard.bits, viewer_slot) {
                                continue;
                            }
                            let Some(batch) = Self::select_player_tick_batch(
                                upd,
                                viewer_pos,
                                player_lod_enabled,
                                full_dist_sq,
                                half_dist_sq,
                                cutoffs.full,
                                cutoffs.half,
                            ) else {
                                continue;
                            };
                            Self::write_player_tick_update(
                                java,
                                batch,
                                threshold,
                                can_batch,
                                bit_updates.len(),
                                &mut buf,
                            );
                        }
                        if !buf.is_empty() {
                            let _ = java.try_enqueue_pre_framed_batch(Bytes::from(buf));
                        }
                    });
                    drop(bit_updates);
                } else {
                    let locked_updates: Vec<_> = updates
                        .iter()
                        .map(|upd| {
                            let guard = upd
                                .tracked
                                .seen_by
                                .read()
                                .unwrap_or_else(PoisonError::into_inner);
                            (upd, guard)
                        })
                        .collect();

                    players.par_iter().for_each(|viewer| {
                        let Some(java) = viewer.client.java() else {
                            return;
                        };
                        if java.is_movement_queue_congested() {
                            return;
                        }
                        let viewer_entity = viewer.get_entity();
                        let viewer_pos = if player_lod_enabled {
                            viewer_entity.pos.load()
                        } else {
                            Vector3::default()
                        };
                        let viewer_id = viewer.gameprofile.id;
                        let viewer_slot = viewer.tracker_slot.load(Relaxed);
                        let cutoffs = if use_chunk_cutoffs {
                            crowd_guard
                                .per_chunk
                                .get(&crowd_cell(viewer_pos))
                                .copied()
                                .unwrap_or(ChunkCrowdCutoffsSq::UNLIMITED)
                        } else {
                            ChunkCrowdCutoffsSq::UNLIMITED
                        };
                        let threshold = java.compression_threshold();
                        let can_batch = !java.has_packet_sent_handlers();
                        let mut buf: Vec<u8> = Vec::new();
                        for (upd, seen_guard) in &locked_updates {
                            let seen = if viewer_slot == usize::MAX {
                                seen_guard.map.contains_key(&viewer_id)
                            } else {
                                seen_guard.has_bit(viewer_slot)
                            };
                            if !seen {
                                continue;
                            }
                            let Some(batch) = Self::select_player_tick_batch(
                                upd,
                                viewer_pos,
                                player_lod_enabled,
                                full_dist_sq,
                                half_dist_sq,
                                cutoffs.full,
                                cutoffs.half,
                            ) else {
                                continue;
                            };
                            Self::write_player_tick_update(
                                java,
                                batch,
                                threshold,
                                can_batch,
                                locked_updates.len(),
                                &mut buf,
                            );
                        }
                        if !buf.is_empty() {
                            let _ = java.try_enqueue_pre_framed_batch(Bytes::from(buf));
                        }
                    });
                    drop(locked_updates);
                }
                drop(crowd_guard);
            }
        }

        let vis_interval = if players.len() <= 8 {
            1
        } else {
            crowd_lod.visibility_update_interval_ticks.max(1) as i64
        };
        let force_player_visibility =
            max_visible_changed || (crowd_lod.max_visible_players > 0 && cutoffs_recomputed);
        let visibility_tick_due =
            force_player_visibility || vis_interval <= 1 || world_age.rem_euclid(vis_interval) == 0;

        let states: Vec<EntityMoveState> = tracked_entities
            .par_iter()
            .map(|tracked| {
                let entity_base = tracked.entity.get_entity();
                let new_section = chunk_section_from_pos(&entity_base.block_pos.load());
                let old_section = tracked.last_section_pos.load();
                let entity_chunk = entity_base.chunk_pos.load();
                let section_changed = old_section != new_section;
                let chunk_changed = old_section.x != new_section.x || old_section.z != new_section.z;
                let sub_section_moved = if visibility_tick_due {
                    tracked.pos_dirty.swap(false, Relaxed)
                } else {
                    false
                };
                let moved = chunk_changed
                    || (visibility_tick_due && (section_changed || sub_section_moved))
                    || (force_player_visibility && tracked.entity.get_player().is_some());
                if entity_chunk != tracked.indexed_chunk.load() {
                    self.sync_tracked_chunk(tracked, entity_chunk);
                }
                if section_changed {
                    tracked.last_section_pos.store(new_section);
                }
                EntityMoveState {
                    entity_chunk,
                    chunk_changed,
                    moved,
                }
            })
            .collect();

        if !players.is_empty() {
            let mut moved_player_ids = FxHashSet::default();
            let mut moved_entity_chunks = FxHashSet::default();
            for (tracked, state) in tracked_entities.iter().zip(&states) {
                if state.moved {
                    moved_entity_chunks.insert(state.entity_chunk);
                    if tracked.entity.get_player().is_some() {
                        moved_player_ids.insert(tracked.entity_id);
                    }
                }
            }

            if !moved_entity_chunks.is_empty() || !moved_player_ids.is_empty() {
                let all_entity_chunks: FxHashSet<Vector2<i32>> = if moved_player_ids.is_empty() {
                    FxHashSet::default()
                } else {
                    states.iter().map(|state| state.entity_chunk).collect()
                };

                let crowd_guard = self
                    .crowd_cache
                    .read()
                    .unwrap_or_else(PoisonError::into_inner);
                let vis_cap_active =
                    crowd_guard.max_visible > 0 && !crowd_guard.per_chunk.is_empty();
                let player_watched: Vec<(i32, usize, Vector3<f64>, Cylindrical, i32, f64)> = players
                    .iter()
                    .map(|player| {
                        let entity = player.get_entity();
                        let pos = entity.pos.load();
                        let vis_cutoff_sq = if vis_cap_active {
                            crowd_guard
                                .per_chunk
                                .get(&crowd_cell(pos))
                                .map_or(f64::INFINITY, |c| c.vis)
                        } else {
                            f64::INFINITY
                        };
                        (
                            entity.entity_id,
                            player.tracker_slot.load(Relaxed),
                            pos,
                            player.watched_section.load(),
                            get_view_distance(player).get() as i32,
                            vis_cutoff_sq,
                        )
                    })
                    .collect();
                drop(crowd_guard);

                let snapshot_ready_chunks = |idx: usize| -> FxHashSet<Vector2<i32>> {
                    let (entity_id, _, _, watched, _, _) = player_watched[idx];
                    let candidates = if moved_player_ids.contains(&entity_id) {
                        &all_entity_chunks
                    } else {
                        &moved_entity_chunks
                    };
                    if !candidates
                        .iter()
                        .any(|chunk| watched.is_within_distance(chunk.x, chunk.y))
                    {
                        return FxHashSet::default();
                    }
                    let sender = players[idx]
                        .chunk_sender
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner);
                    candidates
                        .iter()
                        .copied()
                        .filter(|chunk| {
                            watched.is_within_distance(chunk.x, chunk.y)
                                && sender.is_chunk_ready(chunk)
                        })
                        .collect()
                };

                let ready_per_player: Vec<FxHashSet<Vector2<i32>>> = if players.len() >= 4 {
                    (0..players.len())
                        .into_par_iter()
                        .map(snapshot_ready_chunks)
                        .collect()
                } else {
                    (0..players.len()).map(snapshot_ready_chunks).collect()
                };

                let all_snapshots: Vec<PlayerViewSnapshot<'_>> = players
                    .iter()
                    .zip(&player_watched)
                    .zip(&ready_per_player)
                    .map(
                        |(
                            (
                                player,
                                &(
                                    entity_id,
                                    tracker_slot,
                                    pos,
                                    watched,
                                    view_distance,
                                    vis_cutoff_sq,
                                ),
                            ),
                            ready_chunks,
                        )| {
                            PlayerViewSnapshot {
                                player,
                                entity_id,
                                tracker_slot,
                                pos,
                                watched,
                                view_distance,
                                ready_chunks,
                                vis_cutoff_sq,
                            }
                        },
                    )
                    .collect();

                let moved_snapshots: Vec<PlayerViewSnapshot<'_>> = if moved_player_ids.is_empty() {
                    Vec::new()
                } else {
                    all_snapshots
                        .iter()
                        .copied()
                        .filter(|snap| moved_player_ids.contains(&snap.entity_id))
                        .collect()
                };

                tracked_entities
                    .par_iter()
                    .zip(&states)
                    .for_each(|(tracked, state)| {
                        if state.moved {
                            tracked.update_players_from_snapshots(
                                &all_snapshots,
                                state.entity_chunk,
                                state.chunk_changed,
                            );
                        } else if !moved_snapshots.is_empty() {
                            tracked.update_players_from_snapshots(
                                &moved_snapshots,
                                state.entity_chunk,
                                false,
                            );
                        }
                    });
            }
        }

        tracked_entities.par_iter().for_each(|tracked| {
            if tracked.entity.get_player().is_none() {
                tracked.send_changes_with_lod(world, mob_lod);
            } else if tracked.entity.get_entity().synched_data.is_dirty() {
                tracked.entity.get_entity().send_dirty_entity_data();
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        entity::ai::test_support::{java_sound_recipient, server},
        plugin::{BoxFuture, EventPriority, EventRwHandler, server::packet::PacketSentEvent},
        server::Server,
    };
    use pumpkin_data::{
        data_component_impl::EquipmentSlot, dimension::Dimension, item::Item, item_stack::ItemStack,
    };
    use pumpkin_protocol::ServerPacket;
    use pumpkin_protocol::java::{
        client::play::{CBundleDelimiter, CEntityStatus, CKeepAlive, CSpawnEntity},
        packet_decoder::TCPNetworkDecoder,
    };
    use std::time::Duration;
    use tokio::io::BufReader;

    // The writer emits event extras before processing a replacement pairing.
    // The handler may enqueue that pairing behind the first marker.
    async fn drain_pairing(viewer: &Player) -> Result<(), Box<dyn std::error::Error>> {
        let client = viewer.client.java().ok_or("Expected a Java client")?;
        for _ in 0..2 {
            let marker = client.serialize_packet(&CKeepAlive::new(71))?;
            assert!(
                tokio::time::timeout(Duration::from_secs(5), client.wait_for_packet(marker))
                    .await?
            );
        }
        Ok(())
    }

    #[test]
    fn lod_tier_due_staggers_across_players_without_parity_deadlock() {
        // With base_interval=2 and half=4 (stride=2), both even and odd entity IDs fire every 4 ticks.
        for entity_id in [0, 1, 2, 3, -1] {
            let half_hits = (0..8)
                .map(|step| step * 2)
                .filter(|&age| lod_tier_due(age, entity_id, 2, 4))
                .count();
            assert_eq!(half_hits, 4, "entity_id={entity_id}");

            let quarter_hits = (0..8)
                .map(|step| step * 2)
                .filter(|&age| lod_tier_due(age, entity_id, 2, 8))
                .count();
            assert_eq!(quarter_hits, 2, "entity_id={entity_id}");
        }
        // Degenerate zero or smaller tier intervals clamp to base_interval without panicking.
        assert!(lod_tier_due(0, 1, 2, 0));
        assert!(lod_tier_due(2, 1, 2, 1));
        assert!(lod_tier_due(-5, 0, 2, 4));
    }

    #[test]
    fn stale_tracking_drops_only_the_departing_actors_movement()
    -> Result<(), Box<dyn std::error::Error>> {
        let movement = |id| {
            JavaClient::encode_packet(&CUpdateEntityPos::new(
                VarInt(id),
                Vector3::new(1, 0, 0),
                false,
            ))
        };
        let other = movement(301)?;
        assert!(TrackedEntity::filter_java_pairing_extra(300, movement(300)?).is_none());
        assert_eq!(
            TrackedEntity::filter_java_pairing_extra(300, other.clone()),
            Some(other)
        );
        Ok(())
    }

    #[test]
    fn dismount_changes_the_remaining_riders_role() {
        let role = |ids: &[i32]| TrackedEntity::rider_role(ids.iter().copied(), 2);
        assert_eq!(role(&[1, 2]), Some(2));
        assert_eq!(role(&[2]), Some(1));
        assert_eq!(role(&[1]), None);

        for (observed, expected) in [
            (None, &[2][..]),
            (Some((2, true)), &[2]),
            (Some((1, false)), &[2]),
            (Some((1, true)), &[2, 1]),
        ] {
            let mut attempts = Vec::new();
            TrackedEntity::send_rider_role(2, |sent| {
                attempts.push(sent);
                // Even if the role changes back, there is no third attempt.
                if sent == 2 { observed } else { Some((2, true)) }
            });
            assert_eq!(attempts, expected);
        }

        // SetActorLink header followed by signed VarLong IDs and the link type.
        let update = BedrockUpdate::Link {
            vehicle: 3,
            rider: 2,
            replacement_role: role(&[2]),
        };
        let id = pumpkin_protocol::bedrock::client::CSetActorLink::PACKET_ID as u8;
        assert!(update.overlaps(3, &[id, 6, 4, 2]));
        assert!(!update.overlaps(3, &[id, 6, 4, 1]));
        assert!(!update.overlaps(3, &[id, 6, 4, 0]));
        assert!(!update.overlaps(3, &[id, 6, 2, 1]));
    }

    #[tokio::test]
    async fn temporary_list_cleanup_filters_extras_when_tracking_or_ownership_expires()
    -> Result<(), Box<dyn std::error::Error>> {
        use crate::net::bedrock::{BedrockClient, TemporaryListEntries};
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (target, _peer) = java_sound_recipient(&server, &world, "ListedPlayer")?;
        target.tab_list_listed.store(false, Relaxed);
        let tracked = TrackedEntity::new(target.clone(), 64, 1, true);
        let (player, _viewer_peer) = java_sound_recipient(&server, &world, "ListViewer")?;
        let viewer = tracked.insert_viewer(&player).ok_or("Missing viewer")?;
        let uuid = target.gameprofile.id;
        let owner = Arc::new(());
        let token = Arc::downgrade(&owner);
        let entries = TemporaryListEntries::new([(uuid, owner)].into());
        let delta = |id| -> std::io::Result<Bytes> {
            let mut data = Vec::new();
            BedrockClient::write_raw_packet(
                &CMoveActorDelta::new(
                    VarULong(id),
                    MOVE_ACTOR_DELTA_FLAG_HAS_X,
                    1.,
                    0.,
                    0.,
                    0,
                    0,
                    0,
                ),
                &mut data,
            )?;
            Ok(data.into())
        };
        let actor = delta(tracked.entity_id as u64)?;
        let marker = delta(player.get_entity().entity_id as u64)?;
        let cleanup = |current, extras: &mut Vec<Bytes>| {
            tracked
                .validate_list_cleanup(&viewer, &target, &token, &entries, current, extras)
                .0
        };
        let mut translated = vec![actor, marker.clone()];
        assert!(cleanup(false, &mut translated));
        assert_eq!(translated.len(), 2);
        tracked.forget_player(&player);
        let mut hand = Vec::new();
        BedrockClient::write_raw_packet(
            &target
                .living_entity
                .bedrock_hand_packet(ItemStack::EMPTY, 0),
            &mut hand,
        )?;
        let mut extras = translated.clone();
        extras.push(hand.into());
        assert!(cleanup(true, &mut extras));
        assert_eq!(extras.as_slice(), std::slice::from_ref(&marker));
        assert!(cleanup(false, &mut translated));
        assert!(translated.is_empty());
        entries
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(uuid, Arc::new(()));
        let encode = |list: &CPlayerList| -> std::io::Result<Bytes> {
            let mut raw = Vec::new();
            BedrockClient::write_raw_packet(list, &mut raw)?;
            Ok(raw.into())
        };
        let mut batch = player.bedrock_player_list();
        batch.entries.extend(target.bedrock_player_list().entries);
        let add = encode(&batch)?;
        assert!(TrackedEntity::player_list_entry(
            &add,
            uuid,
            CPlayerList::ACTION_ADD
        ));
        assert_eq!(
            TrackedEntity::without_list_entry(add, uuid, CPlayerList::ACTION_ADD),
            Some(encode(&player.bedrock_player_list())?)
        );
        batch.action = CPlayerList::ACTION_REMOVE;
        extras.push(encode(&batch)?);
        assert!(!cleanup(true, &mut extras));
        batch.entries.pop();
        assert_eq!(extras, [marker, encode(&batch)?]);
        assert!(!cleanup(false, &mut extras));
        assert!(extras.is_empty());
        server.shutdown().await;
        Ok(())
    }

    struct RepairViewer {
        tracked: Arc<TrackedEntity>,
        viewer: Uuid,
        with_extras: Uuid,
        replacing_motion: Uuid,
        repair_on: i32,
        saw_power: AtomicBool,
        repaired: AtomicBool,
        replaced_motion: AtomicBool,
    }

    impl EventRwHandler<PacketSentEvent> for RepairViewer {
        fn handle<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                let version = CURRENT_MC_VERSION;
                if event.payload.as_ref().get_var_int().ok() != Some(VarInt(self.tracked.entity_id))
                {
                    return;
                }
                if event.packet_id == CEntityVelocity::to_id(version)
                    && event.player.gameprofile.id == self.replacing_motion
                    && !self.replaced_motion.swap(true, Relaxed)
                {
                    event.cancelled = true;
                    event
                        .extra_packets
                        .push((event.packet_id, event.payload.clone()));
                    return;
                }
                if event.player.gameprofile.id == self.with_extras
                    && [
                        CEntityVelocity::to_id(version),
                        CProjectilePower::to_id(version),
                    ]
                    .contains(&event.packet_id)
                {
                    event.extra_packets.push((
                        CKeepAlive::to_id(version),
                        Bytes::copy_from_slice(&72i64.to_be_bytes()),
                    ));
                }
                if event.player.gameprofile.id != self.viewer {
                    return;
                }
                if event.packet_id == CProjectilePower::to_id(version) {
                    self.saw_power.store(true, Relaxed);
                }
                if event.packet_id != self.repair_on || self.repaired.swap(true, Relaxed) {
                    return;
                }
                self.tracked.forget_player(&event.player);
                self.tracked.add_pairing(&event.player);
                event.extra_packets.extend([
                    (event.packet_id, event.payload.clone()),
                    (
                        CKeepAlive::to_id(version),
                        Bytes::copy_from_slice(&72i64.to_be_bytes()),
                    ),
                ]);
            })
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum ChargePacket {
        Spawn(i32),
        Motion,
        Power,
        Bundle,
        Unrelated,
    }

    async fn read_charge_packets(
        viewer: &Player,
        peer: tokio::io::DuplexStream,
        entity_id: i32,
    ) -> Result<Vec<ChargePacket>, Box<dyn std::error::Error>> {
        use ChargePacket::{Bundle, Motion, Power, Spawn, Unrelated};

        let client = viewer.client.java().ok_or("Expected a Java client")?;
        assert!(client.try_send_packet(&CKeepAlive::new(73)));
        let version = CURRENT_MC_VERSION;
        let mut decoder = TCPNetworkDecoder::new(BufReader::new(peer));
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut packets = Vec::new();
            loop {
                let packet = decoder.get_raw_packet().await?;
                let mut payload = packet.payload.as_ref();
                let id = packet.id;
                if id == CKeepAlive::to_id(version) {
                    let marker = payload.get_i64_be()?;
                    if marker == 71 {
                        continue;
                    }
                    if marker == 73 {
                        return Ok::<_, Box<dyn std::error::Error>>(packets);
                    }
                    assert_eq!(marker, 72);
                    packets.push(Unrelated);
                } else if id == CBundleDelimiter::to_id(version) {
                    assert!(payload.is_empty());
                    packets.push(Bundle);
                } else if id == CSpawnEntity::to_id(version) {
                    let spawn = CSpawnEntity::read_packet_data(payload, &version)?;
                    if spawn.entity_id.0 == entity_id {
                        packets.push(Spawn(spawn.data.0));
                    }
                } else if id == CEntityVelocity::to_id(version)
                    && payload.get_var_int()?.0 == entity_id
                {
                    packets.push(Motion);
                } else if id == CProjectilePower::to_id(version)
                    && payload.get_var_int()?.0 == entity_id
                {
                    assert_eq!(payload.get_f64_be()?.to_bits(), 0.1f64.to_bits());
                    assert!(payload.is_empty());
                    packets.push(Power);
                }
            }
        })
        .await?
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn deflected_breeze_charge_sends_current_owner_and_guarded_power()
    -> Result<(), Box<dyn std::error::Error>> {
        check_deflection(CProjectilePower::to_id(CURRENT_MC_VERSION)).await?;
        check_deflection(CEntityVelocity::to_id(CURRENT_MC_VERSION)).await
    }

    async fn check_deflection(repair_on: i32) -> Result<(), Box<dyn std::error::Error>> {
        use ChargePacket::{Bundle, Motion, Power, Spawn, Unrelated};

        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (attacker, attacker_peer) = java_sound_recipient(&server, &world, "Deflector")?;
        let (repaired, repaired_peer) = java_sound_recipient(&server, &world, "ReturningViewer")?;
        let pos = attacker.get_entity().pos.load();
        let shooter =
            crate::entity::r#type::from_type(&EntityType::BREEZE, pos, &world, Uuid::new_v4());
        let charge = crate::entity::r#type::from_type(
            &EntityType::BREEZE_WIND_CHARGE,
            pos,
            &world,
            Uuid::new_v4(),
        );
        let owner = charge
            .get_projectile_owner()
            .ok_or("Expected a projectile owner")?;
        owner.set_uuid(Some(shooter.get_entity().entity_uuid));
        assert!(world.add_entity_silent(shooter.clone()));
        assert!(world.add_entity_silent(charge.clone()));
        let entity = charge.get_entity();
        let tracked = world
            .entity_tracker
            .get_tracked_entity(entity.entity_id)
            .ok_or("Expected a tracker for the Breeze charge")?;
        tracked.add_pairing(&attacker);
        tracked.add_pairing(&repaired);

        assert_eq!(
            charge.projectile_acceleration_power().map(f64::to_bits),
            Some(0.0f64.to_bits())
        );
        attacker.attack(&charge);
        assert_eq!(owner.uuid(), Some(attacker.gameprofile.id));

        let (late, late_peer) = java_sound_recipient(&server, &world, "LateViewer")?;
        tracked.add_pairing(&late);
        let observer = Arc::new(RepairViewer {
            tracked: tracked.clone(),
            viewer: repaired.gameprofile.id,
            with_extras: attacker.gameprofile.id,
            replacing_motion: late.gameprofile.id,
            repair_on,
            saw_power: AtomicBool::new(false),
            repaired: AtomicBool::new(false),
            replaced_motion: AtomicBool::new(false),
        });
        server
            .plugin_manager
            .register_blocking(observer.clone(), EventPriority::Normal, None);
        tracked.send_changes(&world);
        drain_pairing(&repaired).await?;
        drain_pairing(&late).await?;
        assert!(observer.repaired.load(Relaxed));
        assert_eq!(
            observer.saw_power.load(Relaxed),
            repair_on == CProjectilePower::to_id(CURRENT_MC_VERSION)
        );
        assert!(observer.replaced_motion.load(Relaxed));
        assert!(tracked.is_seen_by(&repaired.gameprofile.id));

        // Drive the next motion synchronization without attacking again.
        entity.velocity.store(entity.velocity.load() * 1.1);
        entity.velocity_dirty.store(true, Relaxed);
        tracked.send_changes(&world);

        let initial_owner = shooter.get_entity().entity_id;
        let new_owner = attacker.get_entity().entity_id;
        let update = [Bundle, Motion, Power, Bundle];
        let extras = [Bundle, Motion, Unrelated, Power, Bundle, Unrelated];
        for (viewer, peer, mut expected, updates) in [
            (
                attacker,
                attacker_peer,
                vec![Spawn(initial_owner)],
                extras.repeat(2),
            ),
            (
                repaired,
                repaired_peer,
                vec![Spawn(initial_owner), Unrelated, Spawn(new_owner), Motion],
                update.to_vec(),
            ),
            (
                late,
                late_peer,
                vec![Spawn(new_owner), Motion, Motion, Power],
                update.to_vec(),
            ),
        ] {
            let packets = read_charge_packets(&viewer, peer, entity.entity_id).await?;
            expected.extend(updates);
            assert_eq!(packets, expected);
        }
        server.shutdown().await;
        Ok(())
    }

    struct ChangePairingDuringSpawnAndRemoval {
        tracked: Arc<TrackedEntity>,
        skipped_spawn: AtomicBool,
        repaired_equipment: AtomicBool,
        repaired_removal: AtomicBool,
        cancel_removal: AtomicBool,
        stall_removal: AtomicBool,
        entered: tokio::sync::Notify,
        resume: tokio::sync::Notify,
    }

    impl ChangePairingDuringSpawnAndRemoval {
        fn register(server: &Server, tracked: Arc<TrackedEntity>) -> Arc<Self> {
            let observer = Arc::new(Self {
                tracked,
                skipped_spawn: AtomicBool::new(false),
                repaired_equipment: AtomicBool::new(false),
                repaired_removal: AtomicBool::new(false),
                cancel_removal: AtomicBool::new(false),
                stall_removal: AtomicBool::new(false),
                entered: tokio::sync::Notify::new(),
                resume: tokio::sync::Notify::new(),
            });
            server
                .plugin_manager
                .register_blocking(observer.clone(), EventPriority::Normal, None);
            observer
        }
    }

    impl EventRwHandler<PacketSentEvent> for ChangePairingDuringSpawnAndRemoval {
        fn handle<'a>(
            &'a self,
            _: &'a Arc<Server>,
            event: &'a mut PacketSentEvent,
        ) -> BoxFuture<'a, ()> {
            Box::pin(async move {
                let version = CURRENT_MC_VERSION;
                let mut payload = event.payload.as_ref();
                let actor = Some(VarInt(self.tracked.entity_id));
                if event.packet_id == CKeepAlive::to_id(version)
                    && event.payload.as_ref() == 74i64.to_be_bytes()
                {
                    self.entered.notify_one();
                    self.resume.notified().await;
                    event.cancelled = true;
                    return;
                }
                if event.packet_id == CSpawnEntity::to_id(version)
                    && payload.get_var_int().ok() == actor
                    && !self.skipped_spawn.swap(true, Relaxed)
                {
                    self.tracked.forget_player(&event.player);
                } else if event.packet_id == CSetEquipment::to_id(version)
                    && payload.get_var_int().ok() == actor
                    && !self.repaired_equipment.swap(true, Relaxed)
                {
                    self.tracked.forget_player(&event.player);
                    self.tracked.add_pairing(&event.player);
                } else if event.packet_id == CRemoveEntities::to_id(version)
                    && payload.get_var_int().ok() == Some(VarInt(1))
                    && payload.get_var_int().ok() == actor
                {
                    if self.stall_removal.swap(false, Relaxed) {
                        self.entered.notify_one();
                        self.resume.notified().await;
                        return;
                    }
                    if self.cancel_removal.swap(false, Relaxed) {
                        event.cancelled = true;
                    } else if !self.repaired_removal.swap(true, Relaxed) {
                        self.tracked.add_pairing(&event.player);
                    } else {
                        return;
                    }
                } else {
                    return;
                }
                if event.packet_id != CRemoveEntities::to_id(version) {
                    event
                        .extra_packets
                        .push((event.packet_id, event.payload.clone()));
                }
                event.extra_packets.push((
                    CKeepAlive::to_id(version),
                    Bytes::copy_from_slice(&72i64.to_be_bytes()),
                ));
            })
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_spawn_filters_extras_and_queued_removal_precedes_repair()
    -> Result<(), Box<dyn std::error::Error>> {
        let folder = tempfile::tempdir()?;
        let server = server(&folder).await?;
        let world = server.get_world_from_dimension(&Dimension::OVERWORLD);
        let (viewer, peer) = java_sound_recipient(&server, &world, "PairingViewer")?;
        let client = viewer.client.java().ok_or("Expected a Java client")?;
        let mob = crate::entity::r#type::from_type(
            &EntityType::ZOMBIE,
            viewer.get_entity().pos.load(),
            &world,
            Uuid::new_v4(),
        );
        let slot = EquipmentSlot::MAIN_HAND;
        mob.get_living_entity()
            .ok_or("Expected a living entity")?
            .entity_equipment
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .equipment
            .insert(slot, ItemStack::new(1, &Item::IRON_SWORD));
        let entity = mob.get_entity();
        assert!(world.add_entity_silent(mob.clone()));
        let tracked = world
            .entity_tracker
            .get_tracked_entity(entity.entity_id)
            .ok_or("Expected a tracker for the mob")?;
        let viewer_id = viewer.gameprofile.id;
        assert!(!tracked.is_seen_by(&viewer_id));

        let observer = ChangePairingDuringSpawnAndRemoval::register(&server, tracked.clone());

        tracked.add_pairing(&viewer);
        drain_pairing(&viewer).await?;
        assert!(observer.skipped_spawn.load(Relaxed));
        assert!(!tracked.is_seen_by(&viewer_id));
        tracked.add_pairing(&viewer);
        drain_pairing(&viewer).await?;
        assert!(observer.repaired_equipment.load(Relaxed));
        assert!(tracked.is_seen_by(&viewer_id));
        tracked.remove_player(&viewer);
        drain_pairing(&viewer).await?;
        assert!(observer.repaired_removal.load(Relaxed));
        assert!(tracked.is_seen_by(&viewer_id));
        // Re-pair before the writer starts the removal, first on the same tracker,
        // then on a replacement tracker as in same-dimension respawn.
        for respawn in [false, true] {
            assert!(client.try_send_packet(&CKeepAlive::new(74)));
            tokio::time::timeout(Duration::from_secs(5), observer.entered.notified()).await?;
            if respawn {
                world.entity_tracker.respawn_entity(&mob, &world);
            } else {
                tracked.remove_player(&viewer);
            }
            let current = world
                .entity_tracker
                .get_tracked_entity(entity.entity_id)
                .ok_or("Expected the current tracker")?;
            assert_eq!(Arc::ptr_eq(&tracked, &current), !respawn);
            current.add_pairing(&viewer);
            assert!(current.is_seen_by(&viewer_id));
            observer.resume.notify_one();
            drain_pairing(&viewer).await?;
        }
        let replacement = world
            .entity_tracker
            .get_tracked_entity(entity.entity_id)
            .ok_or("Expected a replacement tracker")?;
        observer.stall_removal.store(true, Relaxed);
        replacement.remove_player(&viewer);
        tokio::time::timeout(Duration::from_secs(5), observer.entered.notified()).await?;
        world.entity_tracker.respawn_entity(&mob, &world);
        let fresh = world
            .entity_tracker
            .get_tracked_entity(entity.entity_id)
            .ok_or("Expected a fresh tracker during the removal event")?;
        fresh.add_pairing(&viewer);
        assert!(fresh.is_seen_by(&viewer_id));
        observer.resume.notify_one();
        drain_pairing(&viewer).await?;
        observer.cancel_removal.store(true, Relaxed);
        fresh.remove_player(&viewer);
        // The entity can disappear before the writer reaches its spawn and final event.
        assert!(client.try_send_packet(&CKeepAlive::new(74)));
        tokio::time::timeout(Duration::from_secs(5), observer.entered.notified()).await?;
        fresh.add_pairing(&viewer);
        fresh.send_to_tracking_players(
            &CEntityStatus::new(
                entity.entity_id,
                pumpkin_data::entity::EntityStatus::Death as i8,
            ),
            &world,
        );
        entity.remove();
        observer.resume.notify_one();
        assert!(client.try_send_packet(&CKeepAlive::new(73)));

        assert_pairing_packets(peer, entity.entity_id).await?;
        server.shutdown().await;
        Ok(())
    }

    async fn assert_pairing_packets(
        peer: tokio::io::DuplexStream,
        entity_id: i32,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let version = CURRENT_MC_VERSION;
        let spawn = CSpawnEntity::to_id(version);
        let equipment = CSetEquipment::to_id(version);
        let removal = CRemoveEntities::to_id(version);
        let status = CEntityStatus::to_id(version);
        let keep_alive = CKeepAlive::to_id(version);
        let mut decoder = TCPNetworkDecoder::new(BufReader::new(peer));
        let packets = tokio::time::timeout(Duration::from_secs(5), async {
            let mut observed = Vec::new();
            loop {
                let packet = decoder.get_raw_packet().await?;
                let mut payload = packet.payload.as_ref();
                if packet.id == keep_alive {
                    let marker = payload.get_i64_be()?;
                    if marker == 71 {
                        continue;
                    }
                    if marker == 73 {
                        return Ok::<_, Box<dyn std::error::Error>>(observed);
                    }
                    assert_eq!(marker, 72);
                } else if packet.id == spawn {
                    assert_eq!(payload.get_var_int()?.0, entity_id);
                } else if packet.id == equipment {
                    let update = CSetEquipment::read(&mut payload, &version)?;
                    assert_eq!(update.entity_id.0, entity_id);
                    assert!(update.equipment.iter().any(|(id, stack)| {
                        *id == EquipmentSlot::MAIN_HAND.discriminant()
                            && stack.0.item.id == Item::IRON_SWORD.id
                    }));
                } else if packet.id == status {
                    assert_eq!(payload.get_i32_be()?, entity_id);
                } else if packet.id == removal {
                    assert_eq!(payload.get_var_int()?.0, 1);
                    assert_eq!(payload.get_var_int()?.0, entity_id);
                } else {
                    continue;
                }
                observed.push(packet.id);
            }
        })
        .await??;
        assert_eq!(
            packets,
            [
                keep_alive, spawn, keep_alive, spawn, equipment, removal, keep_alive, spawn,
                equipment, removal, spawn, equipment, removal, spawn, equipment, removal, spawn,
                equipment, keep_alive, spawn, equipment, status, removal
            ]
        );
        Ok(())
    }

    #[test]
    fn tier_delta_quantization_is_drift_free_across_multi_tick_tiers() {
        let start = Vector3::new(100.1, 64.25, -50.3);
        let q_start = (encode_pos(start.x), encode_pos(start.y), encode_pos(start.z));
        let mut half_anchor = Some(TierAnchor::from_quantized(q_start, 0, 0, 0));
        let mut quarter_anchor = Some(TierAnchor::from_quantized(q_start, 0, 0, 0));

        let mut half_accum = q_start;
        let mut quarter_accum = q_start;

        let mut pos = start;
        for step in 1..=20 {
            pos.x += 0.13;
            pos.y += 0.017;
            pos.z -= 0.09;
            let q_now = (encode_pos(pos.x), encode_pos(pos.y), encode_pos(pos.z));
            let yaw = (step * 5) as u8;
            let head = (step * 9) as u8;

            if step % 2 == 0 {
                match compute_tier_delta(half_anchor, q_now, yaw, 0, head, true, 0) {
                    TierDeltaChoice::Delta {
                        delta: Some(d),
                        body_rot_changed,
                        head_changed,
                    } => {
                        assert!(body_rot_changed);
                        assert!(head_changed);
                        half_accum.0 += i64::from(d.x);
                        half_accum.1 += i64::from(d.y);
                        half_accum.2 += i64::from(d.z);
                        half_anchor = Some(TierAnchor::from_quantized(q_now, yaw, 0, head));
                    }
                    other => panic!("expected half-tier relative delta, got {other:?}"),
                }
            }

            if step % 4 == 0 {
                match compute_tier_delta(quarter_anchor, q_now, yaw, 0, head, false, 0) {
                    TierDeltaChoice::Delta {
                        delta: Some(d),
                        body_rot_changed,
                        head_changed,
                    } => {
                        assert!(body_rot_changed);
                        assert!(!head_changed);
                        quarter_accum.0 += i64::from(d.x);
                        quarter_accum.1 += i64::from(d.y);
                        quarter_accum.2 += i64::from(d.z);
                        quarter_anchor = Some(TierAnchor::from_quantized(q_now, yaw, 0, head));
                    }
                    other => panic!("expected quarter-tier relative delta, got {other:?}"),
                }
            }
        }

        let q_final = (encode_pos(pos.x), encode_pos(pos.y), encode_pos(pos.z));
        assert_eq!(half_accum, q_final);
        assert_eq!(quarter_accum, q_final);

        // Large jump (> 8 blocks) must fall back to Absolute sync.
        let jumped = (
            encode_pos(pos.x + 9.0),
            encode_pos(pos.y),
            encode_pos(pos.z),
        );
        assert_eq!(
            compute_tier_delta(half_anchor, jumped, 0, 0, 0, true, 0),
            TierDeltaChoice::Absolute
        );
    }
}
