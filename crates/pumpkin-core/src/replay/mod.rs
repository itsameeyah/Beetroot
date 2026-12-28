//! Native Flashback-compatible omniscient whole-world server-side replay recorder.
//!
//! Records every loaded chunk and all active players & entities at full 20 Hz quality
//! off the main tick thread (`Beetroot-Replay-IO`), creating per-dimension `.zip` files
//! lazily only when a dimension actually has players (with tick-aligned padding so all
//! dimensions share tick 0).

pub mod format;
pub mod snapshot;
pub mod verifier;
pub mod worker;

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use crossbeam::channel::{Sender, TrySendError, bounded};
use dashmap::DashMap;
use pumpkin_config::flashback::FlashbackConfig;
use pumpkin_protocol::ClientPacket;
use pumpkin_protocol::codec::var_int::VarInt;
use pumpkin_protocol::java::client::play::CRemoveEntities;
use pumpkin_util::math::vector2::Vector2;
use rustc_hash::{FxBuildHasher, FxHashMap, FxHashSet};
use tracing::{info, warn};

use crate::net::java::JavaClient;
use crate::replay::format::{EntityMoveRecord, MarkerPosition, VoiceSoundKind};
use crate::replay::snapshot::{
    LastEntityTransform, build_minimal_padding_snapshot, capture_full_world_snapshot,
    encode_entity_spawn_bundle, encode_single_player_list_add, vec3_to_marker_pos,
};
use crate::replay::worker::{ReplayEvent, StopSummary, WorkerTelemetry, spawn_worker};
use crate::server::Server;
use crate::world::World;

/// Global lock-free fast-path flag indicating whether any server instance has an active recording.
/// Allows broadcast & chunk hot paths to short-circuit in ~1 ns without touching `Weak::upgrade`.
static ANY_RECORDING: AtomicBool = AtomicBool::new(false);

/// Ultra-fast global check for broadcast/entity/chunk hot paths.
#[inline]
#[must_use]
pub fn is_any_recording() -> bool {
    ANY_RECORDING.load(Ordering::Relaxed)
}

/// Live status snapshot returned by [`ReplayManager::status`].
#[derive(Debug, Clone)]
pub struct ReplayStatusSnapshot {
    /// Current recording session name.
    pub session_name: String,
    /// Whether recording is currently paused.
    pub paused: bool,
    /// Total ticks elapsed in this session.
    pub session_ticks: u64,
    /// Total raw bytes written across all active dimensions.
    pub raw_bytes_written: u64,
    /// Total unique cached chunks written.
    pub cached_chunks: usize,
    /// Total events dropped due to queue pressure.
    pub dropped_events: u64,
    /// Pending events currently queued for the background writer thread.
    pub queued_events: usize,
    /// Active per-dimension stats: `(dimension_id, ticks, cached_chunks, raw_bytes)`.
    pub dimensions: Vec<(String, u64, usize, u64)>,
}

/// Per-dimension tick-thread tracking state (owned exclusively by the session while active).
struct DimensionTickState {
    /// Last recorded transform per entity ID (used to emit delta-only 20 Hz `ActionMoveEntities`
    /// and detect entity spawns/removals automatically every tick).
    entities: FxHashMap<i32, LastEntityTransform>,
    /// Tracks whether each chunk `(x, z)` has been sent in the current segment, and whether
    /// skylight/blocklight was already populated when it was sent.
    chunks: FxHashMap<Vector2<i32>, bool>,
    /// Ticks elapsed since this dimension's last 5-minute snapshot rollover.
    ticks_in_chunk: u64,
    /// Reusable scratch set for entity presence diffing (avoids per-tick allocation).
    seen_ids: FxHashSet<i32>,
}

struct ActiveSession {
    name: String,
    config: Arc<FlashbackConfig>,
    sender: Sender<ReplayEvent>,
    telemetry: Arc<WorkerTelemetry>,
    session_tick: AtomicU64,
    paused: AtomicBool,
    /// Flag set on `/replay resume` so the next tick triggers a rollover with `forcePlaySnapshot=true`.
    pending_resume_rollover: AtomicBool,
    /// Active dimensions (lazily inserted the first tick a player exists in that dimension).
    dimensions: DashMap<String, Mutex<DimensionTickState>, FxBuildHasher>,
    /// Handle to the background `Beetroot-Replay-IO` thread.
    worker_handle: Mutex<Option<JoinHandle<StopSummary>>>,
}

/// Global Flashback replay manager owned by [`Server`].
pub struct ReplayManager {
    /// Single relaxed atomic gate checked by broadcast/tick hot paths (~1 ns when idle).
    active: Arc<AtomicBool>,
    session: RwLock<Option<Arc<ActiveSession>>>,
}

impl Default for ReplayManager {
    fn default() -> Self {
        Self::new()
    }
}

impl ReplayManager {
    /// Creates an idle replay manager.
    #[must_use]
    pub fn new() -> Self {
        Self {
            active: Arc::new(AtomicBool::new(false)),
            session: RwLock::new(None),
        }
    }

    /// Ultra-fast lock-free check used on broadcast & chunk hot paths.
    #[inline]
    #[must_use]
    pub fn is_recording(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    /// Starts whole-world recording automatically if `flashback.yml` enables `auto-start`.
    pub fn auto_start_if_configured(&self, server: &Server) {
        let cfg = pumpkin_config::flashback::get();
        if cfg.enabled && cfg.auto_start {
            match self.start(server, None) {
                Ok(name) => info!("Flashback: auto-started recording '{name}'"),
                Err(err) => warn!("Flashback: auto-start failed: {err}"),
            }
        }
    }

    /// Starts a new whole-world recording session.
    ///
    /// Dimensions are activated lazily: any dimension that currently has players starts
    /// immediately; empty or disabled dimensions never create files until a player enters them.
    pub fn start(&self, server: &Server, name: Option<&str>) -> Result<String, String> {
        let cfg = pumpkin_config::flashback::get();
        if !cfg.enabled {
            return Err("Flashback replay recording is disabled in flashback.yml.".to_string());
        }

        // Clean up if an auto-stop (e.g. max-disk-gb) already ended the previous worker.
        self.reap_finished_session();

        let session_name = sanitize_session_name(name);
        let output_dir = PathBuf::from(&cfg.output_directory);
        let temp_root = output_dir.join(".tmp").join(&session_name);

        let (sender, receiver) = bounded(cfg.max_queue_events.max(1024));
        let telemetry = Arc::new(WorkerTelemetry::default());

        let mut guard = self
            .session
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_some() {
            return Err(
                "A Flashback recording is already active. Run /replay stop first.".to_string(),
            );
        }

        let worker_handle = spawn_worker(
            session_name.clone(),
            output_dir,
            temp_root,
            cfg.clone(),
            receiver,
            telemetry.clone(),
            self.active.clone(),
        )
        .map_err(|err| format!("Failed to spawn replay worker thread: {err}"))?;

        let session = Arc::new(ActiveSession {
            name: session_name.clone(),
            config: cfg,
            sender,
            telemetry,
            session_tick: AtomicU64::new(0),
            paused: AtomicBool::new(false),
            pending_resume_rollover: AtomicBool::new(false),
            dimensions: DashMap::with_hasher(FxBuildHasher),
            worker_handle: Mutex::new(Some(worker_handle)),
        });

        // Activate any dimension that ALREADY has players online right now.
        let worlds = server.worlds.load();
        for world in worlds.iter() {
            if !world.players.load().is_empty() {
                activate_dimension(&session, server, world, 0);
            }
        }

        *guard = Some(session);
        self.active.store(true, Ordering::Release);
        ANY_RECORDING.store(true, Ordering::Release);
        drop(guard);

        info!("Flashback: started whole-world recording '{session_name}'");
        Ok(session_name)
    }

    /// Stops the active recording and finalizes `.zip` file(s) asynchronously on the background thread.
    pub fn stop(&self) -> Result<String, String> {
        let session = {
            let mut guard = self
                .session
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.active.store(false, Ordering::Release);
            ANY_RECORDING.store(false, Ordering::Release);
            guard.take()
        };

        let Some(session) = session else {
            return Err("No active Flashback recording.".to_string());
        };

        let name = session.name.clone();
        // Send Stop without blocking the tick thread; finalize & zip runs on Beetroot-Replay-IO.
        let _ = session.sender.send(ReplayEvent::Stop { reply: None });
        // Detach the join handle onto a lightweight watcher or let it finish cleanly in background.
        let handle = session
            .worker_handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            let _ = std::thread::Builder::new()
                .name("Beetroot-Replay-Finalize".to_string())
                .spawn(move || {
                    let _ = handle.join();
                });
        }
        Ok(name)
    }

    /// Blocks until any active recording is cleanly flushed and zipped during server shutdown.
    pub fn shutdown(&self) {
        let session = {
            let mut guard = self
                .session
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            self.active.store(false, Ordering::Release);
            ANY_RECORDING.store(false, Ordering::Release);
            guard.take()
        };
        let Some(session) = session else {
            return;
        };

        info!(
            "Flashback: finalizing active recording '{}' before shutdown...",
            session.name
        );
        let _ = session.sender.send(ReplayEvent::Stop { reply: None });
        let handle = session
            .worker_handle
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        if let Some(handle) = handle {
            match handle.join() {
                Ok(summary) => {
                    info!(
                        "Flashback: finalized '{}' ({} dimension archive(s), {} error(s))",
                        summary.session_name,
                        summary.files.len(),
                        summary.errors.len()
                    );
                }
                Err(_) => {
                    warn!("Flashback: replay worker panicked during shutdown finalization");
                }
            }
        }
    }

    /// Pauses the active recording (ticks stop advancing until resumed).
    pub fn pause(&self) -> Result<(), String> {
        let session = self.current_session()?;
        if session.paused.swap(true, Ordering::AcqRel) {
            return Err("Recording is already paused.".to_string());
        }
        Ok(())
    }

    /// Resumes a paused recording (triggers a clean snapshot rollover with `forcePlaySnapshot`).
    pub fn resume(&self) -> Result<(), String> {
        let session = self.current_session()?;
        if !session.paused.swap(false, Ordering::AcqRel) {
            return Err("Recording is not paused.".to_string());
        }
        session
            .pending_resume_rollover
            .store(true, Ordering::Release);
        Ok(())
    }

    /// Places a Flashback timeline marker at the current session tick across active dimensions.
    pub fn add_marker(
        &self,
        description: String,
        position: Option<MarkerPosition>,
    ) -> Result<u64, String> {
        let session = self.current_session()?;
        let tick = session.session_tick.load(Ordering::Relaxed);
        try_send_event(
            &session,
            ReplayEvent::AddMarker {
                dimension_id: None,
                tick,
                colour: 0x0055_FF55,
                position,
                description,
            },
        );
        Ok(tick)
    }

    /// Returns a live status snapshot if a recording is active.
    #[must_use]
    pub fn status(&self) -> Option<ReplayStatusSnapshot> {
        self.reap_finished_session();
        let session = self.current_session().ok()?;
        let mut dimensions: Vec<_> = session
            .telemetry
            .per_dimension
            .iter()
            .map(|entry| {
                let (ticks, chunks, bytes) = *entry.value();
                (entry.key().clone(), ticks, chunks, bytes)
            })
            .collect();
        dimensions.sort_by(|a, b| a.0.cmp(&b.0));

        Some(ReplayStatusSnapshot {
            session_name: session.name.clone(),
            paused: session.paused.load(Ordering::Relaxed),
            session_ticks: session.session_tick.load(Ordering::Relaxed),
            raw_bytes_written: session.telemetry.raw_bytes_written.load(Ordering::Relaxed),
            cached_chunks: session.telemetry.cached_chunks.load(Ordering::Relaxed),
            dropped_events: session.telemetry.dropped_events.load(Ordering::Relaxed),
            queued_events: session.sender.len(),
            dimensions,
        })
    }

    /// Records an already-encoded clientbound play packet into `dimension_id`.
    #[inline]
    pub fn record_world_packet_bytes(&self, dimension_id: &str, data: Bytes) {
        if !self.is_recording() {
            return;
        }
        let Ok(session) = self.current_session() else {
            return;
        };
        if session.paused.load(Ordering::Relaxed) || !session.dimensions.contains_key(dimension_id)
        {
            return;
        }
        try_send_event(
            &session,
            ReplayEvent::WorldGamePacket {
                dimension_id: dimension_id.to_string(),
                data,
            },
        );
    }

    /// Encodes and records a clientbound play packet into `dimension_id` if recording is active.
    #[inline]
    pub fn record_world_packet<P: ClientPacket>(&self, dimension_id: &str, packet: &P) {
        if !self.is_recording() {
            return;
        }
        let Ok(session) = self.current_session() else {
            return;
        };
        if session.paused.load(Ordering::Relaxed) || !session.dimensions.contains_key(dimension_id)
        {
            return;
        }
        if let Ok(data) = JavaClient::encode_packet(packet) {
            try_send_event(
                &session,
                ReplayEvent::WorldGamePacket {
                    dimension_id: dimension_id.to_string(),
                    data,
                },
            );
        }
    }

    /// Encodes and records a clientbound play packet into all active dimensions.
    #[inline]
    pub fn record_global_packet<P: ClientPacket>(&self, packet: &P) {
        if !self.is_recording() {
            return;
        }
        let Ok(session) = self.current_session() else {
            return;
        };
        if session.paused.load(Ordering::Relaxed) || session.dimensions.is_empty() {
            return;
        }
        if let Ok(data) = JavaClient::encode_packet(packet) {
            try_send_event(&session, ReplayEvent::GlobalGamePacket { data });
        }
    }

    /// Queues a raw Opus voice frame from built-in Simple Voice Chat for off-thread decoding.
    #[inline]
    pub fn record_voice_frame(
        &self,
        dimension_id: &str,
        sender_uuid: uuid::Uuid,
        opus_data: &[u8],
        kind: VoiceSoundKind,
    ) {
        if !self.is_recording() {
            return;
        }
        let Ok(session) = self.current_session() else {
            return;
        };
        if !session.config.record_voice_chat
            || session.paused.load(Ordering::Relaxed)
            || !session.dimensions.contains_key(dimension_id)
        {
            return;
        }
        try_send_event(
            &session,
            ReplayEvent::VoiceFrame {
                dimension_id: dimension_id.to_string(),
                sender_uuid,
                opus_data: opus_data.to_vec(),
                kind,
            },
        );
    }

    /// Records a pre-encoded `CChunkData` payload when Beetroot encodes a chunk for clients.
    #[inline]
    pub fn record_encoded_chunk(
        &self,
        dimension_id: &str,
        pos: Vector2<i32>,
        light_populated: bool,
        data: Bytes,
    ) {
        if !self.is_recording() {
            return;
        }
        let Ok(session) = self.current_session() else {
            return;
        };
        if session.paused.load(Ordering::Relaxed) {
            return;
        }
        if let Some(dim_entry) = session.dimensions.get(dimension_id) {
            let mut state = dim_entry
                .value()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(&prev_lit) = state.chunks.get(&pos)
                && (prev_lit || !light_populated)
            {
                return;
            }
            state.chunks.insert(pos, light_populated);
            drop(state);
            try_send_event(
                &session,
                ReplayEvent::EncodedChunkPacket {
                    dimension_id: dimension_id.to_string(),
                    pos,
                    light_populated,
                    data,
                },
            );
        }
    }

    /// Called once at the end of every `Server::tick`.
    ///
    /// Lazily activates any dimension that newly gained a player, diffs entities for
    /// spawns/removals, gathers full 20 Hz movement records, handles 5-minute snapshot
    /// rollovers, and sweeps any loaded chunks that weren't yet cached.
    #[allow(clippy::too_many_lines)]
    pub fn on_tick_end(&self, server: &Server) {
        if !self.is_recording() {
            return;
        }
        let Ok(session) = self.current_session() else {
            return;
        };
        if session.telemetry.disk_cap_hit.load(Ordering::Acquire) {
            self.reap_finished_session();
            return;
        }
        if session.paused.load(Ordering::Relaxed) {
            return;
        }

        let current_tick = session.session_tick.load(Ordering::Relaxed);
        let worlds = server.worlds.load();

        // 1. Lazy dimension activation: spin up any dimension that now has >= 1 player!
        for world in worlds.iter() {
            let dim_id = world.dimension.minecraft_name;
            if !session.dimensions.contains_key(dim_id) && !world.players.load().is_empty() {
                activate_dimension(&session, server, world, current_tick);
            }
        }

        // Wait to advance the session clock until at least one dimension has activated.
        if session.dimensions.is_empty() {
            return;
        }

        let resume_rollover = session
            .pending_resume_rollover
            .swap(false, Ordering::AcqRel);
        let max_ticks_per_chunk = u64::from(session.config.chunk_length_seconds.max(10)) * 20;
        let record_mobs = session.config.record_mobs;

        let mut spawns_all: Vec<(String, Vec<Bytes>)> = Vec::new();
        let mut removals_all: Vec<(String, Bytes)> = Vec::new();
        let mut moves_all: Vec<(String, Vec<EntityMoveRecord>)> = Vec::new();

        for world in worlds.iter() {
            let dim_id = world.dimension.minecraft_name;
            let Some(dim_entry) = session.dimensions.get(dim_id) else {
                continue;
            };
            let mut state = dim_entry
                .value()
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            // 2. Check for 5-minute snapshot rollover or resume rollover
            if (resume_rollover || state.ticks_in_chunk >= max_ticks_per_chunk)
                && let Some(captured) = capture_full_world_snapshot(server, world, record_mobs)
            {
                state.entities = captured.entity_transforms;
                state.chunks = captured.chunk_revisions;
                state.ticks_in_chunk = 0;
                try_send_event(
                    &session,
                    ReplayEvent::RolloverDimension {
                        dimension_id: dim_id.to_string(),
                        snapshot: captured.payload,
                        force_play_snapshot: resume_rollover,
                    },
                );
            }

            // 3. Entity spawn/removal diff + full 20 Hz movement gather
            let world_players = world.players.load();
            let world_entities = world.entities.load();
            state.seen_ids.clear();

            let mut dim_spawns = Vec::new();
            let mut dim_moves = Vec::with_capacity(world_players.len());

            for player in world_players.iter() {
                let entity_id = player.entity_id();
                state.seen_ids.insert(entity_id);
                let now = LastEntityTransform::from_entity(player.as_ref());
                if let Some(prev) = state.entities.get_mut(&entity_id) {
                    if now.changed_since(prev) {
                        *prev = now;
                        dim_moves.push(now.to_move_record(entity_id));
                    }
                } else {
                    // New player appeared in this dimension: ensure tablist entry + spawn bundle!
                    if let Some(info_pkt) = encode_single_player_list_add(player) {
                        dim_spawns.push(info_pkt);
                    }
                    encode_entity_spawn_bundle(player.as_ref(), &mut dim_spawns);
                    state.entities.insert(entity_id, now);
                }
            }

            if record_mobs {
                for entity in world_entities.iter() {
                    let base = entity.get_entity();
                    if base.is_removed() || base.entity_type.client_tracking_range == 0 {
                        continue;
                    }
                    let entity_id = base.entity_id;
                    state.seen_ids.insert(entity_id);
                    let now = LastEntityTransform::from_entity(entity.as_ref());
                    if let Some(prev) = state.entities.get_mut(&entity_id) {
                        if now.changed_since(prev) {
                            *prev = now;
                            dim_moves.push(now.to_move_record(entity_id));
                        }
                    } else {
                        encode_entity_spawn_bundle(entity.as_ref(), &mut dim_spawns);
                        state.entities.insert(entity_id, now);
                    }
                }
            }

            // Emit CRemoveEntities for any entity/player that left this dimension.
            let mut removed_ids: Vec<VarInt> = Vec::new();
            let DimensionTickState {
                entities, seen_ids, ..
            } = &mut *state;
            entities.retain(|&id, _| {
                if seen_ids.contains(&id) {
                    true
                } else {
                    removed_ids.push(VarInt(id));
                    false
                }
            });

            if !removed_ids.is_empty()
                && let Ok(pkt) = JavaClient::encode_packet(&CRemoveEntities::new(&removed_ids))
            {
                removals_all.push((dim_id.to_string(), pkt));
            }
            if !dim_spawns.is_empty() {
                spawns_all.push((dim_id.to_string(), dim_spawns));
            }
            if !dim_moves.is_empty() {
                moves_all.push((dim_id.to_string(), dim_moves));
            }

            // 4. Periodic 1-second sweep for loaded chunks that haven't been recorded yet
            // (e.g. force-loaded chunks or newly generated chunks not yet sent via ChunkSender).
            if current_tick.is_multiple_of(20) {
                let biome_seed = pumpkin_world::biome::hash_seed(world.level.seed.0);
                let has_skylight = world.dimension.has_skylight;
                for entry in world.level.loaded_chunks.iter() {
                    let pos = *entry.key();
                    let sync_chunk = entry.value();
                    let lit = sync_chunk.light_populated.load(Ordering::Acquire);
                    if let Some(&prev_lit) = state.chunks.get(&pos)
                        && (prev_lit || !lit)
                    {
                        continue;
                    }
                    state.chunks.insert(pos, lit);
                    // Prefer already-encoded cache entry if fresh; otherwise encode off-thread!
                    if let Some(cached) = world.encoded_chunk_cache.get(&pos)
                        && cached
                            .chunk_ref
                            .upgrade()
                            .is_some_and(|h| Arc::ptr_eq(&h, sync_chunk))
                        && cached.content_revision
                            == sync_chunk.content_revision.load(Ordering::Acquire)
                        && cached.block_entity_revision
                            == sync_chunk
                                .block_entity_snapshot_revision
                                .load(Ordering::Acquire)
                        && cached.light_populated == lit
                    {
                        try_send_event(
                            &session,
                            ReplayEvent::EncodedChunkPacket {
                                dimension_id: dim_id.to_string(),
                                pos,
                                light_populated: lit,
                                data: cached.payload.clone(),
                            },
                        );
                    } else {
                        try_send_event(
                            &session,
                            ReplayEvent::EncodeAndRecordChunk {
                                dimension_id: dim_id.to_string(),
                                pos,
                                light_populated: lit,
                                chunk: sync_chunk.clone(),
                                loaded_chunks: world.level.loaded_chunks.clone(),
                                biome_zoom_seed: biome_seed,
                                has_skylight,
                            },
                        );
                    }
                }
            }

            state.ticks_in_chunk = state.ticks_in_chunk.saturating_add(1);
        }

        let next_tick = session.session_tick.fetch_add(1, Ordering::Relaxed) + 1;
        try_send_event(
            &session,
            ReplayEvent::TickEnd {
                session_tick: next_tick,
                spawns: spawns_all,
                removals: removals_all,
                moves: moves_all,
            },
        );
    }

    fn current_session(&self) -> Result<Arc<ActiveSession>, String> {
        let guard = self
            .session
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard
            .as_ref()
            .cloned()
            .ok_or_else(|| "No active Flashback recording.".to_string())
    }

    fn reap_finished_session(&self) {
        let should_clear = {
            let guard = self
                .session
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard
                .as_ref()
                .is_some_and(|s| s.telemetry.disk_cap_hit.load(Ordering::Acquire))
        };
        if should_clear {
            let mut guard = self
                .session
                .write()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(session) = guard.take() {
                self.active.store(false, Ordering::Release);
                ANY_RECORDING.store(false, Ordering::Release);
                let handle = session
                    .worker_handle
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .take();
                if let Some(handle) = handle {
                    let _ = std::thread::Builder::new()
                        .name("Beetroot-Replay-Reap".to_string())
                        .spawn(move || {
                            let _ = handle.join();
                        });
                }
            }
        }
    }
}

fn activate_dimension(session: &ActiveSession, server: &Server, world: &World, start_tick: u64) {
    let dim_id = world.dimension.minecraft_name.to_string();
    let Some(captured) = capture_full_world_snapshot(server, world, session.config.record_mobs)
    else {
        warn!("Flashback: failed to build initial snapshot for {dim_id}");
        return;
    };

    let padding_snapshot = if start_tick > 0 {
        build_minimal_padding_snapshot(server, world)
    } else {
        None
    };

    let entry_marker_pos = world.players.load().first().map(|p| MarkerPosition {
        position: vec3_to_marker_pos(p.position()),
        dimension: dim_id.clone(),
    });

    session.dimensions.insert(
        dim_id.clone(),
        Mutex::new(DimensionTickState {
            entities: captured.entity_transforms,
            chunks: captured.chunk_revisions,
            ticks_in_chunk: 0,
            seen_ids: FxHashSet::default(),
        }),
    );

    try_send_event(
        session,
        ReplayEvent::StartDimension {
            dimension_id: dim_id,
            world_name: server.basic_config.default_level_name.clone(),
            start_tick,
            padding_snapshot,
            snapshot: captured.payload,
            entry_marker_pos,
        },
    );
}

#[inline]
fn try_send_event(session: &ActiveSession, event: ReplayEvent) {
    match session.sender.try_send(event) {
        Err(TrySendError::Full(_)) => {
            session
                .telemetry
                .dropped_events
                .fetch_add(1, Ordering::Relaxed);
        }
        Ok(()) | Err(TrySendError::Disconnected(_)) => {}
    }
}

fn sanitize_session_name(raw: Option<&str>) -> String {
    if let Some(name) = raw {
        let cleaned: String = name
            .trim()
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || c == '_' || c == '-' {
                    c
                } else {
                    '_'
                }
            })
            .take(64)
            .collect();
        if !cleaned.is_empty() {
            return cleaned;
        }
    }
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    format!("beetroot_{secs}")
}

#[cfg(test)]
mod tests {
    use pumpkin_data::packet::CURRENT_MC_VERSION;
    use pumpkin_data::packet::clientbound::play as play_id;

    use crate::replay::format::{
        DimensionStreamWriter, EntityMoveRecord, FlashbackAction, LocalPlayerInit, MarkerPosition,
        SnapshotBuffer, VIRTUAL_CAMERA_NAME, VIRTUAL_CAMERA_UUID, encode_level_chunk_cached,
        encode_move_entities, write_var_int,
    };
    use crate::replay::verifier::verify_flashback_zip;

    fn fake_packet(packet_id: i32, body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        write_var_int(&mut out, packet_id);
        out.extend_from_slice(body);
        out
    }

    #[test]
    fn flashback_archive_roundtrip_with_padding_and_chunk_cache() {
        let dir = tempfile::tempdir().unwrap();
        let temp_dir = dir.path().join("tmp");
        let zip_path = dir.path().join("test_nether.zip");

        let mut writer = DimensionStreamWriter::new(
            temp_dir,
            "civ_event".to_string(),
            "world".to_string(),
            "minecraft:the_nether".to_string(),
            400,
        )
        .unwrap();

        let config_pkt = fake_packet(7, &[1, 2, 3]);
        let login_pkt = fake_packet(play_id::LOGIN.to_id(CURRENT_MC_VERSION), &[0xAA, 0xBB]);
        let chunk_pkt_a = fake_packet(
            play_id::LEVEL_CHUNK_WITH_LIGHT.to_id(CURRENT_MC_VERSION),
            &[0, 0, 0, 0, 1, 2, 3, 4],
        );
        let chunk_pkt_b = fake_packet(
            play_id::LEVEL_CHUNK_WITH_LIGHT.to_id(CURRENT_MC_VERSION),
            &[0, 0, 0, 1, 9, 8, 7, 6],
        );
        let camera = LocalPlayerInit {
            uuid: VIRTUAL_CAMERA_UUID,
            name: VIRTUAL_CAMERA_NAME.to_string(),
            x: 12.5,
            y: 70.0,
            z: -4.25,
            pitch: 10.0,
            yaw: 90.0,
            head_yaw: 90.0,
            vx: 0.0,
            vy: 0.0,
            vz: 0.0,
            game_mode: 3,
        };

        // 1. Write 400 ticks of tick-aligned padding (2 padding chunks of 200 ticks each)
        let mut pad_snap = SnapshotBuffer::default();
        pad_snap.push_config_packet(&config_pkt);
        pad_snap.push_game_packet(&login_pkt);
        pad_snap.push_create_local_player(&camera);
        writer
            .write_padding_chunks(&pad_snap.into_bytes(), 400, 200)
            .unwrap();

        // 2. Write real snapshot with deduplicated cached chunks
        let idx_a = writer.cache_level_chunk(&chunk_pkt_a).unwrap();
        let idx_a_dup = writer.cache_level_chunk(&chunk_pkt_a).unwrap();
        let idx_b = writer.cache_level_chunk(&chunk_pkt_b).unwrap();
        assert_eq!(idx_a, 0);
        assert_eq!(idx_a_dup, 0);
        assert_eq!(idx_b, 1);

        let mut real_snap = SnapshotBuffer::default();
        real_snap.push_config_packet(&config_pkt);
        real_snap.push_game_packet(&login_pkt);
        real_snap.push_create_local_player(&camera);
        real_snap.push_cached_chunk(idx_a);
        real_snap.push_cached_chunk(idx_b);
        writer.begin_chunk(&real_snap.into_bytes(), true).unwrap();

        writer.add_marker(
            400,
            0x00FF_AA00,
            Some(MarkerPosition {
                position: [12.5, 70.0, -4.25],
                dimension: "minecraft:the_nether".to_string(),
            }),
            Some("First player entered the_nether".to_string()),
        );

        // 3. Stream 5 live ticks with movement + cached chunk reference + real Opus->PCM voice frame
        let opus_mapping = kodecs_opus::Mapping::family0(1).unwrap();
        let mut opus_enc =
            kodecs_opus::Encoder::new(48_000, 1, kodecs_opus::Application::Voip).unwrap();
        let mut opus_dec = kodecs_opus::Decoder::new(48_000, &opus_mapping).unwrap();
        let mut sine_in = [0.0f32; 960];
        for (i, sample) in sine_in.iter_mut().enumerate() {
            *sample = ((i as f32) * 440.0 * std::f32::consts::TAU / 48_000.0).sin() * 0.25;
        }
        let mut opus_pkt = [0u8; 512];
        let opus_len = opus_enc.encode_float(&sine_in, &mut opus_pkt).unwrap();
        let mut pcm_out_f32 = [0.0f32; 960];
        let decoded_samples = opus_dec
            .decode_float(&opus_pkt[..opus_len], &mut pcm_out_f32)
            .unwrap();
        assert_eq!(decoded_samples, 960);
        let pcm_i16: Vec<i16> = pcm_out_f32[..decoded_samples]
            .iter()
            .map(|&s| (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16)
            .collect();

        for tick in 0..5 {
            let moves = encode_move_entities(
                "minecraft:the_nether",
                &[EntityMoveRecord {
                    entity_id: 42,
                    x: 12.5 + f64::from(tick),
                    y: 70.0,
                    z: -4.25,
                    yaw: 90.0,
                    pitch: 0.0,
                    head_yaw: 90.0,
                    on_ground: true,
                }],
            );
            writer
                .write_live_action(FlashbackAction::MoveEntities, &moves)
                .unwrap();
            if tick == 1 {
                let voice_payload = crate::replay::format::encode_voice_chat_sound(
                    VIRTUAL_CAMERA_UUID,
                    &pcm_i16,
                    crate::replay::format::VoiceSoundKind::Entity {
                        whispering: false,
                        distance: 48.0,
                    },
                );
                writer
                    .write_live_action(FlashbackAction::SimpleVoiceChatSound, &voice_payload)
                    .unwrap();
            }
            if tick == 2 {
                let chunk_ref = encode_level_chunk_cached(idx_b);
                writer
                    .write_live_action(FlashbackAction::LevelChunkCached, &chunk_ref)
                    .unwrap();
            }
            writer
                .write_live_action(FlashbackAction::NextTick, &[])
                .unwrap();
        }

        let zip_size = writer.finalize_to_zip(&zip_path, 1, 0).unwrap();
        assert!(zip_size > 0);

        // 4. Verify the generated ZIP archive with our structural validator
        let report = verify_flashback_zip(&zip_path);
        assert!(report.valid, "Verification errors: {:?}", report.errors);
        assert_eq!(report.total_ticks, 405);
        assert_eq!(report.chunk_files, 3);
        assert_eq!(report.cached_chunks, 2);
        assert_eq!(report.markers, 1);
        assert_eq!(report.voice_frames, 1);
    }
}
