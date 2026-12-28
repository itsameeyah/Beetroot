//! Multi-threaded UDP voice packet router using `SO_REUSEPORT` on Linux and
//! zero-allocation per-worker scratch buffers on the audio hot path.

use std::io;
use std::net::{SocketAddr, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use pumpkin_config::voicechat::VoiceChatConfig;
use pumpkin_util::text::TextComponent;
use socket2::{Domain, Protocol, Socket, Type};
use subtle::ConstantTimeEq;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::server::Server;

use super::VoiceServer;
use super::crypto::{compute_handshake_nonce, verify_handshake_nonce};
use super::protocol::{
    GroupType, PING_V1_UUID, ProtocolVersion, UdpClientPacket, decode_client_udp_packet,
    encode_authenticate_ack_into, encode_connection_check_ack_into, encode_group_sound_into,
    encode_location_sound_into, encode_outer_server_datagram, encode_ping_into,
    encode_ping_v1_response, encode_player_sound_into, parse_outer_client_datagram,
    parse_ping_v1_request,
};
use super::state::{VoiceConnection, VoicePlayerEntry, VoiceState, unix_time_ms};

/// Kernel receive/send UDP socket buffer size (4 MiB).
const UDP_SOCKET_BUFFER_BYTES: usize = 4 * 1024 * 1024;

/// Short read timeout so worker threads notice shutdown promptly.
const RECV_TIMEOUT: Duration = Duration::from_millis(250);

/// Maximum datagram size read per `recv_from` call.
const RECV_BUF_SIZE: usize = 4096;

/// Reusable per-worker scratch buffers eliminating heap allocations on the audio hot path.
struct WorkerScratch {
    dec_buf: Vec<u8>,
    plain_buf: Vec<u8>,
    enc_buf: Vec<u8>,
    wire_buf: Vec<u8>,
    candidates: Vec<(usize, f64)>,
    recipients: Vec<(Arc<VoiceConnection>, f64)>,
}

impl WorkerScratch {
    fn new() -> Self {
        Self {
            dec_buf: Vec::with_capacity(2048),
            plain_buf: Vec::with_capacity(1536),
            enc_buf: Vec::with_capacity(1536),
            wire_buf: Vec::with_capacity(1600),
            candidates: Vec::with_capacity(128),
            recipients: Vec::with_capacity(128),
        }
    }
}

/// Computes the number of UDP voice worker threads to spawn.
#[must_use]
pub fn compute_worker_count(configured: usize) -> usize {
    if configured > 0 {
        return configured.clamp(1, 32);
    }
    let cores = thread::available_parallelism().map_or(4, std::num::NonZero::get);
    (cores / 4).clamp(2, 8)
}

/// Binds a UDP socket tuned for low-latency multi-threaded voice routing.
pub fn bind_udp_socket(addr: SocketAddr) -> io::Result<UdpSocket> {
    let domain = if addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };
    let socket = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_reuse_address(true)?;
    #[cfg(target_os = "linux")]
    socket.set_reuse_port(true)?;
    let _ = socket.set_recv_buffer_size(UDP_SOCKET_BUFFER_BYTES);
    let _ = socket.set_send_buffer_size(UDP_SOCKET_BUFFER_BYTES);
    socket.set_read_timeout(Some(RECV_TIMEOUT))?;
    socket.bind(&addr.into())?;
    Ok(socket.into())
}

/// Spawns UDP worker threads sharing `addr` via `SO_REUSEPORT` (Linux) or a
/// shared socket (`!Linux`), returning the primary socket handle and worker joins.
pub fn spawn_workers(
    addr: SocketAddr,
    worker_count: usize,
    running: &Arc<AtomicBool>,
    voice_server: &Arc<VoiceServer>,
    server: &Arc<Server>,
) -> io::Result<(Arc<UdpSocket>, Vec<JoinHandle<()>>)> {
    let workers = worker_count.max(1);
    let mut sockets = Vec::with_capacity(workers);

    #[cfg(target_os = "linux")]
    for _ in 0..workers {
        sockets.push(Arc::new(bind_udp_socket(addr)?));
    }

    #[cfg(not(target_os = "linux"))]
    {
        let shared = Arc::new(bind_udp_socket(addr)?);
        for _ in 0..workers {
            sockets.push(shared.clone());
        }
    }

    let Some(primary_socket) = sockets.first().cloned() else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "voice UDP worker count must be non-zero",
        ));
    };
    let mut handles = Vec::with_capacity(workers);

    for (idx, socket) in sockets.into_iter().enumerate() {
        let worker_running = running.clone();
        let voice_server = voice_server.clone();
        let server = server.clone();
        let name = format!("voice-udp-{idx}");
        let spawned = thread::Builder::new().name(name).spawn(move || {
            worker_loop(&socket, &worker_running, &voice_server, &server);
        });
        match spawned {
            Ok(handle) => handles.push(handle),
            Err(err) => {
                running.store(false, Ordering::Release);
                for handle in handles {
                    let _ = handle.join();
                }
                return Err(err);
            }
        }
    }

    Ok((primary_socket, handles))
}

/// Encrypts `plaintext` with `conn.cipher`, frames it, and sends it over `socket`
/// reusing caller-owned scratch buffers.
pub fn send_encrypted_packet(
    socket: &UdpSocket,
    conn: &VoiceConnection,
    plaintext: &[u8],
    enc_buf: &mut Vec<u8>,
    wire_buf: &mut Vec<u8>,
) {
    let Some(addr) = conn.addr() else {
        return;
    };
    enc_buf.clear();
    if conn.cipher.encrypt_into(plaintext, enc_buf).is_err() {
        return;
    }
    wire_buf.clear();
    encode_outer_server_datagram(enc_buf, wire_buf);
    if let Ok(sent) = socket.send_to(wire_buf, addr) {
        crate::server::metrics::record_tx_bytes(sent);
    }
}

fn worker_loop(
    socket: &UdpSocket,
    running: &AtomicBool,
    voice_server: &Arc<VoiceServer>,
    server: &Arc<Server>,
) {
    let mut recv_buf = [0u8; RECV_BUF_SIZE];
    let mut scratch = WorkerScratch::new();
    while running.load(Ordering::Relaxed) {
        let (len, src_addr) = match socket.recv_from(&mut recv_buf) {
            Ok(result) => result,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(err) => {
                if running.load(Ordering::Relaxed) {
                    warn!("Voice UDP recv_from error: {err}");
                }
                continue;
            }
        };
        crate::server::metrics::record_rx_bytes(len);

        let cfg = pumpkin_config::voicechat::get();
        handle_datagram(
            socket,
            &recv_buf[..len],
            src_addr,
            voice_server,
            server,
            &cfg,
            &mut scratch,
        );
    }
}

fn handle_datagram(
    socket: &UdpSocket,
    raw: &[u8],
    src_addr: SocketAddr,
    voice_server: &Arc<VoiceServer>,
    server: &Arc<Server>,
    cfg: &VoiceChatConfig,
    scratch: &mut WorkerScratch,
) {
    if !cfg.enabled {
        return;
    }
    let state = &voice_server.state;
    let Ok((outer_id, encrypted)) = parse_outer_client_datagram(raw) else {
        return;
    };

    if outer_id == PING_V1_UUID {
        if cfg.allow_pings
            && let Ok((ping_id, timestamp)) = parse_ping_v1_request(encrypted)
        {
            scratch.plain_buf.clear();
            encode_ping_v1_response(ping_id, timestamp, &mut scratch.plain_buf);
            if let Ok(sent) = socket.send_to(&scratch.plain_buf, src_addr) {
                crate::server::metrics::record_tx_bytes(sent);
            }
        }
        return;
    }

    let Some(conn) = lookup_connection(state, outer_id, cfg.backwards_compatibility) else {
        return;
    };

    if !conn.udp_limiter.try_consume(cfg.udp_rate_limit_per_sec) {
        return;
    }

    scratch.dec_buf.clear();
    scratch.dec_buf.extend_from_slice(encrypted);
    let Ok(plaintext) = conn.cipher.decrypt_in_place(&mut scratch.dec_buf) else {
        return;
    };

    let Ok(packet) = decode_client_udp_packet(conn.compat_version, plaintext) else {
        return;
    };

    match packet {
        UdpClientPacket::AuthenticateV21 => {
            handle_authenticate(socket, state, &conn, src_addr, scratch);
        }
        UdpClientPacket::AuthenticateV20 {
            player_uuid,
            secret,
        } => {
            let secret_ok: bool = secret.ct_eq(conn.cipher.secret()).into();
            if player_uuid == conn.player_uuid && secret_ok {
                handle_authenticate(socket, state, &conn, src_addr, scratch);
            }
        }
        UdpClientPacket::ConnectionCheckV21 { nonce } => {
            if verify_handshake_nonce(&state.hmac_secret, conn.connection_id, src_addr, &nonce) {
                handle_connection_check(socket, voice_server, server, &conn, src_addr, scratch);
            } else {
                debug!(
                    "Rejected voice UDP connection check with invalid nonce for {}",
                    conn.player_uuid
                );
            }
        }
        UdpClientPacket::ConnectionCheckV20 => {
            handle_connection_check(socket, voice_server, server, &conn, src_addr, scratch);
        }
        UdpClientPacket::KeepAlive => {
            if conn.connected.load(Ordering::Acquire) {
                conn.last_keep_alive_ms
                    .store(unix_time_ms(), Ordering::Relaxed);
            }
        }
        UdpClientPacket::Ping { id, timestamp } => {
            handle_ping(socket, state, server, &conn, id, timestamp, scratch);
        }
        UdpClientPacket::Mic {
            data,
            sequence_number,
            whispering,
        } => {
            handle_mic(
                socket,
                state,
                server,
                &conn,
                &data,
                sequence_number,
                whispering,
                cfg,
                scratch,
            );
        }
    }
}

fn lookup_connection(
    state: &VoiceState,
    outer_id: Uuid,
    backwards_compatibility: bool,
) -> Option<Arc<VoiceConnection>> {
    if let Some(conn) = state.connections_by_id.get(&outer_id) {
        return Some(conn.clone());
    }
    if backwards_compatibility
        && let Some(conn) = state.connections_by_player.get(&outer_id)
        && conn.compat_version == ProtocolVersion::V20
    {
        return Some(conn.clone());
    }
    None
}

fn handle_authenticate(
    socket: &UdpSocket,
    state: &VoiceState,
    conn: &VoiceConnection,
    src_addr: SocketAddr,
    scratch: &mut WorkerScratch,
) {
    let nonce = compute_handshake_nonce(&state.hmac_secret, conn.connection_id, src_addr);
    conn.authenticated.store(true, Ordering::Release);
    if conn.connected.load(Ordering::Acquire) {
        conn.set_addr_if_none(src_addr);
    } else {
        conn.set_addr(src_addr);
    }
    conn.last_keep_alive_ms
        .store(unix_time_ms(), Ordering::Relaxed);

    scratch.plain_buf.clear();
    encode_authenticate_ack_into(conn.compat_version, nonce, &mut scratch.plain_buf);
    send_encrypted_packet(
        socket,
        conn,
        &scratch.plain_buf,
        &mut scratch.enc_buf,
        &mut scratch.wire_buf,
    );
}

fn handle_connection_check(
    socket: &UdpSocket,
    voice_server: &Arc<VoiceServer>,
    server: &Arc<Server>,
    conn: &VoiceConnection,
    src_addr: SocketAddr,
    scratch: &mut WorkerScratch,
) {
    if !conn.authenticated.load(Ordering::Acquire) {
        return;
    }
    conn.set_addr(src_addr);
    conn.last_keep_alive_ms
        .store(unix_time_ms(), Ordering::Relaxed);
    let was_connected = conn.connected.swap(true, Ordering::AcqRel);

    scratch.plain_buf.clear();
    encode_connection_check_ack_into(&mut scratch.plain_buf);
    send_encrypted_packet(
        socket,
        conn,
        &scratch.plain_buf,
        &mut scratch.enc_buf,
        &mut scratch.wire_buf,
    );

    if !was_connected {
        let voice_server = voice_server.clone();
        let server_clone = server.clone();
        let player_uuid = conn.player_uuid;
        let connection_id = conn.connection_id;
        server.spawn_task(async move {
            voice_server.on_udp_connected(player_uuid, connection_id, &server_clone);
        });
    }
}

fn handle_ping(
    socket: &UdpSocket,
    state: &VoiceState,
    server: &Server,
    conn: &VoiceConnection,
    id: Uuid,
    timestamp: i64,
    scratch: &mut WorkerScratch,
) {
    if !conn.connected.load(Ordering::Acquire) {
        return;
    }
    if let Some((_, pending)) = state.pending_pings.remove(&id) {
        let rtt_ms = unix_time_ms().saturating_sub(pending.sent_at_ms);
        let requester_uuid = pending.requester_uuid;
        let target_uuid = pending.target_uuid;
        if let Some(requester) = server.get_player_by_uuid(requester_uuid) {
            let target_name = state
                .states
                .get(&target_uuid)
                .map_or_else(|| target_uuid.to_string(), |s| s.name.clone());
            requester.send_system_message(&TextComponent::text(format!(
                "Voice chat ping to {target_name} succeeded ({rtt_ms}ms)."
            )));
        }
        return;
    }

    scratch.plain_buf.clear();
    encode_ping_into(id, timestamp, &mut scratch.plain_buf);
    send_encrypted_packet(
        socket,
        conn,
        &scratch.plain_buf,
        &mut scratch.enc_buf,
        &mut scratch.wire_buf,
    );
}

fn record_mic_for_replay(
    server: &Server,
    cfg: &VoiceChatConfig,
    sender_entry: &VoicePlayerEntry,
    sender_uuid: Uuid,
    sender_group_type: Option<GroupType>,
    opus_data: &[u8],
    whispering: bool,
) {
    let (base_distance, _) = voice_distances(cfg, whispering);
    #[expect(clippy::cast_possible_truncation)]
    let distance = base_distance as f32;
    let kind = if sender_entry.is_spectator {
        crate::replay::format::VoiceSoundKind::Locational {
            x: sender_entry.eye_pos[0],
            y: sender_entry.eye_pos[1],
            z: sender_entry.eye_pos[2],
            distance,
        }
    } else if matches!(
        sender_group_type,
        Some(GroupType::Normal | GroupType::Isolated)
    ) {
        crate::replay::format::VoiceSoundKind::Static
    } else {
        crate::replay::format::VoiceSoundKind::Entity {
            whispering,
            distance,
        }
    };
    server.replay_manager.record_voice_frame(
        sender_entry.dimension_name,
        sender_uuid,
        opus_data,
        kind,
    );
}

#[expect(clippy::too_many_arguments)]
fn handle_mic(
    socket: &UdpSocket,
    state: &VoiceState,
    server: &Server,
    conn: &VoiceConnection,
    opus_data: &[u8],
    sequence_number: i64,
    whispering: bool,
    cfg: &VoiceChatConfig,
    scratch: &mut WorkerScratch,
) {
    if !conn.connected.load(Ordering::Acquire) {
        return;
    }
    let sender_uuid = conn.player_uuid;
    let sender_group = {
        let Some(sender_state) = state.states.get(&sender_uuid) else {
            return;
        };
        if !sender_state.can_transmit() {
            return;
        }
        sender_state.group
    };

    let spatial = state.spatial.load();
    let Some(sender_entry) = spatial.get_by_uuid(sender_uuid) else {
        return;
    };
    if !sender_entry.can_speak {
        return;
    }

    let sender_group_type = sender_group.and_then(|gid| state.groups.get(&gid).map(|g| g.group_type));
    if crate::replay::is_any_recording() {
        record_mic_for_replay(
            server,
            cfg,
            sender_entry,
            sender_uuid,
            sender_group_type,
            opus_data,
            whispering,
        );
    }

    if sender_entry.is_spectator
        && route_spectator_audio(
            socket,
            state,
            &spatial,
            sender_entry,
            sender_group,
            opus_data,
            sequence_number,
            whispering,
            cfg,
            scratch,
        )
    {
        return;
    }

    let exclude_open_group = if let Some(group_id) = sender_group
        && let Some(group) = state.groups.get(&group_id)
    {
        let group_type = group.group_type;
        drop(group);
        route_group_audio(
            socket,
            state,
            &spatial,
            sender_uuid,
            group_id,
            opus_data,
            sequence_number,
            scratch,
        );
        if group_type != GroupType::Open {
            return;
        }
        Some(group_id)
    } else {
        None
    };

    route_proximity_audio(
        socket,
        state,
        &spatial,
        sender_entry,
        opus_data,
        sequence_number,
        whispering,
        exclude_open_group,
        sender_entry.is_spectator,
        cfg,
        scratch,
    );
}

#[expect(clippy::too_many_arguments)]
fn route_spectator_audio(
    socket: &UdpSocket,
    state: &VoiceState,
    spatial: &super::state::VoiceSpatialSnapshot,
    sender_entry: &VoicePlayerEntry,
    sender_group: Option<Uuid>,
    opus_data: &[u8],
    sequence_number: i64,
    whispering: bool,
    cfg: &VoiceChatConfig,
    scratch: &mut WorkerScratch,
) -> bool {
    if cfg.spectator_player_possession
        && let Some(target_id) = sender_entry.camera_target_id
        && target_id != sender_entry.entity_id
        && let Some(target_entry) = spatial.get_by_entity_id(target_id)
        && target_entry.uuid != sender_entry.uuid
        && let Some(target_conn) = listener_connection(state, spatial, target_entry.uuid)
    {
        scratch.plain_buf.clear();
        encode_group_sound_into(
            sender_entry.uuid,
            sender_entry.uuid,
            opus_data,
            sequence_number,
            None,
            &mut scratch.plain_buf,
        );
        send_encrypted_packet(
            socket,
            &target_conn,
            &scratch.plain_buf,
            &mut scratch.enc_buf,
            &mut scratch.wire_buf,
        );
        return true;
    }

    if cfg.spectator_interaction {
        let (base_distance, broadcast_dist) = voice_distances(cfg, whispering);
        spatial.collect_in_range(sender_entry, broadcast_dist, &mut scratch.candidates);
        collect_proximity_recipients(
            state,
            spatial,
            sender_group,
            false,
            &scratch.candidates,
            &mut scratch.recipients,
        );
        let effective_dist = apply_crowd_scaling(cfg, base_distance, &mut scratch.recipients);
        if !scratch.recipients.is_empty() {
            scratch.plain_buf.clear();
            encode_location_sound_into(
                sender_entry.uuid,
                sender_entry.uuid,
                sender_entry.eye_pos,
                opus_data,
                sequence_number,
                effective_dist,
                None,
                &mut scratch.plain_buf,
            );
            broadcast_plain(socket, scratch);
        }
        return true;
    }

    false
}

#[expect(clippy::too_many_arguments)]
fn route_group_audio(
    socket: &UdpSocket,
    state: &VoiceState,
    spatial: &super::state::VoiceSpatialSnapshot,
    sender_uuid: Uuid,
    group_id: Uuid,
    opus_data: &[u8],
    sequence_number: i64,
    scratch: &mut WorkerScratch,
) {
    let Some(members) = state.group_members.get(&group_id) else {
        return;
    };

    scratch.plain_buf.clear();
    encode_group_sound_into(
        group_id,
        sender_uuid,
        opus_data,
        sequence_number,
        None,
        &mut scratch.plain_buf,
    );

    for member in members.iter() {
        let member_uuid = *member;
        if member_uuid == sender_uuid {
            continue;
        }
        if let Some(target_conn) = listener_connection(state, spatial, member_uuid) {
            send_encrypted_packet(
                socket,
                &target_conn,
                &scratch.plain_buf,
                &mut scratch.enc_buf,
                &mut scratch.wire_buf,
            );
        }
    }
}

#[expect(clippy::too_many_arguments)]
fn route_proximity_audio(
    socket: &UdpSocket,
    state: &VoiceState,
    spatial: &super::state::VoiceSpatialSnapshot,
    sender_entry: &VoicePlayerEntry,
    opus_data: &[u8],
    sequence_number: i64,
    whispering: bool,
    exclude_open_group: Option<Uuid>,
    spectators_only: bool,
    cfg: &VoiceChatConfig,
    scratch: &mut WorkerScratch,
) {
    let (base_distance, broadcast_dist) = voice_distances(cfg, whispering);
    spatial.collect_in_range(sender_entry, broadcast_dist, &mut scratch.candidates);
    collect_proximity_recipients(
        state,
        spatial,
        exclude_open_group,
        spectators_only,
        &scratch.candidates,
        &mut scratch.recipients,
    );
    if scratch.recipients.is_empty() {
        return;
    }

    let effective_dist = apply_crowd_scaling(cfg, base_distance, &mut scratch.recipients);
    if scratch.recipients.is_empty() {
        return;
    }

    scratch.plain_buf.clear();
    encode_player_sound_into(
        sender_entry.uuid,
        sender_entry.uuid,
        opus_data,
        sequence_number,
        effective_dist,
        whispering,
        None,
        &mut scratch.plain_buf,
    );
    broadcast_plain(socket, scratch);
}

fn collect_proximity_recipients(
    state: &VoiceState,
    spatial: &super::state::VoiceSpatialSnapshot,
    exclude_group: Option<Uuid>,
    spectators_only: bool,
    candidates: &[(usize, f64)],
    recipients: &mut Vec<(Arc<VoiceConnection>, f64)>,
) {
    recipients.clear();
    for &(idx, dist_sq) in candidates {
        let Some(entry) = spatial.entry(idx) else {
            continue;
        };
        if spectators_only && !entry.is_spectator {
            continue;
        }
        if !entry.can_listen {
            continue;
        }
        let recipient_group = {
            let Some(recipient_state) = state.states.get(&entry.uuid) else {
                continue;
            };
            if !recipient_state.can_receive() {
                continue;
            }
            recipient_state.group
        };
        if let Some(gid) = recipient_group {
            if exclude_group == Some(gid) {
                continue;
            }
            if state
                .groups
                .get(&gid)
                .is_some_and(|group| group.group_type == GroupType::Isolated)
            {
                continue;
            }
        }
        let Some(target_conn) = state.connections_by_player.get(&entry.uuid) else {
            continue;
        };
        if !target_conn.connected.load(Ordering::Acquire) {
            continue;
        }
        recipients.push((target_conn.clone(), dist_sq));
    }
}

fn apply_crowd_scaling(
    cfg: &VoiceChatConfig,
    base_distance: f64,
    recipients: &mut Vec<(Arc<VoiceConnection>, f64)>,
) -> f32 {
    if !base_distance.is_finite() || base_distance <= 0.0 {
        return 0.0;
    }
    if !cfg.crowd_scaling_enabled || recipients.len() <= cfg.crowd_start_listeners {
        return base_distance as f32;
    }

    let start = cfg.crowd_start_listeners;
    let max_listeners = cfg.crowd_max_listeners.max(start.saturating_add(1));
    let span = max_listeners.saturating_sub(start);
    let factor = if span == 0 {
        1.0
    } else {
        ((recipients.len() - start) as f64 / span as f64).clamp(0.0, 1.0)
    };
    let raw_min = if cfg.crowd_min_distance.is_finite() {
        cfg.crowd_min_distance
    } else {
        0.0
    };
    let min_distance = raw_min.clamp(0.0, base_distance);
    let effective_distance = base_distance - factor * (base_distance - min_distance);
    let effective_sq = effective_distance * effective_distance;

    recipients.retain(|&(_, dist_sq)| dist_sq <= effective_sq);

    if recipients.len() > cfg.crowd_max_listeners {
        if cfg.crowd_max_listeners == 0 {
            recipients.clear();
        } else {
            let nth = cfg.crowd_max_listeners - 1;
            recipients.select_nth_unstable_by(nth, |a, b| a.1.total_cmp(&b.1));
            recipients.truncate(cfg.crowd_max_listeners);
        }
    }

    effective_distance as f32
}

fn listener_connection(
    state: &VoiceState,
    spatial: &super::state::VoiceSpatialSnapshot,
    uuid: Uuid,
) -> Option<Arc<VoiceConnection>> {
    let entry = spatial.get_by_uuid(uuid)?;
    if !entry.can_listen {
        return None;
    }
    let st = state.states.get(&uuid)?;
    if !st.can_receive() {
        return None;
    }
    drop(st);
    let conn = state.connections_by_player.get(&uuid)?;
    if !conn.connected.load(Ordering::Acquire) {
        return None;
    }
    Some(conn.clone())
}

const fn voice_distances(cfg: &VoiceChatConfig, whispering: bool) -> (f64, f64) {
    if whispering {
        (cfg.whisper_distance, cfg.whisper_distance)
    } else {
        (cfg.max_voice_distance, cfg.effective_broadcast_range())
    }
}

fn broadcast_plain(socket: &UdpSocket, scratch: &mut WorkerScratch) {
    for (target_conn, _) in &scratch.recipients {
        send_encrypted_packet(
            socket,
            target_conn,
            &scratch.plain_buf,
            &mut scratch.enc_buf,
            &mut scratch.wire_buf,
        );
    }
}
