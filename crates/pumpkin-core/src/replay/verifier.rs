//! Autonomous Flashback `.zip` archive structural validator.
//!
//! Used by `/replay verify <filename>` and unit tests to verify that generated
//! recordings conform byte-for-byte to Moulberry's Flashback reader expectations.

use std::fs::File;
use std::io::Read;
use std::path::Path;

use pumpkin_data::packet::CURRENT_MC_VERSION;
use pumpkin_data::packet::clientbound::play as play_id;
use rustc_hash::FxHashMap;
use zip::ZipArchive;

use crate::replay::format::{
    FLASHBACK_MAGIC, FlashbackAction, FlashbackMeta, LEVEL_CHUNK_CACHE_SIZE, read_var_int,
};

/// Result of validating a Flashback `.zip` replay file.
#[derive(Debug, Clone)]
pub struct VerifyReport {
    /// Whether the archive passed all structural checks.
    pub valid: bool,
    /// Human-readable validation errors (empty when `valid == true`).
    pub errors: Vec<String>,
    /// Replay name from `metadata.json`.
    pub name: String,
    /// Protocol version recorded in `metadata.json`.
    pub protocol_version: i32,
    /// Total ticks declared in `metadata.json`.
    pub total_ticks: i32,
    /// Number of `cN.flashback` chunk files verified.
    pub chunk_files: usize,
    /// Total cached chunk packets found in `level_chunk_caches/`.
    pub cached_chunks: usize,
    /// Total action records parsed across all snapshots and live streams.
    pub total_actions: u64,
    /// Number of timeline markers in `metadata.json`.
    pub markers: usize,
    /// Number of Simple Voice Chat audio frames verified in the action stream.
    pub voice_frames: u64,
    /// Compressed `.zip` file size in bytes.
    pub zip_size_bytes: u64,
}

/// Validates a Flashback `.zip` file on disk.
#[allow(clippy::too_many_lines)]
#[must_use]
pub fn verify_flashback_zip(path: &Path) -> VerifyReport {
    let mut report = VerifyReport {
        valid: false,
        errors: Vec::new(),
        name: String::new(),
        protocol_version: 0,
        total_ticks: 0,
        chunk_files: 0,
        cached_chunks: 0,
        total_actions: 0,
        markers: 0,
        voice_frames: 0,
        zip_size_bytes: std::fs::metadata(path).map_or(0, |m| m.len()),
    };

    let file = match File::open(path) {
        Ok(f) => f,
        Err(err) => {
            report.errors.push(format!("Failed to open archive: {err}"));
            return report;
        }
    };

    let mut archive = match ZipArchive::new(file) {
        Ok(a) => a,
        Err(err) => {
            report.errors.push(format!("Invalid ZIP archive: {err}"));
            return report;
        }
    };

    // 1. Read & parse metadata.json
    let meta: FlashbackMeta = {
        let mut meta_entry = match archive.by_name("metadata.json") {
            Ok(e) => e,
            Err(err) => {
                report.errors.push(format!("Missing metadata.json: {err}"));
                return report;
            }
        };
        let mut json = String::new();
        if let Err(err) = meta_entry.read_to_string(&mut json) {
            report
                .errors
                .push(format!("Failed to read metadata.json: {err}"));
            return report;
        }
        match serde_json::from_str(&json) {
            Ok(m) => m,
            Err(err) => {
                report.errors.push(format!("Invalid metadata.json: {err}"));
                return report;
            }
        }
    };

    report.name.clone_from(&meta.name);
    report.protocol_version = meta.protocol_version;
    report.total_ticks = meta.total_ticks;
    report.markers = meta.markers.len();

    if meta.uuid.is_empty() {
        report
            .errors
            .push("metadata.json has empty uuid".to_string());
    }
    if meta.chunks.is_empty() {
        report
            .errors
            .push("metadata.json has zero chunks".to_string());
        return report;
    }

    // 2. Scan level_chunk_caches/<file_idx> entries so we can verify every cache reference.
    let mut cache_counts: FxHashMap<usize, usize> = FxHashMap::default();
    let chunk_packet_id = play_id::LEVEL_CHUNK_WITH_LIGHT.to_id(CURRENT_MC_VERSION);
    for i in 0..archive.len() {
        let Ok(mut entry) = archive.by_index(i) else {
            continue;
        };
        let Ok(name) = entry.name() else {
            continue;
        };
        let name = name.into_owned();
        let Some(suffix) = name.strip_prefix("level_chunk_caches/") else {
            continue;
        };
        let Ok(file_idx) = suffix.parse::<usize>() else {
            continue;
        };
        let mut buf = Vec::new();
        if let Err(err) = entry.read_to_end(&mut buf) {
            report.errors.push(format!("Failed to read {name}: {err}"));
            continue;
        }
        match count_and_validate_chunk_cache(&buf, chunk_packet_id) {
            Ok(count) => {
                cache_counts.insert(file_idx, count);
                report.cached_chunks = report.cached_chunks.saturating_add(count);
            }
            Err(err) => report.errors.push(format!("{name}: {err}")),
        }
    }

    // 3. Validate every chunk file listed in metadata.json
    let mut summed_ticks = 0i32;
    for (chunk_name, chunk_meta) in &meta.chunks {
        summed_ticks = summed_ticks.saturating_add(chunk_meta.duration);
        let mut buf = Vec::new();
        match archive.by_name(chunk_name) {
            Ok(mut entry) => {
                if let Err(err) = entry.read_to_end(&mut buf) {
                    report
                        .errors
                        .push(format!("Failed to read {chunk_name}: {err}"));
                    continue;
                }
            }
            Err(err) => {
                report
                    .errors
                    .push(format!("Missing chunk file {chunk_name}: {err}"));
                continue;
            }
        }

        report.chunk_files += 1;
        match validate_chunk_stream(&buf, chunk_meta.duration, &cache_counts) {
            Ok((actions, voice_frames)) => {
                report.total_actions = report.total_actions.saturating_add(actions);
                report.voice_frames = report.voice_frames.saturating_add(voice_frames);
            }
            Err(err) => report.errors.push(format!("{chunk_name}: {err}")),
        }
    }

    if summed_ticks != meta.total_ticks {
        report.errors.push(format!(
            "metadata.json total_ticks ({}) != sum of chunk durations ({summed_ticks})",
            meta.total_ticks
        ));
    }

    report.valid = report.errors.is_empty();
    report
}

fn count_and_validate_chunk_cache(buf: &[u8], expected_packet_id: i32) -> Result<usize, String> {
    let mut offset = 0usize;
    let mut count = 0usize;
    while offset < buf.len() {
        if offset + 4 > buf.len() {
            return Err(format!("truncated length header at offset {offset}"));
        }
        let len = i32::from_be_bytes([
            buf[offset],
            buf[offset + 1],
            buf[offset + 2],
            buf[offset + 3],
        ]);
        offset += 4;
        if len <= 0 || offset + (len as usize) > buf.len() {
            return Err(format!(
                "invalid chunk cache entry size {len} at offset {offset}"
            ));
        }
        let entry = &buf[offset..offset + (len as usize)];
        let (pkt_id, _) = read_var_int(entry)
            .ok_or_else(|| format!("invalid packet id varint at entry {count}"))?;
        if pkt_id != expected_packet_id {
            return Err(format!(
                "cache entry {count} has packet id {pkt_id}, expected LEVEL_CHUNK_WITH_LIGHT ({expected_packet_id})"
            ));
        }
        offset += len as usize;
        count += 1;
    }
    Ok(count)
}

#[allow(clippy::too_many_lines)]
fn validate_chunk_stream(
    buf: &[u8],
    expected_duration: i32,
    cache_counts: &FxHashMap<usize, usize>,
) -> Result<(u64, u64), String> {
    if buf.len() < 4 {
        return Err("chunk shorter than 4-byte magic".to_string());
    }
    let magic = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    if magic != FLASHBACK_MAGIC {
        return Err(format!(
            "invalid magic 0x{magic:08X} (expected 0x{FLASHBACK_MAGIC:08X})"
        ));
    }

    let mut offset = 4usize;
    let (action_count, consumed) =
        read_var_int(&buf[offset..]).ok_or_else(|| "invalid action_count varint".to_string())?;
    offset += consumed;
    if action_count <= 0 {
        return Err(format!("invalid action_count {action_count}"));
    }

    let mut action_names = Vec::with_capacity(action_count as usize);
    for idx in 0..action_count {
        let (str_len, c) = read_var_int(&buf[offset..])
            .ok_or_else(|| format!("invalid action name length at index {idx}"))?;
        offset += c;
        if str_len < 0 || offset + (str_len as usize) > buf.len() {
            return Err(format!("truncated action name at index {idx}"));
        }
        let name = std::str::from_utf8(&buf[offset..offset + (str_len as usize)])
            .map_err(|e| format!("non-utf8 action name at index {idx}: {e}"))?;
        action_names.push(name.to_string());
        offset += str_len as usize;
    }

    if offset + 4 > buf.len() {
        return Err("missing snapshot_size header".to_string());
    }
    let snapshot_size = i32::from_be_bytes([
        buf[offset],
        buf[offset + 1],
        buf[offset + 2],
        buf[offset + 3],
    ]);
    offset += 4;
    if snapshot_size < 0 || offset + (snapshot_size as usize) > buf.len() {
        return Err(format!("invalid snapshot_size {snapshot_size}"));
    }
    let snapshot_end = offset + (snapshot_size as usize);

    let login_id = play_id::LOGIN.to_id(CURRENT_MC_VERSION);
    let mut saw_config = false;
    let mut saw_login = false;
    let mut saw_local_player = false;
    let mut total_actions = 0u64;

    // Validate snapshot action records
    while offset < snapshot_end {
        let (action_id, payload) = read_action(buf, &mut offset, snapshot_end)?;
        let action_name = action_names
            .get(action_id as usize)
            .ok_or_else(|| format!("snapshot references unknown action id {action_id}"))?;
        total_actions += 1;

        if action_name == FlashbackAction::ConfigurationPacket.identifier() {
            saw_config = true;
        } else if action_name == FlashbackAction::CreateLocalPlayer.identifier() {
            saw_local_player = true;
        } else if action_name == FlashbackAction::GamePacket.identifier() {
            let (pkt_id, _) = read_var_int(payload)
                .ok_or_else(|| "invalid packet id varint in snapshot game_packet".to_string())?;
            if pkt_id == login_id {
                saw_login = true;
            }
        } else if action_name == FlashbackAction::LevelChunkCached.identifier() {
            verify_cache_ref(payload, cache_counts)?;
        }
    }

    if !saw_config {
        return Err("snapshot missing configuration_packet (registries/tags)".to_string());
    }
    if !saw_login {
        return Err("snapshot missing CLogin game_packet".to_string());
    }
    if !saw_local_player {
        return Err("snapshot missing create_local_player action".to_string());
    }

    // Validate live action stream until EOF
    let mut next_ticks = 0i32;
    let mut voice_frames = 0u64;
    while offset < buf.len() {
        let (action_id, payload) = read_action(buf, &mut offset, buf.len())?;
        let action_name = action_names
            .get(action_id as usize)
            .ok_or_else(|| format!("stream references unknown action id {action_id}"))?;
        total_actions += 1;

        if action_name == FlashbackAction::NextTick.identifier() {
            if !payload.is_empty() {
                return Err(format!(
                    "next_tick action had non-zero payload ({} bytes)",
                    payload.len()
                ));
            }
            next_ticks = next_ticks.saturating_add(1);
        } else if action_name == FlashbackAction::LevelChunkCached.identifier() {
            verify_cache_ref(payload, cache_counts)?;
        } else if action_name == FlashbackAction::SimpleVoiceChatSound.identifier() {
            verify_voice_sound(payload)?;
            voice_frames += 1;
        }
    }

    if next_ticks != expected_duration {
        return Err(format!(
            "chunk has {next_ticks} next_tick actions, metadata says duration={expected_duration}"
        ));
    }

    Ok((total_actions, voice_frames))
}

fn verify_voice_sound(payload: &[u8]) -> Result<(), String> {
    if payload.len() < 18 {
        return Err(format!(
            "voice sound payload too short ({} bytes)",
            payload.len()
        ));
    }
    let (sample_count, consumed) = read_var_int(&payload[16..])
        .ok_or_else(|| "invalid sample_count varint in voice sound".to_string())?;
    if sample_count < 0 {
        return Err(format!("negative voice sample_count {sample_count}"));
    }
    let samples_end = 16 + consumed + (sample_count as usize) * 2;
    let Some(&sound_type) = payload.get(samples_end) else {
        return Err("truncated voice sound payload before sound type byte".to_string());
    };
    let expected_len = match sound_type {
        0 => samples_end + 1,
        1 => samples_end + 1 + 24 + 4,
        2 => samples_end + 1 + 1 + 4,
        other => return Err(format!("unknown voice sound type {other}")),
    };
    if payload.len() != expected_len {
        return Err(format!(
            "voice sound payload length {} != expected {expected_len} for type {sound_type}",
            payload.len()
        ));
    }
    Ok(())
}

fn read_action<'a>(
    buf: &'a [u8],
    offset: &mut usize,
    limit: usize,
) -> Result<(i32, &'a [u8]), String> {
    let (action_id, consumed) = read_var_int(&buf[*offset..limit])
        .ok_or_else(|| format!("invalid action_id varint at offset {}", *offset))?;
    *offset += consumed;
    if *offset + 4 > limit {
        return Err(format!(
            "truncated action payload length at offset {}",
            *offset
        ));
    }
    let size = i32::from_be_bytes([
        buf[*offset],
        buf[*offset + 1],
        buf[*offset + 2],
        buf[*offset + 3],
    ]);
    *offset += 4;
    if size < 0 || *offset + (size as usize) > limit {
        return Err(format!(
            "invalid action payload size {size} at offset {} (limit {limit})",
            *offset
        ));
    }
    let payload = &buf[*offset..*offset + (size as usize)];
    *offset += size as usize;
    Ok((action_id, payload))
}

fn verify_cache_ref(payload: &[u8], cache_counts: &FxHashMap<usize, usize>) -> Result<(), String> {
    let (index, consumed) = read_var_int(payload)
        .ok_or_else(|| "invalid cache index varint in level_chunk_cached".to_string())?;
    if consumed != payload.len() || index < 0 {
        return Err(format!(
            "malformed level_chunk_cached payload (index={index})"
        ));
    }
    let file_idx = (index as usize) / LEVEL_CHUNK_CACHE_SIZE;
    let entry_idx = (index as usize) % LEVEL_CHUNK_CACHE_SIZE;
    let count = cache_counts.get(&file_idx).copied().unwrap_or(0);
    if entry_idx >= count {
        return Err(format!(
            "level_chunk_cached index {index} out of bounds (file {file_idx} has {count} entries)"
        ));
    }
    Ok(())
}
