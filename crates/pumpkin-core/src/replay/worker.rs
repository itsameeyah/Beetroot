//! Off-thread background I/O and compression worker (`Beetroot-Replay-IO`).
//!
//! Consumes events from a bounded lock-free `crossbeam` channel so disk I/O,
//! `xxhash64` chunk deduplication, off-thread `CChunkData` encoding, and ZIP
//! finalization NEVER stall the main simulation tick thread.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};

use bytes::Bytes;
use crossbeam::channel::Receiver;
use dashmap::DashMap;
use indexmap::IndexMap;
use pumpkin_config::flashback::FlashbackConfig;
use pumpkin_util::math::vector2::Vector2;
use pumpkin_world::biome::cached_chunk_resolver::CachedChunkBiomeResolver;
use pumpkin_world::level::SyncChunk;
use rustc_hash::{FxBuildHasher, FxHashMap};
use tracing::{error, info, warn};

use crate::net::java::JavaClient;
use crate::net::java::chunk_data::CChunkData;
use crate::replay::format::{
    DimensionStreamWriter, EntityMoveRecord, FlashbackAction, MarkerPosition, SnapshotBuffer,
    VoiceSoundKind, encode_level_chunk_cached, encode_move_entities, encode_voice_chat_sound,
    read_var_int, short_dimension_name, should_ignore_play_packet,
};
use crate::replay::snapshot::{SnapshotChunk, WorldSnapshotPayload};
use uuid::Uuid;

/// Summary returned for each saved `.zip` when a recording stops.
#[derive(Debug, Clone)]
pub struct SavedDimensionFile {
    /// Dimension identifier (e.g. `"minecraft:overworld"`).
    pub dimension_id: String,
    /// Path to the finalized `.zip` file.
    pub path: PathBuf,
    /// Final compressed `.zip` size in bytes.
    pub zip_size_bytes: u64,
    /// Total ticks recorded in this file.
    pub total_ticks: u64,
    /// Total unique cached chunks stored.
    pub cached_chunks: usize,
}

/// Summary returned when a recording session finishes finalizing.
#[derive(Debug, Clone)]
pub struct StopSummary {
    /// Session name.
    pub session_name: String,
    /// Saved `.zip` files (one per active dimension that had players).
    pub files: Vec<SavedDimensionFile>,
    /// Any I/O errors encountered during finalization.
    pub errors: Vec<String>,
}

/// Shared lock-free telemetry readable by `/replay status` without blocking the worker.
pub struct WorkerTelemetry {
    /// Total ticks recorded in the session.
    pub session_ticks: AtomicU64,
    /// Total raw bytes written across all active dimensions.
    pub raw_bytes_written: AtomicU64,
    /// Total unique cached chunks across all active dimensions.
    pub cached_chunks: AtomicUsize,
    /// Total events dropped due to bounded channel backpressure.
    pub dropped_events: AtomicU64,
    /// Set to `true` if `max_disk_gb` cap triggered an automatic stop.
    pub disk_cap_hit: AtomicBool,
    /// Per-dimension live stats `(dimension_id -> (ticks, cached_chunks, raw_bytes))`.
    pub per_dimension: DashMap<String, (u64, usize, u64), FxBuildHasher>,
}

impl Default for WorkerTelemetry {
    fn default() -> Self {
        Self {
            session_ticks: AtomicU64::new(0),
            raw_bytes_written: AtomicU64::new(0),
            cached_chunks: AtomicUsize::new(0),
            dropped_events: AtomicU64::new(0),
            disk_cap_hit: AtomicBool::new(false),
            per_dimension: DashMap::with_hasher(FxBuildHasher),
        }
    }
}

/// Event sent from tick/broadcast threads to the `Beetroot-Replay-IO` background thread.
pub enum ReplayEvent {
    /// Lazily activates a dimension recorder (with optional tick-aligned padding if `start_tick > 0`).
    StartDimension {
        /// Dimension identifier (e.g. `"minecraft:overworld"`).
        dimension_id: String,
        /// Server world name for `metadata.json`.
        world_name: String,
        /// Current session tick when this dimension first received a player.
        start_tick: u64,
        /// Minimal snapshot used for empty padding chunks `0..start_tick` (when `start_tick > 0`).
        padding_snapshot: Option<Vec<u8>>,
        /// Full live snapshot of this dimension at `start_tick`.
        snapshot: WorldSnapshotPayload,
        /// Optional marker position where the first player appeared.
        entry_marker_pos: Option<MarkerPosition>,
    },
    /// Rolls over a dimension to a fresh `cN.flashback` chunk with a new full snapshot.
    RolloverDimension {
        /// Dimension identifier.
        dimension_id: String,
        /// Full live snapshot for the new chunk.
        snapshot: WorldSnapshotPayload,
        /// Whether Flashback must force-replay this snapshot on crossing into it (e.g. after resume).
        force_play_snapshot: bool,
    },
    /// Records a play-phase packet into a single active dimension.
    WorldGamePacket {
        /// Target dimension identifier.
        dimension_id: String,
        /// Raw uncompressed packet bytes (`varint id + payload`).
        data: Bytes,
    },
    /// Records a play-phase packet into EVERY currently active dimension (chat, tablist, scoreboard).
    GlobalGamePacket {
        /// Raw uncompressed packet bytes (`varint id + payload`).
        data: Bytes,
    },
    /// Records a pre-encoded `CChunkData` packet into `level_chunk_caches/`.
    EncodedChunkPacket {
        /// Target dimension identifier.
        dimension_id: String,
        /// Chunk XZ position.
        pos: Vector2<i32>,
        /// Whether skylight/blocklight was populated.
        light_populated: bool,
        /// Raw uncompressed `CChunkData` bytes.
        data: Bytes,
    },
    /// Encodes a `SyncChunk` into `CChunkData` off the tick thread and records it.
    EncodeAndRecordChunk {
        /// Target dimension identifier.
        dimension_id: String,
        /// Chunk XZ position.
        pos: Vector2<i32>,
        /// Whether skylight/blocklight was populated.
        light_populated: bool,
        /// Chunk to encode.
        chunk: SyncChunk,
        /// Loaded chunk map for neighbor biome resolution.
        loaded_chunks: Arc<DashMap<Vector2<i32>, SyncChunk, FxBuildHasher>>,
        /// Biome zoom seed.
        biome_zoom_seed: i64,
        /// Dimension skylight flag.
        has_skylight: bool,
    },
    /// End-of-tick batch: spawns, removals, 20 Hz movement records, and `NextTick`.
    TickEnd {
        /// Session tick number (1-indexed after increment).
        session_tick: u64,
        /// Per-dimension spawn/info packets (emitted before movement).
        spawns: Vec<(String, Vec<Bytes>)>,
        /// Per-dimension `CRemoveEntities` packets.
        removals: Vec<(String, Bytes)>,
        /// Per-dimension exact 20 Hz entity movement records.
        moves: Vec<(String, Vec<EntityMoveRecord>)>,
    },
    /// Raw Opus voice frame captured from built-in Simple Voice Chat (decoded off-thread).
    VoiceFrame {
        /// Target dimension identifier.
        dimension_id: String,
        /// Speaker's player UUID.
        sender_uuid: Uuid,
        /// Raw Opus-encoded mono 48 kHz bytes (empty = end-of-speech decoder reset).
        opus_data: Vec<u8>,
        /// Static, locational, or entity-attached audio mode.
        kind: VoiceSoundKind,
    },
    /// Adds a Flashback timeline marker to one or all active dimensions.
    AddMarker {
        /// `None` = add to all active dimensions; `Some(dim)` = add to that dimension.
        dimension_id: Option<String>,
        /// Session tick for the marker.
        tick: u64,
        /// RGB integer colour.
        colour: i32,
        /// Optional marker world position.
        position: Option<MarkerPosition>,
        /// Human-readable description.
        description: String,
    },
    /// Stops recording, finalizes all active dimensions into `.zip` files, and exits the worker.
    Stop {
        /// Optional reply channel for blocking shutdown / synchronous notification.
        reply: Option<crossbeam::channel::Sender<StopSummary>>,
    },
}

struct DimensionWorkerState {
    writer: DimensionStreamWriter,
    /// Tracks whether each chunk `(x, z)` has been recorded in this chunk segment,
    /// and whether lighting was populated when it was written.
    recorded_chunks: FxHashMap<Vector2<i32>, bool>,
}

/// Spawns the dedicated `Beetroot-Replay-IO` background thread.
pub fn spawn_worker(
    session_name: String,
    output_dir: PathBuf,
    temp_root: PathBuf,
    config: Arc<FlashbackConfig>,
    receiver: Receiver<ReplayEvent>,
    telemetry: Arc<WorkerTelemetry>,
    active_flag: Arc<AtomicBool>,
) -> std::io::Result<JoinHandle<StopSummary>> {
    thread::Builder::new()
        .name("Beetroot-Replay-IO".to_string())
        .spawn(move || {
            lower_thread_priority();
            run_worker_loop(
                session_name,
                &output_dir,
                &temp_root,
                &config,
                &receiver,
                &telemetry,
                &active_flag,
            )
        })
}

fn lower_thread_priority() {
    #[cfg(unix)]
    {
        // Match Beetroot's scheduler thread priority (nice +5) so replay I/O and ZIP
        // compression never preempt Simulation-0 under heavy 1,000-player load.
        // SAFETY: `libc::nice(5)` is a standard POSIX syscall with no memory safety preconditions.
        let _ = unsafe { libc::nice(5) };
    }
}

#[allow(clippy::too_many_lines)]
fn run_worker_loop(
    session_name: String,
    output_dir: &std::path::Path,
    temp_root: &std::path::Path,
    config: &FlashbackConfig,
    receiver: &Receiver<ReplayEvent>,
    telemetry: &WorkerTelemetry,
    active_flag: &AtomicBool,
) -> StopSummary {
    let mut dimensions: IndexMap<String, DimensionWorkerState> = IndexMap::new();
    let mut voice_decoders: FxHashMap<Uuid, (kodecs_opus::Decoder, u64)> = FxHashMap::default();
    let mut pcm_f32 = vec![0.0f32; 5760];
    let mut pcm_i16 = Vec::with_capacity(960);
    let mut current_session_tick = 0u64;
    let max_ticks_per_chunk = i32::try_from(config.chunk_length_seconds.max(10))
        .unwrap_or(300)
        .saturating_mul(20);
    let max_disk_bytes = config.max_disk_gb.saturating_mul(1024 * 1024 * 1024);
    let mut stop_reply: Option<crossbeam::channel::Sender<StopSummary>> = None;

    while let Ok(event) = receiver.recv() {
        match event {
            ReplayEvent::StartDimension {
                dimension_id,
                world_name,
                start_tick,
                padding_snapshot,
                snapshot,
                entry_marker_pos,
            } => {
                if dimensions.contains_key(&dimension_id) {
                    continue;
                }
                let dim_dir = temp_root.join(short_dimension_name(&dimension_id));
                match DimensionStreamWriter::new(
                    dim_dir,
                    session_name.clone(),
                    world_name,
                    dimension_id.clone(),
                    start_tick,
                ) {
                    Ok(mut writer) => {
                        let mut force_play_snapshot = false;
                        if start_tick > 0
                            && let Some(pad_snap) = padding_snapshot
                        {
                            if let Err(err) = writer.write_padding_chunks(
                                &pad_snap,
                                start_tick,
                                max_ticks_per_chunk,
                            ) {
                                error!(
                                    "Flashback: failed to write padding chunks for {dimension_id}: {err}"
                                );
                                writer.discard();
                                continue;
                            }
                            force_play_snapshot = true;
                            let time_label = format_ticks_mmss(start_tick);
                            let short_dim = short_dimension_name(&dimension_id);
                            let desc = format!("First player entered {short_dim} ({time_label})");
                            writer.add_marker(
                                start_tick,
                                0x00FF_AA00,
                                entry_marker_pos.clone(),
                                Some(desc.clone()),
                            );
                            // Mirror cross-dimension entry marker into all already-active dimensions!
                            for existing in dimensions.values_mut() {
                                existing.writer.add_marker(
                                    start_tick,
                                    0x00FF_AA00,
                                    entry_marker_pos.clone(),
                                    Some(desc.clone()),
                                );
                            }
                        }

                        let mut recorded_chunks = FxHashMap::default();
                        match write_world_snapshot(
                            &mut writer,
                            &mut recorded_chunks,
                            snapshot,
                            force_play_snapshot,
                        ) {
                            Ok(()) => {
                                info!(
                                    "Flashback: started recording dimension {dimension_id} (start_tick={start_tick}, chunks={})",
                                    writer.cached_chunks_count()
                                );
                                dimensions.insert(
                                    dimension_id,
                                    DimensionWorkerState {
                                        writer,
                                        recorded_chunks,
                                    },
                                );
                            }
                            Err(err) => {
                                error!(
                                    "Flashback: failed to write initial snapshot for {dimension_id}: {err}"
                                );
                                writer.discard();
                            }
                        }
                    }
                    Err(err) => {
                        error!("Flashback: failed to create writer for {dimension_id}: {err}");
                    }
                }
                refresh_telemetry(&dimensions, telemetry);
            }

            ReplayEvent::RolloverDimension {
                dimension_id,
                snapshot,
                force_play_snapshot,
            } => {
                if let Some(state) = dimensions.get_mut(&dimension_id)
                    && let Err(err) = write_world_snapshot(
                        &mut state.writer,
                        &mut state.recorded_chunks,
                        snapshot,
                        force_play_snapshot,
                    )
                {
                    error!("Flashback: failed snapshot rollover for {dimension_id}: {err}");
                }
                refresh_telemetry(&dimensions, telemetry);
            }

            ReplayEvent::WorldGamePacket { dimension_id, data } => {
                if let Some(state) = dimensions.get_mut(&dimension_id) {
                    write_filtered_game_packet(&mut state.writer, &data, config);
                }
            }

            ReplayEvent::GlobalGamePacket { data } => {
                if !dimensions.is_empty() && !is_ignored_packet(&data, config) {
                    for state in dimensions.values_mut() {
                        let _ = state
                            .writer
                            .write_live_action(FlashbackAction::GamePacket, data.as_ref());
                    }
                }
            }

            ReplayEvent::EncodedChunkPacket {
                dimension_id,
                pos,
                light_populated,
                data,
            } => {
                if let Some(state) = dimensions.get_mut(&dimension_id) {
                    if let Some(&prev_lit) = state.recorded_chunks.get(&pos)
                        && (prev_lit || !light_populated)
                    {
                        continue;
                    }
                    if let Ok(cache_idx) = state.writer.cache_level_chunk(data.as_ref()) {
                        let payload = encode_level_chunk_cached(cache_idx);
                        if state
                            .writer
                            .write_live_action(FlashbackAction::LevelChunkCached, &payload)
                            .is_ok()
                        {
                            state.recorded_chunks.insert(pos, light_populated);
                        }
                    }
                }
            }

            ReplayEvent::EncodeAndRecordChunk {
                dimension_id,
                pos,
                light_populated,
                chunk,
                loaded_chunks,
                biome_zoom_seed,
                has_skylight,
            } => {
                if let Some(state) = dimensions.get_mut(&dimension_id) {
                    if let Some(&prev_lit) = state.recorded_chunks.get(&pos)
                        && (prev_lit || !light_populated)
                    {
                        continue;
                    }
                    if let Some(bytes) = encode_sync_chunk_off_thread(
                        &chunk,
                        &loaded_chunks,
                        biome_zoom_seed,
                        has_skylight,
                    ) && let Ok(cache_idx) = state.writer.cache_level_chunk(&bytes)
                    {
                        let payload = encode_level_chunk_cached(cache_idx);
                        if state
                            .writer
                            .write_live_action(FlashbackAction::LevelChunkCached, &payload)
                            .is_ok()
                        {
                            state.recorded_chunks.insert(pos, light_populated);
                        }
                    }
                }
            }

            ReplayEvent::TickEnd {
                session_tick,
                spawns,
                removals,
                moves,
            } => {
                for (dim, packets) in spawns {
                    if let Some(state) = dimensions.get_mut(&dim) {
                        for pkt in packets {
                            let _ = state
                                .writer
                                .write_live_action(FlashbackAction::GamePacket, pkt.as_ref());
                        }
                    }
                }
                for (dim, pkt) in removals {
                    if let Some(state) = dimensions.get_mut(&dim) {
                        let _ = state
                            .writer
                            .write_live_action(FlashbackAction::GamePacket, pkt.as_ref());
                    }
                }
                for (dim, entries) in moves {
                    if entries.is_empty() {
                        continue;
                    }
                    if let Some(state) = dimensions.get_mut(&dim) {
                        let payload = encode_move_entities(&dim, &entries);
                        let _ = state
                            .writer
                            .write_live_action(FlashbackAction::MoveEntities, &payload);
                    }
                }
                for state in dimensions.values_mut() {
                    let _ = state
                        .writer
                        .write_live_action(FlashbackAction::NextTick, &[]);
                }

                current_session_tick = session_tick;
                telemetry
                    .session_ticks
                    .store(session_tick, Ordering::Relaxed);
                if session_tick.is_multiple_of(600) && !voice_decoders.is_empty() {
                    voice_decoders
                        .retain(|_, (_, last_tick)| session_tick.saturating_sub(*last_tick) < 600);
                }
                if session_tick.is_multiple_of(20) {
                    refresh_telemetry(&dimensions, telemetry);
                    if max_disk_bytes > 0
                        && telemetry.raw_bytes_written.load(Ordering::Relaxed) >= max_disk_bytes
                    {
                        warn!(
                            "Flashback: reached max-disk-gb ({} GiB); auto-stopping recording '{}'",
                            config.max_disk_gb, session_name
                        );
                        telemetry.disk_cap_hit.store(true, Ordering::Release);
                        active_flag.store(false, Ordering::Release);
                        break;
                    }
                }
            }

            ReplayEvent::VoiceFrame {
                dimension_id,
                sender_uuid,
                opus_data,
                kind,
            } => {
                if !config.record_voice_chat {
                    continue;
                }
                if opus_data.is_empty() {
                    if let Some((decoder, _)) = voice_decoders.get_mut(&sender_uuid) {
                        let _ = decoder.reset();
                    }
                    continue;
                }
                let Some(state) = dimensions.get_mut(&dimension_id) else {
                    continue;
                };
                let entry = match voice_decoders.entry(sender_uuid) {
                    std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                    std::collections::hash_map::Entry::Vacant(e) => {
                        let Ok(mapping) = kodecs_opus::Mapping::family0(1) else {
                            continue;
                        };
                        let Ok(decoder) = kodecs_opus::Decoder::new(48_000, &mapping) else {
                            continue;
                        };
                        e.insert((decoder, current_session_tick))
                    }
                };
                entry.1 = current_session_tick;
                if let Ok(samples) = entry.0.decode_float(&opus_data, &mut pcm_f32)
                    && samples > 0
                {
                    pcm_i16.clear();
                    pcm_i16.extend(
                        pcm_f32[..samples]
                            .iter()
                            .map(|&s| (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16),
                    );
                    let payload = encode_voice_chat_sound(sender_uuid, &pcm_i16, kind);
                    let _ = state
                        .writer
                        .write_live_action(FlashbackAction::SimpleVoiceChatSound, &payload);
                }
            }

            ReplayEvent::AddMarker {
                dimension_id,
                tick,
                colour,
                position,
                description,
            } => match dimension_id {
                Some(dim) => {
                    if let Some(state) = dimensions.get_mut(&dim) {
                        state
                            .writer
                            .add_marker(tick, colour, position, Some(description));
                    }
                }
                None => {
                    for state in dimensions.values_mut() {
                        state.writer.add_marker(
                            tick,
                            colour,
                            position.clone(),
                            Some(description.clone()),
                        );
                    }
                }
            },

            ReplayEvent::Stop { reply } => {
                stop_reply = reply;
                break;
            }
        }
    }

    refresh_telemetry(&dimensions, telemetry);
    active_flag.store(false, Ordering::Release);

    // Finalize every active dimension into its own Flashback .zip archive.
    let multi_dim = dimensions.len() > 1;
    let dropped = telemetry.dropped_events.load(Ordering::Relaxed);
    let mut files = Vec::with_capacity(dimensions.len());
    let mut errors = Vec::new();

    for (dim_id, state) in dimensions {
        let filename = if multi_dim {
            format!("{}-{}.zip", session_name, short_dimension_name(&dim_id))
        } else {
            format!("{session_name}.zip")
        };
        let out_path = output_dir.join(filename);
        let total_ticks = state.writer.total_ticks();
        let cached_chunks = state.writer.cached_chunks_count();
        match state
            .writer
            .finalize_to_zip(&out_path, config.compression_level, dropped)
        {
            Ok(zip_size_bytes) => {
                info!(
                    "Flashback: saved {} ({:.2} MiB, {} ticks, {} cached chunks)",
                    out_path.display(),
                    zip_size_bytes as f64 / (1024.0 * 1024.0),
                    total_ticks,
                    cached_chunks
                );
                files.push(SavedDimensionFile {
                    dimension_id: dim_id,
                    path: out_path,
                    zip_size_bytes,
                    total_ticks,
                    cached_chunks,
                });
            }
            Err(err) => {
                let msg = format!(
                    "Failed to finalize {dim_id} -> {}: {err}",
                    out_path.display()
                );
                error!("Flashback: {msg}");
                errors.push(msg);
            }
        }
    }

    let _ = std::fs::remove_dir_all(temp_root);
    if let Some(parent) = temp_root.parent() {
        let _ = std::fs::remove_dir(parent);
    }

    let summary = StopSummary {
        session_name,
        files,
        errors,
    };
    if let Some(tx) = stop_reply {
        let _ = tx.send(summary.clone());
    }
    summary
}

fn write_world_snapshot(
    writer: &mut DimensionStreamWriter,
    recorded_chunks: &mut FxHashMap<Vector2<i32>, bool>,
    snapshot: WorldSnapshotPayload,
    force_play_snapshot: bool,
) -> std::io::Result<()> {
    let mut buf = SnapshotBuffer::with_capacity(256 * 1024);

    // 1. Configuration phase (registries + tags)
    for pkt in &snapshot.config_packets {
        buf.push_config_packet(pkt.as_ref());
    }

    // 2. CLogin + create_local_player
    buf.push_game_packet_bytes(&snapshot.login_packet);
    buf.push_create_local_player(&snapshot.local_player);

    // 3. Tablist, world border, time, spawn, weather, scoreboard, bossbars
    for pkt in &snapshot.world_state_packets {
        buf.push_game_packet_bytes(pkt);
    }

    // 4. Every loaded chunk (cached into level_chunk_caches/)
    recorded_chunks.clear();
    for sc in snapshot.chunks {
        let encoded_bytes = match sc.encoded {
            Some(b) => Some(b),
            None => encode_sync_chunk_off_thread(
                &sc.chunk,
                &snapshot.loaded_chunks,
                snapshot.biome_zoom_seed,
                snapshot.has_skylight,
            )
            .map(Bytes::from),
        };
        if let Some(bytes) = encoded_bytes {
            let cache_idx = writer.cache_level_chunk(bytes.as_ref())?;
            buf.push_cached_chunk(cache_idx);
            recorded_chunks.insert(sc.pos, sc.light_populated);
        }
    }

    // 5. All players and entities in this dimension
    for pkt in &snapshot.entity_packets {
        buf.push_game_packet_bytes(pkt);
    }

    writer.begin_chunk(&buf.into_bytes(), force_play_snapshot)
}

fn encode_sync_chunk_off_thread(
    chunk: &SyncChunk,
    loaded_chunks: &Arc<DashMap<Vector2<i32>, SyncChunk, FxBuildHasher>>,
    biome_zoom_seed: i64,
    has_skylight: bool,
) -> Option<Vec<u8>> {
    let mut chunk_buf = Vec::with_capacity(32 * 1024);
    let biomes =
        CachedChunkBiomeResolver::new(chunk, loaded_chunks, biome_zoom_seed).fill_sections();
    let packet = CChunkData::new(chunk, &biomes, has_skylight);
    JavaClient::write_packet(&packet, &mut chunk_buf).ok()?;
    Some(chunk_buf)
}

fn is_ignored_packet(data: &[u8], config: &FlashbackConfig) -> bool {
    let Some((pkt_id, _)) = read_var_int(data) else {
        return true;
    };
    should_ignore_play_packet(pkt_id, config)
}

fn write_filtered_game_packet(
    writer: &mut DimensionStreamWriter,
    data: &[u8],
    config: &FlashbackConfig,
) {
    if is_ignored_packet(data, config) {
        return;
    }
    let _ = writer.write_live_action(FlashbackAction::GamePacket, data);
}

fn refresh_telemetry(
    dimensions: &IndexMap<String, DimensionWorkerState>,
    telemetry: &WorkerTelemetry,
) {
    let mut total_bytes = 0u64;
    let mut total_chunks = 0usize;
    for (dim_id, state) in dimensions {
        let bytes = state.writer.bytes_written();
        let chunks = state.writer.cached_chunks_count();
        let ticks = state.writer.total_ticks();
        total_bytes = total_bytes.saturating_add(bytes);
        total_chunks = total_chunks.saturating_add(chunks);
        telemetry
            .per_dimension
            .insert(dim_id.clone(), (ticks, chunks, bytes));
    }
    telemetry
        .raw_bytes_written
        .store(total_bytes, Ordering::Relaxed);
    telemetry
        .cached_chunks
        .store(total_chunks, Ordering::Relaxed);
}

fn format_ticks_mmss(ticks: u64) -> String {
    let total_secs = ticks / 20;
    let mins = total_secs / 60;
    let secs = total_secs % 60;
    format!("{mins:02}:{secs:02}")
}

/// Helper to make `SnapshotChunk` easy to inspect in tests.
#[allow(dead_code)]
const fn _assert_send()
where
    SnapshotChunk: Send,
    WorldSnapshotPayload: Send,
    ReplayEvent: Send,
{
}
